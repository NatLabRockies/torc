//! Asynchronous CLI command execution for workflow jobs.
//!
//! This module provides [`AsyncCliCommand`], which wraps a subprocess for executing
//! workflow jobs. It supports:
//!
//! - Non-blocking process execution with status polling
//! - Graceful termination via SIGTERM (Unix) or immediate kill (Windows)
//! - Resource monitoring integration
//! - Exit code capture including signal-based terminations
//!
//! # Process Tree
//!
//! On Unix, a job that runs directly (not through `srun`) is started in its own session and
//! process group. A signal to the group reaches the shell and everything it started, such as
//! an MPI launcher and its ranks, and the job has no controlling terminal. A job is complete
//! only when its whole process tree is gone:
//!
//! - **`request_stop()`** sends the termination signal to the tree and sets a deadline for
//!   SIGKILL. It does not block; **`check_status()`** sends SIGKILL at the deadline and
//!   completes the job once no process of the tree is left.
//! - When a job exits by itself, processes it left behind get the grace period to finish
//!   and are then stopped the same way. The job keeps its own result.
//!
//! Descendants that left the group (a launcher may put each rank in a group of its own) are
//! found by the job's session and by following parent PIDs, right after the group was
//! signaled. A process that left the session and whose parent is gone by then (a daemon) is
//! not found and survives.
//!
//! # Termination Signals
//!
//! The following methods send one signal and do not track the process tree:
//!
//! - **`terminate()`** / **`send_sigterm()`**: Sends SIGTERM, allowing the job to perform
//!   cleanup before exiting.
//!
//! - **`cancel()`**: Sends SIGKILL. No cleanup is performed.
//!
//! On non-Unix systems, both methods result in immediate process termination.
//!
//! After calling `terminate()` or `cancel()`, call `wait_for_completion()` to wait
//! for the process to exit and capture its exit code.

use crate::client::log_paths::{get_job_combined_path, get_job_stderr_path, get_job_stdout_path};
use crate::client::resource_monitor::ResourceMonitor;
use crate::client::slurm_utils::{parse_slurm_cpu_time, parse_slurm_memory};
use crate::client::workflow_spec::{ExecutionMode, StdioMode};
use crate::memory_utils::{memory_string_to_bytes, memory_string_to_mb};
use crate::models::{
    JobModel, JobStatus, OutputFileStat, ResourceRequirementsModel, ResultModel, SlurmStatsModel,
};
use chrono::{DateTime, Utc};
use log::{self, debug, error, info, warn};
use std::collections::HashMap;
#[cfg(unix)]
use std::collections::HashSet;
use std::fs::File;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const JOB_STDIO_DIR: &str = "job_stdio";

/// Why a job is being stopped. The job runner uses it to set the result of the job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// The workflow was canceled.
    Cancel,
    /// The runner reached its end time.
    Timeout,
    /// The job exceeded its memory limit.
    Oom,
    /// The runner is shutting down.
    Shutdown,
}

/// State of stopping a job's process tree. See [`AsyncCliCommand::request_stop`].
#[derive(Default)]
struct Teardown {
    /// Set when a stop was requested. `None` while the job runs and when it exits by itself.
    reason: Option<StopReason>,
    /// When to send SIGKILL. `None` never sends it.
    kill_at: Option<Instant>,
    /// When SIGKILL was sent.
    killed_at: Option<Instant>,
    /// True if SIGKILL was sent while the job process was still running.
    force_killed: bool,
    /// Descendants outside the job's process group, as PID and start time. The start time
    /// tells a tracked process from a later one that reuses its PID.
    #[cfg_attr(not(unix), allow(dead_code))]
    escaped: HashMap<u32, u64>,
    /// Signal that the descendants outside the job's process group still have to get.
    #[cfg_attr(not(unix), allow(dead_code))]
    escaped_signal: Option<i32>,
    /// When the job process was first seen to have exited by itself with processes left.
    exited_at: Option<Instant>,
    /// True once the processes that the job left behind were told to stop.
    leftovers_stopped: bool,
    /// Number of checks that found the tree still alive after the job process exited or
    /// SIGKILL was sent. Sets the poll backoff.
    checks: u32,
    /// When the last warning about a tree that survives SIGKILL was logged.
    warned_at: Option<Instant>,
}

/// Shortest and longest wait between two checks of a process tree that is being stopped.
/// The wait doubles from the shortest to the longest.
// ponytail: a tree that survives SIGKILL is checked every second for as long as it lives,
// and the runner's main loop polls the server at that rate. Grow the cap if that matters.
const STOP_CHECK_MIN: Duration = Duration::from_millis(50);
const STOP_CHECK_MAX: Duration = Duration::from_secs(1);

/// How long after SIGKILL, and how often, to warn that the process tree is still running.
const STOP_WARN_INTERVAL: Duration = Duration::from_secs(30);

/// Map a signal name to its number. Returns `None` for an unknown name.
#[cfg(unix)]
fn signal_number(signal_name: &str) -> Option<libc::c_int> {
    match signal_name {
        "SIGTERM" | "TERM" => Some(libc::SIGTERM),
        "SIGINT" | "INT" => Some(libc::SIGINT),
        "SIGUSR1" | "USR1" => Some(libc::SIGUSR1),
        "SIGUSR2" | "USR2" => Some(libc::SIGUSR2),
        "SIGHUP" | "HUP" => Some(libc::SIGHUP),
        "SIGKILL" | "KILL" => Some(libc::SIGKILL),
        _ => None,
    }
}

/// The earlier of two optional points in time.
fn earliest(a: Option<Instant>, b: Option<Instant>) -> Option<Instant> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// The processes of this host, listed on first use.
///
/// Stopping a job needs the list to find the job's descendants and to tell whether its
/// process group still has a running member. Listing is the expensive part, so the job
/// runner shares one table between all jobs of a pass.
#[derive(Default)]
pub struct ProcessTable {
    #[cfg(unix)]
    snapshot: Option<ProcessSnapshot>,
}

#[cfg(unix)]
struct ProcessSnapshot {
    /// The processes with their parent, start time and status.
    sys: sysinfo::System,
    /// The process groups that have a member which is not a zombie.
    running_groups: HashSet<libc::pid_t>,
    /// The members of each session.
    sessions: HashMap<libc::pid_t, Vec<sysinfo::Pid>>,
}

#[cfg(unix)]
impl ProcessTable {
    fn snapshot(&mut self) -> &ProcessSnapshot {
        self.snapshot.get_or_insert_with(|| {
            use sysinfo::{ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System};

            let mut sys = System::new();
            // `nothing()` still lists threads as processes on Linux.
            sys.refresh_processes_specifics(
                ProcessesToUpdate::All,
                true,
                ProcessRefreshKind::nothing().without_tasks(),
            );
            let running_groups = sys
                .processes()
                .iter()
                .filter(|(_, process)| process.status() != ProcessStatus::Zombie)
                .map(|(pid, _)| unsafe { libc::getpgid(pid.as_u32() as libc::pid_t) })
                .filter(|pgid| *pgid != -1)
                .collect();
            let mut sessions: HashMap<libc::pid_t, Vec<sysinfo::Pid>> = HashMap::new();
            for pid in sys.processes().keys() {
                let sid = unsafe { libc::getsid(pid.as_u32() as libc::pid_t) };
                sessions.entry(sid).or_default().push(*pid);
            }
            ProcessSnapshot {
                sys,
                running_groups,
                sessions,
            }
        })
    }
}

/// Parameters for building an srun command.
struct SrunParams<'a> {
    slurm_job_id: &'a str,
    step_name: String,
    enable_cpu_bind: bool,
    target_node: Option<&'a str>,
    resource_requirements: Option<&'a ResourceRequirementsModel>,
    end_time: Option<DateTime<Utc>>,
    sigkill_headroom_seconds: i64,
    srun_termination_signal: Option<&'a str>,
    command_str: &'a str,
    job_id: i64,
}

