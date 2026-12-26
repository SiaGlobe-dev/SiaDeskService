/* MIT License · Copyright (c) 2026 Elena Me, SiaGlobe, SiaPLC. Source: http://siaplc.ru · Part of SIA GLOBE Ecosystem. · MANIFEST-CODE-MIT */
// auth.rs — учётные данные SiaDeskService: несколько пользователей, роли.
//
// Безопасность хранения (публичная программа — пользователь должен доверять):
//   • Пароли НЕ хранятся в открытом виде. Файл credentials.bin — это блоб,
//     зашифрованный мастер-ключом ОС Windows через DPAPI (Scope::Machine).
//   • Привязка к компьютеру — на уровне ОС: расшифровать можно только на
//     том же ПК, где файл создан. Скопированный на другую машину
//     credentials.bin не откроется — там нет ключей этой ОС.
//   • Свой ключ придумывать не нужно — его даёт Windows.
//
// Формат блоба (до шифрования): UTF-8 JSON
//   { "users": [ { "login": "...", "pass": "...", "role": "admin|view",
//                  "enabled": true }, ... ] }
//
// Роли:
//   "admin" — полный доступ: экран, поток и удалённое управление (мышь/клавиатура).
//   "view"  — только просмотр: экран и поток, управление запрещено. Порт управления и /SiaDesk/input
//             пропускают командующий только роли admin.
//
// Миграция: старый файл «login\0password» на лету превращается в одного
// пользователя с ролью admin (владелец) и перезаписывается в новом формате.

use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};

use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use windows_dpapi::{decrypt_data, encrypt_data, Scope};

pub const ROLE_ADMIN: &str = "admin";
pub const ROLE_VIEW: &str = "view";

pub fn creds_path(exe_dir: &Path) -> PathBuf {
    exe_dir.join("credentials.bin")
}

pub fn is_registered(exe_dir: &Path) -> bool {
    creds_path(exe_dir).exists()
}

/// Пользователь: логин, пароль (внутри зашифрованного блоба), роль, вкл/выкл.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct User {
    pub login: String,
    pub pass: String,
    #[serde(default = "default_role")]
    pub role: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// Пусто — можно с любого адреса; иначе только с этого IP.
    #[serde(default)]
    pub allowed_ip: String,
}

fn default_role() -> String {
    ROLE_ADMIN.to_string()
}
fn default_enabled() -> bool {
    true
}

/// Пользователь без пароля — для ответа API и страницы настроек.
#[derive(Debug, Clone, Serialize)]
pub struct UserInfo {
    pub login: String,
    pub role: String,
    pub enabled: bool,
    #[serde(default)]
    pub allowed_ip: String,
    /// Владелец (нулевой пользователь, создан при первой настройке).
    /// Его нельзя выключить/понизить — на странице нет кнопки «Выключить».
    pub owner: bool,
}

/// Дополнительный клиент для локальной таблицы в SiaDeskServer. Пароль наружу
/// не отдаётся: UI показывает только «задан» и статус, менять — через форму.
#[derive(Debug, Clone, Serialize)]
pub struct ClientInfo {
    pub login: String,
    pub role: String,
    pub enabled: bool,
    pub allowed_ip: String,
    pub password_set: bool,
}

#[derive(Default, Serialize, Deserialize)]
struct Store {
    #[serde(default)]
    users: Vec<User>,
    /// Ключи доверенных устройств. Пустой список — старый режим: вход только
    /// по логину/паролю (нужен для первой настройки).
    #[serde(default)]
    devices: Vec<Device>,
}

/// Ключ одного устройства. В credentials.bin лежат только соль и хеш —
/// сам ключ показывается владельцу один раз при создании.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub salt: String,
    pub hash: String,
    pub created_at: String,
    #[serde(default)]
    pub revoked: bool,
    #[serde(default)]
    pub last_used: String,
}

/// Устройство без секретов — для списка в настройках.
#[derive(Debug, Clone, Serialize)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
    pub created_at: String,
    pub revoked: bool,
    pub last_used: String,
}

