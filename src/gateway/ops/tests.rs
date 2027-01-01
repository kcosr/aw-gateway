use super::*;
use crate::cli::{LaunchShowArgs, LaunchesArgs, RunArgs, StatusArg, TargetsArgs};
use crate::config::{GatewayConfig, LaunchVarConfig, LaunchVarType, LaunchVarValue};
use crate::context::RuntimeContext;
use crate::ssh_dispatch::{
    ClientBundleAction, ClientConfigAction, GatewayAction, KeyAction, KeySourceAction, RunAction,
    StatusAction, TargetSessionAction,
};
use std::collections::BTreeMap;

fn launch_var_config(var_type: LaunchVarType, values: Option<Vec<&str>>) -> LaunchVarConfig {
    LaunchVarConfig {
        var_type,
        required: false,
        default: None,
        values: values.map(|values| values.into_iter().map(str::to_string).collect()),
        description: None,
    }
}

fn assert_coerced_rendered(
    name: &str,
    var: LaunchVarConfig,
    value: CanonicalLaunchVarValue,
    expected: &str,
) {
    let rendered = value.coerce_for_config(name, &var).unwrap().rendered();
    assert_eq!(rendered, expected);
}

fn assert_coercion_error(
    name: &str,
    var: LaunchVarConfig,
    value: CanonicalLaunchVarValue,
    expected: &str,
) {
    let err = value.coerce_for_config(name, &var).unwrap_err();
    assert!(
        err.to_string().contains(expected),
        "expected {expected:?} in {err}"
    );
}

#[test]
fn apple_container_name_candidates_match_configured_fixed_and_ephemeral_names() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"
default_target = "dev"

[runtime]
type = "apple_container"

[context_vars.tenant]

[context_vars.region]

[target_defaults.container_agent]
control_socket = false

[targets.dev]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}-{context.tenant}"

[targets.dev.local_ssh]
backend = "published_port"
readiness = "ssh_only"

[targets.job]
image = "ubuntu/job"
mode = "ephemeral"
ephemeral_name = "worker-{context.tenant}-{session_id}"
stop_when_idle = true

[targets.job.local_ssh]
backend = "published_port"
readiness = "ssh_only"

[targets.optional]
image = "ubuntu/optional"
mode = "fixed"
name = "{image_slug}-{context.region}"

[targets.optional.local_ssh]
backend = "published_port"
readiness = "ssh_only"
"#,
    )
    .unwrap();
    let context = RuntimeContext::from_map(BTreeMap::from([("tenant".into(), "team-a".into())]));

    let candidates = apple_container_name_candidates(&cfg, &context).unwrap();
    let targets = cfg.effective_targets().unwrap();
    let fixed_name = targets
        .get("dev")
        .unwrap()
        .container_name_with_context(None, &context)
        .unwrap();
    let explicit_ephemeral_name = targets
        .get("job")
        .unwrap()
        .container_name_with_context(Some("abc123"), &context)
        .unwrap();

    assert!(candidates.matches(&fixed_name));
    assert!(candidates.matches(&explicit_ephemeral_name));
    assert!(!candidates.matches("worker-team-b-abc123"));
    assert!(!candidates.matches("ubuntu-optional-us-east"));
    assert!(!candidates.matches("unrelated"));

    let mut default_target = targets.get("job").unwrap().clone();
    default_target.image = "ubuntu/default-job".into();
    default_target.ephemeral_name = None;
    let default_ephemeral_name = default_target
        .container_name_with_context(Some("xyz789"), &context)
        .unwrap();
    let mut default_candidates = AppleContainerNameCandidates::default();
    insert_ephemeral_apple_container_candidate(
        &mut default_candidates,
        "default_job",
        &default_target,
        &context,
    )
    .unwrap();
    assert!(default_candidates.matches(&default_ephemeral_name));
    assert!(!default_candidates.matches("ubuntu-default-job"));
    assert!(!default_candidates.matches("ubuntu-default-job-"));
}

