/* MIT License · Copyright (c) 2026 Elena Me, SiaGlobe, SiaPLC. Source: http://siaplc.ru · Part of SIA GLOBE Ecosystem. · MANIFEST-CODE-MIT */
// capture.rs — захват экрана ТОЛЬКО через GDI (BitBlt + GetDIBits).
// Рассчитан на Windows Server 2019 (без WGC/DXGI-зависимостей).
//
// Режимы:
//   "high"    — весь виртуальный рабочий стол (все мониторы) в физических
//               пикселях, без обрезки: SM_XVIRTUALSCREEN/SM_CXVIRTUALSCREEN.
//   "primary" — только основной монитор.
//
// Точность: процесс объявляется DPI-aware (Per-Monitor V2), поэтому экранный
// DC отдаёт физические пиксели без масштабирования. Масштаб scale = dpi/96.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};

/// Рисовать системный курсор прямо в кадр. По умолчанию — НЕТ: курсор шлём
/// отдельным лёгким сообщением, клиент рисует свой. Тогда движение мыши не
/// «грязнит» плитки и не раздувает трафик. Включение — настройкой.
static DRAW_CURSOR: AtomicBool = AtomicBool::new(false);

pub fn set_draw_cursor(on: bool) {
    DRAW_CURSOR.store(on, Ordering::Relaxed);
}
pub fn draw_cursor() -> bool {
    DRAW_CURSOR.load(Ordering::Relaxed)
}

// ===================== демо-кадр (рисует сама служба) =====================
// Включили демо — кадры рисует модуль demo.rs (шарики, часы, тумблер), а реальный
// экран не снимается вовсе. Выключили — снова настоящий экран.

