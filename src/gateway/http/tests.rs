use super::super::model::GatewayStatus;
use super::super::ops::{ExecutionOutcome, OperationError};
use super::output_projection::{OutputFormat, OutputFormats};
use super::response::success_data;
use super::*;
use crate::paths::UserContext;
use axum::body::Body;
use axum::body::to_bytes;
use axum::http::{Request, StatusCode};
use futures_util::{SinkExt, StreamExt};
use std::collections::BTreeMap;
use std::io::Write;
use std::net::{Shutdown, TcpStream};
#[cfg(unix)]
use std::os::fd::AsRawFd;
use tokio::time::{Duration, sleep};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tower::ServiceExt;

fn write_fake_runtime(path: &std::path::Path, script: &str) {
    crate::test_support::write_executable_fixture(path, script);
}

pub(in crate::gateway) fn fake_running_runtime_script(log: &std::path::Path) -> String {
    let user = UserContext::current().unwrap();
    format!(
        r#"#!/bin/sh
case "$1" in
  container)
    if [ "$2" = exists ]; then
      [ ! -f "{removed}" ] && exit 0
      exit 1
    fi
    [ "$2" = inspect ] || exit 2
    if [ -f "{removed}" ]; then
      for last in "$@"; do :; done
      echo '[]'
      echo "Error: no such container $last" >&2
      exit 125
    elif [ -f "{stopped}" ]; then
      cat <<'JSON'
[{{"Id":"id","Name":"ubuntu-dev","State":{{"Running":false,"Pid":0}},"Config":{{"Labels":{{"io.aw-gateway.gateway":"true","io.aw-gateway.user":"{user}","io.aw-gateway.uid":"{uid}","io.aw-gateway.target":"default","io.aw-gateway.container_id":"ubuntu-dev"}}}}}}]
JSON
    else
      cat <<'JSON'
[{{"Id":"id","Name":"ubuntu-dev","State":{{"Running":true,"Pid":123}},"Config":{{"Labels":{{"io.aw-gateway.gateway":"true","io.aw-gateway.user":"{user}","io.aw-gateway.uid":"{uid}","io.aw-gateway.target":"default","io.aw-gateway.container_id":"ubuntu-dev"}}}}}}]
JSON
    fi
    ;;
  ps)
    cat <<'JSON'
[{{"Names":["ubuntu-dev"],"Image":"ubuntu/dev","State":"running","Labels":{{"io.aw-gateway.gateway":"true","io.aw-gateway.user":"{user}","io.aw-gateway.uid":"{uid}","io.aw-gateway.target":"default","io.aw-gateway.container_id":"ubuntu-dev","io.aw-gateway.image":"ubuntu/dev"}}}}]
JSON
    ;;
  exec)
    case "$*" in
      *aw-gateway-marker-list*|*aw-gateway-marker-sweep*)
        exit 0
        ;;
    esac
    echo "$@" >> "{log}"
    case "$*" in
      *invalid-json-output*)
        printf 'not-json'
        printf 'stderr-note' >&2
        exit 7
        ;;
      *json-output*)
        printf '{{"ok":true,"nested":{{"value":42}},"items":["a","b"]}}\n'
        exit 0
        ;;
    esac
    echo "captured stdout"
    echo "captured stderr" >&2
    exit 23
    ;;
  stop)
    echo "$@" >> "{log}"
    touch "{stopped}"
    ;;
  rm)
    echo "$@" >> "{log}"
    touch "{removed}"
    ;;
esac
exit 0
"#,
        user = user.user,
        uid = user.uid,
        log = log.display(),
        stopped = log.with_extension("stopped").display(),
        removed = log.with_extension("removed").display(),
    )
}

fn fake_long_running_pty_runtime_script(
    log: &std::path::Path,
    parent_pid: &std::path::Path,
    child_pid: &std::path::Path,
    child_done: &std::path::Path,
) -> String {
    let user = UserContext::current().unwrap();
    format!(
        r#"#!/bin/sh
case "$1" in
  container)
    [ "$2" = inspect ] || exit 2
    cat <<'JSON'
[{{"Id":"id","Name":"ubuntu-dev","State":{{"Running":true,"Pid":123}},"Config":{{"Labels":{{"io.aw-gateway.gateway":"true","io.aw-gateway.user":"{user}","io.aw-gateway.uid":"{uid}","io.aw-gateway.target":"default","io.aw-gateway.container_id":"ubuntu-dev"}}}}}}]
JSON
    ;;
  ps)
    cat <<'JSON'
[{{"Names":["ubuntu-dev"],"Image":"ubuntu/dev","State":"running","Labels":{{"io.aw-gateway.gateway":"true","io.aw-gateway.user":"{user}","io.aw-gateway.uid":"{uid}","io.aw-gateway.target":"default","io.aw-gateway.container_id":"ubuntu-dev","io.aw-gateway.image":"ubuntu/dev"}}}}]
JSON
    ;;
  exec)
    case "$*" in
      *aw-gateway-marker-list*|*aw-gateway-marker-sweep*)
        exit 0
        ;;
    esac
    echo "$@" >> "{log}"
    case "$*" in
      *aw-gateway-pty-cleanup*)
        pid="$(cat "{child_pid}" 2>/dev/null || true)"
        if [ -n "$pid" ]; then
          kill -KILL "$pid" 2>/dev/null || true
        fi
        echo done > "{child_done}"
        exit 0
        ;;
    esac
    echo "$$" > "{parent_pid}"
    exec sh -c 'trap "" HUP TERM; trap "echo done > \"$2\"; exit 0" INT; echo "$$" > "$1"; while :; do sleep 1; done' sh "{child_pid}" "{child_done}"
    ;;
esac
exit 0
"#,
        user = user.user,
        uid = user.uid,
        log = log.display(),
        parent_pid = parent_pid.display(),
        child_pid = child_pid.display(),
        child_done = child_done.display(),
    )
}

fn fake_long_running_wait_runtime_script(
    log: &std::path::Path,
    parent_pid: &std::path::Path,
    child_pid: &std::path::Path,
    cleanup_done: &std::path::Path,
) -> String {
    let user = UserContext::current().unwrap();
    format!(
        r#"#!/bin/sh
case "$1" in
  container)
    [ "$2" = inspect ] || exit 2
    cat <<'JSON'
[{{"Id":"id","Name":"ubuntu-dev","State":{{"Running":true,"Pid":123}},"Config":{{"Labels":{{"io.aw-gateway.gateway":"true","io.aw-gateway.user":"{user}","io.aw-gateway.uid":"{uid}","io.aw-gateway.target":"default","io.aw-gateway.container_id":"ubuntu-dev"}}}}}}]
JSON
    ;;
  ps)
    cat <<'JSON'
[{{"Names":["ubuntu-dev"],"Image":"ubuntu/dev","State":"running","Labels":{{"io.aw-gateway.gateway":"true","io.aw-gateway.user":"{user}","io.aw-gateway.uid":"{uid}","io.aw-gateway.target":"default","io.aw-gateway.container_id":"ubuntu-dev","io.aw-gateway.image":"ubuntu/dev"}}}}]
JSON
    ;;
  exec)
    case "$*" in
      *aw-gateway-marker-list*|*aw-gateway-marker-sweep*)
        exit 0
        ;;
    esac
    echo "$@" >> "{log}"
    case "$*" in
      *aw-gateway-exec-cleanup*)
        pid="$(cat "{child_pid}" 2>/dev/null || true)"
        if [ -n "$pid" ]; then
          kill -KILL "$pid" 2>/dev/null || true
        fi
        echo done > "{cleanup_done}"
        exit 0
        ;;
      *aw-gateway-exec-rm*)
        exit 0
        ;;
    esac
    echo "$$" > "{parent_pid}"
    sh -c 'trap "" HUP TERM; echo "$$" > "$1"; while :; do sleep 1; done' sh "{child_pid}" &
    wait "$!"
    ;;
esac
exit 0
"#,
        user = user.user,
        uid = user.uid,
        log = log.display(),
        parent_pid = parent_pid.display(),
        child_pid = child_pid.display(),
        cleanup_done = cleanup_done.display(),
    )
}

