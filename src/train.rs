//! The train. Every tick re-reads the forge before acting, and every external write is preceded by a
//! state write naming it, so a crash at any step resumes by reconciling what actually exists.
use crate::config::Config;
use crate::forge::{Forge, Mr, Pipeline, FAILED, PASSED};
use crate::git::Git;
use crate::state::*;
use crate::util::{clip, now, other, short, Error, Result};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};

pub const CAR_PREFIX: &str = "merge-train";
const HISTORY_LIMIT: usize = 200;
const STOPPED_LIMIT: usize = 200;
const MAX_LANDING_FAILURES: u32 = 5;

fn missing_source_branch(branch: &str) -> bool {
    branch.is_empty() || branch.starts_with("refs/pull/") || branch.starts_with("refs/merge-requests/")
}

fn missing_source_reason(branch: &str) -> String {
    if missing_source_branch(branch) {
        "its source branch was deleted".into()
    } else {
        format!("its source branch `{branch}` does not exist")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tick {
    Idle,
    Waiting,
    Testing,
    Built,
    Landing,
    Merged,
    Stopped,
    LandingAborted,
    Halted,
}

impl Tick {
    pub fn word(self) -> &'static str {
        match self {
            Tick::Idle => "idle",
            Tick::Waiting => "waiting",
            Tick::Testing => "testing",
            Tick::Built => "built",
            Tick::Landing => "landing",
            Tick::Merged => "merged",
            Tick::Stopped => "stopped",
            Tick::LandingAborted => "landing-aborted",
            Tick::Halted => "halted",
        }
    }
}

/// Whether a queued request may get a car now.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ready {
    No,
    Yes,
    /// Its own pipeline is still running: the car may be tested, not yet landed.
    Early,
}

pub type Logger = Box<dyn Fn(&str, Value) + Send>;

pub struct Controller {
    pub cfg: Config,
    forge: Forge,
    git: Git,
    store: Store,
    log: Logger,
    pub state: State,
    version: Option<String>,
    me: i64,
    project_id: i64,
    /// Titles of assigned requests, for the panel. Not durable.
    pub titles: HashMap<u64, String>,
}

/// A head the train itself produced needs no pipeline of its own to ride again.
fn trust(entry: &mut Entry, head: &str) {
    if !entry.trusted.iter().any(|h| h == head) {
        entry.trusted.push(head.to_owned());
        entry.trusted.sort();
    }
}

impl Controller {
    pub fn new(cfg: Config, forge: Forge, git: Git, store: Store, log: Logger) -> Controller {
        Controller {
            cfg,
            forge,
            git,
            store,
            log,
            state: State::default(),
            version: None,
            me: 0,
            project_id: 0,
            titles: HashMap::new(),
        }
    }

    pub fn log(&self, event: &str, fields: Value) {
        (self.log)(event, fields)
    }

    fn commit(&mut self) -> Result<()> {
        self.version = Some(self.store.save(&self.state, self.version.as_deref())?);
        Ok(())
    }

    fn record(&mut self, iid: u64, outcome: &str, extra: Value) {
        let mut entry = json!({"mr": iid, "outcome": outcome, "at": now()});
        if let (Some(entry), Some(extra)) = (entry.as_object_mut(), extra.as_object()) {
            entry.extend(extra.clone());
        }
        self.state.history.push(entry);
        let excess = self.state.history.len().saturating_sub(HISTORY_LIMIT);
        self.state.history.drain(..excess);
        let mut fields = extra;
        fields["mr"] = iid.into();
        self.log(outcome, fields);
    }

    fn car(&self, seq: u64) -> Option<usize> {
        self.state.cars.iter().position(|c| c.seq == seq)
    }

    fn queued(&self, iid: u64) -> Option<usize> {
        self.state.queue.iter().position(|e| e.iid == iid)
    }

    // tick ---------------------------------------------------------------------------------------

    /// One reconcile pass.
    pub fn tick(&mut self) -> Result<Tick> {
        (self.state, self.version) = self.store.load()?;
        match self.preflight() {
            Err(Error::Halt(reason)) => {
                // Logged when the reason changes; while it holds, the heartbeat tick says so.
                if self.state.halted.as_deref() != Some(&reason) {
                    self.state.halted = Some(reason.clone());
                    self.commit()?;
                    self.log("halted", json!({"reason": reason}));
                }
                return Ok(Tick::Halted);
            }
            other => other?,
        }
        if let Some(reason) = self.state.halted.take() {
            self.log("unhalted", json!({"reason": reason}));
            self.commit()?;
        }
        self.cleanup()?;
        if self.state.landing.is_some() {
            return self.land();
        }
        let target = self.forge.branch_head(&self.cfg.target_branch)?;
        let target = target.ok_or_else(|| other(format!("target branch {} does not exist", self.cfg.target_branch)))?;
        let assigned = self.intake()?;
        self.reconcile(&target, &assigned)?;
        if let Some(verdict) = self.evaluate(&target)? {
            return Ok(verdict);
        }
        let built = self.build(&target, &assigned)?;
        Ok(if !self.state.cars.is_empty() {
            Tick::Testing
        } else if built {
            Tick::Built
        } else if !self.state.queue.is_empty() {
            Tick::Waiting
        } else {
            Tick::Idle
        })
    }

