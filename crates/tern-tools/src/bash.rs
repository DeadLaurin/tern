//! The `bash` tool and its background job manager.
//!
//! Ported from `internal/tools/bash.go` plus the `bash_unix.go` /
//! `bash_windows.go` platform shims.
//!
//! Foreground commands are spawned in their own process group so that a
//! timeout or cancellation can terminate the whole process tree instead of
//! leaving orphans behind. Captured output goes through a
//! [`BoundedBuffer`], which keeps only the most recent bytes and reports how
//! much was dropped, so a noisy command can never exhaust memory.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};

use crate::error::ToolError;
use crate::registry::{
    DEFAULT_OUTPUT_CAP, OutputStream, StreamCallback, TOOL_BASH, Tool, ToolContext, ToolResult,
    truncate_once,
};
use crate::sandbox::{SandboxPolicy, wrap_command};

/// Default foreground timeout in seconds.
pub const DEFAULT_BASH_TIMEOUT_SECS: u64 = 60;
/// Maximum foreground timeout in seconds.
pub const MAX_BASH_TIMEOUT_SECS: u64 = 600;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

// ---------------------------------------------------------------------------
// bounded output capture
// ---------------------------------------------------------------------------

fn rune_start_offset(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .take_while(|byte| (**byte & 0xC0) == 0x80)
        .count()
}

fn rune_len(lead: u8) -> usize {
    match lead {
        0x00..=0x7F => 1,
        0xC0..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF7 => 4,
        // Invalid lead byte: treat as a single-byte "rune".
        _ => 1,
    }
}

fn trim_incomplete_suffix(bytes: &[u8]) -> &[u8] {
    if bytes.is_empty() {
        return bytes;
    }
    let mut index = bytes.len() - 1;
    while index > 0 && (bytes[index] & 0xC0) == 0x80 {
        index -= 1;
    }
    if index + rune_len(bytes[index]) > bytes.len() {
        &bytes[..index]
    } else {
        bytes
    }
}

/// Keeps at most `max` bytes of process output, retaining the most recent
/// bytes and reporting how much was dropped. Writes never split a UTF-8 rune
/// at the retained boundary.
#[derive(Debug, Clone)]
pub struct BoundedBuffer {
    buf: Vec<u8>,
    max: usize,
    dropped: usize,
}

impl BoundedBuffer {
    /// Creates a buffer capped at `max` bytes; zero selects
    /// [`DEFAULT_OUTPUT_CAP`].
    pub fn new(max: usize) -> Self {
        Self {
            buf: Vec::new(),
            max: if max == 0 { DEFAULT_OUTPUT_CAP } else { max },
            dropped: 0,
        }
    }

    /// Appends `chunk`, dropping the oldest bytes once the cap is reached.
    pub fn write(&mut self, chunk: &[u8]) {
        let length = chunk.len();
        if length == 0 {
            return;
        }
        if length >= self.max {
            let mut start = length - self.max;
            start += rune_start_offset(&chunk[start..]);
            self.dropped += self.buf.len() + start;
            self.buf.clear();
            self.buf.extend_from_slice(&chunk[start..]);
            return;
        }
        if self.buf.len() + length > self.max {
            let overflow = self.buf.len() + length - self.max;
            let start = overflow + rune_start_offset(&self.buf[overflow..]);
            self.dropped += start;
            self.buf.drain(..start);
        }
        if self.buf.is_empty() {
            // Do not let the new tail begin in the middle of a rune that was
            // dropped with the old prefix.
            let skip = rune_start_offset(chunk);
            self.dropped += skip;
            self.buf.extend_from_slice(&chunk[skip..]);
            return;
        }
        self.buf.extend_from_slice(chunk);
    }

    /// Renders the retained output, prefixed with a drop marker when earlier
    /// bytes were discarded.
    pub fn as_string(&self) -> String {
        let buf = if self.buf.is_empty() {
            &self.buf[..]
        } else {
            &self.buf[rune_start_offset(&self.buf)..]
        };
        let text = String::from_utf8_lossy(trim_incomplete_suffix(buf)).into_owned();
        if self.dropped > 0 {
            format!("[... {} earlier chars dropped ...]\n{text}", self.dropped)
        } else {
            text
        }
    }

    /// Number of bytes dropped so far.
    pub fn dropped(&self) -> usize {
        self.dropped
    }

    /// Reports whether nothing has been captured.
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }
}

impl Default for BoundedBuffer {
    fn default() -> Self {
        Self::new(0)
    }
}

// ---------------------------------------------------------------------------
// shell configuration
// ---------------------------------------------------------------------------

#[cfg(windows)]
fn default_shell() -> Vec<String> {
    ["powershell", "-NoProfile", "-NonInteractive", "-Command"]
        .map(str::to_string)
        .to_vec()
}

#[cfg(not(windows))]
fn default_shell() -> Vec<String> {
    ["sh", "-c"].map(str::to_string).to_vec()
}

