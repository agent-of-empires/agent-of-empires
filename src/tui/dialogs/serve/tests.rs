use super::*;
use std::sync::mpsc;

fn remove_app_file(name: &str) {
    let app = crate::session::get_app_dir().expect("fixture app dir");
    if let Err(error) = std::fs::remove_file(app.join(name)) {
        assert_eq!(
            error.kind(),
            std::io::ErrorKind::NotFound,
            "clear fixture file {name}: {error}"
        );
    }
}

fn key(code: char) -> KeyEvent {
    KeyEvent::from(KeyCode::Char(code))
}

fn enter() -> KeyEvent {
    KeyEvent::from(KeyCode::Enter)
}

fn picker_state() -> ServeViewState {
    ServeViewState::ModePicker {
        selected: ServeMode::Tunnel,
        tunnel_available: true,
        local_available: true,
        flash: None,
    }
}

fn error_state() -> ServeViewState {
    ServeViewState::Error {
        message: "tailscale funnel failed".to_owned(),
        mode: ServeMode::Tunnel,
        transport: Some(TunnelTransport::Tailscale),
    }
}

pub(super) fn active_state(mode: ServeMode) -> ServeViewState {
    ServeViewState::Active {
        mode,
        transport: (mode == ServeMode::Tunnel).then_some(TunnelTransport::Cloudflare),
        urls: vec![ServeUrl {
            label: None,
            url: match mode {
                ServeMode::Local => "http://127.0.0.1:8080/?token=t",
                ServeMode::Tunnel => "https://host.tailnet.ts.net/",
            }
            .to_owned(),
        }],
        url_index: 0,
        passphrase: (mode == ServeMode::Tunnel).then(|| "running daemon phrase".to_owned()),
        funnel: crate::server::tunnel::FunnelReach::Ours,
        opened_at: Instant::now(),
        log_offset: 0,
    }
}

/// [`wait_for`], with every tick read at `now`.
#[track_caller]
fn wait_for_at(view: &mut ServeView, now: Instant, predicate: impl Fn(&ServeView) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !predicate(view) {
        view.tick_at(now);
        assert!(Instant::now() < deadline, "Serve transition did not finish");
        std::thread::yield_now();
    }
}

#[track_caller]
pub(super) fn wait_for(view: &mut ServeView, predicate: impl Fn(&ServeView) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !predicate(view) {
        view.tick();
        assert!(Instant::now() < deadline, "Serve transition did not finish");
        std::thread::yield_now();
    }
}

/// Whether a restart check, or the launch context a confirm reads, is still running.
fn assessing(view: &ServeView) -> bool {
    view.pending.as_ref().is_some_and(|pending| {
        matches!(
            pending.kind,
            PendingJob::Restart { .. } | PendingJob::LaunchContext(_)
        )
    })
}

#[track_caller]
fn wait_assessment(view: &mut ServeView) {
    wait_for(view, |view| !assessing(view));
}

