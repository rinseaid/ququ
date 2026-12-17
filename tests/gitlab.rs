//! The merge train against a fake GitLab backed by a real git repository, run through the `ququ`
//! binary: one `ququ once` process per tick, so nothing survives in memory between ticks. The fake is
//! in `common/gitlab_fake.rs`.
mod common;
use common::gitlab_fake::*;
use common::*;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;

/// Removes the world's scratch directory when the test ends.
struct Cleanup(PathBuf);

impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn fresh(depth: usize) -> (Gl, Cleanup) {
    let w = world(depth);
    let clean = Cleanup(w.tmp.clone());
    (w, clean)
}

fn fresh_with(depth: usize, adjust: impl FnOnce(&mut Cfg)) -> (Gl, Cleanup) {
    let w = world_with(depth, adjust);
    let clean = Cleanup(w.tmp.clone());
    (w, clean)
}

fn ids(list: &Value, key: &str) -> Vec<i64> {
    list.as_array().unwrap().iter().map(|e| e[key].as_i64().unwrap()).collect()
}

fn st(w: &Gl) -> Value {
    w.state().unwrap()
}

fn set_assignees(w: &Gl, iid: i64, assignees: Vec<i64>) {
    w.gl().mrs.get_mut(&iid).unwrap().assignees = assignees;
}

fn assignees(w: &Gl, iid: i64) -> Vec<i64> {
    w.gl().mrs[&iid].assignees.clone()
}

fn mr_state(w: &Gl, iid: i64) -> String {
    w.gl().mrs[&iid].state.clone()
}

// tests ------------------------------------------------------------------------------------------

#[test]
fn one_request_lands_the_exact_commit_it_tested() {
    let (mut w, _c) = fresh(3);
    let a = w.open_mr("a", &[("a.txt", Some("a\n"))]);
    let head = w.gl().mrs[&a].sha.clone().unwrap();
    w.gl().finish_mr(a);
    assert_eq!(w.tick(), "testing");
    let cars = w.gl().car_mrs();
    // already on main: the car is the request's own commit
    assert!(cars.len() == 1 && cars[0].sha.as_deref() == Some(head.as_str()));
    w.gl().finish_all();
    w.run_until(idle, 40, finishing);
    assert_eq!(w.main(), head);
    assert_merged(&w, &[a]);
    assert_eq!(w.gl().car_mrs()[0].state, "merged");
    assert!(w.server.head("refs/heads/merge-train/main/2").is_none(), "car branch cleaned up");
    let tested: Vec<Pipe> = w.gl().pipes.values().filter(|p| p.mr == cars[0].iid).cloned().collect();
    assert_eq!(tested.iter().map(|p| p.sha.clone()).collect::<Vec<_>>(), vec![w.main()]);
    assert_eq!(tested[0].status, "success");
}

#[test]
fn three_requests_are_tested_in_parallel_against_the_predicted_target() {
    let (mut w, _c) = fresh(3);
    let old_main = w.main();
    let mrs: Vec<i64> =
        ["a", "b", "c"].iter().map(|n| w.open_mr(n, &[(&format!("{n}.txt"), Some(&format!("{n}\n")))])).collect();
    w.gl().finish_all();
    assert_eq!(w.tick(), "testing");
    let cars = w.gl().car_mrs(); // already in iid order
    assert_eq!(cars.len(), 3);
    let car_iids: Vec<i64> = cars.iter().map(|c| c.iid).collect();
    let running = w.gl().running().into_iter().filter(|p| car_iids.contains(&p.mr)).count();
    assert_eq!(running, 3, "all three cars test at once");
    // car k = main + requests 1..k, in order, a linear chain on the current target
    let heads: Vec<String> = cars.iter().map(|c| c.sha.clone().unwrap()).collect();
    assert_eq!(w.server.git(&["rev-parse", &format!("{}^", heads[0])]), old_main);
    assert_eq!(w.server.git(&["rev-parse", &format!("{}^", heads[1])]), heads[0]);
    assert_eq!(w.server.git(&["rev-parse", &format!("{}^", heads[2])]), heads[1]);
    assert!(w.server.has_file(&heads[2], "a.txt") && w.server.has_file(&heads[2], "b.txt"));
    let titles: Vec<String> = cars.iter().map(|c| c.title.clone()).collect();
    let expected: Vec<String> = [(4, 1), (5, 2), (6, 3)]
        .iter()
        .map(|(s, k)| {
            let members: Vec<String> = mrs[..*k].iter().map(|i| format!("!{i}")).collect();
            format!("Merge train car {s}: {}", members.join(" "))
        })
        .collect();
    assert_eq!(titles, expected);
    w.gl().finish_all();
    w.run_until(idle, 40, finishing);
    assert_eq!(w.main(), heads[2], "the target is the commit the last car tested");
    assert_merged(&w, &mrs);
    for (iid, head) in mrs.iter().zip(&heads) {
        // each request ends at its tested, rebased commit
        assert_eq!(w.gl().mrs[iid].sha.as_deref(), Some(head.as_str()));
    }
    let to_main: Vec<&Push> = w.pushes.iter().filter(|p| p.reference == "refs/heads/main").collect();
    assert!(to_main.len() == 1 && to_main[0].expect == old_main, "one atomic push, leased on the old target");
}

