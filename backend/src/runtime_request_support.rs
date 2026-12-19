use super::*;

const RESOLVED_SERVER_REQUEST_TOMBSTONE_TTL_MS: u64 = 5 * 60 * 1_000;
const RESOLVED_SERVER_REQUEST_TOMBSTONE_LIMIT: usize = 4_096;
static RESOLVED_SERVER_REQUEST_TOMBSTONES: std::sync::OnceLock<
    tokio::sync::Mutex<HashMap<String, u64>>,
> = std::sync::OnceLock::new();

fn resolved_server_request_tombstones() -> &'static tokio::sync::Mutex<HashMap<String, u64>> {
    RESOLVED_SERVER_REQUEST_TOMBSTONES.get_or_init(|| tokio::sync::Mutex::new(HashMap::new()))
}

fn resolved_server_request_tombstone_key(
    state: &AppState,
    runtime_key: &str,
    request_id: &str,
    source: Option<&backend::codex_app_server::ObservedAppServerRequest>,
) -> String {
    let state_identity = Arc::as_ptr(&state.pending_server_requests) as usize;
    let source = source
        .map(|source| {
            format!(
                "{}:{}",
                source.client_instance_id, source.process_generation
            )
        })
        .unwrap_or_else(|| "*".to_string());
    format!("{state_identity:x}:{runtime_key}:{request_id}:{source}")
}

fn pending_request_id(raw_id: &Value) -> String {
    raw_id
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| raw_id.to_string())
}

async fn observed_server_request_source(
    state: &AppState,
    profile_id: &str,
    runtime_key: &str,
    request_id: &str,
) -> Option<backend::codex_app_server::ObservedAppServerRequest> {
    let client_key = state
        .session_app_server_assignments
        .lock()
        .await
        .get(runtime_key)
        .cloned()?;
    let client_instance_id = state
        .app_servers
        .client_instance_id(profile_id, &client_key)
        .await?;
    state
        .app_servers
        .pending_server_requests_for_client(profile_id, &client_key, client_instance_id)
        .await?
        .into_iter()
        .find(|request| pending_request_id(&request.id) == request_id)
}

pub(crate) async fn record_resolved_server_request_tombstone(
    state: &AppState,
    runtime_key: &str,
    request_id: &str,
    source: Option<&backend::codex_app_server::ObservedAppServerRequest>,
) {
    let tombstone_key =
        resolved_server_request_tombstone_key(state, runtime_key, request_id, source);
    let now = now_unix_ms();
    let mut tombstones = resolved_server_request_tombstones().lock().await;
    tombstones.retain(|_, resolved_at| {
        now.saturating_sub(*resolved_at) <= RESOLVED_SERVER_REQUEST_TOMBSTONE_TTL_MS
    });
    if tombstones.len() >= RESOLVED_SERVER_REQUEST_TOMBSTONE_LIMIT {
        if let Some(oldest_key) = tombstones
            .iter()
            .min_by_key(|(_, resolved_at)| **resolved_at)
            .map(|(key, _)| key.clone())
        {
            tombstones.remove(&oldest_key);
        }
    }
    tombstones.insert(tombstone_key, now);
}

pub(crate) async fn set_session_highlight(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    highlight: Option<Value>,
) {
    let unchanged = with_ui_state_read(state, profile_id, |ui_state| {
        let current = ui_state
            .get("highlightsByThreadId")
            .and_then(Value::as_object)
            .and_then(|entries| entries.get(session_id));
        Ok(match highlight.as_ref() {
            Some(next) => current == Some(next),
            None => current.is_none(),
        })
    })
    .await
    .unwrap_or(false);
    if unchanged {
        return;
    }
    let result = with_ui_state_write(state, profile_id, |ui_state| {
        let Some(highlights_by_thread_id) = ui_state
            .get_mut("highlightsByThreadId")
            .and_then(Value::as_object_mut)
        else {
            return Err(api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "highlight state is missing",
            ));
        };

        if let Some(highlight) = highlight {
            highlights_by_thread_id.insert(session_id.to_string(), highlight);
        } else {
            highlights_by_thread_id.remove(session_id);
        }

        Ok(())
    })
    .await;

    if result.is_ok() {
        emit_session_summary_updated(state, profile_id, session_id, None, None).await;
    }
}

