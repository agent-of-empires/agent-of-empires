#!/usr/bin/env python3
"""Temporary #5801 proof. Runs only on the dedicated macOS CI step."""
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
import tempfile

RUST = r'''
use aoe_core::{process::metrics::MetricsSampler, session::{Instance, Status}, tmux::Session};
use std::{io::{self, BufRead, Write}, time::Instant};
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
    std::env::set_var("W111_PHASE", "sentinel");
    assert!(std::process::Command::new("/usr/bin/true").status().unwrap().success());
    let mut sampler = MetricsSampler::default();
    println!("ready"); io::stdout().flush().unwrap();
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
        println!("{}", serde_json::json!({"phase":phase,"ms":ms,"agents":sample.agents.len(),
            "procs":sample.counts.procs,"row_procs":sample.agents.iter().map(|m| (&m.id,m.procs)).collect::<Vec<_>>()}));
        io::stdout().flush().unwrap();
    }
}
'''

# Interpose both entry points; TLS prevents a libc spawnp -> spawn delegation
# from counting twice. Only successful calls from the benchmark PID are logged.
INTERPOSER = r'''
#include <spawn.h>
#include <unistd.h>
#include <stdlib.h>
#include <stdio.h>
#include <fcntl.h>
#include <errno.h>
static _Thread_local int depth;
static void record(const char *path) {
    const char *pid = getenv("W111_PID"), *log = getenv("W111_LOG");
    const char *phase = getenv("W111_PHASE");
    if (!pid || !log || !phase || (pid_t)strtol(pid, NULL, 10) != getpid()) return;
    char line[4096];
    int n = snprintf(line, sizeof(line), "%d\t%s\t%s\n", getpid(), phase, path);
    if (n <= 0 || n >= (int)sizeof(line)) _exit(91);
    int fd = open(log, O_WRONLY | O_APPEND | O_CREAT, 0600);
    if (fd < 0 || write(fd, line, n) != n) _exit(92);
    close(fd);
}
static int observed_spawn(pid_t *pid, const char *path,
 const posix_spawn_file_actions_t *fa, const posix_spawnattr_t *attr,
 char *const argv[], char *const envp[]) {
    int outer = depth++ == 0;
    int rc = posix_spawn(pid, path, fa, attr, argv, envp);
    int saved = errno;
    --depth;
    if (outer && rc == 0) record(path);
    errno = saved;
    return rc;
}
static int observed_spawnp(pid_t *pid, const char *path,
 const posix_spawn_file_actions_t *fa, const posix_spawnattr_t *attr,
 char *const argv[], char *const envp[]) {
    int outer = depth++ == 0;
    int rc = posix_spawnp(pid, path, fa, attr, argv, envp);
    int saved = errno;
    --depth;
    if (outer && rc == 0) record(path);
    errno = saved;
    return rc;
}
#define INTERPOSE(new, old) \
 __attribute__((used)) static struct { const void *replacement; const void *original; } \
 pair_##old __attribute__((section("__DATA,__interpose"))) = { (const void *)&new, (const void *)&old };
INTERPOSE(observed_spawn, posix_spawn)
INTERPOSE(observed_spawnp, posix_spawnp)
'''


def run(args, *, cwd=None, env=None, timeout=600, log=None):
    if log is None:
        return subprocess.check_output(args, cwd=cwd, env=env, timeout=timeout, text=True).strip()
    with open(log, "a") as output:
        output.write(json.dumps({"command": args, "cwd": str(cwd)}) + "\n")
        output.flush()
        process = subprocess.Popen(args, cwd=cwd, env=env, stdout=output,
                                   stderr=subprocess.STDOUT, start_new_session=True)
        try:
            code = process.wait(timeout=timeout)
        except BaseException:
            os.killpg(process.pid, signal.SIGKILL)
            process.wait()
            raise
    if code:
        raise subprocess.CalledProcessError(code, args)


def save(path, data):
    path.write_text(json.dumps(data, indent=2) + "\n")


