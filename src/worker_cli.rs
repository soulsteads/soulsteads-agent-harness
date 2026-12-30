//! Explicit operator commands for a bounded, single-goal local worker.
//! This does not install a service, scan sessions, or make its own goal decisions.

use super::{goal_follow, prepare, Selection};
use clap::Subcommand;
use soulsteads_harness::{
    config::Config,
    events::JsonlSink,
    goal_worker::{check_policy, Enrollment, Gate, Mode, Review, WorkerPolicy},
    journal::{goals::Disposition, SessionStore},
    HarnessError, RunStatus,
};
use std::{path::Path, sync::Arc, time::Duration};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

#[derive(Subcommand)]
pub(super) enum Command {
    /// Enroll an existing waiting Workboard session; does not start a process.
    Enroll { session: String },
    /// Observe enrollment without provider or Workboard traffic.
    Status { session: String },
    /// Run the worker explicitly in this process, honoring the original goal deadline.
    Run {
        session: String,
        #[arg(long, default_value_t = 300, value_parser = clap::value_parser!(u64).range(1..=86_400))]
        wait_seconds: u64,
        /// Enable individually reviewed operator decisions for ask tools.
        #[arg(long)]
        review: bool,
    },
    /// Show the exact current tool proposal in a private terminal.
    Review { session: String },
    /// Approve exactly the request shown by review, once.
    Approve {
        session: String,
        request: uuid::Uuid,
    },
    /// Deny exactly the request shown by review, once.
    Deny {
        session: String,
        request: uuid::Uuid,
    },
    /// Stop new admissions; any already admitted turn may finish. The worker waits offline.
    Pause { session: String },
    /// Rearm a paused or fully drained worker; does not launch a process.
    Resume { session: String },
    /// Finish an already admitted turn, then exit without starting another.
    Drain { session: String },
    /// Permanently stop this enrollment and cooperatively interrupt its active turn.
    Cancel { session: String },
}

fn report(session: &str, enrollment: Option<&Enrollment>, reason: &str) {
    println!(
        "{}",
        serde_json::json!({
            "type": "goal_worker",
            "version": 1,
            "session_id": session,
            "enrollment": enrollment.map(|e| serde_json::json!({
                "goal_id": e.goal_id,
                "mode": e.mode,
                "revision": e.revision,
            })),
            "reason": reason,
        })
    );
}

pub(super) async fn exec(
    path: &Path,
    home: &Path,
    command: Command,
) -> Result<RunStatus, HarnessError> {
    let initial = Config::load_for_home(path, home)?;
    let store = SessionStore::new(home, &initial.config.agent.id);
    let session = match &command {
        Command::Enroll { session }
        | Command::Status { session }
        | Command::Run { session, .. }
        | Command::Review { session }
        | Command::Approve { session, .. }
        | Command::Deny { session, .. }
        | Command::Pause { session }
        | Command::Resume { session }
        | Command::Drain { session }
        | Command::Cancel { session } => session.clone(),
    };
    let gate = Gate::new(store, session.clone())?;
    match command {
        Command::Status { .. } => {
            let state = gate.read()?;
            // Status intentionally works after configuration changes.
            report(&session, state.as_ref(), "status");
        }
        Command::Enroll { .. } => {
            let policy = check_policy(&initial, home)?;
            let e = gate.enroll(policy)?;
            report(&session, Some(&e), "enrolled_without_starting");
        }
        Command::Run {
            wait_seconds,
            review,
            ..
        } => {
            let policy = check_policy(&initial, home)?;
            if !review && !policy.allows_unreviewed() {
                return Err(HarnessError::Config(
                    "goal worker needs --review for an ask-only profile".into(),
                ));
            }
            return run(
                path,
                home,
                session,
                gate,
                policy,
                initial.source_sha256,
                wait_seconds,
                review,
            )
            .await;
        }
        Command::Review { .. } | Command::Approve { .. } | Command::Deny { .. } => {
            let policy = check_policy(&initial, home)?;
            let review = Review::new(gate, policy, path.to_path_buf(), initial.source_sha256);
            match command {
                Command::Review { .. } => println!("{}", review.review()?),
                Command::Approve { request, .. } => {
                    review.decide(request, true)?;
                    println!(
                        "{}",
                        serde_json::json!({"status":"decision_submitted","request":request})
                    );
                }
                Command::Deny { request, .. } => {
                    review.decide(request, false)?;
                    println!(
                        "{}",
                        serde_json::json!({"status":"decision_submitted","request":request})
                    );
                }
                _ => unreachable!(),
            }
        }
        Command::Pause { .. } => report(&session, Some(&gate.set_mode(Mode::Paused)?), "paused"),
        Command::Resume { .. } => {
            let policy = check_policy(&initial, home)?;
            gate.snapshot(&policy)?;
            report(
                &session,
                Some(&gate.set_mode(Mode::Armed)?),
                "rearmed_without_starting",
            );
        }
        Command::Drain { .. } => {
            report(&session, Some(&gate.set_mode(Mode::Draining)?), "draining")
        }
        Command::Cancel { .. } => report(
            &session,
            Some(&gate.set_mode(Mode::Cancelled)?),
            "cancelled",
        ),
    }
    Ok(RunStatus::Completed)
}

