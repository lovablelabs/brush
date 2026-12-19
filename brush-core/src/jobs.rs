//! Job management

use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::fmt::Display;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Duration;

use futures::FutureExt;
use tokio::sync::watch;

use crate::ExecutionExitCode;
use crate::ExecutionResult;
use crate::error;
use crate::processes;
use crate::sys;
use crate::tasks;
use crate::trace_categories;
use crate::traps;

pub(crate) type JobResult = (Job, Result<ExecutionResult, error::Error>);

/// How long starting a background job waits for the job's first process.
const BACKGROUND_PID_WAIT: Duration = Duration::from_millis(200);

/// How long the end of a script waits for a background job to start its first process.
/// A shared count of running tasks that a shell can wait for.
#[derive(Clone, Debug)]
pub(crate) struct RunningCount(std::sync::Arc<tokio::sync::watch::Sender<usize>>);

impl Default for RunningCount {
    fn default() -> Self {
        Self(std::sync::Arc::new(tokio::sync::watch::Sender::new(0)))
    }
}

impl RunningCount {
    /// Counts one more running task until the returned guard is dropped.
    pub(crate) fn track(&self) -> RunningGuard {
        self.0.send_modify(|count| *count += 1);
        RunningGuard(self.clone())
    }

    /// Waits until no task runs, for at most `limit` if there is one.
    pub(crate) async fn wait_for_none(&self, limit: Option<Duration>) {
        let mut count = self.0.subscribe();
        let none = count.wait_for(|count| *count == 0);
        match limit {
            Some(limit) => {
                let _ = tokio::time::timeout(limit, none).await;
            }
            None => {
                let _ = none.await;
            }
        }
    }
}

/// Counts one running task in a [`RunningCount`] until dropped.
#[derive(Debug)]
pub(crate) struct RunningGuard(RunningCount);

impl Drop for RunningGuard {
    fn drop(&mut self) {
        self.0
            .0
            .send_modify(|count| *count = count.saturating_sub(1));
    }
}

const BACKGROUND_START_WAIT: Duration = Duration::from_secs(10);

/// How often `wait -n` looks for a finished job.
const WAIT_ANY_POLL_INTERVAL: Duration = Duration::from_millis(10);

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum BackgroundPidState {
    #[default]
    Pending,
    Started(sys::process::ProcessId),
    Unused(sys::process::ProcessId),
}

/// The next number to stand for a background job that starts no process. Linux process IDs
/// stay at or below 4,194,304, so no process has one of these.
static NEXT_UNUSED_PID: AtomicI32 = AtomicI32::new(0x40_0001);

/// The process ID that stands for a background job: that of the first external process the
/// job's shell starts, or a number no process has if the job starts none.
///
/// A background job runs as a task of this process, so it has no process ID of its own.
#[derive(Clone, Default)]
pub struct BackgroundPid {
    state: Arc<watch::Sender<BackgroundPidState>>,
    /// Whether the job has started its first process, or ended.
    started: Arc<watch::Sender<bool>>,
    /// The processes the job started last. A signal for the job goes to those that still
    /// run.
    recent_processes: Arc<std::sync::Mutex<VecDeque<sys::process::ProcessId>>>,
    /// The number of a signal sent to the job that ends a process, or 0. The job's shell
    /// stops before its next command, as the subshell of the job would in bash.
    killed_by: Arc<watch::Sender<i32>>,
    /// The signals the job's shell traps, by number: `true` for one it ignores.
    trapped: Arc<std::sync::Mutex<HashMap<i32, bool>>>,
    /// The trapped signals sent to the job whose handlers its shell has yet to run.
    caught: Arc<watch::Sender<VecDeque<i32>>>,
    /// Whether the job is a shell, and not programs that run in the places of the
    /// processes bash forks for it.
    is_shell: Arc<std::sync::atomic::AtomicBool>,
    /// Whether the job's shell is ending after a signal: what it still runs, such as its
    /// `EXIT` trap, is not stopped by that signal.
    ending: Arc<std::sync::atomic::AtomicBool>,
    /// Whether the job ended.
    ended: Arc<std::sync::atomic::AtomicBool>,
}

/// How many removed jobs a shell remembers the exit codes of, by job ID.
const REMEMBERED_FINISHED_JOBS: usize = 64;

