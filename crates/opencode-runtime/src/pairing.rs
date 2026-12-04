//! Pure server address and pairing-link parsers (Desktop's `servers/connect/pairing.ts`,
//! `normalizeServerUrl`): what the Add server / Edit server form accepts, without network I/O.

use opencode_client_core::server::{pairing, url};

/// `normalizeServerUrl`: trimmed, `http://` when it names no scheme, no trailing slashes.
pub fn normalize(input: &str) -> Option<String> {
    url::normalize_server_url(input)
}

/// `serverAddress`: an `http(s)` address without credentials, query or fragment, normalized.
pub fn server_address(value: &str) -> Option<String> {
    let normalized = url::normalize_server_url(value)?;
    if normalized.contains('#')
        || normalized.contains('?')
        || normalized.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }
    let scheme_end = normalized.find("://")? + 3;
    let origin = match normalized[scheme_end..].find('/') {
        Some(idx) => &normalized[..scheme_end + idx],
        None => &normalized,
    };
    url::normalize_origin(origin).ok()?;
    Some(normalized)
}

/// `bareServerAddress`: a server address typed where a pairing link was expected. A host with no
/// path, so a bare code or a cut-off link is not mistaken for a server.
pub fn bare_server_address(value: &str) -> Option<String> {
    url::bare_server_address(value)
}

/// A pairing link's code and every address it names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    pub urls: Vec<String>,
    pub code: String,
    pub name: Option<String>,
}

/// `pairingLink`: `opencode pair`'s `<server>/auth/connect/<code>` link, its QR code's
/// `{"code","urls"}` JSON, `https://opencode.ai/pair#...` pair-page URL, or `opencode://pair`
/// deep link.
pub fn pairing_link(value: &str) -> Option<Link> {
    pairing::parse_pairing_link(value)
        .ok()
        .map(|parsed| Link { urls: parsed.urls, code: parsed.code, name: parsed.name })
}

/// `legacyPairingLink`: servers before one-time links paired with `/connect#<credentials>` or
/// `/connect?data=<credentials>`.
pub fn legacy_pairing_link(value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let (base, hash) = trimmed.split_once('#').unwrap_or((trimmed, ""));
    let (without_query, query) = base.split_once('?').unwrap_or((base, ""));
    let Some((scheme, rest)) = without_query.split_once("://") else {
        return false;
    };
    if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")) {
        return false;
    }
    let Some((authority, path)) = rest.split_once('/') else {
        return false;
    };
    if path != "connect" {
        return false;
    }
    if url::normalize_origin(&format!("{scheme}://{authority}")).is_err() {
        return false;
    }
    !hash.is_empty() || query.split('&').any(|kv| kv == "data" || kv.starts_with("data="))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_and_server_address() {
        assert_eq!(normalize("  localhost:4096/// "), Some("http://localhost:4096".to_owned()));
        assert_eq!(normalize("https://example.com/sub/"), Some("https://example.com/sub".to_owned()));
        assert_eq!(normalize(""), None);

        assert_eq!(server_address("localhost:4096/"), Some("http://localhost:4096".to_owned()));
        assert_eq!(server_address("https://example.com/sub/"), Some("https://example.com/sub".to_owned()));
        assert_eq!(server_address("ftp://example.com"), None);
        assert_eq!(server_address("http://user:pass@example.com"), None);
        assert_eq!(server_address("http://example.com?a=1"), None);
        assert_eq!(server_address("http://example.com#frag"), None);
    }

    #[test]
    fn bare_server_address_cases() {
        assert_eq!(bare_server_address("localhost"), Some("http://localhost".to_owned()));
        assert_eq!(bare_server_address("mybox.ts.net"), Some("http://mybox.ts.net".to_owned()));
        assert_eq!(bare_server_address("[::1]:4096"), Some("http://[::1]:4096".to_owned()));
        assert_eq!(bare_server_address("pairing-code"), None);
        assert_eq!(bare_server_address("example.com/path"), None);
    }

    #[test]
    fn pairing_link_all_formats() {
        // Direct connect URL
        assert_eq!(
            pairing_link("https://mybox.ts.net:443/auth/connect/code_42"),
            Some(Link {
                urls: vec!["https://mybox.ts.net".to_owned()],
                code: "code_42".to_owned(),
                name: None,
            })
        );

        // JSON payload
        assert_eq!(
            pairing_link(r#"{"code":"abc-123","urls":["http://192.168.1.5:4096/"],"name":"Studio"}"#),
            Some(Link {
                urls: vec!["http://192.168.1.5:4096".to_owned()],
                code: "abc-123".to_owned(),
                name: Some("Studio".to_owned()),
            })
        );

        // https://opencode.ai/pair#<base64url-json>
        // {"code":"pair_99","urls":["http://100.64.1.2:4096"],"name":"Desk"}
        assert_eq!(
            pairing_link(
                "https://opencode.ai/pair#eyJjb2RlIjoicGFpcl85OSIsInVybHMiOlsiaHR0cDovLzEwMC42NC4xLjI6NDA5NiJdLCJuYW1lIjoiRGVzayJ9"
            ),
            Some(Link {
                urls: vec!["http://100.64.1.2:4096".to_owned()],
                code: "pair_99".to_owned(),
                name: Some("Desk".to_owned()),
            })
        );

        // opencode://pair deep link
        assert_eq!(
            pairing_link("opencode://pair?code=c1&url=http%3A%2F%2F192.168.1.5%3A4096&name=My+Box"),
            Some(Link {
                urls: vec!["http://192.168.1.5:4096".to_owned()],
                code: "c1".to_owned(),
                name: Some("My Box".to_owned()),
            })
        );
    }

    #[test]
    fn legacy_pairing_link_cases() {
        assert!(legacy_pairing_link("http://localhost:4096/connect#abc"));
        assert!(legacy_pairing_link("https://example.com/connect?data=xyz"));
        assert!(!legacy_pairing_link("https://example.com/connect"));
        assert!(!legacy_pairing_link("https://example.com/auth/connect/code_42"));
    }
}
