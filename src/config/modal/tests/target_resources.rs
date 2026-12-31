use super::*;
use crate::config::{ResourceBindings, ResourcePlan, resource_error_dimension};
use serde_json::json;

const BUILDERS: &str = r#"
[target_templates.build-vm]
kind = "modal"
mode = "ephemeral"
image = "im-Example"
max_lifetime = "4h"
[target_templates.build-vm.modal]
workdir = "/work"
idle_timeout = "30m"
exec_timeout = "1h"
max_sandboxes = 2
[target_templates.build-vm.vars.cpu]
type = "enum"
values = ["2", "4", "8", "16"]
default = "4"
description = "Requested physical CPU cores"
[target_templates.build-vm.vars.memory]
type = "enum"
values = ["4096", "8192", "16384", "32768"]
default = "8192"
description = "Requested RAM in MiB"
[target_templates.build-vm.resources]
cpu = "{var.cpu}"
cpu_limit = 16
memory_mib = "{var.memory}"
memory_limit_mib = 32768
[targets.builder]
kind = "modal"
use = ["build-vm"]
[targets.fixed]
kind = "modal"
use = ["build-vm"]
[targets.fixed.resources]
cpu = 8
memory_mib = 16384
"#;

const NARROW: &str = r#"
type = "enum"
values = ["2", "4", "8"]
default = "2"
"#;

fn root() -> String {
    format!("schema_version = \"1\"\n{CONTROLLER}")
}

fn selected(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs.iter().map(|&(k, v)| (k.into(), v.into())).collect()
}

#[test]
fn included_builders_extended_site_and_fixed_target_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let file = |name: &str| dir.path().join(name);
    fs::write(
        file("gateway.toml"),
        format!("includes = [\"nested.toml\"]\n{}", root()),
    )
    .unwrap();
    fs::write(file("nested.toml"), "includes = [\"builders.toml\"]").unwrap();
    fs::write(file("builders.toml"), BUILDERS).unwrap();
    fs::write(
        file("site.toml"),
        format!("extends = \"gateway.toml\"\n[targets.builder.vars.cpu]\n{NARROW}"),
    )
    .unwrap();
    let base = GatewayConfig::load(&file("gateway.toml")).unwrap();
    let cfg = GatewayConfig::load(&file("site.toml")).unwrap();
    assert_eq!(cfg.source_files.len(), 4);
    assert_eq!(base.modal_targets()["builder"].public_resources()["cpu"], 4);
    let builder = &cfg.modal_targets()["builder"];
    assert_eq!(
        builder.public_resources(),
        json!({"cpu":2, "cpu_limit":16, "memory_mib":8192, "memory_limit_mib":32768})
    );
    assert_eq!(
        builder.public_bindings(),
        json!({"cpu":"cpu","memory_mib":"memory"})
    );
    assert!(builder.vars["cpu"].description.is_none());
    assert_eq!(
        builder.vars["memory"].description.as_deref(),
        Some("Requested RAM in MiB")
    );
    let chosen = selected(&[("cpu", "8"), ("memory", "16384")]);
    let admitted = builder.selection(&chosen).unwrap();
    assert_eq!(admitted.values(), chosen);
    assert_eq!(
        admitted.resources,
        ResourcePlan {
            cpu_milli: 8000,
            cpu_limit_milli: Some(16000),
            memory_mib: 16384,
            memory_limit_mib: Some(32768),
        }
    );
    assert!(
        builder
            .selection(&selected(&[("cpu", "16"), ("memory", "16384")]))
            .is_err()
    );
    let fixed = &cfg.modal_targets()["fixed"];
    assert_eq!(fixed.public_resources(), admitted.resources.public());
    assert_eq!(fixed.public_bindings(), json!({}));
    assert!(fixed.vars.is_empty());
    assert!(fixed.selection(&chosen).is_err());
    assert!(
        fixed
            .selection(&BTreeMap::new())
            .unwrap()
            .values()
            .is_empty()
    );

    let encoded = toml::to_string(&cfg).unwrap();
    let roundtrip = parse(&encoded).unwrap();
    assert_eq!(roundtrip.modal_targets(), cfg.modal_targets());
    let sections: toml::Value = toml::from_str(&encoded).unwrap();
    assert_eq!(
        sections["target_templates"]["build-vm"]["resources"]["cpu"].as_str(),
        Some("{var.cpu}")
    );
    assert_eq!(
        sections["targets"]["builder"]["use"][0].as_str(),
        Some("build-vm")
    );
    assert!(sections["targets"]["builder"].get("resources").is_none());
}

