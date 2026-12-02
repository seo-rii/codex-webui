use super::*;

const RELAY_SEND_TIMEOUT: Duration = Duration::from_millis(500);
const RELAY_DELTA_IDLE_FLUSH_TIMEOUT: Duration = Duration::from_millis(50);
const RELAY_DELTA_MAX_FLUSH_INTERVAL: Duration = Duration::from_millis(120);
const RELAY_DELTA_MAX_BYTES: usize = 4 * 1024;

async fn send_relay_envelope(out_tx: &WsOutbound, message: ServerEnvelope, context: &str) -> bool {
    match tokio::time::timeout(RELAY_SEND_TIMEOUT, out_tx.send(message)).await {
        Ok(Ok(())) => true,
        Ok(Err(_)) => false,
        Err(_) => {
            let reason = format!("relay send stalled while sending {context}");
            warn!(
                context = context,
                "invalidating websocket after stalled relay send"
            );
            out_tx.invalidate(reason);
            false
        }
    }
}

#[derive(PartialEq, Eq)]
struct DeltaKey<'a> {
    method: &'a str,
    turn_id: &'a str,
    item_id: &'a str,
    role: &'a str,
    summary_index: Option<i64>,
}

impl DeltaKey<'_> {
    fn can_batch(&self) -> bool {
        if self.method == "thread/realtime/transcript/delta" {
            !self.role.is_empty()
        } else {
            !self.turn_id.is_empty() && !self.item_id.is_empty()
        }
    }
}

fn session_delta(event: &Value) -> Option<(DeltaKey<'_>, &str)> {
    let method = event.get("method")?.as_str()?;
    if !matches!(
        method,
        "item/commandExecution/outputDelta"
            | "item/agentMessage/delta"
            | "item/plan/delta"
            | "item/reasoning/textDelta"
            | "item/reasoning/summaryTextDelta"
            | "thread/realtime/transcript/delta"
    ) {
        return None;
    }
    let params = &event["params"];
    Some((
        DeltaKey {
            method,
            turn_id: params["turnId"].as_str().unwrap_or_default(),
            item_id: params["itemId"].as_str().unwrap_or_default(),
            role: params["role"].as_str().unwrap_or_default(),
            summary_index: params["summaryIndex"].as_i64(),
        },
        params["delta"].as_str().unwrap_or_default(),
    ))
}

struct PendingDelta {
    event: Value,
    started_at: Instant,
}

impl PendingDelta {
    fn matches(&self, key: &DeltaKey<'_>) -> bool {
        session_delta(&self.event).is_some_and(|(pending, _)| &pending == key)
    }

    fn append(&mut self, text: &str, sequence: Option<u64>) {
        if let Some(Value::String(delta)) = self
            .event
            .get_mut("params")
            .and_then(|params| params.get_mut("delta"))
        {
            delta.push_str(text);
        }
        if let Some(sequence) = sequence {
            self.event["streamSequence"] = Value::from(sequence);
        }
    }

    fn ready(&self) -> bool {
        self.event["params"]["delta"]
            .as_str()
            .unwrap_or_default()
            .len()
            >= RELAY_DELTA_MAX_BYTES
            || self.started_at.elapsed() >= RELAY_DELTA_MAX_FLUSH_INTERVAL
    }

    fn finish(mut self) -> Value {
        let params = &mut self.event["params"];
        let length = params["delta"].as_str().unwrap_or_default().chars().count();
        params["deltaLength"] = Value::from(length);
        self.event
    }
}

#[cfg(test)]
mod delta_batch_tests {
    use super::*;