#[test]
fn landing_does_not_start_pipelines_for_rebased_source_branches() {
    let (mut w, _c) = fresh(3);
    for n in ["a", "b"] {
        w.open_mr(n, &[(&format!("{n}.txt"), Some(n))]);
    }
    w.gl().finish_all();
    w.tick();
    let before = w.gl().pipes.len();
    w.gl().finish_all();
    w.run_until(idle, 40, finishing);
    assert_eq!(w.gl().pipes.len(), before);
    for p in &w.pushes {
        if p.reference != "refs/heads/main" {
            assert!(p.options == ["ci.skip"] && p.ok, "{p:?}");
        }
    }
}

#[test]
fn a_failing_request_is_removed_and_the_train_rebuilt_without_it() {
    let (mut w, _c) = fresh(3);
    let a = w.open_mr("a", &[("a.txt", Some("a"))]);
    // passes alone, fails after a
    let b = w.open_mr("b", &[("b.txt", Some("b")), ("conflicts-with-a.txt", Some("x"))]);
    let c = w.open_mr("c", &[("c.txt", Some("c"))]);
    w.gl().finish_all();
    assert_eq!(w.gl().latest_pipe(b).status, "success");
    w.tick();
    w.gl().finish_all(); // car 1 passes, cars 2 and 3 fail: both contain a and b
    w.run_until(idle, 40, finishing);
    assert_merged(&w, &[a, c]);
    assert!(mr_state(&w, b) == "opened" && assignees(&w, b) == [AUTHOR_ID]);
    assert!(!w.server.has_file(&w.main(), "b.txt") && w.server.has_file(&w.main(), "c.txt"));
    let notes = w.gl().notes_on(b);
    assert!(notes.len() == 1 && notes[0].contains("its train car failed"), "{notes:?}");
    assert!(has_outcome(&w, b, "stopped") && has_outcome(&w, c, "merged"));
    assert!(w.gl().running().is_empty());
}

#[test]
fn a_failure_is_not_blamed_while_a_car_ahead_is_still_running() {
    let (mut w, _c) = fresh(3);
    let a = w.open_mr("a", &[("a.txt", Some("a")), ("conflicts-with-m.txt", Some("x"))]);
    let b = w.open_mr("b", &[("b.txt", Some("b"))]);
    w.gl().finish_all(); // a passes alone; then main gains m.txt, which a breaks with
    w.server.commit_files("main", &[("m.txt", Some("m"))], Some("main"), None);
    w.tick();
    let cars = w.gl().car_mrs();
    let (car1, car2) = (cars[0].iid, cars[1].iid);
    w.gl().finish_mr(car2); // car 2 fails first, because it contains a
    assert_eq!(w.tick(), "testing");
    assert!(assignees(&w, b) == [TRAIN_ID] && w.gl().notes.is_empty(), "b is not blamed for a's failure");
    w.gl().finish_mr(car1);
    w.run_until(idle, 40, finishing);
    assert!(mr_state(&w, a) == "opened" && assignees(&w, a) == [AUTHOR_ID]);
    assert_merged(&w, &[b]);
    let noted: Vec<i64> = w.gl().notes.iter().map(|(i, _)| *i).collect();
    assert_eq!(noted, vec![a]);
}