fn snapshot() -> JobResult {
    JobResult::Snapshot(work::Snapshot {
        state: picker_state(),
        target: crate::cli::serve::tui_control_target().unwrap(),
        passphrase: Some("saved test passphrase".to_owned()),
        local_primary: Some("fresh interface".to_owned()),
        tailnet: false,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Held {
    Open,
    Picker,
    Providers,
    Retry,
    Stop,
    Reset,
    Restart,
    LaunchContext,
    LaunchOutcome,
    Starting,
    Passphrase,
    ErrorContext,
    Active,
    Access,
    Copy,
}

fn operation(job: &Job) -> Held {
    match job {
        Job::Open => Held::Open,
        Job::Picker => Held::Picker,
        Job::Providers => Held::Providers,
        Job::Retry(_) => Held::Retry,
        Job::Stop(_) => Held::Stop,
        Job::Reset(_) => Held::Reset,
        Job::Restart(..) => Held::Restart,
        Job::LaunchContext { .. } => Held::LaunchContext,
        Job::LaunchOutcome { .. } => Held::LaunchOutcome,
        Job::ObserveStarting(_) => Held::Starting,
        Job::Passphrase => Held::Passphrase,
        Job::ErrorContext => Held::ErrorContext,
        Job::ObserveActive(_) => Held::Active,
        Job::RefreshAccess(_) => Held::Access,
        Job::Copy(..) => Held::Copy,
    }
}

struct Gate {
    entered: mpsc::Receiver<Held>,
    release: mpsc::Sender<JobResult>,
}

impl Gate {
    fn entered(&self, expected: Held) {
        assert_eq!(
            self.entered.recv_timeout(Duration::from_secs(10)).unwrap(),
            expected,
        );
    }

    fn release(&self, result: JobResult) {
        assert!(self.release.send(result).is_ok());
    }
}

fn gated(jobs: &mut ServeJobs, held: Held) -> (Submitter, Gate) {
    let (entered_tx, entered) = mpsc::channel();
    let (release, release_rx) = mpsc::channel();
    let submitter = jobs.with_handler(move |job, control, runtime| {
        let kind = operation(&job);
        if kind == held {
            entered_tx.send(kind).unwrap();
            return release_rx
                .recv_timeout(Duration::from_secs(10))
                .unwrap_or_else(|_| panic!("held operation was not released: {kind:?}"));
        }
        match job {
            Job::Open | Job::Picker => snapshot(),
            Job::ObserveActive(_) => JobResult::Active {
                log_offset: 0,
                passphrase: None,
            },
            _ => run_job(job, control, runtime),
        }
    });
    (submitter, Gate { entered, release })
}

#[test]
#[serial_test::serial]
fn serve_copy_feedback_waits_for_its_actual_clipboard_ticket() {
    use std::io::Read;

    let _home = crate::session::test_support::isolate_app_dir();
    let (entered, started) = mpsc::sync_channel(1);
    let (release, gate) = mpsc::sync_channel(1);
    let clipboard = crate::tui::clipboard::Executor::start(move |mut file, _, _| {
        let mut text = String::new();
        file.read_to_string(&mut text)?;
        entered.send(text).unwrap();
        gate.recv_timeout(Duration::from_secs(5)).unwrap();
        Err(std::io::Error::other("controlled clipboard refusal"))
    })
    .unwrap();
    clipboard.activate_for_test();
    let mut jobs = ServeJobs::default();
    let mut view = ServeView::with_state(active_state(ServeMode::Local), jobs.submitter());
    crate::tui::dialogs::test_render::draw(110, 40, |frame, theme| {
        view.render(frame, frame.area(), theme)
    });
    let ((label, expected), rect) = view.mouse.borrow().copies.first().unwrap().clone();
    assert!(view.handle_click(rect.x, rect.y).is_none());
    assert_eq!(
        started.recv_timeout(Duration::from_secs(5)).unwrap(),
        expected
    );
    view.tick();
    assert!(
        view.copied.is_none(),
        "admission must not claim completed output"
    );
    release.send(()).unwrap();
    wait_for(&mut view, |view| view.copied.is_some());
    assert_eq!(
        view.copied.as_ref().unwrap().0,
        format!("{label}: Copy failed: controlled clipboard refusal")
    );
}

#[test]
fn serve_mode_file_token_parses_server_output() {
    for mode in [ServeMode::Local, ServeMode::Tunnel] {
        assert_eq!(
            ServeMode::from_file_token(&format!("{}\n", mode.file_token())),
            Some(mode)
        );
    }
    for invalid in ["garbage", ""] {
        assert_eq!(ServeMode::from_file_token(invalid), None);
    }
}

#[test]
fn shared_log_context_never_grants_funnel_reset() {
    for has_process_marker in [false, true] {
        for transport in [
            None,
            Some(TunnelTransport::Cloudflare),
            Some(TunnelTransport::Tailscale),
        ] {
            let known_funnel = transport == Some(TunnelTransport::Tailscale);
            let context = if known_funnel {
                "unrelated startup diagnostics"
            } else {
                "tailscale funnel failed in another process"
            };
            let mut view = ServeView::for_test(ServeViewState::start_failed_with(
                ServeMode::Tunnel,
                transport,
                "Dashboard start failed.",
                LogContext {
                    lines: vec![context.to_owned()],
                    has_process_marker,
                },
            ));
            for width in [60, 110] {
                let buffer = crate::tui::dialogs::test_render::draw(width, 40, |frame, theme| {
                    view.render(frame, frame.area(), theme)
                });
                let rendered: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
                assert_eq!(
                    rendered.contains("[R]"),
                    known_funnel,
                    "transport={transport:?}; associated={has_process_marker}; width={width}"
                );
                for (label, code) in [
                    ("[P]", KeyCode::Char('P')),
                    ("[S]", KeyCode::Char('S')),
                    ("[Enter]", KeyCode::Enter),
                ] {
                    let (col, row) = crate::tui::dialogs::test_render::find(&buffer, label);
                    assert_eq!(
                        view.handle_click(col, row).map(|event| event.code),
                        Some(code)
                    );
                }
                if known_funnel {
                    let (col, row) = crate::tui::dialogs::test_render::find(&buffer, "[R]");
                    assert_eq!(
                        view.handle_click(col, row).map(|event| event.code),
                        Some(KeyCode::Char('R'))
                    );
                }
            }
            if !known_funnel {
                assert!(matches!(view.handle_key(key('R')), ServeAction::Continue));
                assert!(matches!(
                    view.handle_key(KeyEvent::from(KeyCode::Enter)),
                    ServeAction::Close
                ));
            }
        }
    }
}

#[test]
#[serial_test::serial]
fn requesting_a_new_passphrase_does_not_overwrite_saved_credentials() {
    let _home = crate::session::test_support::isolate_app_dir();
    save_passphrase_to_disk("running daemon phrase");
    let mut jobs = ServeJobs::default();
    let mut view = ServeView::with_state(active_state(ServeMode::Tunnel), jobs.submitter());
    view.target = Some(crate::cli::serve::tui_control_target().unwrap());
    view.handle_key(key('G'));
    wait_assessment(&mut view);
    view.handle_key(enter());
    wait_assessment(&mut view);
    assert!(view.take_launch().is_some());
    assert_ne!(view.pending_passphrase, "running daemon phrase");
    assert_eq!(
        std::fs::read_to_string(
            crate::session::get_app_dir()
                .unwrap()
                .join("serve.saved_passphrase")
        )
        .unwrap(),
        "running daemon phrase"
    );
}

#[test]
#[serial_test::serial]
fn a_changed_recheck_shows_its_effects_and_asks_only_after_another_r() {
    let _home = crate::session::test_support::isolate_app_dir();
    let token = crate::session::get_app_dir().unwrap().join("serve.token");
    let mut jobs = ServeJobs::default();
    let mut view = ServeView::with_state(active_state(ServeMode::Local), jobs.submitter());
    view.target = Some(crate::cli::serve::tui_control_target().unwrap());
    let write_token = |age| {
        std::fs::write(&token, "t").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&token)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - age)
            .unwrap();
    };
    write_token(Duration::from_secs(23 * 60 * 60 + 60));
    view.handle_key(key('R'));
    wait_assessment(&mut view);
    assert_eq!(view.restart_probe.local_token, TokenWindow::Boundary);
    write_token(Duration::from_secs(24 * 60 * 60 + 60));
    view.handle_key(enter());
    wait_assessment(&mut view);
    assert_eq!(view.restart_probe.local_token, TokenWindow::Renews);
    assert!(view.take_launch().is_none(), "a changed re-check restarted");
    // The confirming Enter may still be held, so the re-check doesn't ask again.
    assert!(view.pending_confirm.is_none(), "a changed re-check asked");
    assert_eq!(
        view.unasked,
        Some((PendingConfirm::Restart, Unasked::Changed))
    );
    view.handle_key(enter());
    assert!(!assessing(&view), "Enter after a changed re-check");
    assert!(view.take_launch().is_none());
    view.handle_key(key('R'));
    wait_assessment(&mut view);
    assert!(view.pending_confirm.is_some());
    view.handle_key(enter());
    wait_assessment(&mut view);
    assert!(
        view.take_launch().is_some(),
        "R, then Enter, after a changed re-check"
    );
}

#[test]
#[serial_test::serial]
fn held_work_leaves_keys_clicks_ticks_and_render_usable() {
    let _home = crate::session::test_support::isolate_app_dir();
    for (held, code) in [
        (Held::Open, None),
        (Held::Picker, None),
        (Held::Providers, Some(KeyCode::Enter)),
        (Held::Retry, Some(KeyCode::Char('P'))),
        (Held::Reset, Some(KeyCode::Char('R'))),
        (Held::Restart, Some(KeyCode::Char('G'))),
        (Held::Restart, Some(KeyCode::Char('R'))),
        (Held::Restart, Some(KeyCode::Char('?'))),
        (Held::Active, None),
    ] {
        let mut jobs = ServeJobs::default();
        let (submitter, gate) = gated(&mut jobs, held);
        let state = match (held, code) {
            (Held::Open, _) => ServeViewState::Checking { attempt: 1 },
            (Held::Picker | Held::Providers, _) => picker_state(),
            (Held::Retry | Held::Reset, _) => error_state(),
            _ => active_state(ServeMode::Tunnel),
        };
        let mut view = ServeView::with_state(state, submitter);
        view.target = Some(crate::cli::serve::tui_control_target().unwrap());
        if held == Held::Active {
            let ServeViewState::Active { passphrase, .. } = &mut view.state else {
                unreachable!()
            };
            *passphrase = None;
        }
        let (exercise, exercise_rx) = mpsc::sync_channel(1);
        let (finished, finished_rx) = mpsc::sync_channel(1);
        let ui = std::thread::spawn(move || {
            match held {
                Held::Open => view.request(Job::Open, PendingJob::Open),
                Held::Picker => {
                    view.begin_stop();
                    view.finish_stop(Ok(()));
                }
                Held::Active => {
                    view.tick();
                }
                _ => {
                    view.handle_key(KeyEvent::from(code.unwrap()));
                    if held == Held::Reset {
                        view.handle_key(enter());
                    }
                }
            }
            exercise_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            view.tick();
            // As from a Daemon that makes no codes, so the link's own QR code shows.
            view.device = DeviceStep::Unavailable;
            assert!(matches!(
                view.handle_key(KeyEvent::from(
                    code.filter(|_| held == Held::Restart)
                        .unwrap_or(KeyCode::Char('x'))
                )),
                ServeAction::Continue
            ));
            let buffer = crate::tui::dialogs::test_render::draw(110, 40, |frame, theme| {
                view.render(frame, frame.area(), theme)
            });
            if held == Held::Restart {
                let text: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
                assert!(text.contains("https://host.tailnet.ts.net/"));
                assert!(text.contains("running daemon phrase"));
                let mouse = view.mouse.borrow();
                for expected in ["https://host.tailnet.ts.net/", "running daemon phrase"] {
                    assert!(mouse.copies.iter().any(|((_, value), _)| value == expected));
                }
                if cfg!(feature = "web") {
                    assert!(text.chars().any(|cell| matches!(cell, '▀' | '▄' | '█')));
                }
            }
            let close_hint = if matches!(held, Held::Active | Held::Restart) {
                "Esc: close"
            } else {
                "[Esc] cancel"
            };
            let (col, row) = crate::tui::dialogs::test_render::find(&buffer, close_hint);
            let close = view
                .handle_click(col, row)
                .expect("pending view retains its cancel target");
            assert!(matches!(view.handle_key(close), ServeAction::Close));
            drop(view);
            finished.send(()).unwrap();
        });
        gate.entered(held);
        exercise.send(()).unwrap();
        finished_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("UI waited for held work");
        let mut reopened = ServeView::new(&mut jobs);
        gate.release(if held == Held::Active {
            JobResult::Active {
                log_offset: 0,
                passphrase: Some("late old credential".to_owned()),
            }
        } else {
            JobResult::Failed("late old failure".to_owned())
        });
        if held == Held::Open {
            gate.entered(Held::Open);
            gate.release(snapshot());
        }
        wait_for(&mut reopened, |view| {
            matches!(view.state, ServeViewState::ModePicker { .. })
        });
        assert_eq!(reopened.local_primary, "fresh interface");
        ui.join().unwrap();
    }
}

#[test]
#[serial_test::serial]
fn a_key_during_second_restart_assessment_cancels_the_confirmation() {
    let _home = crate::session::test_support::isolate_app_dir();
    let mut jobs = ServeJobs::default();
    let (submitter, gate) = gated(&mut jobs, Held::Restart);
    let mut view = ServeView::with_state(active_state(ServeMode::Local), submitter);
    view.handle_key(key('R'));
    gate.entered(Held::Restart);
    gate.release(JobResult::Restart(RestartProbe::default()));
    wait_for(&mut view, |view| view.pending_confirm.is_some());
    view.handle_key(enter());
    gate.entered(Held::Restart);
    view.handle_key(key('x'));
    gate.release(JobResult::Restart(RestartProbe::default()));
    view.handle_key(key('R'));
    gate.entered(Held::Restart);
    assert!(view.take_launch().is_none());
    gate.release(JobResult::Restart(RestartProbe::default()));
    wait_for(&mut view, |view| view.pending_confirm.is_some());
    assert!(view.take_launch().is_none());
}

struct FunnelFixture {
    root: tempfile::TempDir,
    _path: crate::session::test_support::EnvGuard,
    _environment: crate::session::test_support::EnvGuard,
}

impl FunnelFixture {
    fn new() -> Self {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let program = root.path().join("tailscale");
        std::fs::write(
            &program,
            r#"#!/bin/sh
case "$1 $2" in
  "funnel --https="*)
    [ "$3" = off ] || exit 1
    printf 'off %s\n' "${2#--https=}" >> "$AOE_TEST_FUNNEL_ROOT/calls"
    if [ -f "$AOE_TEST_FUNNEL_ROOT/spawn-descendant" ]; then
      /bin/sh -c '
        printf "%s\n" "$$" > "$AOE_TEST_FUNNEL_ROOT/descendant"
        printf "ready\n" > "$AOE_TEST_FUNNEL_ROOT/descendant-ready"
        read -r line < "$AOE_TEST_FUNNEL_ROOT/descendant-release"
      ' &
      read -r ready < "$AOE_TEST_FUNNEL_ROOT/descendant-ready"
    fi
    printf '%s\n' "$$" > "$AOE_TEST_FUNNEL_ROOT/entered"
    read -r line < "$AOE_TEST_FUNNEL_ROOT/release"
    printf 'complete\n' > "$AOE_TEST_FUNNEL_ROOT/complete"
    exit 0 ;;
  "status --json")
    printf '{"Self":{"CapMap":{"https://tailscale.com/cap/funnel-ports?ports=443":null}}}\n'
    exit 0 ;;
  "--version ")
    if [ -f "$AOE_TEST_FUNNEL_ROOT/hold-probe" ]; then
      printf '%s\n' "$$" > "$AOE_TEST_FUNNEL_ROOT/entered"
      read -r line < "$AOE_TEST_FUNNEL_ROOT/release"
    fi
    exit 0 ;;
  "status ") exit 0 ;;
  *) exit 1 ;;