#[test]
fn canonical_launch_var_values_coerce_render_and_convert_defaults_for_config_types() {
    assert_coerced_rendered(
        "repo",
        launch_var_config(LaunchVarType::String, None),
        CanonicalLaunchVarValue::String("https://example.test/repo.git".into()),
        "https://example.test/repo.git",
    );
    assert_coerced_rendered(
        "mode",
        launch_var_config(LaunchVarType::Enum, Some(vec!["fast", "safe"])),
        CanonicalLaunchVarValue::String("safe".into()),
        "safe",
    );
    assert_coerced_rendered(
        "debug",
        launch_var_config(LaunchVarType::Boolean, None),
        CanonicalLaunchVarValue::String("true".into()),
        "true",
    );
    assert_coerced_rendered(
        "debug",
        launch_var_config(LaunchVarType::Boolean, None),
        CanonicalLaunchVarValue::String("false".into()),
        "false",
    );
    assert_coerced_rendered(
        "debug",
        launch_var_config(LaunchVarType::Boolean, None),
        CanonicalLaunchVarValue::Boolean(true),
        "true",
    );
    assert_coerced_rendered(
        "count",
        launch_var_config(LaunchVarType::Number, None),
        CanonicalLaunchVarValue::String("2.0".into()),
        "2",
    );
    assert_coerced_rendered(
        "count",
        launch_var_config(LaunchVarType::Number, None),
        CanonicalLaunchVarValue::String("+2".into()),
        "2",
    );
    assert_coerced_rendered(
        "count",
        launch_var_config(LaunchVarType::Number, None),
        CanonicalLaunchVarValue::String("001".into()),
        "001",
    );
    assert_coerced_rendered(
        "count",
        launch_var_config(LaunchVarType::Number, None),
        CanonicalLaunchVarValue::Number("3".into()),
        "3",
    );
    assert_coerced_rendered(
        "ratio",
        launch_var_config(LaunchVarType::Number, None),
        CanonicalLaunchVarValue::Number("1.5".into()),
        "1.5",
    );
    assert_coerced_rendered(
        "limit",
        launch_var_config(LaunchVarType::Number, None),
        CanonicalLaunchVarValue::from_config_default(&LaunchVarValue::Float(2.0)),
        "2",
    );

    assert_coercion_error(
        "count",
        launch_var_config(LaunchVarType::Number, None),
        CanonicalLaunchVarValue::String("abc".into()),
        "invalid number launch variable \"count\"",
    );
    assert_coercion_error(
        "count",
        launch_var_config(LaunchVarType::Number, None),
        CanonicalLaunchVarValue::String("NaN".into()),
        "invalid number launch variable \"count\"; expected finite number",
    );
    assert_coercion_error(
        "count",
        launch_var_config(LaunchVarType::Number, None),
        CanonicalLaunchVarValue::String("inf".into()),
        "invalid number launch variable \"count\"; expected finite number",
    );
    assert_coercion_error(
        "count",
        launch_var_config(LaunchVarType::Number, None),
        CanonicalLaunchVarValue::String("-inf".into()),
        "invalid number launch variable \"count\"; expected finite number",
    );
    assert_coercion_error(
        "debug",
        launch_var_config(LaunchVarType::Boolean, None),
        CanonicalLaunchVarValue::String("yes".into()),
        "invalid boolean launch variable \"debug\"; expected true or false",
    );
    assert_coercion_error(
        "repo",
        launch_var_config(LaunchVarType::String, None),
        CanonicalLaunchVarValue::Boolean(true),
        "invalid string launch variable \"repo\"; expected string",
    );
    assert_coercion_error(
        "repo",
        launch_var_config(LaunchVarType::String, None),
        CanonicalLaunchVarValue::String("line\nbreak".into()),
        "invalid launch variable \"repo\"; must not contain NUL, LF, or CR",
    );
    assert_coercion_error(
        "repo",
        launch_var_config(LaunchVarType::String, None),
        CanonicalLaunchVarValue::String("bad\0value".into()),
        "invalid launch variable \"repo\"; must not contain NUL, LF, or CR",
    );
    assert_coercion_error(
        "mode",
        launch_var_config(LaunchVarType::Enum, Some(vec!["fast", "safe"])),
        CanonicalLaunchVarValue::Boolean(true),
        "invalid enum launch variable \"mode\"; expected string",
    );
    assert_coercion_error(
        "mode",
        launch_var_config(LaunchVarType::Enum, Some(vec!["fast", "safe"])),
        CanonicalLaunchVarValue::String("safe\r".into()),
        "invalid launch variable \"mode\"; must not contain NUL, LF, or CR",
    );
    assert_coercion_error(
        "count",
        launch_var_config(LaunchVarType::Number, None),
        CanonicalLaunchVarValue::Boolean(true),
        "invalid number launch variable \"count\"",
    );
}