/// Build an srun command with the given parameters.
///
/// This wraps a job command with srun so Slurm creates a per-job cgroup step,
/// enables sacct accounting, and gives HPC admins visibility.
fn build_srun_command(params: &SrunParams) -> Result<Command, String> {
    // Allow tests to substitute a fake srun binary via TORC_FAKE_SRUN.
    let srun_binary = std::env::var("TORC_FAKE_SRUN").unwrap_or_else(|_| "srun".to_string());
    let mut srun = Command::new(&srun_binary);

    srun.arg(format!("--jobid={}", params.slurm_job_id));
    srun.arg("--ntasks=1");

    if !params.enable_cpu_bind {
        srun.arg("--cpu-bind=none");
    }

    // --exact tells srun to use exactly the requested CPUs/memory without
    // claiming the entire node exclusively. This allows concurrent steps
    // to share nodes in multi-node allocations.
    srun.arg("--exact");
    srun.arg(format!("--job-name={}", params.step_name));

    // Pin the step to a specific node when the job runner has claimed
    // resources on that node.
    if let Some(node) = params.target_node {
        srun.arg(format!("--nodelist={}", node));
    }

    // Add resource requirements to srun. The limit_resources setting only
    // applies to direct mode (OOM enforcement); in srun mode, resource args
    // are needed for --exact to work correctly. The "default" resource
    // requirement is a placeholder with no real limits, so --cpus-per-task
    // and --mem are omitted for it to avoid artificially constraining jobs.
    if let Some(rr) = params.resource_requirements {
        srun.arg(format!("--nodes={}", rr.num_nodes.max(1)));
        if rr.name != "default" {
            srun.arg(format!("--cpus-per-task={}", rr.num_cpus));
            match memory_string_to_mb(&rr.memory) {
                Some(mem_mb) if mem_mb > 0 => {
                    srun.arg(format!("--mem={}M", mem_mb));
                }
                Some(_) => {
                    warn!(
                        "Memory string {:?} for job {} rounds to 0 MB; omitting --mem from srun",
                        rr.memory, params.job_id
                    );
                }
                None => {
                    warn!(
                        "Could not parse memory string {:?} for job {}; omitting --mem from srun",
                        rr.memory, params.job_id
                    );
                }
            }
        }
        if rr.num_gpus > 0 {
            srun.arg(format!("--gpus={}", rr.num_gpus));
        }
    }

    // Set per-step walltime to sigkill_headroom_seconds before the allocation expires.
    // Floor of 1 minute because --time=0 means unlimited in Slurm.
    if let Some(end) = params.end_time {
        let remaining_secs = (end - Utc::now()).num_seconds();
        let usable_secs = remaining_secs - params.sigkill_headroom_seconds;
        if usable_secs < 60 {
            return Err(format!(
                "Refusing to launch srun step for job {}: only {}s remaining \
                 ({}s usable after {}s sigkill headroom, need at least 60s)",
                params.job_id, remaining_secs, usable_secs, params.sigkill_headroom_seconds
            ));
        }
        let remaining_minutes = usable_secs / 60;
        srun.arg(format!("--time={}", remaining_minutes));
    }

    // Pass --signal to give jobs advance warning before timeout.
    if let Some(signal_spec) = params.srun_termination_signal {
        srun.arg(format!("--signal={}", signal_spec));
    }

    // Run via bash so job.command can use shell features
    srun.args(["bash", "-c", params.command_str]);

    debug!("srun command for job {}: {:?}", params.job_id, srun);

    Ok(srun)
}

fn build_command_string(invocation_script: Option<&str>, command: &str) -> String {
    match invocation_script {
        Some(script) => {
            let trimmed = script.trim();
            if trimmed.is_empty() {
                command.to_string()
            } else if script.contains('\n') || script.contains('\r') {
                format!("{}\n{}", script.trim_end(), command)
            } else {
                format!("{} {}", trimmed, command)
            }
        }
        None => command.to_string(),
    }
}

#[allow(dead_code)]
pub struct AsyncCliCommand {
    pub job: JobModel,
    pub job_id: i64,
    workflow_id: Option<i64>,
    run_id: Option<i64>,
    attempt_id: Option<i64>,
    /// Slurm step name set when running inside an allocation (for sacct lookup).
    step_name: Option<String>,
    /// Slurm accounting stats collected via sacct after step completion.
    slurm_stats: Option<SlurmStatsModel>,
    /// Output-file mtimes observed at completion; sent with the completion entry.
    pub output_files: Option<Vec<OutputFileStat>>,
    handle: Option<Child>,
    pid: Option<u32>,
    /// Process group of the job. Set on Unix when the job runs directly; `None` for `srun`,
    /// which stays in the runner's group.
    pgid: Option<i32>,
    /// Return code of the job process, set when it has exited and was reaped. The job
    /// completes later, when its process tree is gone.
    exit_code: Option<i64>,
    teardown: Teardown,
    /// Signal and grace period used to stop what the job leaves behind when it exits by
    /// itself. See [`AsyncCliCommand::set_termination`].
    stop_signal: String,
    stop_grace: Duration,
    pub is_running: bool,
    start_time: DateTime<Utc>,
    completion_time: Option<DateTime<Utc>>,
    exec_time_s: f64,
    return_code: Option<i64>,
    pub is_complete: bool,
    status: JobStatus,
    /// Path to stdout file (if captured).
    pub stdout_path: Option<String>,
    /// Path to stderr file (if captured); for combined mode this is None.
    pub stderr_path: Option<String>,
}

impl AsyncCliCommand {
    pub fn new(job: JobModel) -> Self {
        let job_id = job.id.expect("Job must have an ID");
        let status = job.status.expect("Job status must be set");
        AsyncCliCommand {
            job,
            job_id,
            workflow_id: None,
            run_id: None,
            attempt_id: None,
            step_name: None,
            slurm_stats: None,
            output_files: None,
            handle: None,
            pid: None,
            pgid: None,
            exit_code: None,
            teardown: Teardown::default(),
            stop_signal: "SIGTERM".to_string(),
            stop_grace: Duration::from_secs(
                crate::models::ExecutionConfig::DEFAULT_SIGTERM_LEAD_SECONDS as u64,
            ),
            is_running: false,
            start_time: Utc::now(),
            completion_time: None,
            exec_time_s: 0.0,
            return_code: None,
            is_complete: false,
            status,
            stdout_path: None,
            stderr_path: None,
        }
    }

