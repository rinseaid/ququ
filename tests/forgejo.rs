//! The merge train against a fake Forgejo backed by a real git repository (TRAIN_FORGE=forgejo).
//! The Forgejo scenarios, run against the binary: every pass is one `ququ once`
//! process, git is real, and the fake Forgejo and Kubernetes APIs are served over loopback HTTP.
//! A fake that is asked something Forgejo would refuse fails the test.
mod common;
use common::forgejo_fake::*;
use common::*;
use serde_json::{json, Value};
use std::ops::{Deref, DerefMut};

type W = World<FakeForgejo>;

/// A world that removes its scratch directory when the test ends.
struct T(W);

impl Deref for T {
    type Target = W;
    fn deref(&self) -> &W {
        &self.0
    }
}

impl DerefMut for T {
    fn deref_mut(&mut self) -> &mut W {
        &mut self.0
    }
}

impl Drop for T {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0.tmp);
    }
}

fn world() -> T {
    T(common::forgejo_fake::world(3))
}

fn early_world() -> T {
    let mut w = world();
    w.cfg.early_cars = true;
    w
}

/// between(): every running run finishes, by its tree (BROKEN fails).
fn finishing(w: &mut W, _: &str) {
    w.forge().finish();
}

fn nothing(_: &mut W, _: &str) {}

fn idle(w: &mut W, result: &str) -> bool {
    result == "idle" && w.state().unwrap()["cleanup"].as_array().unwrap().is_empty()
}

/// Passes until the train is idle, finishing every run between them.
fn settle(w: &mut W) {
    w.run_until(idle, 60, finishing);
}

fn outcomes(w: &W) -> Vec<(i64, String)> {
    w.outcomes().into_iter().map(|(n, o)| (n.as_i64().unwrap(), o)).collect()
}

fn assert_merged(w: &W, numbers: &[i64]) {
    for n in numbers {
        let pr = w.forge().prs[n].clone();
        assert!(pr.merged && pr.state == "closed", "{n} {pr:?} {:?}", outcomes(w));
    }
}

fn iids(list: &Value) -> Vec<i64> {
    list.as_array().unwrap().iter().map(|e| e["iid"].as_i64().unwrap()).collect()
}

fn assignees(w: &W, n: i64) -> Vec<i64> {
    w.forge().prs[&n].assignees.clone()
}

fn saw(w: &W, event: &str) -> bool {
    w.events.iter().any(|e| e["event"] == event)
}

fn pull_ref(n: i64) -> String {
    format!("refs/pull/{n}/head")
}

fn falsy(v: &Value) -> bool {
    v.is_null() || v.as_array().is_some_and(Vec::is_empty) || v.as_object().is_some_and(|o| o.is_empty())
}

fn assert_outcome(w: &W, n: i64, outcome: &str) {
    assert!(outcomes(w).contains(&(n, outcome.to_owned())), "{n} {outcome}: {:?}", outcomes(w));
}

// tests ------------------------------------------------------------------------------------------

#[test]
fn test_intake_takes_open_requests_on_the_target_assigned_to_the_train_after_their_own_runs() {
    let mut w = world();
    let a = w.forge().open_pr("a", &[("a.txt", "a")]);
    w.forge().open_pr_with("u", &[("u.txt", "u")], OpenOptions { assign: false, ..Default::default() });
    w.forge().open_pr_with("o", &[("o.txt", "o")], OpenOptions { base: "other", ..Default::default() });
    assert_eq!(w.tick(), "waiting");
    assert!(w.forge().car_branches().is_empty(), "own runs still going: waits");
    assert_eq!(iids(&w.state().unwrap()["queue"]), vec![a], "only the assigned request on the target");
    w.forge().finish_ref(&pull_ref(a));
    assert_eq!(w.tick(), "testing");
    assert_eq!(w.forge().car_branches(), vec!["merge-train/main/2"]);
    let calls = w.forge().calls.clone();
    let fetches: Vec<_> =
        calls.iter().filter(|c| c.1.ends_with("/actions/runs") && !c.2.contains_key("event")).collect();
    assert!(!fetches.is_empty() && fetches.iter().all(|c| c.2["ref"] == vec![pull_ref(a)]));
}

