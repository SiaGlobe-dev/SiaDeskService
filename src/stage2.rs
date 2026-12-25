/* MIT License · Copyright (c) 2026 Elena Me, SiaGlobe, SiaPLC. Source: http://siaplc.ru · Part of SIA GLOBE Ecosystem. · MANIFEST-CODE-MIT */
// stage2.rs — этап 2: передача реальных данных по уже вставленному JSON-паспорту.
//
// Этап A (passport.rs) передаёт только метаданные. После того как получатель
// вставил <passport_id>.json в целевую папку, он создаёт здесь запрос. Отправитель
// видит запрос, читает СВОИ исходные файлы и загружает их кусками по 256 КБ.
// Служба хранит байты до востребования и сверяет размер и SHA-256 каждого ресурса.
// Получатель забирает готовые ресурсы и сам раскладывает их в выбранную папку.
// JSON-паспорт в цели не трогается и остаётся рядом с результатом.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use axum::extract::{ConnectInfo, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::config::log_line_path;
use crate::http::AppState;

pub const CHUNK: u64 = 262144;
const MAX_SESSIONS: usize = 64;
const TTL_MS: u64 = 30 * 60 * 1000;

#[derive(Clone, Debug)]
struct Resource {
    res_id: String,
    kind: String,
    name: String,
    relative: String,
    size: u64,
    sha256: String,
}

#[derive(Clone)]
struct Session {
    passport_id: String,
    manifest: Value,
    requester: String,
    target: String,
    status: String,
    error: String,
    resources: Vec<Resource>,
    got: HashMap<String, u64>,
    complete: HashMap<String, bool>,
    received_bytes: u64,
    created_ms: u64,
    updated_ms: u64,
}

pub struct Stage2Store {
    dir: PathBuf,
    inner: Mutex<HashMap<String, Session>>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn safe_res(res_id: &str) -> bool {
    !res_id.is_empty()
        && res_id.len() <= 64
        && res_id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

impl Stage2Store {
    pub fn new(exe_dir: &Path) -> Arc<Self> {
        let dir = exe_dir.join("stage2");
        let _ = fs::create_dir_all(&dir);
        // Пакеты Stage2 живут только в памяти. После перезапуска службы старые
        // временные копии не нужны; JSON-паспорта и файлы в целевых папках сюда
        // не входят и никогда этой очисткой не затрагиваются.
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                let _ = if p.is_dir() { fs::remove_dir_all(&p) } else { fs::remove_file(&p) };
            }
        }
        Arc::new(Self { dir, inner: Mutex::new(HashMap::new()) })
    }

    fn session_dir(&self, id: &str) -> PathBuf {
        self.dir.join(id)
    }
}

fn bad(msg: &str) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({"ok": false, "error": msg}))).into_response()
}

fn not_found(msg: &str) -> Response {
    (StatusCode::NOT_FOUND, Json(json!({"ok": false, "error": msg}))).into_response()
}

fn role_of(manifest: &Value) -> String {
    manifest.get("sender").and_then(|s| s.get("role")).and_then(Value::as_str).unwrap_or("").to_string()
}

fn sender_instance(manifest: &Value) -> String {
    manifest.get("sender_instance_id").and_then(Value::as_str).unwrap_or("").to_string()
}

