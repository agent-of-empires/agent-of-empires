"""Real-binary full SSH UI regression in a private tmux PTY.

Usage: python3 scripts/test-ssh-full-interface.py /absolute/path/to/debug/aoe
Requires tmux, but no Python packages, SSH server, network listener, or agent.
"""
import json
import os
from pathlib import Path
import select
import shlex
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time


SSH = r'''
import fcntl, json, os, pathlib, signal, socket, socketserver
import struct, subprocess, sys, termios, threading
args = sys.argv[1:]
root = pathlib.Path(os.environ['FIXTURE_ROOT'])
def identity(name):
    (root / name).write_text(json.dumps([os.getpid(), pathlib.Path('/proc/self/stat').read_text().split()[21]]))
with (root / 'ssh.jsonl').open('a') as log:
    log.write(json.dumps(args) + '\n')
if '-M' in args:
    identity('master-pid')
    assert '-L' in args and '-R' in args
    control = pathlib.Path(args[args.index('-S') + 1])
    assert control.parent.stat().st_mode & 0o777 == 0o700
    class Proxy(socketserver.BaseRequestHandler):
        def handle(self):
            with socket.socket(socket.AF_UNIX) as remote:
                remote.connect(self.server.target)
                def copy(source, destination):
                    try:
                        while True:
                            data = source.recv(65536)
                            if not data:
                                break
                            destination.sendall(data)
                    except OSError:
                        pass
                    finally:
                        try:
                            destination.shutdown(socket.SHUT_WR)
                        except OSError:
                            pass
                thread = threading.Thread(target=copy, args=(self.request, remote), daemon=True)
                thread.start()
                copy(remote, self.request)
                thread.join()
    class Server(socketserver.ThreadingUnixStreamServer):
        daemon_threads = True
    servers = []
    for option in ('-L', '-R'):
        local, target = args[args.index(option) + 1].split(':', 1)
        server = Server(local, Proxy)
        server.target = target
        servers.append(server)
        threading.Thread(target=server.serve_forever, daemon=True).start()
    # The client must wait for both forward and control sockets.
    with socket.socket(socket.AF_UNIX) as listener:
        listener.bind(str(control))
        listener.listen()
        signal.pause()
elif '-tt' in args:
    control = pathlib.Path(args[args.index('-S') + 1])
    assert control.is_socket()
    assert args[args.index('--') + 1] == 'fixture-host'
    # Model sshd's controlling terminal, not the laptop's outer PTY.
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)
    identity('ui-pid')
    host = json.loads((root / 'host-env.json').read_text())
    child = subprocess.Popen(['/bin/sh', '-c', args[-1]], env=host)
    def stop(signum, frame):
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        os.killpg(os.getpgrp(), signal.SIGTERM)
    signal.signal(signal.SIGTERM, stop)
    def resized(signum, frame):
        size = struct.unpack('HHHH', fcntl.ioctl(0, termios.TIOCGWINSZ, b'\0' * 8))
        temporary = root / 'host-size.tmp'
        temporary.write_text(json.dumps(size[:2]))
        temporary.replace(root / 'host-size')
    signal.signal(signal.SIGWINCH, resized)
    resized(None, None)
    try:
        sys.exit(child.wait())
    finally:
        (root / 'ui-exited').touch()
else:
    assert args[:2] == ['-T', '--'] and args[2] == 'fixture-host'
    print(os.environ['FIXTURE_SOCKET'])
'''


