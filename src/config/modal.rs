//! Resolve each backend's declarations independently before admitting targets.
use super::resources::{
    BoundResources, ResourcesInput, target_vars, validate_declarations, validate_menu,
};
use super::target::{profile_digests, validate_profile_map};
use super::{
    LaunchVarConfig, LaunchVarValue, ResourceSelection, StreamProfile, TargetConfigInput,
    TargetMode, TemplateChainResolver, parse_duration, validation::*,
};
use anyhow::{Context, ensure};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de, ser::SerializeMap};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A single namespace for each of the two sections, partitioned before
/// applying defaults. Preserve authored Modal declarations for serialization.
#[derive(Debug, Clone, Default)]
pub struct GatewayTargets {
    pub containers: BTreeMap<String, TargetConfigInput>,
    pub(super) templates: Inputs,
    pub(super) modal: BTreeMap<String, ModalTarget>,
    declarations: BTreeMap<String, ModalInput>,
    /// Other Gateways this client can open sessions on. They inherit nothing.
    #[cfg(feature = "peer")]
    pub peers: BTreeMap<String, super::PeerTarget>,
}

#[derive(Debug, Clone, Default)]
pub(super) struct Inputs {
    pub(super) containers: BTreeMap<String, TargetConfigInput>,
    modal: BTreeMap<String, ModalInput>,
    #[cfg(feature = "peer")]
    peers: BTreeMap<String, super::PeerTarget>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(tag = "kind", rename = "modal", deny_unknown_fields)]
struct ModalInput {
    #[serde(rename = "use")]
    use_templates: Option<Vec<String>>,
    mode: Option<TargetMode>,
    image: Option<String>,
    network_enabled: Option<bool>,
    max_lifetime: Option<String>,
    #[serde(default, deserialize_with = "target_vars")]
    vars: Option<BTreeMap<String, LaunchVarConfig>>,
    #[serde(default, deserialize_with = "optional_table")]
    resources: Option<ResourcesInput>,
    #[serde(default, deserialize_with = "optional_table")]
    modal: Option<ModalOptions>,
    #[serde(
        default,
        deserialize_with = "profile_tables",
        skip_serializing_if = "Option::is_none"
    )]
    owner_profiles: Option<BTreeMap<String, StreamProfile>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner_pty_slots: Option<u16>,
}

// Serde can deserialize a struct positionally. The configuration contract
// requires named fields, including on a partial target or template.
pub(super) fn optional_table<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: de::DeserializeOwned,
{
    toml::Table::deserialize(deserializer)?
        .try_into()
        .map(Some)
        .map_err(de::Error::custom)
}

// Each profile is a named table for the same reason.
fn profile_tables<'de, D>(
    deserializer: D,
) -> Result<Option<BTreeMap<String, StreamProfile>>, D::Error>
where
    D: Deserializer<'de>,
{
    BTreeMap::<String, toml::Table>::deserialize(deserializer)?
        .into_iter()
        .map(|(name, table)| {
            table
                .try_into()
                .map(|profile| (name, profile))
                .map_err(de::Error::custom)
        })
        .collect::<Result<_, _>>()
        .map(Some)
}

