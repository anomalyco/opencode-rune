//! Non-unlocking Linux Secret Service (`org.freedesktop.secrets`) reader for silent Electron
//! browser cookie migration.
//!
//! Safety invariants:
//! - Talks directly to the session D-Bus in-process over a single `zbus::Connection` so the
//!   `plain` Secret Service session stays bound to the same unique bus sender across
//!   `OpenSession` -> `GetSecrets` -> `Session.Close`.
//! - Queries `org.freedesktop.DBus.NameHasOwner("org.freedesktop.secrets")` first so a dormant
//!   Secret Service daemon (e.g. disabled KWallet or headless session) is never auto-activated.
//! - Calls ONLY `SearchItems`, `OpenSession("plain")`, `GetSecrets`, and `Session.Close` —
//!   NEVER calls `Service.Unlock` and NEVER spawns `secret-tool`.
//! - Inspects ONLY the first (`unlocked`) list returned by `SearchItems`; locked items fail
//!   closed silently. If an unlocked item relocks before `GetSecrets`, `GetSecrets` returns empty
//!   or `IsLocked` with zero GUI prompt.
//! - Enforces a strict 2-second total deadline across all D-Bus calls, caps secret payloads at
//!   4 KiB, and zeroizes all returned secret/parameter byte buffers before returning.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

use super::chromium::derive_cbc_key;
use super::sources::{trim_trailing_newlines, zeroize_bytes};

const SECRET_SERVICE_TIMEOUT: Duration = Duration::from_secs(2);
const SECRET_SERVICE_DEST: &str = "org.freedesktop.secrets";
const SECRET_SERVICE_PATH: &str = "/org/freedesktop/secrets";
const SECRET_SERVICE_IFACE: &str = "org.freedesktop.secrets.Service";
const SECRET_SESSION_IFACE: &str = "org.freedesktop.secrets.Session";
const SECRET_SESSION_PREFIX: &str = "/org/freedesktop/secrets/session/";
const SECRET_OBJECT_PREFIX: &str = "/org/freedesktop/secrets/";
const MAX_SEARCH_ITEMS: usize = 8;
const MAX_SECRET_BYTES: usize = 4096;

/// Freedesktop Secret Service `Secret` struct `(session: o, parameters: ay, value: ay, content_type: s)`.
type SecretTuple = (OwnedObjectPath, Vec<u8>, Vec<u8>, String);

fn is_valid_dbus_object_path(path: &str) -> bool {
    path.len() > 1
        && path.starts_with('/')
        && !path.ends_with('/')
        && !path.contains("//")
        && path.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_'))
}

fn is_valid_session_path(path: &str) -> bool {
    is_valid_dbus_object_path(path) && path.starts_with(SECRET_SESSION_PREFIX)
}

fn is_valid_item_path(path: &str) -> bool {
    is_valid_dbus_object_path(path) && path.starts_with(SECRET_OBJECT_PREFIX)
}

async fn has_secret_service_owner(conn: &zbus::Connection) -> bool {
    let Ok(reply) = conn
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "NameHasOwner",
            &SECRET_SERVICE_DEST,
        )
        .await
    else {
        return false;
    };
    reply.body().deserialize::<bool>().unwrap_or(false)
}

async fn open_plain_session(conn: &zbus::Connection) -> Option<OwnedObjectPath> {
    let reply = conn
        .call_method(
            Some(SECRET_SERVICE_DEST),
            SECRET_SERVICE_PATH,
            Some(SECRET_SERVICE_IFACE),
            "OpenSession",
            &("plain", Value::from("")),
        )
        .await
        .ok()?;
    let (_output, session_path): (OwnedValue, OwnedObjectPath) =
        reply.body().deserialize().ok()?;
    is_valid_session_path(session_path.as_str()).then_some(session_path)
}

async fn close_session(conn: &zbus::Connection, session_path: &OwnedObjectPath) {
    conn.call_method(
        Some(SECRET_SERVICE_DEST),
        session_path,
        Some(SECRET_SESSION_IFACE),
        "Close",
        &(),
    )
    .await
    .ok();
}

