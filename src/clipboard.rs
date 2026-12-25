/* MIT License · Copyright (c) 2026 Elena Me, SiaGlobe, SiaPLC. Source: http://siaplc.ru · Part of SIA GLOBE Ecosystem. · MANIFEST-CODE-MIT */
// clipboard.rs — обмен буфером обмена между Клиентом и Хозяином.
//
// Пакет описывает то, что человек скопировал: файлы, папки, текст, картинку.
// JSON — только описание (манифест); байты едут отдельными кусками по res_id.
//
//   POST /api/clipboard/prepare          — объявить пакет (манифест)
//   POST /api/clipboard/chunk?…          — кусок данных (тело запроса — байты)
//   POST /api/clipboard/state            — сменить состояние пакета
//   GET  /api/clipboard/pending?for=…    — что ждёт получателя
//   GET  /api/clipboard/res?…            — забрать ресурс целиком
//   POST /api/clipboard/done             — итог вставки
//
// Хранилище: <папка EXE>\clipboard\<id пакета>\<res_id> плюс meta.json рядом.
// Исключение — копирование «Клиент → Сервер» из Проводника: если в манифесте
// есть direction=client-to-server и target.path, каждая порция пишется сразу
// в целевой файл. Папка и файл видны на сервере с первого куска; завершённый
// файл сверяется по SHA-256 и остаётся на диске, даже если общий перенос
// остановлен. Во внутреннее хранилище такие байты не попадают.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use axum::extract::{ConnectInfo, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use sha2::{Digest, Sha256};

use crate::config::log_line_path;
use crate::http::{token_valid, AppState};

/// Сколько живёт пакет без движения.
const TTL_SEC: u64 = 1800;

/// Потолок: дольше этого пакет не живёт, даже если куски всё ещё едут.
const HARD_TTL_SEC: u64 = 2 * 3600;

/// Больше этого куска сервер не примет.
const MAX_CHUNK: usize = 4 * 1024 * 1024;

/// Сколько пакетов держим одновременно.
const MAX_PACKETS: usize = 128;

/// Состояния пакета — строго по списку.
const STATES: [&str; 7] = ["declared", "uploading", "ready", "offered", "pasted", "expired", "failed"];

#[derive(Clone)]
pub struct Packet {
    pub manifest: serde_json::Value,
    pub state: String,
    pub created: u64,
    pub expires: u64,
    pub hard_expires: u64,
    /// res_id → сколько байт уже принято.
    pub got: HashMap<String, u64>,
    /// Куда вставили (заполняет Хозяин).
    pub target_path: String,
}

pub struct ClipStore {
    pub dir: PathBuf,
    pub packets: Mutex<HashMap<String, Packet>>,
    /// Просьбы хозяина: «клиент, отдай вот этот элемент пакета».
    pub requests: Mutex<Vec<(String, String)>>,
}

impl ClipStore {
    pub fn new(exe_dir: &Path) -> Arc<ClipStore> {
        let dir = exe_dir.join("clipboard");
        let _ = std::fs::create_dir_all(&dir);

        // При старте убираем мусор прошлых запусков: пакеты живут только в памяти,
        // поэтому папки и файлы от старых имён оставались бы навсегда.
        cleanup_old(&dir);

        Arc::new(ClipStore {
            dir,
            packets: Mutex::new(HashMap::new()),
            requests: Mutex::new(Vec::new()),
        })
    }
}

/// Навести порядок при старте: пакеты живут только в памяти, поэтому после
/// перезапуска любые файлы и папки в clipboard — мусор прошлых запусков.
/// Удаляем всё: так в папке никогда не остаются старые имена.
fn cleanup_old(dir: &Path) {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };

    for entry in entries.flatten() {
        let path = entry.path();

        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };

        let removed = if meta.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };

        let _ = removed;
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Имя ресурса — только буквы, цифры, дефис и подчёркивание.
/// Иначе путь можно вывести за пределы папки пакета.
fn safe_res(res_id: &str) -> Option<String> {
    if res_id.is_empty() || res_id.len() > 64 {
        return None;
    }
    if !res_id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        return None;
    }
    Some(res_id.to_string())
}

/// Проверка «свой»: либо с этого ПК (Хозяин), либо с действующим токеном (Клиент).
pub(crate) fn allowed(st: &AppState, addr: &SocketAddr, q: &HashMap<String, String>) -> bool {
    if addr.ip().is_loopback() {
        return true;
    }
    match q.get("key") {
        Some(k) => token_valid(&st.sessions, k),
        None => false,
    }
}

/// Убрать просроченные пакеты вместе с файлами.
fn sweep(store: &ClipStore, log: &Path) {
    let now = now();
    let dead: Vec<String> = {
        let packets = match store.packets.lock() {
            Ok(p) => p,
            Err(_) => return,
        };
        packets
            .iter()
            .filter(|(_, p)| now > p.expires || now > p.hard_expires)
            .map(|(id, _)| id.clone())
            .collect()
    };

    if dead.is_empty() {
        return;
    }

    if let Ok(mut packets) = store.packets.lock() {
        for id in &dead {
            packets.remove(id);
        }
    }

    for id in &dead {
        let dir = store.dir.join(id);
        let _ = std::fs::remove_dir_all(&dir);
        log_line_path(log, &format!("буфер: пакет {id} просрочен и удалён"));
    }
}

// ------------------------------ prepare ------------------------------

