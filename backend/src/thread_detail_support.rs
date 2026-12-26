use super::*;

const SESSION_DETAIL_ROLLOUT_TAIL_INITIAL_BYTES: u64 = 512 * 1024;
const SESSION_DETAIL_ROLLOUT_TAIL_MAX_BYTES: u64 = 8 * 1024 * 1024;
const SESSION_COMPLETION_ROLLOUT_TAIL_INITIAL_BYTES: u64 = 512 * 1024;
const SESSION_DETAIL_GOAL_TIMEOUT_MS: u64 = 150;
const SESSION_DETAIL_ACTIVE_RECONCILE_TIMEOUT_MS: u64 = 1_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SessionTurnDetailMode {
    Collapsed,
    Expanded,
}

pub(crate) struct LocalRolloutTurnWindow {
    pub(crate) turns: Vec<Value>,
    pub(crate) loaded_start: usize,
    pub(crate) known_total_turns: Option<usize>,
    pub(crate) truncated: bool,
    pub(crate) trailing_incomplete: bool,
    pub(crate) changed_during_read: bool,
    pub(crate) file_size: u64,
    pub(crate) token_usage: Value,
    pub(crate) recovery: Option<RolloutRecoveryInfoPayload>,
    pub(crate) modified_at_ms: Option<u64>,
}

pub(crate) struct LocalRolloutRuntimeEvidence {
    pub(crate) status: String,
    pub(crate) modified_at_ms: Option<u64>,
}

pub(crate) struct RolloutRecord {
    pub(crate) value: Value,
    pub(crate) absolute_offset: u64,
}

pub(crate) struct RolloutRecordWindow {
    pub(crate) records: Vec<RolloutRecord>,
    pub(crate) truncated: bool,
    pub(crate) corruption_detected: bool,
    pub(crate) trailing_incomplete: bool,
    pub(crate) changed_during_read: bool,
    pub(crate) file_size: u64,
    pub(crate) modified_at_ms: Option<u64>,
}

async fn clear_completed_session_highlight_on_open(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
) {
    let has_completed_highlight = with_ui_state_read(state, profile_id, |ui_state| {
        Ok(ui_state
            .get("highlightsByThreadId")
            .and_then(Value::as_object)
            .and_then(|entries| entries.get(session_id))
            .and_then(|highlight| highlight.get("kind"))
            .and_then(Value::as_str)
            == Some("completed"))
    })
    .await
    .unwrap_or(false);

    if has_completed_highlight {
        set_session_highlight(state, profile_id, session_id, None).await;
    }
}

