//! Migration v085: delete the persisted `runtime_filter` again. Core's events
//! without a target of their own now log as `aoe_core`, which a saved filter
//! does not name; boot re-derives it from config.

pub fn run() -> anyhow::Result<()> {
    super::v053_runtime_filter_reset::run()
}