pub async fn prepare(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(q): Query<HashMap<String, String>>,
    Json(mut manifest): Json<serde_json::Value>,
) -> Response {
    if !allowed(&st, &addr, &q) {
        return (StatusCode::UNAUTHORIZED, Json(serde_json::json!({"ok": false, "error": "нужен вход"}))).into_response();
    }

    let store = match st.clip.as_ref() {
        Some(s) => s.clone(),
        None => return (StatusCode::INTERNAL_SERVER_ERROR, "хранилище недоступно").into_response(),
    };

    sweep(&store, &st.log_path);

    let id = match manifest.get("id").and_then(|v| v.as_str()) {
        Some(v) if !v.is_empty() && v.len() < 64 => v.to_string(),
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"ok": false, "error": "нет id пакета"})),
            )
                .into_response()
        }
    };

    if !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"ok": false, "error": "в id пакета недопустимые символы"})),
        )
            .into_response();
    }

    // Кто кому: обе программы представляются службе при входе и старте,
    // поэтому номера получателя и отправителя подставляем сами, если их нет.
    fill_side(&st, &mut manifest, "from");
    fill_side(&st, &mut manifest, "to");

    // Возвращаем заполненный документ отправителю: он сохранит у себя ровно то,
    // что лежит в пакете, — с номером получателя, а не с пустым полем.
    let enriched = manifest.clone();

    {
        let packets = match store.packets.lock() {
            Ok(p) => p,
            Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, "занято").into_response(),
        };
        if packets.len() >= MAX_PACKETS {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                Json(serde_json::json!({"ok": false, "error": "слишком много пакетов, подождите"})),
            )
                .into_response();
        }
    }

    let dir = store.dir.join(&id);
    if let Err(e) = std::fs::create_dir_all(&dir) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"ok": false, "error": format!("папка пакета: {e}")})),
        )
            .into_response();
    }

    // Рядом с папкой пакета кладём сам манифест отдельным файлом —
    // чтобы можно было открыть и сравнить с тем, что создал клиент.
    let pretty = serde_json::to_string_pretty(&manifest).unwrap_or_else(|_| manifest.to_string());
    let _ = std::fs::write(store.dir.join(format!("packet_{id}.json")), &pretty);
    let _ = std::fs::write(dir.join("meta.json"), pretty);

    // Проводник, «Клиент → Сервер»: сразу создаём целевую папку и её дерево,
    // не дожидаясь ни первого куска, ни общего ready. Файлы нулевой длины
    // тоже создаются здесь: у них не будет ни одного chunk-запроса.
    let direct_path = direct_target_path(&manifest).map(|v| v.to_string());
    let mut already_present: Vec<String> = Vec::new();
    if direct_path.is_some() {
        if let Err(e) = prepare_direct_target(&manifest) {
            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::remove_file(store.dir.join(format!("packet_{id}.json")));
            log_line_path(&st.log_path, &format!("буфер: пакет {id} не подготовлен — {e}"));
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"ok": false, "error": format!("папка получателя: {e}")})),
            )
                .into_response();
        }
        // Повторная попытка после обрыва: уже лежащие в цели файлы с тем же
        // размером и SHA-256 не передаём заново. Клиент получит их res_id
        // и пропустит отправку; служба всё равно проверит цель в ready.
        already_present = already_present_direct(&manifest);
    }

    let created = now();
    let packet = Packet {
        manifest,
        state: "declared".to_string(),
        created,
        expires: created + TTL_SEC,
        hard_expires: created + HARD_TTL_SEC,
        got: HashMap::new(),
        target_path: direct_path.clone().unwrap_or_default(),
    };

    // Кто кому копирует — в журнал одной строкой: потом не гадать по времени.
    let line = describe(&packet.manifest);

    if let Ok(mut packets) = store.packets.lock() {
        packets.insert(id.clone(), packet);
    }

    log_line_path(&st.log_path, &format!("буфер: пакет {id} объявлен — {line}"));
    if let Some(target) = direct_path.as_deref() {
        log_line_path(&st.log_path, &format!("буфер: пакет {id} — сразу пишем в {target}"));
    }
    if !already_present.is_empty() {
        log_line_path(
            &st.log_path,
            &format!("буфер: пакет {id} — уже на сервере, повторно не передаём: {} файл(ов)", already_present.len()),
        );
    }

    Json(serde_json::json!({
        "ok": true,
        "id": id,
        "chunk_size": 262144,
        "expires_in": TTL_SEC,
        "already_present": already_present,
        "manifest": enriched
    }))
    .into_response()
}

/// Подставить номер узла и имя ПК по роли, если отправитель их не знает.
fn fill_side(st: &AppState, manifest: &mut serde_json::Value, key: &str) {
    let Some(side) = manifest.get_mut(key).and_then(|v| v.as_object_mut()) else {
        return;
    };

    let role = side
        .get("role")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_lowercase();

    if role.is_empty() {
        return;
    }

    let known = st
        .nodes
        .lock()
        .ok()
        .and_then(|m| m.get(&role_alias(&role)).cloned());

    let Some((node, pc, _)) = known else {
        return;
    };

    let missing = |side: &serde_json::Map<String, serde_json::Value>, field: &str| {
        side.get(field)
            .and_then(|v| v.as_str())
            .map(|s| s.is_empty())
            .unwrap_or(true)
    };

    if missing(side, "node") {
        side.insert("node".to_string(), serde_json::Value::String(node));
    }

    if missing(side, "pc") && !pc.is_empty() {
        side.insert("pc".to_string(), serde_json::Value::String(pc));
    }
}