pub(in crate::gateway) fn http_operation_config(
    dir: &tempfile::TempDir,
    fake_runtime: &std::path::Path,
) -> PathBuf {
    let config = dir.path().join("gateway.toml");
    std::fs::write(
            &config,
            format!(
                r#"
schema_version = "1"

[runtime]
type = "podman"
program = "{program}"

[target_defaults.workspace]
path = "{workspace}"
state_dir = ".aw-gateway"
cleanup = "never"

[target_defaults.container_agent]
enabled = false

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "ubuntu-dev"
stop_when_idle = false

[launches.echo]
target = "default"
command = ["launch-command"]

[launches.args]
target = "default"
allow_args = true
command = ["launch-command", "before", "{{args}}", "after"]

[launches.typed]
target = "default"
cwd = "/repo-{{var.repo}}-{{var.count}}"
env = {{ REPO = "{{var.repo}}", DEBUG = "{{var.debug}}", COUNT = "{{var.count}}", MODE = "{{var.mode}}", RATIO = "{{var.ratio}}" }}
command = ["launch-command", "{{var.repo}}", "{{var.mode}}", "{{var.debug}}", "{{var.count}}", "{{var.ratio}}"]

[launches.typed.vars]
repo = {{ type = "string", required = true }}
mode = {{ type = "enum", values = ["fast", "safe"], default = "fast" }}
debug = {{ type = "boolean", default = false }}
count = {{ type = "number", default = 1 }}
ratio = {{ type = "number", default = 1 }}

[[launches.typed.steps]]
phase = "post_ready"
location = "container"
name = "prepare"
required = false
cwd = "/step-{{var.mode}}-{{var.count}}"
env = {{ STEP_REPO = "{{var.repo}}", STEP_DEBUG = "{{var.debug}}", STEP_RATIO = "{{var.ratio}}" }}
command = ["step-command", "{{var.repo}}", "{{var.count}}", "{{var.ratio}}"]
            "#,
                program = fake_runtime.display(),
                workspace = dir.path().join("workspace").display()
            ),
        )
        .unwrap();
    config
}

fn app_for_config(config: PathBuf) -> Router {
    let cfg = GatewayConfig::load(&config).unwrap();
    router(test_state(cfg, crate::action::HTTP_ACTION_NAMES))
}

// The action tests use the same authenticated extension as the HTTP middleware.
// Full listener tests cover caller authentication and workspace selection.
fn router(state: AppState) -> Router {
    let shared = state.workspaces.clone();
    Router::new().nest(
        "/api/v2",
        workspace_actions()
            .layer(Extension(state))
            .merge(shared.terminals()),
    )
}

async fn request_json(
    app: Router,
    method: &str,
    uri: &str,
    body: Body,
) -> (StatusCode, serde_json::Value) {
    let response = app
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header("content-type", "application/json")
                .body(body)
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

async fn response_json(response: Response) -> (StatusCode, serde_json::Value) {
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

async fn post_json(app: Router, uri: &str, body: &str) -> (StatusCode, serde_json::Value) {
    request_json(app, "POST", uri, Body::from(body.to_string())).await
}

async fn get_json(app: Router, uri: &str) -> (StatusCode, serde_json::Value) {
    request_json(app, "GET", uri, Body::empty()).await
}

fn http_with_builder(dir: &tempfile::TempDir, include_container: bool) -> (Router, PathBuf) {
    // Both executables are sentinels. An HTTP request may not reach either
    // executable when selecting a restricted target, even through a launch.
    let sentinel = dir.path().join("sentinel");
    let invoked = dir.path().join("invoked");
    write_fake_runtime(
        &sentinel,
        &format!("#!/bin/sh\ntouch '{}'\nexit 1\n", invoked.display()),
    );
    let config = http_operation_config(dir, &sentinel);
    let mut text = std::fs::read_to_string(&config).unwrap();
    if !include_container {
        text.truncate(text.find("[target_defaults.workspace]").unwrap());
    }
    text.push_str(&crate::gateway::tests::builder_config(&sentinel));
    std::fs::write(&config, text).unwrap();
    let app = app_for_config(config.clone());
    // Authorization, discovery, dispatch and PTY admission share a snapshot.
    std::fs::write(&config, "no valid config remains").unwrap();
    (app, invoked)
}

#[tokio::test]
async fn modal_http_discovery_exposes_only_container_targets_and_launches() {
    let dir = tempfile::tempdir().unwrap();
    let (app, invoked) = http_with_builder(&dir, true);
    for (endpoint, field, expected) in [
        ("/api/v2/workspaces/targets", "target", "default"),
        ("/api/v2/workspaces/launches", "name", "echo"),
    ] {
        let (status, body) = get_json(app.clone(), endpoint).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let entries = body["data"].as_array().unwrap();
        assert!(entries.iter().any(|row| row[field] == expected), "{body}");
        assert!(
            entries.iter().all(|row| row["target"] == "default"),
            "{body}"
        );
        assert!(!body.to_string().contains("private_var"), "{body}");
        if endpoint == "/api/v2/workspaces/targets" {
            for row in entries {
                for key in ["kind", "vars", "resource_vars", "resources"] {
                    assert!(row.get(key).is_none(), "{row}");
                }
            }
        }
    }
    let (status, body) = get_json(app.clone(), "/api/v2/workspaces/launches/compile").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"], "not_found");
    assert!(!invoked.exists());

    let (app, invoked) = http_with_builder(&dir, false);
    for endpoint in [
        "/api/v2/workspaces/targets",
        "/api/v2/workspaces/launches",
        "/api/v2/workspaces/status/all",
    ] {
        let (status, body) = get_json(app.clone(), endpoint).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"], serde_json::json!([]));
    }
    assert!(!invoked.exists());
}

#[tokio::test]
async fn modal_http_status_all_hides_names_reassigned_from_old_containers() {
    let dir = tempfile::tempdir().unwrap();
    let engine = dir.path().join("runtime");
    let config = http_operation_config(&dir, &engine);
    let helper = dir.path().join("helper");
    let invoked = dir.path().join("invoked");
    write_fake_runtime(
        &helper,
        &format!("#!/bin/sh\ntouch '{}'\nexit 1\n", invoked.display()),
    );
    let cfg_text =
        std::fs::read_to_string(&config).unwrap() + &crate::gateway::tests::builder_config(&helper);
    std::fs::write(&config, cfg_text).unwrap();

    let user = UserContext::current().unwrap();
    let container = |target: &str| {
        serde_json::json!({
            "Names": [target], "Image": "local/dev", "State": "running",
            "Labels": {
                "io.aw-gateway.gateway":"true",
                "io.aw-gateway.uid":user.uid.to_string(),
                "io.aw-gateway.user":user.user,
                "io.aw-gateway.target":target,
                "io.aw-gateway.mode":"ephemeral",
                "io.aw-gateway.launch":"compile",
                "io.aw-gateway.session_id":"old"
            }
        })
    };
    let rows = serde_json::json!([container("default"), container("builder")]);
    write_fake_runtime(&engine, &format!("#!/bin/sh\ncat <<'JSON'\n{rows}\nJSON\n"));
    let (status, body) = get_json(app_for_config(config), "/api/v2/workspaces/status/all").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let entries = body["data"].as_array().unwrap();
    assert_eq!(entries.len(), 1, "{body}");
    assert_eq!(entries[0]["target"], "default");
    assert!(entries[0]["launch"].is_null(), "{body}");
    assert!(!invoked.exists());
}

#[tokio::test]
async fn modal_http_up_rejects_variable_fields_before_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    let (app, invoked) = http_with_builder(&dir, true);
    for target in ["default", "builder"] {
        for field in ["vars", "target_vars", "resources", "resource_vars"] {
            let request = serde_json::json!({
                "target": target,
                (field): {"cpu": "private-value"},
            });
            let (status, body) =
                post_json(app.clone(), "/api/v2/workspaces/up", &request.to_string()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(body["error"], "invalid_request");
            assert!(!body.to_string().contains("private-value"));
        }
    }
    assert!(!invoked.exists());
    assert!(!dir.path().join("workspace").exists());
}

#[tokio::test]
async fn modal_http_rejects_lifecycle_execution_and_pty_before_side_effects() {
    let dir = tempfile::tempdir().unwrap();
    let (app, invoked) = http_with_builder(&dir, true);
    let (status, body) = get_json(
        app.clone(),
        "/api/v2/workspaces/status?target=builder&session_id=test",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "disabled_action");
    for uri in [
        "/api/v2/workspaces/up",
        "/api/v2/workspaces/stop",
        "/api/v2/workspaces/remove",
    ] {
        let (status, body) = post_json(
            app.clone(),
            uri,
            r#"{"target":"builder","session_id":"test"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "disabled_action");
    }
    for mode in ["wait", "detach", "pty"] {
        let mut request = serde_json::json!({"mode":mode, "session_id":"test"});
        if mode == "pty" {
            request["terminal"] = serde_json::json!({"cols":80,"rows":24});
        }
        let (status, body) = post_json(
            app.clone(),
            "/api/v2/workspaces/launches/compile/run",
            &request.to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{mode} {body}");
        assert_eq!(body["error"], "not_found");
        assert!(!body.to_string().contains("private_var"), "{body}");
        request["command"] = serde_json::json!(["true"]);
        request["target"] = "builder".into();
        let (status, body) =
            post_json(app.clone(), "/api/v2/workspaces/run", &request.to_string()).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{mode} {body}");
        assert_eq!(body["error"], "disabled_action");
    }
    assert!(!invoked.exists());
    assert!(!dir.path().join("workspace").exists());
}

async fn serve_live_app(app: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        super::super::peer::serve_test_listener(listener, app).await;
    });
    (format!("ws://{addr}"), handle)
}

async fn serve_live_http_app(app: Router) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        super::super::peer::serve_test_listener(listener, app).await;
    });
    (addr, handle)
}

