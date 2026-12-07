use crate::client::slurm_utils::{parse_slurm_cpu_time, parse_slurm_memory};
use log::{debug, error, info, warn};
use rusqlite::{Connection, Params, Result as SqliteResult, Transaction};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use sysinfo::{
    CpuRefreshKind, MemoryRefreshKind, Pid, ProcessRefreshKind, ProcessesToUpdate, RefreshKind,
    System,
};

const DB_FILENAME_PREFIX: &str = "resource_metrics";

/// Notification sent when a job exceeds its memory limit.
///
/// The job runner should kill the job and mark it as OOM-killed.
#[derive(Debug, Clone)]
pub struct OomViolation {
    /// PID of the job process (used to identify the job in running_jobs map).
    pub pid: u32,
    /// Torc job ID.
    pub job_id: i64,
    /// Current memory usage in bytes.
    pub memory_bytes: u64,
    /// Configured memory limit in bytes.
    pub limit_bytes: u64,
}

// `ResourceMonitorConfig` (struct + impl) and its sub-types now live in
// `crate::models` so the OpenAPI surface can expose them as typed nested
// objects. The aliases below preserve the existing import paths.
pub use crate::models::{
    ComputeNodeMonitorConfig, JobMonitorConfig, MonitorGranularity, ResourceMonitorConfig,
};

/// Returns the path of the time-series metrics database that would be produced for the
/// given `output_dir` / `unique_label`. This mirrors the layout created by
/// `init_timeseries_db` so callers (e.g. post-run plot generation) can locate the file.
pub fn timeseries_db_path(output_dir: &Path, unique_label: &str) -> PathBuf {
    output_dir
        .join("resource_utilization")
        .join(format!("{}_{}.db", DB_FILENAME_PREFIX, unique_label))
}

/// Metrics collected for a single job
#[derive(Debug, Clone)]
pub struct JobMetrics {
    pub peak_memory_bytes: u64,
    pub avg_memory_bytes: u64,
    pub peak_cpu_percent: f64,
    pub avg_cpu_percent: f64,
    sample_count: usize,
    total_memory_bytes: u64,
    total_cpu_percent: f64,
}

impl JobMetrics {
    fn new() -> Self {
        JobMetrics {
            peak_memory_bytes: 0,
            avg_memory_bytes: 0,
            peak_cpu_percent: 0.0,
            avg_cpu_percent: 0.0,
            sample_count: 0,
            total_memory_bytes: 0,
            total_cpu_percent: 0.0,
        }
    }

    /// Upper bound for a plausible CPU percentage.  Even on a 1024-core node at
    /// 100 % per core the value would be 102400 %.  Anything above this threshold
    /// is treated as a garbage sample (e.g. sstat returning stale data for an
    /// OOM-killed step, or sysinfo reading /proc for a dying process).
    const MAX_PLAUSIBLE_CPU_PERCENT: f64 = 100_000.0;

    fn add_sample(&mut self, cpu_percent: f64, memory_bytes: u64) {
        // Sanitize: reject garbage CPU values (NaN, infinity, negative, or unreasonably high).
        let cpu_percent = if cpu_percent.is_finite()
            && (0.0..=Self::MAX_PLAUSIBLE_CPU_PERCENT).contains(&cpu_percent)
        {
            cpu_percent
        } else {
            0.0
        };

        self.sample_count += 1;
        self.total_cpu_percent += cpu_percent;
        self.total_memory_bytes += memory_bytes;

        if cpu_percent > self.peak_cpu_percent {
            self.peak_cpu_percent = cpu_percent;
        }
        if memory_bytes > self.peak_memory_bytes {
            self.peak_memory_bytes = memory_bytes;
        }

        self.avg_cpu_percent = self.total_cpu_percent / self.sample_count as f64;
        self.avg_memory_bytes = self.total_memory_bytes / self.sample_count as u64;
    }
}

#[derive(Debug, Clone)]
pub struct SystemMetricsSummary {
    pub sample_count: i64,
    pub peak_cpu_percent: f64,
    pub avg_cpu_percent: f64,
    pub peak_memory_bytes: u64,
    pub avg_memory_bytes: u64,
}

/// Metrics collected for the whole system while this runner is active.
#[derive(Debug, Clone)]
struct SystemMetrics {
    peak_cpu_percent: f64,
    avg_cpu_percent: f64,
    peak_memory_bytes: u64,
    avg_memory_bytes: u64,
    sample_count: usize,
    total_cpu_percent: f64,
    total_memory_bytes: u64,
}

impl SystemMetrics {
    fn new() -> Self {
        SystemMetrics {
            peak_cpu_percent: 0.0,
            avg_cpu_percent: 0.0,
            peak_memory_bytes: 0,
            avg_memory_bytes: 0,
            sample_count: 0,
            total_cpu_percent: 0.0,
            total_memory_bytes: 0,
        }
    }

    fn add_sample(&mut self, cpu_percent: f64, memory_bytes: u64) {
        let cpu_percent = if cpu_percent.is_finite()
            && (0.0..=JobMetrics::MAX_PLAUSIBLE_CPU_PERCENT).contains(&cpu_percent)
        {
            cpu_percent
        } else {
            0.0
        };

        self.sample_count += 1;
        self.total_cpu_percent += cpu_percent;
        self.total_memory_bytes += memory_bytes;

        if cpu_percent > self.peak_cpu_percent {
            self.peak_cpu_percent = cpu_percent;
        }
        if memory_bytes > self.peak_memory_bytes {
            self.peak_memory_bytes = memory_bytes;
        }

        self.avg_cpu_percent = self.total_cpu_percent / self.sample_count as f64;
        self.avg_memory_bytes = self.total_memory_bytes / self.sample_count as u64;
    }

    fn summary(&self) -> Option<SystemMetricsSummary> {
        if self.sample_count == 0 {
            return None;
        }

        Some(SystemMetricsSummary {
            sample_count: self.sample_count as i64,
            peak_cpu_percent: self.peak_cpu_percent,
            avg_cpu_percent: self.avg_cpu_percent,
            peak_memory_bytes: self.peak_memory_bytes,
            avg_memory_bytes: self.avg_memory_bytes,
        })
    }
}

/// Source of resource samples for a monitored job.
enum MonitorJobSource {
    /// Local execution: walk the process tree via sysinfo.
    Local { pid: u32 },
    /// Slurm step: poll `sstat` for live accounting data (TimeSeries mode only).
    ///
    /// `prev_ave_cpu_s` and `prev_sample_at` are used to derive an instantaneous
    /// CPU-utilisation rate from the monotonically-increasing `AveCPU` counter that
    /// sstat returns.
    Slurm {
        slurm_job_id: String,
        step_name: String,
        /// Numeric step ID (e.g., "1") discovered via `squeue --steps`.
        /// `None` until the step is registered in Slurm's accounting.
        numeric_step_id: Option<String>,
        /// AveCPU value (in seconds) from the previous sstat poll.
        /// `None` until the first successful sstat sample (used to skip the first
        /// sample whose cumulative AveCPU has no valid baseline for delta computation).
        prev_ave_cpu_s: Option<f64>,
        /// Wall-clock time of the previous sstat poll.
        prev_sample_at: Instant,
    },
}

/// Commands sent to the monitoring thread
enum MonitorCommand {
    StartMonitoring {
        pid: u32,
        job_id: i64,
        job_name: String,
        /// Memory limit in bytes. If set and exceeded, an OOM violation is sent.
        memory_limit_bytes: Option<u64>,
    },
    /// Register a Slurm step for sstat-based monitoring (TimeSeries mode).
    /// `pid` is the srun PID, used as the map key so that `stop_monitoring(pid)` works
    /// without API changes.
    StartMonitoringSlurm {
        pid: u32,
        slurm_job_id: String,
        step_name: String,
        /// Numeric step ID (e.g., "1") discovered at launch time. `None` if discovery
        /// failed, in which case the monitor will attempt batch discovery via squeue --steps.
        numeric_step_id: Option<String>,
        job_id: i64,
        job_name: String,
    },
    StopMonitoring {
        pid: u32,
        /// Channel to send back the collected metrics for this PID.
        response_tx: Sender<Option<JobMetrics>>,
    },
    Shutdown {
        response_tx: Sender<Option<SystemMetricsSummary>>,
    },
}