async fn read_item_secret_key(
    conn: &zbus::Connection,
    item_path: &OwnedObjectPath,
    session_path: &OwnedObjectPath,
) -> Option<[u8; 16]> {
    let items = std::slice::from_ref(item_path);
    let reply = conn
        .call_method(
            Some(SECRET_SERVICE_DEST),
            SECRET_SERVICE_PATH,
            Some(SECRET_SERVICE_IFACE),
            "GetSecrets",
            &(items, session_path),
        )
        .await
        .ok()?;
    let secrets: HashMap<OwnedObjectPath, SecretTuple> = reply.body().deserialize().ok()?;
    let mut derived: Option<[u8; 16]> = None;
    for (returned_item, (_session, mut params, mut value, _content_type)) in secrets {
        if derived.is_none() && returned_item == *item_path && value.len() <= MAX_SECRET_BYTES {
            let len = trim_trailing_newlines(&value).len();
            if len > 0 {
                derived = Some(derive_cbc_key(&value[..len], 1));
            }
        }
        zeroize_bytes(&mut params);
        zeroize_bytes(&mut value);
    }
    derived
}

async fn query_secret_service(
    conn: &zbus::Connection,
    candidates: &[&str],
    deadline: Instant,
) -> Option<[u8; 16]> {
    if !has_secret_service_owner(conn).await {
        return None;
    }

    let mut session_path: Option<OwnedObjectPath> = None;
    let mut found: Option<[u8; 16]> = None;

    'outer: for &app in candidates {
        if Instant::now() >= deadline {
            break;
        }
        let mut attrs: HashMap<&str, &str> = HashMap::with_capacity(1);
        attrs.insert("application", app);
        let Ok(reply) = conn
            .call_method(
                Some(SECRET_SERVICE_DEST),
                SECRET_SERVICE_PATH,
                Some(SECRET_SERVICE_IFACE),
                "SearchItems",
                &attrs,
            )
            .await
        else {
            break;
        };
        // `SearchItems` returns `(unlocked, locked)` without ever requesting unlock.
        // Inspect ONLY `unlocked`; never pass `locked` items to `Service.Unlock`.
        let Ok((unlocked, _locked)) = reply
            .body()
            .deserialize::<(Vec<OwnedObjectPath>, Vec<OwnedObjectPath>)>()
        else {
            break;
        };
        let valid_unlocked: Vec<OwnedObjectPath> = unlocked
            .into_iter()
            .filter(|p| is_valid_item_path(p.as_str()))
            .take(MAX_SEARCH_ITEMS)
            .collect();
        if valid_unlocked.is_empty() {
            continue;
        }
        if session_path.is_none() {
            let Some(opened) = open_plain_session(conn).await else {
                break;
            };
            session_path = Some(opened);
        }
        let Some(session) = session_path.as_ref() else {
            break;
        };
        for item_path in &valid_unlocked {
            if Instant::now() >= deadline {
                break 'outer;
            }
            if let Some(key) = read_item_secret_key(conn, item_path, session).await {
                found = Some(key);
                break 'outer;
            }
        }
    }

    if let Some(session) = &session_path {
        close_session(conn, session).await;
    }
    found
}

async fn lookup_silent_dbus(candidates: &[&str], deadline: Instant) -> Option<[u8; 16]> {
    let conn = zbus::connection::Builder::session()
        .ok()?
        .method_timeout(SECRET_SERVICE_TIMEOUT)
        .build()
        .await
        .ok()?;
    let key = query_secret_service(&conn, candidates, deadline).await;
    conn.close().await.ok();
    key
}

/// Non-unlocking Linux Secret Service lookup for automatic Electron cookie migration.
/// Uses `org.freedesktop.secrets` directly over the session bus (`SearchItems` ->
/// `OpenSession("plain")` -> `GetSecrets` -> `Session.Close`) without ever calling `Unlock`
/// or spawning `secret-tool`.
pub(super) fn lookup_silent(candidates: &[&str]) -> Option<[u8; 16]> {
    if candidates.is_empty() {
        return None;
    }
    let deadline = Instant::now() + SECRET_SERVICE_TIMEOUT;
    async_io::block_on(futures_lite::future::or(
        lookup_silent_dbus(candidates, deadline),
        async move {
            async_io::Timer::at(deadline).await;
            None
        },
    ))
}
