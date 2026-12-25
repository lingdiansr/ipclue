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
        ParserConfig::Jq { engine, filter } => {
            // Validate the body as exactly one JSON document before handing it
            // to jq. serde_json rejects trailing non-whitespace content and
            // enforces its default recursion limit of 128.
            let value: Value = serde_json::from_slice(body).map_err(|e| {
                Error::Parse(format!(
                    "{}: response is not a single JSON document: {e}",
                    provider.name
                ))
            })?;
            jq::parse(*engine, filter, &value, provider.timeout, default_accuracy).await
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

/// Validate that every runtime parser dependency is available. Called once at
/// service startup; only touches the runtime when a jq provider is configured.
pub async fn validate_runtime(config: &crate::config::Config) -> Result<()> {
    let filters: Vec<&crate::config::FilterSource> = config
        .providers
        .iter()
        .filter_map(|provider| match &provider.parser {
            ParserConfig::Jq { filter, .. } => Some(filter),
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
