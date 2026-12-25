use std::collections::{HashMap, HashSet};

use crate::error::{Error, Result};

enum Segment {
    Literal(String),
    Var(String),
}

fn parse_segments(input: &str, secret_names: &HashSet<String>) -> Result<Vec<Segment>> {
    let mut segments = Vec::new();
    let mut literal = String::new();
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '{' {
            literal.push(ch);
            continue;
        }
        // Only `{identifier}` is a template variable. Other braces (JSON
        // object literals, nested braces, escaped text) are literal so JSON
        // request bodies can be written normally in TOML.
        let look = chars.clone();
        let mut name = String::new();
        let mut closed = false;
        for next in look {
            if next == '}' {
                closed = true;
                break;
            }
            if next == '{' {
                break;
            }
            name.push(next);
        }
        if closed && !name.is_empty() && name.chars().all(is_var_char) {
            // Consume the name and its closing brace from the real iterator.
            for _ in 0..=name.chars().count() {
                chars.next();
            }
            if name != "ip"
                && name != "egress_ip_family"
                && name != "geolocation_family"
                && !secret_names.contains(&name)
            {
                return Err(Error::Config(format!(
                    "unknown template variable {{{name}}} in {input:?}"
                )));
            }
            if !literal.is_empty() {
                segments.push(Segment::Literal(std::mem::take(&mut literal)));
            }
            segments.push(Segment::Var(name));
        } else if !closed && !name.is_empty() && name.chars().all(is_var_char) {
            return Err(Error::Config(format!(
                "unterminated template variable in {input:?}"
            )));
        } else {
            literal.push('{');
        }
    }
    if !literal.is_empty() {
        segments.push(Segment::Literal(literal));
    }
    Ok(segments)
}

fn is_var_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// Validate a `{name}` template without rendering it.
///
/// Allowed variables are `ip`, `egress_ip_family`, `geolocation_family`, and
/// names declared under `[secrets]`.
/// Braces that do not wrap a bare identifier are literal, which keeps JSON
/// request bodies such as `{"considerIp":true}` valid in templates.
pub fn validate_template(input: &str, secret_names: &HashSet<String>) -> Result<()> {
    parse_segments(input, secret_names).map(|_| ())
}

/// Return the set of variables referenced by a validated template.
pub fn template_variables(input: &str, secret_names: &HashSet<String>) -> Result<HashSet<String>> {
    let mut vars = HashSet::new();
    for segment in parse_segments(input, secret_names)? {
        if let Segment::Var(name) = segment {
            vars.insert(name);
        }
    }
    Ok(vars)
}

/// Render a validated template.
///
/// When `encode_secrets` is true, secret values are percent-encoded (URL
/// component safe); `{ip}`, `{egress_ip_family}`, `{geolocation_family}` are
/// inserted verbatim after the caller has validated them.
pub fn render_template(
    input: &str,
    vars: &HashMap<String, String>,
    secret_names: &HashSet<String>,
    encode_secrets: bool,
) -> Result<String> {
    let mut out = String::with_capacity(input.len());
    for segment in parse_segments(input, secret_names)? {
        match segment {
            Segment::Literal(text) => out.push_str(&text),
            Segment::Var(name) => {
                let value = vars.get(&name).ok_or_else(|| {
                    Error::Config(format!(
                        "template variable {{{name}}} has no value in this context"
                    ))
                })?;
                if encode_secrets && secret_names.contains(&name) {
                    out.push_str(&percent_encode_component(value));
                } else {
                    out.push_str(value);
                }
            }
        }
    }
    Ok(out)
}

/// Render a validated template for a JSON string value context.
///
/// Variable values are escaped as JSON string content (without the surrounding
/// quotes), while literal template text is emitted verbatim.
pub fn render_template_json(
    input: &str,
    vars: &HashMap<String, String>,
    secret_names: &HashSet<String>,
) -> Result<String> {
    let mut out = String::with_capacity(input.len());
    for segment in parse_segments(input, secret_names)? {
        match segment {
            Segment::Literal(text) => out.push_str(&text),
            Segment::Var(name) => {
                let value = vars.get(&name).ok_or_else(|| {
                    Error::Config(format!(
                        "template variable {{{name}}} has no value in this context"
                    ))
                })?;
                let encoded = serde_json::to_string(value).map_err(|e| {
                    Error::Config(format!("encode template variable {{{name}}} as JSON: {e}"))
                })?;
                out.push_str(&encoded[1..encoded.len() - 1]);
            }
        }
    }
    Ok(out)
}

fn percent_encode_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        let unreserved = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~');
        if unreserved {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secrets() -> HashSet<String> {
        HashSet::from(["api_key".to_string()])
    }

    #[test]
    fn validates_known_variables_and_literal_json_braces() {
        validate_template(
            "https://example.test/{ip}/{egress_ip_family}?g={geolocation_family}&k={api_key}",
            &secrets(),
        )
        .unwrap();
        validate_template(r#"{"considerIp":true,"key":"{api_key}"}"#, &secrets()).unwrap();
        validate_template(r#"{"nested":{"a":1}}"#, &secrets()).unwrap();
        assert!(validate_template("https://example.test/{family}", &secrets()).is_err());

        assert_eq!(
            render_template(
                r#"a={"x":1}&b={api_key}&ip={ip}&e={egress_ip_family}&g={geolocation_family}"#,
                &HashMap::from([
                    ("api_key".to_string(), "a b/c".to_string()),
                    ("ip".to_string(), "2001:db8::1".to_string()),
                    ("egress_ip_family".to_string(), "ipv6".to_string()),
                    ("geolocation_family".to_string(), "ipv4".to_string()),
                ]),
                &secrets(),
                true
            )
            .unwrap(),
            r#"a={"x":1}&b=a%20b%2Fc&ip=2001:db8::1&e=ipv6&g=ipv4"#
        );
        assert_eq!(
            render_template(
                r#"{"considerIp":true,"key":"{api_key}"}"#,
                &HashMap::from([("api_key".to_string(), "abc".to_string())]),
                &secrets(),
                false
            )
            .unwrap(),
            r#"{"considerIp":true,"key":"abc"}"#
        );
    }

    #[test]
    fn renders_json_body_values_with_escaped_strings() {
        let vars = HashMap::from([
            ("api_key".to_string(), "a\"b\\c".to_string()),
            ("ip".to_string(), "2001:db8::1".to_string()),
        ]);
        let rendered =
            render_template_json(r#"{"key":"{api_key}","ip":"{ip}"}"#, &vars, &secrets()).unwrap();
        let value: serde_json::Value = serde_json::from_str(&rendered).unwrap();
        assert_eq!(value["key"].as_str(), Some("a\"b\\c"));
        assert_eq!(value["ip"].as_str(), Some("2001:db8::1"));
    }

    #[test]
    fn rejects_unknown_and_malformed_variables() {
        assert!(validate_template("https://x/{secret}", &secrets()).is_err());
        assert!(validate_template("https://x/{unterminated", &secrets()).is_err());
        assert!(validate_template("https://x/}", &secrets()).is_ok());
        let vars = template_variables("https://x/{ip}?k={api_key}", &secrets()).unwrap();
        assert!(vars.contains("ip"));
        assert!(vars.contains("api_key"));
        assert_eq!(vars.len(), 2);
    }
}
