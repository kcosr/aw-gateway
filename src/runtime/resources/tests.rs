use super::*;
use crate::config::CONTAINER_RESOURCE_LABEL;
use crate::runtime::{InstanceState, disable_apple_preflight_for_tests, parse};
use crate::test_support::write_executable_fixture;
use ContainerRuntimeType::{AppleContainer, Colima, Docker, Podman};
use serde_json::json;
use std::collections::BTreeMap;

const CPU: ContainerLimits = ContainerLimits {
    cpu_limit_milli: Some(1001),
    memory_limit_mib: None,
};
const MEMORY: ContainerLimits = ContainerLimits {
    cpu_limit_milli: None,
    memory_limit_mib: Some(4096),
};
const BOTH: ContainerLimits = ContainerLimits {
    memory_limit_mib: MEMORY.memory_limit_mib,
    ..CPU
};
const NEITHER: ContainerLimits = ContainerLimits {
    cpu_limit_milli: None,
    memory_limit_mib: None,
};

fn runtime(kind: ContainerRuntimeType) -> ContainerRuntime {
    ContainerRuntime {
        kind,
        program: "/missing/engine".into(),
        env: BTreeMap::new(),
    }
}

#[tokio::test]
async fn native_flags_are_exact_and_unset_slots_do_nothing() {
    for kind in [Docker, Colima, AppleContainer, Podman] {
        let r = runtime(kind);
        let (milli, cpu_args) = match kind {
            Podman => (
                1001,
                vec!["--cpu-period", "100000", "--cpu-quota", "100100"],
            ),
            Docker | Colima => (1250, vec!["--cpus", "1.25"]),
            AppleContainer => (10000, vec!["--cpus", "10"]),
        };
        assert!(r.resource_args(NEITHER).is_empty());
        r.validate_resource_support(NEITHER).await.unwrap();
        let cpu = ContainerLimits {
            cpu_limit_milli: Some(milli),
            ..NEITHER
        };
        assert_eq!(r.resource_args(cpu), cpu_args);
        let memory_args = ["--memory", "4096m"];
        assert_eq!(r.resource_args(MEMORY), memory_args);
        let both = ContainerLimits {
            cpu_limit_milli: Some(milli),
            ..MEMORY
        };
        assert_eq!(
            r.resource_args(both),
            [cpu_args, memory_args.to_vec()].concat()
        );
    }

    for (milli, text) in [
        (125, "0.125"),
        (1001, "1.001"),
        (1100, "1.1"),
        (64000, "64"),
    ] {
        let limits = ContainerLimits {
            cpu_limit_milli: Some(milli),
            ..NEITHER
        };
        assert_eq!(runtime(Docker).resource_args(limits), ["--cpus", text]);
    }
    let _platform = disable_apple_preflight_for_tests();
    runtime(AppleContainer)
        .validate_resource_support(MEMORY)
        .await
        .unwrap();
}

#[test]
fn podman_needs_active_cgroups_and_only_the_requested_controllers() {
    let info =
        |host: Value, limits| check_podman(json!({"host": host}).to_string().as_bytes(), limits);
    let mut host = json!({
        "cgroupVersion":"v2", "cgroupManager":"systemd", "security":{"rootless":true},
        "cgroupControllers":["memory","cpu"]
    });
    info(host.clone(), BOTH).unwrap();
    info(json!(["v2", "systemd", ["cpu"], {"rootless":true}]), CPU).unwrap_err();
    for field in [
        "cgroupVersion",
        "security",
        "cgroupManager",
        "cgroupControllers",
    ] {
        let mut incomplete = host.clone();
        incomplete.as_object_mut().unwrap().remove(field);
        info(incomplete, CPU).unwrap_err();
    }
    for (key, value) in [
        ("cgroupVersion", json!("2")),
        ("cgroupVersion", json!("v3")),
        ("security", json!({"rootless":"false"})),
        ("security", json!([false])),
        ("cgroupManager", json!("none")),
        ("cgroupManager", json!("")),
        ("cgroupManager", json!("disabled")),
        ("cgroupControllers", json!(["cpu", 1])),
        ("cgroupControllers", json!(["cpuset"])),
        ("cgroupControllers", json!("cpu")),
    ] {
        let mut bad = host.clone();
        bad[key] = value;
        info(bad, CPU).unwrap_err();
    }
    for (controller, supported, missing) in [("cpu", CPU, MEMORY), ("memory", MEMORY, CPU)] {
        host["cgroupControllers"] = json!([controller]);
        info(host.clone(), supported).unwrap();
        info(host.clone(), missing).unwrap_err();
        info(host.clone(), BOTH).unwrap_err();
    }
    host["cgroupVersion"] = json!("v1");
    host["cgroupManager"] = json!("cgroupfs");
    host.as_object_mut().unwrap().remove("cgroupControllers");
    let err = info(host.clone(), BOTH).unwrap_err();
    assert!(err.to_string().contains("rootless Podman"));
    host["security"]["rootless"] = json!(false);
    info(host, BOTH).unwrap();
}

