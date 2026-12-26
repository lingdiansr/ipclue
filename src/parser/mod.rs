pub mod gmaps;
pub mod ichnaea;
pub mod jq;

use serde_json::Value;

use crate::config::{ParserConfig, ProviderConfig};
use crate::error::{Error, Result};
use crate::types::ParsedLocation;

pub async fn parse_response(
    provider: &ProviderConfig,
    body: &[u8],
    default_accuracy: f64,
) -> Result<ParsedLocation> {
    if body.len() > provider.max_body_bytes {
        return Err(Error::ResponseTooLarge(format!(
            "{}: response {} bytes exceeds max_body_bytes {}",
            provider.name,
            body.len(),
            provider.max_body_bytes
        )));
    }
    match &provider.parser {
        ParserConfig::Ichnaea => ichnaea::parse(body, default_accuracy),
        ParserConfig::Gmaps => gmaps::parse(body, default_accuracy),
        ParserConfig::Jq { filter } => {
            // Validate the body as exactly one JSON document before handing it
            // to jq. serde_json rejects trailing non-whitespace content and
            // enforces its default recursion limit of 128.
            let value: Value = serde_json::from_slice(body).map_err(|e| {
                Error::Parse(format!(
                    "{}: response is not a single JSON document: {e}",
                    provider.name
                ))
            })?;
            jq::parse(filter, &value, provider.timeout, default_accuracy).await
        }
    }
}

/// Extract a safe error detail from a provider's structured error response.
pub fn parse_provider_error(provider: &ProviderConfig, body: &[u8]) -> Option<String> {
    if body.len() > provider.max_body_bytes {
        return None;
    }
    match &provider.parser {
        ParserConfig::Ichnaea => ichnaea::parse_error(body),
        ParserConfig::Gmaps => gmaps::parse_error(body),
        ParserConfig::Jq { .. } => None,
    }
}

/// Build a fixed provider error summary containing only a recognized HTTP
/// status code and a known Google API status token.
fn provider_error_detail(provider: &str, error: &serde_json::Value) -> String {
    let mut detail = format!("{provider} error");
    if let Some(code) = error.get("code").and_then(Value::as_u64)
        && (100..=599).contains(&code)
    {
        detail.push_str(&format!(" code={code}"));
    }
    if let Some(status) = error.get("status").and_then(Value::as_str)
        && matches!(
            status,
            "INVALID_ARGUMENT"
                | "UNAUTHENTICATED"
                | "PERMISSION_DENIED"
                | "NOT_FOUND"
                | "RESOURCE_EXHAUSTED"
                | "INTERNAL"
                | "UNAVAILABLE"
                | "DEADLINE_EXCEEDED"
        )
    {
        detail.push_str(&format!(" status={status}"));
    }
    detail
}

