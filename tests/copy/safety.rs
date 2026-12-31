use super::*;

fn no_staging(root: &Path) {
    for entry in fs::read_dir(root).unwrap() {
        let entry = entry.unwrap();
        assert!(!entry.file_name().to_string_lossy().starts_with(".aw-cp-"));
        if entry.file_type().unwrap().is_dir() {
            no_staging(&entry.path());
        }
    }
}

#[test]
fn ambiguous_selectors_never_reach_the_engine() {
    let f = Fixture::new("docker");
    fs::write(f.host("input"), "src").unwrap();
    let guest = f.remote("file");
    for args in [
        &["cp", "input", "output"][..],
        &["cp", &guest, &guest],
        &["cp", "input", "box:relative"],
        &["cp", "input", "box:/tmp/../file"],
        &["cp", "input", "unknown:/file"],
        &["cp", "input", "test/worker:/file"],
        &["cp", "input", ":/file"],
        &["cp", "--session-id", "job", "input", &guest],
    ] {
        f.cli(args).failure();
    }
    assert!(!f.root.join("events").exists());
}

#[test]
fn up_variables_never_reach_unmanaged_containers_even_with_a_saved_default() {
    for engine in ["docker", "podman", "colima", "apple_container"] {
        let f = Fixture::new(engine);
        let config_home = f.root.join("config/aw-gateway");
        fs::create_dir_all(&config_home).unwrap();
        fs::write(config_home.join("default-target"), "box\n").unwrap();
        f.cli(&["show-default"]).success().stdout("box\n");
        for args in [
            &["up", "--var=cpu=8"][..],
            &["up", "box", "--var", "cpu=8"],
            &["up", "test/worker", "--var=cpu=8"],
        ] {
            f.cli(args).failure();
        }
        assert!(!f.root.join("events").exists());
    }
}

#[test]
fn ssh_cp_obeys_container_passthrough_and_never_transfers_a_host_file() {
    let f = Fixture::new("docker");
    fs::write(f.host("input"), "host bytes").unwrap();
    let origin = format!("cp input {}", f.remote("file"));
    let ssh = || {
        let mut cmd = f.command(&[]);
        cmd.env("SSH_ORIGINAL_COMMAND", &origin)
            .stdin(Stdio::null());
        f.check(cmd)
    };
    ssh().success();
    let passthrough = f.events("passthrough");
    assert_eq!(passthrough.len(), 1);
    assert_eq!(passthrough[0]["command"], origin);
    assert_eq!(passthrough[0]["stdin"], 0);
    let config = f.root.join("gateway.toml");
    let original = fs::read_to_string(&config).unwrap();
    fs::write(
        config,
        format!("{original}\n[ssh_dispatch]\nallow_container_commands = false\n"),
    )
    .unwrap();
    ssh()
        .failure()
        .stderr(predicates::str::contains("passthrough is disabled"));
    assert_eq!(f.events("passthrough").len(), 1);
    assert!(f.events("guest").is_empty());
    assert!(!f.guest("file").exists());
}

#[test]
fn extended_and_included_configs_are_protected_even_outside_the_config_directory() {
    let f = Fixture::new("docker");
    fs::rename(f.root.join("gateway.toml"), f.root.join("base.toml")).unwrap();
    fs::write(
        f.root.join("gateway.toml"),
        "extends = \"base.toml\"\nincludes = [\"nested.toml\"]\n",
    )
    .unwrap();
    fs::write(
        f.root.join("nested.toml"),
        "includes = [\"pieces/*.toml\"]\n",
    )
    .unwrap();
    fs::create_dir(f.root.join("pieces")).unwrap();
    fs::write(f.root.join("pieces/target.toml"), "# included").unwrap();
    f.cli(&["config", "validate"]).success();
    let remote = f.remote("file");
    for local in ["../base.toml", "../nested.toml", "../pieces/target.toml"] {
        for (src, dst) in [(local, remote.as_str()), (remote.as_str(), local)] {
            f.cli(&["cp", src, dst])
                .failure()
                .stderr(predicates::str::contains("controller files"));
        }
    }
    assert!(!f.root.join("events").exists());
}

#[test]
fn default_modal_profile_is_protected_even_for_a_container_only_config() {
    let f = Fixture::new("podman");
    let profile = f.root.join("home/.modal.toml");
    fs::write(&profile, "profile").unwrap();
    let local = profile.to_str().unwrap();
    let remote = f.remote("file");
    fs::write(f.guest("file"), "guest").unwrap();
    for args in [["cp", local, &remote], ["cp", &remote, local]] {
        f.cli(&args)
            .failure()
            .stderr(predicates::str::contains("controller files"));
    }
    assert!(!f.root.join("events").exists());
    assert_eq!(fs::read(profile).unwrap(), b"profile");
}