/// How many of the processes a job started last it keeps for a signal to reach.
const RECENT_PROCESSES: usize = 32;

impl BackgroundPid {
    /// Records a process the job started; the first one gives the job its process ID.
    pub(crate) fn record(&self, pid: sys::process::ProcessId) {
        self.settle(BackgroundPidState::Started(pid));
        self.started.send_replace(true);
        // Held until the signal is read, so that one sent meanwhile misses no process.
        let mut recent = self
            .recent_processes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if recent.len() == RECENT_PROCESSES {
            recent.pop_front();
        }
        recent.push_back(pid);

        // A signal that ends the job may have come before this process started.
        let signal = *self.killed_by.borrow();
        if signal > 0
            && !self.is_ending()
            && let Ok(signal) = traps::TrapSignal::try_from(signal)
        {
            let _ = sys::signal::kill_process(pid, signal);
        }
    }

    /// Records that the job ended.
    pub(crate) fn end(&self) {
        self.settle_unused();
        self.started.send_replace(true);
        self.ended.store(true, Ordering::Release);
    }

    /// Returns whether the job ended.
    pub(crate) fn has_ended(&self) -> bool {
        self.ended.load(Ordering::Acquire)
    }

    /// Returns the exit status of a job that a signal ended, once one was sent to it.
    pub fn killed_status(&self) -> Option<u8> {
        let signal = *self.killed_by.borrow();
        (signal > 0).then(|| 128u8.wrapping_add(u8::try_from(signal).unwrap_or(0)))
    }

    /// Waits until a signal that ends a process is sent to the job, and returns the exit
    /// status the job ends with.
    pub async fn killed(&self) -> u8 {
        let mut killed_by = self.killed_by.subscribe();
        let _ = killed_by.wait_for(|signal| *signal > 0).await;
        self.killed_status().unwrap_or(128)
    }

    /// Records that the job's shell is ending after a signal that was sent to the job.
    pub fn mark_ending(&self) {
        self.ending.store(true, Ordering::Release);
    }

    /// Returns whether the job's shell is ending after a signal that was sent to the job.
    pub fn is_ending(&self) -> bool {
        self.ending.load(Ordering::Acquire)
    }

    /// Records that the job is a shell, which takes the job's signals itself.
    pub(crate) fn mark_as_shell(&self) {
        self.is_shell.store(true, Ordering::Release);
    }

    /// Returns whether the job is a shell, which takes the job's signals itself.
    pub(crate) fn is_shell(&self) -> bool {
        self.is_shell.load(Ordering::Acquire)
    }

