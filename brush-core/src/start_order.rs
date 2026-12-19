//! Starts the shells of background jobs and pipeline stages in the order that bash's
//! forked processes start in.
//!
//! bash forks a process for each: the forking shell goes on at once, and the child gets
//! going a moment later. Here they are tasks, which would start in no order at all. So a
//! started shell waits for a [`StartGate`], which the shell that holds it opens when it
//! is past the quick work a process does before a forked child of it runs.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::oneshot;

/// How long a shell works on before a shell it started runs, as after a fork.
const HEAD_START: Duration = Duration::from_micros(300);

/// The longest a started shell waits for its gate.
const LONGEST_WAIT: Duration = Duration::from_millis(2);

/// The longest a shell that forks again waits for the shells it started before.
const LONGEST_YIELD: Duration = Duration::from_millis(1);

/// The longest a script that has ended waits for the jobs it started last. What they
/// print later is lost, so this is long enough for a busy machine.
pub(crate) const LONGEST_LAST_YIELD: Duration = Duration::from_millis(100);

/// How often a stage that waits to start a program looks whether it may.
const CLEARANCE_POLL: Duration = Duration::from_micros(20);

/// How long after a pipeline stage begins the next one does: the time bash takes to fork.
const STAGE_HEAD_START: Duration = Duration::from_micros(100);

/// What a started shell waits for before it runs.
pub(crate) struct StartGate(oneshot::Receiver<()>);

impl StartGate {
    /// Waits until the gate opens, its holder is gone, or [`LONGEST_WAIT`] has passed.
    pub(crate) async fn opened(self) {
        let _ = tokio::time::timeout(LONGEST_WAIT, self.0).await;
    }

    /// As [`Self::opened`], for a thread that may block.
    fn opened_blocking(mut self) {
        let deadline = Instant::now() + LONGEST_WAIT;
        while matches!(self.0.try_recv(), Err(oneshot::error::TryRecvError::Empty))
            && Instant::now() < deadline
        {
            std::thread::sleep(CLEARANCE_POLL);
        }
    }
}

/// Told when a started shell is past its quick start: it ended, or started a program.
pub(crate) struct Progress(oneshot::Sender<()>);

/// A job's hold on its own error message, until its starter has gone on.
pub(crate) struct HeldBack {
    gate: Option<StartGate>,
    spoken: Progress,
}

impl HeldBack {
    /// Waits until the starter is where a forked child would be running again, and so
    /// would speak up. Returns what the job keeps until it has spoken. The job is on a
    /// thread that may block.
    pub(crate) fn wait(self) -> Progress {
        if let Some(gate) = self.gate {
            gate.opened_blocking();
        }
        self.spoken
    }
}

/// Tells the next stage of a pipeline that this one has begun.
pub(crate) struct StageBegan(oneshot::Sender<()>);

impl StageBegan {
    /// Tells the next stage that this one runs now.
    pub(crate) fn signal(self) {
        let _ = self.0.send(());
    }
}

/// What a process substitution waits for before it runs.
pub(crate) struct SubstitutionStart {
    gate: StartGate,
    before: Option<StageStart>,
    began: StageBegan,
}

impl SubstitutionStart {
    /// Waits until the shell that started the substitution lets it go, and the
    /// substitution before it has begun. Call it on a thread of its own.
    pub(crate) async fn opened(self) {
        self.gate.opened().await;
        if let Some(before) = self.before {
            let _ = before.opened().await;
        }
        self.began.signal();
    }
}

/// What a pipeline stage waits for before it runs: the stage before it.
pub(crate) struct StageStart {
    began: oneshot::Receiver<()>,
    gate: oneshot::Receiver<()>,
}

impl StageStart {
    /// Waits until the stage before has begun and then worked for [`STAGE_HEAD_START`],
    /// or is past its quick start. Returns what that stage clears this one's programs
    /// with, unless it is past its quick start already.
    ///
    /// The wait is too short for a timer, so it spins: call it on a thread of its own.
    pub(crate) async fn opened(self) -> Option<StartGate> {
        let Self { began, mut gate } = self;
        let _ = tokio::time::timeout(LONGEST_WAIT, began).await;

        let deadline = Instant::now() + STAGE_HEAD_START;
        loop {
            match gate.try_recv() {
                Err(oneshot::error::TryRecvError::Empty) if Instant::now() < deadline => {
                    std::thread::yield_now();
                }
                Err(oneshot::error::TryRecvError::Empty) => return Some(StartGate(gate)),
                Ok(()) | Err(oneshot::error::TryRecvError::Closed) => return None,
            }
        }
    }
}

