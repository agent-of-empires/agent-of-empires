#!/usr/bin/env python3
"""Exercise the installers on packaged releases, with an isolated home and HTTP fixture."""

import argparse
import contextlib
import hashlib
import http.server
import json
import os
from pathlib import Path
import re
import shutil
import socket
import subprocess
import sys
import tarfile
import tempfile
import threading
import urllib.parse
import urllib.request

REPO = "agent-of-empires/agent-of-empires"


def run(*args, env=None):
    print("+", *map(str, args), flush=True)
    # A detached Daemon may inherit stdout; a file cannot keep communicate waiting.
    # A killed command may stop inside a multibyte character.
    with tempfile.TemporaryFile(mode="w+", errors="replace") as output, \
            tempfile.TemporaryFile(mode="w+", errors="replace") as diagnostics:
        try:
            result = subprocess.run(
                list(map(str, args)), env=env, stdin=subprocess.DEVNULL,
                stdout=output, stderr=diagnostics, text=True, timeout=90,
            )
        finally:
            output.seek(0)
            text = output.read()
            diagnostics.seek(0)
            for captured in (text, diagnostics.read()):
                print(re.sub(r"token=[^\s]+", "token=<redacted>", captured), end="", flush=True)
    result.check_returncode()
    return text.strip()


def release_version(release):
    return release["name"].split()[-1].removeprefix("v")


def stable_number(tag):
    return tuple(map(int, tag.removeprefix("v").split(".")))


def download_release(release, name, dest):
    """Use the sidecar GitHub publishes, not a locally generated checksum."""
    assets = {asset["name"]: asset["browser_download_url"] for asset in release["assets"]}
    dest.mkdir()
    for suffix in (".tar.gz", ".tar.gz.sha256"):
        url = assets[name + suffix]
        with urllib.request.urlopen(url, timeout=90) as response:
            with (dest / (name + suffix)).open("wb") as output:
                shutil.copyfileobj(response, output)
    archive = dest / (name + ".tar.gz")
    verify(archive)
    return archive


def verify(archive):
    expected = Path(str(archive) + ".sha256").read_text().split()[0]
    with archive.open("rb") as source:
        actual = hashlib.file_digest(source, "sha256").hexdigest()
    if expected != actual:
        raise RuntimeError(f"Checksum mismatch: {archive}")


@contextlib.contextmanager
def fixture(routes, *, release_discovery=True):
    unexpected = []

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            path = urllib.parse.urlsplit(self.path).path
            if not release_discovery and path.startswith("/repos/"):
                unexpected.append(path)
                self.send_error(404)
                return
            value = routes.get(path)
            if value is None:
                self.send_error(404)
                return
            self.send_response(200)
            if isinstance(value, Path):
                self.send_header("Content-Length", str(value.stat().st_size))
                self.end_headers()
                with value.open("rb") as source:
                    shutil.copyfileobj(source, self.wfile)
            else:
                # The shell installer reads GitHub's one-field-per-line JSON.
                body = json.dumps(value, indent=2).encode()
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

        def log_message(self, fmt, *args):
            print("http:", fmt % args, flush=True)

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever)
    thread.start()
    try:
        yield f"http://127.0.0.1:{server.server_port}"
    finally:
        server.shutdown()
        server.server_close()
        thread.join()
        if unexpected:
            raise RuntimeError(f"Pinned install looked up latest releases: {unexpected}")


def extract_binary(archive, name, target):
    with tarfile.open(archive, "r:gz") as tar:
        member = tar.getmember(name)
        if not member.isfile() or not member.mode & 0o111:
            raise RuntimeError(f"Missing executable {name} in {archive}")
        with tar.extractfile(member) as source, target.open("wb") as output:
            shutil.copyfileobj(source, output)
    target.chmod(0o755)


def check_version(binary, expected, env):
    actual = run(binary, "--version", env=env).split()[-1]
    if actual != expected:
        raise RuntimeError(f"Version {actual}, expected {expected}")


