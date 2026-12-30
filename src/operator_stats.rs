use soulsteads_harness::{
    config::Loaded,
    events::now_ms,
    journal::{stats, SessionStore},
    HarnessError,
};
use std::path::{Path, PathBuf};

#[derive(clap::Args)]
pub(crate) struct Args {
    /// Project workspace, inside the configured grant.
    #[arg(long, conflicts_with = "all_projects")]
    workspace: Option<PathBuf>,
    /// Include every project stored for this agent, including archived sessions.
    #[arg(long)]
    all_projects: bool,
    /// Use records from the last N 24-hour periods.
    #[arg(long, value_parser = clap::value_parser!(u16).range(1..=36500))]
    days: Option<u16>,
    /// Show a breakdown by provider-reported model ID.
    #[arg(long)]
    models: bool,
    /// Show results by tool name.
    #[arg(long)]
    tools: bool,
    /// Maximum rows in each breakdown.
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u16).range(1..=100))]
    limit: u16,
    /// Print structured JSON instead of the terminal summary.
    #[arg(long)]
    pub(crate) json: bool,
}

pub(crate) fn run(loaded: &Loaded, home: &Path, args: &Args) -> Result<(), HarnessError> {
    let project = if args.all_projects {
        None
    } else {
        crate::session_catalog::project(loaded, args.workspace.as_deref())?
    };
    let through_ms = now_ms();
    let store = SessionStore::new(home, &loaded.config.agent.id);
    let report = stats::collect(
        &store,
        &stats::Options {
            project: project.as_deref(),
            all_projects: args.all_projects,
            from_ms: args
                .days
                .map(|days| through_ms.saturating_sub(u128::from(days) * 86_400_000)),
            through_ms,
            models: args.models,
            tools: args.tools,
            limit: usize::from(args.limit),
        },
    )?;
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report)
                .map_err(|error| HarnessError::Journal(error.to_string()))?
        );
    } else {
        show(&report);
    }
    Ok(())
}

fn show(report: &stats::Report) {
    let scope = if report.all_projects {
        "All projects for this agent"
    } else {
        "Current project"
    };
    println!("{scope}");
    println!(
        "{} sessions · {} runs started · {} runs finished",
        report.sessions, report.runs_started, report.runs_finished
    );
    println!(
        "{} recorded model responses · {} with missing usage",
        report.usage.requests, report.usage.unknown_requests
    );
    println!(
        "Provider-reported tokens  {} input · {} output",
        report.usage.prompt_tokens, report.usage.completion_tokens
    );
    let waits = &report.approval_waits;
    if waits.requests > 0 {
        let total = waits
            .total_ms
            .map_or_else(|| "unknown".into(), |ms| format!("{ms} ms"));
        println!(
            "Approval waits  {} measured of {} recorded requests · observed total {total}",
            waits.measured, waits.requests
        );
    }
    let tools = &report.tool_counts;
    println!("Tool attempts  {} total · {} successful · {} errors · {} cancelled · {} uncertain · {} without a result · {} other",
        tools.attempts, tools.ok, tools.error, tools.cancelled, tools.uncertain,
        tools.missing_result, tools.other_result);
    if report.runs_with_unknown_usage_tail > 0 || report.provider_failures_without_usage > 0 {
        println!("Usage gaps  {} runs with an unknown tail · {} terminal provider failures without usage",
            report.runs_with_unknown_usage_tail, report.provider_failures_without_usage);
    }
    if report.unfinished_compaction_reservations > 0
        || report.compactions_without_decoded_response > 0
    {
        println!(
            "Compaction gaps  {} pending or interrupted · {} finished without a decoded response",
            report.unfinished_compaction_reservations, report.compactions_without_decoded_response
        );
    }
    let coverage = &report.coverage;
    if coverage.skipped_unreadable > 0 || coverage.skipped_live > 0 || coverage.scan_limited {
        println!(
            "Partial journal scan  {} checked · {} live · {} unreadable or oversized",
            coverage.journals_seen, coverage.skipped_live, coverage.skipped_unreadable
        );
        if coverage.scan_limited {
            println!("Journal scan limit reached");
        }
    }
    if let Some(rows) = &report.models {
        println!("\nServed models");
        for row in rows {
            println!(
                "  {}  {} responses · {} input · {} output · {} with missing usage",
                row.served_model.as_deref().unwrap_or("(unreported)"),
                row.usage.requests,
                row.usage.prompt_tokens,
                row.usage.completion_tokens,
                row.usage.unknown_requests
            );
        }
        if report.omitted_model_groups > 0 {
            println!("  {} more model groups", report.omitted_model_groups);
        }
    }
    if let Some(rows) = &report.tools {
        println!("\nTools");
        for row in rows {
            let counts = &row.counts;
            println!("  {}  {} attempts · {} successful · {} errors · {} cancelled · {} uncertain · {} without a result · {} other",
                row.tool.as_deref().unwrap_or("(unreported)"),
                counts.attempts, counts.ok, counts.error, counts.cancelled, counts.uncertain,
                counts.missing_result, counts.other_result);
        }
        if report.omitted_tool_groups > 0 {
            println!("  {} more tool groups", report.omitted_tool_groups);
        }
    }
}