#[test]
fn target_declarations_replace_atomically_across_extends_without_changing_launch_merge() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base.toml");
    let child = dir.path().join("child.toml");
    let source = root()
        + BUILDERS
        + r#"
[targets.builder.vars.cpu]
type = "enum"
values = ["2","8"]
default = "8"
[launches.build]
target = "builder"
vars.cpu = { type = "enum", values = ["a","b"], default = "a" }
command = ["build", "{var.cpu}"]
"#;
    fs::write(&base, source).unwrap();
    let load = |text: &str| {
        fs::write(&child, format!("extends = \"base.toml\"\n{text}")).unwrap();
        GatewayConfig::load(&child)
    };
    for section in [
        "targets.builder.vars.cpu",
        "target_templates.build-vm.vars.cpu",
    ] {
        let error = load(&format!("[{section}]\ndefault = \"4\"")).unwrap_err();
        assert!(format!("{error:#}").contains("restate type and values"));
    }
    let cfg = load(
        r#"
[target_templates.build-vm.vars.cpu]
type = "enum"
values = ["4"]
required = true
[targets.builder]
vars = {}
[launches.build.vars.cpu]
default = "b"
"#,
    )
    .unwrap();
    assert_eq!(cfg.modal_targets()["builder"].public_resources()["cpu"], 8);
    let launch = cfg.effective_launch("build").unwrap();
    assert_eq!(launch.vars["cpu"].default.as_ref().unwrap().rendered(), "b");

    let cfg = load(
        r#"
[targets.builder.vars.cpu]
type = "enum"
values = ["2","4"]
required = true
"#,
    )
    .unwrap();
    let builder = &cfg.modal_targets()["builder"];
    assert!(builder.vars["cpu"].required);
    assert!(builder.public_resources()["cpu"].is_null());
    assert_eq!(builder.public_resources()["memory_mib"], 8192);
    let closed = load("[targets.builder.resources]\ncpu = 8").unwrap();
    assert_eq!(
        closed.modal_targets()["builder"].public_bindings(),
        json!({"memory_mib":"memory"})
    );
    assert!(load("[targets.builder]\nuse = []").is_err());
}

#[test]
fn modal_diamonds_apply_once_per_target_with_explicit_overrides_last() {
    let source = root()
        + BUILDERS
        + r#"
[target_templates.a]
kind = "modal"
use = ["build-vm"]
modal.max_sandboxes = 8
resources.cpu_limit = 8
[target_templates.a.vars.cpu]
"# + NARROW
        + r#"
[target_templates.b]
kind = "modal"
use = ["build-vm"]
modal.workdir = "/project"
[targets.diamond]
kind = "modal"
use = ["a", "b"]
"#;
    let cfg = parse(&source).unwrap();
    let diamond = &cfg.modal_targets()["diamond"];
    assert_eq!(diamond.max_sandboxes, 8);
    assert_eq!(diamond.workdir, "/project");
    assert_eq!(diamond.public_resources()["cpu"], 2);
    assert_eq!(diamond.public_resources()["cpu_limit"], 8);
    assert_eq!(cfg.modal_targets()["builder"].public_resources()["cpu"], 4);
    let override_b = source + "\n[target_templates.b.resources]\ncpu = 6";
    let cfg = parse(&override_b).unwrap();
    assert_eq!(cfg.modal_targets()["diamond"].public_resources()["cpu"], 6);
    assert!(!cfg.modal_targets()["diamond"].vars.contains_key("cpu"));
    let cfg = parse(&(override_b + "\n[targets.diamond.resources]\ncpu = 3")).unwrap();
    assert_eq!(cfg.modal_targets()["diamond"].public_resources()["cpu"], 3);
}

