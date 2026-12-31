use super::*;

#[test]
fn a_controller_creates_private_state_under_an_existing_0755_parent() {
    let f = Fixture::new();
    let parent = f.path("state/aw-gateway");
    fs::create_dir_all(&parent).unwrap();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
    f.invoke(UP).success();
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&parent), 0o755);
    assert_eq!(mode(&parent.join("modal")), 0o700);
    f.invoke(RUN).success();
    f.invoke(STOP).success();
}

#[test]
fn removing_the_controller_does_not_hide_unresolved_sessions_from_local_inventory() {
    let f = Fixture::new();
    f.invoke(UP).success();
    let config = f.path("gateway.toml");
    let original = fs::read_to_string(&config).unwrap();
    let (root, _) = original.split_once("[modal]").unwrap();
    let engine = f.path("empty-engine");
    test_support::write_executable_fixture(&engine, "#!/bin/sh\necho '[]'\n");
    fs::write(
        &config,
        format!(
            r#"{root}
[runtime]
type = "podman"
program = {engine:?}
[targets.default]
image = "local/example"
mode = "fixed"
name = "local"
"#
        ),
    )
    .unwrap();
    f.invoke(&["config", "validate"]).success();
    let events = fs::read(f.path("events")).unwrap();
    let before = f.state();
    let status = f.failed_json(&["status", "--all"]);
    let cleanup = f.failed_json(&["reconcile", "--all"]);
    for item in [&status[0], &cleanup["results"][0]] {
        assert_eq!(item["kind"], "modal");
        assert_eq!(item["target"], "builder");
        assert_eq!(item["session_id"], "job");
        assert_eq!(item["reason"], "missing_controller");
    }
    assert_eq!(events, fs::read(f.path("events")).unwrap());
    assert_eq!(before, f.state());
    fs::write(config, original).unwrap();
    f.invoke(STOP).success();
}

#[test]
fn only_up_can_allocate_and_retired_ids_cannot_be_reused() {
    let f = Fixture::new();
    f.invoke(RUN).failure();
    let untracked = f.failed_json(STATUS);
    assert_eq!(untracked["status"], "untracked");
    assert_eq!(untracked["session_id"], "job");
    assert_eq!(untracked["resources"], Value::Null);
    assert_eq!(untracked["target_vars"], Value::Null);
    assert!(!f.path("invoked").exists());
    let first = f.json(UP);
    assert_eq!(first["kind"], "modal");
    assert_eq!(first["target"], "builder");
    assert_eq!(first["session_id"], "job");
    assert_eq!(first["status"], "ready");
    assert_eq!(first["max_lifetime_seconds"], 7200);
    assert_eq!(first["idle_timeout_seconds"], 600);
    assert_eq!(first["next_action"], "run");
    assert_eq!(
        first["resources"],
        json!({"cpu":0.25, "cpu_limit":null, "memory_mib":512, "memory_limit_mib":null})
    );
    assert_eq!(first["target_vars"], json!({}));
    assert!(first.get("container").is_none());
    f.invoke(UP).success();
    assert_eq!(f.events("issued-create").len(), 1);
    assert_eq!(
        f.events("create")[0]["body"],
        json!({
            "app":"builds", "app_id":"ap-Example", "image":"im-Example",
            "resources":{"cpu_milli":250,"cpu_limit_milli":null,"memory_mib":512,"memory_limit_mib":null},
            "workdir":"/work/src", "timeout":7200, "idle_timeout":600, "block_network":true,
        })
    );
    f.invoke(STOP).success();
    f.invoke(REMOVE).success();
    assert_eq!(f.events("terminate").len(), 1);
    let retired = f.json(STATUS);
    assert_eq!(retired.get("resources"), Some(&Value::Null));
    assert_eq!(retired.get("target_vars"), Some(&Value::Null));
    assert_eq!(retired["next_action"], "new_session");
    assert_eq!(retired["status"], "terminated");
    assert_eq!(f.failed_json(UP)["next_action"], "new_session");
    f.invoke(RUN).failure();
    assert_eq!(f.events("issued-create").len(), 1);
    assert!(f.events("exec").is_empty());
    assert_eq!(f.json(&["status", "--all"]), json!([]));

    let generated = f.json(&["up", "builder"]);
    let id = generated["session_id"].as_str().unwrap();
    assert!(!id.is_empty() && id != "job");
    f.invoke(&["remove", "builder", "--session-id", id])
        .success();
    assert_eq!(f.events("terminate").len(), 2);
}

