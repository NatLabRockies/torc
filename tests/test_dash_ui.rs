//! Smoke test for the torc-dash UI: every tab, Details sub-tab, and dialog renders against a real
//! torc-server without errors. It catches handlers that fail or panic and markup that stops
//! rendering; it does not run the page's JavaScript.

#![cfg(feature = "dash")]

use std::net::TcpListener;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use rstest::rstest;
use serde_json::json;

#[path = "common.rs"]
mod common;

use common::{ServerProcess, create_diamond_workflow, start_server, torc_binary_path};

const TOKEN: &str = "test-token";

struct Dash {
    child: Child,
    base: String,
}

impl Drop for Dash {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start_dash(api_url: &str) -> Dash {
    start_dash_with(api_url, &torc_binary_path().to_string_lossy(), None)
}

/// `agent`: the torc-dash that runs the host routes for this one (`--agent-url`).
fn start_dash_with(api_url: &str, torc_bin: &str, agent: Option<&Dash>) -> Dash {
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let child = Command::new(env!("CARGO_BIN_EXE_torc-dash"))
        .args(["--host", "127.0.0.1", "--port", &port.to_string()])
        .args(["--api-url", api_url])
        .args(["--torc-bin", torc_bin])
        .arg("--torc-server-bin")
        .arg(common::torc_server_binary_path())
        .args(agent.iter().flat_map(|a| ["--agent-url", &a.base]))
        .env("TORC_DASH_AGENT_TOKEN", TOKEN)
        .env("TORC_DASH_TOKEN", TOKEN)
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn torc-dash");
    let base = format!("http://127.0.0.1:{port}");
    let started = Instant::now();
    while reqwest::blocking::get(&base).is_err() {
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "torc-dash did not start"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    Dash { child, base }
}

/// GET a UI route with `signals`; returns the SSE body after checking it is a clean answer.
fn ui_get(dash: &Dash, path: &str, signals: &serde_json::Value) -> String {
    let resp = reqwest::blocking::Client::new()
        .get(format!("{}{path}", dash.base))
        .query(&[("datastar", signals.to_string())])
        .header("X-Torc-Dash-Token", TOKEN)
        .send()
        .unwrap_or_else(|e| panic!("GET {path}: {e}"));
    let status = resp.status();
    let body = resp.text().unwrap();
    assert!(status.is_success(), "GET {path} -> {status}: {body}");
    assert!(
        body.contains("event: datastar-patch-elements"),
        "GET {path} patched nothing: {body}"
    );
    body
}

#[rstest]
fn dash_routes_render(start_server: &ServerProcess) {
    let work = tempfile::tempdir().unwrap();
    let jobs = create_diamond_workflow(&start_server.config, true, work.path());
    let job = jobs.values().next().unwrap();
    let (wf, job_id) = (job.workflow_id, job.id.unwrap());
    let dash = start_dash(&start_server.config.base_path);
    check_routes(&dash, wf, job_id, work.path());
}

/// With `--agent-url`, the UI renders the same, with the torc commands and file reads done by
/// the other torc-dash. This one's torc binary does not exist, so anything that still ran here
/// would fail.
#[rstest]
fn dash_routes_render_through_agent(start_server: &ServerProcess) {
    let work = tempfile::tempdir().unwrap();
    let jobs = create_diamond_workflow(&start_server.config, true, work.path());
    let job = jobs.values().next().unwrap();
    let (wf, job_id) = (job.workflow_id, job.id.unwrap());
    let api_url = &start_server.config.base_path;
    let agent = start_dash(api_url);
    let dash = start_dash_with(api_url, "/nonexistent/torc", Some(&agent));
    check_routes(&dash, wf, job_id, work.path());

    let plan = || {
        reqwest::blocking::Client::new()
            .post(format!("{}/api/cli/execution-plan", dash.base))
            .header("X-Torc-Dash-Token", TOKEN)
            .json(&json!({"workflow_id": wf.to_string()}))
            .send()
            .unwrap()
    };
    let resp = plan();
    assert!(resp.status().is_success());
    let v: serde_json::Value = resp.json().unwrap();
    assert_eq!(v["success"], true, "{v}");

    let body = ui_get(
        &dash,
        &format!(
            "/ui/file?path={}&title=log",
            work.path().join("log.txt").display()
        ),
        &json!({"tab": "details", "wf": wf}),
    );
    assert!(
        body.contains("hello"),
        "file not read through the agent: {body}"
    );

    // An unreachable agent is an error the UI can show, not a hang or a panic.
    drop(agent);
    let resp = plan();
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_GATEWAY);
    let v: serde_json::Value = resp.json().unwrap();
    assert!(v["error"].as_str().unwrap().contains("Cannot reach"), "{v}");
    ui_get(
        &dash,
        "/ui/tab",
        &json!({"tab": "debugging", "wf": wf, "refresh": 0}),
    );
}

/// Settings can start and stop a torc-server of the dashboard's own (not a host route).
#[test]
fn settings_starts_managed_server() {
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let work = tempfile::tempdir().unwrap();
    let dash = start_dash(&format!("http://127.0.0.1:{port}/torc-service/v1"));
    let post = |path: &str, signals: serde_json::Value| {
        reqwest::blocking::Client::new()
            .post(format!("{}{path}", dash.base))
            .header("X-Torc-Dash-Token", TOKEN)
            .json(&signals)
            .send()
            .unwrap()
            .text()
            .unwrap()
    };
    let db = work.path().join("t.db");
    let body = post(
        "/ui/config/server/start",
        json!({"config": {"port": port, "level": "info", "db": db}}),
    );
    assert!(body.contains("Server started"), "{body}");
    let body = post("/ui/config/server/stop", json!({}));
    assert!(body.contains("stopped"), "{body}");
}

fn check_routes(dash: &Dash, wf: i64, job_id: i64, work: &std::path::Path) {
    let sig = |tab: &str, extra: serde_json::Value| {
        let mut s = json!({"tab": tab, "wf": wf, "allUsers": true, "refresh": 0});
        s.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        s
    };

    for tab in [
        "workflows",
        "details",
        "dag",
        "events",
        "debugging",
        "resources",
        "editor",
        "chat",
        "config",
    ] {
        let body = ui_get(dash, "/ui/tab", &sig(tab, json!({})));
        assert!(body.contains("id=\"content\""), "{tab}: no #content");
        assert!(
            body.contains("class=\"dot ok\""),
            "{tab}: torc-server not reached"
        );
        // Table interactions reuse fetched rows and must render the same way.
        ui_get(dash, "/ui/tab?reuse=1&content=1", &sig(tab, json!({})));
        ui_get(dash, "/ui/tab?auto=1", &sig(tab, json!({})));
    }

    for sub in [
        "jobs",
        "running",
        "results",
        "events",
        "files",
        "user_data",
        "resources",
        "schedulers",
        "compute_nodes",
        "scheduled_nodes",
        "slurm_stats",
    ] {
        let body = ui_get(
            dash,
            "/ui/tab?content=1",
            &sig("details", json!({"details": {"sub": sub}})),
        );
        assert!(!body.contains("error-text"), "details/{sub}: {body}");
    }

    let file = work.join("log.txt");
    std::fs::write(&file, "hello\n").unwrap();
    let file_url = format!("/ui/file?path={}&title=log", file.display());
    for path in [
        format!("/ui/job/{job_id}"),
        format!("/ui/details/job/{job_id}/edit"),
        format!("/ui/wf/{wf}/plan"),
        format!("/ui/wf/{wf}/edit"),
        format!("/ui/wf/{wf}/export"),
        format!("/ui/wf/{wf}/schedule"),
        "/ui/workflows/import".to_string(),
        "/ui/create/open".to_string(),
        "/ui/details/def/resources/new".to_string(),
        file_url,
    ] {
        let body = ui_get(dash, &path, &sig("details", json!({})));
        assert!(body.contains("<dialog"), "{path} opened no dialog: {body}");
    }
}
