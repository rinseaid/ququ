"""The scenarios of test_ququ.py and test_ququ_forgejo.py, run against the Rust binary.

The fake forges and fake Kubernetes API are served over HTTP, git is real, and every tick is one
`ququ once` process. A crash is the process killed mid-request or mid-push.

    cargo build && python3 conformance.py [name ...]
"""
import hashlib
import hmac
import http.server
import json
import os
import shutil
import signal
import socket
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

HERE = Path(__file__).resolve().parent
# QUQU_REFERENCE points at another copy of ququ.py and its suites (a deployment's vendored one).
REFERENCE = Path(os.environ.get("QUQU_REFERENCE", HERE)).resolve()
sys.path.insert(0, str(REFERENCE))
import ququ as mt  # noqa: E402
import test_ququ as gitlab  # noqa: E402
import test_ququ_forgejo as forgejo  # noqa: E402

BINARY = str(Path(os.environ.get("QUQU_BIN", HERE / "target" / "debug" / "ququ")).resolve())
Crash = gitlab.Crash

# These call Python internals directly; `cargo test` covers the same behaviour in Rust.
INTERNAL = {
    "test_every_event_the_controller_logs_has_a_train_saying", "test_the_narrator_never_breaks_logging",
    "test_ticks_rotate_their_sayings_and_name_the_counts",
    "test_the_heartbeat_logs_changes_at_once_and_sameness_every_ten_minutes",
    "test_two_controllers_cannot_both_write", "test_file_store_cas_round_trip_and_conflict",
    "test_configuration_refuses_bad_depths_and_listed_targets", "test_disabled_unless_explicitly_enabled",
    "test_credentials_stay_out_of_argv_and_the_clone_config", "test_sigterm_stops_the_loop_between_ticks",
    "test_configuration_reads_the_forgejo_environment", "test_early_cars_are_off_by_default",
    # About the deployment's own manifests, not the controller.
    "test_legacy_gitlab_trains_removed_from_kustomization",
}
# These start the controller as a process: the same test, pointed at the binary.
PROCESS = {"test_the_running_loop_exits_promptly_on_sigterm",
           "test_a_disabled_train_idles_without_reading_anything_until_sigterm"}

GIT_SHIM = """#!/bin/sh
real="$QUQU_REAL_GIT"
case " $* " in *" push "*) ;; *) exec "$real" "$@" ;; esac
opts=""; expect=""; prev=""
for a; do
  case "$a" in --force-with-lease=*) expect="${a##*:}" ;; esac
  [ "$prev" = "-o" ] && opts="$opts $a"
  prev="$a"; last="$a"
done
src="${last%%:*}"; ref="${last#*:}"
suffix=""; when=""
[ -f "$QUQU_CRASH" ] && read -r suffix when < "$QUQU_CRASH"
hit=""
case "$ref" in *"$suffix") [ -n "$suffix" ] && hit=1 ;; esac
if [ -n "$hit" ] && [ "$when" = before ]; then : > "$QUQU_CRASH.fired"; kill -9 $PPID; exit 1; fi
"$real" "$@"; rc=$?
echo "$ref|$src|$expect|$opts|$rc" >> "$QUQU_PUSHES"
if [ -n "$hit" ] && [ "$when" = after ]; then : > "$QUQU_CRASH.fired"; kill -9 $PPID; fi
exit $rc
"""


class Api(http.server.ThreadingHTTPServer):
    """One server per process: the current world's forge and Kubernetes transports."""

    def __init__(self):
        super().__init__(("127.0.0.1", 0), Handler)
        self.forge, self.kube, self.proc, self.crashed, self.failure = None, None, None, None, None
        self.url = f"http://127.0.0.1:{self.server_address[1]}"
        self.lock, self.cookies = threading.Lock(), []
        threading.Thread(target=self.serve_forever, daemon=True).start()


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def answer(self):
        api = self.server
        if not self.path.startswith("/api/"):  # the panel's session check against Forgejo's pages
            api.cookies.append(self.headers.get("Cookie"))
            self.send_response(200 if self.headers.get("Cookie") == "session=ok" else 303)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        body = self.rfile.read(int(self.headers.get("Content-Length") or 0)) or None
        headers = {name: self.headers[name] for name in ("PRIVATE-TOKEN", "Authorization", "Content-Type")
                   if self.headers.get(name) is not None}
        transport = api.kube if self.path.startswith("/api/v1/namespaces/") else api.forge
        with api.lock:
            try:
                status, payload = transport(self.command, api.url + self.path, headers, body)
            except Crash as crash:
                api.crashed = crash
                api.proc.kill()
                api.proc.wait()
                return
            except BaseException as error:  # a broken fake must fail the test, not hang it
                api.failure = error
                status, payload = 500, b""
        self.send_response(status)
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    do_GET = do_POST = do_PUT = do_PATCH = do_DELETE = answer