async fn wait_for_path(path: &std::path::Path) {
    for _ in 0..150 {
        if path.exists() {
            return;
        }
        sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for {}", path.display());
}

fn read_pid(path: &std::path::Path) -> libc::pid_t {
    std::fs::read_to_string(path)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

fn process_is_alive(pid: libc::pid_t) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}

#[derive(Clone)]
struct DropProbe {
    events: tokio::sync::mpsc::UnboundedSender<&'static str>,
}

struct DropProbeGuard {
    events: tokio::sync::mpsc::UnboundedSender<&'static str>,
}

impl Drop for DropProbeGuard {
    fn drop(&mut self) {
        let _ = self.events.send("dropped");
    }
}

async fn phase0_disconnect_probe(State(probe): State<DropProbe>, _body: Bytes) -> Response {
    let _guard = DropProbeGuard {
        events: probe.events.clone(),
    };
    let _ = probe.events.send("entered");
    std::future::pending::<Response>().await
}

async fn serve_drop_probe() -> (
    std::net::SocketAddr,
    tokio::sync::mpsc::UnboundedReceiver<&'static str>,
    tokio::task::JoinHandle<()>,
) {
    let (events, rx) = tokio::sync::mpsc::unbounded_channel();
    let app = Router::new()
        .route("/probe", post(phase0_disconnect_probe))
        .with_state(DropProbe { events });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        super::super::peer::serve_test_listener(listener, app).await;
    });
    (addr, rx, handle)
}

fn write_probe_request(stream: &mut TcpStream) {
    stream
        .write_all(
            b"POST /probe HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}",
        )
        .unwrap();
    stream.flush().unwrap();
}

#[cfg(unix)]
fn enable_abortive_close(stream: &TcpStream) {
    let linger = libc::linger {
        l_onoff: 1,
        l_linger: 0,
    };
    let result = unsafe {
        libc::setsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_LINGER,
            &linger as *const libc::linger as *const libc::c_void,
            std::mem::size_of::<libc::linger>() as libc::socklen_t,
        )
    };
    assert_eq!(result, 0, "setsockopt SO_LINGER failed");
}

async fn assert_probe_drop_after_disconnect(abortive: bool) {
    let (addr, mut events, server) = serve_drop_probe().await;
    let mut stream = TcpStream::connect(addr).unwrap();
    write_probe_request(&mut stream);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap(),
        Some("entered")
    );

    if abortive {
        #[cfg(unix)]
        enable_abortive_close(&stream);
    } else {
        stream.shutdown(Shutdown::Both).unwrap();
    }
    drop(stream);

    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap(),
        Some("dropped")
    );
    server.abort();
}

async fn wait_for_process_exit(pid: libc::pid_t, marker: &std::path::Path) {
    for _ in 0..100 {
        if marker.exists() || !process_is_alive(pid) {
            return;
        }
        sleep(Duration::from_millis(20)).await;
    }
    unsafe {
        libc::kill(pid, libc::SIGKILL);
    }
    panic!("process {pid} remained alive after websocket close");
}

fn test_state(cfg: GatewayConfig, actions: &[&str]) -> AppState {
    AppState {
        config: Arc::new(cfg),
        actions: actions.iter().map(|a| a.to_string()).collect(),
        workspaces: Workspaces::default(),
    }
}

#[tokio::test]
async fn real_tcp_handler_future_drops_on_fin_disconnect() {
    assert_probe_drop_after_disconnect(false).await;
}

#[cfg(unix)]
#[tokio::test]
async fn real_tcp_handler_future_drops_on_rst_disconnect() {
    assert_probe_drop_after_disconnect(true).await;
}

#[test]
fn mode_and_output_parsing_accepts_wait_detach_and_rejects_bad_values() {
    let wait = execution_request_options(None, None, None).unwrap();
    assert_eq!(wait.options.mode, OperationMode::Wait);
    assert_eq!(wait.options.output, OutputSelection::BOTH);
    assert_eq!(wait.output_formats, OutputFormats::TEXT);

    let output = vec!["stdout".to_string()];
    let wait_stdout = execution_request_options(Some("wait"), Some(&output), None).unwrap();
    assert_eq!(
        wait_stdout.options.output,
        OutputSelection {
            stdout: true,
            stderr: false,
        }
    );

    let detach = execution_request_options(Some("detach"), None, None).unwrap();
    assert_eq!(detach.options.mode, OperationMode::Detach);

    assert_eq!(
        execution_request_options(Some("stream"), None, None)
            .unwrap_err()
            .code,
        ErrorCode::InvalidMode
    );
    let duplicate = vec!["stdout".to_string(), "stdout".to_string()];
    assert_eq!(
        execution_request_options(Some("wait"), Some(&duplicate), None)
            .unwrap_err()
            .code,
        ErrorCode::InvalidOutput
    );
    let unknown = vec!["log".to_string()];
    assert_eq!(
        execution_request_options(Some("wait"), Some(&unknown), None)
            .unwrap_err()
            .code,
        ErrorCode::InvalidOutput
    );
    let empty: Vec<String> = Vec::new();
    assert_eq!(
        execution_request_options(Some("wait"), Some(&empty), None)
            .unwrap_err()
            .code,
        ErrorCode::InvalidOutput
    );
    assert_eq!(
        execution_request_options(Some("detach"), Some(&output), None)
            .unwrap_err()
            .code,
        ErrorCode::InvalidOutput
    );
}

#[test]
fn output_format_validation_uses_effective_output_selection() {
    let mut format = BTreeMap::new();
    format.insert("stdout".to_string(), "json".to_string());
    let default_output = execution_request_options(Some("wait"), None, Some(&format)).unwrap();
    assert_eq!(default_output.output_formats.stdout, OutputFormat::Json);

    let output = vec!["stderr".to_string()];
    assert_eq!(
        execution_request_options(Some("wait"), Some(&output), Some(&format))
            .unwrap_err()
            .code,
        ErrorCode::InvalidOutput
    );

    format.clear();
    format.insert("log".to_string(), "json".to_string());
    assert_eq!(
        execution_request_options(Some("wait"), None, Some(&format))
            .unwrap_err()
            .code,
        ErrorCode::InvalidOutput
    );

    format.clear();
    format.insert("stdout".to_string(), "yaml".to_string());
    assert_eq!(
        execution_request_options(Some("wait"), None, Some(&format))
            .unwrap_err()
            .code,
        ErrorCode::InvalidOutput
    );

    assert_eq!(
        execution_request_options(Some("detach"), None, Some(&format))
            .unwrap_err()
            .code,
        ErrorCode::InvalidOutput
    );
}

#[test]
fn status_query_accepts_flattened_context_parameters() {
    let query = parse_status_query(Some(
        "target=default&session_id=s1&context.tenant=acme&context.workspace=web",
    ))
    .unwrap();

    assert_eq!(query.target.as_deref(), Some("default"));
    assert_eq!(query.session_id.as_deref(), Some("s1"));
    assert_eq!(
        query.context.as_map(),
        &BTreeMap::from([
            ("tenant".into(), "acme".into()),
            ("workspace".into(), "web".into()),
        ])
    );
}

#[test]
fn status_query_rejects_nested_context_encoding() {
    let err = parse_status_query(Some("context%5Btenant%5D=acme")).unwrap_err();

    assert_eq!(err.code, ErrorCode::InvalidRequest);
    assert!(err.message.contains("unknown status query parameter"));
}

#[test]
fn status_query_rejects_duplicate_context_parameters() {
    let err = parse_status_query(Some("context.tenant=acme&context.tenant=other")).unwrap_err();

    assert_eq!(err.code, ErrorCode::InvalidRequest);
    assert!(err.message.contains("duplicate context key"));
}

#[test]
fn http_body_context_rejects_duplicate_keys() {
    let err = parse_body::<RunRequest>(
        br#"{"command":["x"],"context":{"tenant":"acme","tenant":"other"}}"#,
        ErrorCode::InvalidRequest,
    )
    .unwrap_err();

    assert_eq!(err.code, ErrorCode::InvalidRequest);
    assert!(err.message.contains("duplicate context key"));
}

