/* MIT License · Copyright (c) 2026 Elena Me, SiaGlobe, SiaPLC. Source: http://siaplc.ru · Part of SIA GLOBE Ecosystem. · MANIFEST-CODE-MIT */
// monitor.rs — список мониторов этого ПК (ТЗ «выбор монитора удалённого ПК», 28.10.2026).
// Порядок — как в «Параметры экрана» Windows; координаты физические (процесс DPI-aware).

use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::RECT;
use windows_sys::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN,
};

/// Флаг «основной монитор» (в windows-sys константа не экспортирована).
const MONITORINFOF_PRIMARY: u32 = 1;

#[derive(Clone, Debug)]
pub struct Mon {    /// 1, 2, 3… — номер для запроса `mon=N` (0 зарезервирован под «все мониторы»).
    pub index: u32,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub primary: bool,
    pub name: String,
}

unsafe extern "system" fn enum_proc(
    hmon: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    data: isize,
) -> i32 {
    let list = &mut *(data as *mut Vec<Mon>);
    let mut mi: MONITORINFOEXW = std::mem::zeroed();
    mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    if GetMonitorInfoW(hmon, &mut mi as *mut MONITORINFOEXW as *mut MONITORINFO) != 0 {
        let r = mi.monitorInfo.rcMonitor;
        let name = String::from_utf16_lossy(&mi.szDevice)
            .trim_end_matches('\0')
            .to_string();
        list.push(Mon {
            index: 0,
            x: r.left,
            y: r.top,
            w: (r.right - r.left).max(1),
            h: (r.bottom - r.top).max(1),
            primary: (mi.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0,
            name,
        });
    }
    1 // продолжаем перечисление
}

fn enumerate() -> Vec<Mon> {
    let mut v: Vec<Mon> = Vec::new();
    unsafe {
        EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            Some(enum_proc),
            &mut v as *mut Vec<Mon> as isize,
        );
    }
    // Стабильный порядок: слева направо, сверху вниз (как в «Параметры экрана»).
    v.sort_by_key(|m| (m.x, m.y));
    for (i, m) in v.iter_mut().enumerate() {
        m.index = i as u32 + 1;
    }
    v
}

// Список мониторов кэшируется на пару секунд: перемещение мыши не должно
// каждый раз пересчитывать весь набор мониторов.
static CACHE: Mutex<Option<(Instant, Vec<Mon>)>> = Mutex::new(None);

pub fn list() -> Vec<Mon> {
    let mut g = match CACHE.lock() {
        Ok(g) => g,
        Err(_) => return enumerate(),
    };
    if let Some((at, v)) = g.as_ref() {
        if at.elapsed() < Duration::from_secs(2) {
            return v.clone();
        }
    }
    let v = enumerate();
    *g = Some((Instant::now(), v.clone()));
    v
}

pub fn get(index: u32) -> Option<Mon> {
    list().into_iter().find(|m| m.index == index)
}

/// Виртуальный рабочий стол (объединение всех мониторов).
pub fn virtual_rect() -> (i32, i32, i32, i32) {
    unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1),
            GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1),
        )
    }
}

/// JSON-описание списка для API.
pub fn json() -> serde_json::Value {
    let (vx, vy, _, _) = virtual_rect();
    serde_json::json!({
        "ok": true,
        "virtual": { "x": vx, "y": vy },
        "monitors": list().iter().map(|m| serde_json::json!({
            "index": m.index,
            "name": format!("Монитор {}", m.index),
            "device": m.name,
            "primary": m.primary,
            "x": m.x, "y": m.y, "w": m.w, "h": m.h
        })).collect::<Vec<_>>()
    })
}
