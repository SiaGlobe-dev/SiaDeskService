/* MIT License · Copyright (c) 2026 Elena Me, SiaGlobe, SiaPLC. Source: http://siaplc.ru · Part of SIA GLOBE Ecosystem. · MANIFEST-CODE-MIT */
// SiaDeskService — служба захвата экрана и удалённого ввода.
// Служба и трей не должны показывать консоль — окно консоли скрываем всегда,
// в том числе в debug-сборке.
#![windows_subsystem = "windows"]
//
// Задачи программы ровно две:
//   1) отдать экран этого ПК (кадр, тайловый поток, экран JPEG/PNG);
//   2) принять ввод (мышь, клавиатура) от клиента.
// Веб-интерфейса и WebView2 нет: настройками занимается отдельная программа
// SiaDeskServer (C#/Avalonia), а картинку показывает SiaDeskClientAvlNew.
//
// Запуск:
//   SiaDeskService                    — сервер в текущей сессии (для проверки)
//   SiaDeskService --service          — точка входа службы Windows (SYSTEM)
//   SiaDeskService --install-service  — поставить службу (нужен администратор)
//   SiaDeskService --uninstall-service— снять службу
//   SiaDeskService --worker           — рабочий процесс (его поднимает служба)

mod auth;
mod capture;
mod clipboard;
mod codec;
mod config;
mod demo;
mod dxgi;
mod files;
mod http;
mod input;
mod instance;
mod lz4;
mod monitor;
mod networks;
mod passport;
mod service;
mod stage2;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

