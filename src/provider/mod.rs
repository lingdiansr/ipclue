use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use reqwest::Method;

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

struct Flights<T> {
    table: Mutex<HashMap<String, Arc<tokio::sync::OnceCell<Result<T>>>>>,
}

struct FlightGuard<'a, T> {
    table: &'a Mutex<HashMap<String, Arc<tokio::sync::OnceCell<Result<T>>>>>,
    key: &'a str,
    cell: Option<Arc<tokio::sync::OnceCell<Result<T>>>>,
}

impl<T> Flights<T> {
    fn new() -> Self {
        Self {
            table: Mutex::new(HashMap::new()),
        }
    }
}

impl<'a, T> FlightGuard<'a, T> {
    fn cell(&self) -> &Arc<tokio::sync::OnceCell<Result<T>>> {
        self.cell.as_ref().expect("flight guard cell present")
    }
}

impl<T> Drop for FlightGuard<'_, T> {
    fn drop(&mut self) {
        let mut table = self.table.lock().unwrap();
        let Some(cell) = self.cell.take() else {
            return;
        };
        let same = table
            .get(self.key)
            .is_some_and(|entry| Arc::ptr_eq(entry, &cell));
        if same && Arc::strong_count(&cell) == 2 {
            table.remove(self.key);
        }
        drop(cell);
    }
}

impl<T: Clone> Flights<T> {
    async fn run<F, Fut>(&self, key: &str, init: F) -> Result<T>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let guard = {
            let mut table = self.table.lock().unwrap();
            let cell = table
                .entry(key.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::OnceCell::new()))
                .clone();
            FlightGuard {
                table: &self.table,
                key,
                cell: Some(cell),
            }
        };
        let result = guard.cell().get_or_init(init).await.clone();
        {
            let mut table = self.table.lock().unwrap();
            if table
                .get(key)
                .is_some_and(|entry| Arc::ptr_eq(entry, guard.cell()))
            {
                table.remove(key);
            }
        }
        result
    }
}

fn sweep_expired<T>(
    map: &mut HashMap<String, T>,
    next: &mut Instant,
    now: Instant,
    expiry: impl Fn(&T) -> Instant,
) {
    if now < *next {
        return;
    }
    map.retain(|_, entry| expiry(entry) > now);
    *next = now + Duration::from_secs(60);
}

#[derive(Debug, Clone, PartialEq)]
pub struct FetchOutcome {
    pub location: ParsedLocation,
    pub fresh: bool,
}