async fn session_pending_requests_payload(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
) -> Vec<Value> {
    let runtime_key = runtime_session_key(
        &resolve_runtime_profile_entry(&state.config, profile_id).0,
        session_id,
    );
    let mut requests = state
        .pending_server_requests
        .lock()
        .await
        .get(&runtime_key)
        .map(|entries| {
            entries
                .iter()
                .map(|(request_id, pending)| {
                    json!({
                        "id": request_id,
                        "method": pending.method,
                        "params": pending.params,
                        "createdAt": pending.created_at
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    requests.sort_by(|left, right| {
        right
            .get("createdAt")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .cmp(
                left.get("createdAt")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            )
    });
    requests
}

pub(crate) fn detail_item_type(item: &Value) -> &str {
    normalize_session_item_type_name(
        item.get("type")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .trim(),
    )
}

fn has_async_questions(item: &Value) -> bool {
    item["questions"].as_array().is_some_and(|questions| {
        questions.iter().any(|question| {
            question["title"]
                .as_str()
                .is_some_and(|title| !title.trim().is_empty())
        })
    })
}

// Codex also marks asynchronous messages as final_answer. Delivery and
// structured questions distinguish them from the turn's actual reply.
pub(crate) fn is_async_agent_message(item: &Value) -> bool {
    (item["delivery"] == "async" || has_async_questions(item))
        && detail_item_type(item) == "agentMessage"
}

fn is_reply_candidate(item: &Value) -> bool {
    detail_item_type(item) == "agentMessage" && !is_async_agent_message(item)
}

pub(crate) fn agent_message_text(item: &Value) -> Option<std::borrow::Cow<'_, str>> {
    fn text_field<'a>(value: &'a Value, fields: &[&str]) -> Option<&'a str> {
        std::iter::once(value)
            .chain(fields.iter().map(|key| &value[*key]))
            .filter_map(Value::as_str)
            .find(|text| !text.trim().is_empty())
    }
    if let Some(text) = text_field(item, &["text", "message", "value"]) {
        return Some(text.into());
    }
    let mut parts = item["content"]
        .as_array()?
        .iter()
        .filter_map(|part| text_field(part, &["text", "content", "value"]));
    let mut text = std::borrow::Cow::Borrowed(parts.next()?);
    for part in parts {
        text.to_mut().push_str("\n\n");
        text.to_mut().push_str(part);
    }
    Some(text)
}

pub(crate) fn final_agent_index(turn: &Value, status: &str, items: &[Value]) -> Option<usize> {
    let successful = matches!(status, "completed" | "done" | "success");
    let terminal = successful
        || matches!(
            status,
            "failed"
                | "error"
                | "systemError"
                | "interrupted"
                | "cancelled"
                | "canceled"
                | "aborted"
        );
    // Some completed legacy turns label every message as commentary. A status
    // inferred from inactivity alone cannot distinguish progress from an answer.
    let allow_commentary =
        successful && turn["error"].is_null() && turn["completionInferred"] != true;
    let mut legacy = None;
    let mut commentary = None;
    for (index, item) in items.iter().enumerate().rev() {
        if !is_reply_candidate(item) || agent_message_text(item).is_none() {
            continue;
        }
        match item["phase"].as_str() {
            Some("final_answer" | "finalAnswer") => return Some(index),
            None | Some("") if terminal && legacy.is_none() => legacy = Some(index),
            Some("commentary") if allow_commentary && commentary.is_none() => {
                commentary = Some(index)
            }
            _ => {}
        }
    }
    legacy.or(commentary)
}

pub(crate) fn summarize_session_turn_for_detail_payload(
    turn: &Value,
    turn_index: usize,
    detail_mode: SessionTurnDetailMode,
) -> Value {
    let mut summarized: serde_json::Map<_, _> = turn
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(key, _)| key.as_str() != "items")
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let turn_id = turn
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| format!("turn-{turn_index}"));
    let turn_status = value_text(turn.get("status").unwrap_or(&Value::Null))
        .unwrap_or_else(|| "unknown".to_string());
    let items = turn
        .get("items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();

    let collapsed = detail_mode == SessionTurnDetailMode::Collapsed;
    let final_index = collapsed
        .then(|| final_agent_index(turn, &turn_status, items))
        .flatten();
    let mut hidden_item_count = if collapsed {
        turn.get("hiddenItemCount")
            .and_then(Value::as_u64)
            .unwrap_or_default()
    } else {
        0
    };
    let items = items
        .iter()
        .enumerate()
        .filter_map(|(item_index, item)| {
            let item_type = detail_item_type(item);
            if is_internal_session_item_type(item_type) {
                return None;
            }
            // Native snapshots can carry message/content instead of text. An
            // empty streaming placeholder is neither an answer nor hidden work.
            let fallback_text = if item_type == "agentMessage"
                && item["text"]
                    .as_str()
                    .is_none_or(|text| text.trim().is_empty())
            {
                Some(
                    agent_message_text(item)
                        .or_else(|| has_async_questions(item).then_some("".into()))?,
                )
            } else {
                None
            };
            if collapsed
                && item_type != "userMessage"
                && final_index != Some(item_index)
                && !is_async_agent_message(item)
            {
                hidden_item_count += 1;
                return None;
            }
            if matches!(
                item_type,
                "commandExecution" | "fileChange" | "mcpToolCall" | "dynamicToolCall" | "webSearch"
            ) {
                return Some(prepare_session_deferred_item_payload(
                    item, &turn_id, item_index,
                ));
            }
            if item_type == "imageGeneration"
                && let Some(mut preview) = deferred_image_payload(item, &turn_id, item_index)
            {
                preview["detailPreview"] = json!("Generated image payload is available on demand.");
                return Some(preview);
            }
            let mut normalized = normalize_session_item_payload(item, &turn_id, item_index);
            if let Some(text) = fallback_text {
                normalized["text"] = Value::String(text.into_owned());
            }
            Some(normalized)
        })
        .collect::<Vec<_>>();
    summarized.insert("id".to_string(), Value::String(turn_id));
    summarized.insert("items".to_string(), Value::Array(items));
    summarized.insert("status".to_string(), Value::String(turn_status));
    summarized
        .entry("error".to_string())
        .or_insert_with(|| Value::Null);
    summarized
        .entry("startedAt".to_string())
        .or_insert_with(|| Value::Null);
    summarized
        .entry("completedAt".to_string())
        .or_insert_with(|| Value::Null);
    summarized
        .entry("durationMs".to_string())
        .or_insert_with(|| Value::Null);
    summarized.insert(
        "detailState".to_string(),
        Value::String(
            if hidden_item_count > 0 {
                "summary"
            } else {
                "full"
            }
            .to_string(),
        ),
    );
    summarized.insert(
        "hiddenItemCount".to_string(),
        Value::from(hidden_item_count),
    );
    Value::Object(summarized)
}

fn summarize_completed_turn_tail_payload(turn: &Value, turn_index: usize) -> Value {
    let mut summarized = summarize_session_turn_for_detail_payload(
        turn,
        turn_index,
        SessionTurnDetailMode::Collapsed,
    );
    let turn_id = summarized["id"].as_str().unwrap_or("turn").to_owned();
    if let Some(items) = summarized["items"].as_array_mut() {
        for item in items {
            if is_reply_candidate(item) && item["phase"] != "commentary" {
                let content_version = payload_cache_version(&json!({
                    "turnId": turn_id,
                    "type": "agentMessage",
                    "text": item["text"].as_str().unwrap_or_default(),
                }));
                item["completionLineage"] =
                    Value::String(format!("{turn_id}:final-agent:{content_version}"));
            }
        }
    }
    summarized
}

fn summarize_turn_for_rollback_target(turn: &Value, items: &[Value]) -> String {
    let message = |kind: &str| {
        items.iter().find_map(|item| {
            if item["type"] != kind {
                return None;
            }
            item.get("text")
                .or_else(|| item.get("message"))
                .and_then(value_text_ref)
        })
    };
    let text = message("userMessage")
        .or_else(|| message("agentMessage"))
        .or_else(|| value_text_ref(&turn["id"]))
        .unwrap_or("Rollback target");

    // Collapse whitespace only as far as the visible preview.
    let mut was_space = false;
    let mut chars = text.chars().filter_map(|ch| {
        let space = ch.is_whitespace();
        let repeated = space && was_space;
        was_space = space;
        (!repeated).then_some(if space { ' ' } else { ch })
    });
    let mut preview: String = chars.by_ref().take(120).collect();
    if chars.next().is_some() {
        if preview.ends_with(' ') {
            preview.pop();
        }
        preview.push_str("...");
    }
    preview
}

fn rollback_targets_from_turns(
    turns: &[Value],
    loaded_start: usize,
    known_total_turns: Option<usize>,
    truncated_before: bool,
) -> Value {
    let targets = turns
        .iter()
        .enumerate()
        .filter_map(|(index, turn)| {
            let later_turns = turns.len().saturating_sub(index + 1);
            if later_turns == 0 {
                return None;
            }
            let items = turn.get("items")?.as_array()?;
            if !items
                .iter()
                .any(|item| item.get("type").and_then(Value::as_str) == Some("userMessage"))
            {
                return None;
            }
            Some(json!({
                "turnId": turn.get("id").cloned().unwrap_or(Value::Null),
                "turnIndex": loaded_start.saturating_add(index),
                "numTurns": later_turns,
                "preview": summarize_turn_for_rollback_target(turn, items),
                "startedAt": turn.get("startedAt").cloned().unwrap_or(Value::Null),
                "completedAt": turn.get("completedAt").cloned().unwrap_or(Value::Null)
            }))
        })
        .collect::<Vec<_>>();
    let mut payload = json!({
        "loadedStart": loaded_start,
        "loadedTurns": turns.len(),
        "totalTurns": known_total_turns.map(Value::from).unwrap_or(Value::Null),
        "truncatedBefore": truncated_before
    });
    payload["targets"] = Value::Array(targets);
    payload
}

#[test]
fn rollback_previews_bound_unicode_text_after_collapsing_whitespace() {
    let turns = [
        json!({"id":"a","items":[
            {"type":"commandExecution","aggregatedOutput":"x".repeat(256 * 1024)},
            {"type":"userMessage","text":{"value": format!("  {}\n\t  뒤쪽", "가".repeat(119))}}
        ]}),
        json!({"id":"b","items":[
            {"type":"userMessage","text":"  "},
            {"type":"agentMessage","message": format!("{}\t   b", "a".repeat(118))}
        ]}),
        json!({"id":"c","items":[{"type":"agentMessage","text":"no user"}]}),
        json!({"id":"d","items":[{"type":"userMessage","text":"latest"}]}),
    ];
    let page = rollback_targets_from_turns(&turns, 5, Some(9), true);
    let targets = page["targets"].as_array().unwrap();
    assert_eq!(targets.len(), 2);
    assert_eq!(targets[0]["preview"], format!("{}...", "가".repeat(119)));
    assert_eq!(targets[0]["turnIndex"], 5);
    assert_eq!(targets[0]["numTurns"], 3);
    assert_eq!(targets[1]["preview"], format!("{} b", "a".repeat(118)));
}

fn parse_rollout_timestamp_ms(record: &Value) -> Option<i64> {
    record
        .get("timestamp")
        .and_then(Value::as_str)
        .and_then(|value| {
            time::OffsetDateTime::parse(
                value.trim(),
                &time::format_description::well_known::Rfc3339,
            )
            .ok()
        })
        .map(|timestamp| timestamp.unix_timestamp_nanos() / 1_000_000)
        .and_then(|value| i64::try_from(value).ok())
}

fn new_rollout_turn(turn_id: String, status: &str, started_at: Option<i64>) -> Value {
    json!({
        "id": turn_id,
        "status": status,
        "error": Value::Null,
        "startedAt": started_at.map(Value::from).unwrap_or(Value::Null),
        "completedAt": Value::Null,
        "durationMs": Value::Null,
        "items": []
    })
}

#[derive(Default)]
struct RolloutTurnIndex {
    current: Option<usize>,
    by_id: HashMap<String, usize>,
    item_indices: Vec<Option<Box<RolloutItemIndex>>>,
    pending_async: HashMap<usize, HashMap<AsyncMessageKey, PendingAsyncMessages>>,
}

struct PendingAsyncMessages {
    identified: bool,
    indices: VecDeque<usize>,
}

#[derive(Default)]
struct RolloutItemIndex {
    indexed_len: usize,
    by_id: HashMap<String, usize>,
}

impl RolloutItemIndex {
    fn find(&mut self, items: &[Value], id: &str) -> Option<usize> {
        // Final-answer and error synthesis can append directly. Index any newly
        // appended rows before looking up the first occurrence of an ID.
        for (offset, item) in items[self.indexed_len..].iter().enumerate() {
            if let Some(id) = item["id"].as_str()
                && !self.by_id.contains_key(id)
            {
                self.by_id.insert(id.to_owned(), self.indexed_len + offset);
            }
        }
        self.indexed_len = items.len();
        self.by_id.get(id).copied()
    }
}

impl RolloutTurnIndex {
    fn ensure(
        &mut self,
        turns: &mut Vec<Value>,
        turn_id: Option<&str>,
        timestamp_ms: Option<i64>,
    ) -> usize {
        let (turn_id, status) = match turn_id.map(str::trim).filter(|id| !id.is_empty()) {
            Some(id) => {
                if let Some(&index) = self.by_id.get(id) {
                    self.current = Some(index);
                    return index;
                }
                (id.to_owned(), "inProgress")
            }
            None => {
                if let Some(index) = self.current {
                    return index;
                }
                (format!("rollout-turn-{}", turns.len()), "completed")
            }
        };

        let index = turns.len();
        // A generated id can match an older explicit id. Preserve the first match.
        self.by_id.entry(turn_id.clone()).or_insert(index);
        let mut turn = new_rollout_turn(turn_id, status, timestamp_ms);
        if status == "completed" {
            turn["completionInferred"] = json!(true);
        }
        turns.push(turn);
        self.item_indices.push(None);
        self.current = Some(index);
        index
    }

    fn rollback(&mut self, turns: &mut Vec<Value>, count: usize) {
        if count == 0 {
            return;
        }
        let keep = turns.len().saturating_sub(count);
        for turn in turns.drain(keep..) {
            if let Some(id) = turn.get("id").and_then(Value::as_str)
                && self.by_id.get(id).is_some_and(|&index| index >= keep)
            {
                self.by_id.remove(id);
            }
        }
        self.item_indices.truncate(keep);
        self.pending_async.retain(|index, _| *index < keep);
        self.current = keep.checked_sub(1);
    }

    fn item_position(&mut self, turn: usize, items: &[Value], id: &str) -> Option<usize> {
        if items.len() < 16 {
            return items
                .iter()
                .position(|item| item["id"].as_str() == Some(id));
        }
        self.item_indices[turn]
            .get_or_insert_with(Default::default)
            .find(items, id)
    }

    fn push_item(&mut self, turns: &mut [Value], turn: usize, item: Value) {
        let items = turns[turn]["items"].as_array_mut().unwrap();
        if let Some(id) = item["id"].as_str().filter(|id| !id.is_empty())
            && self.item_position(turn, items, id).is_some()
        {
            return;
        }
        items.push(item);
    }

    // Async tools write both a function call (with the ID used to answer)
    // and an agent event (typically without an ID). Pair each occurrence once
    // within its turn, retaining repeated prompts and the native event text.
    fn push_async_message(
        &mut self,
        turns: &mut [Value],
        turn: usize,
        mut item: Value,
        offset: u64,
    ) {
        let id = item["id"].as_str().filter(|id| !id.is_empty());
        let identified = id.is_some();
        if let Some(id) = id
            && self
                .item_position(turn, turns[turn]["items"].as_array().unwrap(), id)
                .is_some()
        {
            return;
        }
        if !identified {
            item["id"] = Value::String(format!(
                "{}:agent:{offset}",
                turns[turn]["id"].as_str().unwrap_or("turn")
            ));
        }
        let items = turns[turn]["items"].as_array_mut().unwrap();
        let pending = self.pending_async.entry(turn).or_default();
        let key = async_message_key(&item);
        // All unmatched copies of a question come from the same stream.
        // The other stream consumes them in the order in which they arrived.
        if let Some(group) = pending.get_mut(&key)
            && group.identified != identified
            && let Some(previous) = group.indices.pop_front()
        {
            if group.indices.is_empty() {
                pending.remove(&key);
            }
            if identified {
                let old = items[previous]["id"].take();
                let new = item["id"].take();
                if let Some(index) = self.item_indices[turn].as_mut()
                    && let (Some(from), Some(to)) = (old.as_str(), new.as_str())
                {
                    index.by_id.remove(from);
                    index.by_id.insert(to.to_owned(), previous);
                }
                items[previous]["asyncReplayId"] = old;
                items[previous]["id"] = new;
            } else {
                item["id"] = items[previous]["id"].take();
                items[previous] = item;
            }
        } else {
            pending
                .entry(key)
                .or_insert_with(|| PendingAsyncMessages {
                    identified,
                    indices: VecDeque::new(),
                })
                .indices
                .push_back(items.len());
            items.push(item);
        }
    }

    fn update_item(
        &mut self,
        turns: &mut [Value],
        turn: usize,
        id: &str,
        update: impl FnOnce(&mut Value),
    ) -> bool {
        let items = turns[turn]["items"].as_array_mut().unwrap();
        let Some(position) = self.item_position(turn, items, id) else {
            return false;
        };
        update(&mut items[position]);
        true
    }

    fn item_target(
        &mut self,
        turns: &mut Vec<Value>,
        turn_id: Option<&str>,
        timestamp_ms: Option<i64>,
    ) -> usize {
        let current = self.current;
        let index = self.ensure(turns, turn_id, timestamp_ms);
        // A scoped message or tool result can arrive after the next task starts.
        self.current = current.or(Some(index));
        index
    }
}

fn rollout_phase_can_confirm_final(phase: Option<&str>) -> bool {
    matches!(phase, None | Some("" | "final_answer" | "finalAnswer"))
}

#[derive(Clone, Copy)]
enum RolloutFinalSource {
    ModelMessage,
    TaskComplete,
}

struct PendingRolloutFinal {
    index: usize,
    source: RolloutFinalSource,
}

#[derive(Default)]
struct RolloutFinals {
    pending: Vec<PendingRolloutFinal>,
    confirmed: Option<usize>,
}

// The model response, agent event and task completion can report the same
// answer in any order. Keep the first item's ID so refreshes can merge it.
fn confirm_rollout_final(
    turn: &mut serde_json::Map<String, Value>,
    text: &str,
    fallback_id: String,
    source: RolloutFinalSource,
    finals: &mut RolloutFinals,
) {
    let Some(items) = turn.get_mut("items").and_then(Value::as_array_mut) else {
        return;
    };
    let index = if let Some(index) = items.iter().rposition(|item| {
        is_reply_candidate(item)
            && rollout_phase_can_confirm_final(item["phase"].as_str())
            && item["text"].as_str() == Some(text)
    }) {
        items[index]["phase"] = json!("final_answer");
        if matches!(source, RolloutFinalSource::ModelMessage)
            && let Some(entry) = finals.pending.iter_mut().find(|entry| entry.index == index)
        {
            entry.source = source;
        }
        index
    } else {
        let index = items.len();
        finals.pending.push(PendingRolloutFinal { index, source });
        items.push(
            json!({"id": fallback_id, "type": "agentMessage", "text": text, "phase": "final_answer"}),
        );
        index
    };
    if matches!(source, RolloutFinalSource::TaskComplete) {
        finals.confirmed = Some(index);
    }
}

fn parse_function_call_arguments(payload: &Value) -> Value {
    payload
        .get("arguments")
        .or_else(|| payload.get("input"))
        .and_then(Value::as_str)
        .and_then(|arguments| serde_json::from_str::<Value>(arguments).ok())
        .or_else(|| payload.get("arguments").cloned())
        .or_else(|| payload.get("input").cloned())
        .unwrap_or_else(|| json!({}))
}

#[derive(Eq, Hash, PartialEq)]
enum AsyncMessageKey {
    Questions(Vec<(Value, Value)>),
    Text(Value),
}

fn async_message_key(item: &Value) -> AsyncMessageKey {
    match item["questions"].as_array() {
        Some(questions) if !questions.is_empty() => AsyncMessageKey::Questions(
            questions
                .iter()
                .map(|q| (q["title"].clone(), q["options"].clone()))
                .collect(),
        ),
        _ => AsyncMessageKey::Text(item["text"].clone()),
    }
}

fn is_async_message_tool(name: Option<&str>) -> bool {
    matches!(
        name,
        Some("request_user_input_async" | "send_user_message_async" | "send_message_to_user_async")
    )
}

fn async_message_from_rollout_call(payload: &Value) -> Option<Value> {
    if !is_async_message_tool(payload["name"].as_str())
        || !matches!(payload["namespace"].as_str(), None | Some("message_user"))
    {
        return None;
    }
    let id = payload["call_id"].as_str()?.trim();
    if id.is_empty() {
        return None;
    }
    let mut args = parse_function_call_arguments(payload);
    let (text, questions) = if payload["name"] == "send_message_to_user_async" {
        let text = args["message"].as_str()?.trim();
        if text.is_empty() {
            return None;
        }
        (text.to_owned(), Value::Null)
    } else {
        // Rebuild the native display text only from the typed arguments. A
        // regular request_user_input has a different schema and RPC lifecycle.
        let questions = args.get_mut("questions")?.take();
        let mut text = String::new();
        for question in questions.as_array()? {
            let title = question["title"].as_str()?;
            if title.trim().is_empty() {
                return None;
            }
            if !text.is_empty() {
                text.push_str("\n\n");
            }
            text.push_str(title);
            if !question["options"].is_null() {
                let options = question["options"].as_array()?;
                if options.is_empty() {
                    return None;
                }
                for option in options {
                    let option = option.as_str()?;
                    if option.trim().is_empty() {
                        return None;
                    }
                    text.push_str("\n- ");
                    text.push_str(option);
                }
            }
        }
        if text.is_empty() {
            return None;
        }
        (text, questions)
    };
    Some(json!({
        "id": id, "type": "agentMessage", "phase": "final_answer",
        "delivery": "async", "text": text, "questions": questions
    }))
}

fn copy_rollout_item_metadata(payload: &Value, item: &mut serde_json::Map<String, Value>) {
    for (target_key, source_keys) in [
        ("annotations", ["annotations", "annotations"]),
        (
            "internalChatMessageMetadataPassthrough",
            [
                "internalChatMessageMetadataPassthrough",
                "internal_chat_message_metadata_passthrough",
            ],
        ),
        ("metadata", ["metadata", "metadata"]),
        ("_meta", ["_meta", "_meta"]),
    ] {
        if let Some(value) = source_keys
            .iter()
            .find_map(|source_key| payload.get(*source_key))
            .filter(|value| !value.is_null())
        {
            if let (Some(existing), Some(incoming)) = (
                item.get_mut(target_key).and_then(Value::as_object_mut),
                value.as_object(),
            ) {
                for (key, value) in incoming {
                    existing.insert(key.clone(), value.clone());
                }
            } else {
                item.insert(target_key.to_string(), value.clone());
            }
        }
    }
}

fn command_item_from_rollout_function_call(payload: &Value) -> Value {
    let call_id = payload
        .get("call_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("tool");
    let arguments = parse_function_call_arguments(payload);
    let mut item = if matches!(name, "exec" | "exec_command" | "write_stdin") {
        json!({
            "id": call_id,
            "type": "commandExecution",
            "command": arguments
                .get("cmd")
                .or_else(|| arguments.get("chars"))
                .or_else(|| arguments.get("command"))
                .cloned()
                .unwrap_or_else(|| payload.get("input").cloned().unwrap_or_else(|| Value::String(name.to_string()))),
            "cwd": arguments.get("workdir").cloned().unwrap_or(Value::Null),
            "exitCode": Value::Null,
            "status": payload.get("status").cloned().unwrap_or_else(|| json!("running")),
            "arguments": arguments.clone(),
            "input": payload.get("input").cloned().unwrap_or(Value::Null),
            "invocation": {
                "tool": name,
                "arguments": arguments
            }
        })
    } else {
        json!({
            "id": call_id,
            "type": "dynamicToolCall",
            "tool": name,
            "status": payload.get("status").cloned().unwrap_or_else(|| json!("running")),
            "arguments": arguments.clone(),
            "input": payload.get("input").cloned().unwrap_or(Value::Null),
            "invocation": {
                "tool": name,
                "arguments": arguments
            }
        })
    };
    if let Some(item_object) = item.as_object_mut() {
        copy_rollout_item_metadata(payload, item_object);
    }
    item
}

fn mcp_tool_call_item_from_rollout_payload(payload: &Value, status: &str) -> Value {
    let invocation = payload
        .get("invocation")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let raw_result = payload.get("result").cloned().unwrap_or(Value::Null);
    let failed = raw_result.get("Err").is_some() || payload.get("error").is_some();
    let result = raw_result.get("Ok").cloned().unwrap_or_else(|| {
        (!failed)
            .then_some(raw_result.clone())
            .unwrap_or(Value::Null)
    });
    let error = raw_result
        .get("Err")
        .cloned()
        .or_else(|| payload.get("error").cloned())
        .unwrap_or(Value::Null);
    let mut item = json!({
        "id": payload
            .get("call_id")
            .or_else(|| payload.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("mcp-tool"),
        "type": "mcpToolCall",
        "server": invocation.get("server").cloned().unwrap_or(Value::Null),
        "tool": invocation.get("tool").cloned().unwrap_or(Value::Null),
        "arguments": invocation.get("arguments").cloned().unwrap_or_else(|| json!({})),
        "invocation": invocation,
        "status": if failed { "failed" } else { status },
        "result": result,
        "error": error,
        "duration": payload.get("duration").cloned().unwrap_or(Value::Null)
    });
    if let Some(item_object) = item.as_object_mut() {
        copy_rollout_item_metadata(payload, item_object);
    }
    item
}

fn context_compaction_item_from_rollout_payload(
    payload: &Value,
    fallback_id: String,
    status: &str,
) -> Value {
    json!({
        "id": payload
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or(fallback_id),
        "type": "contextCompaction",
        "status": status
    })
}

fn file_change_item_from_patch_apply_payload(payload: &Value) -> Value {
    let changes = payload
        .get("changes")
        .and_then(Value::as_object)
        .map(|entries| {
            entries
                .iter()
                .map(|(path, change)| {
                    json!({
                        "path": path,
                        "kind": change
                            .get("type")
                            .and_then(Value::as_str)
                            .unwrap_or("update"),
                        "diff": change.get("unified_diff").cloned().unwrap_or(Value::Null)
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    json!({
        "id": payload.get("call_id").and_then(Value::as_str).unwrap_or("patch"),
        "type": "fileChange",
        "status": if payload.get("success").and_then(Value::as_bool).unwrap_or(false) {
            "completed"
        } else {
            "failed"
        },
        "changes": changes
    })
}

fn web_search_item_from_rollout_payload(
    payload: &Value,
    fallback_id: String,
    status: &str,
) -> Value {
    let mut item = json!({
        "id": payload
            .get("call_id")
            .or_else(|| payload.get("id"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or(fallback_id),
        "type": "webSearch",
        "status": status,
        "query": payload.get("query").cloned().unwrap_or(Value::Null),
        "action": payload.get("action").cloned().unwrap_or(Value::Null)
    });
    if let Some(object) = item.as_object_mut() {
        for (target_key, source_keys) in [
            ("summary", ["summary", "result_summary", "resultSummary"]),
            ("results", ["results", "search_results", "searchResults"]),
            ("sources", ["sources", "source_results", "sourceResults"]),
            (
                "citations",
                ["citations", "citation_results", "citationResults"],
            ),
        ] {
            if let Some(value) = source_keys
                .iter()
                .filter_map(|source_key| payload.get(*source_key))
                .find(|value| !value.is_null())
            {
                object.insert(target_key.to_string(), value.clone());
            }
        }
    }
    item
}

fn image_generation_item_from_rollout_payload(
    payload: &Value,
    fallback_id: String,
    status: &str,
) -> Value {
    json!({
        "id": payload
            .get("call_id")
            .or_else(|| payload.get("id"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or(fallback_id),
        "type": "imageGeneration",
        "status": payload
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or(status),
        "revisedPrompt": payload
            .get("revised_prompt")
            .or_else(|| payload.get("revisedPrompt"))
            .cloned()
            .unwrap_or(Value::Null),
        "result": payload.get("result").cloned().unwrap_or(Value::Null),
        "savedPath": payload
            .get("saved_path")
            .or_else(|| payload.get("savedPath"))
            .cloned()
            .unwrap_or(Value::Null)
    })
}

fn review_mode_item_from_rollout_payload(
    payload: &Value,
    fallback_id: String,
    item_type: &str,
) -> Value {
    let review_output = payload
        .get("review_output")
        .or_else(|| payload.get("reviewOutput"))
        .cloned()
        .unwrap_or(Value::Null);
    let review = if item_type == "enteredReviewMode" {
        payload
            .get("user_facing_hint")
            .or_else(|| payload.get("userFacingHint"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("Review requested.")
    } else {
        review_output
            .get("overall_explanation")
            .or_else(|| review_output.get("overallExplanation"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("Review mode completed.")
    };
    json!({
        "id": fallback_id,
        "type": item_type,
        "review": review,
        "target": payload.get("target").cloned().unwrap_or(Value::Null),
        "reviewOutput": review_output
    })
}

#[derive(Clone, Copy, PartialEq)]
enum RolloutTailPurpose {
    Detail,
    Summary,
    Completion,
    ExpandedTurn,
}

fn visit_rollout_lines(
    reader: impl std::io::Read,
    range: std::ops::Range<u64>,
    skip_partial: bool,
    mut visit: impl FnMut(&[u8], u64),
) -> Result<u64, String> {
    let reader = std::io::BufReader::new(reader.take(range.end - range.start));
    visit_rollout_lines_while(reader, range, skip_partial, |line, offset| {
        visit(line, offset);
        true
    })
}

fn visit_rollout_lines_while(
    mut reader: impl std::io::BufRead,
    range: std::ops::Range<u64>,
    skip_partial: bool,
    mut visit: impl FnMut(&[u8], u64) -> bool,
) -> Result<u64, String> {
    let mut line = Vec::new();
    let first_line = if skip_partial {
        range.start
            + std::io::BufRead::skip_until(&mut reader, b'\n')
                .map_err(|error| format!("failed to read rollout boundary: {error}"))?
                as u64
    } else {
        range.start
    };
    let mut offset = first_line;
    while offset < range.end {
        line.clear();
        let size = std::io::BufRead::read_until(&mut reader, b'\n', &mut line)
            .map_err(|error| format!("failed to read rollout file: {error}"))?;
        if size == 0 || !visit(&line, offset) {
            break;
        }
        offset += size as u64;
    }
    Ok(first_line)
}

struct LocatedTurnRange {
    bytes: std::ops::Range<u64>,
    independent_and_complete: bool,
}

// Logical offsets are reusable only for the exact physical file revision. A
// fresh snapshot is cheap on Unix, including for atomically replaced rollouts.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct TurnRangeRevision {
    device: u64,
    inode: u64,
    length: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

pub(crate) fn turn_range_revision(metadata: &fs::Metadata) -> Option<TurnRangeRevision> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (metadata.is_file() && metadata.ino() != 0).then(|| TurnRangeRevision {
            device: metadata.dev(),
            inode: metadata.ino(),
            length: metadata.len(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        None
    }
}

struct CachedTurnRange {
    path: PathBuf,
    turn_id: String,
    revision: TurnRangeRevision,
    bytes: std::ops::Range<u64>,
}

static TURN_RANGES: std::sync::Mutex<VecDeque<CachedTurnRange>> =
    std::sync::Mutex::new(VecDeque::new());

fn cached_turn_range(
    path: &Path,
    turn_id: &str,
    revision: &TurnRangeRevision,
) -> Option<std::ops::Range<u64>> {
    TURN_RANGES
        .lock()
        .ok()?
        .iter()
        .find(|entry| entry.path == path && entry.turn_id == turn_id && &entry.revision == revision)
        .map(|entry| entry.bytes.clone())
}

// Most completed turns occupy one contiguous range. Keep the full suffix for
// rollbacks, late results or other references that can still modify this turn.
fn requested_turn_range(
    reader: impl std::io::Read,
    range: std::ops::Range<u64>,
    skip_partial: bool,
    turn_id: &str,
) -> Result<Option<LocatedTurnRange>, String> {
    let mut start = None;
    let mut end = None;
    let mut completed = false;
    let mut need_suffix = false;
    let mut call_ids = HashSet::new();
    let start_marker = memchr::memmem::Finder::new(b"task_started");
    let unicode_escape = memchr::memmem::Finder::new(br"\u");
    let bytes = range.end - range.start;
    let reader =
        std::io::BufReader::with_capacity(bytes.min(64 * 1024) as usize, reader.take(bytes));
    visit_rollout_lines_while(reader, range.clone(), skip_partial, |line, offset| {
        // Skip large output rows as bytes. JSON can spell the marker using
        // Unicode escapes, so let the header parser resolve those candidates.
        if start.is_none()
            && ((start_marker.find(line).is_none() && unicode_escape.find(line).is_none())
                || std::str::from_utf8(line).is_err())
        {
            return true;
        }
        let Ok(record) = serde_json::from_slice::<RolloutRecordHeader>(line) else {
            need_suffix = start.is_some();
            return !need_suffix;
        };
        let payload = record.payload;
        let started = record.kind == "event_msg" && payload.kind == "task_started";
        let selected = payload.turn_id.as_deref() == Some(turn_id);
        if start.is_none() {
            if started && selected {
                start = Some(offset);
            }
            return true;
        }
        if record.kind == "event_msg" && payload.kind == "thread_rolled_back" {
            need_suffix = true;
        } else if end.is_some() {
            need_suffix = selected
                || payload
                    .call_id
                    .as_ref()
                    .is_some_and(|id| call_ids.contains(id));
        } else if started && payload.turn_id.is_some() && !selected {
            end = Some(offset);
            need_suffix = !completed;
        } else {
            if selected && record.kind == "event_msg" {
                match payload.kind.as_str() {
                    "task_complete" | "turn_aborted" => completed = true,
                    "task_started" => completed = false,
                    _ => {}
                }
            }
            if let Some(id) = payload.call_id {
                call_ids.insert(id);
            }
        }
        // The caller replays start..EOF once a later record can modify this turn.
        !need_suffix
    })?;
    Ok(start.map(|start| LocatedTurnRange {
        bytes: start..if need_suffix {
            range.end
        } else {
            end.unwrap_or(range.end)
        },
        independent_and_complete: completed && !need_suffix,
    }))
}

fn rollout_tail_records(
    path: &Path,
    target_turns: usize,
    max_bytes: u64,
    mode: SessionTurnDetailMode,
) -> Result<RolloutRecordWindow, String> {
    rollout_tail_records_with_filter(
        path,
        target_turns,
        SESSION_DETAIL_ROLLOUT_TAIL_INITIAL_BYTES,
        max_bytes,
        None,
        match mode {
            SessionTurnDetailMode::Collapsed => parse_rollout_summary_record,
            SessionTurnDetailMode::Expanded => parse_rollout_detail_record,
        },
        if mode == SessionTurnDetailMode::Collapsed {
            RolloutTailPurpose::Summary
        } else {
            RolloutTailPurpose::Detail
        },
    )
}

fn rollout_completion_tail_records(
    path: &Path,
    expected_turn_id: Option<&str>,
    max_bytes: u64,
) -> Result<RolloutRecordWindow, String> {
    rollout_tail_records_with_filter(
        path,
        1,
        SESSION_COMPLETION_ROLLOUT_TAIL_INITIAL_BYTES,
        max_bytes,
        expected_turn_id,
        parse_rollout_summary_record,
        RolloutTailPurpose::Completion,
    )
}

#[derive(Default)]
struct ParsedRolloutLines {
    records: Vec<RolloutRecord>,
    corruption_detected: bool,
    trailing_incomplete: bool,
}

impl ParsedRolloutLines {
    fn push(
        &mut self,
        line: &[u8],
        offset: u64,
        parse_record: impl Fn(&str) -> serde_json::Result<Option<Value>>,
    ) {
        if line.iter().all(u8::is_ascii_whitespace) {
            return;
        }
        match std::str::from_utf8(line)
            .ok()
            .and_then(|line| parse_record(line.trim()).ok())
        {
            Some(Some(value)) => self.records.push(RolloutRecord {
                value,
                absolute_offset: offset,
            }),
            Some(None) => {}
            None if !line.ends_with(b"\n") => self.trailing_incomplete = true,
            None => self.corruption_detected = true,
        }
    }
}

#[test]
fn growing_rollout_window_decodes_each_complete_line_once() {
    let path = std::env::temp_dir().join(format!("growing-{}.jsonl", uuid::Uuid::new_v4()));
    let rows = [
        json!({"index": 0}).to_string(),
        json!({"index": 1, "text": "가".repeat(2000)}).to_string(),
        "invalid".to_string(),
        String::new(),
        json!({"index": 2}).to_string(),
        "{".to_string(),
    ];
    let contents = rows.join("\n");
    fs::write(&path, &contents).unwrap();
    for initial_bytes in [1, 16, 32, 128] {
        let calls = std::cell::Cell::new(0);
        let result = rollout_tail_records_with_filter(
            &path,
            1,
            initial_bytes,
            256,
            None,
            |line| {
                calls.set(calls.get() + 1);
                serde_json::from_str(line).map(Some)
            },
            RolloutTailPurpose::Summary,
        )
        .unwrap();
        assert_eq!(calls.get(), 5);
        assert!(!result.truncated);
        assert!(result.corruption_detected && result.trailing_incomplete);
        assert_eq!(result.records.len(), 3);
        for (index, record) in result.records.iter().enumerate() {
            let offset = record.absolute_offset as usize;
            assert_eq!(record.value["index"], index);
            assert!(contents[offset..].starts_with(&record.value.to_string()));
        }
    }
    fs::remove_file(path).unwrap();
}

fn rollout_tail_records_with_filter(
    path: &Path,
    target_turns: usize,
    initial_bytes: u64,
    max_bytes: u64,
    expected_turn_id: Option<&str>,
    parse_record: impl Fn(&str) -> serde_json::Result<Option<Value>>,
    purpose: RolloutTailPurpose,
) -> Result<RolloutRecordWindow, String> {
    let mut file =
        fs::File::open(path).map_err(|error| format!("failed to open rollout file: {error}"))?;
    let metadata = file
        .metadata()
        .map_err(|error| format!("failed to stat rollout file: {error}"))?;
    let file_len = metadata.len();
    let modified_at_ms = metadata
        .modified()
        .ok()
        .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|duration| u64::try_from(duration.as_millis()).ok());
    let mut window = initial_bytes.min(max_bytes).min(file_len.max(1));
    let target_turns = target_turns.max(1);
    let mut stream_full_summary =
        purpose == RolloutTailPurpose::Summary && target_turns == usize::MAX;
    let mut suffix = ParsedRolloutLines::default();
    let mut prefix_end = file_len;

    loop {
        let start = if stream_full_summary {
            0
        } else {
            file_len.saturating_sub(window)
        };
        let starts_at_line_boundary = if start == 0 {
            true
        } else {
            std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(start.saturating_sub(1)))
                .map_err(|error| format!("failed to seek rollout file: {error}"))?;
            let mut previous = [0_u8; 1];
            std::io::Read::read_exact(&mut file, &mut previous)
                .map_err(|error| format!("failed to inspect rollout boundary: {error}"))?;
            previous[0] == b'\n'
        };
        std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(start))
            .map_err(|error| format!("failed to seek rollout file: {error}"))?;
        let mut parsed = ParsedRolloutLines::default();
        let mut new_range = None;
        if purpose == RolloutTailPurpose::ExpandedTurn
            && let Some(turn_id) = expected_turn_id
        {
            let revision = turn_range_revision(&metadata);
            let cached = revision
                .as_ref()
                .and_then(|revision| cached_turn_range(path, turn_id, revision));
            let range = if cached.is_some() {
                cached
            } else {
                // Preserve the recent-tail lookup's precedence for reused turn ids.
                // Only the fallback scan can skip the prefix indexed by a full read.
                let indexed_start = revision
                    .as_ref()
                    .filter(|_| start == 0)
                    .and_then(|revision| {
                        cached_older_turns(path, revision)?
                            .starts
                            .get(turn_id)
                            .copied()
                    });
                let search_start = indexed_start.unwrap_or(start);
                if search_start != start {
                    std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(search_start))
                        .map_err(|error| format!("failed to seek rollout file: {error}"))?;
                }
                requested_turn_range(
                    &mut file,
                    search_start..file_len,
                    !starts_at_line_boundary,
                    turn_id,
                )?
                .map(|located| {
                    if located.independent_and_complete
                        && let Some(revision) = revision
                    {
                        new_range = Some(CachedTurnRange {
                            path: path.to_owned(),
                            turn_id: turn_id.to_owned(),
                            revision,
                            bytes: located.bytes.clone(),
                        });
                    }
                    located.bytes
                })
            };
            if range.is_none() && start > 0 {
                // Older turns need a marker search from the beginning. Stream the
                // bytes once instead of repeatedly growing a session-sized buffer.
                window = file_len;
                continue;
            }
            // Older files without explicit turn starts retain their replay-based ids.
            let range = range.unwrap_or(0..file_len);
            std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(range.start))
                .map_err(|error| format!("failed to seek rollout file: {error}"))?;
            visit_rollout_lines(&mut file, range, false, |line, offset| {
                parsed.push(line, offset, &parse_record)
            })?;
        } else {
            // A wider read ends at the first full line of the previous window.
            // The row that crossed its boundary is now parsed in full.
            prefix_end = visit_rollout_lines(
                &mut file,
                start..prefix_end,
                !starts_at_line_boundary,
                |line, offset| parsed.push(line, offset, &parse_record),
            )?;
            parsed.records.append(&mut suffix.records);
            parsed.corruption_detected |= suffix.corruption_detected;
            parsed.trailing_incomplete |= suffix.trailing_incomplete;
        }
        let started_turn_count = parsed
            .records
            .iter()
            .filter(|record| {
                record.value.get("type").and_then(Value::as_str) == Some("event_msg")
                    && record
                        .value
                        .get("payload")
                        .and_then(|payload| payload.get("type"))
                        .and_then(Value::as_str)
                        == Some("task_started")
            })
            .count();
        let expected_turn_seen = expected_turn_id.is_some_and(|expected_turn_id| {
            parsed.records.iter().any(|record| {
                record.value["type"] == "event_msg"
                    && record.value["payload"]["type"] == "task_started"
                    && record
                        .value
                        .get("payload")
                        .and_then(|payload| payload.get("turn_id"))
                        .and_then(Value::as_str)
                        == Some(expected_turn_id)
            })
        });
        let enough_turn_boundaries = if purpose == RolloutTailPurpose::Completion {
            started_turn_count >= target_turns
        } else {
            started_turn_count > target_turns
        };
        if start > 0
            && window >= max_bytes
            && purpose == RolloutTailPurpose::Summary
            && started_turn_count <= target_turns
        {
            // Keep only complete recent turns when the byte budget fills first.
            // The client can request earlier history using the first real turn id.
            let first_start = parsed.records.iter().position(|record| {
                record.value["type"] == "event_msg"
                    && record.value["payload"]["type"] == "task_started"
            });
            if let Some(first_start) = first_start
                && !parsed.records[first_start..].iter().any(|record| {
                    record.value["type"] == "event_msg"
                        && record.value["payload"]["type"] == "thread_rolled_back"
                })
            {
                parsed.records.drain(..first_start);
            } else {
                suffix = parsed;
                stream_full_summary = true;
                continue;
            }
        }
        if start == 0
            || expected_turn_seen
            || (expected_turn_id.is_none() && enough_turn_boundaries)
            || window >= max_bytes.min(file_len)
        {
            let ParsedRolloutLines {
                records,
                corruption_detected,
                trailing_incomplete,
            } = parsed;
            let metadata_after = fs::metadata(path)
                .map_err(|error| format!("failed to restat rollout file: {error}"))?;
            if !corruption_detected
                && !trailing_incomplete
                && let Some(entry) = new_range
                && turn_range_revision(&metadata_after).as_ref() == Some(&entry.revision)
                && let Ok(mut entries) = TURN_RANGES.lock()
            {
                entries.retain(|old| old.path != entry.path || old.turn_id != entry.turn_id);
                entries.push_front(entry);
                entries.truncate(128);
            }
            let modified_at_ms_after = metadata_after
                .modified()
                .ok()
                .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
                .and_then(|duration| u64::try_from(duration.as_millis()).ok());
            return Ok(RolloutRecordWindow {
                records,
                truncated: start > 0,
                corruption_detected,
                trailing_incomplete,
                changed_during_read: metadata_after.len() != file_len
                    || modified_at_ms_after != modified_at_ms,
                file_size: file_len,
                modified_at_ms,
            });
        }
        suffix = parsed;
        window = window.saturating_mul(2).min(max_bytes).min(file_len);
    }
}

// Borrow raw JSON fields so unrelated command outputs can be skipped without
// allocating their decoded strings, arrays, or nested tool-result objects.
fn parse_requested_rollout_record(
    line: &str,
    item_id: Option<&str>,
) -> serde_json::Result<Option<Value>> {
    use serde_json::value::RawValue;
    #[derive(serde::Deserialize)]
    struct Record<'a> {
        #[serde(rename = "type")]
        kind: String,
        timestamp: Option<Value>,
        #[serde(borrow)]
        payload: HashMap<String, &'a RawValue>,
    }

    let Ok(record) = serde_json::from_str::<Record>(line) else {
        return parse_rollout_detail_record(line);
    };
    if !matches!(record.kind.as_str(), "event_msg" | "response_item") {
        return Ok(None);
    }
    let string_field = |key| {
        record
            .payload
            .get(key)
            .and_then(|raw| serde_json::from_str::<String>(raw.get()).ok())
    };
    let kind = string_field("type").unwrap_or_default();
    let final_message = record.kind == "response_item"
        && kind == "message"
        && is_final_assistant_response(
            string_field("role").as_deref(),
            string_field("phase").as_deref(),
        );
    if !final_message && !is_rollout_detail_record(&record.kind, Some(&kind)) {
        return Ok(None);
    }
    let requested = item_id.is_some_and(|wanted| {
        string_field("call_id")
            .or_else(|| string_field("id"))
            .filter(|id| !id.trim().is_empty())
            .is_none_or(|id| id == wanted)
    });
    let record_type = (record.kind.as_str(), kind.as_str());
    let deferred_fields: &[&str] = match record_type {
        ("event_msg", "exec_command_end") => {
            &["aggregated_output", "formatted_output", "stdout", "stderr"]
        }
        ("response_item", "function_call_output" | "custom_tool_call_output") => {
            &["output", "result"]
        }
        ("response_item", "function_call")
            if is_async_message_tool(string_field("name").as_deref()) =>
        {
            &[]
        }
        ("response_item", "function_call" | "custom_tool_call")
            if !matches!(
                string_field("name").as_deref(),
                Some("exec" | "exec_command" | "write_stdin")
            ) =>
        {
            &["arguments", "input"]
        }
        ("event_msg", "web_search_end") => &[
            "results",
            "search_results",
            "searchResults",
            "sources",
            "source_results",
            "sourceResults",
            "citations",
            "citation_results",
            "citationResults",
        ],
        _ => &[],
    };

    let mut payload = serde_json::Map::new();
    for (key, raw) in record.payload {
        if !requested && deferred_fields.contains(&key.as_str()) {
            continue;
        }
        let value = match (record_type, key.as_str()) {
            (("response_item", "reasoning"), "encrypted_content") => continue,
            (
                ("response_item", "context_compaction" | "contextCompaction"),
                "encrypted_content",
            ) => {
                // Replay uses field presence to mark the compaction complete.
                Value::Null
            }
            (
                ("event_msg", "mcp_tool_call_begin" | "mcp_tool_call_end"),
                "result" | "invocation",
            ) if !requested => {
                if !raw.get().starts_with('{') {
                    continue;
                }
                // Deferred MCP calls retain the error and tool name for their row.
                // Success output and invocation arguments belong to the item detail.
                let fields: HashMap<String, &RawValue> = serde_json::from_str(raw.get())?;
                let mut summary = serde_json::Map::new();
                for (name, field) in fields {
                    if (key == "result" && name == "Err")
                        || (key == "invocation" && name != "arguments")
                    {
                        summary.insert(name, serde_json::from_str(field.get())?);
                    }
                }
                if key == "result" && summary.is_empty() {
                    continue;
                }
                Value::Object(summary)
            }
            _ => serde_json::from_str(raw.get())?,
        };
        payload.insert(key, value);
    }
    let mut value = json!({"type": record.kind, "timestamp": record.timestamp});
    value["payload"] = Value::Object(payload);
    Ok(Some(value))
}

fn is_final_assistant_response(role: Option<&str>, phase: Option<&str>) -> bool {
    role == Some("assistant") && matches!(phase, Some("final_answer" | "finalAnswer"))
}

fn is_rollout_detail_record(record_type: &str, payload_type: Option<&str>) -> bool {
    record_type == "event_msg"
        || (record_type == "response_item"
            && matches!(
                payload_type,
                Some(
                    "function_call"
                        | "custom_tool_call"
                        | "function_call_output"
                        | "custom_tool_call_output"
                        | "reasoning"
                        | "context_compaction"
                        | "contextCompaction"
                )
            ))
}

fn parse_rollout_detail_record(line: &str) -> serde_json::Result<Option<Value>> {
    let record: Value = serde_json::from_str(line)?;
    let relevant = is_rollout_detail_record(
        record["type"].as_str().unwrap_or_default(),
        record["payload"]["type"].as_str(),
    ) || (record["type"] == "response_item"
        && record["payload"]["type"] == "message"
        && is_final_assistant_response(
            record["payload"]["role"].as_str(),
            record["payload"]["phase"].as_str(),
        ));
    Ok(relevant.then_some(record))
}

#[derive(serde::Deserialize)]
struct RolloutRecordHeader {
    #[serde(rename = "type")]
    kind: String,
    timestamp: Option<Value>,
    payload: RolloutPayloadHeader,
}

#[derive(serde::Deserialize)]
struct RolloutPayloadHeader {
    #[serde(rename = "type", default)]
    kind: String,
    role: Option<String>,
    phase: Option<String>,
    name: Option<String>,
    call_id: Option<String>,
    turn_id: Option<String>,
    id: Option<String>,
    item: Option<RolloutItemHeader>,
}

#[derive(serde::Deserialize)]
struct RolloutItemHeader {
    #[serde(rename = "type", default)]
    kind: String,
    id: Option<String>,
    delivery: Option<String>,
    questions: Option<serde::de::IgnoredAny>,
}

#[derive(serde::Deserialize)]
struct RolloutReasoningRecord {
    payload: RolloutReasoningText,
}

#[derive(serde::Deserialize)]
struct RolloutReasoningText {
    summary: Option<Value>,
    content: Option<Value>,
}

fn parse_rollout_summary_record(line: &str) -> serde_json::Result<Option<Value>> {
    // Serde skips unknown fields without allocating their contents. Tool output,
    // image data and ordinary tool arguments stay out of the compact window.
    let Ok(record) = serde_json::from_str::<RolloutRecordHeader>(line) else {
        // Older and unrelated records can use other envelope shapes. Validate
        // their JSON with the regular reader before classifying them as corrupt.
        return parse_rollout_detail_record(line);
    };
    let payload = record.payload;
    let (id, turn_id) = match (record.kind.as_str(), payload.kind.as_str()) {
        ("response_item", "message")
            if is_final_assistant_response(payload.role.as_deref(), payload.phase.as_deref()) =>
        {
            return serde_json::from_str(line).map(Some);
        }
        ("response_item", "function_call") if is_async_message_tool(payload.name.as_deref()) => {
            return serde_json::from_str(line).map(Some);
        }
        ("response_item", "function_call" | "custom_tool_call") => (payload.call_id, None),
        ("event_msg", "exec_command_begin" | "exec_command_end") => {
            if payload.call_id.as_deref().unwrap_or_default().is_empty() {
                return Ok(None);
            }
            (payload.call_id, payload.turn_id)
        }
        ("event_msg", "mcp_tool_call_begin" | "mcp_tool_call_end") => (
            payload
                .call_id
                .or(payload.id)
                .or_else(|| Some("mcp-tool".into())),
            payload.turn_id,
        ),
        ("event_msg", "patch_apply_end") => (
            payload.call_id.or_else(|| Some("patch".into())),
            payload.turn_id,
        ),
        (
            "event_msg",
            "web_search_begin"
            | "web_search_end"
            | "image_generation_begin"
            | "image_generation_end"
            | "view_image_tool_call",
        ) => (payload.call_id.or(payload.id), None),
        ("event_msg", "entered_review_mode" | "exited_review_mode") => (None, None),
        ("event_msg", "item_started" | "item_completed") => {
            if payload.kind == "item_completed"
                && payload.item.as_ref().is_some_and(|item| {
                    normalize_session_item_type_name(&item.kind) == "agentMessage"
                        && (item.delivery.as_deref() == Some("async") || item.questions.is_some())
                })
            {
                return serde_json::from_str(line).map(Some);
            }
            let Some(item) = payload.item.filter(|item| {
                matches!(
                    item.kind.as_str(),
                    "context_compaction" | "contextCompaction"
                )
            }) else {
                return Ok(None);
            };
            (item.id, payload.turn_id)
        }
        ("response_item", "context_compaction" | "contextCompaction") => (payload.id, None),
        ("response_item", "reasoning") => {
            // Historical reasoning may consist entirely of encrypted_content.
            // Only visible text produces an item in the expanded transcript.
            let reasoning = serde_json::from_str::<RolloutReasoningRecord>(line)?.payload;
            let has_summary = reasoning
                .summary
                .as_ref()
                .and_then(Value::as_array)
                .is_some_and(|entries| entries.iter().any(|entry| value_text(entry).is_some()));
            let has_content = reasoning
                .content
                .as_ref()
                .and_then(value_text)
                .is_some_and(|text| !text.trim().is_empty());
            if !has_summary && !has_content {
                return Ok(None);
            }
            (None, None)
        }
        (
            "event_msg",
            "task_started" | "task_complete" | "turn_aborted" | "error" | "user_message"
            | "agent_message" | "token_count" | "thread_rolled_back",
        ) => {
            return serde_json::from_str(line).map(Some);
        }
        _ => return Ok(None),
    };
    Ok(Some(json!({
        "type": "summary_work",
        "timestamp": record.timestamp,
        "payload": { "id": id, "turn_id": turn_id },
    })))
}

pub(crate) fn build_turn_window_from_rollout_records(
    record_window: RolloutRecordWindow,
    limit: usize,
) -> LocalRolloutTurnWindow {
    let RolloutRecordWindow {
        records,
        truncated,
        corruption_detected: _,
        trailing_incomplete,
        changed_during_read,
        file_size,
        modified_at_ms,
    } = record_window;
    let mut turns = Vec::new();
    let mut turn_index = RolloutTurnIndex::default();
    let mut call_turn_indices: HashMap<String, usize> = HashMap::new();
    let mut hidden_call_ids: HashMap<usize, HashSet<String>> = HashMap::new();
    let mut pending_final_events: HashMap<usize, RolloutFinals> = HashMap::new();
    let mut token_usage = Value::Null;

    for record in records {
        let record_identity = record.absolute_offset;
        let record = &record.value;
        let timestamp_ms = parse_rollout_timestamp_ms(record);
        let record_type = record
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let payload = record.get("payload").unwrap_or(&Value::Null);
        let payload_type = payload
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();

        if record_type == "event_msg" && matches!(payload_type, "agent_message" | "item_completed")
        {
            let message = if payload_type == "item_completed" {
                &payload["item"]
            } else {
                payload
            };
            if is_async_agent_message(message) {
                let text = agent_message_text(message).unwrap_or_default();
                if text.is_empty() && !has_async_questions(message) {
                    continue;
                }
                let index =
                    turn_index.item_target(&mut turns, payload["turn_id"].as_str(), timestamp_ms);
                let item = json!({
                    "id": message["id"], "type": "agentMessage", "text": text,
                    "phase": message["phase"], "delivery": "async", "questions": message["questions"],
                    "memoryCitation": message.get("memory_citation").or_else(|| message.get("memoryCitation"))
                });
                turn_index.push_async_message(&mut turns, index, item, record_identity);
                continue;
            }
        }

        match (record_type, payload_type) {
            ("summary_work", _) => {
                let id = payload["id"].as_str().filter(|id| !id.is_empty());
                let turn_id = payload["turn_id"].as_str();
                let index = if turn_id.is_none()
                    && let Some(index) = id.and_then(|id| call_turn_indices.get(id)).copied()
                {
                    index
                } else {
                    turn_index.item_target(&mut turns, turn_id, timestamp_ms)
                };
                if let Some(id) = id {
                    call_turn_indices.insert(id.to_owned(), index);
                }
                if id.is_none_or(|id| {
                    hidden_call_ids
                        .entry(index)
                        .or_default()
                        .insert(id.to_owned())
                }) {
                    let count = turns[index]["hiddenItemCount"].as_u64().unwrap_or_default();
                    turns[index]["hiddenItemCount"] = Value::from(count + 1);
                }
            }
            ("event_msg", "task_started") => {
                let turn_id = payload.get("turn_id").and_then(Value::as_str);
                let index = turn_index.ensure(&mut turns, turn_id, timestamp_ms);
                if let Some(turn) = turns.get_mut(index).and_then(Value::as_object_mut) {
                    turn.insert("status".to_string(), json!("inProgress"));
                    turn.insert(
                        "startedAt".to_string(),
                        timestamp_ms.map(Value::from).unwrap_or(Value::Null),
                    );
                }
            }
            ("event_msg", "turn_aborted") => {
                let index = match payload["turn_id"].as_str().filter(|id| !id.is_empty()) {
                    Some(id) => turn_index.by_id.get(id).copied(),
                    None => turn_index.current,
                };
                if let Some(index) = index {
                    let turn = &mut turns[index];
                    if turn["status"] == "inProgress" {
                        turn["status"] = json!("interrupted");
                        turn["completedAt"] = json!(timestamp_ms);
                        turn["completionRecordOffset"] = json!(record_identity);
                    }
                }
            }
            ("event_msg", "task_complete") => {
                let turn_id = payload.get("turn_id").and_then(Value::as_str);
                let previous_current_index = turn_index.current;
                let index = turn_index.ensure(&mut turns, turn_id, timestamp_ms);
                // Completion for an older turn may arrive after a newer turn has
                // started. Updating that turn must not redirect following unscoped
                // records back to the completed turn.
                turn_index.current = previous_current_index;
                if let Some(turn) = turns.get_mut(index).and_then(Value::as_object_mut) {
                    turn.remove("completionInferred");
                    turn.insert(
                        "completionRecordOffset".to_string(),
                        Value::from(record_identity),
                    );
                    if !matches!(turn["status"].as_str(), Some("failed" | "interrupted")) {
                        turn.insert("status".to_string(), json!("completed"));
                    }
                    turn.insert(
                        "completedAt".to_string(),
                        payload
                            .get("completed_at")
                            .and_then(Value::as_i64)
                            .or(timestamp_ms)
                            .map(Value::from)
                            .unwrap_or(Value::Null),
                    );
                    turn.insert(
                        "durationMs".to_string(),
                        payload
                            .get("duration_ms")
                            .cloned()
                            .unwrap_or_else(|| Value::Null),
                    );
                    if let Some(last_agent_message) = payload
                        .get("last_agent_message")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                    {
                        let turn_item_prefix = turn
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or("turn")
                            .to_owned();
                        let id = format!("{turn_item_prefix}:agent-complete:{record_identity}");
                        confirm_rollout_final(
                            turn,
                            last_agent_message,
                            id,
                            RolloutFinalSource::TaskComplete,
                            pending_final_events.entry(index).or_default(),
                        );
                    }
                    if turns[index]["status"] != "interrupted"
                        && turns[index]["hiddenItemCount"].as_u64().unwrap_or_default() == 0
                    {
                        mark_turn_without_agent_output_failed(
                            &mut turns[index],
                            record_identity.to_string(),
                        );
                    }
                }
            }
            ("event_msg", "error") => {
                let error_info = payload
                    .get("codex_error_info")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let affects_turn_status = !matches!(
                    error_info,
                    "thread_rollback_failed" | "active_turn_not_steerable"
                );
                if !affects_turn_status {
                    continue;
                }
                let Some(index) = turn_index.current else {
                    continue;
                };
                if let Some(turn_object) = turns.get_mut(index).and_then(Value::as_object_mut) {
                    turn_object.insert("status".to_string(), json!("failed"));
                    turn_object.insert(
                        "completedAt".to_string(),
                        timestamp_ms.map(Value::from).unwrap_or(Value::Null),
                    );
                    turn_object.insert(
                        "error".to_string(),
                        json!({
                            "message": payload
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("Session failed"),
                            "codexErrorInfo": payload
                                .get("codex_error_info")
                                .cloned()
                                .unwrap_or(Value::Null)
                        }),
                    );
                    if let Some(items) = turn_object.get_mut("items").and_then(Value::as_array_mut)
                    {
                        for item in items {
                            let item_status = item.get("status").and_then(Value::as_str);
                            if matches!(item_status, Some("running" | "inProgress") | None) {
                                if let Some(item_object) = item.as_object_mut() {
                                    item_object.insert("status".to_string(), json!("failed"));
                                }
                            }
                        }
                    }
                }
            }
            ("event_msg", "user_message") => {
                let index = turn_index.ensure(&mut turns, None, timestamp_ms);
                if let Some(message) = payload
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                {
                    let turn_item_prefix = turns[index]
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("turn")
                        .to_string();
                    turn_index.push_item(
                        &mut turns,
                        index,
                        json!({
                            "id": format!("{turn_item_prefix}:user:{record_identity}"),
                            "type": "userMessage",
                            "text": message
                        }),
                    );
                }
            }
            ("event_msg", "item_started") => {
                let item = payload.get("item").unwrap_or(&Value::Null);
                let item_type = item.get("type").and_then(Value::as_str);
                if !matches!(item_type, Some("context_compaction" | "contextCompaction")) {
                    continue;
                }
                let turn_id = payload.get("turn_id").and_then(Value::as_str);
                let index = turn_index.item_target(&mut turns, turn_id, timestamp_ms);
                let turn_item_prefix = turns[index]
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("turn")
                    .to_string();
                turn_index.push_item(
                    &mut turns,
                    index,
                    context_compaction_item_from_rollout_payload(
                        item,
                        format!("{turn_item_prefix}:context-compaction:{record_identity}"),
                        "running",
                    ),
                );
            }
            ("event_msg", "item_completed") => {
                let item = payload.get("item").unwrap_or(&Value::Null);
                let item_type = item.get("type").and_then(Value::as_str);
                if !matches!(item_type, Some("context_compaction" | "contextCompaction")) {
                    continue;
                }
                let turn_id = payload.get("turn_id").and_then(Value::as_str);
                let index = turn_index.item_target(&mut turns, turn_id, timestamp_ms);
                let turn_item_prefix = turns[index]
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("turn")
                    .to_string();
                let compaction_id = item
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        format!("{turn_item_prefix}:context-compaction:{record_identity}")
                    });
                let updated =
                    turn_index.update_item(&mut turns, index, &compaction_id, |existing| {
                        if let Some(object) = existing.as_object_mut() {
                            object.insert("status".to_string(), json!("completed"));
                        }
                    });
                if !updated {
                    turn_index.push_item(
                        &mut turns,
                        index,
                        context_compaction_item_from_rollout_payload(
                            item,
                            compaction_id,
                            "completed",
                        ),
                    );
                }
            }
            ("event_msg", "agent_message") => {
                let index =
                    turn_index.item_target(&mut turns, payload["turn_id"].as_str(), timestamp_ms);
                if let Some(message) = payload
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                {
                    let citation = payload
                        .get("memory_citation")
                        .or_else(|| payload.get("memoryCitation"));
                    if rollout_phase_can_confirm_final(payload["phase"].as_str())
                        && let Some(finals) = pending_final_events.get_mut(&index)
                        && let Some(slot) = finals.pending.iter().rposition(|entry| {
                            turns[index]["items"][entry.index]["text"].as_str() == Some(message)
                        })
                    {
                        let item_index = finals.pending.remove(slot).index;
                        if let Some(citation) = citation {
                            turns[index]["items"][item_index]["memoryCitation"] = citation.clone();
                        }
                        continue;
                    }
                    let turn_item_prefix = turns[index]
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("turn")
                        .to_string();
                    turn_index.push_item(
                        &mut turns,
                        index,
                        json!({
                            "id": format!("{turn_item_prefix}:agent:{record_identity}"),
                            "type": "agentMessage",
                            "text": message,
                            "phase": payload.get("phase").cloned().unwrap_or(Value::Null),
                            "memoryCitation": citation
                        }),
                    );
                }
            }
            ("event_msg", "token_count") => {
                token_usage = normalize_token_usage_payload(payload.get("info"));
            }
            ("event_msg", "thread_rolled_back") => {
                let rollback_turns = payload
                    .get("num_turns")
                    .and_then(Value::as_u64)
                    .and_then(|value| usize::try_from(value).ok())
                    .unwrap_or(0);
                turn_index.rollback(&mut turns, rollback_turns);
                call_turn_indices.retain(|_, index| *index < turns.len());
                hidden_call_ids.retain(|index, _| *index < turns.len());
                pending_final_events.retain(|index, _| *index < turns.len());
            }
            ("event_msg", "web_search_begin") => {
                let index = turn_index.ensure(&mut turns, None, timestamp_ms);
                let turn_item_prefix = turns[index]
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("turn")
                    .to_string();
                turn_index.push_item(
                    &mut turns,
                    index,
                    web_search_item_from_rollout_payload(
                        payload,
                        format!("{turn_item_prefix}:web-search:{record_identity}"),
                        "running",
                    ),
                );
            }
            ("event_msg", "web_search_end") => {
                let index = turn_index.ensure(&mut turns, None, timestamp_ms);
                let turn_item_prefix = turns[index]
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("turn")
                    .to_string();
                let item = web_search_item_from_rollout_payload(
                    payload,
                    format!("{turn_item_prefix}:web-search:{record_identity}"),
                    "completed",
                );
                let item_id = item
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if !item_id.is_empty() {
                    let updated = turn_index.update_item(&mut turns, index, &item_id, |existing| {
                        *existing = item.clone();
                    });
                    if !updated {
                        turn_index.push_item(&mut turns, index, item);
                    }
                }
            }
            ("event_msg", "image_generation_begin") => {
                let index = turn_index.ensure(&mut turns, None, timestamp_ms);
                let turn_item_prefix = turns[index]
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("turn")
                    .to_string();
                turn_index.push_item(
                    &mut turns,
                    index,
                    image_generation_item_from_rollout_payload(
                        payload,
                        format!("{turn_item_prefix}:image-generation:{record_identity}"),
                        "running",
                    ),
                );
            }
            ("event_msg", "image_generation_end") => {
                let index = turn_index.ensure(&mut turns, None, timestamp_ms);
                let turn_item_prefix = turns[index]
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("turn")
                    .to_string();
                let item = image_generation_item_from_rollout_payload(
                    payload,
                    format!("{turn_item_prefix}:image-generation:{record_identity}"),
                    "completed",
                );
                let item_id = item
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if !item_id.is_empty() {
                    let updated = turn_index.update_item(&mut turns, index, &item_id, |existing| {
                        *existing = item.clone();
                    });
                    if !updated {
                        turn_index.push_item(&mut turns, index, item);
                    }
                }
            }
            ("event_msg", "view_image_tool_call") => {
                let index = turn_index.ensure(&mut turns, None, timestamp_ms);
                let turn_item_prefix = turns[index]
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("turn")
                    .to_string();
                turn_index.push_item(&mut turns, index, json!({
                        "id": payload
                            .get("call_id")
                            .or_else(|| payload.get("id"))
                            .and_then(Value::as_str)
                            .map(str::to_string)
                            .unwrap_or_else(|| format!("{turn_item_prefix}:image-view:{record_identity}")),
                        "type": "imageView",
                        "path": payload.get("path").cloned().unwrap_or(Value::Null),
                        "status": "completed"
                    }),
                );
            }
            ("event_msg", "entered_review_mode") | ("event_msg", "exited_review_mode") => {
                let index = turn_index.ensure(&mut turns, None, timestamp_ms);
                let turn_item_prefix = turns[index]
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("turn")
                    .to_string();
                let item_type = if payload_type == "entered_review_mode" {
                    "enteredReviewMode"
                } else {
                    "exitedReviewMode"
                };
                turn_index.push_item(
                    &mut turns,
                    index,
                    review_mode_item_from_rollout_payload(
                        payload,
                        format!("{turn_item_prefix}:{payload_type}:{record_identity}"),
                        item_type,
                    ),
                );
            }
            ("event_msg", "exec_command_begin" | "exec_command_end") => {
                let Some(call_id) = payload
                    .get("call_id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                else {
                    continue;
                };
                let turn_id = payload.get("turn_id").and_then(Value::as_str);
                let index = match (turn_id, call_turn_indices.get(call_id)) {
                    (None, Some(&index)) => index,
                    _ => turn_index.item_target(&mut turns, turn_id, timestamp_ms),
                };
                call_turn_indices.insert(call_id.to_owned(), index);
                let status = if payload_type == "exec_command_begin" {
                    "running"
                } else {
                    "completed"
                };
                let mut command = json!({
                    "id": call_id, "type": "commandExecution",
                    "status": payload.get("status").and_then(Value::as_str).unwrap_or(status),
                });
                for (source, target) in [
                    ("command", "command"),
                    ("cwd", "cwd"),
                    ("parsed_cmd", "parsed_cmd"),
                    ("exit_code", "exitCode"),
                    ("aggregated_output", "aggregatedOutput"),
                ] {
                    if let Some(value) = payload.get(source).filter(|value| !value.is_null()) {
                        command[target] = value.clone();
                    }
                }
                // End records sometimes carry just an exit status and output.
                // Preserve the command and working directory supplied at begin.
                if !turn_index.update_item(&mut turns, index, call_id, |item| {
                    if let Some(object) = item.as_object_mut() {
                        object.extend(
                            command
                                .as_object_mut()
                                .map(std::mem::take)
                                .unwrap_or_default(),
                        );
                    }
                }) {
                    turn_index.push_item(&mut turns, index, command);
                }
            }
            ("event_msg", "patch_apply_end") => {
                let turn_id = payload.get("turn_id").and_then(Value::as_str);
                let index = turn_index.item_target(&mut turns, turn_id, timestamp_ms);
                turn_index.push_item(
                    &mut turns,
                    index,
                    file_change_item_from_patch_apply_payload(payload),
                );
            }
            ("event_msg", "mcp_tool_call_begin") | ("event_msg", "mcp_tool_call_end") => {
                let turn_id = payload.get("turn_id").and_then(Value::as_str);
                let index = turn_index.item_target(&mut turns, turn_id, timestamp_ms);
                let status = if payload_type == "mcp_tool_call_begin" {
                    "inProgress"
                } else {
                    "completed"
                };
                let item = mcp_tool_call_item_from_rollout_payload(payload, status);
                let item_id = item
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if item_id.is_empty() {
                    continue;
                }
                let updated = turn_index.update_item(&mut turns, index, &item_id, |existing| {
                    if let (Some(existing), Some(incoming)) =
                        (existing.as_object_mut(), item.as_object())
                    {
                        for (key, value) in incoming {
                            if !value.is_null() {
                                existing.insert(key.clone(), value.clone());
                            }
                        }
                    }
                });
                if !updated {
                    turn_index.push_item(&mut turns, index, item);
                }
            }
            ("response_item", "function_call") | ("response_item", "custom_tool_call") => {
                if payload_type == "function_call"
                    && let Some(item) = async_message_from_rollout_call(payload)
                {
                    let index = turn_index.item_target(
                        &mut turns,
                        payload["turn_id"].as_str(),
                        timestamp_ms,
                    );
                    turn_index.push_async_message(&mut turns, index, item, record_identity);
                    continue;
                }
                let index = turn_index.ensure(&mut turns, None, timestamp_ms);
                let item = command_item_from_rollout_function_call(payload);
                if let Some(call_id) = item.get("id").and_then(Value::as_str) {
                    call_turn_indices.insert(call_id.to_string(), index);
                }
                turn_index.push_item(&mut turns, index, item);
            }
            ("response_item", "function_call_output")
            | ("response_item", "custom_tool_call_output") => {
                let Some(call_id) = payload.get("call_id").and_then(Value::as_str) else {
                    continue;
                };
                if let Some(index) = call_turn_indices.get(call_id).copied() {
                    turn_index.update_item(&mut turns, index, call_id, |item| {
                        if let Some(object) = item.as_object_mut() {
                            object.insert("status".to_string(), json!("completed"));
                            if let Some(result) = payload
                                .get("output")
                                .or_else(|| payload.get("result"))
                                .filter(|value| !value.is_null())
                            {
                                object.insert("result".to_string(), result.clone());
                            }
                            copy_rollout_item_metadata(payload, object);
                        }
                    });
                }
            }
            ("response_item", "reasoning") => {
                let summary = payload
                    .get("summary")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|entry| value_text(&entry))
                    .collect::<Vec<_>>();
                let text = payload
                    .get("content")
                    .and_then(value_text)
                    .unwrap_or_default();
                if summary.is_empty() && text.trim().is_empty() {
                    continue;
                }
                let index = turn_index.ensure(&mut turns, None, timestamp_ms);
                let turn_item_prefix = turns[index]
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("turn")
                    .to_string();
                turn_index.push_item(
                    &mut turns,
                    index,
                    json!({
                        "id": format!("{turn_item_prefix}:reasoning:{record_identity}"),
                        "type": "reasoning",
                        "text": text,
                        "summary": summary
                    }),
                );
            }
            ("response_item", "context_compaction") | ("response_item", "contextCompaction") => {
                let index = turn_index.ensure(&mut turns, None, timestamp_ms);
                let turn_item_prefix = turns[index]
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("turn")
                    .to_string();
                turn_index.push_item(
                    &mut turns,
                    index,
                    context_compaction_item_from_rollout_payload(
                        payload,
                        format!("{turn_item_prefix}:context-compaction:{record_identity}"),
                        if payload.get("encrypted_content").is_some() {
                            "completed"
                        } else {
                            "running"
                        },
                    ),
                );
            }
            ("response_item", "message")
                if is_final_assistant_response(
                    payload["role"].as_str(),
                    payload["phase"].as_str(),
                ) =>
            {
                let text: String = payload["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|part| part["type"] == "output_text")
                    .filter_map(|part| part["text"].as_str())
                    .collect();
                let text = text.trim();
                if text.is_empty() {
                    continue;
                }
                let index =
                    turn_index.item_target(&mut turns, payload["turn_id"].as_str(), timestamp_ms);
                let id = payload["id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        format!(
                            "{}:agent:{record_identity}",
                            turns[index]["id"].as_str().unwrap_or("turn")
                        )
                    });
                if let Some(turn) = turns[index].as_object_mut() {
                    confirm_rollout_final(
                        turn,
                        text,
                        id,
                        RolloutFinalSource::ModelMessage,
                        pending_final_events.entry(index).or_default(),
                    );
                }
            }
            _ => {}
        }
    }

    // Older rollouts sometimes label their sole final answer as commentary.
    // Promote it only when no separate model message or agent event confirmed the answer.
    for (turn_index, finals) in pending_final_events {
        let Some(items) = turns[turn_index]["items"].as_array_mut() else {
            continue;
        };
        let mut confirmed = finals.confirmed;
        // Consume in reverse insertion order so removing a synthetic completion
        // keeps the remaining recorded indices valid.
        for entry in finals.pending.into_iter().rev() {
            if matches!(entry.source, RolloutFinalSource::TaskComplete)
                && let Some(legacy) = items[..entry.index].iter().rposition(|item| {
                    is_reply_candidate(item)
                        && item["phase"] == "commentary"
                        && item["text"] == items[entry.index]["text"]
                })
            {
                items[legacy]["phase"] = json!("final_answer");
                items.remove(entry.index);
                confirmed = confirmed.map(|index| match index.cmp(&entry.index) {
                    std::cmp::Ordering::Equal => legacy,
                    std::cmp::Ordering::Greater => index - 1,
                    std::cmp::Ordering::Less => index,
                });
            }
        }
        // Both compact and expanded clients select the last explicit answer.
        // An earlier row identified by task_complete wins over stale replays.
        if let Some(index) = confirmed
            && items[index + 1..].iter().any(|item| {
                is_reply_candidate(item)
                    && matches!(item["phase"].as_str(), Some("final_answer" | "finalAnswer"))
            })
        {
            let reply = items.remove(index);
            items.push(reply);
        }
    }
    turns.retain(|turn| {
        turn["hiddenItemCount"].as_u64().unwrap_or_default() > 0
            || turn
                .get("items")
                .and_then(Value::as_array)
                .is_some_and(|items| !items.is_empty())
    });
    if turns.len() > 1 {
        let last_index = turns.len().saturating_sub(1);
        for (index, turn) in turns.iter_mut().enumerate() {
            if index >= last_index {
                continue;
            }
            let is_in_progress = turn.get("status").and_then(Value::as_str) == Some("inProgress");
            if is_in_progress {
                if let Some(turn_object) = turn.as_object_mut() {
                    turn_object.insert("status".to_string(), json!("completed"));
                    turn_object.insert("completionInferred".to_string(), json!(true));
                }
            }
        }
    }
    let known_total_turns = (!truncated).then_some(turns.len());
    let window_size = limit.max(1);
    let loaded_start = turns.len().saturating_sub(window_size);
    let turns = if loaded_start == 0 {
        turns
    } else {
        turns.split_off(loaded_start)
    };
    LocalRolloutTurnWindow {
        turns,
        loaded_start,
        known_total_turns,
        truncated,
        trailing_incomplete,
        changed_during_read,
        file_size,
        token_usage,
        recovery: None,
        modified_at_ms,
    }
}

#[cfg(test)]
pub(crate) async fn read_local_rollout_turn_window(
    rollout_path: PathBuf,
    limit: usize,
) -> ApiResult<LocalRolloutTurnWindow> {
    read_local_rollout_turn_window_with_max(
        rollout_path,
        limit,
        SESSION_DETAIL_ROLLOUT_TAIL_MAX_BYTES,
        SessionTurnDetailMode::Expanded,
    )
    .await
}

async fn read_local_rollout_completion_turn(
    rollout_path: PathBuf,
    expected_turn_id: Option<String>,
) -> ApiResult<LocalRolloutTurnWindow> {
    tokio::task::spawn_blocking(move || {
        let mut record_window = rollout_completion_tail_records(
            &rollout_path,
            expected_turn_id.as_deref(),
            SESSION_DETAIL_ROLLOUT_TAIL_MAX_BYTES,
        )?;
        // When the prior turn's start is outside the byte window, a late
        // scoped event can otherwise create a phantom turn after the real tail.
        if record_window.truncated
            && let Some((current, start)) = record_window
                .records
                .iter()
                .rev()
                .take_while(|record| record.value["payload"]["type"] != "thread_rolled_back")
                .find_map(rollout_turn_start)
            && expected_turn_id
                .as_deref()
                .is_none_or(|expected| expected == current)
        {
            let current = current.to_owned();
            record_window.records.retain(|record| {
                record.absolute_offset <= start
                    || record.value["payload"]["turn_id"]
                        .as_str()
                        .is_none_or(|id| id == current)
            });
        }
        let limit = if expected_turn_id.is_some() {
            usize::MAX
        } else {
            1
        };
        Ok::<_, String>(build_turn_window_from_rollout_records(record_window, limit))
    })
    .await
    .map_err(|error| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to load the local session completion tail: {error}"),
        )
    })?
    .map_err(|error| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to load the local session completion tail: {error}"),
        )
    })
}

pub(crate) async fn read_local_rollout_runtime_evidence(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    expected_turn_id: &str,
) -> ApiResult<Option<LocalRolloutRuntimeEvidence>> {
    let Some(rollout_path) = find_rollout_path_by_session_id(state, profile_id, session_id).await?
    else {
        return Ok(None);
    };
    let expected_turn_id = expected_turn_id.to_string();
    tokio::task::spawn_blocking(move || {
        let record_window = rollout_completion_tail_records(
            &rollout_path,
            Some(&expected_turn_id),
            SESSION_DETAIL_ROLLOUT_TAIL_MAX_BYTES,
        )?;
        if record_window.trailing_incomplete || record_window.changed_during_read {
            return Ok(None);
        }
        let mut status = None;
        for record in &record_window.records {
            let payload = record.value.get("payload").unwrap_or(&Value::Null);
            if payload.get("turn_id").and_then(Value::as_str) != Some(&expected_turn_id) {
                continue;
            }
            status = match payload.get("type").and_then(Value::as_str) {
                Some("task_started") => Some("running"),
                Some("task_complete") if status != Some("interrupted") => Some("completed"),
                Some("turn_aborted") => Some("interrupted"),
                Some("error") => Some("failed"),
                _ => status,
            };
        }
        Ok::<_, String>(status.map(|status| LocalRolloutRuntimeEvidence {
            status: status.to_string(),
            modified_at_ms: record_window.modified_at_ms,
        }))
    })
    .await
    .map_err(|error| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to inspect the local runtime tail: {error}"),
        )
    })?
    .map_err(|error| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to inspect the local runtime tail: {error}"),
        )
    })
}

async fn read_local_rollout_turn_window_with_max(
    rollout_path: PathBuf,
    limit: usize,
    max_bytes: u64,
    mode: SessionTurnDetailMode,
) -> ApiResult<LocalRolloutTurnWindow> {
    tokio::task::spawn_blocking(move || {
        let record_window = rollout_tail_records(&rollout_path, limit, max_bytes, mode)?;
        let corruption_detected =
            record_window.corruption_detected && !record_window.changed_during_read;
        let mut turn_window = build_turn_window_from_rollout_records(record_window, limit);
        if corruption_detected {
            let recovery = inspect_rollout_recovery_file(&rollout_path)
                .map_err(|error| format!("failed to inspect corrupted rollout file: {error}"))?;
            if recovery.available {
                turn_window.recovery = Some(recovery);
            }
        }
        Ok::<_, String>(turn_window)
    })
    .await
    .map_err(|error| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to load the local session rollout: {error}"),
        )
    })?
    .map_err(|error| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to load the local session rollout: {error}"),
        )
    })
}

