use anyhow::ensure;
use serde::ser::SerializeStruct;
use serde::{Deserialize, Serialize, Serializer};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub(crate) type ControlRequestId = serde_json::Value;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ControlEnvelope {
    pub(crate) id: ControlRequestId,
    pub(crate) request: ControlRequest,
}

impl ControlEnvelope {
    pub(crate) fn status(id: ControlRequestId) -> Self {
        Self {
            id,
            request: ControlRequest::Status,
        }
    }

    pub(crate) fn release_start(id: ControlRequestId, params: ReleaseStartParams) -> Self {
        Self {
            id,
            request: ControlRequest::ReleaseStart(params),
        }
    }

    pub(crate) fn session_hold(id: ControlRequestId, params: SessionHoldParams) -> Self {
        Self {
            id,
            request: ControlRequest::SessionHold(params),
        }
    }

    pub(crate) fn shutdown(id: ControlRequestId, params: ShutdownParams) -> Self {
        Self {
            id,
            request: ControlRequest::Shutdown(params),
        }
    }

    #[cfg(test)]
    pub(crate) fn reap_now(id: ControlRequestId, params: ReapNowParams) -> Self {
        Self {
            id,
            request: ControlRequest::ReapNow(params),
        }
    }

    pub(crate) fn decode(value: &serde_json::Value) -> DecodedControlEnvelope {
        let id = value.get("id").cloned().unwrap_or(serde_json::Value::Null);
        let Some(method) = value.get("method").and_then(serde_json::Value::as_str) else {
            return DecodedControlEnvelope::UnknownMethod(id);
        };
        let params = value.get("params");
        let request = match method {
            "status" => ControlRequest::Status,
            "own" => match serde_json::from_value(params.cloned().unwrap_or_default()) {
                Ok(p) => ControlRequest::Own(p),
                Err(_) => return DecodedControlEnvelope::UnknownMethod(id),
            },
            "open_stream" => match serde_json::from_value(params.cloned().unwrap_or_default()) {
                Ok(p) => ControlRequest::OpenStream(p),
                Err(_) => return DecodedControlEnvelope::UnknownMethod(id),
            },
            "release_start" => ControlRequest::ReleaseStart(ReleaseStartParams {
                token: string_param(params, "token"),
            }),
            "session_hold" => ControlRequest::SessionHold(SessionHoldParams {
                token: string_param(params, "token"),
                kind: string_param(params, "kind"),
            }),
            "shutdown" => ControlRequest::Shutdown(ShutdownParams {
                token: string_param(params, "token"),
                reason: string_param(params, "reason"),
            }),
            "reap_now" => ControlRequest::ReapNow(ReapNowParams {
                token: string_param(params, "token"),
                dry_run: bool_param(params, "dry_run"),
            }),
            _ => return DecodedControlEnvelope::UnknownMethod(id),
        };
        DecodedControlEnvelope::Request(Self { id, request })
    }
}