#[test]
fn docker_capabilities_are_independent_and_require_a_driver() {
    let info = |fields: Value, limits| check_docker(fields.to_string().as_bytes(), limits);
    let full = json!({
        "CgroupDriver":"cgroupfs", "CpuCfsPeriod":true, "CpuCfsQuota":true, "MemoryLimit":true
    });
    info(full.clone(), BOTH).unwrap();
    info(json!(["systemd", true, true, true]), BOTH).unwrap_err();
    for driver in [
        Value::Null,
        json!(true),
        json!(""),
        json!("none"),
        json!("disabled"),
        json!("unknown"),
    ] {
        let mut bad = full.clone();
        bad["CgroupDriver"] = driver;
        info(bad, CPU).unwrap_err();
    }
    for (field, required, unrelated) in [
        ("CpuCfsPeriod", CPU, MEMORY),
        ("CpuCfsQuota", CPU, MEMORY),
        ("MemoryLimit", MEMORY, CPU),
    ] {
        let mut bad = full.clone();
        bad.as_object_mut().unwrap().remove(field);
        info(bad.clone(), required).unwrap_err();
        info(bad.clone(), unrelated).unwrap();
        for value in [json!(false), json!("true"), json!(1), Value::Null] {
            bad[field] = value;
            info(bad.clone(), required).unwrap_err();
            info(bad.clone(), unrelated).unwrap();
        }
    }
}

#[tokio::test]
async fn info_uses_the_selected_engine_and_omits_private_output_on_error() {
    let tmp = tempfile::tempdir().unwrap();
    let program = tmp.path().join("engine");
    write_executable_fixture(
        &program,
        r#"#!/bin/sh
[ "$#" = 3 ] && [ "$1" = info ] && [ "$2" = --format ] || exit 1
[ "$DOCKER_HOST" = "unix:///fake/daemon" ] && [ "$3" = "{{json .}}" ] || exit 2
echo private-diagnostic >&2
if [ "$STATUS" = "oversize" ]; then exec dd if=/dev/zero bs="$COUNT" count=1; fi
printf '%s' "$RESPONSE"
exit "$STATUS"
"#,
    );
    let mut r = runtime(Colima);
    r.program = program.display().to_string();
    r.env
        .insert("DOCKER_HOST".into(), "unix:///fake/daemon".into());
    let ok = r#"{"CgroupDriver":"systemd","MemoryLimit":true,"private":"private-data"}"#;
    for (response, code, pass) in [
        (ok, "0", true),
        (ok, "1", false),
        ("private-data", "0", false),
        (r#"{"CgroupDriver": "private-data"}"#, "0", false),
    ] {
        r.env.insert("RESPONSE".into(), response.into());
        r.env.insert("STATUS".into(), code.into());
        let result = r.validate_resource_support(MEMORY).await;
        assert_eq!(result.is_ok(), pass);
        if let Err(e) = result {
            assert!(!format!("{e:#}").contains("private-"));
        }
    }
    r.env.insert("STATUS".into(), "oversize".into());
    r.env.insert(
        "COUNT".into(),
        (crate::runtime::MAX_CAPTURED_STREAM_BYTES + 1).to_string(),
    );
    let error = r.validate_resource_support(MEMORY).await.unwrap_err();
    assert!(error.to_string().contains("too large"));
}

#[tokio::test(start_paused = true)]
async fn stalled_info_times_out() {
    let tmp = tempfile::tempdir().unwrap();
    let program = tmp.path().join("engine");
    write_executable_fixture(&program, "#!/bin/sh\nexec sleep 60\n");
    let mut r = runtime(Podman);
    r.program = program.display().to_string();
    let err = r.validate_resource_support(BOTH).await.unwrap_err();
    assert!(err.to_string().contains("timed out"));
}

fn linux(host: &str) -> ContainerInspect {
    let data = format!(
        r#"[{{"Id":"unique","Name":"instance","State":{{"Running":false,"Status":"exited"}},
        "Config":{{"Labels":{{"{CONTAINER_RESOURCE_LABEL}":"kept"}}}},"HostConfig":{host}}}]"#
    );
    let (inspect, state) = parse::parse_container_inspect(data.as_bytes(), Podman).unwrap();
    assert_eq!(state, InstanceState::Exited);
    assert_eq!(inspect.config.labels[CONTAINER_RESOURCE_LABEL], "kept");
    inspect
}