    /// Returns the Slurm step name, if running inside an allocation.
    /// Set after `start()` is called.
    pub fn step_name(&self) -> Option<&str> {
        self.step_name.as_deref()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start(
        &mut self,
        output_dir: &Path,
        workflow_id: i64,
        run_id: i64,
        attempt_id: i64,
        resource_monitor: Option<&ResourceMonitor>,
        api_url: &str,
        resource_requirements: Option<&ResourceRequirementsModel>,
        effective_env: Option<&HashMap<String, String>>,
        gpu_visible_devices: Option<&str>,
        limit_resources: bool,
        execution_mode: ExecutionMode,
        enable_cpu_bind: bool,
        end_time: Option<DateTime<Utc>>,
        srun_termination_signal: Option<&str>,
        sigkill_headroom_seconds: i64,
        target_node: Option<&str>,
        stdio_mode: &StdioMode,
        submission_directory: Option<&str>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if self.is_running {
            return Err("Job is already running".into());
        }

        let job_id_str = self.job_id.to_string();
        let workflow_id_str = workflow_id.to_string();
        let attempt_id_str = attempt_id.to_string();
        let run_id_str = run_id.to_string();

        // Create output directory for stdio files (unless we're not capturing anything)
        if *stdio_mode != StdioMode::None {
            let stdio_dir = output_dir.join(JOB_STDIO_DIR);
            std::fs::create_dir_all(&stdio_dir)?;
        }

        // Configure stdio based on the requested mode
        let (stdout_stdio, stderr_stdio, stdout_path_opt, stderr_path_opt) = match stdio_mode {
            StdioMode::Separate => {
                let stdout_p =
                    get_job_stdout_path(output_dir, workflow_id, self.job_id, run_id, attempt_id);
                let stderr_p =
                    get_job_stderr_path(output_dir, workflow_id, self.job_id, run_id, attempt_id);
                (
                    Stdio::from(File::create(&stdout_p)?),
                    Stdio::from(File::create(&stderr_p)?),
                    Some(stdout_p),
                    Some(stderr_p),
                )
            }
            StdioMode::Combined => {
                let combined_p =
                    get_job_combined_path(output_dir, workflow_id, self.job_id, run_id, attempt_id);
                let file = File::create(&combined_p)?;
                let file_dup = file.try_clone()?;
                (
                    Stdio::from(file),
                    Stdio::from(file_dup),
                    Some(combined_p),
                    None,
                )
            }
            StdioMode::NoStdout => {
                let stderr_p =
                    get_job_stderr_path(output_dir, workflow_id, self.job_id, run_id, attempt_id);
                (
                    Stdio::null(),
                    Stdio::from(File::create(&stderr_p)?),
                    None,
                    Some(stderr_p),
                )
            }
            StdioMode::NoStderr => {
                let stdout_p =
                    get_job_stdout_path(output_dir, workflow_id, self.job_id, run_id, attempt_id);
                (
                    Stdio::from(File::create(&stdout_p)?),
                    Stdio::null(),
                    Some(stdout_p),
                    None,
                )
            }
            StdioMode::None => (Stdio::null(), Stdio::null(), None, None),
        };
        self.stdout_path = stdout_path_opt;
        self.stderr_path = stderr_path_opt;

        let command_str =
            build_command_string(self.job.invocation_script.as_deref(), &self.job.command);

        let slurm_job_id = if execution_mode == ExecutionMode::Slurm {
            // JobRunner::new() guarantees SLURM_JOB_ID is set when mode is Slurm.
            Some(std::env::var("SLURM_JOB_ID").expect(
                "SLURM_JOB_ID must be set in Slurm mode (should have been caught at startup)",
            ))
        } else {
            None
        };
        let mut cmd = if let Some(ref slurm_job_id) = slurm_job_id {
            // Running inside a Slurm allocation — wrap with srun so Slurm creates a
            // per-job cgroup step, enables sacct accounting, and gives HPC admins visibility.
            let step_name = format!(
                "wf{}_j{}_r{}_a{}",
                workflow_id, self.job_id, run_id, attempt_id
            );
            debug!(
                "Wrapping job with srun: slurm_job_id={} step={}",
                slurm_job_id, step_name
            );
            let srun = build_srun_command(&SrunParams {
                slurm_job_id,
                step_name: step_name.clone(),
                enable_cpu_bind,
                target_node,
                resource_requirements,
                end_time,
                sigkill_headroom_seconds,
                srun_termination_signal,
                command_str: &command_str,
                job_id: self.job_id,
            })
            .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
            self.step_name = Some(step_name);
            srun
        } else {
            // Local execution — use the standard shell wrapper
            let mut shell = crate::client::utils::shell_command();
            shell.arg(&command_str);
            // The job gets a session of its own. It leads a new process group, so a signal
            // to the group reaches everything it started. It has no controlling terminal: a
            // job in a background group of the runner's terminal would be stopped by the
            // kernel when it reads the terminal or changes its settings. So it gets no
            // terminal input.
            shell.stdin(Stdio::null());
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt;
                // `setsid` is async-signal-safe, as `pre_exec` requires.
                unsafe {
                    shell.pre_exec(|| {
                        if libc::setsid() == -1 {
                            return Err(std::io::Error::last_os_error());
                        }
                        Ok(())
                    });
                }
            }
            shell
        };

        if let Some(env) = effective_env {
            for (key, value) in env {
                cmd.env(key, value);
            }
        }

        if let Some(v) = gpu_visible_devices {
            cmd.env("CUDA_VISIBLE_DEVICES", v)
                .env("HIP_VISIBLE_DEVICES", v)
                .env("ROCR_VISIBLE_DEVICES", v)
                .env("TORC_GPU_VISIBLE_DEVICES", v);
        }

        cmd.env("TORC_WORKFLOW_ID", workflow_id_str)
            .env("TORC_RUN_ID", run_id_str)
            .env("TORC_JOB_ID", job_id_str)
            .env("TORC_JOB_NAME", &self.job.name)
            .env("TORC_OUTPUT_DIR", output_dir.to_string_lossy().to_string())
            .env("TORC_ATTEMPT_ID", attempt_id_str)
            .env("TORC_API_URL", api_url);

        if let Some(dir) = submission_directory {
            cmd.env("TORC_WORKFLOW_SUBMISSION_DIR", dir);
        }

        // Taken before the spawn: the job can be running before `spawn()` returns, and the
        // execution time must not come out shorter than the job ran.
        let start_time = Utc::now();
        let child = cmd.stdout(stdout_stdio).stderr(stderr_stdio).spawn()?;

        let pid = child.id();
        self.pid = Some(pid);
        #[cfg(unix)]
        if slurm_job_id.is_none() {
            // The job process leads its session and group, so the group ID is its PID.
            self.pgid = Some(pid as libc::pid_t);
        }
        self.handle = Some(child);
        self.workflow_id = Some(workflow_id);
        self.run_id = Some(run_id);
        self.attempt_id = Some(attempt_id);
        self.is_running = true;
        self.start_time = start_time;
        self.status = JobStatus::Running;

        // Start resource monitoring if enabled.
        // When running inside a Slurm allocation with srun, the job executes inside
        // slurmstepd (not as a child of the srun process), so sysinfo process-tree
        // monitoring captures only the negligible srun overhead.  Instead:
        //   - TimeSeries mode: use sstat polling via start_monitoring_slurm().
        //   - Summary mode: skip the monitor entirely; sacct backfill in job_runner
        //     provides authoritative peak memory (MaxRSS) and average CPU data after
        //     job completion without the overhead of periodic sstat/squeue polling.
        if let Some(monitor) = resource_monitor
            && monitor.jobs_enabled()
        {
            if let Some(ref step) = self.step_name {
                if monitor.is_time_series()
                    && let Ok(slurm_job_id) = std::env::var("SLURM_JOB_ID")
                {
                    // Discover the numeric step ID that Slurm assigned. sstat requires
                    // numeric IDs (e.g., "1") — name-based lookup doesn't work on all
                    // Slurm installations (notably HPE Cray EX).
                    let numeric_step_id =
                        crate::client::resource_monitor::discover_step_id_with_retries(
                            &slurm_job_id,
                            step,
                        );
                    monitor.start_monitoring_slurm(
                        pid,
                        slurm_job_id,
                        step.clone(),
                        numeric_step_id,
                        self.job_id,
                        self.job.name.clone(),
                    )?;
                }
            } else {
                // In direct mode with limit_resources, enforce memory limits via OOM detection
                // Skip memory limit enforcement for the "default" resource
                // requirement — it's a placeholder with no real limits, matching
                // srun mode which omits --mem for default RRs.
                let memory_limit_bytes =
                    if limit_resources && execution_mode == ExecutionMode::Direct {
                        resource_requirements
                            .filter(|rr| rr.name != "default")
                            .and_then(|rr| memory_string_to_bytes(&rr.memory).ok())
                            .map(|b| b as u64)
                            .filter(|&b| b > 0)
                    } else {
                        None
                    };
                monitor.start_monitoring(
                    pid,
                    self.job_id,
                    self.job.name.clone(),
                    memory_limit_bytes,
                )?;
            }
        }

        Ok(())
    }

    /// Set the signal and the grace period for the processes that the job leaves behind when
    /// it exits by itself: they get `grace` to finish, then `signal_name`, then SIGKILL after
    /// another `grace`. Defaults to SIGTERM and 30 seconds.
    pub fn set_termination(&mut self, signal_name: &str, grace: Duration) {
        self.stop_signal = signal_name.to_string();
        self.stop_grace = grace;
    }