/// Active job being monitored
struct MonitoredJob {
    job_id: i64,
    /// PID used as map key.  For Slurm jobs this is the srun PID.
    #[allow(dead_code)]
    pid: u32,
    source: MonitorJobSource,
    metrics: JobMetrics,
    /// Memory limit in bytes. If set, the job will be flagged for OOM kill when exceeded.
    memory_limit_bytes: Option<u64>,
    /// Whether an OOM violation has already been sent for this job (to avoid duplicates).
    oom_violation_sent: bool,
}

/// Resource monitor manages a single background thread that monitors all running jobs
pub struct ResourceMonitor {
    tx: Sender<MonitorCommand>,
    handle: Option<JoinHandle<()>>,
    config: ResourceMonitorConfig,
    /// Path of the time-series SQLite DB, set only when a time-series scope is active.
    db_path: Option<PathBuf>,
    /// Receiver for OOM violation notifications from the monitoring thread.
    oom_rx: Receiver<OomViolation>,
}

impl ResourceMonitor {
    /// Create a new resource monitor
    pub fn new(
        config: ResourceMonitorConfig,
        output_dir: PathBuf,
        unique_label: String,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        // Non-CLI paths (hand-edited workflow specs) can reach here with an invalid
        // sample interval. Reject 0 (would busy-loop) and negative (would wrap to a
        // ~584-billion-year Duration via `as u64` in the monitoring loop).
        if config.sample_interval_seconds < 1 {
            return Err(format!(
                "resource_monitor.sample_interval_seconds must be >= 1 (got {})",
                config.sample_interval_seconds
            )
            .into());
        }
        if config.flush_interval_seconds < 1 {
            return Err(format!(
                "resource_monitor.flush_interval_seconds must be >= 1 (got {})",
                config.flush_interval_seconds
            )
            .into());
        }

        let (tx, rx) = channel();
        let (oom_tx, oom_rx) = channel();
        let config_clone = config.clone();
        let db_path = config
            .has_timeseries_db()
            .then(|| timeseries_db_path(&output_dir, &unique_label));
        // Open the database here rather than in the thread, so an unwritable output
        // path fails the constructor instead of silently killing the monitor thread.
        let db_conn = db_path
            .as_ref()
            .map(|_| init_timeseries_db(&output_dir, &unique_label))
            .transpose()?;

        let handle = thread::spawn(move || {
            if let Err(e) = run_monitoring_loop(config_clone, db_conn, rx, oom_tx) {
                error!("Resource monitoring thread failed: {}", e);
            }
        });

        Ok(ResourceMonitor {
            tx,
            handle: Some(handle),
            config,
            db_path,
            oom_rx,
        })
    }

    /// Path to the time-series metrics DB, or `None` if no time-series scope is enabled.
    pub fn timeseries_db_path(&self) -> Option<&Path> {
        self.db_path.as_deref()
    }

    /// Whether the workflow requested post-run plot generation.
    pub fn generate_plots(&self) -> bool {
        self.config.generate_plots
    }

    /// Returns `true` when the monitor is configured for `TimeSeries` granularity.
    pub fn is_time_series(&self) -> bool {
        matches!(
            self.config.jobs_config().granularity,
            MonitorGranularity::TimeSeries
        )
    }

    /// Returns `true` when per-job monitoring is enabled.
    pub fn jobs_enabled(&self) -> bool {
        self.config.jobs_config().enabled
    }

    /// Start monitoring a local process (sysinfo process-tree walk).
    ///
    /// If `memory_limit_bytes` is set and the job exceeds this limit, an OOM violation
    /// will be sent via [`recv_oom_violations()`].
    pub fn start_monitoring(
        &self,
        pid: u32,
        job_id: i64,
        job_name: String,
        memory_limit_bytes: Option<u64>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.tx.send(MonitorCommand::StartMonitoring {
            pid,
            job_id,
            job_name,
            memory_limit_bytes,
        })?;
        debug!(
            "Started monitoring job {} with PID {} (memory_limit={:?})",
            job_id, pid, memory_limit_bytes
        );
        Ok(())
    }

    /// Receive all pending OOM violations (non-blocking).
    ///
    /// Returns a vector of jobs that have exceeded their memory limits.
    /// The job runner should kill these jobs and mark them as OOM-killed.
    pub fn recv_oom_violations(&self) -> Vec<OomViolation> {
        let mut violations = Vec::new();
        loop {
            match self.oom_rx.try_recv() {
                Ok(v) => violations.push(v),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    warn!("OOM violation channel disconnected");
                    break;
                }
            }
        }
        violations
    }

    /// Register a Slurm step for sstat-based monitoring (`TimeSeries` mode only).
    ///
    /// In `TimeSeries` mode the per-sample data is written to the time-series database,
    /// enabling detailed resource utilization plots over time.
    ///
    /// In `Summary` mode this method should **not** be called — sacct backfill after job
    /// completion provides authoritative peak memory (MaxRSS) and average CPU data without
    /// the overhead of periodic sstat/squeue polling.
    ///
    /// `pid` must be the srun process PID so that the existing `stop_monitoring(pid)` API
    /// continues to work without changes.
    pub fn start_monitoring_slurm(
        &self,
        pid: u32,
        slurm_job_id: String,
        step_name: String,
        numeric_step_id: Option<String>,
        job_id: i64,
        job_name: String,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.tx.send(MonitorCommand::StartMonitoringSlurm {
            pid,
            slurm_job_id,
            step_name,
            numeric_step_id,
            job_id,
            job_name,
        })?;
        debug!(
            "Started sstat monitoring for job {} (srun PID {})",
            job_id, pid
        );
        Ok(())
    }

    /// Stop monitoring a process and return its metrics.
    ///
    /// Sends a stop command to the monitoring thread and waits for it to return
    /// the collected metrics via a response channel, with a 5-second timeout.
    pub fn stop_monitoring(&self, pid: u32) -> Option<JobMetrics> {
        let (response_tx, response_rx) = channel();
        if let Err(e) = self
            .tx
            .send(MonitorCommand::StopMonitoring { pid, response_tx })
        {
            error!("Failed to send stop monitoring command: {}", e);
            return None;
        }

        match response_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(metrics) => metrics,
            Err(e) => {
                warn!(
                    "Timed out or error waiting for metrics from monitoring thread for PID {}: {}",
                    pid, e
                );
                None
            }
        }
    }

    /// Shutdown the monitoring thread and return compute-node summary metrics, if collected.
    pub fn shutdown(self) -> Option<SystemMetricsSummary> {
        let (response_tx, response_rx) = channel();
        if let Err(e) = self.tx.send(MonitorCommand::Shutdown { response_tx }) {
            error!("Failed to send shutdown command: {}", e);
            return None;
        }

        let system_summary = match response_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(summary) => summary,
            Err(e) => {
                warn!(
                    "Timed out or error waiting for system metrics from monitoring thread: {}",
                    e
                );
                None
            }
        };

        if let Some(handle) = self.handle {
            // Wait up to 10 seconds for shutdown
            let start = Instant::now();
            while !handle.is_finished() && start.elapsed() < Duration::from_secs(10) {
                thread::sleep(Duration::from_millis(100));
            }

            if !handle.is_finished() {
                warn!("Resource monitor thread did not shutdown within 10 seconds");
            } else {
                let _ = handle.join();
                info!("Resource monitor thread shutdown successfully");
            }
        }

        system_summary
    }
}

