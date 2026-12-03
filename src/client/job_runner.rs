//! Job Runner - Local parallel job execution engine for Torc workflows.
//!
//! This module provides the [`JobRunner`] struct which manages the execution of workflow jobs
//! on a compute node. It handles job scheduling based on available resources, process lifecycle
//! management, and graceful termination via signal handling.
//!
//! # Signal Handling (SIGTERM)
//!
//! The JobRunner supports graceful termination when running in HPC environments like Slurm.
//! When Slurm is about to reach walltime, it sends SIGTERM to the job runner process. The
//! JobRunner handles this by:
//!
//! 1. **Signal Registration**: External code (e.g., `torc-slurm-job-runner`) registers a signal
//!    handler that sets the termination flag via [`JobRunner::get_termination_flag()`].
//!
//! 2. **Graceful Shutdown**: When the flag is set, the main loop detects it and stops all
//!    running jobs: it sends the termination signal, waits for them to exit, and sets job
//!    status to `JobStatus::Completed` (if exit code is 0) or `JobStatus::Terminated` (if
//!    exit code is non-zero).
//!
//! # Stopping Jobs
//!
//! Every stop (workflow cancel, end time, memory limit, shutdown) goes through
//! [`AsyncCliCommand::request_stop()`]. In direct mode it signals the whole process tree of
//! the job and sends SIGKILL after `sigterm_lead_seconds`. A job is reported, and its
//! resources are released, only when no process of its tree is left.
//!
//! # Per-Step Timeout via srun
//!
//! When running under Slurm, each job step is launched with `srun --time=<runtime>`, which
//! enforces the job's configured runtime at the Slurm level. Slurm sends SIGTERM when the
//! step hits its time limit, then SIGKILL after `KillWait` seconds (typically 30s). This
//! means all jobs get a graceful termination window regardless of configuration.

use chrono::{DateTime, Utc};
use log::{self, debug, error, info, warn};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::client::apis;
use crate::client::apis::configuration::Configuration;
use crate::client::async_cli_command::{AsyncCliCommand, ProcessTable, StopReason};
use crate::client::offline_journal::{FLUSH_BATCH_SIZE, OfflineJournal};
use crate::client::resource_correction::format_duration_iso8601;
use crate::client::resource_monitor::{ResourceMonitor, SystemMetricsSummary};
use crate::client::utils;
use crate::client::workflow_spec::{ExecutionConfig, ExecutionMode};
use crate::config::TorcConfig;
use crate::memory_utils::memory_string_to_gb;
use crate::models::{
    BatchCompleteJobsRequest, ComputeNodesResources, FileModel, JobCompletionEntry, JobModel,
    JobStatus, OutputFileStat, ResourceRequirementsModel, ResultModel, SlurmStatsModel,
    WorkflowModel,
};

/// Local-side result of preparing a job completion: the data to send to the
/// server in a `batch_complete_jobs` call. Returned by `prepare_job_completion`
/// for jobs that were not retried locally.
struct PreparedCompletion {
    job_id: i64,
    final_result: ResultModel,
    slurm_stats: Option<SlurmStatsModel>,
    output_files: Option<Vec<OutputFileStat>>,
}

impl PreparedCompletion {
    fn entry(&self) -> JobCompletionEntry {
        JobCompletionEntry {
            job_id: self.job_id,
            status: self.final_result.status,
            run_id: self.final_result.run_id,
            result: self.final_result.clone(),
            output_files: self.output_files.clone(),
            slurm_stats: self.slurm_stats.clone(),
        }
    }
}

/// Condvar-backed wakeup primitive used by the runner's main loop.
///
/// `wait_with_timeout` blocks up to the given duration; `notify` wakes any
/// waiter immediately. Notifications are remembered: if `notify` is called
/// while no one is waiting, the next `wait_with_timeout` returns immediately
/// without sleeping. This makes it safe for an external thread (e.g. a
/// SIGCHLD handler thread) to call `notify` at any time without coordinating
/// with the runner's loop position.
///
/// `notify` takes a mutex and so is not async-signal-safe. Call it from a
/// normal thread that consumes signals, never from a raw signal handler.
pub struct Wakeup {
    pending: Mutex<bool>,
    cv: Condvar,
}

impl Wakeup {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            pending: Mutex::new(false),
            cv: Condvar::new(),
        })
    }

    /// Wake any waiter. If no one is waiting, the next `wait_with_timeout`
    /// returns immediately.
    pub fn notify(&self) {
        let mut pending = self.pending.lock().unwrap();
        *pending = true;
        self.cv.notify_all();
    }

    /// Wait until notified or `timeout` elapses. Returns `true` if a
    /// notification was consumed, `false` on timeout.
    pub fn wait_with_timeout(&self, timeout: Duration) -> bool {
        let mut pending = self.pending.lock().unwrap();
        if *pending {
            *pending = false;
            return true;
        }

        let deadline = Instant::now() + timeout;
        loop {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }

            let remaining = deadline.saturating_duration_since(now);
            let (next_pending, wait_result) = self.cv.wait_timeout(pending, remaining).unwrap();
            pending = next_pending;

            if *pending {
                *pending = false;
                return true;
            }

            if wait_result.timed_out() {
                return false;
            }
        }
    }
}

impl Default for Wakeup {
    fn default() -> Self {
        Self {
            pending: Mutex::new(false),
            cv: Condvar::new(),
        }
    }
}

/// Upper bound on the idle-wait interval when the runner has no tracked
/// children. In that state every wake-up has to come from the timer
/// (SIGCHLD can't fire), and the only things we'd react to are
/// workflow-complete and idle-exit (`compute_node_wait_for_new_jobs_seconds`)
/// — neither needs slower than 30s resolution.
const IDLE_BACKOFF_CAP_SECS: f64 = 30.0;

/// How long after a locally-observed job completion an *untriggered* action
/// still keeps an idle runner alive. A completion unblocks dependent jobs
/// only when the server's background unblock task runs, so an `on_jobs_ready`
/// action that is about to become triggerable can briefly still look
/// untriggered. This window covers that lag; past it, an
/// untriggered action is one gated on work this node is not doing, and holding
/// the allocation open for it wastes the rest of the walltime.
const ACTION_TRIGGER_GRACE_SECONDS: u64 = 120;

/// How long an exiting runner waits for the processes of a job after it sent SIGKILL. A
/// process can survive SIGKILL for a while (blocked in the kernel, for example on a hung
/// filesystem). Shorter than the default `sigkill_headroom_seconds`, so a runner that
/// stops its jobs at its end time still exits before that time.
const STOP_EXIT_WAIT: Duration = Duration::from_secs(30);

/// Longest wait between two checks of the jobs that an exiting runner is stopping.
const STOP_EXIT_POLL: Duration = Duration::from_secs(1);

/// What the workflow's actions imply about whether an idle runner should stay
/// alive. See [`JobRunner::pending_action_state`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingActionState {
    /// At least one action this runner can handle is triggered
    /// (`trigger_count >= required_triggers`) and unexecuted. It is ready to
    /// run now, so the runner must stay alive to execute it.
    Triggered,
    /// Every unexecuted action this runner can handle is still untriggered.
    /// Whether that is worth waiting for depends on how recently this node
    /// completed a job -- see [`ACTION_TRIGGER_GRACE_SECONDS`].
    UntriggeredOnly,
    /// Nothing unexecuted that this runner could handle.
    None,
}

/// Whether a job runner is able to execute the given action itself.
/// Job runners can handle:
/// - run_commands actions (always)
/// - schedule_nodes actions (including slurm)
fn runner_can_handle_action(action: &crate::models::WorkflowActionModel) -> bool {
    let action_type = &action.action_type;

    match action_type.as_str() {
        "run_commands" => true,
        "schedule_nodes" => {
            // Check scheduler_type in action_config
            let scheduler_type = action
                .action_config
                .get("scheduler_type")
                .and_then(|v| v.as_str())
                .unwrap_or("");

            // Job runners can handle slurm schedule_nodes using schedule_slurm_nodes_for_action
            let can_handle = scheduler_type == "slurm";
            if !can_handle {
                debug!(
                    "Cannot handle schedule_nodes action: scheduler_type='{}' (expected 'slurm'). action_config={:?}",
                    scheduler_type, action.action_config
                );
            }
            can_handle
        }
        _ => {
            debug!(
                "Cannot handle action: unknown action_type='{}'",
                action_type
            );
            false
        }
    }
}

/// Classify a workflow's actions for the idle-exit decision. Split out from
/// [`JobRunner::pending_action_state`] so the decision logic is testable
/// without a server. `already_executed` holds the actions this runner ran
/// itself, which covers persistent actions the server leaves unexecuted.
fn classify_pending_actions(
    actions: &[crate::models::WorkflowActionModel],
    already_executed: &HashSet<i64>,
) -> PendingActionState {
    let mut state = PendingActionState::None;
    // Check if we can handle any unexecuted on_jobs_ready or on_jobs_complete actions
    for action in actions {
        // Skip already executed actions
        if action.executed {
            continue;
        }
        // An action without an id cannot be claimed or executed
        // (check_and_execute_actions skips it), so it must never hold the
        // runner open either.
        let Some(action_id) = action.id else {
            warn!("Ignoring pending action with no id when deciding whether to stay alive");
            continue;
        };
        // Skip actions this runner already took its turn at (persistent
        // actions stay unexecuted server-side so other workers can claim them)
        if already_executed.contains(&action_id) {
            continue;
        }
        // Only consider job-triggered actions (on_jobs_ready, on_jobs_complete)
        // on_workflow_start and on_worker_start are handled at startup
        if action.trigger_type != "on_jobs_ready" && action.trigger_type != "on_jobs_complete" {
            continue;
        }
        if !runner_can_handle_action(action) {
            continue;
        }
        // Mirrors the server's pending query: an action fires only once its
        // trigger count reaches the required threshold.
        let triggered = action.trigger_count >= action.required_triggers;
        debug!(
            "Found unexecuted action {} (trigger={}, type={}, trigger_count={}, \
            required_triggers={}, triggered={}) that we can handle",
            action_id,
            action.trigger_type,
            action.action_type,
            action.trigger_count,
            action.required_triggers,
            triggered
        );
        if triggered {
            return PendingActionState::Triggered;
        }
        state = PendingActionState::UntriggeredOnly;
    }
    state
}

/// Effective sleep interval when the runner has no tracked children. The
/// configured base is the runner's preferred completion-check cadence; when
/// there are no children to check, that rationale doesn't apply and we'd
/// rather keep closing-case detection (workflow-complete, idle-exit,
/// `end_time`) responsive. So idle waits clamp at
/// `min(base, IDLE_BACKOFF_CAP_SECS)`: at most 30s so a long configured
/// base does not delay closing-case detection, and never longer than the
/// configured base so a user who chose a base shorter than 30s keeps that
/// tighter cadence.
fn idle_poll_interval(base: f64) -> f64 {
    base.min(IDLE_BACKOFF_CAP_SECS)
}

/// Compute the next idle-wait interval for the runner's main loop given the
/// current wait, the configured base, the configured cap, whether the last
/// iteration made any progress (a local completion was reaped, or a claim
/// returned jobs), and whether the runner is currently idle (no children
/// being tracked).
///
/// In the non-idle path, progress resets the wait to `base`; a
/// no-progress iteration doubles the wait toward `cap`. The cap is
/// clamped to at least `base` so callers cannot accidentally shrink
/// the wait below the configured floor. ("No-progress" here means the
/// iteration produced no local completion and no claim returned work;
/// it does not imply `is_idle` — a runner with children running can
/// still take a no-progress iteration.)
///
/// In the idle path, the runner is in a closing state (workflow tail or
/// pre-idle-exit) and the wait is simply [`idle_poll_interval`] — no ramp,
/// no base floor. See `idle_poll_interval` for the rationale.
fn next_poll_interval(
    current: f64,
    base: f64,
    cap: f64,
    made_progress: bool,
    is_idle: bool,
) -> f64 {
    if is_idle {
        return idle_poll_interval(base);
    }
    let effective_cap = cap.max(base);
    if made_progress {
        base
    } else {
        (current * 2.0).min(effective_cap).max(base)
    }
}

/// Rule definition for failure handler (parsed from JSON stored in database)
#[derive(Debug, Clone, serde::Deserialize)]
pub struct FailureHandlerRule {
    #[serde(default)]
    pub exit_codes: Vec<i32>,
    /// If true, this rule matches any non-zero exit code
    #[serde(default)]
    pub match_all_exit_codes: bool,
    pub recovery_script: Option<String>,
    #[serde(default = "default_max_retries")]
    pub max_retries: i32,
}

fn default_max_retries() -> i32 {
    3
}

/// Tracks per-node resource availability for multi-node Slurm allocations.
///
/// When running across multiple nodes, the job runner needs to track each node's available
/// resources independently. Without this, dividing remaining total resources by `num_nodes`
/// gives incorrect per-node values when jobs are unevenly distributed across nodes.
///
/// # Approach
///
/// We use `srun --nodelist=<node>` to explicitly place each job step on a specific node,
/// calling `claim_jobs_based_on_resources` once per node with that node's available resources.
/// An alternative would be to let Slurm manage placement and then query `squeue --steps`
/// with the `%N` format field after launch to discover where each step landed. We chose
/// explicit placement to avoid the squeue RPC and to keep resource tracking deterministic.
pub struct PerNodeTracker {
    nodes: Vec<NodeCapacity>,
}

/// Resource capacity for a single node in a multi-node allocation.
pub(crate) struct NodeCapacity {
    name: String,
    available_cpus: i64,
    available_memory_gb: f64,
    available_gpus: i64,
}

impl PerNodeTracker {
    /// Create a new tracker with all nodes initialized to the same per-node capacity.
    pub fn new(
        node_names: Vec<String>,
        cpus_per_node: i64,
        memory_gb_per_node: f64,
        gpus_per_node: i64,
    ) -> Self {
        let nodes = node_names
            .into_iter()
            .map(|name| NodeCapacity {
                name,
                available_cpus: cpus_per_node,
                available_memory_gb: memory_gb_per_node,
                available_gpus: gpus_per_node,
            })
            .collect();
        PerNodeTracker { nodes }
    }

    /// Returns the maximum available resources across all nodes.
    ///
    /// This is sent to the server so it returns jobs that fit on at least one node.
    /// The server filters: `rr.num_cpus <= per_node_cpus`, so reporting the max
    /// ensures we can claim any job that fits on the most-available node.
    fn max_available(&self) -> (i64, f64, i64) {
        let cpus = self
            .nodes
            .iter()
            .map(|n| n.available_cpus)
            .max()
            .unwrap_or(0);
        let memory = self
            .nodes
            .iter()
            .map(|n| n.available_memory_gb)
            .fold(0.0_f64, f64::max);
        let gpus = self
            .nodes
            .iter()
            .map(|n| n.available_gpus)
            .max()
            .unwrap_or(0);
        (cpus, memory, gpus)
    }

    /// Decrement resources on a specific node after a job is placed there.
    fn decrement(&mut self, node_name: &str, cpus: i64, memory_gb: f64, gpus: i64) {
        if let Some(node) = self.nodes.iter_mut().find(|n| n.name == node_name) {
            node.available_cpus -= cpus;
            node.available_memory_gb -= memory_gb;
            node.available_gpus -= gpus;
            debug!(
                "Per-node decrement: node={} cpus={}/{} mem={:.1}/{:.1}GB gpus={}/{}",
                node_name,
                cpus,
                node.available_cpus + cpus,
                memory_gb,
                node.available_memory_gb + memory_gb,
                gpus,
                node.available_gpus + gpus,
            );
        } else {
            warn!(
                "Per-node decrement: node {} not found in tracker, skipping",
                node_name
            );
        }
    }

    /// Increment resources on a specific node when a job completes.
    fn increment(&mut self, node_name: &str, cpus: i64, memory_gb: f64, gpus: i64) {
        if let Some(node) = self.nodes.iter_mut().find(|n| n.name == node_name) {
            node.available_cpus += cpus;
            node.available_memory_gb += memory_gb;
            node.available_gpus += gpus;
            debug!(
                "Per-node increment: node={} cpus_now={} mem_now={:.1}GB gpus_now={}",
                node_name, node.available_cpus, node.available_memory_gb, node.available_gpus,
            );
        } else {
            warn!(
                "Per-node increment: node {} not found in tracker, skipping",
                node_name
            );
        }
    }
}

/// Result of running the job worker, indicating whether any jobs failed or were terminated.
#[derive(Debug, Default, Clone)]
pub struct WorkerResult {
    /// True if any job failed during execution
    pub had_failures: bool,
    /// True if any job was terminated (e.g., due to SIGTERM or time limit)
    pub had_terminations: bool,
}

/// Outcome of attempting to recover a failed job via failure handler.
#[derive(Debug, Clone, PartialEq)]
pub enum RecoveryOutcome {
    /// Job was successfully scheduled for retry
    Retried,
    /// No failure handler defined for this job - use PendingFailed status
    NoHandler,
    /// Failure handler exists but no rule matched the exit code - use PendingFailed status
    NoMatchingRule,
    /// Max retries exceeded - use Failed status
    MaxRetriesExceeded,
    /// API call or other error - use Failed status
    Error(String),
}

#[derive(Debug)]
struct JobRunnerApiError(String);

impl std::fmt::Display for JobRunnerApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for JobRunnerApiError {}

/// Manages parallel job execution on a compute node.
///
/// The JobRunner claims jobs from the server, executes them locally, and reports results.
/// It supports resource-based scheduling (CPU, memory, GPU) and graceful termination
/// via SIGTERM signal handling.
///
/// # Termination Support
///
/// The JobRunner can be gracefully terminated by setting a shared atomic flag. This is
/// typically done from a signal handler when SIGTERM is received (e.g., from Slurm
/// approaching walltime). See the module-level documentation for signal handler setup.
///
/// When termination is requested:
/// - Jobs receive the termination signal, then SIGKILL after `sigterm_lead_seconds`
/// - Jobs that exit cleanly (exit code 0) are set to `JobStatus::Completed`
/// - Jobs that crash or are force-killed are set to `JobStatus::Terminated`
#[allow(dead_code)]
pub struct JobRunner {
    config: Configuration,
    torc_config: TorcConfig,
    workflow: WorkflowModel,
    pub workflow_id: i64,
    pub run_id: i64,
    compute_node_id: i64,
    output_dir: PathBuf,
    job_completion_poll_interval: f64,
    /// Upper bound (in seconds) for the adaptive backoff on the main poll
    /// loop. Empty iterations (no completions, no jobs claimed) double the
    /// wait toward this cap; any completion or claim resets the wait to
    /// `job_completion_poll_interval`.
    claim_backoff_max_secs: f64,
    /// Current wait interval used between iterations of the main loop, in
    /// seconds. Starts at `job_completion_poll_interval` and grows toward
    /// `claim_backoff_max_secs` while the runner is idle.
    current_poll_interval: f64,
    max_parallel_jobs: Option<i64>,
    time_limit: Option<String>,
    end_time: Option<DateTime<Utc>>,
    resources: ComputeNodesResources,
    orig_resources: ComputeNodesResources,
    scheduler_config_id: Option<i64>,
    log_prefix: Option<String>,
    cpu_affinity_cpus_per_job: Option<i64>,
    is_subtask: bool,
    running_jobs: HashMap<i64, AsyncCliCommand>,
    job_resources: HashMap<i64, ResourceRequirementsModel>,
    /// Best-effort cache of file models keyed by file_id.
    ///
    /// This avoids repeated `get_file` API calls when many jobs share the same
    /// input files (fan-in) and also reuses file metadata across output-file
    /// validation and RO-Crate provenance generation.
    file_model_cache: HashMap<i64, FileModel>,
    /// Pool of GPU device identifiers available to this runner (e.g. `"0"`, `"1"` or UUIDs).
    ///
    /// When running in direct mode, Torc sets `CUDA_VISIBLE_DEVICES` (and friends) itself
    /// to prevent concurrent GPU jobs from all defaulting to GPU 0.
    available_gpu_devices: VecDeque<String>,
    /// Snapshot of the full GPU device pool at startup, used for modulo-based fallback
    /// when the available pool is exhausted (e.g. in user-parallelism mode).
    all_gpu_devices: Vec<String>,
    /// Counter for round-robin GPU assignment when the pool is exhausted.
    gpu_fallback_counter: usize,
    /// GPUs assigned to a running job, keyed by job_id.
    job_gpu_devices: HashMap<i64, Vec<String>>,
    /// Per-node resource tracker for multi-node Slurm allocations.
    /// None for single-node allocations where dividing total by 1 is correct.
    node_tracker: Option<PerNodeTracker>,
    /// Maps job_id to the node name where the job is running.
    /// Used to increment the correct node's resources on job completion.
    job_nodes: HashMap<i64, String>,
    execution_config: ExecutionConfig,
    rules: ComputeNodeRules,
    resource_monitor: Option<ResourceMonitor>,
    /// Flag set when a termination signal is received. Shared with signal handler.
    termination_requested: Arc<AtomicBool>,
    /// Flag set when a second termination signal is received: stop waiting for the jobs to
    /// exit and send SIGKILL. Shared with signal handler.
    kill_requested: Arc<AtomicBool>,
    /// Notified when SIGCHLD fires (or termination is requested) so the main
    /// loop can wake from its idle wait without waiting for the full
    /// `job_completion_poll_interval`. Shared with signal-handler threads.
    wakeup: Arc<Wakeup>,
    /// Monotonic timestamp of when a job was last claimed. Used for idle timeout.
    /// Uses std::time::Instant instead of wall clock time to avoid issues with
    /// NTP clock adjustments that could cause premature idle timeout exits.
    last_job_claimed_time: Option<Instant>,
    /// Set when a claim is rejected because `run_id` is no longer the workflow's current run.
    stale_run: bool,
    /// Set by the heartbeat thread when the server reports this compute node as failed.
    node_failed: Arc<AtomicBool>,
    /// Monotonic timestamp of the last job completion this runner observed.
    /// Bounds how long an untriggered action may keep an idle runner alive:
    /// only a local completion can move an action toward its trigger threshold
    /// from this node, so the grace window is measured from that event.
    last_completion_time: Option<Instant>,
    /// When true, ignore the idle timeout while the workflow still has
    /// unfinished jobs with this runner's label.
    persistent: bool,
    /// Actions this runner has already executed in this process. Persistent
    /// actions keep `executed = 0` on the server so every worker gets a turn,
    /// so the server flag alone cannot tell us we are done with one.
    executed_action_ids: HashSet<i64>,
    /// Tracks whether any job failed during this run
    had_failures: bool,
    /// Tracks whether any job was terminated during this run
    had_terminations: bool,
    /// When this job runner started (for calculating duration_seconds)
    start_instant: Instant,
    /// Per-node label (e.g. `wf123_h<host>_r<run>`) used to build unique output
    /// file names, including the offline-drain journal.
    unique_label: String,
    /// Whether offline-drain mode is enabled (from `[client.offline]` config).
    /// When false, an unreachable server causes the runner to kill jobs and exit.
    offline_enabled: bool,
    /// How often to ping the server while draining to check for recovery.
    drain_ping_interval: Duration,
    /// True while the runner is draining: the server is unreachable, no new jobs
    /// are claimed, and completions are written to `offline_journal`.
    offline: bool,
    /// Journal of job completions recorded while offline. Opened lazily when the
    /// runner first enters drain mode; cleared and dropped on resume.
    offline_journal: Option<OfflineJournal>,
    /// True if the server stores the output mtimes and Slurm stats sent in a completion
    /// entry. Older servers ignore those fields, so the runner writes them separately.
    /// Set from the server's API version at startup.
    server_stores_completion_metadata: bool,
    /// True if the server records action outcomes (API 1.1.0). Older servers have no `result`
    /// endpoint, so the runner skips reporting. Set from the server's API version at startup.
    server_supports_action_outcomes: bool,
    /// Monotonic timestamp of the last drain-mode resume ping.
    last_drain_ping: Option<Instant>,
    /// Heartbeat thread, running from `run_worker` until the runner is dropped.
    heartbeat: Option<HeartbeatService>,
    /// Probe used by `maybe_try_resume` to ask whether the server is reachable.
    /// In production this pings the server; tests override it to drive the
    /// drain/resume state machine deterministically without a real server.
    server_reachable_probe: fn(&Configuration) -> bool,
}