// A hosted owner relays one pipe worker. Nothing in the guest can supervise
// a terminal or apply a caller's environment, so every value is configured.
fn validate_worker_profiles(profiles: &BTreeMap<String, StreamProfile>) -> anyhow::Result<()> {
    validate_profile_map(profiles)?;
    for (name, profile) in profiles {
        ensure!(
            profile.required && !profile.pty && profile.allow_env.is_empty(),
            "profile {name:?} must be a required pipe worker without caller environment"
        );
        validate_modal_command(&profile.argv, Some(profile.cwd.as_str()), &profile.env)
            .with_context(|| format!("profile {name:?}"))?;
    }
    Ok(())
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ModalOptions {
    workdir: Option<String>,
    idle_timeout: Option<String>,
    exec_timeout: Option<String>,
    max_sandboxes: Option<usize>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModalTarget {
    pub image: String,
    pub network_enabled: bool,
    pub max_lifetime: Duration,
    pub workdir: String,
    pub idle_timeout: Duration,
    pub exec_timeout: Duration,
    pub max_sandboxes: usize,
    pub vars: BTreeMap<String, LaunchVarConfig>,
    /// Present on a target reserved for the local owner command.
    pub owner_profiles: Option<BTreeMap<String, StreamProfile>>,
    resources: BoundResources,
}

impl Inputs {
    fn decode(section: &str, tables: BTreeMap<String, toml::Table>) -> anyhow::Result<Self> {
        let mut inputs = Self::default();
        for (name, mut table) in tables {
            let owner = format!("{section}.{name}");
            match table
                .remove("kind")
                .unwrap_or_else(|| "container".into())
                .as_str()
            {
                Some("container") => {
                    let value = toml::Value::Table(table).try_into().context(owner)?;
                    inputs.containers.insert(name, value);
                }
                Some("modal") => {
                    validate_name(section, &name)?;
                    let value: ModalInput = toml::Value::Table(table)
                        .try_into()
                        .with_context(|| owner.clone())?;
                    value.validate_partial(&owner).context(owner)?;
                    inputs.modal.insert(name, value);
                }
                // Strict and complete by itself: no template, default or context applies.
                #[cfg(feature = "peer")]
                Some("peer") => {
                    ensure!(
                        section == "targets",
                        "{owner} cannot be a peer: a peer is not a template"
                    );
                    validate_name(section, &name)?;
                    let value: super::PeerTarget = toml::Value::Table(table)
                        .try_into()
                        .with_context(|| owner.clone())?;
                    value.validate(&owner)?;
                    inputs.peers.insert(name, value);
                }
                #[cfg(feature = "peer")]
                _ => anyhow::bail!("{owner}.kind must be container, modal or peer"),
                #[cfg(not(feature = "peer"))]
                _ => anyhow::bail!("{owner}.kind must be container or modal"),
            }
        }
        Ok(inputs)
    }

    fn check_kinds(&self, templates: &Self, section: &str) -> anyhow::Result<()> {
        for (name, target) in &self.containers {
            for dependency in &target.use_templates {
                ensure!(
                    !templates.modal.contains_key(dependency),
                    "{section}.{name} cannot use Modal template {dependency:?} on a container"
                );
            }
        }
        for (name, target) in &self.modal {
            for dependency in target.dependencies() {
                ensure!(
                    !templates.containers.contains_key(dependency),
                    "{section}.{name} cannot use container template {dependency:?} on Modal"
                );
            }
        }
        Ok(())
    }
}

#[derive(Deserialize)]
struct TargetSections {
    #[serde(default)]
    targets: BTreeMap<String, toml::Table>,
    #[serde(default)]
    target_templates: BTreeMap<String, toml::Table>,
}

impl GatewayTargets {
    fn resolve(raw: TargetSections) -> anyhow::Result<Self> {
        let templates = Inputs::decode("target_templates", raw.target_templates)?;
        let targets = Inputs::decode("targets", raw.targets)?;
        templates.check_kinds(&templates, "target_templates")?;
        targets.check_kinds(&templates, "targets")?;
        let resolver = TemplateChainResolver {
            kind: "Modal target",
            templates: &templates.modal,
            dependencies: ModalInput::dependencies,
            overlay: ModalInput::overlay,
        };
        resolver.validate_references()?;
        let mut modal = BTreeMap::new();
        for (name, input) in &targets.modal {
            let owner = format!("targets.{name}");
            let mut completed = BTreeSet::new();
            let inherited = resolver.compose(
                ModalInput::default(),
                &owner,
                input.dependencies(),
                Some(&mut completed),
            )?;
            let effective = inherited
                .overlay(input)?
                .into_target()
                .with_context(|| format!("resolve {owner} with templates {completed:?}"))?;
            modal.insert(name.clone(), effective);
        }
        Ok(Self {
            templates,
            containers: targets.containers,
            declarations: targets.modal,
            modal,
            #[cfg(feature = "peer")]
            peers: targets.peers,
        })
    }
}

impl<'de> Deserialize<'de> for GatewayTargets {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::resolve(TargetSections::deserialize(deserializer)?)
            .map_err(|error| de::Error::custom(format!("{error:#}")))
    }
}

impl Serialize for GatewayTargets {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Section<'a> {
            #[serde(flatten)]
            containers: &'a BTreeMap<String, TargetConfigInput>,
            #[serde(flatten)]
            modal: &'a BTreeMap<String, ModalInput>,
            #[cfg(feature = "peer")]
            #[serde(flatten)]
            peers: BTreeMap<&'a str, Peer<'a>>,
        }
        #[cfg(feature = "peer")]
        #[derive(Serialize)]
        struct Peer<'a> {
            kind: &'static str,
            #[serde(flatten)]
            target: &'a super::PeerTarget,
        }
        let mut map = serializer.serialize_map(Some(2))?;
        map.serialize_entry(
            "target_templates",
            &Section {
                containers: &self.templates.containers,
                modal: &self.templates.modal,
                #[cfg(feature = "peer")]
                peers: BTreeMap::new(),
            },
        )?;
        map.serialize_entry(
            "targets",
            &Section {
                containers: &self.containers,
                modal: &self.declarations,
                #[cfg(feature = "peer")]
                peers: self
                    .peers
                    .iter()
                    .map(|(name, target)| {
                        (
                            name.as_str(),
                            Peer {
                                kind: "peer",
                                target,
                            },
                        )
                    })
                    .collect(),
            },
        )?;
        map.end()
    }
}

