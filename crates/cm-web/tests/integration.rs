use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use cm_colab::MockColabClient;
use cm_core::{AppPaths, Database, GpuTier, SessionState, SpendingLimits};
use cm_web::build_router;
use cm_web::manager::ManagerState;
use tokio::net::TcpListener;

fn temp_paths() -> (std::path::PathBuf, AppPaths) {
    let root = std::env::temp_dir().join(format!("cm-int-{}", uuid::Uuid::new_v4()));
    let paths = AppPaths {
        config_dir: root.join("config"),
        templates_dir: root.join("config/templates"),
        data_dir: root.join("data"),
        userdata_dir: root.join("data/userdata"),
        db_path: root.join("data/state.db"),
        logs_dir: root.join("data/logs"),
        colab_adc_file: root.join("config/colab-adc.json"),
        colab_sessions_file: root.join("colab-sessions.json"),
        daemon_host: "127.0.0.1".to_owned(),
        daemon_port: 0,
        pod_port_range: None,
    };
    (root, paths)
}

async fn spawn_test_server(
    mock: MockColabClient,
) -> (
    std::path::PathBuf,
    String,
    Arc<ManagerState>,
    tokio::task::JoinHandle<()>,
) {
    let (root, paths) = temp_paths();
    cm_core::templates::ensure_default_templates(&paths.templates_dir).unwrap();
    let db = Database::open(&paths.db_path).unwrap();
    let state = ManagerState::new(paths, db, Arc::new(mock), false).unwrap();
    let assets = cm_web::ensure_asset_bundle().ok();
    let router = build_router(Arc::clone(&state), assets);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base_url = format!("http://127.0.0.1:{port}");

    let handle = tokio::spawn(async move {
        let _ = topcoat::serve(listener, router).await;
    });

    (root, base_url, state, handle)
}

