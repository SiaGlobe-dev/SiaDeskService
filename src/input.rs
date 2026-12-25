/* MIT License · Copyright (c) 2026 Elena Me, SiaGlobe, SiaPLC. Source: http://siaplc.ru · Part of SIA GLOBE Ecosystem. · MANIFEST-CODE-MIT */
// input.rs — удалённое управление: приём простых текстовых команд и инъекция
// в Windows через SendInput. Без сложных пакетов — одна команда на строку.
//
// Протокол (текст, разделитель — пробел, конец строки \n):
//   AUTH <token>      — токен сессии (обязательно, первая строка)
//   m <ax> <ay>       — переместить мышь (0..65535 по виртуальному столу)
//   d <ax> <ay> <b>   — кнопка вниз  (b: 1=лево, 2=право, 3=середина)
//   u <ax> <ay> <b>   — кнопка вверх
//   w <delta>         — колесо (шаги, + вверх)
//   k <vk> <down>     — клавиша по виртуальному коду VK (down: 1/0)
//   t <codepoint>     — напечатать символ Unicode (нажатие+отпускание)
//   R                 — принудительно отпустить все модификаторы (Ctrl/Shift/Alt/Win)

use windows_sys::Win32::UI::HiDpi::{
    SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows_sys::Win32::UI::WindowsAndMessaging::SetCursorPos;
use windows_sys::Win32::Foundation::GetLastError;

use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
    MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
    MOUSEEVENTF_WHEEL, MOUSEINPUT,
};

use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::time::Duration;

/// Порт мини-API службы (session 0), через который посылается SAS.
pub const CAD_PORT: u16 = 48826;

/// Когда последний раз ввод пришёл ИЗ ПРОСМОТРА (пересланный клик).
/// Нужно, чтобы сервер не рисовал своё меню на пересланный правый клик.
static REMOTE_INPUT_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Когда последний раз SendInput не принял ввод (для анти-спам журнала).
static LAST_SEND_FAIL_MS: AtomicU64 = AtomicU64::new(0);

fn clock() -> &'static std::time::Instant {
    static S: OnceLock<std::time::Instant> = OnceLock::new();
    S.get_or_init(std::time::Instant::now)
}

fn mark_remote_input() {
    REMOTE_INPUT_MS.store(
        clock().elapsed().as_millis() as u64,
        std::sync::atomic::Ordering::SeqCst,
    );
}

/// Сколько миллисекунд назад был пересланный клик (очень много, если его не было).
pub fn remote_input_age_ms() -> u64 {
    let now = clock().elapsed().as_millis() as u64;
    let last = REMOTE_INPUT_MS.load(std::sync::atomic::Ordering::SeqCst);
    if last == 0 {
        u64::MAX / 2
    } else {
        now.saturating_sub(last)
    }
}

/// Служба (session 0) держит этот мини-сервер: он выполняет SendSAS.
/// Из session 1 (worker / поток ввода) SAS НЕ срабатывает — поэтому идём в службу.
pub fn serve_cad(port: u16) {
    let listener = match TcpListener::bind(("127.0.0.1", port)) {
        Ok(l) => l,
        Err(e) => {
            ilog(&format!("CAD: служба не открыла порт {port}: {e}"));
            return;
        }
    };
    ilog(&format!("CAD: служба слушает 127.0.0.1:{port} (session 0)"));
    // Политику применяем один раз при старте службы (не на каждую команду).
    ensure_software_sas();
    apply_policy();
    for conn in listener.incoming() {
        let mut s = match conn {
            Ok(s) => s,
            Err(_) => continue,
        };
        let mut buf = [0u8; 1024];
        let _ = s.read(&mut buf);
        let req = String::from_utf8_lossy(&buf);
        let path = req.split_whitespace().nth(1).unwrap_or("/").to_string();
        let body = if path.starts_with("/send") {
            let ok = send_sas_direct(0);
            format!("{{\"ok\":{ok}}}")
        } else {
            "{\"ok\":true,\"session\":0}".to_string()
        };
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = s.write_all(resp.as_bytes());
        let _ = s.flush();
    }
}

