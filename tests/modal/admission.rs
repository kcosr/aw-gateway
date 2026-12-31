use super::*;

#[test]
fn discovery_and_rejections_do_not_touch_the_provider() {
    let f = Fixture::new();
    fs::remove_file(f.path("profile.toml")).unwrap();
    f.invoke(&["config", "validate"]).success();
    let target = f.json(&["targets"]);
    assert_eq!(target[0]["target"], "builder");
    assert_eq!(target[0]["kind"], "modal");
    assert_eq!(target[0]["default"], false);
    assert!(target[0].get("container").is_none());
    assert_eq!(f.json(&["launches"])[0]["name"], "compile");
    assert_eq!(f.json(&["launch", "show", "compile"])["target"], "builder");
    f.invoke(&["show-default"]).success().stdout("no default\n");
    assert_eq!(f.json(&["status", "--all"]), json!([]));

    for args in [
        &["up"][..],
        &["up", "im-Example"],
        &["set-default", "builder"],
        &["set-default", "im-Example"],
        &["run", "--session-id", "job", "--", "echo"],
        &["run", "builder", "--", "echo"],
        &[
            "run",
            "builder",
            "--session-id",
            "job",
            "--cwd",
            "../etc",
            "--",
            "echo",
        ],
        &["launch", "compile"],
        &[
            "launch",
            "compile",
            "--session-id",
            "job",
            "--var",
            "profile=bad",
        ],
        &["status", "builder"],
        &["stop", "builder"],
        &["remove", "builder"],
        &["connect", "builder", "--session-id", "job"],
        &["shell", "builder", "--session-id", "job"],
        &["add-container-key", "builder"],
        &["client-config", "builder"],
        &["client-bundle", "builder"],
        &["--context", "unknown=x", "up", "builder"],
        &["--context", "tenant=UPPERCASE", "up", "builder"],
        &[
            "--context",
            "tenant=a",
            "--context",
            "tenant=a",
            "up",
            "builder",
        ],
    ] {
        f.invoke(args).failure();
    }
    for bad_id in ["", ".", "..", "x/y", &"a".repeat(65)] {
        f.invoke(&["up", "builder", "--session-id", bad_id])
            .failure();
    }
    f.change("tenant.required = false", "tenant.required = true");
    f.invoke(UP).failure();
    assert!(!f.path("invoked").exists());
    assert!(f.state().is_empty());
}

#[test]
fn modal_only_discovery_ignores_a_saved_container_default() {
    let f = Fixture::new();
    fs::create_dir_all(f.path("cfg/aw-gateway")).unwrap();
    let saved = f.path("cfg/aw-gateway/default-target");
    fs::write(&saved, "old-local\n").unwrap();
    f.invoke(&["show-default"]).success().stdout("no default\n");
    let targets = f.json(&["targets"]);
    assert_eq!(targets.as_array().unwrap().len(), 1);
    assert_eq!(targets[0]["target"], "builder");
    assert_eq!(targets[0]["default"], false);
    f.invoke(&["up"]).failure();
    assert_eq!(fs::read_to_string(saved).unwrap(), "old-local\n");
    assert!(!f.path("invoked").exists());
    assert!(f.state().is_empty());
}

#[test]
fn mount_overlap_blocks_new_work_without_stranding_a_live_workspace() {
    let f = Fixture::new();
    f.invoke(UP).success();
    f.change(
        "[modal]",
        r#"
[targets.default]
image = "local/example"
mode = "fixed"
name = "private-container"
container_mounts = [{ source = "{state_dir}/modal/private-canary", target = "/input", mode = "ro" }]
[modal]"#,
    );
    let events = fs::read(f.path("events")).unwrap();
    let before = f.state();
    let denied = f.with_json(UP).failure();
    for failure in [
        &denied,
        &f.invoke(RUN).failure(),
        &f.invoke(&["config", "validate"]).failure(),
    ] {
        for bytes in [&failure.get_output().stdout, &failure.get_output().stderr] {
            let text = String::from_utf8_lossy(bytes);
            for private in [
                "private-container",
                "private-canary",
                "profile.toml",
                f.dir.path().to_str().unwrap(),
            ] {
                assert!(!text.contains(private), "{text}");
            }
        }
    }
    assert_eq!(parse(denied)["reason"], "mount_overlap");
    assert_eq!(events, fs::read(f.path("events")).unwrap());
    assert_eq!(before, f.state());
    assert_eq!(f.json(STATUS)["status"], "ready");
    assert_eq!(
        f.json(&["reconcile", "builder"])["results"][0]["decision"],
        "preserved"
    );
    f.invoke(STOP).success();
    assert_eq!(f.json(STATUS)["status"], "terminated");
    assert_eq!(f.events("terminate").len(), 1);
}