use windows_sys::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetDIBits,
    ReleaseDC, SelectObject, SetBrushOrgEx, SetStretchBltMode, StretchBlt, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, CAPTUREBLT, COLORONCOLOR, DIB_RGB_COLORS, SRCCOPY,
};
use windows_sys::Win32::UI::HiDpi::{
    GetDpiForSystem, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows_sys::Win32::Foundation::POINT;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DrawIconEx, GetCursorInfo, GetCursorPos, GetSystemMetrics, LoadCursorW, SetProcessDPIAware,
    CURSORINFO, CURSOR_SHOWING, DI_NORMAL, IDC_APPSTARTING, IDC_ARROW, IDC_CROSS, IDC_HAND,
    IDC_HELP, IDC_IBEAM, IDC_NO, IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE, IDC_SIZEALL,
    IDC_UPARROW, IDC_WAIT, SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

#[derive(Debug, Clone, serde::Serialize)]
pub struct FrameInfo {
    pub width: u32,
    pub height: u32,
    pub x: i32,
    pub y: i32,
    pub mode: String,
    pub virtual_screen: bool,
    pub dpi: u32,
    pub scale: f32,
    pub logical_width: u32,
    pub logical_height: u32,
}

pub struct Shot {
    pub rgb: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub info: FrameInfo,
}

/// Демо-кадр в виде обычного Shot: рисует модуль demo.rs. `None` — демо выключено
/// (тогда снимаем настоящий экран, как всегда).
fn demo_shot(mode: &str) -> Option<Shot> {
    if !crate::demo::enabled() {
        return None;
    }

    let (rgb, width, height) = crate::demo::render_rgb();
    if width == 0 || height == 0 {
        return None;
    }

    Some(Shot {
        info: FrameInfo {
            width,
            height,
            x: 0,
            y: 0,
            mode: if mode == "primary" { "primary".into() } else { "high".into() },
            virtual_screen: false,
            dpi: 96,
            scale: 1.0,
            logical_width: width,
            logical_height: height,
        },
        rgb,
        width,
        height,
    })
}

/// Включить DPI-awareness: без него Windows отдаёт обрезанный/масштабированный
/// кадр. Per-Monitor V2, при неудаче — системный DPI-aware.
pub fn init_dpi() {
    unsafe {
        let ok = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        if ok == 0 {
            SetProcessDPIAware();
        }
    }
}

fn region(mode: &str) -> (i32, i32, i32, i32, bool) {
    unsafe {
        if mode == "primary" {
            let w = GetSystemMetrics(SM_CXSCREEN);
            let h = GetSystemMetrics(SM_CYSCREEN);
            (0, 0, w, h, false)
        } else {
            let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let w = GetSystemMetrics(SM_CXVIRTUALSCREEN);
            let h = GetSystemMetrics(SM_CYVIRTUALSCREEN);
            (x, y, w, h, true)
        }
    }
}

/// Область выбранного монитора в координатах кадра (для `mon=N`).
/// `None` — монитор не найден или он вне области выбранного режима.
pub fn crop_for_monitor(mode: &str, index: u32) -> Option<(i32, i32, i32, i32)> {
    let m = crate::monitor::get(index)?;
    let (fx, fy, fw, fh, _virt) = region(mode);
    let x = m.x - fx;
    let y = m.y - fy;
    if x < 0 || y < 0 || x + m.w > fw || y + m.h > fh {
        return None;
    }
    Some((x, y, m.w, m.h))
}

fn dpi_scale() -> (u32, f32) {
    let dpi = unsafe { GetDpiForSystem() };
    let dpi = if dpi == 0 { 96 } else { dpi };
    (dpi, dpi as f32 / 96.0)
}

/// Только геометрия/масштаб, без захвата пикселей.
pub fn info(mode: &str) -> FrameInfo {
    let (x, y, w, h, virt) = region(mode);
    let (dpi, scale) = dpi_scale();
    let w = w.max(1) as u32;
    let h = h.max(1) as u32;
    FrameInfo {
        width: w,
        height: h,
        x,
        y,
        mode: if mode == "primary" { "primary".into() } else { "high".into() },
        virtual_screen: virt,
        dpi,
        scale,
        logical_width: (w as f32 / scale).round() as u32,
        logical_height: (h as f32 / scale).round() as u32,
    }
}

/// Захватить кадр (RGB8, top-down) с уменьшением `out_scale` (0.1..1.0) прямо
/// в GDI (StretchBlt): пикселей меньше — кодирование быстрее, трафик ниже.
pub fn grab_scaled(mode: &str, out_scale: f32) -> Result<Shot, String> {
    grab_full(mode, out_scale, None, draw_cursor())
}

/// То же, но можно взять только область экрана `crop` (x,y,w,h — в координатах
/// виртуального стола, от его левого-верхнего угла). Область отдаётся в родном
/// разрешении — это «серверное приближение»: зум на клиенте остаётся резким.
pub fn grab_scaled_crop(
    mode: &str,
    out_scale: f32,
    crop: Option<(i32, i32, i32, i32)>,
) -> Result<Shot, String> {
    grab_full(mode, out_scale, crop, draw_cursor())
}

/// Захват с явным выбором: рисовать ли курсор в кадр (для тайлового потока —
/// обычно НЕТ, курсор идёт отдельно). `crop` — выбранный монитор или зум.
pub fn grab_scaled_cursor(mode: &str, out_scale: f32, draw_cursor: bool) -> Result<Shot, String> {
    grab_full(mode, out_scale, None, draw_cursor)
}

pub fn grab_scaled_cursor_crop(
    mode: &str,
    out_scale: f32,
    draw_cursor: bool,
    crop: Option<(i32, i32, i32, i32)>,
) -> Result<Shot, String> {
    grab_full(mode, out_scale, crop, draw_cursor)
}

/// Позиция курсора в координатах кадра (с учётом режима и масштаба): (x, y, видим).
/// Тайловый поток шлёт это клиенту, чтобы тот рисовал свой курсор поверх картинки.
pub fn cursor_in_frame(mode: &str, out_scale: f32) -> (i32, i32, bool, u8) {
    cursor_in_frame_crop(mode, out_scale, None)
}

/// То же для кадра, обрезанного по монитору: курсор вне выбранного монитора
/// не рисуется (ТЗ 28.10.2026).
pub fn cursor_in_frame_crop(
    mode: &str,
    out_scale: f32,
    crop: Option<(i32, i32, i32, i32)>,
) -> (i32, i32, bool, u8) {
    let (fx, fy, _fw, _fh, _virt) = region(mode);
    let (cx, cy, cw, ch) = crop.unwrap_or((0, 0, i32::MAX, i32::MAX));
    let ax = fx + cx;
    let ay = fy + cy;
    let s = out_scale.clamp(0.1, 1.0);

    let mut pt: POINT = unsafe { std::mem::zeroed() };
    let mut ok = unsafe { GetCursorPos(&mut pt) } != 0;
    let mut showing = cursor_showing();

    // Экран входа, блокировки или UAC живут на другом рабочем столе: наш поток
    // видит курсор только на активном входном столе. Переключаемся каждый раз,
    // иначе после входа/выхода поток остаётся на прежнем столе и курсор «врёт».
    let _ = crate::dxgi::attach_input_desktop();
    pt = unsafe { std::mem::zeroed() };
    ok = unsafe { GetCursorPos(&mut pt) } != 0;
    showing = cursor_showing();
    let inside = pt.x >= ax && pt.y >= ay && pt.x < ax + cw && pt.y < ay + ch;
    let x = ((pt.x - ax) as f32 * s).round() as i32;
    let y = ((pt.y - ay) as f32 * s).round() as i32;
    (x, y, ok && showing && inside, cursor_kind())
}

/// Виден ли курсор на текущем рабочем столе потока.
fn cursor_showing() -> bool {
    let mut ci: CURSORINFO = unsafe { std::mem::zeroed() };
    ci.cbSize = std::mem::size_of::<CURSORINFO>() as u32;
    (unsafe { GetCursorInfo(&mut ci) }) != 0 && (ci.flags & CURSOR_SHOWING) != 0
}

/// Тип курсора для клиента (чтобы он показывал палочку, руку, часы, а не
/// всегда стрелку): 0 неизвестен, 1 стрелка, 2 палочка, 3 рука, 4 часы,
/// 5 фон-часы, 6 прицел, 7 ↕, 8 ↔, 9 ⤡, 10 ⤢, 11 все стороны, 12 запрет,
/// 13 справка, 14 ↑.
///
/// Системные курсоры Windows имеют одинаковые хэндлы во всех процессах,
/// поэтому достаточно сравнить хэндл текущего курсора с LoadCursor(NULL, IDC_*).
/// Свои (нарисованные приложением) курсоры так не узнать — для них 0.
pub fn cursor_kind() -> u8 {
    unsafe {
        let mut ci: CURSORINFO = std::mem::zeroed();
        ci.cbSize = std::mem::size_of::<CURSORINFO>() as u32;
        if GetCursorInfo(&mut ci) == 0 || ci.hCursor.is_null() {
            return 0;
        }

        let h = ci.hCursor;
        let same = |idc: *const u16| LoadCursorW(std::ptr::null_mut(), idc) == h;

        if same(IDC_ARROW) {
            1
        } else if same(IDC_IBEAM) {
            2
        } else if same(IDC_HAND) {
            3
        } else if same(IDC_WAIT) {
            4
        } else if same(IDC_APPSTARTING) {
            5
        } else if same(IDC_CROSS) {
            6
        } else if same(IDC_SIZENS) {
            7
        } else if same(IDC_SIZEWE) {
            8
        } else if same(IDC_SIZENWSE) {
            9
        } else if same(IDC_SIZENESW) {
            10
        } else if same(IDC_SIZEALL) {
            11
        } else if same(IDC_NO) {
            12
        } else if same(IDC_HELP) {
            13
        } else if same(IDC_UPARROW) {
            14
        } else {
            0
        }
    }
}

fn gdi_full(
    mode: &str,
    out_scale: f32,
    crop: Option<(i32, i32, i32, i32)>,
    draw_cursor: bool,
) -> Result<Shot, String> {
    unsafe {
        let (fx, fy, fw, fh, virt) = region(mode);
        if fw <= 0 || fh <= 0 {
            return Err("нулевой размер экрана".to_string());
        }
        let (x, y, w, h) = match crop {
            Some((cx, cy, cw, ch)) => {
                let cw = cw.clamp(1, fw);
                let ch = ch.clamp(1, fh);
                let cx = cx.clamp(0, fw - cw);
                let cy = cy.clamp(0, fh - ch);
                (fx + cx, fy + cy, cw, ch)
            }
            None => (fx, fy, fw, fh),
        };
        let out_scale = out_scale.clamp(0.1, 1.0);
        let dw = ((w as f32) * out_scale).round().max(1.0) as i32;
        let dh = ((h as f32) * out_scale).round().max(1.0) as i32;

        let hdc_screen = GetDC(std::ptr::null_mut());
        if hdc_screen.is_null() {
            return Err("GetDC(NULL) вернул NULL".to_string());
        }
        let hdc_mem = CreateCompatibleDC(hdc_screen);
        let hbm = CreateCompatibleBitmap(hdc_screen, dw, dh);
        if hbm.is_null() {
            DeleteDC(hdc_mem);
            ReleaseDC(std::ptr::null_mut(), hdc_screen);
            return Err("CreateCompatibleBitmap не удался".to_string());
        }
        let old = SelectObject(hdc_mem, hbm);

        // CAPTUREBLT — чтобы попадали layered-окна. Если размер тот же — BitBlt,
        // иначе StretchBlt (уменьшение на стороне GDI, без лишних пикселей в RAM).
        let blt = if dw == w && dh == h {
            BitBlt(hdc_mem, 0, 0, dw, dh, hdc_screen, x, y, SRCCOPY | CAPTUREBLT)
        } else {
            SetStretchBltMode(hdc_mem, COLORONCOLOR);
            SetBrushOrgEx(hdc_mem, 0, 0, std::ptr::null_mut());
            StretchBlt(
                hdc_mem, 0, 0, dw, dh, hdc_screen, x, y, w, h,
                SRCCOPY | CAPTUREBLT,
            )
        };

        // Курсор в кадр — только если явно включено (по умолчанию НЕТ).
        if draw_cursor {
            let sx = dw as f32 / w as f32;
            let sy = dh as f32 / h as f32;
            let mut drew_cursor = false;
            let mut ci: CURSORINFO = std::mem::zeroed();
            ci.cbSize = std::mem::size_of::<CURSORINFO>() as u32;
            if GetCursorInfo(&mut ci) != 0
                && (ci.flags & CURSOR_SHOWING) != 0
                && !ci.hCursor.is_null()
            {
                DrawIconEx(
                    hdc_mem,
                    ((ci.ptScreenPos.x - x) as f32 * sx) as i32,
                    ((ci.ptScreenPos.y - y) as f32 * sy) as i32,
                    ci.hCursor,
                    0,
                    0,
                    0,
                    std::ptr::null_mut(),
                    DI_NORMAL,
                );
                drew_cursor = true;
            }
            if !drew_cursor {
                // GetCursorInfo не отдал курсор (бывает при захвате/удалённом доступе) —
                // рисуем стандартную стрелку по позиции, чтобы курсор был виден.
                let mut pt: POINT = std::mem::zeroed();
                if GetCursorPos(&mut pt) != 0 {
                    let arrow = LoadCursorW(std::ptr::null_mut(), IDC_ARROW);
                    if !arrow.is_null() {
                        DrawIconEx(
                            hdc_mem,
                            ((pt.x - x) as f32 * sx) as i32,
                            ((pt.y - y) as f32 * sy) as i32,
                            arrow,
                            0,
                            0,
                            0,
                            std::ptr::null_mut(),
                            DI_NORMAL,
                        );
                    }
                }
            }
        }

        let mut bmi: BITMAPINFO = std::mem::zeroed();
        bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = dw;
        bmi.bmiHeader.biHeight = -dh; // top-down
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB;

        let mut bgra = vec![0u8; (dw as usize) * (dh as usize) * 4];
        let lines = GetDIBits(
            hdc_mem,
            hbm,
            0,
            dh as u32,
            bgra.as_mut_ptr() as *mut c_void,
            &mut bmi,
            DIB_RGB_COLORS,
        );

        SelectObject(hdc_mem, old);
        DeleteObject(hbm);
        DeleteDC(hdc_mem);
        ReleaseDC(std::ptr::null_mut(), hdc_screen);

        if blt == 0 {
            return Err("BitBlt/StretchBlt не выполнился".to_string());
        }
        if lines == 0 {
            return Err("GetDIBits не выполнился".to_string());
        }

        // BGRA -> RGB (альфа не нужна) — быстрый проход по 4/3 байта.
        let px = (dw as usize) * (dh as usize);
        let mut rgb = vec![0u8; px * 3];
        for (src, dst) in bgra.chunks_exact(4).zip(rgb.chunks_exact_mut(3)) {
            dst[0] = src[2];
            dst[1] = src[1];
            dst[2] = src[0];
        }

        let (dpi, dpi_scale) = dpi_scale();
        let info = FrameInfo {
            width: dw as u32,
            height: dh as u32,
            x,
            y,
            mode: if virt { "high".into() } else { "primary".into() },
            virtual_screen: virt,
            dpi,
            scale: dpi_scale,
            logical_width: (w as f32 / dpi_scale).round() as u32,
            logical_height: (h as f32 / dpi_scale).round() as u32,
        };
        Ok(Shot {
            rgb,
            width: dw as u32,
            height: dh as u32,
            info,
        })
    }
}

/// Захват без уменьшения (scale = 1.0).
pub fn grab(mode: &str) -> Result<Shot, String> {
    grab_scaled(mode, 1.0)
}

pub fn encode_jpeg(rgb: &[u8], w: u32, h: u32, quality: u8) -> Result<Vec<u8>, String> {
    use image::codecs::jpeg::JpegEncoder;
    use image::ExtendedColorType;
    let mut out = Vec::new();
    let mut enc = JpegEncoder::new_with_quality(&mut out, quality.clamp(1, 100));
    enc.encode(rgb, w, h, ExtendedColorType::Rgb8)
        .map_err(|e| e.to_string())?;
    Ok(out)
}

pub fn encode_png(rgb: &[u8], w: u32, h: u32) -> Result<Vec<u8>, String> {
    use image::codecs::png::PngEncoder;
    use image::{ExtendedColorType, ImageEncoder};
    let mut out = Vec::new();
    let enc = PngEncoder::new(&mut out);
    enc.write_image(rgb, w, h, ExtendedColorType::Rgb8)
        .map_err(|e| e.to_string())?;
    Ok(out)
}

/// Вырезать прямоугольник `x,y,w,h` из кадра RGB и закодировать его в JPEG —
/// для тайлового потока (шлём только изменившиеся плитки).
pub fn encode_tile_jpeg(
    rgb: &[u8],
    full_w: u32,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    quality: u8,
) -> Result<Vec<u8>, String> {
    let row = (w * 3) as usize;
    let mut buf = Vec::with_capacity(row * h as usize);
    for r in y..y + h {
        let start = ((r * full_w + x) * 3) as usize;
        buf.extend_from_slice(&rgb[start..start + row]);
    }
    encode_jpeg(&buf, w, h, quality)
}

/// Вырезать прямоугольник `x,y,w,h` из кадра RGB и закодировать его в PNG
/// (без потерь) — для тайлового потока на статичном рабочем столе.
pub fn encode_tile_png(
    rgb: &[u8],
    full_w: u32,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
) -> Result<Vec<u8>, String> {
    let row = (w * 3) as usize;
    let mut buf = Vec::with_capacity(row * h as usize);
    for r in y..y + h {
        let start = ((r * full_w + x) * 3) as usize;
        buf.extend_from_slice(&rgb[start..start + row]);
    }
    encode_png(&buf, w, h)
}

/// Один кадр сразу в JPEG (для /api/screen.jpg и MJPEG).
pub fn grab_jpeg(mode: &str, quality: u8) -> Result<(Vec<u8>, FrameInfo), String> {
    let shot = grab(mode)?;
    let jpeg = encode_jpeg(&shot.rgb, shot.width, shot.height, quality)?;
    Ok((jpeg, shot.info))
}

/// Кадр в JPEG с дополнительным уменьшением (scale < 1.0) — для медленных
/// каналов (планшет на улице). Уменьшение делается сервером, трафик падает.
pub fn grab_jpeg_ex(mode: &str, quality: u8, scale: f32) -> Result<Vec<u8>, String> {
    // Уменьшение делается прямо при захвате (StretchBlt) — без лишних пикселей.
    let shot = grab_scaled(mode, scale)?;
    encode_jpeg(&shot.rgb, shot.width, shot.height, quality)
}

/// Кадр в JPEG с областью (crop) — «серверное приближение» (резкий зум).
pub fn grab_jpeg_ex_crop(
    mode: &str,
    quality: u8,
    scale: f32,
    crop: Option<(i32, i32, i32, i32)>,
) -> Result<Vec<u8>, String> {
    let shot = grab_scaled_crop(mode, scale, crop)?;
    encode_jpeg(&shot.rgb, shot.width, shot.height, quality)
}

// ===================== Поток захвата: стол Default ↔ Winlogon =====================
// Захват идёт на одном выделенном потоке: он прикрепляется к активному входному
// столу (OpenInputDesktop) и снимает кадр — GDI на обычном столе, DXGI на
// защищённом (Winlogon), где GDI отдаёт чёрный кадр.

use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::OnceLock;

struct CapJob {
    mode: String,
    out_scale: f32,
    crop: Option<(i32, i32, i32, i32)>,
    draw_cursor: bool,
    reply: Sender<Result<Shot, String>>,
}

static CAP_TX: OnceLock<Sender<CapJob>> = OnceLock::new();

fn cap_tx() -> &'static Sender<CapJob> {
    CAP_TX.get_or_init(|| {
        let (tx, rx) = channel::<CapJob>();
        let _ = std::thread::Builder::new()
            .name("siadesk-capture".into())
            .spawn(move || cap_loop(rx));
        tx
    })
}