#[test]
fn test_a_failed_own_run_is_retriggered_once_and_only_then_stops_the_request() {
    let mut w = world();
    let a = w.forge().open_pr("a", &[("a.txt", "a"), ("BROKEN", "x")]);
    let old = w.forge().prs[&a].sha.clone().unwrap();
    w.forge().finish();
    w.tick(); // its own run failed: Forgejo has no rerun API, so one empty commit re-triggers it
    assert!(w.events.iter().any(|e| e["event"] == "own-retriggered" && e["head"] != "refused"), "{:?}", w.events);
    assert_eq!(assignees(&w, a), vec![TRAIN_ID], "a flake is not handed back");
    assert!(w.forge().kickbacks(a).is_empty());
    w.tick(); // Forgejo has not recorded the retrigger head yet: wait, do not stop on the old head
    assert_eq!(assignees(&w, a), vec![TRAIN_ID], "the recording lag must not stop the request");
    w.forge().process();
    let head = w.forge().prs[&a].sha.clone().unwrap();
    assert!(
        head != old && w.server.git(&["rev-parse", &format!("{head}^")]) == old,
        "the retrigger is one empty commit"
    );
    assert!(w.server.has_file(&head, "BROKEN"));
    w.forge().finish(); // the retriggered run fails too: the tree is still broken
    w.tick();
    assert_eq!(assignees(&w, a), vec![AUTHOR_ID]);
    let notes = w.forge().kickbacks(a);
    assert!(notes.len() == 1 && notes[0].contains("own pipeline"), "{notes:?}");
    let patch = ("PATCH".to_owned(), format!("/repos/{REPO}/issues/{a}"), Some(json!({"assignees": [AUTHOR]})));
    assert!(w.forge().writes.contains(&patch));
    assert!(w.forge().car_branches().is_empty());
}

#[test]
fn test_a_flaky_own_run_is_retriggered_and_the_request_rides_the_train() {
    let mut w = world();
    let a = w.forge().open_pr("a", &[("a.txt", "a")]);
    w.forge().finish_with("failure"); // flake: a healthy tree fails once
    w.tick();
    assert!(saw(&w, "own-retriggered"), "{:?}", w.events);
    w.forge().process();
    w.forge().finish(); // the retriggered run passes
    w.ticks(3);
    assert!(!w.forge().car_branches().is_empty(), "the request should ride the train after a flake");
    assert!(w.forge().kickbacks(a).is_empty());
}

#[test]
fn test_a_flaky_car_pipeline_is_retriggered_and_the_car_can_still_pass() {
    let mut w = world();
    let a = w.forge().open_pr("a", &[("a.txt", "a")]);
    w.forge().finish();
    w.tick(); // car built and opened
    w.forge().process(); // Forgejo runs the workflows on the car branch
    let push_runs = w.forge().car_runs();
    assert!(!push_runs.is_empty());
    for r in push_runs {
        w.forge().set_run(r.id, "failure"); // flake on the car's own pipeline
    }
    w.tick(); // no rerun API: one empty commit re-triggers the car
    assert!(saw(&w, "car-retriggered"), "{:?}", w.events);
    assert_eq!(w.forge().car_branches().len(), 1);
    w.forge().process(); // the new car head has its push run
    w.forge().finish(); // and it passes
    settle(&mut w);
    assert_merged(&w, &[a]);
}

