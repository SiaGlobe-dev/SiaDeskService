/* MIT License · Copyright (c) 2026 Elena Me, SiaGlobe, SiaPLC. Source: http://siaplc.ru · Part of SIA GLOBE Ecosystem. · MANIFEST-CODE-MIT */
// demo.rs — демо-анимация самой службы: шарики, квадратики, часы и тумблер.
//
// Зачем: проверить поток клиента, когда снимать чужой рабочий стол нельзя или
// не хочется. Служба рисует кадр сама, по времени — анимация живая, а экран
// этого ПК не захватывается вовсе.
//
// Включается и выключается только с самого ПК (POST /api/demo/on | /api/demo/off).

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{Local, Timelike};

/// Демо включено.
static DEMO_ON: AtomicBool = AtomicBool::new(false);

/// Размер демо-кадра: как у окна клиента — 800×500.
pub const W: u32 = 800;
pub const H: u32 = 500;

pub fn set_enabled(on: bool) {
    DEMO_ON.store(on, Ordering::Relaxed);
}

pub fn enabled() -> bool {
    DEMO_ON.load(Ordering::Relaxed)
}

/// Свежий кадр демо в RGB8 (сверху вниз). Кадр зависит от времени: шарики летят,
/// стрелки идут, цифры тикают.
pub fn render_rgb() -> (Vec<u8>, u32, u32) {
    let mut px = vec![0u8; (W * H * 3) as usize];

    // фон — тёмно-синий с лёгким градиентом сверху вниз
    for y in 0..H {
        let t = y as f32 / H as f32;
        let r = (11.0 + 10.0 * t) as u8;
        let g = (18.0 + 14.0 * t) as u8;
        let b = (32.0 + 26.0 * t) as u8;

        for x in 0..W {
            put(&mut px, x as i32, y as i32, r, g, b);
        }
    }

    // рамка поля
    let (wi, hi) = (W as i32, H as i32);
    rect(&mut px, 12, 12, wi - 25, 2, 40, 60, 90);
    rect(&mut px, 12, hi - 14, wi - 25, 2, 40, 60, 90);
    rect(&mut px, 12, 12, 2, hi - 25, 40, 60, 90);
    rect(&mut px, wi - 14, 12, 2, hi - 25, 40, 60, 90);

    // Время для движения шариков. Секунды держим в маленьком окне (час): у большого
    // числа вроде 1.79e9 у f32 не остаётся дробных долей — шарик «замирает».
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64() % 3600.0)
        .unwrap_or(0.0);

    let now = Local::now();
    let (hh, mm, ss) = (now.hour(), now.minute(), now.second());

    // шарики и квадратики: у каждого свой цвет, скорость и фаза — они «летят»
    let palette: [(u8, u8, u8); 8] = [
        (45, 212, 191),
        (245, 158, 11),
        (96, 165, 250),
        (244, 114, 182),
        (167, 139, 250),
        (52, 211, 153),
        (251, 113, 133),
        (250, 204, 21),
    ];

    for i in 0..18 {
        let fi = i as f64;
        let speed_x = 0.6 + (i % 3) as f64 * 0.25;
        let speed_y = 0.5 + (i % 4) as f64 * 0.2;

        let cx = (60.0 + (W as f64 - 300.0) * (0.5 + 0.5 * (t * speed_x + fi).sin())) as i32;
        let cy = (120.0 + (H as f64 - 300.0) * (0.5 + 0.5 * (t * speed_y + fi * 1.3).cos())) as i32;
        let size = 22 + (i * 7 % 44) as i32;
        let c = palette[i % palette.len()];

        if i % 2 == 0 {
            circle(&mut px, cx, cy, size / 2, c.0, c.1, c.2);
        } else {
            rect(&mut px, cx - size / 2, cy - size / 2, size, size, c.0, c.1, c.2);
        }
    }

    // часы: круг, деления, стрелки
    let clock = 132;
    let cx = wi - clock - 40 + clock / 2;
    let cy = 40 + clock / 2;

    circle(&mut px, cx, cy, clock / 2, 24, 34, 54);
    ring(&mut px, cx, cy, clock / 2, 2, 90, 200, 230);

    for m in 0..12 {
        let angle = m as f32 * std::f32::consts::PI / 6.0;
        let sin = angle.sin();
        let cos = angle.cos();
        let r1 = (clock / 2 - 8) as f32;
        let r2 = (clock / 2 - 15) as f32;

        line(
            &mut px,
            cx + (sin * r1) as i32,
            cy - (cos * r1) as i32,
            cx + (sin * r2) as i32,
            cy - (cos * r2) as i32,
            2,
            200,
            230,
            255,
        );
    }

    let sec = ss as f32 * std::f32::consts::PI / 30.0;
    let min = (mm as f32 + ss as f32 / 60.0) * std::f32::consts::PI / 30.0;
    let hour = ((hh % 12) as f32 + mm as f32 / 60.0) * std::f32::consts::PI / 6.0;

    line(&mut px, cx, cy, cx + (hour.sin() * 28.0) as i32, cy - (hour.cos() * 28.0) as i32, 5, 235, 245, 255);
    line(&mut px, cx, cy, cx + (min.sin() * 44.0) as i32, cy - (min.cos() * 44.0) as i32, 4, 190, 220, 255);
    line(&mut px, cx, cy, cx + (sec.sin() * 52.0) as i32, cy - (sec.cos() * 52.0) as i32, 2, 248, 113, 113);
    circle(&mut px, cx, cy, 4, 248, 113, 113);

    // только стрелки: цифр и подписей в демо нет — смотрим на круги, квадраты и часы

    // тумблер во включённом виде: дорожка + белый кружок справа
    let tx = 40;
    let ty = hi - 104;
    let tw = 132;
    let th = 62;

    rect(&mut px, tx + th / 2, ty, tw - th, th, 45, 212, 191);
    circle(&mut px, tx + th / 2, ty + th / 2, th / 2, 45, 212, 191);
    circle(&mut px, tx + tw - th / 2, ty + th / 2, th / 2, 45, 212, 191);
    circle(&mut px, tx + tw - th / 2 - 7, ty + th / 2, th / 2 - 7, 255, 255, 255);

    (px, W, H)
}

