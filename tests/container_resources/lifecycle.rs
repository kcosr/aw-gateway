use super::*;

#[test]
fn each_engine_creates_reuses_and_restarts_with_the_recorded_selection() {
    for kind in ENGINES {
        let f = Fixture::new(kind, MENU);
        selected(&f.json(UP));
        let container = f.container();
        assert_eq!(container["Config"]["Labels"][LABEL], "1:1250:512:cores:-");
        let args = &f.events("run")[0];
        // A flag after the image is passed to the guest entrypoint.
        let image = args
            .iter()
            .position(|s| {
                matches!(
                    s.as_str(),
                    "test/worker:latest" | "localhost/test/worker:latest"
                )
            })
            .unwrap();
        let flag = |name: &str| {
            args[..image]
                .windows(2)
                .filter(|p| p[0] == name)
                .map(|p| p[1].as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(flag("--memory"), ["512m"]);
        if kind == "podman" {
            assert_eq!(flag("--cpu-period"), ["100000"]);
            assert_eq!(flag("--cpu-quota"), ["125000"]);
            assert!(flag("--cpus").is_empty());
        } else {
            assert_eq!(flag("--cpus"), ["1.25"]);
            assert!(flag("--cpu-period").is_empty());
            assert!(flag("--cpu-quota").is_empty());
        }
        f.cli(&["up", "build", "--var=cores=2"]).failure();
        selected(&f.json(&["up", "build"]));
        selected(&f.json(&["status", "build"]));
        selected(&f.inventory());
        assert_eq!(f.container(), container);
        assert_eq!(f.count("info"), 1);
        assert_eq!(f.count("stop"), 0);
        f.cli(&["stop", "build"]).success();
        let stopped = f.json(&["status", "build"]);
        assert_eq!(stopped["status"], "not-running");
        selected(&stopped);
        let row = f.inventory();
        assert_eq!(row["status"], "stopped");
        selected(&row);
        f.cli(&["up", "build", "--var=cores=2"]).failure();
        assert_eq!(f.count("info"), 1);
        selected(&f.json(&["up", "build"]));
        assert_eq!(f.count("info"), 2);
        assert_eq!(f.count("start"), 1);
        assert_eq!(f.count("run"), 1);
    }
}

#[test]
fn a_withdrawn_choice_points_to_the_saved_selection_without_an_engine_call() {
    let f = Fixture::new("docker", MENU);
    selected(&f.json(UP));
    f.change(r#"["1.25", "2"]"#, r#"["2"]"#);
    let inspections = f.count("inspect");
    f.cli(UP)
        .failure()
        .stderr(predicates::str::contains("status --json"));
    assert_eq!(f.count("inspect"), inspections);
    let status = f.json(&["status", "build"]);
    selected(&status);
    assert_eq!(status["resource_error"], "policy_changed");
}

#[test]
fn menu_changes_guard_the_instance_but_leave_inspection_and_teardown_available() {
    let f = Fixture::new("docker", MENU);
    let initial = f.json(&["up", "build"]);
    assert_eq!(initial["target_vars"], json!({"cores":"2"}));
    f.change("default = \"2\"", "default = \"1.25\"");
    let reused = f.json(&["up", "build"]);
    assert_eq!(reused["resources"], initial["resources"]);
    let before = f.container();
    for (old, new) in [
        ("[\"1.25\", \"2\"]", "[\"1.25\"]"),
        ("memory_limit_mib = 512", "memory_limit_mib = 1024"),
    ] {
        f.change(old, new);
        f.cli(RUN).failure();
        let status = f.json(&["status", "build"]);
        assert_eq!(status["resource_error"], "policy_changed");
        assert_eq!(status["resources"], initial["resources"]);
        assert!(f.inventory().get("resource_error").is_none());
        assert_eq!(before, f.container());
        f.change(new, old);
    }
    f.change("{var.cores}", "{var.size}");
    f.change("vars.cores", "vars.size");
    f.cli(&["up", "build"]).failure();
    assert_eq!(
        f.json(&["status", "build"])["resource_error"],
        "policy_changed"
    );
    assert_eq!(f.count("guest"), 0);
    f.cli(&["stop", "build"]).success();
    f.cli(&["up", "build"]).failure();
    assert_eq!(f.count("start"), 0);
    f.cli(&["remove", "build"]).success();
    assert_eq!(f.count("info"), 1);
    let fresh = f.json(&["up", "build"]);
    assert_eq!(fresh["target_vars"], json!({"size":"1.25"}));
    assert_eq!(f.count("run"), 2);
}

#[test]
fn withdrawing_the_policy_preserves_the_existing_plan_until_removal() {
    let f = Fixture::new("docker", MENU);
    f.cli(UP).success();
    f.change(MENU, "");
    no_plan(&f.json(&["targets"])[0]);
    f.cli(RUN).success();
    f.cli(&["stop", "build"]).success();
    selected(&f.json(&["up", "build"]));
    selected(&f.json(&["status", "build"]));
    selected(&f.inventory());
    assert_eq!(f.count("info"), 1);
    assert_eq!(f.count("start"), 1);
    f.cli(&["remove", "build"]).success();
    no_plan(&f.json(&["up", "build"]));
}

#[test]
fn an_exit_between_inspects_requires_a_new_probe_before_restarting() {
    let f = Fixture::new("docker", MENU);
    f.cli(UP).success();
    f.fault("exited");
    f.cli(RUN).success();
    assert_eq!(f.count("info"), 2);
    assert_eq!(f.count("start"), 1);
    assert_eq!(f.count("guest"), 1);
    selected(&f.json(&["status", "build"]));
    f.fault("exited-unsupported");
    f.cli(RUN).failure();
    assert_eq!(f.count("info"), 3);
    assert_eq!(f.count("start"), 1);
    assert_eq!(f.count("stop"), 0);
    assert_eq!(f.count("guest"), 1);
    assert_eq!(f.container()["State"]["Running"], false);
}

#[test]
fn admission_races_do_not_run_idle_cleanup_or_take_over_a_different_instance() {
    for fault in ["replaced", "disappeared", "appeared", "changed-limit"] {
        let f = Fixture::new("docker", MENU);
        f.change("stop_when_idle = false", IDLE);
        f.change("remove_on_stop = false", "remove_on_stop = true");
        f.cli(UP).success();
        if fault == "appeared" {
            fs::rename(f.path("container"), f.path("next-instance")).unwrap();
        }
        f.fault(fault);
        f.cli(RUN).failure();
        assert_eq!(f.count("run"), 1, "{fault}");
        for action in ["start", "stop", "rm", "guest"] {
            assert_eq!(f.count(action), 0, "{fault} {action}");
        }
        assert_eq!(f.path("container").exists(), fault != "disappeared");
        // Check the marker on disk before status has a chance to ignore a
        // dead process or clean up a stale entry.
        let markers = f.path("aw-gateway/work/.aw/containers/builder/sessions");
        assert!(fs::read_dir(markers).unwrap().next().is_none(), "{fault}");
        assert_eq!(f.json(&["status", "build"])["active_sessions"], 0);
    }
}

#[test]
fn native_drift_during_admission_never_erases_a_disposable_workspace() {
    let f = Fixture::ephemeral(true);
    f.change(
        "[launches.compile]",
        "workspace.cleanup = \"always\"\n[launches.compile]",
    );
    f.cli(&[UP, &["--session-id", "job"]].concat()).success();
    let keep = f.path("aw-gateway/work-job/retained");
    fs::write(&keep, "source").unwrap();
    f.fault("changed-limit");
    let run = ["run", "build", "--session-id", "job", "--", "work"];
    f.cli(&run).failure();
    f.cli(&run).failure();
    assert_eq!(fs::read(keep).unwrap(), b"source");
    assert_eq!(f.count("guest"), 0);
    assert_eq!(f.count("stop"), 0);
    assert_eq!(f.count("rm"), 0);
    let status = f.json(&["status", "build", "--session-id", "job"]);
    assert_eq!(status["active_sessions"], 0);
    assert_eq!(status["resource_error"], "limit_mismatch");
    selected(&status);
}