fn request_blocking_mode(params: &Value) -> Option<bool> {
    params
        .get("isBlocking")
        .or_else(|| params.get("is_blocking"))
        .and_then(Value::as_bool)
}

fn request_attention_reason(method: &str, params: &Value) -> &'static str {
    if method == "item/tool/requestUserInput" && request_blocking_mode(params) == Some(false) {
        "question"
    } else {
        "approval"
    }
}

// A voluntary question can coexist with a command approval. Keep the
// blocking request prominent until it's resolved, then show what remains.
pub(crate) async fn refresh_pending_request_highlight(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    runtime_key: &str,
) {
    let highlight = {
        let pending = state.pending_server_requests.lock().await;
        pending.get(runtime_key).and_then(|entries| {
            entries
                .values()
                .map(|request| {
                    (
                        request_attention_reason(&request.method, &request.params),
                        request.created_at_ms,
                    )
                })
                .max_by_key(|(reason, at)| (*reason == "approval", *at))
                .map(|(reason, at)| json!({"kind": "attention", "at": at, "reason": reason}))
        })
    };
    set_session_highlight(state, profile_id, session_id, highlight).await;
}

fn same_server_request(
    current: &PendingServerRequestEntry,
    expected: &PendingServerRequestEntry,
) -> bool {
    current.created_at_ms == expected.created_at_ms
        && current.client_instance_id == expected.client_instance_id
        && current.process_generation == expected.process_generation
        && current.handoff_proxy == expected.handoff_proxy
        && current.client_key == expected.client_key
        && current.raw_id == expected.raw_id
        && current.method == expected.method
        && current.params == expected.params
}

async fn remove_pending_server_request(
    state: &AppState,
    runtime_key: &str,
    request_id: &str,
    expected: Option<&PendingServerRequestEntry>,
) -> bool {
    let mut requests = state.pending_server_requests.lock().await;
    let Some(entries) = requests.get_mut(runtime_key) else {
        return false;
    };
    if let Some(expected) = expected
        && !entries
            .get(request_id)
            .is_some_and(|entry| same_server_request(entry, expected))
    {
        return false;
    }
    let removed = entries.remove(request_id).is_some();
    if entries.is_empty() {
        requests.remove(runtime_key);
    }
    removed
}

pub(crate) async fn handle_server_request_resolved_notification(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    params: &Value,
) {
    let Some(request_id) = params
        .get("requestId")
        .or_else(|| params.get("request_id"))
        .map(pending_request_id)
    else {
        return;
    };
    let runtime_key = runtime_session_key(
        &resolve_runtime_profile_entry(&state.config, profile_id).0,
        session_id,
    );
    let source = observed_server_request_source(state, profile_id, &runtime_key, &request_id).await;
    record_resolved_server_request_tombstone(state, &runtime_key, &request_id, source.as_ref())
        .await;

    if remove_pending_server_request(state, &runtime_key, &request_id, None).await {
        refresh_pending_request_highlight(state, profile_id, session_id, &runtime_key).await;
    }
}

pub(crate) async fn clear_session_pending_requests(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
) {
    clear_matching_pending_requests(state, profile_id, session_id, |_| true).await;
}

pub(crate) async fn clear_completed_turn_questions(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    completed_turn: Option<&str>,
    still_active: bool,
) {
    clear_matching_pending_requests(state, profile_id, session_id, |entry| {
        if request_attention_reason(&entry.method, &entry.params) != "question" {
            return false;
        }
        match (completed_turn, notification_turn_id(&entry.params)) {
            (Some(completed), Some(turn)) => completed == turn,
            _ => !still_active,
        }
    })
    .await;
}