/// What a held shell is to the shell that holds it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum HeldKind {
    /// A background job: it runs when its starter forks again, or reads its process ID.
    Job,
    /// The next stage of a pipeline: it stays held while this stage may yet be refused.
    Stage,
}

struct Held {
    kind: HeldKind,
    since: Instant,
    gate: oneshot::Sender<()>,
    progress: Option<oneshot::Receiver<()>>,
}

/// The shells a shell holds back.
#[derive(Default)]
struct HeldSet {
    shells: Vec<Held>,
    /// Whether the holder waits for its jobs to get going: a job that fails then says so
    /// at once.
    waits_for_jobs: bool,
}

type HeldShells = Arc<Mutex<HeldSet>>;

/// The gates a shell holds for the shells it started, and what it owes its own starter.
#[derive(Default)]
pub(crate) struct StartOrder {
    held: HeldShells,
    own_progress: Mutex<Option<Progress>>,
    /// In a background job: the gates its starter holds.
    starter: Mutex<Option<HeldShells>>,
    /// In a pipeline stage: opens when the stage before may no longer stop the pipeline.
    clearance: Mutex<Option<StartGate>>,
    /// What the next process substitution of this shell waits for: the one before it.
    next_substitution: Mutex<Option<StageStart>>,
}

/// A cloned shell holds no gates: they stay with the shell that started the others.
impl Clone for StartOrder {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl StartOrder {
    /// Holds back a background job that is about to start, and makes `job` its order: it
    /// reports its progress to this one. Returns the job's gate.
    pub(crate) fn hold_job(&self, job: &Self) -> StartGate {
        let (gate, opened) = oneshot::channel();
        let (progress, progressed) = oneshot::channel();
        if let Ok(mut held) = self.held.lock() {
            held.shells.push(Held {
                kind: HeldKind::Job,
                since: Instant::now(),
                gate,
                progress: Some(progressed),
            });
        }
        if let Ok(mut own) = job.own_progress.lock() {
            *own = Some(Progress(progress));
        }
        if let Ok(mut starter) = job.starter.lock() {
            *starter = Some(Arc::clone(&self.held));
        }
        StartGate(opened)
    }

    /// Returns whether this is the order of a background job's own shell.
    pub(crate) fn is_job(&self) -> bool {
        self.starter.lock().is_ok_and(|starter| starter.is_some())
    }

    /// In a background job that failed before it started a program: tells its starter that
    /// the job is about to speak, so that a starter that yields to its jobs, as a script
    /// does when it ends, waits for it. Call it before the job gets its process ID, which
    /// lets the starter go on.
    pub(crate) fn begin_hold_back(&self) -> Option<HeldBack> {
        let starter = self
            .starter
            .lock()
            .ok()
            .and_then(|starter| starter.clone())?;
        let (gate, opened) = oneshot::channel();
        let (spoken, has_spoken) = oneshot::channel();
        let mut held = starter.lock().ok()?;
        // A starter that is yielding right now is where a forked child would be running.
        let waits_for_starter = !held.waits_for_jobs;
        held.shells.push(Held {
            kind: HeldKind::Job,
            since: Instant::now(),
            gate,
            progress: Some(has_spoken),
        });
        Some(HeldBack {
            gate: waits_for_starter.then_some(StartGate(opened)),
            spoken: Progress(spoken),
        })
    }

    /// Holds back a process substitution that is about to start, as a job is: bash forks
    /// it just before the command it is for, which is then as far along as it is.
    /// Also puts it after the substitution this shell started before it, as bash forks
    /// them in order. `substitution` is the order of its shell.
    pub(crate) fn hold_substitution(&self, substitution: &Self) -> SubstitutionStart {
        let (gate, opened) = oneshot::channel();
        if let Ok(mut held) = self.held.lock() {
            held.shells.push(Held {
                kind: HeldKind::Job,
                since: Instant::now(),
                gate,
                progress: None,
            });
        }
        let (began, next) = substitution.hold_next_stage();
        let before = self
            .next_substitution
            .lock()
            .ok()
            .and_then(|mut link| link.replace(next));
        SubstitutionStart {
            gate: StartGate(opened),
            before,
            began,
        }
    }

