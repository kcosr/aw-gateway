//! The helper has one operation per control socket. Never include input bytes,
//! parser diagnostics or provider messages in errors visible to the caller.

use super::{Bridge, fail, invalid};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

const MAX_FRAME: usize = 256 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Frame<'a, T> {
    version: u8,
    operation_id: &'a str,
    generation: &'a str,
    #[serde(rename = "type")]
    kind: &'a str,
    body: T,
}

// An explicit null is required. Serde's normal Option field also accepts
// omission, which could silently change the meaning of a versioned reply.
fn nullable<'de, T: Deserialize<'de>, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    Option::deserialize(d)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::gateway::modal) struct State {
    pub sandbox_id: String,
    pub state: String,
    #[serde(deserialize_with = "nullable")]
    pub termination_reason: Option<String>,
    pub process_status: String,
    #[serde(deserialize_with = "nullable")]
    pub exit_code: Option<i32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Complete {
    pub exit_code: u8,
    pub stdin_bytes: u64,
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
    pub stdin_eof: bool,
    pub stdout_eof: bool,
    pub stderr_eof: bool,
}

// Using typed structs (including for empty bodies) rejects duplicate keys.
// Each shape is distinct. Check its discriminator separately before use.
#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub(super) enum Reply {
    Hello { helper: String, sdk: String },
    Prepared {},
    Created { sandbox_id: String },
    ExecStarted { process_id: String },
    State(State),
    Complete(Complete),
    Failure { category: String, stage: String },
}

pub(super) fn valid_sandbox(id: &str) -> bool {
    id.len() <= 128
        && id
            .strip_prefix("sb-")
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric()))
}

pub(super) fn valid_nonce(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(super) fn valid_process(id: &str) -> bool {
    id.strip_prefix("ex-").is_some_and(valid_nonce)
}

impl State {
    pub fn validate(self, expected: Option<&str>, poll: bool) -> Result<Self> {
        let terminal = self.state == "terminated";
        if !valid_sandbox(&self.sandbox_id)
            || expected.is_some_and(|id| id != self.sandbox_id)
            || !matches!(
                self.state.as_str(),
                "created" | "scheduled" | "starting" | "ready" | "terminating" | "terminated"
            )
            || self.termination_reason.as_deref().is_some_and(|reason| {
                !terminal
                    || !matches!(
                        reason,
                        "exited"
                            | "failed"
                            | "start_failed"
                            | "user_terminated"
                            | "preempted"
                            | "memory_contention"
                            | "memory_thrashing"
                            | "memory_limit"
                            | "timeout"
                            | "idle_timeout"
                            | "platform_error"
                            | "security_policy"
                            | "spend_limit"
                            | "app_stopped"
                            | "scheduling_timeout"
                            | "unknown"
                    )
            })
            || !matches!(
                self.process_status.as_str(),
                "none" | "running" | "exited" | "missing" | "unknown"
            )
            || (!poll && self.process_status != "none")
            || (poll && self.state == "ready" && self.process_status == "none")
            || (self.process_status == "exited") != self.exit_code.is_some()
            || self.exit_code.is_some_and(|n| !(0..=255).contains(&n))
        {
            return Err(invalid());
        }
        Ok(self)
    }
}

const CATEGORIES: &[&str] = &[
    "auth",
    "configuration",
    "unavailable",
    "timeout",
    "not_found",
    "ownership",
    "not_ready",
    "conflict",
    "invalid",
    "protocol",
    "input_incomplete",
    "output_incomplete",
    "unknown",
];
const STAGES: &[&str] = &[
    "hello",
    "preflight",
    "create",
    "exec",
    "ready",
    "recorded",
    "stream",
    "inspect",
    "recover",
    "terminate",
    "complete",
];

impl Bridge<'_> {
    pub(super) fn frame<T: Serialize>(&self, kind: &str, body: T) -> Result<Vec<u8>> {
        let bytes = serde_json::to_vec(&Frame {
            version: 1,
            operation_id: self.operation_id,
            generation: self.generation,
            kind,
            body,
        })
        .map_err(|_| invalid())?;
        if bytes.len() > MAX_FRAME {
            return Err(fail("invalid", "preflight"));
        }
        Ok(bytes)
    }

    fn decode(&self, bytes: &[u8]) -> Result<Reply> {
        // Serde structs also accept positional arrays. Require an object at
        // both levels, and parse directly from the raw fields to retain duplicates.
        if !bytes.trim_ascii_start().starts_with(b"{") {
            return Err(invalid());
        }
        let Frame {
            version,
            operation_id,
            generation,
            kind,
            body,
        } = serde_json::from_slice::<Frame<'_, &RawValue>>(bytes).map_err(|_| invalid())?;
        if version != 1
            || operation_id != self.operation_id
            || generation != self.generation
            || !body.get().starts_with('{')
        {
            return Err(invalid());
        }
        let body: Reply = serde_json::from_str(body.get()).map_err(|_| invalid())?;
        match (kind, &body) {
            ("hello", Reply::Hello { helper, sdk }) => {
                if helper != "3" || sdk != "1.7.1" {
                    return Err(fail("helper_version", "hello"));
                }
            }
            ("prepared", Reply::Prepared {})
            | ("state", Reply::State(_))
            | ("complete", Reply::Complete(_)) => {}
            ("created", Reply::Created { sandbox_id }) if valid_sandbox(sandbox_id) => {}
            ("exec_started", Reply::ExecStarted { process_id }) if valid_process(process_id) => {}
            ("failure", Reply::Failure { category, stage }) => {
                let Some(&category) = CATEGORIES.iter().find(|&&s| s == category) else {
                    return Err(invalid());
                };
                let Some(&stage) = STAGES.iter().find(|&&s| s == stage) else {
                    return Err(invalid());
                };
                return Err(fail(category, stage));
            }
            _ => return Err(invalid()),
        }
        Ok(body)
    }

    pub(super) async fn receive(&self, channel: &mut UnixStream) -> Result<Reply> {
        let n = channel.read_u32().await.map_err(|_| invalid())? as usize;
        if !(1..=MAX_FRAME).contains(&n) {
            return Err(invalid());
        }
        let mut bytes = vec![0; n];
        channel
            .read_exact(&mut bytes)
            .await
            .map_err(|_| invalid())?;
        self.decode(&bytes)
    }
}