/// Sends the heartbeats of a runner's compute node from a thread of its own.
///
/// The main loop can block for a long time (a `run_commands` action, a retry window, a slow
/// request), so heartbeats must not depend on it.
struct HeartbeatService {
    paused: Arc<AtomicBool>,
    /// Dropping the sender disconnects the channel, which stops the thread.
    _stop: std::sync::mpsc::Sender<()>,
}

impl HeartbeatService {
    fn start(interval: Duration, mut beat: impl FnMut() + Send + 'static) -> Self {
        let paused = Arc::new(AtomicBool::new(false));
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        let thread_paused = paused.clone();
        let spawned = std::thread::Builder::new()
            .name("torc-heartbeat".to_string())
            .spawn(move || {
                loop {
                    if !thread_paused.load(Ordering::Relaxed) {
                        beat();
                    }
                    match stopped.recv_timeout(interval) {
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                        _ => break,
                    }
                }
            });
        if let Err(e) = spawned {
            warn!("Failed to start the heartbeat thread: {}", e);
        }
        Self {
            paused,
            _stop: stop,
        }
    }

    /// Stop sending heartbeats (offline-drain) or resume them.
    fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Relaxed);
    }
}

/// Production server-reachability probe: a successful ping means reachable.
fn default_server_reachable_probe(config: &Configuration) -> bool {
    apis::system_api::ping(config).is_ok()
}

impl JobRunner {
    fn parse_visible_devices_list(value: &str) -> Vec<String> {
        value
            .split(',')
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .collect()
    }

    fn detect_gpu_devices(resources_num_gpus: i64) -> (VecDeque<String>, bool) {
        // Prefer an explicit allocation-scoped device list if present.
        // Slurm: CUDA_VISIBLE_DEVICES is commonly set at allocation scope.
        // Some clusters also set SLURM_JOB_GPUS / SLURM_STEP_GPUS.
        if let Ok(v) = std::env::var("CUDA_VISIBLE_DEVICES") {
            let parsed = Self::parse_visible_devices_list(&v);
            if !parsed.is_empty() {
                return (VecDeque::from(parsed), true);
            }
        }
        if let Ok(v) = std::env::var("SLURM_STEP_GPUS") {
            let parsed = Self::parse_visible_devices_list(&v)
                .into_iter()
                .map(|s| {
                    s.trim_start_matches("gpu:")
                        .trim_start_matches("GPU:")
                        .to_string()
                })
                .collect::<Vec<_>>();
            if !parsed.is_empty() {
                return (VecDeque::from(parsed), true);
            }
        }
        if let Ok(v) = std::env::var("SLURM_JOB_GPUS") {
            let parsed = Self::parse_visible_devices_list(&v)
                .into_iter()
                .map(|s| {
                    s.trim_start_matches("gpu:")
                        .trim_start_matches("GPU:")
                        .to_string()
                })
                .collect::<Vec<_>>();
            if !parsed.is_empty() {
                return (VecDeque::from(parsed), true);
            }
        }

        // Fall back to ordinal device indices.
        let fallback = (0..resources_num_gpus.max(0))
            .map(|i| i.to_string())
            .collect::<Vec<_>>();
        (VecDeque::from(fallback), false)
    }

    fn allocate_gpu_devices(&mut self, job_id: i64, num_gpus: i64) -> Option<String> {
        if num_gpus <= 0 {
            return None;
        }

        let requested = num_gpus as usize;
        if self.available_gpu_devices.len() >= requested {
            // Normal path: allocate from the available pool.
            let mut assigned = Vec::with_capacity(requested);
            for _ in 0..requested {
                if let Some(dev) = self.available_gpu_devices.pop_front() {
                    assigned.push(dev);
                }
            }

            let visible = assigned.join(",");
            self.job_gpu_devices.insert(job_id, assigned);
            debug!(
                "Assigned GPUs workflow_id={} job_id={} gpus={}",
                self.workflow_id, job_id, visible
            );
            return Some(visible);
        }

        // Pool exhausted — this can happen in user-parallelism mode where jobs are
        // claimed without resource filtering. Use round-robin over the full device
        // pool so behaviour is deterministic and jobs don't all default to GPU 0.
        if self.all_gpu_devices.is_empty() {
            error!(
                "No GPU devices configured but job requires GPUs \
                 workflow_id={} job_id={} requested={}",
                self.workflow_id, job_id, requested
            );
            return None;
        }

        let pool_size = self.all_gpu_devices.len();
        // Clamp to pool size to avoid duplicate device IDs in CUDA_VISIBLE_DEVICES,
        // which can cause confusing behavior with CUDA/HIP runtimes.
        let clamped = requested.min(pool_size);
        if clamped < requested {
            warn!(
                "Job requests {} GPUs but only {} devices exist, clamping \
                 workflow_id={} job_id={}",
                requested, pool_size, self.workflow_id, job_id
            );
        }
        let mut assigned = Vec::with_capacity(clamped);
        for _ in 0..clamped {
            let idx = self.gpu_fallback_counter % pool_size;
            assigned.push(self.all_gpu_devices[idx].clone());
            self.gpu_fallback_counter += 1;
        }

        let visible = assigned.join(",");
        warn!(
            "GPU pool exhausted, using round-robin fallback \
             workflow_id={} job_id={} gpus={} (oversubscribed)",
            self.workflow_id, job_id, visible
        );
        // Don't track in job_gpu_devices — these are shared, not exclusively owned.
        Some(visible)
    }

    fn release_gpu_devices(&mut self, job_id: i64) {
        if let Some(devs) = self.job_gpu_devices.remove(&job_id) {
            for dev in devs {
                self.available_gpu_devices.push_back(dev);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: Configuration,
        workflow: WorkflowModel,
        run_id: i64,
        compute_node_id: i64,
        output_dir: PathBuf,
        job_completion_poll_interval: f64,
        max_parallel_jobs: Option<i64>,
        time_limit: Option<String>,
        end_time: Option<DateTime<Utc>>,
        resources: ComputeNodesResources,
        scheduler_config_id: Option<i64>,
        log_prefix: Option<String>,
        cpu_affinity_cpus_per_job: Option<i64>,
        is_subtask: bool,
        unique_label: String,
        node_tracker: Option<PerNodeTracker>,
    ) -> Self {
        let workflow_id = workflow.id.expect("Workflow ID must be present");
        let running_jobs: HashMap<i64, AsyncCliCommand> = HashMap::new();
        let torc_config = TorcConfig::load().unwrap_or_default();
        let rules = ComputeNodeRules::new(
            workflow.compute_node_wait_for_new_jobs_seconds,
            workflow.compute_node_ignore_workflow_completion,
            workflow.compute_node_wait_for_healthy_database_minutes,
            workflow.compute_node_min_time_for_new_jobs_seconds,
        );
        let offline_enabled = torc_config.client.offline.enabled;
        let drain_ping_interval =
            Duration::from_secs(torc_config.client.offline.drain_ping_interval_secs.max(1));
        let execution_config = ExecutionConfig::from_workflow_model(&workflow);
        if execution_config.effective_mode() == ExecutionMode::Slurm
            && std::env::var("SLURM_JOB_ID").is_err()
        {
            panic!(
                "Execution mode is 'slurm' but SLURM_JOB_ID is not set. \
                 Cannot run jobs with srun outside a Slurm allocation."
            );
        }
        let job_resources: HashMap<i64, ResourceRequirementsModel> = HashMap::new();
        let file_model_cache: HashMap<i64, FileModel> = HashMap::new();

        let mut resources = resources;
        let available_gpu_devices = if execution_config.effective_mode() == ExecutionMode::Slurm {
            // In Slurm mode, `resources.num_gpus` already represents the
            // allocation-wide accounting pool. Process-local visible device
            // env vars may expose only this node's GPUs, so do not use them
            // to shrink the total pool.
            (0..resources.num_gpus.max(0))
                .map(|i| i.to_string())
                .collect::<VecDeque<_>>()
        } else {
            // In direct mode, if the environment already constrains visible
            // GPUs, use that list as the authoritative device pool and keep
            // the accounting counts aligned with it.
            let (available_gpu_devices, env_constrained) =
                Self::detect_gpu_devices(resources.num_gpus);
            if env_constrained {
                resources.num_gpus = available_gpu_devices.len() as i64;
            }
            available_gpu_devices
        };

        let orig_resources = ComputeNodesResources {
            id: resources.id,
            num_cpus: resources.num_cpus,
            memory_gb: resources.memory_gb,
            num_gpus: resources.num_gpus,
            num_nodes: resources.num_nodes,
            time_limit: resources.time_limit.clone(),
            scheduler_config_id: resources.scheduler_config_id,
            labels: resources.labels.clone(),
        };

        // Initialize resource monitoring if configured
        let resource_monitor = if let Some(ref monitor_config) = workflow.resource_monitor_config {
            if monitor_config.is_enabled() {
                match ResourceMonitor::new(
                    monitor_config.clone(),
                    output_dir.clone(),
                    unique_label.clone(),
                ) {
                    Ok(monitor) => {
                        info!("Resource monitoring enabled");
                        Some(monitor)
                    }
                    Err(e) => {
                        error!("Failed to initialize resource monitor: {}", e);
                        None
                    }
                }
            } else {
                None
            }
        } else {
            None
        };

        let claim_backoff_max_secs = torc_config
            .client
            .run
            .claim_backoff_max_secs
            .max(job_completion_poll_interval);
        JobRunner {
            config,
            torc_config,
            workflow,
            workflow_id,
            run_id,
            compute_node_id,
            output_dir,
            job_completion_poll_interval,
            claim_backoff_max_secs,
            current_poll_interval: job_completion_poll_interval,
            max_parallel_jobs,
            time_limit,
            end_time,
            resources,
            orig_resources,
            scheduler_config_id,
            log_prefix,
            cpu_affinity_cpus_per_job,
            is_subtask,
            running_jobs,
            job_resources,
            file_model_cache,
            all_gpu_devices: Vec::from(available_gpu_devices.clone()),
            gpu_fallback_counter: 0,
            available_gpu_devices,
            job_gpu_devices: HashMap::new(),
            node_tracker,
            job_nodes: HashMap::new(),
            execution_config,
            rules,
            resource_monitor,
            termination_requested: Arc::new(AtomicBool::new(false)),
            kill_requested: Arc::new(AtomicBool::new(false)),
            wakeup: Wakeup::new(),
            last_job_claimed_time: None,
            stale_run: false,
            node_failed: Arc::new(AtomicBool::new(false)),
            last_completion_time: None,
            persistent: false,
            executed_action_ids: HashSet::new(),
            had_failures: false,
            had_terminations: false,
            start_instant: Instant::now(),
            unique_label,
            offline_enabled,
            drain_ping_interval,
            offline: false,
            offline_journal: None,
            server_stores_completion_metadata: true,
            server_supports_action_outcomes: true,
            last_drain_ping: None,
            heartbeat: None,
            server_reachable_probe: default_server_reachable_probe,
        }
    }

    /// Keep the runner alive past `compute_node_wait_for_new_jobs_seconds` for as
    /// long as the workflow has unfinished jobs with this runner's label.
    pub fn set_persistent(&mut self, persistent: bool) {
        self.persistent = persistent;
    }

    /// Whether the workflow still has jobs this runner could claim, now or later:
    /// jobs it has every label for (or unlabeled, when it has none) that are not
    /// finished. Errs on the side of `true` so a persistent runner never exits on
    /// a failed check.
    fn has_unfinished_jobs_for_labels(&self) -> bool {
        if self.offline {
            return true;
        }
        // An empty labels filter selects unlabeled jobs.
        let labels = self.labels_query();
        // One request: sorted by status, the first job has the lowest status, and
        // every status below Completed is unfinished. PendingFailed sorts above
        // the finished statuses, so it gets its own count, but only workflows
        // with `use_pending_failed` can have such jobs.
        let list = |status, sort_by| {
            apis::jobs_api::list_jobs(
                &self.config,
                self.workflow_id,
                status,
                None,
                None,
                Some(0),
                Some(1),
                sort_by,
                None,
                None,
                None,
                None,
                None, // name
                None, // command
                Some(&labels),
                None, // ids
                None, // statuses
                None,
            )
            .map_err(|e| {
                warn!(
                    "Failed to count jobs for persistent runner check workflow_id={}: {}",
                    self.workflow_id, e
                )
            })
            .ok()
        };
        let Some(lowest) = list(None, Some("status")) else {
            return true;
        };
        if lowest
            .items
            .first()
            .and_then(|job| job.status)
            .is_some_and(|status| status.to_int() < JobStatus::Completed.to_int())
        {
            return true;
        }
        self.workflow.use_pending_failed.unwrap_or(false)
            && list(Some(JobStatus::PendingFailed), None).is_none_or(|r| r.total_count > 0)
    }

    /// This runner's labels as the comma-separated `labels` query parameter
    /// (empty when it has none, which selects unlabeled jobs).
    fn labels_query(&self) -> String {
        self.resources
            .labels
            .as_deref()
            .unwrap_or_default()
            .join(",")
    }

    /// Override the claim-backoff cap loaded from config, e.g. from a CLI flag.
    ///
    /// `None` leaves the value loaded from `client.run.claim_backoff_max_secs`
    /// unchanged. The override is clamped to at least
    /// `job_completion_poll_interval`, matching the constructor's invariant.
    /// Non-finite values (`NaN`, `+/-inf`) are ignored to keep
    /// `Duration::from_secs_f64` from panicking later — CLI parsing already
    /// rejects these, this is a defense-in-depth guard for config-sourced
    /// values that bypass the CLI parser.
    pub fn override_claim_backoff_max_secs(&mut self, secs: Option<f64>) {
        if let Some(s) = secs
            && s.is_finite()
        {
            self.claim_backoff_max_secs = s.max(self.job_completion_poll_interval);
        }
    }

    /// Execute an API call with automatic retries for network errors.
    ///
    /// This is a convenience method that wraps [`utils::send_with_retries`] with
    /// the JobRunner's configuration and retry settings.
    fn send_with_retries<T, E, F>(&self, mut api_call: F) -> Result<T, Box<dyn std::error::Error>>
    where
        F: FnMut() -> Result<T, E>,
        E: std::fmt::Display,
    {
        // A runner that was told to stop must not wait out the retry window for a server
        // that is down. Slurm mode keeps waiting: its runner ends at the walltime anyway.
        let direct_mode = self.execution_config.effective_mode() == ExecutionMode::Direct;
        utils::send_with_retries_until(
            &self.config,
            || {
                api_call().map_err(|err| {
                    Box::new(JobRunnerApiError(err.to_string())) as Box<dyn std::error::Error>
                })
            },
            self.rules.compute_node_wait_for_healthy_database_minutes,
            || direct_mode && self.is_termination_requested(),
        )
    }

    fn note_stale_run(&mut self, err: &dyn std::fmt::Display) {
        if err.to_string().contains(crate::STALE_RUN) {
            self.stale_run = true;
        }
    }

    fn box_retry_error<T, E>(result: Result<T, E>) -> Result<T, Box<dyn std::error::Error>>
    where
        E: std::fmt::Display,
    {
        result.map_err(|err| {
            Box::new(JobRunnerApiError(err.to_string())) as Box<dyn std::error::Error>
        })
    }

    fn get_file_model_cached(
        &mut self,
        file_id: i64,
    ) -> Result<FileModel, Box<dyn std::error::Error>> {
        if let Some(file_model) = self.file_model_cache.get(&file_id) {
            return Ok(file_model.clone());
        }

        let file_model = self.send_with_retries(|| {
            Self::box_retry_error(apis::files_api::get_file(&self.config, file_id))
        })?;
        self.file_model_cache.insert(file_id, file_model.clone());
        Ok(file_model)
    }

    fn get_resource_requirements_cached(
        &self,
        cache: &mut HashMap<i64, ResourceRequirementsModel>,
        rr_id: i64,
    ) -> Result<ResourceRequirementsModel, Box<dyn std::error::Error>> {
        if let Some(rr) = cache.get(&rr_id) {
            return Ok(rr.clone());
        }
        let rr = self.send_with_retries(|| {
            Self::box_retry_error(apis::resource_requirements_api::get_resource_requirements(
                &self.config,
                rr_id,
            ))
        })?;
        cache.insert(rr_id, rr.clone());
        Ok(rr)
    }

    fn cache_file_model(&mut self, file_id: i64, file_model: FileModel) {
        self.file_model_cache.insert(file_id, file_model);
    }

    /// Atomically claim a workflow action for execution.
    ///
    /// This is a convenience method that wraps [`utils::claim_action`] with
    /// the JobRunner's configuration and retry settings.
    fn claim_action(&self, action_id: i64) -> Result<bool, Box<dyn std::error::Error>> {
        utils::claim_action(
            &self.config,
            self.workflow_id,
            action_id,
            Some(self.compute_node_id),
            self.rules.compute_node_wait_for_healthy_database_minutes,
        )
    }

    /// Returns a clone of the termination flag for use with signal handlers.
    ///
    /// This method returns an `Arc<AtomicBool>` that can be shared with a signal handler
    /// running in a separate thread. When the flag is set to `true`, the JobRunner's
    /// main loop will detect this and initiate graceful termination of running jobs.
    ///
    /// # Example
    ///
    /// ```ignore
    /// use signal_hook::consts::SIGTERM;
    /// use signal_hook::iterator::Signals;
    /// use std::sync::atomic::Ordering;
    ///
    /// let job_runner = JobRunner::new(/* ... */);
    /// let flag = job_runner.get_termination_flag();
    ///
    /// // In signal handler thread:
    /// flag.store(true, Ordering::SeqCst);
    /// ```
    pub fn get_termination_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.termination_requested)
    }

