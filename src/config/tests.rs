use super::*;
use access_identity::{IdentityPresentation, SensitiveBearer};
use std::time::Duration;

mod core_limits;
mod networking;

#[test]
fn sample_gateway_config_validates() {
    let cfg: GatewayConfig = toml::from_str(crate::gateway::DEFAULT_GATEWAY_CONFIG).unwrap();
    cfg.validate().unwrap();
}

#[test]
fn context_vars_allow_declared_context_templates_in_gateway_owned_fields() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[context_vars.tenant]
required = true
format = "slug"
description = "Tenant namespace"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}-{context.tenant}"

[targets.default.workspace]
path = "{home}/aw-gateway/{context.tenant}/{target}"
state_dir = ".state-{context.tenant}"

[targets.default.control_sockets]
host_dir = "/tmp/aw-gateway/{context.tenant}/{runtime_id}"
"#,
    )
    .unwrap();

    cfg.validate().unwrap();
}

#[test]
fn context_vars_reject_unknown_context_template_keys() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[context_vars.tenant]
required = true
format = "slug"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}-{context.workspace}"
"#,
    )
    .unwrap();

    let err = format!("{:#}", cfg.validate().unwrap_err());
    assert!(err.contains("context.workspace"), "{err}");
}

#[test]
fn context_vars_are_not_allowed_in_launch_process_templates() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[context_vars.tenant]
required = false
format = "slug"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[launches.agent]
target = "default"
command = ["agent", "{context.tenant}"]
"#,
    )
    .unwrap();

    let err = format!("{:#}", cfg.validate().unwrap_err());
    assert!(
        err.contains("unknown interpolation variable {context.tenant}"),
        "{err}"
    );
}

#[test]
fn required_context_rejects_fixed_target_name_without_required_key() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[context_vars.tenant]
required = true
format = "slug"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"
"#,
    )
    .unwrap();

    let err = format!("{:#}", cfg.validate().unwrap_err());
    assert!(
        err.contains("must reference required context key {context.tenant}"),
        "{err}"
    );
}

// The peer build leaves [http] to its own listener.
#[cfg(not(feature = "peer"))]
#[test]
fn http_config_defaults_to_disabled_loopback_none_auth() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"
"#,
    )
    .unwrap();
    cfg.validate().unwrap();

    assert!(!cfg.http.enabled);
    assert_eq!(cfg.http.listen, "127.0.0.1:8080");
    assert!(cfg.http.enabled_actions.is_empty());
    assert_eq!(cfg.http.auth.auth_type, HttpAuthType::None);
    assert!(cfg.http.auth.token.is_none());
}

// The peer build leaves [http] to its own listener.
#[cfg(not(feature = "peer"))]
#[test]
fn http_config_validates_bearer_token_rules() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[http]
enabled = true
listen = "127.0.0.1:8080"
enabled_actions = ["status"]

[http.auth]
type = "bearer"
token = "secret-token"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"
"#,
    )
    .unwrap();
    cfg.validate().unwrap();

    let missing_token: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[http]
enabled = true
enabled_actions = ["status"]

[http.auth]
type = "bearer"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"
"#,
    )
    .unwrap();
    let err = missing_token.validate().unwrap_err().to_string();
    assert!(err.contains("token is required"), "{err}");

    let unexpected_token: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[http]
enabled = true
enabled_actions = ["status"]

[http.auth]
type = "none"
token = "secret-token"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"
"#,
    )
    .unwrap();
    let err = unexpected_token.validate().unwrap_err().to_string();
    assert!(err.contains("only valid"), "{err}");

    let multiline_token: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[http]
enabled = true
enabled_actions = ["status"]

[http.auth]
type = "bearer"
token = """
secret
token
"""

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"
"#,
    )
    .unwrap();
    let err = multiline_token.validate().unwrap_err().to_string();
    assert!(err.contains("single line"), "{err}");
}

// The peer build leaves [http] to its own listener.
#[cfg(not(feature = "peer"))]
#[test]
fn http_config_rejects_empty_actions_forbidden_actions_and_alias_fields() {
    let empty_actions: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[http]
enabled = true

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"
"#,
    )
    .unwrap();
    let err = empty_actions.validate().unwrap_err().to_string();
    assert!(
        err.contains("http.enabled_actions must not be empty"),
        "{err}"
    );

    for action in ["connect", "add-key", "client-config", "bogus"] {
        let cfg: GatewayConfig = toml::from_str(&format!(
            r#"
schema_version = "1"

[http]
enabled = true
enabled_actions = ["{action}"]

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{{image_slug}}"
"#
        ))
        .unwrap();
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("http.enabled_actions"), "{action}: {err}");
    }

    for retired_field in ["token_file", "bearer_token"] {
        let err = toml::from_str::<GatewayConfig>(&format!(
            r#"
schema_version = "1"

[http]
enabled = true
enabled_actions = ["status"]

[http.auth]
type = "bearer"
token = "secret"
{retired_field} = "retired"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{{image_slug}}"
"#
        ))
        .unwrap_err();
        assert!(
            err.to_string().contains("unknown field"),
            "{retired_field}: {err}"
        );
    }
}

#[test]
fn client_config_rejects_retired_alias_template_key() {
    let err = toml::from_str::<GatewayConfig>(
        r#"
schema_version = "1"

[client_config]
alias_template = "aw-{target}"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"
"#,
    )
    .unwrap_err();
    assert!(err.to_string().contains("unknown field"), "{err}");
}

// The peer build leaves [http] to its own listener.
#[cfg(not(feature = "peer"))]
#[test]
fn http_config_requires_bearer_auth_for_enabled_non_loopback_listen() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[http]
enabled = true
listen = "0.0.0.0:8080"
enabled_actions = ["status"]

[http.auth]
type = "none"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"
"#,
    )
    .unwrap();
    let err = format!("{:#}", cfg.validate().unwrap_err());
    assert!(
        err.contains("bearer") && err.contains("non-loopback"),
        "{err}"
    );

    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[http]
enabled = true
listen = "0.0.0.0:8080"
enabled_actions = ["status"]

[http.auth]
type = "bearer"
token = "secret-token"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"
"#,
    )
    .unwrap();
    cfg.validate().unwrap();
}

// The peer build leaves [http] to its own listener.
#[cfg(not(feature = "peer"))]
#[test]
fn http_config_non_loopback_none_auth_is_allowed_when_disabled() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[http]
enabled = false
listen = "0.0.0.0:8080"

[http.auth]
type = "none"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"
"#,
    )
    .unwrap();
    cfg.validate().unwrap();
}

// The peer build leaves [http] to its own listener.
#[cfg(not(feature = "peer"))]
#[test]
fn http_config_rejects_non_socket_listen() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[http]
enabled = true
listen = "localhost:8080"
enabled_actions = ["status"]

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"
"#,
    )
    .unwrap();
    let err = format!("{:#}", cfg.validate().unwrap_err());
    assert!(err.contains("parse http.listen"), "{err}");
}

#[test]
fn target_workspace_cleanup_defaults_to_never() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"
"#,
    )
    .unwrap();
    cfg.validate().unwrap();

    assert_eq!(
        cfg.effective_target("default").unwrap().workspace.cleanup,
        WorkspaceCleanup::Never
    );
}

#[test]
fn target_workspace_cleanup_accepts_ephemeral_target_workspace() {
    for value in ["success", "always"] {
        let cfg: GatewayConfig = toml::from_str(&format!(
            r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "ephemeral"
ephemeral_name = "worker-{{session_id}}"
stop_when_idle = true
[targets.default.workspace]
path = "{{home}}/.cache/aw-gateway/workspaces/{{target}}-{{session_id}}"
cleanup = "{value}"

[targets.default.idle_cleanup]
owner = "gateway"
action = "exit_container"
"#
        ))
        .unwrap();
        cfg.validate().unwrap();
    }
}

#[test]
fn target_workspace_cleanup_rejects_fixed_targets() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"
[targets.default.workspace]
path = "{home}/.cache/aw-gateway/workspaces/{target}-{session_id}"
cleanup = "always"

[targets.default.idle_cleanup]
owner = "gateway"
action = "exit_container"
"#,
    )
    .unwrap();

    let err = format!("{:#}", cfg.validate().unwrap_err());
    assert!(
        err.contains("workspace.cleanup requires mode = \"ephemeral\""),
        "{err}"
    );
}

#[test]
fn fixed_target_rejects_inherited_cleanup_default() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[target_defaults.workspace]
path = "{home}/.cache/aw-gateway/workspaces/{target}-{session_id}"
cleanup = "always"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"
"#,
    )
    .unwrap();

    let err = format!("{:#}", cfg.validate().unwrap_err());
    assert!(
        err.contains("workspace.cleanup requires mode = \"ephemeral\""),
        "{err}"
    );
}

#[test]
fn target_workspace_cleanup_rejects_workspace_without_session_id() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "ephemeral"
ephemeral_name = "worker-{session_id}"
stop_when_idle = true
[targets.default.workspace]
path = "{home}/.cache/aw-gateway/workspaces/{target}"
cleanup = "success"

[targets.default.idle_cleanup]
owner = "gateway"
action = "exit_container"
"#,
    )
    .unwrap();

    let err = format!("{:#}", cfg.validate().unwrap_err());
    assert!(
        err.contains("workspace.cleanup requires workspace.path to reference {session_id}"),
        "{err}"
    );
}

#[test]
fn target_workspace_cleanup_rejects_workspace_outside_aw_gateway_component() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "ephemeral"
ephemeral_name = "worker-{session_id}"
stop_when_idle = true
[targets.default.workspace]
path = "{home}/sessions/{target}-{session_id}"
cleanup = "always"

[targets.default.idle_cleanup]
owner = "gateway"
action = "exit_container"
"#,
    )
    .unwrap();

    let err = format!("{:#}", cfg.validate().unwrap_err());
    assert!(
        err.contains(
            "workspace.cleanup requires workspace.path under an aw-gateway path component"
        ),
        "{err}"
    );
}

#[test]
fn target_workspace_cleanup_requires_gateway_owned_exit_cleanup() {
    for (name, idle_cleanup, expected) in [
        (
            "missing",
            "",
            "workspace.cleanup requires gateway-owned idle_cleanup",
        ),
        (
            "agent",
            r#"
[targets.default.idle_cleanup]
owner = "agent"
action = "exit_container"
"#,
            "workspace.cleanup requires gateway-owned exit_container idle_cleanup",
        ),
        (
            "none-action",
            r#"
[targets.default.idle_cleanup]
owner = "gateway"
action = "none"
"#,
            "workspace.cleanup requires gateway-owned exit_container idle_cleanup",
        ),
        (
            "preserve",
            r#"
[targets.default.idle_cleanup]
owner = "gateway"
action = "exit_container"
preserve_processes = ["tmux"]
"#,
            "workspace.cleanup does not support preserve_processes",
        ),
    ] {
        let cfg: GatewayConfig = toml::from_str(&format!(
            r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "ephemeral"
ephemeral_name = "worker-{{session_id}}"
stop_when_idle = true
[targets.default.workspace]
path = "{{home}}/.cache/aw-gateway/workspaces/{{target}}-{{session_id}}"
cleanup = "always"
{idle_cleanup}
"#
        ))
        .unwrap();

        let err = format!("{:#}", cfg.validate().unwrap_err());
        assert!(err.contains(expected), "{name}: {err}");
    }
}

#[test]
fn path_segment_names_reject_dot_segments() {
    assert!(validate_name("target", ".").is_err());
    assert!(validate_name("target", "..").is_err());
    assert!(validate_name("target", "...").is_err());
    assert!(validate_name("target", ".hidden").is_err());
    assert!(validate_name("target", "-flag").is_err());
    validate_name("target", "dev.shell-1").unwrap();
    validate_name("target", "_dev.shell-1").unwrap();
}

#[test]
fn control_sockets_defaults_and_overrides_are_effective() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[targets.custom.control_sockets]
container_dir = "/tmp/aw-gateway"

[targets.custom]
image = "ubuntu/custom"
mode = "fixed"
name = "{image_slug}"
"#,
    )
    .unwrap();
    cfg.validate().unwrap();

    let default_target = cfg.effective_target("default").unwrap();
    let default = &default_target.control_sockets;
    assert_eq!(default.host_dir, "/run/user/{uid}/aw-gateway/{runtime_id}");
    assert_eq!(default.container_dir, "/run/aw-gateway");

    let custom_target = cfg.effective_target("custom").unwrap();
    let custom = &custom_target.control_sockets;
    assert_eq!(custom.host_dir, "/run/user/{uid}/aw-gateway/{runtime_id}");
    assert_eq!(custom.container_dir, "/tmp/aw-gateway");
}

#[test]
fn control_sockets_global_override_can_be_overlaid_per_target() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[target_defaults.control_sockets]
host_dir = "/tmp/aw/{runtime_id}"
container_dir = "/run/global"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[targets.default.control_sockets]
host_dir = "/var/run/aw/{runtime_id}"
"#,
    )
    .unwrap();
    cfg.validate().unwrap();

    let target = cfg.effective_target("default").unwrap();
    let effective = &target.control_sockets;
    assert_eq!(effective.host_dir, "/var/run/aw/{runtime_id}");
    assert_eq!(effective.container_dir, "/run/global");
}

#[test]
fn gateway_config_rejects_old_socket_path_sources() {
    for (config, expected) in [
        (
            r#"
schema_version = "1"

[container_agent]
control_socket = "/run/aw-gateway/agent.sock"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"
"#,
            "unknown field `container_agent`",
        ),
        (
            r#"
schema_version = "1"

[target_defaults.container_agent.ssh_bridge]
enabled = true
socket = "/run/aw-gateway/ssh.sock"
target = "127.0.0.1:22"
mode = "0600"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"
"#,
            "container_agent.ssh_bridge.socket is managed by control_sockets.container_dir",
        ),
    ] {
        let err = match toml::from_str::<GatewayConfig>(config) {
            Ok(cfg) => format!("{:#}", cfg.validate().unwrap_err()),
            Err(err) => err.to_string(),
        };
        assert!(err.contains(expected), "{err}");
    }
}

#[test]
fn standalone_agent_config_still_accepts_explicit_socket_paths() {
    let cfg: ContainerAgentFile = toml::from_str(
        r#"
schema_version = "1"

[container_agent]
control_socket = "/run/aw-gateway/agent.sock"

[container_agent.ssh_bridge]
enabled = true
socket = "/run/aw-gateway/ssh.sock"
target = "127.0.0.1:22"
mode = "0600"
"#,
    )
    .unwrap();
    cfg.validate().unwrap();
}

#[test]
fn container_ssh_policy_defaults_to_allowing_transfers() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"
"#,
    )
    .unwrap();
    let target = cfg.effective_target("default").unwrap();
    assert_eq!(target.container_ssh.transfer.sftp, SftpTransferMode::Allow);
    assert_eq!(
        target.container_ssh.transfer.legacy_scp,
        LegacyScpTransferMode::Allow
    );
    cfg.validate().unwrap();
}

#[test]
fn container_ssh_policy_allows_independent_transfer_controls() {
    for (sftp, legacy_scp) in [
        (SftpTransferMode::Allow, LegacyScpTransferMode::Allow),
        (SftpTransferMode::Allow, LegacyScpTransferMode::Deny),
        (SftpTransferMode::Deny, LegacyScpTransferMode::Allow),
        (SftpTransferMode::Deny, LegacyScpTransferMode::Inbound),
        (SftpTransferMode::Deny, LegacyScpTransferMode::Outbound),
    ] {
        let cfg: GatewayConfig = toml::from_str(&format!(
            r#"
schema_version = "1"

[target_defaults.container_ssh.transfer]
sftp = "{}"
legacy_scp = "{}"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{{image_slug}}"
"#,
            toml_transfer_mode(sftp),
            toml_legacy_scp_mode(legacy_scp),
        ))
        .unwrap();
        cfg.validate().unwrap();
        let target = cfg.effective_target("default").unwrap();
        assert_eq!(target.container_ssh.transfer.sftp, sftp);
        assert_eq!(target.container_ssh.transfer.legacy_scp, legacy_scp);
    }
}

fn toml_transfer_mode(mode: SftpTransferMode) -> &'static str {
    match mode {
        SftpTransferMode::Allow => "allow",
        SftpTransferMode::Deny => "deny",
    }
}

fn toml_legacy_scp_mode(mode: LegacyScpTransferMode) -> &'static str {
    match mode {
        LegacyScpTransferMode::Allow => "allow",
        LegacyScpTransferMode::Deny => "deny",
        LegacyScpTransferMode::Inbound => "inbound",
        LegacyScpTransferMode::Outbound => "outbound",
    }
}

#[test]
fn bootstrap_mounts_and_identity_validate() {
    let cfg = r#"
schema_version = "1"

[[target_defaults.container_mounts]]
source = "{state_dir}/bootstrap/aw-container-agent"
target = "/opt/aw-gateway/bin/aw-container-agent"
mode = "ro"
selinux_relabel = "none"

[[targets.default.container_mounts]]
source = "{state_dir}/bootstrap/target-only"
target = "/opt/aw-gateway/target-only"
mode = "ro"

[target_defaults.container_bootstrap]
enabled = true
entrypoint = "/opt/aw-gateway/bin/aw-container-bootstrap"
agent_program = "/opt/aw-gateway/bin/aw-container-agent"

[[target_defaults.container_bootstrap_steps]]
name = "validate-agent"
required = true
user = "root"
command = ["/usr/bin/test", "-x", "/opt/aw-gateway/bin/aw-container-agent"]

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[targets.default.identity]
bootstrap_user = "root"
session_user = "awuser"
session_uid = "{uid}"
session_gid = "{gid}"
session_home = "/home/awuser"
session_shell = "/bin/bash"
"#;
    let cfg: GatewayConfig = toml::from_str(cfg).unwrap();
    cfg.validate().unwrap();
    let target = cfg.effective_target("default").unwrap();
    assert_eq!(
        target.container_mounts[0].selinux_relabel,
        Some(SelinuxRelabel::None)
    );
    assert_eq!(target.container_mounts[1].selinux_relabel, None);
}

#[test]
fn bootstrap_file_load_rejects_old_schema_before_required_field_validation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("container-bootstrap.toml");
    std::fs::write(
        &path,
        r#"
schema_version = "1"
agent_program = "/opt/aw-gateway/bin/aw-container-agent"
agent_config = "/home/awuser/.aw-gateway/containers/default/container-agent.toml"

[identity]
session_user = "awuser"
session_uid = 2450
session_gid = 2450
session_home = "/home/awuser"
session_shell = "/bin/bash"
state_dir = "/home/awuser/.aw-gateway/containers/default"
"#,
    )
    .unwrap();

    let err = ContainerBootstrapFile::load(&path).unwrap_err();
    let message = err.to_string();
    assert!(message.contains("unsupported bootstrap schema_version"));
    assert!(!message.contains("missing field"));
}

#[test]
fn literal_session_user_requires_explicit_uid_and_gid() {
    let cfg = r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[targets.default.identity]
session_user = "awuser"
"#;
    let cfg: GatewayConfig = toml::from_str(cfg).unwrap();
    let err = cfg.validate().unwrap_err();
    assert!(
        err.to_string()
            .contains("literal session_user requires explicit session_uid and session_gid")
    );
}

#[test]
fn bootstrap_identity_rejects_passwd_delimiters() {
    for (field, home, shell, state_dir) in [
        ("session_home", "/home/aw:user", "/bin/bash", "/state"),
        ("session_home", "/home/aw\nuser", "/bin/bash", "/state"),
        ("session_shell", "/home/awuser", "/bin/ba:sh", "/state"),
        ("session_shell", "/home/awuser", "/bin/ba\rsh", "/state"),
        ("state_dir", "/home/awuser", "/bin/bash", "/sta\0te"),
    ] {
        let identity = BootstrapIdentity {
            session_user: "awuser".into(),
            session_uid: 2450,
            session_gid: 2450,
            session_home: home.into(),
            session_shell: shell.into(),
            state_dir: state_dir.into(),
        };
        let err = identity.validate().unwrap_err();
        assert!(
            err.to_string().contains(field),
            "expected {field} in error, got {err}"
        );
    }
}

#[test]
fn rejects_missing_default_target() {
    let cfg = r#"
schema_version = "1"
default_target = "missing"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"
"#;
    let cfg: GatewayConfig = toml::from_str(cfg).unwrap();
    assert!(cfg.validate().is_err());
}

#[test]
fn rejects_unknown_interpolation_variables() {
    let cfg = r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{missing}"
"#;
    let cfg: GatewayConfig = toml::from_str(cfg).unwrap();
    assert!(cfg.validate().is_err());
}

#[test]
fn accepts_gateway_owned_exit_cleanup() {
    let cfg = r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[targets.default.idle_cleanup]
owner = "gateway"
action = "exit_container"
"#;
    let cfg: GatewayConfig = toml::from_str(cfg).unwrap();
    assert!(cfg.validate().is_ok());
}

#[test]
fn rejects_gateway_owned_process_reaping() {
    let cfg = r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[targets.default.idle_cleanup]
owner = "gateway"
action = "reap_processes"
"#;
    let cfg: GatewayConfig = toml::from_str(cfg).unwrap();
    assert!(cfg.validate().is_err());
}

#[test]
fn rejects_unsupported_ssh_bridge_group_mode() {
    let cfg = r#"
schema_version = "1"

[container_agent.ssh_bridge]
enabled = true
socket = "{container_state_dir}/ssh.sock"
mode = "0660"
"#;
    let cfg: ContainerAgentFile = toml::from_str(cfg).unwrap();
    assert!(cfg.validate().is_err());
}

#[test]
fn listen_mode_allows_omitted_port_for_dynamic_allocation() {
    let cfg = r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[targets.default.local_ssh]
mode = "listen"
host = "127.0.0.1"
"#;
    let cfg: GatewayConfig = toml::from_str(cfg).unwrap();
    cfg.validate().unwrap();
}

#[test]
fn local_ssh_allows_published_port_backend() {
    let cfg = r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[targets.default.local_ssh]
mode = "listen"
backend = "published_port"
readiness = "ssh_only"
host = "127.0.0.1"
"#;
    let cfg: GatewayConfig = toml::from_str(cfg).unwrap();
    cfg.validate().unwrap();
}

#[test]
fn local_ssh_allows_direct_published_port_backend_for_fixed_ssh_targets() {
    let cfg = r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[targets.default.local_ssh]
mode = "direct"
backend = "published_port"
readiness = "ssh_only"
host = "127.0.0.1"
port = 40222
"#;
    let cfg: GatewayConfig = toml::from_str(cfg).unwrap();
    cfg.validate().unwrap();
}

