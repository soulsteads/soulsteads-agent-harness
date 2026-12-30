//! A foreground command that drives two independent, ordinary CLI turns.
//! Each turn owns its own host and only receives its operator-supplied task.
use super::{apply_selection, cli_cancel_token, exit_code, prepare, Selection};
use serde_json::json;
use soulsteads_harness::{
    build_offline_engine,
    config::{Config, Loaded},
    events::NullSink,
    HarnessError, RunRequest,
};
use std::{path::Path, sync::Arc};
use tokio_util::sync::CancellationToken;

#[derive(clap::Args)]
pub(super) struct Options {
    /// Original coordinator session.
    session: String,
    /// Local attempt UUID from a2a receipts.
    attempt: String,
    /// Independent task for a new conversation fork. Both sessions share the workspace.
    #[arg(long, value_name = "TASK")]
    work: String,
    /// Task for the original conversation once this command receives the review.
    #[arg(long, value_name = "TASK")]
    on_review: String,
    /// Wait for the peer for up to 1–60 seconds. Work continues if this expires.
    #[arg(long, value_name="SECONDS",default_value_t=60,value_parser=clap::value_parser!(u64).range(1..=60))]
    wait: u64,
    #[command(flatten)]
    sel: Selection,
}

impl Options {
    async fn turn(
        &self,
        original: &Loaded,
        home: &Path,
        session: &str,
        task: &str,
        cancel: &CancellationToken,
    ) -> Result<u8, HarnessError> {
        if cancel.is_cancelled() {
            return Ok(4);
        }
        let mut loaded = Config::load_for_home(&original.config_file, home)?;
        if loaded.source_sha256 != original.source_sha256 {
            return Err(HarnessError::Config(
                "configuration changed during review, no new turn admitted".into(),
            ));
        }
        // The ordinary approver default denies asks. Neither the review nor the
        // work task can approve a second dispatch or an interactive edit.
        let (engine, host) = prepare(
            &mut loaded,
            home,
            &self.sel,
            Arc::new(NullSink),
            None,
            cancel,
            Some(session),
        )
        .await?;
        let outcome = engine
            .run(
                RunRequest {
                    task: task.into(),
                    session_id: Some(session.into()),
                    ack_interrupted: vec![],
                    allow_instruction_change: false,
                    allow_grants_change: false,
                },
                cancel.child_token(),
            )
            .await;
        if let Some(h) = host {
            h.shutdown().await;
        }
        let outcome = outcome?;
        println!(
            "{}",
            json!({"kind":"parallel_review_turn", "session_id":session,
            "run_id":outcome.run_id, "status":outcome.status, "reason":outcome.reason})
        );
        Ok(exit_code(outcome.status))
    }

    pub(super) async fn run(&self, mut loaded: Loaded, home: &Path) -> Result<u8, HarnessError> {
        if self.work.trim().is_empty() || self.on_review.trim().is_empty() {
            return Err(HarnessError::Config(
                "both parallel review tasks must be nonempty".into(),
            ));
        }
        let cancel = cli_cancel_token("parallel-review")?;
        let workspace = apply_selection(&mut loaded, home, &self.sel)?;
        let coordinator = build_offline_engine(&loaded, home, workspace)?;
        let fork = coordinator.fork_review(&loaded.config, &self.session, &self.attempt)?;
        let child = fork["session_id"]
            .as_str()
            .ok_or_else(|| HarnessError::Journal("missing working fork".into()))?;
        println!("{fork}");
        let work = self.turn(&loaded, home, child, &self.work, &cancel);
        let follow = async {
            let report = coordinator
                .receive_review(
                    &loaded.config,
                    &self.session,
                    &self.attempt,
                    Some(self.wait),
                    &cancel,
                )
                .await?;
            println!("{report}");
            if report["recorded"] != true || report["already_recorded"] == true {
                // A second receiver must not cause an automatic duplicate turn.
                return Ok(6);
            }
            self.turn(&loaded, home, &self.session, &self.on_review, &cancel)
                .await
        };
        // Await both even when the other returns early. Dropping a live turn
        // could abandon a journal or a managed MCP process.
        let (work, follow) = tokio::join!(work, follow);
        if cancel.is_cancelled() {
            return Ok(4);
        }
        let (work, follow) = (work?, follow?);
        if work != 0 || follow != 0 {
            return Ok(if work != 0 { work } else { follow });
        }
        let preview = coordinator.join_review(&loaded.config, child, None, false)?;
        println!("{preview}");
        Ok(0)
    }
}