#[test]
fn unused_modal_layers_are_checked_without_requiring_complete_targets() {
    let local = "schema_version = \"1\"\n".to_string() + LOCAL;
    let unused = local.clone() + "\n[target_templates.partial]\nkind = \"modal\"\n";
    parse(&(unused.clone() + "resources.cpu = \"{var.X}\"\nuse = []")).unwrap();
    for invalid in [
        "resources = [2,8,128,512]",
        "modal = [\"/work\",\"10m\",\"90s\",2]",
        "vars = []",
        "use = {}",
        "use = [\"missing\"]",
        "use = [\"partial\"]",
        "use = [\"other\"]\n[target_templates.other]\nkind = \"modal\"\nuse = [\"partial\"]",
        "use = [\"other\"]\n[target_templates.other]\nkind = \"container\"",
        "[target_templates.other]\nuse = [\"partial\"]",
        "mode = \"fixed\"",
        "image = \"{var.cpu}\"",
        "max_lifetime = \"10s\"",
        "modal.workdir = \"/work/{var.cpu}\"",
        "modal.idle_timeout = \"0s\"",
        "modal.exec_timeout = \"9s\"",
        "modal.max_sandboxes = 0",
        "modal.cpu = 4",
        "resources.cpu = 0.124",
        "resources.memory_limit_mib = 127",
        "resources.extra = 10",
        "container_mounts = []",
        "vars.x = {type = \"number\",default=1}",
        "vars.x = {type = \"enum\", values = [\"a\"]}",
        "vars.x = {type = \"enum\", values = [\"a\",\"a\"], required=true}",
        "vars.x = {type = \"enum\", values = [\"a\"], default=\"z\"}",
        "vars.x = {type = \"enum\", values = [\"a\"], default=\"a\", required=true}",
        "vars.x = {type = \"enum\", values = [\"a\"], default=\"a\"}\nresources.cpu = \"{var.x}\"",
    ] {
        assert!(parse(&(unused.clone() + invalid)).is_err(), "{invalid}");
    }
    for extra in [
        r#"modal = ["/helper", "/profile", "ci", "dev", "app", "ap-Example", "http://proxy", "/ca"]"#,
        "unexpected = true",
        "target_template = {}",
        "legacy_alias = []",
    ] {
        assert!(parse(&format!("{extra}\n{local}")).is_err());
    }
    let name = "a".repeat(65);
    assert!(
        parse(
            &(unused + &format!("vars.{name} = {{type=\"enum\", values=[\"2\"], required=true}}"))
        )
        .is_err()
    );
}

#[test]
fn template_kinds_are_immutable_across_every_intermediate_root() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("base.toml"), root() + BUILDERS).unwrap();
    for changed in [
        "target_templates = []",
        "target_templates.build-vm = false",
        "[target_templates.build-vm]\nkind = \"container\"",
    ] {
        fs::write(
            dir.path().join("middle.toml"),
            format!("extends = \"base.toml\"\n{changed}"),
        )
        .unwrap();
        let child = dir.path().join("child.toml");
        fs::write(
            &child,
            "extends = \"middle.toml\"\n[target_templates.build-vm]\nkind = \"modal\"",
        )
        .unwrap();
        let error = format!("{:#}", GatewayConfig::load(&child).unwrap_err());
        assert!(
            error.contains("must remain a table") || error.contains("cannot change kind"),
            "{error}"
        );
    }
}