    /// Returns a clone of the kill flag for use in signal handlers.
    ///
    /// Set it when a termination signal arrives after the termination flag is already set.
    /// The runner then sends SIGKILL to the jobs it is stopping instead of waiting for
    /// `sigterm_lead_seconds`.
    pub fn get_kill_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.kill_requested)
    }

    /// Returns a clone of the wakeup primitive for use by signal-handler
    /// threads. Calling `notify()` on the returned handle wakes the runner's
    /// main loop from its idle wait, shrinking subprocess-completion latency
    /// from up to `job_completion_poll_interval` down to the time it takes
    /// the loop to call `try_wait` on each child. Intended for SIGCHLD
    /// handlers, but safe for any thread to call.
    pub fn get_wakeup_handle(&self) -> Arc<Wakeup> {
        Arc::clone(&self.wakeup)
    }

    /// Checks if termination has been requested.
    ///
    /// Returns `true` if the termination flag has been set, indicating that the
    /// JobRunner should stop accepting new jobs and gracefully terminate running ones.
    pub fn is_termination_requested(&self) -> bool {
        self.termination_requested.load(Ordering::SeqCst)
    }

    /// Requests termination programmatically.
    ///
    /// This method sets the termination flag, causing the JobRunner to initiate
    /// graceful shutdown on its next iteration. This is an alternative to setting
    /// the flag via the `Arc<AtomicBool>` returned by [`get_termination_flag()`].
    ///
    /// Typically, termination is triggered by a signal handler, but this method
    /// allows programmatic termination for testing or other use cases.
    pub fn request_termination(&self) {
        self.termination_requested.store(true, Ordering::SeqCst);
    }

    pub fn run_worker(&mut self) -> Result<WorkerResult, Box<dyn std::error::Error>> {
        use crate::client::version_check;

        let version = version_check::full_version();
        let hostname = hostname::get()
            .expect("Failed to get hostname")
            .into_string()
            .expect("Hostname is not valid UTF-8");
        // Create output directory if it doesn't exist
        if !self.output_dir.exists() {
            std::fs::create_dir_all(&self.output_dir)?;
            info!("Created output directory: {}", self.output_dir.display());
        }

        if self.workflow.enable_ro_crate == Some(true) {
            crate::client::ro_crate_utils::create_workflow_provenance_entities(
                &self.config,
                self.workflow_id,
                self.run_id,
                &self.workflow.name,
            );
        }
        crate::client::ro_crate_utils::create_software_entities(
            &self.config,
            self.workflow_id,
            self.run_id,
        );

        // Check and log server version
        let version_result = version_check::check_version(&self.config);
        let server_version = version_result
            .server_version
            .clone()
            .unwrap_or_else(|| "unknown".to_string());
        let server_api_version = version_result
            .server_api_version
            .clone()
            .unwrap_or_else(|| "unknown".to_string());
        self.server_stores_completion_metadata = version_result.server_stores_completion_metadata();
        self.server_supports_action_outcomes = version_result.server_supports_action_outcomes();
        if !self.server_stores_completion_metadata {
            warn!(
                "Server API version {} predates completion metadata; writing output mtimes and \
                 Slurm stats with separate requests workflow_id={}",
                server_api_version, self.workflow_id
            );
        }

        let exec_mode = self.execution_config.effective_mode();
        info!(
            "Starting torc job runner version={} client_api_version={} server_version={} server_api_version={} \
            workflow_id={} hostname={} output_dir={} resources={:?} rules={:?} \
            job_completion_poll_interval={}s claim_backoff_max_secs={}s max_parallel_jobs={:?} \
            end_time={:?} strict_scheduler_match={} execution_mode={:?} limit_resources={}",
            version,
            version_check::CLIENT_API_VERSION,
            server_version,
            server_api_version,
            self.workflow_id,
            hostname,
            self.output_dir.display(),
            self.resources,
            self.rules,
            self.job_completion_poll_interval,
            self.claim_backoff_max_secs,
            self.max_parallel_jobs,
            self.end_time,
            self.torc_config.client.slurm.strict_scheduler_match,
            exec_mode,
            self.execution_config.limit_resources(),
        );

        // Warn about version mismatches
        if version_result.severity.has_warning() {
            version_check::print_version_warning(&version_result);
        }

        self.start_heartbeat();

        // Check for and execute on_workflow_start and on_worker_start actions before entering main loop
        self.execute_workflow_start_actions();
        self.execute_worker_start_actions();

        loop {
            // Check first. The server already failed the running jobs of this node. If no other
            // jobs remain, the completion check below can end the loop before the runner kills them.
            if self.node_failed.load(Ordering::SeqCst) {
                error!(
                    "The server failed this compute node, stopping job runner \
                     workflow_id={} run_id={} compute_node_id={}",
                    self.workflow_id, self.run_id, self.compute_node_id
                );
                self.kill_running_jobs();
                break;
            }

            // While draining, periodically check whether the server has come
            // back so we can flush the journal and resume normal operation.
            if self.offline {
                self.maybe_try_resume();
            }

            // Skip the server-side workflow-completion check while offline; the
            // server is unreachable and we are only reaping the jobs we already
            // started.
            if !self.offline {
                match self.send_with_retries(|| {
                    Self::box_retry_error(apis::workflows_api::is_workflow_complete(
                        &self.config,
                        self.workflow_id,
                    ))
                }) {
                    Ok(response) => {
                        if response.is_canceled {
                            info!("Workflow canceled workflow_id={}", self.workflow_id);
                            self.stop_jobs(StopReason::Cancel);
                            break;
                        }
                        if response.is_complete {
                            if self.rules.compute_node_ignore_workflow_completion {
                                info!(
                                    "Workflow complete (ignoring) workflow_id={}",
                                    self.workflow_id
                                );
                            } else {
                                info!("Workflow complete workflow_id={}", self.workflow_id);
                                self.execute_workflow_complete_actions();
                                break;
                            }
                        }
                    }
                    Err(retry_err) => {
                        if self.offline_enabled {
                            // The server has been unreachable past the retry
                            // window. Rather than killing in-flight jobs, drain:
                            // finish them and journal their results.
                            self.enter_drain_mode();
                        } else {
                            error!(
                                "Failed to check workflow completion after retries: {}",
                                retry_err
                            );
                            self.stop_jobs_of_failed_runner();
                            return Err(format!(
                                "Unable to check workflow completion: {}",
                                retry_err
                            )
                            .into());
                        }
                    }
                }
            }

            let completions = match self.check_job_status() {
                Ok(count) => count,
                Err(e) => {
                    // While offline, completions are journaled locally and this
                    // should not fail on server errors. If offline-drain is
                    // enabled, switch into drain rather than killing jobs.
                    if self.offline {
                        error!(
                            "Error reaping jobs while offline (continuing to drain): {}",
                            e
                        );
                        0
                    } else if self.offline_enabled {
                        self.enter_drain_mode();
                        0
                    } else {
                        self.stop_jobs_of_failed_runner();
                        return Err(e);
                    }
                }
            };
            if completions > 0 {
                self.last_completion_time = Some(Instant::now());
            }
            if self.execution_config.limit_resources() && exec_mode == ExecutionMode::Direct {
                self.handle_oom_violations();
            }
            // While offline we never claim new jobs (claiming requires the
            // server's write lock to avoid double-allocation across nodes) and
            // we do not run workflow actions. Once everything we were already
            // running has drained, exit; the journal is reconciled later.
            if self.offline && self.running_jobs.is_empty() {
                let journal_path = self
                    .offline_journal
                    .as_ref()
                    .map(|j| j.path().display().to_string())
                    .unwrap_or_else(|| "<none>".to_string());
                info!(
                    "Offline drain complete: all running jobs finished. Exiting job runner. \
                     Results journaled to {}. Reconcile them with \
                     `torc workflows reconcile {} {}` once the server is back. \
                     workflow_id={} run_id={}",
                    journal_path, self.workflow_id, self.run_id, self.workflow_id, self.run_id
                );
                break;
            }

            let mut jobs_claimed = false;
            if !self.offline && !self.stale_run {
                self.check_and_execute_actions();

                debug!("Check for new jobs");
                if let Some(max) = self.max_parallel_jobs {
                    // Parallelism-based mode: skip if already at max parallel jobs
                    if (self.running_jobs.len() as i64) < max {
                        jobs_claimed = self.run_ready_jobs_based_on_user_parallelism();
                    } else {
                        debug!(
                            "Skipping job claim: at max parallel jobs ({}/{})",
                            self.running_jobs.len(),
                            max
                        );
                    }
                } else {
                    // Resource-based mode: skip if no CPUs available or memory nearly exhausted
                    if self.resources.num_cpus > 0 && self.resources.memory_gb >= 0.1 {
                        jobs_claimed = self.run_ready_jobs_based_on_resources();
                    } else {
                        debug!(
                            "Skipping job claim: no capacity (cpus={}, memory_gb={:.2})",
                            self.resources.num_cpus, self.resources.memory_gb
                        );
                    }
                }
            }

            if self.stale_run {
                // The workflow was reset or reinitialized; every later claim would fail the
                // same way, and running jobs' results can no longer be recorded.
                error!(
                    "run_id={} is no longer the current run or this compute node is no longer \
                     active, stopping job runner workflow_id={} compute_node_id={}",
                    self.run_id, self.workflow_id, self.compute_node_id
                );
                self.kill_running_jobs();
                // Fall through to the normal shutdown so the compute node is deactivated and
                // the resource monitor stops; the server is still reachable.
                break;
            }

            // Skip the poll-interval wait when this iteration reported one or
            // more completions. Completions free capacity and the deferred
            // unblock task may have made more jobs ready in the meantime, so
            // reacting immediately closes the idle gap between a short job
            // completing and the next job filling its slot.
            //
            // When we do wait, use the SIGCHLD-aware wakeup primitive instead
            // of a plain sleep. A subprocess that exits during the wait
            // delivers SIGCHLD to this process; the signal-handler thread
            // calls `wakeup.notify()`, and we re-enter the loop to call
            // `try_wait` on each child immediately. This eliminates the case
            // where short jobs spawned in the prior iteration finish during
            // the wait but aren't observed until the full interval elapses.
            //
            // Adaptive backoff: when neither a local completion nor a claim
            // returned work, double the wait toward `claim_backoff_max_secs`.
            // Any completion or successful claim resets the wait to the
            // configured base. This keeps a node responsive while work is
            // flowing but cuts request rate on long-running fully-loaded
            // workflows, where the runner would otherwise poll the server
            // every `job_completion_poll_interval` for hours.
            //
            // While offline-drain mode is active, hold the wait at the
            // configured base regardless of activity: the loop is only
            // reaping running children and calling `maybe_try_resume()`,
            // and stretching iterations past `drain_ping_interval_secs`
            // would delay server-recovery detection. Reset the stored
            // interval too, so an eventual transition back online starts
            // fresh rather than inheriting a stale long wait.
            let pre_sleep_progress = completions > 0 || jobs_claimed;
            let is_idle_now = self.running_jobs.is_empty();
            if self.offline {
                self.current_poll_interval = self.job_completion_poll_interval;
            }
            // When the runner has no children to reap, the configured base
            // interval (which controls completion-check cadence) is
            // irrelevant — every wake has to come from the timer, and the
            // only things we'd react to are workflow-complete, idle-exit,
            // and end_time. Use `idle_poll_interval` so closing-case
            // detection stays responsive even when the user has set a
            // long base for cost reasons. Otherwise, when progress already
            // happened this iteration, sleep the base interval rather
            // than a previously-backed-off value so we react to the next
            // change promptly.
            let wait_secs = if is_idle_now {
                idle_poll_interval(self.job_completion_poll_interval)
            } else if pre_sleep_progress {
                self.job_completion_poll_interval
            } else {
                self.current_poll_interval
            };
            // A job that is being stopped needs a check at its SIGKILL deadline, and again
            // until its process tree is gone. Neither is announced by SIGCHLD.
            let wait_secs = self
                .next_stop_check()
                .map_or(wait_secs, |next| wait_secs.min(next.as_secs_f64()));
            let notified = if completions == 0 {
                self.wakeup
                    .wait_with_timeout(Duration::from_secs_f64(wait_secs))
            } else {
                false
            };
            // SIGCHLD waking the loop early means a child likely exited
            // mid-sleep. The next `check_job_status` will reap it, so
            // treat the early wakeup as progress now to avoid spuriously
            // bumping the backoff (and logging) for one extra iteration.
            let made_progress = pre_sleep_progress || notified;
            if !self.offline {
                let next = next_poll_interval(
                    self.current_poll_interval,
                    self.job_completion_poll_interval,
                    self.claim_backoff_max_secs,
                    made_progress,
                    is_idle_now,
                );
                if (next - self.current_poll_interval).abs() > f64::EPSILON {
                    debug!(
                        "Adaptive backoff: poll interval {:.1}s -> {:.1}s (base {:.1}s, cap {:.1}s, made_progress={}, is_idle={})",
                        self.current_poll_interval,
                        next,
                        self.job_completion_poll_interval,
                        self.claim_backoff_max_secs,
                        made_progress,
                        is_idle_now
                    );
                    self.current_poll_interval = next;
                }
            }

            if self.is_termination_requested() {
                info!("Termination requested (signal received). Terminating jobs.");
                self.stop_jobs(StopReason::Shutdown);
                break;
            }

            if let Some(end_time_dt) = self.end_time {
                if exec_mode == ExecutionMode::Direct {
                    let timeout_start = self.direct_mode_timeout_start_time(end_time_dt);
                    if Utc::now() >= timeout_start {
                        info!(
                            "Direct-mode timeout window reached. Starting termination sequence \
                            workflow_id={} timeout_start={} end_time={} sigterm_lead_seconds={} \
                            sigkill_headroom_seconds={}",
                            self.workflow_id,
                            timeout_start,
                            end_time_dt,
                            self.execution_config.sigterm_lead_seconds(),
                            self.execution_config.sigkill_headroom_seconds()
                        );
                        self.stop_jobs(StopReason::Timeout);
                        break;
                    }
                } else if Utc::now() >= end_time_dt {
                    info!(
                        "End time reached. Terminating jobs and stopping job runner \
                        workflow_id={} end_time={}",
                        self.workflow_id, end_time_dt
                    );
                    self.stop_jobs(StopReason::Timeout);
                    break;
                }
            }

            // Check if we should exit due to no new jobs being claimed for too long
            if self.rules.compute_node_wait_for_new_jobs_seconds > 0 && self.running_jobs.is_empty()
            {
                // Initialize the time if this is the first check
                if self.last_job_claimed_time.is_none() {
                    self.last_job_claimed_time = Some(Instant::now());
                }

                // Use monotonic Instant to avoid issues with wall clock time going backwards
                // (e.g., due to NTP synchronization), which could cause spurious idle timeouts
                let idle_seconds = self
                    .last_job_claimed_time
                    .map(|last_time| last_time.elapsed().as_secs())
                    .unwrap_or(0);

                if idle_seconds >= self.rules.compute_node_wait_for_new_jobs_seconds {
                    // A persistent runner outlives the idle limit while jobs with its
                    // label remain; once none do, it exits like any other runner.
                    if self.persistent && self.has_unfinished_jobs_for_labels() {
                        self.last_job_claimed_time = Some(Instant::now());
                        continue;
                    }
                    // Before exiting, check for actions we could still execute.
                    // Actions like schedule_nodes might add more compute capacity.
                    // A triggered action is ready to run now, so wait for it. An
                    // untriggered one is gated on job completions; only a local
                    // completion can advance it from this node, so wait only
                    // briefly after one -- otherwise it is gated on work
                    // happening elsewhere and waiting burns the allocation.
                    let seconds_since_completion = self
                        .last_completion_time
                        .map(|t| t.elapsed().as_secs())
                        .unwrap_or(u64::MAX);
                    let hold_for_action = match self.pending_action_state() {
                        PendingActionState::Triggered => {
                            info!(
                                "Idle for {} seconds but a triggered action is waiting to be executed, continuing to wait",
                                idle_seconds
                            );
                            true
                        }
                        PendingActionState::UntriggeredOnly
                            if seconds_since_completion < ACTION_TRIGGER_GRACE_SECONDS =>
                        {
                            info!(
                                "Idle for {} seconds but a job completed {} seconds ago and an untriggered action may \
                                still be triggered by it, continuing to wait (grace: {} seconds)",
                                idle_seconds,
                                seconds_since_completion,
                                ACTION_TRIGGER_GRACE_SECONDS
                            );
                            true
                        }
                        PendingActionState::UntriggeredOnly | PendingActionState::None => false,
                    };
                    if !hold_for_action {
                        info!(
                            "No jobs claimed for {} seconds (limit: {} seconds). Exiting job runner.",
                            idle_seconds, self.rules.compute_node_wait_for_new_jobs_seconds
                        );
                        break;
                    }
                }
            }
        }

        // Worker-complete actions run on the server; skip them when offline, when this
        // runner's run is stale, or when the server failed this node.
        if !self.offline && !self.stale_run && !self.node_failed.load(Ordering::SeqCst) {
            self.execute_worker_complete_actions();
        }

        // Shutdown resource monitor if enabled. Capture the plot request before shutdown
        // consumes the monitor.
        let plot_request = self
            .resource_monitor
            .as_ref()
            .filter(|m| m.generate_plots())
            .and_then(|m| m.timeseries_db_path().map(Path::to_path_buf));
        let system_metrics_summary = if let Some(monitor) = self.resource_monitor.take() {
            info!("Shutting down resource monitor");
            monitor.shutdown()
        } else {
            None
        };

        if let Some(db_path) = plot_request {
            self.generate_resource_plots(&db_path);
        }

        // Deactivate compute node and set duration. Skip when offline: the
        // server is unreachable, so the node stays active until someone
        // fails it.
        let node_failed = self.node_failed.load(Ordering::SeqCst);
        if self.offline {
            warn!(
                "Exiting in offline-drain mode; skipping compute node deactivation \
                 workflow_id={} run_id={} compute_node_id={}",
                self.workflow_id, self.run_id, self.compute_node_id
            );
        } else {
            // A heartbeat after the deactivation would report the node as failed by the server.
            self.heartbeat = None;
            self.deactivate_compute_node(system_metrics_summary);
        }

        info!(
            "Job runner completed workflow_id={} run_id={} compute_node_id={} had_failures={} had_terminations={}",
            self.workflow_id,
            self.run_id,
            self.compute_node_id,
            self.had_failures,
            self.had_terminations
        );
        if node_failed {
            return Err(format!(
                "compute_node_id={} of workflow_id={} was failed by the server",
                self.compute_node_id, self.workflow_id
            )
            .into());
        }
        if self.stale_run {
            return Err(format!(
                "run_id={} is no longer the current run of workflow_id={}",
                self.run_id, self.workflow_id
            )
            .into());
        }
        Ok(WorkerResult {
            had_failures: self.had_failures,
            had_terminations: self.had_terminations,
        })
    }

    /// Start the heartbeat thread when `client.run.heartbeat_interval_secs` is above 0.
    fn start_heartbeat(&mut self) {
        let interval_secs = self.torc_config.client.run.heartbeat_interval_secs;
        if interval_secs == 0 {
            return;
        }
        let config = self.config.clone();
        let (workflow_id, run_id, node_id) = (self.workflow_id, self.run_id, self.compute_node_id);
        let node_failed = self.node_failed.clone();
        let wakeup = Arc::clone(&self.wakeup);
        let mut failing = false;
        self.heartbeat = Some(HeartbeatService::start(
            Duration::from_secs(interval_secs),
            move || match apis::compute_nodes_api::heartbeat_compute_node(&config, node_id) {
                Ok(node) => {
                    failing = false;
                    if node.is_active == Some(false) && !node_failed.swap(true, Ordering::SeqCst) {
                        warn!(
                            "The server failed this compute node workflow_id={} run_id={} \
                             compute_node_id={}; stopping",
                            workflow_id, run_id, node_id
                        );
                        wakeup.notify();
                    }
                }
                Err(e) => {
                    let level = if failing {
                        log::Level::Debug
                    } else {
                        log::Level::Warn
                    };
                    failing = true;
                    log::log!(
                        level,
                        "Heartbeat failed workflow_id={} compute_node_id={}: {}",
                        workflow_id,
                        node_id,
                        e
                    );
                }
            },
        ));
    }

    /// Kill all running jobs without making any API calls.
    ///
    /// Used when the server is unreachable or this runner's run is stale.
    /// Jobs are left in their current server-side status. For a stale run the
    /// reset that bumped run_id owns those rows (a full reset already set them
    /// uninitialized). Any other job left "running" stays running until
    /// `POST /compute_nodes/{id}/fail` fails it or orphan cleanup
    /// (`torc recover`, `torc workflows sync-status`) runs.
    ///
    /// In direct mode, waits up to [`STOP_EXIT_WAIT`] for the process trees of the jobs to
    /// be gone, so the runner does not leave processes behind.
    fn kill_running_jobs(&mut self) {
        if self.running_jobs.is_empty() {
            return;
        }
        error!(
            "Killing {} running job(s) workflow_id={}",
            self.running_jobs.len(),
            self.workflow_id
        );
        let mut processes = ProcessTable::default();
        for async_job in self.running_jobs.values_mut() {
            async_job.request_stop_with(
                StopReason::Shutdown,
                "SIGKILL",
                Some(Duration::ZERO),
                &mut processes,
            );
        }
        if self.execution_config.effective_mode() != ExecutionMode::Direct {
            return;
        }
        loop {
            let mut processes = ProcessTable::default();
            for (job_id, async_job) in self.running_jobs.iter_mut() {
                if let Err(e) = async_job.check_status_with(&mut processes) {
                    warn!(
                        "Failed to check killed job workflow_id={} job_id={}: {}",
                        self.workflow_id, job_id, e
                    );
                }
            }
            if !self.wait_for_stopping_jobs() {
                break;
            }
        }
    }

    /// Transition into offline-drain mode: stop claiming new jobs, let running
    /// jobs finish, and journal their completions locally. Idempotent — calling
    /// it again while already draining is a no-op.
    fn enter_drain_mode(&mut self) {
        if self.offline {
            return;
        }
        self.offline = true;
        if let Some(heartbeat) = &self.heartbeat {
            heartbeat.set_paused(true);
        }
        // Wait a full ping interval before the first resume attempt.
        self.last_drain_ping = Some(Instant::now());

        match OfflineJournal::open_or_create(
            &self.output_dir,
            self.workflow_id,
            self.run_id,
            &self.unique_label,
        ) {
            Ok(journal) => {
                warn!(
                    "Server unreachable past the retry window: entering offline-drain mode. \
                     Running jobs will finish and their results will be journaled to {}. \
                     workflow_id={} run_id={} running_jobs={}",
                    journal.path().display(),
                    self.workflow_id,
                    self.run_id,
                    self.running_jobs.len()
                );
                self.offline_journal = Some(journal);
            }
            Err(e) => {
                error!(
                    "Failed to open offline journal: {}. Draining without a journal; \
                     completions during the outage will not be recorded and affected jobs \
                     will need to be retried manually. workflow_id={}",
                    e, self.workflow_id
                );
            }
        }
    }

    /// While draining, ping the server at most once per `drain_ping_interval`.
    /// If it responds and the journal flushes cleanly, leave drain mode and
    /// resume normal operation.
    fn maybe_try_resume(&mut self) {
        let due = self
            .last_drain_ping
            .map(|t| t.elapsed() >= self.drain_ping_interval)
            .unwrap_or(true);
        if !due {
            return;
        }
        self.last_drain_ping = Some(Instant::now());

        if !(self.server_reachable_probe)(&self.config) {
            debug!(
                "Offline-drain: server still unreachable workflow_id={}",
                self.workflow_id
            );
            return;
        }

        info!(
            "Offline-drain: server is reachable again. Flushing journal and resuming workflow_id={}",
            self.workflow_id
        );
        match self.flush_offline_journal() {
            Ok(count) => {
                info!(
                    "Flushed {} journaled completion(s); resuming online operation workflow_id={}",
                    count, self.workflow_id
                );
                self.offline = false;
                if let Some(heartbeat) = &self.heartbeat {
                    heartbeat.set_paused(false);
                }
                self.offline_journal = None;
            }
            Err(e) => {
                warn!(
                    "Failed to flush offline journal on resume; staying in drain mode: {}",
                    e
                );
            }
        }
    }

    /// Upload journaled completions to the server, then clear the journal.
    /// Returns the number of completions flushed. Completions are already
    /// finalized locally (removed from `running_jobs`); this only brings the
    /// server's view up to date so dependent jobs can unblock.
    ///
    /// Sent in bounded chunks so a node that drained many jobs does not produce
    /// an oversized request. Each accepted chunk is recorded server-side, so if
    /// a later chunk fails we leave the journal intact and stay offline; the
    /// next resume attempt re-sends everything, and already-recorded jobs are
    /// harmlessly rejected as duplicates by the server's run_id validation.
    fn flush_offline_journal(&self) -> Result<usize, Box<dyn std::error::Error>> {
        let journal = match &self.offline_journal {
            Some(j) => j,
            None => return Ok(0),
        };
        let entries = journal
            .read_all()
            .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
        if entries.is_empty() {
            return Ok(0);
        }
        let count = entries.len();
        // Use the server's current run, not the cached `self.run_id`: after a reset while
        // offline, a stale completion must not be mistaken for an already-delivered one.
        let current_run_id = self
            .send_with_retries(|| {
                Self::box_retry_error(apis::workflows_api::get_workflow(
                    &self.config,
                    self.workflow_id,
                ))
            })?
            .run_id
            .unwrap_or(0);
        let mut metadata_failures = 0usize;
        for chunk in entries.chunks(FLUSH_BATCH_SIZE) {
            let mut completions = chunk.to_vec();
            if self.server_stores_completion_metadata {
                // The server writes the journaled output stats and creates the RO-Crate
                // entities with each completion. Add stats for outputs the runner could not
                // check while offline.
                metadata_failures += crate::client::commands::reconcile::add_missing_output_stats(
                    &self.config,
                    self.workflow_id,
                    &mut completions,
                    current_run_id,
                    None,
                    self.workflow.enable_ro_crate == Some(true),
                );
            }
            let request = BatchCompleteJobsRequest { completions };
            let response = self.send_with_retries(|| {
                Self::box_retry_error(apis::workflows_api::batch_complete_jobs(
                    &self.config,
                    self.workflow_id,
                    request.clone(),
                ))
            })?;
            for err in &response.errors {
                warn!(
                    "Resume flush: server rejected completion workflow_id={} job_id={} message={}",
                    self.workflow_id, err.job_id, err.message
                );
            }
            metadata_failures += crate::client::commands::reconcile::restore_after_replay(
                &self.config,
                self.workflow_id,
                chunk,
                &response.completed,
                current_run_id,
                None,
                self.server_stores_completion_metadata,
            );
        }
        if metadata_failures > 0 {
            // Keep the journal: `torc workflows reconcile` retries metadata restoration for
            // completions the server already accepted.
            warn!(
                "Resume flush: could not restore output metadata for {} job(s); keeping the \
                 offline journal {} so `torc workflows reconcile` can retry. workflow_id={}",
                metadata_failures,
                journal.path().display(),
                self.workflow_id
            );
            return Ok(count);
        }
        journal
            .clear()
            .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
        Ok(count)
    }

    /// Offline variant of completion handling: journal each completion (no
    /// server call, no failure-handler recovery) and finalize local state.
    fn journal_completions_offline(
        &mut self,
        completions: Vec<(i64, ResultModel)>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        for (job_id, result) in completions {
            // Take sacct stats and output mtimes so they are journaled with the completion
            // and applied by the server when the journal is replayed.
            let (slurm_stats, output_files) = self
                .running_jobs
                .get_mut(&job_id)
                .map(|j| (j.take_slurm_stats(), j.output_files.take()))
                .unwrap_or_default();
            let mut final_result = result;
            if let Some(ref stats) = slurm_stats {
                backfill_sacct_into_result(&mut final_result, stats);
            }

            match final_result.status {
                JobStatus::Failed | JobStatus::PendingFailed => self.had_failures = true,
                JobStatus::Terminated => self.had_terminations = true,
                _ => {}
            }

            let entry = JobCompletionEntry {
                job_id,
                status: final_result.status,
                run_id: final_result.run_id,
                result: final_result,
                output_files,
                slurm_stats,
            };
            self.journal_entry(&entry);
        }
        Ok(())
    }

    /// Append one completion to the journal and finalize its local state
    /// (release resources, clean up stdio on success, drop from `running_jobs`).
    /// Mirrors the success path of `report_completions_batch` minus server calls.
    fn journal_entry(&mut self, entry: &JobCompletionEntry) {
        let job_id = entry.job_id;
        if let Some(journal) = &self.offline_journal {
            match journal.append(entry) {
                Ok(()) => info!(
                    "Journaled completion (offline) workflow_id={} job_id={} run_id={} status={}",
                    self.workflow_id, job_id, entry.run_id, entry.status
                ),
                Err(e) => error!(
                    "Failed to journal completion workflow_id={} job_id={}: {}",
                    self.workflow_id, job_id, e
                ),
            }
        } else {
            error!(
                "No offline journal available; completion not recorded workflow_id={} job_id={}",
                self.workflow_id, job_id
            );
        }

        if let Some(job_rr) = self.job_resources.get(&job_id).cloned() {
            self.increment_node_resources(job_id, &job_rr);
            self.increment_resources(&job_rr);
        }
        self.last_job_claimed_time = Some(Instant::now());

        if entry.result.return_code == 0
            && let Some(cmd) = self.running_jobs.get(&job_id)
        {
            let job_name = &cmd.job.name;
            if self.execution_config.delete_stdio_on_success(job_name) {
                Self::cleanup_stdio_files(cmd);
            }
        }

        self.running_jobs.remove(&job_id);
        self.job_resources.remove(&job_id);
        self.release_gpu_devices(job_id);
    }

    /// Generate HTML resource plots from the time-series metrics DB produced by the
    /// resource monitor. No-op (with a warning) when the binary was not built with the
    /// `plot_resources` feature.
    fn generate_resource_plots(&self, db_path: &Path) {
        #[cfg(feature = "plot_resources")]
        {
            let output_dir = db_path.parent().unwrap_or(&self.output_dir).to_path_buf();
            // Derive the plot filename prefix from the DB stem so aggregate plots
            // (system_timeline, summary, cpu_all_jobs, etc.) from different
            // workflow runs / compute-node allocations don't overwrite each other
            // when they share an output directory. The DB is named
            // `resource_metrics_<unique_label>.db`; the unique_label already
            // disambiguates by workflow + host + run (or slurm job + pid).
            let prefix = db_path
                .file_stem()
                .and_then(|s| s.to_str())
                .and_then(|s| s.strip_prefix("resource_metrics_"))
                .unwrap_or("")
                .to_string();
            let args = crate::plot_resources_cmd::Args {
                db_paths: vec![db_path.to_path_buf()],
                output_dir,
                job_ids: Vec::new(),
                prefix,
                format: "html".to_string(),
            };
            info!(
                "Generating resource plots from {} workflow_id={}",
                db_path.display(),
                self.workflow_id
            );
            if let Err(e) = crate::plot_resources_cmd::run(&args) {
                error!("Failed to generate resource plots: {}", e);
            }
        }
        #[cfg(not(feature = "plot_resources"))]
        {
            let _ = db_path;
            warn!(
                "resource_monitor.generate_plots=true but this binary was built without the \
                 'plot_resources' feature; skipping plot generation"
            );
        }
    }

    /// Deactivate the compute node and set its duration.
    fn deactivate_compute_node(&self, system_metrics_summary: Option<SystemMetricsSummary>) {
        let duration_seconds = self.start_instant.elapsed().as_secs_f64();
        info!(
            "Compute node deactivated workflow_id={} run_id={} compute_node_id={} duration_s={:.1}",
            self.workflow_id, self.run_id, self.compute_node_id, duration_seconds
        );

        // Fetch the existing compute node first to preserve all fields
        let mut update_model =
            match apis::compute_nodes_api::get_compute_node(&self.config, self.compute_node_id) {
                Ok(node) => node,
                Err(e) => {
                    error!(
                        "Failed to fetch compute node {} for deactivation: {}",
                        self.compute_node_id, e
                    );
                    return;
                }
            };

        // Only update the fields we need to change
        update_model.is_active = Some(false);
        update_model.duration_seconds = Some(duration_seconds);
        if let Some(summary) = system_metrics_summary {
            update_model.sample_count = Some(summary.sample_count);
            update_model.peak_cpu_percent = Some(summary.peak_cpu_percent);
            update_model.avg_cpu_percent = Some(summary.avg_cpu_percent);
            update_model.peak_memory_bytes = Some(summary.peak_memory_bytes as i64);
            update_model.avg_memory_bytes = Some(summary.avg_memory_bytes as i64);
        }

        if let Err(e) = apis::compute_nodes_api::update_compute_node(
            &self.config,
            self.compute_node_id,
            update_model,
        ) {
            error!(
                "Failed to deactivate compute node {}: {}",
                self.compute_node_id, e
            );
        }
    }

    /// Stop the jobs of a runner that cannot go on because the server is unreachable.
    ///
    /// The results cannot be recorded, so the jobs are killed. A runner that is shutting
    /// down on a signal still gives them the grace period first: the user asked for a
    /// shutdown, and the unreachable server is no reason to skip the cleanup of the jobs.
    /// Slurm mode keeps the kill, as `srun` handles the termination timeline there.
    fn stop_jobs_of_failed_runner(&mut self) {
        if self.is_termination_requested()
            && self.execution_config.effective_mode() == ExecutionMode::Direct
        {
            self.stop_jobs(StopReason::Shutdown);
        } else {
            self.kill_running_jobs();
        }
    }

    /// Returns when direct-mode timeout handling should start for a given end time.
    ///
    /// The runner begins graceful termination at:
    /// `end_time - sigkill_headroom_seconds - sigterm_lead_seconds`
    ///
    /// This allows `stop_jobs()` to send the configured termination signal first,
    /// then wait `sigterm_lead_seconds`, and finally send SIGKILL at the configured
    /// `sigkill_headroom_seconds` boundary.
    fn direct_mode_timeout_start_time(&self, end_time: DateTime<Utc>) -> DateTime<Utc> {
        let total_lead = self.execution_config.sigkill_headroom_seconds()
            + self.execution_config.sigterm_lead_seconds();
        end_time - chrono::Duration::seconds(total_lead)
    }

    /// The signal to stop a job with, and how long to wait before SIGKILL (`None`: never).
    ///
    /// In direct mode the runner manages the termination timeline itself: it sends the
    /// configured termination signal (default SIGTERM) and then SIGKILL after
    /// `sigterm_lead_seconds` (default 30). A job over its memory limit gets no grace
    /// period. In Slurm mode the signal goes to the `srun` wrapper and srun handles the
    /// termination timeline.
    fn stop_signal_and_grace(&self, reason: StopReason) -> (String, Option<Duration>) {
        let kill_now = ("SIGKILL".to_string(), Some(Duration::ZERO));
        if self.execution_config.effective_mode() == ExecutionMode::Direct {
            if reason == StopReason::Oom {
                return kill_now;
            }
            let lead_seconds = self.execution_config.sigterm_lead_seconds().max(0) as u64;
            (
                self.execution_config.termination_signal().to_string(),
                Some(Duration::from_secs(lead_seconds)),
            )
        } else if reason == StopReason::Cancel {
            kill_now
        } else {
            ("SIGTERM".to_string(), None)
        }
    }

    /// Stops all running jobs and reports results to the server.
    ///
    /// 1. **Signal Phase**: Request the stop of every running job, see
    ///    [`Self::stop_signal_and_grace`].
    ///
    /// 2. **Wait Phase**: Wait until the process tree of every job is gone. A second
    ///    termination signal to the runner ends the grace period and sends SIGKILL.
    ///
    /// 3. **Completion Phase**: Report results to the server, see [`apply_stop_result`].
    ///    Results include execution time and resource metrics (if monitoring is enabled)
    ///
    /// A job whose processes survive SIGKILL for [`STOP_EXIT_WAIT`] is given up: it is not
    /// reported and stays `running` on the server.
    ///
    /// Called by `run_worker()` when:
    /// - The workflow was canceled
    /// - The termination flag is set (typically by a signal handler)
    /// - The compute node's end time is reached
    fn stop_jobs(&mut self, reason: StopReason) {
        if self.running_jobs.is_empty() {
            debug!("No running jobs to stop");
            return;
        }

        info!(
            "Jobs stopping workflow_id={} count={} reason={:?}",
            self.workflow_id,
            self.running_jobs.len(),
            reason
        );
        let (signal, grace) = self.stop_signal_and_grace(reason);
        // One process table for all jobs: listing the processes once per job would delay
        // the signal to the last job by the time it takes to list them for all the others.
        let mut processes = ProcessTable::default();
        for async_job in self.running_jobs.values_mut() {
            async_job.request_stop_with(reason, &signal, grace, &mut processes);
        }

        let mut kill_sent = false;
        loop {
            if !kill_sent && self.kill_requested.load(Ordering::SeqCst) {
                info!(
                    "Second termination signal received. Killing jobs workflow_id={}",
                    self.workflow_id
                );
                let mut processes = ProcessTable::default();
                for async_job in self.running_jobs.values_mut() {
                    async_job.request_stop_with(
                        reason,
                        "SIGKILL",
                        Some(Duration::ZERO),
                        &mut processes,
                    );
                }
                kill_sent = true;
            }
            // Reports each job once its process tree is gone.
            if let Err(e) = self.check_job_status() {
                error!(
                    "Failed to record stopped job completions workflow_id={}: {}",
                    self.workflow_id, e
                );
            }
            if !self.wait_for_stopping_jobs() {
                break;
            }
        }
    }

    /// Time until a job that is being stopped needs its next check, see
    /// [`AsyncCliCommand::next_stop_check`].
    fn next_stop_check(&self) -> Option<Duration> {
        self.running_jobs
            .values()
            .filter_map(AsyncCliCommand::next_stop_check)
            .min()
    }

    /// Wait until a job that is being stopped needs its next check. Returns false when
    /// there is no job left to wait for: all are gone, or the processes of the rest
    /// survived SIGKILL for [`STOP_EXIT_WAIT`].
    fn wait_for_stopping_jobs(&self) -> bool {
        let running: Vec<&AsyncCliCommand> = self
            .running_jobs
            .values()
            .filter(|async_job| async_job.is_running)
            .collect();
        if running.is_empty() {
            return false;
        }
        if running.iter().all(|async_job| {
            async_job
                .killed_for()
                .is_some_and(|killed_for| killed_for >= STOP_EXIT_WAIT)
        }) {
            warn!(
                "Giving up on {} job(s) whose processes are still running {}s after SIGKILL \
                 workflow_id={}",
                running.len(),
                STOP_EXIT_WAIT.as_secs(),
                self.workflow_id
            );
            return false;
        }
        let wait = self
            .next_stop_check()
            .map_or(STOP_EXIT_POLL, |next| next.min(STOP_EXIT_POLL));
        self.wakeup.wait_with_timeout(wait);
        true
    }

    /// Check the status of running jobs and remove completed ones.
    /// Detect locally-completed jobs and report them to the server.
    ///
    /// Returns the number of completions handled this iteration. Callers use
    /// this to decide whether the runner should re-enter the main loop
    /// immediately rather than sleeping.
    fn check_job_status(&mut self) -> Result<usize, Box<dyn std::error::Error>> {
        let mut job_results = Vec::new();
        // Listed only if a job needs it: one whose shell exited while its tree is alive.
        let mut processes = ProcessTable::default();

        // First pass: check status and collect completed jobs
        for (job_id, async_job) in self.running_jobs.iter_mut() {
            match async_job.check_status_with(&mut processes) {
                Ok(()) => {
                    if async_job.is_complete {
                        let attempt_id = async_job.job.attempt_id.unwrap_or(1);
                        let mut result = async_job.get_result(
                            self.run_id,
                            attempt_id,
                            self.compute_node_id,
                            self.resource_monitor.as_ref(),
                        );
                        apply_stop_result(&self.execution_config, async_job, &mut result);

                        // Extract output_file_ids for validation
                        let output_file_ids = async_job.job.output_file_ids.clone();

                        job_results.push((*job_id, result, output_file_ids));
                    }
                }
                Err(e) => {
                    error!("Error checking status for job {}: {}", job_id, e);
                }
            }
        }

        let completion_count = job_results.len();

        // Second pass: validate output files, then report all completions in one batch.
        let mut to_report = Vec::with_capacity(completion_count);
        for (job_id, mut result, output_file_ids) in job_results {
            if result.return_code == 0 {
                match self.validate_output_files(job_id, &output_file_ids) {
                    Ok(stats) if !stats.is_empty() => {
                        if let Some(cmd) = self.running_jobs.get_mut(&job_id) {
                            cmd.output_files = Some(stats);
                        }
                    }
                    Ok(_) => {}
                    Err(e) => {
                        error!("Output file validation failed for job {}: {}", job_id, e);
                        result.return_code = 1;
                        result.status = JobStatus::Failed;
                    }
                }
            }
            // Log after validation so the line carries the status Torc actually
            // records, not the raw process exit, and before the batch report so
            // it is emitted even if the server rejects the completion.
            info!(
                "Job completed workflow_id={} job_id={} run_id={} attempt_id={} return_code={} status={} exec_time_s={:.3}",
                self.workflow_id,
                job_id,
                self.run_id,
                result.attempt_id.unwrap_or(1),
                result.return_code,
                result.status,
                result.exec_time_minutes * 60.0
            );
            to_report.push((job_id, result));
        }
        self.handle_completions_batch(to_report)?;
        Ok(completion_count)
    }

    /// Handle OOM violations detected by the resource monitor.
    ///
    /// When running in direct mode with `limit_resources: true`, the resource monitor
    /// tracks memory usage for each job. If a job exceeds its configured memory limit,
    /// an OOM violation is sent. This method:
    ///
    /// 1. Polls for OOM violations from the resource monitor
    /// 2. Immediately SIGKILLs the process tree of the violating job (no grace period for OOM)
    ///
    /// `check_job_status()` reports the job as failed with the configured `oom_exit_code`
    /// once its process tree is gone.
    fn handle_oom_violations(&mut self) {
        let violations = match &self.resource_monitor {
            Some(monitor) => monitor.recv_oom_violations(),
            None => return,
        };

        let (signal, grace) = self.stop_signal_and_grace(StopReason::Oom);
        let mut processes = ProcessTable::default();
        for violation in &violations {
            warn!(
                "OOM violation detected: workflow_id={} job_id={} pid={} memory={:.2}GB limit={:.2}GB",
                self.workflow_id,
                violation.job_id,
                violation.pid,
                violation.memory_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
                violation.limit_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
            );

            if let Some(async_job) = self.running_jobs.get_mut(&violation.job_id) {
                // Check if still running - job may have exited between OOM detection and now
                if !async_job.is_running {
                    debug!(
                        "OOM job already exited workflow_id={} job_id={}",
                        self.workflow_id, violation.job_id
                    );
                    continue;
                }
                warn!(
                    "Killing OOM job workflow_id={} job_id={}",
                    self.workflow_id, violation.job_id
                );
                async_job.request_stop_with(StopReason::Oom, &signal, grace, &mut processes);
            }
        }
    }

    /// Validate that all expected output files exist and return their mtimes, plus size and
    /// SHA-256 when the workflow has `enable_ro_crate`. The stats are sent with the completion
    /// entry; the server records them, and creates the RO-Crate entities, only if it accepts
    /// the completion.
    fn validate_output_files(
        &mut self,
        job_id: i64,
        output_file_ids: &Option<Vec<i64>>,
    ) -> Result<Vec<OutputFileStat>, String> {
        // Get output file IDs
        let output_file_ids = match output_file_ids {
            Some(ids) if !ids.is_empty() => ids,
            _ => return Ok(Vec::new()), // No output files to validate
        };

        debug!(
            "Validating {} output files for job {}",
            output_file_ids.len(),
            job_id
        );

        let mut missing_files = Vec::new();
        let mut observed = Vec::new();
        let ro_crate = self.workflow.enable_ro_crate == Some(true);

        // Fetch file models and check existence
        for file_id in output_file_ids {
            // Offline: the server is unreachable, so only files whose model is already cached
            // can be checked. Fetching would wait out the full retry window and then fail a
            // job that succeeded.
            if self.offline && !self.file_model_cache.contains_key(file_id) {
                warn!(
                    "Offline: skipping existence check for output file_id={} of job_id={} \
                     (file model not cached)",
                    file_id, job_id
                );
                continue;
            }
            let file_model = match self.get_file_model_cached(*file_id) {
                Ok(file) => file,
                Err(e) => {
                    return Err(format!(
                        "Failed to fetch file model for file_id {}: {}",
                        file_id, e
                    ));
                }
            };

            let file_path = Path::new(&file_model.path);

            // Check if file exists
            match fs::metadata(file_path) {
                Ok(metadata) => {
                    // File exists - get its modification time
                    match metadata.modified() {
                        Ok(modified) => {
                            let st_mtime = modified
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_secs_f64())
                                .unwrap_or(0.0);

                            debug!(
                                "Output file '{}' exists with mtime {}",
                                file_model.path, st_mtime
                            );
                            observed.push(output_file_stat(
                                *file_id,
                                st_mtime,
                                &metadata,
                                &file_model.path,
                                ro_crate,
                            ));
                        }
                        Err(e) => {
                            error!(
                                "Could not get modification time for file '{}': {}. Using current time.",
                                file_model.path, e
                            );
                            // Use current time as fallback
                            let st_mtime = Utc::now().timestamp() as f64;
                            observed.push(output_file_stat(
                                *file_id,
                                st_mtime,
                                &metadata,
                                &file_model.path,
                                ro_crate,
                            ));
                        }
                    }
                }
                Err(_) => {
                    // File does not exist
                    missing_files.push(file_model.path.clone());
                }
            }
        }

        // If any files are missing, return error
        if !missing_files.is_empty() {
            return Err(format!(
                "job_id={} completed successfully but expected output files are missing: {}",
                job_id,
                missing_files.join(", ")
            ));
        }

        info!(
            "Successfully validated {} output files for job {}",
            output_file_ids.len(),
            job_id
        );

        Ok(observed)
    }

    /// Write an accepted completion's output mtimes and Slurm stats with separate requests,
    /// for servers that ignore those fields in the completion entry. Failures are logged,
    /// not fatal: the completion itself is already recorded.
    fn store_completion_metadata_separately(
        &mut self,
        job_id: i64,
        output_files: &[OutputFileStat],
        slurm_stats: Option<SlurmStatsModel>,
    ) {
        for stat in output_files {
            let mut file_model = match self.get_file_model_cached(stat.file_id) {
                Ok(file) => file,
                Err(e) => {
                    error!(
                        "Failed to fetch file model for file_id={}: {}",
                        stat.file_id, e
                    );
                    continue;
                }
            };
            file_model.st_mtime = Some(stat.st_mtime);
            file_model.size = stat.size;
            file_model.sha256 = stat.sha256.clone();
            match self.send_with_retries(|| {
                Self::box_retry_error(apis::files_api::update_file(
                    &self.config,
                    stat.file_id,
                    file_model.clone(),
                ))
            }) {
                Ok(_) => self.cache_file_model(stat.file_id, file_model),
                Err(e) => error!(
                    "Failed to update st_mtime for file_id={}: {}",
                    stat.file_id, e
                ),
            }
        }
        if let Some(stats) = slurm_stats
            && let Err(e) = apis::slurm_stats_api::create_slurm_stats(&self.config, stats)
        {
            warn!(
                "Failed to store slurm_stats workflow_id={} job_id={}: {}",
                self.workflow_id, job_id, e
            );
        }
    }

    /// Mirror the output stats the server accepted into the file model cache. A current
    /// server created the RO-Crate entities in the completion transaction; for an older
    /// server, create them here.
    fn apply_accepted_output_files(&mut self, job_id: i64, output_files: &[OutputFileStat]) {
        let mut updated_file_models = Vec::with_capacity(output_files.len());
        for stat in output_files {
            if let Some(file_model) = self.file_model_cache.get_mut(&stat.file_id) {
                file_model.st_mtime = Some(stat.st_mtime);
                file_model.size = stat.size;
                file_model.sha256 = stat.sha256.clone();
                updated_file_models.push(file_model.clone());
            }
        }
        if !self.server_stores_completion_metadata {
            self.create_ro_crate_entities_for_output_files(job_id, &updated_file_models);
        }
    }

    /// Create RO-Crate entities for output files if `enable_ro_crate` is enabled on the
    /// workflow. Only for servers older than HTTP API 1.1.0, which do not create them.
    ///
    /// Creates both File entities with provenance and a CreateAction entity for the job.
    /// This is a non-blocking operation - warnings are logged but errors don't fail the job.
    fn create_ro_crate_entities_for_output_files(
        &mut self,
        job_id: i64,
        output_files: &[FileModel],
    ) {
        // Check if RO-Crate is enabled
        if self.workflow.enable_ro_crate != Some(true) {
            return;
        }

        if output_files.is_empty() {
            return;
        }

        debug!(
            "Creating RO-Crate entities for {} output files from job {}",
            output_files.len(),
            job_id
        );

        // Fetch the job model to get job name for CreateAction
        let job = match self.send_with_retries(|| {
            Self::box_retry_error(apis::jobs_api::get_job(&self.config, job_id))
        }) {
            Ok(job) => job,
            Err(e) => {
                warn!(
                    "Could not fetch job {} for RO-Crate creation: {}",
                    job_id, e
                );
                return;
            }
        };

        let attempt_id = job.attempt_id.unwrap_or(1);

        let mut input_file_paths = Vec::new();
        if let Some(input_file_ids) = job.input_file_ids.clone() {
            input_file_paths.reserve(input_file_ids.len());
            for file_id in input_file_ids {
                match self.get_file_model_cached(file_id) {
                    Ok(file) => input_file_paths.push(file.path),
                    Err(e) => {
                        warn!(
                            "Could not fetch input file {} for RO-Crate creation on job {}: {}",
                            file_id, job_id, e
                        );
                    }
                }
            }
        }

        // Collect output file paths for the CreateAction
        let output_file_paths: Vec<String> = output_files.iter().map(|f| f.path.clone()).collect();

        // Create CreateAction entity for the job
        crate::client::ro_crate_utils::create_create_action_entity(
            &self.config,
            self.workflow_id,
            self.run_id,
            &job,
            attempt_id,
            &input_file_paths,
            &output_file_paths,
        );

        // Create File entities for each output file with provenance
        for file in output_files {
            // Reuse the size and hash computed when the outputs were validated.
            crate::client::ro_crate_utils::create_ro_crate_entity_for_output_file(
                &self.config,
                self.workflow_id,
                self.run_id,
                file,
                file.size.and_then(|s| u64::try_from(s).ok()),
                file.sha256.clone(),
                job_id,
                attempt_id,
                &input_file_paths,
            );
        }
    }

    /// Prepare and report a list of (job_id, result) completions in one batched
    /// server call. Each completion is run through the local-side preparation
    /// pipeline (recovery, status determination, side-effect flags); the
    /// surviving entries (those not retried locally) are then sent in a single
    /// `batch_complete_jobs` request.
    fn handle_completions_batch(
        &mut self,
        completions: Vec<(i64, ResultModel)>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        // While draining, the server is unreachable: journal completions locally
        // instead of running the server-backed recovery + report pipeline.
        if self.offline {
            return self.journal_completions_offline(completions);
        }
        let prepared: Vec<PreparedCompletion> = completions
            .into_iter()
            .filter_map(|(job_id, result)| self.prepare_job_completion(job_id, result))
            .collect();
        self.report_completions_batch(prepared)
    }

    /// Run the local-side preparation for a job completion: collect Slurm stats,
    /// run failure-handler recovery, settle on the final status, and update
    /// runner-level flags. Returns `None` when recovery scheduled a retry (in
    /// which case all local cleanup has already happened); otherwise returns
    /// the data that needs to be reported to the server.
    fn prepare_job_completion(
        &mut self,
        job_id: i64,
        result: ResultModel,
    ) -> Option<PreparedCompletion> {
        // Take sacct stats now, before the result is sent to the server, so we can backfill
        // resource fields.  For srun-wrapped jobs the sysinfo monitor only sees the srun process
        // (negligible overhead), so sacct provides the authoritative peak memory and CPU data.
        let (slurm_stats, output_files) = self
            .running_jobs
            .get_mut(&job_id)
            .map(|j| (j.take_slurm_stats(), j.output_files.take()))
            .unwrap_or_default();

        let mut final_result = result;
        if let Some(ref stats) = slurm_stats {
            backfill_sacct_into_result(&mut final_result, stats);
        }

        let job_info = self.running_jobs.get(&job_id).map(|cmd| {
            (
                cmd.job.name.clone(),
                cmd.job.attempt_id.unwrap_or(1),
                cmd.job.failure_handler_id,
            )
        });

        if matches!(
            final_result.status,
            JobStatus::Failed | JobStatus::Terminated
        ) && let Some((job_name, attempt_id, failure_handler_id)) = &job_info
        {
            let return_code = final_result.return_code;
            let outcome = self.try_recover_job(
                job_id,
                job_name,
                return_code,
                *attempt_id,
                *failure_handler_id,
            );

            match outcome {
                RecoveryOutcome::Retried => {
                    info!(
                        "Job retry scheduled workflow_id={} job_id={} job_name={} return_code={} attempt_id={}",
                        self.workflow_id, job_id, job_name, return_code, attempt_id
                    );
                    if let Some(job_rr) = self.job_resources.get(&job_id).cloned() {
                        self.increment_node_resources(job_id, &job_rr);
                        self.increment_resources(&job_rr);
                    }
                    self.last_job_claimed_time = Some(Instant::now());
                    self.running_jobs.remove(&job_id);
                    self.job_resources.remove(&job_id);
                    return None;
                }
                RecoveryOutcome::NoHandler | RecoveryOutcome::NoMatchingRule => {
                    if self.workflow.use_pending_failed.unwrap_or(false) {
                        info!(
                            "Job pending_failed workflow_id={} job_id={} job_name={} return_code={} reason={:?}",
                            self.workflow_id, job_id, job_name, return_code, outcome
                        );
                        final_result.status = JobStatus::PendingFailed;
                    } else {
                        debug!(
                            "Job failed workflow_id={} job_id={} job_name={} return_code={} reason={:?}",
                            self.workflow_id, job_id, job_name, return_code, outcome
                        );
                    }
                }
                RecoveryOutcome::MaxRetriesExceeded | RecoveryOutcome::Error(_) => {
                    debug!(
                        "Job failed workflow_id={} job_id={} reason={:?}",
                        self.workflow_id, job_id, outcome
                    );
                }
            }
        }

        match final_result.status {
            JobStatus::Failed | JobStatus::PendingFailed => self.had_failures = true,
            JobStatus::Terminated => self.had_terminations = true,
            _ => {}
        }

        Some(PreparedCompletion {
            job_id,
            final_result,
            slurm_stats,
            output_files,
        })
    }

    /// Send a batch of prepared completions in a single request and run the
    /// post-success finalization for each one (slurm stats upload, resource
    /// release, stdio cleanup, removal from local state). Returns an error if
    /// the batch call itself fails after retries; per-completion errors
    /// reported by the server are logged and treated as terminal for that job.
    fn report_completions_batch(
        &mut self,
        prepared: Vec<PreparedCompletion>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if prepared.is_empty() {
            return Ok(());
        }

        let request = BatchCompleteJobsRequest {
            completions: prepared.iter().map(PreparedCompletion::entry).collect(),
        };

        let response = match self.send_with_retries(|| {
            Self::box_retry_error(apis::workflows_api::batch_complete_jobs(
                &self.config,
                self.workflow_id,
                request.clone(),
            ))
        }) {
            Ok(response) => response,
            Err(e) => {
                if self.offline_enabled {
                    // The server became unreachable mid-iteration. Rather than
                    // dropping these finished jobs, enter drain mode and journal
                    // them so they can be reconciled later.
                    warn!(
                        "batch_complete_jobs failed after retries; entering offline-drain and \
                         journaling {} completion(s) workflow_id={} error={}",
                        prepared.len(),
                        self.workflow_id,
                        e
                    );
                    self.enter_drain_mode();
                    for p in prepared {
                        self.journal_entry(&p.entry());
                    }
                    return Ok(());
                }
                error!(
                    "batch_complete_jobs failed after retries workflow_id={} count={} error={}",
                    self.workflow_id,
                    prepared.len(),
                    e
                );
                // Clean up local state for every prepared completion before
                // propagating the batch error so finished subprocesses do not
                // keep local resources reserved.
                for p in &prepared {
                    if let Some(job_rr) = self.job_resources.get(&p.job_id).cloned() {
                        self.increment_node_resources(p.job_id, &job_rr);
                        self.increment_resources(&job_rr);
                    }
                    self.running_jobs.remove(&p.job_id);
                    self.job_resources.remove(&p.job_id);
                    self.release_gpu_devices(p.job_id);
                }
                return Err(format!("Unable to record job completions: {}", e).into());
            }
        };

        let completed: std::collections::HashSet<i64> = response.completed.into_iter().collect();
        for err in &response.errors {
            error!(
                "Job complete reported as failed by server workflow_id={} job_id={} message={}",
                self.workflow_id, err.job_id, err.message
            );
            // A busy runner may not claim again, so a completion can be where it first
            // learns the workflow was reset.
            self.note_stale_run(&err.message);
        }

        for prep in prepared {
            let PreparedCompletion {
                job_id,
                final_result,
                output_files,
                slurm_stats,
            } = prep;

            if !completed.contains(&job_id) {
                // Server rejected this individual completion. Clean up local
                // state so we don't leak the entry in running_jobs or keep
                // local resources reserved for a finished subprocess.
                if let Some(job_rr) = self.job_resources.get(&job_id).cloned() {
                    self.increment_node_resources(job_id, &job_rr);
                    self.increment_resources(&job_rr);
                }
                self.running_jobs.remove(&job_id);
                self.job_resources.remove(&job_id);
                self.release_gpu_devices(job_id);
                continue;
            }

            // The completion itself is logged in check_job_status(), where the
            // process exit is detected; this path only reports it to the server.
            // A current server stored the output mtimes and Slurm stats with the completion.
            if !self.server_stores_completion_metadata {
                self.store_completion_metadata_separately(
                    job_id,
                    output_files.as_deref().unwrap_or_default(),
                    slurm_stats,
                );
            }
            if let Some(output_files) = output_files {
                self.apply_accepted_output_files(job_id, &output_files);
            }

            if let Some(job_rr) = self.job_resources.get(&job_id).cloned() {
                self.increment_node_resources(job_id, &job_rr);
                self.increment_resources(&job_rr);
            }
            self.last_job_claimed_time = Some(Instant::now());

            if final_result.return_code == 0
                && let Some(cmd) = self.running_jobs.get(&job_id)
            {
                let job_name = &cmd.job.name;
                if self.execution_config.delete_stdio_on_success(job_name) {
                    Self::cleanup_stdio_files(cmd);
                }
            }

            self.running_jobs.remove(&job_id);
            self.job_resources.remove(&job_id);
            self.release_gpu_devices(job_id);
        }

        Ok(())
    }

    /// Delete stdio files for a completed job.
    fn cleanup_stdio_files(cmd: &AsyncCliCommand) {
        cleanup_job_stdio_files(cmd.stdout_path.as_deref(), cmd.stderr_path.as_deref());
    }

    /// Run a recovery script with environment variables set.
    /// Returns Ok(()) if the recovery script succeeds (exit code 0).
    fn run_recovery_script(
        &self,
        job_id: i64,
        job_name: &str,
        script: &str,
        exit_code: i64,
        attempt_id: i64,
    ) -> Result<(), Box<dyn std::error::Error>> {
        info!(
            "Recovery script running workflow_id={} job_id={} job_name={} attempt_id={} script={}",
            self.workflow_id, job_id, job_name, attempt_id, script
        );

        // Run recovery script from the same working directory where job commands run
        // (the original working directory where `torc run` was executed), not from output_dir.
        // This ensures paths in recovery scripts are relative to the same base as job commands.
        let mut cmd = crate::client::utils::shell_command();
        cmd.arg(script)
            .env("TORC_WORKFLOW_ID", self.workflow_id.to_string())
            .env("TORC_RUN_ID", self.run_id.to_string())
            .env("TORC_JOB_ID", job_id.to_string())
            .env("TORC_JOB_NAME", job_name)
            .env("TORC_API_URL", &self.config.base_path)
            .env(
                "TORC_OUTPUT_DIR",
                self.output_dir.to_string_lossy().to_string(),
            )
            .env("TORC_ATTEMPT_ID", attempt_id.to_string())
            .env("TORC_RETURN_CODE", exit_code.to_string());
        if let Some(ref dir) = self.workflow.submission_directory {
            cmd.env("TORC_WORKFLOW_SUBMISSION_DIR", dir);
        }
        let output = cmd.output()?;

        if output.status.success() {
            info!(
                "Recovery script succeeded workflow_id={} job_id={} attempt_id={}",
                self.workflow_id, job_id, attempt_id
            );
            Ok(())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            Err(format!(
                "Recovery script failed workflow_id={} job_id={} exit_code={:?} stderr={}",
                self.workflow_id,
                job_id,
                output.status.code(),
                stderr
            )
            .into())
        }
    }

    /// Try to recover and retry a failed job based on its failure handler rules.
    /// Returns a `RecoveryOutcome` indicating what happened.
    fn try_recover_job(
        &self,
        job_id: i64,
        job_name: &str,
        exit_code: i64,
        attempt_id: i64,
        failure_handler_id: Option<i64>,
    ) -> RecoveryOutcome {
        // Fetch the failure handler for this job on demand
        let fh_id = match failure_handler_id {
            Some(id) => id,
            None => return RecoveryOutcome::NoHandler,
        };

        let handler = match self.send_with_retries(|| {
            Self::box_retry_error(apis::failure_handlers_api::get_failure_handler(
                &self.config,
                fh_id,
            ))
        }) {
            Ok(h) => h,
            Err(e) => {
                warn!(
                    "Failed to fetch failure handler {} for job {}: {}",
                    fh_id, job_id, e
                );
                return RecoveryOutcome::Error(format!("Failed to fetch failure handler: {}", e));
            }
        };

        // Parse the rules JSON
        let rules: Vec<FailureHandlerRule> = match serde_json::from_str(&handler.rules) {
            Ok(r) => r,
            Err(e) => {
                warn!(
                    "Failed to parse failure handler rules for job {}: {}",
                    job_id, e
                );
                return RecoveryOutcome::Error(format!(
                    "Failed to parse failure handler rules: {}",
                    e
                ));
            }
        };

        // Find a matching rule for this exit code
        // First check for rules with specific exit_codes, then fall back to match_all_exit_codes
        let matching_rule = rules
            .iter()
            .find(|rule| rule.exit_codes.contains(&(exit_code as i32)))
            .or_else(|| rules.iter().find(|rule| rule.match_all_exit_codes));

        let rule = match matching_rule {
            Some(r) => r,
            None => {
                debug!(
                    "No matching failure handler rule for job {} with exit code {}",
                    job_id, exit_code
                );
                return RecoveryOutcome::NoMatchingRule;
            }
        };

        // Check if we've exceeded max retries
        if attempt_id >= rule.max_retries as i64 {
            info!(
                "Job max retries reached workflow_id={} job_id={} max_retries={} exit_code={}",
                self.workflow_id, job_id, rule.max_retries, exit_code
            );
            return RecoveryOutcome::MaxRetriesExceeded;
        }

        // Call retry_job API first to reserve the retry slot.
        // This ensures we don't run recovery scripts for retries that won't happen.
        // The server enforces the failure handler's limit itself.
        match self.send_with_retries(|| {
            Self::box_retry_error(apis::jobs_api::retry_job(
                &self.config,
                job_id,
                self.run_id,
                // Required by servers older than API 1.1.0; newer servers ignore it.
                Some(rule.max_retries),
            ))
        }) {
            Ok(_) => {
                info!(
                    "Job retried workflow_id={} job_id={} run_id={} attempt_id={} new_attempt_id={}",
                    self.workflow_id,
                    job_id,
                    self.run_id,
                    attempt_id,
                    attempt_id + 1
                );
            }
            Err(e) => {
                error!(
                    "Job retry failed workflow_id={} job_id={} error={}",
                    self.workflow_id, job_id, e
                );
                return RecoveryOutcome::Error(format!("Retry API call failed: {}", e));
            }
        }

        // Run recovery script if defined (after retry is confirmed)
        // If the recovery script fails, the job will still be retried but may fail again.
        // This is safer than running recovery before retry_job, which could leave
        // external resources in an inconsistent state if the retry API call fails.
        if let Some(ref recovery_script) = rule.recovery_script
            && let Err(e) =
                self.run_recovery_script(job_id, job_name, recovery_script, exit_code, attempt_id)
        {
            warn!(
                "Recovery script failed (job will still retry) workflow_id={} job_id={} error={}",
                self.workflow_id, job_id, e
            );
            // Don't return error - the retry is already scheduled
        }

        RecoveryOutcome::Retried
    }

    /// Convert resources to per-node values for server comparison.
    ///
    /// The server compares job resource requirements (which are per-node) against
    /// worker resources, so we must send per-node values.
    ///
    /// For multi-node allocations with a `PerNodeTracker`, we report the maximum
    /// available resources across all nodes. This ensures the server returns jobs
    /// that fit on at least one node. Without per-node tracking, we fall back to
    /// dividing the remaining total by `num_nodes` (correct for single-node
    /// allocations where `num_nodes == 1`).
    fn resources_per_node(&self) -> ComputeNodesResources {
        let (cpus, memory_gb, gpus) = if let Some(ref tracker) = self.node_tracker {
            tracker.max_available()
        } else {
            let num_nodes = self.resources.num_nodes.max(1);
            (
                self.resources.num_cpus / num_nodes,
                self.resources.memory_gb / num_nodes as f64,
                self.resources.num_gpus / num_nodes,
            )
        };
        let mut per_node =
            ComputeNodesResources::new(cpus, memory_gb, gpus, self.resources.num_nodes);
        per_node.scheduler_config_id = self.resources.scheduler_config_id;
        per_node.time_limit.clone_from(&self.resources.time_limit);
        per_node.labels.clone_from(&self.resources.labels);
        per_node
    }

    fn reserved_node_count(rr: &ResourceRequirementsModel) -> i64 {
        rr.num_nodes.max(1)
    }

    fn is_multi_node_job(rr: &ResourceRequirementsModel) -> bool {
        Self::reserved_node_count(rr) > 1
    }

    fn decrement_resources(&mut self, rr: &ResourceRequirementsModel) {
        if Self::is_multi_node_job(rr) {
            // Resource requirements are per-node values, so multiply by the
            // number of nodes the job reserves to get the total consumption.
            let reserved_nodes = Self::reserved_node_count(rr);
            let job_memory_gb = memory_string_to_gb(&rr.memory);
            self.resources.memory_gb -= job_memory_gb * reserved_nodes as f64;
            self.resources.num_cpus -= rr.num_cpus * reserved_nodes;
            self.resources.num_gpus -= rr.num_gpus * reserved_nodes;
            self.resources.num_nodes -= reserved_nodes;
        } else {
            let job_memory_gb = memory_string_to_gb(&rr.memory);
            self.resources.memory_gb -= job_memory_gb;
            self.resources.num_cpus -= rr.num_cpus;
            self.resources.num_gpus -= rr.num_gpus;
        }
        assert!(self.resources.memory_gb >= 0.0);
        assert!(self.resources.num_cpus >= 0);
        assert!(self.resources.num_gpus >= 0);
        assert!(self.resources.num_nodes >= 0);
    }

    fn increment_resources(&mut self, rr: &ResourceRequirementsModel) {
        if Self::is_multi_node_job(rr) {
            let reserved_nodes = Self::reserved_node_count(rr);
            let job_memory_gb = memory_string_to_gb(&rr.memory);
            self.resources.memory_gb += job_memory_gb * reserved_nodes as f64;
            self.resources.num_cpus += rr.num_cpus * reserved_nodes;
            self.resources.num_gpus += rr.num_gpus * reserved_nodes;
            self.resources.num_nodes += reserved_nodes;
        } else {
            let job_memory_gb = memory_string_to_gb(&rr.memory);
            self.resources.memory_gb += job_memory_gb;
            self.resources.num_cpus += rr.num_cpus;
            self.resources.num_gpus += rr.num_gpus;
        }
        assert!(self.resources.memory_gb <= self.orig_resources.memory_gb);
        assert!(self.resources.num_cpus <= self.orig_resources.num_cpus);
        assert!(self.resources.num_gpus <= self.orig_resources.num_gpus);
        assert!(self.resources.num_nodes <= self.orig_resources.num_nodes);
    }

    /// Increment per-node resources when a job completes. Called alongside
    /// `increment_resources` which tracks the total pool.
    fn increment_node_resources(&mut self, job_id: i64, rr: &ResourceRequirementsModel) {
        if let Some(node_list) = self.job_nodes.remove(&job_id)
            && let Some(ref mut tracker) = self.node_tracker
        {
            let job_memory_gb = memory_string_to_gb(&rr.memory);
            let nodes = expand_slurm_nodelist(&node_list);
            for node in &nodes {
                tracker.increment(node, rr.num_cpus, job_memory_gb, rr.num_gpus);
            }
        }
    }

    /// Decrement per-node resources and record the job-to-node mapping.
    fn track_node_resources(
        &mut self,
        job_id: i64,
        node_name: &str,
        rr: &ResourceRequirementsModel,
    ) {
        if Self::is_multi_node_job(rr) {
            return;
        }
        if let Some(ref mut tracker) = self.node_tracker {
            let job_memory_gb = memory_string_to_gb(&rr.memory);
            tracker.decrement(node_name, rr.num_cpus, job_memory_gb, rr.num_gpus);
            self.job_nodes.insert(job_id, node_name.to_string());
        }
    }

    /// Update the time_limit in resources based on remaining time until end_time.
    /// This ensures the server only returns jobs whose runtime fits within the remaining
    /// allocation time. A startup grace period is added so that a job with runtime=PT1H
    /// can be claimed on a 1-hour allocation even if the runner started 1-2 minutes late.
    /// This is safe because srun --time enforces the actual per-step walltime.
    const STARTUP_GRACE_PERIOD_SECONDS: u64 = 120;

    fn update_remaining_time_limit(&mut self) {
        if let Some(end_time) = self.end_time {
            let now = Utc::now();
            if end_time > now {
                let remaining_seconds =
                    (end_time - now).num_seconds() as u64 + Self::STARTUP_GRACE_PERIOD_SECONDS;
                let time_limit = format_duration_iso8601(remaining_seconds);
                debug!(
                    "Updating time_limit to {} ({} seconds remaining + {}s grace period)",
                    time_limit,
                    (end_time - now).num_seconds(),
                    Self::STARTUP_GRACE_PERIOD_SECONDS
                );
                self.resources.time_limit = Some(time_limit);
            } else {
                // End time has passed - set to minimum
                debug!("End time has passed, setting time_limit to PT1M");
                self.resources.time_limit = Some("PT1M".to_string());
            }
        }
        // If end_time is None, leave time_limit as-is (unlimited)
    }

    /// Returns true if any jobs were returned by the claim call(s) this
    /// iteration. The main loop uses this signal to reset adaptive backoff.
    fn run_ready_jobs_based_on_resources(&mut self) -> bool {
        self.update_remaining_time_limit();

        if self.node_tracker.is_some() {
            // Multi-node: claim and start jobs per-node so each claim uses that
            // node's actual available resources and we can pin jobs via --nodelist.
            let node_names: Vec<String> = self
                .node_tracker
                .as_ref()
                .unwrap()
                .nodes
                .iter()
                .map(|n| n.name.clone())
                .collect();
            let mut any_claimed = false;
            for node_name in node_names {
                if self.claim_and_start_jobs_for_node(Some(&node_name)) {
                    any_claimed = true;
                }
            }
            any_claimed
        } else {
            // Single-node: one claim call, no --nodelist pinning.
            self.claim_and_start_jobs_for_node(None)
        }
    }

    /// Claim ready jobs from the server and start them. When `target_node` is
    /// Some, the claim uses that node's available resources and srun is invoked
    /// with `--nodelist=<node>` to pin the step. When None, the aggregate
    /// resources are used and no node pinning is done (single-node path).
    ///
    /// Returns true if the server returned at least one job (regardless of
    /// whether every start attempt succeeded). The caller uses this signal to
    /// reset adaptive poll backoff so the runner stays responsive while there
    /// is queued work.
    fn claim_and_start_jobs_for_node(&mut self, target_node: Option<&str>) -> bool {
        let per_node = if let Some(node_name) = target_node {
            // Build resources from this specific node's availability
            let tracker = self.node_tracker.as_ref().unwrap();
            let node = match tracker.nodes.iter().find(|n| n.name == node_name) {
                Some(n) => n,
                None => return false,
            };
            // Send num_nodes=1 because this claim represents a single node's
            // available resources. The PerNodeTracker path is only used when
            // there are no multi-node jobs, so the SQL filter rr.num_nodes <= 1
            // correctly excludes multi-node jobs.
            let mut r = ComputeNodesResources::new(
                node.available_cpus,
                node.available_memory_gb,
                node.available_gpus,
                1,
            );
            r.scheduler_config_id = self.resources.scheduler_config_id;
            r.time_limit.clone_from(&self.resources.time_limit);
            r.labels.clone_from(&self.resources.labels);
            r
        } else {
            self.resources_per_node()
        };

        // Skip nodes with no available resources
        if per_node.num_cpus <= 0 {
            return false;
        }

        let limit = per_node.num_cpus;
        let strict_scheduler_match = self.torc_config.client.slurm.strict_scheduler_match;
        match self.send_with_retries(|| {
            Self::box_retry_error(apis::workflows_api::claim_jobs_based_on_resources(
                &self.config,
                self.workflow_id,
                limit,
                per_node.clone(),
                Some(strict_scheduler_match),
                Some(self.run_id),
                Some(self.compute_node_id),
            ))
        }) {
            Ok(response) => {
                let jobs = response.jobs.unwrap_or_default();
                if jobs.is_empty() {
                    return false;
                }
                if jobs.len() > limit as usize {
                    panic!(
                        "Bug in server: too many jobs returned. limit: {}, returned: {}",
                        limit,
                        jobs.len()
                    );
                }
                debug!(
                    "Found {} ready jobs to execute{}",
                    jobs.len(),
                    target_node.map_or(String::new(), |n| format!(" on node {}", n))
                );

                self.last_job_claimed_time = Some(Instant::now());

                self.start_claimed_jobs(jobs, target_node, true);
                true
            }
            Err(err) => {
                self.note_stale_run(&err);
                error!(
                    "Failed to claim jobs after retries workflow_id={}{}: {}",
                    self.workflow_id,
                    target_node.map_or(String::new(), |n| format!(" node={}", n)),
                    err
                );
                false
            }
        }
    }

    /// Returns true if the server returned at least one job. The caller uses
    /// this signal to reset adaptive poll backoff.
    fn run_ready_jobs_based_on_user_parallelism(&mut self) -> bool {
        // Check if we have enough remaining time to start new jobs
        if let Some(end_time) = self.end_time {
            let remaining_seconds = (end_time - Utc::now()).num_seconds();
            if remaining_seconds < self.rules.compute_node_min_time_for_new_jobs_seconds as i64 {
                info!(
                    "Only {} seconds remaining (min required: {}), not requesting new jobs",
                    remaining_seconds, self.rules.compute_node_min_time_for_new_jobs_seconds
                );
                return false;
            }
        }

        let limit = self
            .max_parallel_jobs
            .expect("max_parallel_jobs must be set")
            - self.running_jobs.len() as i64;
        match self.send_with_retries(|| {
            Self::box_retry_error(apis::workflows_api::claim_next_jobs(
                &self.config,
                self.workflow_id,
                Some(limit),
                Some(&self.labels_query()),
                Some(self.run_id),
                Some(self.compute_node_id),
            ))
        }) {
            Ok(response) => {
                let jobs = response.jobs.unwrap_or_default();
                if jobs.is_empty() {
                    return false;
                }
                if jobs.len() > limit as usize {
                    panic!(
                        "Bug in server: too many jobs returned. limit: {}, returned: {}",
                        limit,
                        jobs.len()
                    );
                }
                info!("Found {} ready jobs to execute", jobs.len());

                // Update last job claimed time since we got jobs
                self.last_job_claimed_time = Some(Instant::now());

                self.start_claimed_jobs(jobs, None, false);
                true
            }
            Err(err) => {
                self.note_stale_run(&err);
                error!(
                    "Failed to claim jobs after retries workflow_id={}: {}",
                    self.workflow_id, err
                );
                false
            }
        }
    }

    /// Start jobs that a claim returned. With `track_resources`, each started job's
    /// requirements are charged against this runner's (and `target_node`'s) resources.
    fn start_claimed_jobs(
        &mut self,
        jobs: Vec<JobModel>,
        target_node: Option<&str>,
        track_resources: bool,
    ) {
        // The claim marked these jobs running; a failed start below reverts the job.
        // Jobs in one claim usually share a few resource requirements, so fetch each
        // once per claim. Not cached longer, so resource corrections take effect.
        let mut rr_cache = HashMap::new();
        for job in jobs {
            let job_id = job.id.expect("Job must have an ID");
            let rr_id = job
                .resource_requirements_id
                .expect("Job must have a resource_requirements_id");
            // Cache output file models while the server is reachable, so output validation
            // still works if the runner goes offline before the job finishes. Completion
            // fetches these anyway, so this only moves the calls earlier. Best effort, no
            // retries: on failure, completion fetches them as before.
            for file_id in job.output_file_ids.iter().flatten() {
                if !self.file_model_cache.contains_key(file_id)
                    && let Ok(file) = apis::files_api::get_file(&self.config, *file_id)
                {
                    self.cache_file_model(*file_id, file);
                }
            }
            let mut async_job = AsyncCliCommand::new(job);
            // What the job leaves behind when it exits is stopped like the job itself.
            async_job.set_termination(
                self.execution_config.termination_signal(),
                Duration::from_secs(self.execution_config.sigterm_lead_seconds().max(0) as u64),
            );
            let effective_job_env = async_job.job.env.clone();

            let job_rr = match self.get_resource_requirements_cached(&mut rr_cache, rr_id) {
                Ok(rr) => rr,
                Err(e) => {
                    error!(
                        "Failed to get resource requirements after retries \
                         workflow_id={} job_id={} rr_id={}: {}",
                        self.workflow_id, job_id, rr_id, e
                    );
                    self.revert_job_to_ready(job_id);
                    continue;
                }
            };

            // A server older than API 1.0 ignores the start fields of the claim and
            // returns pending jobs; mark them running here instead.
            if async_job.job.status == Some(JobStatus::Pending)
                && let Err(e) = self.send_with_retries(|| {
                    Self::box_retry_error(apis::jobs_api::start_job(
                        &self.config,
                        job_id,
                        self.run_id,
                        self.compute_node_id,
                    ))
                })
            {
                error!(
                    "Failed to mark job as started after retries \
                     workflow_id={} job_id={}: {}",
                    self.workflow_id, job_id, e
                );
                self.revert_job_to_ready(job_id);
                continue;
            }

            let attempt_id = async_job.job.attempt_id.unwrap_or(1);
            let effective_mode = self.execution_config.effective_mode();
            let gpu_visible_devices = if effective_mode == ExecutionMode::Slurm {
                None
            } else {
                self.allocate_gpu_devices(job_id, job_rr.num_gpus)
            };
            let stdio_config = self.execution_config.stdio_for_job(&async_job.job.name);
            match async_job.start(
                &self.output_dir,
                self.workflow_id,
                self.run_id,
                attempt_id,
                self.resource_monitor.as_ref(),
                &self.config.base_path,
                Some(&job_rr),
                effective_job_env.as_ref(),
                gpu_visible_devices.as_deref(),
                self.execution_config.limit_resources(),
                effective_mode,
                self.execution_config.enable_cpu_bind(),
                self.end_time,
                self.execution_config.srun_termination_signal.as_deref(),
                self.execution_config.sigkill_headroom_seconds(),
                target_node,
                &stdio_config.mode,
                self.workflow.submission_directory.as_deref(),
            ) {
                Ok(()) => {
                    info!(
                        "Job started workflow_id={} job_id={} run_id={} compute_node_id={} attempt_id={} pid={}{}",
                        self.workflow_id,
                        job_id,
                        self.run_id,
                        self.compute_node_id,
                        attempt_id,
                        async_job
                            .pid()
                            .map_or("unknown".to_string(), |p| p.to_string()),
                        target_node.map_or(String::new(), |n| format!(" node={}", n))
                    );
                    self.running_jobs.insert(job_id, async_job);
                    if track_resources {
                        if let Some(node) = target_node {
                            self.track_node_resources(job_id, node, &job_rr);
                        }
                        self.decrement_resources(&job_rr);
                        self.job_resources.insert(job_id, job_rr);
                    }
                }
                Err(e) => {
                    error!(
                        "Job start failed workflow_id={} job_id={} error={}",
                        self.workflow_id, job_id, e
                    );
                    self.revert_job_to_ready(job_id);
                    continue;
                }
            }
        }
    }

    /// Revert a job's status back to Ready after a failed start attempt.
    ///
    /// This allows the job to be picked up by another worker. Also releases any
    /// GPU devices that were reserved for the job.
    fn revert_job_to_ready(&mut self, job_id: i64) {
        match self.send_with_retries(|| {
            Self::box_retry_error(apis::jobs_api::manage_status_change(
                &self.config,
                job_id,
                JobStatus::Ready,
                self.run_id,
            ))
        }) {
            Ok(_) => {
                info!(
                    "Reverted job to ready workflow_id={} job_id={}",
                    self.workflow_id, job_id
                );
            }
            Err(revert_err) => {
                error!(
                    "Failed to revert job to ready workflow_id={} job_id={} error={}",
                    self.workflow_id, job_id, revert_err
                );
            }
        }
        self.release_gpu_devices(job_id);
    }

    /// Helper method to execute actions of a specific trigger type.
    ///
    /// This method fetches pending actions for the given trigger type, claims them atomically,
    /// and executes them. It's used by the specific action execution methods to avoid code
    /// duplication.
    fn execute_actions_by_trigger_type(&mut self, trigger_type: &str) {
        info!(
            "Checking for {} actions workflow_id={}",
            trigger_type, self.workflow_id
        );

        // Get pending actions for the specified trigger type
        let trigger_type_owned = trigger_type.to_string();
        let pending_actions = match self.send_with_retries(
            || -> Result<Vec<crate::models::WorkflowActionModel>, Box<dyn std::error::Error>> {
                let actions = apis::workflow_actions_api::get_pending_actions(
                    &self.config,
                    self.workflow_id,
                    Some(vec![trigger_type_owned.clone()]),
                )?;
                Ok(actions)
            },
        ) {
            Ok(actions) => actions,
            Err(e) => {
                error!(
                    "Failed to get pending {} actions workflow_id={}: {}",
                    trigger_type, self.workflow_id, e
                );
                return;
            }
        };

        // Execute all actions of this trigger type
        for action in pending_actions {
            let action_id = match action.id {
                Some(id) => id,
                None => {
                    error!(
                        "Action missing id field trigger_type={} workflow_id={}",
                        trigger_type, self.workflow_id
                    );
                    continue;
                }
            };

            // Check if this job runner can handle this action before claiming
            if !self.can_handle_action(&action) {
                debug!(
                    "{} action {} cannot be handled by this job runner, skipping",
                    trigger_type, action_id
                );
                continue;
            }

            // Try to atomically claim this action
            let claimed = match self.claim_action(action_id) {
                Ok(claimed) => claimed,
                Err(e) => {
                    // Not fatal - just log and continue
                    error!(
                        "Error claiming {} action workflow_id={} action_id={}: {}",
                        trigger_type, self.workflow_id, action_id, e
                    );
                    continue;
                }
            };

            if !claimed {
                debug!(
                    "{} action {} already claimed by another runner",
                    trigger_type, action_id
                );
                continue;
            }

            // We claimed it! Execute the action
            info!(
                "Executing {} workflow_id={} action_id={}",
                trigger_type, self.workflow_id, action_id
            );
            self.execute_claimed_action(&action, action_id);
        }
    }

    /// Execute an action this runner claimed and report the outcome to the server. A failure is
    /// not fatal and is not retried: the server records it as `failed` for the user to fix and
    /// reset (a retry of a partly-submitted `schedule_nodes` could duplicate allocations).
    fn execute_claimed_action(&self, action: &crate::models::WorkflowActionModel, action_id: i64) {
        let outcome = self.execute_action(action).map_err(|e| e.to_string());
        if let Err(e) = &outcome {
            error!(
                "Failed to execute {} workflow_id={} action_id={}: {}",
                action.trigger_type, self.workflow_id, action_id, e
            );
        }
        if self.server_supports_action_outcomes {
            utils::report_action_result(
                &self.config,
                self.workflow_id,
                action_id,
                &outcome,
                // Bookkeeping on the worker loop: keep the fast lock retries but skip the long
                // health wait, which would stall job reaping. A lost report leaves it `claimed`.
                0,
            );
        }
    }

    /// Execute all on_workflow_start actions before the main loop begins
    fn execute_workflow_start_actions(&mut self) {
        self.execute_actions_by_trigger_type("on_workflow_start");
    }

    /// Execute all on_worker_start actions before the main loop begins
    fn execute_worker_start_actions(&mut self) {
        self.execute_actions_by_trigger_type("on_worker_start");
    }

    /// Execute all on_worker_complete actions after the main loop ends
    fn execute_worker_complete_actions(&mut self) {
        self.execute_actions_by_trigger_type("on_worker_complete");
    }

    /// Execute all on_workflow_complete actions when the workflow completes
    fn execute_workflow_complete_actions(&mut self) {
        self.execute_actions_by_trigger_type("on_workflow_complete");
    }

    /// Check for pending workflow actions and execute them if their trigger conditions are met
    fn check_and_execute_actions(&mut self) {
        // Get pending on_jobs_ready and on_jobs_complete actions
        let pending_actions = match self.send_with_retries(
            || -> Result<Vec<crate::models::WorkflowActionModel>, Box<dyn std::error::Error>> {
                let actions = apis::workflow_actions_api::get_pending_actions(
                    &self.config,
                    self.workflow_id,
                    Some(vec![
                        "on_jobs_ready".to_string(),
                        "on_jobs_complete".to_string(),
                    ]),
                )?;
                Ok(actions)
            },
        ) {
            Ok(actions) => {
                if !actions.is_empty() {
                    info!(
                        "Found {} pending action(s) (trigger_types: on_jobs_ready, on_jobs_complete)",
                        actions.len()
                    );
                    for action in &actions {
                        info!(
                            "  Action {:?}: type={}, trigger={}, trigger_count={}, required_triggers={}",
                            action.id,
                            action.action_type,
                            action.trigger_type,
                            action.trigger_count,
                            action.required_triggers
                        );
                    }
                }
                actions
            }
            Err(e) => {
                error!("Failed to get pending actions: {}", e);
                return;
            }
        };

        // Execute triggered actions
        // Note: The server now handles trigger detection server-side by setting triggered=1
        // when conditions are met, so we only need to claim and execute actions that are already triggered
        for action in pending_actions {
            let action_id = match action.id {
                Some(id) => id,
                None => {
                    error!("Action missing id field");
                    continue;
                }
            };

            let trigger_type = &action.trigger_type;

            // Check if this job runner can handle this action before claiming
            if !self.can_handle_action(&action) {
                info!(
                    "Action {} (type={}) cannot be handled by this job runner, skipping",
                    action_id, action.action_type
                );
                continue;
            }

            // Try to atomically claim this action
            let claimed = match self.claim_action(action_id) {
                Ok(claimed) => claimed,
                Err(e) => {
                    error!("Error claiming action {}: {}", action_id, e);
                    continue;
                }
            };

            if !claimed {
                debug!("Action {} already claimed by another runner", action_id);
                continue;
            }

            info!("Executing action {} (trigger: {})", action_id, trigger_type);
            // Record it locally before executing: whether or not execution
            // succeeds, this runner has taken its turn at the action and must
            // not treat it as a reason to keep an idle allocation open. The
            // server clears `executed` only for non-persistent actions, so
            // without this a persistent action would hold every runner open
            // for its full walltime.
            self.executed_action_ids.insert(action_id);
            self.execute_claimed_action(&action, action_id);
        }
    }

    /// Classify the workflow's unexecuted actions for the idle-exit decision.
    ///
    /// This inspects ALL actions, not just the ones the server reports as
    /// pending, so it can distinguish two very different situations:
    ///
    /// * [`PendingActionState::Triggered`] -- the action has met its trigger
    ///   threshold and is waiting to be executed. The runner must stay alive.
    /// * [`PendingActionState::UntriggeredOnly`] -- the action exists but its
    ///   `trigger_count` has not reached `required_triggers`. It is gated on
    ///   job completions that may never happen on this node, so the caller
    ///   only honors it inside [`ACTION_TRIGGER_GRACE_SECONDS`] of a local
    ///   completion (the window in which the server's background unblock task
    ///   may not have bumped the count yet).
    ///
    /// Treating both cases as "keep waiting" pins an idle runner to its full
    /// walltime whenever the workflow declares a downstream action, which is
    /// exactly the allocation waste the idle timeout exists to prevent.
    fn pending_action_state(&self) -> PendingActionState {
        // Get ALL actions for this workflow (not just pending ones)
        match self.send_with_retries(
            || -> Result<Vec<crate::models::WorkflowActionModel>, Box<dyn std::error::Error>> {
                let actions = apis::workflow_actions_api::get_workflow_actions(
                    &self.config,
                    self.workflow_id,
                )?;
                Ok(actions)
            },
        ) {
            Ok(actions) => classify_pending_actions(&actions, &self.executed_action_ids),
            Err(e) => {
                error!("Failed to check for unexecuted actions: {}", e);
                PendingActionState::None
            }
        }
    }

    /// Check if this job runner can handle the given action
    /// Job runners can handle:
    /// - run_commands actions (always)
    /// - schedule_nodes actions (including slurm)
    fn can_handle_action(&self, action: &crate::models::WorkflowActionModel) -> bool {
        runner_can_handle_action(action)
    }

    /// Execute a workflow action
    fn execute_action(
        &self,
        action: &crate::models::WorkflowActionModel,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let action_type = &action.action_type;
        let action_config = &action.action_config;

        match action_type.as_str() {
            "run_commands" => {
                let commands = action_config
                    .get("commands")
                    .and_then(|v| v.as_array())
                    .ok_or("run_commands action missing commands array")?;

                for command_value in commands {
                    let command = command_value.as_str().ok_or("Command must be a string")?;

                    info!("Executing command: {}", command);

                    // Execute the command using cross-platform shell. Actions have no job
                    // context, so only the workflow-scoped variables are set (no TORC_JOB_ID /
                    // TORC_JOB_NAME / TORC_ATTEMPT_ID).
                    let mut cmd = crate::client::utils::shell_command();
                    cmd.arg(command)
                        .current_dir(&self.output_dir)
                        .env("TORC_WORKFLOW_ID", self.workflow_id.to_string())
                        .env("TORC_RUN_ID", self.run_id.to_string())
                        .env("TORC_API_URL", &self.config.base_path)
                        .env(
                            "TORC_OUTPUT_DIR",
                            self.output_dir.to_string_lossy().to_string(),
                        );
                    if let Some(ref dir) = self.workflow.submission_directory {
                        cmd.env("TORC_WORKFLOW_SUBMISSION_DIR", dir);
                    }
                    let output = cmd.output()?;

                    if output.status.success() {
                        let stdout = String::from_utf8_lossy(&output.stdout);
                        if !stdout.is_empty() {
                            info!("Command output: {}", stdout.trim());
                        }
                    } else {
                        let stderr = String::from_utf8_lossy(&output.stderr);
                        error!("Command failed: {}", stderr);
                        return Err(format!(
                            "Command failed with exit code: {:?}",
                            output.status.code()
                        )
                        .into());
                    }
                }

                Ok(())
            }
            "schedule_nodes" => {
                info!("schedule_nodes action triggered");

                // Extract configuration
                let scheduler_type = action_config
                    .get("scheduler_type")
                    .and_then(|v| v.as_str())
                    .ok_or("schedule_nodes action missing scheduler_type")?;

                let scheduler_id = action_config
                    .get("scheduler_id")
                    .and_then(|v| v.as_i64())
                    .ok_or("schedule_nodes action missing scheduler_id")?;

                let num_allocations = action_config
                    .get("num_allocations")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(1) as i32;
                let start_one_worker_per_node = action_config
                    .get("start_one_worker_per_node")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);

                let max_parallel_jobs = action_config
                    .get("max_parallel_jobs")
                    .and_then(|v| v.as_i64())
                    .map(|v| v as i32);

                info!(
                    "Scheduling {} compute nodes (scheduler_type={}, scheduler_id={})",
                    num_allocations, scheduler_type, scheduler_id
                );

                if scheduler_type == "slurm" {
                    // Write the new allocations' output under the workflow's submission
                    // directory, in this runner's output directory, wherever this runner's
                    // working directory is. (Joining an absolute output_dir returns it as is.)
                    let output = match self.workflow.submission_directory.as_deref() {
                        Some(dir) if !dir.is_empty() => Path::new(dir).join(&self.output_dir),
                        _ => self.output_dir.clone(),
                    };
                    // Use the same function as WorkflowManager for Slurm scheduling
                    match crate::client::commands::slurm::schedule_slurm_nodes(
                        &self.config,
                        self.workflow_id,
                        scheduler_id,
                        num_allocations,
                        start_one_worker_per_node,
                        "",
                        &output.to_string_lossy(),
                        self.torc_config.client.slurm.poll_interval,
                        max_parallel_jobs,
                        self.torc_config.client.slurm.keep_submission_scripts,
                        Some(self.claim_backoff_max_secs),
                    ) {
                        Ok(()) => {
                            info!("Successfully scheduled {} Slurm job(s)", num_allocations);
                            Ok(())
                        }
                        Err(err) => {
                            error!("Failed to schedule Slurm nodes: {}", err);
                            Err(format!("Failed to schedule Slurm nodes: {}", err).into())
                        }
                    }
                } else {
                    error!("scheduler_type = {} is not supported", scheduler_type);
                    Err(format!("Unsupported scheduler_type: {}", scheduler_type).into())
                }
            }
            _ => Err(format!("Unknown action type: {}", action_type).into()),
        }
    }
}