#[test]
fn controller_files_are_rejected_as_sources_and_destinations_before_modal_exec() {
    let f = Fixture::new("modal");
    f.cli(&["up", "box", "--session-id", "job"]).success();
    fs::create_dir_all(f.host("src/.aw-gateway")).unwrap();
    fs::write(f.host("src/.aw-gateway/private"), "private").unwrap();
    let guest = f.remote("file");
    fs::write(f.guest("file"), "guest").unwrap();
    for local in [
        "gateway.toml",
        "profile.toml",
        "program",
        "state/aw-gateway",
        "host/src",
    ] {
        let path = f.root.join(local);
        let local = path.to_str().unwrap();
        f.cli(&["cp", "--session-id", "job", local, &guest])
            .failure();
        f.cli(&["cp", "--session-id", "job", &guest, local])
            .failure();
    }
    assert!(f.events("exec").is_empty());
    f.cli(&["stop", "box", "--session-id", "job"]).success();
}

#[test]
fn only_a_trailing_slash_selects_an_existing_directory_and_trees_never_merge() {
    let f = Fixture::new("docker");
    fs::create_dir(f.host("src")).unwrap();
    fs::create_dir(f.guest("out")).unwrap();
    fs::write(f.host("src/data"), "first").unwrap();
    f.cli(&["cp", "src", &f.remote("out")]).failure();
    f.cli(&["cp", "src", &f.remote("missing/")]).failure();
    f.cli(&["cp", "src", &f.remote("missing/nested")])
        .failure()
        .stderr(predicates::str::contains("path_not_found"));
    assert!(!f.guest("missing").exists());
    f.cli(&["cp", "src", &f.remote("out/")]).success();
    fs::write(f.host("src/data"), "second").unwrap();
    f.cli(&["cp", "src", &f.remote("out/")]).failure();
    assert_eq!(fs::read(f.guest("out/src/data")).unwrap(), b"first");
    fs::create_dir(f.host("archive")).unwrap();
    f.cli(&["cp", &f.remote("out/src"), "archive"]).failure();
    f.cli(&["cp", &f.remote("out/src"), "archive/"]).success();
    f.cli(&["cp", &f.remote("out/src"), "archive/"]).failure();
    assert_eq!(fs::read(f.host("archive/src/data")).unwrap(), b"first");
    f.cli(&["cp", ".", &f.remote("out/")]).success();
    assert_eq!(fs::read(f.guest("out/host/src/data")).unwrap(), b"second");
    no_staging(&f.host(""));
    no_staging(&f.guest(""));
}

#[test]
fn symlinks_at_either_endpoint_or_in_a_tree_never_redirect_publication() {
    let f = Fixture::new("podman");
    let endpoints = [(f.host(""), "host bytes"), (f.guest(""), "guest bytes")];
    for (root, contents) in &endpoints {
        fs::write(root.join("file"), contents).unwrap();
        fs::create_dir(root.join("tree")).unwrap();
        symlink("file", root.join("alias")).unwrap();
        symlink("tree", root.join("alias-dir")).unwrap();
        symlink("../file", root.join("tree/alias")).unwrap();
    }
    for path in ["alias", "alias-dir/", "tree", "file/"] {
        f.cli(&["cp", path, &f.remote("new")]).failure();
    }
    f.cli(&["cp", &f.remote("file"), "alias"]).failure();
    f.cli(&["cp", &f.remote("file"), "alias-dir/"]).failure();
    assert!(f.events("guest").is_empty());
    f.cli(&["cp", "file", &f.remote("alias")]).failure();
    f.cli(&["cp", "file", &f.remote("alias-dir/")]).failure();
    for path in ["alias", "alias-dir/", "tree", "file/"] {
        f.cli(&["cp", &f.remote(path), "new"]).failure();
    }
    for (root, contents) in endpoints {
        assert!(root.join("alias").is_symlink());
        assert_eq!(fs::read(root.join("file")).unwrap(), contents.as_bytes());
        assert!(!root.join("tree/file").exists());
        assert!(!root.join("new").exists());
        no_staging(&root);
    }
}

