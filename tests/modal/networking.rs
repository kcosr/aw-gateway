use super::*;
use predicates::str::contains;

#[test]
fn blocked_default_keeps_the_existing_fingerprint_and_rejects_online_reuse() {
    let f = Fixture::new();
    f.json(UP);
    let envelope: Value =
        serde_json::from_slice(&fs::read(f.only_active_record()).unwrap()).unwrap();
    // Captured from the same fixture on the helper v2 controller.
    assert_eq!(
        envelope["record"]["fingerprint"],
        "07b0344b06228a94004fae47fe74bacbec8f82c3d12b103f8bb29a2e669ec2cb"
    );
    assert_eq!(f.events("create")[0]["body"]["block_network"], true);
    f.change(
        "[targets.builder]",
        "[targets.builder]\nnetwork_enabled = false",
    );
    f.json(UP);
    f.change("network_enabled = false", "network_enabled = true");
    assert_eq!(f.failed_json(UP)["reason"], "config_changed");
    f.invoke(RUN).failure().stderr(contains("new session ID"));
    assert!(f.events("issued-exec").is_empty());
    assert_eq!(f.events("create").len(), 1);
    f.invoke(STOP).success();
}

#[test]
fn enabled_network_is_explicit_and_return_to_default_blocks_new_work() {
    let f = Fixture::new();
    f.change(
        "[targets.builder]",
        "[targets.builder]\nnetwork_enabled = true",
    );
    f.json(UP);
    assert_eq!(f.events("create")[0]["body"]["block_network"], false);
    f.json(UP);
    f.change("network_enabled = true", "");
    assert_eq!(f.failed_json(STATUS)["reason"], "config_changed");
    let output = f.path("output");
    for args in [
        RUN,
        &["launch", "compile", "--session-id", "job"],
        &[
            "cp",
            "--session-id",
            "job",
            "builder:/work/file",
            output.to_str().unwrap(),
        ],
    ] {
        f.invoke(args).failure().stderr(contains("config_changed"));
    }
    assert!(f.events("issued-exec").is_empty());
    f.invoke(REMOVE).success();
    assert_eq!(f.events("terminate").len(), 1);
}

#[test]
fn changed_network_blocks_interrupted_startup_recovery_but_permits_stop() {
    let f = Fixture::new();
    drop(f.pause("after-create-id", UP));
    f.change(
        "[targets.builder]",
        "[targets.builder]\nnetwork_enabled = true",
    );
    let result = f.failed_json(&["reconcile", "builder"]);
    assert_eq!(result["results"][0]["reason"], "config_changed");
    assert!(f.events("ready").is_empty());
    f.invoke(STOP).success();
}
