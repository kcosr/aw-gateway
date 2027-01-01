use super::*;
use serde_json::json;
use std::os::fd::FromRawFd;
use std::os::unix::fs::MetadataExt;
use std::time::UNIX_EPOCH;

fn binary() -> Vec<u8> {
    let mut bytes = (0..=255).collect::<Vec<u8>>().repeat(8192);
    bytes.extend_from_slice(b"\0\xffno final newline");
    bytes
}

fn round_trip(engine: &str) {
    let f = Fixture::new(engine);
    let bytes = binary();
    let literal = "quoted ' \" $HOME ; * [π]";
    let remote = f.remote(literal);
    fs::write(f.host("source:input"), &bytes).unwrap();
    fs::write(f.guest(literal), "old").unwrap();
    fs::write(f.host("existing"), "replace me").unwrap();
    f.cli(&["cp", "./source:input", &remote])
        .success()
        .stdout("");
    assert!(fs::read(f.guest(literal)).unwrap() == bytes);
    f.cli(&["cp", "--compress", &remote, "existing"])
        .success()
        .stdout("");
    assert!(fs::read(f.host("existing")).unwrap() == bytes);
    let events = f.events("guest");
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["operation"], "receive");
    assert_eq!(events[0]["encoding"], "none");
    assert_eq!(events[1]["operation"], "send");
    assert_eq!(events[1]["encoding"], "gzip");
    assert_eq!(f.events("exec-rm").len(), 2);
}

#[test]
fn podman_docker_and_colima_use_interactive_binary_exec_with_real_guest_code() {
    for engine in ["podman", "docker", "colima"] {
        round_trip(engine);
    }
}

#[test]
fn small_files_keep_their_contents_and_timestamps_in_both_directions() {
    let f = Fixture::new("podman");
    let source = f.host("tree");
    fs::create_dir(&source).unwrap();
    let modified = UNIX_EPOCH + Duration::new(1_600_000_000, 123_456_789);
    for i in 0..128 {
        let path = source.join(format!("{i}.bin"));
        fs::write(&path, vec![i as u8; i]).unwrap();
        fs::File::open(path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
    }

    let remote = f.remote("tree");
    f.cli(&["cp", "--compress", "tree", &remote]).success();
    f.cli(&["cp", &remote, "returned"]).success();
    for tree in [f.guest("tree"), f.host("returned")] {
        for i in 0..128 {
            let path = tree.join(format!("{i}.bin"));
            assert_eq!(fs::read(&path).unwrap(), vec![i as u8; i]);
            assert_eq!(path.metadata().unwrap().modified().unwrap(), modified);
        }
    }
}

#[test]
fn apple_container_obeys_host_preflight_before_the_offline_cli() {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        let version = Command::new("/usr/bin/sw_vers")
            .arg("-productVersion")
            .output()
            .unwrap();
        let major = String::from_utf8_lossy(&version.stdout)
            .trim()
            .split('.')
            .next()
            .unwrap()
            .parse::<u32>()
            .unwrap();
        if major >= 26 {
            round_trip("apple_container");
            return;
        }
    }
    let f = Fixture::new("apple_container");
    f.cli(&["config", "validate"]).success();
    fs::write(f.host("file"), "data").unwrap();
    f.cli(&["cp", "file", &f.remote("output")]).failure();
    assert!(!f.root.join("events").exists());
}

#[test]
fn a_terminal_caller_does_not_allocate_a_guest_tty_or_translate_binary_bytes() {
    let f = Fixture::new("podman");
    let bytes = binary();
    fs::write(f.host("input"), &bytes).unwrap();
    let mut master = -1;
    let mut slave = -1;
    // SAFETY: openpty receives two writable descriptor slots and no optional
    // parameters. Each returned descriptor has exactly one File owner.
    let (_master, terminal) = unsafe {
        let null = std::ptr::null_mut();
        assert_eq!(
            libc::openpty(&mut master, &mut slave, null, null.cast(), null.cast()),
            0
        );
        (fs::File::from_raw_fd(master), fs::File::from_raw_fd(slave))
    };
    let mut child = Foreground(
        f.command(&["cp", "--compress", "input", &f.remote("output")])
            .stdin(terminal.try_clone().unwrap())
            .stdout(terminal)
            .spawn()
            .unwrap(),
    );
    let status = child.wait();
    f.assert_engine();
    assert!(status.success(), "{status}");
    assert!(fs::read(f.guest("output")).unwrap() == bytes);
}