#[test]
fn canonical_launch_var_json_constructors_preserve_http_scalar_rules() {
    assert_eq!(
        CanonicalLaunchVarValue::from_json_string("repo".into()),
        CanonicalLaunchVarValue::String("repo".into())
    );
    assert_eq!(
        CanonicalLaunchVarValue::from_json_bool(true),
        CanonicalLaunchVarValue::Boolean(true)
    );
    assert_eq!(
        CanonicalLaunchVarValue::from_json_number("count", Some(3), Some(3.0)).unwrap(),
        CanonicalLaunchVarValue::Number("3".into())
    );
    assert_eq!(
        CanonicalLaunchVarValue::from_json_number("ratio", None, Some(1.5)).unwrap(),
        CanonicalLaunchVarValue::Number("1.5".into())
    );

    let err = CanonicalLaunchVarValue::from_json_number("count", None, None).unwrap_err();
    assert_eq!(
        err,
        "invalid launch variable \"count\": number must be finite"
    );
    let err =
        CanonicalLaunchVarValue::from_json_number("count", None, Some(f64::INFINITY)).unwrap_err();
    assert_eq!(
        err,
        "invalid launch variable \"count\": number must be finite"
    );
}

#[test]
fn operation_error_display_preserves_messages_and_source() {
    for (err, expected) in [
        (
            OperationError::invalid_request("missing argument"),
            "missing argument",
        ),
        (
            OperationError::disabled_action("http action \"run\" is disabled"),
            "http action \"run\" is disabled",
        ),
        (
            OperationError::unknown_launch("unknown launch \"repo\""),
            "unknown launch \"repo\"",
        ),
        (
            OperationError::invalid_launch_variable("missing required launch variable \"repo\""),
            "missing required launch variable \"repo\"",
        ),
        (
            OperationError::invalid_session("invalid session id \"../bad\""),
            "invalid session id \"../bad\"",
        ),
    ] {
        assert_eq!(err.to_string(), expected);
        assert!(std::error::Error::source(&err).is_none());
    }

    let err = OperationError::operation_failed(anyhow::anyhow!("runtime failed"));
    assert_eq!(err.to_string(), "runtime failed");
    assert!(std::error::Error::source(&err).is_some());
}

#[test]
fn operation_failure_classifier_preserves_typed_runtime_failures() {
    let err = OperationError::operation_failed(anyhow::Error::new(
        crate::gateway::failures::AgentNotReady,
    ));
    assert!(matches!(err, OperationError::AgentNotReady { .. }));
    assert_eq!(err.to_string(), "container agent did not become ready");
    assert!(std::error::Error::source(&err).is_some());

    let err = OperationError::operation_failed(anyhow::Error::new(
        crate::gateway::failures::ContainerNotFound::after_start(),
    ));
    assert!(matches!(err, OperationError::ContainerNotFound { .. }));
    assert_eq!(err.to_string(), "container did not exist after start");

    let err = OperationError::operation_failed(anyhow::Error::new(
        crate::runtime::GatewayLabelError::Missing {
            key: "io.aw-gateway.target".into(),
        },
    ));
    assert!(matches!(err, OperationError::ContainerLabelMismatch { .. }));
    assert_eq!(
        err.to_string(),
        "container missing required label \"io.aw-gateway.target\""
    );
}

#[test]
fn operation_error_constructors_set_expected_variants() {
    assert!(matches!(
        OperationError::invalid_request("x"),
        OperationError::InvalidRequest { .. }
    ));
    assert!(matches!(
        OperationError::disabled_action("x"),
        OperationError::DisabledAction { .. }
    ));
    assert!(matches!(
        OperationError::unknown_launch("x"),
        OperationError::UnknownLaunch { .. }
    ));
    assert!(matches!(
        OperationError::invalid_launch_variable("x"),
        OperationError::InvalidLaunchVariable { .. }
    ));
    assert!(matches!(
        OperationError::invalid_session("x"),
        OperationError::InvalidSession { .. }
    ));
    assert!(matches!(
        OperationError::operation_failed(anyhow::anyhow!("x")),
        OperationError::OperationFailed { .. }
    ));
}

#[test]
fn launch_lookup_distinguishes_missing_launch_from_invalid_launch_config() {
    let cfg: GatewayConfig = toml::from_str(
        r#"
schema_version = "1"

[targets.default]
image = "ubuntu/dev"
mode = "fixed"
name = "{image_slug}"

[launches.agent]
use = ["missing-template"]
target = "default"
command = ["true"]
"#,
    )
    .unwrap();

    let err = lookup_launch(&cfg, "missing", Origin::LocalCli).unwrap_err();
    assert!(matches!(
        err,
        OperationError::UnknownLaunch { ref message }
            if message == "unknown launch \"missing\""
    ));

    let err = lookup_launch(&cfg, "agent", Origin::LocalCli).unwrap_err();
    assert!(matches!(err, OperationError::OperationFailed { .. }));
    assert!(
        err.to_string()
            .contains("launch \"agent\" uses launch template \"missing-template\""),
        "{err}"
    );
}

