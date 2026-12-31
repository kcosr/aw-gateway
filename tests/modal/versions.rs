use super::*;
use predicates::str::contains;

#[test]
fn incompatible_active_version_aborts_inventory_before_poll_or_repair() {
    let f = Fixture::menu();
    f.change("max_sandboxes = 2", "max_sandboxes = 4");
    f.json(SELECTED);
    let active = f.only_active_record();
    let envelope: Value = serde_json::from_slice(&fs::read(&active).unwrap()).unwrap();
    assert_eq!(envelope["version"], 2);
    let other = [
        "up",
        "builder",
        "--session-id",
        "other",
        "--var=ram.size=512",
    ];
    let pending = [
        "up",
        "builder",
        "--session-id",
        "pending",
        "--var=ram.size=512",
    ];
    f.json(&other);
    drop(f.pause("before-prepare", &pending));
    // The incompatible payload is opaque. Neither its shape nor any alleged
    // identity may influence the inventory, diagnosis or admission decision.
    fs::write(
        &active,
        br#"{"version":1,"record":{"session_id":"credential-canary"},"digest":"invalid"}"#,
    )
    .unwrap();
    let state = f.state();
    let events = fs::read(f.path("events")).unwrap();
    let unreadable = f.failed_json(STATUS);
    assert_eq!(unreadable["reason"], "state_version");
    assert_eq!(unreadable["status"], "unknown");
    assert_eq!(unreadable["phase"], "unknown");
    assert_eq!(unreadable["next_action"], "inspect");
    assert_eq!(unreadable.get("resources"), Some(&Value::Null));
    assert_eq!(unreadable.get("target_vars"), Some(&Value::Null));
    assert_eq!(f.failed_json(UP)["reason"], "state_version");
    assert_eq!(f.failed_json(&pending)["reason"], "state_version");
    let error =
        json!({"kind":"modal_inventory_error", "reason":"state_version", "next_action":"inspect"});
    let inventory = f
        .with_json(&["status", "--all"])
        .failure()
        .stderr(contains("Restore the matching bundle"));
    assert_eq!(parse(inventory), json!([error]));
    for scope in ["builder", "--all"] {
        for dry in [false, true] {
            let mut args = vec!["reconcile", scope];
            if dry {
                args.push("--dry-run");
            }
            let result = parse(
                f.with_json(&args)
                    .failure()
                    .stderr(contains("Restore the matching bundle")),
            );
            let mut item = error.clone();
            item["decision"] = "error".into();
            assert_eq!(result["results"], json!([item]));
            assert_eq!(result["dry_run"], dry);
        }
    }
    assert_eq!(state, f.state());
    let fresh = f.failed_json(&[
        "up",
        "builder",
        "--session-id",
        "fresh",
        "--var=ram.size=512",
    ]);
    assert_eq!(fresh["reason"], "state_version");
    assert_eq!(events, fs::read(f.path("events")).unwrap());
    assert_eq!(
        f.json(&["status", "builder", "--session-id", "other"])["status"],
        "ready"
    );
    f.invoke(&["stop", "builder", "--session-id", "other"])
        .success();
    assert_eq!(f.events("issued-create").len(), 2);
}

#[test]
fn interrupted_retirement_finishes_only_local_cleanup_after_receipt_commit() {
    let f = Fixture::menu();
    f.json(SELECTED);
    let mut stopping = f.pause("before-state", STOP);
    let active = f.only_active_record();
    let scope = active.parent().unwrap().parent().unwrap();
    let marker = scope.join("issued").join(active.file_stem().unwrap());
    let stopping_record = fs::read(&active).unwrap();
    assert!(marker.is_file());
    fs::write(f.path("release"), "").unwrap();
    assert!(stopping.wait().success());
    let retired = f.state();
    assert!(!active.exists() && !marker.exists());
    let events = fs::read(f.path("events")).unwrap();

    // Recreate the exact crash window after writing the durable receipt and
    // before unlinking either the marker or the active record.
    for (path, bytes) in [(&active, stopping_record.as_slice()), (&marker, &[])] {
        fs::write(path, bytes).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let before = f.state();
    let other = f.json(&["--context", "tenant=other", "reconcile", "--all"]);
    assert_eq!(other["results"], json!([]));
    let preview = f.json(&["reconcile", "builder", "--dry-run"]);
    assert_eq!(preview["results"][0]["decision"], "would_finish_retirement");
    assert_eq!(preview["results"][0]["cleanup_pending"], false);
    assert_eq!(before, f.state());
    let applied = f.json(&["reconcile", "--all"]);
    assert_eq!(applied["results"][0]["decision"], "finished_retirement");
    assert_eq!(applied["results"][0]["cleanup_pending"], false);
    assert_eq!(retired, f.state());
    assert_eq!(f.json(STATUS)["phase"], "retired");
    assert_eq!(events, fs::read(f.path("events")).unwrap());
}

#[test]
fn a_failed_poll_reports_the_current_plan_and_retains_the_error() {
    let f = Fixture::menu();
    let up = f.json(SELECTED);
    let state = f.state();
    for (fault, reason) in [
        ("old-helper", "helper_version"),
        ("old-sdk", "helper_version"),
        ("ownership", "ownership"),
    ] {
        f.fault(fault);
        for observed in [
            f.failed_json(STATUS),
            f.failed_json(&["status", "--all"])[0].clone(),
        ] {
            assert_eq!(observed["reason"], reason);
            assert_eq!(observed["resources"], up["resources"]);
            assert_eq!(observed["target_vars"], up["target_vars"]);
            assert_eq!(observed["next_action"], "inspect");
        }
    }
    assert_eq!(state, f.state());
}
