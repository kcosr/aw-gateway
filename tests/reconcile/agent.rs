use super::*;
use std::os::unix::fs::PermissionsExt;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

#[tokio::test]
async fn dead_agent_without_an_ssh_bridge_does_not_block_cleanup() {
    for crash in [false, true] {
        let fixture = Fixture::new("docker");
        fixture.change(
            "container_agent.enabled = false",
            &format!(
                "container_agent.enabled = true\ncontrol_sockets.host_dir = \"{}/{{runtime_id}}\"",
                fixture.dir.path().display()
            ),
        );
        let child = if crash {
            fixture.command().args(session_args("launch")).spawn()
        } else {
            fixture.short_run().spawn()
        };
        let mut owner = ChildGuard(child.unwrap());
        owner.wait_until(|| fixture.path("container").exists());

        // Answer readiness and the startup status request, then leave a stale socket.
        let socket = fixture.path("job/agent.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
        let status = json!({"id":"status","ok":true,"result":{
            "ready":true, "version":"test", "services":[], "shutting_down":false,
            "ssh_bridge":{"enabled":false,"ready":false,"active_streams":0,"active_sessions":0}
        }});
        tokio::time::timeout(Duration::from_secs(5), async {
            for _ in 0..2 {
                let (stream, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                assert_eq!(
                    serde_json::from_str::<Value>(&line).unwrap()["method"],
                    "status"
                );
                reader
                    .get_mut()
                    .write_all(format!("{status}\n").as_bytes())
                    .await
                    .unwrap();
            }
        })
        .await
        .unwrap();
        drop(listener);

        if crash {
            let ready = fixture.path(&format!("ready-{}", owner.0.id()));
            owner.wait_until(|| ready.exists());
            drop(owner);
            assert_eq!(fixture.reconcile()[0]["decision"], "removed");
        } else {
            assert!(owner.0.wait().unwrap().success());
        }
        assert!(!fixture.path("container").exists());
        assert!(!socket.exists());
        assert_eq!(fixture.reconcile(), json!([]));
    }
}