    pub fn check_status(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        self.check_status_with(&mut ProcessTable::default())
    }

    /// [`check_status()`] for a caller that checks several jobs in one pass.
    pub fn check_status_with(
        &mut self,
        processes: &mut ProcessTable,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if !self.is_running || self.handle.is_none() {
            return Ok(());
        }

        self.reap()?;
        self.signal_escaped_descendants(processes);

        // Check the tree before sending a signal: once the job process is reaped and its
        // group is empty, the group ID can be given to another process.
        if self.exit_code.is_none() || self.tree_is_alive(processes) {
            let now = Instant::now();
            // The job exited by itself and left processes behind, for example one that
            // still writes its output. They get the grace period to finish.
            if self.exit_code.is_some() && self.teardown.reason.is_none() {
                let exited_at = *self.teardown.exited_at.get_or_insert(now);
                if !self.teardown.leftovers_stopped && now >= exited_at + self.stop_grace {
                    info!(
                        "Job exited but left processes running, stopping them workflow_id={} job_id={}",
                        self.workflow_id.unwrap_or(0),
                        self.job_id
                    );
                    let (signal_name, grace) = (self.stop_signal.clone(), self.stop_grace);
                    self.stop_leftovers(&signal_name, Some(grace));
                }
            }
            if self.teardown.killed_at.is_none()
                && self.teardown.kill_at.is_some_and(|kill_at| now >= kill_at)
            {
                self.kill_tree();
            }
            self.signal_escaped_descendants(processes);
            if self.exit_code.is_some() || self.teardown.killed_at.is_some() {
                self.teardown.checks += 1;
            }
            if self
                .killed_for()
                .is_some_and(|killed_for| killed_for >= STOP_WARN_INTERVAL)
                && self
                    .teardown
                    .warned_at
                    .is_none_or(|warned_at| warned_at.elapsed() >= STOP_WARN_INTERVAL)
            {
                self.teardown.warned_at = Some(Instant::now());
                warn!(
                    "Processes of job are still running after SIGKILL, job is not complete workflow_id={} job_id={}",
                    self.workflow_id.unwrap_or(0),
                    self.job_id
                );
            }
            return Ok(());
        }
        let return_code = self
            .exit_code
            .expect("A job whose process tree is gone has a return code");

        // A job that was stopped and exited with a non-zero code is Terminated, not Failed.
        let status = if return_code == 0 {
            JobStatus::Completed
        } else if self.teardown.reason.is_some() {
            JobStatus::Terminated
        } else {
            JobStatus::Failed
        };
        self.handle_completion(return_code, status)
    }

    /// Record the return code of the job process if it has exited.
    fn reap(&mut self) -> std::io::Result<()> {
        if self.exit_code.is_none()
            && let Some(ref mut child) = self.handle
            && let Some(exit_status) = child.try_wait()?
        {
            self.exit_code = Some(exit_status_to_return_code(&exit_status));
        }
        Ok(())
    }

    /// Stop the job and everything it started. Does not block.
    ///
    /// Sends `signal_name` to the process tree and sets the deadline for SIGKILL to `grace`
    /// from now. A `grace` of zero sends SIGKILL at once; `None` never sends it. Call
    /// [`check_status()`] until `is_complete` is set, which happens when no process of the
    /// tree is left. [`next_stop_check()`] tells when to call it.
    ///
    /// A second request only brings the deadline forward. A job that already exited by itself
    /// keeps its own result; the request stops what it left behind.
    pub fn request_stop(&mut self, reason: StopReason, signal_name: &str, grace: Option<Duration>) {
        self.request_stop_with(reason, signal_name, grace, &mut ProcessTable::default());
    }

    /// [`request_stop()`] for a caller that stops several jobs in one pass.
    pub fn request_stop_with(
        &mut self,
        reason: StopReason,
        signal_name: &str,
        grace: Option<Duration>,
        processes: &mut ProcessTable,
    ) {
        if !self.is_running {
            return;
        }
        if let Err(e) = self.reap() {
            warn!(
                "Failed to check job before stopping it workflow_id={} job_id={}: {}",
                self.workflow_id.unwrap_or(0),
                self.job_id,
                e
            );
        }
        if self.exit_code.is_some() && self.teardown.reason.is_none() {
            // The group ID of a job whose tree is gone can belong to another process.
            if self.tree_is_alive(processes) {
                self.stop_leftovers(signal_name, grace);
            }
            return;
        }
        let kill_at = grace.map(|grace| Instant::now() + grace);
        if self.teardown.reason.is_some() {
            self.teardown.kill_at = earliest(self.teardown.kill_at, kill_at);
            return;
        }

        info!(
            "Job stopping workflow_id={} job_id={} reason={:?} signal={} grace={:?}",
            self.workflow_id.unwrap_or(0),
            self.job_id,
            reason,
            signal_name,
            grace
        );
        self.teardown.reason = Some(reason);
        if grace.is_some_and(|grace| grace.is_zero()) {
            self.kill_tree();
        } else {
            self.teardown.kill_at = kill_at;
            self.signal_tree(signal_name);
        }
    }

    /// Stop the processes that a job left behind when it exited by itself. Sends
    /// `signal_name` once, and SIGKILL after `grace`.
    fn stop_leftovers(&mut self, signal_name: &str, grace: Option<Duration>) {
        let first = !std::mem::replace(&mut self.teardown.leftovers_stopped, true);
        if grace.is_some_and(|grace| grace.is_zero()) {
            if self.teardown.killed_at.is_none() {
                self.kill_tree();
            }
            return;
        }
        if first {
            self.signal_tree(signal_name);
        }
        let kill_at = grace.map(|grace| Instant::now() + grace);
        self.teardown.kill_at = earliest(self.teardown.kill_at, kill_at);
    }

    /// Why the job was stopped, if [`request_stop()`] stopped it.
    pub fn stop_reason(&self) -> Option<StopReason> {
        self.teardown.reason
    }

    /// True if the job did not exit on the termination signal and was sent SIGKILL.
    pub fn was_force_killed(&self) -> bool {
        self.teardown.force_killed
    }

    /// How long ago SIGKILL was sent to the process tree.
    pub fn killed_for(&self) -> Option<Duration> {
        self.teardown.killed_at.map(|killed_at| killed_at.elapsed())
    }

    /// How long to wait before the next [`check_status()`], or `None` if nothing is due.
    ///
    /// The exit of the job process is announced by SIGCHLD. The SIGKILL deadline and the
    /// exit of the other processes of the tree are not, so they need a timer.
    pub fn next_stop_check(&self) -> Option<Duration> {
        if !self.is_running {
            return None;
        }
        if self.teardown.escaped_signal.is_some() {
            return Some(Duration::ZERO);
        }
        if self.exit_code.is_some() || self.teardown.killed_at.is_some() {
            let backoff = STOP_CHECK_MIN.saturating_mul(1 << self.teardown.checks.min(16));
            return Some(backoff.min(STOP_CHECK_MAX));
        }
        self.teardown
            .kill_at
            .map(|kill_at| kill_at.saturating_duration_since(Instant::now()))
    }

    /// Send SIGKILL to the process tree.
    fn kill_tree(&mut self) {
        if self.exit_code.is_none() {
            self.teardown.force_killed = true;
        }
        self.teardown.killed_at = Some(Instant::now());
        self.signal_tree("SIGKILL");
    }

    /// Send a signal to the job's process group. The descendants outside of the group get it
    /// from [`Self::signal_escaped_descendants`] at the next check.
    fn signal_tree(&mut self, signal_name: &str) {
        // `send_signal` warns when the termination signal is SIGKILL; this is not that case.
        let sent = if signal_name == "SIGKILL" {
            self.send_sigkill()
        } else {
            self.send_signal(signal_name)
        };
        if let Err(e) = sent {
            warn!(
                "Failed to send signal={} workflow_id={} job_id={} error={}",
                signal_name,
                self.workflow_id.unwrap_or(0),
                self.job_id,
                e
            );
        }
        #[cfg(unix)]
        {
            self.teardown.escaped_signal =
                Some(signal_number(signal_name).unwrap_or(libc::SIGTERM));
        }
    }