#[test]
fn constructs_targets_request_without_rendering_flags() {
    assert_eq!(
        GatewayOperation::from_targets_args(TargetsArgs { json: true }),
        GatewayOperation::Targets
    );
}

#[test]
fn constructs_status_and_status_all_requests_without_json() {
    assert_eq!(
        GatewayOperation::from_status_args(StatusArg {
            #[cfg(feature = "peer")]
            operation_id: None,
            target: Some("dev".into()),
            all: false,
            json: true,
            session_id: Some("abc123".into()),
        }),
        GatewayOperation::Status {
            target: Some("dev".into()),
            session_id: Some("abc123".into()),
        }
    );
    assert_eq!(
        GatewayOperation::from_status_args(StatusArg {
            #[cfg(feature = "peer")]
            operation_id: None,
            target: None,
            all: true,
            json: true,
            session_id: None,
        }),
        GatewayOperation::StatusAll
    );
}

#[test]
fn constructs_run_request() {
    let operation = GatewayOperation::from_run_args(RunArgs {
        #[cfg(feature = "peer")]
        operation_id: None,
        #[cfg(feature = "peer")]
        detach: false,
        #[cfg(feature = "peer")]
        json: false,
        target: Some("dev".into()),
        session_id: Some("abc123".into()),
        cwd: Some("/work".into()),
        command: vec!["cargo".into(), "test".into()],
    })
    .unwrap();
    assert_eq!(
        operation,
        GatewayOperation::Run {
            target: Some("dev".into()),
            session_id: Some("abc123".into()),
            cwd: Some("/work".into()),
            command: vec!["cargo".into(), "test".into()],
            options: OperationExecutionOptions::STREAM,
        }
    );
}

#[test]
fn constructs_launch_discovery_requests_without_json() {
    assert_eq!(
        GatewayOperation::from_launches_args(LaunchesArgs { json: true }),
        GatewayOperation::Launches
    );
    assert_eq!(
        GatewayOperation::from_launch_show_args(LaunchShowArgs {
            name: "repo-shell".into(),
            json: true,
        }),
        GatewayOperation::LaunchShow {
            name: "repo-shell".into(),
        }
    );
}

#[test]
fn constructs_launch_run_request() {
    assert_eq!(
        GatewayOperation::launch_run(
            "repo-shell".into(),
            Some("abc123".into()),
            SuppliedLaunchVars::from_cli_pairs(vec!["repo=https://example.test/repo.git".into()])
                .unwrap(),
            LaunchPassthroughArgs::default(),
        ),
        GatewayOperation::Launch {
            name: "repo-shell".into(),
            session_id: Some("abc123".into()),
            vars: SuppliedLaunchVars::from_cli_pairs(vec![
                "repo=https://example.test/repo.git".into()
            ])
            .unwrap(),
            args: LaunchPassthroughArgs::default(),
            options: OperationExecutionOptions::STREAM,
        }
    );
}

fn assert_ssh_operation_request(
    action: GatewayAction,
    operation: GatewayOperation,
    render: SshRenderOptions,
) {
    assert_eq!(
        SshGatewayOperation::from_action(&action).unwrap(),
        Some(SshGatewayOperation { operation, render })
    );
}

