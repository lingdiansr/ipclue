use std::collections::{HashMap, HashSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;

use crate::error::{Error, Result};
use crate::template::validate_template;
use crate::types::{Family, IpSource};

const DEFAULT_TIMEOUT_MS: u64 = 5_000;
const DEFAULT_CACHE_TTL_SECS: u64 = 600;
const DEFAULT_NEGATIVE_CACHE_TTL_SECS: u64 = 60;
const DEFAULT_MAX_BODY_BYTES: usize = 262_144;
const DEFAULT_MAX_REDIRECTS: usize = 2;
const DEFAULT_ACCURACY: f64 = 25_000.0;
const DEFAULT_MAX_STALE_SECS: u64 = 3_600;
const DEFAULT_REFRESH_SECS: u64 = 600;
const DEFAULT_EGRESS_TIMEOUT_MS: u64 = 5_000;
const DEFAULT_EGRESS_CACHE_TTL_SECS: u64 = 3_600;
const DEFAULT_AGENT_AUTHORIZE_TIMEOUT_SECS: u64 = 60;

#[derive(Debug, Clone)]
pub struct Config {
    pub service: ServiceConfig,
    pub agent: AgentConfig,
    pub ip: IpConfig,
    pub providers: Vec<ProviderConfig>,
    pub secrets: HashMap<String, String>,
}

#[derive(Debug, Clone)]
pub struct AgentConfig {
    pub allowed_ids: Vec<String>,
    pub authorize_timeout_secs: u64,
}

#[derive(Debug, Clone)]
pub struct ServiceConfig {
    pub allowed_desktop_ids: Vec<String>,
    pub allow_all_desktop_ids: bool,
    pub allowed_uids: Vec<u32>,
    pub default_accuracy: f64,
    pub max_stale_secs: u64,
    pub refetch_interval_secs: u64,
}

#[derive(Debug, Clone)]
pub struct IpConfig {
    pub source: IpSource,
    pub egress_ip_family: Family,
    pub geolocation_family: Family,
    pub allow_private: bool,
    pub ignored_interfaces: Vec<String>,
    pub egress: EgressConfig,
}

#[derive(Debug, Clone)]
pub struct EgressConfig {
    pub timeout_ms: u64,
    pub cache_ttl_secs: u64,
    pub endpoints_v4: Vec<String>,
    pub endpoints_v6: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilterSource {
    Inline(String),
    File(PathBuf),
}

#[derive(Debug, Clone)]
pub enum ParserConfig {
    Ichnaea,
    Gmaps,
    Jq { filter: FilterSource },
}

impl ParserConfig {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Ichnaea => "ichnaea",
            Self::Gmaps => "gmaps",
            Self::Jq { .. } => "jq",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ProviderConfig {
    pub name: String,
    pub url: String,
    pub method: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
    pub egress_ip_family: Family,
    pub geolocation_family: Family,
    pub source: IpSource,
    pub timeout: Duration,
    pub max_body_bytes: usize,
    pub max_redirects: usize,
    pub cache_ttl_secs: u64,
    pub negative_cache_ttl_secs: u64,
    pub priority: i64,
    pub parser: ParserConfig,
}

impl Config {
    pub fn from_path(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| Error::Config(format!("read config {}: {e}", path.display())))?;
        Self::from_toml_str(&text)
    }

    pub fn from_toml_str(text: &str) -> Result<Self> {
        let mut value: toml::Value =
            toml::from_str(text).map_err(|e| Error::Config(format!("parse config: {e}")))?;
        expand_provider_presets(&mut value)?;
        let raw: RawConfig = value
            .try_into()
            .map_err(|e| Error::Config(format!("parse config: {e}")))?;
        raw.compile()
    }

    pub fn min_cache_ttl_secs(&self) -> u64 {
        self.providers
            .iter()
            .map(|p| p.cache_ttl_secs)
            .min()
            .unwrap_or(DEFAULT_REFRESH_SECS)
    }
}

const BUNDLED_PRESETS: &[(&str, &str)] = &[
    ("ipinfo", include_str!("../etc/ipclue/presets/ipinfo.toml")),
    (
        "beacondb",
        include_str!("../etc/ipclue/presets/beacondb.toml"),
    ),
    (
        "positon",
        include_str!("../etc/ipclue/presets/positon.toml"),
    ),
    (
        "reallyfreegeoip",
        include_str!("../etc/ipclue/presets/reallyfreegeoip.toml"),
    ),
    ("gmaps", include_str!("../etc/ipclue/presets/gmaps.toml")),
    (
        "ip-api-com",
        include_str!("../etc/ipclue/presets/ip-api-com.toml"),
    ),
];

fn bundled_preset(name: &str) -> Result<toml::Value> {
    let Some((_, text)) = BUNDLED_PRESETS.iter().find(|(preset, _)| *preset == name) else {
        let available = BUNDLED_PRESETS
            .iter()
            .map(|(preset, _)| *preset)
            .collect::<Vec<_>>()
            .join(", ");
        return Err(Error::Config(format!(
            "unknown provider preset {name:?}; available: {available}"
        )));
    };
    let value: toml::Value = toml::from_str(text)
        .map_err(|e| Error::Config(format!("bundled provider preset {name:?} is invalid: {e}")))?;
    if !value.is_table() {
        return Err(Error::Config(format!(
            "bundled provider preset {name:?} must be a table"
        )));
    }
    Ok(value)
}

fn expand_provider_presets(value: &mut toml::Value) -> Result<()> {
    let Some(root) = value.as_table_mut() else {
        return Ok(());
    };
    let Some(providers) = root
        .get_mut("providers")
        .and_then(toml::Value::as_array_mut)
    else {
        return Ok(());
    };
    for (index, provider) in providers.iter_mut().enumerate() {
        let Some(table) = provider.as_table_mut() else {
            continue;
        };
        let Some(preset_value) = table.remove("preset") else {
            continue;
        };
        let Some(preset_name) = preset_value.as_str() else {
            return Err(Error::Config(format!(
                "provider #{index}: preset must be a string"
            )));
        };
        let toml::Value::Table(mut merged) = bundled_preset(preset_name)? else {
            unreachable!("bundled_preset checks table");
        };
        if table.contains_key("cache_ttl") || table.contains_key("cache_ttl_secs") {
            merged.remove("cache_ttl");
            merged.remove("cache_ttl_secs");
        }
        for (key, value) in std::mem::take(table) {
            merged.insert(key, value);
        }
        *provider = toml::Value::Table(merged);
    }
    Ok(())
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    #[serde(default)]
    service: RawService,
    #[serde(default)]
    agent: RawAgent,
    #[serde(default)]
    ip: RawIp,
    #[serde(default)]
    secrets: HashMap<String, String>,
    #[serde(default)]
    providers: Vec<RawProvider>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct RawService {
    allowed_desktop_ids: Vec<String>,
    allow_all_desktop_ids: bool,
    allowed_uids: Vec<u32>,
    default_accuracy: f64,
    max_stale_secs: u64,
    refetch_interval_secs: u64,
}

impl Default for RawService {
    fn default() -> Self {
        Self {
            allowed_desktop_ids: Vec::new(),
            allow_all_desktop_ids: false,
            allowed_uids: Vec::new(),
            default_accuracy: DEFAULT_ACCURACY,
            max_stale_secs: DEFAULT_MAX_STALE_SECS,
            refetch_interval_secs: DEFAULT_REFRESH_SECS,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct RawAgent {
    allowed_ids: Vec<String>,
    authorize_timeout_secs: u64,
}

impl Default for RawAgent {
    fn default() -> Self {
        Self {
            allowed_ids: Vec::new(),
            authorize_timeout_secs: DEFAULT_AGENT_AUTHORIZE_TIMEOUT_SECS,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct RawIp {
    source: IpSource,
    egress_ip_family: Family,
    geolocation_family: Family,
    allow_private: bool,
    ignored_interfaces: Vec<String>,
    egress: RawEgress,
}

impl Default for RawIp {
    fn default() -> Self {
        Self {
            source: IpSource::Egress,
            egress_ip_family: Family::Auto,
            geolocation_family: Family::Auto,
            allow_private: false,
            ignored_interfaces: vec![
                "lo".to_string(),
                "tailscale*".to_string(),
                "tun*".to_string(),
                "docker*".to_string(),
                "veth*".to_string(),
            ],
            egress: RawEgress::default(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct RawEgress {
    timeout_ms: u64,
    #[serde(alias = "cache_ttl")]
    cache_ttl_secs: u64,
    endpoints_v4: Vec<String>,
    endpoints_v6: Vec<String>,
}

impl Default for RawEgress {
    fn default() -> Self {
        Self {
            timeout_ms: DEFAULT_EGRESS_TIMEOUT_MS,
            cache_ttl_secs: DEFAULT_EGRESS_CACHE_TTL_SECS,
            endpoints_v4: vec!["https://api.ipify.org".to_string()],
            endpoints_v6: vec!["https://api6.ipify.org".to_string()],
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawProvider {
    name: String,
    #[serde(default)]
    profile: Option<String>,
    #[serde(default)]
    parser: Option<String>,
    url: String,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    headers: HashMap<String, String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    egress_ip_family: Option<Family>,
    #[serde(default)]
    geolocation_family: Option<Family>,
    #[serde(default)]
    source: Option<IpSource>,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    max_body_bytes: Option<usize>,
    #[serde(default)]
    max_redirects: Option<usize>,
    #[serde(default, alias = "cache_ttl")]
    cache_ttl_secs: Option<u64>,
    #[serde(default)]
    negative_cache_ttl_secs: Option<u64>,
    #[serde(default)]
    priority: Option<i64>,
    #[serde(default)]
    filter: Option<String>,
    #[serde(default)]
    filter_file: Option<PathBuf>,
}

impl RawConfig {
    fn compile(self) -> Result<Config> {
        let secret_names: HashSet<String> = self.secrets.keys().cloned().collect();
        for (name, value) in &self.secrets {
            if !name
                .chars()
                .next()
                .map(|c| c.is_ascii_alphabetic() || c == '_')
                .unwrap_or(false)
                || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                || name == "ip"
                || name == "family"
                || name == "egress_ip_family"
                || name == "geolocation_family"
            {
                return Err(Error::Config(format!(
                    "invalid secret name {name:?}: must match [A-Za-z_][A-Za-z0-9_]* and not be ip/family/egress_ip_family/geolocation_family"
                )));
            }
            if value.is_empty() {
                return Err(Error::Config(format!("secret {name:?} must not be empty")));
            }
            if value.chars().any(|c| matches!(c, '\r' | '\n' | '\0')) {
                return Err(Error::Config(format!(
                    "secret {name:?} contains forbidden control characters"
                )));
            }
        }

        if !self.service.default_accuracy.is_finite() || self.service.default_accuracy < 0.0 {
            return Err(Error::Config(
                "service.default_accuracy must be a finite non-negative number".to_string(),
            ));
        }
        if self.ip.egress.timeout_ms == 0 {
            return Err(Error::Config(
                "ip.egress.timeout_ms must be greater than 0".to_string(),
            ));
        }
        if self.agent.authorize_timeout_secs == 0 {
            return Err(Error::Config(
                "agent.authorize_timeout_secs must be greater than 0".to_string(),
            ));
        }
        if self.agent.allowed_ids.iter().any(|id| id.trim().is_empty()) {
            return Err(Error::Config(
                "agent.allowed_ids entries must not be empty".to_string(),
            ));
        }
        if !self.service.allow_all_desktop_ids
            && self.service.allowed_desktop_ids.is_empty()
            && self.agent.allowed_ids.is_empty()
        {
            return Err(Error::Config(
                "service.allowed_desktop_ids is empty, agent.allowed_ids is empty and allow_all_desktop_ids is false; no client can start"
                    .to_string(),
            ));
        }

        if self.providers.is_empty() {
            return Err(Error::Config(
                "at least one [[providers]] entry is required".to_string(),
            ));
        }

        let mut seen_names = HashSet::new();
        let mut providers = Vec::with_capacity(self.providers.len());
        for raw in self.providers {
            let provider = raw.compile(&secret_names, &self.ip)?;
            if !seen_names.insert(provider.name.clone()) {
                return Err(Error::Config(format!(
                    "duplicate provider name {:?}",
                    provider.name
                )));
            }
            providers.push(provider);
        }
        providers.sort_by_key(|p| p.priority);

        Ok(Config {
            service: ServiceConfig {
                allowed_desktop_ids: self.service.allowed_desktop_ids,
                allow_all_desktop_ids: self.service.allow_all_desktop_ids,
                allowed_uids: self.service.allowed_uids,
                default_accuracy: self.service.default_accuracy,
                max_stale_secs: self.service.max_stale_secs,
                refetch_interval_secs: self.service.refetch_interval_secs,
            },
            agent: AgentConfig {
                allowed_ids: self.agent.allowed_ids,
                authorize_timeout_secs: self.agent.authorize_timeout_secs,
            },
            ip: IpConfig {
                source: self.ip.source,
                egress_ip_family: self.ip.egress_ip_family,
                geolocation_family: self.ip.geolocation_family,
                allow_private: self.ip.allow_private,
                ignored_interfaces: self.ip.ignored_interfaces,
                egress: EgressConfig {
                    timeout_ms: self.ip.egress.timeout_ms,
                    cache_ttl_secs: self.ip.egress.cache_ttl_secs,
                    endpoints_v4: self.ip.egress.endpoints_v4,
                    endpoints_v6: self.ip.egress.endpoints_v6,
                },
            },
            providers,
            secrets: self.secrets,
        })
    }
}

impl RawProvider {
    fn compile(self, secret_names: &HashSet<String>, global_ip: &RawIp) -> Result<ProviderConfig> {
        let name = self.name.trim().to_string();
        if name.is_empty() {
            return Err(Error::Config("provider name must not be empty".to_string()));
        }

        let profile = self.profile.as_deref().map(parse_profile).transpose()?;
        let explicit_parser = self.parser.as_deref().map(parse_parser).transpose()?;

        let profile_parser = profile.map(|p| match p {
            Profile::Ichnaea => ParserKind::Ichnaea,
            Profile::Gmaps => ParserKind::Gmaps,
        });
        let parser_kind = match (profile_parser, explicit_parser) {
            (Some(profile), Some(explicit)) if profile != explicit => {
                return Err(Error::Config(format!(
                    "provider {name:?}: profile {} conflicts with parser {}",
                    profile.as_str(),
                    explicit.as_str()
                )));
            }
            (_, Some(explicit)) => explicit,
            (Some(profile), None) => profile,
            (None, None) => {
                return Err(Error::Config(format!(
                    "provider {name:?}: one of profile or parser is required"
                )));
            }
        };

        if parser_kind != ParserKind::Jq {
            reject_jq_only_fields(&name, &self)?;
        }

        let mut method = self
            .method
            .unwrap_or_else(|| match profile {
                Some(_) => "POST".to_string(),
                None => "GET".to_string(),
            })
            .to_ascii_uppercase();
        if method != "GET" && method != "POST" {
            return Err(Error::Config(format!(
                "provider {name:?}: method must be GET or POST, got {method:?}"
            )));
        }
        method.shrink_to_fit();

        let mut headers = self.headers;
        if profile.is_some()
            && !headers
                .keys()
                .any(|k| k.eq_ignore_ascii_case("content-type"))
        {
            headers.insert("Content-Type".to_string(), "application/json".to_string());
        }
        let body = match profile {
            Some(_) if self.body.is_none() => Some("{\"considerIp\":true}".to_string()),
            _ => self.body,
        };

        let parser = match parser_kind {
            ParserKind::Ichnaea => ParserConfig::Ichnaea,
            ParserKind::Gmaps => ParserConfig::Gmaps,
            ParserKind::Jq => {
                let filter = match (self.filter, self.filter_file) {
                    (Some(_), Some(_)) => {
                        return Err(Error::Config(format!(
                            "provider {name:?}: filter and filter_file are mutually exclusive"
                        )));
                    }
                    (Some(inline), None) => FilterSource::Inline(inline),
                    (None, Some(path)) => {
                        validate_filter_file(&name, &path)?;
                        FilterSource::File(path)
                    }
                    (None, None) => {
                        return Err(Error::Config(format!(
                            "provider {name:?}: parser \"jq\" requires filter or filter_file"
                        )));
                    }
                };
                ParserConfig::Jq { filter }
            }
        };

        let source = self.source.unwrap_or(global_ip.source);

        let url = self.url.trim().to_string();
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err(Error::Config(format!(
                "provider {name:?}: url must start with http:// or https://"
            )));
        }
        validate_template(&url, secret_names)
            .map_err(|e| Error::Config(format!("provider {name:?} url: {e}")))?;
        if source == IpSource::Connection && uses_ip_variable(&url, secret_names)? {
            return Err(Error::Config(format!(
                "provider {name:?}: source = connection cannot use {{ip}} in url"
            )));
        }
        if let Some(body) = &body {
            validate_template(body, secret_names)
                .map_err(|e| Error::Config(format!("provider {name:?} body: {e}")))?;
            if source == IpSource::Connection && uses_ip_variable(body, secret_names)? {
                return Err(Error::Config(format!(
                    "provider {name:?}: source = connection cannot use {{ip}} in body"
                )));
            }
        }
        for (key, value) in &headers {
            if key.trim().is_empty() {
                return Err(Error::Config(format!(
                    "provider {name:?}: header name must not be empty"
                )));
            }
            if reqwest::header::HeaderName::from_bytes(key.as_bytes()).is_err() {
                return Err(Error::Config(format!(
                    "provider {name:?}: invalid header name {key:?}"
                )));
            }
            validate_template(value, secret_names)
                .map_err(|e| Error::Config(format!("provider {name:?} header {key:?}: {e}")))?;
            if source == IpSource::Connection && uses_ip_variable(value, secret_names)? {
                return Err(Error::Config(format!(
                    "provider {name:?}: source = connection cannot use {{ip}} in headers"
                )));
            }
        }
        let mut header_vec: Vec<(String, String)> = headers.into_iter().collect();
        header_vec.sort_by(|a, b| a.0.cmp(&b.0));

        let timeout_ms = self.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS);
        if timeout_ms == 0 {
            return Err(Error::Config(format!(
                "provider {name:?}: timeout_ms must be greater than 0"
            )));
        }
        let max_body_bytes = self.max_body_bytes.unwrap_or(DEFAULT_MAX_BODY_BYTES);
        if max_body_bytes == 0 {
            return Err(Error::Config(format!(
                "provider {name:?}: max_body_bytes must be greater than 0"
            )));
        }
        let cache_ttl_secs = self.cache_ttl_secs.unwrap_or(DEFAULT_CACHE_TTL_SECS);
        let negative_cache_ttl_secs = self
            .negative_cache_ttl_secs
            .unwrap_or(DEFAULT_NEGATIVE_CACHE_TTL_SECS);

        Ok(ProviderConfig {
            name,
            url,
            method,
            headers: header_vec,
            body,
            egress_ip_family: self.egress_ip_family.unwrap_or(global_ip.egress_ip_family),
            geolocation_family: self
                .geolocation_family
                .unwrap_or(global_ip.geolocation_family),
            source,
            timeout: Duration::from_millis(timeout_ms),
            max_body_bytes,
            max_redirects: self.max_redirects.unwrap_or(DEFAULT_MAX_REDIRECTS),
            cache_ttl_secs,
            negative_cache_ttl_secs,
            priority: self.priority.unwrap_or(0),
            parser,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParserKind {
    Ichnaea,
    Gmaps,
    Jq,
}

impl ParserKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Ichnaea => "ichnaea",
            Self::Gmaps => "gmaps",
            Self::Jq => "jq",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Profile {
    Ichnaea,
    Gmaps,
}

fn parse_profile(value: &str) -> Result<Profile> {
    match value {
        "ichnaea" => Ok(Profile::Ichnaea),
        "gmaps" => Ok(Profile::Gmaps),
        other => Err(Error::Config(format!("invalid profile {other:?}"))),
    }
}

fn parse_parser(value: &str) -> Result<ParserKind> {
    match value {
        "ichnaea" => Ok(ParserKind::Ichnaea),
        "gmaps" => Ok(ParserKind::Gmaps),
        "jq" => Ok(ParserKind::Jq),
        other => Err(Error::Config(format!("invalid parser {other:?}"))),
    }
}

fn reject_jq_only_fields(name: &str, raw: &RawProvider) -> Result<()> {
    if raw.filter.is_some() || raw.filter_file.is_some() {
        return Err(Error::Config(format!(
            "provider {name:?}: filter/filter_file is only valid with parser = \"jq\""
        )));
    }
    Ok(())
}

fn validate_filter_file(name: &str, path: &Path) -> Result<()> {
    if !path.is_absolute() {
        return Err(Error::Config(format!(
            "provider {name:?}: filter_file {} must be an absolute path",
            path.display()
        )));
    }
    let metadata = std::fs::metadata(path).map_err(|e| {
        Error::Config(format!(
            "provider {name:?}: cannot read filter_file {}: {e}",
            path.display()
        ))
    })?;
    if !metadata.is_file() {
        return Err(Error::Config(format!(
            "provider {name:?}: filter_file {} is not a regular file",
            path.display()
        )));
    }
    if !filter_file_permissions_ok(metadata.uid(), metadata.mode()) {
        return Err(Error::Config(format!(
            "provider {name:?}: filter_file {} must be owned by root, not group/other writable, and world-readable (0644)",
            path.display()
        )));
    }
    Ok(())
}

fn filter_file_permissions_ok(uid: u32, mode: u32) -> bool {
    uid == 0 && mode & 0o022 == 0 && mode & 0o004 != 0
}

fn uses_ip_variable(input: &str, secret_names: &HashSet<String>) -> Result<bool> {
    // Template validation happens before this call; scan rendered variable
    // names without executing anything.
    let vars = crate::template::template_variables(input, secret_names)?;
    Ok(vars.contains("ip"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID: &str = r#"
        [service]
        allowed_desktop_ids = ["dms"]
        refetch_interval_secs = 300

        [ip]
        source = "egress"
        egress_ip_family = "ipv6"
        geolocation_family = "ipv4"
        ignored_interfaces = ["lo", "tun*"]

        [secrets]
        gmaps = "key value"

        [[providers]]
        name = "a"
        url = "https://example.test/{ip}/json"
        parser = "jq"
        filter = '{lat: .lat, lng: .lng}'
        timeout_ms = 1000
        cache_ttl = 42

        [[providers]]
        name = "b"
        profile = "gmaps"
        url = "https://example.test/geo?key={gmaps}"

        [[providers]]
        name = "c"
        profile = "ichnaea"
        url = "https://example.test/v1/geolocate"
        priority = -1
    "#;

    #[test]
    fn parses_valid_config_and_sorts_priority() {
        let cfg = Config::from_toml_str(VALID).unwrap();
        assert_eq!(cfg.service.allowed_desktop_ids, vec!["dms"]);
        assert_eq!(cfg.service.refetch_interval_secs, 300);
        assert_eq!(cfg.ip.source, IpSource::Egress);
        assert_eq!(cfg.ip.egress_ip_family, Family::Ipv6);
        assert_eq!(cfg.ip.geolocation_family, Family::Ipv4);
        assert_eq!(cfg.providers.len(), 3);
        assert_eq!(cfg.providers[0].name, "c");
        assert_eq!(cfg.providers[1].name, "a");
        assert_eq!(cfg.providers[1].cache_ttl_secs, 42);
        assert_eq!(cfg.providers[2].name, "b");
        assert_eq!(cfg.providers[2].method, "POST");
        assert_eq!(
            cfg.providers[2].body.as_deref(),
            Some("{\"considerIp\":true}")
        );
        assert!(
            cfg.providers[2]
                .headers
                .iter()
                .any(|(k, v)| k == "Content-Type" && v == "application/json")
        );
        assert_eq!(cfg.providers[0].parser.name(), "ichnaea");
        assert_eq!(cfg.providers[2].parser.name(), "gmaps");
    }

    #[test]
    fn rejects_unknown_fields() {
        let toml = VALID.replace(
            "refetch_interval_secs = 300",
            "refetch_interval_secs = 300\n        bogus = 1",
        );
        let err = Config::from_toml_str(&toml).unwrap_err();
        assert_eq!(err.kind(), "CONFIG_INVALID");
    }

    #[test]
    fn rejects_unknown_template_variable_and_profile_conflict() {
        let bad_var = VALID.replace("{ip}", "{nope}");
        assert!(Config::from_toml_str(&bad_var).is_err());

        let conflict = r#"
            [service]
            allow_all_desktop_ids = true
            [[providers]]
            name = "x"
            url = "https://example.test/"
            profile = "gmaps"
            parser = "jq"
            filter = '.'
        "#;
        let err = Config::from_toml_str(conflict).unwrap_err();
        assert!(err.to_string().contains("conflicts"));
    }

    #[test]
    fn rejects_connection_source_with_ip_var_and_missing_filter() {
        let bad_conn = r#"
            [service]
            allow_all_desktop_ids = true
            [ip]
            source = "connection"
            [[providers]]
            name = "x"
            url = "https://example.test/{ip}"
            parser = "jq"
            filter = '.'
        "#;
        assert!(Config::from_toml_str(bad_conn).is_err());

        let no_filter = r#"
            [service]
            allow_all_desktop_ids = true
            [[providers]]
            name = "x"
            url = "https://example.test/"
            parser = "jq"
        "#;
        assert!(Config::from_toml_str(no_filter).is_err());
    }

    #[test]
    fn rejects_invalid_secrets_accuracy_and_egress_timeout() {
        let base = r#"
            [service]
            allow_all_desktop_ids = true
            [[providers]]
            name = "x"
            url = "https://example.test/"
            profile = "gmaps"
        "#;
        let with = |extra: &str| format!("{extra}\n{base}");

        let empty_secret = with(
            r#"[secrets]
gmaps = """#,
        );
        let err = Config::from_toml_str(&empty_secret).unwrap_err();
        assert!(err.to_string().contains("must not be empty"), "{err}");

        let newline_secret = with("[secrets]\ngmaps = \"a\\nb\"");
        let err = Config::from_toml_str(&newline_secret).unwrap_err();
        assert!(
            err.to_string().contains("forbidden control characters"),
            "{err}"
        );

        for reserved in ["ip", "family", "egress_ip_family", "geolocation_family"] {
            let bad_name = with(&format!("[secrets]\n{reserved} = \"value\""));
            let err = Config::from_toml_str(&bad_name).unwrap_err();
            assert!(
                err.to_string().contains("invalid secret name"),
                "reserved {reserved}: {err}"
            );
        }

        let negative_accuracy = format!(
            "{}\n{}",
            base.replace(
                "allow_all_desktop_ids = true",
                "allow_all_desktop_ids = true\ndefault_accuracy = -1"
            ),
            ""
        );
        let err = Config::from_toml_str(&negative_accuracy).unwrap_err();
        assert!(err.to_string().contains("default_accuracy"), "{err}");

        let inf_accuracy = base.replace(
            "allow_all_desktop_ids = true",
            "allow_all_desktop_ids = true\ndefault_accuracy = inf",
        );
        let err = Config::from_toml_str(&inf_accuracy).unwrap_err();
        assert!(err.to_string().contains("default_accuracy"), "{err}");

        let zero_egress = format!("{base}\n[ip.egress]\ntimeout_ms = 0");
        let err = Config::from_toml_str(&zero_egress).unwrap_err();
        assert!(err.to_string().contains("timeout_ms"), "{err}");
    }

    #[test]
    fn validates_filter_file_contract() {
        assert!(filter_file_permissions_ok(0, 0o644));
        assert!(!filter_file_permissions_ok(1000, 0o644));
        assert!(!filter_file_permissions_ok(0, 0o640));
        assert!(!filter_file_permissions_ok(0, 0o664));

        let toml = r#"
            [service]
            allow_all_desktop_ids = true
            [[providers]]
            name = "x"
            url = "https://example.test/"
            parser = "jq"
            filter_file = "relative.jq"
        "#;
        let err = Config::from_toml_str(toml).unwrap_err();
        assert!(err.to_string().contains("absolute path"), "{err}");
    }

    #[test]
    fn parses_agent_config_and_defaults() {
        let cfg = Config::from_toml_str(VALID).unwrap();
        assert!(cfg.agent.allowed_ids.is_empty());
        assert_eq!(cfg.agent.authorize_timeout_secs, 60);

        let toml = r#"
            [service]
            allowed_desktop_ids = []
            [agent]
            allowed_ids = ["geoclue-demo-agent"]
            authorize_timeout_secs = 60
            [[providers]]
            name = "x"
            url = "https://example.test/"
            profile = "gmaps"
        "#;
        let cfg = Config::from_toml_str(toml).unwrap();
        assert_eq!(cfg.agent.allowed_ids, vec!["geoclue-demo-agent"]);
        assert_eq!(cfg.agent.authorize_timeout_secs, 60);
        assert!(cfg.service.allowed_desktop_ids.is_empty());
    }

    #[test]
    fn rejects_invalid_agent_config() {
        let base = r#"
            [service]
            allowed_desktop_ids = ["dms"]
            [[providers]]
            name = "x"
            url = "https://example.test/"
            profile = "gmaps"
        "#;

        let zero_timeout = format!("{base}\n[agent]\nauthorize_timeout_secs = 0");
        let err = Config::from_toml_str(&zero_timeout).unwrap_err();
        assert_eq!(err.kind(), "CONFIG_INVALID");
        assert!(
            err.to_string().contains("agent.authorize_timeout_secs"),
            "{err}"
        );

        let empty_id = format!("{base}\n[agent]\nallowed_ids = [\"  \"]");
        let err = Config::from_toml_str(&empty_id).unwrap_err();
        assert!(err.to_string().contains("agent.allowed_ids"), "{err}");

        let no_start = r#"
            [service]
            allowed_desktop_ids = []
            [[providers]]
            name = "x"
            url = "https://example.test/"
            profile = "gmaps"
        "#;
        let err = Config::from_toml_str(no_start).unwrap_err();
        assert!(
            err.to_string().contains("service.allowed_desktop_ids"),
            "{err}"
        );
        assert!(err.to_string().contains("agent.allowed_ids"), "{err}");
    }

    #[test]
    fn loads_bundled_presets_and_allows_overrides() {
        let base = r#"
            [service]
            allow_all_desktop_ids = true

            [secrets]
            gmaps = "test-key"
            positon = "test-key"
        "#;
        let expected = [
            ("ipinfo", "jq"),
            ("beacondb", "ichnaea"),
            ("positon", "ichnaea"),
            ("reallyfreegeoip", "jq"),
            ("gmaps", "gmaps"),
            ("ip-api-com", "jq"),
        ];
        for (preset, parser) in expected {
            let toml = format!("{base}\n[[providers]]\npreset = {preset:?}\n");
            let cfg = Config::from_toml_str(&toml)
                .unwrap_or_else(|e| panic!("preset {preset} failed: {e}"));
            assert_eq!(cfg.providers.len(), 1, "preset {preset}");
            assert_eq!(cfg.providers[0].name, preset, "preset {preset}");
            assert_eq!(cfg.providers[0].parser.name(), parser, "preset {preset}");
        }

        let bundle_dir =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("etc/ipclue/presets");
        let mut files: Vec<String> = std::fs::read_dir(bundle_dir)
            .unwrap()
            .filter_map(|entry| {
                let entry = entry.unwrap();
                let path = entry.path();
                (path.extension().and_then(|ext| ext.to_str()) == Some("toml")).then(|| {
                    path.file_stem()
                        .and_then(|stem| stem.to_str())
                        .unwrap()
                        .to_string()
                })
            })
            .collect();
        files.sort();
        let mut expected_names: Vec<String> = expected
            .iter()
            .map(|(name, _)| (*name).to_string())
            .collect();
        expected_names.sort();
        assert_eq!(files, expected_names);

        let overridden = r#"
            [service]
            allow_all_desktop_ids = true
            [[providers]]
            preset = "ipinfo"
            name = "custom-ipinfo"
            geolocation_family = "auto"
            priority = 9
        "#;
        let cfg = Config::from_toml_str(overridden).unwrap();
        assert_eq!(cfg.providers[0].name, "custom-ipinfo");
        assert_eq!(cfg.providers[0].egress_ip_family, Family::Ipv6);
        assert_eq!(cfg.providers[0].geolocation_family, Family::Auto);
        assert_eq!(cfg.providers[0].priority, 9);

        let unknown = format!("{base}\n[[providers]]\npreset = \"nope\"\n");
        let err = Config::from_toml_str(&unknown).unwrap_err();
        assert_eq!(err.kind(), "CONFIG_INVALID");
        assert!(err.to_string().contains("unknown provider preset"), "{err}");
    }

    #[test]
    fn preset_cache_ttl_alias_overrides() {
        let base = r#"
            [service]
            allow_all_desktop_ids = true

            [secrets]
            gmaps = "test-key"
            positon = "test-key"
        "#;
        let preset = format!("{base}\n[[providers]]\npreset = \"ipinfo\"\n");
        let inherited = Config::from_toml_str(&preset).unwrap();
        assert_eq!(inherited.providers[0].cache_ttl_secs, 600);
        assert_eq!(inherited.providers[0].negative_cache_ttl_secs, 60);

        for key in ["cache_ttl", "cache_ttl_secs"] {
            for value in [17u64, 0] {
                let toml = format!("{preset}{key} = {value}\n");
                let cfg =
                    Config::from_toml_str(&toml).unwrap_or_else(|e| panic!("{key}={value}: {e}"));
                assert_eq!(cfg.providers[0].cache_ttl_secs, value, "{key}={value}");
                assert_eq!(
                    cfg.providers[0].negative_cache_ttl_secs, 60,
                    "{key}={value}"
                );
            }
        }

        let duplicate = format!("{preset}cache_ttl = 17\ncache_ttl_secs = 17\n");
        let err = Config::from_toml_str(&duplicate).unwrap_err();
        assert_eq!(err.kind(), "CONFIG_INVALID");
        assert!(
            err.to_string().contains("duplicate field"),
            "unexpected duplicate alias error: {err}"
        );

        let plain = format!(
            "{base}\n[[providers]]\nname = \"plain\"\nurl = \"https://example.test/\"\nparser = \"jq\"\nfilter = \".\"\ncache_ttl = 23\n"
        );
        let cfg = Config::from_toml_str(&plain).unwrap();
        assert_eq!(cfg.providers[0].cache_ttl_secs, 23);

        let plain_duplicate = format!(
            "{base}\n[[providers]]\nname = \"plain\"\nurl = \"https://example.test/\"\nparser = \"jq\"\nfilter = \".\"\ncache_ttl = 23\ncache_ttl_secs = 23\n"
        );
        let err = Config::from_toml_str(&plain_duplicate).unwrap_err();
        assert_eq!(err.kind(), "CONFIG_INVALID");
        assert!(
            err.to_string().contains("duplicate field"),
            "unexpected duplicate alias error: {err}"
        );
    }

    #[test]
    fn rejects_unknown_provider_field() {
        let toml = r#"
            [service]
            allow_all_desktop_ids = true
            [[providers]]
            name = "x"
            url = "https://example.test/"
            parser = "jq"
            unknown_field = "value"
            filter = '.'
        "#;
        let err = Config::from_toml_str(toml).unwrap_err();
        assert_eq!(err.kind(), "CONFIG_INVALID");
        assert!(err.to_string().contains("unknown_field"));
    }

    #[test]
    fn rejects_invalid_family_missing_secret_and_conflicting_filter() {
        let bad_egress_family = r#"
            [service]
            allow_all_desktop_ids = true
            [ip]
            egress_ip_family = "ipv5"
            [[providers]]
            name = "x"
            url = "https://example.test/"
            profile = "gmaps"
        "#;
        let err = Config::from_toml_str(bad_egress_family).unwrap_err();
        assert_eq!(err.kind(), "CONFIG_INVALID");

        let bad_provider_family = r#"
            [service]
            allow_all_desktop_ids = true
            [ip]
            source = "connection"
            [[providers]]
            name = "x"
            url = "https://example.test/"
            profile = "ichnaea"
            geolocation_family = "ipv5"
        "#;
        let err = Config::from_toml_str(bad_provider_family).unwrap_err();
        assert_eq!(err.kind(), "CONFIG_INVALID");

        let missing_secret = r#"
            [service]
            allow_all_desktop_ids = true
            [ip]
            source = "connection"
            [[providers]]
            name = "x"
            url = "https://example.test/{missing}"
            profile = "ichnaea"
        "#;
        let err = Config::from_toml_str(missing_secret).unwrap_err();
        assert_eq!(err.kind(), "CONFIG_INVALID");
        assert!(
            err.to_string().contains("unknown template variable"),
            "{err}"
        );

        let conflicting_filter = r#"
            [service]
            allow_all_desktop_ids = true
            [[providers]]
            name = "x"
            url = "https://example.test/"
            parser = "jq"
            filter = "."
            filter_file = "/etc/ipclue/x.jq"
        "#;
        let err = Config::from_toml_str(conflicting_filter).unwrap_err();
        assert_eq!(err.kind(), "CONFIG_INVALID");
        assert!(err.to_string().contains("mutually exclusive"), "{err}");
    }

    #[test]
    fn egress_policy_defaults_are_finalized() {
        let toml = r#"
            [service]
            allow_all_desktop_ids = true
            [[providers]]
            name = "c"
            url = "https://example.test/"
            profile = "ichnaea"
        "#;
        let cfg = Config::from_toml_str(toml).unwrap();
        assert_eq!(cfg.ip.egress.timeout_ms, 5_000);
        assert_eq!(cfg.ip.egress.cache_ttl_secs, 3_600);
        assert_eq!(cfg.ip.egress.endpoints_v4, vec!["https://api.ipify.org"]);
        assert_eq!(cfg.ip.egress.endpoints_v6, vec!["https://api6.ipify.org"]);
        assert!(!cfg.ip.allow_private);
    }

    #[test]
    fn defaults_to_egress_and_rejects_local_source() {
        let explicit_connection = r#"
            [service]
            allow_all_desktop_ids = true
            [[providers]]
            name = "x"
            url = "https://example.test/"
            profile = "gmaps"
            source = "connection"
        "#;
        let cfg = Config::from_toml_str(explicit_connection).unwrap();
        assert_eq!(cfg.ip.source, IpSource::Egress);
        assert_eq!(cfg.providers[0].source, IpSource::Connection);

        let inherited = r#"
            [service]
            allow_all_desktop_ids = true
            [[providers]]
            name = "x"
            url = "https://example.test/{ip}"
            profile = "gmaps"
        "#;
        let cfg = Config::from_toml_str(inherited).unwrap();
        assert_eq!(cfg.ip.source, IpSource::Egress);
        assert_eq!(cfg.providers[0].source, IpSource::Egress);

        let global_local = r#"
            [service]
            allow_all_desktop_ids = true
            [ip]
            source = "local"
            [[providers]]
            name = "x"
            url = "https://example.test/"
            profile = "gmaps"
        "#;
        let err = Config::from_toml_str(global_local).unwrap_err();
        assert_eq!(err.kind(), "CONFIG_INVALID");
        let text = err.to_string();
        assert!(
            text.contains("local") || text.contains("invalid ip source"),
            "{text}"
        );

        let provider_local = r#"
            [service]
            allow_all_desktop_ids = true
            [[providers]]
            name = "x"
            url = "https://example.test/"
            profile = "gmaps"
            source = "local"
        "#;
        let err = Config::from_toml_str(provider_local).unwrap_err();
        assert_eq!(err.kind(), "CONFIG_INVALID");
        let text = err.to_string();
        assert!(
            text.contains("local") || text.contains("invalid ip source"),
            "{text}"
        );
    }

    #[test]
    fn parses_split_families_and_rejects_old_fields() {
        let inherited = r#"
            [service]
            allow_all_desktop_ids = true
            [ip]
            egress_ip_family = "ipv6"
            geolocation_family = "ipv4"
            [[providers]]
            name = "inherited"
            url = "https://example.test/{ip}"
            profile = "gmaps"
        "#;
        let cfg = Config::from_toml_str(inherited).unwrap();
        assert_eq!(cfg.ip.egress_ip_family, Family::Ipv6);
        assert_eq!(cfg.ip.geolocation_family, Family::Ipv4);
        assert_eq!(cfg.providers[0].egress_ip_family, Family::Ipv6);
        assert_eq!(cfg.providers[0].geolocation_family, Family::Ipv4);

        let overridden = r#"
            [service]
            allow_all_desktop_ids = true
            [ip]
            egress_ip_family = "ipv6"
            geolocation_family = "ipv4"
            [[providers]]
            name = "overridden"
            url = "https://example.test/{ip}"
            profile = "gmaps"
            egress_ip_family = "ipv4"
            geolocation_family = "auto"
            [[providers]]
            name = "partial"
            url = "https://example.test/{ip}"
            profile = "gmaps"
            egress_ip_family = "ipv6"
        "#;
        let cfg = Config::from_toml_str(overridden).unwrap();
        let by_name = |name: &str| cfg.providers.iter().find(|p| p.name == name).unwrap();
        assert_eq!(by_name("overridden").egress_ip_family, Family::Ipv4);
        assert_eq!(by_name("overridden").geolocation_family, Family::Auto);
        assert_eq!(by_name("partial").egress_ip_family, Family::Ipv6);
        assert_eq!(by_name("partial").geolocation_family, Family::Ipv4);

        let old_global = r#"
            [service]
            allow_all_desktop_ids = true
            [ip]
            preferred_family = "ipv6"
            [[providers]]
            name = "x"
            url = "https://example.test/"
            profile = "gmaps"
        "#;
        let err = Config::from_toml_str(old_global).unwrap_err();
        assert_eq!(err.kind(), "CONFIG_INVALID");
        assert!(err.to_string().contains("preferred_family"), "{err}");

        let old_provider = r#"
            [service]
            allow_all_desktop_ids = true
            [[providers]]
            name = "x"
            url = "https://example.test/"
            profile = "gmaps"
            family = "ipv4"
        "#;
        let err = Config::from_toml_str(old_provider).unwrap_err();
        assert_eq!(err.kind(), "CONFIG_INVALID");
        assert!(err.to_string().contains("family"), "{err}");
    }

    #[test]
    fn profile_defaults_and_explicit_overrides() {
        let cfg = Config::from_toml_str(
            r#"
            [service]
            allow_all_desktop_ids = true
            [[providers]]
            name = "ichnaea-default"
            profile = "ichnaea"
            url = "https://example.test/ichnaea"
        "#,
        )
        .unwrap();
        let provider = &cfg.providers[0];
        assert_eq!(provider.method, "POST");
        assert_eq!(provider.body.as_deref(), Some("{\"considerIp\":true}"));
        assert!(
            provider
                .headers
                .iter()
                .any(|(k, v)| k == "Content-Type" && v == "application/json")
        );
        assert_eq!(provider.parser.name(), "ichnaea");

        let cfg = Config::from_toml_str(
            r#"
            [service]
            allow_all_desktop_ids = true
            [[providers]]
            name = "gmaps-override"
            profile = "gmaps"
            url = "https://example.test/gmaps"
            method = "GET"
            body = "{\"x\":1}"
            headers = { "Content-Type" = "text/plain" }
        "#,
        )
        .unwrap();
        let provider = &cfg.providers[0];
        assert_eq!(provider.method, "GET");
        assert_eq!(provider.body.as_deref(), Some("{\"x\":1}"));
        assert!(
            provider
                .headers
                .iter()
                .any(|(k, v)| k == "Content-Type" && v == "text/plain")
        );
        assert!(
            !provider
                .headers
                .iter()
                .any(|(_, v)| v == "application/json")
        );
        assert_eq!(provider.parser.name(), "gmaps");
    }
}