fn read_store(exe_dir: &Path) -> Store {
    let path = creds_path(exe_dir);
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(_) => return Store::default(),
    };
    let dec = match decrypt_data(&bytes, Scope::Machine, None) {
        Ok(d) => d,
        Err(_) => return Store::default(),
    };
    // Новый формат — JSON.
    if let Ok(s) = serde_json::from_slice::<Store>(&dec) {
        return s;
    }
    // Старый формат «login\0password» → один владелец с ролью admin.
    if let Some((login, pass)) = split_blob(&dec) {
        let store = Store {
            users: vec![User {
                login: login.to_string(),
                pass: pass.to_string(),
                role: ROLE_ADMIN.to_string(),
                enabled: true,
                allowed_ip: String::new(),
            }],
            devices: Vec::new(),
        };
        // Тут же мигрируем файл в новый формат.
        let _ = write_store(exe_dir, &store);
        return store;
    }
    Store::default()
}

fn write_store(exe_dir: &Path, store: &Store) -> Result<(), String> {
    let data = serde_json::to_vec(store).map_err(|e| format!("сериализация: {e}"))?;
    let enc = encrypt_data(&data, Scope::Machine, None)
        .map_err(|e| format!("DPAPI-шифрование не удалось: {e:?}"))?;
    std::fs::write(creds_path(exe_dir), &enc).map_err(|e| e.to_string())
}

fn split_blob(blob: &[u8]) -> Option<(&str, &str)> {
    let n = blob.iter().position(|&b| b == 0)?;
    Some((
        std::str::from_utf8(&blob[..n]).ok()?,
        std::str::from_utf8(&blob[n + 1..]).ok()?,
    ))
}

/// Логин/пароль владельца (первый пользователь) — для реле в режиме «Книга офиса»,
/// когда у подключения не заданы свои учётные данные.
pub fn owner_credentials(exe_dir: &Path) -> Option<(String, String)> {
    read_store(exe_dir)
        .users
        .into_iter()
        .find(|u| u.enabled)
        .map(|u| (u.login, u.pass))
}

/// Логин первого пользователя — подсказка на странице входа.
pub fn stored_login(exe_dir: &Path) -> String {
    read_store(exe_dir)
        .users
        .first()
        .map(|u| u.login.clone())
        .unwrap_or_default()
}

/// Полный доступный список (логин, роль, вкл/выкл) — без паролей.
pub fn list_users(exe_dir: &Path) -> Vec<UserInfo> {
    read_store(exe_dir)
        .users
        .into_iter()
        .enumerate()
        .map(|(i, u)| UserInfo {
            login: u.login,
            role: u.role,
            enabled: u.enabled,
            allowed_ip: u.allowed_ip,
            owner: i == 0,
        })
        .collect()
}

/// Регистрация владельца (первый пользователь, роль admin). Когда пользователи
/// уже есть и `force` — меняет логин/пароль ПЕРВОГО пользователя (владельца).
/// Окно «смена логина и пароля» в трее меняет именно владельца.
pub fn register(exe_dir: &Path, login: &str, password: &str, force: bool) -> Result<(), String> {
    let login = login.trim();
    validate(login, password)?;
    let mut store = read_store(exe_dir);
    if store.users.is_empty() {
        store.users.push(User {
            login: login.to_string(),
            pass: password.to_string(),
            role: ROLE_ADMIN.to_string(),
            enabled: true,
            allowed_ip: String::new(),
        });
        return write_store(exe_dir, &store);
    }
    if force {
        // Смена владельца: новые логин/пароль, роль и доступность не трогаем.
        store.users[0].login = login.to_string();
        store.users[0].pass = password.to_string();
        return write_store(exe_dir, &store);
    }
    Err("Уже зарегистрировано. Войдите или откройте окно регистрации с сервера.".into())
}

/// Добавить нового пользователя: логин, пароль, роль (admin/view).
pub fn add_user(exe_dir: &Path, login: &str, password: &str, role: &str) -> Result<(), String> {
    let login = login.trim();
    validate(login, password)?;
    let role = if role == ROLE_VIEW { ROLE_VIEW } else { ROLE_ADMIN }.to_string();
    let mut store = read_store(exe_dir);
    if store.users.is_empty() {
        return Err("Сначала зарегистрируйте владельца (первая настройка)".into());
    }
    if store.users.iter().any(|u| u.login.eq_ignore_ascii_case(&login)) {
        return Err("Такой логин уже есть".into());
    }
    store.users.push(User {
        login: login.to_string(),
        pass: password.to_string(),
        role,
        enabled: true,
        allowed_ip: String::new(),
    });
    write_store(exe_dir, &store)
}

/// Таблица дополнительных клиентов: все пользователи, кроме владельца (индекс 0).
pub fn list_clients(exe_dir: &Path) -> Vec<ClientInfo> {
    read_store(exe_dir)
        .users
        .into_iter()
        .skip(1)
        .map(|u| ClientInfo {
            login: u.login,
            role: u.role,
            enabled: u.enabled,
            allowed_ip: u.allowed_ip,
            password_set: !u.pass.is_empty(),
        })
        .collect()
}

