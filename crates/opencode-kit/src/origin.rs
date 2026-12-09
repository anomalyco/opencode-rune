//! Provenance of a user message (`metadata.origin`), with a read-only legacy fallback for
//! automation prompts already in existing session databases.

use serde_json::Value;

/// Where a user message came from when it was not typed directly in this session's composer.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Origin {
    Session { session_id: String },
    Automation { automation_id: String, name: Option<String>, run: Option<u64> },
    Voice { label: Option<String>, transcript: Option<String> },
    External { label: String, url: Option<String> },
}

impl Origin {
    /// Parses message provenance from `metadata.origin`, falling back to legacy
    /// `metadata.automation`.
    pub fn parse(metadata: &Value) -> Option<Origin> {
        if let Some(o) = metadata.get("origin")
            && let Some(parsed) = parse_origin(o, metadata)
        {
            return Some(parsed);
        }
        metadata
            .get("automation")
            .filter(|v| v.is_object())
            .and_then(|auto| parse_automation(auto, "id", auto))
    }

    /// Whether this origin renders as a left-aligned incoming/triggered card rather than the
    /// user's own right-aligned speech bubble.
    pub fn is_incoming(&self) -> bool {
        !matches!(self, Self::Voice { .. })
    }
}

fn parse_origin(o: &Value, metadata: &Value) -> Option<Origin> {
    match o["type"].as_str()? {
        "session" => Some(Origin::Session {
            session_id: non_empty(&o["sessionID"]).filter(|s| s.starts_with("ses"))?,
        }),
        "automation" => parse_automation(o, "automationID", &metadata["automation"]),
        "voice" => Some(Origin::Voice {
            label: non_empty(&o["label"]),
            transcript: non_empty_raw(&o["transcript"]),
        }),
        "external" => Some(Origin::External {
            label: non_empty(&o["label"])?,
            url: safe_url(&o["url"]),
        }),
        _ => None,
    }
}

fn parse_automation(v: &Value, id_key: &str, name_src: &Value) -> Option<Origin> {
    Some(Origin::Automation {
        automation_id: non_empty(&v[id_key])?,
        name: non_empty(&name_src["name"]),
        run: v["run"].as_u64(),
    })
}

fn non_empty(v: &Value) -> Option<String> {
    v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
}

fn non_empty_raw(v: &Value) -> Option<String> {
    v.as_str().filter(|s| !s.trim().is_empty()).map(str::to_owned)
}

/// Accepts only `http://` and `https://` URLs with a non-empty host and no userinfo,
/// backslashes, or whitespace/control characters (never `javascript:`, `file:`, or `data:`).
fn safe_url(v: &Value) -> Option<String> {
    let raw = v.as_str()?.trim();
    if raw.contains('\\')
        || raw.chars().any(|c| {
            c.is_whitespace()
                || c.is_control()
                || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
    {
        return None;
    }
    let rest = raw
        .get(..8)
        .filter(|p| p.eq_ignore_ascii_case("https://"))
        .map(|_| &raw[8..])
        .or_else(|| raw.get(..7).filter(|p| p.eq_ignore_ascii_case("http://")).map(|_| &raw[7..]))?;
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    if host.is_empty() || host.contains('@') {
        return None;
    }
    Some(raw.to_owned())
}
