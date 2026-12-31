use super::*;
use crate::config::{ContainerRuntimeType::*, GatewayConfig, validate_container_resource_args};
use std::fs;

const TARGET: &str = r#"
schema_version = "1"
[targets.default]
image = "org/dev"
name = "builder"
access.method = "runtime_exec"
container_agent.enabled = false
"#;

fn parse(source: &str) -> Result<GatewayConfig> {
    let config: GatewayConfig = toml::from_str(source)?;
    config.validate()?;
    Ok(config)
}

fn limits(source: &str) -> ContainerResources {
    parse(source)
        .unwrap()
        .effective_target("default")
        .unwrap()
        .resources
        .unwrap()
}

fn values(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
    entries
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[test]
fn effective_menus_bind_only_limit_fields_and_require_exact_selections() {
    let cfg = format!(
        r#"{TARGET}
resources.cpu_limit = "{{var.1.core-count}}"
resources.memory_limit_mib = "{{var.ram}}"
vars."1.core-count" = {{type="enum", values=["0.125", "1.001", "64"], default="1.001"}}
vars.ram = {{type="enum", values=["128", "344064"], required=true}}
vars.extra = {{type="enum", values=["1"], required=true}}
"#
    );
    let policy = limits(&cfg);
    assert_eq!(
        policy.vars.keys().collect::<Vec<_>>(),
        ["1.core-count", "ram"]
    );
    assert_eq!(
        policy.public_bindings(),
        json!({"cpu_limit":"1.core-count", "memory_limit_mib":"ram"})
    );
    assert_eq!(
        policy.public_resources(),
        json!({"cpu_limit":1.001, "memory_limit_mib":null})
    );
    for (cpu, expected) in [("0.125", 125), ("1.001", 1001), ("64", 64000)] {
        let selected = policy
            .selection(&values(&[("1.core-count", cpu), ("ram", "344064")]))
            .unwrap();
        assert_eq!(
            selected,
            ContainerLimits {
                cpu_limit_milli: Some(expected),
                memory_limit_mib: Some(344064)
            }
        );
        assert_eq!(selected.public()["cpu_limit"].to_string(), cpu);
    }
    for invalid in [
        values(&[("1.core-count", "1.001")]),
        values(&[("ram", "128")]),
        values(&[("1.core-count", "1.001"), ("ram", "128"), ("extra", "1")]),
        values(&[("1.core-count", "2"), ("ram", "128")]),
        values(&[("1.core-count", "1.001"), ("ram", "private-value")]),
    ] {
        let error = policy.selection(&invalid).unwrap_err();
        assert!(!format!("{error:#}").contains("private-value"));
    }
    let fixed = limits(
        &cfg.replace("\"{var.1.core-count}\"", "1.25")
            .replace("\"{var.ram}\"", "2048"),
    );
    assert!(fixed.vars.is_empty());
    assert_eq!(fixed.public_bindings(), json!({}));
    assert_eq!(
        fixed.selection(&BTreeMap::new()).unwrap().public(),
        json!({"cpu_limit":1.25, "memory_limit_mib":2048})
    );
}

#[test]
fn limits_are_independent_and_boundaries_are_checked_on_record_read() {
    for (input, cpu_limit_milli, memory_limit_mib) in [
        ("cpu_limit = 0.125", Some(125), None),
        ("cpu_limit = 64", Some(64000), None),
        ("memory_limit_mib = 128", None, Some(128)),
        ("memory_limit_mib = 344064", None, Some(344064)),
    ] {
        let policy = limits(&format!("{TARGET}resources.{input}"));
        let expected = ContainerLimits {
            cpu_limit_milli,
            memory_limit_mib,
        };
        assert_eq!(policy.selection(&BTreeMap::new()).unwrap(), expected);
        assert_eq!(policy.public_resources(), expected.public());
        for kind in [Podman, Docker, Colima] {
            expected.validate(kind).unwrap();
        }
    }
    for (cpu_limit_milli, memory_limit_mib) in [
        (None, None),
        (Some(124), None),
        (Some(64001), Some(512)),
        (None, Some(127)),
        (Some(2000), Some(344065)),
    ] {
        assert!(
            ContainerLimits {
                cpu_limit_milli,
                memory_limit_mib
            }
            .validate(Podman)
            .is_err()
        );
    }
}

#[test]
fn diamonds_reapply_ordinary_properties_but_do_not_restore_broader_menus() {
    let source = r#"
schema_version = "1"
[target_defaults]
name = "builder"
resources.memory_limit_mib = 256
vars.cores = {type="enum",values=["2","4","8"],default="8"}
[target_templates.base]
image = "org/base"
resources.cpu_limit = "{var.cores}"
resources.memory_limit_mib = 512
vars.cores = {type="enum",values=["2","4"],default="4",description="base"}
[target_templates.left]
use = ["base"]
image = "org/left"
resources.memory_limit_mib = 1024
vars.cores = {type="enum",values=["2"],required=true}
[target_templates.right]
use = ["base"]
[targets.default]
use = ["left","right"]
"#;
    let cfg = parse(source).unwrap();
    let target = cfg.effective_target("default").unwrap();
    assert_eq!(target.image, "org/base");
    let policy = target.resources.unwrap();
    assert!(policy.vars["cores"].description.is_none());
    assert_eq!(policy.public_bindings(), json!({"cpu_limit":"cores"}));
    assert_eq!(
        policy.public_resources(),
        json!({"cpu_limit":null,"memory_limit_mib":1024})
    );
    assert!(policy.selection(&values(&[("cores", "4")])).is_err());
    let target = limits(&(source.to_owned() + "resources.cpu_limit = 4\n"));
    assert!(target.vars.is_empty());
    assert_eq!(
        target.public_resources(),
        json!({"cpu_limit":4,"memory_limit_mib":1024})
    );
    assert_eq!(limits(&toml::to_string(&cfg).unwrap()), policy);
}

#[test]
fn extends_replaces_each_declaration_including_defaults_and_keeps_other_slots() {
    let dir = tempfile::tempdir().unwrap();
    let file = |name: &str| dir.path().join(name);
    for layer in [
        "target_defaults",
        "target_templates.site",
        "targets.default",
    ] {
        fs::write(
            file("base.toml"),
            format!(
                r#"{TARGET}
use = ["site"]
[target_templates.site]
resources.memory_limit_mib = 1024
[{layer}.vars.cores]
type = "enum"
values = ["2","4"]
default = "4"
description = "old"
"#
            ),
        )
        .unwrap();
        let child = format!(
            r#"extends = "base.toml"
[target_defaults.resources]
cpu_limit = "{{var.cores}}"
[{layer}.vars.cores]
type = "enum"
values = ["2"]
required = true
"#
        );
        fs::write(file("site.toml"), &child).unwrap();
        let cfg = GatewayConfig::load(&file("site.toml")).unwrap();
        let policy = cfg.effective_target("default").unwrap().resources.unwrap();
        assert!(policy.vars["cores"].description.is_none());
        assert!(policy.vars["cores"].required);
        assert_eq!(
            policy.public_resources(),
            json!({"cpu_limit":null, "memory_limit_mib":1024})
        );
        fs::write(file("site.toml"), child.replace("type = \"enum\"", "")).unwrap();
        assert!(
            format!("{:#}", GatewayConfig::load(&file("site.toml")).unwrap_err())
                .contains("restate type and values")
        );
    }
}

#[test]
fn extends_cannot_hide_empty_tables_or_erase_inherited_fields_in_an_intermediate_file() {
    let dir = tempfile::tempdir().unwrap();
    let file = |name: &str| dir.path().join(name);
    fs::write(
        file("base.toml"),
        format!("{TARGET}resources.cpu_limit = 2\nvars.cores = {{type=\"enum\",values=[\"2\"],default=\"2\"}}"),
    ).unwrap();
    fs::write(
        file("site.toml"),
        "extends = \"middle.toml\"\n[targets.default]\nresources.memory_limit_mib = 512\nvars = {}",
    )
    .unwrap();
    for override_field in ["resources = {}", "resources = []", "vars = false"] {
        fs::write(
            file("middle.toml"),
            format!("extends = \"base.toml\"\n[targets.default]\n{override_field}"),
        )
        .unwrap();
        assert!(
            GatewayConfig::load(&file("site.toml")).is_err(),
            "{override_field}"
        );
    }
}

#[test]
fn malformed_resources_menus_and_interpolation_fail_offline() {
    for field in [
        "resources = {}",
        "resources = [1, 256]",
        "resources.cpu = 2",
        "resources.memory_mib = 512",
        "resources.gpu = 1",
        "resources.cpu_limit = 0.124",
        "resources.cpu_limit = 64.001",
        "resources.cpu_limit = 0.1251",
        "resources.cpu_limit = inf",
        "resources.cpu_limit = true",
        "resources.cpu_limit = \"1.5\"",
        "resources.cpu_limit = \"{var..bad}\"",
        "resources.cpu_limit = \"{{var.a}}\"",
        "resources.cpu_limit = \"2{var.x}\"",
        "resources.cpu_limit = \"{var.x}\"\nresources.memory_limit_mib = \"{var.x}\"",
        "resources.memory_limit_mib = 127",
        "resources.memory_limit_mib = 344065",
        "resources.memory_limit_mib = 512.0",
        "resources.memory_limit_mib = \"128\"",
        "vars = []",
        "vars.x = [\"enum\",false,\"4\",[\"4\"]]",
        "vars.x = {values=[\"4\"],required=true}",
        "vars.x = {type=\"enum\",required=true}",
        "vars.x = {type=\"enum\",values=[\"4\"]}",
        "vars.x = {type=\"number\",default=4}",
        "vars.x = {type=\"enum\",values=[\"2\",\"2\"],required=true}",
        "vars.x = {type=\"enum\",values=[\"2\"],default=\"4\"}",
        "vars.x = {type=\"enum\",values=[\"2\"],default=\"2\",required=true}",
        "vars.x = {type=\"enum\",values=[\"2\"],default=\"2\",extra=1}",
        "vars.x = {type=\"enum\",values=[\"2\",\"2.0\"],default=\"2\"}\nresources.cpu_limit = \"{var.x}\"",
    ] {
        for section in ["", "[target_templates.unused]", "[target_defaults]"] {
            assert!(
                parse(&format!("{TARGET}{section}\n{field}")).is_err(),
                "{section} {field}"
            );
        }
    }
    for field in [
        "resources.cpu_limit = \"{var.missing}\"",
        "resources.cpu_limit = \"{var.x}\"\nresources.memory_limit_mib = \"{var.x}\"\nvars.x = {type=\"enum\",values=[\"2\"],default=\"2\"}",
        "runtime.extra_run_args = [\"--cpus\", \"{var.cores}\"]",
        "workspace.path = \"/tmp/{var.cores}\"",
    ] {
        assert!(parse(&format!("{TARGET}{field}")).is_err(), "{field}");
    }
}

#[test]
fn apple_validates_fixed_limits_and_all_menu_choices_after_composition() {
    let source = format!(
        r#"{TARGET}
use = ["caps"]
vars.cores = {{type="enum", values=["1", "2", "64"], default="1"}}
vars.ram = {{type="enum", values=["200", "512"], default="512"}}
[target_templates.caps]
resources.cpu_limit = "{{var.cores}}"
resources.memory_limit_mib = "{{var.ram}}"
[runtime]
type = "apple_container"
"#
    );
    let policy = limits(&source);
    assert_eq!(
        policy
            .selection(&values(&[("cores", "1"), ("ram", "200")]))
            .unwrap()
            .public(),
        json!({"cpu_limit":1, "memory_limit_mib":200})
    );
    for invalid in [
        source.replace("\"2\"", "\"1.5\""),
        source.replace("\"200\"", "\"199\""),
        source.replace("\"{var.cores}\"", "2.5"),
        source.replace("\"{var.ram}\"", "128"),
    ] {
        assert!(format!("{:#}", parse(&invalid).unwrap_err()).contains("apple_container"));
        for kind in ["docker", "colima", "podman"] {
            parse(&invalid.replace("apple_container", kind)).unwrap();
        }
    }
    for (cpu_limit_milli, memory_limit_mib) in [(Some(1500), None), (None, Some(199))] {
        assert!(
            ContainerLimits {
                cpu_limit_milli,
                memory_limit_mib
            }
            .validate(AppleContainer)
            .is_err()
        );
    }
}

fn guard(kind: ContainerRuntimeType, args: &[&str]) -> Result<()> {
    validate_container_resource_args(
        kind,
        &args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>(),
    )
}

#[test]
fn managed_targets_reserve_both_dimensions_and_the_resource_label() {
    for kind in [Podman, Docker, Colima, AppleContainer] {
        for arg in [
            "--",
            "--cpus",
            "--cpu-period",
            "--cpu-quota",
            "--cpu-shares",
            "--cpuset-cpus",
            "--cpuset-mems",
            "--nano-cpus",
            "--memory",
            "--memory-reservation",
            "--memory-swap",
            "--kernel-memory",
            "--oom-kill-disable",
            "--cgroups",
            "--cgroup-conf",
            "--cgroup-parent",
            "--label-file",
            "-m",
            "-c",
            "-m2g",
            "-itc1000",
            "-itdm512m",
            "-itlio.aw-gateway.resources=1",
            "--label=io.aw-gateway.resources",
            "-l=io.aw-gateway.resources",
        ] {
            assert!(guard(kind, &[arg]).is_err(), "{kind:?} {arg}");
            let value = format!("{arg}=private-value");
            let err = guard(kind, &[&value]).unwrap_err();
            assert!(!format!("{err:#}").contains("private-value"));
        }
        for arg in ["--label", "-l", "-itl"] {
            assert!(guard(kind, &[arg]).is_err());
            for key in [
                "io.aw-gateway.resources",
                "io.aw-gateway.resources=1",
                " io.aw-gateway.resources =x",
            ] {
                assert!(guard(kind, &[arg, key]).is_err(), "{kind:?} {arg} {key}");
            }
        }
        guard(
            kind,
            &[
                "--cgroupns=host",
                "-it",
                "-ecompiler=cmake",
                "-v/cache:/cache",
                "-itw/cache",
                "-ucommand",
                "-p8080:80",
                "-lother=io.aw-gateway.resources",
                "-itlabel=cm",
                "--label",
                "com.example=2",
                "--label=color=blue",
            ],
        )
        .unwrap();
    }
}

#[test]
fn raw_conflicts_are_checked_only_on_effective_managed_configuration() {
    let raw = format!("{TARGET}runtime.extra_run_args = [\"--memory=128m\", \"-c2\"]");
    assert!(
        parse(&raw)
            .unwrap()
            .effective_target("default")
            .unwrap()
            .resources
            .is_none()
    );
    let inherited = raw + "\n[target_defaults]\nresources.cpu_limit = 1";
    let err = parse(&inherited).unwrap_err();
    assert!(format!("{err:#}").contains("runtime.extra_run_args"));
    let cleared = format!(
        "{TARGET}runtime.extra_run_args = []\n[target_defaults]\nresources.memory_limit_mib = 128\nruntime.extra_run_args = [\"--cpus=1\"]"
    );
    parse(&cleared).unwrap();
}
