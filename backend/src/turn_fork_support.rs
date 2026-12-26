use super::*;
use crate::thread_listing_support::{
    build_session_summary_from_thread_payload, create_session_payload, emit_session_summary_updated,
};
use crate::thread_read_support::read_thread_payload;
use crate::thread_support::rename_session_payload;

fn strip_attachment_preamble(value: &str) -> &str {
    let trimmed = value.trim();
    let Some(rest) = trimmed
        .strip_prefix(ATTACHMENT_PREAMBLE_START)
        .and_then(|tail| tail.strip_prefix('\n'))
    else {
        return trimmed;
    };
    let Some((_, tail)) = rest.split_once(&format!("\n{ATTACHMENT_PREAMBLE_END}")) else {
        return trimmed;
    };
    tail.trim()
}

fn recent_messages(turns: &[Value]) -> impl Iterator<Item = (bool, &str)> {
    turns
        .iter()
        .rev()
        .flat_map(|turn| turn["items"].as_array().into_iter().flatten().rev())
        .filter_map(|item| {
            let is_user = match item["type"].as_str()? {
                "userMessage" => true,
                "agentMessage" => false,
                _ => return None,
            };
            let text = item["text"].as_str().or_else(|| item["message"].as_str())?;
            let text = strip_attachment_preamble(text);
            (!text.is_empty()).then_some((is_user, text))
        })
}

// Only the summary survives the fork. Release the history before a possible rollback.
fn fork_thread_metadata(mut response: Value) -> Option<Value> {
    let mut thread = response.get_mut("thread")?.take();
    if let Some(fields) = thread.as_object_mut() {
        fields.remove("turns");
    }
    Some(thread)
}