fn main() {
    let args: Vec<String> = std::env::args().collect();

    // DPI-awareness ДО любой работы и ДО ветки службы: при масштабе 125% Windows
    // отдаёт процессу «виртуальный» экран 1536×960 вместо 1920×1200, и тогда
    // картинка приходит правильно, а мышь (SendInput) уезжает на 20%.
    // Раньше вызов стоял ниже ветки --service, поэтому служба оставалась без него.
    capture::init_dpi();

    // Служба Windows: держит рабочий процесс в сессии пользователя.
    if args.iter().any(|a| a == "--service") {
        service::run_dispatcher();
        return;
    }
    if args.iter().any(|a| a == "--install-service") {
        report(service::install());
        return;
    }
    if args.iter().any(|a| a == "--uninstall-service") {
        report(service::uninstall());
        return;
    }
    // Команда службе от программы настройки: она запускает этот же EXE с правами
    // администратора (UAC), поэтому действия «install/start/stop/uninstall» есть
    // и отдельным ключом.
    if let Some(pos) = args.iter().position(|a| a == "--service-action") {
        let action = args.get(pos + 1).cloned().unwrap_or_default();
        let result = match action.as_str() {
            "install" => service::install(),
            "uninstall" => service::uninstall(),
            "start" => service::start_service(),
            "stop" => service::stop_service(),
            other => Err(format!("неизвестное действие: {other}")),
        };
        let log = ctx_log_path();
        match &result {
            Ok(msg) => config::log_line_path(&log, &format!("служба ({action}): {msg}")),
            Err(e) => config::log_line_path(&log, &format!("служба ({action}): ошибка: {e}")),
        }
        report(result);
        return;
    }

    // DPI-awareness ДО любого захвата: иначе при масштабе 125% Windows отдаёт
    // процессу «виртуальный» экран 1536×960 вместо 1920×1200 — кадр выходит
    // обрезанным и мышь уезжает. Это же касается SendInput (он берёт метрики).
    capture::init_dpi();

    let ctx = config::ctx_from_args();
    if !startup_allowed(&args, &ctx) {
        return;
    }
    capture::set_draw_cursor(ctx.cfg.draw_cursor);

    // Любая паника любого потока должна попасть в журнал, а не пропасть молча.
    {
        let log = ctx.log_path.clone();
        std::panic::set_hook(Box::new(move |info| {
            let msg = match info.payload().downcast_ref::<&str>() {
                Some(s) => s.to_string(),
                None => format!("{:?}", info.payload()),
            };
            config::log_line_path(&log, &format!("ПАНИКА (поток): {msg}"));
            if let Some(loc) = info.location() {
                config::log_line_path(&log, &format!("  в {}:{}", loc.file(), loc.line()));
            }
        }));
    }

    let port = ctx.cfg.resolved_port();
    let addr = format!("{}:{}", ctx.cfg.bind, port);

    config::log_line_path(
        &ctx.log_path,
        &format!(
            "SiaDeskService {} стартует из {} (bind {}, режим {})",
            env!("CARGO_PKG_VERSION"),
            ctx.exe_dir.display(),
            addr,
            ctx.cfg.mode
        ),
    );

    // Ключи устройств — в реестр магазина: по ним сайт пускает к DEBUG-архивам снаружи.
    // Выданные раньше тоже попадают: их соль и хеш уже лежат в credentials.bin.
    auth::sync_update_keys(&ctx.exe_dir);

    // Один реестр сессий на все каналы: HTTP и WebSocket.
    let sessions = Arc::new(Mutex::new(HashMap::new()));
    let state = Arc::new(http::AppState {
        cfg: RwLock::new(ctx.cfg.clone()),
        config_path: ctx.config_path.clone(),
        log_path: ctx.log_path.clone(),
        started: Instant::now(),
        exe_dir: ctx.exe_dir.clone(),
        sessions: sessions.clone(),
        clip: Some(clipboard::ClipStore::new(&ctx.exe_dir)),
        // Этап 1 буфера: ровно один последний активный JSON-паспорт.
        passports: Arc::new(passport::PassportStore::new()),
        // Этап 2: запросы на реальные байты после вставки JSON-паспорта.
        stage2: stage2::Stage2Store::new(&ctx.exe_dir),
        // Кто представился: роль → (номер узла, имя ПК, время). Нужно, чтобы
        // в паспорте копирования у получателя стоял его номер, а не пусто.
        nodes: Mutex::new(HashMap::new()),
    });

    // Порт слушаем заранее (синхронно): если занят — сразу скажем в журнал.
    let std_listener = match std::net::TcpListener::bind(&addr) {
        Ok(l) => l,
        Err(e) => {
            config::log_line_path(&ctx.log_path, &format!("порт {addr} занят: {e}"));
            return;
        }
    };
    let _ = std_listener.set_nonblocking(true);

    let rt = match tokio::runtime::Runtime::new() {
        Ok(r) => r,
        Err(e) => {
            config::log_line_path(&ctx.log_path, &format!("не удалось создать runtime: {e}"));
            return;
        }
    };

    rt.block_on(async move {
        let listener = match tokio::net::TcpListener::from_std(std_listener) {
            Ok(l) => l,
            Err(e) => {
                config::log_line_path(&ctx.log_path, &format!("сокет не передан в tokio: {e}"));
                return;
            }
        };

        config::log_line_path(&ctx.log_path, &format!("HTTP-сервер слушает {addr}"));

        let app = http::router(state);
        // ConnectInfo нужен: часть настроек разрешена только с самого сервера.
        if let Err(e) = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        {
            config::log_line_path(&ctx.log_path, &format!("axum остановлен: {e}"));
        }
    });
}