    /// Send the signal that the process group got to the descendants outside of it.
    ///
    /// The group is signaled first, which needs no process table: a runner that stops many
    /// jobs reaches all of them without delay. Finding the descendants needs the table, so
    /// it is left to the next check, where all jobs of the pass share one table.
    #[cfg(unix)]
    fn signal_escaped_descendants(&mut self, processes: &mut ProcessTable) {
        let Some(signal) = self.teardown.escaped_signal.take() else {
            return;
        };
        self.find_escaped_descendants(processes);
        for pid in self.teardown.escaped.keys() {
            // A descendant that exited since the processes were listed fails here.
            unsafe { libc::kill(*pid as libc::pid_t, signal) };
        }
    }

    /// Without process groups only the job process is tracked.
    #[cfg(not(unix))]
    fn signal_escaped_descendants(&mut self, _processes: &mut ProcessTable) {}

    /// Record the descendants of the job that are not in its process group.
    ///
    /// They are the other members of the job's session, which a process keeps when its
    /// parent exits, and the processes found by following parent PIDs from the job process
    /// and from the descendants recorded earlier, which also finds a process that started a
    /// session of its own, as long as its parent is running. This runs right after the group
    /// was signaled, so such a process is found only if its parent outlives the signal for
    /// a moment, as a launcher that shuts its children down does.
    #[cfg(unix)]
    fn find_escaped_descendants(&mut self, processes: &mut ProcessTable) {
        use sysinfo::Pid;

        let (Some(pgid), Some(job_pid)) = (self.pgid, self.pid) else {
            return;
        };
        let snapshot = processes.snapshot();
        let sys = &snapshot.sys;
        self.teardown.escaped.retain(|pid, start_time| {
            sys.process(Pid::from_u32(*pid))
                .is_some_and(|process| process.start_time() == *start_time)
        });

        let mut roots: Vec<Pid> = self
            .teardown
            .escaped
            .keys()
            .map(|pid| Pid::from_u32(*pid))
            .collect();
        // A reaped job process is not a root: its PID may belong to another process by now.
        if self.exit_code.is_none() {
            roots.push(Pid::from_u32(job_pid));
        }
        let mut candidates = crate::client::resource_monitor::process_tree_pids(&roots, sys);
        // The job process leads its session, so the session ID is its PID.
        // ponytail: an ID is reserved only while its session has a member. If the session is
        // empty and the PID was given to a process that started a session of its own, that
        // session is taken for the job's. Compare start times if this ever happens.
        candidates.extend(snapshot.sessions.get(&pgid).into_iter().flatten());
        for pid in candidates {
            let Some(process) = sys.process(pid) else {
                continue;
            };
            let pid = pid.as_u32();
            let process_pgid = unsafe { libc::getpgid(pid as libc::pid_t) };
            if pid != job_pid && process_pgid != -1 && process_pgid != pgid {
                self.teardown.escaped.insert(pid, process.start_time());
            }
        }
    }

    /// True if a process of the job's group, or a recorded descendant outside of it, is
    /// running. Call it only after the job process was reaped.
    ///
    /// A zombie does not count. When a job is killed, its descendants become zombies until
    /// their new parent reaps them, and a parent that never does (a runner that is PID 1 in
    /// a container) must not keep the job from completing.
    #[cfg(unix)]
    fn tree_is_alive(&mut self, processes: &mut ProcessTable) -> bool {
        use sysinfo::{Pid, ProcessStatus};

        // The probe also succeeds for a group of zombies. The group ID stays reserved while
        // the group has a member, so it cannot match another group.
        let group = self.pgid.filter(|pgid| {
            let exists = unsafe { libc::kill(-pgid, 0) } == 0;
            exists || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
        });
        if group.is_none() && self.teardown.escaped.is_empty() {
            return false;
        }
        let snapshot = processes.snapshot();
        self.teardown.escaped.retain(|pid, start_time| {
            snapshot
                .sys
                .process(Pid::from_u32(*pid))
                .is_some_and(|process| {
                    process.start_time() == *start_time && process.status() != ProcessStatus::Zombie
                })
        });
        group.is_some_and(|pgid| snapshot.running_groups.contains(&pgid))
            || !self.teardown.escaped.is_empty()
    }

    /// Without process groups only the job process is tracked.
    #[cfg(not(unix))]
    fn tree_is_alive(&mut self, _processes: &mut ProcessTable) -> bool {
        false
    }

    /// Get the result of the completed job as a ResultModel.
    pub fn get_result(
        &self,
        run_id: i64,
        attempt_id: i64,
        compute_node_id: i64,
        resource_monitor: Option<&ResourceMonitor>,
    ) -> ResultModel {
        assert!(self.is_complete, "Job is not yet complete");
        let timestamp = self
            .completion_time
            .expect("A completed job must have a completion_time");
        let timestamp_str = timestamp.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();

        // Get resource metrics if monitoring is enabled.
        // stop_monitoring() sends a command to the monitoring thread and waits for it to
        // return the collected metrics via a response channel.
        let (peak_mem, avg_mem, peak_cpu, avg_cpu) = if let Some(monitor) = resource_monitor
            && monitor.jobs_enabled()
        {
            if let Some(pid) = self.pid {
                if let Some(metrics) = monitor.stop_monitoring(pid) {
                    (
                        Some(metrics.peak_memory_bytes as i64),
                        Some(metrics.avg_memory_bytes as i64),
                        Some(metrics.peak_cpu_percent),
                        Some(metrics.avg_cpu_percent),
                    )
                } else {
                    (None, None, None, None)
                }
            } else {
                (None, None, None, None)
            }
        } else {
            (None, None, None, None)
        };

        let mut result = ResultModel::new(
            self.job_id,
            self.job.workflow_id,
            run_id,
            attempt_id,
            compute_node_id,
            self.return_code
                .expect("A completed job must have a return code"),
            self.exec_time_s / 60.0,
            timestamp_str,
            self.status,
        );

        // Set resource metrics
        result.peak_memory_bytes = peak_mem;
        result.avg_memory_bytes = avg_mem;
        result.peak_cpu_percent = peak_cpu;
        result.avg_cpu_percent = avg_cpu;

        result
    }

    /// Returns the Slurm accounting stats collected for this job step, if any.
    /// Only populated when the job ran inside a Slurm allocation and sacct succeeded.
    pub fn take_slurm_stats(&mut self) -> Option<SlurmStatsModel> {
        self.slurm_stats.take()
    }

    /// Immediately kills the job process using SIGKILL.
    ///
    /// This method sends SIGKILL to the process, which cannot be caught or ignored.
    /// The process will be terminated immediately without any cleanup. Use this for
    /// jobs that don't support graceful termination.
    ///
    /// **Note**: This method does not wait for the process to exit. Call
    /// [`wait_for_completion()`] afterwards to wait for the process and capture its exit code.
    ///
    /// # Example
    ///
    /// ```ignore
    /// async_cmd.cancel()?;
    /// let exit_code = async_cmd.wait_for_completion()?;
    /// ```
    pub fn cancel(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        #[cfg(unix)]
        return self.send_sigkill();
        #[cfg(not(unix))]
        {
            if let Some(ref mut child) = self.handle {
                child.kill()?;
            }
            Ok(())
        }
    }

    /// Send a signal to the job: to its process group if it has one, else to the job process.
    #[cfg(unix)]
    fn signal_job(
        &self,
        signal: libc::c_int,
        signal_name: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some(pid) = self.handle.as_ref().map(|child| child.id()) else {
            return Ok(());
        };
        // A negative PID addresses the process group.
        let target = match self.pgid {
            Some(pgid) => -pgid,
            // The PID of a reaped process may belong to another process by now.
            None if self.exit_code.is_some() => return Ok(()),
            None => pid as libc::pid_t,
        };
        debug!(
            "Sending {} to job {} (PID {})",
            signal_name, self.job_id, pid
        );
        if unsafe { libc::kill(target, signal) } != 0 {
            let err = std::io::Error::last_os_error();
            // ESRCH: every process of the job is already gone.
            if err.raw_os_error() != Some(libc::ESRCH) {
                return Err(format!(
                    "Failed to send {} to job {} (PID {}): {}",
                    signal_name, self.job_id, pid, err
                )
                .into());
            }
        }
        Ok(())
    }

