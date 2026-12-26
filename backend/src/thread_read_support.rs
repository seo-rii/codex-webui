use super::*;

pub(crate) fn is_unmaterialized_thread_error_message(message: &str) -> bool {
    let lowered = message.to_ascii_lowercase();
    lowered.contains("not materialized yet")
        || lowered.contains("includeturns is unavailable before first user message")
        || lowered.contains("thread not loaded")
        || lowered.contains("no rollout found for thread id")
}

// App-server v2 uses `subAgent`; rollouts and state.db use `subagent`.
fn subagent_source(source: &Value) -> Option<&Value> {
    source.get("subAgent").or_else(|| source.get("subagent"))
}

fn thread_agent_field<'a>(thread: &'a Value, camel: &str, snake: &str) -> Option<&'a str> {
    let spawn = thread
        .get("source")
        .and_then(subagent_source)
        .and_then(|agent| agent.get("thread_spawn"));
    [Some(thread), spawn]
        .into_iter()
        .flatten()
        .find_map(|entry| {
            [camel, snake].into_iter().find_map(|key| {
                entry
                    .get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
        })
}

pub(crate) fn thread_agent_nickname(thread: &Value) -> Option<String> {
    thread_agent_field(thread, "agentNickname", "agent_nickname").map(str::to_owned)
}

pub(crate) fn thread_agent_role(thread: &Value) -> Option<String> {
    thread_agent_field(thread, "agentRole", "agent_role").map(str::to_owned)
}

pub(crate) fn thread_source_marks_subagent(source: &Value) -> bool {
    if let Some(worker) = subagent_source(source).or_else(|| source.get("internal")) {
        match worker {
            Value::Object(value) if !value.is_empty() => return true,
            Value::String(value) if !value.trim().is_empty() => return true,
            _ => {}
        }
    }

    let Some(source_text) = source
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return false;
    };
    let source_text = source_text.to_ascii_lowercase();
    // Keep non-interactive worker sessions out of the ordinary session list.
    matches!(
        source_text.as_str(),
        "exec"
            | "subagent"
            | "subagentreview"
            | "subagentcompact"
            | "subagentthreadspawn"
            | "subagentother"
            | "memory_consolidation"
    ) || source_text.starts_with("subagent_")
        || source_text.starts_with("internal_")
}

pub(crate) fn thread_is_subagent(thread: &Value) -> bool {
    // A fork or a shared sessionId alone does not make a thread a child.
    // Private title/translation threads are ephemeral even without a parent.
    thread.get("ephemeral").and_then(Value::as_bool) == Some(true)
        || ["isSubagent", "spawnedSubagent", "spawned_subagent"]
            .iter()
            .any(|key| {
                thread.get(*key).is_some_and(|flag| {
                    flag.as_bool() == Some(true) || flag.as_i64().is_some_and(|n| n != 0)
                })
            })
        || [
            "parentThreadId",
            "parent_thread_id",
            "attachedToThreadId",
            "attached_to_thread_id",
        ]
        .iter()
        .any(|key| {
            thread
                .get(*key)
                .and_then(Value::as_str)
                .is_some_and(|id| !id.trim().is_empty())
        })
        || thread
            .get("source")
            .is_some_and(thread_source_marks_subagent)
        || thread_agent_field(thread, "agentNickname", "agent_nickname").is_some()
        || thread_agent_field(thread, "agentRole", "agent_role").is_some()
}

pub(crate) fn normalize_session_item_type_name(item_type: &str) -> &str {
    match item_type {
        "agent_message" | "assistant_message" | "assistantMessage" => "agentMessage",
        "user_message" => "userMessage",
        "command_execution" => "commandExecution",
        "file_change" => "fileChange",
        "mcp_tool_call" => "mcpToolCall",
        "dynamic_tool_call" => "dynamicToolCall",
        "web_search" => "webSearch",
        "image_view" => "imageView",
        "context_compaction" => "contextCompaction",
        "image_generation" => "imageGeneration",
        "collab_agent_tool_call" => "collabAgentToolCall",
        "entered_review_mode" => "enteredReviewMode",
        "exited_review_mode" => "exitedReviewMode",
        _ => item_type,
    }
}

pub(crate) fn is_internal_session_item_type(item_type: &str) -> bool {
    matches!(
        item_type,
        "task_complete"
            | "turn_aborted"
            | "turn_started"
            | "turn_completed"
            | "agent_reasoning_section_break"
    )
}

pub(crate) const EMPTY_ASSISTANT_RESPONSE_CODE: &str = "EMPTY_ASSISTANT_RESPONSE";