API = Api()


class RustController:
    def __init__(self, world, forge_fake):
        self.w, self.fake = world, forge_fake

    def tick(self):
        w, cfg = self.w, self.w.cfg
        shim = w.tmp / "shim"
        if not shim.exists():
            shim.mkdir()
            (shim / "git").write_text(GIT_SHIM)
            (shim / "git").chmod(0o755)
            (w.tmp / "token").write_text("token\n")
        crash, pushes = w.tmp / "crash", w.tmp / "pushes"
        for path in (crash, Path(f"{crash}.fired"), pushes):
            path.unlink(missing_ok=True)
        if gitlab.CrashingGit.crash:
            crash.write_text(f"{gitlab.CrashingGit.crash[1]} {gitlab.CrashingGit.crash[2]}\n")
        forge = cfg.forge
        env = {
            "PATH": f"{shim}{os.pathsep}{os.environ['PATH']}", "QUQU_REAL_GIT": shutil.which("git"),
            "QUQU_CRASH": str(crash), "QUQU_PUSHES": str(pushes), "QUQU_NOW": str(w.clock[0]),
            "TRAIN_ENABLED": "true", "TRAIN_FORGE": forge, "TRAIN_USER": cfg.train_user,
            "TRAIN_TARGET_BRANCH": cfg.target_branch, "TRAIN_DEPTH": str(cfg.depth),
            "TRAIN_REQUIRED_APPROVALS": str(cfg.required_approvals), "TRAIN_CI_TIMEOUT_SECONDS": str(cfg.ci_timeout),
            "TRAIN_PIPELINE_APPEAR_SECONDS": str(cfg.pipeline_appear),
            "TRAIN_SYNC_TIMEOUT_SECONDS": str(cfg.sync_timeout), "TRAIN_WORKDIR": cfg.workdir,
            "TRAIN_GIT_URL": cfg.git_url, "TRAIN_COMMITTER_EMAIL": cfg.committer_email,
            "TRAIN_PROJECT_ID": "" if cfg.project_id is None else str(cfg.project_id),
            "TRAIN_STATE_NAMESPACE": gitlab.NAMESPACE, "TRAIN_STATE_CONFIGMAP": getattr(forgejo, "STATE", "ququ-fixture-state") if forge == "forgejo"
            else "ququ-fixture-state",
            "TRAIN_KUBE_API": API.url, "TRAIN_KUBE_TOKEN_FILE": "",
            "TRAIN_EARLY_CARS": str(getattr(cfg, "early_cars", False)).lower(),
        }
        if forge == "forgejo":
            env.update(FORGEJO_URL=API.url, FORGEJO_TOKEN_FILE=str(w.tmp / "token"), TRAIN_REPO=cfg.project_path,
                       TRAIN_FORGEJO_AUTODETECT_MANUAL_MERGE=str(cfg.autodetect_asserted).lower())
        else:
            env.update(GITLAB_URL=API.url, GITLAB_TOKEN_FILE=str(w.tmp / "token"),
                       TRAIN_PROJECT_PATH=cfg.project_path)
        API.forge, API.kube, API.crashed, API.failure = self.fake.transport, w.kube.transport, None, None
        API.proc = subprocess.Popen([BINARY, "once"], env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                    text=True)
        out, err = API.proc.communicate(timeout=120)
        if pushes.exists():
            for line in pushes.read_text().splitlines():
                ref, src, expect, opts, rc = line.split("|")
                gitlab.CrashingGit.pushes.append((ref, src, expect, tuple(opts.split()), rc == "0"))
        events = [json.loads(line) for line in out.splitlines()]
        for event in events:
            event.pop("msg", None)
        w.events.extend(e for e in events if e["event"] != "tick")
        if API.failure:
            raise API.failure
        if API.crashed:
            raise API.crashed
        if Path(f"{crash}.fired").exists():
            gitlab.CrashingGit.crash = None
            raise Crash("crash around push")
        if events and events[-1]["event"] == "tick":
            return events[-1]["result"]
        raise RuntimeError(f"pass failed (exit {API.proc.returncode}): {out[-600:]} {err[-600:]}")


PYTHON = {gitlab.World: gitlab.World.controller, forgejo.World: forgejo.World.controller}
gitlab.World.controller = lambda self: RustController(self, self.gl)
forgejo.World.controller = lambda self: RustController(self, self.fj)