#[test]
fn constructs_operation_requests_from_ssh_actions() {
    assert_ssh_operation_request(
        GatewayAction::Up(Some("dev".into())),
        GatewayOperation::Up {
            target: Some("dev".into()),
            session_id: None,
            vars: SuppliedTargetVars::default(),
        },
        SshRenderOptions::default(),
    );
    assert_ssh_operation_request(
        GatewayAction::Run(RunAction {
            target: Some("dev".into()),
            session_id: Some("abc123".into()),
            cwd: Some("/work".into()),
            command: vec!["cargo".into(), "test".into()],
        }),
        GatewayOperation::from_run_args(RunArgs {
            #[cfg(feature = "peer")]
            operation_id: None,
            #[cfg(feature = "peer")]
            detach: false,
            #[cfg(feature = "peer")]
            json: false,
            target: Some("dev".into()),
            session_id: Some("abc123".into()),
            cwd: Some("/work".into()),
            command: vec!["cargo".into(), "test".into()],
        })
        .unwrap(),
        SshRenderOptions::default(),
    );
    assert_ssh_operation_request(
        GatewayAction::LaunchRun {
            name: "repo-shell".into(),
            session_id: Some("abc123".into()),
            vars: vec!["repo=https://example.test/repo.git".into()],
            args: vec!["--skill".into(), "fresh-eyes".into()],
        },
        GatewayOperation::launch_run(
            "repo-shell".into(),
            Some("abc123".into()),
            SuppliedLaunchVars::from_cli_pairs(vec!["repo=https://example.test/repo.git".into()])
                .unwrap(),
            LaunchPassthroughArgs::from_strings(vec!["--skill".into(), "fresh-eyes".into()])
                .unwrap(),
        ),
        SshRenderOptions::default(),
    );
    assert_ssh_operation_request(
        GatewayAction::Status(StatusAction {
            target: Some("dev".into()),
            all: false,
        }),
        GatewayOperation::from_status_args(StatusArg {
            #[cfg(feature = "peer")]
            operation_id: None,
            target: Some("dev".into()),
            all: false,
            json: false,
            session_id: None,
        }),
        SshRenderOptions::default(),
    );
    assert_ssh_operation_request(
        GatewayAction::Status(StatusAction {
            target: None,
            all: true,
        }),
        GatewayOperation::from_status_args(StatusArg {
            #[cfg(feature = "peer")]
            operation_id: None,
            target: None,
            all: true,
            json: false,
            session_id: None,
        }),
        SshRenderOptions::default(),
    );
    assert_ssh_operation_request(
        GatewayAction::Stop(crate::ssh_dispatch::TargetSessionAction {
            target: Some("dev".into()),
            session_id: Some("abc123".into()),
        }),
        GatewayOperation::Stop {
            target: Some("dev".into()),
            session_id: Some("abc123".into()),
        },
        SshRenderOptions::default(),
    );
    assert_ssh_operation_request(
        GatewayAction::Remove(crate::ssh_dispatch::TargetSessionAction {
            target: Some("dev".into()),
            session_id: Some("abc123".into()),
        }),
        GatewayOperation::Remove {
            target: Some("dev".into()),
            session_id: Some("abc123".into()),
        },
        SshRenderOptions::default(),
    );
    assert_ssh_operation_request(
        GatewayAction::SetDefault("fedora-dev".into()),
        GatewayOperation::SetDefault {
            target_or_image: "fedora-dev".into(),
        },
        SshRenderOptions::default(),
    );
    assert_ssh_operation_request(
        GatewayAction::ShowDefault,
        GatewayOperation::ShowDefault,
        SshRenderOptions::default(),
    );
    assert_ssh_operation_request(
        GatewayAction::ResetDefault,
        GatewayOperation::ResetDefault,
        SshRenderOptions::default(),
    );
    assert_ssh_operation_request(
        GatewayAction::ClientConfig(ClientConfigAction {
            target: Some("dev".into()),
            identity_file: Some("/tmp/id".into()),
        }),
        GatewayOperation::ClientConfig {
            target: Some("dev".into()),
            identity_file: Some(PathBuf::from("/tmp/id")),
            origin: client::ClientConfigOrigin::SshDispatch,
        },
        SshRenderOptions::default(),
    );
}

#[test]
fn preserves_ssh_render_options_for_metadata_actions() {
    for json in [false, true] {
        assert_ssh_operation_request(
            GatewayAction::Launches { json },
            GatewayOperation::from_launches_args(LaunchesArgs { json: false }),
            SshRenderOptions { json },
        );
        assert_ssh_operation_request(
            GatewayAction::Targets { json },
            GatewayOperation::from_targets_args(TargetsArgs { json: false }),
            SshRenderOptions { json },
        );
        assert_ssh_operation_request(
            GatewayAction::LaunchShow {
                name: "repo-shell".into(),
                json,
            },
            GatewayOperation::from_launch_show_args(LaunchShowArgs {
                name: "repo-shell".into(),
                json: false,
            }),
            SshRenderOptions { json },
        );
    }
}

#[test]
fn status_ssh_requests_ignore_transport_json_and_render_as_status_operations() {
    assert_ssh_operation_request(
        GatewayAction::Status(StatusAction {
            target: Some("dev".into()),
            all: false,
        }),
        GatewayOperation::Status {
            target: Some("dev".into()),
            session_id: None,
        },
        SshRenderOptions::default(),
    );
    assert_ssh_operation_request(
        GatewayAction::Status(StatusAction {
            target: None,
            all: true,
        }),
        GatewayOperation::StatusAll,
        SshRenderOptions::default(),
    );
}

