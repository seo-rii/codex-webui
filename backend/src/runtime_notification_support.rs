use super::*;

const RUNTIME_ACTIVITY_RECONCILE_INTERVAL_SECS: u64 = 15;
const RUNTIME_ACTIVITY_RECONCILE_LIMIT: usize = 8;
const RUNTIME_ACTIVITY_RECONCILE_TIMEOUT_MS: u64 = 1_000;
const RUNTIME_ACTIVITY_LOCAL_EVIDENCE_FRESH_MS: u64 = 60_000;
const TERMINAL_TURN_TOMBSTONE_TTL: Duration = Duration::from_secs(30 * 60);
const TERMINAL_TURN_TOMBSTONE_LIMIT: usize = 4_096;

fn terminal_turn_tombstone_key(runtime_key: &str, turn_id: &str) -> String {
    format!("{runtime_key}\0{turn_id}")
}

async fn remember_terminal_turn(state: &AppState, runtime_key: &str, turn_id: &str) {
    let now = Instant::now();
    let mut terminal_turns = state.recent_terminal_turns.lock().await;
    terminal_turns.retain(|_, observed_at| {
        now.saturating_duration_since(*observed_at) <= TERMINAL_TURN_TOMBSTONE_TTL
    });
    if terminal_turns.len() >= TERMINAL_TURN_TOMBSTONE_LIMIT
        && let Some(oldest_key) = terminal_turns
            .iter()
            .min_by_key(|(_, observed_at)| **observed_at)
            .map(|(key, _)| key.clone())
    {
        terminal_turns.remove(&oldest_key);
    }
    terminal_turns.insert(terminal_turn_tombstone_key(runtime_key, turn_id), now);
}

pub(crate) async fn terminal_turn_was_recent(
    state: &AppState,
    runtime_key: &str,
    turn_id: &str,
) -> bool {
    let now = Instant::now();
    let mut terminal_turns = state.recent_terminal_turns.lock().await;
    terminal_turns.retain(|_, observed_at| {
        now.saturating_duration_since(*observed_at) <= TERMINAL_TURN_TOMBSTONE_TTL
    });
    terminal_turns.contains_key(&terminal_turn_tombstone_key(runtime_key, turn_id))
}

#[derive(Default)]
struct RuntimeActivityReconcileSchedule {
    cursor: Option<String>,
}

impl RuntimeActivityReconcileSchedule {
    fn select(&mut self, mut candidates: Vec<String>, limit: usize) -> Vec<String> {
        candidates.sort_unstable();
        candidates.dedup();
        if candidates.is_empty() || limit == 0 {
            self.cursor = None;
            return Vec::new();
        }

        let start = self
            .cursor
            .as_ref()
            .map(|cursor| candidates.partition_point(|candidate| candidate <= cursor))
            .unwrap_or(0);
        let selected = (0..limit.min(candidates.len()))
            .map(|offset| candidates[(start + offset) % candidates.len()].clone())
            .collect::<Vec<_>>();
        self.cursor = selected.last().cloned();
        selected
    }
}

struct RuntimeActivityReconcileScheduleEntry {
    owner: std::sync::Weak<tokio::sync::Mutex<HashMap<String, String>>>,
    schedule: RuntimeActivityReconcileSchedule,
}

static RUNTIME_ACTIVITY_RECONCILE_SCHEDULES: std::sync::LazyLock<
    std::sync::Mutex<HashMap<(usize, String), RuntimeActivityReconcileScheduleEntry>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

fn select_runtime_activity_reconcile_candidates(
    state: &AppState,
    resolved_profile_id: &str,
    candidates: Vec<String>,
) -> Vec<String> {
    let owner_id = Arc::as_ptr(&state.active_turns) as usize;
    let key = (owner_id, resolved_profile_id.to_string());
    let mut schedules = RUNTIME_ACTIVITY_RECONCILE_SCHEDULES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    schedules.retain(|_, entry| entry.owner.upgrade().is_some());
    let entry = schedules
        .entry(key)
        .or_insert_with(|| RuntimeActivityReconcileScheduleEntry {
            owner: Arc::downgrade(&state.active_turns),
            schedule: RuntimeActivityReconcileSchedule::default(),
        });
    entry
        .schedule
        .select(candidates, RUNTIME_ACTIVITY_RECONCILE_LIMIT)
}

pub(crate) async fn enqueue_profile_notification(
    state: &AppState,
    profile_id: &str,
    notification_type: &str,
    session_id: Option<&str>,
    payload: Value,
) {
    if !is_valid_notification_event_type(notification_type) {
        return;
    }

    let (enabled, notification_settings) = match with_ui_state_read(state, profile_id, |ui_state| {
        let notification_settings = normalize_notification_settings_value(
            ui_state
                .get("notifications")
                .and_then(|value| value.get("settings")),
        );
        let enabled_event_types = notification_settings
            .get("enabledEventTypes")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_else(|| {
                default_notification_settings_value()["enabledEventTypes"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
            });
        Ok((
            enabled_event_types
                .iter()
                .filter_map(Value::as_str)
                .any(|entry| entry == notification_type),
            notification_settings,
        ))
    })
    .await
    {
        Ok(result) => result,
        Err(_) => (false, default_notification_settings_value()),
    };
    if !enabled {
        return;
    }

    let session_name = if let Some(session_id) = session_id {
        build_session_summary_payload(state, profile_id, session_id, None, None)
            .await
            .ok()
            .and_then(|summary| summary.get("name").cloned())
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };

    let mut notification = json!({
        "id": Uuid::new_v4().to_string(),
        "type": notification_type,
        "createdAt": now_unix_ms(),
        "readAt": Value::Null,
        "sessionId": session_id.map(Value::from).unwrap_or(Value::Null),
        "sessionName": session_name,
        "payload": payload
    });
    compact_stored_notification(&mut notification);

    let unread_count = match with_ui_state_write(state, profile_id, |ui_state| {
        let Some(items) = ui_state
            .get_mut("notifications")
            .and_then(Value::as_object_mut)
            .and_then(|notifications| notifications.get_mut("items"))
            .and_then(Value::as_array_mut)
        else {
            return Err(api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "notifications state is missing",
            ));
        };

        for existing in items.iter_mut() {
            compact_stored_notification(existing);
        }
        items.insert(0, notification.clone());
        if items.len() > 200 {
            items.truncate(200);
        }
        Ok(unread_notification_count(items))
    })
    .await
    {
        Ok(unread_count) => unread_count,
        Err(_) => return,
    };

    emit_profile_global_notification(
        state,
        profile_id,
        json!({
            "kind": "notification",
            "method": "codex-webui/notificationAdded",
            "params": {
                "notification": notification,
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

    let delivery_state = state.clone();
    let delivery_profile_id = profile_id.to_string();
    tokio::spawn(async move {
        deliver_notification_webhooks(
            delivery_state,
            delivery_profile_id,
            notification,
            notification_settings,
        )
        .await;
    });
}

pub(crate) fn notification_webhook_deliveries(
    notification: &Value,
    settings: &Value,
) -> Vec<(String, Value)> {
    let mut deliveries = Vec::new();
    if let Some(url) = settings
        .get("webhookUrl")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        deliveries.push((
            url.to_string(),
            json!({
                "event": notification.get("type").cloned().unwrap_or(Value::Null),
                "notification": notification
            }),
        ));
    }
    if let Some(url) = settings
        .get("slackWebhookUrl")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let event_type = notification
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("notification");
        let session_name = notification
            .get("sessionName")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .unwrap_or("Codex WebUI");
        deliveries.push((
            url.to_string(),
            json!({
                "text": format!("{event_type}: {session_name}"),
                "codexWebui": {
                    "event": event_type,
                    "notification": notification
                }
            }),
        ));
    }
    deliveries
}

async fn deliver_notification_webhooks(
    state: AppState,
    profile_id: String,
    notification: Value,
    settings: Value,
) {
    for (url, payload) in notification_webhook_deliveries(&notification, &settings) {
        let field = if settings
            .get("slackWebhookUrl")
            .and_then(Value::as_str)
            .is_some_and(|candidate| candidate.trim() == url)
        {
            "slackWebhookUrl"
        } else {
            "webhookUrl"
        };
        let pinned_addrs = match resolve_notification_webhook_public_addrs(
            &state.config,
            &url,
            field,
        )
        .await
        {
            Ok(pinned_addrs) => pinned_addrs,
            Err(error) => {
                record_notification_webhook_failure(
                    &state,
                    &profile_id,
                    &notification,
                    field,
                    &error.message,
                )
                .await;
                append_runtime_error_log(
                    &state.config,
                    "notification-webhook",
                    "webhook delivery skipped invalid URL",
                    json!({
                        "profileId": profile_id,
                        "notificationId": notification.get("id").cloned().unwrap_or(Value::Null),
                        "eventType": notification.get("type").cloned().unwrap_or(Value::Null),
                        "field": field,
                        "error": redact_user_facing_error(&error.message)
                    }),
                );
                continue;
            }
        };
        if let Err(error) =
            send_notification_webhook_with_retries(&state, &url, &payload, pinned_addrs).await
        {
            record_notification_webhook_failure(
                &state,
                &profile_id,
                &notification,
                field,
                &error.to_string(),
            )
            .await;
            append_runtime_error_log(
                &state.config,
                "notification-webhook",
                "webhook delivery failed",
                json!({
                    "profileId": profile_id,
                    "notificationId": notification.get("id").cloned().unwrap_or(Value::Null),
                    "eventType": notification.get("type").cloned().unwrap_or(Value::Null),
                    "url": redact_user_facing_error(&url),
                    "error": redact_user_facing_error(&error.to_string())
                }),
            );
        }
    }
}

async fn send_notification_webhook_with_retries(
    state: &AppState,
    url: &str,
    payload: &Value,
    pinned_addrs: Option<(String, Vec<std::net::SocketAddr>)>,
) -> Result<()> {
    let http = if let Some((host, addrs)) = pinned_addrs {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(10))
            .resolve_to_addrs(&host, &addrs)
            .build()
            .context("failed to build pinned webhook client")?
    } else {
        state.http.clone()
    };
    let mut last_error: Option<anyhow::Error> = None;
    for (attempt, delay_ms) in [0_u64, 500, 2_000].into_iter().enumerate() {
        if delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
        match http.post(url).json(payload).send().await {
            Ok(response) if response.status().is_success() => return Ok(()),
            Ok(response) => {
                last_error = Some(anyhow!(
                    "webhook returned HTTP {} on attempt {}",
                    response.status(),
                    attempt + 1
                ));
            }
            Err(error) => {
                last_error = Some(anyhow!(
                    "webhook request failed on attempt {}: {}",
                    attempt + 1,
                    error
                ));
            }
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow!("webhook delivery failed")))
}

pub(crate) async fn emit_runtime_profile_config_updated(state: &AppState, profile_id: &str) {
    let resolved_profile_id = resolve_runtime_profile_entry(&state.config, profile_id)
        .0
        .to_string();
    let state_for_task = state.clone();
    let profile_id = profile_id.to_string();
    let handle = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(180)).await;
        let (shutdown_available, _) = system_shutdown_capability(&state_for_task.config).await;
        let (shutdown_after_queue_completes, scheduled_shutdown, scheduled_shutdown_blocked_reason) =
            match with_ui_state_read(&state_for_task, &profile_id, |ui_state| {
                Ok((
                    ui_state
                        .get("global")
                        .and_then(|value| value.get("shutdownAfterQueueCompletes"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    ui_state
                        .get("global")
                        .and_then(|value| value.get("scheduledShutdown"))
                        .cloned()
                        .unwrap_or(Value::Null),
                    ui_state
                        .get("global")
                        .and_then(|value| value.get("scheduledShutdownBlockedReason"))
                        .cloned()
                        .unwrap_or(Value::Null),
                ))
            })
            .await
            {
                Ok(values) => values,
                Err(_) => return,
            };

        let next_scheduled_shutdown = if shutdown_available
            && scheduled_shutdown
                .get("scheduledFor")
                .and_then(Value::as_u64)
                .is_some_and(|value| value > now_unix_ms())
        {
            scheduled_shutdown
        } else {
            Value::Null
        };
        let paused_queues = list_resume_pending_queues_payload(&state_for_task, &profile_id)
            .await
            .unwrap_or_else(|_| json!([]));

        emit_profile_config_updated(
            &state_for_task,
            &profile_id,
            json!({
                "systemShutdown": {
                    "available": shutdown_available,
                    "delaySeconds": state_for_task.config.system_shutdown_delay_seconds,
                    "armed": state_for_task.config.system_shutdown_enabled
                        && shutdown_after_queue_completes
                },
                "startup": {
                    "pausedQueues": paused_queues,
                    "scheduledShutdown": next_scheduled_shutdown,
                    "scheduledShutdownBlockedReason": scheduled_shutdown_blocked_reason
                }
            }),
        )
        .await;
    });
    let mut tasks = state.runtime_config_update_tasks.lock().await;
    if let Some(existing) = tasks.insert(resolved_profile_id, handle) {
        existing.abort();
    }
}