pub(super) async fn send(channel: &mut UnixStream, bytes: &[u8]) -> Result<()> {
    channel
        .write_u32(bytes.len() as u32)
        .await
        .map_err(|_| invalid())?;
    channel.write_all(bytes).await.map_err(|_| invalid())
}

pub(super) async fn finished(channel: &mut UnixStream) -> Result<()> {
    match channel.read(&mut [0u8; 1]).await {
        Ok(0) => Ok(()),
        _ => Err(invalid()),
    }
}

#[cfg(test)]
mod tests {
    use super::super::Operation;
    use super::*;
    use crate::config::{ModalConfig, ModalTarget, ResourcePlan};
    use serde_json::json;
    use std::time::Duration;

    fn controller() -> ModalConfig {
        ModalConfig {
            helper: Some("/bin/helper".into()),
            config_file: "/separate/profile".into(),
            profile: "build".into(),
            environment: "example".into(),
            app: "compile".into(),
            app_id: "ap-Example".into(),
            proxy_url: None,
            ca_file: None,
        }
    }

    #[test]
    fn create_uses_the_selected_integer_plan_and_validates_before_spawn() {
        let config = controller();
        let op = Bridge::new(&config, "generation", "operation");
        let target = ModalTarget::test_fixture();
        let mut plan = ResourcePlan {
            cpu_milli: 1001,
            cpu_limit_milli: Some(1003),
            memory_mib: 4096,
            memory_limit_mib: None,
        };
        let request = |resources: &ResourcePlan| {
            op.request(&Operation::Create(
                &target,
                resources,
                Duration::from_secs(60),
            ))
        };
        let frame: serde_json::Value = serde_json::from_slice(&request(&plan).unwrap()).unwrap();
        assert_eq!(frame["version"], 1);
        assert_eq!(frame["type"], "create");
        assert_eq!(
            frame["body"]["resources"],
            json!({
                "cpu_milli":1001, "cpu_limit_milli":1003,
                "memory_mib":4096, "memory_limit_mib":null,
            })
        );
        plan.memory_limit_mib = Some(4095);
        assert_eq!(request(&plan).unwrap_err().to_string(), "resource_invalid");
        plan.memory_limit_mib = Some(4096);
        plan.cpu_milli = 124;
        assert_eq!(request(&plan).unwrap_err().to_string(), "resource_invalid");
    }