#[test]
fn local_ssh_direct_allows_agent_control_readiness_on_non_apple_runtimes() {
    let cfg = r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[targets.default.local_ssh]
mode = "direct"
backend = "published_port"
"#;
    let cfg: GatewayConfig = toml::from_str(cfg).unwrap();
    cfg.validate().unwrap();
}

#[test]
fn local_ssh_direct_requires_published_port_backend() {
    let cfg = r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[targets.default.local_ssh]
mode = "direct"
backend = "socket"
"#;
    let cfg: GatewayConfig = toml::from_str(cfg).unwrap();
    let err = cfg.validate().unwrap_err().to_string();
    assert!(err.contains("published_port"), "{err}");
}

#[test]
fn local_ssh_direct_rejects_non_127_hosts() {
    for host in ["::1", "0.0.0.0"] {
        let cfg = format!(
            r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{{image_slug}}"

[targets.default.local_ssh]
mode = "direct"
backend = "published_port"
host = "{host}"
"#
        );
        let cfg: GatewayConfig = toml::from_str(&cfg).unwrap();
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("direct host must be 127.0.0.1"), "{err}");
    }
}

#[test]
fn local_ssh_direct_rejects_ephemeral_targets() {
    let cfg = r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "ephemeral"
ephemeral_name = "{image_slug}-{session_id}"
stop_when_idle = true

[targets.default.local_ssh]
mode = "direct"
backend = "published_port"
"#;
    let cfg: GatewayConfig = toml::from_str(cfg).unwrap();
    let err = cfg.validate().unwrap_err().to_string();
    assert!(err.contains("mode = \"fixed\""), "{err}");
}

#[test]
fn local_ssh_direct_rejects_stop_when_idle() {
    let cfg = r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"
stop_when_idle = true

[targets.default.local_ssh]
mode = "direct"
backend = "published_port"
"#;
    let cfg: GatewayConfig = toml::from_str(cfg).unwrap();
    let err = cfg.validate().unwrap_err().to_string();
    assert!(err.contains("stop_when_idle"), "{err}");
}

#[test]
fn local_ssh_direct_rejects_agent_owned_idle_cleanup() {
    let cfg = r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[targets.default.local_ssh]
mode = "direct"
backend = "published_port"

[targets.default.idle_cleanup]
owner = "agent"
action = "exit_container"
"#;
    let cfg: GatewayConfig = toml::from_str(cfg).unwrap();
    let err = cfg.validate().unwrap_err().to_string();
    assert!(err.contains("agent-owned idle_cleanup"), "{err}");
}

#[test]
fn local_ssh_direct_rejects_container_agent_owned_idle_cleanup() {
    let cfg = r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[targets.default.local_ssh]
mode = "direct"
backend = "published_port"

[targets.default.container_agent.idle_cleanup]
owner = "agent"
action = "exit_container"
"#;
    let cfg: GatewayConfig = toml::from_str(cfg).unwrap();
    let err = cfg.validate().unwrap_err().to_string();
    assert!(err.contains("agent-owned idle_cleanup"), "{err}");
}

#[test]
fn apple_container_runtime_validates_without_host_preflight() {
    let cfg = r#"
schema_version = "1"

[runtime]
type = "apple_container"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[targets.default.local_ssh]
backend = "published_port"
readiness = "ssh_only"

[target_defaults.container_agent]
control_socket = false
"#;
    let cfg: GatewayConfig = toml::from_str(cfg).unwrap();
    cfg.validate().unwrap();
    assert_eq!(
        cfg.runtime.runtime_type,
        ContainerRuntimeType::AppleContainer
    );
}

#[test]
fn apple_container_rejects_active_container_mount_relabel_and_accepts_none() {
    let config = |relabel: &str| {
        format!(
            r#"
schema_version = "1"

[runtime]
type = "apple_container"

[target_defaults.container_agent]
control_socket = false

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{{image_slug}}"

[[targets.default.container_mounts]]
source = "/opt/shared"
target = "/mnt/shared"
mode = "ro"
selinux_relabel = "{relabel}"

[targets.default.local_ssh]
backend = "published_port"
readiness = "ssh_only"
"#
        )
    };

    for relabel in ["shared", "private"] {
        let cfg: GatewayConfig = toml::from_str(&config(relabel)).unwrap();
        let err = cfg.validate().unwrap_err().to_string();
        assert!(
            err.contains("container_mounts[0].selinux_relabel")
                && err.contains("must be \"none\"")
                && err.contains("apple_container"),
            "{err}"
        );
    }

    let cfg: GatewayConfig = toml::from_str(&config("none")).unwrap();
    cfg.validate().unwrap();
}

#[test]
fn target_access_defaults_to_ssh() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"
"#,
    )
    .unwrap();

    cfg.validate().unwrap();
    let target = cfg.effective_target("default").unwrap();
    assert_eq!(target.access.method, TargetAccessMethod::Ssh);
}

#[test]
fn runtime_exec_access_clears_inherited_ssh_transport() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[target_defaults.local_ssh]
backend = "socket"

[target_defaults.container_agent.ssh_bridge]
enabled = true

[[target_defaults.container_agent.services]]
name = "container-sshd"
command = ["/opt/aw-gateway/bin/start-container-sshd"]

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[targets.default.access]
method = "runtime_exec"
"#,
    )
    .unwrap();

    cfg.validate().unwrap();
    let target = cfg.effective_target("default").unwrap();
    assert_eq!(target.access.method, TargetAccessMethod::RuntimeExec);
    assert!(target.local_ssh.is_none());
    assert!(target.container_agent.ssh_bridge.is_none());
    assert!(
        target
            .container_agent
            .services
            .iter()
            .all(|service| service.name != "container-sshd")
    );
}

const RUNTIME_EXEC_INHERITED_AGENT_CONFIG: &str = r#"
schema_version = "1"

[target_defaults.access]
method = "runtime_exec"

# IDENTITY_CONSUMER

[targets.default]
use = ["identity-consumer"]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"
"#;

fn runtime_exec_with_inherited_agent(fragment: &str) -> GatewayConfig {
    let raw = RUNTIME_EXEC_INHERITED_AGENT_CONFIG.replace("# IDENTITY_CONSUMER", fragment);
    toml::from_str(&raw).unwrap()
}

fn inherited_access_flow_relay(presentation: &str) -> String {
    format!(
        r#"
[target_templates.identity-consumer.container_agent.access_flow_relay]
setup_timeout = "2s"
drain_timeout = "10s"
max_connections = 32
copy_buffer_bytes_per_direction = 16384

[target_templates.identity-consumer.container_agent.access_flow_relay.presentation]
{presentation}

[[target_templates.identity-consumer.container_agent.access_flow_relay.routes]]
name = "http"
listen = "127.0.0.1:3128"
allowed_destination_ports = [80]

[target_templates.identity-consumer.container_agent.access_flow_relay.routes.transport]
kind = "unix"
path = "/run/acl-proxy/transparent-http.sock"
"#
    )
}

const INHERITED_IDENTITY_SERVICE: &str = r#"
[[target_templates.identity-consumer.container_agent.services]]
name = "identity-consumer"
command = ["/bin/true"]

[target_templates.identity-consumer.container_agent.services.env]
AW_IDENTITY_TOKEN = { inherit = "AW_IDENTITY_TOKEN" }
"#;

#[test]
fn runtime_exec_rejects_every_effective_deployment_identity_consumer_mode() {
    let canonical_relay = inherited_access_flow_relay(
        "kind = \"bearer_environment\"\nvariable = \"AW_IDENTITY_TOKEN\"",
    );
    let custom_relay = inherited_access_flow_relay(
        "kind = \"bearer_environment\"\nvariable = \"AW_ACCESS_FLOW_TEST_TOKEN\"",
    );
    let combined = format!("{canonical_relay}\n{INHERITED_IDENTITY_SERVICE}");

    for (case, fragment) in [
        ("relay-canonical", canonical_relay),
        ("relay-custom", custom_relay),
        ("service-only", INHERITED_IDENTITY_SERVICE.to_string()),
        ("combined", combined),
    ] {
        let config = runtime_exec_with_inherited_agent(&fragment);
        for error in [
            config.effective_target("default").unwrap_err().to_string(),
            config.validate().unwrap_err().to_string(),
        ] {
            assert!(error.contains("runtime_exec"), "{case}: {error}");
            assert!(
                error.contains("deployment identity bearer consumers"),
                "{case}: {error}"
            );
            assert!(!error.contains("AW_IDENTITY_TOKEN"), "{case}: {error}");
            assert!(
                !error.contains("AW_ACCESS_FLOW_TEST_TOKEN"),
                "{case}: {error}"
            );
        }
    }
}

#[test]
fn runtime_exec_accepts_effective_agent_without_deployment_identity_consumers() {
    let disabled_relay = inherited_access_flow_relay("kind = \"disabled\"");
    let anonymous_relay = inherited_access_flow_relay("kind = \"anonymous\"");
    let ordinary_service = r#"
[[target_templates.identity-consumer.container_agent.services]]
name = "ordinary"
command = ["/bin/true"]

[target_templates.identity-consumer.container_agent.services.env]
ORDINARY = { value = "not-an-identity-token" }
"#;

    for (case, fragment) in [
        (
            "no-relay-or-service",
            "[target_templates.identity-consumer]".to_string(),
        ),
        ("disabled-relay", disabled_relay),
        ("anonymous-relay", anonymous_relay),
        ("ordinary-service", ordinary_service.to_string()),
    ] {
        let config = runtime_exec_with_inherited_agent(&fragment);
        config
            .validate()
            .unwrap_or_else(|error| panic!("{case}: {error}"));
        let target = config
            .effective_target("default")
            .unwrap_or_else(|error| panic!("{case}: {error}"));
        assert_eq!(target.access.method, TargetAccessMethod::RuntimeExec);
        assert!(!target.container_agent.needs_identity_token(), "{case}");
    }
}

#[test]
fn runtime_exec_access_rejects_same_layer_local_ssh() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[targets.default.access]
method = "runtime_exec"

[targets.default.local_ssh]
backend = "socket"
"#,
    )
    .unwrap();

    let err = format!("{:#}", cfg.validate().unwrap_err());
    assert!(err.contains("runtime_exec"), "{err}");
    assert!(err.contains("local_ssh"), "{err}");
}

#[test]
fn runtime_exec_access_rejects_same_layer_enabled_ssh_bridge() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[targets.default.access]
method = "runtime_exec"

[targets.default.container_agent.ssh_bridge]
enabled = true
"#,
    )
    .unwrap();

    let err = format!("{:#}", cfg.validate().unwrap_err());
    assert!(err.contains("runtime_exec"), "{err}");
    assert!(err.contains("ssh_bridge"), "{err}");
}

#[test]
fn runtime_exec_access_rejects_same_layer_container_sshd_service() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[targets.default.access]
method = "runtime_exec"

[[targets.default.container_agent.services]]
name = "container-sshd"
command = ["/opt/aw-gateway/bin/start-container-sshd"]
"#,
    )
    .unwrap();

    let err = format!("{:#}", cfg.validate().unwrap_err());
    assert!(err.contains("runtime_exec"), "{err}");
    assert!(err.contains("container-sshd"), "{err}");
}

#[test]
fn runtime_exec_access_rejects_later_ssh_transport_without_access_switch() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[target_defaults.access]
method = "runtime_exec"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[targets.default.local_ssh]
backend = "socket"
"#,
    )
    .unwrap();

    let err = format!("{:#}", cfg.validate().unwrap_err());
    assert!(err.contains("runtime_exec"), "{err}");
    assert!(err.contains("local_ssh"), "{err}");
}

#[test]
fn runtime_exec_bootstrap_requires_enabled_agent() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[target_defaults.container_agent]
enabled = false

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[targets.default.access]
method = "runtime_exec"

[targets.default.container_bootstrap]
enabled = true
"#,
    )
    .unwrap();

    let err = format!("{:#}", cfg.validate().unwrap_err());
    assert!(err.contains("runtime_exec"), "{err}");
    assert!(err.contains("container_agent.enabled = true"), "{err}");
}

#[test]
fn runtime_exec_agent_owned_cleanup_requires_agent_control() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[target_defaults.container_agent]
enabled = false

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[targets.default.access]
method = "runtime_exec"

[targets.default.idle_cleanup]
owner = "agent"
action = "exit_container"
"#,
    )
    .unwrap();

    let err = format!("{:#}", cfg.validate().unwrap_err());
    assert!(err.contains("runtime_exec"), "{err}");
    assert!(err.contains("container_agent.enabled"), "{err}");
}

#[test]
fn runtime_exec_container_agent_owned_cleanup_requires_agent_control() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[target_defaults.container_agent]
control_socket = false

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[targets.default.access]
method = "runtime_exec"

[targets.default.container_agent.idle_cleanup]
owner = "agent"
action = "exit_container"
"#,
    )
    .unwrap();

    let err = format!("{:#}", cfg.validate().unwrap_err());
    assert!(err.contains("runtime_exec"), "{err}");
    assert!(err.contains("container_agent.control_socket"), "{err}");
}

#[test]
fn apple_container_runtime_exec_validates_without_ssh_endpoint() {
    let cfg = r#"
schema_version = "1"

[runtime]
type = "apple_container"

[target_defaults.container_agent]
control_socket = false

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[targets.default.access]
method = "runtime_exec"
"#;
    let cfg: GatewayConfig = toml::from_str(cfg).unwrap();
    cfg.validate().unwrap();
    let target = cfg.effective_target("default").unwrap();
    assert_eq!(target.access.method, TargetAccessMethod::RuntimeExec);
    assert!(target.local_ssh.is_none());
}

#[test]
fn apple_container_runtime_exec_allows_disabled_agent_without_control_socket_field() {
    let cfg = r#"
schema_version = "1"

[runtime]
type = "apple_container"

[target_defaults.container_agent]
enabled = false

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[targets.default.access]
method = "runtime_exec"
"#;
    let cfg: GatewayConfig = toml::from_str(cfg).unwrap();
    cfg.validate().unwrap();
}

#[test]
fn apple_container_runtime_exec_rejects_enabled_control_socket() {
    let cfg = r#"
schema_version = "1"

[runtime]
type = "apple_container"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[targets.default.access]
method = "runtime_exec"
"#;
    let cfg: GatewayConfig = toml::from_str(cfg).unwrap();
    let err = format!("{:#}", cfg.validate().unwrap_err());
    assert!(err.contains("runtime_exec"), "{err}");
    assert!(err.contains("container_agent.control_socket"), "{err}");
}

#[test]
fn apple_container_runtime_exec_rejects_agent_owned_idle_cleanup() {
    let cfg = r#"
schema_version = "1"

[runtime]
type = "apple_container"

[target_defaults.container_agent]
control_socket = false

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[targets.default.access]
method = "runtime_exec"

[targets.default.idle_cleanup]
owner = "agent"
action = "exit_container"
"#;
    let cfg: GatewayConfig = toml::from_str(cfg).unwrap();
    let err = format!("{:#}", cfg.validate().unwrap_err());
    assert!(err.contains("runtime_exec"), "{err}");
    assert!(err.contains("agent-owned idle_cleanup"), "{err}");
}

#[test]
fn apple_container_runtime_exec_rejects_container_agent_owned_idle_cleanup() {
    let cfg = r#"
schema_version = "1"

[runtime]
type = "apple_container"

[target_defaults.container_agent]
control_socket = false

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[targets.default.access]
method = "runtime_exec"

[targets.default.container_agent.idle_cleanup]
owner = "agent"
action = "exit_container"
"#;
    let cfg: GatewayConfig = toml::from_str(cfg).unwrap();
    let err = format!("{:#}", cfg.validate().unwrap_err());
    assert!(err.contains("runtime_exec"), "{err}");
    assert!(err.contains("agent-owned idle_cleanup"), "{err}");
}

#[test]
fn apple_container_rejects_agent_control_readiness() {
    let cfg = r#"
schema_version = "1"

[runtime]
type = "apple_container"

[target_defaults.container_agent]
control_socket = false

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[targets.default.local_ssh]
backend = "published_port"
"#;
    let cfg: GatewayConfig = toml::from_str(cfg).unwrap();
    let err = cfg.validate().unwrap_err().to_string();
    assert!(err.contains("local_ssh.readiness"), "{err}");
    assert!(err.contains("ssh_only"), "{err}");
}

#[test]
fn apple_container_rejects_enabled_control_socket() {
    let cfg = r#"
schema_version = "1"

[runtime]
type = "apple_container"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[targets.default.local_ssh]
backend = "published_port"
readiness = "ssh_only"
"#;
    let cfg: GatewayConfig = toml::from_str(cfg).unwrap();
    let err = cfg.validate().unwrap_err().to_string();
    assert!(err.contains("container_agent.control_socket"), "{err}");
    assert!(err.contains("false"), "{err}");
}

#[test]
fn apple_container_rejects_docker_and_colima_runtime_fields() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[runtime]
type = "apple_container"
docker_host = "unix:///tmp/docker.sock"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"
"#,
    )
    .unwrap();
    let err = cfg.validate().unwrap_err().to_string();
    assert!(err.contains("runtime.docker_host"), "{err}");

    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[runtime]
type = "apple_container"
profile = "default"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"
"#,
    )
    .unwrap();
    let err = cfg.validate().unwrap_err().to_string();
    assert!(err.contains("runtime.profile"), "{err}");
}

#[test]
fn apple_container_rejects_socket_ssh_backend() {
    let cfg = r#"
schema_version = "1"

[runtime]
type = "apple_container"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[targets.default.local_ssh]
backend = "socket"
"#;
    let cfg: GatewayConfig = toml::from_str(cfg).unwrap();
    let err = cfg.validate().unwrap_err().to_string();
    assert!(err.contains("apple_container"), "{err}");
    assert!(err.contains("published_port"), "{err}");
}

#[test]
fn apple_container_requires_explicit_published_port_ssh_backend() {
    let cfg = r#"
schema_version = "1"

[runtime]
type = "apple_container"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"
"#;
    let cfg: GatewayConfig = toml::from_str(cfg).unwrap();
    let err = cfg.validate().unwrap_err().to_string();
    assert!(err.contains("local_ssh.backend"), "{err}");
    assert!(err.contains("published_port"), "{err}");
}

#[test]
fn local_ssh_rejects_ssh_only_with_socket_backend() {
    let cfg = r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[targets.default.local_ssh]
mode = "listen"
backend = "socket"
readiness = "ssh_only"
host = "127.0.0.1"
"#;
    let cfg: GatewayConfig = toml::from_str(cfg).unwrap();
    assert!(cfg.validate().is_err());
}

#[test]
fn local_ssh_non_loopback_host_is_rejected_for_local_client_modes() {
    let cfg = r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[targets.default.local_ssh]
mode = "proxy_command"
host = "0.0.0.0"
"#;
    let cfg: GatewayConfig = toml::from_str(cfg).unwrap();
    cfg.validate().unwrap();

    let cfg = r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[targets.default.local_ssh]
mode = "listen"
host = "0.0.0.0"
"#;
    let cfg: GatewayConfig = toml::from_str(cfg).unwrap();
    let err = format!("{:#}", cfg.validate().unwrap_err());
    assert!(err.contains("loopback-only"), "{err}");

    let cfg = r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[targets.default.local_ssh]
mode = "direct"
backend = "published_port"
host = "0.0.0.0"
"#;
    let cfg: GatewayConfig = toml::from_str(cfg).unwrap();
    let err = format!("{:#}", cfg.validate().unwrap_err());
    assert!(err.contains("127.0.0.1"), "{err}");
}

#[test]
fn env_value_requires_exactly_one_source() {
    let value = EnvValue {
        value: Some("a".into()),
        file: Some("/tmp/a".into()),
        inherit: None,
        interpolate: true,
        required: true,
    };
    assert!(value.validate().is_err());
}

#[test]
fn service_env_values_validate_sources_at_config_load() {
    for env in [
        r#"
[targets.default.container_agent.services.env.BAD]
"#,
        r#"
[targets.default.container_agent.services.env.BAD]
value = "a"
file = "/tmp/a"
"#,
    ] {
        let cfg: GatewayConfig = toml::from_str(&format!(
            r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{{image_slug}}"

[[targets.default.container_agent.services]]
name = "worker"
command = ["/bin/true"]
{env}
"#
        ))
        .unwrap();
        let err = format!("{:#}", cfg.validate().unwrap_err());
        assert!(
            err.contains("environment value must specify exactly one"),
            "{err}"
        );
    }
}

#[test]
fn env_value_renders_literal_values_and_file_paths_only() {
    let dir = tempfile::tempdir().unwrap();
    let token_file = dir.path().join("token");
    std::fs::write(&token_file, "token-{name}\n").unwrap();

    let literal_value = EnvValue {
        value: Some("token-{name}".into()),
        file: None,
        inherit: None,
        interpolate: true,
        required: true,
    };
    let file_value = EnvValue {
        value: None,
        file: Some("{dir}/token".into()),
        inherit: None,
        interpolate: true,
        required: true,
    };
    let vars = BTreeMap::from([
        ("dir".into(), dir.path().display().to_string()),
        ("name".into(), "workspace".into()),
    ]);

    assert_eq!(
        literal_value.resolve(&vars).unwrap(),
        Some("token-workspace".into())
    );
    assert_eq!(
        file_value.resolve(&vars).unwrap(),
        Some("token-{name}".into())
    );
}

#[test]
fn parses_duration_units() {
    assert_eq!(parse_duration("5m").unwrap(), Duration::from_secs(300));
    assert!(parse_duration("5").is_err());
    assert!(parse_duration("1d").is_err());
    assert!(parse_duration("5000000000000000000h").is_err());
}

#[test]
fn partial_logging_config_keeps_console_default() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[logging]
level = "debug"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"
"#,
    )
    .unwrap();
    assert!(cfg.logging.console);
}

#[test]
fn logging_max_files_is_bounded() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[logging]
max_files = 1025

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"
"#,
    )
    .unwrap();
    let err = cfg.validate().unwrap_err();
    assert!(err.to_string().contains("logging.max_files"), "{err:#}");
}

#[test]
fn host_steps_reject_process_health_checks() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[[target_defaults.host_steps]]
name = "bad"
command = ["/bin/true"]
health_check = { type = "process" }
"#,
    )
    .unwrap();
    assert!(cfg.validate().is_err());
}

#[test]
fn lifecycle_and_host_step_timeouts_validate() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[[target_defaults.lifecycle_steps]]
phase = "pre_start"
name = "prep"
command = ["/bin/true"]
timeout = "250ms"