    fn preflight(&mut self) -> Result<()> {
        self.me = self.forge.check_identity()?;
        self.project_id = self.forge.check_project()?;
        Ok(())
    }

    // intake -------------------------------------------------------------------------------------

    /// Read the assigned requests; enqueue new ones and drop withdrawn waiting ones.
    fn intake(&mut self) -> Result<BTreeMap<u64, Mr>> {
        let rows = self.forge.assigned(self.me)?;
        let order: Vec<u64> = rows.iter().map(|mr| mr.iid).collect();
        let mut assigned = BTreeMap::new();
        for mr in rows {
            assigned.entry(mr.iid).or_insert(mr);
        }
        self.titles = assigned.values().map(|mr| (mr.iid, mr.title.clone())).collect();
        let mut changed = false;
        let mut held: HashSet<u64> =
            self.state.cars.iter().map(|c| c.iid).chain(self.state.queue.iter().map(|e| e.iid)).collect();
        for iid in order {
            if !held.insert(iid) {
                continue;
            }
            let key = iid.to_string();
            if let Some(stopped) = self.state.stopped.get(&key) {
                if assigned[&iid].sha == stopped.head && !stopped.released {
                    // Our own hand-back has not happened yet: finish it, do not requeue.
                    self.release(iid)?;
                    continue;
                }
                // A new head, or a person assigned the train again after it let go: a new request.
                self.state.stopped.remove(&key);
            }
            self.enqueue(iid);
            changed = true;
        }
        for (key, stopped) in &mut self.state.stopped {
            if !stopped.released && !key.parse().is_ok_and(|iid| assigned.contains_key(&iid)) {
                stopped.released = true;
                changed = true;
            }
        }
        let gone: Vec<u64> = self.state.queue.iter().map(|e| e.iid).filter(|iid| !assigned.contains_key(iid)).collect();
        for iid in gone {
            self.state.queue.retain(|e| e.iid != iid);
            self.record(iid, "withdrawn", json!({"reason": "no longer assigned to the train"}));
            changed = true;
        }
        if changed {
            self.commit()?;
        }
        Ok(assigned)
    }

    fn enqueue(&mut self, iid: u64) {
        self.state.seq += 1;
        let seq = self.state.seq;
        self.state.queue.push(Entry { iid, seq, enqueued_at: now(), ..Entry::default() });
        self.log("enqueued", json!({"mr": iid, "seq": seq}));
    }

    // reconcile ----------------------------------------------------------------------------------

    /// The train must still be a chain on the current target, of unchanged merge requests.
    fn reconcile(&mut self, target: &str, assigned: &BTreeMap<u64, Mr>) -> Result<()> {
        if self.state.cars.first().is_some_and(|c| c.base != target) {
            return self.discard(0, &format!("the target branch moved outside the train, to {}", short(target)), true);
        }
        for i in 0..self.state.cars.len() {
            let car = self.state.cars[i].clone();
            let Some(mr) = assigned.get(&car.iid) else {
                self.record(car.iid, "withdrawn", json!({"reason": "no longer assigned to the train"}));
                return self.discard(i, &format!("!{} left the train", car.iid), false);
            };
            if mr.sha != car.mr_head && mr.sha != car.head {
                return self.discard(i, &format!("!{} was pushed to ({})", car.iid, short(&mr.sha)), true);
            }
            if mr.draft {
                self.discard(i, &format!("!{} was marked draft", car.iid), false)?;
                return self.stop(&car.entry, &mr.sha, "it was marked draft", "");
            }
            if missing_source_branch(&mr.source_branch) {
                let reason = missing_source_reason(&mr.source_branch);
                self.discard(i, &format!("!{}'s source branch is missing", car.iid), false)?;
                return self.stop(&car.entry, &mr.sha, &reason, "");
            }
        }
        Ok(())
    }

    /// Drop cars[index..]. Their requests go back to the front of the queue in train order.
    fn discard(&mut self, index: usize, reason: &str, requeue_self: bool) -> Result<()> {
        let dropped: Vec<Car> = self.state.cars.drain(index..).collect();
        if index == 0 {
            (self.state.landing_failures, self.state.retry_landing_at) = (0, 0);
        }
        let skip = usize::from(!requeue_self);
        let back: Vec<Entry> =
            dropped.iter().skip(skip).map(|c| Entry { blocked_on: None, ..c.entry.clone() }).collect();
        self.state.queue.splice(0..0, back);
        for car in &dropped {
            self.state.cleanup.push(Cleanup {
                branch: car.branch.clone(),
                car_mr: car.car_mr,
                close: true,
                since: now(),
            });
        }
        let seqs: Vec<u64> = dropped.iter().map(|c| c.seq).collect();
        let mrs: Vec<u64> = dropped.iter().map(|c| c.iid).collect();
        self.log("discarded", json!({"reason": reason, "cars": seqs, "mrs": mrs}));
        self.commit()
    }

    // pipelines ------------------------------------------------------------------------------------