    #[test]
    fn only_accepts_the_versioned_object_schema() {
        let config = controller();
        let op = Bridge::new(&config, "generation", "operation");
        let message = |kind: &str, body: &str| {
            format!(
                r#"{{"version":1,"operation_id":"operation","generation":"generation","type":"{kind}","body":{body}}}"#
            )
        };
        let ok = message("hello", r#"{"helper":"3","sdk":"1.7.1"}"#);
        assert!(matches!(
            op.decode(ok.as_bytes()).unwrap(),
            Reply::Hello { .. }
        ));
        for mismatched in [
            message("hello", r#"{"helper":"1","sdk":"1.7.1"}"#),
            message("hello", r#"{"helper":"2","sdk":"1.7.1"}"#),
            ok.replace("1.7.1", "1.7.0"),
            message("hello", r#"{"helper":"future","sdk":"sensitive-sentinel"}"#),
        ] {
            let error = op
                .decode(mismatched.as_bytes())
                .err()
                .expect("incompatible helper");
            assert_eq!(super::super::category(&error), "helper_version");
            assert_eq!(super::super::stage(&error), Some("hello"));
            assert!(!format!("{error:?}").contains("sentinel"));
        }
        for bad in [
            message("hello", r#"{"helper":2,"sdk":"1.7.1"}"#),
            message("hello", r#"{"helper":"1","sdk":null}"#),
            message("hello", r#"{"helper":"1","sdk":"1.7.1","extra":false}"#),
            message("hello", r#"{"helper":"1","helper":"3","sdk":"1.7.1"}"#),
            ok.replace("1.7.1", "1.7.0").replace(":1,", ":2,"),
            ok.replace("1.7.1", "1.7.0")
                .replace("operation\"", "another\""),
            ok.replace("operation\"", "unrelated\""),
            ok.replace(":1,", ":2,"),
            ok.replace(":1,", ":1,\"version\":1,"),
            ok.replace(":1,", ":1,\"spare\":true,"),
            ok.replace("hello", "prepared"),
            ok.replace("hello", "future"),
            ok.replace("1.7.1\"", "1.7.1\",\"sdk\":\"1.7.1\""),
            message("prepared", "[]"),
            message("prepared", r#"{"unused":true}"#),
            message("created", r#"{"sandbox_id":"unexpected"}"#),
            message("exec_started", r#"{"process_id":"ex-invalid"}"#),
            message(
                "failure",
                r#"{"category":"sensitive-sentinel","stage":"hello"}"#,
            ),
            message(
                "state",
                r#"{"sandbox_id":"sb-Id","state":"ready","process_status":"none","exit_code":null}"#,
            ),
            r#"[1,"operation","generation","hello",{"helper":"3","sdk":"1.7.1"}]"#.into(),
        ] {
            let error = op.decode(bad.as_bytes()).err().expect("malformed frame");
            assert_eq!(super::super::category(&error), "protocol");
            assert!(!format!("{error:?}").contains("sentinel"));
        }
        assert!(op.decode(&[0xff, 0xfe]).is_err());
        assert!(
            op.frame("exec", json!({"arg": "a".repeat(MAX_FRAME)}))
                .is_err()
        );
    }

    #[test]
    fn checks_state_against_requested_identity_and_process() {
        let state = || State {
            sandbox_id: "sb-Id".to_owned(),
            state: "ready".to_owned(),
            process_status: "exited".to_owned(),
            exit_code: Some(7),
            termination_reason: None,
        };
        assert!(state().validate(Some("sb-Id"), true).is_ok());
        assert!(state().validate(Some("sb-Other"), true).is_err());
        assert!(state().validate(Some("sb-Id"), false).is_err());
        for invalid in [
            State {
                state: "unknown".into(),
                ..state()
            },
            State {
                exit_code: Some(-1),
                ..state()
            },
            State {
                exit_code: Some(256),
                ..state()
            },
            State {
                exit_code: None,
                ..state()
            },
            State {
                process_status: "running".into(),
                ..state()
            },
            State {
                termination_reason: Some("secret".into()),
                ..state()
            },
        ] {
            assert!(invalid.validate(None, true).is_err());
        }
    }

    #[tokio::test]
    async fn rejects_invalid_header_lengths_without_waiting_for_a_body() {
        let config = controller();
        let op = Bridge::new(&config, "generation", "operation");
        for n in [0, MAX_FRAME as u32 + 1, u32::MAX] {
            let (mut tx, mut rx) = UnixStream::pair().unwrap();
            tx.write_u32(n).await.unwrap();
            let verdict =
                tokio::time::timeout(std::time::Duration::from_secs(1), op.receive(&mut rx)).await;
            assert!(matches!(verdict, Ok(Err(_))));
        }
    }
}
