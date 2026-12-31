use super::*;
use crate::cli::ReconcileArgs;
use serde_json::{Value, json};

#[tokio::test]
async fn apple_reconcile_is_report_only() {
    // The inventory and the lifecycle locks must use the same isolated state home.
    const CHILD: &str = "AW_GATEWAY_APPLE_RECONCILE_TEST";
    if std::env::var_os(CHILD).is_none() {
        let dir = tempfile::tempdir().unwrap();
        let output = assert_cmd::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "gateway::tests::reconcile_apple::apple_reconcile_is_report_only",
                "--nocapture",
                "--format=terse",
            ])
            .env(CHILD, "1")
            .env("AW_GATEWAY_STATE_HOME", dir.path())
            .timeout(Duration::from_secs(15))
            .assert()
            .success();
        let stdout = String::from_utf8_lossy(&output.get_output().stdout);
        let reports: Vec<Value> = stdout
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect();
        assert_eq!(reports.len(), 3, "{stdout}");
        let preview = &reports[0]["results"][0];
        assert_eq!(preview["runtime_id"], "worker-job");
        assert_eq!(preview["decision"], "skipped");
        assert_eq!(preview["reason"], "apple_report_only");
        let refusal = &reports[1]["results"][0];
        assert_eq!(refusal["decision"], "error");
        assert!(refusal["reason"].as_str().unwrap().contains("--dry-run"));
        assert_eq!(reports[2], reports[0], "the record must survive both calls");
        return;
    }

    let _preflight = runtime::disable_apple_preflight_for_tests();
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("container");
    let config = write_gateway_config(
        &dir,
        &format!(
            r#"
schema_version = "1"
runtime.type = "apple_container"
runtime.program = "{}"
[targets.default]
image = "test/worker"
mode = "ephemeral"
ephemeral_name = "worker-{{session_id}}"
stop_when_idle = true
remove_on_stop = true
access.method = "runtime_exec"
container_agent.enabled = false
workspace.path = "{}/aw-gateway/home-{{session_id}}"
workspace.cleanup = "always"
idle_cleanup.owner = "gateway"
idle_cleanup.action = "exit_container"
"#,
            program.display(),
            dir.path().display(),
        ),
    );
    let rt = Runtime::load(Some(config), Some("default"), Some("job".into()), false)
        .await
        .unwrap();
    let mut spec = rt.container_run_spec(None, None).unwrap();
    rt.label_recovery_start(&mut spec, Some(&"a".repeat(64)))
        .unwrap();
    let inspect =
        json!([{"status":"running","configuration":{"id":spec.name,"labels":spec.labels}}]);
    write_fake_runtime(
        &program,
        &format!(
            r#"#!/bin/sh
echo "$1" >> "$0.calls"
if [ "$1" = inspect ]; then
    cat <<'JSON'
{inspect}
JSON
fi
"#,
        ),
    );
    let (session, ready) = rt
        .begin_ready_session("run-command", false, None)
        .await
        .unwrap();
    ready.unwrap();
    assert!(rt.sessions_busy().unwrap());
    drop(session); // Skip normal cleanup as if the launcher had died.
    let calls = program.with_extension("calls");
    std::fs::write(&calls, "").unwrap();
    for dry_run in [true, false, true] {
        let args = ReconcileArgs {
            target: Some("default".into()),
            all: false,
            dry_run,
            json: true,
        };
        let result = reconcile::run(rt.cfg.clone(), args, RuntimeContext::empty()).await;
        assert_eq!(result.is_ok(), dry_run, "{result:?}");
    }
    let calls = std::fs::read_to_string(calls).unwrap();
    assert!(calls.lines().all(|call| call == "inspect"), "{calls}");
    assert!(rt.paths.workspace.is_dir());
}
