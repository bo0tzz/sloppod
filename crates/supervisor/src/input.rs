//! What the runtime sends the agent, written to its stdin by a task of its own: an agent that stops reading fills the
//! pipe, and a write waiting on it mustn't hold up the link's other messages, such as the restart that would stop it.

use tokio::io::AsyncWriteExt;
use tokio::process::ChildStdin;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

pub struct Input {
    lines: mpsc::UnboundedSender<Vec<u8>>,
    writer: JoinHandle<()>,
}

impl Input {
    pub fn new(mut stdin: ChildStdin) -> Self {
        let (lines, mut queued) = mpsc::unbounded_channel::<Vec<u8>>();
        let writer = tokio::spawn(async move {
            while let Some(line) = queued.recv().await {
                // The agent's stdin only fails when the agent has gone.
                if stdin.write_all(&line).await.is_err() || stdin.flush().await.is_err() {
                    return;
                }
            }
        });
        Self { lines, writer }
    }

    /// Queues a line for the agent; false once its stdin has failed.
    pub fn write(&self, line: Vec<u8>) -> bool {
        self.lines.send(line).is_ok()
    }

    /// Resolves once the agent's stdin has failed.
    pub async fn closed(&self) {
        self.lines.closed().await
    }
}

impl Drop for Input {
    /// A write still waiting on an agent that's gone, whose pipe something it started may hold open, ends with it.
    fn drop(&mut self) {
        self.writer.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;
    use std::time::Duration;
    use tokio::process::Command;

    #[tokio::test]
    async fn writing_to_an_agent_that_never_reads_doesnt_wait() {
        let mut child = Command::new("sleep")
            .arg("600")
            .stdin(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let input = Input::new(child.stdin.take().unwrap());
        // Far more than a pipe holds.
        for _ in 0..64 {
            assert!(input.write(vec![b'x'; 64 * 1024]));
        }
        child.kill().await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), input.closed())
            .await
            .expect("a write to an agent that's gone fails");
        assert!(!input.write(b"{}\n".to_vec()));
    }
}
