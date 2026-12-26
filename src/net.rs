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

fn check_host_family(parsed: &reqwest::Url, family: Family) -> Result<()> {
    if family == Family::Auto {
        return Ok(());
    }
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

fn build_client_with_family(
    family: Family,
    timeout: Duration,
    max_redirects: usize,
) -> Result<reqwest::Client> {
    let limit = Policy::limited(max_redirects);
    let redirect = Policy::custom(move |attempt| {
        let scheme = attempt.url().scheme();
        if scheme != "http" && scheme != "https" {
            return attempt.error("unsupported redirect scheme");
        }
        if check_host_family(attempt.url(), family).is_err() {
            return attempt.error("redirect address family mismatch");
        }
        limit.redirect(attempt)
    });
    let mut builder = reqwest::Client::builder()
        .use_rustls_tls()
        .timeout(timeout)
        .redirect(redirect);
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
    check_host_family(&parsed, family)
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

    #[tokio::test]
    async fn family_resolver_filters_localhost() {
        let name = "localhost".parse::<reqwest::dns::Name>().unwrap();
        let addrs: Vec<SocketAddr> = FamilyResolver {
            family: Family::Ipv4,
        }
        .resolve(name)
        .await
        .unwrap()
        .collect();
        assert!(!addrs.is_empty());
        assert!(
            addrs.iter().all(|addr| addr.is_ipv4()),
            "unexpected IPv4 resolver addrs: {addrs:?}"
        );

        let name = "localhost".parse::<reqwest::dns::Name>().unwrap();
        let addrs: Vec<SocketAddr> = FamilyResolver {
            family: Family::Ipv6,
        }
        .resolve(name)
        .await
        .unwrap()
        .collect();
        assert!(!addrs.is_empty());
        assert!(
            addrs.iter().all(|addr| addr.is_ipv6()),
            "unexpected IPv6 resolver addrs: {addrs:?}"
        );
    }

    #[tokio::test]
    async fn http_client_enforces_family_after_dns() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepted = Arc::new(AtomicUsize::new(0));
        let accepted_clone = accepted.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                accepted_clone.fetch_add(1, Ordering::SeqCst);
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
                let _ = stream.shutdown().await;
            }
        });

        let client = build_client(Family::Ipv4, Duration::from_secs(2), 0).unwrap();
        let response = client
            .get(format!("http://localhost:{port}/"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 200);
        assert_eq!(accepted.load(Ordering::SeqCst), 1);

        let client = build_client(Family::Ipv6, Duration::from_secs(2), 0).unwrap();
        let result = client.get(format!("http://localhost:{port}/")).send().await;
        assert!(result.is_err(), "IPv6 client reached IPv4-only listener");
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(accepted.load(Ordering::SeqCst), 1);
    }
}
