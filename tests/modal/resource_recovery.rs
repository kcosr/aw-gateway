use super::*;

const DEFAULT_CPU: &[&str] = &["up", "builder", "--session-id", "job", "--var=ram.size=512"];

#[track_caller]
fn assert_conflict(f: &Fixture, assertion: &str) {
    let state = f.state();
    let events = fs::read(f.path("events")).unwrap();
    let failure = f.failed_json(&[UP, &["--var", assertion]].concat());
    assert_eq!(failure["reason"], "resource_conflict");
    assert_eq!(failure["next_action"], "inspect");
    assert_eq!(failure["target_vars"]["cpu"], "8");
    assert_eq!(state, f.state());
    assert_eq!(events, fs::read(f.path("events")).unwrap());
}

#[test]
fn checking_retries_validate_current_inputs_and_quota_before_atomic_replacement() {
    let f = Fixture::menu();
    let other = ["--context", "tenant=other"];
    f.json(&[&other[..], DEFAULT_CPU].concat());
    drop(f.pause("before-prepare", SELECTED));
    assert_eq!(f.events("issued-create").len(), 1);
    f.change("im-Example", "im-Other");
    f.change("max_sandboxes = 2", "max_sandboxes = 1");
    f.change("default = \"2\"", "default = \"0.125\"");

    let state = f.state();
    let events = fs::read(f.path("events")).unwrap();
    let pending = f.json(STATUS);
    assert_eq!(pending["phase"], "checking");
    assert_eq!(pending["next_action"], "up");
    let invalid = f.failed_json(UP);
    assert_eq!(invalid["reason"], "invalid_target_variable");
    assert_eq!(invalid["next_action"], "inspect");
    assert_eq!(invalid["resources"]["cpu"], 8);
    assert_eq!(invalid["target_vars"], pending["target_vars"]);
    assert_eq!(events, fs::read(f.path("events")).unwrap());
    assert_eq!(f.failed_json(DEFAULT_CPU)["reason"], "capacity");
    assert_eq!(state, f.state());

    f.invoke(&[&other[..], STOP].concat()).success();
    let fresh = f.json(DEFAULT_CPU);
    assert_eq!(
        fresh["target_vars"],
        json!({"cpu":"0.125","ram.size":"512"})
    );
    let attempts = f.events("create");
    assert_eq!(attempts.len(), 3);
    assert_ne!(attempts[1]["generation"], attempts[2]["generation"]);
    assert_eq!(attempts[2]["body"]["image"], "im-Other");
    assert_eq!(attempts[2]["body"]["resources"]["cpu_milli"], 125);
    assert_eq!(f.events("issued-create").len(), 2);
}

#[test]
fn capacity_sweep_uses_the_validated_plan_and_skips_invalid_requests() {
    let f = Fixture::menu();
    f.change("max_sandboxes = 2", "max_sandboxes = 1");
    f.json(SELECTED);
    f.expire();
    let second = ["up", "builder", "--session-id", "other"];
    let events = fs::read(f.path("events")).unwrap();
    assert_eq!(f.failed_json(&second)["reason"], "invalid_target_variable");
    assert_eq!(events, fs::read(f.path("events")).unwrap());
    let up = f.json(&[&second[..], &["--var=cpu=0.125", "--var=ram.size=512"]].concat());
    assert_eq!(up["resources"]["cpu"], 0.125);
    assert_eq!(up["resources"]["cpu_limit"], 0.125);
    assert_eq!(f.events("issued-create").len(), 2);
    assert_eq!(
        f.events("create")[1]["body"]["resources"],
        json!({
            "cpu_milli":125, "cpu_limit_milli":125, "memory_mib":512, "memory_limit_mib":2048
        })
    );
    assert_eq!(f.json(STATUS)["phase"], "retired");
}

#[test]
fn issued_creates_are_recovered_once_and_competing_sizes_cannot_resize_them() {
    for point in ["before-create-id", "after-create-id"] {
        let f = Fixture::menu();
        let creator = f.pause(point, SELECTED);
        assert_eq!(f.failed_json(DEFAULT_CPU)["reason"], "busy");
        drop(creator);
        f.change("\"2\", \"8\"", "\"2\"");
        assert_conflict(&f, "cpu=2");
        let recovered = f.json(&[UP, &["--var=cpu=8"]].concat());
        assert_eq!(recovered["next_action"], "run");
        assert_eq!(
            recovered["target_vars"],
            json!({"cpu":"8","ram.size":"1024"})
        );
        assert_eq!(f.events("create").len(), 1);
        assert_eq!(f.events("issued-create").len(), 1);
    }
}

#[test]
fn assertions_precede_rejoin_and_compare_exact_saved_names_and_spellings() {
    let f = Fixture::menu();
    let original = f.json(SELECTED);
    f.change("\"2\", \"8\"", "\"2\"");
    f.change("ram.size", "new_ram");
    f.change("memory_limit_mib = 2048", "memory_limit_mib = 4096");
    assert_conflict(&f, "cpu=8.0");
    assert_conflict(&f, "new_ram=1024");
    for retry in [UP, SELECTED] {
        let up = f.json(retry);
        assert_eq!(up["resources"], original["resources"]);
        assert_eq!(up["target_vars"], original["target_vars"]);
    }
    assert_eq!(
        f.json(&["status", "--all"])[0]["target_vars"],
        original["target_vars"]
    );
    drop(f.pause("after-exec-id", RUN));
    assert_conflict(&f, "cpu=2");
    let rejoined = f.json(UP);
    assert_eq!(rejoined["next_action"], "run");
    assert_eq!(rejoined["target_vars"], original["target_vars"]);
    assert_eq!(f.events("issued-create").len(), 1);
    assert_eq!(f.events("issued-exec").len(), 1);
}

#[test]
fn changed_image_prevents_reuse_but_reconcile_preserves_idle_sessions() {
    let f = Fixture::menu();
    f.json(SELECTED);
    f.change("im-Example", "im-Other");
    assert_eq!(f.failed_json(UP)["reason"], "config_changed");
    for args in [
        &["reconcile", "builder", "--dry-run"][..],
        &["reconcile", "builder"],
    ] {
        assert_eq!(f.json(args)["results"][0]["decision"], "preserved");
    }
    assert_eq!(f.events("issued-create").len(), 1);
    assert!(f.events("terminate").is_empty());
}

#[test]
fn changed_image_blocks_startup_but_allows_observation_and_retirement() {
    let f = Fixture::menu();
    drop(f.pause("after-create-id", SELECTED));
    f.change("im-Example", "im-Other");
    assert_eq!(f.failed_json(UP)["reason"], "config_changed");
    let preview = ["reconcile", "builder", "--dry-run"];
    let apply = ["reconcile", "builder"];
    for args in [&preview[..], &apply] {
        let result = &f.failed_json(args)["results"][0];
        assert_eq!(result["decision"], "error");
        assert_eq!(result["reason"], "config_changed");
    }
    f.expire();
    let observed = f.json(STATUS);
    assert_eq!(observed["status"], "terminated");
    assert_eq!(observed["next_action"], "new_session");
    assert_eq!(observed["resources"]["cpu"], 8);
    assert_eq!(f.json(&preview)["results"][0]["decision"], "would_retire");
    assert_eq!(f.json(&apply)["results"][0]["decision"], "retired");
    assert_eq!(f.json(STATUS)["resources"], Value::Null);
    assert_eq!(f.events("issued-create").len(), 1);
    assert!(f.events("ready").is_empty());
    assert!(f.events("terminate").is_empty());
}
