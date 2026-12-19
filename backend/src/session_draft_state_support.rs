use super::*;

pub(crate) async fn get_session_draft_payload(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
) -> ApiResult<Value> {
    with_ui_state_read(state, profile_id, |ui_state| {
        let stored = ui_state
            .get("draftsByThreadId")
            .and_then(Value::as_object)
            .and_then(|entries| entries.get(session_id));
        Ok(json!({
            "sessionId": session_id,
            "draft": stored
                .and_then(|entry| entry.get("draft"))
                .and_then(Value::as_str)
                .unwrap_or_default(),
            "intent": stored
                .and_then(|entry| entry.get("intent"))
                .cloned()
                .unwrap_or(Value::Null),
            "updatedAt": stored
                .and_then(|entry| entry.get("updatedAt"))
                .cloned()
                .unwrap_or(Value::Null)
        }))
    })
    .await
}

pub(crate) fn redacted_draft_payload(draft: &Value) -> Value {
    let draft_text = draft
        .get("draft")
        .and_then(Value::as_str)
        .unwrap_or_default();
    json!({
        "sessionId": draft.get("sessionId").cloned().unwrap_or(Value::Null),
        "hasDraft": !draft_text.trim().is_empty(),
        "intent": draft.get("intent").cloned().unwrap_or(Value::Null),
        "updatedAt": draft.get("updatedAt").cloned().unwrap_or(Value::Null)
    })
}

pub(crate) async fn get_session_draft_payload_for_role(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    role: UserRole,
) -> ApiResult<Value> {
    let draft = get_session_draft_payload(state, profile_id, session_id).await?;
    if role_has_admin_access(role) {
        Ok(draft)
    } else {
        Ok(redacted_draft_payload(&draft))
    }
}

fn session_drafts_mut(ui_state: &mut Value) -> ApiResult<&mut serde_json::Map<String, Value>> {
    ui_state
        .get_mut("draftsByThreadId")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| api_error(StatusCode::INTERNAL_SERVER_ERROR, "draft state is missing"))
}

pub(crate) async fn save_session_draft_payload(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    draft: &str,
    intent: &str,
) -> ApiResult<Value> {
    let trimmed = draft.trim();
    if trimmed.is_empty() {
        return clear_session_draft_payload(state, profile_id, session_id).await;
    }

    let normalized_intent = match intent {
        "steer" => "steer",
        "queue" => "queue",
        _ => "message",
    };
    with_ui_state_write_if_changed(state, profile_id, |ui_state| {
        let drafts = session_drafts_mut(ui_state)?;
        let previous = drafts.get(session_id);
        let previous_time = previous.and_then(|entry| entry["updatedAt"].as_u64());
        let (updated_at, changed) = if let Some(timestamp) = previous_time
            && previous.is_some_and(|entry| {
                entry["draft"] == draft && entry["intent"] == normalized_intent
            }) {
            (timestamp, false)
        } else {
            // Edits that restore the original text in one millisecond must still count as newer.
            let timestamp = now_unix_ms().max(previous_time.unwrap_or_default().saturating_add(1));
            drafts.insert(
                session_id.to_string(),
                json!({
                    "draft": draft,
                    "intent": normalized_intent,
                    "updatedAt": timestamp
                }),
            );
            (timestamp, true)
        };
        Ok((
            json!({
                "sessionId": session_id,
                "draft": draft,
                "intent": normalized_intent,
                "updatedAt": updated_at
            }),
            changed,
        ))
    })
    .await
}

pub(crate) async fn session_draft_before_send(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
) -> ApiResult<Option<Value>> {
    with_ui_state_read(state, profile_id, |ui_state| {
        Ok(ui_state["draftsByThreadId"].get(session_id).cloned())
    })
    .await
}

async fn remove_session_draft_if(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    should_clear: impl FnOnce(&Value) -> bool,
) -> ApiResult<()> {
    with_ui_state_write_if_changed(state, profile_id, |ui_state| {
        let drafts = session_drafts_mut(ui_state)?;
        let changed = drafts.get(session_id).is_some_and(should_clear);
        if changed {
            drafts.remove(session_id);
        }
        Ok(((), changed))
    })
    .await
}

pub(crate) async fn clear_sent_session_draft(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    before_send: Option<&Value>,
) -> ApiResult<()> {
    let Some(previous) = before_send else {
        return Ok(());
    };
    // Compare and remove under the same profile lock as saves from other requests.
    remove_session_draft_if(state, profile_id, session_id, |stored| stored == previous).await
}

pub(crate) async fn clear_session_draft_payload(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
) -> ApiResult<Value> {
    remove_session_draft_if(state, profile_id, session_id, |_| true).await?;
    Ok(json!({
        "sessionId": session_id,
        "draft": "",
        "intent": Value::Null,
        "updatedAt": Value::Null
    }))
}