fn collect_resources(item: &Value, out: &mut Vec<Resource>) -> Result<(), String> {
    let typ = item.get("type").and_then(Value::as_str).unwrap_or("");
    let name = item.get("name").and_then(Value::as_str).unwrap_or("").to_string();
    let relative = item.get("path").and_then(Value::as_str).unwrap_or(&name).to_string();
    match typ {
        "file" | "text" | "image" => {
            let res_id = item.get("res_id").and_then(Value::as_str).unwrap_or("").to_string();
            if !safe_res(&res_id) {
                return Err(format!("у элемента «{name}» нет корректного res_id"));
            }
            let size = item.get("size").and_then(Value::as_u64).ok_or_else(|| format!("у «{name}» нет размера"))?;
            let sha256 = item.get("sha256").and_then(Value::as_str).unwrap_or("").to_lowercase();
            if sha256.len() != 64 || !sha256.chars().all(|c| c.is_ascii_hexdigit()) {
                return Err(format!("у «{name}» нет корректного SHA-256"));
            }
            out.push(Resource { res_id, kind: typ.to_string(), name, relative, size, sha256 });
        }
        "folder" => {
            if let Some(children) = item.get("children").and_then(Value::as_array) {
                for child in children {
                    collect_resources(child, out)?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn make_session(id: &str, manifest: &Value, requester: &str, target: &str, resources: Vec<Resource>) -> Session {
    let ts = now_ms();
    Session {
        passport_id: id.to_string(),
        manifest: manifest.clone(),
        requester: requester.to_string(),
        target: target.to_string(),
        status: if resources.is_empty() { "ready".to_string() } else { "requested".to_string() },
        error: String::new(),
        resources,
        got: HashMap::new(),
        complete: HashMap::new(),
        received_bytes: 0,
        created_ms: ts,
        updated_ms: ts,
    }
}

fn snapshot(s: &Session) -> Value {
    let resources: Vec<Value> = s.resources.iter().map(|r| {
        let received = *s.got.get(&r.res_id).unwrap_or(&0);
        json!({
            "res_id": r.res_id, "kind": r.kind, "name": r.name, "relative": r.relative,
            "size": r.size, "received": received, "complete": *s.complete.get(&r.res_id).unwrap_or(&false)
        })
    }).collect();
    let done_resources = s.complete.values().filter(|v| **v).count();
    let files_total = s.resources.iter().filter(|r| r.kind == "file").count();
    let files_done = s.resources.iter().filter(|r| r.kind == "file" && *s.complete.get(&r.res_id).unwrap_or(&false)).count();
    let total_bytes: u64 = s.resources.iter().map(|r| r.size).sum();
    json!({
        "ok": true,
        "passport_id": s.passport_id,
        "status": s.status,
        "error": s.error,
        "requester": s.requester,
        "target": s.target,
        "total_files": files_total,
        "done_files": files_done,
        "total_resources": s.resources.len(),
        "done_resources": done_resources,
        "total_bytes": total_bytes,
        "received_bytes": s.received_bytes,
        "resources": resources,
        "updated_ms": s.updated_ms
    })
}

#[derive(Debug, Deserialize)]
pub struct RequestBody {
    pub passport_id: String,
    pub passport: Value,
    pub requester_role: String,
    #[serde(default)]
    pub target: String,
}

/// Получатель вставил JSON в цель и просит отправителя отдать реальные данные.
pub async fn request(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(q): Query<HashMap<String, String>>,
    Json(b): Json<RequestBody>,
) -> Response {
    if !crate::clipboard::allowed(&st, &addr, &q) {
        return (StatusCode::UNAUTHORIZED, "нужен вход").into_response();
    }
    let id = b.passport_id.clone();
    if !crate::instance::valid_id(&id) {
        return bad("passport_id должен быть <UnixTime>-<GUID>");
    }
    if b.requester_role != "client" && b.requester_role != "server" {
        return bad("requester_role должен быть client или server");
    }
    if b.passport.get("passport_id").and_then(Value::as_str) != Some(id.as_str()) {
        return bad("passport_id не совпадает с JSON-паспортом");
    }
    let sender = sender_instance(&b.passport);
    if !crate::instance::valid_id(&sender) {
        return bad("в паспорте нет корректного sender_instance_id");
    }
    let sender_role = role_of(&b.passport);
    if sender_role != "client" && sender_role != "server" {
        return bad("в паспорте нет роли отправителя");
    }
    if sender_role == b.requester_role {
        return bad("получатель не может совпадать с отправителем");
    }
    let mut resources = Vec::new();
    let Some(items) = b.passport.get("items").and_then(Value::as_array) else {
        return bad("в паспорте нет items");
    };
    for item in items {
        if let Err(e) = collect_resources(item, &mut resources) {
            return bad(&e);
        }
    }

    let store = st.stage2.clone();
    let mut sessions = match store.inner.lock() { Ok(g) => g, Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, "занято").into_response() };
    let now = now_ms();
    let old: Vec<String> = sessions.iter().filter(|(_, s)| now.saturating_sub(s.updated_ms) > TTL_MS).map(|(k, _)| k.clone()).collect();
    for k in old {
        sessions.remove(&k);
        let _ = fs::remove_dir_all(store.session_dir(&k));
    }
    if let Some(existing) = sessions.get_mut(&id) {
        // Повторная вставка того же паспорта (в ту же или другую цель) идемпотентна:
        // уже загруженные и проверенные байты не запрашиваются у отправителя заново.
        if existing.status == "ready" || existing.status == "requested" || existing.status == "uploading" {
            existing.requester = b.requester_role.clone();
            existing.target = b.target.clone();
            existing.updated_ms = now;
            let ans = snapshot(existing);
            log_line_path(&st.log_path, &format!("этап2: повторный запрос {id} — используется уже полученная сессия ({})", existing.status));
            return Json(ans).into_response();
        }
        // После ошибки разрешаем повтор с чистого листа.
        let fresh = make_session(&id, &b.passport, &b.requester_role, &b.target, resources);
        *existing = fresh;
    } else {
        if sessions.len() >= MAX_SESSIONS {
            if let Some(oldest) = sessions.iter().min_by_key(|(_, s)| s.updated_ms).map(|(k, _)| k.clone()) {
                sessions.remove(&oldest);
                let _ = fs::remove_dir_all(store.session_dir(&oldest));
            }
        }
        sessions.insert(id.clone(), make_session(&id, &b.passport, &b.requester_role, &b.target, resources));
    }
    drop(sessions);
    let _ = fs::remove_dir_all(store.session_dir(&id));
    if let Err(e) = fs::create_dir_all(store.session_dir(&id)) {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"ok": false, "error": format!("stage2 dir: {e}")}))).into_response();
    }
    let answer = store.inner.lock().ok().and_then(|g| g.get(&id).map(snapshot)).unwrap_or_else(|| json!({"ok": false}));
    log_line_path(&st.log_path, &format!(
        "этап2: запрос {id} — получатель {}, цель «{}»; отправитель {sender_role} ({sender}); ресурсов {}",
        b.requester_role, b.target, answer["total_resources"]
    ));
    Json(answer).into_response()
}