#[test]
fn the_train_never_exceeds_its_depth() {
    let (mut w, _c) = fresh(2);
    let mrs: Vec<i64> =
        "abcde".chars().map(|n| w.open_mr(&n.to_string(), &[(&format!("{n}.txt"), Some(&n.to_string()))])).collect();
    w.gl().finish_all();
    let mut peak = vec![];
    w.run_until(idle, 40, |w, _| {
        peak.push(st(w)["cars"].as_array().unwrap().len());
        w.gl().finish_all();
    });
    assert_eq!(*peak.iter().max().unwrap(), 2);
    assert_merged(&w, &mrs);
    let merged: Vec<Value> = w.outcomes().into_iter().filter(|o| o.1 == "merged").map(|o| o.0).collect();
    assert_eq!(merged, mrs.iter().map(|i| json!(i)).collect::<Vec<_>>(), "landed in queue order");
}

#[test]
fn a_target_moved_outside_the_train_rebuilds_every_car() {
    let (mut w, _c) = fresh(3);
    let a = w.open_mr("a", &[("a.txt", Some("a"))]);
    let b = w.open_mr("b", &[("b.txt", Some("b"))]);
    w.gl().finish_all();
    w.tick();
    let first_cars: Vec<i64> = w.gl().car_mrs().iter().map(|m| m.iid).collect();
    let operator = w.server.commit_files("main", &[("op.txt", Some("op"))], Some("main"), None);
    w.ticks(2); // discarded on the first tick, cleaned up at the start of the next
    assert!(first_cars.iter().all(|i| mr_state(&w, *i) == "closed"), "old cars closed");
    let old_runs: Vec<Pipe> = w.gl().pipes.values().filter(|p| first_cars.contains(&p.mr)).cloned().collect();
    assert!(
        !old_runs.is_empty() && old_runs.iter().all(|p| p.status == "canceled"),
        "their running pipelines cancelled"
    );
    w.gl().finish_all();
    w.run_until(idle, 40, finishing);
    assert_merged(&w, &[a, b]);
    // git merge-base --is-ancestor exits 0 only when the operator's commit is in main
    assert_eq!(w.server.git(&["merge-base", "--is-ancestor", &operator, &w.main()]), "");
}

#[test]
fn a_request_pushed_to_in_the_train_is_requeued_and_waits_for_its_own_pipeline() {
    let (mut w, _c) = fresh(3);
    let a = w.open_mr("a", &[("a.txt", Some("a"))]);
    let b = w.open_mr("b", &[("b.txt", Some("b"))]);
    w.gl().finish_all();
    w.tick();
    w.push_to(a, &[("a.txt", Some("a2"))]);
    w.tick();
    let state = st(&w);
    // a waits for its own pipeline on the new head; b is ready, so it is rebuilt without a
    assert_eq!(ids(&state["queue"], "iid"), vec![a]);
    assert_eq!(ids(&state["cars"], "iid"), vec![b]);
    w.gl().finish_mr(a); // a's own pipeline for its new head
    w.run_until(idle, 40, finishing);
    assert_merged(&w, &[a, b]);
    assert_eq!(w.server.file(&w.main(), "a.txt"), "a2");
}

#[test]
fn a_request_unassigned_in_the_train_is_withdrawn_and_the_cars_behind_rebuilt() {
    let (mut w, _c) = fresh(3);
    let a = w.open_mr("a", &[("a.txt", Some("a"))]);
    let b = w.open_mr("b", &[("b.txt", Some("b"))]);
    w.gl().finish_all();
    w.tick();
    set_assignees(&w, a, vec![]);
    w.gl().finish_all();
    w.run_until(idle, 40, finishing);
    assert!(mr_state(&w, a) == "opened" && has_outcome(&w, a, "withdrawn"));
    assert_merged(&w, &[b]);
    assert!(!w.server.has_file(&w.main(), "a.txt"));
}

#[test]
fn own_pipeline_gates_entry() {
    let (mut w, _c) = fresh(3);
    let a = w.open_mr("a", &[("a.txt", Some("a"))]);
    assert!(w.tick() == "waiting" && w.gl().car_mrs().is_empty(), "running own pipeline: waits");
    w.gl().finish_mr_as(a, "failed");
    w.tick();
    assert!(assignees(&w, a) == [TRAIN_ID] && w.gl().notes.is_empty(), "first failure: retried, not stopped");
    w.gl().finish_mr_as(a, "failed");
    w.tick();
    let first = w.gl().notes[0].1.clone();
    assert!(assignees(&w, a) == [AUTHOR_ID] && first.contains("own pipeline"), "{first}");
    assert!(first.contains("after one retry"), "{first}");
    assert!(w.gl().car_mrs().is_empty());
}

