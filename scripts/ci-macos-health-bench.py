#!/usr/bin/env python3
"""Temporary #5801 proof; native observations belong only on macOS CI."""
import argparse
import collections
import json
import math
import os
from pathlib import Path
import platform
import re
import selectors
import signal
import shutil
import subprocess
import sys
import time
import unittest

RUST = r'''
use aoe_core::{process::{self, metrics::MetricsSampler}, session::{Instance, Status}, tmux::Session};
use std::{io::{self, BufRead, Write}, process::Command, time::Instant};
fn main() {
    let instances: Vec<_> = (0..20).map(|i| {
        let mut row = Instance::new(&format!("w111-{i}"), "/tmp");
        row.id = format!("{i:08x}-0000-4000-8000-000000000000");
        row.status = Status::Running;
        row
    }).collect();
    if std::env::args().nth(1).as_deref() == Some("names") {
        for row in &instances { println!("{}", Session::generate_name(&row.id, &row.title)); }
        return;
    }
    std::env::set_var("W111_PID", std::process::id().to_string());
    std::env::set_var("W111_PHASE", "sentinel-spawn");
    let mut plain = Command::new("/usr/bin/true").spawn().unwrap();
    let plain_pid = plain.id();
    assert!(plain.wait().unwrap().success());
    std::env::set_var("W111_PHASE", "sentinel-fork");
    let mut command = Command::new("/usr/bin/true");
    // These are the ACTUAL public production callbacks, unchanged. Both must
    // run before exec, forcing Rust off its plain posix_spawn fast path.
    process::close_descriptors_on_exec(&mut command);
    process::reset_signals_on_exec(&mut command);
    let mut forked = command.spawn().unwrap();
    let fork_pid = forked.id();
    assert!(forked.wait().unwrap().success());
    let mut sampler = MetricsSampler::default();
    println!("{}", serde_json::json!({"ready":true,"pid":std::process::id(),
        "sentinels":{"sentinel-spawn":plain_pid,"sentinel-fork":fork_pid}}));
    io::stdout().flush().unwrap();
    for phase in io::stdin().lock().lines() {
        let phase = phase.unwrap();
        std::env::set_var("W111_PHASE", &phase);
        let started = Instant::now();
        let sample = sampler.sample(&instances);
        let ms = started.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(sample.agents.len(), 20, "missing agent rows");
        for row in &instances {
            let metric = sample.agents.iter().find(|m| m.id == row.id).expect("missing id");
            assert!(metric.procs.unwrap_or(0) >= 2, "missing shell/sleep descendants: {} {:?}", row.id, metric);
            assert!(metric.rss_bytes.unwrap_or(0) > 0, "missing RSS");
        }
        assert!(sample.memory.total_bytes > 0);
        println!("{}", serde_json::json!({"phase":phase,"pid":std::process::id(),"ms":ms,
            "agents":sample.agents.len(),"procs":sample.counts.procs,
            "row_procs":sample.agents.iter().map(|m| (&m.id,m.procs)).collect::<Vec<_>>()}));
        io::stdout().flush().unwrap();
    }
}
'''

GIT = ["git", "-c", "core.hooksPath=/dev/null"]
RUNTIME = None
# The child cannot exec until its group has a durable cleanup lease. If the
# controller is SIGKILLed before releasing the pipe, EOF makes it exit instead.
LAUNCH = r'''
import os, sys
import json
fd = int(sys.argv[1])
ready = os.read(fd, 1)
os.close(fd)
if ready != b"1":
    sys.exit(125)
# A protected system Python can strip DYLD variables at its own exec.
# Inject into the sampler, not the launcher.
os.environ.update(json.loads(sys.argv[2]))
os.execvpe(sys.argv[3], sys.argv[3:], os.environ)
'''


def save(path, data):
    temporary = path.with_suffix(path.suffix + ".new")
    temporary.write_text(json.dumps(data, indent=2) + "\n")
    temporary.replace(path)


def identity(pid):
    result = subprocess.run(["ps", "-p", str(pid), "-o", "pgid=", "-o", "lstart="],
                            capture_output=True, text=True, timeout=10)
    fields = result.stdout.strip().split(maxsplit=1)
    return fields if result.returncode == 0 and len(fields) == 2 else None


def running(pid, born):
    # A zombie keeps its identity until reaped but can no longer act.
    if identity(pid) != born:
        return False
    state = subprocess.run(["ps", "-p", str(pid), "-o", "stat="],
                           capture_output=True, text=True, timeout=10).stdout.strip()
    return bool(state) and not state.startswith("Z")


def stop_controller(pid, born):
    if pid == os.getpid() or not running(pid, born):
        return
    try:
        os.kill(pid, signal.SIGKILL)
    except ProcessLookupError:
        return
    deadline = time.monotonic() + 30
    while running(pid, born):
        if time.monotonic() >= deadline:
            raise RuntimeError("previous proof controller did not exit")
        time.sleep(0.1)


