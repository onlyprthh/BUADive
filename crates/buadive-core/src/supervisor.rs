//! Task supervisor: at most [`MAX_PARALLEL_TASKS`] desktop tasks run at once,
//! extra work queues FIFO up to a bounded admission limit (beyond it new
//! work is refused as `Failed`, never queued without bound to run stale
//! minutes later), chat runs on its own independent lane, dependent work
//! waits outside the lane slots until every predecessor is terminal, and
//! exactly one task at a time may hold the actuator (mouse/keyboard) lease.
//!
//! Pure coordination logic — no I/O, no platform calls, no new dependencies.
//! Cancellation is a hand-rolled [`CancelFlag`] (`AtomicBool` + `Notify`)
//! instead of `tokio-util`'s `CancellationToken`, which is not in the
//! workspace. Cancellation is cooperative: a running task observes its flag
//! between steps and finishes; [`Supervisor::abort`] is the hard stop for
//! spawned tasks that will not yield.
//!
//! Two ways to run work:
//! - [`Supervisor::spawn`] — the supervisor owns admission, state transitions
//!   and slot release (including on panic).
//! - [`Supervisor::submit`] — manual mode: the caller awaits
//!   [`TaskHandle::wait_admitted`], calls [`Supervisor::mark_running`], and
//!   must call [`Supervisor::finish`] exactly once when done, or the slot
//!   leaks. Prefer `spawn`.

use crate::steer::SteerSignal;
use chrono::{DateTime, Utc};
use parking_lot::{Mutex, MutexGuard};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use tokio::sync::{mpsc, watch, Notify, Semaphore};
use tokio::task::AbortHandle;

/// Hard ceiling on parallel desktop tasks, whatever the config asks for.
pub const MAX_PARALLEL_TASKS: usize = 5;
/// Chat turns are conversational, so the chat lane runs one at a time by
/// default — but it never waits behind desktop tasks or the actuator.
pub const DEFAULT_CHAT_LANE_CAPACITY: usize = 1;
/// Bounded per-task steer inbox. Voice steering must never block the caller,
/// so delivery is `try_send`: a full inbox is an error the caller can see,
/// not a stall.
pub const DEFAULT_STEER_INBOX_CAPACITY: usize = 32;
/// Terminal tasks kept for snapshots/diagnostics before pruning.
pub const DEFAULT_RETAINED_FINISHED: usize = 32;
/// Admission bound: desktop tasks allowed to wait (queued FIFO plus
/// waiting on a dependency) beyond the running slots. One utterance
/// segments into at most 16 pieces, so 20 waiting covers a full
/// utterance plus mid-run additions; beyond it the user is told the
/// queue is full instead of stale work executing long after it was
/// spoken.
pub const DEFAULT_MAX_QUEUED_TASKS: usize = 20;
/// Admission bound for waiting chat turns (chat runs one at a time;
/// a deep chat backlog is stale conversation, not work to replay).
pub const DEFAULT_MAX_QUEUED_CHAT: usize = 8;
/// Hard ceilings whatever the config asks for, so no configuration
/// can reintroduce unbounded queues/inboxes/retention.
pub const MAX_QUEUED_PER_LANE: usize = 64;
pub const MAX_CHAT_LANE_CAPACITY: usize = 5;
pub const MAX_STEER_INBOX_CAPACITY: usize = 256;
pub const MAX_RETAINED_FINISHED: usize = 256;

/// Monotonic task identity, unique across lanes for the supervisor's life.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct TaskId(pub u64);

impl TaskId {
    pub fn get(self) -> u64 {
        self.0
    }
}

impl fmt::Display for TaskId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "task-{}", self.0)
    }
}

/// Which lane a unit of work runs on. Lanes have separate capacity and
/// separate FIFO queues; neither can starve or block the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Lane {
    /// Desktop work. Capped at [`MAX_PARALLEL_TASKS`]; may hold the actuator.
    Task,
    /// Conversation. Independent of the task cap and the actuator lease;
    /// a chat context can never acquire the actuator (if it needs to click,
    /// it is a task).
    Chat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    /// Waiting for a free slot in its lane.
    Queued,
    /// Waiting for every predecessor to reach a terminal state.
    /// Holds no lane slot and is not in the FIFO queue, so a chain
    /// of dependents can never starve (or deadlock) the work they
    /// wait for: independent work admits past them.
    WaitingForDependency,
    /// Slot reserved, work not started yet.
    Admitted,
    Running,
    /// Running, but blocked on the single actuator lease. Still holds its
    /// lane slot.
    WaitingForActuator,
    /// Cancel requested; the task still holds its slot until it finishes.
    Cancelling,
    Completed,
    Failed,
    Cancelled,
}

impl TaskState {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }

    /// Whether this state consumes one of the lane's parallel slots.
    pub fn occupies_slot(self) -> bool {
        matches!(
            self,
            Self::Admitted | Self::Running | Self::WaitingForActuator | Self::Cancelling
        )
    }
}

/// How a unit of work ended, as reported by the work itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskOutcome {
    Completed,
    Failed(String),
    Cancelled,
}

/// Cooperative cancellation flag: the `CancellationToken` shape without the
/// `tokio-util` dependency. Cheap to clone; every clone observes the same
/// flag. Cancelling is idempotent.
#[derive(Clone)]
pub struct CancelFlag {
    flag: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl CancelFlag {
    pub fn new() -> Self {
        Self {
            flag: Arc::new(AtomicBool::new(false)),
            notify: Arc::new(Notify::new()),
        }
    }

    /// Request cancellation. Returns `true` only for the first request.
    pub fn cancel(&self) -> bool {
        let first = !self.flag.swap(true, Ordering::SeqCst);
        if first {
            self.notify.notify_waiters();
        }
        first
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }

    /// Resolves once cancellation is requested (immediately if already).
    /// Safe in `tokio::select!`: the waiter is registered before the flag is
    /// re-checked, so a cancel racing the await cannot be missed.
    pub async fn cancelled(&self) {
        loop {
            if self.is_cancelled() {
                return;
            }
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }
}

impl Default for CancelFlag {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for CancelFlag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CancelFlag")
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

/// One steering message delivered to a task's inbox.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SteerMessage {
    pub text: String,
    pub signal: SteerSignal,
    /// Supervisor-assigned delivery sequence (global, monotonic). `0` until
    /// the message has actually been delivered into an inbox.
    pub seq: u64,
}

impl SteerMessage {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            signal: SteerSignal::Speech,
            seq: 0,
        }
    }

    pub fn with_signal(text: impl Into<String>, signal: SteerSignal) -> Self {
        Self {
            text: text.into(),
            signal,
            seq: 0,
        }
    }

    pub fn stop() -> Self {
        Self::with_signal("stop", SteerSignal::Stop)
    }

    pub fn hold() -> Self {
        Self::with_signal("hold", SteerSignal::Hold)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SteerDelivery {
    Delivered,
    /// Pure backchannel ("hmm", "okay", …): acknowledged, not delivered,
    /// so it cannot disturb the running task.
    IgnoredBackchannel,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SteerError {
    UnknownTask(TaskId),
    AlreadyFinished(TaskId, TaskState),
    /// Inbox full; the undelivered message is handed back to the caller.
    InboxFull {
        task: TaskId,
        message: Box<SteerMessage>,
    },
}

impl fmt::Display for SteerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownTask(id) => write!(f, "unknown {id}"),
            Self::AlreadyFinished(id, state) => write!(f, "{id} already finished ({state:?})"),
            Self::InboxFull { task, .. } => write!(f, "{task} steer inbox is full"),
        }
    }
}

impl std::error::Error for SteerError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SupervisorConfig {
    /// Parallel desktop tasks. Clamped to `1..=MAX_PARALLEL_TASKS`.
    pub max_parallel_tasks: usize,
    /// Parallel chat turns. Clamped to at least 1.
    pub chat_lane_capacity: usize,
    /// Per-task steer inbox bound. Clamped to at least 1.
    pub steer_inbox_capacity: usize,
    /// Terminal tasks retained for snapshots. May be 0 (prune immediately).
    pub retained_finished: usize,
    /// Waiting (queued + dependency-waiting) desktop tasks admitted
    /// beyond the running slots. Further submissions are refused
    /// `Failed` at admission. Clamped to `0..=MAX_QUEUED_PER_LANE`.
    pub max_queued_tasks: usize,
    /// Waiting chat turns admitted beyond the chat slots.
    pub max_queued_chat: usize,
}

impl Default for SupervisorConfig {
    fn default() -> Self {
        Self {
            max_parallel_tasks: MAX_PARALLEL_TASKS,
            chat_lane_capacity: DEFAULT_CHAT_LANE_CAPACITY,
            steer_inbox_capacity: DEFAULT_STEER_INBOX_CAPACITY,
            retained_finished: DEFAULT_RETAINED_FINISHED,
            max_queued_tasks: DEFAULT_MAX_QUEUED_TASKS,
            max_queued_chat: DEFAULT_MAX_QUEUED_CHAT,
        }
    }
}

impl SupervisorConfig {
    fn normalized(self) -> Self {
        Self {
            max_parallel_tasks: self.max_parallel_tasks.clamp(1, MAX_PARALLEL_TASKS),
            chat_lane_capacity: self.chat_lane_capacity.clamp(1, MAX_CHAT_LANE_CAPACITY),
            steer_inbox_capacity: self
                .steer_inbox_capacity
                .clamp(1, MAX_STEER_INBOX_CAPACITY),
            retained_finished: self.retained_finished.min(MAX_RETAINED_FINISHED),
            max_queued_tasks: self.max_queued_tasks.min(MAX_QUEUED_PER_LANE),
            max_queued_chat: self.max_queued_chat.min(MAX_QUEUED_PER_LANE),
        }
    }

    fn capacity(&self, lane: Lane) -> usize {
        match lane {
            Lane::Task => self.max_parallel_tasks,
            Lane::Chat => self.chat_lane_capacity,
        }
    }

    fn max_queued(&self, lane: Lane) -> usize {
        match lane {
            Lane::Task => self.max_queued_tasks,
            Lane::Chat => self.max_queued_chat,
        }
    }
}

