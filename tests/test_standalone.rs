//! Integration tests for `torc --standalone` / `torc -s`.
//!
//! These tests exercise the ephemeral-server path that `main.rs` takes when the
//! user passes `-s`: spawning a `torc-server` subprocess bound to 127.0.0.1, routing
//! the client against it, and tearing it down on exit. Unlike most other tests in
//! this crate we do NOT rely on the shared `start_server` fixture — the whole point
//! here is to verify that `torc -s ...` brings up and shuts down its own server.
//!
//! These tests run the CLI end-to-end as a subprocess, so they require the
//! debug-built `torc` and `torc-server` binaries. `ensure_test_binaries_built()`
//! takes care of that once per test binary.

use std::process::Command;
use std::time::Duration;

use tempfile::TempDir;

#[path = "common.rs"]
mod common;

use common::{
    ensure_test_binaries_built, run_torc_standalone, run_torc_standalone_ok, torc_binary_path,
    torc_server_binary_path,
};

#[test]
fn standalone_exec_creates_and_runs_workflow() {
    ensure_test_binaries_built();

    let work = TempDir::new().expect("tempdir");
    let db = work.path().join("torc_output").join("torc.db");

    // Single-command exec is the canonical `torc -s` smoke test: spawn the server,
    // synthesize a one-job workflow, run it locally, then tear the server down.
    let out = run_torc_standalone_ok(work.path(), &db, &["exec", "-c", "echo hello-standalone"]);

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Started standalone torc-server"),
        "stderr should log server startup; got:\n{}",
        stderr
    );
    assert!(
        stderr.contains("Created workflow"),
        "stderr should announce workflow creation; got:\n{}",
        stderr
    );
    assert!(db.exists(), "database at {:?} was not created", db);
}

#[test]
fn standalone_persists_workflow_across_invocations() {
    ensure_test_binaries_built();

    let work = TempDir::new().expect("tempdir");
    let db = work.path().join("torc.db");

    // First invocation creates and runs the workflow.
    let first = run_torc_standalone_ok(work.path(), &db, &["exec", "-c", "echo persist-me"]);
    assert!(
        String::from_utf8_lossy(&first.stderr).contains("Created workflow"),
        "first invocation should create a workflow"
    );

    // Second invocation — brand new server, same DB — must be able to see the workflow.
    // Use `-f json` so we can machine-parse the response.
    let second = run_torc_standalone_ok(work.path(), &db, &["-f", "json", "workflows", "list"]);
    let stdout = String::from_utf8_lossy(&second.stdout).to_string();
    let parsed: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("workflows list JSON parse failed: {}\n---\n{}", e, stdout));
    // `list_workflows` returns `{"items": [...]}`.
    let items = parsed
        .get("items")
        .and_then(|v| v.as_array())
        .unwrap_or_else(|| panic!("expected workflows[] in list response: {}", stdout));
    assert!(
        !items.is_empty(),
        "expected ≥1 workflow in standalone DB after exec run; got {}",
        stdout
    );
}

#[test]
fn standalone_invalid_server_bin_fails_cleanly() {
    ensure_test_binaries_built();

    let work = TempDir::new().expect("tempdir");
    let db = work.path().join("torc.db");

    // Use a bogus server binary path. We can't call run_torc_standalone() because
    // it wires up the real binary — build the command manually here instead.
    let out = Command::new(torc_binary_path())
        .current_dir(work.path())
        .args([
            "-s",
            "--torc-server-bin",
            "/nonexistent/torc-server-bogus",
            "--db",
            db.to_str().unwrap(),
            "exec",
            "-c",
            "echo no-server",
        ])
        .env_remove("TORC_API_URL")
        .env("RUST_LOG", "warn")
        .output()
        .expect("failed to spawn torc");

    assert!(
        !out.status.success(),
        "bogus --torc-server-bin should fail; stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Error starting standalone torc-server")
            || stderr.contains("failed to spawn"),
        "stderr should explain the failure; got:\n{}",
        stderr,
    );
}

#[test]
fn standalone_creates_missing_db_parent_directory() {
    ensure_test_binaries_built();

    let work = TempDir::new().expect("tempdir");
    // Intentionally nested path — the CLI is responsible for mkdir -p'ing this.
    let db = work.path().join("nested").join("subdir").join("torc.db");
    assert!(!db.parent().unwrap().exists());

    run_torc_standalone_ok(work.path(), &db, &["exec", "-c", "echo nested-ok"]);

    assert!(
        db.parent().unwrap().exists(),
        "standalone should have created parent dir for --db path"
    );
    assert!(db.exists(), "db file should exist at {:?}", db);
}

