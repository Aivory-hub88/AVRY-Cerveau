//! Runtime facade for the shared tool-protocol detector.
//!
//! Detection is pure parsing and therefore lives in `zeroclaw-tool-call-parser`.
//! The turn runtime keeps this facade so its execution and telemetry modules do
//! not depend on the parser crate's internal module path.

pub(crate) use zeroclaw_tool_call_parser::protocol_detect::*;

pub(crate) fn starts_suspicious_tag_or_fence_prefix(text: &str) -> bool {
    let lower = text.trim_start().to_ascii_lowercase();
    lower.starts_with("<tool")
        || lower.starts_with("<invoke")
        || lower.starts_with("<function")
        || lower.starts_with("```tool")
        || lower.starts_with("```invoke")
        || lower.starts_with("```json")
        || lower.starts_with("[tool_call]")
}

use zeroclaw_tool_call_parser::looks_like_tool_protocol_example;

/// Detects a leftover, unparseable tool-call fragment for the *partial-parse* case: one or
/// more tool calls were already successfully extracted from this response, and
/// `residual_text` is whatever text `parse_tool_calls` left over after removing them (e.g. the
/// unconsumed tail after its tag loop bailed out of a second, malformed `<tool_call>` block).
///
/// This deliberately does NOT reuse [`detect_protocol_envelope_issue`]: that heuristic
/// classifies a *whole* zero-call response, and part of its logic (e.g.
/// `looks_like_malformed_tagged_tool_protocol_envelope`) requires re-parsing the text to come
/// back with no calls *and* no visible text — which is never true for a residual fragment,
/// since by construction it already failed to parse into a call and therefore reads back as
/// its own (non-empty) "visible text". Re-running that heuristic here would silently never
/// fire. Instead this checks the much narrower, purpose-built signal used elsewhere in this
/// module for streaming/incomplete fragments: does the residual still *start* with a
/// recognizable tool-call tag or fence marker (`<tool_call`, `<invoke`, ```` ```tool ````, …)?
///
/// A hit here never gates execution of the valid calls — it exists purely so the caller can
/// log/observe that part of the response was dropped, instead of the malformed fragment
/// silently leaking into the model's assistant history with nothing recorded about it.
pub(crate) fn detect_residual_tool_protocol_issue(residual_text: &str) -> Option<String> {
    let trimmed = residual_text.trim();
    if trimmed.is_empty() || looks_like_tool_protocol_example(trimmed) {
        return None;
    }

    starts_suspicious_tag_or_fence_prefix(trimmed).then(|| {
        "leftover fragment after a valid tool call still looks like an unparsed tool-call attempt"
            .to_string()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use zeroclaw_tool_call_parser::parse_tool_calls;

    #[test]
    fn residual_issue_none_for_plain_leftover_narration() {
        // A fully clean response: one valid tool call, ordinary trailing prose.
        // Must never be flagged as a residual protocol issue (zero regression case).
        let response = r#"<tool_call>{"name": "shell", "arguments": {"command": "ls"}}</tool_call>
Done, let me know if you need anything else."#;
        let (residual, calls) = parse_tool_calls(response);
        assert_eq!(calls.len(), 1);
        assert_eq!(detect_residual_tool_protocol_issue(&residual), None);
    }

    #[test]
    fn residual_issue_detected_when_second_tool_call_is_malformed() {
        // Two `<tool_call>` blocks: the first parses cleanly, the second is missing
        // its closing tag (truncated mid-argument) — this is the "mixed valid +
        // malformed" case the fix targets. The valid call must survive in `calls`,
        // and the residual (which still starts with an open `<tool_call>` tag) must
        // be flagged for observability.
        let response = concat!(
            r#"<tool_call>{"name": "shell", "arguments": {"command": "ls"}}</tool_call>"#,
            "\n",
            r#"<tool_call>{"name": "shell", "arguments": {"command": "pwd"#
        );
        let (residual, calls) = parse_tool_calls(response);
        assert_eq!(
            calls.len(),
            1,
            "the well-formed first tool call must survive"
        );
        assert_eq!(calls[0].name, "shell");
        let issue = detect_residual_tool_protocol_issue(&residual);
        assert!(
            issue.is_some(),
            "leftover malformed tool-call fragment should be flagged, got residual={residual:?}"
        );
    }

    #[test]
    fn residual_issue_none_when_nothing_looks_like_a_tool_call() {
        let response = r#"<tool_call>{"name": "shell", "arguments": {"command": "ls"}}</tool_call>
By the way, brackets [1] and braces {like this} in prose aren't a tool call."#;
        let (residual, calls) = parse_tool_calls(response);
        assert_eq!(calls.len(), 1);
        assert_eq!(detect_residual_tool_protocol_issue(&residual), None);
    }
}
