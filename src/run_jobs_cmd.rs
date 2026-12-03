use crate::client::apis;
use crate::client::apis::configuration::{Configuration, TlsConfig};
use crate::client::commands::get_env_user_name;
use crate::client::commands::select_workflow_interactively;
use crate::client::job_runner::{JobRunner, WorkerResult};
use crate::client::log_paths::get_job_runner_log_file;
use crate::client::utils::detect_nvidia_gpus;
use crate::client::workflow_manager::WorkflowManager;
use crate::config::TorcConfig;
use crate::models;
use crate::time_utils::duration_string_to_seconds;
use chrono::{DateTime, Utc};
use clap::Parser;
use env_logger::Builder;
use log::{error, info};
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use sysinfo::{CpuRefreshKind, MemoryRefreshKind, RefreshKind, System};

/// A writer that writes to stderr and a file.
struct MultiWriter {
    console: std::io::Stderr,
    file: File,
}

impl Write for MultiWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.console.write_all(buf)?;
        self.file.write_all(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.console.flush()?;
        self.file.flush()
    }
}

#[derive(Parser, Debug)]
#[command(about = "Run jobs locally on the current node", long_about = None)]
pub struct Args {
    /// Workflow ID
    #[arg()]
    pub workflow_id: Option<i64>,
    /// URL of torc server
    #[arg(short, long, default_value = "http://localhost:8080/torc-service/v1")]
    pub url: String,
    /// Output directory for jobs
    #[arg(short, long, default_value = "torc_output")]
    pub output_dir: PathBuf,
    /// Job completion poll interval in seconds
    #[arg(short, long, default_value = "5.0")]
    pub poll_interval: f64,
    /// Upper bound (seconds) on the adaptive claim/poll backoff. After an
    /// iteration with no completions and no claimed jobs, the wait between
    /// iterations doubles from `poll_interval` toward this cap and resets on
    /// any progress. Set to `poll_interval` or lower to disable backoff.
    /// Falls back to `client.run.claim_backoff_max_secs` in config (default 300).
    #[arg(long, value_parser = crate::client::utils::parse_finite_non_negative_secs)]
    pub claim_backoff_max_secs: Option<f64>,
    /// Maximum number of parallel jobs to run concurrently.
    /// When NOT set: Uses resource-based job allocation (considers CPU, memory, GPU requirements).
    /// When set: Uses simple queue-based allocation with this parallel limit (ignores resource requirements).
    #[arg(long)]
    pub max_parallel_jobs: Option<i64>,
    /// Time limit for jobs
    #[arg(long)]
    pub time_limit: Option<String>,
    /// End time for job execution
    #[arg(long)]
    pub end_time: Option<String>,
    /// Number of CPUs
    #[arg(long)]
    pub num_cpus: Option<i64>,
    /// Memory in GB
    #[arg(long)]
    pub memory_gb: Option<f64>,
    /// Number of GPUs
    #[arg(long)]
    pub num_gpus: Option<i64>,
    /// Number of nodes
    #[arg(long)]
    pub num_nodes: Option<i64>,
    /// Scheduler config ID
    #[arg(long)]
    pub scheduler_config_id: Option<i64>,
    /// Only claim jobs whose every label is in this set. Repeat the flag or
    /// separate labels with commas. Without it, only unlabeled jobs are claimed.
    #[arg(long = "label", value_delimiter = ',', value_parser = crate::models::parse_label)]
    pub labels: Vec<String>,
    /// Ignore the idle timeout while the workflow still has unfinished jobs this
    /// runner can claim (its labels, or unlabeled when no --label is given).
    #[arg(long)]
    pub persistent: bool,
    /// Log prefix
    #[arg(long)]
    pub log_prefix: Option<String>,
    /// CPU affinity CPUs per job
    #[arg(long)]
    pub cpu_affinity_cpus_per_job: Option<i64>,
    /// Log level (error, warn, info, debug, trace)
    #[arg(long, default_value = "info")]
    pub log_level: String,
    /// Password for authentication (can also use TORC_PASSWORD env var)
    #[arg(long, env = "TORC_PASSWORD", hide_env_values = true)]
    pub password: Option<String>,
    /// Path to a PEM-encoded CA certificate to trust for TLS connections
    #[arg(long, env = "TORC_TLS_CA_CERT")]
    pub tls_ca_cert: Option<String>,
    /// Skip TLS certificate verification (for testing only)
    #[arg(long, env = "TORC_TLS_INSECURE")]
    pub tls_insecure: bool,
    /// Cookie header value for authentication (e.g., from browser-based MFA)
    #[arg(long, env = "TORC_COOKIE_HEADER", hide_env_values = true)]
    pub cookie_header: Option<String>,
}

