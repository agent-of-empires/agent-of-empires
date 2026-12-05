//! Shared browser and system link launching.

use std::io::Write;

/// Test hook: a file to append opened URLs to instead of launching a browser.
/// Unset in normal runs.
const OPEN_URL_TO_ENV: &str = "AOE_OPEN_URL_TO";

/// Open `url` in the user's browser. Refuse an unreachable browser before
/// spawning a helper that can fail after returning control to the caller.
pub(crate) fn open_url(url: &str) -> std::io::Result<()> {
    if let Some(done) = intercept_or_refuse(url) {
        return done;
    }
    webbrowser::open(url)
}

/// Open a non-web `url` with the app registered for its scheme, under the same
/// test hook and reachability rule as [`open_url`]. The caller decides which
/// schemes are allowed; `webbrowser` only launches browsers.
///
/// The opener is reaped off the calling thread, and its exit status arrives on
/// the returned receiver: a scheme with no registered app shows up only there.
/// `None` when the test hook recorded the URL instead.
pub(crate) fn open_with_system(
    url: &str,
) -> std::io::Result<Option<std::sync::mpsc::Receiver<std::process::ExitStatus>>> {
    // A leading `-` would reach the opener as an option.
    if !url.starts_with(|c: char| c.is_ascii_alphabetic()) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a URL",
        ));
    }
    if let Some(done) = intercept_or_refuse(url) {
        return done.map(|()| None);
    }
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let mut child = std::process::Command::new(opener)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        if let Ok(status) = child.wait() {
            let _ = tx.send(status);
        }
    });
    Ok(Some(rx))
}

/// The `AOE_OPEN_URL_TO` record, or the refusal when nothing the user could see
/// would open; `None` when the caller should go ahead and launch.
fn intercept_or_refuse(url: &str) -> Option<std::io::Result<()>> {
    if let Ok(path) = std::env::var(OPEN_URL_TO_ENV) {
        let written = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .and_then(|mut f| writeln!(f, "{url}"));
        return Some(written);
    }
    if !browser_reachable() {
        return Some(Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "no browser you could see from here",
        )));
    }
    None
}

/// Whether launching a browser here would put it in front of the user.
fn browser_reachable() -> bool {
    // `BROWSER` and `DISPLAY` only mean anything where the launcher reads them.
    // `webbrowser`'s unix backend tries `$BROWSER` first; its macOS backend goes
    // straight to `NSWorkspace` and reads neither, so honoring them there would
    // wave through an SSH session that then opens a browser on the remote Mac
    // and report it as a success the user never sees.
    let launcher_reads_env = cfg!(all(unix, not(target_os = "macos")));
    if launcher_reads_env && std::env::var_os("BROWSER").is_some() {
        return true;
    }
    // In an SSH session the user is elsewhere. X11 forwarding is the exception:
    // it puts the display back on their own machine, and only where the
    // launcher actually targets that display.
    if std::env::var_os("SSH_CONNECTION").is_some() || std::env::var_os("SSH_TTY").is_some() {
        return launcher_reads_env && std::env::var_os("DISPLAY").is_some();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        // A bare Linux server has an `xdg-open` that spawns fine and then fails
        // for want of a display.
        std::env::var_os("DISPLAY").is_some()
            || std::env::var_os("WAYLAND_DISPLAY").is_some()
            || std::env::var_os("WSL_DISTRO_NAME").is_some()
    }
    #[cfg(not(all(unix, not(target_os = "macos"))))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;

    fn clear_environment() -> crate::session::test_support::EnvGuard {
        crate::session::test_support::EnvGuard::unset(&[
            OPEN_URL_TO_ENV,
            "BROWSER",
            "SSH_CONNECTION",
            "SSH_TTY",
            "DISPLAY",
            "WAYLAND_DISPLAY",
        ])
    }

    /// `webbrowser::open` returns as soon as it can spawn a helper, so an
    /// unreachable browser used to be reported as a successful open while
    /// nothing happened. The caller shows the user what actually occurred, so
    /// this has to refuse rather than optimistically succeed.
    #[test]
    #[serial]
    fn refuses_when_no_browser_could_reach_the_user() {
        let _guard = clear_environment();

        // Over SSH the user is at another machine entirely.
        std::env::set_var("SSH_CONNECTION", "10.0.0.1 22 10.0.0.2 22");
        assert!(
            !browser_reachable(),
            "ssh with no display cannot reach them"
        );

        // The rest only holds where the launcher reads these at all, which is
        // the unix backend. macOS has its own test below.
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            // ...unless X11 forwarding puts the display back on their machine.
            std::env::set_var("DISPLAY", "localhost:10.0");
            assert!(browser_reachable(), "forwarded display reaches them");
            std::env::remove_var("DISPLAY");

            // An explicit BROWSER is a deliberate choice; honor it.
            std::env::set_var("BROWSER", "my-forwarder");
            assert!(browser_reachable(), "an explicit BROWSER wins");
        }
    }

    /// On macOS the launcher goes straight to `NSWorkspace` and reads neither
    /// `BROWSER` nor `DISPLAY`, so honoring them there would wave through an
    /// SSH session and open a browser on the remote machine.
    #[test]
    #[serial]
    #[cfg(target_os = "macos")]
    fn macos_ignores_env_hints_its_launcher_never_reads() {
        let _guard = clear_environment();
        std::env::set_var("SSH_CONNECTION", "10.0.0.1 22 10.0.0.2 22");
        std::env::set_var("BROWSER", "my-forwarder");
        assert!(
            !browser_reachable(),
            "BROWSER is not read by the macOS launcher"
        );
        std::env::set_var("DISPLAY", "localhost:10.0");
        assert!(
            !browser_reachable(),
            "DISPLAY is not read by the macOS launcher"
        );
    }

    /// The refusal must be an error, so the caller falls back rather than
    /// telling the user a link opened.
    #[test]
    #[serial]
    fn unreachable_browser_is_an_error_not_a_silent_success() {
        let _guard = clear_environment();
        std::env::set_var("SSH_CONNECTION", "10.0.0.1 22 10.0.0.2 22");
        // No AOE_OPEN_URL_TO, so this takes the real path; it must refuse
        // before reaching `webbrowser`, which would spawn something.
        let err = open_url("https://example.com").expect_err("must not report success");
        assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
        let err = open_with_system("vscode://file/x").expect_err("must not report success");
        assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
    }

    #[test]
    #[serial]
    fn redirect_appends_each_url_when_env_set() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("opened.txt");
        let _env = crate::session::test_support::EnvGuard::set(&[(OPEN_URL_TO_ENV, &path)]);
        open_url("https://example.com/pr/1").unwrap();
        open_url("https://example.com/pr/2").unwrap();
        assert!(open_with_system("vscode://file/x").unwrap().is_none());
        assert!(open_with_system("-a Calculator").is_err());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "https://example.com/pr/1\nhttps://example.com/pr/2\nvscode://file/x\n"
        );
    }
}