def snapshot(binary, env):
    # A replacement Daemon would hide a failure in the one we started.
    rows = json.loads(run(binary, "list", "--json", env=dict(env, AOE_NO_AUTOSTART="1")))
    return [(row["id"], row["title"], row["path"]) for row in rows]


def start(binary, env):
    with socket.socket() as reservation:
        reservation.bind(("127.0.0.1", 0))
        port = reservation.getsockname()[1]
    # --daemon waits for the owned child to be ready, including on older CLIs.
    run(binary, "serve", "--daemon", "--no-open",
        "--host", "127.0.0.1", "--port", port, env=env)
    run(binary, "serve", "--status", env=env)


def exercise(root, installer, previous, name, routes, channel, candidate, archive):
    curl = shutil.which("curl")
    if not curl:
        raise RuntimeError("curl is required")
    shim = root / "shim"
    shim.mkdir()
    # Only the installer uses this curl. Unknown URLs fail rather than reach GitHub.
    (shim / "curl").write_text(
        "#!/usr/bin/env python3\nimport os, subprocess, sys\n"
        "args = sys.argv[1:]\n"
        f"prefixes = ['https://api.github.com', 'https://github.com/{REPO}/releases/download']\n"
        "for i, arg in enumerate(args):\n"
        "    for prefix in prefixes:\n"
        "        if arg.startswith(prefix + '/'):\n"
        "            args[i] = os.environ['SMOKE_HTTP'] + arg[len(prefix):]\n"
        f"            sys.exit(subprocess.call([{curl!r}, *args]))\n"
        "sys.exit('unexpected curl URL')\n"
    )
    (shim / "curl").chmod(0o755)
    stable = routes[f"/repos/{REPO}/releases/latest"]
    cases = [("stable", [], stable, routes[f"/{stable['tag_name']}/{name}.tar.gz"])]
    if channel == "nightly":
        cases.append(("nightly", ["--channel", "nightly"], candidate, archive))
    cases.extend([
        ("exact", ["--version", candidate["tag_name"]], candidate, archive),
        ("update", ["--channel", "nightly"] if channel == "nightly" else [], candidate, archive),
    ])
    with fixture(routes) as base:
        for label, args, release, expected_archive in cases:
            expected = release_version(release)
            print(f"== upgrade path: {label}", flush=True)
            home = root / label
            home.mkdir()
            binary = home / ".local/bin/aoe"
            binary.parent.mkdir(parents=True)
            extract_binary(previous, name, binary)
            # No inherited remote Daemon, token, tmux server or config paths.
            env = dict(PATH=os.environ["PATH"], HOME=str(home), LANG="C.UTF-8",
                       XDG_CONFIG_HOME=str(home / ".config"),
                       XDG_DATA_HOME=str(home / ".local/share"),
                       XDG_CACHE_HOME=str(home / ".cache"),
                       XDG_RUNTIME_DIR=str(home), TMUX_TMPDIR=str(home),
                       AOE_TMUX_SOCKET=str(home / "t.sock"),
                       AOE_UPDATE_API_BASE=base, AOE_UPDATE_BASE_URL=base,
                       SMOKE_HTTP=base)
            config = home / ".config/agent-of-empires/config.toml"
            config.parent.mkdir(parents=True)
            config.write_text('[session.custom_agents]\nsmoke-shell = "/bin/sh"\n')
            project = home / "project"
            project.mkdir()
            try:
                start(binary, env)
                # A non-launched Terminal Session needs no agent or credentials.
                run(binary, "add", project, "--title", "upgrade-smoke", "--tool", "smoke-shell", env=env)
                before = snapshot(binary, env)
                if len(before) != 1 or before[0][1:] != ("upgrade-smoke", str(project)):
                    raise RuntimeError(f"Seed session missing: {before}")
                run(binary, "serve", "--stop", env=env)
                if label == "stable":
                    # Prove a fresh install creates the directory and binary.
                    binary.unlink()
                    binary.parent.rmdir()
                if label == "update":
                    run(binary, "update", "-y", *args, env=env)
                else:
                    install_env = dict(env, PATH=f"{shim}:{env['PATH']}")
                    if label != "stable":
                        install_env["INSTALL_DIR"] = str(binary.parent)
                    if label == "exact":
                        with fixture(routes, release_discovery=False) as pinned:
                            install_env["SMOKE_HTTP"] = pinned
                            run("bash", installer, *args, env=install_env)
                    else:
                        run("bash", installer, *args, env=install_env)
                check_version(binary, expected, env)
                expected_binary = home / "expected"
                extract_binary(expected_archive, name, expected_binary)
                with binary.open("rb") as actual, expected_binary.open("rb") as wanted:
                    if hashlib.file_digest(actual, "sha256").digest() != hashlib.file_digest(wanted, "sha256").digest():
                        raise RuntimeError("Installed binary differs from the packaged binary")
                start(binary, env)
                after = snapshot(binary, env)
                if after != before:
                    raise RuntimeError(f"Session changed: {before} -> {after}")
            finally:
                failing = sys.exc_info()[0] is not None
                try:
                    run(binary, "serve", "--stop", env=env)
                except (subprocess.SubprocessError, OSError):
                    if not failing:
                        raise
                finally:
                    subprocess.run(["tmux", "-S", env["AOE_TMUX_SOCKET"], "kill-server"],
                                   env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                   timeout=15, check=False)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tarball", required=True, type=Path)
    parser.add_argument("--version", required=True)
    parser.add_argument("--channel", choices=("stable", "nightly"), required=True)
    parser.add_argument("--installer", type=Path, default=Path("scripts/install.sh"))
    args = parser.parse_args()
    archive = args.tarball.resolve()
    installer = args.installer.resolve()
    name = archive.name.removesuffix(".tar.gz")
    if name != "aoe-linux-amd64":
        parser.error("this smoke runs the Linux x86_64 release")
    verify(archive)
    releases = []
    page = 1
    while True:
        headers = {"Accept": "application/vnd.github+json"}
        if token := os.environ.get("GH_TOKEN"):
            headers["Authorization"] = f"Bearer {token}"
        request = urllib.request.Request(
            f"https://api.github.com/repos/{REPO}/releases?per_page=100&page={page}",
            headers=headers,
        )
        with urllib.request.urlopen(request, timeout=30) as response:
            batch = json.load(response)
        releases.extend(r for r in batch if not r["draft"])
        if len(batch) < 100:
            break
        page += 1
    stable = [r for r in releases if not r["prerelease"] and re.fullmatch(r"v\d+\.\d+\.\d+", r["tag_name"])]
    older = [r for r in stable if stable_number(r["tag_name"]) < stable_number(args.version.split("-")[0])]
    if not older:
        raise RuntimeError(f"No stable release older than {args.version}")
    previous_release = max(older, key=lambda r: stable_number(r["tag_name"]))
    print("Previous stable:", previous_release["tag_name"], flush=True)
    candidate_tag = ("nightly-" + args.version.rsplit(".", 1)[1]
                     if args.channel == "nightly" else "v" + args.version)
    candidate = dict(tag_name=candidate_tag, name="Agent of Empires v" + args.version,
                     prerelease=args.channel == "nightly", draft=False,
                     body="", published_at="2026-01-01T00:00:00Z")
    with tempfile.TemporaryDirectory(prefix="aoe-up-", dir="/tmp") as temp:
        root = Path(temp)
        previous = download_release(previous_release, name, root / "previous")
        stable_release, stable_archive = ((previous_release, previous) if args.channel == "nightly"
                                          else (candidate, archive))
        routes = {f"/repos/{REPO}/releases/latest": stable_release,
                  f"/repos/{REPO}/releases": [stable_release, candidate]}
        for release, tarball in ((candidate, archive), (stable_release, stable_archive)):
            tag = release["tag_name"]
            routes[f"/{tag}/{name}.tar.gz"] = tarball
            routes[f"/{tag}/{name}.tar.gz.sha256"] = Path(str(tarball) + ".sha256")
        exercise(root, installer, previous, name, routes, args.channel, candidate, archive)
    print("Install and upgrade smoke passed", flush=True)


if __name__ == "__main__":
    main()
