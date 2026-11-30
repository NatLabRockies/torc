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
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let child = Command::new(env!("CARGO_BIN_EXE_torc-dash"))
        .args(["--host", "127.0.0.1", "--port", &port.to_string()])
        .args(["--api-url", api_url])
        .arg("--torc-bin")
        .arg(torc_binary_path())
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
        let body = ui_get(&dash, "/ui/tab", &sig(tab, json!({})));
        assert!(body.contains("id=\"content\""), "{tab}: no #content");
        assert!(
            body.contains("class=\"dot ok\""),
            "{tab}: torc-server not reached"
        );
        // Table interactions reuse fetched rows and must render the same way.
        ui_get(&dash, "/ui/tab?reuse=1&content=1", &sig(tab, json!({})));
        ui_get(&dash, "/ui/tab?auto=1", &sig(tab, json!({})));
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
            &dash,
            "/ui/tab?content=1",
            &sig("details", json!({"details": {"sub": sub}})),
        );
        assert!(!body.contains("error-text"), "details/{sub}: {body}");
    }

    let file = work.path().join("log.txt");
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
        let body = ui_get(&dash, &path, &sig("details", json!({})));
        assert!(body.contains("<dialog"), "{path} opened no dialog: {body}");
    }
}