def as_binary(test):
    """Runs a process test with `python -I ququ.py` replaced by the binary."""
    real = subprocess.Popen

    class Popen(real):
        def __init__(self, argv, *args, **kwargs):
            if argv[-1].endswith("ququ.py"):
                argv = [BINARY]
                kwargs["env"] = {**kwargs["env"], "TRAIN_KUBE_TOKEN_FILE": ""}
            super().__init__(argv, *args, **kwargs)

    subprocess.Popen = Popen
    try:
        test()
    finally:
        subprocess.Popen = real


# What only the Rust service does --------------------------------------------------------------


def http(method, url, body=None, headers=None):
    request = urllib.request.Request(url, data=body, method=method, headers=headers or {})
    try:
        with urllib.request.urlopen(request, timeout=10) as response:
            return response.status, response.read()
    except urllib.error.HTTPError as error:
        return error.code, error.read()


def eventually(check, what, seconds=60):
    deadline = time.time() + seconds
    while time.time() < deadline:
        if check():
            return
        time.sleep(0.2)
    raise AssertionError(f"timed out waiting for {what}")


def test_one_service_trains_two_forges_on_webhooks_alone():
    """Poll interval far beyond the test: anything that happens after the first pass, a webhook did."""
    fj, gl = forgejo.world(), gitlab.World()
    gitlab.TESTS_CLEANUP.append(gl)
    apis = {"fj": Api(), "gl": Api()}
    apis["fj"].forge, apis["gl"].forge = fj.fj.transport, gl.gl.transport
    secret = "a-webhook-secret-of-decent-length"
    (fj.tmp / "token").write_text("token")
    (fj.tmp / "secret").write_text(secret + "\n")
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        port = probe.getsockname()[1]
    config = f"""
listen = "127.0.0.1:{port}"
poll_seconds = 3600
state_dir = "{fj.tmp}/state"
work_dir = "{fj.tmp}/clones"
[defaults]
user = "{forgejo.TRAIN}"
token_file = "{fj.tmp}/token"
webhook_secret_file = "{fj.tmp}/secret"
[[repo]]
name = "forgejo-repo"
url = "{apis['fj'].url}"
repo = "{forgejo.REPO}"
git_url = "file://{fj.server.path}"
autodetect_manual_merge = true
[[repo]]
name = "gitlab-repo"
forge = "gitlab"
url = "{apis['gl'].url}"
repo = "{gitlab.PROJECT}"
git_url = "file://{gl.server.path}"
"""
    (fj.tmp / "state").mkdir()
    (fj.tmp / "ququ.toml").write_text(config)
    a = fj.fj.open_pr("a", {"a.txt": "a"})
    b = gl.gl.open_mr("b", {"b.txt": "b"})
    log = open(fj.tmp / "log", "w+")
    proc = subprocess.Popen([BINARY, "--config", str(fj.tmp / "ququ.toml")], stdout=log, stderr=log,
                            env={"PATH": os.environ["PATH"]})
    base = f"http://127.0.0.1:{port}"
    try:
        def up():
            try:
                return http("GET", base + "/healthz")[0] == 200
            except OSError:
                return False
        eventually(up, "the service to listen")

        def poke():
            body = b'{"ref":"refs/heads/a"}'
            signature = hmac.new(secret.encode(), body, hashlib.sha256).hexdigest()
            assert http("POST", base + "/ququ/hooks/forgejo-repo", body,
                        {"X-Forgejo-Signature": signature})[0] == 202
            assert http("POST", base + "/ququ/hooks/gitlab-repo", b"{}", {"X-Gitlab-Token": secret})[0] == 202
            with apis["fj"].lock:
                fj.fj.finish()
            with apis["gl"].lock:
                gl.gl.process()
                gl.gl.finish()

        assert http("POST", base + "/ququ/hooks/forgejo-repo", b"{}", {"X-Forgejo-Signature": "00"})[0] == 401
        assert http("POST", base + "/ququ/hooks/gitlab-repo", b"{}", {"X-Gitlab-Token": "wrong"})[0] == 401
        assert http("POST", base + "/ququ/hooks/nobody", b"{}")[0] == 404

        panel = f"{base}/ququ/api/{forgejo.REPO}"
        assert http("GET", panel)[0] == 404, "no cookie"
        assert http("GET", panel, headers={"Cookie": "session=bad"})[0] == 404
        status, body = http("GET", panel, headers={"Cookie": "session=ok"})
        assert status == 200, status
        view = json.loads(body)["trains"]
        assert len(view) == 1 and view[0]["branch"] == "main", view
        assert http("GET", f"{base}/ququ/api/{gitlab.PROJECT}", headers={"Cookie": "session=ok"})[0] == 404
        assert not apis["gl"].cookies, "a Forgejo cookie reached GitLab"
        assert b"QuQu merge train" in http("GET", base + "/ququ/panel.js")[1]

        def landed():
            poke()
            time.sleep(1)
            return fj.fj.prs[a]["merged"] and gl.gl.mrs[b]["state"] == "merged"
        eventually(landed, "both requests to land")
        proc.send_signal(signal.SIGTERM)
        assert proc.wait(timeout=20) == 0
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()
        log.seek(0)
        events = [json.loads(line) for line in log.read().splitlines()]
        log.close()
    assert {e.get("repo") for e in events if e["event"] == "merged"} == {"forgejo-repo", "gitlab-repo"}, events
    assert events[-1]["event"] == "stopped-by-sigterm"