#[test]
fn context_is_exact_while_capacity_and_terminal_accounting_span_contexts() {
    let f = Fixture::new();
    f.change("max_sandboxes = 2", "max_sandboxes = 1");
    f.invoke(&[
        "--context",
        "tenant=one",
        "--context",
        "project=web",
        "up",
        "builder",
        "--session-id",
        "job",
    ])
    .success();
    f.invoke(RUN).failure();
    f.invoke(&[
        "--context",
        "tenant=one",
        "run",
        "builder",
        "--session-id",
        "job",
        "--",
        "echo",
    ])
    .failure();
    assert_eq!(
        f.json(&["--context", "tenant=one", "status", "--all"]),
        json!([])
    );
    assert_eq!(
        f.json(&["--context", "tenant=one", "reconcile", "--all"])["results"],
        json!([])
    );
    assert_eq!(
        f.json(&["reconcile", "--all"])["results"][0]["decision"],
        "preserved"
    );
    assert_eq!(
        f.json(&[
            "--context",
            "project=web",
            "--context",
            "tenant=one",
            "status",
            "--all"
        ])[0]["session_id"],
        "job"
    );
    let second = [
        "--context",
        "tenant=two",
        "up",
        "builder",
        "--session-id",
        "job",
    ];
    f.invoke(&second).failure();
    assert_eq!(f.events("issued-create").len(), 1);
    f.expire();
    f.invoke(&second).success();
    assert_eq!(f.events("issued-create").len(), 2);
    assert!(f.events("terminate").is_empty());
    assert!(f.events("exec").is_empty());
    let events = fs::read_to_string(f.path("events")).unwrap();
    assert!(!events.contains("tenant") && !events.contains("project"));
}

#[test]
fn cleanup_of_a_removed_target_requires_prior_stop_intent_and_original_authority() {
    let f = Fixture::new();
    f.invoke(UP).success();
    f.invoke(&["up", "builder", "--session-id", "live"])
        .success();
    f.fault("stop-error");
    f.invoke(STOP).failure();
    f.fault("");
    f.change("targets.builder", "targets.another");
    f.change("target = \"builder\"", "target = \"another\"");
    f.change("ap-Example", "ap-Other");
    let events = fs::read(f.path("events")).unwrap();
    f.invoke(&["reconcile", "--all"]).failure();
    assert_eq!(events, fs::read(f.path("events")).unwrap());
    f.change("ap-Other", "ap-Example");
    let results = f.failed_json(&["reconcile", "--all"])["results"].clone();
    let items = results.as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert!(
        items
            .iter()
            .any(|r| r["session_id"] == "live" && r["reason"] == "removed_target")
    );
    assert!(
        items
            .iter()
            .any(|r| r["session_id"] == "job" && r["decision"] == "stopped")
    );
    let attempts = f.events("terminate");
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0]["generation"], attempts[1]["generation"]);
    assert_eq!(f.events("issued-create").len(), 2);
}

#[test]
fn reads_and_dry_runs_are_nonmutating_and_reconciliation_never_starts_work() {
    let f = Fixture::new();
    f.invoke(UP).success();
    f.expire();
    let before = f.state();
    assert!(!before.is_empty());
    let status = f.json(STATUS);
    assert_eq!(status["status"], "terminated");
    assert_eq!(status["termination_reason"], "idle_timeout");
    let preview = f.json(&["reconcile", "builder", "--dry-run"]);
    assert_eq!(preview["dry_run"], true);
    assert_eq!(preview["results"][0]["kind"], "modal");
    assert_eq!(preview["results"][0]["session_id"], "job");
    assert_eq!(before, f.state());
    let applied = f.json(&["reconcile", "--all"]);
    assert_eq!(applied["dry_run"], false);
    assert_eq!(applied["results"][0]["target"], "builder");
    assert_ne!(before, f.state());
    assert_eq!(f.json(&["reconcile", "--all"])["results"], json!([]));
    f.invoke(UP).failure();
    f.invoke(RUN).failure();
    assert!(f.events("terminate").is_empty());
    assert_eq!(f.events("issued-create").len(), 1);
}

