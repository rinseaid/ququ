//! One thread per train, so a slow or broken repository holds up only itself.
use crate::config::{Service, Train};
use crate::forge::Forge;
use crate::git::Git;
use crate::http::Http;
use crate::state::CarStatus;
use crate::train::{Controller, Tick};
use crate::util::{clip, Error, Result};
use serde::Serialize;
use serde_json::{json, Value};
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub fn emit(event: &str, mut fields: Value) {
    if let Some(said) = crate::say::narrate(event, &fields) {
        fields["msg"] = said.into();
    }
    fields["event"] = event.into();
    println!("{}", line(&fields));
}

/// JSON spaced as the Python controller wrote it, so log matches keep working.
fn line(value: &Value) -> String {
    struct Spaced;
    impl serde_json::ser::Formatter for Spaced {
        fn begin_array_value<W: ?Sized + Write>(&mut self, w: &mut W, first: bool) -> std::io::Result<()> {
            if first {
                Ok(())
            } else {
                w.write_all(b", ")
            }
        }
        fn begin_object_key<W: ?Sized + Write>(&mut self, w: &mut W, first: bool) -> std::io::Result<()> {
            if first {
                Ok(())
            } else {
                w.write_all(b", ")
            }
        }
        fn begin_object_value<W: ?Sized + Write>(&mut self, w: &mut W) -> std::io::Result<()> {
            w.write_all(b": ")
        }
    }
    let mut out = vec![];
    let mut serializer = serde_json::Serializer::with_formatter(&mut out, Spaced);
    match value.serialize(&mut serializer) {
        Ok(()) => String::from_utf8_lossy(&out).into_owned(),
        Err(_) => value.to_string(),
    }
}

#[derive(Clone, Default, Serialize)]
pub struct Item {
    pub pull_request: u64,
    pub title: String,
    pub position: Option<usize>,
    pub status: String,
}

/// What the panel shows, kept in memory and refreshed after every tick.
#[derive(Clone, Default, Serialize)]
pub struct View {
    pub branch: String,
    pub halted: Option<String>,
    pub failing: bool,
    pub items: Vec<Item>,
}

pub struct Live {
    pub train: Train,
    pub wake: SyncSender<()>,
    pub view: Mutex<View>,
    pub ticked: Mutex<Instant>,
}

pub fn controller(train: &Train, log: crate::train::Logger) -> Result<Controller> {
    let token = std::fs::read_to_string(&train.token_file)?.trim().to_owned();
    let forge = Forge::new(train.cfg.clone(), token.clone(), Http { follow: true, ca: None });
    Ok(Controller::new(train.cfg.clone(), forge, Git::new(&train.cfg, &token), train.store.open()?, log))
}

/// One tick with its log line decided by the caller. Errors are logged here and reported as None.
pub fn step(c: &mut Controller) -> Option<Tick> {
    match c.tick() {
        Ok(result) => Some(result),
        Err(Error::Conflict(error)) => {
            c.log("conflict", json!({"error": error}));
            None
        }
        Err(error) => {
            c.log("error", json!({"error": clip(&error.to_string(), 300)}));
            None
        }
    }
}

pub fn log_tick(c: &Controller, result: Tick, beat: u64) {
    c.log(
        "tick",
        json!({"result": result.word(), "beat": beat, "cars": c.state.cars.len(), "queue": c.state.queue.len()}),
    );
}

fn view(c: &Controller) -> Vec<Item> {
    let title = |iid: u64| c.titles.get(&iid).cloned().unwrap_or_default();
    let cars = c.state.cars.iter().enumerate().map(|(i, car)| Item {
        pull_request: car.iid,
        title: title(car.iid),
        position: Some(i + 1),
        status: match car.status {
            CarStatus::Building => "building",
            CarStatus::Testing => "testing",
            CarStatus::Passed => "passed",
            CarStatus::Failed => "failed",
        }
        .into(),
    });
    let queue = c.state.queue.iter().map(|e| Item {
        pull_request: e.iid,
        title: title(e.iid),
        position: None,
        status: "queued".into(),
    });
    cars.chain(queue).collect()
}

/// A tick is logged when its result changes, and otherwise as a heartbeat. Silence for longer than
/// the heartbeat means the train is stuck.
pub struct Heartbeat {
    every: Duration,
    last: Option<(Tick, Instant)>,
    pub beats: u64,
}

impl Heartbeat {
    pub fn new(every: Duration) -> Heartbeat {
        Heartbeat { every, last: None, beats: 0 }
    }

    pub fn due(&mut self, result: Tick, at: Instant) -> bool {
        if self.last.is_some_and(|(r, t)| r == result && at.duration_since(t) < self.every) {
            return false;
        }
        self.last = Some((result, at));
        self.beats += 1;
        true
    }
}

/// How long to sleep after a pass. Failures back off so a broken repository does not hammer the
/// forge; a webhook still wakes it at once.
pub fn delay(result: Option<Tick>, failures: u32, poll: u64) -> Duration {
    match result {
        None | Some(Tick::Halted) => Duration::from_secs((poll << failures.min(6)).min(poll.max(300))),
        Some(Tick::Landing | Tick::Merged) => Duration::from_secs(poll.min(5)),
        Some(_) => Duration::from_secs(poll),
    }
}

