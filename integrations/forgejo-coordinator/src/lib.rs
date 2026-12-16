use axum::http::HeaderMap;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;
const MAX_DELIVERIES: usize = 1024;
const RETRY_DELAY_SECS: u64 = 60;
const ACTIVE_CHECK_SECS: u64 = 60;
const IDLE_CHECK_SECS: u64 = 600;

/// Authentication covers the exact raw body, before parsing any untrusted JSON.
pub fn valid_event(secret: &[u8], headers: &HeaderMap, body: &[u8], repository: &str) -> bool {
    let signature = headers
        .get("x-forgejo-signature")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| hex::decode(s).ok());
    let Some(signature) = signature else {
        return false;
    };
    let Ok(mut mac) = HmacSha256::new_from_slice(secret) else {
        return false;
    };
    mac.update(body);
    if mac.verify_slice(&signature).is_err() {
        return false;
    }
    let event = headers
        .get("x-forgejo-event")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    // Forgejo 15 uses separate completion events with the repository under `run`.
    if !matches!(
        event,
        "push"
            | "pull_request"
            | "pull_request_sync"
            | "pull_request_assign"
            | "pull_request_unassign"
            | "pull_request_review"
            | "pull_request_approved"
            | "pull_request_rejected"
            | "pull_request_comment"
            | "issue_comment"
            | "status"
            | "action_run_success"
            | "action_run_failure"
            | "action_run_recover"
            | "workflow_run"
    ) {
        return false;
    }
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| {
            v.pointer(if event.starts_with("action_run_") {
                "/run/repository/full_name"
            } else {
                "/repository/full_name"
            })
            .and_then(Value::as_str)
            .map(str::to_owned)
        })
        .as_deref()
        == Some(repository)
}

/// QuQu's `once` exits zero even after catching errors. Only its final tick is success.
pub fn successful_tick(log: &str) -> Option<String> {
    let mut outcome = None;
    for line in log.lines() {
        let value: Value = serde_json::from_str(line).ok()?;
        match value.get("event").and_then(Value::as_str) {
            Some("tick") => {
                outcome = value
                    .get("result")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            }
            _ => outcome = None,
        }
    }
    outcome.filter(|v| {
        matches!(
            v.as_str(),
            "idle"
                | "waiting"
                | "testing"
                | "built"
                | "landing"
                | "merged"
                | "stopped"
                | "landing-aborted"
        )
    })
}

#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    Wait,
    Reserve,
    RetryFailed,
    Start(i64),
    Finish(i64),
    RemoveCompletedJob,
}

