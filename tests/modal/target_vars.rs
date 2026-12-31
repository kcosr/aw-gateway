use super::*;
use predicates::str::contains;

#[test]
fn offline_discovery_resolves_site_overrides_and_hides_inactive_inputs() {
    let f = Fixture::menu();
    fs::remove_file(f.path("profile.toml")).unwrap();
    let config = f.path("gateway.toml");
    let original = fs::read_to_string(&config).unwrap();
    let (controller, targets) = original.split_once("[targets.builder]").unwrap();
    let (template, _) = targets.split_once("[launches.compile]").unwrap();
    let template = template.replace("targets.builder.", "target_templates.pool.");
    fs::write(
        f.path("base.toml"),
        format!("includes = [\"builders.toml\"]\n{controller}"),
    )
    .unwrap();
    fs::write(
        f.path("builders.toml"),
        format!(
            r#"
[target_templates.pool]
{template}
[targets.builder]
kind = "modal"
use = ["pool"]
[targets.fixed]
kind = "modal"
use = ["pool"]
[targets.fixed.resources]
cpu = 8
cpu_limit = 8
memory_mib = 1024
"#
        ),
    )
    .unwrap();
    fs::write(
        &config,
        r#"
extends = "base.toml"
[targets.builder.vars.cpu]
type = "enum"
values = ["2", "8"]
default = "2"
description = "Site choices"
"#,
    )
    .unwrap();

    f.invoke(&["config", "validate"]).success();
    f.invoke(&["up", "--help"])
        .success()
        .stdout(contains("--var"));
    assert_eq!(
        f.json(&["targets"]),
        json!([
            {"kind":"modal","target":"builder","image":"im-Example","mode":"ephemeral","default":false,
             "vars":{"cpu":{"type":"enum","required":false,"values":["2","8"],"default":"2","description":"Site choices"},
                     "ram.size":{"type":"enum","required":true,"values":["512","1024"]}},
             "resource_vars":{"cpu":"cpu","cpu_limit":"cpu","memory_mib":"ram.size"},
             "resources":{"cpu":2,"cpu_limit":2,"memory_mib":null,"memory_limit_mib":2048}},
            {"kind":"modal","target":"fixed","image":"im-Example","mode":"ephemeral","default":false,
             "vars":{},"resource_vars":{},
             "resources":{"cpu":8,"cpu_limit":8,"memory_mib":1024,"memory_limit_mib":2048}}
        ])
    );
    f.invoke(&["up", "fixed", "--var=cpu=8"])
        .failure()
        .stderr(contains("targets --json"));
    assert!(!f.path("invoked").exists());
    assert!(f.state().is_empty());
}

#[test]
fn obsolete_resource_keys_and_invalid_nondefault_choices_fail_offline() {
    for key in ["cpu = 0.25", "memory_mib = 512"] {
        let f = Fixture::new();
        f.change(
            "[targets.builder.modal]",
            &format!("[targets.builder.modal]\n{key}"),
        );
        f.invoke(&["config", "validate"]).failure();
        f.invoke(UP).failure();
        assert!(!f.path("invoked").exists());
    }
    let f = Fixture::menu();
    f.change("\"0.125\"", "\"0.124\"");
    f.invoke(&["config", "validate"]).failure();
    f.invoke(&["targets", "--json"]).failure();
    assert!(!f.path("invoked").exists());
}