fn resolve_end_time(
    end_time: Option<&str>,
    time_limit: Option<&str>,
) -> Result<Option<DateTime<Utc>>, String> {
    if let Some(end_time_str) = end_time {
        return end_time_str
            .parse::<DateTime<Utc>>()
            .map(Some)
            .map_err(|e| format!("Error parsing end_time: {}", e));
    }

    if let Some(time_limit_str) = time_limit {
        let seconds = duration_string_to_seconds(time_limit_str)
            .map_err(|e| format!("Error parsing time_limit '{}': {}", time_limit_str, e))?;
        return Ok(Some(Utc::now() + chrono::Duration::seconds(seconds)));
    }

    Ok(None)
}

pub fn run(args: &Args) -> WorkerResult {
    let hostname = hostname::get()
        .expect("Failed to get hostname")
        .into_string()
        .expect("Hostname is not valid UTF-8");
    let tls = TlsConfig {
        ca_cert_path: args.tls_ca_cert.as_ref().map(std::path::PathBuf::from),
        insecure: args.tls_insecure,
    };
    let mut config = Configuration::with_tls(tls);
    config.base_path = args.url.clone();

    // Set up authentication if password is provided
    if let Some(ref password) = args.password {
        let username = get_env_user_name();
        config.basic_auth = Some((username, Some(password.clone())));
    }

    // Set cookie header for authentication (e.g., from browser-based MFA)
    if let Some(ref cookie_header) = args.cookie_header {
        config.cookie_header = Some(cookie_header.clone());
        if let Err(e) = config.apply_cookie_header() {
            eprintln!("Error applying cookie header: {e}");
            std::process::exit(1);
        }
    }
    let user = get_env_user_name();
    let workflow_id = args.workflow_id.unwrap_or_else(|| {
        select_workflow_interactively(&config, &user).unwrap_or_else(|e| {
            eprintln!("Error selecting workflow: {}", e);
            std::process::exit(1);
        })
    });
    let workflow = match apis::workflows_api::get_workflow(&config, workflow_id) {
        Ok(workflow) => workflow,
        Err(e) => {
            eprintln!("Error getting workflow: {}", e);
            std::process::exit(1);
        }
    };

    // Check if all jobs are uninitialized and initialize the workflow if needed
    match apis::workflows_api::is_workflow_uninitialized(&config, workflow_id) {
        Ok(response) => {
            if let Some(is_uninitialized) =
                response.get("is_uninitialized").and_then(|v| v.as_bool())
                && is_uninitialized
            {
                eprintln!(
                    "Workflow {} has all jobs uninitialized. Initializing workflow...",
                    workflow_id
                );
                let torc_config = TorcConfig::load().unwrap_or_default();
                let workflow_manager =
                    WorkflowManager::new(config.clone(), torc_config, workflow.clone());
                match workflow_manager.initialize(false) {
                    Ok(()) => {
                        eprintln!("Successfully initialized workflow {}", workflow_id);
                    }
                    Err(e) => {
                        eprintln!("Error initializing workflow: {}", e);
                        std::process::exit(1);
                    }
                }
            }
            // If workflow is already initialized, proceed to run it
            // (no action needed, just continue)
        }
        Err(e) => {
            eprintln!("Error checking if workflow is uninitialized: {}", e);
            std::process::exit(1);
        }
    }

    let run_id = match apis::workflows_api::get_workflow(&config, workflow_id) {
        Ok(workflow) => workflow.run_id.unwrap_or(0),
        Err(e) => {
            eprintln!("Error getting workflow: {}", e);
            std::process::exit(1);
        }
    };

    // Create output directory if it doesn't exist
    if let Err(e) = std::fs::create_dir_all(&args.output_dir) {
        eprintln!(
            "Error creating output directory {}: {}",
            args.output_dir.display(),
            e
        );
        std::process::exit(1);
    }

    let log_file_path =
        get_job_runner_log_file(args.output_dir.clone(), &hostname, workflow_id, run_id);
    let log_file = match File::create(&log_file_path) {
        Ok(file) => file,
        Err(e) => {
            eprintln!("Error creating log file {}: {}", log_file_path, e);
            std::process::exit(1);
        }
    };

    let multi_writer = MultiWriter {
        console: std::io::stderr(),
        file: log_file,
    };

    // Accept a bare level ("debug") or module filters ("torc=debug"), like other commands.
    let mut builder = Builder::new();
    builder
        .target(env_logger::Target::Pipe(Box::new(multi_writer)))
        .parse_filters(&args.log_level)
        .try_init()
        .ok(); // Ignore error if logger is already initialized

    info!("Starting job runner");
    info!("Hostname: {}", hostname);
    info!("Output directory: {}", args.output_dir.display());
    info!("Log file: {}", log_file_path);

    let parsed_end_time =
        match resolve_end_time(args.end_time.as_deref(), args.time_limit.as_deref()) {
            Ok(end_time) => end_time,
            Err(e) => {
                error!("{}", e);
                std::process::exit(1);
            }
        };

    // Use new_with_specifics to only refresh CPU and memory, avoiding user enumeration
    // which can crash on HPC systems with large LDAP user databases
    let refresh_kind = RefreshKind::nothing()
        .with_cpu(CpuRefreshKind::everything())
        .with_memory(MemoryRefreshKind::everything());
    let mut system = System::new_with_specifics(refresh_kind);
    system.refresh_cpu_all();
    system.refresh_memory();
    let system_cpus = system.cpus().len() as i64;
    let system_memory_gb = (system.total_memory() as f64) / (1024.0 * 1024.0 * 1024.0);
    let system_gpus = detect_nvidia_gpus();

    let mut resources = models::ComputeNodesResources::new(
        args.num_cpus.unwrap_or(system_cpus),
        args.memory_gb.unwrap_or(system_memory_gb),
        args.num_gpus.unwrap_or(system_gpus),
        args.num_nodes.unwrap_or(1),
    );
    resources.time_limit.clone_from(&args.time_limit);
    let labels = (!args.labels.is_empty()).then(|| args.labels.clone());
    resources.labels.clone_from(&labels);
    let pid = std::process::id() as i64;
    let unique_label = format!("wf{}_h{}_r{}", workflow_id, hostname, run_id);

    let mut compute_node_model = models::ComputeNodeModel::new(
        workflow_id,
        hostname.clone(),
        pid,
        Utc::now().to_rfc3339(),
        resources.num_cpus,
        resources.memory_gb,
        resources.num_gpus,
        resources.num_nodes,
        "local".to_string(),
        None,
    );
    compute_node_model.is_active = Some(true);
    compute_node_model.labels = labels;

    let compute_node =
        match apis::compute_nodes_api::create_compute_node(&config, compute_node_model) {
            Ok(node) => node,
            Err(e) => {
                error!("Error creating compute node: {}", e);
                std::process::exit(1);
            }
        };

    let mut job_runner = JobRunner::new(
        config.clone(),
        workflow,
        run_id,
        compute_node.id.expect("Compute node ID should be set"),
        args.output_dir.clone(),
        args.poll_interval,
        args.max_parallel_jobs,
        args.time_limit.clone(),
        parsed_end_time,
        resources,
        args.scheduler_config_id,
        args.log_prefix.clone(),
        args.cpu_affinity_cpus_per_job,
        false,
        unique_label,
        None, // No per-node tracking for local runner
    );
    job_runner.override_claim_backoff_max_secs(args.claim_backoff_max_secs);
    job_runner.set_persistent(args.persistent);

    register_signal_handlers(&job_runner);

    match job_runner.run_worker() {
        Ok(result) => {
            info!(
                "Job runner completed successfully (had_failures={}, had_terminations={})",
                result.had_failures, result.had_terminations
            );
            result
        }
        Err(e) => {
            error!("Job runner failed: {}", e);
            die_by_termination_signal();
            std::process::exit(1);
        }
    }
}