    /// Sends SIGTERM to the process for graceful termination (Unix only).
    ///
    /// SIGTERM is a signal that requests the process to terminate gracefully. Well-behaved
    /// processes should catch this signal and perform cleanup (save state, flush buffers,
    /// release resources) before exiting.
    ///
    /// **Note**: This method does not wait for the process to exit. Call
    /// [`wait_for_completion()`] afterwards to wait for the process and capture its exit code.
    ///
    /// # Platform Behavior
    ///
    /// - **Unix**: Sends SIGTERM via `libc::kill()`, to the job's process group if it has one
    /// - **Windows/Other**: Falls back to `kill()` (SIGKILL equivalent)
    ///
    /// # Example
    ///
    /// ```ignore
    /// async_cmd.send_sigterm()?;
    /// let exit_code = async_cmd.wait_for_completion()?;
    /// // exit_code will be 143 (128 + 15) if killed by SIGTERM on Unix
    /// ```
    #[cfg(unix)]
    pub fn send_sigterm(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        self.signal_job(libc::SIGTERM, "SIGTERM")
    }

    /// Sends a termination signal to the process (non-Unix fallback).
    ///
    /// On non-Unix systems (Windows, etc.), SIGTERM is not available, so this method
    /// falls back to immediately killing the process. Jobs running on these platforms
    /// will not have an opportunity for graceful cleanup.
    ///
    /// **Note**: This method does not wait for the process to exit. Call
    /// [`wait_for_completion()`] afterwards to wait for the process and capture its exit code.
    #[cfg(not(unix))]
    pub fn send_sigterm(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        if let Some(ref mut child) = self.handle {
            debug!(
                "Sending kill signal to job {} (SIGTERM not available on this platform)",
                self.job_id
            );
            child.kill()?;
        }
        Ok(())
    }

    /// Requests graceful termination of the job by sending SIGTERM.
    ///
    /// This is an alias for [`send_sigterm()`]. Use this method when you want to give
    /// the job process an opportunity to clean up before exiting.
    ///
    /// **Note**: This method does not wait for the process to exit. Call
    /// [`wait_for_completion()`] afterwards to wait for the process and capture its exit code.
    ///
    /// # Graceful Shutdown Flow
    ///
    /// 1. Call `terminate()` to send SIGTERM
    /// 2. The process catches SIGTERM and performs cleanup
    /// 3. Call `wait_for_completion()` to wait for exit and get the exit code
    ///
    /// # Example
    ///
    /// ```ignore
    /// // Graceful termination
    /// async_cmd.terminate()?;
    /// let exit_code = async_cmd.wait_for_completion()?;
    /// assert!(async_cmd.is_complete);
    /// ```
    pub fn terminate(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        self.send_sigterm()
    }

    /// Sends a configurable termination signal to the process (Unix only).
    ///
    /// Signal names can be: "SIGTERM", "SIGINT", "SIGUSR1", "SIGUSR2", "SIGHUP", "SIGKILL".
    /// Unknown signals default to SIGTERM.
    ///
    /// **Warning**: Using "SIGKILL" bypasses graceful shutdown entirely. Jobs will not
    /// have a chance to checkpoint or clean up. Prefer "SIGTERM" for graceful termination.
    ///
    /// **Note**: This method does not wait for the process to exit. Call
    /// [`wait_for_completion()`] afterwards to wait for the process and capture its exit code.
    #[cfg(unix)]
    pub fn send_signal(&mut self, signal_name: &str) -> Result<(), Box<dyn std::error::Error>> {
        let signal = signal_number(signal_name).unwrap_or_else(|| {
            warn!(
                "Unknown signal '{}', defaulting to SIGTERM for job {}",
                signal_name, self.job_id
            );
            libc::SIGTERM
        });
        if signal == libc::SIGKILL {
            warn!(
                "Using SIGKILL as termination signal for job {} - jobs will not have a chance to checkpoint or clean up",
                self.job_id
            );
        }
        self.signal_job(signal, signal_name)
    }

    /// Sends a configurable termination signal to the process (non-Unix fallback).
    ///
    /// On non-Unix systems, all signals result in immediate process termination.
    #[cfg(not(unix))]
    pub fn send_signal(&mut self, signal_name: &str) -> Result<(), Box<dyn std::error::Error>> {
        debug!(
            "send_signal({}) falling back to kill on non-Unix for job {}",
            signal_name, self.job_id
        );
        self.cancel()
    }

    /// Sends SIGKILL to immediately terminate the process (Unix only).
    ///
    /// This is a forceful termination that cannot be caught or ignored by the process.
    /// Use this as a last resort after graceful termination has failed.
    #[cfg(unix)]
    pub fn send_sigkill(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        self.signal_job(libc::SIGKILL, "SIGKILL")
    }

    /// Sends SIGKILL to immediately terminate the process (non-Unix fallback).
    #[cfg(not(unix))]
    pub fn send_sigkill(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        self.cancel()
    }

    // Force the job to completion with a return code and status. Does not send anything
    // to the process.
    // pub fn force_complete(mut self, return_code: i64, status: JobStatus) -> Result<(), Box<dyn std::error::Error>>  {
    //     match self.handle_completion(return_code, status) {
    //         Ok(_) => Ok(()),
    //         Err(e) => Err(e),
    //     }
    // }

    /// Perform cleanup operations after the command has completed.
    fn handle_completion(
        &mut self,
        return_code: i64,
        status: JobStatus,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if let Some(ref mut child) = self.handle {
            child.kill()?;
            child.wait()?;
        }
        self.is_running = false;
        self.is_complete = true;
        self.completion_time = Some(Utc::now());
        self.exec_time_s =
            (self.completion_time.unwrap() - self.start_time).num_milliseconds() as f64 / 1000.0;
        self.status = status;
        self.return_code = Some(return_code);
        self.handle = None;

        // Collect Slurm accounting stats via sacct when running inside an allocation.
        // Note: collect_sacct_stats is synchronous and may delay this polling cycle: it sleeps
        // 5 seconds between retry attempts (up to 6 attempts, worst-case ~25 seconds) when the
        // Slurm accounting daemon hasn't written the step record yet.
        if let (Ok(slurm_job_id), Some(step_name)) =
            (std::env::var("SLURM_JOB_ID"), self.step_name.as_deref())
        {
            info!(
                "Collecting sacct stats for workflow_id={} job_id={} step={}",
                self.workflow_id.unwrap_or(0),
                self.job_id,
                step_name
            );
            if let Some(stats) = collect_sacct_stats(&slurm_job_id, step_name)
                && let (Some(workflow_id), Some(run_id), Some(attempt_id)) =
                    (self.workflow_id, self.run_id, self.attempt_id)
            {
                // Override the return code based on sacct State.
                // When Slurm's cgroup OOM-kills a step, srun exits with code 1
                // and sacct ExitCode is 0:125 — neither produces the conventional
                // 137 (128+SIGKILL) that recovery heuristics check. The sacct State
                // field reliably reports OUT_OF_MEMORY / TIMEOUT.
                //
                // TIMEOUT is only overridden when the process did not exit cleanly
                // (return_code != 0). When the process handled SIGTERM (from
                // --signal) and exited 0, we keep the successful result even though
                // sacct may report State=TIMEOUT for the step.
                //
                // TIMEOUT maps to Terminated (system-initiated kill due to walltime)
                // rather than Failed (job error), matching the old behaviour where
                // the runner would send SIGTERM before the allocation expired.
                if let Some(ref state) = stats.state {
                    let override_rc = match state.as_str() {
                        "OUT_OF_MEMORY" => Some((137i64, JobStatus::Failed)),
                        "TIMEOUT" if return_code != 0 => Some((152i64, JobStatus::Terminated)),
                        _ => None,
                    };
                    if let Some((sacct_rc, sacct_status)) = override_rc {
                        info!(
                            "Overriding srun return_code {} with {} (sacct State={}) for \
                             workflow_id={} job_id={} step={}",
                            return_code, sacct_rc, state, workflow_id, self.job_id, step_name
                        );
                        self.return_code = Some(sacct_rc);
                        self.status = sacct_status;
                    }
                }

                let mut slurm_stats =
                    SlurmStatsModel::new(workflow_id, self.job_id, run_id, attempt_id);
                slurm_stats.slurm_job_id = Some(slurm_job_id);
                slurm_stats.max_rss_bytes = stats.max_rss_bytes;
                slurm_stats.max_vm_size_bytes = stats.max_vm_size_bytes;
                slurm_stats.max_disk_read_bytes = stats.max_disk_read_bytes;
                slurm_stats.max_disk_write_bytes = stats.max_disk_write_bytes;
                slurm_stats.ave_cpu_seconds = stats.ave_cpu_seconds;
                slurm_stats.node_list = stats.node_list;
                info!(
                    "Sacct stats collected workflow_id={} job_id={} step={}",
                    workflow_id, self.job_id, step_name
                );
                self.slurm_stats = Some(slurm_stats);
            }
        }

        Ok(())
    }