#[test]
fn a_flaky_own_pipeline_is_retried_once_and_the_request_rides() {
    let (mut w, _c) = fresh(3);
    let a = w.open_mr("a", &[("a.txt", Some("a"))]);
    w.gl().finish_mr_as(a, "failed");
    w.tick();
    let pipe = w.gl().latest_pipe(a);
    assert!(pipe.retries == 1 && pipe.status == "running", "{pipe:?}");
    w.run_until(idle, 40, finishing);
    assert_merged(&w, &[a]);
    assert!(w.gl().notes.is_empty());
}

#[test]
fn a_flaky_car_is_retried_once_and_lands() {
    let (mut w, _c) = fresh(3);
    let a = w.open_mr("a", &[("a.txt", Some("a"))]);
    let b = w.open_mr("b", &[("b.txt", Some("b"))]);
    w.gl().finish_all();
    w.tick();
    let car1 = w.gl().car_mrs().iter().map(|m| m.iid).min().unwrap();
    w.gl().finish_mr_as(car1, "failed"); // a flake: the tree itself is fine
    w.tick();
    assert!(w.events.iter().any(|e| e["event"] == "car-retried"));
    assert!(assignees(&w, a) == [TRAIN_ID] && w.gl().notes.is_empty());
    w.run_until(idle, 40, finishing);
    assert_merged(&w, &[a, b]);
    assert!(w.gl().notes.is_empty());
    assert!(!w.gl().pipes.values().any(|p| p.retries > 1), "never more than one retry");
}

#[test]
fn a_car_that_fails_its_retry_stops_its_request() {
    let (mut w, _c) = fresh(3);
    let a = w.open_mr("a", &[("a.txt", Some("a"))]);
    w.gl().finish_all();
    w.tick();
    let car = w.gl().car_mrs()[0].iid;
    w.gl().finish_mr_as(car, "failed");
    w.tick();
    w.gl().finish_mr_as(car, "failed");
    w.run_until(idle, 40, finishing);
    assert!(mr_state(&w, a) == "opened" && assignees(&w, a) == [AUTHOR_ID]);
    let notes = w.gl().notes_on(a);
    assert!(notes.len() == 1 && notes[0].contains("after one retry"), "{notes:?}");
}

#[test]
fn conflict_with_the_target_stops() {
    let (mut w, _c) = fresh(3);
    let a = w.open_mr("a", &[("shared.txt", Some("one\nTWO-a\nthree\n"))]);
    w.server.commit_files("main", &[("shared.txt", Some("one\nTWO-main\nthree\n"))], Some("main"), None);
    w.gl().finish_all();
    w.tick();
    let note = w.gl().notes[0].1.clone();
    assert!(assignees(&w, a) == [AUTHOR_ID] && note.contains("conflicts with main"), "{note}");
}

#[test]
fn conflict_with_a_request_ahead_waits_until_it_lands_then_stops_on_the_target() {
    let (mut w, _c) = fresh(3);
    let a = w.open_mr("a", &[("shared.txt", Some("one\nTWO-a\nthree\n"))]);
    let b = w.open_mr("b", &[("shared.txt", Some("one\nTWO-b\nthree\n"))]);
    let c = w.open_mr("c", &[("c.txt", Some("c"))]);
    w.gl().finish_all();
    w.tick();
    let state = st(&w);
    let cars = &state["cars"];
    assert_eq!(ids(cars, "iid"), vec![a, c], "b is skipped, c is not held up by it");
    assert_eq!(state["queue"][0]["blocked_on"], cars[0]["head"]);
    assert!(w.gl().notes.is_empty());
    w.gl().finish_all();
    w.run_until(idle, 40, finishing);
    assert_merged(&w, &[a, c]);
    let note = w.gl().notes[0].1.clone();
    assert!(assignees(&w, b) == [AUTHOR_ID] && note.contains("conflicts with main"), "{note}");
}

