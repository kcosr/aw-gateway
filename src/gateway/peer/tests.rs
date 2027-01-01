use super::*;
use std::path::Path;
use tempfile::tempdir;

fn sample(id: &str) -> Record {
    Record {
        caller: "ci".into(),
        session_id: id.into(),
        profile: "build".into(),
        target: "builder".into(),
        instance: "ab".repeat(16),
        pin: Pin::Podman(Box::default()),
        state: Phase::Starting,
        operations: Vec::new(),
        expires_at: now() + 60,
        idle_until: 0,
        closed_at: None,
        reason: None,
    }
}

#[test]
fn a_receipt_cannot_be_reused_after_compaction_or_restart() {
    let root = tempdir().unwrap();
    let (mut store, _) = Store::open(root.path()).unwrap();
    assert!(Store::open(root.path()).is_err());
    let mut record = sample("one");
    assert!(store.reserve(&record).unwrap());
    assert!(!store.reserve(&record).unwrap());
    record.state = Phase::Terminated;
    record.closed_at = Some(now());
    store.save(&record).unwrap();
    drop(store);
    let (mut store, records) = Store::open(root.path()).unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].state, Phase::Terminated);
    store.expire(&record).unwrap();
    assert!(!store.reserve(&record).unwrap());
    drop(store);
    let (mut store, records) = Store::open(root.path()).unwrap();
    assert!(records.is_empty());
    assert!(!store.reserve(&record).unwrap());
    record.caller = "other".into();
    assert!(store.reserve(&record).unwrap());
}

#[test]
fn corrupted_or_relocated_journal_is_never_treated_as_empty() {
    let root = tempdir().unwrap();
    let (mut journal, _) = Store::open(root.path()).unwrap();
    assert!(journal.reserve(&sample("session")).unwrap());
    drop(journal);
    let dir = root.path().join("peer-sessions");
    let record = dir.join(store::key("ci", "session"));
    let moved = dir.join(store::key("ci", "another"));
    std::fs::rename(record, &moved).unwrap();
    assert!(Store::open(root.path()).is_err());
    std::fs::write(moved, b"").unwrap();
    assert!(Store::open(root.path()).is_err());
}

#[test]
fn restart_distinguishes_confirmed_completion_from_interrupted_work() {
    let mut s = Session::new(sample("record"));
    s.record.operations.push(Operation {
        operation_id: "command".into(),
        kind: "command".into(),
        started_at: now(),
        status: Status::Exited,
        exit_code: Some(9),
        ack: None,
    });
    s.record.operations.push(Operation {
        operation_id: "copy".into(),
        kind: "download".into(),
        started_at: now(),
        status: Status::Running,
        exit_code: None,
        ack: None,
    });
    s.record.state = Phase::Busy;
    s.recover();
    let view = s.record.view();
    assert_eq!(view["operations"][0]["exit_code"], 9);
    assert_eq!(view["operations"][1]["status"], "unknown");
    assert_eq!(view["artifacts"], "discarded_by_restart");
    assert_eq!(view["cleanup_pending"], true);
    assert!(s.cancel.is_cancelled());
    assert!(!view.to_string().contains("builder"));
}

// This loopback fixture uses a private state root and a real Podman driver.
// The controller can be killed independently of the process running a test.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "private loopback controller for the real container suite"]
async fn serve() -> Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_writer(std::io::stderr)
        .try_init();
    let path = std::env::var("PEER_CONFIG")?;
    let mut raw = std::fs::read_to_string(&path)?.parse::<toml::Table>()?;
    let settings: Settings = raw
        .remove("http")
        .context("missing test listener")?
        .try_into()?;
    let mut cfg: GatewayConfig = toml::Value::Table(raw).try_into()?;
    cfg.source_path = Path::new(&path).to_path_buf();
    cfg.validate()?;
    ensure!(
        settings.listen.ip().is_loopback() && settings.tls.is_none(),
        "loopback only"
    );
    let address = settings.listen;
    let owner = Owner::open(cfg, settings, &UserContext::current()?.state_dir())?;
    let listener = tokio::net::TcpListener::bind(address).await?;
    let stop = CancellationToken::new();
    let addr = listener.local_addr()?.to_string();
    let file = PathBuf::from(std::env::var("PEER_ADDR_FILE")?);
    std::fs::write(file.with_extension("tmp"), addr)?;
    std::fs::rename(file.with_extension("tmp"), file)?;
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let signal = stop.clone();
    tokio::spawn(async move {
        term.recv().await;
        signal.cancel();
    });
    serve_listener(owner, listener, stop).await
}

