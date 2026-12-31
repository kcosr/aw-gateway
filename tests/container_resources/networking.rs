use super::*;
use predicates::str::contains;

const NETWORK: &str = "io.aw-gateway.network-enabled";
const OFF: &str = "network_enabled = false";
const ON: &str = "network_enabled = true";

#[test]
fn native_network_selector_precedes_raw_options_and_survives_restart() {
    for kind in ENGINES {
        for enabled in [false, true] {
            let f = Fixture::new(
                kind,
                &format!(
                    r#"network_enabled = {enabled}
runtime.extra_run_args = ["--memory", "256m"]"#
                ),
            );
            f.cli(RUN).success();
            let args = &f.events("run")[0];
            let selector = args.iter().position(|arg| arg == "--network");
            if enabled {
                assert!(selector.is_none());
            } else {
                let index = selector.unwrap();
                assert_eq!(args[index + 1], "none");
                assert!(index < args.iter().position(|arg| arg == "--memory").unwrap());
            }
            assert_eq!(
                f.container()["Config"]["Labels"][NETWORK],
                enabled.to_string()
            );
            f.cli(RUN).success();
            f.cli(&["stop", "build"]).success();
            f.cli(RUN).success();
            assert_eq!(f.count("guest"), 3);
            assert_eq!(f.count("run"), 1);
            assert_eq!(f.count("start"), 1);
            assert_eq!(f.count("info"), 0);
        }
    }
}

#[test]
fn omitted_network_preserves_raw_mode_without_adopting_it_on_opt_in() {
    let raw = r#"runtime.extra_run_args = ["--network", "none"]"#;
    let f = Fixture::new("docker", raw);
    f.cli(RUN).success();
    assert_eq!(f.count("inspect"), 2);
    assert!(f.container()["Config"]["Labels"].get(NETWORK).is_none());
    assert_eq!(f.container()["HostConfig"]["NetworkMode"], "none");
    f.change(raw, OFF);
    f.cli(RUN).failure().stderr(contains("network_enabled"));
    f.cli(&["remove", "build"]).success();
    f.cli(RUN).success();
    f.change(OFF, raw);
    f.cli(RUN).success();
    assert_eq!(f.count("run"), 2);
}

#[test]
fn changed_policy_and_damaged_evidence_preserve_inspection_and_teardown() {
    for (before, after) in [(ON, OFF), (OFF, ON)] {
        let f = Fixture::new("podman", before);
        f.cli(&["up", "build"]).success();
        f.change(before, after);
        f.cli(RUN).failure().stderr(contains("remove and recreate"));
        assert_eq!(f.json(&["status", "build"])["status"], "container-running");
        assert_eq!(f.count("stop"), 0);
        f.cli(&["stop", "build"]).success();
        f.cli(RUN).failure();
        f.change(after, before);
        f.edit(|c| c["HostConfig"]["NetworkMode"] = json!(["private-canary"]));
        f.cli(RUN).failure().stderr(contains("network_enabled"));
        assert_eq!(f.count("start"), 0);
        assert_eq!(f.count("guest"), 0);
        assert_eq!(f.inventory()["status"], "stopped");
        f.cli(&["reconcile", "build"]).success();
        f.cli(&["remove", "build"]).success();
    }
}

#[test]
fn rendered_network_flags_are_rejected_before_setup() {
    for (arg, name) in [
        ("--{container_name}=host", "net"),
        ("--{container_name}", "network"),
        ("-it{container_name}", "p"),
    ] {
        let f = Fixture::new("docker", OFF);
        f.change(
            "name = \"builder\"",
            &format!("name = \"{name}\"\nruntime.extra_run_args = [\"{arg}\"]"),
        );
        f.cli(&["config", "validate"]).success();
        f.cli(RUN).failure().stderr(contains("network_enabled"));
        assert_eq!(f.count("run"), 0);
        assert!(!f.path("aw-gateway/work").exists());
    }
    let f = Fixture::new(
        "podman",
        "network_enabled = true\nruntime.extra_run_args = [\"--net=none\"]",
    );
    f.cli(&["config", "validate"])
        .failure()
        .stderr(contains("network_enabled"));
}

#[test]
fn verification_rolls_back_our_start_and_leaves_a_racing_guest_alone() {
    let f = Fixture::new("docker", OFF);
    f.fault("ignored-network");
    f.cli(RUN).failure().stderr(contains("network_enabled"));
    assert_eq!(f.count("stop"), 1);
    assert_eq!(f.count("guest"), 0);
    f.cli(&["remove", "build"]).success();

    let f = Fixture::ephemeral(true);
    f.change(MENU, OFF);
    let session = ["--session-id", "job"];
    f.cli(&[&["up", "build"][..], &session].concat()).success();
    f.fault("changed-network");
    f.cli(&["run", "build", "--session-id", "job", "--", "work"])
        .failure()
        .stderr(contains("network_enabled"));
    assert_eq!(f.count("guest"), 0);
    assert_eq!(f.count("stop"), 0);
    assert_eq!(f.count("rm"), 0);
    assert!(f.path("aw-gateway/work-job").exists());
}

#[test]
fn offline_copy_and_launch_share_resource_admission() {
    let f = Fixture::new("colima", &format!("{OFF}\n{MENU}"));
    fs::write(f.path("input"), b"artifact\0\xff").unwrap();
    let remote = format!("build:{}", f.path("guest/file").display());
    f.cli(&["cp", "input", &remote]).success();
    f.cli(&["launch", "compile"]).success();
    f.cli(&["cp", &remote, "output"]).success();
    assert_eq!(fs::read(f.path("output")).unwrap(), b"artifact\0\xff");
    assert_eq!(f.count("run"), 1);
    assert_eq!(f.count("info"), 1);
    f.change(OFF, ON);
    f.cli(&["cp", &remote, "other"])
        .failure()
        .stderr(contains("network_enabled"));
    assert_eq!(f.count("guest"), 3);
}
