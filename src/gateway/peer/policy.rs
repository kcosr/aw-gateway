//! Who may open which profile on the peer listener, and what a command may be.
//! The Podman adapter checks a merged container target, and a hosted target is
//! checked here. This module also checks the listener's own settings, its callers
//! and every launch a profile exports. Presented keys and configured digests never
//! appear in errors or debug output.
use super::podman;
use crate::config::{
    GatewayConfig, LaunchConfig, LaunchVarType, ModalTarget, PeerBackend, parse_duration,
};
use crate::gateway::execution::render_launch_command;
use crate::gateway::ops::{
    CanonicalLaunchVarValue, LaunchPassthroughArgs, SuppliedLaunchVars, resolve_target_vars,
};
use crate::secret::constant_time_eq;
use crate::template;
use anyhow::{Context, bail, ensure};
use serde::de::IgnoredAny;
use serde::{Deserialize, Deserializer};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// What a profile may grant besides its named launches.
const CAPABILITIES: [&str; 3] = ["upload", "download", "run"];
const MAX_NAME_BYTES: usize = 64;
const MAX_TOKEN_BYTES: usize = 4096;
const MAX_ARGS: usize = 256;
const MAX_ARGV_BYTES: usize = 32 * 1024;

/// The `[http]` table of a Gateway that serves peer sessions.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub listen: SocketAddr,
    /// Required unless `listen` is a loopback address.
    #[serde(default)]
    pub tls: Option<Tls>,
    /// Sessions of all callers together.
    pub max_sessions: usize,
    #[serde(deserialize_with = "duration")]
    pub max_lifetime: Duration,
    #[serde(deserialize_with = "duration")]
    pub idle_timeout: Duration,
    #[serde(deserialize_with = "duration")]
    pub command_timeout: Duration,
    #[serde(default)]
    pub callers: BTreeMap<String, Caller>,
    #[serde(default)]
    pub profiles: BTreeMap<String, Profile>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tls {
    pub cert_chain: PathBuf,
    pub private_key: PathBuf,
}

/// One stable identity. Rotate a key by listing its successor's digest beside it.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Caller {
    pub max_sessions: usize,
    #[serde(default)]
    pub profiles: Vec<String>,
    /// Named local container targets visible to this caller over the workspace API.
    #[serde(default)]
    pub workspace_targets: Vec<String>,
    #[serde(default)]
    pub workspace_actions: Vec<String>,
    /// Lowercase hexadecimal SHA-256 of each accepted bearer key.
    #[serde(default)]
    pub token_hashes: Vec<String>,
}

impl std::fmt::Debug for Caller {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Caller")
            .field("max_sessions", &self.max_sessions)
            .field("profiles", &self.profiles)
            .field("workspace_targets", &self.workspace_targets)
            .field("workspace_actions", &self.workspace_actions)
            .field(
                "token_hashes",
                &format_args!("<{} redacted>", self.token_hashes.len()),
            )
            .finish()
    }
}

/// What a caller may do in a session: one fixed target, its named launches and capabilities.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub target: String,
    /// Where the target runs. Podman unless the profile says otherwise, and a
    /// client must name the same backend to open a session.
    #[serde(default)]
    pub backend: PeerBackend,
    #[serde(default)]
    pub launches: Vec<String>,
    /// Any of `upload`, `download` and `run`.
    #[serde(default)]
    pub capabilities: Vec<String>,
}

impl Profile {
    pub fn allows(&self, capability: &str) -> bool {
        self.capabilities
            .iter()
            .any(|granted| granted == capability)
    }
}

fn duration<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Duration, D::Error> {
    let text = String::deserialize(deserializer)?;
    parse_duration(&text).map_err(serde::de::Error::custom)
}

fn check_name(kind: &str, name: &str) -> anyhow::Result<()> {
    let plain = |ch: char| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-' || ch == '_';
    ensure!(
        !name.is_empty() && name.len() <= MAX_NAME_BYTES && name.chars().all(plain),
        "http {kind} name {name:?} must be 1 to {MAX_NAME_BYTES} lowercase letters, digits, '-' or '_'"
    );
    Ok(())
}

fn unique<'a>(owner: &str, field: &str, values: &'a [String]) -> anyhow::Result<BTreeSet<&'a str>> {
    let mut seen = BTreeSet::new();
    for value in values {
        ensure!(
            seen.insert(value.as_str()),
            "{owner} lists {value:?} twice in {field}"
        );
    }
    Ok(seen)
}

