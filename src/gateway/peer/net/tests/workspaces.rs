// Exercise the real service, including request limits, TLS, bearer middleware,
// WebSocket upgrade and shutdown. Only the container engine is a fixture.
use super::*;
use crate::gateway::http::tests::{fake_running_runtime_script, http_operation_config};
use crate::gateway::peer::{Owner, serve_listener, settings};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

const RUN: &str = "/api/v2/workspaces/run";

struct Client {
    addr: SocketAddr,
    ca: std::path::PathBuf,
}

impl Client {
    async fn call(&self, path: &str, body: Option<String>) -> Value {
        let request_body = Request::builder()
            .method(if body.is_some() { "POST" } else { "GET" })
            .uri(path)
            .body(Body::from(body.unwrap_or_default()))
            .unwrap();
        let response = request(
            &format!("https://{}", self.addr),
            "bundle-key",
            TlsClientTrustMode::Custom,
            Some(&self.ca),
            request_body,
        )
        .await
        .unwrap();
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn socket(
        &self,
        path: &str,
    ) -> tokio_tungstenite::WebSocketStream<tokio_rustls::client::TlsStream<TcpStream>> {
        let tcp = TcpStream::connect(self.addr).await.unwrap();
        let tls = build_client_tls(TlsClientTrustMode::Custom, Some(&self.ca))
            .unwrap()
            .connect(ServerName::try_from("127.0.0.1").unwrap(), tcp)
            .await
            .unwrap();
        tokio_tungstenite::client_async(format!("wss://{}{path}", self.addr), tls)
            .await
            .unwrap()
            .0
    }
}

#[tokio::test]
async fn workspace_wait_and_pty_share_the_build_listener_and_drain_on_stop() {
    let dir = tempfile::Builder::new()
        .prefix(".aw-gateway-unified-")
        .tempdir_in(std::env::var_os("HOME").unwrap())
        .unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let root = dir.path().canonicalize().unwrap();
    let ca = write_private(&root, "ca.pem", TEST_CA_PEM);
    let cert = write_private(&root, "leaf.pem", TEST_LEAF_PEM);
    let key = write_private(&root, "leaf.key", TEST_KEY_PEM);
    let engine = root.join("runtime");
    let log = root.join("runtime.log");
    let script = fake_running_runtime_script(&log).replace(
        "      *invalid-json-output*)",
        &format!(
            r#"
      *aw-gateway-pty-cleanup*) touch "{0}/pty-cleaned"; exit 0 ;;
      *aw-gateway-exec-cleanup*) touch "{0}/wait-cleaned"; exit 0 ;;
      *busy-pty*) touch "{0}/pty-started"; exec sleep 30 ;;
      *busy-wait*) touch "{0}/wait-started"; exec sleep 30 ;;
      *invalid-json-output*)"#,
            root.display()
        ),
    );
    crate::test_support::write_executable_fixture(&engine, &script);
    let config = http_operation_config(&dir, &engine);
    let mut text = fs::read_to_string(&config).unwrap().replace(
        "schema_version = \"1\"",
        "schema_version = \"1\"\ndefault_target = \"private\"",
    );
    text.push_str(&format!(
        r#"
[targets.private]
image = "private"
name = "private"
mode = "fixed"

[http]
listen = "127.0.0.1:0"
max_sessions = 1
max_lifetime = "1h"
idle_timeout = "5m"
command_timeout = "1m"
[http.tls]
cert_chain = {cert:?}
private_key = {key:?}
[http.callers.operator]
token_hashes = ["14a4a15ebe4559b69708ced6f8e4db20afb434dd506e6ea258e0c16ef71f2ef6"]
max_sessions = 1
workspace_targets = ["default"]
workspace_actions = ["run", "status", "stop", "remove"]
"#
    ));
    fs::write(&config, text).unwrap();
    let cfg = crate::config::GatewayConfig::load(&config).unwrap();
    let grants = settings(&cfg).unwrap().unwrap();
    let owner = Owner::open(cfg, grants, &root).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = Client {
        addr: listener.local_addr().unwrap(),
        ca,
    };
    let stop = CancellationToken::new();
    let server = tokio::spawn(serve_listener(owner, listener, stop.clone()));

    let status = client.call("/api/v2/workspaces/status", None).await;
    assert_eq!(status["data"]["target"], "default", "{status}");
    // The site default is private. An empty body still selects the granted target.
    for action in ["stop", "remove"] {
        let result = client
            .call(&format!("/api/v2/workspaces/{action}"), Some("{}".into()))
            .await;
        assert_eq!(result["data"]["container"], "ubuntu-dev", "{result}");
    }
    // Restore the fake running guest before opening its worker and terminal.
    fs::remove_file(log.with_extension("stopped")).unwrap();
    fs::remove_file(log.with_extension("removed")).unwrap();
    let response = client
        .call(
            RUN,
            Some(format!(
                r#"{{"command":["short"]}}{}"#,
                " ".repeat(70 * 1024)
            )),
        )
        .await;
    assert_eq!(response["exit_code"], 23, "{response}");
    let lease = client
        .call(
            RUN,
            Some(
                json!({"command":["busy-pty"], "mode":"pty","terminal":{"cols":80, "rows":24}})
                    .to_string(),
            ),
        )
        .await;
    let path = lease["attach_url"].as_str().unwrap();
    // An oversized first frame must end the connection without consuming the ticket.
    let mut invalid = client.socket(path).await;
    let _ = invalid
        .send(Message::Binary(vec![0; 256 * 1024 + 1].into()))
        .await;
    let ended = tokio::time::timeout(Duration::from_secs(3), invalid.next())
        .await
        .unwrap();
    match ended {
        None | Some(Err(_)) | Some(Ok(Message::Close(_))) => {}
        Some(Ok(Message::Text(frame))) => {
            // If the frame had reached the application this would be an auth error.
            assert_eq!(
                serde_json::from_str::<Value>(&frame).unwrap()["code"],
                "invalid_request"
            );
        }
        other => panic!("unexpected WebSocket response {other:?}"),
    }
    drop(invalid);

    let mut ws = client.socket(path).await;
    ws.send(Message::Text(
        json!({"type":"auth","token":lease["attach_token"]})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let ready = ws.next().await.unwrap().unwrap().into_text().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&ready).unwrap()["type"],
        "ready"
    );
    let wait = tokio::spawn(async move {
        client
            .call(RUN, Some(json!({"command":["busy-wait"]}).to_string()))
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while !root.join("wait-started").exists() || !root.join("pty-started").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    stop.cancel();
    tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(wait.await.unwrap()["error"], "operation_failed");
    assert!(root.join("wait-cleaned").exists());
    assert!(root.join("pty-cleaned").exists());
}
