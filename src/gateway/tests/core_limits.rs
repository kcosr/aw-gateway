use super::*;
use crate::config::{CONTAINER_CORE_SERVICES_LABEL as LABEL, TargetContainerBootstrapConfig};

#[test]
fn core_limit_ssh_and_service_choices_reach_bootstrap_together() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = test_runtime(&dir, "podman".into(), |cfg| {
        enable_default_agent_services(cfg);
        let defaults = &mut cfg.target_defaults;
        defaults.container_bootstrap = Some(TargetContainerBootstrapConfig {
            enabled: Some(true),
            ..Default::default()
        });
        defaults.preserve_ssh_core_limit = Some(true);
        defaults.container_agent.as_mut().unwrap().services[0].preserve_core_limit = Some(true);
    });
    let spec = runtime.container_run_spec(None, None).unwrap();
    assert_eq!(
        &spec.command[..4],
        [
            "/opt/aw-gateway/bin/aw-container-bootstrap",
            "--preserve-core-for",
            "acl-proxy,container-sshd",
            "--config",
        ]
    );
    assert_eq!(
        spec.labels[LABEL],
        "c57da6a6aeb82cbe0a7cc75a8a6b2f1b7f015149104d7616311c22becb817de0"
    );
    std::fs::create_dir_all(&runtime.paths.container_state_dir).unwrap();
    for path in [
        runtime.write_container_agent_config().unwrap(),
        runtime.write_container_bootstrap_config().unwrap(),
    ] {
        let file = std::fs::read_to_string(path).unwrap();
        assert!(!file.contains("preserve_core"));
        assert!(!file.contains("preserve_ssh_core"));
    }
}

#[test]
fn core_limit_label_is_reserved_without_any_creation_policy() {
    let mut cfg: GatewayConfig = toml::from_str(DEFAULT_GATEWAY_CONFIG).unwrap();
    for prefix in ["--label ", "--label=", "-l ", "-l", "-l=", "-itl"] {
        let option = format!("{prefix}{LABEL}=private-value");
        cfg.target_defaults.runtime = Some(crate::config::TargetRuntimeConfigInput {
            extra_run_args: Some(option.split_whitespace().map(String::from).collect()),
        });
        let err = cfg.effective_target("default").unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains(LABEL), "{message}");
        assert!(!message.contains("private-value"));
    }
}

#[test]
fn core_limit_label_is_reserved_after_rendering() {
    let dir = tempfile::tempdir().unwrap();
    let mut runtime = test_runtime(&dir, "podman".into(), |cfg| {
        cfg.target_defaults.runtime = Some(crate::config::TargetRuntimeConfigInput {
            extra_run_args: Some(vec![
                "--ulimit".into(),
                "core=0:1073741824".into(),
                "--label-file".into(),
                "/labels".into(),
                format!("-eLABEL={LABEL}"),
                "--label=io.aw-gateway.{container_name}.v1=value".into(),
            ]),
        });
    });
    let args = runtime.render_extra_run_args().unwrap();
    assert_eq!(args[1], "core=0:1073741824");
    runtime.identity.container_name = "core-services".into();
    let err = runtime.render_extra_run_args().unwrap_err();
    assert!(err.to_string().contains(LABEL));
}
