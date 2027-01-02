//! ADR-028 phase 1: tell avry-backend that a tenant schedule fired and how it
//! ended, so the tenant can see it.
//!
//! Best-effort throughout. The run itself never depends on the report: an
//! unreachable backend costs a history entry and a log line. The cron store's
//! `cron_runs` stays the operator's record.

use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::Serialize;

use super::types::CronJob;

/// The scheduler waits for this call, so it is short.
const HTTP_TIMEOUT: Duration = Duration::from_secs(5);

/// Matches avry-backend's cap; cut here too so a huge output is not shipped
/// only to be thrown away.
const MAX_TEXT_CHARS: usize = 4000;

/// One firing. The same `run_id` goes out as `running` and then with the
/// outcome, which is how the backend pairs the two.
pub(super) struct RunReport {
    schedule_id: String,
    run_id: uuid::Uuid,
    started_at: DateTime<Utc>,
}

#[derive(Debug, Serialize)]
struct Body<'a> {
    run_id: uuid::Uuid,
    status: &'a str,
    started_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    finished_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

impl RunReport {
    /// `None` for anything but a tenant's own schedule: an operator's cron
    /// job has no row on the backend, and its output is not the backend's.
    pub(super) fn for_job(job: &CronJob, started_at: DateTime<Utc>) -> Option<Self> {
        if job.source != "tenant_schedule" {
            return None;
        }
        Some(Self {
            schedule_id: job.id.clone(),
            run_id: uuid::Uuid::new_v4(),
            started_at,
        })
    }

    fn body(&self, outcome: Option<(bool, &str, DateTime<Utc>)>) -> Body<'_> {
        let mut body = Body {
            run_id: self.run_id,
            status: "running",
            started_at: self.started_at.to_rfc3339(),
            finished_at: None,
            summary: None,
            error: None,
        };
        if let Some((success, output, finished_at)) = outcome {
            // `NO_REPLY:` is the scheduler's "deliver nothing" marker, not
            // something the tenant should read.
            let text: String = output
                .strip_prefix("NO_REPLY:")
                .unwrap_or(output)
                .trim()
                .chars()
                .take(MAX_TEXT_CHARS)
                .collect();
            body.finished_at = Some(finished_at.to_rfc3339());
            if success {
                body.status = "ok";
                body.summary = Some(text);
            } else {
                body.status = "failed";
                body.error = Some(text);
            }
        }
        body
    }

    pub(super) async fn started(&self) {
        self.send(&self.body(None)).await;
    }

    pub(super) async fn finished(&self, success: bool, output: &str, finished_at: DateTime<Utc>) {
        self.send(&self.body(Some((success, output, finished_at))))
            .await;
    }

    async fn send(&self, body: &Body<'_>) {
        let Some((base, token)) = super::tenant_sync::backend() else {
            return;
        };
        let client = match reqwest::Client::builder().timeout(HTTP_TIMEOUT).build() {
            Ok(client) => client,
            Err(e) => return warn(&self.schedule_id, &format!("{e:#}")),
        };
        let res = client
            .post(format!(
                "{base}/api/v1/tenant-scheduled-runs/internal/{}/runs",
                self.schedule_id
            ))
            .header("X-Internal-Token", token)
            .json(body)
            .send()
            .await;
        match res {
            Ok(r) if r.status().is_success() => {}
            Ok(r) => warn(&self.schedule_id, &format!("HTTP {}", r.status())),
            Err(e) => warn(&self.schedule_id, &format!("{e}")),
        }
    }
}

fn warn(schedule_id: &str, error: &str) {
    ::zeroclaw_log::record!(
        WARN,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
            .with_attrs(::serde_json::json!({"schedule_id": schedule_id, "error": error})),
        "could not report a scheduled run to avry-backend"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report() -> RunReport {
        RunReport {
            schedule_id: "s1".into(),
            run_id: uuid::Uuid::new_v4(),
            started_at: Utc::now(),
        }
    }

    #[test]
    fn a_start_is_running_and_carries_no_text() {
        let report = report();
        let body = report.body(None);
        assert_eq!(body.status, "running");
        assert!(body.finished_at.is_none() && body.summary.is_none() && body.error.is_none());
    }

    #[test]
    fn success_is_a_summary_without_the_quiet_marker() {
        let report = report();
        let body = report.body(Some((true, "NO_REPLY: nothing new", Utc::now())));
        assert_eq!(body.status, "ok");
        assert_eq!(body.summary.as_deref(), Some("nothing new"));
        assert!(body.error.is_none());
    }

    #[test]
    fn failure_is_an_error_cut_on_a_character_boundary() {
        let report = report();
        let long = "é".repeat(MAX_TEXT_CHARS + 10);
        let body = report.body(Some((false, &long, Utc::now())));
        assert_eq!(body.status, "failed");
        assert_eq!(body.error.map(|e| e.chars().count()), Some(MAX_TEXT_CHARS));
        assert!(body.summary.is_none());
    }
}
