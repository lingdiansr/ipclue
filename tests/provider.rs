use std::sync::{Arc, Mutex};
use std::time::Duration;

use ipclue::config::Config;
use ipclue::provider::ProviderEngine;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[derive(Debug, Clone)]
struct RecordedRequest {
    method: String,
    path: String,
    content_type: Option<String>,
    body: String,
}

struct MockServer {
    port: u16,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
}

async fn read_http_request(stream: &mut tokio::net::TcpStream) -> RecordedRequest {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        let n = stream.read(&mut chunk).await.unwrap();
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    let header_end = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|p| p + 4)
        .unwrap_or(buf.len());
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or("").split_whitespace();
    let method = first.next().unwrap_or("").to_string();
    let path = first.next().unwrap_or("").to_string();
    let mut content_length = 0usize;
    let mut content_type = None;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            }
            if name.eq_ignore_ascii_case("content-type") {
                content_type = Some(value.trim().to_string());
            }
        }
    }
    let mut body = buf[header_end..].to_vec();
    while body.len() < content_length {
        let n = stream.read(&mut chunk).await.unwrap();
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(content_length);
    RecordedRequest {
        method,
        path,
        content_type,
        body: String::from_utf8_lossy(&body).to_string(),
    }
}

async fn respond(mut stream: tokio::net::TcpStream, status: u16, body: &str) {
    let response = format!(
        "HTTP/1.1 {status} TEST\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await.unwrap();
    stream.shutdown().await.ok();
}

async fn start_mock<F>(handler: F) -> MockServer
where
    F: Fn(&RecordedRequest) -> (u16, String, Option<Duration>) + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let requests_clone = requests.clone();
    let handler = Arc::new(handler);
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let requests = requests_clone.clone();
            let handler = handler.clone();
            tokio::spawn(async move {
                let mut stream = stream;
                let request = read_http_request(&mut stream).await;
                requests.lock().unwrap().push(request.clone());
                let (status, body, delay) = handler(&request);
                if let Some(delay) = delay {
                    tokio::time::sleep(delay).await;
                }
                respond(stream, status, &body).await;
            });
        }
    });
    MockServer { port, requests }
}