fn cgroup_inspect(
    kind: ContainerRuntimeType,
    manager: Option<Value>,
    path: Option<Value>,
) -> ContainerInspect {
    let mut row = json!({
        "Id": "a".repeat(64),
        "Name": "instance",
        "State": {"Running":true, "Status":"running"},
        "Config":{"Labels":{(CONTAINER_RESOURCE_LABEL):"kept"}},
        "HostConfig":{"CpuPeriod":100000,"CpuQuota":100100,"NanoCpus":1001000000,"Memory":4294967296u64}
    });
    if let Some(manager) = manager {
        row["HostConfig"]["CgroupManager"] = manager;
    }
    if let Some(path) = path {
        row["State"]["CgroupPath"] = path;
    }
    let data = serde_json::to_vec(&[row]).unwrap();
    parse::parse_container_inspect(&data, kind).unwrap().0
}

#[test]
fn cgroupfs_requires_the_full_container_id_in_a_path_component() {
    let id = "a".repeat(64);
    let inspect = |path| cgroup_inspect(Podman, Some(json!("cgroupfs")), path);
    for path in [
        format!("/{id}"),
        format!("/user.slice/{id}/init.scope"),
        format!("/libpod-{id}"),
        format!("/parent/libpod-payload-{id}/container"),
    ] {
        inspect(Some(json!(path))).verify_resources(BOTH).unwrap();
    }
    for path in [
        None,
        Some(Value::Null),
        Some(json!({"private-canary":42})),
        Some(json!("")),
        Some(json!("/")),
        Some(json!("/runner")),
        Some(json!(id)),
        Some(json!(format!("/{}", "b".repeat(64)))),
        Some(json!(format!("/other-{id}"))),
        Some(json!(format!("/{id}a"))),
        Some(json!(format!("/{}", &id[..12]))),
        Some(json!(format!("/{id}/../runner"))),
    ] {
        let current = inspect(path);
        for limits in [CPU, MEMORY, BOTH] {
            let err = current.verify_resources(limits).unwrap_err();
            assert!(err.to_string().contains("dedicated container cgroup"));
            assert!(!err.to_string().contains("private-canary"));
        }
        current.verify_resources(NEITHER).unwrap();
    }
}

#[test]
fn only_running_podman_needs_a_known_manager_and_only_cgroupfs_needs_a_path() {
    for manager in [
        None,
        Some(Value::Null),
        Some(json!("other")),
        Some(json!(42)),
    ] {
        cgroup_inspect(Podman, manager, None)
            .verify_resources(BOTH)
            .unwrap_err();
    }
    for (kind, manager) in [
        (Podman, "systemd"),
        (Docker, "cgroupfs"),
        (Colima, "cgroupfs"),
    ] {
        cgroup_inspect(kind, Some(json!(manager)), None)
            .verify_resources(BOTH)
            .unwrap();
    }
    linux(r#"{"CgroupManager":"cgroupfs","NanoCpus":1001000000}"#)
        .verify_resources(CPU)
        .unwrap();
}

#[test]
fn unlabelled_inspect_does_not_collect_native_evidence() {
    let data = br#"[{"Id":"unique","Name":"instance","State":{"Running":true},
        "Config":{},"HostConfig":{"Memory":4294967296}}]"#;
    let (inspect, _) = parse::parse_container_inspect(data, Docker).unwrap();
    inspect.verify_resources(MEMORY).unwrap_err();
    let data = br#"[{"configuration":{"id":"worker","resources":{"memoryInBytes":4294967296}},
        "status":"running"}]"#;
    let (inspect, _) = parse::parse_apple_container_inspect(data, "apple").unwrap();
    inspect.verify_resources(MEMORY).unwrap_err();
}

#[test]
fn text_inventory_preserves_only_resource_record_whitespace() {
    let labels = format!(
        "io.aw-gateway.gateway=true, io.aw-gateway.user= alice , io.aw-gateway.uid=42, \
         {CONTAINER_RESOURCE_LABEL}= 1:1250:512:cores:- "
    );
    let row = json!({"Names":"worker","Labels":labels});
    let items = parse::parse_managed_containers(row.to_string().as_bytes()).unwrap();
    assert_eq!(items[0].labels["io.aw-gateway.user"], "alice");
    assert_eq!(
        items[0].labels[CONTAINER_RESOURCE_LABEL],
        " 1:1250:512:cores:- "
    );
}

