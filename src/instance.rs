/* MIT License · Copyright (c) 2026 Elena Me, SiaGlobe, SiaPLC. Source: http://siaplc.ru · Part of SIA GLOBE Ecosystem. · MANIFEST-CODE-MIT */
// instance.rs — идентификаторы экземпляра и паспорта этапа 1.
//
// Формат один: <UnixTime секунды>-<GUID в нижнем регистре>.
// ID экземпляра создаётся один раз при старте процесса и не сохраняется:
// новый запуск службы = новый экземпляр. ID паспорта создаётся на каждый
// захват буфера и тоже никогда не повторяется.

use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

/// Новый <UnixTime>-<GUID>.
pub fn new_id() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let mut b = [0u8; 16];
    rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut b);
    // RFC 4122 версия 4, вариант 10xx.
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();

    format!(
        "{secs}-{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// ID именно этого запущенного экземпляра службы.
pub fn instance_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(new_id).as_str()
}

/// Проверка идентификатора перед использованием как имени файла:
/// только ASCII-буквы/цифры/дефис, начинается с цифр UnixTime.
pub fn valid_id(id: &str) -> bool {
    if id.is_empty() || id.len() > 80 || !id.is_ascii() {
        return false;
    }
    let Some((stamp, rest)) = id.split_once('-') else { return false; };
    if stamp.len() < 9 || !stamp.chars().all(|c| c.is_ascii_digit()) {
        return false;
    }
    rest.len() >= 8 && rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}