/// Main monitoring loop that runs in a background thread
fn run_monitoring_loop(
    config: ResourceMonitorConfig,
    mut db_conn: Option<Connection>,
    rx: Receiver<MonitorCommand>,
    oom_tx: Sender<OomViolation>,
) -> Result<(), Box<dyn std::error::Error>> {
    // Use new_with_specifics to only refresh processes, CPU, and memory, avoiding user enumeration
    // which can crash on HPC systems with large LDAP user databases.
    //
    // `.without_tasks()` here is mostly cosmetic — `System::new_with_specifics` doesn't drive the
    // per-sample refresh; the real per-sample knob is the `ProcessRefreshKind` passed to
    // `refresh_processes_specifics` further down. We carry `.without_tasks()` through both so a
    // future reader who copies this `refresh_kind` into a different call site doesn't
    // accidentally re-enable per-thread enumeration. See the per-sample refresh below for the
    // full explanation of why tasks must stay off on Linux.
    let refresh_kind = RefreshKind::nothing()
        .with_processes(ProcessRefreshKind::everything().without_tasks())
        .with_cpu(CpuRefreshKind::everything())
        .with_memory(MemoryRefreshKind::everything());
    let mut sys = System::new_with_specifics(refresh_kind);
    let mut monitored_jobs: HashMap<u32, MonitoredJob> = HashMap::new();
    let sample_interval = Duration::from_secs(config.sample_interval_seconds as u64);
    let flush_interval = Duration::from_secs(config.flush_interval_seconds as u64);
    let jobs_config = config.jobs_config();
    let jobs_time_series =
        jobs_config.enabled && matches!(jobs_config.granularity, MonitorGranularity::TimeSeries);
    let compute_node_config = config.compute_node_config();
    let mut system_metrics = compute_node_config.as_ref().map(|_| SystemMetrics::new());

    // Per-interval samples accumulate here and are flushed to SQLite as a single
    // batched transaction every `flush_interval`. Flushing in batches keeps the
    // commit rate low enough to be friendly to shared filesystems (Lustre, GPFS,
    // NFS) where small writes and frequent file extends are expensive.
    let mut pending_job_samples: Vec<(i64, i64, f64, u64, usize)> = Vec::new();
    let mut pending_system_samples: Vec<(i64, f64, u64, u64)> = Vec::new();

    // Allow tests to substitute a fake sstat binary via TORC_FAKE_SSTAT.
    let sstat_binary = std::env::var("TORC_FAKE_SSTAT").unwrap_or_else(|_| "sstat".to_string());

    // `db_conn` is Some exactly when job time series or compute-node time series
    // needs durable storage (see `ResourceMonitor::new`).
    let compute_node_time_series = compute_node_config
        .as_ref()
        .is_some_and(|c| matches!(c.granularity, MonitorGranularity::TimeSeries));

    info!(
        "Resource monitoring started: jobs_enabled={}, jobs_granularity={:?}, \
         compute_node_enabled={}, sample_interval={}s",
        jobs_config.enabled,
        jobs_config.granularity,
        compute_node_config.is_some(),
        config.sample_interval_seconds
    );

    let mut last_sample_time = Instant::now();
    let mut last_flush_time = Instant::now();

    loop {
        // Wait for the next command, but no longer than the 100ms tick that drives sampling and
        // flushing. Blocking on the channel instead of sleeping matters because
        // `stop_monitoring()` waits synchronously for its reply and the job runner reaps
        // completions one at a time: a fixed sleep here capped each runner at about 10 job
        // completions per second.
        let first = match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(cmd) => Some(cmd),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => {
                // The ResourceMonitor was dropped without a shutdown; nobody can send commands
                // or read results again. Keep any buffered samples and exit.
                if let Some(ref mut conn) = db_conn {
                    flush_pending_samples(
                        conn,
                        &mut pending_job_samples,
                        &mut pending_system_samples,
                        None,
                    );
                }
                return Ok(());
            }
        };

        // Process that command and any others already queued (non-blocking)
        for cmd in first.into_iter().chain(rx.try_iter()) {
            match cmd {
                MonitorCommand::StartMonitoring {
                    pid,
                    job_id,
                    job_name,
                    memory_limit_bytes,
                } => {
                    // Persist job metadata only when per-job time-series storage is enabled.
                    if jobs_time_series
                        && let Some(ref mut conn) = db_conn
                        && let Err(e) = store_job_metadata(conn, job_id, &job_name)
                    {
                        error!("Failed to store job metadata for job {}: {}", job_id, e);
                    }

                    monitored_jobs.insert(
                        pid,
                        MonitoredJob {
                            job_id,
                            pid,
                            source: MonitorJobSource::Local { pid },
                            metrics: JobMetrics::new(),
                            memory_limit_bytes,
                            oom_violation_sent: false,
                        },
                    );
                    debug!(
                        "Now monitoring {} jobs (memory_limit={:?})",
                        monitored_jobs.len(),
                        memory_limit_bytes
                    );
                }
                MonitorCommand::StartMonitoringSlurm {
                    pid,
                    slurm_job_id,
                    step_name,
                    numeric_step_id,
                    job_id,
                    job_name,
                } => {
                    if jobs_time_series
                        && let Some(ref mut conn) = db_conn
                        && let Err(e) = store_job_metadata(conn, job_id, &job_name)
                    {
                        error!("Failed to store job metadata for job {}: {}", job_id, e);
                    }

                    // Slurm mode: OOM is handled by Slurm's cgroups, not by us.
                    monitored_jobs.insert(
                        pid,
                        MonitoredJob {
                            job_id,
                            pid,
                            source: MonitorJobSource::Slurm {
                                slurm_job_id,
                                step_name,
                                numeric_step_id,
                                prev_ave_cpu_s: None,
                                prev_sample_at: Instant::now(),
                            },
                            metrics: JobMetrics::new(),
                            memory_limit_bytes: None, // Slurm handles OOM
                            oom_violation_sent: false,
                        },
                    );
                    debug!(
                        "Now monitoring {} jobs (Slurm sstat mode)",
                        monitored_jobs.len()
                    );
                }
                MonitorCommand::StopMonitoring { pid, response_tx } => {
                    let metrics = monitored_jobs.remove(&pid).map(|job| job.metrics);
                    debug!(
                        "Stopped monitoring PID {}, {} jobs remaining",
                        pid,
                        monitored_jobs.len()
                    );
                    // Send metrics back; ignore error if receiver was dropped.
                    let _ = response_tx.send(metrics);
                }
                MonitorCommand::Shutdown { response_tx } => {
                    if let Some(compute_node_config) = &compute_node_config {
                        sys.refresh_cpu_all();
                        sys.refresh_memory();
                        let timestamp = chrono::Utc::now().timestamp();
                        let cpu_percent = if compute_node_config.cpu {
                            sys.global_cpu_usage() as f64
                        } else {
                            0.0
                        };
                        let memory_bytes = if compute_node_config.memory {
                            sys.used_memory()
                        } else {
                            0
                        };
                        let total_memory_bytes = if compute_node_config.memory {
                            sys.total_memory()
                        } else {
                            0
                        };

                        if let Some(metrics) = &mut system_metrics {
                            metrics.add_sample(cpu_percent, memory_bytes);
                        }

                        if matches!(
                            compute_node_config.granularity,
                            MonitorGranularity::TimeSeries
                        ) {
                            pending_system_samples.push((
                                timestamp,
                                cpu_percent,
                                memory_bytes,
                                total_memory_bytes,
                            ));
                        }
                    }

                    let summary = system_metrics.as_ref().and_then(SystemMetrics::summary);
                    if let Some(ref mut conn) = db_conn {
                        flush_pending_samples(
                            conn,
                            &mut pending_job_samples,
                            &mut pending_system_samples,
                            summary.as_ref(),
                        );
                    }
                    let _ = response_tx.send(summary);
                    info!("Resource monitor received shutdown command");
                    return Ok(());
                }
            }
        }

        // Sample all monitored jobs if interval has elapsed
        if last_sample_time.elapsed() >= sample_interval
            && (!monitored_jobs.is_empty() || compute_node_config.is_some())
        {
            // Refresh sysinfo once for all local jobs.
            //
            // CRITICAL on Linux: use `refresh_processes_specifics` with `.without_tasks()`. The
            // convenience `refresh_processes()` wrapper has a hardcoded
            // `ProcessRefreshKind::nothing()...with_tasks()` and ignores any `RefreshKind`
            // configured on the `System`, so it would silently re-enumerate every process's
            // kernel threads from `/proc/<pid>/task/` on every poll regardless of how we built
            // the `System`.
            //
            // With tasks enabled, sysinfo 0.30+ inserts every TID as a flat entry in the process
            // map with `parent() == TGID`, and each TID's `process.memory()` returns the
            // *process-wide* RSS because threads share an address space. The descendant walk in
            // `collect_process_tree_stats` would then visit every thread as a "child" of the
            // TGID and add the same RSS once per thread, inflating reported peaks by
            // ~(1 + thread_count) per process in the job tree. For Polars / OpenBLAS / DuckDB /
            // Arrow / Python-multiprocessing workloads on HPC nodes this routinely produced
            // peak-memory values larger than total system RAM.
            //
            // sysinfo's own docs additionally call out that per-thread refresh is "quite
            // expensive" on busy nodes, so `.without_tasks()` is also a real perf win.
            let has_local_jobs = monitored_jobs
                .values()
                .any(|j| matches!(j.source, MonitorJobSource::Local { .. }));
            if has_local_jobs {
                sys.refresh_processes_specifics(
                    ProcessesToUpdate::All,
                    true,
                    ProcessRefreshKind::everything().without_tasks(),
                );
            }
            if compute_node_config.is_some() {
                sys.refresh_cpu_all();
                sys.refresh_memory();
            }

            // Batch-discover numeric step IDs for any Slurm steps that need them.
            // Run `squeue --steps` once per unique slurm_job_id (typically just one)
            // instead of once per step.
            let needs_discovery: Vec<String> = monitored_jobs
                .values()
                .filter_map(|j| match &j.source {
                    MonitorJobSource::Slurm {
                        slurm_job_id,
                        numeric_step_id: None,
                        ..
                    } => Some(slurm_job_id.clone()),
                    _ => None,
                })
                .collect::<std::collections::HashSet<_>>()
                .into_iter()
                .collect();
            for job_id in &needs_discovery {
                let step_map = discover_step_ids(job_id);
                for job in monitored_jobs.values_mut() {
                    if let MonitorJobSource::Slurm {
                        slurm_job_id,
                        step_name,
                        numeric_step_id,
                        ..
                    } = &mut job.source
                        && numeric_step_id.is_none()
                        && slurm_job_id == job_id
                        && let Some(id) = step_map.get(step_name.as_str())
                    {
                        debug!(
                            "Discovered numeric step ID for {}: {}.{}",
                            step_name, slurm_job_id, id
                        );
                        *numeric_step_id = Some(id.clone());
                    }
                }
            }

            // Batch-fetch sstat data for all Slurm steps in a single subprocess call.
            let slurm_steps: Vec<String> = monitored_jobs
                .values()
                .filter_map(|j| match &j.source {
                    MonitorJobSource::Slurm {
                        slurm_job_id,
                        numeric_step_id: Some(step_id),
                        ..
                    } => Some(format!("{}.{}", slurm_job_id, step_id)),
                    _ => None,
                })
                .collect();
            let sstat_data = collect_sstat_samples_batch(&slurm_steps, &sstat_binary);
            // Capture a single timestamp right after the batch call so that all Slurm
            // steps use the same reference point for elapsed-time / CPU% calculations.
            // Using per-job Instant::now() would skew deltas as the loop iterates.
            let sstat_sample_at = Instant::now();
            if !slurm_steps.is_empty() {
                debug!(
                    "Batched sstat query for {} steps, got {} results",
                    slurm_steps.len(),
                    sstat_data.len()
                );
            }

            let timestamp = chrono::Utc::now().timestamp();

            let mut sampled_system = None;
            let mut sampled_jobs = Vec::new();
            if let Some(compute_node_config) = &compute_node_config {
                let cpu_percent = if compute_node_config.cpu {
                    sys.global_cpu_usage() as f64
                } else {
                    0.0
                };
                let memory_bytes = if compute_node_config.memory {
                    sys.used_memory()
                } else {
                    0
                };
                let total_memory_bytes = if compute_node_config.memory {
                    sys.total_memory()
                } else {
                    0
                };

                if let Some(metrics) = &mut system_metrics {
                    metrics.add_sample(cpu_percent, memory_bytes);
                }
                sampled_system = Some((cpu_percent, memory_bytes, total_memory_bytes));

                debug!(
                    "System resources: CPU={:.1}%, Mem={:.1}/{:.1}MB",
                    cpu_percent,
                    memory_bytes as f64 / (1024.0 * 1024.0),
                    total_memory_bytes as f64 / (1024.0 * 1024.0)
                );
            }

            for (pid, job) in monitored_jobs.iter_mut() {
                let (cpu_percent, memory_bytes, num_processes) = match &mut job.source {
                    MonitorJobSource::Local { pid: local_pid } => {
                        collect_process_tree_stats(*local_pid, &sys)
                    }
                    MonitorJobSource::Slurm {
                        slurm_job_id,
                        numeric_step_id,
                        prev_ave_cpu_s,
                        prev_sample_at,
                        ..
                    } => {
                        let step_id = match numeric_step_id {
                            Some(id) => id.as_str(),
                            None => {
                                // Step not registered yet; skip this sample.
                                continue;
                            }
                        };
                        let job_step = format!("{}.{}", slurm_job_id, step_id);
                        let (ave_cpu_s, max_rss) = match sstat_data.get(&job_step) {
                            Some(sample) => *sample,
                            None => {
                                // sstat returned no data for this step; skip.
                                continue;
                            }
                        };

                        let elapsed_s = sstat_sample_at
                            .duration_since(*prev_sample_at)
                            .as_secs_f64();
                        *prev_sample_at = sstat_sample_at;

                        // On the first successful sample, AveCPU is cumulative since step
                        // start and we have no valid baseline for delta computation.
                        // Record the baseline and skip.
                        if prev_ave_cpu_s.is_none() {
                            *prev_ave_cpu_s = Some(ave_cpu_s);
                            continue;
                        }

                        let cpu_percent = if elapsed_s > 0.0 {
                            ((ave_cpu_s - prev_ave_cpu_s.unwrap_or(0.0)) / elapsed_s * 100.0)
                                .max(0.0)
                        } else {
                            0.0
                        };
                        *prev_ave_cpu_s = Some(ave_cpu_s);

                        debug!(
                            "sstat sample for step {}: AveCPU={:.3}s => cpu_pct={:.1}%, \
                             MaxRSS={}B",
                            job_step, ave_cpu_s, cpu_percent, max_rss
                        );

                        (cpu_percent, max_rss, 1)
                    }
                };

                job.metrics.add_sample(cpu_percent, memory_bytes);

                // Check for OOM violation (only for local jobs with memory limits)
                if let Some(limit) = job.memory_limit_bytes
                    && !job.oom_violation_sent
                    && memory_bytes > limit
                {
                    warn!(
                        "job_id={} pid={} exceeded memory limit: {}MB > {}MB",
                        job.job_id,
                        pid,
                        memory_bytes / (1024 * 1024),
                        limit / (1024 * 1024)
                    );
                    job.oom_violation_sent = true;
                    if let Err(e) = oom_tx.send(OomViolation {
                        pid: *pid,
                        job_id: job.job_id,
                        memory_bytes,
                        limit_bytes: limit,
                    }) {
                        error!(
                            "Failed to send OOM violation for job_id={}: {}",
                            job.job_id, e
                        );
                    }
                }

                if jobs_time_series {
                    sampled_jobs.push((job.job_id, cpu_percent, memory_bytes, num_processes));
                }

                debug!(
                    "job_id={} pid={}: CPU={:.1}%, Mem={:.1}MB, Procs={}",
                    job.job_id,
                    pid,
                    cpu_percent,
                    memory_bytes as f64 / (1024.0 * 1024.0),
                    num_processes
                );
            }

            if compute_node_time_series
                && let Some((cpu_percent, memory_bytes, total_memory_bytes)) = sampled_system
            {
                pending_system_samples.push((
                    timestamp,
                    cpu_percent,
                    memory_bytes,
                    total_memory_bytes,
                ));
            }

            if jobs_time_series {
                for (job_id, cpu_percent, memory_bytes, num_processes) in sampled_jobs {
                    pending_job_samples.push((
                        job_id,
                        timestamp,
                        cpu_percent,
                        memory_bytes,
                        num_processes,
                    ));
                }
            }

            last_sample_time = Instant::now();
        }

        // Periodically flush accumulated samples in a single transaction. The
        // flush interval intentionally lags the sample interval so we trade a
        // small amount of crash-exposure for a much lower SQLite commit rate.
        if last_flush_time.elapsed() >= flush_interval
            && let Some(ref mut conn) = db_conn
        {
            flush_pending_samples(
                conn,
                &mut pending_job_samples,
                &mut pending_system_samples,
                None,
            );
            // Readers on other hosts open the DB with `immutable=1` (WAL shared memory does
            // not work over network filesystems), so they only see checkpointed pages.
            if config.live_monitoring
                && let Err(e) = conn.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |_| Ok(()))
            {
                warn!("Failed to checkpoint resource metrics database: {}", e);
            }
            last_flush_time = Instant::now();
        }
    }
}