/// Захват кадра: запрос уходит выделенному потоку захвата.
pub fn grab_full(
    mode: &str,
    out_scale: f32,
    crop: Option<(i32, i32, i32, i32)>,
    draw_cursor: bool,
) -> Result<Shot, String> {
    // Демо включено — отдаём кадр «хозяина»: настоящий экран не снимаем вовсе.
    if let Some(shot) = demo_shot(mode) {
        return Ok(shot);
    }

    let (tx, rx) = channel::<Result<Shot, String>>();
    let job = CapJob {
        mode: mode.to_string(),
        out_scale,
        crop,
        draw_cursor,
        reply: tx,
    };
    cap_tx()
        .send(job)
        .map_err(|_| "поток захвата остановлен".to_string())?;
    rx.recv()
        .map_err(|_| "нет ответа от потока захвата".to_string())?
}

fn cap_loop(rx: Receiver<CapJob>) {
    let mut dxgi: Option<crate::dxgi::DxgiCapturer> = None;
    for job in rx {
        let res = cap_one(&job, &mut dxgi);
        if res.is_err() {
            dxgi = None; // при ошибке пересоздадим захват в следующий раз
        }
        let _ = job.reply.send(res);
    }
}

fn cap_one(job: &CapJob, dxgi: &mut Option<crate::dxgi::DxgiCapturer>) -> Result<Shot, String> {
    let (is_default, _name) = crate::dxgi::attach_input_desktop();
    // SIA_FORCE_DXGI=1 — проверка DXGI-захвата на обычном столе (диагностика).
    let force = std::env::var("SIA_FORCE_DXGI").is_ok();
    if is_default && !force {
        *dxgi = None;
        return gdi_full(&job.mode, job.out_scale, job.crop, job.draw_cursor);
    }
    if dxgi.is_none() {
        *dxgi = crate::dxgi::DxgiCapturer::new();
    }
    let cap = dxgi
        .as_mut()
        .ok_or_else(|| "DXGI недоступен (экран входа/блокировки)".to_string())?;
    let (rgb, w, h) = cap.grab_rgb()?;
    Ok(shot_from_rgb(rgb, w, h, job.out_scale, job.crop))
}