#[test]
fn invalid_inputs_never_reserve_or_probe_and_generated_ids_are_deferred() {
    let f = Fixture::menu();
    fs::remove_file(f.path("profile.toml")).unwrap();
    for bad in [
        "cpu",
        "=8",
        "cpu=",
        "-cpu=8",
        &format!("{}=8", "x".repeat(65)),
    ] {
        f.with_json(&["up", "builder", "--var", bad])
            .failure()
            .stdout("");
    }
    f.with_json(&["up", "builder", "--var", "cpu=8", "--var=cpu=8"])
        .failure()
        .stdout("")
        .stderr(contains("cpu"));
    f.with_json(&["up", "builder"])
        .failure()
        .stdout("")
        .stderr(contains("ram.size"));
    f.with_json(&["up", "im-Example", "--var=ram.size=512"])
        .failure()
        .stdout("");
    assert!(f.state().is_empty());

    for (extra, name) in [
        (&[][..], "ram.size"),
        (&["--var=ram.size=512", "--var=other=1"], "other"),
        (&["--var=ram.size=512", "--var=cpu=08"], "cpu"),
        (&["--var=ram.size=512", "--var=cpu=2.0"], "cpu"),
        (&["--var=ram.size=512", "--var=cpu= 2"], "cpu"),
        (&["--var=ram.size=512", "--var=cpu=2=2"], "cpu"),
        (&["--var=ram.size=512", "--var=cpu={var.cpu}"], "cpu"),
        (&["--var=ram.size=512", "--var=cpu=host-canary"], "cpu"),
    ] {
        let failure = f
            .with_json(&[UP, extra].concat())
            .failure()
            .stderr(contains(name))
            .stderr(contains("targets --json"));
        let rejected = parse(failure);
        assert_eq!(rejected["reason"], "invalid_target_variable");
        assert_eq!(rejected["status"], "untracked");
        assert_eq!(rejected["phase"], "untracked");
        assert_eq!(rejected["next_action"], "inspect");
        assert_eq!(rejected.get("resources"), Some(&Value::Null));
        assert_eq!(rejected.get("target_vars"), Some(&Value::Null));
    }
    assert!(!f.path("invoked").exists());
    let mut logs = BTreeMap::new();
    snapshot(&f.path("logs"), &mut logs);
    for contents in logs.values() {
        assert_private(contents);
    }
    assert!(
        f.state()
            .keys()
            .all(|path| path.extension().is_some_and(|s| s == "lock"))
    );
}

#[test]
fn generated_session_keeps_its_selected_default_after_a_menu_change() {
    let f = Fixture::menu();
    let create = ["up", "builder", "--var=ram.size=512"];
    let first = f.json(&create);
    let id = first["session_id"].as_str().unwrap();
    assert!(!id.is_empty());
    assert_eq!(first["target_vars"], json!({"cpu":"2","ram.size":"512"}));
    f.change("default = \"2\"", "default = \"8\"");
    let retry = ["up", "builder", "--session-id", id];
    let original = f.json(&[&retry[..], &["--var=cpu=2"]].concat());
    assert_eq!(original["target_vars"], first["target_vars"]);
    let conflict = f.failed_json(&[&retry[..], &["--var=cpu=8"]].concat());
    assert_eq!(conflict["reason"], "resource_conflict");
    f.invoke(&retry)
        .success()
        .stdout(contains("requests(cpu=2"))
        .stdout(contains("limits(cpu=2"));
    let another = f.json(&create);
    assert_ne!(another["session_id"], id);
    assert_eq!(another["target_vars"]["cpu"], "8");
    assert_eq!(f.events("issued-create").len(), 2);
}

#[test]
fn target_and_launch_variables_are_independent_even_when_names_match() {
    let f = Fixture::menu();
    f.change("var.profile", "var.cpu");
    f.change("vars.profile", "vars.cpu");
    let up = f.json(SELECTED);
    assert_eq!(
        up["resources"],
        json!({"cpu":8, "cpu_limit":8, "memory_mib":1024, "memory_limit_mib":2048})
    );
    assert_eq!(up["target_vars"], json!({"cpu":"8","ram.size":"1024"}));
    let events = fs::read(f.path("events")).unwrap();
    let state = f.state();
    for args in [STATUS, STOP, REMOVE, &["reconcile", "builder"]] {
        f.invoke(&[args, &["--var=cpu=8"]].concat()).failure();
    }
    f.invoke(&[
        "run",
        "builder",
        "--session-id",
        "job",
        "--var=cpu=8",
        "--",
        "echo",
    ])
    .failure();
    let launch = ["launch", "compile", "--session-id", "job"];
    f.invoke(&[&launch[..], &["--var=cpu=8"]].concat())
        .failure();
    assert_eq!(events, fs::read(f.path("events")).unwrap());
    assert_eq!(state, f.state());

    f.invoke(&launch).success();
    f.invoke(&[&launch[..], &["--var=cpu=release"]].concat())
        .success();
    f.invoke(&[RUN, &["--var", "cpu=3"]].concat()).success();
    let commands = f.events("exec");
    assert_eq!(commands.len(), 3);
    for (event, profile) in commands.iter().zip(["debug", "release"]) {
        let body = &event["body"];
        assert_eq!(body["argv"], json!(["build", "--profile", profile]));
        assert_eq!(body["env"], json!({"BUILD_PROFILE":profile}));
    }
    assert_eq!(
        commands[2]["body"]["argv"],
        json!(["echo", "--var", "cpu=3"])
    );
    assert_eq!(commands[2]["body"]["env"], json!({}));
    assert_eq!(f.json(STATUS)["target_vars"], up["target_vars"]);
    assert_eq!(f.events("issued-create").len(), 1);
}
