use super::*;
use predicates::str::contains;
use sha2::{Digest, Sha256};

const CORE_SERVICES: &str = "io.aw-gateway.core-services.v1";
const SERVICES: &str = r#"container_agent.services = [
    { name = "worker", command = ["work"], preserve_core_limit = true },
    { name = "other", command = ["other"] },
    { name = "debug", command = ["debug"], required = false, enablement = { kind = "user_marker" }, preserve_core_limit = true },
]"#;

fn managed() -> Fixture {
    let f = Fixture::new("docker", SERVICES);
    f.change(
        "container_agent.enabled = false",
        "container_agent.enabled = true\ncontainer_agent.control_socket = false",
    );
    f
}

#[test]
fn core_selection_is_canonical_at_creation_and_leaves_direct_commands_alone() {
    let f = managed();
    f.cli(RUN).success();
    let args = &f.events("run")[0];
    let image = args
        .iter()
        .position(|arg| arg == "test/worker:latest")
        .unwrap();
    assert_eq!(
        args[image + 1..image + 5],
        [
            "aw-container-agent",
            "--preserve-core-for",
            "debug,worker",
            "--config"
        ]
    );
    assert!(!args.iter().any(|arg| arg.starts_with("--ulimit")));
    assert_eq!(
        f.container()["Config"]["Labels"][CORE_SERVICES],
        format!("{:x}", Sha256::digest(b"debug,worker"))
    );
    fs::write(f.path("input"), "artifact").unwrap();
    let remote = format!("build:{}", f.path("guest/file").display());
    f.cli(&["cp", "input", &remote]).success();
    f.cli(&["stop", "build"]).success();
    f.cli(&["launch", "compile"]).success();
    assert_eq!(f.count("run"), 1);
    assert_eq!(f.count("start"), 1);
    assert_eq!(
        f.events("guest"),
        vec![vec!["work"], vec!["copy"], vec!["compile", "2"]]
    );
}

#[test]
fn new_container_can_mount_the_agent_file_published_after_admission() {
    let f = Fixture::new(
        "docker",
        r#"
container_mounts = [{ source = "{container_state_dir}/container-agent.toml", target = "/config/agent.toml", mode = "ro" }]
"#,
    );
    f.change(
        "container_agent.enabled = false",
        "container_agent.enabled = true\ncontainer_agent.control_socket = false",
    );
    f.cli(&["up", "build"]).success();
    let path = f.path("aw-gateway/work/.aw/containers/builder/container-agent.toml");
    assert!(path.is_file());
    assert!(
        f.events("run")[0]
            .iter()
            .any(|arg| arg.contains(path.to_str().unwrap()))
    );
}

#[test]
fn revoking_all_grants_refuses_reuse_without_publishing_files_or_triggering_cleanup() {
    let f = managed();
    f.change(
        r#"access.method = "runtime_exec""#,
        "access.method = \"ssh\"\ncontainer_bootstrap.enabled = true",
    );
    f.change("stop_when_idle = false", IDLE);
    f.cli(&["up", "build"]).success();
    let state = f.path("aw-gateway/work/.aw/containers/builder");
    let files = [
        "container-agent.toml",
        "container-bootstrap.toml",
        "sshd-session-env.conf",
        "ssh-command-filter.toml",
    ];
    // Detect a rewrite even when the new config would render identical bytes.
    for file in files {
        let path = state.join(file);
        let contents = fs::read_to_string(&path).unwrap();
        assert!(!contents.contains("preserve_core_limit"));
        fs::write(path, format!("# original\n{contents}")).unwrap();
    }
    let locked = SERVICES.replace("preserve_core_limit = true", "preserve_core_limit = false");
    f.change(SERVICES, &locked);
    let before = f.count("inspect");
    f.cli(RUN).failure().stderr(contains("recreate"));
    assert_eq!(f.count("inspect"), before + 1);
    assert_eq!(f.count("stop"), 0);
    assert!(
        fs::read_dir(state.join("sessions"))
            .unwrap()
            .next()
            .is_none()
    );
    assert_eq!(f.json(&["status", "build"])["status"], "container-running");
    f.cli(&["stop", "build"]).success();
    f.cli(RUN).failure().stderr(contains("recreate"));
    assert_eq!(f.count("guest"), 0);
    assert_eq!(f.count("start"), 0);
    for file in files {
        assert!(
            fs::read_to_string(state.join(file))
                .unwrap()
                .starts_with("# original\n"),
            "{file}"
        );
    }
    f.cli(&["reconcile", "build"]).success();
    f.cli(&["remove", "build"]).success();
    f.cli(&["up", "build"]).success();
    assert!(
        f.container()["Config"]["Labels"]
            .get(CORE_SERVICES)
            .is_none()
    );
    assert!(
        !f.events("run")[1]
            .iter()
            .any(|arg| arg == "--preserve-core-for")
    );
    f.change(&locked, SERVICES);
    f.cli(RUN).failure().stderr(contains("recreate"));
}

#[test]
fn service_selection_is_checked_at_admission_and_rechecked_before_attach() {
    let f = managed();
    f.change("stop_when_idle = false", IDLE);
    f.cli(&["up", "build"]).success();
    let before = f.count("inspect");
    f.change("preserve_core_limit = true", "preserve_core_limit = false");
    f.cli(RUN).failure().stderr(contains("recreate"));
    assert_eq!(f.count("inspect"), before + 1);
    f.change("preserve_core_limit = false", "preserve_core_limit = true");
    let before = f.count("inspect");
    f.fault("changed-core-services");
    f.cli(RUN).failure().stderr(contains("recreate"));
    assert_eq!(f.count("inspect"), before + 2);
    assert_eq!(f.count("guest"), 0);
    assert_eq!(f.count("stop"), 0);
    assert_eq!(f.count("rm"), 0);
}

#[test]
fn unexpected_core_record_rolls_back_a_new_container_even_without_any_grant() {
    for f in [managed(), Fixture::new("podman", "")] {
        f.fault("unexpected-core-services");
        f.cli(RUN).failure().stderr(contains("recreate"));
        assert_eq!(f.count("guest"), 0);
        assert_eq!(f.count("stop"), 1);
        f.cli(&["remove", "build"]).success();
    }
}