/// «клиент «ИМЯ-ПК» (номер) → сервер «ИМЯ-ПК» (номер) · файлов 12, папок 2, 84 МБ».
/// Одна строка в журнале отвечает на вопрос «кто что куда копирует».
fn describe(manifest: &serde_json::Value) -> String {
    fn side(manifest: &serde_json::Value, key: &str) -> String {
        let node = manifest.get(key);
        let role = node
            .and_then(|s| s.get("role"))
            .and_then(|v| v.as_str())
            .unwrap_or("?");
        let pc = node.and_then(|s| s.get("pc")).and_then(|v| v.as_str()).unwrap_or("");
        let id = node.and_then(|s| s.get("node")).and_then(|v| v.as_str()).unwrap_or("");

        match (pc.is_empty(), id.is_empty()) {
            (false, false) => format!("{role} «{pc}» ({id})"),
            (false, true) => format!("{role} «{pc}»"),
            (true, false) => format!("{role} ({id})"),
            (true, true) => role.to_string(),
        }
    }

    let files = manifest
        .get("data")
        .and_then(|d| d.get("files"))
        .and_then(|f| f.get("total_files"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let folders = manifest
        .get("data")
        .and_then(|d| d.get("files"))
        .and_then(|f| f.get("total_folders"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let bytes = manifest
        .get("data")
        .and_then(|d| d.get("files"))
        .and_then(|f| f.get("total_bytes"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let direction = manifest
        .get("direction")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    let tail = if files + folders > 0 {
        format!(" · файлов {files}, папок {folders}, {} КБ", bytes / 1024)
    } else {
        String::new()
    };

    let arrow = if direction.is_empty() {
        "→".to_string()
    } else {
        format!("→ ({direction})")
    };

    format!("{} {arrow} {}{tail}", side(manifest, "from"), side(manifest, "to"))
}

// ------------------------------ chunk ------------------------------

pub async fn chunk(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(q): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    if !allowed(&st, &addr, &q) {
        return (StatusCode::UNAUTHORIZED, "нужен вход").into_response();
    }

    let store = match st.clip.as_ref() {
        Some(s) => s.clone(),
        None => return (StatusCode::INTERNAL_SERVER_ERROR, "хранилище недоступно").into_response(),
    };

    let packet_id = q.get("packet").cloned().unwrap_or_default();
    let res_id = match safe_res(&q.get("res_id").cloned().unwrap_or_default()) {
        Some(v) => v,
        None => return (StatusCode::BAD_REQUEST, "плохой res_id").into_response(),
    };
    let index: u64 = q.get("index").and_then(|v| v.parse().ok()).unwrap_or(0);

    if body.is_empty() || body.len() > MAX_CHUNK {
        return (StatusCode::BAD_REQUEST, "кусок пустой или слишком большой").into_response();
    }

    if !packet_id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') || packet_id.is_empty() {
        return (StatusCode::BAD_REQUEST, "плохой id пакета").into_response();
    }

    // Пакет должен существовать и быть живым. Заодно сохраняем манифест:
    // для копирования в папку сервера кусок пишется прямо в целевой файл.
    let manifest = {
        let mut packets = match store.packets.lock() {
            Ok(p) => p,
            Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, "занято").into_response(),
        };

        let packet = match packets.get_mut(&packet_id) {
            Some(p) => p,
            None => return (StatusCode::NOT_FOUND, "пакет неизвестен или просрочен").into_response(),
        };

        if now() > packet.expires || now() > packet.hard_expires {
            return (StatusCode::GONE, "пакет просрочен").into_response();
        }

        packet.state = "uploading".to_string();
        // Скользящий срок: пока куски едут — продлеваем.
        packet.expires = now() + TTL_SEC;
        packet.manifest.clone()
    };

    let direct = match direct_file_plan(&manifest, &res_id) {
        Ok(v) => v,
        Err(e) => {
            mark_packet_failed(&store, &packet_id);
            log_line_path(&st.log_path, &format!("буфер: пакет {packet_id} не принят — {e}"));
            return (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": e}))).into_response();
        }
    };

    let offset = index * 262144;
    let path = match &direct {
        Some(plan) => {
            if offset.saturating_add(body.len() as u64) > plan.size {
                let e = format!("{}: кусок выходит за размер файла", plan.relative);
                mark_packet_failed(&store, &packet_id);
                log_line_path(&st.log_path, &format!("буфер: пакет {packet_id} не принят — {e}"));
                return (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": e}))).into_response();
            }
            if let Some(parent) = plan.dest.parent() {
                if let Err(e) = std::fs::create_dir_all(parent) {
                    let e = format!("{}: не создать папку: {e}", plan.relative);
                    mark_packet_failed(&store, &packet_id);
                    log_line_path(&st.log_path, &format!("буфер: пакет {packet_id} не принят — {e}"));
                    return (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({"ok": false, "error": e}))).into_response();
                }
            }
            plan.dest.clone()
        }
        None => store.dir.join(&packet_id).join(format!("{res_id}.part")),
    };

    // В целевую папку пишем на месте: первый кусок создаёт/перезаписывает
    // файл, следующие дописывают по смещению. Это и есть видимая передача.
    let written = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(index == 0 && direct.is_some())
        .open(&path)
        .and_then(|mut f| {
            f.seek(SeekFrom::Start(offset))?;
            f.write_all(&body)?;
            Ok(body.len() as u64)
        });

    match written {
        Ok(n) => {
            let got_now = if let Ok(mut packets) = store.packets.lock() {
                match packets.get_mut(&packet_id) {
                    Some(p) => {
                        let entry = p.got.entry(res_id.clone()).or_insert(0);
                        *entry += n;
                        Some(*entry)
                    }
                    None => None,
                }
            } else {
                None
            };

            if let Some(plan) = &direct {
                let received = got_now.unwrap_or(0);
                if received > plan.size {
                    let e = format!("{}: принято {received} из {} байт", plan.relative, plan.size);
                    mark_packet_failed(&store, &packet_id);
                    log_line_path(&st.log_path, &format!("буфер: пакет {packet_id} не принят — {e}"));
                    return (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": e}))).into_response();
                }

                // Последний кусок файла: сразу сверяем SHA-256 прямо в цели.
                // Только после этого файл считается принятым; предыдущие
                // завершённые файлы к этому моменту уже лежат в папке.
                if received == plan.size {
                    if let Err(e) = verify_direct_file(plan) {
                        let _ = std::fs::remove_file(&plan.dest);
                        mark_packet_failed(&store, &packet_id);
                        log_line_path(&st.log_path, &format!("буфер: пакет {packet_id} не принят — {e}"));
                        return (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": e}))).into_response();
                    }
                    log_line_path(
                        &st.log_path,
                        &format!(
                            "буфер: пакет {packet_id} — {} принят и записан в {} ({} байт)",
                            plan.relative,
                            plan.dest.display(),
                            plan.size
                        ),
                    );
                }
            }

            let mut answer = serde_json::json!({"ok": true, "res_id": res_id, "got": n, "index": index});
            if let Some(received) = got_now {
                answer["received"] = serde_json::json!(received);
            }
            if let Some(plan) = &direct {
                answer["file_complete"] = serde_json::json!(got_now.unwrap_or(0) >= plan.size);
            }
            Json(answer).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"ok": false, "error": format!("запись куска: {e}")})),
        )
            .into_response(),
    }
}

// ------------------------------ state ------------------------------

#[derive(serde::Deserialize)]
pub struct StateBody {
    pub packet: String,
    pub state: String,
    #[serde(default)]
    pub target_path: String,
    #[serde(default)]
    pub error: String,
    /// Итог вставки: сколько файлов и папок реально легло и сколько это байт.
    #[serde(default)]
    pub files: i64,
    #[serde(default)]
    pub folders: i64,
    #[serde(default)]
    pub bytes: i64,
}

pub async fn set_state(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(q): Query<HashMap<String, String>>,
    Json(b): Json<StateBody>,
) -> Response {
    if !allowed(&st, &addr, &q) {
        return (StatusCode::UNAUTHORIZED, "нужен вход").into_response();
    }

    let store = match st.clip.as_ref() {
        Some(s) => s.clone(),
        None => return (StatusCode::INTERNAL_SERVER_ERROR, "хранилище недоступно").into_response(),
    };

    if !STATES.contains(&b.state.as_str()) {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"ok": false, "error": format!("неизвестное состояние {}", b.state)})),
        )
            .into_response();
    }

    // Перед тем как объявить пакет готовым — проверить файлы по размеру и хешу.
    if b.state == "ready" {
        if let Err(e) = verify(&store, &b.packet) {
            if let Ok(mut packets) = store.packets.lock() {
                if let Some(p) = packets.get_mut(&b.packet) {
                    p.state = "failed".to_string();
                }
            }

            log_line_path(&st.log_path, &format!("буфер: пакет {} не принят — {e}", b.packet));

            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"ok": false, "error": e})),
            )
                .into_response();
        }

        // Проводник: клиент указал папку сервера в target.path. Файлы уже
        // записаны туда поштучно; осталось проверить цель и зафиксировать итог.
        let destination = {
            let packets = match store.packets.lock() {
                Ok(p) => p,
                Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, "занято").into_response(),
            };
            packets.get(&b.packet).and_then(|p| {
                direct_target_path(&p.manifest).map(|target| (target.to_string(), p.manifest.clone()))
            })
        };
        if let Some((target, manifest)) = destination {
            match finish_direct_target(&manifest, &target) {
                Ok((files, folders, bytes)) => {
                    if let Ok(mut packets) = store.packets.lock() {
                        if let Some(packet) = packets.get_mut(&b.packet) {
                            packet.state = "pasted".to_string();
                            packet.target_path = target.clone();
                            if let Some(result) = packet.manifest.get_mut("result").and_then(|v| v.as_object_mut()) {
                                result.insert("path".to_string(), serde_json::Value::String(target.clone()));
                                result.insert("files".to_string(), serde_json::json!(files));
                                result.insert("folders".to_string(), serde_json::json!(folders));
                                result.insert("bytes".to_string(), serde_json::json!(bytes));
                            }
                        }
                    }
                    log_line_path(
                        &st.log_path,
                        &format!("буфер: пакет {} доставлен в {target} — файлов {files}, папок {folders}, {} КБ", b.packet, bytes / 1024),
                    );
                    return Json(serde_json::json!({
                        "ok": true, "state": "pasted", "target_path": target,
                        "files": files, "folders": folders, "bytes": bytes
                    })).into_response();
                }
                Err(e) => {
                    if let Ok(mut packets) = store.packets.lock() {
                        if let Some(packet) = packets.get_mut(&b.packet) {
                            packet.state = "failed".to_string();
                        }
                    }
                    log_line_path(&st.log_path, &format!("буфер: пакет {} не разложен — {e}", b.packet));
                    return (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": e}))).into_response();
                }
            }
        }
    }

    let mut packets = match store.packets.lock() {
        Ok(p) => p,
        Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, "занято").into_response(),
    };

    let packet = match packets.get_mut(&b.packet) {
        Some(p) => p,
        None => return (StatusCode::NOT_FOUND, "пакет неизвестен").into_response(),
    };

    packet.state = b.state.clone();
    if !b.target_path.is_empty() {
        packet.target_path = b.target_path.clone();
    }

    log_line_path(
        &st.log_path,
        &format!(
            "буфер: пакет {} → {}{}",
            b.packet,
            b.state,
            if b.error.is_empty() { String::new() } else { format!(" ({})", b.error) }
        ),
    );

    Json(serde_json::json!({"ok": true, "state": b.state})).into_response()
}