[[target_defaults.host_steps]]
name = "firewall"
command = ["/bin/true"]
timeout = "2m"
"#,
    )
    .unwrap();
    cfg.validate().unwrap();
    let target = cfg.effective_target("default").unwrap();
    assert_eq!(target.lifecycle_steps[0].timeout.as_deref(), Some("250ms"));
    assert_eq!(target.host_steps[0].timeout.as_deref(), Some("2m"));
}

#[test]
fn lifecycle_and_host_step_timeouts_reject_invalid_durations() {
    for (config, expected) in [
        (
            r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[[target_defaults.lifecycle_steps]]
phase = "pre_start"
name = "prep"
command = ["/bin/true"]
timeout = "5"
"#,
            "missing an explicit unit",
        ),
        (
            r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[[target_defaults.host_steps]]
name = "firewall"
command = ["/bin/true"]
timeout = "1d"
"#,
            "unsupported duration unit",
        ),
    ] {
        let cfg: GatewayConfig = toml::from_str(config).unwrap();
        let err = format!("{:#}", cfg.validate().unwrap_err());
        assert!(err.contains(expected), "{err}");
    }
}

#[test]
fn client_config_rejects_newline_scalars() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[client_config]
host = "example.com\nProxyCommand bad"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"
"#,
    )
    .unwrap();
    assert!(cfg.validate().is_err());
}

#[test]
fn disabled_agent_allows_no_services_or_bridge() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[target_defaults.container_agent]
enabled = false

[target_defaults.container_agent.ssh_bridge]
enabled = false
"#,
    )
    .unwrap();
    cfg.validate().unwrap();
}

#[test]
fn held_start_requires_agent_control_and_agent_readiness() {
    let agent = "[container_agent]\nstart_services_after_post_start_host = true";
    for setting in ["control_socket = false", "enabled = false"] {
        let cfg: ContainerAgentFile =
            toml::from_str(&format!("schema_version = \"1\"\n{agent}\n{setting}")).unwrap();
        assert!(
            cfg.validate()
                .unwrap_err()
                .to_string()
                .contains("enabled agent with a control socket")
        );
    }

    let gateway = r#"
schema_version = "1"
[target_defaults.container_agent]
start_services_after_post_start_host = true
[targets.default]
image = "test"
name = "{image_slug}"
[targets.default.local_ssh]
backend = "published_port"
readiness = "ssh_only"
"#;
    let cfg: GatewayConfig = toml::from_str(gateway).unwrap();
    let err = cfg.validate().unwrap_err();
    assert!(format!("{err:#}").contains("ssh_only"), "{err:#}");

    let cfg: GatewayConfig = toml::from_str(&format!(
        "{gateway}\n[targets.default.container_agent]\nstart_services_after_post_start_host = false"
    ))
    .unwrap();
    cfg.validate().unwrap();
    assert!(
        !cfg.effective_target("default")
            .unwrap()
            .container_agent
            .start_services_after_post_start_host
    );
}

#[test]
fn enabled_agent_allows_disabled_control_socket() {
    let cfg: ContainerAgentFile = toml::from_str(
        r#"
schema_version = "1"

[container_agent]
control_socket = false

[[container_agent.services]]
name = "sshd"
command = ["/bin/true"]
"#,
    )
    .unwrap();
    cfg.validate().unwrap();
    assert_eq!(
        cfg.container_agent.control_socket,
        Some(ControlSocketConfig::Enabled(false))
    );
}

#[test]
fn target_runtime_and_env_knobs_validate() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu"
mode = "fixed"
name = "{image_slug}"

[targets.default.runtime]
extra_run_args = ["--cap-add", "SYS_ADMIN"]

[targets.default.container_env]
CODEX_HOME = "/var/lib/codex"

[targets.default.session_env]
CODEX_HOME = "/var/lib/codex"
"#,
    )
    .unwrap();
    cfg.validate().unwrap();
}

#[test]
fn target_image_references_are_shape_validated() {
    let valid: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ghcr.io/kcosr/aw-gateway@sha256:0123456789abcdef"
mode = "fixed"
name = "{image_slug}"
"#,
    )
    .unwrap();
    valid.validate().unwrap();

    for image in [
        "--privileged",
        "ubuntu dev",
        "ubuntu//dev",
        "registry:port/ubuntu",
        "ubuntu:",
        "ubuntu@sha256:not-hex",
    ] {
        let cfg: GatewayConfig = toml::from_str(&format!(
            r#"
schema_version = "1"

[targets.default]
image = "{image}"
mode = "fixed"
name = "{{image_slug}}"
"#
        ))
        .unwrap();
        let err = format!("{:#}", cfg.validate().unwrap_err());
        assert!(err.contains("image reference"), "{image}: {err}");
    }
}

#[test]
fn target_session_env_inherit_composes_and_validates() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[target_defaults]
session_env_inherit = ["DEFAULT_ENV"]

[target_templates.runtime]
session_env_inherit = ["RUNTIME_ENV"]

[target_templates.policy]
session_env_inherit = ["POLICY_ENV"]

[targets.default]
use = ["runtime", "policy"]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"
session_env_inherit = ["TARGET_ENV"]
"#,
    )
    .unwrap();
    cfg.validate().unwrap();

    let target = cfg.effective_target("default").unwrap();
    assert_eq!(
        target.session_env_inherit,
        ["DEFAULT_ENV", "RUNTIME_ENV", "POLICY_ENV", "TARGET_ENV"]
    );

    for config in [
        r#"
schema_version = "1"

[target_defaults]
session_env_inherit = ["bad-name"]

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"
"#,
        r#"
schema_version = "1"

[target_templates.unused]
session_env_inherit = ["bad-name"]

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"
"#,
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"
session_env_inherit = ["bad-name"]
"#,
    ] {
        let invalid: GatewayConfig = toml::from_str(config).unwrap();
        let err = format!("{:#}", invalid.validate().unwrap_err());
        assert!(err.contains("invalid environment key"), "{err}");
        assert!(err.contains("bad-name"), "{err}");
    }
}

#[test]
fn target_session_env_inherit_rejects_duplicate_effective_keys() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[target_defaults]
session_env_inherit = ["DUPLICATE_ENV"]

[target_templates.runtime]
session_env_inherit = ["RUNTIME_ENV"]

[targets.default]
use = ["runtime"]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"
session_env_inherit = ["DUPLICATE_ENV"]
"#,
    )
    .unwrap();

    let err = format!("{:#}", cfg.validate().unwrap_err());
    assert!(
        err.contains("target.session_env_inherit contains duplicate key \"DUPLICATE_ENV\""),
        "{err}"
    );

    let duplicate_in_layer: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"
session_env_inherit = ["DUPLICATE_ENV", "DUPLICATE_ENV"]
"#,
    )
    .unwrap();
    let err = format!("{:#}", duplicate_in_layer.validate().unwrap_err());
    assert!(
        err.contains("target.session_env_inherit contains duplicate key \"DUPLICATE_ENV\""),
        "{err}"
    );
}

#[test]
fn ssh_dispatch_defaults_include_launch_actions() {
    let cfg = SshDispatchConfig::default();
    assert!(
        cfg.enabled_actions
            .iter()
            .any(|action| action == "launches")
    );
    assert!(
        cfg.enabled_actions
            .iter()
            .any(|action| action == "launch-show")
    );
    assert!(cfg.enabled_actions.iter().any(|action| action == "launch"));
    cfg.validate().unwrap();
}

#[test]
fn ssh_dispatch_enabled_actions_accepts_current_action_set() {
    let cfg: SshDispatchConfig = toml::from_str(
        r#"
enabled_actions = [
  "connect",
  "up",
  "run",
  "launches",
  "launch-show",
  "launch",
  "status",
  "targets",
  "stop",
  "remove",
  "set-default",
  "show-default",
  "reset-default",
  "add-key",
  "add-host-key",
  "add-container-key",
  "client-config",
  "client-bundle",
  "help",
]
"#,
    )
    .unwrap();
    cfg.validate().unwrap();
    assert_eq!(cfg.enabled_actions, default_enabled_actions());
}

#[test]
fn ssh_dispatch_rejects_retired_enabled_gateway_actions_key() {
    let err = toml::from_str::<SshDispatchConfig>(
        r#"
enabled_gateway_actions = ["connect"]
"#,
    )
    .unwrap_err();
    assert!(err.to_string().contains("unknown field"), "{err}");
}

#[test]
fn ssh_dispatch_validation_reports_enabled_actions() {
    let cfg: SshDispatchConfig = toml::from_str(
        r#"
enabled_actions = ["connect", "bogus"]
"#,
    )
    .unwrap();
    let err = cfg.validate().unwrap_err();
    assert!(
        err.to_string()
            .contains("unknown enabled_actions entry \"bogus\""),
        "{err}"
    );
}

#[test]
fn target_workspace_template_validates() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"
[targets.default.workspace]
path = "{home}/workspace-internal"
"#,
    )
    .unwrap();
    cfg.validate().unwrap();
    assert_eq!(
        cfg.effective_target("default").unwrap().workspace.path,
        "{home}/workspace-internal"
    );
}

#[test]
fn target_workspace_container_path_template_validates() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"
[targets.default.workspace]
path = "{home}/workspace"
container_path = "{container_home}/aw-shared"
"#,
    )
    .unwrap();
    cfg.validate().unwrap();
    assert_eq!(
        cfg.effective_target("default")
            .unwrap()
            .workspace
            .container_path
            .as_deref(),
        Some("{container_home}/aw-shared")
    );
}

#[test]
fn workspace_paths_reject_uncontained_shapes() {
    for (assignment, expected) in [
        (
            "container_path = \"relative/path\"",
            "must be an absolute path",
        ),
        (
            "container_path = \"/var/lib/../escape\"",
            "must not contain '..' components",
        ),
        (
            "state_dir = \"/absolute/state\"",
            "must stay within the workspace mount",
        ),
        (
            "state_dir = \"../outside\"",
            "must stay within the workspace mount",
        ),
        ("state_dir = \"{workspace}\"", "workspace"),
    ] {
        let raw = format!(
            r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{{image_slug}}"
[targets.default.workspace]
path = "{{home}}/workspace"
{assignment}
"#
        );
        let cfg: GatewayConfig = toml::from_str(&raw).unwrap();
        let err = cfg.validate().expect_err("uncontained path should fail");
        let message = format!("{err:#}");
        assert!(message.contains(expected), "{message}");
    }
}

#[test]
fn workspace_runtime_paths_reject_derived_state_templates() {
    for (field, assignment, variable) in [
        (
            "container_path",
            "container_path = \"/{container_state_dir}\"",
            "container_state_dir",
        ),
        (
            "state_dir",
            "state_dir = \"{container_state_dir_in_container}\"",
            "container_state_dir_in_container",
        ),
    ] {
        let raw = format!(
            r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{{image_slug}}"
[targets.default.workspace]
path = "{{home}}/workspace"
{assignment}
"#
        );
        let cfg: GatewayConfig = toml::from_str(&raw).unwrap();
        let err = cfg
            .validate()
            .expect_err("derived state variable should fail");
        let message = format!("{err:#}");
        assert!(message.contains(field), "{message}");
        assert!(message.contains(variable), "{message}");
    }
}

#[test]
fn target_container_agent_service_overrides_global_service() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[[target_defaults.container_agent.services]]
name = "acl-proxy"
command = ["acl-proxy", "--config", "/etc/acl-proxy/acl-proxy.toml"]

[[target_defaults.container_agent.services]]
name = "container-sshd"
command = ["/opt/aw-gateway/bin/start-container-sshd"]
depends_on = ["acl-proxy"]

[[targets.default.container_agent.services]]
name = "acl-proxy"
command = ["acl-proxy", "--config", "/etc/acl-proxy/internal-acl-proxy.toml"]
"#,
    )
    .unwrap();
    cfg.validate().unwrap();
    let target = cfg.effective_target("default").unwrap();
    let effective = &target.container_agent;
    assert_eq!(effective.services.len(), 2);
    let acl_proxy = effective
        .services
        .iter()
        .find(|service| service.name == "acl-proxy")
        .unwrap();
    assert_eq!(
        acl_proxy.command,
        [
            "acl-proxy",
            "--config",
            "/etc/acl-proxy/internal-acl-proxy.toml"
        ]
    );
}

#[test]
fn container_agent_services_replace_in_place_and_append_without_order_controls() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
use = ["policy"]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[[target_defaults.container_agent.services]]
name = "first"
command = ["/bin/first"]

[[target_defaults.container_agent.services]]
name = "replace-me"
command = ["/bin/old"]

[[target_templates.policy.container_agent.services]]
name = "replace-me"
command = ["/bin/template"]

[[target_templates.policy.container_agent.services]]
name = "template-new"
command = ["/bin/template-new"]

[[targets.default.container_agent.services]]
name = "concrete-new"
command = ["/bin/concrete-new"]
"#,
    )
    .unwrap();
    cfg.validate().unwrap();
    let target = cfg.effective_target("default").unwrap();
    let services: Vec<_> = target
        .container_agent
        .services
        .iter()
        .map(|service| (service.name.as_str(), service.command[0].as_str()))
        .collect();
    assert_eq!(
        services,
        [
            ("first", "/bin/first"),
            ("replace-me", "/bin/template"),
            ("template-new", "/bin/template-new"),
            ("concrete-new", "/bin/concrete-new")
        ]
    );
}

#[test]
fn target_container_ssh_transfer_replaces_global_policy() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[target_defaults.container_ssh.transfer]
sftp = "allow"
legacy_scp = "allow"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[targets.default.container_ssh.transfer]
sftp = "deny"
legacy_scp = "outbound"
"#,
    )
    .unwrap();
    cfg.validate().unwrap();
    let target = cfg.effective_target("default").unwrap();
    let effective = &target.container_ssh;
    assert_eq!(effective.transfer.sftp, SftpTransferMode::Deny);
    assert_eq!(
        effective.transfer.legacy_scp,
        LegacyScpTransferMode::Outbound
    );
}

#[test]
fn target_container_ssh_transfer_overlays_fields_independently() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[target_defaults.container_ssh.transfer]
sftp = "allow"
legacy_scp = "inbound"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[targets.default.container_ssh.transfer]
sftp = "deny"
"#,
    )
    .unwrap();
    cfg.validate().unwrap();
    let effective = cfg.effective_target("default").unwrap().container_ssh;
    assert_eq!(effective.transfer.sftp, SftpTransferMode::Deny);
    assert_eq!(
        effective.transfer.legacy_scp,
        LegacyScpTransferMode::Inbound
    );
}

#[test]
fn target_container_bootstrap_overlays_global_fields() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[target_defaults.container_bootstrap]
enabled = false
entrypoint = "/global/bootstrap"
agent_program = "/global/agent"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[targets.default.container_bootstrap]
enabled = true
agent_program = "/target/agent"
"#,
    )
    .unwrap();
    cfg.validate().unwrap();
    let target = cfg.effective_target("default").unwrap();
    let effective = &target.container_bootstrap;
    assert!(effective.enabled);
    assert_eq!(effective.entrypoint, "/global/bootstrap");
    assert_eq!(effective.agent_program, "/target/agent");
}

#[test]
fn target_lifecycle_steps_replace_remove_append_and_order_by_phase() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[[target_defaults.lifecycle_steps]]
phase = "pre_start"
name = "first"
command = ["/bin/first"]

[[target_defaults.lifecycle_steps]]
phase = "pre_start"
name = "replace-me"
command = ["/bin/old"]

[[target_defaults.lifecycle_steps]]
phase = "post_stop"
name = "first"
command = ["/bin/post"]

[[targets.default.lifecycle_steps]]
phase = "pre_start"
name = "replace-me"
command = ["/bin/new"]

[[targets.default.lifecycle_steps]]
phase = "pre_start"
name = "before-replace"
before = "replace-me"
command = ["/bin/before"]

[[targets.default.lifecycle_steps]]
phase = "pre_start"
name = "after-first"
after = "first"
command = ["/bin/after"]

[[targets.default.lifecycle_steps]]
phase = "post_stop"
name = "first"
enabled = false
"#,
    )
    .unwrap();
    cfg.validate().unwrap();
    let target = cfg.effective_target("default").unwrap();
    let effective = &target.lifecycle_steps;
    let pre_start: Vec<_> = effective
        .iter()
        .filter(|step| step.phase == LifecyclePhase::PreStart)
        .map(|step| (step.name.as_str(), step.command[0].as_str()))
        .collect();
    assert_eq!(
        pre_start,
        [
            ("first", "/bin/first"),
            ("after-first", "/bin/after"),
            ("before-replace", "/bin/before"),
            ("replace-me", "/bin/new")
        ]
    );
    assert!(
        !effective
            .iter()
            .any(|step| step.phase == LifecyclePhase::PostStop)
    );
}

#[test]
fn host_steps_insert_before_and_after_inherited_steps() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[[target_defaults.host_steps]]
name = "first"
command = ["/bin/first"]

[[target_defaults.host_steps]]
name = "last"
command = ["/bin/last"]

[[targets.default.host_steps]]
name = "after-first"
after = "first"
command = ["/bin/after-first"]

[[targets.default.host_steps]]
name = "before-last"
before = "last"
command = ["/bin/before-last"]
"#,
    )
    .unwrap();
    cfg.validate().unwrap();
    let target = cfg.effective_target("default").unwrap();
    let steps: Vec<_> = target
        .host_steps
        .iter()
        .map(|step| (step.name.as_str(), step.command[0].as_str()))
        .collect();
    assert_eq!(
        steps,
        [
            ("first", "/bin/first"),
            ("after-first", "/bin/after-first"),
            ("before-last", "/bin/before-last"),
            ("last", "/bin/last")
        ]
    );
}

#[test]
fn container_bootstrap_steps_insert_before_and_after_inherited_steps() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[[target_defaults.container_bootstrap_steps]]
name = "first"
command = ["/bin/first"]

[[target_defaults.container_bootstrap_steps]]
name = "last"
command = ["/bin/last"]

[[targets.default.container_bootstrap_steps]]
name = "after-first"
after = "first"
command = ["/bin/after-first"]

[[targets.default.container_bootstrap_steps]]
name = "before-last"
before = "last"
command = ["/bin/before-last"]
"#,
    )
    .unwrap();
    cfg.validate().unwrap();
    let target = cfg.effective_target("default").unwrap();
    let steps: Vec<_> = target
        .container_bootstrap_steps
        .iter()
        .map(|step| (step.name.as_str(), step.command[0].as_str()))
        .collect();
    assert_eq!(
        steps,
        [
            ("first", "/bin/first"),
            ("after-first", "/bin/after-first"),
            ("before-last", "/bin/before-last"),
            ("last", "/bin/last")
        ]
    );
}

#[test]
fn lifecycle_step_before_after_references_are_phase_scoped() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[[target_defaults.lifecycle_steps]]
phase = "pre_start"
name = "anchor"
command = ["/bin/pre-anchor"]

[[target_defaults.lifecycle_steps]]
phase = "post_stop"
name = "anchor"
command = ["/bin/post-anchor"]

[[targets.default.lifecycle_steps]]
phase = "pre_start"
name = "after-anchor"
after = "anchor"
command = ["/bin/pre-after"]

[[targets.default.lifecycle_steps]]
phase = "post_stop"
name = "before-anchor"
before = "anchor"
command = ["/bin/post-before"]
"#,
    )
    .unwrap();
    cfg.validate().unwrap();
    let target = cfg.effective_target("default").unwrap();
    let pre_start: Vec<_> = target
        .lifecycle_steps
        .iter()
        .filter(|step| step.phase == LifecyclePhase::PreStart)
        .map(|step| (step.name.as_str(), step.command[0].as_str()))
        .collect();
    let post_stop: Vec<_> = target
        .lifecycle_steps
        .iter()
        .filter(|step| step.phase == LifecyclePhase::PostStop)
        .map(|step| (step.name.as_str(), step.command[0].as_str()))
        .collect();
    assert_eq!(
        pre_start,
        [
            ("anchor", "/bin/pre-anchor"),
            ("after-anchor", "/bin/pre-after")
        ]
    );
    assert_eq!(
        post_stop,
        [
            ("before-anchor", "/bin/post-before"),
            ("anchor", "/bin/post-anchor")
        ]
    );
}

#[test]
fn target_step_timeout_only_overrides_keep_inherited_payload() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[[target_defaults.lifecycle_steps]]
phase = "pre_start"
name = "prep"
command = ["/bin/prep"]
timeout = "10s"

[[target_defaults.host_steps]]
name = "firewall"
command = ["/bin/firewall"]
timeout = "10s"

[[targets.default.lifecycle_steps]]
phase = "pre_start"
name = "prep"
timeout = "20s"

[[targets.default.host_steps]]
name = "firewall"
timeout = "30s"
"#,
    )
    .unwrap();
    cfg.validate().unwrap();
    let target = cfg.effective_target("default").unwrap();
    let lifecycle = &target.lifecycle_steps;
    assert_eq!(lifecycle[0].command, ["/bin/prep"]);
    assert_eq!(lifecycle[0].timeout.as_deref(), Some("20s"));
    let host = &target.host_steps;
    assert_eq!(host[0].command, ["/bin/firewall"]);
    assert_eq!(host[0].timeout.as_deref(), Some("30s"));
}

#[test]
fn container_bootstrap_step_replacement_does_not_inherit_payload() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[[target_defaults.container_bootstrap_steps]]
name = "bootstrap"
required = false
user = "worker"
command = ["/bin/old"]
timeout = "10s"

[[targets.default.container_bootstrap_steps]]
name = "bootstrap"
command = ["/bin/new"]
"#,
    )
    .unwrap();
    cfg.validate().unwrap();
    let target = cfg.effective_target("default").unwrap();
    let step = &target.container_bootstrap_steps[0];
    assert_eq!(step.name, "bootstrap");
    assert!(step.required);
    assert_eq!(step.user, "root");
    assert_eq!(step.command, ["/bin/new"]);
    assert_eq!(step.timeout, None);
}

