use super::*;
use std::os::unix::fs::symlink;

#[test]
fn bundled_helper_uses_real_executable_and_fails_closed_on_invalid_paths() {
    let f = Fixture::new();
    let prefix = f.path("moved package");
    let gateway = prefix.join("bin/aw-gateway");
    fs::create_dir_all(gateway.parent().unwrap()).unwrap();
    test_support::write_executable_fixture(
        &gateway,
        fs::read(assert_cmd::cargo::cargo_bin!("aw-gateway")).unwrap(),
    );
    let alias = f.path("gateway-link");
    symlink(&gateway, &alias).unwrap();
    let up = || {
        let mut command = f.command_at(&alias, UP);
        command.arg("--json");
        f.check(command, vec![])
    };
    let old = format!("helper = {:?}", f.path("helper").canonicalize().unwrap());
    f.change(&old, "");
    assert_eq!(parse(up().failure())["reason"], "helper_missing");

    let bundle = prefix.join("lib/aw-gateway/modal");
    let python = bundle.join("python/install/bin/python3.12");
    let entry = bundle.join("bin/main.py");
    for name in [
        "lib/aw_modal_helper/__init__.py",
        "lib/wheels/modal/__init__.py",
        "bin/main.py",
    ] {
        let file = bundle.join(name);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, "").unwrap();
    }
    fs::create_dir_all(python.parent().unwrap()).unwrap();
    symlink(f.path("helper"), &python).unwrap();
    assert_eq!(parse(up().failure())["reason"], "helper_untrusted");
    fs::remove_file(&python).unwrap();
    // The fixture stands in for the interpreter and checks the exact invocation.
    let script = format!(
        "#!/bin/sh\n[ \"$#\" = 2 ] && [ \"$1\" = -IBS ] && [ \"$2\" = {:?} ] || exit 1\nexec {:?}\n",
        entry.canonicalize().unwrap(),
        f.path("helper"),
    );
    test_support::write_executable_fixture(&python, script.as_bytes());
    fs::set_permissions(&entry, fs::Permissions::from_mode(0o664)).unwrap();
    assert_eq!(parse(up().failure())["reason"], "helper_untrusted");
    fs::set_permissions(&entry, fs::Permissions::from_mode(0o644)).unwrap();

    f.change("[modal]", "[modal]\nhelper = \"/missing/helper\"");
    assert_eq!(parse(up().failure())["reason"], "helper_untrusted");
    assert!(f.events("issued-create").is_empty());
    f.change("helper = \"/missing/helper\"", "");
    up().success();
    assert_eq!(f.events("issued-create").len(), 1);
    f.change(
        "[modal]",
        &format!(
            r#"
[targets.default]
image = "local/example"
mode = "fixed"
name = "mixed"
container_mounts = [{{ source = {prefix:?}, target = "/input", mode = "ro" }}]
[modal]"#
        ),
    );
    assert_eq!(parse(up().failure())["reason"], "mount_overlap");
    f.check(f.command_at(&alias, STOP), vec![]).success();
}

// On Linux, current_exe() returns a path ending in " (deleted)" after an
// atomic replacement. The first request can arrive after the upgrade.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn replacing_gateway_before_first_http_up_keeps_mixed_config_usable() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    let f = Fixture::new();
    let gateway = f.path("bin/aw-gateway");
    fs::create_dir(f.path("bin")).unwrap();
    fs::create_dir(f.path("guest")).unwrap();
    test_support::write_executable_fixture(
        &gateway,
        fs::read(assert_cmd::cargo::cargo_bin!("aw-gateway")).unwrap(),
    );
    let address = std::net::SocketAddr::from(([127, 0, 0, 1], free_port()));
    f.change(
        "[modal]",
        &format!(
            r#"
[http]
listen = "{address}"
max_sessions = 2
idle_timeout = "30s"
max_lifetime = "5m"
command_timeout = "1m"
[http.callers.operator]
workspace_targets = ["default"]
workspace_actions = ["up"]
max_sessions = 1
token_hashes = ["14a4a15ebe4559b69708ced6f8e4db20afb434dd506e6ea258e0c16ef71f2ef6"]

[runtime]
type = "podman"
program = "{}/tests/fixtures/reconcile-runtime.py"

[targets.default]
image = "test/worker"
mode = "fixed"
name = "worker"
access.method = "runtime_exec"
container_agent.enabled = false
workspace.path = {:?}
stop_when_idle = false
[modal]"#,
            env!("CARGO_MANIFEST_DIR"),
            f.path("work")
        ),
    );
    // Listener context belongs to logging. Workspace requests have their own context.
    f.change(
        &format!("{:?}", f.path("logs")),
        &format!("{:?}", f.path("logs/{context.tenant}")),
    );
    let mut command = f.command_at(&gateway, &["--context", "tenant=ops", "http"]);
    command
        .env("AW_GATEWAY_FIXTURE_ROOT", f.path(""))
        .env("AW_GATEWAY_FIXTURE_RUNTIME", "podman");
    let mut server = tokio::process::Command::from(command)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let response = tokio::time::timeout(WAIT, async {
        let mut socket = loop {
            assert!(server.try_wait().unwrap().is_none());
            if let Ok(socket) = TcpStream::connect(address).await {
                break socket;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        fs::remove_file(gateway).unwrap();
        let body = r#"{"target":"default"}"#;
        let request = format!("POST /api/v2/workspaces/up HTTP/1.1\r\nAuthorization: Bearer bundle-key\r\nHost: {address}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len());
        socket.write_all(request.as_bytes()).await.unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).await.unwrap();
        response
    }).await.unwrap();
    server.kill().await.unwrap();
    assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
    assert!(f.path("container").is_file());
    assert!(f.path("logs/ops").is_dir());
}