/// Приёмка: у файлов сходится размер и sha256. У папок проверять нечего.
fn verify(store: &ClipStore, packet_id: &str) -> Result<(), String> {
    let (manifest, got) = {
        let packets = store.packets.lock().map_err(|_| "занято".to_string())?;
        let p = packets.get(packet_id).ok_or_else(|| "пакет неизвестен".to_string())?;
        (p.manifest.clone(), p.got.clone())
    };

    let items = manifest
        .get("data")
        .and_then(|d| d.get("files"))
        .and_then(|f| f.get("items"))
        .and_then(|i| i.as_array());

    let items = match items {
        Some(v) => v,
        None => return Ok(()),
    };

    for item in items {
        let kind = item.get("type").and_then(|v| v.as_str()).unwrap_or("file");
        if kind != "file" {
            continue;
        }

        let res_id = match item.get("res_id").and_then(|v| v.as_str()) {
            Some(v) => v,
            None => continue,
        };
        let size = item.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
        let sha = item.get("sha256").and_then(|v| v.as_str()).unwrap_or("").to_lowercase();
        let name = item.get("path").and_then(|v| v.as_str()).unwrap_or(res_id);

        // Для копирования в папку сервера байты уже лежат в цели: проверяем
        // файл там. Готовый файл мог быть пропущен при повторной попытке
        // (already_present), поэтому счётчик принятых кусков здесь не главный.
        let direct = direct_file_plan(&manifest, res_id)?;
        let path = match &direct {
            Some(plan) => {
                let meta = std::fs::metadata(&plan.dest)
                    .map_err(|e| format!("{name}: файл не найден в целевой папке: {e}"))?;
                if !meta.is_file() || meta.len() != size {
                    return Err(format!("{name}: на диске {} из {size} байт", meta.len()));
                }
                plan.dest.clone()
            }
            None => {
                let received = got.get(res_id).copied().unwrap_or(0);
                if received != size {
                    return Err(format!("{name}: принято {received} из {size} байт"));
                }
                store.dir.join(packet_id).join(format!("{res_id}.part"))
            }
        };

        // Пустой файл не присылает ни одного куска — сверяем только хеш пустых данных.
        if size == 0 {
            if !sha.is_empty() && sha != format!("{:x}", Sha256::digest([])) {
                return Err(format!("{name}: хеш не совпал"));
            }
            continue;
        }

        if !sha.is_empty() {
            let real = sha256_of(&path).map_err(|e| format!("{name}: {e}"))?;
            if real != sha {
                return Err(format!("{name}: хеш не совпал"));
            }
        }
    }

    Ok(())
}

