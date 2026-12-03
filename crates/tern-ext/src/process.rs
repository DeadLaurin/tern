//! Cross-platform child-process helpers.
//!
//! Hooks, extension tools and stdio MCP servers all need the same behaviour:
//! run a child in its own process group, feed it stdin, capture capped output,
//! and kill the whole descendant tree when it exceeds its timeout. On Unix the
//! group is created with `setpgid(2)` and torn down with `killpg(2)` (via
//! [`libc`]); on other platforms the direct child is killed instead.

use std::io;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::task::JoinHandle;

/// Maximum number of bytes retained per captured output stream (the tail is
/// kept, since the most recent output is usually the most relevant).
pub const MAX_CAPTURED_OUTPUT: usize = 64 * 1024;

/// How long to wait for output pipes to close after the child exits, and how
/// long to wait for a killed child to be reaped.
const GRACE: Duration = Duration::from_secs(2);

/// Places `cmd` in its own process group so its whole descendant tree can be
/// terminated together.
pub fn set_process_group(cmd: &mut Command) {
    #[cfg(unix)]
    {
        // 0 means "use the child's pid as the process group id".
        cmd.process_group(0);
    }
    #[cfg(not(unix))]
    {
        let _ = cmd;
    }
}

/// Places a `std::process::Command` in its own process group.
pub fn set_process_group_std(cmd: &mut std::process::Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(not(unix))]
    {
        let _ = cmd;
    }
}

/// Sends `SIGKILL` to the process group led by `pid`, falling back to killing
/// just that process if the group no longer exists.
///
/// Returns `true` when a signal was delivered.
pub fn kill_process_group(pid: u32) -> bool {
    #[cfg(unix)]
    {
        if pid == 0 || pid > i32::MAX as u32 {
            return false;
        }
        // SAFETY: `kill` is called with a PID/PGID and a valid signal; no
        // memory is shared with the callee.
        unsafe {
            if libc::kill(-(pid as i32), libc::SIGKILL) == 0 {
                return true;
            }
            libc::kill(pid as i32, libc::SIGKILL) == 0
        }
    }
    #[cfg(not(unix))]
    {
        // There is no process-group equivalent without Unix process groups;
        // callers still kill the direct child via `Child::start_kill`.
        let _ = pid;
        false
    }
}

/// The result of running a child process to completion (or timing it out).
#[derive(Debug, Clone)]
pub struct CapturedOutput {
    /// Exit status, or `None` when the child could not be reaped (for example
    /// after a timeout).
    pub status: Option<ExitStatus>,
    /// Captured stdout, capped to the trailing [`MAX_CAPTURED_OUTPUT`] bytes.
    pub stdout: String,
    /// Captured stderr, capped to the trailing [`MAX_CAPTURED_OUTPUT`] bytes.
    pub stderr: String,
    /// Whether the child exceeded its timeout and was killed.
    pub timed_out: bool,
}

impl CapturedOutput {
    /// Reports whether the child exited successfully.
    pub fn success(&self) -> bool {
        self.status.map(|status| status.success()).unwrap_or(false)
    }

    /// Returns the process exit code, or `-1` when the child was signaled or
    /// could not be reaped.
    pub fn exit_code(&self) -> i32 {
        match self.status {
            Some(status) => status.code().unwrap_or(-1),
            None => -1,
        }
    }
}