/// Flush accumulated time-series samples (and optionally a final system summary)
/// to the SQLite database in a single transaction.
///
/// Buffers are cleared regardless of commit success so a persistent write
/// failure can't grow memory unbounded; errors are logged so they're visible
/// in the runner log.
fn flush_pending_samples(
    conn: &mut Connection,
    pending_jobs: &mut Vec<(i64, i64, f64, u64, usize)>,
    pending_system: &mut Vec<(i64, f64, u64, u64)>,
    final_summary: Option<&SystemMetricsSummary>,
) {
    if pending_jobs.is_empty() && pending_system.is_empty() && final_summary.is_none() {
        return;
    }

    let tx = match conn.transaction() {
        Ok(tx) => tx,
        Err(e) => {
            error!("Failed to open resource sample transaction: {}", e);
            pending_jobs.clear();
            pending_system.clear();
            return;
        }
    };

    let mut commit_ok = true;

    if commit_ok && !pending_system.is_empty() {
        match tx.prepare_cached(
            "INSERT INTO system_resource_samples \
                 (timestamp, cpu_percent, memory_bytes, total_memory_bytes) \
             VALUES (?1, ?2, ?3, ?4)",
        ) {
            Ok(mut stmt) => {
                for (ts, cpu, mem, total) in pending_system.iter() {
                    if let Err(e) =
                        stmt.execute(rusqlite::params![*ts, *cpu, *mem as i64, *total as i64])
                    {
                        error!("Failed to insert system sample: {}", e);
                        commit_ok = false;
                        break;
                    }
                }
            }
            Err(e) => {
                error!("Failed to prepare system sample insert: {}", e);
                commit_ok = false;
            }
        }
    }

    if commit_ok && !pending_jobs.is_empty() {
        match tx.prepare_cached(
            "INSERT INTO job_resource_samples \
                 (job_id, timestamp, cpu_percent, memory_bytes, num_processes) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
        ) {
            Ok(mut stmt) => {
                for (job_id, ts, cpu, mem, nproc) in pending_jobs.iter() {
                    if let Err(e) = stmt.execute(rusqlite::params![
                        *job_id,
                        *ts,
                        *cpu,
                        *mem as i64,
                        *nproc as i64
                    ]) {
                        error!("Failed to insert sample for job {}: {}", job_id, e);
                        commit_ok = false;
                        break;
                    }
                }
            }
            Err(e) => {
                error!("Failed to prepare job sample insert: {}", e);
                commit_ok = false;
            }
        }
    }

    if commit_ok
        && let Some(summary) = final_summary
        && let Err(e) = store_system_summary(&tx, summary)
    {
        error!("Failed to store system resource summary: {}", e);
        commit_ok = false;
    }

    if commit_ok && let Err(e) = tx.commit() {
        error!("Failed to commit resource sample transaction: {}", e);
    }

    pending_jobs.clear();
    pending_system.clear();
}

