/* MIT License · Copyright (c) 2026 Elena Me, SiaGlobe, SiaPLC. Source: http://siaplc.ru · Part of SIA GLOBE Ecosystem. · MANIFEST-CODE-MIT */
// passport.rs — этап 1 обмена буфером: ОДИН активный лёгкий JSON-паспорт.
//
// Никаких очередей и накоплений старых JSON: в памяти службы ровно один
// последний паспорт. Новая публикация заменяет предыдущую и увеличивает
// revision. Байты файлов по этому протоколу не передаются вообще.
//
//   POST /api/passport/publish — принять новый активный паспорт
//   GET  /api/passport/current?role=client|server&instance=<id>
//                              — отдать активный паспорт, service_instance_id,
//                                revision и присутствие сторон.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::{ConnectInfo, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;

use crate::config::log_line_path;
use crate::http::AppState;

#[derive(Clone)]
struct Stored {
    revision: u64,
    passport: serde_json::Value,
    stored_at_ms: u64,
    passport_id: String,
    direction: String,
    sender_instance_id: String,
}

#[derive(Clone)]
struct Peer {
    instance_id: String,
    last_seen_ms: u64,
}

#[derive(Default)]
struct Inner {
    revision: u64,
    active: Option<Stored>,
    peers: HashMap<String, Peer>,
}

/// Единственный слот активного паспорта этапа 1.
#[derive(Default)]
pub struct PassportStore {
    inner: Mutex<Inner>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl PassportStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn publish(&self, passport: serde_json::Value, passport_id: &str, direction: &str, sender: &str) -> Result<(u64, usize), String> {
        let items = passport.get("items").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0);
        let mut inner = self.inner.lock().map_err(|_| "занято".to_string())?;
        inner.revision += 1;
        let revision = inner.revision;
        inner.active = Some(Stored {
            revision,
            passport,
            stored_at_ms: now_ms(),
            passport_id: passport_id.to_string(),
            direction: direction.to_string(),
            sender_instance_id: sender.to_string(),
        });
        Ok((revision, items))
    }

    /// Отметить присутствие опрашивающей стороны и отдать снимок слота.
    fn touch_and_read(&self, role: &str, instance: &str) -> (Option<Stored>, serde_json::Value) {
        let now = now_ms();
        let mut inner = match self.inner.lock() {
            Ok(g) => g,
            Err(_) => return (None, serde_json::json!({})),
        };
        if matches!(role, "client" | "server") && crate::instance::valid_id(instance) {
            inner.peers.insert(role.to_string(), Peer { instance_id: instance.to_string(), last_seen_ms: now });
        }
        // Пиры, давно не опрашивавшие службу, не считаются подключёнными.
        inner.peers.retain(|_, p| now.saturating_sub(p.last_seen_ms) < 10_000);
        let peers = serde_json::json!({
            "client": inner.peers.get("client").map(|p| serde_json::json!({
                "instance_id": p.instance_id,
                "last_seen_ms": p.last_seen_ms,
            })),
            "server": inner.peers.get("server").map(|p| serde_json::json!({
                "instance_id": p.instance_id,
                "last_seen_ms": p.last_seen_ms,
            })),
        });
        (inner.active.clone(), peers)
    }
}

fn bad(msg: &str) -> Response {
    (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": msg}))).into_response()
}

/// Принять новый активный паспорт. Тело — сам JSON-паспорт либо {"passport":{...}}.
pub async fn publish(
    State(st): State<std::sync::Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    Query(q): Query<HashMap<String, String>>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    if !crate::clipboard::allowed(&st, &addr, &q) {
        return (StatusCode::UNAUTHORIZED, "нужен вход").into_response();
    }
    let passport = match body.get("passport") {
        Some(v) if v.is_object() => v.clone(),
        _ => body,
    };
    if !passport.is_object() {
        return bad("нет JSON-паспорта");
    }

    let passport_id = match passport.get("passport_id").or_else(|| passport.get("id")).and_then(|v| v.as_str()) {
        Some(v) if crate::instance::valid_id(v) => v.to_string(),
        _ => return bad("passport_id должен быть <UnixTime>-<GUID>"),
    };
    let sender_instance = match passport.get("sender_instance_id").and_then(|v| v.as_str()) {
        Some(v) if crate::instance::valid_id(v) => v.to_string(),
        _ => return bad("sender_instance_id должен быть <UnixTime>-<GUID>"),
    };
    let direction = passport.get("direction").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let sender_role = match direction.as_str() {
        "client-to-server" => "client",
        "server-to-client" => "server",
        _ => return bad("direction должен быть client-to-server или server-to-client"),
    };
    if passport.get("items").and_then(|v| v.as_array()).is_none() {
        return bad("в паспорте нет массива items");
    }

    match st.passports.publish(passport, &passport_id, &direction, &sender_instance) {
        Ok((revision, items)) => {
            log_line_path(
                &st.log_path,
                &format!(
                    "паспорт {passport_id}: принят в активный слот — {direction}, отправитель {sender_instance} ({sender_role}), элементов {items}; revision {revision}; байты файлов не передаются"
                ),
            );
            Json(serde_json::json!({
                "ok": true,
                "revision": revision,
                "passport_id": passport_id,
                "direction": direction,
                "stored_at_ms": now_ms(),
                "service_instance_id": crate::instance::instance_id(),
                "transport": "metadata-only"
            })).into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({"ok": false, "error": e}))).into_response(),
    }
}

#[derive(serde::Deserialize, Default)]
pub struct CurrentQuery {
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub instance: String,
    #[serde(default)]
    pub after: u64,
    #[serde(default)]
    pub key: String,
}

/// Текущий единственный активный паспорт + presence сторон и ID службы.
pub async fn current(
    State(st): State<std::sync::Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    Query(c): Query<CurrentQuery>,
) -> Response {
    let mut auth = HashMap::new();
    if !c.key.is_empty() {
        auth.insert("key".to_string(), c.key.clone());
    }
    if !crate::clipboard::allowed(&st, &addr, &auth) {
        return (StatusCode::UNAUTHORIZED, "нужен вход").into_response();
    }
    let (active, peers) = st.passports.touch_and_read(&c.role, &c.instance);
    let (revision, stored_at_ms, passport) = match active {
        Some(s) => (s.revision, s.stored_at_ms, Some(s.passport)),
        None => (0, 0, None),
    };
    Json(serde_json::json!({
        "ok": true,
        "service_instance_id": crate::instance::instance_id(),
        "revision": revision,
        "active": passport.is_some(),
        "stored_at_ms": stored_at_ms,
        "after": c.after,
        "passport": passport,
        "peers": peers,
        "transport": "metadata-only"
    }))
    .into_response()
}
