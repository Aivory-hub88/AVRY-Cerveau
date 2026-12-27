//! Post-execution recording: result log line, the `after_tool_call` hook, the
//! completion Status, and filling the executed calls' `ordered_results` slots.

use super::call_prep::StreamToolCall;
use super::context::TurnCtx;
use super::events::{ProgressEvent, StreamDelta, send_progress};
use super::redact::scrub_credentials;
use crate::agent::tool_execution::ToolExecutionOutcome;
use crate::approval::ApprovalManagerCerveauExt;
use zeroclaw_tool_call_parser::ParsedToolCall;

/// Record each executed tool call's outcome (upstream loop body,
/// post-execution section): one `tool_call_result` log line, the
/// `after_tool_call` hook, a completion Status to the draft, and the
/// call's slot in `ordered_results`.
pub(crate) async fn record_executed_outcomes(
    ctx: &TurnCtx<'_>,
    executable_indices: &[usize],
    executable_calls: &[ParsedToolCall],
    stream_calls: &[Option<StreamToolCall>],
    executed_outcomes: Vec<ToolExecutionOutcome>,
    idem_keys: &[Option<String>],
    ordered_results: &mut [Option<(String, Option<String>, ToolExecutionOutcome)>],
    iteration: usize,
) {
    for ((((idx, call), stream_call), outcome), idem_key) in executable_indices
        .iter()
        .zip(executable_calls.iter())
        .zip(stream_calls.iter())
        .zip(executed_outcomes)
        .zip(idem_keys.iter())
    {
        // Cerveau (enterprise-hardening round 1, F-2): resolve the claim
        // this call made in call_prep.rs — `complete` on success so a
        // future replay reuses the output instead of re-executing;
        // `release` on failure so a legitimate retry after a real error
        // isn't permanently blocked by an `InFlight` tombstone.
        if let Some(key) = idem_key
            && let Some(mgr) = ctx.approval
            && let Some(ledger) = mgr.idem_ledger()
        {
            let result = if outcome.success {
                // A replay must still learn that the call was done, also when
                // what it returned may not be kept.
                let kept = if ctx.agent_alias.is_none_or(::zeroclaw_log::keeps_content) {
                    outcome.output.as_str()
                } else {
                    "Already done in an earlier attempt; its result was not kept."
                };
                ledger.complete(key, kept)
            } else {
                ledger.release(key)
            };
            if let Err(e) = result {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_category(::zeroclaw_log::EventCategory::Tool)
                        .with_attrs(::serde_json::json!({
                            "tool": call.name,
                            "error": e.to_string(),
                        })),
                    "F-2 idempotency ledger resolve (complete/release) failed"
                );
            }
        }

        // Feed the cross-turn circuit breaker (executed calls only: a call the
        // breaker short-circuited never reaches here, so it cannot count itself).
        super::tool_breaker::record_outcome(ctx, &call.name, &outcome);

        // The pending ToolCall and terminal ToolResult are emitted by the
        // executor (execute_one_tool) at dispatch and completion time so serial
        // batches interleave call->result per tool. Post-exec only records the
        // outcome to history, logs, hooks, and ordered_results.

        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Complete)
                .with_category(::zeroclaw_log::EventCategory::Tool)
                .with_outcome(if outcome.success {
                    ::zeroclaw_log::EventOutcome::Success
                } else {
                    ::zeroclaw_log::EventOutcome::Failure
                })
                .with_duration(u64::try_from(outcome.duration.as_millis()).unwrap_or(u64::MAX))
                .with_attrs(::serde_json::json!({
                    "model": ctx.model,
                    "iteration": iteration + 1,
                    "tool": call.name.clone(),
                    "error_reason": outcome.error_reason.as_deref().map(scrub_credentials),
                    "output": scrub_credentials(&outcome.output),
                    "trace_id": ctx.turn_id,
                })),
            "tool_call_result"
        );

        // ── Hook: after_tool_call (void) ─────────────────
        if let Some(hooks) = ctx.hooks {
            let hook_context = crate::hooks::tool_call_hook_context(ctx.turn_id, iteration, *idx);
            let tool_result_obj = crate::tools::ToolResult {
                success: outcome.success,
                output: outcome.output.clone().into(),
                error: None,
            };
            // The prepared arguments travel with the completion call so
            // argument-auditing hooks export what was actually dispatched and
            // never need to retain arguments between the hook phases.
            hooks
                .fire_after_tool_call_with_context_and_args(
                    &hook_context,
                    &call.name,
                    &call.arguments,
                    &tool_result_obj,
                    outcome.duration,
                )
                .await;
        }

        // ── Progress: tool completion ───────────────────────
        send_progress(ctx.on_delta, ProgressEvent::Planning).await;
        if let (Some(tx), Some(stream_call)) = (ctx.on_delta, stream_call) {
            let secs = outcome.duration.as_secs();
            ::zeroclaw_log::record!(
                DEBUG,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_category(::zeroclaw_log::EventCategory::Tool)
                    .with_attrs(::serde_json::json!({"tool": call.name, "secs": secs})),
                "Sending progress complete to draft"
            );
            let _ = tx
                .send(StreamDelta::ToolComplete {
                    tool: call.name.clone(),
                    arguments: std::sync::Arc::clone(&stream_call.arguments),
                    tool_provenance: stream_call.tool_provenance,
                    secs,
                    success: outcome.success,
                    error: outcome.error_reason.as_deref().map(scrub_credentials),
                })
                .await;
        }

        // Capture into the innermost live SOP step scope (no-op otherwise).
        if crate::sop::executor::step_capture_active() {
            crate::sop::executor::record_step_tool_call(
                &call.name,
                &call.arguments,
                outcome.success,
                outcome.output.clone(),
                outcome.output_data.clone(),
                outcome.error_reason.as_deref(),
                u64::try_from(outcome.duration.as_millis()).unwrap_or(u64::MAX),
            );
        }

        ordered_results[*idx] = Some((call.name.clone(), call.tool_call_id.clone(), outcome));
    }
}