    /// Returns the signals the job ignores.
    pub(crate) fn ignored_signals(&self) -> Vec<traps::TrapSignal> {
        self.trapped
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|(_, ignored)| **ignored)
            .filter_map(|(number, _)| traps::TrapSignal::try_from(*number).ok())
            .collect()
    }

    /// Records the signals the job's shell traps, by number: `true` for one it ignores.
    pub(crate) fn set_trapped(&self, trapped: HashMap<i32, bool>) {
        *self
            .trapped
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = trapped;
    }

    /// Takes the trapped signal that was sent to the job first, for the job's shell to run
    /// the handler of.
    pub(crate) fn take_caught(&self) -> Option<i32> {
        if self.caught.borrow().is_empty() {
            return None;
        }
        let mut taken = None;
        self.caught.send_modify(|caught| taken = caught.pop_front());
        taken
    }

    /// Returns whether a trapped signal was sent to the job and its handler has yet to run.
    pub(crate) fn has_caught(&self) -> bool {
        !self.caught.borrow().is_empty()
    }

    /// Waits until a signal that the job's shell traps was sent to the job, and returns its
    /// number. The signal stays for the shell to take.
    pub async fn caught(&self) -> i32 {
        let mut caught = self.caught.subscribe();
        let _ = caught.wait_for(|caught| !caught.is_empty()).await;
        self.caught.borrow().front().copied().unwrap_or_default()
    }

    /// Sends `signal` to the job: to the processes it runs now, and, if the signal ends a
    /// process, to the job's shell, which stops before its next command. A signal that the
    /// job's shell traps goes to the shell alone, as bash signals only the job's process.
    ///
    /// The job runs as a task of this process, so no process stands for all of it. Its
    /// process ID is that of its first process, which may have ended long ago.
    pub(crate) fn deliver(&self, signal: traps::TrapSignal) -> Result<(), error::Error> {
        if self.has_ended() {
            return Err(error::ErrorKind::NoSuchProcess.into());
        }
        let trapped = i32::try_from(signal).ok().and_then(|number| {
            let trapped = self
                .trapped
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Some((number, *trapped.get(&number)?))
        });
        if let Some((number, ignored)) = trapped
            && sys::signal::can_be_trapped(signal)
        {
            if !ignored {
                self.caught.send_modify(|caught| caught.push_back(number));
            } else if !self.is_shell() {
                // The job's programs started with the signal ignored, and may handle it.
                self.signal_recent_processes(signal);
            }
            return Ok(());
        }
        // Held from the note of the signal on, so that a process recorded meanwhile gets it.
        let recent = self
            .recent_processes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(number) = sys::signal::ends_process_by_default(signal) {
            self.killed_by.send_replace(number);
        }
        for pid in recent.iter().copied() {
            if sys::signal::is_own_child(pid) {
                let _ = sys::signal::kill_process(pid, signal);
            }
        }
        Ok(())
    }

    /// Sends `signal` to the processes the job started last that still run.
    fn signal_recent_processes(&self, signal: traps::TrapSignal) {
        let recent = self
            .recent_processes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for pid in recent.iter().copied() {
            if sys::signal::is_own_child(pid) {
                let _ = sys::signal::kill_process(pid, signal);
            }
        }
    }

    /// Returns whether the job has started its first process, or ended.
    pub(crate) fn has_started(&self) -> bool {
        *self.started.borrow()
    }

    /// Gives a job that has no process ID yet a number that no process has. Returns whether
    /// it had none.
    pub(crate) fn settle_unused_if_pending(&self) -> bool {
        let pending = *self.state.borrow() == BackgroundPidState::Pending;
        self.settle_unused();
        pending
    }

    /// Gives a job that has no process ID yet a number that no process has.
    fn settle_unused(&self) {
        if *self.state.borrow() == BackgroundPidState::Pending {
            let unused = NEXT_UNUSED_PID.fetch_add(1, Ordering::Relaxed);
            self.settle(BackgroundPidState::Unused(unused));
        }
    }

    /// Waits for the job to start its first process or to end, but not for long.
    ///
    /// A job runs as a task of this process, so it must have started the program it is for
    /// before the shell exits.
    pub(crate) async fn started(&self) {
        let mut started = self.started.subscribe();
        let _ = tokio::time::timeout(BACKGROUND_START_WAIT, started.wait_for(|s| *s)).await;
    }

    fn settle(&self, state: BackgroundPidState) {
        self.state.send_if_modified(|current| {
            let pending = *current == BackgroundPidState::Pending;
            if pending {
                *current = state;
            }
            pending
        });
    }

    /// Returns the job's process ID, once it is known.
    pub fn get(&self) -> Option<sys::process::ProcessId> {
        match *self.state.borrow() {
            BackgroundPidState::Started(pid) | BackgroundPidState::Unused(pid) => Some(pid),
            BackgroundPidState::Pending => None,
        }
    }

    /// Waits a short time for the job to start its first process or to end, and then gives
    /// the job its process ID.
    pub(crate) async fn settled(&self) {
        let mut state = self.state.subscribe();
        let _ = tokio::time::timeout(
            BACKGROUND_PID_WAIT,
            state.wait_for(|s| *s != BackgroundPidState::Pending),
        )
        .await;
        self.settle_unused();
    }
}

/// Manages the jobs that are currently managed by the shell.
#[derive(Default)]
pub struct JobManager {
    /// The jobs that are currently managed by the shell.
    pub jobs: Vec<Job>,

    /// The exit codes of removed jobs, by the process ID that stood for each.
    finished: Vec<(sys::process::ProcessId, ExecutionExitCode)>,

    /// The exit codes of the jobs removed last, by job ID, for a `wait %N` that comes after
    /// the shell noticed the job's end.
    finished_jobs: Vec<(usize, ExecutionExitCode)>,