#[test]
fn changing_exec_limits_takes_effect_but_creation_policy_and_authority_are_pinned() {
    let f = Fixture::new();
    f.invoke(UP).success();
    f.change("exec_timeout = \"1m\"", "exec_timeout = \"20s\"");
    f.invoke(RUN).success();
    assert_eq!(f.events("issued-exec")[0]["timeout"], 25);
    f.change("cpu = 0.25", "cpu = 1.0");
    assert_eq!(f.json(UP)["resources"]["cpu"], 0.25);
    f.change("im-Example", "im-Other");
    f.invoke(UP).failure();
    f.invoke(RUN).failure();
    f.change("ap-Example", "ap-Other");
    f.invoke(STOP).failure();
    assert!(f.events("terminate").is_empty());
    f.change("ap-Other", "ap-Example");
    f.invoke(STOP).success();
    assert_eq!(f.events("terminate").len(), 1);
    assert_eq!(f.events("issued-create").len(), 1);
    assert_eq!(f.events("issued-exec").len(), 1);
}

#[test]
fn definitive_create_rejections_retire_the_id_and_free_capacity() {
    for category in ["invalid", "auth", "not_found"] {
        let f = Fixture::new();
        f.change("max_sandboxes = 2", "max_sandboxes = 1");
        f.fault(&format!("reject-create-{category}"));
        f.invoke(UP).failure();
        f.fault("");
        let status = f.json(STATUS);
        assert_eq!(status["phase"], "retired", "{category}");
        assert_eq!(status["termination_reason"], "create_rejected");
        assert_eq!(status["next_action"], "new_session");
        assert_eq!(f.json(&["status", "--all"]), json!([]));
        f.invoke(UP).failure();
        f.invoke(RUN).failure();
        assert_eq!(f.events("issued-create").len(), 1);
        f.invoke(&["up", "builder", "--session-id", "fresh"])
            .success();
        assert_eq!(f.events("issued-create").len(), 2);
        assert!(f.events("terminate").is_empty());
        assert!(f.events("issued-exec").is_empty());
    }
}

#[test]
fn definitive_exec_rejections_leave_the_workspace_ready_for_new_work() {
    let f = Fixture::new();
    f.invoke(UP).success();
    for category in ["invalid", "auth", "not_found"] {
        f.fault(&format!("reject-exec-{category}"));
        f.invoke(RUN).failure();
        f.fault("");
        let status = f.json(STATUS);
        assert_eq!(status["phase"], "ready", "{category}");
        assert_eq!(status["command_state"], "rejected");
        assert_eq!(status["delivery"], "rejected");
        assert!(status["command_exit_code"].is_null());
        assert_eq!(status["next_action"], "run");
        f.invoke(RUN).success();
        let next = f.json(STATUS);
        assert_ne!(next["command_operation_id"], status["command_operation_id"]);
        assert_eq!(next["delivery"], "complete");
    }
    assert_eq!(f.events("issued-exec").len(), 6);
    assert_eq!(f.events("issued-create").len(), 1);
    assert!(f.events("terminate").is_empty());
}