#[test]
fn test_draft_fork_and_approvals_from_reviews() {
    let mut w = T(world_with(3, |c| c.required_approvals = 1));
    let d = w.forge().open_pr_with("d", &[("d.txt", "d")], OpenOptions { draft: true, ..Default::default() });
    let f = w.forge().open_pr_with("f", &[("f.txt", "f")], OpenOptions { fork: true, ..Default::default() });
    let p = w.forge().open_pr("p", &[("p.txt", "p")]);
    w.forge().finish();
    w.ticks(2);
    assert_eq!(assignees(&w, d), vec![AUTHOR_ID]);
    assert_eq!(assignees(&w, f), vec![AUTHOR_ID]);
    assert_eq!(assignees(&w, p), vec![TRAIN_ID]);
    assert!(w.state().unwrap()["cars"].as_array().unwrap().is_empty(), "unapproved: stays queued");
    w.forge().reviews.insert(
        p,
        vec![
            json!({"id": 1, "user": {"id": OPERATOR_ID}, "state": "APPROVED", "stale": true}),
            json!({"id": 2, "user": {"id": AUTHOR_ID}, "state": "COMMENT"}),
        ],
    );
    w.tick();
    assert!(w.state().unwrap()["cars"].as_array().unwrap().is_empty(), "a stale approval does not count");
    w.forge()
        .reviews
        .get_mut(&p)
        .unwrap()
        .push(json!({"id": 3, "user": {"id": OPERATOR_ID}, "state": "APPROVED", "stale": false}));
    settle(&mut w);
    assert_merged(&w, &[p]);
}

#[test]
fn test_three_requests_ride_parallel_cars_and_land_in_one_push_marked_merged_by_autodetect() {
    let mut w = world();
    let old_main = w.main();
    let prs: Vec<i64> = ["a", "b", "c"]
        .iter()
        .map(|n| {
            let file = format!("{n}.txt");
            w.forge().open_pr(n, &[(file.as_str(), n)])
        })
        .collect();
    w.forge().finish();
    assert_eq!(w.tick(), "testing");
    let cars = w.forge().car_branches();
    assert_eq!(cars, vec!["merge-train/main/4", "merge-train/main/5", "merge-train/main/6"]);
    let heads: Vec<String> = cars.iter().map(|c| w.server.head(&format!("refs/heads/{c}")).unwrap()).collect();
    assert_eq!(w.server.git(&["rev-parse", &format!("{}^", heads[0])]), old_main);
    assert_eq!(w.server.git(&["rev-parse", &format!("{}^", heads[1])]), heads[0]);
    assert_eq!(w.server.git(&["rev-parse", &format!("{}^", heads[2])]), heads[1]);
    let running: Vec<Run> = w.forge().car_runs().into_iter().filter(|r| r.status == "waiting").collect();
    assert_eq!(running.len(), 3 * WORKFLOWS.len(), "every car's workflows run at once, from its branch push");
    let mut refs: Vec<String> = running.iter().map(|r| r.reference.clone()).collect();
    refs.sort();
    refs.dedup();
    assert_eq!(refs, cars.iter().map(|c| format!("refs/heads/{c}")).collect::<Vec<_>>());
    w.forge().finish();
    w.run_until(idle, 60, nothing);
    assert_eq!(w.main(), heads[2], "the target is the commit the last car tested");
    assert_merged(&w, &prs);
    assert_eq!(outcomes(&w), prs.iter().map(|n| (*n, "merged".to_owned())).collect::<Vec<_>>());
    for (n, head) in prs.iter().zip(&heads) {
        assert_eq!(w.forge().prs[n].sha.as_ref(), Some(head));
    }
    assert!(w.forge().car_branches().is_empty(), "car branches deleted");
    let to_main: Vec<&Push> = w.pushes.iter().filter(|p| p.reference == "refs/heads/main").collect();
    assert!(to_main.len() == 1 && to_main[0].expect == old_main, "one push, leased on the old target");
    assert!(w.pushes.iter().all(|p| p.options.is_empty()), "Forgejo takes no push options");
}

