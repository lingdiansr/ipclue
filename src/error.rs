use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    Config(String),
    NotAuthorized(String),
    IpSource(String),
    Http(String),
    ResponseTooLarge(String),
    Parse(String),
    OutputInvalid(String),
    ProviderApi(String),
    Timeout(String),
    Unsupported(String),
    Io(String),
}

impl Error {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Config(_) => "CONFIG_INVALID",
            Self::NotAuthorized(_) => "NOT_AUTHORIZED",
            Self::IpSource(_) => "IP_SOURCE_UNAVAILABLE",
            Self::Http(_) => "HTTP_ERROR",
            Self::ResponseTooLarge(_) => "RESPONSE_TOO_LARGE",
            Self::Parse(_) => "PARSE_ERROR",
            Self::OutputInvalid(_) => "OUTPUT_INVALID",
            Self::ProviderApi(_) => "PROVIDER_API_ERROR",
            Self::Timeout(_) => "PROVIDER_TIMEOUT",
            Self::Unsupported(_) => "UNSUPPORTED",
            Self::Io(_) => "IO_ERROR",
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let msg = match self {
            Self::Config(m)
            | Self::NotAuthorized(m)
            | Self::IpSource(m)
            | Self::Http(m)
            | Self::ResponseTooLarge(m)
            | Self::Parse(m)
            | Self::OutputInvalid(m)
            | Self::ProviderApi(m)
            | Self::Timeout(m)
            | Self::Unsupported(m)
            | Self::Io(m) => m,
        };
        write!(f, "{}: {}", self.kind(), msg)
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value.to_string())
    }
}

impl From<reqwest::Error> for Error {
    fn from(value: reqwest::Error) -> Self {
        let timeout = value.is_timeout();
        let msg = value.without_url().to_string();
        if timeout {
            Self::Timeout(msg)
        } else {
            Self::Http(msg)
        }
    }
}

/// Return at most `max_bytes` of `text`, backing off to a UTF-8 character
/// boundary so the result never splits a codepoint.
pub fn truncate_utf8(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_utf8_never_splits_codepoints() {
        let text = format!("a{}", "é".repeat(100));
        let truncated = truncate_utf8(&text, 160);
        assert!(truncated.len() <= 160);
        assert!(truncated.starts_with('a'));
        assert!(truncated.chars().all(|c| c == 'a' || c == 'é'));
    }
}