    /// Return the job ID.
    #[allow(dead_code)]
    pub fn get_job_id(&self) -> i64 {
        self.job.id.expect("Job ID must be set")
    }

    /// Process ID of the job, once `start()` has spawned it. In Slurm mode this
    /// is the PID of the `srun` process, not of the job itself, which runs
    /// under slurmstepd.
    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    // pub fn get_exec_time_minutes(&self) -> f64 {
    //     self.exec_time_s / 60.0
    // }

    /// Waits for the process to exit and returns its exit code.
    ///
    /// This method blocks until the process exits. It should be called after
    /// [`terminate()`] or [`cancel()`] to wait for the process to finish and
    /// capture its exit code. Processes the job left behind in its process group are sent
    /// SIGKILL; the method does not wait for them.
    ///
    /// After this method returns, the job is marked as complete with status
    /// `JobStatus::Completed` (if exit code is 0) or `JobStatus::Terminated`
    /// (if exit code is non-zero).
    ///
    /// # Returns
    ///
    /// - **Positive value**: Normal exit code from the process
    /// - **128 + signal** (POSIX convention): Signal number that killed the process (e.g., 137 for SIGKILL, 143 for SIGTERM)
    /// - **-1**: Unknown exit status
    ///
    /// # Example
    ///
    /// ```ignore
    /// async_cmd.terminate()?;  // Send SIGTERM
    /// let exit_code = async_cmd.wait_for_completion()?;
    ///
    /// if exit_code == 0 {
    ///     println!("Job exited normally");
    /// } else if exit_code > 128 {
    ///     println!("Job killed by signal {}", exit_code - 128);
    /// } else {
    ///     println!("Job exited with error code {}", exit_code);
    /// }
    /// ```
    pub fn wait_for_completion(&mut self) -> Result<i64, Box<dyn std::error::Error>> {
        let exit_code = if let Some(exit_code) = self.exit_code {
            exit_code
        } else if let Some(ref mut child) = self.handle {
            // If we have issues with the process hanging, we could try_wait
            // with a timeout.
            let exit_status = child.wait()?;
            exit_status_to_return_code(&exit_status)
        } else {
            -1
        };
        if self.handle.is_some() {
            self.exit_code = Some(exit_code);
            let mut processes = ProcessTable::default();
            if self.tree_is_alive(&mut processes) {
                self.kill_tree();
                self.signal_escaped_descendants(&mut processes);
            }
        }

        // Jobs that exited cleanly (rc=0) handled termination gracefully - mark as Completed.
        // Jobs that crashed or were force-killed get Terminated status.
        let status = if exit_code == 0 {
            JobStatus::Completed
        } else {
            JobStatus::Terminated
        };
        self.handle_completion(exit_code, status)?;
        Ok(exit_code)
    }
}

/// Slurm accounting stats collected from `sacct` after step completion.
struct SacctStats {
    max_rss_bytes: Option<i64>,
    max_vm_size_bytes: Option<i64>,
    max_disk_read_bytes: Option<i64>,
    max_disk_write_bytes: Option<i64>,
    ave_cpu_seconds: Option<f64>,
    node_list: Option<String>,
    /// Slurm step state (e.g. "COMPLETED", "OUT_OF_MEMORY", "TIMEOUT", "FAILED").
    /// When Slurm's cgroup OOM-kills a step, the ExitCode is often `0:0` and `srun`
    /// exits with code 1, losing the OOM signal. The State field is the reliable way
    /// to detect OOM kills and timeouts.
    state: Option<String>,
}

/// Convert a `std::process::ExitStatus` to a return code.
///
/// On Unix, `ExitStatus::code()` returns `None` when the process was killed by a signal
/// (e.g. OOM kill sends SIGKILL = 9, Slurm time-limit sends SIGTERM = 15). The standard
/// shell convention encodes signal deaths as `128 + signal`, so SIGKILL → 137, which is
/// what the recovery heuristics check for OOM detection.  Falling back to `-1` would lose
/// this information and prevent correct OOM/timeout classification.
fn exit_status_to_return_code(status: &std::process::ExitStatus) -> i64 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(code) = status.code() {
            return code as i64;
        }
        // Killed by signal — encode as 128 + signal (POSIX shell convention)
        if let Some(signal) = status.signal() {
            return 128 + signal as i64;
        }
        -1
    }
    #[cfg(not(unix))]
    {
        status.code().unwrap_or(-1) as i64
    }
}

