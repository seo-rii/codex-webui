use super::*;

const QUEUE_DRAIN_RETRY_DELAYS_MS: [u64; 6] = [250, 750, 1_500, 3_000, 5_000, 10_000];
// Keep the first probe short. Under load even idle sessions can consistently take
// longer than 500 ms to read, especially behind a previous timed-out request.
const QUEUE_ACTIVITY_PROBE_TIMEOUTS_MS: [u64; 3] = [500, 2_000, 5_000];
const QUEUE_ACTIVE_STATUS_FRESH_MS: u64 = 30_000;
const QUEUE_CACHED_ACTIVE_PROBE_GRACE_MS: u64 = 5_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionTurnActivity {
    Active,
    Idle,
    Unknown,
}

struct QueueDispatchGuard {
    dispatching: Arc<Mutex<HashSet<String>>>,
    key: Option<String>,
}

impl QueueDispatchGuard {
    async fn release(mut self) {
        let Some(key) = self.key.take() else {
            return;
        };
        self.dispatching.lock().await.remove(&key);
    }
}

impl Drop for QueueDispatchGuard {
    fn drop(&mut self) {
        let Some(key) = self.key.take() else {
            return;
        };
        let dispatching = self.dispatching.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                dispatching.lock().await.remove(&key);
            });
        }
    }
}

pub(crate) async fn with_queue_dispatch_guard<T, F>(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    work: F,
) -> Option<T>
where
    F: Future<Output = T>,
{
    let resolved_profile_id = resolve_runtime_profile_entry(&state.config, profile_id)
        .0
        .to_string();
    let key = runtime_session_key(&resolved_profile_id, session_id);
    {
        let mut current = state.queue_dispatching.lock().await;
        if current.contains(&key) {
            return None;
        }
        current.insert(key.clone());
    }

    let guard = QueueDispatchGuard {
        dispatching: state.queue_dispatching.clone(),
        key: Some(key),
    };
    let result = work.await;
    guard.release().await;
    Some(result)
}

pub(crate) fn schedule_queue_drain_retry(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    attempt: usize,
) {
    let base_delay_ms = QUEUE_DRAIN_RETRY_DELAYS_MS
        .get(attempt)
        .copied()
        .unwrap_or_else(|| QUEUE_DRAIN_RETRY_DELAYS_MS[QUEUE_DRAIN_RETRY_DELAYS_MS.len() - 1]);
    let jitter_window_ms = (base_delay_ms / 5).clamp(1, 1_000);
    let jitter_ms = session_id.bytes().fold(0_u64, |hash, byte| {
        hash.wrapping_mul(31).wrapping_add(u64::from(byte))
    }) % jitter_window_ms;
    let delay_ms = base_delay_ms.saturating_add(jitter_ms);
    if attempt == QUEUE_DRAIN_RETRY_DELAYS_MS.len() {
        warn!(
            profile_id = %profile_id,
            session_id = %session_id,
            "queued session drain is still waiting for readable session state"
        );
    }

    let resolved_profile_id = resolve_runtime_profile_entry(&state.config, profile_id)
        .0
        .to_string();
    let key = runtime_session_key(&resolved_profile_id, session_id);
    let state_for_registration = state.clone();
    let profile_id = profile_id.to_string();
    let session_id = session_id.to_string();
    tokio::spawn(async move {
        let mut retries = state_for_registration.queue_drain_retries.lock().await;
        if retries.contains_key(&key) {
            return;
        }
        let state_for_retry = state_for_registration.clone();
        let retry_key = key.clone();
        let handle = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            state_for_retry
                .queue_drain_retries
                .lock()
                .await
                .remove(&retry_key);
            maybe_drain_queue_with_attempt(&state_for_retry, &profile_id, &session_id, attempt + 1)
                .await;
        });
        retries.insert(key, handle);
    });
}

fn queue_dispatch_error_is_transient(error: &ApiError) -> bool {
    if error.status == StatusCode::CONFLICT
        && structured_error_value(&error.message).is_some_and(|detail| {
            matches!(
                detail.get("code").and_then(Value::as_str),
                Some("THREAD_WRITER_BUSY" | "TURN_ALREADY_STARTING" | "TURN_ALREADY_RUNNING")
            )
        })
    {
        return true;
    }
    let message = error.message.to_ascii_lowercase();
    message.contains("process limit reached")
        || message.contains("app-server request timed out")
        || message.contains("request timed out")
        || message.contains("codex app-server request channel closed")
        || message.contains("codex app-server is not running")
}

