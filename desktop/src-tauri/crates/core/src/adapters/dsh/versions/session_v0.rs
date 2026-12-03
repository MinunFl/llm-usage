//! Native v0 framing from @deepseek-ai/dsh-session 0.1.0-rc.6.
use super::session_v4::{absolute_text, number, text, MAX_SAFE_INTEGER};
use serde_json::Value;
use std::collections::BTreeSet;

pub const FORMAT: &str = "dsh-session-v0-jsonl";
pub const PARSER_VERSION: &str = "dsh-session-v0-1";

pub(super) fn header(row: &Value) -> bool {
    let Some(fields) = row.as_object() else {
        return false;
    };
    row["type"] == "session"
        && row["version"] == 0
        && text(&row["id"]).is_some()
        && number(&row["createdAt"]).is_some()
        && fields.keys().all(|key| {
            [
                "type",
                "version",
                "id",
                "createdAt",
                "cwd",
                "seedLength",
                "delegationDepth",
                "parentSession",
                "origin",
                "agentPreset",
            ]
            .contains(&key.as_str())
        })
        && ["seedLength", "delegationDepth"]
            .iter()
            .all(|key| fields.get(*key).is_none_or(|value| number(value).is_some()))
        && ["parentSession", "agentPreset"]
            .iter()
            .all(|key| fields.get(*key).is_none_or(Value::is_string))
        && fields.get("origin").is_none_or(|value| value == "subagent")
        && fields
            .get("cwd")
            .is_none_or(|value| value.as_str().is_some_and(absolute_text))
}

// A compacted row stores adjacent assistant/chunk events. Validate the framing and
// advance over their native sequence range without expanding their text.
pub(super) fn chunk_count(row: &Value, seq: usize) -> Option<usize> {
    let items_key = match row["type"].as_str()? {
        "text-chunks" | "reasoning-chunks" => "texts",
        "tool-call-chunks" => "args",
        _ => return None,
    };
    let fields = row.as_object()?;
    let data = row["data"].as_object()?;
    let time = row["time0"].as_i64()?;
    if fields.len() != 4
        || row["seq0"].as_u64()? != seq as u64
        || !(-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(&time)
        || ["turn", "step", "index"]
            .iter()
            .any(|key| data.get(*key).and_then(number).is_none())
    {
        return None;
    }
    if items_key == "args" {
        if !data.get("id").is_some_and(Value::is_string)
            || !data.get("name").is_none_or(Value::is_string)
            || data.len() != 6 + usize::from(data.contains_key("name"))
        {
            return None;
        }
    } else if data.len() != 5 {
        return None;
    }
    let items = data.get(items_key)?.as_array()?;
    let gaps = data.get("dt")?.as_array()?;
    if items.len() != gaps.len() + 1 || !items.iter().all(Value::is_string) {
        return None;
    }
    if seq.checked_add(gaps.len())? as u64 > MAX_SAFE_INTEGER as u64 {
        return None;
    }
    gaps.iter().try_fold(time, |previous, gap| {
        let gap = gap
            .as_i64()
            .filter(|gap| (-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(gap))?;
        let next = previous.checked_add(gap)?;
        (-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER)
            .contains(&next)
            .then_some(next)
    })?;
    Some(items.len())
}

pub(super) fn valid_message(row: &Value) -> bool {
    let source = &row["data"]["message"]["source"];
    if row["surfaceOp"] != "append"
        || text(&source["provider"]).is_none()
        || text(&source["model"]).is_none()
    {
        return false;
    }
    let mut seen = BTreeSet::new();
    let seq = row["seq"].as_u64().unwrap_or(0);
    row.get("sourceEventSeqs").is_none_or(|refs| {
        refs.as_array().is_some_and(|refs| {
            refs.iter().all(|reference| {
                reference
                    .as_u64()
                    .is_some_and(|id| id < seq && seen.insert(id))
            })
        })
    })
}

// The v0 package's generated known-event-types catalog.
pub(super) fn known_event(kind: &str) -> bool {
    [
        "agent-preset/selected",
        "agent/inbox/spliced",
        "approval/asked",
        "approval/decided",
        "approval/policy",
        "assistant/chunk",
        "assistant/message",
        "command/done",
        "command/run",
        "compaction/end",
        "compaction/prune",
        "compaction/start",
        "compaction/summary",
        "feedback/record",
        "goal/change",
        "hook/invoked",
        "hook/result",
        "llm/retry",
        "llm/retry-started",
        "permission/preset",
        "plan/mode",
        "request/context",
        "request/header",
        "sandbox/mode",
        "schedule/change",
        "session/end-seed",
        "session/title",
        "session/title-llm-request",
        "step/end",
        "step/start",
        "subagent/descriptor",
        "todo/write",
        "tool-workflow/agent-end",
        "tool-workflow/agent-start",
        "tool-workflow/run-end",
        "tool-workflow/run-start",
        "tool/call",
        "tool/code-dispatch",
        "tool/code-dispatch-start",
        "tool/result",
        "turn/end",
        "turn/start",
        "user/message",
        "web/deepseek-search-llm-request",
    ]
    .contains(&kind)
}