    /// In a subshell: copies of the jobs of the shell it came from, for `jobs` to list.
    inherited: Vec<Job>,
}

/// Represents a task that is part of a job.
pub enum JobTask {
    /// An external process.
    External(processes::ChildProcess),
    /// An internal asynchronous task.
    Internal(tasks::TaskHandle<Result<ExecutionResult, error::Error>>),
}

/// Represents the result of waiting on a job task.
pub enum JobTaskWaitResult {
    /// The task has completed.
    Completed(ExecutionResult),
    /// The task was stopped.
    Stopped,
}

impl JobTask {
    /// Returns whether the task is an external process.
    pub const fn is_external(&self) -> bool {
        matches!(self, Self::External(_))
    }

    /// Waits for the task to complete. Returns the result of the wait.
    pub async fn wait(&mut self) -> Result<JobTaskWaitResult, error::Error> {
        match self {
            Self::External(process) => {
                let wait_result = process.wait().await?;
                match wait_result {
                    processes::ProcessWaitResult::Completed(result) => {
                        Ok(JobTaskWaitResult::Completed(result))
                    }
                    processes::ProcessWaitResult::Stopped => Ok(JobTaskWaitResult::Stopped),
                }
            }
            Self::Internal(handle) => Ok(JobTaskWaitResult::Completed(handle.await??)),
        }
    }

    /// Polls the task for completion. Returns `Some(result)` if the task has completed,
    /// or `None` if it is still running. The result is the execution result of the task.
    /// Behaves in a best-effort manner; if an internal error occurs during polling,
    /// it will return `None`.
    fn poll(&mut self) -> Option<Result<ExecutionResult, error::Error>> {
        match self {
            Self::External(process) => process.poll(),
            Self::Internal(handle) => {
                let checkable_handle = handle;
                checkable_handle.now_or_never().and_then(|r| r.ok())
            }
        }
    }
}

impl JobManager {
    /// Returns a new job manager.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the job manager of a subshell of the shell that owns this one. As in bash,
    /// the subshell can list the jobs of its parent, but they are not its own.
    pub(crate) fn for_subshell(&self) -> Self {
        Self {
            inherited: self.listed_jobs().iter().map(Job::listing_copy).collect(),
            ..Self::default()
        }
    }

    /// Returns the jobs that `jobs` lists: those of this shell or, in a subshell that has
    /// started none, those of the shell it came from.
    pub fn listed_jobs(&self) -> &[Job] {
        if self.jobs.is_empty() {
            &self.inherited
        } else {
            &self.jobs
        }
    }