/// The SIGINT or SIGHUP that ended the run, or 0. See [`die_by_termination_signal`].
#[cfg(unix)]
static INTERRUPTED_BY: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

/// End this process by the SIGINT or SIGHUP that stopped the job runner, if one did.
///
/// The runner handles these signals to stop its jobs and record them. Without a handler
/// they would end the process, and callers rely on that: a shell script stops at Ctrl-C
/// only if the command it was running died by SIGINT. So call this once the cleanup is
/// done. SIGTERM is not re-raised: `torc run` has always exited normally on it.
pub fn die_by_termination_signal() {
    #[cfg(unix)]
    {
        let signal = INTERRUPTED_BY.load(std::sync::atomic::Ordering::SeqCst);
        if signal != 0 {
            // Does not return: the default action of both signals ends the process.
            let _ = signal_hook::low_level::emulate_default_handler(signal);
        }
    }
}

/// SIGCHLD wakes the runner as soon as a job exits. SIGTERM (e.g., Stop in torc-dash, or `kill`),
/// SIGINT (Ctrl-C) and SIGHUP (closed terminal) terminate the running jobs and end the run, as
/// the Slurm runner does at walltime, instead of exiting and leaving the jobs orphaned and marked
/// running. Jobs run in sessions of their own, so they do not get these signals from the
/// terminal themselves. A second signal ends the grace period: the jobs are sent SIGKILL.
#[cfg(unix)]
fn register_signal_handlers(job_runner: &JobRunner) {
    use signal_hook::consts::{SIGCHLD, SIGHUP, SIGINT, SIGTERM};
    use signal_hook::iterator::Signals;
    use std::sync::atomic::Ordering;

    let wakeup = job_runner.get_wakeup_handle();
    let termination_flag = job_runner.get_termination_flag();
    let kill_flag = job_runner.get_kill_flag();
    let mut handled = vec![SIGCHLD, SIGTERM];
    // A signal that is ignored at startup must stay ignored: SIGHUP under `nohup`, SIGINT
    // for a command that a script started in the background.
    for signal in [SIGINT, SIGHUP] {
        if !signal_is_ignored(signal) {
            handled.push(signal);
        }
    }
    let mut signals = match Signals::new(&handled) {
        Ok(s) => s,
        Err(e) => {
            error!(
                "Failed to register signal handlers ({}); subprocess completions will be observed only on the poll interval",
                e
            );
            return;
        }
    };

    std::thread::spawn(move || {
        unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            for sig in &handled {
                libc::sigaddset(&mut set, *sig);
            }
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
        }
        for sig in signals.forever() {
            match sig {
                SIGCHLD => wakeup.notify(),
                SIGTERM | SIGINT | SIGHUP => {
                    let name = signal_hook::low_level::signal_name(sig).unwrap_or("signal");
                    if termination_flag.swap(true, Ordering::SeqCst) {
                        info!("Received {} again. Killing running jobs.", name);
                        kill_flag.store(true, Ordering::SeqCst);
                    } else {
                        info!("Received {}. Terminating running jobs.", name);
                        if sig != SIGTERM {
                            INTERRUPTED_BY.store(sig, Ordering::SeqCst);
                        }
                    }
                    wakeup.notify();
                }
                _ => {}
            }
        }
    });
}

