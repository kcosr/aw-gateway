#![cfg(unix)]

use std::ffi::{CStr, CString, OsString};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct AgentProcess(Child);

impl Drop for AgentProcess {
    fn drop(&mut self) {
        // The agent has a dedicated process group so failures also clean up its service.
        unsafe {
            libc::kill(-(self.0.id() as libc::pid_t), libc::SIGKILL);
        }
        let _ = self.0.wait();
    }
}

fn root_account_environment() -> [OsString; 3] {
    let name = CString::new("root").unwrap();
    let mut record = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut result = std::ptr::null_mut();
    let mut buffer = vec![0_u8; 64 * 1024];
    let status = unsafe {
        libc::getpwnam_r(
            name.as_ptr(),
            record.as_mut_ptr(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &mut result,
        )
    };
    assert_eq!(status, 0, "root passwd lookup failed");
    assert!(!result.is_null(), "root passwd entry is required");
    let record = unsafe { record.assume_init() };
    let home = unsafe { CStr::from_ptr(record.pw_dir) }.to_bytes().to_vec();
    let name = unsafe { CStr::from_ptr(record.pw_name) }
        .to_bytes()
        .to_vec();
    [
        OsString::from_vec(home),
        OsString::from_vec(name.clone()),
        OsString::from_vec(name),
    ]
}

fn capture_service_environment(extra_config: &str) -> [OsString; 3] {
    let temp = tempfile::tempdir().unwrap();
    let output = temp.path().join("service-environment");
    let config = temp.path().join("agent.toml");
    let catalog = temp.path().join("public/services.json");
    let log = temp.path().join("agent.log");
    // Only shell builtins execute: the service exits immediately after writing its result.
    let command = vec![
        "/bin/sh".to_owned(),
        "-c".to_owned(),
        "printf '%s\\n' \"$HOME\" \"$USER\" \"$LOGNAME\" completed > \"$1\"".to_owned(),
        "capture-service-environment".to_owned(),
        output.display().to_string(),
    ];
    let command_toml = toml::Value::Array(command.into_iter().map(toml::Value::String).collect());
    std::fs::write(
        &config,
        format!(
            r#"schema_version = "1"
[container_agent]
control_socket = false
service_catalog = {catalog}
[[container_agent.services]]
name = "capture-service-environment"
user = "root"
required = false
restart = "never"
command = {command_toml}
{extra_config}
"#,
            catalog = toml::Value::String(catalog.display().to_string())
        ),
    )
    .unwrap();
    // The root service configuration preserves the existing no-switch path, allowing this
    // regression test to run as an ordinary user without setuid/setgroups privileges.
    let mut agent = AgentProcess(
        Command::new(assert_cmd::cargo::cargo_bin!("aw-container-agent"))
            .arg("--config")
            .arg(&config)
            .env("AW_CONTAINER_STATE_DIR", temp.path().join("state"))
            .env("HOME", "/wrong-agent-home")
            .env("USER", "wrong-agent-user")
            .env("LOGNAME", "wrong-agent-logname")
            .env("SERVICE_LOGNAME_OVERRIDE", "explicit-inherited-logname")
            .process_group(0)
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap(),
    );
    let bytes = wait_for_capture(&output, &log, &mut agent);
    let lines: Vec<_> = bytes.split(|byte| *byte == b'\n').collect();
    assert_eq!(lines.len(), 5, "unexpected service output: {bytes:?}");
    [
        OsString::from_vec(lines[0].to_vec()),
        OsString::from_vec(lines[1].to_vec()),
        OsString::from_vec(lines[2].to_vec()),
    ]
}

fn wait_for_capture(output: &Path, log: &Path, agent: &mut AgentProcess) -> Vec<u8> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(bytes) = std::fs::read(output)
            && bytes.ends_with(b"\ncompleted\n")
        {
            return bytes;
        }
        assert!(
            agent.0.try_wait().unwrap().is_none() && Instant::now() < deadline,
            "service did not capture its environment: {}",
            std::fs::read_to_string(log).unwrap()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn supervised_service_defaults_identity_environment_from_configured_passwd_account() {
    assert_eq!(capture_service_environment(""), root_account_environment());
}

#[test]
fn explicit_service_environment_overrides_passwd_defaults() {
    let extra_config = r#"[container_agent.services.env]
HOME = { value = "/explicit-service-home" }
USER = { value = "explicit-service-user" }
LOGNAME = { inherit = "SERVICE_LOGNAME_OVERRIDE" }
"#;
    assert_eq!(
        capture_service_environment(extra_config),
        [
            OsString::from("/explicit-service-home"),
            OsString::from("explicit-service-user"),
            OsString::from("explicit-inherited-logname"),
        ]
    );
}