fn validate_duration(name: &str, text: &str, minimum: u64) -> anyhow::Result<()> {
    let value = parse_duration(text).with_context(|| name.to_owned())?;
    ensure!(
        value.subsec_nanos() == 0 && value.as_secs() >= minimum,
        "{name} must be an integral number of seconds and at least {minimum}s"
    );
    ensure!(value.as_secs() <= 86400, "{name} must not exceed 24h");
    Ok(())
}

impl ModalInput {
    fn dependencies(&self) -> &[String] {
        self.use_templates.as_deref().unwrap_or_default()
    }

    fn validate_partial(&self, owner: &str) -> anyhow::Result<()> {
        for dep in self.dependencies() {
            validate_name("Modal target template reference", dep)?;
        }
        if let Some(mode) = self.mode {
            ensure!(
                mode == TargetMode::Ephemeral,
                "Modal requires mode = \"ephemeral\""
            );
        }
        if let Some(image) = &self.image {
            ensure!(object_id(image, "im-"), "image must be a Modal Image ID");
        }
        if let Some(lifetime) = &self.max_lifetime {
            validate_duration("max_lifetime", lifetime, 60)?;
        }
        if let Some(modal) = &self.modal {
            if let Some(path) = &modal.workdir {
                ensure!(
                    absolute_path(path) && !path.contains(['{', '}']),
                    "modal.workdir must be an absolute, normalized guest path"
                );
            }
            if let Some(text) = &modal.idle_timeout {
                validate_duration("modal.idle_timeout", text, 1)?;
            }
            if let Some(text) = &modal.exec_timeout {
                validate_duration("modal.exec_timeout", text, 10)?;
            }
            ensure!(
                modal.max_sandboxes != Some(0),
                "modal.max_sandboxes must be positive"
            );
        }
        ensure!(
            self.owner_pty_slots.is_none_or(|slots| slots == 0),
            "owner_pty_slots must be 0: a Modal owner has no terminals"
        );
        if let Some(profiles) = &self.owner_profiles {
            validate_worker_profiles(profiles).context("owner_profiles")?;
        }
        let empty = BTreeMap::new();
        let vars = self.vars.as_ref().unwrap_or(&empty);
        validate_declarations(owner, vars)?;
        if let Some(resources) = &self.resources {
            resources.validate_partial(vars)?;
        }
        Ok(())
    }

    fn overlay(mut self, later: &Self) -> anyhow::Result<Self> {
        self.mode = later.mode.or(self.mode);
        self.network_enabled = later.network_enabled.or(self.network_enabled);
        self.image = later.image.clone().or(self.image);
        self.max_lifetime = later.max_lifetime.clone().or(self.max_lifetime);
        if let Some(next) = &later.modal {
            let modal = self.modal.get_or_insert_default();
            modal.workdir = next.workdir.clone().or(modal.workdir.take());
            modal.idle_timeout = next.idle_timeout.clone().or(modal.idle_timeout.take());
            modal.exec_timeout = next.exec_timeout.clone().or(modal.exec_timeout.take());
            modal.max_sandboxes = next.max_sandboxes.or(modal.max_sandboxes);
        }
        if let Some(next) = &later.resources {
            self.resources.get_or_insert_default().overlay(next);
        }
        if let Some(vars) = &later.vars {
            self.vars.get_or_insert_default().extend(vars.clone());
        }
        if let Some(profiles) = &later.owner_profiles {
            // Profiles are an indivisible grant, as on a container target. A
            // later set never keeps an inherited command or environment.
            self.owner_profiles = Some(profiles.clone());
        }
        self.owner_pty_slots = later.owner_pty_slots.or(self.owner_pty_slots);
        Ok(self)
    }

