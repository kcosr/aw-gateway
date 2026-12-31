use super::*;
use serde_json::{Value, json};
use std::io::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};

fn start_order_runtime(dir: &tempfile::TempDir, running: Option<bool>) -> Runtime {
    let program = dir.path().join("runtime");
    let state = dir.path().join("running");
    if let Some(running) = running {
        std::fs::write(&state, running.to_string()).unwrap();
    }
    let runtime = test_runtime(dir, program.clone(), |cfg| {
        cfg.target_defaults.container_agent = Some(crate::config::ContainerAgentConfigInput {
            start_services_after_post_start_host: Some(true),
            ..Default::default()
        });
        cfg.target_defaults.remove_on_stop = Some(true);
    });
    write_fake_runtime(
        &program,
        &format!(
            r#"#!/bin/sh
case "$1" in
    container)
        if [ "$2" = exists ]; then test -f '{state}'; exit $?; fi
        [ "$2" = inspect ] || exit 2
        if [ ! -f '{state}' ]; then
            echo '[]'
            echo "Error: no such container \"$4\"" >&2
            exit 125
        fi
        running=$(cat '{state}')
        cat <<JSON
[{{"Id":"id","Name":"ubuntu-dev","State":{{"Running":$running,"Pid":123}},"Config":{{"Labels":{labels}}}}}]
JSON
        ;;
    run|start) echo true > '{state}' ;;
    stop) echo false > '{state}' ;;
    rm) rm '{state}' ;;
esac
"#,
            state = state.display(),
            labels = serde_json::to_string(&runtime.validation_labels()).unwrap()
        ),
    );
    runtime
}

fn post_start(name: &str, command: Vec<String>) -> crate::config::LifecycleStep {
    crate::config::LifecycleStep {
        phase: LifecyclePhase::PostStartHost,
        name: name.into(),
        required: true,
        command,
        timeout: None,
    }
}

fn serve_held_agent(runtime: &Runtime, log: PathBuf) -> tokio::task::JoinHandle<()> {
    let token = runtime.control_token().unwrap();
    let released = AtomicBool::new(false);
    bind_fake_agent_responder(&runtime.agent_socket(), move |line| {
        let request: Value = serde_json::from_str(line).unwrap();
        match request["method"].as_str().unwrap() {
            "release_start" => {
                assert!(request["params"]["token"].as_str() == Some(&token));
                writeln!(
                    std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&log)
                        .unwrap(),
                    "release"
                )
                .unwrap();
                released.store(true, Ordering::SeqCst);
                format!(
                    "{}\n",
                    json!({"id":request["id"],"ok":true,"result":{"released":true}})
                )
            }
            "status" => agent_status_response(released.load(Ordering::SeqCst)),
            method => panic!("unexpected method {method}"),
        }
    })
}

#[tokio::test]
async fn stopped_container_without_steps_waits_for_late_control_socket() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = start_order_runtime(&dir, Some(false));
    let running = dir.path().join("running");
    let log = dir.path().join("events");
    let up = runtime.ensure_ready();
    tokio::pin!(up);
    tokio::select! {
        result = &mut up => panic!("up finished before control socket was available: {result:?}"),
        () = async {
            while !std::fs::read_to_string(&running).is_ok_and(|s| s.trim() == "true") {
                sleep(Duration::from_millis(10)).await;
            }
            sleep(Duration::from_millis(350)).await;
        } => {}
    }
    let server = serve_held_agent(&runtime, log.clone());
    assert_eq!(up.await.unwrap().status, "ready");
    assert_eq!(std::fs::read_to_string(log).unwrap(), "release\n");
    server.abort();
}

#[tokio::test(start_paused = true)]
async fn missing_control_socket_times_out_and_cleans_up_new_start() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = start_order_runtime(&dir, None);
    let err = runtime.ensure_ready().await.unwrap_err();
    assert!(
        err.to_string()
            .contains("timed out waiting for agent control socket"),
        "{err:#}"
    );
    assert!(!dir.path().join("running").exists());
    assert!(!runtime.paths.control_sockets.host_dir.exists());
}

#[tokio::test]
async fn required_host_step_failure_keeps_start_held_and_only_cleans_up_new_container() {
    for initial in [None, Some(true)] {
        let dir = tempfile::tempdir().unwrap();
        let mut runtime = start_order_runtime(&dir, initial);
        let log = dir.path().join("events");
        runtime.target.lifecycle_steps = vec![post_start("prepare", vec!["false".into()])];
        runtime.prepare_container_state_dir().unwrap();
        runtime.ensure_control_token().unwrap();
        let server = initial.map(|_| serve_held_agent(&runtime, log.clone()));
        let err = runtime.ensure_ready().await.unwrap_err();
        assert!(
            err.to_string().contains("run lifecycle step \"prepare\""),
            "{err:#}"
        );
        assert!(!log.exists());
        if let Some(server) = server {
            assert!(!runtime.agent_status().await.unwrap().ready);
            assert_eq!(
                std::fs::read_to_string(dir.path().join("running")).unwrap(),
                "true"
            );
            server.abort();
        } else {
            assert!(!dir.path().join("running").exists());
            assert!(!runtime.paths.control_sockets.host_dir.exists());
        }
    }
}

#[tokio::test]
async fn reuse_repeats_required_steps_before_each_release() {
    let dir = tempfile::tempdir().unwrap();
    let mut runtime = start_order_runtime(&dir, Some(true));
    let log = dir.path().join("events");
    runtime.target.lifecycle_steps = ["first", "second"]
        .map(|name| {
            post_start(
                name,
                vec![
                    "sh".into(),
                    "-c".into(),
                    format!("echo {name} >> '{}'", log.display()),
                ],
            )
        })
        .into();
    runtime.prepare_container_state_dir().unwrap();
    runtime.ensure_control_token().unwrap();
    let server = serve_held_agent(&runtime, log.clone());
    for _ in 0..2 {
        assert_eq!(runtime.ensure_ready().await.unwrap().status, "ready");
    }
    assert_eq!(
        std::fs::read_to_string(log).unwrap(),
        "first\nsecond\nrelease\nfirst\nsecond\nrelease\n"
    );
    server.abort();
}

#[tokio::test]
async fn release_requires_a_positive_acknowledgement() {
    for (reply, expected) in [
        (
            json!({"ok":false,"error":{"code":"unknown_method","message":"unknown method"}}),
            "unknown_method",
        ),
        (
            json!({"ok":false,"error":{"code":"unauthorized","message":"token refused"}}),
            "unauthorized",
        ),
        (
            json!({"ok":true,"result":{"released":false}}),
            "did not acknowledge",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let runtime = start_order_runtime(&dir, Some(true));
        let server = bind_fake_agent_responder(&runtime.agent_socket(), move |line| {
            let request: Value = serde_json::from_str(line).unwrap();
            if request["method"] == "status" {
                return agent_status_response(true);
            }
            assert_eq!(request["method"], "release_start");
            let mut response = reply.clone();
            response["id"] = request["id"].clone();
            format!("{response}\n")
        });
        let err = runtime.ensure_ready().await.unwrap_err();
        assert!(err.to_string().contains(expected), "{err:#}");
        assert!(runtime.agent_socket().exists());
        server.abort();
    }
}