#[test]
fn a_missing_or_invalid_ack_never_causes_an_automatic_retry() {
    let f = Fixture::new("docker");
    let data = vec![0x80; 2 * 1024 * 1024];
    fs::write(f.host("file"), &data).unwrap();
    for fault in ["early-exit", "corrupt", "short", "trailing", "late-exit"] {
        f.fault(fault);
        f.cli(&["cp", "file", &f.remote(fault)]).failure();
        // Once the guest has published, a lost reply cannot undo the upload.
        if fault != "early-exit" {
            assert!(fs::read(f.guest(fault)).unwrap() == data);
        }
    }
    assert_eq!(f.events("guest").len(), 5);
    no_staging(&f.guest(""));
}

#[test]
fn a_bad_stream_or_late_command_failure_preserves_the_existing_download() {
    let f = Fixture::new("docker");
    fs::write(f.guest("data"), "replacement").unwrap();
    fs::write(f.host("saved"), "keep").unwrap();
    let remote = f.remote("data");
    for fault in ["short", "trailing", "corrupt", "late-exit"] {
        f.fault(fault);
        let denied = f.cli(&["cp", &remote, "saved"]).failure().stdout("");
        let diagnostic = &denied.get_output().stderr;
        assert!(
            diagnostic.len() < 4096
                && !String::from_utf8_lossy(diagnostic).contains("guest-canary")
        );
        assert_eq!(fs::read(f.host("saved")).unwrap(), b"keep");
    }
    for fault in ["short", "trailing", "corrupt", "second-member"] {
        f.fault(fault);
        f.cli(&["cp", "--compress", &remote, "saved"]).failure();
        assert_eq!(fs::read(f.host("saved")).unwrap(), b"keep");
    }
    assert_eq!(f.events("guest").len(), 8);
    no_staging(&f.host(""));
}