fn sha256_of(path: &Path) -> Result<String, String> {
    let mut file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 65536];

    loop {
        let n = file.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }

    Ok(format!("{:x}", hasher.finalize()))
}

/// Путь элемента манифеста внутри папки-получателя: только обычные компоненты,
/// без абсолютных путей, `..` и дисковых префиксов.
fn safe_rel_path(relative: &str) -> Option<PathBuf> {
    if relative.trim().is_empty() {
        return None;
    }
    let clean = relative.replace('/', "\\");
    let mut out = PathBuf::new();
    for component in Path::new(&clean).components() {
        match component {
            Component::Normal(part) => out.push(part),
            _ => return None,
        }
    }
    if out.as_os_str().is_empty() { None } else { Some(out) }
}

/// Куда Проводник пишет «Клиент → Сервер»: только при явной целевой папке.
/// Обычный буфер и «Сервер → Клиент» пользуются внутренним хранилищем пакета.
fn direct_target_path(manifest: &serde_json::Value) -> Option<&str> {
    if manifest.get("direction").and_then(|v| v.as_str()) != Some("client-to-server") {
        return None;
    }
    let target = manifest.pointer("/target/path")?.as_str()?.trim();
    if target.is_empty() { None } else { Some(target) }
}

fn file_items(manifest: &serde_json::Value) -> Option<&Vec<serde_json::Value>> {
    manifest.pointer("/data/files/items")?.as_array()
}

struct DirectFile {
    relative: String,
    dest: PathBuf,
    size: u64,
    sha: String,
}

/// План одного файла «в цель». None — пакет не адресный (буфер/обратная сторона).
fn direct_file_plan(manifest: &serde_json::Value, res_id: &str) -> Result<Option<DirectFile>, String> {
    let root = match direct_target_path(manifest) {
        Some(v) => v,
        None => return Ok(None),
    };
    let items = file_items(manifest).ok_or_else(|| "в манифесте нет списка файлов".to_string())?;
    let item = items
        .iter()
        .find(|item| item.get("res_id").and_then(|v| v.as_str()) == Some(res_id))
        .ok_or_else(|| format!("элемент {res_id} не найден в манифесте"))?;
    let kind = item.get("type").and_then(|v| v.as_str()).unwrap_or("file");
    if kind == "folder" || item.get("empty").and_then(|v| v.as_bool()).unwrap_or(false) {
        return Err(format!("{res_id}: папка не принимает куски данных"));
    }
    let relative = item.get("path").and_then(|v| v.as_str()).unwrap_or("");
    let rel = safe_rel_path(relative).ok_or_else(|| format!("путь недопустим: {relative}"))?;
    let size = item.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
    let sha = item.get("sha256").and_then(|v| v.as_str()).unwrap_or("").to_lowercase();
    Ok(Some(DirectFile {
        relative: relative.to_string(),
        dest: PathBuf::from(root).join(rel),
        size,
        sha,
    }))
}

fn verify_direct_file(plan: &DirectFile) -> Result<(), String> {
    if !plan.sha.is_empty() && sha256_of(&plan.dest)? != plan.sha {
        return Err(format!("{}: хеш не совпал", plan.relative));
    }
    Ok(())
}

fn mark_packet_failed(store: &ClipStore, packet_id: &str) {
    if let Ok(mut packets) = store.packets.lock() {
        if let Some(packet) = packets.get_mut(packet_id) {
            packet.state = "failed".to_string();
        }
    }
}

/// Подготовить цель до первого байта: создать целевую папку, все нужные
/// подпапки и пустые файлы. Обычные файлы не трогаем до их первого куска:
/// так отмена до начала файла не затирает прежнее содержимое цели.
fn prepare_direct_target(manifest: &serde_json::Value) -> Result<(), String> {
    let root = match direct_target_path(manifest) {
        Some(v) => v,
        None => return Ok(()),
    };
    let items = file_items(manifest).ok_or_else(|| "в манифесте нет списка файлов".to_string())?;
    let root = PathBuf::from(root);
    std::fs::create_dir_all(&root).map_err(|e| format!("не создать папку {}: {e}", root.display()))?;

    for item in items {
        let kind = item.get("type").and_then(|v| v.as_str()).unwrap_or("file");
        let relative = item.get("path").and_then(|v| v.as_str()).unwrap_or("");
        let rel = safe_rel_path(relative).ok_or_else(|| format!("путь недопустим: {relative}"))?;
        let dest = root.join(&rel);

        if kind == "folder" || item.get("empty").and_then(|v| v.as_bool()).unwrap_or(false) {
            std::fs::create_dir_all(&dest).map_err(|e| format!("не создать папку {relative}: {e}"))?;
            continue;
        }

        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("не создать папку {relative}: {e}"))?;
        }

        let size = item.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
        if size == 0 {
            let sha = item.get("sha256").and_then(|v| v.as_str()).unwrap_or("").to_lowercase();
            if !sha.is_empty() && sha != format!("{:x}", Sha256::digest([])) {
                return Err(format!("{relative}: хеш пустого файла не совпал"));
            }
            std::fs::write(&dest, []).map_err(|e| format!("не создать {relative}: {e}"))?;
        }
    }
    Ok(())
}