/// Попросить SAS у службы (session 0). None — служба недоступна.
fn sas_via_service() -> Option<bool> {
    let addr = SocketAddr::from(([127, 0, 0, 1], CAD_PORT));
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_millis(500)).ok()?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(12)));
    s.write_all(b"GET /send HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .ok()?;
    let mut resp = String::new();
    s.read_to_string(&mut resp).ok()?;
    Some(resp.contains("\"ok\":true"))
}

/// Поток ввода: перед SendInput привязывается к активному входному столу
/// (OpenInputDesktop + SetThreadDesktop) — тогда клики/клавиши попадают на экран
/// входа/блокировки (Winlogon), а не только на обычный стол пользователя.
static IN_TX: OnceLock<Sender<String>> = OnceLock::new();

fn in_tx() -> &'static Sender<String> {
    IN_TX.get_or_init(|| {
        let (tx, rx) = channel::<String>();
        let _ = std::thread::Builder::new()
            .name("siadesk-input".into())
            .spawn(move || input_loop(rx));
        tx
    })
}

fn input_loop(rx: Receiver<String>) {
    let mut cur_desk = String::new();
    let mut announced = false;
    while let Ok(line) = rx.recv() {
        let name = crate::dxgi::input_desktop_name();
        if !announced {
            announced = true;
            ilog(&format!(
                "ввод: поток запущен, elevated={}, активный стол «{name}»",
                crate::service::is_elevated()
            ));
        }
        if name != cur_desk {
            let _ = crate::dxgi::attach_input_desktop();
            cur_desk = name;
        }
        exec_line(&line);
    }
}

/// Принять команду ввода (строка) и выполнить её в потоке ввода — так ввод
/// привязывается к активному столу (в т.ч. экран входа Windows).
pub fn handle_line(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() {
        return false;
    }
    in_tx().send(t.to_string()).is_ok()
}

unsafe fn send(inputs: &[INPUT]) {
    if !inputs.is_empty() {
        let sent = SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            std::mem::size_of::<INPUT>() as i32,
        );
        if sent != inputs.len() as u32 {
            let now_ms = clock().elapsed().as_millis() as u64;
            let last = LAST_SEND_FAIL_MS.load(Ordering::Relaxed);
            if last == 0 || now_ms.saturating_sub(last) > 2000 {
                LAST_SEND_FAIL_MS.store(now_ms, Ordering::Relaxed);
                let err = GetLastError();
                ilog(&format!(
                    "ввод: SendInput принял {sent} из {} — ошибка Windows {err}; проверьте уровень прав службы (UIPI)",
                    inputs.len()
                ));
            }
        }
    }
}