fn normalize_allowed_ip(value: &str) -> Result<String, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    match trimmed.parse::<IpAddr>() {
        Ok(ip) => Ok(ip.to_string()),
        Err(_) => Err("Разрешённый IP должен быть адресом, например 127.0.0.1".into()),
    }
}

fn validate_client(login: &str, password: Option<&str>) -> Result<(), String> {
    let count = login.chars().count();
    if count == 0 {
        return Err("Логин не может быть пустым".into());
    }
    if count > 64 {
        return Err("Логин — не длиннее 64 символов".into());
    }
    if login.chars().any(|c| c == '\0' || c.is_control()) {
        return Err("Недопустимые символы в логине".into());
    }
    if let Some(pass) = password {
        if pass.is_empty() {
            return Err("Пароль не может быть пустым".into());
        }
        if pass.chars().count() > 256 {
            return Err("Пароль — не длиннее 256 символов".into());
        }
        if pass.contains('\0') {
            return Err("Недопустимые символы в пароле".into());
        }
    }
    Ok(())
}

/// Добавить или изменить дополнительного клиента.
/// `original_login` пуст — новая запись; иначе обновляем существующую.
/// Пустой `password` при обновлении сохраняет прежний пароль.
pub fn save_client(
    exe_dir: &Path,
    original_login: &str,
    login: &str,
    password: &str,
    allowed_ip: &str,
    enabled: Option<bool>,
) -> Result<(), String> {
    let login = login.trim();
    let original = original_login.trim();
    let ip = normalize_allowed_ip(allowed_ip)?;
    validate_client(
        login,
        if original.is_empty() || !password.is_empty() { Some(password) } else { None },
    )?;

    let mut store = read_store(exe_dir);
    if store.users.is_empty() {
        return Err("Сначала зарегистрируйте владельца (первая настройка)".into());
    }

    if original.is_empty() {
        if store.users.iter().any(|u| u.login.eq_ignore_ascii_case(login)) {
            return Err("Такой логин уже есть".into());
        }
        store.users.push(User {
            login: login.to_string(),
            pass: password.to_string(),
            role: ROLE_ADMIN.to_string(),
            enabled: enabled.unwrap_or(true),
            allowed_ip: ip,
        });
        return write_store(exe_dir, &store);
    }

    let Some(index) = store.users.iter().position(|u| u.login == original) else {
        return Err("Дополнительный клиент не найден".into());
    };
    if index == 0 {
        return Err("Владелец меняется в карточке владельца, а не в таблице дополнительных клиентов".into());
    }
    if store
        .users
        .iter()
        .enumerate()
        .any(|(i, u)| i != index && u.login.eq_ignore_ascii_case(login))
    {
        return Err("Такой логин уже есть".into());
    }

    let user = &mut store.users[index];
    user.login = login.to_string();
    if !password.is_empty() {
        user.pass = password.to_string();
    }
    user.allowed_ip = ip;
    if let Some(on) = enabled {
        user.enabled = on;
    }
    write_store(exe_dir, &store)
}

/// Удалить дополнительного клиента. Владельца (индекс 0) удалить нельзя.
pub fn delete_client(exe_dir: &Path, login: &str) -> Result<(), String> {
    let mut store = read_store(exe_dir);
    let Some(index) = store.users.iter().position(|u| u.login == login) else {
        return Err("Дополнительный клиент не найден".into());
    };
    if index == 0 {
        return Err("Владельца нельзя удалить из таблицы дополнительных клиентов".into());
    }
    store.users.remove(index);
    write_store(exe_dir, &store)
}

fn validate(login: &str, password: &str) -> Result<(), String> {
    if login.chars().count() < 3 {
        return Err("Логин — не короче 3 символов".into());
    }
    if password.chars().count() < 6 {
        return Err("Пароль — не короче 6 символов".into());
    }
    if login.contains('\0') || password.contains('\0') {
        return Err("Недопустимые символы в логине или пароле".into());
    }
    Ok(())
}