/// Point-in-time view of one task. Cheap to clone for UI/diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskSnapshot {
    pub id: TaskId,
    pub lane: Lane,
    pub title: String,
    pub state: TaskState,
    pub cancel_requested: bool,
    pub holds_actuator: bool,
    pub submitted_at: DateTime<Utc>,
    pub admitted_at: Option<DateTime<Utc>>,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    pub failure: Option<String>,
    /// Predecessors this work waits/waited for (empty = independent).
    pub depends_on: Vec<TaskId>,
    pub steers_delivered: u64,
    pub steers_dropped: u64,
    pub backchannels_ignored: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SupervisorCounts {
    pub tasks_active: usize,
    pub tasks_queued: usize,
    /// Waiting on a predecessor; holds no slot (see
    /// [`TaskState::WaitingForDependency`]).
    pub tasks_waiting_dependency: usize,
    pub chat_active: usize,
    pub chat_queued: usize,
    pub chat_waiting_dependency: usize,
    pub actuator_holder: Option<TaskId>,
}

struct TaskEntry {
    id: TaskId,
    lane: Lane,
    title: String,
    state_tx: watch::Sender<TaskState>,
    cancel: CancelFlag,
    steer_tx: mpsc::Sender<SteerMessage>,
    submitted_at: DateTime<Utc>,
    admitted_at: Option<DateTime<Utc>>,
    started_at: Option<DateTime<Utc>>,
    finished_at: Option<DateTime<Utc>>,
    failure: Option<String>,
    holds_actuator: bool,
    depends_on: Vec<TaskId>,
    /// Terminal state of each predecessor, captured when it finished
    /// (or at admission if it already had), parallel to
    /// `depends_on`. Captured, not re-read: a predecessor pruned
    /// from retention before the dependent runs must not turn a
    /// proven completion into "unknown, skip".
    dependency_states: Vec<Option<TaskState>>,
    steers_delivered: u64,
    steers_dropped: u64,
    backchannels_ignored: u64,
    abort: Option<AbortHandle>,
    finish_seq: u64,
}

impl TaskEntry {
    fn state(&self) -> TaskState {
        *self.state_tx.borrow()
    }

    fn set_state(&self, state: TaskState) {
        self.state_tx.send_replace(state);
    }

    fn snapshot(&self) -> TaskSnapshot {
        TaskSnapshot {
            id: self.id,
            lane: self.lane,
            title: self.title.clone(),
            state: self.state(),
            cancel_requested: self.cancel.is_cancelled(),
            holds_actuator: self.holds_actuator,
            submitted_at: self.submitted_at,
            admitted_at: self.admitted_at,
            started_at: self.started_at,
            finished_at: self.finished_at,
            failure: self.failure.clone(),
            depends_on: self.depends_on.clone(),
            steers_delivered: self.steers_delivered,
            steers_dropped: self.steers_dropped,
            backchannels_ignored: self.backchannels_ignored,
        }
    }
}

#[derive(Default)]
struct Registry {
    next_id: u64,
    next_steer_seq: u64,
    next_finish_seq: u64,
    tasks: HashMap<TaskId, TaskEntry>,
    task_queue: VecDeque<TaskId>,
    chat_queue: VecDeque<TaskId>,
}

impl Registry {
    fn queue_mut(&mut self, lane: Lane) -> &mut VecDeque<TaskId> {
        match lane {
            Lane::Task => &mut self.task_queue,
            Lane::Chat => &mut self.chat_queue,
        }
    }

    fn active_count(&self, lane: Lane) -> usize {
        self.tasks
            .values()
            .filter(|t| t.lane == lane && t.state().occupies_slot())
            .count()
    }

    /// Work admitted but not yet holding a slot: FIFO-queued plus
    /// dependency-waiting. This is what admission bounds — counting
    /// only the FIFO queue would let dependents pile up without
    /// limit behind one predecessor.
    fn waiting_count(&self, lane: Lane) -> usize {
        self.tasks
            .values()
            .filter(|t| {
                t.lane == lane
                    && matches!(
                        t.state(),
                        TaskState::Queued | TaskState::WaitingForDependency
                    )
            })
            .count()
    }

    fn waiting_dependency_count(&self, lane: Lane) -> usize {
        self.tasks
            .values()
            .filter(|t| t.lane == lane && t.state() == TaskState::WaitingForDependency)
            .count()
    }

    /// Admit queued work FIFO while the lane has free slots. Slot occupancy
    /// is derived from task states (single source of truth), so promotion
    /// can never over-admit after a double-finish or an abort race.
    fn promote(&mut self, config: &SupervisorConfig) {
        for lane in [Lane::Task, Lane::Chat] {
            // Count once per lane and track admissions locally:
            // recounting scanned every retained task (finished
            // included) per admitted task, on every submit/finish.
            let mut active = self.active_count(lane);
            while active < config.capacity(lane) {
                let Some(id) = self.queue_mut(lane).pop_front() else {
                    break;
                };
                match self.tasks.get_mut(&id) {
                    Some(entry) if entry.state() == TaskState::Queued => {
                        entry.admitted_at = Some(Utc::now());
                        entry.set_state(TaskState::Admitted);
                        active += 1;
                    }
                    // Stale queue entry (cancelled/pruned): skip it.
                    _ => continue,
                }
            }
        }
    }

    fn prune_finished(&mut self, retained: usize) {
        // A predecessor a live dependent still references is never
        // pruned: its terminal state is the dependent's proof.
        let protected: std::collections::HashSet<TaskId> = self
            .tasks
            .values()
            .filter(|t| !t.state().is_terminal())
            .flat_map(|t| t.depends_on.iter().copied())
            .collect();
        let mut terminal: Vec<(u64, TaskId)> = self
            .tasks
            .values()
            .filter(|t| t.state().is_terminal() && !protected.contains(&t.id))
            .map(|t| (t.finish_seq, t.id))
            .collect();
        if terminal.len() <= retained {
            return;
        }
        terminal.sort_unstable();
        let excess = terminal.len() - retained;
        for (_, id) in terminal.into_iter().take(excess) {
            self.tasks.remove(&id);
        }
    }

    /// Move a task to a terminal state exactly once, free its slot and
    /// promote queued work. Returns `false` if it was already terminal
    /// (or unknown), which makes finish/abort races harmless.
    fn terminate(
        &mut self,
        config: &SupervisorConfig,
        id: TaskId,
        state: TaskState,
        failure: Option<String>,
    ) -> bool {
        debug_assert!(state.is_terminal());
        let Some(entry) = self.tasks.get_mut(&id) else {
            return false;
        };
        if entry.state().is_terminal() {
            return false;
        }
        if failure.is_some() {
            entry.failure = failure;
        }
        entry.finished_at = Some(Utc::now());
        entry.holds_actuator = false;
        entry.abort = None;
        self.next_finish_seq += 1;
        entry.finish_seq = self.next_finish_seq;
        entry.set_state(state);
        self.task_queue.retain(|queued| *queued != id);
        self.chat_queue.retain(|queued| *queued != id);
        // Release dependents whose every predecessor is now
        // terminal: capture each predecessor's terminal state into
        // the dependent (pruning must not erase the proof), then
        // join the FIFO queue — only now may they take a slot.
        // They already counted against the admission bound while
        // waiting, so joining the queue cannot exceed it.
        let mut released: Vec<TaskId> = Vec::new();
        for entry in self.tasks.values_mut() {
            if entry.state() != TaskState::WaitingForDependency {
                continue;
            }
            for (dep, captured) in entry
                .depends_on
                .iter()
                .zip(entry.dependency_states.iter_mut())
            {
                if *dep == id {
                    *captured = Some(state);
                }
            }
            if entry.dependency_states.iter().all(Option::is_some) {
                released.push(entry.id);
            }
        }
        released.sort_unstable();
        for dep_id in released {
            if let Some(entry) = self.tasks.get_mut(&dep_id) {
                entry.set_state(TaskState::Queued);
                let lane = entry.lane;
                self.queue_mut(lane).push_back(dep_id);
            }
        }
        self.prune_finished(config.retained_finished);
        self.promote(config);
        true
    }
}

struct Inner {
    config: SupervisorConfig,
    registry: Mutex<Registry>,
    actuator: ActuatorPool,
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, Registry> {
        self.registry.lock()
    }
}

/// The supervisor. Clone freely; every clone coordinates the same tasks.
#[derive(Clone)]
pub struct Supervisor {
    inner: Arc<Inner>,
}

impl Supervisor {
    pub fn new() -> Self {
        Self::with_config(SupervisorConfig::default())
    }

    pub fn with_config(config: SupervisorConfig) -> Self {
        let config = config.normalized();
        let inner = Arc::new_cyclic(|weak: &Weak<Inner>| Inner {
            config,
            registry: Mutex::new(Registry::default()),
            actuator: ActuatorPool {
                semaphore: Arc::new(Semaphore::new(1)),
                holder: Arc::new(Mutex::new(None)),
                inner: weak.clone(),
            },
        });
        Self { inner }
    }

    pub fn config(&self) -> SupervisorConfig {
        self.inner.config
    }

    /// Register work and return its handle. Admitted immediately if the lane
    /// has a free slot, otherwise queued FIFO behind earlier work in the
    /// same lane. Never blocks. Admission is bounded: when the lane's
    /// waiting bound is already reached, the work is refused — the
    /// handle is already `Failed` (reason in its snapshot) and
    /// `wait_admitted` returns `false`, so spawned work never runs.
    pub fn submit(&self, lane: Lane, title: impl Into<String>) -> TaskHandle {
        self.submit_after(lane, title, &[])
    }