pub(crate) async fn read_local_rollout_full_window(
    rollout_path: PathBuf,
) -> ApiResult<LocalRolloutTurnWindow> {
    read_local_rollout_turn_window_with_max(
        rollout_path,
        usize::MAX,
        u64::MAX,
        SessionTurnDetailMode::Expanded,
    )
    .await
}

async fn find_rollout_path_by_session_id(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
) -> ApiResult<Option<PathBuf>> {
    if let Some(path) = find_rollout_path_by_session_id_direct(state, profile_id, session_id) {
        return Ok(Some(path));
    }

    for archived in [false, true] {
        let candidates =
            list_rollout_candidates_shared_payload(state, profile_id, archived).await?;
        for candidate in candidates.iter() {
            if candidate.get("id").and_then(Value::as_str) != Some(session_id) {
                continue;
            }
            if let Some(path) = candidate
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                return Ok(Some(PathBuf::from(path)));
            }
        }
    }
    Ok(None)
}

fn find_rollout_path_by_session_id_direct(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
) -> Option<PathBuf> {
    let profile = resolve_runtime_profile(&state.config, profile_id);
    for date in uuid_v7_session_date_candidates(session_id) {
        let day_directory = profile
            .codex_home
            .join("sessions")
            .join(date.year().to_string())
            .join(format!("{:02}", u8::from(date.month())))
            .join(format!("{:02}", date.day()));
        if let Some(path) = find_rollout_path_in_directory(&day_directory, session_id) {
            return Some(path);
        }
    }
    find_rollout_path_in_directory(&profile.codex_home.join("archived_sessions"), session_id)
}