/// Обрезать (crop) и уменьшить (out_scale) готовый RGB-кадр — ближайшим соседом.
fn shot_from_rgb(
    rgb: Vec<u8>,
    w: u32,
    h: u32,
    out_scale: f32,
    crop: Option<(i32, i32, i32, i32)>,
) -> Shot {
    let (cx, cy, cw, ch) = match crop {
        Some((x, y, cw, ch)) => {
            let cw = cw.clamp(1, w as i32) as u32;
            let ch = ch.clamp(1, h as i32) as u32;
            let x = x.clamp(0, (w - cw) as i32) as u32;
            let y = y.clamp(0, (h - ch) as i32) as u32;
            (x, y, cw, ch)
        }
        None => (0, 0, w, h),
    };
    let s = out_scale.clamp(0.1, 1.0);
    let dw = ((cw as f32) * s).round().max(1.0) as u32;
    let dh = ((ch as f32) * s).round().max(1.0) as u32;
    let mut out = vec![0u8; (dw as usize) * (dh as usize) * 3];
    for oy in 0..dh {
        let sy = (cy + ((oy as f32) * (ch as f32) / (dh as f32)) as u32).min(cy + ch - 1);
        for ox in 0..dw {
            let sx = (cx + ((ox as f32) * (cw as f32) / (dw as f32)) as u32).min(cx + cw - 1);
            let si = (((sy * w) + sx) * 3) as usize;
            let di = ((oy * dw + ox) * 3) as usize;
            out[di] = rgb[si];
            out[di + 1] = rgb[si + 1];
            out[di + 2] = rgb[si + 2];
        }
    }
    let (dpi, dpi_scale) = dpi_scale();
    let info = FrameInfo {
        width: dw,
        height: dh,
        x: cx as i32,
        y: cy as i32,
        mode: "primary".into(),
        virtual_screen: false,
        dpi,
        scale: dpi_scale,
        logical_width: dw,
        logical_height: dh,
    };
    Shot {
        rgb: out,
        width: dw,
        height: dh,
        info,
    }
}