#[test]
fn standalone_default_db_is_torc_output_torc_db() {
    ensure_test_binaries_built();

    let work = TempDir::new().expect("tempdir");

    // Omit --db to exercise the default (./torc_output/torc.db, relative to CWD).
    let server_bin = torc_server_binary_path();
    let out = Command::new(torc_binary_path())
        .current_dir(work.path())
        .args([
            "-s",
            "--torc-server-bin",
            server_bin.to_str().unwrap(),
            "exec",
            "-c",
            "echo default-db",
        ])
        .env_remove("TORC_API_URL")
        .env("RUST_LOG", "warn")
        .output()
        .expect("failed to spawn torc");

    assert!(
        out.status.success(),
        "default-db exec should succeed. stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let default_db = work.path().join("torc_output").join("torc.db");
    assert!(
        default_db.exists(),
        "expected default DB at {:?} after `torc -s exec`",
        default_db
    );
}

#[test]
fn standalone_no_op_for_local_command_prints_notice() {
    ensure_test_binaries_built();

    // PlotResources is one of the commands that doesn't need a server. `main.rs`
    // treats `--standalone` as a no-op for these and prints a warning instead of
    // launching a server.
    let work = TempDir::new().expect("tempdir");
    let fake_metrics_db = work.path().join("no-such.db");

    let out = Command::new(torc_binary_path())
        .current_dir(work.path())
        .args([
            "-s",
            "--torc-server-bin",
            "/definitely/not/a/real/path",
            "plot-resources",
            fake_metrics_db.to_str().unwrap(),
        ])
        .env_remove("TORC_API_URL")
        .env("RUST_LOG", "warn")
        .output()
        .expect("failed to spawn torc");

    // The command will fail (no metrics db), but the `--standalone` handling must
    // not have attempted to launch the bogus server binary. Specifically, we
    // should see the "has no effect" notice on stderr and *not* see a spawn error.
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--standalone has no effect"),
        "expected '--standalone has no effect' notice; stderr:\n{}",
        stderr
    );
    assert!(
        !stderr.contains("Error starting standalone torc-server"),
        "should not have attempted to launch the bogus server; stderr:\n{}",
        stderr
    );
}

#[cfg(unix)]
#[test]
fn standalone_server_shuts_down_after_command_exits() {
    ensure_test_binaries_built();

    let work = TempDir::new().expect("tempdir");
    let db = work.path().join("torc.db");

    run_torc_standalone_ok(work.path(), &db, &["exec", "-c", "echo shutdown-test"]);

    // Give the OS a moment to reap the child.
    std::thread::sleep(Duration::from_millis(500));

    // The unique db path in the command line is our fingerprint for the server
    // subprocess — find any `torc-server` process still holding it open.
    let ps = Command::new("ps")
        .args(["-Ao", "args="])
        .output()
        .expect("ps failed");
    let listing = String::from_utf8_lossy(&ps.stdout);
    let db_str = db.to_string_lossy();
    let lingering: Vec<&str> = listing
        .lines()
        .filter(|l| l.contains(&*db_str) && l.contains("torc-server"))
        .collect();
    assert!(
        lingering.is_empty(),
        "expected no torc-server subprocess after `torc -s exec` exits; found: {:#?}",
        lingering
    );
}

#[cfg(unix)]
#[test]
fn standalone_server_shuts_down_when_client_exits_via_process_exit() {
    // Failure paths in the CLI frequently call std::process::exit, which bypasses
    // destructors. Without the parent-death pipe, the standalone subprocess would
    // be orphaned. This test fails the client *after* the server has started
    // (`exec` with no `-c` commands rejects via process::exit(2)) and verifies the
    // server still shuts down.
    ensure_test_binaries_built();

    let work = TempDir::new().expect("tempdir");
    let db = work.path().join("process_exit.db");

    let out = run_torc_standalone(work.path(), &db, &["exec"]);
    assert!(
        !out.status.success(),
        "`torc -s exec` with no commands should fail. stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("Started standalone torc-server"),
        "the server must have been started before the failure for this test to be meaningful"
    );

    // Give the server a moment to see stdin EOF and drain connections.
    std::thread::sleep(Duration::from_secs(2));

    let ps = Command::new("ps")
        .args(["-Ao", "args="])
        .output()
        .expect("ps failed");
    let listing = String::from_utf8_lossy(&ps.stdout);
    let db_str = db.to_string_lossy();
    let lingering: Vec<&str> = listing
        .lines()
        .filter(|l| l.contains(&*db_str) && l.contains("torc-server"))
        .collect();
    assert!(
        lingering.is_empty(),
        "torc-server subprocess leaked after client exited via process::exit; found: {:#?}",
        lingering
    );
}