#[test]
fn test_a_car_waits_for_every_workflow_and_fails_on_any() {
    let mut w = world();
    let a = w.forge().open_pr("a", &[("a.txt", "a")]);
    w.forge().finish();
    w.tick();
    let branches = w.forge().car_branches();
    assert_eq!(branches.len(), 1);
    let branch = branches[0].clone();
    let car = w.server.head(&format!("refs/heads/{branch}")).unwrap();
    let lint = w.forge().car_runs().into_iter().find(|r| r.workflow_id == "lint.yml").unwrap();
    w.forge().set_run(lint.id, "success");
    assert_eq!(w.tick(), "testing", "ci.yml is still running");
    let ci = w.forge().car_runs().into_iter().find(|r| r.workflow_id == "ci.yml").unwrap();
    w.forge().set_run(ci.id, "failure");
    w.tick(); // Forgejo has no rerun API: one empty commit re-triggers the car
    assert!(saw(&w, "car-retriggered"), "{:?}", w.events);
    w.forge().process();
    let ci2 = w.forge().car_runs().into_iter().find(|r| r.workflow_id == "ci.yml" && r.commit_sha != car).unwrap();
    w.forge().set_run(ci2.id, "failure"); // the retriggered run fails too
    w.tick();
    assert_outcome(&w, a, "stopped");
    assert_ne!(w.main(), car);
    assert!(w.forge().kickbacks(a)[0].contains(&branch), "the comment names the car by its branch");
}

#[test]
fn test_a_failing_request_is_blamed_kicked_back_once_and_the_train_rebuilt() {
    let mut w = world();
    let a = w.forge().open_pr("a", &[("a.txt", "a")]);
    // passes alone, fails after a
    let b = w.forge().open_pr("b", &[("b.txt", "b"), ("conflicts-with-a.txt", "x")]);
    let c = w.forge().open_pr("c", &[("c.txt", "c")]);
    w.forge().finish();
    w.tick();
    w.forge().set_crash("POST", "/comments", "after"); // dies after the comment, before recording it
    w.forge().finish();
    for _ in 0..60 {
        match w.try_tick() {
            Err(_) => break,
            Ok(result) => {
                finishing(&mut w, &result);
                if idle(&mut w, &result) {
                    break;
                }
            }
        }
    }
    assert!(w.forge().crash.is_none(), "the crash fired");
    settle(&mut w);
    assert_merged(&w, &[a, c]);
    let pr = w.forge().prs[&b].clone();
    assert!(pr.state == "open" && !pr.merged);
    assert_eq!(pr.assignees, vec![AUTHOR_ID], "handed back to its author by login");
    let notes = w.forge().kickbacks(b);
    assert!(notes.len() == 1 && notes[0].contains("its train car failed"), "{notes:?}");
    assert!(!w.server.has_file(&w.main(), "b.txt") && w.server.has_file(&w.main(), "c.txt"));
}

#[test]
fn test_a_request_pushed_to_in_the_train_is_requeued_and_waits_for_its_own_runs() {
    let mut w = world();
    let a = w.forge().open_pr("a", &[("a.txt", "a")]);
    let b = w.forge().open_pr("b", &[("b.txt", "b")]);
    w.forge().finish();
    w.tick();
    w.forge().push_to(a, &[("a.txt", "a2")]);
    w.tick();
    let state = w.state().unwrap();
    assert_eq!(iids(&state["queue"]), vec![a]);
    assert_eq!(iids(&state["cars"]), vec![b]);
    w.forge().finish_ref(&pull_ref(a));
    settle(&mut w);
    assert_merged(&w, &[a, b]);
    assert_eq!(w.server.file(&w.main(), "a.txt"), "a2");
}

#[test]
fn test_a_request_unassigned_in_the_train_is_withdrawn() {
    let mut w = world();
    let a = w.forge().open_pr("a", &[("a.txt", "a")]);
    let b = w.forge().open_pr("b", &[("b.txt", "b")]);
    w.forge().finish();
    w.tick();
    w.forge().prs.get_mut(&a).unwrap().assignees.clear();
    settle(&mut w);
    assert_eq!(w.forge().prs[&a].state, "open");
    assert_outcome(&w, a, "withdrawn");
    assert_merged(&w, &[b]);
    assert!(!w.server.has_file(&w.main(), "a.txt"));
}

