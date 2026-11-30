//! Slurm scheduler interface implementation

use anyhow::{Context, Result};
use chrono::{DateTime, Local, NaiveDateTime, TimeZone, Utc};
use log::{debug, error, info, trace, warn};
use regex::Regex;
use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::Duration;
use sysinfo::{MemoryRefreshKind, RefreshKind, System};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use super::common::{HpcJobInfo, HpcJobStats, HpcJobStatus};
use super::hpc_interface::HpcInterface;
use crate::client::workflow_spec::validate_srun_mpi_value;

/// Slurm scheduler implementation
pub struct SlurmInterface {
    user: String,
    sbatch_regex: Regex,
}

impl SlurmInterface {
    /// Create a new Slurm interface
    pub fn new() -> Result<Self> {
        // Use the real scheduler account, not TORC_USERNAME, which only overrides
        // Torc API/workflow ownership.
        let user = env::var("USER").or_else(|_| env::var("USERNAME"))?;
        let sbatch_regex = Regex::new(r"Submitted batch job (\d+)")?;

        Ok(Self { user, sbatch_regex })
    }

    /// Map Slurm status to HpcJobStatus
    fn map_status(slurm_status: &str) -> HpcJobStatus {
        match slurm_status {
            "PENDING" | "CONFIGURING" => HpcJobStatus::Queued,
            "RUNNING" => HpcJobStatus::Running,
            "COMPLETED" | "COMPLETING" => HpcJobStatus::Complete,
            _ => HpcJobStatus::Unknown,
        }
    }

    /// Get the squeue executable path (allows for testing with fake binary)
    fn get_squeue_exec() -> String {
        env::var("TORC_FAKE_SQUEUE").unwrap_or_else(|_| "squeue".to_string())
    }

    /// Get the sbatch executable path (allows for testing with fake binary)
    fn get_sbatch_exec() -> String {
        env::var("TORC_FAKE_SBATCH").unwrap_or_else(|_| "sbatch".to_string())
    }

    /// Get the scancel executable path (allows for testing with fake binary)
    fn get_scancel_exec() -> String {
        env::var("TORC_FAKE_SCANCEL").unwrap_or_else(|_| "scancel".to_string())
    }

    /// Run a command with retries for transient errors.
    ///
    /// Set `strip_job_env` only for commands that submit new jobs (sbatch), so the current
    /// allocation's Slurm/PMI env does not leak into them. Other commands (e.g. squeue) may
    /// rely on user-set `SLURM_*` input vars such as `SLURM_CLUSTERS`.
    fn run_command_with_retries(
        &self,
        cmd: &str,
        args: &[&str],
        num_retries: usize,
        retry_delay_secs: u64,
        ignore_errors: &[&str],
        strip_job_env: bool,
    ) -> Result<(i32, String, String)> {
        let mut attempts = 0;
        loop {
            attempts += 1;
            trace!("Running command: {} {:?} (attempt {})", cmd, args, attempts);

            let mut command = Command::new(cmd);
            command.args(args);
            if strip_job_env {
                super::slurm::remove_inherited_job_env(&mut command);
            }
            let output = command.output()?;

            let stdout = String::from_utf8_lossy(&output.stdout).to_string();
            let stderr = String::from_utf8_lossy(&output.stderr).to_string();
            let return_code = output.status.code().unwrap_or(-1);

            // Check if this is an ignorable error
            let should_ignore = ignore_errors
                .iter()
                .any(|err| stderr.contains(err) || stdout.contains(err));

            if return_code == 0 || should_ignore || attempts >= num_retries {
                return Ok((return_code, stdout, stderr));
            }

            warn!(
                "Command failed (attempt {}/{}): {} - {}",
                attempts, num_retries, return_code, stderr
            );

            if attempts < num_retries {
                thread::sleep(Duration::from_secs(retry_delay_secs));
            }
        }
    }
}

