use std::{collections::HashMap, net::IpAddr, num::NonZeroU32, time::Duration};

use anyhow::{Context, Result};
use ipnet::Ipv4Net;
use serde::{Deserialize, Deserializer, Serialize, de};

use crate::{LeaseTime, wire::client_classes::ClientClasses};

pub mod client_classes;
pub mod v4;
pub mod v6;

/// top-level config type
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct Config {
    pub interfaces: Option<Vec<Interface>>,
    #[serde(default = "default_chaddr_only")]
    pub chaddr_only: bool,
    pub flood_protection_threshold: Option<FloodThreshold>,
    #[serde(default = "default_cache_threshold")]
    pub cache_threshold: u32,
    #[serde(default = "default_bootp_enable")]
    pub bootp_enable: bool,
    #[serde(default = "default_rapid_commit")]
    pub rapid_commit: bool,
    #[serde(default)]
    pub networks: HashMap<Ipv4Net, v4::Net>,
    pub v6: Option<v6::Config>,
    pub client_classes: Option<ClientClasses>,
    pub ddns: Option<v4::ddns::Ddns>,
}

/// Replacement text for secret values removed by [`Config::redact_secrets`].
pub const REDACTED: &str = "**REDACTED**";

impl Config {
    /// Parse a config, trying JSON first and then YAML (the same order as
    /// [`crate::v4::Config::new`]).
    pub fn parse_str(input: &str) -> Result<Self> {
        match serde_json::from_str(input) {
            Ok(cfg) => Ok(cfg),
            Err(_) => {
                crate::yaml::from_str(input).context("could not parse config as JSON or YAML")
            }
        }
    }

