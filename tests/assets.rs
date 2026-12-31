use assert_cmd::Command;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command as StdCommand;
use tempfile::tempdir;

#[path = "../src/test_support.rs"]
mod test_support;

fn asset(name: &str) -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("assets")
        .join(name)
        .display()
        .to_string()
}

fn example_asset(runtime: &str, name: &str) -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("examples")
        .join(runtime)
        .join(name)
        .display()
        .to_string()
}

fn validate_cross_host_agent_carrier(smoke: &str) -> Result<(), String> {
    for required in [
        "--agent-image <image>",
        "--agent-image) WORKLOAD_AGENT_IMAGE=$2",
        "workload agent image must use an immutable sha256 digest",
        "[[ $WORKLOAD_AGENT_IMAGE_ID =~ ^sha256:[0-9a-f]{64}$ ]]",
        "docker run -d --pull=never --name \"$AGENT_CONTAINER\"",
        "--network \"container:$WORKLOAD_CONTAINER\"",
        "src=$AGENT_BIN,dst=/opt/aw-gateway/bin/aw-container-agent,readonly",
        "src=$fifo,dst=/run/aw-gateway/identity-token.fifo",
        "\"$WORKLOAD_AGENT_IMAGE\" bash /usr/local/bin/agent-carrier",
        "[[ $executed_agent_image_id == \"$WORKLOAD_AGENT_IMAGE_ID\" ]]",
        "agent-carrier-inspect.json",
        "--config /etc/aw-gateway/container-agent.toml --log-level debug run",
        "docker rm -f \"$agent_container\"",
        "agent carrier container remained after teardown",
        "workload container remained after teardown",
        "$2 == \"0100007F:0C38\" && $4 == \"0A\" { http = 1 }",
        "$2 == \"0100007F:0C39\" && $4 == \"0A\" { https = 1 }",
        "END { exit !(http && https) }",
        "/proc/net/tcp",
        "docker network create \"$NETWORK\"",
        "NETWORK_GATEWAY=$(docker network inspect \"$NETWORK\"",
        "docker network rm \"$NETWORK\"",
        "local workload network remained after teardown",
        "workload-agent-image=$WORKLOAD_AGENT_IMAGE",
        "workload-agent-image-id=$WORKLOAD_AGENT_IMAGE_ID",
        "local-topology-cleanup=passed",
        "docker cp \"$AGENT_CONTAINER:$log\" -",
        "capture-ready)",
        "capture-ready)\n        (($# == 0)) || exit 2\n        load_state",
        "\"$REMOTE_DIR/bundle/remote-control.sh\" capture-start &",
        "CAPTURE_CONTROLLER_PID=$!",
        "wait_capture_controller",
        "timeout --foreground --signal=TERM --kill-after=2s \"$limit\"",
        "ssh_bounded 15s rm -rf -- \"$REMOTE_DIR\"",
        "remote_control_bounded 5s capture-counts",
        "remote_control_bounded 15s capture-stop",
        "remote_control_bounded 60s stop",
        "for signal in none TERM KILL; do",
        "if wait \"$CAPTURE_CONTROLLER_PID\"; then",
        "if ((status != 0)); then",
        "attached packet-capture controller did not stop cleanly",
        "attached packet-capture controller survived bounded KILL teardown",
        "attached packet-capture controller exited unsuccessfully",
        "host $3",
        "\"/sys/class/net/$route_interface/bridge\"",
        "\"/sys/class/net/$route_interface/brif/\"*",
        "\"/sys/class/net/$member/device\"",
        "remote route bridge must have one physical member or --remote-interface must be specified",
        "-v sources=\"$SOURCE_ADDRESSES\"",
        "http=$(awk -v sources=\"$SOURCE_ADDRESSES\"",
        "--remote-source-addresses <IPv4[,IPv4...]>",
        "--remote-source-addresses) REMOTE_SOURCE_ADDRESSES_CSV=$2",
        "[[ $part == 0 || $part != 0* ]] || return 1",
        "Get-NetIPAddress -AddressFamily IPv4",
        "LOCAL_SOURCE_ADDRESSES[$local_source_address]=1",
        "remote-source-addresses must belong to the initiating host",
        "remote source allow-set spans multiple route interfaces",
        "remote-allowed-source-addresses=$REMOTE_SOURCE_ADDRESSES_CSV",
        "for source in \"${sources[@]}\"; do",
        "target=\"$PUBLIC_ADDRESS.$HTTP_PORT\"",
        "target=\"$PUBLIC_ADDRESS.$HTTPS_PORT\"",
        "remote packet capture did not become ready",
        "tcpdump: listening on $CAPTURE_INTERFACE,",
        "$(stat -c %s \"$STATE/outer.pcap\") >= 24",
        "exec tcpdump --immediate-mode -i \"$2\" -nn -U",
        "\"dst host $3 and (dst port $4 or dst port $5)\"",
        "' sh \"$STATE/tcpdump.pid\" \"$CAPTURE_INTERFACE\" \"$PUBLIC_ADDRESS\"",
        "capture-counts)",
        "[[ ! -f $STATE/outer.pcap ]] || capture_counts || true",
        "awk -v tag=\"$TAG.\" 'index($0, tag)'",
        "    rejection-count)\n        (($# == 0)) || exit 2",
        "    verify-rejection-and-restart)\n        (($# == 0)) || exit 2",
        "remote_control_bounded 30s verify-rejection-and-restart",
        "docker stop --time 5 \"$PROXY_CONTAINER\"",
        "for path in root.iterdir()",
        "observed=$(rejection_count)",
        "[[ $observed == 1 ]]",
        "docker start \"$PROXY_CONTAINER\"",
        "TLS/TCP Access Flow preface or bearer was rejected",
        "INVALID_REJECTIONS_BEFORE=$(remote_control_bounded 10s rejection-count)",
        "grep -qx rejected-and-ready",
        "fail \"invalid bearer did not reach Access Flow authentication\"",
        "remote packet capture did not drain the five expected outer connections",
        "remote-capture-interface=$REMOTE_INTERFACE",
        "report_diagnostics()",
        "require_empty_diagnostics()",
        "tar -m -C \"$REMOTE_DIR/bundle\" -xf -",
        "tar -m -C \"$TMP_DIR/remote-state\" -xf -",
        "require_empty_diagnostics \\\n    \"remote evidence export\"",
    ] {
        if !smoke.contains(required) {
            return Err(format!("missing carrier contract {required:?}"));
        }
    }
    let capture_ready = smoke
        .split_once("    capture-ready)")
        .and_then(|(_, suffix)| suffix.split_once("\n        ;;\n"))
        .map(|(body, _)| body)
        .ok_or_else(|| "missing packet-capture readiness action".to_owned())?;
    for required in [
        "load_state",
        "tcpdump: listening on $CAPTURE_INTERFACE,",
        "$(stat -c %s \"$STATE/outer.pcap\") >= 24",
    ] {
        if !capture_ready.contains(required) {
            return Err(format!(
                "missing packet-capture readiness contract {required:?}"
            ));
        }
    }
    if smoke.contains("REMOTE_SOURCE_ADDRESSES_CSV=$SSH_SOURCE") {
        return Err("SSH source was reused as the workload firewall source".to_owned());
    }
    let source_parse = smoke
        .find("IFS=, read -r -a REMOTE_SOURCE_ADDRESSES")
        .ok_or_else(|| "missing bounded source allow-set parsing".to_owned())?;
    let remote_start = smoke
        .find("REMOTE_STARTED=1")
        .ok_or_else(|| "missing remote topology start".to_owned())?;
    if source_parse >= remote_start {
        return Err("source allow-set was not validated before firewall publication".to_owned());
    }
    let capture_wait = smoke
        .split_once("wait_capture_controller() {")
        .and_then(|(_, suffix)| suffix.split_once("\n}\n\nstop_remote() {"))
        .map(|(body, _)| body)
        .ok_or_else(|| "missing bounded capture-controller wait".to_owned())?;
    for required in [
        "for signal in none TERM KILL; do",
        "if wait \"$CAPTURE_CONTROLLER_PID\"; then",
        "if ((status != 0)); then",
        "attached packet-capture controller survived bounded KILL teardown",
        "attached packet-capture controller exited unsuccessfully",
    ] {
        if !capture_wait.contains(required) {
            return Err(format!(
                "missing capture-controller lifecycle contract {required:?}"
            ));
        }
    }
    let start = smoke
        .split_once("start_workload() {")
        .and_then(|(_, suffix)| suffix.split_once("\n}\n\nstop_workload() {"))
        .map(|(body, _)| body)
        .ok_or_else(|| "missing start_workload body".to_owned())?;
    let carrier_launch = start
        .split_once("docker run -d --pull=never --name \"$AGENT_CONTAINER\"")
        .and_then(|(_, suffix)| suffix.split_once("\n    local executed_agent_image_id"))
        .map(|(body, _)| body)
        .ok_or_else(|| "missing bounded agent carrier launch".to_owned())?;
    if carrier_launch.contains("AW_IDENTITY_TOKEN=")
        || carrier_launch.contains("--env")
        || carrier_launch.contains(" -e ")
    {
        return Err("agent bearer was placed in container launch metadata".to_owned());
    }
    if start.contains("/dev/tcp/127.0.0.1/3128") || start.contains("/dev/tcp/127.0.0.1/3129") {
        return Err("relay readiness opens application flows".to_owned());
    }
    if start.find("test -f /tmp/firewall.ready")
        >= start.find("docker run -d --pull=never --name \"$AGENT_CONTAINER\"")
    {
        return Err("agent carrier starts before the workload firewall is ready".to_owned());
    }
    let stop = smoke
        .split_once("stop_workload() {")
        .and_then(|(_, suffix)| suffix.split_once("\n}\n\ncapture_local_evidence() {"))
        .map(|(body, _)| body)
        .ok_or_else(|| "missing stop_workload body".to_owned())?;
    if stop.find("docker rm -f \"$agent_container\"")
        >= stop.find("docker rm -f \"$WORKLOAD_CONTAINER\"")
    {
        return Err("network namespace owner is removed before the agent carrier".to_owned());
    }
    let completion = smoke
        .rsplit_once("\nstop_workload\n")
        .map(|(_, suffix)| suffix)
        .ok_or_else(|| "missing final local topology teardown".to_owned())?;
    let network_remove = completion
        .find("docker network rm \"$NETWORK\"")
        .ok_or_else(|| "missing final network removal".to_owned())?;
    let network_verify = completion
        .find("docker network inspect \"$NETWORK\"")
        .ok_or_else(|| "missing final network removal verification".to_owned())?;
    let transcript = completion
        .find("'local-topology-cleanup=passed'")
        .ok_or_else(|| "missing local topology cleanup transcript".to_owned())?;
    if !(network_remove < network_verify && network_verify < transcript) {
        return Err("cleanup transcript precedes verified network removal".to_owned());
    }
    Ok(())
}