pub(crate) async fn fork_session_payload(
    state: &AppState,
    profile_id: &str,
    source_session_id: &str,
    mode: &str,
    turn_id: Option<&str>,
    message_text: Option<&str>,
) -> ApiResult<Value> {
    let source_thread = read_thread_payload(state, profile_id, source_session_id, true).await?;
    let source_preferences = with_ui_state_read(state, profile_id, |ui_state| {
        Ok(ui_state
            .get("preferencesByThreadId")
            .and_then(Value::as_object)
            .and_then(|entries| entries.get(source_session_id))
            .cloned()
            .unwrap_or_else(|| {
                json!({
                    "cwd": source_thread.get("cwd").cloned().unwrap_or(Value::Null)
                })
            }))
    })
    .await?;
    let preferences =
        normalize_session_preferences_payload(state, profile_id, source_preferences).await?;
    let turns = source_thread
        .get("turns")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let visible_count = turn_id
        .filter(|value| !value.trim().is_empty())
        .and_then(|turn_id| {
            turns
                .iter()
                .position(|turn| turn.get("id").and_then(Value::as_str) == Some(turn_id))
        })
        .map_or(turns.len(), |index| index + 1);
    let visible_turns = &turns[..visible_count];
    let preview = strip_attachment_preamble(source_thread["preview"].as_str().unwrap_or_default());
    let selected_message_text = message_text
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .or_else(|| {
            recent_messages(visible_turns).find_map(|(is_user, text)| is_user.then_some(text))
        })
        .unwrap_or(preview);
    let source_name = display_thread_name(
        source_thread.get("name").and_then(Value::as_str),
        source_thread.get("preview").and_then(Value::as_str),
    );

    if mode == "fork" {
        if strip_attachment_preamble(selected_message_text).is_empty() {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                "There is no message to fork yet.",
            ));
        }
        let next_name = infer_session_display_title(selected_message_text).or(source_name);
        let rollback_turns = turns.len() - visible_count;
        drop(source_thread);

        let client = app_server_client_for_session(state, profile_id, source_session_id)
            .await
            .map_err(|error| {
                api_error(
                    StatusCode::BAD_GATEWAY,
                    format!("Failed to connect to codex app-server: {error}"),
                )
            })?;
        let response = client
            .request(
                "thread/fork",
                json!({
                    "threadId": source_session_id,
                    "model": preferences.get("model").cloned().unwrap_or(Value::Null),
                    "cwd": preferences.get("cwd").cloned().unwrap_or(Value::Null),
                    "approvalPolicy": preferences.get("approvalPolicy").cloned().unwrap_or_else(|| json!("on-request")),
                    "sandbox": preferences.get("sandboxMode").cloned().unwrap_or_else(|| json!("workspace-write")),
                    "config": preferences_model_context_config(&preferences),
                    "serviceTier": match preferences.get("speed").and_then(Value::as_str) {
                        Some("fast") => Value::String("fast".to_string()),
                        Some("flex") => Value::String("flex".to_string()),
                        _ => Value::Null
                    },
                    "persistExtendedHistory": true
                }),
            )
            .await
            .map_err(|error| {
                api_error(
                    StatusCode::BAD_GATEWAY,
                    format!("Failed to fork the session: {error}"),
                )
            })?;
        let mut forked_thread = fork_thread_metadata(response).ok_or_else(|| {
            api_error(
                StatusCode::BAD_GATEWAY,
                "Codex app-server returned an invalid fork payload.",
            )
        })?;
        let forked_session_id = forked_thread
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                api_error(
                    StatusCode::BAD_GATEWAY,
                    "Codex app-server returned a forked session without an id.",
                )
            })?
            .to_string();
        if rollback_turns > 0 {
            let rolled_back = client
                .request(
                    "thread/rollback",
                    json!({
                        "threadId": forked_session_id,
                        "numTurns": rollback_turns
                    }),
                )
                .await
                .map_err(|error| {
                    api_error(
                        StatusCode::BAD_GATEWAY,
                        format!("Failed to roll back the forked session: {error}"),
                    )
                })?;
            if let Some(thread) = fork_thread_metadata(rolled_back) {
                forked_thread = thread;
            }
        }

        with_ui_state_write(state, profile_id, |ui_state| {
            let Some(preferences_by_thread_id) = ui_state
                .get_mut("preferencesByThreadId")
                .and_then(Value::as_object_mut)
            else {
                return Err(api_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "preferences state is missing",
                ));
            };
            preferences_by_thread_id.insert(forked_session_id.clone(), preferences.clone());
            Ok(())
        })
        .await?;

        if let Some(name) = next_name
            .as_deref()
            .filter(|value| !is_placeholder_thread_name(Some(value)))
        {
            rename_session_payload(state, profile_id, &forked_session_id, name).await?;
            if let Some(thread_object) = forked_thread.as_object_mut() {
                thread_object.insert("name".to_string(), Value::String(name.to_string()));
            }
        }

        let snapshot = read_session_summary_ui_snapshot(state, profile_id).await?;
        let summary = build_session_summary_from_thread_payload(
            &forked_thread,
            &snapshot,
            Some(preferences.clone()),
            None,
        )?;
        emit_session_summary_updated(
            state,
            profile_id,
            &forked_session_id,
            Some(preferences.clone()),
            None,
        )
        .await;
        return Ok(json!({
            "session": summary,
            "draft": "",
            "mode": "fork"
        }));
    }

    if mode != "handoff" {
        return Err(api_error(StatusCode::BAD_REQUEST, "Unsupported fork mode."));
    }

    let source_name_for_handoff = source_name.unwrap_or_else(|| "Source thread".to_string());
    let mut draft = format!(
        "Continue this task in a fresh thread.\n\nSource thread: {source_name_for_handoff}\nWorking directory: {}",
        source_thread["cwd"].as_str().unwrap_or_default()
    );
    draft.truncate(draft.trim_end().len());
    if !preview.is_empty() {
        draft.push_str("\n\nCurrent goal:\n");
        draft.push_str(preview);
    }
    if !selected_message_text.is_empty() {
        draft.push_str("\n\nFocus request:\n");
        draft.push_str(selected_message_text);
    }
    let context = recent_messages(visible_turns).take(8).collect::<Vec<_>>();
    if !context.is_empty() {
        draft.push_str("\n\nRecent context:");
        for (is_user, text) in context.into_iter().rev() {
            draft.push_str(if is_user {
                "\n- User:"
            } else {
                "\n- Assistant:"
            });
            for word in text.split_whitespace() {
                draft.push(' ');
                draft.push_str(word);
            }
        }
    }
    drop(source_thread);
    draft.push_str(
        "\n\nContinue from this handoff, preserve any existing constraints, and begin with the most sensible next step."
    );

    let handoff_name = format!(
        "{} · Handoff",
        if source_name_for_handoff.trim().is_empty()
            || is_placeholder_thread_name(Some(source_name_for_handoff.as_str()))
        {
            infer_session_display_title(&draft).unwrap_or_else(|| "Thread".to_string())
        } else {
            source_name_for_handoff
        }
    );
    let session =
        create_session_payload(state, profile_id, preferences, None, Some(&handoff_name)).await?;
    let handoff_session_id = session
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            api_error(
                StatusCode::BAD_GATEWAY,
                "Forked session summary was invalid.",
            )
        })?
        .to_string();
    let mut saved_draft =
        save_session_draft_payload(state, profile_id, &handoff_session_id, &draft, "message")
            .await?;
    let mut payload = json!({ "session": session, "mode": "handoff" });
    payload["draft"] = saved_draft
        .get_mut("draft")
        .map(Value::take)
        .unwrap_or(Value::String(draft));
    Ok(payload)
}