    /// Holds back the next stage of a pipeline, which follows this shell alone. Returns
    /// what this stage tells it has begun with, and what the next stage waits for.
    pub(crate) fn hold_next_stage(&self) -> (StageBegan, StageStart) {
        let (gate, opened) = oneshot::channel();
        let (began, has_begun) = oneshot::channel();
        if let Ok(mut held) = self.held.lock() {
            held.shells.push(Held {
                kind: HeldKind::Stage,
                since: Instant::now(),
                gate,
                progress: None,
            });
        }
        let start = StageStart {
            began: has_begun,
            gate: opened,
        };
        (StageBegan(began), start)
    }

    /// Makes this the order of a pipeline stage that started while the stage before it
    /// could still stop the pipeline.
    pub(crate) fn await_clearance(&self, clearance: StartGate) {
        if let Ok(mut own) = self.clearance.lock() {
            *own = Some(clearance);
        }
    }

    /// Waits until the stage before this one may no longer stop the pipeline. Call it
    /// before starting a program. A stage runs on a thread of its own, which this blocks.
    pub(crate) fn cleared(&self) {
        let clearance = self.clearance.lock().ok().and_then(|mut own| own.take());
        if let Some(clearance) = clearance {
            clearance.opened_blocking();
        }
    }

    /// Opens every gate held, and reports this shell's own progress. Returns what tells
    /// of the progress of the shells let go.
    pub(crate) fn release(&self) -> Vec<oneshot::Receiver<()>> {
        if let Ok(mut own) = self.own_progress.lock()
            && let Some(Progress(progress)) = own.take()
        {
            let _ = progress.send(());
        }
        let Ok(mut held) = self.held.lock() else {
            return Vec::new();
        };
        held.shells
            .drain(..)
            .filter_map(|held| {
                let _ = held.gate.send(());
                held.progress
            })
            .collect()
    }

    /// Opens the gates if the oldest has been held for [`HEAD_START`].
    pub(crate) fn release_due(&self) {
        let due = self.held.lock().is_ok_and(|held| {
            held.shells
                .first()
                .is_some_and(|held| held.since.elapsed() >= HEAD_START)
        });
        if due {
            let _ = self.release();
        }
    }

    /// Returns whether this shell holds back a background job.
    pub(crate) fn holds_jobs(&self) -> bool {
        self.held
            .lock()
            .is_ok_and(|held| held.shells.iter().any(|held| held.kind == HeldKind::Job))
    }

    /// Opens the gates of the background jobs, and returns what tells of their progress.
    /// The next stage of a pipeline stays held: this shell's program may yet be refused.
    pub(crate) fn release_jobs(&self) -> Vec<oneshot::Receiver<()>> {
        self.release_jobs_and_wait(false)
    }

    fn release_jobs_and_wait(&self, waits_for_jobs: bool) -> Vec<oneshot::Receiver<()>> {
        let Ok(mut held) = self.held.lock() else {
            return Vec::new();
        };
        held.waits_for_jobs = waits_for_jobs;
        let (jobs, stages): (Vec<_>, Vec<_>) = held
            .shells
            .drain(..)
            .partition(|held| held.kind == HeldKind::Job);
        held.shells = stages;
        let progress: Vec<_> = jobs
            .into_iter()
            .filter_map(|held| {
                let _ = held.gate.send(());
                held.progress
            })
            .collect();
        // With nothing to wait for, the wait is over: a job that speaks from here on holds
        // its message back again.
        if progress.is_empty() {
            held.waits_for_jobs = false;
        }
        progress
    }

    /// Opens the gates of the background jobs and waits a moment for them to get past
    /// their quick start, as they would while this shell forks again.
    pub(crate) async fn yield_to_started(&self) {
        self.yield_to_started_for(LONGEST_YIELD).await;
    }

    /// As [`Self::yield_to_started`], when the script has ended.
    pub(crate) async fn yield_to_last_started(&self) {
        self.yield_to_started_for(LONGEST_LAST_YIELD).await;
    }

    async fn yield_to_started_for(&self, limit: Duration) {
        let deadline = tokio::time::Instant::now() + limit;
        // A job may say during the wait that it is about to speak: that is waited for too.
        loop {
            let progress = self.release_jobs_and_wait(true);
            if progress.is_empty() {
                return;
            }
            let progressed = async {
                for progressed in progress {
                    let _ = progressed.await;
                }
            };
            if tokio::time::timeout_at(deadline, progressed).await.is_err() {
                break;
            }
        }
        if let Ok(mut held) = self.held.lock() {
            held.waits_for_jobs = false;
        }
    }
}