    /// Read every car's pipeline; blame the first failure whose cars ahead all passed; land the
    /// leading passed cars.
    fn evaluate(&mut self, target: &str) -> Result<Option<Tick>> {
        let seqs: Vec<u64> = self.state.cars.iter().map(|c| c.seq).collect();
        for seq in seqs {
            let Some(i) = self.car(seq) else { continue }; // dropped by an earlier car's step
            match self.state.cars[i].status {
                CarStatus::Building => self.open_car(seq)?,
                CarStatus::Testing => self.read_car(seq)?,
                _ => {}
            }
        }
        let pending: Vec<u64> = self.state.cars.iter().filter(|c| c.own == Own::Pending).map(|c| c.seq).collect();
        for seq in pending {
            let Some(i) = self.car(seq) else { continue };
            if !self.read_own(i)? {
                let reason = format!("!{}'s own pipeline did not pass", self.state.cars[i].iid);
                self.discard(i, &reason, true)?;
                return Ok(Some(Tick::Testing));
            }
        }
        let first = self.state.cars.iter().position(|c| c.status != CarStatus::Passed);
        if let Some(i) = first.filter(|i| self.state.cars[*i].status == CarStatus::Failed) {
            let car = self.state.cars[i].clone();
            let reason = car.failure.clone().unwrap_or_default();
            self.discard(i, &format!("car {} failed: {reason}", car.seq), false)?;
            let name = car.car_mr.map_or(car.branch.clone(), |mr| format!("!{mr}"));
            let detail = format!(
                "Car {name} tested {}, the target {} plus this merge request and the ones ahead of it, \
                 which had all passed.",
                short(&car.head),
                short(target)
            );
            self.stop(&car.entry, &car.mr_head, &format!("its train car failed: {reason}"), &detail)?;
            return Ok(Some(Tick::Stopped));
        }
        let prefix =
            self.state.cars.iter().take_while(|c| c.status == CarStatus::Passed && c.own == Own::Passed).count();
        if prefix > 0 && now() >= self.state.retry_landing_at {
            return self.start_landing(prefix, target).map(Some);
        }
        Ok(None)
    }

    fn newest(runs: Vec<Pipeline>) -> Option<Pipeline> {
        runs.into_iter().max_by_key(|p| p.id)
    }

    /// An early car lands only after its request's own pipeline passed too: some checks run only
    /// there. False drops the car; its request goes back to the queue, where ready() retries or stops it.
    fn read_own(&mut self, i: usize) -> Result<bool> {
        let car = self.state.cars[i].clone();
        let runs = self.forge.pipelines(car.iid)?.into_iter().filter(|p| p.sha == car.mr_head).collect();
        let status = Self::newest(runs).map(|p| p.status);
        match status.as_deref() {
            Some(PASSED) => {
                let car = &mut self.state.cars[i];
                car.own = Own::Passed;
                trust(&mut car.entry, &car.head);
                let fields = json!({"car": car.seq, "mr": car.iid});
                self.commit()?;
                self.log("own-passed", fields);
            }
            Some(status) if FAILED.contains(&status) => return Ok(false),
            _ if now() - car.built_at > self.cfg.ci_timeout => {
                // A stuck run must not hold the cars behind it.
                self.state.cars[i].entry.not_early = Some(car.mr_head);
                return Ok(false);
            }
            _ => {}
        }
        Ok(true)
    }

    fn read_car(&mut self, seq: u64) -> Result<()> {
        let Some(i) = self.car(seq) else { return Ok(()) };
        let car = self.state.cars[i].clone();
        let opened = car.opened_at.unwrap_or(car.built_at);
        let Some(run) = Self::newest(self.forge.car_runs(&car)?) else {
            let waited = now() - opened;
            if !car.pipeline_requested && waited > self.cfg.pipeline_appear {
                self.state.cars[i].pipeline_requested = true;
                self.commit()?;
                let (status, body) = self.forge.request_car_run(&car)?;
                self.log(
                    "pipeline-requested",
                    json!({"car": seq, "status": status, "body": clip(&body.to_string(), 200)}),
                );
            } else if car.pipeline_requested && waited > 2 * self.cfg.pipeline_appear {
                self.fail_car(i, self.forge.no_run_reason().to_owned())?;
            }
            return Ok(());
        };
        if car.pipeline != Some(run.id) {
            self.state.cars[i].pipeline = Some(run.id);
            self.commit()?;
        }
        if run.status == PASSED {
            self.state.cars[i].status = CarStatus::Passed;
            self.commit()?;
            self.log("car-passed", json!({"car": seq, "mr": car.iid, "pipeline": run.id, "head": car.head}));
        } else if run.status == "failed" && car.retried.is_none() {
            self.state.cars[i].retried = Some(run.id);
            self.state.cars[i].retried_at = Some(now());
            self.commit()?;
            let retried = self.forge.retry_run(&run)?;
            self.log(
                "car-retried",
                json!({"car": seq, "mr": car.iid, "pipeline": run.id, "ok": retried.is_ok(),
                                           "body": retried.as_ref().err().map(|b| clip(b, 200))}),
            );
            if retried.is_ok() {
                // The forge is rerunning it; the next read sees the new status.
            } else if !self.forge.api_retry() && !car.retriggered {
                // The forge cannot rerun a run: one empty commit re-triggers the car on a new head.
                self.state.cars[i].retriggered = true;
                match self.retrigger_push(&car.branch, &car.head)? {
                    None => {
                        self.fail_car(i, format!("pipeline {} failed and the retrigger push was refused", run.id))?
                    }
                    Some(new) => {
                        let c = &mut self.state.cars[i];
                        (c.head, c.pipeline, c.opened_at) = (new.clone(), None, Some(now()));
                        // Later cars omit the retry commit. Landing their heads would leave this
                        // request open even though its changes reached the target.
                        if i + 1 < self.state.cars.len() {
                            self.discard(i + 1, &format!("car {seq} has a new head after retry"), true)?;
                        } else {
                            self.commit()?;
                        }
                        self.log("car-retriggered", json!({"car": seq, "mr": car.iid, "head": new}));
                    }
                }
            } else {
                self.fail_car(i, format!("pipeline {} failed", run.id))?;
            }
        } else if FAILED.contains(&run.status.as_str()) {
            let after = if car.retried == Some(run.id) { " after one retry" } else { "" };
            self.fail_car(i, format!("pipeline {} {}{after}", run.id, run.status))?;
        } else if now() - car.retried_at.unwrap_or(opened) > self.cfg.ci_timeout {
            let minutes = self.cfg.ci_timeout / 60;
            self.fail_car(i, format!("pipeline {} did not finish in {minutes} minutes", run.id))?;
        }
        Ok(())
    }