/// Runs `cmd` with piped stdio and captured, capped output.
///
/// `stdin_data` is written to the child and stdin is then closed. The child is
/// placed in its own process group (Unix); if it does not finish within
/// `timeout` the whole group is killed and `timed_out` is set. Output pipes are
/// always drained, and a child that leaves descendants holding those pipes open
/// cannot block the caller for more than two seconds.
pub async fn run_captured(
    mut cmd: Command,
    stdin_data: &[u8],
    timeout: Duration,
) -> io::Result<CapturedOutput> {
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Ensure a dropped child is never left running if the future is cancelled.
    cmd.kill_on_drop(true);
    set_process_group(&mut cmd);

    let mut child = cmd.spawn()?;
    let pid = child.id().unwrap_or(0);

    if let Some(mut stdin) = child.stdin.take() {
        let payload = stdin_data.to_vec();
        tokio::spawn(async move {
            // Broken pipes are expected when a child ignores or closes stdin.
            let _ = stdin.write_all(&payload).await;
            let _ = stdin.shutdown().await;
        });
    }

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("child stdout was not piped"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("child stderr was not piped"))?;
    let stdout_task = tokio::spawn(read_capped(stdout));
    let stderr_task = tokio::spawn(read_capped(stderr));

    let (status, timed_out) = match tokio::time::timeout(timeout, child.wait()).await {
        Ok(result) => (Some(result?), false),
        Err(_) => {
            // Terminate the whole group so grandchildren holding the output
            // pipes are killed too.
            kill_process_group(pid);
            let _ = child.start_kill();
            let status = match tokio::time::timeout(GRACE, child.wait()).await {
                Ok(Ok(status)) => Some(status),
                _ => None,
            };
            (status, true)
        }
    };

    let stdout = join_reader(stdout_task).await;
    let stderr = join_reader(stderr_task).await;

    Ok(CapturedOutput {
        status,
        stdout,
        stderr,
        timed_out,
    })
}

/// Reports whether a command should be treated as having timed out.
///
/// A clean exit wins over a concurrently elapsed deadline: the process
/// finished successfully, so it was not killed by the timeout. This mirrors the
/// Go implementation's `commandTimedOut` and is exposed for callers that
/// implement their own waiting.
pub fn command_timed_out(run_failed: bool, deadline_elapsed: bool) -> bool {
    run_failed && deadline_elapsed
}

async fn join_reader(handle: JoinHandle<String>) -> String {
    let mut handle = handle;
    tokio::select! {
        result = &mut handle => result.unwrap_or_default(),
        () = tokio::time::sleep(GRACE) => {
            handle.abort();
            String::new()
        }
    }
}

async fn read_capped<R>(mut reader: R) -> String
where
    R: AsyncRead + Unpin,
{
    let mut buffer: Vec<u8> = Vec::new();
    let mut chunk = [0_u8; 8 * 1024];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => break,
            Ok(read) => {
                buffer.extend_from_slice(&chunk[..read]);
                // Trim aggressively so a chatty child cannot exhaust memory.
                if buffer.len() > 2 * MAX_CAPTURED_OUTPUT {
                    let excess = buffer.len() - MAX_CAPTURED_OUTPUT;
                    buffer.drain(..excess);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    if buffer.len() > MAX_CAPTURED_OUTPUT {
        let excess = buffer.len() - MAX_CAPTURED_OUTPUT;
        buffer.drain(..excess);
    }
    String::from_utf8_lossy(&buffer).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_classification_prefers_clean_exit() {
        assert!(!command_timed_out(false, true));
        assert!(command_timed_out(true, true));
        assert!(!command_timed_out(false, false));
        assert!(!command_timed_out(true, false));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn captures_stdin_stdout_and_status() {
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg("cat; echo oops >&2; exit 0");
        let captured = run_captured(cmd, b"hello", Duration::from_secs(5))
            .await
            .expect("run");
        assert!(captured.success());
        assert_eq!(captured.stdout, "hello");
        assert_eq!(captured.stderr, "oops\n");
        assert!(!captured.timed_out);
        assert_eq!(captured.exit_code(), 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reports_nonzero_exit() {
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg("exit 7");
        let captured = run_captured(cmd, b"", Duration::from_secs(5))
            .await
            .expect("run");
        assert!(!captured.success());
        assert_eq!(captured.exit_code(), 7);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn kills_process_group_on_timeout() {
        // The background sleep inherits stdout, so killing only the shell
        // would leave the pipe open and the reader blocked.
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg("sleep 30 & exec sleep 30");
        let started = std::time::Instant::now();
        let captured = run_captured(cmd, b"", Duration::from_millis(200))
            .await
            .expect("run");
        assert!(captured.timed_out);
        assert!(!captured.success());
        assert_eq!(captured.exit_code(), -1);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "timeout was not enforced promptly: {:?}",
            started.elapsed()
        );
    }
}