esac
"#,
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cloudflare = root.path().join("cloudflared");
        std::fs::write(&cloudflare, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&cloudflare, std::fs::Permissions::from_mode(0o755)).unwrap();
        for name in ["release", "descendant-ready", "descendant-release"] {
            nix::unistd::mkfifo(
                &root.path().join(name),
                nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
            )
            .unwrap();
        }
        let path = crate::session::test_support::path_prepended(root.path());
        let environment = crate::session::test_support::EnvGuard::set(&[(
            "AOE_TEST_FUNNEL_ROOT",
            root.path().as_os_str(),
        )]);
        Self {
            root,
            _path: path,
            _environment: environment,
        }
    }

    fn entered(&self) -> crate::process::CapturedProcess {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(pid) = std::fs::read_to_string(self.root.path().join("entered"))
                .ok()
                .and_then(|raw| raw.trim().parse::<u32>().ok())
            {
                let birth = crate::process::process_birth_identity(pid)
                    .unwrap()
                    .unwrap();
                return crate::process::CapturedProcess::capture(pid, &birth)
                    .unwrap()
                    .unwrap();
            }
            assert!(Instant::now() < deadline, "reset fixture did not enter");
            std::thread::yield_now();
        }
    }

    fn release(&self) {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(nix::libc::O_NONBLOCK)
                .open(self.root.path().join("release"))
            {
                Ok(mut file) => {
                    file.write_all(b"continue\n").unwrap();
                    return;
                }
                Err(error) if error.raw_os_error() == Some(nix::libc::ENXIO) => {
                    assert!(
                        Instant::now() < deadline,
                        "reset fixture did not open its gate"
                    );
                    std::thread::yield_now();
                }
                Err(error) => panic!("cannot release reset: {error}"),
            }
        }
    }
}

#[test]
#[serial_test::serial]
fn a_superseded_queued_reset_never_executes() {
    let _home = crate::session::test_support::isolate_app_dir();
    let fixture = FunnelFixture::new();
    let mut jobs = ServeJobs::default();
    let (submitter, gate) = gated(&mut jobs, Held::Providers);
    let blocker = submitter.request(1, Job::Providers);
    gate.entered(Held::Providers);
    let mut view = ServeView::with_state(error_state(), submitter);
    view.target = Some(crate::cli::serve::tui_control_target().unwrap());
    view.handle_key(key('R'));
    view.handle_key(enter());
    assert!(
        view.pending
            .as_ref()
            .is_some_and(|pending| { matches!(pending.kind, PendingJob::Reset) }),
        "R did not queue its reset before cancellation"
    );
    assert!(matches!(
        view.handle_key(KeyEvent::from(KeyCode::Esc)),
        ServeAction::Close
    ));
    drop(view);
    let mut reopened = ServeView::new(&mut jobs);
    gate.release(JobResult::Providers(
        TransportStatus::Ready,
        TransportStatus::Ready,
    ));
    wait_for(&mut reopened, |view| {
        matches!(view.state, ServeViewState::ModePicker { .. })
    });
    assert!(!fixture.root.path().join("calls").exists());
    drop(blocker);
}