/// res_id файлов, которые уже лежат в цели с нужным размером и SHA-256.
/// Это основа продолжения после обрыва: такие файлы клиент не отправляет заново.
fn already_present_direct(manifest: &serde_json::Value) -> Vec<String> {
    let mut out = Vec::new();
    let root = match direct_target_path(manifest) {
        Some(v) => v,
        None => return out,
    };
    let items = match file_items(manifest) {
        Some(v) => v,
        None => return out,
    };

    for item in items {
        let kind = item.get("type").and_then(|v| v.as_str()).unwrap_or("file");
        if kind == "folder" || item.get("empty").and_then(|v| v.as_bool()).unwrap_or(false) {
            continue;
        }
        let res_id = match item.get("res_id").and_then(|v| v.as_str()) {
            Some(v) if !v.is_empty() => v,
            _ => continue,
        };
        let relative = item.get("path").and_then(|v| v.as_str()).unwrap_or("");
        let rel = match safe_rel_path(relative) {
            Some(v) => v,
            None => continue,
        };
        let size = item.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
        let sha = item.get("sha256").and_then(|v| v.as_str()).unwrap_or("").to_lowercase();
        let dest = PathBuf::from(root).join(rel);
        let meta = match std::fs::metadata(&dest) {
            Ok(v) => v,
            Err(_) => continue,
        };
        if !meta.is_file() || meta.len() != size {
            continue;
        }
        // Без контрольной суммы нельзя утверждать, что файл тот же:
        // кроме заведомо пустых файлов, которые мы только что создали.
        let same = if !sha.is_empty() {
            sha256_of(&dest).map(|real| real == sha).unwrap_or(false)
        } else {
            size == 0
        };
        if same {
            out.push(res_id.to_string());
        }
    }
    out
}

/// Итог «Клиент → Сервер»: файлы уже записаны и проверены поштучно.
/// Ничего не копируем — только убеждаемся, что цель на месте, и считаем итог.
fn finish_direct_target(manifest: &serde_json::Value, target: &str) -> Result<(i64, i64, i64), String> {
    let root = PathBuf::from(target.trim());
    if target.trim().is_empty() {
        return Err("не указана папка получателя".into());
    }
    let items = file_items(manifest).ok_or_else(|| "в манифесте нет списка файлов".to_string())?;
    let mut files = 0i64;
    let mut bytes = 0i64;

    for item in items {
        let kind = item.get("type").and_then(|v| v.as_str()).unwrap_or("file");
        let relative = item.get("path").and_then(|v| v.as_str()).unwrap_or("");
        let rel = safe_rel_path(relative).ok_or_else(|| format!("путь недопустим: {relative}"))?;
        let dest = root.join(&rel);

        if kind == "folder" || item.get("empty").and_then(|v| v.as_bool()).unwrap_or(false) {
            let meta = std::fs::metadata(&dest)
                .map_err(|e| format!("{relative}: папка не создана: {e}"))?;
            if !meta.is_dir() {
                return Err(format!("{relative}: по этому пути не папка"));
            }
            continue;
        }

        let size = item.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
        let meta = std::fs::metadata(&dest)
            .map_err(|e| format!("{relative}: файл не создан: {e}"))?;
        if !meta.is_file() || meta.len() != size {
            return Err(format!("{relative}: на диске {} из {size} байт", meta.len()));
        }
        files += 1;
        bytes += size as i64;
    }

    let folders = manifest
        .pointer("/data/files/total_folders")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    Ok((files, folders as i64, bytes))
}

// ------------------------------ сервер → клиент из Проводника ------------------------------

#[derive(serde::Deserialize)]
pub struct ServerOfferBody {
    pub path: String,
    #[serde(default)]
    pub target: String,
}

/// Собрать пакет из файла/папки на сервере по запросу Проводника клиента.
/// Данные сразу раскладываются в хранилище пакета (без лишнего HTTP-круга),
/// хеши SHA-256 и размеры попадают в манифест; клиент забирает их частями.
#[allow(clippy::too_many_arguments)]
fn walk_server_offer(
    source: &Path,
    rel: &str,
    packet_dir: &Path,
    items: &mut Vec<serde_json::Value>,
    got: &mut HashMap<String, u64>,
    index: &mut u64,
    files: &mut u64,
    folders: &mut u64,
    bytes: &mut u64,
) -> Result<(), String> {
    let mut dirs = Vec::new();
    let mut here = Vec::new();
    let reader = std::fs::read_dir(source).map_err(|e| format!("не прочитать {}: {e}", source.display()))?;
    for entry in reader.flatten() {
        let path = entry.path();
        if path.is_dir() { dirs.push(path); } else if path.is_file() { here.push(path); }
    }
    dirs.sort();
    here.sort();
    *folders += dirs.len() as u64;

    if dirs.is_empty() && here.is_empty() && !rel.is_empty() {
        *index += 1;
        let res_id = format!("r{index:03}");
        items.push(serde_json::json!({
            "res_id": res_id, "type": "folder", "path": rel,
            "name": source.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
            "size": 0, "empty": true
        }));
        got.insert(res_id, 0);
        return Ok(());
    }

    for file in here {
        let name = file.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let child_rel = if rel.is_empty() { name.clone() } else { format!("{rel}\\{name}") };
        let size = std::fs::metadata(&file).map_err(|e| format!("{name}: {e}"))?.len();
        let sha = sha256_of(&file).map_err(|e| format!("{name}: {e}"))?;
        *index += 1;
        let res_id = format!("r{index:03}");
        std::fs::copy(&file, packet_dir.join(format!("{res_id}.part")))
            .map_err(|e| format!("{name}: не сохранить в пакет: {e}"))?;
        got.insert(res_id.clone(), size);
        items.push(serde_json::json!({
            "res_id": res_id, "type": "file", "path": child_rel,
            "name": name, "size": size, "sha256": sha
        }));
        *files += 1;
        *bytes += size;
    }

    for dir in dirs {
        let name = dir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let child_rel = if rel.is_empty() { name } else { format!("{rel}\\{name}") };
        walk_server_offer(&dir, &child_rel, packet_dir, items, got, index, files, folders, bytes)?;
    }
    Ok(())
}

