use axum::http::HeaderMap;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::Sha256;
use std::{fmt, num::ParseIntError, str::FromStr, time::Duration};

type HmacSha256 = Hmac<Sha256>;
const MAX_DELIVERIES: usize = 1024;
const RETRY_DELAY: Duration = Duration::from_secs(60);
const ACTIVE_CHECK: Duration = Duration::from_secs(60);
const IDLE_CHECK: Duration = Duration::from_secs(600);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Sequence(pub i64);

impl Sequence {
    fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }
}

impl fmt::Display for Sequence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl FromStr for Sequence {
    type Err = ParseIntError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        value.parse().map(Self)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Timestamp(pub u64);

impl Timestamp {
    fn after(self, delay: Duration) -> Self {
        Self(self.0.saturating_add(delay.as_secs()))
    }
}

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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Tick {
    Idle,
    Waiting,
    Testing,
    Built,
    Landing,
    Merged,
    Stopped,
    LandingAborted,
}

impl Tick {
    fn check_interval(self) -> Duration {
        if self == Self::Idle {
            IDLE_CHECK
        } else {
            ACTIVE_CHECK
        }
    }
}

/// QuQu's `once` exits zero even after catching errors. Only its final tick is success.
pub fn successful_tick(log: &str) -> Option<Tick> {
    let mut last = Value::Null;
    for line in log.lines() {
        last = serde_json::from_str(line).ok()?;
    }
    if last.get("event")? != "tick" {
        return None;
    }
    serde_json::from_value(last.get_mut("result")?.take()).ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassOutcome {
    Completed(Tick),
    MissingLog,
    Failed,
}

impl PassOutcome {
    pub fn from_log(log: Option<&str>) -> Self {
        let Some(log) = log else {
            return Self::MissingLog;
        };
        successful_tick(log).map_or(Self::Failed, Self::Completed)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct LogRetry {
    attempts: u8,
    check_at: Timestamp,
}

impl LogRetry {
    const MAX_READS: u8 = 3;
    const DELAY: Duration = Duration::from_secs(15);

    fn after_miss(previous: Option<Self>, now: Timestamp) -> Self {
        Self {
            attempts: previous.map_or(1, |r| r.attempts + 1),
            check_at: now.after(Self::DELAY),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    Wait,
    Reserve,
    Start(Sequence),
    Finish(Sequence),
    RemoveCompletedJob(Sequence),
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
    pub requested: Sequence,
    pub completed: Sequence,
    pub running: Option<Sequence>,
    pub next_check: Timestamp,
    pub next_retry: Timestamp,
    pub last_result: Option<Tick>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    log_retry: Option<LogRetry>,
    pub deliveries: Vec<String>,
}
impl Default for Work {
    fn default() -> Self {
        Self {
            version: 1,
            requested: Sequence(1),
            completed: Sequence(0),
            running: None,
            next_check: Timestamp(0),
            next_retry: Timestamp(0),
            last_result: None,
            log_retry: None,
            deliveries: Vec::new(),
        }
    }
}
impl Work {
    /// A fixed Job name serializes all attempts; reserve is committed before job creation.
    pub fn decision(&self, job: Job, now: Timestamp) -> Decision {
        match (self.running, job) {
            (Some(_), Job::Missing) if now < self.next_retry => Decision::Wait,
            (Some(_), Job::Succeeded) if self.log_retry.is_some_and(|r| now < r.check_at) => {
                Decision::Wait
            }
            (Some(n), Job::Missing) => Decision::Start(n),
            (Some(n), Job::Succeeded | Job::Failed) => Decision::Finish(n),
            (Some(_), Job::Running | Job::Deleting) => Decision::Wait,
            (None, Job::Missing) if self.requested > self.completed => Decision::Reserve,
            (None, Job::Missing) => Decision::Wait,
            (None, Job::Succeeded | Job::Failed) => Decision::RemoveCompletedJob(self.completed),
            (None, Job::Running | Job::Deleting) => Decision::Wait,
        }
    }
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.version != 1
            || self.completed < Sequence(0)
            || self.completed > self.requested
            || self.requested == Sequence(i64::MAX)
            || self
                .running
                .is_some_and(|v| v <= self.completed || v > self.requested)
            || self.log_retry.is_some_and(|r| {
                self.running.is_none() || !(1..LogRetry::MAX_READS).contains(&r.attempts)
            })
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
        self.requested = self.requested.next();
        self.deliveries.push(delivery.to_owned());
        if self.deliveries.len() > MAX_DELIVERIES {
            self.deliveries.remove(0);
        }
        true
    }
    pub fn schedule_if_due(&mut self, now: Timestamp) -> bool {
        if self.running.is_none() && self.requested == self.completed && now >= self.next_check {
            self.requested = self.requested.next();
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
    pub fn record(&mut self, sequence: Sequence, outcome: PassOutcome, now: Timestamp) -> bool {
        if self.running != Some(sequence) {
            return false;
        }
        match outcome {
            PassOutcome::Completed(tick) => {
                self.completed = sequence;
                self.running = None;
                self.last_result = Some(tick);
                self.next_check = now.after(tick.check_interval());
                self.log_retry = None;
                self.next_retry = Timestamp(0);
            }
            PassOutcome::MissingLog => {
                let retry = LogRetry::after_miss(self.log_retry, now);
                if retry.attempts >= LogRetry::MAX_READS {
                    self.defer_retry(now);
                } else {
                    self.log_retry = Some(retry);
                }
            }
            PassOutcome::Failed => self.defer_retry(now),
        }
        true
    }
    pub fn retry_scheduled(&self, sequence: Sequence) -> bool {
        self.running == Some(sequence) && self.log_retry.is_none() && self.next_retry > Timestamp(0)
    }
    fn defer_retry(&mut self, now: Timestamp) {
        self.log_retry = None;
        self.next_retry = now.after(RETRY_DELAY);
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
        assert!(w.record(
            Sequence(1),
            PassOutcome::Completed(Tick::Idle),
            Timestamp(100)
        ));
        assert_eq!(
            (w.requested, w.completed, w.running),
            (Sequence(2), Sequence(1), None)
        );
        assert!(w.reserve());
        assert_eq!(w.running, Some(Sequence(2)));
        assert!(!w.record(
            Sequence(1),
            PassOutcome::Completed(Tick::Idle),
            Timestamp(101)
        ));
        assert!(w.record(
            Sequence(2),
            PassOutcome::Completed(Tick::Testing),
            Timestamp(101)
        ));
        assert!(!w.schedule_if_due(Timestamp(160)));
        assert!(w.schedule_if_due(Timestamp(161)));
        assert!(w.validate().is_ok());
    }
    #[test]
    fn failed_pass_is_deferred_without_losing_pending_work() {
        let mut work = Work::default();
        assert!(work.reserve());
        assert!(work.deliver("later-event"));
        assert!(work.record(Sequence(1), PassOutcome::Failed, Timestamp(100)));
        assert_eq!(work.next_retry, Timestamp(160));
        assert_eq!(
            (work.requested, work.completed, work.running),
            (Sequence(2), Sequence(0), Some(Sequence(1)))
        );
    }
    #[test]
    fn decision_recovers_every_crash_boundary_without_overlapping_jobs() {
        let decide = |requested, completed, running: Option<i64>, job| {
            Work {
                requested: Sequence(requested),
                completed: Sequence(completed),
                running: running.map(Sequence),
                ..Work::default()
            }
            .decision(job, Timestamp(100))
        };
        assert_eq!(decide(0, 0, None, Job::Missing), Decision::Wait);
        assert_eq!(decide(2, 0, None, Job::Missing), Decision::Reserve);
        assert_eq!(
            decide(3, 0, Some(2), Job::Missing),
            Decision::Start(Sequence(2))
        );
        assert_eq!(decide(3, 0, Some(2), Job::Running), Decision::Wait);
        assert_eq!(decide(3, 0, Some(2), Job::Deleting), Decision::Wait);
        assert_eq!(
            decide(3, 0, Some(2), Job::Failed),
            Decision::Finish(Sequence(2))
        );
        assert_eq!(
            decide(3, 0, Some(2), Job::Succeeded),
            Decision::Finish(Sequence(2))
        );
        assert_eq!(
            decide(3, 2, None, Job::Succeeded),
            Decision::RemoveCompletedJob(Sequence(2))
        );
        assert_eq!(decide(3, 2, None, Job::Missing), Decision::Reserve);
    }
    #[test]
    fn scheduler_reads_and_preserves_the_version_one_state_format() {
        let stored = serde_json::json!({
            "version": 1, "requested": 3, "completed": 1, "running": 2,
            "next_check": 100, "next_retry": 160, "last_result": "idle",
            "deliveries": ["later-event"]
        });
        let work: Work = serde_json::from_value(stored.clone()).unwrap();
        assert!(work.validate().is_ok());
        assert_eq!(work.decision(Job::Missing, Timestamp(159)), Decision::Wait);
        assert_eq!(
            work.decision(Job::Missing, Timestamp(160)),
            Decision::Start(Sequence(2))
        );
        assert_eq!(serde_json::to_value(&work).unwrap(), stored);
    }

    #[test]
    fn stale_outcomes_cannot_reschedule_another_pass() {
        let mut work = Work::default();
        work.reserve();
        for outcome in [
            PassOutcome::MissingLog,
            PassOutcome::Failed,
            PassOutcome::Completed(Tick::Idle),
        ] {
            assert!(!work.record(Sequence(2), outcome, Timestamp(5)));
        }
        assert_eq!(
            work.decision(Job::Succeeded, Timestamp(6)),
            Decision::Finish(Sequence(1))
        );
        assert!(!work.retry_scheduled(Sequence(2)));
    }

    #[test]
    fn landing_aborted_keeps_its_wire_name() {
        let tick = successful_tick(r#"{"event":"tick","result":"landing-aborted"}"#).unwrap();
        assert_eq!(tick, Tick::LandingAborted);
        assert_eq!(serde_json::to_value(tick).unwrap(), "landing-aborted");
    }

    #[test]
    fn ququ_errors_do_not_count_as_success() {
        assert_eq!(
            successful_tick("{\"event\":\"tick\",\"result\":\"idle\"}"),
            Some(Tick::Idle)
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
