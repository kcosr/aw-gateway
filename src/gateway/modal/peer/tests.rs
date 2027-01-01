//! The offline helper from the CLI suite stands in for the provider. Each test
//! opens its own state directory, so none depends on the process environment.
use super::*;
use std::fs::{self, File};
use std::io::{Read, Seek, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;
use tempfile::TempDir;

struct Fixture {
    dir: TempDir,
    cfg: GatewayConfig,
}

fn saved(_: &Pin) -> Result<()> {
    Ok(())
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let helper = root.join("helper");
        crate::test_support::write_executable_fixture(
            &helper,
            include_bytes!("../../../../tests/modal/helper.py"),
        );
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
        let profile = root.join("profile.toml");
        fs::write(&profile, "").unwrap();
        fs::set_permissions(&profile, fs::Permissions::from_mode(0o600)).unwrap();
        let config = root.join("gateway.toml");
        fs::write(
            &config,
            format!(
                r#"
schema_version = "1"
[modal]
helper = {helper:?}
config_file = {profile:?}
profile = "builder"
environment = "development"
app = "builds"
app_id = "ap-Example"
[targets.farm]
kind = "modal"
mode = "ephemeral"
image = "im-Example"
max_lifetime = "2h"
resources = {{ cpu = 1, memory_mib = 512 }}
modal = {{ workdir = "/work", idle_timeout = "10m", exec_timeout = "1m", max_sandboxes = 1 }}
"#
            ),
        )
        .unwrap();
        let cfg = GatewayConfig::load(&config).unwrap();
        Self { dir, cfg }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn fault(&self, name: &str) {
        fs::write(self.path("fault"), name).unwrap();
    }

    fn store_for(&self, config: &Path) -> Store {
        let uid = crate::paths::UserContext::current().unwrap().uid;
        Store::at(uid, config, &self.path("state")).unwrap()
    }

    fn store(&self) -> Store {
        self.store_for(&self.cfg.source_path)
    }

    /// The same as `pin`, for this state directory.
    fn pin(&self) -> Pin {
        let pin = pin(&self.cfg, "farm", &"ab".repeat(16)).unwrap();
        assert_eq!(pin.scope, self.store().key());
        pin
    }

    async fn create(&self, pin: &mut Pin, cancel: CancellationToken) -> Result<Guest> {
        create_in(self.store(), &self.cfg, &pin.clone(), cancel, |next| {
            *pin = next.clone();
            Ok(())
        })
        .await
    }

    async fn retire(&self, pin: &Pin) -> Result<()> {
        retire_in(&self.store(), &self.cfg, pin).await
    }

    /// How often the helper was authorized to act, or asked to terminate.
    fn count(&self, event: &str) -> usize {
        let log = fs::read_to_string(self.path("events")).unwrap_or_default();
        let event = format!("\"event\": \"{event}\"");
        log.lines().filter(|line| line.contains(&event)).count()
    }

    async fn reached(&self, point: &str) {
        let wait = async {
            while !self.path(point).exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), wait)
            .await
            .unwrap();
    }
}

fn streams(input: &[u8]) -> (Streams, File) {
    let mut stdin = tempfile::tempfile().unwrap();
    stdin.write_all(input).unwrap();
    stdin.rewind().unwrap();
    let stdout = tempfile::tempfile().unwrap();
    let streams = Streams {
        stdin: Some(stdin),
        stdout: Some(stdout.try_clone().unwrap()),
        stderr: Some(tempfile::tempfile().unwrap()),
        ..Streams::default()
    };
    (streams, stdout)
}

async fn run(guest: &Guest, operation: &str, argv: &[&str]) -> Result<i32> {
    let argv = argv.iter().map(ToString::to_string).collect();
    guest.exec(operation, argv, None, streams(b"").0).await
}

#[track_caller]
fn unsettled(result: Result<i32>, started: bool) {
    let error = result.unwrap_err();
    let error = error.downcast_ref::<Unsettled>().unwrap();
    assert_eq!(error.started, started, "{error}");
}