fn filepath_base(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// Returns the shell executable and the arguments that must precede the
/// command string.
pub fn shell_spec(shell: Option<&str>) -> Vec<String> {
    let trimmed = shell.map(str::trim).unwrap_or_default();
    if trimmed.is_empty() {
        return default_shell();
    }
    let mut fields: Vec<String> = trimmed.split_whitespace().map(str::to_string).collect();
    if fields.is_empty() {
        return default_shell();
    }
    let name = filepath_base(&fields[0]).to_ascii_lowercase();

    #[cfg(windows)]
    {
        match name.as_str() {
            "cmd" | "cmd.exe" => fields.push("/C".to_string()),
            "powershell" | "powershell.exe" | "pwsh" | "pwsh.exe" => {
                fields.push("-NoProfile".to_string());
                fields.push("-NonInteractive".to_string());
                fields.push("-Command".to_string());
            }
            _ => fields.push("-c".to_string()),
        }
    }
    #[cfg(not(windows))]
    {
        let _ = name;
        fields.push("-c".to_string());
    }
    fields
}

/// Environment variables that keep shell commands from blocking on an
/// interactive prompt the agent can never answer.
pub const NON_INTERACTIVE_DEFAULTS: [(&str, &str); 5] = [
    ("GIT_TERMINAL_PROMPT", "0"),
    ("PAGER", "cat"),
    ("GIT_PAGER", "cat"),
    ("CI", "true"),
    ("DEBIAN_FRONTEND", "noninteractive"),
];

fn process_env() -> Vec<(String, String)> {
    std::env::vars_os()
        .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
        .collect()
}

fn env_key_matches(name: &str, key: &str) -> bool {
    if cfg!(windows) {
        name.eq_ignore_ascii_case(key)
    } else {
        name == key
    }
}

/// Returns `base` (the current process environment when `None`) augmented with
/// [`NON_INTERACTIVE_DEFAULTS`]. Caller-provided values always win.
pub fn non_interactive_env(base: Option<Vec<(String, String)>>) -> Vec<(String, String)> {
    let base = base.unwrap_or_else(process_env);
    let mut out = base.clone();
    for (key, value) in NON_INTERACTIVE_DEFAULTS {
        if base.iter().any(|(name, _)| env_key_matches(name, key)) {
            continue;
        }
        out.push((key.to_string(), value.to_string()));
    }
    out
}

/// Returns the shell executable and the arguments (prefix plus command
/// string) that should be spawned, before sandbox wrapping.
fn shell_invocation(spec: &[String], command: &str) -> (String, Vec<String>) {
    let (program, prefix): (&str, &[String]) = match spec.split_first() {
        Some((program, rest)) => (program.as_str(), rest),
        None => ("sh", &[]),
    };
    let mut args = prefix.to_vec();
    args.push(command.to_string());
    (program.to_string(), args)
}

fn build_shell_command(
    spec: &[String],
    command: &str,
    work_dir: &Path,
    env: &[(String, String)],
    sandbox: &SandboxPolicy,
) -> Command {
    let (program, args) = shell_invocation(spec, command);
    let (program, args) = wrap_command(work_dir, &program, &args, sandbox);
    let mut cmd = Command::new(program);
    cmd.args(args);
    cmd.current_dir(work_dir);
    cmd.env_clear();
    cmd.envs(non_interactive_env(None));
    cmd.envs(env.iter().map(|(key, value)| (key, value)));
    cmd
}

#[cfg(unix)]
fn configure_process_group(cmd: &mut Command) {
    cmd.process_group(0);
}

#[cfg(not(unix))]
fn configure_process_group(_cmd: &mut Command) {}

#[cfg(unix)]
fn signal_pid(pid: u32, force: bool) -> io::Result<()> {
    if pid == 0 {
        return Ok(());
    }
    let signal = if force { libc::SIGKILL } else { libc::SIGTERM };
    // Negative pid targets the whole process group created at spawn time.
    let rc = unsafe { libc::kill(-(pid as libc::pid_t), signal) };
    if rc == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::ESRCH) {
        Ok(())
    } else {
        Err(err)
    }
}

#[cfg(unix)]
fn kill_child_tree(child: &mut Child) -> io::Result<()> {
    if let Some(pid) = child.id()
        && signal_pid(pid, true).is_ok()
    {
        return Ok(());
    }
    child.start_kill()
}

#[cfg(not(unix))]
fn kill_child_tree(child: &mut Child) -> io::Result<()> {
    child.start_kill()
}

async fn pump<R>(
    mut reader: R,
    output: Arc<Mutex<BoundedBuffer>>,
    callback: Option<StreamCallback>,
    stream: OutputStream,
) where
    R: AsyncRead + Unpin + Send + 'static,
{
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => break,
            Ok(read) => {
                lock(&output).write(&chunk[..read]);
                if let Some(callback) = &callback {
                    callback(stream, &String::from_utf8_lossy(&chunk[..read]));
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

// ---------------------------------------------------------------------------
// background jobs
// ---------------------------------------------------------------------------

/// Lifecycle state of a background job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobStatus {
    /// The process is still running.
    #[default]
    Running,
    /// The process exited successfully.
    Completed,
    /// The process exited non-zero.
    Failed,
    /// The process was terminated by the tool.
    Killed,
}

impl JobStatus {
    /// The lowercase wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Killed => "killed",
        }
    }
}

impl std::fmt::Display for JobStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A point-in-time view of a background job.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobSnapshot {
    /// Job identifier, `job-N`.
    pub id: String,
    /// Command string that was executed.
    pub command: String,
    /// Process id of the shell.
    pub pid: u32,
    /// Current lifecycle state.
    pub status: JobStatus,
    /// Exit code, or `-1` when the process was signalled or still running.
    pub exit_code: i32,
    /// Captured output.
    pub output: String,
    /// Wall-clock start time.
    pub started_at: SystemTime,
    /// Elapsed run time.
    pub duration: Duration,
}

impl JobSnapshot {
    /// Elapsed run time in whole milliseconds.
    pub fn elapsed_ms(&self) -> u64 {
        self.duration.as_millis() as u64
    }

    /// Reports whether the job is still running.
    pub fn is_running(&self) -> bool {
        self.status == JobStatus::Running
    }
}

#[derive(Debug)]
struct JobState {
    child: Option<Child>,
    pending_exit: Option<(JobStatus, i32, Duration, Instant)>,
    status: JobStatus,
    exit_code: i32,
    duration: Duration,
}

#[derive(Debug)]
struct Job {
    id: String,
    command: String,
    pid: u32,
    started: Instant,
    started_at: SystemTime,
    output: Arc<Mutex<BoundedBuffer>>,
    open_pumps: Arc<AtomicUsize>,
    state: Mutex<JobState>,
    kill_requested: AtomicBool,
}

struct PumpGuard(Arc<AtomicUsize>);

impl Drop for PumpGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

impl Job {
    /// Reaps the child if it exited and transitions to its final state once
    /// stdout/stderr pipe pumps have drained (or after a short grace window).
    fn refresh(&self) {
        let mut state = lock(&self.state);
        if let Some(child) = state.child.as_mut() {
            match child.try_wait() {
                Ok(Some(status)) => {
                    let killed = self.kill_requested.load(Ordering::SeqCst);
                    let final_status = if killed {
                        JobStatus::Killed
                    } else if status.success() {
                        JobStatus::Completed
                    } else {
                        JobStatus::Failed
                    };
                    state.pending_exit = Some((
                        final_status,
                        status.code().unwrap_or(-1),
                        self.started.elapsed(),
                        Instant::now(),
                    ));
                    state.child = None;
                }
                Ok(None) => {}
                Err(_) => {
                    state.pending_exit = Some((
                        JobStatus::Failed,
                        -1,
                        self.started.elapsed(),
                        Instant::now(),
                    ));
                    state.child = None;
                }
            }
        }
        if let Some((final_status, exit_code, duration, exited_at)) = state.pending_exit
            && (self.open_pumps.load(Ordering::Acquire) == 0
                || exited_at.elapsed() >= Duration::from_secs(2))
        {
            state.status = final_status;
            state.exit_code = exit_code;
            state.duration = duration;
            state.pending_exit = None;
        }
    }