    fn fail_car(&mut self, i: usize, reason: String) -> Result<()> {
        let car = &mut self.state.cars[i];
        (car.status, car.failure) = (CarStatus::Failed, Some(reason.clone()));
        let fields = json!({"car": car.seq, "mr": car.iid, "reason": reason});
        self.commit()?;
        self.log("car-failed", fields);
        Ok(())
    }

    /// One empty commit on top of `expect`, pushed under a lease, so a forge with no rerun API still
    /// gets a fresh run of the same code. None if the branch moved or the push was refused.
    fn retrigger_push(&mut self, branch: &str, expect: &str) -> Result<Option<String>> {
        self.git.ensure()?;
        self.git.fetch(&[&format!("+refs/heads/{branch}:refs/train/retrigger")])?;
        if self.git.rev("refs/train/retrigger")?.as_deref() != Some(expect) {
            return Ok(None);
        }
        self.git.run(&["checkout", "--quiet", "--detach", "--force", "refs/train/retrigger"])?;
        let message = format!("merge-train: retrigger {branch} after a failed pipeline");
        self.git.run(&["commit", "--quiet", "--allow-empty", "-m", &message])?;
        let new = self.git.rev("HEAD")?.ok_or_else(|| other("no HEAD after commit"))?;
        let (ok, _) = self.git.push(&new, &format!("refs/heads/{branch}"), expect, &[])?;
        Ok(ok.then_some(new))
    }

    // building -------------------------------------------------------------------------------------

    /// Fill the train up to its depth from the queue, in order, skipping requests not ready.
    fn build(&mut self, target: &str, assigned: &BTreeMap<u64, Mr>) -> Result<bool> {
        let mut built = false;
        let waiting: Vec<u64> = self.state.queue.iter().map(|e| e.iid).collect();
        for iid in waiting {
            if self.state.cars.len() >= self.cfg.depth {
                break;
            }
            let Some(mr) = assigned.get(&iid) else { continue };
            let ready = self.ready(iid, mr)?;
            if ready == Ready::No {
                continue;
            }
            let base = self.state.cars.last().map_or(target.to_owned(), |c| c.head.clone());
            // A block means "conflicts with the cars ahead; wait until they land". Once the base is
            // the target itself there is nothing ahead to wait for: retry.
            let blocked = self.queued(iid).is_some_and(|q| self.state.queue[q].blocked_on.as_deref() == Some(&base));
            if blocked && base != target {
                continue;
            }
            built |= self.add_car(iid, mr, &base, target, ready == Ready::Early)?;
        }
        Ok(built)
    }

    fn stop_queued(&mut self, q: usize, head: &str, reason: &str) -> Result<()> {
        let entry = self.state.queue[q].clone();
        self.stop(&entry, head, reason, "")
    }

