//! Terminal and local-file renderers over the same redacted goal projection.

use crate::GoalStatusFormat;
use chrono::{DateTime, Utc};
use soulsteads_harness::goal::WorkboardGoalConfig;
use soulsteads_harness::journal::{
    goal_inspection::{disposition_label, Entry, Inspection},
    SessionStore,
};
use soulsteads_harness::HarnessError;
use std::fmt::Write as _;
use std::io::Write as _;

const FRESHNESS: &str =
    "Historical snapshot. Generate it again for the same session to see later recorded progress.";
const ROLES: &str =
    "Workboard reviewer identity and submission details are unavailable in the local record.";
const SEPARATE: &str =
    "Child outcomes describe local execution. Independent goal verification is shown above.";

pub(crate) fn write(
    owner: &str,
    session: &str,
    snapshot: &Inspection,
    format: GoalStatusFormat,
) -> Result<(), HarnessError> {
    let page = render(owner, session, snapshot, format, true);
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(page.as_bytes())?;
    stdout.flush()?;
    Ok(())
}

/// Follow changes to the same read-only, redacted local inspection. The
/// generated-at timestamp deliberately does not cause a duplicate snapshot.
/// No writer lock is held across polls and no external verifier is contacted.
pub(crate) async fn watch_text(
    store: &SessionStore,
    owner: &str,
    session: &str,
    config: Option<&WorkboardGoalConfig>,
    watch_secs: u64,
) -> Result<(), HarnessError> {
    use std::time::Duration;
    use tokio::time::{sleep_until, Instant};
    let deadline = Instant::now() + Duration::from_secs(watch_secs);
    let mut previous = None;
    loop {
        let snapshot = store.inspect_goal(session, config)?;
        let stable = render(owner, session, &snapshot, GoalStatusFormat::Text, false);
        if previous.as_ref() != Some(&stable) {
            write(owner, session, &snapshot, GoalStatusFormat::Text)?;
            previous = Some(stable);
        }
        if (!snapshot.missing_records && snapshot.progress.disposition.terminal())
            || Instant::now() >= deadline
        {
            return Ok(());
        }
        sleep_until((Instant::now() + Duration::from_millis(250)).min(deadline)).await;
    }
}