def main():
    if len(sys.argv) != 2:
        raise SystemExit(__doc__)
    binary = Path(sys.argv[1]).absolute()
    if not binary.is_file() or not shutil.which('tmux'):
        raise SystemExit('A real debug aoe binary and tmux are required')
    base = '/tmp/opencode' if Path('/tmp/opencode').is_dir() else '/tmp'
    with tempfile.TemporaryDirectory(prefix='af-', dir=base) as temporary:
        root = Path(temporary)
        laptop, host, helpers = (root / name for name in ('l', 'h', 'bin'))
        for directory in (laptop, host, helpers):
            directory.mkdir()
        # Keep PATH (including Nix package wrappers), but not inherited app state.
        clean = {key: value for key, value in os.environ.items()
                 if not key.startswith(('AOE_', 'AGENT_OF_EMPIRES_', 'XDG_'))
                 and key not in ('TMUX', 'TMUX_PANE', 'CLAUDE_CONFIG_DIR',
                                 'CODEX_HOME', 'NO_COLOR', 'SSH_AUTH_SOCK',
                                 'DISPLAY', 'WAYLAND_DISPLAY', 'DBUS_SESSION_BUS_ADDRESS')}

        def environment(home):
            env = dict(clean, HOME=str(home), TERM='xterm-256color',
                       PATH=str(helpers) + os.pathsep + os.environ['PATH'],
                       TMPDIR=str(root), XDG_CONFIG_HOME=str(home / '.config'),
                       XDG_DATA_HOME=str(home / '.local/share'),
                       XDG_STATE_HOME=str(home / '.local/state'),
                       XDG_CACHE_HOME=str(home / '.cache'),
                       XDG_RUNTIME_DIR=str(home / 'run'),
                       AOE_TMUX_SOCKET=str(home / 't'),
                       AOE_TELEMETRY_ENDPOINT='http://127.0.0.1:1')
            Path(env['XDG_RUNTIME_DIR']).mkdir(mode=0o700)
            return env

        host_env, local_env = environment(host), environment(laptop)
        app_name = os.environ.get('AOE_TEST_APP_NAME', 'agent-of-empires-dev')
        app = host / '.config' / app_name
        profile = app / 'profiles/default'
        profile.mkdir(parents=True)
        version = subprocess.check_output([str(binary), '--version'], env=host_env,
                                          text=True, timeout=10).split()[1]
        (app / 'config.toml').write_text(f'''[updates]
update_check_mode = "off"
[session]
default_tool = "fake-agent"
[acp]
structured_view = "off"
[systemd]
enabled = false
[app_state]
has_seen_welcome = true
has_responded_to_telemetry = true
has_acknowledged_agent_hooks = true
last_seen_version = "{version}"
''')
        project = host / 'project'
        project.mkdir()
        rows = [dict(id=f'ssh_{name.lower()}', title=f'Fixture {name}',
                     project_path=str(project), group_path='', command='',
                     tool='fake-agent', yolo_mode=False, status='idle',
                     terminal_scopes=[], created_at='2026-01-01T00:00:00Z')
                for name in ('Alpha', 'Bravo')]
        sessions = profile / 'sessions.json'
        sessions.write_text(json.dumps(rows))
        (root / 'host-env.json').write_text(json.dumps(host_env))
        socket_path = app / 'daemon/api.sock'
        assert len(str(socket_path)) < 100, socket_path
        local_env.update(FIXTURE_ROOT=str(root), FIXTURE_SOCKET=str(socket_path),
                         WAYLAND_DISPLAY='fixture')

        def helper(name, source):
            path = helpers / name
            path.write_text(f'#!{sys.executable}\n' + source)
            path.chmod(0o700)

        helper('ssh', SSH)
        helper('fake-agent', f"from pathlib import Path\nPath({str(root / 'agent-invoked')!r}).touch()\nraise SystemExit(99)\n")
        helper('claude', f"import sys\nfrom pathlib import Path\nif sys.argv[1:] == ['--version']:\n    print('2.0.0 (fixture)')\nelse:\n    Path({str(root / 'agent-invoked')!r}).touch()\n    raise SystemExit(99)\n")
        helper('wl-paste', f"import sys\nfrom pathlib import Path\nwith Path({str(root / 'paste-reads')!r}).open('ab') as log: log.write(b'read\\n')\nsys.stdout.buffer.write(b'\\x89PNG\\r\\n\\x1a\\nfixture')\n")
        helper('wl-copy', f"import sys\nfrom pathlib import Path\nPath({str(root / 'copied')!r}).write_bytes(sys.stdin.buffer.read())\n")
        terminal_fixture = root / 'terminal.py'
        terminal_fixture.write_text('''import os, pathlib, sys, tty
tty.setraw(0)
os.write(1, b'\\x1b[?2004hclipboard sample text\\r\\n')
while True:
    data = os.read(0, 4096)
    if not data:
        break
    with pathlib.Path(sys.argv[1]).open('ab') as output:
        output.write(data)
    os.write(1, b'\\x1b[Hclipboard sample text\\r\\n')
''')
        tmux_socket = root / 'outer'
        daemon = None
        ui_pidfd = None
        master_pidfd = None
        daemon_log = (root / 'daemon.log').open('w+')

        def tmux(*args, check=True):
            return subprocess.run(['tmux', '-f', '/dev/null', '-S', str(tmux_socket),
                                   *args], env=local_env, capture_output=True,
                                  text=True, check=check, timeout=10).stdout

        def screen():
            return tmux('capture-pane', '-p', '-t', 'fixture:0.0', check=False)

        def wait(predicate, message, timeout=20):
            deadline = time.monotonic() + timeout
            while True:
                value = predicate()
                if value:
                    return value
                if time.monotonic() >= deadline:
                    raise AssertionError(message + '\n' + screen())
                # Poll observable state; the interval is not proof of completion.
                time.sleep(.05)

        def visible(*texts):
            content = screen()
            return content if all(text in content for text in texts) else None

        def keys(*names):
            tmux('send-keys', '-t', 'fixture:0.0', *names)

        def open_child(name):
            marker = root / name
            if not marker.exists():
                return None
            pid, started = json.loads(marker.read_text())
            try:
                fd = os.pidfd_open(pid)
                if Path(f'/proc/{pid}/stat').read_text().split()[21] == started:
                    return fd
                os.close(fd)
            except (ProcessLookupError, FileNotFoundError):
                if 'fd' in locals():
                    os.close(fd)
            return None

        try:
            subprocess.run(['tmux', '-f', '/dev/null', '-S', host_env['AOE_TMUX_SOCKET'],
                            'new-session', '-d', '-s', 'fixture-idle', 'sleep 3600'],
                           env=host_env, check=True, timeout=10)
            subprocess.run(['tmux', '-S', host_env['AOE_TMUX_SOCKET'], 'set-option',
                            '-g', 'remain-on-exit', 'on'], env=host_env, check=True, timeout=10)
            for row in rows:
                prefix = 'aoe_dev_' if app_name.endswith('-dev') else 'aoe_'
                name = prefix + row['title'].replace(' ', '_') + '_' + row['id'][:8]
                subprocess.run(['tmux', '-S', host_env['AOE_TMUX_SOCKET'], 'new-session',
                                '-d', '-s', name, '-c', str(project),
                                shlex.join([sys.executable, str(terminal_fixture), str(root / (row['id'] + '.input'))])],
                               env=host_env, check=True, timeout=10)
                subprocess.run(['tmux', '-S', host_env['AOE_TMUX_SOCKET'], 'set-option',
                                '-t', name, '@aoe_kind', 'agent'],
                               env=host_env, check=True, timeout=10)
            daemon = subprocess.Popen([str(binary), 'serve', '--core-only'],
                                      env=host_env, stdout=daemon_log,
                                      stderr=subprocess.STDOUT, start_new_session=True)
            def daemon_ready():
                assert daemon.poll() is None, 'fixture daemon exited'
                if not socket_path.is_socket():
                    return False
                try:
                    with socket.socket(socket.AF_UNIX) as connection:
                        connection.settimeout(.5)
                        connection.connect(str(socket_path))
                        connection.sendall(b'GET /api/sessions HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n')
                        return b'200' in connection.recv(4096).split(b'\r\n', 1)[0]
                except OSError:
                    return False
            wait(daemon_ready, 'real core daemon did not become ready')
            assert (app / '.schema_version').exists(), 'daemon did not migrate fixture'
            command = shlex.join([str(binary), '--remote', 'fixture-host',
                                  '--remote-binary', str(binary)])
            tmux('new-session', '-d', '-s', 'fixture', '-x', '120', '-y', '36', command)
            tmux('set-option', '-t', 'fixture', 'remain-on-exit', 'on')
            tmux('set-option', '-t', 'fixture', 'status', 'off')
            wait(lambda: visible('Fixture Alpha', 'Fixture Bravo', 'Cmds', 'Preview'),
                 'full native home/sidebar/preview/shortcuts missing (not the picker)')
            assert 'Remote sessions' not in screen(), 'default SSH opened the picker'
            ui_pidfd = open_child('ui-pid')
            master_pidfd = open_child('master-pid')
            assert ui_pidfd is not None and master_pidfd is not None, 'SSH fixture exited early'
            calls = [json.loads(line) for line in (root / 'ssh.jsonl').read_text().splitlines()]
            assert len(calls) == 3, calls
            assert '-M' in calls[1] and '-R' in calls[1] and '-L' in calls[1], calls
            assert '-tt' in calls[2] and '__ssh-ui-version' in calls[2][-1], calls
            assert calls[1][calls[1].index('-S') + 1] == calls[2][calls[2].index('-S') + 1]

            # Rename dialogs identify the selected row without starting its agent.
            keys('r')
            first = wait(lambda: visible('Edit Session', 'Current title: Fixture Alpha') or visible('Edit Session', 'Current title: Fixture Bravo'), 'first session not selected')
            other = 'Fixture Bravo' if 'Current title: Fixture Alpha' in first else 'Fixture Alpha'
            keys('Escape')
            wait(lambda: visible('Cmds', 'Preview') and 'Edit Session' not in screen(), 'rename did not cancel')
            keys('j', 'r')
            wait(lambda: visible('Edit Session', f'Current title: {other}'), 'session switch lost full native home')
            keys('Escape')
            wait(lambda: visible('Cmds', 'Preview') and 'Edit Session' not in screen(), 'second rename did not cancel')

            for shortcut, title in [('n', 'New Session'), ('s', 'Settings')]:
                keys(shortcut)
                wait(lambda: visible(title), f'{title} dialog did not open')
                keys('Escape')
                wait(lambda: visible('Cmds', 'Preview') and title not in screen(), f'{title} did not cancel')
            keys('g')
            wait(lambda: visible('New group'), 'group picker did not open')
            keys('End', 'Enter')
            wait(lambda: visible('New Group'), 'new group dialog did not open')
            keys('Escape')
            wait(lambda: visible('Cmds', 'Preview') and 'New Group' not in screen(), 'group did not cancel')

            # A dialog round trip fences processing of both gestures before the
            # negative assertion. Pasted Ctrl+V is data, never an image gesture.
            keys('C-v')
            tmux('send-keys', '-t', 'fixture:0.0', '-H',
                 *[f'{byte:02x}' for byte in b'\x1b[200~\x16\x1b[201~'])
            wait(lambda: visible('Enter send Esc cancel'), 'literal paste was not routed to the text composer')
            keys('Escape')
            wait(lambda: 'Enter send Esc cancel' not in screen(), 'literal paste composer did not cancel')
            keys('s')
            wait(lambda: visible('Settings'), 'clipboard input fence not processed')
            assert not (root / 'paste-reads').exists(), 'non-live home read local PNG'
            keys('Escape')
            wait(lambda: visible('Cmds', 'Preview'), 'home not restored')

            # One input batch must wait for Enter's pane activation, then paste once.
            keys('Enter', 'C-v')
            def image_received():
                captures = [path.read_bytes() for path in root.glob('ssh_*.input')]
                return next((data for data in captures if b'.aoe-pasted-images/' in data), None)
            data = wait(image_received, 'local PNG path did not reach the full UI live agent pane')
            assert b'\r' not in data and b'\n' not in data, 'image paste submitted input'
            assert (root / 'paste-reads').read_bytes() == b'read\n', 'image read was not one explicit gesture'
            images = list((project / '.aoe-pasted-images').glob('*.png'))
            assert len(images) == 1 and images[0].read_bytes() == b'\x89PNG\r\n\x1a\nfixture'

            wait(lambda: visible('clipboard sample text'), 'fixture preview did not acknowledge pasted input')
            lines = screen().splitlines()
            y, line = next((index, line) for index, line in enumerate(lines) if 'clipboard sample text' in line)
            x = line.index('clipboard sample text')
            reports = f'\x1b[<4;{x + 1};{y + 1}M\x1b[<36;{x + 21};{y + 1}M\x1b[<4;{x + 21};{y + 1}m'.encode()
            tmux('send-keys', '-t', 'fixture:0.0', '-H', *[f'{byte:02x}' for byte in reports])
            wait(lambda: (root / 'copied').exists() and (root / 'copied').read_text() == 'clipboard sample text', 'full preview selection did not copy to laptop')
            # Exiting before Ctrl+V in the same batch must not read the clipboard.
            keys('C-q', 'C-v')
            wait(lambda: visible('Cmds', 'Preview'), 'live input did not return to home navigation')
            keys('s')
            wait(lambda: visible('Settings'), 'exit/paste input fence not processed')
            assert (root / 'paste-reads').read_bytes() == b'read\n', 'exit followed by paste read the clipboard'
            keys('Escape')
            wait(lambda: visible('Cmds', 'Preview') and 'Settings' not in screen(), 'settings did not cancel after clipboard fence')

            keys('Tab')
            wait(lambda: visible('clipboard sample text') and 'Cmds' not in screen(), 'native tmux attachment did not open')
            before = sum(path.read_bytes().count(b'\x16') for path in root.glob('ssh_*.input'))
            keys(*(['C-v'] * 6))
            wait(lambda: sum(path.read_bytes().count(b'\x16') for path in root.glob('ssh_*.input')) >= before + 6,
                 'clipboard permit saturation interrupted native input')
            assert (root / 'paste-reads').read_bytes() == b'read\n', 'native attachment read the laptop clipboard'
            keys('C-b', 'd')
            wait(lambda: visible('Cmds', 'Preview'), 'native attachment did not return to full home')
            keys('Enter')
            wait(lambda: visible('Ctrl+Q'), 'embedded input did not reopen after native attachment')
            keys(*(['C-v'] * 6), 'C-q', 's')
            wait(lambda: visible('Settings'), 'saturated embedded clipboard burst disconnected the interface')
            assert 1 < (root / 'paste-reads').read_bytes().count(b'read\n') <= 7, 'burst permits authorized extra clipboard reads'
            for path in root.glob('ssh_*.input'):
                assert b'\r' not in path.read_bytes() and b'\n' not in path.read_bytes(), 'burst submitted agent input'
            keys('Escape')
            wait(lambda: visible('Cmds', 'Preview') and 'Settings' not in screen(), 'burst settings did not cancel')

            tmux('resize-window', '-t', 'fixture:0', '-x', '96', '-y', '28')
            wait(lambda: (root / 'host-size').exists()
                 and json.loads((root / 'host-size').read_text()) == [28, 96],
                 'outer PTY resize did not reach host SSH terminal')
            wait(lambda: len(screen().splitlines()) == 28
                 and 'Cmds' in screen().splitlines()[-1],
                 'native TUI did not repaint to resized terminal')
            keys('q')
            wait(lambda: visible('Quit Agent of Empires'), 'quit confirmation did not open')
            keys('q')
            wait(lambda: tmux('display-message', '-p', '-t', 'fixture:0.0',
                              '#{pane_dead}:#{pane_dead_status}').strip() == '1:0',
                 'remote client did not quit successfully')
            wait(lambda: (root / 'ui-exited').exists(), 'SSH UI child was not reaped')
            wait(lambda: all(select.select([fd], [], [], 0)[0]
                             for fd in (ui_pidfd, master_pidfd)), 'SSH child process survived quit')
            wait(lambda: not list(root.glob('aoe-ssh-*')), 'private SSH socket directory leaked')
            assert not list(socket_path.parent.glob('c-*.sock')), 'remote clipboard socket leaked'
            assert daemon.poll() is None and daemon_ready(), 'quitting UI stopped host daemon'
            assert not (root / 'agent-invoked').exists(), 'stopped fixture launched an agent'
            assert {row['id'] for row in json.loads(sessions.read_text())} == {'ssh_alpha', 'ssh_bravo'}
            assert not list((laptop / '.config').rglob('*')), 'client wrote local app data'

            # A causal transport failure must cancel the UI without stopping the daemon.
            tmux('respawn-pane', '-k', '-t', 'fixture:0.0', command)
            wait(lambda: visible('Fixture Alpha', 'Fixture Bravo', 'Cmds'), 'second full interface did not open')
            failed_ui = open_child('ui-pid')
            failed_master = open_child('master-pid')
            assert failed_ui is not None and failed_master is not None
            try:
                signal.pidfd_send_signal(failed_master, signal.SIGKILL)
                wait(lambda: tmux('display-message', '-p', '-t', 'fixture:0.0',
                                   '#{pane_dead}').strip() == '1',
                     'transport death did not terminate the local client')
                wait(lambda: select.select([failed_ui], [], [], 0)[0], 'transport death left its UI child running')
                wait(lambda: not list(root.glob('aoe-ssh-*')), 'transport death leaked local sockets')
                wait(lambda: not list(socket_path.parent.glob('c-*.sock')), 'transport death leaked remote clipboard socket')
                assert daemon.poll() is None and daemon_ready(), 'transport death stopped host daemon'
            finally:
                for fd in (failed_ui, failed_master):
                    try: signal.pidfd_send_signal(fd, signal.SIGTERM)
                    except ProcessLookupError: pass
                    os.close(fd)
            print('PASS: full native SSH home, session switching, dialogs/cancel, local PNG upload without Enter, selection copy, non-live clipboard gates, PTY resize, clean quit, daemon survives, no local migrations or model calls')
        except BaseException:
            print('PTY screen:\n' + screen(), file=sys.stderr)
            print('Pane status: ' + tmux('display-message', '-p', '-t', 'fixture:0.0', '#{pane_dead}:#{pane_dead_status}:#{pane_dead_signal}'), file=sys.stderr)
            daemon_log.flush()
            print('Daemon log:\n' + (root / 'daemon.log').read_text()[-6000:], file=sys.stderr)
            raise
        finally:
            # pidfds cannot target a reused PID, even after the SSH child exits.
            for fd in (ui_pidfd if ui_pidfd is not None else open_child('ui-pid'),
                       master_pidfd if master_pidfd is not None else open_child('master-pid')):
                if fd is None:
                    continue
                try:
                    signal.pidfd_send_signal(fd, signal.SIGTERM)
                except ProcessLookupError:
                    pass
                os.close(fd)
            tmux('kill-server', check=False)
            if daemon is not None:
                if daemon.poll() is None:
                    daemon.terminate()
                    try:
                        daemon.wait(timeout=10)
                    except subprocess.TimeoutExpired:
                        daemon.kill()
                        daemon.wait()
            subprocess.run(['tmux', '-S', host_env['AOE_TMUX_SOCKET'], 'kill-server'],
                           env=host_env, capture_output=True, timeout=10)
            daemon_log.close()


if __name__ == '__main__':
    main()
