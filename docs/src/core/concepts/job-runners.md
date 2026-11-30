# Job Runners

Job runners are worker processes that execute jobs on compute resources.

## Job Runner Modes

Torc supports three execution modes:

1. **Local Runner** (`torc run`) - Runs jobs on the local machine with resource tracking
2. **HPC/Slurm Runner** (`torc slurm generate` + `torc submit`) - Runs jobs on Slurm-allocated
   compute nodes
3. **Remote Workers** (`torc remote run`) - Distributes jobs across SSH-accessible machines

### Local Runner

The local runner executes jobs directly on the current machine. Start it with:

```console
torc run <workflow-id>
```

### HPC/Slurm Runner

For HPC clusters, jobs run on Slurm-allocated compute nodes. The `torc-slurm-job-runner` binary is
launched by Slurm on each allocated node and polls the server for work.

### Remote Workers

Remote workers enable distributed execution without a scheduler. The `torc remote run` command
SSH-es into multiple machines and starts a `torc run` process on each:

```console
torc remote run workers.txt <workflow-id>
```

Each remote worker runs as a detached process and polls the server for jobs, just like the local
runner. The server coordinates job distribution to prevent double-allocation.

On Unix systems, runners also use a `SIGCHLD`-driven wakeup path so local subprocess exits can be
observed promptly instead of always waiting for the full poll interval.

## Job Allocation Strategies

The job runner supports two different strategies for retrieving and executing jobs:

### Resource-Based Allocation (Default)

**Used when**: `--max-parallel-jobs` is NOT specified

**Behavior**:

- Retrieves jobs from the server via the command `claim_jobs_based_on_resources`
- Server filters jobs based on available compute node resources (CPU, memory, GPU)
- Only returns jobs that fit within the current resource capacity
- Prevents resource over-subscription and ensures jobs have required resources
- Defaults to requiring one CPU and 1 MB of memory for each job.

**Use cases**:

- When you want parallelization based on one CPU per job.
- When you have heterogeneous jobs with different resource requirements and want intelligent
  resource management.

**Example 1: Run jobs at queue depth of num_cpus**:

```yaml
parameters:
  i: "1:100"
jobs:
  - name: "work_{i}"
    command: bash my_script.sh {i}
    use_parameters:
    - i
```

**Example 2: Resource-based parallelization**:

```yaml
resource_requirements:
  - name: "work_resources"
    num_cpus: 32
    memory: "200g"
    runtime: "PT4H"
    num_nodes: 1

parameters:
  i: "1:100"
jobs:
  - name: "work_{i}"
    command: bash my_script.sh {i}
    resource_requirements: work_resources
    use_parameters:
    - i
```

### Simple Queue-Based Allocation

**Used when**: `--max-parallel-jobs` is specified

**Behavior**:

- Retrieves jobs from the server via the command `claim_next_jobs`
- Server returns the next N ready jobs from the queue (up to the specified limit)
- Ignores job resource requirements completely
- Simply limits the number of concurrent jobs

**Use cases**: When all jobs have similar resource needs or when the resource bottleneck is not
tracked by Torc, such as network or storage I/O. This is the only way to run jobs at a queue depth
higher than the number of CPUs in the worker.

**Example**:

```bash
torc run $WORKFLOW_ID \
  --max-parallel-jobs 10 \
  --output-dir ./results
```

## Job Runner Workflow

A worker has three phases: a short setup phase that runs once, a per-iteration loop that drives
execution, and a teardown phase that runs once on exit. Most of the runner's complexity lives in the
loop, where each iteration polls the server, reaps subprocesses, claims new work, and checks a
handful of exit conditions.

### Worker Lifecycle

```mermaid
flowchart TD
    Start([Start worker]) --> Init[Version check<br/>+ RO-Crate provenance entities]
    Init --> StartActions[Run on_workflow_start<br/>+ on_worker_start actions]
    StartActions --> Loop[[Per-iteration loop<br/>see chart below]]
    Loop --> WorkerComplete[Run on_worker_complete actions<br/><i>skipped if offline</i>]
    WorkerComplete --> Monitor[Shutdown resource monitor<br/>+ generate plots if requested]
    Monitor --> Deactivate[deactivate_compute_node<br/><i>skipped if offline</i>]
    Deactivate --> End([End])

    style Start fill:#10b981,stroke:#059669,color:#fff
    style End fill:#ef4444,stroke:#dc2626,color:#fff
    style Loop fill:#8b5cf6,stroke:#7c3aed,color:#fff
    style Init fill:#3b82f6,stroke:#2563eb,color:#fff
    style StartActions fill:#3b82f6,stroke:#2563eb,color:#fff
    style WorkerComplete fill:#3b82f6,stroke:#2563eb,color:#fff
    style Monitor fill:#3b82f6,stroke:#2563eb,color:#fff
    style Deactivate fill:#3b82f6,stroke:#2563eb,color:#fff
```