fn pause_after_stream(f: &Fixture, operation: &str, args: &[&str]) -> Foreground {
    f.fault("pause");
    let mut child = Foreground(
        f.command(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + WAIT;
    while !f.root.join(format!("sent-{operation}")).exists() {
        f.assert_engine();
        assert!(child.0.try_wait().unwrap().is_none());
        assert!(Instant::now() < deadline, "guest did not send its stream");
        std::thread::sleep(Duration::from_millis(10));
    }
    f.fault("");
    child
}

#[test]
fn missing_guest_python_preserves_exit_code_after_early_pipe_closure() {
    for engine in ["docker", "modal"] {
        let f = Fixture::new(engine);
        let options = if engine == "modal" {
            f.cli(&["up", "box", "--session-id", "job"]).success();
            &["--session-id", "job"][..]
        } else {
            &[][..]
        };
        fs::write(f.host("data"), vec![0x4a; 1024 * 1024]).unwrap();
        f.fault("python-missing");
        let remote = f.remote("file");
        for operands in [["data", &remote], [&remote, "local"]] {
            let mut cmd = f.command(&["cp"]);
            cmd.args(options).args(operands);
            f.check(cmd)
                .code(127)
                .stderr(predicates::str::contains("requires python3"));
        }
        assert!(f.events("exec-cleanup").is_empty());
        assert!(!f.host("local").exists());
        no_staging(&f.host(""));
        if engine == "modal" {
            f.cli(&["stop", "box", "--session-id", "job"]).success();
        }
    }
}

#[test]
fn a_corrupt_modal_sender_cannot_hold_the_caller_until_its_exec_timeout() {
    let f = Fixture::new("modal");
    f.cli(&["up", "box", "--session-id", "job"]).success();
    f.fault("stall");
    let started = Instant::now();
    f.cli(&["cp", "--session-id", "job", &f.remote("file"), "saved"])
        .failure()
        .stderr(predicates::str::contains("invalid copy header"));
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(!f.host("saved").exists());
    no_staging(&f.host(""));
    assert_eq!(f.events("exec").len(), 1);
    assert!(f.events("terminate").is_empty());
    f.cli(&["stop", "box", "--session-id", "job"]).success();
}

#[test]
fn a_failed_upload_allows_an_inflight_modal_write_to_finish_before_session_reuse() {
    let f = Fixture::new("modal");
    f.cli(&["up", "box", "--session-id", "job"]).success();
    fs::write(f.host("moving"), vec![42; 4 * 1024 * 1024]).unwrap();
    fs::write(f.guest("file"), "original").unwrap();
    let file = f.remote("file");
    let args = ["cp", "--session-id", "job", "moving", &file];
    f.fault("slow-upload");
    f.cli(&args)
        .failure()
        .stderr(predicates::str::contains("read copy source"));
    assert_eq!(fs::read(f.guest("file")).unwrap(), b"original");
    no_staging(&f.guest(""));
    f.fault("");
    fs::write(f.host("moving"), "replacement").unwrap();
    f.cli(&args).success();
    assert_eq!(fs::read(f.guest("file")).unwrap(), b"replacement");
    assert_eq!(f.events("exec").len(), 2);
    assert!(f.events("terminate").is_empty());
    f.cli(&["stop", "box", "--session-id", "job"]).success();
}

#[test]
fn a_prompt_exit_after_a_bad_modal_stream_allows_the_next_copy() {
    let f = Fixture::new("modal");
    f.cli(&["up", "box", "--session-id", "job"]).success();
    fs::write(f.guest("file"), "ok").unwrap();
    let file = f.remote("file");
    let args = ["cp", "--session-id", "job", &file, "saved"];
    f.fault("bad-header");
    f.cli(&args)
        .failure()
        .stderr(predicates::str::contains("invalid copy header"));
    assert!(!f.host("saved").exists());
    no_staging(&f.host(""));
    f.fault("");
    f.cli(&args).success();
    assert_eq!(fs::read(f.host("saved")).unwrap(), b"ok");
    assert_eq!(f.events("exec").len(), 2);
    assert!(f.events("terminate").is_empty());
    f.cli(&["stop", "box", "--session-id", "job"]).success();
}

#[test]
fn modal_interruption_returns_the_signal_code_and_discards_a_complete_download() {
    let f = Fixture::new("modal");
    f.cli(&["up", "box", "--session-id", "job"]).success();
    fs::write(f.guest("file"), "replacement").unwrap();
    fs::write(f.host("file"), "keep").unwrap();
    let mut child = pause_after_stream(
        &f,
        "send",
        &["cp", "--session-id", "job", &f.remote("file"), "file"],
    );
    // SAFETY: the foreground test command is still owned and not yet reaped.
    assert_eq!(
        unsafe { libc::kill(child.0.id() as libc::pid_t, libc::SIGINT) },
        0
    );
    assert_eq!(child.wait().code(), Some(130));
    assert_eq!(fs::read(f.host("file")).unwrap(), b"keep");
    no_staging(&f.host(""));
    assert!(f.events("terminate").is_empty());
    f.cli(&["stop", "box", "--session-id", "job"]).success();
}

#[test]
fn an_interrupted_download_cannot_publish_a_complete_stream_without_a_guest_exit() {
    let f = Fixture::new("podman");
    fs::write(f.guest("file"), "replacement").unwrap();
    fs::write(f.host("file"), "keep").unwrap();
    let mut child = pause_after_stream(&f, "send", &["cp", &f.remote("file"), "file"]);
    assert_eq!(fs::read(f.host("file")).unwrap(), b"keep");
    // SAFETY: only signal the test-owned, unreaped CLI between stream and exit.
    assert_eq!(
        unsafe { libc::kill(child.0.id() as libc::pid_t, libc::SIGINT) },
        0
    );
    assert_eq!(child.wait().code(), Some(130));
    f.assert_engine();
    assert_eq!(fs::read(f.host("file")).unwrap(), b"keep");
    no_staging(&f.host(""));
}

fn ephemeral() -> Fixture {
    let f = Fixture::new("docker");
    fs::write(f.root.join("name"), "copy-job").unwrap();
    let config = f.root.join("gateway.toml");
    let original = fs::read_to_string(&config).unwrap();
    let (prefix, _) = original.split_once("mode =").unwrap();
    fs::write(
        config,
        format!(
            r#"{prefix}
mode = "ephemeral"
ephemeral_name = "copy-{{session_id}}"
stop_when_idle = true
remove_on_stop = true
workspace.path = {:?}
workspace.cleanup = "success"
idle_cleanup.owner = "gateway"
idle_cleanup.action = "exit_container"
idle_cleanup.idle_grace = "0s"
"#,
            f.root.join("aw-gateway/work-{session_id}")
        ),
    )
    .unwrap();
    f.cli(&["config", "validate"]).success();
    f
}

fn disposable_fixed() -> Fixture {
    let fixed = Fixture::new("docker");
    let config = fixed.root.join("gateway.toml");
    let disposable = fs::read_to_string(&config)
        .unwrap()
        .replace("stop_when_idle = false", "stop_when_idle = true")
        .replace("remove_on_stop = false", "remove_on_stop = true");
    fs::write(
        config,
        format!(
            r#"{disposable}
idle_cleanup.owner = "gateway"
idle_cleanup.action = "exit_container"
"#
        ),
    )
    .unwrap();
    fixed.cli(&["config", "validate"]).success();
    fixed
}

#[test]
fn an_upload_rejected_by_idle_cleanup_never_starts_the_engine() {
    for (f, session) in [
        (disposable_fixed(), &[][..]),
        (ephemeral(), &["--session-id", "job"][..]),
    ] {
        fs::write(f.host("data"), "source").unwrap();
        let mut command = f.command(&["cp"]);
        command.args(session).arg("data").arg(f.remote("data"));
        f.check(command).failure();
        assert!(!f.root.join("events").exists());
        assert!(!f.guest("data").exists());
    }
}

#[test]
fn an_upload_cannot_claim_retention_if_the_other_session_ends_before_completion() {
    let f = disposable_fixed();
    fs::write(f.guest("file"), "download").unwrap();
    fs::write(f.host("source"), "upload").unwrap();
    let mut reader = pause_after_stream(&f, "send", &["cp", &f.remote("file"), "file"]);
    let mut writer = pause_after_stream(&f, "receive", &["cp", "source", &f.remote("output")]);
    assert_eq!(fs::read(f.guest("output")).unwrap(), b"upload");
    fs::write(f.root.join("release-send"), "").unwrap();
    assert!(reader.wait().success());
    assert!(f.events("stop").is_empty());
    fs::write(f.root.join("release-receive"), "").unwrap();
    assert!(!writer.wait().success());
    f.assert_engine();
    assert_eq!(f.events("guest").len(), 2);
    assert_eq!(f.events("rm").len(), 1);
}

#[test]
fn a_copy_cannot_delete_its_local_endpoint_during_automatic_cleanup() {
    let f = ephemeral();
    let workspace = f.root.join("aw-gateway/work-job");
    fs::create_dir_all(&workspace).unwrap();
    let local = workspace.join("saved");
    let local = local.to_str().unwrap();
    fs::write(local, "keep").unwrap();
    let remote = f.remote("data");
    fs::write(f.guest("data"), "result").unwrap();
    for (src, dst) in [(local, remote.as_str()), (remote.as_str(), local)] {
        f.cli(&["cp", "--session-id", "job", src, dst])
            .failure()
            .stderr(predicates::str::contains("automatic cleanup"));
    }
    assert!(!f.root.join("events").exists());
    assert_eq!(fs::read(local).unwrap(), b"keep");
}

#[test]
fn success_only_workspace_cleanup_depends_on_local_download_verification() {
    for corrupt in [false, true] {
        let f = ephemeral();
        let workspace = f.root.join("aw-gateway/work-job");
        fs::create_dir_all(&workspace).unwrap();
        fs::write(workspace.join("marker"), "keep on failure").unwrap();
        fs::write(f.guest("data"), "original").unwrap();
        if corrupt {
            f.fault("corrupt");
        }
        let result = f.cli(&["cp", "--session-id", "job", &f.remote("data"), "saved"]);
        if corrupt {
            result.failure();
        } else {
            result.success();
        }
        assert_eq!(f.events("guest").len(), 1);
        assert_eq!(workspace.join("marker").exists(), corrupt);
        assert_eq!(f.host("saved").exists(), !corrupt);
    }
}

#[test]
fn interrupt_after_a_filtered_stream_still_refuses_publication() {
    let f = Fixture::new("modal");
    f.cli(&["up", "box", "--session-id", "job"]).success();
    fs::create_dir(f.guest("tree")).unwrap();
    for n in 0..512 {
        fs::write(f.guest(&format!("tree/{n}.tmp")), b"").unwrap();
    }
    let mut child = pause_after_stream(
        &f,
        "send-filtered",
        &[
            "cp",
            "--session-id",
            "job",
            "--exclude",
            "*.tmp",
            &f.remote("tree"),
            "out",
        ],
    );
    // SAFETY: the foreground command remains owned and unreaped.
    assert_eq!(
        unsafe { libc::kill(child.0.id() as libc::pid_t, libc::SIGINT) },
        0
    );
    assert_eq!(child.wait().code(), Some(130));
    assert!(!f.host("out").exists());
    no_staging(&f.host(""));
    assert!(f.events("terminate").is_empty());
    f.cli(&["stop", "box", "--session-id", "job"]).success();
}