async fn clear_matching_pending_requests(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    matches: impl Fn(&PendingServerRequestEntry) -> bool,
) {
    let runtime_key = runtime_session_key(
        &resolve_runtime_profile_entry(&state.config, profile_id).0,
        session_id,
    );
    let removed_request_ids = {
        let mut requests = state.pending_server_requests.lock().await;
        let Some(entries) = requests.get_mut(&runtime_key) else {
            return;
        };
        let ids = entries
            .extract_if(|_, entry| matches(entry))
            .map(|(id, _)| id)
            .collect::<HashSet<_>>();
        if entries.is_empty() {
            requests.remove(&runtime_key);
        }
        ids
    };
    for request_id in &removed_request_ids {
        emit_session_notification(
            state,
            profile_id,
            session_id,
            json!({
                "kind": "notification",
                "method": "serverRequest/resolved",
                "params": {
                    "threadId": session_id,
                    "requestId": request_id
                }
            }),
        )
        .await;
    }
    if !removed_request_ids.is_empty() {
        let unread_count = with_ui_state_write(state, profile_id, |ui_state| {
            let Some(items) = ui_state
                .get_mut("notifications")
                .and_then(Value::as_object_mut)
                .and_then(|notifications| notifications.get_mut("items"))
                .and_then(Value::as_array_mut)
            else {
                return Ok(None);
            };
            let before = items.len();
            items.retain(|item| {
                let payload = item.get("payload").unwrap_or(&Value::Null);
                let request_id = payload.get("requestId").and_then(Value::as_str);
                let is_stale_request = item.get("type").and_then(Value::as_str)
                    == Some("sessionAttention")
                    && item.get("sessionId").and_then(Value::as_str) == Some(session_id)
                    && payload
                        .get("reason")
                        .and_then(Value::as_str)
                        .is_none_or(|reason| matches!(reason, "approval" | "question"))
                    && request_id.is_none_or(|id| removed_request_ids.contains(id));
                !is_stale_request
            });
            if items.len() == before {
                return Ok(None);
            }
            Ok(Some(unread_notification_count(items)))
        })
        .await
        .ok()
        .flatten();
        if let Some(unread_count) = unread_count {
            emit_profile_global_notification(
                state,
                profile_id,
                json!({
                    "kind": "notification",
                    "method": "codex-webui/notificationStateUpdated",
                    "params": {
                        "unreadCount": unread_count
                    }
                }),
            )
            .await;
            emit_profile_config_updated(
                state,
                profile_id,
                json!({
                    "notifications": {
                        "unreadCount": unread_count
                    }
                }),
            )
            .await;
        }
        let clear_request_highlight = with_ui_state_read(state, profile_id, |ui_state| {
            Ok(ui_state
                .get("highlightsByThreadId")
                .and_then(Value::as_object)
                .and_then(|entries| entries.get(session_id))
                .is_some_and(|highlight| {
                    highlight.get("kind").and_then(Value::as_str) == Some("attention")
                        && highlight
                            .get("reason")
                            .and_then(Value::as_str)
                            .is_none_or(|reason| matches!(reason, "approval" | "question"))
                }))
        })
        .await
        .unwrap_or(false);
        if clear_request_highlight {
            let _ = with_ui_state_write(state, profile_id, |ui_state| {
                if let Some(highlights_by_thread_id) = ui_state
                    .get_mut("highlightsByThreadId")
                    .and_then(Value::as_object_mut)
                {
                    highlights_by_thread_id.remove(session_id);
                }
                Ok(())
            })
            .await;
        }
    }
}

async fn session_accepts_server_request(
    state: &AppState,
    runtime_key: &str,
    client_key: &str,
) -> bool {
    state.active_turns.lock().await.contains_key(runtime_key)
        || state.pending_turn_starts.lock().await.contains(runtime_key)
        || state
            .session_app_server_assignments
            .lock()
            .await
            .get(runtime_key)
            .is_some_and(|assigned_client_key| assigned_client_key == client_key)
}

async fn respond_to_profile_server_request(
    client: &backend::codex_app_server::AppServerClient,
    request: &backend::codex_app_server::AppServerRequest,
    source: Option<&backend::codex_app_server::ObservedAppServerRequest>,
    result: Value,
) -> Result<()> {
    if let Some(source) = source {
        client.respond_observed(source, result).await
    } else {
        client.respond(request.id.clone(), result).await
    }
}