impl Serialize for ControlEnvelope {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let has_params = !matches!(self.request, ControlRequest::Status);
        let mut state =
            serializer.serialize_struct("ControlEnvelope", if has_params { 3 } else { 2 })?;
        state.serialize_field("id", &self.id)?;
        state.serialize_field("method", self.request.method())?;
        match &self.request {
            ControlRequest::Status => {}
            ControlRequest::Own(params) => state.serialize_field("params", params)?,
            ControlRequest::OpenStream(params) => state.serialize_field("params", params)?,
            ControlRequest::ReleaseStart(params) => state.serialize_field("params", params)?,
            ControlRequest::SessionHold(params) => state.serialize_field("params", params)?,
            ControlRequest::Shutdown(params) => state.serialize_field("params", params)?,
            ControlRequest::ReapNow(params) => state.serialize_field("params", params)?,
        }
        state.end()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum DecodedControlEnvelope {
    Request(ControlEnvelope),
    UnknownMethod(ControlRequestId),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ControlRequest {
    Status,
    Own(OwnerParams),
    OpenStream(StreamParams),
    ReleaseStart(ReleaseStartParams),
    SessionHold(SessionHoldParams),
    Shutdown(ShutdownParams),
    ReapNow(ReapNowParams),
}

impl ControlRequest {
    pub(crate) fn method(&self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::Own(_) => "own",
            Self::OpenStream(_) => "open_stream",
            Self::ReleaseStart(_) => "release_start",
            Self::SessionHold(_) => "session_hold",
            Self::Shutdown(_) => "shutdown",
            Self::ReapNow(_) => "reap_now",
        }
    }

    pub(crate) fn auth_requirement(&self) -> AuthRequirement {
        match self {
            Self::Status => AuthRequirement::None,
            Self::Own(_) | Self::OpenStream(_) => AuthRequirement::ControlToken,
            Self::ReleaseStart(_) | Self::SessionHold(_) | Self::Shutdown(_) | Self::ReapNow(_) => {
                AuthRequirement::ControlToken
            }
        }
    }

    pub(crate) fn token(&self) -> Option<&str> {
        match self {
            Self::Status => None,
            Self::Own(p) => Some(&p.token),
            Self::OpenStream(p) => Some(&p.token),
            Self::ReleaseStart(params) => params.token.as_deref(),
            Self::SessionHold(params) => params.token.as_deref(),
            Self::Shutdown(params) => params.token.as_deref(),
            Self::ReapNow(params) => params.token.as_deref(),
        }
    }
}

/// Operator-defined child process, pinned for the duration of one owned boot.
/// Field order also fixes the JSON representation used for the profile digest.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct StreamProfile {
    pub argv: Vec<String>,
    pub cwd: String,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub allow_env: Vec<String>,
    pub pty: bool,
    pub required: bool,
}

fn absolute_path(value: &str) -> bool {
    let path = Path::new(value);
    path.is_absolute()
        && !value.contains('\0')
        && !path
            .components()
            .any(|c| c == std::path::Component::ParentDir)
}

impl StreamProfile {
    pub(crate) fn validate(&self) -> anyhow::Result<()> {
        ensure!(
            self.pty != self.required,
            "pipes must be required and terminals must be optional"
        );
        ensure!(
            self.pty || self.allow_env.is_empty(),
            "only terminals accept environment overrides"
        );
        ensure!(absolute_path(&self.cwd), "invalid profile cwd");
        ensure!(
            self.argv.first().is_some_and(|s| absolute_path(s))
                && self.argv.iter().all(|s| !s.contains('\0')),
            "invalid profile command"
        );
        for key in self.env.keys().chain(&self.allow_env) {
            crate::config::validate_env_key(key)?;
            ensure!(!key.starts_with("AW_"), "reserved profile environment key");
        }
        ensure!(
            !self.env.values().any(|s| s.contains('\0')),
            "invalid profile environment"
        );
        ensure!(
            self.allow_env.iter().collect::<BTreeSet<_>>().len() == self.allow_env.len(),
            "duplicate profile environment key"
        );
        Ok(())
    }

    pub(crate) fn validate_request(&self, params: &StreamParams) -> anyhow::Result<()> {
        ensure!(
            self.pty == params.size.is_some(),
            "invalid terminal parameters"
        );
        if let Some([cols, rows]) = params.size {
            ensure!(
                (2..=240).contains(&cols) && (1..=80).contains(&rows),
                "invalid terminal size"
            );
        }
        if let Some(path) = &params.cwd {
            ensure!(
                self.pty && absolute_path(path) && Path::new(path).starts_with(&self.cwd),
                "invalid terminal working directory"
            );
        }
        ensure!(
            params
                .env
                .iter()
                .all(|(key, value)| self.allow_env.contains(key) && !value.contains('\0')),
            "invalid stream environment"
        );
        Ok(())
    }
}