#[tokio::test]
async fn falls_back_across_providers_and_caches_success() {
    let server = start_mock(|req| {
        if req.path == "/bad" {
            (500, r#"{"error":"upstream failed"}"#.to_string(), None)
        } else {
            (
                200,
                r#"{"location":{"lat":12.3456,"lng":78.9012},"accuracy":1234}"#.to_string(),
                None,
            )
        }
    })
    .await;
    let port = server.port;
    let config = Config::from_toml_str(&format!(
        r#"
        [service]
        allow_all_desktop_ids = true

        [ip]
        source = "connection"

        [[providers]]
        name = "bad"
        profile = "ichnaea"
        url = "http://127.0.0.1:{port}/bad"
        timeout_ms = 2000
        cache_ttl_secs = 60
        negative_cache_ttl_secs = 60

        [[providers]]
        name = "good"
        profile = "ichnaea"
        url = "http://127.0.0.1:{port}/good"
        timeout_ms = 2000
        cache_ttl_secs = 60
        priority = 1
        "#
    ))
    .unwrap();
    let engine = ProviderEngine::new(config);
    let location = engine.fetch().await.unwrap().location;
    assert_eq!(location.latitude, 12.3456);
    assert_eq!(location.longitude, 78.9012);
    assert_eq!(location.accuracy, 1234.0);

    let recorded = server.requests.lock().unwrap().clone();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0].path, "/bad");
    assert_eq!(recorded[0].method, "POST");
    assert_eq!(
        recorded[0].content_type.as_deref(),
        Some("application/json")
    );
    assert_eq!(recorded[0].body, r#"{"considerIp":true}"#);
    assert_eq!(recorded[1].path, "/good");

    // Second fetch uses the negative cache for `bad` and the positive cache
    // for `good`, so no additional HTTP requests are issued.
    let again = engine.fetch().await.unwrap().location;
    assert_eq!(again.latitude, 12.3456);
    assert_eq!(server.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn parses_arbitrary_json_with_jq_filter_and_reports_gmaps_errors() {
    let server = start_mock(|req| match req.path.as_str() {
        "/ipinfo" => (
            200,
            r#"{"loc":"12.3456,78.9012","city":"Example City"}"#.to_string(),
            None,
        ),
        "/gmaps-error" => (
            400,
            r#"{"error":{"code":400,"message":"bad","status":"INVALID_ARGUMENT"}}"#.to_string(),
            None,
        ),
        _ => (404, "{}".to_string(), None),
    })
    .await;
    let port = server.port;
    let config = Config::from_toml_str(&format!(
        r#"
        [service]
        allow_all_desktop_ids = true

        [ip]
        source = "connection"

        [[providers]]
        name = "ipinfo"
        url = "http://127.0.0.1:{port}/ipinfo"
        parser = "jq"
        filter = '{{lat: (.loc|split(",")[0]|tonumber), lng: (.loc|split(",")[1]|tonumber), accuracy: 5000}}'
        timeout_ms = 2000
        "#
    ))
    .unwrap();
    let engine = ProviderEngine::new(config);
    let location = engine.fetch().await.unwrap().location;
    assert_eq!(location.latitude, 12.3456);
    assert_eq!(location.accuracy, 5000.0);

    let bad_config = Config::from_toml_str(&format!(
        r#"
        [service]
        allow_all_desktop_ids = true

        [ip]
        source = "connection"

        [[providers]]
        name = "gmaps"
        profile = "gmaps"
        url = "http://127.0.0.1:{port}/gmaps-error"
        timeout_ms = 2000
        "#
    ))
    .unwrap();
    let bad_engine = ProviderEngine::new(bad_config);
    let err = bad_engine.fetch().await.unwrap_err();
    assert_eq!(err.kind(), "PROVIDER_API_ERROR");
    assert!(err.to_string().contains("INVALID_ARGUMENT"));
    assert!(err.to_string().contains("code=400"));
}

#[tokio::test]
async fn enforces_request_timeout_and_response_size_limit() {
    let server = start_mock(|req| {
        if req.path == "/slow" {
            (
                200,
                r#"{"location":{"lat":1.0,"lng":2.0}}"#.to_string(),
                Some(Duration::from_millis(300)),
            )
        } else {
            (200, "x".repeat(500), None)
        }
    })
    .await;
    let port = server.port;
    let slow_config = Config::from_toml_str(&format!(
        r#"
        [service]
        allow_all_desktop_ids = true
        [ip]
        source = "connection"
        [[providers]]
        name = "slow"
        profile = "ichnaea"
        url = "http://127.0.0.1:{port}/slow"
        timeout_ms = 60
        max_body_bytes = 100
        "#
    ))
    .unwrap();
    let slow_engine = ProviderEngine::new(slow_config);
    let err = slow_engine.fetch().await.unwrap_err();
    assert!(
        matches!(err.kind(), "PROVIDER_TIMEOUT" | "HTTP_ERROR"),
        "unexpected error: {err}"
    );

    let big_config = Config::from_toml_str(&format!(
        r#"
        [service]
        allow_all_desktop_ids = true
        [ip]
        source = "connection"
        [[providers]]
        name = "big"
        profile = "ichnaea"
        url = "http://127.0.0.1:{port}/big"
        timeout_ms = 2000
        max_body_bytes = 100
        "#
    ))
    .unwrap();
    let big_engine = ProviderEngine::new(big_config);
    let err = big_engine.fetch().await.unwrap_err();
    assert_eq!(err.kind(), "RESPONSE_TOO_LARGE");
}

#[tokio::test]
async fn redacts_provider_url_from_connection_errors() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);

    let config = Config::from_toml_str(&format!(
        r#"
        [service]
        allow_all_desktop_ids = true

        [ip]
        source = "connection"

        [secrets]
        secret = "super-secret"

        [[providers]]
        name = "redacted"
        profile = "ichnaea"
        url = "http://127.0.0.1:{port}/?key={{secret}}"
        timeout_ms = 2000
        "#
    ))
    .unwrap();
    let engine = ProviderEngine::new(config);
    let err = engine.fetch().await.unwrap_err();
    assert!(
        !err.to_string().contains("super-secret"),
        "error leaked secret: {err}"
    );
}

#[tokio::test]
async fn caches_timeout_errors_with_original_classification() {
    let server = start_mock(|req| {
        if req.path == "/slow" {
            (
                200,
                r#"{"location":{"lat":1.0,"lng":2.0}}"#.to_string(),
                Some(Duration::from_millis(300)),
            )
        } else {
            (404, "{}".to_string(), None)
        }
    })
    .await;
    let port = server.port;
    let config = Config::from_toml_str(&format!(
        r#"
        [service]
        allow_all_desktop_ids = true
        [ip]
        source = "connection"
        [[providers]]
        name = "slow"
        profile = "ichnaea"
        url = "http://127.0.0.1:{port}/slow"
        timeout_ms = 60
        negative_cache_ttl_secs = 60
        "#
    ))
    .unwrap();
    let engine = ProviderEngine::new(config);
    let first = engine.fetch().await.unwrap_err();
    assert_eq!(first.kind(), "PROVIDER_TIMEOUT");
    for _ in 0..50 {
        if server
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|req| req.path == "/slow")
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let second = engine.fetch().await.unwrap_err();
    assert_eq!(second.kind(), "PROVIDER_TIMEOUT");
    let count = server
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter(|req| req.path == "/slow")
        .count();
    assert_eq!(count, 1);
}