fn uuid_v7_session_date_candidates(session_id: &str) -> Vec<time::Date> {
    let hex = session_id
        .chars()
        .filter(|character| *character != '-')
        .collect::<String>();
    let Ok(timestamp_ms) = u64::from_str_radix(hex.get(..12).unwrap_or_default(), 16) else {
        return Vec::new();
    };
    let Ok(timestamp_seconds) = i64::try_from(timestamp_ms / 1000) else {
        return Vec::new();
    };
    let Ok(base) = time::OffsetDateTime::from_unix_timestamp(timestamp_seconds) else {
        return Vec::new();
    };
    let mut dates = Vec::with_capacity(3);
    for offset in [0_i64, -1, 1] {
        let Some(candidate) = base.checked_add(time::Duration::days(offset)) else {
            continue;
        };
        let date = candidate.date();
        if !dates.contains(&date) {
            dates.push(date);
        }
    }
    dates
}

fn find_rollout_path_in_directory(directory: &Path, session_id: &str) -> Option<PathBuf> {
    let entries = fs::read_dir(directory).ok()?;
    let suffix = format!("{session_id}.jsonl");
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_file() {
            continue;
        }
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.ends_with(&suffix))
        {
            return Some(entry.path());
        }
    }
    None
}

async fn read_local_session_detail_source(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    limit: u64,
) -> ApiResult<Option<(Value, LocalRolloutTurnWindow)>> {
    if let Some(rollout_path) =
        find_rollout_path_by_session_id(state, profile_id, session_id).await?
    {
        let thread = read_local_thread_metadata_payload(state, profile_id, session_id)
            .await?
            .unwrap_or_else(|| {
                json!({
                    "id": session_id,
                    "name": Value::Null,
                    "preview": "",
                    "cwd": Value::Null,
                    "status": "completed",
                    "createdAt": 0,
                    "updatedAt": 0,
                    "archived": false,
                    "turns": []
                })
            });
        let turns = read_local_rollout_turn_window_with_max(
            rollout_path,
            limit.clamp(1, 200) as usize,
            SESSION_DETAIL_ROLLOUT_TAIL_MAX_BYTES,
            SessionTurnDetailMode::Collapsed,
        )
        .await?;
        return Ok(Some((thread, turns)));
    }

    let Some(thread) = read_local_thread_metadata_payload(state, profile_id, session_id).await?
    else {
        return Ok(None);
    };
    let Some(rollout_path) = resolve_rollout_path(state, profile_id, session_id, &thread) else {
        return Ok(None);
    };
    let turns = read_local_rollout_turn_window_with_max(
        rollout_path,
        limit.clamp(1, 200) as usize,
        SESSION_DETAIL_ROLLOUT_TAIL_MAX_BYTES,
        SessionTurnDetailMode::Collapsed,
    )
    .await?;
    Ok(Some((thread, turns)))
}

async fn read_local_session_completion_source(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    expected_turn_id: Option<&str>,
) -> ApiResult<Option<(Value, LocalRolloutTurnWindow)>> {
    if let Some(rollout_path) =
        find_rollout_path_by_session_id(state, profile_id, session_id).await?
    {
        let thread = read_local_thread_metadata_payload(state, profile_id, session_id)
            .await?
            .unwrap_or_else(|| {
                json!({
                    "id": session_id,
                    "name": Value::Null,
                    "preview": "",
                    "cwd": Value::Null,
                    "status": "completed",
                    "createdAt": 0,
                    "updatedAt": 0,
                    "archived": false,
                    "turns": []
                })
            });
        let turn =
            read_local_rollout_completion_turn(rollout_path, expected_turn_id.map(str::to_string))
                .await?;
        return Ok(Some((thread, turn)));
    }

    let Some(thread) = read_local_thread_metadata_payload(state, profile_id, session_id).await?
    else {
        return Ok(None);
    };
    let Some(rollout_path) = resolve_rollout_path(state, profile_id, session_id, &thread) else {
        return Ok(None);
    };
    let turn =
        read_local_rollout_completion_turn(rollout_path, expected_turn_id.map(str::to_string))
            .await?;
    Ok(Some((thread, turn)))
}