pub(crate) fn queue_item_is_dispatching(item: &Value) -> bool {
    item.get("status").and_then(Value::as_str) == Some("dispatching")
}

// Callers hold the session's in-memory dispatch guard, so any persisted claim is orphaned.
pub(crate) async fn recover_orphaned_session_queue_dispatch_claims(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
) -> ApiResult<bool> {
    let has_orphaned_claim = with_ui_state_read(state, profile_id, |ui_state| {
        Ok(ui_state
            .get("queuesByThreadId")
            .and_then(Value::as_object)
            .and_then(|queues| queues.get(session_id))
            .and_then(|queue| queue.get("items"))
            .and_then(Value::as_array)
            .is_some_and(|items| items.iter().any(queue_item_is_dispatching)))
    })
    .await?;
    if !has_orphaned_claim {
        return Ok(false);
    }

    with_ui_state_write(state, profile_id, |ui_state| {
        let Some(queue) = ui_state
            .get_mut("queuesByThreadId")
            .and_then(Value::as_object_mut)
            .and_then(|queues| queues.get_mut(session_id))
            .and_then(Value::as_object_mut)
        else {
            return Ok(false);
        };

        let mut recovered = false;
        let mut has_failed_item = false;
        if let Some(items) = queue.get_mut("items").and_then(Value::as_array_mut) {
            for item in items {
                let Some(item_object) = item.as_object_mut() else {
                    continue;
                };
                if item_object.get("status").and_then(Value::as_str) == Some("failed") {
                    has_failed_item = true;
                }
                if item_object.get("status").and_then(Value::as_str) != Some("dispatching") {
                    continue;
                }
                item_object.remove("status");
                item_object.remove("dispatchingAt");
                item_object.remove("failedAt");
                item_object.remove("error");
                recovered = true;
            }
        }

        if recovered {
            if !has_failed_item {
                queue.insert("resumePending".to_string(), json!(false));
            }
            queue.insert("updatedAt".to_string(), json!(now_unix_ms()));
        }
        Ok(recovered)
    })
    .await
}

pub(crate) async fn claim_session_queue_item_for_dispatch(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    queue_id: &str,
) -> ApiResult<Value> {
    with_ui_state_write(state, profile_id, |ui_state| {
        let Some(queue) = ui_state
            .get_mut("queuesByThreadId")
            .and_then(Value::as_object_mut)
            .and_then(|queues| queues.get_mut(session_id))
            .and_then(Value::as_object_mut)
        else {
            return Err(api_error(StatusCode::NOT_FOUND, "QUEUE_ITEM_NOT_FOUND"));
        };
        let Some(items) = queue.get_mut("items").and_then(Value::as_array_mut) else {
            return Err(api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "queue items are missing",
            ));
        };
        let Some(item) = items
            .iter_mut()
            .find(|item| item.get("id").and_then(Value::as_str) == Some(queue_id))
        else {
            return Err(api_error(StatusCode::NOT_FOUND, "QUEUE_ITEM_NOT_FOUND"));
        };
        if queue_item_is_dispatching(item) {
            return Err(api_error(StatusCode::CONFLICT, "QUEUE_ALREADY_DISPATCHING"));
        }
        let Some(item_object) = item.as_object_mut() else {
            return Err(api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "queue item had an unexpected shape",
            ));
        };
        let dispatching_at = now_unix_ms();
        item_object.insert("status".to_string(), json!("dispatching"));
        item_object.insert("dispatchingAt".to_string(), json!(dispatching_at));
        item_object.remove("failedAt");
        item_object.remove("error");
        let claimed = Value::Object(item_object.clone());
        queue.insert("updatedAt".to_string(), json!(dispatching_at));
        Ok(claimed)
    })
    .await
}

pub(crate) async fn release_session_queue_item_dispatch_claim(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    queue_id: &str,
    writer_busy: bool,
) {
    let _ = with_ui_state_write(state, profile_id, |ui_state| {
        let Some(item_object) = ui_state
            .get_mut("queuesByThreadId")
            .and_then(Value::as_object_mut)
            .and_then(|queues| queues.get_mut(session_id))
            .and_then(|queue| queue.get_mut("items"))
            .and_then(Value::as_array_mut)
            .and_then(|items| {
                items
                    .iter_mut()
                    .find(|item| item.get("id").and_then(Value::as_str) == Some(queue_id))
            })
            .and_then(Value::as_object_mut)
        else {
            return Ok(());
        };
        if item_object.get("status").and_then(Value::as_str) == Some("dispatching") {
            item_object.remove("status");
            item_object.remove("dispatchingAt");
            if writer_busy {
                item_object.insert("waitingForWriter".to_owned(), json!(true));
            }
        }
        Ok(())
    })
    .await;
}

