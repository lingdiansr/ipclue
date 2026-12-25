use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use reqwest::Method;
use tokio::sync::OwnedMutexGuard;

use crate::config::{Config, ProviderConfig};
use crate::error::{Error, Result, truncate_utf8};
use crate::ip_source::{
    LocalAddress, list_local_addresses, parse_egress_ip, select_public_local_address,
    usable_address,
};
use crate::net::{build_client, check_url_family};
use crate::parser;
use crate::template::{render_template, render_template_json, template_variables};
use crate::types::{Family, IpSource, ParsedLocation};

#[derive(Clone)]
struct CacheEntry {
    location: ParsedLocation,
    expires_at: Instant,
}

#[derive(Clone)]
struct NegativeEntry {
    error: Error,
    expires_at: Instant,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FetchOutcome {
    pub location: ParsedLocation,
    pub fresh: bool,
}

pub struct ProviderEngine {
    config: Config,
    caches: Mutex<HashMap<String, CacheEntry>>,
    negative: Mutex<HashMap<String, NegativeEntry>>,
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    egress_cache: Mutex<HashMap<Family, (Instant, IpAddr)>>,
    last_good: Mutex<Option<(Instant, ParsedLocation)>>,
    clients: Mutex<HashMap<String, reqwest::Client>>,
}

fn redact_endpoint(endpoint: &str) -> String {
    match reqwest::Url::parse(endpoint) {
        Ok(mut url) => {
            let _ = url.set_username("");
            let _ = url.set_password(None);
            url.set_query(None);
            url.set_fragment(None);
            url.to_string()
        }
        Err(_) => "<invalid egress endpoint>".to_string(),
    }
}

impl ProviderEngine {
    pub fn new(config: Config) -> Self {
        Self {
            config,
            caches: Mutex::new(HashMap::new()),
            negative: Mutex::new(HashMap::new()),
            locks: Mutex::new(HashMap::new()),
            egress_cache: Mutex::new(HashMap::new()),
            last_good: Mutex::new(None),
            clients: Mutex::new(HashMap::new()),
        }
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn refresh_interval(&self, time_threshold_secs: u32) -> Duration {
        let secs = self
            .config
            .service
            .refetch_interval_secs
            .max(self.config.min_cache_ttl_secs())
            .max(time_threshold_secs as u64)
            .max(1);
        Duration::from_secs(secs)
    }

    pub fn retry_interval(&self) -> Duration {
        let secs = self
            .config
            .providers
            .iter()
            .map(|provider| provider.negative_cache_ttl_secs)
            .filter(|&ttl| ttl > 0)
            .min()
            .unwrap_or(self.config.service.refetch_interval_secs)
            .max(1);
        Duration::from_secs(secs)
    }

    pub async fn fetch(&self) -> Result<FetchOutcome> {
        let mut last_error = None;
        for provider in &self.config.providers {
            match self.fetch_provider(provider).await {
                Ok(location) => {
                    *self.last_good.lock().unwrap() = Some((Instant::now(), location.clone()));
                    return Ok(FetchOutcome {
                        location,
                        fresh: true,
                    });
                }
                Err(err) => {
                    eprintln!(
                        "ipclue: provider {} failed: {}",
                        provider.name,
                        sanitize_error(&err)
                    );
                    last_error = Some(err);
                }
            }
        }
        let max_stale_secs = self.config.service.max_stale_secs;
        if max_stale_secs > 0
            && let Some((at, location)) = self.last_good.lock().unwrap().clone()
            && at.elapsed() <= Duration::from_secs(max_stale_secs)
        {
            return Ok(FetchOutcome {
                location,
                fresh: false,
            });
        }
        Err(last_error.unwrap_or_else(|| Error::ProviderApi("no providers configured".to_string())))
    }

    async fn fetch_provider(&self, provider: &ProviderConfig) -> Result<ParsedLocation> {
        let secret_names: HashSet<String> = self.config.secrets.keys().cloned().collect();
        let uses_ip = provider_uses_ip(provider, &secret_names)?;
        let resolved_ip = if uses_ip {
            Some(self.fetch_egress_ip(provider).await?)
        } else {
            None
        };
        let key = format!(
            "{}|{}|{}|{}",
            provider.name,
            resolved_ip.as_deref().unwrap_or("-"),
            provider.egress_ip_family.as_str(),
            provider.geolocation_family.as_str()
        );

        if let Some(cached) = self.cache_get(&key) {
            return Ok(cached);
        }
        if let Some(err) = self.negative_get(&key) {
            return Err(err);
        }

        let lock = self.lock_for(&key);
        let _guard: OwnedMutexGuard<()> = lock.lock_owned().await;

        // Re-check after waiting for a concurrent refresh of the same key.
        if let Some(cached) = self.cache_get(&key) {
            return Ok(cached);
        }
        if let Some(err) = self.negative_get(&key) {
            return Err(err);
        }

        let result = self
            .fetch_ip_geolocation(provider, resolved_ip.as_deref())
            .await;
        match result {
            Ok(location) => {
                self.cache_put(&key, location.clone(), provider.cache_ttl_secs);
                self.negative_remove(&key);
                Ok(location)
            }
            Err(err) => {
                if provider.negative_cache_ttl_secs > 0 {
                    self.negative_put(&key, err.clone(), provider.negative_cache_ttl_secs);
                }
                Err(err)
            }
        }
    }

    async fn fetch_ip_geolocation(
        &self,
        provider: &ProviderConfig,
        resolved_ip: Option<&str>,
    ) -> Result<ParsedLocation> {
        let secret_names: HashSet<String> = self.config.secrets.keys().cloned().collect();
        let mut vars: HashMap<String, String> = HashMap::new();
        vars.insert(
            "egress_ip_family".to_string(),
            provider.egress_ip_family.as_str().to_string(),
        );
        vars.insert(
            "geolocation_family".to_string(),
            provider.geolocation_family.as_str().to_string(),
        );
        if let Some(ip) = resolved_ip {
            vars.insert("ip".to_string(), ip.to_string());
        }
        for (k, v) in &self.config.secrets {
            vars.insert(k.clone(), v.clone());
        }

        let url = render_template(&provider.url, &vars, &secret_names, true)?;
        check_url_family(&url, provider.geolocation_family)?;

        let method = Method::from_bytes(provider.method.as_bytes())
            .map_err(|e| Error::Http(format!("invalid method {}: {e}", provider.method)))?;
        let client = self.client_for(provider)?;
        let mut request = client.request(method, &url).timeout(provider.timeout);

        for (name, value_template) in &provider.headers {
            let value = render_template(value_template, &vars, &secret_names, false)?;
            request = request.header(name.as_str(), value);
        }
        if let Some(body_template) = &provider.body {
            let body = render_template_json(body_template, &vars, &secret_names)?;
            request = request.body(body);
        }

        let fetch = async {
            let response = request.send().await.map_err(Error::from)?;
            let status = response.status();
            let body = read_body_limited(response, provider.max_body_bytes).await?;
            if !status.is_success() {
                if let Some(detail) = parser::parse_provider_error(provider, &body) {
                    return Err(Error::ProviderApi(detail));
                }
                return Err(Error::Http(format!(
                    "{}: HTTP status {}",
                    provider.name,
                    status.as_u16()
                )));
            }
            parser::parse_response(provider, &body, self.config.service.default_accuracy).await
        };

        match tokio::time::timeout(provider.timeout, fetch).await {
            Ok(result) => result,
            Err(_) => Err(Error::Timeout(format!(
                "{}: HTTP request exceeded {} ms",
                provider.name,
                provider.timeout.as_millis()
            ))),
        }
    }

    async fn fetch_egress_ip(&self, provider: &ProviderConfig) -> Result<String> {
        let ip = match provider.source {
            IpSource::Connection => {
                return Err(Error::Config(format!(
                    "{}: connection source cannot resolve an explicit IP",
                    provider.name
                )));
            }
            IpSource::Egress => {
                self.fetch_egress_ip_for_family(provider.egress_ip_family)
                    .await?
            }
        };
        Ok(ip.to_string())
    }

    async fn fetch_egress_ip_for_family(&self, family: Family) -> Result<IpAddr> {
        let families: Vec<Family> = match family {
            Family::Ipv4 => vec![Family::Ipv4],
            Family::Ipv6 => vec![Family::Ipv6],
            Family::Auto => vec![Family::Ipv4, Family::Ipv6],
        };
        let mut last_error = None;
        for family in families {
            match self.fetch_egress_ip_family(family).await {
                Ok(ip) => return Ok(ip),
                Err(err) => last_error = Some(err),
            }
        }
        Err(last_error
            .unwrap_or_else(|| Error::IpSource("no egress endpoints configured".to_string())))
    }

    async fn fetch_egress_ip_family(&self, family: Family) -> Result<IpAddr> {
        let local_addresses = list_local_addresses().ok();
        self.fetch_egress_ip_family_with_local(family, local_addresses.as_deref())
            .await
    }

    async fn fetch_egress_ip_family_with_local(
        &self,
        family: Family,
        local_addresses: Option<&[LocalAddress]>,
    ) -> Result<IpAddr> {
        if let Some(addresses) = local_addresses
            && let Some(ip) =
                select_public_local_address(addresses, family, &self.config.ip.ignored_interfaces)
        {
            return Ok(ip);
        }
        if let Some((expires_at, ip)) = self.egress_cache.lock().unwrap().get(&family).copied()
            && Instant::now() < expires_at
        {
            return Ok(ip);
        }
        let key = format!("egress|{}", family.as_str());
        let lock = self.lock_for(&key);
        let _guard: OwnedMutexGuard<()> = lock.lock_owned().await;

        if let Some((expires_at, ip)) = self.egress_cache.lock().unwrap().get(&family).copied()
            && Instant::now() < expires_at
        {
            return Ok(ip);
        }

        let endpoints = match family {
            Family::Ipv4 => &self.config.ip.egress.endpoints_v4,
            Family::Ipv6 => &self.config.ip.egress.endpoints_v6,
            Family::Auto => unreachable!("auto is expanded before egress lookup"),
        };
        if endpoints.is_empty() {
            return Err(Error::IpSource(format!(
                "no egress endpoints configured for {}",
                family.as_str()
            )));
        }
        let timeout = Duration::from_millis(self.config.ip.egress.timeout_ms);
        let client = build_client(family, timeout, 2)?;
        let mut last_error = None;
        for endpoint in endpoints {
            if let Err(err) = check_url_family(endpoint, family) {
                last_error = Some(err);
                continue;
            }
            let shown = redact_endpoint(endpoint);
            let attempt = async {
                let response = client.get(endpoint).timeout(timeout).send().await?;
                if !response.status().is_success() {
                    return Err(Error::IpSource(format!(
                        "egress endpoint {shown} returned HTTP {}",
                        response.status().as_u16()
                    )));
                }
                let body = read_body_limited(response, 8192).await?;
                let text = String::from_utf8_lossy(&body);
                let ip = parse_egress_ip(&text).ok_or_else(|| {
                    Error::IpSource(format!("egress endpoint {shown} returned non-IP body"))
                })?;
                if !family.matches(&ip) {
                    return Err(Error::IpSource(format!(
                        "egress endpoint {shown} returned wrong address family"
                    )));
                }
                if !usable_address(&ip, self.config.ip.allow_private) {
                    return Err(Error::IpSource(format!(
                        "egress endpoint {shown} returned unusable address {ip}"
                    )));
                }
                Ok(ip)
            };
            match tokio::time::timeout(timeout, attempt).await {
                Ok(Ok(ip)) => {
                    let expires =
                        Instant::now() + Duration::from_secs(self.config.ip.egress.cache_ttl_secs);
                    self.egress_cache
                        .lock()
                        .unwrap()
                        .insert(family, (expires, ip));
                    return Ok(ip);
                }
                Ok(Err(err)) => last_error = Some(err),
                Err(_) => {
                    last_error = Some(Error::Timeout(format!(
                        "egress endpoint {shown} exceeded {} ms",
                        timeout.as_millis()
                    )));
                }
            }
        }
        Err(last_error.unwrap_or_else(|| {
            Error::IpSource(format!("no usable endpoint for {}", family.as_str()))
        }))
    }

    fn lock_for(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.locks.lock().unwrap();
        locks
            .entry(key.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    fn cache_get(&self, key: &str) -> Option<ParsedLocation> {
        let mut caches = self.caches.lock().unwrap();
        match caches.get(key) {
            Some(entry) if Instant::now() < entry.expires_at => Some(entry.location.clone()),
            Some(_) => {
                caches.remove(key);
                None
            }
            None => None,
        }
    }

    fn cache_put(&self, key: &str, location: ParsedLocation, ttl_secs: u64) {
        if ttl_secs == 0 {
            return;
        }
        self.caches.lock().unwrap().insert(
            key.to_string(),
            CacheEntry {
                location,
                expires_at: Instant::now() + Duration::from_secs(ttl_secs),
            },
        );
    }

    fn client_for(&self, provider: &ProviderConfig) -> Result<reqwest::Client> {
        let mut clients = self.clients.lock().unwrap();
        if let Some(client) = clients.get(&provider.name) {
            return Ok(client.clone());
        }
        let client = build_client(
            provider.geolocation_family,
            provider.timeout,
            provider.max_redirects,
        )?;
        clients.insert(provider.name.clone(), client.clone());
        Ok(client)
    }

    fn negative_get(&self, key: &str) -> Option<Error> {
        let mut negative = self.negative.lock().unwrap();
        match negative.get(key) {
            Some(entry) if Instant::now() < entry.expires_at => Some(entry.error.clone()),
            Some(_) => {
                negative.remove(key);
                None
            }
            None => None,
        }
    }

    fn negative_put(&self, key: &str, error: Error, ttl_secs: u64) {
        if ttl_secs == 0 {
            return;
        }
        self.negative.lock().unwrap().insert(
            key.to_string(),
            NegativeEntry {
                error,
                expires_at: Instant::now() + Duration::from_secs(ttl_secs),
            },
        );
    }

    fn negative_remove(&self, key: &str) {
        self.negative.lock().unwrap().remove(key);
    }
}

fn provider_uses_ip(provider: &ProviderConfig, secret_names: &HashSet<String>) -> Result<bool> {
    for text in std::iter::once(provider.url.as_str())
        .chain(provider.body.as_deref())
        .chain(provider.headers.iter().map(|(_, value)| value.as_str()))
    {
        if template_variables(text, secret_names)?.contains("ip") {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn sanitize_error(err: &Error) -> String {
    let message = err.to_string();
    if message.len() > 300 {
        format!("{}…", truncate_utf8(&message, 300))
    } else {
        message
    }
}

async fn read_body_limited(
    mut response: reqwest::Response,
    max_body_bytes: usize,
) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(Error::from)? {
        if body.len() + chunk.len() > max_body_bytes {
            return Err(Error::ResponseTooLarge(format!(
                "response body exceeds {max_body_bytes} bytes"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(interface: &str, ip: &str) -> LocalAddress {
        LocalAddress {
            interface: interface.to_string(),
            addr: ip.parse().unwrap(),
        }
    }

    fn engine_with_ignored(ignored_interfaces: &str) -> ProviderEngine {
        let config = Config::from_toml_str(&format!(
            r#"
            [service]
            allow_all_desktop_ids = true
            [ip]
            source = "egress"
            ignored_interfaces = {ignored_interfaces}
            [ip.egress]
            endpoints_v4 = []
            endpoints_v6 = []
            [[providers]]
            name = "x"
            url = "https://example.test/"
            profile = "gmaps"
            "#
        ))
        .unwrap();
        ProviderEngine::new(config)
    }

    #[tokio::test]
    async fn egress_uses_public_local_address_before_endpoints() {
        let addrs = vec![
            addr("wlan0", "192.168.31.114"),
            addr("eth1", "8.8.8.8"),
            addr("tun0", "2001:4860:4860::8888"),
        ];
        let engine = engine_with_ignored(r#"["lo", "tailscale*", "tun*"]"#);
        assert_eq!(
            engine
                .fetch_egress_ip_family_with_local(Family::Ipv4, Some(&addrs))
                .await
                .unwrap(),
            "8.8.8.8".parse::<IpAddr>().unwrap()
        );
        let err = engine
            .fetch_egress_ip_family_with_local(Family::Ipv6, Some(&addrs))
            .await
            .unwrap_err();
        assert_eq!(err.kind(), "IP_SOURCE_UNAVAILABLE");

        let engine = engine_with_ignored(r#"["lo", "tailscale*"]"#);
        assert_eq!(
            engine
                .fetch_egress_ip_family_with_local(Family::Ipv6, Some(&addrs))
                .await
                .unwrap(),
            "2001:4860:4860::8888".parse::<IpAddr>().unwrap()
        );
    }

    #[tokio::test]
    async fn egress_skips_private_and_ignored_local_addresses() {
        let addrs = vec![
            addr("wlan0", "192.168.31.114"),
            addr("lo", "127.0.0.1"),
            addr("tun0", "2001:4860:4860::8888"),
        ];
        let engine = engine_with_ignored(r#"["lo", "tailscale*", "tun*"]"#);
        let err = engine
            .fetch_egress_ip_family_with_local(Family::Ipv4, Some(&addrs))
            .await
            .unwrap_err();
        assert_eq!(err.kind(), "IP_SOURCE_UNAVAILABLE");
        let err = engine
            .fetch_egress_ip_family_with_local(Family::Ipv6, Some(&addrs))
            .await
            .unwrap_err();
        assert_eq!(err.kind(), "IP_SOURCE_UNAVAILABLE");
    }
}
