use serde::Deserialize;

use crate::error::{Error, Result, truncate_utf8};
use crate::types::ParsedLocation;

#[derive(Debug, Deserialize)]
struct Envelope {
    location: Option<LatLng>,
    accuracy: Option<f64>,
    timestamp: Option<u64>,
    description: Option<String>,
    error: Option<GoogleError>,
}

#[derive(Debug, Deserialize)]
struct LatLng {
    lat: f64,
    lng: f64,
}

#[derive(Debug, Deserialize)]
struct GoogleError {
    code: Option<serde_json::Value>,
    message: Option<String>,
    status: Option<String>,
}

impl GoogleError {
    fn compact(&self) -> String {
        let mut parts = Vec::new();
        if let Some(status) = &self.status {
            parts.push(format!("status={status}"));
        }
        if let Some(code) = &self.code {
            parts.push(format!("code={code}"));
        }
        if let Some(message) = &self.message {
            let message = if message.len() > 160 {
                format!("{}…", truncate_utf8(message, 160))
            } else {
                message.clone()
            };
            parts.push(format!("message={message}"));
        }
        parts.join(" ")
    }
}

pub fn parse(body: &[u8], default_accuracy: f64) -> Result<ParsedLocation> {
    let envelope: Envelope =
        serde_json::from_slice(body).map_err(|e| Error::Parse(format!("gmaps response: {e}")))?;
    if let Some(error) = envelope.error {
        return Err(Error::ProviderApi(format!(
            "gmaps error: {}",
            error.compact()
        )));
    }
    let location = envelope
        .location
        .ok_or_else(|| Error::Parse("gmaps response missing location".to_string()))?;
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
        Some(format!("gmaps error: {}", error.compact()))
    } else if envelope.location.is_none() {
        Some("gmaps response missing location".to_string())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_google_location_and_error_objects() {
        let loc = parse(
            br#"{"location":{"lat":12.3456,"lng":78.9012},"accuracy":1200}"#,
            ParsedLocation::DEFAULT_ACCURACY,
        )
        .unwrap();
        assert_eq!(loc.latitude, 12.3456);
        assert_eq!(loc.accuracy, 1200.0);

        let err = parse(
            br#"{"error":{"code":400,"message":"bad request","status":"INVALID_ARGUMENT"}}"#,
            ParsedLocation::DEFAULT_ACCURACY,
        )
        .unwrap_err();
        assert_eq!(err.kind(), "PROVIDER_API_ERROR");
        assert!(err.to_string().contains("INVALID_ARGUMENT"));
        assert!(err.to_string().contains("code=400"));
    }

    #[test]
    fn rejects_missing_location_invalid_accuracy_and_ranges() {
        assert_eq!(
            parse(br#"{"accuracy":100}"#, ParsedLocation::DEFAULT_ACCURACY)
                .unwrap_err()
                .kind(),
            "PARSE_ERROR"
        );
        assert_eq!(
            parse(
                br#"{"location":{"lat":1.0,"lng":2.0},"accuracy":-1}"#,
                ParsedLocation::DEFAULT_ACCURACY
            )
            .unwrap_err()
            .kind(),
            "OUTPUT_INVALID"
        );
        assert_eq!(
            parse(
                br#"{"location":{"lat":1.0,"lng":181.0}}"#,
                ParsedLocation::DEFAULT_ACCURACY
            )
            .unwrap_err()
            .kind(),
            "OUTPUT_INVALID"
        );
    }

    #[test]
    fn handles_unicode_error_and_configured_default_accuracy() {
        let message = format!("a{}", "é".repeat(100));
        let body = serde_json::json!({"error": {"message": message}}).to_string();
        let err = parse(body.as_bytes(), ParsedLocation::DEFAULT_ACCURACY).unwrap_err();
        assert_eq!(err.kind(), "PROVIDER_API_ERROR");

        let loc = parse(br#"{"location":{"lat":1.0,"lng":2.0}}"#, 1234.0).unwrap();
        assert_eq!(loc.accuracy, 1234.0);
    }
}