#[test]
fn target_step_merge_rejects_invalid_controls() {
    for (config, expected) in [
        (
            r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[[targets.default.host_steps]]
name = "missing"
enabled = false
"#,
            "disabled but does not match an inherited entry",
        ),
        (
            r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[[target_defaults.host_steps]]
name = "firewall"
command = ["/bin/old"]

[[targets.default.host_steps]]
name = "firewall"
before = "other"
command = ["/bin/new"]
"#,
            "must not set before or after",
        ),
        (
            r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[[targets.default.container_bootstrap_steps]]
name = "disabled"
enabled = false
command = ["/bin/bad"]
"#,
            "disabled but includes command payload",
        ),
        (
            r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[[targets.default.lifecycle_steps]]
phase = "pre_start"
name = "new"
after = "missing"
command = ["/bin/new"]
"#,
            "references missing after",
        ),
        (
            r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[[targets.default.lifecycle_steps]]
phase = "pre_start"
name = "new"
before = "missing"
command = ["/bin/new"]
"#,
            "references missing before",
        ),
        (
            r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[[targets.default.host_steps]]
name = "duplicate"
command = ["/bin/one"]

[[targets.default.host_steps]]
name = "duplicate"
command = ["/bin/two"]
"#,
            "defines duplicate host_steps duplicate",
        ),
        (
            r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[[target_defaults.host_steps]]
name = "duplicate"
command = ["/bin/one"]

[[target_defaults.host_steps]]
name = "duplicate"
command = ["/bin/two"]
"#,
            "target \"target_defaults\" defines duplicate host_steps duplicate",
        ),
        (
            r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[[targets.default.host_steps]]
name = "one"
before = "a"
after = "b"
command = ["/bin/one"]
"#,
            "sets both before and after",
        ),
        (
            r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[[target_defaults.host_steps]]
name = "firewall"
command = ["/bin/old"]

[[targets.default.host_steps]]
name = "firewall"
enabled = false
timeout = "1s"
"#,
            "disabled but includes command payload",
        ),
        (
            r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[[target_defaults.lifecycle_steps]]
phase = "pre_start"
name = "prep"
command = ["/bin/old"]

[[targets.default.lifecycle_steps]]
phase = "pre_start"
name = "prep"
enabled = false
timeout = "1s"
"#,
            "disabled but includes command payload",
        ),
    ] {
        let cfg: GatewayConfig = toml::from_str(config).unwrap();
        let err = format!("{:#}", cfg.validate().unwrap_err());
        assert!(err.contains(expected), "{err}");
    }
}

#[test]
fn target_defaults_overlay_into_effective_target_shape() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[target_defaults]
image = "ubuntu/base"
mode = "ephemeral"
ephemeral_name = "worker-{session_id}"
stop_when_idle = true

[target_defaults.workspace]
path = "{home}/.cache/aw-gateway/workspaces/{target}-{session_id}"
state_dir = ".state"
cleanup = "success"

[target_defaults.runtime]
extra_run_args = ["--default"]

[target_defaults.container_env]
KEEP = "default"
OVERRIDE = "default"

[target_defaults.session_env]
SESSION = "default"

[[target_defaults.container_mounts]]
source = "/tmp/default"
target = "/mnt/default"
mode = "ro"

[target_defaults.idle_cleanup]
owner = "gateway"
action = "exit_container"

[target_defaults.container_ssh.transfer]
sftp = "deny"
legacy_scp = "inbound"

[target_defaults.control_sockets]
host_dir = "/tmp/aw/{runtime_id}"
container_dir = "/run/default"

[target_defaults.container_bootstrap]
enabled = true
entrypoint = "/default/bootstrap"
agent_program = "/default/agent"

[[target_defaults.lifecycle_steps]]
phase = "pre_start"
name = "prep"
command = ["/bin/default-prep"]
timeout = "10s"

[[target_defaults.host_steps]]
name = "host-prep"
command = ["/bin/default-host"]

[[target_defaults.container_bootstrap_steps]]
name = "bootstrap-default"
command = ["/bin/default-bootstrap"]

[target_defaults.container_agent]
enabled = true

[[target_defaults.container_agent.services]]
name = "svc"
command = ["/bin/default-service"]

[targets.default]
image = "ubuntu/dev"
name = "{image_slug}"

[targets.default.container_env]
OVERRIDE = "target"
TARGET_ONLY = "target"

[[targets.default.container_mounts]]
source = "/tmp/target"
target = "/mnt/target"
mode = "rw"

[targets.default.runtime]
extra_run_args = ["--target"]

[targets.default.workspace]
cleanup = "always"

[[targets.default.lifecycle_steps]]
phase = "pre_start"
name = "prep"
timeout = "20s"

[[targets.default.host_steps]]
name = "host-prep"
command = ["/bin/target-host"]

[[targets.default.container_bootstrap_steps]]
name = "bootstrap-default"
enabled = false

[[targets.default.container_agent.services]]
name = "svc"
command = ["/bin/target-service"]
"#,
    )
    .unwrap();
    cfg.validate().unwrap();

    let target = cfg.effective_target("default").unwrap();
    assert_eq!(target.image, "ubuntu/dev");
    assert_eq!(target.mode, TargetMode::Ephemeral);
    assert_eq!(target.workspace.state_dir, ".state");
    assert_eq!(target.workspace.cleanup, WorkspaceCleanup::Always);
    assert_eq!(target.runtime.extra_run_args, ["--target"]);
    assert_eq!(target.container_env["KEEP"], "default");
    assert_eq!(target.container_env["OVERRIDE"], "target");
    assert_eq!(target.container_mounts.len(), 2);
    assert_eq!(target.container_ssh.transfer.sftp, SftpTransferMode::Deny);
    assert_eq!(target.control_sockets.container_dir, "/run/default");
    assert_eq!(target.container_bootstrap.entrypoint, "/default/bootstrap");
    assert_eq!(target.lifecycle_steps[0].command, ["/bin/default-prep"]);
    assert_eq!(target.lifecycle_steps[0].timeout.as_deref(), Some("20s"));
    assert_eq!(target.host_steps[0].command, ["/bin/target-host"]);
    assert!(target.container_bootstrap_steps.is_empty());
    assert_eq!(
        target.container_agent.services[0].command,
        ["/bin/target-service"]
    );
}

#[test]
fn target_templates_overlay_in_use_order_and_allow_concrete_overrides() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[target_defaults]
image = "ubuntu/default"
mode = "fixed"
name = "default-name"

[target_defaults.container_env]
KEEP = "default"
OVERRIDE = "default"

[target_templates.runtime]
image = "ubuntu/runtime"
container_user = "worker"

[target_templates.runtime.container_env]
RUNTIME = "true"
OVERRIDE = "runtime"

[target_templates.policy]
name = "policy-name"

[target_templates.policy.container_env]
POLICY = "true"
OVERRIDE = "policy"

[targets.default]
use = ["runtime", "policy"]
image = "ubuntu/final"
name = "final-name"

[targets.default.container_env]
TARGET = "true"
OVERRIDE = "target"
"#,
    )
    .unwrap();
    cfg.validate().unwrap();

    let target = cfg.effective_target("default").unwrap();
    assert_eq!(target.image, "ubuntu/final");
    assert_eq!(target.name.as_deref(), Some("final-name"));
    assert_eq!(target.container_user.as_deref(), Some("worker"));
    assert_eq!(target.container_env["KEEP"], "default");
    assert_eq!(target.container_env["RUNTIME"], "true");
    assert_eq!(target.container_env["POLICY"], "true");
    assert_eq!(target.container_env["TARGET"], "true");
    assert_eq!(target.container_env["OVERRIDE"], "target");
}

#[test]
fn target_templates_can_nest_and_override_inherited_steps() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[target_defaults]
image = "ubuntu/default"
mode = "fixed"
name = "default-name"

[[target_defaults.host_steps]]
name = "firewall"
command = ["/bin/firewall"]
timeout = "10s"

[target_templates.timeout-policy]

[[target_templates.timeout-policy.host_steps]]
name = "firewall"
timeout = "30s"

[target_templates.runtime]
use = ["timeout-policy"]
container_home = "/home/worker"

[targets.default]
use = ["runtime"]
"#,
    )
    .unwrap();
    cfg.validate().unwrap();

    let target = cfg.effective_target("default").unwrap();
    assert_eq!(
        target.container_home.as_deref(),
        Some(Path::new("/home/worker"))
    );
    assert_eq!(target.host_steps[0].command, ["/bin/firewall"]);
    assert_eq!(target.host_steps[0].timeout.as_deref(), Some("30s"));
}

#[test]
fn target_container_home_rejects_non_identity_templates() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"
container_home = "/home/{container_user}"
"#,
    )
    .unwrap();

    let err = format!("{:#}", cfg.validate().unwrap_err());
    assert!(err.contains("target.container_home"), "{err}");
    assert!(err.contains("{container_user}"), "{err}");
}

#[test]
fn target_container_home_accepts_rendered_absolute_home_templates() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"
container_home = "{home}/containers/{user}"
"#,
    )
    .unwrap();

    cfg.validate().unwrap();
}

#[test]
fn target_chain_overlays_defaults_nested_templates_and_concrete_target() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[target_defaults]
image = "ubuntu/default"
mode = "fixed"
name = "default-name"

[target_defaults.container_env]
KEEP = "default"
OVERRIDE = "default"

[[target_defaults.container_mounts]]
source = "/tmp/default"
target = "/mnt/default"
mode = "ro"

[target_templates.base]
container_user = "base-user"

[target_templates.base.container_env]
BASE = "true"
OVERRIDE = "base"

[target_templates.runtime]
use = ["base"]
image = "ubuntu/runtime"

[target_templates.runtime.container_env]
RUNTIME = "true"
OVERRIDE = "runtime"

[target_templates.policy]
name = "policy-name"

[target_templates.policy.container_env]
POLICY = "true"
OVERRIDE = "policy"

[[target_templates.policy.container_mounts]]
source = "/tmp/policy"
target = "/mnt/policy"
mode = "rw"

[targets.default]
use = ["runtime", "policy"]
image = "ubuntu/final"
name = "final-name"

[targets.default.container_env]
TARGET = "true"
OVERRIDE = "target"
"#,
    )
    .unwrap();
    cfg.validate().unwrap();

    let target = cfg.effective_target("default").unwrap();
    assert_eq!(target.image, "ubuntu/final");
    assert_eq!(target.name.as_deref(), Some("final-name"));
    assert_eq!(target.container_user.as_deref(), Some("base-user"));
    assert_eq!(target.container_env["KEEP"], "default");
    assert_eq!(target.container_env["BASE"], "true");
    assert_eq!(target.container_env["RUNTIME"], "true");
    assert_eq!(target.container_env["POLICY"], "true");
    assert_eq!(target.container_env["TARGET"], "true");
    assert_eq!(target.container_env["OVERRIDE"], "target");
    assert_eq!(target.container_mounts.len(), 2);
    assert_eq!(target.container_mounts[0].target, "/mnt/default");
    assert_eq!(target.container_mounts[1].target, "/mnt/policy");
}

#[test]
fn target_template_cycles_and_unknown_names_are_rejected() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[target_templates.a]
use = ["b"]

[target_templates.b]
use = ["a"]

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"
"#,
    )
    .unwrap();
    let err = format!("{:#}", cfg.validate().unwrap_err());
    assert!(err.contains("target template cycle: a -> b -> a"), "{err}");

    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
use = ["missing"]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"
"#,
    )
    .unwrap();
    let err = format!("{:#}", cfg.validate().unwrap_err());
    assert!(
        err.contains("target \"default\" uses target template \"missing\""),
        "{err}"
    );
    assert!(err.contains("unknown target template \"missing\""), "{err}");

    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[target_templates.outer]
use = ["missing"]

[targets.default]
use = ["outer"]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"
"#,
    )
    .unwrap();
    let err = format!("{:#}", cfg.validate().unwrap_err());
    assert!(
        err.contains("target template \"outer\" uses target template \"missing\""),
        "{err}"
    );
    assert!(err.contains("unknown target template \"missing\""), "{err}");
    let err = format!("{:#}", cfg.effective_target("default").unwrap_err());
    assert!(
        err.contains("target \"default\" uses target template \"outer\""),
        "{err}"
    );
    assert!(
        err.contains("target template \"outer\" uses target template \"missing\""),
        "{err}"
    );
    assert!(err.contains("unknown target template \"missing\""), "{err}");
}

#[test]
fn target_template_effective_validation_runs_after_overlay() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[target_templates.ephemeral]
mode = "ephemeral"

[targets.default]
use = ["ephemeral"]
image = "ubuntu/dev"
"#,
    )
    .unwrap();
    let err = format!("{:#}", cfg.validate().unwrap_err());
    assert!(
        err.contains("ephemeral target \"default\" requires ephemeral_name"),
        "{err}"
    );
}

#[test]
fn target_defaults_do_not_support_use() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[target_defaults]
use = ["base"]

[target_templates.base]
image = "ubuntu/dev"

[targets.default]
mode = "fixed"
name = "{image_slug}"
"#,
    )
    .unwrap();
    let err = format!("{:#}", cfg.validate().unwrap_err());
    assert!(
        err.contains("target_defaults does not support use"),
        "{err}"
    );
}

#[test]
fn template_names_use_target_and_launch_name_validation() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[target_templates."bad name"]
image = "ubuntu/dev"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"
"#,
    )
    .unwrap();
    let err = format!("{:#}", cfg.validate().unwrap_err());
    assert!(err.contains("target template"), "{err}");
    assert!(err.contains("bad name"), "{err}");

    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[launch_templates."bad name"]
target = "default"
command = ["true"]

[launches.agent]
target = "default"
command = ["true"]
"#,
    )
    .unwrap();
    let err = format!("{:#}", cfg.validate().unwrap_err());
    assert!(err.contains("launch template"), "{err}");
    assert!(err.contains("bad name"), "{err}");
}

#[test]
fn target_defaults_can_supply_required_image() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[target_defaults]
image = "ubuntu/default"

[targets.default]
mode = "fixed"
name = "{image_slug}"
"#,
    )
    .unwrap();
    cfg.validate().unwrap();
    assert_eq!(
        cfg.effective_target("default").unwrap().image,
        "ubuntu/default"
    );
}

#[test]
fn target_defaults_validate_image_references_before_overlay() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"
default_target = "default"

[target_defaults]
image = "--privileged"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"
"#,
    )
    .unwrap();
    let err = format!("{:#}", cfg.validate().unwrap_err());
    assert!(err.contains("image reference"), "{err}");
}

#[test]
fn target_defaults_validate_present_fields_before_overlay() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"
default_target = "default"

[target_defaults]
image = "scratch/dev"
name = "scratch-dev"

[target_defaults.workspace]
path = "{bad}"

[targets.default]

[targets.default.workspace]
path = "workspace"
"#,
    )
    .unwrap();

    let err = format!("{:#}", cfg.validate().unwrap_err());
    assert!(err.contains("unknown interpolation variable"), "{err}");
    assert!(err.contains("target.workspace.path"), "{err}");
}

#[test]
fn root_only_rejects_target_shaped_sections_at_root() {
    for config in [
        r#"schema_version = "1"
[workspace]
path = "workspace"
"#,
        r#"schema_version = "1"
[control_sockets]
container_dir = "/run/aw-gateway"
"#,
        r#"schema_version = "1"
[[lifecycle_steps]]
phase = "pre_start"
name = "prep"
command = ["/bin/true"]
"#,
        r#"schema_version = "1"
[container_agent]
enabled = false
"#,
    ] {
        let err = toml::from_str::<GatewayConfig>(config).unwrap_err();
        assert!(err.to_string().contains("unknown field"), "{err}");
    }
}

#[test]
fn disabled_agent_rejects_published_port_ssh_backend() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[targets.default.local_ssh]
backend = "published_port"
readiness = "ssh_only"

[target_defaults.container_agent]
enabled = false
"#,
    )
    .unwrap();
    assert!(cfg.validate().is_err());
}

#[test]
fn disabled_bridge_still_validates_shape() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[target_defaults.container_agent.ssh_bridge]
enabled = false
target = "missing-port"
"#,
    )
    .unwrap();
    assert!(cfg.validate().is_err());
}

#[test]
fn launch_schema_validates_vars_templates_and_steps() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[launches.agent]
target = "default"
description = "Run agent"
cwd = "{container_home}/{var.repo}"
env = { FLAG = "{var.flag}", LIMIT = "{var.limit}", PID = "{container_pid}" }
command = ["agent", "--mode", "{var.mode}"]

[launches.agent.vars]
repo = { type = "string", required = true }
flag = { type = "boolean", default = true }
limit = { type = "number", default = 2.5 }
mode = { type = "enum", values = ["fast", "safe"], default = "fast" }

[[launches.agent.steps]]
phase = "post_ready"
location = "container"
name = "prep"
required = false
timeout = "5s"
cwd = "{container_home}"
env = { STEP_FLAG = "{var.flag}" }
command = ["prep", "{var.repo}"]
"#,
    )
    .unwrap();
    cfg.validate().unwrap();
}

#[test]
fn launch_string_vars_reject_control_character_values() {
    for (vars, expected) in [
        (
            r#"repo = { type = "string", default = "line\nbreak" }
mode = { type = "enum", values = ["fast", "safe"], default = "fast" }"#,
            "launch \"agent\" variable \"repo\" string default must not contain NUL, LF, or CR",
        ),
        (
            r#"repo = { type = "string", default = "bad\u0000value" }
mode = { type = "enum", values = ["fast", "safe"], default = "fast" }"#,
            "launch \"agent\" variable \"repo\" string default must not contain NUL, LF, or CR",
        ),
        (
            r#"repo = { type = "string", default = "repo" }
mode = { type = "enum", values = ["fast", "safe\r"], default = "fast" }"#,
            "launch \"agent\" enum variable \"mode\" values must not contain NUL, LF, or CR",
        ),
    ] {
        let toml = [
            r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[launches.agent]
target = "default"
command = ["agent", "{var.repo}", "{var.mode}"]

[launches.agent.vars]
"#,
            vars,
        ]
        .concat();
        let cfg: GatewayConfig = toml::from_str(&toml).unwrap();

        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains(expected), "{err}");
    }
}

#[test]
fn launch_defaults_overlay_into_effective_launch_shape() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[launch_defaults]
target = "default"
description = "Default description"
cwd = "{container_home}/default"
env = { KEEP = "default", OVERRIDE = "default" }
command = ["default-command"]

[launch_defaults.vars]
repo = { type = "string", required = true }
mode = { type = "enum", values = ["fast", "safe"], default = "fast" }

[[launch_defaults.steps]]
phase = "post_ready"
location = "container"
name = "prep"
command = ["default-prep"]
env = { STEP = "default" }

[launches.agent]
cwd = "{container_home}/agent"
env = { OVERRIDE = "launch", LAUNCH_ONLY = "launch" }
command = ["agent", "{var.repo}"]

[launches.agent.vars]
branch = { type = "string", default = "main" }

[[launches.agent.steps]]
phase = "post_ready"
location = "container"
name = "prep"
command = ["launch-prep"]

[[launches.agent.steps]]
phase = "post_ready"
location = "host"
name = "host-prep"
command = ["host-prep"]
"#,
    )
    .unwrap();
    cfg.validate().unwrap();

    let launch = cfg.effective_launch("agent").unwrap();
    assert_eq!(launch.target, "default");
    assert_eq!(launch.description.as_deref(), Some("Default description"));
    assert_eq!(launch.cwd.as_deref(), Some("{container_home}/agent"));
    assert_eq!(launch.command, ["agent", "{var.repo}"]);
    assert_eq!(launch.env["KEEP"], "default");
    assert_eq!(launch.env["OVERRIDE"], "launch");
    assert!(launch.vars.contains_key("repo"));
    assert!(launch.vars.contains_key("branch"));
    assert_eq!(launch.steps.len(), 2);
    assert_eq!(launch.steps[0].name, "prep");
    assert_eq!(launch.steps[0].command, ["launch-prep"]);
    assert_eq!(launch.steps[1].name, "host-prep");
}

#[test]
fn launch_allow_args_overlay_and_validation_rules() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[launch_defaults]
target = "default"
allow_args = true
command = ["agent-pack", "run", "{args}"]

[launches.inherits]

[launches.disables]
allow_args = false
command = ["true"]
"#,
    )
    .unwrap();
    cfg.validate().unwrap();

    let inherits = cfg.effective_launch("inherits").unwrap();
    assert!(inherits.allow_args);
    assert_eq!(inherits.command, ["agent-pack", "run", "{args}"]);

    let disables = cfg.effective_launch("disables").unwrap();
    assert!(!disables.allow_args);
    assert_eq!(disables.command, ["true"]);

    for (body, expected) in [
        (
            r#"
[launches.bad]
target = "default"
command = ["agent-pack", "{args}"]
"#,
            "uses {args} but allow_args is false",
        ),
        (
            r#"
[launches.bad]
target = "default"
allow_args = true
command = ["agent-pack"]
"#,
            "allow_args = true requires exactly one {args}",
        ),
        (
            r#"
[launches.bad]
target = "default"
allow_args = true
command = ["agent-pack", "{args}", "{args}"]
"#,
            "must not contain duplicate {args}",
        ),
        (
            r#"
[launches.bad]
target = "default"
allow_args = true
command = ["agent-pack", "prefix-{args}"]
"#,
            "must use {args} only as a whole argv element",
        ),
        (
            r#"
[launches.bad]
target = "default"
allow_args = true
command = ["{args}", "agent-pack"]
"#,
            "must not place {args} at argv[0]",
        ),
    ] {
        let raw = format!(
            r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{{image_slug}}"
{body}
"#
        );
        let cfg: GatewayConfig = toml::from_str(&raw).unwrap();
        let err = format!("{:#}", cfg.validate().unwrap_err());
        assert!(err.contains(expected), "{err}");
    }
}

#[test]
fn launch_templates_overlay_in_use_order_and_allow_concrete_overrides() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[launch_defaults]
target = "default"
description = "Default description"
cwd = "{container_home}/default"
env = { KEEP = "default", OVERRIDE = "default" }
command = ["default-command"]

[launch_templates.repo]
cwd = "{container_home}/repo"
env = { REPO = "{var.repo}", OVERRIDE = "repo" }

[launch_templates.repo.vars]
repo = { type = "string", required = true }

[[launch_templates.repo.steps]]
phase = "post_ready"
location = "container"
name = "prep"
command = ["repo-prep", "{var.repo}"]

[launch_templates.codex]
command = ["codex", "exec", "{var.repo}"]
env = { CODEX_HOME = "{container_home}/.codex", OVERRIDE = "codex" }

[launches.review]
use = ["repo", "codex"]
description = "Review repo"
command = ["codex", "exec", "review", "{var.repo}"]
env = { OVERRIDE = "launch" }

[[launches.review.steps]]
phase = "post_ready"
location = "container"
name = "prep"
command = ["launch-prep", "{var.repo}"]
"#,
    )
    .unwrap();
    cfg.validate().unwrap();

    let launch = cfg.effective_launch("review").unwrap();
    assert_eq!(launch.target, "default");
    assert_eq!(launch.description.as_deref(), Some("Review repo"));
    assert_eq!(launch.cwd.as_deref(), Some("{container_home}/repo"));
    assert_eq!(launch.command, ["codex", "exec", "review", "{var.repo}"]);
    assert_eq!(launch.env["KEEP"], "default");
    assert_eq!(launch.env["REPO"], "{var.repo}");
    assert_eq!(launch.env["CODEX_HOME"], "{container_home}/.codex");
    assert_eq!(launch.env["OVERRIDE"], "launch");
    assert!(launch.vars.contains_key("repo"));
    assert_eq!(launch.steps.len(), 1);
    assert_eq!(launch.steps[0].command, ["launch-prep", "{var.repo}"]);
}