pub(crate) async fn remove_session_queue_item_after_dispatch(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    queue_id: &str,
) -> ApiResult<Value> {
    with_ui_state_write(state, profile_id, |ui_state| {
        let Some(queues_by_thread_id) = ui_state
            .get_mut("queuesByThreadId")
            .and_then(Value::as_object_mut)
        else {
            return Err(api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "queue state is missing",
            ));
        };
        let Some(existing) = queues_by_thread_id.get_mut(session_id) else {
            return Err(api_error(StatusCode::NOT_FOUND, "QUEUE_ITEM_NOT_FOUND"));
        };
        let Some(queue) = existing.as_object_mut() else {
            return Err(api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "queue state had an unexpected shape",
            ));
        };
        let Some(items) = queue.get_mut("items").and_then(Value::as_array_mut) else {
            return Err(api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "queue items are missing",
            ));
        };
        let previous_len = items.len();
        items.retain(|item| item.get("id").and_then(Value::as_str) != Some(queue_id));
        if items.len() == previous_len {
            return Err(api_error(StatusCode::NOT_FOUND, "QUEUE_ITEM_NOT_FOUND"));
        }

        if items.is_empty() {
            queues_by_thread_id.remove(session_id);
        } else {
            queue.insert("resumePending".to_string(), json!(false));
            queue.insert("updatedAt".to_string(), json!(now_unix_ms()));
        }
        Ok(())
    })
    .await?;

    let queue = get_session_queue_payload(state, profile_id, session_id).await?;
    emit_queue_updated(state, profile_id, session_id, Some(queue.clone())).await;
    Ok(queue)
}

pub(crate) async fn dispatch_queue_item(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    queued_item: &Value,
    mode: &str,
    expected_turn_id: Option<&str>,
) -> ApiResult<()> {
    dispatch_queue_item_with_attempt(
        state,
        profile_id,
        session_id,
        queued_item,
        mode,
        expected_turn_id,
        0,
    )
    .await
}

async fn dispatch_queue_item_with_attempt(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    queued_item: &Value,
    mode: &str,
    expected_turn_id: Option<&str>,
    attempt: usize,
) -> ApiResult<()> {
    let queue_id = queued_item
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| api_error(StatusCode::NOT_FOUND, "QUEUE_ITEM_NOT_FOUND"))?;
    if mode == "message"
        && queued_item.get("waitingForWriter").and_then(Value::as_bool) == Some(true)
        && session_turn_activity(state, profile_id, session_id, true, attempt).await
            != SessionTurnActivity::Idle
    {
        return Err(api_error(StatusCode::CONFLICT, json!({
            "code": "THREAD_WRITER_BUSY", "message": "Waiting for the session writer to become idle."
        }).to_string()));
    }
    let claimed_item =
        claim_session_queue_item_for_dispatch(state, profile_id, session_id, queue_id).await?;
    let prompt = claimed_item
        .get("prompt")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let attachment_ids = claimed_item
        .get("attachmentIds")
        .cloned()
        .unwrap_or_else(|| json!([]));
    let selected_skills = claimed_item
        .get("skills")
        .cloned()
        .unwrap_or_else(|| json!([]));
    let client_user_message_id = claimed_item
        .get("clientUserMessageId")
        .or_else(|| claimed_item.get("clientRequestId"))
        .and_then(Value::as_str)
        .or_else(|| claimed_item.get("id").and_then(Value::as_str));

    let result = if mode == "steer" {
        steer_turn_payload(
            state,
            profile_id,
            session_id,
            prompt,
            Some(&attachment_ids),
            Some(&selected_skills),
            expected_turn_id,
            TurnOrigin::Background(client_user_message_id),
        )
        .await
        .map(|_| ())
    } else {
        send_turn_payload(
            state,
            profile_id,
            session_id,
            prompt,
            Some(&attachment_ids),
            Some(&selected_skills),
            json!({}),
            TurnOrigin::Background(client_user_message_id),
        )
        .await
        .map(|_| ())
    };
    if let Err(error) = &result {
        let writer_busy = error.status == StatusCode::CONFLICT
            && structured_error_value(&error.message).is_some_and(|detail| {
                detail.get("code").and_then(Value::as_str) == Some("THREAD_WRITER_BUSY")
            });
        release_session_queue_item_dispatch_claim(
            state,
            profile_id,
            session_id,
            queue_id,
            writer_busy,
        )
        .await;
    }
    result
}