def native(out):
    results = {"provenance": {"checkout": run(["git", "rev-parse", "HEAD"]),
                              "tree": run(["git", "rev-parse", "HEAD^{tree}"]),
                              "compiler": run(["rustc", "-Vv"]),
                              "machine": platform.uname()._asdict()}}
    for name, term in [("kernel", "the_sampler_reads_the_kernel_in_its_own_units"),
                       ("metrics", "process::metrics::")]:
        try:
            run(["cargo", "nextest", "run", "--workspace", "--lib", "--no-tests=fail",
                 "--no-capture", "-E", f"test({term})"],
                timeout=600, log=out / "native-tests.log")
            results[name] = 0
        except subprocess.CalledProcessError as error:
            results[name] = error.returncode
        except subprocess.TimeoutExpired:
            results[name] = 124
    probe = subprocess.run(["/usr/bin/arch", "-x86_64", "/usr/bin/true"],
                           capture_output=True, timeout=10)
    translated = platform.machine() == "arm64" and probe.returncode == 0
    results["rosetta"] = {"available": translated, "tested": False,
                          "reason": "Rosetta unavailable or runner is not ARM64"}
    if translated:
        target = "x86_64-apple-darwin"
        # Cross-target artifacts never touch the job's persistent target/cache.
        with tempfile.TemporaryDirectory(prefix="w111-rosetta-") as temp:
            env = os.environ.copy()
            env["CARGO_TARGET_DIR"] = temp
            env.pop("RUSTC_WRAPPER", None)
            env.pop("RUSTC_WORKSPACE_WRAPPER", None)
            env["CARGO_TARGET_X86_64_APPLE_DARWIN_RUNNER"] = "/usr/bin/arch -x86_64"
            try:
                run(["rustup", "target", "add", target], timeout=180, log=out / "native-tests.log")
                run(["cargo", "nextest", "run", "--locked", "--workspace", "--lib",
                     "--target", target, "--no-tests=fail", "--no-capture", "-E",
                     "test(the_sampler_reads_the_kernel_in_its_own_units)"],
                    env=env, timeout=1500, log=out / "native-tests.log")
                results["rosetta"] = {"available": True, "tested": True, "exit_code": 0}
            except subprocess.CalledProcessError as error:
                results["rosetta"] = {"available": True, "tested": False, "exit_code": error.returncode}
            except subprocess.TimeoutExpired:
                results["rosetta"] = {"available": True, "tested": False, "exit_code": 124}
    save(out / "native-results.json", results)
    return int(any(results[name] != 0 for name in ("kernel", "metrics"))
               or results["rosetta"].get("exit_code", 0) != 0)


class Sampler:
    def __init__(self, binary, env, stderr):
        self.err = open(stderr, "a")
        self.proc = subprocess.Popen([str(binary)], env=env, stdin=subprocess.PIPE,
                                     stdout=subprocess.PIPE, stderr=self.err, text=True, bufsize=1)
        self.selector = selectors.DefaultSelector()
        self.selector.register(self.proc.stdout, selectors.EVENT_READ)
        try:
            if self.line() != "ready":
                raise RuntimeError("benchmark did not become ready")
        except BaseException:
            self.proc.kill()
            self.proc.wait()
            self.selector.close()
            self.err.close()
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
        return json.loads(self.line())

    def close(self):
        self.proc.stdin.close()
        try:
            self.proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait()
        self.selector.close()
        self.err.close()
        if self.proc.returncode:
            raise RuntimeError(f"sampler exit {self.proc.returncode}")


