//! Experimental write-only environment secret metadata and name helpers
//! (`packages/schema/src/env-secret.ts`, `packages/app/src/secrets/name.ts`, `opencode#68325`).

use serde_json::Value;

/// Storage scope of an environment secret (`EnvSecret.Scope`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum EnvSecretScope {
    #[default]
    Global,
    Project,
}

impl EnvSecretScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Project => "project",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "global" => Some(Self::Global),
            "project" => Some(Self::Project),
            _ => None,
        }
    }
}

/// Write-only metadata view of a stored environment secret (`EnvSecret.Summary`).
/// Never includes the secret value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnvSecretSummary {
    pub id: String,
    pub name: String,
    pub scope: EnvSecretScope,
    pub project_id: Option<String>,
    pub time_created: u64,
    pub time_updated: u64,
}

/// Metadata carried by a `request_secret` form (`metadata.kind == "env-secret"`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecretRequestMeta {
    pub name: String,
    pub reason: Option<String>,
    pub project_id: Option<String>,
    pub default_scope: EnvSecretScope,
    pub call_id: Option<String>,
}

/// Normalizes a typed or pasted environment variable name (`normalizeSecretName`).
pub fn normalize_secret_name(raw: &str) -> String {
    raw.trim().to_ascii_uppercase()
}

/// POSIX uppercase identifier validation (`isValidSecretName`, `/^[A-Z_][A-Z0-9_]*$/`, 1..=128).
pub fn is_valid_secret_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 128 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_uppercase() || first == b'_') {
        return false;
    }
    bytes[1..].iter().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_')
}

/// Extracts only the first token from `/secret <NAME>` arguments and discards trailing tokens,
/// so an accidentally typed secret value after the name is never echoed (`parseSecretCommandName`).
pub fn parse_secret_command_name(input: &str) -> String {
    normalize_secret_name(input.split_whitespace().next().unwrap_or(""))
}

/// Parses one `EnvSecret.Summary` object (either direct or wrapped in `{ "data": ... }`).
pub fn parse_secret_summary(v: &Value) -> Option<EnvSecretSummary> {
    let v = if v.get("data").is_some_and(Value::is_object) { &v["data"] } else { v };
    let id = v.get("id").and_then(Value::as_str).unwrap_or("").trim();
    let name = v.get("name").and_then(Value::as_str).unwrap_or("").trim();
    let scope = v.get("scope").and_then(Value::as_str).and_then(EnvSecretScope::parse)?;
    if id.is_empty() || name.is_empty() {
        return None;
    }
    let project_id = v
        .get("projectID")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let time_created = v.get("timeCreated").and_then(Value::as_u64).unwrap_or(0);
    let time_updated = v.get("timeUpdated").and_then(Value::as_u64).unwrap_or(time_created);
    Some(EnvSecretSummary {
        id: id.to_owned(),
        name: name.to_owned(),
        scope,
        project_id,
        time_created,
        time_updated,
    })
}

/// Parses `{ "data": EnvSecret.Summary[] }` (or a direct array) from `GET /api/experimental/secret`.
pub fn parse_secret_summaries(v: &Value) -> Vec<EnvSecretSummary> {
    let list = v.get("data").and_then(Value::as_array).or_else(|| v.as_array());
    list.into_iter().flatten().filter_map(parse_secret_summary).collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn name_helpers_match_official() {
        assert_eq!(normalize_secret_name("  elevenlabs_api_key "), "ELEVENLABS_API_KEY");
        assert!(is_valid_secret_name("ELEVENLABS_API_KEY"));
        assert!(is_valid_secret_name("_PRIVATE_1"));
        assert!(!is_valid_secret_name(""));
        assert!(!is_valid_secret_name("1ABC"));
        assert!(!is_valid_secret_name("lower"));
        assert!(!is_valid_secret_name("BAD-NAME"));
        assert!(!is_valid_secret_name(&"A".repeat(129)));
        assert_eq!(parse_secret_command_name("  my_key sk-secret-123  "), "MY_KEY");
        assert_eq!(parse_secret_command_name("   "), "");
    }

    #[test]
    fn parses_secret_summaries_and_form_meta() {
        let payload = json!({
            "data": [
                {
                    "id": "sec_01",
                    "name": "OPENAI_API_KEY",
                    "scope": "global",
                    "timeCreated": 1000,
                    "timeUpdated": 2000
                },
                {
                    "id": "sec_02",
                    "name": "STRIPE_KEY",
                    "scope": "project",
                    "projectID": "proj_1",
                    "timeCreated": 3000,
                    "timeUpdated": 4000
                }
            ]
        });
        let list = parse_secret_summaries(&payload);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].scope, EnvSecretScope::Global);
        assert_eq!(list[0].project_id, None);
        assert_eq!(list[1].scope, EnvSecretScope::Project);
        assert_eq!(list[1].project_id.as_deref(), Some("proj_1"));

        let form = json!({
            "id": "frm_1",
            "sessionID": "ses_1",
            "title": "Provide STRIPE_KEY",
            "state": { "status": "pending" },
            "metadata": {
                "kind": "env-secret",
                "name": "STRIPE_KEY",
                "reason": "Needed for billing script",
                "defaultScope": "project",
                "projectID": "proj_1",
                "tool": { "messageID": "msg_1", "id": "call_1" }
            },
            "fields": []
        });
        let parsed = crate::model::parse_form(&form).expect("env-secret form parses");
        match parsed {
            crate::model::Pending::Form { secret: Some(meta), .. } => {
                assert_eq!(meta.name, "STRIPE_KEY");
                assert_eq!(meta.reason.as_deref(), Some("Needed for billing script"));
                assert_eq!(meta.project_id.as_deref(), Some("proj_1"));
                assert_eq!(meta.default_scope, EnvSecretScope::Project);
                assert_eq!(meta.call_id.as_deref(), Some("call_1"));
            }
            other => panic!("expected secret form, got {other:?}"),
        }
    }
}