#[test]
#[serial_test::serial]
fn an_admitted_reset_finishes_once_after_close_and_reopen() {
    let _home = crate::session::test_support::isolate_app_dir();
    let fixture = FunnelFixture::new();
    std::fs::write(fixture.root.path().join("spawn-descendant"), "").unwrap();
    let mut jobs = ServeJobs::default();
    let mut view = ServeView::with_state(error_state(), jobs.submitter());
    view.target = Some(crate::cli::serve::tui_control_target().unwrap());
    view.handle_key(key('R'));
    view.handle_key(enter());
    let process = fixture.entered();
    let descendant_pid = std::fs::read_to_string(fixture.root.path().join("descendant"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let birth = crate::process::process_birth_identity(descendant_pid)
        .unwrap()
        .unwrap();
    let descendant = crate::process::CapturedProcess::capture(descendant_pid, &birth)
        .unwrap()
        .unwrap();
    assert!(!process.exited().unwrap());
    assert!(!descendant.exited().unwrap());
    for _ in 0..3 {
        view.tick();
        assert!(matches!(view.handle_key(key('R')), ServeAction::Continue));
    }
    let buffer = crate::tui::dialogs::test_render::draw(110, 40, |frame, theme| {
        view.render(frame, frame.area(), theme)
    });
    let (col, row) = crate::tui::dialogs::test_render::find(&buffer, "[Esc] cancel");
    let close = view.handle_click(col, row).unwrap();
    assert!(matches!(view.handle_key(close), ServeAction::Close));
    drop(view);
    let mut reopened = ServeView::new(&mut jobs);
    assert!(!process.exited().unwrap());
    assert!(!descendant.exited().unwrap());
    assert!(!fixture.root.path().join("complete").exists());
    fixture.release();
    wait_for(&mut reopened, |view| {
        matches!(view.state, ServeViewState::ModePicker { .. })
    });
    assert!(process.exited().unwrap());
    // Only the leader is waited for; the group SIGKILL has been sent but the
    // descendant's exit completes asynchronously.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !descendant.exited().unwrap() {
        assert!(Instant::now() < deadline, "descendant was never killed");
        std::thread::yield_now();
    }
    assert_eq!(
        std::fs::read_to_string(fixture.root.path().join("calls")).unwrap(),
        "off 443\n"
    );
    assert_eq!(
        std::fs::read_to_string(fixture.root.path().join("complete")).unwrap(),
        "complete\n"
    );
}

#[test]
#[serial_test::serial]
fn a_reset_deadline_reaps_its_process_and_keeps_outcome_uncertain() {
    let _home = crate::session::test_support::isolate_app_dir();
    let fixture = FunnelFixture::new();
    let mut jobs = ServeJobs::default();
    let mut view = ServeView::with_state(error_state(), jobs.submitter());
    view.target = Some(crate::cli::serve::tui_control_target().unwrap());
    view.handle_key(key('R'));
    view.handle_key(enter());
    let process = fixture.entered();
    wait_for(&mut view, |view| view.pending.is_none());
    assert!(process.exited().unwrap());
    assert!(!fixture.root.path().join("complete").exists());
    assert!(
        matches!(&view.state, ServeViewState::Error { message, .. } if message.contains("Funnel state may have changed"))
    );
    assert!(matches!(
        view.handle_key(KeyEvent::from(KeyCode::Esc)),
        ServeAction::Close
    ));
}

#[test]
#[serial_test::serial]
fn shutdown_cancels_and_reaps_a_retained_probe_without_detaching_its_owner() {
    let _home = crate::session::test_support::isolate_app_dir();
    let fixture = FunnelFixture::new();
    std::fs::write(fixture.root.path().join("hold-probe"), "").unwrap();
    let mut jobs = ServeJobs::default();
    let view = ServeView::new(&mut jobs);
    let process = fixture.entered();
    drop(view);
    let (finished, received) = mpsc::sync_channel(1);
    let shutdown = std::thread::spawn(move || {
        jobs.shutdown();
        finished.send(()).unwrap();
    });
    received
        .recv_timeout(Duration::from_secs(2))
        .expect("Serve shutdown waited for the probe deadline");
    assert!(process.exited().unwrap());
    shutdown.join().unwrap();
}

#[test]
#[serial_test::serial]
fn provider_retry_and_refresh_use_fresh_assessments_before_launch() {
    let _home = crate::session::test_support::isolate_app_dir();
    let fixture = FunnelFixture::new();
    let mut jobs = ServeJobs::default();
    let mut view = ServeView::with_state(error_state(), jobs.submitter());
    view.target = Some(crate::cli::serve::tui_control_target().unwrap());
    view.handle_key(key('P'));
    wait_for(&mut view, |view| {
        matches!(
            view.state,
            ServeViewState::Confirm {
                selected: TunnelTransport::Cloudflare,
                tailscale: TransportStatus::Ready,
                cloudflare: TransportStatus::Ready,
                ..
            }
        )
    });
    std::fs::write(
        fixture.root.path().join("cloudflared"),
        "#!/bin/sh\nexit 1\n",
    )
    .unwrap();
    view.handle_key(key('R'));
    wait_for(&mut view, |view| {
        matches!(
            view.state,
            ServeViewState::Confirm {
                selected: TunnelTransport::Cloudflare,
                cloudflare: TransportStatus::NotInstalled,
                ..
            }
        )
    });
    assert!(matches!(
        view.handle_key(KeyEvent::from(KeyCode::Enter)),
        ServeAction::Continue
    ));
    assert!(view.take_launch().is_none());
    assert!(!view.launch_in_flight);
}

struct TestDaemon {
    _root: tempfile::TempDir,
    child: std::process::Child,
}

impl TestDaemon {
    fn new() -> Self {
        use std::os::unix::process::CommandExt;
        let root = tempfile::tempdir().unwrap();
        nix::unistd::mkfifo(
            &root.path().join("serve"),
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )
        .unwrap();
        let child = std::process::Command::new("cat")
            .arg0("aoe")
            .arg("serve")
            .current_dir(root.path())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        Self { _root: root, child }
    }

    fn publish(&mut self) -> TuiControlTarget {
        let app = crate::session::get_app_dir().unwrap();
        std::fs::write(app.join("serve.pid"), self.child.id().to_string()).unwrap();
        crate::cli::serve::wait_for_test_daemon(&mut self.child)
    }

    fn exit(&mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            _ = self.child.kill();
        }
        _ = self.child.wait();
    }
}

#[test]
#[serial_test::serial]
fn open_uses_current_credentials_without_saved_default_fallback() {
    let _home = crate::session::test_support::isolate_app_dir();
    let app = crate::session::get_app_dir().unwrap();
    let mut daemon = TestDaemon::new();
    daemon.publish();
    std::fs::write(app.join("serve.mode"), "tunnel").unwrap();
    std::fs::write(app.join("serve.url"), "https://current.invalid/").unwrap();
    save_passphrase_to_disk("previous saved default");
    for current in [Some("current runtime credential"), None] {
        remove_app_file("serve.passphrase");
        if let Some(current) = current {
            std::fs::write(app.join("serve.passphrase"), current).unwrap();
        }
        let mut jobs = ServeJobs::default();
        let mut view = ServeView::new(&mut jobs);
        wait_for(&mut view, |view| {
            matches!(
                view.state,
                ServeViewState::Active { .. } | ServeViewState::Error { .. }
            )
        });
        let ServeViewState::Active { passphrase, .. } = &view.state else {
            panic!("current Daemon was not opened");
        };
        assert_eq!(passphrase.as_deref(), current);
        assert_eq!(view.pending_passphrase, "previous saved default");
        if current.is_none() {
            crate::tui::dialogs::test_render::draw(110, 40, |frame, theme| {
                view.render(frame, frame.area(), theme)
            });
            assert!(view
                .mouse
                .borrow()
                .copies
                .iter()
                .all(|((label, _), _)| *label != "Passphrase"));
            let ServeViewState::Active { opened_at, .. } = view.state else {
                unreachable!()
            };
            std::fs::write(app.join("serve.passphrase"), "recovered runtime credential").unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let changed = view.tick();
                if let ServeViewState::Active {
                    passphrase: Some(passphrase),
                    funnel: crate::server::tunnel::FunnelReach::Ours,
                    opened_at: current_opened_at,
                    ..
                } = &view.state
                {
                    assert_eq!(passphrase, "recovered runtime credential");
                    assert_eq!(*current_opened_at, opened_at);
                    assert!(changed, "credential recovery did not request repaint");
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "published runtime credential never became available without reopening"
                );
                std::thread::yield_now();
            }
            crate::tui::dialogs::test_render::draw(110, 40, |frame, theme| {
                view.render(frame, frame.area(), theme)
            });
            assert!(view
                .mouse
                .borrow()
                .copies
                .iter()
                .any(|((label, value), _)| {
                    *label == "Passphrase" && value == "recovered runtime credential"
                }));
            assert_eq!(view.pending_passphrase, "previous saved default");
            assert_eq!(
                read_app_file("serve.saved_passphrase").as_deref(),
                Some("previous saved default")
            );
        }
    }
}