#[test]
fn a_request_blocked_on_the_last_car_is_retried_once_that_car_lands() {
    // Live run 2026-12-01, fixture !32: blocked on the last car's head, which became main when the cars
    // landed, so 'the base has not changed' held forever and the request sat queued.
    let (mut w, _c) = fresh(3);
    let a = w.open_mr("a", &[("shared.txt", Some("one\nTWO-a\nthree\n"))]);
    let b = w.open_mr("b", &[("shared.txt", Some("one\nTWO-b\nthree\n"))]);
    let c = w.open_mr("c", &[("c.txt", Some("c"))]);
    w.gl().finish_all();
    w.tick();
    w.tick(); // cars still testing: b is re-checked against car 2 and blocked on the last car's head
    let state = st(&w);
    let cars = state["cars"].as_array().unwrap();
    assert_eq!(state["queue"][0]["blocked_on"], cars.last().unwrap()["head"]);
    w.gl().finish_all();
    w.run_until(|w, _| is_stopped(w, b), 40, finishing);
    assert_merged(&w, &[a, c]);
    let note = w.gl().notes[0].1.clone();
    assert!(assignees(&w, b) == [AUTHOR_ID] && note.contains("conflicts with main"), "{note}");
}

#[test]
fn conflict_ahead_that_resolves_when_the_request_ahead_fails() {
    let (mut w, _c) = fresh(3);
    let a = w.open_mr("a", &[("shared.txt", Some("one\nTWO-a\nthree\n")), ("BROKEN", Some("x"))]);
    let b = w.open_mr("b", &[("shared.txt", Some("one\nTWO-b\nthree\n"))]);
    w.gl().finish_all();
    w.run_until(idle, 40, finishing);
    assert!(mr_state(&w, a) == "opened" && assignees(&w, a) == [AUTHOR_ID]);
    assert_merged(&w, &[b]);
    assert_eq!(w.server.file(&w.main(), "shared.txt"), "one\nTWO-b\nthree");
}

#[test]
fn gitlab_recording_heads_late_delays_the_target_push() {
    let (mut w, _c) = fresh(3);
    w.gl().lag = 6;
    let a = w.open_mr("a", &[("a.txt", Some("a"))]);
    // forces a rebase, so landing rewrites a's branch
    w.server.commit_files("main", &[("m.txt", Some("m"))], Some("main"), None);
    w.gl().finish_all();
    w.gl().lag = 0;
    w.tick();
    w.gl().lag = 6;
    w.gl().finish_all();
    let mut results = vec![];
    w.run_until(idle, 40, |_, r| results.push(r.to_owned()));
    assert!(results.iter().any(|r| r == "landing"), "waited for GitLab to record the rebased head");
    assert_merged(&w, &[a]);
}

#[test]
fn head_never_recorded_aborts_landing_and_backs_off() {
    let (mut w, _c) = fresh_with(3, |c| c.sync_timeout = 60);
    let a = w.open_mr("a", &[("a.txt", Some("a"))]);
    w.server.commit_files("main", &[("m.txt", Some("m"))], Some("main"), None);
    w.gl().finish_all();
    w.tick();
    w.gl().lag = 10_000;
    w.gl().finish_all();
    w.run_until(|_, r| r == "landing-aborted", 40, |_, _| {});
    assert_ne!(Value::from(w.main()), st(&w)["cars"][0]["head"], "the target was never pushed");
    assert!(st(&w)["retry_landing_at"].as_i64().unwrap() > w.clock);
    {
        let mut gl = w.gl();
        gl.lag = 0;
        for p in gl.pending.iter_mut() {
            p.0 = 0;
        }
    }
    w.run_until(idle, 80, |_, _| {});
    assert_merged(&w, &[a]);
}

#[test]
fn draft_fork_and_approvals() {
    let (mut w, _c) = fresh_with(3, |c| c.required_approvals = 1);
    let d = w.open_mr_flagged("d", &[("d.txt", Some("d"))], true, false);
    let f = w.open_mr_flagged("f", &[("f.txt", Some("f"))], false, true);
    let p = w.open_mr("p", &[("p.txt", Some("p"))]);
    w.gl().finish_all();
    w.ticks(2);
    assert!(assignees(&w, d) == [AUTHOR_ID] && assignees(&w, f) == [AUTHOR_ID]);
    assert!(
        assignees(&w, p) == [TRAIN_ID] && st(&w)["cars"].as_array().unwrap().is_empty(),
        "unapproved: stays queued"
    );
    w.gl().mrs.get_mut(&p).unwrap().approved_by = vec![OPERATOR_ID];
    w.run_until(idle, 40, finishing);
    assert_merged(&w, &[p]);
}