    /// Register work that must not start until every predecessor in
    /// `depends_on` is terminal. While any predecessor is live the
    /// work is [`TaskState::WaitingForDependency`]: it holds no lane
    /// slot and sits in no FIFO queue, so dependents cannot starve
    /// or deadlock the work they wait for, and independent work
    /// admits past them. Once the last predecessor finishes it joins
    /// the FIFO queue and competes for a slot like any other work;
    /// the predecessors' terminal states are captured into
    /// [`TaskContext::dependency_states`] so the work itself decides
    /// whether a failed predecessor means skip. An unknown
    /// predecessor (never existed, or pruned before admission) is
    /// refused `Failed`: completion that cannot be proven must not
    /// be assumed. The same waiting bound as [`Supervisor::submit`]
    /// applies — dependency-waiting counts against it.
    pub fn submit_after(
        &self,
        lane: Lane,
        title: impl Into<String>,
        depends_on: &[TaskId],
    ) -> TaskHandle {
        let (steer_tx, steer_rx) = mpsc::channel(self.inner.config.steer_inbox_capacity);
        let (state_tx, state_rx) = watch::channel(TaskState::Queued);
        let cancel = CancelFlag::new();
        let mut registry = self.inner.lock();
        registry.next_id += 1;
        let id = TaskId(registry.next_id);
        // Capture predecessor states now: terminal ones are proof,
        // live ones release this work from `terminate`, unknown
        // ones refuse it.
        let mut dependency_states: Vec<Option<TaskState>> = Vec::with_capacity(depends_on.len());
        let mut unknown_dep: Option<TaskId> = None;
        for dep in depends_on {
            match registry.tasks.get(dep) {
                Some(entry) if entry.state().is_terminal() => {
                    dependency_states.push(Some(entry.state()));
                }
                Some(_) => dependency_states.push(None),
                None => {
                    unknown_dep = Some(*dep);
                    dependency_states.push(None);
                }
            }
        }
        let waits_for_dependency = dependency_states.iter().any(Option::is_none);
        // Immediate admission needs a free slot AND nobody waiting
        // ahead in this lane (FIFO fairness). Anything else waits,
        // and waiting is bounded.
        let queue_ahead = match lane {
            Lane::Task => registry.task_queue.len(),
            Lane::Chat => registry.chat_queue.len(),
        };
        let admits_now = !waits_for_dependency
            && queue_ahead == 0
            && registry.active_count(lane) < self.inner.config.capacity(lane);
        let refusal: Option<String> = if let Some(dep) = unknown_dep {
            Some(format!(
                "Not started: the earlier task it depends on ({dep}) is unknown, so its completion cannot be proven."
            ))
        } else if !admits_now
            && registry.waiting_count(lane) >= self.inner.config.max_queued(lane)
        {
            Some(format!(
                "Not started: {} {} already waiting; say it again once some finish.",
                registry.waiting_count(lane),
                match lane {
                    Lane::Task => "tasks are",
                    Lane::Chat => "chat turns are",
                }
            ))
        } else {
            None
        };
        let initial_state = if refusal.is_some() {
            TaskState::Failed
        } else if waits_for_dependency {
            TaskState::WaitingForDependency
        } else {
            TaskState::Queued
        };
        state_tx.send_replace(initial_state);
        registry.tasks.insert(
            id,
            TaskEntry {
                id,
                lane,
                title: title.into(),
                state_tx,
                cancel: cancel.clone(),
                steer_tx,
                submitted_at: Utc::now(),
                admitted_at: None,
                started_at: None,
                finished_at: None,
                failure: refusal.clone(),
                holds_actuator: false,
                depends_on: depends_on.to_vec(),
                dependency_states,
                steers_delivered: 0,
                steers_dropped: 0,
                backchannels_ignored: 0,
                abort: None,
                finish_seq: 0,
            },
        );
        if refusal.is_some() {
            // Terminal at admission: assign a finish sequence so
            // retention pruning treats it like any finished work.
            registry.next_finish_seq += 1;
            let seq = registry.next_finish_seq;
            if let Some(entry) = registry.tasks.get_mut(&id) {
                entry.finish_seq = seq;
                entry.finished_at = Some(Utc::now());
            }
            registry.prune_finished(self.inner.config.retained_finished);
        } else if !waits_for_dependency {
            registry.queue_mut(lane).push_back(id);
            registry.promote(&self.inner.config);
        }
        TaskHandle {
            id,
            lane,
            cancel,
            steer_rx,
            state_rx,
        }
    }

    /// Spawn work under supervision: waits for admission, runs `work` with a
    /// [`TaskContext`], and always releases the slot — on completion,
    /// cooperative cancellation, or panic (reported as `Failed`).
    ///
    /// If the task is cancelled before admission or before it starts, `work`
    /// is never invoked. Cancellation while running is cooperative: `work`
    /// must observe `ctx.cancel` (or its steer inbox) and return.
    pub fn spawn<F, Fut>(&self, lane: Lane, title: impl Into<String>, work: F) -> TaskId
    where
        F: FnOnce(TaskContext) -> Fut + Send + 'static,
        Fut: Future<Output = TaskOutcome> + Send + 'static,
    {
        self.spawn_after(lane, title, &[], work)
    }

    /// Spawn work that waits for every predecessor in `depends_on`
    /// before it may take a lane slot (see
    /// [`Supervisor::submit_after`]). Refused work (queue full,
    /// unknown predecessor) never invokes `work`.
    pub fn spawn_after<F, Fut>(
        &self,
        lane: Lane,
        title: impl Into<String>,
        depends_on: &[TaskId],
        work: F,
    ) -> TaskId
    where
        F: FnOnce(TaskContext) -> Fut + Send + 'static,
        Fut: Future<Output = TaskOutcome> + Send + 'static,
    {
        let mut handle = self.submit_after(lane, title, depends_on);
        let id = handle.id;
        let supervisor = self.clone();
        let join = tokio::spawn(async move {
            if !handle.wait_admitted().await {
                return; // Cancelled while queued; already terminal.
            }
            if handle.cancel.is_cancelled() || !supervisor.mark_running(id) {
                supervisor.finish(id, TaskOutcome::Cancelled);
                return;
            }
            let title = supervisor
                .snapshot(id)
                .map(|s| s.title)
                .unwrap_or_default();
            let dependency_states = supervisor
                .inner
                .lock()
                .tasks
                .get(&id)
                .map(|e| e.dependency_states.clone())
                .unwrap_or_default();
            let ctx = TaskContext {
                id,
                lane,
                title,
                cancel: handle.cancel.clone(),
                steer_rx: handle.steer_rx,
                dependency_states,
                supervisor: supervisor.clone(),
            };
            // Inner spawn so a panic becomes Failed instead of a leaked slot.
            // The guard aborts the inner task if this wrapper is aborted, so
            // a hard stop cannot detach running work.
            let inner = tokio::spawn(async move { work(ctx).await });
            let _abort_inner_on_drop = AbortOnDrop(inner.abort_handle());
            let outcome = match inner.await {
                Ok(outcome) => outcome,
                Err(err) if err.is_cancelled() => TaskOutcome::Cancelled,
                Err(err) => TaskOutcome::Failed(format!("panicked: {}", panic_message(err))),
            };
            supervisor.finish(id, outcome);
        });
        let mut registry = self.inner.lock();
        if let Some(entry) = registry.tasks.get_mut(&id) {
            if !entry.state().is_terminal() {
                entry.abort = Some(join.abort_handle());
            }
        }
        id
    }

    pub fn spawn_task<F, Fut>(&self, title: impl Into<String>, work: F) -> TaskId
    where
        F: FnOnce(TaskContext) -> Fut + Send + 'static,
        Fut: Future<Output = TaskOutcome> + Send + 'static,
    {
        self.spawn(Lane::Task, title, work)
    }

    pub fn spawn_task_after<F, Fut>(
        &self,
        title: impl Into<String>,
        depends_on: &[TaskId],
        work: F,
    ) -> TaskId
    where
        F: FnOnce(TaskContext) -> Fut + Send + 'static,
        Fut: Future<Output = TaskOutcome> + Send + 'static,
    {
        self.spawn_after(Lane::Task, title, depends_on, work)
    }

    pub fn spawn_chat<F, Fut>(&self, title: impl Into<String>, work: F) -> TaskId
    where
        F: FnOnce(TaskContext) -> Fut + Send + 'static,
        Fut: Future<Output = TaskOutcome> + Send + 'static,
    {
        self.spawn(Lane::Chat, title, work)
    }

    /// Manual mode: `Admitted -> Running`. Returns `false` if the task is
    /// not admitted (queued, cancelling, terminal, or unknown) — in that
    /// case do not start the work; call [`Supervisor::finish`] with
    /// `Cancelled` to release the slot.
    pub fn mark_running(&self, id: TaskId) -> bool {
        let mut registry = self.inner.lock();
        match registry.tasks.get_mut(&id) {
            Some(entry) if entry.state() == TaskState::Admitted => {
                entry.started_at = Some(Utc::now());
                entry.set_state(TaskState::Running);
                true
            }
            _ => false,
        }
    }

    /// Record a terminal outcome and promote queued work. Idempotent: only
    /// the first finish counts. If cancellation was requested, the task is
    /// recorded `Cancelled` even if the work reports `Completed`/`Failed`
    /// (the failure text is still kept in the snapshot).
    pub fn finish(&self, id: TaskId, outcome: TaskOutcome) -> bool {
        let mut registry = self.inner.lock();
        let Some(entry) = registry.tasks.get(&id) else {
            return false;
        };
        if entry.state().is_terminal() {
            return false;
        }
        let (state, failure) = match outcome {
            TaskOutcome::Completed => (TaskState::Completed, None),
            TaskOutcome::Failed(reason) => (TaskState::Failed, Some(reason)),
            TaskOutcome::Cancelled => (TaskState::Cancelled, None),
        };
        let state = if entry.cancel.is_cancelled() {
            TaskState::Cancelled
        } else {
            state
        };
        registry.terminate(&self.inner.config, id, state, failure)
    }

    /// Request cancellation. Queued and dependency-waiting work is
    /// cancelled immediately and never admitted; admitted/running
    /// work moves to `Cancelling` and keeps its
    /// slot until it finishes. Returns `false` if already cancelling or
    /// terminal/unknown.
    pub fn cancel(&self, id: TaskId) -> bool {
        let mut registry = self.inner.lock();
        let Some(entry) = registry.tasks.get(&id) else {
            return false;
        };
        match entry.state() {
            TaskState::Queued | TaskState::WaitingForDependency => {
                entry.cancel.cancel();
                registry.terminate(&self.inner.config, id, TaskState::Cancelled, None)
            }
            TaskState::Admitted | TaskState::Running | TaskState::WaitingForActuator => {
                entry.cancel.cancel();
                if let Some(entry) = registry.tasks.get(&id) {
                    entry.set_state(TaskState::Cancelling);
                }
                true
            }
            TaskState::Cancelling | TaskState::Completed | TaskState::Failed
            | TaskState::Cancelled => false,
        }
    }

