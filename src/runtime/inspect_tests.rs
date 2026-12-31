use super::*;
use ContainerRuntimeType::{AppleContainer, Colima, Docker, Podman};

// Simulate the exact CLI streams and exit codes without a container engine.
async fn inspect(
    kind: ContainerRuntimeType,
    code: i32,
    stdout: &str,
    stderr: &str,
    exists: &str,
) -> anyhow::Result<Option<ContainerInspect>> {
    let _apple = disable_apple_preflight_for_tests();
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("runtime");
    let command = match kind {
        AppleContainer => "inspect",
        Podman => "container inspect --log-level=error",
        Docker | Colima => "container inspect",
    };
    crate::test_support::write_executable_fixture(
        &program,
        format!(
            r#"#!/bin/sh
case "$*" in
  "{command} worker")
    printf '%s' "$REPLY_OUT"
    printf '%s' "$REPLY_ERR" >&2
    exit {code} ;;
  "container exists --log-level=error worker") {exists} ;;
  *) exit 2 ;;
esac
"#
        ),
    );
    ContainerRuntime {
        kind,
        program: program.display().to_string(),
        env: BTreeMap::from([
            ("REPLY_OUT".into(), stdout.into()),
            ("REPLY_ERR".into(), stderr.into()),
        ]),
    }
    .inspect("worker")
    .await
}

#[tokio::test]
async fn podman_absence_requires_an_independent_clean_miss() {
    let missing = "Error: no such container \"worker\"\n";
    for exists in [
        "exit 0",
        "echo 'permission denied' >&2; exit 1",
        "echo unexpected; exit 1",
        "echo 'storage not found' >&2; exit 125",
        "kill -TERM $$",
    ] {
        let err = inspect(Podman, 125, "[]\n", missing, exists)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("container exists worker"),
            "{exists}: {err}"
        );
    }
}

#[tokio::test]
async fn only_the_requested_container_can_be_reported_missing() {
    for (kind, code, stdout, stderr) in [
        (Podman, 125, "[]", "Error: no such container \"worker\""),
        (Podman, 125, "[]", "Error: no such container worker"),
        (
            Podman,
            125,
            "[]",
            "Error: inspecting object: no such container worker",
        ),
        (Docker, 1, "[]", "Error: No such container: worker"),
        (
            Docker,
            1,
            "[]",
            "Error response from daemon: No such container: worker",
        ),
        (
            Colima,
            1,
            "[]",
            "Error response from daemon: No such container: worker",
        ),
        (AppleContainer, 1, "", "Error: container not found: worker"),
    ] {
        assert!(
            inspect(kind, code, stdout, stderr, "exit 1")
                .await
                .unwrap()
                .is_none()
        );
        for diagnostic in [
            stderr.replace("worker", "worker-2"),
            format!("{stderr}\npermission denied"),
            format!("permission denied\n{stderr}"),
            "no such container".into(),
            "Error: socket does not exist".into(),
            "Error: storage not found".into(),
            "unrecognized error".into(),
        ] {
            // A negative existence probe must never mask a different inspect error.
            let err = inspect(kind, code, stdout, &diagnostic, "exit 1")
                .await
                .unwrap_err();
            assert!(err.to_string().contains(&diagnostic), "{kind:?}: {err}");
        }
        assert!(inspect(kind, 2, stdout, stderr, "exit 1").await.is_err());
        assert!(
            inspect(kind, code, "partial", stderr, "exit 1")
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn successful_lookups_require_one_valid_matching_container() {
    for stdout in [
        "[]",
        "invalid JSON",
        r#"[{"Id":"abc","Name":"other","State":{"Running":false},"Config":{}}]"#,
        r#"[{"Id":"","Name":"worker","State":{"Running":false},"Config":{}}]"#,
    ] {
        assert!(
            inspect(Podman, 0, stdout, "", "exit 1").await.is_err(),
            "{stdout}"
        );
    }
    for stdout in [
        r#"[{"configuration":{"id":"worker"}}]"#,
        r#"[{"status":"running","configuration":{"id":"other","hostname":"worker"}}]"#,
    ] {
        assert!(
            inspect(AppleContainer, 0, stdout, "", "exit 1")
                .await
                .is_err(),
            "{stdout}"
        );
    }
}