pub(crate) fn session_turn_has_visible_agent_output(turn: &Value) -> bool {
    turn.get("items")
        .and_then(Value::as_array)
        .is_some_and(|items| {
            items.iter().any(|item| {
                let item_type = item
                    .get("type")
                    .and_then(Value::as_str)
                    .map(normalize_session_item_type_name)
                    .unwrap_or("unknown");
                item_type != "userMessage" && !is_internal_session_item_type(item_type)
            })
        })
}

fn turn_error_message(turn: &Value) -> Option<String> {
    turn.get("error")
        .and_then(|error| {
            error
                .get("message")
                .and_then(Value::as_str)
                .or_else(|| error.as_str())
        })
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

pub(crate) fn mark_turn_without_agent_output_failed(
    turn: &mut Value,
    item_id_suffix: impl AsRef<str>,
) -> bool {
    if session_turn_has_visible_agent_output(turn) {
        return false;
    }
    let status = turn.get("status").and_then(Value::as_str);
    let existing_error_message = turn_error_message(turn);
    if !matches!(
        status,
        Some("completed" | "done" | "success" | "failed" | "error" | "systemError")
    ) || (existing_error_message.is_none()
        && !matches!(status, Some("completed" | "done" | "success")))
    {
        return false;
    }
    let Some(message) = existing_error_message else {
        // `turn/completed` notifications intentionally omit authoritative history in
        // current Codex builds. An empty completed turn is hydrated via thread/read;
        // only an explicit Codex error is enough evidence to synthesize a failure.
        return false;
    };

    let turn_id = turn
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("turn")
        .to_string();
    let error_payload = turn
        .get("error")
        .filter(|value| !value.is_null())
        .cloned()
        .unwrap_or_else(|| {
            json!({
                "code": EMPTY_ASSISTANT_RESPONSE_CODE,
                "message": message
            })
        });
    if let Some(turn_object) = turn.as_object_mut() {
        turn_object.insert("status".to_string(), Value::String("failed".to_string()));
        turn_object.insert("error".to_string(), error_payload);
        let items = turn_object
            .entry("items".to_string())
            .or_insert_with(|| Value::Array(Vec::new()));
        if let Some(items) = items.as_array_mut() {
            items.push(json!({
                "id": format!("{}:empty-assistant-response:{}", turn_id, item_id_suffix.as_ref()),
                "type": "agentMessage",
                "text": message,
                "phase": "final_answer",
                "status": "failed"
            }));
        }
        return true;
    }

    false
}

pub(crate) fn normalize_session_item_payload(
    item: &Value,
    turn_id: &str,
    item_index: usize,
) -> Value {
    let mut item = item.clone();
    normalize_item_in_place(&mut item, turn_id, item_index);
    item
}

pub(crate) fn normalize_item_in_place(item: &mut Value, turn_id: &str, item_index: usize) {
    if !item.is_object() {
        *item = json!({});
    }
    if item["id"]
        .as_str()
        .is_none_or(|value| value.trim().is_empty())
    {
        item["id"] = Value::String(format!("{turn_id}:item:{item_index}"));
    }
    let original = item["type"].as_str();
    let normalized = original
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(normalize_session_item_type_name)
        .unwrap_or("unknown");
    if original != Some(normalized) {
        item["type"] = Value::String(normalized.to_owned());
    }
}

pub(crate) fn normalize_session_turn_payload(turn: &Value, turn_index: usize) -> Value {
    let mut turn = turn.clone();
    normalize_turn_in_place(&mut turn, turn_index);
    turn
}

fn normalize_turn_in_place(turn: &mut Value, turn_index: usize) {
    if !turn.is_object() {
        *turn = json!({});
    }
    let turn_id = turn["id"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| format!("turn-{turn_index}"));
    if let Some(items) = turn["items"].as_array_mut() {
        // Generated IDs refer to the native item positions, before filtering.
        let mut item_index = 0;
        items.retain_mut(|item| {
            normalize_item_in_place(item, &turn_id, item_index);
            item_index += 1;
            !is_internal_session_item_type(item["type"].as_str().unwrap_or("unknown"))
        });
    } else {
        turn["items"] = json!([]);
    }
    turn["id"] = Value::String(turn_id);
    turn["status"] =
        Value::String(value_text(&turn["status"]).unwrap_or_else(|| "unknown".to_string()));
    for field in ["error", "startedAt", "completedAt", "durationMs"] {
        if turn.get(field).is_none() {
            turn[field] = Value::Null;
        }
    }
    turn["detailState"] = json!("full");
    turn["hiddenItemCount"] = json!(0);
}

// thread/read owns the native response, including potentially large tool bodies.
// Keep those allocations in place as the metadata and item types are normalized.
fn normalize_thread_payload(mut thread: Value) -> Value {
    if !thread.is_object() {
        thread = json!({});
    }
    if let Some(turns) = thread["turns"].as_array_mut() {
        for (index, turn) in turns.iter_mut().enumerate() {
            normalize_turn_in_place(turn, index);
        }
    } else {
        thread["turns"] = json!([]);
    }
    if !thread["name"].is_string() {
        thread["name"] = Value::Null;
    }
    if !thread["preview"].is_string() {
        thread["preview"] = json!("");
    }
    thread["status"] = Value::String(
        normalized_thread_status(thread.get("status")).unwrap_or_else(|| "unknown".to_string()),
    );
    thread["isSubagent"] = Value::Bool(thread_is_subagent(&thread));
    thread["agentNickname"] = thread_agent_nickname(&thread)
        .map(Value::String)
        .unwrap_or(Value::Null);
    thread["agentRole"] = thread_agent_role(&thread)
        .map(Value::String)
        .unwrap_or(Value::Null);
    thread
}

#[test]
fn native_thread_normalization_preserves_bodies_and_pre_filter_item_ids() {
    let thread = json!({
        "status": {"type": " active "}, "agent_nickname": " Helper ",
        "turns": [null, {"status":{"status":" completed "}, "startedAt":4, "items":[
            {"type":"turn_started"},
            {"id":" ", "type":" command_execution ", "aggregatedOutput":"z".repeat(256 * 1024)},
            {"type":"task_complete"},
            {"id":"native", "type":"assistant_message", "text":"answer"},
            null
        ]}]
    });
    let output = thread["turns"][1]["items"][1]["aggregatedOutput"]
        .as_str()
        .unwrap()
        .as_ptr();
    let thread = normalize_thread_payload(thread);
    assert_eq!(thread["status"], "active");
    assert_eq!(thread["agentNickname"], "Helper");
    assert_eq!(thread["isSubagent"], true);
    assert_eq!(thread["turns"][0]["items"], json!([]));
    let turn = &thread["turns"][1];
    assert_eq!(turn["id"], "turn-1");
    assert_eq!(turn["status"], "completed");
    assert_eq!(turn["startedAt"], 4);
    assert_eq!(turn["items"].as_array().unwrap().len(), 3);
    assert_eq!(turn["items"][0]["id"], "turn-1:item:1");
    assert_eq!(turn["items"][0]["type"], "commandExecution");
    assert_eq!(
        turn["items"][0]["aggregatedOutput"]
            .as_str()
            .unwrap()
            .as_ptr(),
        output
    );
    assert_eq!(
        turn["items"][1],
        json!({"id":"native", "type":"agentMessage","text":"answer"})
    );
    assert_eq!(
        turn["items"][2],
        json!({"id":"turn-1:item:4", "type":"unknown"})
    );
}

pub(crate) fn active_turn_id_from_turns(turns: &[Value]) -> Option<String> {
    turns.iter().rev().find_map(|turn| {
        (turn.get("status").and_then(Value::as_str) == Some("inProgress"))
            .then(|| {
                turn.get("id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_default()
            })
            .filter(|value| !value.is_empty())
    })
}

pub(crate) const ACTIVE_TURN_LOOKUP_TIMEOUT: Duration = Duration::from_millis(350);

// A single turn can confirm the expected live ID. Missing, stale or incomplete
// pages do not establish that a turn has finished.
pub(crate) async fn read_matching_active_turn(
    client: &AppServerClient,
    session_id: &str,
    expected: &str,
) -> Option<Value> {
    let params = json!({
        "threadId": session_id,
        "sortDirection": "desc",
        "limit": 1,
        "itemsView": "full"
    });
    let mut response = client
        .request_with_timeout(
            "thread/turns/list",
            params,
            ACTIVE_TURN_LOOKUP_TIMEOUT,
            false,
        )
        .await
        .ok()?;
    let turn = response.get_mut("data")?.as_array_mut()?.pop()?;
    (turn["id"] == expected && turn["status"] == "inProgress" && turn["items"].is_array())
        .then_some(turn)
}

pub(crate) async fn list_session_attachments_payload(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
) -> ApiResult<Vec<Value>> {
    let attachments = list_session_attachment_records(state, profile_id, session_id)
        .await
        .map_err(|error| api_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
    Ok(attachments
        .iter()
        .map(attachment_payload_from_record)
        .collect())
}

pub(crate) async fn read_thread_payload(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    include_turns: bool,
) -> ApiResult<Value> {
    let client = app_server_client_for_session(state, profile_id, session_id)
        .await
        .map_err(|error| {
            api_error(
                StatusCode::BAD_GATEWAY,
                format!("Failed to connect to codex app-server: {error}"),
            )
        })?;
    let mut response = match client
        .request(
            "thread/read",
            json!({
                "threadId": session_id,
                "includeTurns": include_turns
            }),
        )
        .await
    {
        Ok(response) => response,
        Err(error)
            if include_turns && is_unmaterialized_thread_error_message(&error.to_string()) =>
        {
            client
                .request(
                    "thread/read",
                    json!({
                        "threadId": session_id,
                        "includeTurns": false
                    }),
                )
                .await
                .map_err(|fallback_error| {
                    api_error(
                        StatusCode::BAD_GATEWAY,
                        format!("Failed to read the session: {fallback_error}"),
                    )
                })?
        }
        Err(error) => {
            return Err(api_error(
                StatusCode::BAD_GATEWAY,
                format!("Failed to read the session: {error}"),
            ));
        }
    };
    let thread = response.get_mut("thread").map(Value::take).ok_or_else(|| {
        api_error(
            StatusCode::BAD_GATEWAY,
            "Codex app-server returned an invalid thread payload.",
        )
    })?;
    Ok(normalize_thread_payload(thread))
}

pub(crate) async fn read_thread_metadata_payload(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
) -> ApiResult<Value> {
    match read_thread_payload(state, profile_id, session_id, false).await {
        Ok(thread) => Ok(thread),
        Err(read_error) => {
            if let Some(thread) =
                read_state_thread_metadata_by_session_id(state, profile_id, session_id, None)
                    .await?
            {
                return Ok(thread);
            }
            if let Some(thread) =
                read_rollout_thread_metadata_by_session_id(state, profile_id, session_id).await?
            {
                return Ok(thread);
            }

            let client = match app_server_client(state, profile_id).await {
                Ok(client) => client,
                Err(_) => return Err(read_error),
            };

            for archived in [false, true] {
                let mut cursor: Option<String> = None;
                let mut seen_cursors = HashSet::new();
                let mut page_count = 0usize;
                loop {
                    let mut response = match client
                        .request(
                            "thread/list",
                            json!({
                                "limit": 200,
                                "archived": archived,
                                "cursor": cursor.clone()
                            }),
                        )
                        .await
                    {
                        Ok(response) => response,
                        Err(_) => return Err(read_error),
                    };
                    page_count += 1;
                    if let Some(thread) = response
                        .get_mut("data")
                        .and_then(Value::as_array_mut)
                        .into_iter()
                        .flatten()
                        .find(|thread| thread.get("id").and_then(Value::as_str) == Some(session_id))
                    {
                        return Ok(normalize_thread_payload(thread.take()));
                    }

                    cursor = bounded_pagination_cursor(
                        &mut seen_cursors,
                        response.get("nextCursor").and_then(Value::as_str),
                        page_count,
                        32,
                    )
                    .unwrap_or(None);
                    if cursor.is_none() {
                        break;
                    }
                }
            }

            Err(read_error)
        }
    }
}

pub(crate) async fn read_local_thread_metadata_payload(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
) -> ApiResult<Option<Value>> {
    if let Some(thread) =
        read_state_thread_metadata_by_session_id(state, profile_id, session_id, None).await?
    {
        return Ok(Some(thread));
    }
    read_rollout_thread_metadata_by_session_id(state, profile_id, session_id).await
}

pub(crate) async fn resolve_session_profile_id(
    state: &AppState,
    requested_profile_id: &str,
    session_id: &str,
) -> String {
    let requested_runtime_key = runtime_session_key(requested_profile_id, session_id);
    let requested_has_assignment = state
        .session_app_server_assignments
        .lock()
        .await
        .contains_key(&requested_runtime_key);
    if requested_has_assignment {
        return requested_profile_id.to_string();
    }
    let (_, profiles) = runtime_profiles_snapshot(&state.config);
    if profiles.len() == 1 && profiles.contains_key(requested_profile_id) {
        return requested_profile_id.to_owned();
    }
    if let Some(thread) =
        read_local_thread_metadata_payload(state, requested_profile_id, session_id)
            .await
            .ok()
            .flatten()
    {
        // A moved thread can remain in the source profile's state DB. Treat that
        // metadata as stale unless the profile still owns a materialized rollout.
        if resolve_rollout_path(state, requested_profile_id, session_id, &thread).is_some() {
            return requested_profile_id.to_string();
        }
    }

    for candidate_profile_id in profiles.keys() {
        if candidate_profile_id == requested_profile_id {
            continue;
        }
        let candidate_runtime_key = runtime_session_key(candidate_profile_id, session_id);
        if state
            .session_app_server_assignments
            .lock()
            .await
            .contains_key(&candidate_runtime_key)
        {
            return candidate_profile_id.clone();
        }
        if let Some(thread) =
            read_local_thread_metadata_payload(state, candidate_profile_id, session_id)
                .await
                .ok()
                .flatten()
        {
            if resolve_rollout_path(state, candidate_profile_id, session_id, &thread).is_some() {
                return candidate_profile_id.clone();
            }
        }
    }

    requested_profile_id.to_string()
}

pub(crate) fn resolve_rollout_path(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    thread: &Value,
) -> Option<PathBuf> {
    let profile = resolve_runtime_profile(&state.config, profile_id);
    if let Some(path) = thread
        .get("rolloutPath")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .filter(|path| path.is_file() && path.starts_with(&profile.codex_home))
    {
        return Some(path);
    }
    let created_at = thread
        .get("createdAt")
        .and_then(Value::as_i64)
        .unwrap_or_default();
    let created_at_seconds = if created_at > 10_000_000_000 {
        created_at / 1000
    } else {
        created_at
    };

    if created_at_seconds > 0 {
        if let Ok(base) = time::OffsetDateTime::from_unix_timestamp(created_at_seconds) {
            for offset in [0_i64, -1, 1] {
                let Some(candidate) = base.checked_add(time::Duration::days(offset)) else {
                    continue;
                };
                let date = candidate.date();
                let day_directory = profile
                    .codex_home
                    .join("sessions")
                    .join(date.year().to_string())
                    .join(format!("{:02}", u8::from(date.month())))
                    .join(format!("{:02}", date.day()));
                if let Ok(entries) = fs::read_dir(&day_directory) {
                    for entry in entries.flatten() {
                        if entry
                            .file_name()
                            .to_str()
                            .is_some_and(|name| name.ends_with(&format!("{session_id}.jsonl")))
                        {
                            return Some(entry.path());
                        }
                    }
                }
            }
        }
    }

    let archived_directory = profile.codex_home.join("archived_sessions");
    if let Ok(entries) = fs::read_dir(archived_directory) {
        for entry in entries.flatten() {
            if entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.ends_with(&format!("{session_id}.jsonl")))
            {
                return Some(entry.path());
            }
        }
    }

    None
}

pub(crate) async fn emit_session_notification(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    event: Value,
) {
    let resolved_profile_id = resolve_runtime_profile_entry(&state.config, profile_id).0;
    let relay_key = session_relay_key(&resolved_profile_id, session_id);
    emit_session_relay_event(state, relay_key, event).await;
}

pub(crate) async fn emit_session_relay_event(
    state: &AppState,
    relay_key: String,
    mut event: Value,
) {
    // The relay drops empty deltas. Numbering one would make the next real
    // event look like a gap and force clients to reload the session.
    if event["method"]
        .as_str()
        .is_some_and(notification_method_is_stream_delta)
        && event["params"]["delta"].as_str().is_none_or(str::is_empty)
    {
        return;
    }

    // Acquire the relay before advancing the cursor. No await or concurrent
    // snapshot may separate a sequence assignment from its publication.
    let relays = state.relays.lock().await;
    let relay = relays.get(&relay_key);
    let mut sequences = state.session_event_sequences.lock().await;
    let sequence = sequences.entry(relay_key).or_default();
    *sequence = sequence.saturating_add(1);
    let Some(relay) = relay.filter(|relay| relay.receiver_count() > 0) else {
        return;
    };
    let sequence = *sequence;
    if let Some(event) = event.as_object_mut() {
        event.insert(
            "streamEpoch".to_string(),
            Value::String(state.session_event_epoch.to_string()),
        );
        event.insert("streamSequenceStart".to_string(), json!(sequence));
        event.insert("streamSequence".to_string(), json!(sequence));
    }
    let _ = relay.send(event);
}

pub(crate) async fn session_stream_boundary(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
) -> (String, u64) {
    let resolved_profile_id = resolve_runtime_profile_entry(&state.config, profile_id).0;
    let relay_key = session_relay_key(&resolved_profile_id, session_id);
    let sequence = state
        .session_event_sequences
        .lock()
        .await
        .get(&relay_key)
        .copied()
        .unwrap_or_default();
    (state.session_event_epoch.to_string(), sequence)
}