#[test]
#[serial_test::serial]
fn open_rejects_replacement_during_a_metadata_read() {
    use super::work::BEFORE_OBSERVATION_RECHECK;
    let _home = crate::session::test_support::isolate_app_dir();
    let app = crate::session::get_app_dir().unwrap();
    let mut original = TestDaemon::new();
    original.publish();
    std::fs::write(app.join("serve.mode"), "tunnel").unwrap();
    std::fs::write(app.join("serve.passphrase"), "original runtime credential").unwrap();
    std::fs::write(app.join("serve.url"), "https://original.invalid/").unwrap();
    let (entered, received) = mpsc::sync_channel(1);
    let (release, retained) = mpsc::sync_channel(1);
    let mut before_recheck: Option<Box<dyn FnOnce() + Send>> = Some(Box::new(move || {
        entered.send(()).unwrap();
        retained.recv_timeout(Duration::from_secs(10)).unwrap();
    }));
    let mut jobs = ServeJobs::default();
    let submitter = jobs.with_handler(move |job, control, runtime| {
        if matches!(job, Job::Open) {
            BEFORE_OBSERVATION_RECHECK.with(|hook| {
                *hook.borrow_mut() = before_recheck.take();
            });
        }
        run_job(job, control, runtime)
    });
    let mut view = ServeView::with_state(ServeViewState::Checking { attempt: 0 }, submitter);
    view.request(Job::Open, PendingJob::Open);
    view.state = ServeViewState::Checking {
        attempt: view.last_attempt,
    };
    received.recv_timeout(Duration::from_secs(10)).unwrap();
    original.exit();
    let mut replacement = TestDaemon::new();
    replacement.publish();
    std::fs::write(app.join("serve.mode"), "local").unwrap();
    std::fs::write(
        app.join("serve.passphrase"),
        "replacement runtime credential",
    )
    .unwrap();
    std::fs::write(app.join("serve.url"), "https://replacement.invalid/").unwrap();
    release.send(()).unwrap();
    wait_for(&mut view, |view| {
        matches!(
            view.state,
            ServeViewState::Active { .. } | ServeViewState::Error { .. }
        )
    });
    assert!(matches!(view.state, ServeViewState::Error { .. }));
    assert!(replacement.child.try_wait().unwrap().is_none());
}

#[test]
#[serial_test::serial]
fn funnel_reset_rediscovers_repaired_identity_without_replaying_the_mutation() {
    let _home = crate::session::test_support::isolate_app_dir();
    let fixture = FunnelFixture::new();
    let pid = crate::session::get_app_dir().unwrap().join("serve.pid");
    std::fs::create_dir(&pid).unwrap();
    let mut jobs = ServeJobs::default();
    let mut view = ServeView::with_state(error_state(), jobs.submitter());
    view.request(Job::ErrorContext, PendingJob::ErrorContext);
    wait_for(&mut view, |view| view.pending.is_none());
    view.handle_key(key('R'));
    view.handle_key(enter());
    wait_for(&mut view, |view| view.pending.is_none());
    assert!(view.target.is_none());
    assert!(view.control_error.is_some());
    assert!(!fixture.root.path().join("calls").exists());
    std::fs::remove_dir(&pid).unwrap();
    view.handle_key(key('R'));
    view.handle_key(enter());
    wait_for(&mut view, |_| fixture.root.path().join("entered").exists());
    let process = fixture.entered();
    for _ in 0..3 {
        view.handle_key(key('R'));
        view.tick();
    }
    fixture.release();
    wait_for(&mut view, |view| view.pending.is_none());
    assert!(process.exited().unwrap());
    assert_eq!(
        std::fs::read_to_string(fixture.root.path().join("calls")).unwrap(),
        "off 443\n"
    );
}

#[tokio::test]
#[serial_test::serial]
async fn stop_retains_the_original_retry_completion() {
    let _home = crate::session::test_support::isolate_app_dir();
    let _tools = FunnelFixture::new();
    for outcome in ["stopped", "refused", "worker-closed"] {
        let mut original = TestDaemon::new();
        let target = original.publish();
        let mut successor = (outcome == "refused").then(|| {
            original.exit();
            let mut successor = TestDaemon::new();
            successor.publish();
            successor
        });
        let (entered, ready) = mpsc::sync_channel(1);
        let (release, resume) = mpsc::sync_channel(1);
        let mut jobs = ServeJobs::default();
        let submitter = jobs.with_handler(move |job, control, runtime| {
            let retry = matches!(job, Job::Retry(_));
            let result = run_job(job, control, runtime);
            if retry {
                entered.send(()).unwrap();
                resume.recv_timeout(Duration::from_secs(10)).unwrap();
                assert!(
                    outcome != "worker-closed",
                    "controlled worker closure after stop"
                );
            }
            result
        });
        let mut view = ServeView::with_state(error_state(), submitter);
        view.target = Some(target);
        view.handle_key(key('P'));
        ready.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(original.child.try_wait().unwrap().is_some());
        let ServeAction::Stop(request) = view.handle_key(key('S')) else {
            panic!("S must retain its provider stop");
        };
        let owner = tokio::spawn(request.run(&mut jobs));
        assert!(matches!(
            view.handle_key(KeyEvent::from(KeyCode::Esc)),
            ServeAction::Close
        ));
        drop(view);
        let mut reopened = ServeView::new(&mut jobs);
        release.send(()).unwrap();
        let stopped = tokio::time::timeout(Duration::from_secs(10), owner)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            stopped.is_ok(),
            outcome == "stopped",
            "{outcome}: {stopped:?}"
        );
        wait_for(&mut reopened, |view| {
            !matches!(view.state, ServeViewState::Checking { .. })
        });
        if let Some(successor) = &mut successor {
            assert!(successor.child.try_wait().unwrap().is_none());
        }
        assert!(reopened.pending_launch.is_none());
        remove_app_file("serve.pid");
    }
}