#[test]
fn launch_templates_can_nest() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[launch_templates.base]
target = "default"

[launch_templates.command]
use = ["base"]
command = ["true"]

[launches.agent]
use = ["command"]
"#,
    )
    .unwrap();
    cfg.validate().unwrap();

    let launch = cfg.effective_launch("agent").unwrap();
    assert_eq!(launch.target, "default");
    assert_eq!(launch.command, ["true"]);
}

#[test]
fn launch_chain_overlays_defaults_nested_templates_and_concrete_launch() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[launch_defaults]
target = "default"
description = "Default description"
cwd = "{container_home}/default"
env = { KEEP = "default", OVERRIDE = "default" }
command = ["default-command"]

[launch_defaults.vars]
repo = { type = "string", required = true }

[[launch_defaults.steps]]
phase = "post_ready"
location = "container"
name = "prep"
command = ["default-prep"]

[launch_templates.base]
cwd = "{container_home}/base"
env = { BASE = "true", OVERRIDE = "base" }

[launch_templates.runtime]
use = ["base"]
command = ["runtime-command", "{var.repo}"]
env = { RUNTIME = "true", OVERRIDE = "runtime" }

[launch_templates.policy]
description = "Policy description"
env = { POLICY = "true", OVERRIDE = "policy" }

[launch_templates.policy.vars]
mode = { type = "enum", values = ["fast", "safe"], default = "fast" }

[launches.review]
use = ["runtime", "policy"]
description = "Review description"
command = ["review", "{var.repo}", "{var.mode}"]
env = { LAUNCH = "true", OVERRIDE = "launch" }

[[launches.review.steps]]
phase = "post_ready"
location = "container"
name = "prep"
command = ["launch-prep", "{var.repo}"]
"#,
    )
    .unwrap();
    cfg.validate().unwrap();

    let launch = cfg.effective_launch("review").unwrap();
    assert_eq!(launch.target, "default");
    assert_eq!(launch.description.as_deref(), Some("Review description"));
    assert_eq!(launch.cwd.as_deref(), Some("{container_home}/base"));
    assert_eq!(launch.command, ["review", "{var.repo}", "{var.mode}"]);
    assert_eq!(launch.env["KEEP"], "default");
    assert_eq!(launch.env["BASE"], "true");
    assert_eq!(launch.env["RUNTIME"], "true");
    assert_eq!(launch.env["POLICY"], "true");
    assert_eq!(launch.env["LAUNCH"], "true");
    assert_eq!(launch.env["OVERRIDE"], "launch");
    assert!(launch.vars.contains_key("repo"));
    assert!(launch.vars.contains_key("mode"));
    assert_eq!(launch.steps.len(), 1);
    assert_eq!(launch.steps[0].command, ["launch-prep", "{var.repo}"]);
}

#[test]
fn launch_step_replacement_preserves_position_and_append_order_across_chain() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[launch_defaults]
target = "default"
command = ["default-command"]

[[launch_defaults.steps]]
phase = "post_ready"
location = "container"
name = "first"
command = ["default-first"]

[[launch_defaults.steps]]
phase = "post_ready"
location = "container"
name = "replace-me"
command = ["default-replace"]

[launch_templates.runtime]

[[launch_templates.runtime.steps]]
phase = "post_ready"
location = "container"
name = "replace-me"
command = ["template-replace"]

[[launch_templates.runtime.steps]]
phase = "post_ready"
location = "container"
name = "template-new"
command = ["template-new"]

[launches.review]
use = ["runtime"]
command = ["review"]

[[launches.review.steps]]
phase = "post_ready"
location = "container"
name = "concrete-new"
command = ["concrete-new"]
"#,
    )
    .unwrap();
    cfg.validate().unwrap();

    let launch = cfg.effective_launch("review").unwrap();
    let steps: Vec<_> = launch
        .steps
        .iter()
        .map(|step| (step.name.as_str(), step.command[0].as_str()))
        .collect();
    assert_eq!(
        steps,
        [
            ("first", "default-first"),
            ("replace-me", "template-replace"),
            ("template-new", "template-new"),
            ("concrete-new", "concrete-new")
        ]
    );
}

#[test]
fn launch_template_cycles_and_unknown_names_are_rejected() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[launch_templates.a]
use = ["b"]

[launch_templates.b]
use = ["a"]

[launches.agent]
target = "default"
command = ["true"]
"#,
    )
    .unwrap();
    let err = format!("{:#}", cfg.validate().unwrap_err());
    assert!(err.contains("launch template cycle: a -> b -> a"), "{err}");

    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[launches.agent]
use = ["missing"]
target = "default"
command = ["true"]
"#,
    )
    .unwrap();
    let err = format!("{:#}", cfg.validate().unwrap_err());
    assert!(
        err.contains("launch \"agent\" uses launch template \"missing\""),
        "{err}"
    );
    assert!(err.contains("unknown launch template \"missing\""), "{err}");

    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[launch_templates.outer]
use = ["missing"]

[launches.agent]
use = ["outer"]
target = "default"
command = ["true"]
"#,
    )
    .unwrap();
    let err = format!("{:#}", cfg.validate().unwrap_err());
    assert!(
        err.contains("launch template \"outer\" uses launch template \"missing\""),
        "{err}"
    );
    assert!(err.contains("unknown launch template \"missing\""), "{err}");
    let err = format!("{:#}", cfg.effective_launch("agent").unwrap_err());
    assert!(
        err.contains("launch \"agent\" uses launch template \"outer\""),
        "{err}"
    );
    assert!(
        err.contains("launch template \"outer\" uses launch template \"missing\""),
        "{err}"
    );
    assert!(err.contains("unknown launch template \"missing\""), "{err}");
}

#[test]
fn launch_template_effective_validation_runs_after_overlay() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[launch_templates.target]
target = "default"

[launches.agent]
use = ["target"]
"#,
    )
    .unwrap();
    let err = format!("{:#}", cfg.validate().unwrap_err());
    assert!(err.contains("validate effective launch \"agent\""), "{err}");
    assert!(
        err.contains("launch \"agent\" command is required after defaults"),
        "{err}"
    );

    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[launch_defaults]
command = ["true"]

[launch_templates.target]
target = "missing"

[launches.agent]
use = ["target"]
"#,
    )
    .unwrap();
    let err = format!("{:#}", cfg.validate().unwrap_err());
    assert!(err.contains("validate effective launch \"agent\""), "{err}");
    assert!(
        err.contains("launch \"agent\" references unknown target \"missing\""),
        "{err}"
    );
}

#[test]
fn launch_defaults_do_not_support_use() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[launch_defaults]
use = ["base"]

[launch_templates.base]
target = "default"
command = ["true"]

[launches.agent]
"#,
    )
    .unwrap();
    let err = format!("{:#}", cfg.validate().unwrap_err());
    assert!(
        err.contains("launch_defaults does not support use"),
        "{err}"
    );
}

#[test]
fn launch_defaults_are_validated_after_overlay() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[launch_defaults]
target = "default"

[launches.agent]
command = ["true"]
"#,
    )
    .unwrap();
    cfg.validate().unwrap();

    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[launches.agent]
command = ["true"]
"#,
    )
    .unwrap();
    let err = format!("{:#}", cfg.validate().unwrap_err());
    assert!(err.contains("target is required after defaults"), "{err}");
}

#[test]
fn launch_defaults_validate_present_fields_without_launches() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"
default_target = "default"

[target_defaults]
image = "scratch/dev"
name = "scratch-dev"

[targets.default]

[launch_defaults.vars."bad name"]
type = "string"
"#,
    )
    .unwrap();

    let err = format!("{:#}", cfg.validate().unwrap_err());
    assert!(err.contains("launch var"), "{err}");
    assert!(err.contains("bad name"), "{err}");
}

#[test]
fn launch_partial_allows_later_var_bindings_but_effective_rejects_unbound_vars() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[launch_defaults]
target = "default"
command = ["echo", "{var.future}"]
"#,
    )
    .unwrap();
    cfg.validate().unwrap();

    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[launches.bad]
target = "default"
command = ["echo", "{var.future}"]
"#,
    )
    .unwrap();
    let err = format!("{:#}", cfg.validate().unwrap_err());
    assert!(
        err.contains("unknown interpolation variable {var.future}"),
        "{err}"
    );
}

#[test]
fn launch_schema_rejects_bad_vars_and_templates() {
    for (config, expected) in [
        (
            r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[launches.bad]
target = "missing"
command = ["true"]
"#,
            "unknown target",
        ),
        (
            r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[launches.bad]
target = "default"
command = ["true", "{repo}"]

[launches.bad.vars]
repo = { type = "string", required = true }
"#,
            "unknown interpolation variable",
        ),
        (
            r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[launches.bad]
target = "default"
command = ["true", "{var.repo}"]

[launches.bad.vars]
repo = { type = "string" }
"#,
            "must define default",
        ),
        (
            r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[launches.bad]
target = "default"
command = ["true"]

[launches.bad.vars]
mode = { type = "enum", values = [] }
"#,
            "values must not be empty",
        ),
        (
            r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[launches.bad]
target = "default"
command = ["true"]

[launches.bad.vars]
repo = { type = "string", required = true, default = "main" }
"#,
            "cannot set both required and default",
        ),
        (
            r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[launches.bad]
target = "default"
command = ["true"]

[launches.bad.vars]
repo = { type = "string", values = ["main"] }
"#,
            "values are only valid for enum variables",
        ),
        (
            r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[launches.bad]
target = "default"
command = ["true"]

[launches.bad.vars]
debug = { type = "boolean", values = ["true"] }
"#,
            "values are only valid for enum variables",
        ),
        (
            r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[launches.bad]
target = "default"
command = ["true"]

[launches.bad.vars]
count = { type = "number", values = ["1"] }
"#,
            "values are only valid for enum variables",
        ),
    ] {
        let cfg: GatewayConfig = toml::from_str(config).unwrap();
        let err = format!("{:#}", cfg.validate().unwrap_err());
        assert!(err.contains(expected), "{err}");
    }
}

#[test]
fn pre_pid_templates_reject_container_pid() {
    for (config, expected) in [
        (
            r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[targets.default.container_env]
PID = "{container_pid}"
"#,
            "target.container_env.PID",
        ),
        (
            r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[[target_defaults.lifecycle_steps]]
phase = "pre_start"
name = "pre"
command = ["echo", "{container_pid}"]
"#,
            "target.lifecycle_steps",
        ),
    ] {
        let cfg: GatewayConfig = toml::from_str(config).unwrap();
        let err = format!("{:#}", cfg.validate().unwrap_err());
        assert!(err.contains(expected), "{err}");
        assert!(err.contains("unknown interpolation variable"), "{err}");
    }
}

#[test]
fn includes_parse_and_compose_targets_and_launches() {
    let dir = tempfile::tempdir().unwrap();
    let config_dir = dir.path().join("config.d");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("workspace.toml"),
        r#"
[target_templates.base]
image = "ubuntu/base"
mode = "fixed"
name = "base"

[launch_templates.shell]
target = "default"
command = ["true"]

[targets.default]
use = ["base"]
name = "default"

[launches.agent]
use = ["shell"]
"#,
    )
    .unwrap();
    let root = dir.path().join("gateway.toml");
    std::fs::write(
        &root,
        r#"
schema_version = "1"
includes = ["config.d/*.toml"]
"#,
    )
    .unwrap();

    let cfg = GatewayConfig::load(&root).unwrap();
    assert_eq!(
        cfg.effective_target("default").unwrap().image,
        "ubuntu/base"
    );
    assert_eq!(cfg.effective_launch("agent").unwrap().command, ["true"]);
}

#[test]
fn includes_resolve_relative_to_declaring_file_and_support_nested() {
    let dir = tempfile::tempdir().unwrap();
    let config_dir = dir.path().join("config.d");
    let nested_dir = config_dir.join("nested");
    std::fs::create_dir_all(&nested_dir).unwrap();
    std::fs::write(
        config_dir.join("root-fragment.toml"),
        r#"
includes = ["nested/*.toml"]

[target_templates.base]
image = "ubuntu/base"
mode = "fixed"
name = "base"
"#,
    )
    .unwrap();
    std::fs::write(
        nested_dir.join("target.toml"),
        r#"
[targets.default]
use = ["base"]
"#,
    )
    .unwrap();
    let root = dir.path().join("gateway.toml");
    std::fs::write(
        &root,
        r#"
schema_version = "1"
includes = ["config.d/root-fragment.toml"]
"#,
    )
    .unwrap();

    let cfg = GatewayConfig::load(&root).unwrap();
    assert_eq!(
        cfg.effective_target("default").unwrap().image,
        "ubuntu/base"
    );
}

#[test]
fn includes_load_shared_fragments_idempotently() {
    let dir = tempfile::tempdir().unwrap();
    let config_dir = dir.path().join("config.d");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("frag1.toml"),
        r#"
includes = ["shared.toml"]
"#,
    )
    .unwrap();
    std::fs::write(
        config_dir.join("frag2.toml"),
        r#"
includes = ["shared.toml"]
"#,
    )
    .unwrap();
    std::fs::write(
        config_dir.join("shared.toml"),
        r#"
[targets.default]
image = "ubuntu/shared"
mode = "fixed"
name = "shared"
"#,
    )
    .unwrap();
    let root = dir.path().join("gateway.toml");
    std::fs::write(
        &root,
        r#"
schema_version = "1"
includes = ["config.d/frag1.toml", "config.d/frag2.toml"]
"#,
    )
    .unwrap();

    let cfg = GatewayConfig::load(&root).unwrap();
    assert_eq!(cfg.targets.containers.len(), 1);
    assert_eq!(
        cfg.effective_target("default").unwrap().image,
        "ubuntu/shared"
    );
}

#[test]
fn includes_expand_globs_sorted() {
    let dir = tempfile::tempdir().unwrap();
    let config_dir = dir.path().join("config.d");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("a.toml"),
        r#"
[targets.dup]
image = "ubuntu/a"
mode = "fixed"
name = "a"
"#,
    )
    .unwrap();
    std::fs::write(
        config_dir.join("b.toml"),
        r#"
[targets.dup]
image = "ubuntu/b"
mode = "fixed"
name = "b"
"#,
    )
    .unwrap();
    let root = dir.path().join("gateway.toml");
    std::fs::write(
        &root,
        r#"
schema_version = "1"
default_target = "dup"
includes = ["config.d/*.toml"]
"#,
    )
    .unwrap();

    let err = GatewayConfig::load(&root).unwrap_err().to_string();
    assert!(err.contains("duplicate target"), "{err}");
    assert!(
        err.contains(config_dir.join("b.toml").to_str().unwrap()),
        "{err}"
    );
}

#[test]
fn includes_reject_patterns_that_match_no_files() {
    for (case, include_pattern) in [
        ("literal", "config.d/missing.toml"),
        ("wildcard", "config.d/*.toml"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("config.d")).unwrap();
        let root = dir.path().join("gateway.toml");
        std::fs::write(
            &root,
            format!(
                r#"
schema_version = "1"
includes = ["{include_pattern}"]

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "default"
"#
            ),
        )
        .unwrap();

        let err = format!("{:#}", GatewayConfig::load(&root).unwrap_err());
        assert!(err.contains("matched no files"), "{case}: {err}");
        assert!(err.contains(include_pattern), "{case}: {err}");
    }
}

#[test]
fn included_templates_can_be_used_by_root_definitions() {
    let dir = tempfile::tempdir().unwrap();
    let config_dir = dir.path().join("config.d");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("templates.toml"),
        r#"
[target_templates.base]
image = "ubuntu/base"
mode = "fixed"
name = "base"

[launch_templates.base]
target = "default"
command = ["true"]
"#,
    )
    .unwrap();
    let root = dir.path().join("gateway.toml");
    std::fs::write(
        &root,
        r#"
schema_version = "1"
includes = ["config.d/*.toml"]

[targets.default]
use = ["base"]

[launches.agent]
use = ["base"]
"#,
    )
    .unwrap();

    let cfg = GatewayConfig::load(&root).unwrap();
    assert_eq!(
        cfg.effective_target("default").unwrap().image,
        "ubuntu/base"
    );
    assert_eq!(cfg.effective_launch("agent").unwrap().command, ["true"]);
}

#[test]
fn includes_reject_duplicate_names() {
    let dir = tempfile::tempdir().unwrap();
    for (case, root_definition, include_definition, expected) in [
        (
            "target-template",
            "[target_templates.base]\nimage = \"ubuntu/root\"\n",
            "[target_templates.base]\nimage = \"ubuntu/include\"\n",
            "duplicate target template",
        ),
        (
            "launch-template",
            "[launch_templates.base]\ncommand = [\"root\"]\n",
            "[launch_templates.base]\ncommand = [\"include\"]\n",
            "duplicate launch template",
        ),
        (
            "target",
            "[targets.extra]\nimage = \"ubuntu/root\"\nmode = \"fixed\"\nname = \"root\"\n",
            "[targets.extra]\nimage = \"ubuntu/include\"\nmode = \"fixed\"\nname = \"include\"\n",
            "duplicate target",
        ),
        (
            "launch",
            "[launches.agent]\ntarget = \"default\"\ncommand = [\"root\"]\n",
            "[launches.agent]\ntarget = \"default\"\ncommand = [\"include\"]\n",
            "duplicate launch",
        ),
    ] {
        let case_dir = dir.path().join(case);
        let config_dir = case_dir.join("config.d");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(config_dir.join("fragment.toml"), include_definition).unwrap();
        let root = case_dir.join("gateway.toml");
        std::fs::write(
            &root,
            format!(
                r#"
schema_version = "1"
includes = ["config.d/*.toml"]

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "default"

{root_definition}
"#
            ),
        )
        .unwrap();
        let err = GatewayConfig::load(&root).unwrap_err().to_string();
        assert!(err.contains(expected), "{case}: {err}");
    }
}

#[test]
fn includes_reject_cycles() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.toml");
    let b = dir.path().join("b.toml");
    std::fs::write(
        &a,
        format!(
            r#"
includes = ["{}"]
"#,
            b.display()
        ),
    )
    .unwrap();
    std::fs::write(
        &b,
        format!(
            r#"
includes = ["{}"]
"#,
            a.display()
        ),
    )
    .unwrap();
    let root = dir.path().join("gateway.toml");
    std::fs::write(
        &root,
        format!(
            r#"
schema_version = "1"
includes = ["{}"]

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{{image_slug}}"
"#,
            a.display()
        ),
    )
    .unwrap();
    let err = format!("{:#}", GatewayConfig::load(&root).unwrap_err());
    assert!(err.contains("cycle"), "{err}");
}

#[test]
fn includes_reject_root_only_sections_and_unknown_fields() {
    for (case, fragment, expected) in [
        ("schema-version", "schema_version = \"1\"\n", "root-only"),
        (
            "default-target",
            "default_target = \"other\"\n",
            "root-only",
        ),
        ("runtime", "[runtime]\ntype = \"podman\"\n", "root-only"),
        ("logging", "[logging]\nlevel = \"debug\"\n", "root-only"),
        ("http", "[http]\nenabled = true\n", "root-only"),
        (
            "identity-token",
            "[identity_token]\nhelper = [\"helper\"]\n",
            "root-only",
        ),
        (
            "ssh-dispatch",
            "[ssh_dispatch]\nallow_interactive_shell = false\n",
            "root-only",
        ),
        (
            "client-config",
            "[client_config]\nhost = \"example.test\"\n",
            "root-only",
        ),
        (
            "target-defaults",
            "[target_defaults]\nimage = \"ubuntu\"\n",
            "root-only",
        ),
        (
            "launch-defaults",
            "[launch_defaults]\ntarget = \"default\"\n",
            "root-only",
        ),
        ("unknown", "unknown = true\n", "unknown field"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join("config.d");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(config_dir.join("fragment.toml"), fragment).unwrap();
        let root = dir.path().join("gateway.toml");
        std::fs::write(
            &root,
            r#"
schema_version = "1"
includes = ["config.d/*.toml"]

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "default"
"#,
        )
        .unwrap();

        let err = format!("{:#}", GatewayConfig::load(&root).unwrap_err());
        assert!(err.contains(expected), "{case}: {err}");
    }
}

#[test]
fn includes_reject_non_table_definition_sections() {
    let dir = tempfile::tempdir().unwrap();
    let config_dir = dir.path().join("config.d");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("bad.toml"),
        r#"
targets = "config.d/target.toml"
"#,
    )
    .unwrap();
    let root = dir.path().join("gateway.toml");
    std::fs::write(
        &root,
        r#"
schema_version = "1"
includes = ["config.d/bad.toml"]
"#,
    )
    .unwrap();

    let err = format!("{:#}", GatewayConfig::load(&root).unwrap_err());
    assert!(
        err.contains("field \"targets\" must be a TOML table"),
        "{err}"
    );
}