async fn reject_profile_server_request(
    client: &backend::codex_app_server::AppServerClient,
    request: &backend::codex_app_server::AppServerRequest,
    source: Option<&backend::codex_app_server::ObservedAppServerRequest>,
    message: impl Into<String>,
) -> Result<()> {
    let message = message.into();
    if let Some(source) = source {
        client.reject_observed(source, message).await
    } else {
        client.reject(request.id.clone(), message).await
    }
}

fn observed_request_from_pending(
    pending: &PendingServerRequestEntry,
) -> Option<backend::codex_app_server::ObservedAppServerRequest> {
    Some(backend::codex_app_server::ObservedAppServerRequest {
        request: backend::codex_app_server::AppServerRequest {
            id: pending.raw_id.clone(),
            method: pending.method.clone(),
            params: pending.params.clone(),
        },
        client_instance_id: pending.client_instance_id?,
        process_generation: pending.process_generation?,
        handoff_proxy: pending.handoff_proxy,
    })
}

#[cfg(test)]
pub(crate) async fn handle_profile_server_request(
    state: &AppState,
    profile_id: &str,
    client_key: &str,
    request: &backend::codex_app_server::AppServerRequest,
) {
    handle_profile_server_request_inner(state, profile_id, client_key, request, None).await;
}

pub(crate) async fn handle_profile_observed_server_request(
    state: &AppState,
    profile_id: &str,
    client_key: &str,
    request: &backend::codex_app_server::ObservedAppServerRequest,
) {
    handle_profile_server_request_inner(
        state,
        profile_id,
        client_key,
        &request.request,
        Some(request),
    )
    .await;
}