/// Return `roots` and all their descendants, found by following parent PIDs in `sys`.
///
/// A process whose parent exited is reparented and drops out of the walk. Also used to stop a
/// job's process tree, see `AsyncCliCommand::request_stop`.
pub(crate) fn process_tree_pids(roots: &[Pid], sys: &System) -> HashSet<Pid> {
    let mut pids_to_check = roots.to_vec();
    let mut visited = HashSet::new();

    while let Some(pid) = pids_to_check.pop() {
        if !visited.insert(pid) {
            continue;
        }

        if sys.process(pid).is_some() {
            // Find all children of this process
            for (child_pid, child_proc) in sys.processes() {
                if child_proc.parent() == Some(pid) && !visited.contains(child_pid) {
                    pids_to_check.push(*child_pid);
                }
            }
        }
    }

    visited
}

/// Collect CPU and memory stats for a process and all its children
fn collect_process_tree_stats(root_pid: u32, sys: &System) -> (f64, u64, usize) {
    let pids = process_tree_pids(&[Pid::from(root_pid as usize)], sys);
    let mut total_cpu = 0.0;
    let mut total_memory = 0;

    for process in pids.iter().filter_map(|pid| sys.process(*pid)) {
        total_cpu += process.cpu_usage() as f64;
        total_memory += process.memory(); // sysinfo already gives bytes
    }

    (total_cpu, total_memory, pids.len())
}

/// Discover the numeric step ID for a named step, retrying a few times for Slurm registration.
///
/// Called at srun launch time. Returns `None` if the step doesn't appear within ~1 second.
pub fn discover_step_id_with_retries(slurm_job_id: &str, step_name: &str) -> Option<String> {
    for attempt in 0..5 {
        let map = discover_step_ids(slurm_job_id);
        if let Some(id) = map.get(step_name) {
            return Some(id.clone());
        }
        if attempt < 4 {
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    }
    debug!(
        "Could not discover numeric step ID for {} in job {} after retries",
        step_name, slurm_job_id
    );
    None
}

/// Discover numeric step IDs for all steps in a Slurm job via `squeue --steps`.
///
/// Slurm assigns numeric IDs to steps (e.g., `.0`, `.1`, `.2`). Our srun commands set
/// `--job-name=<step_name>` which appears in squeue output. We parse that to build a
/// map from step name to numeric ID, since `sstat` requires numeric step IDs on HPE Cray
/// and other Slurm installations.
///
/// Returns an empty map if squeue fails or no steps are found.
fn discover_step_ids(slurm_job_id: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();

    // squeue --steps is much more compact than scontrol show step, producing one
    // line per step instead of a verbose multi-line block. Critical for allocations
    // with thousands of concurrent steps.
    let output = match std::process::Command::new("squeue")
        .args(["--steps", "-j", slurm_job_id, "-o", "%i|%j", "--noheader"])
        .output()
    {
        Ok(o) => o,
        Err(e) => {
            debug!(
                "squeue --steps for job {} failed to execute: {}",
                slurm_job_id, e
            );
            return map;
        }
    };

    if !output.status.success() {
        debug!(
            "squeue --steps for job {} returned non-zero: {}",
            slurm_job_id,
            String::from_utf8_lossy(&output.stderr).trim()
        );
        return map;
    }

    let stdout = String::from_utf8_lossy(&output.stdout);

    // Each line is "<jobid>.<stepid>|<stepname>", e.g., "12893801.2|my-sleep-job"
    for line in stdout.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some((step_full_id, name)) = line.split_once('|') {
            // Extract the part after the dot: "12893801.2" -> "2"
            if let Some(numeric_id) = step_full_id.split('.').nth(1) {
                map.insert(name.to_string(), numeric_id.to_string());
            }
        }
    }

    map
}