/// Включить/выключить пользователя (временная блокировка без удаления).
pub fn set_enabled(exe_dir: &Path, login: &str, enabled: bool) -> Result<(), String> {
    let mut store = read_store(exe_dir);
    let admin_count = store.users.iter().filter(|x| x.role == ROLE_ADMIN).count();
    let mut found = false;
    for u in store.users.iter_mut() {
        if u.login == login {
            if u.role == ROLE_ADMIN && admin_count <= 1 {
                return Err("Нельзя выключить единственного владельца (admin)".into());
            }
            u.enabled = enabled;
            found = true;
            break;
        }
    }
    if !found {
        return Err("Пользователь не найден".into());
    }
    write_store(exe_dir, &store)
}

/// Сменить роль пользователя (admin → просмотр и обратно).
pub fn set_role(exe_dir: &Path, login: &str, role: &str) -> Result<(), String> {
    let role = if role == ROLE_VIEW { ROLE_VIEW } else { ROLE_ADMIN }.to_string();
    let mut store = read_store(exe_dir);
    let admin_count = store.users.iter().filter(|x| x.role == ROLE_ADMIN).count();
    let mut found = false;
    for u in store.users.iter_mut() {
        if u.login == login {
            if role == ROLE_VIEW && u.role == ROLE_ADMIN && admin_count <= 1 {
                return Err("Нельзя понизить единственного владельца (admin)".into());
            }
            u.role = role;
            found = true;
            break;
        }
    }
    if !found {
        return Err("Пользователь не найден".into());
    }
    write_store(exe_dir, &store)
}

/// Проверка входа. Ok(Some(user)) — успех (с ролью); Ok(None) — неверный логин,
/// неверный пароль или пользователь выключен; Err — нет регистрации/ошибка файла.
pub fn verify(exe_dir: &Path, login: &str, password: &str) -> Result<Option<UserInfo>, String> {
    verify_from(exe_dir, login, password, IpAddr::V4(Ipv4Addr::LOCALHOST))
}

/// Проверка входа с учётом разрешённого IP дополнительного клиента.
pub fn verify_from(
    exe_dir: &Path,
    login: &str,
    password: &str,
    peer: IpAddr,
) -> Result<Option<UserInfo>, String> {
    let store = read_store(exe_dir);
    if !crate::auth::is_registered(exe_dir) || store.users.is_empty() {
        return Err("Не зарегистрировано".into());
    }
    for (i, u) in store.users.into_iter().enumerate() {
        if u.login == login.trim() {
            if !u.enabled {
                return Ok(None);
            }
            if !u.allowed_ip.trim().is_empty() {
                match u.allowed_ip.trim().parse::<IpAddr>() {
                    Ok(allowed) if allowed == peer => {}
                    _ => return Ok(None),
                }
            }
            if u.pass == password {
                return Ok(Some(UserInfo {
                    login: u.login,
                    role: u.role,
                    enabled: true,
                    allowed_ip: u.allowed_ip,
                    owner: i == 0,
                }));
            }
            return Ok(None);
        }
    }
    Ok(None)
}

/// Сброс регистрации (удаляет credentials.bin). Только локально.
pub fn reset(exe_dir: &Path) -> Result<(), String> {
    let path = creds_path(exe_dir);
    if path.exists() {
        std::fs::remove_file(&path).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Случайный токен сессии (32 байта, hex).
pub fn new_token() -> String {
    let mut b = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut b);
    hex(&b)
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for x in bytes {
        s.push_str(&format!("{x:02x}"));
    }
    s
}

fn now_text() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

/// Соль + многораундовый SHA-256. Ключ устройства — 256-битный случайный,
/// поэтому этого достаточно; пароли пользователей — отдельный будущий слой.
fn hash_key(salt: &str, key: &str) -> String {
    let mut h = Sha256::digest(format!("{salt}:{key}").as_bytes());
    for _ in 0..20_000 {
        let mut d = Sha256::new();
        d.update(salt.as_bytes());
        d.update(&h);
        h = d.finalize();
    }
    hex(&h)
}

fn ct_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..a.len() {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

/// Есть ли хотя бы один действующий ключ устройства.
/// Ключ устройства обязателен всегда — без исключений для LAN, localhost
/// или отсутствия активных устройств. Если ключей ещё нет, вход закрыт,
/// пока владелец не создаст ключ локальным пультом SiaDeskServer.
pub fn devices_required(_exe_dir: &Path) -> bool {
    true
}

/// Список устройств без соли, хеша и самого ключа.
pub fn list_devices(exe_dir: &Path) -> Vec<DeviceInfo> {
    read_store(exe_dir)
        .devices
        .into_iter()
        .map(|d| DeviceInfo {
            id: d.id,
            name: d.name,
            created_at: d.created_at,
            revoked: d.revoked,
            last_used: d.last_used,
        })
        .collect()
}

/// Создать ключ устройства. Возвращает (устройство, ключ) — ключ показывается
/// ОДИН раз и на сервере не сохраняется.
pub fn create_device(exe_dir: &Path, name: &str) -> Result<(DeviceInfo, String), String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("Нужно имя устройства".into());
    }
    if name.chars().count() > 80 {
        return Err("Имя устройства — не длиннее 80 символов".into());
    }

    let mut store = read_store(exe_dir);
    if store.users.is_empty() {
        return Err("Сначала зарегистрируйте владельца".into());
    }

    let mut key_b = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut key_b);
    let key = hex(&key_b);
    let mut salt_b = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut salt_b);
    let salt = hex(&salt_b);
    let mut id_b = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut id_b);
    let id = hex(&id_b);

    let device = Device {
        id,
        name: name.to_string(),
        salt: salt.clone(),
        hash: hash_key(&salt, &key),
        created_at: now_text(),
        revoked: false,
        last_used: String::new(),
    };
    let info = DeviceInfo {
        id: device.id.clone(),
        name: device.name.clone(),
        created_at: device.created_at.clone(),
        revoked: false,
        last_used: String::new(),
    };
    // Соль и хеш ключа — в реестр магазина: по нему сайт пускает к DEBUG-архивам.
    register_update_key(exe_dir, &device);
    store.devices.push(device);
    write_store(exe_dir, &store)?;
    Ok((info, key))
}