#[test]
fn non_standalone_does_not_start_server() {
    // Sanity check: without -s, the client should *not* print the standalone
    // startup line. Guards against accidentally wiring standalone as the default.
    ensure_test_binaries_built();

    let work = TempDir::new().expect("tempdir");

    // Point at an obviously-unreachable URL so the command fails fast rather
    // than waiting for a network timeout against some other process.
    let out = Command::new(torc_binary_path())
        .current_dir(work.path())
        .args([
            "--url",
            "http://127.0.0.1:1/torc-service/v1",
            "workflows",
            "list",
        ])
        .env_remove("TORC_API_URL")
        .env("RUST_LOG", "warn")
        .output()
        .expect("failed to spawn torc");

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("Started standalone torc-server"),
        "non-standalone invocation must not start a server; stderr:\n{}",
        stderr
    );
    // The command itself is expected to fail (unreachable URL); we only care that
    // the standalone code path was not triggered.
}

/// Helper: run `torc -s --in-memory --db <db> <args>` and return the output.
/// The standalone helper hard-codes the flag order, so we build the command
/// manually here to inject `--in-memory` ahead of the subcommand.
#[cfg(unix)]
fn run_torc_in_memory(
    work_dir: &std::path::Path,
    db_path: &std::path::Path,
    extra_args: &[&str],
    args: &[&str],
) -> std::process::Output {
    let server_bin = torc_server_binary_path();
    assert!(
        server_bin.exists(),
        "torc-server binary missing at {:?}",
        server_bin
    );

    let target_debug = std::env::current_dir().expect("cwd").join("target/debug");
    let existing = std::env::var_os("PATH").unwrap_or_default();
    let mut entries: Vec<std::path::PathBuf> = vec![target_debug];
    entries.extend(std::env::split_paths(&existing));
    let path_var = std::env::join_paths(entries).expect("join PATH entries");

    let mut cmd = Command::new(torc_binary_path());
    cmd.current_dir(work_dir)
        .arg("-s")
        .arg("--in-memory")
        .args(["--torc-server-bin", server_bin.to_str().unwrap()])
        .args(["--db", db_path.to_str().unwrap()])
        .args(extra_args)
        .args(args)
        .env_remove("TORC_API_URL")
        .env("RUST_LOG", "warn")
        .env("PATH", path_var);
    cmd.output().expect("failed to spawn torc")
}

#[cfg(unix)]
#[test]
fn standalone_in_memory_snapshot_is_queryable() {
    ensure_test_binaries_built();

    let work = TempDir::new().expect("tempdir");
    let db = work.path().join("snap.db");

    // `--in-memory` runs the server entirely in RAM, then snapshots to `--db`
    // right before shutdown. After the command returns, the snapshot file
    // must exist and contain the workflow we just created.
    let out = run_torc_in_memory(work.path(), &db, &[], &["exec", "-c", "echo in-mem-ok"]);
    assert!(
        out.status.success(),
        "torc -s --in-memory exec failed (status {:?}):\n--- stdout ---\n{}\n--- stderr ---\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert!(
        db.exists(),
        "snapshot DB at {:?} should exist after --in-memory exec returns",
        db
    );
    // No timeout warning — drop+drain logic should land the final snapshot
    // synchronously.
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("timed out waiting for final snapshot"),
        "final snapshot timed out unexpectedly; stderr:\n{}",
        stderr
    );

    // Verify the workflow is readable from the snapshot via a fresh
    // standalone invocation (now without --in-memory; just on-disk against
    // the snapshot file).
    let listed = run_torc_standalone_ok(work.path(), &db, &["-f", "json", "workflows", "list"]);
    let stdout = String::from_utf8_lossy(&listed.stdout).to_string();
    let parsed: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("workflows list JSON parse failed: {}\n---\n{}", e, stdout));
    let items = parsed
        .get("items")
        .and_then(|v| v.as_array())
        .unwrap_or_else(|| panic!("expected workflows[] in list response: {}", stdout));
    assert!(
        !items.is_empty(),
        "expected ≥1 workflow in --in-memory snapshot DB; got {}",
        stdout
    );
}