#[test]
fn non_operation_ssh_actions_are_deferred() {
    for action in [
        GatewayAction::Connect(TargetSessionAction {
            target: Some("dev".into()),
            session_id: Some("abc123".into()),
        }),
        GatewayAction::AddKey(KeyAction {
            target: Some("dev".into()),
            public_key: Some("-".into()),
        }),
        GatewayAction::AddHostKey(KeySourceAction {
            public_key: Some("-".into()),
        }),
        GatewayAction::AddContainerKey(KeyAction {
            target: Some("dev".into()),
            public_key: Some("-".into()),
        }),
        GatewayAction::ClientBundle(ClientBundleAction {
            target: Some("dev".into()),
            identity_file: Some("/tmp/id".into()),
            rotate_key: true,
        }),
        GatewayAction::Help,
    ] {
        assert_eq!(SshGatewayOperation::from_action(&action).unwrap(), None);
    }
}

#[test]
fn ssh_launch_var_conversion_errors_remain_typed() {
    let err = SshGatewayOperation::from_action(&GatewayAction::LaunchRun {
        name: "repo-shell".into(),
        session_id: None,
        vars: vec!["repo=a".into(), "repo=b".into()],
        args: Vec::new(),
    })
    .unwrap_err();
    assert!(matches!(err, OperationError::InvalidLaunchVariable { .. }));
    assert_eq!(err.to_string(), "duplicate launch variable \"repo\"");
}

#[test]
fn launch_var_conversion_uses_existing_cli_pair_validation() {
    let err = SshGatewayOperation::from_action(&GatewayAction::LaunchRun {
        name: "repo-shell".into(),
        session_id: None,
        vars: vec!["repo".into()],
        args: Vec::new(),
    })
    .unwrap_err();
    assert!(matches!(err, OperationError::InvalidLaunchVariable { .. }));
    assert_eq!(err.to_string(), "--var must be key=value");
}

#[test]
fn modal_launch_renders_only_typed_variables_and_literal_arguments() {
    let launch: LaunchConfig = toml::from_str(
        r#"
target = "builder"
command = ["build", "--threads={var.threads}", "{args}"]
allow_args = true
cwd = "/work/{var.directory}"
env = { THREADS = "{var.threads}" }
vars.directory = { type = "string", required = true }
vars.threads = { type = "number", default = 3 }
"#,
    )
    .unwrap();
    let supplied = SuppliedLaunchVars::from_cli_pairs(vec!["directory=my code".into()]).unwrap();
    let values = resolve_launch_vars("compile", &launch, &supplied).unwrap();
    let args = LaunchPassthroughArgs::from_strings(vec!["{var.threads}".into(), "$HOME x".into()])
        .unwrap();
    let action = builder::launch(
        "/default",
        "compile".into(),
        &launch,
        values,
        &args,
        OperationExecutionOptions::STREAM,
    )
    .unwrap();
    let modal::Action::Exec {
        launch,
        argv,
        cwd,
        env,
    } = action
    else {
        panic!("expected foreground exec");
    };
    assert_eq!(launch.as_deref(), Some("compile"));
    assert_eq!(argv, ["build", "--threads=3", "{var.threads}", "$HOME x"]);
    assert_eq!(cwd, "/work/my code");
    assert_eq!(env, BTreeMap::from([("THREADS".into(), "3".into())]));
}

#[test]
fn modal_launch_revalidates_rendered_fields_and_execution_mode() {
    let mut launch: LaunchConfig = toml::from_str(
        r#"
target = "builder"
command = ["build", "{args}"]
allow_args = true
cwd = "/work/{var.directory}"
env = { NAME = "{var.name}" }
"#,
    )
    .unwrap();
    let plan = |launch: &LaunchConfig, mode, directory: &str, name: &str, arg: &str| {
        let values = BTreeMap::from([
            ("directory".into(), directory.to_owned()),
            ("name".into(), name.to_owned()),
        ]);
        let args = LaunchPassthroughArgs::from_strings(vec![arg.to_owned()]).unwrap();
        builder::launch("/default", "compile".into(), launch, values, &args, mode)
    };
    let stream = OperationExecutionOptions::STREAM;
    assert!(plan(&launch, stream, "../other", "ok", "arg").is_err());
    assert!(plan(&launch, stream, "src", "bad\0value", "arg").is_err());
    assert!(plan(&launch, stream, "src", "ok", &"a".repeat(65536)).is_err());
    for mode in [
        OperationExecutionOptions::DETACH,
        OperationExecutionOptions::WAIT,
    ] {
        assert!(matches!(
            plan(&launch, mode, "src", "ok", "arg"),
            Err(OperationError::DisabledAction { .. })
        ));
    }
    launch.cwd = None;
    let action = plan(&launch, stream, "src", "ok", "arg").unwrap();
    assert!(matches!(action, modal::Action::Exec { ref cwd, .. } if cwd == "/default"));
    launch
        .env
        .insert("MODAL_CONFIG_PATH".into(), "reserved".into());
    assert!(plan(&launch, stream, "src", "ok", "arg").is_err());
}

