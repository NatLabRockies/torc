# Process Tree Termination

How the job runner stops a job in direct mode, and why. User-facing behavior is described in
[Execution Modes](../../core/concepts/execution-modes.md#process-tree-termination). The code is in
`src/client/async_cli_command.rs` (one job) and `src/client/job_runner.rs` (the runner).

## Problem Statement

A job is a shell command. The shell starts other processes: an MPI launcher, its ranks, helper
scripts. Signaling only the shell leaves those running. They keep using the CPUs and memory that the
runner has already given to the next job, and they outlive `torc cancel`.

## Design Goals

- A stop reaches every process the job started.
- A job is recorded, and its resources are released, only when none of its processes is left.
- One code path for every reason to stop a job: workflow cancel, end time, memory limit, shutdown.
- No dependency on cgroups or on root. It must work on Linux and macOS.
- The runner's main loop is never blocked by a job that is slow to die.

## Solution Overview

Each job is started in its own session with `setsid`. The shell leads a new process group, and a
signal sent to the group reaches all its members.

`AsyncCliCommand::request_stop` sends the termination signal to the group and records a deadline for
SIGKILL. It does not block. `check_status`, which the runner calls on every loop iteration, sends
SIGKILL at the deadline and completes the job once the tree is gone. `next_stop_check` tells the
runner when the next check is due, because neither the deadline nor the exit of a grandchild is
announced by SIGCHLD.

`JobRunner::stop_jobs` requests the stop of all jobs, then loops over `check_job_status` until they
are gone. `apply_stop_result` sets the return code and status from the reason of the stop.

## Implementation Details

**Session instead of process group.** A process group would be enough to deliver signals. But a job
in a background process group of the runner's terminal is stopped by the kernel (SIGTTIN, SIGTTOU)
when it reads the terminal or changes its settings, and then hangs. A session of its own has no
controlling terminal, so those calls fail instead.

**Descendants outside the group.** A launcher may put each process it starts into a group of its
own. The runner signals the group of every job first. That needs no process table, so the signal
reaches the jobs as fast as a signal to the shell alone did. Right after, it lists the processes of
the host and records every descendant outside the group, with its start time to detect a reused PID,
and sends those PIDs the same signal. A descendant is a member of the job's session, which a process
keeps when its parent exits, or a process reached from the job's shell by parent PID. The second
rule finds a process that started a session of its own, but only while its parent is running.

**When a tree is gone.** The shell has been reaped, `kill(-pgid, 0)` fails with `ESRCH` or every
member of the group is a zombie, and no recorded descendant is running. Zombies do not count: a
runner that is PID 1 in a container never reaps them, and they hold no resources.

**One process table per pass.** Listing the processes of the host is the expensive part. A
`ProcessTable` is listed on first use and shared between all jobs of one pass, so the cost does not
grow with the number of jobs. Checking a job whose shell is still running does not list at all.

**Leftovers of a job that exits by itself.** bash does not wait for a process substitution, so
`exec > >(tee log)` can leave a process that is still writing when the shell exits. Killing it at
once loses output. Such processes get `sigterm_lead_seconds` to finish, then the termination signal,
then SIGKILL after the same time again. The job keeps the result of its shell.

**Signals to the runner.** SIGINT and SIGHUP are handled like SIGTERM, because jobs in their own
session no longer get them from the terminal. A signal that is ignored at startup stays ignored.
After the jobs are stopped and recorded, the runner restores the default action and raises the
signal again, so its parent sees a death by signal. A shell script relies on that to stop at Ctrl-C.

**Unreachable server.** API calls are retried for up to
`compute_node_wait_for_healthy_database_minutes`. Once a termination signal has arrived, the retry
loop gives the server one more chance and then returns, and the runner stops its jobs without
recording them.

**Standalone server.** `torc -s run` starts its server in a process group of its own. Otherwise
Ctrl-C would end the server before the runner has recorded its jobs.

## Limits

- A process that started a session of its own is found only if its parent is still running right
  after the signal. Listing the processes before the signal would find it always, but delays the
  signal to every job by the time of the listing.
- Starting a job in a session needs a `pre_exec` hook, so Rust forks instead of using `posix_spawn`.
  This adds about a millisecond to each job start. `Command::setsid` would avoid it once it is
  stable.
- A process can survive SIGKILL while it is blocked in the kernel. The job stays `running`. An
  exiting runner waits 30 seconds, then leaves the job `running` on the server.
- A runner killed with SIGKILL cannot stop its jobs.
- On Windows only the job's own process is stopped.
- Slurm mode is unchanged: `srun` and Slurm's cgroups own the processes there.

## Alternatives Considered

- **cgroups.** They track every descendant exactly, but need Linux, cgroup v2 delegation, and often
  root. macOS has no equivalent.
- **Process group without a new session.** Simpler, but a job that uses the terminal hangs.
- **Walking the process tree only, without a group.** A process whose parent has exited is
  reparented and drops out of the tree. The group keeps it reachable.
- **Blocking until the job is gone.** The previous code slept for `sigterm_lead_seconds` and then
  waited for each job in turn. One job that ignores the signal delayed all others, and a job that
  exits early did not shorten the wait.
- **Subreaper (`PR_SET_CHILD_SUBREAPER`).** Would make orphans visible to the runner, but is
  Linux-only.