While the worker is in offline-drain mode, `on_worker_complete` and `deactivate_compute_node` are
both skipped — the server is unreachable, so the node is left active and the journal is replayed via
`torc workflows reconcile` once connectivity returns. Heartbeats are also paused while the runner is
offline (see [Compute Node Heartbeats](#compute-node-heartbeats-and-stale-nodes)).

### Per-Iteration Logic

```mermaid
flowchart TD
    Iter([Loop iteration]) --> OfflineCheck{Offline?}
    OfflineCheck -->|Yes| TryResume[maybe_try_resume<br/>throttled to drain_ping_interval]
    OfflineCheck -->|No| CheckStatus[Check workflow status]
    TryResume --> ReapJobs
    CheckStatus --> IsComplete{Workflow complete<br/>or canceled?}
    IsComplete -->|Yes| WorkflowDone[Run on_workflow_complete actions]
    WorkflowDone --> Exit([Exit loop])
    IsComplete -->|No| ReapJobs[check_job_status<br/>reap completions, free resources]
    ReapJobs --> OomCheck{Direct mode +<br/>resource limits?}
    OomCheck -->|Yes| OomHandler[handle_oom_violations<br/>SIGKILL offenders,<br/>reported as failed<br/>once they are gone]
    OomCheck -->|No| DrainDone{Offline AND<br/>no running jobs?}
    OomHandler --> DrainDone
    DrainDone -->|Yes| DrainExit[Log reconcile hint]
    DrainExit --> Exit
    DrainDone -->|No| OnlineForClaim{Online?}
    OnlineForClaim -->|No| Wait
    OnlineForClaim -->|Yes| ExecActions[check_and_execute_actions<br/>on_jobs_ready, on_jobs_complete]
    ExecActions --> ClaimBranch{Allocation strategy?}
    ClaimBranch -->|Resource-based| ClaimResources[claim_jobs_based_on_resources<br/>per-node CPU/memory/GPU tracking]
    ClaimBranch -->|Queue-based| MinTimeGate{Remaining time ≥<br/>compute_node_min_time?}
    MinTimeGate -->|Yes| ClaimQueue[claim_next_jobs<br/>up to max-parallel-jobs]
    MinTimeGate -->|No| Wait
    ClaimResources --> StartJobs[Start claimed jobs<br/>AsyncCliCommand<br/>+ GPU round-robin assignment]
    ClaimQueue --> StartJobs
    StartJobs --> Wait[Wait: adaptive backoff with<br/>SIGCHLD-aware wakeup;<br/>reset to base on progress,<br/>pinned to base while offline]
    Wait --> Sigterm{SIGTERM, SIGINT or<br/>SIGHUP received?}
    Sigterm -->|Yes| TermJobs[stop_jobs:<br/>SIGTERM + lead, then SIGKILL,<br/>to each job's process tree]
    TermJobs --> Exit
    Sigterm -->|No| Deadline{end_time reached?<br/>direct mode applies a<br/>pre-deadline window}
    Deadline -->|Yes| TermJobs
    Deadline -->|No| IdleExit{Idle past threshold<br/>and no pending actions?}
    IdleExit -->|Yes| Exit
    IdleExit -->|No| Iter

    style Iter fill:#10b981,stroke:#059669,color:#fff
    style Exit fill:#ef4444,stroke:#dc2626,color:#fff
    style OfflineCheck fill:#f59e0b,stroke:#d97706,color:#fff
    style IsComplete fill:#f59e0b,stroke:#d97706,color:#fff
    style OomCheck fill:#f59e0b,stroke:#d97706,color:#fff
    style DrainDone fill:#f59e0b,stroke:#d97706,color:#fff
    style OnlineForClaim fill:#f59e0b,stroke:#d97706,color:#fff
    style ClaimBranch fill:#f59e0b,stroke:#d97706,color:#fff
    style MinTimeGate fill:#f59e0b,stroke:#d97706,color:#fff
    style Sigterm fill:#f59e0b,stroke:#d97706,color:#fff
    style Deadline fill:#f59e0b,stroke:#d97706,color:#fff
    style IdleExit fill:#f59e0b,stroke:#d97706,color:#fff
    style TryResume fill:#3b82f6,stroke:#2563eb,color:#fff
    style CheckStatus fill:#3b82f6,stroke:#2563eb,color:#fff
    style ReapJobs fill:#3b82f6,stroke:#2563eb,color:#fff
    style OomHandler fill:#3b82f6,stroke:#2563eb,color:#fff
    style WorkflowDone fill:#3b82f6,stroke:#2563eb,color:#fff
    style DrainExit fill:#3b82f6,stroke:#2563eb,color:#fff
    style ExecActions fill:#3b82f6,stroke:#2563eb,color:#fff
    style StartJobs fill:#3b82f6,stroke:#2563eb,color:#fff
    style TermJobs fill:#3b82f6,stroke:#2563eb,color:#fff
    style Wait fill:#6b7280,stroke:#4b5563,color:#fff
    style ClaimResources fill:#8b5cf6,stroke:#7c3aed,color:#fff
    style ClaimQueue fill:#ec4899,stroke:#db2777,color:#fff
```

Each iteration runs the following steps and either continues or exits via one of the termination
branches above:

1. **Resume probe** (offline only) — `maybe_try_resume` pings the server at most once per
   `drain_ping_interval`. If it responds, flush the journal and return to normal operation.
2. **Workflow status check** (online only) — exit on `is_complete` or `is_canceled`. If the server
   is unreachable past the retry window, enter offline-drain mode (see below).
3. **Reap completions** — `check_job_status` collects exit codes, reports completions to the server
   (or to the local journal while offline), and frees per-node resources. A job is complete when no
   process of its tree is left, not when its shell exits; what the shell leaves behind gets
   `sigterm_lead_seconds` to finish and is then stopped (see
   [Process Tree Termination](./execution-modes.md#process-tree-termination)).
4. **OOM enforcement** (direct mode with resource limits) — kill jobs that exceeded their memory
   reservation. Step 3 of a later iteration reports them as failed once their processes are gone.
5. **Drain-complete exit** — in offline mode, once all running jobs have finished, log the reconcile
   hint and exit; the journal will be replayed once the server is back.
6. **Workflow actions** (online only) — execute pending `on_jobs_ready` and `on_jobs_complete`
   actions (e.g., schedule new Slurm allocations).
7. **Claim new jobs** (online only) — resource-based mode filters by per-node CPU/memory/GPU
   capacity; queue-based mode claims up to `--max-parallel-jobs`, but only if remaining time exceeds
   `compute_node_min_time_for_new_jobs_seconds`. The claim passes the run ID and compute node ID, so
   the server marks the claimed jobs `running` in the same transaction.
8. **Start jobs** — assign a GPU device if needed, then spawn the command via `AsyncCliCommand`,
   recording stdout/stderr to per-job log files.
9. **Wait** — sleep with `SIGCHLD`-aware wakeup so subprocess exits are observed promptly. The sleep
   length is set by the adaptive-backoff rules described in [Adaptive Backoff](#adaptive-backoff). A
   job that is being stopped shortens the sleep to its next check, which is at most one second away.
   While offline, the adaptive ramp is bypassed so drain-ping cadence is preserved (the drain ping
   itself self-rate-limits via `drain_ping_interval_secs`).
10. **Exit checks** — break out on `SIGTERM`, `SIGINT` or `SIGHUP`, on the end-of-allocation
    deadline (direct mode applies a pre-deadline window so `SIGTERM` has time to land before
    `SIGKILL`), or after an idle interval past `compute_node_wait_for_new_jobs_seconds` with no
    actions left for this runner to execute (see
    [Idle Exit and Workflow Actions](#idle-exit-and-workflow-actions)).

### Idle Exit and Workflow Actions

An idle runner does not exit if it still has a workflow action to execute — a `schedule_nodes`
action, for example, may add the capacity that runs the next jobs. But "has an action to execute" is
narrower than "the workflow declares an action":

- **Triggered** (`trigger_count >= required_triggers`) and unexecuted: the action is ready to run
  now, so the runner stays alive to run it.
- **Untriggered**: the action is gated on job completions that may be happening on other nodes. The
  runner honors it for only 120 seconds after its own last local job completion — the window in
  which the server's background unblock task may not yet have made its gate jobs ready — and then
  exits.
- **Already executed by this runner**: ignored. Persistent actions keep `executed = 0` on the server
  so that every worker gets a turn, so the server flag alone cannot tell a runner it is done.
- **Missing an ID**: ignored. The runner cannot claim such an action, so it cannot be a reason to
  wait.

Treating every declared action as a reason to wait pins an idle runner to its full walltime whenever
a workflow chains downstream actions, which is exactly the wasted allocation the idle timeout exists
to prevent.

### Adaptive Backoff

The wait between iterations adapts to what the runner is doing. Three regimes:

| State                                | Wait                                     |
| ------------------------------------ | ---------------------------------------- |
| Making progress                      | `job_completion_poll_interval` (base)    |
| No progress (children still running) | doubles toward `claim_backoff_max_secs`  |
| Idle (no children to reap)           | `min(job_completion_poll_interval, 30s)` |

**No-progress ramp (children still running).** When the runner has children but the iteration
produces no local completion and no successful claim, polling at the base interval would generate
unnecessary requests for hours. This is most common during a fully-loaded long-running workflow, but
the ramp also engages whenever spare capacity exists but no claim returns work (for example,
dependencies are not yet ready). Each such iteration doubles the wait, capped at
`claim_backoff_max_secs` (default 300s). The wait resets to base immediately on any progress: a
local completion, a successful claim, or a `SIGCHLD` wake-up.

**Closing case (workflow tail or pre-idle-exit).** When the runner has no tracked children,
`SIGCHLD` cannot fire — every wake-up has to come from the timer, and the only things the loop can
react to are workflow-complete, idle-exit (`compute_node_wait_for_new_jobs_seconds`), and the
`end_time` deadline. Letting the wait grow toward the busy cap would only delay these checks. The
idle wait therefore clamps to `min(job_completion_poll_interval, 30s)`: at most 30s, so a long
configured base does not delay closing-case detection; and never longer than the configured base, so
a user who chose a base shorter than 30s keeps that tighter cadence.

**Example.** A 5000-job × 5-day workflow run with `job_completion_poll_interval = 300s` and
`claim_backoff_max_secs = 3600s`:

- During the busy phase, each runner polls at 300s — about 12 requests/hour.
- After a runner finishes its last local job but the workflow is not yet done, it polls at 30s until
  the workflow is observed complete or the idle-exit timer fires.

Without the idle clamp, a node that drained near the start of a 1-hour backoff window could sit
asleep for nearly the full hour after the workflow completed elsewhere. The clamp bounds that
worst-case waste to ~30s.

## Compute Node Heartbeats and Stale Nodes

A runner marks its compute node `is_active` when it starts and clears the flag when it exits
normally. If the runner dies without a normal exit (`SIGKILL`, an out-of-memory kill, a lost host),
nothing clears the flag. The node stays active and its jobs stay `running`, and `torc watch`,
`torc workflows reset-status` and `torc recover` wait or refuse to continue without `--force`. The
client check in `torc recover` finds dead runners only on the machine that runs the command. It
cannot see a runner in a container or on another host.

To close this gap, a runner sends a heartbeat for its compute node, and the server marks nodes that
stop sending them as stale. The server never decides that a node is dead. Something that can check
the host does.

**Runner side.** Every `client.run.heartbeat_interval_secs` (default 30, `0` turns heartbeats off)
the runner calls `POST /compute_nodes/{id}/heartbeat`. The server stamps `last_heartbeat` with its
own clock, so clock differences between hosts do not matter. A thread of its own sends the
heartbeats. It starts with the runner and sends the first heartbeat at once. Slow claims, long
`run_commands` actions, and the claim backoff therefore cannot delay it. A failed heartbeat is
logged and the runner continues. The runner sends no heartbeats in offline-drain mode. With
heartbeats off, the node keeps no `last_heartbeat` and is never stale.

**Stale nodes.** The server setting `compute_node_stale_after_secs` (default 600, `0` turns stale
marking off) sets the threshold. Set it with `--compute-node-stale-after-secs <N>`, the environment
variable `TORC_COMPUTE_NODE_STALE_AFTER_SECS`, or the config key
`server.compute_node_stale_after_secs`. A node is stale when it is active, has a `last_heartbeat`,
and that heartbeat is older than the threshold. A node without a `last_heartbeat` is never stale.
This covers runners that predate heartbeats.

The server computes staleness when it reads a node. It runs no background task and changes no node
state or job. `ComputeNodeModel.is_stale` reports the result. `GET /compute_nodes?stale=true` (or
`stale=false`) filters on it, and `torc compute-nodes list --stale` does the same and shows a Stale
column.

**Heartbeat storage.** The server keeps the last heartbeat of each node in memory, so heartbeats do
not compete with job claims for the SQLite write lock. It writes `last_heartbeat` to the database at
two times only: on the first heartbeat that a server process gets from a node, and when a read finds
the node stale. After a server restart, the stored value is the fallback until the node sends a new
heartbeat. A node that died during the outage therefore becomes stale after the restart guard
(below). Sorting a node list by `last_heartbeat` uses the stored value.

Communication goes one way only: the runner calls the server, and the server records the call. The
server never contacts a runner. This is a hard rule: on many HPC clusters, compute nodes can reach
the server, but the server cannot reach the compute nodes. Thus the server and its runners can be on
different networks (for example a server in the cloud and runners on an HPC system or on cloud VMs).
Stale marking needs no shared host, process namespace, or file system.

The default threshold is 600 seconds. This lets a healthy node survive a short network outage
without being marked stale.

**Server crash and restart.** When the server stops or crashes, no runner can send a heartbeat.
Runners keep their jobs alive. Each API call retries for
`compute_node_wait_for_healthy_database_minutes` (default 20). Then the runner enters offline-drain
mode and checks for the server every `drain_ping_interval_secs` (default 120). After the server
returns, a healthy runner needs up to about 150 seconds (one drain check plus one 30-second
heartbeat interval) to send a new heartbeat.

Without a guard, an outage longer than the threshold would make every active node stale the moment
the server returns. A person or detector that trusts the stale flag could then fail a healthy node,
and its jobs could run twice. The guard: no node is stale until the server has run for one full
threshold. The server keeps its start time in memory.

This is the least-cost answer. It needs no database column, no write on the heartbeat path, and no
shutdown hook, so it works the same after a crash, a `kill -9`, or a host reboot. It does not depend
on the length of the outage. The cost: after a restart, a dead node shows as stale up to one
threshold later (600 seconds by default). Stale is a hint. A late hint is safe. An early hint is
not.

**Failing a node.** `POST /compute_nodes/{id}/fail` (CLI: `torc compute-nodes fail <id>`) declares a
node dead. The server:

1. sets `is_active = false`,
2. fails each job that is `running` on that node with return code `-128` (the code the client orphan
   cleanup uses), so dependents are released as for any other failure, and
3. broadcasts a `compute_node_stopped` event with reason `failed`.

Steps 1 and 2 run in one transaction: if a database error interrupts them, nothing changes and the
call can be retried. The call is idempotent and works on any node, stale or not. It is a
declaration, not a request. The caller must first confirm outside torc that the node is dead: for
example a cloud VM status check, a scheduler query, or a person who looked at the host. A stale flag
alone does not prove it. The server cannot stop processes on a host, so a node that is still alive
and failed by mistake keeps running its jobs until its runner is fenced.

**Runner fence.** When a heartbeat reply reports `is_active == false`, the runner kills its running
jobs and exits. A runner whose node was failed during a server outage is fenced by its first
heartbeat after offline-drain ends.

**Ownership of a job.** The server rejects a completion (HTTP 422) from a runner that no longer owns
the job. That happens when the result reports another `attempt_id` than the job's current one, when
the job records another compute node, or when the job is not running and the reporting node is
inactive. A late completion from a failed node is therefore rejected after a retry (new attempt),
after `torc jobs reset-status` makes it ready, and after a replacement attempt starts on another
node. A completion from a stale node that is still active is accepted if its job still runs. A start
or claim for an inactive node is rejected too, so a job cannot start on a node that was just failed.

**`torc watch`, `torc recover` and `reset-status`.** `torc watch`, `torc recover` and
`torc jobs reset-status` (without `--force`) wait or refuse while any compute node of the workflow
is active, unless orphan cleanup proves the runner dead (a dead local PID on the same host, or an
ended Slurm job). A stale node that is still active therefore blocks them, even when it runs no job.
`torc workflows reset-status` (without `--force`) refuses only while jobs are running or submitted.
`torc compute-nodes fail <id>` deactivates the node and fails its running jobs, which ends the wait
once you know the node is dead.

**Trade-offs.**

- The server cannot stop processes on a host. A job that you rerun after failing a node whose host
  is still running can run twice at the same time.
- A node that is truly dead but never failed blocks `torc recover` and `torc watch` until someone
  fails it. Stale marking only helps you find it.
- A threshold below a few heartbeat intervals marks healthy nodes stale. This is harmless, because
  it only changes the hint.
- After a server restart, stale marking starts one threshold late (see above).

## Surviving Server Outages (Offline Drain)

Job runners need the server to claim work, report completions, and unblock dependents. But a running
job is an ordinary subprocess on the compute node — it does not need the server to keep running.
Killing in-flight jobs because the server is briefly unreachable would throw away expensive compute
(imagine a 5-day job killed on the 4th night by a server outage that can be repaired the next day).

To avoid this, every API call first retries for up to
`compute_node_wait_for_healthy_database_minutes` (default 20). If the server is still unreachable
after that window, the runner enters **offline-drain mode** instead of exiting:

1. **Stop claiming new jobs.** Claiming requires a server-side write lock that prevents two nodes
   from grabbing the same job, so no new work can start while the server is down.
2. **Let running jobs finish.** The runner keeps monitoring its subprocesses to completion.
3. **Journal results locally.** Each completion is written to a per-node SQLite file under
   `<output_dir>/offline_journal/`, named `offline_results_wf<workflow_id>_r<run_id>_<label>.db`.
   The journal entry is the same payload an online completion sends: the result, the output-file
   modification times observed when the job finished, and any Slurm accounting stats. Replay applies
   all of them, so they match what the job produced rather than the state at replay time.
4. **Watch for recovery.** The runner pings the server every `drain_ping_interval_secs` (default
   120). If the server comes back **while jobs are still running**, the runner flushes the journal,
   brings the server's view up to date, and resumes normal operation — claiming new work again with
   no lost results.
5. **Exit when drained.** If all running jobs finish while the server is still down, the runner
   writes its final results to the journal and exits.

This behavior is on by default. It can be tuned (or disabled in favor of the legacy kill-and-exit
behavior) via the [`[client.offline]`](../reference/configuration.md) configuration section.

```mermaid
flowchart TD
    Down{Server unreachable<br/>past retry window?} -->|No| Normal[Normal loop]
    Down -->|Yes| Drain[Offline drain:<br/>stop claiming, journal completions]
    Drain --> Ping{Server back<br/>while jobs running?}
    Ping -->|Yes| Flush[Flush journal,<br/>resume normal loop]
    Ping -->|No| AllDone{All running<br/>jobs finished?}
    AllDone -->|No| Drain
    AllDone -->|Yes| Exit([Write journal, exit])
    Flush --> Normal

    style Down fill:#f59e0b,stroke:#d97706,color:#fff
    style Ping fill:#f59e0b,stroke:#d97706,color:#fff
    style AllDone fill:#f59e0b,stroke:#d97706,color:#fff
    style Drain fill:#3b82f6,stroke:#2563eb,color:#fff
    style Flush fill:#3b82f6,stroke:#2563eb,color:#fff
    style Normal fill:#10b981,stroke:#059669,color:#fff
    style Exit fill:#ef4444,stroke:#dc2626,color:#fff
```

### Reconciling Journals After an Outage

When runners exit while the server is down (for example, a long outage where every node finishes its
work before the server returns), replay their journals once the server is healthy:

```bash
# Reconcile every node's journal for workflow 42, run 1, found under the current directory
torc workflows reconcile 42 1

# Point at the shared output root used by all compute nodes
torc workflows reconcile 42 1 --base-dir /scratch/run42
```

`torc workflows reconcile` discovers **all** journal files for that `(workflow_id, run_id)` beneath
the base directory — so a 1000-node run is recovered with one command, not one per node — and
replays the completions to the server in bulk. The `run_id` is shown by `torc workflows status 42`
and encoded in each journal's file name.

Replay is idempotent and safe. The server validates each completion's `run_id` against the
workflow's current generation, so completions from a superseded run (for example, after a manual
restart) are rejected rather than applied; `torc workflows reconcile` reports these as rejected and
exits without error.

## Resource Management (Resource-Based Allocation Only)

When using resource-based allocation (default), the local job runner tracks:

- Number of CPUs in use
- Memory allocated to running jobs
- GPUs in use
- Job runtime limits

When a ready job is retrieved, the runner checks if sufficient resources are available before
executing it.