pub struct ProviderEngine {
    config: Config,
    caches: Mutex<(HashMap<String, CacheEntry>, Instant)>,
    negative: Mutex<(HashMap<String, NegativeEntry>, Instant)>,
    geo_flights: Flights<ParsedLocation>,
    egress_flights: Flights<IpAddr>,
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
            caches: Mutex::new((HashMap::new(), Instant::now())),
            negative: Mutex::new((HashMap::new(), Instant::now())),
            geo_flights: Flights::new(),
            egress_flights: Flights::new(),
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
        let now = Instant::now();
        {
            let mut caches = self.caches.lock().unwrap();
            let (map, next) = &mut *caches;
            sweep_expired(map, next, now, |entry| entry.expires_at);
        }
        {
            let mut negative = self.negative.lock().unwrap();
            let (map, next) = &mut *negative;
            sweep_expired(map, next, now, |entry| entry.expires_at);
        }
        let mut last_error = None;
        for provider in &self.config.providers {
            match self.fetch_provider(provider).await {
                Ok(location) => {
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

    fn record_last_good(&self, location: &ParsedLocation) {
        let now = Instant::now();
        let mut last_good = self.last_good.lock().unwrap();
        if last_good.as_ref().is_none_or(|(at, _)| now >= *at) {
            *last_good = Some((now, location.clone()));
        }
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

        self.geo_flights
            .run(&key, || async {
                // Re-check after prior rounds completed while this request entered.
                if let Some(cached) = self.cache_get(&key) {
                    return Ok(cached);
                }
                if let Some(err) = self.negative_get(&key) {
                    return Err(err);
                }

                let result = self
                    .fetch_ip_geolocation(provider, resolved_ip.as_deref())
                    .await
                    .map_err(|err| self.redact_provider_error(err));
                match result {
                    Ok(location) => {
                        self.record_last_good(&location);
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
            })
            .await
    }

    fn redact_provider_error(&self, err: Error) -> Error {
        let secrets = &self.config.secrets;
        fn contains_secret(message: &str, secrets: &HashMap<String, String>) -> bool {
            secrets
                .values()
                .any(|secret| !secret.is_empty() && message.contains(secret))
        }
        macro_rules! redact_variant {
            ($variant:ident, $message:expr) => {{
                if contains_secret(&$message, secrets) {
                    Error::$variant("redacted".to_string())
                } else {
                    Error::$variant($message)
                }
            }};
        }
        match err {
            Error::Config(message) => redact_variant!(Config, message),
            Error::NotAuthorized(message) => redact_variant!(NotAuthorized, message),
            Error::IpSource(message) => redact_variant!(IpSource, message),
            Error::Http(message) => redact_variant!(Http, message),
            Error::ResponseTooLarge(message) => redact_variant!(ResponseTooLarge, message),
            Error::Parse(message) => redact_variant!(Parse, message),
            Error::OutputInvalid(message) => redact_variant!(OutputInvalid, message),
            Error::ProviderApi(message) => redact_variant!(ProviderApi, message),
            Error::Timeout(message) => redact_variant!(Timeout, message),
            Error::Io(message) => redact_variant!(Io, message),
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
        let families: &[Family] = match family {
            Family::Ipv4 => &[Family::Ipv4],
            Family::Ipv6 => &[Family::Ipv6],
            Family::Auto => &[Family::Ipv4, Family::Ipv6],
        };
        let mut last_error = None;
        for &family in families {
            match self.fetch_egress_ip_family(family).await {
                Ok(ip) => return Ok(ip),
                Err(err) => last_error = Some(err),
            }
        }
        Err(last_error
            .unwrap_or_else(|| Error::IpSource("no egress endpoints configured".to_string())))
    }

    async fn fetch_egress_ip_family(&self, family: Family) -> Result<IpAddr> {
        if let Some((expires_at, ip)) = self.egress_cache.lock().unwrap().get(&family).copied()
            && Instant::now() < expires_at
        {
            return Ok(ip);
        }
        let key = format!("egress|{}", family.as_str());
        self.egress_flights
            .run(&key, || async {
                if let Some((expires_at, ip)) =
                    self.egress_cache.lock().unwrap().get(&family).copied()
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
                            let expires = Instant::now()
                                + Duration::from_secs(self.config.ip.egress.cache_ttl_secs);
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
            })
            .await
    }

    fn cache_get(&self, key: &str) -> Option<ParsedLocation> {
        let mut caches = self.caches.lock().unwrap();
        match caches.0.get(key) {
            Some(entry) if Instant::now() < entry.expires_at => Some(entry.location.clone()),
            Some(_) => {
                caches.0.remove(key);
                None
            }
            None => None,
        }
    }

    fn cache_put(&self, key: &str, location: ParsedLocation, ttl_secs: u64) {
        if ttl_secs == 0 {
            return;
        }
        self.caches.lock().unwrap().0.insert(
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
        match negative.0.get(key) {
            Some(entry) if Instant::now() < entry.expires_at => Some(entry.error.clone()),
            Some(_) => {
                negative.0.remove(key);
                None
            }
            None => None,
        }
    }

    fn negative_put(&self, key: &str, error: Error, ttl_secs: u64) {
        if ttl_secs == 0 {
            return;
        }
        self.negative.lock().unwrap().0.insert(
            key.to_string(),
            NegativeEntry {
                error,
                expires_at: Instant::now() + Duration::from_secs(ttl_secs),
            },
        );
    }

    fn negative_remove(&self, key: &str) {
        self.negative.lock().unwrap().0.remove(key);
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

    fn cache_egress_ip(engine: &ProviderEngine, family: Family, ip: &str) {
        engine.egress_cache.lock().unwrap().insert(
            family,
            (
                Instant::now() + Duration::from_secs(60),
                ip.parse::<IpAddr>().unwrap(),
            ),
        );
    }

    #[tokio::test]
    async fn auto_prefers_public_ipv6_over_private_ipv4_and_v4_cache_without_probe() {
        let addrs = vec![
            addr("wlan0", "192.168.31.114"),
            addr("tun0", "2001:4860:4860::8888"),
        ];
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut engine = engine_with_ignored(r#"["lo", "tailscale*"]"#);
        engine.config.ip.egress.endpoints_v4 = vec![format!("http://127.0.0.1:{port}/")];
        engine.config.ip.egress.timeout_ms = 100;
        let public_v6: IpAddr = "2001:4860:4860::8888".parse().unwrap();

        let cold = engine
            .fetch_egress_ip_family_with_local(Family::Auto, Some(&addrs))
            .await
            .unwrap();
        assert_eq!(cold, public_v6);
        assert!(
            tokio::time::timeout(Duration::from_millis(250), listener.accept())
                .await
                .is_err(),
            "cold Auto selection probed the IPv4 endpoint instead of selecting local IPv6"
        );

        cache_egress_ip(&engine, Family::Ipv4, "8.8.8.8");
        let warm = engine
            .fetch_egress_ip_family_with_local(Family::Auto, Some(&addrs))
            .await
            .unwrap();
        assert_eq!(warm, public_v6);
        assert!(
            tokio::time::timeout(Duration::from_millis(250), listener.accept())
                .await
                .is_err(),
            "warm Auto selection probed the IPv4 endpoint instead of selecting local IPv6"
        );
    }

    #[tokio::test]
    async fn auto_prefers_public_ipv4_when_both_public_candidates_exist() {
        let addrs = vec![
            addr("eth1", "8.8.8.8"),
            addr("tun0", "2001:4860:4860::8888"),
        ];
        let engine = engine_with_ignored(r#"["lo", "tailscale*"]"#);
        let selected = engine
            .fetch_egress_ip_family_with_local(Family::Auto, Some(&addrs))
            .await
            .unwrap();
        assert_eq!(selected, "8.8.8.8".parse::<IpAddr>().unwrap());
    }

    #[tokio::test]
    async fn auto_uses_ipv4_cache_when_public_ipv6_interface_is_ignored() {
        let addrs = vec![
            addr("wlan0", "192.168.31.114"),
            addr("tun0", "2001:4860:4860::8888"),
        ];
        let engine = engine_with_ignored(r#"["lo", "tailscale*", "tun*"]"#);
        cache_egress_ip(&engine, Family::Ipv4, "8.8.8.8");
        let selected = engine
            .fetch_egress_ip_family_with_local(Family::Auto, Some(&addrs))
            .await
            .unwrap();
        assert_eq!(selected, "8.8.8.8".parse::<IpAddr>().unwrap());
    }

    #[tokio::test]
    async fn auto_falls_back_to_egress_cache_in_v4_then_v6_order() {
        let empty: [LocalAddress; 0] = [];
        let inputs: [(&str, Option<&[LocalAddress]>); 2] =
            [("none", None), ("empty", Some(&empty))];
        for (label, addresses) in inputs {
            let engine = engine_with_ignored(r#"["lo"]"#);
            cache_egress_ip(&engine, Family::Ipv4, "8.8.8.8");
            cache_egress_ip(&engine, Family::Ipv6, "2001:4860:4860::8888");
            let selected = engine
                .fetch_egress_ip_family_with_local(Family::Auto, addresses)
                .await
                .unwrap();
            assert_eq!(
                selected,
                "8.8.8.8".parse::<IpAddr>().unwrap(),
                "{label} candidates should prefer the IPv4 cache"
            );
        }
        for (label, addresses) in inputs {
            let engine = engine_with_ignored(r#"["lo"]"#);
            cache_egress_ip(&engine, Family::Ipv6, "2001:4860:4860::8888");
            let selected = engine
                .fetch_egress_ip_family_with_local(Family::Auto, addresses)
                .await
                .unwrap();
            assert_eq!(
                selected,
                "2001:4860:4860::8888".parse::<IpAddr>().unwrap(),
                "{label} candidates should fall back to the IPv6 cache"
            );
        }
    }

    #[tokio::test]
    async fn fixed_family_does_not_cross_to_other_family_local_or_cache() {
        let engine = engine_with_ignored(r#"["lo"]"#);
        cache_egress_ip(&engine, Family::Ipv6, "2001:4860:4860::8888");
        let v6_local = vec![addr("tun0", "2001:4860:4860::8888")];
        let err = engine
            .fetch_egress_ip_family_with_local(Family::Ipv4, Some(&v6_local))
            .await
            .unwrap_err();
        assert_eq!(err.kind(), "IP_SOURCE_UNAVAILABLE");

        let engine = engine_with_ignored(r#"["lo"]"#);
        cache_egress_ip(&engine, Family::Ipv4, "8.8.8.8");
        let v4_local = vec![addr("eth1", "8.8.8.8")];
        let err = engine
            .fetch_egress_ip_family_with_local(Family::Ipv6, Some(&v4_local))
            .await
            .unwrap_err();
        assert_eq!(err.kind(), "IP_SOURCE_UNAVAILABLE");
    }

    async fn spawn_egress_responder(
        bind: &str,
        response: impl Fn() -> (u16, Option<String>, String) + Send + Sync + 'static,
    ) -> (u16, Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind(bind).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let count = Arc::new(AtomicUsize::new(0));
        let count_clone = count.clone();
        let response = Arc::new(response);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let count = count_clone.clone();
                let response = response.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let mut seen = Vec::new();
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        seen.extend_from_slice(&buf[..n]);
                        if seen.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    count.fetch_add(1, Ordering::SeqCst);
                    let (status, location, body) = response();
                    let mut out = format!(
                        "HTTP/1.1 {status} TEST\r\nContent-Length: {}\r\nConnection: close\r\n",
                        body.len()
                    );
                    if let Some(location) = location {
                        out.push_str(&format!("Location: {location}\r\n"));
                    }
                    out.push_str("\r\n");
                    out.push_str(&body);
                    let _ = stream.write_all(out.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        (port, count)
    }

    fn egress_engine(v4: &[String], v6: &[String]) -> ProviderEngine {
        let render = |items: &[String]| {
            items
                .iter()
                .map(|item| format!("{item:?}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let config = Config::from_toml_str(&format!(
            r#"
            [service]
            allow_all_desktop_ids = true
            [ip]
            source = "egress"
            [ip.egress]
            timeout_ms = 2000
            endpoints_v4 = [{v4}]
            endpoints_v6 = [{v6}]
            [[providers]]
            name = "x"
            url = "https://example.test/"
            profile = "ichnaea"
            "#,
            v4 = render(v4),
            v6 = render(v6),
        ))
        .unwrap();
        ProviderEngine::new(config)
    }

    #[tokio::test]
    async fn egress_redirects_enforce_family_and_limit() {
        use std::sync::atomic::{AtomicU16, Ordering};

        let (v4_target_port, v4_target) =
            spawn_egress_responder("127.0.0.1:0", || (200, None, "8.8.8.8\n".to_string())).await;
        let (v6_target_port, v6_target) = spawn_egress_responder("[::1]:0", || {
            (200, None, "2001:4860:4860::8888\n".to_string())
        })
        .await;

        let v4_to_v6_location = format!("http://[::1]:{v6_target_port}/");
        let (v4_to_v6_port, v4_to_v6) = spawn_egress_responder("127.0.0.1:0", move || {
            (302, Some(v4_to_v6_location.clone()), String::new())
        })
        .await;
        let engine = egress_engine(&[format!("http://127.0.0.1:{v4_to_v6_port}/")], &[]);
        let err = engine
            .fetch_egress_ip_family_with_local(Family::Ipv4, None)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), "HTTP_ERROR");
        assert_eq!(v4_to_v6.load(Ordering::SeqCst), 1);
        assert_eq!(v6_target.load(Ordering::SeqCst), 0);

        let v6_to_v4_location = format!("http://127.0.0.1:{v4_target_port}/");
        let (v6_to_v4_port, v6_to_v4) = spawn_egress_responder("[::1]:0", move || {
            (302, Some(v6_to_v4_location.clone()), String::new())
        })
        .await;
        let engine = egress_engine(&[], &[format!("http://[::1]:{v6_to_v4_port}/")]);
        let err = engine
            .fetch_egress_ip_family_with_local(Family::Ipv6, None)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), "HTTP_ERROR");
        assert_eq!(v6_to_v4.load(Ordering::SeqCst), 1);
        assert_eq!(v4_target.load(Ordering::SeqCst), 0);

        let v4_cross_location = format!("http://[::1]:{v6_target_port}/");
        let (hop2_v4_port, hop2_v4) = spawn_egress_responder("127.0.0.1:0", move || {
            (302, Some(v4_cross_location.clone()), String::new())
        })
        .await;
        let hop1_v4_location = format!("http://127.0.0.1:{hop2_v4_port}/");
        let (hop1_v4_port, hop1_v4) = spawn_egress_responder("127.0.0.1:0", move || {
            (302, Some(hop1_v4_location.clone()), String::new())
        })
        .await;
        let engine = egress_engine(&[format!("http://127.0.0.1:{hop1_v4_port}/")], &[]);
        let err = engine
            .fetch_egress_ip_family_with_local(Family::Ipv4, None)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), "HTTP_ERROR");
        assert_eq!(hop1_v4.load(Ordering::SeqCst), 1);
        assert_eq!(hop2_v4.load(Ordering::SeqCst), 1);
        assert_eq!(v6_target.load(Ordering::SeqCst), 0);

        let v6_cross_location = format!("http://127.0.0.1:{v4_target_port}/");
        let (hop2_v6_port, hop2_v6) = spawn_egress_responder("[::1]:0", move || {
            (302, Some(v6_cross_location.clone()), String::new())
        })
        .await;
        let hop1_v6_location = format!("http://[::1]:{hop2_v6_port}/");
        let (hop1_v6_port, hop1_v6) = spawn_egress_responder("[::1]:0", move || {
            (302, Some(hop1_v6_location.clone()), String::new())
        })
        .await;
        let engine = egress_engine(&[], &[format!("http://[::1]:{hop1_v6_port}/")]);
        let err = engine
            .fetch_egress_ip_family_with_local(Family::Ipv6, None)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), "HTTP_ERROR");
        assert_eq!(hop1_v6.load(Ordering::SeqCst), 1);
        assert_eq!(hop2_v6.load(Ordering::SeqCst), 1);
        assert_eq!(v4_target.load(Ordering::SeqCst), 0);

        let v4_same_location = format!("http://127.0.0.1:{v4_target_port}/");
        let (v4_same_port, v4_same) = spawn_egress_responder("127.0.0.1:0", move || {
            (302, Some(v4_same_location.clone()), String::new())
        })
        .await;
        let engine = egress_engine(&[format!("http://127.0.0.1:{v4_same_port}/")], &[]);
        assert_eq!(
            engine
                .fetch_egress_ip_family_with_local(Family::Ipv4, None)
                .await
                .unwrap(),
            "8.8.8.8".parse::<IpAddr>().unwrap()
        );
        assert_eq!(v4_same.load(Ordering::SeqCst), 1);
        assert_eq!(v4_target.load(Ordering::SeqCst), 1);

        let v6_same_location = format!("http://[::1]:{v6_target_port}/");
        let (v6_same_port, v6_same) = spawn_egress_responder("[::1]:0", move || {
            (302, Some(v6_same_location.clone()), String::new())
        })
        .await;
        let engine = egress_engine(&[], &[format!("http://[::1]:{v6_same_port}/")]);
        assert_eq!(
            engine
                .fetch_egress_ip_family_with_local(Family::Ipv6, None)
                .await
                .unwrap(),
            "2001:4860:4860::8888".parse::<IpAddr>().unwrap()
        );
        assert_eq!(v6_same.load(Ordering::SeqCst), 1);
        assert_eq!(v6_target.load(Ordering::SeqCst), 1);

        let loop_port = Arc::new(AtomicU16::new(0));
        let loop_port_clone = loop_port.clone();
        let (loop_actual_port, loop_count) = spawn_egress_responder("127.0.0.1:0", move || {
            let port = loop_port_clone.load(Ordering::SeqCst);
            (
                302,
                Some(format!("http://127.0.0.1:{port}/loop")),
                String::new(),
            )
        })
        .await;
        loop_port.store(loop_actual_port, Ordering::SeqCst);
        let engine = egress_engine(&[format!("http://127.0.0.1:{loop_actual_port}/loop")], &[]);
        let err = engine
            .fetch_egress_ip_family_with_local(Family::Ipv4, None)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), "HTTP_ERROR");
        assert_eq!(loop_count.load(Ordering::SeqCst), 3);

        let (scheme_port, scheme_count) = spawn_egress_responder("127.0.0.1:0", || {
            (
                302,
                Some("ftp://example.test/redirect".to_string()),
                String::new(),
            )
        })
        .await;
        let engine = egress_engine(&[format!("http://127.0.0.1:{scheme_port}/")], &[]);
        let err = engine
            .fetch_egress_ip_family_with_local(Family::Ipv4, None)
            .await
            .unwrap_err();
        assert_eq!(
            err.kind(),
            "HTTP_ERROR",
            "unexpected scheme redirect error: {err}"
        );
        assert_eq!(scheme_count.load(Ordering::SeqCst), 1);
    }

    async fn spawn_gated_json_responder(
        status: u16,
        body: &'static str,
        gate: Arc<tokio::sync::Semaphore>,
    ) -> (u16, Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let count = Arc::new(AtomicUsize::new(0));
        let count_clone = count.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let count = count_clone.clone();
                let gate = gate.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let mut seen = Vec::new();
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        seen.extend_from_slice(&buf[..n]);
                        if seen.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    let header_end = seen
                        .windows(4)
                        .position(|w| w == b"\r\n\r\n")
                        .map(|pos| pos + 4)
                        .unwrap_or(seen.len());
                    let head = String::from_utf8_lossy(&seen[..header_end]);
                    let content_length = head
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            if name.eq_ignore_ascii_case("content-length") {
                                value.trim().parse::<usize>().ok()
                            } else {
                                None
                            }
                        })
                        .unwrap_or(0);
                    let mut body_len = seen.len().saturating_sub(header_end);
                    while body_len < content_length {
                        let Ok(n) = stream.read(&mut buf).await else {
                            break;
                        };
                        if n == 0 {
                            break;
                        }
                        body_len += n;
                    }
                    let request_number = count.fetch_add(1, Ordering::SeqCst) + 1;
                    if request_number == 1 {
                        let _permit = gate.acquire().await;
                    }
                    let out = format!(
                        "HTTP/1.1 {status} TEST\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(out.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        (port, count)
    }

    fn connection_engine(port: u16, cache_ttl: u64, negative_ttl: u64) -> ProviderEngine {
        let config = Config::from_toml_str(&format!(
            r#"
            [service]
            allow_all_desktop_ids = true
            [ip]
            source = "connection"
            [[providers]]
            name = "p"
            profile = "ichnaea"
            url = "http://127.0.0.1:{port}/"
            timeout_ms = 5000
            cache_ttl_secs = {cache_ttl}
            negative_cache_ttl_secs = {negative_ttl}
            "#
        ))
        .unwrap();
        ProviderEngine::new(config)
    }

    #[tokio::test]
    async fn concurrent_zero_ttl_success_coalesces_and_retries() {
        use std::sync::atomic::Ordering;

        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let (port, count) = spawn_gated_json_responder(
            200,
            r#"{"location":{"lat":12.3456,"lng":78.9012},"accuracy":1234}"#,
            gate.clone(),
        )
        .await;
        let engine = connection_engine(port, 0, 0);
        let release = gate.clone();
        tokio::spawn(async move {
            release.add_permits(1);
        });
        let (r0, r1, r2, r3, r4, r5, r6, r7) = tokio::join!(
            engine.fetch(),
            engine.fetch(),
            engine.fetch(),
            engine.fetch(),
            engine.fetch(),
            engine.fetch(),
            engine.fetch(),
            engine.fetch()
        );
        for result in [r0, r1, r2, r3, r4, r5, r6, r7] {
            let outcome = result.unwrap();
            assert!(outcome.fresh);
            assert!((outcome.location.latitude - 12.3456).abs() < 1e-9);
        }
        assert_eq!(count.load(Ordering::SeqCst), 1);

        let follow_up = engine.fetch().await.unwrap();
        assert!(follow_up.fresh);
        assert_eq!(count.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn concurrent_zero_ttl_failure_coalesces_and_retries() {
        use std::sync::atomic::Ordering;

        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let (port, count) = spawn_gated_json_responder(500, "{}", gate.clone()).await;
        let engine = connection_engine(port, 0, 0);
        let release = gate.clone();
        tokio::spawn(async move {
            release.add_permits(1);
        });
        let (r0, r1, r2, r3, r4, r5, r6, r7) = tokio::join!(
            engine.fetch(),
            engine.fetch(),
            engine.fetch(),
            engine.fetch(),
            engine.fetch(),
            engine.fetch(),
            engine.fetch(),
            engine.fetch()
        );
        for result in [r0, r1, r2, r3, r4, r5, r6, r7] {
            assert_eq!(result.unwrap_err().kind(), "PROVIDER_API_ERROR");
        }
        assert_eq!(count.load(Ordering::SeqCst), 1);

        let follow_up = engine.fetch().await.unwrap_err();
        assert_eq!(follow_up.kind(), "PROVIDER_API_ERROR");
        assert_eq!(count.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn concurrent_egress_failure_coalesces_and_retries() {
        use std::sync::atomic::Ordering;

        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let (port, count) = spawn_gated_json_responder(500, "{}", gate.clone()).await;
        let engine = egress_engine(&[format!("http://127.0.0.1:{port}/")], &[]);
        let release = gate.clone();
        tokio::spawn(async move {
            release.add_permits(1);
        });
        let (r0, r1, r2, r3, r4, r5, r6, r7) = tokio::join!(
            engine.fetch_egress_ip_family_with_local(Family::Ipv4, None),
            engine.fetch_egress_ip_family_with_local(Family::Ipv4, None),
            engine.fetch_egress_ip_family_with_local(Family::Ipv4, None),
            engine.fetch_egress_ip_family_with_local(Family::Ipv4, None),
            engine.fetch_egress_ip_family_with_local(Family::Ipv4, None),
            engine.fetch_egress_ip_family_with_local(Family::Ipv4, None),
            engine.fetch_egress_ip_family_with_local(Family::Ipv4, None),
            engine.fetch_egress_ip_family_with_local(Family::Ipv4, None)
        );
        for result in [r0, r1, r2, r3, r4, r5, r6, r7] {
            assert_eq!(result.unwrap_err().kind(), "IP_SOURCE_UNAVAILABLE");
        }
        assert_eq!(count.load(Ordering::SeqCst), 1);

        let follow_up = engine
            .fetch_egress_ip_family_with_local(Family::Ipv4, None)
            .await
            .unwrap_err();
        assert_eq!(follow_up.kind(), "IP_SOURCE_UNAVAILABLE");
        assert_eq!(count.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn flights_cancel_waiter_and_independent_keys() {
        use std::pin::Pin;
        use std::task::{Context, Poll, Waker};

        fn poll_once<F: Future>(future: Pin<&mut F>) -> Poll<F::Output> {
            let waker = Waker::noop();
            let mut cx = Context::from_waker(waker);
            future.poll(&mut cx)
        }

        let flights = Flights::<u32>::new();

        let mut first = Box::pin(flights.run("same", || async {
            std::future::pending::<Result<u32>>().await
        }));
        assert!(poll_once(first.as_mut()).is_pending());
        assert!(flights.table.lock().unwrap().contains_key("same"));

        let mut second = Box::pin(flights.run("same", || async { Ok(7u32) }));
        assert!(poll_once(second.as_mut()).is_pending());
        drop(first);
        assert!(
            flights.table.lock().unwrap().contains_key("same"),
            "waiting flight must remain after initiator cancellation"
        );
        match poll_once(second.as_mut()) {
            Poll::Ready(Ok(value)) => assert_eq!(value, 7),
            Poll::Ready(Err(err)) => panic!("second waiter failed: {err}"),
            Poll::Pending => panic!("second waiter did not take over initialization"),
        }
        assert!(flights.table.lock().unwrap().is_empty());

        let mut a = Box::pin(flights.run("both", || async {
            std::future::pending::<Result<u32>>().await
        }));
        assert!(poll_once(a.as_mut()).is_pending());
        let mut b = Box::pin(flights.run("both", || async {
            std::future::pending::<Result<u32>>().await
        }));
        assert!(poll_once(b.as_mut()).is_pending());
        assert!(flights.table.lock().unwrap().contains_key("both"));
        drop(a);
        assert!(flights.table.lock().unwrap().contains_key("both"));
        drop(b);
        assert!(
            flights.table.lock().unwrap().is_empty(),
            "cancelling all waiters must release the table entry"
        );

        let mut slow = Box::pin(flights.run("slow", || async {
            std::future::pending::<Result<u32>>().await
        }));
        assert!(poll_once(slow.as_mut()).is_pending());
        let fast = flights.run("fast", || async { Ok(9u32) }).await;
        assert_eq!(fast.unwrap(), 9);
        assert!(flights.table.lock().unwrap().contains_key("slow"));
        assert!(!flights.table.lock().unwrap().contains_key("fast"));
        drop(slow);
        assert!(flights.table.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn cache_sweep_removes_expired_entries_and_keeps_valid() {
        let engine = connection_engine(0, 600, 0);
        let now = Instant::now();
        let valid_location = ParsedLocation {
            latitude: 1.0,
            longitude: 2.0,
            accuracy: 1000.0,
            timestamp: 1700000000,
            description: "valid".to_string(),
        };
        {
            let mut caches = engine.caches.lock().unwrap();
            for index in 0..100 {
                caches.0.insert(
                    format!("p|10.0.0.{index}|ipv4|ipv4"),
                    CacheEntry {
                        location: valid_location.clone(),
                        expires_at: now - Duration::from_secs(1),
                    },
                );
            }
            caches.0.insert(
                "p|-|auto|auto".to_string(),
                CacheEntry {
                    location: valid_location.clone(),
                    expires_at: now + Duration::from_secs(600),
                },
            );
            caches.1 = now;
        }
        {
            let mut negative = engine.negative.lock().unwrap();
            for index in 0..100 {
                negative.0.insert(
                    format!("p|10.0.1.{index}|ipv6|ipv6"),
                    NegativeEntry {
                        error: Error::Http(format!("expired-{index}")),
                        expires_at: now - Duration::from_secs(1),
                    },
                );
            }
            negative.0.insert(
                "p|198.51.100.2|ipv6|ipv6".to_string(),
                NegativeEntry {
                    error: Error::Http("valid-negative".to_string()),
                    expires_at: now + Duration::from_secs(600),
                },
            );
            negative.1 = now;
        }

        let outcome = engine.fetch().await.unwrap();
        assert!(outcome.fresh);
        assert_eq!(outcome.location, valid_location);
        let caches = engine.caches.lock().unwrap();
        assert_eq!(caches.0.len(), 1);
        assert!(caches.0.contains_key("p|-|auto|auto"));
        assert!(caches.1 > now);
        let negative = engine.negative.lock().unwrap();
        assert_eq!(negative.0.len(), 1);
        assert!(negative.0.contains_key("p|198.51.100.2|ipv6|ipv6"));
        assert!(negative.1 > now);
    }

    #[tokio::test]
    async fn cache_hit_does_not_refresh_stale_age_and_bounds_apply() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let responses = Arc::new(AtomicUsize::new(0));
        let responses_clone = responses.clone();
        let (port, requests) = spawn_egress_responder("127.0.0.1:0", move || {
            if responses_clone.fetch_add(1, Ordering::SeqCst) == 0 {
                (
                    200,
                    None,
                    r#"{"location":{"lat":12.3456,"lng":78.9012},"accuracy":1234}"#.to_string(),
                )
            } else {
                (500, None, "{}".to_string())
            }
        })
        .await;
        let mut engine = connection_engine(port, 600, 0);

        let first = engine.fetch().await.unwrap();
        assert!(first.fresh);
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        assert!((first.location.latitude - 12.3456).abs() < 1e-9);
        assert!(engine.last_good.lock().unwrap().is_some());

        let backdated = Instant::now() - Duration::from_secs(540);
        *engine.last_good.lock().unwrap() = Some((backdated, first.location.clone()));
        let cached = engine.fetch().await.unwrap();
        assert!(cached.fresh);
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        let stored_at = engine.last_good.lock().unwrap().as_ref().unwrap().0;
        assert_eq!(stored_at, backdated, "cache hit must not renew last_good");

        let key = "p|-|auto|auto";
        {
            let mut caches = engine.caches.lock().unwrap();
            let entry = caches.0.get_mut(key).expect("positive cache entry");
            entry.expires_at = Instant::now() - Duration::from_secs(1);
        }
        *engine.last_good.lock().unwrap() = Some((
            Instant::now() - Duration::from_secs(600),
            first.location.clone(),
        ));
        let stale = engine.fetch().await.unwrap();
        assert!(!stale.fresh);
        assert_eq!(stale.location.latitude, first.location.latitude);
        assert_eq!(requests.load(Ordering::SeqCst), 2);

        *engine.last_good.lock().unwrap() = Some((
            Instant::now() - Duration::from_secs(3900),
            first.location.clone(),
        ));
        let err = engine.fetch().await.unwrap_err();
        assert_eq!(err.kind(), "PROVIDER_API_ERROR");
        assert_eq!(requests.load(Ordering::SeqCst), 3);

        engine.config.service.max_stale_secs = 0;
        *engine.last_good.lock().unwrap() = Some((Instant::now(), first.location.clone()));
        let err = engine.fetch().await.unwrap_err();
        assert_eq!(err.kind(), "PROVIDER_API_ERROR");
        assert_eq!(requests.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn redact_provider_error_replaces_all_variant_messages() {
        let mut config = Config::from_toml_str(
            r#"
            [service]
            allow_all_desktop_ids = true
            [ip]
            source = "connection"
            [secrets]
            token = "sensitive-marker"
            [[providers]]
            name = "x"
            url = "https://example.test/"
            profile = "gmaps"
            "#,
        )
        .unwrap();
        config.secrets.insert("empty".to_string(), String::new());
        let engine = ProviderEngine::new(config);
        let errors = [
            Error::Config("leaked sensitive-marker".to_string()),
            Error::NotAuthorized("leaked sensitive-marker".to_string()),
            Error::IpSource("leaked sensitive-marker".to_string()),
            Error::Http("leaked sensitive-marker".to_string()),
            Error::ResponseTooLarge("leaked sensitive-marker".to_string()),
            Error::Parse("leaked sensitive-marker".to_string()),
            Error::OutputInvalid("leaked sensitive-marker".to_string()),
            Error::ProviderApi("leaked sensitive-marker".to_string()),
            Error::Timeout("leaked sensitive-marker".to_string()),
            Error::Io("leaked sensitive-marker".to_string()),
        ];
        for error in errors {
            let kind = error.kind();
            let redacted = engine.redact_provider_error(error);
            assert_eq!(redacted.kind(), kind);
            let text = redacted.to_string();
            assert_eq!(text, format!("{kind}: redacted"));
            assert!(!text.contains("sensitive-marker"), "{text}");
        }

        let plain = Error::Http("plain failure".to_string());
        let unchanged = engine.redact_provider_error(plain.clone());
        assert_eq!(unchanged, plain);
    }
}
