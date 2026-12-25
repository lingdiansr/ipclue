use serde::Deserialize;

use crate::error::{Error, Result, truncate_utf8};
use crate::types::ParsedLocation;

#[derive(Debug, Deserialize)]
struct Envelope {
    location: Option<LatLng>,
    accuracy: Option<f64>,
    timestamp: Option<u64>,
    description: Option<String>,
    error: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct LatLng {
    lat: f64,
    lng: f64,
}

pub fn parse(body: &[u8], default_accuracy: f64) -> Result<ParsedLocation> {
    let envelope: Envelope =
        serde_json::from_slice(body).map_err(|e| Error::Parse(format!("ichnaea response: {e}")))?;
    if let Some(error) = envelope.error {
        return Err(Error::ProviderApi(format!(
            "ichnaea error: {}",
            compact_value(&error)
        )));
    }
    let location = envelope
        .location
        .ok_or_else(|| Error::Parse("ichnaea response missing location".to_string()))?;
    ParsedLocation::build(
        location.lat,
        location.lng,
        envelope.accuracy,
        envelope.timestamp,
        envelope.description,
        default_accuracy,
    )
}

pub fn parse_error(body: &[u8]) -> Option<String> {
    let envelope: Envelope = serde_json::from_slice(body).ok()?;
    if let Some(error) = envelope.error {
        Some(format!("ichnaea error: {}", compact_value(&error)))
    } else if envelope.location.is_none() {
        Some("ichnaea response missing location".to_string())
    } else {
        None
    }
}

fn compact_value(value: &serde_json::Value) -> String {
    let text = value.to_string();
    if text.len() > 200 {
        format!("{}…", truncate_utf8(&text, 200))
    } else {
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_response_and_defaults_accuracy() {
        let loc = parse(
            br#"{"location":{"lat":12.3456,"lng":78.9012}}"#,
            ParsedLocation::DEFAULT_ACCURACY,
        )
        .unwrap();
        assert_eq!(loc.latitude, 12.3456);
        assert_eq!(loc.longitude, 78.9012);
        assert_eq!(loc.accuracy, ParsedLocation::DEFAULT_ACCURACY);

        let loc = parse(
            br#"{"location":{"lat":-27.47,"lng":153.01},"accuracy":5000,"extra":true}"#,
            ParsedLocation::DEFAULT_ACCURACY,
        )
        .unwrap();
        assert_eq!(loc.accuracy, 5000.0);
    }

    #[test]
    fn rejects_error_missing_location_and_non_numeric_fields() {
        let err = parse(
            br#"{"error":"invalid ip"}"#,
            ParsedLocation::DEFAULT_ACCURACY,
        )
        .unwrap_err();
        assert_eq!(err.kind(), "PROVIDER_API_ERROR");
        let err = parse(br#"{"accuracy":100}"#, ParsedLocation::DEFAULT_ACCURACY).unwrap_err();
        assert_eq!(err.kind(), "PARSE_ERROR");
        let err = parse(
            br#"{"location":{"lat":"22.5","lng":113.9}}"#,
            ParsedLocation::DEFAULT_ACCURACY,
        )
        .unwrap_err();
        assert_eq!(err.kind(), "PARSE_ERROR");
        let err = parse(
            br#"{"location":{"lat":91.0,"lng":113.9}}"#,
            ParsedLocation::DEFAULT_ACCURACY,
        )
        .unwrap_err();
        assert_eq!(err.kind(), "OUTPUT_INVALID");
    }

    #[test]
    fn handles_unicode_error_and_timestamp_range() {
        let message = format!("a{}", "é".repeat(100));
        let body = serde_json::json!({"error": message}).to_string();
        let err = parse(body.as_bytes(), ParsedLocation::DEFAULT_ACCURACY).unwrap_err();
        assert_eq!(err.kind(), "PROVIDER_API_ERROR");

        let err = parse(
            br#"{"location":{"lat":1.0,"lng":2.0},"timestamp":18446744073709551615}"#,
            ParsedLocation::DEFAULT_ACCURACY,
        )
        .unwrap_err();
        assert_eq!(err.kind(), "OUTPUT_INVALID");
    }

    #[test]
    fn uses_configured_default_accuracy() {
        let loc = parse(br#"{"location":{"lat":1.0,"lng":2.0}}"#, 1234.0).unwrap();
        assert_eq!(loc.accuracy, 1234.0);
    }
}