#[derive(Debug, Deserialize)]
pub struct RoleQuery {
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub instance: String,
}

/// Отправитель спрашивает, какие паспорта пора отдать.
pub async fn requests(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !crate::clipboard::allowed(&st, &addr, &q) {
        return (StatusCode::UNAUTHORIZED, "нужен вход").into_response();
    }
    let role = q.get("role").cloned().unwrap_or_default();
    let instance = q.get("instance").cloned().unwrap_or_default();
    let store = st.stage2.clone();
    let sessions = match store.inner.lock() { Ok(g) => g, Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, "занято").into_response() };
    let mut out = Vec::new();
    for s in sessions.values() {
        if s.status == "requested" && role_of(&s.manifest) == role && sender_instance(&s.manifest) == instance {
            out.push(json!({"passport_id": s.passport_id, "manifest": s.manifest, "target": s.target, "requester": s.requester}));
        }
    }
    Json(json!({"ok": true, "requests": out})).into_response()
}

/// Кусок файла от отправителя. Индекс * 262144 = смещение; куски идут строго по порядку.
pub async fn chunk(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(q): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    if !crate::clipboard::allowed(&st, &addr, &q) {
        return (StatusCode::UNAUTHORIZED, "нужен вход").into_response();
    }
    let id = q.get("passport_id").cloned().unwrap_or_default();
    let res_id = q.get("res_id").cloned().unwrap_or_default();
    if !crate::instance::valid_id(&id) {
        return bad("плохой passport_id");
    }
    if !safe_res(&res_id) {
        return bad("плохой res_id");
    }
    if body.len() > CHUNK as usize {
        return bad("кусок больше 256 КБ");
    }
    let index: u64 = q.get("index").and_then(|v| v.parse().ok()).unwrap_or(u64::MAX);
    if index == u64::MAX {
        return bad("нет индекса куска");
    }
    let store = st.stage2.clone();
    let mut sessions = match store.inner.lock() { Ok(g) => g, Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, "занято").into_response() };
    let Some(s) = sessions.get_mut(&id) else { return not_found("сессия Stage2 не найдена"); };
    if s.status != "requested" && s.status != "uploading" {
        return bad(&format!("сессия {id} уже не принимает куски (состояние {})", s.status));
    }
    let Some(resource) = s.resources.iter().find(|r| r.res_id == res_id).cloned() else {
        return bad("ресурс не входит в паспорт");
    };
    let offset = index.saturating_mul(CHUNK);
    let before = *s.got.get(&res_id).unwrap_or(&0);
    // index=0 — начало (или осознанный перезапуск ресурса): файл усечён, счётчик
    // сбрасывается. Для остальных кусков смещение обязано совпасть с принятым.
    if index != 0 && offset != before {
        return bad(&format!("ожидался offset {before}, получен {offset}"));
    }
    if offset.saturating_add(body.len() as u64) > resource.size {
        return bad("кусок выходит за размер файла");
    }
    let path = store.session_dir(&id).join(format!("{res_id}.part"));
    if let Some(parent) = path.parent() { if let Err(e) = fs::create_dir_all(parent) { return (StatusCode::INTERNAL_SERVER_ERROR, format!("stage2: папка: {e}")).into_response(); } }
    let opened = OpenOptions::new().create(true).write(true).truncate(index == 0).open(&path);
    let mut file = match opened {
        Ok(f) => f,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"ok": false, "error": format!("stage2 запись: {e}")}))).into_response(),
    };
    if let Err(e) = file.seek(SeekFrom::Start(offset)).and_then(|_| file.write_all(&body)) {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"ok": false, "error": format!("stage2 запись куска: {e}")}))).into_response();
    }
    let added = body.len() as u64;
    let new_got = if index == 0 { added } else { before + added };
    if index == 0 { s.received_bytes = s.received_bytes.saturating_sub(before); }
    s.received_bytes = s.received_bytes.saturating_add(added);
    s.got.insert(res_id.clone(), new_got);
    s.complete.insert(res_id.clone(), false);
    s.status = "uploading".to_string();
    s.updated_ms = now_ms();
    let mut complete = false;
    let mut all_ready = false;
    if new_got == resource.size {
        drop(file);
        let mut hasher = Sha256::new();
        let mut actual_ok = false;
        if let Ok(mut f) = File::open(&path) {
            let mut buf = [0u8; 65536];
            actual_ok = true;
            loop {
                match f.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => hasher.update(&buf[..n]),
                    Err(_) => { actual_ok = false; break; }
                }
            }
        }
        let actual = format!("{:x}", hasher.finalize());
        if !actual_ok || actual != resource.sha256 {
            let _ = fs::remove_file(&path);
            s.status = "failed".to_string();
            s.error = format!("SHA-256 не совпал у {}", resource.name);
            s.updated_ms = now_ms();
            let err = s.error.clone();
            log_line_path(&st.log_path, &format!("этап2: {id} / {res_id} — {err}"));
            return bad(&err);
        }
        s.complete.insert(res_id.clone(), true);
        complete = true;
        all_ready = s.resources.iter().all(|r| *s.complete.get(&r.res_id).unwrap_or(&false));
        if all_ready { s.status = "ready".to_string(); }
        s.updated_ms = now_ms();
        log_line_path(&st.log_path, &format!("этап2: {id} / {} — принято {new_got} байт, SHA-256 OK", resource.name));
        if all_ready {
            let total_files = s.resources.iter().filter(|r| r.kind == "file").count();
            let total_bytes: u64 = s.resources.iter().map(|r| r.size).sum();
            log_line_path(&st.log_path, &format!("этап2: {id} готов — файлов {total_files}, ресурсов {}, байт {total_bytes}; SHA-256 OK", s.resources.len()));
        }
    }
    Json(json!({"ok": true, "passport_id": id, "res_id": res_id, "received": new_got, "size": resource.size, "complete": complete, "status": s.status, "all_ready": all_ready})).into_response()
}