pub async fn server_offer(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(q): Query<HashMap<String, String>>,
    Json(b): Json<ServerOfferBody>,
) -> Response {
    if !allowed(&st, &addr, &q) {
        return (StatusCode::UNAUTHORIZED, Json(serde_json::json!({"ok": false, "error": "нужен вход"}))).into_response();
    }
    let store = match st.clip.as_ref() {
        Some(s) => s.clone(),
        None => return (StatusCode::INTERNAL_SERVER_ERROR, "хранилище недоступно").into_response(),
    };

    let raw = b.path.trim();
    let source = PathBuf::from(raw);
    if raw.is_empty() || !source.exists() {
        return (StatusCode::NOT_FOUND, Json(serde_json::json!({"ok": false, "error": "файл или папка не найдены"}))).into_response();
    }
    if !source.is_dir() && !source.is_file() {
        return (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": "источник не файл и не папка"}))).into_response();
    }

    sweep(&store, &st.log_path);
    let book = st.cfg.read().map(|c| c.book_number.trim().to_string()).unwrap_or_default();
    let id = format!("{}_{}", if book.is_empty() { "server" } else { &book }, chrono::Utc::now().timestamp_millis());
    let packet_dir = store.dir.join(&id);
    if let Err(e) = std::fs::create_dir_all(&packet_dir) {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({"ok": false, "error": format!("папка пакета: {e}")}))).into_response();
    }

    let root_name = source.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| raw.to_string());
    let mut items = Vec::new();
    let mut got = HashMap::new();
    let mut index = 0u64;
    let mut files = 0u64;
    let mut folders = 0u64;
    let mut bytes = 0u64;
    let built = if source.is_dir() {
        walk_server_offer(&source, &root_name, &packet_dir, &mut items, &mut got, &mut index, &mut files, &mut folders, &mut bytes)
    } else {
        let size = std::fs::metadata(&source).map(|m| m.len()).unwrap_or(0);
        let sha = sha256_of(&source).unwrap_or_default();
        index = 1;
        let res_id = "r001".to_string();
        match std::fs::copy(&source, packet_dir.join(format!("{res_id}.part"))) {
            Ok(_) => {
                got.insert(res_id.clone(), size);
                items.push(serde_json::json!({
                    "res_id": res_id, "type": "file", "path": root_name,
                    "name": root_name, "size": size, "sha256": sha
                }));
                files = 1;
                bytes = size;
                Ok(())
            }
            Err(e) => Err(format!("не сохранить файл в пакет: {e}")),
        }
    };
    if let Err(e) = built {
        let _ = std::fs::remove_dir_all(&packet_dir);
        return (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": e}))).into_response();
    }

    let host = std::env::var("COMPUTERNAME").unwrap_or_default();
    let user = std::env::var("USERNAME").unwrap_or_default();
    let created = now();
    let manifest = serde_json::json!({
        "$schema": "sia.clipboard/3",
        "id": id,
        "stage": "stream",
        "direction": "server-to-client",
        "state": "ready",
        "created": chrono::Local::now().format("%Y-%m-%dT%H:%M:%S%.3f%:z").to_string(),
        "expires": chrono::Local::now().checked_add_signed(chrono::Duration::minutes(30))
            .map(|t| t.format("%Y-%m-%dT%H:%M:%S%.3f%:z").to_string()).unwrap_or_default(),
        "from": { "role": "server", "node": book, "pc": host, "user": user, "program": "SiaDeskServer" },
        "to": { "role": "client", "node": "", "pc": "" },
        "kind": "files",
        "formats": ["files"],
        "source": { "path": raw, "name": root_name },
        "target": { "path": b.target },
        "result": { "path": "", "files": 0, "folders": 0, "bytes": 0, "error": "", "finished": null },
        "chunk_size_bytes": 262144,
        "data": { "files": {
            "location": "stream", "mode": "copy", "on_conflict": "rename",
            "total_bytes": bytes, "total_files": files, "total_folders": folders,
            "items": items
        }},
        "count": index, "total_size": bytes
    });
    let pretty = serde_json::to_string_pretty(&manifest).unwrap_or_else(|_| manifest.to_string());
    let _ = std::fs::write(store.dir.join(format!("packet_{id}.json")), &pretty);
    let _ = std::fs::write(packet_dir.join("meta.json"), &pretty);
    if let Ok(mut packets) = store.packets.lock() {
        packets.insert(id.clone(), Packet {
            manifest: manifest.clone(),
            state: "ready".to_string(),
            created,
            expires: created + TTL_SEC,
            hard_expires: created + HARD_TTL_SEC,
            got,
            target_path: String::new(),
        });
    }
    log_line_path(
        &st.log_path,
        &format!("буфер: сервер подготовил пакет {id} — файлов {files}, папок {folders}, {} КБ", bytes / 1024),
    );
    Json(serde_json::json!({"ok": true, "id": id, "manifest": manifest})).into_response()
}

// ------------------------------ pending ------------------------------

pub async fn pending(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !allowed(&st, &addr, &q) {
        return (StatusCode::UNAUTHORIZED, "нужен вход").into_response();
    }

    let store = match st.clip.as_ref() {
        Some(s) => s.clone(),
        None => return (StatusCode::INTERNAL_SERVER_ERROR, "хранилище недоступно").into_response(),
    };

    sweep(&store, &st.log_path);

    // Получатель: "gui" — старое имя хозяина, "server" — новое. Это одна и та же
    // сторона: программа-хозяин на этом ПК. Сравниваем приведённые значения,
    // иначе пакет «клиент → сервер» не видит никто.
    let who = role_alias(&q.get("for").cloned().unwrap_or_else(|| "gui".to_string()));

    let packets = match store.packets.lock() {
        Ok(p) => p,
        Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, "занято").into_response(),
    };

    let mut out = Vec::new();
    for (id, p) in packets.iter() {
        let to = role_alias(
            p.manifest
                .get("to")
                .and_then(|t| t.get("role"))
                .and_then(|r| r.as_str())
                .unwrap_or("server"),
        );
        if to != who {
            continue;
        }
        // «готовый» — данные уже у службы, можно забирать; «объявленный» — данных нет,
        // хозяин попросит клиента их прислать. Остальные состояния не показываем.
        if p.state != "ready" && p.state != "declared" {
            continue;
        }

        out.push(serde_json::json!({
            "id": id,
            "state": p.state,
            "expires": p.expires,
            "manifest": p.manifest,
        }));
    }

    Json(serde_json::json!({"ok": true, "packets": out})).into_response()
}