    fn into_target(self) -> anyhow::Result<ModalTarget> {
        self.mode.context("mode = \"ephemeral\" is required")?;
        ensure!(
            self.owner_profiles.is_some() || self.owner_pty_slots.is_none(),
            "owner_pty_slots requires owner_profiles"
        );
        let modal = self.modal.unwrap_or_default();
        let mut vars = self.vars.unwrap_or_default();
        let resources = self.resources.unwrap_or_default().bind(&mut vars)?;
        let target = ModalTarget {
            network_enabled: self.network_enabled.unwrap_or(false),
            image: self.image.context("image is required")?,
            max_lifetime: parse_duration(&self.max_lifetime.context("max_lifetime is required")?)?,
            workdir: modal.workdir.context("modal.workdir is required")?,
            idle_timeout: parse_duration(
                &modal
                    .idle_timeout
                    .context("modal.idle_timeout is required")?,
            )?,
            exec_timeout: parse_duration(
                &modal
                    .exec_timeout
                    .context("modal.exec_timeout is required")?,
            )?,
            max_sandboxes: modal
                .max_sandboxes
                .context("modal.max_sandboxes is required")?,
            vars,
            owner_profiles: self.owner_profiles,
            resources,
        };
        target.validate_owner()?;
        ensure!(
            target.idle_timeout < target.max_lifetime,
            "modal.idle_timeout must be shorter than max_lifetime"
        );
        ensure!(
            target.exec_timeout < target.max_lifetime,
            "modal.exec_timeout must be shorter than max_lifetime"
        );
        Ok(target)
    }
}

impl ModalTarget {
    pub fn selection(
        &self,
        resolved: &BTreeMap<String, String>,
    ) -> anyhow::Result<ResourceSelection> {
        validate_menu(&self.vars, resolved)?;
        self.resources.selection(resolved)
    }

    pub fn public_resources(&self) -> serde_json::Value {
        self.resources.public_resources()
    }

    pub fn public_bindings(&self) -> serde_json::Value {
        self.resources.public_bindings()
    }

    /// One digest per profile, computed as on a container owner target.
    pub fn owner_profile_digests(&self) -> Option<BTreeMap<String, String>> {
        self.owner_profiles.as_ref().map(profile_digests)
    }

    /// An owner target admits no terminals on Modal.
    pub fn owner_pty_limit(&self) -> Option<u16> {
        self.owner_profiles.as_ref().map(|_| 0)
    }

    // The owner command accepts no choices, so the guest must be fully
    // described by the target: offline, with a worker inside the workspace
    // and resources that resolve from defaults alone.
    fn validate_owner(&self) -> anyhow::Result<()> {
        let Some(profiles) = &self.owner_profiles else {
            return Ok(());
        };
        ensure!(
            !self.network_enabled,
            "owner_profiles require network_enabled = false"
        );
        for (name, profile) in profiles {
            ensure!(
                Path::new(&profile.cwd).starts_with(&self.workdir),
                "owner profile {name:?} cwd must be at or below modal.workdir"
            );
        }
        let mut defaults = BTreeMap::new();
        for (name, var) in &self.vars {
            let Some(LaunchVarValue::String(value)) = &var.default else {
                anyhow::bail!("owner_profiles require a default for resource variable {name:?}");
            };
            defaults.insert(name.clone(), value.clone());
        }
        self.selection(&defaults)
            .context("owner_profiles require default resources that resolve")?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn test_fixture() -> Self {
        toml::from_str::<ModalInput>(
            r#"
mode = "ephemeral"
image = "im-image"
max_lifetime = "1h"
resources = { cpu = 2, memory_mib = 512 }
modal = { workdir = "/work", idle_timeout = "10m", exec_timeout = "90s", max_sandboxes = 2 }
"#,
        )
        .unwrap()
        .into_target()
        .unwrap()
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModalConfig {
    pub helper: Option<PathBuf>,
    pub config_file: PathBuf,
    pub profile: String,
    pub environment: String,
    pub app: String,
    pub app_id: String,
    pub proxy_url: Option<String>,
    pub ca_file: Option<PathBuf>,
}

impl std::fmt::Debug for ModalConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Config validation can encounter a proxy URL carrying credentials.
        f.debug_struct("ModalConfig").finish_non_exhaustive()
    }
}

fn valid_name(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_'))
}

fn object_id(value: &str, prefix: &str) -> bool {
    value.len() <= 128
        && value
            .strip_prefix(prefix)
            .is_some_and(|id| !id.is_empty() && id.bytes().all(|c| c.is_ascii_alphanumeric()))
}

fn absolute_path(value: &str) -> bool {
    value == "/"
        || (value.starts_with('/')
            && !value.contains('\0')
            && value[1..]
                .split('/')
                .all(|part| !matches!(part, "" | "." | "..")))
}

// Parse a bare HTTP CONNECT endpoint. In particular reject userinfo, query,
// alternate path and invalid ports before the credentialed helper starts.
fn valid_proxy(url: &str) -> bool {
    let Some(authority) = url.strip_prefix("http://") else {
        return false;
    };
    let authority = authority.strip_suffix('/').unwrap_or(authority);
    if authority.contains('@') {
        return false;
    }
    let Ok(parsed) = authority.parse::<axum::http::uri::Authority>() else {
        return false;
    };
    let host = parsed.host();
    let Some(port) = authority.strip_prefix(host) else {
        return false;
    };
    if !port.is_empty()
        && (!port
            .strip_prefix(':')
            .is_some_and(|p| p.bytes().all(|b| b.is_ascii_digit()))
            || parsed.port_u16().is_none_or(|p| p == 0))
    {
        return false;
    }
    if let Some(ip) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        return ip.parse::<std::net::Ipv6Addr>().is_ok();
    }
    host.len() <= 253
        && host
            .strip_suffix('.')
            .unwrap_or(host)
            .split('.')
            .all(|label| {
                (1..=63).contains(&label.len())
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || c == b'-')
            })
}

