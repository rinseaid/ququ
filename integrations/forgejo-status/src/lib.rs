//! Read-only projection of QuQu's version 1 persisted state.
use serde::Deserialize;
use std::collections::HashSet;
pub use uiququ_model::{QueueItem, TrainStatus};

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
    status: TrainStatus,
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
        .any(|c| c.iid == 0 || c.status == TrainStatus::Queued || !ids.insert(c.iid))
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
            status: car.status,
        })
        .chain(state.queue.iter().map(|entry| QueueItem {
            pull_request: entry.iid,
            position: None,
            status: TrainStatus::Queued,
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
                    status: TrainStatus::Failed
                },
                QueueItem {
                    pull_request: 4,
                    position: None,
                    status: TrainStatus::Queued
                }
            ]
        );
    }
    #[test]
    fn train_status_names_preserve_the_browser_contract() {
        for (status, name) in [
            (TrainStatus::Building, "building"),
            (TrainStatus::Testing, "testing"),
            (TrainStatus::Passed, "passed"),
            (TrainStatus::Failed, "failed"),
            (TrainStatus::Queued, "queued"),
        ] {
            let value = serde_json::to_value(status).unwrap();
            assert_eq!(value, name);
            assert_eq!(
                serde_json::from_value::<TrainStatus>(value).unwrap(),
                status
            );
        }
    }

    #[test]
    fn rejects_invalid_state() {
        for state in [
            "{}",
            r#"{"version":1,"queue":[],"cars":[{"iid":1,"status":"unknown"}]}"#,
            r#"{"version":1,"queue":[],"cars":[{"iid":1,"status":"queued"}]}"#,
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