async fn session_turn_activity(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    require_idle_writer: bool,
    attempt: usize,
) -> SessionTurnActivity {
    let resolved_profile_id = resolve_runtime_profile_entry(&state.config, profile_id).0;
    let runtime_key = runtime_session_key(&resolved_profile_id, session_id);
    let cached_active_turn_id = state.active_turns.lock().await.get(&runtime_key).cloned();
    let client_key = app_server_client_key_for_session(state, profile_id, session_id).await;
    let has_session_process = state
        .app_servers
        .client_key_has_active_process(&resolved_profile_id, &client_key)
        .await;

    if !has_session_process
        && clear_stale_session_runtime_activity_if_app_server_missing(
            state,
            profile_id,
            session_id,
            QUEUE_ACTIVE_STATUS_FRESH_MS,
            "codex app-server is not running",
        )
        .await
    {
        return SessionTurnActivity::Idle;
    }

    let local_has_active_turn =
        match local_session_has_active_turn_payload(state, profile_id, session_id).await {
            Ok(value) => value.unwrap_or(false),
            Err(_) => return SessionTurnActivity::Unknown,
        };
    if local_has_active_turn && !has_session_process {
        return SessionTurnActivity::Idle;
    }

    if !has_session_process && cached_active_turn_id.is_none() {
        return SessionTurnActivity::Idle;
    }

    let client = match app_server_client_for_session(state, profile_id, session_id).await {
        Ok(client) => client,
        Err(_) => return SessionTurnActivity::Unknown,
    };
    let include_turns = !require_idle_writer && cached_active_turn_id.is_some();
    let timeout_ms =
        QUEUE_ACTIVITY_PROBE_TIMEOUTS_MS[attempt.min(QUEUE_ACTIVITY_PROBE_TIMEOUTS_MS.len() - 1)];
    let response = match client
        .request_with_timeout(
            "thread/read",
            json!({
                "threadId": session_id,
                "includeTurns": include_turns
            }),
            Duration::from_millis(timeout_ms),
            false,
        )
        .await
    {
        Ok(response) => response,
        Err(error)
            if cached_active_turn_id.is_none()
                && crate::thread_read_support::is_unmaterialized_thread_error_message(
                    &error.to_string(),
                ) =>
        {
            return SessionTurnActivity::Idle;
        }
        Err(_) => return SessionTurnActivity::Unknown,
    };
    let Some(thread) = response.get("thread").and_then(Value::as_object) else {
        return SessionTurnActivity::Unknown;
    };
    let Some(status) =
        normalized_thread_status(thread.get("status")).filter(|status| status != "unknown")
    else {
        return SessionTurnActivity::Unknown;
    };
    if !is_live_thread_status(&status) {
        state.active_turns.lock().await.remove(&runtime_key);
        return SessionTurnActivity::Idle;
    }
    if !include_turns {
        return SessionTurnActivity::Active;
    }

    let active_turn_id = thread
        .get("turns")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .and_then(active_turn_id_from_turns);
    if let Some(turn_id) = active_turn_id {
        state.active_turns.lock().await.insert(runtime_key, turn_id);
        return SessionTurnActivity::Active;
    }

    let runtime_status_is_fresh = with_ui_state_read(state, profile_id, |ui_state| {
        Ok(ui_state
            .get("runtimeStatusByThreadId")
            .and_then(Value::as_object)
            .and_then(|entries| entries.get(session_id))
            .is_some_and(|entry| {
                normalized_thread_status(Some(entry))
                    .as_deref()
                    .is_some_and(is_live_thread_status)
                    && entry
                        .get("updatedAt")
                        .and_then(Value::as_u64)
                        .is_some_and(|updated_at| {
                            now_unix_ms().saturating_sub(updated_at) < QUEUE_ACTIVE_STATUS_FRESH_MS
                        })
            }))
    })
    .await
    .unwrap_or(false);
    if runtime_status_is_fresh {
        return SessionTurnActivity::Active;
    }
    state.active_turns.lock().await.remove(&runtime_key);
    SessionTurnActivity::Unknown
}

pub(crate) async fn maybe_drain_queue(state: &AppState, profile_id: &str, session_id: &str) {
    maybe_drain_queue_with_attempt(state, profile_id, session_id, 0).await;
}