#[test]
fn references_are_whole_tokens_and_resource_choices_are_canonical() {
    let source = root() + BUILDERS;
    for token in [
        "8",
        "{var.cpu}MiB",
        " {var.cpu}",
        "{var.cpu}{var.cpu}",
        "x{var.cpu}",
        "{var.}",
        "{var..cpu}",
        "{var.CPU}",
        "{var.cpu:-2}",
        "{var.{var.cpu}}",
        "{context.cpu}",
        "{image}",
        "{var.cpu} ",
        "{var.cpu",
        "var.cpu}",
        "{var.cpu + 1}",
    ] {
        assert!(
            parse(&source.replace("{var.cpu}", token)).is_err(),
            "{token}"
        );
    }
    for bad in [
        "42.0",
        "04",
        "0.124",
        "64.001",
        "0.1255",
        "8.10",
        ".5",
        "1.",
        "1e0",
        "-4",
        "+4",
        " 4",
        "1_0",
        "4ms",
        "4 ",
        "４",
        "4294967295",
        "4294967296",
        "{var.memory}",
    ] {
        assert!(
            parse(&source.replace("\"16\"]", &format!("\"{bad}\"]"))).is_err(),
            "{bad}"
        );
    }
    for bad in [
        "127",
        "344065",
        "16384.0",
        "512.25",
        "1024MiB",
        "1_024",
        "+512",
        "0512",
        "4294967296",
    ] {
        assert!(
            parse(&source.replace("\"32768\"]", &format!("\"{bad}\"]"))).is_err(),
            "{bad}"
        );
    }
    for number in [
        "0.1251",
        "8.000000000000002",
        "true",
        "-8",
        "9223372036854775807",
    ] {
        assert!(
            parse(&config().replace("cpu = 8.0", &format!("cpu = {number}"))).is_err(),
            "{number}"
        );
    }
    for number in ["0.125", "1.001", "1.003", "63.999", "64", "64.0"] {
        let cfg = parse(&config().replace("cpu = 8.0", &format!("cpu = {number}"))).unwrap();
        let dst = &cfg.modal_targets()["builder"];
        let plan = dst.selection(&BTreeMap::new()).unwrap();
        assert_eq!(dst.public_resources(), plan.resources.public());
        assert!(dst.public_resources()["cpu_limit"].is_null());
        assert!(dst.public_resources()["memory_limit_mib"].is_null());
    }
}

