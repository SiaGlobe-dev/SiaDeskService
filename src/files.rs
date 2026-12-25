/* MIT License · Copyright (c) 2026 Elena Me, SiaGlobe, SiaPLC. Source: http://siaplc.ru · Part of SIA GLOBE Ecosystem. · MANIFEST-CODE-MIT */
//! Файлы сервера для навигатора в клиенте: список папки, чтение файла,
//! запись файла и создание папки. Как WinCommander: слева сервер, справа клиент.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use axum::body::Body;
use axum::extract::{ConnectInfo, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::StreamExt;
use tokio::io::AsyncWriteExt;

use crate::clipboard::allowed;
use crate::http::AppState;

/// Системные папки, которые в навигаторе не показываем: в них нечего делать
/// обычному человеку, а дерево от них распухает.
const SKIP_DIRS: [&str; 17] = [
    "windows",
    "users",
    "program files",
    "program files (x86)",
    "programdata",
    "$recycle.bin",
    "system volume information",
    "recovery",
    "perflogs",
    "msocache",
    "config.msi",
    "$windows.~bt",
    "$windows.~ws",
    "documents and settings",
    "one drive",
    "onedrive",
    "$sysreset",
];

/// Системная или скрытая папка — такую не показываем.
fn skip_dir(path: &Path, name: &str) -> bool {
    let lower = name.to_lowercase();

    if SKIP_DIRS.iter().any(|s| *s == lower) {
        return true;
    }

    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;

        const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
        const FILE_ATTRIBUTE_SYSTEM: u32 = 0x4;

        if let Ok(meta) = std::fs::metadata(path) {
            let attrs = meta.file_attributes();

            if attrs & FILE_ATTRIBUTE_HIDDEN != 0 || attrs & FILE_ATTRIBUTE_SYSTEM != 0 {
                return true;
            }
        }
    }

    false
}

/// Одна запись списка: папка или файл.
fn entry_json(path: &Path, is_dir: bool) -> serde_json::Value {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        // Для корня диска имени нет — берём «C:\».
        .unwrap_or_else(|| path.to_string_lossy().to_string());

    let meta = std::fs::metadata(path).ok();

    let size = meta.as_ref().map(|m| if m.is_dir() { 0 } else { m.len() }).unwrap_or(0);

    let modified = meta
        .as_ref()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);

    serde_json::json!({
        "name": name,
        "path": path.to_string_lossy(),
        "dir": is_dir,
        "size": size,
        "modified": modified
    })
}

/// Список папки. Пустой path — список дисков этого ПК.
pub async fn list(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !allowed(&st, &addr, &q) {
        return (StatusCode::UNAUTHORIZED, "нужен вход").into_response();
    }

    let raw = q.get("path").cloned().unwrap_or_default().trim().to_string();

    // Пустой путь — корень: показываем диски.
    if raw.is_empty() {
        let mut roots = Vec::new();

        for letter in b'A'..=b'Z' {
            let drive = format!("{}:\\", letter as char);
            let path = PathBuf::from(&drive);

            if path.exists() {
                roots.push(entry_json(&path, true));
            }
        }

        return Json(serde_json::json!({
            "ok": true,
            "path": "",
            "parent": "",
            "roots": roots,
            "dirs": [],
            "files": []
        }))
        .into_response();
    }

    let path = PathBuf::from(&raw);

    if !path.exists() {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"ok": false, "error": "нет такой папки"})),
        )
            .into_response();
    }

    if !path.is_dir() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"ok": false, "error": "это файл, а не папка"})),
        )
            .into_response();
    }

    let mut dirs: Vec<serde_json::Value> = Vec::new();
    let mut files: Vec<serde_json::Value> = Vec::new();

    match std::fs::read_dir(&path) {
        Ok(reader) => {
            for item in reader.flatten() {
                let item_path = item.path();


                if item_path.is_dir() {
                    let name = item.file_name().to_string_lossy().to_string();

                    if skip_dir(&item_path, &name) {
                        continue;
                    }

                    dirs.push(entry_json(&item_path, true));
                } else {
                    files.push(entry_json(&item_path, false));
                }
            }
        }
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"ok": false, "error": format!("не прочитать папку: {e}")})),
            )
                .into_response();
        }
    }

    dirs.sort_by(|a, b| {
        let an = a["name"].as_str().unwrap_or("").to_lowercase();
        let bn = b["name"].as_str().unwrap_or("").to_lowercase();
        an.cmp(&bn)
    });

    files.sort_by(|a, b| {
        let an = a["name"].as_str().unwrap_or("").to_lowercase();
        let bn = b["name"].as_str().unwrap_or("").to_lowercase();
        an.cmp(&bn)
    });

    let parent = path
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();

    crate::config::log_line_path(
        &st.log_path,
        &format!("файлы: список {} (папок {}, файлов {})", path.display(), dirs.len(), files.len()),
    );

    Json(serde_json::json!({
        "ok": true,
        "path": path.to_string_lossy(),
        "parent": parent,
        "roots": [],
        "dirs": dirs,
        "files": files
    }))
    .into_response()
}

