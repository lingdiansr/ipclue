use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Family {
    Auto,
    Ipv4,
    Ipv6,
}

impl Family {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Ipv4 => "ipv4",
            Self::Ipv6 => "ipv6",
        }
    }

    pub fn matches(self, addr: &std::net::IpAddr) -> bool {
        match self {
            Self::Auto => true,
            Self::Ipv4 => addr.is_ipv4(),
            Self::Ipv6 => addr.is_ipv6(),
        }
    }
}

impl fmt::Display for Family {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Family {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "auto" => Ok(Self::Auto),
            "ipv4" => Ok(Self::Ipv4),
            "ipv6" => Ok(Self::Ipv6),
            _ => Err(Error::Config(format!("invalid family {s:?}"))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IpSource {
    Local,
    Egress,
    Connection,
}

impl IpSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Egress => "egress",
            Self::Connection => "connection",
        }
    }
}

impl FromStr for IpSource {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "local" => Ok(Self::Local),
            "egress" => Ok(Self::Egress),
            "connection" => Ok(Self::Connection),
            _ => Err(Error::Config(format!("invalid ip source {s:?}"))),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedLocation {
    pub latitude: f64,
    pub longitude: f64,
    pub accuracy: f64,
    pub timestamp: u64,
    pub description: String,
}

impl ParsedLocation {
    pub const DEFAULT_ACCURACY: f64 = 25_000.0;
    const MAX_TIMESTAMP_SECS: u64 = 253_402_300_799;

    pub fn build(
        latitude: f64,
        longitude: f64,
        accuracy: Option<f64>,
        timestamp: Option<u64>,
        description: Option<String>,
        default_accuracy: f64,
    ) -> Result<Self> {
        let accuracy = accuracy.unwrap_or(default_accuracy);
        if !latitude.is_finite() || !(-90.0..=90.0).contains(&latitude) {
            return Err(Error::OutputInvalid(format!(
                "latitude {latitude} is outside [-90, 90]"
            )));
        }
        if !longitude.is_finite() || !(-180.0..=180.0).contains(&longitude) {
            return Err(Error::OutputInvalid(format!(
                "longitude {longitude} is outside [-180, 180]"
            )));
        }
        if !accuracy.is_finite() || accuracy < 0.0 {
            return Err(Error::OutputInvalid(format!(
                "accuracy {accuracy} is invalid"
            )));
        }
        let timestamp = timestamp.unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0)
        });
        if timestamp > Self::MAX_TIMESTAMP_SECS {
            return Err(Error::OutputInvalid(format!(
                "timestamp {timestamp} is out of range"
            )));
        }
        Ok(Self {
            latitude,
            longitude,
            accuracy,
            timestamp,
            description: description.unwrap_or_default(),
        })
    }

    /// Great-circle distance in metres.
    pub fn distance_m(&self, other: &Self) -> f64 {
        const EARTH_RADIUS_M: f64 = 6_371_000.0;
        let lat1 = self.latitude.to_radians();
        let lat2 = other.latitude.to_radians();
        let dlat = (other.latitude - self.latitude).to_radians();
        let dlng = (other.longitude - self.longitude).to_radians();
        let a = (dlat / 2.0).sin().powi(2) + lat1.cos() * lat2.cos() * (dlng / 2.0).sin().powi(2);
        2.0 * EARTH_RADIUS_M * a.sqrt().asin()
    }
}
