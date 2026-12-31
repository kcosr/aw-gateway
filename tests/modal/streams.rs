use super::*;

#[test]
fn separate_binary_streams_and_nonzero_exits_preserve_session() {
    let f = Fixture::new();
    f.invoke(UP).success();
    f.change("logging.console = false", "logging.console = true");
    f.change("logging.directory =", "# logging.directory =");
    let mut payload = (0..=255u8).collect::<Vec<_>>().repeat(8192);
    payload.extend_from_slice(b"\0\xffno newline");
    let duplex = f.command(&[
        "--log-level",
        "trace",
        "run",
        "builder",
        "--session-id",
        "job",
        "--cwd",
        "/work/elsewhere",
        "--",
        "duplex",
        "one space",
        "$HOME",
    ]);
    let result = f.check(duplex, payload.clone()).success();
    assert!(result.get_output().stdout == payload);
    assert!(result.get_output().stderr == b"\xff\x00\x80".repeat(100000));
    let event = &f.events("exec")[0];
    assert_eq!(event["body"]["cwd"], "/work/elsewhere");
    assert_eq!(
        event["body"]["argv"],
        json!(["duplex", "one space", "$HOME"])
    );
    assert_eq!(event["body"]["env"], json!({}));
    assert_eq!(f.events("issued-exec")[0]["timeout"], 65);

    let ok = f.json(STATUS);
    assert_eq!(ok["command_exit_code"], 0);
    assert_eq!(ok["delivery"], "complete");
    f.invoke(&["run", "builder", "--session-id", "job", "--", "exit", "7"])
        .code(7)
        .stdout("")
        .stderr("");
    let failed = f.json(STATUS);
    assert_eq!(failed["command_state"], "exited");
    assert_eq!(failed["command_exit_code"], 7);
    assert_ne!(failed["command_operation_id"], ok["command_operation_id"]);
    assert_eq!(failed["next_action"], "run");
    assert_eq!(failed["delivery"], "complete");
    f.invoke(RUN).success().stdout("").stderr("");
    assert_eq!(f.events("exec")[1]["body"]["cwd"], "/work/src");
    assert_eq!(f.events("issued-create").len(), 1);
    assert!(f.events("terminate").is_empty());
}

#[test]
fn early_guest_exit_cancels_a_blocked_local_reader() {
    let f = Fixture::new();
    f.invoke(UP).success();
    let mut child = Pending(
        f.command(&["run", "builder", "--session-id", "job", "--", "early-exit"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    // Hold the writer open without sending a byte. An unconditional stdin read hangs.
    let _writer = child.0.stdin.take().unwrap();
    assert!(child.wait().success());
    f.check_helper();
    assert_eq!(f.json(STATUS)["command_exit_code"], 0);
}

#[test]
fn closed_output_pipe_prevents_success_even_when_the_remote_exited_zero() {
    let f = Fixture::new();
    f.invoke(UP).success();
    f.fault("break-output");
    let mut child = Pending(
        f.command(RUN)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    drop(child.0.stdout.take());
    let status = child.wait();
    assert!(status.code().is_some() && !status.success(), "{status:?}");
    f.check_helper();
    // A clean helper completion still proves the process exited. Even after
    // the provider forgets its ID, the next operation must not need a rejoin.
    f.fault("missing");
    let observed = f.json(STATUS);
    assert_eq!(observed["phase"], "ready");
    assert_eq!(observed["command_exit_code"], 0);
    assert_eq!(observed["delivery"], "output_incomplete");
    assert_eq!(observed["next_action"], "run");
    f.invoke(RUN).success();
    assert!(
        f.events("inspect")
            .iter()
            .all(|e| e["body"]["process_id"].is_null())
    );
    assert!(f.events("terminate").is_empty());
}

#[test]
fn a_failed_local_read_cannot_be_mistaken_for_an_empty_file() {
    let f = Fixture::new();
    f.invoke(UP).success();
    // read(2) on a directory fails. The helper may still observe a clean EOF.
    let input = fs::File::open(f.dir.path()).unwrap();
    let mut child = Pending(
        f.command(RUN)
            .stdin(Stdio::from(input))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let status = child.wait();
    assert!(status.code().is_some() && !status.success(), "{status:?}");
    f.check_helper();
    assert_eq!(f.json(STATUS)["delivery"], "input_incomplete");
}

#[test]
fn oversized_argv_or_encoded_frame_never_reaches_the_helper() {
    let f = Fixture::new();
    f.invoke(UP).success();
    fs::remove_file(f.path("invoked")).unwrap();
    for argument in ["a".repeat(65536), "\x01".repeat(48000)] {
        let mut command = f.command(RUN);
        command.arg(argument);
        f.check(command, vec![]).failure();
    }
    assert!(!f.path("invoked").exists());
    assert!(f.events("issued-exec").is_empty());
}

#[test]
fn bogus_handshakes_cannot_authorize_creation() {
    for (fault, reason) in [
        ("oversize", "protocol"),
        ("wrong-operation", "protocol"),
        ("old-sdk", "helper_version"),
        ("old-helper", "helper_version"),
    ] {
        let f = Fixture::new();
        f.fault(fault);
        let denied = f.failed_json(UP);
        assert_eq!(denied["reason"], reason);
        assert_eq!(denied["next_action"], "inspect");
        assert!(f.path("invoked").exists());
        assert!(f.events("issued-create").is_empty());
    }
}

#[test]
fn failed_delivery_is_never_reported_as_success_or_automatically_replayed() {
    for fault in [
        "wrong-count",
        "missing-eof",
        "bad-exit",
        "no-complete",
        "duplicate",
        "unclean-exit",
        "stream-error",
    ] {
        let f = Fixture::new();
        f.invoke(UP).success();
        f.fault(fault);
        f.invoke(RUN).failure();
        // A mismatched frame or unclean helper exit cannot prove completion.
        f.fault("running");
        let observed = f.json(STATUS);
        assert_ne!(observed["delivery"], "complete", "{fault}");
        assert_eq!(observed["phase"], "executing", "{fault}");
        assert!(observed["command_exit_code"].is_null(), "{fault}");
        assert_eq!(observed["next_action"], "wait", "{fault}");
        assert_eq!(f.events("issued-exec").len(), 1, "{fault}");
        assert!(f.events("terminate").is_empty());
    }
}

#[test]
fn signal_detaches_the_local_client_without_stopping_compute() {
    for signal in [libc::SIGINT, libc::SIGHUP, libc::SIGTERM] {
        let f = Fixture::new();
        f.invoke(UP).success();
        let mut client = f.pause("after-exec-id", RUN);
        // SAFETY: Only signal our own suspended, unreaped test process.
        assert_eq!(
            unsafe { libc::kill(client.0.id() as libc::pid_t, signal) },
            0
        );
        assert_eq!(client.wait().code(), Some(128 + signal));
        f.fault("running");
        assert_eq!(f.json(STATUS)["next_action"], "wait");
        assert!(f.events("terminate").is_empty());
        f.invoke(STOP).success();
    }
}