#[test]
fn mixed_config_keeps_local_defaults_and_ssh_cannot_select_or_discover_modal() {
    let f = Fixture::menu();
    f.change(
        "[modal]",
        r#"
[targets.default]
image = "local/example"
mode = "fixed"
name = "local"
[launches.shell]
target = "default"
command = ["sh"]
[modal]"#,
    );
    f.invoke(&["show-default"]).success().stdout("default\n");
    let local = f.json(&["targets"]);
    let targets = local.as_array().unwrap();
    assert_eq!(targets.len(), 2);
    let container = targets.iter().find(|t| t["target"] == "default").unwrap();
    for key in ["vars", "resources", "resource_vars"] {
        assert!(container.get(key).is_none());
    }
    let ssh = |command: &str| {
        let mut cmd = f.command(&[]);
        cmd.env("SSH_ORIGINAL_COMMAND", command);
        f.check(cmd, vec![])
    };
    for (command, key, expected) in [
        ("targets --json", "target", "default"),
        ("launches --json", "name", "shell"),
    ] {
        let result = ssh(command).success();
        let data: Value = serde_json::from_slice(&result.get_output().stdout).unwrap();
        assert_eq!(data.as_array().unwrap().len(), 1);
        assert_eq!(data[0][key], expected);
        if key == "target" {
            assert_eq!(&data[0], container);
        }
    }
    for command in ["up --var=cpu=8", "up --var cpu=8", "up builder --var=cpu=8"] {
        ssh(command)
            .failure()
            .stderr(predicates::str::contains("--var"));
    }
    for command in [
        "up builder",
        "launch show compile --json",
        "launch compile --session-id job",
        "run builder --session-id job -- echo",
        "stop builder --session-id job",
        "remove builder --session-id job",
        "set-default builder",
        "client-config builder",
    ] {
        ssh(command).failure();
    }
    fs::create_dir_all(f.path("cfg/aw-gateway")).unwrap();
    fs::write(f.path("cfg/aw-gateway/default-target"), "builder\n").unwrap();
    f.invoke(&["up"]).failure();
    ssh("run --session-id job -- echo").failure();
    assert!(!f.path("invoked").exists());
    assert!(f.state().is_empty());
}

#[test]
fn preflight_requires_a_trusted_helper_and_private_profile() {
    for (name, mode) in [("profile.toml", 0o644), ("helper", 0o777)] {
        let f = Fixture::new();
        fs::set_permissions(f.path(name), fs::Permissions::from_mode(mode)).unwrap();
        f.invoke(UP).failure();
        assert!(!f.path("invoked").exists());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn the_helper_receives_no_unrelated_file_descriptors() {
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;

    let f = Fixture::new();
    let unrelated = fs::File::open(f.path("gateway.toml")).unwrap();
    let fd = unrelated.as_raw_fd();
    let mut command = f.command(UP);
    // SAFETY: fcntl is async-signal-safe. Change flags only after fork, in
    // the CLI child, and keep the file open until that process has started.
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    // helper.py asserts that only stdio and the four protocol FDs remain.
    f.check(command, vec![]).success();
    drop(unrelated);
}

#[test]
fn explicit_proxy_and_ca_are_bound_to_the_isolated_helper() {
    let f = Fixture::new();
    let ca = f.path("ca.pem");
    fs::write(&ca, "synthetic issuer").unwrap();
    let ca = ca.canonicalize().unwrap();
    f.change(
        "[modal]",
        &format!("[modal]\nproxy_url = \"http://proxy.example.test:8443\"\nca_file = {ca:?}"),
    );
    f.invoke(UP).success();
    f.invoke(RUN).success();
    assert_eq!(f.events("exec")[0]["body"]["env"], json!({}));
}

#[test]
fn an_explicit_launch_has_typed_arguments_and_no_host_or_container_defaults() {
    let f = Fixture::new();
    f.change(
        "[launches.compile]",
        r#"
[launch_defaults]
env = { LOCAL_ONLY = "stay-here" }
[launches.compile]"#,
    );
    f.invoke(UP).success();
    f.invoke(&[
        "launch",
        "compile",
        "--session-id=job",
        "--var",
        "profile=release",
        "--",
        "--feature",
        "two words",
        "$HOME",
        "argument-canary",
    ])
    .success();
    let execs = f.events("exec");
    assert_eq!(execs.len(), 1);
    let body = &execs[0]["body"];
    assert_eq!(body["env"], json!({"BUILD_PROFILE":"release"}));
    assert_eq!(body["cwd"], "/work/out");
    assert_eq!(
        body["argv"],
        json!([
            "build",
            "--profile",
            "release",
            "--feature",
            "two words",
            "$HOME",
            "argument-canary"
        ])
    );
    let mut stored = f.state();
    snapshot(&f.path("logs"), &mut stored);
    assert!(!stored.is_empty());
    for bytes in stored.values() {
        assert_private(bytes);
        assert!(!String::from_utf8_lossy(bytes).contains("argument-canary"));
    }
}