pub(crate) async fn local_session_diagnostics_payload(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    limit: u64,
) -> ApiResult<Option<Value>> {
    let Some((thread, turn_window)) =
        read_local_session_detail_source(state, profile_id, session_id, limit).await?
    else {
        return Ok(None);
    };
    let visible_turns = turn_window
        .turns
        .iter()
        .enumerate()
        .map(|(visible_index, turn)| {
            summarize_session_turn_for_detail_payload(
                turn,
                turn_window.loaded_start + visible_index,
                SessionTurnDetailMode::Collapsed,
            )
        })
        .collect::<Vec<_>>();
    let remaining_turns = turn_window
        .loaded_start
        .saturating_add(usize::from(turn_window.truncated));
    let mut payload = json!({
        "thread": {
            "id": thread.get("id").cloned().unwrap_or_else(|| json!(session_id)),
            "preview": thread.get("preview").cloned().unwrap_or_else(|| json!("")),
            "name": thread.get("name").cloned().unwrap_or(Value::Null),
            "cwd": thread.get("cwd").cloned().unwrap_or(Value::Null),
            "status": thread.get("status").cloned().unwrap_or_else(|| json!("unknown")),
            "createdAt": thread.get("createdAt").cloned().unwrap_or_else(|| json!(0)),
            "updatedAt": thread.get("updatedAt").cloned().unwrap_or_else(|| json!(0)),
            "isSubagent": thread.get("isSubagent").cloned().unwrap_or_else(|| json!(false)),
            "agentNickname": thread.get("agentNickname").cloned().unwrap_or(Value::Null),
            "agentRole": thread.get("agentRole").cloned().unwrap_or(Value::Null),
            "turns": []
        },
        "hydration": {
            "state": if remaining_turns > 0 { "idle" } else { "complete" },
            "loadedTurns": turn_window.turns.len(),
            "totalTurns": turn_window
                .known_total_turns
                .unwrap_or_else(|| remaining_turns.saturating_add(turn_window.turns.len())),
            "remainingTurns": remaining_turns,
            "truncated": turn_window.truncated
        }
    });
    payload["thread"]["turns"] = Value::Array(visible_turns);
    Ok(Some(payload))
}

pub(crate) async fn local_session_has_active_turn_payload(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
) -> ApiResult<Option<bool>> {
    let Some((_, turn_window)) =
        read_local_session_detail_source(state, profile_id, session_id, 20).await?
    else {
        return Ok(None);
    };

    Ok(Some(
        active_turn_id_from_turns(&turn_window.turns).is_some(),
    ))
}

fn take_thread_turns(thread: &mut Value) -> Vec<Value> {
    thread
        .get_mut("turns")
        .and_then(Value::as_array_mut)
        .map(std::mem::take)
        .unwrap_or_default()
}

async fn read_matching_detail_turn(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    expected: &str,
) -> Option<Value> {
    tokio::time::timeout(ACTIVE_TURN_LOOKUP_TIMEOUT, async {
        let client = app_server_client_for_session(state, profile_id, session_id)
            .await
            .ok()?;
        read_matching_active_turn(&client, session_id, expected).await
    })
    .await
    .ok()?
}

async fn read_thread_for_detail_reconciliation(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    deadline: tokio::time::Instant,
) -> Option<Value> {
    tokio::time::timeout_at(deadline, async {
        let client = app_server_client_for_session(state, profile_id, session_id)
            .await
            .ok()?;
        let remaining = deadline.checked_duration_since(tokio::time::Instant::now())?;
        let mut response = client
            .request_with_timeout(
                "thread/read",
                json!({ "threadId": session_id, "includeTurns": true }),
                remaining,
                false,
            )
            .await
            .ok()?;
        response.get_mut("thread").map(Value::take)
    })
    .await
    .ok()?
}

fn question_reply_text(item: &Value) -> Option<std::borrow::Cow<'_, str>> {
    if detail_item_type(item) != "userMessage" {
        return None;
    }
    agent_message_text(item).filter(|text| is_async_question_reply(text))
}

// Reuse the reconciliation read to recover native questions and recorded
// answers before the matching rows are visible in the local rollout.
fn restore_native_dialogue(turn: &mut Value, native: &Value) {
    let Some(status @ ("inProgress" | "completed" | "done" | "success")) =
        native["status"].as_str()
    else {
        return;
    };
    let Some(items) = native["items"].as_array() else {
        return;
    };
    let id = turn["id"].as_str().unwrap_or("turn").to_owned();
    let Some(local) = turn["items"].as_array_mut() else {
        return;
    };
    let synthetic_prefix = format!("{id}:agent:");
    let mut questions = HashMap::new();
    let mut synthetic: HashMap<AsyncMessageKey, VecDeque<usize>> = HashMap::new();
    let mut answers = HashSet::new();
    for (index, item) in local.iter().enumerate() {
        if is_async_agent_message(item) {
            if let Some(key) = item["id"].as_str() {
                questions.insert(key.to_owned(), index);
                if key.starts_with(&synthetic_prefix) {
                    synthetic
                        .entry(async_message_key(item))
                        .or_default()
                        .push_back(index);
                }
            }
        } else if let Some(answer) = question_reply_text(item) {
            answers.insert(answer.into_owned());
        }
    }
    for (index, item) in items.iter().enumerate() {
        if !is_async_agent_message(item) {
            if let Some(text) = question_reply_text(item)
                && answers.insert(text.into_owned())
            {
                local.push(normalize_session_item_payload(item, &id, index));
            }
            continue;
        }
        let mut message = normalize_session_item_payload(item, &id, index);
        let Some(key) = message["id"].as_str() else {
            continue;
        };
        let previous = questions.get(key).copied().or_else(|| {
            if synthetic.is_empty() {
                return None;
            }
            synthetic.get_mut(&async_message_key(&message))?.pop_front()
        });
        if let Some(slot) = previous {
            if !has_async_questions(&local[slot]) || has_async_questions(&message) {
                if local[slot]["id"] != key {
                    questions.insert(key.to_owned(), slot);
                    message["asyncReplayId"] = local[slot]["id"].clone();
                } else if local[slot]["asyncReplayId"].is_string() {
                    message["asyncReplayId"] = local[slot]["asyncReplayId"].clone();
                }
                local[slot] = message;
            }
        } else {
            questions.insert(key.to_owned(), local.len());
            local.push(message);
        }
    }
    if status == "inProgress" {
        return;
    }
    let Some(index) = final_agent_index(native, status, items) else {
        return;
    };
    let reply = normalize_session_item_payload(&items[index], &id, index);
    if let Some(previous) = local.iter().rposition(|item| {
        is_reply_candidate(item)
            && (item["id"] == reply["id"]
                || (item["phase"] == reply["phase"]
                    && item["text"].as_str().is_some()
                    && item["text"] == reply["text"]))
    }) {
        local.remove(previous);
    }
    local.push(reply);
    turn["status"] = json!(status);
    for field in ["completedAt", "durationMs", "error"] {
        if !native[field].is_null() {
            turn[field] = native[field].clone();
        }
    }
}

pub(crate) async fn session_detail_payload(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    limit: u64,
) -> ApiResult<Value> {
    let reconcile_timeout = Duration::from_millis(SESSION_DETAIL_ACTIVE_RECONCILE_TIMEOUT_MS);
    let mut turns_from_app_server = false;
    let (
        thread,
        mut visible_turns,
        mut total_turns,
        mut start,
        mut hydration_state,
        hydration_message,
        hydration_recovery,
    ) = match read_local_session_detail_source(state, profile_id, session_id, limit).await? {
        Some((mut thread, mut turn_window)) => {
            let metadata_status = normalized_thread_status(thread.get("status"));
            let metadata_updated_at = thread
                .get("updatedAt")
                .and_then(Value::as_u64)
                .unwrap_or_default();
            let terminal_metadata_is_newer_than_rollout = metadata_status
                .as_deref()
                .is_some_and(|status| !is_live_thread_status(status) && status != "notLoaded")
                && turn_window
                    .modified_at_ms
                    .is_some_and(|modified_at| metadata_updated_at > modified_at);
            if terminal_metadata_is_newer_than_rollout
                && let Some(mut authoritative_thread) = read_thread_for_detail_reconciliation(
                    state,
                    profile_id,
                    session_id,
                    tokio::time::Instant::now() + reconcile_timeout,
                )
                .await
            {
                let mut authoritative_turns = take_thread_turns(&mut authoritative_thread);
                if !authoritative_turns.is_empty() {
                    turns_from_app_server = true;
                    let window_size = limit.clamp(1, 200) as usize;
                    let loaded_start = authoritative_turns.len().saturating_sub(window_size);
                    turn_window.known_total_turns = Some(authoritative_turns.len());
                    turn_window.turns = authoritative_turns.split_off(loaded_start);
                    turn_window.loaded_start = loaded_start;
                    turn_window.truncated = false;
                    if let Some(token_usage) = authoritative_thread.get("tokenUsage").cloned() {
                        turn_window.token_usage = token_usage;
                    }
                    thread = authoritative_thread;
                }
            }
            if !turn_window.token_usage.is_null() {
                if let Some(thread_object) = thread.as_object_mut() {
                    thread_object
                        .entry("tokenUsage".to_string())
                        .or_insert(turn_window.token_usage);
                }
            }
            let visible_turns = turn_window.turns;
            let start = turn_window
                .loaded_start
                .saturating_add(usize::from(turn_window.truncated));
            let total_turns = turn_window
                .known_total_turns
                .unwrap_or_else(|| start.saturating_add(visible_turns.len()));
            let recovery = turn_window
                .recovery
                .as_ref()
                .map(|recovery| json!(recovery))
                .unwrap_or_else(|| {
                    json!({
                        "available": false,
                        "issue": Value::Null,
                        "totalLines": Value::Null,
                        "recoverableLines": Value::Null,
                        "skippedLines": Value::Null
                    })
                });
            let has_recovery = turn_window.recovery.is_some();
            (
                thread,
                visible_turns,
                total_turns,
                start,
                if has_recovery {
                    "error"
                } else if start > 0 {
                    "idle"
                } else {
                    "complete"
                },
                has_recovery
                    .then(|| Value::String("The rollout contains recoverable corruption.".into()))
                    .unwrap_or(Value::Null),
                recovery,
            )
        }
        None => match read_thread_payload(state, profile_id, session_id, true).await {
            Ok(mut thread) => {
                turns_from_app_server = true;
                let mut turns = take_thread_turns(&mut thread);
                let total_turns = turns.len();
                let window_size = limit.clamp(1, 200) as usize;
                let start = total_turns.saturating_sub(window_size);
                let visible_turns = turns.split_off(start);
                (
                    thread,
                    visible_turns,
                    total_turns,
                    start,
                    "complete",
                    Value::Null,
                    json!({
                        "available": false,
                        "issue": Value::Null,
                        "totalLines": Value::Null,
                        "recoverableLines": Value::Null,
                        "skippedLines": Value::Null
                    }),
                )
            }
            Err(error) => {
                if is_unmaterialized_thread_error_message(&error.message) {
                    let thread = read_thread_metadata_payload(state, profile_id, session_id)
                        .await
                        .unwrap_or_else(|_| {
                            json!({
                                "id": session_id,
                                "name": Value::Null,
                                "preview": "",
                                "cwd": Value::Null,
                                "status": "notLoaded",
                                "createdAt": 0,
                                "updatedAt": 0,
                                "archived": false,
                                "turns": []
                            })
                        });
                    (
                        thread,
                        Vec::new(),
                        0,
                        0,
                        "idle",
                        Value::Null,
                        json!({
                            "available": false,
                            "issue": "thread_not_loaded",
                            "totalLines": Value::Null,
                            "recoverableLines": Value::Null,
                            "skippedLines": Value::Null
                        }),
                    )
                } else {
                    let mut thread = read_thread_metadata_payload(state, profile_id, session_id)
                        .await
                        .map_err(|_| error.clone())?;
                    let rollout_path = resolve_rollout_path(state, profile_id, session_id, &thread)
                        .ok_or_else(|| error.clone())?;
                    let recovery_info = tokio::task::spawn_blocking(move || {
                        inspect_rollout_recovery_file(&rollout_path)
                    })
                    .await
                    .map_err(|_| error.clone())?
                    .map_err(|_| error.clone())?;
                    if !recovery_info.available || recovery_info.recoverable_lines == 0 {
                        return Err(error);
                    }

                    let mut turns = take_thread_turns(&mut thread);
                    let total_turns = turns.len();
                    let window_size = limit.clamp(1, 200) as usize;
                    let start = total_turns.saturating_sub(window_size);
                    let visible_turns = turns.split_off(start);
                    (
                        thread,
                        visible_turns,
                        total_turns,
                        start,
                        "error",
                        Value::String(error.message),
                        json!(recovery_info),
                    )
                }
            }
        },
    };
    let runtime_key = runtime_session_key(
        &resolve_runtime_profile_entry(&state.config, profile_id).0,
        session_id,
    );
    let raw_active_turn_id_from_payload = active_turn_id_from_turns(&visible_turns);
    let runtime_status_entry = with_ui_state_read(state, profile_id, |ui_state| {
        Ok(ui_state
            .get("runtimeStatusByThreadId")
            .and_then(Value::as_object)
            .and_then(|statuses| statuses.get(session_id))
            .cloned())
    })
    .await?;
    let runtime_status_text = runtime_status_entry
        .as_ref()
        .and_then(|status| normalized_thread_status(Some(status)));
    let runtime_status_updated_at = runtime_status_entry
        .as_ref()
        .and_then(|status| status.get("updatedAt"))
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let stale_starting_runtime_status = runtime_status_text.as_deref() == Some("starting")
        && now_unix_ms().saturating_sub(runtime_status_updated_at)
            >= SESSION_DETAIL_ACTIVE_RECONCILE_TIMEOUT_MS;
    let mut terminal_runtime_status = runtime_status_text
        .clone()
        .filter(|status| !is_live_thread_status(status) && status != "starting");

    let should_reconcile = terminal_runtime_status.is_none()
        && match raw_active_turn_id_from_payload {
            Some(_) => !turns_from_app_server,
            None => stale_starting_runtime_status,
        };
    // Share the existing deadline with the full read on older servers or when
    // the latest turn cannot confirm the local state.
    let deadline = tokio::time::Instant::now() + reconcile_timeout;
    if should_reconcile
        && let Some(id) = raw_active_turn_id_from_payload.as_deref()
        && let Some(native) = read_matching_detail_turn(state, profile_id, session_id, id).await
        && let Some(local) = visible_turns.iter_mut().rev().find(|turn| turn["id"] == id)
    {
        restore_native_dialogue(local, &native);
    } else if should_reconcile {
        let app_server_thread =
            read_thread_for_detail_reconciliation(state, profile_id, session_id, deadline).await;
        let app_server_status = app_server_thread
            .as_ref()
            .and_then(|thread| normalized_thread_status(thread.get("status")));
        let app_server_active_turn_id = app_server_thread
            .as_ref()
            .and_then(|thread| thread.get("turns"))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .and_then(active_turn_id_from_turns);
        if let Some(id) = raw_active_turn_id_from_payload.as_deref()
            && app_server_active_turn_id
                .as_deref()
                .is_none_or(|active| active == id)
            && let Some(native) = app_server_thread
                .as_ref()
                .and_then(|thread| thread["turns"].as_array())
                .and_then(|turns| turns.iter().rev().find(|turn| turn["id"] == id))
            && let Some(local) = visible_turns.iter_mut().rev().find(|turn| turn["id"] == id)
        {
            restore_native_dialogue(local, native);
        }
        if app_server_active_turn_id.is_none() && app_server_status.is_some() {
            let status = match app_server_status.as_deref() {
                Some("failed" | "error") => "failed",
                Some("cancelled" | "canceled" | "aborted") => "cancelled",
                _ => "completed",
            };
            let reason = if status == "completed" {
                "codex app-server did not report an active turn"
            } else if app_server_status
                .as_deref()
                .is_some_and(is_live_thread_status)
            {
                "codex app-server did not report an active turn"
            } else {
                "codex app-server no longer has an active turn"
            };
            state.active_turns.lock().await.remove(&runtime_key);
            state.pending_turn_starts.lock().await.remove(&runtime_key);
            with_ui_state_write(state, profile_id, |ui_state| {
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
                        "status": status,
                        "updatedAt": now_unix_ms(),
                        "reason": reason
                    }),
                );
                Ok(())
            })
            .await?;
            terminal_runtime_status = Some(status.to_string());
            emit_session_summary_updated(state, profile_id, session_id, None, Some(status)).await;
        }
    }

    let stale_active_turn_after_exit =
        raw_active_turn_id_from_payload.is_some() && terminal_runtime_status.is_some();
    if stale_active_turn_after_exit {
        let settled_turn_status = match terminal_runtime_status.as_deref() {
            Some("failed" | "error") => "failed",
            Some("cancelled" | "canceled" | "aborted") => "cancelled",
            _ => "completed",
        };
        for turn in &mut visible_turns {
            if turn.get("status").and_then(Value::as_str) == Some("inProgress") {
                if let Some(turn_object) = turn.as_object_mut() {
                    turn_object.insert(
                        "status".to_string(),
                        Value::String(settled_turn_status.to_string()),
                    );
                    turn_object.insert("completionInferred".to_string(), json!(true));
                    turn_object
                        .entry("completedAt".to_string())
                        .or_insert_with(|| json!(now_unix_ms()));
                }
            }
        }
    }
    if raw_active_turn_id_from_payload.is_none() && terminal_runtime_status.is_none() {
        let expected = state.active_turns.lock().await.get(&runtime_key).cloned();
        if let Some(id) = expected.as_deref()
            && !visible_turns.iter().any(|turn| turn["id"] == id)
            && let Some(turn) = read_matching_detail_turn(state, profile_id, session_id, id).await
            && state
                .active_turns
                .lock()
                .await
                .get(&runtime_key)
                .map(String::as_str)
                == Some(id)
        {
            if visible_turns.len() >= limit.clamp(1, 200) as usize {
                visible_turns.remove(0);
                start += 1;
            }
            visible_turns.push(turn);
            total_turns += 1;
        }
    }
    let mut visible_turns = visible_turns
        .iter()
        .enumerate()
        .map(|(index, turn)| {
            summarize_session_turn_for_detail_payload(
                turn,
                start + index,
                SessionTurnDetailMode::Collapsed,
            )
        })
        .collect::<Vec<_>>();
    if let Err(error) = apply_language_bridge_translations_to_turns(
        state,
        profile_id,
        session_id,
        &mut visible_turns,
    )
    .await
    {
        tracing::warn!(
            profile_id,
            session_id,
            error = %error.message,
            "failed to apply language bridge translations to session detail"
        );
    }
    let active_turn_id_from_payload = if stale_active_turn_after_exit {
        None
    } else {
        raw_active_turn_id_from_payload
    };
    let cached_active_turn_id = if terminal_runtime_status.is_some() {
        state.active_turns.lock().await.remove(&runtime_key);
        state.pending_turn_starts.lock().await.remove(&runtime_key);
        None
    } else {
        state.active_turns.lock().await.get(&runtime_key).cloned()
    };
    let active_turn_id = active_turn_id_from_payload
        .clone()
        .or_else(|| cached_active_turn_id.clone());
    if let Some(turn_id) = active_turn_id_from_payload {
        state
            .active_turns
            .lock()
            .await
            .insert(runtime_key.clone(), turn_id);
    } else if active_turn_id.is_none() {
        state.active_turns.lock().await.remove(&runtime_key);
    }
    let detail_thread_status = if active_turn_id.is_some() {
        json!("running")
    } else if let Some(status) = terminal_runtime_status {
        json!(status)
    } else {
        thread
            .get("status")
            .cloned()
            .unwrap_or_else(|| json!("unknown"))
    };
    if active_turn_id.is_some() && hydration_state == "complete" {
        hydration_state = "idle";
    }
    let preferences = with_ui_state_read(state, profile_id, |ui_state| {
        Ok(ui_state
            .get("preferencesByThreadId")
            .and_then(Value::as_object)
            .and_then(|entries| entries.get(session_id))
            .cloned()
            .unwrap_or_else(|| {
                json!({
                    "cwd": thread.get("cwd").cloned().unwrap_or(Value::Null)
                })
            }))
    })
    .await
    .unwrap_or_else(|error| {
        tracing::warn!(
            profile_id,
            session_id,
            error = %error.message,
            "failed to read session preferences for detail"
        );
        json!({
            "cwd": thread.get("cwd").cloned().unwrap_or(Value::Null)
        })
    });
    let selected_skills = with_ui_state_read(state, profile_id, |ui_state| {
        Ok(Value::Array(session_selected_skills_from_ui_state(
            ui_state, session_id,
        )))
    })
    .await
    .unwrap_or_else(|error| {
        tracing::warn!(
            profile_id,
            session_id,
            error = %error.message,
            "failed to read selected skills for session detail"
        );
        json!([])
    });
    let cached_goal = cached_session_goal_or_null_payload(state, profile_id, session_id).await;
    let goal = if cached_goal.is_null() {
        tokio::time::timeout(
            Duration::from_millis(SESSION_DETAIL_GOAL_TIMEOUT_MS),
            fetch_session_goal_payload(state, profile_id, session_id),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or(Value::Null)
    } else {
        cached_goal
    };
    clear_completed_session_highlight_on_open(state, profile_id, session_id).await;
    let (detail_profile_id, detail_profile) =
        resolve_runtime_profile_entry(&state.config, profile_id);

    let attachments = list_session_attachments_payload(state, profile_id, session_id)
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(
                profile_id,
                session_id,
                error = %error.message,
                "failed to read session attachments for detail"
            );
            Vec::new()
        });
    let queue = get_session_queue_payload(state, profile_id, session_id)
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(
                profile_id,
                session_id,
                error = %error.message,
                "failed to read session queue for detail"
            );
            json!({
                "sessionId": session_id,
                "items": [],
                "resumeRequired": false,
                "updatedAt": Value::Null
            })
        });

    let metadata = json!({
        "profileId": detail_profile_id,
        "profileLabel": detail_profile.label,
        "profileCodexHome": detail_profile.codex_home.display().to_string(),
        "accountEmail": Value::Null,
        "accountType": Value::Null,
        "thread": {
            "id": thread.get("id").cloned().unwrap_or_else(|| json!(session_id)),
            "preview": thread.get("preview").cloned().unwrap_or_else(|| json!("")),
            "name": thread.get("name").cloned().unwrap_or(Value::Null),
            "cwd": thread.get("cwd").cloned().unwrap_or(Value::Null),
            "status": detail_thread_status,
            "createdAt": thread.get("createdAt").cloned().unwrap_or_else(|| json!(0)),
            "updatedAt": thread.get("updatedAt").cloned().unwrap_or_else(|| json!(0)),
            "isSubagent": thread.get("isSubagent").cloned().unwrap_or_else(|| json!(false)),
            "agentNickname": thread.get("agentNickname").cloned().unwrap_or(Value::Null),
            "agentRole": thread.get("agentRole").cloned().unwrap_or(Value::Null),
            "turns": []
        },
        "preferences": preferences,
        "selectedSkills": selected_skills,
        "goal": goal,
        "attachments": attachments,
        "queue": queue,
        "pendingRequests": session_pending_requests_payload(state, profile_id, session_id).await,
        "activeTurnId": active_turn_id,
        "tokenUsage": thread.get("tokenUsage").cloned().unwrap_or(Value::Null),
        "hydration": {
            "state": hydration_state,
            "loadedTurns": total_turns.saturating_sub(start),
            "totalTurns": total_turns,
            "remainingTurns": start,
            "message": hydration_message,
            "recovery": hydration_recovery
        }
    });
    Ok(build_versioned_session_detail(metadata, visible_turns))
}

