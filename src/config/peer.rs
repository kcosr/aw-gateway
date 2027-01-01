//! A peer target names another Gateway's execution API. It is a client
//! destination only: nothing runs locally for it, it inherits nothing, and no
//! launch, default or template may refer to it. In this build the `[http]`
//! table belongs to the peer listener, which reads and checks it itself.
use super::TlsClientTrustMode;
use anyhow::{Context, bail, ensure};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::net::IpAddr;
use std::path::{Component, Path, PathBuf};

const MAX_PROFILE_BYTES: usize = 64;

/// Where a profile's sessions run. The server profile and the client target each
/// state it, and a session opens only when they agree, so a profile cannot start
/// sending a caller's files to a hosted provider unnoticed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PeerBackend {
    /// A container on the server's own host.
    #[default]
    Podman,
    /// A sandbox at the hosted provider the server is configured for.
    Modal,
}

impl PeerBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Podman => "podman",
            Self::Modal => "modal",
        }
    }
}

/// `[targets.NAME]` with `kind = "peer"`. Every field is required except `ca_file`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PeerTarget {
    /// The server's origin: `https://host[:port]`, or `http://` on a loopback address.
    pub endpoint: String,
    /// The one server profile this destination opens sessions in.
    pub profile: String,
    /// Where that profile must run its sessions. A server that answers otherwise is refused.
    #[serde(default)]
    pub backend: PeerBackend,
    /// Holds the bearer key. Read when a request is made, never stored in configuration.
    pub token_file: PathBuf,
    pub trust: TlsClientTrustMode,
    /// The private roots for `custom` and `system_plus_custom`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_file: Option<PathBuf>,
}

impl PeerTarget {
    pub(super) fn validate(&self, owner: &str) -> anyhow::Result<()> {
        let endpoint =
            Endpoint::parse(&self.endpoint).with_context(|| format!("{owner}.endpoint"))?;
        let plain =
            |ch: char| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-' || ch == '_';
        ensure!(
            !self.profile.is_empty()
                && self.profile.len() <= MAX_PROFILE_BYTES
                && self.profile.chars().all(plain),
            "{owner}.profile must be 1 to {MAX_PROFILE_BYTES} lowercase letters, digits, '-' or '_'"
        );
        secret_path(&self.token_file).with_context(|| format!("{owner}.token_file"))?;
        match (self.trust, &self.ca_file) {
            (TlsClientTrustMode::System, None) => {}
            (TlsClientTrustMode::Insecure, None) => ensure!(
                endpoint.loopback && !endpoint.tls,
                "{owner}.trust = \"insecure\" is only for a loopback endpoint over plain HTTP, use custom roots for HTTPS"
            ),
            (TlsClientTrustMode::Custom | TlsClientTrustMode::SystemPlusCustom, Some(roots)) => {
                secret_path(roots).with_context(|| format!("{owner}.ca_file"))?;
            }
            (TlsClientTrustMode::Custom | TlsClientTrustMode::SystemPlusCustom, None) => {
                bail!("{owner}.ca_file is required by its trust mode")
            }
            (_, Some(_)) => bail!(
                "{owner}.ca_file is only used with trust = \"custom\" or \"system_plus_custom\""
            ),
        }
        ensure!(
            endpoint.tls || self.ca_file.is_none(),
            "{owner}.ca_file has no use on an http endpoint"
        );
        Ok(())
    }
}

struct Endpoint {
    tls: bool,
    loopback: bool,
}

impl Endpoint {
    /// An origin and nothing more. Only an address literal counts as loopback: a name can resolve anywhere.
    fn parse(text: &str) -> anyhow::Result<Self> {
        let (tls, authority) = match (text.strip_prefix("https://"), text.strip_prefix("http://")) {
            (Some(rest), _) => (true, rest),
            (_, Some(rest)) => (false, rest),
            _ => bail!("must start with https://"),
        };
        let (host, port) = match authority.strip_prefix('[') {
            Some(rest) => {
                let (address, port) = rest.split_once(']').context("has an unclosed address")?;
                ensure!(
                    address.parse::<std::net::Ipv6Addr>().is_ok(),
                    "has a malformed address"
                );
                (address, port)
            }
            None => authority.split_at(authority.find(':').unwrap_or(authority.len())),
        };
        if let Some(port) = port.strip_prefix(':') {
            ensure!(
                !port.starts_with('+') && port.parse::<u16>().is_ok_and(|port| port != 0),
                "has a malformed port"
            );
        } else {
            ensure!(
                port.is_empty(),
                "must be an origin such as https://host:9443, without a path"
            );
        }
        let label = |label: &str| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
        };
        let address = host.parse::<IpAddr>().ok();
        ensure!(
            address.is_some() || (host.len() <= 253 && host.split('.').all(label)),
            "must be an origin such as https://host:9443, without a path"
        );
        let loopback = address.is_some_and(|address| address.is_loopback());
        ensure!(
            tls || loopback,
            "must use https unless the host is a loopback address"
        );
        Ok(Self { tls, loopback })
    }
}

/// An absolute file path with nothing to resolve. The file is not opened here.
fn secret_path(path: &Path) -> anyhow::Result<()> {
    ensure!(
        path.to_str()
            .is_some_and(|text| !text.contains('\0') && !text.ends_with('/'))
            && path.is_absolute()
            && path.file_name().is_some()
            && path
                .components()
                .all(|part| matches!(part, Component::RootDir | Component::Normal(_))),
        "must be an absolute file path without '.' or '..' segments"
    );
    Ok(())
}

/// The `[http]` table exactly as written, for the peer listener alone. Shared
/// validation ignores it, and no part of it is ever printed or serialized.
#[derive(Clone, Default)]
pub struct HttpTable(Option<toml::Value>);

impl HttpTable {
    /// The table, when the configuration has one.
    pub fn table(&self) -> Option<&toml::Value> {
        self.0.as_ref()
    }

    pub(super) fn is_absent(&self) -> bool {
        self.0.is_none()
    }
}

impl std::fmt::Debug for HttpTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_some() {
            "HttpTable(<redacted>)"
        } else {
            "HttpTable(absent)"
        })
    }
}

impl<'de> Deserialize<'de> for HttpTable {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        toml::Value::deserialize(deserializer).map(|value| Self(Some(value)))
    }
}

impl Serialize for HttpTable {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str("<redacted>")
    }
}