fn notification_thread_id(method: &str, params: &Value) -> Option<Arc<str>> {
    params
        .get("threadId")
        .or_else(|| params.get("thread_id"))
        .or_else(|| params.get("sessionId"))
        .or_else(|| params.get("session_id"))
        .and_then(Value::as_str)
        .map(Arc::from)
        .or_else(|| {
            method
                .starts_with("thread/")
                .then(|| {
                    params
                        .get("thread")
                        .and_then(|thread| thread.get("id"))
                        .and_then(Value::as_str)
                        .map(Arc::from)
                })
                .flatten()
        })
}

fn notification_thread_name(params: &Value) -> Option<String> {
    ["threadName", "thread_name", "name", "title"]
        .iter()
        .find_map(|key| params.get(*key).and_then(value_text))
        .or_else(|| {
            params.get("thread").and_then(|thread| {
                ["threadName", "thread_name", "name", "title"]
                    .iter()
                    .find_map(|key| thread.get(*key).and_then(value_text))
            })
        })
}

pub(crate) fn notification_turn_id(params: &Value) -> Option<String> {
    params
        .get("turnId")
        .or_else(|| params.get("turn_id"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            params
                .get("turn")
                .and_then(|turn| turn.get("id"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
}

pub(crate) fn notification_method_is_stream_delta(method: &str) -> bool {
    matches!(
        method,
        "item/agentMessage/delta"
            | "item/plan/delta"
            | "item/reasoning/textDelta"
            | "item/reasoning/summaryTextDelta"
            | "item/commandExecution/outputDelta"
            | "thread/realtime/transcript/delta"
    )
}

pub(crate) fn runtime_status_from_codex_thread_status(status: &str) -> &str {
    match status {
        "active" | "running" => "running",
        "idle" | "completed" => "completed",
        "systemError" | "system_error" | "failed" | "error" => "failed",
        "notLoaded" | "not_loaded" | "unknown" => "stopped",
        other => other,
    }
}

#[cfg(test)]
mod runtime_activity_reconcile_schedule_tests {
    use super::*;

    #[test]
    fn runtime_reconcile_round_robin_does_not_starve_candidates_past_limit() {
        let candidates = (0..12)
            .map(|index| format!("thread-{index:02}"))
            .collect::<Vec<_>>();
        let mut schedule = RuntimeActivityReconcileSchedule::default();

        let first = schedule.select(candidates.clone(), RUNTIME_ACTIVITY_RECONCILE_LIMIT);
        let second = schedule.select(candidates.clone(), RUNTIME_ACTIVITY_RECONCILE_LIMIT);

        assert_eq!(first, candidates[..8]);
        assert_eq!(second[..4], candidates[8..]);
        let seen = first.into_iter().chain(second).collect::<HashSet<_>>();
        assert_eq!(seen.len(), candidates.len());
        assert!(candidates.iter().all(|candidate| seen.contains(candidate)));
    }
}

async fn session_has_cached_runtime_activity(state: &AppState, runtime_key: &str) -> bool {
    state.active_turns.lock().await.contains_key(runtime_key)
        || state.pending_turn_starts.lock().await.contains(runtime_key)
}

async fn mark_runtime_session_attention(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    attention_reason: &str,
    reason: &str,
) {
    let _ = with_ui_state_write(state, profile_id, |ui_state| {
        let Some(highlights_by_thread_id) = ui_state
            .get_mut("highlightsByThreadId")
            .and_then(Value::as_object_mut)
        else {
            return Err(api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "highlight state is missing",
            ));
        };
        highlights_by_thread_id.insert(
            session_id.to_string(),
            json!({
                "kind": "attention",
                "at": now_unix_ms(),
                "reason": attention_reason
            }),
        );
        Ok(())
    })
    .await;
    emit_profile_global_notification(
        state,
        profile_id,
        json!({
            "kind": "notification",
            "method": "codex-webui/sessionAttention",
            "params": {
                "sessionId": session_id,
                "reason": attention_reason,
                "message": reason
            }
        }),
    )
    .await;
    let notification_type = "sessionAttention";
    let enabled = with_ui_state_read(state, profile_id, |ui_state| {
        let notification_settings = normalize_notification_settings_value(
            ui_state
                .get("notifications")
                .and_then(|value| value.get("settings")),
        );
        let enabled_event_types = notification_settings
            .get("enabledEventTypes")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_else(|| {
                default_notification_settings_value()["enabledEventTypes"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
            });
        Ok(enabled_event_types
            .iter()
            .filter_map(Value::as_str)
            .any(|entry| entry == notification_type))
    })
    .await
    .unwrap_or(false);
    if !enabled {
        return;
    }

    let notification = json!({
        "id": Uuid::new_v4().to_string(),
        "type": notification_type,
        "createdAt": now_unix_ms(),
        "readAt": Value::Null,
        "sessionId": session_id,
        "sessionName": Value::Null,
        "payload": {
            "reason": attention_reason,
            "message": reason
        }
    });
    let unread_count = match with_ui_state_write(state, profile_id, |ui_state| {
        let Some(items) = ui_state
            .get_mut("notifications")
            .and_then(Value::as_object_mut)
            .and_then(|notifications| notifications.get_mut("items"))
            .and_then(Value::as_array_mut)
        else {
            return Err(api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "notifications state is missing",
            ));
        };
        items.insert(0, notification.clone());
        if items.len() > 200 {
            items.truncate(200);
        }
        Ok(unread_notification_count(items))
    })
    .await
    {
        Ok(unread_count) => unread_count,
        Err(_) => return,
    };
    emit_profile_global_notification(
        state,
        profile_id,
        json!({
            "kind": "notification",
            "method": "codex-webui/notificationAdded",
            "params": {
                "notification": notification,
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

pub(crate) async fn clear_profile_runtime_activity_after_app_server_exit(
    state: &AppState,
    profile_id: &str,
    reason: Option<&str>,
) -> Vec<String> {
    let resolved_profile_id = resolve_runtime_profile_entry(&state.config, profile_id)
        .0
        .to_string();
    let runtime_key_prefix = format!("profile::{resolved_profile_id}::session-runtime::");
    let now_ms = now_unix_ms();
    let reason_value = reason
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(Value::from)
        .unwrap_or(Value::Null);
    let mut affected_session_ids = HashSet::new();

    {
        let mut active_turns = state.active_turns.lock().await;
        let stale_keys = active_turns
            .keys()
            .filter(|key| key.starts_with(&runtime_key_prefix))
            .cloned()
            .collect::<Vec<_>>();
        for key in stale_keys {
            active_turns.remove(&key);
            if let Some(session_id) = key.strip_prefix(&runtime_key_prefix) {
                affected_session_ids.insert(session_id.to_string());
            }
        }
    }
    {
        let mut pending_turn_starts = state.pending_turn_starts.lock().await;
        let stale_keys = pending_turn_starts
            .iter()
            .filter(|key| key.starts_with(&runtime_key_prefix))
            .cloned()
            .collect::<Vec<_>>();
        for key in stale_keys {
            pending_turn_starts.remove(&key);
            if let Some(session_id) = key.strip_prefix(&runtime_key_prefix) {
                affected_session_ids.insert(session_id.to_string());
            }
        }
    }

    let runtime_status_session_ids = with_ui_state_write_debounced(state, profile_id, |ui_state| {
        let Some(runtime_status_by_thread_id) = ui_state
            .get_mut("runtimeStatusByThreadId")
            .and_then(Value::as_object_mut)
        else {
            return Err(api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "runtime status state is missing",
            ));
        };
        let mut changed_session_ids = Vec::new();
        for (session_id, status_value) in runtime_status_by_thread_id.iter_mut() {
            let status = normalized_thread_status(Some(status_value));
            if !status.as_deref().is_some_and(is_live_thread_status) {
                continue;
            }
            *status_value = json!({
                "status": "failed",
                "updatedAt": now_ms,
                "reason": reason_value.clone(),
            });
            changed_session_ids.push(session_id.clone());
        }
        let changed = !changed_session_ids.is_empty();
        Ok((changed_session_ids, changed))
    })
    .await
    .unwrap_or_default();
    affected_session_ids.extend(runtime_status_session_ids);

    let affected_session_ids = affected_session_ids.into_iter().collect::<Vec<_>>();
    for session_id in &affected_session_ids {
        clear_session_pending_requests(state, profile_id, session_id).await;
        complete_active_automation_runs_for_session(
            state,
            profile_id,
            session_id,
            "failed",
            Some(reason_value.as_str().unwrap_or("codex app-server exited")),
        )
        .await;
        emit_session_notification(
            state,
            profile_id,
            session_id,
            json!({
                "kind": "notification",
                "method": "thread/status/changed",
                "params": {
                    "threadId": session_id,
                    "status": "failed",
                    "reason": reason_value.clone(),
                }
            }),
        )
        .await;
        mark_runtime_session_attention(
            state,
            profile_id,
            session_id,
            "stopped",
            reason_value.as_str().unwrap_or("codex app-server exited"),
        )
        .await;
    }
    affected_session_ids
}

pub(crate) async fn clear_runtime_activity_after_app_server_client_exit(
    state: &AppState,
    profile_id: &str,
    client_key: &str,
    expected_client_instance_id: Option<u64>,
    reason: Option<&str>,
) -> Vec<String> {
    let resolved_profile_id = resolve_runtime_profile_entry(&state.config, profile_id)
        .0
        .to_string();
    if let Some(expected_client_instance_id) = expected_client_instance_id
        && state
            .app_servers
            .client_instance_id(&resolved_profile_id, client_key)
            .await
            != Some(expected_client_instance_id)
    {
        return Vec::new();
    }
    let now_ms = now_unix_ms();
    let reason_value = reason
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(Value::from)
        .unwrap_or(Value::Null);
    let mut assigned_session_ids =
        session_ids_for_app_server_client(state, &resolved_profile_id, client_key).await;
    let runtime_key_prefix = format!("profile::{resolved_profile_id}::session-runtime::");
    {
        let pending_requests = state.pending_server_requests.lock().await;
        for (runtime_key, entries) in pending_requests.iter() {
            if entries.values().any(|entry| entry.client_key == client_key) {
                if let Some(session_id) = runtime_key.strip_prefix(&runtime_key_prefix) {
                    assigned_session_ids.insert(session_id.to_string());
                }
            }
        }
    }
    {
        let assignments = state.session_app_server_assignments.lock().await;
        let queue_dispatching = state.queue_dispatching.lock().await;
        for runtime_key in queue_dispatching.iter() {
            let Some(session_id) = runtime_key.strip_prefix(&runtime_key_prefix) else {
                continue;
            };
            let assigned_client_key = assignments
                .get(runtime_key)
                .map(String::as_str)
                .unwrap_or(resolved_profile_id.as_str());
            if assigned_client_key == client_key {
                assigned_session_ids.insert(session_id.to_string());
            }
        }
    }
    let mut affected_session_ids = HashSet::new();

    if let Some(expected_client_instance_id) = expected_client_instance_id
        && state
            .app_servers
            .client_instance_id(&resolved_profile_id, client_key)
            .await
            != Some(expected_client_instance_id)
    {
        return Vec::new();
    }

    {
        let mut active_turns = state.active_turns.lock().await;
        for session_id in &assigned_session_ids {
            if active_turns
                .remove(&runtime_session_key(&resolved_profile_id, session_id))
                .is_some()
            {
                affected_session_ids.insert(session_id.clone());
            }
        }
    }
    {
        let mut pending_turn_starts = state.pending_turn_starts.lock().await;
        for session_id in &assigned_session_ids {
            if pending_turn_starts.remove(&runtime_session_key(&resolved_profile_id, session_id)) {
                affected_session_ids.insert(session_id.clone());
            }
        }
    }
    {
        let pending_requests = state.pending_server_requests.lock().await;
        let queue_dispatching = state.queue_dispatching.lock().await;
        for session_id in &assigned_session_ids {
            let runtime_key = runtime_session_key(&resolved_profile_id, session_id);
            if pending_requests
                .get(&runtime_key)
                .is_some_and(|entries| !entries.is_empty())
                || queue_dispatching.contains(&runtime_key)
            {
                affected_session_ids.insert(session_id.clone());
            }
        }
    }

    let status_session_ids = with_ui_state_write(state, profile_id, |ui_state| {
        let Some(runtime_status_by_thread_id) = ui_state
            .get_mut("runtimeStatusByThreadId")
            .and_then(Value::as_object_mut)
        else {
            return Err(api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "runtime status state is missing",
            ));
        };
        let mut changed_session_ids = Vec::new();
        for session_id in &affected_session_ids {
            let Some(status_value) = runtime_status_by_thread_id.get_mut(session_id) else {
                continue;
            };
            let status = normalized_thread_status(Some(status_value));
            if !status.as_deref().is_some_and(is_live_thread_status) {
                continue;
            }
            *status_value = json!({
                "status": "failed",
                "updatedAt": now_ms,
                "reason": reason_value.clone(),
            });
            changed_session_ids.push(session_id.clone());
        }
        Ok(changed_session_ids)
    })
    .await
    .unwrap_or_default();
    affected_session_ids.extend(status_session_ids);

    let mut affected_session_ids = affected_session_ids.into_iter().collect::<Vec<_>>();
    affected_session_ids.sort();
    let mut assigned_session_ids = assigned_session_ids.into_iter().collect::<Vec<_>>();
    assigned_session_ids.sort();
    clear_app_server_assignments_for_sessions(state, profile_id, &assigned_session_ids).await;
    for session_id in &affected_session_ids {
        clear_session_pending_requests(state, profile_id, session_id).await;
        complete_active_automation_runs_for_session(
            state,
            profile_id,
            session_id,
            "failed",
            Some(reason_value.as_str().unwrap_or("codex app-server exited")),
        )
        .await;
        emit_session_notification(
            state,
            profile_id,
            session_id,
            json!({
                "kind": "notification",
                "method": "thread/status/changed",
                "params": {
                    "threadId": session_id,
                    "status": "failed",
                    "reason": reason_value.clone(),
                }
            }),
        )
        .await;
        mark_runtime_session_attention(
            state,
            profile_id,
            session_id,
            "stopped",
            reason_value.as_str().unwrap_or("codex app-server exited"),
        )
        .await;
    }
    affected_session_ids
}

pub(crate) async fn clear_stale_session_runtime_activity_if_app_server_missing(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    stale_after_ms: u64,
    reason: &str,
) -> bool {
    let resolved_profile_id = resolve_runtime_profile_entry(&state.config, profile_id).0;
    let client_key = app_server_client_key_for_session(state, profile_id, session_id).await;
    if state
        .app_servers
        .client_key_has_active_process(&resolved_profile_id, &client_key)
        .await
    {
        return false;
    }

    let status_is_stale =
        with_ui_state_read(state, profile_id, |ui_state| {
            Ok(ui_state
                .get("runtimeStatusByThreadId")
                .and_then(Value::as_object)
                .and_then(|entries| entries.get(session_id))
                .is_some_and(|status| {
                    normalized_thread_status(Some(status))
                        .as_deref()
                        .is_some_and(is_live_thread_status)
                        && status.get("updatedAt").and_then(Value::as_u64).is_some_and(
                            |updated_at| now_unix_ms().saturating_sub(updated_at) >= stale_after_ms,
                        )
                }))
        })
        .await
        .unwrap_or(false);
    if !status_is_stale {
        return false;
    }

    let expected_active_turn_id = state
        .active_turns
        .lock()
        .await
        .get(&runtime_session_key(&resolved_profile_id, session_id))
        .cloned();
    let reconciled = mark_runtime_session_terminal_after_reconcile(
        state,
        profile_id,
        session_id,
        expected_active_turn_id.as_deref(),
        true,
        "failed",
        reason,
    )
    .await;
    if reconciled {
        clear_app_server_assignments_for_sessions(state, profile_id, &[session_id.to_string()])
            .await;
    }
    reconciled
}

async fn cached_runtime_session_ids(state: &AppState, profile_id: &str) -> Vec<String> {
    let resolved_profile_id = resolve_runtime_profile_entry(&state.config, profile_id)
        .0
        .to_string();
    let runtime_key_prefix = format!("profile::{resolved_profile_id}::session-runtime::");
    let mut session_ids = HashSet::new();
    {
        let active_turns = state.active_turns.lock().await;
        for key in active_turns.keys() {
            let Some(session_id) = key.strip_prefix(&runtime_key_prefix) else {
                continue;
            };
            session_ids.insert(session_id.to_string());
        }
    }
    {
        let pending_turn_starts = state.pending_turn_starts.lock().await;
        for key in pending_turn_starts.iter() {
            let Some(session_id) = key.strip_prefix(&runtime_key_prefix) else {
                continue;
            };
            session_ids.insert(session_id.to_string());
        }
    }
    let live_status_session_ids = with_ui_state_read(state, profile_id, |ui_state| {
        Ok(ui_state
            .get("runtimeStatusByThreadId")
            .and_then(Value::as_object)
            .map(|statuses| {
                statuses
                    .iter()
                    .filter_map(|(session_id, status_value)| {
                        normalized_thread_status(Some(status_value))
                            .as_deref()
                            .is_some_and(is_live_thread_status)
                            .then_some(session_id.clone())
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default())
    })
    .await
    .unwrap_or_default();
    for session_id in live_status_session_ids {
        session_ids.insert(session_id);
    }
    let mut session_ids = session_ids.into_iter().collect::<Vec<_>>();
    session_ids.sort_unstable();
    session_ids
}

async fn mark_runtime_session_terminal_after_reconcile(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    expected_active_turn_id: Option<&str>,
    clear_pending_start: bool,
    status: &str,
    reason: &str,
) -> bool {
    let resolved_profile_id = resolve_runtime_profile_entry(&state.config, profile_id)
        .0
        .to_string();
    let runtime_key = runtime_session_key(&resolved_profile_id, session_id);
    let session_lock = session_operation_lock(state, &resolved_profile_id, session_id).await;
    let _session_guard = session_lock.lock().await;
    {
        let mut pending_turn_starts = state.pending_turn_starts.lock().await;
        if pending_turn_starts.contains(&runtime_key) {
            if !clear_pending_start {
                return false;
            }
            pending_turn_starts.remove(&runtime_key);
        }
    }
    let current_active_turn_id = state.active_turns.lock().await.get(&runtime_key).cloned();
    if current_active_turn_id.as_deref() != expected_active_turn_id {
        return false;
    }
    if let Some(expected_active_turn_id) = expected_active_turn_id {
        remember_terminal_turn(state, &runtime_key, expected_active_turn_id).await;
        state.active_turns.lock().await.remove(&runtime_key);
    }
    let status_changed = with_ui_state_write_debounced(state, profile_id, |ui_state| {
        let Some(runtime_status_by_thread_id) = ui_state
            .get_mut("runtimeStatusByThreadId")
            .and_then(Value::as_object_mut)
        else {
            return Err(api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "runtime status state is missing",
            ));
        };
        if runtime_status_by_thread_id
            .get(session_id)
            .and_then(|entry| normalized_thread_status(Some(entry)))
            .as_deref()
            == Some(status)
        {
            return Ok((false, false));
        }
        runtime_status_by_thread_id.insert(
            session_id.to_string(),
            json!({
                "status": status,
                "updatedAt": now_unix_ms(),
                "reason": reason
            }),
        );
        Ok((true, true))
    })
    .await
    .unwrap_or(false);
    if !status_changed {
        return true;
    }
    if matches!(
        status,
        "completed" | "failed" | "error" | "cancelled" | "canceled" | "aborted"
    ) {
        let (automation_status, automation_error) = automation_status_for_thread_status(status);
        let automation_error = if status == "completed" {
            None
        } else {
            automation_error.as_deref().or(Some(reason))
        };
        complete_active_automation_runs_for_session(
            state,
            profile_id,
            session_id,
            &automation_status,
            automation_error,
        )
        .await;
    }
    clear_session_pending_requests(state, profile_id, session_id).await;
    emit_session_notification(
        state,
        profile_id,
        session_id,
        json!({
            "kind": "notification",
            "method": "thread/status/changed",
            "params": {
                "threadId": session_id,
                "status": status,
                "reason": reason
            }
        }),
    )
    .await;
    if status == "failed" {
        mark_runtime_session_attention(state, profile_id, session_id, "failed", reason).await;
    }
    emit_session_summary_updated(state, profile_id, session_id, None, Some(status)).await;
    if matches!(status, "completed" | "stopped") {
        if status == "completed" {
            maybe_schedule_global_shutdown(state, profile_id, None).await;
        }
        spawn_queue_drain(state, profile_id, session_id);
    }
    true
}

pub(crate) async fn reconcile_lost_runtime_activity_for_profile(
    state: &AppState,
    profile_id: &str,
) -> Vec<String> {
    let resolved_profile_id = resolve_runtime_profile_entry(&state.config, profile_id)
        .0
        .to_string();
    if !state
        .app_servers
        .profile_has_active_process(&resolved_profile_id)
        .await
    {
        let affected_session_ids = clear_profile_runtime_activity_after_app_server_exit(
            state,
            profile_id,
            Some("codex app-server is not running"),
        )
        .await;
        for session_id in &affected_session_ids {
            emit_session_summary_updated(state, profile_id, session_id, None, Some("failed")).await;
        }
        return affected_session_ids;
    }

    let session_ids = select_runtime_activity_reconcile_candidates(
        state,
        &resolved_profile_id,
        cached_runtime_session_ids(state, profile_id).await,
    );
    if session_ids.is_empty() {
        return Vec::new();
    }
    let mut reconciled = Vec::new();
    for session_id in session_ids {
        if clear_stale_session_runtime_activity_if_app_server_missing(
            state,
            profile_id,
            &session_id,
            RUNTIME_ACTIVITY_RECONCILE_INTERVAL_SECS.saturating_mul(1_000),
            "codex app-server is not running",
        )
        .await
        {
            reconciled.push(session_id);
            continue;
        }
        let client = match app_server_client_for_session(state, profile_id, &session_id).await {
            Ok(client) => client,
            Err(_) => continue,
        };
        let runtime_key = runtime_session_key(&resolved_profile_id, &session_id);
        if state
            .pending_turn_starts
            .lock()
            .await
            .contains(&runtime_key)
        {
            continue;
        }
        let cached_turn_id = state.active_turns.lock().await.get(&runtime_key).cloned();
        let manager_owns_cached_turn = match cached_turn_id.as_deref() {
            Some(cached_turn_id) => client.has_active_turn_id(cached_turn_id).await,
            None => false,
        };
        if let Some(cached_turn_id) = cached_turn_id.as_deref()
            && let Ok(Some(local_evidence)) =
                read_local_rollout_runtime_evidence(state, profile_id, &session_id, cached_turn_id)
                    .await
        {
            if local_evidence.status != "running" {
                let active_turn_is_unchanged = state
                    .active_turns
                    .lock()
                    .await
                    .get(&runtime_key)
                    .is_some_and(|turn_id| turn_id == cached_turn_id);
                if active_turn_is_unchanged
                    && !state
                        .pending_turn_starts
                        .lock()
                        .await
                        .contains(&runtime_key)
                {
                    if mark_runtime_session_terminal_after_reconcile(
                        state,
                        profile_id,
                        &session_id,
                        Some(cached_turn_id),
                        false,
                        &local_evidence.status,
                        "the local rollout tail contains the terminal turn record",
                    )
                    .await
                    {
                        reconciled.push(session_id);
                        continue;
                    }
                }
            } else if local_evidence.modified_at_ms.is_some_and(|modified_at_ms| {
                now_unix_ms().saturating_sub(modified_at_ms)
                    < RUNTIME_ACTIVITY_LOCAL_EVIDENCE_FRESH_MS
            }) && manager_owns_cached_turn
            {
                continue;
            }
        }
        // Only probe when the fallback would need the entire turn history.
        let deadline = tokio::time::Instant::now()
            + Duration::from_millis(RUNTIME_ACTIVITY_RECONCILE_TIMEOUT_MS);
        if manager_owns_cached_turn
            && let Some(turn_id) = cached_turn_id.as_deref()
            && read_matching_active_turn(&client, &session_id, turn_id)
                .await
                .is_some()
        {
            continue;
        }
        let Some(remaining) = deadline.checked_duration_since(tokio::time::Instant::now()) else {
            continue;
        };
        let response = client
            .request_with_timeout(
                "thread/read",
                json!({
                    "threadId": session_id,
                    "includeTurns": manager_owns_cached_turn
                }),
                remaining,
                false,
            )
            .await;
        let Some(thread) = response.as_ref().ok().and_then(|value| value.get("thread")) else {
            continue;
        };
        let codex_status =
            normalized_thread_status(thread.get("status")).unwrap_or_else(|| "unknown".to_string());
        if thread
            .get("turns")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .and_then(active_turn_id_from_turns)
            .is_some()
        {
            continue;
        }
        let status = runtime_status_from_codex_thread_status(&codex_status);
        drop(response);
        if status == "running" {
            continue;
        }
        if state
            .pending_turn_starts
            .lock()
            .await
            .contains(&runtime_key)
        {
            continue;
        }
        if let Some(current_turn_id) = state.active_turns.lock().await.get(&runtime_key).cloned() {
            if cached_turn_id.as_deref() != Some(current_turn_id.as_str()) {
                continue;
            }
        }
        if state
            .pending_turn_starts
            .lock()
            .await
            .contains(&runtime_key)
        {
            continue;
        }
        let reason = match status {
            "completed" => "codex app-server reports the thread is idle",
            "failed" => "codex app-server reports a system error",
            _ => "codex app-server does not currently have the thread loaded",
        };
        if mark_runtime_session_terminal_after_reconcile(
            state,
            profile_id,
            &session_id,
            cached_turn_id.as_deref(),
            false,
            status,
            reason,
        )
        .await
        {
            reconciled.push(session_id);
        }
    }
    reconciled
}

async fn persist_runtime_session_status(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    status: &str,
    authoritative: bool,
) {
    let current_status = with_ui_state_read(state, profile_id, |ui_state| {
        Ok(ui_state
            .get("runtimeStatusByThreadId")
            .and_then(Value::as_object)
            .and_then(|entries| entries.get(session_id))
            .and_then(|entry| normalized_thread_status(Some(entry))))
    })
    .await
    .ok()
    .flatten();
    if current_status.as_deref() == Some(status) {
        return;
    }
    if status == "running"
        && !authoritative
        && matches!(
            current_status.as_deref(),
            Some("completed" | "failed" | "stopped" | "cancelled" | "canceled" | "aborted")
        )
    {
        let runtime_key = runtime_session_key(
            &resolve_runtime_profile_entry(&state.config, profile_id).0,
            session_id,
        );
        if !session_has_cached_runtime_activity(state, &runtime_key).await {
            return;
        }
    }
    let _ = with_ui_state_write_debounced(state, profile_id, |ui_state| {
        let Some(runtime_status_by_thread_id) = ui_state
            .get_mut("runtimeStatusByThreadId")
            .and_then(Value::as_object_mut)
        else {
            return Err(api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "runtime status state is missing",
            ));
        };
        if runtime_status_by_thread_id
            .get(session_id)
            .and_then(|entry| normalized_thread_status(Some(entry)))
            .as_deref()
            == Some(status)
        {
            return Ok(((), false));
        }
        runtime_status_by_thread_id.insert(
            session_id.to_string(),
            json!({
                "status": status,
                "updatedAt": now_unix_ms()
            }),
        );
        Ok(((), true))
    })
    .await;
}

pub(crate) async fn set_runtime_session_status(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    status: &str,
) {
    persist_runtime_session_status(state, profile_id, session_id, status, false).await;
}

async fn set_authoritative_runtime_session_status(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    status: &str,
) {
    persist_runtime_session_status(state, profile_id, session_id, status, true).await;
}

async fn read_confirmed_app_server_active_turn(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
) -> anyhow::Result<Option<String>> {
    let client = app_server_client_for_session(state, profile_id, session_id).await?;
    let response = client
        .request_with_timeout(
            "thread/read",
            json!({
                "threadId": session_id,
                "includeTurns": true
            }),
            Duration::from_millis(RUNTIME_ACTIVITY_RECONCILE_TIMEOUT_MS),
            false,
        )
        .await?;
    Ok(response
        .get("thread")
        .and_then(|thread| thread.get("turns"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .and_then(active_turn_id_from_turns))
}

async fn terminal_status_conflicts_with_live_turn(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    runtime_key: &str,
) -> bool {
    let has_pending_start = state.pending_turn_starts.lock().await.contains(runtime_key);
    let has_cached_active_turn = state.active_turns.lock().await.contains_key(runtime_key);
    let has_fresh_live_runtime_status = if has_pending_start || has_cached_active_turn {
        true
    } else {
        with_ui_state_read(state, profile_id, |ui_state| {
            Ok(ui_state
                .get("runtimeStatusByThreadId")
                .and_then(Value::as_object)
                .and_then(|entries| entries.get(session_id))
                .is_some_and(|entry| {
                    normalized_thread_status(Some(entry))
                        .as_deref()
                        .is_some_and(is_live_thread_status)
                        && entry.get("updatedAt").and_then(Value::as_u64).is_some_and(
                            |updated_at| {
                                now_unix_ms().saturating_sub(updated_at)
                                    < RUNTIME_ACTIVITY_RECONCILE_INTERVAL_SECS.saturating_mul(1_000)
                            },
                        )
                }))
        })
        .await
        .unwrap_or(false)
    };
    if !has_fresh_live_runtime_status {
        return false;
    }
    let active_turn_id =
        match read_confirmed_app_server_active_turn(state, profile_id, session_id).await {
            Ok(active_turn_id) => active_turn_id,
            Err(error) => {
                return is_unmaterialized_thread_error_message(&error.to_string())
                    || ((has_pending_start || has_cached_active_turn)
                        && (app_server_request_timed_out(&error)
                            || app_server_request_interrupted(&error)));
            }
        };
    if let Some(turn_id) = active_turn_id {
        state
            .active_turns
            .lock()
            .await
            .insert(runtime_key.to_string(), turn_id);
        return true;
    }
    false
}

#[cfg(test)]
pub(crate) async fn handle_profile_runtime_notification(
    state: &AppState,
    profile_id: &str,
    notification: &AppServerNotification,
) {
    handle_runtime_notification_for_session(
        state,
        profile_id,
        notification,
        notification_thread_id(&notification.method, &notification.params),
        None,
    )
    .await;
}

async fn handle_runtime_notification_for_session(
    state: &AppState,
    profile_id: &str,
    notification: &AppServerNotification,
    session_id: Option<Arc<str>>,
    client: Option<(&str, u64)>,
) {
    let Some(session_id) = session_id else {
        if matches!(
            notification.method.as_str(),
            "account/updated" | "account/rateLimits/updated"
        ) {
            let resolved_profile_id = resolve_runtime_profile_entry(&state.config, profile_id)
                .0
                .to_string();
            // Invalidate before publishing the event so a client refresh cannot
            // race the relay and receive the previous quota snapshot.
            state.quota_cache.lock().await.remove(&resolved_profile_id);
        }
        if let Some(event) = map_app_server_global_notification(notification) {
            emit_profile_global_notification(state, profile_id, event).await;
        }
        return;
    };
    let resolved_profile_id = resolve_runtime_profile_entry(&state.config, profile_id).0;
    let runtime_key = runtime_session_key(&resolved_profile_id, &session_id);
    let relay_key = session_relay_key(&resolved_profile_id, &session_id);
    let mut drain_queue_after_publish = false;
    let lifecycle_lock = matches!(
        notification.method.as_str(),
        "turn/started" | "turn/completed" | "thread/status/changed"
    )
    .then(|| session_operation_lock(state, &resolved_profile_id, &session_id));
    let lifecycle_lock = match lifecycle_lock {
        Some(lock) => Some(lock.await),
        None => None,
    };
    let lifecycle_guard = match lifecycle_lock.as_ref() {
        Some(lock) => Some(lock.lock().await),
        None => None,
    };
    // A session operation may have held the lock across a client replacement.
    let still_current = || async {
        match client {
            Some((key, id)) => {
                runtime_profile_monitor_instance_is_current(state, profile_id, key, id).await
            }
            None => true,
        }
    };
    if lifecycle_guard.is_some() && !still_current().await {
        return;
    }

    match notification.method.as_str() {
        "turn/started" => {
            if let Some(turn_id) = notification_turn_id(&notification.params) {
                state
                    .active_turns
                    .lock()
                    .await
                    .insert(runtime_key.clone(), turn_id);
            }
            set_authoritative_runtime_session_status(state, profile_id, &session_id, "running")
                .await;
            state.pending_turn_starts.lock().await.remove(&runtime_key);
            cancel_scheduled_shutdown_for_activity(state, profile_id).await;
            // A request can arrive while turn/start is still in flight.
            refresh_pending_request_highlight(state, profile_id, &session_id, &runtime_key).await;
        }
        "turn/completed" => {
            let turn_id = notification_turn_id(&notification.params);
            if let Some(turn_id) = turn_id.as_deref() {
                remember_terminal_turn(state, &runtime_key, turn_id).await;
            }
            let has_pending_start = state
                .pending_turn_starts
                .lock()
                .await
                .contains(&runtime_key);
            let mut active_turns = state.active_turns.lock().await;
            let active_turn_matches = turn_id
                .as_ref()
                .is_some_and(|turn_id| active_turns.get(&runtime_key) == Some(turn_id));
            if active_turn_matches || (turn_id.is_none() && !has_pending_start) {
                active_turns.remove(&runtime_key);
            }
            drop(active_turns);
            let has_active_turn = state.active_turns.lock().await.contains_key(&runtime_key);
            let still_active = has_active_turn || has_pending_start;
            if has_active_turn {
                set_runtime_session_status(state, profile_id, &session_id, "running").await;
            } else if !has_pending_start {
                set_runtime_session_status(state, profile_id, &session_id, "completed").await;
            }
            // An optional question can outlive its turn on the request stream.
            // A delayed completion must leave newer questions and approvals intact.
            clear_completed_turn_questions(
                state,
                profile_id,
                &session_id,
                turn_id.as_deref(),
                still_active,
            )
            .await;
            if still_active {
                refresh_pending_request_highlight(state, profile_id, &session_id, &runtime_key)
                    .await;
            } else {
                complete_active_automation_runs_for_session(
                    state,
                    profile_id,
                    &session_id,
                    "completed",
                    None,
                )
                .await;
                drain_queue_after_publish = true;
                maybe_schedule_global_shutdown(state, profile_id, turn_id.as_deref()).await;
                emit_profile_global_notification(
                    state,
                    profile_id,
                    json!({
                        "kind": "notification",
                        "method": "codex-webui/sessionAttention",
                        "params": {
                            "sessionId": session_id.as_ref(),
                            "reason": "completed"
                        }
                    }),
                )
                .await;
                enqueue_profile_notification(
                    state,
                    profile_id,
                    "sessionCompleted",
                    Some(&session_id),
                    json!({
                        "turnId": turn_id.clone().map(Value::String).unwrap_or(Value::Null)
                    }),
                )
                .await;
                if session_relay_has_subscribers(state, &relay_key).await {
                    set_session_highlight(state, profile_id, &session_id, None).await;
                } else {
                    set_session_highlight(
                        state,
                        profile_id,
                        &session_id,
                        Some(json!({
                            "kind": "completed",
                            "at": now_unix_ms()
                        })),
                    )
                    .await;
                }
            }
            if let Some(turn) = notification.params.get("turn") {
                spawn_language_bridge_response_translation_for_completed_turn(
                    state,
                    profile_id,
                    &session_id,
                    turn,
                )
                .await;
            }
            spawn_generated_session_title_for_completed_turn(
                state,
                profile_id,
                &session_id,
                notification.params.get("turn"),
            )
            .await;
        }
        method
            if matches!(
                method,
                "item/started"
                    | "item/completed"
                    | "item/agentMessage/delta"
                    | "item/plan/delta"
                    | "item/reasoning/textDelta"
                    | "item/reasoning/summaryTextDelta"
                    | "item/reasoning/summaryPartAdded"
                    | "item/commandExecution/outputDelta"
                    | "item/commandExecution/requestApproval"
                    | "item/fileChange/requestApproval"
                    | "item/permissions/requestApproval"
                    | "item/tool/call"
                    | "turn/plan/updated"
                    | "turn/diff/updated"
            ) =>
        {
            let active = state.active_turns.lock().await.contains_key(&runtime_key);
            if !active {
                if let Some(turn_id) = notification_turn_id(&notification.params)
                    && !terminal_turn_was_recent(state, &runtime_key, &turn_id).await
                {
                    let session_lock =
                        session_operation_lock(state, &resolved_profile_id, &session_id).await;
                    let _session_guard = session_lock.lock().await;
                    if !still_current().await {
                        return;
                    }
                    let active = state.active_turns.lock().await.contains_key(&runtime_key);
                    if !active && !terminal_turn_was_recent(state, &runtime_key, &turn_id).await {
                        let current_status = with_ui_state_read(state, profile_id, |ui_state| {
                            Ok(ui_state
                                .get("runtimeStatusByThreadId")
                                .and_then(Value::as_object)
                                .and_then(|entries| entries.get(session_id.as_ref()))
                                .and_then(|entry| normalized_thread_status(Some(entry))))
                        })
                        .await
                        .ok()
                        .flatten();
                        let terminal_completion = current_status.as_deref().is_some_and(|status| {
                            matches!(status, "completed" | "cancelled" | "canceled" | "aborted")
                        });
                        let confirmed_turn_id = if terminal_completion {
                            read_confirmed_app_server_active_turn(state, profile_id, &session_id)
                                .await
                                .ok()
                                .flatten()
                        } else {
                            Some(turn_id.clone())
                        };
                        if confirmed_turn_id.as_deref() == Some(turn_id.as_str()) {
                            state
                                .active_turns
                                .lock()
                                .await
                                .insert(runtime_key.clone(), turn_id);
                        }
                        if confirmed_turn_id.is_some()
                            && current_status.as_deref().is_some_and(|status| {
                                matches!(status, "failed" | "error" | "stopped" | "unknown")
                            })
                        {
                            set_authoritative_runtime_session_status(
                                state,
                                profile_id,
                                &session_id,
                                "running",
                            )
                            .await;
                        }
                    }
                }
            }
        }
        "thread/name/updated" => {
            let thread_name = notification_thread_name(&notification.params);
            if let Err(error) =
                save_session_title_metadata(state, profile_id, &session_id, thread_name.as_deref())
                    .await
            {
                warn!(
                    "failed to persist updated thread name for {profile_id}/{session_id}: {error}"
                );
            }
        }
        "thread/status/changed" => {
            let codex_status = normalized_thread_status(notification.params.get("status"))
                .unwrap_or_else(|| "unknown".to_string());
            let status = runtime_status_from_codex_thread_status(&codex_status).to_string();
            if status == "running" {
                let has_cached_activity =
                    session_has_cached_runtime_activity(state, &runtime_key).await;
                let current_status = with_ui_state_read(state, profile_id, |ui_state| {
                    Ok(ui_state
                        .get("runtimeStatusByThreadId")
                        .and_then(Value::as_object)
                        .and_then(|entries| entries.get(session_id.as_ref()))
                        .and_then(|entry| normalized_thread_status(Some(entry))))
                })
                .await
                .ok()
                .flatten();
                if !has_cached_activity
                    && current_status.as_deref().is_some_and(|current_status| {
                        matches!(
                            current_status,
                            "completed"
                                | "failed"
                                | "error"
                                | "stopped"
                                | "cancelled"
                                | "canceled"
                                | "aborted"
                        )
                    })
                {
                    let confirmed_active_turn_id =
                        read_confirmed_app_server_active_turn(state, profile_id, &session_id)
                            .await
                            .ok()
                            .flatten();
                    let Some(confirmed_active_turn_id) = confirmed_active_turn_id else {
                        return;
                    };
                    state
                        .active_turns
                        .lock()
                        .await
                        .insert(runtime_key.clone(), confirmed_active_turn_id);
                }
                set_authoritative_runtime_session_status(state, profile_id, &session_id, "running")
                    .await;
                cancel_scheduled_shutdown_for_activity(state, profile_id).await;
            } else {
                if terminal_status_conflicts_with_live_turn(
                    state,
                    profile_id,
                    &session_id,
                    &runtime_key,
                )
                .await
                {
                    set_runtime_session_status(state, profile_id, &session_id, "running").await;
                    emit_session_summary_updated(
                        state,
                        profile_id,
                        &session_id,
                        None,
                        Some("running"),
                    )
                    .await;
                    return;
                }
                if let Some(active_turn_id) = state.active_turns.lock().await.remove(&runtime_key) {
                    remember_terminal_turn(state, &runtime_key, &active_turn_id).await;
                }
                state.pending_turn_starts.lock().await.remove(&runtime_key);
                clear_session_pending_requests(state, profile_id, &session_id).await;
                set_runtime_session_status(state, profile_id, &session_id, &status).await;
                if matches!(
                    status.as_str(),
                    "completed" | "failed" | "error" | "cancelled" | "canceled" | "aborted"
                ) {
                    let (automation_status, automation_error) =
                        automation_status_for_thread_status(&status);
                    complete_active_automation_runs_for_session(
                        state,
                        profile_id,
                        &session_id,
                        &automation_status,
                        automation_error.as_deref(),
                    )
                    .await;
                }
                drain_queue_after_publish = true;
                if status == "completed" {
                    maybe_schedule_global_shutdown(state, profile_id, None).await;
                }
            }
        }
        "serverRequest/resolved" => {
            handle_server_request_resolved_notification(
                state,
                profile_id,
                &session_id,
                &notification.params,
            )
            .await;
        }
        "thread/archived" | "thread/unarchived" => {
            emit_profile_global_notification(
                state,
                profile_id,
                json!({
                    "kind": "notification",
                    "method": "codex-webui/sessionListsInvalidated",
                    "params": {
                        "threadId": session_id.as_ref(),
                        "archived": notification.method == "thread/archived"
                    }
                }),
            )
            .await;
        }
        _ => {}
    }
    drop(lifecycle_guard);

    if notification_method_is_stream_delta(&notification.method)
        && !session_relay_has_subscribers(state, &relay_key).await
    {
        return;
    }

    if let Some(mut event) = map_app_server_session_notification(notification) {
        if matches!(
            notification.method.as_str(),
            "thread/goal/updated" | "thread/goal/cleared"
        ) {
            let goal = event
                .get("params")
                .and_then(|params| params.get("goal"))
                .cloned()
                .unwrap_or(Value::Null);
            cache_session_goal_payload(state, profile_id, &session_id, &goal).await;
            emit_profile_global_notification(state, profile_id, event.clone()).await;
        }
        if notification.method == "turn/completed" {
            if let Some(turn) = event
                .get_mut("params")
                .and_then(Value::as_object_mut)
                .and_then(|params| params.get_mut("turn"))
            {
                // Publish completion before any history repair. The client fetches
                // the bounded completion tail independently, so a long rollout can
                // no longer delay lifecycle settlement or the next queued turn.
                let mut turns = vec![turn.clone()];
                if apply_language_bridge_translations_to_turns(
                    state,
                    profile_id,
                    &session_id,
                    &mut turns,
                )
                .await
                .is_ok()
                {
                    if let Some(translated_turn) = turns.into_iter().next() {
                        *turn = translated_turn;
                    }
                }
            }
        }
        if notification.method == "thread/status/changed" {
            if let Some(status) = event
                .get_mut("params")
                .and_then(Value::as_object_mut)
                .and_then(|params| params.get_mut("status"))
            {
                let normalized =
                    normalized_thread_status(Some(status)).unwrap_or_else(|| "unknown".to_string());
                *status =
                    Value::String(runtime_status_from_codex_thread_status(&normalized).to_string());
            }
        }
        emit_session_relay_event(state, relay_key, event).await;
    }
    if let Some(frame_event) = map_app_server_computer_frame_notification(notification) {
        emit_session_notification(state, profile_id, &session_id, frame_event).await;
    }

    if matches!(
        notification.method.as_str(),
        "turn/started" | "turn/completed" | "thread/name/updated" | "thread/status/changed"
    ) {
        let status_override = match notification.method.as_str() {
            "turn/started" => Some("running".to_string()),
            "turn/completed" => Some(
                if session_has_cached_runtime_activity(state, &runtime_key).await {
                    "running"
                } else {
                    "completed"
                }
                .to_string(),
            ),
            "thread/status/changed" => normalized_thread_status(notification.params.get("status"))
                .map(|status| runtime_status_from_codex_thread_status(&status).to_string()),
            _ => None,
        };
        emit_session_summary_updated(
            state,
            profile_id,
            &session_id,
            None,
            status_override.as_deref(),
        )
        .await;
    }

    // A queued follow-up emits its own `starting` lifecycle immediately. Publish
    // the terminal event and summary first so clients cannot observe the next
    // turn starting before the previous turn has completed.
    if drain_queue_after_publish {
        spawn_queue_drain(state, profile_id, &session_id);
    }
}

pub(crate) async fn restore_persisted_shutdown_state(
    state: &AppState,
    profile_id: &str,
) -> ApiResult<()> {
    let (shutdown_after_queue_completes, shutdown_primed, scheduled_shutdown) =
        with_ui_state_read(state, profile_id, |ui_state| {
            Ok((
                ui_state
                    .get("global")
                    .and_then(|value| value.get("shutdownAfterQueueCompletes"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                ui_state
                    .get("global")
                    .and_then(|value| value.get("shutdownAfterQueueCompletesPrimed"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                ui_state
                    .get("global")
                    .and_then(|value| value.get("scheduledShutdown"))
                    .cloned()
                    .unwrap_or(Value::Null),
            ))
        })
        .await?;

    let (shutdown_available, _) = system_shutdown_capability(&state.config).await;
    if !state.config.system_shutdown_enabled || !shutdown_available {
        with_ui_state_write(state, profile_id, |ui_state| {
            let Some(global) = ui_state.get_mut("global").and_then(Value::as_object_mut) else {
                return Err(api_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "global state is missing",
                ));
            };
            global.insert("shutdownAfterQueueCompletes".to_string(), json!(false));
            global.insert(
                "shutdownAfterQueueCompletesPrimed".to_string(),
                json!(false),
            );
            global.insert("scheduledShutdown".to_string(), Value::Null);
            global.insert("scheduledShutdownBlockedReason".to_string(), Value::Null);
            Ok(())
        })
        .await?;
        return Ok(());
    }

    let resolved_profile_id = resolve_runtime_profile_entry(&state.config, profile_id).0;
    let runtime_key_prefix = format!("profile::{resolved_profile_id}::");
    let has_cached_active_work = state
        .active_turns
        .lock()
        .await
        .keys()
        .any(|key| key.starts_with(&runtime_key_prefix))
        || state
            .pending_turn_starts
            .lock()
            .await
            .iter()
            .any(|key| key.starts_with(&runtime_key_prefix));
    let has_work_now = has_outstanding_queued_work(state, profile_id).await
        || if state.app_servers.active_process_count().await == 0 {
            has_cached_active_work
        } else {
            has_active_work_across_threads(state, profile_id).await
        };
    if shutdown_after_queue_completes && !shutdown_primed && has_work_now {
        with_ui_state_write(state, profile_id, |ui_state| {
            let Some(global) = ui_state.get_mut("global").and_then(Value::as_object_mut) else {
                return Err(api_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "global state is missing",
                ));
            };
            global.insert("shutdownAfterQueueCompletesPrimed".to_string(), json!(true));
            Ok(())
        })
        .await?;
    }

    if scheduled_shutdown
        .get("scheduledFor")
        .and_then(Value::as_u64)
        .is_some_and(|value| value > now_unix_ms())
    {
        arm_scheduled_shutdown(state, profile_id, scheduled_shutdown).await;
    } else if shutdown_after_queue_completes && has_work_now {
        maybe_schedule_global_shutdown(state, profile_id, None).await;
    } else if shutdown_after_queue_completes && shutdown_primed {
        with_ui_state_write(state, profile_id, |ui_state| {
            let Some(global) = ui_state.get_mut("global").and_then(Value::as_object_mut) else {
                return Err(api_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "global state is missing",
                ));
            };
            global.insert(
                "shutdownAfterQueueCompletesPrimed".to_string(),
                json!(false),
            );
            global.insert("scheduledShutdown".to_string(), Value::Null);
            global.insert("scheduledShutdownBlockedReason".to_string(), Value::Null);
            Ok(())
        })
        .await?;
        emit_runtime_profile_config_updated(state, profile_id).await;
    }

    Ok(())
}

pub(crate) async fn restore_runtime_profile_state(state: AppState, profile_id: String) {
    if let Err(error) = mark_queues_pending_resume_payload(&state, &profile_id).await {
        warn!("failed to mark queued sessions as pending resume for {profile_id}: {error}");
    }
    if let Err(error) = restore_persisted_shutdown_state(&state, &profile_id).await {
        warn!("failed to restore shutdown state for {profile_id}: {error}");
    }
    emit_runtime_profile_config_updated(&state, &profile_id).await;
}

async fn runtime_profile_monitor_instance_is_current(
    state: &AppState,
    profile_id: &str,
    client_key: &str,
    client_instance_id: u64,
) -> bool {
    state
        .app_servers
        .client_instance_id(profile_id, client_key)
        .await
        == Some(client_instance_id)
}

pub(crate) async fn handle_profile_server_request_batch(
    state: &AppState,
    profile_id: &str,
    client_key: &str,
    client_instance_id: u64,
    requests: Vec<backend::codex_app_server::ObservedAppServerRequest>,
) -> bool {
    for request in requests {
        if !runtime_profile_monitor_instance_is_current(
            state,
            profile_id,
            client_key,
            client_instance_id,
        )
        .await
        {
            return false;
        }
        handle_profile_observed_server_request(state, profile_id, client_key, &request).await;
    }
    true
}

pub(crate) fn register_runtime_profile_monitor(
    state: &AppState,
    profile_id: &str,
    client_key: &str,
    client_instance_id: u64,
    mut notifications: broadcast::Receiver<AppServerNotification>,
    mut requests: broadcast::Receiver<backend::codex_app_server::ObservedAppServerRequest>,
    initial_requests: Vec<backend::codex_app_server::ObservedAppServerRequest>,
) {
    let resolved_profile_id = resolve_runtime_profile_entry(&state.config, profile_id)
        .0
        .to_string();
    let monitor_key = format!("{resolved_profile_id}::{client_key}");
    let Ok(mut monitors) = state.runtime_profile_monitors.lock() else {
        warn!("runtime profile monitor registry is poisoned for {resolved_profile_id}");
        return;
    };
    if monitors.get(&monitor_key).is_some_and(|monitor| {
        monitor.client_instance_id == Some(client_instance_id) && monitor.is_running()
    }) {
        return;
    }
    if let Some(monitor) = monitors.remove(&monitor_key) {
        monitor.abort();
    }

    let maintenance_key = format!("{resolved_profile_id}::__profile_maintenance");
    if !monitors
        .get(&maintenance_key)
        .is_some_and(RuntimeProfileMonitorHandle::is_running)
    {
        if let Some(monitor) = monitors.remove(&maintenance_key) {
            monitor.abort();
        }
        let maintenance_state = state.clone();
        let maintenance_profile_id = resolved_profile_id.clone();
        let maintenance_handle = tokio::spawn(async move {
            let mut automation_reconcile_interval =
                tokio::time::interval(tokio::time::Duration::from_secs(60));
            automation_reconcile_interval
                .set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut runtime_activity_reconcile_interval = tokio::time::interval(
                tokio::time::Duration::from_secs(RUNTIME_ACTIVITY_RECONCILE_INTERVAL_SECS),
            );
            runtime_activity_reconcile_interval
                .set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            automation_reconcile_interval.tick().await;
            runtime_activity_reconcile_interval.tick().await;
            loop {
                tokio::select! {
                    _ = automation_reconcile_interval.tick() => {
                        let reconciled = reconcile_stale_automation_runs_for_profile(
                            &maintenance_state,
                            &maintenance_profile_id,
                        )
                        .await;
                        if reconciled > 0 {
                            tracing::debug!(
                                "reconciled {reconciled} stale automation run(s) for {maintenance_profile_id}"
                            );
                        }
                    },
                    _ = runtime_activity_reconcile_interval.tick() => {
                        let reconciled = reconcile_lost_runtime_activity_for_profile(
                            &maintenance_state,
                            &maintenance_profile_id,
                        )
                        .await;
                        if !reconciled.is_empty() {
                            warn!(
                                session_ids = ?reconciled,
                                "reconciled {} lost runtime session(s) for {maintenance_profile_id}",
                                reconciled.len(),
                            );
                        }
                    },
                }
            }
        });
        monitors.insert(
            maintenance_key,
            RuntimeProfileMonitorHandle {
                client_instance_id: None,
                handles: vec![maintenance_handle],
            },
        );
    }

    let notification_state = state.clone();
    let notification_profile_id = resolved_profile_id.clone();
    let notification_client_key = client_key.to_string();
    let notification_handle = tokio::spawn(async move {
        // One future per busy session, polled by this monitor. Dropping the monitor
        // cancels every wait, including handlers blocked on session operations.
        const MAX_ACTIVE_SESSIONS: usize = 64;
        const MAX_QUEUED_NOTIFICATIONS: usize = 256;
        let state = &notification_state;
        let profile_id = notification_profile_id.as_str();
        let client_key = notification_client_key.as_str();
        let dispatch = |session_id: Option<Arc<str>>, notification: AppServerNotification| async move {
            if !runtime_profile_monitor_instance_is_current(
                state,
                profile_id,
                client_key,
                client_instance_id,
            )
            .await
            {
                return None;
            }
            handle_runtime_notification_for_session(
                state,
                profile_id,
                &notification,
                session_id.clone(),
                Some((client_key, client_instance_id)),
            )
            .await;
            Some(session_id)
        };
        let mut running = futures_util::stream::FuturesUnordered::new();
        let mut queues = HashMap::<_, VecDeque<AppServerNotification>>::new();
        let mut queued = 0;
        let mut barrier = None;
        loop {
            let received = if let Some(event) = barrier.take_if(|_| running.is_empty()) {
                event
            } else {
                tokio::select! {
                    biased;
                    Some(completed) = running.next(), if !running.is_empty() => {
                        let Some(session_id) = completed else { break };
                        if let Some(next) = queues.get_mut(&session_id).and_then(VecDeque::pop_front) {
                            queued -= 1;
                            running.push(dispatch(session_id, next));
                        } else {
                            queues.remove(&session_id);
                        }
                        continue;
                    }
                    event = notifications.recv(), if barrier.is_none()
                        && running.len() < MAX_ACTIVE_SESSIONS
                        && queued < MAX_QUEUED_NOTIFICATIONS => event,
                }
            };
            let notification = match received {
                Ok(notification)
                    if !matches!(
                        notification.method.as_str(),
                        "codex-webui/app-server/exited" | "codex-webui/app-server/disconnected"
                    ) =>
                {
                    let session_id =
                        notification_thread_id(&notification.method, &notification.params);
                    if let Some(queue) = queues.get_mut(&session_id) {
                        queue.push_back(notification);
                        queued += 1;
                    } else {
                        queues.insert(session_id.clone(), VecDeque::new());
                        running.push(dispatch(session_id, notification));
                    }
                    continue;
                }
                // Never replay earlier session work after exit cleanup or a resync.
                event if !running.is_empty() => {
                    barrier = Some(event);
                    continue;
                }
                Ok(notification) => notification,
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    warn!(
                        "runtime app-server relay lagged for {notification_profile_id}: skipped {skipped} messages"
                    );
                    emit_profile_global_notification(
                        &notification_state,
                        &notification_profile_id,
                        json!({
                            "kind": "notification",
                            "method": "codex-webui/resyncRequired",
                            "params": {
                                "reason": format!(
                                    "runtime app-server relay lagged for {notification_profile_id}; skipped {skipped} messages"
                                )
                            }
                        }),
                    )
                    .await;
                    continue;
                }
                Err(broadcast::error::RecvError::Closed) => break,
            };
            if !runtime_profile_monitor_instance_is_current(
                &notification_state,
                &notification_profile_id,
                &notification_client_key,
                client_instance_id,
            )
            .await
            {
                break;
            }
            if notification.method == "codex-webui/app-server/disconnected" {
                if let Ok(client) = app_server_client_by_key(state, profile_id, client_key).await
                    && client.instance_id() == client_instance_id
                {
                    tokio::spawn(reconnect_handoff_client(
                        state.clone(),
                        profile_id.to_owned(),
                        client_key.to_owned(),
                        client,
                    ));
                }
                continue;
            }
            if notification.method == "codex-webui/app-server/exited" {
                let affected_session_ids = clear_runtime_activity_after_app_server_client_exit(
                    &notification_state,
                    &notification_profile_id,
                    &notification_client_key,
                    Some(client_instance_id),
                    notification.params.get("reason").and_then(Value::as_str),
                )
                .await;
                for session_id in affected_session_ids {
                    emit_session_summary_updated(
                        &notification_state,
                        &notification_profile_id,
                        &session_id,
                        None,
                        Some("failed"),
                    )
                    .await;
                }
            } else {
                handle_runtime_notification_for_session(
                    &notification_state,
                    &notification_profile_id,
                    &notification,
                    notification_thread_id(&notification.method, &notification.params),
                    Some((client_key, client_instance_id)),
                )
                .await;
            }
        }
    });

    let request_state = state.clone();
    let request_profile_id = resolved_profile_id.clone();
    let request_client_key = client_key.to_string();
    let request_handle = tokio::spawn(async move {
        if !handle_profile_server_request_batch(
            &request_state,
            &request_profile_id,
            &request_client_key,
            client_instance_id,
            initial_requests,
        )
        .await
        {
            return;
        }
        loop {
            match requests.recv().await {
                Ok(request) => {
                    if !handle_profile_server_request_batch(
                        &request_state,
                        &request_profile_id,
                        &request_client_key,
                        client_instance_id,
                        vec![request],
                    )
                    .await
                    {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    warn!(
                        "runtime app-server request relay lagged for {request_profile_id}: skipped {skipped} messages; replaying pending requests"
                    );
                    let Some(pending_requests) = request_state
                        .app_servers
                        .pending_server_requests_for_client(
                            &request_profile_id,
                            &request_client_key,
                            client_instance_id,
                        )
                        .await
                    else {
                        break;
                    };
                    if !handle_profile_server_request_batch(
                        &request_state,
                        &request_profile_id,
                        &request_client_key,
                        client_instance_id,
                        pending_requests,
                    )
                    .await
                    {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });
    monitors.insert(
        monitor_key,
        RuntimeProfileMonitorHandle {
            client_instance_id: Some(client_instance_id),
            handles: vec![notification_handle, request_handle],
        },
    );
}