#[derive(Debug, Deserialize)]
pub struct IdBody {
    pub passport_id: String,
    #[serde(default)]
    pub error: String,
}

/// Отправитель закончил все ресурсы (или сообщил причину сбоя).
pub async fn done(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(q): Query<HashMap<String, String>>,
    Json(b): Json<IdBody>,
) -> Response {
    if !crate::clipboard::allowed(&st, &addr, &q) {
        return (StatusCode::UNAUTHORIZED, "нужен вход").into_response();
    }
    let store = st.stage2.clone();
    let mut sessions = match store.inner.lock() { Ok(g) => g, Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, "занято").into_response() };
    let Some(s) = sessions.get_mut(&b.passport_id) else { return not_found("сессия Stage2 не найдена"); };
    if !b.error.is_empty() {
        s.status = "failed".to_string();
        s.error = b.error.clone();
        s.updated_ms = now_ms();
        log_line_path(&st.log_path, &format!("этап2: {} — отправитель сообщил ошибку: {}", b.passport_id, b.error));
        return Json(snapshot(s)).into_response();
    }
    let all = s.resources.iter().all(|r| *s.complete.get(&r.res_id).unwrap_or(&false));
    if all && s.status != "ready" {
        s.status = "ready".to_string();
        s.updated_ms = now_ms();
        log_line_path(&st.log_path, &format!("этап2: {} готов — все ресурсы приняты, SHA-256 OK", b.passport_id));
        return Json(snapshot(s)).into_response();
    }
    if !all {
        return bad("ещё не все ресурсы приняты");
    }
    Json(snapshot(s)).into_response()
}