fn mouse_input(dx: i32, dy: i32, data: u32, flags: u32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn key_input(vk: u16, scan: u16, flags: u32) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

/// «Расширенные» клавиши (стрелки, Insert/Delete/Home/End/PgUp/PgDn, Win-клавиши).
fn is_extended(vk: u16) -> bool {
    matches!(vk, 0x21..=0x2E | 0x5B | 0x5C | 0x5D | 0x6F)
}

/// Человекочитаемое имя виртуального кода клавиши — для понятного лога
/// (что именно нажали: Alt+F4, Ctrl+A и т.п.).
fn vk_name(vk: u16) -> String {
    let s = match vk {
        0x10 => "Shift",
        0xA0 => "LShift",
        0xA1 => "RShift",
        0x11 => "Ctrl",
        0xA2 => "LCtrl",
        0xA3 => "RCtrl",
        0x12 => "Alt",
        0xA4 => "LAlt",
        0xA5 => "RAlt",
        0x5B => "LWin",
        0x5C => "RWin",
        0x1B => "Esc",
        0x09 => "Tab",
        0x0D => "Enter",
        0x20 => "Space",
        0x2E => "Delete",
        0x2D => "Insert",
        0x24 => "Home",
        0x23 => "End",
        0x21 => "PgUp",
        0x22 => "PgDn",
        0x25 => "Left",
        0x26 => "Up",
        0x27 => "Right",
        0x28 => "Down",
        0x2C => "PrintScreen",
        0x70 => "F1",
        0x71 => "F2",
        0x72 => "F3",
        0x73 => "F4",
        0x74 => "F5",
        0x75 => "F6",
        0x76 => "F7",
        0x77 => "F8",
        0x78 => "F9",
        0x79 => "F10",
        0x7A => "F11",
        0x7B => "F12",
        0xBB => "+",
        0xBD => "-",
        0xBE => "=",
        0xBF => "/",
        b if (0x41..=0x5A).contains(&b) => return ((b as u8) as char).to_string(),
        b if (0x30..=0x39).contains(&b) => return ((b as u8) as char).to_string(),
        _ => return format!("VK 0x{vk:02X}"),
    };
    s.to_string()
}

/// Абсолютное перемещение: координаты 0..65535 по всему виртуальному столу.
///
/// Важно: SendInput с MOUSEEVENTF_ABSOLUTE попадает в «логический» экран
/// (при масштабе 125% это 1536×960 из 1920×1200) — правая и нижняя четверть
/// становились недостижимы, а клик уезжал на 20%. SetCursorPos работает
/// в физических пикселях, поэтому двигаем курсор им, а кнопки жмём на месте.
fn move_abs(ax: i32, ay: i32) {
    let ax = ax.clamp(0, 65535);
    let ay = ay.clamp(0, 65535);

    // Контекст DPI ставим на САМ ПОТОК: рабочий процесс службы запускается из
    // session 0, и его поток ввода остаётся «не знающим про DPI» — тогда Windows
    // отдаёт ему логический экран 1536×960 вместо 1920×1200 (масштаб 125%),
    // правая и нижняя часть экрана недостижимы, а клик уезжает на 20%.
    unsafe {
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    let (vx, vy, vw, vh) = crate::monitor::virtual_rect();
    let w = (vw - 1).max(1) as f64;
    let h = (vh - 1).max(1) as f64;
    let x = vx + (ax as f64 / 65535.0 * w).round() as i32;
    let y = vy + (ay as f64 / 65535.0 * h).round() as i32;

    unsafe {
        SetCursorPos(x, y);
    }
}

/// Пересчёт координат из кадра в координаты виртуального стола.
/// `mon > 0` — картинка показывает один монитор (ТЗ 28.10.2026), координаты
/// нормализованы внутри него; иначе — весь виртуальный стол, как раньше.
fn map_point(ax: i32, ay: i32, mon: u32) -> (i32, i32) {
    let ax = ax.clamp(0, 65535);
    let ay = ay.clamp(0, 65535);
    if mon == 0 {
        return (ax, ay);
    }
    let Some(m) = crate::monitor::get(mon) else {
        return (ax, ay);
    };
    let (vx, vy, vw, vh) = crate::monitor::virtual_rect();
    let fx = ax as f64 / 65535.0;
    let fy = ay as f64 / 65535.0;
    let px = (m.x - vx) as f64 + fx * m.w as f64;
    let py = (m.y - vy) as f64 + fy * m.h as f64;
    let nx = (px / vw as f64 * 65535.0).round() as i32;
    let ny = (py / vh as f64 * 65535.0).round() as i32;
    (nx.clamp(0, 65535), ny.clamp(0, 65535))
}

fn move_abs_mon(ax: i32, ay: i32, mon: u32) {
    let (x, y) = map_point(ax, ay, mon);
    move_abs(x, y);
}

fn button_mon(ax: i32, ay: i32, b: u32, down: bool, mon: u32) {
    let (x, y) = map_point(ax, ay, mon);
    move_abs(x, y);
    let flags = match (b, down) {
        (1, true) => MOUSEEVENTF_LEFTDOWN,
        (1, false) => MOUSEEVENTF_LEFTUP,
        (2, true) => MOUSEEVENTF_RIGHTDOWN,
        (2, false) => MOUSEEVENTF_RIGHTUP,
        (3, true) => MOUSEEVENTF_MIDDLEDOWN,
        (3, false) => MOUSEEVENTF_MIDDLEUP,
        _ => return,
    };
    // Курсор уже стоит в нужной точке (SetCursorPos выше), поэтому здесь — только
    // нажатие: без MOVE и без ABSOLUTE, иначе Windows снова применит свой масштаб.
    let inp = mouse_input(0, 0, 0, flags);
    unsafe { send(&[inp]) };
}

fn wheel(delta: i32) {
    let inp = mouse_input(0, 0, (delta * 120) as u32, MOUSEEVENTF_WHEEL);
    unsafe { send(&[inp]) };
}

/// Горячая комбинация: нажать клавиши по порядку, выдержать паузу, отпустить
/// в обратном порядке. Модификатор реально удерживается в момент нажатия.
fn hotkey(vks: &[u16]) {
    if vks.is_empty() {
        return;
    }
    let names: Vec<String> = vks.iter().map(|v| vk_name(*v)).collect();
    ilog(&format!("keys: хоткей {}", names.join("+")));
    let downs: Vec<INPUT> = vks
        .iter()
        .map(|&vk| key_input(vk, 0, if is_extended(vk) { KEYEVENTF_EXTENDEDKEY } else { 0 }))
        .collect();
    let ups: Vec<INPUT> = vks
        .iter()
        .rev()
        .map(|&vk| {
            let mut f = KEYEVENTF_KEYUP;
            if is_extended(vk) {
                f |= KEYEVENTF_EXTENDEDKEY;
            }
            key_input(vk, 0, f)
        })
        .collect();
    unsafe { send(&downs) };
    std::thread::sleep(std::time::Duration::from_millis(25));
    unsafe { send(&ups) };
}

fn key_vk(vk: u16, down: bool) {
    let mut flags = 0u32;
    if !down {
        flags |= KEYEVENTF_KEYUP;
    }
    if is_extended(vk) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    let inp = key_input(vk, 0, flags);
    unsafe { send(&[inp]) };
}

/// Отпускание клавиши по скан-коду (wVk=0, KEYEVENTF_SCANCODE). Нужно, чтобы
/// отпустить именно физическую клавишу: левую/правую (Alt/Shift/Ctrl/Win) —
/// по одному VK Windows не всегда «отлипает».
fn key_scan(scan: u16, extended: bool, down: bool) {
    let mut flags = KEYEVENTF_SCANCODE;
    if !down {
        flags |= KEYEVENTF_KEYUP;
    }
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    let inp = key_input(0, scan, flags);
    unsafe { send(&[inp]) };
}

/// Принудительно отпустить все модификаторы (обе стороны) — «отлипание».
fn release_modifiers() {
    ilog("keys: отпускаю все модификаторы (Ctrl/Shift/Alt/Win)");
    // Левые/правые по скан-кодам.
    key_scan(0x1D, false, false); // Left Ctrl
    key_scan(0x1D, true, false); // Right Ctrl
    key_scan(0x2A, false, false); // Left Shift
    key_scan(0x36, false, false); // Right Shift
    key_scan(0x38, false, false); // Left Alt
    key_scan(0x38, true, false); // Right Alt
    key_scan(0x5B, true, false); // Left Win
    key_scan(0x5C, true, false); // Right Win
    // И по виртуальным кодам — на случай, если ОС ждёт VK.
    for vk in [0x10u16, 0x11, 0x12, 0x5B, 0x5C, 0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5] {
        key_vk(vk, false);
    }
}

fn type_unicode(ch: u16) {
    if let Some(c) = char::from_u32(ch as u32) {
        if !c.is_control() {
            ilog(&format!("keys: символ «{c}»"));
        }
    }
    let down = key_input(0, ch, KEYEVENTF_UNICODE);
    let up = key_input(0, ch, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP);
    unsafe { send(&[down, up]) };
}

/// Разобрать и выполнить одну команду. Возвращает true, если строка распознана.
fn exec_line(line: &str) -> bool {
    let mut it = line.split_whitespace();
    let cmd = match it.next() {
        Some(c) => c,
        None => return false,
    };
    // Логируем все команды, кроме частых перемещений мыши — чтобы видеть,
    // что именно приходит (в т.ч. старые команды k от необновлённого клиента).
    if cmd != "m" {
        ilog(&format!("input: {line}"));
    }
    match cmd {
        "m" => {
            let ax = it.next().and_then(|v| v.parse::<i32>().ok()).unwrap_or(-1);
            let ay = it.next().and_then(|v| v.parse::<i32>().ok()).unwrap_or(-1);
            let mon = it.next().and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
            if ax >= 0 && ay >= 0 {
                move_abs_mon(ax, ay, mon);
                true
            } else {
                false
            }
        }
        "d" | "u" => {
            let ax = it.next().and_then(|v| v.parse::<i32>().ok()).unwrap_or(-1);
            let ay = it.next().and_then(|v| v.parse::<i32>().ok()).unwrap_or(-1);
            let b = it.next().and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
            let mon = it.next().and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
            if ax >= 0 && ay >= 0 {
                mark_remote_input();
                button_mon(ax, ay, b, cmd == "d", mon);
                true
            } else {
                false
            }
        }
        "w" => {
            let d = it.next().and_then(|v| v.parse::<i32>().ok()).unwrap_or(0);
            wheel(d);
            true
        }
        "k" => {
            let vk = it.next().and_then(|v| v.parse::<u16>().ok()).unwrap_or(0);
            let down = it.next().map(|v| v != "0").unwrap_or(true);
            if vk > 0 {
                ilog(&format!(
                    "keys: клавиша {} {} (VK {vk})",
                    vk_name(vk),
                    if down { "вниз" } else { "вверх" }
                ));
                key_vk(vk, down);
                true
            } else {
                false
            }
        }
        // Горячая комбинация целиком: h <vk1> <vk2> ... — нажать все по порядку,
        // отпустить в обратном порядке. Отправляем ДВУМЯ SendInput с паузой,
        // поэтому модификатор (Ctrl/Alt/Shift) реально удерживается в момент
        // нажатия основной клавиши. Так работают хоткеи (Ctrl+A, Ctrl+±, …).
        "h" => {
            let vks: Vec<u16> = it.filter_map(|v| v.parse::<u16>().ok()).filter(|v| *v > 0).collect();
            if vks.is_empty() {
                false
            } else {
                hotkey(&vks);
                true
            }
        }
        // ИМЕНОВАННЫЕ команды панели — ТЕКСТОМ (как RUNCTRLALTDEL). Только они
        // и ходят по сети от клиента к службе; коды клавиш напрямую панель не шлёт.
        "RUNCTRLA" => { hotkey(&[17, 65]); true }
        "RUNCTRLC" => { hotkey(&[17, 67]); true }
        "RUNCTRLV" => { hotkey(&[17, 86]); true }
        "RUNCTRLX" => { hotkey(&[17, 88]); true }
        "RUNCTRLINSERT" => { hotkey(&[17, 45]); true }
        "RUNSHIFTINSERT" => { hotkey(&[16, 45]); true }
        "RUNCTRLPLUS" => { hotkey(&[17, 187]); true }
        "RUNCTRLMINUS" => { hotkey(&[17, 189]); true }
        "RUNALTTAB" => { hotkey(&[18, 9]); true }
        "RUNWIN" => { hotkey(&[91]); true }
        "RUNWIND" => { hotkey(&[91, 68]); true }
        "RUNCTRLSHIFTESC" => { hotkey(&[17, 16, 27]); true }
        "RUNALTF4" => { hotkey(&[18, 115]); true }
        "RUNESC" => { hotkey(&[27]); true }
        "RUNPRTSCR" => { hotkey(&[44]); true }
        "RUNTAB" => { hotkey(&[9]); true }
        "t" => {
            let cp = it.next().and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
            if let Some(ch) = char::from_u32(cp) {
                let mut buf = [0u16; 2];
                for u in ch.encode_utf16(&mut buf).iter() {
                    type_unicode(*u);
                }
                true
            } else {
                false
            }
        }
        "R" => {
            release_modifiers();
            true
        }
        // Ctrl+Alt+Del (Secure Attention Sequence) — только через SendSAS из sas.dll.
        // Через SendInput SAS послать нельзя (ОС блокирует). Требуется ещё политика
        // «SoftwareSASGeneration» — включаем её сами (процесс идёт под SYSTEM).
        "S" => {
            ilog("CAD: получена команда S — посылаю SendSAS");
            send_sas();
            true
        }
        // Точная команда от клиента: ровно "RUNCTRLALTDEL" — посылаем Ctrl+Alt+Del.
        // Логируем саму строку, чтобы было видно, что команда пришла именно так.
        "RUNCTRLALTDEL" => {
            ilog("CAD: получена команда RUNCTRLALTDEL — посылаю SendSAS");
            send_sas();
            true
        }
        _ => false,
    }
}

/// Включить политику «SoftwareSASGeneration» (нужна для SendSAS). Значение 3 —
/// разрешить и службам, и приложениям. Требует прав администратора/SYSTEM.
fn ensure_software_sas() {
    use std::os::windows::process::CommandExt;
    let out = std::process::Command::new("reg")
        .args([
            "add",
            "HKLM\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Policies\\System",
            "/v",
            "SoftwareSASGeneration",
            "/t",
            "REG_DWORD",
            "/d",
            "3",
            "/f",
        ])
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .output();
    match out {
        Ok(o) => ilog(&format!(
            "CAD: SoftwareSASGeneration -> {} ({})",
            o.status,
            String::from_utf8_lossy(&o.stdout).trim()
        )),
        Err(e) => ilog(&format!("CAD: не удалось задать SoftwareSASGeneration: {e}")),
    }
}

/// Применить политику немедленно (gpupdate) — один раз при старте службы.
fn apply_policy() {
    use std::os::windows::process::CommandExt;
    let _ = std::process::Command::new("gpupdate")
        .args(["/target:computer", "/force"])
        .creation_flags(0x0800_0000)
        .output();
    ilog("CAD: gpupdate выполнен");
}

/// Прямой вызов SendSAS. Работает только из session 0 (служба).
fn send_sas_direct(as_user: i32) -> bool {
    ensure_software_sas();
    let name = wide("sas.dll");
    unsafe {
        let lib = windows_sys::Win32::System::LibraryLoader::LoadLibraryW(name.as_ptr());
        if lib.is_null() {
            ilog("CAD: sas.dll не загрузилась");
            return false;
        }
        let proc =
            windows_sys::Win32::System::LibraryLoader::GetProcAddress(lib, b"SendSAS\0".as_ptr());
        match proc {
            Some(f) => {
                let f: extern "system" fn(i32) = std::mem::transmute(f);
                f(as_user);
                ilog(&format!("CAD: SendSAS({as_user}) вызван (session 0)"));
                true
            }
            None => {
                ilog("CAD: SendSAS в sas.dll не найдена");
                false
            }
        }
        // sas.dll не выгружаем — он системный, держим до конца процесса.
    }
}

/// Послать Ctrl+Alt+Del. Сначала — через службу (session 0), иначе сами.
pub fn send_sas() -> bool {
    match sas_via_service() {
        Some(ok) => {
            ilog(&format!("CAD: через службу → {ok}"));
            ok
        }
        None => {
            ilog("CAD: служба недоступна — пробую напрямую");
            send_sas_direct(0)
        }
    }
}

/// Небольшой лог ввода рядом с EXE — чтобы видеть, доходят ли команды.
pub(crate) fn ilog(msg: &str) {
    use std::io::Write;
    let p = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|d| d.join("siadesk_input.log")));
    if let Some(p) = p {
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&p) {
            let _ = writeln!(f, "[{}] {}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"), msg);
        }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}
