//! Pending terminal decisions share one viewport but have typed response
//! channels. A choice can never reach the tool-approval sender.
use super::*;
use soulsteads_harness::interactive::QuestionInput;

pub(super) enum Response {
    Permission(oneshot::Sender<bool>),
    Choice {
        count: u8,
        answer: oneshot::Sender<Option<u8>>,
    },
}

pub(super) struct Review {
    pub(super) title: &'static str,
    pub(super) detail: String,
    response: Response,
    pub(super) scroll: u16,
    pub(super) step: u16,
    pub(super) at_end: bool,
    pub(super) ready: bool,
    pub(super) typed: String,
    token: Arc<()>,
}

impl Review {
    pub(super) fn question(&self) -> bool {
        matches!(self.response, Response::Choice { .. })
    }

    pub(super) fn push(&mut self, c: char) {
        // Keep one extra character to reject a longer answer such as "12"
        // or "yes!" instead of silently accepting its valid prefix.
        let max = if self.question() { 1 } else { 3 };
        if self.typed.len() <= max {
            self.typed.push(if c.is_ascii_graphic() { c } else { '?' });
        }
    }

    pub(super) fn submit(self, enter: bool) {
        let reviewed = enter && self.at_end && self.ready;
        match self.response {
            Response::Permission(tx) => {
                let _ = tx.send(reviewed && self.typed == "yes");
            }
            Response::Choice { count, answer } => {
                let choice = self
                    .typed
                    .parse::<u8>()
                    .ok()
                    .filter(|n| reviewed && self.typed.len() == 1 && (1..=count).contains(n));
                let _ = answer.send(choice);
            }
        }
    }

    pub(super) fn prompt(&self, compact: bool) -> String {
        if let Response::Choice { count, .. } = self.response {
            return if self.at_end {
                format!("Choose 1-{count}, then Enter.\n> {}", self.typed)
            } else {
                "PgDn to review choices.".into()
            };
        }
        if self.at_end {
            let instructions = if compact {
                "Type yes, then Enter."
            } else {
                "Type yes, then Enter to allow once. Enter alone denies."
            };
            format!("{instructions}\n> {}", self.typed)
        } else if compact {
            "PgDn to review arguments.".into()
        } else {
            "Page Down to review all arguments before approving.".into()
        }
    }
}

// The engine can drop an in-flight tool or approval when a deadline wins.
// Clear exactly this review even if the waiting future never polls again.
struct Pending<'a> {
    view: &'a View,
    token: Arc<()>,
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        let mut state = self.view.0.lock().unwrap();
        if state
            .review
            .as_ref()
            .is_some_and(|r| Arc::ptr_eq(&r.token, &self.token))
        {
            state.review = None;
            state.dirty = true;
        }
    }
}

impl View {
    fn start_review(
        &self,
        title: &'static str,
        detail: String,
        response: Response,
    ) -> Option<Pending<'_>> {
        let mut state = self.0.lock().unwrap();
        if state.screen.is_none() || state.review.is_some() {
            return None;
        }
        let token = Arc::new(());
        state.review = Some(Review {
            title,
            detail,
            response,
            scroll: 0,
            step: 1,
            at_end: false,
            ready: false,
            typed: String::new(),
            token: token.clone(),
        });
        state.dirty = true;
        Some(Pending { view: self, token })
    }
}

#[async_trait]
impl QuestionInput for View {
    async fn choose(
        &self,
        question: &str,
        choices: &[String],
        cancel: &CancellationToken,
    ) -> Option<u8> {
        if !(2..=4).contains(&choices.len()) || cancel.is_cancelled() {
            return None;
        }
        let mut detail = format!("{}\n", terminal_safe(question, false));
        for (i, label) in choices.iter().enumerate() {
            detail.push_str(&format!("\n{}. {}", i + 1, terminal_safe(label, false)));
        }
        detail.push_str("\n\nYour answer goes to the model. It grants no permission.");
        let (answer, rx) = oneshot::channel();
        let _pending = self.start_review(
            " Agent question ",
            detail,
            Response::Choice {
                count: choices.len() as u8,
                answer,
            },
        )?;
        tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            response = rx => response.unwrap_or(None),
        }
    }
}

#[async_trait]
impl Approver for View {
    async fn approve(&self, req: &ApprovalRequest, cancel: &CancellationToken) -> ApprovalDecision {
        let deny = |reason: String| ApprovalDecision::Deny {
            source: "tty".into(),
            reason,
        };
        let detail = match approval_details(req) {
            Ok(x) => x,
            Err(reason) => return deny(reason),
        };
        let (tx, rx) = oneshot::channel();
        let title = if req.tool == soulsteads_harness::workspace_edit::TOOL {
            " Review workspace edits "
        } else {
            " Approval required "
        };
        let detail = format!(
            "{}\nEffect: {}\n\nComplete arguments\n{}",
            safe(&req.tool, 200, false),
            safe(req.effect, 200, false),
            detail
        );
        let Some(_pending) = self.start_review(title, detail, Response::Permission(tx)) else {
            return deny("interactive approval unavailable".into());
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => ApprovalDecision::Cancelled { source: "tty".into() },
            reply = rx => if reply.unwrap_or(false) {
                ApprovalDecision::Allow { source: "tty".into() }
            } else {
                deny("declined on the terminal".into())
            }
        }
    }
}
