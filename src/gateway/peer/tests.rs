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
    owner.sweep(false);
    let listener = tokio::net::TcpListener::bind(address).await?;
    let stop = CancellationToken::new();
    let worker = tokio::spawn(owner.clone().supervise(stop.clone()));
    let addr = listener.local_addr()?.to_string();
    let file = PathBuf::from(std::env::var("PEER_ADDR_FILE")?);
    std::fs::write(file.with_extension("tmp"), addr)?;
    std::fs::rename(file.with_extension("tmp"), file)?;
    axum::serve(listener, web::routes(owner))
        .with_graceful_shutdown(async {
            let mut term =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).unwrap();
            term.recv().await;
        })
        .await?;
    stop.cancel();
    tokio::time::timeout(Duration::from_secs(20), worker).await??;
    Ok(())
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