async fn handle_profile_server_request_inner(
    state: &AppState,
    profile_id: &str,
    client_key: &str,
    request: &backend::codex_app_server::AppServerRequest,
    source: Option<&backend::codex_app_server::ObservedAppServerRequest>,
) {
    if let Some(source) = source
        && state
            .app_servers
            .client_instance_id(profile_id, client_key)
            .await
            != Some(source.client_instance_id)
    {
        return;
    }
    let Some(session_id) = request
        .params
        .get("threadId")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        if let Ok(client) = app_server_client_by_key(state, profile_id, client_key).await {
            let _ = reject_profile_server_request(
                &client,
                request,
                source,
                "The app-server request did not identify a session.",
            )
            .await;
        }
        return;
    };

    let runtime_key = runtime_session_key(
        &resolve_runtime_profile_entry(&state.config, profile_id).0,
        &session_id,
    );
    let request_id = pending_request_id(&request.id);
    let tombstone_key =
        resolved_server_request_tombstone_key(state, &runtime_key, &request_id, source);
    {
        let now = now_unix_ms();
        let mut tombstones = resolved_server_request_tombstones().lock().await;
        tombstones.retain(|_, resolved_at| {
            now.saturating_sub(*resolved_at) <= RESOLVED_SERVER_REQUEST_TOMBSTONE_TTL_MS
        });
        if tombstones.contains_key(&tombstone_key) {
            return;
        }
    }
    if !session_accepts_server_request(state, &runtime_key, client_key).await {
        if let Ok(client) = app_server_client_by_key(state, profile_id, client_key).await {
            let _ = reject_profile_server_request(
                &client,
                request,
                source,
                "Session is no longer active; ignoring stale app-server request.",
            )
            .await;
        }
        return;
    }

    let preferences = with_ui_state_read(state, profile_id, |ui_state| {
        Ok(ui_state
            .get("preferencesByThreadId")
            .and_then(Value::as_object)
            .and_then(|entries| entries.get(&session_id))
            .cloned()
            .unwrap_or(Value::Null))
    })
    .await
    .unwrap_or(Value::Null);
    let auto_approve_mode = preferences
        .get("autoApproveMode")
        .and_then(Value::as_str)
        .unwrap_or("manual");

    let auto_approve_result = match request.method.as_str() {
        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval"
            if auto_approve_mode == "turn" || auto_approve_mode == "session" =>
        {
            Some(json!({
                "decision": if auto_approve_mode == "session" { "acceptForSession" } else { "accept" }
            }))
        }
        "item/permissions/requestApproval"
            if auto_approve_mode == "turn" || auto_approve_mode == "session" =>
        {
            Some(json!({
                "scope": auto_approve_mode,
                "permissions": request.params.get("permissions").cloned().unwrap_or_else(|| json!({}))
            }))
        }
        _ => None,
    };

    if let Some(result) = auto_approve_result {
        if let Ok(client) = app_server_client_by_key(state, profile_id, client_key).await {
            if respond_to_profile_server_request(&client, request, source, result)
                .await
                .is_ok()
            {
                record_resolved_server_request_tombstone(state, &runtime_key, &request_id, source)
                    .await;
                emit_session_notification(
                    state,
                    profile_id,
                    &session_id,
                    json!({
                        "kind": "notification",
                        "method": "codex-webui/autoApproved",
                        "params": {
                            "requestId": pending_request_id(&request.id),
                            "requestMethod": request.method,
                            "autoApproveMode": auto_approve_mode
                        }
                    }),
                )
                .await;
                return;
            }
        }
    }

    let created_at_ms = now_unix_ms();
    let mut auto_resolution = None;
    let (request_was_new, evicted_requests) = {
        let mut pending_requests = state.pending_server_requests.lock().await;
        // Recheck while inserting, since completion and requests use different relays.
        if request_attention_reason(&request.method, &request.params) == "question"
            && let Some(turn_id) = notification_turn_id(&request.params)
            && terminal_turn_was_recent(state, &runtime_key, &turn_id).await
        {
            return;
        }
        let entries = pending_requests.entry(runtime_key.clone()).or_default();
        if entries.contains_key(&request_id) {
            (false, Vec::new())
        } else {
            entries.insert(
                request_id.clone(),
                PendingServerRequestEntry {
                    raw_id: request.id.clone(),
                    client_key: client_key.to_string(),
                    client_instance_id: source.map(|source| source.client_instance_id),
                    process_generation: source.map(|source| source.process_generation),
                    handoff_proxy: source.is_some_and(|source| source.handoff_proxy),
                    method: request.method.clone(),
                    params: request.params.clone(),
                    created_at: now_rfc3339(),
                    created_at_ms,
                },
            );
            // Bind a legacy timeout to this exact request. A restarted server
            // may reuse its numeric ID for a blocking question or approval.
            if request.method == "item/tool/requestUserInput"
                && request_blocking_mode(&request.params).is_none()
                && let Some(delay) = request
                    .params
                    .get("autoResolutionMs")
                    .or_else(|| request.params.get("auto_resolution_ms"))
                    .and_then(Value::as_u64)
            {
                auto_resolution = Some((delay, entries[&request_id].clone()));
            }
            let mut evicted_requests = Vec::new();
            if entries.len() > PENDING_SERVER_REQUEST_MAX_PER_SESSION {
                let mut ordered = entries
                    .iter()
                    .filter(|(id, _)| id.as_str() != request_id)
                    .map(|(id, pending)| (id.clone(), pending.created_at_ms))
                    .collect::<Vec<_>>();
                ordered.sort_by_key(|(_, created_at)| *created_at);
                for (id, _) in ordered {
                    if entries.len() <= PENDING_SERVER_REQUEST_MAX_PER_SESSION {
                        break;
                    }
                    if let Some(evicted) = entries.remove(&id) {
                        evicted_requests.push(evicted);
                    }
                }
            }
            (true, evicted_requests)
        }
    };
    if !request_was_new {
        return;
    }
    for evicted in evicted_requests {
        if let Ok(client) = app_server_client_by_key(state, profile_id, &evicted.client_key).await {
            let request = backend::codex_app_server::AppServerRequest {
                id: evicted.raw_id.clone(),
                method: evicted.method.clone(),
                params: evicted.params.clone(),
            };
            let observed = observed_request_from_pending(&evicted);
            let _ = reject_profile_server_request(
                &client,
                &request,
                observed.as_ref(),
                "Too many pending app-server requests for this session.",
            )
            .await;
        }
    }

    let reason = request_attention_reason(&request.method, &request.params);
    emit_session_notification(
        state,
        profile_id,
        &session_id,
        json!({
            "kind": "serverRequest",
            "id": request_id.clone(),
            "method": request.method,
            "params": request.params
        }),
    )
    .await;
    emit_profile_global_notification(
        state,
        profile_id,
        json!({
            "kind": "notification",
            "method": "codex-webui/sessionAttention",
            "params": {
                "sessionId": session_id,
                "reason": reason,
                "requestId": request_id,
                "requestMethod": request.method
            }
        }),
    )
    .await;
    enqueue_profile_notification(
        state,
        profile_id,
        "sessionAttention",
        Some(&session_id),
        json!({
            "reason": reason,
            "requestId": request_id,
            "requestMethod": request.method
        }),
    )
    .await;
    refresh_pending_request_highlight(state, profile_id, &session_id, &runtime_key).await;

    if let Some((delay, pending)) = auto_resolution {
        let state = state.clone();
        let profile_id = profile_id.to_string();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(delay)).await;
            let _ = resolve_pending_server_request(
                &state,
                &profile_id,
                &session_id,
                &request_id,
                pending,
                json!({"answers": {}}),
            )
            .await;
        });
    }
}