def benchmark(out):
    if platform.system() != "Darwin":
        raise RuntimeError("native benchmark requires macOS")
    shas = {name: os.environ[f"W111_{name.upper()}"] for name in ("base", "head")}
    for sha in shas.values():
        if not re.fullmatch(r"[0-9a-f]{40}", sha):
            raise ValueError("full SHA required")
        try:
            run(["git", "cat-file", "-e", sha + "^{commit}"])
        except subprocess.CalledProcessError:
            run(["git", "fetch", "--no-tags", "origin", sha], timeout=120)
    provenance = {"commits": shas, "trees": {k: run(["git", "rev-parse", v + "^{tree}"])
                  for k, v in shas.items()}, "compiler": run(["rustc", "-Vv"]),
                  "runner": {k: os.environ.get(k) for k in ("RUNNER_NAME", "RUNNER_OS", "RUNNER_ARCH",
                       "GITHUB_RUN_ID", "GITHUB_RUN_ATTEMPT")}, "uname": platform.uname()._asdict(),
                  "profile": "dev-release", "warmups": 5, "pairs": 100,
                  "observer": "successful posix_spawn/posix_spawnp command count, NOT kernel fork syscall tracing",
                  "timing": "uninstrumented, paired alternating order; only MetricsSampler::sample timed"}
    save(out / "provenance.json", provenance)
    (out / "w111_health.rs").write_text(RUST)
    # Short private socket path, independent of runner TMPDIR and user tmux.
    scratch = Path(tempfile.mkdtemp(prefix="w111-", dir="/tmp"))
    socket = scratch / "s"
    worktrees = []
    samplers = []
    env = os.environ.copy()
    env.update(HOME=str(scratch / "home"), XDG_CONFIG_HOME=str(scratch / "config"),
               XDG_DATA_HOME=str(scratch / "data"), AOE_TMUX_SOCKET=str(socket))
    for key in ("HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME"):
        Path(env[key]).mkdir()
    env.pop("TMUX", None)
    env.pop("DYLD_INSERT_LIBRARIES", None)
    binaries = {}
    try:
        for name, sha in shas.items():
            tree = scratch / name
            run(["git", "worktree", "add", "--detach", str(tree), sha])
            worktrees.append(tree)
            example = tree / "examples" / "w111_health.rs"
            example.parent.mkdir(exist_ok=True)
            example.write_text(RUST)
            build_env = os.environ.copy()
            build_env["CARGO_TARGET_DIR"] = str(scratch / "target")
            # Never write runner-wide compiler caches or persistent targets.
            build_env.pop("RUSTC_WRAPPER", None)
            build_env.pop("RUSTC_WORKSPACE_WRAPPER", None)
            run(["cargo", "build", "--locked", "-p", "agent-of-empires", "--profile", "dev-release",
                 "--example", "w111_health"], cwd=tree, env=build_env, timeout=1500,
                log=out / (name + "-build.log"))
            binaries[name] = scratch / (name + "-sampler")
            shutil.copy2(Path(build_env["CARGO_TARGET_DIR"]) / "dev-release" / "examples" / "w111_health",
                         binaries[name])
        names = run([str(binaries["head"]), "names"], env=env).splitlines()
        assert len(names) == 20 and len(set(names)) == 20
        assert names == run([str(binaries["base"]), "names"], env=env).splitlines()
        for name in names:
            run(["tmux", "-S", str(socket), "-f", "/dev/null", "new-session", "-d", "-s", name,
                 "/bin/sh -c 'sleep 900 & child=$!; trap \"kill $child 2>/dev/null || true\" EXIT HUP TERM; wait'"],
                env=env, timeout=10)
        save(out / "fixture.json", {"names": names, "panes": run(["tmux", "-S", str(socket),
             "list-panes", "-a", "-F", "#{session_name}\t#{pane_pid}\t#{pane_current_command}"], env=env)})
        cfile = out / "spawn-observer.c"
        cfile.write_text(INTERPOSER)
        dylib = out / "spawn-observer.dylib"
        run(["clang", "-dynamiclib", "-Wall", "-Wextra", "-Werror", str(cfile), "-o", str(dylib)])
        raw = []
        summaries = {}
        for mode, count in [("timing", 100), ("counts", 100)]:
            active = {}
            for name, binary in binaries.items():
                process_env = env.copy()
                if mode == "counts":
                    process_env.update(DYLD_INSERT_LIBRARIES=str(dylib),
                                       W111_LOG=str(out / (name + "-spawns.tsv")))
                sampler = Sampler(binary, process_env, out / (name + "-stderr.log"))
                samplers.append(sampler)
                active[name] = sampler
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
            events = [line.split("\t") for line in (out / (name + "-spawns.tsv")).read_text().splitlines()]
            sentinel = [e for e in events if e[1] == "sentinel"]
            assert len(sentinel) == 1 and sentinel[0][2] == "/usr/bin/true", "observer sentinel failed"
            counts = {f"sample-{i}": [] for i in range(100)}
            for _, phase, command in events:
                if phase in counts:
                    counts[phase].append(command)
            summaries[name] = {"p50_ms": times[math.ceil(len(times) * .5) - 1],
                               "p99_ms": times[math.ceil(len(times) * .99) - 1],
                               "spawn_commands_by_sample": counts,
                               "command_totals": dict(collections.Counter(c for cs in counts.values() for c in cs)),
                               "sentinel": sentinel}
        save(out / "summary.json", summaries)
        for commands in summaries["base"]["spawn_commands_by_sample"].values():
            assert {"sysctl", "vm_stat", "ps"} <= {Path(c).name for c in commands}, "baseline observer incomplete"
        for commands in summaries["head"]["spawn_commands_by_sample"].values():
            assert len(commands) == 1 and Path(commands[0]).name == "tmux", "candidate must sample its live tmux fixture"
        assert summaries["head"]["p50_ms"] < summaries["base"]["p50_ms"], "sampler p50 did not improve"
    finally:
        for sampler in samplers:
            if sampler.proc.poll() is None:
                sampler.proc.kill()
                sampler.proc.wait()
            sampler.err.close()
        subprocess.run(["tmux", "-S", str(socket), "kill-server"], env=env, capture_output=True, timeout=10)
        for tree in worktrees:
            subprocess.run(["git", "worktree", "remove", "--force", str(tree)], check=True, timeout=30)
        shutil.rmtree(scratch)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("mode", choices=["native", "bench", "api-check"])
    parser.add_argument("--out", type=Path, default=Path("w111-proof"))
    args = parser.parse_args()
    if args.mode == "api-check":
        example = Path("examples/w111_health.rs")
        example.parent.mkdir(exist_ok=True)
        if example.exists():
            raise RuntimeError("refusing to overwrite an existing example")
        try:
            example.write_text(RUST)
            run(["cargo", "check", "--locked", "-p", "agent-of-empires", "--example", "w111_health"],
                timeout=600, log=Path("/tmp/w111-api-check.log"))
        finally:
            example.unlink()
        return 0
    args.out = args.out.resolve()
    args.out.mkdir(parents=True, exist_ok=True)
    try:
        code = native(args.out) if args.mode == "native" else (benchmark(args.out) or 0)
    except Exception as error:
        save(args.out / (args.mode + "-error.json"), {"error": repr(error)})
        raise
    finally:
        # Absence on termination is an explicit invalid run, never a success.
        save(args.out / (args.mode + "-exit.json"), {"exit_code": locals().get("code", 1)})
    return code


if __name__ == "__main__":
    raise SystemExit(main())