    /// Hard stop for a spawned task: aborts its future, records `Cancelled`
    /// and frees the slot immediately. Returns `true` if a live spawned
    /// future was aborted. For manual (`submit`) work there is nothing to
    /// abort, so this degrades to cooperative [`Supervisor::cancel`] and
    /// returns `false`. Prefer cooperative cancel; abort can interrupt a
    /// mouse/keyboard sequence mid-step.
    pub fn abort(&self, id: TaskId) -> bool {
        let abort_handle = {
            let mut registry = self.inner.lock();
            let Some(entry) = registry.tasks.get_mut(&id) else {
                return false;
            };
            if entry.state().is_terminal() {
                return false;
            }
            let handle = entry.abort.take();
            if handle.is_none() && entry.state().occupies_slot() {
                drop(registry);
                self.cancel(id);
                return false;
            }
            entry.cancel.cancel();
            registry.terminate(&self.inner.config, id, TaskState::Cancelled, None);
            handle
        };
        match abort_handle {
            Some(handle) => {
                handle.abort();
                true
            }
            None => false,
        }
    }

    /// Cancel every non-terminal task in one lane. `cancel_lane(Lane::Task)`
    /// leaves chat untouched, and vice versa. Returns how many were newly
    /// cancelled/cancelling.
    pub fn cancel_lane(&self, lane: Lane) -> usize {
        let ids: Vec<TaskId> = {
            let registry = self.inner.lock();
            registry
                .tasks
                .values()
                .filter(|t| t.lane == lane && !t.state().is_terminal())
                .map(|t| t.id)
                .collect()
        };
        ids.into_iter().filter(|id| self.cancel(*id)).count()
    }

    /// Cancel everything, both lanes (emergency stop).
    pub fn cancel_all(&self) -> usize {
        self.cancel_lane(Lane::Task) + self.cancel_lane(Lane::Chat)
    }

    /// Deliver a steer message to one task's inbox. Never blocks.
    pub fn steer(&self, id: TaskId, message: SteerMessage) -> Result<SteerDelivery, SteerError> {
        let mut registry = self.inner.lock();
        Self::steer_locked(&mut registry, id, message)
    }

    /// Deliver spoken/text steering, silently ignoring pure backchannel
    /// ("hmm", "okay", "uh-huh") so acknowledgements cannot disturb a
    /// running task. Use [`Supervisor::steer_text_awaiting_answer`] when the
    /// task asked a question — then acknowledgements are real answers.
    pub fn steer_text(&self, id: TaskId, text: impl Into<String>) -> Result<SteerDelivery, SteerError> {
        self.steer_text_inner(id, text.into(), false)
    }

    pub fn steer_text_awaiting_answer(
        &self,
        id: TaskId,
        text: impl Into<String>,
    ) -> Result<SteerDelivery, SteerError> {
        self.steer_text_inner(id, text.into(), true)
    }

    fn steer_text_inner(
        &self,
        id: TaskId,
        text: String,
        awaiting_answer: bool,
    ) -> Result<SteerDelivery, SteerError> {
        let mut registry = self.inner.lock();
        let Some(entry) = registry.tasks.get(&id) else {
            return Err(SteerError::UnknownTask(id));
        };
        if entry.state().is_terminal() {
            return Err(SteerError::AlreadyFinished(id, entry.state()));
        }
        if is_ignorable_backchannel(&text, awaiting_answer) {
            if let Some(entry) = registry.tasks.get_mut(&id) {
                entry.backchannels_ignored += 1;
            }
            return Ok(SteerDelivery::IgnoredBackchannel);
        }
        Self::steer_locked(&mut registry, id, SteerMessage::text(text))
    }

    fn steer_locked(
        registry: &mut Registry,
        id: TaskId,
        mut message: SteerMessage,
    ) -> Result<SteerDelivery, SteerError> {
        let Some(entry) = registry.tasks.get(&id) else {
            return Err(SteerError::UnknownTask(id));
        };
        if entry.state().is_terminal() {
            return Err(SteerError::AlreadyFinished(id, entry.state()));
        }
        registry.next_steer_seq += 1;
        message.seq = registry.next_steer_seq;
        let steer_tx = entry.steer_tx.clone();
        match steer_tx.try_send(message) {
            Ok(()) => {
                if let Some(entry) = registry.tasks.get_mut(&id) {
                    entry.steers_delivered += 1;
                }
                Ok(SteerDelivery::Delivered)
            }
            Err(mpsc::error::TrySendError::Full(message)) => {
                if let Some(entry) = registry.tasks.get_mut(&id) {
                    entry.steers_dropped += 1;
                }
                Err(SteerError::InboxFull {
                    task: id,
                    message: Box::new(message),
                })
            }
            Err(mpsc::error::TrySendError::Closed(message)) => {
                // Receiver dropped (manual handle discarded): the task can
                // no longer be steered. Report it like a full inbox so the
                // caller keeps the message.
                if let Some(entry) = registry.tasks.get_mut(&id) {
                    entry.steers_dropped += 1;
                }
                Err(SteerError::InboxFull {
                    task: id,
                    message: Box::new(message),
                })
            }
        }
    }

    /// The single-actuator lease pool shared by all tasks.
    pub fn actuator(&self) -> ActuatorPool {
        self.inner.actuator.clone()
    }

    pub fn actuator_holder(&self) -> Option<TaskId> {
        *self.inner.actuator.holder.lock()
    }

    pub fn state(&self, id: TaskId) -> Option<TaskState> {
        self.inner.lock().tasks.get(&id).map(|e| e.state())
    }

    pub fn snapshot(&self, id: TaskId) -> Option<TaskSnapshot> {
        self.inner.lock().tasks.get(&id).map(|e| e.snapshot())
    }

    /// All retained tasks (active, queued, and recently finished), by id.
    pub fn snapshots(&self) -> Vec<TaskSnapshot> {
        let registry = self.inner.lock();
        let mut snapshots: Vec<TaskSnapshot> =
            registry.tasks.values().map(|e| e.snapshot()).collect();
        snapshots.sort_by_key(|s| s.id);
        snapshots
    }

    pub fn counts(&self) -> SupervisorCounts {
        // Never hold the registry lock while taking the actuator
        // holder lock (or vice versa): grant() takes holder-then-
        // registry in sequence, so nesting them here in the opposite
        // order deadlocked a diagnostics read against a lease grant.
        let (
            tasks_active,
            tasks_queued,
            tasks_waiting_dependency,
            chat_active,
            chat_queued,
            chat_waiting_dependency,
        ) = {
            let registry = self.inner.lock();
            (
                registry.active_count(Lane::Task),
                registry.task_queue.len(),
                registry.waiting_dependency_count(Lane::Task),
                registry.active_count(Lane::Chat),
                registry.chat_queue.len(),
                registry.waiting_dependency_count(Lane::Chat),
            )
        };
        SupervisorCounts {
            tasks_active,
            tasks_queued,
            tasks_waiting_dependency,
            chat_active,
            chat_queued,
            chat_waiting_dependency,
            actuator_holder: self.actuator_holder(),
        }
    }

    pub fn available_slots(&self, lane: Lane) -> usize {
        let registry = self.inner.lock();
        self.inner
            .config
            .capacity(lane)
            .saturating_sub(registry.active_count(lane))
    }

    pub fn queued_ids(&self, lane: Lane) -> Vec<TaskId> {
        let registry = self.inner.lock();
        match lane {
            Lane::Task => registry.task_queue.iter().copied().collect(),
            Lane::Chat => registry.chat_queue.iter().copied().collect(),
        }
    }

    /// Drop retained terminal tasks beyond the newest `keep`. Active and
    /// queued tasks are never pruned. Returns how many were removed.
    pub fn prune_finished(&self, keep: usize) -> usize {
        let mut registry = self.inner.lock();
        let before = registry.tasks.len();
        registry.prune_finished(keep);
        before - registry.tasks.len()
    }

    fn set_waiting_for_actuator(&self, id: TaskId, waiting: bool) {
        let registry = self.inner.lock();
        if let Some(entry) = registry.tasks.get(&id) {
            match (waiting, entry.state()) {
                (true, TaskState::Running) => entry.set_state(TaskState::WaitingForActuator),
                (false, TaskState::WaitingForActuator) => entry.set_state(TaskState::Running),
                _ => {}
            }
        }
    }
}

impl Default for Supervisor {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for Supervisor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Supervisor")
            .field("counts", &self.counts())
            .finish()
    }
}

struct AbortOnDrop(AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn panic_message(err: tokio::task::JoinError) -> String {
    if err.is_panic() {
        let payload = err.into_panic();
        if let Some(message) = payload.downcast_ref::<&str>() {
            return (*message).to_string();
        }
        if let Some(message) = payload.downcast_ref::<String>() {
            return message.clone();
        }
    }
    "unknown panic".to_string()
}

/// Handle for manually submitted work ([`Supervisor::submit`]).
pub struct TaskHandle {
    pub id: TaskId,
    pub lane: Lane,
    pub cancel: CancelFlag,
    pub steer_rx: mpsc::Receiver<SteerMessage>,
    state_rx: watch::Receiver<TaskState>,
}

impl TaskHandle {
    pub fn state(&self) -> TaskState {
        *self.state_rx.borrow()
    }

    /// Wait until a lane slot is reserved for this task. `true` means the
    /// slot is held (states `Admitted`/`Running`/`WaitingForActuator`, or
    /// `Cancelling` if cancel raced admission — check `cancel` before
    /// starting). `false` means the task ended while queued and must not run.
    pub async fn wait_admitted(&mut self) -> bool {
        loop {
            let state = *self.state_rx.borrow_and_update();
            match state {
                TaskState::Queued | TaskState::WaitingForDependency => {}
                TaskState::Admitted
                | TaskState::Running
                | TaskState::WaitingForActuator
                | TaskState::Cancelling => return true,
                TaskState::Completed | TaskState::Failed | TaskState::Cancelled => {
                    return false;
                }
            }
            if self.state_rx.changed().await.is_err() {
                return false;
            }
        }
    }

    /// Wait until the task reaches a terminal state.
    pub async fn wait_terminal(&mut self) -> TaskState {
        loop {
            let state = *self.state_rx.borrow_and_update();
            if state.is_terminal() {
                return state;
            }
            if self.state_rx.changed().await.is_err() {
                return *self.state_rx.borrow();
            }
        }
    }
}

impl fmt::Debug for TaskHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TaskHandle")
            .field("id", &self.id)
            .field("lane", &self.lane)
            .field("state", &self.state())
            .finish()
    }
}