fn start_container_sshd_scripts() -> Vec<(&'static str, String)> {
    let mut scripts = vec![("assets", asset("start-container-sshd"))];
    scripts.extend(
        ["apple-container", "colima", "docker", "podman"]
            .into_iter()
            .map(|runtime| (runtime, example_asset(runtime, "start-container-sshd"))),
    );
    scripts
}

#[test]
fn asset_scripts_are_shell_syntax_valid() {
    for script in [
        "aw-access-flow-firewall",
        "aw-iptables",
        "aw-transparent-uds-firewall",
        "copy-skel",
        "copy-workspace-template",
        "ensure-storage-conf",
        "start-container-sshd",
    ] {
        Command::new("bash")
            .args(["-n", &asset(script)])
            .assert()
            .success();
    }

    for runtime in ["apple-container", "colima", "docker", "podman"] {
        Command::new("bash")
            .args(["-n", &example_asset(runtime, "start-container-sshd")])
            .assert()
            .success();
    }

    for script in [
        "run-apple-container-smoke.sh",
        "run-host-socket-exposure-smoke.sh",
        "run-tls-access-flow-cross-host-smoke.sh",
        "run-tls-access-flow-stack-smoke.sh",
        "run-transparent-firewall-smoke.sh",
        "run-transparent-uds-stack-smoke.sh",
    ] {
        Command::new("bash")
            .args([
                "-n",
                &Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("smoke/scripts")
                    .join(script)
                    .display()
                    .to_string(),
            ])
            .assert()
            .success();
    }
}

#[test]
fn host_socket_exposure_smoke_drives_the_gateway_lifecycle() {
    let script = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("smoke/scripts/run-host-socket-exposure-smoke.sh"),
    )
    .unwrap();

    for required in [
        "gateway up socket-smoke --json",
        "io.aw-gateway.host-socket-exposures.v1",
        "host_socket_exposures.echo",
        "container_path = \"/run/acl-proxy/echo.sock\"",
        "gateway run socket-smoke -- python3",
        "remove socket-smoke",
        "pinned-inode-rebind-fail-closed=passed",
        "gateway-remove=passed",
        "workload-recreate-recovery=passed",
        "second-uds-exchange=passed",
    ] {
        assert!(script.contains(required), "missing {required:?}");
    }
    for forbidden in ["docker run", "--mount", "PROXY Protocol", "AWID"] {
        assert!(!script.contains(forbidden), "forbidden {forbidden:?}");
    }
    assert_eq!(script.matches("gateway remove socket-smoke").count(), 2);
    assert!(!script.contains("gateway remove socket-smoke || true"));
}

#[test]
fn example_start_container_sshd_scripts_match_canonical_asset() {
    let canonical = std::fs::read_to_string(asset("start-container-sshd")).unwrap();
    for runtime in ["apple-container", "colima", "docker", "podman"] {
        let example =
            std::fs::read_to_string(example_asset(runtime, "start-container-sshd")).unwrap();
        assert_eq!(example, canonical, "{runtime}");
    }
}

#[test]
fn ensure_storage_conf_writes_shared_store_fallback() {
    let dir = tempdir().unwrap();
    let home = dir.path().join("home");
    let shared_store = dir.path().join("shared-store");

    Command::new(asset("ensure-storage-conf"))
        .env("HOME", &home)
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("AW_STORAGE_CONF")
        .env_remove("AW_STORAGE_CONF_TEMPLATE")
        .env_remove("AW_SHARED_IMAGE_STORE")
        .args(["--shared-store", shared_store.to_str().unwrap()])
        .assert()
        .success();

    let storage_conf = home.join(".config/containers/storage.conf");
    let contents = std::fs::read_to_string(&storage_conf).unwrap();
    assert!(contents.contains(&format!(
        "additionalimagestores = [\"{}\"]",
        shared_store.display()
    )));
    assert_eq!(
        std::fs::metadata(storage_conf)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
}

#[test]
fn copy_skel_recursively_copies_missing_files_without_overwrite() {
    let dir = tempdir().unwrap();
    let aw_home = dir.path().join("aw");
    let skel = aw_home.join("skel");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(skel.join(".config/containers")).unwrap();
    std::fs::create_dir_all(skel.join(".config/opencode")).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(skel.join(".bashrc"), "new\n").unwrap();
    std::fs::write(skel.join(".config/containers/storage.conf"), "conf\n").unwrap();
    std::fs::write(
        skel.join(".config/opencode/opencode.jsonc"),
        "{ \"provider\": {} }\n",
    )
    .unwrap();
    std::fs::write(workspace.join(".bashrc"), "old\n").unwrap();

    Command::new(asset("copy-skel"))
        .args([
            "--skel-dir",
            skel.to_str().unwrap(),
            "--workspace",
            workspace.to_str().unwrap(),
        ])
        .assert()
        .success();

    assert_eq!(
        std::fs::read_to_string(workspace.join(".bashrc")).unwrap(),
        "old\n"
    );
    assert_eq!(
        std::fs::read_to_string(workspace.join(".config/containers/storage.conf")).unwrap(),
        "conf\n"
    );
    assert_eq!(
        std::fs::read_to_string(workspace.join(".config/opencode/opencode.jsonc")).unwrap(),
        "{ \"provider\": {} }\n"
    );
}

#[test]
fn aw_iptables_usage_mentions_check_action() {
    let output = StdCommand::new(asset("aw-iptables")).output().unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("{add|check|status}"));
}

#[test]
fn transparent_uds_firewall_is_fail_closed_and_has_no_proxy_uid_bypass() {
    let script = std::fs::read_to_string(asset("aw-transparent-uds-firewall")).unwrap();

    for required in [
        "iptables-restore --test --noflush",
        "ip6tables-restore --test --noflush",
        "AWUDS_FAIL4",
        "AWUDS_FAIL6",
        "HTTP_DESTINATION_PORTS=80",
        "HTTPS_DESTINATION_PORTS=443",
        "-p udp --dport 443 -j DROP",
        "-j DROP",
        "READY_FILE=\"$STATE_FILE.ready\"",
    ] {
        assert!(script.contains(required), "missing {required:?}");
    }
    for forbidden in ["--uid-owner", "PROXY_UID", "--publish-socket"] {
        assert!(!script.contains(forbidden), "forbidden {forbidden:?}");
    }
}

#[test]
fn stack_smokes_verify_both_runtime_pins_before_starting_workloads() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("smoke/scripts");
    for script in [
        "run-transparent-uds-stack-smoke.sh",
        "run-tls-access-flow-stack-smoke.sh",
        "run-tls-access-flow-cross-host-smoke.sh",
    ] {
        let smoke = std::fs::read_to_string(root.join(script)).unwrap();
        let gate = smoke.find("verify-stack-sources.py").unwrap();
        let docker = smoke.find("docker info").unwrap();
        assert!(gate < docker, "{script} must verify source before Docker");
        for required in [
            r#"--gateway "$AW_REPO" "$EXPECTED_AW_SHA""#,
            r#"--proxy "$ACL_REPO" "$EXPECTED_ACL_SHA""#,
            r#"--runtime "$ACCESS_RUNTIME_REPO" "$EXPECTED_ACCESS_RUNTIME_SHA""#,
            r#") || fail "source verification failed""#,
        ] {
            assert!(
                smoke[gate..docker].contains(required),
                "{script} requires {required}"
            );
        }
        assert!(smoke.contains("agent-protocols-repository-sha=$AGENT_PROTOCOLS_SHA"));
    }
}

#[test]
fn transparent_uds_stack_smoke_structural_contract_is_explicit() {
    let script = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("smoke/scripts/run-transparent-uds-stack-smoke.sh"),
    )
    .unwrap();

    for required in [
        "src=$HTTP_SOCKET,dst=/run/acl-proxy/transparent-http.sock",
        "src=$HTTPS_SOCKET,dst=/run/acl-proxy/transparent-https.sock",
        "src=$TMP_DIR/config/mitm-ca-cert.pem,dst=/etc/acl-proxy/mitm-ca-cert.pem",
        "--privileged --network",
        "--ulimit nofile=4096:4096",
        "--user 65534:65534",
        "--expected-acl-sha",
        "--expected-access-runtime-sha",
        "--expected-aw-sha",
        "--relay-consumer",
        "--acl-proxy-bin",
        "--agent-bin",
        "--relay-bin",
        "require_absolute_file",
        "canonical_private_temp_base",
        "AW_UDS_STACK_SMOKE_TEMP_BASE",
        "smoke temporary base is group/other writable",
        "printf '%s' \"$IDENTITY_TOKEN\" >\"$IDENTITY_TOKEN_FILE\"",
        "printf '%s' \"$NEXT_IDENTITY_TOKEN\" >\"$IDENTITY_TOKEN_FILE.next\"",
        "assert_workload_launcher_bearer_removed",
        "[listeners.transparent_http.endpoint]",
        "kind = \"access_flow\"",
        "admission_timeout = \"2s\"",
        "[listeners.transparent_http.endpoint.transport]",
        "allowed_destination_ports = [80]",
        "allowed_destination_ports = [443]",
        "%{num_connects}",
        "access-path=iptables-redirect-so-original-dst-awaf-unix",
        "https-mitm=passed",
        "proxy-loss-fail-closed=passed",
        "incremental-streaming=passed",
        "active-stream-proxy-loss=passed",
        "identity-authentication=passed",
        "token-rotation-resolver-reload=passed",
        "observable-secret-scan=passed",
        "could not capture required workload output",
        "docker stop --time 15",
        "stop_acl_proxy\ncapture_workload_observations final-workload\nscan_observable_secrets",
        "workload-isolation=passed",
        "linux-socket-realization=pinned_inode",
        "pinned-inode-rebind=passed",
        "workload-recreate-recovery=passed",
    ] {
        assert!(script.contains(required), "missing {required:?}");
    }
    for forbidden in [
        "src=$TMP_DIR/socket-runtime,dst=/run/acl-proxy",
        "src=$ACL_CONFIG",
        "src=$TMP_DIR/config,dst=",
        "Re-using existing connection",
        "\nproxy_header_timeout =",
        "endpoint.mode = \"0606\"",
    ] {
        assert!(!script.contains(forbidden), "forbidden {forbidden:?}");
    }
    assert_eq!(script.matches("apt-get install").count(), 1);

    let readme =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("smoke/README.md"))
            .unwrap();
    assert!(readme.contains("Transparent UDS Privileged Gate"));
    assert!(readme.contains("Linux-only privileged"));
    assert!(readme.contains("structural contract and shell syntax"));
    assert!(readme.contains("privileged gate."));
}

