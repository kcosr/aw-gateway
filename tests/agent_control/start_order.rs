use super::*;

const STATUS: &[u8] = br#"{"id":"status","method":"status"}"#;
const RELEASE: &[u8] = br#"{"id":"start","method":"release_start","params":{"token":"test"}}"#;
const SHUTDOWN: &[u8] = br#"{"id":"stop","method":"shutdown","params":{"token":"test"}}"#;

#[test]
fn held_start_orders_workloads_and_resets_on_restart() {
    let dir = tempdir().unwrap();
    let socket = dir.path().join("agent.sock");
    let bridge = dir.path().join("ssh.sock");
    let catalog = dir.path().join("catalog.json");
    let launches = dir.path().join("launches");
    let config = dir.path().join("agent.toml");
    let endpoint = dir.path().join("upstream.sock");
    let _upstream = std::os::unix::net::UnixListener::bind(&endpoint).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let relay = listener.local_addr().unwrap();
    let user = aw_gateway::paths::UserContext::current().unwrap().user;
    let marked = format!("optional-{}", std::process::id());
    std::fs::write(
        &config,
        format!(
            r#"
schema_version = "1"
[container_agent]
start_services_after_post_start_host = true
control_socket = "{socket}"
service_catalog = "{catalog}"
[container_agent.ssh_bridge]
enabled = true
socket = "{bridge}"
target = "127.0.0.1:22"
[container_agent.idle_cleanup]
owner = "agent"
action = "exit_container"
idle_grace = "1h"
[container_agent.access_flow_relay]
drain_timeout = "20s"
setup_timeout = "2s"
max_connections = 4
copy_buffer_bytes_per_direction = 4096
[container_agent.access_flow_relay.presentation]
kind = "disabled"
[[container_agent.access_flow_relay.routes]]
name = "http"
listen = "{relay}"
allowed_destination_ports = [80]
[container_agent.access_flow_relay.routes.transport]
kind = "unix"
path = "{endpoint}"
[[container_agent.services]]
name = "base"
command = ["sh", "-c", "echo base >> '{launches}'; exec sleep 30"]
restart = "never"
[[container_agent.services]]
name = "dependent"
command = ["sh", "-c", "echo dependent >> '{launches}'; exec sleep 30"]
depends_on = ["base"]
restart = "never"
[[container_agent.services]]
name = "{marked}"
required = false
user = "{user}"
command = ["false"]
enablement = {{kind = "user_marker"}}
"#,
            socket = socket.display(),
            catalog = catalog.display(),
            bridge = bridge.display(),
            launches = launches.display(),
            endpoint = endpoint.display()
        ),
    )
    .unwrap();
    drop(listener);

    let start = || {
        let child = KillOnDrop(
            Command::cargo_bin("aw-container-agent")
                .unwrap()
                .arg("--config")
                .arg(&config)
                .env("AW_CONTAINER_STATE_DIR", dir.path().join("state"))
                .env("AW_CONTAINER_CONTROL_TOKEN", "test")
                .spawn()
                .unwrap(),
        );
        wait_for_path(&socket);
        let status = control_request(&socket, STATUS);
        assert_eq!(status["result"]["start_held"], true);
        assert_eq!(status["result"]["ready"], false);
        assert_eq!(status["result"]["services"], serde_json::json!([]));
        assert_eq!(status["result"]["access_flow_relay"]["state"], "preparing");
        assert_eq!(status["result"]["ssh_bridge"]["ready"], false);
        assert!(status["result"]["idle_cleanup"]["idle_for_ms"].is_null());
        assert!(UnixStream::connect(&bridge).is_err());
        assert!(std::net::TcpStream::connect(relay).is_err());
        child
    };

    let mut agent = start();
    for params in [r#"{}"#, r#"{"token":"wrong"}"#] {
        let request = format!(r#"{{"method":"release_start","params":{params}}}"#);
        let response = control_request(&socket, request.as_bytes());
        assert_eq!(response["error"]["code"], "unauthorized");
        assert_eq!(
            control_request(&socket, STATUS)["result"]["start_held"],
            true
        );
    }
    assert!(!catalog.exists());
    assert!(!launches.exists());
    assert_eq!(
        control_request(&socket, RELEASE)["result"]["released"],
        true
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    let started = loop {
        let status = control_request(&socket, STATUS);
        if status["result"]["ready"] == true
            && status["result"]["idle_cleanup"]["idle_for_ms"].is_number()
        {
            break status["result"].clone();
        }
        assert!(
            Instant::now() < deadline,
            "agent did not become ready: {status}"
        );
        sleep(Duration::from_millis(25));
    };
    assert_eq!(started["start_held"], false);
    assert_eq!(started["services"][2]["name"], marked);
    assert_eq!(started["services"][2]["state"], "disabled");
    assert!(catalog.exists());
    assert!(bridge.exists());
    assert_eq!(started["access_flow_relay"]["ready"], true);
    wait_for_file_contains(&launches, "dependent");
    assert_eq!(
        control_request(&socket, RELEASE)["result"]["released"],
        true
    );
    let repeated = control_request(&socket, STATUS);
    assert_eq!(repeated["result"]["ready"], true);
    assert_eq!(repeated["result"]["services"], started["services"]);
    signal_process(&agent, libc::SIGTERM);
    assert!(wait_for_child_exit(&mut agent).success());

    for via_socket in [true, false] {
        std::fs::remove_file(&socket).unwrap();
        let mut agent = start();
        let stop_started = Instant::now();
        if via_socket {
            assert_eq!(
                control_request(&socket, SHUTDOWN)["result"]["shutting_down"],
                true
            );
        } else {
            signal_process(&agent, libc::SIGTERM);
        }
        assert!(wait_for_child_exit(&mut agent).success());
        assert!(stop_started.elapsed() < Duration::from_secs(5));
    }
    let mut launched: Vec<_> = std::fs::read_to_string(launches)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    launched.sort();
    assert_eq!(launched, ["base", "dependent"]);
}