#[test]
fn unsupported_inventory_version_has_no_inferred_session_or_target() {
    let status = InventoryStatus::StateVersion;
    let mut error = serde_json::json!({
        "kind":"modal_inventory_error", "reason":"state_version", "next_action":"inspect",
    });
    assert_eq!(status.error_row(false).as_ref(), Some(&error));
    error["decision"] = "error".into();
    assert_eq!(status.error_row(true).as_ref(), Some(&error));
    assert!(
        status
            .finish("partial")
            .unwrap_err()
            .to_string()
            .contains("matching")
    );
    assert!(InventoryStatus::Complete.error_row(false).is_none());
    assert!(InventoryStatus::Partial.error_row(true).is_none());
}

fn variable_config() -> GatewayConfig {
    let text = format!(
        r#"
schema_version = "1"
default_target = "dev"
[targets.dev]
image = "local/dev"
mode = "fixed"
name = "dev"
{}
"#,
        crate::gateway::tests::builder_config(std::path::Path::new("/opt/fake-helper"))
    );
    let cfg: GatewayConfig = toml::from_str(&text).unwrap();
    cfg.validate().unwrap();
    cfg
}

#[test]
fn target_pairs_allow_both_cli_forms_and_preserve_guest_arguments() {
    use crate::cli::{GatewayArgs, GatewayCommand};
    use clap::Parser;
    let parse = |args: &[&str]| {
        GatewayArgs::try_parse_from(std::iter::once("aw-gateway").chain(args.iter().copied()))
    };
    let up = parse(&[
        "up",
        "--var=build.cpu=0.125",
        "--json",
        "builder",
        "--var",
        "memory=8=9",
    ])
    .unwrap();
    let Some(GatewayCommand::Up(up)) = up.command else {
        panic!("expected up")
    };
    assert!(up.json);
    let supplied = SuppliedTargetVars::from_cli_pairs(up.vars)
        .unwrap()
        .into_values();
    assert_eq!(supplied["build.cpu"], "0.125");
    assert_eq!(supplied["memory"], "8=9");
    let duplicate = parse(&["up", "builder", "--var", "x=one", "--var=x=two"]).unwrap();
    let Some(GatewayCommand::Up(up)) = duplicate.command else {
        panic!("expected up")
    };
    let error = SuppliedTargetVars::from_cli_pairs(up.vars)
        .unwrap_err()
        .to_string();
    assert!(error.contains("duplicate target variable") && !error.contains("two"));
    for command in ["status", "stop", "remove", "reconcile", "cp", "run"] {
        assert!(
            parse(&[command, "builder", "--var=x=y"]).is_err(),
            "{command}"
        );
    }
    let run = parse(&["run", "builder", "--", "build", "--var=cpu=guest"]).unwrap();
    let Some(GatewayCommand::Run(run)) = run.command else {
        panic!("expected run")
    };
    assert_eq!(run.command, ["build", "--var=cpu=guest"]);
    let help = parse(&["up", "--help"]).unwrap_err().to_string();
    for hint in ["--var", "targets --json", "--session-id", "retries"] {
        assert!(help.contains(hint), "{help}");
    }
}