#[test]
fn apple_host_proxy_profile_reuses_bootstrap_and_service_dependencies() {
    let profile =
        std::fs::read_to_string(example_asset("apple-container", "gateway-host-proxy.toml"))
            .unwrap();

    assert!(profile.contains("name = \"install-transparent-firewall\""));
    assert!(profile.contains("\n  \"repair\","));
    assert!(!profile.contains("acl-relay"));
    assert!(!profile.contains("startup_phase"));
    assert!(profile.contains(
        "[target_defaults.host_socket_exposures.transparent_http]\n\
         host_path = \"/Users/example/Library/Application Support/AW Gateway/runtime/transparent-http.sock\"\n\
         container_path = \"/run/acl-proxy/transparent-http.sock\"\n\
         selinux_relabel = \"none\""
    ));
    assert!(profile.contains(
        "[target_defaults.host_socket_exposures.transparent_https]\n\
         host_path = \"/Users/example/Library/Application Support/AW Gateway/runtime/transparent-https.sock\"\n\
         container_path = \"/run/acl-proxy/transparent-https.sock\"\n\
         selinux_relabel = \"none\""
    ));
    assert!(
        profile.contains(
            "NODE_EXTRA_CA_CERTS = \"/usr/local/share/ca-certificates/acl-proxy-ca.crt\""
        )
    );
    assert!(profile.contains("[target_defaults.container_agent.access_flow_relay]"));
    assert!(profile.contains("start_after_services = [\"transparent-firewall\"]"));
    assert!(profile.contains("kind = \"bearer_environment\""));
    assert!(profile.contains("variable = \"AW_IDENTITY_TOKEN\""));
    assert!(profile.contains("kind = \"unix\""));
    assert!(profile.contains("allowed_destination_ports = [80]"));
    assert!(profile.contains("allowed_destination_ports = [443]"));
    assert!(profile.contains("name = \"transparent-firewall\"\nrequired = true\nuser = \"root\""));
    assert!(profile.contains("type = \"process\""));
    assert!(profile.contains("depends_on = [\"@access-flow-relay\"]"));
    assert!(!profile.contains("transparent-relay"));
    assert!(!profile.contains("transparent-uds-relay.json"));
    assert!(!profile.contains("acl-proxy-transparent-uds-relay"));
    assert!(!profile.contains("/opt/acl-proxy/bin/acl-proxy"));
    assert!(!profile.contains("mitm-ca.key"));
}

#[test]
fn transparent_stack_smoke_covers_both_access_flow_relay_consumers() {
    let smoke = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("smoke/scripts/run-transparent-uds-stack-smoke.sh"),
    )
    .unwrap();
    assert!(smoke.contains("[container_agent.access_flow_relay]"));
    assert!(smoke.contains("/opt/aw-gateway/bin/aw-container-agent"));
    assert!(smoke.contains("/etc/aw-gateway/container-agent.toml"));
    assert!(smoke.contains("standalone-relay"));
    assert!(smoke.contains("integrated-agent"));
    assert!(smoke.contains("/opt/acl-proxy/bin/acl-proxy-access-flow-relay"));
    assert!(smoke.contains("/etc/acl-proxy/access-flow-relay.json"));
    assert!(smoke.contains("kind = \"bearer_environment\""));
    assert!(smoke.contains("variable = \"AW_IDENTITY_TOKEN\""));
    assert!(smoke.contains("mode = \"required\""));
    assert!(smoke.contains("identity_states = [\"authenticated\"]"));
    assert!(smoke.contains("token-rotation-resolver-reload=passed"));
    assert!(smoke.contains("kind = \"unix\""));
    assert!(!smoke.contains("acl-proxy-transparent-uds-relay"));
    assert!(!smoke.contains("transparent-uds-relay.json"));
    assert!(!smoke.contains("setpriv --reuid"));
    let max_connections = 1024_u64;
    let route_count = 2_u64;
    const NO_BRIDGE_AGENT_RESERVE: u64 = 273 + 3;
    let required_descriptors = NO_BRIDGE_AGENT_RESERVE + 2 * route_count + 2 * max_connections;
    let smoke_nofile = smoke
        .lines()
        .find_map(|line| line.split_once("nofile=").map(|(_, value)| value))
        .and_then(|value| value.split(':').next())
        .unwrap()
        .parse::<u64>()
        .unwrap();
    assert!(
        smoke_nofile >= required_descriptors,
        "Docker smoke nofile limit does not satisfy the shipped relay projection"
    );
}

fn validate_tls_access_flow_smoke(script: &str) -> Result<(), &'static str> {
    for required in [
        "Usage: run-tls-access-flow-stack-smoke.sh",
        "schema_version = 4",
        "kind = \"tls_tcp\"",
        "server_name = \"proxy.access-flow.test\"",
        "trust = \"custom\"",
        "[container_agent.access_flow_relay]",
        "/opt/aw-gateway/bin/aw-container-agent",
        "invalid bearer reached the authorization provider",
        "delegate-allow-pass-deny=passed",
        "private-inbound-field=passed",
        "provider-client-sentinel=0.0.0.0",
        "capture-client-sentinel=0.0.0.0:0",
        "policy-log-client-sentinel=0.0.0.0",
        "one-outer-connection-per-workload-flow=passed",
        "websocket-upgrade-frame=passed",
        "half-close=passed",
        "low-concurrency-cancellation=passed",
        ") >\"$MEASUREMENT_CONTROL_DIR/process-request.tsv\"",
        "(umask 0077; : >\"$MEASUREMENT_CONTROL_DIR/process-request-ready\")",
        "wait_for_measurement_file \"$MEASUREMENT_CONTROL_DIR/pids-bound\"",
        "cat /tmp/measurement-clients.failure",
        "client=%s exit=%s",
        "wait_for_measurement_response_heads",
        "/tmp/measurement-clients.response-heads-ready",
        "write_measurement_phase 3 draining 0 0 0",
        "touch \"$MEASUREMENT_CONTROL_DIR/draining-ready\"",
        "wait_for_measurement_file \"$MEASUREMENT_CONTROL_DIR/drain-stable\"",
        "write_measurement_phase 4 drained 0 0 0",
        "--dump-header \"/tmp/measurement-client-http-$index.headers\"",
        "--dump-header \"/tmp/measurement-client-https-$index.headers\"",
        "cleanup_clients()",
        "trap 'exit 143' TERM",
        "class FixtureThreadingHttpServer(http.server.ThreadingHTTPServer):",
        "request_queue_size = 256",
        "measurement_hold_response_bytes = 16 * 1024 * 1024",
        "str(measurement_hold_response_bytes)",
        "class Server(socketserver.ThreadingTCPServer):",
        "max_request_wire_bytes = 1048576",
        "max_request_decoded_bytes = 1048576",
        "max_response_wire_bytes = 16777216",
        "max_response_decoded_bytes = 16777216",
        "--gateway-projection-probe <absolute-regular-file>",
        "gateway_projected_bytes\t$GATEWAY_PROJECTED_BYTES",
        "gateway_projected_descriptors\t$GATEWAY_PROJECTED_DESCRIPTORS",
        "gateway_minimum_active_bytes_per_flow\t$GATEWAY_MINIMUM_ACTIVE_BYTES_PER_FLOW",
        "composed_minimum_active_bytes_per_flow\t$COMPOSED_MINIMUM_ACTIVE_BYTES_PER_FLOW",
        "PROXY_MINIMUM_ACTIVE_BYTES_PER_FLOW\n            + GATEWAY_MINIMUM_ACTIVE_BYTES_PER_FLOW",
        "$((active * COMPOSED_MINIMUM_ACTIVE_BYTES_PER_FLOW))",
        "nc -N -w 1 -U /run/aw-gateway/agent.sock",
        "test ! -e /run/acl-proxy/transparent-http.sock",
        "tls-access-flow-stack-smoke=passed",
    ] {
        if !script.contains(required) {
            return Err(required);
        }
    }
    for forbidden in [
        "--relay-bin",
        "--relay-consumer",
        "--access-flow-transport",
        "kind = \"unix\"",
        "schema_version = 3",
        "acl-proxy-access-flow-relay --config",
        "token-rotation-resolver-reload=passed",
        "proxy-loss-fail-closed=passed",
        "pinned-inode-rebind=passed",
        "max_inflight_wire_body_bytes_per_quota_key",
        "gateway_minimum_active_bytes_per_flow\t147456",
        "composed_minimum_active_bytes_per_flow\t327680",
    ] {
        if script.contains(forbidden) {
            return Err(forbidden);
        }
    }
    if script
        .matches("class FixtureThreadingHttpServer(http.server.ThreadingHTTPServer):")
        .count()
        != 2
    {
        return Err("class FixtureThreadingHttpServer(http.server.ThreadingHTTPServer):");
    }
    if script.matches("request_queue_size = 256").count() != 3 {
        return Err("request_queue_size = 256");
    }
    if script.matches("FixtureThreadingHttpServer((").count() != 4 {
        return Err("FixtureThreadingHttpServer((");
    }
    if script
        .matches("wait_for_measurement_response_heads")
        .count()
        != 2
    {
        return Err("wait_for_measurement_response_heads");
    }
    if script
        .matches("/tmp/measurement-clients.response-heads-ready")
        .count()
        != 2
    {
        return Err("/tmp/measurement-clients.response-heads-ready");
    }
    if script.matches("trap 'exit 143' TERM").count() != 2 {
        return Err("trap 'exit 143' TERM");
    }
    Ok(())
}

fn validate_resource_process_binder(script: &str) -> Result<(), &'static str> {
    for required in [
        "def find_agent_host_pid(",
        "def belongs_to_container(",
        "os.path.samefile(proc_exe, expected_exe)",
        "start_before != start_after",
        "os.O_DIRECTORY | os.O_NOFOLLOW",
        "os.O_EXCL | os.O_NOFOLLOW",
        "dir_fd=directory_fd",
        "os.fchown(descriptor, output_uid, output_gid)",
        "os.fchmod(descriptor, 0o600)",
        "args.output_uid != int(sudo_uid)",
        "args.output_gid != int(sudo_gid)",
    ] {
        if !script.contains(required) {
            return Err(required);
        }
    }
    if script.matches("dir_fd=directory_fd").count() != 3 {
        return Err("dir_fd=directory_fd");
    }
    Ok(())
}