def test_the_janitor_deletes_only_merged_unmoved_branches():
    w = forgejo.world()
    api = Api()
    seen = []

    def pr(number, ref, sha, merged=True):
        return {"number": number, "merged": merged, "updated_at": "2999-01-01T00:00:00Z",
                "base": {"ref": "main", "repo_id": 1}, "head": {"ref": ref, "sha": sha, "repo_id": 1}}

    # As Forgejo answers: head.sha is the live branch tip; refs/pull/N/head is what was merged.
    prs = [pr(1, "feat/a", "aaa"), pr(2, "feat/moved", "zzz"), pr(3, "feat/open", "ccc", merged=False),
           pr(4, "feat/reused", "ddd")]
    opened = [pr(5, "feat/reused", "ddd", merged=False)]
    refs = {1: "aaa", 2: "bbb", 4: "ddd"}
    branches = {"feat/a": "aaa", "feat/moved": "zzz", "feat/open": "ccc", "feat/reused": "ddd"}

    def transport(method, url, headers, body=None):
        parts = urllib.parse.urlsplit(url)
        if parts.path.endswith("/pulls"):
            query = urllib.parse.parse_qs(parts.query)
            rows = opened if query["state"] == ["open"] else prs
            return 200, json.dumps(rows if query["page"] == ["1"] else []).encode()
        if "/git/refs/pull/" in parts.path:
            number = int(parts.path.split("/")[-2])
            ref = {"ref": f"refs/pull/{number}/head", "object": {"sha": refs[number]}}
            return 200, json.dumps([ref]).encode()
        name = parts.path.split("/branches/")[1]
        seen.append((method, name))
        if method == "DELETE":
            del branches[name]
            return 204, b""
        return 200, json.dumps({"protected": False, "commit": {"id": branches[name]}}).encode()

    api.forge = transport
    (w.tmp / "token").write_text("t")
    env = {"PATH": os.environ["PATH"], "TRAIN_FORGE": "forgejo", "FORGEJO_URL": api.url, "TRAIN_REPO": "o/r",
           "TRAIN_USER": "bot", "FORGEJO_TOKEN_FILE": str(w.tmp / "token"), "TRAIN_STATE_BACKEND": "file",
           "TRAIN_STATE_FILE": str(w.tmp / "state.json")}
    for dry, left in (("1", 4), ("0", 3)):
        done = subprocess.run([BINARY, "janitor"], env={**env, "DRY_RUN": dry}, capture_output=True, text=True,
                              timeout=60)
        assert done.returncode == 0, done.stderr
        assert len(branches) == left, (dry, branches, done.stdout)
    assert "feat/a" not in branches and [c for c in seen if c[0] == "DELETE"] == [("DELETE", "feat/a")]


def test_a_running_train_moves_between_python_and_rust_on_every_tick():
    """Cutover and rollback: each controller reads the state the other just wrote, on both forges."""
    for module, fake, opener in ((gitlab, "gl", "open_mr"), (forgejo, "fj", "open_pr")):
        for offset in (0, 1):
            w = module.world()
            forge = getattr(w, fake)
            open_request = getattr(forge, opener)
            good = [open_request("a", {"a.txt": "a"}), open_request("b", {"b.txt": "b"})]
            bad = open_request("c", {"conflicts-with-a.txt": "c"})
            rust = w.controller
            python = PYTHON[type(w)].__get__(w)
            for n in range(80):
                w.controller = python if (n + offset) % 2 else rust
                result = w.tick()
                forge.finish()
                if result == "idle" and not w.state()["cleanup"]:
                    break
            module.assert_merged(w, *good)
            assert (bad, "stopped") in w.outcomes(), w.outcomes()


def early_world():
    w = forgejo.world()
    w.cfg.early_cars = True
    return w