#[test]
fn a_request_marked_draft_in_the_train_stops() {
    let (mut w, _c) = fresh(3);
    let a = w.open_mr("a", &[("a.txt", Some("a"))]);
    w.gl().finish_all();
    w.tick();
    w.gl().mrs.get_mut(&a).unwrap().draft = true;
    w.tick();
    assert!(assignees(&w, a) == [AUTHOR_ID] && st(&w)["cars"].as_array().unwrap().is_empty());
}

#[test]
fn car_merge_request_refused_while_gitlab_records_the_branch_is_retried() {
    let (mut w, _c) = fresh(3);
    let a = w.open_mr("a", &[("a.txt", Some("a"))]);
    w.gl().finish_all();
    w.gl()
        .fail_next
        .push((("POST".into(), "/merge_requests".into()), (400, json!({"message": ["Source branch does not exist"]}))));
    w.tick();
    assert_eq!(st(&w)["cars"][0]["status"], "building");
    w.gl().finish_all();
    w.run_until(idle, 40, finishing);
    assert_merged(&w, &[a]);
    assert_eq!(w.gl().car_mrs().len(), 1);
}

#[test]
fn a_car_pipeline_that_never_appears_is_requested_once_then_fails_the_car() {
    let (mut w, _c) = fresh(3);
    let a = w.open_mr("a", &[("a.txt", Some("a"))]);
    w.gl().finish_all();
    w.gl().auto_pipelines = false;
    w.run_until(|w, _| w.events.iter().any(|e| e["event"] == "pipeline-requested"), 60, |_, _| {});
    let requested = w.gl().writes.iter().filter(|x| x.0 == "POST" && x.1.ends_with("/pipelines")).count();
    assert_eq!(requested, 1);
    w.gl().pipes.clear(); // the requested pipeline vanished as well
    w.run_until(|_, r| r == "stopped", 60, |_, _| {});
    let note = w.gl().notes[0].1.clone();
    assert!(assignees(&w, a) == [AUTHOR_ID] && note.contains("created no pipeline"), "{note}");
}

#[test]
fn a_stopped_request_with_a_new_head_or_reassigned_is_a_new_request() {
    let (mut w, _c) = fresh(3);
    let b = w.open_mr("b", &[("BROKEN", Some("x"))]);
    w.gl().finish_all();
    w.run_until(|w, _| is_stopped(w, b), 40, finishing);
    w.tick();
    assert!(st(&w)["queue"].as_array().unwrap().is_empty());
    w.push_to(b, &[("BROKEN", None), ("b.txt", Some("fixed"))]);
    set_assignees(&w, b, vec![TRAIN_ID]);
    w.gl().finish_all();
    w.run_until(idle, 40, finishing);
    assert_merged(&w, &[b]);
    assert_eq!(w.gl().notes.len(), 1);
}

/// Three requests, the middle one broken; plus GitLab lag. The result every crash must reach.
fn scenario(w: &Gl) -> (i64, i64, i64) {
    let a = w.open_mr("a", &[("a.txt", Some("a"))]);
    let b = w.open_mr("b", &[("b.txt", Some("b")), ("conflicts-with-a.txt", Some("x"))]);
    let c = w.open_mr("c", &[("c.txt", Some("c"))]);
    w.server.commit_files("main", &[("m.txt", Some("m"))], Some("main"), None);
    w.gl().finish_all();
    (a, b, c)
}

fn settle(w: &mut Gl) {
    for _ in 0..120 {
        let Ok(result) = w.try_tick() else { continue };
        w.gl().finish_all();
        if idle(w, &result) {
            return;
        }
    }
    panic!("did not settle: {:?}", w.state());
}

fn assert_scenario_result(w: &Gl, (a, b, c): (i64, i64, i64)) {
    assert_merged(w, &[a, c]);
    assert!(mr_state(w, b) == "opened" && assignees(w, b) == [AUTHOR_ID]);
    let main = w.main();
    assert!(w.server.has_file(&main, "a.txt") && w.server.has_file(&main, "c.txt"));
    assert!(!w.server.has_file(&main, "b.txt"));
    assert_eq!(w.gl().notes_on(b).len(), 1, "reported exactly once");
    assert!(w.gl().notes.iter().all(|n| n.0 == b));
    assert!(w.gl().car_mrs().iter().all(|m| m.state != "opened"));
    assert!(w.server.git(&["for-each-ref", "--format=%(refname)", "refs/heads/merge-train"]).is_empty());
    let tested: Vec<String> = w.gl().pipes.values().filter(|p| p.status == "success").map(|p| p.sha.clone()).collect();
    assert!(tested.contains(&main), "the target is a commit a car pipeline passed");
}