#[test]
fn legacy_split_include_keys_are_rejected() {
    for (case, root_extra, include_extra) in [
        ("root-target", "target_includes = []\n", ""),
        ("root-launch", "launch_includes = []\n", ""),
        ("include-target", "", "target_includes = []\n"),
        ("include-launch", "", "launch_includes = []\n"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join("config.d");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(config_dir.join("fragment.toml"), include_extra).unwrap();
        let root = dir.path().join("gateway.toml");
        std::fs::write(
            &root,
            format!(
                r#"
schema_version = "1"
{root_extra}
includes = ["config.d/*.toml"]

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "default"
"#
            ),
        )
        .unwrap();

        let err = format!("{:#}", GatewayConfig::load(&root).unwrap_err());
        assert!(
            err.contains("target_includes") || err.contains("launch_includes"),
            "{case}: {err}"
        );
    }
}

#[test]
fn extends_merges_base_includes_before_child_overrides() {
    let dir = tempfile::tempdir().unwrap();
    let base_dir = dir.path().join("base");
    let child_dir = dir.path().join("child");
    std::fs::create_dir_all(base_dir.join("config.d")).unwrap();
    std::fs::create_dir_all(&child_dir).unwrap();
    std::fs::write(
        base_dir.join("config.d/target.toml"),
        r#"
[targets.rocky8-sip]
image = "rocky:8"
mode = "fixed"
name = "rocky8-sip"

[[targets.rocky8-sip.container_agent.services]]
name = "acl-proxy"
command = ["acl-proxy"]
restart = "always"
"#,
    )
    .unwrap();
    let base = base_dir.join("gateway.toml");
    std::fs::write(
        &base,
        r#"
schema_version = "1"
default_target = "rocky8-sip"
includes = ["config.d/*.toml"]
"#,
    )
    .unwrap();
    let child = child_dir.join("gateway.toml");
    std::fs::write(
        &child,
        format!(
            r#"
extends = "{}"

[[targets.rocky8-sip.container_agent.services]]
name = "agent-runner"
required = false
cwd = "/home/aw/git/agent-runner"
command = ["agent-runner", "serve"]
restart = "always"
depends_on = ["acl-proxy"]
"#,
            base.display()
        ),
    )
    .unwrap();

    let cfg = GatewayConfig::load(&child).unwrap();
    let target = cfg.effective_target("rocky8-sip").unwrap();
    let services = target.container_agent.services;
    assert_eq!(services.len(), 2);
    assert_eq!(services[0].name, "acl-proxy");
    assert_eq!(services[1].name, "agent-runner");
    assert_eq!(services[1].depends_on, ["acl-proxy"]);
}

#[test]
fn extends_merges_named_entries_and_replaces_plain_arrays() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base.toml");
    std::fs::write(
        &base,
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/base"
mode = "fixed"
name = "default"
container_mounts = [
  { source = "/base", target = "/data" },
]

[targets.default.runtime]
extra_run_args = ["--base"]

[[targets.default.container_agent.services]]
name = "worker"
command = ["old-worker"]
restart = "never"

[[targets.default.container_agent.services]]
name = "base-only"
command = ["base-only"]
"#,
    )
    .unwrap();
    let child = dir.path().join("child.toml");
    std::fs::write(
        &child,
        format!(
            r#"
extends = "{}"

[targets.default]
container_mounts = [
  {{ source = "/child", target = "/data" }},
]

[targets.default.runtime]
extra_run_args = ["--child"]

[[targets.default.container_agent.services]]
name = "worker"
command = ["new-worker"]
required = false

[[targets.default.container_agent.services]]
name = "child-only"
command = ["child-only"]
"#,
            base.display()
        ),
    )
    .unwrap();

    let cfg = GatewayConfig::load(&child).unwrap();
    let target = cfg.targets.containers.get("default").unwrap();
    assert_eq!(
        target
            .container_mounts
            .iter()
            .map(|mount| mount.source.as_str())
            .collect::<Vec<_>>(),
        ["/child"]
    );
    assert_eq!(
        target
            .runtime
            .as_ref()
            .unwrap()
            .extra_run_args
            .as_ref()
            .unwrap(),
        &vec!["--child".to_string()]
    );
    let services = &target.container_agent.as_ref().unwrap().services;
    assert_eq!(
        services
            .iter()
            .map(|service| service.name.as_str())
            .collect::<Vec<_>>(),
        ["worker", "base-only", "child-only"]
    );
    assert_eq!(services[0].command, ["new-worker".to_string()]);
    assert_eq!(services[0].restart, RestartPolicy::Never);
    assert!(!services[0].required);
}

#[test]
fn extends_replaces_service_env_values_by_variable_name() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base.toml");
    std::fs::write(
        &base,
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/base"
mode = "fixed"
name = "default"

[[targets.default.container_agent.services]]
name = "worker"
command = ["worker"]

[targets.default.container_agent.services.env.SECRET]
file = "/base/secret"
"#,
    )
    .unwrap();
    let child = dir.path().join("child.toml");
    std::fs::write(
        &child,
        format!(
            r#"
extends = "{}"

[[targets.default.container_agent.services]]
name = "worker"

[targets.default.container_agent.services.env.SECRET]
value = "child"
"#,
            base.display()
        ),
    )
    .unwrap();

    let cfg = GatewayConfig::load(&child).unwrap();
    let target = cfg.targets.containers.get("default").unwrap();
    let service = &target.container_agent.as_ref().unwrap().services[0];
    let secret = service.env.get("SECRET").unwrap();
    assert_eq!(secret.value.as_deref(), Some("child"));
    assert_eq!(secret.file, None);
}

#[test]
fn extends_resolves_each_root_includes_relative_to_declaring_file() {
    let dir = tempfile::tempdir().unwrap();
    let base_dir = dir.path().join("base");
    let child_dir = dir.path().join("child");
    std::fs::create_dir_all(base_dir.join("config.d")).unwrap();
    std::fs::create_dir_all(child_dir.join("config.d")).unwrap();
    std::fs::write(
        base_dir.join("config.d/base-target.toml"),
        r#"
[targets.default]
image = "ubuntu/base"
mode = "fixed"
name = "default"
"#,
    )
    .unwrap();
    let base = base_dir.join("gateway.toml");
    std::fs::write(
        &base,
        r#"
schema_version = "1"
includes = ["config.d/*.toml"]
"#,
    )
    .unwrap();
    std::fs::write(
        child_dir.join("config.d/launch.toml"),
        r#"
[launches.child]
target = "default"
command = ["child"]
"#,
    )
    .unwrap();
    let child = child_dir.join("gateway.toml");
    std::fs::write(
        &child,
        r#"
extends = "../base/gateway.toml"
includes = ["config.d/*.toml"]
"#,
    )
    .unwrap();

    let cfg = GatewayConfig::load(&child).unwrap();
    assert_eq!(
        cfg.effective_target("default").unwrap().image,
        "ubuntu/base"
    );
    assert_eq!(cfg.effective_launch("child").unwrap().command, ["child"]);
}

#[test]
fn extends_rejects_cycles_and_extends_inside_includes() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.toml");
    let b = dir.path().join("b.toml");
    std::fs::write(&a, format!("extends = \"{}\"\n", b.display())).unwrap();
    std::fs::write(&b, format!("extends = \"{}\"\n", a.display())).unwrap();
    let err = format!("{:#}", GatewayConfig::load(&a).unwrap_err());
    assert!(err.contains("extends cycle"), "{err}");

    let config_dir = dir.path().join("config.d");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("fragment.toml"),
        "extends = \"../base.toml\"\n",
    )
    .unwrap();
    let root = dir.path().join("gateway.toml");
    std::fs::write(
        &root,
        r#"
schema_version = "1"
includes = ["config.d/*.toml"]

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "default"
"#,
    )
    .unwrap();
    let err = format!("{:#}", GatewayConfig::load(&root).unwrap_err());
    assert!(err.contains("root-only"), "{err}");
    assert!(err.contains("extends"), "{err}");
}

#[test]
fn extends_rejects_glob_paths() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("gateway.toml");
    std::fs::write(&root, "extends = \"config.d/*.toml\"\n").unwrap();

    let err = format!("{:#}", GatewayConfig::load(&root).unwrap_err());
    assert!(err.contains("globs are not supported"), "{err}");
}

#[test]
fn extends_rejects_deep_chains() {
    let dir = tempfile::tempdir().unwrap();
    for index in 0..65 {
        let path = dir.path().join(format!("config-{index}.toml"));
        let next = dir.path().join(format!("config-{}.toml", index + 1));
        std::fs::write(&path, format!("extends = \"{}\"\n", next.display())).unwrap();
    }
    std::fs::write(
        dir.path().join("config-65.toml"),
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "default"
"#,
    )
    .unwrap();

    let err = format!(
        "{:#}",
        GatewayConfig::load(&dir.path().join("config-0.toml")).unwrap_err()
    );
    assert!(err.contains("maximum depth"), "{err}");
}

#[test]
fn container_agent_rejects_service_dependency_cycles() {
    let cfg: ContainerAgentFile = toml::from_str(
        r#"
schema_version = "1"

[[container_agent.services]]
name = "acl-proxy"
command = ["/bin/true"]
depends_on = ["container-sshd"]

[[container_agent.services]]
name = "container-sshd"
command = ["/bin/true"]
depends_on = ["acl-proxy"]
"#,
    )
    .unwrap();

    let err = cfg.validate().unwrap_err().to_string();
    assert!(err.contains("dependency cycle"), "{err}");
}

const AGENT_ACCESS_FLOW_RELAY: &str = r#"
schema_version = "1"

[container_agent.access_flow_relay]
setup_timeout = "2s"
drain_timeout = "10s"
max_connections = 32
copy_buffer_bytes_per_direction = 16384
start_after_services = ["transparent-firewall"]

[container_agent.access_flow_relay.presentation]
kind = "disabled"

[[container_agent.access_flow_relay.routes]]
name = "http"
listen = "127.0.0.1:3128"
allowed_destination_ports = [80]

[container_agent.access_flow_relay.routes.transport]
kind = "unix"
path = "/run/acl-proxy/transparent-http.sock"

[[container_agent.services]]
name = "transparent-firewall"
command = ["/bin/true"]

[[container_agent.services]]
name = "workload"
command = ["/bin/true"]
depends_on = ["@access-flow-relay"]
"#;

fn tls_access_flow_relay(presentation: &str) -> String {
    AGENT_ACCESS_FLOW_RELAY
        .replace("kind = \"disabled\"", presentation)
        .replace(
            r#"kind = "unix"
path = "/run/acl-proxy/transparent-http.sock""#,
            r#"kind = "tls_tcp"
address = "proxy.example.test:7443"
server_name = "proxy.example.test"
trust = "custom"
ca_certificate = "/etc/aw-gateway/acl-proxy-roots.pem""#,
        )
}

fn bearer_tls_access_flow_relay() -> String {
    tls_access_flow_relay("kind = \"bearer_environment\"\nvariable = \"AW_ACCESS_FLOW_TEST_TOKEN\"")
}

fn mixed_access_flow_relay() -> String {
    let unix = AGENT_ACCESS_FLOW_RELAY.replace(
        "kind = \"disabled\"",
        "kind = \"bearer_environment\"\nvariable = \"AW_ACCESS_FLOW_TEST_TOKEN\"",
    );
    let tls_route = r#"
[[container_agent.access_flow_relay.routes]]
name = "https"
listen = "127.0.0.1:3129"
allowed_destination_ports = [443]

[container_agent.access_flow_relay.routes.transport]
kind = "tls_tcp"
address = "proxy.example.test:7444"
server_name = "proxy.example.test"
trust = "custom"
ca_certificate = "/etc/aw-gateway/acl-proxy-roots.pem"

"#;
    unix.replacen(
        "[[container_agent.services]]",
        &format!("{tls_route}[[container_agent.services]]"),
        1,
    )
}