/// Отозвать ключ устройства. Уже выданные сессии гасятся в http.rs по DeviceId.
pub fn revoke_device(exe_dir: &Path, id: &str) -> Result<(), String> {
    let mut store = read_store(exe_dir);
    let mut found = false;
    for d in store.devices.iter_mut() {
        if d.id == id {
            d.revoked = true;
            found = true;
            break;
        }
    }
    if !found {
        return Err("Устройство не найдено".into());
    }
    write_store(exe_dir, &store)?;
    // Отзыв ключа закрывает и обновления: запись помечается в реестре магазина.
    if let Some(device) = store.devices.iter().find(|d| d.id == id) {
        register_update_key(exe_dir, device);
    }
    Ok(())
}

/// Проверить ключ устройства по всем действующим ключам. Возвращает устройство,
/// чтобы журнал и сессия знали, с какого устройства пришёл вход.
pub fn verify_device(exe_dir: &Path, key: &str) -> Result<Option<DeviceInfo>, String> {
    let key = key.trim();
    if key.is_empty() {
        return Ok(None);
    }
    let mut store = read_store(exe_dir);
    for d in store.devices.iter_mut() {
        if d.revoked {
            continue;
        }
        if ct_eq(&hash_key(&d.salt, key), &d.hash) {
            d.last_used = now_text();
            let info = DeviceInfo {
                id: d.id.clone(),
                name: d.name.clone(),
                created_at: d.created_at.clone(),
                revoked: false,
                last_used: d.last_used.clone(),
            };
            let _ = write_store(exe_dir, &store);
            return Ok(Some(info));
        }
    }
    Ok(None)
}

/// Все ключи устройств — в реестр магазина: выданные раньше тоже должны открывать
/// DEBUG-архивы снаружи. Вызывается при старте службы.
pub fn sync_update_keys(exe_dir: &Path) {
    let store = read_store(exe_dir);
    for device in store.devices.iter() {
        register_update_key(exe_dir, device);
    }
}
// ─────────────── ключи для обновлений (DEBUG-архивы снаружи) ───────────────

#[derive(Default, Serialize, Deserialize)]
struct DebugKeyStore {
    #[serde(default)]
    keys: Vec<DebugKey>,
}

/// Запись реестра магазина: id, имя, соль и хеш ключа. Сам ключ сюда не попадает.
#[derive(Clone, Serialize, Deserialize)]
struct DebugKey {
    id: String,
    name: String,
    salt: String,
    hash: String,
    created_at: String,
    #[serde(default)]
    revoked: bool,
}

/// Файл реестра из config.json службы (`debug_keys`); пусто — ничего не пишем.
fn debug_keys_path(exe_dir: &Path) -> Option<PathBuf> {
    let cfg = crate::config::Config::load(&exe_dir.join("config.json"));
    let path = cfg.debug_keys.trim().to_string();
    if path.is_empty() {
        None
    } else {
        Some(PathBuf::from(path))
    }
}