#[tokio::test]
async fn runs_commands_until_retirement_is_confirmed() {
    let f = Fixture::new();
    let mut pin = f.pin();
    let guest = f.create(&mut pin, CancellationToken::new()).await.unwrap();
    let (io, mut output) = streams(b"hello");
    let argv = vec!["echo".into()];
    assert_eq!(guest.exec("one", argv, None, io).await.unwrap(), 0);
    let mut text = String::new();
    output.rewind().unwrap();
    output.read_to_string(&mut text).unwrap();
    assert_eq!(text, "hello");
    assert_eq!(run(&guest, "two", &["exit", "7"]).await.unwrap(), 7);

    // Another Gateway process cannot enter the session while it is in use.
    let store = f.store();
    let id = pin.identity(&store).unwrap();
    assert!(store.try_operation(&id, false).unwrap().is_none());

    f.fault("still-stopping");
    f.retire(&pin).await.unwrap_err();
    f.fault("stop-error");
    f.retire(&pin).await.unwrap_err();
    f.fault("");
    f.retire(&pin).await.unwrap();
    let stops = f.count("terminate");
    f.retire(&pin).await.unwrap();
    assert_eq!(f.count("terminate"), stops);
    unsettled(run(&guest, "three", &["exit", "0"]).await, false);
    assert_eq!(f.count("issued-exec"), 2);
}

#[tokio::test]
async fn an_unfinished_command_is_unknown_and_ends_the_session() {
    for (fault, started) in [
        ("reject-exec-unavailable", true),
        ("stream-error", true),
        ("no-complete", true),
        ("reject-exec-invalid", false),
    ] {
        let f = Fixture::new();
        let mut pin = f.pin();
        let guest = f.create(&mut pin, CancellationToken::new()).await.unwrap();
        f.fault(fault);
        unsettled(run(&guest, "one", &["exit", "7"]).await, started);
        f.fault("");
        if started {
            // Neither the same operation nor a new one may follow it.
            unsettled(run(&guest, "one", &["exit", "0"]).await, false);
            unsettled(run(&guest, "two", &["exit", "0"]).await, false);
        }
        assert_eq!(f.count("issued-exec"), 1, "{fault}");
        drop(guest);
        f.retire(&pin).await.unwrap();
    }
}

#[tokio::test]
async fn refuses_to_lend_a_command_the_service_streams() {
    let f = Fixture::new();
    let mut pin = f.pin();
    let guest = f.create(&mut pin, CancellationToken::new()).await.unwrap();
    for missing in 0..3 {
        let (mut io, _) = streams(b"");
        *[&mut io.stdin, &mut io.stdout, &mut io.stderr][missing] = None;
        unsettled(
            guest.exec("one", vec!["echo".into()], None, io).await,
            false,
        );
    }
    assert_eq!(f.count("exec"), 0);
}

#[tokio::test]
async fn a_session_that_never_started_needs_no_provider() {
    // Admitted only.
    let f = Fixture::new();
    f.fault("stop-error");
    f.retire(&f.pin()).await.unwrap();

    // The journal refused the generation. It may still have been written.
    let pin = f.pin();
    let mut seen = None;
    let refused = create_in(f.store(), &f.cfg, &pin, CancellationToken::new(), |next| {
        seen = Some(next.clone());
        anyhow::bail!("disk full")
    })
    .await;
    assert_eq!(refused.err().unwrap().to_string(), "disk full");
    assert!(!f.path("invoked").exists());
    f.retire(&pin).await.unwrap();
    f.retire(&seen.unwrap()).await.unwrap();

    // Killed between its reservation and the journal.
    let pin = f.pin();
    let store = f.store();
    let session = Session::service(&f.cfg, &store, &pin, CancellationToken::new()).unwrap();
    let lock = store.try_operation(&session.id, true).unwrap().unwrap();
    let selected = select_resources(session.target().unwrap(), &BTreeMap::new()).unwrap();
    session.reserve(&lock, None, &selected).await.unwrap();
    drop(lock);
    f.retire(&pin).await.unwrap();

    // Cancelled after the generation was saved, and before the provider call.
    let cancel = CancellationToken::new();
    let mut pin = f.pin();
    let result = create_in(f.store(), &f.cfg, &pin.clone(), cancel.clone(), |next| {
        pin = next.clone();
        cancel.cancel();
        Ok(())
    })
    .await;
    assert!(result.is_err());
    f.retire(&pin).await.unwrap();

    assert_eq!(f.count("issued-create"), 0);
    assert_eq!(f.count("terminate") + f.count("recover"), 0);
    // None of them kept the only place.
    f.fault("");
    f.create(&mut f.pin(), CancellationToken::new())
        .await
        .unwrap();
}

