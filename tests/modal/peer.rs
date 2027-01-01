//! Peer sessions on Modal, from the real client through the real listener to the
//! offline helper. The provider may fail or hide a sandbox. A slot is free only
//! once the provider has confirmed that the session's sandbox is gone.
use super::*;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicU32, Ordering};

const ALICE: &str = "credential-canary-alice";
const BOB: &str = "credential-canary-bob";
const OPEN: &str = r#"{"profile":"checks","backend":"modal"}"#;

/// Poll until the value appears. Cleanup retries after five seconds.
#[track_caller]
fn until<T>(what: &str, mut ready: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(value) = ready() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A free port below the ephemeral range, so that no outgoing connection can
/// take it while the server restarts.
fn free_port() -> u16 {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    (0..12_000)
        .map(|_| {
            let offset = std::process::id().wrapping_mul(37) + NEXT.fetch_add(1, Ordering::Relaxed);
            20_000 + (offset % 12_000) as u16
        })
        .find(|port| TcpListener::bind(("127.0.0.1", *port)).is_ok())
        .expect("no free port")
}

/// One listener, its offline provider and two callers with one session each.
struct Farm {
    f: Fixture,
    port: u16,
    server: Option<Pending>,
}

impl Farm {
    fn new() -> Self {
        Self::with(|_| {})
    }

    /// Adjust the server configuration before the listener first starts.
    fn with(adjust: impl FnOnce(&Fixture)) -> Self {
        let f = Fixture::new();
        let port = free_port();
        let hash = |key: &str| format!("{:x}", Sha256::digest(key));
        let config = fs::read_to_string(f.path("gateway.toml")).unwrap();
        fs::write(
            f.path("gateway.toml"),
            format!(
                r#"{config}
[launches.check]
target = "builder"
command = ["/opt/check", "{{var.suite}}"]
cwd = "/work/src"
vars.suite = {{ type = "enum", values = ["smoke", "fail"], default = "smoke" }}
[http]
listen = "127.0.0.1:{port}"
max_sessions = 2
max_lifetime = "1h"
idle_timeout = "5m"
command_timeout = "2m"
[http.callers.alice]
token_hashes = ["{}"]
profiles = ["checks"]
max_sessions = 1
[http.callers.bob]
token_hashes = ["{}"]
profiles = ["checks"]
max_sessions = 1
[http.profiles.checks]
backend = "modal"
target = "builder"
launches = ["check"]
capabilities = ["upload", "download", "run"]
"#,
                hash(ALICE),
                hash(BOB)
            ),
        )
        .unwrap();
        fs::create_dir(f.path("files")).unwrap();
        let key = f.path("alice.key");
        fs::write(&key, ALICE).unwrap();
        fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
        // `plain` is the same destination without the backend.
        let target = |name: &str, backend: &str| {
            format!(
                r#"[targets.{name}]
kind = "peer"
endpoint = "http://127.0.0.1:{port}"
profile = "checks"
token_file = {key:?}
trust = "system"
{backend}
"#
            )
        };
        fs::write(
            f.path("client.toml"),
            format!(
                "schema_version = \"1\"\nlogging.console = false\nlogging.directory = {:?}\n{}{}",
                f.path("client-logs"),
                target("farm", "backend = \"modal\""),
                target("plain", ""),
            ),
        )
        .unwrap();
        adjust(&f);
        let mut farm = Self {
            f,
            port,
            server: None,
        };
        farm.serve("gateway.toml");
        farm
    }

    #[track_caller]
    fn serve(&mut self, config: &str) {
        let log = fs::File::options()
            .create(true)
            .append(true)
            .open(self.f.path("server.log"))
            .unwrap();
        let mut server = Pending(
            self.f
                .command(&["http"])
                .env("AW_GATEWAY_CONFIG", self.f.path(config))
                .stdin(Stdio::null())
                .stdout(log.try_clone().unwrap())
                .stderr(log)
                .spawn()
                .unwrap(),
        );
        until("the listener", || {
            let exited = server.0.try_wait().unwrap();
            assert_eq!(exited, None, "{}", self.log());
            TcpStream::connect(("127.0.0.1", self.port)).ok()
        });
        self.server = Some(server);
    }

    fn log(&self) -> String {
        fs::read_to_string(self.f.path("server.log")).unwrap()
    }

    /// SIGKILL, so that nothing is saved or cleaned up on the way out.
    fn kill(&mut self) {
        drop(self.server.take());
    }

    fn terminate(&self) {
        let pid = self.server.as_ref().unwrap().0.id() as libc::pid_t;
        // SAFETY: Only signal our own unreaped listener.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    }

    fn client(&self, args: &[&str]) -> Command {
        let mut cmd = self.f.command(args);
        cmd.current_dir(self.f.path("files"))
            .env("AW_GATEWAY_CONFIG", self.f.path("client.toml"))
            .env("AW_GATEWAY_STATE_HOME", self.f.path("client-state"))
            .env("AW_GATEWAY_CONFIG_HOME", self.f.path("client-cfg"))
            .env("AW_GATEWAY_TEST_HOME", self.f.path("client-home"));
        cmd
    }

    #[track_caller]
    fn cli(&self, args: &[&str]) -> Assert {
        self.f.check(self.client(args), vec![])
    }

    /// One raw request. `body` may be shorter than `length`, like a lost client.
    fn send(&self, key: &str, line: &str, extra: &str, length: usize, body: &[u8]) -> TcpStream {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        write!(
            stream,
            "{line} HTTP/1.1\r\nHost: farm\r\nConnection: close\r\n\
             Authorization: Bearer {key}\r\nContent-Length: {length}\r\n{extra}\r\n"
        )
        .unwrap();
        stream.write_all(body).unwrap();
        stream
    }

    #[track_caller]
    fn http(&self, key: &str, line: &str, extra: &str, body: &str) -> (u16, Value) {
        let mut reply = Vec::new();
        self.send(key, line, extra, body.len(), body.as_bytes())
            .read_to_end(&mut reply)
            .unwrap();
        self.f.check_helper();
        assert_private(&reply);
        let reply = String::from_utf8(reply).unwrap();
        let (head, body) = reply.split_once("\r\n\r\n").unwrap();
        let status = head.split(' ').nth(1).unwrap().parse().unwrap();
        (status, serde_json::from_str(body).unwrap())
    }

    #[track_caller]
    fn open(&self, key: &str, sid: &str) -> (u16, Value) {
        let line = format!("PUT /api/v2/sessions/{sid}");
        self.http(key, &line, "", OPEN)
    }

    #[track_caller]
    fn view(&self, key: &str, sid: &str) -> Value {
        let (status, view) = self.http(key, &format!("GET /api/v2/sessions/{sid}"), "", "");
        assert_eq!(status, 200, "{view}");
        view
    }

    #[track_caller]
    fn settled(&self, key: &str, sid: &str, state: &str) -> Value {
        until(&format!("{sid} to be {state}"), || {
            let view = self.view(key, sid);
            (view["state"] == state).then_some(view)
        })
    }

    /// Open a session and wait until it takes work.
    #[track_caller]
    fn ready(&self, key: &str, sid: &str) -> Value {
        let (status, view) = self.open(key, sid);
        assert_eq!((status, &view["backend"]), (202, &json!("modal")), "{view}");
        self.settled(key, sid, "ready")
    }

    #[track_caller]
    fn submit(&self, key: &str, sid: &str, view: &Value, op: &str) -> u16 {
        let body = json!({"instance":view["instance"], "revision":view["revision"],
            "operation_id":op, "argv":["echo"]});
        let line = format!("POST /api/v2/sessions/{sid}/commands");
        self.http(key, &line, "", &body.to_string()).0
    }

    #[track_caller]
    fn discard(&self, key: &str, sid: &str, view: &Value) -> u16 {
        let extra = format!("If-Match: {}\r\n", view["instance"]);
        let line = format!("DELETE /api/v2/sessions/{sid}");
        self.http(key, &line, &extra, "").0
    }

    #[track_caller]
    fn cancel(&self, sid: &str, view: &Value, op: &str) -> u16 {
        let extra = format!("If-Match: {}\r\n", view["instance"]);
        let line = format!("POST /api/v2/sessions/{sid}/operations/{op}/cancel");
        self.http(ALICE, &line, &extra, "").0
    }

    /// Alice's session once this many operations are over, still taking work.
    #[track_caller]
    fn usable_after(&self, sid: &str, operations: usize) -> Value {
        let view = until("the operation to finish", || {
            let view = self.view(ALICE, sid);
            (view["revision"] == operations && view["state"] != "busy").then_some(view)
        });
        assert_eq!(view["state"], "ready", "{view}");
        view
    }

    /// The workspace of the latest sandbox.
    fn workspace(&self) -> PathBuf {
        let create = self.f.events("create").pop().unwrap();
        let sandbox = format!("sb-{}", create["generation"].as_str().unwrap());
        self.f.path(&sandbox).join("root/work/src")
    }

    /// Wait for the helper to stop at a fault point, then clear the fault for
    /// every later helper. This one stays there until its channel closes.
    #[track_caller]
    fn reach(&self, point: &str) {
        until(point, || {
            self.f.check_helper();
            self.f.path(point).exists().then_some(())
        });
        fs::remove_file(self.f.path(point)).unwrap();
        self.f.fault("");
    }

    fn reachable(&self, yes: bool) {
        let marker = self.f.path("unavailable");
        if yes {
            fs::remove_file(marker).unwrap();
        } else {
            fs::write(marker, "").unwrap();
        }
    }

    /// Sandboxes that still cost money, whatever the gateway believes.
    fn live(&self) -> usize {
        fs::read_dir(self.f.path(""))
            .unwrap()
            .map(|entry| entry.unwrap())
            .filter(|entry| entry.file_name().to_string_lossy().starts_with("sb-"))
            .filter(|entry| !entry.path().join("terminal").exists())
            .count()
    }

    /// Alice's session holds her only slot across several cleanup attempts.
    #[track_caller]
    fn assert_held(&self, sid: &str) {
        for _ in 0..4 {
            let view = self.view(ALICE, sid);
            assert_eq!(view["state"], "closing", "{view}");
            assert_eq!(view["cleanup_pending"], true);
            assert_eq!(self.open(ALICE, "other").0, 429);
            std::thread::sleep(Duration::from_millis(300));
        }
    }

    /// The session is over, everything it created is gone and its slot is free.
    #[track_caller]
    fn assert_ended(&self, sid: &str, reason: &str) -> Value {
        let view = self.settled(ALICE, sid, "terminated");
        assert_eq!(self.live(), 0, "ended with a live sandbox: {view}");
        assert_eq!(view["reason"], reason, "{view}");
        assert_eq!(view["cleanup_pending"], false);
        assert!(self.f.events("terminate-in-use").is_empty(), "{view}");
        let created = self.f.events("create").len();
        // A spent ID reports its receipt and never opens a new sandbox.
        assert_eq!(self.open(ALICE, sid), (200, view.clone()));
        assert_eq!(self.f.events("create").len(), created);
        self.ready(ALICE, &format!("after-{sid}"));
        assert_private(self.log().as_bytes());
        view
    }
}

#[track_caller]
fn assert_operation(view: &Value, status: &str, code: Option<i32>) {
    let op = view["operations"].as_array().unwrap().last().unwrap();
    assert_eq!(op["status"], status, "{view}");
    assert_eq!(op["exit_code"], json!(code), "{view}");
}

/// The start of a raw transfer, from a client that can vanish at any point.
fn transfer(view: &Value, name: &str) -> Vec<u8> {
    let start = json!({"instance":view["instance"], "revision":view["revision"],
        "operation_id":"transfer", "path":format!("/work/src/{name}"), "basename":name,
        "compress":false, "filtered":false})
    .to_string();
    [&(start.len() as u32).to_be_bytes(), start.as_bytes()].concat()
}

#[test]
fn list_sessions_is_caller_scoped_and_never_starts_a_guest() {
    let farm = Farm::new();
    let list = || parse(farm.cli(&["status", "farm", "--all", "--json"]).success());
    assert_eq!(list()["sessions"], json!([]));
    let view = farm.ready(ALICE, "one");
    let bob = farm.ready(BOB, "two");
    let visible = list();
    let items = visible["sessions"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["session_id"], "one");
    assert_eq!(items[0]["backend"], "modal");
    assert_eq!(items[0]["deadline"], view["deadline"]);
    assert_eq!(
        farm.http(BOB, "GET /api/v2/sessions", "", "").1["sessions"][0]["session_id"],
        "two"
    );
    assert_eq!(
        farm.http(ALICE, "GET /api/v2/workspaces/targets", "", "").0,
        403
    );
    assert_eq!(
        farm.http(ALICE, "GET /api/v2/sessions?profile=hidden", "", "")
            .0,
        403
    );
    assert_eq!(
        farm.http(ALICE, "GET /api/v2/sessions?after=one", "", "").1["sessions"],
        json!([])
    );
    farm.cli(&["status", "farm", "--all", "--session-id", "one"])
        .failure();
    farm.discard(ALICE, "one", &view);
    farm.settled(ALICE, "one", "terminated");
    assert_eq!(list()["sessions"], json!([]));
    farm.discard(BOB, "two", &bob);
    farm.settled(BOB, "two", "terminated");
}

#[test]
fn a_client_builds_and_collects_reports() {
    let farm = Farm::new();
    let (status, offer) = farm.http(ALICE, "GET /api/v2/profiles", "", "");
    assert_eq!(status, 200);
    let profile = &offer["profiles"]["checks"];
    assert_eq!(profile["backend"], "modal");
    // Each limit is the shorter of the listener's and the target's.
    assert_eq!(profile["command_timeout_seconds"], 60);
    assert_eq!(profile["idle_timeout_seconds"], 300);
    assert_eq!(profile["max_lifetime_seconds"], 3600);

    let source = (0..=255u8).collect::<Vec<_>>().repeat(2048);
    let inputs = farm.f.path("files/inputs");
    fs::create_dir(&inputs).unwrap();
    fs::write(inputs.join("source"), &source).unwrap();
    fs::write(inputs.join("notes"), "left out").unwrap();

    let up = parse(
        farm.cli(&["up", "farm", "--session-id", "job", "--json"])
            .success(),
    );
    assert_eq!(up["state"], "ready");
    assert_eq!(up["backend"], "modal");
    let copy = ["cp", "--session-id", "job"];
    let build = ["launch", "check", "--peer", "farm", "--session-id", "job"];
    farm.cli(
        &[
            &copy[..],
            &["--compress", "inputs", "farm:/work/src/inputs"],
        ]
        .concat(),
    )
    .success();
    let result = farm.cli(&build).success().stdout("checking smoke\n");
    assert!(result.get_output().stderr.ends_with(b"1 warning\n"));
    // A failed build still has a report, and the session stays usable.
    farm.cli(&[&build[..], &["--var", "suite=fail"]].concat())
        .code(3)
        .stdout("checking fail\n");
    farm.cli(&[&copy[..], &["--compress", "farm:/work/src/out", "reports"]].concat())
        .success();
    let report = fs::read(farm.f.path("files/reports/report")).unwrap();
    assert!(report == [b"fail:", &source[..]].concat());
    farm.cli(
        &[
            &copy[..],
            &["--exclude", "notes", "farm:/work/src/inputs", "again"],
        ]
        .concat(),
    )
    .success();
    assert!(fs::read(farm.f.path("files/again/source")).unwrap() == source);
    assert!(!farm.f.path("files/again/notes").exists());

    let view = farm.view(ALICE, "job");
    assert_eq!(view["operations"].as_array().unwrap().len(), 5);
    let executed = farm.f.events("exec");
    assert_eq!(executed.len(), 5);
    assert!(executed.iter().all(|e| e["body"]["env"] == json!({})));
    assert_eq!(executed[1]["body"]["argv"], json!(["/opt/check", "smoke"]));
    assert_eq!(executed[1]["body"]["cwd"], "/work/src");
    assert_eq!(
        farm.f.events("create")[0]["body"],
        json!({
            "app":"builds", "app_id":"ap-Example", "image":"im-Example",
            "resources":{"cpu_milli":250,"cpu_limit_milli":null,"memory_mib":512,"memory_limit_mib":null},
            "workdir":"/work/src", "timeout":7200, "idle_timeout":600, "block_network":true,
        })
    );
    farm.cli(&["stop", "farm", "--session-id", "job"]).success();
    let ended = farm.assert_ended("job", "stopped");
    assert_operation(&ended, "exited", Some(0));
    assert_eq!(farm.f.events("terminate").len(), 1);
}

#[test]
fn raw_commands_run_in_the_workdir_with_closed_input() {
    let farm = Farm::new();
    farm.ready(ALICE, "job");
    let run = ["run", "farm", "--session-id", "job"];
    let result = farm
        .cli(&[&run[..], &["--", "duplex", "one space", "$HOME"]].concat())
        .success()
        .stdout("");
    let noise = b"\xff\x00\x80".repeat(100000);
    assert!(result.get_output().stderr.ends_with(&noise));
    // Only Podman reserves a code for itself. Every guest exit counts here.
    for code in [7, 125] {
        farm.cli(&[&run[..], &["--", "exit", &code.to_string()]].concat())
            .code(code);
        assert_operation(&farm.settled(ALICE, "job", "ready"), "exited", Some(code));
    }
    farm.cli(&[&run[..], &["--cwd", "/work/src/sub", "--", "echo"]].concat())
        .success();
    farm.cli(&[&run[..], &["--cwd", "/work", "--", "echo"]].concat())
        .failure();
    let executed = farm.f.events("exec");
    assert_eq!(executed.len(), 4);
    assert_eq!(
        executed[0]["body"]["argv"],
        json!(["duplex", "one space", "$HOME"])
    );
    assert_eq!(executed[0]["body"]["cwd"], "/work/src");
    assert_eq!(executed[3]["body"]["cwd"], "/work/src/sub");
}

#[test]
fn both_sides_must_choose_modal_before_anything_is_sent() {
    let farm = Farm::new();
    farm.cli(&["up", "plain", "--session-id", "job"]).failure();
    for body in [
        r#"{"profile":"checks"}"#,
        r#"{"profile":"checks","backend":"podman"}"#,
        r#"{"profile":"checks","backend":"other"}"#,
        r#"{"profile":"checks","backend":"modal","resources":{"cpu":64}}"#,
    ] {
        let (status, _) = farm.http(ALICE, "PUT /api/v2/sessions/job", "", body);
        assert!((400..500).contains(&status), "{status} for {body}");
    }
    assert_eq!(farm.http(ALICE, "GET /api/v2/sessions/job", "", "").0, 404);
    assert!(!farm.f.path("invoked").exists());

    farm.ready(ALICE, "job");
    farm.cli(&["run", "plain", "--session-id", "job", "--", "echo"])
        .failure();
    fs::write(farm.f.path("files/input"), "private").unwrap();
    farm.cli(&[
        "cp",
        "--session-id",
        "job",
        "input",
        "plain:/work/src/input",
    ])
    .failure();
    assert!(farm.f.events("exec").is_empty());
    let (status, _) = farm.http(
        ALICE,
        "PUT /api/v2/sessions/job",
        "",
        r#"{"profile":"checks"}"#,
    );
    assert!((400..500).contains(&status), "{status}");
}

#[test]
fn a_profile_offers_only_a_fixed_offline_modal_target() {
    let farm = Farm::new();
    let valid = fs::read_to_string(farm.f.path("gateway.toml")).unwrap();
    farm.f.invoke(&["config", "validate"]).success();
    for (from, to) in [
        ("backend = \"modal\"\n", ""),
        (
            "image = \"im-Example\"",
            "image = \"im-Example\"\nnetwork_enabled = true",
        ),
        (
            "[targets.builder.resources]\ncpu = 0.25",
            r#"[targets.builder.vars]
cpu = { type = "enum", values = ["1", "2"], required = true }
[targets.builder.resources]
cpu = "{var.cpu}"
cpu_limit = "{var.cpu}""#,
        ),
        ("cwd = \"/work/src\"", "cwd = \"/work\""),
        (
            "cwd = \"/work/src\"",
            "cwd = \"/work/src\"\nenv = { MODE = \"x\" }",
        ),
    ] {
        let changed = valid.replacen(from, to, 1);
        assert_ne!(changed, valid, "{from}");
        fs::write(farm.f.path("gateway.toml"), changed).unwrap();
        // Refused by the profile, not for a mistake in this test's own edit.
        farm.f
            .invoke(&["config", "validate"])
            .failure()
            .stderr(predicates::str::contains("http.profiles.checks"));
    }
}

#[test]
fn callers_share_neither_sessions_nor_sandboxes() {
    let farm = Farm::new();
    let alice = farm.ready(ALICE, "job");
    let bob = farm.ready(BOB, "job");
    assert_ne!(alice["instance"], bob["instance"]);
    assert_eq!(farm.live(), 2);
    assert_eq!(farm.open("credential-canary-eve", "job").0, 401);
    assert_eq!(farm.open(ALICE, "second").0, 429);
    // Knowing another caller's instance gives no access to it.
    assert_eq!(farm.submit(BOB, "job", &alice, "op"), 409);
    assert_eq!(farm.discard(BOB, "job", &alice), 409);

    farm.f.fault("after-exec-id");
    assert_eq!(farm.submit(BOB, "job", &bob, "op"), 202);
    farm.reach("after-exec-id");
    for stale in [&bob, &farm.view(BOB, "job")] {
        assert_eq!(farm.submit(BOB, "job", stale, "op"), 409);
    }
    assert_eq!(farm.discard(ALICE, "job", &alice), 202);
    farm.settled(ALICE, "job", "terminated");
    assert_eq!(farm.live(), 1);
    assert_eq!(farm.view(BOB, "job")["state"], "busy");
    fs::write(farm.f.path("release"), "").unwrap();
    assert_operation(&farm.settled(BOB, "job", "ready"), "exited", Some(0));
    assert_eq!(farm.f.events("issued-exec").len(), 1);
    farm.ready(ALICE, "next");
}

#[test]
fn closing_a_viewer_leaves_the_command_running() {
    let farm = Farm::new();
    farm.ready(ALICE, "job");
    farm.f.fault("after-exec-id");
    let name = ["farm", "--session-id", "job"];
    let op = ["--operation-id", "op"];
    farm.cli(
        &[
            &["run"],
            &name[..],
            &op,
            &["--detach", "--json", "--", "exit", "7"],
        ]
        .concat(),
    )
    .success();
    farm.reach("after-exec-id");
    let follow = [&["logs"], &name[..], &op, &["--follow"]].concat();
    let mut viewer = Pending(
        farm.client(&follow)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(viewer.0.try_wait().unwrap(), None);
    drop(viewer);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(farm.view(ALICE, "job")["state"], "busy");
    fs::write(farm.f.path("release"), "").unwrap();
    farm.cli(&follow).code(7);
    assert_operation(&farm.settled(ALICE, "job", "ready"), "exited", Some(7));
    assert_eq!(farm.f.events("issued-exec").len(), 1);
}

#[test]
fn a_command_without_a_complete_receipt_is_unknown_and_never_repeated() {
    let farm = Farm::new();
    for (index, fault) in [
        "wrong-count",
        "missing-eof",
        "bad-exit",
        "no-complete",
        "duplicate",
        "unclean-exit",
        "stream-error",
        "reject-exec-timeout",
        "reject-exec-conflict",
    ]
    .into_iter()
    .enumerate()
    {
        let sid = format!("job-{index}");
        farm.ready(ALICE, &sid);
        farm.f.fault(fault);
        let args = [
            "run",
            "farm",
            "--session-id",
            &sid,
            "--operation-id",
            "op",
            "--",
            "exit",
            "7",
        ];
        let result = farm.cli(&args).failure();
        let code = result.get_output().status.code();
        assert_ne!(code, Some(7), "{fault} reported the guest's exit");
        farm.f.fault("");
        let view = farm.settled(ALICE, &sid, "terminated");
        assert_operation(&view, "unknown", None);
        assert_eq!(view["reason"], "operation_failed", "{fault}");
        assert_eq!(farm.live(), 0, "{fault}");
        assert_eq!(farm.f.events("issued-exec").len(), index + 1, "{fault}");
        assert_eq!(farm.f.events("issued-create").len(), index + 1, "{fault}");
    }
}

/// The provider refused the command itself, so it certainly did not run.
#[test]
fn a_command_that_never_started_is_cancelled_after_removal() {
    let farm = Farm::new();
    let view = farm.ready(ALICE, "job");
    farm.f.fault("reject-exec-invalid");
    farm.reachable(false);
    assert_eq!(farm.submit(ALICE, "job", &view, "op"), 202);
    farm.settled(ALICE, "job", "closing");
    farm.assert_held("job");
    assert_operation(&farm.view(ALICE, "job"), "running", None);
    farm.f.fault("");
    farm.reachable(true);
    assert_operation(&farm.assert_ended("job", "not_started"), "cancelled", None);
    assert_eq!(farm.f.events("issued-exec").len(), 1);
}

#[test]
fn a_lost_upload_publishes_nothing_and_keeps_the_session() {
    let farm = Farm::new();
    let view = farm.ready(ALICE, "job");
    let mut body = transfer(&view, "input");
    body.extend(b"AWCP1F");
    let line = "POST /api/v2/sessions/job/upload";
    drop(farm.send(ALICE, line, "", body.len() + 4096, &body));
    let view = farm.usable_after("job", 1);
    assert_operation(&view, "exited", Some(1));
    assert!(view["operations"][0].get("ack").is_none(), "{view}");
    assert_eq!(fs::read_dir(farm.workspace()).unwrap().count(), 0);
    assert_eq!(farm.submit(ALICE, "job", &view, "op"), 202);
    assert_operation(&farm.usable_after("job", 2), "exited", Some(0));
}

#[test]
fn an_upload_refused_before_its_end_keeps_the_session() {
    let farm = Farm::new();
    farm.ready(ALICE, "job");
    // The copier never replaces a directory and never reads this stream. The
    // file is larger than all the pipes, so the sender is still blocked.
    let size = 4 << 20;
    fs::create_dir(farm.workspace().join("taken")).unwrap();
    fs::write(farm.f.path("files/big"), vec![7; size]).unwrap();
    farm.cli(&["cp", "--session-id", "job", "big", "farm:/work/src/taken"])
        .failure();
    let view = farm.usable_after("job", 1);
    assert_operation(&view, "exited", Some(1));
    let copied = &farm.f.events("copied")[0];
    assert_eq!(copied["drained"], false);
    assert!(copied["received"].as_u64().unwrap() < size as u64);
    let taken = fs::read_dir(farm.workspace().join("taken")).unwrap();
    assert_eq!(taken.count(), 0);
    assert_eq!(farm.submit(ALICE, "job", &view, "op"), 202);
    assert_operation(&farm.usable_after("job", 2), "exited", Some(0));
}

#[test]
fn a_lost_download_keeps_the_session() {
    let farm = Farm::new();
    let view = farm.ready(ALICE, "job");
    // Far more than the socket buffers hold for a client that stops reading.
    let size = 64 << 20;
    let big = fs::File::create(farm.workspace().join("big")).unwrap();
    big.set_len(size).unwrap();
    let body = transfer(&view, "big");
    let line = "POST /api/v2/sessions/job/download";
    let mut stream = farm.send(ALICE, line, "", body.len(), &body);
    let mut first = [0; 4096];
    stream.read_exact(&mut first).unwrap();
    assert!(first.starts_with(b"HTTP/1.1 200 "));
    drop(stream);
    let view = farm.usable_after("job", 1);
    assert_operation(&view, "exited", Some(1));
    let copied = &farm.f.events("copied")[0];
    assert_eq!(copied["drained"], true);
    assert!(copied["sent"].as_u64().unwrap() < size);
    assert_eq!(farm.submit(ALICE, "job", &view, "op"), 202);
    assert_operation(&farm.usable_after("job", 2), "exited", Some(0));
}

/// A cancelled command's helper may still have a result to record. The fake
/// helper holds its sandbox's lease until it exits, and a termination that
/// finds the lease taken is an error in every test here.
#[test]
fn removal_waits_for_the_cancelled_command_to_be_accounted_for() {
    for point in ["before-exec-id", "after-exec-id"] {
        let farm = Farm::new();
        let view = farm.ready(ALICE, "job");
        farm.f.fault(point);
        assert_eq!(farm.submit(ALICE, "job", &view, "op"), 202);
        farm.reach(point);
        // Nothing releases this helper. It exits once its channel closes.
        assert_eq!(farm.cancel("job", &view, "op"), 202);
        let view = farm.assert_ended("job", "cancelled");
        assert_operation(&view, "cancelled", None);
        assert_eq!(farm.f.events("terminate").len(), 1, "{point}");
    }
    // The local CLI may stop a busy session, so there the lease must be taken.
    let f = Fixture::new();
    f.invoke(UP).success();
    let _client = f.pause("after-exec-id", RUN);
    f.invoke(STOP).success();
    assert_eq!(f.events("terminate-in-use").len(), 1);
}

#[test]
fn a_cancelled_command_holds_its_slot_until_the_provider_confirms() {
    let farm = Farm::new();
    let view = farm.ready(ALICE, "job");
    farm.f.fault("after-exec-id");
    assert_eq!(farm.submit(ALICE, "job", &view, "op"), 202);
    farm.reach("after-exec-id");
    farm.reachable(false);
    assert_eq!(farm.cancel("job", &view, "op"), 202);
    farm.assert_held("job");
    assert_operation(&farm.view(ALICE, "job"), "running", None);
    assert_eq!(farm.live(), 1);
    // A provider that accepted the request but still reports it running.
    farm.f.fault("still-stopping");
    farm.reachable(true);
    until("an unconfirmed termination", || {
        (!farm.f.events("terminate").is_empty()).then_some(())
    });
    farm.assert_held("job");
    farm.f.fault("");
    assert_operation(&farm.assert_ended("job", "cancelled"), "cancelled", None);
    assert_eq!(farm.f.events("issued-exec").len(), 1);
}

#[test]
fn a_command_timeout_ends_the_sandbox() {
    let farm = Farm::with(|f| f.change("command_timeout = \"2m\"", "command_timeout = \"2s\""));
    let view = farm.ready(ALICE, "job");
    farm.f.fault("after-exec-id");
    assert_eq!(farm.submit(ALICE, "job", &view, "op"), 202);
    farm.reach("after-exec-id");
    let view = farm.assert_ended("job", "command_timeout");
    assert_operation(&view, "cancelled", None);
    assert_eq!(farm.f.events("issued-exec").len(), 1);
}

/// A provider start may take minutes. Stopping must not wait for it.
#[test]
fn stopping_a_slow_start_cleans_up_whatever_it_created() {
    for (point, created) in [
        ("before-prepare", 0),
        ("before-create-id", 1),
        ("after-create-id", 1),
    ] {
        let farm = Farm::new();
        farm.f.fault(point);
        let (status, view) = farm.open(ALICE, "job");
        assert_eq!((status, &view["state"]), (202, &json!("starting")));
        farm.reach(point);
        assert_eq!(farm.discard(ALICE, "job", &view), 202);
        farm.settled(ALICE, "job", "terminated");
        assert_eq!(farm.f.events("issued-create").len(), created, "{point}");
        farm.assert_ended("job", "stopped");
    }
}

/// Kill the service at one point of a start or a command, and restart it while
/// the provider is unreachable. Returns the final view.
fn killed_at(point: &str, running: bool, created: usize, executed: usize) -> Value {
    let mut farm = Farm::new();
    if running {
        let view = farm.ready(ALICE, "job");
        farm.f.fault(point);
        assert_eq!(farm.submit(ALICE, "job", &view, "op"), 202);
    } else {
        farm.f.fault(point);
        assert_eq!(farm.open(ALICE, "job").0, 202);
    }
    farm.reach(point);
    farm.reachable(false);
    farm.kill();
    farm.serve("gateway.toml");
    if created > 0 {
        farm.assert_held("job");
        assert_eq!(farm.live(), 1);
    }
    farm.reachable(true);
    let view = farm.settled(ALICE, "job", "terminated");
    // Recovery never creates or runs anything.
    assert_eq!(farm.f.events("issued-create").len(), created, "{point}");
    assert_eq!(farm.f.events("issued-exec").len(), executed, "{point}");
    assert_eq!(farm.f.events("terminate").len(), created, "{point}");
    assert_eq!(view["output"], "discarded_by_restart");
    farm.assert_ended("job", "restart");
    view
}

#[test]
fn a_restart_during_startup_ends_the_sandbox() {
    for (point, created) in [
        ("before-prepare", 0),
        ("before-create-id", 1),
        ("after-create-id", 1),
    ] {
        let view = killed_at(point, false, created, 0);
        assert_eq!(view["operations"], json!([]));
    }
}

#[test]
fn a_restart_during_a_command_reports_unknown() {
    for (point, executed) in [
        ("before-prepare", 0),
        ("before-exec-id", 1),
        ("after-exec-id", 1),
    ] {
        assert_operation(&killed_at(point, true, 1, executed), "unknown", None);
    }
}

#[test]
fn a_sandbox_that_appears_late_still_holds_and_then_frees_the_slot() {
    let mut farm = Farm::new();
    farm.f.fault("before-create-id");
    assert_eq!(farm.open(ALICE, "job").0, 202);
    farm.reach("before-create-id");
    farm.kill();
    // The provider cannot find the sandbox yet. That proves nothing.
    farm.f.fault("invisible");
    farm.serve("gateway.toml");
    until("a fruitless search", || {
        (!farm.f.events("recover").is_empty()).then_some(())
    });
    farm.assert_held("job");
    farm.f.fault("");
    farm.assert_ended("job", "restart");
    // The second sandbox belongs to the follow-up session.
    assert_eq!(farm.f.events("issued-create").len(), 2);
    assert_eq!(farm.f.events("terminate").len(), 1);
}

/// The Modal journal belongs to one configuration path and one provider account.
#[test]
fn a_changed_configuration_never_hides_a_sandbox() {
    let original = "gateway.toml";
    let moved: &[(&str, &str)] = &[];
    let renamed = &[
        ("targets.builder", "targets.another"),
        ("target = \"builder\"", "target = \"another\""),
    ];
    for (config, edits) in [
        ("moved.toml", moved),
        (original, renamed),
        (original, &[("ap-Example", "ap-Other")]),
    ] {
        let mut farm = Farm::new();
        farm.ready(ALICE, "job");
        farm.kill();
        let valid = fs::read_to_string(farm.f.path(original)).unwrap();
        let changed = edits
            .iter()
            .fold(valid.clone(), |text, (from, to)| text.replace(from, to));
        assert_eq!(changed == valid, edits.is_empty());
        fs::write(farm.f.path(config), changed).unwrap();
        farm.serve(config);
        std::thread::sleep(Duration::from_millis(1500));
        // Ending it from here is fine too, but only if it really ended.
        let view = farm.view(ALICE, "job");
        if view["state"] != "terminated" {
            farm.assert_held("job");
            farm.kill();
            fs::write(farm.f.path(original), valid).unwrap();
            farm.serve(original);
        }
        farm.assert_ended("job", "restart");
        assert_eq!(farm.f.events("terminate").len(), 1, "{config} {edits:?}");
    }
}

#[test]
fn a_shutdown_ends_the_running_command_and_its_sandbox() {
    let mut farm = Farm::new();
    let view = farm.ready(ALICE, "job");
    farm.f.fault("after-exec-id");
    assert_eq!(farm.submit(ALICE, "job", &view, "op"), 202);
    farm.reach("after-exec-id");
    farm.terminate();
    let status = farm.server.take().unwrap().wait();
    assert!(status.success(), "{status:?}\n{}", farm.log());
    assert_eq!(farm.live(), 0);
    farm.serve("gateway.toml");
    assert_operation(&farm.assert_ended("job", "shutdown"), "cancelled", None);
}

#[test]
fn a_shutdown_does_not_interrupt_a_termination_in_progress() {
    let mut farm = Farm::new();
    let view = farm.ready(ALICE, "job");
    farm.f.fault("before-state");
    assert_eq!(farm.discard(ALICE, "job", &view), 202);
    farm.reach("before-state");
    farm.terminate();
    std::thread::sleep(Duration::from_millis(500));
    fs::write(farm.f.path("release"), "").unwrap();
    let status = farm.server.take().unwrap().wait();
    assert!(status.success(), "{status:?}\n{}", farm.log());
    assert_eq!(farm.f.events("terminate").len(), 1);
    farm.serve("gateway.toml");
    farm.assert_ended("job", "stopped");
}