#[tokio::test]
async fn serves_last_good_as_stale_and_uses_retry_interval() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let count = Arc::new(AtomicUsize::new(0));
    let count_clone = count.clone();
    let server = start_mock(move |req| {
        if req.path == "/stale" {
            let n = count_clone.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                (
                    200,
                    r#"{"location":{"lat":12.3456,"lng":78.9012},"accuracy":1234}"#.to_string(),
                    None,
                )
            } else {
                (500, r#"{"error":"down"}"#.to_string(), None)
            }
        } else {
            (404, "{}".to_string(), None)
        }
    })
    .await;
    let port = server.port;
    let config = Config::from_toml_str(&format!(
        r#"
        [service]
        allow_all_desktop_ids = true
        refetch_interval_secs = 123
        [ip]
        source = "connection"
        [[providers]]
        name = "stale"
        profile = "ichnaea"
        url = "http://127.0.0.1:{port}/stale"
        timeout_ms = 2000
        cache_ttl_secs = 0
        negative_cache_ttl_secs = 0
        "#
    ))
    .unwrap();
    let engine = ProviderEngine::new(config);
    let first = engine.fetch().await.unwrap();
    assert!(first.fresh);
    let second = engine.fetch().await.unwrap();
    assert!(!second.fresh);
    assert_eq!(second.location.latitude, 12.3456);
    assert_eq!(second.location.longitude, 78.9012);
    assert_eq!(engine.retry_interval(), Duration::from_secs(123));
    assert_eq!(server.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn skips_mismatched_egress_endpoint_and_uses_next() {
    let server = start_mock(|req| {
        if req.path.starts_with("/loc") {
            (
                200,
                r#"{"location":{"lat":1.0,"lng":2.0}}"#.to_string(),
                None,
            )
        } else {
            (200, "8.8.8.8".to_string(), None)
        }
    })
    .await;
    let port = server.port;
    let config = Config::from_toml_str(&format!(
        r#"
        [service]
        allow_all_desktop_ids = true
        [ip]
        source = "egress"
        allow_private = false
        [ip.egress]
        timeout_ms = 2000
        endpoints_v4 = ["http://[::1]:1/", "http://127.0.0.1:{port}/"]
        [[providers]]
        name = "egress-provider"
        profile = "ichnaea"
        family = "ipv4"
        url = "http://127.0.0.1:{port}/loc?ip={{ip}}"
        timeout_ms = 2000
        "#
    ))
    .unwrap();
    let engine = ProviderEngine::new(config);
    let outcome = engine.fetch().await.unwrap();
    assert_eq!(outcome.location.latitude, 1.0);
    assert_eq!(outcome.location.longitude, 2.0);
    let recorded = server.requests.lock().unwrap().clone();
    assert_eq!(recorded.len(), 2);
    assert!(recorded.iter().any(|req| req.path == "/"));
    assert!(recorded.iter().any(|req| req.path == "/loc?ip=8.8.8.8"));
}

#[tokio::test]
async fn applies_configured_default_accuracy_to_provider_response() {
    let server = start_mock(|_req| {
        (
            200,
            r#"{"location":{"lat":1.0,"lng":2.0}}"#.to_string(),
            None,
        )
    })
    .await;
    let port = server.port;
    let config = Config::from_toml_str(&format!(
        r#"
        [service]
        allow_all_desktop_ids = true
        default_accuracy = 1234
        [ip]
        source = "connection"
        [[providers]]
        name = "acc"
        profile = "ichnaea"
        url = "http://127.0.0.1:{port}/acc"
        timeout_ms = 2000
        "#
    ))
    .unwrap();
    let engine = ProviderEngine::new(config);
    let outcome = engine.fetch().await.unwrap();
    assert_eq!(outcome.location.accuracy, 1234.0);
}

#[tokio::test]
async fn redacts_egress_endpoint_credentials_in_errors() {
    let server = start_mock(|_req| (500, "{}".to_string(), None)).await;
    let port = server.port;
    let config = Config::from_toml_str(&format!(
        r#"
        [service]
        allow_all_desktop_ids = true
        [ip]
        source = "egress"
        allow_private = false
        [ip.egress]
        timeout_ms = 2000
        endpoints_v4 = ["http://127.0.0.1:{port}/?key=leak-me"]
        [[providers]]
        name = "egress-provider"
        profile = "ichnaea"
        family = "ipv4"
        url = "http://127.0.0.1:{port}/?ip={{ip}}"
        timeout_ms = 2000
        "#
    ))
    .unwrap();
    let engine = ProviderEngine::new(config);
    let err = engine.fetch().await.unwrap_err();
    let text = err.to_string();
    assert!(!text.contains("leak-me"), "leaked credential in: {text}");
    assert!(text.contains("HTTP 500"), "missing status in: {text}");
}
