use super::*;
use predicates::str::contains;

#[test]
fn unsupported_engines_refuse_before_workspace_setup_and_before_restart() {
    for kind in ENGINES {
        let f = Fixture::new(kind, MENU);
        f.fault("unsupported");
        f.cli(RUN).failure();
        assert_eq!(f.count("info"), 1);
        assert_eq!(f.count("run"), 0);
        assert!(!f.path("aw-gateway/work").exists());
        f.fault("");
        selected(&f.json(UP));
        f.fault("unsupported");
        f.cli(RUN).success();
        assert_eq!(f.count("info"), 2);
        f.cli(&["stop", "build"]).success();
        let stopped = f.container();
        f.cli(RUN).failure();
        assert_eq!(f.count("info"), 3);
        assert_eq!(f.count("start"), 0);
        assert_eq!(f.container(), stopped);
        f.cli(&["remove", "build"]).success();
        assert_eq!(f.count("info"), 3);
    }
}

#[test]
fn only_the_requested_dimension_requires_support_and_verification() {
    for (kind, limits, disabled, expected, label) in [
        (
            "docker",
            "resources.cpu_limit = 0.125",
            "no-memory",
            json!({"cpu_limit":0.125, "memory_limit_mib":null}),
            "1:125:-:-:-",
        ),
        (
            "podman",
            "resources.memory_limit_mib = 256",
            "no-cpu",
            json!({"cpu_limit":null,"memory_limit_mib":256}),
            "1:-:256:-:-",
        ),
    ] {
        let f = Fixture::new(kind, limits);
        f.fault(disabled);
        let up = f.json(&["up", "build"]);
        assert_eq!(up["resources"], expected);
        assert_eq!(up["target_vars"], json!({}));
        assert_eq!(f.container()["Config"]["Labels"][LABEL], label);
        f.edit(|container| {
            let native = &mut container["HostConfig"];
            if disabled == "no-memory" {
                assert_eq!(native["Memory"], 0);
                native["Memory"] = json!(123_456_789);
            } else {
                assert_eq!(native["CpuQuota"], 0);
                native["NanoCpus"] = json!(4_000_000_000u64);
            }
        });
        f.cli(RUN).success();
        let status = f.json(&["status", "build"]);
        assert!(status.get("resource_error").is_none());
        assert_eq!(status["resources"], expected);
    }
}

#[test]
fn a_failed_post_start_check_rolls_back_before_hooks_or_work() {
    for fault in [
        "ignored-memory",
        "missing-evidence",
        "missing-record",
        "substitution",
    ] {
        let f = Fixture::new("docker", MENU);
        f.change(
            "[launches.compile]",
            r#"
[[targets.build.lifecycle_steps]]
phase = "post_start_host"
name = "mark-ready"
command = ["/usr/bin/touch", "{workspace}/admitted"]
[launches.compile]"#,
        );
        f.change("default = \"2\"", "default = \"1.25\"");
        f.fault(fault);
        f.cli(RUN).failure().stderr(contains("remove"));
        assert!(!f.path("aw-gateway/work/admitted").exists());
        assert_eq!(f.count("run"), 1);
        assert_eq!(f.count("stop"), 1);
        assert_eq!(f.count("guest"), 0);
        assert_eq!(f.container()["State"]["Running"], false);
        f.cli(&["remove", "build"]).success();
        assert!(!f.path("container").exists());
    }
}

#[test]
fn a_failed_restart_verification_stops_only_the_restarted_instance() {
    let f = Fixture::new("colima", MENU);
    f.cli(UP).success();
    f.cli(&["stop", "build"]).success();
    f.fault("ignored-memory");
    f.cli(RUN).failure();
    assert_eq!(f.count("start"), 1);
    assert_eq!(f.count("stop"), 2);
    assert_eq!(f.count("guest"), 0);
    let status = f.json(&["status", "build"]);
    assert_eq!(status["status"], "not-running");
    assert_eq!(status["resource_error"], "limit_mismatch");
    selected(&status);
}

