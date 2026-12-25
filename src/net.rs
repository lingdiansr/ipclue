use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::redirect::Policy;

use crate::error::{Error, Result};
use crate::types::Family;

#[derive(Debug)]
struct FamilyResolver {
    family: Family,
}

impl Resolve for FamilyResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let family = self.family;
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addrs = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;
            let filtered: Vec<SocketAddr> =
                addrs.filter(|addr| family.matches(&addr.ip())).collect();
            if filtered.is_empty() {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::AddrNotAvailable,
                    format!("no {} addresses", family.as_str()),
                ))
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            Ok(Box::new(filtered.into_iter()) as Addrs)
        })
    }
}

fn build_client_with_family(
    family: Family,
    timeout: Duration,
    max_redirects: usize,
) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .use_rustls_tls()
        .timeout(timeout)
        .redirect(Policy::limited(max_redirects));
    if family != Family::Auto {
        builder = builder.dns_resolver(Arc::new(FamilyResolver { family }));
    }
    builder
        .build()
        .map_err(|e| Error::Http(format!("build HTTP client: {e}")))
}

pub fn build_client(
    family: Family,
    timeout: Duration,
    max_redirects: usize,
) -> Result<reqwest::Client> {
    build_client_with_family(family, timeout, max_redirects)
}

/// Reject a literal IP URL whose address family contradicts the configured
/// family. Hostnames are filtered by `FamilyResolver` during DNS resolution.
pub fn check_url_family(url: &str, family: Family) -> Result<()> {
    if family == Family::Auto {
        return Ok(());
    }
    let parsed =
        reqwest::Url::parse(url).map_err(|e| Error::Http(format!("invalid provider URL: {e}")))?;
    if let Some(host) = parsed.host_str() {
        let host = host.trim_start_matches('[').trim_end_matches(']');
        if let Ok(addr) = host.parse::<IpAddr>()
            && !family.matches(&addr)
        {
            return Err(Error::Http(format!("URL host is not {}", family.as_str())));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_url_family_checks() {
        assert!(check_url_family("http://127.0.0.1/", Family::Auto).is_ok());
        assert!(check_url_family("http://127.0.0.1/", Family::Ipv4).is_ok());
        assert!(check_url_family("http://127.0.0.1/", Family::Ipv6).is_err());
        assert!(check_url_family("http://[::1]/", Family::Ipv6).is_ok());
        assert!(check_url_family("http://[::1]/", Family::Ipv4).is_err());
        assert!(check_url_family("http://example.test/", Family::Ipv6).is_ok());
    }
}