fn drive(live: &Live, wake: &Receiver<()>, stop: &AtomicBool, poll: u64, heartbeat: u64, tag: bool) {
    let name = live.train.name.clone();
    let logger = move || {
        let repo = tag.then(|| name.clone());
        Box::new(move |event: &str, mut fields: Value| {
            if let Some(repo) = &repo {
                fields["repo"] = repo.as_str().into();
            }
            emit(event, fields)
        }) as crate::train::Logger
    };
    let mut heart = Heartbeat::new(Duration::from_secs(heartbeat));
    let (mut current, mut failures) = (None, 0);
    while !stop.load(Ordering::SeqCst) {
        if current.is_none() {
            match controller(&live.train, logger()) {
                Ok(c) => current = Some(c),
                Err(error) => logger()("error", json!({"error": clip(&error.to_string(), 300)})),
            }
        }
        let result = current.as_mut().and_then(step);
        failures = if matches!(result, None | Some(Tick::Halted)) { failures + 1 } else { 0 };
        if let Ok(mut view_) = live.view.lock() {
            view_.failing = result.is_none();
            if let (Some(c), Some(_)) = (&current, result) {
                view_.halted = c.state.halted.clone();
                view_.items = view(c);
            }
        }
        if let (Some(c), Some(result)) = (&current, result) {
            if heart.due(result, Instant::now()) {
                log_tick(c, result, heart.beats);
            }
        }
        // A token file that changed is picked up by building the controller again.
        if result.is_none() {
            current = None;
        }
        if let Ok(mut ticked) = live.ticked.lock() {
            *ticked = Instant::now();
        }
        if stop.load(Ordering::SeqCst) {
            break;
        }
        if wake.recv_timeout(delay(result, failures, poll)).is_ok() {
            // Several events arrive together for one change; let them land in one pass.
            std::thread::sleep(Duration::from_millis(500));
            while wake.try_recv().is_ok() {}
        }
    }
}

/// Runs every train until SIGTERM or SIGINT. Stopping between ticks leaves no step half done.
pub fn run(service: Service, tag: bool) -> Result<()> {
    let stop = Arc::new(AtomicBool::new(false));
    for signal in [signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT] {
        signal_hook::flag::register(signal, stop.clone())?;
    }
    let (poll, heartbeat) = (service.poll_seconds, service.heartbeat_seconds);
    let mut lives = vec![];
    let mut threads = vec![];
    for train in service.trains {
        let (wake, woken) = sync_channel(1);
        let view = View { branch: train.cfg.target_branch.clone(), ..View::default() };
        let live = Arc::new(Live { train, wake, view: Mutex::new(view), ticked: Mutex::new(Instant::now()) });
        lives.push(live.clone());
        let stop = stop.clone();
        threads.push(std::thread::spawn(move || drive(&live, &woken, &stop, poll, heartbeat, tag)));
    }
    let lives = Arc::new(lives);
    if let Some(listen) = &service.listen {
        let stale = Duration::from_secs((heartbeat * 2).max(2400));
        crate::web::serve(listen, lives.clone(), stale)?;
    }
    while !stop.load(Ordering::SeqCst) {
        if threads.iter().any(|t| t.is_finished()) {
            return Err(crate::util::other("a train thread stopped unexpectedly"));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    for live in lives.iter() {
        let _ = live.wake.try_send(());
    }
    for thread in threads {
        let _ = thread.join();
    }
    emit("stopped-by-sigterm", json!({}));
    Ok(())
}

/// `TRAIN_ENABLED` is not true: stay running, read nothing, write nothing.
pub fn idle_disabled(repo: &str) -> Result<()> {
    let stop = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(signal_hook::consts::SIGTERM, stop.clone())?;
    emit("disabled", json!({"train": repo}));
    while !stop.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(100));
    }
    emit("stopped-by-sigterm", json!({}));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heartbeat_logs_changes_at_once_and_sameness_on_the_interval() {
        let mut h = Heartbeat::new(Duration::from_secs(600));
        let t = Instant::now();
        assert!(h.due(Tick::Idle, t));
        assert!(!h.due(Tick::Idle, t + Duration::from_secs(599)));
        assert!(h.due(Tick::Testing, t + Duration::from_secs(599)));
        assert!(h.due(Tick::Testing, t + Duration::from_secs(1200)));
        assert_eq!(h.beats, 3);
    }

    #[test]
    fn failures_back_off_to_five_minutes() {
        assert_eq!(delay(Some(Tick::Idle), 0, 15).as_secs(), 15);
        assert_eq!(delay(None, 1, 15).as_secs(), 30);
        assert_eq!(delay(Some(Tick::Halted), 30, 15).as_secs(), 300);
        assert_eq!(delay(Some(Tick::Landing), 0, 60).as_secs(), 5);
    }
}