#[test]
fn crash_after_every_state_write_resumes_by_reconciling() {
    let (mut baseline, _c) = fresh(3);
    let args = scenario(&baseline);
    settle(&mut baseline);
    assert_scenario_result(&baseline, args);
    let writes = baseline.kube().puts;
    for n in 1..=writes {
        let (mut w, _c) = fresh(3);
        let args = scenario(&w);
        w.kube().crash_after_save = Some(n as u32);
        settle(&mut w);
        assert_scenario_result(&w, args);
    }
}

#[test]
fn crash_around_every_gitlab_write_and_push_resumes() {
    let points = [
        ("POST", "/merge_requests", "after"),
        ("POST", "/notes", "after"),
        ("PUT", "", "before"),
        ("PUT", "", "after"),
        ("DELETE", "", "after"),
    ];
    let pushes = [
        ("merge-train/main/5", "after"),
        ("refs/heads/a", "after"),
        ("refs/heads/main", "before"),
        ("refs/heads/main", "after"),
    ];
    type Case<'a> = (Option<(&'a str, &'a str, &'a str)>, Option<(&'a str, &'a str)>);
    let mut cases: Vec<Case> = vec![];
    cases.extend(points.iter().map(|p| (Some(*p), None)));
    cases.extend(pushes.iter().map(|p| (None, Some(*p))));
    for (request, push) in cases {
        let (mut w, _c) = fresh(3);
        let args = scenario(&w);
        if let Some((suffix, when)) = push {
            w.crash = Some((suffix.into(), when.into()));
        }
        if let Some((method, suffix, when)) = request {
            w.gl().crash = Some((method.into(), suffix.into(), when.into()));
        }
        settle(&mut w);
        assert_scenario_result(&w, args);
        assert!(w.crash.is_none() && w.gl().crash.is_none(), "{request:?} {push:?} never fired");
    }
}

#[test]
fn lost_workdir_rebuilds_from_gitlab() {
    let (mut w, _c) = fresh(3);
    let a = w.open_mr("a", &[("a.txt", Some("a"))]);
    let b = w.open_mr("b", &[("b.txt", Some("b"))]);
    w.server.commit_files("main", &[("m.txt", Some("m"))], Some("main"), None);
    w.gl().finish_all();
    w.tick();
    std::fs::remove_dir_all(w.workdir()).unwrap(); // a pod restart loses the emptyDir clone
    w.gl().finish_all();
    w.run_until(idle, 40, finishing);
    assert_merged(&w, &[a, b]);
}

#[test]
fn a_configured_project_id_is_cross_checked() {
    let (mut w, _c) = fresh(3);
    w.cfg.project_id = Some(PROJECT_ID + 1);
    assert_eq!(w.tick(), "halted");
    let halted = st(&w)["halted"].as_str().unwrap().to_owned();
    assert!(halted.contains("not 8"), "{halted}");
    w.cfg.project_id = Some(PROJECT_ID);
    assert_eq!(w.tick(), "idle");
}

#[test]
fn clone_lost_between_rewriting_sources_and_pushing_the_target() {
    // A pod restart after the source branches were rewritten (landing phase sync or target) starts
    // with no clone; the target push must still happen, from a fresh clone.
    for phase in ["sync", "target"] {
        let (mut w, _c) = fresh(3);
        let a = w.open_mr("a", &[("a.txt", Some("a"))]);
        // forces a rebase, so landing rewrites a's branch
        w.server.commit_files("main", &[("m.txt", Some("m"))], Some("main"), None);
        w.gl().finish_all();
        w.tick();
        w.gl().finish_all();
        if phase == "sync" {
            w.gl().lag = 3; // GitLab records the rebased head late: the landing waits in sync
            w.run_until(|w, _| st(w)["landing"]["phase"] == "sync", 40, |_, _| {});
        } else {
            w.crash = Some(("refs/heads/main".into(), "before".into())); // dies with phase target saved
            let crashed = (0..10).any(|_| w.try_tick().is_err());
            assert!(crashed, "the controller never reached the target push");
            assert_eq!(st(&w)["landing"]["phase"], "target");
        }
        std::fs::remove_dir_all(w.workdir()).unwrap(); // the new pod has no clone
        w.gl().lag = 0;
        w.run_until(idle, 40, |_, _| {});
        assert_merged(&w, &[a]);
        assert_eq!(Some(w.main()), w.gl().mrs[&a].sha.clone());
    }
}