#[test]
fn modal_requires_a_live_session_and_round_trips_a_tree_with_private_metadata() {
    let f = Fixture::new("modal");
    let source = f.host("tree");
    fs::create_dir_all(source.join("src/empty")).unwrap();
    fs::write(source.join(".hidden"), []).unwrap();
    let script = source.join("src/build");
    fs::write(&script, binary()).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    fs::File::open(&script)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::new(1_600_000_000, 123_456_789))
        .unwrap();
    fs::hard_link(&script, source.join("other")).unwrap();
    let parent = f.remote("incoming/");
    fs::create_dir(f.guest("incoming")).unwrap();
    let upload = ["cp", "--session-id", "job", "--compress", "tree", &parent];
    f.cli(&upload).failure();
    assert!(!f.root.join("events").exists());
    f.cli(&["up", "box", "--session-id", "job"]).success();
    f.cli(&["cp", "tree", &parent]).failure();
    assert!(f.events("exec").is_empty());
    f.cli(&upload).success();
    f.cli(&[
        "cp",
        "--session-id",
        "job",
        &f.remote("incoming/tree"),
        "output",
    ])
    .success();
    for tree in [f.guest("incoming/tree"), f.host("output")] {
        assert!(tree.join("src/empty").is_dir());
        let mode = |file: &Path| file.metadata().unwrap().mode() & 0o7777;
        assert_eq!(mode(&tree), 0o700);
        assert_eq!(mode(&tree.join(".hidden")), 0o600);
        let copy = tree.join("src/build");
        assert_eq!(mode(&copy), 0o700);
        assert!(fs::read(&copy).unwrap() == fs::read(&script).unwrap());
        assert_eq!(
            copy.metadata().unwrap().modified().unwrap(),
            script.metadata().unwrap().modified().unwrap()
        );
        assert_ne!(
            copy.metadata().unwrap().ino(),
            tree.join("other").metadata().unwrap().ino()
        );
    }
    let status = f
        .cli(&["status", "box", "--session-id", "job", "--json"])
        .success();
    let status: Value = serde_json::from_slice(&status.get_output().stdout).unwrap();
    assert_eq!(status["delivery"], "complete");
    assert_eq!(status["command_exit_code"], 0);
    assert_eq!(status["next_action"], "run");
    assert_eq!(f.events("create").len(), 1);
    assert_eq!(f.events("exec").len(), 2);
    assert!(f.events("terminate").is_empty());
    f.cli(&["stop", "box", "--session-id", "job"]).success();
    f.cli(&upload).failure();
    assert_eq!(f.events("exec").len(), 2);
    assert_eq!(f.events("create").len(), 1);
}

#[test]
fn modal_build_reuses_the_selected_vm_across_failed_build_and_menu_edits() {
    for compressed_upload in [true, false] {
        let f = Fixture::new("modal");
        let config = f.root.join("gateway.toml");
        let menu = fs::read_to_string(&config).unwrap().replace(
            "cpu = 0.25\nmemory_mib = 512",
            r#"cpu = "{var.cpu}"
cpu_limit = 16
memory_mib = "{var.memory}"
memory_limit_mib = 32768
[targets.box.vars]
cpu = { type = "enum", values = ["4", "8"], required = true }
memory = { type = "enum", values = ["8192", "16384"], required = true }"#,
        );
        fs::write(&config, &menu).unwrap();
        let up = ["up", "box", "--session-id", "job"];
        f.cli(&up).failure();
        assert!(!f.root.join("events").exists());
        f.cli(&[&up[..], &["--var=cpu=8", "--var", "memory=16384"]].concat())
            .success();
        let source = b"build input\xff\0";
        fs::create_dir(f.host("src")).unwrap();
        fs::write(f.host("src/input"), source).unwrap();
        let remote = f.remote("src");
        let artifact = f.remote("src/output");
        let mut upload = vec!["cp", "--session-id", "job", "src", &remote];
        let mut download = vec!["cp", "--session-id", "job", &artifact, "output"];
        if compressed_upload {
            upload.push("--compress");
        } else {
            download.push("--compress");
        }
        f.cli(&[&upload[..], &["--var=cpu=8"]].concat()).failure();
        f.cli(&upload).success().stdout("");
        let run = |command| f.cli(&["run", "box", "--session-id", "job", "--", command]);
        run("build-fail").code(7);
        assert!(!f.guest("src/output").exists());
        run("build").success();

        let edited = menu.replace(", \"8\"", "").replace(", \"16384\"", "");
        fs::write(config, edited).unwrap();
        f.cli(&up).success();
        f.cli(&download).success().stdout("");
        assert_eq!(
            fs::read(f.host("output")).unwrap(),
            [b"built:".as_slice(), source].concat()
        );
        let result = f
            .cli(&["status", "box", "--session-id", "job", "--json"])
            .success();
        let status: Value = serde_json::from_slice(&result.get_output().stdout).unwrap();
        assert_eq!(status["target_vars"], json!({"cpu":"8","memory":"16384"}));
        assert_eq!(
            status["resources"],
            json!({
                "cpu":8,"cpu_limit":16,"memory_mib":16384,"memory_limit_mib":32768
            })
        );
        f.cli(&["stop", "box", "--session-id", "job"]).success();
        let creates = f.events("create");
        assert_eq!(creates.len(), 1);
        assert_eq!(
            creates[0]["resources"],
            json!({
                "cpu_milli":8000,"cpu_limit_milli":16000,"memory_mib":16384,"memory_limit_mib":32768
            })
        );
        assert_eq!(f.events("exec").len(), 4);
        assert_eq!(f.events("terminate").len(), 1);
    }
}