#[test]
fn tls_access_flow_stack_smoke_is_integrated_non_vacuous_and_mutation_guarded() {
    let smoke = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("smoke/scripts/run-tls-access-flow-stack-smoke.sh"),
    )
    .unwrap();
    validate_tls_access_flow_smoke(&smoke).unwrap();
    assert_eq!(smoke.matches("/dev/tcp/").count(), 5);
    for (offset, _) in smoke.match_indices("/dev/tcp/") {
        let probe = &smoke[offset..smoke.len().min(offset + 180)];
        assert!(
            probe.contains(">/dev/null 2>&1"),
            "readiness probe can leak expected connection diagnostics: {probe:?}"
        );
    }

    for marker in [
        "invalid bearer reached the authorization provider",
        "delegate-allow-pass-deny=passed",
        "private-inbound-field=passed",
        "provider-client-sentinel=0.0.0.0",
        "capture-client-sentinel=0.0.0.0:0",
        "policy-log-client-sentinel=0.0.0.0",
        "one-outer-connection-per-workload-flow=passed",
        "websocket-upgrade-frame=passed",
        "half-close=passed",
        "low-concurrency-cancellation=passed",
        ") >\"$MEASUREMENT_CONTROL_DIR/process-request.tsv\"",
        "(umask 0077; : >\"$MEASUREMENT_CONTROL_DIR/process-request-ready\")",
        "wait_for_measurement_file \"$MEASUREMENT_CONTROL_DIR/pids-bound\"",
        "cat /tmp/measurement-clients.failure",
        "client=%s exit=%s",
        "wait_for_measurement_response_heads",
        "/tmp/measurement-clients.response-heads-ready",
        "write_measurement_phase 3 draining 0 0 0",
        "touch \"$MEASUREMENT_CONTROL_DIR/draining-ready\"",
        "wait_for_measurement_file \"$MEASUREMENT_CONTROL_DIR/drain-stable\"",
        "write_measurement_phase 4 drained 0 0 0",
        "--dump-header \"/tmp/measurement-client-http-$index.headers\"",
        "--dump-header \"/tmp/measurement-client-https-$index.headers\"",
        "cleanup_clients()",
        "trap 'exit 143' TERM",
        "class FixtureThreadingHttpServer(http.server.ThreadingHTTPServer):",
        "request_queue_size = 256",
        "FixtureThreadingHttpServer((",
        "measurement_hold_response_bytes = 16 * 1024 * 1024",
        "str(measurement_hold_response_bytes)",
        "class Server(socketserver.ThreadingTCPServer):",
        "max_request_wire_bytes = 1048576",
        "max_request_decoded_bytes = 1048576",
        "max_response_wire_bytes = 16777216",
        "max_response_decoded_bytes = 16777216",
        "--gateway-projection-probe <absolute-regular-file>",
        "gateway_projected_bytes\t$GATEWAY_PROJECTED_BYTES",
        "gateway_projected_descriptors\t$GATEWAY_PROJECTED_DESCRIPTORS",
        "gateway_minimum_active_bytes_per_flow\t$GATEWAY_MINIMUM_ACTIVE_BYTES_PER_FLOW",
        "composed_minimum_active_bytes_per_flow\t$COMPOSED_MINIMUM_ACTIVE_BYTES_PER_FLOW",
        "PROXY_MINIMUM_ACTIVE_BYTES_PER_FLOW\n            + GATEWAY_MINIMUM_ACTIVE_BYTES_PER_FLOW",
        "$((active * COMPOSED_MINIMUM_ACTIVE_BYTES_PER_FLOW))",
        "nc -N -w 1 -U /run/aw-gateway/agent.sock",
        "tls-access-flow-stack-smoke=passed",
    ] {
        let mutated = smoke.replacen(marker, "removed-by-mutation", 1);
        assert!(
            validate_tls_access_flow_smoke(&mutated).is_err(),
            "removing {marker:?} did not invalidate the smoke contract"
        );
    }
}

#[test]
fn tls_access_flow_resource_process_binder_is_identity_and_mutation_guarded() {
    let binder = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("smoke/scripts/bind-access-flow-resource-processes.py"),
    )
    .unwrap();
    validate_resource_process_binder(&binder).unwrap();
    for marker in [
        "def find_agent_host_pid(",
        "def belongs_to_container(",
        "os.path.samefile(proc_exe, expected_exe)",
        "start_before != start_after",
        "os.O_DIRECTORY | os.O_NOFOLLOW",
        "os.O_EXCL | os.O_NOFOLLOW",
        "dir_fd=directory_fd",
        "os.fchown(descriptor, output_uid, output_gid)",
        "os.fchmod(descriptor, 0o600)",
        "args.output_uid != int(sudo_uid)",
        "args.output_gid != int(sudo_gid)",
    ] {
        let mutated = binder.replacen(marker, "removed-by-mutation", 1);
        assert!(
            validate_resource_process_binder(&mutated).is_err(),
            "removing {marker:?} did not invalidate the process-binder contract"
        );
    }
}