#[test]
fn conflicts_and_timeouts_cannot_prove_rejection_of_an_authorized_request() {
    for category in ["conflict", "timeout"] {
        let f = Fixture::new();
        f.change("max_sandboxes = 2", "max_sandboxes = 1");
        f.fault(&format!("reject-create-{category}"));
        let pending = f.failed_json(UP);
        assert_eq!(pending["phase"], "creating", "{category}");
        assert_eq!(pending["next_action"], "up");
        assert_eq!(pending["session_id"], "job");
        f.fault("");
        f.invoke(UP).failure();
        f.invoke(&["up", "builder", "--session-id", "fresh"])
            .failure();
        assert_eq!(f.events("issued-create").len(), 1);

        // Simulate late visibility of the original sandbox. The existing ID
        // can recover it without authorizing a second creation.
        let issued = f.events("issued-create");
        let generation = issued[0]["generation"].as_str().unwrap();
        fs::create_dir(f.path(&format!("sb-{generation}"))).unwrap();
        f.invoke(UP).success();
        assert_eq!(f.json(STATUS)["next_action"], "run");
        f.fault(&format!("reject-exec-{category}"));
        f.invoke(RUN).failure();
        f.fault("");
        let status = f.json(STATUS);
        assert_eq!(status["command_state"], "dispatch_unknown", "{category}");
        assert_eq!(status["next_action"], "stop");
        f.invoke(RUN).failure();
        f.invoke(UP).failure();
        f.invoke(STOP).success();
        assert_eq!(f.events("issued-exec").len(), 1);
        assert_eq!(f.events("issued-create").len(), 1);
    }
}

#[test]
fn an_interrupted_authorized_create_is_resumed_with_the_same_session_id() {
    let f = Fixture::new();
    let mut owner = f.pause("before-create-id", UP);
    // SAFETY: the target is our own suspended and unreaped test process.
    assert_eq!(
        unsafe { libc::kill(owner.0.id() as libc::pid_t, libc::SIGINT) },
        0
    );
    assert_eq!(owner.wait().code(), Some(130));
    assert_eq!(f.json(STATUS)["next_action"], "up");
    f.invoke(UP).success();
    assert_eq!(f.json(STATUS)["next_action"], "run");
    assert_eq!(f.events("issued-create").len(), 1);
    assert!(!f.events("recover").is_empty());
    assert!(f.events("terminate").is_empty());
}

#[test]
fn trusted_recovery_distinguishes_control_loss_before_and_after_creation() {
    for point in ["before-prepare", "before-create-id", "after-create-id"] {
        let f = Fixture::new();
        drop(f.pause(point, UP)); // SIGKILL, with the helper at the specified checkpoint.
        if point == "before-prepare" {
            assert!(f.events("issued-create").is_empty());
            f.invoke(&["reconcile", "builder"]).success();
        } else {
            assert_eq!(f.events("issued-create").len(), 1);
        }
        if point == "before-create-id" {
            f.fault("invisible");
            let unresolved = f.failed_json(UP);
            assert_eq!(unresolved["phase"], "creating");
            assert_eq!(unresolved["next_action"], "inspect");
            f.invoke(RUN).failure();
            f.invoke(&["reconcile", "--all"]).failure();
            assert_eq!(f.failed_json(STATUS)["next_action"], "inspect");
            assert_eq!(f.events("issued-create").len(), 1);
            f.fault("");
        }
        f.invoke(UP).success();
        assert_eq!(f.json(STATUS)["next_action"], "run");
        assert_eq!(f.events("issued-create").len(), 1);
        assert!(f.events("terminate").is_empty());
    }
}

#[test]
fn stop_during_preflight_prevents_authorization_of_create_and_exec() {
    for args in [UP, RUN] {
        let f = Fixture::new();
        if args == RUN {
            f.invoke(UP).success();
        }
        let mut client = f.pause("before-prepare", args);
        f.invoke(STOP).success();
        fs::write(f.path("release"), "").unwrap();
        assert!(!client.wait().success());
        assert_eq!(f.json(STATUS)["status"], "terminated");
        assert_eq!(f.events("issued-create").len(), usize::from(args == RUN));
        assert!(f.events("issued-exec").is_empty());
    }
}