#[tokio::test]
#[serial_test::serial]
async fn restart_preserves_a_replacement_before_any_persisted_effect() {
    let _home = crate::session::test_support::isolate_app_dir();
    let tools = FunnelFixture::new();
    for code in ['R', 'G'] {
        for replacement in ["before-confirmation", "during-assessment", "after-handoff"] {
            let mut original = TestDaemon::new();
            let target = original.publish();
            let mut successor = TestDaemon::new();
            let mut jobs = ServeJobs::default();
            let (submitter, gate) = gated(&mut jobs, Held::Restart);
            let mut state = active_state(ServeMode::Tunnel);
            if let ServeViewState::Active { transport, .. } = &mut state {
                *transport = Some(TunnelTransport::Tailscale);
            }
            let mut view = ServeView::with_state(state, submitter);
            view.target = Some(target);
            view.handle_key(key(code));
            gate.entered(Held::Restart);
            gate.release(JobResult::Restart(RestartProbe::default()));
            wait_for(&mut view, |view| view.pending_confirm.is_some());
            if replacement == "before-confirmation" {
                original.exit();
                successor.publish();
            }
            view.handle_key(enter());
            gate.entered(Held::Restart);
            if replacement == "during-assessment" {
                original.exit();
                successor.publish();
            }
            gate.release(JobResult::Restart(RestartProbe::default()));
            wait_assessment(&mut view);
            let request = view
                .take_launch()
                .expect("confirmed restart must reach its owner");
            let transaction = crate::daemon::lifecycle::Transaction::acquire()
                .await
                .unwrap();
            if replacement == "after-handoff" {
                original.exit();
                successor.publish();
            }
            remove_app_file("serve.last_port");
            save_passphrase_to_disk("fixture future default");
            let app = crate::session::get_app_dir().unwrap();
            let metadata = || {
                std::fs::read_dir(&app)
                    .unwrap()
                    .map(|entry| entry.unwrap().path())
                    .filter(|path| path.is_file())
                    .map(|path| {
                        let contents = std::fs::read(&path).unwrap();
                        (path, contents)
                    })
                    .collect::<std::collections::BTreeMap<_, _>>()
            };
            let context = request.target();
            if replacement == "during-assessment" {
                drop(view);
                view = ServeView::for_launch(
                    DashboardLaunch::Running {
                        target: context.clone(),
                        started_at: Instant::now(),
                    },
                    &mut jobs,
                );
            }
            let before = metadata();
            let mut launch = std::pin::pin!(request.run("test".to_owned(), None));
            std::future::poll_fn(|context| {
                assert!(std::future::Future::poll(launch.as_mut(), context).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
            assert_eq!(
                metadata(),
                before,
                "{code}/{replacement}: effects preceded admission"
            );
            drop(transaction);
            let failure = match tokio::time::timeout(Duration::from_secs(10), launch)
                .await
                .unwrap()
            {
                Err(failure) => failure,
                Ok(_) => panic!("stale restart unexpectedly succeeded"),
            };
            if replacement == "after-handoff" {
                drop(view);
                view = ServeView::for_launch(
                    DashboardLaunch::Failed {
                        target: context,
                        failure,
                    },
                    &mut jobs,
                );
            } else {
                view.finish_launch(Err(failure), context.observed_target);
            }
            wait_for(&mut view, |view| view.pending.is_none());
            let recovery = match replacement {
                "before-confirmation" => 'P',
                "during-assessment" => 'S',
                _ => 'R',
            };
            let mut action = view.handle_key(key(recovery));
            if recovery == 'R' {
                action = view.handle_key(enter());
            }
            match action {
                ServeAction::Stop(request) => {
                    assert!(request.run(&mut jobs).await.is_err());
                }
                ServeAction::Continue => {
                    assert!(view.pending.as_ref().is_some_and(|pending| matches!(
                        pending.kind,
                        PendingJob::Retry { .. } | PendingJob::Reset
                    )));
                    wait_for(&mut view, |view| view.pending.is_none());
                }
                _ => panic!("recovery did not reach its control owner"),
            }
            assert!(!tools.root.path().join("calls").exists());
            assert!(successor.child.try_wait().unwrap().is_none());
            assert_eq!(
                metadata(),
                before,
                "{code}/{replacement}: refusal changed persisted state"
            );
            remove_app_file("serve.pid");
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
#[serial_test::serial]
fn quitting_retains_an_admitted_direct_stop_until_physical_retirement() {
    let _home = crate::session::test_support::isolate_app_dir();
    let _tools = FunnelFixture::new();
    let mut daemon = TestDaemon::new();
    let target = daemon.publish();
    let pid = daemon.child.id();
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(pid as i32),
        nix::sys::signal::Signal::SIGSTOP,
    )
    .unwrap();
    let status_path = format!("/proc/{pid}/status");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !std::fs::read_to_string(&status_path)
        .unwrap()
        .lines()
        .any(|line| line.starts_with("State:") && line.split_whitespace().nth(1) == Some("T"))
    {
        assert!(Instant::now() < deadline, "fixture Daemon did not stop");
        std::thread::yield_now();
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let mut jobs = ServeJobs::default();
        let mut view = ServeView::with_state(active_state(ServeMode::Tunnel), jobs.submitter());
        view.target = Some(target);
        let ServeAction::Stop(request) = view.handle_key(key('S')) else {
            panic!("S did not request a direct stop");
        };
        tokio::spawn(request.run(&mut jobs));
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let status = std::fs::read_to_string(&status_path).unwrap();
            let pending =
                status
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .any(|(name, value)| {
                        matches!(name, "SigPnd" | "ShdPnd")
                            && u64::from_str_radix(value.trim(), 16).unwrap()
                                & (1 << (nix::libc::SIGTERM - 1))
                                != 0
                    });
            if pending {
                break;
            }
            assert!(Instant::now() < deadline, "Stop never sent SIGTERM");
            tokio::task::yield_now().await;
        }
        drop(view);
        jobs.shutdown();
    });
    drop(runtime);
    assert!(daemon.child.try_wait().unwrap().is_some());
    assert!(!crate::session::get_app_dir()
        .unwrap()
        .join("serve.pid")
        .exists());
}

#[tokio::test]
#[serial_test::serial]
async fn launch_control_preserves_observed_absence_after_fresh_start_refusal() {
    let _home = crate::session::test_support::isolate_app_dir();
    let tools = FunnelFixture::new();
    let app = crate::session::get_app_dir().unwrap();
    std::fs::create_dir_all(app.join("profiles/default")).unwrap();
    for recovery in ['P', 'S', 'R'] {
        let mut jobs = ServeJobs::default();
        let mut view = ServeView::settled(&mut jobs);
        assert!(matches!(view.state, ServeViewState::ModePicker { .. }));
        view.handle_key(KeyEvent::from(KeyCode::Right));
        view.handle_key(KeyEvent::from(KeyCode::Enter));
        wait_for(&mut view, |view| {
            matches!(view.state, ServeViewState::Confirm { .. })
        });
        view.handle_key(KeyEvent::from(KeyCode::Left));
        assert!(matches!(
            view.state,
            ServeViewState::Confirm {
                selected: TunnelTransport::Tailscale,
                ..
            }
        ));
        view.handle_key(KeyEvent::from(KeyCode::Enter));
        wait_assessment(&mut view);
        let request = view
            .take_launch()
            .expect("provider confirmation did not hand off startup");
        let context = request.target();
        if recovery == 'S' {
            drop(view);
            view = ServeView::for_launch(
                DashboardLaunch::Running {
                    target: context.clone(),
                    started_at: Instant::now(),
                },
                &mut jobs,
            );
        }
        let mut successor = TestDaemon::new();
        std::fs::write(app.join("serve.mode"), "tunnel").unwrap();
        std::fs::write(app.join("serve.url"), "https://fixture.tailnet.ts.net/").unwrap();
        std::fs::write(app.join("serve.passphrase"), "external fixture credential").unwrap();
        successor.publish();
        let published = ["serve.pid", "serve.mode", "serve.url", "serve.passphrase"]
            .map(|name| (name, std::fs::read(app.join(name)).unwrap()));
        let failure = match request.run("default".to_owned(), None).await {
            Err(failure) => failure,
            Ok(_) => panic!("fresh start unexpectedly replaced the external dashboard"),
        };
        if recovery == 'R' {
            drop(view);
            view = ServeView::for_launch(
                DashboardLaunch::Failed {
                    target: context,
                    failure,
                },
                &mut jobs,
            );
        } else {
            view.finish_launch(Err(failure), context.observed_target);
        }
        wait_for(&mut view, |view| view.pending.is_none());
        let mut action = view.handle_key(key(recovery));
        if recovery == 'R' {
            action = view.handle_key(enter());
        }
        match action {
            ServeAction::Stop(request) => {
                assert!(request.run(&mut jobs).await.is_err());
            }
            ServeAction::Continue => {
                assert!(view.pending.as_ref().is_some_and(|pending| matches!(
                    pending.kind,
                    PendingJob::Retry { .. } | PendingJob::Reset
                )));
                wait_for(&mut view, |view| view.pending.is_none());
            }
            _ => panic!("fresh-start recovery did not reach its control owner"),
        }
        assert!(successor.child.try_wait().unwrap().is_none());
        assert!(!tools.root.path().join("calls").exists());
        for (name, expected) in published {
            assert_eq!(std::fs::read(app.join(name)).unwrap(), expected);
        }
        successor.exit();
        for name in ["serve.pid", "serve.mode", "serve.url", "serve.passphrase"] {
            remove_app_file(name);
        }
    }
}

#[test]
#[serial_test::serial]
fn active_rereads_urls_and_funnel_state_and_keeps_the_selection() {
    use crate::server::tunnel::FunnelReach;
    let _home = crate::session::test_support::isolate_app_dir();
    let app = crate::session::get_app_dir().unwrap();
    let mut daemon = TestDaemon::new();
    let target = daemon.publish();
    std::fs::write(app.join("serve.mode"), "tailscale").unwrap();
    let publish = |token: &str, lost: Option<&str>| {
        match lost {
            Some(marker) => std::fs::write(app.join("serve.funnel"), marker).unwrap(),
            None => remove_app_file("serve.funnel"),
        }
        let loopback = format!("http://127.0.0.1:8080/?token={token}");
        let urls = match lost {
            Some(_) => format!("{loopback}\n"),
            None => format!("https://node.ts.net/?token={token}\nlocalhost\t{loopback}\n"),
        };
        std::fs::write(app.join("serve.url"), urls).unwrap();
    };
    let selected = |view: &ServeView| match &view.state {
        ServeViewState::Active {
            urls,
            url_index,
            funnel,
            ..
        } => (urls[*url_index].url.clone(), *funnel),
        _ => panic!("left Active"),
    };
    // Makes the next tick due for a re-read without waiting out the interval.
    let make_due = |view: &mut ServeView| {
        let past = Instant::now() - ACCESS_REFRESH;
        view.access_checked_at = Some(past);
        if let ServeViewState::Active { opened_at, .. } = &mut view.state {
            *opened_at = past;
        }
    };
    let reread = |view: &mut ServeView| {
        make_due(view);
        let due = view.access_checked_at;
        wait_for(view, |view| view.access_checked_at != due);
    };

    publish("a", None);
    let mut jobs = ServeJobs::default();
    let mut view = ServeView::with_state(active_state(ServeMode::Tunnel), jobs.submitter());
    view.target = Some(target);
    if let ServeViewState::Active { transport, .. } = &mut view.state {
        *transport = Some(TunnelTransport::Tailscale);
    }
    reread(&mut view);
    let localhost = "http://127.0.0.1:8080/?token=a".to_owned();
    if let ServeViewState::Active { url_index, .. } = &mut view.state {
        *url_index = 1;
    }
    assert_eq!(selected(&view), (localhost.clone(), FunnelReach::Ours));

    // Unchanged files keep the selection.
    reread(&mut view);
    assert_eq!(selected(&view), (localhost, FunnelReach::Ours));

    // A rotated token keeps the same labelled URL selected.
    publish("b", None);
    reread(&mut view);
    assert_eq!(
        selected(&view),
        (
            "http://127.0.0.1:8080/?token=b".to_owned(),
            FunnelReach::Ours
        )
    );

    // A takeover, then an unanswered status, then the Funnel back.
    for (marker, want) in [
        (Some("lost\n"), FunnelReach::Lost),
        (Some("unknown\n"), FunnelReach::Unknown),
    ] {
        publish("b", marker);
        reread(&mut view);
        assert_eq!(
            selected(&view),
            ("http://127.0.0.1:8080/?token=b".to_owned(), want)
        );
    }
    publish("b", None);
    reread(&mut view);
    assert_eq!(
        selected(&view),
        ("https://node.ts.net/?token=b".to_owned(), FunnelReach::Ours)
    );

    // A read between the daemon's two writes: no marker yet, but the loopback-only URL.
    std::fs::write(app.join("serve.url"), "http://127.0.0.1:8080/?token=b\n").unwrap();
    reread(&mut view);
    assert_eq!(selected(&view).1, FunnelReach::Unknown);

    // A marker that exists but can't be read isn't taken as ours.
    publish("b", None);
    std::fs::create_dir(app.join("serve.funnel")).unwrap();
    reread(&mut view);
    assert_eq!(
        selected(&view),
        (
            "https://node.ts.net/?token=b".to_owned(),
            FunnelReach::Unknown
        )
    );
    std::fs::remove_dir(app.join("serve.funnel")).unwrap();

    // A marker caught mid-write (empty) beside the old Funnel URL isn't taken as ours.
    std::fs::write(app.join("serve.funnel"), "").unwrap();
    reread(&mut view);
    assert_eq!(
        selected(&view),
        (
            "https://node.ts.net/?token=b".to_owned(),
            FunnelReach::Unknown
        )
    );
    remove_app_file("serve.funnel");

    // Right after a re-read, ticks only observe the log until the interval passes.
    for _ in 0..50 {
        view.tick();
        assert!(
            !view
                .pending
                .as_ref()
                .is_some_and(|pending| matches!(pending.kind, PendingJob::Access)),
            "re-read before the interval"
        );
    }

    // A Local daemon has no Funnel, whatever a stale file says.
    publish("b", Some("lost\n"));
    std::fs::write(app.join("serve.mode"), "local").unwrap();
    view.state = active_state(ServeMode::Local);
    reread(&mut view);
    assert_eq!(selected(&view).1, FunnelReach::Ours);
}

#[test]
#[serial_test::serial]
fn funnel_reset_turns_off_only_the_configured_port() {
    let _home = crate::session::test_support::isolate_app_dir();
    let config = crate::session::config::config_path().unwrap();
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(&config, "[serve]\nfunnel_port = \"8443\"\n").unwrap();
    let fixture = FunnelFixture::new();
    let mut jobs = ServeJobs::default();
    let mut view = ServeView::with_state(error_state(), jobs.submitter());
    view.target = Some(crate::cli::serve::tui_control_target().unwrap());
    view.handle_key(key('R'));
    view.handle_key(enter());
    let process = fixture.entered();
    fixture.release();
    wait_for(&mut view, |view| view.pending.is_none());
    assert!(process.exited().unwrap());
    assert_eq!(
        std::fs::read_to_string(fixture.root.path().join("calls")).unwrap(),
        "off 8443\n"
    );
    let ServeViewState::Error { message, .. } = &view.state else {
        panic!("reset did not end in the error view");
    };
    assert!(message.contains("--https=8443 off"), "{message}");
    assert!(!message.contains("reset"), "{message}");
}

/// A held key as a terminal reports it: the press repeated, or key-repeat events after it.
fn hold(key: KeyEvent, repeat_events: bool, count: usize) -> Vec<KeyEvent> {
    let kind = if repeat_events {
        crossterm::event::KeyEventKind::Repeat
    } else {
        crossterm::event::KeyEventKind::Press
    };
    vec![KeyEvent::new_with_kind(key.code, key.modifiers, kind); count]
}

fn reset_reply() -> JobResult {
    JobResult::Reset {
        port: Some(443),
        result: Err("fixture reset outcome unknown".to_owned()),
    }
}

/// R or G arms, and the prompt shows once the arming assessment lands. Only Enter within 3 s of
/// the prompt confirms; Enter while an assessment runs does nothing, and no prompt follows an
/// Enter until R or G checks again. Any other key cancels, and the arming key, however long it
/// is held, never confirms.
#[test]
#[serial_test::serial]
fn a_restart_and_a_new_passphrase_confirm_only_with_enter() {
    let _home = crate::session::test_support::isolate_app_dir();
    let arm = |code: char, mode: ServeMode| {
        let mut jobs = ServeJobs::default();
        let (submitter, gate) = gated(&mut jobs, Held::Restart);
        let mut view = ServeView::with_state(active_state(mode), submitter);
        view.target = Some(crate::cli::serve::tui_control_target().unwrap());
        view.handle_key(key(code));
        gate.entered(Held::Restart);
        (jobs, gate, view)
    };
    let probe = || JobResult::Restart(RestartProbe::default());

    for (code, mode) in [('R', ServeMode::Local), ('G', ServeMode::Tunnel)] {
        let (_jobs, gate, mut view) = arm(code, mode);
        gate.release(probe());
        wait_for(&mut view, |view| view.pending_confirm.is_some());
        view.handle_key(enter());
        gate.entered(Held::Restart);
        gate.release(probe());
        wait_assessment(&mut view);
        assert!(view.take_launch().is_some(), "{code} then Enter");
    }

    let (_jobs, gate, mut view) = arm('R', ServeMode::Local);
    gate.release(probe());
    wait_for(&mut view, |view| view.pending_confirm.is_some());
    view.handle_key(key('x'));
    assert!(view.pending_confirm.is_none(), "another key cancels");
    view.handle_key(enter());
    assert!(view.pending.is_none(), "Enter with nothing armed");
    assert!(view.take_launch().is_none());

    // An Enter during the first check may still be held when it lands, so the check shows its
    // effects without asking and Enter does nothing; R or G checks again, and Enter on that
    // prompt confirms. A second Enter during the confirm's re-check doesn't undo it.
    for (code, mode, landed) in [
        ('R', ServeMode::Local, RestartProbe::default()),
        (
            'R',
            ServeMode::Local,
            RestartProbe {
                port: Some(8080),
                ..RestartProbe::default()
            },
        ),
        ('G', ServeMode::Tunnel, RestartProbe::default()),
    ] {
        let action = if code == 'G' {
            PendingConfirm::NewPassphrase
        } else {
            PendingConfirm::Restart
        };
        let (_jobs, gate, mut view) = arm(code, mode);
        view.handle_key(enter());
        assert!(
            view.pending.is_some(),
            "Enter during the check cancelled it"
        );
        gate.release(JobResult::Restart(landed.clone()));
        wait_assessment(&mut view);
        assert!(
            view.pending_confirm.is_none(),
            "{code} asked after an early Enter"
        );
        assert_eq!(view.unasked, Some((action, Unasked::EarlyEnter)));
        view.handle_key(enter());
        assert!(
            !assessing(&view),
            "{code}: an early Enter's repeat confirmed"
        );
        assert!(view.take_launch().is_none(), "{code}, {landed:?}");
        view.handle_key(key(code));
        gate.entered(Held::Restart);
        gate.release(JobResult::Restart(landed.clone()));
        wait_for(&mut view, |view| view.pending_confirm.is_some());
        view.handle_key(enter());
        gate.entered(Held::Restart);
        view.handle_key(enter());
        assert!(
            view.pending.is_some(),
            "a second Enter cancelled the confirm"
        );
        gate.release(JobResult::Restart(landed.clone()));
        wait_assessment(&mut view);
        assert!(
            view.take_launch().is_some(),
            "{code} again, then Enter, {landed:?}"
        );
    }

    // The window runs from the prompt, which shows when the assessment lands, so a check held
    // past CONFIRM_TTL still leaves the full window. Each Enter is read at an explicit time.
    let asked = Instant::now();
    let landed = asked + CONFIRM_TTL + Duration::from_secs(1);
    for (after_prompt, confirms) in [
        (CONFIRM_TTL, true),
        (CONFIRM_TTL + Duration::from_millis(1), false),
    ] {
        let (_jobs, gate, mut view) = arm('R', ServeMode::Local);
        gate.release(probe());
        wait_for_at(&mut view, landed, |view| view.pending_confirm.is_some());
        assert_eq!(view.pending_confirm.map(|(_, at)| at), Some(landed));
        view.handle_key_at(enter(), landed + after_prompt);
        if confirms {
            gate.entered(Held::Restart);
            gate.release(probe());
            wait_assessment(&mut view);
            assert!(
                view.take_launch().is_some(),
                "Enter {after_prompt:?} after a late prompt"
            );
        } else {
            assert!(
                view.pending.is_none(),
                "Enter {after_prompt:?} after the prompt"
            );
            assert!(view.take_launch().is_none());
        }
    }

    for repeat_events in [false, true] {
        let (_jobs, gate, mut view) = arm('R', ServeMode::Local);
        for key in hold(key('R'), repeat_events, 5) {
            view.handle_key(key);
        }
        gate.release(probe());
        wait_for(&mut view, |view| view.pending_confirm.is_some());
        for _ in 0..3 {
            view.handle_key(hold(key('R'), repeat_events, 1)[0]);
            gate.entered(Held::Restart);
            gate.release(probe());
            wait_for(&mut view, |view| view.pending_confirm.is_some());
        }
        assert!(
            view.take_launch().is_none(),
            "held R confirmed, repeat_events={repeat_events}"
        );
    }
}

/// On a Funnel error, R arms the reset and Enter carries it out; a held R never does, and
/// Enter with nothing armed still closes.
#[test]
#[serial_test::serial]
fn a_funnel_reset_confirms_only_with_enter() {
    let _home = crate::session::test_support::isolate_app_dir();
    for repeat_events in [false, true] {
        let mut jobs = ServeJobs::default();
        let (submitter, gate) = gated(&mut jobs, Held::Reset);
        let mut view = ServeView::with_state(error_state(), submitter);
        view.target = Some(crate::cli::serve::tui_control_target().unwrap());
        for key in std::iter::once(key('R')).chain(hold(key('R'), repeat_events, 30)) {
            assert!(matches!(view.handle_key(key), ServeAction::Continue));
        }
        assert!(
            view.pending.is_none(),
            "held R reset, repeat_events={repeat_events}"
        );
        assert!(view.funnel_reset_armed.is_some());
        view.handle_key(enter());
        assert!(view
            .pending
            .as_ref()
            .is_some_and(|pending| matches!(pending.kind, PendingJob::Reset)));
        gate.entered(Held::Reset);
        gate.release(reset_reply());
        wait_for(&mut view, |view| view.pending.is_none());
    }

    let mut jobs = ServeJobs::default();
    let mut view = ServeView::with_state(error_state(), jobs.submitter());
    view.handle_key(key('R'));
    view.handle_key(key('x'));
    assert!(view.funnel_reset_armed.is_none(), "another key cancels");
    assert!(matches!(view.handle_key(enter()), ServeAction::Close));
    assert!(view.pending.is_none());

    // Stop ends the arm, so a Stop that fails at once leaves Enter closing, not resetting.
    for refused in [false, true] {
        let mut jobs = ServeJobs::default();
        let mut view = ServeView::with_state(error_state(), jobs.submitter());
        if !refused {
            view.target = Some(crate::cli::serve::tui_control_target().unwrap());
        }
        view.handle_key(key('R'));
        if refused {
            assert!(matches!(
                view.handle_key(key('S')),
                ServeAction::StopOwnedLaunch
            ));
            view.refuse_stop();
        } else {
            assert!(matches!(view.handle_key(key('S')), ServeAction::Stop(_)));
            view.finish_stop(Err("stop failed".to_owned()));
        }
        assert!(
            matches!(view.handle_key(enter()), ServeAction::Close),
            "refused={refused}"
        );
        assert!(view.pending.is_none(), "refused={refused}");
    }
}

#[test]
fn c_or_a_click_copies_the_link_only_while_its_row_shows() {
    use crate::tui::dialogs::test_render::{draw, find, text};
    let link = "https://host.tailnet.ts.net/login#code=BCDF-GHJK";
    let mut jobs = ServeJobs::default();
    let (to_clipboard, clipboard) = mpsc::channel();
    let submitter = jobs.with_handler(move |job, _, _| match job {
        Job::Copy(label, value) => {
            to_clipboard.send(value).expect("test reads copied link");
            JobResult::CopyFeedback(format!("{label}: Copied"))
        }
        _ => JobResult::Failed("only a copy was expected".to_owned()),
    });
    let mut view = ServeView::with_state(active_state(ServeMode::Tunnel), submitter);
    let screen = |view: &ServeView, width, height| {
        draw(width, height, |frame, theme| {
            view.render(frame, frame.area(), theme)
        })
    };
    view.device = DeviceStep::Code {
        code: "BCDF-GHJK".to_owned(),
        link: link.to_owned(),
        address: "https://host.tailnet.ts.net".to_owned(),
    };
    for width in [110, 40] {
        let (col, row) = find(&screen(&view, width, 40), "Link: press C to copy");
        for pressed in [Some('c'), Some('C'), None] {
            match pressed {
                Some(c) => assert!(matches!(view.handle_key(key(c)), ServeAction::Continue)),
                None => assert!(view.handle_click(col + 8, row).is_none()),
            }
            wait_for_at(&mut view, Instant::now(), |view| view.copied.is_some());
            assert_eq!(
                view.copied.take().map(|(message, _)| message),
                Some("Link: Copied".to_owned())
            );
            assert_eq!(clipboard.try_recv().as_deref(), Ok(link), "{pressed:?}");
        }
    }

    view.show_help = true;
    for (width, height) in [(80, 24), (62, 28), (61, 24)] {
        let help = text(&screen(&view, width, height));
        for line in ["Copy the link, while a code", "Press any key to close"] {
            assert!(help.contains(line), "{help}");
        }
    }
    view.handle_key(key('c'));
    assert!(!view.show_help && view.pending.is_none());

    view.device = DeviceStep::Asking {
        id: "one".to_owned(),
        number: 47,
        device: "Safari · iOS".to_owned(),
        ip: "203.0.113.7".to_owned(),
    };
    assert!(!text(&screen(&view, 110, 40)).contains("Link: "));
    view.handle_key(key('c'));
    assert!(view.pending.is_none());
}