#[test]
fn native_mismatches_block_new_work_and_never_block_administration() {
    let f = Fixture::new("podman", MENU);
    f.cli(UP).success();
    let host = f.container()["HostConfig"].clone();
    for (name, value) in [
        ("Cgroups", json!("disabled")),
        ("Memory", json!({"malformed":"private-canary"})),
        ("CpuPeriod", json!(0)),
        ("NanoCpus", json!(2_000_000_000)),
    ] {
        f.edit(|container| {
            container["HostConfig"] = host.clone();
            container["HostConfig"][name] = value;
        });
        f.cli(RUN).failure();
        let status = f.json(&["status", "build"]);
        assert_eq!(status["resource_error"], "limit_mismatch");
        assert_eq!(status["status"], "container-running");
        selected(&status);
        let row = f.inventory();
        selected(&row);
        assert!(row.get("resource_error").is_none());
    }
    assert_eq!(f.count("stop"), 0);
    assert_eq!(f.count("guest"), 0);
    f.cli(&["reconcile", "build"]).success();
    f.cli(&["stop", "build"]).success();
    f.cli(&["remove", "build"]).success();
    assert_eq!(f.count("info"), 1);
}

#[test]
fn status_prioritizes_invalid_records_over_native_and_policy_drift() {
    let f = Fixture::new("docker", MENU);
    f.cli(UP).success();
    f.change("memory_limit_mib = 512", "memory_limit_mib = 1024");
    f.edit(|container| container["HostConfig"]["Memory"] = json!(0));
    assert_eq!(
        f.json(&["status", "build"])["resource_error"],
        "limit_mismatch"
    );
    // Docker's list format flattens labels into a comma-separated string.
    // Its parser must preserve invalid whitespace for the strict reader.
    for malformed in ["1:1250:512:cores:- ", "1:01250:512:private-canary:-"] {
        f.edit(|container| container["Config"]["Labels"][LABEL] = json!(malformed));
        for status in [f.json(&["status", "build"]), f.inventory()] {
            assert_eq!(status["resource_error"], "invalid_record", "{status}");
            no_plan(&status);
        }
    }
    f.cli(RUN).failure();
    assert_eq!(f.count("stop"), 0);
    f.cli(&["stop", "build"]).success();
    f.cli(&["remove", "build"]).success();
}

#[test]
fn inherited_cgroup_blocks_reuse_without_stopping_the_container() {
    let f = Fixture::new("podman", MENU);
    f.cli(UP).success();
    f.edit(|c| c["State"]["CgroupPath"] = json!("/user.slice/runner"));
    let running = f.container();
    for args in [UP, RUN] {
        f.cli(args)
            .failure()
            .stderr(contains("dedicated container cgroup"));
    }
    let status = f.json(&["status", "build"]);
    assert_eq!(status["status"], "container-running");
    assert_eq!(status["resource_error"], "limit_mismatch");
    selected(&status);
    assert_eq!(f.container(), running);
    assert_eq!(f.count("info"), 1);
    assert_eq!(f.count("guest"), 0);
    assert_eq!(f.count("stop"), 0);
    f.cli(&["reconcile", "build"]).success();
    f.cli(&["stop", "build"]).success();
    let stopped = f.json(&["status", "build"]);
    assert_eq!(stopped["status"], "not-running");
    assert!(stopped.get("resource_error").is_none());
    f.cli(&["remove", "build"]).success();
}

#[test]
fn inherited_cgroup_rolls_back_create_and_restart_before_work() {
    let f = Fixture::new("podman", "resources.memory_limit_mib = 512");
    f.change(
        "[launches.compile]",
        r#"
[[targets.build.lifecycle_steps]]
phase = "post_start_host"
name = "mark-ready"
command = ["/usr/bin/touch", "{workspace}/admitted"]
[launches.compile]"#,
    );
    f.fault("inherited-cgroup");
    for stops in 1..=2 {
        f.cli(RUN)
            .failure()
            .stderr(contains("dedicated container cgroup"));
        assert!(!f.path("aw-gateway/work/admitted").exists());
        assert_eq!(f.count("guest"), 0);
        assert_eq!(f.count("stop"), stops);
        assert_eq!(f.container()["State"]["Running"], false);
    }
    assert_eq!(f.count("run"), 1);
    assert_eq!(f.count("start"), 1);
    f.fault("");
    f.cli(RUN).success();
    assert!(f.path("aw-gateway/work/admitted").exists());
    assert_eq!(f.count("guest"), 1);
}