/// Call `sacct` after a job step exits to collect Slurm accounting data.
///
/// `slurmdbd` often does not commit the step record immediately after the step exits, so this
/// function retries up to `MAX_SACCT_ATTEMPTS` times with a short sleep between each attempt.
/// Returns `None` if sacct is unavailable, returns no data for the step after all retries, or
/// the output cannot be parsed. This is a best-effort call — failures are logged at debug level
/// and do not affect job result reporting.
fn collect_sacct_stats(slurm_job_id: &str, step_name: &str) -> Option<SacctStats> {
    const MAX_SACCT_ATTEMPTS: u32 = 6;
    const SACCT_RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(5);

    // Allow tests to substitute a fake sacct binary via TORC_FAKE_SACCT.
    let sacct_binary = std::env::var("TORC_FAKE_SACCT").unwrap_or_else(|_| "sacct".to_string());

    for attempt in 1..=MAX_SACCT_ATTEMPTS {
        // slurmdbd may not have written the step record yet; wait before retries.
        if attempt > 1 {
            std::thread::sleep(SACCT_RETRY_DELAY);
        }

        let mut sacct_cmd = std::process::Command::new(&sacct_binary);
        sacct_cmd.args([
            "-j",
            slurm_job_id,
            // sacct -j <jobid> already returns all step records (allocation, batch, srun
            // steps) for the specified job without any extra flag.
            "--format",
            // JobName is first so we can filter by step name in code — more reliable than
            // sacct's --name flag, which on some Slurm versions matches the allocation name
            // rather than the step name.
            "JobName,MaxRSS,MaxVMSize,MaxDiskRead,MaxDiskWrite,AveCPU,NodeList,State",
            "-P", // pipe-separated output
            "-n", // no header
        ]);
        debug!(
            "sacct command for step {} (attempt {}/{}): {:?}",
            step_name, attempt, MAX_SACCT_ATTEMPTS, sacct_cmd
        );
        let output = sacct_cmd.output();

        let output = match output {
            Ok(o) => o,
            Err(e) => {
                debug!(
                    "sacct not available or failed for step {}: {}",
                    step_name, e
                );
                return None;
            }
        };

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if attempt < MAX_SACCT_ATTEMPTS {
                debug!(
                    "sacct returned non-zero exit code for step {} (attempt {}/{}): {}",
                    step_name,
                    attempt,
                    MAX_SACCT_ATTEMPTS,
                    stderr.trim()
                );
                continue;
            } else {
                warn!(
                    "sacct returned non-zero exit code for step {} after {} attempts: {}",
                    step_name,
                    MAX_SACCT_ATTEMPTS,
                    stderr.trim()
                );
                return None;
            }
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        debug!(
            "sacct output for step {} (attempt {}/{}): {:?}",
            step_name,
            attempt,
            MAX_SACCT_ATTEMPTS,
            stdout.as_ref()
        );
        // sacct returns one row per step (and one for the allocation itself).
        // Match by JobName only — do NOT also require non-empty memory fields: clusters
        // without cgroup memory accounting return an otherwise valid step row with empty
        // memory columns, and filtering those out causes all retries to fail silently.
        let line = stdout.lines().find(|l| {
            let fields: Vec<&str> = l.split('|').collect();
            fields.len() >= 2 && fields[0].trim() == step_name
        });

        match line {
            Some(line) => {
                let stats = parse_sacct_line(line, step_name);
                // The step row can appear with node_list populated but MaxRSS/AveCPU still
                // empty while slurmdbd is committing the accounting data asynchronously.
                // Retry if we have no useful data yet, rather than returning empty stats.
                let has_data = stats
                    .as_ref()
                    .is_some_and(|s| s.max_rss_bytes.is_some() || s.ave_cpu_seconds.is_some());
                if has_data || attempt == MAX_SACCT_ATTEMPTS {
                    return stats;
                }
                debug!(
                    "sacct row for step {} found but data fields are empty (attempt {}/{}), retrying",
                    step_name, attempt, MAX_SACCT_ATTEMPTS
                );
            }
            None => {
                if attempt < MAX_SACCT_ATTEMPTS {
                    debug!(
                        "sacct has no record for step {} yet (attempt {}/{}), retrying",
                        step_name, attempt, MAX_SACCT_ATTEMPTS
                    );
                } else {
                    warn!(
                        "sacct has no record for step {} after {} attempts; \
                         raw sacct output: {:?}",
                        step_name,
                        MAX_SACCT_ATTEMPTS,
                        stdout.as_ref()
                    );
                }
            }
        }
    }
    None
}

/// Parse a single pipe-separated `sacct` output line into a [`SacctStats`].
///
/// Expected format (8 fields): `JobName|MaxRSS|MaxVMSize|MaxDiskRead|MaxDiskWrite|AveCPU|NodeList|State`
fn parse_sacct_line(line: &str, step_name: &str) -> Option<SacctStats> {
    let fields: Vec<&str> = line.split('|').collect();
    if fields.len() < 7 {
        debug!(
            "sacct output for step {} has fewer than 7 fields: {:?}",
            step_name, fields
        );
        return None;
    }

    debug!(
        "sacct stats for step {}: MaxRSS={} MaxVMSize={} MaxDiskRead={} MaxDiskWrite={} AveCPU={} NodeList={} State={}",
        step_name,
        fields[1],
        fields[2],
        fields[3],
        fields[4],
        fields[5],
        fields[6],
        fields.get(7).unwrap_or(&"")
    );

    let node_list = {
        let v = fields[6].trim();
        if v.is_empty() {
            None
        } else {
            Some(v.to_string())
        }
    };

    let state = fields.get(7).and_then(|s| {
        let s = s.trim();
        if s.is_empty() {
            None
        } else {
            Some(s.to_string())
        }
    });

    Some(SacctStats {
        max_rss_bytes: parse_slurm_memory(fields[1]),
        max_vm_size_bytes: parse_slurm_memory(fields[2]),
        max_disk_read_bytes: parse_slurm_memory(fields[3]),
        max_disk_write_bytes: parse_slurm_memory(fields[4]),
        ave_cpu_seconds: parse_slurm_cpu_time(fields[5]),
        node_list,
        state,
    })
}

impl Drop for AsyncCliCommand {
    fn drop(&mut self) {
        if self.is_running {
            error!(
                "Job is being dropped while running. Terminating job {}",
                self.get_job_id()
            );
            if self.pgid.is_some() {
                // Nobody is left to send SIGKILL after a grace period, so send it now.
                let mut processes = ProcessTable::default();
                if self.exit_code.is_none() || self.tree_is_alive(&mut processes) {
                    self.kill_tree();
                    self.signal_escaped_descendants(&mut processes);
                }
            } else {
                let _ = self.terminate();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_sacct_line_with_state() {
        let line = "step1|1024K|2048K|512K|256K|00:01:30|node01|COMPLETED";
        let stats = parse_sacct_line(line, "step1").unwrap();
        assert_eq!(stats.state, Some("COMPLETED".to_string()));
        assert_eq!(stats.max_rss_bytes, Some(1024 * 1024));
        assert_eq!(stats.node_list, Some("node01".to_string()));
    }

    #[test]
    fn test_parse_sacct_line_out_of_memory_state() {
        let line = "step1|0|0|0|0|00:00:00|node01|OUT_OF_MEMORY";
        let stats = parse_sacct_line(line, "step1").unwrap();
        assert_eq!(stats.state, Some("OUT_OF_MEMORY".to_string()));
    }

    #[test]
    fn test_parse_sacct_line_timeout_state() {
        let line = "step1|512K|1024K|0|0|00:05:00|node01|TIMEOUT";
        let stats = parse_sacct_line(line, "step1").unwrap();
        assert_eq!(stats.state, Some("TIMEOUT".to_string()));
    }

    #[test]
    fn test_parse_sacct_line_failed_state() {
        let line = "step1|512K|1024K|0|0|00:05:00|node01|FAILED";
        let stats = parse_sacct_line(line, "step1").unwrap();
        assert_eq!(stats.state, Some("FAILED".to_string()));
    }

    #[test]
    fn test_parse_sacct_line_missing_state_field() {
        // Only 7 fields (no State column) — should still parse successfully
        let line = "step1|1024K|2048K|512K|256K|00:01:30|node01";
        let stats = parse_sacct_line(line, "step1").unwrap();
        assert_eq!(stats.state, None);
        assert_eq!(stats.max_rss_bytes, Some(1024 * 1024));
    }

    #[test]
    fn test_parse_sacct_line_empty_state() {
        let line = "step1|1024K|2048K|512K|256K|00:01:30|node01|";
        let stats = parse_sacct_line(line, "step1").unwrap();
        assert_eq!(stats.state, None);
    }

    #[test]
    fn test_parse_sacct_line_step_name_is_for_logging_only() {
        // parse_sacct_line doesn't filter by step name — the caller (collect_sacct_stats) does.
        // The step_name parameter is only used for debug log messages.
        let line = "other_step|1024K|2048K|512K|256K|00:01:30|node01|COMPLETED";
        let stats = parse_sacct_line(line, "step1");
        assert!(stats.is_some());
    }

    #[test]
    fn test_parse_sacct_line_too_few_fields() {
        let line = "step1|1024K|2048K";
        let stats = parse_sacct_line(line, "step1");
        assert!(stats.is_none());
    }

    #[test]
    fn test_build_command_string_keeps_single_line_wrapper_compatible() {
        let command = build_command_string(Some("bash setup.sh"), "python run.py");
        assert_eq!(command, "bash setup.sh python run.py");
    }

    #[test]
    fn test_build_command_string_uses_newline_for_multi_line_prelude() {
        let command = build_command_string(Some("#!/bin/bash\necho preflight"), "python run.py");
        assert_eq!(command, "#!/bin/bash\necho preflight\npython run.py");
    }

    #[test]
    fn test_build_command_string_ignores_empty_prelude() {
        let command = build_command_string(Some("   "), "python run.py");
        assert_eq!(command, "python run.py");
    }
}
