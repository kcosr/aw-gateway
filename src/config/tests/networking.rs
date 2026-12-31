use super::*;
use std::fs;

#[test]
fn networking_is_a_strict_target_boolean_on_both_backends() {
    for kind in ["container", "modal"] {
        for value in ["0", "1", "\"false\"", "\"{var.online}\"", "[]", "{}"] {
            for table in ["target_templates", "targets"] {
                let input = format!(
                    "schema_version = '1'\n[{table}.dev]\nkind = '{kind}'\nnetwork_enabled = {value}"
                );
                assert!(toml::from_str::<GatewayConfig>(&input).is_err(), "{input}");
            }
        }
    }
}

#[test]
fn network_policy_is_inherited_once_and_container_defaults_never_reach_modal() {
    let base = r#"
schema_version = "1"
target_defaults.network_enabled = true
[modal]
helper = "/opt/helper"
config_file = "/opt/modal.toml"
profile = "build"
app = "build"
environment = "test"
app_id = "ap-app"
[target_templates.base]
network_enabled = true
[target_templates.left]
use = ["base"]
network_enabled = false
[target_templates.right]
use = ["base"]
[targets.local]
image = "org/dev"
name = "local"
use = ["left", "right"]
[targets.default]
image = "org/dev"
name = "default"
[target_templates.vm]
kind = "modal"
mode = "ephemeral"
image = "im-test"
max_lifetime = "1h"
modal = {workdir="/work", idle_timeout="10m", exec_timeout="1m", max_sandboxes=1}
resources = { cpu=1, memory_mib=512 }
[target_templates.online]
kind = "modal"
use = ["vm"]
network_enabled = true
[target_templates.offline]
kind = "modal"
use = ["online"]
network_enabled = false
[target_templates.other]
kind = "modal"
use = ["online"]
[targets.cloud]
kind = "modal"
use = ["offline", "other"]
[targets.omitted]
kind = "modal"
use = ["vm"]
"#;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("base.toml");
    fs::write(&path, base).unwrap();
    let cfg = GatewayConfig::load(&path).unwrap();
    assert_eq!(
        cfg.effective_target("local").unwrap().network_enabled,
        Some(false)
    );
    assert_eq!(
        cfg.effective_target("default").unwrap().network_enabled,
        Some(true)
    );
    assert!(!cfg.modal_targets()["cloud"].network_enabled);
    assert!(!cfg.modal_targets()["omitted"].network_enabled);

    let path = dir.path().join("site.toml");
    fs::write(
        &path,
        r#"extends = "base.toml"
target_defaults.network_enabled = false
targets.local.network_enabled = true
targets.cloud.network_enabled = true
"#,
    )
    .unwrap();
    let cfg = GatewayConfig::load(&path).unwrap();
    assert_eq!(
        cfg.effective_target("local").unwrap().network_enabled,
        Some(true)
    );
    assert_eq!(
        cfg.effective_target("default").unwrap().network_enabled,
        Some(false)
    );
    assert!(cfg.modal_targets()["cloud"].network_enabled);
}

#[test]
fn offline_network_rejects_published_ssh_and_tcp_relays_but_keeps_sockets() {
    for mode in ["proxy_command", "direct", "listen"] {
        let input = format!(
            r#"schema_version = "1"
target_defaults.network_enabled = false
[targets.default]
image = "org/dev"
name = "dev"
local_ssh = {{backend="published_port", mode="{mode}"}}
"#
        );
        let cfg: GatewayConfig = toml::from_str(&input).unwrap();
        assert!(format!("{:#}", cfg.validate().unwrap_err()).contains("network_enabled"));
        if mode == "listen" {
            let cfg: GatewayConfig =
                toml::from_str(&input.replace("published_port", "socket")).unwrap();
            cfg.validate().unwrap();
        }
    }
    let unix = inherited_access_flow_relay("kind = \"disabled\"");
    let mut cfg = runtime_exec_with_inherited_agent(&unix);
    cfg.target_defaults.network_enabled = Some(false);
    cfg.validate().unwrap();
    let tls = unix.replace(
        r#"kind = "unix"
path = "/run/acl-proxy/transparent-http.sock""#,
        r#"kind = "tls_tcp"
address = "proxy.example.test:7443"
server_name = "proxy.example.test"
trust = "custom"
ca_certificate = "/etc/aw-gateway/roots.pem""#,
    );
    let mut cfg = runtime_exec_with_inherited_agent(&tls);
    cfg.target_defaults.network_enabled = Some(false);
    assert!(format!("{:#}", cfg.validate().unwrap_err()).contains("tls_tcp"));
    cfg.target_defaults.network_enabled = Some(true);
    cfg.validate().unwrap();
}

#[test]
fn networking_reserves_only_its_flags_and_understands_short_bundles() {
    use ContainerRuntimeType::*;
    for kind in [Podman, Docker, Colima, AppleContainer] {
        validate_container_resource_args(
            kind,
            &[
                "--network=none".into(),
                "-lio.aw-gateway.network-enabled=custom".into(),
            ],
        )
        .unwrap();
        let check = |args: &[&str], enabled| {
            validate_container_network_args(
                kind,
                &args.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                enabled,
            )
        };
        for enabled in [true, false] {
            for flag in [
                "--",
                "--net",
                "--network",
                "--pod",
                "--pod-id-file",
                "--label-file",
            ] {
                for args in [
                    vec![flag.to_owned(), "private".to_owned()],
                    vec![format!("{flag}=private")],
                ] {
                    let err = validate_container_network_args(kind, &args, enabled).unwrap_err();
                    assert!(!err.to_string().contains("private"));
                }
            }
            for flag in ["--label", "-l", "-itl"] {
                assert!(check(&[flag, "io.aw-gateway.network-enabled=false"], enabled).is_err());
                assert!(
                    check(&[&format!("{flag}=io.aw-gateway.network-enabled")], enabled).is_err()
                );
            }
            assert!(check(&["-lio.aw-gateway.network-enabled=true"], enabled).is_err());
            check(
                &[
                    "--cpus=2",
                    "-m2g",
                    "-m2P",
                    "-c100",
                    "-ePATH=/x",
                    "-v/opt/pip:/x",
                    "-lother=ok",
                    "--no-dns",
                ],
                enabled,
            )
            .unwrap();
        }
        for arg in [
            "-p",
            "-P",
            "-itP",
            "-dp80:80",
            "--publish",
            "--publish-all",
            "--network-alias",
            "--net-alias",
            "--ip",
            "--ip6",
            "--link",
            "--link-local-ip",
            "--mac-address",
            "--dns",
            "--dns-domain",
            "--dns-option",
            "--dns-opt",
            "--dns-search",
        ] {
            assert!(check(&[arg], false).is_err(), "{kind:?} {arg}");
            assert!(check(&[&format!("{arg}=x")], false).is_err());
            check(&[arg], true).unwrap();
        }
        check(&["-plocalhost:8080:80"], true).unwrap();
    }
}
