//! Durable train state, version 1: the same JSON the Python controller wrote, so a train can move
//! between the two without losing its queue.
use crate::http::Http;
use crate::util::{other, Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::PathBuf;

pub const STATE_KEY: &str = "state.json";
pub const STATE_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CarStatus {
    Building,
    Testing,
    Passed,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    Sources,
    Sync,
    Target,
    Merged,
}

/// One queued merge request.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Entry {
    pub iid: u64,
    pub seq: u64,
    pub enqueued_at: i64,
    #[serde(default)]
    pub trusted: Vec<String>,
    #[serde(default)]
    pub blocked_on: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retried: Option<String>,
    #[serde(default)]
    pub retriggered: bool,
    #[serde(default)]
    pub retriggered_at: i64,
    /// The head whose own pipeline stuck: it may not ride early again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_early: Option<String>,
}

/// Whether the request's own pipeline has passed. An early car is tested while it is still
/// running, and may not land until it has.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Own {
    Pending,
    #[default]
    Passed,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Car {
    pub seq: u64,
    pub iid: u64,
    pub entry: Entry,
    pub mr_head: String,
    pub base: String,
    pub head: String,
    pub branch: String,
    pub car_mr: Option<u64>,
    pub pipeline: Option<i64>,
    pub status: CarStatus,
    pub failure: Option<String>,
    pub built_at: i64,
    pub opened_at: Option<i64>,
    #[serde(default)]
    pub pipeline_requested: bool,
    pub members: Vec<u64>,
    #[serde(default)]
    pub own: Own,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retried: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retried_at: Option<i64>,
    #[serde(default)]
    pub retriggered: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Landing {
    pub seqs: Vec<u64>,
    pub old: String,
    pub new: String,
    pub phase: Phase,
    pub since: i64,
    pub main_pushes: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Cleanup {
    pub branch: String,
    pub car_mr: Option<u64>,
    pub close: bool,
    pub since: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Stopped {
    pub head: String,
    pub reason: String,
    #[serde(default)]
    pub detail: String,
    pub at: i64,
    pub reported: bool,
    pub released: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct State {
    pub version: u32,
    pub seq: u64,
    pub queue: Vec<Entry>,
    pub cars: Vec<Car>,
    pub landing: Option<Landing>,
    pub cleanup: Vec<Cleanup>,
    pub stopped: BTreeMap<String, Stopped>,
    pub history: Vec<Value>,
    #[serde(default)]
    pub halted: Option<String>,
    #[serde(default)]
    pub landing_failures: u32,
    #[serde(default)]
    pub retry_landing_at: i64,
}

impl Default for State {
    fn default() -> Self {
        State {
            version: STATE_VERSION,
            seq: 0,
            queue: vec![],
            cars: vec![],
            landing: None,
            cleanup: vec![],
            stopped: BTreeMap::new(),
            history: vec![],
            halted: None,
            landing_failures: 0,
            retry_landing_at: 0,
        }
    }
}

fn parse(raw: Value) -> Result<State> {
    let version = raw.get("version").cloned().unwrap_or(Value::Null);
    if version != json!(STATE_VERSION) {
        return Err(Error::Halt(format!("state version {version} is not {STATE_VERSION}")));
    }
    Ok(serde_json::from_value(raw)?)
}

/// Compare-and-swap storage. `load` returns the version that `save` must still find.
pub enum Store {
    ConfigMap { http: Http, api: String, namespace: String, name: String, token_file: Option<PathBuf> },
    File { path: PathBuf },
}

impl Store {
    pub fn load(&self) -> Result<(State, Option<String>)> {
        match self {
            Store::ConfigMap { name, .. } => {
                let (status, body) = self.kube("GET", Some(name), None)?;
                if status == 404 {
                    return Ok((State::default(), None));
                }
                if status != 200 {
                    return Err(other(format!("state read failed: HTTP {status}")));
                }
                let version = body.pointer("/metadata/resourceVersion").and_then(Value::as_str);
                let version = version.ok_or_else(|| other("state has no resourceVersion"))?.to_owned();
                let state = match body.pointer("/data/state.json").and_then(Value::as_str) {
                    Some(raw) if !raw.is_empty() => parse(serde_json::from_str(raw)?)?,
                    _ => State::default(),
                };
                Ok((state, Some(version)))
            }
            Store::File { path } => {
                let Some(mut doc) = read_doc(path)? else {
                    return Ok((State::default(), None));
                };
                let version = doc["version"].as_u64().map(|v| v.to_string());
                let state = match doc["state"].take() {
                    Value::Null => State::default(),
                    raw => parse(raw)?,
                };
                Ok((state, version))
            }
        }
    }

    pub fn save(&self, state: &State, version: Option<&str>) -> Result<String> {
        let conflict = || Error::Conflict("train state changed underneath this controller".into());
        match self {
            Store::ConfigMap { namespace, name, .. } => {
                let mut body = json!({"apiVersion": "v1", "kind": "ConfigMap",
                    "metadata": {"name": name, "namespace": namespace},
                    "data": {STATE_KEY: serde_json::to_string_pretty(&serde_json::to_value(state)?)?}});
                let (status, reply) = match version {
                    None => self.kube("POST", None, Some(body))?,
                    Some(v) => {
                        body["metadata"]["resourceVersion"] = json!(v);
                        self.kube("PUT", Some(name), Some(body))?
                    }
                };
                if status == 409 {
                    return Err(conflict());
                }
                if status != 200 && status != 201 {
                    return Err(other(format!("state write failed: HTTP {status}")));
                }
                let new = reply.pointer("/metadata/resourceVersion").and_then(Value::as_str);
                Ok(new.ok_or_else(|| other("write returned no resourceVersion"))?.to_owned())
            }
            Store::File { path } => {
                let with = |suffix: &str| PathBuf::from(format!("{}{suffix}", path.display()));
                let lock = fs::OpenOptions::new().create(true).append(true).open(with(".lock"))?;
                lock.lock()?;
                let current = read_doc(path)?.and_then(|d| d["version"].as_u64());
                if current.map(|v| v.to_string()).as_deref() != version {
                    return Err(conflict());
                }
                let new = current.map_or(1, |v| v + 1);
                let tmp = with(".tmp");
                let mut file = fs::File::create(&tmp)?;
                file.write_all(&serde_json::to_vec_pretty(&json!({"version": new, "state": state}))?)?;
                file.sync_all()?;
                fs::rename(&tmp, path)?;
                Ok(new.to_string())
            }
        }
    }

    fn kube(&self, method: &str, name: Option<&str>, body: Option<Value>) -> Result<(u16, Value)> {
        let Store::ConfigMap { http, api, namespace, token_file, .. } = self else {
            return Err(other("not a ConfigMap store"));
        };
        let mut url = format!("{api}/api/v1/namespaces/{namespace}/configmaps");
        if let Some(name) = name {
            url.push('/');
            url.push_str(name);
        }
        let token = match token_file {
            Some(path) => fs::read_to_string(path)?.trim().to_owned(),
            None => String::new(),
        };
        let bearer = format!("Bearer {token}");
        http.json(method, &url, &[("Authorization", &bearer)], body.as_ref())
    }
}

fn read_doc(path: &PathBuf) -> Result<Option<Value>> {
    match fs::read(path) {
        Ok(raw) => Ok(Some(serde_json::from_slice(&raw)?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("ququ-{name}-{}", std::process::id()))
    }

    #[test]
    fn file_store_round_trips_and_refuses_a_stale_writer() {
        let path = temp("cas");
        let _ = fs::remove_file(&path);
        let store = Store::File { path: path.clone() };
        let (mut state, version) = store.load().unwrap();
        assert!(version.is_none());
        state.seq = 7;
        assert_eq!(store.save(&state, None).unwrap(), "1");
        let (_, version) = store.load().unwrap();
        state.seq = 8;
        store.save(&state, version.as_deref()).unwrap();
        state.seq = 9;
        assert!(matches!(store.save(&state, version.as_deref()), Err(Error::Conflict(_))));
        assert_eq!(store.load().unwrap().0.seq, 8);
        fs::write(&path, r#"{"version":1,"state":{"version":99}}"#).unwrap();
        assert!(matches!(store.load(), Err(Error::Halt(_))));
        let _ = fs::remove_file(path);
    }

    #[test]
    fn reads_state_the_python_controller_wrote() {
        let raw = json!({"version": 1, "seq": 2, "queue": [{"iid": 4, "seq": 1, "enqueued_at": 5,
            "trusted": [], "blocked_on": null}], "cars": [], "landing": null, "cleanup": [],
            "stopped": {}, "history": [], "halted": null});
        assert_eq!(parse(raw).unwrap().queue[0].iid, 4);
    }
}