#[tokio::test]
async fn web_pages_and_api_lifecycle() {
    let mock = MockColabClient::default();
    let (root, base_url, state, handle) = spawn_test_server(mock).await;
    let client = reqwest::Client::new();

    // 1. Topcoat SSR pages & CSS
    for path in [
        "/",
        "/templates",
        "/secrets",
        "/history",
        "/settings",
        "/app.css",
    ] {
        let resp = client
            .get(format!("{base_url}{path}"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "path {path} should return 200");
    }
    let settings_html = client
        .get(format!("{base_url}/settings"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(settings_html.contains("Spending limits"));
    assert!(settings_html.contains("stepper"));
    assert!(settings_html.contains("switch"));
    let secrets_html = client
        .get(format!("{base_url}/secrets"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(secrets_html.contains("Secrets"));
    assert!(secrets_html.contains("Add secret"));
    let home_html = client
        .get(format!("{base_url}/"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(home_html.contains("colab-manager"));
    assert!(home_html.contains("usage-card"));

    let tpl_browse_html = client
        .get(format!("{base_url}/templates"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(tpl_browse_html.contains("+ New template"));
    assert!(tpl_browse_html.contains("prof-grid"));

    let tpl_edit_html = client
        .get(format!("{base_url}/templates?id=workbench&edit=1"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(tpl_edit_html.contains("Typical startup time"));
    assert!(tpl_edit_html.contains("Recent sessions"));

    // 2. JSON API status + sample usage
    state.sample_usage().await;
    let status: cm_core::StatusSnapshot = client
        .get(format!("{base_url}/api/v1/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status.templates.len(), 3);
    assert!((status.balance_cu.unwrap() - 185.4).abs() < 1e-6);

    // 3. Start workbench session and wait until Ready
    let up_resp = client
        .post(format!("{base_url}/api/v1/sessions/workbench/up"))
        .json(&serde_json::json!({ "initiator": "opencode" }))
        .send()
        .await
        .unwrap();
    assert_eq!(up_resp.status(), 200);

    let mut ready = false;
    for _ in 0..40 {
        let snap: cm_core::StatusSnapshot = client
            .get(format!("{base_url}/api/v1/status"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if let Some(sess) = snap
            .templates
            .iter()
            .find(|t| t.template.id == "workbench")
            .and_then(|t| t.active_session.as_ref())
            && sess.state == SessionState::Ready
        {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(ready, "workbench should transition to Ready");

    // 4. Extend + stop session
    let ext_resp = client
        .post(format!("{base_url}/api/v1/sessions/workbench/extend"))
        .json(&serde_json::json!({ "minutes": 60 }))
        .send()
        .await
        .unwrap();
    assert_eq!(ext_resp.status(), 200);

    let down_resp = client
        .post(format!("{base_url}/api/v1/sessions/workbench/down"))
        .json(&serde_json::json!({ "reason": "done" }))
        .send()
        .await
        .unwrap();
    assert_eq!(down_resp.status(), 200);

    // 5. Budget guard blocks start when min_balance_cu > balance_cu
    let lim_resp = client
        .put(format!("{base_url}/api/v1/limits"))
        .json(&SpendingLimits {
            min_balance_cu: 500.0,
            daily_limit_cu: 15.0,
            monthly_limit_cu: None,
            month_start_day: 1,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(lim_resp.status(), 200);

    let blocked_resp = client
        .post(format!("{base_url}/api/v1/sessions/workbench/up"))
        .send()
        .await
        .unwrap();
    assert_eq!(blocked_resp.status(), 402);

    handle.abort();
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn empty_state_has_no_fake_templates_or_balance() {
    let (root, paths) = temp_paths();
    let db = Database::open(&paths.db_path).unwrap();
    let mock = MockColabClient::default();
    let state = ManagerState::new(paths, db, Arc::new(mock), false).unwrap();
    let assets = cm_web::ensure_asset_bundle().ok();
    let router = build_router(Arc::clone(&state), assets);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base_url = format!("http://127.0.0.1:{port}");
    let handle = tokio::spawn(async move {
        let _ = topcoat::serve(listener, router).await;
    });

    let client = reqwest::Client::new();
    let snap: cm_core::StatusSnapshot = client
        .get(format!("{base_url}/api/v1/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(snap.templates.is_empty());
    assert_eq!(snap.balance_cu, None);

    for path in ["/", "/templates", "/history", "/settings"] {
        let resp = client
            .get(format!("{base_url}{path}"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
    }

    // Auth flow endpoints against MockColabClient
    let start_resp: serde_json::Value = client
        .post(format!("{base_url}/api/v1/auth/start"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        start_resp["auth_url"]
            .as_str()
            .unwrap()
            .contains("https://")
    );

    let complete_resp: serde_json::Value = client
        .post(format!("{base_url}/api/v1/auth/complete"))
        .json(&serde_json::json!({ "code": "test-code" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(complete_resp["ok"], true);
    assert_eq!(complete_resp["snapshot"]["auth_authenticated"], true);
    assert!((complete_resp["snapshot"]["balance_cu"].as_f64().unwrap() - 185.4).abs() < 1e-6);

    // Browser loopback OAuth redirect (/auth/login -> 303, /auth/callback -> 303 -> /)
    let no_redirect = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let login_redir = no_redirect
        .get(format!("{base_url}/auth/login"))
        .send()
        .await
        .unwrap();
    assert_eq!(login_redir.status(), 303);
    assert!(
        login_redir.headers()["location"]
            .to_str()
            .unwrap()
            .contains("accounts.google.com")
    );

    let cb_redir = no_redirect
        .get(format!(
            "{base_url}/auth/callback?code=cb-code&state=mock-state"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(cb_redir.status(), 303);
    assert_eq!(cb_redir.headers()["location"].to_str().unwrap(), "/");

    // Reached from the LAN (headless server): copy-paste code page, no redirect.
    let remote_login = no_redirect
        .get(format!("{base_url}/auth/login"))
        .header("Host", "nas.lan:3840")
        .send()
        .await
        .unwrap();
    assert_eq!(remote_login.status(), 200);
    let page = remote_login.text().await.unwrap();
    assert!(page.contains("accounts.google.com"));
    assert!(page.contains("/api/v1/auth/complete"));

    handle.abort();
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn gpu_choice_without_fallback_and_lease_idle_shutdown() {
    let mock = MockColabClient::default();
    let mock_state = Arc::clone(&mock.state);
    let (root, base_url, state, handle) = spawn_test_server(mock).await;
    let client = reqwest::Client::new();
    let up = |body: serde_json::Value| {
        client
            .post(format!("{base_url}/api/v1/sessions/image-studio/up"))
            .json(&body)
            .send()
    };

    // image-studio supports L4 and T4: a start must name one.
    let resp = up(serde_json::json!({})).await.unwrap();
    assert_eq!(resp.status(), 400);
    assert!(resp.text().await.unwrap().contains("choose one"));

    // A GPU the template does not support is refused.
    let resp = up(serde_json::json!({ "gpu": "a100" })).await.unwrap();
    assert_eq!(resp.status(), 400);

    // Colab reports only T4 as eligible: L4 is refused before any VM is made.
    mock_state.lock().unwrap().eligible_gpus = Some(vec![GpuTier::T4]);
    state.sample_usage().await;
    assert_eq!(
        state.snapshot().unwrap().eligible_gpus,
        Some(vec![GpuTier::T4])
    );
    let resp = up(serde_json::json!({ "gpu": "l4" })).await.unwrap();
    assert_eq!(resp.status(), 400);
    assert!(resp.text().await.unwrap().contains("not available"));
    assert!(state.db.active_sessions().unwrap().is_empty());

    // L4 is eligible but Colab has none at deploy time: the session fails,
    // and T4 is not tried.
    {
        let mut st = mock_state.lock().unwrap();
        st.eligible_gpus = Some(vec![GpuTier::L4, GpuTier::T4]);
        st.fail_gpu.push(GpuTier::L4);
    }
    state.sample_usage().await;
    let resp = up(serde_json::json!({ "gpu": "l4" })).await.unwrap();
    assert_eq!(resp.status(), 200);
    let mut failed = None;
    for _ in 0..40 {
        if let Some(prev) = state.db.last_finished_session("image-studio").unwrap() {
            failed = Some(prev);
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let failed = failed.expect("session should have failed");
    assert_eq!(failed.state, SessionState::Failed);
    assert_eq!(failed.gpu, GpuTier::L4);
    assert!(
        failed
            .error_message
            .unwrap_or_default()
            .contains("L4 unavailable")
    );
    assert!(
        !mock_state
            .lock()
            .unwrap()
            .call_log
            .iter()
            .any(|c| c == "new_session:T4"),
        "no fallback allocation expected"
    );

    // Start on T4 explicitly, with a lease.
    let resp = up(serde_json::json!({
        "gpu": "t4",
        "initiator": "agent",
        "lease_owner": "batch-1",
        "lease_ttl_secs": 3600
    }))
    .await
    .unwrap();
    assert_eq!(resp.status(), 200);

    let mut chosen_gpu = None;
    let mut lease_id = None;
    for _ in 0..40 {
        let snap = state.snapshot().unwrap();
        let tv = snap
            .templates
            .iter()
            .find(|t| t.template.id == "image-studio")
            .unwrap();
        if let Some(ref s) = tv.active_session
            && s.state == SessionState::Ready
        {
            chosen_gpu = Some(s.gpu);
            lease_id = tv.leases.first().map(|l| l.id.clone());
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(chosen_gpu, Some(GpuTier::T4));
    let lid = lease_id.expect("lease should be acquired");

    // Simulate idle elapsed beyond template idle_minutes while lease is held -> must stay alive
    let mut sess = state
        .db
        .active_sessions()
        .unwrap()
        .into_iter()
        .find(|s| s.template_id == "image-studio")
        .unwrap();
    sess.last_use_at = Utc::now() - chrono::Duration::minutes(30);
    state.db.update_session(&sess).unwrap();

    state.supervisor_tick().await;
    assert_eq!(state.db.active_sessions().unwrap().len(), 1);

    // Release lease and tick -> idle shutdown triggers automatically
    assert!(state.release_lease(&lid).unwrap());
    state.supervisor_tick().await;
    assert!(state.db.active_sessions().unwrap().is_empty());

    handle.abort();
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn template_scripts_api_roundtrip() {
    let mock = MockColabClient::default();
    let (root, base_url, _state, handle) = spawn_test_server(mock).await;
    let client = reqwest::Client::new();

    let tpl = serde_json::json!({
        "id": "demo-tpl",
        "name": "Demo Template",
        "description": "Integration test template",
        "hardware": ["cpu"],
        "user_folders": ["/content/work"],
        "contract": {
            "service": "shell",
            "local_port": null,
            "vm_port": null,
            "health": null
        },
        "idle_minutes": 10,
        "budget_per_session": 5.0
    });

    let create_resp = client
        .post(format!("{base_url}/api/v1/templates"))
        .json(&tpl)
        .send()
        .await
        .unwrap();
    assert_eq!(create_resp.status(), 200);

    for (kind, body) in [
        ("install", "#!/usr/bin/env bash\necho install\n"),
        ("start", "#!/usr/bin/env bash\necho start\n"),
    ] {
        let put_resp = client
            .put(format!(
                "{base_url}/api/v1/templates/demo-tpl/scripts/{kind}"
            ))
            .json(&serde_json::json!({ "content": body }))
            .send()
            .await
            .unwrap();
        assert_eq!(put_resp.status(), 200);

        let get_resp: serde_json::Value = client
            .get(format!(
                "{base_url}/api/v1/templates/demo-tpl/scripts/{kind}"
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(get_resp["kind"], kind);
        assert_eq!(get_resp["content"], body);
    }

    let bad_resp = client
        .get(format!(
            "{base_url}/api/v1/templates/demo-tpl/scripts/other"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_resp.status(), 400);

    handle.abort();
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn install_script_nonzero_exit_fails_session() {
    let mock = MockColabClient::default();
    mock.state
        .lock()
        .unwrap()
        .bash_outputs
        .push_back(Ok("__CM_EXIT=1\nboom line\n".to_owned()));
    let (root, base_url, _state, handle) = spawn_test_server(mock).await;
    let client = reqwest::Client::new();

    let up_resp = client
        .post(format!("{base_url}/api/v1/sessions/workbench/up"))
        .json(&serde_json::json!({ "initiator": "test" }))
        .send()
        .await
        .unwrap();
    assert_eq!(up_resp.status(), 200);

    let mut failed_msg = None;
    for _ in 0..40 {
        let snap: cm_core::StatusSnapshot = client
            .get(format!("{base_url}/api/v1/status"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let tv = snap
            .templates
            .iter()
            .find(|t| t.template.id == "workbench")
            .unwrap();
        if tv.active_session.is_none() {
            // Check history events or last_finished_session via DB
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let hist: cm_core::HistorySnapshot = client
        .get(format!("{base_url}/api/v1/history"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    if let Some(ev) = hist
        .events
        .iter()
        .find(|e| e.title.contains("failed to start"))
    {
        failed_msg = Some(ev.detail.clone());
    }
    let msg = failed_msg.expect("failed event should be recorded");
    assert!(msg.contains("install exited with code 1"), "got: {msg}");

    let logs: serde_json::Value = client
        .get(format!("{base_url}/api/v1/sessions/workbench/logs"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let lines = logs["lines"].as_array().unwrap();
    assert!(
        lines
            .iter()
            .any(|l| l.as_str().is_some_and(|s| s.contains("install: boom line"))),
        "expected install tail output in logs, got: {lines:?}"
    );

    handle.abort();
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn user_folder_backup_restore_and_periodic_lock() {
    let mock = MockColabClient::default();
    let mock_state = mock.state.clone();
    let (root, base_url, state, handle) = spawn_test_server(mock).await;
    let client = reqwest::Client::new();

    // Create template with user_folders and start.sh
    let tpl = serde_json::json!({
        "id": "work-bk",
        "name": "Work Backup",
        "description": "Test user folders",
        "hardware": ["cpu"],
        "user_folders": ["/content/work"],
        "contract": { "service": "shell", "local_port": null, "vm_port": null, "health": null },
        "idle_minutes": 10,
        "budget_per_session": 5.0
    });
    assert_eq!(
        client
            .post(format!("{base_url}/api/v1/templates"))
            .json(&tpl)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        client
            .put(format!("{base_url}/api/v1/templates/work-bk/scripts/start"))
            .json(&serde_json::json!({ "content": "#!/usr/bin/env bash\necho started\n" }))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );

    // Backup when not running returns 409
    assert_eq!(
        client
            .post(format!("{base_url}/api/v1/sessions/work-bk/backup"))
            .send()
            .await
            .unwrap()
            .status(),
        409
    );

    // 1. Start session
    assert_eq!(
        client
            .post(format!("{base_url}/api/v1/sessions/work-bk/up"))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    for _ in 0..40 {
        if state
            .db
            .active_sessions()
            .unwrap()
            .iter()
            .any(|s| s.template_id == "work-bk" && s.state == SessionState::Ready)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // Periodic backup skipped when per-template lock is held
    {
        let lock = state.template_lock("work-bk");
        let _guard = lock.lock().await;
        state.periodic_backup_tick().await;
        assert!(mock_state.lock().unwrap().recorded_downloads.is_empty());
    }

    // 2. Stop session -> backup runs -> download_file called & latest.tar.gz exists
    mock_state
        .lock()
        .unwrap()
        .bash_outputs
        .push_back(Ok("__CM_BACKUP=128\n".to_owned()));
    assert_eq!(
        client
            .post(format!("{base_url}/api/v1/sessions/work-bk/down"))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );

    let latest = state.paths.userdata_dir.join("work-bk/latest.tar.gz");
    assert!(latest.exists(), "latest.tar.gz should exist after down");
    assert!(
        mock_state
            .lock()
            .unwrap()
            .recorded_downloads
            .iter()
            .any(|(rel, _)| rel == "content/cm/userdata.tar.gz")
    );

    // 3. Start again -> upload_file called with content/cm/userdata.tar.gz before start script runs
    mock_state.lock().unwrap().call_log.clear();
    assert_eq!(
        client
            .post(format!("{base_url}/api/v1/sessions/work-bk/up"))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    for _ in 0..40 {
        if state
            .db
            .active_sessions()
            .unwrap()
            .iter()
            .any(|s| s.template_id == "work-bk" && s.state == SessionState::Ready)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let call_log = mock_state.lock().unwrap().call_log.clone();
    let upload_idx = call_log
        .iter()
        .position(|c| c == "upload:content/cm/userdata.tar.gz")
        .expect("upload_file should be called for restore");
    let start_idx = call_log
        .iter()
        .position(|c| c == "bash:start")
        .expect("start script should run");
    assert!(
        upload_idx < start_idx,
        "restore upload must precede start.sh: {call_log:?}"
    );

    // 4. Oversized backup on stop still stops VM and records "Backup failed" event
    let huge = 250_u64 * 1024 * 1024;
    mock_state
        .lock()
        .unwrap()
        .bash_outputs
        .push_back(Ok(format!("__CM_BACKUP={huge}\n")));
    assert_eq!(
        client
            .post(format!("{base_url}/api/v1/sessions/work-bk/down"))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert!(state.db.active_sessions().unwrap().is_empty());
    let events = state.db.recent_events(10).unwrap();
    assert!(events.iter().any(|e| e.title == "Backup failed"));

    handle.abort();
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn pull_file_and_dir_and_updates_activity() {
    let mock = MockColabClient::default();
    let mock_state = mock.state.clone();
    let (root, base_url, state, handle) = spawn_test_server(mock).await;
    let client = reqwest::Client::new();

    // Start workbench
    assert_eq!(
        client
            .post(format!("{base_url}/api/v1/sessions/workbench/up"))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    for _ in 0..40 {
        if state
            .db
            .active_sessions()
            .unwrap()
            .iter()
            .any(|s| s.template_id == "workbench" && s.state == SessionState::Ready)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // Set old last_use_at to verify pull updates activity
    let mut sess = state
        .db
        .active_sessions()
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    let old_use = Utc::now() - chrono::Duration::minutes(5);
    sess.last_use_at = old_use;
    state.db.update_session(&sess).unwrap();

    // 1. Invalid remote path -> 400
    let bad_resp = client
        .post(format!("{base_url}/api/v1/sessions/workbench/pull"))
        .json(&serde_json::json!({
            "remote_path": "/etc/passwd",
            "local_path": root.join("out.txt").to_string_lossy()
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_resp.status(), 400);

    // 2. Missing remote path -> 404
    mock_state
        .lock()
        .unwrap()
        .bash_outputs
        .push_back(Ok("__CM_PULL=missing\n".to_owned()));
    let miss_resp = client
        .post(format!("{base_url}/api/v1/sessions/workbench/pull"))
        .json(&serde_json::json!({
            "remote_path": "/content/nope",
            "local_path": root.join("nope").to_string_lossy()
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(miss_resp.status(), 404);

    // 3. File pull
    {
        let mut st = mock_state.lock().unwrap();
        st.bash_outputs
            .push_back(Ok("__CM_PULL=file 11\n".to_owned()));
        st.download_fixtures
            .insert("content/work/a.txt".to_owned(), b"hello world".to_vec());
    }
    let local_file = root.join("pulled/a.txt");
    let file_resp: serde_json::Value = client
        .post(format!("{base_url}/api/v1/sessions/workbench/pull"))
        .json(&serde_json::json!({
            "remote_path": "/content/work/a.txt",
            "local_path": local_file.to_string_lossy()
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(file_resp["kind"], "file");
    assert_eq!(file_resp["size_bytes"], 11);
    assert_eq!(std::fs::read(&local_file).unwrap(), b"hello world");

    // 4. Directory pull (tar.gz with top-level dir "out/sub/b.txt")
    let mut tar_gz_bytes = Vec::new();
    {
        let enc = flate2::write::GzEncoder::new(&mut tar_gz_bytes, flate2::Compression::default());
        let mut builder = tar::Builder::new(enc);
        let content = b"nested file";
        let mut header = tar::Header::new_gnu();
        header.set_size(content.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, "out/sub/b.txt", &content[..])
            .unwrap();
        let enc = builder.into_inner().unwrap();
        enc.finish().unwrap();
    }
    {
        let mut st = mock_state.lock().unwrap();
        st.bash_outputs
            .push_back(Ok(format!("__CM_PULL=dir {}\n", tar_gz_bytes.len())));
        st.download_fixtures
            .insert("content/cm/pull.tar.gz".to_owned(), tar_gz_bytes);
    }
    let local_dir = root.join("pulled_dir");
    let dir_resp: serde_json::Value = client
        .post(format!("{base_url}/api/v1/sessions/workbench/pull"))
        .json(&serde_json::json!({
            "remote_path": "/content/work/out",
            "local_path": local_dir.to_string_lossy()
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(dir_resp["kind"], "dir");
    assert_eq!(
        std::fs::read(local_dir.join("sub/b.txt")).unwrap(),
        b"nested file"
    );

    // Activity updated
    let updated_sess = state
        .db
        .active_sessions()
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    assert!(updated_sess.last_use_at > old_use);

    handle.abort();
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn secrets_validation_injection_and_redaction() {
    cm_core::secrets::install_in_memory_keyring();

    let mock = MockColabClient::default();
    let mock_state = mock.state.clone();
    let (root, base_url, state, handle) = spawn_test_server(mock).await;
    let client = reqwest::Client::new();

    // Create template requiring HF_TOKEN
    let tpl = serde_json::json!({
        "id": "sec-tpl",
        "name": "Secret Template",
        "description": "Uses HF_TOKEN",
        "hardware": ["cpu"],
        "secrets": ["HF_TOKEN"],
        "contract": { "service": "shell", "local_port": null, "vm_port": null, "health": null },
        "idle_minutes": 10,
        "budget_per_session": 5.0
    });
    assert_eq!(
        client
            .post(format!("{base_url}/api/v1/templates"))
            .json(&tpl)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        client
            .put(format!(
                "{base_url}/api/v1/templates/sec-tpl/scripts/install"
            ))
            .json(&serde_json::json!({ "content": "#!/usr/bin/env bash\necho token=$HF_TOKEN\n" }))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );

    // 1. Start with missing secret fails immediately before creating VM
    let missing_resp = client
        .post(format!("{base_url}/api/v1/sessions/sec-tpl/up"))
        .send()
        .await
        .unwrap();
    assert_eq!(missing_resp.status(), 400);
    assert!(state.db.active_sessions().unwrap().is_empty());
    assert!(mock_state.lock().unwrap().active.is_empty());

    // 2. Store secret via API (204) and list via GET (200)
    let put_resp = client
        .put(format!("{base_url}/api/v1/secrets/HF_TOKEN"))
        .json(&serde_json::json!({ "value": "secret_abc123" }))
        .send()
        .await
        .unwrap();
    assert_eq!(put_resp.status(), 204);

    let list_resp: serde_json::Value = client
        .get(format!("{base_url}/api/v1/secrets"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list_resp[0]["name"], "HF_TOKEN");
    assert_eq!(list_resp[0]["used_by"][0], "sec-tpl");
    assert!(!list_resp.to_string().contains("secret_abc123"));

    // 3. Start succeeds, uploads secrets.env, and redacts secret value in logs
    mock_state
        .lock()
        .unwrap()
        .bash_outputs
        .push_back(Ok("ok\n".to_owned())); // chmod 600
    mock_state
        .lock()
        .unwrap()
        .bash_outputs
        .push_back(Ok("__CM_EXIT=0\ntoken=secret_abc123\n".to_owned()));
    assert_eq!(
        client
            .post(format!("{base_url}/api/v1/sessions/sec-tpl/up"))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    for _ in 0..40 {
        if state
            .db
            .active_sessions()
            .unwrap()
            .iter()
            .any(|s| s.template_id == "sec-tpl" && s.state == SessionState::Ready)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    assert!(
        mock_state
            .lock()
            .unwrap()
            .recorded_uploads
            .iter()
            .any(|(_, rel)| rel == "content/cm/secrets.env")
    );
    let logs = state.recent_logs("sec-tpl", 50);
    assert!(logs.iter().any(|l| l.contains("token=***")));
    assert!(!logs.iter().any(|l| l.contains("secret_abc123")));

    // 4. Delete secret -> 204
    let del_resp = client
        .delete(format!("{base_url}/api/v1/secrets/HF_TOKEN"))
        .send()
        .await
        .unwrap();
    assert_eq!(del_resp.status(), 204);

    handle.abort();
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn monthly_budget_blocks_start_and_stops_running_session() {
    let mock = MockColabClient::default();
    let (root, base_url, state, handle) = spawn_test_server(mock).await;
    let client = reqwest::Client::new();

    // Start workbench and let it become Ready
    assert_eq!(
        client
            .post(format!("{base_url}/api/v1/sessions/workbench/up"))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    for _ in 0..40 {
        if state
            .db
            .active_sessions()
            .unwrap()
            .iter()
            .any(|s| s.template_id == "workbench" && s.state == SessionState::Ready)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // Set monthly limit = 1.0, and simulate session spending 1.0 CU (below workbench's 2.0 session limit)
    let lim_resp = client
        .put(format!("{base_url}/api/v1/limits"))
        .json(&SpendingLimits {
            min_balance_cu: 10.0,
            daily_limit_cu: 500.0,
            monthly_limit_cu: Some(1.0),
            month_start_day: 1,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(lim_resp.status(), 200);

    let mut sess = state
        .db
        .active_sessions()
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    sess.spent_cu = 1.0;
    state.db.update_session(&sess).unwrap();

    // Supervisor tick stops it with monthly limit message
    state.supervisor_tick().await;
    assert!(state.db.active_sessions().unwrap().is_empty());
    let events = state.db.recent_events(10).unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.detail.contains("Reached your 1-credit monthly limit")),
        "expected monthly stop event, got: {events:?}"
    );

    // Subsequent start is blocked with 402
    let blocked = client
        .post(format!("{base_url}/api/v1/sessions/workbench/up"))
        .send()
        .await
        .unwrap();
    assert_eq!(blocked.status(), 402);

    handle.abort();
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn session_loss_detection_outage_guard_and_bounded_recreate() {
    let mock = MockColabClient::default();
    let mock_state = Arc::clone(&mock.state);
    let (root, base_url, state, handle) = spawn_test_server(mock).await;
    let client = reqwest::Client::new();

    // Configure image-studio with on_lost = recreate
    let mut tpl = state.get_template("image-studio").unwrap();
    tpl.on_lost = cm_core::OnLost::Recreate;
    tpl.idle_minutes = 60;
    cm_core::templates::save_template(&state.paths.templates_dir, &tpl).unwrap();

    // Start image-studio and wait until Ready
    assert_eq!(
        client
            .post(format!("{base_url}/api/v1/sessions/image-studio/up"))
            .json(&serde_json::json!({ "gpu": "l4" }))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let mut first_sess = None;
    for _ in 0..40 {
        if let Some(s) = state
            .db
            .active_sessions()
            .unwrap()
            .into_iter()
            .find(|s| s.template_id == "image-studio" && s.state == SessionState::Ready)
        {
            first_sess = Some(s);
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let first_sess = first_sess.expect("image-studio should become Ready");

    // Acquire a lease to verify leases on lost session are released
    let lease_resp = client
        .post(format!("{base_url}/api/v1/leases"))
        .json(&serde_json::json!({
            "template_id": "image-studio",
            "owner": "test-runner",
            "ttl_secs": 300
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(lease_resp.status(), 200);
    assert_eq!(state.db.active_leases().unwrap().len(), 1);

    // Case 1: Colab returns empty list WITHOUT keepalive failure -> outage guard skips loss
    {
        let mut st = mock_state.lock().unwrap();
        st.active.clear();
    }
    state.reconcile_sessions().await;
    assert_eq!(state.db.active_sessions().unwrap().len(), 1);

    // Case 2: Keepalive fails too -> session marked Lost, lease released, recovery started
    {
        let mut st = mock_state.lock().unwrap();
        st.fail_keepalive_sessions
            .insert(first_sess.colab_session_name.clone());
    }
    state.send_all_keepalives().await;
    state.reconcile_sessions().await;

    assert!(
        state.db.active_leases().unwrap().is_empty(),
        "leases on lost session must be released"
    );
    let events = state.db.recent_events(10).unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.kind == cm_core::EventKind::Err
                && e.title == "image-studio was ended by Colab"),
        "expected ended-by-Colab error event, got: {events:?}"
    );

    // Wait for recreated session to become Ready
    let mut recovered = None;
    for _ in 0..40 {
        if let Some(s) = state.db.active_sessions().unwrap().into_iter().find(|s| {
            s.template_id == "image-studio"
                && s.id != first_sess.id
                && s.state == SessionState::Ready
        }) {
            recovered = Some(s);
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let recovered = recovered.expect("recovery session should start and become Ready");
    assert_eq!(recovered.initiator, "recovery");

    // Case 3: Second loss within 1 hour (>= 2) -> marked Lost, NOT recreated
    {
        let mut st = mock_state.lock().unwrap();
        st.active.clear();
        st.fail_keepalive_sessions
            .insert(recovered.colab_session_name.clone());
    }
    state.send_all_keepalives().await;
    state.reconcile_sessions().await;

    assert!(
        state.db.active_sessions().unwrap().is_empty(),
        "second loss within 1h must not recreate"
    );
    let snap: cm_core::StatusSnapshot = client
        .get(format!("{base_url}/api/v1/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let tv = snap
        .templates
        .into_iter()
        .find(|t| t.template.id == "image-studio")
        .unwrap();
    assert_eq!(tv.last_outcome, Some(SessionState::Lost));
    assert_eq!(
        tv.last_stop_reason.as_deref(),
        Some("Ended remotely on Colab")
    );

    let events2 = state.db.recent_events(10).unwrap();
    assert!(
        events2.iter().any(|e| e
            .title
            .contains("was lost twice within an hour; not recreating")),
        "expected rate-limit recovery event, got: {events2:?}"
    );

    handle.abort();
    let _ = std::fs::remove_dir_all(root);
}

fn find_or_build_cm_bin() -> std::path::PathBuf {
    let exe = std::env::current_exe().unwrap();
    for ancestor in exe.ancestors() {
        let candidate = ancestor.join("cm");
        if candidate.is_file() {
            return candidate;
        }
    }
    let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let workspace_root = manifest_dir.parent().unwrap().parent().unwrap();
    let status = std::process::Command::new("cargo")
        .current_dir(workspace_root)
        .args(["build", "-p", "cm-cli"])
        .status()
        .expect("cargo build -p cm-cli should run");
    assert!(status.success(), "cargo build -p cm-cli failed");
    workspace_root.join("target/debug/cm")
}

#[tokio::test]
async fn lease_renew_api_and_cm_attach_down_on_exit() {
    use tokio::io::{AsyncBufReadExt, BufReader};

    let mock = MockColabClient::default();
    let (root, base_url, state, handle) = spawn_test_server(mock).await;
    let client = reqwest::Client::new();
    let port: u16 = base_url.rsplit(':').next().unwrap().parse().unwrap();

    // Unknown lease renewal returns 404
    let missing = client
        .post(format!("{base_url}/api/v1/leases/nonexistent/renew"))
        .json(&serde_json::json!({ "ttl_secs": 120 }))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);

    // Build / locate `cm` binary and spawn `cm attach chat-brain --down-on-exit --ttl 3`
    let cm_bin = find_or_build_cm_bin();
    let mut child = tokio::process::Command::new(&cm_bin)
        .args([
            "attach",
            "chat-brain",
            "--gpu",
            "a100",
            "--down-on-exit",
            "--ttl",
            "3",
        ])
        .env("CM_HOST", "127.0.0.1")
        .env("CM_PORT", port.to_string())
        .env("CM_CONFIG_DIR", &state.paths.config_dir)
        .env("CM_DATA_DIR", &state.paths.data_dir)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn cm attach");

    let child_pid = child.id().expect("child pid");
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout).lines();
    let first_line = tokio::time::timeout(Duration::from_secs(10), reader.next_line())
        .await
        .expect("cm attach should print endpoint line")
        .unwrap()
        .expect("stdout line");
    assert_eq!(first_line.trim(), "http://127.0.0.1:18080");

    // Verify attach:<pid> lease exists and renews
    let leases = state.db.active_leases().unwrap();
    let attach_lease = leases
        .iter()
        .find(|l| l.owner == format!("attach:{child_pid}"))
        .expect("attach lease should exist")
        .clone();
    tokio::time::sleep(Duration::from_millis(1300)).await;
    let renewed_leases = state.db.active_leases().unwrap();
    let renewed_lease = renewed_leases
        .iter()
        .find(|l| l.id == attach_lease.id)
        .expect("attach lease should still exist");
    assert!(
        renewed_lease.expires_at > attach_lease.expires_at,
        "expected lease expires_at to advance on renewal"
    );

    // Send SIGTERM -> releases lease and stops VM since no other lease remains
    #[cfg(unix)]
    {
        let kill_ok = std::process::Command::new("kill")
            .args(["-TERM", &child_pid.to_string()])
            .status()
            .unwrap()
            .success();
        assert!(kill_ok, "kill -TERM should succeed");
    }
    let exit = tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .expect("cm attach should exit promptly on SIGTERM")
        .unwrap();
    assert!(exit.success(), "expected exit code 0, got {exit:?}");

    assert!(state.db.active_leases().unwrap().is_empty());
    assert!(state.db.active_sessions().unwrap().is_empty());
    let last = state
        .db
        .last_finished_session("chat-brain")
        .unwrap()
        .unwrap();
    assert_eq!(last.stop_reason.as_deref(), Some("attach ended"));

    // Start again and attach while another lease is held -> SIGTERM should keep VM up
    assert_eq!(
        client
            .post(format!("{base_url}/api/v1/sessions/chat-brain/up"))
            .json(&serde_json::json!({
                "initiator": "cli",
                "gpu": "a100",
                "lease_owner": "other-agent",
                "lease_ttl_secs": 300
            }))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let mut child2 = tokio::process::Command::new(&cm_bin)
        .args(["attach", "chat-brain", "--down-on-exit", "--ttl", "30"])
        .env("CM_HOST", "127.0.0.1")
        .env("CM_PORT", port.to_string())
        .env("CM_CONFIG_DIR", &state.paths.config_dir)
        .env("CM_DATA_DIR", &state.paths.data_dir)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn second cm attach");
    let pid2 = child2.id().unwrap();
    let mut r2 = BufReader::new(child2.stdout.take().unwrap()).lines();
    let line2 = tokio::time::timeout(Duration::from_secs(10), r2.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(line2.trim(), "http://127.0.0.1:18080");
    #[cfg(unix)]
    {
        assert!(
            std::process::Command::new("kill")
                .args(["-TERM", &pid2.to_string()])
                .status()
                .unwrap()
                .success()
        );
    }
    let exit2 = tokio::time::timeout(Duration::from_secs(10), child2.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(exit2.success());
    assert_eq!(state.db.active_sessions().unwrap().len(), 1);
    assert_eq!(state.db.active_leases().unwrap().len(), 1);
    assert_eq!(state.db.active_leases().unwrap()[0].owner, "other-agent");

    handle.abort();
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn pod_multi_deploy_restart_delete_and_template_guard() {
    let mock = MockColabClient::default();
    let mock_state = Arc::clone(&mock.state);
    let (root, base_url, state, handle) = spawn_test_server(mock).await;
    let client = reqwest::Client::new();

    // Configure user_folders on image-studio so per-pod backups are exercised
    let mut img_tpl = state.get_template("image-studio").unwrap();
    img_tpl.user_folders = vec!["/content/work".to_owned()];
    cm_core::templates::save_template(&state.paths.templates_dir, &img_tpl).unwrap();

    // 1. Deploy two simultaneous pods from the same template (image-studio, base port 18188)
    let p1_resp: serde_json::Value = client
        .post(format!("{base_url}/api/v1/pods"))
        .json(&serde_json::json!({
            "template_id": "image-studio",
            "name": "img-a",
            "gpu": "l4",
            "initiator": "test"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(p1_resp["pod"]["id"], "img-a");
    assert_eq!(p1_resp["pod"]["local_port"], 18188);

    let p2_resp: serde_json::Value = client
        .post(format!("{base_url}/api/v1/pods"))
        .json(&serde_json::json!({
            "template_id": "image-studio",
            "name": "img-b",
            "gpu": "t4",
            "initiator": "test"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(p2_resp["pod"]["id"], "img-b");
    assert_eq!(p2_resp["pod"]["local_port"], 18189);

    for _ in 0..40 {
        let active = state.db.active_sessions().unwrap();
        let ready_count = active
            .iter()
            .filter(|s| {
                (s.pod_id == "img-a" || s.pod_id == "img-b") && s.state == SessionState::Ready
            })
            .count();
        if ready_count == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let snap: cm_core::StatusSnapshot = client
        .get(format!("{base_url}/api/v1/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let tpl_view = snap
        .templates
        .iter()
        .find(|t| t.template.id == "image-studio")
        .unwrap();
    assert_eq!(tpl_view.pod_count, 2);
    assert_eq!(tpl_view.running_pod_count, 2);
    assert_eq!(snap.pods.len(), 2);

    // 2. Refuses deleting a running pod (409) and refuses deleting template with pods (409)
    let del_running = client
        .delete(format!("{base_url}/api/v1/pods/img-a"))
        .send()
        .await
        .unwrap();
    assert_eq!(del_running.status(), 409);

    let del_tpl_busy = client
        .delete(format!("{base_url}/api/v1/templates/image-studio"))
        .send()
        .await
        .unwrap();
    assert_eq!(del_tpl_busy.status(), 409);

    // 3. Stop img-a (saving backup) while img-b keeps running
    mock_state
        .lock()
        .unwrap()
        .bash_outputs
        .push_back(Ok("__CM_BACKUP=256\n".to_owned()));
    let stop_a = client
        .post(format!("{base_url}/api/v1/pods/img-a/stop"))
        .json(&serde_json::json!({ "reason": "done for now" }))
        .send()
        .await
        .unwrap();
    assert_eq!(stop_a.status(), 200);
    assert!(
        state
            .paths
            .userdata_dir
            .join("img-a/latest.tar.gz")
            .exists(),
        "stopped pod img-a should keep its isolated backup"
    );
    assert_eq!(state.db.active_sessions().unwrap().len(), 1);
    assert_eq!(state.db.active_sessions().unwrap()[0].pod_id, "img-b");

    // 4. Restart stopped pod img-a on a different supported GPU (T4)
    let restart_a: cm_core::SessionRecord = client
        .post(format!("{base_url}/api/v1/pods/img-a/start"))
        .json(&serde_json::json!({ "gpu": "t4", "initiator": "test" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(restart_a.pod_id, "img-a");
    assert_eq!(restart_a.gpu, cm_core::GpuTier::T4);
    for _ in 0..40 {
        if state
            .db
            .active_sessions()
            .unwrap()
            .iter()
            .any(|s| s.pod_id == "img-a" && s.state == SessionState::Ready)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // 5. Stop img-a and delete it -> removes pod record + backup dir, leaves template & img-b intact
    mock_state
        .lock()
        .unwrap()
        .bash_outputs
        .push_back(Ok("__CM_BACKUP=256\n".to_owned()));
    assert_eq!(
        client
            .post(format!("{base_url}/api/v1/pods/img-a/stop"))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let del_a = client
        .delete(format!("{base_url}/api/v1/pods/img-a"))
        .send()
        .await
        .unwrap();
    assert_eq!(del_a.status(), 200);
    assert!(!state.paths.userdata_dir.join("img-a").exists());

    let pods_after: Vec<cm_core::PodView> = client
        .get(format!("{base_url}/api/v1/pods"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(pods_after.len(), 1);
    assert_eq!(pods_after[0].pod.id, "img-b");

    // Template still intact
    assert_eq!(
        client
            .get(format!("{base_url}/api/v1/templates/image-studio"))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );

    handle.abort();
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn secrets_page_missing_tracking_and_template_assignment() {
    cm_core::secrets::install_in_memory_keyring();

    let mock = MockColabClient::default();
    let (root, base_url, _state, handle) = spawn_test_server(mock).await;
    let client = reqwest::Client::new();

    // Template requiring a not-yet-stored secret
    let tpl = serde_json::json!({
        "id": "sec-check",
        "name": "Secret Check",
        "description": "Needs MISSING_KEY",
        "hardware": ["cpu"],
        "secrets": ["MISSING_KEY"],
        "contract": { "service": "shell", "local_port": null, "vm_port": null, "health": null },
        "idle_minutes": 10,
        "budget_per_session": 5.0
    });
    assert_eq!(
        client
            .post(format!("{base_url}/api/v1/templates"))
            .json(&tpl)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );

    let snap_before: cm_core::StatusSnapshot = client
        .get(format!("{base_url}/api/v1/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        snap_before
            .missing_secrets
            .contains(&"MISSING_KEY".to_owned()),
        "expected MISSING_KEY in missing_secrets, got {:?}",
        snap_before.missing_secrets
    );

    let secrets_html = client
        .get(format!("{base_url}/secrets"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(secrets_html.contains("MISSING_KEY"));
    assert!(secrets_html.contains("nav-badge"));

    // Store secret and assign to both sec-check and workbench
    let put_resp = client
        .put(format!("{base_url}/api/v1/secrets/MISSING_KEY"))
        .json(&serde_json::json!({
            "value": "super_secret_val",
            "templates": ["sec-check", "workbench"]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(put_resp.status(), 204);

    let list: Vec<cm_core::secrets::SecretInfo> = client
        .get(format!("{base_url}/api/v1/secrets"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let entry = list.iter().find(|s| s.name == "MISSING_KEY").unwrap();
    assert!(entry.updated_at.is_some());
    assert!(entry.used_by.contains(&"sec-check".to_owned()));
    assert!(entry.used_by.contains(&"workbench".to_owned()));

    let snap_after: cm_core::StatusSnapshot = client
        .get(format!("{base_url}/api/v1/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(snap_after.missing_secrets.is_empty());
    assert!(snap_after.secrets_count >= 1);

    // Cleanup secret from shared in-memory keyring
    let _ = client
        .delete(format!("{base_url}/api/v1/secrets/MISSING_KEY"))
        .send()
        .await;

    handle.abort();
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn cli_pod_create_list_stop_start_delete() {
    let mock = MockColabClient::default();
    let (root, base_url, state, handle) = spawn_test_server(mock).await;
    let port: u16 = base_url.rsplit(':').next().unwrap().parse().unwrap();
    let cm_bin = find_or_build_cm_bin();

    let run_cm = |args: Vec<&'static str>| {
        let cm_bin = cm_bin.clone();
        let config_dir = state.paths.config_dir.clone();
        let data_dir = state.paths.data_dir.clone();
        async move {
            tokio::process::Command::new(&cm_bin)
                .args(args)
                .env("CM_HOST", "127.0.0.1")
                .env("CM_PORT", port.to_string())
                .env("CM_CONFIG_DIR", &config_dir)
                .env("CM_DATA_DIR", &data_dir)
                .output()
                .await
                .expect("cm command should execute")
        }
    };

    // Create & wait
    let out = run_cm(vec![
        "--json",
        "pod",
        "create",
        "workbench",
        "--name",
        "cli-pod-1",
        "--wait",
    ])
    .await;
    assert!(
        out.status.success(),
        "cm pod create failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let created: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(created["ready"], true);
    assert_eq!(created["pod"], "cli-pod-1");

    // List
    let out = run_cm(vec!["--json", "pod", "list"]).await;
    assert!(out.status.success());
    let pods: Vec<cm_core::PodView> = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(pods.len(), 1);
    assert_eq!(pods[0].pod.id, "cli-pod-1");

    // Stop
    let out = run_cm(vec!["--json", "pod", "stop", "cli-pod-1"]).await;
    assert!(out.status.success());
    assert!(state.db.active_sessions().unwrap().is_empty());

    // Start again
    let out = run_cm(vec!["--json", "pod", "start", "cli-pod-1", "--wait"]).await;
    assert!(
        out.status.success(),
        "cm pod start failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // Stop & delete
    assert!(
        run_cm(vec!["pod", "stop", "cli-pod-1"])
            .await
            .status
            .success()
    );
    let out = run_cm(vec!["--json", "pod", "delete", "cli-pod-1"]).await;
    assert!(
        out.status.success(),
        "cm pod delete failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(state.db.list_pods().unwrap().is_empty());

    handle.abort();
    let _ = std::fs::remove_dir_all(root);
}
