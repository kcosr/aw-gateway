use super::*;
use std::fs;

fn gateway(target: &str) -> GatewayConfig {
    toml::from_str(&format!(
        "schema_version = '1'\n[targets.default]\nname = 'dev'\nimage = 'org/dev'\n{target}"
    ))
    .unwrap()
}

#[test]
fn core_limit_choices_are_independent_and_include_marker_services() {
    for (ssh, worker, expected) in [
        (false, false, vec![]),
        (true, false, vec!["container-sshd"]),
        (false, true, vec!["worker"]),
        (true, true, vec!["container-sshd", "worker"]),
    ] {
        let cfg = gateway(&format!(
            r#"
preserve_ssh_core_limit = {ssh}
local_ssh.backend = "published_port"
[[targets.default.container_agent.services]]
name = "worker"
command = ["worker"]
required = false
enablement = {{ kind = "user_marker" }}
preserve_core_limit = {worker}
[[targets.default.container_agent.services]]
name = "container-sshd"
command = ["/custom/start-ssh"]
"#
        ));
        cfg.validate().unwrap();
        let target = cfg.effective_target("default").unwrap();
        assert_eq!(target.core_limit_services(), expected);
    }
}

#[test]
fn ssh_core_limit_uses_each_ancestor_once_and_requires_an_active_endpoint() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"
[target_defaults]
image = "org/dev"
preserve_ssh_core_limit = true
container_agent.ssh_bridge.enabled = true
[[target_defaults.container_agent.services]]
name = "container-sshd"
command = ["sshd"]
[[target_defaults.container_agent.services]]
name = "worker"
command = ["worker"]
preserve_core_limit = true
[target_templates.base]
preserve_ssh_core_limit = true
[target_templates.left]
use = ["base"]
preserve_ssh_core_limit = false
[target_templates.right]
use = ["base"]
[targets.default]
name = "dev"
[targets.replaced]
name = "replaced"
use = ["left", "right"]
[[targets.replaced.container_agent.services]]
name = "worker"
command = ["replacement"]
[targets.exec]
name = "exec"
access.method = "runtime_exec"
[targets.no_bridge]
name = "no-bridge"
container_agent.ssh_bridge.enabled = false
"#,
    )
    .unwrap();
    cfg.validate().unwrap();
    let targets = cfg.effective_targets().unwrap();
    assert_eq!(
        targets["default"].core_limit_services(),
        ["container-sshd", "worker"]
    );
    assert!(targets["replaced"].core_limit_services().is_empty());
    for name in ["exec", "no_bridge"] {
        assert_eq!(targets[name].core_limit_services(), ["worker"]);
    }
}

#[test]
fn extending_a_service_retains_core_limit_unless_explicitly_cleared() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("base.toml"),
        r#"schema_version = "1"
[targets.default]
name = "dev"
image = "org/dev"
[[targets.default.container_agent.services]]
name = "first"
command = ["first"]
preserve_core_limit = true
[[targets.default.container_agent.services]]
name = "second"
command = ["second"]
preserve_core_limit = true
"#,
    )
    .unwrap();
    let path = dir.path().join("site.toml");
    fs::write(
        &path,
        r#"extends = "base.toml"
[[targets.default.container_agent.services]]
name = "first"
command = ["new-first"]
[[targets.default.container_agent.services]]
name = "second"
preserve_core_limit = false
"#,
    )
    .unwrap();
    let cfg = GatewayConfig::load(&path).unwrap();
    let target = cfg.effective_target("default").unwrap();
    assert!(!target.preserve_ssh_core_limit);
    assert_eq!(target.core_limit_services(), ["first"]);
}

#[test]
fn ssh_core_limit_requires_managed_sshd_on_both_backends() {
    for endpoint in [
        "local_ssh.backend = 'published_port'",
        "container_agent.ssh_bridge.enabled = true",
    ] {
        let cfg = gateway(&format!(
            r#"
{endpoint}
preserve_ssh_core_limit = true
container_agent.services = [{{ name = "other-sshd", command = ["sshd"] }}]
"#
        ));
        let err = cfg.validate().unwrap_err().to_string();
        assert!(
            err.contains("container-sshd") && err.contains("preserve_ssh_core_limit"),
            "{err}"
        );
    }
}

#[test]
fn service_core_limit_is_for_gateway_services_other_than_sshd() {
    for value in [true, false] {
        let cfg = gateway(&format!(
            r#"
[[targets.default.container_agent.services]]
name = "container-sshd"
command = ["sshd"]
preserve_core_limit = {value}
"#
        ));
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("preserve_ssh_core_limit"), "{err}");

        let guest: ContainerAgentFile = toml::from_str(&format!(
            r#"schema_version = "1"
[[container_agent.services]]
name = "worker"
command = ["worker"]
preserve_core_limit = {value}
"#
        ))
        .unwrap();
        let err = guest.validate().unwrap_err().to_string();
        assert!(err.contains("preserve_core_limit"), "{err}");
    }
}

#[test]
fn core_limit_options_are_literal_container_booleans() {
    for field in ["preserve_ssh_core_limit", "preserve_core_limit"] {
        let table = if field == "preserve_core_limit" {
            "[[targets.default.container_agent.services]]\nname = 'worker'\ncommand = ['worker']"
        } else {
            ""
        };
        for value in ["1", "'false'", "'{var.debug}'", "[]", "{}"] {
            let raw =
                format!("schema_version = '1'\n[targets.default]\n{table}\n{field} = {value}");
            assert!(toml::from_str::<GatewayConfig>(&raw).is_err(), "{raw}");
        }
        let raw =
            format!("schema_version = '1'\n[target_templates.vm]\nkind = 'modal'\n{field} = true");
        assert!(toml::from_str::<GatewayConfig>(&raw).is_err(), "{raw}");
        let raw = format!("schema_version = '1'\n{field} = true");
        assert!(toml::from_str::<ContainerAgentFile>(&raw).is_err(), "{raw}");
    }
}

#[test]
fn core_limit_rejects_only_selected_identity_consumers() {
    for (name, setting) in [
        ("worker", "preserve_core_limit = true"),
        ("container-sshd", ""),
    ] {
        let ssh = name == "container-sshd";
        let cfg = gateway(&format!(
            r#"
preserve_ssh_core_limit = {ssh}
container_agent.ssh_bridge.enabled = true
[[targets.default.container_agent.services]]
name = "{name}"
command = ["serve"]
{setting}
env.AW_IDENTITY_TOKEN = {{ inherit = "AW_IDENTITY_TOKEN" }}
"#
        ));
        let err = cfg.validate().unwrap_err().to_string();
        assert!(
            err.contains(name) && err.contains("deployment identity"),
            "{err}"
        );
    }

    let relay =
        inherited_access_flow_relay("kind = 'bearer_environment'\nvariable = 'AW_IDENTITY_TOKEN'");
    let cfg = gateway(&format!(
        r#"
use = ["identity-consumer"]
[[targets.default.container_agent.services]]
name = "worker"
command = ["serve"]
preserve_core_limit = true
{INHERITED_IDENTITY_SERVICE}
{relay}
"#
    ));
    cfg.validate().unwrap();
    let target = cfg.effective_target("default").unwrap();
    assert!(target.container_agent.needs_identity_token());
    assert_eq!(target.core_limit_services(), ["worker"]);
}