#[test]
fn test_a_target_moved_outside_the_train_rebuilds_every_car() {
    let mut w = world();
    let a = w.forge().open_pr("a", &[("a.txt", "a")]);
    let b = w.forge().open_pr("b", &[("b.txt", "b")]);
    w.forge().finish();
    w.tick();
    let first: Vec<String> = w.forge().car_branches();
    let operator = w.server.commit_files("main", &[("op.txt", Some("op"))], Some("main"), None);
    w.ticks(2);
    let now = w.forge().car_branches();
    assert!(first.iter().all(|c| !now.contains(c)), "old car branches deleted");
    let first_refs: Vec<String> = first.iter().map(|c| format!("refs/heads/{c}")).collect();
    let stale: Vec<Run> = w.forge().car_runs().into_iter().filter(|r| first_refs.contains(&r.reference)).collect();
    assert!(!stale.is_empty() && stale.iter().all(|r| r.status == "waiting"), "no cancel API: left to finish");
    w.forge().finish();
    settle(&mut w);
    assert_merged(&w, &[a, b]);
    assert_eq!(w.server.git(&["merge-base", "--is-ancestor", &operator, &w.main()]), "");
}

#[test]
fn test_landing_waits_for_forgejo_to_record_the_rebased_heads() {
    let mut w = world();
    w.forge().open_pr("x", &[("x.txt", "x")]);
    let a = w.forge().open_pr("a", &[("a.txt", "a")]);
    w.forge().finish();
    w.tick();
    w.forge().lag = 3;
    w.forge().finish();
    settle(&mut w);
    assert_merged(&w, &[a]);
}

#[test]
fn test_refuses_to_run_unless_autodetect_manual_merge_is_asserted_or_reported_on() {
    type Change = Box<dyn Fn(&mut FakeForgejo)>;
    let cases: Vec<(bool, Change, &str)> = vec![
        (false, Box::new(|_| {}), "does not report autodetect_manual_merge"),
        (true, Box::new(|fj| fj.repo["autodetect_manual_merge"] = json!(false)), "autodetect manual merge is off"),
        (true, Box::new(|fj| fj.repo["has_pull_requests"] = json!(false)), "pull requests are disabled"),
        (true, Box::new(|fj| fj.repo["full_name"] = json!("forge/other")), "reads as forge/other"),
    ];
    for (asserted, change, word) in cases {
        let mut w = T(world_with(3, |c| c.autodetect = asserted));
        w.forge().open_pr("a", &[("a.txt", "a")]);
        w.forge().finish();
        change(&mut w.forge());
        assert_eq!(w.tick(), "halted", "{word}");
        let halted = w.state().unwrap()["halted"].clone();
        assert!(halted.as_str().is_some_and(|h| h.contains(word)), "{word}: {halted}");
        assert!(w.forge().writes.is_empty() && w.pushes.is_empty(), "nothing written to Forgejo");
    }
    let mut w = world();
    w.forge().repo["autodetect_manual_merge"] = json!(true); // a Forgejo that reports it is believed
    w.forge().open_pr("a", &[("a.txt", "a")]);
    w.forge().finish();
    assert_eq!(w.tick(), "testing");
}

#[test]
fn test_an_assertion_that_is_wrong_lands_but_records_the_requests_unmarked() {
    let mut w = T(world_with(3, |c| c.sync_timeout = 60));
    w.forge().autodetect = false;
    let a = w.forge().open_pr("a", &[("a.txt", "a")]);
    w.forge().finish();
    settle(&mut w);
    let pr = w.forge().prs[&a].clone();
    assert!(Some(w.main()) == pr.sha && !pr.merged, "{pr:?}");
    assert_outcome(&w, a, "landed-unmarked");
}