#[test]
fn linux_cpu_accepts_only_exact_consistent_positive_evidence() {
    for good in [
        r#"{"CpuPeriod":100000,"CpuQuota":100100,"NanoCpus":1001000000,"Cgroups":"default"}"#,
        r#"{"CpuPeriod":200000,"CpuQuota":200200,"NanoCpus":0}"#,
        r#"{"CpuPeriod":100000,"CpuQuota":100100}"#,
        r#"{"NanoCpus":1001000000}"#,
        r#"{"NanoCpus":1001000000,"CpuQuota":0,"CpuPeriod":0}"#,
        r#"{"CpuPeriod":9000000000000000000,"CpuQuota":9009000000000000000}"#,
    ] {
        linux(good).verify_resources(CPU).unwrap();
    }
    for bad in [
        r#"{"CpuPeriod":100000,"CpuQuota":100100,"NanoCpus":1000999999}"#,
        r#"{"CpuPeriod":100000,"CpuQuota":100101,"NanoCpus":1001000000}"#,
        r#"{"CpuPeriod":100000,"CpuQuota":100100,"NanoCpus":null}"#,
        r#"{"CpuPeriod":100000,"CpuQuota":100100,"NanoCpus":"1001000000"}"#,
        r#"{"NanoCpus":1001000000,"CpuQuota":100100}"#,
        r#"{"NanoCpus":1001000000,"CpuPeriod":100000}"#,
        r#"{"NanoCpus":1001000000,"CpuQuota":100100,"CpuPeriod":0}"#,
        r#"{"NanoCpus":1001000000,"CpuQuota":-1,"CpuPeriod":100000}"#,
        r#"{"NanoCpus":1001000000,"CpuPeriod":"0","CpuQuota":0}"#,
        r#"{"NanoCpus":0,"CpuQuota":0,"CpuPeriod":0}"#,
        r#"{"NanoCpus":1001000000.0}"#,
        r#"{"NanoCpus":0,"NanoCpus":1001000000}"#,
        r#"{"NanoCpus":1001000000,"Cgroups":"disabled"}"#,
        r#"{"CpuPeriod":18446744073709551615,"CpuQuota":18446744073709551615}"#,
    ] {
        linux(bad).verify_resources(CPU).unwrap_err();
    }
}

#[test]
fn damaged_resource_evidence_does_not_block_teardown_or_unrelated_limits() {
    for bad in [
        "null",
        r#""private-daemon-data""#,
        "{}",
        r#"{"Memory":"private-daemon-data"}"#,
        r#"{"Memory":4294967295}"#,
        r#"{"Memory":4294967296,"Cgroups":"disabled"}"#,
        r#"{"Memory":4294967296,"Cgroups":null}"#,
        r#"{"Memory":4294967296,"Cgroups":{"default":null}}"#,
        "[0,0,0,4294967296]",
    ] {
        let inspect = linux(bad);
        inspect.verify_resources(NEITHER).unwrap();
        let err = inspect.verify_resources(MEMORY).unwrap_err();
        assert!(!format!("{err:#}").contains("private-daemon-data"));
    }
    linux(r#"{"Memory":4294967296,"CpuQuota":1e999,"NanoCpus":"bad"}"#)
        .verify_resources(MEMORY)
        .unwrap();
    linux(r#"{"Memory":{},"NanoCpus":1001000000}"#)
        .verify_resources(CPU)
        .unwrap();
}

#[test]
fn apple_checks_whole_cpus_and_binary_memory_independently() {
    let inspect = |resources| {
        let data = format!(
            r#"[{{"configuration":{{"id":"worker","resources":{resources},
            "labels":{{"{CONTAINER_RESOURCE_LABEL}":"kept"}}}},"status":"running"}}]"#
        );
        let (inspect, state) =
            parse::parse_apple_container_inspect(data.as_bytes(), "apple").unwrap();
        assert_eq!(state, InstanceState::Running);
        inspect
    };
    let cpus = ContainerLimits {
        cpu_limit_milli: Some(2_000),
        ..NEITHER
    };
    let good = inspect(r#"{"cpus":2,"memoryInBytes":4294967296}"#);
    good.verify_resources(ContainerLimits {
        cpu_limit_milli: Some(2000),
        ..MEMORY
    })
    .unwrap();
    good.verify_resources(CPU).unwrap_err();
    let bad = inspect(r#"{"cpus":"2","memoryInBytes":4294967296}"#);
    bad.verify_resources(cpus).unwrap_err();
    bad.verify_resources(MEMORY).unwrap();
    let bad = inspect(r#"{"cpus":2,"memoryInBytes":4294967295}"#);
    bad.verify_resources(cpus).unwrap();
    bad.verify_resources(MEMORY).unwrap_err();
    for resources in [
        "null",
        "[2,4294967296]",
        "{}",
        r#"{"cpus":2.0,"memoryInBytes":null}"#,
    ] {
        let bad = inspect(resources);
        bad.verify_resources(cpus).unwrap_err();
        bad.verify_resources(MEMORY).unwrap_err();
        bad.verify_resources(NEITHER).unwrap();
    }
}