/// Ключ устройства — он же ключ обновлений: магазин пускает по нему к DEBUG-архивам
/// снаружи, тем же ключом человек подключается из чужой сети. В реестр идут только
/// соль и хеш — сам ключ на диске магазина не лежит.
fn register_update_key(exe_dir: &Path, device: &Device) {
    let Some(path) = debug_keys_path(exe_dir) else {
        return;
    };

    let mut store: DebugKeyStore = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();

    if let Some(existing) = store.keys.iter_mut().find(|k| k.id == device.id) {
        existing.name = device.name.clone();
        existing.salt = device.salt.clone();
        existing.hash = device.hash.clone();
        existing.revoked = device.revoked;
    } else {
        store.keys.push(DebugKey {
            id: device.id.clone(),
            name: device.name.clone(),
            salt: device.salt.clone(),
            hash: device.hash.clone(),
            created_at: device.created_at.clone(),
            revoked: device.revoked,
        });
    }

    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(text) = serde_json::to_string_pretty(&store) {
        let _ = std::fs::write(&path, text);
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("siadesk_auth_{name}"));
        let _ = std::fs::remove_dir_all(&d);
        let _ = std::fs::create_dir_all(&d);
        d
    }

    #[test]
    fn owner_and_extra_users() {
        let d = dir("owner");
        // Владелец (первая настройка) — admin.
        register(&d, "elena", "super_secret", false).unwrap();
        assert!(is_registered(&d));
        assert_eq!(stored_login(&d), "elena");
        // Добавляем «только просмотр».
        add_user(&d, "slava", "slava_pass_1", ROLE_VIEW).unwrap();
        add_user(&d, "kirill", "kirill_pass_1", "admin").unwrap();
        // Вход владельца и гостя.
        let me = verify(&d, "elena", "super_secret").unwrap().unwrap();
        assert_eq!(me.role, ROLE_ADMIN);
        let guest = verify(&d, "slava", "slava_pass_1").unwrap().unwrap();
        assert_eq!(guest.role, ROLE_VIEW);
        // Неверные пароли.
        assert!(verify(&d, "elena", "wrong").unwrap().is_none());
        assert!(verify(&d, "slava", "wrong").unwrap().is_none());
        assert!(verify(&d, "goose", "slava_pass_1").unwrap().is_none());
        // Дубликат логина (с любым регистром).
        assert!(add_user(&d, "SLAVA", "x", ROLE_VIEW).is_err());
        // Список без паролей.
        let list = list_users(&d);
        assert_eq!(list.len(), 3);
        assert!(list.iter().all(|u| u.role == ROLE_ADMIN || u.role == ROLE_VIEW));
        // Выключить гостя — вход запрещён, запись остаётся.
        set_enabled(&d, "slava", false).unwrap();
        assert!(verify(&d, "slava", "slava_pass_1").unwrap().is_none());
        set_enabled(&d, "slava", true).unwrap();
        assert!(verify(&d, "slava", "slava_pass_1").unwrap().is_some());
        // Нельзя выключить/понизить единственного владельца.
        // Сначала понижаем kirill до view — теперь elena единственный admin.
        set_role(&d, "kirill", ROLE_VIEW).unwrap();
        assert!(set_enabled(&d, "elena", false).is_err());
        assert!(set_role(&d, "elena", ROLE_VIEW).is_err());
        // Смена владельца (force) — логин и пароль обновляются.
        register(&d, "elena2", "new_pass_1", true).unwrap();
        assert!(verify(&d, "elena2", "new_pass_1").unwrap().is_some());
        assert!(verify(&d, "elena", "super_secret").unwrap().is_none());
        // Сброс.
        reset(&d).unwrap();
        assert!(!is_registered(&d));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn dpapi_roundtrip_migrates_legacy() {
        let d = dir("migrate");
        // Старый формат: «login\0password» в DPAPI.
        let blob = {
            let mut b = b"elena".to_vec();
            b.push(0);
            b.extend_from_slice(b"old_pass_1");
            encrypt_data(&b, Scope::Machine, None).unwrap()
        };
        std::fs::write(creds_path(&d), &blob).unwrap();
        // Чтение превращает его во владельца admin и перезаписывает в JSON.
        let me = verify(&d, "elena", "old_pass_1").unwrap().unwrap();
        assert_eq!(me.role, ROLE_ADMIN);
        assert_eq!(list_users(&d).len(), 1);
        let _ = std::fs::remove_dir_all(&d);
    }
}
