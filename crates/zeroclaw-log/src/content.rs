//! Cerveau: agents whose log events must not hold what was said.
//!
//! Set from `[agents.<alias>] keep_content = false` at startup and on reload.
//! The filter sits in [`crate::record_event`], the one door every event passes
//! on its way to disk, live subscribers and exporters, so a new log call in
//! the engine is covered without knowing about it.

use crate::event::LogEvent;
use serde_json::Value;
use std::collections::HashSet;

static WITHOUT: parking_lot::RwLock<Option<HashSet<String>>> = parking_lot::RwLock::new(None);

/// Text attributes that name things and never quote a person, a document or a
/// model. Everything else that is text is left out, so an attribute nobody
/// thought of here errs towards not being kept.
const NAMES: &[&str] = &[
    "_file",
    "active_arm",
    "adr",
    "agent_alias",
    "agent_type",
    "channel",
    "gate_action",
    "model",
    "model_provider",
    "operation",
    "outcome",
    "pending_id",
    "requirement",
    "stage",
    "task_module",
    "task_site",
    "tenant_tag",
    "tier",
    "tool",
    "tool_call_id",
    "trace_id",
    "turn_id",
];

/// Replace the list of agents whose events are kept without their content.
pub fn set_agents_without_content<I, S>(aliases: I)
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let aliases: HashSet<String> = aliases.into_iter().map(Into::into).collect();
    *WITHOUT.write() = (!aliases.is_empty()).then_some(aliases);
}

/// Whether what `agent_alias` says and reads may be kept.
#[must_use]
pub fn keeps_content(agent_alias: &str) -> bool {
    !WITHOUT
        .read()
        .as_ref()
        .is_some_and(|aliases| aliases.contains(agent_alias))
}

/// Leave out the content of an event of such an agent. Numbers and flags stay;
/// nested values go whole, because their keys can come from a tool call.
pub(crate) fn leave_out(event: &mut LogEvent) {
    if event.zeroclaw.get("agent_alias").is_none_or(keeps_content) {
        return;
    }
    event.ephemeral_attributes = Value::Null;
    match &mut event.attributes {
        Value::Null => {}
        Value::Object(attributes) => {
            let before = attributes.len();
            attributes.retain(|key, value| match value {
                Value::Null | Value::Bool(_) | Value::Number(_) => true,
                Value::String(_) => NAMES.contains(&key.as_str()),
                Value::Array(_) | Value::Object(_) => false,
            });
            if attributes.len() < before {
                attributes.insert("content_left_out".into(), Value::Bool(true));
            }
        }
        other => *other = Value::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::LogConfig;
    use crate::event::{EventCategory, Severity};
    use crate::writer::{
        WRITER_TEST_LOCK, flush_for_test, init_from_config, record_event, runtime_trace_path,
    };

    const SECRET: &str = "salary of Sari is 12 million";

    fn event(alias: &str) -> LogEvent {
        let mut event = LogEvent::new(Severity::Info, "complete", EventCategory::Tool);
        event.zeroclaw.set("agent_alias", alias);
        event.message = Some("tool_call_result".into());
        event.attributes = serde_json::json!({
            "tool": "suite__read_doc",
            "turn_id": "t-1",
            "output": SECRET,
            "error": SECRET,
            "a_field_added_later": SECRET,
            "input": { "tool": SECRET, "rows": [SECRET] },
            "judge_request": { "state": { "origin_message": SECRET } },
            "output_bytes": 28,
            "success": true,
        });
        event.ephemeral_attributes = serde_json::json!({ "note": SECRET });
        event
    }

    #[test]
    fn content_of_a_listed_agent_never_reaches_disk() {
        let _guard = WRITER_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let cfg = LogConfig {
            log_persistence: "full".into(),
            log_tool_io: "full".into(),
            ..LogConfig::default()
        };
        init_from_config(&cfg, tmp.path());
        set_agents_without_content(["documents"]);

        record_event(event("documents"));
        record_event(event("other"));
        flush_for_test().unwrap();
        set_agents_without_content(Vec::<String>::new());

        let raw = std::fs::read_to_string(runtime_trace_path().unwrap()).unwrap();
        let rows: Vec<Value> = raw
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .filter(|row: &Value| row["message"] == "tool_call_result")
            .collect();
        assert_eq!(rows.len(), 2);
        assert!(!rows[0].to_string().contains("Sari"), "{}", rows[0]);
        assert_eq!(
            rows[0]["attributes"],
            serde_json::json!({
                "tool": "suite__read_doc",
                "turn_id": "t-1",
                "output_bytes": 28,
                "success": true,
                "content_left_out": true,
            })
        );
        assert_eq!(rows[1]["attributes"], event("other").attributes);
    }

    #[test]
    fn live_only_attributes_and_bare_values_go_too() {
        let _guard = WRITER_TEST_LOCK.lock();
        set_agents_without_content(["documents"]);
        let mut listed = event("documents");
        leave_out(&mut listed);
        let mut bare = event("documents");
        bare.attributes = Value::String(SECRET.into());
        leave_out(&mut bare);
        set_agents_without_content(Vec::<String>::new());

        assert!(listed.ephemeral_attributes.is_null());
        assert!(bare.attributes.is_null());
        assert!(keeps_content("documents"), "an empty list keeps everything");
    }
}
