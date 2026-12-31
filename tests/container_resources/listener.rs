use super::*;
use std::net::TcpListener;
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::time::timeout;

// The listener prints its own readiness payload and remains in the foreground.
// Supply a loopback endpoint so the real readiness probe can connect.
#[tokio::test]
async fn local_listener_uses_and_reports_the_requested_or_default_limits() {
    for required in [true, false] {
        let f = Fixture::new("docker", MENU);
        f.change(
            "container_agent.enabled = false",
            "container_agent.enabled = true\ncontainer_agent.control_socket = false",
        );
        f.change(
            r#"access.method = "runtime_exec""#,
            r#"access.method = "ssh"
local_ssh.mode = "listen"
local_ssh.backend = "published_port"
local_ssh.readiness = "ssh_only""#,
        );
        let endpoint = TcpListener::bind("127.0.0.1:0").unwrap();
        fs::write(
            f.path("ssh-port"),
            endpoint.local_addr().unwrap().port().to_string(),
        )
        .unwrap();
        let args = if required {
            f.change(r#"default = "2""#, "required = true");
            f.cli(&["up", "build"])
                .failure()
                .stderr(predicates::str::contains("cores"));
            assert_eq!(f.count("run"), 0);
            UP
        } else {
            &["up", "build"]
        };
        let mut child = tokio::process::Command::from(f.command(args))
            .kill_on_drop(true)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let ready: Value = timeout(Duration::from_secs(15), async {
            let mut json = String::new();
            while let Some(line) = lines.next_line().await.unwrap() {
                json.push_str(&line);
                if let Ok(message) = serde_json::from_str(&json) {
                    return message;
                }
            }
            panic!("listener exited before ready: {json}");
        })
        .await
        .expect("listener readiness timed out");
        assert!(ready["local_ssh"]["port"].as_u64().unwrap() > 0);
        if required {
            selected(&ready);
        } else {
            assert_eq!(ready["resources"]["cpu_limit"], 2);
            assert_eq!(ready["target_vars"], json!({"cores": "2"}));
        }
        child.kill().await.unwrap();
    }
}