fn busy(id: &str) -> Session {
    let mut s = Session::new(sample(id));
    s.record.state = Phase::Busy;
    s.working = true;
    s.record.operations.push(Operation {
        operation_id: "op".into(),
        kind: "upload".into(),
        started_at: now(),
        status: Status::Running,
        exit_code: None,
        ack: None,
    });
    s
}

#[test]
fn server_limits_distinguish_pending_cancellation_from_launcher_loss() {
    let root = tempdir().unwrap();
    let (mut store, _) = Store::open(root.path()).unwrap();
    for (reason, error, status) in [
        ("command_timeout", Limit::Timeout.into(), Status::Running),
        ("output_limit", Limit::Output.into(), Status::Running),
        (
            "operation_failed",
            anyhow::anyhow!("lost launcher"),
            Status::Unknown,
        ),
    ] {
        let mut s = busy(reason);
        assert!(store.reserve(&s.record).unwrap());
        s.finish(&store, Duration::from_secs(5), Err(error));
        assert!(s.cancel.is_cancelled());
        assert_eq!(s.record.state, Phase::Closing);
        assert_eq!(s.record.reason.as_deref(), Some(reason));
        assert_eq!(s.record.operations[0].status, status);
    }
}

#[test]
fn result_save_failure_never_acknowledges_an_upload() {
    let root = tempdir().unwrap();
    let (mut store, _) = Store::open(root.path()).unwrap();
    let mut s = busy("lost");
    assert!(store.reserve(&s.record).unwrap());
    let path = root
        .path()
        .join("peer-sessions")
        .join(store::key("ci", "lost"));
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    s.finish(
        &store,
        Duration::from_secs(5),
        Ok(Outcome {
            code: 0,
            ack: Some("fa".repeat(32)),
        }),
    );
    let view = s.record.view();
    assert_eq!(view["reason"], "storage");
    assert_eq!(view["cleanup_pending"], true);
    assert_eq!(view["operations"][0]["status"], "unknown");
    assert!(view["operations"][0].get("ack").is_none());
    assert!(view["operations"][0]["exit_code"].is_null());
}

fn unified_listener(root: &Path) -> Arc<Owner> {
    let runtime = root.join("runtime");
    let user = UserContext::current().unwrap();
    let row = |name: &str| {
        json!({
            "Names": [name], "Image": format!("ubuntu/{name}"), "State": "running",
            "Labels": {
                "io.aw-gateway.gateway":"true", "io.aw-gateway.user":user.user,
                "io.aw-gateway.uid":user.uid.to_string(), "io.aw-gateway.target":name,
                "io.aw-gateway.container_id":name
            }
        })
    };
    let rows = json!([row("shared"), row("private")]);
    crate::test_support::write_executable_fixture(
        &runtime,
        format!("#!/bin/sh\n[ \"$1\" = ps ] || exit 2\ncat <<'JSON'\n{rows}\nJSON\n"),
    );
    let path = root.join("gateway.toml");
    let digest = |s: &str| {
        use sha2::{Digest, Sha256};
        format!("{:x}", Sha256::digest(s.as_bytes()))
    };
    std::fs::write(
        &path,
        format!(
            r#"
schema_version = "1"
default_target = "private"
[runtime]
type = "podman"
program = {runtime:?}
[targets.private]
image = "ubuntu/private"
mode = "fixed"
name = "private"
[targets.shared]
image = "ubuntu/shared"
mode = "fixed"
name = "shared"
[launches.public]
target = "shared"
command = ["show"]
[launches.secret]
target = "private"
command = ["hide"]
[http]
listen = "127.0.0.1:0"
max_sessions = 1
max_lifetime = "1h"
idle_timeout = "30m"
command_timeout = "1h"
[http.callers.viewer]
token_hashes = ["{}"]
max_sessions = 1
workspace_actions = ["targets","launches","launch-show","status"]
workspace_targets = ["shared"]
[http.callers.sibling]
token_hashes = ["{}"]
max_sessions = 1
workspace_actions = ["targets"]
workspace_targets = ["private"]
"#,
            digest("viewer-key"),
            digest("second-key")
        ),
    )
    .unwrap();
    let cfg = GatewayConfig::load(&path).unwrap();
    let server = settings(&cfg).unwrap().unwrap();
    Owner::open(cfg, server, root).unwrap()
}