/// Single-quote `s` for the shell (and for `#SBATCH` lines, which sbatch parses with the same
/// quoting rules) unless it only has characters that need no quoting. Plain paths stay as they
/// are, so a leading `~` still expands.
fn shell_quote_if_needed(s: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || "/._-~+:=@%,".contains(c);
    if !s.is_empty() && s.chars().all(safe) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

impl HpcInterface for SlurmInterface {
    fn cancel_job(&self, job_id: &str) -> Result<i32> {
        let scancel = Self::get_scancel_exec();
        let output = Command::new(&scancel).arg(job_id).output()?;

        let return_code = output.status.code().unwrap_or(-1);
        if return_code != 0 {
            let stderr = String::from_utf8_lossy(&output.stderr);
            error!("Failed to cancel Slurm job {}: {}", job_id, stderr);
        } else {
            info!("Canceled Slurm job {}", job_id);
        }

        Ok(return_code)
    }

    fn get_status(&self, job_id: &str) -> Result<HpcJobInfo> {
        let field_names = ["jobid", "name", "state"];
        let format = field_names.join(",");
        let squeue = Self::get_squeue_exec();

        // No `-u` filter: the job ID is specific, and squeue ANDs `-u` with `-j`, so a
        // shared workflow's allocation submitted by another user would look gone.
        let (return_code, stdout, stderr) = self.run_command_with_retries(
            &squeue,
            &["--Format", &format, "-h", "-j", job_id],
            6,
            10,
            &["Invalid job id specified"],
            false,
        )?;

        if return_code != 0 {
            if stderr.contains("Invalid job id specified") {
                return Ok(HpcJobInfo::none());
            }

            return Err(anyhow::anyhow!(
                "squeue command failed: {} - {}",
                return_code,
                stderr
            ));
        }

        trace!("squeue output: [{}]", stdout);
        let fields: Vec<&str> = stdout.split_whitespace().collect();

        if fields.is_empty() {
            // No jobs are currently running
            return Ok(HpcJobInfo::none());
        }

        if fields.len() != field_names.len() {
            return Err(anyhow::anyhow!(
                "Unexpected squeue output format: got {} fields, expected {}",
                fields.len(),
                field_names.len()
            ));
        }

        Ok(HpcJobInfo::new(
            fields[0].to_string(),
            fields[1].to_string(),
            Self::map_status(fields[2]),
        ))
    }

    fn get_statuses(&self) -> Result<HashMap<String, HpcJobStatus>> {
        let field_names = ["jobid", "state"];
        let format = field_names.join(",");
        let squeue = Self::get_squeue_exec();

        let (return_code, stdout, stderr) = self.run_command_with_retries(
            &squeue,
            &["-u", &self.user, "--Format", &format, "-h"],
            6,
            10,
            &[],
            false,
        )?;

        if return_code != 0 {
            return Err(anyhow::anyhow!(
                "squeue command failed: {} - {}",
                return_code,
                stderr
            ));
        }

        trace!("squeue output: [{}]", stdout);

        let mut statuses = HashMap::new();
        for line in stdout.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }

            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.len() != field_names.len() {
                warn!("Skipping malformed squeue line: {}", line);
                continue;
            }

            let job_id = fields[0].to_string();
            let status = Self::map_status(fields[1]);
            statuses.insert(job_id, status);
        }

        Ok(statuses)
    }

    fn create_submission_script(
        &self,
        name: &str,
        server_url: &str,
        workflow_id: i64,
        output_path: &str,
        poll_interval: i32,
        max_parallel_jobs: Option<i32>,
        filename: &Path,
        config: &HashMap<String, String>,
        start_one_worker_per_node: bool,
        srun_mpi: Option<&str>,
        tls_ca_cert: Option<&str>,
        tls_insecure: bool,
        startup_delay_seconds: u64,
        claim_backoff_max_secs: Option<f64>,
        monitor_idle_nodes: bool,
    ) -> Result<()> {
        // The output path can be absolute (a runner scheduling a later stage passes the
        // workflow's submission directory), so it may contain spaces.
        let output_path = &shell_quote_if_needed(output_path);
        let mut script = format!(
            "#!/bin/bash\n\
             #SBATCH --account={}\n\
             #SBATCH --job-name={}\n\
             #SBATCH --time={}\n\
             #SBATCH --output={}/slurm_output_wf{}_sl%j.o\n\
             #SBATCH --error={}/slurm_output_wf{}_sl%j.e\n",
            config
                .get("account")
                .context("Missing 'account' in config")?,
            name,
            config
                .get("walltime")
                .context("Missing 'walltime' in config")?,
            output_path,
            workflow_id,
            output_path,
            workflow_id
        );

        // Add other SBATCH parameters
        for (key, value) in config.iter() {
            if key == "account" || key == "walltime" || key == "extra" {
                continue;
            }

            let param_name = key.replace('_', "-");
            script.push_str(&format!("#SBATCH --{}={}\n", param_name, value));
        }

        // Add extra parameter if present
        if let Some(extra) = config.get("extra") {
            script.push_str(&format!("#SBATCH {}\n", extra));
        }

        script.push('\n');

        // Build the torc-slurm-job-runner command
        let mut command = format!(
            "torc-slurm-job-runner {} {} {} --poll-interval {}",
            server_url, workflow_id, output_path, poll_interval
        );

        if let Some(max_jobs) = max_parallel_jobs {
            command.push_str(&format!(" --max-parallel-jobs {}", max_jobs));
        }

        if let Some(secs) = claim_backoff_max_secs {
            command.push_str(&format!(" --claim-backoff-max-secs {}", secs));
        }

        // Propagate TLS settings as CLI flags.
        // Values are single-quoted to prevent shell interpretation of special characters.
        if let Some(ca_cert) = tls_ca_cert {
            let escaped = ca_cert.replace('\'', "'\\''");
            command.push_str(&format!(" --tls-ca-cert '{}'", escaped));
        }
        if tls_insecure {
            command.push_str(" --tls-insecure");
        }

        if startup_delay_seconds > 0 {
            command.push_str(&format!(
                " --startup-delay-seconds {}",
                startup_delay_seconds
            ));
        }

        // Unset conflicting Slurm memory variables.
        // These can be inherited from a parent allocation and conflict with --mem.
        // We only unset SLURM_MEM_PER_CPU and SLURM_MEM_PER_GPU since those conflict
        // with the --mem directive (which sets SLURM_MEM_PER_NODE).
        // SLURM_MEM_PER_NODE is needed by torc-slurm-job-runner to report resources.
        script.push_str("unset SLURM_MEM_PER_CPU SLURM_MEM_PER_GPU\n");
        if start_one_worker_per_node {
            command.push_str(" --is-subtask");
            // --wait=0: do not terminate remaining tasks when the first one exits.
            //   torc workers self-retire when idle ("No jobs claimed for N seconds"),
            //   so staggered exits are normal. Without this, clusters that set
            //   slurm.conf's WaitTime > 0 (e.g. WaitTime=30 on LLNL Dane) will
            //   SIGKILL the still-working peers shortly after the first worker
            //   exits cleanly.
            // --kill-on-bad-exit=0: a single worker crash must not take down peers
            //   that are still running user jobs; failure handling is the server's job.
            script.push_str("srun --ntasks-per-node=1 --wait=0 --kill-on-bad-exit=0 ");
            if let Some(mpi_mode) = srun_mpi {
                validate_srun_mpi_value(mpi_mode).map_err(anyhow::Error::msg)?;
                script.push_str(&format!("--mpi={} ", mpi_mode.trim()));
            }
        }
        if monitor_idle_nodes {
            // One sampler per non-head node. --overlap: the step reserves no CPUs/memory,
            // so job steps (srun --exact, MPI launches) still get whole nodes. The head
            // node is excluded because the runner already monitors itself there.
            let mut monitor = format!("torc --url {}", server_url);
            if let Some(ca_cert) = tls_ca_cert {
                let escaped = ca_cert.replace('\'', "'\\''");
                monitor.push_str(&format!(" --tls-ca-cert '{}'", escaped));
            }
            if tls_insecure {
                monitor.push_str(" --tls-insecure");
            }
            monitor.push_str(&format!(
                " monitor-node -w {} --output-dir {}",
                workflow_id, output_path
            ));
            script.push_str(&format!(
                "if [ \"${{SLURM_JOB_NUM_NODES:-1}}\" -gt 1 ]; then\n    \
                 srun --overlap --nodes=$((SLURM_JOB_NUM_NODES - 1)) \
                 --ntasks=$((SLURM_JOB_NUM_NODES - 1)) --ntasks-per-node=1 \
                 --exclude=\"$SLURMD_NODENAME\" --job-name=torc-monitor-node \
                 --wait=0 --kill-on-bad-exit=0 {} &\n    \
                 TORC_MONITOR_PID=$!\nfi\n",
                monitor
            ));
        }
        script.push_str(&command);
        script.push('\n');
        if monitor_idle_nodes {
            // srun turns SIGTERM/SIGHUP into SIGKILL for its tasks but forwards any
            // other signal as-is, so SIGUSR1 is what lets monitor-node flush and exit.
            script.push_str(
                "TORC_RC=$?\n\
                 if [ -n \"${TORC_MONITOR_PID:-}\" ]; then\n    \
                 kill -USR1 \"$TORC_MONITOR_PID\" 2>/dev/null\n    \
                 wait \"$TORC_MONITOR_PID\"\nfi\n\
                 exit $TORC_RC\n",
            );
        }

        fs::write(filename, script)
            .with_context(|| format!("Failed to write submission script to {:?}", filename))?;

        // Make the script executable
        #[cfg(unix)]
        {
            let mut perms = fs::metadata(filename)?.permissions();
            perms.set_mode(0o755);
            fs::set_permissions(filename, perms)?;
        }

        debug!("Created submission script: {:?}", filename);
        Ok(())
    }

    fn get_current_job_id(&self) -> String {
        env::var("SLURM_JOB_ID").expect("SLURM_JOB_ID environment variable not set")
    }

    fn get_environment_variables(&self) -> HashMap<String, String> {
        env::vars().filter(|(k, _)| k.contains("SLURM")).collect()
    }

    fn get_job_end_time(&self) -> Result<DateTime<Utc>> {
        // Check for fake/test mode
        if env::var("TORC_FAKE_SBATCH").is_ok() {
            return Ok(Utc::now() + chrono::Duration::days(10));
        }

        let job_id = self.get_current_job_id();
        let squeue = Self::get_squeue_exec();

        let output = Command::new(&squeue)
            .args(["-j", &job_id, "--format='%20e'"])
            .output()?;

        if !output.status.success() {
            return Err(anyhow::anyhow!("Failed to get job end time"));
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let cleaned = stdout.trim().replace('\'', "");
        let lines: Vec<&str> = cleaned.split('\n').collect();

        if lines.len() < 2 {
            return Err(anyhow::anyhow!("Unexpected squeue output format"));
        }

        let timestamp = lines[1].trim();
        let naive_dt = NaiveDateTime::parse_from_str(timestamp, "%Y-%m-%dT%H:%M:%S")
            .expect("Failed to parse timestamp");
        let local_dt = Local.from_local_datetime(&naive_dt).unwrap();
        let utc_dt = local_dt.with_timezone(&Utc);
        Ok(utc_dt)
    }

    fn get_job_stats(&self, job_id: &str) -> Result<HpcJobStats> {
        let mut sacct_cmd = Command::new("sacct");
        sacct_cmd.args([
            "-j",
            job_id,
            "--format=JobID,JobName%20,state,start,end,Account,Partition%15,QOS",
        ]);
        debug!("sacct command for job {}: {:?}", job_id, sacct_cmd);
        let output = sacct_cmd.output()?;

        if !output.status.success() {
            return Err(anyhow::anyhow!("Failed to run sacct command"));
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let lines: Vec<&str> = stdout.trim().split('\n').collect();

        if lines.len() != 6 {
            return Err(anyhow::anyhow!(
                "Unknown sacct output format: expected 6 lines, got {}",
                lines.len()
            ));
        }

        // Parse the job data line (3rd line, index 2)
        let fields: Vec<&str> = lines[2].split_whitespace().collect();

        if fields[0] != job_id {
            return Err(anyhow::anyhow!(
                "sacct returned unexpected job_id: {}",
                fields[0]
            ));
        }

        let fmt = "%Y-%m-%dT%H:%M:%S";
        let start = DateTime::parse_from_str(fields[3], fmt)?.with_timezone(&Utc);

        let end = if fields[4] == "Unknown" {
            None
        } else {
            Some(DateTime::parse_from_str(fields[4], fmt)?.with_timezone(&Utc))
        };

        Ok(HpcJobStats {
            hpc_job_id: job_id.to_string(),
            name: fields[1].to_string(),
            start,
            end,
            state: fields[2].to_string(),
            account: fields[5].to_string(),
            partition: fields[6].to_string(),
            qos: fields[7].to_string(),
        })
    }

    fn get_local_scratch(&self) -> Result<String> {
        if let Ok(value) = env::var("TMPDIR") {
            return Ok(value);
        }

        Ok(env::temp_dir().to_string_lossy().to_string())
    }

    fn get_memory_gb(&self) -> f64 {
        // Prefer SLURM_MEM_PER_NODE if available, as it reflects the allocated memory.
        match env::var("SLURM_MEM_PER_NODE") {
            Ok(mem_str) => {
                match mem_str.parse::<f64>() {
                    Ok(mem_mb) => {
                        return mem_mb / 1024.0;
                    }
                    Err(_) => {
                        // Warn if the env var is set but unparseable
                        error!(
                            "SLURM_MEM_PER_NODE='{}' is not a valid number. \
                             Falling back to system memory.",
                            mem_str
                        );
                    }
                }
            }
            Err(_) => {
                // SLURM_MEM_PER_NODE not set; this is normal when user doesn't specify --mem
            }
        }

        // Fall back to system total memory if SLURM_MEM_PER_NODE is unavailable or invalid
        // Note: This may not be correct for shared nodes, as it returns the total
        // memory on the node rather than the allocation. However, this is the best
        // we can do when SLURM_MEM_PER_NODE is not set (the user did not set --mem).
        // Use new_with_specifics to only refresh memory, avoiding user enumeration
        // which can crash on HPC systems with large LDAP user databases
        let sys = System::new_with_specifics(
            RefreshKind::nothing().with_memory(MemoryRefreshKind::everything()),
        );
        // sysinfo::System::total_memory() returns bytes; convert to GiB
        sys.total_memory() as f64 / (1024.0 * 1024.0 * 1024.0)
    }

    fn get_node_id(&self) -> String {
        env::var("SLURM_NODEID").expect("SLURM_NODEID not set")
    }

    fn get_num_cpus(&self) -> usize {
        let cpus = env::var("SLURM_CPUS_ON_NODE").expect("SLURM_CPUS_ON_NODE not set");
        cpus.parse().expect("Failed to parse SLURM_CPUS_ON_NODE")
    }

    fn get_num_cpus_per_task(&self) -> usize {
        match env::var("SLURM_CPUS_PER_TASK") {
            Ok(val) => val.parse().expect("Failed to parse SLURM_CPUS_PER_TASK"),
            Err(_) => self.get_num_cpus(),
        }
    }

    fn get_num_gpus(&self) -> usize {
        if let Ok(gpus) = env::var("SLURM_JOB_GPUS") {
            gpus.split(',').count()
        } else {
            0
        }
    }

    fn get_num_nodes(&self) -> usize {
        let nodes = env::var("SLURM_JOB_NUM_NODES").expect("SLURM_JOB_NUM_NODES not set");
        nodes.parse().expect("Failed to parse SLURM_JOB_NUM_NODES")
    }

    fn get_task_pid(&self) -> usize {
        let task_pid = env::var("SLURM_TASK_PID").expect("SLURM_TASK_PID not set");
        task_pid.parse().expect("Failed to parse SLURM_TASK_PID")
    }

    fn is_head_node(&self) -> bool {
        self.get_node_id() == "0"
    }

    fn list_active_nodes(&self, job_id: &str) -> Result<Vec<String>> {
        // Check for fake/test mode
        if env::var("TORC_FAKE_SBATCH").is_ok() {
            return Ok(vec![hostname::get()?.to_string_lossy().to_string()]);
        }

        let squeue = Self::get_squeue_exec();

        // Get compact node list
        let output = Command::new(&squeue)
            .args(["-j", job_id, "--format='%5D %500N'", "-h"])
            .output()?;

        if !output.status.success() {
            return Err(anyhow::anyhow!("Failed to get node list from squeue"));
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let cleaned = stdout.trim().replace('\'', "");
        let result: Vec<&str> = cleaned.split_whitespace().collect();

        if result.len() != 2 {
            return Err(anyhow::anyhow!(
                "Unexpected squeue output format: expected 2 fields, got {}",
                result.len()
            ));
        }

        let num_nodes: usize = result[0].parse()?;
        let nodes_compact = result[1];

        // Expand compact node notation
        let output = Command::new("scontrol")
            .args(["show", "hostnames", nodes_compact])
            .output()?;

        if !output.status.success() {
            return Err(anyhow::anyhow!("Failed to expand node names"));
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let nodes: Vec<String> = stdout.trim().split('\n').map(|s| s.to_string()).collect();

        if nodes.len() != num_nodes {
            return Err(anyhow::anyhow!(
                "Node count mismatch: got {} nodes, expected {}",
                nodes.len(),
                num_nodes
            ));
        }

        Ok(nodes)
    }

    fn submit(&self, filename: &Path) -> Result<(i32, String, String)> {
        let sbatch = Self::get_sbatch_exec();
        let filename_str = filename.to_string_lossy();

        // The fake sbatch used in tests fails deterministically; don't wait between its retries.
        let retry_delay_secs = if env::var("TORC_FAKE_SBATCH").is_ok() {
            0
        } else {
            10
        };
        let (return_code, stdout, stderr) = self.run_command_with_retries(
            &sbatch,
            &[&filename_str],
            6,
            retry_delay_secs,
            &[],
            true,
        )?;

        if return_code != 0 {
            return Ok((return_code, String::new(), stderr));
        }

        // Extract job ID from output
        if let Some(captures) = self.sbatch_regex.captures(&stdout) {
            let job_id = captures.get(1).unwrap().as_str().to_string();
            Ok((0, job_id, stderr))
        } else {
            error!("Failed to parse sbatch output: {}", stdout);
            Ok((
                1,
                String::new(),
                "Failed to parse job ID from sbatch output".to_string(),
            ))
        }
    }
}
