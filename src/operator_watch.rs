//! Bounded read-only operator view over the reconnectable journal projection.

use soulsteads_harness::journal::{
    observation::{ApprovalWriterSample, Cursor, Kind},
    SessionStore,
};
use soulsteads_harness::HarnessError;
use std::io::{self, Write};
use std::time::Duration;
use tokio::time::{sleep_until, Instant};

const PAGE_EVENTS: u32 = 16;
const MAX_PAGES: usize = 16;
const POLL_INTERVAL: Duration = Duration::from_secs(1);

pub async fn run(
    store: &SessionStore,
    session: &str,
    run_id: &str,
    cursor: Option<&str>,
    wait_secs: u8,
    include_approvals: bool,
) -> Result<(), HarnessError> {
    let mut cursor = cursor.map(Cursor::parse).transpose()?;
    let deadline = Instant::now() + Duration::from_secs(u64::from(wait_secs));
    let mut printed_cursor = None;
    // Do not hold a stdout lock over an await. A detached observer does not
    // send any signal to, or retain authority over, the journal writer.
    for turn in 0..MAX_PAGES {
        let page = if include_approvals {
            store.observe_reconnectable_with_approvals(
                session,
                run_id,
                PAGE_EVENTS,
                cursor.as_ref(),
            )?
        } else {
            store.observe_reconnectable(session, run_id, PAGE_EVENTS, cursor.as_ref())?
        };
        let mut text = String::new();
        if turn == 0 {
            // The observer already validated both identifiers before we echo them.
            text.push_str(&format!("Watching run {run_id} in session {session}.\n"));
        }
        let mut terminal = false;
        for event in page.events() {
            let status = event.recorded_status();
            let time = event.timestamp_ms();
            match event.kind() {
                Kind::ToolResult => {
                    let id = event.attempt_id().unwrap_or("unavailable");
                    let note = if event.truncated() {
                        " (truncated in journal)"
                    } else {
                        ""
                    };
                    text.push_str(&format!(
                        "Tool result: {status} · attempt {id} · {time} ms{note}\n"
                    ));
                }
                Kind::ApprovalRequested => {
                    let id = event.attempt_id().unwrap_or("unavailable");
                    let effect = event.effect().unwrap_or("unknown");
                    text.push_str(&format!(
                        "Approval requested (recorded): {effect} · attempt {id} · {time} ms\n"
                    ));
                }
                Kind::ApprovalDecision => {
                    let id = event.attempt_id().unwrap_or("unavailable");
                    text.push_str(&format!(
                        "Approval decision (recorded): {status} · attempt {id} · {time} ms\n"
                    ));
                }
                Kind::RunFinished => {
                    text.push_str(&format!("Run finished: {status} · {time} ms\n"));
                    terminal = true;
                    break;
                }
            }
        }
        if terminal {
            // Keep the last emitted cursor before the terminal event so a
            // disconnected reader can re-observe the durable end.
            emit(&text)?;
            return Ok(());
        }

        let caught_up = matches!(page.stop(), "end" | "pending_tail");
        let writer_sample = page.approval_writer_sample();
        cursor = page.into_cursor();
        let checkpoint = cursor
            .as_ref()
            .ok_or_else(|| HarnessError::Journal("missing reconnect cursor".into()))?;
        let checkpoint = serde_json::to_string(checkpoint)
            .map_err(|_| HarnessError::Journal("could not encode reconnect cursor".into()))?;
        if printed_cursor.as_ref() != Some(&checkpoint) {
            text.push_str("Reconnect cursor: ");
            text.push_str(&checkpoint);
            text.push('\n');
            printed_cursor = Some(checkpoint);
        }

        let now = Instant::now();
        if now >= deadline || turn + 1 == MAX_PAGES {
            if caught_up {
                if let Some(sample) = writer_sample {
                    let note = match sample {
                        ApprovalWriterSample::Present => "Session writer observed; a recorded request does not establish a live prompt.\n",
                        ApprovalWriterSample::Absent => "No session writer observed; an unresolved recorded approval may be stale.\n",
                        ApprovalWriterSample::Unknown => "Session writer could not be checked; do not assume a live prompt.\n",
                    };
                    text.push_str(note);
                }
                text.push_str("No recorded finish after this cursor. This does not establish that the run is active or waiting.\n");
            } else {
                text.push_str(
                    "More journal records may be available. Continue with the reconnect cursor.\n",
                );
            }
            emit(&text)?;
            return Ok(());
        }
        if !emit(&text)? {
            return Ok(());
        }
        if caught_up {
            sleep_until((now + POLL_INTERVAL).min(deadline)).await;
        }
    }
    Ok(())
}

fn emit(text: &str) -> Result<bool, HarnessError> {
    let mut stdout = io::stdout().lock();
    match stdout
        .write_all(text.as_bytes())
        .and_then(|_| stdout.flush())
    {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(false),
        Err(error) => Err(error.into()),
    }
}