#[test]
fn preflight_halts_without_acting() {
    type Change = fn(&mut FakeGitLab);
    let cases: [(Change, &str); 3] = [
        (|gl| gl.me["username"] = json!("someone"), "is not the active"),
        (|gl| gl.project["merge_method"] = json!("merge"), "not ff"),
        (|gl| gl.project["path_with_namespace"] = json!("repos/other"), "reads as repos/other"),
    ];
    for (change, word) in cases {
        let (mut w, _c) = fresh(3);
        w.open_mr("a", &[("a.txt", Some("a"))]);
        w.gl().finish_all();
        change(&mut w.gl());
        assert_eq!(w.tick(), "halted");
        let halted = st(&w)["halted"].as_str().unwrap().to_owned();
        assert!(halted.contains(word), "{halted}");
        assert!(w.gl().writes.is_empty(), "nothing written to GitLab");
    }
}

#[test]
fn a_standing_halt_is_logged_once_and_its_clearing_once() {
    let (mut w, _c) = fresh(3);
    w.gl().project["merge_method"] = json!("merge");
    for _ in 0..5 {
        assert_eq!(w.tick(), "halted");
    }
    let halts: Vec<&Value> = w.events.iter().filter(|e| e["event"] == "halted").collect();
    assert!(halts.len() == 1 && halts[0]["reason"].as_str().unwrap().contains("not ff"));
    w.gl().project["merge_method"] = json!("ff");
    assert_eq!(w.tick(), "idle");
    let kinds: Vec<&str> =
        w.events.iter().map(|e| e["event"].as_str().unwrap()).filter(|e| *e == "halted" || *e == "unhalted").collect();
    assert_eq!(kinds, ["halted", "unhalted"]);
    let said: Vec<Value> = w
        .last_output
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|e| e["event"] == "unhalted")
        .collect();
    assert!(said.len() == 1 && said[0]["msg"].as_str().unwrap().starts_with("Green signal at last"), "{said:?}");
}

#[test]
fn every_call_matched_the_wire_contract() {
    // The fake refuses anything outside the contract, so a test passing means every call matched.
    // This one checks the contract itself refuses what GitLab refuses.
    let headers: HashMap<String, String> = [("PRIVATE-TOKEN".to_owned(), "t".to_owned())].into();
    let q = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    };
    let status = |m: &str, p: &str, query: &[(&str, &str)], body: Option<Value>, h: &HashMap<String, String>| {
        validate(m, p, &q(query), &body, h).map(|r| r.0)
    };
    let mrs = "/api/v4/projects/7/merge_requests";
    assert_eq!(status("GET", mrs, &[("per_page", "101")], None, &headers), Some(400));
    assert_eq!(status("GET", mrs, &[("state", "open")], None, &headers), Some(400));
    assert_eq!(status("PUT", "/api/v4/projects/7/merge_requests/3", &[], Some(json!({})), &headers), Some(400));
    assert_eq!(
        status("PUT", "/api/v4/projects/7/merge_requests/3", &[], Some(json!({"state_event": "merge"})), &headers),
        Some(400)
    );
    assert_eq!(status("POST", mrs, &[], Some(json!({"source_branch": "x"})), &headers), Some(400));
    assert_eq!(status("POST", "/api/v4/projects/7/merge_requests/3/merge", &[], None, &headers), Some(404));
    assert_eq!(status("GET", "/api/v4/user", &[], None, &HashMap::new()), Some(401));
    assert_eq!(
        status("GET", "/api/v4/projects/7/repository/branches/merge-train%2Fmain%2F4", &[], None, &headers),
        None
    );
    assert_eq!(status("GET", "/api/v4/projects/repos%2Ffixture/merge_requests/3", &[], None, &headers), None);
    assert_eq!(status("GET", "/api/v4/projects/repos/fixture/merge_requests/3", &[], None, &headers), Some(404));
}