/// Raw sstat data for a single step: `(ave_cpu_seconds, max_rss_bytes)`.
type SstatRawSample = (f64, u64);

/// Poll `sstat` for multiple Slurm steps in a single subprocess invocation and return
/// the raw accounting counters keyed by `"jobid.stepid"`.
///
/// This batches all step queries into one `sstat -j <comma-separated-steps>` call,
/// dramatically reducing subprocess overhead when monitoring many concurrent jobs.
///
/// Returns an empty map when sstat is unavailable or returns no data.
fn collect_sstat_samples_batch(
    job_steps: &[String],
    sstat_binary: &str,
) -> HashMap<String, SstatRawSample> {
    let mut results = HashMap::new();
    if job_steps.is_empty() {
        return results;
    }

    let steps_arg = job_steps.join(",");
    let output = match std::process::Command::new(sstat_binary)
        .args([
            "-j",
            &steps_arg,
            "--format",
            "JobID,AveCPU,MaxRSS",
            "-P", // pipe-separated
            "-n", // no header
        ])
        .output()
    {
        Ok(o) => o,
        Err(e) => {
            debug!("sstat batch query failed to execute: {}", e);
            return results;
        }
    };

    if !output.status.success() {
        debug!(
            "sstat batch query returned non-zero for steps [{}]: {}",
            steps_arg,
            String::from_utf8_lossy(&output.stderr).trim()
        );
        return results;
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    debug!("sstat batch output: {:?}", stdout.trim());

    // Each line is "jobid.stepid|AveCPU|MaxRSS", e.g., "12893801.1|00:01:30|1024K"
    for line in stdout.lines() {
        let fields: Vec<&str> = line.split('|').collect();
        if fields.len() < 3 {
            continue;
        }

        let job_step_id = fields[0].trim();
        let ave_cpu_s = parse_slurm_cpu_time(fields[1]).unwrap_or(0.0);
        let max_rss = parse_slurm_memory(fields[2]).unwrap_or(0).max(0) as u64;

        results.insert(job_step_id.to_string(), (ave_cpu_s, max_rss));
    }

    results
}

/// Initialize the TimeSeries database
fn init_timeseries_db(output_dir: &Path, unique_label: &str) -> SqliteResult<Connection> {
    // Create resource_utilization subdirectory
    let resource_util_dir = output_dir.join("resource_utilization");
    if let Err(e) = std::fs::create_dir_all(&resource_util_dir) {
        error!("Failed to create resource_utilization directory: {}", e);
        return Err(rusqlite::Error::InvalidPath(resource_util_dir.clone()));
    }

    let db_path = timeseries_db_path(output_dir, unique_label);
    info!(
        "Initializing resource metrics database at: {}",
        db_path.display()
    );

    let conn = Connection::open(&db_path)?;
    // WAL + synchronous=NORMAL keeps the DB consistent across process kills
    // (e.g. Slurm SIGKILL on OOM) and OS crashes, while still amortizing fsync
    // cost. With our 5-minute default flush interval, the per-commit fsync is
    // negligible — the perf win of this monitor comes from batching, not from
    // disabling durability.
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "temp_store", "MEMORY")?;

    conn.execute(
        "CREATE TABLE IF NOT EXISTS job_resource_samples (
            job_id INTEGER NOT NULL,
            timestamp INTEGER NOT NULL,
            cpu_percent REAL NOT NULL,
            memory_bytes INTEGER NOT NULL,
            num_processes INTEGER NOT NULL,
            PRIMARY KEY (job_id, timestamp)
        )",
        [],
    )?;

    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_job_resource_samples_job_id
         ON job_resource_samples(job_id)",
        [],
    )?;

    conn.execute(
        "CREATE TABLE IF NOT EXISTS job_metadata (
            job_id INTEGER PRIMARY KEY,
            job_name TEXT NOT NULL
        )",
        [],
    )?;

    conn.execute(
        "CREATE TABLE IF NOT EXISTS system_resource_samples (
            id INTEGER PRIMARY KEY,
            timestamp INTEGER NOT NULL,
            cpu_percent REAL NOT NULL,
            memory_bytes INTEGER NOT NULL,
            total_memory_bytes INTEGER NOT NULL
        )",
        [],
    )?;

    conn.execute(
        "CREATE TABLE IF NOT EXISTS system_resource_summary (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            sample_count INTEGER NOT NULL,
            peak_cpu_percent REAL NOT NULL,
            avg_cpu_percent REAL NOT NULL,
            peak_memory_bytes INTEGER NOT NULL,
            avg_memory_bytes INTEGER NOT NULL
        )",
        [],
    )?;

    Ok(conn)
}

trait SqlExecutor {
    fn execute_sql<P: Params>(&self, sql: &str, params: P) -> SqliteResult<usize>;
}

impl SqlExecutor for Connection {
    fn execute_sql<P: Params>(&self, sql: &str, params: P) -> SqliteResult<usize> {
        Connection::execute(self, sql, params)
    }
}

impl SqlExecutor for Transaction<'_> {
    fn execute_sql<P: Params>(&self, sql: &str, params: P) -> SqliteResult<usize> {
        self.execute(sql, params)
    }
}

/// Store job metadata in the TimeSeries database
fn store_job_metadata(conn: &impl SqlExecutor, job_id: i64, job_name: &str) -> SqliteResult<()> {
    conn.execute_sql(
        "INSERT OR REPLACE INTO job_metadata (job_id, job_name)
         VALUES (?1, ?2)",
        rusqlite::params![job_id, job_name],
    )?;
    Ok(())
}

/// Store summary statistics for overall compute-node resource usage.
/// Persist a final compute-node summary to the metrics database for `unique_label`,
/// creating it if needed. Used by sampler-only nodes (`torc monitor-node`) in summary
/// mode, which have no compute node record to attach the summary to.
pub fn write_system_summary(
    output_dir: &Path,
    unique_label: &str,
    summary: &SystemMetricsSummary,
) -> SqliteResult<()> {
    let conn = init_timeseries_db(output_dir, unique_label)?;
    store_system_summary(&conn, summary)
}

