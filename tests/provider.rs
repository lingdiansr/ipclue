mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{RawResponse, start_mock, start_mock_headers, start_mock_on};
use ipclue::config::Config;
use ipclue::provider::ProviderEngine;
use tokio::net::TcpListener;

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
        ignored_interfaces = ["*"]
        [ip.egress]
        timeout_ms = 2000
        endpoints_v4 = ["http://[::1]:1/", "http://127.0.0.1:{port}/"]
        [[providers]]
        name = "egress-provider"
        profile = "ichnaea"
        egress_ip_family = "ipv4"
        geolocation_family = "ipv4"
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
async fn split_families_route_lookup_and_geolocation_independently() {
    let egress = start_mock_on("[::1]:0", |_req| RawResponse {
        status: 200,
        headers: vec![("Content-Type".to_string(), "text/plain".to_string())],
        body: "2001:4860:4860::8888".to_string(),
        delay: None,
    })
    .await;
    let geolocation = start_mock(|_req| {
        (
            200,
            r#"{"location":{"lat":23.4567,"lng":89.0123},"accuracy":5000}"#.to_string(),
            None,
        )
    })
    .await;
    let egress_port = egress.port;
    let geo_port = geolocation.port;
    let toml = format!(
        r#"
        [service]
        allow_all_desktop_ids = true
        [ip]
        source = "egress"
        egress_ip_family = "ipv6"
        geolocation_family = "ipv4"
        ignored_interfaces = ["*"]
        [ip.egress]
        timeout_ms = 2000
        endpoints_v4 = []
        endpoints_v6 = ["http://[::1]:{egress_port}/"]
        [[providers]]
        name = "split"
        profile = "ichnaea"
        url = "http://127.0.0.1:{geo_port}/loc"
        method = "POST"
        body = '{{"ip":"{{ip}}"}}'
        egress_ip_family = "ipv6"
        geolocation_family = "ipv4"
        source = "egress"
        timeout_ms = 2000
        "#
    );
    let engine = ProviderEngine::new(Config::from_toml_str(&toml).unwrap());
    let outcome = engine.fetch().await.unwrap();
    assert_eq!(outcome.location.latitude, 23.4567);
    assert_eq!(outcome.location.longitude, 89.0123);
    assert_eq!(egress.requests.lock().unwrap().len(), 1);
    let geo_requests = geolocation.requests.lock().unwrap().clone();
    assert_eq!(geo_requests.len(), 1);
    assert_eq!(geo_requests[0].body, r#"{"ip":"2001:4860:4860::8888"}"#);

    let bad_toml = toml.replace(
        "geolocation_family = \"ipv4\"",
        "geolocation_family = \"ipv6\"",
    );
    let engine = ProviderEngine::new(Config::from_toml_str(&bad_toml).unwrap());
    let err = engine.fetch().await.unwrap_err();
    assert_eq!(err.kind(), "HTTP_ERROR");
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
        ignored_interfaces = ["*"]
        [ip.egress]
        timeout_ms = 2000
        endpoints_v4 = ["http://127.0.0.1:{port}/?key=leak-me"]
        [[providers]]
        name = "egress-provider"
        profile = "ichnaea"
        egress_ip_family = "ipv4"
        geolocation_family = "ipv4"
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

#[tokio::test]
async fn cache_ttl_expires_and_refetches() {
    let server = start_mock(|_req| {
        (
            200,
            r#"{"location":{"lat":12.3456,"lng":78.9012},"accuracy":1234}"#.to_string(),
            None,
        )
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
        name = "cached"
        profile = "ichnaea"
        url = "http://127.0.0.1:{port}/cached"
        timeout_ms = 2000
        cache_ttl_secs = 1
        "#
    ))
    .unwrap();
    let engine = ProviderEngine::new(config);

    let first = engine.fetch().await.unwrap().location;
    assert_eq!(first.latitude, 12.3456);
    assert_eq!(server.requests.lock().unwrap().len(), 1);

    let second = engine.fetch().await.unwrap().location;
    assert_eq!(second.latitude, first.latitude);
    assert_eq!(second.longitude, first.longitude);
    assert_eq!(server.requests.lock().unwrap().len(), 1);

    tokio::time::sleep(Duration::from_millis(1100)).await;
    let third = engine.fetch().await.unwrap().location;
    assert_eq!(third.latitude, first.latitude);
    assert_eq!(third.longitude, first.longitude);
    assert_eq!(server.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn negative_cache_expires_and_allows_retry() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_clone = calls.clone();
    let server = start_mock(move |_req| {
        let n = calls_clone.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            (500, r#"{"error":"down"}"#.to_string(), None)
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
        name = "retry"
        profile = "ichnaea"
        url = "http://127.0.0.1:{port}/retry"
        timeout_ms = 2000
        cache_ttl_secs = 0
        negative_cache_ttl_secs = 1
        "#
    ))
    .unwrap();
    let engine = ProviderEngine::new(config);

    assert!(engine.fetch().await.is_err());
    assert_eq!(server.requests.lock().unwrap().len(), 1);
    assert!(engine.fetch().await.is_err());
    assert_eq!(server.requests.lock().unwrap().len(), 1);

    tokio::time::sleep(Duration::from_millis(1100)).await;
    let location = engine.fetch().await.unwrap().location;
    assert_eq!(location.latitude, 12.3456);
    assert_eq!(location.longitude, 78.9012);
    assert_eq!(server.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn single_flight_merges_concurrent_fetches() {
    let server = start_mock(|_req| {
        (
            200,
            r#"{"location":{"lat":1.0,"lng":2.0},"accuracy":1234}"#.to_string(),
            Some(Duration::from_millis(200)),
        )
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
        name = "shared"
        profile = "ichnaea"
        url = "http://127.0.0.1:{port}/shared"
        timeout_ms = 2000
        cache_ttl_secs = 60
        "#
    ))
    .unwrap();
    let engine = ProviderEngine::new(config);

    let (a, b) = tokio::join!(engine.fetch(), engine.fetch());
    let a = a.unwrap().location;
    let b = b.unwrap().location;
    assert_eq!(a.latitude, 1.0);
    assert_eq!(a.longitude, 2.0);
    assert_eq!(b.latitude, a.latitude);
    assert_eq!(b.longitude, a.longitude);
    assert_eq!(server.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn stale_result_expires_after_max_stale_secs() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_clone = calls.clone();
    let server = start_mock(move |_req| {
        let n = calls_clone.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            (
                200,
                r#"{"location":{"lat":12.3456,"lng":78.9012},"accuracy":1234}"#.to_string(),
                None,
            )
        } else {
            (500, r#"{"error":"down"}"#.to_string(), None)
        }
    })
    .await;
    let port = server.port;
    let config = Config::from_toml_str(&format!(
        r#"
        [service]
        allow_all_desktop_ids = true
        max_stale_secs = 1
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
    assert_eq!(first.location.latitude, 12.3456);

    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert!(engine.fetch().await.is_err());
    assert_eq!(server.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn rejects_redirect_loops() {
    use std::sync::atomic::{AtomicU16, Ordering};

    let port_slot = Arc::new(AtomicU16::new(0));
    let port_clone = port_slot.clone();
    let server = start_mock_headers(move |_req| {
        let port = port_clone.load(Ordering::SeqCst);
        RawResponse {
            status: 302,
            headers: vec![(
                "Location".to_string(),
                format!("http://127.0.0.1:{port}/loop"),
            )],
            body: String::new(),
            delay: None,
        }
    })
    .await;
    let port = server.port;
    port_slot.store(port, Ordering::SeqCst);
    let config = Config::from_toml_str(&format!(
        r#"
        [service]
        allow_all_desktop_ids = true
        [ip]
        source = "connection"
        [[providers]]
        name = "redirect"
        profile = "ichnaea"
        url = "http://127.0.0.1:{port}/loop"
        timeout_ms = 2000
        max_redirects = 2
        "#
    ))
    .unwrap();
    let engine = ProviderEngine::new(config);
    let err = engine.fetch().await.unwrap_err();
    assert_eq!(err.kind(), "HTTP_ERROR");
    assert_eq!(server.requests.lock().unwrap().len(), 3);
    assert!(
        server
            .requests
            .lock()
            .unwrap()
            .iter()
            .all(|req| req.path == "/loop")
    );
}

#[tokio::test]
async fn fails_on_tls_handshake_error() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            drop(stream);
        }
    });
    let config = Config::from_toml_str(&format!(
        r#"
        [service]
        allow_all_desktop_ids = true
        [ip]
        source = "connection"
        [[providers]]
        name = "tls"
        profile = "ichnaea"
        url = "https://127.0.0.1:{port}/secure"
        timeout_ms = 2000
        "#
    ))
    .unwrap();
    let engine = ProviderEngine::new(config);
    let err = engine.fetch().await.unwrap_err();
    assert_eq!(err.kind(), "HTTP_ERROR");
    let text = err.to_string();
    assert!(!text.contains("127.0.0.1"), "error leaked URL host: {text}");
    assert!(!text.contains("/secure"), "error leaked URL path: {text}");
}

#[test]
fn provider_log_redaction_flow() {
    if std::env::var("IPCLUE_LOG_CHILD").ok().as_deref() == Some("1") {
        return;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "provider_log_redaction_child", "--nocapture"])
        .env("IPCLUE_LOG_CHILD", "1")
        .output()
        .expect("run provider log redaction child");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "child failed: stdout={stdout} stderr={stderr}"
    );
    let combined = format!("{stdout}{stderr}");
    for forbidden in [
        "top-secret-value",
        "header-secret-value",
        "body-sensitive-value",
    ] {
        assert!(
            !combined.contains(forbidden),
            "log leaked {forbidden}: {combined}"
        );
    }
    assert!(
        combined.contains("ipclue: provider log-redaction failed:"),
        "missing provider failure log: {combined}"
    );
    assert!(
        combined.contains("HTTP status 500"),
        "missing HTTP status log: {combined}"
    );
}

#[tokio::test]
async fn provider_log_redaction_child() {
    if std::env::var("IPCLUE_LOG_CHILD").ok().as_deref() != Some("1") {
        return;
    }
    let server =
        start_mock(|_req| (500, r#"{"error":"body-sensitive-value"}"#.to_string(), None)).await;
    let port = server.port;
    let config = Config::from_toml_str(&format!(
        r#"
        [service]
        allow_all_desktop_ids = true
        [ip]
        source = "connection"
        [secrets]
        api = "top-secret-value"
        [[providers]]
        name = "log-redaction"
        parser = "jq"
        filter = "."
        url = "http://127.0.0.1:{port}/fail?key={{api}}"
        timeout_ms = 2000
        headers = {{ Authorization = "Bearer header-secret-value" }}
        "#
    ))
    .unwrap();
    let engine = ProviderEngine::new(config);
    let err = engine.fetch().await.unwrap_err();
    let text = err.to_string();
    for forbidden in [
        "top-secret-value",
        "header-secret-value",
        "body-sensitive-value",
    ] {
        assert!(
            !text.contains(forbidden),
            "error leaked {forbidden}: {text}"
        );
    }
    assert!(text.contains("HTTP status 500"), "missing status: {text}");
}