#[tokio::test]
async fn workspace_actions_and_discovery_share_one_per_caller_policy() {
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use tower::ServiceExt;
    let dir = tempdir().unwrap();
    let app = web::routes(unified_listener(dir.path())).unwrap();
    let request = |method: &str, path: &str, keys: &[&str]| {
        let mut req = Request::builder().method(method).uri(path);
        for key in keys {
            req = req.header("Authorization", format!("Bearer {key}"));
        }
        let response = app.clone().oneshot(req.body(Body::empty()).unwrap());
        async move {
            let response = response.await.unwrap();
            let status = response.status().as_u16();
            let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
            let body = String::from_utf8(bytes.to_vec()).unwrap();
            (status, body)
        }
    };
    let view = &["viewer-key"];
    let targets = "/api/v2/workspaces/targets";
    for keys in [&[][..], &["unknown"], &["viewer-key", "viewer-key"]] {
        assert_eq!(request("GET", targets, keys).await.0, 401);
    }
    for path in [targets, "/api/v2/workspaces/launches", "/api/v2/profiles"] {
        let (status, body) = request("GET", path, view).await;
        assert_eq!(status, 200, "{body}");
        assert!(body.contains("shared") || body.contains("public"), "{body}");
        assert!(
            !body.contains("private") && !body.contains("secret"),
            "{body}"
        );
    }
    let (_, listed) = request("GET", targets, view).await;
    let targets_json: Value = serde_json::from_str(&listed).unwrap();
    assert_eq!(targets_json["data"][0]["target"], "shared");
    assert_eq!(targets_json["data"][0]["default"], true);
    let (code, inventory) = request("GET", "/api/v2/workspaces/status/all", view).await;
    assert_eq!(code, 200, "{inventory}");
    assert!(!inventory.contains("private"), "{inventory}");
    let entries: Value = serde_json::from_str(&inventory).unwrap();
    assert_eq!(entries["data"].as_array().unwrap().len(), 1);
    assert_eq!(entries["data"][0]["target"], "shared");
    let (_, other) = request("GET", targets, &["second-key"]).await;
    assert!(other.contains("private") && !other.contains("shared"));
    assert_eq!(
        request("GET", "/api/v2/workspaces/launches/secret", view)
            .await
            .0,
        404
    );
    assert_eq!(
        request("GET", "/api/v2/workspaces/status?target=private", view)
            .await
            .0,
        403
    );
    assert_eq!(request("POST", "/api/v2/workspaces/run", view).await.0, 403);
    assert_eq!(request("GET", "/api/v1/targets", view).await.0, 404);
}

#[test]
fn session_pages_resume_after_the_last_visible_id_even_if_it_closed() {
    let root = tempdir().unwrap();
    let mut owner = unified_listener(root.path());
    let listener = Arc::get_mut(&mut owner).unwrap();
    listener
        .settings
        .callers
        .get_mut("viewer")
        .unwrap()
        .profiles
        .push("build".into());
    let mut registry = listener.registry.lock().unwrap();
    for i in 0..=SESSION_PAGE {
        let sid = format!("job-{i:04}");
        let mut record = sample(&sid);
        record.caller = "viewer".into();
        registry
            .sessions
            .insert(store::key("viewer", &sid), Session::new(record));
    }
    drop(registry);
    let first = owner.inventory("viewer", Some("build"), "");
    let after = first["next"].as_str().unwrap();
    assert_eq!(first["sessions"].as_array().unwrap().len(), SESSION_PAGE);
    assert_eq!(first["sessions"][SESSION_PAGE - 1]["session_id"], after);
    owner
        .registry
        .lock()
        .unwrap()
        .sessions
        .get_mut(&store::key("viewer", after))
        .unwrap()
        .record
        .state = Phase::Terminated;
    let second = owner.inventory("viewer", Some("build"), after);
    assert_eq!(second["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(
        second["sessions"][0]["session_id"],
        format!("job-{SESSION_PAGE:04}")
    );
    assert!(second["next"].is_null());
    assert!(owner.inventory("viewer", None, "")["next"].is_null());
}