def build_dir():
    """Outside the per-mode scratch: built once, then removed by `cleanup` mode."""
    return Path(os.environ["RUNNER_TEMP"]).resolve() / "w111-native-health-build"


class Workspace:
    def __init__(self, out):
        self.out = out
        runner = Path(os.environ["RUNNER_TEMP"]).resolve()
        self.root = Path(os.environ.get("W111_SCRATCH", runner / "w111-native-health-work")).resolve()
        if self.root.parent != runner or self.root.name != "w111-native-health-work":
            raise RuntimeError("W111_SCRATCH must be RUNNER_TEMP/w111-native-health-work")
        if out == self.root or self.root in out.parents:
            raise RuntimeError("proof output must stay outside scratch")
        self.state_path = out / "cleanup-state.json"
        if self.state_path.exists():
            # A step the runner timed out can leave its controller running.
            cleanup(out)
        # The workflow prepares TMPDIR before installing the toolchain. Adopt
        # only that exact, dedicated root with its single tmp directory; never
        # adopt arbitrary pre-existing builds.
        if self.root.exists() and any(p.name != "tmp" or not p.is_dir() or p.is_symlink()
                                      for p in self.root.iterdir()):
            raise RuntimeError("refusing an existing unowned scratch directory")
        self.state = {"version": 1, "scratch": str(self.root), "out": str(out),
                      "repo": str(Path.cwd().resolve()), "worktrees": [], "groups": {},
                      "controller": [os.getpid(), identity(os.getpid())]}
        # Journal intent before any private worktree or child is created.
        self.persist()
        self.root.mkdir(mode=0o700, exist_ok=True)
        (self.root / "tmp").mkdir(exist_ok=True)

    def persist(self):
        save(self.state_path, self.state)

    def add_tree(self, path, sha):
        self.state["worktrees"].append(str(path))
        self.persist()
        run(GIT + ["worktree", "add", "--detach", str(path), sha])

    def environment(self):
        env = os.environ.copy()
        env.update(CARGO_TARGET_DIR=str(build_dir() / "target"), TMPDIR=str(self.root / "tmp"))
        env.pop("RUSTC_WRAPPER", None)
        env.pop("RUSTC_WORKSPACE_WRAPPER", None)
        env.pop("DYLD_INSERT_LIBRARIES", None)
        env.pop("LD_PRELOAD", None)
        return env

    def launch(self, args, **kwargs):
        read_fd, write_fd = os.pipe()
        process = None
        try:
            env = dict(kwargs.pop("env", None) or os.environ)
            inject = {key: env.pop(key) for key in ("DYLD_INSERT_LIBRARIES", "LD_PRELOAD") if key in env}
            process = subprocess.Popen([sys.executable, "-c", LAUNCH, str(read_fd), json.dumps(inject),
                                        *map(str, args)], env=env, pass_fds=(read_fd,),
                                       start_new_session=True, **kwargs)
            born = identity(process.pid)
            if born is None or born[0] != str(process.pid):
                raise RuntimeError("cannot establish private subprocess group identity")
            self.state["groups"][str(process.pid)] = born
            self.persist()
            os.write(write_fd, b"1")
            return process
        except BaseException:
            if process is not None:
                process.kill()
                process.wait()
            raise
        finally:
            os.close(read_fd)
            os.close(write_fd)

    def forget(self, process):
        self.state["groups"].pop(str(process.pid), None)
        self.persist()