#[test]
fn tls_access_flow_cross_host_smoke_preserves_diagnostics_and_is_awk_portable() {
    let smoke = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("smoke/scripts/run-tls-access-flow-cross-host-smoke.sh"),
    )
    .unwrap();
    validate_cross_host_agent_carrier(&smoke).unwrap();
    for marker in [
        "--agent-image) WORKLOAD_AGENT_IMAGE=$2",
        "--network \"container:$WORKLOAD_CONTAINER\"",
        "[[ $executed_agent_image_id == \"$WORKLOAD_AGENT_IMAGE_ID\" ]]",
        "docker rm -f \"$agent_container\"",
        "fail \"local workload network remained after teardown\"",
        "workload-agent-image-id=$WORKLOAD_AGENT_IMAGE_ID",
        "local-topology-cleanup=passed",
        "$2 == \"0100007F:0C38\" && $4 == \"0A\" { http = 1 }",
        "$2 == \"0100007F:0C39\" && $4 == \"0A\" { https = 1 }",
        "END { exit !(http && https) }",
        "/proc/net/tcp",
        "NETWORK_GATEWAY=$(docker network inspect \"$NETWORK\"",
        "capture-ready)",
        "capture-ready)\n        (($# == 0)) || exit 2\n        load_state",
        "remote packet capture did not become ready",
        "timeout --foreground --signal=TERM --kill-after=2s \"$limit\"",
        "ssh_bounded 15s rm -rf -- \"$REMOTE_DIR\"",
        "remote_control_bounded 5s capture-counts",
        "remote_control_bounded 15s capture-stop",
        "remote_control_bounded 60s stop",
        "for signal in none TERM KILL; do",
        "if wait \"$CAPTURE_CONTROLLER_PID\"; then",
        "if ((status != 0)); then",
        "tcpdump: listening on $CAPTURE_INTERFACE,",
        "$(stat -c %s \"$STATE/outer.pcap\") >= 24",
        "exec tcpdump --immediate-mode -i \"$2\" -nn -U",
        "\"dst host $3 and (dst port $4 or dst port $5)\"",
        "' sh \"$STATE/tcpdump.pid\" \"$CAPTURE_INTERFACE\" \"$PUBLIC_ADDRESS\"",
        "--remote-source-addresses) REMOTE_SOURCE_ADDRESSES_CSV=$2",
        "[[ $part == 0 || $part != 0* ]] || return 1",
        "Get-NetIPAddress -AddressFamily IPv4",
        "LOCAL_SOURCE_ADDRESSES[$local_source_address]=1",
        "remote-source-addresses must belong to the initiating host",
        "remote source allow-set spans multiple route interfaces",
        "\"$REMOTE_DIR/bundle/remote-control.sh\" capture-start &",
        "remote-allowed-source-addresses=$REMOTE_SOURCE_ADDRESSES_CSV",
        "http=$(awk -v sources=\"$SOURCE_ADDRESSES\"",
        "    rejection-count)\n        (($# == 0)) || exit 2",
        "    verify-rejection-and-restart)\n        (($# == 0)) || exit 2",
        "remote_control_bounded 30s verify-rejection-and-restart",
        "for path in root.iterdir()",
        "grep -qx rejected-and-ready",
        "remote-capture-interface=$REMOTE_INTERFACE",
        "report_diagnostics()",
        "require_empty_diagnostics()",
        "tar -m -C \"$REMOTE_DIR/bundle\" -xf -",
        "tar -m -C \"$TMP_DIR/remote-state\" -xf -",
        "require_empty_diagnostics \\\n    \"remote evidence export\"",
    ] {
        let mutated = smoke.replacen(marker, "removed-by-mutation", 1);
        assert!(
            validate_cross_host_agent_carrier(&mutated).is_err(),
            "removing {marker:?} did not invalidate the carrier contract"
        );
    }
    assert!(!smoke.contains("for (index ="));
    assert!(!smoke.contains("$(index +"));
    assert!(!smoke.contains("trap stop_all ERR"));
    assert!(!smoke.contains("remote_control capture-start &"));
    assert!(!smoke.contains("AW_TLS_CROSS_HOST_REMOTE_IMAGE"));
    assert!(!smoke.contains("AW_TLS_CROSS_HOST_SMOKE_IMAGE"));
    assert!(!smoke.contains("REMOTE_IMAGE:-"));
    assert!(!smoke.contains("BASE_IMAGE:-"));
    assert!(smoke.contains("--workload-image <image>"));
    assert!(smoke.contains("--remote-image <image>"));
    assert!(smoke.contains("--workload-image) WORKLOAD_BASE_IMAGE=$2"));
    assert!(smoke.contains("--remote-image) REMOTE_IMAGE=$2"));
    assert!(smoke.contains("&& -n $REMOTE_HOST && -n $WORKLOAD_BASE_IMAGE"));
    assert!(smoke.contains("--format \"{{.Id}}\""));
    assert!(smoke.contains("^sha256:[0-9a-f]{64}$"));
    assert!(smoke.contains("\"workload-base-image=$WORKLOAD_BASE_IMAGE\""));
    assert!(smoke.contains("\"workload-base-image-id=$WORKLOAD_BASE_IMAGE_ID\""));
    assert!(smoke.contains("\"remote-image=$REMOTE_IMAGE\""));
    assert!(smoke.contains("\"remote-image-id=$REMOTE_IMAGE_ID\""));
    assert!(!smoke.contains("agent-carrier-image="));
    assert!(!smoke.contains("agent-carrier-image-id="));
    assert!(!smoke.contains("agent-carrier-executed-image-id="));
    assert!(smoke.contains("podman-rootless-netavark"));
    assert!(smoke.contains("remote-container-security=selinux-label-disabled"));
    assert_eq!(smoke.matches("--security-opt label=disable").count(), 5);
    assert!(smoke.contains("probe-denied-source"));
    assert!(smoke.contains("remote-firewall-negative-source=passed"));
    assert!(smoke.contains("remote-firewall-cleanup=passed"));
    assert!(smoke.contains("local-machine-id-sha256=$LOCAL_MACHINE_ID_SHA256"));
    assert!(smoke.contains("remote-machine-id-sha256=$REMOTE_MACHINE_ID_SHA256"));
    assert!(!smoke.contains("docker build"));
    assert!(!smoke.contains("apt-get"));
    assert!(smoke.contains("workload-image-material=cached-direct"));
    assert!(smoke.contains("workload-image-tools=bash,curl,ip,iptables,nsenter"));
    assert!(smoke.contains(
        "workload-image-package-manifest-sha256=$WORKLOAD_IMAGE_PACKAGE_MANIFEST_SHA256"
    ));
    assert!(smoke.contains("apk info -vv"));
    assert!(smoke.contains("remote container image must use an immutable sha256 digest"));
    assert!(smoke.contains("executed-image-id)"));
    assert!(
        smoke.contains("container_image_id=$(docker inspect \"$container\" --format '{{.Image}}')")
    );
    assert!(
        smoke.contains("REMOTE_EXECUTED_IMAGE_ID=$(remote_control_bounded 10s executed-image-id)")
    );
    assert!(smoke.contains("[[ $REMOTE_EXECUTED_IMAGE_ID == \"$REMOTE_IMAGE_ID\" ]]"));
    assert!(smoke.contains("[[ $WORKLOAD_IMAGE_PACKAGE_MANIFEST_SHA256 =~ ^[0-9a-f]{64}$ ]]"));
    assert!(smoke.contains("cat \"$STATE/config-validate.log\""));
    assert!(smoke.contains("if docker inspect \"$PROXY_CONTAINER\""));
    assert_eq!(smoke.matches("--user 0:0").count(), 9);
    assert!(!smoke.contains("$BUNDLE:/bundle:"));
    assert!(!smoke.contains("$STATE:/state:"));
    assert!(smoke.contains("$BUNDLE/origin.py:/fixture/origin.py:ro,z"));
    assert!(smoke.contains("$BUNDLE/origin-cert.pem:/fixture/origin-cert.pem:ro,z"));
    assert!(smoke.contains("$BUNDLE/origin-key.pem:/fixture/origin-key.pem:ro,z"));
    assert!(smoke.contains("$STATE/origin.jsonl:/state/origin.jsonl:rw,z"));
    assert!(smoke.contains("$BUNDLE/parent.py:/fixture/parent.py:ro,z"));
    assert!(smoke.contains("$STATE/parent.jsonl:/state/parent.jsonl:rw,z"));
    assert!(smoke.contains("tagged firewall rules remain after bounded removal"));
    assert!(smoke.contains("could not verify tagged firewall cleanup"));
    let remote_absence_check = smoke
        .split_once("verify_remote_topology_absent() {")
        .and_then(|(_, suffix)| suffix.split_once("\n}\n\nstop_all() {"))
        .map(|(body, _)| body)
        .expect("remote topology absence verifier");
    assert!(remote_absence_check.contains("docker container ls -a --format '{{.Names}}'"));
    assert!(remote_absence_check.contains("docker network ls --format '{{.Name}}'"));
    assert!(remote_absence_check.contains("grep -Fxq -- \"$name\""));
    assert!(remote_absence_check.contains("grep -Fxq -- \"$NETWORK\""));
    let capture_stop = smoke
        .split_once("stop_capture() {")
        .and_then(|(_, suffix)| suffix.split_once("\n}\n\nverify_remote_topology_absent() {"))
        .map(|(body, _)| body)
        .expect("remote capture teardown");
    assert!(capture_stop.contains("current_start_time=$(awk '{print $22}'"));
    assert!(capture_stop.contains("for signal in INT TERM KILL; do"));
    assert!(capture_stop.contains("tcpdump capture remains after bounded teardown"));
    assert!(!capture_stop.contains("kill -INT \"$pid\" 2>/dev/null || true"));
    assert!(!capture_stop.contains("kill -TERM \"$pid\" 2>/dev/null || true"));
    assert!(smoke.contains("printf \"%s %s\\n\" \"$$\" \"$start_time\" >\"$1\""));
    let stop_all = smoke
        .split_once("stop_all() {")
        .and_then(|(_, suffix)| suffix.split_once("\n}\n\ncase \"$ACTION\" in"))
        .map(|(body, _)| body)
        .expect("remote stop_all body");
    let absence_offset = stop_all
        .find("verify_remote_topology_absent")
        .expect("remote absence verification");
    let firewall_offset = stop_all
        .find("remove_firewall")
        .expect("remote firewall removal");
    assert!(
        absence_offset < firewall_offset,
        "remote firewall is removed before topology absence is verified"
    );
    assert!(
        stop_all.contains(
            "remote topology teardown is unverified; retaining protective firewall rules"
        )
    );
    assert!(
        smoke.contains("remote firewall cleanup failed; host=%s tag=%s control_dir=%s (preserved)")
    );
    assert!(smoke.contains("REMOTE_CLEANUP_FAILED=1"));
    assert!(smoke.contains("if [[ -n $REMOTE_DIR && $REMOTE_CLEANUP_FAILED == 0 ]]; then"));
    assert!(!smoke.contains("remote_control stop >/dev/null 2>&1 || true"));
    assert!(smoke.contains("stop_remote || fail \"remote topology cleanup did not complete\""));
    let proxy_mounts = smoke
        .split_once("PROXY_INPUT_MOUNTS=(")
        .and_then(|(_, suffix)| suffix.split_once("\n        )"))
        .map(|(mounts, _)| mounts)
        .expect("proxy input mount array");
    for required in [
        "acl-proxy:/bundle/acl-proxy:ro",
        "acl-proxy.toml:/bundle/acl-proxy.toml:ro",
        "access-flow-server-chain.pem:/bundle/access-flow-server-chain.pem:ro",
        "access-flow-server-key.pem:/bundle/access-flow-server-key.pem:ro",
        "mitm-ca-cert.pem:/bundle/mitm-ca-cert.pem:ro",
        "mitm-ca-key.pem:/bundle/mitm-ca-key.pem:ro",
        "identity-token:/bundle/identity-token:ro",
        "provider.py:/bundle/provider.py:ro",
        "private-expected:/bundle/private-expected:ro",
        "origin-root.pem:/bundle/origin-root.pem:ro",
    ] {
        assert!(
            proxy_mounts.contains(required),
            "missing proxy mount {required:?}"
        );
    }
    for forbidden in [
        "access-flow-root-key.pem",
        "origin-root-key.pem",
        "origin-key.pem",
        "origin.jsonl",
        "parent.jsonl",
    ] {
        assert!(
            !proxy_mounts.contains(forbidden),
            "proxy input mounts expose {forbidden:?}"
        );
    }
    let proxy_launches = smoke
        .split_once("PROXY_INPUT_MOUNTS=(")
        .map(|(_, suffix)| {
            suffix
                .split_once("        for _ in {1..200};")
                .map(|(launches, _)| launches)
                .unwrap()
        })
        .unwrap();
    assert!(!proxy_launches.contains("/state/origin.jsonl"));
    assert!(!proxy_launches.contains("/state/parent.jsonl"));
    assert_eq!(
        proxy_launches
            .matches("\"${PROXY_INPUT_MOUNTS[@]}\"")
            .count(),
        2
    );
    for required in [
        "$STATE/validate/generated-certs:/state/generated-certs:rw",
        "$STATE/validate/captures:/state/captures:rw",
        "$STATE/validate/proxy-logs:/state/proxy-logs:rw",
        "$STATE/validate/provider.jsonl:/state/provider.jsonl:rw",
        "$STATE/generated-certs:/state/generated-certs:rw",
        "$STATE/captures:/state/captures:rw",
        "$STATE/proxy-logs:/state/proxy-logs:rw",
        "$STATE/provider.jsonl:/state/provider.jsonl:rw",
    ] {
        assert!(
            proxy_launches.contains(required),
            "missing isolated proxy state mount {required:?}"
        );
    }
    assert!(!smoke.contains("http = http.server.ThreadingHTTPServer"));
    assert!(!smoke.contains("retire_timeout = \"2s\""));
    assert!(smoke.contains("retire_timeout = \"30s\""));
    assert!(smoke.contains("max_inflight_body_bytes = 134217728"));
    assert!(smoke.contains("command = \"$REMOTE_PROVIDER_PYTHON\""));
    assert!(!smoke.contains("label=$2 fifo=\"$TMP_DIR/$label.fifo\""));
    assert!(!smoke.contains("label=$1 destination=\"$TMP_DIR/local-evidence/$label\""));
    assert!(smoke.contains("max_connections = 64"));
    assert_eq!(
        smoke
            .matches("ca_certificate = \"/run/aw-gateway/trust/access-flow-root.pem\"")
            .count(),
        2
    );
    assert!(smoke.contains("install -D -o 0 -g 0 -m 0644"));
    assert!(smoke.contains("install -D -o 65534 -g 65534 -m 0400"));
    assert!(smoke.contains("\"connection\", \"content-length\", \"transfer-encoding\""));
}

#[test]
fn embedded_relay_uses_shared_runtime_engine_without_a_copied_data_plane() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let cargo = std::fs::read_to_string(root.join("Cargo.toml")).unwrap();
    let relay = std::fs::read_to_string(root.join("src/agent/relay.rs")).unwrap();
    let relay_production = relay.split("\n#[cfg(test)]\nmod tests").next().unwrap();
    let transport = std::fs::read_to_string(root.join("src/agent/relay_transport.rs")).unwrap();
    let transport_production = transport
        .split("\n#[cfg(all(test, unix))]\nmod tests")
        .next()
        .unwrap();
    let production = format!("{relay_production}\n{transport_production}");

    for dependency in [
        "access-flow-relay",
        "access-flow-tls",
        "access-flow-unix",
        "access-identity",
    ] {
        assert!(
            cargo.contains(dependency),
            "missing shared Runtime dependency {dependency:?}"
        );
    }
    for required in [
        "AccessFlowRelay::new(",
        "RelayTransportRuntime::prepare(",
        ".activate_prepared()",
        "UnixAccessFlowConnector::new()",
        "TlsAccessFlowConnector::with_system_resolver(",
        "RunningAccessFlowRelay",
    ] {
        assert!(
            production.contains(required),
            "missing shared relay ownership marker {required:?}"
        );
    }
    for copied_engine_marker in [
        "struct RunningAccessFlowRelay",
        "TcpListener::bind(",
        "copy_bidirectional(",
        "write_all(b\"AWAF",
    ] {
        assert!(
            !production.contains(copied_engine_marker),
            "copied relay engine marker found: {copied_engine_marker:?}"
        );
    }
}