pub(crate) fn spawn_queue_drain(state: &AppState, profile_id: &str, session_id: &str) {
    let state = state.clone();
    let profile_id = profile_id.to_string();
    let session_id = session_id.to_string();
    tokio::spawn(async move {
        maybe_drain_queue(&state, &profile_id, &session_id).await;
    });
}

async fn maybe_drain_queue_with_attempt(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    attempt: usize,
) {
    let guarded = with_queue_dispatch_guard(state, profile_id, session_id, async {
        match recover_orphaned_session_queue_dispatch_claims(state, profile_id, session_id).await {
            Ok(true) => {
                warn!(
                    profile_id = %profile_id,
                    session_id = %session_id,
                    "recovered an orphaned queued-message dispatch claim"
                );
            }
            Ok(false) => {}
            Err(error) => {
                warn!(
                    profile_id = %profile_id,
                    session_id = %session_id,
                    error = %error.message,
                    "failed to recover queued-message dispatch claims"
                );
                schedule_queue_drain_retry(state, profile_id, session_id, attempt);
                return;
            }
        }

        let resolved_profile_id = resolve_runtime_profile_entry(&state.config, profile_id).0;
        let runtime_key = runtime_session_key(&resolved_profile_id, session_id);
        if state
            .pending_turn_starts
            .lock()
            .await
            .contains(&runtime_key)
        {
            if !clear_stale_session_runtime_activity_if_app_server_missing(
                state,
                profile_id,
                session_id,
                QUEUE_ACTIVE_STATUS_FRESH_MS,
                "codex app-server is not running",
            )
            .await
            {
                schedule_queue_drain_retry(state, profile_id, session_id, attempt);
                return;
            }
        }

        let queue = match get_session_queue_payload(state, profile_id, session_id).await {
            Ok(queue) => queue,
            Err(_) => return,
        };
        let Some(queued_item) = queue
            .get("items")
            .and_then(Value::as_array)
            .and_then(|items| items.first())
        else {
            maybe_schedule_global_shutdown(state, profile_id, None).await;
            return;
        };
        if queue
            .get("resumeRequired")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return;
        }
        // A rejected writer needs a verified idle owner even on manual dispatch.
        // The dispatch path performs that check without the stale-status fallback below.
        let activity = if queued_item["waitingForWriter"].as_bool() == Some(true) {
            None
        } else {
            Some(session_turn_activity(state, profile_id, session_id, false, attempt).await)
        };
        match activity {
            Some(SessionTurnActivity::Active) => {
                schedule_queue_drain_retry(state, profile_id, session_id, attempt);
                return;
            }
            Some(SessionTurnActivity::Unknown) => {
                let cached_active_turn_exists =
                    state.active_turns.lock().await.contains_key(&runtime_key);
                let live_status_age_ms = with_ui_state_read(state, profile_id, |ui_state| {
                    Ok(ui_state
                        .get("runtimeStatusByThreadId")
                        .and_then(Value::as_object)
                        .and_then(|entries| entries.get(session_id))
                        .and_then(|status| {
                            normalized_thread_status(Some(status))
                                .as_deref()
                                .is_some_and(is_live_thread_status)
                                .then(|| {
                                    status
                                        .get("updatedAt")
                                        .and_then(Value::as_u64)
                                        .map(|updated_at| now_unix_ms().saturating_sub(updated_at))
                                })
                                .flatten()
                        }))
                })
                .await
                .unwrap_or(None);
                let status_is_stale =
                    live_status_age_ms.is_some_and(|age| age >= QUEUE_ACTIVE_STATUS_FRESH_MS);
                let cached_active_probe_is_stale = cached_active_turn_exists
                    && live_status_age_ms
                        .is_some_and(|age| age >= QUEUE_CACHED_ACTIVE_PROBE_GRACE_MS);
                let local_still_active = match local_session_has_active_turn_payload(
                    state, profile_id, session_id,
                )
                .await
                {
                    Ok(Some(value)) => value,
                    Ok(None) | Err(_) => false,
                };
                if (!status_is_stale && !cached_active_probe_is_stale) || local_still_active {
                    schedule_queue_drain_retry(state, profile_id, session_id, attempt);
                    return;
                }

                state.active_turns.lock().await.remove(&runtime_key);
                state.pending_turn_starts.lock().await.remove(&runtime_key);
                // An expired activity probe does not release the process's thread writer.
                let _ = with_ui_state_write(state, profile_id, |ui_state| {
                    let Some(runtime_status_by_thread_id) = ui_state
                        .get_mut("runtimeStatusByThreadId")
                        .and_then(Value::as_object_mut)
                    else {
                        return Err(api_error(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "runtime status state is missing",
                        ));
                    };
                    runtime_status_by_thread_id.insert(
                        session_id.to_string(),
                        json!({
                            "status": "completed",
                            "updatedAt": now_unix_ms(),
                            "reason": "stale queued turn activity probe timed out"
                        }),
                    );
                    Ok(())
                })
                .await;
            }
            Some(SessionTurnActivity::Idle) | None => {}
        }

        let queue_id = queued_item
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();

        match dispatch_queue_item_with_attempt(
            state,
            profile_id,
            session_id,
            queued_item,
            "message",
            None,
            attempt,
        )
        .await
        {
            Ok(()) => {
                match remove_session_queue_item_after_dispatch(
                    state, profile_id, session_id, &queue_id,
                )
                .await
                {
                    Ok(next_queue) => {
                        let has_remaining_items = next_queue
                            .get("items")
                            .and_then(Value::as_array)
                            .is_some_and(|items| !items.is_empty());
                        let resume_required = next_queue
                            .get("resumeRequired")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        if has_remaining_items && !resume_required {
                            schedule_queue_drain_retry(state, profile_id, session_id, 0);
                        }
                    }
                    Err(error) => {
                        release_session_queue_item_dispatch_claim(
                            state, profile_id, session_id, &queue_id, false,
                        )
                        .await;
                        warn!(
                            profile_id = %profile_id,
                            session_id = %session_id,
                            queue_id = %queue_id,
                            error = %error.message,
                            "failed to remove a dispatched queue item; retrying idempotently"
                        );
                        schedule_queue_drain_retry(state, profile_id, session_id, attempt);
                    }
                }
            }
            Err(error) => {
                if queue_dispatch_error_is_transient(&error) {
                    schedule_queue_drain_retry(state, profile_id, session_id, attempt);
                    return;
                }
                let failed_at = now_unix_ms();
                let _ = with_ui_state_write(state, profile_id, |ui_state| {
                    let Some(queue) = ui_state
                        .get_mut("queuesByThreadId")
                        .and_then(Value::as_object_mut)
                        .and_then(|queues| queues.get_mut(session_id))
                        .and_then(Value::as_object_mut)
                    else {
                        return Ok(());
                    };
                    queue.insert("resumePending".to_string(), json!(true));
                    queue.insert("updatedAt".to_string(), json!(failed_at));
                    if let Some(item) = queue
                        .get_mut("items")
                        .and_then(Value::as_array_mut)
                        .and_then(|items| {
                            items.iter_mut().find(|item| {
                                item.get("id").and_then(Value::as_str) == Some(queue_id.as_str())
                            })
                        })
                        .and_then(Value::as_object_mut)
                    {
                        item.insert("status".to_string(), json!("failed"));
                        item.insert("failedAt".to_string(), json!(failed_at));
                        item.insert("error".to_string(), json!(error.message.clone()));
                    }
                    Ok(())
                })
                .await;
                if let Ok(queue) = get_session_queue_payload(state, profile_id, session_id).await {
                    emit_queue_updated(state, profile_id, session_id, Some(queue)).await;
                }
                let mut error_params = serde_json::Map::new();
                error_params.insert("queueId".to_string(), json!(queue_id));
                if let Some(Value::Object(object)) = structured_error_value(&error.message) {
                    for (key, value) in object {
                        error_params.insert(key, value);
                    }
                } else {
                    error_params.insert("code".to_string(), Value::Null);
                    error_params.insert("message".to_string(), json!(error.message.clone()));
                }
                error_params
                    .entry("code".to_string())
                    .or_insert(Value::Null);
                error_params
                    .entry("message".to_string())
                    .or_insert_with(|| json!(error.message.clone()));
                let error_params = Value::Object(error_params);
                emit_session_notification(
                    state,
                    profile_id,
                    session_id,
                    json!({
                        "kind": "notification",
                        "method": "codex-webui/queueDispatchFailed",
                        "params": error_params.clone()
                    }),
                )
                .await;
                enqueue_profile_notification(
                    state,
                    profile_id,
                    "queueDispatchFailed",
                    Some(session_id),
                    error_params,
                )
                .await;
            }
        }
    })
    .await;
    if guarded.is_none() {
        schedule_queue_drain_retry(state, profile_id, session_id, attempt);
    }
}
