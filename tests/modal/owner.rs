//! A live owner from the real CLI to the real worker guard, with an offline
//! provider between them. Whatever ends the owner also has to end its sandbox,
//! and only a handback with no active worker may report success.
use super::*;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::process::ChildStdin;
use std::sync::mpsc::{Receiver, channel};
use std::thread;

const OWN: &[&str] = &["owner", "worker", "--session-id", "job"];
const OWN_NEXT: &[&str] = &["owner", "worker", "--session-id", "next"];
const OWNED_UP: &[&str] = &["up", "worker", "--session-id", "job"];
const OWNED_RUN: &[&str] = &["run", "worker", "--session-id", "job", "--", "echo"];
const OWNED_STATUS: &[&str] = &["status", "worker", "--session-id", "job"];
const OWNED_STOP: &[&str] = &["stop", "worker", "--session-id", "job"];
const RECONCILE: &[&str] = &["reconcile", "--all"];

/// The whole grant. Without it, `worker` is an ordinary target.
const PROFILES: &str = r#"owner_pty_slots = 0
[targets.worker.owner_profiles.echo]
argv = ["/bin/cat"]
cwd = "/work/src"
pty = false
required = true
[targets.worker.owner_profiles.report]
argv = ["/bin/sh", "-c", "echo $$ $MODE; exec /bin/cat >&2"]
cwd = "/work/src"
env = { MODE = "checked" }
pty = false
required = true
[targets.worker.owner_profiles.failing]
argv = ["/bin/sh", "-c", "/bin/cat; exit 3"]
cwd = "/work/src"
pty = false
required = true
[targets.worker.owner_profiles.broken-pipe]
argv = ["/bin/sh", "-c", "/bin/cat; kill -PIPE $$; exit 0"]
cwd = "/work/src"
pty = false
required = true
[targets.worker.owner_profiles.hasty]
argv = ["/bin/sh", "-c", "read line"]
cwd = "/work/src"
pty = false
required = true
"#;

/// A single slot shows when an earlier sandbox still counts.
fn fixture() -> Fixture {
    let f = Fixture::new();
    let config = f.path("gateway.toml");
    let mut text = fs::read_to_string(&config).unwrap();
    text.push_str(&format!(
        r#"
[targets.worker]
kind = "modal"
mode = "ephemeral"
image = "im-Example"
max_lifetime = "2h"
{PROFILES}
[targets.worker.resources]
cpu = 0.25
memory_mib = 512
[targets.worker.modal]
workdir = "/work/src"
idle_timeout = "10m"
exec_timeout = "1m"
max_sandboxes = 1
"#
    ));
    fs::write(config, text).unwrap();
    f
}