    /// Cheap checks before a request may enter the train. `No` means wait, or it was stopped.
    fn ready(&mut self, iid: u64, mr: &Mr) -> Result<Ready> {
        let Some(q) = self.queued(iid) else { return Ok(Ready::No) };
        let sha = mr.sha.clone();
        if mr.source_project_id != Some(self.project_id) {
            self.stop_queued(q, &sha, "merge requests from forks are not trained")?;
            return Ok(Ready::No);
        }
        if mr.draft {
            self.stop_queued(q, &sha, "it is a draft")?;
            return Ok(Ready::No);
        }
        if missing_source_branch(&mr.source_branch) {
            self.stop_queued(q, &sha, &missing_source_reason(&mr.source_branch))?;
            return Ok(Ready::No);
        }
        if self.cfg.required_approvals > 0 && self.forge.approvals(iid)? < self.cfg.required_approvals {
            return Ok(Ready::No); // stays queued rather than entering the train
        }
        let entry = self.state.queue[q].clone();
        if entry.trusted.contains(&sha) {
            return Ok(Ready::Yes);
        }
        if entry.retriggered
            && entry.retried.as_deref() == Some(&sha)
            && now() - entry.retriggered_at < 2 * self.cfg.ci_timeout
        {
            // The retrigger push landed but the forge has not recorded the new head yet.
            return Ok(Ready::No);
        }
        let runs = self.forge.pipelines(iid)?.into_iter().filter(|p| p.sha == sha).collect();
        let Some(run) = Self::newest(runs) else { return Ok(Ready::No) };
        if run.status == PASSED {
            return Ok(Ready::Yes);
        }
        if run.status == "failed" && entry.retried.as_deref() != Some(&sha) {
            self.state.queue[q].retried = Some(sha.clone());
            self.commit()?;
            let retried = self.forge.retry_run(&run)?;
            self.log(
                "own-retried",
                json!({"mr": iid, "pipeline": run.id, "ok": retried.is_ok(),
                                           "body": retried.as_ref().err().map(|b| clip(b, 200))}),
            );
            if retried.is_ok() {
                return Ok(Ready::No);
            }
            if !self.forge.api_retry() && !entry.retriggered {
                match self.retrigger_push(&mr.source_branch, &sha)? {
                    None => self.log("own-retriggered", json!({"mr": iid, "head": "refused"})),
                    Some(new) => {
                        self.state.queue[q].retriggered = true;
                        self.state.queue[q].retriggered_at = now();
                        self.commit()?;
                        self.log("own-retriggered", json!({"mr": iid, "head": new}));
                        return Ok(Ready::No);
                    }
                }
            }
        }
        if FAILED.contains(&run.status.as_str()) {
            let after = if self.state.queue[q].retried.as_deref() == Some(&sha) { " after one retry" } else { "" };
            self.stop_queued(q, &sha, &format!("its own pipeline {} is {}{after}", run.id, run.status))?;
            return Ok(Ready::No);
        }
        let stuck = self.state.queue[q].not_early.as_deref() == Some(&sha);
        Ok(if self.cfg.early_cars && !stuck { Ready::Early } else { Ready::No })
    }

    fn add_car(&mut self, iid: u64, mr: &Mr, base: &str, target: &str, early: bool) -> Result<bool> {
        let head = mr.sha.as_str();
        let Some(q) = self.queued(iid) else { return Ok(false) };
        if missing_source_branch(&mr.source_branch) || self.forge.branch_head(&mr.source_branch)?.is_none() {
            self.stop_queued(q, head, &missing_source_reason(&mr.source_branch))?;
            return Ok(false);
        }
        self.git.ensure()?;
        self.git.fetch(&[
            &format!("+refs/heads/{}:refs/train/target", self.cfg.target_branch),
            &format!("+{}:refs/train/mr", self.forge.mr_ref(iid)),
            &format!("+refs/heads/{CAR_PREFIX}/*:refs/train/cars/*"),
        ])?;
        if self.git.rev("refs/train/target")?.as_deref() != Some(target)
            || self.git.rev("refs/train/mr")?.as_deref() != Some(head)
        {
            return Ok(false); // the forge moved between the API read and the fetch: next tick
        }
        if self.git.rev(base)?.is_none() {
            return Err(other(format!("car base {} is not fetchable", short(base))));
        }
        let branch = self.cfg.target_branch.clone();
        let Some(upstream) = self.git.merge_base(target, head)? else {
            self.stop_queued(q, head, &format!("it shares no history with {branch}"))?;
            return Ok(false);
        };
        let Some(new) = self.git.rebase(head, base, &upstream)? else {
            if base == target {
                let reason =
                    format!("it conflicts with {branch} ({}); rebase it and assign the train again", short(target));
                self.stop_queued(q, head, &reason)?;
            } else {
                self.state.queue[q].blocked_on = Some(base.to_owned());
                self.commit()?;
                self.log(
                    "blocked",
                    json!({"mr": iid, "on": base,
                    "reason": "conflicts with the merge requests ahead of it; waits until they land"}),
                );
            }
            return Ok(false);
        };
        if new == base {
            self.stop_queued(q, head, &format!("its changes are already in {branch}"))?;
            return Ok(false);
        }
        self.state.seq += 1;
        let seq = self.state.seq;
        let mut entry = self.state.queue.remove(q);
        if !early {
            trust(&mut entry, &new);
        }
        let members: Vec<u64> = self.state.cars.iter().map(|c| c.iid).chain([iid]).collect();
        self.state.cars.push(Car {
            seq,
            iid,
            entry,
            mr_head: head.to_owned(),
            base: base.to_owned(),
            head: new.clone(),
            branch: format!("{CAR_PREFIX}/{branch}/{seq}"),
            car_mr: None,
            pipeline: None,
            status: CarStatus::Building,
            failure: None,
            built_at: now(),
            opened_at: None,
            pipeline_requested: false,
            members: members.clone(),
            retried: None,
            retried_at: None,
            retriggered: false,
            own: if early { Own::Pending } else { Own::Passed },
        });
        self.commit()?;
        self.log("car-built", json!({"car": seq, "mr": iid, "base": base, "head": new, "members": members}));
        self.open_car(seq)?;
        Ok(true)
    }

    fn testing(&mut self, i: usize, car_mr: Option<u64>) -> Result<()> {
        let car = &mut self.state.cars[i];
        (car.car_mr, car.status, car.opened_at) = (car_mr, CarStatus::Testing, Some(now()));
        self.commit()
    }