fn render(
    owner: &str,
    session: &str,
    snapshot: &Inspection,
    format: GoalStatusFormat,
    include_capture_time: bool,
) -> String {
    let disposition = disposition_label(snapshot.progress.disposition);
    let heading = if snapshot.missing_records {
        "Incomplete snapshot"
    } else {
        disposition
    };
    let coverage = format!(
        "Some journal records were omitted from this snapshot. Last goal disposition in the available records: {disposition}."
    );
    let issue = match (&snapshot.issue, &snapshot.issue_readback) {
        _ if snapshot.local_artifact_recorded => {
            "Local artifact digest evidence (value withheld)".into()
        }
        (Some(issue), Some(readback)) => {
            let correction = if readback.correction_selected {
                " · correction selected at this revision"
            } else {
                ""
            };
            format!(
                "{issue} · revision {} · {}{correction}",
                readback.revision, readback.stage
            )
        }
        (Some(issue), None) => {
            format!("{issue} · no revision available from the latest verifier record")
        }
        (None, _) => "Original verifier binding unavailable".into(),
    };
    let (issue_label, verification_label) =
        if snapshot.local_artifact_recorded || snapshot.issue.is_none() {
            (
                "Recorded verifier scope",
                if snapshot.missing_records {
                    "Verification in available records"
                } else {
                    "Verification"
                },
            )
        } else if snapshot.missing_records {
            (
                "Workboard issue in available records",
                "Verification in available records",
            )
        } else {
            ("Latest recorded Workboard issue", "Verification")
        };
    let status = [
        ("Run state", snapshot.activity),
        ("Writer lock", snapshot.writer),
        ("Recorded reason", snapshot.reason),
        (issue_label, issue.as_str()),
        ("Next actor", snapshot.next_actor),
        ("Next action", snapshot.next_action),
        (verification_label, snapshot.verification),
        ("Execution eligibility", snapshot.eligibility),
    ];
    let evidence = [
        (
            "Generated",
            if include_capture_time {
                timestamp(Some(snapshot.captured_at_ms))
            } else {
                String::new()
            },
        ),
        (
            "Latest activity",
            timestamp(snapshot.entries.back().map(|event| event.at_ms)),
        ),
        (
            "Last verifier record",
            timestamp(snapshot.last_readback_at_ms),
        ),
    ];
    let progress = &snapshot.progress;
    let budget = [
        (
            "Model requests",
            reservations(
                progress.requests_reserved,
                progress.binding.max_requests,
                snapshot.missing_records,
            ),
        ),
        (
            "Tool calls",
            reservations(
                progress.tools_reserved,
                progress.binding.max_tools,
                snapshot.missing_records,
            ),
        ),
        (
            "Deadline",
            format!(
                "{} · {} at capture",
                timestamp(Some(progress.binding.deadline_ms.into())),
                if snapshot.deadline_expired {
                    "passed"
                } else {
                    "upcoming"
                },
            ),
        ),
        (
            "Budget basis",
            if snapshot.missing_records {
                "Reservations in the available records. Remaining budget is unavailable."
            } else {
                "Durable reservations under the original caps."
            }
            .into(),
        ),
    ];
    let identity = [
        ("Harness owner", owner.to_owned()),
        ("Session", session.to_owned()),
        ("Goal", progress.binding.goal_id.clone()),
        ("Goal revision", progress.revision.to_string()),
        (
            "Latest recorded run",
            snapshot.run_id.as_deref().unwrap_or("Unavailable").into(),
        ),
        (
            "Configured worker",
            if snapshot.local_artifact_recorded { "Local Harness session" } else { snapshot.worker.as_deref().unwrap_or("Unavailable") }.into(),
        ),
        (
            "Configured file scope",
            match snapshot.configured_files {
                _ if snapshot.local_artifact_recorded => "One local artifact. See the original configuration for its path and expected digest.".into(),
                Some(0) => "No files configured for verification.".into(),
                Some(1) => "One configured file. See the approved manifest for its path.".into(),
                Some(count) => {
                    format!("{count} configured files. See the approved manifest for paths.")
                }
                None => "Original file scope unavailable.".into(),
            },
        ),
    ];
    let mut timeline_notes = vec![format!(
        "Newest first. Recorded child starts · {}. {SEPARATE}",
        snapshot.children
    )];
    if snapshot.missing_records {
        timeline_notes.push("Activity shown here comes from the available records.".into());
    }
    if snapshot.older_entries != 0 {
        timeline_notes.push(format!(
            "{} earlier activity entries omitted.",
            snapshot.older_entries
        ));
    }
    let roles = if snapshot.local_artifact_recorded {
        "This local-artifact verifier does not require Workboard or an external reviewer."
    } else if snapshot.issue.is_none() {
        "The original bound verifier is unavailable in this snapshot."
    } else {
        ROLES
    };
    let mut page = String::new();
    match format {
        GoalStatusFormat::Html => {
            page.push_str(concat!(
                "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">",
                "<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">",
                "<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'\">",
                "<meta name=\"referrer\" content=\"no-referrer\"><title>Harness goal inspection</title><style>",
                include_str!("operator_goal.css"),
                "</style></head><body><main><header><p>Harness goal inspection</p>",
            ));
            writeln!(
                page,
                "<h1>{heading}</h1><p>{FRESHNESS} Then reload the local report.</p></header>"
            )
            .unwrap();
            if snapshot.missing_records {
                writeln!(page, "<p class=\"gap\">{coverage}</p>").unwrap();
            }
            page.push_str("<div class=\"overview\"><section><h2>Status and next step</h2>");
            fields_html(&mut page, status);
            page.push_str("</section><section><h2>Evidence and budget</h2>");
            fields_html(
                &mut page,
                evidence
                    .each_ref()
                    .map(|(label, value)| (*label, value.as_str())),
            );
            fields_html(
                &mut page,
                budget
                    .each_ref()
                    .map(|(label, value)| (*label, value.as_str())),
            );
            page.push_str(
                "</section></div><details class=\"scope\"><summary>Goal and participants</summary>",
            );
            fields_html(
                &mut page,
                identity
                    .each_ref()
                    .map(|(label, value)| (*label, value.as_str())),
            );
            writeln!(page, "<p>{roles}</p></details><section aria-labelledby=\"activity\"><h2 id=\"activity\">Recorded activity</h2>").unwrap();
            for note in &timeline_notes {
                writeln!(page, "<p>{}</p>", html(note)).unwrap();
            }
            page.push_str("<ol class=\"timeline\" role=\"list\">");
            for event in snapshot.entries.iter().rev() {
                event_html(&mut page, event);
            }
            page.push_str("</ol></section></main></body></html>\n");
        }
        GoalStatusFormat::Text => {
            writeln!(page, "Harness goal inspection · {heading}\n{FRESHNESS}\n").unwrap();
            if snapshot.missing_records {
                writeln!(page, "{coverage}\n").unwrap();
            }
            for (label, value) in status {
                writeln!(page, "{label}: {value}").unwrap();
            }
            for (label, value) in evidence.into_iter().chain(budget).chain(identity) {
                writeln!(page, "{label}: {value}").unwrap();
            }
            writeln!(page, "{roles}\n\nRecorded activity").unwrap();
            for note in &timeline_notes {
                writeln!(page, "{note}").unwrap();
            }
            for event in snapshot.entries.iter().rev() {
                writeln!(
                    page,
                    "{} · {} · {}",
                    timestamp(Some(event.at_ms)),
                    event.title,
                    event.detail
                )
                .unwrap();
            }
        }
        GoalStatusFormat::Json => unreachable!("legacy JSON uses its original projection"),
    }
    page
}

fn reservations(reserved: u32, limit: u32, missing_records: bool) -> String {
    if missing_records {
        return format!("{reserved} reservations recorded · original cap {limit}");
    }
    format!(
        "{} unreserved of {limit} · {reserved} reserved",
        limit.saturating_sub(reserved)
    )
}

fn timestamp(ms: Option<u128>) -> String {
    ms.and_then(|ms| i64::try_from(ms).ok())
        .and_then(DateTime::<Utc>::from_timestamp_millis)
        .map(|value| value.format("%Y-%m-%d %H:%M:%S%.3f UTC").to_string())
        .unwrap_or_else(|| "Unavailable".into())
}

fn fields_html<'a>(out: &mut String, rows: impl IntoIterator<Item = (&'a str, &'a str)>) {
    out.push_str("<dl>");
    for (label, value) in rows {
        write!(
            out,
            "<div><dt>{}</dt><dd>{}</dd></div>",
            html(label),
            html(value)
        )
        .unwrap();
    }
    out.push_str("</dl>");
}

fn event_html(out: &mut String, event: &Entry) {
    writeln!(
        out,
        "<li><details><summary>{} <span>{}</span></summary><p>{}</p></details></li>",
        html(event.title),
        html(&timestamp(Some(event.at_ms))),
        html(&event.detail),
    )
    .unwrap();
}

fn html(value: &str) -> String {
    let mut escaped = String::new();
    for c in value.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            _ => escaped.push(c),
        }
    }
    escaped
}