    #[test]
    fn delta_batch_counts_unicode_once_and_preserves_sequence_range() {
        let mut batch = PendingDelta {
            event: json!({
                "method": "item/agentMessage/delta",
                "streamSequenceStart": 3, "streamSequence": 3,
                "params": { "turnId": "t", "itemId": "i", "delta": "한", "deltaLength": 1 }
            }),
            started_at: Instant::now(),
        };
        batch.append("글", Some(4));
        batch.append("🌱", Some(5));
        let event = batch.finish();
        assert_eq!(event["params"]["delta"], "한글🌱");
        assert_eq!(event["params"]["deltaLength"], 3);
        assert_eq!(event["streamSequenceStart"], 3);
        assert_eq!(event["streamSequence"], 5);
    }

    #[test]
    fn delta_batch_compares_turn_and_item_ids_independently() {
        let batch = PendingDelta {
            event: json!({
                "method": "item/agentMessage/delta",
                "params": { "turnId": "a\0b", "itemId": "c", "delta": "1" }
            }),
            started_at: Instant::now(),
        };
        let event = json!({
            "method": "item/agentMessage/delta",
            "params": { "turnId": "a", "itemId": "b\0c", "delta": "2" }
        });
        assert!(!batch.matches(&session_delta(&event).unwrap().0));
    }
}

async fn flush_pending_delta(
    pending: &mut Option<PendingDelta>,
    out_tx: &WsOutbound,
    profile_id: &str,
    session_id: &str,
) -> bool {
    let Some(batch) = pending.take() else {
        return true;
    };
    send_relay_envelope(
        out_tx,
        ServerEnvelope::Event {
            session_id: session_id.to_owned(),
            profile_id: profile_id.to_owned(),
            event: batch.finish(),
        },
        "session-subscription-output-delta",
    )
    .await
}

pub(crate) async fn subscribe_session(
    state: AppState,
    out_tx: WsOutbound,
    subscriptions: Arc<Mutex<HashMap<String, tokio::task::JoinHandle<()>>>>,
    profile_id: String,
    session_id: String,
    role: UserRole,
    include_initial_queue: bool,
) -> Result<()> {
    let relay = ensure_stream_relay(&state, &profile_id, &session_id).await?;
    let mut receiver = relay.subscribe();
    let session_key = session_id.clone();
    let profile_key = profile_id.clone();
    let cleanup_state = state.clone();
    let stream_out_tx = out_tx.clone();
    let handle = tokio::spawn(async move {
        let mut pending: Option<PendingDelta> = None;
        loop {
            let received = if pending.is_some() {
                tokio::time::timeout(RELAY_DELTA_IDLE_FLUSH_TIMEOUT, receiver.recv()).await
            } else {
                Ok(receiver.recv().await)
            };
            match received {
                Err(_) => {
                    if !flush_pending_delta(
                        &mut pending,
                        &stream_out_tx,
                        &profile_key,
                        &session_key,
                    )
                    .await
                    {
                        break;
                    }
                }
                Ok(Ok(event)) => {
                    let Some(event) = filter_session_event_for_role(role, event) else {
                        continue;
                    };
                    if let Some((key, text)) = session_delta(&event) {
                        if text.is_empty() {
                            continue;
                        }
                        if key.can_batch() {
                            if let Some(batch) =
                                pending.as_mut().filter(|batch| batch.matches(&key))
                            {
                                batch.append(text, event["streamSequence"].as_u64());
                            } else {
                                if !flush_pending_delta(
                                    &mut pending,
                                    &stream_out_tx,
                                    &profile_key,
                                    &session_key,
                                )
                                .await
                                {
                                    break;
                                }
                                pending = Some(PendingDelta {
                                    event,
                                    started_at: Instant::now(),
                                });
                            }
                            if pending.as_ref().is_some_and(PendingDelta::ready)
                                && !flush_pending_delta(
                                    &mut pending,
                                    &stream_out_tx,
                                    &profile_key,
                                    &session_key,
                                )
                                .await
                            {
                                break;
                            }
                            continue;
                        }
                    }
                    if !flush_pending_delta(
                        &mut pending,
                        &stream_out_tx,
                        &profile_key,
                        &session_key,
                    )
                    .await
                    {
                        break;
                    }
                    if !send_relay_envelope(
                        &stream_out_tx,
                        ServerEnvelope::Event {
                            session_id: session_key.clone(),
                            profile_id: profile_key.clone(),
                            event,
                        },
                        "session-subscription",
                    )
                    .await
                    {
                        break;
                    }
                }
                Ok(Err(broadcast::error::RecvError::Lagged(skipped))) => {
                    warn!("websocket lagged on session {session_key}: skipped {skipped} messages");
                    let _ = queue_ws_envelope(
                        &stream_out_tx,
                        ServerEnvelope::ResyncRequired {
                            reason: format!(
                                "session relay lagged for {profile_key}:{session_key}; skipped {skipped} messages"
                            ),
                        },
                        "session-relay-lag-resync",
                    );
                    break;
                }
                Ok(Err(broadcast::error::RecvError::Closed)) => break,
            }
        }
        let _ = flush_pending_delta(&mut pending, &stream_out_tx, &profile_key, &session_key).await;
        drop(receiver);
        prune_unused_session_relay(&cleanup_state, &profile_key, &session_key).await;
    });

    let mut current = subscriptions.lock().await;
    if let Some(existing) = current.insert(session_relay_key(&profile_id, &session_id), handle) {
        existing.abort();
    }

    if include_initial_queue
        && let Ok(queue) = get_session_queue_payload(&state, &profile_id, &session_id).await
    {
        let queue = if role_has_admin_access(role) {
            queue
        } else {
            redacted_queue_payload(&queue)
        };
        let _ = queue_ws_envelope(
            &out_tx,
            ServerEnvelope::Event {
                session_id: session_id.clone(),
                profile_id: profile_id.clone(),
                event: json!({
                    "kind": "notification",
                    "method": "codex-webui/queueUpdated",
                    "params": {
                        "queue": queue
                    }
                }),
            },
            "session-subscribe-initial-queue",
        );
    }

    Ok(())
}