    /// Push the car branch and, on GitLab, open its merge request. Idempotent: each step checks the
    /// forge first.
    fn open_car(&mut self, seq: u64) -> Result<()> {
        let Some(i) = self.car(seq) else { return Ok(()) };
        let car = self.state.cars[i].clone();
        if self.forge.car_requests() {
            if let Some(mr) = self.forge.open_mrs_from(&car.branch)?.first() {
                return self.testing(i, Some(mr.iid));
            }
        }
        match self.forge.branch_head(&car.branch)? {
            None => {
                self.git.ensure()?;
                if self.git.rev(&car.head)?.is_none() {
                    // Built, then the process restarted before the push: rebuild, don't fail it.
                    return self.discard(i, &format!("car {seq}'s commit was lost before it was pushed"), true);
                }
                let name = format!("refs/heads/{}", car.branch);
                let (ok, message) = self.git.push(&car.head, &name, "", self.forge.push_options())?;
                if !ok {
                    self.log("car-push-failed", json!({"car": seq, "message": message}));
                    return Ok(());
                }
            }
            Some(current) if current != car.head => {
                let reason = format!("car branch {} holds {}, not {}", car.branch, short(&current), short(&car.head));
                return self.discard(i, &reason, true);
            }
            Some(_) => {}
        }
        if !self.forge.car_requests() {
            self.testing(i, None)?;
            self.log("car-opened", json!({"car": seq, "car_mr": car.branch}));
            return Ok(());
        }
        let members = |sep: &str| car.members.iter().map(|m| format!("!{m}")).collect::<Vec<_>>().join(sep);
        let title = format!("Merge train car {seq}: {}", members(" "));
        let description = format!(
            "Speculative merge train car for `{}`, opened by the train controller. Do not merge, edit or \
             assign it.\n\nTests `{}`: `{}` plus !{} rebased onto it. Members in landing order: {}.",
            self.cfg.target_branch,
            car.head,
            car.base,
            car.iid,
            members(", ")
        );
        match self.forge.create_mr(&car.branch, &title, &description)? {
            Ok(iid) => {
                self.testing(i, Some(iid))?;
                self.log("car-opened", json!({"car": seq, "car_mr": iid}));
            }
            // GitLab can refuse a request for a branch it has not finished recording; next tick.
            Err((status, body)) => {
                self.log(
                    "car-open-failed",
                    json!({"car": seq, "status": status, "body": clip(&body.to_string(), 200)}),
                );
            }
        }
        Ok(())
    }

    // landing --------------------------------------------------------------------------------------

    fn start_landing(&mut self, prefix: usize, target: &str) -> Result<Tick> {
        let seqs: Vec<u64> = self.state.cars[..prefix].iter().map(|c| c.seq).collect();
        let new = self.state.cars[prefix - 1].head.clone();
        self.state.landing = Some(Landing {
            seqs: seqs.clone(),
            old: target.to_owned(),
            new: new.clone(),
            phase: Phase::Sources,
            since: now(),
            main_pushes: 0,
        });
        self.commit()?;
        self.log("landing", json!({"cars": seqs, "old": target, "new": new}));
        self.land()
    }

    fn phase(&mut self, phase: Phase) -> Result<()> {
        if let Some(landing) = &mut self.state.landing {
            (landing.phase, landing.since) = (phase, now());
        }
        self.commit()
    }

