use super::*;
use predicates::str::contains;

#[test]
fn local_discovery_and_invalid_overrides_never_contact_the_engine() {
    let f = Fixture::new("docker", MENU);
    let target = &f.json(&["targets"])[0];
    assert_eq!(target["target"], "build");
    assert_eq!(target["default"], true);
    assert_eq!(
        target["resources"],
        json!({"cpu_limit":2,"memory_limit_mib":512})
    );
    assert_eq!(target["resource_vars"], json!({"cpu_limit":"cores"}));
    assert_eq!(
        target["vars"],
        json!({"cores":{
            "type":"enum", "values":["1.25","2"], "default":"2", "required":false
        }})
    );
    f.cli(&["targets"]).success().stdout(contains("512"));
    f.change("default = \"2\"", "required = true");
    assert_eq!(
        f.json(&["targets"])[0]["resources"],
        json!({"cpu_limit":null,"memory_limit_mib":512})
    );
    f.cli(&["set-default", "build"]).success();
    for args in [
        &["up", "--var=cores=2"][..],
        &["up", "test/worker", "--var=cores=2"],
        &["up", "build", "--var", "cores=2.0"],
        &["up", "build", "--var", "cores=private-canary"],
        &["up", "build", "--var", "unknown=2"],
        &["up", "build", "--var=cores=2", "--var", "cores=2"],
    ] {
        f.cli(args).failure();
    }
    assert!(!f.path("events").exists());
    assert!(!f.path("aw-gateway/work").exists());
}

#[test]
fn both_menu_bindings_survive_inventory_and_partial_assertions() {
    let f = Fixture::new("docker", MENU);
    f.change(
        "resources.memory_limit_mib = 512",
        r#"resources.memory_limit_mib = "{var.ram.size}"
vars."ram.size" = { type = "enum", values = ["512", "1024"], required = true }"#,
    );
    let up = f.json(&[UP, &["--var", "ram.size=1024"]].concat());
    assert_eq!(
        up["target_vars"],
        json!({"cores":"1.25", "ram.size":"1024"})
    );
    assert_eq!(
        up["resources"],
        json!({"cpu_limit":1.25,"memory_limit_mib":1024})
    );
    assert_eq!(
        f.container()["Config"]["Labels"][LABEL],
        "1:1250:1024:cores:ram.size"
    );
    assert_eq!(f.inventory()["target_vars"], up["target_vars"]);
    assert_eq!(f.json(UP)["resources"], up["resources"]);
    f.cli(&["up", "build", "--var=ram.size=512"]).failure();
    assert_eq!(f.count("run"), 1);
    assert_eq!(f.count("info"), 1);
}

#[test]
fn a_conflict_after_runtime_arg_rendering_fails_before_setup() {
    let f = Fixture::new("docker", MENU);
    f.change(
        r#"name = "builder""#,
        r#"name = "cpus"
runtime.extra_run_args = ["--{container_name}", "1.25"]"#,
    );
    f.cli(&["config", "validate"]).success();
    f.cli(&["up", "build"])
        .failure()
        .stderr(contains("extra_run_args"));
    assert_eq!(f.count("info"), 0);
    assert_eq!(f.count("run"), 0);
    assert!(!f.path("aw-gateway/work").exists());
}