    fn exited(&self) -> bool {
        self.refresh();
        lock(&self.state).status != JobStatus::Running
    }

    fn snapshot(&self) -> JobSnapshot {
        let state = lock(&self.state);
        let duration = if state.status == JobStatus::Running {
            self.started.elapsed()
        } else {
            state.duration
        };
        JobSnapshot {
            id: self.id.clone(),
            command: self.command.clone(),
            pid: self.pid,
            status: state.status,
            exit_code: state.exit_code,
            output: lock(&self.output).as_string(),
            started_at: self.started_at,
            duration,
        }
    }

    fn kill_direct(&self) -> io::Result<()> {
        let mut state = lock(&self.state);
        if let Some(child) = state.child.as_mut() {
            child.start_kill()?;
        }
        Ok(())
    }

    #[cfg(unix)]
    fn signal(&self, force: bool) -> io::Result<()> {
        match signal_pid(self.pid, force) {
            Ok(()) => Ok(()),
            Err(err) if force => {
                let _ = err;
                self.kill_direct()
            }
            Err(err) => Err(err),
        }
    }

    #[cfg(not(unix))]
    fn signal(&self, _force: bool) -> io::Result<()> {
        self.kill_direct()
    }

    async fn wait_exited(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if self.exited() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

#[derive(Debug, Default)]
struct JobsInner {
    jobs: BTreeMap<String, Arc<Job>>,
    seq: usize,
    closed: bool,
}

/// Owns the background processes started by the bash tool.
#[derive(Debug, Default, Clone)]
pub struct JobManager {
    inner: Arc<Mutex<JobsInner>>,
}

impl JobManager {
    /// Returns an empty job manager.
    pub fn new() -> Self {
        Self::default()
    }

    /// Launches `command` in a background job and returns its initial
    /// snapshot.
    pub async fn start(
        &self,
        spec: &[String],
        command: &str,
        work_dir: &Path,
        max_output: usize,
        env: &[(String, String)],
    ) -> Result<JobSnapshot, ToolError> {
        self.start_with_policy(
            spec,
            command,
            work_dir,
            max_output,
            env,
            &SandboxPolicy::default(),
        )
        .await
    }

    /// Launches `command` in a background job, honouring `sandbox`.
    pub async fn start_with_policy(
        &self,
        spec: &[String],
        command: &str,
        work_dir: &Path,
        max_output: usize,
        env: &[(String, String)],
        sandbox: &SandboxPolicy,
    ) -> Result<JobSnapshot, ToolError> {
        if command.trim().is_empty() {
            return Err(ToolError::new(TOOL_BASH, "command must not be empty"));
        }

        let id = {
            let mut inner = lock(&self.inner);
            if inner.closed {
                return Err(ToolError::new(TOOL_BASH, "job manager is closed"));
            }
            inner.seq += 1;
            format!("job-{}", inner.seq)
        };

        let mut cmd = build_shell_command(spec, command, work_dir, env, sandbox);
        configure_process_group(&mut cmd);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd
            .spawn()
            .map_err(|err| ToolError::new(TOOL_BASH, format!("spawn shell: {err}")))?;
        let pid = child.id().unwrap_or_default();
        let output = Arc::new(Mutex::new(BoundedBuffer::new(max_output)));
        let open_pumps = Arc::new(AtomicUsize::new(0));
        if let Some(stdout) = child.stdout.take() {
            open_pumps.fetch_add(1, Ordering::Relaxed);
            let guard = PumpGuard(Arc::clone(&open_pumps));
            let out_buf = Arc::clone(&output);
            tokio::spawn(async move {
                let _guard = guard;
                pump(stdout, out_buf, None, OutputStream::Stdout).await;
            });
        }
        if let Some(stderr) = child.stderr.take() {
            open_pumps.fetch_add(1, Ordering::Relaxed);
            let guard = PumpGuard(Arc::clone(&open_pumps));
            let out_buf = Arc::clone(&output);
            tokio::spawn(async move {
                let _guard = guard;
                pump(stderr, out_buf, None, OutputStream::Stderr).await;
            });
        }

        let job = Arc::new(Job {
            id: id.clone(),
            command: command.to_string(),
            pid,
            started: Instant::now(),
            started_at: SystemTime::now(),
            output,
            open_pumps,
            state: Mutex::new(JobState {
                child: Some(child),
                pending_exit: None,
                status: JobStatus::Running,
                exit_code: 0,
                duration: Duration::ZERO,
            }),
            kill_requested: AtomicBool::new(false),
        });
        job.refresh();
        let snapshot = job.snapshot();

        let mut inner = lock(&self.inner);
        if inner.closed {
            return Err(ToolError::new(TOOL_BASH, "job manager is closed"));
        }
        inner.jobs.insert(id, job);
        drop(inner);
        Ok(snapshot)
    }

    /// Returns the latest snapshot for `id`.
    pub fn poll(&self, id: &str) -> Option<JobSnapshot> {
        let job = { lock(&self.inner).jobs.get(id).cloned() }?;
        job.refresh();
        Some(job.snapshot())
    }

    /// Returns snapshots for all known jobs in creation order.
    pub fn list(&self) -> Vec<JobSnapshot> {
        let mut jobs: Vec<Arc<Job>> = lock(&self.inner).jobs.values().cloned().collect();
        jobs.sort_by(|a, b| job_order(&a.id, &b.id));
        jobs.iter()
            .map(|job| {
                job.refresh();
                job.snapshot()
            })
            .collect()
    }

    /// Returns snapshots for all known jobs, newest first.
    pub fn list_snapshots(&self) -> Vec<JobSnapshot> {
        let mut snapshots = self.list();
        snapshots.reverse();
        snapshots
    }

    /// Returns the current snapshot for `id`, including the latest captured
    /// output tail. Unlike [`JobManager::poll`] this never errors; unknown ids
    /// simply yield `None`.
    pub fn snapshot(&self, id: &str) -> Option<JobSnapshot> {
        self.poll(id)
    }

    /// Terminates a running background job and returns whether a running job
    /// was found and signalled.
    ///
    /// The call is synchronous so the TUI and web UI can kill a job from event
    /// handlers. The polite `SIGTERM` is sent immediately; a forceful kill is
    /// scheduled when a Tokio runtime is available.
    pub fn kill_job(&self, id: &str) -> bool {
        let job = { lock(&self.inner).jobs.get(id).cloned() };
        let Some(job) = job else {
            return false;
        };
        if job.exited() {
            return false;
        }
        job.kill_requested.store(true, Ordering::SeqCst);
        let signalled = job.signal(false).is_ok();
        if !signalled {
            return false;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let job = Arc::clone(&job);
            handle.spawn(async move {
                tokio::time::sleep(Duration::from_secs(2)).await;
                if !job.exited() {
                    let _ = job.signal(true);
                }
            });
        }
        true
    }

    /// Terminates a job (politely, then forcefully) and returns its final
    /// snapshot.
    pub async fn kill(&self, id: &str) -> Result<JobSnapshot, ToolError> {
        let job = { lock(&self.inner).jobs.get(id).cloned() }
            .ok_or_else(|| ToolError::new(TOOL_BASH, format!("unknown job {id:?}")))?;
        terminate_job(&job).await;
        Ok(job.snapshot())
    }

    /// Terminates every running job. It is safe to call more than once.
    pub async fn close(&self) -> Result<(), ToolError> {
        let jobs = {
            let mut inner = lock(&self.inner);
            if inner.closed {
                return Ok(());
            }
            inner.closed = true;
            inner.jobs.values().cloned().collect::<Vec<_>>()
        };

        let mut errors = Vec::new();
        for job in jobs {
            terminate_job(&job).await;
            if !job.exited() && !job.wait_exited(Duration::from_secs(5)).await {
                errors.push(format!("job {} did not exit", job.id));
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(ToolError::new(TOOL_BASH, errors.join("; ")))
        }
    }
}

async fn terminate_job(job: &Job) {
    if job.exited() {
        return;
    }
    job.kill_requested.store(true, Ordering::SeqCst);

    let _ = job.signal(false);
    if job.wait_exited(Duration::from_secs(2)).await {
        return;
    }
    let _ = job.signal(true);
    let _ = job.wait_exited(Duration::from_secs(2)).await;
}

fn job_number(id: &str) -> Option<usize> {
    let suffix = id.strip_prefix("job-")?;
    if suffix.is_empty() || !suffix.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    suffix.parse().ok()
}

fn job_order(a: &str, b: &str) -> std::cmp::Ordering {
    match (job_number(a), job_number(b)) {
        (Some(left), Some(right)) => left.cmp(&right),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => a.cmp(b),
    }
}

fn format_job_snapshot(snapshot: &JobSnapshot) -> String {
    let mut out = format!(
        "job_id: {}\nstatus: {}\ncommand: {}",
        snapshot.id, snapshot.status, snapshot.command
    );
    if snapshot.pid != 0 {
        out.push_str(&format!("\npid: {}", snapshot.pid));
    }
    if snapshot.status != JobStatus::Running {
        out.push_str(&format!("\nexit_code: {}", snapshot.exit_code));
    }
    out.push_str("\noutput:");
    if snapshot.output.is_empty() {
        out.push_str(" (none yet)");
    } else {
        out.push('\n');
        out.push_str(&snapshot.output);
    }
    out
}

// ---------------------------------------------------------------------------
// bash tool
// ---------------------------------------------------------------------------

/// Executes shell commands, foreground or background.
#[derive(Debug, Default, Clone)]
pub struct BashTool {
    jobs: JobManager,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BashArgs {
    #[serde(default)]
    command: String,
    #[serde(default)]
    action: String,
    #[serde(default)]
    job_id: String,
    #[serde(default)]
    background: bool,
    #[serde(default)]
    timeout_seconds: i64,
}

enum RunOutcome {
    Exited(io::Result<std::process::ExitStatus>),
    TimedOut,
    Cancelled,
}

impl BashTool {
    /// Returns a bash tool with its own job manager.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns a bash tool sharing `manager`.
    pub fn with_manager(manager: JobManager) -> Self {
        Self { jobs: manager }
    }

    /// Returns a bash tool sharing a reference-counted job manager.
    pub fn with_jobs(jobs: Arc<JobManager>) -> Self {
        Self {
            jobs: (*jobs).clone(),
        }
    }

    /// Returns a reference-counted handle to the tool's job manager.
    pub fn job_manager(&self) -> Arc<JobManager> {
        Arc::new(self.jobs.clone())
    }

    /// Returns the tool's job manager.
    pub fn jobs(&self) -> &JobManager {
        &self.jobs
    }

    fn schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "Shell command to execute. Chain dependent steps with && in one call (e.g. \"cargo build && cargo test\") instead of separate calls. Prefer the read, grep, glob, edit, and multi_edit tools for inspecting or editing files."},
                "action": {"type": "string", "enum": ["run", "poll", "kill"], "description": "run executes a command (default); poll reads a background job's output and status; kill terminates a background job."},
                "job_id": {"type": "string", "description": "Background job id returned by a run with background=true; required for poll and kill."},
                "background": {"type": "boolean", "description": "Run as a managed background job and return its job_id. Use for dev servers, file watchers, REPLs, or any long-running process; then poll the job instead of waiting for the foreground timeout."},
                "timeout_seconds": {"type": "integer", "description": "Foreground timeout in seconds (default 60, max 600). Only for commands that finish on their own; do not use it to wait on servers or watchers.", "minimum": 1, "maximum": 600}
            },
            "additionalProperties": false
        })
    }

    async fn start_background(
        &self,
        ctx: &ToolContext,
        args: &BashArgs,
    ) -> Result<ToolResult, ToolError> {
        let spec = shell_spec(ctx.shell.as_deref());
        let snapshot = self
            .jobs
            .start_with_policy(
                &spec,
                &args.command,
                &ctx.working_dir(),
                ctx.output_limit(),
                &ctx.env,
                &ctx.sandbox,
            )
            .await?;
        let output = format!(
            "started background job {} (pid {})\ncommand: {}",
            snapshot.id, snapshot.pid, snapshot.command
        );
        Ok(ToolResult::new(output)
            .with_metadata("job_id", json!(snapshot.id))
            .with_metadata("pid", json!(snapshot.pid))
            .with_metadata("status", json!(snapshot.status.as_str())))
    }

    fn poll(&self, ctx: &ToolContext, job_id: &str) -> Result<ToolResult, ToolError> {
        if job_id.is_empty() {
            return Err(ToolError::new(
                TOOL_BASH,
                "action \"poll\" requires \"job_id\"",
            ));
        }
        let snapshot = self
            .jobs
            .poll(job_id)
            .ok_or_else(|| ToolError::new(TOOL_BASH, format!("unknown job {job_id:?}")))?;
        Ok(ToolResult {
            output: ctx.truncate(&format_job_snapshot(&snapshot)),
            metadata: Map::from_iter([
                ("job_id".to_string(), json!(snapshot.id)),
                ("status".to_string(), json!(snapshot.status.as_str())),
                ("exit_code".to_string(), json!(snapshot.exit_code)),
            ]),
            ..ToolResult::default()
        })
    }

    async fn kill(&self, ctx: &ToolContext, job_id: &str) -> Result<ToolResult, ToolError> {
        if job_id.is_empty() {
            return Err(ToolError::new(
                TOOL_BASH,
                "action \"kill\" requires \"job_id\"",
            ));
        }
        let snapshot = self.jobs.kill(job_id).await?;
        Ok(ToolResult {
            output: ctx.truncate(&format_job_snapshot(&snapshot)),
            metadata: Map::from_iter([
                ("job_id".to_string(), json!(snapshot.id)),
                ("status".to_string(), json!(snapshot.status.as_str())),
                ("exit_code".to_string(), json!(snapshot.exit_code)),
            ]),
            ..ToolResult::default()
        })
    }

    async fn run_foreground(
        &self,
        ctx: &ToolContext,
        args: &BashArgs,
    ) -> Result<ToolResult, ToolError> {
        let timeout_secs = if args.timeout_seconds <= 0 {
            DEFAULT_BASH_TIMEOUT_SECS
        } else {
            (args.timeout_seconds as u64).min(MAX_BASH_TIMEOUT_SECS)
        };

        let spec = shell_spec(ctx.shell.as_deref());
        let mut cmd = build_shell_command(
            &spec,
            &args.command,
            &ctx.working_dir(),
            &ctx.env,
            &ctx.sandbox,
        );
        configure_process_group(&mut cmd);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd
            .spawn()
            .map_err(|err| ToolError::new(TOOL_BASH, format!("spawn shell: {err}")))?;

        let output = Arc::new(Mutex::new(BoundedBuffer::new(ctx.output_limit())));
        let mut readers = Vec::new();
        if let Some(stdout) = child.stdout.take() {
            readers.push(tokio::spawn(pump(
                stdout,
                Arc::clone(&output),
                ctx.on_output.clone(),
                OutputStream::Stdout,
            )));
        }
        if let Some(stderr) = child.stderr.take() {
            readers.push(tokio::spawn(pump(
                stderr,
                Arc::clone(&output),
                ctx.on_output.clone(),
                OutputStream::Stderr,
            )));
        }

        let started = Instant::now();
        let deadline = tokio::time::sleep(Duration::from_secs(timeout_secs));
        tokio::pin!(deadline);

        // The exit branch is polled first so that a command which finished
        // just as the deadline fired is never misreported as timed out.
        let outcome = tokio::select! {
            biased;
            status = child.wait() => RunOutcome::Exited(status),
            _ = &mut deadline => RunOutcome::TimedOut,
            _ = ctx.cancellation.cancelled() => RunOutcome::Cancelled,
        };

        let mut exit_code: i32 = 0;
        let mut status_msg: Option<String> = None;
        match outcome {
            RunOutcome::Exited(Ok(status)) => {
                if !status.success() {
                    exit_code = status.code().unwrap_or(-1);
                    status_msg = Some(format!("command exited with status {exit_code}"));
                }
            }
            RunOutcome::Exited(Err(err)) => {
                return Err(ToolError::new(TOOL_BASH, format!("wait for shell: {err}")));
            }
            RunOutcome::TimedOut => {
                let _ = kill_child_tree(&mut child);
                let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
                exit_code = -1;
                status_msg = Some(format!("command timed out after {timeout_secs}s"));
            }
            RunOutcome::Cancelled => {
                let _ = kill_child_tree(&mut child);
                let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
                exit_code = -1;
                status_msg = Some("command cancelled".to_string());
            }
        }

        // Let the pumps drain the pipes, but never wait forever on a
        // grandchild that inherited them.
        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            for reader in readers {
                let _ = reader.await;
            }
        })
        .await;

        let mut text = truncate_once(&lock(&output).as_string(), ctx.output_limit());
        if let Some(message) = &status_msg {
            let trimmed = text.trim_end_matches('\n');
            text = if trimmed.is_empty() {
                format!("({message})")
            } else {
                format!("{trimmed}\n({message})")
            };
        }

        Ok(ToolResult {
            output: text,
            is_error: status_msg.is_some(),
            metadata: Map::from_iter([
                ("exit_code".to_string(), json!(exit_code)),
                (
                    "timed_out".to_string(),
                    json!(
                        status_msg
                            .as_deref()
                            .is_some_and(|message| message.contains("timed out"))
                    ),
                ),
                (
                    "duration_ms".to_string(),
                    json!(started.elapsed().as_millis() as u64),
                ),
            ]),
            diff: None,
        })
    }
}