    fn land(&mut self) -> Result<Tick> {
        let mut landing = self.state.landing.clone().ok_or_else(|| other("no landing"))?;
        let n = landing.seqs.len();
        if self.state.cars.len() < n || self.state.cars[..n].iter().map(|c| c.seq).ne(landing.seqs.iter().copied()) {
            return Err(other("landing names cars that are not the head of the train"));
        }
        let cars: Vec<Car> = self.state.cars[..n].to_vec();
        if landing.phase == Phase::Sources {
            for (idx, car) in cars.iter().enumerate() {
                let mr = self.forge.mr(car.iid)?;
                if mr.state != "opened" || !mr.assignees.contains(&self.me) {
                    return self.abort_landing(format!("!{} is no longer open and assigned", car.iid), Some(idx));
                }
                if mr.sha == car.head {
                    continue;
                }
                if missing_source_branch(&mr.source_branch) {
                    let reason = missing_source_reason(&mr.source_branch);
                    return self.eject_from_landing(idx, car, &mr.sha, &reason);
                }
                let source = self.forge.branch_head(&mr.source_branch)?;
                if source.as_deref() == Some(&car.head) {
                    continue;
                }
                if source.is_none() {
                    let reason = missing_source_reason(&mr.source_branch);
                    return self.eject_from_landing(idx, car, &mr.sha, &reason);
                }
                if source.as_deref() != Some(&car.mr_head) {
                    return self.abort_landing(format!("!{} was pushed to during landing", car.iid), Some(idx));
                }
                self.git.ensure()?;
                self.git.fetch(&[&format!("+refs/heads/{CAR_PREFIX}/*:refs/train/cars/*")])?;
                let name = format!("refs/heads/{}", mr.source_branch);
                let (ok, message) = self.git.push(&car.head, &name, &car.mr_head, self.forge.push_options())?;
                if !ok {
                    return self
                        .abort_landing(format!("pushing !{}'s rebased head failed: {message}", car.iid), Some(idx));
                }
            }
            self.phase(Phase::Sync)?;
            landing = self.state.landing.clone().ok_or_else(|| other("no landing"))?;
        }
        if landing.phase == Phase::Sync {
            // The forge marks a request merged only if the target push contains the head it has
            // recorded for it, so the target is pushed only once every request shows its rebased head.
            let mut lagging = vec![];
            let mut first_lagging = None;
            for (idx, car) in cars.iter().enumerate() {
                if self.forge.mr(car.iid)?.sha != car.head {
                    first_lagging.get_or_insert(idx);
                    lagging.push(format!("!{}", car.iid));
                }
            }
            if !lagging.is_empty() {
                if now() - landing.since > self.cfg.sync_timeout {
                    return self.abort_landing(
                        format!("{}{}", self.forge.target_unrecorded(), lagging.join(", ")),
                        first_lagging,
                    );
                }
                return Ok(Tick::Landing);
            }
            self.phase(Phase::Target)?;
            landing = self.state.landing.clone().ok_or_else(|| other("no landing"))?;
        }
        if landing.phase == Phase::Target {
            let branch = self.cfg.target_branch.clone();
            let mut current = self.forge.branch_head(&branch)?;
            if current.as_deref() == Some(&landing.old) {
                if landing.main_pushes >= 3 {
                    return self
                        .abort_landing(format!("{} pushes of {branch} did not move it", landing.main_pushes), None);
                }
                if let Some(l) = &mut self.state.landing {
                    l.main_pushes += 1;
                }
                self.commit()?;
                // A restart after the source pushes has no clone: fetch the car branches first.
                self.git.ensure()?;
                self.git.fetch(&[&format!("+refs/heads/{CAR_PREFIX}/*:refs/train/cars/*")])?;
                let (ok, message) = self.git.push(&landing.new, &format!("refs/heads/{branch}"), &landing.old, &[])?;
                self.log("target-push", json!({"ok": ok, "message": message, "new": landing.new}));
                current = self.forge.branch_head(&branch)?;
                if current.as_deref() == Some(&landing.old) {
                    return Ok(Tick::Landing);
                }
            }
            if current.as_deref() != Some(&landing.new) {
                let to = short(current.as_deref().unwrap_or("?"));
                return self.abort_landing(format!("{branch} moved to {to} during landing"), None);
            }
            self.phase(Phase::Merged)?;
            landing = self.state.landing.clone().ok_or_else(|| other("no landing"))?;
        }
        let mut states = vec![];
        for car in &cars {
            states.push(self.forge.mr(car.iid)?.state);
        }
        if states.iter().any(|s| s != "merged") && now() - landing.since <= self.cfg.sync_timeout {
            return Ok(Tick::Landing);
        }
        for (car, state) in cars.iter().zip(states) {
            let outcome = if state == "merged" { "merged" } else { "landed-unmarked" };
            self.record(
                car.iid,
                outcome,
                json!({"head": car.head, "car": car.seq, "car_mr": car.car_mr,
                                                 "pipeline": car.pipeline, "target": landing.new}),
            );
            self.state.cleanup.push(Cleanup {
                branch: car.branch.clone(),
                car_mr: car.car_mr,
                close: false,
                since: now(),
            });
        }
        self.state.cars.drain(..n);
        self.state.landing = None;
        (self.state.landing_failures, self.state.retry_landing_at) = (0, 0);
        self.commit()?;
        Ok(Tick::Merged)
    }

    /// Remove a permanently unlandable car during landing and keep any cars ahead of it intact.
    fn eject_from_landing(&mut self, idx: usize, car: &Car, head: &str, reason: &str) -> Result<Tick> {
        self.state.landing = None;
        (self.state.landing_failures, self.state.retry_landing_at) = (0, 0);
        self.discard(idx, &format!("!{} cannot land: {reason}", car.iid), false)?;
        self.stop(&car.entry, head, reason, "")?;
        Ok(Tick::Stopped)
    }

    /// Give up this landing. Rewritten source branches are harmless: a request whose head is its
    /// rebased commit still matches its car, and the next tick reconciles everything else. After
    /// `MAX_LANDING_FAILURES` consecutive failures, eject the stuck car so the train cannot wedge.
    fn abort_landing(&mut self, reason: String, car_index: Option<usize>) -> Result<Tick> {
        let seqs = self.state.landing.take().map(|l| l.seqs).unwrap_or_default();
        self.state.landing_failures += 1;
        let failures = self.state.landing_failures;
        if failures >= MAX_LANDING_FAILURES && !self.state.cars.is_empty() {
            let idx = car_index.filter(|&i| i < self.state.cars.len()).unwrap_or(0);
            let car = self.state.cars[idx].clone();
            let head = self.forge.mr(car.iid).map(|m| m.sha).unwrap_or_else(|_| car.mr_head.clone());
            self.log("landing-aborted", json!({"reason": reason, "cars": seqs, "failures": failures, "ejected": true}));
            (self.state.landing_failures, self.state.retry_landing_at) = (0, 0);
            self.discard(idx, &format!("landing aborted {failures} times: {reason}"), false)?;
            self.stop(&car.entry, &head, &format!("landing failed {failures} times: {reason}"), "")?;
            return Ok(Tick::Stopped);
        }
        self.state.retry_landing_at = now() + 1800.min(30 << failures.min(6));
        self.log("landing-aborted", json!({"reason": reason, "cars": seqs, "failures": failures}));
        self.commit()?;
        Ok(Tick::LandingAborted)
    }