/// True if the signal is ignored by this process.
#[cfg(unix)]
fn signal_is_ignored(signal: libc::c_int) -> bool {
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        libc::sigaction(signal, std::ptr::null(), &mut action) == 0
            && action.sa_sigaction == libc::SIG_IGN
    }
}

#[cfg(not(unix))]
fn register_signal_handlers(_job_runner: &JobRunner) {}

#[cfg(test)]
mod tests {
    use super::resolve_end_time;
    use chrono::{Duration, Utc};

    #[test]
    fn test_resolve_end_time_prefers_explicit_end_time() {
        let explicit = "2026-03-15T12:00:00Z";
        let resolved = resolve_end_time(Some(explicit), Some("PT1H")).unwrap();

        assert_eq!(resolved.unwrap().to_rfc3339(), "2026-03-15T12:00:00+00:00");
    }

    #[test]
    fn test_resolve_end_time_from_time_limit() {
        let before = Utc::now();
        let resolved = resolve_end_time(None, Some("PT1M")).unwrap().unwrap();
        let after = Utc::now();

        assert!(resolved >= before + Duration::seconds(60));
        assert!(resolved <= after + Duration::seconds(60));
    }

    #[test]
    fn test_resolve_end_time_rejects_invalid_time_limit() {
        let err = resolve_end_time(None, Some("not-a-duration")).unwrap_err();
        assert!(err.contains("Error parsing time_limit"));
    }
}