    /// Replace all secret material (DDNS TSIG key data) with [`REDACTED`].
    ///
    /// Use this before exposing a config to anyone who is not allowed to see
    /// the secrets.
    pub fn redact_secrets(&mut self) {
        if let Some(ddns) = self.ddns.as_mut() {
            for key in ddns.tsig_keys.values_mut() {
                key.data = REDACTED.to_owned();
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Interface {
    pub name: String,
    pub addr: Option<IpAddr>,
}

impl TryFrom<String> for Interface {
    type Error = anyhow::Error;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        let mut iter = s.split('@');
        let name = iter
            .next()
            .ok_or_else(|| anyhow::Error::msg("missing interface"))?
            .to_owned();
        if name.is_empty() {
            return Err(anyhow::Error::msg("missing interface"));
        }
        Ok(Self {
            name,
            addr: iter.next().map(|s| s.parse::<IpAddr>()).transpose()?,
        })
    }
}

impl From<Interface> for String {
    fn from(iface: Interface) -> Self {
        if let Some(addr) = iface.addr {
            format!("{}@{}", iface.name, addr)
        } else {
            iface.name
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct FloodThreshold {
    pub packets: NonZeroU32,
    pub secs: NonZeroU32,
}

/// A lease time: `default`, with optional `min` and `max` bounds for
/// client-requested times. A missing bound defaults to `default`.
///
/// Deserializing fails if the effective `min` is greater than the effective
/// `max` (e.g. `default: 3600, max: 1800`), which would make lease-time
/// clamping panic when a client requests a lease time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "MinMaxUnchecked")]
pub struct MinMax {
    pub default: NonZeroU32,
    pub min: Option<NonZeroU32>,
    pub max: Option<NonZeroU32>,
}

#[derive(Deserialize)]
struct MinMaxUnchecked {
    #[serde(deserialize_with = "deserialize_duration")]
    default: NonZeroU32,
    #[serde(default, deserialize_with = "deserialize_optional_duration")]
    min: Option<NonZeroU32>,
    #[serde(default, deserialize_with = "deserialize_optional_duration")]
    max: Option<NonZeroU32>,
}

impl TryFrom<MinMaxUnchecked> for MinMax {
    type Error = String;

    fn try_from(v: MinMaxUnchecked) -> Result<Self, Self::Error> {
        let min = v.min.unwrap_or(v.default);
        let max = v.max.unwrap_or(v.default);
        if min > max {
            return Err(format!(
                "lease time min ({min}) is greater than max ({max}); \
                 a missing min or max defaults to `default` ({})",
                v.default
            ));
        }
        Ok(Self {
            default: v.default,
            min: v.min,
            max: v.max,
        })
    }
}

pub const fn default_ping_to() -> u64 {
    500
}

pub const fn default_authoritative() -> bool {
    true
}

pub const fn default_probation() -> u64 {
    86_400
}

pub const fn default_chaddr_only() -> bool {
    false
}

pub const fn default_bootp_enable() -> bool {
    true
}

pub const fn default_rapid_commit() -> bool {
    false
}

pub fn default_cache_threshold() -> u32 {
    0
}

impl Default for MinMax {
    fn default() -> Self {
        Self {
            default: NonZeroU32::new(86400).unwrap(),    // 24 hours
            min: Some(NonZeroU32::new(1200).unwrap()),   // 20 minutes
            max: Some(NonZeroU32::new(604800).unwrap()), // 7 days
        }
    }
}

impl From<MinMax> for LeaseTime {
    fn from(lease_time: MinMax) -> Self {
        let default = Duration::from_secs(lease_time.default.get() as u64);
        let min = lease_time
            .min
            .map(|n| Duration::from_secs(n.get() as u64))
            .unwrap_or(default);
        let max = lease_time
            .max
            .map(|n| Duration::from_secs(n.get() as u64))
            .unwrap_or(default);
        Self { default, min, max }
    }
}

/// Parse a duration string with optional time units
/// Accepts: "3600", "3600s", "60m", "24h"
/// If no unit is specified, assumes seconds
fn parse_duration(s: &str) -> Result<u32> {
    let s = s.trim();
    if s.is_empty() {
        return Err(anyhow::Error::msg("empty duration string"));
    }

    let end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    // split units
    let (num, unit) = s.split_at(end);
    let num = num.parse::<u32>().context("invalid number")?;

    let num_seconds = match unit.trim() {
        "" | "s" => 1,
        "m" => 60,
        "h" => 3600,
        other => anyhow::bail!(
            "unknown time unit '{}', only 'h', 'm', or 's' are supported",
            other
        ),
    };

    num.checked_mul(num_seconds)
        .context("duration value overflow")
}

#[derive(Deserialize)]
#[serde(untagged)]
enum LeaseDuration {
    Seconds(u64),
    String(String),
}

impl LeaseDuration {
    fn into_nonzero<E: de::Error>(self) -> Result<NonZeroU32, E> {
        match self {
            LeaseDuration::Seconds(val) => NonZeroU32::new(
                u32::try_from(val).map_err(|_| E::custom("duration value too large"))?,
            )
            .ok_or_else(|| E::custom("duration cannot be zero")),
            LeaseDuration::String(s) => NonZeroU32::new(parse_duration(&s).map_err(E::custom)?)
                .ok_or_else(|| E::custom("duration cannot be zero")),
        }
    }
}

fn deserialize_duration<'de, D>(de: D) -> Result<NonZeroU32, D::Error>
where
    D: Deserializer<'de>,
{
    LeaseDuration::deserialize(de)?.into_nonzero()
}

fn deserialize_optional_duration<'de, D>(de: D) -> Result<Option<NonZeroU32>, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<LeaseDuration>::deserialize(de)?
        .map(LeaseDuration::into_nonzero)
        .transpose()
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(untagged)]
pub(crate) enum MaybeList<T> {
    Val(T),
    List(Vec<T>),
}

#[cfg(test)]
mod tests {
    use super::*;

    pub static EXAMPLE: &str = include_str!("../../../../example.yaml");

    // test we can encode/decode example file
    #[test]
    fn test_example() {
        let cfg: crate::wire::Config = crate::yaml::from_str(EXAMPLE).unwrap();
        println!("{cfg:#?}");
        // back to the yaml
        let s = crate::yaml::to_string(&cfg).unwrap();
        println!("{s}");
    }

    #[test]
    fn test_interface() {
        let iface = Interface {
            name: "eth0".to_string(),
            addr: Some([192, 168, 1, 1].into()),
        };

        let s = serde_json::to_string(&iface).unwrap();
        assert_eq!(s, "\"eth0@192.168.1.1\"");

        let err = serde_json::from_str::<Interface>("\"@192.168.1.1\"");
        assert!(err.is_err());

        let json_test: Interface = serde_json::from_str(&s).unwrap();
        assert_eq!(iface, json_test);

        let no_addr = Interface {
            name: "lo".to_string(),
            addr: None,
        };
        let json_no_addr = serde_json::to_string(&no_addr).unwrap();
        assert_eq!(json_no_addr, "\"lo\"");
        let test_no_addr: Interface = serde_json::from_str(&json_no_addr).unwrap();
        assert_eq!(no_addr, test_no_addr);
    }

    #[test]
    fn test_parse_duration() {
        assert_eq!(parse_duration("3600s").unwrap(), 3600);
        assert_eq!(parse_duration("60s").unwrap(), 60);
        assert_eq!(parse_duration("1s").unwrap(), 1);

        assert_eq!(parse_duration("60m").unwrap(), 3600);
        assert_eq!(parse_duration("1m").unwrap(), 60);
        assert_eq!(parse_duration("90m").unwrap(), 5400);

        assert_eq!(parse_duration("24h").unwrap(), 86400);
        assert_eq!(parse_duration("1h").unwrap(), 3600);
        assert_eq!(parse_duration("48h").unwrap(), 172800);
    }

    #[test]
    fn test_parse_duration_invalid_unit() {
        assert!(parse_duration("60d").is_err());
        assert!(parse_duration("60w").is_err());
        assert!(parse_duration("60x").is_err());
        assert!(parse_duration("60mins").is_err());
    }

    #[test]
    fn test_minmax() {
        let json = r#"{"default": 3600, "min": 1200, "max": 7200}"#;
        let minmax: MinMax = serde_json::from_str(json).unwrap();
        assert_eq!(minmax.default.get(), 3600);
        assert_eq!(minmax.min.unwrap().get(), 1200);
        assert_eq!(minmax.max.unwrap().get(), 7200);
    }

    #[test]
    fn test_minmax_strings() {
        let json = r#"{"default": "1h", "min": "20m", "max": "2h"}"#;
        let minmax: MinMax = serde_json::from_str(json).unwrap();
        assert_eq!(minmax.default.get(), 3600);
        assert_eq!(minmax.min.unwrap().get(), 1200);
        assert_eq!(minmax.max.unwrap().get(), 7200);
    }

    #[test]
    fn test_minmax_rejects_min_above_max() {
        for json in [
            r#"{"default": 3600, "min": 7200, "max": 1200}"#,
            // missing bounds default to `default`
            r#"{"default": 3600, "max": 1800}"#,
            r#"{"default": 3600, "min": 7200}"#,
        ] {
            let err = serde_json::from_str::<MinMax>(json).unwrap_err();
            assert!(
                err.to_string().contains("greater than max"),
                "{json}: {err}"
            );
        }
        let yaml = "default: 3600\nmax: 1800\n";
        assert!(crate::yaml::from_str::<MinMax>(yaml).is_err());
        // equal bounds and default outside [min, max] are still accepted
        for json in [
            r#"{"default": 3600, "min": 3600, "max": 3600}"#,
            r#"{"default": 3600, "min": 60, "max": 120}"#,
            r#"{"default": 3600, "min": 60}"#,
        ] {
            serde_json::from_str::<MinMax>(json).unwrap();
        }
    }
}