    // endings --------------------------------------------------------------------------------------

    /// False when the item must wait for the forge to mark the car's request merged.
    fn clean(&mut self, i: usize) -> Result<bool> {
        let item = self.state.cleanup[i].clone();
        if item.close {
            self.forge.cancel_car_runs(item.car_mr)?;
        }
        if let Some(mr) = item.car_mr {
            if self.forge.mr(mr)?.state == "opened" {
                // Deleting the branch first would close a landed request instead of merging it.
                if !item.close && now() - item.since < self.cfg.sync_timeout {
                    return Ok(false);
                }
                self.forge.close_mr(mr)?;
            }
            self.state.cleanup[i].car_mr = None;
        }
        self.forge.delete_branch(&item.branch)?;
        Ok(true)
    }

    /// Cancel, close and delete what dropped or landed cars left behind. Each item is idempotent.
    fn cleanup(&mut self) -> Result<()> {
        let (mut i, mut changed) = (0, false);
        while i < self.state.cleanup.len() {
            match self.clean(i) {
                Ok(true) => {
                    self.state.cleanup.remove(i);
                    changed = true;
                    continue;
                }
                Ok(false) => {}
                Err(error) => {
                    let branch = self.state.cleanup[i].branch.clone();
                    self.log("cleanup-failed", json!({"branch": branch, "error": clip(&error.to_string(), 200)}));
                }
            }
            i += 1;
        }
        if changed {
            self.commit()?;
        }
        Ok(())
    }

    /// Stop this request at this head: report, hand back, never retry it unasked.
    fn stop(&mut self, entry: &Entry, head: &str, reason: &str, detail: &str) -> Result<()> {
        let iid = entry.iid;
        self.state.queue.retain(|e| e.iid != iid);
        self.state.stopped.insert(
            iid.to_string(),
            Stopped {
                head: head.to_owned(),
                reason: reason.to_owned(),
                detail: detail.to_owned(),
                at: now(),
                reported: false,
                released: false,
            },
        );
        while self.state.stopped.len() > STOPPED_LIMIT {
            let oldest = self.state.stopped.iter().min_by_key(|(_, s)| s.at).map(|(k, _)| k.clone());
            let Some(oldest) = oldest else { break };
            self.state.stopped.remove(&oldest);
        }
        self.record(iid, "stopped", json!({"reason": reason}));
        self.commit()?;
        self.release(iid)
    }

    /// Comment once, then assign back to the author, saving after each step.
    fn release(&mut self, iid: u64) -> Result<()> {
        match self.try_release(iid) {
            Err(Error::Other(error)) => {
                self.log("report-failed", json!({"mr": iid, "error": clip(&error, 200)}));
                Ok(())
            }
            done => done,
        }
    }

    fn try_release(&mut self, iid: u64) -> Result<()> {
        let key = iid.to_string();
        let Some(stopped) = self.state.stopped.get(&key).cloned() else { return Ok(()) };
        if !stopped.reported {
            let marker = format!("<!-- merge-train stop {} {} -->", stopped.head, stopped.at);
            let summary = format!("Merge train stopped: {}. {}", stopped.reason, stopped.detail);
            let text = format!(
                "{}\n\nHead `{}` will not be retried by the train. Push a fix, or assign the train again to \
                 re-enqueue.\n{marker}",
                summary.trim(),
                short(&stopped.head)
            );
            // A crash after the note and before this state write would otherwise post it twice.
            let posted = self.forge.notes(iid)?.iter().any(|(b, a)| b.contains(&marker) && *a == Some(self.me));
            if !posted {
                self.forge.note(iid, &text)?;
            }
            if let Some(s) = self.state.stopped.get_mut(&key) {
                s.reported = true;
            }
            self.commit()?;
        }
        if !stopped.released {
            let author = self.forge.mr(iid)?.author_id.filter(|a| *a != self.me);
            self.forge.assign(iid, author)?;
            if let Some(s) = self.state.stopped.get_mut(&key) {
                s.released = true;
            }
            self.commit()?;
        }
        Ok(())
    }

    pub fn status(&self) -> Result<Value> {
        let (state, _) = self.store.load()?;
        let cars: Vec<Value> = state
            .cars
            .iter()
            .map(|c| {
                json!({"seq": c.seq, "iid": c.iid, "status": c.status,
            "car_mr": c.car_mr, "pipeline": c.pipeline, "head": c.head, "failure": c.failure})
            })
            .collect();
        let queue: Vec<u64> = state.queue.iter().map(|e| e.iid).collect();
        let stopped: BTreeMap<&String, &String> = state.stopped.iter().map(|(k, v)| (k, &v.reason)).collect();
        let recent = &state.history[state.history.len().saturating_sub(10)..];
        Ok(json!({"halted": state.halted, "landing": state.landing, "cars": cars, "queue": queue,
                  "stopped": stopped, "recent": recent}))
    }
}