    /// Adds a job to the job manager and marks it as the current job;
    /// returns an immutable reference to the job.
    ///
    /// # Arguments
    ///
    /// * `job` - The job to add.
    #[allow(
        clippy::missing_panics_doc,
        reason = "push() guarantees the vector length is >= 1"
    )]
    pub fn add_as_current(&mut self, mut job: Job) -> &Job {
        // As in bash, a job that a `wait` has collected leaves the table, and the new job
        // takes the number after the highest one in use.
        self.sweep_completed_jobs();

        for j in &mut self.jobs {
            if matches!(j.annotation, JobAnnotation::Current) {
                j.annotation = JobAnnotation::Previous;
                break;
            }
        }

        let id = self.jobs.iter().map(|j| j.id).max().unwrap_or(0) + 1;
        job.id = id;
        job.annotation = JobAnnotation::Current;
        self.jobs.push(job);

        #[allow(clippy::unwrap_used, reason = "we just pushed an element")]
        self.jobs.last().unwrap()
    }

    /// Returns the current job, if there is one.
    pub fn current_job(&self) -> Option<&Job> {
        self.jobs
            .iter()
            .find(|j| matches!(j.annotation, JobAnnotation::Current))
    }

    /// Returns a mutable reference to the current job, if there is one.
    pub fn current_job_mut(&mut self) -> Option<&mut Job> {
        self.jobs
            .iter_mut()
            .find(|j| matches!(j.annotation, JobAnnotation::Current))
    }

    /// Returns the previous job, if there is one.
    pub fn prev_job(&self) -> Option<&Job> {
        self.jobs
            .iter()
            .find(|j| matches!(j.annotation, JobAnnotation::Previous))
    }

    /// Returns a mutable reference to the previous job, if there is one.
    pub fn prev_job_mut(&mut self) -> Option<&mut Job> {
        self.jobs
            .iter_mut()
            .find(|j| matches!(j.annotation, JobAnnotation::Previous))
    }

    /// Tries to resolve the given job specification to a job.
    ///
    /// # Arguments
    ///
    /// * `job_spec` - The job specification to resolve.
    pub fn resolve_job_spec(&mut self, job_spec: &str) -> Option<&mut Job> {
        let remainder = job_spec.strip_prefix('%')?;

        match remainder {
            "%" | "+" => self.current_job_mut(),
            "-" => self.prev_job_mut(),
            s if s.chars().all(char::is_numeric) => {
                let id = s.parse::<usize>().ok()?;
                self.jobs.iter_mut().find(|j| j.id == id)
            }
            _ => {
                tracing::warn!(target: trace_categories::UNIMPLEMENTED, "unimplemented: job spec naming command: '{job_spec}'");
                None
            }
        }
    }

    /// Gives every background job its process ID, which waits a short time for the job's
    /// first process.
    pub(crate) async fn settle_background_pids(&self) {
        let pending = self
            .jobs
            .iter()
            .filter_map(|job| job.background_pid.as_ref())
            .filter(|pid| pid.get().is_none())
            .map(BackgroundPid::settled);
        futures::future::join_all(pending).await;
    }

    /// Waits for every background job to start its first process or to end.
    pub async fn wait_for_jobs_to_start(&self) {
        for job in &self.jobs {
            if let Some(background_pid) = &job.background_pid {
                background_pid.started().await;
            }
        }
    }

    /// Returns the job that the given process ID stands for, if there is one.
    pub fn job_with_pid(&mut self, pid: sys::process::ProcessId) -> Option<&mut Job> {
        self.jobs
            .iter_mut()
            .find(|job| job.representative_pid() == Some(pid))
    }

    /// Returns the exit code of a removed job that the given process ID stood for.
    pub fn finished_exit_code(&self, pid: sys::process::ProcessId) -> Option<ExecutionExitCode> {
        self.finished
            .iter()
            .rev()
            .find_map(|(finished_pid, code)| (*finished_pid == pid).then_some(*code))
    }

    /// Takes the exit code of a removed job that the given job spec (`%N`) named: the
    /// shell noticed that the job ended before the script waited for it.
    pub fn take_finished_job(&mut self, job_spec: &str) -> Option<ExecutionExitCode> {
        let id = job_spec.strip_prefix('%')?.parse::<usize>().ok()?;
        let index = self
            .finished_jobs
            .iter()
            .rposition(|(finished_id, _)| *finished_id == id)?;
        Some(self.finished_jobs.remove(index).1)
    }

    fn remove_finished(&mut self, index: usize, exit_code: ExecutionExitCode) -> Job {
        let job = self.jobs.remove(index);
        if let Some(pid) = job.representative_pid() {
            self.finished.push((pid, exit_code));
        }
        if self.finished_jobs.len() == REMEMBERED_FINISHED_JOBS {
            self.finished_jobs.remove(0);
        }
        self.finished_jobs.push((job.id, exit_code));
        job
    }

    /// Waits for any one managed job to complete and returns its result, or `None` when there
    /// is no job left to wait for.
    pub async fn wait_any(&mut self) -> Result<Option<ExecutionResult>, error::Error> {
        loop {
            if self.jobs.iter().all(|job| job.tasks.is_empty()) {
                return Ok(None);
            }

            for i in 0..self.jobs.len() {
                if self.jobs[i].tasks.is_empty() {
                    continue;
                }
                if let Some(result) = self.jobs[i].poll_done()? {
                    let result = result?;
                    self.remove_finished(i, result.exit_code);
                    return Ok(Some(result));
                }
            }

            tokio::time::sleep(WAIT_ANY_POLL_INTERVAL).await;
        }
    }

    /// Waits for all managed jobs to complete.
    pub async fn wait_all(&mut self) -> Result<Vec<Job>, error::Error> {
        for job in &mut self.jobs {
            // The caller wants the jobs, not their statuses: `wait` with no operands returns 0
            // whatever they were.
            let _ = job.wait().await?;
        }

        Ok(self.sweep_completed_jobs())
    }

    /// Polls all managed jobs for completion.
    pub fn poll(&mut self) -> Result<Vec<JobResult>, error::Error> {
        let mut results = Vec::with_capacity(self.jobs.len());

        let mut i = 0;
        while i != self.jobs.len() {
            if let Some(result) = self.jobs[i].poll_done()? {
                let exit_code = result
                    .as_ref()
                    .map_or(ExecutionExitCode::GeneralError, |r| r.exit_code);
                let job = self.remove_finished(i, exit_code);
                results.push((job, result));
            } else if matches!(self.jobs[i].state, JobState::Done) {
                // TODO(jobs): This is a workaround to remove jobs that are done but for which we
                // don't know what happened.
                results.push((self.jobs.remove(i), Ok(ExecutionResult::success())));
            } else {
                i += 1;
            }
        }

        Ok(results)
    }

    /// Removes the jobs that a `wait` has collected, as bash does once it reported them.
    pub fn forget_collected(&mut self) {
        self.sweep_completed_jobs();
    }

    fn sweep_completed_jobs(&mut self) -> Vec<Job> {
        let mut completed_jobs = vec![];

        let mut i = 0;
        while i != self.jobs.len() {
            if self.jobs[i].tasks.is_empty() {
                let exit_code = self.jobs[i].completed.unwrap_or_default();
                completed_jobs.push(self.remove_finished(i, exit_code));
            } else {
                i += 1;
            }
        }

        completed_jobs
    }
}