fn build_versioned_session_detail(mut metadata: Value, turns: Vec<Value>) -> Value {
    let (turn_ids, turn_versions) = session_detail_turn_state(&turns);
    // Hash the metadata before attaching the separately versioned turns.
    let metadata_version = payload_cache_version(&metadata);
    let state_hash = session_detail_state_hash(&metadata_version, &turn_ids, &turn_versions);
    let cache_version = session_detail_cache_version(&metadata_version, &turn_ids, &turn_versions);

    metadata["thread"]["turns"] = Value::Array(turns);
    metadata["cacheVersion"] = Value::String(cache_version);
    metadata["turnIds"] = json!(turn_ids);
    metadata["turnVersions"] = json!(turn_versions);
    metadata["metadataVersion"] = Value::String(metadata_version);
    metadata["stateHash"] = Value::String(state_hash);
    metadata
}

fn session_detail_turn_state(turns: &[Value]) -> (Vec<String>, HashMap<String, String>) {
    let mut turn_ids = Vec::new();
    let mut turn_versions = HashMap::new();

    for turn in turns {
        let Some(turn_id) = turn.get("id").and_then(Value::as_str) else {
            continue;
        };
        turn_ids.push(turn_id.to_string());
        turn_versions.insert(turn_id.to_string(), payload_cache_version(turn));
    }

    (turn_ids, turn_versions)
}

pub(crate) fn session_detail_turn_versions_from_value(
    value: Option<&Value>,
) -> Option<HashMap<String, String>> {
    value.and_then(Value::as_object).map(|versions| {
        versions
            .iter()
            .filter_map(|(turn_id, version)| {
                version
                    .as_str()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(|version| (turn_id.clone(), version.to_string()))
            })
            .collect::<HashMap<_, _>>()
    })
}

fn session_detail_state_source(
    metadata_version: &str,
    turn_ids: &[String],
    turn_versions: &HashMap<String, String>,
) -> String {
    let mut source = format!("metadata={metadata_version}\n");
    for turn_id in turn_ids {
        source.push_str(turn_id);
        source.push('\t');
        source.push_str(
            turn_versions
                .get(turn_id)
                .map(String::as_str)
                .unwrap_or_default(),
        );
        source.push('\n');
    }
    source
}

pub(crate) fn session_detail_state_hash(
    metadata_version: &str,
    turn_ids: &[String],
    turn_versions: &HashMap<String, String>,
) -> String {
    fnv1a32_hex(session_detail_state_source(metadata_version, turn_ids, turn_versions).as_bytes())
}

fn session_detail_cache_version(
    metadata_version: &str,
    turn_ids: &[String],
    turn_versions: &HashMap<String, String>,
) -> String {
    payload_cache_version(&Value::String(session_detail_state_source(
        metadata_version,
        turn_ids,
        turn_versions,
    )))
}

pub(crate) fn cacheable_session_detail_response(
    payload: Value,
    known_version: Option<&str>,
    known_turn_versions: Option<HashMap<String, String>>,
    known_state_hash: Option<&str>,
) -> Value {
    let version = payload
        .get("cacheVersion")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| payload_cache_version(&payload));
    if known_version
        .map(str::trim)
        .is_some_and(|known| known == version)
        && known_state_hash
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .zip(
                payload
                    .get("stateHash")
                    .and_then(Value::as_str)
                    .map(str::trim),
            )
            .is_some_and(|(known, current)| known == current)
    {
        return json!({
            "cacheVersion": version,
            "notModified": true
        });
    }

    if known_version.is_some()
        && known_state_hash
            .map(str::trim)
            .is_some_and(|value| !value.is_empty())
        && known_turn_versions.is_some()
    {
        let mut patch_payload = payload;
        let known_versions = known_turn_versions.unwrap_or_default();
        let current_versions =
            session_detail_turn_versions_from_value(patch_payload.get("turnVersions"))
                .unwrap_or_default();
        let turns = patch_payload
            .get_mut("thread")
            .and_then(|thread| thread.get_mut("turns"))
            .and_then(Value::as_array_mut)
            .map(std::mem::take)
            .unwrap_or_default();
        let turn_ids = patch_payload
            .get("turnIds")
            .and_then(Value::as_array)
            .map(|ids| {
                ids.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let current_turn_ids = turn_ids.iter().cloned().collect::<HashSet<_>>();
        let turn_upserts = turns
            .into_iter()
            .filter(|turn| {
                let Some(turn_id) = turn.get("id").and_then(Value::as_str) else {
                    return false;
                };
                current_versions.get(turn_id) != known_versions.get(turn_id)
            })
            .collect::<Vec<_>>();
        let turn_removes = known_versions
            .keys()
            .filter(|turn_id| !current_turn_ids.contains(*turn_id))
            .cloned()
            .collect::<Vec<_>>();
        let thread = patch_payload
            .get("thread")
            .cloned()
            .unwrap_or_else(|| json!({}));

        return json!({
            "cacheVersion": version,
            "notModified": false,
            "patch": {
                "baseCacheVersion": known_version.unwrap_or_default(),
                "baseStateHash": known_state_hash.unwrap_or_default(),
                "finalCacheVersion": version,
                "finalStateHash": patch_payload.get("stateHash").cloned().unwrap_or(Value::Null),
                "metadataVersion": patch_payload.get("metadataVersion").cloned().unwrap_or(Value::Null),
                "turnIds": turn_ids,
                "turnVersions": current_versions,
                "turnUpserts": turn_upserts,
                "turnRemoves": turn_removes,
                "thread": thread,
                "preferences": patch_payload.get("preferences").cloned().unwrap_or(Value::Null),
                "selectedSkills": patch_payload.get("selectedSkills").cloned().unwrap_or_else(|| json!([])),
                "goal": patch_payload.get("goal").cloned().unwrap_or(Value::Null),
                "attachments": patch_payload.get("attachments").cloned().unwrap_or_else(|| json!([])),
                "queue": patch_payload.get("queue").cloned().unwrap_or(Value::Null),
                "pendingRequests": patch_payload.get("pendingRequests").cloned().unwrap_or_else(|| json!([])),
                "activeTurnId": patch_payload.get("activeTurnId").cloned().unwrap_or(Value::Null),
                "tokenUsage": patch_payload.get("tokenUsage").cloned().unwrap_or(Value::Null),
                "hydration": patch_payload.get("hydration").cloned().unwrap_or(Value::Null)
            }
        });
    }

    if known_version
        .map(str::trim)
        .is_some_and(|candidate| !candidate.is_empty() && candidate == version)
    {
        return json!({
            "cacheVersion": version,
            "notModified": true
        });
    }

    let mut next_payload = payload;
    if let Some(payload_object) = next_payload.as_object_mut() {
        payload_object.insert("cacheVersion".to_string(), Value::String(version));
        payload_object.insert("notModified".to_string(), Value::Bool(false));
    }
    next_payload
}

const OLDER_TURN_CACHE_BYTES_PER_SESSION: usize = 1024 * 1024;
const OLDER_TURN_CACHE_SESSIONS: usize = 8;
const OLDER_TURN_CACHE_TURNS: usize = 512;

fn rollout_turn_start(record: &RolloutRecord) -> Option<(&str, u64)> {
    let payload = &record.value["payload"];
    if record.value["type"] == "event_msg" && payload["type"] == "task_started" {
        Some((payload["turn_id"].as_str()?, record.absolute_offset))
    } else {
        None
    }
}

fn older_page_turn_starts(records: &[RolloutRecord], before_id: &str) -> HashMap<String, u64> {
    let Some(before) = records
        .iter()
        .position(|record| rollout_turn_start(record).is_some_and(|(id, _)| id == before_id))
    else {
        return HashMap::new();
    };
    let mut markers = records[..=before]
        .iter()
        .rev()
        .filter_map(rollout_turn_start);
    let mut starts: HashMap<String, u64> = markers
        .by_ref()
        .take(OLDER_TURN_CACHE_TURNS + 1)
        .filter(|(id, _)| id.len() <= 256)
        .map(|(id, offset)| (id.to_owned(), offset))
        .collect();
    // A rollback or a resumed session can reuse an id. Start at the same
    // first marker the forward search would encounter for that id.
    for (id, offset) in markers {
        if let Some(start) = starts.get_mut(id) {
            *start = offset;
        }
    }
    starts
}

struct CachedOlderTurns {
    path: PathBuf,
    revision: TurnRangeRevision,
    total: usize,
    end: usize,
    cursors: HashMap<String, usize>,
    starts: HashMap<String, u64>,
    // Ranges follow reverse turn order, starting immediately before `end`.
    ranges: Vec<std::ops::Range<usize>>,
    bytes: Box<[u8]>,
}

static OLDER_TURNS: std::sync::Mutex<VecDeque<Arc<CachedOlderTurns>>> =
    std::sync::Mutex::new(VecDeque::new());

fn cached_older_turns(path: &Path, revision: &TurnRangeRevision) -> Option<Arc<CachedOlderTurns>> {
    OLDER_TURNS
        .lock()
        .ok()?
        .iter()
        .find(|entry| entry.path == path && &entry.revision == revision)
        .cloned()
}

fn older_turn_revision(path: &Path) -> Option<TurnRangeRevision> {
    turn_range_revision(&fs::metadata(path).ok()?)
}

impl CachedOlderTurns {
    fn from_turns(
        path: &Path,
        revision: TurnRangeRevision,
        turns: &[Value],
        before: usize,
        before_id: &str,
        starts: HashMap<String, u64>,
    ) -> Option<Self> {
        if before == 0 || before_id.len() > OLDER_TURN_CACHE_BYTES_PER_SESSION {
            return None;
        }
        // Keep the visible summaries near this cursor. The fixed output slice
        // bounds retained bytes even for text that expands during JSON escaping.
        let mut buffer = vec![0; OLDER_TURN_CACHE_BYTES_PER_SESSION];
        let mut dest = buffer.as_mut_slice();
        let mut cursors = HashMap::new();
        let mut ranges = Vec::new();
        let mut size = 0;
        for (index, turn) in turns[..before]
            .iter()
            .enumerate()
            .rev()
            .take(OLDER_TURN_CACHE_TURNS)
        {
            // Normalization clones visible fields. Skip oversized inputs before
            // prefetching them so a single large message cannot cause a large copy.
            if rough_json_value_size(turn) > OLDER_TURN_CACHE_BYTES_PER_SESSION {
                break;
            }
            let summary = summarize_session_turn_for_detail_payload(
                turn,
                index,
                SessionTurnDetailMode::Collapsed,
            );
            if serde_json::to_writer(&mut dest, &summary).is_err() {
                break;
            }
            let end = OLDER_TURN_CACHE_BYTES_PER_SESSION - dest.len();
            ranges.push(size..end);
            size = end;
            if let Some(id) = turn.get("id").and_then(Value::as_str) {
                cursors.insert(id.to_owned(), index);
            }
        }
        if ranges.is_empty() {
            return None;
        }
        // Older logs can reuse a generated id. Only cache cursors whose first
        // occurrence in the complete replay is present in this range.
        for turn in &turns[..before - ranges.len()] {
            if let Some(id) = turn.get("id").and_then(Value::as_str) {
                cursors.remove(id);
            }
        }
        cursors.insert(before_id.to_owned(), before);
        buffer.truncate(size);
        Some(Self {
            path: path.to_owned(),
            revision,
            total: turns.len(),
            end: before,
            cursors,
            starts,
            ranges,
            bytes: buffer.into_boxed_slice(),
        })
    }

    fn page(&self, before_id: &str, limit: usize) -> Option<Value> {
        let before = *self.cursors.get(before_id)?;
        let start = before.saturating_sub(limit);
        if start < self.end - self.ranges.len() {
            return None;
        }
        let mut turns = Vec::with_capacity(before - start);
        for index in start..before {
            let bytes = &self.bytes[self.ranges[self.end - 1 - index].clone()];
            turns.push(serde_json::from_slice::<Value>(bytes).ok()?);
        }
        Some(older_turns_page_payload(turns, before, self.total))
    }
}

fn older_turns_page_payload(turns: Vec<Value>, before: usize, total: usize) -> Value {
    let mut page = json!({
        "loadedTurns": before,
        "totalTurns": total,
        "remainingTurns": before - turns.len()
    });
    page["turns"] = Value::Array(turns);
    page
}

fn local_older_turns_page(path: &Path, before_id: &str, limit: usize) -> Result<Value, String> {
    let revision = older_turn_revision(path);
    if let Some(page) = revision
        .as_ref()
        .and_then(|revision| cached_older_turns(path, revision))
        .and_then(|entry| entry.page(before_id, limit))
    {
        return Ok(page);
    }

    let records =
        rollout_tail_records(path, usize::MAX, u64::MAX, SessionTurnDetailMode::Collapsed)?;
    let stable = !records.corruption_detected
        && !records.trailing_incomplete
        && !records.changed_during_read;
    let starts = if stable && revision.is_some() {
        older_page_turn_starts(&records.records, before_id)
    } else {
        HashMap::new()
    };
    let window = build_turn_window_from_rollout_records(records, usize::MAX);
    let turns = window.turns;
    let Some(before) = turns
        .iter()
        .position(|turn| turn.get("id").and_then(Value::as_str) == Some(before_id))
    else {
        return Ok(json!({
            "turns": [], "loadedTurns": 0, "totalTurns": turns.len(), "remainingTurns": 0
        }));
    };
    let start = before.saturating_sub(limit);
    let page = turns[start..before]
        .iter()
        .enumerate()
        .map(|(offset, turn)| {
            summarize_session_turn_for_detail_payload(
                turn,
                start + offset,
                SessionTurnDetailMode::Collapsed,
            )
        })
        .collect::<Vec<_>>();

    if stable
        && let Some(revision) = revision
        && older_turn_revision(path).as_ref() == Some(&revision)
        && let Some(entry) =
            CachedOlderTurns::from_turns(path, revision, &turns, before, before_id, starts)
        && let Ok(mut entries) = OLDER_TURNS.lock()
    {
        entries.retain(|old| old.path != path);
        entries.push_front(Arc::new(entry));
        entries.truncate(OLDER_TURN_CACHE_SESSIONS);
    }
    Ok(older_turns_page_payload(page, before, turns.len()))
}

#[cfg(all(test, unix))]
#[test]
fn expanding_a_paged_turn_keeps_earlier_duplicate_starts_and_late_output() {
    let path = std::env::temp_dir().join(format!("page-starts-{}.jsonl", uuid::Uuid::new_v4()));
    let event = |kind: &str, id: &str| json!({"type":"event_msg", "payload":{"type":kind, "turn_id":id, "last_agent_message":"done"}});
    let mut rows = vec![
        event("task_started", "first"),
        event("task_complete", "first"),
        event("task_started", "target"),
        json!({"type":"event_msg","payload":{"type":"exec_command_begin","call_id":"cmd","command":["pwd"]}}),
        event("task_complete", "target"),
    ];
    let first_offset = (rows[0].to_string().len() + rows[1].to_string().len() + 2) as u64;
    for index in 0..OLDER_TURN_CACHE_TURNS {
        let id = format!("turn-{index}");
        rows.extend([event("task_started", &id), event("task_complete", &id)]);
    }
    rows.extend([
        event("task_started", "target"),
        event("task_complete", "target"),
        event("task_started", "cursor"),
        event("task_complete", "cursor"),
        json!({"type":"event_msg","payload":{"type":"exec_command_end","turn_id":"target","call_id":"cmd","aggregated_output":"late output","exit_code":0}}),
    ]);
    fs::write(
        &path,
        rows.iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
    let read = || {
        let records = rollout_tail_records_with_filter(
            &path,
            1,
            32,
            u64::MAX,
            Some("target"),
            parse_rollout_detail_record,
            RolloutTailPurpose::ExpandedTurn,
        )
        .unwrap();
        build_turn_window_from_rollout_records(records, usize::MAX)
            .turns
            .into_iter()
            .find(|turn| turn["id"] == "target")
            .unwrap()
    };
    let expected = read();
    assert!(expected.to_string().contains("late output"));
    local_older_turns_page(&path, "cursor", 20).unwrap();
    let revision = older_turn_revision(&path).unwrap();
    let hints = cached_older_turns(&path, &revision).unwrap();
    assert_eq!(hints.starts["target"], first_offset);
    assert!(!hints.starts.contains_key("first"));
    assert_eq!(read(), expected);
    fs::write(&path, b"").unwrap();
    assert!(cached_older_turns(&path, &older_turn_revision(&path).unwrap()).is_none());
    fs::remove_file(path).unwrap();
}

#[cfg(all(test, unix))]
#[test]
fn older_turn_cache_respects_page_bounds_and_duplicate_cursors() {
    let path = std::env::temp_dir().join(format!("older-turns-{}.jsonl", uuid::Uuid::new_v4()));
    fs::write(&path, b"").unwrap();
    let turns = vec![
        json!({"id": "duplicate", "items": []}),
        json!({"id": "large", "items": [{"type":"userMessage","text": "x".repeat(OLDER_TURN_CACHE_BYTES_PER_SESSION)}]}),
        json!({"id": "first-cached", "items": [
            {"type":"agentMessage","phase":"commentary","text":"x".repeat(64 * 1024)},
            {"type":"agentMessage","phase":"final_answer","text":"done"}
        ]}),
        json!({"id": "duplicate", "items": []}),
        json!({"id": "anchor", "items": []}),
    ];
    let cache = CachedOlderTurns::from_turns(
        &path,
        older_turn_revision(&path).unwrap(),
        &turns,
        4,
        "anchor",
        HashMap::new(),
    )
    .unwrap();
    let hit = cache.page("anchor", 2).unwrap();
    assert_eq!(hit["turns"][0]["id"], "first-cached");
    assert_eq!(hit["turns"][0]["items"].as_array().unwrap().len(), 1);
    assert_eq!(hit["turns"][0]["items"][0]["text"], "done");
    assert_eq!(hit["turns"][0]["hiddenItemCount"], 1);
    assert_eq!(hit["turns"][1]["id"], "duplicate");
    assert_eq!(hit["loadedTurns"], 4);
    assert_eq!(hit["remainingTurns"], 2);
    assert_eq!(hit["totalTurns"], 5);
    assert!(cache.page("anchor", 3).is_none());
    assert!(cache.page("duplicate", 1).is_none());
    assert!(cache.bytes.len() < 1024);
    fs::remove_file(&path).unwrap();
}

#[cfg(all(test, unix))]
#[test]
fn older_turn_pages_follow_rollback_and_atomic_replacement() {
    let path = std::env::temp_dir().join(format!("older-turns-{}.jsonl", uuid::Uuid::new_v4()));
    let mut rows = Vec::new();
    for id in ["a", "b", "c", "d"] {
        rows.push(json!({"type":"event_msg", "payload":{"type":"task_started", "turn_id":id}}));
        rows.push(json!({"type":"event_msg", "payload":{"type":"user_message", "message":id}}));
    }
    let encode = |rows: &[Value]| {
        rows.iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    };
    fs::write(&path, encode(&rows)).unwrap();
    let read = |id, limit| local_older_turns_page(&path, id, limit).unwrap();
    let first = read("d", 1);
    assert_eq!(first["turns"][0]["id"], "c");
    let next = read("c", 2);
    assert_eq!(next["turns"][0]["items"][0]["text"], "a");
    assert_eq!(next["turns"][1]["id"], "b");
    assert_eq!(next["remainingTurns"], 0);
    assert_eq!(next["totalTurns"], 4);
    let replaced = path.with_extension("replacement");
    rows[1]["payload"]["message"] = json!("A");
    fs::write(&replaced, encode(&rows)).unwrap();
    fs::rename(replaced, &path).unwrap();
    assert_eq!(read("c", 2)["turns"][0]["items"][0]["text"], "A");
    rows.push(json!({"type":"event_msg","payload":{"type":"thread_rolled_back","num_turns":2}}));
    fs::write(&path, encode(&rows)).unwrap();
    let missing = read("d", 1);
    assert_eq!(missing["turns"], json!([]));
    assert_eq!(missing["totalTurns"], 2);
    fs::remove_file(&path).unwrap();
}

pub(crate) async fn session_older_turns_payload(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    before_turn_id: &str,
    limit: u64,
) -> ApiResult<Value> {
    let window_size = limit.clamp(1, 200) as usize;
    if let Some(rollout_path) =
        find_rollout_path_by_session_id(state, profile_id, session_id).await?
    {
        let before_turn_id = before_turn_id.to_owned();
        return tokio::task::spawn_blocking(move || {
            local_older_turns_page(&rollout_path, &before_turn_id, window_size)
        })
        .await
        .map_err(|error| api_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?
        .map_err(|error| {
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to load the local session rollout: {error}"),
            )
        });
    }

    let thread = read_thread_payload(state, profile_id, session_id, true).await?;
    let turns = thread
        .get("turns")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let Some(before_index) = turns
        .iter()
        .position(|turn| turn.get("id").and_then(Value::as_str) == Some(before_turn_id))
    else {
        return Ok(json!({
            "turns": [],
            "loadedTurns": turns.len(),
            "totalTurns": turns.len(),
            "remainingTurns": 0
        }));
    };
    let start = before_index.saturating_sub(window_size);
    let visible_turns = turns[start..before_index]
        .iter()
        .enumerate()
        .map(|(visible_index, turn)| {
            summarize_session_turn_for_detail_payload(
                turn,
                start + visible_index,
                SessionTurnDetailMode::Collapsed,
            )
        })
        .collect::<Vec<_>>();
    Ok(older_turns_page_payload(
        visible_turns,
        before_index,
        turns.len(),
    ))
}

pub(crate) async fn session_rollback_targets_payload(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
) -> ApiResult<Value> {
    if let Some(rollout_path) =
        find_rollout_path_by_session_id(state, profile_id, session_id).await?
    {
        let turn_window = read_local_rollout_full_window(rollout_path).await?;
        return Ok(rollback_targets_from_turns(
            &turn_window.turns,
            turn_window.loaded_start,
            turn_window.known_total_turns,
            turn_window.truncated,
        ));
    }

    let thread = read_thread_payload(state, profile_id, session_id, true).await?;
    let turns = thread
        .get("turns")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    Ok(rollback_targets_from_turns(
        turns,
        0,
        Some(turns.len()),
        false,
    ))
}

fn requested_item_index(turn: &Value, turn_id: &str, item_id: &str) -> Option<usize> {
    turn.get("items")?
        .as_array()?
        .iter()
        .enumerate()
        .find_map(|(index, item)| {
            let matches = match item
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.trim().is_empty())
            {
                Some(id) => id == item_id,
                None => item_id == format!("{turn_id}:item:{index}"),
            };
            matches.then_some(index)
        })
}

async fn session_raw_turn_payload(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    turn_id: &str,
    required_item_id: Option<&str>,
) -> ApiResult<Value> {
    if let Some(rollout_path) =
        find_rollout_path_by_session_id(state, profile_id, session_id).await?
    {
        let requested = turn_id.to_owned();
        let item_id = required_item_id.map(str::to_owned);
        let turn = tokio::task::spawn_blocking(move || {
            let records = rollout_tail_records_with_filter(
                &rollout_path,
                1,
                SESSION_COMPLETION_ROLLOUT_TAIL_INITIAL_BYTES,
                u64::MAX,
                Some(&requested),
                |line| parse_requested_rollout_record(line, item_id.as_deref()),
                RolloutTailPurpose::ExpandedTurn,
            )?;
            Ok::<_, String>(
                build_turn_window_from_rollout_records(records, usize::MAX)
                    .turns
                    .into_iter()
                    .find(|turn| turn.get("id").and_then(Value::as_str) == Some(&requested)),
            )
        })
        .await
        .map_err(|error| api_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?
        .map_err(|error| api_error(StatusCode::INTERNAL_SERVER_ERROR, error))?;
        if let Some(turn) = turn.filter(|turn| {
            required_item_id.is_none_or(|id| requested_item_index(turn, turn_id, id).is_some())
        }) {
            return Ok(turn);
        }
    }

    let mut thread = read_thread_payload(state, profile_id, session_id, true).await?;
    take_thread_turns(&mut thread)
        .into_iter()
        .find(|turn| turn.get("id").and_then(Value::as_str) == Some(turn_id))
        .ok_or_else(|| api_error(StatusCode::NOT_FOUND, "Turn not found."))
}

pub(crate) async fn session_turn_payload(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    turn_id: &str,
) -> ApiResult<Value> {
    let turn = session_raw_turn_payload(state, profile_id, session_id, turn_id, None).await?;
    let mut payload = json!({});
    payload["turn"] =
        summarize_session_turn_for_detail_payload(&turn, 0, SessionTurnDetailMode::Expanded);
    Ok(payload)
}

pub(crate) async fn session_latest_completed_turn_payload(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    expected_turn_id: Option<&str>,
    after_turn_id: Option<&str>,
    known_completion_version: Option<&str>,
) -> ApiResult<Value> {
    let expected_turn_id = expected_turn_id
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let after_turn_id = after_turn_id
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let Some((thread, turn_window)) =
        read_local_session_completion_source(state, profile_id, session_id, expected_turn_id)
            .await?
    else {
        return Ok(json!({
            "sessionId": session_id,
            "profileId": profile_id,
            "targetTurnId": expected_turn_id,
            "afterTurnId": after_turn_id,
            "threadStatus": "unknown",
            "threadUpdatedAt": Value::Null,
            "turn": Value::Null,
            "turnId": Value::Null,
            "turnPosition": Value::Null,
            "completionVersion": Value::Null,
            "settled": false,
            "expectedTurnReady": false,
            "sourceStable": false,
            "notModified": false,
            "retryAfterMs": 750,
            "rolloutRevision": Value::Null
        }));
    };

    let raw_turn_index = expected_turn_id
        .and_then(|expected_turn_id| {
            turn_window
                .turns
                .iter()
                .position(|turn| turn.get("id").and_then(Value::as_str) == Some(expected_turn_id))
        })
        .or_else(|| {
            expected_turn_id
                .is_none()
                .then(|| turn_window.turns.len().checked_sub(1))
                .flatten()
        });
    let raw_turn = raw_turn_index.and_then(|index| turn_window.turns.get(index));
    let turn_id = raw_turn
        .and_then(|turn| turn.get("id"))
        .and_then(Value::as_str);
    let turn_status = raw_turn
        .and_then(|turn| turn.get("status"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let turn_is_terminal = !matches!(
        turn_status,
        "" | "inProgress" | "running" | "active" | "pending" | "starting"
    );
    let turn_has_terminal_content = raw_turn.is_some_and(|turn| {
        session_turn_has_visible_agent_output(turn)
            || turn.get("error").is_some_and(|error| !error.is_null())
    });
    let completion_record_observed = raw_turn
        .and_then(|turn| turn.get("completionRecordOffset"))
        .and_then(Value::as_u64)
        .is_some();
    let expected_turn_matches = expected_turn_id.is_none_or(|expected| turn_id == Some(expected));
    let completion_advanced = after_turn_id.is_none_or(|loaded_turn_id| {
        turn_id.is_some_and(|candidate_turn_id| candidate_turn_id != loaded_turn_id)
    });
    let source_stable = !turn_window.trailing_incomplete && !turn_window.changed_during_read;
    let thread_updated_at = thread.get("updatedAt").and_then(Value::as_u64);
    let turn_completed_at = raw_turn
        .and_then(|turn| turn.get("completedAt"))
        .and_then(Value::as_u64);
    let settled = expected_turn_matches
        && completion_record_observed
        && turn_is_terminal
        && turn_has_terminal_content
        && source_stable;
    let expected_turn_ready = settled && expected_turn_matches && completion_advanced;
    let mut summarized_turn = settled.then(|| {
        summarize_completed_turn_tail_payload(
            raw_turn.expect("a settled completion must have a turn"),
            turn_window
                .loaded_start
                .saturating_add(raw_turn_index.unwrap_or_default()),
        )
    });
    // Build lineage from the original reply, but version the displayed text.
    // A translation arriving after turn/completed must invalidate the cached tail.
    if let Some(turn) = summarized_turn.as_mut()
        && turn["items"]
            .as_array()
            .is_some_and(|items| items.iter().any(is_reply_candidate))
        && let Err(error) = apply_language_bridge_translations_to_turns(
            state,
            profile_id,
            session_id,
            std::slice::from_mut(turn),
        )
        .await
    {
        tracing::warn!(profile_id, session_id, error = %error.message,
            "failed to apply language bridge translations to completion tail");
    }
    let completion_version = summarized_turn.as_ref().map(payload_cache_version);
    let not_modified = expected_turn_ready
        && completion_version.as_deref().is_some_and(|version| {
            known_completion_version
                .map(str::trim)
                .is_some_and(|known| !known.is_empty() && known == version)
        });
    let metadata_status = normalized_thread_status(thread.get("status"));
    let completion_targets_current_tail =
        raw_turn_index.is_some_and(|index| index.saturating_add(1) == turn_window.turns.len());
    let resolved_thread_status = if settled
        && completion_targets_current_tail
        && metadata_status.as_deref().is_none_or(|status| {
            is_live_thread_status(status) || matches!(status, "notLoaded" | "unknown")
        }) {
        turn_status
    } else {
        metadata_status.as_deref().unwrap_or(if turn_is_terminal {
            "completed"
        } else {
            "running"
        })
    };
    let resolved_updated_at = thread_updated_at.into_iter().chain(turn_completed_at).max();

    Ok(json!({
        "sessionId": session_id,
        "profileId": profile_id,
        "targetTurnId": expected_turn_id,
        "afterTurnId": after_turn_id,
        "threadStatus": resolved_thread_status,
        "threadUpdatedAt": resolved_updated_at,
        "turn": if not_modified || !expected_turn_ready { Value::Null } else { summarized_turn.unwrap_or(Value::Null) },
        "turnId": turn_id,
        "turnPosition": (!turn_window.truncated)
            .then(|| raw_turn_index.map(|index| turn_window.loaded_start.saturating_add(index)))
            .flatten(),
        "completionVersion": completion_version,
        "settled": settled,
        "expectedTurnReady": expected_turn_ready,
        "sourceStable": source_stable,
        "notModified": not_modified,
        "retryAfterMs": if turn_window.changed_during_read || turn_window.trailing_incomplete {
            300
        } else {
            750
        },
        "rolloutRevision": {
            "size": turn_window.file_size,
            "modifiedAt": turn_window.modified_at_ms
        }
    }))
}

pub(crate) async fn session_item_detail_payload(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    turn_id: &str,
    item_id: &str,
) -> ApiResult<Value> {
    let turn =
        session_raw_turn_payload(state, profile_id, session_id, turn_id, Some(item_id)).await?;
    loaded_item_payload(turn, turn_id, item_id)
}

fn loaded_item_payload(mut turn: Value, turn_id: &str, item_id: &str) -> ApiResult<Value> {
    let index = requested_item_index(&turn, turn_id, item_id)
        .ok_or_else(|| api_error(StatusCode::NOT_FOUND, "Transcript item detail not found."))?;
    let mut item = turn["items"][index].take();
    normalize_item_in_place(&mut item, turn_id, index);
    item["detailState"] = json!("loaded");
    let mut payload = json!({});
    payload["item"] = item;
    Ok(payload)
}

#[test]
fn loaded_item_keeps_original_body_and_generated_id() {
    let turn = json!({"items":[null, {
        "type":"command_execution", "aggregatedOutput":"z".repeat(256 * 1024)
    }]});
    let body = turn["items"][1]["aggregatedOutput"]
        .as_str()
        .unwrap()
        .as_ptr();
    let loaded = loaded_item_payload(turn, "test", "test:item:1").unwrap();
    assert_eq!(loaded["item"]["id"], "test:item:1");
    assert_eq!(loaded["item"]["type"], "commandExecution");
    assert_eq!(loaded["item"]["detailState"], "loaded");
    assert_eq!(
        loaded["item"]["aggregatedOutput"]
            .as_str()
            .unwrap()
            .as_ptr(),
        body
    );
    assert!(loaded_item_payload(json!({"items":[]}), "test", "missing").is_err());
}

pub(crate) async fn search_session_turns_payload(
    state: &AppState,
    profile_id: &str,
    session_id: &str,
    query: &str,
    cursor: Option<&str>,
    limit: u64,
) -> ApiResult<Value> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return Ok(json!({
            "matches": [],
            "nextCursor": Value::Null,
            "totalMatches": 0
        }));
    }

    let thread = read_thread_payload(state, profile_id, session_id, true).await?;
    Ok(search_thread_items(&thread, &needle, cursor, limit))
}

fn search_thread_items(thread: &Value, needle: &str, cursor: Option<&str>, limit: u64) -> Value {
    let window_size = limit.clamp(1, 200) as usize;
    let start = cursor
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    let mut total = 0usize;
    let mut matches = Vec::with_capacity(window_size);
    for (turn_index, turn) in thread["turns"].as_array().into_iter().flatten().enumerate() {
        let started_at = turn.get("startedAt").and_then(Value::as_i64);
        for item in turn["items"].as_array().into_iter().flatten() {
            // Compact JSON escapes newlines, including those in command output.
            let serialized = serde_json::to_string(item).unwrap_or_default();
            let normalized = if serialized.contains("\\n") {
                serialized.replace("\\n", " ")
            } else {
                serialized
            };
            let Some(match_index) = normalized.to_lowercase().find(needle) else {
                continue;
            };
            total += 1;
            // Count every matching item, but only build the requested page.
            if total <= start || matches.len() == window_size {
                continue;
            }
            matches.push(json!({
                "turnId": turn["id"],
                "turnIndex": turn_index,
                "itemId": item["id"],
                "itemType": item["type"],
                "preview": turn_search_preview(&normalized, match_index..match_index + needle.len()),
                "startedAt": started_at,
                "requiresFullTurn": false,
                "requiresItemDetail": false
            }));
        }
    }
    let end = start.saturating_add(matches.len());
    let mut page = json!({
        "nextCursor": (end < total).then(|| end.to_string()),
        "totalMatches": total
    });
    page["matches"] = Value::Array(matches);
    page
}

fn turn_search_preview(text: &str, lower_match: std::ops::Range<usize>) -> String {
    // A lowercase character can have a different UTF-8 width or expand into
    // multiple characters (e.g. İ). Map the hit back to the original text.
    let (start, end) = if text.get(..lower_match.end).is_some_and(str::is_ascii) {
        (lower_match.start, lower_match.end)
    } else {
        let mut lower_offset = 0;
        let mut start = 0;
        let mut end = text.len();
        for (offset, ch) in text.char_indices() {
            if lower_offset <= lower_match.start {
                start = offset;
            }
            lower_offset += ch.to_lowercase().map(char::len_utf8).sum::<usize>();
            if lower_offset >= lower_match.end {
                end = offset + ch.len_utf8();
                break;
            }
        }
        (start, end)
    };
    const CONTEXT: usize = 54;
    let left = text[..start]
        .char_indices()
        .rev()
        .nth(CONTEXT - 1)
        .map_or(0, |(index, _)| index);
    let right = text[end..]
        .char_indices()
        .nth(CONTEXT)
        .map_or(text.len(), |(index, _)| end + index);
    format!(
        "{}{}{}",
        if left > 0 { "..." } else { "" },
        text[left..right].trim(),
        if right < text.len() { "..." } else { "" }
    )
}

#[cfg(test)]
#[test]
fn turn_search_counts_each_item_once_and_returns_only_the_requested_page() {
    let thread = json!({"turns":[
        {"id":"a", "items":[
            {"id":"first", "type":"agentMessage", "text":"Case match, CASE MATCH"},
            {"id":"other", "type":"agentMessage", "text":"unrelated"}
        ]},
        {"id":"b", "startedAt":42, "items":[
            {"id":"second", "type":"commandExecution", "aggregatedOutput":"Case\nMATCH"},
            {"id":"third", "type":"agentMessage", "text":"case match"}
        ]}
    ]});
    let first = search_thread_items(&thread, "case match", Some("invalid"), 0);
    assert_eq!(first["totalMatches"], 3);
    assert_eq!(first["matches"][0]["itemId"], "first");
    assert_eq!(first["nextCursor"], "1");
    let page = search_thread_items(&thread, "case match", Some("1"), 2);
    assert_eq!(page["totalMatches"], 3);
    assert!(page["nextCursor"].is_null());
    let hits = page["matches"].as_array().unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0]["turnId"], "b");
    assert_eq!(hits[0]["turnIndex"], 1);
    assert_eq!(hits[0]["startedAt"], 42);
    assert_eq!(hits[0]["itemId"], "second");
    assert!(hits[0]["preview"].as_str().unwrap().contains("Case MATCH"));
    assert_eq!(hits[1]["itemId"], "third");
    let past_end = search_thread_items(&thread, "case match", Some(&usize::MAX.to_string()), 500);
    assert_eq!(
        past_end,
        json!({"matches":[],"totalMatches":3,"nextCursor":null})
    );
}