#[test]
fn sshd_config_agent_keeps_inner_ssh_policy_container_scoped() {
    let config = std::fs::read_to_string(asset("sshd_config_agent")).unwrap();

    for required in [
        "ListenAddress 127.0.0.1",
        "AuthenticationMethods publickey",
        "PasswordAuthentication no",
        "KbdInteractiveAuthentication no",
        "AuthorizedKeysFile .aw-gateway/ssh/authorized_keys",
        "AllowAgentForwarding no",
        "AllowTcpForwarding local",
        "PermitOpen 127.0.0.1:* localhost:* [::1]:*",
        "X11Forwarding no",
        "PermitTunnel no",
        "GatewayPorts no",
        "Subsystem sftp /usr/libexec/openssh/sftp-server",
        "SetEnv SHELL=/usr/bin/bash",
        "SetEnv PATH=/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin",
    ] {
        assert!(config.contains(required), "missing {required:?}");
    }

    for forbidden in [
        "PasswordAuthentication yes",
        "KbdInteractiveAuthentication yes",
        "AllowAgentForwarding yes",
        "AllowTcpForwarding yes",
        "GatewayPorts yes",
        "PermitUserEnvironment yes",
        "NODE_EXTRA_CA_CERTS",
    ] {
        assert!(!config.contains(forbidden), "forbidden {forbidden:?}");
    }
}

#[test]
fn example_sshd_configs_match_documented_runtime_networking_and_ubuntu_sftp_path() {
    for runtime in ["docker", "podman"] {
        let config = std::fs::read_to_string(example_asset(runtime, "sshd_config_agent")).unwrap();
        assert!(config.contains("ListenAddress 127.0.0.1"));
        assert!(config.contains("Subsystem sftp /usr/lib/openssh/sftp-server"));
        assert!(!config.contains("/usr/libexec/openssh/sftp-server"));
    }

    for runtime in ["colima", "apple-container"] {
        let config = std::fs::read_to_string(example_asset(runtime, "sshd_config_agent")).unwrap();
        assert!(config.contains("ListenAddress 0.0.0.0"));
        assert!(config.contains("Subsystem sftp /usr/lib/openssh/sftp-server"));
        assert!(!config.contains("/usr/libexec/openssh/sftp-server"));
    }
}

#[test]
fn start_container_sshd_uses_agent_config() {
    let script = std::fs::read_to_string(asset("start-container-sshd")).unwrap();
    assert!(script.contains("ssh-keygen -A"));
    assert!(script.contains("AW_SSHD_POLICY_CONFIG"));
    assert!(script.contains("AW_SSHD_SETENV_CONFIG"));
    assert!(script.contains("AW_SSHD_LISTEN_ADDRESS"));
    assert!(script.contains("set_listen_address"));
    assert!(script.contains("merge_setenv_config"));
    assert!(script.contains("remove_sftp_subsystem"));
    assert!(!script.contains("sed -i "));
    assert!(script.contains("ForceCommand"));
    assert!(script.contains("/usr/sbin/sshd -t -f \"$config\""));
    assert!(script.contains("exec /usr/sbin/sshd -e -D -f \"$config\""));
}

#[test]
fn start_container_sshd_dry_run_sets_managed_authorized_keys_file() {
    for (label, script) in start_container_sshd_scripts() {
        let dir = tempdir().unwrap();
        let base_config = dir.path().join("sshd_config_agent");
        let runtime_config = dir.path().join("runtime_sshd_config");
        let run_dir = dir.path().join("run");
        std::fs::write(
            &base_config,
            "Port 22\nAuthorizedKeysFile .aw-gateway/ssh/authorized_keys\nMatch User nobody\n  X11Forwarding no\n",
        )
        .unwrap();

        let output = StdCommand::new(&script)
            .env("AW_SSHD_BASE_CONFIG", &base_config)
            .env("AW_SSHD_RUNTIME_CONFIG", &runtime_config)
            .env("AW_SSHD_RUN_DIR", &run_dir)
            .env(
                "AW_SSHD_AUTHORIZED_KEYS_FILE",
                "/var/lib/aw-gateway/ssh/authorized_keys",
            )
            .env("AW_SSHD_DRY_RUN_CONFIG", "1")
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "{label}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        let managed = "AuthorizedKeysFile /var/lib/aw-gateway/ssh/authorized_keys";
        assert_eq!(stdout.matches(managed).count(), 1, "{label}");
        assert!(
            stdout.find(managed).unwrap() < stdout.find("Match User nobody").unwrap(),
            "{label}"
        );
        assert!(
            !stdout.contains("AuthorizedKeysFile .aw-gateway"),
            "{label}"
        );
    }
}

#[test]
fn start_container_sshd_rejects_invalid_authorized_keys_override() {
    for (label, script) in start_container_sshd_scripts() {
        for invalid in ["relative/path", "/path with spaces/authorized_keys"] {
            let dir = tempdir().unwrap();
            let base_config = dir.path().join("sshd_config_agent");
            let runtime_config = dir.path().join("runtime_sshd_config");
            let run_dir = dir.path().join("run");
            std::fs::write(&base_config, "Port 22\n").unwrap();

            let output = StdCommand::new(&script)
                .env("AW_SSHD_BASE_CONFIG", &base_config)
                .env("AW_SSHD_RUNTIME_CONFIG", &runtime_config)
                .env("AW_SSHD_RUN_DIR", &run_dir)
                .env("AW_SSHD_AUTHORIZED_KEYS_FILE", invalid)
                .env("AW_SSHD_DRY_RUN_CONFIG", "1")
                .output()
                .unwrap();

            assert!(!output.status.success(), "{label}: {invalid}");
            assert!(
                String::from_utf8_lossy(&output.stderr)
                    .contains("invalid AW_SSHD_AUTHORIZED_KEYS_FILE"),
                "{label}: {invalid}"
            );
        }
    }
}

#[test]
fn start_container_sshd_dry_run_rewrites_listen_address_before_match_blocks() {
    for (label, script) in start_container_sshd_scripts() {
        let dir = tempdir().unwrap();
        let base_config = dir.path().join("sshd_config_agent");
        let runtime_config = dir.path().join("runtime_sshd_config");
        let run_dir = dir.path().join("run");
        std::fs::write(
            &base_config,
            "Port 22\nListenAddress 127.0.0.1\nMatch User nobody\n    ListenAddress 127.0.0.1\n",
        )
        .unwrap();

        let output = StdCommand::new(&script)
            .env("AW_SSHD_BASE_CONFIG", &base_config)
            .env("AW_SSHD_RUNTIME_CONFIG", &runtime_config)
            .env("AW_SSHD_RUN_DIR", &run_dir)
            .env("AW_SSHD_LISTEN_ADDRESS", "0.0.0.0")
            .env("AW_SSHD_DRY_RUN_CONFIG", "1")
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "{label}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        let listen_lines = stdout
            .lines()
            .filter(|line| line.trim_start().starts_with("ListenAddress "))
            .collect::<Vec<_>>();
        assert_eq!(
            listen_lines,
            vec!["ListenAddress 0.0.0.0", "    ListenAddress 127.0.0.1"],
            "{label}"
        );
        assert!(
            stdout.find("ListenAddress 0.0.0.0").unwrap()
                < stdout.find("Match User nobody").unwrap(),
            "{label}"
        );
    }
}

#[test]
fn start_container_sshd_rejects_invalid_listen_address_override() {
    for (label, script) in start_container_sshd_scripts() {
        let dir = tempdir().unwrap();
        let base_config = dir.path().join("sshd_config_agent");
        let runtime_config = dir.path().join("runtime_sshd_config");
        let run_dir = dir.path().join("run");
        std::fs::write(&base_config, "Port 22\nListenAddress 127.0.0.1\n").unwrap();

        let output = StdCommand::new(&script)
            .env("AW_SSHD_BASE_CONFIG", &base_config)
            .env("AW_SSHD_RUNTIME_CONFIG", &runtime_config)
            .env("AW_SSHD_RUN_DIR", &run_dir)
            .env("AW_SSHD_LISTEN_ADDRESS", "192.0.2.10")
            .env("AW_SSHD_DRY_RUN_CONFIG", "1")
            .output()
            .unwrap();

        assert!(!output.status.success(), "{label}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("invalid AW_SSHD_LISTEN_ADDRESS"),
            "{label}"
        );
    }
}

#[test]
fn start_container_sshd_dry_run_merges_setenv_into_single_directive() {
    for (label, script) in start_container_sshd_scripts() {
        let dir = tempdir().unwrap();
        let base_config = dir.path().join("sshd_config_agent");
        let runtime_config = dir.path().join("runtime_sshd_config");
        let run_dir = dir.path().join("run");
        let setenv_config = dir.path().join("sshd-session-env.conf");
        std::fs::write(
            &base_config,
            "Port 22\nSetEnv SHELL=/usr/bin/bash PATH=/base # base defaults\nSetEnv EXTRA=base\nSubsystem sftp /usr/libexec/openssh/sftp-server\n",
        )
        .unwrap();
        std::fs::write(
            &setenv_config,
            "# Generated by aw-gateway.\nSetEnv CODEX_HOME=/var/lib/codex PATH=/session\n",
        )
        .unwrap();

        let output = StdCommand::new(&script)
            .env("AW_SSHD_BASE_CONFIG", &base_config)
            .env("AW_SSHD_RUNTIME_CONFIG", &runtime_config)
            .env("AW_SSHD_RUN_DIR", &run_dir)
            .env("AW_SSHD_SETENV_CONFIG", &setenv_config)
            .env("AW_SSHD_DRY_RUN_CONFIG", "1")
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "{label}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        let setenv_lines = stdout
            .lines()
            .filter(|line| line.starts_with("SetEnv "))
            .collect::<Vec<_>>();
        assert_eq!(
            setenv_lines,
            vec!["SetEnv CODEX_HOME=/var/lib/codex PATH=/session SHELL=/usr/bin/bash EXTRA=base"],
            "{label}"
        );
        assert!(!stdout.contains("PATH=/base"), "{label}");
    }
}

#[test]
fn start_container_sshd_dry_run_preserves_quoted_setenv_tokens() {
    for (label, script) in start_container_sshd_scripts() {
        let dir = tempdir().unwrap();
        let base_config = dir.path().join("sshd_config_agent");
        let runtime_config = dir.path().join("runtime_sshd_config");
        let run_dir = dir.path().join("run");
        let setenv_config = dir.path().join("sshd-session-env.conf");
        std::fs::write(
            &base_config,
            "Port 22\nSetEnv FOO=\"hello world\" HASH=a#b PATH=/base # base defaults\nSubsystem sftp /usr/libexec/openssh/sftp-server\n",
        )
        .unwrap();
        std::fs::write(
            &setenv_config,
            "# Generated by aw-gateway.\nSetEnv PATH=/session CODEX_HOME=/var/lib/codex\n",
        )
        .unwrap();

        let output = StdCommand::new(&script)
            .env("AW_SSHD_BASE_CONFIG", &base_config)
            .env("AW_SSHD_RUNTIME_CONFIG", &runtime_config)
            .env("AW_SSHD_RUN_DIR", &run_dir)
            .env("AW_SSHD_SETENV_CONFIG", &setenv_config)
            .env("AW_SSHD_DRY_RUN_CONFIG", "1")
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "{label}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        let setenv_lines = stdout
            .lines()
            .filter(|line| line.starts_with("SetEnv "))
            .collect::<Vec<_>>();
        assert_eq!(
            setenv_lines,
            vec!["SetEnv PATH=/session CODEX_HOME=/var/lib/codex FOO=\"hello world\" HASH=a#b"],
            "{label}"
        );
        assert!(!stdout.contains("PATH=/base"), "{label}");
    }
}