/// Validate that every runtime parser dependency is available. Called once at
/// service startup; only touches the runtime when a jq provider is configured.
pub async fn validate_runtime(config: &crate::config::Config) -> Result<()> {
    let filters: Vec<&crate::config::FilterSource> = config
        .providers
        .iter()
        .filter_map(|provider| match &provider.parser {
            ParserConfig::Jq { filter } => Some(filter),
            _ => None,
        })
        .collect();
    if filters.is_empty() {
        return Ok(());
    }
    jq::check_jq_version().await?;
    for filter in filters {
        jq::validate_filter(filter).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::parser::jq::jq_parse_calls_on_thread;

    fn test_config() -> Config {
        Config::from_toml_str(
            r#"
            [service]
            allow_all_desktop_ids = true
            [ip]
            source = "connection"
            [[providers]]
            name = "ichnaea"
            profile = "ichnaea"
            url = "http://127.0.0.1:1/ichnaea"
            priority = 0
            [[providers]]
            name = "gmaps"
            profile = "gmaps"
            url = "http://127.0.0.1:1/gmaps"
            priority = 1
            [[providers]]
            name = "jq"
            parser = "jq"
            filter = "."
            url = "http://127.0.0.1:1/jq"
            priority = 2
            "#,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn native_parsers_reject_invalid_and_do_not_call_jq() {
        let cfg = test_config();
        let provider = |name: &str| cfg.providers.iter().find(|p| p.name == name).unwrap();
        let ichnaea = provider("ichnaea");
        let gmaps = provider("gmaps");
        let jq_provider = provider("jq");

        let before = jq_parse_calls_on_thread();
        let body = br#"{"location":{"lat":12.3456,"lng":78.9012},"accuracy":1234}"#;
        let parsed = parse_response(ichnaea, body, ParsedLocation::DEFAULT_ACCURACY)
            .await
            .unwrap();
        assert!((parsed.latitude - 12.3456).abs() < 1e-9);
        let parsed = parse_response(gmaps, body, ParsedLocation::DEFAULT_ACCURACY)
            .await
            .unwrap();
        assert!((parsed.latitude - 12.3456).abs() < 1e-9);
        assert_eq!(jq_parse_calls_on_thread(), before);

        for provider in [ichnaea, gmaps] {
            for body in [b"".as_slice(), b"not json".as_slice()] {
                let err = parse_response(provider, body, ParsedLocation::DEFAULT_ACCURACY)
                    .await
                    .unwrap_err();
                assert_eq!(err.kind(), "PARSE_ERROR");
            }
        }
        assert_eq!(jq_parse_calls_on_thread(), before);

        let parsed = parse_response(
            jq_provider,
            br#"{"lat":1.0,"lng":2.0}"#,
            ParsedLocation::DEFAULT_ACCURACY,
        )
        .await
        .unwrap();
        assert_eq!(parsed.latitude, 1.0);
        assert_eq!(parsed.longitude, 2.0);
        assert_eq!(jq_parse_calls_on_thread(), before + 1);
    }

    #[tokio::test]
    async fn rejects_empty_non_json_trailing_and_deep_json_before_jq() {
        let cfg = test_config();
        let jq_provider = cfg.providers.iter().find(|p| p.name == "jq").unwrap();
        let deep = format!("{}0{}", "[".repeat(129), "]".repeat(129));
        let invalid = [
            Vec::new(),
            b"not json".to_vec(),
            br#"{"lat":1.0,"lng":2.0}{"x":1}"#.to_vec(),
            deep.into_bytes(),
        ];
        for body in invalid {
            let err = parse_response(jq_provider, &body, ParsedLocation::DEFAULT_ACCURACY)
                .await
                .unwrap_err();
            assert_eq!(
                err.kind(),
                "PARSE_ERROR",
                "body {:?}: {err}",
                String::from_utf8_lossy(&body)
            );
        }
        let parsed = parse_response(
            jq_provider,
            br#"{"lat":1.0,"lng":2.0}"#,
            ParsedLocation::DEFAULT_ACCURACY,
        )
        .await
        .unwrap();
        assert_eq!(parsed.latitude, 1.0);
        assert_eq!(parsed.longitude, 2.0);
    }

    #[test]
    fn provider_error_detail_emits_only_safe_code_and_status() {
        let cases = [
            (
                serde_json::json!({
                    "code": 400,
                    "status": "INVALID_ARGUMENT",
                    "message": "safe-summary-secret-marker"
                }),
                "gmaps error code=400 status=INVALID_ARGUMENT",
            ),
            (
                serde_json::json!({"code": 99, "status": "PERMISSION_DENIED"}),
                "gmaps error status=PERMISSION_DENIED",
            ),
            (
                serde_json::json!({"code": 600, "status": "UNKNOWN_STATUS"}),
                "gmaps error",
            ),
            (
                serde_json::json!({
                    "code": "400",
                    "status": "NOT_FOUND",
                    "details": {"nested": "safe-summary-secret-marker"}
                }),
                "gmaps error status=NOT_FOUND",
            ),
            (
                serde_json::json!({
                    "code": 400.0,
                    "status": "RESOURCE_EXHAUSTED"
                }),
                "gmaps error status=RESOURCE_EXHAUSTED",
            ),
            (
                serde_json::json!("string error safe-summary-secret-marker"),
                "gmaps error",
            ),
        ];
        for (error, expected) in cases {
            assert_eq!(provider_error_detail("gmaps", &error), expected);
        }
        for status in [
            "INVALID_ARGUMENT",
            "UNAUTHENTICATED",
            "PERMISSION_DENIED",
            "NOT_FOUND",
            "RESOURCE_EXHAUSTED",
            "INTERNAL",
            "UNAVAILABLE",
            "DEADLINE_EXCEEDED",
        ] {
            let error = serde_json::json!({"status": status});
            assert_eq!(
                provider_error_detail("ichnaea", &error),
                format!("ichnaea error status={status}")
            );
        }
    }

    #[tokio::test]
    async fn native_parsers_share_safe_summaries_and_serde_errors_drop_values() {
        let cfg = test_config();
        let provider = |name: &str| cfg.providers.iter().find(|p| p.name == name).unwrap();
        let ichnaea = provider("ichnaea");
        let gmaps = provider("gmaps");

        for (parser_name, provider) in [("ichnaea", ichnaea), ("gmaps", gmaps)] {
            let body = serde_json::json!({
                "error": {
                    "code": 400,
                    "status": "INVALID_ARGUMENT",
                    "message": format!("{parser_name}-summary-secret-marker"),
                    "nested": {"raw": "summary-secret-marker"}
                }
            })
            .to_string();
            let err = parse_response(provider, body.as_bytes(), ParsedLocation::DEFAULT_ACCURACY)
                .await
                .unwrap_err();
            assert_eq!(err.kind(), "PROVIDER_API_ERROR");
            let text = err.to_string();
            assert!(
                text.contains(&format!(
                    "{parser_name} error code=400 status=INVALID_ARGUMENT"
                )),
                "unexpected summary for {parser_name}: {text}"
            );
            assert!(!text.contains("summary-secret-marker"), "{text}");
            assert_eq!(
                parse_provider_error(provider, body.as_bytes()),
                Some(format!(
                    "{parser_name} error code=400 status=INVALID_ARGUMENT"
                ))
            );
            assert_eq!(
                parse_provider_error(provider, br#"{"accuracy":100}"#),
                Some(format!("{parser_name} response missing location"))
            );

            let bad_type = serde_json::json!({
                "location": {"lat": "serde-secret-marker", "lng": 2.0}
            })
            .to_string();
            let err = parse_response(
                provider,
                bad_type.as_bytes(),
                ParsedLocation::DEFAULT_ACCURACY,
            )
            .await
            .unwrap_err();
            assert_eq!(err.kind(), "PARSE_ERROR");
            let text = err.to_string();
            assert!(
                text.contains(&format!(
                    "{parser_name} response JSON error at line 1 column "
                )),
                "unexpected serde error: {text}"
            );
            assert!(!text.contains("serde-secret-marker"), "{text}");
        }
    }
}