#[test]
fn turn_search_preview_keeps_original_unicode_context_after_case_expansion() {
    let body = format!("{}결과Ĳ{}", "İ".repeat(4096), "📎".repeat(60));
    let thread = json!({"turns":[{"items":[{"text":body}]}]});
    let page = search_thread_items(&thread, "결과ĳ", None, 1);
    assert_eq!(
        page["matches"][0]["preview"],
        format!("...{}결과Ĳ{}...", "İ".repeat(54), "📎".repeat(54))
    );
    assert_eq!(turn_search_preview("short", 0..5), "short");
    assert_eq!(turn_search_preview("İ", 1..3), "İ");
}

#[test]
fn rollout_index_reuses_removed_ids_and_preserves_record_order() {
    let events = [
        json!({"type": "task_started", "turn_id": "a"}),
        json!({"type": "user_message", "message": "first"}),
        json!({"type": "task_started", "turn_id": "b"}),
        json!({"type": "user_message", "message": "discarded"}),
        json!({"type": "thread_rolled_back", "num_turns": 1}),
        json!({"type": "task_started", "turn_id": "c"}),
        json!({"type": "user_message", "message": "second"}),
        json!({"type": "task_started", "turn_id": "b"}),
        json!({"type": "task_complete", "turn_id": "a", "last_agent_message": "late"}),
        json!({"type": "agent_message", "turn_id": "c", "phase":"final_answer", "message": "C finished"}),
        json!({"type": "user_message", "message": "third"}),
    ];
    let records = events
        .into_iter()
        .enumerate()
        .map(|(offset, payload)| RolloutRecord {
            value: json!({"type": "event_msg", "payload": payload}),
            absolute_offset: offset as u64,
        })
        .collect();
    let window = build_turn_window_from_rollout_records(
        RolloutRecordWindow {
            records,
            truncated: false,
            corruption_detected: false,
            trailing_incomplete: false,
            changed_during_read: false,
            file_size: 0,
            modified_at_ms: None,
        },
        2,
    );
    assert_eq!(window.loaded_start, 1);
    assert_eq!(window.known_total_turns, Some(3));
    assert_eq!(window.turns.len(), 2);
    assert_eq!(window.turns[0]["id"], "c");
    assert_eq!(window.turns[0]["items"][0]["text"], "second");
    assert_eq!(window.turns[0]["items"][1]["text"], "C finished");
    assert_eq!(window.turns[1]["id"], "b");
    assert_eq!(window.turns[1]["items"].as_array().unwrap().len(), 1);
    assert_eq!(window.turns[1]["items"][0]["text"], "third");
}

#[test]
fn rollout_item_index_preserves_order_late_results_and_rollback() {
    let mut records = Vec::new();
    let mut add = |kind, payload| {
        records.push(RolloutRecord {
            absolute_offset: records.len() as u64,
            value: json!({"type": kind, "payload": payload}),
        });
    };
    let start = |turn| json!({"type":"task_started","turn_id":turn});
    let command = |id| json!({"type":"function_call","call_id":id,"name":"exec_command","arguments":{"cmd":"pwd"}});
    let output = |id, text| json!({"type":"function_call_output","call_id":id,"output":text});
    add("event_msg", start("first"));
    for id in 0..32 {
        add("response_item", command(format!("call-{id}")));
    }
    add("response_item", command("call-0".into()));
    add("event_msg", start("discarded"));
    add("response_item", output("call-0", "late"));
    for id in 0..32 {
        add("response_item", command(format!("discarded-{id}")));
    }
    add(
        "event_msg",
        json!({"type":"thread_rolled_back","num_turns":1}),
    );
    add("event_msg", start("discarded"));
    add("response_item", command("discarded-0".into()));
    add("response_item", output("discarded-0", "reused"));

    let window = build_turn_window_from_rollout_records(
        RolloutRecordWindow {
            records,
            truncated: false,
            corruption_detected: false,
            trailing_incomplete: false,
            changed_during_read: false,
            file_size: 0,
            modified_at_ms: None,
        },
        2,
    );
    let first = window.turns[0]["items"].as_array().unwrap();
    assert_eq!(first.len(), 32);
    assert_eq!(first[0]["id"], "call-0");
    assert_eq!(first[0]["result"], "late");
    assert_eq!(first[31]["id"], "call-31");
    let second = window.turns[1]["items"].as_array().unwrap();
    assert_eq!(second.len(), 1);
    assert_eq!(second[0]["id"], "discarded-0");
    assert_eq!(second[0]["result"], "reused");
}

#[test]
fn compact_reasoning_counts_only_records_with_visible_text() {
    let mut record = json!({"type":"response_item","payload":{
        "type":"reasoning","encrypted_content":"x".repeat(32768),"content":null,"summary":[]
    }});
    assert!(
        parse_rollout_summary_record(&record.to_string())
            .unwrap()
            .is_none()
    );
    record["payload"]["summary"] = json!([{"text":"reasoning summary"}]);
    let compact = parse_rollout_summary_record(&record.to_string())
        .unwrap()
        .unwrap();
    assert_eq!(compact["type"], "summary_work");
    assert!(compact.to_string().len() < 150);
    record["payload"]["summary"] = json!([]);
    record["payload"]["content"] = json!("some reasoning");
    assert!(
        parse_rollout_summary_record(&record.to_string())
            .unwrap()
            .is_some()
    );
}

#[test]
fn compact_rollout_recovers_user_and_final_across_a_jumbo_tool_record() {
    let path = std::env::temp_dir().join(format!("compact-turn-{}.jsonl", uuid::Uuid::new_v4()));
    let command = json!({"type":"response_item","payload":{"type":"function_call","name":"exec_command","call_id":"one","arguments":"x".repeat(4096)}});
    let compact_command = parse_rollout_summary_record(&command.to_string())
        .unwrap()
        .unwrap();
    assert!(compact_command.to_string().len() < 150);
    let rows = [
        json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"A"}}),
        json!({"type":"event_msg","payload":{"type":"user_message","message":"question"}}),
        command,
        json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"one","output":"y".repeat(4096)}}),
        json!({"type":"event_msg","payload":{"type":"agent_message","phase":"commentary","message":"answer"}}),
        json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"B"}}),
        json!({"type":"event_msg","payload":{"type":"exec_command_end","turn_id":"A","call_id":"one"}}),
        json!({"type":"event_msg","payload":{"type":"task_complete","turn_id":"A","last_agent_message":"answer"}}),
        json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"one","output":"z".repeat(4096)}}),
        json!({"type":"event_msg","payload":{"type":"user_message","message":"follow-up"}}),
    ];
    fs::write(
        &path,
        rows.iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
    let records = rollout_tail_records(&path, 2, 512, SessionTurnDetailMode::Collapsed).unwrap();
    fs::remove_file(path).unwrap();
    let window = build_turn_window_from_rollout_records(records, 2);
    let first = summarize_session_turn_for_detail_payload(
        &window.turns[0],
        0,
        SessionTurnDetailMode::Collapsed,
    );
    assert_eq!(first["id"], "A");
    assert_eq!(first["hiddenItemCount"], 1);
    assert_eq!(first["items"][0]["text"], "question");
    assert_eq!(first["items"][1]["text"], "answer");
    assert_eq!(first["items"][1]["phase"], "final_answer");
    assert_eq!(window.turns[1]["items"][0]["text"], "follow-up");
}

#[test]
fn async_questions_survive_live_compaction_and_native_reply_reconciliation() {
    let mut turn = json!({"id":"t","status":"inProgress","items":[
        {"type":"agentMessage","id":"t:agent:10","phase":"final_answer","delivery":"async","text":"Same"},
        {"type":"agent_message","id":"q","text":"","questions":[{"title":"Choose","options":["A","B"]}]},
        {"type":"agentMessage","text":"","questions":null},
        {"type":"commandExecution","id":"hidden"}
    ]});
    let items = turn["items"].as_array().unwrap();
    assert_eq!(final_agent_index(&turn, "completed", items), None);
    let compact =
        summarize_session_turn_for_detail_payload(&turn, 0, SessionTurnDetailMode::Collapsed);
    assert_eq!(compact["items"].as_array().unwrap().len(), 2);
    assert_eq!(compact["items"][1]["questions"][0]["title"], "Choose");
    assert_eq!(compact["hiddenItemCount"], 1);

    let native = json!({"id":"t","status":"completed","items":[
        {"type":"agentMessage","id":"answer","phase":"final_answer","text":"Same"},
        {"type":"agentMessage","id":"call","phase":"final_answer","delivery":"async","text":"Same"},
        {"type":"agentMessage","id":"follow-up","phase":"final_answer","delivery":"async","text":"New"}
    ]});
    restore_native_dialogue(&mut turn, &native);
    let tail = summarize_completed_turn_tail_payload(&turn, 0);
    let items = tail["items"].as_array().unwrap();
    assert_eq!(items.len(), 4);
    assert_eq!(items[0]["id"], "call");
    assert_eq!(items[0]["asyncReplayId"], "t:agent:10");
    assert_eq!(items[2]["id"], "follow-up");
    assert_eq!(items[3]["id"], "answer");
    assert!(
        items[..3]
            .iter()
            .all(|item| item["completionLineage"].is_null())
    );
    assert!(items[3]["completionLineage"].is_string());
}