#[test]
fn start_container_sshd_dry_run_preserves_setenv_escapes_and_single_quotes() {
    for (label, script) in start_container_sshd_scripts() {
        let dir = tempdir().unwrap();
        let base_config = dir.path().join("sshd_config_agent");
        let runtime_config = dir.path().join("runtime_sshd_config");
        let run_dir = dir.path().join("run");
        std::fs::write(
            &base_config,
            "Port 22\nSetEnv RE=\\d+ MSG=a\\tb SPACE=a\\ b SINGLE='hello world' ESCAPED=\\\"quoted\\\"\nSubsystem sftp /usr/libexec/openssh/sftp-server\n",
        )
        .unwrap();

        let output = StdCommand::new(&script)
            .env("AW_SSHD_BASE_CONFIG", &base_config)
            .env("AW_SSHD_RUNTIME_CONFIG", &runtime_config)
            .env("AW_SSHD_RUN_DIR", &run_dir)
            .env("AW_SSHD_DRY_RUN_CONFIG", "1")
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "{label}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        let setenv_lines = stdout
            .lines()
            .filter(|line| line.starts_with("SetEnv "))
            .collect::<Vec<_>>();
        assert_eq!(
            setenv_lines,
            vec![
                "SetEnv RE=\\d+ MSG=a\\tb SPACE=a\\ b SINGLE='hello world' ESCAPED=\\\"quoted\\\""
            ],
            "{label}"
        );
    }
}

#[test]
fn start_container_sshd_dry_run_merges_lowercase_setenv_keyword() {
    for (label, script) in start_container_sshd_scripts() {
        let dir = tempdir().unwrap();
        let base_config = dir.path().join("sshd_config_agent");
        let runtime_config = dir.path().join("runtime_sshd_config");
        let run_dir = dir.path().join("run");
        let setenv_config = dir.path().join("sshd-session-env.conf");
        std::fs::write(
            &base_config,
            "Port 22\nsetenv PATH=/base\nSetEnv SHELL=/usr/bin/bash\nSubsystem sftp /usr/libexec/openssh/sftp-server\n",
        )
        .unwrap();
        std::fs::write(&setenv_config, "SetEnv PATH=/session\n").unwrap();

        let output = StdCommand::new(&script)
            .env("AW_SSHD_BASE_CONFIG", &base_config)
            .env("AW_SSHD_RUNTIME_CONFIG", &runtime_config)
            .env("AW_SSHD_RUN_DIR", &run_dir)
            .env("AW_SSHD_SETENV_CONFIG", &setenv_config)
            .env("AW_SSHD_DRY_RUN_CONFIG", "1")
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "{label}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        let setenv_lines = stdout
            .lines()
            .filter(|line| line.starts_with("SetEnv "))
            .collect::<Vec<_>>();
        assert_eq!(
            setenv_lines,
            vec!["SetEnv PATH=/session SHELL=/usr/bin/bash"],
            "{label}"
        );
        assert!(!stdout.contains("setenv PATH=/base"), "{label}");
    }
}

#[test]
fn start_container_sshd_dry_run_merges_equals_separator_setenv_and_match_keywords() {
    for (label, script) in start_container_sshd_scripts() {
        let dir = tempdir().unwrap();
        let base_config = dir.path().join("sshd_config_agent");
        let runtime_config = dir.path().join("runtime_sshd_config");
        let run_dir = dir.path().join("run");
        let setenv_config = dir.path().join("sshd-session-env.conf");
        std::fs::write(
            &base_config,
            "Port 22\nSetEnv = PATH=/base\nSetEnv= SHELL=/usr/bin/bash\nMatch = User nobody\n    SetEnv = PATH=/match\n",
        )
        .unwrap();
        std::fs::write(
            &setenv_config,
            "SetEnv =PATH=/session CODEX_HOME=/var/lib/codex\n",
        )
        .unwrap();

        let output = StdCommand::new(&script)
            .env("AW_SSHD_BASE_CONFIG", &base_config)
            .env("AW_SSHD_RUNTIME_CONFIG", &runtime_config)
            .env("AW_SSHD_RUN_DIR", &run_dir)
            .env("AW_SSHD_SETENV_CONFIG", &setenv_config)
            .env("AW_SSHD_DRY_RUN_CONFIG", "1")
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "{label}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        let merged = "SetEnv PATH=/session CODEX_HOME=/var/lib/codex SHELL=/usr/bin/bash";
        assert!(stdout.contains(merged), "{label}");
        assert!(stdout.contains("Match = User nobody"), "{label}");
        assert!(stdout.contains("    SetEnv = PATH=/match"), "{label}");
        assert!(stdout.find(merged).unwrap() < stdout.find("Match = User nobody").unwrap());
        assert!(!stdout.contains("SetEnv = PATH=/base"), "{label}");
    }
}

#[test]
fn start_container_sshd_dry_run_keeps_setenv_global_when_base_has_match_block() {
    for (label, script) in start_container_sshd_scripts() {
        let dir = tempdir().unwrap();
        let base_config = dir.path().join("sshd_config_agent");
        let runtime_config = dir.path().join("runtime_sshd_config");
        let run_dir = dir.path().join("run");
        let setenv_config = dir.path().join("sshd-session-env.conf");
        std::fs::write(
            &base_config,
            "Port 22\nSetEnv SHELL=/usr/bin/bash\nMatch User nobody\n    SetEnv PATH=/match\n    ForceCommand internal-sftp\n",
        )
        .unwrap();
        std::fs::write(&setenv_config, "SetEnv CODEX_HOME=/var/lib/codex\n").unwrap();

        let output = StdCommand::new(&script)
            .env("AW_SSHD_BASE_CONFIG", &base_config)
            .env("AW_SSHD_RUNTIME_CONFIG", &runtime_config)
            .env("AW_SSHD_RUN_DIR", &run_dir)
            .env("AW_SSHD_SETENV_CONFIG", &setenv_config)
            .env("AW_SSHD_DRY_RUN_CONFIG", "1")
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "{label}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        let merged = "SetEnv CODEX_HOME=/var/lib/codex SHELL=/usr/bin/bash";
        assert!(stdout.contains(merged), "{label}");
        assert!(stdout.contains("    SetEnv PATH=/match"), "{label}");
        assert!(
            stdout.find(merged).unwrap() < stdout.find("Match User nobody").unwrap(),
            "{label}"
        );
    }
}

#[test]
fn start_container_sshd_dry_run_keeps_forcecommand_global_when_base_has_match_block() {
    for (label, script) in start_container_sshd_scripts() {
        let dir = tempdir().unwrap();
        let base_config = dir.path().join("sshd_config_agent");
        let runtime_config = dir.path().join("runtime_sshd_config");
        let run_dir = dir.path().join("run");
        let policy = dir.path().join("ssh-command-filter.toml");
        let filter = dir.path().join("aw-ssh-command-filter");
        std::fs::write(
            &base_config,
            "Port 22\nSubsystem sftp /usr/libexec/openssh/sftp-server\nMatch=User nobody\n    ForceCommand internal-sftp\n",
        )
        .unwrap();
        std::fs::write(&policy, "sftp = \"deny\"\nlegacy_scp = \"deny\"\n").unwrap();
        test_support::write_executable_fixture(&filter, "#!/bin/sh\nexit 0\n");

        let output = StdCommand::new(&script)
            .env("AW_SSHD_BASE_CONFIG", &base_config)
            .env("AW_SSHD_RUNTIME_CONFIG", &runtime_config)
            .env("AW_SSHD_RUN_DIR", &run_dir)
            .env("AW_SSHD_POLICY_CONFIG", &policy)
            .env("AW_SSH_COMMAND_FILTER", &filter)
            .env("AW_SSHD_DRY_RUN_CONFIG", "1")
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "{label}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        let inserted = format!(
            "ForceCommand {} --config {}",
            filter.display(),
            policy.display()
        );
        assert!(!stdout.contains("Subsystem sftp"), "{label}");
        assert!(stdout.contains(&inserted), "{label}");
        assert!(stdout.contains("    ForceCommand internal-sftp"), "{label}");
        assert!(
            stdout.find(&inserted).unwrap() < stdout.find("Match=User nobody").unwrap(),
            "{label}"
        );
    }
}

#[test]
fn start_container_sshd_dry_run_coalesces_base_setenv_without_generated_config() {
    for (label, script) in start_container_sshd_scripts() {
        let dir = tempdir().unwrap();
        let base_config = dir.path().join("sshd_config_agent");
        let runtime_config = dir.path().join("runtime_sshd_config");
        let run_dir = dir.path().join("run");
        std::fs::write(
            &base_config,
            "Port 22\nSetEnv SHELL=/usr/bin/bash\nSetEnv PATH=/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin\nSubsystem sftp /usr/libexec/openssh/sftp-server\n",
        )
        .unwrap();

        let output = StdCommand::new(&script)
            .env("AW_SSHD_BASE_CONFIG", &base_config)
            .env("AW_SSHD_RUNTIME_CONFIG", &runtime_config)
            .env("AW_SSHD_RUN_DIR", &run_dir)
            .env("AW_SSHD_DRY_RUN_CONFIG", "1")
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "{label}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        let setenv_lines = stdout
            .lines()
            .filter(|line| line.starts_with("SetEnv "))
            .collect::<Vec<_>>();
        assert_eq!(
            setenv_lines,
            vec!["SetEnv SHELL=/usr/bin/bash PATH=/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"],
            "{label}"
        );
    }
}

#[test]
fn start_container_sshd_dry_run_fails_when_setenv_config_is_unreadable() {
    let dir = tempdir().unwrap();
    let base_config = dir.path().join("sshd_config_agent");
    let runtime_config = dir.path().join("runtime_sshd_config");
    let run_dir = dir.path().join("run");
    let missing_setenv_config = dir.path().join("missing-sshd-session-env.conf");
    std::fs::write(
        &base_config,
        "Port 22\nSubsystem sftp /usr/libexec/openssh/sftp-server\n",
    )
    .unwrap();

    let output = StdCommand::new(asset("start-container-sshd"))
        .env("AW_SSHD_BASE_CONFIG", &base_config)
        .env("AW_SSHD_RUNTIME_CONFIG", &runtime_config)
        .env("AW_SSHD_RUN_DIR", &run_dir)
        .env("AW_SSHD_SETENV_CONFIG", &missing_setenv_config)
        .env("AW_SSHD_DRY_RUN_CONFIG", "1")
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("sshd SetEnv config is not readable"));
}