#[test]
fn launch_vars_parse_typed_values_and_reject_duplicates_and_structured_values() {
    let parsed: LaunchRunRequest = serde_json::from_str(
        r#"{"vars":{"repo":"https://example.test/repo.git","debug":true,"count":3,"ratio":1.5}}"#,
    )
    .unwrap();
    let vars = parsed.vars.unwrap();
    assert!(matches!(
        vars.get("repo"),
        Some(CanonicalLaunchVarValue::String(value))
            if value == "https://example.test/repo.git"
    ));
    assert!(matches!(
        vars.get("debug"),
        Some(CanonicalLaunchVarValue::Boolean(true))
    ));
    assert!(matches!(
        vars.get("count"),
        Some(CanonicalLaunchVarValue::Number(value)) if value == "3"
    ));
    assert!(matches!(
        vars.get("ratio"),
        Some(CanonicalLaunchVarValue::Number(value)) if value == "1.5"
    ));

    let duplicate = serde_json::from_str::<LaunchRunRequest>(r#"{"vars":{"repo":"a","repo":"b"}}"#)
        .unwrap_err()
        .to_string();
    assert!(
        duplicate.contains("duplicate launch variable"),
        "{duplicate}"
    );

    let object = serde_json::from_str::<LaunchRunRequest>(r#"{"vars":{"repo":{"url":"x"}}}"#)
        .unwrap_err()
        .to_string();
    assert!(object.contains("invalid launch variable"), "{object}");
}

#[test]
fn launch_args_parse_string_arrays_and_reject_invalid_values() {
    let parsed: LaunchRunRequest =
        serde_json::from_str(r#"{"args":["--skill","fresh-eyes","review this"]}"#).unwrap();
    assert_eq!(
        parsed.args.unwrap().as_slice(),
        ["--skill", "fresh-eyes", "review this"]
    );

    let number = serde_json::from_str::<LaunchRunRequest>(r#"{"args":[1]}"#)
        .unwrap_err()
        .to_string();
    assert!(number.contains("invalid launch args"), "{number}");

    let empty = serde_json::from_str::<LaunchRunRequest>(r#"{"args":[""]}"#)
        .unwrap_err()
        .to_string();
    assert!(
        empty.contains("launch args must not contain empty strings"),
        "{empty}"
    );
}

#[tokio::test]
async fn execution_response_projects_wait_detach_and_invalid_utf8() {
    let response = execution_response(
        ExecutionOutcome::captured(7, Some(b"out".to_vec()), None),
        OutputFormats::TEXT,
    );
    assert_eq!(response.status(), StatusCode::OK);

    let response = execution_response(
        ExecutionOutcome::detached("abc123".into()),
        OutputFormats::TEXT,
    );
    let (status, body) = response_json(response).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let object = body.as_object().unwrap();
    assert_eq!(object.len(), 4);
    assert_eq!(body["ok"], true);
    assert_eq!(body["mode"], "detach");
    assert_eq!(body["status"], "accepted");
    assert_eq!(body["operation_id"], "abc123");

    let response = execution_response(
        ExecutionOutcome::captured(0, Some(vec![0xff]), None),
        OutputFormats::TEXT,
    );
    let (status, body) = response_json(response).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ok"], true);
    assert_eq!(body["mode"], "wait");
    assert_eq!(body["exit_code"], 0);
    assert!(body.get("stdout").is_none());
    assert_eq!(body["output_errors"]["stdout"]["format"], "text");
    assert_eq!(body["output_errors"]["stdout"]["code"], "invalid_utf8");
}

#[tokio::test]
async fn operation_errors_map_launch_validation_to_invalid_launch_var() {
    let response = operation_error_response(OperationError::invalid_launch_variable(
        "missing required launch variable \"repo\"",
    ));
    let (status, body) = response_json(response).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_launch_var");

    let response = operation_error_response(OperationError::invalid_launch_variable(
        "unknown launch variable \"repo\"",
    ));
    let (status, body) = response_json(response).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_launch_var");
}

#[tokio::test]
async fn operation_errors_map_all_typed_variants_to_http_codes() {
    let cases = vec![
        (
            OperationError::invalid_request("bad request"),
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "bad request",
        ),
        (
            OperationError::disabled_action("http action \"run\" is disabled"),
            StatusCode::FORBIDDEN,
            "disabled_action",
            "http action \"run\" is disabled",
        ),
        (
            OperationError::unknown_launch("unknown launch \"repo\""),
            StatusCode::NOT_FOUND,
            "not_found",
            "unknown launch \"repo\"",
        ),
        (
            OperationError::invalid_launch_variable("invalid enum launch variable \"mode\""),
            StatusCode::BAD_REQUEST,
            "invalid_launch_var",
            "invalid enum launch variable \"mode\"",
        ),
        (
            OperationError::invalid_session("invalid session id \"../bad\""),
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "invalid session id \"../bad\"",
        ),
        (
            OperationError::operation_failed(anyhow::anyhow!("runtime failed")),
            StatusCode::INTERNAL_SERVER_ERROR,
            "operation_failed",
            "internal operation failed",
        ),
        (
            OperationError::operation_failed(anyhow::Error::new(
                crate::gateway::failures::AgentNotReady,
            )),
            StatusCode::INTERNAL_SERVER_ERROR,
            "operation_failed",
            "internal operation failed",
        ),
        (
            OperationError::operation_failed(anyhow::Error::new(
                crate::gateway::failures::ContainerNotFound::after_start(),
            )),
            StatusCode::INTERNAL_SERVER_ERROR,
            "operation_failed",
            "internal operation failed",
        ),
        (
            OperationError::operation_failed(anyhow::Error::new(
                crate::runtime::GatewayLabelError::Missing {
                    key: "io.aw-gateway.target".into(),
                },
            )),
            StatusCode::INTERNAL_SERVER_ERROR,
            "operation_failed",
            "internal operation failed",
        ),
    ];

    for (err, expected_status, expected_code, expected_message) in cases {
        let response = operation_error_response(err);
        let (status, body) = response_json(response).await;
        assert_eq!(status, expected_status);
        assert_eq!(body["ok"], false);
        assert_eq!(body["error"], expected_code);
        assert_eq!(body["message"], expected_message);
    }
}

#[tokio::test]
async fn operation_error_mapping_distinguishes_launch_var_from_unknown_launch() {
    let response = operation_error_response(OperationError::invalid_launch_variable(
        "unknown launch variable \"repo\"",
    ));
    let (status, body) = response_json(response).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_launch_var");

    let response =
        operation_error_response(OperationError::unknown_launch("unknown launch \"repo\""));
    let (status, body) = response_json(response).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"], "not_found");
}

#[test]
fn launch_show_and_run_use_separate_http_actions() {
    for (enabled, disabled) in [("launch", "launch-show"), ("launch-show", "launch")] {
        let cfg = toml::from_str(crate::gateway::DEFAULT_GATEWAY_CONFIG).unwrap();
        let state = test_state(cfg, &[enabled]);
        state.allow(enabled).unwrap();
        let err = state.allow(disabled).unwrap_err();
        assert!(matches!(err, OperationError::DisabledAction { .. }));
        assert_eq!(
            err.to_string(),
            format!("http action {disabled:?} is disabled")
        );
    }
}

#[tokio::test]
async fn router_exposes_declared_routes_without_aliases() {
    let cfg = toml::from_str(crate::gateway::DEFAULT_GATEWAY_CONFIG).unwrap();
    let app = router(test_state(cfg, &["targets"]));

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v2/workspaces/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v2/workspaces/remove")
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/v2/workspaces/statuses")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn run_wait_and_detach_routes_use_shared_operations() {
    let dir = tempfile::tempdir().unwrap();
    let fake_runtime = dir.path().join("runtime");
    let log = dir.path().join("runtime.log");
    write_fake_runtime(&fake_runtime, &fake_running_runtime_script(&log));
    let app = app_for_config(http_operation_config(&dir, &fake_runtime));

    let (status, body) = post_json(
        app.clone(),
        "/api/v2/workspaces/run",
        r#"{"command":["run-wait"],"mode":"wait","output":["stdout"]}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["ok"], true);
    assert_eq!(body["mode"], "wait");
    assert_eq!(body["exit_code"], 23);
    assert_eq!(body["stdout"], "captured stdout\n");
    assert!(body.get("stderr").is_none());

    let (status, body) = post_json(
        app.clone(),
        "/api/v2/workspaces/run",
        r#"{"command":["run-detach"],"mode":"detach"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(body["ok"], true);
    assert_eq!(body["mode"], "detach");
    assert_eq!(body["status"], "accepted");
    assert!(body["operation_id"].as_str().is_some());

    let (status, body) = post_json(
        app.clone(),
        "/api/v2/workspaces/run",
        r#"{"command":["run-detach"],"mode":"detach","output":["stdout"]}"#,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_output");

    let (status, body) = post_json(
        app,
        "/api/v2/workspaces/run",
        r#"{"command":["run-wait"],"output_format":{"stdout":5}}"#,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_request");
}

#[tokio::test]
async fn run_wait_disconnect_cancels_operation_and_runs_cleanup() {
    let dir = tempfile::tempdir().unwrap();
    let fake_runtime = dir.path().join("runtime");
    let log = dir.path().join("runtime.log");
    let parent_pid = dir.path().join("parent.pid");
    let child_pid = dir.path().join("child.pid");
    let cleanup_done = dir.path().join("cleanup.done");
    write_fake_runtime(
        &fake_runtime,
        &fake_long_running_wait_runtime_script(&log, &parent_pid, &child_pid, &cleanup_done),
    );
    let app = app_for_config(http_operation_config(&dir, &fake_runtime));
    let (addr, server) = serve_live_http_app(app).await;

    let mut stream = TcpStream::connect(addr).unwrap();
    let body = r#"{"command":["long-running"],"mode":"wait"}"#;
    write!(
        stream,
        "POST /api/v2/workspaces/run HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
        body.len(),
        body,
    )
    .unwrap();
    stream.flush().unwrap();

    wait_for_path(&parent_pid).await;
    drop(stream);
    wait_for_path(&cleanup_done).await;

    let log = std::fs::read_to_string(log).unwrap();
    assert!(log.contains("aw-gateway-exec-cleanup"), "{log}");
    server.abort();
}

#[tokio::test]
async fn run_wait_completion_preserves_status_codes_after_spawn() {
    let dir = tempfile::tempdir().unwrap();
    let fake_runtime = dir.path().join("runtime");
    let log = dir.path().join("runtime.log");
    write_fake_runtime(&fake_runtime, &fake_running_runtime_script(&log));
    let app = app_for_config(http_operation_config(&dir, &fake_runtime));

    let (status, body) = post_json(
        app.clone(),
        "/api/v2/workspaces/run",
        r#"{"command":["run-wait"],"mode":"wait","output":["stdout"]}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["exit_code"], 23);

    let (status, body) = post_json(
        app,
        "/api/v2/workspaces/launches/missing/run",
        r#"{"mode":"wait"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"], "not_found");
}

#[tokio::test]
async fn shutdown_rejects_late_waits_and_terminals() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = dir.path().join("runtime");
    let log = dir.path().join("runtime.log");
    write_fake_runtime(&runtime, &fake_running_runtime_script(&log));
    let cfg = GatewayConfig::load(&http_operation_config(&dir, &runtime)).unwrap();
    let state = test_state(cfg, &["run"]);
    let app = router(state.clone());
    state.workspaces.shutdown().await;

    for body in [
        r#"{"command":["run-wait"],"mode":"wait"}"#,
        r#"{"command":["sh"],"mode":"pty","terminal":{"cols":80,"rows":24}}"#,
    ] {
        let (status, response) = post_json(app.clone(), "/api/v2/workspaces/run", body).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{response}");
    }
    assert!(!log.exists());
    assert!(state.workspaces.cancel_waits.is_cancelled());
    assert!(state.workspaces.closing.is_cancelled());
}

#[tokio::test]
async fn full_wait_capacity_leaves_room_for_management_and_bounds_websockets() {
    let cfg = toml::from_str(crate::gateway::DEFAULT_GATEWAY_CONFIG).unwrap();
    let state = test_state(cfg, &["run", "targets"]);
    let ws = state.workspaces.clone();
    let app = router(state);
    let holds: Vec<_> = (0..32)
        .map(|_| ws.executions.acquire(&ws.closing).unwrap())
        .collect();
    let (status, body) = post_json(
        app.clone(),
        "/api/v2/workspaces/run",
        r#"{"command":["sleep","1"]}"#,
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body["error"], "capacity");
    assert_eq!(
        get_json(app, "/api/v2/workspaces/targets").await.0,
        StatusCode::OK
    );
    drop(holds);
    for slots in [&ws.sockets, &ws.terminals] {
        let held: Vec<_> = (0..64)
            .map(|_| slots.acquire(&ws.closing).unwrap())
            .collect();
        assert_eq!(
            slots.acquire(&ws.closing).unwrap_err().status,
            StatusCode::TOO_MANY_REQUESTS
        );
        drop(held);
        assert!(slots.acquire(&ws.closing).is_ok());
    }
}

#[tokio::test]
async fn late_pty_preparation_is_cleaned_up_without_issuing_a_ticket() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = dir.path().join("runtime");
    let log = dir.path().join("runtime.log");
    write_fake_runtime(&runtime, &fake_running_runtime_script(&log));
    let cfg = GatewayConfig::load(&http_operation_config(&dir, &runtime)).unwrap();
    let ws = Workspaces::default();
    let preparing = ws.prepare_pty(
        ContainerPtySize {
            cols: 80,
            rows: 24,
            pixel_height: 0,
            pixel_width: 0,
        },
        async {
            ws.closing.cancelled().await;
            prepare_run_execution_with_config(
                cfg,
                Some("default".into()),
                None,
                None,
                vec!["sh".into()],
                RuntimeContext::empty(),
            )
            .await
        },
    );
    let (response, _) = tokio::join!(biased; preparing, ws.shutdown());
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(ws.leases.lock().await.is_empty());
    assert!(!log.exists());
}

#[tokio::test]
async fn client_loss_during_remove_still_drains_runtime_cleanup() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = dir.path().join("runtime");
    let log = dir.path().join("runtime.log");
    let paused = dir.path().join("paused");
    let resume = dir.path().join("resume");
    let script = fake_running_runtime_script(&log).replace(
        "  stop)\n",
        &format!(
            "  stop)\n    touch {paused:?}\n    while [ -f {paused:?} ] && [ ! -f {resume:?} ]; do sleep 0.02; done\n"
        ),
    );
    write_fake_runtime(&runtime, &script);
    let cfg = GatewayConfig::load(&http_operation_config(&dir, &runtime)).unwrap();
    let state = test_state(cfg, &["remove"]);
    let ws = state.workspaces.clone();
    let request = tokio::spawn(post_json(router(state), "/api/v2/workspaces/remove", "{}"));
    wait_for_path(&paused).await;
    request.abort();
    let _ = request.await;
    let closing = ws.closing.clone();
    let shutdown = tokio::spawn(async move { ws.shutdown().await });
    closing.cancelled().await;
    assert!(!shutdown.is_finished());
    std::fs::write(resume, "").unwrap();
    tokio::time::timeout(Duration::from_secs(3), shutdown)
        .await
        .unwrap()
        .unwrap();
    assert!(log.with_extension("removed").exists());
}

#[tokio::test(start_paused = true)]
async fn wait_shutdown_cancels_active_waits_after_grace() {
    let ws = Workspaces::default();
    let active = ws.executions.acquire(&ws.closing).unwrap();
    let token = ws.cancel_waits.child_token();
    let server = ws.clone();
    let shutdown_task = tokio::spawn(async move { server.shutdown().await });
    ws.closing.cancelled().await;
    // The drain has queued for all the permits. A late request should see
    // shutdown even while a command is still using its grace period.
    let late = ws.executions.acquire(&ws.closing).unwrap_err();
    assert_eq!(late.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(late.code, ErrorCode::Unavailable);
    assert!(!token.is_cancelled());
    tokio::time::advance(WAIT_SHUTDOWN_GRACE).await;
    tokio::time::timeout(Duration::from_secs(1), token.cancelled())
        .await
        .expect("shutdown did not cancel active wait token");
    drop(active);
    tokio::time::timeout(Duration::from_secs(1), shutdown_task)
        .await
        .expect("shutdown wait did not finish")
        .expect("shutdown task failed");
}

#[tokio::test]
async fn run_wait_can_project_stdout_as_json() {
    let dir = tempfile::tempdir().unwrap();
    let fake_runtime = dir.path().join("runtime");
    let log = dir.path().join("runtime.log");
    write_fake_runtime(&fake_runtime, &fake_running_runtime_script(&log));
    let app = app_for_config(http_operation_config(&dir, &fake_runtime));

    let (status, body) = post_json(
        app,
        "/api/v2/workspaces/run",
        r#"{"command":["json-output"],"mode":"wait","output":["stdout"],"output_format":{"stdout":"json"}}"#,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["ok"], true);
    assert_eq!(body["mode"], "wait");
    assert_eq!(body["exit_code"], 0);
    assert_eq!(body["stdout_json"]["ok"], true);
    assert_eq!(body["stdout_json"]["nested"]["value"], 42);
    assert_eq!(body["stdout_json"]["items"], serde_json::json!(["a", "b"]));
    assert!(body.get("stdout").is_none());
    assert!(body.get("output_errors").is_none());
}

#[tokio::test]
async fn run_wait_json_projection_failure_preserves_raw_output() {
    let dir = tempfile::tempdir().unwrap();
    let fake_runtime = dir.path().join("runtime");
    let log = dir.path().join("runtime.log");
    write_fake_runtime(&fake_runtime, &fake_running_runtime_script(&log));
    let app = app_for_config(http_operation_config(&dir, &fake_runtime));

    let (status, body) = post_json(
        app,
        "/api/v2/workspaces/run",
        r#"{"command":["invalid-json-output"],"mode":"wait","output":["stdout","stderr"],"output_format":{"stdout":"json"}}"#,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["ok"], true);
    assert_eq!(body["mode"], "wait");
    assert_eq!(body["exit_code"], 7);
    assert_eq!(body["stdout"], "not-json");
    assert_eq!(body["stderr"], "stderr-note");
    assert!(body.get("stdout_json").is_none());
    assert_eq!(body["output_errors"]["stdout"]["format"], "json");
    assert_eq!(body["output_errors"]["stdout"]["code"], "invalid_json");
}

#[tokio::test]
async fn stop_and_remove_routes_use_shared_operations() {
    let dir = tempfile::tempdir().unwrap();
    let fake_runtime = dir.path().join("runtime");
    let log = dir.path().join("runtime.log");
    write_fake_runtime(&fake_runtime, &fake_running_runtime_script(&log));
    let app = app_for_config(http_operation_config(&dir, &fake_runtime));

    let (status, body) = post_json(
        app.clone(),
        "/api/v2/workspaces/stop",
        r#"{"target":"default"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["ok"], true);
    assert_eq!(body["data"]["container"], "ubuntu-dev");
    assert_eq!(body["data"]["stopped"], true);

    let (status, body) =
        post_json(app, "/api/v2/workspaces/remove", r#"{"target":"default"}"#).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["ok"], true);
    assert_eq!(body["data"]["container"], "ubuntu-dev");
    assert_eq!(body["data"]["removed"], true);

    let log = std::fs::read_to_string(log).unwrap();
    assert!(log.contains("stop id"), "{log}");
    assert!(log.contains("rm id"), "{log}");
}

#[tokio::test]
async fn launch_wait_and_detach_routes_use_shared_operations() {
    let dir = tempfile::tempdir().unwrap();
    let fake_runtime = dir.path().join("runtime");
    let log = dir.path().join("runtime.log");
    write_fake_runtime(&fake_runtime, &fake_running_runtime_script(&log));
    let app = app_for_config(http_operation_config(&dir, &fake_runtime));

    let (status, body) = post_json(
        app.clone(),
        "/api/v2/workspaces/launches/echo/run",
        r#"{"mode":"wait","output":["stderr"]}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["ok"], true);
    assert_eq!(body["mode"], "wait");
    assert_eq!(body["exit_code"], 23);
    assert!(body.get("stdout").is_none());
    assert_eq!(body["stderr"], "captured stderr\n");

    let (status, body) = post_json(
        app,
        "/api/v2/workspaces/launches/echo/run",
        r#"{"mode":"detach"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(body["ok"], true);
    assert_eq!(body["mode"], "detach");
    assert_eq!(body["status"], "accepted");
    assert!(body["operation_id"].as_str().is_some());
}

#[tokio::test]
async fn run_pty_creates_attach_lease_without_running_final_exec() {
    let dir = tempfile::tempdir().unwrap();
    let fake_runtime = dir.path().join("runtime");
    let log = dir.path().join("runtime.log");
    write_fake_runtime(&fake_runtime, &fake_running_runtime_script(&log));
    let app = app_for_config(http_operation_config(&dir, &fake_runtime));

    let (status, body) = post_json(
        app,
        "/api/v2/workspaces/run",
        r#"{"command":["bash","-lc","exec bash"],"mode":"pty","terminal":{"cols":120,"rows":34,"cell_width_px":9,"cell_height_px":18}}"#,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["ok"], true);
    assert_eq!(body["mode"], "pty");
    assert_eq!(body["status"], "prepared");
    assert!(body["pty_id"].as_str().unwrap().starts_with("pty_"));
    assert!(body["attach_token"].as_str().unwrap().starts_with("awpt_"));
    assert_eq!(
        body["attach_url"].as_str().unwrap(),
        format!(
            "/api/v2/workspaces/pty/{}",
            body["pty_id"].as_str().unwrap()
        )
    );
    assert!(
        !log.exists(),
        "final exec should not run before websocket attach"
    );
}

#[tokio::test]
async fn run_pty_uses_server_config_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let fake_runtime = dir.path().join("runtime");
    let log = dir.path().join("runtime.log");
    write_fake_runtime(&fake_runtime, &fake_running_runtime_script(&log));
    let config = http_operation_config(&dir, &fake_runtime);
    let app = app_for_config(config.clone());
    std::fs::write(&config, "this is not valid toml").unwrap();

    let (status, body) = post_json(
        app,
        "/api/v2/workspaces/run",
        r#"{"command":["bash"],"mode":"pty","terminal":{"cols":80,"rows":24}}"#,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["mode"], "pty");
}

#[tokio::test]
async fn launch_pty_creates_attach_lease() {
    let dir = tempfile::tempdir().unwrap();
    let fake_runtime = dir.path().join("runtime");
    let log = dir.path().join("runtime.log");
    write_fake_runtime(&fake_runtime, &fake_running_runtime_script(&log));
    let app = app_for_config(http_operation_config(&dir, &fake_runtime));

    let (status, body) = post_json(
        app,
        "/api/v2/workspaces/launches/echo/run",
        r#"{"mode":"pty","terminal":{"cols":100,"rows":30}}"#,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["ok"], true);
    assert_eq!(body["mode"], "pty");
    assert!(body["pty_id"].as_str().unwrap().starts_with("pty_"));
    assert!(body["attach_token"].as_str().unwrap().starts_with("awpt_"));
}

#[tokio::test]
async fn launch_detail_reports_ephemeral_target_mode_without_container() {
    let dir = tempfile::tempdir().unwrap();
    let fake_runtime = dir.path().join("runtime");
    write_fake_runtime(
        &fake_runtime,
        &fake_running_runtime_script(&dir.path().join("runtime.log")),
    );
    let config = dir.path().join("gateway.toml");
    std::fs::write(
        &config,
        format!(
            r#"
schema_version = "1"


[runtime]
type = "podman"
program = "{program}"

[target_defaults.container_agent]
enabled = false

[targets.default]
image = "ubuntu/dev"
mode = "ephemeral"
ephemeral_name = "worker-{{session_id}}"
stop_when_idle = true

[launches.ephemeral]
target = "default"
command = ["launch-command"]
"#,
            program = fake_runtime.display(),
        ),
    )
    .unwrap();
    let app = app_for_config(config);

    let (status, body) = get_json(app, "/api/v2/workspaces/launches/ephemeral").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["target_mode"], "ephemeral");
    assert!(body["data"].get("target_container").is_none());
}

#[tokio::test]
async fn pty_mode_rejects_output_options_and_requires_terminal() {
    let dir = tempfile::tempdir().unwrap();
    let fake_runtime = dir.path().join("runtime");
    let log = dir.path().join("runtime.log");
    write_fake_runtime(&fake_runtime, &fake_running_runtime_script(&log));
    let app = app_for_config(http_operation_config(&dir, &fake_runtime));

    let (status, body) = post_json(
        app.clone(),
        "/api/v2/workspaces/run",
        r#"{"command":["x"],"mode":"pty","output":["stdout"],"terminal":{"cols":80,"rows":24}}"#,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_output");

    let (status, body) = post_json(
        app.clone(),
        "/api/v2/workspaces/run",
        r#"{"command":["x"],"mode":"pty","output_format":{"stdout":"json"},"terminal":{"cols":80,"rows":24}}"#,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_output");

    let (status, body) = post_json(
        app,
        "/api/v2/workspaces/run",
        r#"{"command":["x"],"mode":"pty"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_request");
}

#[tokio::test]
async fn websocket_attach_authenticates_starts_pty_and_streams_output() {
    let dir = tempfile::tempdir().unwrap();
    let fake_runtime = dir.path().join("runtime");
    let log = dir.path().join("runtime.log");
    write_fake_runtime(&fake_runtime, &fake_running_runtime_script(&log));
    let app = app_for_config(http_operation_config(&dir, &fake_runtime));

    let (status, body) = post_json(
        app.clone(),
        "/api/v2/workspaces/run",
        r#"{"command":["printf","hello"],"mode":"pty","terminal":{"cols":80,"rows":24}}"#,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let pty_id = body["pty_id"].as_str().unwrap().to_string();
    let attach_token = body["attach_token"].as_str().unwrap().to_string();

    let (base, server) = serve_live_app(app).await;
    let (mut ws, _) =
        tokio_tungstenite::connect_async(format!("{base}/api/v2/workspaces/pty/{pty_id}"))
            .await
            .unwrap();
    ws.send(WsMessage::Text(
        serde_json::json!({"type":"auth","token":attach_token})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();

    let ready = ws.next().await.unwrap().unwrap();
    let WsMessage::Text(ready) = ready else {
        panic!("expected ready text frame, got {ready:?}");
    };
    let ready: serde_json::Value = serde_json::from_str(&ready).unwrap();
    assert_eq!(ready["type"], "ready");
    assert_eq!(ready["target"], "default");
    assert_eq!(ready["target_mode"], "fixed");

    let mut output = Vec::new();
    let mut exit = None;
    while let Some(message) = ws.next().await {
        match message.unwrap() {
            WsMessage::Binary(bytes) => output.extend_from_slice(&bytes),
            WsMessage::Text(text) => {
                let value: serde_json::Value = serde_json::from_str(&text).unwrap();
                if value["type"] == "exit" {
                    exit = Some(value);
                    break;
                }
            }
            WsMessage::Close(_) => break,
            _ => {}
        }
    }
    let output = String::from_utf8_lossy(&output);
    assert!(output.contains("captured stdout"), "{output}");
    assert!(output.contains("captured stderr"), "{output}");
    assert_eq!(exit.unwrap()["exit_code"], 23);

    server.abort();
}

#[tokio::test]
async fn websocket_close_control_terminates_running_pty_exec() {
    let dir = tempfile::tempdir().unwrap();
    let fake_runtime = dir.path().join("runtime");
    let log = dir.path().join("runtime.log");
    let parent_pid = dir.path().join("parent.pid");
    let child_pid = dir.path().join("child.pid");
    let child_done = dir.path().join("child.done");
    write_fake_runtime(
        &fake_runtime,
        &fake_long_running_pty_runtime_script(&log, &parent_pid, &child_pid, &child_done),
    );
    let app = app_for_config(http_operation_config(&dir, &fake_runtime));

    let (status, body) = post_json(
        app.clone(),
        "/api/v2/workspaces/run",
        r#"{"command":["bash"],"mode":"pty","terminal":{"cols":80,"rows":24}}"#,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let pty_id = body["pty_id"].as_str().unwrap().to_string();
    let attach_token = body["attach_token"].as_str().unwrap().to_string();

    let (base, server) = serve_live_app(app).await;
    let (mut ws, _) =
        tokio_tungstenite::connect_async(format!("{base}/api/v2/workspaces/pty/{pty_id}"))
            .await
            .unwrap();
    ws.send(WsMessage::Text(
        serde_json::json!({"type":"auth","token":attach_token})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();

    let ready = ws.next().await.unwrap().unwrap();
    assert!(matches!(ready, WsMessage::Text(_)));
    wait_for_path(&child_pid).await;
    let child_pid = read_pid(&child_pid);
    assert!(process_is_alive(child_pid));

    ws.send(WsMessage::Text(
        serde_json::json!({"type":"close"}).to_string().into(),
    ))
    .await
    .unwrap();
    drop(ws);

    wait_for_process_exit(child_pid, &child_done).await;
    server.abort();
}

#[tokio::test]
async fn websocket_disconnect_terminates_running_pty_exec() {
    let dir = tempfile::tempdir().unwrap();
    let fake_runtime = dir.path().join("runtime");
    let log = dir.path().join("runtime.log");
    let parent_pid = dir.path().join("parent.pid");
    let child_pid = dir.path().join("child.pid");
    let child_done = dir.path().join("child.done");
    write_fake_runtime(
        &fake_runtime,
        &fake_long_running_pty_runtime_script(&log, &parent_pid, &child_pid, &child_done),
    );
    let app = app_for_config(http_operation_config(&dir, &fake_runtime));

    let (status, body) = post_json(
        app.clone(),
        "/api/v2/workspaces/run",
        r#"{"command":["bash"],"mode":"pty","terminal":{"cols":80,"rows":24}}"#,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let pty_id = body["pty_id"].as_str().unwrap().to_string();
    let attach_token = body["attach_token"].as_str().unwrap().to_string();

    let (base, server) = serve_live_app(app).await;
    let (mut ws, _) =
        tokio_tungstenite::connect_async(format!("{base}/api/v2/workspaces/pty/{pty_id}"))
            .await
            .unwrap();
    ws.send(WsMessage::Text(
        serde_json::json!({"type":"auth","token":attach_token})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();

    let ready = ws.next().await.unwrap().unwrap();
    assert!(matches!(ready, WsMessage::Text(_)));
    wait_for_path(&child_pid).await;
    let child_pid = read_pid(&child_pid);
    assert!(process_is_alive(child_pid));

    drop(ws);

    wait_for_process_exit(child_pid, &child_done).await;
    server.abort();
}

#[tokio::test]
async fn websocket_failed_auth_does_not_consume_lease() {
    let dir = tempfile::tempdir().unwrap();
    let fake_runtime = dir.path().join("runtime");
    let log = dir.path().join("runtime.log");
    write_fake_runtime(&fake_runtime, &fake_running_runtime_script(&log));
    let app = app_for_config(http_operation_config(&dir, &fake_runtime));

    let (status, body) = post_json(
        app.clone(),
        "/api/v2/workspaces/run",
        r#"{"command":["printf","hello"],"mode":"pty","terminal":{"cols":80,"rows":24}}"#,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let pty_id = body["pty_id"].as_str().unwrap().to_string();
    let attach_token = body["attach_token"].as_str().unwrap().to_string();

    let (base, server) = serve_live_app(app).await;
    let (mut bad_ws, _) =
        tokio_tungstenite::connect_async(format!("{base}/api/v2/workspaces/pty/{pty_id}"))
            .await
            .unwrap();
    bad_ws
        .send(WsMessage::Text(
            serde_json::json!({"type":"auth","token":"wrong"})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let error = bad_ws.next().await.unwrap().unwrap();
    let WsMessage::Text(error) = error else {
        panic!("expected error frame, got {error:?}");
    };
    let error: serde_json::Value = serde_json::from_str(&error).unwrap();
    assert_eq!(error["type"], "error");
    assert_eq!(error["code"], "unauthorized");

    let (mut ws, _) =
        tokio_tungstenite::connect_async(format!("{base}/api/v2/workspaces/pty/{pty_id}"))
            .await
            .unwrap();
    ws.send(WsMessage::Text(
        serde_json::json!({"type":"auth","token":attach_token})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let ready = ws.next().await.unwrap().unwrap();
    let WsMessage::Text(ready) = ready else {
        panic!("expected ready text frame, got {ready:?}");
    };
    let ready: serde_json::Value = serde_json::from_str(&ready).unwrap();
    assert_eq!(ready["type"], "ready");

    server.abort();
}

#[tokio::test]
async fn launch_route_renders_typed_json_vars_into_steps_and_final_exec() {
    let dir = tempfile::tempdir().unwrap();
    let fake_runtime = dir.path().join("runtime");
    let log = dir.path().join("runtime.log");
    write_fake_runtime(&fake_runtime, &fake_running_runtime_script(&log));
    let app = app_for_config(http_operation_config(&dir, &fake_runtime));

    let (status, body) = post_json(
            app.clone(),
            "/api/v2/workspaces/launches/typed/run",
            r#"{"vars":{"repo":"alpha","mode":"safe","debug":true,"count":3,"ratio":1.5},"mode":"wait"}"#,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["ok"], true);

    let log = std::fs::read_to_string(&log).unwrap();
    assert!(log.contains("--workdir /step-safe-3"), "{log}");
    assert!(log.contains("--env STEP_DEBUG"), "{log}");
    assert!(log.contains("--env STEP_REPO"), "{log}");
    assert!(log.contains("--env STEP_RATIO"), "{log}");
    assert!(log.contains("ubuntu-dev step-command alpha 3 1.5"), "{log}");
    assert!(log.contains("--workdir /repo-alpha-3"), "{log}");
    assert!(log.contains("--env COUNT"), "{log}");
    assert!(log.contains("--env DEBUG"), "{log}");
    assert!(log.contains("--env MODE"), "{log}");
    assert!(log.contains("--env RATIO"), "{log}");
    assert!(log.contains("--env REPO"), "{log}");
    assert!(log.contains("aw-gateway-exec"), "{log}");
    assert!(
        log.contains("launch-command alpha safe true 3 1.5"),
        "{log}"
    );
    assert!(log.contains("aw-gateway-exec-rm"), "{log}");

    let (status, body) = post_json(
        app,
        "/api/v2/workspaces/launches/typed/run",
        r#"{"vars":{"repo":"alpha","mode":"bad","debug":true,"count":3}}"#,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_launch_var");
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("invalid enum launch variable \"mode\""),
        "{body}"
    );
}

#[tokio::test]
async fn launch_route_splices_passthrough_args() {
    let dir = tempfile::tempdir().unwrap();
    let fake_runtime = dir.path().join("runtime");
    let log = dir.path().join("runtime.log");
    write_fake_runtime(&fake_runtime, &fake_running_runtime_script(&log));
    let app = app_for_config(http_operation_config(&dir, &fake_runtime));

    let (status, body) = post_json(
        app,
        "/api/v2/workspaces/launches/args/run",
        r#"{"args":["--skill","fresh-eyes","review this"],"mode":"wait"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["ok"], true);

    let log = std::fs::read_to_string(&log).unwrap();
    assert!(log.contains("aw-gateway-exec"), "{log}");
    assert!(
        log.contains("launch-command before --skill fresh-eyes review this after"),
        "{log}"
    );
    assert!(log.contains("aw-gateway-exec-rm"), "{log}");
}

#[tokio::test]
async fn launch_route_rejects_disallowed_args_with_typed_error() {
    let dir = tempfile::tempdir().unwrap();
    let fake_runtime = dir.path().join("runtime");
    let log = dir.path().join("runtime.log");
    write_fake_runtime(&fake_runtime, &fake_running_runtime_script(&log));
    let app = app_for_config(http_operation_config(&dir, &fake_runtime));

    let (status, body) = post_json(
        app,
        "/api/v2/workspaces/launches/echo/run",
        r#"{"args":["--skill","fresh-eyes"],"mode":"wait"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_launch_args");
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("does not allow passthrough args"),
        "{body}"
    );
    assert!(!log.exists());
}

#[tokio::test]
async fn metadata_routes_return_data_envelopes() {
    let dir = tempfile::tempdir().unwrap();
    let fake_runtime = dir.path().join("runtime");
    let log = dir.path().join("runtime.log");
    write_fake_runtime(&fake_runtime, &fake_running_runtime_script(&log));
    let app = app_for_config(http_operation_config(&dir, &fake_runtime));

    let (status, body) = get_json(app.clone(), "/api/v2/workspaces/status?target=default").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ok"], true);
    assert_eq!(body["data"]["target"], "default");

    let (status, body) = get_json(app.clone(), "/api/v2/workspaces/status/all").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ok"], true);
    assert_eq!(body["data"][0]["target"], "default");

    let (status, body) = get_json(app.clone(), "/api/v2/workspaces/targets").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ok"], true);
    assert_eq!(body["data"][0]["target"], "default");

    let (status, body) = post_json(
        app.clone(),
        "/api/v2/workspaces/up",
        r#"{"target":"default"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ok"], true);
    assert_eq!(body["data"]["target"], "default");

    let (status, body) = get_json(app.clone(), "/api/v2/workspaces/launches").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ok"], true);
    let launches = body["data"].as_array().unwrap();
    assert!(
        launches
            .iter()
            .any(|entry| { entry["name"] == "args" && entry["allow_args"] == true })
    );
    assert!(
        launches
            .iter()
            .any(|entry| { entry["name"] == "echo" && entry["allow_args"] == false })
    );

    let (status, body) = get_json(app, "/api/v2/workspaces/launches/echo").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ok"], true);
    assert_eq!(body["data"]["name"], "echo");
    assert_eq!(body["data"]["target_mode"], "fixed");
    assert_eq!(body["data"]["target_container"], "ubuntu-dev");
    assert_eq!(body["data"]["allow_args"], false);
    assert_eq!(body["data"]["command"][0], "launch-command");
}

#[tokio::test]
async fn status_all_accepts_required_context_from_flattened_query() {
    let dir = tempfile::tempdir().unwrap();
    let fake_runtime = dir.path().join("runtime");
    let log = dir.path().join("runtime.log");
    write_fake_runtime(&fake_runtime, &fake_running_runtime_script(&log));
    let config = dir.path().join("gateway.toml");
    std::fs::write(
        &config,
        format!(
            r#"
schema_version = "1"


[runtime]
type = "podman"
program = "{program}"

[context_vars.tenant]
required = true

[target_defaults.workspace]
path = "{workspace}"
state_dir = ".aw-gateway"
cleanup = "never"

[target_defaults.container_agent]
enabled = false

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "ubuntu-dev-{{context.tenant}}"
stop_when_idle = false
"#,
            program = fake_runtime.display(),
            workspace = dir.path().join("workspace").display()
        ),
    )
    .unwrap();
    let app = app_for_config(config);

    let (status, body) = get_json(app.clone(), "/api/v2/workspaces/status/all").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("missing required context key")
    );

    let (status, body) = get_json(app, "/api/v2/workspaces/status/all?context.tenant=acme").await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn unknown_launch_route_returns_not_found_json_error() {
    let dir = tempfile::tempdir().unwrap();
    let fake_runtime = dir.path().join("runtime");
    let log = dir.path().join("runtime.log");
    write_fake_runtime(&fake_runtime, &fake_running_runtime_script(&log));
    let app = app_for_config(http_operation_config(&dir, &fake_runtime));

    let (status, body) = get_json(app, "/api/v2/workspaces/launches/missing").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["ok"], false);
    assert_eq!(body["error"], "not_found");
    assert_eq!(body["message"], "unknown launch \"missing\"");
}

#[tokio::test]
async fn malformed_json_mode_output_and_launch_var_errors_are_stable() {
    let dir = tempfile::tempdir().unwrap();
    let fake_runtime = dir.path().join("runtime");
    let log = dir.path().join("runtime.log");
    write_fake_runtime(&fake_runtime, &fake_running_runtime_script(&log));
    let app = app_for_config(http_operation_config(&dir, &fake_runtime));

    let (status, body) =
        post_json(app.clone(), "/api/v2/workspaces/run", r#"{"command":["x"]"#).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_request");

    let (status, body) = post_json(
        app.clone(),
        "/api/v2/workspaces/run",
        r#"{"command":["x"],"mode":"stream"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_mode");

    let (status, body) = post_json(
        app.clone(),
        "/api/v2/workspaces/run",
        r#"{"command":["x"],"output":["stdout","stdout"]}"#,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_output");

    let (status, body) = post_json(
        app.clone(),
        "/api/v2/workspaces/run",
        r#"{"command":["x"],"output":[]}"#,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_output");

    let (status, body) = post_json(
        app.clone(),
        "/api/v2/workspaces/launches/echo/run",
        r#"{"vars":{"bogus":1}}"#,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_launch_var");

    let (status, body) = post_json(
        app,
        "/api/v2/workspaces/launches/echo/run",
        r#"{"vars":{"repo":null}}"#,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_launch_var");
}

#[tokio::test]
async fn status_shape_can_be_wrapped_in_data_envelope() {
    let status = GatewayStatus {
        resource_report: None,
        host_socket_exposures: Vec::new(),
        target: "default".into(),
        session_id: None,
        launch: None,
        mode: "fixed".into(),
        user: "alice".into(),
        image: "ubuntu/dev".into(),
        access: "ssh".into(),
        container: Some("ubuntu-dev".into()),
        context: BTreeMap::new(),
        container_pid: Some(123),
        active_sessions: 0,
        sessions: Vec::new(),
        agent_ready: true,
        ssh_socket: Some(PathBuf::from("/tmp/ssh.sock")),
        ssh_tcp: None,
        local_ssh: None,
        status: "ready".into(),
        agent: Some(Box::new(crate::agent_control::AgentStatus {
            start_held: false,
            ready: true,
            version: "0.2.0".into(),
            services: Vec::new(),
            ssh_bridge: crate::agent_control::BridgeStatus {
                enabled: true,
                ready: true,
                active_streams: 0,
                active_sessions: 0,
            },
            access_flow_relay: None,
            idle_cleanup: Some(crate::agent_control::IdleCleanupStatus {
                owner: "agent".into(),
                action: "exit_container".into(),
                state: crate::agent_control::IdleStateName::IdlePending,
                idle_for_ms: None,
                preserve: false,
                preserve_reason: None,
                matched_processes: Vec::new(),
                last_reap_result: None,
            }),
            shutting_down: false,
        })),
    };
    let response = success_data(status);
    let (status, body) = response_json(response).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ok"], true);
    assert_eq!(body["data"]["agent"]["ready"], true);
    assert_eq!(body["data"]["agent"]["ssh_bridge"]["enabled"], true);
    assert_eq!(body["data"]["agent"]["ssh_bridge"]["ready"], true);
    assert_eq!(
        body["data"]["agent"]["idle_cleanup"]["state"],
        "idle_pending"
    );
}

#[tokio::test]
async fn managed_limits_are_enforced_but_not_exposed_by_http() {
    let dir = tempfile::tempdir().unwrap();
    let engine = dir.path().join("runtime");
    let config = http_operation_config(&dir, &engine);
    let cfg = std::fs::read_to_string(&config).unwrap();
    std::fs::write(
        &config,
        cfg + r#"
[targets.default.resources]
cpu_limit = "{var.cores}"
[targets.default.vars.cores]
type = "enum"
values = ["1", "2"]
required = true
"#,
    )
    .unwrap();
    let script = fake_running_runtime_script(&dir.path().join("log"))
        .replace(
            r#""io.aw-gateway.gateway":"true""#,
            r#""io.aw-gateway.gateway":"true","io.aw-gateway.resources":"1:2000:-:cores:-""#,
        )
        .replace(
            r#""Config":{"Labels""#,
            r#""HostConfig":{"CgroupManager":"systemd","NanoCpus":2000000000},"Config":{"Labels""#,
        );
    write_fake_runtime(&engine, &script);
    let app = app_for_config(config);
    for (status, body) in [
        get_json(app.clone(), "/api/v2/workspaces/targets").await,
        get_json(app.clone(), "/api/v2/workspaces/status?target=default").await,
        get_json(app.clone(), "/api/v2/workspaces/status/all").await,
        post_json(
            app.clone(),
            "/api/v2/workspaces/up",
            r#"{"target":"default"}"#,
        )
        .await,
    ] {
        assert_eq!(status, StatusCode::OK, "{body}");
        let row = body["data"].get(0).unwrap_or(&body["data"]);
        assert_eq!(row["target"], "default");
        for key in [
            "vars",
            "resource_vars",
            "resources",
            "target_vars",
            "resource_error",
        ] {
            assert!(row.get(key).is_none(), "{body}");
        }
    }
    write_fake_runtime(&engine, &script.replace("2000000000", "0"));
    let (status, body) = post_json(app, "/api/v2/workspaces/up", r#"{"target":"default"}"#).await;
    assert!(!status.is_success(), "{body}");
}