/// What spawned work receives: its identity, cancel flag, steer inbox, and
/// access to the actuator lease.
pub struct TaskContext {
    pub id: TaskId,
    pub lane: Lane,
    pub title: String,
    pub cancel: CancelFlag,
    pub steer_rx: mpsc::Receiver<SteerMessage>,
    dependency_states: Vec<Option<TaskState>>,
    supervisor: Supervisor,
}

impl TaskContext {
    pub fn supervisor(&self) -> &Supervisor {
        &self.supervisor
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// Terminal state of each predecessor this work waited for,
    /// parallel to the `depends_on` given at spawn (empty for
    /// independent work). Every entry is `Some` by the time work
    /// runs; captured at predecessor finish, so retention pruning
    /// cannot erase a proven completion.
    pub fn dependency_states(&self) -> &[Option<TaskState>] {
        &self.dependency_states
    }

    /// Next steer message, or `None` when the inbox is closed. Combine with
    /// `cancel.cancelled()` in `tokio::select!` for responsive steering.
    pub async fn next_steer(&mut self) -> Option<SteerMessage> {
        self.steer_rx.recv().await
    }

    /// Wait for the single actuator (mouse/keyboard) lease. FIFO-fair among
    /// waiters. Returns `None` if cancelled while waiting (or already
    /// cancelled) — a cancelled task never takes the mouse. Chat-lane
    /// contexts always get `None`: chat must not actuate.
    ///
    /// The lease is not reentrant: a task holding it must drop it before
    /// acquiring again, and should hold it only for one atomic action
    /// sequence so other tasks are not starved.
    pub async fn acquire_actuator(&self) -> Option<ActuatorLease> {
        if self.lane == Lane::Chat {
            return None;
        }
        self.supervisor.set_waiting_for_actuator(self.id, true);
        let lease = self
            .supervisor
            .inner
            .actuator
            .acquire(self.id, &self.cancel)
            .await;
        self.supervisor.set_waiting_for_actuator(self.id, false);
        lease
    }

    /// Non-blocking lease attempt. `None` if another task holds the actuator,
    /// this task is cancelled, or this is the chat lane.
    pub fn try_acquire_actuator(&self) -> Option<ActuatorLease> {
        if self.lane == Lane::Chat || self.cancel.is_cancelled() {
            return None;
        }
        self.supervisor.inner.actuator.try_acquire(self.id)
    }
}

impl fmt::Debug for TaskContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TaskContext")
            .field("id", &self.id)
            .field("lane", &self.lane)
            .field("title", &self.title)
            .finish()
    }
}

/// The single actuator lease pool: a 1-permit semaphore plus holder
/// tracking for snapshots/diagnostics.
#[derive(Clone)]
pub struct ActuatorPool {
    semaphore: Arc<Semaphore>,
    holder: Arc<Mutex<Option<TaskId>>>,
    inner: Weak<Inner>,
}

impl ActuatorPool {
    pub fn holder(&self) -> Option<TaskId> {
        *self.holder.lock()
    }

    pub fn is_available(&self) -> bool {
        self.semaphore.available_permits() > 0
    }

    /// Wait for the lease (FIFO-fair), giving up if `cancel` fires first.
    /// Low-level: prefer [`TaskContext::acquire_actuator`], which also
    /// enforces the chat-lane rule and waiting state.
    pub async fn acquire(&self, task: TaskId, cancel: &CancelFlag) -> Option<ActuatorLease> {
        if cancel.is_cancelled() {
            return None;
        }
        let permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => return None,
            permit = self.semaphore.clone().acquire_owned() => permit.ok()?,
        };
        if cancel.is_cancelled() {
            // Cancel raced the grant: hand the lease straight back.
            drop(permit);
            return None;
        }
        Some(self.grant(task, permit))
    }

    pub fn try_acquire(&self, task: TaskId) -> Option<ActuatorLease> {
        let permit = self.semaphore.clone().try_acquire_owned().ok()?;
        Some(self.grant(task, permit))
    }

    fn grant(
        &self,
        task: TaskId,
        permit: tokio::sync::OwnedSemaphorePermit,
    ) -> ActuatorLease {
        {
            *self.holder.lock() = Some(task);
        } // holder lock released before the registry lock (see counts)
        if let Some(inner) = self.inner.upgrade() {
            // holds_actuator is snapshot-only; the semaphore is the truth.
            let mut registry = inner.lock();
            if let Some(entry) = registry.tasks.get_mut(&task) {
                entry.holds_actuator = true;
            }
        }
        ActuatorLease {
            task,
            pool: self.clone(),
            permit: Some(permit),
        }
    }

    fn release(&self, task: TaskId) {
        {
            let mut holder = self.holder.lock();
            if *holder == Some(task) {
                *holder = None;
            }
        }
        if let Some(inner) = self.inner.upgrade() {
            let mut registry = inner.lock();
            if let Some(entry) = registry.tasks.get_mut(&task) {
                entry.holds_actuator = false;
            }
        }
    }
}

impl fmt::Debug for ActuatorPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ActuatorPool")
            .field("holder", &self.holder())
            .finish()
    }
}

/// RAII actuator lease. Dropping it (or calling [`ActuatorLease::release`])
/// frees the mouse/keyboard for the next waiter.
pub struct ActuatorLease {
    task: TaskId,
    pool: ActuatorPool,
    permit: Option<tokio::sync::OwnedSemaphorePermit>,
}

impl ActuatorLease {
    pub fn task_id(&self) -> TaskId {
        self.task
    }

    pub fn release(self) {
        drop(self);
    }
}

impl Drop for ActuatorLease {
    fn drop(&mut self) {
        // Free the semaphore first, then the tracking: clearing the
        // holder while the permit was still held left a window where
        // diagnostics reported the actuator free while every waiter
        // was still queued behind this lease. release() only clears
        // the holder if it still names this task, so a waiter that
        // was granted in between is never clobbered.
        drop(self.permit.take());
        self.pool.release(self.task);
    }
}

impl fmt::Debug for ActuatorLease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ActuatorLease")
            .field("task", &self.task)
            .finish()
    }
}

/// Why an utterance counts as backchannel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackchannelKind {
    /// Pure filler ("hmm", "uh", "mm-hmm", empty): never carries intent.
    Filler,
    /// Acknowledgement ("okay", "got it", "haan"): carries no new intent
    /// unless the task just asked a question, when it is a real answer.
    Acknowledgement,
}

const FILLER_PHRASES: &[&str] = &[
    "hm", "m", "mhm", "uh", "um", "uhm", "er", "erm", "ah", "oh", "uh huh", "m hm",
];
const ACK_PHRASES: &[&str] = &[
    "ok",
    "okay",
    "right",
    "got it",
    "understood",
    "yeah",
    "yep",
    "yup",
    "sure",
    "fine",
    "cool",
    "great",
    "thanks",
    "thank you",
    "han",
    "acha",
    "thek hai",
    "thik hai",
    "sahi hai",
    "bilkul",
];
// Tokens allowed in multi-word backchannel ("okay okay", "hmm yeah",
// "thank you okay"). Includes phrase-only words like "got"/"it"/"hai";
// single tokens must match a phrase above, so "it" alone is not backchannel.
const FILLER_TOKENS: &[&str] = &["hm", "m", "mhm", "uh", "um", "uhm", "er", "erm", "ah", "oh"];
const ACK_TOKENS: &[&str] = &[
    "ok", "okay", "right", "yeah", "yep", "yup", "sure", "fine", "cool", "great", "thanks",
    "thank", "you", "got", "it", "understood", "han", "acha", "thek", "thik", "sahi", "hai",
    "bilkul",
];

