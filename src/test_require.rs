//! Missing-tool handling for tests: skip locally, fail when `AOE_REQUIRE_TOOLS=1`.

const REQUIRE_VAR: &str = "AOE_REQUIRE_TOOLS";

/// Report a test as skipped because `reason` (a missing tool) blocks it. Panics instead when
/// `AOE_REQUIRE_TOOLS=1`, so CI cannot pass with tests that silently did not run. The caller
/// returns after this call.
pub fn skip_or_fail(reason: &str) {
    fail_if_required(reason);
    eprintln!("Skipping test: {reason}");
}

/// Panic with `reason` when `AOE_REQUIRE_TOOLS=1`; for callers that report the skip themselves.
pub fn fail_if_required(reason: &str) {
    panic_if_required(std::env::var(REQUIRE_VAR).ok().as_deref(), reason);
}

fn panic_if_required(require: Option<&str>, reason: &str) {
    if require == Some("1") {
        panic!("{reason} ({REQUIRE_VAR}=1 forbids skipping)");
    }
}

#[cfg(test)]
mod tests {
    use super::panic_if_required;

    #[test]
    fn panics_only_when_tools_are_required() {
        panic_if_required(None, "tmux not available");
        panic_if_required(Some("0"), "tmux not available");
        let err = std::panic::catch_unwind(|| panic_if_required(Some("1"), "tmux not available"))
            .unwrap_err();
        let message = err.downcast_ref::<String>().expect("string panic");
        assert!(message.contains("tmux not available"), "{message}");
    }
}
