// Shared by build.rs and aoe-core/build.rs; dependency-free.

/// GNU ld can fail to link the arm64 debug test binary (#7085) and needs minutes for it,
/// so use the lld that ships with the toolchain, as rustc already does on x86_64.
/// A linker chosen by the user wins, and a failed probe keeps the default linker.
fn use_bundled_lld_on_arm64_linux() {
    use std::path::{Path, PathBuf};
    use std::process::Command;

    let env = |key| std::env::var(key).unwrap_or_default();

    let target = env("TARGET");
    if target != "aarch64-unknown-linux-gnu" || env("PROFILE") == "release" {
        return;
    }

    let rustflags = env("CARGO_ENCODED_RUSTFLAGS");
    let picks_linker = ["linker", "fuse-ld", "ld-path", "-B"]
        .iter()
        .any(|option| rustflags.contains(option));
    if picks_linker || std::env::var_os("RUSTC_LINKER").is_some() {
        return;
    }

    let rustc = env("RUSTC");
    let Ok(sysroot) = Command::new(&rustc).args(["--print", "sysroot"]).output() else {
        return;
    };
    let lld_dir = Path::new(String::from_utf8_lossy(&sysroot.stdout).trim())
        .join("lib/rustlib")
        .join(env("HOST"))
        .join("bin/gcc-ld");
    let lld = lld_dir.join("ld.lld");
    if !lld.exists() {
        return;
    }

    let link_args = [format!("-B{}", lld_dir.display()), "-fuse-ld=lld".into()];
    let out_dir = PathBuf::from(env("OUT_DIR"));
    let source = out_dir.join("lld_probe.rs");
    std::fs::write(&source, "fn main() {}").expect("Failed to write linker probe");
    let probe = Command::new(&rustc)
        .arg(&source)
        .arg("-o")
        .arg(out_dir.join("lld_probe"))
        .args(["--target", &target])
        .args(rustflags.split('\x1f').filter(|flag| !flag.is_empty()))
        .args(link_args.iter().map(|arg| format!("-Clink-arg={arg}")))
        .output();
    if !probe.is_ok_and(|out| out.status.success()) {
        return;
    }

    // Rerun when the toolchain moves, so a stale path never reaches the linker.
    println!("cargo:rerun-if-changed={}", lld.display());
    for arg in link_args {
        println!("cargo:rustc-link-arg={arg}");
    }
}