impl Settings {
    /// Check the whole server policy before the listener starts. Nothing here reads a key file.
    pub fn validate(&self, cfg: &GatewayConfig) -> anyhow::Result<()> {
        ensure!(
            self.tls.is_some() || self.listen.ip().is_loopback(),
            "http.tls is required unless http.listen is a loopback address"
        );
        if let Some(tls) = &self.tls {
            for (field, path) in [
                ("cert_chain", &tls.cert_chain),
                ("private_key", &tls.private_key),
            ] {
                ensure!(
                    path.is_absolute(),
                    "http.tls.{field} must be an absolute path"
                );
            }
        }
        ensure!(
            self.max_sessions >= 1,
            "http.max_sessions must be at least 1"
        );
        for (field, value) in [
            ("max_lifetime", self.max_lifetime),
            ("idle_timeout", self.idle_timeout),
            ("command_timeout", self.command_timeout),
        ] {
            ensure!(
                value >= Duration::from_secs(1),
                "http.{field} must be at least one second"
            );
        }
        ensure!(
            self.idle_timeout <= self.max_lifetime,
            "http.idle_timeout must not exceed http.max_lifetime"
        );
        ensure!(
            self.command_timeout <= self.max_lifetime,
            "http.command_timeout must not exceed http.max_lifetime"
        );
        ensure!(
            !self.callers.is_empty(),
            "http.callers must define at least one caller"
        );

        for (name, profile) in &self.profiles {
            check_name("profile", name)?;
            profile.validate(&format!("http.profiles.{name}"), cfg)?;
        }
        // A digest names exactly one caller, so a presented key is never ambiguous.
        let mut digests = BTreeSet::new();
        for (name, caller) in &self.callers {
            check_name("caller", name)?;
            let owner = format!("http.callers.{name}");
            ensure!(
                (1..=self.max_sessions).contains(&caller.max_sessions),
                "{owner}.max_sessions must be between 1 and http.max_sessions"
            );
            ensure!(
                !caller.profiles.is_empty() || !caller.workspace_targets.is_empty(),
                "{owner} must list at least one profile or workspace target"
            );
            ensure!(
                caller.workspace_targets.is_empty() == caller.workspace_actions.is_empty(),
                "{owner} must set workspace_actions and workspace_targets together"
            );
            for name in unique(&owner, "workspace_targets", &caller.workspace_targets)? {
                ensure!(
                    cfg.targets.containers.contains_key(name),
                    "{owner} workspace target {name:?} must be a local container"
                );
                ensure!(
                    !self.profiles.values().any(|p| p.target == name),
                    "{owner} workspace target {name:?} is reserved for managed builds"
                );
            }
            for action in unique(&owner, "workspace_actions", &caller.workspace_actions)? {
                ensure!(
                    crate::action::is_http_action_name(action),
                    "{owner} unknown workspace action {action:?}"
                );
            }
            for profile in unique(&owner, "profiles", &caller.profiles)? {
                ensure!(
                    self.profiles.contains_key(profile),
                    "{owner} names unknown profile {profile:?}"
                );
            }
            ensure!(
                !caller.token_hashes.is_empty(),
                "{owner} must list at least one token digest"
            );
            for (index, digest) in caller.token_hashes.iter().enumerate() {
                let hex = |ch: char| ch.is_ascii_digit() || ('a'..='f').contains(&ch);
                ensure!(
                    digest.len() == 64 && digest.chars().all(hex),
                    "{owner}.token_hashes[{index}] must be 64 lowercase hexadecimal characters"
                );
                ensure!(
                    digests.insert(digest.as_str()),
                    "{owner}.token_hashes[{index}] is already assigned to a caller"
                );
            }
        }
        Ok(())
    }

    /// The caller a presented bearer key belongs to. Every digest is compared, whichever matches.
    pub fn authenticate(&self, bearer: &str) -> Option<&str> {
        if bearer.is_empty() || bearer.len() > MAX_TOKEN_BYTES {
            return None;
        }
        let presented: String = Sha256::digest(bearer.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let mut found = None;
        for (name, caller) in &self.callers {
            for digest in &caller.token_hashes {
                if constant_time_eq(digest.as_bytes(), presented.as_bytes()) {
                    found = Some(name.as_str());
                }
            }
        }
        found
    }
}

impl Profile {
    fn validate(&self, owner: &str, cfg: &GatewayConfig) -> anyhow::Result<()> {
        match self.backend {
            PeerBackend::Podman => podman::check(cfg, &self.target),
            PeerBackend::Modal => hosted(cfg, &self.target).map(drop),
        }
        .with_context(|| format!("{owner} target {:?}", self.target))?;
        for capability in unique(owner, "capabilities", &self.capabilities)? {
            ensure!(
                CAPABILITIES.contains(&capability),
                "{owner} names unknown capability {capability:?}"
            );
        }
        ensure!(
            !self.launches.is_empty() || self.allows("run"),
            "{owner} must export a launch or grant the run capability"
        );
        for name in unique(owner, "launches", &self.launches)? {
            offered(cfg, self, name)
                .with_context(|| format!("{owner} cannot export launch {name:?}"))?;
        }
        Ok(())
    }
}

/// A Modal target a profile may export: without network access, and with every
/// resource fixed by the target itself. A caller chooses none of them.
fn hosted<'a>(cfg: &'a GatewayConfig, target: &str) -> anyhow::Result<&'a ModalTarget> {
    let modal = cfg
        .modal_targets()
        .get(target)
        .context("backend = \"modal\" needs a Modal target")?;
    ensure!(
        !modal.network_enabled,
        "a hosted peer target must set network_enabled = false"
    );
    let fixed = resolve_target_vars(&modal.vars, &BTreeMap::new()).map_err(|variable| {
        anyhow::anyhow!("resource variable {variable:?} needs a default: a caller cannot choose it")
    })?;
    modal
        .selection(&fixed)
        .context("the target's default resources do not resolve")?;
    Ok(modal)
}