// Leave room for the owner, worker and draining streams in the agent's
// control connection budget. Each PTY can queue up to 1 MiB of input.
pub(crate) const MAX_OWNER_PTY_SLOTS: u16 = 64;

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct OwnerParams {
    pub(crate) token: String,
    pub(crate) pty_slots: u16,
    pub(crate) profiles: BTreeMap<String, StreamProfile>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct StreamParams {
    pub(crate) token: String,
    pub(crate) instance: String,
    pub(crate) profile: String,
    pub(crate) size: Option<[u16; 2]>,
    pub(crate) env: BTreeMap<String, String>,
    pub(crate) cwd: Option<String>,
}

// Never include profile commands, environment values or control tokens in diagnostics.
impl std::fmt::Debug for StreamProfile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamProfile")
            .field("pty", &self.pty)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for OwnerParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OwnerParams").finish_non_exhaustive()
    }
}

impl std::fmt::Debug for StreamParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamParams").finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct ReleaseStartParams {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) token: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct SessionHoldParams {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) kind: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct ShutdownParams {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct ReapNowParams {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) dry_run: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AuthRequirement {
    None,
    ControlToken,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct ControlErrorBody {
    pub(crate) code: String,
    pub(crate) message: String,
}

impl ControlErrorBody {
    pub(crate) fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub(crate) struct ControlSuccess<T> {
    pub(crate) id: ControlRequestId,
    pub(crate) ok: bool,
    pub(crate) result: T,
}

impl<T> ControlSuccess<T> {
    pub(crate) fn new(id: ControlRequestId, result: T) -> Self {
        Self {
            id,
            ok: true,
            result,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub(crate) struct ControlFailure {
    pub(crate) id: ControlRequestId,
    pub(crate) ok: bool,
    pub(crate) error: ControlErrorBody,
}

impl ControlFailure {
    pub(crate) fn new(
        id: ControlRequestId,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            id,
            ok: false,
            error: ControlErrorBody::new(code, message),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct SessionHoldResult {
    pub(crate) held: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct ReleaseStartResult {
    pub(crate) released: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct ShutdownResult {
    pub(crate) shutting_down: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub(crate) struct AgentStatus {
    #[serde(default)]
    pub(crate) start_held: bool,
    pub(crate) ready: bool,
    pub(crate) version: String,
    pub(crate) services: Vec<ServiceStatus>,
    pub(crate) ssh_bridge: BridgeStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) access_flow_relay: Option<AccessFlowRelayStatus>,
    pub(crate) idle_cleanup: Option<IdleCleanupStatus>,
    pub(crate) shutting_down: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct AccessFlowRelayStatus {
    pub(crate) state: AccessFlowRelayStateName,
    pub(crate) ready: bool,
    pub(crate) active_flows: usize,
    pub(crate) routes: Vec<AccessFlowRelayRouteStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) trust_failure: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct AccessFlowRelayRouteStatus {
    pub(crate) name: String,
    pub(crate) accepting: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) trust_mode: Option<access_tls_trust::TlsClientTrustMode>,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AccessFlowRelayStateName {
    Preparing,
    Accepting,
    Draining,
    Failed,
    Stopped,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct BridgeStatus {
    pub(crate) enabled: bool,
    pub(crate) ready: bool,
    pub(crate) active_streams: usize,
    pub(crate) active_sessions: usize,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub(crate) struct IdleCleanupStatus {
    pub(crate) owner: String,
    pub(crate) action: String,
    pub(crate) state: IdleStateName,
    pub(crate) idle_for_ms: Option<u128>,
    pub(crate) preserve: bool,
    pub(crate) preserve_reason: Option<String>,
    pub(crate) matched_processes: Vec<ProcessMatch>,
    pub(crate) last_reap_result: Option<ReapResult>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct ServiceStatus {
    pub(crate) name: String,
    pub(crate) required: bool,
    pub(crate) state: String,
    pub(crate) pid: Option<u32>,
    pub(crate) healthy: bool,
    pub(crate) restart_count: usize,
    pub(crate) last_error: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct ProcessMatch {
    pub(crate) pid: u32,
    pub(crate) comm: String,
    #[serde(default, skip)]
    pub(crate) start_time: Option<u64>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct ReapResult {
    pub(crate) dry_run: bool,
    pub(crate) would_terminate: Vec<ProcessMatch>,
    pub(crate) preserved: Vec<ProcessMatch>,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum IdleStateName {
    #[default]
    IdlePending,
    Attached,
    Preserved,
    ShutdownContainer,
    ReapUnpreservedProcesses,
}

fn string_param(params: Option<&serde_json::Value>, key: &str) -> Option<String> {
    params
        .and_then(|params| params.get(key))
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

fn bool_param(params: Option<&serde_json::Value>, key: &str) -> Option<bool> {
    params
        .and_then(|params| params.get(key))
        .and_then(serde_json::Value::as_bool)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn shell() -> StreamProfile {
        serde_json::from_value(json!({
            "argv":["/bin/bash","-i"],"cwd":"/work",
            "env":{"HOME":"/work"},"allow_env":["LANG","HISTFILE"],
            "pty":true,"required":false
        }))
        .unwrap()
    }

    fn open() -> StreamParams {
        StreamParams {
            token: "control-secret".into(),
            instance: "boot".into(),
            profile: "shell".into(),
            size: Some([100, 30]),
            env: [("HISTFILE".into(), String::new())].into(),
            cwd: Some("/work/subdir".into()),
        }
    }

    #[test]
    fn owner_control_requests_are_authenticated_strict_and_redacted() {
        let mut stream = open();
        stream.env.insert("LANG".into(), "synthetic-secret".into());
        let owner = OwnerParams {
            pty_slots: 2,
            token: stream.token.clone(),
            profiles: [("shell".into(), shell())].into(),
        };
        for request in [
            ControlRequest::Own(owner),
            ControlRequest::OpenStream(stream),
        ] {
            assert_eq!(request.auth_requirement(), AuthRequirement::ControlToken);
            assert_eq!(request.token(), Some("control-secret"));
            assert!(!format!("{request:?}").contains("secret"));
            let envelope = ControlEnvelope {
                id: json!(73),
                request,
            };
            let mut wire = serde_json::to_value(&envelope).unwrap();
            assert_eq!(
                ControlEnvelope::decode(&wire),
                DecodedControlEnvelope::Request(envelope)
            );
            wire["params"]["extra"] = json!(true);
            assert_eq!(
                ControlEnvelope::decode(&wire),
                DecodedControlEnvelope::UnknownMethod(json!(73))
            );
        }
    }

    #[test]
    fn profile_rejects_invalid_authority_and_nonabsolute_commands() {
        let profile = shell();
        profile.validate().unwrap();
        for invalid in [
            StreamProfile {
                argv: vec![],
                ..profile.clone()
            },
            StreamProfile {
                argv: vec!["bash".into()],
                ..profile.clone()
            },
            StreamProfile {
                cwd: "/work/../tmp".into(),
                ..profile.clone()
            },
            StreamProfile {
                required: true,
                ..profile.clone()
            },
            StreamProfile {
                pty: false,
                required: true,
                ..profile.clone()
            },
            StreamProfile {
                allow_env: vec!["AW_CONTAINER_CONTROL_TOKEN".into()],
                ..profile.clone()
            },
            StreamProfile {
                allow_env: vec!["FOO".into(), "FOO".into()],
                ..profile.clone()
            },
            StreamProfile {
                env: [("BAD=KEY".into(), "".into())].into(),
                ..profile.clone()
            },
        ] {
            assert!(invalid.validate().is_err());
        }
    }

    #[test]
    fn profile_bounds_terminal_directory_input_environment_and_dimensions() {
        let profile = shell();
        let valid = open();
        profile.validate_request(&valid).unwrap();
        for invalid in [
            StreamParams {
                cwd: Some("/workspace".into()),
                ..valid.clone()
            },
            StreamParams {
                cwd: Some("/work/../tmp".into()),
                ..valid.clone()
            },
            StreamParams {
                cwd: Some("work/subdir".into()),
                ..valid.clone()
            },
            StreamParams {
                size: None,
                ..valid.clone()
            },
            StreamParams {
                size: Some([1, 24]),
                ..valid.clone()
            },
            StreamParams {
                size: Some([80, 81]),
                ..valid.clone()
            },
            StreamParams {
                env: [("HOME".into(), "/tmp".into())].into(),
                ..valid.clone()
            },
            StreamParams {
                env: [("LANG".into(), "nul\0".into())].into(),
                ..valid.clone()
            },
        ] {
            assert!(profile.validate_request(&invalid).is_err());
        }
        let pipe = StreamProfile {
            pty: false,
            required: true,
            allow_env: vec![],
            ..profile
        };
        pipe.validate().unwrap();
        let mut pipe_request = StreamParams {
            size: None,
            env: BTreeMap::new(),
            ..valid
        };
        assert!(pipe.validate_request(&pipe_request).is_err());
        pipe_request.cwd = None;
        pipe.validate_request(&pipe_request).unwrap();
    }

    #[test]
    fn decodes_status_request_with_id() {
        let decoded = ControlEnvelope::decode(&json!({"id":"status","method":"status"}));
        assert_eq!(
            decoded,
            DecodedControlEnvelope::Request(ControlEnvelope::status(json!("status")))
        );
    }

    #[test]
    fn decodes_session_hold_request_params() {
        let decoded = ControlEnvelope::decode(
            &json!({"id":"session_hold","method":"session_hold","params":{"token":"secret","kind":"run"}}),
        );
        assert_eq!(
            decoded,
            DecodedControlEnvelope::Request(ControlEnvelope::session_hold(
                json!("session_hold"),
                SessionHoldParams {
                    token: Some("secret".into()),
                    kind: Some("run".into()),
                },
            ))
        );
    }

    #[test]
    fn decodes_shutdown_request_params() {
        let decoded = ControlEnvelope::decode(
            &json!({"id":"shutdown","method":"shutdown","params":{"token":"secret","reason":"gateway-stop"}}),
        );
        assert_eq!(
            decoded,
            DecodedControlEnvelope::Request(ControlEnvelope::shutdown(
                json!("shutdown"),
                ShutdownParams {
                    token: Some("secret".into()),
                    reason: Some("gateway-stop".into()),
                },
            ))
        );
    }

    #[test]
    fn decodes_reap_now_request_params() {
        let decoded = ControlEnvelope::decode(
            &json!({"id":"reap_now","method":"reap_now","params":{"token":"secret","dry_run":true}}),
        );
        assert_eq!(
            decoded,
            DecodedControlEnvelope::Request(ControlEnvelope::reap_now(
                json!("reap_now"),
                ReapNowParams {
                    token: Some("secret".into()),
                    dry_run: Some(true),
                },
            ))
        );
    }

    #[test]
    fn decode_uses_null_id_when_missing_and_echoes_present_id() {
        let decoded = ControlEnvelope::decode(&json!({"method":"status"}));
        assert_eq!(
            decoded,
            DecodedControlEnvelope::Request(ControlEnvelope::status(Value::Null))
        );

        let id = json!({"nested":["id",1]});
        let decoded = ControlEnvelope::decode(&json!({"id":id,"method":"status"}));
        assert_eq!(
            decoded,
            DecodedControlEnvelope::Request(ControlEnvelope::status(json!({"nested":["id",1]})))
        );
    }

    #[test]
    fn serializes_success_and_failure_responses() {
        let success = ControlSuccess::new(json!("status"), SessionHoldResult { held: true });
        assert_eq!(
            serde_json::to_value(success).unwrap(),
            json!({"id":"status","ok":true,"result":{"held":true}})
        );

        let failure = ControlFailure::new(Value::Null, "unknown_method", "unknown control method");
        assert_eq!(
            serde_json::to_value(failure).unwrap(),
            json!({"id":null,"ok":false,"error":{"code":"unknown_method","message":"unknown control method"}})
        );
    }

    #[test]
    fn serializes_gateway_requests_with_stable_method_and_params_names() {
        let status = ControlEnvelope::status(json!("status"));
        assert_eq!(
            serde_json::to_value(status).unwrap(),
            json!({"id":"status","method":"status"})
        );

        let hold = ControlEnvelope::session_hold(
            json!("session_hold"),
            SessionHoldParams {
                token: Some("secret".into()),
                kind: Some("run".into()),
            },
        );
        assert_eq!(
            serde_json::to_value(hold).unwrap(),
            json!({"id":"session_hold","method":"session_hold","params":{"token":"secret","kind":"run"}})
        );
    }

    #[test]
    fn agent_status_field_names_round_trip() {
        let value = json!({
            "ready": true,
            "start_held": false,
            "version": "0.2.0",
            "services": [{
                "name": "container-sshd",
                "required": true,
                "state": "running",
                "pid": 42,
                "healthy": true,
                "restart_count": 1,
                "last_error": null
            }],
            "ssh_bridge": {
                "enabled": true,
                "ready": true,
                "active_streams": 2,
                "active_sessions": 1
            },
            "idle_cleanup": {
                "owner": "agent",
                "action": "reap_processes",
                "state": "reap_unpreserved_processes",
                "idle_for_ms": 100,
                "preserve": false,
                "preserve_reason": null,
                "matched_processes": [{"pid": 1000, "comm": "tmux"}],
                "last_reap_result": {
                    "dry_run": true,
                    "would_terminate": [{"pid": 2000, "comm": "bash"}],
                    "preserved": []
                }
            },
            "shutting_down": false
        });
        let status: AgentStatus = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(status.ssh_bridge.active_sessions, 1);
        assert_eq!(
            status.idle_cleanup.as_ref().unwrap().state,
            IdleStateName::ReapUnpreservedProcesses
        );
        assert_eq!(serde_json::to_value(status).unwrap(), value);
    }

    #[test]
    fn idle_state_names_use_expected_snake_case_wire_values() {
        let cases = [
            (IdleStateName::IdlePending, "idle_pending"),
            (IdleStateName::Attached, "attached"),
            (IdleStateName::Preserved, "preserved"),
            (IdleStateName::ShutdownContainer, "shutdown_container"),
            (
                IdleStateName::ReapUnpreservedProcesses,
                "reap_unpreserved_processes",
            ),
        ];
        for (state, wire) in cases {
            assert_eq!(serde_json::to_value(state).unwrap(), json!(wire));
            assert_eq!(
                serde_json::from_value::<IdleStateName>(json!(wire)).unwrap(),
                state
            );
        }
    }

    #[test]
    fn missing_non_string_and_unknown_method_decode_as_unknown_method() {
        for value in [
            json!({"id":"missing"}),
            json!({"id":"non-string","method":123}),
            json!({"id":"unknown","method":"bogus"}),
        ] {
            let expected_id = value.get("id").cloned().unwrap();
            assert_eq!(
                ControlEnvelope::decode(&value),
                DecodedControlEnvelope::UnknownMethod(expected_id)
            );
        }
    }

    #[test]
    fn malformed_token_params_become_none_instead_of_decode_errors() {
        let decoded =
            ControlEnvelope::decode(&json!({"id":"hold","method":"session_hold","params":false}));
        assert_eq!(
            decoded,
            DecodedControlEnvelope::Request(ControlEnvelope::session_hold(
                json!("hold"),
                SessionHoldParams {
                    token: None,
                    kind: None,
                },
            ))
        );
    }
}