/// Одна роль — одно имя: "gui" и "server" это хозяин (SiaDeskServer) на этом ПК.
fn role_alias(role: &str) -> String {
    match role {
        "gui" | "server" | "service" => "server".to_string(),
        other => other.to_string(),
    }
}

// ------------------------------ res ------------------------------

pub async fn res(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !allowed(&st, &addr, &q) {
        return (StatusCode::UNAUTHORIZED, "нужен вход").into_response();
    }

    let store = match st.clip.as_ref() {
        Some(s) => s.clone(),
        None => return (StatusCode::INTERNAL_SERVER_ERROR, "хранилище недоступно").into_response(),
    };

    let packet_id = q.get("packet").cloned().unwrap_or_default();
    let res_id = match safe_res(&q.get("res_id").cloned().unwrap_or_default()) {
        Some(v) => v,
        None => return (StatusCode::BAD_REQUEST, "плохой res_id").into_response(),
    };

    if !packet_id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') || packet_id.is_empty() {
        return (StatusCode::BAD_REQUEST, "плохой id пакета").into_response();
    }

    let path = store.dir.join(&packet_id).join(format!("{res_id}.part"));
    let data = match std::fs::read(&path) {
        Ok(d) => d,
        Err(_) => return (StatusCode::NOT_FOUND, "ресурс не найден").into_response(),
    };

    ([(header::CONTENT_TYPE, "application/octet-stream")], data).into_response()
}

// ------------------------------ done ------------------------------

pub async fn done(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(q): Query<HashMap<String, String>>,
    Json(b): Json<StateBody>,
) -> Response {
    if !allowed(&st, &addr, &q) {
        return (StatusCode::UNAUTHORIZED, "нужен вход").into_response();
    }

    let store = match st.clip.as_ref() {
        Some(s) => s.clone(),
        None => return (StatusCode::INTERNAL_SERVER_ERROR, "хранилище недоступно").into_response(),
    };

    let mut packets = match store.packets.lock() {
        Ok(p) => p,
        Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, "занято").into_response(),
    };

    let packet = match packets.get_mut(&b.packet) {
        Some(p) => p,
        None => return (StatusCode::NOT_FOUND, "пакет неизвестен").into_response(),
    };

    packet.state = if b.error.is_empty() { "pasted".to_string() } else { "failed".to_string() };
    if !b.target_path.is_empty() {
        packet.target_path = b.target_path.clone();
    }

    log_line_path(
        &st.log_path,
        &format!(
            "буфер: пакет {} вставлен{}{}{}",
            b.packet,
            if b.target_path.is_empty() { String::new() } else { format!(" в {}", b.target_path) },
            if b.files > 0 || b.folders > 0 {
                format!(" · файлов {}, папок {}, {} КБ", b.files, b.folders, b.bytes / 1024)
            } else {
                String::new()
            },
            if b.error.is_empty() { String::new() } else { format!(" ошибка: {}", b.error) }
        ),
    );

    Json(serde_json::json!({"ok": true, "state": packet.state})).into_response()
}

// ------------------------------ запросы к клиенту ------------------------------

#[derive(serde::Deserialize)]
pub struct ReqBody {
    pub packet: String,
    pub res_id: String,
}

/// Хозяин просит клиента отдать элемент пакета.
pub async fn request(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(q): Query<HashMap<String, String>>,
    Json(b): Json<ReqBody>,
) -> Response {
    if !allowed(&st, &addr, &q) {
        return (StatusCode::UNAUTHORIZED, "нужен вход").into_response();
    }

    let store = match st.clip.as_ref() {
        Some(s) => s.clone(),
        None => return (StatusCode::INTERNAL_SERVER_ERROR, "хранилище недоступно").into_response(),
    };

    if let Ok(mut list) = store.requests.lock() {
        if !list.iter().any(|(p, r)| p == &b.packet && r == &b.res_id) {
            list.push((b.packet.clone(), b.res_id.clone()));
        }
    }

    log_line_path(&st.log_path, &format!("буфер: запрос клиенту {} / {}", b.packet, b.res_id));

    Json(serde_json::json!({"ok": true})).into_response()
}

/// Клиент спрашивает: что мне отдать?
pub async fn requests(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !allowed(&st, &addr, &q) {
        return (StatusCode::UNAUTHORIZED, "нужен вход").into_response();
    }

    let store = match st.clip.as_ref() {
        Some(s) => s.clone(),
        None => return (StatusCode::INTERNAL_SERVER_ERROR, "хранилище недоступно").into_response(),
    };

    let list = match store.requests.lock() {
        Ok(l) => l.clone(),
        Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, "занято").into_response(),
    };

    let items: Vec<serde_json::Value> = list
        .iter()
        .map(|(p, r)| serde_json::json!({"packet": p, "res_id": r}))
        .collect();

    Json(serde_json::json!({"ok": true, "requests": items})).into_response()
}

/// Клиент отчитался: элемент отдан.
pub async fn request_done(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(q): Query<HashMap<String, String>>,
    Json(b): Json<ReqBody>,
) -> Response {
    if !allowed(&st, &addr, &q) {
        return (StatusCode::UNAUTHORIZED, "нужен вход").into_response();
    }

    let store = match st.clip.as_ref() {
        Some(s) => s.clone(),
        None => return (StatusCode::INTERNAL_SERVER_ERROR, "хранилище недоступно").into_response(),
    };

    if let Ok(mut list) = store.requests.lock() {
        list.retain(|(p, r)| !(p == &b.packet && r == &b.res_id));
    }

    Json(serde_json::json!({"ok": true})).into_response()
}