/// Represents the current execution state of a job.
#[derive(Clone)]
pub enum JobState {
    /// Unknown state.
    Unknown,
    /// The job is running.
    Running,
    /// The job is stopped.
    Stopped,
    /// The job has completed.
    Done,
}

impl Display for JobState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unknown => write!(f, "Unknown"),
            Self::Running => write!(f, "Running"),
            Self::Stopped => write!(f, "Stopped"),
            Self::Done => write!(f, "Done"),
        }
    }
}

/// Represents an annotation for a job.
#[derive(Clone)]
pub enum JobAnnotation {
    /// No annotation.
    None,
    /// The job is the current job.
    Current,
    /// The job is the previous job.
    Previous,
}

impl Display for JobAnnotation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::None => write!(f, ""),
            Self::Current => write!(f, "+"),
            Self::Previous => write!(f, "-"),
        }
    }
}

/// Encapsulates a set of processes managed by the shell as a single unit.
pub struct Job {
    /// The tasks that make up the job.
    tasks: VecDeque<JobTask>,

    /// The annotation of the job (e.g., current, previous).
    annotation: JobAnnotation,

    /// The shell-internal ID of the job.
    pub id: usize,

    /// The command line of the job.
    pub command_line: String,

    /// The current operational state of the job.
    pub state: JobState,

    /// The process ID that stands for the job when it runs as a task.
    background_pid: Option<BackgroundPid>,

    /// The exit code of the job, once a wait for it has completed.
    completed: Option<ExecutionExitCode>,

    /// How a signal killed the job, until `wait` has reported it.
    pub killed_by: Option<crate::results::KilledBy>,
}

impl Display for Job {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "[{}]{}  {}",
            self.id,
            self.annotation_char(),
            self.status_and_command()
        )
    }
}

impl Job {
    /// Returns a new job object.
    ///
    /// # Arguments
    ///
    /// * `children` - The job's known child processes.
    /// * `command_line` - The command line of the job.
    /// * `state` - The current operational state of the job.
    pub(crate) fn new<I>(tasks: I, command_line: String, state: JobState) -> Self
    where
        I: IntoIterator<Item = JobTask>,
    {
        Self {
            id: 0,
            tasks: tasks.into_iter().collect(),
            annotation: JobAnnotation::None,
            command_line,
            state,
            background_pid: None,
            completed: None,
            killed_by: None,
        }
    }

    /// Sets the process ID that stands for the job.
    pub(crate) fn with_background_pid(mut self, pid: BackgroundPid) -> Self {
        self.background_pid = Some(pid);
        self
    }