#[test]
fn container_agent_accepts_strict_access_flow_relay_and_absence() {
    let configured: ContainerAgentFile = toml::from_str(AGENT_ACCESS_FLOW_RELAY).unwrap();
    configured.validate().unwrap();
    let relay = configured.container_agent.access_flow_relay.unwrap();
    assert_eq!(relay.routes.len(), 1);
    assert_eq!(relay.routes[0].name, "http");

    let absent: ContainerAgentFile = toml::from_str(r#"schema_version = "1""#).unwrap();
    absent.validate().unwrap();
    assert!(absent.container_agent.access_flow_relay.is_none());
}

#[test]
fn container_agent_execution_context_is_optional_checked_and_requires_a_relay() {
    let with_context = AGENT_ACCESS_FLOW_RELAY.replace(
        "[container_agent.access_flow_relay]",
        "[container_agent]\naccess_flow_execution_context = \"internal\"\n\n[container_agent.access_flow_relay]",
    );
    let configured: ContainerAgentFile = toml::from_str(&with_context).unwrap();
    configured.validate().unwrap();
    assert_eq!(
        configured
            .container_agent
            .access_flow_execution_context
            .as_deref(),
        Some("internal")
    );
    let compiled = configured
        .container_agent
        .access_flow_relay
        .as_ref()
        .unwrap()
        .compile(AccessFlowRelayValidationMode::Agent, Some("internal"))
        .unwrap();
    assert_eq!(
        compiled
            .plan
            .execution_context()
            .map(access_execution_context::ExecutionContext::as_str),
        Some("internal")
    );

    for invalid in ["Internal", "has space", "{target}"] {
        let raw = with_context.replace("internal", invalid);
        let config: ContainerAgentFile = toml::from_str(&raw).unwrap();
        let error = config.validate().unwrap_err().to_string();
        assert!(error.contains("access_flow_execution_context"), "{error}");
    }

    let without_relay: ContainerAgentFile = toml::from_str(
        r#"
schema_version = "1"

[container_agent]
access_flow_execution_context = "external"
"#,
    )
    .unwrap();
    let error = without_relay.validate().unwrap_err().to_string();
    assert!(
        error.contains("requires container_agent.access_flow_relay"),
        "{error}"
    );
}

#[test]
fn container_agent_accepts_strict_tls_and_mixed_relay_transports() {
    let tls: ContainerAgentFile = toml::from_str(&bearer_tls_access_flow_relay()).unwrap();
    tls.validate().unwrap();
    let tls = tls.container_agent.access_flow_relay.unwrap();
    for mode in [
        AccessFlowRelayValidationMode::Gateway,
        AccessFlowRelayValidationMode::Agent,
    ] {
        let compiled = tls.compile(mode, None).unwrap();
        assert_eq!(compiled.plan.routes().len(), 1);
        let CompiledAccessFlowRelayEndpoint::TlsTcp {
            tls_index,
            address,
            server_name,
            trust_mode,
            trust_path,
            ..
        } = compiled.plan.routes()[0].endpoint()
        else {
            panic!("TLS route compiled as the wrong transport");
        };
        assert_eq!(*tls_index, 0);
        assert_eq!(address.port().get(), 7443);
        assert_eq!(address.host().dns_name(), Some("proxy.example.test"));
        assert_eq!(server_name.host().dns_name(), Some("proxy.example.test"));
        assert_eq!(*trust_mode, access_tls_trust::TlsClientTrustMode::Custom);
        assert_eq!(
            trust_path.as_deref(),
            Some(Path::new("/etc/aw-gateway/acl-proxy-roots.pem"))
        );
    }

    let mixed: ContainerAgentFile = toml::from_str(&mixed_access_flow_relay()).unwrap();
    mixed.validate().unwrap();
    let compiled = mixed
        .container_agent
        .access_flow_relay
        .unwrap()
        .compile(AccessFlowRelayValidationMode::Agent, None)
        .unwrap();
    assert_eq!(compiled.plan.routes().len(), 2);
    assert!(matches!(
        compiled.plan.routes()[0].endpoint(),
        CompiledAccessFlowRelayEndpoint::Unix(_)
    ));
    assert!(matches!(
        compiled.plan.routes()[1].endpoint(),
        CompiledAccessFlowRelayEndpoint::TlsTcp { tls_index: 0, .. }
    ));
}

#[test]
fn tls_transport_enforces_explicit_four_mode_trust_matrix() {
    let custom = bearer_tls_access_flow_relay();
    for accepted in [
        custom.clone(),
        custom.replace("trust = \"custom\"", "trust = \"system_plus_custom\""),
        custom
            .replace("trust = \"custom\"\n", "trust = \"system\"\n")
            .replace(
                "ca_certificate = \"/etc/aw-gateway/acl-proxy-roots.pem\"\n",
                "",
            ),
        custom
            .replace("trust = \"custom\"\n", "trust = \"insecure\"\n")
            .replace(
                "ca_certificate = \"/etc/aw-gateway/acl-proxy-roots.pem\"\n",
                "",
            ),
    ] {
        let config: ContainerAgentFile = toml::from_str(&accepted).unwrap();
        config.validate().unwrap();
    }

    for rejected in [
        custom.replace("trust = \"custom\"\n", ""),
        custom.replace(
            "trust = \"custom\"",
            "trust = \"system\"\nca_certificate_extra = \"forbidden\"",
        ),
        custom.replace(
            "trust = \"custom\"\nca_certificate = \"/etc/aw-gateway/acl-proxy-roots.pem\"",
            "trust = \"system\"\nca_certificate = \"/etc/aw-gateway/acl-proxy-roots.pem\"",
        ),
        custom.replace(
            "trust = \"custom\"\nca_certificate = \"/etc/aw-gateway/acl-proxy-roots.pem\"",
            "trust = \"insecure\"\nca_certificate = \"/etc/aw-gateway/acl-proxy-roots.pem\"",
        ),
        custom.replace(
            "trust = \"custom\"\nca_certificate = \"/etc/aw-gateway/acl-proxy-roots.pem\"",
            "[container_agent.access_flow_relay.routes.transport.trust]\nkind = \"pem_bundle\"\npath = \"/etc/aw-gateway/acl-proxy-roots.pem\"",
        ),
    ] {
        let parsed = toml::from_str::<ContainerAgentFile>(&rejected);
        assert!(
            parsed.as_ref().is_err() || parsed.unwrap().validate().is_err(),
            "unexpectedly accepted:\n{rejected}"
        );
    }
}

#[test]
fn tls_route_indices_are_sequential_and_exclude_unix_routes() {
    let second_tls = r#"
[[container_agent.access_flow_relay.routes]]
name = "tls-second"
listen = "127.0.0.1:3130"
allowed_destination_ports = [8443]

[container_agent.access_flow_relay.routes.transport]
kind = "tls_tcp"
address = "proxy-two.example.test:7443"
server_name = "proxy-two.example.test"
trust = "custom"
ca_certificate = "/etc/aw-gateway/second-roots.pem"

"#;
    let raw = mixed_access_flow_relay().replacen(
        "[[container_agent.services]]",
        &format!("{second_tls}[[container_agent.services]]"),
        1,
    );
    let config: ContainerAgentFile = toml::from_str(&raw).unwrap();
    let compiled = config
        .container_agent
        .access_flow_relay
        .unwrap()
        .compile(AccessFlowRelayValidationMode::Agent, None)
        .unwrap();
    let indices = compiled
        .plan
        .routes()
        .iter()
        .filter_map(|route| match route.endpoint() {
            CompiledAccessFlowRelayEndpoint::Unix(_) => None,
            CompiledAccessFlowRelayEndpoint::TlsTcp { tls_index, .. } => Some(*tls_index),
        })
        .collect::<Vec<_>>();
    assert_eq!(indices, [0, 1]);
}

#[test]
fn tls_routes_accept_all_authored_and_activated_presentations() {
    for (authored, expected) in [
        (
            tls_access_flow_relay("kind = \"disabled\""),
            IdentityPresentation::Disabled,
        ),
        (
            tls_access_flow_relay("kind = \"anonymous\""),
            IdentityPresentation::Anonymous,
        ),
        (
            bearer_tls_access_flow_relay(),
            IdentityPresentation::Bearer(
                SensitiveBearer::new(b"abcdefghijklmnopqrstuvwxyzABCDEF").unwrap(),
            ),
        ),
    ] {
        let config: ContainerAgentFile = toml::from_str(&authored).unwrap();
        config.validate().unwrap();
        let relay = config.container_agent.access_flow_relay.unwrap();

        for mode in [
            AccessFlowRelayValidationMode::Gateway,
            AccessFlowRelayValidationMode::Agent,
        ] {
            let authored = relay.compile(mode, None).unwrap();
            assert_eq!(
                std::mem::discriminant(authored.plan.presentation()),
                std::mem::discriminant(&expected)
            );

            let activated = match &expected {
                IdentityPresentation::Disabled => IdentityPresentation::Disabled,
                IdentityPresentation::Anonymous => IdentityPresentation::Anonymous,
                IdentityPresentation::Bearer(_) => IdentityPresentation::Bearer(
                    SensitiveBearer::new(b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdef").unwrap(),
                ),
            };
            let activated = relay
                .compile_with_presentation(mode, activated, None)
                .unwrap();
            assert_eq!(
                std::mem::discriminant(activated.plan.presentation()),
                std::mem::discriminant(&expected)
            );
        }
    }
}

#[test]
fn tls_transport_rejects_templates_in_both_validation_modes() {
    for raw in [
        bearer_tls_access_flow_relay().replace(
            "proxy.example.test:7443",
            "{container_state_dir_in_container}:7443",
        ),
        bearer_tls_access_flow_relay().replace(
            "server_name = \"proxy.example.test\"",
            "server_name = \"{target}\"",
        ),
        bearer_tls_access_flow_relay().replace(
            "/etc/aw-gateway/acl-proxy-roots.pem",
            "/etc/{target}/roots.pem",
        ),
    ] {
        let config: ContainerAgentFile = toml::from_str(&raw).unwrap();
        let relay = config.container_agent.access_flow_relay.unwrap();
        for mode in [
            AccessFlowRelayValidationMode::Gateway,
            AccessFlowRelayValidationMode::Agent,
        ] {
            assert!(
                relay.compile(mode, None).is_err(),
                "{mode:?} accepted:\n{raw}"
            );
        }
    }
}

#[test]
fn tls_transport_rejects_invalid_addresses_names_and_trust_paths() {
    for (label, raw) in [
        (
            "address",
            bearer_tls_access_flow_relay()
                .replace("proxy.example.test:7443", "proxy.example.test:0"),
        ),
        (
            "address",
            bearer_tls_access_flow_relay()
                .replace("proxy.example.test:7443", "Proxy.example.test:7443"),
        ),
        (
            "address",
            bearer_tls_access_flow_relay().replace("proxy.example.test:7443", "0.0.0.0:7443"),
        ),
        (
            "server_name",
            bearer_tls_access_flow_relay().replace(
                "server_name = \"proxy.example.test\"",
                "server_name = \"*.example.test\"",
            ),
        ),
        (
            "server_name",
            bearer_tls_access_flow_relay().replace(
                "server_name = \"proxy.example.test\"",
                "server_name = \"Proxy.example.test\"",
            ),
        ),
    ] {
        let config: ContainerAgentFile = toml::from_str(&raw).unwrap();
        let error = config.validate().unwrap_err().to_string();
        assert!(error.contains(label), "{label}: {error}");
    }

    for path in [
        "relative/roots.pem",
        "/",
        "/etc/aw-gateway/",
        "/etc//aw-gateway/roots.pem",
        "/etc/./aw-gateway/roots.pem",
        "/etc/../aw-gateway/roots.pem",
    ] {
        let raw =
            bearer_tls_access_flow_relay().replace("/etc/aw-gateway/acl-proxy-roots.pem", path);
        let config: ContainerAgentFile = toml::from_str(&raw).unwrap();
        let error = config.validate().unwrap_err().to_string();
        assert!(
            error.contains("normalized absolute non-root"),
            "{path}: {error}"
        );
        assert!(!error.contains(path), "{path}: {error}");
    }
}

#[test]
fn tls_trust_path_enforces_authored_byte_and_component_bounds() {
    let exact_bytes = format!(
        "/{}",
        "a".repeat(access_tls_trust::MAX_TLS_TRUST_SOURCE_LOCATOR_BYTES - 1)
    );
    assert_eq!(
        exact_bytes.len(),
        access_tls_trust::MAX_TLS_TRUST_SOURCE_LOCATOR_BYTES
    );
    let exact_bytes_raw =
        bearer_tls_access_flow_relay().replace("/etc/aw-gateway/acl-proxy-roots.pem", &exact_bytes);
    let exact_bytes_config: ContainerAgentFile = toml::from_str(&exact_bytes_raw).unwrap();
    exact_bytes_config.validate().unwrap();

    let over_bytes = format!("{exact_bytes}a");
    let over_bytes_raw =
        bearer_tls_access_flow_relay().replace("/etc/aw-gateway/acl-proxy-roots.pem", &over_bytes);
    let over_bytes_config: ContainerAgentFile = toml::from_str(&over_bytes_raw).unwrap();
    let over_bytes_error = over_bytes_config.validate().unwrap_err().to_string();
    assert!(
        over_bytes_error.contains("exceeds a resource bound"),
        "{over_bytes_error}"
    );
    assert!(
        !over_bytes_error.contains(&over_bytes),
        "{over_bytes_error}"
    );

    let exact_components = format!(
        "/{}",
        std::iter::repeat_n("a", 256).collect::<Vec<_>>().join("/")
    );
    let exact_components_raw = bearer_tls_access_flow_relay()
        .replace("/etc/aw-gateway/acl-proxy-roots.pem", &exact_components);
    let exact_components_config: ContainerAgentFile =
        toml::from_str(&exact_components_raw).unwrap();
    exact_components_config.validate().unwrap();

    let over_components = format!("{exact_components}/a");
    let over_components_raw = bearer_tls_access_flow_relay()
        .replace("/etc/aw-gateway/acl-proxy-roots.pem", &over_components);
    let over_components_config: ContainerAgentFile = toml::from_str(&over_components_raw).unwrap();
    let over_components_error = over_components_config.validate().unwrap_err().to_string();
    assert!(
        over_components_error.contains("exceeds a resource bound"),
        "{over_components_error}"
    );
    assert!(
        !over_components_error.contains(&over_components),
        "{over_components_error}"
    );
}

#[test]
fn relay_transport_schema_rejects_unknown_cross_variant_and_trust_shapes() {
    let tls = bearer_tls_access_flow_relay();
    for invalid in [
        tls.replace(
            "address = \"proxy.example.test:7443\"",
            "address = \"proxy.example.test:7443\"\nclient_identity = \"/secret/client.pem\"",
        ),
        tls.replace(
            "address = \"proxy.example.test:7443\"",
            "address = \"proxy.example.test:7443\"\npath = \"/run/fallback.sock\"",
        ),
        tls.replace(
            "trust = \"custom\"",
            "trust = \"custom\"\ninsecure = true",
        ),
        tls.replace(
            "trust = \"custom\"\nca_certificate = \"/etc/aw-gateway/acl-proxy-roots.pem\"",
            "trust = \"custom\"\npath = \"/etc/aw-gateway/acl-proxy-roots.pem\"",
        ),
        tls.replace("trust = \"custom\"", "trust = \"platform\""),
        AGENT_ACCESS_FLOW_RELAY.replace(
            "path = \"/run/acl-proxy/transparent-http.sock\"",
            "path = \"/run/acl-proxy/transparent-http.sock\"\naddress = \"proxy.example.test:7443\"",
        ),
    ] {
        assert!(
            toml::from_str::<ContainerAgentFile>(&invalid).is_err(),
            "unexpectedly accepted:\n{invalid}"
        );
    }
}

#[test]
fn container_agent_accepts_all_typed_relay_presentations() {
    let disabled: ContainerAgentFile = toml::from_str(AGENT_ACCESS_FLOW_RELAY).unwrap();
    assert!(!disabled.container_agent.needs_identity_token());

    let anonymous_raw =
        AGENT_ACCESS_FLOW_RELAY.replace("kind = \"disabled\"", "kind = \"anonymous\"");
    let anonymous: ContainerAgentFile = toml::from_str(&anonymous_raw).unwrap();
    anonymous.validate().unwrap();
    assert!(!anonymous.container_agent.needs_identity_token());

    let bearer_raw = AGENT_ACCESS_FLOW_RELAY.replace(
        "kind = \"disabled\"",
        "kind = \"bearer_environment\"\nvariable = \"AW_ACCESS_FLOW_TEST_TOKEN\"",
    );
    let bearer: ContainerAgentFile = toml::from_str(&bearer_raw).unwrap();
    bearer.validate().unwrap();
    assert!(bearer.container_agent.needs_identity_token());
    assert_eq!(
        bearer.container_agent.access_flow_presentation_source(),
        Some("AW_ACCESS_FLOW_TEST_TOKEN")
    );
}

#[test]
fn relay_presentation_debug_redacts_bearer_environment_source() {
    let source = "AW_ACCESS_FLOW_TEST_TOKEN";
    let bearer_raw = AGENT_ACCESS_FLOW_RELAY.replace(
        "kind = \"disabled\"",
        &format!("kind = \"bearer_environment\"\nvariable = \"{source}\""),
    );
    let bearer: ContainerAgentFile = toml::from_str(&bearer_raw).unwrap();

    let debug = format!("{bearer:?}");
    assert!(debug.contains("BearerEnvironment"), "{debug}");
    assert!(debug.contains("<redacted>"), "{debug}");
    assert!(!debug.contains(source), "{debug}");
}

#[test]
fn service_only_parent_presentation_still_requests_host_identity_token() {
    let config: ContainerAgentFile = toml::from_str(crate::agent::DEFAULT_AGENT_CONFIG).unwrap();
    assert!(config.container_agent.access_flow_relay.is_none());
    assert!(config.container_agent.services_need_identity_token());
    assert!(config.container_agent.needs_identity_token());
}

#[test]
fn container_agent_rejects_partial_legacy_and_invalid_relay_presentations() {
    for invalid in [
        AGENT_ACCESS_FLOW_RELAY.replace("kind = \"disabled\"", "kind = \"bearer_environment\""),
        AGENT_ACCESS_FLOW_RELAY.replace(
            "kind = \"disabled\"",
            "kind = \"bearer_environment\"\nvariable = \"bad-name\"",
        ),
        AGENT_ACCESS_FLOW_RELAY.replace("kind = \"disabled\"", "kind = \"bearer\""),
        AGENT_ACCESS_FLOW_RELAY.replace(
            "[container_agent.access_flow_relay.presentation]",
            "[container_agent.access_flow_relay.identity]",
        ),
        AGENT_ACCESS_FLOW_RELAY.replace(
            "kind = \"disabled\"",
            "kind = \"disabled\"\nvariable = \"AW_IDENTITY_TOKEN\"",
        ),
    ] {
        let rejected = match toml::from_str::<ContainerAgentFile>(&invalid) {
            Ok(config) => config.validate().is_err(),
            Err(_) => true,
        };
        assert!(rejected, "unexpectedly accepted:\n{invalid}");
    }
}

#[test]
fn relay_presentation_source_uses_exact_common_grammar_and_bound() {
    for variable in [
        "AW_IDENTITY_TOKEN",
        "AW_ACCESS_FLOW_a",
        "AW_ACCESS_FLOW_lower_and_UPPER_09",
        &format!("AW_ACCESS_FLOW_{}", "b".repeat(241)),
    ] {
        let raw = AGENT_ACCESS_FLOW_RELAY.replace(
            "kind = \"disabled\"",
            &format!("kind = \"bearer_environment\"\nvariable = \"{variable}\""),
        );
        let config: ContainerAgentFile = toml::from_str(&raw).unwrap();
        config.validate().unwrap();
    }

    for variable in [
        "",
        "9starts_with_digit",
        "contains-hyphen",
        "contains.non_ascii_\u{e9}",
        &format!("AW_ACCESS_FLOW_{}", "b".repeat(242)),
    ] {
        let raw = AGENT_ACCESS_FLOW_RELAY.replace(
            "kind = \"disabled\"",
            &format!("kind = \"bearer_environment\"\nvariable = \"{variable}\""),
        );
        let config: ContainerAgentFile = toml::from_str(&raw).unwrap();
        let error = config.validate().unwrap_err().to_string();
        assert!(error.contains("[A-Za-z_]"), "{variable:?}: {error}");
        if !variable.is_empty() {
            assert!(!error.contains(variable), "{variable:?}: {error}");
        }
    }
}

#[test]
fn relay_presentation_source_rejects_every_name_outside_product_namespace() {
    for variable in [
        "AW_ACCESS_FLOW_",
        "PATH",
        "GCONV_PATH",
        "GLIBC_TUNABLES",
        "SSLKEYLOGFILE",
        "HTTPS_PROXY",
        "RUST_BACKTRACE",
        "LD_PRELOAD",
        "LD_LIBRARY_PATH",
        "LD_ARBITRARY_FUTURE_CONTROL",
        "DYLD_ARBITRARY_FUTURE_CONTROL",
        "BASH_ENV",
        "HOME",
        "XDG_STATE_HOME",
        "DOCKER_HOST",
        "CONTAINER_HOST",
        "AW_CONTAINER_CONTROL_TOKEN",
        "AW_AUTHENTICATED_UID",
        "AW_AUTHENTICATED_GID",
        "AW_CONTAINER_STATE_DIR",
        "AW_CONTAINER_AGENT_CONFIG",
        "AW_CONTAINER_BOOTSTRAP_CONFIG",
        "AW_CONTAINER_AGENT_LOG_LEVEL",
        "AW_GATEWAY_CONFIG",
        "AW_GATEWAY_CONFIG_HOME",
        "AW_GATEWAY_STATE_HOME",
        "AW_GATEWAY_LOG_LEVEL",
        "AW_SSHD_POLICY_CONFIG",
        "SHELL",
        "SSH_ORIGINAL_COMMAND",
        "TERM",
    ] {
        let raw = AGENT_ACCESS_FLOW_RELAY.replace(
            "kind = \"disabled\"",
            &format!("kind = \"bearer_environment\"\nvariable = \"{variable}\""),
        );
        let config: ContainerAgentFile = toml::from_str(&raw).unwrap();
        let error = config.validate().unwrap_err().to_string();
        assert!(error.contains("AW Access Flow source namespace"), "{error}");
        assert!(!error.contains(variable), "{variable:?}: {error}");
    }
}

#[test]
fn service_identity_inheritance_requires_the_canonical_entry_name() {
    let invalid = r#"
schema_version = "1"

[[container_agent.services]]
name = "service"
command = ["/bin/true"]

[container_agent.services.env]
OTHER = { inherit = "AW_IDENTITY_TOKEN" }
"#;
    let config: ContainerAgentFile = toml::from_str(invalid).unwrap();
    let error = config.validate().unwrap_err().to_string();
    assert!(error.contains("identity environment contract"), "{error}");
    assert!(!error.contains("AW_IDENTITY_TOKEN"), "{error}");
}

#[test]
fn service_identity_destination_accepts_only_canonical_inheritance() {
    let valid = r#"
schema_version = "1"

[[container_agent.services]]
name = "service"
command = ["/bin/true"]

[container_agent.services.env]
AW_IDENTITY_TOKEN = { inherit = "AW_IDENTITY_TOKEN" }
"#;
    let config: ContainerAgentFile = toml::from_str(valid).unwrap();
    config.validate().unwrap();
    assert!(config.container_agent.services_need_identity_token());

    for invalid_entry in [
        r#"{ value = "literal-bearer-secret" }"#,
        r#"{ file = "/private/identity-token-secret" }"#,
        r#"{ inherit = "OTHER_SECRET_SOURCE" }"#,
        r#"{ inherit = "AW_IDENTITY_TOKEN", required = false }"#,
        r#"{ inherit = "AW_IDENTITY_TOKEN", interpolate = false }"#,
    ] {
        let raw = valid.replace(r#"{ inherit = "AW_IDENTITY_TOKEN" }"#, invalid_entry);
        let config: ContainerAgentFile = toml::from_str(&raw).unwrap();
        let error = config.validate().unwrap_err().to_string();
        assert!(
            error.contains("identity environment contract"),
            "{invalid_entry}: {error}"
        );
        for sensitive in [
            "literal-bearer-secret",
            "/private/identity-token-secret",
            "OTHER_SECRET_SOURCE",
            "AW_IDENTITY_TOKEN",
        ] {
            assert!(!error.contains(sensitive), "{invalid_entry}: {error}");
        }
    }
}

#[test]
fn identity_environment_debug_redacts_env_value_service_and_agent_file() {
    let canonical = r#"
schema_version = "1"

[[container_agent.services]]
name = "service"
command = ["/bin/true"]

[container_agent.services.env]
AW_IDENTITY_TOKEN = { inherit = "AW_IDENTITY_TOKEN" }
"#;
    let invalid_source = canonical.replace(
        r#"{ inherit = "AW_IDENTITY_TOKEN" }"#,
        r#"{ inherit = "private-token.locator" }"#,
    );
    for raw in [canonical.to_string(), invalid_source] {
        let config: ContainerAgentFile = toml::from_str(&raw).unwrap();
        let service = &config.container_agent.services[0];
        let value = service.env.values().next().unwrap();
        for debug in [
            format!("{value:?}"),
            format!("{service:?}"),
            format!("{config:?}"),
        ] {
            assert!(
                debug.contains("<redacted>") || debug.contains("env_entry_count: 1"),
                "{debug}"
            );
            for sensitive in ["AW_IDENTITY_TOKEN", "private-token.locator"] {
                assert!(!debug.contains(sensitive), "{debug}");
            }
        }
    }
}

#[test]
fn identity_environment_preflight_redacts_malformed_keys_and_sources() {
    for (raw, sensitive) in [
        (
            r#"
schema_version = "1"

[[container_agent.services]]
name = "service"
command = ["/bin/true"]

[container_agent.services.env]
AW_IDENTITY_TOKEN = { inherit = "private-token.locator" }
"#,
            "private-token.locator",
        ),
        (
            r#"
schema_version = "1"

[[container_agent.services]]
name = "service"
command = ["/bin/true"]

[container_agent.services.env]
"private-token.locator" = { inherit = "AW_IDENTITY_TOKEN" }
"#,
            "private-token.locator",
        ),
    ] {
        let config: ContainerAgentFile = toml::from_str(raw).unwrap();
        let error = config.validate().unwrap_err().to_string();
        assert!(error.contains("identity environment contract"), "{error}");
        assert!(!error.contains(sensitive), "{error}");
        assert!(!error.contains("AW_IDENTITY_TOKEN"), "{error}");
    }
}

#[test]
fn canonical_relay_and_service_identity_rejects_additional_alias_inheritance() {
    let invalid = AGENT_ACCESS_FLOW_RELAY
        .replace(
            "kind = \"disabled\"",
            "kind = \"bearer_environment\"\nvariable = \"AW_IDENTITY_TOKEN\"",
        )
        .replace(
            "name = \"transparent-firewall\"\ncommand = [\"/bin/true\"]",
            r#"name = "transparent-firewall"
command = ["/bin/true"]

[container_agent.services.env]
AW_IDENTITY_TOKEN = { inherit = "AW_IDENTITY_TOKEN" }
OTHER = { inherit = "AW_IDENTITY_TOKEN" }"#,
        );
    let config: ContainerAgentFile = toml::from_str(&invalid).unwrap();
    let error = config.validate().unwrap_err().to_string();
    assert!(error.contains("identity environment contract"), "{error}");
    assert!(!error.contains("AW_IDENTITY_TOKEN"), "{error}");
}

#[test]
fn container_agent_rejects_relay_source_in_service_environments() {
    let bearer = AGENT_ACCESS_FLOW_RELAY.replace(
        "kind = \"disabled\"",
        "kind = \"bearer_environment\"\nvariable = \"AW_ACCESS_FLOW_TEST_TOKEN\"",
    );
    let service_marker = "name = \"transparent-firewall\"\ncommand = [\"/bin/true\"]";
    for environment in [
        "[container_agent.services.env]\nAW_ACCESS_FLOW_TEST_TOKEN = { value = \"literal\" }",
        "[container_agent.services.env]\nOTHER = { inherit = \"AW_ACCESS_FLOW_TEST_TOKEN\" }",
    ] {
        let invalid = bearer.replace(
            service_marker,
            &format!("{service_marker}\n\n{environment}"),
        );
        let config: ContainerAgentFile = toml::from_str(&invalid).unwrap();
        let error = config.validate().unwrap_err().to_string();
        assert!(error.contains("access flow presentation source"), "{error}");
        assert!(!error.contains("AW_ACCESS_FLOW_TEST_TOKEN"), "{error}");
    }
}

#[test]
fn gateway_relay_templates_render_to_strict_agent_literals() {
    let raw = AGENT_ACCESS_FLOW_RELAY.replace(
        "/run/acl-proxy/transparent-http.sock",
        "{container_state_dir_in_container}/transparent-http.sock",
    );
    let mut config: ContainerAgentFile = toml::from_str(&raw).unwrap();
    let relay = config.container_agent.access_flow_relay.as_mut().unwrap();
    relay
        .render(&BTreeMap::from([(
            "container_state_dir_in_container".into(),
            "/run/aw-gateway".into(),
        )]))
        .unwrap();
    config.validate().unwrap();
    let encoded = toml::to_string(&config).unwrap();
    assert!(encoded.contains("/run/aw-gateway/transparent-http.sock"));
    assert!(!encoded.contains('{'));
}

#[test]
fn container_agent_rejects_unknown_partial_and_removed_relay_shapes() {
    for invalid in [
        AGENT_ACCESS_FLOW_RELAY.replace("kind = \"unix\"", "kind = \"tls_tcp\""),
        AGENT_ACCESS_FLOW_RELAY.replace(
            "path = \"/run/acl-proxy/transparent-http.sock\"",
            "path = \"/run/acl-proxy/transparent-http.sock\"\ncertificate = \"/tmp/cert\"",
        ),
        AGENT_ACCESS_FLOW_RELAY.replace(
            "[container_agent.access_flow_relay.presentation]\nkind = \"disabled\"\n",
            "",
        ),
        AGENT_ACCESS_FLOW_RELAY.replace("access_flow_relay", "local_flow_relay"),
        AGENT_ACCESS_FLOW_RELAY.replace("@access-flow-relay", "@local-flow-relay"),
    ] {
        let rejected = match toml::from_str::<ContainerAgentFile>(&invalid) {
            Ok(config) => config.validate().is_err(),
            Err(_) => true,
        };
        assert!(rejected, "unexpectedly accepted:\n{invalid}");
    }
}

#[test]
fn container_agent_relay_participates_in_dependency_cycle_validation() {
    let cyclic = AGENT_ACCESS_FLOW_RELAY.replace(
        "name = \"transparent-firewall\"\ncommand = [\"/bin/true\"]",
        "name = \"transparent-firewall\"\ncommand = [\"/bin/true\"]\ndepends_on = [\"@access-flow-relay\"]",
    );
    let config: ContainerAgentFile = toml::from_str(&cyclic).unwrap();
    let error = config.validate().unwrap_err().to_string();
    assert!(error.contains("dependency cycle"), "{error}");
    assert!(error.contains("@access-flow-relay"), "{error}");
}

#[test]
fn gateway_relay_overlay_is_whole_table_replacement() {
    let config: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[target_defaults.container_agent.access_flow_relay]
setup_timeout = "2s"
drain_timeout = "10s"
max_connections = 32
copy_buffer_bytes_per_direction = 16384

[target_defaults.container_agent.access_flow_relay.presentation]
kind = "disabled"

[[target_defaults.container_agent.access_flow_relay.routes]]
name = "default-http"
listen = "127.0.0.1:3128"
allowed_destination_ports = [80]

[target_defaults.container_agent.access_flow_relay.routes.transport]
kind = "unix"
path = "/run/default.sock"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "default"

[targets.default.container_agent.access_flow_relay]
setup_timeout = "3s"
drain_timeout = "11s"
max_connections = 8
copy_buffer_bytes_per_direction = 8192

[targets.default.container_agent.access_flow_relay.presentation]
kind = "disabled"

[[targets.default.container_agent.access_flow_relay.routes]]
name = "target-https"
listen = "127.0.0.1:3129"
allowed_destination_ports = [443]

[targets.default.container_agent.access_flow_relay.routes.transport]
kind = "unix"
path = "/run/target.sock"
"#,
    )
    .unwrap();
    config.validate().unwrap();
    let target = config.effective_target("default").unwrap();
    let relay = target.container_agent.access_flow_relay.unwrap();
    assert_eq!(relay.setup_timeout, "3s");
    assert_eq!(relay.routes.len(), 1);
    assert_eq!(relay.routes[0].name, "target-https");
}

#[test]
fn gateway_execution_context_overlays_without_replacing_the_relay() {
    let config: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[target_defaults.container_agent]
access_flow_execution_context = "external"

[target_defaults.container_agent.access_flow_relay]
setup_timeout = "2s"
drain_timeout = "10s"
max_connections = 32
copy_buffer_bytes_per_direction = 16384

[target_defaults.container_agent.access_flow_relay.presentation]
kind = "disabled"

[[target_defaults.container_agent.access_flow_relay.routes]]
name = "http"
listen = "127.0.0.1:3128"
allowed_destination_ports = [80]

[target_defaults.container_agent.access_flow_relay.routes.transport]
kind = "unix"
path = "/run/access-flow.sock"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "default"

[targets.default.container_agent]
access_flow_execution_context = "internal"
"#,
    )
    .unwrap();
    config.validate().unwrap();
    let target = config.effective_target("default").unwrap();
    assert_eq!(
        target
            .container_agent
            .access_flow_execution_context
            .as_deref(),
        Some("internal")
    );
    let relay = target.container_agent.access_flow_relay.unwrap();
    assert_eq!(relay.setup_timeout, "2s");
    assert_eq!(relay.routes.len(), 1);
    assert_eq!(relay.routes[0].name, "http");
}

#[test]
fn gateway_incomplete_relay_replacement_does_not_borrow_inherited_fields() {
    let invalid = r#"
schema_version = "1"

[target_defaults.container_agent.access_flow_relay]
setup_timeout = "2s"
drain_timeout = "10s"
max_connections = 32
copy_buffer_bytes_per_direction = 16384

[target_defaults.container_agent.access_flow_relay.presentation]
kind = "disabled"

[[target_defaults.container_agent.access_flow_relay.routes]]
name = "default-http"
listen = "127.0.0.1:3128"
allowed_destination_ports = [80]

[target_defaults.container_agent.access_flow_relay.routes.transport]
kind = "unix"
path = "/run/default.sock"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "default"

[targets.default.container_agent.access_flow_relay]
setup_timeout = "3s"
"#;
    assert!(toml::from_str::<GatewayConfig>(invalid).is_err());
}

#[test]
fn standalone_container_agent_rejects_gateway_service_user_templates() {
    let cfg: ContainerAgentFile = toml::from_str(
        r#"
schema_version = "1"

[[container_agent.services]]
name = "worker"
user = "{container_user}"
command = ["worker"]
"#,
    )
    .unwrap();

    let err = cfg.validate().unwrap_err().to_string();
    assert!(err.contains("service.user"), "{err}");
}

#[cfg(target_os = "linux")]
#[test]
fn host_socket_exposures_parse_and_replace_same_keys_atomically() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[target_defaults.host_socket_exposures.traffic]
host_path = "/tmp/default.sock"
container_path = "/run/default.sock"
selinux_relabel = "none"

[target_defaults.host_socket_exposures.metrics]
host_path = "/tmp/metrics.sock"
container_path = "/run/metrics.sock"
selinux_relabel = "shared"

[target_templates.host_proxy.host_socket_exposures.traffic]
host_path = "/tmp/template.sock"
container_path = "/run/template.sock"
selinux_relabel = "private"

[targets.default]
use = ["host_proxy"]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[targets.default.host_socket_exposures.traffic]
host_path = "/tmp/target.sock"
container_path = "/run/target.sock"
selinux_relabel = "none"
"#,
    )
    .unwrap();

    cfg.validate().unwrap();
    let target = cfg.effective_target("default").unwrap();
    assert_eq!(target.host_socket_exposures.len(), 2);
    assert_eq!(
        target.host_socket_exposures["traffic"],
        HostSocketExposureConfig {
            host_path: "/tmp/target.sock".into(),
            container_path: "/run/target.sock".into(),
            user: "root".into(),
            selinux_relabel: SelinuxRelabel::None,
        }
    );
    assert_eq!(
        target.host_socket_exposures["metrics"].selinux_relabel,
        SelinuxRelabel::Shared
    );
}