#[derive(Debug)]
struct ComputeNodeRules {
    /// Inform all compute nodes to wait for new jobs for this time period before exiting.
    /// Does not apply if the workflow is complete.
    ///
    /// The default value must satisfy:
    ///   compute_node_wait_for_new_jobs_seconds >= unblock latency + job_completion_poll_interval
    /// This ensures the worker doesn't exit before the server releases dependent jobs and the
    /// worker polls for newly-ready jobs. The server releases dependents within about a second
    /// of a completion; the poll interval defaults to 30s. We use 90s to provide a safety buffer.
    pub compute_node_wait_for_new_jobs_seconds: u64,
    /// Inform all compute nodes to ignore workflow completions and hold onto allocations indefinitely. Useful for debugging failed jobs and possibly dynamic workflows where jobs get added after starting.
    pub compute_node_ignore_workflow_completion: bool,
    /// Inform all compute nodes to wait this number of minutes if the database becomes unresponsive.
    pub compute_node_wait_for_healthy_database_minutes: u64,
    /// Minimum remaining walltime (in seconds) required before requesting new jobs.
    /// If the remaining time is less than this value, the compute node will stop requesting
    /// new jobs and wait for running jobs to complete. Default is 300 seconds (5 minutes).
    pub compute_node_min_time_for_new_jobs_seconds: u64,
}

