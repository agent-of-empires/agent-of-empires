//! The failover pool as a preference order (`acp.rate_limit_prefer_first_account`).

use crate::session::config::Config;
use crate::session::Instance;

/// Whether sessions on a pool account are placed on the first free one.
pub(crate) fn prefers_first_account(config: &Config) -> bool {
    config.acp.rate_limit_failover && config.acp.rate_limit_prefer_first_account
}

fn pool(config: &Config) -> &[String] {
    if prefers_first_account(config) {
        &config.acp.rate_limit_failover_accounts
    } else {
        &[]
    }
}

/// The built-in agent `name` runs, or `name` itself when it resolves to none.
fn family<'a>(config: &'a Config, name: &'a str) -> &'a str {
    crate::agents::get_agent(name)
        .or_else(|| {
            config
                .session
                .agent_detect_as
                .get(name)
                .and_then(|base| crate::agents::get_agent(base))
        })
        .map_or(name, |agent| agent.name)
}

/// The pool member that stands for `tool`'s agent as a whole, so choosing it lets the order
/// pick the account: its first built-in agent, else its first account. `None` when `tool` is
/// not in the pool.
pub(crate) fn pool_entry<'a>(config: &'a Config, tool: &str) -> Option<&'a str> {
    let pool = pool(config);
    let tool = pool.iter().find(|name| *name == tool)?;
    let family = family(config, tool);
    let members = || {
        pool.iter()
            .filter(move |name| self::family(config, name) == family)
    };
    members()
        .find(|name| crate::agents::get_agent(name).is_some())
        .or_else(|| members().next())
        .map(String::as_str)
}

/// Whether choosing `tool` pins a session to it: a pool account other than its agent's
/// [`pool_entry`].
pub(crate) fn pins(config: &Config, tool: &str) -> bool {
    pool_entry(config, tool).is_some_and(|entry| entry != tool)
}

/// Whether `tool` is in the pool.
pub(crate) fn is_pooled(config: &Config, tool: &str) -> bool {
    pool(config).iter().any(|name| name == tool)
}

/// Whether the pool order, not the user, picks `row`'s account. Plugin-created sessions keep
/// theirs, and so does a fork or import until its conversation is seeded on that account.
pub(crate) fn is_pool_managed(config: &Config, row: &Instance) -> bool {
    row.is_structured()
        && !row.account_pinned
        && row.created_by_plugin.is_none()
        && row.fork_pending.is_none()
        && row.import_pending.is_none()
        && is_pooled(
            config,
            crate::session::conversation_carry::running_account(row),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(failover: bool, prefer: bool, pool: &[&str]) -> Config {
        let mut config = Config::default();
        config.acp.rate_limit_failover = failover;
        config.acp.rate_limit_prefer_first_account = prefer;
        config.acp.rate_limit_failover_accounts =
            pool.iter().map(|name| name.to_string()).collect();
        config.session.agent_detect_as = ["claude-1", "claude-2", "claude-a", "claude-b"]
            .into_iter()
            .map(|name| (name.to_owned(), "claude".to_owned()))
            .collect();
        config
    }

    #[test]
    fn naming_a_pool_account_pins_except_for_its_agents_entry_and_only_with_both_settings() {
        let pool = ["claude-1", "claude", "claude-2"];
        for (failover, prefer) in [(false, false), (true, false), (false, true)] {
            let config = config(failover, prefer, &pool);
            assert!(!pins(&config, "claude-1"));
            assert_eq!(pool_entry(&config, "claude-1"), None);
        }
        for (pool, entries, pinning) in [
            (&pool[..], &["claude"][..], &["claude-1", "claude-2"][..]),
            (
                &["claude-a", "claude-b"][..],
                &["claude-a"][..],
                &["claude-b"][..],
            ),
            (
                &["claude-a", "claude-b", "codex"][..],
                &["claude-a", "codex"][..],
                &["claude-b"][..],
            ),
        ] {
            let config = config(true, true, pool);
            assert!(pinning.iter().all(|name| pins(&config, name)), "{pool:?}");
            assert!(entries.iter().all(|name| !pins(&config, name)), "{pool:?}");
            assert_eq!(
                pool_entry(&config, pinning[0]),
                Some(entries[0]),
                "{pool:?}"
            );
            assert!(!pins(&config, "claude-3"));
        }
    }

    #[test]
    fn sessions_that_keep_their_account_are_not_pool_managed() {
        let config = config(true, true, &["claude-1", "claude"]);
        let mut row = Instance::new("pinned", "/tmp");
        row.tool = "claude-1".into();
        row.view = crate::session::View::Structured;
        assert!(is_pool_managed(&config, &row));
        let kept: [fn(&mut Instance); 4] = [
            |row| row.account_pinned = true,
            |row| row.created_by_plugin = Some("cron".into()),
            |row| row.fork_pending = Some("parent".into()),
            |row| row.import_pending = Some(true),
        ];
        for (case, keep) in kept.into_iter().enumerate() {
            let mut kept = row.clone();
            keep(&mut kept);
            assert!(!is_pool_managed(&config, &kept), "case {case}");
        }
    }
}