def test_an_early_car_lands_only_after_its_own_runs_and_the_car_both_passed():
    w = early_world()
    a = w.fj.open_pr("a", {"a.txt": "a"})
    before = w.main()
    assert w.tick() == "testing" and len(w.fj.car_branches()) == 1, "the car does not wait for the own runs"
    w.fj.finish(ref=f"refs/heads/{w.fj.car_branches()[0]}")
    w.tick(5)
    car = w.state()["cars"][0]
    assert (car["status"], car["own"], car["entry"]["trusted"]) == ("passed", "pending", [])
    assert w.main() == before and not w.state()["landing"]
    w.fj.finish(ref=f"refs/pull/{a}/head")
    w.run_until(forgejo.idle(w), between=forgejo.finishing(w))
    forgejo.assert_merged(w, a)


def test_an_early_car_whose_own_runs_fail_never_lands():
    w = early_world()
    a = w.fj.open_pr("a", {"a.txt": "a"})
    b = w.fj.open_pr("b", {"b.txt": "b"})

    def own_of_a_fails(_):
        w.fj.finish(ref=f"refs/pull/{a}/head", status="failure")
        w.fj.finish(ref=f"refs/pull/{b}/head")
        for branch in w.fj.car_branches():
            w.fj.finish(ref=f"refs/heads/{branch}")

    w.run_until(forgejo.idle(w), between=own_of_a_fails)
    assert not w.fj.prs[a]["merged"] and not w.server.has_file(w.main(), "a.txt")
    forgejo.assert_merged(w, b)


def test_a_stuck_own_run_does_not_hold_the_train():
    w = early_world()
    a = w.fj.open_pr("a", {"a.txt": "a"})
    b = w.fj.open_pr("b", {"b.txt": "b"})
    w.tick()

    def all_but_own_of_a():
        w.fj.process()
        for ref in [f"refs/pull/{b}/head"] + [f"refs/heads/{c}" for c in w.fj.car_branches()]:
            w.fj.finish(ref=ref)

    all_but_own_of_a()
    w.tick(2)
    assert not w.fj.prs[b]["merged"], "b rides behind a"
    w.clock[0] += w.cfg.ci_timeout
    for _ in range(30):
        w.tick()
        all_but_own_of_a()
    forgejo.assert_merged(w, b)
    assert not w.fj.prs[a]["merged"] and [e["iid"] for e in w.state()["queue"]] == [a]


def test_a_retriggered_car_rebuilds_the_cars_behind_it():
    w = forgejo.world()
    a = w.fj.open_pr("a", {"a.txt": "a"})
    b = w.fj.open_pr("b", {"b.txt": "b"})
    w.fj.finish()
    w.tick()
    first, second = w.state()["cars"]
    w.fj.finish()
    next(r for r in w.fj.car_runs() if r["commit_sha"] == first["head"])["status"] = "failure"
    w.tick()
    assert second["head"] not in [c["head"] for c in w.state()["cars"]]
    w.run_until(forgejo.idle(w), between=forgejo.finishing(w))
    forgejo.assert_merged(w, a, b)


def main():
    only = sys.argv[1:]
    passed, failed, skipped = 0, [], 0
    for module, cleanup in ((gitlab, gitlab.TESTS_CLEANUP), (forgejo, forgejo.CLEANUP)):
        for name, test in sorted(vars(module).items()):
            if not name.startswith("test_") or not callable(test) or (only and not any(o in name for o in only)):
                continue
            if name in INTERNAL:
                skipped += 1
                continue
            label = f"{module.__name__}:{name}"
            try:
                as_binary(test) if name in PROCESS else test()
                passed += 1
                print(f"ok   {label}", flush=True)
            except BaseException as error:  # noqa: BLE001 - Crash is a BaseException
                if isinstance(error, KeyboardInterrupt):
                    raise
                failed.append(label)
                print(f"FAIL {label}: {type(error).__name__}: {str(error)[:700]}", flush=True)
            finally:
                while cleanup:
                    cleanup.pop().close()
    for name, test in sorted(globals().items()):
        if not name.startswith("test_") or (only and not any(o in name for o in only)):
            continue
        try:
            test()
            passed += 1
            print(f"ok   service:{name}", flush=True)
        except Exception as error:  # noqa: BLE001
            failed.append(name)
            print(f"FAIL service:{name}: {type(error).__name__}: {str(error)[:900]}", flush=True)
        finally:
            for cleanup in (gitlab.TESTS_CLEANUP, forgejo.CLEANUP):
                while cleanup:
                    cleanup.pop().close()
    print(f"{passed} passed, {len(failed)} failed, {skipped} Python-internal skipped")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