#[test]
fn host_socket_exposures_reject_unknown_fields_and_aliases() {
    for field in ["source", "direction", "readonly"] {
        let raw = format!(
            r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{{image_slug}}"

[targets.default.host_socket_exposures.traffic]
host_path = "/tmp/traffic.sock"
container_path = "/run/traffic.sock"
selinux_relabel = "none"
{field} = "unsupported"
"#
        );
        let err = toml::from_str::<GatewayConfig>(&raw)
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown field"), "{err}");
        assert!(err.contains(field), "{err}");
    }
}

#[test]
fn host_socket_exposures_reject_static_path_errors_without_live_sockets() {
    for container_path in [
        "relative.sock",
        "relative/{container_home}/traffic.sock",
        "/run/../traffic.sock",
        "/run//traffic.sock",
        "/",
    ] {
        let input = format!(
            r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
name = "ubuntu-dev"

[targets.default.host_socket_exposures.traffic]
host_path = "/definitely/not/a/live/socket"
container_path = {container_path:?}
selinux_relabel = "none"
"#
        );
        let err = toml::from_str::<GatewayConfig>(&input)
            .unwrap()
            .validate()
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("normalized absolute non-root"),
            "{container_path}: {err}"
        );
    }

    let duplicate = r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
name = "ubuntu-dev"

[targets.default.host_socket_exposures.first]
host_path = "/tmp/shared.sock"
container_path = "/run/first.sock"
selinux_relabel = "none"

[targets.default.host_socket_exposures.second]
host_path = "/tmp/shared.sock"
container_path = "/run/second.sock"
selinux_relabel = "none"
"#;
    let err = toml::from_str::<GatewayConfig>(duplicate)
        .unwrap()
        .validate()
        .unwrap_err()
        .to_string();
    assert!(err.contains("duplicates"), "{err}");

    let duplicate_container = duplicate
        .replacen("/tmp/shared.sock", "/tmp/first.sock", 1)
        .replace("/run/second.sock", "/run/first.sock");
    let err = toml::from_str::<GatewayConfig>(&duplicate_container)
        .unwrap()
        .validate()
        .unwrap_err()
        .to_string();
    assert!(err.contains("container_path duplicates"), "{err}");
}

#[cfg(target_os = "linux")]
#[test]
fn host_socket_exposure_static_validation_allows_rendered_container_paths() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "ubuntu-dev"

[targets.default.host_socket_exposures.traffic]
host_path = "/definitely/not/a/live/socket"
container_path = "{container_home}/traffic.sock"
user = "{container_user}"
selinux_relabel = "none"
"#,
    )
    .unwrap();
    cfg.validate().unwrap();
}

#[test]
fn container_agent_services_reject_removed_startup_phase() {
    let raw = r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "ubuntu-dev"

[targets.default.container_agent]
enabled = true

[[targets.default.container_agent.services]]
name = "firewall"
required = true
user = "root"
startup_phase = "pre_gate"
command = ["firewall"]
"#;

    let err = toml::from_str::<GatewayConfig>(raw)
        .unwrap_err()
        .to_string();
    assert!(err.contains("unknown field `startup_phase`"), "{err}");
}

#[test]
fn container_agent_services_reject_host_only_command_health_checks() {
    let raw = r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "ubuntu-dev"

[targets.default.container_agent]
enabled = true

[[targets.default.container_agent.services]]
name = "firewall"
required = true
user = "root"
command = ["firewall"]
health_check = { type = "command", command = ["firewall", "check"] }
"#;

    let err = toml::from_str::<GatewayConfig>(raw)
        .unwrap()
        .validate()
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("service health_check does not support command checks"),
        "{err}"
    );
}

#[test]
fn colima_rejects_host_socket_exposures_during_config_validation() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[runtime]
type = "colima"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[targets.default.host_socket_exposures.traffic]
host_path = "/tmp/traffic.sock"
container_path = "/run/traffic.sock"
selinux_relabel = "none"
"#,
    )
    .unwrap();

    let err = cfg.validate().unwrap_err().to_string();
    assert!(err.contains("host_socket_exposures"), "{err}");
    assert!(err.contains("colima"), "{err}");
}

#[test]
fn root_extends_replaces_host_socket_exposure_entries_atomically() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base.toml");
    let child = dir.path().join("child.toml");
    std::fs::write(
        &base,
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[targets.default.host_socket_exposures.traffic]
host_path = "/tmp/base.sock"
container_path = "/run/base.sock"
selinux_relabel = "none"
"#,
    )
    .unwrap();
    std::fs::write(
        &child,
        r#"
extends = "base.toml"

[targets.default.host_socket_exposures.traffic]
host_path = "/tmp/child.sock"
container_path = "/run/child.sock"
"#,
    )
    .unwrap();

    let err = format!("{:#}", GatewayConfig::load(&child).unwrap_err());
    assert!(err.contains("selinux_relabel"), "{err}");
}

#[test]
fn root_extends_replaces_access_flow_relay_atomically() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base.toml");
    let child = dir.path().join("child.toml");
    std::fs::write(
        &base,
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[targets.default.container_agent.access_flow_relay]
setup_timeout = "2s"
drain_timeout = "10s"
max_connections = 32
copy_buffer_bytes_per_direction = 16384

[targets.default.container_agent.access_flow_relay.presentation]
kind = "disabled"

[[targets.default.container_agent.access_flow_relay.routes]]
name = "http"
listen = "127.0.0.1:3128"
allowed_destination_ports = [80]

[targets.default.container_agent.access_flow_relay.routes.transport]
kind = "unix"
path = "/run/base.sock"
"#,
    )
    .unwrap();
    std::fs::write(
        &child,
        r#"
extends = "base.toml"

[targets.default.container_agent.access_flow_relay]
setup_timeout = "3s"
"#,
    )
    .unwrap();

    let error = format!("{:#}", GatewayConfig::load(&child).unwrap_err());
    assert!(error.contains("drain_timeout"), "{error}");
}

#[test]
fn access_flow_relay_ports_are_explicit_sets_or_any() {
    for value in ["\"any\"", "[22, 5432]", "[80, 8080]"] {
        let raw = AGENT_ACCESS_FLOW_RELAY.replace(
            "allowed_destination_ports = [80]",
            &format!("allowed_destination_ports = {value}"),
        );
        let cfg: ContainerAgentFile = toml::from_str(&raw).unwrap();
        cfg.validate().unwrap();
        let compiled = cfg
            .container_agent
            .access_flow_relay
            .unwrap()
            .compile(AccessFlowRelayValidationMode::Agent, None)
            .unwrap();
        let ports = compiled.plan.routes()[0].allowed_destination_ports();
        assert_eq!(
            ports.allows(std::num::NonZeroU16::new(65535).unwrap()),
            value == "\"any\""
        );
    }
    for value in ["\"all\"", "[]", "[0]", "[65536]", "true", "{ any = true }"] {
        let raw = AGENT_ACCESS_FLOW_RELAY.replace(
            "allowed_destination_ports = [80]",
            &format!("allowed_destination_ports = {value}"),
        );
        let parsed = toml::from_str::<ContainerAgentFile>(&raw);
        assert!(
            parsed.as_ref().is_err() || parsed.unwrap().validate().is_err(),
            "accepted {value}"
        );
    }
}

#[test]
fn user_marker_enablement_is_explicit_and_strict() {
    let raw = r#"
schema_version = "1"
[[container_agent.services]]
name = "worker"
required = false
user = "worker"
command = ["/bin/true"]
[container_agent.services.enablement]
kind = "user_marker"
"#;
    let cfg: ContainerAgentFile = toml::from_str(raw).unwrap();
    cfg.validate().unwrap();
    assert!(matches!(
        cfg.container_agent.services[0].enablement,
        Some(ServiceEnablement::UserMarker {})
    ));
    let unconditional = raw
        .split("[container_agent.services.enablement]")
        .next()
        .unwrap();
    let cfg: ContainerAgentFile = toml::from_str(unconditional).unwrap();
    cfg.validate().unwrap();
    assert!(cfg.container_agent.services[0].enablement.is_none());
    for extra in ["path = \"arbitrary\"", "unknown = true"] {
        assert!(toml::from_str::<ContainerAgentFile>(&format!("{raw}\n{extra}")).is_err());
    }
    assert!(toml::from_str::<ContainerAgentFile>(&raw.replace("user_marker", "other")).is_err());
    let cfg: ContainerAgentFile =
        toml::from_str(&raw.replace("required = false", "required = true")).unwrap();
    assert!(
        cfg.validate()
            .unwrap_err()
            .to_string()
            .contains("required = false")
    );
    let cfg: ContainerAgentFile = toml::from_str(&format!("{raw}\n[[container_agent.services]]\nname = \"dependent\"\ncommand = [\"/bin/true\"]\ndepends_on = [\"worker\"]\n")).unwrap();
    assert!(
        cfg.validate()
            .unwrap_err()
            .to_string()
            .contains("cannot depend on user-toggleable")
    );
}

#[test]
fn service_catalog_path_is_absolute_and_overlays_as_one_value() {
    for path in [
        "relative.json",
        "/",
        "/run/../tmp/catalog",
        "/run/\0catalog",
    ] {
        let mut cfg: ContainerAgentFile = toml::from_str(r#"schema_version = "1""#).unwrap();
        cfg.container_agent.service_catalog = Some(path.into());
        assert!(cfg.validate().is_err(), "accepted {path:?}");
    }
    let earlier = ContainerAgentConfigInput {
        service_catalog: Some("/run/first/catalog.json".into()),
        ..Default::default()
    };
    let later = ContainerAgentConfigInput {
        service_catalog: Some("/run/second/catalog.json".into()),
        ..Default::default()
    };
    let cfg = earlier.overlay(&later).unwrap().into_effective().unwrap();
    assert_eq!(
        cfg.service_catalog.unwrap(),
        std::path::PathBuf::from("/run/second/catalog.json")
    );
}

#[test]
fn relay_cannot_use_a_user_marker_service_as_a_prerequisite() {
    let mut cfg: ContainerAgentFile = toml::from_str(AGENT_ACCESS_FLOW_RELAY).unwrap();
    let service: ServiceConfig = toml::from_str(
        r#"
name = "optional-worker"
required = false
command = ["/bin/true"]
[enablement]
kind = "user_marker"
"#,
    )
    .unwrap();
    cfg.container_agent.services.push(service);
    cfg.container_agent
        .access_flow_relay
        .as_mut()
        .unwrap()
        .start_after_services = vec!["optional-worker".into()];
    assert!(
        cfg.validate()
            .unwrap_err()
            .to_string()
            .contains("cannot reference user-toggleable")
    );
}

#[test]
fn identity_token_helper_argv_validation_is_strict_and_optional() {
    let mut cfg: GatewayConfig = toml::from_str(crate::gateway::DEFAULT_GATEWAY_CONFIG).unwrap();
    assert!(cfg.identity_token.helper.is_none());
    for argv in [
        vec![],
        vec!["".into()],
        vec!["  ".into()],
        vec!["helper".into(), "bad\0arg".into()],
    ] {
        cfg.identity_token.helper = Some(argv);
        assert!(
            cfg.validate()
                .unwrap_err()
                .to_string()
                .contains("identity_token.helper")
        );
    }
    cfg.identity_token.helper = Some(vec![
        "/usr/local/bin/identity-helper".into(),
        "--token".into(),
        "".into(),
    ]);
    cfg.validate().unwrap();
    assert!(!format!("{cfg:?}").contains("/usr/local/bin/identity-helper"));
    assert!(toml::from_str::<IdentityTokenConfig>("helper = 'command'").is_err());
    assert!(toml::from_str::<IdentityTokenConfig>("helper = ['helper']\nunknown = true").is_err());
}

/// A peer target is a strict client destination, and the peer build leaves `[http]` unread.
#[cfg(feature = "peer")]
mod peer_targets {
    use super::*;
    use std::path::PathBuf;

    const FARM: &str = r#"[targets.farm]
kind = "peer"
endpoint = "https://build.example.test:9443"
profile = "checks"
token_file = "/run/secrets/farm"
trust = "system"
"#;

    const LOCAL: &str =
        "[targets.default]\nimage = \"ubuntu/dev\"\nmode = \"fixed\"\nname = \"{image_slug}\"\n";

    fn load(text: &str) -> anyhow::Result<GatewayConfig> {
        let cfg: GatewayConfig = toml::from_str(&format!("schema_version = \"1\"\n{text}"))?;
        cfg.validate()?;
        Ok(cfg)
    }

    fn refused(text: &str) -> String {
        format!("{:#}", load(text).expect_err(text))
    }

    #[test]
    fn a_client_needs_nothing_but_the_peers_it_reaches() {
        let cfg = load(FARM).unwrap();
        assert_eq!(
            cfg.targets.peers["farm"],
            PeerTarget {
                endpoint: "https://build.example.test:9443".into(),
                profile: "checks".into(),
                backend: PeerBackend::Podman,
                token_file: PathBuf::from("/run/secrets/farm"),
                trust: TlsClientTrustMode::System,
                ca_file: None,
            }
        );
        assert_eq!(cfg.default_target(), None);
        assert!(cfg.effective_targets().unwrap().is_empty());
        // Podman unless the target says otherwise. Nothing else names a backend.
        let hosted = load(&format!("{FARM}backend = \"modal\"\n")).unwrap();
        assert_eq!(hosted.targets.peers["farm"].backend, PeerBackend::Modal);
        assert!(
            toml::to_string(&hosted)
                .unwrap()
                .contains("backend = \"modal\"")
        );
        let written = toml::to_string(&cfg).unwrap();
        assert!(written.contains("backend = \"podman\""), "{written}");
        assert!(
            written.contains("kind = \"peer\"") && written.contains("profile = \"checks\""),
            "{written}"
        );

        // Beside local targets, the implicit default stays a container.
        let mixed = load(&format!("{LOCAL}{FARM}")).unwrap();
        assert_eq!(mixed.default_target(), Some("default"));
        assert_eq!(mixed.targets.peers.len(), 1);
        assert!(mixed.effective_target("farm").is_err());
        assert!(refused("").contains("at least one target is required"));
    }

    #[test]
    fn accepts_verified_tls_private_roots_and_explicit_loopback_development() {
        for (change, with) in [
            (
                "endpoint = \"https://build.example.test:9443\"",
                "endpoint = \"https://build.example.test\"",
            ),
            (
                "endpoint = \"https://build.example.test:9443\"",
                "endpoint = \"https://192.0.2.10:9443\"",
            ),
            (
                "endpoint = \"https://build.example.test:9443\"",
                "endpoint = \"http://127.0.0.1:9443\"",
            ),
            (
                "endpoint = \"https://build.example.test:9443\"",
                "endpoint = \"http://[::1]:9443\"",
            ),
            (
                "trust = \"system\"",
                "trust = \"custom\"\nca_file = \"/etc/aw-gateway/farm-roots.pem\"",
            ),
            (
                "trust = \"system\"",
                "trust = \"system_plus_custom\"\nca_file = \"/etc/aw-gateway/farm-roots.pem\"",
            ),
        ] {
            load(&FARM.replace(change, with)).unwrap_or_else(|error| panic!("{with}: {error:#}"));
        }
        let bypass = FARM
            .replace("https://build.example.test:9443", "http://127.0.0.1:9443")
            .replace("trust = \"system\"", "trust = \"insecure\"");
        assert_eq!(
            load(&bypass).unwrap().targets.peers["farm"].trust,
            TlsClientTrustMode::Insecure
        );
        assert!(load(&bypass.replace("http://", "https://")).is_err());
    }

    #[test]
    fn refuses_a_peer_that_is_malformed_inherits_or_is_referred_to() {
        let endpoint = |value: &str| FARM.replace("https://build.example.test:9443", value);
        for (text, expected) in [
            (
                endpoint("http://build.example.test:9443"),
                "must use https unless the host is a loopback address",
            ),
            (
                endpoint("http://localhost:9443"),
                "must use https unless the host is a loopback address",
            ),
            (
                endpoint("HTTPS://build.example.test"),
                "must start with https://",
            ),
            (
                endpoint("build.example.test:9443"),
                "must start with https://",
            ),
            (
                endpoint("https://build.example.test:9443/api/v2"),
                "targets.farm.endpoint",
            ),
            (
                endpoint("https://build.example.test/"),
                "targets.farm.endpoint",
            ),
            (
                endpoint("https://build.example.test?x=1"),
                "targets.farm.endpoint",
            ),
            (
                endpoint("https://user:key@build.example.test"),
                "targets.farm.endpoint",
            ),
            (endpoint("https://build.example.test:0"), "malformed port"),
            (
                endpoint("https://build.example.test:99999"),
                "malformed port",
            ),
            (endpoint("https://"), "targets.farm.endpoint"),
            (endpoint("https://[::1"), "unclosed address"),
            (
                FARM.replace("trust = \"system\"", "trust = \"insecure\""),
                "only for a loopback endpoint",
            ),
            (
                FARM.replace("trust = \"system\"", "trust = \"custom\""),
                "ca_file is required",
            ),
            (
                FARM.replace(
                    "trust = \"system\"",
                    "trust = \"system\"\nca_file = \"/etc/roots.pem\"",
                ),
                "ca_file is only used with",
            ),
            (
                FARM.replace(
                    "trust = \"system\"",
                    "trust = \"custom\"\nca_file = \"roots.pem\"",
                ),
                "targets.farm.ca_file",
            ),
            (
                FARM.replace("trust = \"system\"", "trust = \"pinned\""),
                "targets.farm",
            ),
            (
                FARM.replace("/run/secrets/farm", "secrets/farm"),
                "targets.farm.token_file",
            ),
            (
                FARM.replace("/run/secrets/farm", "/run/secrets/../farm"),
                "targets.farm.token_file",
            ),
            (
                FARM.replace("/run/secrets/farm", "/run/secrets/"),
                "targets.farm.token_file",
            ),
            (
                FARM.replace("profile = \"checks\"", "profile = \"Checks\""),
                "targets.farm.profile",
            ),
            (FARM.replace("profile = \"checks\"\n", ""), "targets.farm"),
            (FARM.replace("trust = \"system\"\n", ""), "targets.farm"),
            // Nothing is inherited, selected or overridden.
            (format!("{FARM}mode = \"ephemeral\"\n"), "targets.farm"),
            (format!("{FARM}use = [\"base\"]\n"), "targets.farm"),
            (format!("{FARM}image = \"ubuntu/dev\"\n"), "targets.farm"),
            (format!("{FARM}token = \"inline-key\"\n"), "targets.farm"),
            (format!("{FARM}backend = \"Modal\"\n"), "targets.farm"),
            (format!("{FARM}backend = \"docker\"\n"), "targets.farm"),
            (
                FARM.replace("[targets.farm]", "[target_templates.farm]"),
                "a peer is not a template",
            ),
            (
                format!("default_target = \"farm\"\n{LOCAL}{FARM}"),
                "default_target \"farm\" must be a container target",
            ),
            (
                format!("default_target = \"farm\"\n{FARM}"),
                "default_target \"farm\" must be a container target",
            ),
            (
                format!("{LOCAL}{FARM}[launches.check]\ntarget = \"farm\"\ncommand = [\"make\"]\n"),
                "cannot target peer \"farm\"",
            ),
            (
                FARM.replace("kind = \"peer\"", "kind = \"remote\""),
                "kind must be container, modal or peer",
            ),
        ] {
            let error = refused(&text);
            assert!(error.contains(expected), "{expected}: {error}");
            assert!(!error.contains("inline-key"), "{error}");
        }
    }

    #[test]
    fn leaves_the_http_table_to_the_listener_and_never_prints_it() {
        assert!(load(FARM).unwrap().http.table().is_none());
        // The previous contract's table, and one that is wrong for every contract.
        for table in [
            "[http]\nenabled = true\nlisten = \"0.0.0.0:8080\"\nenabled_actions = []\n[http.auth]\ntype = \"none\"\ntoken = \"old-bearer-value\"\n",
            "[http]\nlisten = 7\nmax_sessions = \"many\"\n[http.callers.ci]\ntoken_hashes = [\"old-bearer-value\"]\n",
            "http = \"old-bearer-value\"\n",
        ] {
            let cfg = load(&format!("{table}{FARM}"))
                .unwrap_or_else(|error| panic!("{table}: {error:#}"));
            assert!(
                cfg.http
                    .table()
                    .is_some_and(|value| value.to_string().contains("old-bearer-value")),
                "{table}"
            );
            let shown = format!("{cfg:?}{}", toml::to_string(&cfg).unwrap());
            assert!(
                shown.contains("<redacted>") && !shown.contains("old-bearer-value"),
                "{shown}"
            );
        }
    }
}
