//! Project native network configuration separately from identity. Invalid
//! evidence prevents admission but must never make the guest uninspectable.
use super::parse::{object, parse_object};
use serde::de::{self, IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::value::RawValue;
use std::collections::BTreeSet;
use std::fmt;

fn inspect_object<'a, T: Deserialize<'a>>(stdout: &'a [u8]) -> Option<T> {
    let [raw] = serde_json::from_slice::<[&RawValue; 1]>(stdout).ok()?;
    parse_object(raw.get().as_bytes())
}

fn named(name: &str) -> bool {
    !name.is_empty() && !name.contains(char::is_whitespace) && !name.eq_ignore_ascii_case("none")
}

pub(super) fn linux(stdout: &[u8]) -> Option<bool> {
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Row<'a> {
        #[serde(deserialize_with = "object")]
        host_config: Host,
        #[serde(deserialize_with = "object")]
        config: Config,
        #[serde(borrow)]
        network_settings: Option<&'a RawValue>,
    }
    #[derive(Deserialize)]
    struct Host {
        #[serde(rename = "NetworkMode")]
        mode: String,
    }
    #[derive(Deserialize)]
    struct Config {
        #[serde(default, rename = "NetworkDisabled")]
        disabled: bool,
    }
    #[derive(Deserialize)]
    struct Settings {
        #[serde(rename = "Networks")]
        networks: Option<Attachments>,
    }

    let row: Row = inspect_object(stdout)?;
    let enabled = match row.host_config.mode.as_str() {
        "none" => false,
        mode if named(mode) && !row.config.disabled => true,
        _ => return None,
    };
    // Engines can report a null settings object or map on a stopped guest.
    // A Docker/Podman "none" endpoint can itself have an opaque network ID.
    if let Some(raw) = row.network_settings {
        let settings: Settings = parse_object(raw.get().as_bytes())?;
        if let Some(Attachments(keys)) = settings.networks {
            let consistent = if enabled {
                keys.iter().all(|key| named(key))
            } else {
                keys.iter().all(|key| key == "none")
            };
            if !consistent {
                return None;
            }
        }
    }
    Some(enabled)
}

// Map deserialization normally overwrites duplicate keys.
struct Attachments(BTreeSet<String>);

impl<'de> Deserialize<'de> for Attachments {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Keys;
        impl<'de> Visitor<'de> for Keys {
            type Value = Attachments;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a map of network attachments")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Attachments, A::Error> {
                let mut keys = BTreeSet::new();
                while let Some((key, _)) = map.next_entry::<String, IgnoredAny>()? {
                    if !keys.insert(key) {
                        return Err(de::Error::custom("duplicate network"));
                    }
                }
                Ok(Attachments(keys))
            }
        }
        d.deserialize_map(Keys)
    }
}

pub(super) fn apple(stdout: &[u8]) -> Option<bool> {
    #[derive(Deserialize)]
    struct Row<'a> {
        #[serde(borrow, deserialize_with = "object")]
        configuration: Configuration<'a>,
    }
    #[derive(Deserialize)]
    struct Configuration<'a> {
        #[serde(borrow)]
        networks: Vec<&'a RawValue>,
    }
    #[derive(Deserialize)]
    struct Attachment {
        network: String,
    }

    let row: Row = inspect_object(stdout)?;
    for raw in &row.configuration.networks {
        let item: Attachment = parse_object(raw.get().as_bytes())?;
        if !named(&item.network) {
            return None;
        }
    }
    Some(!row.configuration.networks.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_network_mode_and_optional_attachments_must_agree() {
        let read = |host: &str, config: &str, settings: &str| {
            let raw = format!(r#"[{{"HostConfig":{host},"Config":{config}{settings}}}]"#);
            linux(raw.as_bytes())
        };
        assert_eq!(linux(br#"[[{"NetworkMode":"none"},{},null]]"#), None);
        let none = r#"{"NetworkMode":"none"}"#;
        let host = r#"{"NetworkMode":"host"}"#;
        for settings in [
            "",
            r#","NetworkSettings":null"#,
            r#","NetworkSettings":{"Networks":null}"#,
            r#","NetworkSettings":{"Networks":{}}"#,
        ] {
            assert_eq!(read(none, "{}", settings), Some(false));
            assert_eq!(read(host, "{}", settings), Some(true));
        }
        for invalid in [
            "null",
            "{}",
            r#"["none"]"#,
            r#"{"NetworkMode":false}"#,
            r#"{"NetworkMode":""}"#,
            r#"{"NetworkMode":"NONE"}"#,
            r#"{"NetworkMode":"none "}"#,
            r#"{"NetworkMode":"bridge","NetworkMode":"none"}"#,
        ] {
            assert_eq!(read(invalid, "{}", ""), None, "{invalid}");
        }
        assert_eq!(read(host, r#"{"NetworkDisabled":true}"#, ""), None);
        for invalid in [
            r#","NetworkSettings":[]"#,
            r#","NetworkSettings":{"Networks":[]}"#,
            r#","NetworkSettings":{"Networks":{"none":{},"none":{}}}"#,
            r#","NetworkSettings":{"Networks":null,"Networks":null}"#,
        ] {
            assert_eq!(read(none, "{}", invalid), None);
        }
        let offline = r#","NetworkSettings":{"Networks":{"none":{"NetworkID":"id"}}}"#;
        assert_eq!(read(none, "{}", offline), Some(false));
        assert_eq!(read(host, "{}", offline), None);
        let bridge = r#","NetworkSettings":{"Networks":{"bridge":{}}}"#;
        assert_eq!(read(none, "{}", bridge), None);
        assert_eq!(read(host, "{}", bridge), Some(true));
    }

    #[test]
    fn apple_uses_network_configuration_not_transient_status() {
        assert_eq!(apple(br#"[[{"networks":[]}]]"#), None);
        for (networks, expected) in [
            ("[]", Some(false)),
            (r#"[{"network":"default","options":{}}]"#, Some(true)),
            ("null", None),
            ("{}", None),
            ("[{}]", None),
            (r#"[["default"]]"#, None),
            (r#"[{"network":"none"}]"#, None),
            (r#"[{"network":"NONE"}]"#, None),
            (r#"[{"network":"ok"},{"network":"bad name"}]"#, None),
            (r#"[{"network":"a","network":"b"}]"#, None),
        ] {
            let raw = format!(
                r#"[{{"configuration":{{"networks":{networks}}},"status":{{"networks":[]}}}}]"#
            );
            assert_eq!(apple(raw.as_bytes()), expected, "{networks}");
        }
        assert_eq!(
            apple(br#"[{"configuration":{},"status":{"networks":[]}}]"#),
            None
        );
    }
}