    /// Returns a pid-style string for the job.
    pub fn to_pid_style_string(&self) -> String {
        let display_pid = self
            .representative_pid()
            .map_or(Cow::Borrowed("<pid unknown>"), |pid| {
                Cow::Owned(pid.to_string())
            });
        std::format!("[{}]{}\t{}", self.id, self.annotation, display_pid)
    }

    /// Returns the job as `jobs -l` lists it, with its process ID.
    pub fn to_long_string(&self) -> String {
        let pid = self
            .representative_pid()
            .map_or_else(String::new, |pid| pid.to_string());
        std::format!(
            "[{}]{} {pid:>5} {}",
            self.id,
            self.annotation_char(),
            self.status_and_command()
        )
    }

    fn annotation_char(&self) -> char {
        match self.annotation {
            JobAnnotation::None => ' ',
            JobAnnotation::Current => '+',
            JobAnnotation::Previous => '-',
        }
    }

    /// Returns the state and the command of the job in the columns that bash uses.
    fn status_and_command(&self) -> String {
        let background = if matches!(self.state, JobState::Running) {
            " &"
        } else {
            ""
        };
        std::format!(
            "{:<24}   {}{background}",
            self.state.to_string(),
            self.command_line
        )
    }

    /// Returns a copy of the job for a subshell to list. The copy has no tasks.
    fn listing_copy(&self) -> Self {
        let background_pid = self.representative_pid().map(|pid| {
            let record = BackgroundPid::default();
            record.record(pid);
            record
        });
        Self {
            tasks: VecDeque::new(),
            annotation: self.annotation.clone(),
            id: self.id,
            command_line: self.command_line.clone(),
            state: self.state.clone(),
            background_pid,
            completed: None,
            killed_by: self.killed_by,
        }
    }

    /// Returns the annotation of the job.
    pub fn annotation(&self) -> JobAnnotation {
        self.annotation.clone()
    }

    /// Returns the command name of the job.
    pub fn command_name(&self) -> &str {
        self.command_line
            .split_ascii_whitespace()
            .next()
            .unwrap_or_default()
    }

    /// Returns whether the job is the current job.
    pub const fn is_current(&self) -> bool {
        matches!(self.annotation, JobAnnotation::Current)
    }

    /// Returns whether the job is the previous job.
    pub const fn is_prev(&self) -> bool {
        matches!(self.annotation, JobAnnotation::Previous)
    }

    /// Polls whether the job has completed.
    pub fn poll_done(
        &mut self,
    ) -> Result<Option<Result<ExecutionResult, error::Error>>, error::Error> {
        let mut result: Option<Result<ExecutionResult, error::Error>> = None;

        tracing::debug!(target: trace_categories::JOBS, "Polling job {} for completion...", self.id);

        while !self.tasks.is_empty() {
            let task = &mut self.tasks[0];
            match task.poll() {
                Some(r) => {
                    self.tasks.remove(0);
                    result = Some(r);
                }
                None => {
                    return Ok(None);
                }
            }
        }

        tracing::debug!(target: trace_categories::JOBS, "Job {} has completed.", self.id);

        self.state = JobState::Done;

        Ok(result)
    }

    /// Waits for the job to complete.
    pub async fn wait(&mut self) -> Result<ExecutionResult, error::Error> {
        if let Some(completed) = self.completed {
            return Ok(completed.into());
        }

        let mut result = ExecutionResult::success();

        while let Some(task) = self.tasks.back_mut() {
            match task.wait().await? {
                JobTaskWaitResult::Completed(execution_result) => {
                    result = execution_result;
                    self.tasks.pop_back();
                }
                JobTaskWaitResult::Stopped => {
                    self.state = JobState::Stopped;
                    return Ok(ExecutionResult::stopped());
                }
            }
        }

        self.state = JobState::Done;
        self.completed = Some(result.exit_code);
        self.killed_by = result.killed_by.as_deref().copied();

        Ok(result)
    }

    /// Moves the job to execute in the background.
    pub fn move_to_background(&mut self) -> Result<(), error::Error> {
        self.continue_job()
    }