/// Кто должен держать порт и ввод: SYSTEM-служба, повышенный процесс или
/// обычный запуск. SiaPublish запускает программу токеном пользователя
/// (medium): такой процесс принимает команды по сети, но Windows UIPI не
/// пропускает его SendInput в активные окна high-integrity. Поэтому обычный
/// экземпляр передаёт управление установленной службе (или запрашивает UAC).
fn startup_allowed(args: &[String], ctx: &config::Context) -> bool {
    // --worker запускает сама системная служба: он уже SYSTEM, не перенаправляем.
    if args.iter().any(|a| a == "--worker") {
        return true;
    }

    let log = &ctx.log_path;
    let elevated = service::is_elevated();
    let port = ctx.cfg.resolved_port();
    config::log_line_path(
        log,
        &format!(
            "права запуска: elevated={elevated}, служба={}, UAC={}",
            ctx.cfg.service, ctx.cfg.elevate
        ),
    );

    if !elevated {
        // После SiaPublish установленная LocalSystem-служба обычно остановлена.
        // У неё есть право RP для интерактивных пользователей — поднимаем её
        // без UAC и ждём, пока SYSTEM-работник откроет порт.
        if ctx.cfg.service && service::is_installed() && service::exe_matches() {
            match service::start_service_and_wait(port, std::time::Duration::from_secs(8)) {
                Ok(()) => {
                    config::log_line_path(
                        log,
                        &format!("запуск: передан системной службе SiaDeskService — SYSTEM-работник слушает {port}"),
                    );
                    return false;
                }
                Err(e) => config::log_line_path(
                    log,
                    &format!("запуск: установленная служба не поднялась: {e}"),
                ),
            }
        }

        if ctx.cfg.elevate && !args.iter().any(|a| a == "--elevated") {
            match relaunch_elevated(args) {
                Ok(()) => {
                    config::log_line_path(log, "запуск: запрошен повышенный уровень (UAC) — обычный процесс выходит");
                    return false;
                }
                Err(e) => config::log_line_path(
                    log,
                    &format!("запуск: не удалось запросить повышенный уровень: {e}; остаюсь обычным процессом"),
                ),
            }
        }

        config::log_line_path(log, "ВНИМАНИЕ: ввод в окна повышенного уровня (UIPI) из обычного процесса недоступен");
        return true;
    }

    // Процесс уже повышен (администратор после UAC): если нужна системная
    // служба — устанавливаем/запускаем её и выходим, работать будет SYSTEM.
    if ctx.cfg.service {
        match service::ensure_registered() {
            Ok(msg) => match service::start_service_and_wait(port, std::time::Duration::from_secs(10)) {
                Ok(()) => {
                    config::log_line_path(
                        log,
                        &format!("запуск: служба SiaDeskService — {msg}; управление передано SYSTEM-работнику"),
                    );
                    return false;
                }
                Err(e) => config::log_line_path(
                    log,
                    &format!("запуск: служба установлена ({msg}), но SYSTEM-работник не поднялся: {e}; работаю повышенным процессом"),
                ),
            },
            Err(e) => config::log_line_path(
                log,
                &format!("запуск: системная служба недоступна: {e}; работаю повышенным процессом"),
            ),
        }
    }

    true
}

fn quote_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.chars().any(|c| c.is_whitespace() || c == '"') {
        arg.to_string()
    } else {
        format!("\"{}\"", arg.replace('"', "\\\""))
    }
}

/// Запросить UAC и перезапустить этот же EXE с тем же рабочим каталогом.
#[cfg(windows)]
fn relaunch_elevated(args: &[String]) -> Result<(), String> {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;

    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let dir = exe.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    let mut params: Vec<String> = args.iter().skip(1).filter(|a| a.as_str() != "--elevated").cloned().collect();
    params.push("--elevated".into());
    let params = params.iter().map(|a| quote_arg(a)).collect::<Vec<_>>().join(" ");

    let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let verb = wide("runas");
    let file = wide(&exe.to_string_lossy());
    let par = wide(&params);
    let cwd = wide(&dir.to_string_lossy());
    let r = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            par.as_ptr(),
            cwd.as_ptr(),
            1, // SW_SHOWNORMAL
        )
    };
    let code = r as isize;
    if code > 32 {
        Ok(())
    } else {
        Err(format!("ShellExecuteW(runas): код {code} (UAC отклонён или отменён)"))
    }
}

/// Журнал рядом с exe — для служебных команд, которые работают без конфига.
fn ctx_log_path() -> std::path::PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("sia_desk_server.log")))
        .unwrap_or_else(|| std::path::PathBuf::from("sia_desk_server.log"))
}

/// Показать результат служебной команды (установка/снятие службы).
fn report(r: Result<String, String>) {
    match r {
        Ok(m) => println!("{m}"),
        Err(e) => println!("ошибка: {e}"),
    }
}