// ---------------------------------------------------------------- рисование

fn put(px: &mut [u8], x: i32, y: i32, r: u8, g: u8, b: u8) {
    if x < 0 || y < 0 || x >= W as i32 || y >= H as i32 {
        return;
    }

    let i = ((y as u32 * W + x as u32) * 3) as usize;
    px[i] = r;
    px[i + 1] = g;
    px[i + 2] = b;
}

fn rect(px: &mut [u8], x: i32, y: i32, w: i32, h: i32, r: u8, g: u8, b: u8) {
    for yy in y..y + h {
        for xx in x..x + w {
            put(px, xx, yy, r, g, b);
        }
    }
}

fn circle(px: &mut [u8], cx: i32, cy: i32, radius: i32, r: u8, g: u8, b: u8) {
    let rr = radius * radius;

    for y in cy - radius..=cy + radius {
        let dy = y - cy;

        for x in cx - radius..=cx + radius {
            let dx = x - cx;
            if dx * dx + dy * dy <= rr {
                put(px, x, y, r, g, b);
            }
        }
    }
}

fn ring(px: &mut [u8], cx: i32, cy: i32, radius: i32, width: i32, r: u8, g: u8, b: u8) {
    let outer = radius * radius;
    let inner = (radius - width) * (radius - width);

    for y in cy - radius..=cy + radius {
        let dy = y - cy;

        for x in cx - radius..=cx + radius {
            let dx = x - cx;
            let d = dx * dx + dy * dy;
            if d <= outer && d >= inner {
                put(px, x, y, r, g, b);
            }
        }
    }
}

fn line(px: &mut [u8], x1: i32, y1: i32, x2: i32, y2: i32, width: i32, r: u8, g: u8, b: u8) {
    let steps = (x2 - x1).abs().max((y2 - y1).abs()).max(1);

    for i in 0..=steps {
        let x = x1 + (x2 - x1) * i / steps;
        let y = y1 + (y2 - y1) * i / steps;
        circle(px, x, y, (width / 2).max(1), r, g, b);
    }
}