    /// Moves the job to execute in the foreground.
    pub fn move_to_foreground(&mut self) -> Result<(), error::Error> {
        // The job gets the terminal before it's continued, so that it doesn't find itself in the
        // background and stop again on reading from the terminal. (Without a terminal, as in a
        // script that enables job control, there's none to give it, and it's continued anyway.)
        if let Some(pgid) = self.own_process_group()
            && let Err(err) = sys::terminal::move_to_foreground(pgid)
        {
            tracing::debug!(target: trace_categories::JOBS, "not giving job {} the terminal: {err}", self.id);
        }

        self.continue_job()
    }

    /// Continues the job, and records it running.
    fn continue_job(&mut self) -> Result<(), error::Error> {
        if matches!(self.state, JobState::Stopped) {
            self.continue_processes()?;
            self.state = JobState::Running;
        } else {
            // As bash does for `fg`, continue it anyway: it may have been stopped without the
            // shell noticing yet (e.g., by reading from the terminal in the background).
            let _ = self.continue_processes();
        }

        Ok(())
    }

    /// Continues the job's stopped processes: all of its process group, if it has one.
    fn continue_processes(&self) -> Result<(), error::Error> {
        if let Some(pgid) = self.own_process_group() {
            sys::signal::continue_process_group(pgid)
        } else if let Some(pid) = self.representative_pid() {
            sys::signal::continue_process(pid)
        } else {
            Err(error::ErrorKind::FailedToSendSignal.into())
        }
    }

    /// Returns whether the job runs as a task of this process, as a background job does.
    pub const fn runs_as_task(&self) -> bool {
        self.background_pid.is_some()
    }

    /// Checks whether the job can be signaled.
    pub fn check_signalable(&self) -> Result<(), error::Error> {
        if let Some(background_pid) = &self.background_pid {
            return if background_pid.has_ended() {
                Err(error::ErrorKind::NoSuchProcess.into())
            } else {
                Ok(())
            };
        }
        if let Some(pgid) = self.own_process_group() {
            sys::signal::check_process_group_signalable(pgid)
        } else if let Some(pid) = self.representative_pid() {
            sys::signal::check_signalable(pid)
        } else {
            Err(error::ErrorKind::FailedToSendSignal.into())
        }
    }

    /// Kills the job: sends the signal to all of its process group, if it has one. A job sent
    /// SIGTERM or SIGHUP is also continued, so that it acts on it if it's stopped.
    ///
    /// # Arguments
    ///
    /// * `signal` - The signal to send to the job.
    pub fn kill(&mut self, signal: traps::TrapSignal) -> Result<(), error::Error> {
        if let Some(background_pid) = &self.background_pid {
            return background_pid.deliver(signal);
        }
        if let Some(pgid) = self.own_process_group() {
            sys::signal::kill_process_group(pgid, signal)?;
        } else if let Some(pid) = self.representative_pid() {
            sys::signal::kill_process(pid, signal)?;
        } else {
            return Err(error::ErrorKind::FailedToSendSignal.into());
        }

        // As bash does, continue a stopped job sent SIGTERM or SIGHUP, so that it acts on it;
        // and one not known to be stopped, which may have stopped without the shell's noticing.
        if sys::signal::continue_stopped_on(signal) {
            self.continue_job()?;
        }

        Ok(())
    }

    /// Tries to retrieve a "representative" pid for the job.
    pub fn representative_pid(&self) -> Option<sys::process::ProcessId> {
        for task in &self.tasks {
            match task {
                JobTask::External(p) => {
                    if let Some(pid) = p.pid() {
                        return Some(pid);
                    }
                }
                JobTask::Internal(_) => (),
            }
        }
        self.background_pid.as_ref().and_then(BackgroundPid::get)
    }

    /// Tries to retrieve the process group ID (PGID) of the job: that of its own process group,
    /// if it has one, or else its representative pid.
    pub fn process_group_id(&self) -> Option<sys::process::ProcessId> {
        self.own_process_group()
            .or_else(|| self.representative_pid())
    }

    /// Returns the job's own process group, if it has one: under job control, its processes
    /// run in a group of their own, which needn't be led by the first of them.
    fn own_process_group(&self) -> Option<sys::process::ProcessId> {
        self.tasks.iter().find_map(|task| match task {
            JobTask::External(child) => child.pgid(),
            JobTask::Internal(_) => None,
        })
    }
}