#[test]
fn target_pairs_enforce_name_and_value_syntax_without_changing_launch_rules() {
    for pair in [
        "",
        "key",
        "=private",
        ".x=private",
        "-x=private",
        "bad key=private",
        "empty=",
    ] {
        let error = SuppliedTargetVars::from_cli_pairs(vec![pair.into()]).unwrap_err();
        assert!(error.to_string().contains("target variable"), "{error}");
        assert!(!error.to_string().contains("private"));
    }
    for size in [64, 65] {
        let pair = format!("{}=value", "x".repeat(size));
        assert_eq!(
            SuppliedTargetVars::from_cli_pairs(vec![pair.clone()]).is_ok(),
            size == 64
        );
        SuppliedLaunchVars::from_cli_pairs(vec![pair]).unwrap();
    }
    let launch = SuppliedLaunchVars::from_cli_pairs(vec!["empty=".into()]).unwrap();
    assert_eq!(
        launch.get("empty"),
        Some(&CanonicalLaunchVarValue::String(String::new()))
    );
}

#[test]
fn resource_selection_is_exact_and_independent_of_launch_values() {
    let cfg = variable_config();
    let target = &cfg.modal_targets()["builder"];
    let select = |values: &[(&str, &str)]| {
        let vars = values
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        builder::select_resources(target, &vars)
    };
    let chosen = select(&[("build.cpu", "0.125")]).unwrap();
    assert_eq!(chosen.resources.cpu_milli, 125);
    assert_eq!(chosen.resources.cpu_limit_milli, Some(8000));
    assert_eq!(chosen.resources.memory_mib, 16384);
    assert_eq!(chosen.resources.memory_limit_mib, Some(16384));
    let chosen = select(&[("build.cpu", "8"), ("memory", "8192")]).unwrap();
    assert_eq!(chosen.resources.memory_mib, 8192);
    assert_eq!(chosen.resources.memory_limit_mib, Some(8192));
    for (pairs, field) in [
        (vec![], "build.cpu"),
        (vec![("build.cpu", "8.0")], "build.cpu"),
        (vec![("build.cpu", " 8")], "build.cpu"),
        (vec![("build.cpu", "{var.memory}")], "build.cpu"),
        (vec![("Build.cpu", "8")], "Build.cpu"),
        (vec![("private_var", "build")], "private_var"),
    ] {
        let err = select(&pairs).unwrap_err();
        assert_eq!(err.reason, "invalid_target_variable");
        assert_eq!(err.field, field);
        assert_eq!(err.to_string(), "invalid_target_variable");
    }
    let launch: LaunchConfig = toml::from_str(
        r#"
        target = "builder"
        command = ["build", "{var.memory}"]
        vars.memory = { type = "number", default = 12 }
    "#,
    )
    .unwrap();
    assert_eq!(
        resolve_launch_vars("test", &launch, &SuppliedLaunchVars::default()).unwrap()["memory"],
        "12"
    );
    let supplied = SuppliedLaunchVars::from_cli_pairs(vec!["memory=2.0".into()]).unwrap();
    assert_eq!(
        resolve_launch_vars("test", &launch, &supplied).unwrap()["memory"],
        "2"
    );
}

#[tokio::test]
async fn target_variables_require_explicit_supported_local_target_before_runtime() {
    for (origin, target) in [
        (Origin::Http, Some("dev")),
        (Origin::Ssh, Some("builder")),
        (Origin::Ssh, None),
        (Origin::LocalCli, None),
        (Origin::LocalCli, Some("local/dev")),
        (Origin::LocalCli, Some("dev")),
        (Origin::LocalCli, Some("im-EXAMPLE")),
        (Origin::LocalCli, Some("missing")),
    ] {
        let op = GatewayOperation::Up {
            target: target.map(str::to_owned),
            session_id: None,
            vars: SuppliedTargetVars::from_cli_pairs(vec!["build.cpu=private".into()]).unwrap(),
        };
        let error = execute_operation(variable_config(), origin, op, RuntimeContext::empty(), None)
            .await
            .unwrap_err();
        assert!(!error.to_string().contains("private"));
        if origin == Origin::LocalCli {
            assert!(matches!(error, OperationError::InvalidRequest { .. }));
            assert!(error.to_string().contains("build.cpu"));
        } else {
            assert!(matches!(error, OperationError::DisabledAction { .. }));
        }
    }
}

#[tokio::test]
async fn missing_required_variable_fails_before_id_generation() {
    let error = execute_operation(
        variable_config(),
        Origin::LocalCli,
        GatewayOperation::Up {
            target: Some("builder".into()),
            session_id: None,
            vars: SuppliedTargetVars::default(),
        },
        RuntimeContext::empty(),
        None,
    )
    .await
    .unwrap_err();
    assert!(matches!(error, OperationError::InvalidRequest { .. }));
    let message = error.to_string();
    for expected in ["build.cpu", "invalid_target_variable", "targets --json"] {
        assert!(message.contains(expected), "{message}");
    }
}