/// Отдать файл целиком.
pub async fn get(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !allowed(&st, &addr, &q) {
        return (StatusCode::UNAUTHORIZED, "нужен вход").into_response();
    }

    let raw = q.get("path").cloned().unwrap_or_default();
    if raw.trim().is_empty() {
        return (StatusCode::BAD_REQUEST, "не указан путь").into_response();
    }

    let path = PathBuf::from(raw.trim());

    if !path.is_file() {
        return (StatusCode::NOT_FOUND, "файла нет").into_response();
    }

    let data = match std::fs::read(&path) {
        Ok(d) => d,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, format!("не прочитать: {e}")).into_response(),
    };

    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "file.bin".to_string());

    crate::config::log_line_path(
        &st.log_path,
        &format!("файлы: отдан {} ({} байт)", path.display(), data.len()),
    );

    let mut reply = data.into_response();
    reply.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/octet-stream"),
    );

    if let Ok(value) = header::HeaderValue::from_str(&format!("attachment; filename*=UTF-8''{}", url_escape(&name))) {
        reply.headers_mut().insert(header::CONTENT_DISPOSITION, value);
    }

    reply
}

/// Принять файл и записать по пути.
///
/// Тело читаем ПОТОКОМ и сразу пишем на диск: файл любого размера проходит
/// целиком. Раньше тело собиралось в память экстрактором Bytes, а у него
/// встроенный предел 2 МБ — всё, что больше, служба отвергала с 413,
/// и копирование «много файлов» заканчивалось одним-двумя мелкими.
pub async fn put(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(q): Query<HashMap<String, String>>,
    body: Body,
) -> Response {
    if !allowed(&st, &addr, &q) {
        return (StatusCode::UNAUTHORIZED, "нужен вход").into_response();
    }

    let raw = q.get("path").cloned().unwrap_or_default();
    if raw.trim().is_empty() {
        return (StatusCode::BAD_REQUEST, "не указан путь").into_response();
    }

    let path = PathBuf::from(raw.trim());

    if path.is_dir() {
        return (StatusCode::BAD_REQUEST, "по этому пути папка").into_response();
    }

    if let Some(parent) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"ok": false, "error": format!("не создать папку: {e}")})),
            )
                .into_response();
        }
    }

    // Файл создаём сразу: даже если приём прервётся, на диске останется
    // ровно принятая часть, а не мусор в памяти.
    let mut file = match tokio::fs::File::create(&path).await {
        Ok(f) => f,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"ok": false, "error": format!("не создать файл: {e}")})),
            )
                .into_response();
        }
    };

    let mut stream = body.into_data_stream();
    let mut total: u64 = 0;

    while let Some(next) = stream.next().await {
        let chunk = match next {
            Ok(chunk) => chunk,
            Err(e) => {
                crate::config::log_line_path(
                    &st.log_path,
                    &format!("файлы: приём {} прерван после {} байт — {e}", path.display(), total),
                );

                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({
                        "ok": false,
                        "error": format!("приём прерван после {total} байт: {e}"),
                        "size": total
                    })),
                )
                    .into_response();
            }
        };

        if let Err(e) = file.write_all(&chunk).await {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"ok": false, "error": format!("не записать: {e}")})),
            )
                .into_response();
        }

        total += chunk.len() as u64;
    }

    if let Err(e) = file.flush().await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"ok": false, "error": format!("не дописать на диск: {e}")})),
        )
            .into_response();
    }

    drop(file);

    crate::config::log_line_path(
        &st.log_path,
        &format!("файлы: принят {} ({} байт)", path.display(), total),
    );

    Json(serde_json::json!({"ok": true, "path": path.to_string_lossy(), "size": total}))
        .into_response()
}

/// Создать папку (нужно при переносе дерева).
pub async fn mkdir(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !allowed(&st, &addr, &q) {
        return (StatusCode::UNAUTHORIZED, "нужен вход").into_response();
    }

    let raw = q.get("path").cloned().unwrap_or_default();
    if raw.trim().is_empty() {
        return (StatusCode::BAD_REQUEST, "не указан путь").into_response();
    }

    let path = PathBuf::from(raw.trim());

    match std::fs::create_dir_all(&path) {
        Ok(_) => {
            crate::config::log_line_path(&st.log_path, &format!("файлы: создана папка {}", path.display()));
            Json(serde_json::json!({"ok": true, "path": path.to_string_lossy()})).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"ok": false, "error": format!("не создать папку: {e}")})),
        )
            .into_response(),
    }
}

/// Экранирование имени файла для Content-Disposition.
fn url_escape(name: &str) -> String {
    let mut out = String::new();

    for byte in name.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(*byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }

    out
}
