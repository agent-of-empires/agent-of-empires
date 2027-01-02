//! `aoe stats`: agent usage and cost from the Daemon's per-turn history.

use anyhow::Result;
use clap::Args;
use reqwest::Method;

use crate::process::usage::{format_cost, UsageStats};

#[derive(Args)]
pub struct StatsArgs {
    /// Group by day, folder, model or agent
    #[arg(long, default_value = "day", value_parser = ["day", "folder", "model", "agent"])]
    pub by: String,

    /// Only count turns on or after this date (YYYY-MM-DD, UTC)
    #[arg(long)]
    pub since: Option<String>,

    /// Output as JSON
    #[arg(long)]
    pub json: bool,
}

pub async fn run(args: StatsArgs) -> Result<()> {
    let mut path = format!("/api/system/usage?by={}", args.by);
    if let Some(since) = &args.since {
        path.push_str(&format!("&since={since}"));
    }
    let value = super::daemon_client()
        .await?
        .mutate(Method::GET, &path, None)
        .await?;
    let stats: UsageStats = serde_json::from_value(value)?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&stats)?);
        return Ok(());
    }
    print_table(&stats);
    Ok(())
}

fn print_table(stats: &UsageStats) {
    println!("By {}", stats.by.as_str());
    println!(
        "{:<28} {:>6} {:>10} {:>10} {:>10} {:>10} {:>10}  Reported cost",
        "Key", "Turns", "Input", "Output", "Reasoning", "Cached R", "Cached W"
    );
    for row in &stats.rows {
        let costs = if row.costs.is_empty() {
            "?".to_string()
        } else {
            row.costs
                .iter()
                .map(format_cost)
                .collect::<Vec<_>>()
                .join(", ")
        };
        println!(
            "{:<28} {:>6} {:>10} {:>10} {:>10} {:>10} {:>10}  {}",
            row.key,
            row.turns,
            row.tokens.input_tokens,
            row.tokens.output_tokens,
            row.tokens.reasoning_tokens,
            row.tokens.cached_read_tokens,
            row.tokens.cached_write_tokens,
            costs
        );
    }
    if !stats.costs.is_empty() {
        let total = stats
            .costs
            .iter()
            .map(format_cost)
            .collect::<Vec<_>>()
            .join(", ");
        println!("Total reported cost: {total}");
    }
}