#[test]
fn lost_metadata_after_create_triggers_cleanup_by_the_returned_id() {
    let f = Fixture::new();
    let mut client = f.pause("before-create-id", UP);
    // Make the active directory unavailable for exactly the acknowledgement.
    let active = f.only_active_record();
    let dir = active.parent().unwrap();
    fs::rename(dir, f.path("saved")).unwrap();
    fs::write(dir, "keep").unwrap();
    fs::write(f.path("release"), "").unwrap();
    assert!(!client.wait().success());
    f.check_helper();
    assert_eq!(fs::read_to_string(dir).unwrap(), "keep");
    assert_eq!(f.events("terminate").len(), 1);
    assert_eq!(
        f.events("terminate")[0]["generation"],
        f.events("issued-create")[0]["generation"]
    );
    fs::remove_file(dir).unwrap();
    fs::rename(f.path("saved"), dir).unwrap();
    f.invoke(UP).failure();
    assert_eq!(f.events("issued-create").len(), 1);
    assert_eq!(f.json(STATUS)["status"], "terminated");
}

#[test]
fn a_late_create_id_is_only_used_to_finish_a_pending_stop() {
    let f = Fixture::new();
    let mut creator = f.pause("before-create-id", UP);
    f.fault("invisible");
    f.invoke(STOP).failure();
    assert!(f.events("terminate").is_empty());
    f.fault("");
    fs::write(f.path("release"), "").unwrap();
    assert!(!creator.wait().success());
    f.invoke(&["reconcile", "--all"]).success();
    assert_eq!(f.json(STATUS)["status"], "terminated");
    f.invoke(RUN).failure();
    f.invoke(UP).failure();
    assert_eq!(f.events("issued-create").len(), 1);
    assert_eq!(f.events("terminate").len(), 1);
    assert!(f.events("issued-exec").is_empty());
}

#[test]
fn command_deadline_leaves_time_for_transfer_and_teardown() {
    let f = Fixture::new();
    f.change("max_lifetime = \"2h\"", "max_lifetime = \"60s\"");
    f.change("idle_timeout = \"10m\"", "idle_timeout = \"10s\"");
    f.change("exec_timeout = \"1m\"", "exec_timeout = \"59s\"");
    f.invoke(UP).success();
    f.invoke(RUN).success();
    let seconds = f.events("issued-exec")[0]["timeout"].as_u64().unwrap();
    assert!((6..=30).contains(&seconds), "{seconds}");
}

#[test]
fn unknown_dispatch_never_replays_the_command_or_reuses_the_sandbox() {
    let f = Fixture::new();
    f.invoke(UP).success();
    drop(f.pause("before-exec-id", RUN));
    let denied = f.invoke(RUN).failure();
    let diagnostic = String::from_utf8_lossy(&denied.get_output().stderr);
    assert!(
        diagnostic.contains("aw-gateway stop builder --session-id job"),
        "{diagnostic}"
    );
    assert_eq!(f.events("issued-exec").len(), 1);
    let status = f.json(STATUS);
    assert_eq!(status["next_action"], "stop");
    assert_eq!(status["command_state"], "dispatch_unknown");
    f.invoke(STOP).success();
}

#[test]
fn a_status_probe_cannot_report_a_stale_ready_snapshot_after_a_stop() {
    for args in [STATUS, &["status", "--all"]] {
        let f = Fixture::menu();
        f.invoke(SELECTED).success();
        let mut reader = f.pause("before-state", &[args, &["--json"]].concat());
        f.invoke(STOP).success();
        fs::write(f.path("release"), "").unwrap();
        assert!(!reader.wait().success());
        let snapshot: Value = serde_json::from_reader(reader.0.stdout.take().unwrap()).unwrap();
        let item = if args == STATUS {
            &snapshot
        } else {
            &snapshot[0]
        };
        assert_eq!(item["status"], "terminated");
        assert_eq!(item["phase"], "retired");
        assert_eq!(item.get("resources"), Some(&Value::Null));
        assert_eq!(item.get("target_vars"), Some(&Value::Null));
        assert_eq!(f.events("terminate").len(), 1);
    }
}