#[tokio::test]
async fn cancelling_a_create_waits_for_its_sandbox_and_stops_it() {
    let f = Fixture::new();
    let mut pin = f.pin();
    let cancel = CancellationToken::new();
    f.fault("before-create-id");
    let (result, ()) = tokio::join!(f.create(&mut pin, cancel.clone()), async {
        f.reached("before-create-id").await;
        f.fault("");
        cancel.cancel();
        tokio::time::sleep(Duration::from_millis(200)).await;
        fs::write(f.path("release"), "").unwrap();
    });
    assert!(result.is_err());
    // The cancelled create reported its ID, so nothing had to search for it.
    assert_eq!((f.count("recover"), f.count("terminate")), (0, 1));
    f.retire(&pin).await.unwrap();
    assert_eq!(f.count("terminate"), 1);
}

/// The Modal record already says that a create is under way at this point.
#[tokio::test]
async fn cancelling_before_authorization_is_certain_to_create_nothing() {
    let f = Fixture::new();
    let store = f.store();
    let cancel = CancellationToken::new();
    let session = Session::service(&f.cfg, &store, &f.pin(), cancel.clone()).unwrap();
    let target = session.target().unwrap();
    let plan = select_resources(target, &BTreeMap::new())
        .unwrap()
        .resources;
    let result = session
        .bridge(&"c".repeat(32))
        .create(target, &plan, Duration::from_secs(60), |_| {
            cancel.cancel();
            Ok(())
        })
        .await;
    let error = result.err().unwrap();
    assert_eq!(session.never_created(&error), Some("not_started"));
    assert_eq!((f.count("create"), f.count("issued-create")), (1, 0));
}

#[tokio::test]
async fn a_sandbox_that_cannot_be_found_is_never_assumed_gone() {
    let f = Fixture::new();
    let mut pin = f.pin();
    f.fault("before-create-id");
    tokio::select! {
        _ = f.create(&mut pin, CancellationToken::new()) => unreachable!("the helper is paused"),
        () = f.reached("before-create-id") => {}
    }
    f.fault("invisible");
    for _ in 0..2 {
        f.retire(&pin).await.unwrap_err();
    }

    // Another root config path selects an empty state directory.
    let moved = f.store_for(&f.path("moved.toml"));
    retire_in(&moved, &f.cfg, &pin).await.unwrap_err();
    // So does a state directory that was lost.
    f.fault("");
    fs::rename(f.path("state"), f.path("lost")).unwrap();
    f.retire(&pin).await.unwrap_err();
    assert_eq!(f.count("terminate"), 0);

    fs::rename(f.path("lost"), f.path("state")).unwrap();
    f.retire(&pin).await.unwrap();
    assert_eq!((f.count("issued-create"), f.count("terminate")), (1, 1));
}

#[tokio::test]
async fn a_pin_starts_one_sandbox_and_its_journal_entry_is_exact() {
    let f = Fixture::new();
    let first = f.pin();
    assert_ne!(first.session, f.pin().session);
    let mut pin = first.clone();
    let guest = f.create(&mut pin, CancellationToken::new()).await.unwrap();
    drop(guest);
    for used in [&first, &pin] {
        let again = create_in(f.store(), &f.cfg, used, CancellationToken::new(), saved).await;
        assert!(again.is_err());
    }
    assert_eq!(f.count("issued-create"), 1);
    // The first pin says that nothing started, but its session has a sandbox.
    f.retire(&first).await.unwrap_err();

    let value = serde_json::to_value(&pin).unwrap();
    let back: Pin = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(serde_json::to_value(back).unwrap(), value);
    let mut partial = value.clone();
    partial.as_object_mut().unwrap().remove("generation");
    assert!(serde_json::from_value::<Pin>(partial).is_err());
    f.retire(&pin).await.unwrap();
}