#[track_caller]
fn until(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

/// Keep the socket directory in the fixture, so that a killed owner cannot
/// leave it behind in the system's temporary directory.
fn spawn(f: &Fixture, args: &[&str]) -> Pending {
    Pending(
        f.command(args)
            .env("TMPDIR", f.dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    )
}

fn kill(child: &mut Pending) {
    child.0.kill().unwrap();
    child.wait();
}

/// The session is over, the provider stopped its sandbox, and its ID is spent.
#[track_caller]
fn assert_retired(f: &Fixture) {
    let status = f.json(OWNED_STATUS);
    assert_eq!(status["status"], "terminated");
    assert_eq!(status["next_action"], "new_session");
    f.invoke(OWN).failure();
    let created = f.events("issued-create");
    assert_eq!(created.len(), 1);
    let generation = created[0]["generation"].as_str().unwrap();
    assert!(f.path(&format!("sb-{generation}/terminal")).exists());
}

struct Owner<'a> {
    f: &'a Fixture,
    child: Pending,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
    hello: Value,
}

impl<'a> Owner<'a> {
    #[track_caller]
    fn start(f: &'a Fixture, args: &[&str]) -> Self {
        let mut child = spawn(f, args);
        let stdin = child.0.stdin.take();
        let stdout = BufReader::new(child.0.stdout.take().unwrap());
        let (tx, lines) = channel();
        thread::spawn(move || {
            for line in stdout.lines() {
                let _ = tx.send(line.unwrap());
            }
        });
        let Ok(line) = lines.recv_timeout(WAIT) else {
            f.check_helper();
            let _ = child.0.kill();
            let mut error = String::new();
            let mut stderr = child.0.stderr.take().unwrap();
            stderr.read_to_string(&mut error).unwrap();
            panic!("the owner did not announce itself: {error}");
        };
        Self {
            f,
            child,
            stdin,
            lines,
            hello: serde_json::from_str(&line).unwrap(),
        }
    }

    fn connect(&self, request: &Value) -> UnixStream {
        let endpoint = self.hello["endpoint"].as_str().unwrap();
        let mut stream = UnixStream::connect(endpoint).unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        let body = request.to_string();
        let mut bytes = (body.len() as u16).to_be_bytes().to_vec();
        bytes.extend(body.as_bytes());
        // A refusal can close the connection first. The reply decides.
        let _ = stream.write_all(&bytes);
        stream
    }

    fn request(&self, profile: &str) -> Value {
        json!({"instance":self.hello["instance"], "profile":profile})
    }

    #[track_caller]
    fn open(&self, profile: &str) -> Worker {
        let mut stream = self.connect(&self.request(profile));
        let mut line = Vec::new();
        while line.last() != Some(&b'\n') {
            let mut byte = [0];
            stream.read_exact(&mut byte).unwrap_or_else(|error| {
                self.f.check_helper();
                panic!("{profile} did not start: {error}");
            });
            line.extend(byte);
        }
        let reply: Value = serde_json::from_slice(&line).unwrap();
        assert_eq!(reply["instance"], self.hello["instance"]);
        Worker {
            stream,
            pid: reply["pid"].as_u64().unwrap(),
        }
    }

    #[track_caller]
    fn refuses(&self, request: &Value) {
        let reply = rest(&mut self.connect(request));
        assert!(reply.is_empty(), "accepted {request}");
    }

    fn write_handback(&mut self) {
        self.stdin.as_mut().unwrap().write_all(&[1]).unwrap();
    }

    #[track_caller]
    fn handback(mut self) -> bool {
        self.write_handback();
        self.exit()
    }

    /// Wait for the CLI without closing its stdin, and report its success.
    #[track_caller]
    fn exit(mut self) -> bool {
        let status = self.child.wait();
        self.f.check_helper();
        let mut stderr = Vec::new();
        let mut pipe = self.child.0.stderr.take().unwrap();
        pipe.read_to_end(&mut stderr).unwrap();
        assert_private(&stderr);
        assert!(status.code().is_some(), "{status:?}");
        assert!(self.lines.recv_timeout(WAIT).is_err(), "extra output line");
        status.success()
    }
}

fn frame(tag: u8, bytes: &[u8]) -> Vec<u8> {
    let mut frame = vec![tag];
    frame.extend((bytes.len() as u32).to_be_bytes());
    frame.extend(bytes);
    frame
}

/// Read until the owner closes the connection. Any input it had not read yet
/// turns that into a reset.
#[track_caller]
fn rest(stream: &mut UnixStream) -> Vec<u8> {
    let mut bytes = Vec::new();
    if let Err(error) = stream.read_to_end(&mut bytes) {
        assert_eq!(error.kind(), ErrorKind::ConnectionReset, "{error}");
    }
    bytes
}

/// One accepted connection.
struct Worker {
    stream: UnixStream,
    pid: u64,
}

impl Worker {
    /// Send the input and its EOF while reading, then require a clean result.
    #[track_caller]
    fn finish(mut self, input: &[u8]) -> (Vec<u8>, Vec<u8>) {
        let mut writer = self.stream.try_clone().unwrap();
        let input = input.to_vec();
        let sender = thread::spawn(move || {
            for chunk in input.chunks(65536) {
                writer.write_all(&frame(1, chunk)).unwrap();
            }
            writer.write_all(&frame(3, &[])).unwrap();
        });
        let (mut output, mut errors) = (Vec::new(), Vec::new());
        let result = loop {
            let mut header = [0; 5];
            self.stream.read_exact(&mut header).unwrap();
            let length = u32::from_be_bytes(header[1..].try_into().unwrap()) as usize;
            assert!(length <= 32768);
            let mut bytes = vec![0; length];
            self.stream.read_exact(&mut bytes).unwrap();
            match header[0] {
                1 => output.extend(bytes),
                2 => errors.extend(bytes),
                3 => break serde_json::from_slice::<Value>(&bytes).unwrap(),
                tag => panic!("unexpected tag {tag}"),
            }
        };
        sender.join().unwrap();
        assert_eq!(result, json!({"code":0,"signal":null,"cancelled":false}));
        assert!(rest(&mut self.stream).is_empty());
        (output, errors)
    }

    /// The connection ends, and nothing on it claims that the worker succeeded.
    #[track_caller]
    fn lost(mut self) {
        let bytes = rest(&mut self.stream);
        let success = br#""code":0"#;
        assert!(!bytes.windows(success.len()).any(|w| w == success));
    }
}

#[test]
fn one_sandbox_serves_consecutive_workers_until_a_clean_handback() {
    let f = fixture();
    let owner = Owner::start(&f, OWN);
    assert_eq!(owner.hello["version"], 1);
    assert_eq!(owner.hello["pty_slots"], 0);
    let targets = f.json(&["targets"]);
    let listed = targets
        .as_array()
        .unwrap()
        .iter()
        .find(|target| target["target"] == "worker")
        .unwrap();
    assert_eq!(listed["owner_pty_slots"], 0);
    assert_eq!(listed["owner_profiles_sha256"], owner.hello["profiles"]);
    let endpoint = PathBuf::from(owner.hello["endpoint"].as_str().unwrap());
    let directory = endpoint.parent().unwrap();
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!((mode(&endpoint), mode(directory)), (0o600, 0o700));

    let secret = b"credential-canary";
    let mut payload = (0..=255u8).collect::<Vec<_>>().repeat(1024);
    payload.extend(secret);
    let (output, errors) = owner.open("echo").finish(&payload);
    assert!(output == payload && errors.is_empty());
    // The worker reports its own PID, so this also finds a misplaced PID line.
    let worker = owner.open("report");
    let pid = worker.pid;
    let (output, errors) = worker.finish(secret);
    assert_eq!(output, format!("{pid} checked\n").into_bytes());
    assert_eq!(errors, secret);

    assert!(owner.handback());
    assert!(!directory.exists());
    assert_eq!(f.events("issued-exec").len(), 2);
    assert_eq!(f.events("terminate").len(), 1);
    // Worker input stays on its stream.
    assert_private(&fs::read(f.path("events")).unwrap());
    for bytes in f.state().values() {
        assert_private(bytes);
    }
    assert_retired(&f);
}

#[test]
fn a_live_owner_keeps_every_other_command_and_worker_out() {
    let f = fixture();
    // An owner target has no ordinary sessions, and the reverse.
    f.invoke(OWNED_UP).failure();
    f.invoke(OWNED_RUN).failure();
    f.invoke(&["owner", "builder", "--session-id", "job"])
        .failure();
    assert!(!f.path("invoked").exists());

    let owner = Owner::start(&f, OWN);
    let active = owner.open("echo");
    let input = f.path("input");
    fs::write(&input, "upload").unwrap();
    let upload = [
        "cp",
        "--session-id",
        "job",
        input.to_str().unwrap(),
        "worker:/work/src/input",
    ];
    for args in [OWNED_UP, OWNED_RUN, upload.as_slice(), OWN, OWN_NEXT] {
        f.invoke(args).failure();
    }
    owner.refuses(&owner.request("echo"));
    assert_eq!(f.json(OWNED_STATUS)["busy"], true);
    assert_eq!(f.json(RECONCILE)["results"][0]["decision"], "busy");
    assert_eq!(active.finish(b"undisturbed").0, b"undisturbed");

    let mut stale = owner.request("echo");
    stale["instance"] = "0".repeat(32).into();
    let mut terminal = owner.request("echo");
    terminal["size"] = json!([80, 24]);
    for request in [stale, terminal, owner.request("missing")] {
        owner.refuses(&request);
    }
    assert_eq!(f.events("issued-create").len(), 1);
    assert_eq!(f.events("issued-exec").len(), 1);
    assert!(f.events("terminate").is_empty());
    assert!(owner.handback());
}

#[test]
fn an_explicit_stop_ends_a_live_owner_and_its_worker() {
    for busy in [false, true] {
        let f = fixture();
        let owner = Owner::start(&f, OWN);
        let worker = busy.then(|| owner.open("echo"));
        f.invoke(OWNED_STOP).success();
        if let Some(worker) = worker {
            worker.lost();
        }
        assert!(!owner.exit());
        assert_retired(&f);
    }
}

/// Run independent cases at the same time. A failure names its thread.
fn concurrently<T: Send>(
    cases: impl IntoIterator<Item = (&'static str, T)>,
    run: impl Fn(T) + Sync,
) {
    thread::scope(|scope| {
        for (name, case) in cases {
            let run = &run;
            let builder = thread::Builder::new().name(name.into());
            builder.spawn_scoped(scope, move || run(case)).unwrap();
        }
    });
}

type Case = (&'static str, fn(&mut Owner<'_>));

/// Every case has to end the sandbox and make the owner exit with an error.
fn each_ends_the_session<const N: usize>(cases: [Case; N]) {
    concurrently(cases, |act| {
        let f = fixture();
        let mut owner = Owner::start(&f, OWN);
        act(&mut owner);
        assert!(!owner.exit(), "reported as success");
        assert_retired(&f);
    });
}

#[test]
fn losing_the_controller_or_its_worker_ends_the_session() {
    each_ends_the_session([
        ("closed stdin", |owner| {
            let worker = owner.open("echo");
            drop(owner.stdin.take());
            worker.lost();
        }),
        ("signal", |owner| {
            let pid = owner.child.0.id() as libc::pid_t;
            // SAFETY: the target is our own unreaped test process.
            assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
        }),
        ("early handback", |owner| {
            let worker = owner.open("echo");
            owner.write_handback();
            worker.lost();
        }),
        ("disconnect", |owner| drop(owner.open("echo"))),
        ("half-close", |owner| {
            let worker = owner.open("echo");
            worker.stream.shutdown(Shutdown::Write).unwrap();
            worker.lost();
        }),
    ]);
}

#[test]
fn a_worker_without_a_clean_end_of_input_and_exit_ends_the_session() {
    each_ends_the_session([
        ("cancel", |owner| {
            let mut worker = owner.open("echo");
            worker.stream.write_all(&frame(4, &[])).unwrap();
            worker.lost();
        }),
        ("end of input with data", |owner| {
            let mut worker = owner.open("echo");
            worker.stream.write_all(&frame(3, b"x")).unwrap();
            worker.lost();
        }),
        ("no end of input", |owner| {
            let mut worker = owner.open("hasty");
            worker.stream.write_all(&frame(1, b"done\n")).unwrap();
            worker.lost();
        }),
        // A worker inheriting Python's ignored SIGPIPE would exit 0 here.
        ("broken pipe", |owner| {
            let mut worker = owner.open("broken-pipe");
            worker.stream.write_all(&frame(3, &[])).unwrap();
            worker.lost();
        }),
        ("nonzero exit", |owner| {
            let mut worker = owner.open("failing");
            worker.stream.write_all(&frame(3, &[])).unwrap();
            worker.lost();
        }),
    ]);
}

#[test]
fn an_incomplete_provider_result_ends_the_session() {
    each_ends_the_session([
        // The worker exited zero, but the provider did not take all its input.
        ("lost input", |owner| {
            owner.f.fault("lost-input");
            let mut worker = owner.open("echo");
            worker.stream.write_all(&frame(3, &[])).unwrap();
            worker.lost();
        }),
        ("no result", |owner| {
            owner.f.fault("no-complete");
            let mut worker = owner.open("echo");
            worker.stream.write_all(&frame(3, &[])).unwrap();
            worker.lost();
        }),
        ("bad PID line", |owner| {
            owner.f.fault("bad-pid");
            owner.refuses(&owner.request("echo"));
        }),
    ]);
}

#[test]
fn a_handback_succeeds_only_once_the_provider_confirms_the_end() {
    let f = fixture();
    let owner = Owner::start(&f, OWN);
    f.fault("still-stopping");
    assert!(!owner.handback());
    assert_eq!(f.json(OWNED_STATUS)["cleanup_pending"], true);
    // The sandbox may still be running, so it keeps the only slot.
    f.invoke(OWN_NEXT).failure();
    assert_eq!(f.events("issued-create").len(), 1);
    f.fault("");
    f.json(RECONCILE);
    assert_retired(&f);
    assert!(Owner::start(&f, OWN_NEXT).handback());
}

#[test]
fn reconcile_ends_whatever_a_killed_owner_left_behind() {
    let points = ["before-create-id", "idle", "working"];
    concurrently(points.map(|point| (point, point)), |point| {
        let f = fixture();
        if point == "before-create-id" {
            f.fault(point);
            let mut child = spawn(&f, OWN);
            until(point, || f.path(point).exists());
            f.fault("");
            kill(&mut child);
        } else {
            let mut owner = Owner::start(&f, OWN);
            let worker = (point == "working").then(|| owner.open("echo"));
            kill(&mut owner.child);
            if let Some(worker) = worker {
                worker.lost();
            }
        }
        // No later command can adopt the sandbox or take its slot.
        let started = f.events("issued-exec").len();
        for args in [OWN, OWN_NEXT, OWNED_UP, OWNED_RUN] {
            f.invoke(args).failure();
        }
        assert_eq!(f.events("issued-create").len(), 1);
        assert_eq!(f.events("issued-exec").len(), started);
        f.json(RECONCILE);
        assert_retired(&f);
    });
}

#[test]
fn a_profile_change_cannot_turn_one_kind_of_session_into_the_other() {
    // Revoking the profiles makes the target ordinary, but not this sandbox.
    for live in [true, false] {
        let f = fixture();
        let mut owner = Owner::start(&f, OWN);
        f.change(PROFILES, "");
        if !live {
            kill(&mut owner.child);
        }
        f.invoke(OWNED_UP).failure();
        f.invoke(OWNED_RUN).failure();
        assert!(f.events("issued-exec").is_empty());
        f.invoke(OWNED_STOP).success();
        if live {
            assert!(!owner.exit());
        }
        assert_retired(&f);
    }

    // Granting them closes an ordinary session without ending it.
    let f = fixture();
    let exclusive = fs::read(f.path("gateway.toml")).unwrap();
    f.change(PROFILES, "");
    f.invoke(OWNED_UP).success();
    f.invoke(OWNED_RUN).success();
    fs::write(f.path("gateway.toml"), exclusive).unwrap();
    f.invoke(OWNED_RUN).failure();
    f.invoke(OWN).failure();
    assert_eq!(f.events("issued-exec").len(), 1);
    assert!(f.events("terminate").is_empty());
    f.invoke(OWNED_STOP).success();
    assert_retired(&f);
}
