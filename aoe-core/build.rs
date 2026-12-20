// The first is shared with `tests/integration/build_version_rerun.rs`, the second with the root's `build.rs`.
include!("../build_git_watch.rs");
include!("../build_linker.rs");

fn main() {
    emit_build_version();
    use_bundled_lld_on_arm64_linux();
}

/// `AOE_BUILD_VERSION` lets the daemon detect a worker running an older binary. First hit
/// wins: env override, `GITHUB_SHA`, local git sha plus a coarse dirty flag, then
/// `CARGO_PKG_VERSION`.
fn emit_build_version() {
    if !stamps_git(&std::env::var("PROFILE").unwrap_or_default()) {
        // Mask an exported AOE_BUILD_VERSION so `option_env!` cannot see it.
        println!("cargo:rustc-env=AOE_BUILD_VERSION=");
        return;
    }
    let repo_dir = std::path::Path::new(".");

    for path in git_watch_paths(repo_dir) {
        println!("cargo:rerun-if-changed={path}");
    }
    println!("cargo:rerun-if-env-changed=AOE_BUILD_VERSION");
    println!("cargo:rerun-if-env-changed=GITHUB_SHA");

    let pkg_version = std::env::var("CARGO_PKG_VERSION").unwrap_or_default();

    let build_version = if let Ok(explicit) = std::env::var("AOE_BUILD_VERSION") {
        explicit
    } else if let Ok(sha) = std::env::var("GITHUB_SHA") {
        let short: String = sha.chars().take(12).collect();
        format!("{pkg_version}+g{short}")
    } else if let Some(short) = git_short_sha(&mut build_git_command(repo_dir)) {
        let dirty = git_is_dirty(&mut build_git_command(repo_dir));
        format!(
            "{pkg_version}+g{short}{}",
            if dirty { "-dirty" } else { "" }
        )
    } else {
        pkg_version
    };

    println!("cargo:rustc-env=AOE_BUILD_VERSION={build_version}");
}

fn git_short_sha(cmd: &mut std::process::Command) -> Option<String> {
    let out = cmd
        .args(["rev-parse", "--short=12", "HEAD"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let sha = String::from_utf8(out.stdout).ok()?.trim().to_string();
    if sha.is_empty() {
        None
    } else {
        Some(sha)
    }
}

fn git_is_dirty(cmd: &mut std::process::Command) -> bool {
    match cmd.args(["status", "--porcelain"]).output() {
        Ok(out) => out.status.success() && !out.stdout.is_empty(),
        Err(_) => false,
    }
}