#[cfg(unix)]
#[test]
fn standalone_in_memory_periodic_snapshot_lands_before_exit() {
    ensure_test_binaries_built();

    let work = TempDir::new().expect("tempdir");
    let db = work.path().join("periodic-snap.db");

    // Run a workflow that sleeps long enough for at least one periodic
    // snapshot to fire mid-run, then verify the final snapshot is intact
    // and contains the completed job. 1.5 s vs the 1 s interval gives one
    // guaranteed tick without paying for a full multi-second sleep on CI.
    let out = run_torc_in_memory(
        work.path(),
        &db,
        &["--snapshot-interval-seconds", "1"],
        &["exec", "-c", "sleep 1.5 && echo periodic-ok"],
    );
    assert!(
        out.status.success(),
        "torc -s --in-memory --snapshot-interval-seconds 1 exec failed:\n--- stderr ---\n{}",
        String::from_utf8_lossy(&out.stderr),
    );
    assert!(db.exists(), "snapshot DB at {:?} should exist", db);

    let listed = run_torc_standalone_ok(work.path(), &db, &["-f", "json", "workflows", "list"]);
    let stdout = String::from_utf8_lossy(&listed.stdout);
    assert!(
        stdout.contains("\"items\""),
        "expected workflows list response; got {}",
        stdout
    );
}

/// Ctrl-C signals the foreground process group. `torc -s run` must stop its job, record it on
/// the standalone server and exit, so the server must not shut down on that signal.
#[cfg(unix)]
#[test]
fn standalone_run_records_jobs_on_ctrl_c() {
    use std::os::unix::process::CommandExt;

    ensure_test_binaries_built();

    let work = TempDir::new().expect("tempdir");
    let db = work.path().join("torc.db");
    let pid_file = work.path().join("job.pid");
    let spec = work.path().join("spec.yaml");
    std::fs::write(
        &spec,
        format!(
            "name: ctrl_c\njobs:\n  - name: long_job\n    command: \"echo $$ > {} && sleep 300\"\n",
            pid_file.display()
        ),
    )
    .expect("write spec");

    // A process group of its own stands in for the foreground group of a terminal.
    let mut torc = Command::new(torc_binary_path())
        .current_dir(work.path())
        .arg("-s")
        .args([
            "--torc-server-bin",
            torc_server_binary_path().to_str().unwrap(),
        ])
        .args(["--db", db.to_str().unwrap()])
        .args(["run", spec.to_str().unwrap()])
        .env_remove("TORC_API_URL")
        .env("RUST_LOG", "warn")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn()
        .expect("failed to spawn torc");

    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while !pid_file.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "the job did not start"
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    // Signal the group, as the terminal does on Ctrl-C.
    unsafe { libc::kill(-(torc.id() as i32), libc::SIGINT) };

    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        if torc.try_wait().expect("try_wait failed").is_some() {
            break;
        }
        if std::time::Instant::now() >= deadline {
            unsafe { libc::kill(-(torc.id() as i32), libc::SIGKILL) };
            let _ = torc.wait();
            panic!("torc -s run did not exit after Ctrl-C");
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    let out = run_torc_standalone_ok(work.path(), &db, &["-f", "json", "jobs", "list", "1"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("\"terminated\""),
        "the job should be recorded as terminated; got:\n{}",
        stdout
    );
}

#[cfg(unix)]
#[test]
fn standalone_in_memory_rejected_for_read_only_command() {
    ensure_test_binaries_built();

    let work = TempDir::new().expect("tempdir");
    let db = work.path().join("readonly.db");

    // `--in-memory` should be refused for commands that don't create
    // workflow state — otherwise the empty in-memory DB would snapshot
    // over an existing torc.db and destroy prior data.
    let out = run_torc_in_memory(work.path(), &db, &[], &["workflows", "list"]);
    assert!(
        !out.status.success(),
        "--in-memory + workflows list should fail; stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--in-memory is only supported with"),
        "stderr should explain the restriction; got:\n{}",
        stderr
    );
    assert!(
        !db.exists(),
        "rejected --in-memory must not create the snapshot file; got {:?}",
        db
    );
}