/// A fixed Job name serializes all attempts; reserve is committed before job creation.
pub fn decide(requested: i64, completed: i64, running: Option<i64>, job: Job) -> Decision {
    match (running, job) {
        (Some(n), Job::Missing) => Decision::Start(n),
        (Some(n), Job::Succeeded) => Decision::Finish(n),
        (Some(_), Job::Failed) => Decision::RetryFailed,
        (Some(_), Job::Running | Job::Deleting) => Decision::Wait,
        (None, Job::Missing) if requested > completed => Decision::Reserve,
        (None, Job::Missing) => Decision::Wait,
        (None, Job::Succeeded | Job::Failed) => Decision::RemoveCompletedJob,
        (None, Job::Running | Job::Deleting) => Decision::Wait,
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Job {
    Missing,
    Running,
    Succeeded,
    Failed,
    Deleting,
}

/// Durable coordinator state, independently versioned from QuQu's state.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Work {
    pub version: u8,
    pub requested: i64,
    pub completed: i64,
    pub running: Option<i64>,
    pub next_check: u64,
    pub next_retry: u64,
    pub last_result: Option<String>,
    pub deliveries: Vec<String>,
}
impl Default for Work {
    fn default() -> Self {
        Self {
            version: 1,
            requested: 1,
            completed: 0,
            running: None,
            next_check: 0,
            next_retry: 0,
            last_result: None,
            deliveries: Vec::new(),
        }
    }
}
impl Work {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.version != 1
            || self.completed < 0
            || self.completed > self.requested
            || self.requested == i64::MAX
            || self
                .running
                .is_some_and(|v| v <= self.completed || v > self.requested)
            || self.deliveries.len() > MAX_DELIVERIES
        {
            return Err("invalid coordinator state");
        }
        Ok(())
    }
    pub fn deliver(&mut self, delivery: &str) -> bool {
        if self.deliveries.iter().any(|id| id == delivery) {
            return false;
        }
        self.requested = self.requested.saturating_add(1);
        self.deliveries.push(delivery.to_owned());
        if self.deliveries.len() > MAX_DELIVERIES {
            self.deliveries.remove(0);
        }
        true
    }
    pub fn schedule_if_due(&mut self, now: u64) -> bool {
        if self.running.is_none() && self.requested == self.completed && now >= self.next_check {
            self.requested = self.requested.saturating_add(1);
            true
        } else {
            false
        }
    }
    pub fn reserve(&mut self) -> bool {
        if self.running.is_none() && self.requested > self.completed {
            self.running = Some(self.requested);
            true
        } else {
            false
        }
    }
    pub fn defer_retry(&mut self, now: u64) {
        self.next_retry = now.saturating_add(RETRY_DELAY_SECS);
    }
    pub fn finish(&mut self, sequence: i64, result: &str, now: u64) -> bool {
        if self.running != Some(sequence) {
            return false;
        }
        self.completed = sequence;
        self.running = None;
        self.last_result = Some(result.to_owned());
        self.next_check = now.saturating_add(if result == "idle" {
            IDLE_CHECK_SECS
        } else {
            ACTIVE_CHECK_SECS
        });
        self.next_retry = 0;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn events_during_work_remain_pending_and_duplicates_are_ignored() {
        let mut w = Work::default();
        assert!(w.reserve());
        assert!(w.deliver("event-a"));
        assert!(!w.deliver("event-a"));
        assert!(w.finish(1, "idle", 100));
        assert_eq!((w.requested, w.completed, w.running), (2, 1, None));
        assert!(w.reserve());
        assert_eq!(w.running, Some(2));
        assert!(!w.finish(1, "idle", 101));
        assert!(w.finish(2, "testing", 101));
        assert!(!w.schedule_if_due(160));
        assert!(w.schedule_if_due(161));
        assert!(w.validate().is_ok());
    }
    #[test]
    fn failed_pass_is_deferred_without_losing_pending_work() {
        let mut work = Work::default();
        assert!(work.reserve());
        assert!(work.deliver("later-event"));
        work.defer_retry(100);
        assert_eq!(work.next_retry, 160);
        assert_eq!(
            (work.requested, work.completed, work.running),
            (2, 0, Some(1))
        );
    }
    #[test]
    fn decision_recovers_every_crash_boundary_without_overlapping_jobs() {
        assert_eq!(decide(0, 0, None, Job::Missing), Decision::Wait);
        assert_eq!(decide(2, 0, None, Job::Missing), Decision::Reserve);
        assert_eq!(decide(3, 0, Some(2), Job::Missing), Decision::Start(2));
        assert_eq!(decide(3, 0, Some(2), Job::Running), Decision::Wait);
        assert_eq!(decide(3, 0, Some(2), Job::Deleting), Decision::Wait);
        assert_eq!(decide(3, 0, Some(2), Job::Failed), Decision::RetryFailed);
        assert_eq!(decide(3, 0, Some(2), Job::Succeeded), Decision::Finish(2));
        assert_eq!(
            decide(3, 2, None, Job::Succeeded),
            Decision::RemoveCompletedJob
        );
        assert_eq!(decide(3, 2, None, Job::Missing), Decision::Reserve);
    }
    #[test]
    fn ququ_errors_do_not_count_as_success() {
        assert_eq!(
            successful_tick("{\"event\":\"tick\",\"result\":\"idle\"}"),
            Some("idle".into())
        );
        assert_eq!(
            successful_tick("{\"event\":\"error\",\"error\":\"bad\"}"),
            None
        );
        assert_eq!(
            successful_tick("{\"event\":\"tick\",\"result\":\"halted\"}"),
            None
        );
        assert_eq!(
            successful_tick("{\"event\":\"tick\",\"result\":\"idle\"}\n{\"event\":\"error\"}"),
            None
        );
        assert_eq!(successful_tick("invalid"), None);
    }
    #[test]
    fn signed_event_must_match_repository_and_type() {
        let secret = b"correct long test secret for the pilot";
        let body = br#"{"repository":{"full_name":"owner/repo"}}"#;
        let mut mac = HmacSha256::new_from_slice(secret).unwrap();
        mac.update(body);
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forgejo-signature",
            hex::encode(mac.finalize().into_bytes()).parse().unwrap(),
        );
        headers.insert("x-forgejo-event", "pull_request".parse().unwrap());
        assert!(valid_event(secret, &headers, body, "owner/repo"));
        assert!(!valid_event(secret, &headers, body, "other/repo"));
        headers.insert("x-forgejo-event", "issues".parse().unwrap());
        assert!(!valid_event(secret, &headers, body, "owner/repo"));
        headers.insert("x-forgejo-event", "push".parse().unwrap());
        assert!(!valid_event(secret, &headers, b"bad", "owner/repo"));
        let action_body = br#"{"run":{"repository":{"full_name":"owner/repo"}}}"#;
        let mut mac = HmacSha256::new_from_slice(secret).unwrap();
        mac.update(action_body);
        headers.insert(
            "x-forgejo-signature",
            hex::encode(mac.finalize().into_bytes()).parse().unwrap(),
        );
        for event in [
            "action_run_success",
            "action_run_failure",
            "action_run_recover",
        ] {
            headers.insert("x-forgejo-event", event.parse().unwrap());
            assert!(valid_event(secret, &headers, action_body, "owner/repo"));
            assert!(!valid_event(secret, &headers, action_body, "other/repo"));
        }
    }
}