def stop(process):
    # The group was created by this invocation, and its leader has not been
    # reaped; its PID cannot have been reused. Never signal other sessions.
    try:
        os.killpg(process.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    process.wait()


def run(args, *, cwd=None, env=None, timeout=600, log=None):
    output = open(log, "a") if log else None
    if output:
        output.write(json.dumps({"command": list(map(str, args)), "cwd": str(cwd)}) + "\n")
        output.flush()
    process = None
    try:
        kwargs = dict(cwd=cwd, env=env, stdout=output or subprocess.PIPE,
                      stderr=subprocess.STDOUT if output else None, text=True)
        process = RUNTIME.launch(args, **kwargs)
        try:
            stdout, _ = process.communicate(timeout=timeout)
        except BaseException:
            stop(process)
            raise
        if process.returncode:
            raise subprocess.CalledProcessError(process.returncode, args)
        return stdout.strip() if stdout is not None else ""
    finally:
        if process is not None:
            RUNTIME.forget(process)
        if output:
            output.close()


def cleanup(out):
    state_path = out / "cleanup-state.json"
    runner = Path(os.environ["RUNNER_TEMP"]).resolve()
    expected = Path(os.environ.get("W111_SCRATCH", runner / "w111-native-health-work")).resolve()
    if (expected.parent != runner or expected.name != "w111-native-health-work"
            or out == expected or expected in out.parents):
        raise RuntimeError("invalid cleanup scratch/output paths")

    def manifest():
        state = json.loads(state_path.read_text())
        if state["version"] != 1 or state["out"] != str(out) or Path(state["scratch"]) != expected:
            raise RuntimeError("invalid cleanup ownership manifest")
        return state

    if state_path.exists():
        # Stop it first, so it cannot start more work or delete under us.
        stop_controller(*manifest()["controller"])
    if not state_path.exists():
        # Toolchain setup can be terminated before the first proof mode starts.
        # Only the workflow's prepared tmp directory is adoptable without a
        # journal; never remove an unexplained build or linked worktree.
        if expected.exists():
            if any(p.name != "tmp" or not p.is_dir() or p.is_symlink() for p in expected.iterdir()):
                raise RuntimeError("unowned scratch without cleanup manifest")
            shutil.rmtree(expected)
        save(out / "cleanup.json", {"owned_scratch_removed": True, "worktrees_removed": []})
        return
    state = manifest()
    root = expected
    for pid, born in state["groups"].items():
        # A stale lease must never kill a PID that another session now owns.
        if identity(int(pid)) == born and born[0] == pid:
            try:
                os.killpg(int(pid), signal.SIGKILL)
            except ProcessLookupError:
                pass
    socket = root / "s"
    if socket.exists():
        subprocess.run(["tmux", "-S", str(socket), "kill-server"],
                       capture_output=True, timeout=10, check=False)
    registered = set()
    if state["worktrees"]:
        listing = subprocess.check_output(GIT + ["worktree", "list", "--porcelain"],
                                         cwd=state["repo"], text=True, timeout=30)
        registered = {line.removeprefix("worktree ") for line in listing.splitlines()
                      if line.startswith("worktree ")}
    for tree in state["worktrees"]:
        if Path(tree).parent != root:
            raise RuntimeError("worktree outside owned scratch")
        if tree in registered:
            subprocess.run(GIT + ["worktree", "remove", "--force", "--force", tree],
                           cwd=state["repo"], check=True, timeout=30)
    if root.exists():
        # The validated journal stays outside this tree until deletion succeeds.
        # A retry must not depend on a marker already removed by rmtree.
        shutil.rmtree(root)
    state_path.unlink()
    save(out / "cleanup.json", {"owned_scratch_removed": True, "worktrees_removed": state["worktrees"]})


def require_native_ci():
    if (platform.system() != "Darwin" or os.environ.get("GITHUB_ACTIONS") != "true"
            or os.environ.get("RUNNER_ENVIRONMENT") != "github-hosted"):
        raise RuntimeError("native runtime proof requires GitHub-hosted macOS CI")


# Both tests live in aoe-core; the root crate's lib tests are not needed.
NATIVE_TESTS = ["cargo", "nextest", "run", "--locked", "-p", "aoe-core", "--features", "vendored",
                "--lib", "--no-tests=fail"]
KERNEL_TEST = "test(the_sampler_reads_the_kernel_in_its_own_units)"
ROSETTA = "x86_64-apple-darwin"
NOT_BUILT = 125
# The sampler needs only aoe-core; the root crate would double the build.
EXAMPLE = ["--locked", "-p", "aoe-core", "--features", "vendored", "--example", "w111_health"]


def write_example(tree):
    example = tree / "aoe-core" / "examples" / "w111_health.rs"
    example.parent.mkdir(exist_ok=True)
    example.write_text(RUST)


def pinned_commits():
    shas = {name: os.environ[f"W111_{name.upper()}"] for name in ("base", "head")}
    for sha in shas.values():
        if not re.fullmatch(r"[0-9a-f]{40}", sha):
            raise ValueError("full SHA required")
        try:
            run(GIT + ["cat-file", "-e", sha + "^{commit}"])
        except subprocess.CalledProcessError:
            run(GIT + ["fetch", "--no-tags", "--depth=1", "origin", sha], timeout=120)
    return shas


def rosetta_available():
    try:
        # A first translation can be slow; a timeout must not pass as "unavailable".
        run(["/usr/bin/arch", "-x86_64", "/usr/bin/true"], timeout=120)
    except subprocess.CalledProcessError:
        return False
    return platform.machine() == "arm64"


def build(out):
    """Compile everything once; later modes only run what this produced."""
    require_native_ci()
    shas = pinned_commits()
    # Ends before the step limit, so this controller records what did build.
    deadline = time.monotonic() + 72 * 60
    record = {"commits": shas, "rosetta_available": rosetta_available(), "built": {}}
    save(out / "build.json", record)
    env = RUNTIME.environment()

    def attempt(name, *commands, cwd=None):
        try:
            for command in commands:
                run(command, cwd=cwd, env=env, timeout=max(1, deadline - time.monotonic()),
                    log=out / (name + "-build.log"))
            record["built"][name] = True
        except (subprocess.CalledProcessError, subprocess.TimeoutExpired):
            record["built"][name] = False
        save(out / "build.json", record)

    attempt("native", NATIVE_TESTS + ["--no-run"])
    for name, sha in shas.items():
        tree = RUNTIME.root / name
        RUNTIME.add_tree(tree, sha)
        write_example(tree)
        attempt(name, ["cargo", "build", *EXAMPLE, "--profile", "dev-release"], cwd=tree)
        if record["built"][name]:
            shutil.copy2(build_dir() / "target" / "dev-release" / "examples" / "w111_health",
                         build_dir() / (name + "-sampler"))
    if record["rosetta_available"]:
        attempt("rosetta", ["rustup", "target", "add", ROSETTA],
                NATIVE_TESTS + ["--target", ROSETTA, "--no-run"])
    return int(not all(record["built"].values()))


def native(out):
    require_native_ci()
    env = RUNTIME.environment()
    record = json.loads((out / "build.json").read_text())
    results = {"provenance": {"checkout": run(GIT + ["rev-parse", "HEAD"]),
                              "tree": run(GIT + ["rev-parse", "HEAD^{tree}"]),
                              "compiler": run(["rustc", "-Vv"]),
                              "machine": platform.uname()._asdict()}}

    def test(args, expression):
        try:
            run(NATIVE_TESTS + args + ["--no-capture", "-E", expression], env=env,
                timeout=240, log=out / "native-tests.log")
            return 0
        except subprocess.CalledProcessError as error:
            return error.returncode
        except subprocess.TimeoutExpired:
            return 124

    for name, expression in [("kernel", KERNEL_TEST), ("metrics", "test(process::metrics::)")]:
        results[name] = test([], expression) if record["built"].get("native") else NOT_BUILT
    results["rosetta"] = {"available": False, "tested": False,
                          "reason": "Rosetta unavailable or runner is not ARM64"}
    if record["rosetta_available"]:
        env["CARGO_TARGET_X86_64_APPLE_DARWIN_RUNNER"] = "/usr/bin/arch -x86_64"
        code = (test(["--target", ROSETTA], KERNEL_TEST)
                if record["built"].get("rosetta") else NOT_BUILT)
        results["rosetta"] = {"available": True, "tested": code == 0, "exit_code": code}
    save(out / "native-results.json", results)
    return int(any(results[name] != 0 for name in ("kernel", "metrics"))
               or results["rosetta"].get("exit_code", 0) != 0)


def parse_events(path):
    events = []
    for line in path.read_text().splitlines():
        fields = line.split("\t")
        if len(fields) != 7 or fields[0] != "v1" or fields[1] not in {"F", "S", "E", "X"}:
            raise ValueError(f"invalid observer record: {line!r}")
        _, kind, owner, phase, child, command, error = fields
        if not owner.isdecimal() or not child.isdecimal() or not error.isdecimal():
            raise ValueError("invalid observer IDs/errno")
        if int(owner) <= 0 or int(child) <= 0 or owner == child or not phase or not command:
            raise ValueError("invalid observer ownership/command")
        if (kind == "X") != (int(error) != 0):
            raise ValueError("invalid exec return evidence")
        events.append(dict(kind=kind, owner=int(owner), phase=phase, child=int(child),
                           command=command, error=int(error)))
    return events


def phase_evidence(events, owner, phase, *, allow_failed=False):
    rows = [e for e in events if e["phase"] == phase]
    if not rows or any(e["owner"] != owner for e in rows):
        raise AssertionError(f"missing/mismatched owner in phase {phase}")
    births = [e for e in rows if e["kind"] in {"F", "S"}]
    by_child = {e["child"]: e for e in births}
    if not births or len(by_child) != len(births):
        raise AssertionError(f"missing/duplicate child birth in {phase}")
    attempts = [e for e in rows if e["kind"] == "E"]
    failures = [e for e in rows if e["kind"] == "X"]
    if failures and not allow_failed:
        raise AssertionError(f"failed exec is not a successful command in {phase}")
    commands = []
    for child, birth in by_child.items():
        child_attempts = [e for e in attempts if e["child"] == child]
        if birth["kind"] == "F":
            if len(child_attempts) != 1 or birth["command"] != "-":
                raise AssertionError(f"fork lacks exactly one outer exec attempt in {phase}")
            commands.append(child_attempts[0]["command"])
        else:
            if child_attempts:
                raise AssertionError(f"spawn/fork exec double count in {phase}")
            commands.append(birth["command"])
    for event in attempts + failures:
        birth = by_child.get(event["child"])
        matching = [e for e in attempts if (e["child"], e["command"]) ==
                    (event["child"], event["command"])]
        if birth is None or birth["kind"] != "F" or len(matching) != 1:
            raise AssertionError(f"uncorrelated child exec event in {phase}")
    if len({(e["child"], e["command"]) for e in failures}) != len(failures):
        raise AssertionError("duplicate failed exec return")
    return {"fork_children": sum(e["kind"] == "F" for e in births),
            "spawn_children": sum(e["kind"] == "S" for e in births),
            "commands": commands, "child_ids": list(by_child),
            "exec_attempts": attempts, "failed_exec_returns": failures}


def validate_sentinels(events, ready):
    evidence = {}
    for phase, kind in [("sentinel-spawn", "S"), ("sentinel-fork", "F")]:
        row = phase_evidence(events, ready["pid"], phase)
        if (row["commands"] != ["/usr/bin/true"] or row["child_ids"] != [ready["sentinels"][phase]]
                or row["spawn_children"] != int(kind == "S")
                or row["fork_children"] != int(kind == "F")):
            raise AssertionError(f"observer {phase} sentinel failed")
        evidence[phase] = row
    return evidence


class Sampler:
    def __init__(self, binary, env, stderr):
        self.closed = False
        self.err = open(stderr, "a")
        self.proc = RUNTIME.launch([str(binary)], env=env, stdin=subprocess.PIPE,
                                   stdout=subprocess.PIPE, stderr=self.err, text=True, bufsize=1)
        self.selector = selectors.DefaultSelector()
        self.selector.register(self.proc.stdout, selectors.EVENT_READ)
        try:
            self.ready = json.loads(self.line())
            if self.ready.get("ready") is not True or self.ready.get("pid") != self.proc.pid:
                raise RuntimeError("benchmark did not become ready with matching PID")
        except BaseException:
            self.abort()
            raise

    def line(self):
        if not self.selector.select(timeout=30):
            raise TimeoutError("sampler response exceeded 30 seconds")
        line = self.proc.stdout.readline()
        if not line:
            raise RuntimeError(f"sampler exited: {self.proc.poll()}")
        return line.strip()

    def sample(self, phase):
        self.proc.stdin.write(phase + "\n")
        self.proc.stdin.flush()
        row = json.loads(self.line())
        if row["phase"] != phase or row["pid"] != self.proc.pid:
            raise AssertionError("sampler phase/PID mismatch")
        return row

    def abort(self):
        if self.closed:
            return
        self.closed = True
        stop(self.proc)
        self.selector.close()
        self.err.close()
        RUNTIME.forget(self.proc)

    def close(self):
        try:
            self.proc.stdin.close()
            self.proc.wait(timeout=10)
        except BaseException:
            self.abort()
            raise
        self.closed = True
        self.selector.close()
        self.err.close()
        RUNTIME.forget(self.proc)
        if self.proc.returncode:
            raise RuntimeError(f"sampler exit {self.proc.returncode}")


def build_observer(out):
    source = Path(__file__).with_name("ci-macos-launch-observer.c").resolve()
    shutil.copy2(source, out / source.name)
    library = out / ("launch-observer.dylib" if platform.system() == "Darwin" else "launch-observer.so")
    flags = ["-dynamiclib"] if platform.system() == "Darwin" else ["-shared", "-fPIC"]
    run(["cc", *flags, "-std=c11", "-Wall", "-Wextra", "-Werror", str(source), "-o", str(library)]
        + ([] if platform.system() == "Darwin" else ["-ldl"]))
    return library


def benchmark(out):
    require_native_ci()
    shas = pinned_commits()
    record = json.loads((out / "build.json").read_text())
    if record["commits"] != shas or not all(record["built"].get(name) for name in shas):
        raise RuntimeError("samplers for these commits were not built")
    binaries = {name: build_dir() / (name + "-sampler") for name in shas}
    provenance = {"commits": shas, "trees": {k: run(GIT + ["rev-parse", v + "^{tree}"])
                  for k, v in shas.items()}, "compiler": run(["rustc", "-Vv"]),
                  "runner": {k: os.environ.get(k) for k in ("RUNNER_NAME", "RUNNER_OS", "RUNNER_ARCH",
                       "GITHUB_RUN_ID", "GITHUB_RUN_ATTEMPT")}, "uname": platform.uname()._asdict(),
                  "profile": "dev-release", "warmups": 5, "pairs": 100,
                  "observer": {"protocol": "v1 kind owner phase child path errno (tab-separated)",
                      "kinds": {"F": "successful fork birth", "S": "successful posix_spawn/p birth",
                                "E": "outer exec entry attempt", "X": "failed outer exec return with errno"},
                      "births": "successful fork parent returns and successful posix_spawn/p returns, correlated by child PID",
                      "exec": "outer execv/execvp/execve entry attempts and failed returns; NOT successful image transitions",
                      "limits": ["userspace interposition, not kernel syscall tracing; direct/hidden libc entry points may evade it",
                          "serialized sample requests; bounded paths/phases; no vfork observer",
                          "only direct children of the sampler, not commands launched inside tmux or descendants",
                          "missing fork exec evidence or either startup sentinel rejects the run; Darwin coverage needs real CI"]},
                  "timing": "uninstrumented, paired alternating order; only MetricsSampler::sample timed",
                  "invalidates": "earlier spawn-only counts/zero-child claims are not evidence"}
    save(out / "provenance.json", provenance)
    (out / "w111_health.rs").write_text(RUST)
    (out / "samples.jsonl").write_text("")
    (out / "summary.json").unlink(missing_ok=True)
    scratch = RUNTIME.root
    socket = scratch / "s"
    if len(os.fsencode(socket)) >= 104:
        raise RuntimeError("RUNNER_TEMP socket path exceeds macOS sockaddr_un bound")
    env = RUNTIME.environment()
    env.update(HOME=str(scratch / "home"), XDG_CONFIG_HOME=str(scratch / "config"),
               XDG_DATA_HOME=str(scratch / "data"), AOE_TMUX_SOCKET=str(socket))
    for key in ("HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME"):
        Path(env[key]).mkdir()
    env.pop("TMUX", None)
    samplers = []
    try:
        names = run([str(binaries["head"]), "names"], env=env).splitlines()
        assert len(names) == 20 and len(set(names)) == 20
        assert names == run([str(binaries["base"]), "names"], env=env).splitlines()
        for name in names:
            run(["tmux", "-S", str(socket), "-f", "/dev/null", "new-session", "-d", "-s", name,
                 "/bin/sh -c 'sleep 900 & child=$!; trap \"kill $child 2>/dev/null || true\" EXIT HUP TERM; wait'"],
                env=env, timeout=10)
        save(out / "fixture.json", {"names": names, "panes": run(["tmux", "-S", str(socket),
             "list-panes", "-a", "-F", "#{session_name}\t#{pane_pid}\t#{pane_current_command}"], env=env)})
        library = build_observer(out)
        raw, summaries, ready = [], {}, {}
        for mode, count in [("timing", 100), ("counts", 100)]:
            active = {}
            for name, binary in binaries.items():
                process_env = env.copy()
                if mode == "counts":
                    event_log = out / (name + "-launches.tsv")
                    event_log.write_text("")
                    process_env.update(DYLD_INSERT_LIBRARIES=str(library), W111_LOG=str(event_log))
                sampler = Sampler(binary, process_env, out / (name + "-stderr.log"))
                samplers.append(sampler)
                active[name] = sampler
                if mode == "counts":
                    ready[name] = sampler.ready
                    # Gate sampling on BOTH observer paths; a zero-count fork
                    # path must fail here, not produce misleading measurements.
                    validate_sentinels(parse_events(out / (name + "-launches.tsv")), sampler.ready)
            for i in range(5 + count):
                phase = f"warm-{i}" if i < 5 else f"sample-{i - 5}"
                order = ("base", "head") if i % 2 == 0 else ("head", "base")
                for name in order:
                    row = active[name].sample(phase)
                    row.update(variant=name, mode=mode, order=list(order))
                    raw.append(row)
                    with (out / "samples.jsonl").open("a") as log:
                        log.write(json.dumps(row) + "\n")
            for sampler in active.values():
                sampler.close()
                samplers.remove(sampler)
        for name in binaries:
            times = sorted(r["ms"] for r in raw if r["variant"] == name and r["mode"] == "timing"
                           and r["phase"].startswith("sample-"))
            events = parse_events(out / (name + "-launches.tsv"))
            expected = {"sentinel-spawn", "sentinel-fork"} | {f"warm-{i}" for i in range(5)} | {f"sample-{i}" for i in range(100)}
            if {e["phase"] for e in events} != expected:
                raise AssertionError("missing/unexpected observer phases")
            counts = {phase: phase_evidence(events, ready[name]["pid"], phase)
                      for phase in sorted(expected - {"sentinel-spawn", "sentinel-fork"})}
            for phase, evidence in counts.items():
                commands = [Path(c).name for c in evidence["commands"]]
                if name == "base":
                    assert collections.Counter(commands) == {"sysctl": 4, "vm_stat": 1, "ps": 2, "tmux": 1}, "baseline observer incomplete"
                else:
                    assert commands == ["tmux"], "candidate must sample its live tmux fixture exactly once"
            summaries[name] = {"p50_ms": times[math.ceil(len(times) * .5) - 1],
                               "p99_ms": times[math.ceil(len(times) * .99) - 1],
                               "launches_by_phase": counts,
                               "command_totals": dict(collections.Counter(c for phase, ev in counts.items()
                                   if phase.startswith("sample-") for c in ev["commands"])),
                               "child_totals": {kind: sum(ev[kind] for phase, ev in counts.items()
                                   if phase.startswith("sample-")) for kind in ("fork_children", "spawn_children")},
                               "sentinels": validate_sentinels(events, ready[name]), "ready": ready[name]}
        save(out / "summary.json", summaries)
        assert summaries["head"]["p50_ms"] < summaries["base"]["p50_ms"], "sampler p50 did not improve"
    finally:
        for sampler in samplers:
            sampler.abort()


def api_check(out):
    # aoe-builder syncs source but not .git. A private example/manifests with
    # read-only source links avoids mutating that checkout, even under SIGKILL.
    # The actual native benchmark always uses detached, hook-isolated worktrees.
    source = Path.cwd().resolve()
    tree = RUNTIME.root / "api"
    core = tree / "aoe-core"
    core.mkdir(parents=True)

    def mirror(entries, target):
        for entry in entries:
            if (entry.name in {".git", "target", "examples", "aoe-core"} or entry == out
                    or entry == RUNTIME.root or entry in RUNTIME.root.parents):
                continue
            if entry.name in {"Cargo.toml", "Cargo.lock"}:
                shutil.copy2(entry, target / entry.name)
            else:
                (target / entry.name).symlink_to(entry, target_is_directory=entry.is_dir())

    mirror(source.iterdir(), tree)
    mirror((source / "aoe-core").iterdir(), core)
    write_example(tree)
    run(["cargo", "check", *EXAMPLE], cwd=tree, env=RUNTIME.environment(), timeout=600,
        log=out / "api-check.log")
    return 0


# This deliberately small driver tests the portable mechanics, NOT Darwin's
# dyld interception or Rust's platform-dependent launch selection.
DRIVER = r'''
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <spawn.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/wait.h>
#include <unistd.h>
extern char **environ;
static void wait_ok(pid_t pid, int expected) {
    int status;
    if (waitpid(pid, &status, 0) != pid || !WIFEXITED(status) || WEXITSTATUS(status) != expected) exit(3);
}
int main(void) {
    char owner[32]; snprintf(owner, sizeof(owner), "%ld", (long)getpid());
    setenv("W111_PID", owner, 1);
    char *args[] = {"/usr/bin/true", NULL};
    pid_t pid, spawned, forked;
    setenv("W111_PHASE", "sentinel-spawn", 1);
    if (posix_spawnp(&spawned, args[0], NULL, NULL, args, environ)) return 4;
    wait_ok(spawned, 0);
    setenv("W111_PHASE", "sentinel-fork", 1);
    forked = fork();
    if (forked < 0) return 5;
    if (!forked) {
        /* Match production's mark-not-close FD contract. */
        for (int fd = 3; fd < 1024; ++fd) {
            int flags = fcntl(fd, F_GETFD);
            if (flags >= 0 && fcntl(fd, F_SETFD, flags | FD_CLOEXEC)) _exit(7);
        }
        execvp(args[0], args); _exit(8);
    }
    wait_ok(forked, 0);
    setenv("W111_PHASE", "failed", 1);
    pid = fork();
    if (pid < 0) return 9;
    if (!pid) {
        args[0] = "/w111/missing-command";
        execvp(args[0], args);
        _exit(errno == ENOENT ? 0 : 10);
    }
    wait_ok(pid, 0);
    printf("{\"ready\":true,\"pid\":%ld,\"sentinels\":{\"sentinel-spawn\":%ld,\"sentinel-fork\":%ld}}\n",
           (long)getpid(), (long)spawned, (long)forked);
    return 0;
}
'''


def observer_check(out):
    if platform.system() != "Linux":
        raise RuntimeError("observer-check is the portable Linux probe; Darwin remains CI-only")
    library = build_observer(out)
    source = RUNTIME.root / "observer-driver.c"
    source.write_text(DRIVER)
    driver = RUNTIME.root / "observer-driver"
    run(["cc", "-std=c11", "-Wall", "-Wextra", "-Werror", str(source), "-o", str(driver)])
    event_log = out / "probe-launches.tsv"
    event_log.write_text("")
    env = RUNTIME.environment()
    env.update(LD_PRELOAD=str(library), W111_LOG=str(event_log))
    ready = json.loads(run([str(driver)], env=env, timeout=10))
    events = parse_events(event_log)
    validate_sentinels(events, ready)
    # Force exported delegation too, rather than assuming this libc happens
    # to implement spawnp->spawn and execvp->execve through public symbols.
    delegate_source = RUNTIME.root / "delegate.c"
    delegate_source.write_text(r'''
#define _GNU_SOURCE
#include <spawn.h>
#include <unistd.h>
extern char **environ;
int execvp(const char *path, char *const argv[]) { return execve(path, argv, environ); }
int posix_spawnp(pid_t *pid, const char *path, const posix_spawn_file_actions_t *fa,
                const posix_spawnattr_t *attr, char *const argv[], char *const envp[]) {
    return posix_spawn(pid, path, fa, attr, argv, envp);
}
''')
    delegate = RUNTIME.root / "delegate.so"
    run(["cc", "-shared", "-fPIC", "-std=c11", "-Wall", "-Wextra", "-Werror",
         str(delegate_source), "-o", str(delegate)])
    nested_log = out / "nested-launches.tsv"
    nested_log.write_text("")
    nested_env = dict(env, LD_PRELOAD=f"{library}:{delegate}", W111_LOG=str(nested_log))
    nested_ready = json.loads(run([str(driver)], env=nested_env, timeout=10))
    nested_events = parse_events(nested_log)
    validate_sentinels(nested_events, nested_ready)
    nested_failed = phase_evidence(nested_events, nested_ready["pid"], "failed", allow_failed=True)
    assert len(nested_failed["exec_attempts"]) == len(nested_failed["failed_exec_returns"]) == 1
    failed = phase_evidence(events, ready["pid"], "failed", allow_failed=True)
    assert len(failed["exec_attempts"]) == len(failed["failed_exec_returns"]) == 1
    assert failed["failed_exec_returns"][0]["error"] == 2

    class RejectionTests(unittest.TestCase):
        def test_failed_exec_rejected(self):
            with self.assertRaises(AssertionError):
                phase_evidence(events, ready["pid"], "failed")

        def test_missing_exec_rejected(self):
            without_exec = [e for e in events if not (e["phase"] == "sentinel-fork" and e["kind"] == "E")]
            with self.assertRaises(AssertionError):
                validate_sentinels(without_exec, ready)

        def test_missing_birth_rejected(self):
            with self.assertRaises(AssertionError):
                validate_sentinels([e for e in events if e["kind"] != "S"], ready)

        def test_double_count_rejected(self):
            birth = next(e for e in events if e["kind"] == "S")
            with self.assertRaises(AssertionError):
                validate_sentinels(events + [dict(birth)], ready)
            attempt = next(e for e in events if e["kind"] == "E")
            with self.assertRaises(AssertionError):
                validate_sentinels(events + [dict(attempt)], ready)

        def test_sentinel_pid_rejected(self):
            bad = dict(ready, sentinels={"sentinel-spawn": 1, "sentinel-fork": 1})
            with self.assertRaises(AssertionError):
                validate_sentinels(events, bad)

        def test_owner_phase_rejected(self):
            with self.assertRaises(AssertionError):
                phase_evidence(events, ready["pid"] + 1, "sentinel-fork")
            with self.assertRaises(AssertionError):
                phase_evidence(events, ready["pid"], "missing")

    result = unittest.TextTestRunner(verbosity=2).run(unittest.defaultTestLoader.loadTestsFromTestCase(RejectionTests))
    if not result.wasSuccessful():
        raise AssertionError("observer rejection checks failed")
    # Hostile hooks live ONLY in a new private fixture repository. No shared
    # git config or hook is changed, and all git invocations are hook-isolated.
    fixture = RUNTIME.root / "hook-fixture"
    fixture.mkdir()
    run(GIT + ["init", str(fixture)])
    (fixture / "payload").write_text("proof\n")
    run(GIT + ["add", "payload"], cwd=fixture)
    run(GIT + ["-c", "user.name=Proof", "-c", "user.email=proof@example.invalid", "commit", "-m", "fixture"], cwd=fixture)
    marker = RUNTIME.root / "host-hook-ran"
    hook = fixture / ".git" / "hooks" / "post-checkout"
    hook.write_text(f"#!/bin/sh\ntouch '{marker}'\nexit 99\n")
    hook.chmod(0o700)
    tree = RUNTIME.root / "hook-tree"
    run(GIT + ["worktree", "add", "--detach", str(tree), "HEAD"], cwd=fixture)
    run(GIT + ["worktree", "remove", "--force", str(tree)], cwd=fixture)
    assert not marker.exists(), "post-checkout hook escaped invocation isolation"
    save(out / "observer-check.json", {"linux_probe": "passed", "rejection_tests": result.testsRun,
         "hostile_hook_marker_absent": True, "ready": ready, "events": events,
         "forced_exported_delegation": {"ready": nested_ready, "events": nested_events},
         "limitations": "Linux LD_PRELOAD mechanics only; Darwin dyld and Rust callback sentinels pending macOS CI"})
    return 0


def terminated(signum, _frame):
    raise InterruptedError(f"terminated by signal {signum}")


def main():
    global RUNTIME
    parser = argparse.ArgumentParser()
    parser.add_argument("mode", choices=["build", "native", "bench", "api-check", "observer-check", "cleanup"])
    parser.add_argument("--out", type=Path, default=Path("w111-proof"))
    args = parser.parse_args()
    args.out = args.out.resolve()
    args.out.mkdir(parents=True, exist_ok=True)
    if args.mode == "cleanup":
        cleanup(args.out)
        if build_dir().exists():
            shutil.rmtree(build_dir())
        return 0
    for signum in (signal.SIGTERM, signal.SIGINT):
        signal.signal(signum, terminated)
    code = 1
    try:
        RUNTIME = Workspace(args.out)
        code = {"build": build, "native": native, "bench": benchmark, "api-check": api_check,
                "observer-check": observer_check}[args.mode](args.out) or 0
    except BaseException as error:
        save(args.out / (args.mode + "-error.json"), {"error": repr(error)})
        raise
    finally:
        for signum in (signal.SIGTERM, signal.SIGINT):
            signal.signal(signum, signal.SIG_IGN)
        # Failure/termination or failed cleanup is never represented as a
        # successful proof. The workflow's always() cleanup can retry a journal
        # left by SIGKILL, disk failure, or a bounded cleanup command timeout.
        try:
            if RUNTIME is not None:
                cleanup(args.out)
        except BaseException as error:
            code = 1
            save(args.out / "cleanup-error.json", {"error": repr(error)})
            raise
        finally:
            save(args.out / (args.mode + "-exit.json"), {"exit_code": code})
    return code


if __name__ == "__main__":
    raise SystemExit(main())
