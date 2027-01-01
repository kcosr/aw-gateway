use super::*;
use crate::config::GatewayConfig;
use std::os::unix::fs::MetadataExt;

fn owner(dir: &tempfile::TempDir) -> Owner {
    let config: GatewayConfig =
        toml::from_str(include_str!("../../../examples/podman/gateway-owner.toml")).unwrap();
    let meta = dir.path().metadata().unwrap();
    crate::fileutil::set_mode(dir.path(), 0o700).unwrap();
    Owner {
        instance: "current".into(),
        token: "TEST_ONLY".into(),
        profiles: config
            .effective_target("sandbox")
            .unwrap()
            .owner_profiles
            .unwrap(),
        socket: dir.path().join("agent.sock"),
        agent_pid: std::process::id().into(),
        uid: meta.uid(),
        gid: meta.gid(),
    }
}

#[test]
fn only_fixed_profiles_can_open_processes_in_this_instance() {
    let tmp = tempfile::tempdir().unwrap();
    let owner = owner(&tmp);
    let decode =
        |bytes: &[u8]| decode_request(bytes, &owner.instance, &owner.profiles, &owner.token);
    let worker = json!({"instance":"current","profile":"echo"});
    let shell = json!({"instance":"current","profile":"shell","size":[80,24],
        "env":{"LANG":"C"},"cwd":"/work/dir"});
    for request in [&worker, &shell] {
        decode(request.to_string().as_bytes()).unwrap();
    }
    for (base, key, value) in [
        (&worker, "instance", json!("stale")),
        (&worker, "profile", json!("other")),
        (&worker, "argv", json!(["/bin/sh"])),
        (&worker, "cwd", json!("/work")),
        (&worker, "size", json!([24, 80])),
        (&worker, "env", json!({"LANG":"C"})),
        (&shell, "env", json!({"HOME":"/"})),
        (&shell, "size", json!([240, 81])),
        (&shell, "size", json!([1, 24])),
        (&shell, "cwd", json!("/work/../home")),
        (&shell, "cwd", json!("/workspace")),
        (&shell, "token", json!("other")),
    ] {
        let mut bad = base.clone();
        bad[key] = value;
        assert!(decode(bad.to_string().as_bytes()).is_err(), "{bad}");
    }
}

fn bind(target: &Owner) -> UnixListener {
    let listener = UnixListener::bind(&target.socket).unwrap();
    crate::fileutil::set_mode(&target.socket, 0o600).unwrap();
    listener
}

async fn open_request(client: &mut UnixStream) {
    let body = br#"{"instance":"current","profile":"echo"}"#;
    client.write_u16(body.len() as u16).await.unwrap();
    client.write_all(body).await.unwrap();
}

#[tokio::test]
async fn pid_mismatch_closes_before_any_agent_request() {
    if !crate::isolated_descriptor_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let mut target = owner(&tmp);
    target.agent_pid += 1;
    let listener = bind(&target);
    let (mut client, server) = UnixStream::pair().unwrap();
    open_request(&mut client).await;
    let error = target.serve(server).await.unwrap_err();
    assert_eq!(error.to_string(), "agent identity changed");
    let (mut socket, _) = listener.accept().await.unwrap();
    assert_eq!(socket.read(&mut [0_u8; 1]).await.unwrap(), 0);
}

#[tokio::test]
async fn pipe_preserves_binary_data_coalesced_with_ready_and_hides_control_envelope() {
    if !crate::isolated_descriptor_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let target = owner(&tmp);
    let listener = bind(&target);
    let (mut client, server) = UnixStream::pair().unwrap();
    let consume = async {
        open_request(&mut client).await;
        client.write_all(b"\x01\0\0\0\x01\xff").await.unwrap();
        let mut received = Vec::new();
        client.read_to_end(&mut received).await.unwrap();
        // A key crossing the final bytes must not trigger EPIPE in the client.
        client.write_all(b"late").await.unwrap();
        client.shutdown().await.unwrap();
        assert_eq!(
            received,
            b"{\"instance\":\"current\",\"pid\":3}\n\x01\0\0\0\x01\xff"
        );
    };
    let agent = async {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = BufReader::new(socket);
        let envelope = read_agent_response(&mut socket).await.unwrap();
        let request: serde_json::Value = serde_json::from_str(&envelope).unwrap();
        assert_eq!(request["params"]["token"], "TEST_ONLY");
        assert_eq!(request["params"]["profile"], "echo");
        socket.write_all(b"{\"id\":\"process\",\"ok\":true,\"result\":{\"instance\":\"current\",\"pid\":3}}\n\x01\0\0\0\x01\xff").await.unwrap();
        let mut request = [0; 6];
        socket.read_exact(&mut request).await.unwrap();
        assert_eq!(request, *b"\x01\0\0\0\x01\xff");
    };
    timeout(Duration::from_secs(5), async {
        let (result, (), ()) = tokio::join!(target.serve(server), agent, consume);
        result.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn refusal_requires_a_pinned_instance_and_a_terminal_request() {
    if !crate::isolated_descriptor_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let target = owner(&tmp);
    let listener = bind(&target);
    let refusal = json!({"instance":"current","refused":true});
    for (tty, result, expected) in [
        (true, refusal.clone(), true),
        (false, refusal.clone(), false),
        (true, json!({"instance":"stale","refused":true}), false),
        (true, json!({"instance":"current","refused":false}), false),
        (
            true,
            json!({"instance":"current","refused":true,"pid":2}),
            false,
        ),
    ] {
        let (mut client, server) = UnixStream::pair().unwrap();
        if tty {
            let request = br#"{"instance":"current","profile":"shell","size":[80,24]}"#;
            client.write_u16(request.len() as u16).await.unwrap();
            client.write_all(request).await.unwrap();
        } else {
            open_request(&mut client).await;
        }
        let agent = async {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            read_agent_response(&mut socket).await.unwrap();
            let envelope = json!({"id":"process","ok":true,"result":result});
            socket
                .write_all(format!("{envelope}\n").as_bytes())
                .await
                .unwrap();
        };
        let (outcome, ()) = tokio::join!(target.serve(server), agent);
        assert_eq!(outcome.is_ok(), expected);
        let mut response = String::new();
        client.read_to_string(&mut response).await.unwrap();
        if expected {
            assert_eq!(response, format!("{refusal}\n"));
        } else {
            assert!(response.is_empty());
        }
    }
}
