//! Execution-time reference-monitor hook interface for `ashen`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Redirection open mode passed to [`ExecutionGuard::open_redirect`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuardRedirectMode {
    /// Open for reading (`<`).
    Read,
    /// Open for writing, creating or truncating (`>`).
    WriteTruncate,
    /// Open for appending, creating if absent (`>>`).
    WriteAppend,
    /// Open for writing, clobbering existing targets (`>|`).
    WriteClobber,
    /// Open for reading and writing (`<>`).
    ReadWrite,
}

/// What a nested shell that ran in this process left.
#[derive(Debug, Default)]
pub struct NestedShellOutcome {
    /// The nested shell's exit status.
    pub exit_code: u8,
    /// What it wrote to its standard output.
    pub stdout: Vec<u8>,
    /// What it wrote to its standard error.
    pub stderr: Vec<u8>,
    /// The signal that killed the nested shell's last command, when the nested shell
    /// ended as that command did: bash would have died by the signal.
    pub killed_by_signal: Option<i32>,
}

/// Error returned by [`ExecutionGuard`] methods.
#[derive(Debug)]
pub enum GuardError {
    /// Policy denied only this command (exit status 126).
    DenyCommand(String),
    /// Policy aborted the entire shell invocation (exit status 125).
    DenyAbort(String),
    /// Underlying I/O error during path resolution or authorized open.
    Io(std::io::Error),
}

/// Execution plan returned by [`ExecutionGuard::prepare_exec`].
#[derive(Debug)]
pub enum GuardExecPlan {
    /// Pre-authorized `std::process::Command` constructed by `ashen-sink`.
    External {
        /// Configured external command ready to spawn.
        command: std::process::Command,
        /// Trace sequence number pairing this decision with completion telemetry.
        trace_seq: u64,
    },
    /// In-process monitored nested shell (for `$SHELL` or `--shim-dir` shims).
    NestedShell {
        /// Trace sequence number pairing this decision with completion telemetry.
        trace_seq: u64,
        /// Full argv vector passed to the nested shell invocation.
        argv: Vec<String>,
        /// Working directory for the nested shell.
        cwd: PathBuf,
        /// Exported environment passed to the nested shell.
        env: BTreeMap<String, String>,
    },
}

/// Unified reference-monitor hook embedded in [`crate::Shell`].
pub trait ExecutionGuard: Send + Sync {
    /// Returns true once a `DenyAbort` has latched this shell invocation.
    fn is_aborted(&self) -> bool;

    /// Wait for readable input, respecting cancellation and the builtin's deadline.
    fn wait_for_input(
        &self,
        input: &crate::openfiles::OpenFile,
        deadline: Option<std::time::Instant>,
    ) -> std::io::Result<()>;

    /// Returns true if the host latched the abort, for example on a signal or a timeout,
    /// and no policy decision did.
    fn is_aborted_by_host(&self) -> bool {
        false
    }

    /// Returns true if the host handles the signals that the process receives, so that a
    /// signal with no trap does not end the process by itself.
    fn handles_process_signals(&self) -> bool {
        false
    }

    /// Returns true if `fd` is a sealed control FD forbidden to script redirections.
    fn is_reserved_fd(&self, fd: i32) -> bool;

    /// Gate and open a redirection target (file or `/dev/tcp` / `/dev/udp`).
    fn open_redirect(
        &self,
        cwd: &Path,
        path: &Path,
        mode: GuardRedirectMode,
        fd: i32,
        depth: u32,
        inside_nested_eval: bool,
    ) -> Result<std::fs::File, GuardError>;

    /// Gate and open a `source`/`.` script file via `NestedEval::Source`.
    fn open_source_file(
        &self,
        cwd: &Path,
        path: &Path,
        depth: u32,
        inside_nested_eval: bool,
    ) -> Result<std::fs::File, GuardError>;

    /// Gate a virtual shell-FD redirection target (`/dev/stdin`, `/dev/stdout`,
    /// `/dev/stderr`, `/dev/fd/<N>`). Returns `Ok(None)` to use the shell's
    /// virtual `OpenFile`, or `Ok(Some(file))` if an oracle rewrote the target
    /// to a different file path.
    fn authorize_virtual_redirect(
        &self,
        cwd: &Path,
        path: &Path,
        mode: GuardRedirectMode,
        fd: i32,
        depth: u32,
        inside_nested_eval: bool,
    ) -> Result<Option<std::fs::File>, GuardError>;

    /// Gate a virtual shell-FD `source`/`.` target (`/dev/stdin`, `/dev/fd/<N>`)
    /// via `NestedEval::Source` before reading from the shell's virtual `OpenFile`.
    fn authorize_virtual_source(
        &self,
        cwd: &Path,
        path: &Path,
        depth: u32,
        inside_nested_eval: bool,
    ) -> Result<(), GuardError>;

    /// Gate a builtin invocation (or `eval`/`trap`/`fc` nested evaluation).
    fn authorize_builtin(
        &self,
        cwd: &Path,
        name: &str,
        argv: &[String],
        depth: u32,
        inside_nested_eval: bool,
    ) -> Result<(), GuardError>;

    /// Gate a Bash process substitution (`<(...)` or `>(...)`).
    fn authorize_process_subst(
        &self,
        cwd: &Path,
        is_read: bool,
        preview: &str,
        depth: u32,
        inside_nested_eval: bool,
    ) -> Result<(), GuardError>;

    /// Gate an external command (or `exec` builtin) and return its execution plan.
    fn prepare_exec(
        &self,
        cwd: &Path,
        program: &Path,
        argv0: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
        depth: u32,
        inside_nested_eval: bool,
    ) -> Result<GuardExecPlan, GuardError>;

    /// Execute a nested `$SHELL` or shimmed `sh`/`bash` invocation in-process
    /// under the parent's sealed monitor (ADR 0022).
    ///
    /// `job` is the background job the invoking shell runs, if any. The nested shell
    /// joins it with [`crate::Shell::join_background_job`], so a signal sent to the job
    /// reaches what the nested shell runs and ends the nested shell.
    fn run_nested_shell(
        &self,
        argv: &[String],
        cwd: &Path,
        env: &BTreeMap<String, String>,
        stdio: [Option<crate::openfiles::OpenFile>; 3],
        job: Option<crate::jobs::BackgroundPid>,
    ) -> Result<NestedShellOutcome, GuardError>;

    /// Track a spawned child process group ID for cleanup on `DenyAbort`.
    fn track_child_pgid(&self, _pgid: i32) {}

    /// Untrack a finished child process group ID.
    fn untrack_child_pgid(&self, _pgid: i32) {}

    /// Record completion (`exit_code`, `duration_us`, `pid`) of an authorized
    /// external command or nested shell paired by `trace_seq`.
    fn record_exec_completed(
        &self,
        _trace_seq: u64,
        _exit_code: u8,
        _duration_us: u64,
        _pid: Option<u32>,
    ) {
    }
}
