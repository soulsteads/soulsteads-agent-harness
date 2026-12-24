//! One chat stdin reader for idle and active turns. Coordinate with /dev/tty
//! approvals so reading a command can never consume a permission answer.

use std::collections::VecDeque;
use std::future::Future;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const MAX_LINE_BYTES: usize = 1024 * 1024;
const MAX_QUEUED_LINES: usize = 8;
const MAX_POLL_BYTES: usize = 256;
pub(crate) type InputGate = Arc<Mutex<()>>;

pub(crate) struct ChatInput {
    gate: InputGate,
    view: Option<Arc<crate::terminal_ui::View>>,
    line: Vec<u8>,
    continued: Vec<u8>,
    queued: VecDeque<String>,
    eof: bool,
}

impl ChatInput {
    pub(crate) fn new(gate: InputGate, view: Option<Arc<crate::terminal_ui::View>>) -> Self {
        Self {
            gate,
            view,
            line: Vec::new(),
            continued: Vec::new(),
            queued: VecDeque::new(),
            eof: false,
        }
    }

    pub(crate) async fn next(&mut self) -> io::Result<Option<String>> {
        if let Some(line) = self.queued.pop_front() {
            return Ok(Some(line));
        }
        self.read_line().await
    }

    pub(crate) fn restore_next(&mut self, line: String) {
        self.queued.push_front(line);
    }

    async fn read_line(&mut self) -> io::Result<Option<String>> {
        if let Some(ui) = &self.view {
            return ui.next().await;
        }
        loop {
            if self.eof {
                return Ok(None);
            }
            if let Some(line) = self.poll_input()? {
                return Ok(Some(line));
            }
            if !self.eof {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    }

    fn poll_input(&mut self) -> io::Result<Option<String>> {
        let Ok(_gate) = self.gate.try_lock() else {
            return Ok(None);
        };
        for _ in 0..MAX_POLL_BYTES {
            let mut fd = libc::pollfd {
                fd: libc::STDIN_FILENO,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: poll checks one valid pollfd without blocking.
            if unsafe { libc::poll(&mut fd, 1, 0) } <= 0 {
                return Ok(None);
            }
            let mut byte = 0u8;
            // SAFETY: one-byte destination. Only this gate's owner can read
            // stdin or the approval TTY, and poll reported readiness.
            let n = unsafe { libc::read(fd.fd, (&mut byte as *mut u8).cast(), 1) };
            if n <= 0 {
                if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                self.eof = true;
            }
            if self.eof || byte == b'\n' {
                while self.line.last() == Some(&b'\r') {
                    self.line.pop();
                }
                if !self.eof && self.line.last() == Some(&b'\\') {
                    self.line.pop();
                    self.continued.append(&mut self.line);
                    self.continued.push(b'\n');
                    continue;
                }
                self.continued.append(&mut self.line);
                if self.eof && self.continued.is_empty() {
                    return Ok(None);
                }
                let text = String::from_utf8(std::mem::take(&mut self.continued))
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                return Ok(Some(text));
            }
            if self.line.len() + self.continued.len() >= MAX_LINE_BYTES {
                self.eof = true;
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "chat input exceeds 1 MiB",
                ));
            }
            self.line.push(byte);
        }
        Ok(None)
    }

    fn notice(&self, text: String) {
        if let Some(ui) = &self.view {
            ui.notice(text);
        } else {
            eprintln!("{text}");
        }
    }

    pub(crate) fn poll_tui_startup_input(&mut self, cancel: &CancellationToken) -> io::Result<()> {
        let Some(ui) = self.view.clone() else {
            return Ok(());
        };
        let mut warned_full = false;
        ui.drain_ready_input(|line| {
            self.buffer_during_work(line, cancel, &mut warned_full);
            !cancel.is_cancelled()
        })
    }

    fn buffer_during_work(
        &mut self,
        line: String,
        cancel: &CancellationToken,
        warned_full: &mut bool,
    ) {
        if line.trim() == "/stop" {
            self.notice("[cancelling the current turn]".into());
            cancel.cancel();
        } else if self.queued.len() < MAX_QUEUED_LINES {
            self.queued.push_back(line);
        } else if !*warned_full {
            self.notice(
                "[input queue full; additional lines are ignored this turn, but /stop still works]"
                    .into(),
            );
            *warned_full = true;
        }
    }

    /// Only the exact local command is acted on during work. Other lines
    /// remain in order for subsequent turns up to the type-ahead limit.
    /// Continue reading control input even when the queue is full; reject
    /// further ordinary lines rather than starving cancellation.
    pub(crate) async fn during<T>(
        &mut self,
        work: impl Future<Output = T>,
        cancel: &CancellationToken,
    ) -> T {
        tokio::pin!(work);
        let mut warned_full = false;
        loop {
            tokio::select! {
                biased;
                output = &mut work => return output,
                line = self.read_line(), if !self.eof => {
                    match line {
                        Ok(Some(line)) => self.buffer_during_work(line, cancel, &mut warned_full),
                        Ok(None) => {}
                        Err(error) => {
                            self.notice(format!("[input] {}", crate::terminal_safe(&error.to_string(), false)));
                            self.eof = true;
                        }
                    }
                }
            }
        }
    }
}