#[async_trait]
impl Tool for BashTool {
    fn name(&self) -> &'static str {
        TOOL_BASH
    }

    fn description(&self) -> &'static str {
        "Execute a shell command in the workspace. Prefer the native read, grep, glob, edit, and multi_edit tools for inspecting and editing files; use bash for builds, tests, and commands that have no native tool. Chain dependent steps with && in a single call rather than making several round-trips. Pass background=true for dev servers, watchers, and other long-running processes so the foreground call does not block until the timeout, then read output with action=poll and stop it with action=kill using its job_id."
    }

    fn parameters_schema(&self) -> Value {
        Self::schema()
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        let args: BashArgs = crate::files::parse_args(TOOL_BASH, &args)?;
        let action = if args.action.trim().is_empty() {
            "run"
        } else {
            args.action.trim()
        };

        match action {
            "run" => {
                if args.command.trim().is_empty() {
                    return Err(ToolError::new(
                        TOOL_BASH,
                        "missing required argument \"command\"",
                    ));
                }
                if args.background {
                    self.start_background(ctx, &args).await
                } else {
                    self.run_foreground(ctx, &args).await
                }
            }
            "poll" => self.poll(ctx, args.job_id.trim()),
            "kill" => self.kill(ctx, args.job_id.trim()).await,
            other => Err(ToolError::new(
                TOOL_BASH,
                format!("unknown action {other:?} (want run, poll, or kill)"),
            )),
        }
    }

    async fn shutdown(&self) -> Result<(), ToolError> {
        self.jobs.close().await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use serde_json::json;

    use super::*;
    use crate::registry::{DEFAULT_OUTPUT_CAP, OutputStream, ToolContext};
    use crate::test_support::{ctx_for, run_tool, workspace};

    #[test]
    fn bounded_buffer_never_splits_utf8() {
        let cases: [(&str, usize, String); 6] = [
            ("two byte runes", 7, "é".repeat(30)),
            ("three byte runes", 8, "日".repeat(30)),
            ("four byte runes", 9, "🙂".repeat(30)),
            ("mixed", 13, "aé日🙂".repeat(40)),
            ("tiny", 1, "é日🙂".repeat(10)),
            ("one byte", 3, "abcdef".to_string()),
        ];
        for (name, max, input) in cases {
            let mut buffer = BoundedBuffer::new(max);
            let data = input.as_bytes();
            let mut index = 0;
            while index < data.len() {
                let mut step = 1 + (index % 5);
                if index + step > data.len() {
                    step = data.len() - index;
                }
                buffer.write(&data[index..index + step]);
                index += step;
                let text = buffer.as_string();
                assert!(
                    std::str::from_utf8(text.as_bytes()).is_ok(),
                    "{name}: invalid UTF-8 after chunk at {index}: {text:?}"
                );
            }
            let text = buffer.as_string();
            assert!(
                std::str::from_utf8(text.as_bytes()).is_ok(),
                "{name}: {text:?}"
            );
            if !text.contains("dropped") && text.len() > max {
                panic!("{name}: buffer exceeds max without a drop marker: {text:?}");
            }
        }
    }

    #[test]
    fn bounded_buffer_retains_recent_valid_tail() {
        let mut buffer = BoundedBuffer::new(5);
        buffer.write("ab日🙂".as_bytes());
        let text = buffer.as_string();
        assert!(std::str::from_utf8(text.as_bytes()).is_ok(), "{text:?}");
        assert!(text.contains('🙂'), "{text:?}");
    }

    #[test]
    fn bounded_buffer_byte_at_a_time() {
        for max in [1usize, 2, 3, 4, 5, 7] {
            let mut buffer = BoundedBuffer::new(max);
            let data = "aé日🙂".repeat(20);
            for (index, byte) in data.as_bytes().iter().enumerate() {
                buffer.write(&[*byte]);
                let text = buffer.as_string();
                assert!(
                    std::str::from_utf8(text.as_bytes()).is_ok(),
                    "max={max} invalid UTF-8 at byte {index}: {text:?}"
                );
            }
        }
    }

    #[test]
    fn bounded_buffer_defaults_and_dropped_bytes() {
        assert_eq!(BoundedBuffer::new(0).as_string(), "");
        let mut buffer = BoundedBuffer::default();
        assert!(buffer.is_empty());
        buffer.write(b"abc");
        assert_eq!(buffer.as_string(), "abc");
        assert_eq!(buffer.dropped(), 0);
        let mut tiny = BoundedBuffer::new(2);
        tiny.write(b"abcde");
        assert!(tiny.dropped() > 0);
    }

    #[test]
    fn non_interactive_env_adds_defaults() {
        let base = vec![
            ("PATH".to_string(), "/usr/bin:/bin".to_string()),
            ("HOME".to_string(), "/tmp/home".to_string()),
        ];
        let env = non_interactive_env(Some(base.clone()));
        assert_eq!(env.len(), base.len() + NON_INTERACTIVE_DEFAULTS.len());
        for (key, value) in NON_INTERACTIVE_DEFAULTS {
            let matches: Vec<&String> = env
                .iter()
                .filter(|(name, _)| name == key)
                .map(|(_, value)| value)
                .collect();
            assert_eq!(matches.len(), 1, "{key} appears {} times", matches.len());
            assert_eq!(matches[0], value, "{key}");
        }
        // Original entries are preserved verbatim and in order.
        for (index, entry) in base.iter().enumerate() {
            assert_eq!(&env[index], entry, "env[{index}]");
        }
    }

    #[test]
    fn non_interactive_env_keeps_user_values() {
        let base: Vec<(String, String)> = [
            ("GIT_TERMINAL_PROMPT", "1"),
            ("PAGER", "less"),
            ("GIT_PAGER", "delta"),
            ("CI", "false"),
            ("DEBIAN_FRONTEND", "dialog"),
            ("PATH", "/usr/bin:/bin"),
        ]
        .iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect();
        let env = non_interactive_env(Some(base.clone()));
        assert_eq!(env.len(), base.len());
        for (key, value) in [
            ("GIT_TERMINAL_PROMPT", "1"),
            ("PAGER", "less"),
            ("GIT_PAGER", "delta"),
            ("CI", "false"),
            ("DEBIAN_FRONTEND", "dialog"),
        ] {
            let found = env
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value);
            assert_eq!(found.map(String::as_str), Some(value), "{key}");
        }
    }

    #[test]
    fn shell_spec_defaults_and_overrides() {
        let default = shell_spec(None);
        assert!(!default.is_empty());
        let default = shell_spec(Some("  "));
        assert!(!default.is_empty());

        #[cfg(not(windows))]
        {
            assert_eq!(shell_spec(None), vec!["sh".to_string(), "-c".to_string()]);
            assert_eq!(
                shell_spec(Some("bash")),
                vec!["bash".to_string(), "-c".to_string()]
            );
            assert_eq!(
                shell_spec(Some("/usr/local/bin/zsh -e")),
                vec![
                    "/usr/local/bin/zsh".to_string(),
                    "-e".to_string(),
                    "-c".to_string()
                ]
            );
        }
    }

    #[tokio::test]
    async fn foreground_echo_and_non_zero_exit() {
        let dir = workspace();
        let ctx = ctx_for(dir.path());
        let tool = BashTool::new();

        let res = run_tool(&tool, &ctx, json!({"command": "echo hello"}))
            .await
            .unwrap();
        assert_eq!(res.output.trim(), "hello");
        assert!(!res.is_error);
        assert_eq!(res.metadata["exit_code"], json!(0));

        let res = run_tool(&tool, &ctx, json!({"command": "echo oops; exit 3"}))
            .await
            .unwrap();
        assert!(res.is_error);
        assert!(res.output.contains("oops"), "{}", res.output);
        assert!(res.output.contains("status 3"), "{}", res.output);
        assert_eq!(res.metadata["exit_code"], json!(3));

        let err = run_tool(&tool, &ctx, json!({"command": ""}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("command"), "{err}");
        let err = run_tool(&tool, &ctx, json!({"action": "bogus"}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unknown action"), "{err}");

        tool.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn foreground_timeout_and_cancellation() {
        let dir = workspace();
        let ctx = ctx_for(dir.path());
        let tool = BashTool::new();

        let started = Instant::now();
        let res = run_tool(
            &tool,
            &ctx,
            json!({"command": "sleep 5", "timeout_seconds": 1}),
        )
        .await
        .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "{:?}",
            started.elapsed()
        );
        assert!(res.is_error);
        assert!(res.output.contains("timed out"), "{}", res.output);
        assert_eq!(res.metadata["timed_out"], json!(true));

        let token = tokio_util::sync::CancellationToken::new();
        let ctx = ctx_for(dir.path()).with_cancellation(token.clone());
        let canceller = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            canceller.cancel();
        });
        let started = Instant::now();
        let res = run_tool(&tool, &ctx, json!({"command": "sleep 5"}))
            .await
            .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "{:?}",
            started.elapsed()
        );
        assert!(res.is_error);
        assert!(res.output.contains("cancelled"), "{}", res.output);

        tool.shutdown().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn background_poll_kill_and_close() {
        let dir = workspace();
        let ctx = ctx_for(dir.path());
        let tool = BashTool::new();

        let res = run_tool(
            &tool,
            &ctx,
            json!({"command": "echo started; sleep 30", "background": true}),
        )
        .await
        .unwrap();
        let job_id = res.metadata["job_id"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        assert!(!job_id.is_empty());
        assert!(res.output.contains("job-1"), "{}", res.output);

        let mut polled = String::new();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let poll = run_tool(&tool, &ctx, json!({"action": "poll", "job_id": job_id}))
                .await
                .unwrap();
            polled = poll.output;
            if polled.contains("started") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(polled.contains("started"), "{polled}");
        assert!(
            polled.contains("status: running") || polled.contains("status: completed"),
            "{polled}"
        );

        let killed = run_tool(&tool, &ctx, json!({"action": "kill", "job_id": job_id}))
            .await
            .unwrap();
        assert!(
            killed.output.contains("status: killed"),
            "{}",
            killed.output
        );
        assert_eq!(killed.metadata["status"], json!("killed"));

        assert!(
            run_tool(&tool, &ctx, json!({"action": "poll", "job_id": "nope"}))
                .await
                .is_err()
        );
        assert!(
            run_tool(&tool, &ctx, json!({"action": "poll"}))
                .await
                .is_err()
        );

        tool.shutdown().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn job_manager_close_cleans_up() {
        let dir = workspace();
        let ctx = ctx_for(dir.path());
        let tool = BashTool::new();
        let res = run_tool(
            &tool,
            &ctx,
            json!({"command": "exec sleep 30", "background": true}),
        )
        .await
        .unwrap();
        let job_id = res.metadata["job_id"]
            .as_str()
            .unwrap_or_default()
            .to_string();

        tool.shutdown().await.unwrap();
        let snapshot = tool
            .jobs()
            .poll(&job_id)
            .expect("job disappeared after close");
        assert_ne!(snapshot.status, JobStatus::Running);
        assert!(
            matches!(snapshot.status, JobStatus::Killed | JobStatus::Completed),
            "{:?}",
            snapshot.status
        );

        let err = tool
            .jobs()
            .start(&shell_spec(Some("sh")), "echo nope", dir.path(), 1024, &[])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("closed"), "{err}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn foreground_truncates_large_output() {
        let dir = workspace();
        let ctx = ctx_for(dir.path()).with_output_cap(50);
        let tool = BashTool::new();
        let res = run_tool(
            &tool,
            &ctx,
            json!({"command": "printf 'abcdefghij%.0s' 1 2 3 4 5 6 7 8 9 10"}),
        )
        .await
        .unwrap();
        assert!(
            res.output.contains("[... truncated: showing"),
            "{}",
            res.output
        );
        tool.shutdown().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn foreground_large_output_stays_bounded() {
        const OUTPUT_CAP: usize = 16 * 1024;
        let dir = workspace();
        let ctx = ToolContext::new(dir.path()).with_output_cap(OUTPUT_CAP);
        let tool = BashTool::new();
        let res = run_tool(
            &tool,
            &ctx,
            json!({"command": "awk 'BEGIN { for (i = 0; i < 800000; i++) printf \"0123456789\" } END { printf \"\\nDONE\\n\" }'"}),
        )
        .await
        .unwrap();
        assert!(!res.is_error, "{}", res.output);
        assert_eq!(res.metadata["exit_code"], json!(0));
        assert!(
            res.output.len() <= OUTPUT_CAP + 256,
            "output is {} bytes",
            res.output.len()
        );
        assert!(
            res.output.contains("dropped") || res.output.contains("truncated"),
            "no truncation reported: {}",
            &res.output[..res.output.len().min(64)]
        );
        assert!(
            !res.output.starts_with("0123456789"),
            "expected head to be dropped"
        );
        tool.shutdown().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn foreground_small_output_unchanged_and_stdin_closed() {
        let dir = workspace();
        let ctx = ctx_for(dir.path());
        let tool = BashTool::new();
        let res = run_tool(&tool, &ctx, json!({"command": "printf 'a\\nb\\n'"}))
            .await
            .unwrap();
        assert_eq!(res.output, "a\nb\n");
        assert!(!res.is_error);

        let started = Instant::now();
        let res = run_tool(&tool, &ctx, json!({"command": "cat; echo eof"}))
            .await
            .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        assert!(!res.is_error, "{}", res.output);
        assert!(res.output.contains("eof"), "{}", res.output);

        assert_eq!(DEFAULT_OUTPUT_CAP, 32_768);
        tool.shutdown().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn foreground_keeps_status_footer_after_truncation() {
        let dir = workspace();
        let tool = BashTool::new();

        let ctx = ToolContext::new(dir.path()).with_output_cap(32);
        let res = run_tool(
            &tool,
            &ctx,
            json!({"command": "printf 'abcdefghij%.0s' 1 2 3 4 5 6 7 8 9 10; exit 7"}),
        )
        .await
        .unwrap();
        assert!(res.is_error);
        assert!(
            res.output.ends_with("(command exited with status 7)"),
            "{}",
            res.output
        );
        assert!(
            res.output.contains("[... truncated: showing"),
            "{}",
            res.output
        );
        assert_eq!(res.metadata["exit_code"], json!(7));

        let ctx = ToolContext::new(dir.path()).with_output_cap(8);
        let res = run_tool(
            &tool,
            &ctx,
            json!({"command": "printf 'abcdefghij%.0s' 1 2 3 4 5 6 7 8 9 10; sleep 5", "timeout_seconds": 1}),
        )
        .await
        .unwrap();
        assert!(res.is_error);
        assert_eq!(res.metadata["timed_out"], json!(true));
        assert!(
            res.output.ends_with("timed out after 1s)"),
            "{}",
            res.output
        );

        tool.shutdown().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn foreground_and_background_non_interactive_env() {
        for key in [
            "GIT_TERMINAL_PROMPT",
            "PAGER",
            "GIT_PAGER",
            "CI",
            "DEBIAN_FRONTEND",
        ] {
            // SAFETY: tests run single-threaded per test and only mutate their
            // own environment view; the shell receives an explicit env list.
            unsafe { std::env::remove_var(key) };
        }
        let dir = workspace();
        let ctx = ctx_for(dir.path());
        let tool = BashTool::new();

        let res = run_tool(
            &tool,
            &ctx,
            json!({"command": "printf '%s|%s|%s|%s|%s\\n' \"$GIT_TERMINAL_PROMPT\" \"$PAGER\" \"$GIT_PAGER\" \"$CI\" \"$DEBIAN_FRONTEND\""}),
        )
        .await
        .unwrap();
        assert!(!res.is_error, "{}", res.output);
        assert_eq!(res.output.trim(), "0|cat|cat|true|noninteractive");

        let res = run_tool(
            &tool,
            &ctx,
            json!({"command": "echo \"PAGER_IS_${PAGER}\"", "background": true}),
        )
        .await
        .unwrap();
        let job_id = res.metadata["job_id"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut finished = false;
        while Instant::now() < deadline {
            let poll = run_tool(&tool, &ctx, json!({"action": "poll", "job_id": job_id}))
                .await
                .unwrap();
            match poll.metadata["status"].as_str() {
                Some("completed") => {
                    assert!(poll.output.contains("PAGER_IS_cat"), "{}", poll.output);
                    finished = true;
                    break;
                }
                Some("running") => {}
                other => panic!("background job ended as {other:?}: {}", poll.output),
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(finished, "background job did not finish");

        tool.shutdown().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stream_callback_and_extra_env() {
        let dir = workspace();
        let chunks: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&chunks);
        let mut ctx = ctx_for(dir.path()).with_stream_callback(Arc::new(
            move |stream: OutputStream, text: &str| {
                sink.lock().unwrap().push(format!("{stream}:{text}"));
            },
        ));
        ctx.env
            .push(("TERN_TEST_VAR".to_string(), "value".to_string()));
        let tool = BashTool::new();
        let res = run_tool(
            &tool,
            &ctx,
            json!({"command": "echo \"$TERN_TEST_VAR\" >&2"}),
        )
        .await
        .unwrap();
        assert!(!res.is_error, "{}", res.output);
        let joined = {
            let chunks = chunks.lock().unwrap();
            chunks.join("")
        };
        assert!(joined.contains("value"), "{joined}");
        assert!(joined.contains("stderr:"), "{joined}");
        tool.shutdown().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn job_snapshots_are_serializable_and_newest_first() {
        let dir = workspace();
        let tool = BashTool::new();
        let manager = tool.job_manager();
        manager
            .start(&shell_spec(Some("sh")), "echo one", dir.path(), 1024, &[])
            .await
            .unwrap();
        manager
            .start(
                &shell_spec(Some("sh")),
                "exec sleep 30",
                dir.path(),
                1024,
                &[],
            )
            .await
            .unwrap();

        let snapshots = manager.list_snapshots();
        assert_eq!(snapshots.len(), 2);
        assert_eq!(snapshots[0].id, "job-2");
        assert_eq!(snapshots[1].id, "job-1");
        assert!(snapshots[0].is_running());

        let first = manager.snapshot("job-1").expect("job-1 snapshot");
        assert_eq!(first.command, "echo one");
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut finished = first;
        while finished.is_running() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
            finished = manager.snapshot("job-1").expect("job-1 snapshot");
        }
        assert!(!finished.is_running(), "{:?}", finished.status);

        let value = serde_json::to_value(&finished).unwrap();
        assert_eq!(value["id"], json!("job-1"));
        assert_eq!(value["command"], json!("echo one"));
        assert!(value["status"].is_string(), "{value}");
        assert!(value["exit_code"].is_number(), "{value}");
        assert!(value["output"].is_string(), "{value}");

        assert!(manager.snapshot("job-99").is_none());
        assert!(!manager.kill_job("job-99"));
        manager.close().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn kill_job_terminates_running_jobs() {
        let dir = workspace();
        let tool = BashTool::new();
        let manager = tool.job_manager();
        let snapshot = manager
            .start(
                &shell_spec(Some("sh")),
                "exec sleep 30",
                dir.path(),
                1024,
                &[],
            )
            .await
            .unwrap();

        assert!(manager.kill_job(&snapshot.id));
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut latest = manager.snapshot(&snapshot.id).expect("snapshot");
        while latest.is_running() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
            latest = manager.snapshot(&snapshot.id).expect("snapshot");
        }
        assert!(!latest.is_running(), "{:?}", latest.status);
        // A finished job is no longer killable.
        assert!(!manager.kill_job(&snapshot.id));
        manager.close().await.unwrap();
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn sandboxed_foreground_allows_workspace_writes() {
        if crate::sandbox::sandbox_backend() != "sandbox-exec" {
            return;
        }
        let dir = workspace();
        let ctx = ctx_for(dir.path()).with_sandbox(SandboxPolicy::enabled(true));
        let tool = BashTool::new();
        let res = run_tool(
            &tool,
            &ctx,
            json!({"command": "echo hi > out.txt && cat out.txt"}),
        )
        .await
        .unwrap();
        assert!(!res.is_error, "{}", res.output);
        assert!(res.output.contains("hi"), "{}", res.output);
        assert_eq!(res.metadata["exit_code"], json!(0));
        tool.shutdown().await.unwrap();
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn sandboxed_background_reports_job() {
        if crate::sandbox::sandbox_backend() != "sandbox-exec" {
            return;
        }
        let dir = workspace();
        let ctx = ctx_for(dir.path()).with_sandbox(SandboxPolicy::enabled(false));
        let tool = BashTool::new();
        let res = run_tool(
            &tool,
            &ctx,
            json!({"command": "echo started", "background": true}),
        )
        .await
        .unwrap();
        assert!(res.metadata["job_id"].is_string(), "{}", res.output);
        tool.shutdown().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn job_list_is_ordered_and_kill_unknown_fails() {
        let dir = workspace();
        let ctx = ctx_for(dir.path());
        let tool = BashTool::new();
        for _ in 0..3 {
            run_tool(&tool, &ctx, json!({"command": "true", "background": true}))
                .await
                .unwrap();
        }
        let ids: Vec<String> = tool
            .jobs()
            .list()
            .into_iter()
            .map(|snapshot| snapshot.id)
            .collect();
        assert_eq!(ids, vec!["job-1", "job-2", "job-3"]);
        assert_eq!(job_order("job-2", "job-10"), std::cmp::Ordering::Less);
        assert!(tool.jobs().poll("job-99").is_none());
        assert!(tool.jobs().kill("job-99").await.is_err());
        tool.shutdown().await.unwrap();
    }
}