/// The guest directory a session's copies and raw commands stay within, and the
/// name inside it that is reserved for Gateway state.
pub(super) fn workspace(
    cfg: &GatewayConfig,
    profile: &Profile,
) -> anyhow::Result<(PathBuf, String)> {
    match profile.backend {
        PeerBackend::Podman => {
            let target = cfg.effective_target(&profile.target)?;
            let root = target
                .workspace
                .container_path
                .as_deref()
                .map(PathBuf::from)
                .or(target.container_home)
                .context("the target has no workspace path")?;
            Ok((root, target.workspace.state_dir))
        }
        PeerBackend::Modal => Ok((
            PathBuf::from(&hosted(cfg, &profile.target)?.workdir),
            ".aw-gateway".into(),
        )),
    }
}

/// A launch as it is now, when the profile may still export it.
fn offered(cfg: &GatewayConfig, profile: &Profile, name: &str) -> anyhow::Result<LaunchConfig> {
    let launch = cfg.effective_launch(name)?;
    exported(&launch, &profile.target)?;
    // A hosted guest has no other place a build may run in.
    if profile.backend == PeerBackend::Modal {
        let cwd = launch.cwd.as_deref().context("a fixed cwd is required")?;
        check_cwd(Path::new(cwd), &workspace(cfg, profile)?.0)?;
    }
    Ok(launch)
}

fn literal(text: &str) -> bool {
    !text.contains(['{', '}'])
}

/// A launch a remote caller may start by name. The server fixes its target, executable,
/// argument structure, working directory and environment. A caller chooses only among
/// the administrator's enumerated and boolean values.
fn exported(launch: &LaunchConfig, target: &str) -> anyhow::Result<()> {
    ensure!(
        launch.target == target,
        "it belongs to target {:?}, not the profile's {target:?}",
        launch.target
    );
    ensure!(
        !launch.allow_args && !launch.command.iter().any(|arg| arg == "{args}"),
        "passthrough arguments are not allowed"
    );
    ensure!(launch.steps.is_empty(), "launch steps are not allowed");
    ensure!(
        launch.env.is_empty(),
        "a launch environment is not allowed: set it on the target"
    );
    let cwd = launch.cwd.as_deref().context("a fixed cwd is required")?;
    ensure!(
        cwd.starts_with('/') && literal(cwd),
        "cwd must be a literal absolute path"
    );
    let (program, arguments) = launch
        .command
        .split_first()
        .context("a command is required")?;
    ensure!(
        program.starts_with('/') && literal(program),
        "the executable must be a literal absolute path"
    );
    for (variable, declared) in &launch.vars {
        ensure!(
            matches!(
                declared.var_type,
                LaunchVarType::Enum | LaunchVarType::Boolean
            ),
            "variable {variable:?} must be an enum or a boolean"
        );
    }
    for argument in arguments {
        for key in template::referenced_keys(argument)? {
            let declared = key
                .strip_prefix("var.")
                .is_some_and(|variable| launch.vars.contains_key(variable));
            ensure!(
                declared,
                "argument {argument:?} may only substitute this launch's own variables"
            );
        }
    }
    Ok(())
}

/// A value for an exported launch variable: an enum's text or a boolean.
#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum Var {
    Flag(bool),
    Text(String),
}