#[test]
fn start_container_sshd_dry_run_fails_on_malformed_setenv_tokens() {
    for (base, expected) in [
        (
            "Port 22\nSetEnv NOEQUALS\nSubsystem sftp /usr/libexec/openssh/sftp-server\n",
            "invalid SetEnv token: NOEQUALS",
        ),
        (
            "Port 22\nSetEnv BAD=\"unterminated\nSubsystem sftp /usr/libexec/openssh/sftp-server\n",
            "invalid SetEnv directive: unterminated quote",
        ),
    ] {
        let dir = tempdir().unwrap();
        let base_config = dir.path().join("sshd_config_agent");
        let runtime_config = dir.path().join("runtime_sshd_config");
        let run_dir = dir.path().join("run");
        std::fs::write(&base_config, base).unwrap();

        let output = StdCommand::new(asset("start-container-sshd"))
            .env("AW_SSHD_BASE_CONFIG", &base_config)
            .env("AW_SSHD_RUNTIME_CONFIG", &runtime_config)
            .env("AW_SSHD_RUN_DIR", &run_dir)
            .env("AW_SSHD_DRY_RUN_CONFIG", "1")
            .output()
            .unwrap();

        assert!(!output.status.success(), "{base}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains(expected), "{stderr}");
    }
}

#[test]
fn start_container_sshd_dry_run_keeps_sftp_when_allowed() {
    let dir = tempdir().unwrap();
    let base_config = dir.path().join("sshd_config_agent");
    let runtime_config = dir.path().join("runtime_sshd_config");
    let run_dir = dir.path().join("run");
    std::fs::write(
        &base_config,
        "Port 22\nSubsystem sftp /usr/libexec/openssh/sftp-server\n",
    )
    .unwrap();

    let output = StdCommand::new(asset("start-container-sshd"))
        .env("AW_SSHD_BASE_CONFIG", &base_config)
        .env("AW_SSHD_RUNTIME_CONFIG", &runtime_config)
        .env("AW_SSHD_RUN_DIR", &run_dir)
        .env("AW_SSHD_DRY_RUN_CONFIG", "1")
        .output()
        .unwrap();

    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("Subsystem sftp /usr/libexec/openssh/sftp-server"));
    assert!(!stdout.contains("ForceCommand"));
}

#[test]
fn start_container_sshd_dry_run_disables_transfer_policy() {
    let dir = tempdir().unwrap();
    let base_config = dir.path().join("sshd_config_agent");
    let runtime_config = dir.path().join("runtime_sshd_config");
    let run_dir = dir.path().join("run");
    let policy = dir.path().join("ssh-command-filter.toml");
    let filter = dir.path().join("aw-ssh-command-filter");
    std::fs::write(
        &base_config,
        "Port 22\nSubsystem sftp /usr/libexec/openssh/sftp-server\n",
    )
    .unwrap();
    std::fs::write(&policy, "sftp = \"deny\"\nlegacy_scp = \"deny\"\n").unwrap();
    test_support::write_executable_fixture(&filter, "#!/bin/sh\nexit 0\n");

    let output = StdCommand::new(asset("start-container-sshd"))
        .env("AW_SSHD_BASE_CONFIG", &base_config)
        .env("AW_SSHD_RUNTIME_CONFIG", &runtime_config)
        .env("AW_SSHD_RUN_DIR", &run_dir)
        .env("AW_SSHD_POLICY_CONFIG", &policy)
        .env("AW_SSH_COMMAND_FILTER", &filter)
        .env("AW_SSHD_DRY_RUN_CONFIG", "1")
        .output()
        .unwrap();

    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(!stdout.contains("Subsystem sftp"));
    assert!(stdout.contains(&format!(
        "ForceCommand {} --config {}",
        filter.display(),
        policy.display()
    )));
}

#[test]
fn start_container_sshd_dry_run_installs_forcecommand_for_sftp_deny() {
    for (label, script) in start_container_sshd_scripts() {
        let dir = tempdir().unwrap();
        let base_config = dir.path().join("sshd_config_agent");
        let runtime_config = dir.path().join("runtime_sshd_config");
        let run_dir = dir.path().join("run");
        let policy = dir.path().join("ssh-command-filter.toml");
        let filter = dir.path().join("aw-ssh-command-filter");
        std::fs::write(
            &base_config,
            "Port 22\nSubsystem sftp /usr/libexec/openssh/sftp-server\n",
        )
        .unwrap();
        std::fs::write(&policy, "sftp = \"deny\"\nlegacy_scp = \"allow\"\n").unwrap();
        test_support::write_executable_fixture(&filter, "#!/bin/sh\nexit 0\n");

        let output = StdCommand::new(&script)
            .env("AW_SSHD_BASE_CONFIG", &base_config)
            .env("AW_SSHD_RUNTIME_CONFIG", &runtime_config)
            .env("AW_SSHD_RUN_DIR", &run_dir)
            .env("AW_SSHD_POLICY_CONFIG", &policy)
            .env("AW_SSH_COMMAND_FILTER", &filter)
            .env("AW_SSHD_DRY_RUN_CONFIG", "1")
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "{label}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(!stdout.contains("Subsystem sftp"), "{label}");
        assert!(
            stdout.contains(&format!(
                "ForceCommand {} --config {}",
                filter.display(),
                policy.display()
            )),
            "{label}"
        );
    }
}

#[test]
fn start_container_sshd_dry_run_installs_forcecommand_for_directional_legacy_scp() {
    for mode in ["inbound", "outbound"] {
        let dir = tempdir().unwrap();
        let base_config = dir.path().join("sshd_config_agent");
        let runtime_config = dir.path().join("runtime_sshd_config");
        let run_dir = dir.path().join("run");
        let policy = dir.path().join("ssh-command-filter.toml");
        let filter = dir.path().join("aw-ssh-command-filter");
        std::fs::write(
            &base_config,
            "Port 22\nSubsystem sftp /usr/libexec/openssh/sftp-server\n",
        )
        .unwrap();
        std::fs::write(
            &policy,
            format!("sftp = \"allow\"\nlegacy_scp = \"{mode}\"\n"),
        )
        .unwrap();
        test_support::write_executable_fixture(&filter, "#!/bin/sh\nexit 0\n");

        let output = StdCommand::new(asset("start-container-sshd"))
            .env("AW_SSHD_BASE_CONFIG", &base_config)
            .env("AW_SSHD_RUNTIME_CONFIG", &runtime_config)
            .env("AW_SSHD_RUN_DIR", &run_dir)
            .env("AW_SSHD_POLICY_CONFIG", &policy)
            .env("AW_SSH_COMMAND_FILTER", &filter)
            .env("AW_SSHD_DRY_RUN_CONFIG", "1")
            .output()
            .unwrap();

        assert!(output.status.success(), "mode {mode}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(
            stdout.contains("Subsystem sftp /usr/libexec/openssh/sftp-server"),
            "mode {mode}"
        );
        assert!(
            stdout.contains(&format!(
                "ForceCommand {} --config {}",
                filter.display(),
                policy.display()
            )),
            "mode {mode}"
        );
    }
}

#[test]
fn transparent_firewall_render_orders_specific_routes_and_narrow_exemptions_before_catch_all() {
    let output = StdCommand::new(asset("aw-transparent-uds-firewall"))
        .args([
            "render",
            "--dns-server",
            "192.0.2.53",
            "--tcp-port",
            "3130",
            "--http-destination-ports",
            "80,8080",
            "--https-destination-ports",
            "443,8443",
            "--relay-endpoint",
            "192.0.2.10:443",
            "--relay-endpoint",
            "192.0.2.11:8080",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let rules = String::from_utf8(output.stdout).unwrap();
    let capture = rules
        .find("-p tcp -m tcp -j REDIRECT --to-ports 3130")
        .unwrap();
    let first_redirect = rules.find("-j REDIRECT").unwrap();
    for relay_return in [
        "-d 192.0.2.10/32 -p tcp -m tcp --dport 443 -j RETURN",
        "-d 192.0.2.11/32 -p tcp -m tcp --dport 8080 -j RETURN",
    ] {
        assert!(
            rules.find(relay_return).unwrap() < first_redirect,
            "relay control-channel exemption must precede every redirect: {relay_return}"
        );
    }
    for before in [
        "--dport 80 -j REDIRECT --to-ports 3128",
        "--dport 8080 -j REDIRECT --to-ports 3128",
        "--dport 443 -j REDIRECT --to-ports 3129",
        "--dport 8443 -j REDIRECT --to-ports 3129",
        "-d 127.0.0.0/8 -j RETURN",
        "-d 192.0.2.53/32 -p tcp -m tcp --dport 53 -j RETURN",
    ] {
        assert!(rules.find(before).unwrap() < capture, "{before}");
    }
    assert!(rules.contains("-p udp -m udp --dport 443 -j DROP"));
    assert!(!rules.contains("-p tcp -m tcp -j ACCEPT"));
    assert!(rules.lines().last().unwrap().ends_with("-j DROP"));

    let default = StdCommand::new(asset("aw-transparent-uds-firewall"))
        .args(["render", "--dns-server", "192.0.2.53"])
        .output()
        .unwrap();
    assert!(default.status.success());
    let rules = String::from_utf8(default.stdout).unwrap();
    assert_eq!(rules.matches("-j REDIRECT").count(), 2);
    assert!(!rules.contains(".nat.tcp "));
}

#[test]
fn transparent_firewall_rejects_ambiguous_port_routes_before_publication() {
    for args in [
        vec!["--http-destination-ports", "80,443"],
        vec!["--http-destination-ports", "80,80"],
        vec!["--http-destination-ports", "80,"],
        vec!["--https-destination-ports", "0"],
        vec!["--https-destination-ports", "65536"],
        vec!["--tcp-port", "3128"],
        vec!["--relay-endpoint", "192.0.2.10:0"],
        vec![
            "--relay-endpoint",
            "192.0.2.10:443",
            "--relay-endpoint",
            "192.0.2.10:443",
        ],
    ] {
        let output = StdCommand::new(asset("aw-transparent-uds-firewall"))
            .args(["render", "--dns-server", "192.0.2.53"])
            .args(&args)
            .output()
            .unwrap();
        assert!(!output.status.success(), "accepted {args:?}");
        assert!(output.stdout.is_empty());
    }
}

#[test]
fn transparent_firewall_explicit_http_53_precedes_dns_exception() {
    let output = StdCommand::new(asset("aw-transparent-uds-firewall"))
        .args([
            "render",
            "--dns-server",
            "192.0.2.53",
            "--tcp-port",
            "3130",
            "--http-destination-ports",
            "53,80",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let rules = String::from_utf8(output.stdout).unwrap();
    assert!(
        rules.find("--dport 53 -j REDIRECT").unwrap() < rules.find("--dport 53 -j RETURN").unwrap()
    );
}