impl ComputeNodeRules {
    pub fn new(
        compute_node_wait_for_new_jobs_seconds: Option<i64>,
        compute_node_ignore_workflow_completion: Option<bool>,
        compute_node_wait_for_healthy_database_minutes: Option<i64>,
        compute_node_min_time_for_new_jobs_seconds: Option<i64>,
    ) -> Self {
        ComputeNodeRules {
            compute_node_wait_for_new_jobs_seconds: compute_node_wait_for_new_jobs_seconds
                .unwrap_or(90) as u64,
            compute_node_ignore_workflow_completion: compute_node_ignore_workflow_completion
                .unwrap_or(false),
            compute_node_wait_for_healthy_database_minutes:
                compute_node_wait_for_healthy_database_minutes.unwrap_or(20) as u64,
            compute_node_min_time_for_new_jobs_seconds: compute_node_min_time_for_new_jobs_seconds
                .unwrap_or(300) as u64,
        }
    }
}

/// Set the return code and status of a job that the runner stopped.
///
/// - A job over its memory limit gets `oom_exit_code` and is failed.
/// - A job that did not exit on the termination signal at the end time or at shutdown, and
///   was sent SIGKILL, gets `timeout_exit_code`.
/// - Any other job keeps its own exit code (the user may want to trigger off it).
///
/// Jobs that exited cleanly (rc=0) handled termination gracefully and are completed. Jobs
/// that crashed or were force-killed are terminated.
fn apply_stop_result(
    execution_config: &ExecutionConfig,
    async_job: &AsyncCliCommand,
    result: &mut ResultModel,
) {
    let Some(reason) = async_job.stop_reason() else {
        return;
    };
    match reason {
        StopReason::Oom => {
            result.return_code = execution_config.oom_exit_code() as i64;
            result.status = JobStatus::Failed;
            return;
        }
        StopReason::Timeout | StopReason::Shutdown if async_job.was_force_killed() => {
            result.return_code = execution_config.timeout_exit_code() as i64;
        }
        StopReason::Timeout | StopReason::Shutdown | StopReason::Cancel => {}
    }
    result.status = if result.return_code == 0 {
        JobStatus::Completed
    } else {
        JobStatus::Terminated
    };
}