pub(crate) async fn subscribe_terminal(
    state: AppState,
    out_tx: WsOutbound,
    subscriptions: Arc<Mutex<HashMap<String, tokio::task::JoinHandle<()>>>>,
    terminal_id: String,
) -> Result<()> {
    let terminal = get_terminal_session(&state, &terminal_id).await?;
    let mut receiver = terminal.relay.subscribe();
    let relay_key = format!("{TERMINAL_RELAY_PREFIX}{terminal_id}");
    let terminal_key = terminal_id.clone();
    let handle = tokio::spawn(async move {
        loop {
            match receiver.recv().await {
                Ok(event) => {
                    if !send_relay_envelope(
                        &out_tx,
                        ServerEnvelope::TerminalEvent {
                            terminal_id: terminal_key.clone(),
                            event,
                        },
                        "terminal-subscription",
                    )
                    .await
                    {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    warn!(
                        "websocket lagged on terminal {terminal_key}: skipped {skipped} messages"
                    );
                    let _ = queue_ws_envelope(
                        &out_tx,
                        ServerEnvelope::ResyncRequired {
                            reason: format!(
                                "terminal relay lagged for {terminal_key}; skipped {skipped} messages"
                            ),
                        },
                        "terminal-relay-lag-resync",
                    );
                    break;
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    let mut current = subscriptions.lock().await;
    if let Some(existing) = current.insert(relay_key, handle) {
        existing.abort();
    }
    Ok(())
}

pub(crate) async fn subscribe_global(
    state: AppState,
    out_tx: WsOutbound,
    subscriptions: Arc<Mutex<HashMap<String, tokio::task::JoinHandle<()>>>>,
    profile_id: String,
    role: UserRole,
) -> Result<()> {
    let mut profile_ids = state.config.profiles.keys().cloned().collect::<Vec<_>>();
    if !profile_ids.iter().any(|entry| entry == &profile_id) {
        profile_ids.push(profile_id);
    }
    profile_ids.sort();
    profile_ids.dedup();

    let mut handles = Vec::new();
    for subscribed_profile_id in profile_ids {
        let relay = ensure_global_relay(&state, &subscribed_profile_id).await?;
        let mut receiver = relay.subscribe();
        let out_tx = out_tx.clone();
        let subscription_label = format!("global-subscription:{subscribed_profile_id}");
        let warning_profile_id = subscribed_profile_id.clone();
        let handle = tokio::spawn(async move {
            loop {
                match receiver.recv().await {
                    Ok(event) => {
                        if event.get("method").and_then(Value::as_str)
                            == Some("codex-webui/resyncRequired")
                        {
                            let reason = event
                                .get("params")
                                .and_then(|params| params.get("reason"))
                                .and_then(Value::as_str)
                                .unwrap_or("global app-server relay lagged")
                                .to_string();
                            let _ = queue_ws_envelope(
                                &out_tx,
                                ServerEnvelope::ResyncRequired { reason },
                                "global-app-server-lag-resync",
                            );
                            break;
                        }
                        let Some(mut event) = filter_global_event_for_role(role, event) else {
                            continue;
                        };
                        if let Some(event_object) = event.as_object_mut() {
                            let params = event_object
                                .entry("params".to_string())
                                .or_insert_with(|| json!({}));
                            if let Some(params) = params.as_object_mut() {
                                params.insert(
                                    "profileId".to_string(),
                                    Value::String(warning_profile_id.clone()),
                                );
                            }
                        }
                        if !send_relay_envelope(
                            &out_tx,
                            ServerEnvelope::GlobalEvent { event },
                            &subscription_label,
                        )
                        .await
                        {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        warn!(
                            "websocket lagged on global relay for {warning_profile_id}: skipped {skipped} messages"
                        );
                        let _ = queue_ws_envelope(
                            &out_tx,
                            ServerEnvelope::ResyncRequired {
                                reason: format!(
                                    "global relay lagged for {warning_profile_id}; skipped {skipped} messages"
                                ),
                            },
                            "global-relay-lag-resync",
                        );
                        break;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        handles.push((global_relay_key(&subscribed_profile_id), handle));
    }

    let mut current = subscriptions.lock().await;
    for (relay_key, handle) in handles {
        if let Some(existing) = current.insert(relay_key, handle) {
            existing.abort();
        }
    }
    Ok(())
}

fn filter_session_event_for_role(role: UserRole, mut event: Value) -> Option<Value> {
    if role_has_admin_access(role) {
        return Some(event);
    }

    if event.get("method").and_then(Value::as_str) != Some("codex-webui/queueUpdated") {
        return Some(event);
    }

    let queue = event
        .get("params")
        .and_then(|params| params.get("queue"))
        .map(redacted_queue_payload)
        .unwrap_or_else(|| redacted_queue_payload(&Value::Null));
    if let Some(params) = event.get_mut("params").and_then(Value::as_object_mut) {
        params.insert("queue".to_string(), queue);
    }
    Some(event)
}

fn redacted_notification_added_event(event: Value) -> Value {
    let params = event.get("params").cloned().unwrap_or_else(|| json!({}));
    let notification = params.get("notification").cloned().unwrap_or(Value::Null);
    json!({
        "kind": event
            .get("kind")
            .cloned()
            .unwrap_or_else(|| json!("notification")),
        "method": "codex-webui/notificationAdded",
        "params": {
            "notification": {
                "id": notification.get("id").cloned().unwrap_or(Value::Null),
                "type": notification.get("type").cloned().unwrap_or(Value::Null),
                "createdAt": notification.get("createdAt").cloned().unwrap_or(Value::Null),
                "readAt": notification.get("readAt").cloned().unwrap_or(Value::Null),
                "sessionId": notification.get("sessionId").cloned().unwrap_or(Value::Null)
            },
            "unreadCount": params.get("unreadCount").cloned().unwrap_or_else(|| json!(0))
        }
    })
}

fn filter_global_event_for_role(role: UserRole, event: Value) -> Option<Value> {
    if role_has_admin_access(role) {
        return Some(event);
    }

    match event.get("method").and_then(Value::as_str) {
        Some("codex-webui/sessionListsInvalidated")
        | Some("codex-webui/sessionSummaryUpdated")
        | Some("codex-webui/sessionAttention")
        | Some("codex-webui/notificationStateUpdated") => Some(event),
        Some("codex-webui/notificationAdded") => Some(redacted_notification_added_event(event)),
        _ => None,
    }
}

pub(crate) async fn ensure_stream_relay(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
) -> Result<broadcast::Sender<Value>> {
    let relay_key = session_relay_key(profile_id, session_id);
    let mut relays = state.relays.lock().await;
    if let Some(existing) = relays.get(&relay_key) {
        return Ok(existing.clone());
    }

    let (sender, _) = broadcast::channel(256);
    relays.insert(relay_key, sender.clone());

    Ok(sender)
}

pub(crate) async fn session_stream_has_subscribers(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
) -> bool {
    let resolved_profile_id = resolve_runtime_profile_entry(&state.config, profile_id).0;
    state
        .relays
        .lock()
        .await
        .get(&session_relay_key(&resolved_profile_id, session_id))
        .is_some_and(|relay| relay.receiver_count() > 0)
}

pub(crate) async fn prune_unused_session_relay(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
) {
    prune_session_relay_with_receiver_limit(state, profile_id, session_id, 0).await;
}

pub(crate) async fn prune_unsubscribed_session_relay(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
) {
    prune_session_relay_with_receiver_limit(state, profile_id, session_id, 1).await;
}

async fn prune_session_relay_with_receiver_limit(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    max_receivers: usize,
) {
    let resolved_profile_id = resolve_runtime_profile_entry(&state.config, profile_id).0;
    let relay_key = session_relay_key(&resolved_profile_id, session_id);
    let mut relays = state.relays.lock().await;
    if relays
        .get(&relay_key)
        .is_some_and(|relay| relay.receiver_count() <= max_receivers)
    {
        relays.remove(&relay_key);
    }
}

pub(crate) async fn ensure_global_relay(
    state: &AppState,
    profile_id: &str,
) -> Result<broadcast::Sender<Value>> {
    let relay_key = global_relay_key(profile_id);
    let mut relays = state.relays.lock().await;
    if let Some(existing) = relays.get(&relay_key) {
        return Ok(existing.clone());
    }

    let (sender, _) = broadcast::channel(256);
    relays.insert(relay_key, sender.clone());
    Ok(sender)
}

pub(crate) async fn emit_global_notification(state: &AppState, event: Value) {
    let relays = {
        let relays = state.relays.lock().await;
        relays
            .iter()
            .filter(|(key, _)| key.contains(GLOBAL_RELAY_KEY))
            .map(|(_, relay)| relay.clone())
            .collect::<Vec<_>>()
    };

    for relay in relays {
        let _ = relay.send(event.clone());
    }
}

pub(crate) async fn emit_profile_global_notification(
    state: &AppState,
    profile_id: &str,
    event: Value,
) {
    let resolved_profile_id = resolve_runtime_profile_entry(&state.config, profile_id).0;
    let relay = {
        let relays = state.relays.lock().await;
        relays.get(&global_relay_key(&resolved_profile_id)).cloned()
    };

    if let Some(relay) = relay {
        let _ = relay.send(event);
    }
}

pub(crate) async fn emit_profile_config_updated(state: &AppState, profile_id: &str, params: Value) {
    emit_profile_global_notification(
        state,
        profile_id,
        json!({
            "kind": "notification",
            "method": "codex-webui/configUpdated",
            "params": params
        }),
    )
    .await;
}