/// What a caller asks a session to run: a named launch with its variables, or guest
/// argv with an optional working directory. Exactly one of them.
///
/// `{"launch":{"name":"check","vars":{"suite":"smoke"}}}` or `{"argv":["make"],"cwd":"/work/src"}`.
/// It can be flattened into a larger request: fields it does not know are still refused.
#[derive(Clone, Debug, Deserialize)]
#[serde(try_from = "Fields")]
pub enum Command {
    Launch {
        name: String,
        vars: BTreeMap<String, Var>,
    },
    Run {
        argv: Vec<String>,
        cwd: Option<PathBuf>,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Launch {
    name: String,
    #[serde(default, deserialize_with = "variables")]
    vars: BTreeMap<String, Var>,
}

fn variables<'de, D: Deserializer<'de>>(d: D) -> Result<BTreeMap<String, Var>, D::Error> {
    struct Vars;
    impl<'de> serde::de::Visitor<'de> for Vars {
        type Value = BTreeMap<String, Var>;

        fn expecting(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            fmt.write_str("unique launch variables")
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut entries: A,
        ) -> Result<Self::Value, A::Error> {
            let mut vars = Self::Value::new();
            while let Some((key, value)) = entries.next_entry()? {
                if vars.insert(key, value).is_some() {
                    return Err(serde::de::Error::custom("duplicate launch variable"));
                }
            }
            Ok(vars)
        }
    }
    d.deserialize_map(Vars)
}

#[derive(Deserialize)]
struct Fields {
    launch: Option<Launch>,
    argv: Option<Vec<String>>,
    cwd: Option<PathBuf>,
    #[serde(flatten)]
    unknown: BTreeMap<String, IgnoredAny>,
}

impl TryFrom<Fields> for Command {
    type Error = String;

    fn try_from(fields: Fields) -> Result<Self, String> {
        if let Some(field) = fields.unknown.keys().next() {
            return Err(format!("unknown field {field:?}"));
        }
        match (fields.launch, fields.argv) {
            (Some(launch), None) if fields.cwd.is_none() => Ok(Self::Launch {
                name: launch.name,
                vars: launch.vars,
            }),
            (Some(_), None) => Err("a launch has a fixed cwd".into()),
            (None, Some(argv)) => Ok(Self::Run {
                argv,
                cwd: fields.cwd,
            }),
            _ => Err("give exactly one of launch and argv".into()),
        }
    }
}

/// Resolve what to run in the guest, and where: the launch's fixed cwd, the caller's
/// checked cwd, or none. The launch is checked again as it is now.
pub(super) fn command(
    cfg: &GatewayConfig,
    profile: &Profile,
    input: Command,
) -> anyhow::Result<(Vec<String>, Option<PathBuf>)> {
    match input {
        Command::Launch { name, vars } => {
            ensure!(
                profile.launches.contains(&name),
                "launch {name:?} is not offered by this profile"
            );
            let launch = offered(cfg, profile, &name)?;
            let mut supplied = SuppliedLaunchVars::default();
            for (key, value) in vars {
                let value = match value {
                    Var::Flag(flag) => CanonicalLaunchVarValue::from_json_bool(flag),
                    Var::Text(text) => CanonicalLaunchVarValue::from_json_string(text),
                };
                supplied.insert(key, value)?;
            }
            let values: template::Vars = supplied
                .resolve(&launch.vars)?
                .into_iter()
                .map(|(key, value)| (format!("var.{key}"), value))
                .collect();
            let argv =
                render_launch_command(&launch.command, &values, &LaunchPassthroughArgs::default())?;
            Ok((argv, launch.cwd.map(PathBuf::from)))
        }
        Command::Run { argv, cwd } => {
            ensure!(
                profile.allows("run"),
                "this profile does not permit caller-supplied commands"
            );
            ensure!(
                argv.first().is_some_and(|program| !program.is_empty()),
                "argv needs a program"
            );
            ensure!(
                argv.len() <= MAX_ARGS
                    && argv.iter().map(String::len).sum::<usize>() <= MAX_ARGV_BYTES,
                "argv is too long"
            );
            ensure!(
                argv.iter().all(|arg| !arg.contains('\0')),
                "argv must not contain NUL"
            );
            if let Some(cwd) = &cwd {
                check_cwd(cwd, &workspace(cfg, profile)?.0)?;
            }
            Ok((argv, cwd))
        }
    }
}

/// A caller's cwd names a place inside the session's workspace, with nothing to resolve.
fn check_cwd(cwd: &Path, workspace: &Path) -> anyhow::Result<()> {
    let text = cwd.to_str().context("cwd must be UTF-8")?;
    if text.contains('\0') || text.len() > 4096 || !cwd.is_absolute() {
        bail!("cwd must be an absolute path");
    }
    // `Path` drops some of these segments by itself, so look at the text.
    ensure!(
        text.split('/')
            .skip(1)
            .all(|segment| !segment.is_empty() && segment != "." && segment != ".."),
        "cwd must not contain empty, '.' or '..' segments"
    );
    ensure!(
        cwd.starts_with(workspace),
        "cwd must be inside the session workspace"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "peer-test-key-3f1c";

    /// The validation fixture's server and recipes, with paths under a test directory.
    fn gateway(dir: &Path, launches: &str) -> GatewayConfig {
        let root = dir.display();
        let image = format!("localhost/gwb-offline@sha256:{}", "a".repeat(64));
        let target = |name: &str| {
            format!(
                r#"[targets.{name}]
image = "{image}"
mode = "ephemeral"
ephemeral_name = "gwb-{name}-{{session_id}}"
container_user = "builder"
container_home = "/work"
stop_when_idle = true
remove_on_stop = true
network_enabled = false
access = {{ method = "runtime_exec" }}
identity = {{ bootstrap_user = "root", session_user = "builder", session_uid = "{{uid}}", session_gid = "{{gid}}", session_home = "/work", session_shell = "/bin/bash" }}
session_env = {{ PATH = "/usr/bin:/bin", TMPDIR = "/tmp" }}
workspace = {{ path = "{root}/aw-gateway/{name}/{{session_id}}", container_path = "/work", state_dir = ".aw-gateway", cleanup = "always" }}
container_agent.enabled = false
control_sockets = {{ host_dir = "{root}/s/{name}/{{session_id}}", container_dir = "/run/aw-gateway" }}
idle_cleanup = {{ owner = "gateway", action = "exit_container", idle_grace = "0s", preserve_processes = [] }}
runtime.extra_run_args = ["--pull=never","--read-only","--security-opt=no-new-privileges"]
"#
            )
        };
        let text = format!(
            r#"schema_version = "1"
default_target = "build"
logging.directory = "{root}/log"
logging.console = false
[runtime]
type = "podman"
program = "{root}/podman"
{build}
{other}
{launches}
"#,
            build = target("build"),
            other = target("other"),
        );
        let path = dir.join("server.toml");
        std::fs::write(&path, text).unwrap();
        GatewayConfig::load(&path).unwrap()
    }

    const RECIPES: &str = r#"[launches.check]
target = "build"
cwd = "/work/src"
command = ["/usr/bin/make", "--no-print-directory", "{var.suite}"]
[launches.check.vars]
suite = { type = "enum", values = ["smoke", "verbose", "fail"], default = "smoke" }
verbose = { type = "boolean", default = false }

[launches.version]
target = "build"
command = ["/usr/bin/make", "--version"]
"#;

    fn settings(text: &str) -> Settings {
        toml::from_str(text).unwrap()
    }

    fn sample(extra: &str) -> String {
        let digest = digest_of(KEY);
        format!(
            r#"listen = "127.0.0.1:0"
max_sessions = 1
max_lifetime = "8h"
idle_timeout = "30m"
command_timeout = "2h"
[callers.ci]
token_hashes = ["{digest}"]
profiles = ["checks"]
max_sessions = 1
[profiles.checks]
target = "build"
launches = ["check"]
capabilities = ["upload", "download"]
{extra}"#
        )
    }

    fn digest_of(key: &str) -> String {
        Sha256::digest(key.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    #[test]
    fn reads_the_http_table_and_refuses_what_it_does_not_know() {
        let parsed = settings(&sample(""));
        assert_eq!(parsed.listen.to_string(), "127.0.0.1:0");
        assert!(parsed.tls.is_none());
        assert_eq!(
            [
                parsed.max_lifetime,
                parsed.idle_timeout,
                parsed.command_timeout
            ]
            .map(|value| value.as_secs()),
            [8 * 3600, 30 * 60, 2 * 3600]
        );
        assert_eq!(parsed.profiles["checks"].launches, ["check"]);
        let bare = settings(&sample("[profiles.bare]\ntarget = \"build\"\n"));
        assert!(
            bare.profiles["bare"].launches.is_empty()
                && bare.profiles["bare"].capabilities.is_empty()
        );
        for bad in [
            sample("[profiles.checks.extra]\nx = 1\n"),
            sample("").replace(
                "max_sessions = 1\nmax_lifetime",
                "max_sessions = 1\ntoken = \"x\"\nmax_lifetime",
            ),
            sample("").replace("\"8h\"", "\"8 hours\""),
            sample("").replace("\"8h\"", "28800"),
            sample("").replace("127.0.0.1:0", "localhost:0"),
        ] {
            assert!(toml::from_str::<Settings>(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn accepts_the_fixture_and_names_the_caller_of_a_key_without_showing_digests() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = gateway(dir.path(), RECIPES);
        let policy = settings(&sample(""));
        policy.validate(&cfg).unwrap();
        assert_eq!(policy.authenticate(KEY), Some("ci"));
        for wrong in [
            "",
            "peer-test-key-3f1d",
            &digest_of(KEY),
            &"k".repeat(MAX_TOKEN_BYTES + 1),
        ] {
            assert_eq!(policy.authenticate(wrong), None);
        }
        let shown = format!("{policy:?}");
        assert!(
            shown.contains("<1 redacted>") && !shown.contains(&digest_of(KEY)),
            "{shown}"
        );
    }

    #[test]
    fn refuses_unsafe_listener_quota_caller_and_profile_settings() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = gateway(dir.path(), RECIPES);
        let good = sample("");
        let second = format!(
            "[callers.dev]\ntoken_hashes = [\"{}\"]\nprofiles = [\"checks\"]\nmax_sessions = 1\n",
            digest_of(KEY)
        );
        for (change, expected) in [
            (
                good.replace("127.0.0.1:0", "192.0.2.10:9443"),
                "http.tls is required",
            ),
            (
                good.replace("127.0.0.1:0", "192.0.2.10:9443")
                    + "[tls]\ncert_chain = \"chain.pem\"\nprivate_key = \"/run/key.pem\"\n",
                "http.tls.cert_chain must be an absolute path",
            ),
            (
                good.replacen("max_sessions = 1", "max_sessions = 0", 1),
                "http.max_sessions must be at least 1",
            ),
            (
                good.replace("\"30m\"", "\"9h\""),
                "http.idle_timeout must not exceed",
            ),
            (
                good.replace("\"2h\"", "\"9h\""),
                "http.command_timeout must not exceed",
            ),
            (
                good.replace("\"30m\"", "\"0s\""),
                "http.idle_timeout must be at least one second",
            ),
            (
                good.replace(
                    "profiles = [\"checks\"]\nmax_sessions = 1",
                    "profiles = [\"checks\"]\nmax_sessions = 2",
                ),
                "max_sessions must be between 1 and http.max_sessions",
            ),
            (
                good.replace("profiles = [\"checks\"]", "profiles = [\"missing\"]"),
                "unknown profile \"missing\"",
            ),
            (
                good.replace("profiles = [\"checks\"]", "profiles = []"),
                "must list at least one profile",
            ),
            (
                good.replace(
                    "profiles = [\"checks\"]",
                    "profiles = [\"checks\", \"checks\"]",
                ),
                "twice in profiles",
            ),
            (
                good.replace(&digest_of(KEY), &digest_of(KEY).to_uppercase()),
                "token_hashes[0] must be 64 lowercase hexadecimal",
            ),
            (
                good.replace(&format!("[\"{}\"]", digest_of(KEY)), "[]"),
                "at least one token digest",
            ),
            (good.clone() + &second, "already assigned to a caller"),
            (
                good.replace("[callers.ci]", "[callers.CI]"),
                "caller name \"CI\"",
            ),
            (
                good.replace("[\"upload\", \"download\"]", "[\"upload\", \"background\"]"),
                "unknown capability \"background\"",
            ),
            (
                good.replace("launches = [\"check\"]", "launches = []"),
                "must export a launch or grant the run capability",
            ),
            (
                good.replace("launches = [\"check\"]", "launches = [\"absent\"]"),
                "launch \"absent\"",
            ),
            (
                good.replace("launches = [\"check\"]", "launches = [\"version\"]"),
                "a fixed cwd is required",
            ),
            (
                good.replace("target = \"build\"", "target = \"absent\""),
                "target \"absent\"",
            ),
        ] {
            let error = format!("{:#}", settings(&change).validate(&cfg).unwrap_err());
            assert!(error.contains(expected), "{expected}: {error}");
            assert!(
                !error.contains(&digest_of(KEY)) && !error.to_lowercase().contains(&digest_of(KEY)),
                "{error}"
            );
        }
        // The run capability alone is a complete profile.
        settings(
            &good
                .replace("launches = [\"check\"]", "launches = []")
                .replace("\"download\"]", "\"download\", \"run\"]"),
        )
        .validate(&cfg)
        .unwrap();
    }

    #[test]
    fn exports_only_launches_whose_program_arguments_cwd_and_environment_the_server_fixes() {
        let dir = tempfile::tempdir().unwrap();
        let policy = settings(&sample(""));
        let base = "[launches.check]\ntarget = \"build\"\ncwd = \"/work/src\"\ncommand = [\"/usr/bin/make\", \"{var.suite}\"]\n[launches.check.vars]\nsuite = { type = \"enum\", values = [\"smoke\"], default = \"smoke\" }\n";
        policy.validate(&gateway(dir.path(), base)).unwrap();
        for (change, expected) in [
            (
                base.replace(
                    "cwd = \"/work/src\"\n",
                    "cwd = \"/work/src\"\nallow_args = true\n",
                )
                .replace("\"{var.suite}\"", "\"{var.suite}\", \"{args}\""),
                "passthrough arguments are not allowed",
            ),
            (
                base.replace("\"/usr/bin/make\"", "\"make\""),
                "executable must be a literal absolute path",
            ),
            (
                base.replace("\"/usr/bin/make\"", "\"/usr/bin/{var.suite}\""),
                "executable must be a literal absolute path",
            ),
            (
                base.replace("cwd = \"/work/src\"", "cwd = \"src\""),
                "cwd must be a literal absolute path",
            ),
            (
                base.replace("cwd = \"/work/src\"", "cwd = \"/work/{var.suite}\""),
                "cwd must be a literal absolute path",
            ),
            (
                base.replace(
                    "cwd = \"/work/src\"\n",
                    "cwd = \"/work/src\"\nenv = { MAKEFLAGS = \"-j4\" }\n",
                ),
                "launch environment is not allowed",
            ),
            (
                base.replace("target = \"build\"", "target = \"other\""),
                "belongs to target \"other\"",
            ),
            (
                base.replace(
                    "type = \"enum\", values = [\"smoke\"], default = \"smoke\"",
                    "type = \"string\", default = \"smoke\"",
                ),
                "must be an enum or a boolean",
            ),
            (
                base.replace(
                    "type = \"enum\", values = [\"smoke\"], default = \"smoke\"",
                    "type = \"number\", default = 1",
                ),
                "must be an enum or a boolean",
            ),
            (
                base.replace("\"{var.suite}\"", "\"{var.suite}\", \"{user}\""),
                "may only substitute this launch's own variables",
            ),
            (
                base.to_owned()
                    + "[[launches.check.steps]]\nphase = \"post_ready\"\nlocation = \"container\"\nname = \"prepare\"\ncommand = [\"/bin/true\"]\n",
                "launch steps are not allowed",
            ),
        ] {
            let cfg = gateway(dir.path(), &change);
            let error = format!("{:#}", policy.validate(&cfg).unwrap_err());
            assert!(error.contains(expected), "{expected}: {error}");
        }
    }

    const HOSTED: &str = r#"[modal]
config_file = "/var/lib/aw-builder/private/modal.toml"
profile = "builder"
environment = "development"
app = "builds"
app_id = "ap-Example"
[targets.cloud]
kind = "modal"
mode = "ephemeral"
image = "im-Example"
network_enabled = false
max_lifetime = "4h"
[targets.cloud.modal]
workdir = "/work"
idle_timeout = "30m"
exec_timeout = "1h"
max_sandboxes = 2
[targets.cloud.vars.cpu]
type = "enum"
values = ["2", "4"]
default = "4"
[targets.cloud.resources]
cpu = "{var.cpu}"
cpu_limit = 16
memory_mib = 8192
memory_limit_mib = 32768
[launches.compile]
target = "cloud"
cwd = "/work/src"
command = ["/usr/bin/make", "{var.goal}"]
vars.goal = { type = "enum", values = ["all", "test"], default = "all" }
"#;

    #[test]
    fn a_hosted_profile_needs_an_offline_modal_target_with_fixed_resources_and_launches_in_its_workdir()
     {
        let dir = tempfile::tempdir().unwrap();
        let local = settings(&sample(""));
        let hosted = sample("")
            .replace(
                "target = \"build\"\nlaunches = [\"check\"]",
                "target = \"cloud\"\nbackend = \"modal\"\nlaunches = [\"compile\"]",
            )
            .replace("\"download\"]", "\"download\", \"run\"]");
        let policy = settings(&hosted);
        let cfg = gateway(dir.path(), HOSTED);
        policy.validate(&cfg).unwrap();
        let profile = &policy.profiles["checks"];
        assert_eq!(
            [profile.backend, local.profiles["checks"].backend],
            [PeerBackend::Modal, PeerBackend::Podman]
        );
        let state = ".aw-gateway".to_owned();
        assert_eq!(
            workspace(&cfg, profile).unwrap(),
            (PathBuf::from("/work"), state.clone())
        );
        assert_eq!(
            workspace(&cfg, &local.profiles["checks"]).unwrap(),
            (PathBuf::from("/work"), state)
        );
        let run = |text: &str| command(&cfg, profile, parse(text).unwrap());
        assert_eq!(
            run(r#"{"launch":{"name":"compile","vars":{"goal":"test"}}}"#).unwrap(),
            (
                vec!["/usr/bin/make".to_owned(), "test".to_owned()],
                Some(PathBuf::from("/work/src"))
            )
        );
        assert!(run(r#"{"argv":["make"],"cwd":"/work/out"}"#).is_ok());
        assert!(run(r#"{"argv":["make"],"cwd":"/srv"}"#).is_err());

        for (change, expected) in [
            (
                HOSTED.replace("network_enabled = false", "network_enabled = true"),
                "must set network_enabled = false",
            ),
            (
                HOSTED.replace("default = \"4\"\n", "required = true\n"),
                "resource variable \"cpu\" needs a default",
            ),
            (
                HOSTED.replace("cwd = \"/work/src\"", "cwd = \"/srv/src\""),
                "cwd must be inside the session workspace",
            ),
            (
                HOSTED.replace(
                    "cwd = \"/work/src\"",
                    "cwd = \"/work/src\"\nenv = { A = \"b\" }",
                ),
                "launch environment is not allowed",
            ),
        ] {
            let cfg = gateway(dir.path(), &change);
            let error = format!("{:#}", policy.validate(&cfg).unwrap_err());
            assert!(error.contains(expected), "{expected}: {error}");
        }
        // The backend is stated, never inferred from the kind of target.
        for (text, expected) in [
            (
                hosted.replace("backend = \"modal\"\n", ""),
                "target \"cloud\"",
            ),
            (
                hosted.replace("target = \"cloud\"", "target = \"build\""),
                "needs a Modal target",
            ),
        ] {
            let error = format!("{:#}", settings(&text).validate(&cfg).unwrap_err());
            assert!(error.contains(expected), "{expected}: {error}");
        }
        assert!(toml::from_str::<Settings>(&hosted.replace("\"modal\"", "\"docker\"")).is_err());
    }

    fn parse(text: &str) -> Result<Command, serde_json::Error> {
        serde_json::from_str(text)
    }

    #[test]
    fn takes_exactly_one_of_a_launch_and_argv_also_inside_a_larger_request() {
        assert!(matches!(
            parse(r#"{"launch":{"name":"check","vars":{"suite":"smoke","verbose":true}}}"#),
            Ok(Command::Launch { .. })
        ));
        assert!(matches!(
            parse(r#"{"launch":{"name":"check"}}"#),
            Ok(Command::Launch { .. })
        ));
        assert!(matches!(
            parse(r#"{"argv":["make"],"cwd":"/work/src"}"#),
            Ok(Command::Run { .. })
        ));
        for bad in [
            r#"{}"#,
            r#"{"launch":{"name":"check"},"argv":["make"]}"#,
            r#"{"launch":{"name":"check"},"cwd":"/work"}"#,
            r#"{"launch":{"name":"check","args":["x"]}}"#,
            r#"{"launch":{"name":"check","vars":{"suite":1}}}"#,
            r#"{"launch":{"name":"check","vars":{"suite":null}}}"#,
            r#"{"launch":{"name":"check","vars":{"suite":"smoke","suite":"full"}}}"#,
            r#"{"argv":"make"}"#,
            r#"{"argv":["make"],"env":{"A":"b"}}"#,
            r#"{"argv":["make"],"mode":"background"}"#,
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        #[derive(Deserialize)]
        struct Submit {
            operation_id: String,
            #[serde(flatten)]
            command: Command,
        }
        let submit: Submit =
            serde_json::from_str(r#"{"operation_id":"op","launch":{"name":"check"}}"#).unwrap();
        assert_eq!(submit.operation_id, "op");
        assert!(matches!(submit.command, Command::Launch { .. }));
        assert!(
            serde_json::from_str::<Submit>(r#"{"operation_id":"op","argv":["make"],"stdin":"x"}"#)
                .is_err()
        );
    }

    #[test]
    fn resolves_a_named_launch_from_typed_variables_and_raw_argv_only_with_the_run_grant() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = gateway(dir.path(), RECIPES);
        let policy = settings(&sample(
            "[profiles.shell]\ntarget = \"build\"\ncapabilities = [\"run\"]\n",
        ));
        let (checks, shell) = (&policy.profiles["checks"], &policy.profiles["shell"]);
        let run = |profile: &Profile, text: &str| command(&cfg, profile, parse(text).unwrap());
        let make = |suite: &str| {
            (
                vec![
                    "/usr/bin/make".to_owned(),
                    "--no-print-directory".to_owned(),
                    suite.to_owned(),
                ],
                Some(PathBuf::from("/work/src")),
            )
        };

        assert_eq!(
            run(checks, r#"{"launch":{"name":"check"}}"#).unwrap(),
            make("smoke")
        );
        assert_eq!(
            run(
                checks,
                r#"{"launch":{"name":"check","vars":{"suite":"fail","verbose":true}}}"#
            )
            .unwrap(),
            make("fail")
        );
        for refused in [
            r#"{"launch":{"name":"check","vars":{"suite":"all"}}}"#,
            r#"{"launch":{"name":"check","vars":{"suite":true}}}"#,
            r#"{"launch":{"name":"check","vars":{"verbose":"yes"}}}"#,
            r#"{"launch":{"name":"check","vars":{"jobs":"4"}}}"#,
            r#"{"launch":{"name":"version"}}"#,
            r#"{"launch":{"name":"absent"}}"#,
            r#"{"argv":["/bin/sh","-c","id"]}"#,
        ] {
            assert!(run(checks, refused).is_err(), "{refused}");
        }
        assert!(run(shell, r#"{"launch":{"name":"check"}}"#).is_err());

        assert_eq!(
            run(shell, r#"{"argv":["make","-n"]}"#).unwrap(),
            (vec!["make".to_owned(), "-n".to_owned()], None)
        );
        assert_eq!(
            run(shell, r#"{"argv":["make"],"cwd":"/work/src/out"}"#)
                .unwrap()
                .1,
            Some(PathBuf::from("/work/src/out"))
        );
        for refused in [
            r#"{"argv":[]}"#,
            r#"{"argv":[""]}"#,
            r#"{"argv":["make","a\u0000b"]}"#,
            r#"{"argv":["make"],"cwd":"src"}"#,
            r#"{"argv":["make"],"cwd":"/work/../etc"}"#,
            r#"{"argv":["make"],"cwd":"/work/./src"}"#,
            r#"{"argv":["make"],"cwd":"/work/src/."}"#,
            r#"{"argv":["make"],"cwd":"/workspace"}"#,
            r#"{"argv":["make"],"cwd":"/etc"}"#,
        ] {
            assert!(run(shell, refused).is_err(), "{refused}");
        }
        let long = format!(r#"{{"argv":[{}]}}"#, vec!["\"x\""; MAX_ARGS + 1].join(","));
        assert!(run(shell, &long).is_err());
    }

    #[test]
    fn workspace_grants_require_exact_local_targets_and_actions_separate_from_builds() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = gateway(dir.path(), RECIPES);
        for (targets, actions, ok) in [
            (vec!["other"], vec!["launch", "targets"], true),
            (vec!["build"], vec!["targets"], false),
            (vec!["missing"], vec!["targets"], false),
            (vec!["other"], vec!["invalid"], false),
            (vec!["other"], vec!["run", "run"], false),
            (vec!["other", "other"], vec!["targets"], false),
            (vec![], vec!["targets"], false),
            (vec!["other"], vec![], false),
        ] {
            let mut policy = settings(&sample(""));
            let caller = policy.callers.get_mut("ci").unwrap();
            caller.workspace_targets = targets.into_iter().map(String::from).collect();
            caller.workspace_actions = actions.into_iter().map(String::from).collect();
            assert_eq!(
                policy.validate(&cfg).is_ok(),
                ok,
                "{caller:?}",
                caller = policy.callers["ci"]
            );
        }
    }
}