/// Delete stdio files for a completed job given optional stdout and stderr paths.
///
/// Silently ignores files that don't exist (e.g., when using `NoStdout` or `NoStderr` modes).
pub fn cleanup_job_stdio_files(stdout_path: Option<&str>, stderr_path: Option<&str>) {
    for path in [stdout_path, stderr_path].iter().copied().flatten() {
        match std::fs::remove_file(path) {
            Ok(()) => {
                debug!("Deleted stdio file: {}", path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                warn!("Failed to delete stdio file {}: {}", path, e);
            }
        }
    }
}

/// Backfill Slurm sacct accounting data into a [`ResultModel`] result.
///
/// When a job runs through `srun`, torc's sysinfo-based resource monitor only sees the
/// srun launcher process (negligible overhead), not the actual job.  This function fills
/// the summary resource fields from the authoritative sacct record collected after job
/// completion.
///
/// Fields updated:
/// - `peak_memory_bytes` ← `max_rss_bytes` (sacct MaxRSS, the step's peak RSS)
/// - `avg_cpu_percent`   ← `ave_cpu_seconds / exec_time_s * 100`  (lifetime average)
/// - `peak_cpu_percent`  ← same formula, only when the sstat time-series left it at zero
///   (sacct does not provide an instantaneous CPU peak, but the avg is better than 0%)
///
/// `avg_memory_bytes` is left as-is: sacct does not provide an average RSS; that comes
/// from the sstat time-series if TimeSeries monitoring was configured.
/// This ensures that even when sstat time-series monitoring missed a spike, the sacct
/// post-mortem data fills in accurate resource usage.
fn backfill_sacct_into_result(result: &mut ResultModel, stats: &SlurmStatsModel) {
    if let Some(max_rss) = stats.max_rss_bytes {
        // sacct MaxRSS is the job-lifetime peak memory. Take the max against any
        // sstat-based value already in result (sstat may have seen a brief spike between
        // sacct samples). Also skip updating if sacct reports 0: this happens for very
        // short or failed steps where the accounting daemon never flushed real data, and
        // we do not want to clobber a meaningful sstat measurement with a zero.
        if max_rss > 0 {
            let current = result.peak_memory_bytes.unwrap_or(0);
            result.peak_memory_bytes = Some(current.max(max_rss));
        }
    }
    if let Some(ave_cpu_s) = stats.ave_cpu_seconds {
        let exec_s = result.exec_time_minutes * 60.0;
        // Skip the update when ave_cpu_s is 0: a zero usually means the step finished
        // before accounting was collected (not that the job used no CPU). Keeping any
        // sstat-derived avg_cpu_percent is more informative than replacing it with 0%.
        if exec_s > 0.0 && ave_cpu_s > 0.0 {
            let avg_pct = ave_cpu_s / exec_s * 100.0;
            // Sanity check: reject clearly garbage values (same threshold as
            // JobMetrics::add_sample).
            if avg_pct.is_finite() && avg_pct <= 100_000.0 {
                result.avg_cpu_percent = Some(avg_pct);
                // Use sacct avg as a proxy for peak when sstat gave nothing useful (0% or None).
                // This is better than displaying 0% for jobs where sstat is unavailable.
                let peak_is_zero = result.peak_cpu_percent.unwrap_or(0.0) == 0.0;
                if peak_is_zero {
                    result.peak_cpu_percent = Some(avg_pct);
                }
            }
        }
    }
}

/// Expand a Slurm compact node list into individual node names.
///
/// Uses `scontrol show hostnames` which handles all Slurm node list formats:
/// - Single node: `"node01"` → `["node01"]`
/// - Range: `"node[01-04]"` → `["node01", "node02", "node03", "node04"]`
/// - Mixed: `"node[01,03-05]"` → `["node01", "node03", "node04", "node05"]`
///
/// Falls back to treating the input as a single node name if `scontrol` fails
/// (e.g., not running in a Slurm environment).
fn expand_slurm_nodelist(compact: &str) -> Vec<String> {
    // If there are no brackets, it's already a single node name.
    if !compact.contains('[') {
        return vec![compact.to_string()];
    }

    match std::process::Command::new("scontrol")
        .args(["show", "hostnames", compact])
        .output()
    {
        Ok(output) if output.status.success() => {
            let stdout = String::from_utf8_lossy(&output.stdout);
            stdout
                .lines()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        }
        _ => {
            debug!(
                "scontrol show hostnames failed for '{}', treating as single node",
                compact
            );
            vec![compact.to_string()]
        }
    }
}

/// Build the completion stats for an existing output file. Size and SHA-256 are recorded
/// only when `hash` is set (the workflow has `enable_ro_crate`); both are omitted if the file
/// cannot be read, and the server then clears any stored pair.
fn output_file_stat(
    file_id: i64,
    st_mtime: f64,
    metadata: &fs::Metadata,
    path: &str,
    hash: bool,
) -> OutputFileStat {
    let (size, sha256) = crate::client::ro_crate_utils::file_size_and_sha256(metadata, path, hash);
    OutputFileStat {
        file_id,
        st_mtime,
        size,
        sha256,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::apis::configuration::Configuration;
    use crate::models::{JobStatus, ResultModel, SlurmStatsModel};
    use serial_test::serial;
    use std::thread;

    // Adaptive-backoff helper tests. These exercise the pure function used by
    // the main loop without standing up a full JobRunner.

    #[test]
    fn next_poll_interval_doubles_on_no_progress() {
        // No-progress iterations (with children still running, i.e.
        // is_idle=false) grow the wait by a factor of two until the cap.
        let base = 30.0;
        let cap = 300.0;
        let mut current = base;
        let steps = [60.0, 120.0, 240.0, 300.0, 300.0];
        for expected in steps {
            current = next_poll_interval(current, base, cap, false, false);
            assert!(
                (current - expected).abs() < f64::EPSILON,
                "expected {expected}, got {current}"
            );
        }
    }

    #[test]
    fn next_poll_interval_resets_on_progress() {
        let base = 30.0;
        let cap = 300.0;
        // Wind up to the cap.
        let mut current = base;
        for _ in 0..10 {
            current = next_poll_interval(current, base, cap, false, false);
        }
        assert!((current - cap).abs() < f64::EPSILON);
        // Any progress resets immediately.
        current = next_poll_interval(current, base, cap, true, false);
        assert!((current - base).abs() < f64::EPSILON);
    }

    #[test]
    fn next_poll_interval_clamps_cap_below_base() {
        // If a misconfigured cap is below base, the function must not shrink
        // the wait below base.
        let base = 30.0;
        let cap = 5.0;
        let next = next_poll_interval(base, base, cap, false, false);
        assert!((next - base).abs() < f64::EPSILON);
    }

    #[test]
    fn next_poll_interval_progress_returns_base() {
        // Progress always returns base, even if current was below base for
        // some reason.
        let base = 30.0;
        let cap = 300.0;
        let next = next_poll_interval(10.0, base, cap, true, false);
        assert!((next - base).abs() < f64::EPSILON);
    }

    #[test]
    fn next_poll_interval_no_progress_never_decreases() {
        // A no-progress step (is_idle=false) from current=base must never
        // return less than base.
        let base = 30.0;
        let cap = 300.0;
        let next = next_poll_interval(base, base, cap, false, false);
        assert!(next >= base);
    }

    // Idle-exit action classification. These exercise the pure helper used by
    // the main loop's idle timeout without standing up a server.

    fn make_action(
        id: i64,
        trigger_type: &str,
        trigger_count: i64,
        required_triggers: i64,
        executed: bool,
    ) -> crate::models::WorkflowActionModel {
        crate::models::WorkflowActionModel {
            id: Some(id),
            workflow_id: 1,
            trigger_type: trigger_type.to_string(),
            action_type: "schedule_nodes".to_string(),
            action_config: serde_json::json!({"scheduler_type": "slurm"}),
            job_ids: None,
            trigger_count,
            required_triggers,
            executed,
            executed_at: None,
            executed_by: None,
            persistent: false,
            is_recovery: false,
            state: None,
            error: None,
        }
    }

    #[test]
    fn classify_pending_actions_no_actions_is_none() {
        assert_eq!(
            classify_pending_actions(&[], &HashSet::new()),
            PendingActionState::None
        );
    }

    #[test]
    fn classify_pending_actions_triggered_action_holds_runner() {
        let actions = vec![make_action(1, "on_jobs_ready", 1, 1, false)];
        assert_eq!(
            classify_pending_actions(&actions, &HashSet::new()),
            PendingActionState::Triggered
        );
    }

    #[test]
    fn classify_pending_actions_untriggered_action_is_not_triggered() {
        // The workflow-1437 case: a schedule_nodes action for a downstream job
        // that has not become ready yet. It must not read as Triggered, or an
        // idle runner holds its whole allocation waiting for work gated on
        // another node.
        let actions = vec![make_action(2225, "on_jobs_ready", 0, 1, false)];
        assert_eq!(
            classify_pending_actions(&actions, &HashSet::new()),
            PendingActionState::UntriggeredOnly
        );
    }

    #[test]
    fn classify_pending_actions_executed_actions_ignored() {
        let actions = vec![
            make_action(2223, "on_jobs_ready", 1, 1, true),
            make_action(2224, "on_jobs_ready", 1, 1, true),
        ];
        assert_eq!(
            classify_pending_actions(&actions, &HashSet::new()),
            PendingActionState::None
        );
    }

    #[test]
    fn classify_pending_actions_ignores_actions_without_an_id() {
        // check_and_execute_actions cannot claim an action with no id, so a
        // malformed response must not be able to pin an allocation.
        let mut action = make_action(1, "on_jobs_ready", 1, 1, false);
        action.id = None;
        assert_eq!(
            classify_pending_actions(&[action], &HashSet::new()),
            PendingActionState::None
        );
    }

    #[test]
    fn classify_pending_actions_skips_actions_this_runner_already_ran() {
        // A persistent action keeps `executed = 0` server-side so other
        // workers can claim it. Once this runner has run it, it must not keep
        // this runner's allocation open.
        let mut action = make_action(7, "on_jobs_ready", 1, 1, false);
        action.persistent = true;
        let already_executed = HashSet::from([7]);
        assert_eq!(
            classify_pending_actions(std::slice::from_ref(&action), &already_executed),
            PendingActionState::None
        );
        // ...but it does hold a runner that has not run it yet.
        assert_eq!(
            classify_pending_actions(&[action], &HashSet::new()),
            PendingActionState::Triggered
        );
    }

    #[test]
    fn classify_pending_actions_triggered_wins_over_untriggered() {
        // Order must not matter: any triggered action we can handle keeps the
        // runner alive regardless of how many untriggered ones precede it.
        let actions = vec![
            make_action(1, "on_jobs_complete", 0, 2, false),
            make_action(2, "on_jobs_ready", 3, 1, false),
        ];
        assert_eq!(
            classify_pending_actions(&actions, &HashSet::new()),
            PendingActionState::Triggered
        );
    }

    #[test]
    fn classify_pending_actions_ignores_non_job_triggers() {
        // on_workflow_start / on_worker_start run at startup, not from the
        // main loop, so they must never hold an idle runner open.
        let actions = vec![
            make_action(1, "on_workflow_start", 1, 1, false),
            make_action(2, "on_worker_start", 1, 1, false),
            make_action(3, "on_workflow_complete", 1, 1, false),
        ];
        assert_eq!(
            classify_pending_actions(&actions, &HashSet::new()),
            PendingActionState::None
        );
    }

    #[test]
    fn classify_pending_actions_ignores_unhandleable_actions() {
        // A non-slurm schedule_nodes action is executed elsewhere, so it is
        // not this runner's reason to stay alive.
        let mut action = make_action(1, "on_jobs_ready", 1, 1, false);
        action.action_config = serde_json::json!({"scheduler_type": "aws"});
        assert_eq!(
            classify_pending_actions(&[action], &HashSet::new()),
            PendingActionState::None
        );
    }

    #[test]
    fn override_claim_backoff_max_secs_applies_value() {
        let mut runner = make_runner(ComputeNodesResources::new(1, 1.0, 0, 1));
        runner.override_claim_backoff_max_secs(Some(120.0));
        assert!((runner.claim_backoff_max_secs - 120.0).abs() < f64::EPSILON);
    }

    #[test]
    fn override_claim_backoff_max_secs_none_keeps_existing() {
        let mut runner = make_runner(ComputeNodesResources::new(1, 1.0, 0, 1));
        let before = runner.claim_backoff_max_secs;
        runner.override_claim_backoff_max_secs(None);
        assert!((runner.claim_backoff_max_secs - before).abs() < f64::EPSILON);
    }

    #[test]
    fn override_claim_backoff_max_secs_clamps_to_base_poll_interval() {
        // make_runner uses job_completion_poll_interval = 1.0; an override
        // below that must clamp up to the base so the cap never falls below
        // the poll interval.
        let mut runner = make_runner(ComputeNodesResources::new(1, 1.0, 0, 1));
        runner.override_claim_backoff_max_secs(Some(0.1));
        assert!((runner.claim_backoff_max_secs - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn override_claim_backoff_max_secs_ignores_non_finite() {
        // NaN / +inf / -inf in a config file must not crash the runner via
        // Duration::from_secs_f64 later. The guard drops them silently and
        // keeps the constructor-loaded value.
        let mut runner = make_runner(ComputeNodesResources::new(1, 1.0, 0, 1));
        let before = runner.claim_backoff_max_secs;
        runner.override_claim_backoff_max_secs(Some(f64::NAN));
        runner.override_claim_backoff_max_secs(Some(f64::INFINITY));
        runner.override_claim_backoff_max_secs(Some(f64::NEG_INFINITY));
        assert!((runner.claim_backoff_max_secs - before).abs() < f64::EPSILON);
    }

    #[test]
    fn next_poll_interval_is_idle_short_base_keeps_base() {
        // When `base` is shorter than the idle cap, idle waits stay at
        // base (don't slow down to 30s). Default-config case.
        let base = 5.0;
        let cap = 1800.0;
        let next = next_poll_interval(cap, base, cap, false, true);
        assert!(
            (next - base).abs() < f64::EPSILON,
            "expected base {base}, got {next}"
        );
    }

    #[test]
    fn next_poll_interval_is_idle_long_base_clamps_to_idle_cap() {
        // When `base` is longer than the idle cap, idle waits clamp to
        // 30s — the case the user with base=300s and cap=1hr cares about.
        // Worst-case closing detection lag is bounded by the idle cap,
        // independent of the configured base and cap.
        let base = 300.0;
        let cap = 3600.0;
        let next = next_poll_interval(cap, base, cap, false, true);
        assert!(
            (next - IDLE_BACKOFF_CAP_SECS).abs() < f64::EPSILON,
            "expected idle cap {IDLE_BACKOFF_CAP_SECS}, got {next}"
        );
    }

    #[test]
    fn next_poll_interval_is_idle_ignores_progress_and_current() {
        // Idle wait is purely a function of (base, IDLE_BACKOFF_CAP_SECS):
        // it does not ramp from `current` and is unaffected by progress.
        let base = 60.0;
        let cap = 1800.0;
        let expected = idle_poll_interval(base);
        for current in [base, 100.0, 900.0, cap] {
            for made_progress in [true, false] {
                let next = next_poll_interval(current, base, cap, made_progress, true);
                assert!(
                    (next - expected).abs() < f64::EPSILON,
                    "current={current} made_progress={made_progress}: \
                     expected {expected}, got {next}",
                );
            }
        }
    }

    #[test]
    fn idle_poll_interval_returns_minimum() {
        // Direct invariant test on the helper: idle wait is always the
        // minimum of base and the constant cap.
        assert!((idle_poll_interval(5.0) - 5.0).abs() < f64::EPSILON);
        assert!((idle_poll_interval(300.0) - IDLE_BACKOFF_CAP_SECS).abs() < f64::EPSILON);
        assert!(
            (idle_poll_interval(IDLE_BACKOFF_CAP_SECS) - IDLE_BACKOFF_CAP_SECS).abs()
                < f64::EPSILON
        );
    }

    #[test]
    fn wakeup_notify_before_wait_returns_immediately() {
        let w = Wakeup::new();
        w.notify();
        let start = Instant::now();
        let notified = w.wait_with_timeout(Duration::from_secs(2));
        assert!(notified, "wait should report a notification");
        assert!(
            start.elapsed() < Duration::from_millis(100),
            "wait should return immediately when a notification is already pending, took {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn wakeup_notify_during_wait_wakes_waiter() {
        let w = Wakeup::new();
        let w2 = Arc::clone(&w);
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            w2.notify();
        });
        let start = Instant::now();
        let notified = w.wait_with_timeout(Duration::from_secs(5));
        let elapsed = start.elapsed();
        assert!(notified, "wait should be notified, not time out");
        assert!(
            elapsed < Duration::from_millis(500),
            "wait should wake shortly after notify, took {:?}",
            elapsed
        );
    }

    #[test]
    fn wakeup_timeout_returns_false_without_notify() {
        let w = Wakeup::new();
        let start = Instant::now();
        let notified = w.wait_with_timeout(Duration::from_millis(50));
        assert!(!notified, "wait should report timeout, not notification");
        assert!(
            start.elapsed() >= Duration::from_millis(40),
            "wait should respect the timeout, only waited {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn wakeup_ignores_spurious_condvar_notifications() {
        let w = Wakeup::new();
        let w2 = Arc::clone(&w);
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            w2.cv.notify_all();
        });
        let start = Instant::now();
        let notified = w.wait_with_timeout(Duration::from_millis(60));
        assert!(
            !notified,
            "spurious condvar wake should not look like notify()"
        );
        assert!(
            start.elapsed() >= Duration::from_millis(45),
            "wait should continue until timeout after a spurious wake, only waited {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn wakeup_notification_does_not_persist_across_waits() {
        let w = Wakeup::new();
        w.notify();
        assert!(w.wait_with_timeout(Duration::from_millis(10)));
        let start = Instant::now();
        assert!(!w.wait_with_timeout(Duration::from_millis(50)));
        assert!(start.elapsed() >= Duration::from_millis(40));
    }

    #[test]
    fn wakeup_multiple_notifies_coalesce() {
        let w = Wakeup::new();
        for _ in 0..100 {
            w.notify();
        }
        assert!(w.wait_with_timeout(Duration::from_millis(10)));
        let start = Instant::now();
        assert!(!w.wait_with_timeout(Duration::from_millis(50)));
        assert!(start.elapsed() >= Duration::from_millis(40));
    }

    fn make_result(
        peak_memory_bytes: Option<i64>,
        peak_cpu_percent: Option<f64>,
        avg_cpu_percent: Option<f64>,
        exec_time_minutes: f64,
    ) -> ResultModel {
        let mut r = ResultModel::new(
            1,
            1,
            1,
            1,
            1,
            0,
            exec_time_minutes,
            "2026-01-01T00:00:00Z".to_string(),
            JobStatus::Completed,
        );
        r.peak_memory_bytes = peak_memory_bytes;
        r.peak_cpu_percent = peak_cpu_percent;
        r.avg_cpu_percent = avg_cpu_percent;
        r
    }

    fn make_stats(max_rss_bytes: Option<i64>, ave_cpu_seconds: Option<f64>) -> SlurmStatsModel {
        let mut s = SlurmStatsModel::new(1, 1, 1, 1);
        s.max_rss_bytes = max_rss_bytes;
        s.ave_cpu_seconds = ave_cpu_seconds;
        s
    }

    fn make_runner(resources: ComputeNodesResources) -> JobRunner {
        let mut workflow = WorkflowModel::new("test".to_string(), "user".to_string());
        workflow.id = Some(1);
        JobRunner::new(
            Configuration::default(),
            workflow,
            1,
            1,
            PathBuf::from("/tmp"),
            1.0,
            None,
            None,
            None,
            resources,
            None,
            None,
            None,
            false,
            "test".to_string(),
            None,
        )
    }

    /// Build a runner whose output (and therefore offline journal) lives under a
    /// temp dir. The caller must keep the returned `TempDir` alive.
    fn make_offline_runner(tmp: &tempfile::TempDir) -> JobRunner {
        let mut runner = make_runner(ComputeNodesResources::new(1, 1.0, 0, 1));
        runner.output_dir = tmp.path().to_path_buf();
        runner
    }

    #[test]
    fn heartbeat_service_beats_at_once_then_every_interval_and_stops_on_drop() {
        let beats = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = beats.clone();
        let service = HeartbeatService::start(Duration::from_millis(20), move || {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        std::thread::sleep(Duration::from_millis(200));
        assert!(beats.load(Ordering::SeqCst) >= 3, "expected repeated beats");

        drop(service);
        std::thread::sleep(Duration::from_millis(60));
        let after_stop = beats.load(Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(
            beats.load(Ordering::SeqCst),
            after_stop,
            "beats continued after drop"
        );
    }

    #[test]
    fn heartbeat_service_does_not_beat_while_paused() {
        let beats = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = beats.clone();
        let service = HeartbeatService::start(Duration::from_millis(20), move || {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        std::thread::sleep(Duration::from_millis(50));
        service.set_paused(true);
        std::thread::sleep(Duration::from_millis(50));
        let paused_at = beats.load(Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(beats.load(Ordering::SeqCst), paused_at);

        service.set_paused(false);
        std::thread::sleep(Duration::from_millis(100));
        assert!(beats.load(Ordering::SeqCst) > paused_at);
    }

    fn failed_result(job_id: i64, run_id: i64) -> ResultModel {
        ResultModel::new(
            job_id,
            1, // workflow_id
            run_id,
            1, // attempt_id
            1, // compute_node_id
            1, // return_code (failure)
            0.1,
            "2026-01-01T00:00:00Z".to_string(),
            JobStatus::Failed,
        )
    }

    #[test]
    #[serial] // constructs a runner, which reads GPU env vars mutated by other serial tests
    fn drain_mode_opens_journal_and_is_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let mut runner = make_offline_runner(&tmp);

        assert!(!runner.offline);
        assert!(runner.offline_journal.is_none());

        runner.enter_drain_mode();
        assert!(runner.offline, "enter_drain_mode should set offline");
        let path = runner
            .offline_journal
            .as_ref()
            .expect("journal should be open")
            .path()
            .to_path_buf();
        assert!(path.exists(), "journal file should exist on disk");

        // Calling again while already draining is a no-op: same journal, still offline.
        runner.enter_drain_mode();
        assert!(runner.offline);
        assert_eq!(
            runner.offline_journal.as_ref().unwrap().path(),
            path,
            "second enter_drain_mode must not replace the journal"
        );
    }

    #[test]
    #[serial] // constructs a runner, which reads GPU env vars mutated by other serial tests
    fn offline_completions_are_journaled_not_sent() {
        let tmp = tempfile::tempdir().unwrap();
        let mut runner = make_offline_runner(&tmp);
        runner.enter_drain_mode();

        // While offline this routes to the journal; if it tried the network
        // (Configuration::default points nowhere) it would error, so Ok proves
        // the drain path engaged.
        runner
            .handle_completions_batch(vec![(42, failed_result(42, 1))])
            .expect("offline completion handling should succeed without the server");

        assert!(
            runner.had_failures,
            "failed completion should set had_failures"
        );
        assert!(
            !runner.running_jobs.contains_key(&42),
            "finalization should drop the job from running_jobs"
        );

        let entries = runner.offline_journal.as_ref().unwrap().read_all().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].job_id, 42);
        assert_eq!(entries[0].status, JobStatus::Failed);
    }

    #[test]
    #[serial] // constructs a runner, which reads GPU env vars mutated by other serial tests
    fn resume_stays_offline_when_server_unreachable() {
        let tmp = tempfile::tempdir().unwrap();
        let mut runner = make_offline_runner(&tmp);
        runner.enter_drain_mode();

        runner.server_reachable_probe = |_| false;
        runner.last_drain_ping = None; // force a probe this iteration

        runner.maybe_try_resume();
        assert!(
            runner.offline,
            "should stay offline while server is unreachable"
        );
        assert!(runner.offline_journal.is_some());
    }

    #[test]
    #[serial] // constructs a runner, which reads GPU env vars mutated by other serial tests
    fn resume_returns_online_when_server_reachable() {
        let tmp = tempfile::tempdir().unwrap();
        let mut runner = make_offline_runner(&tmp);
        runner.enter_drain_mode();

        // Reachable + empty journal => flush is a no-op (no network), so the
        // full resume transition runs deterministically.
        runner.server_reachable_probe = |_| true;
        runner.last_drain_ping = None; // force a probe this iteration

        runner.maybe_try_resume();
        assert!(
            !runner.offline,
            "should resume online when the server is reachable"
        );
        assert!(
            runner.offline_journal.is_none(),
            "journal handle should be dropped after resuming"
        );
    }

    #[test]
    #[serial] // constructs a runner, which reads GPU env vars mutated by other serial tests
    fn resume_is_not_attempted_before_ping_interval() {
        let tmp = tempfile::tempdir().unwrap();
        let mut runner = make_offline_runner(&tmp);
        runner.enter_drain_mode(); // sets last_drain_ping = now

        // Even though the server is reachable, the recent ping + long interval
        // means no probe should happen yet, so we remain offline.
        runner.server_reachable_probe = |_| true;
        runner.drain_ping_interval = Duration::from_secs(3600);

        runner.maybe_try_resume();
        assert!(
            runner.offline,
            "resume must respect the drain ping interval before probing"
        );
    }

    #[test]
    fn test_backfill_sacct_memory_takes_max() {
        // sacct reports higher peak than sstat: use sacct value
        let mut result = make_result(Some(1_000_000), None, None, 1.0);
        let stats = make_stats(Some(2_000_000), None);
        backfill_sacct_into_result(&mut result, &stats);
        assert_eq!(result.peak_memory_bytes, Some(2_000_000));
    }

    #[test]
    fn test_backfill_sacct_memory_keeps_higher_sstat() {
        // sstat already has a higher peak: keep sstat value
        let mut result = make_result(Some(5_000_000), None, None, 1.0);
        let stats = make_stats(Some(2_000_000), None);
        backfill_sacct_into_result(&mut result, &stats);
        assert_eq!(result.peak_memory_bytes, Some(5_000_000));
    }

    #[test]
    fn test_backfill_sacct_memory_fills_none() {
        // No sstat data: sacct fills in
        let mut result = make_result(None, None, None, 1.0);
        let stats = make_stats(Some(1_000_000), None);
        backfill_sacct_into_result(&mut result, &stats);
        assert_eq!(result.peak_memory_bytes, Some(1_000_000));
    }

    #[test]
    fn test_backfill_sacct_memory_skips_zero() {
        // sacct reports 0: don't clobber sstat value
        let mut result = make_result(Some(500_000), None, None, 1.0);
        let stats = make_stats(Some(0), None);
        backfill_sacct_into_result(&mut result, &stats);
        assert_eq!(result.peak_memory_bytes, Some(500_000));
    }

    #[test]
    fn test_backfill_sacct_memory_none_unchanged() {
        // sacct has no memory data: result stays None
        let mut result = make_result(None, None, None, 1.0);
        let stats = make_stats(None, None);
        backfill_sacct_into_result(&mut result, &stats);
        assert_eq!(result.peak_memory_bytes, None);
    }

    #[test]
    fn test_direct_mode_timeout_start_time_subtracts_headroom_and_lead() {
        let mut runner = make_runner(ComputeNodesResources::new(1, 1.0, 0, 1));
        runner.execution_config = ExecutionConfig {
            mode: ExecutionMode::Direct,
            sigterm_lead_seconds: Some(30),
            sigkill_headroom_seconds: Some(60),
            ..Default::default()
        };

        let end_time = Utc::now() + chrono::Duration::hours(1);
        let timeout_start = runner.direct_mode_timeout_start_time(end_time);

        assert_eq!(timeout_start, end_time - chrono::Duration::seconds(90));
    }

    #[test]
    fn test_direct_mode_timeout_start_time_uses_default_values() {
        let mut runner = make_runner(ComputeNodesResources::new(1, 1.0, 0, 1));
        runner.execution_config = ExecutionConfig {
            mode: ExecutionMode::Direct,
            ..Default::default()
        };

        let end_time = Utc::now() + chrono::Duration::hours(1);
        let timeout_start = runner.direct_mode_timeout_start_time(end_time);

        assert_eq!(timeout_start, end_time - chrono::Duration::seconds(90));
    }

    #[test]
    fn test_backfill_sacct_cpu_sets_avg_and_peak() {
        // exec_time = 2 min = 120s, ave_cpu = 120s => 100% avg CPU
        // peak_cpu was None (or 0%) => backfill with avg
        let mut result = make_result(None, None, None, 2.0);
        let stats = make_stats(None, Some(120.0));
        backfill_sacct_into_result(&mut result, &stats);
        assert!((result.avg_cpu_percent.unwrap() - 100.0).abs() < 0.1);
        assert!((result.peak_cpu_percent.unwrap() - 100.0).abs() < 0.1);
    }

    #[test]
    fn test_backfill_sacct_cpu_preserves_nonzero_peak() {
        // peak_cpu already has a non-zero value from sstat: keep it
        let mut result = make_result(None, Some(200.0), None, 2.0);
        let stats = make_stats(None, Some(120.0));
        backfill_sacct_into_result(&mut result, &stats);
        assert!((result.avg_cpu_percent.unwrap() - 100.0).abs() < 0.1);
        assert!((result.peak_cpu_percent.unwrap() - 200.0).abs() < 0.1);
    }

    #[test]
    fn test_backfill_sacct_cpu_skips_zero_ave_cpu() {
        // ave_cpu_seconds = 0: skip (means accounting wasn't collected)
        let mut result = make_result(None, Some(50.0), Some(25.0), 2.0);
        let stats = make_stats(None, Some(0.0));
        backfill_sacct_into_result(&mut result, &stats);
        // Should be unchanged
        assert!((result.avg_cpu_percent.unwrap() - 25.0).abs() < 0.1);
        assert!((result.peak_cpu_percent.unwrap() - 50.0).abs() < 0.1);
    }

    #[test]
    fn test_backfill_sacct_cpu_skips_zero_exec_time() {
        // exec_time = 0: skip (division by zero guard)
        let mut result = make_result(None, None, None, 0.0);
        let stats = make_stats(None, Some(10.0));
        backfill_sacct_into_result(&mut result, &stats);
        assert!(result.avg_cpu_percent.is_none());
        assert!(result.peak_cpu_percent.is_none());
    }

    #[test]
    fn test_per_node_tracker_max_available() {
        let tracker = PerNodeTracker::new(vec!["node01".into(), "node02".into()], 32, 128.0, 4);
        let (cpus, mem, gpus) = tracker.max_available();
        assert_eq!(cpus, 32);
        assert!((mem - 128.0).abs() < 0.01);
        assert_eq!(gpus, 4);
    }

    #[test]
    fn test_per_node_tracker_decrement_reports_correct_max() {
        let mut tracker = PerNodeTracker::new(vec!["node01".into(), "node02".into()], 32, 128.0, 4);
        // Use all of node01's CPUs
        tracker.decrement("node01", 32, 128.0, 4);
        let (cpus, mem, gpus) = tracker.max_available();
        // node02 is still fully available
        assert_eq!(cpus, 32);
        assert!((mem - 128.0).abs() < 0.01);
        assert_eq!(gpus, 4);
    }

    #[test]
    fn test_per_node_tracker_decrement_both_nodes() {
        let mut tracker = PerNodeTracker::new(vec!["node01".into(), "node02".into()], 32, 128.0, 4);
        tracker.decrement("node01", 8, 32.0, 1);
        tracker.decrement("node02", 16, 64.0, 2);
        let (cpus, mem, gpus) = tracker.max_available();
        // node01: 24 CPUs, 96 GB, 3 GPUs
        // node02: 16 CPUs, 64 GB, 2 GPUs
        // max is node01
        assert_eq!(cpus, 24);
        assert!((mem - 96.0).abs() < 0.01);
        assert_eq!(gpus, 3);
    }

    #[test]
    fn test_per_node_tracker_increment_after_decrement() {
        let mut tracker = PerNodeTracker::new(vec!["node01".into(), "node02".into()], 32, 128.0, 4);
        tracker.decrement("node01", 32, 128.0, 4);
        tracker.increment("node01", 32, 128.0, 4);
        let (cpus, mem, gpus) = tracker.max_available();
        assert_eq!(cpus, 32);
        assert!((mem - 128.0).abs() < 0.01);
        assert_eq!(gpus, 4);
    }

    #[test]
    fn test_per_node_tracker_unknown_node_no_panic() {
        let mut tracker = PerNodeTracker::new(vec!["node01".into()], 32, 128.0, 4);
        // Should log a warning but not panic
        tracker.decrement("unknown_node", 8, 32.0, 1);
        tracker.increment("unknown_node", 8, 32.0, 1);
        let (cpus, _, _) = tracker.max_available();
        assert_eq!(cpus, 32); // node01 unchanged
    }

    #[test]
    fn test_expand_slurm_nodelist_single_node() {
        let nodes = expand_slurm_nodelist("node01");
        assert_eq!(nodes, vec!["node01"]);
    }

    #[test]
    fn test_expand_slurm_nodelist_no_brackets_passthrough() {
        // No brackets = single node, no scontrol call needed
        let nodes = expand_slurm_nodelist("compute-node-5");
        assert_eq!(nodes, vec!["compute-node-5"]);
    }

    #[test]
    fn test_multi_node_job_reserves_per_node_resources() {
        // Allocation: 4 nodes, 64 CPUs, 256 GB, 4 GPUs total
        let resources = ComputeNodesResources::new(64, 256.0, 4, 4);
        let mut runner = make_runner(resources);
        // Job: 2 nodes, 16 CPUs/node, 0 GPUs/node, 64g/node
        let rr = ResourceRequirementsModel {
            id: Some(1),
            workflow_id: 1,
            name: "mpi".to_string(),
            num_cpus: 16,
            num_gpus: 0,
            num_nodes: 2,
            memory: "64g".to_string(),
            runtime: "PT1H".to_string(),
        };

        runner.decrement_resources(&rr);

        // Should decrement by job requirements × num_nodes, not allocation capacity
        assert_eq!(runner.resources.num_nodes, 2);
        assert_eq!(runner.resources.num_cpus, 32); // 64 - 16*2
        assert!((runner.resources.memory_gb - 128.0).abs() < 0.01); // 256 - 64*2
        assert_eq!(runner.resources.num_gpus, 4); // 4 - 0*2 (job needs no GPUs)
    }

    #[test]
    fn test_multi_node_gpu_job_reserves_correct_gpus() {
        // Allocation: 2 nodes, 16 CPUs, 64 GB, 4 GPUs total (2 per node)
        let resources = ComputeNodesResources::new(16, 64.0, 4, 2);
        let mut runner = make_runner(resources);
        // Job: 2 nodes, 8 CPUs/node, 1 GPU/node, 16g/node
        let rr = ResourceRequirementsModel {
            id: Some(1),
            workflow_id: 1,
            name: "gpu_mpi".to_string(),
            num_cpus: 8,
            num_gpus: 1,
            num_nodes: 2,
            memory: "16g".to_string(),
            runtime: "PT1H".to_string(),
        };

        runner.decrement_resources(&rr);

        assert_eq!(runner.resources.num_nodes, 0);
        assert_eq!(runner.resources.num_cpus, 0); // 16 - 8*2
        assert!((runner.resources.memory_gb - 32.0).abs() < 0.01); // 64 - 16*2
        assert_eq!(runner.resources.num_gpus, 2); // 4 - 1*2
    }

    #[test]
    fn test_multi_node_job_release_restores_full_nodes() {
        let resources = ComputeNodesResources::new(64, 256.0, 4, 4);
        let mut runner = make_runner(resources.clone());
        let rr = ResourceRequirementsModel {
            id: Some(1),
            workflow_id: 1,
            name: "mpi".to_string(),
            num_cpus: 16,
            num_gpus: 0,
            num_nodes: 2,
            memory: "64g".to_string(),
            runtime: "PT1H".to_string(),
        };

        runner.decrement_resources(&rr);
        runner.increment_resources(&rr);

        assert_eq!(runner.resources.num_nodes, resources.num_nodes);
        assert_eq!(runner.resources.num_cpus, resources.num_cpus);
        assert!((runner.resources.memory_gb - resources.memory_gb).abs() < 0.01);
        assert_eq!(runner.resources.num_gpus, resources.num_gpus);
    }

    /// The original bug: a single-node GPU job followed by a multi-node job
    /// would over-decrement GPUs and panic on the assertion.
    #[test]
    #[serial] // constructs a runner, which reads GPU env vars mutated by other serial tests
    fn test_single_node_then_multi_node_no_panic() {
        // 2 nodes, 4 GPUs total (2 per node), 16 CPUs, 64 GB
        let resources = ComputeNodesResources::new(16, 64.0, 4, 2);
        let mut runner = make_runner(resources);

        // Single-node job takes 1 GPU
        let single = ResourceRequirementsModel {
            id: Some(1),
            workflow_id: 1,
            name: "single_gpu".to_string(),
            num_cpus: 4,
            num_gpus: 1,
            num_nodes: 1,
            memory: "8g".to_string(),
            runtime: "PT1H".to_string(),
        };
        runner.decrement_resources(&single);
        assert_eq!(runner.resources.num_gpus, 3);
        assert_eq!(runner.resources.num_nodes, 2);

        // 2-node job takes 1 GPU/node = 2 GPUs total
        let multi = ResourceRequirementsModel {
            id: Some(2),
            workflow_id: 1,
            name: "multi_gpu".to_string(),
            num_cpus: 4,
            num_gpus: 1,
            num_nodes: 2,
            memory: "8g".to_string(),
            runtime: "PT1H".to_string(),
        };
        runner.decrement_resources(&multi);
        assert_eq!(runner.resources.num_gpus, 1); // 3 - 1*2
        assert_eq!(runner.resources.num_nodes, 0);

        // Release both
        runner.increment_resources(&multi);
        assert_eq!(runner.resources.num_gpus, 3);
        assert_eq!(runner.resources.num_nodes, 2);

        runner.increment_resources(&single);
        assert_eq!(runner.resources.num_gpus, 4);
        assert_eq!(runner.resources.num_nodes, 2);
    }

    /// Multi-node job completes, then single-node jobs use freed resources.
    #[test]
    fn test_multi_node_then_single_node_jobs() {
        // 2 nodes, 4 GPUs total (2 per node)
        let resources = ComputeNodesResources::new(16, 64.0, 4, 2);
        let mut runner = make_runner(resources);

        // 2-node job takes all nodes but only 1 GPU/node
        let multi = ResourceRequirementsModel {
            id: Some(1),
            workflow_id: 1,
            name: "multi".to_string(),
            num_cpus: 4,
            num_gpus: 1,
            num_nodes: 2,
            memory: "8g".to_string(),
            runtime: "PT1H".to_string(),
        };
        runner.decrement_resources(&multi);
        assert_eq!(runner.resources.num_gpus, 2); // 4 - 1*2
        assert_eq!(runner.resources.num_nodes, 0);

        // resources_per_node reports 0 nodes → server won't claim any jobs
        let per_node = runner.resources_per_node();
        assert_eq!(per_node.num_nodes, 0);

        // Multi-node job finishes
        runner.increment_resources(&multi);
        assert_eq!(runner.resources.num_gpus, 4);
        assert_eq!(runner.resources.num_nodes, 2);

        // Now single-node jobs can run
        let single = ResourceRequirementsModel {
            id: Some(2),
            workflow_id: 1,
            name: "single".to_string(),
            num_cpus: 8,
            num_gpus: 2,
            num_nodes: 1,
            memory: "16g".to_string(),
            runtime: "PT1H".to_string(),
        };
        runner.decrement_resources(&single);
        assert_eq!(runner.resources.num_gpus, 2);
        assert_eq!(runner.resources.num_cpus, 8);
    }

    /// Two multi-node jobs run sequentially without resource corruption.
    #[test]
    #[serial] // constructs a runner, which reads GPU env vars mutated by other serial tests
    fn test_sequential_multi_node_jobs() {
        // 4 nodes, 8 GPUs total (2 per node)
        let resources = ComputeNodesResources::new(32, 128.0, 8, 4);
        let mut runner = make_runner(resources.clone());

        let job_a = ResourceRequirementsModel {
            id: Some(1),
            workflow_id: 1,
            name: "job_a".to_string(),
            num_cpus: 8,
            num_gpus: 2,
            num_nodes: 4,
            memory: "32g".to_string(),
            runtime: "PT1H".to_string(),
        };
        runner.decrement_resources(&job_a);
        assert_eq!(runner.resources.num_gpus, 0); // 8 - 2*4
        assert_eq!(runner.resources.num_nodes, 0);

        runner.increment_resources(&job_a);

        // Second job with different resource needs
        let job_b = ResourceRequirementsModel {
            id: Some(2),
            workflow_id: 1,
            name: "job_b".to_string(),
            num_cpus: 4,
            num_gpus: 1,
            num_nodes: 2,
            memory: "16g".to_string(),
            runtime: "PT1H".to_string(),
        };
        runner.decrement_resources(&job_b);
        assert_eq!(runner.resources.num_gpus, 6); // 8 - 1*2
        assert_eq!(runner.resources.num_nodes, 2);

        runner.increment_resources(&job_b);
        assert_eq!(runner.resources.num_gpus, resources.num_gpus);
        assert_eq!(runner.resources.num_nodes, resources.num_nodes);
    }

    /// Mixed single-node and multi-node jobs with GPUs interleaved.
    #[test]
    fn test_mixed_single_and_multi_node_interleaved() {
        // 4 nodes, 16 GPUs total (4 per node), 64 CPUs
        let resources = ComputeNodesResources::new(64, 256.0, 16, 4);
        let mut runner = make_runner(resources.clone());

        // Start a single-node job: 1 GPU, 4 CPUs
        let s1 = ResourceRequirementsModel {
            id: Some(1),
            workflow_id: 1,
            name: "s1".to_string(),
            num_cpus: 4,
            num_gpus: 1,
            num_nodes: 1,
            memory: "16g".to_string(),
            runtime: "PT1H".to_string(),
        };
        runner.decrement_resources(&s1);
        assert_eq!(runner.resources.num_gpus, 15);

        // Start a 2-node job: 2 GPUs/node
        let m1 = ResourceRequirementsModel {
            id: Some(2),
            workflow_id: 1,
            name: "m1".to_string(),
            num_cpus: 8,
            num_gpus: 2,
            num_nodes: 2,
            memory: "32g".to_string(),
            runtime: "PT1H".to_string(),
        };
        runner.decrement_resources(&m1);
        assert_eq!(runner.resources.num_gpus, 11); // 15 - 2*2
        assert_eq!(runner.resources.num_nodes, 2);

        // Start another single-node job
        let s2 = ResourceRequirementsModel {
            id: Some(3),
            workflow_id: 1,
            name: "s2".to_string(),
            num_cpus: 4,
            num_gpus: 3,
            num_nodes: 1,
            memory: "16g".to_string(),
            runtime: "PT1H".to_string(),
        };
        runner.decrement_resources(&s2);
        assert_eq!(runner.resources.num_gpus, 8); // 11 - 3

        // Complete multi-node job
        runner.increment_resources(&m1);
        assert_eq!(runner.resources.num_gpus, 12); // 8 + 2*2
        assert_eq!(runner.resources.num_nodes, 4);

        // Complete both single-node jobs
        runner.increment_resources(&s1);
        runner.increment_resources(&s2);
        assert_eq!(runner.resources.num_gpus, resources.num_gpus);
        assert_eq!(runner.resources.num_cpus, resources.num_cpus);
        assert_eq!(runner.resources.num_nodes, resources.num_nodes);
    }

    /// resources_per_node divides remaining totals by remaining nodes, so the
    /// server sees accurate per-node availability for claiming.
    #[test]
    fn test_resources_per_node_after_multi_node_decrement() {
        // 4 nodes, 8 GPUs total (2 per node), 32 CPUs (8 per node)
        let resources = ComputeNodesResources::new(32, 128.0, 8, 4);
        let mut runner = make_runner(resources);

        // 2-node job takes 1 GPU/node, 4 CPUs/node
        let rr = ResourceRequirementsModel {
            id: Some(1),
            workflow_id: 1,
            name: "multi".to_string(),
            num_cpus: 4,
            num_gpus: 1,
            num_nodes: 2,
            memory: "16g".to_string(),
            runtime: "PT1H".to_string(),
        };
        runner.decrement_resources(&rr);

        let per_node = runner.resources_per_node();
        // 2 nodes remain, 6 GPUs remain → 3 GPUs/node reported
        assert_eq!(per_node.num_nodes, 2);
        assert_eq!(per_node.num_gpus, 3); // 6 / 2
        assert_eq!(per_node.num_cpus, 12); // 24 / 2
    }

    /// When all nodes are consumed, resources_per_node reports 0 nodes so the
    /// server cannot claim any more jobs.
    #[test]
    fn test_resources_per_node_all_nodes_consumed() {
        // 2 nodes, 4 GPUs total
        let resources = ComputeNodesResources::new(16, 64.0, 4, 2);
        let mut runner = make_runner(resources);

        let rr = ResourceRequirementsModel {
            id: Some(1),
            workflow_id: 1,
            name: "full".to_string(),
            num_cpus: 4,
            num_gpus: 1,
            num_nodes: 2,
            memory: "16g".to_string(),
            runtime: "PT1H".to_string(),
        };
        runner.decrement_resources(&rr);

        let per_node = runner.resources_per_node();
        assert_eq!(per_node.num_nodes, 0);
        // num_nodes.max(1) in resources_per_node prevents division by zero;
        // remaining GPUs/CPUs are still visible but 0 nodes blocks claiming.
        assert_eq!(per_node.num_gpus, 2); // 2 GPUs left but 0 nodes
    }

    // =========================================================================
    // GPU device allocation tests
    // =========================================================================

    /// Clear GPU-related env vars so `detect_gpu_devices()` falls back to ordinal
    /// indices, making tests deterministic regardless of the host environment.
    fn clear_gpu_env_vars() {
        // SAFETY: GPU tests are marked #[serial] so no concurrent env var access.
        unsafe {
            std::env::remove_var("CUDA_VISIBLE_DEVICES");
            std::env::remove_var("SLURM_STEP_GPUS");
            std::env::remove_var("SLURM_JOB_GPUS");
        }
    }

    #[test]
    #[serial]
    fn test_allocate_gpu_devices_zero_gpus_returns_none() {
        clear_gpu_env_vars();
        let resources = ComputeNodesResources::new(4, 16.0, 2, 1);
        let mut runner = make_runner(resources);
        assert_eq!(runner.allocate_gpu_devices(1, 0), None);
        assert_eq!(runner.allocate_gpu_devices(1, -1), None);
    }

    #[test]
    #[serial]
    fn test_slurm_mode_keeps_allocation_gpu_count_when_env_is_per_node() {
        clear_gpu_env_vars();
        // SAFETY: GPU tests are marked #[serial] so no concurrent env var access.
        unsafe {
            std::env::set_var("SLURM_JOB_ID", "12345");
            std::env::set_var("CUDA_VISIBLE_DEVICES", "0,1,2,3");
        }

        let resources = ComputeNodesResources::new(64, 256.0, 8, 2);
        let mut workflow = WorkflowModel::new("test".to_string(), "user".to_string());
        workflow.id = Some(1);
        workflow.execution_config = Some(ExecutionConfig {
            mode: ExecutionMode::Slurm,
            ..Default::default()
        });

        let mut runner = JobRunner::new(
            Configuration::default(),
            workflow,
            1,
            1,
            PathBuf::from("/tmp"),
            1.0,
            None,
            None,
            None,
            resources,
            None,
            None,
            None,
            false,
            "test".to_string(),
            None,
        );

        assert_eq!(runner.resources.num_gpus, 8);
        assert_eq!(runner.orig_resources.num_gpus, 8);
        assert_eq!(runner.available_gpu_devices.len(), 8);

        let rr = ResourceRequirementsModel {
            id: Some(1),
            workflow_id: 1,
            name: "multi_gpu".to_string(),
            num_cpus: 16,
            num_gpus: 2,
            num_nodes: 2,
            memory: "64g".to_string(),
            runtime: "PT1H".to_string(),
        };
        runner.decrement_resources(&rr);
        assert_eq!(runner.resources.num_gpus, 4);
        assert_eq!(runner.resources.num_nodes, 0);

        // SAFETY: GPU tests are marked #[serial] so no concurrent env var access.
        unsafe {
            std::env::remove_var("SLURM_JOB_ID");
        }
        clear_gpu_env_vars();
    }

    #[test]
    #[serial]
    fn test_allocate_gpu_devices_normal_allocation() {
        clear_gpu_env_vars();
        let resources = ComputeNodesResources::new(4, 16.0, 4, 1);
        let mut runner = make_runner(resources);

        // Allocate 2 GPUs for job 1
        let result = runner.allocate_gpu_devices(1, 2);
        assert_eq!(result, Some("0,1".to_string()));

        // Allocate 1 GPU for job 2
        let result = runner.allocate_gpu_devices(2, 1);
        assert_eq!(result, Some("2".to_string()));

        // Only 1 GPU left
        assert_eq!(runner.available_gpu_devices.len(), 1);
    }

    #[test]
    #[serial]
    fn test_allocate_gpu_devices_release_returns_to_pool() {
        clear_gpu_env_vars();
        let resources = ComputeNodesResources::new(4, 16.0, 2, 1);
        let mut runner = make_runner(resources);

        // Allocate all GPUs
        let result = runner.allocate_gpu_devices(1, 2);
        assert_eq!(result, Some("0,1".to_string()));
        assert!(runner.available_gpu_devices.is_empty());

        // Release them
        runner.release_gpu_devices(1);
        assert_eq!(runner.available_gpu_devices.len(), 2);

        // Can allocate again
        let result = runner.allocate_gpu_devices(2, 2);
        assert_eq!(result, Some("0,1".to_string()));
    }

    #[test]
    #[serial]
    fn test_allocate_gpu_devices_fallback_on_exhaustion() {
        clear_gpu_env_vars();
        let resources = ComputeNodesResources::new(4, 16.0, 2, 1);
        let mut runner = make_runner(resources);

        // Exhaust the pool
        let result = runner.allocate_gpu_devices(1, 2);
        assert_eq!(result, Some("0,1".to_string()));

        // Pool is empty — should get round-robin fallback
        let result = runner.allocate_gpu_devices(2, 1);
        assert_eq!(result, Some("0".to_string()));

        // Next round-robin picks device 1
        let result = runner.allocate_gpu_devices(3, 1);
        assert_eq!(result, Some("1".to_string()));

        // Wraps around
        let result = runner.allocate_gpu_devices(4, 1);
        assert_eq!(result, Some("0".to_string()));
    }

    #[test]
    #[serial]
    fn test_allocate_gpu_devices_fallback_multi_gpu() {
        clear_gpu_env_vars();
        let resources = ComputeNodesResources::new(4, 16.0, 3, 1);
        let mut runner = make_runner(resources);

        // Exhaust the pool
        runner.allocate_gpu_devices(1, 3);

        // Request 2 GPUs via fallback — should get round-robin across pool of 3
        let result = runner.allocate_gpu_devices(2, 2);
        assert_eq!(result, Some("0,1".to_string()));

        // Next fallback continues from counter=2
        let result = runner.allocate_gpu_devices(3, 2);
        assert_eq!(result, Some("2,0".to_string()));
    }

    #[test]
    #[serial]
    fn test_allocate_gpu_devices_no_pool_returns_none() {
        clear_gpu_env_vars();
        // 0 GPUs configured
        let resources = ComputeNodesResources::new(4, 16.0, 0, 1);
        let mut runner = make_runner(resources);

        // Even with fallback, no devices exist
        let result = runner.allocate_gpu_devices(1, 1);
        assert_eq!(result, None);
    }
}