/// Lowercase, punctuation to spaces, squeeze repeated letters ("hmmmm" ->
/// "hm", "okayyy" -> "okay", "accha" -> "acha"). The phrase/token tables
/// above are written in this normalized form.
fn normalize_utterance(text: &str) -> String {
    let mut normalized = String::with_capacity(text.len());
    let mut previous: Option<char> = None;
    for ch in text.chars() {
        let ch = if ch.is_alphanumeric() {
            ch.to_ascii_lowercase()
        } else {
            ' '
        };
        if ch != ' ' && previous == Some(ch) {
            continue;
        }
        normalized.push(ch);
        previous = Some(ch);
    }
    normalized.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Classify an utterance as pure backchannel, or `None` if it may carry
/// intent. Deliberately conservative: any word outside the filler/ack
/// vocabulary makes it meaningful ("okay stop", "hmm open youtube"), and
/// "yes"/"no" are never backchannel — they are answers.
pub fn backchannel_kind(text: &str) -> Option<BackchannelKind> {
    let normalized = normalize_utterance(text);
    if normalized.is_empty() {
        return Some(BackchannelKind::Filler);
    }
    if FILLER_PHRASES.contains(&normalized.as_str()) {
        return Some(BackchannelKind::Filler);
    }
    if ACK_PHRASES.contains(&normalized.as_str()) {
        return Some(BackchannelKind::Acknowledgement);
    }
    let tokens: Vec<&str> = normalized.split_whitespace().collect();
    if tokens.len() < 2 || tokens.len() > 8 {
        return None;
    }
    let mut saw_ack = false;
    for token in tokens {
        if FILLER_TOKENS.contains(&token) {
            continue;
        }
        if ACK_TOKENS.contains(&token) {
            saw_ack = true;
            continue;
        }
        return None;
    }
    Some(if saw_ack {
        BackchannelKind::Acknowledgement
    } else {
        BackchannelKind::Filler
    })
}

pub fn is_backchannel(text: &str) -> bool {
    backchannel_kind(text).is_some()
}

/// Whether an utterance should be ignored instead of steering a task.
/// Fillers are always ignored; acknowledgements are ignored only when the
/// task is not awaiting an answer to a question it asked.
pub fn is_ignorable_backchannel(text: &str, awaiting_answer: bool) -> bool {
    match backchannel_kind(text) {
        Some(BackchannelKind::Filler) => true,
        Some(BackchannelKind::Acknowledgement) => !awaiting_answer,
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    async fn wait_for_state(supervisor: &Supervisor, id: TaskId, want: TaskState) {
        for _ in 0..200 {
            if supervisor.state(id) == Some(want) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("{id} never reached {want:?}, now {:?}", supervisor.state(id));
    }

    #[test]
    fn admits_five_then_queues_fifo_and_promotes_on_finish() {
        let supervisor = Supervisor::new();
        let handles: Vec<TaskHandle> = (0..7)
            .map(|i| supervisor.submit(Lane::Task, format!("job {i}")))
            .collect();
        for handle in &handles[..5] {
            assert_eq!(handle.state(), TaskState::Admitted);
        }
        assert_eq!(handles[5].state(), TaskState::Queued);
        assert_eq!(handles[6].state(), TaskState::Queued);
        assert_eq!(supervisor.available_slots(Lane::Task), 0);
        assert_eq!(
            supervisor.queued_ids(Lane::Task),
            vec![handles[5].id, handles[6].id]
        );

        assert!(supervisor.finish(handles[2].id, TaskOutcome::Completed));
        // Exactly one promotion, the FIFO head.
        assert_eq!(supervisor.state(handles[5].id), Some(TaskState::Admitted));
        assert_eq!(supervisor.state(handles[6].id), Some(TaskState::Queued));
        assert_eq!(supervisor.counts().tasks_active, 5);

        // Double finish is a no-op and must not over-admit.
        assert!(!supervisor.finish(handles[2].id, TaskOutcome::Completed));
        assert_eq!(supervisor.state(handles[6].id), Some(TaskState::Queued));
    }

    #[test]
    fn chat_lane_is_independent_of_full_task_lane() {
        let supervisor = Supervisor::new();
        let tasks: Vec<TaskHandle> = (0..6)
            .map(|i| supervisor.submit(Lane::Task, format!("job {i}")))
            .collect();
        assert_eq!(tasks[5].state(), TaskState::Queued);

        // Chat is admitted even though the task lane is full and queued.
        let chat = supervisor.submit(Lane::Chat, "small talk");
        assert_eq!(chat.state(), TaskState::Admitted);
        // Second chat turn queues behind the first (chat capacity 1)...
        let chat2 = supervisor.submit(Lane::Chat, "more talk");
        assert_eq!(chat2.state(), TaskState::Queued);
        // ...without touching task slots.
        assert_eq!(supervisor.counts().tasks_active, 5);
        assert_eq!(supervisor.counts().chat_active, 1);

        assert!(supervisor.finish(chat.id, TaskOutcome::Completed));
        assert_eq!(supervisor.state(chat2.id), Some(TaskState::Admitted));
        assert_eq!(supervisor.state(tasks[5].id), Some(TaskState::Queued));
    }

    #[tokio::test]
    async fn cancel_queued_never_admits_and_waiter_wakes() {
        let supervisor = Supervisor::new();
        let tasks: Vec<TaskHandle> = (0..5)
            .map(|i| supervisor.submit(Lane::Task, format!("job {i}")))
            .collect();
        let mut queued = supervisor.submit(Lane::Task, "queued");
        let next = supervisor.submit(Lane::Task, "next");

        assert!(supervisor.cancel(queued.id));
        assert_eq!(supervisor.state(queued.id), Some(TaskState::Cancelled));
        assert!(!queued.wait_admitted().await);
        assert_eq!(queued.wait_terminal().await, TaskState::Cancelled);
        assert!(!supervisor.cancel(queued.id), "cancel is not repeatable");

        assert!(supervisor.finish(tasks[0].id, TaskOutcome::Completed));
        assert_eq!(supervisor.state(next.id), Some(TaskState::Admitted));
    }

    #[test]
    fn cancel_running_is_cooperative_and_holds_slot_until_finish() {
        let supervisor = Supervisor::new();
        let tasks: Vec<TaskHandle> = (0..5)
            .map(|i| supervisor.submit(Lane::Task, format!("job {i}")))
            .collect();
        let queued = supervisor.submit(Lane::Task, "queued");
        assert!(supervisor.mark_running(tasks[0].id));

        assert!(supervisor.cancel(tasks[0].id));
        assert!(tasks[0].cancel.is_cancelled());
        assert_eq!(supervisor.state(tasks[0].id), Some(TaskState::Cancelling));
        // Slot still held: queued work must not start early.
        assert_eq!(supervisor.state(queued.id), Some(TaskState::Queued));
        assert!(!supervisor.cancel(tasks[0].id));

        // Work reports Completed after noticing the flag late: recorded as
        // Cancelled, slot freed, queue promoted.
        assert!(supervisor.finish(tasks[0].id, TaskOutcome::Completed));
        assert_eq!(supervisor.state(tasks[0].id), Some(TaskState::Cancelled));
        assert_eq!(supervisor.state(queued.id), Some(TaskState::Admitted));
    }

    #[test]
    fn steer_inboxes_are_per_task_ordered_and_sequenced() {
        let supervisor = Supervisor::new();
        let mut a = supervisor.submit(Lane::Task, "a");
        let mut b = supervisor.submit(Lane::Task, "b");

        assert_eq!(
            supervisor.steer_text(a.id, "use the other tab"),
            Ok(SteerDelivery::Delivered)
        );
        assert_eq!(
            supervisor.steer(b.id, SteerMessage::hold()),
            Ok(SteerDelivery::Delivered)
        );
        assert_eq!(
            supervisor.steer_text(a.id, "and zoom in"),
            Ok(SteerDelivery::Delivered)
        );

        let first = a.steer_rx.try_recv().unwrap();
        let second = a.steer_rx.try_recv().unwrap();
        assert_eq!(first.text, "use the other tab");
        assert_eq!(second.text, "and zoom in");
        assert!(second.seq > first.seq && first.seq > 0);
        assert!(a.steer_rx.try_recv().is_err());

        let held = b.steer_rx.try_recv().unwrap();
        assert_eq!(held.signal, SteerSignal::Hold);
        assert_eq!(supervisor.snapshot(a.id).unwrap().steers_delivered, 2);
    }

    #[test]
    fn steer_ignores_backchannel_unless_awaiting_answer() {
        let supervisor = Supervisor::new();
        let mut task = supervisor.submit(Lane::Task, "job");

        for filler in ["hmm", "uh-huh", "okay", "got it", "haan"] {
            assert_eq!(
                supervisor.steer_text(task.id, filler),
                Ok(SteerDelivery::IgnoredBackchannel),
                "{filler:?} should be ignored"
            );
        }
        assert!(task.steer_rx.try_recv().is_err());
        assert_eq!(supervisor.snapshot(task.id).unwrap().backchannels_ignored, 5);

        // Awaiting an answer: acknowledgement is a real reply; filler is not.
        assert_eq!(
            supervisor.steer_text_awaiting_answer(task.id, "okay"),
            Ok(SteerDelivery::Delivered)
        );
        assert_eq!(
            supervisor.steer_text_awaiting_answer(task.id, "hmm"),
            Ok(SteerDelivery::IgnoredBackchannel)
        );
        assert_eq!(task.steer_rx.try_recv().unwrap().text, "okay");

        // Meaningful steering always lands.
        assert_eq!(
            supervisor.steer_text(task.id, "okay stop, other tab"),
            Ok(SteerDelivery::Delivered)
        );
    }

    #[test]
    fn steer_full_inbox_hands_message_back_and_counts_drop() {
        let supervisor = Supervisor::with_config(SupervisorConfig {
            steer_inbox_capacity: 2,
            ..SupervisorConfig::default()
        });
        let task = supervisor.submit(Lane::Task, "job");
        supervisor.steer_text(task.id, "one").unwrap();
        supervisor.steer_text(task.id, "two").unwrap();
        match supervisor.steer_text(task.id, "three") {
            Err(SteerError::InboxFull { task: id, message }) => {
                assert_eq!(id, task.id);
                assert_eq!(message.text, "three");
            }
            other => panic!("expected InboxFull, got {other:?}"),
        }
        let snapshot = supervisor.snapshot(task.id).unwrap();
        assert_eq!(snapshot.steers_delivered, 2);
        assert_eq!(snapshot.steers_dropped, 1);
    }

    #[test]
    fn steer_unknown_and_finished_tasks_error() {
        let supervisor = Supervisor::new();
        assert_eq!(
            supervisor.steer_text(TaskId(999), "hello there"),
            Err(SteerError::UnknownTask(TaskId(999)))
        );
        let task = supervisor.submit(Lane::Task, "job");
        supervisor.finish(task.id, TaskOutcome::Completed);
        assert_eq!(
            supervisor.steer_text(task.id, "hello there"),
            Err(SteerError::AlreadyFinished(task.id, TaskState::Completed))
        );
    }

    #[tokio::test]
    async fn actuator_lease_is_single_holder_and_frees_on_drop() {
        let supervisor = Supervisor::new();
        let a = supervisor.submit(Lane::Task, "a");
        let b = supervisor.submit(Lane::Task, "b");
        let pool = supervisor.actuator();

        let lease = pool.try_acquire(a.id).expect("first lease");
        assert_eq!(pool.holder(), Some(a.id));
        assert_eq!(supervisor.actuator_holder(), Some(a.id));
        assert!(supervisor.snapshot(a.id).unwrap().holds_actuator);
        assert!(pool.try_acquire(b.id).is_none(), "mouse is taken");

        // Async waiter gets it once released.
        let waiter = {
            let pool = pool.clone();
            let cancel = CancelFlag::new();
            tokio::spawn(async move { pool.acquire(b.id, &cancel).await })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiter.is_finished());
        lease.release();
        let lease_b = waiter.await.unwrap().expect("waiter lease");
        assert_eq!(lease_b.task_id(), b.id);
        assert_eq!(pool.holder(), Some(b.id));
        assert!(!supervisor.snapshot(a.id).unwrap().holds_actuator);
        drop(lease_b);
        assert_eq!(pool.holder(), None);
        assert!(pool.is_available());
    }

    #[tokio::test]
    async fn actuator_wait_cancelled_never_takes_lease() {
        let supervisor = Supervisor::new();
        let a = supervisor.submit(Lane::Task, "a");
        let b = supervisor.submit(Lane::Task, "b");
        let pool = supervisor.actuator();
        let lease = pool.try_acquire(a.id).unwrap();

        let cancel = CancelFlag::new();
        let waiter = {
            let pool = pool.clone();
            let cancel = cancel.clone();
            tokio::spawn(async move { pool.acquire(b.id, &cancel).await })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        cancel.cancel();
        assert!(waiter.await.unwrap().is_none());

        drop(lease);
        // The cancelled waiter did not steal or consume the lease.
        assert!(pool.is_available());
        assert_eq!(pool.holder(), None);
        // Already-cancelled flag: no lease even when free.
        assert!(pool.acquire(b.id, &cancel).await.is_none());
    }

    #[tokio::test]
    async fn spawn_runs_at_most_five_and_promotes_as_slots_free() {
        let supervisor = Supervisor::new();
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let mut ids = Vec::new();
        for i in 0..7 {
            let active = active.clone();
            let peak = peak.clone();
            ids.push(supervisor.spawn_task(format!("job {i}"), move |mut ctx| async move {
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                // Run until steered to finish (or cancelled).
                let cancel = ctx.cancel.clone();
                tokio::select! {
                    _ = ctx.next_steer() => {}
                    _ = cancel.cancelled() => return TaskOutcome::Cancelled,
                }
                active.fetch_sub(1, Ordering::SeqCst);
                TaskOutcome::Completed
            }));
        }
        for id in &ids[..5] {
            wait_for_state(&supervisor, *id, TaskState::Running).await;
        }
        assert_eq!(supervisor.state(ids[5]), Some(TaskState::Queued));
        assert_eq!(supervisor.state(ids[6]), Some(TaskState::Queued));
        assert_eq!(peak.load(Ordering::SeqCst), 5);

        supervisor.steer_text(ids[0], "wrap up now").unwrap();
        wait_for_state(&supervisor, ids[0], TaskState::Completed).await;
        wait_for_state(&supervisor, ids[5], TaskState::Running).await;
        assert_eq!(supervisor.state(ids[6]), Some(TaskState::Queued));
        assert!(peak.load(Ordering::SeqCst) <= MAX_PARALLEL_TASKS);

        assert_eq!(supervisor.cancel_lane(Lane::Task), 6);
        for id in &ids[1..] {
            wait_for_state(&supervisor, *id, TaskState::Cancelled).await;
        }
    }

    #[tokio::test]
    async fn spawn_panic_fails_task_and_frees_slot() {
        let supervisor = Supervisor::with_config(SupervisorConfig {
            max_parallel_tasks: 1,
            ..SupervisorConfig::default()
        });
        let panicking = supervisor.spawn_task("boom", |_ctx| async move {
            panic!("kaboom");
            #[allow(unreachable_code)]
            TaskOutcome::Completed
        });
        let next = supervisor.spawn_task("next", |_ctx| async move { TaskOutcome::Completed });

        wait_for_state(&supervisor, panicking, TaskState::Failed).await;
        let snapshot = supervisor.snapshot(panicking).unwrap();
        assert!(snapshot.failure.unwrap().contains("kaboom"));
        wait_for_state(&supervisor, next, TaskState::Completed).await;
    }

    #[tokio::test]
    async fn abort_stops_spawned_work_and_frees_slot() {
        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let supervisor = Supervisor::with_config(SupervisorConfig {
            max_parallel_tasks: 1,
            ..SupervisorConfig::default()
        });
        let dropped = Arc::new(AtomicBool::new(false));
        let stuck = {
            let dropped = dropped.clone();
            supervisor.spawn_task("stuck", move |_ctx| async move {
                let _flag = DropFlag(dropped);
                std::future::pending::<()>().await;
                TaskOutcome::Completed
            })
        };
        let next = supervisor.spawn_task("next", |_ctx| async move { TaskOutcome::Completed });
        wait_for_state(&supervisor, stuck, TaskState::Running).await;
        assert_eq!(supervisor.state(next), Some(TaskState::Queued));

        assert!(supervisor.abort(stuck));
        assert_eq!(supervisor.state(stuck), Some(TaskState::Cancelled));
        wait_for_state(&supervisor, next, TaskState::Completed).await;
        // Inner future really stopped, not detached.
        for _ in 0..100 {
            if dropped.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(dropped.load(Ordering::SeqCst));
        assert!(!supervisor.abort(stuck), "already terminal");
    }

    #[tokio::test]
    async fn chat_context_cannot_take_actuator_but_task_context_can() {
        let supervisor = Supervisor::new();
        let (tx, rx) = tokio::sync::oneshot::channel();
        supervisor.spawn_chat("chat", move |ctx| async move {
            let _ = tx.send(ctx.acquire_actuator().await.is_none() && ctx.try_acquire_actuator().is_none());
            TaskOutcome::Completed
        });
        assert!(rx.await.unwrap());
        assert!(supervisor.actuator().is_available());

        let (tx, rx) = tokio::sync::oneshot::channel();
        let task = supervisor.spawn_task("job", move |ctx| async move {
            let lease = ctx.acquire_actuator().await;
            let _ = tx.send(lease.is_some());
            drop(lease);
            TaskOutcome::Completed
        });
        assert!(rx.await.unwrap());
        wait_for_state(&supervisor, task, TaskState::Completed).await;
    }

    #[tokio::test]
    async fn waiting_for_actuator_state_is_visible() {
        let supervisor = Supervisor::new();
        let holder = supervisor.submit(Lane::Task, "holder");
        let lease = supervisor.actuator().try_acquire(holder.id).unwrap();
        let waiter = supervisor.spawn_task("waiter", move |ctx| async move {
            let lease = ctx.acquire_actuator().await;
            drop(lease);
            TaskOutcome::Completed
        });
        wait_for_state(&supervisor, waiter, TaskState::WaitingForActuator).await;
        drop(lease);
        wait_for_state(&supervisor, waiter, TaskState::Completed).await;
    }

    #[test]
    fn cancel_lane_task_leaves_chat_running() {
        let supervisor = Supervisor::new();
        let task = supervisor.submit(Lane::Task, "job");
        let chat = supervisor.submit(Lane::Chat, "chat");
        assert_eq!(supervisor.cancel_lane(Lane::Task), 1);
        assert_eq!(supervisor.state(task.id), Some(TaskState::Cancelling));
        assert_eq!(supervisor.state(chat.id), Some(TaskState::Admitted));
        assert!(!chat.cancel.is_cancelled());
        assert_eq!(supervisor.cancel_all(), 1, "only chat remains to cancel");
    }

    #[tokio::test]
    async fn cancel_flag_wakes_waiters_and_is_idempotent() {
        let flag = CancelFlag::new();
        let waiter = {
            let flag = flag.clone();
            tokio::spawn(async move { flag.cancelled().await })
        };
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(flag.cancel());
        assert!(!flag.cancel());
        tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("waiter woke")
            .unwrap();
        // Already-cancelled resolves immediately.
        tokio::time::timeout(Duration::from_secs(1), flag.cancelled())
            .await
            .expect("immediate");
    }

    #[test]
    fn config_is_clamped_to_hard_limits() {
        let supervisor = Supervisor::with_config(SupervisorConfig {
            max_parallel_tasks: 99,
            chat_lane_capacity: 99,
            steer_inbox_capacity: 99_999,
            retained_finished: 99_999,
            max_queued_tasks: 99_999,
            max_queued_chat: 99_999,
        });
        assert_eq!(supervisor.config().max_parallel_tasks, MAX_PARALLEL_TASKS);
        assert_eq!(supervisor.config().chat_lane_capacity, MAX_CHAT_LANE_CAPACITY);
        assert_eq!(
            supervisor.config().steer_inbox_capacity,
            MAX_STEER_INBOX_CAPACITY
        );
        assert_eq!(supervisor.config().retained_finished, MAX_RETAINED_FINISHED);
        assert_eq!(supervisor.config().max_queued_tasks, MAX_QUEUED_PER_LANE);
        assert_eq!(supervisor.config().max_queued_chat, MAX_QUEUED_PER_LANE);

        let zero = Supervisor::with_config(SupervisorConfig {
            max_parallel_tasks: 0,
            ..SupervisorConfig::default()
        });
        assert_eq!(zero.config().max_parallel_tasks, 1);
    }

    #[test]
    fn finished_tasks_are_pruned_to_retention() {
        let supervisor = Supervisor::with_config(SupervisorConfig {
            retained_finished: 2,
            ..SupervisorConfig::default()
        });
        let mut ids = Vec::new();
        for i in 0..4 {
            let task = supervisor.submit(Lane::Task, format!("job {i}"));
            supervisor.finish(task.id, TaskOutcome::Completed);
            ids.push(task.id);
        }
        assert!(supervisor.snapshot(ids[0]).is_none());
        assert!(supervisor.snapshot(ids[1]).is_none());
        assert!(supervisor.snapshot(ids[3]).is_some());
        assert_eq!(supervisor.prune_finished(0), 2);
        assert!(supervisor.snapshots().is_empty());
    }

    #[test]
    fn task_ids_are_monotonic_across_lanes() {
        let supervisor = Supervisor::new();
        let a = supervisor.submit(Lane::Task, "a");
        let b = supervisor.submit(Lane::Chat, "b");
        let c = supervisor.submit(Lane::Task, "c");
        assert!(a.id < b.id && b.id < c.id);
        assert_eq!(format!("{}", a.id), format!("task-{}", a.id.get()));
    }

    #[test]
    fn backchannel_classifier_table() {
        for filler in [
            "", " ", "...", "hmm", "HMMMM", "uh", "um", "mm-hmm", "uh-huh", "hmm hmm", "er",
        ] {
            assert_eq!(
                backchannel_kind(filler),
                Some(BackchannelKind::Filler),
                "{filler:?}"
            );
            assert!(is_ignorable_backchannel(filler, true), "{filler:?}");
        }
        for ack in [
            "ok",
            "Okay!",
            "okayyy",
            "right",
            "got it",
            "yeah",
            "yep",
            "thanks",
            "thank you",
            "haan",
            "accha",
            "theek hai",
            "okay okay",
            "hmm yeah",
            "right, right",
        ] {
            assert_eq!(
                backchannel_kind(ack),
                Some(BackchannelKind::Acknowledgement),
                "{ack:?}"
            );
            assert!(is_ignorable_backchannel(ack, false), "{ack:?}");
            assert!(!is_ignorable_backchannel(ack, true), "{ack:?} is an answer");
        }
        for meaningful in [
            "yes",
            "no",
            "okay stop",
            "okay send it",
            "hmm open youtube",
            "right, the other tab",
            "wait",
            "huh",
            "it",
            "thank you so much",
            "yeah but not that one",
        ] {
            assert_eq!(backchannel_kind(meaningful), None, "{meaningful:?}");
            assert!(!is_ignorable_backchannel(meaningful, false), "{meaningful:?}");
        }
    }


    #[test]
    fn admission_is_bounded_and_refusal_is_visible_never_silent() {
        // Unbounded queueing let spoken work pile up and execute
        // stale, long after the user said it. Beyond the waiting
        // bound, admission refuses as Failed with the reason in the
        // snapshot — the caller can tell the user, nothing runs.
        let supervisor = Supervisor::with_config(SupervisorConfig {
            max_parallel_tasks: 1,
            max_queued_tasks: 2,
            max_queued_chat: 1,
            ..SupervisorConfig::default()
        });
        let running = supervisor.submit(Lane::Task, "running");
        let q1 = supervisor.submit(Lane::Task, "queued 1");
        let q2 = supervisor.submit(Lane::Task, "queued 2");
        assert_eq!(running.state(), TaskState::Admitted);
        assert_eq!(q1.state(), TaskState::Queued);
        assert_eq!(q2.state(), TaskState::Queued);
        let refused = supervisor.submit(Lane::Task, "one too many");
        assert_eq!(refused.state(), TaskState::Failed);
        let failure = supervisor.snapshot(refused.id).unwrap().failure.unwrap();
        assert!(failure.contains("already waiting"), "{failure}");
        assert_eq!(supervisor.counts().tasks_queued, 2);
        // A freed slot admits the FIFO head; the refused work is
        // terminal and never promotes.
        assert!(supervisor.finish(running.id, TaskOutcome::Completed));
        assert_eq!(supervisor.state(q1.id), Some(TaskState::Admitted));
        assert_eq!(supervisor.state(refused.id), Some(TaskState::Failed));
        // Chat lane has its own bound.
        let chat = supervisor.submit(Lane::Chat, "chat");
        let chat_q = supervisor.submit(Lane::Chat, "chat queued");
        let chat_refused = supervisor.submit(Lane::Chat, "chat refused");
        assert_eq!(chat.state(), TaskState::Admitted);
        assert_eq!(chat_q.state(), TaskState::Queued);
        assert_eq!(chat_refused.state(), TaskState::Failed);
    }

    #[tokio::test]
    async fn refused_spawn_never_invokes_work() {
        let supervisor = Supervisor::with_config(SupervisorConfig {
            max_parallel_tasks: 1,
            max_queued_tasks: 0,
            ..SupervisorConfig::default()
        });
        let _running = supervisor.submit(Lane::Task, "running");
        let ran = Arc::new(AtomicBool::new(false));
        let flag = ran.clone();
        let id = supervisor.spawn_task("refused", move |_ctx| async move {
            flag.store(true, Ordering::SeqCst);
            TaskOutcome::Completed
        });
        wait_for_state(&supervisor, id, TaskState::Failed).await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!ran.load(Ordering::SeqCst), "refused work must not run");
    }

    #[test]
    fn dependent_work_holds_no_slot_and_independent_work_admits_past_it() {
        // The deadlock this kills: dependents admitted into slots
        // while their predecessor sat queued behind them — every
        // slot held by work waiting for work that could never run.
        let supervisor = Supervisor::with_config(SupervisorConfig {
            max_parallel_tasks: 2,
            ..SupervisorConfig::default()
        });
        let first = supervisor.submit(Lane::Task, "first");
        let second = supervisor.submit(Lane::Task, "second");
        assert_eq!(supervisor.available_slots(Lane::Task), 0);
        // Five dependents on `first`: none takes a slot, none queues.
        let dependents: Vec<TaskHandle> = (0..5)
            .map(|i| supervisor.submit_after(Lane::Task, format!("dep {i}"), &[first.id]))
            .collect();
        for dep in &dependents {
            assert_eq!(dep.state(), TaskState::WaitingForDependency);
        }
        assert_eq!(supervisor.counts().tasks_waiting_dependency, 5);
        assert_eq!(supervisor.counts().tasks_queued, 0);
        assert_eq!(supervisor.counts().tasks_active, 2);
        // Freeing one slot admits independent work past the
        // dependents, not a dependent whose predecessor still runs.
        assert!(supervisor.finish(second.id, TaskOutcome::Completed));
        let independent = supervisor.submit(Lane::Task, "independent");
        assert_eq!(independent.state(), TaskState::Admitted);
        for dep in &dependents {
            assert_eq!(dep.state(), TaskState::WaitingForDependency);
        }
        // Predecessor finishes: dependents join the queue; the one
        // free slot (after independent) goes to the earliest.
        assert!(supervisor.finish(independent.id, TaskOutcome::Completed));
        assert!(supervisor.finish(first.id, TaskOutcome::Completed));
        assert_eq!(supervisor.state(dependents[0].id), Some(TaskState::Admitted));
        assert_eq!(supervisor.state(dependents[1].id), Some(TaskState::Admitted));
        assert_eq!(supervisor.state(dependents[2].id), Some(TaskState::Queued));
        assert_eq!(supervisor.counts().tasks_waiting_dependency, 0);
    }

    #[tokio::test]
    async fn dependency_outcome_is_captured_even_after_predecessor_pruning() {
        // Retention pruning used to be able to erase the
        // predecessor before the dependent ran; the dependent then
        // read "unknown" and skipped work whose predecessor had in
        // fact completed.
        let supervisor = Supervisor::with_config(SupervisorConfig {
            max_parallel_tasks: 1,
            retained_finished: 0,
            ..SupervisorConfig::default()
        });
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let pred = supervisor.spawn_task("predecessor", move |_ctx| async move {
            let _ = rx.await;
            TaskOutcome::Completed
        });
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = seen.clone();
        let dep = supervisor.spawn_task_after("dependent", &[pred], move |ctx| async move {
            *seen_clone.lock() = ctx.dependency_states().to_vec();
            TaskOutcome::Completed
        });
        assert_eq!(supervisor.state(dep), Some(TaskState::WaitingForDependency));
        tx.send(()).unwrap();
        // Retention 0 may prune the dependent itself the moment it
        // completes; the captured outcome is the evidence.
        for _ in 0..200 {
            if !seen.lock().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(*seen.lock(), vec![Some(TaskState::Completed)]);
    }

    #[test]
    fn unknown_predecessor_is_refused_and_waiting_dependent_cancels() {
        let supervisor = Supervisor::new();
        let refused = supervisor.submit_after(Lane::Task, "orphan", &[TaskId(999)]);
        assert_eq!(refused.state(), TaskState::Failed);
        assert!(supervisor
            .snapshot(refused.id)
            .unwrap()
            .failure
            .unwrap()
            .contains("cannot be proven"));
        // Cancelling a dependency-waiting task is immediate; the
        // predecessor finishing later must not resurrect it.
        let pred = supervisor.submit(Lane::Task, "predecessor");
        let dep = supervisor.submit_after(Lane::Task, "dependent", &[pred.id]);
        assert_eq!(dep.state(), TaskState::WaitingForDependency);
        assert!(supervisor.cancel(dep.id));
        assert_eq!(supervisor.state(dep.id), Some(TaskState::Cancelled));
        assert!(supervisor.finish(pred.id, TaskOutcome::Completed));
        assert_eq!(supervisor.state(dep.id), Some(TaskState::Cancelled));
        assert_eq!(supervisor.counts().tasks_active, 0);
    }

    #[test]
    fn dependency_waiting_counts_against_the_admission_bound() {
        // Counting only the FIFO queue would let dependents pile up
        // without limit behind one predecessor.
        let supervisor = Supervisor::with_config(SupervisorConfig {
            max_parallel_tasks: 1,
            max_queued_tasks: 2,
            ..SupervisorConfig::default()
        });
        let pred = supervisor.submit(Lane::Task, "predecessor");
        let d1 = supervisor.submit_after(Lane::Task, "dep 1", &[pred.id]);
        let d2 = supervisor.submit_after(Lane::Task, "dep 2", &[pred.id]);
        let refused = supervisor.submit_after(Lane::Task, "dep 3", &[pred.id]);
        assert_eq!(d1.state(), TaskState::WaitingForDependency);
        assert_eq!(d2.state(), TaskState::WaitingForDependency);
        assert_eq!(refused.state(), TaskState::Failed);
        // Independent work is refused too while the bound is full.
        let refused2 = supervisor.submit(Lane::Task, "independent");
        assert_eq!(refused2.state(), TaskState::Failed);
    }

    #[test]
    fn counts_never_deadlocks_against_lease_grants() {
        // Regression: counts() held the registry lock while taking the
        // holder lock; grant() held the holder lock while taking the
        // registry lock. Concurrent diagnostics + lease churn wedged
        // both threads forever.
        let supervisor = Supervisor::new();
        let task = supervisor.submit(Lane::Task, "holder");
        let pool = supervisor.actuator();
        let churn = {
            let pool = pool.clone();
            let id = task.id;
            std::thread::spawn(move || {
                for _ in 0..2_000 {
                    if let Some(lease) = pool.try_acquire(id) {
                        drop(lease);
                    }
                }
            })
        };
        let reader = {
            let supervisor = supervisor.clone();
            std::thread::spawn(move || {
                for _ in 0..2_000 {
                    let _ = supervisor.counts();
                    let _ = supervisor.snapshot(task.id);
                }
            })
        };
        churn.join().unwrap();
        reader.join().unwrap();
        assert_eq!(supervisor.actuator_holder(), None);
        assert!(pool.is_available());
    }
}
