//! Drains an upstream's `stderr` through the redactor and keeps a short tail
//! for error messages.

use crate::redactor::{LineRedactor, Redactor};
use std::collections::VecDeque;
use std::io::Write;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::task::JoinHandle;

/// Receives each redacted upstream `stderr` line.
pub type StderrSink = Arc<dyn Fn(&str) + Send + Sync>;

const TAIL_LINES: usize = 10;
const TAIL_LINE_CHARS: usize = 500;
/// A grandchild can hold the pipe open after the server exits.
const DRAIN_TIMEOUT: Duration = Duration::from_millis(500);

type Tail = Arc<Mutex<VecDeque<String>>>;

pub(crate) fn process_stderr_sink() -> StderrSink {
    Arc::new(|line| {
        // A closed stderr must not take the session down.
        let _ = writeln!(std::io::stderr(), "{line}");
    })
}

pub(crate) struct StderrCapture {
    tail: Tail,
    task: tokio::sync::Mutex<Option<JoinHandle<()>>>,
}

impl StderrCapture {
    pub(crate) fn start(
        label: String,
        mut pipe: impl AsyncRead + Unpin + Send + 'static,
        redactor: Redactor,
        sink: StderrSink,
    ) -> Self {
        let tail = Tail::default();
        let task_tail = Arc::clone(&tail);
        let task = tokio::spawn(async move {
            let mut lines = LineRedactor::new(redactor);
            let mut chunk = [0_u8; 4096];
            let emit = |line: String| {
                sink(&format!("[{label}] {line}"));
                let mut tail = task_tail.lock().unwrap_or_else(PoisonError::into_inner);
                if tail.len() == TAIL_LINES {
                    tail.pop_front();
                }
                tail.push_back(line.chars().take(TAIL_LINE_CHARS).collect());
            };
            loop {
                match pipe.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => lines.push(&chunk[..n]).into_iter().for_each(&emit),
                }
            }
            lines.finish().into_iter().for_each(&emit);
        });
        Self {
            tail,
            task: tokio::sync::Mutex::new(Some(task)),
        }
    }

    /// Wait briefly for end of stream so an exiting server's last words are read.
    pub(crate) async fn drain(&self) {
        let mut task = self.task.lock().await;
        if let Some(handle) = task.as_mut()
            && tokio::time::timeout(DRAIN_TIMEOUT, handle).await.is_ok()
        {
            *task = None;
        }
    }

    /// The last lines as a suffix for an error message, or empty.
    pub(crate) async fn error_suffix(&self) -> String {
        self.drain().await;
        let tail = self.tail.lock().unwrap_or_else(PoisonError::into_inner);
        if tail.is_empty() {
            return String::new();
        }
        let lines: Vec<&str> = tail.iter().map(String::as_str).collect();
        format!("\nupstream stderr:\n{}", lines.join("\n"))
    }
}