pub(crate) async fn abort_turn_payload(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
) -> ApiResult<Value> {
    let resolved_profile_id = resolve_runtime_profile_entry(&state.config, profile_id).0;
    // Serialize interrupt and send so a follow-up cannot overtake cancellation.
    let lock = session_operation_lock(state, &resolved_profile_id, session_id).await;
    let _guard = lock.lock().await;
    let active_turn_id = resolve_active_turn_id_payload(state, profile_id, session_id).await?;
    let Some(turn_id) = active_turn_id else {
        return Ok(json!({ "interrupted": false }));
    };

    let client = app_server_client_for_session(state, profile_id, session_id)
        .await
        .map_err(|error| {
            api_error(
                StatusCode::BAD_GATEWAY,
                format!("Failed to connect to codex app-server: {error}"),
            )
        })?;
    client
        .request(
            "turn/interrupt",
            json!({
                "threadId": session_id,
                "turnId": turn_id
            }),
        )
        .await
        .map_err(|error| {
            api_error(
                StatusCode::BAD_GATEWAY,
                format!("Failed to abort the session: {error}"),
            )
        })?;

    // The interrupt acknowledgement can precede the transition to idle.
    // Probe headers only, with a shared deadline, while follow-up sends wait.
    let idle = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let Ok(response) = client
                .request_with_timeout(
                    "thread/read",
                    json!({"threadId": session_id, "includeTurns": false}),
                    Duration::from_millis(400),
                    false,
                )
                .await
            else {
                return false;
            };
            let status = normalized_thread_status(response.pointer("/thread/status"));
            if matches!(status.as_deref(), Some("idle" | "completed" | "notLoaded")) {
                return true;
            }
            if !status.as_deref().is_some_and(is_live_thread_status) {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or(false);
    if idle {
        let runtime_key = runtime_session_key(&resolved_profile_id, session_id);
        let mut active = state.active_turns.lock().await;
        if active.get(&runtime_key) == Some(&turn_id) {
            active.remove(&runtime_key);
        }
    }
    Ok(json!({ "interrupted": true }))
}

pub(crate) fn normalize_server_request_response(
    pending: &PendingServerRequestEntry,
    result: Value,
) -> Value {
    if pending.method != "item/permissions/requestApproval" || result.get("permissions").is_some() {
        return result;
    }
    let decision = result
        .get("decision")
        .and_then(Value::as_str)
        .unwrap_or("decline");
    let permissions = if matches!(decision, "accept" | "acceptForSession") {
        pending
            .params
            .get("permissions")
            .cloned()
            .unwrap_or_else(|| json!({}))
    } else {
        json!({})
    };
    json!({
        "permissions": permissions,
        "scope": if decision == "acceptForSession" { "session" } else { "turn" }
    })
}

pub(crate) async fn resolve_server_request_payload(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    request_id: &str,
    result: Value,
) -> ApiResult<Value> {
    let runtime_key = runtime_session_key(
        &resolve_runtime_profile_entry(&state.config, profile_id).0,
        session_id,
    );
    let pending = state
        .pending_server_requests
        .lock()
        .await
        .get(&runtime_key)
        .and_then(|entries| entries.get(request_id))
        .cloned();

    let Some(pending) = pending else {
        return Err(api_error(StatusCode::NOT_FOUND, "SERVER_REQUEST_NOT_FOUND"));
    };
    resolve_pending_server_request(state, profile_id, session_id, request_id, pending, result).await
}

async fn resolve_pending_server_request(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    request_id: &str,
    pending: PendingServerRequestEntry,
    result: Value,
) -> ApiResult<Value> {
    let profile_id = resolve_runtime_profile_entry(&state.config, profile_id).0;
    let runtime_key = runtime_session_key(&profile_id, session_id);
    // A slash cannot occur in a session ID. Keep unrelated replies and
    // session operations independent while serializing this request's send.
    let key = format!("server-request/{session_id}/{request_id}");
    let guard = session_operation_lock(state, &profile_id, &key)
        .await
        .lock_owned()
        .await;
    let client = app_server_client_by_key(state, &profile_id, &pending.client_key)
        .await
        .map_err(|error| {
            api_error(
                StatusCode::BAD_GATEWAY,
                format!("Failed to connect to codex app-server: {error}"),
            )
        })?;
    let result = normalize_server_request_response(&pending, result);
    let request = backend::codex_app_server::AppServerRequest {
        id: pending.raw_id.clone(),
        method: pending.method.clone(),
        params: pending.params.clone(),
    };
    let observed = observed_request_from_pending(&pending);
    // The controller writes in a detached task. Keep the guard and cleanup
    // alive with that write even if the browser disconnects while awaiting it.
    let state = state.clone();
    let session_id = session_id.to_string();
    let request_id = request_id.to_string();
    tokio::spawn(async move {
        let _guard = guard;
        let current = state
            .pending_server_requests
            .lock()
            .await
            .get(&runtime_key)
            .and_then(|entries| entries.get(&request_id))
            .is_some_and(|entry| same_server_request(entry, &pending));
        if !current {
            return Err(api_error(StatusCode::NOT_FOUND, "SERVER_REQUEST_NOT_FOUND"));
        }
        respond_to_profile_server_request(&client, &request, observed.as_ref(), result)
            .await
            .map_err(|error| {
                api_error(
                    StatusCode::BAD_GATEWAY,
                    format!("Failed to resolve the server request: {error}"),
                )
            })?;
        record_resolved_server_request_tombstone(
            &state,
            &runtime_key,
            &request_id,
            observed.as_ref(),
        )
        .await;

        if !remove_pending_server_request(&state, &runtime_key, &request_id, Some(&pending)).await {
            return Ok(json!({ "ok": true }));
        }

        emit_session_notification(
            &state,
            &profile_id,
            &session_id,
            json!({
                "kind": "notification",
                "method": "serverRequest/resolved",
                "params": {
                    "threadId": session_id,
                    "requestId": request_id
                }
            }),
        )
        .await;
        refresh_pending_request_highlight(&state, &profile_id, &session_id, &runtime_key).await;

        Ok(json!({ "ok": true }))
    })
    .await
    .map_err(|error| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to finish the server request: {error}"),
        )
    })?
}