#[test]
fn required_input_is_checked_on_implicit_creation_but_not_reuse_or_restart() {
    let f = Fixture::ephemeral(false);
    f.change("default = \"2\"", "required = true");
    fs::write(f.path("input"), b"artifact\0\xff").unwrap();
    let remote = format!("build:{}", f.path("guest/file").display());
    let upload = ["cp", "--session-id", "job", "--compress", "input", &remote];
    let launch = ["launch", "compile", "--session-id", "job", "--var=cores=2"];
    let run = [
        "run",
        "build",
        "--session-id",
        "job",
        "--",
        "work",
        "--var=cores=2",
    ];
    for args in [&upload[..], &launch, &run] {
        f.cli(args).failure().stderr(contains("cores"));
    }
    assert_eq!(f.count("inspect"), 3);
    assert_eq!(f.count("run"), 0);
    assert_eq!(f.count("info"), 0);
    assert!(!f.path("aw-gateway/work-job").exists());
    assert!(!f.path("guest/file").exists());

    selected(&f.json(&["up", "--var", "cores=1.25", "build", "--session-id", "job"]));
    f.cli(&upload).success();
    f.cli(&launch).success();
    f.cli(&run).success();
    f.cli(&["cp", "--session-id", "job", &remote, "output"])
        .success();
    assert_eq!(fs::read(f.path("output")).unwrap(), b"artifact\0\xff");
    assert_eq!(
        f.events("guest"),
        vec![
            vec!["copy"],
            vec!["compile", "2"],
            vec!["work", "--var=cores=2"],
            vec!["copy"],
        ]
    );
    assert_eq!(f.count("run"), 1);
    assert_eq!(f.count("start"), 3);
    assert_eq!(f.count("info"), 4);
    assert_eq!(f.count("rm"), 0);
    let status = f.json(&["status", "build", "--session-id", "job"]);
    assert_eq!(status["status"], "not-running");
    selected(&status);
    selected(&f.inventory());
}

#[test]
fn removed_ephemeral_instances_use_current_defaults_on_implicit_recreation() {
    let f = Fixture::ephemeral(true);
    let run = ["run", "build", "--session-id", "job", "--", "work"];
    selected(&f.json(&[UP, &["--session-id", "job"]].concat()));
    f.cli(&run).success();
    assert!(!f.path("container").exists());
    f.cli(&run).success();
    assert!(!f.path("container").exists());
    let creations = f.events("run");
    assert_eq!(creations.len(), 2);
    assert!(creations[0].contains(&format!("{LABEL}=1:1250:512:cores:-")));
    assert!(creations[1].contains(&format!("{LABEL}=1:2000:512:cores:-")));
    f.change("default = \"2\"", "required = true");
    f.cli(&run).failure();
    assert_eq!(f.count("info"), 2);
    assert_eq!(f.count("guest"), 2);
}

#[test]
fn an_unconfigured_target_keeps_raw_engine_flags_and_cannot_be_silently_adopted() {
    let raw = r#"runtime.extra_run_args = ["--cpus", "1.25", "--memory", "512m"]"#;
    let f = Fixture::new("docker", raw);
    no_plan(&f.json(&["targets"])[0]);
    no_plan(&f.json(&["up", "build"]));
    assert_eq!(f.count("inspect"), 2);
    assert_eq!(f.container()["HostConfig"]["NanoCpus"], 1_250_000_000);
    assert!(f.container()["Config"]["Labels"].get(LABEL).is_none());
    no_plan(&f.json(&["up", "build"]));
    assert_eq!(f.count("inspect"), 3);
    assert_eq!(f.count("info"), 0);

    f.change(raw, MENU);
    let before = f.container();
    f.cli(UP).failure();
    f.cli(RUN).failure();
    for item in [f.json(&["status", "build"]), f.inventory()] {
        assert_eq!(item["resource_error"], "missing_record");
        no_plan(&item);
    }
    assert_eq!(before, f.container());
    f.cli(&["stop", "build"]).success();
    f.cli(&["remove", "build"]).success();
    assert_eq!(f.count("info"), 0);
    let absent = f.json(&["status", "build"]);
    no_plan(&absent);
    assert!(absent.get("resource_error").is_none());
}

#[test]
fn one_concurrent_up_wins_without_a_second_creation_or_a_resize() {
    let f = Fixture::new("docker", MENU);
    let gate = std::sync::Barrier::new(2);
    let run = |choice| {
        gate.wait();
        f.cli(&["up", "build", choice])
            .get_output()
            .status
            .success()
    };
    let (first, second) = std::thread::scope(|s| {
        let a = s.spawn(|| run("--var=cores=1.25"));
        let b = run("--var=cores=2");
        (a.join().unwrap(), b)
    });
    assert_ne!(first, second);
    let winner = if first { "1.25" } else { "2" };
    assert_eq!(f.json(&["status", "build"])["target_vars"]["cores"], winner);
    assert_eq!(f.count("run"), 1);
    assert_eq!(f.count("info"), 1);
    assert_eq!(f.count("stop"), 0);
}