#[test]
fn repeated_async_events_reuse_the_turn_index_and_pair_in_arrival_order() {
    let mut turns = Vec::new();
    let mut index = RolloutTurnIndex::default();
    let t = index.ensure(&mut turns, Some("t"), None);
    let event = json!({"type":"agentMessage","delivery":"async","questions":[{"title":"Again?"}]});
    for i in 0..2_000 {
        index.push_async_message(&mut turns, t, event.clone(), i);
    }
    for i in 0..2_000 {
        let mut call = event.clone();
        call["id"] = json!(format!("call-{i}"));
        index.push_async_message(&mut turns, t, call, i);
    }
    let items = turns[t]["items"].as_array().unwrap();
    assert_eq!(items.len(), 2_000);
    assert!(index.pending_async[&t].is_empty());
    let lookup = index.item_indices[t].as_ref().unwrap();
    assert_eq!(lookup.indexed_len, 2_000);
    assert_eq!(lookup.by_id.len(), 2_000);
    for (i, item) in items.iter().enumerate() {
        let id = format!("call-{i}");
        assert_eq!(item["id"], id);
        assert_eq!(item["asyncReplayId"], format!("t:agent:{i}"));
        assert_eq!(lookup.by_id[&id], i);
    }
}

#[test]
fn async_rollout_keeps_call_ids_and_pairs_only_matching_events_in_all_views() {
    fn parse_requested(line: &str) -> serde_json::Result<Option<Value>> {
        parse_requested_rollout_record(line, None)
    }
    let start = json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"t"}});
    let questions = json!([{"title":"Which?","options":["A","B"]},{"title":"Why?"}]);
    let call = |id, name, args: Value| {
        json!({"type":"response_item","payload":{
            "type":"function_call","namespace":"message_user","name":name,
            "call_id":id,"arguments":args.to_string()
        }})
    };
    let ask = call(
        "ask",
        "request_user_input_async",
        json!({"questions":questions}),
    );
    let repeat = call(
        "repeat",
        "send_user_message_async",
        json!({"questions":questions}),
    );
    let send = call(
        "send",
        "send_message_to_user_async",
        json!({"message":" Same "}),
    );
    let output = json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"ask","output":"tool result"}});
    let question = json!({"type":"event_msg","payload":{
        "type":"agent_message","phase":"final_answer","delivery":"async","message":"Which?\n- A\n- B\n\nWhy?",
        "questions":[{"title":"Which?","options":["A","B"]},{"title":"Why?","options":null}]
    }});
    let notice = json!({"type":"event_msg","payload":{
        "type":"agent_message","phase":"final_answer","delivery":"async","message":"Same"
    }});
    let complete = json!({"type":"event_msg","payload":{"type":"task_complete","turn_id":"t","last_agent_message":"Same"}});
    for rows in [
        vec![&start, &ask, &repeat, &send, &output, &complete],
        vec![
            &start, &question, &ask, &output, &repeat, &question, &notice, &send, &complete,
        ],
        vec![
            &start, &ask, &repeat, &question, &question, &output, &complete, &send, &notice,
        ],
    ] {
        for parse in [
            parse_rollout_summary_record,
            parse_rollout_detail_record,
            parse_requested,
        ] {
            let mut parsed = ParsedRolloutLines::default();
            for (index, row) in rows.iter().enumerate() {
                parsed.push(row.to_string().as_bytes(), index as u64, parse);
            }
            let window = build_turn_window_from_rollout_records(
                RolloutRecordWindow {
                    records: parsed.records,
                    truncated: false,
                    corruption_detected: false,
                    trailing_incomplete: false,
                    changed_during_read: false,
                    file_size: 0,
                    modified_at_ms: None,
                },
                1,
            );
            let turn = &window.turns[0];
            assert_eq!(turn["items"].as_array().unwrap().len(), 4);
            let tail = summarize_completed_turn_tail_payload(turn, 0);
            assert_eq!(tail["hiddenItemCount"], 0);
            let items = tail["items"].as_array().unwrap();
            assert_eq!(items.len(), 4);
            assert_eq!(items[0]["id"], "ask");
            assert_eq!(items[1]["id"], "repeat");
            assert_eq!(items[0]["text"], question["payload"]["message"]);
            assert_eq!(items[0]["questions"][0]["options"], json!(["A", "B"]));
            assert!(items[0]["result"].is_null());
            let notice = items.iter().find(|item| item["id"] == "send").unwrap();
            assert_eq!(notice["text"], "Same");
            assert_eq!(notice["delivery"], "async");
            assert!(notice["completionLineage"].is_null());
            let final_index = final_agent_index(&tail, "completed", items).unwrap();
            assert_eq!(items[final_index]["text"], "Same");
            assert!(items[final_index]["completionLineage"].is_string());
        }
    }
}

#[test]
fn async_tools_require_a_known_name_and_structured_arguments() {
    let mut payload = json!({"name":"request_user_input","call_id":"q","arguments":{"questions":[{"title":"Title"}]}});
    assert!(async_message_from_rollout_call(&payload).is_none());
    payload["name"] = json!("request_user_input_async");
    for questions in [
        json!([]),
        json!([{"title":" "}]),
        json!([{"title":"Title","options":[]}]),
        json!([{"title":"Title","options":[" "]}]),
        json!([{"title":"Title","options":[{"label":"A","description":"RPC option"}]}]),
    ] {
        payload["arguments"]["questions"] = questions;
        assert!(async_message_from_rollout_call(&payload).is_none());
    }
    payload["arguments"]["questions"] = json!([{"title":" Title ","options":[" A "]}]);
    assert_eq!(
        async_message_from_rollout_call(&payload).unwrap()["text"],
        " Title \n-  A "
    );
    payload["arguments"] = json!("not valid json");
    assert!(async_message_from_rollout_call(&payload).is_none());
}

#[test]
fn rollout_final_response_survives_compact_and_expanded_replay_without_duplicate_work() {
    fn parse_requested(line: &str) -> serde_json::Result<Option<Value>> {
        parse_requested_rollout_record(line, None)
    }
    let response = json!({"type":"response_item","payload":{"type":"message","id":"model-item","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":"Final "},{"type":"output_text","text":"answer"}]}});
    let agent = json!({"type":"event_msg","payload":{"type":"agent_message","message":"Final answer","memory_citation":{"entries":[]}}});
    let complete = json!({"type":"event_msg","payload":{"type":"task_complete","turn_id":"t","last_agent_message":"Final answer"}});
    let silent_complete = json!({"type":"event_msg","payload":{"type":"task_complete","turn_id":"t","last_agent_message":null}});
    let start = json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"t"}});
    let work = json!({"type":"event_msg","payload":{"type":"agent_message","message":"Still working","phase":"commentary"}});
    let repeated = json!({"type":"event_msg","payload":{"type":"agent_message","message":"Final answer","phase":"commentary"}});
    for tail in [
        vec![&work, &response], // Explicit model final is already visible before turn/completed.
        vec![&work, &response, &silent_complete],
        vec![&work, &agent, &response, &complete],
        vec![&work, &response, &complete, &agent],
        vec![&work, &complete, &agent, &response],
        vec![&repeated, &response, &agent],
        vec![&response, &repeated, &agent],
        vec![&response, &repeated, &complete],
        vec![&repeated, &response, &complete],
        vec![&repeated, &complete, &response],
    ] {
        let rows: Vec<_> = [&start]
            .into_iter()
            .chain(tail)
            .map(Value::to_string)
            .collect();
        for parse in [
            parse_rollout_summary_record,
            parse_rollout_detail_record,
            parse_requested,
        ] {
            let mut parsed = ParsedRolloutLines::default();
            for (index, row) in rows.iter().enumerate() {
                parsed.push(row.as_bytes(), index as u64, parse);
            }
            let window = build_turn_window_from_rollout_records(
                RolloutRecordWindow {
                    records: parsed.records,
                    truncated: false,
                    corruption_detected: false,
                    trailing_incomplete: false,
                    changed_during_read: false,
                    file_size: 0,
                    modified_at_ms: None,
                },
                1,
            );
            let expanded = &window.turns[0];
            assert_eq!(expanded["items"].as_array().unwrap().len(), 2);
            assert!(
                expanded["items"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|item| item["phase"] == "commentary")
            );
            let compact = summarize_session_turn_for_detail_payload(
                expanded,
                0,
                SessionTurnDetailMode::Collapsed,
            );
            assert_eq!(compact["hiddenItemCount"], 1);
            assert_eq!(compact["items"].as_array().unwrap().len(), 1);
            assert_eq!(compact["items"][0]["phase"], "final_answer");
            assert_eq!(compact["items"][0]["text"], "Final answer");
        }
    }
    for phase in [Value::Null, json!("commentary")] {
        let mut row = response.clone();
        row["payload"]["phase"] = phase;
        let line = row.to_string();
        assert!(parse_rollout_summary_record(&line).unwrap().is_none());
        assert!(
            parse_requested_rollout_record(&line, None)
                .unwrap()
                .is_none()
        );
    }
    let mut spoofed = response;
    spoofed["payload"]["role"] = json!("user");
    assert!(
        parse_rollout_detail_record(&spoofed.to_string())
            .unwrap()
            .is_none()
    );
}

#[test]
fn compact_rollout_replays_a_stopped_turn_without_reviving_it() {
    let events = [
        json!({"type":"task_started","turn_id":"stopped"}),
        json!({"type":"user_message","message":"first request"}),
        json!({"type":"turn_aborted","turn_id":"stopped","reason":"interrupted"}),
        json!({"type":"task_complete","turn_id":"stopped"}),
    ];
    let mut parsed = ParsedRolloutLines::default();
    for (index, event) in events.iter().enumerate() {
        let row = json!({"type":"event_msg","payload":event}).to_string();
        parsed.push(row.as_bytes(), index as u64, parse_rollout_summary_record);
    }
    assert_eq!(parsed.records.len(), 4);
    let window = build_turn_window_from_rollout_records(
        RolloutRecordWindow {
            records: parsed.records,
            truncated: false,
            corruption_detected: false,
            trailing_incomplete: false,
            changed_during_read: false,
            file_size: 0,
            modified_at_ms: None,
        },
        1,
    );
    assert_eq!(window.turns[0]["status"], "interrupted");
    assert!(window.turns[0]["error"].is_null());
    assert_eq!(active_turn_id_from_turns(&window.turns), None);
}

#[test]
fn compact_turn_prefers_explicit_final_and_defers_unphased_live_output() {
    let mut turn = json!({"id":"t","status":"inProgress","items":[
        {"type":"user_message","text":"first"},
        {"type":"assistant_message","phase":"commentary","text":"working"},
        {"type":"plan"},
        {"type":"assistant_message","text":"legacy"},
        {"type":"userMessage","text":"second"}
    ]});
    let summarize = |turn: &Value| {
        summarize_session_turn_for_detail_payload(turn, 0, SessionTurnDetailMode::Collapsed)
    };
    let live = summarize(&turn);
    assert_eq!(live["hiddenItemCount"], 3);
    assert_eq!(live["items"].as_array().unwrap().len(), 2);
    turn["status"] = json!("completed");
    let legacy = summarize(&turn);
    assert_eq!(legacy["items"][1]["text"], "legacy");
    turn["items"].as_array_mut().unwrap().insert(
        2,
        json!({"type":"assistantMessage","phase":"finalAnswer","text":"explicit"}),
    );
    let explicit = summarize(&turn);
    assert_eq!(explicit["items"][1]["text"], "explicit");
    assert_eq!(explicit["hiddenItemCount"], 3);
}

#[test]
fn compact_tail_pages_from_first_complete_turn_at_byte_limit() {
    let path = std::env::temp_dir().join(format!("compact-page-{}.jsonl", uuid::Uuid::new_v4()));
    let rows = [
        json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"older"}}),
        json!({"type":"response_item","payload":{"type":"function_call_output","output":"x".repeat(2048)}}),
        json!({"type":"event_msg","payload":{"type":"task_complete","turn_id":"older","last_agent_message":"earlier"}}),
        json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"recent"}}),
        json!({"type":"event_msg","payload":{"type":"user_message","message":"latest"}}),
    ];
    fs::write(
        &path,
        rows.iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
    let records = rollout_tail_records(&path, 20, 512, SessionTurnDetailMode::Collapsed).unwrap();
    fs::remove_file(path).unwrap();
    assert!(records.truncated);
    let window = build_turn_window_from_rollout_records(records, 20);
    assert_eq!(window.turns.len(), 1);
    assert_eq!(window.turns[0]["id"], "recent");
}

#[cfg(test)]
#[test]
fn turn_range_finds_an_escaped_start_before_a_reused_id() {
    let rows = [
        r#"{"type":"event_msg","payload":{"type":"task_\u0073tarted","turn_id":"a"}}"#,
        r#"{"type":"event_msg","payload":{"type":"task_complete","turn_id":"a"}}"#,
        r#"{"type":"event_msg","payload":{"type":"task_started","turn_id":"b"}}"#,
        r#"{"type":"event_msg","payload":{"type":"task_started","turn_id":"a"}}"#,
    ];
    let log = rows.join("\n");
    let located = requested_turn_range(log.as_bytes(), 0..log.len() as u64, false, "a")
        .unwrap()
        .unwrap();
    assert_eq!(located.bytes, 0..log.len() as u64);
}

#[cfg(test)]
#[test]
fn requested_turn_range_handles_late_results_and_rollbacks() {
    let event = |kind: &str, id: &str| {
        format!(
            "{}\n",
            json!({"type":"event_msg","payload":{"type":kind,"turn_id":id}})
        )
    };
    let before = event("task_started", "older");
    let wanted = event("task_started", "wanted")
        + "{\"type\":\"response_item\",\"payload\":{\"type\":\"function_call\",\"name\":\"exec_command\",\"call_id\":\"cmd\"}}\n"
        + &event("task_complete", "wanted");
    let log = format!("{before}{wanted}{}", event("task_started", "next"));
    let locate = |log: &str, from: usize| {
        requested_turn_range(
            &log.as_bytes()[from..],
            from as u64..log.len() as u64,
            from != 0,
            "wanted",
        )
        .unwrap()
        .map(|located| located.bytes)
    };
    let offset = before.len() as u64;
    assert_eq!(locate(&log, 0), Some(offset..offset + wanted.len() as u64));
    assert_eq!(locate(&log, 7), locate(&log, 0));
    assert_eq!(locate(&log, before.len() + 1), None);
    for late in [
        json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"cmd","output":"late"}}),
        json!({"type":"event_msg","payload":{"type":"thread_rolled_back","num_turns":2}}),
    ] {
        let log = format!("{log}{late}\n");
        assert_eq!(locate(&log, 0), Some(offset..log.len() as u64));
    }
}

#[test]
fn requested_turn_range_stops_reading_when_full_suffix_is_required() {
    let start = r#"{"type":"event_msg","payload":{"type":"task_started","turn_id":"t"}}"#;
    let before = "not-json\n";
    let tail = "x".repeat(256 * 1024);
    for trigger in [
        r#"{"type":"event_msg","payload":{"type":"thread_rolled_back","num_turns":1}}"#,
        r#"{"type":"event_msg","payload":{"type":"task_started","turn_id":"other"}}"#,
        "malformed",
    ] {
        let log = format!("{before}{start}\n{trigger}\n{tail}\n");
        let mut reader = std::io::Cursor::new(log.as_bytes());
        let range = requested_turn_range(&mut reader, 0..log.len() as u64, false, "t")
            .unwrap()
            .unwrap();
        assert_eq!(range.bytes, before.len() as u64..log.len() as u64);
        assert!(!range.independent_and_complete);
        assert!(reader.position() < log.len() as u64);
    }
}

#[cfg(test)]
#[test]
fn requested_item_decoding_skips_sibling_outputs_and_merges_commands() {
    let output = "large result ".repeat(8192);
    let result = json!({"content":[{"text":output}]});
    let rows = [
        json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"t"}}),
        json!({"type":"event_msg","payload":{"type":"exec_command_begin","call_id":"cmd","command":["pwd"],"cwd":"/work"}}),
        json!({"type":"event_msg","payload":{"type":"exec_command_end","call_id":"cmd","exit_code":7,"aggregated_output":output}}),
        json!({"type":"response_item","payload":{"type":"function_call","call_id":"two","name":"tool","arguments":"{}"}}),
        json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"two","output":result}}),
        json!({"type":"response_item","payload":{"type":"custom_tool_call","call_id":"three","name":"tool","input":"input"}}),
        json!({"type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"three","output":result}}),
    ];
    let read = |wanted: Option<&str>| {
        let records = rows
            .iter()
            .enumerate()
            .map(|(n, row)| RolloutRecord {
                absolute_offset: n as u64,
                value: parse_requested_rollout_record(&row.to_string(), wanted)
                    .unwrap()
                    .unwrap(),
            })
            .collect();
        build_turn_window_from_rollout_records(
            RolloutRecordWindow {
                records,
                truncated: false,
                corruption_detected: false,
                trailing_incomplete: false,
                changed_during_read: false,
                file_size: 0,
                modified_at_ms: None,
            },
            1,
        )
        .turns
        .pop()
        .unwrap()
    };
    let summary = read(None);
    assert_eq!(summary["items"][0]["command"], json!(["pwd"]));
    assert_eq!(summary["items"][0]["cwd"], "/work");
    assert_eq!(summary["items"][0]["exitCode"], 7);
    assert!(summary.to_string().len() < 4096);
    let cmd = read(Some("cmd"));
    assert_eq!(cmd["items"][0]["aggregatedOutput"], output);
    assert!(cmd["items"][1]["result"].is_null());
    for (id, index, sibling) in [("two", 1, 2), ("three", 2, 1)] {
        let turn = read(Some(id));
        assert_eq!(turn["items"][index]["result"], result);
        assert!(turn["items"][sibling]["result"].is_null());
        assert!(turn["items"][0]["aggregatedOutput"].is_null());
    }
}

#[cfg(test)]
#[test]
fn requested_turn_projects_mcp_bodies_and_opaque_model_records() {
    let body = "model or tool data".repeat(4096);
    let invocation = json!({"server":"tools","tool":"lookup","arguments":{"input":body}});
    let result = json!({"Ok":{"content":[{"text":body}]}});
    let event = |result: &Value| {
        json!({
            "type":"event_msg",
            "payload":{"type":"mcp_tool_call_end","call_id":"mcp","invocation":invocation,"result":result}
        })
        .to_string()
    };
    let parse = |row: &str, wanted: Option<&str>| {
        parse_requested_rollout_record(row, wanted)
            .unwrap()
            .unwrap()["payload"]
            .take()
    };
    let row = event(&result);
    let requested = parse(&row, Some("mcp"));
    assert_eq!(requested["result"], result);
    assert_eq!(requested["invocation"], invocation);
    for wanted in [None, Some("another-command")] {
        let sibling = parse(&row, wanted);
        assert!(sibling.get("result").is_none());
        assert_eq!(
            sibling["invocation"],
            json!({"server":"tools","tool":"lookup"})
        );
        let item = mcp_tool_call_item_from_rollout_payload(&sibling, "completed");
        assert_eq!(item["status"], "completed");
        for error in [Value::Null, json!({"message":"failed"})] {
            let failed = parse(&event(&json!({"Err":error})), wanted);
            let item = mcp_tool_call_item_from_rollout_payload(&failed, "completed");
            assert_eq!(item["status"], "failed");
            assert_eq!(item["error"], error);
        }
    }

    let model_row = |kind: &str| {
        json!({
            "type":"response_item",
            "payload":{"type":kind,"summary":[{"text":"summary"}],"encrypted_content":body}
        })
        .to_string()
    };
    let reasoning = parse(&model_row("reasoning"), None);
    assert_eq!(reasoning["summary"], json!([{"text":"summary"}]));
    assert!(reasoning.get("encrypted_content").is_none());
    let compaction = parse(&model_row("context_compaction"), None);
    assert_eq!(compaction.get("encrypted_content"), Some(&Value::Null));
    assert!(
        parse_requested_rollout_record(&model_row("message"), None)
            .unwrap()
            .is_none()
    );
}

#[cfg(all(unix, test))]
#[test]
fn requested_range_cache_reuses_only_unchanged_independent_turns() {
    use std::io::Write;

    let path = std::env::temp_dir().join(format!("turn-range-{}.jsonl", uuid::Uuid::new_v4()));
    let event = |kind: &str, id: &str| {
        format!(
            "{}\n",
            json!({"type":"event_msg","payload":{"type":kind,"turn_id":id,"last_agent_message":"done"}})
        )
    };
    let log = event("task_started", "target") + &event("task_complete", "target");
    fs::write(&path, &log).unwrap();
    let revision = || turn_range_revision(&fs::metadata(&path).unwrap()).unwrap();
    let lookup = || cached_turn_range(&path, "target", &revision());
    let read = || {
        rollout_tail_records_with_filter(
            &path,
            1,
            64,
            u64::MAX,
            Some("target"),
            parse_rollout_detail_record,
            RolloutTailPurpose::ExpandedTurn,
        )
        .unwrap()
    };
    assert_eq!(lookup(), None);
    let first = read();
    assert_eq!(lookup(), Some(0..log.len() as u64));
    assert_eq!(read().records.len(), first.records.len());

    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    writeln!(
        file,
        "{}",
        json!({"type":"event_msg","payload":{"type":"thread_rolled_back","num_turns":1}})
    )
    .unwrap();
    assert_eq!(lookup(), None);
    assert!(
        build_turn_window_from_rollout_records(read(), 1)
            .turns
            .is_empty()
    );
    assert_eq!(lookup(), None);

    let replacement = path.with_extension("new");
    fs::write(&replacement, &log).unwrap();
    fs::rename(&replacement, &path).unwrap();
    assert_eq!(lookup(), None);
    assert_eq!(read().records.len(), 2);
    assert!(lookup().is_some());
    let replacement = path.with_extension("new");
    fs::write(&replacement, log.replace("target", "second")).unwrap();
    fs::rename(&replacement, &path).unwrap();
    assert_eq!(lookup(), None);
    assert!(
        read()
            .records
            .iter()
            .all(|r| r.value["payload"]["turn_id"] != "target")
    );
    assert_eq!(lookup(), None);
    fs::remove_file(path).unwrap();
}