pub(crate) async fn send_computer_input_payload(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    mut input: Value,
) -> ApiResult<Value> {
    let event_type = input
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if !matches!(
        event_type.as_str(),
        "click" | "doubleclick" | "double_click" | "scroll" | "key" | "text"
    ) {
        return Err(api_error(StatusCode::BAD_REQUEST, "INVALID_COMPUTER_INPUT"));
    }

    if let Some(record) = input.as_object_mut() {
        record.insert("type".to_string(), Value::String(event_type.clone()));
        record.insert(
            "threadId".to_string(),
            Value::String(session_id.to_string()),
        );
        record.insert("sequence".to_string(), json!(now_unix_ms()));
        record.insert("transport".to_string(), json!("websocket"));
    }

    let input_text = format!(
        "Computer input event from codex-webui: {}",
        serde_json::to_string(&input).unwrap_or_else(|_| "{}".to_string())
    );
    let runtime_key = runtime_session_key(
        &resolve_runtime_profile_entry(&state.config, profile_id).0,
        session_id,
    );
    let pending_request_id = {
        let pending_requests = state.pending_server_requests.lock().await;
        pending_requests.get(&runtime_key).and_then(|entries| {
            let mut candidates = entries
                .iter()
                .filter(|(_, pending)| {
                    pending.method == "item/tool/call"
                        && pending
                            .params
                            .get("namespace")
                            .and_then(Value::as_str)
                            .is_some_and(|namespace| namespace.eq_ignore_ascii_case("computer"))
                })
                .map(|(id, pending)| (id.clone(), pending.created_at_ms))
                .collect::<Vec<_>>();
            candidates.sort_by_key(|(_, created_at)| *created_at);
            candidates.into_iter().next().map(|(id, _)| id)
        })
    };

    let routed: &str;
    let upstream: Value;
    if let Some(request_id) = pending_request_id {
        let result = json!({
            "contentItems": [
                {
                    "type": "inputText",
                    "text": input_text
                }
            ],
            "success": true
        });
        upstream =
            resolve_server_request_payload(state, profile_id, session_id, &request_id, result)
                .await?;
        routed = "pendingDynamicTool";
    } else {
        let client = app_server_client_for_session(state, profile_id, session_id)
            .await
            .map_err(|error| {
                api_error(
                    StatusCode::BAD_GATEWAY,
                    format!("Failed to connect to codex app-server: {error}"),
                )
            })?;
        let tool = input
            .get("tool")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| match event_type.as_str() {
                "doubleclick" | "double_click" => "double_click".to_string(),
                "scroll" => "scroll".to_string(),
                "key" => "key".to_string(),
                "text" => "type".to_string(),
                _ => "click".to_string(),
            });
        let server = input
            .get("server")
            .and_then(Value::as_str)
            .unwrap_or("computer-use")
            .to_string();
        let mcp_result = client
            .request_with_timeout(
                "mcpServer/tool/call".to_string(),
                json!({
                    "threadId": session_id,
                    "server": server,
                    "tool": tool,
                    "arguments": input,
                    "_meta": {
                        "codexWebui": {
                            "transport": "websocket",
                            "fallback": true
                        }
                    }
                }),
                Duration::from_secs(8),
                false,
            )
            .await;
        match mcp_result {
            Ok(result) => {
                upstream = result;
                routed = "mcpServerTool";
            }
            Err(error) => {
                if resolve_active_turn_id_payload(state, profile_id, session_id)
                    .await?
                    .is_some()
                {
                    upstream = steer_turn_payload(
                        state,
                        profile_id,
                        session_id,
                        &input_text,
                        None,
                        None,
                        None,
                        TurnOrigin::Background(None),
                    )
                    .await?;
                    routed = "turnSteer";
                } else {
                    upstream = client
                        .request_with_timeout(
                            "thread/inject_items".to_string(),
                            json!({
                                "threadId": session_id,
                                "items": [
                                    {
                                        "type": "message",
                                        "role": "user",
                                        "content": [
                                            {
                                                "type": "input_text",
                                                "text": input_text
                                            }
                                        ]
                                    }
                                ]
                            }),
                            Duration::from_secs(8),
                            false,
                        )
                        .await
                        .map_err(|inject_error| {
                            api_error(
                                StatusCode::BAD_GATEWAY,
                                format!(
                                    "Failed to deliver computer input: MCP call failed: {error}; inject fallback failed: {inject_error}"
                                ),
                            )
                        })?;
                    routed = "threadInject";
                }
            }
        }
    }

    emit_session_notification(
        state,
        profile_id,
        session_id,
        json!({
            "kind": "notification",
            "method": "codex-webui/computerInput",
            "params": {
                "threadId": session_id,
                "input": input,
                "routed": routed,
                "updatedAt": now_unix_ms()
            }
        }),
    )
    .await;

    Ok(json!({
        "ok": true,
        "routed": routed,
        "upstream": upstream
    }))
}