async fn run(
    path: &Path,
    home: &Path,
    session: String,
    gate: Gate,
    policy: WorkerPolicy,
    source_sha256: String,
    wait_seconds: u64,
    review_enabled: bool,
) -> Result<RunStatus, HarnessError> {
    let initial = gate.snapshot(&policy)?;
    let _owner = gate.claim_runner()?;
    let reviewer = Arc::new(Review::new(
        gate.clone(),
        policy.clone(),
        path.to_path_buf(),
        source_sha256.clone(),
    ));
    reviewer.clear_stale()?;
    use tokio::signal::unix::{signal, SignalKind};
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let cancel = CancellationToken::new();
    let watchdog = {
        let cancel = cancel.clone();
        let gate = gate.clone();
        let policy = policy.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = interrupt.recv() => { cancel.cancel(); break; }
                    _ = terminate.recv() => { cancel.cancel(); break; }
                    _ = tokio::time::sleep(Duration::from_millis(100)) => {
                        // Pause and drain do not interrupt an already admitted turn.
                        // A cancellation, corrupt marker or changed binding stops it.
                        if !gate.snapshot(&policy).is_ok_and(|e| e.mode != Mode::Cancelled) {
                            cancel.cancel();
                            break;
                        }
                    }
                }
            }
        })
    };
    let deadline = Instant::now() + Duration::from_secs(wait_seconds);
    let result = async {
        report(&session, Some(&initial), "worker_started");
        loop {
            let e = gate.snapshot(&policy)?;
            if cancel.is_cancelled() || e.mode == Mode::Cancelled {
                report(&session, Some(&e), "worker_stopped");
                return Ok(RunStatus::Cancelled);
            }
            if e.mode == Mode::Draining {
                report(&session, Some(&e), "worker_drained");
                return Ok(RunStatus::Completed);
            }
            if Instant::now() >= deadline {
                report(&session, Some(&e), "wait_expired");
                return Ok(RunStatus::TimedOut);
            }
            let goal = gate.verify_journal()?;
            if goal.binding.goal_id != e.goal_id {
                return Err(HarnessError::SessionInvalid(
                    "worker goal identity changed".into(),
                ));
            }
            if goal.disposition.terminal() {
                report(&session, Some(&e), "goal_already_terminal");
                return Ok(if goal.disposition == Disposition::Verified {
                    RunStatus::Completed
                } else {
                    RunStatus::Cancelled
                });
            }
            if u64::try_from(soulsteads_harness::events::now_ms()).unwrap_or(u64::MAX)
                >= goal.binding.deadline_ms
            {
                report(&session, Some(&e), "goal_deadline_expired");
                return Ok(RunStatus::TimedOut);
            }
            if e.mode == Mode::Armed {
                if !matches!(
                    goal.disposition,
                    Disposition::Waiting | Disposition::Runnable
                ) {
                    return Err(HarnessError::SessionInvalid(
                        "goal is blocked; manual recovery only".into(),
                    ));
                }
                let mut loaded = Config::load_for_home(path, home)?;
                if loaded.source_sha256 != source_sha256 || check_policy(&loaded, home)? != policy {
                    return Err(HarnessError::Config(
                        "worker configuration changed; no turn admitted".into(),
                    ));
                }
                let (engine, _) = prepare(
                    &mut loaded,
                    home,
                    &Selection::default(),
                    Arc::new(JsonlSink),
                    review_enabled
                        .then(|| reviewer.clone() as Arc<dyn soulsteads_harness::policy::Approver>),
                    &cancel,
                    Some(&session),
                )
                .await?;
                let pin = match gate.pin(&policy, review_enabled) {
                    Ok(pin) => pin,
                    Err(_err) if gate.snapshot(&policy)?.mode != Mode::Armed => continue,
                    Err(err) => return Err(err),
                };
                match engine
                    .resume_enrolled_goal(session.clone(), pin, deadline, cancel.clone())
                    .await
                {
                    Ok(outcome)
                        if goal_follow::waiting_reason(
                            outcome.status,
                            outcome.reason.as_deref(),
                        ) => {}
                    Ok(outcome) => return Ok(outcome.status),
                    Err(_err) if gate.snapshot(&policy)?.revision != e.revision => continue,
                    Err(err) => return Err(err),
                }
            }
            let wake = (Instant::now() + Duration::from_millis(750)).min(deadline);
            tokio::select! {
                _ = cancel.cancelled() => return Ok(RunStatus::Cancelled),
                _ = tokio::time::sleep_until(wake) => {},
            }
        }
    }
    .await;
    watchdog.abort();
    result
}