#[test]
fn acknowledged_dispatch_rejoins_without_upgrading_uncertain_output() {
    let f = Fixture::new();
    f.invoke(UP).success();
    drop(f.pause("after-exec-id", RUN));
    let retained = f.state();
    f.fault("running");
    assert_eq!(f.json(STATUS)["next_action"], "wait");
    f.invoke(RUN).failure();
    f.fault("missing");
    let missing = f.failed_json(STATUS);
    assert_eq!(missing["next_action"], "stop");
    assert_eq!(missing["reason"], "command_unknown");
    assert_eq!(
        f.failed_json(&["status", "--all"])[0]["next_action"],
        "stop"
    );
    f.invoke(RUN).failure();
    assert_eq!(f.events("issued-exec").len(), 1);
    f.fault("");
    let observed = f.json(STATUS);
    assert_eq!(observed["command_state"], "exited");
    assert_eq!(observed["command_exit_code"], 7);
    assert_ne!(observed["delivery"], "complete");
    assert_eq!(observed["next_action"], "run");
    assert_eq!(retained, f.state());
    f.invoke(UP).success();
    f.invoke(RUN).success();
    assert_eq!(f.events("issued-exec").len(), 2);
    assert_eq!(f.events("issued-create").len(), 1);
}

#[test]
fn busy_session_blocks_its_peers_but_allows_another_session_and_explicit_stop() {
    let f = Fixture::new();
    f.invoke(UP).success();
    let mut owner = f.pause(
        "after-exec-id",
        &["launch", "compile", "--session-id", "job"],
    );
    let status = f.json(STATUS);
    assert_eq!(status["busy"], true);
    assert_eq!(status["next_action"], "wait");
    assert_eq!(status["launch"], "compile");
    assert!(status["command_deadline_utc"].is_string());
    f.invoke(RUN).failure();
    f.invoke(&["up", "builder", "--session-id", "other"])
        .success();
    f.invoke(&["run", "builder", "--session-id", "other", "--", "echo"])
        .success();
    f.invoke(STOP).success();
    fs::write(f.path("release"), "").unwrap();
    assert!(!owner.wait().success());
    assert_eq!(f.events("terminate").len(), 1);
    assert_eq!(f.events("issued-exec").len(), 2);
    assert_eq!(f.json(STATUS)["status"], "terminated");
}

#[test]
fn readiness_failure_triggers_cleanup_and_unconfirmed_stop_stays_pending() {
    let f = Fixture::new();
    f.fault("ready-error");
    f.invoke(UP).failure();
    assert_eq!(f.events("terminate").len(), 1);
    assert_eq!(f.json(STATUS)["status"], "terminated");
    f.fault("");
    f.invoke(&["up", "builder", "--session-id", "second"])
        .success();
    f.fault("still-stopping");
    f.invoke(&["stop", "builder", "--session-id", "second"])
        .failure();
    assert_eq!(
        f.json(&["status", "builder", "--session-id", "second"])["status"],
        "terminating"
    );
    f.fault("");
    assert_eq!(
        f.json(&["status", "builder", "--session-id", "second"])["cleanup_pending"],
        true
    );
    f.invoke(&["run", "builder", "--session-id", "second", "--", "echo"])
        .failure();
    f.invoke(&["reconcile", "--all"]).success();
    assert_eq!(f.json(&["status", "--all"]), json!([]));
    assert!(f.events("exec").is_empty());
}

#[test]
fn invalid_remote_identity_or_corrupt_local_record_cannot_authorize_work() {
    let f = Fixture::new();
    f.invoke(UP).success();
    f.fault("ownership");
    f.invoke(RUN).failure();
    f.fault("");
    assert!(f.json(STATUS)["command_operation_id"].is_null());
    assert!(f.events("issued-exec").is_empty());
    f.fault("wrong-id");
    f.invoke(STATUS).failure();
    f.fault("");
    fs::write(f.only_active_record(), "{}").unwrap();
    let before = fs::read_to_string(f.path("events")).unwrap();
    f.invoke(UP).failure();
    f.invoke(RUN).failure();
    f.invoke(STOP).failure();
    assert_eq!(before, fs::read_to_string(f.path("events")).unwrap());
}