#[derive(Debug, Deserialize)]
pub struct StatusQuery {
    pub passport_id: String,
}

/// Получатель опрашивает ход передачи.
pub async fn status(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !crate::clipboard::allowed(&st, &addr, &q) {
        return (StatusCode::UNAUTHORIZED, "нужен вход").into_response();
    }
    let id = q.get("passport_id").cloned().unwrap_or_default();
    let store = st.stage2.clone();
    let sessions = match store.inner.lock() { Ok(g) => g, Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, "занято").into_response() };
    match sessions.get(&id) { Some(s) => Json(snapshot(s)).into_response(), None => not_found("сессия Stage2 не найдена") }
}

/// Готовый проверенный ресурс для получателя.
pub async fn res(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !crate::clipboard::allowed(&st, &addr, &q) {
        return (StatusCode::UNAUTHORIZED, "нужен вход").into_response();
    }
    let id = q.get("passport_id").cloned().unwrap_or_default();
    let res_id = q.get("res_id").cloned().unwrap_or_default();
    if !crate::instance::valid_id(&id) || !safe_res(&res_id) {
        return bad("плохой passport_id или res_id");
    }
    let store = st.stage2.clone();
    let sessions = match store.inner.lock() { Ok(g) => g, Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, "занято").into_response() };
    let Some(s) = sessions.get(&id) else { return not_found("сессия Stage2 не найдена"); };
    if s.status != "ready" && s.status != "uploading" {
        return (StatusCode::CONFLICT, Json(json!({"ok": false, "error": format!("сессия ещё не готова: {}", s.status), "status": s.status}))).into_response();
    }
    if !s.resources.iter().any(|r| r.res_id == res_id) || *s.complete.get(&res_id).unwrap_or(&false) == false {
        return (StatusCode::CONFLICT, Json(json!({"ok": false, "error": "ресурс ещё не принят полностью"}))).into_response();
    }
    let path = store.session_dir(&id).join(format!("{res_id}.part"));
    match fs::read(&path) {
        Ok(data) => ([(header::CONTENT_TYPE, "application/octet-stream")], data).into_response(),
        Err(_) => not_found("ресурс не найден в хранилище Stage2"),
    }
}