impl ModalConfig {
    pub(super) fn validate(&self) -> anyhow::Result<()> {
        for (name, path) in [
            ("helper", self.helper.as_ref()),
            ("config_file", Some(&self.config_file)),
            ("ca_file", self.ca_file.as_ref()),
        ] {
            if let Some(path) = path {
                ensure!(
                    path.to_str()
                        .is_some_and(|s| absolute_path(s) && s != "/" && !s.contains(['{', '}'])),
                    "modal.{name} requires an absolute, normalized file path"
                );
            }
        }
        ensure!(valid_name(&self.profile), "invalid modal.profile");
        ensure!(
            valid_name(&self.environment)
                && self.environment.as_bytes()[0].is_ascii_alphanumeric()
                && !self.environment.to_ascii_lowercase().starts_with("en-"),
            "modal.environment requires a name"
        );
        ensure!(
            object_id(&self.app_id, "ap-"),
            "modal.app_id must be an App ID"
        );
        // SDK 1.7.1 treats ap- plus 22 alphanumerics as an ID lookup,
        // bypassing environment selection even in the name parameter.
        ensure!(
            valid_name(&self.app)
                && self.app != self.app_id
                && !(self.app.len() == 25 && object_id(&self.app, "ap-")),
            "modal.app must be the App name"
        );
        if let Some(url) = &self.proxy_url {
            ensure!(
                valid_proxy(url),
                "modal.proxy_url requires a credential-free HTTP proxy endpoint"
            );
        }
        Ok(())
    }
}

pub(crate) fn validate_modal_command(
    argv: &[String],
    cwd: Option<&str>,
    env: &BTreeMap<String, String>,
) -> anyhow::Result<()> {
    validate_command("Modal", argv)?;
    // UTF-8 bytes with one terminator per argument also bound the SDK's
    // character-count limit. Raw argv is never interpreted as a template.
    let mut remaining: usize = 64 * 1024;
    for arg in argv {
        ensure!(
            !arg.contains('\0'),
            "Modal command arguments must not contain NUL"
        );
        remaining = remaining
            .checked_sub(arg.len() + 1)
            .context("Modal command exceeds 64 KiB")?;
    }
    if let Some(cwd) = cwd {
        ensure!(
            absolute_path(cwd),
            "Modal cwd must be an absolute, normalized guest path"
        );
    }
    for (key, value) in env {
        validate_env_key(key)?;
        ensure!(
            !key.starts_with("AW_") && !key.starts_with("MODAL_"),
            "reserved Modal launch environment key"
        );
        ensure!(
            !value.contains('\0'),
            "Modal environment values must not contain NUL"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests;
