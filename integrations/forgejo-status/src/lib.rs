//! Read-only projection of QuQu's version 1 persisted state.
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(Deserialize)]
struct State {
    version: u32,
    queue: Vec<Entry>,
    cars: Vec<Car>,
    #[serde(default)]
    halted: Option<String>,
}
#[derive(Deserialize)]
struct Entry {
    iid: u64,
}
#[derive(Deserialize)]
struct Car {
    iid: u64,
    status: String,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct QueueItem {
    pub pull_request: u64,
    /// Position of a built train car. Waiting requests can be skipped, so their
    /// eventual position cannot be inferred from the queue order.
    pub position: Option<usize>,
    pub status: String,
}

/// Reject unknown or inconsistent state rather than inventing queue positions.
pub fn project_state(raw: &str) -> Result<Vec<QueueItem>, String> {
    let value: serde_json::Value = serde_json::from_str(raw).map_err(|_| "invalid QuQu state")?;
    // The single-host store wraps the state in a versioned file; the Kubernetes
    // ConfigMap's state.json key contains the state object directly.
    let value = value.get("state").unwrap_or(&value).clone();
    let state: State = serde_json::from_value(value).map_err(|_| "invalid QuQu state")?;
    if state.version != 1 {
        return Err("unsupported QuQu state version".into());
    }
    if state.halted.is_some() {
        return Err("QuQu controller halted".into());
    }
    let mut ids = HashSet::new();
    if state
        .cars
        .iter()
        .any(|c| c.iid == 0 || c.status.is_empty() || !ids.insert(c.iid))
    {
        return Err("invalid train cars".into());
    }
    if state.queue.iter().any(|e| e.iid == 0 || !ids.insert(e.iid)) {
        return Err("invalid queue entries".into());
    }
    Ok(state
        .cars
        .iter()
        .enumerate()
        .map(|(index, car)| QueueItem {
            pull_request: car.iid,
            position: Some(index + 1),
            status: car.status.clone(),
        })
        .chain(state.queue.iter().map(|entry| QueueItem {
            pull_request: entry.iid,
            position: None,
            status: "queued".into(),
        }))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn projects_queue_in_order() {
        let state = r#"{"version":1,"queue":[{"iid":4}],"cars":[{"iid":9,"status":"failed"}]}"#;
        assert_eq!(
            project_state(state).unwrap(),
            vec![
                QueueItem {
                    pull_request: 9,
                    position: Some(1),
                    status: "failed".into()
                },
                QueueItem {
                    pull_request: 4,
                    position: None,
                    status: "queued".into()
                }
            ]
        );
    }
    #[test]
    fn rejects_invalid_state() {
        for state in [
            "{}",
            r#"{"version":2,"queue":[],"cars":[]}"#,
            r#"{"version":1,"queue":[{"iid":1}],"cars":[{"iid":1,"status":"running"}]}"#,
            r#"{"version":1,"queue":[{"iid":1},{"iid":1}],"cars":[]}"#,
            r#"{"version":1,"queue":[],"cars":[],"halted":"controller stopped"}"#,
        ] {
            assert!(project_state(state).is_err());
        }
    }
    #[test]
    fn empty_queue() {
        assert!(project_state(r#"{"version":1,"queue":[],"cars":[]}"#)
            .unwrap()
            .is_empty());
    }
    #[test]
    fn accepts_file_store_envelope() {
        assert!(
            project_state(r#"{"version":7,"state":{"version":1,"queue":[],"cars":[]}}"#)
                .unwrap()
                .is_empty()
        );
    }
}