fn store_system_summary(
    conn: &impl SqlExecutor,
    summary: &SystemMetricsSummary,
) -> SqliteResult<()> {
    conn.execute_sql(
        "INSERT OR REPLACE INTO system_resource_summary
            (id, sample_count, peak_cpu_percent, avg_cpu_percent,
             peak_memory_bytes, avg_memory_bytes)
         VALUES (1, ?1, ?2, ?3, ?4, ?5)",
        rusqlite::params![
            summary.sample_count,
            summary.peak_cpu_percent,
            summary.avg_cpu_percent,
            summary.peak_memory_bytes as i64,
            summary.avg_memory_bytes as i64
        ],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::thread;
    use std::time::Duration;

    #[test]
    fn parses_scoped_monitor_config() {
        let json = r#"{
            "sample_interval_seconds": 1,
            "generate_plots": false,
            "jobs": {
                "enabled": true,
                "granularity": "summary"
            },
            "compute_node": {
                "enabled": true,
                "granularity": "time_series",
                "cpu": true,
                "memory": true
            }
        }"#;

        let config: ResourceMonitorConfig = serde_json::from_str(json).unwrap();

        let jobs = config.jobs_config();
        assert!(jobs.enabled);
        assert_eq!(jobs.granularity, MonitorGranularity::Summary);
        let compute_node = config.compute_node_config().unwrap();
        assert!(compute_node.enabled);
        assert_eq!(compute_node.granularity, MonitorGranularity::TimeSeries);
        assert!(compute_node.cpu);
        assert!(compute_node.memory);
    }

    #[test]
    fn unknown_fields_are_rejected() {
        for json in [
            r#"{"sample_interval_secs": 5}"#,
            r#"{"jobs": {"enabld": true}}"#,
            r#"{"compute_node": {"cpus": true}}"#,
        ] {
            let err = serde_json::from_str::<ResourceMonitorConfig>(json).unwrap_err();
            assert!(err.to_string().contains("unknown field"), "{json}: {err}");
        }
    }

    #[test]
    fn legacy_top_level_config_controls_jobs() {
        let json = r#"{
            "enabled": true,
            "granularity": "time_series",
            "sample_interval_seconds": 1,
            "generate_plots": false
        }"#;

        let config: ResourceMonitorConfig = serde_json::from_str(json).unwrap();

        let jobs = config.jobs_config();
        assert!(jobs.enabled);
        assert_eq!(jobs.granularity, MonitorGranularity::TimeSeries);
        assert!(config.compute_node_config().is_none());
        assert!(config.is_enabled());
    }

    #[test]
    fn new_rejects_non_positive_sample_interval() {
        let temp_dir = tempfile::tempdir().unwrap();
        for bad in [0, -1, i32::MIN] {
            let config = ResourceMonitorConfig {
                sample_interval_seconds: bad,
                jobs: Some(JobMonitorConfig {
                    enabled: true,
                    granularity: MonitorGranularity::Summary,
                }),
                ..ResourceMonitorConfig::default()
            };
            let result = ResourceMonitor::new(config, temp_dir.path().to_path_buf(), "t".into());
            let err = match result {
                Ok(_) => panic!("invalid sample interval {bad} should fail"),
                Err(e) => e,
            };
            let msg = err.to_string();
            assert!(
                msg.contains("sample_interval_seconds"),
                "error should name the field: {msg}"
            );
        }
    }

    #[test]
    fn new_accepts_positive_sample_interval() {
        let temp_dir = tempfile::tempdir().unwrap();
        let config = ResourceMonitorConfig {
            sample_interval_seconds: 1,
            jobs: Some(JobMonitorConfig {
                enabled: true,
                granularity: MonitorGranularity::Summary,
            }),
            ..ResourceMonitorConfig::default()
        };
        let monitor = ResourceMonitor::new(config, temp_dir.path().to_path_buf(), "t".into())
            .expect("positive interval should succeed");
        drop(monitor);
    }

    #[test]
    fn flush_pending_samples_writes_one_transaction() {
        let temp_dir = tempfile::tempdir().unwrap();
        let mut conn = init_timeseries_db(temp_dir.path(), "test").unwrap();

        let mut pending_jobs = vec![
            (1, 100, 25.0, 1024, 1),
            (1, 110, 75.0, 2048, 2),
            (2, 100, 5.0, 512, 1),
        ];
        let mut pending_system = vec![(100, 42.0, 1024, 4096), (110, 43.0, 2048, 4096)];
        let mut metrics = SystemMetrics::new();
        metrics.add_sample(10.0, 100);
        metrics.add_sample(30.0, 300);
        let summary = metrics.summary().unwrap();

        flush_pending_samples(
            &mut conn,
            &mut pending_jobs,
            &mut pending_system,
            Some(&summary),
        );

        // Buffers must be cleared after a successful flush.
        assert!(pending_jobs.is_empty());
        assert!(pending_system.is_empty());

        let job_sample_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM job_resource_samples", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(job_sample_count, 3);

        let system_sample_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM system_resource_samples", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(system_sample_count, 2);

        let (summary_count, peak_cpu, avg_memory): (i64, f64, i64) = conn
            .query_row(
                "SELECT sample_count, peak_cpu_percent, avg_memory_bytes
                 FROM system_resource_summary WHERE id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(summary_count, 2);
        assert_eq!(peak_cpu, 30.0);
        assert_eq!(avg_memory, 200);
    }

    #[test]
    fn flush_pending_samples_noop_on_empty_input() {
        let temp_dir = tempfile::tempdir().unwrap();
        let mut conn = init_timeseries_db(temp_dir.path(), "noop").unwrap();
        let mut pending_jobs: Vec<(i64, i64, f64, u64, usize)> = Vec::new();
        let mut pending_system: Vec<(i64, f64, u64, u64)> = Vec::new();

        flush_pending_samples(&mut conn, &mut pending_jobs, &mut pending_system, None);

        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM system_resource_samples", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(n, 0);
    }

    #[test]
    fn new_rejects_non_positive_flush_interval() {
        let temp_dir = tempfile::tempdir().unwrap();
        for bad in [0, -1, i32::MIN] {
            let config = ResourceMonitorConfig {
                sample_interval_seconds: 1,
                flush_interval_seconds: bad,
                jobs: Some(JobMonitorConfig {
                    enabled: true,
                    granularity: MonitorGranularity::Summary,
                }),
                ..ResourceMonitorConfig::default()
            };
            let err = ResourceMonitor::new(config, temp_dir.path().to_path_buf(), "f".into())
                .err()
                .unwrap_or_else(|| panic!("invalid flush interval {bad} should fail"));
            assert!(
                err.to_string().contains("flush_interval_seconds"),
                "error should name the field: {err}"
            );
        }
    }

    #[test]
    fn periodic_flush_writes_samples_before_shutdown() {
        // Use a short flush interval so multiple flushes happen during a brief
        // run. After ~3s of sampling at 1s with flush every 1s, the DB should
        // contain at least a few job samples that landed via the periodic
        // flush path (not just the shutdown-only path).
        let temp_dir = tempfile::tempdir().unwrap();
        let config = ResourceMonitorConfig {
            sample_interval_seconds: 1,
            flush_interval_seconds: 1,
            jobs: Some(JobMonitorConfig {
                enabled: true,
                granularity: MonitorGranularity::TimeSeries,
            }),
            ..ResourceMonitorConfig::default()
        };
        let monitor =
            ResourceMonitor::new(config, temp_dir.path().to_path_buf(), "flush".into()).unwrap();

        let mut child = Command::new("sleep").arg("5").spawn().unwrap();
        monitor
            .start_monitoring(child.id(), 99, "job-99".to_string(), None)
            .unwrap();

        // ~3 sample intervals and ~3 flush ticks.
        thread::sleep(Duration::from_millis(3200));

        // Open a read-only connection to inspect the DB while the monitor is
        // still running. The writer thread holds the SQLite write lock during
        // each flush, so set a busy_timeout and retry briefly to avoid a
        // flaky "database is locked" failure.
        let db_path = timeseries_db_path(temp_dir.path(), "flush");
        let inspect =
            Connection::open_with_flags(&db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();
        inspect.busy_timeout(Duration::from_millis(250)).unwrap();
        let retry_deadline = Instant::now() + Duration::from_secs(2);
        let mid_run_count: i64 = loop {
            match inspect.query_row("SELECT COUNT(*) FROM job_resource_samples", [], |row| {
                row.get(0)
            }) {
                Ok(count) => break count,
                Err(rusqlite::Error::SqliteFailure(err, _))
                    if (err.code == rusqlite::ErrorCode::DatabaseBusy
                        || err.code == rusqlite::ErrorCode::DatabaseLocked)
                        && Instant::now() < retry_deadline =>
                {
                    thread::sleep(Duration::from_millis(50));
                }
                Err(err) => panic!(
                    "failed to inspect mid-run sample count from {}: {err}",
                    db_path.display()
                ),
            }
        };
        drop(inspect);

        let _ = monitor.stop_monitoring(child.id());
        let _ = child.kill();
        let _ = child.wait();
        let _ = monitor.shutdown();

        assert!(
            mid_run_count >= 1,
            "periodic flush should have written samples before shutdown, \
             got mid_run_count={mid_run_count}"
        );
    }

    #[test]
    fn init_timeseries_db_uses_wal_pragmas() {
        let temp_dir = tempfile::tempdir().unwrap();
        let conn = init_timeseries_db(temp_dir.path(), "pragmas").unwrap();

        let journal_mode: String = conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        let synchronous: i64 = conn
            .query_row("PRAGMA synchronous", [], |row| row.get(0))
            .unwrap();
        let temp_store: i64 = conn
            .query_row("PRAGMA temp_store", [], |row| row.get(0))
            .unwrap();

        assert_eq!(journal_mode.to_lowercase(), "wal");
        assert_eq!(synchronous, 1);
        assert_eq!(temp_store, 2);
    }

    #[test]
    fn compute_node_timeseries_does_not_write_job_samples_for_summary_jobs() {
        let temp_dir = tempfile::tempdir().unwrap();
        let config = ResourceMonitorConfig {
            sample_interval_seconds: 1,
            jobs: Some(JobMonitorConfig {
                enabled: true,
                granularity: MonitorGranularity::Summary,
            }),
            compute_node: Some(ComputeNodeMonitorConfig {
                enabled: true,
                granularity: MonitorGranularity::TimeSeries,
                cpu: true,
                memory: true,
            }),
            ..ResourceMonitorConfig::default()
        };
        let monitor =
            ResourceMonitor::new(config, temp_dir.path().to_path_buf(), "mixed".into()).unwrap();

        let mut child = Command::new("sleep").arg("2").spawn().unwrap();
        monitor
            .start_monitoring(child.id(), 42, "job-42".to_string(), None)
            .unwrap();

        thread::sleep(Duration::from_millis(1200));
        let _ = monitor.stop_monitoring(child.id());
        let _ = child.kill();
        let _ = child.wait();
        let _ = monitor.shutdown();

        let db_path = timeseries_db_path(temp_dir.path(), "mixed");
        let conn = Connection::open(db_path).unwrap();
        let job_sample_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM job_resource_samples", [], |row| {
                row.get(0)
            })
            .unwrap();
        let job_metadata_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM job_metadata", [], |row| row.get(0))
            .unwrap();
        let system_sample_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM system_resource_samples", [], |row| {
                row.get(0)
            })
            .unwrap();

        assert_eq!(job_sample_count, 0);
        assert_eq!(job_metadata_count, 0);
        assert!(system_sample_count >= 1);
    }

    /// Regression test: a heavily threaded child must not be reported as if its RSS were
    /// duplicated once per kernel thread.
    ///
    /// Background: from sysinfo 0.30+ onward, `ProcessRefreshKind::everything()` enumerates kernel
    /// threads (TIDs) from `/proc/<pid>/task/` and inserts them as flat entries in the global
    /// process map with `parent() == TGID`. Each TID's `process.memory()` returns the
    /// process-wide RSS (threads share an address space). Before the fix, the descendant walk in
    /// `collect_process_tree_stats` visited every TID as a "child" of the TGID and added the
    /// same RSS once per thread, producing peak-memory values that scaled with thread count and
    /// could exceed total system RAM. See `run_monitoring_loop` for the `.without_tasks()` fix.
    #[test]
    #[cfg(target_os = "linux")]
    fn collect_process_tree_stats_does_not_double_count_threads() {
        // Skip cleanly if python3 isn't on PATH (this test is meaningful only on systems that
        // can launch a multi-threaded child cheaply).
        let python_probe = Command::new("python3").arg("--version").output();
        if !matches!(&python_probe, Ok(o) if o.status.success()) {
            eprintln!("skipping: python3 not available");
            return;
        }

        const N_THREADS: usize = 20;
        // Allocate ~64 MiB of resident memory in the main thread so RSS is large enough that
        // the difference between "real RSS" and "real RSS × (1 + N_THREADS)" is unambiguous
        // and well above page-rounding / runtime-overhead noise. Touch one byte per 4 KiB page
        // to force commit without spending seconds in a 64M-iteration Python loop.
        //
        // Raw string is intentional: Rust's `\<newline>` line-continuation in a normal string
        // literal consumes all subsequent ASCII whitespace, which would strip Python's
        // indentation and produce `IndentationError: expected an indented block`. With a raw
        // string the leading whitespace on each line is preserved verbatim.
        let script = format!(
            r#"import threading, time
buf = bytearray(64 * 1024 * 1024)
for i in range(0, len(buf), 4096):
    buf[i] = 1
def f():
    while True:
        time.sleep(1)
for _ in range({N_THREADS}):
    threading.Thread(target=f, daemon=True).start()
time.sleep(30)
"#
        );

        let temp_dir = tempfile::tempdir().unwrap();
        let config = ResourceMonitorConfig {
            sample_interval_seconds: 1,
            jobs: Some(JobMonitorConfig {
                enabled: true,
                granularity: MonitorGranularity::Summary,
            }),
            ..ResourceMonitorConfig::default()
        };
        let monitor =
            ResourceMonitor::new(config, temp_dir.path().to_path_buf(), "threads".into()).unwrap();

        let mut child = Command::new("python3")
            .args(["-u", "-c", &script])
            .spawn()
            .expect("spawn python3");
        let pid = child.id();

        monitor
            .start_monitoring(pid, 1, "threaded-job".to_string(), None)
            .unwrap();

        // Wait long enough for the allocator to commit pages, the threads to spawn, and the
        // 1s-interval sampler to fire at least twice.
        thread::sleep(Duration::from_millis(2500));

        // Read ground-truth VmRSS straight from /proc *before* tearing the child down; this is
        // the same number sysinfo would report for the single TGID entry.
        let status = std::fs::read_to_string(format!("/proc/{}/status", pid))
            .expect("read /proc/<pid>/status");
        let vm_rss_bytes: u64 = status
            .lines()
            .find_map(|l| {
                l.strip_prefix("VmRSS:")
                    .and_then(|v| v.split_whitespace().next())
            })
            .and_then(|kb| kb.parse::<u64>().ok())
            .map(|kb| kb * 1024)
            .expect("parse VmRSS");

        let metrics = monitor
            .stop_monitoring(pid)
            .expect("stop_monitoring returns metrics");

        let _ = child.kill();
        let _ = child.wait();
        let _ = monitor.shutdown();

        // Sanity check: VmRSS must be large enough that the bug would be obvious.
        assert!(
            vm_rss_bytes >= 32 * 1024 * 1024,
            "VmRSS={vm_rss_bytes}B too small to make this test discriminating; \
             did the 64 MiB allocation get optimized out?"
        );

        // With the bug, peak_memory_bytes would be ≥ (1 + N_THREADS) × VmRSS ≈ 21x. We require
        // it to stay within 3x of true RSS, which is generous for sample-vs-final-read drift,
        // any genuine helper subprocesses, and rounding, but still catches per-thread inflation
        // by a wide margin.
        let upper_bound = vm_rss_bytes.saturating_mul(3);
        assert!(
            metrics.peak_memory_bytes <= upper_bound,
            "peak_memory_bytes={} exceeded 3x VmRSS={}B (with {} threads, the per-thread \
             inflation bug would push this to ~{}B)",
            metrics.peak_memory_bytes,
            vm_rss_bytes,
            N_THREADS,
            vm_rss_bytes.saturating_mul((N_THREADS as u64) + 1),
        );
    }

    /// `stop_monitoring` is called once per completed job, serially, and blocks until the
    /// monitoring thread replies. The reply must not wait for the loop's 100ms tick, or each job
    /// runner is capped at about 10 completions per second.
    #[test]
    fn stop_monitoring_replies_without_waiting_for_tick() {
        const N: u32 = 20;
        let temp_dir = tempfile::tempdir().unwrap();
        let config = ResourceMonitorConfig {
            jobs: Some(JobMonitorConfig {
                enabled: true,
                granularity: MonitorGranularity::Summary,
            }),
            ..ResourceMonitorConfig::default()
        };
        let monitor =
            ResourceMonitor::new(config, temp_dir.path().to_path_buf(), "latency".into()).unwrap();
        let pid = std::process::id();

        let start = Instant::now();
        for i in 0..N {
            monitor
                .start_monitoring(pid, i64::from(i), format!("job{i}"), None)
                .unwrap();
            assert!(monitor.stop_monitoring(pid).is_some());
        }
        let elapsed = start.elapsed();
        let _ = monitor.shutdown();

        // Waiting out the tick costs about N x 100ms = 2s. Allow 1s for slow CI machines.
        assert!(
            elapsed < Duration::from_secs(1),
            "{N} stop_monitoring round trips took {elapsed:?}"
        );
    }
}