#[test]
fn test_landing_source_pushes_start_pull_request_runs_the_train_does_not_wait_for() {
    let mut w = world();
    w.forge().open_pr("x", &[("x.txt", "x")]);
    let a = w.forge().open_pr("a", &[("a.txt", "a")]);
    w.forge().finish();
    w.tick();
    w.forge().finish_ref("refs/heads/merge-train/main/3");
    w.forge().finish_ref("refs/heads/merge-train/main/4");
    w.run_until(idle, 60, nothing); // nothing finishes the landing's pull_request_sync runs
    assert_merged(&w, &[a]);
    let runs: Vec<Run> = w.forge().runs.values().cloned().collect();
    let syncs: Vec<&Run> =
        runs.iter().filter(|r| r.event == "pull_request_sync" && r.reference == pull_ref(a)).collect();
    assert!(!syncs.is_empty() && syncs.iter().all(|r| r.status == "waiting"));
}

#[test]
fn test_every_call_matched_the_wire_contract() {
    // The fake refuses anything outside the contract; this checks the contract refuses what
    // Forgejo refuses, and that every route names its source.
    let h: std::collections::HashMap<String, String> = [("authorization".to_owned(), "token t".to_owned())].into();
    let none = std::collections::HashMap::new();
    let q = |pairs: &[(&str, &str)]| {
        parse_query(&pairs.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&"))
    };
    let r = format!("/api/v1/repos/{REPO}");
    let status = |method: &str, path: &str, query: &[(&str, &str)], body: Option<Value>, headers| {
        validate(method, path, &q(query), body.as_ref(), headers).map(|v| v.0)
    };
    assert_eq!(status("GET", &format!("{r}/pulls"), &[("state", "opened")], None, &h), Some(422));
    assert_eq!(status("GET", &format!("{r}/pulls"), &[("assignee", "x")], None, &h), Some(400));
    assert_eq!(status("PATCH", &format!("{r}/issues/3"), &[], Some(json!({"assignees": [10]})), &h), Some(422));
    assert_eq!(status("PATCH", &format!("{r}/issues/3"), &[], Some(json!({"assignee_ids": [10]})), &h), Some(422));
    assert_eq!(status("POST", &format!("{r}/pulls/3/merge"), &[], Some(json!({})), &h), Some(404));
    assert_eq!(status("POST", &format!("{r}/actions/runs/5/cancel"), &[], None, &h), Some(404));
    assert_eq!(status("GET", &format!("{r}/actions/runs"), &[("status", "failed")], None, &h), Some(400));
    assert_eq!(status("GET", "/api/v1/user", &[], None, &none), Some(401));
    assert_eq!(status("GET", &format!("{r}/branches/merge-train/main/4"), &[], None, &h), None);
    assert!(ROUTES.iter().all(|route| route.3.contains("api.go:")));
}

#[test]
fn test_cleanup_drains_a_gone_branch_even_though_delete_answers_500() {
    // Forgejo 15.0.12 answers 500, not 404, for a DELETE of a branch that does not exist. A cleanup
    // item whose branch is already gone must drain through the existence check instead of spinning
    // on the 500 every tick.
    let mut w = world();
    w.forge().open_pr("a", &[("a.txt", "a")]);
    w.forge().finish();
    w.tick(); // car built and opened
    let branches = w.forge().car_branches();
    assert_eq!(branches.len(), 1);
    let branch = branches[0].clone();
    w.server.git(&["update-ref", "-d", &format!("refs/heads/{branch}")]); // gone behind the train's back
    {
        let mut kube = w.kube();
        let text = kube.objects[STATE]["data"]["state.json"].as_str().unwrap().to_owned();
        let mut state: Value = serde_json::from_str(&text).unwrap();
        state["cleanup"]
            .as_array_mut()
            .unwrap()
            .push(json!({"branch": branch, "car_mr": null, "close": true, "since": 0}));
        kube.objects.get_mut(STATE).unwrap()["data"]["state.json"] = json!(state.to_string());
    }
    w.ticks(2);
    let cleanup = w.state().unwrap()["cleanup"].clone();
    assert!(cleanup.as_array().unwrap().is_empty(), "{cleanup}");
}

// Early cars and retriggered cars (they exist in the deployed controller, not in the Python suite) ----

#[test]
fn test_an_early_car_lands_only_after_its_own_runs_and_the_car_both_passed() {
    let mut w = early_world();
    let a = w.forge().open_pr("a", &[("a.txt", "a")]);
    let before = w.main();
    assert_eq!(w.tick(), "testing", "the car does not wait for the own runs");
    let cars = w.forge().car_branches();
    assert_eq!(cars.len(), 1);
    w.forge().finish_ref(&format!("refs/heads/{}", cars[0]));
    w.ticks(5);
    let car = w.state().unwrap()["cars"][0].clone();
    assert_eq!(car["status"], "passed");
    assert_eq!(car["own"], "pending");
    assert_eq!(car["entry"]["trusted"], json!([]));
    assert!(w.main() == before && falsy(&w.state().unwrap()["landing"]));
    w.forge().finish_ref(&pull_ref(a));
    settle(&mut w);
    assert_merged(&w, &[a]);
}

#[test]
fn test_an_early_car_whose_own_runs_fail_never_lands() {
    let mut w = early_world();
    let a = w.forge().open_pr("a", &[("a.txt", "a")]);
    let b = w.forge().open_pr("b", &[("b.txt", "b")]);
    w.run_until(idle, 60, |w, _| {
        w.forge().finish_ref_with(&pull_ref(a), "failure");
        w.forge().finish_ref(&pull_ref(b));
        let branches = w.forge().car_branches();
        for branch in branches {
            w.forge().finish_ref(&format!("refs/heads/{branch}"));
        }
    });
    assert!(!w.forge().prs[&a].merged && !w.server.has_file(&w.main(), "a.txt"));
    assert_merged(&w, &[b]);
}

#[test]
fn test_a_stuck_own_run_does_not_hold_the_train() {
    fn all_but_own_of_a(w: &mut W, b: i64) {
        w.forge().process();
        let mut refs = vec![pull_ref(b)];
        let branches = w.forge().car_branches();
        refs.extend(branches.iter().map(|c| format!("refs/heads/{c}")));
        for reference in refs {
            w.forge().finish_ref(&reference);
        }
    }
    let mut w = early_world();
    let a = w.forge().open_pr("a", &[("a.txt", "a")]);
    let b = w.forge().open_pr("b", &[("b.txt", "b")]);
    w.tick();
    all_but_own_of_a(&mut w, b);
    w.ticks(2);
    assert!(!w.forge().prs[&b].merged, "b rides behind a");
    w.clock += w.cfg.ci_timeout;
    for _ in 0..30 {
        w.tick();
        all_but_own_of_a(&mut w, b);
    }
    assert_merged(&w, &[b]);
    assert!(!w.forge().prs[&a].merged);
    assert_eq!(iids(&w.state().unwrap()["queue"]), vec![a]);
}

#[test]
fn test_a_retriggered_car_rebuilds_the_cars_behind_it() {
    let mut w = world();
    let a = w.forge().open_pr("a", &[("a.txt", "a")]);
    let b = w.forge().open_pr("b", &[("b.txt", "b")]);
    w.forge().finish();
    w.tick();
    let cars = w.state().unwrap()["cars"].as_array().unwrap().clone();
    assert_eq!(cars.len(), 2);
    let (first, second) = (cars[0].clone(), cars[1].clone());
    w.forge().finish();
    let run = w.forge().car_runs().into_iter().find(|r| r.commit_sha == first["head"].as_str().unwrap()).unwrap();
    w.forge().set_run(run.id, "failure");
    w.tick();
    let heads: Vec<Value> = w.state().unwrap()["cars"].as_array().unwrap().iter().map(|c| c["head"].clone()).collect();
    assert!(!heads.contains(&second["head"]));
    settle(&mut w);
    assert_merged(&w, &[a, b]);
}

#[test]
fn test_a_deleted_source_branch_stops_before_building_a_car() {
    let mut w = world();
    let a = w.forge().open_pr("a", &[("a.txt", "a")]);
    let b = w.forge().open_pr("b", &[("b.txt", "b")]);
    w.forge().finish();
    // Forgejo reports refs/pull/<n>/head when the source branch was deleted while the PR stayed open.
    w.server.git(&["update-ref", "-d", "refs/heads/a"]);
    w.forge().prs.get_mut(&a).unwrap().head = pull_ref(a);
    settle(&mut w);
    assert_outcome(&w, a, "stopped");
    assert_eq!(assignees(&w, a), vec![AUTHOR_ID]);
    let notes = w.forge().kickbacks(a);
    assert!(notes.len() == 1 && notes[0].contains("source branch was deleted"), "{notes:?}");
    assert!(!saw(&w, "landing-aborted"), "{:?}", w.events);
    assert_merged(&w, &[b]);
}

#[test]
fn test_a_source_branch_deleted_during_landing_ejects_the_pr_without_deadlock() {
    let mut w = world();
    let a = w.forge().open_pr("a", &[("a.txt", "a")]);
    let b = w.forge().open_pr("b", &[("b.txt", "b")]);
    w.server.commit_files("main", &[("m.txt", Some("m"))], Some("main"), None);
    w.forge().finish();
    w.tick(); // cars built
    w.forge().finish();

    // Delete a's source branch behind the train's back right before landing starts.
    w.server.git(&["update-ref", "-d", "refs/heads/a"]);
    settle(&mut w);
    assert_outcome(&w, a, "stopped");
    assert_eq!(assignees(&w, a), vec![AUTHOR_ID]);
    let notes = w.forge().kickbacks(a);
    assert!(notes.len() == 1 && notes[0].contains("source branch `a` does not exist"), "{notes:?}");
    assert!(!saw(&w, "landing-aborted"), "{:?}", w.events);
    assert_merged(&w, &[b]);
}

#[test]
fn test_repeated_landing_aborts_eject_the_stuck_car_and_unblock_the_train() {
    let mut w = T(world_with(3, |c| c.sync_timeout = 60));
    let a = w.forge().open_pr("a", &[("a.txt", "a")]);
    let b = w.forge().open_pr("b", &[("b.txt", "b")]);
    w.server.commit_files("main", &[("m.txt", Some("m"))], Some("main"), None);
    w.forge().finish();
    w.tick(); // cars built
    w.forge().finish(); // both car pipelines pass
    w.forge().lag = 10_000;
    for _ in 0..40 {
        let result = w.tick();
        if result == "stopped" {
            break;
        }
        let retry_at = w.state().unwrap()["retry_landing_at"].as_i64().unwrap_or(0);
        if retry_at > w.clock {
            w.clock = retry_at;
        } else {
            w.clock += 61;
        }
    }
    assert_outcome(&w, a, "stopped");
    assert_eq!(assignees(&w, a), vec![AUTHOR_ID]);
    assert!(
        w.events.iter().any(|e| e["event"] == "landing-aborted" && e["ejected"] == true && e["failures"] == 5),
        "{:?}",
        w.events
    );
    let notes = w.forge().kickbacks(a);
    assert!(notes.len() == 1 && notes[0].contains("landing failed 5 times"), "{notes:?}");
    {
        let mut fj = w.forge();
        fj.lag = 0;
        for p in fj.pending.iter_mut() {
            p.0 = 0;
        }
        fj.process();
    }
    settle(&mut w);
    assert_merged(&w, &[b]);
}