#[test]
fn shared_and_independent_limits_cover_every_choice() {
    let dotted = r#"
[targets.builder.vars."1.core-count"]
type = "enum"
values = ["0.125", "1.001", "8"]
required = true
"#;
    let source = config().replace("cpu = 8.0", r#"cpu = "{var.1.core-count}""#) + dotted;
    assert!(parse(&source).is_err());
    let shared = source.replace(
        "memory_mib =",
        "cpu_limit = \"{var.1.core-count}\"\nmemory_mib =",
    );
    let cfg = parse(&shared).unwrap();
    let builder = &cfg.modal_targets()["builder"];
    assert_eq!(
        builder.public_bindings(),
        json!({"cpu":"1.core-count","cpu_limit":"1.core-count"})
    );
    assert_eq!(
        builder.public_resources(),
        json!({"cpu":null, "cpu_limit":null, "memory_mib":16384, "memory_limit_mib":null})
    );
    for (choice, normalized) in [("0.125", 125), ("1.001", 1001), ("8", 8000)] {
        let input = selected(&[("1.core-count", choice)]);
        let selection = builder.selection(&input).unwrap();
        assert_eq!(selection.resources.cpu_milli, normalized);
        assert_eq!(selection.resources.cpu_limit_milli, Some(normalized));
        assert_eq!(selection.values(), input);
    }
    let independent = source.replace("memory_mib =", "cpu_limit = \"{var.cap}\"\nmemory_mib =")
        + "\n[targets.builder.vars.cap]\ntype=\"enum\"\nvalues=[\"4\",\"16\"]\ndefault=\"16\"";
    let error = parse(&independent).unwrap_err();
    assert!(
        format!("{error:#}").contains("maximum resources.cpu exceeds minimum resources.cpu_limit")
    );
    parse(&independent.replace("\"4\",\"16\"", "\"8\",\"16\"")).unwrap();
    let fixed_request = independent.replace("cpu = \"{var.1.core-count}\"", "cpu = 2");
    let cfg = parse(&fixed_request).unwrap();
    assert_eq!(
        cfg.modal_targets()["builder"].public_bindings(),
        json!({"cpu_limit":"cap"})
    );
    let source = root() + BUILDERS;
    assert!(parse(&source.replace("memory_limit_mib = 32768", "")).is_err());
    assert!(parse(&source.replace("memory_limit_mib = 32768", "memory_limit_mib = 8192")).is_err());
    assert!(
        parse(&source.replace(
            "memory_limit_mib = 32768",
            "memory_limit_mib = \"{var.cpu}\""
        ))
        .is_err()
    );
}

#[test]
fn durable_selections_require_all_fields_and_revalidate_bindings() {
    let selected = ResourceSelection {
        resources: ResourcePlan {
            cpu_milli: 1001,
            cpu_limit_milli: Some(1001),
            memory_mib: 512,
            memory_limit_mib: None,
        },
        bindings: ResourceBindings {
            cpu: Some("cpu".into()),
            cpu_limit: Some("cpu".into()),
            ..Default::default()
        },
    };
    selected.validate().unwrap();
    let json = serde_json::to_value(&selected).unwrap();
    assert_eq!(
        json["bindings"],
        json!({"cpu":"cpu", "cpu_limit":"cpu", "memory_mib":null, "memory_limit_mib":null})
    );
    assert_eq!(selected, serde_json::from_value(json.clone()).unwrap());
    for section in ["resources", "bindings"] {
        for key in json[section].as_object().unwrap().keys() {
            let mut missing = json.clone();
            missing[section].as_object_mut().unwrap().remove(key);
            assert!(
                serde_json::from_value::<ResourceSelection>(missing).is_err(),
                "{section}.{key}"
            );
        }
        let mut unknown = json.clone();
        unknown[section]["extra"] = json!(true);
        assert!(serde_json::from_value::<ResourceSelection>(unknown).is_err());
    }
    for value in [
        json!(true),
        json!(1.0),
        json!(-1),
        json!([1, 2]),
        json!(null),
    ] {
        let mut invalid = json.clone();
        invalid["resources"]["cpu_milli"] = value;
        assert!(serde_json::from_value::<ResourceSelection>(invalid).is_err());
    }
    for (section, key, value, dimension) in [
        ("resources", "cpu_milli", json!(124), "cpu"),
        ("resources", "cpu_limit_milli", json!(1000), "cpu"),
        ("resources", "cpu_limit_milli", json!(1002), "cpu"),
        ("resources", "cpu_limit_milli", json!(null), "cpu"),
        ("resources", "memory_mib", json!(127), "memory"),
        ("resources", "memory_limit_mib", json!(511), "memory"),
        ("bindings", "memory_limit_mib", json!("size"), "memory"),
        ("bindings", "cpu", json!(".bad"), "cpu"),
        ("bindings", "cpu", json!("a".repeat(65)), "cpu"),
        ("bindings", "memory_mib", json!("cpu"), "resources"),
    ] {
        let mut invalid = json.clone();
        invalid[section][key] = value;
        let candidate = serde_json::from_value::<ResourceSelection>(invalid).unwrap();
        let error = candidate.validate().unwrap_err();
        assert_eq!(resource_error_dimension(&error), dimension);
    }
}

#[test]
fn shipped_sample_exposes_separate_resource_and_launch_menus() {
    let sample = include_str!("../../../../aw-gateway.modal.sample.toml");
    let cfg = parse(sample).unwrap();
    let builder = &cfg.modal_targets()["builder"];
    assert_eq!(
        builder.public_resources(),
        json!({
            "cpu":4, "cpu_limit":16, "memory_mib":8192, "memory_limit_mib":32768
        })
    );
    let input = selected(&[("cpu", "8"), ("memory", "16384")]);
    let session = builder.selection(&input).unwrap();
    assert_eq!(session.values(), input);
    let fixed = &cfg.modal_targets()["fixed"];
    assert_eq!(fixed.public_resources(), session.resources.public());
    assert!(fixed.vars.is_empty());
    let launch = cfg.effective_launch("compile").unwrap();
    assert_eq!(launch.vars.keys().collect::<Vec<_>>(), ["goal"]);
}

#[test]
fn existing_container_and_launch_diamonds_reapply_shared_dependencies() {
    let source = root()
        + BUILDERS
        + r#"
[target_templates.c]
kind = "container"
image = "local/base"
[target_templates.ca]
use = ["c"]
image = "local/a"
[target_templates.cb]
use = ["c"]
[targets.default]
kind = "container"
use = ["ca", "cb"]
name = "local"
[launch_templates.l]
command = ["base"]
[launch_templates.la]
use = ["l"]
command = ["a"]
[launch_templates.lb]
use = ["l"]
[launches.local]
target = "default"
use = ["la", "lb"]
"#;
    let cfg = parse(&source).unwrap();
    assert_eq!(cfg.effective_target("default").unwrap().image, "local/base");
    assert_eq!(cfg.effective_launch("local").unwrap().command, ["base"]);
}
