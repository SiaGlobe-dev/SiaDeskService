/* MIT License · Copyright (c) 2026 Elena Me, SiaGlobe, SiaPLC. Source: http://siaplc.ru · Part of SIA GLOBE Ecosystem. · MANIFEST-CODE-MIT */
// service.rs — режим системной службы Windows.
//
// Один и тот же SiaDesk.exe умеет две роли:
//   * обычный запуск (клик) — сервер/клиент в сессии пользователя;
//   * `SiaDesk.exe --service` — служба под SYSTEM (запускает Windows).
//
// Служба сама не захватывает экран (она в сессии 0, где нет рабочего стола).
// Её задача — держать рабочий процесс SiaDesk в активной сессии пользователя
// с правами SYSTEM. Такой процесс может управлять и окнами повышенных прав
// (Диспетчер задач), и защищёнными экранами.
//
// Установка/удаление:
//   SiaDesk.exe --install-service     (нужны права администратора)
//   SiaDesk.exe --uninstall-service

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE};
use windows_sys::Win32::Security::{
    DuplicateTokenEx, GetTokenInformation, SetTokenInformation, SecurityImpersonation, TokenPrimary,
    TokenSessionId, TOKEN_ALL_ACCESS, TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE, TOKEN_QUERY,
};
use windows_sys::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;
use windows_sys::Win32::System::Services::{
    CloseServiceHandle, ControlService, CreateServiceW, DeleteService, OpenSCManagerW, OpenServiceW,
    RegisterServiceCtrlHandlerW, SetServiceStatus, StartServiceCtrlDispatcherW, StartServiceW,
    ChangeServiceConfigW, QueryServiceConfigW, SERVICE_ACCEPT_STOP, SERVICE_ALL_ACCESS, SERVICE_AUTO_START,
    SERVICE_CONTROL_STOP, SERVICE_ERROR_NORMAL, SERVICE_NO_CHANGE, SERVICE_RUNNING, SERVICE_START_PENDING,
    SERVICE_QUERY_CONFIG, SERVICE_QUERY_STATUS, SERVICE_START, SERVICE_STOP, SERVICE_STATUS,
    SERVICE_STATUS_HANDLE, SERVICE_STOPPED,
    SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS, SC_MANAGER_CONNECT, SC_MANAGER_CREATE_SERVICE,
    QueryServiceStatus, QUERY_SERVICE_CONFIGW,
};
use windows_sys::Win32::System::Threading::{
    CreateProcessAsUserW, GetCurrentProcess, OpenProcessToken, WaitForSingleObject,
    PROCESS_INFORMATION, STARTUPINFOW, CREATE_UNICODE_ENVIRONMENT,
};

pub const SERVICE_NAME: &str = "SiaDeskService";
pub const SERVICE_DISPLAY: &str = "SiaDeskService — захват экрана";

/// Работает ли процесс с повышенным уровнем целостности (администратор после
/// UAC или SYSTEM-работник). SendInput из обычного (medium) процесса Windows
/// блокирует для окон повышенного уровня (UIPI), хотя команды по сети доходят.
pub fn is_elevated() -> bool {
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        // TokenElevation = 20: ненулевое значение — процесс повышен.
        let mut elevated: u32 = 0;
        let mut returned: u32 = 0;
        let ok = GetTokenInformation(
            token,
            20,
            &mut elevated as *mut u32 as *mut core::ffi::c_void,
            std::mem::size_of::<u32>() as u32,
            &mut returned,
        );
        let _ = CloseHandle(token);
        ok != 0 && elevated != 0
    }
}

/// Попросили остановиться (пришло SERVICE_CONTROL_STOP).
static STOP: AtomicBool = AtomicBool::new(false);

fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

// ------------------------------ запись статуса ------------------------------

fn set_status(handle: SERVICE_STATUS_HANDLE, state: u32, accepted: u32, wait_ms: u32) {
    if handle.is_null() {
        return;
    }
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: accepted,
        dwWin32ExitCode: 0,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: wait_ms,
    };
    unsafe {
        SetServiceStatus(handle, &status);
    }
}

// ------------------------------ точка входа службы ------------------------------

unsafe extern "system" fn ctrl_handler(ctrl: u32) {
    if ctrl == SERVICE_CONTROL_STOP {
        STOP.store(true, Ordering::SeqCst);
    }
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut *mut u16) {
    let name = wide(SERVICE_NAME);
    let handle = RegisterServiceCtrlHandlerW(name.as_ptr(), Some(ctrl_handler));
    if handle.is_null() {
        return;
    }
    set_status(handle, SERVICE_START_PENDING, 0, 3000);
    set_status(handle, SERVICE_RUNNING, SERVICE_ACCEPT_STOP, 0);
    // Служба (session 0) умеет посылать SAS (Ctrl+Alt+Del). Worker этого НЕ может —
    // он в session 1; поэтому worker шлёт сюда команду, а выполняется она тут.
    std::thread::spawn(|| crate::input::serve_cad(crate::input::CAD_PORT));
    run_monitor();
    set_status(handle, SERVICE_STOPPED, 0, 0);
}

/// Запустить службу: подключает её к диспетчеру служб Windows (вызывает SCM).
pub fn run_dispatcher() {
    let name = wide(SERVICE_NAME);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: name.as_ptr() as *mut u16,
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW {
            lpServiceName: std::ptr::null_mut(),
            lpServiceProc: None,
        },
    ];
    unsafe {
        StartServiceCtrlDispatcherW(table.as_ptr());
    }
}

// ------------------------------ рабочий процесс в сессии ------------------------------

/// Порт сервера — из config.json рядом с EXE (иначе 48803).
fn server_port(exe_dir: &Path) -> u16 {
    let cfg = crate::config::Config::load(&exe_dir.join("config.json"));
    cfg.resolved_port()
}

/// Кто-то уже слушает порт? (значит рабочий процесс жив — новый не нужен).
fn port_busy(port: u16) -> bool {
    std::net::TcpStream::connect_timeout(
        &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_millis(400),
    )
    .is_ok()
}

/// Запустить SiaDesk.exe в сессии с заданным токеном и аргументом режима.
unsafe fn spawn_with_token(
    token: HANDLE,
    session: u32,
    exe: &Path,
    dir: &Path,
    child_arg: &str,
    env: *const core::ffi::c_void,
) -> Option<HANDLE> {
    let sid = session;
    let _ = SetTokenInformation(
        token,
        TokenSessionId,
        &sid as *const u32 as *const core::ffi::c_void,
        std::mem::size_of::<u32>() as u32,
    );
    let cmd = format!("\"{}\" {}", exe.display(), child_arg);
    let mut cmdw = wide(&cmd);
    let desktop = wide("winsta0\\default");
    let mut si: STARTUPINFOW = std::mem::zeroed();
    si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    si.lpDesktop = desktop.as_ptr() as *mut u16;

    let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
    let dirw = wide(&dir.to_string_lossy());
    let ok = CreateProcessAsUserW(
        token,
        std::ptr::null(),
        cmdw.as_mut_ptr(),
        std::ptr::null(),
        std::ptr::null(),
        0,
        CREATE_UNICODE_ENVIRONMENT,
        env,
        dirw.as_ptr(),
        &mut si,
        &mut pi,
    );
    if ok == 0 {
        return None;
    }
    let _ = CloseHandle(pi.hThread);
    Some(pi.hProcess)
}

/// Рабочий процесс: сервер, захват, ввод — от SYSTEM в сессии пользователя.
/// Интерфейс (трей и форма) он НЕ рисует — это делает отдельная копия --tray.
fn spawn_worker(exe: &Path, dir: &Path) -> Option<HANDLE> {
    let session = unsafe { WTSGetActiveConsoleSessionId() };
    if session == 0xFFFF_FFFF {
        return None; // никто не вошёл
    }
    unsafe {
        let mut self_tok: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_DUPLICATE | TOKEN_ASSIGN_PRIMARY | TOKEN_QUERY,
            &mut self_tok,
        ) == 0
        {
            return None;
        }
        let mut primary: HANDLE = std::ptr::null_mut();
        let dup = DuplicateTokenEx(
            self_tok,
            TOKEN_ALL_ACCESS,
            std::ptr::null(),
            SecurityImpersonation,
            TokenPrimary,
            &mut primary,
        );
        let _ = CloseHandle(self_tok);
        if dup == 0 {
            return None;
        }
        let r = spawn_with_token(primary, session, exe, dir, "--worker", std::ptr::null());
        let _ = CloseHandle(primary);
        r
    }
}

/// Живой ли процесс (не завершился).
fn alive(h: HANDLE) -> bool {
    if h.is_null() {
        return false;
    }
    unsafe { WaitForSingleObject(h, 0) != 0 }
}

/// Цикл службы: держим рабочий процесс (SYSTEM) и трей-интерфейс (пользователь).
fn run_monitor() {
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(_) => return,
    };
    let dir = exe.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    let port = server_port(&dir);

    let mut worker: HANDLE = std::ptr::null_mut();
    let mut last_worker = Instant::now() - Duration::from_secs(60);

    while !STOP.load(Ordering::SeqCst) {
        // 1) Рабочий процесс (сервер/захват/ввод) — если порт свободен и процесс мёртв.
        if !alive(worker) && !port_busy(port) && last_worker.elapsed() > Duration::from_secs(5) {
            if let Some(h) = spawn_worker(&exe, &dir) {
                worker = h;
            }
            last_worker = Instant::now();
        }

        std::thread::sleep(Duration::from_secs(3));
    }
    // Останов службы — гасим рабочий процесс.
    for h in [worker] {
        if !h.is_null() {
            unsafe {
                windows_sys::Win32::System::Threading::TerminateProcess(h, 0);
                let _ = CloseHandle(h);
            }
        }
    }
}

// ------------------------------ установка / удаление ------------------------------

/// Служба зарегистрирована в системе?
pub fn is_installed() -> bool {
    unsafe {
        let scm = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT);
        if scm.is_null() {
            return false;
        }
        let name = wide(SERVICE_NAME);
        // Обычному пользователю доступны только запрос/запуск (см. grant_interactive_start),
        // поэтому для проверки наличия нельзя требовать SERVICE_ALL_ACCESS:
        // иначе установленная служба выглядит «отсутствующей» и запуск уходит в UAC.
        let svc = OpenServiceW(scm, name.as_ptr(), SERVICE_QUERY_STATUS);
        let found = !svc.is_null();
        if found {
            let _ = CloseServiceHandle(svc);
        }
        let _ = CloseServiceHandle(scm);
        found
    }
}

/// binPath, которым ДОЛЖНА быть зарегистрирована служба (текущий EXE).
fn desired_bin() -> String {
    match std::env::current_exe() {
        Ok(p) => format!("\"{}\" --service", p.display()),
        Err(_) => String::new(),
    }
}

/// Прочитать lpBinaryPathName зарегистрированной службы (её фактический exe+аргументы).
pub fn registered_bin() -> Option<String> {
    unsafe {
        let scm = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT);
        if scm.is_null() {
            return None;
        }
        let name = wide(SERVICE_NAME);
        let svc = OpenServiceW(scm, name.as_ptr(), SERVICE_QUERY_CONFIG);
        if svc.is_null() {
            let _ = CloseServiceHandle(scm);
            return None;
        }
        let mut needed: u32 = 0;
        let _ = QueryServiceConfigW(svc, std::ptr::null_mut(), 0, &mut needed);
        let mut buf = vec![0u8; needed.max(1) as usize];
        let ok = QueryServiceConfigW(
            svc,
            buf.as_mut_ptr() as *mut QUERY_SERVICE_CONFIGW,
            needed,
            &mut needed,
        );
        let _ = CloseServiceHandle(svc);
        let _ = CloseServiceHandle(scm);
        if ok == 0 {
            return None;
        }
        let cfg = &*(buf.as_ptr() as *const QUERY_SERVICE_CONFIGW);
        let p = cfg.lpBinaryPathName;
        if p.is_null() {
            return None;
        }
        let mut len = 0usize;
        while *p.add(len) != 0 {
            len += 1;
        }
        Some(String::from_utf16_lossy(std::slice::from_raw_parts(p, len)))
    }
}

/// Выделить путь EXE из строки binPath (снять кавычки и хвост с аргументами).
fn exe_from_bin(bin: &str) -> String {
    let b = bin.trim();
    if let Some(rest) = b.strip_prefix('"') {
        if let Some(end) = rest.find('"') {
            return rest[..end].to_string();
        }
    }
    match b.split_once(" --") {
        Some((p, _)) => p.trim().to_string(),
        None => b.to_string(),
    }
}

/// Совпадает ли зарегистрированный в службе EXE с текущим (после переезда пути — нет).
pub fn exe_matches() -> bool {
    let cur = std::env::current_exe()
        .ok()
        .map(|p| p.display().to_string().replace('/', "\\"))
        .unwrap_or_default();
    match registered_bin() {
        Some(b) => {
            let reg = exe_from_bin(&b).replace('/', "\\");
            !cur.is_empty() && reg.eq_ignore_ascii_case(&cur)
        }
        None => false,
    }
}

/// Обеспечить, что служба зарегистрирована на ТЕКУЩИЙ EXE и запущена.
/// Если путь устарел (папку перенесли) — перерегистрируем binPath.
pub fn ensure_registered() -> Result<String, String> {
    if !is_installed() {
        return install();
    }
    if !exe_matches() {
        // binPath указывает на старый/чужой путь — install() обновит его и запустит.
        let old = registered_bin().unwrap_or_default();
        let msg = install()?;
        return Ok(format!("{msg} (путь обновлён: {old} → {})", desired_bin()));
    }
    if !is_running() {
        let _ = start_service();
        return Ok("служба запущена".into());
    }
    Ok("служба активна".into())
}

/// Установить (или обновить) службу и запустить её. Нужны права администратора.
pub fn install() -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let bin = format!("\"{}\" --service", exe.display());
    let name = wide(SERVICE_NAME);
    let disp = wide(SERVICE_DISPLAY);
    let binw = wide(&bin);
    unsafe {
        let scm = OpenSCManagerW(
            std::ptr::null(),
            std::ptr::null(),
            SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE,
        );
        if scm.is_null() {
            return Err(format!("OpenSCManager: {}", GetLastError()));
        }
        let svc = CreateServiceW(
            scm,
            name.as_ptr(),
            disp.as_ptr(),
            SERVICE_ALL_ACCESS,
            SERVICE_WIN32_OWN_PROCESS,
            SERVICE_AUTO_START,
            SERVICE_ERROR_NORMAL,
            binw.as_ptr(),
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
        );
        if svc.is_null() {
            let err = GetLastError();
            let _ = CloseServiceHandle(scm);
            // Уже есть — обновим путь и запустим.
            let scm2 = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT);
            if scm2.is_null() {
                return Err(format!("служба есть, OpenSCManager: {err}"));
            }
            let name2 = wide(SERVICE_NAME);
            let svc2 = OpenServiceW(scm2, name2.as_ptr(), SERVICE_ALL_ACCESS);
            if svc2.is_null() {
                let e2 = GetLastError();
                let _ = CloseServiceHandle(scm2);
                return Err(format!("OpenService: {e2}"));
            }
            ChangeServiceConfigW(
                svc2,
                SERVICE_NO_CHANGE,
                SERVICE_AUTO_START,
                SERVICE_NO_CHANGE,
                binw.as_ptr(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
            );
            let started = StartServiceW(svc2, 0, std::ptr::null());
            let _ = CloseServiceHandle(svc2);
            let _ = CloseServiceHandle(scm2);
            let base = if started != 0 { "служба обновлена и запущена" } else { "служба обновлена (уже запущена)" };
            let msg = match grant_interactive_start() {
                Ok(()) => base.to_string(),
                Err(e) => format!("{base} (права запуска: {e})"),
            };
            return Ok(msg);
        }
        let started = StartServiceW(svc, 0, std::ptr::null());
        let _ = CloseServiceHandle(svc);
        let _ = CloseServiceHandle(scm);
        let base = if started != 0 { "служба установлена и запущена" } else { "служба установлена (запустится при старте ПК)" };
        let msg = match grant_interactive_start() {
            Ok(()) => base.to_string(),
            Err(e) => format!("{base} (права запуска: {e})"),
        };
        Ok(msg)
    }
}

/// Остановить и удалить службу.
pub fn uninstall() -> Result<String, String> {
    unsafe {
        let scm = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT);
        if scm.is_null() {
            return Err(format!("OpenSCManager: {}", GetLastError()));
        }
        let name = wide(SERVICE_NAME);
        let svc = OpenServiceW(scm, name.as_ptr(), SERVICE_ALL_ACCESS);
        if svc.is_null() {
            let _ = CloseServiceHandle(scm);
            return Ok("служба не найдена".into());
        }
        let mut st: SERVICE_STATUS = std::mem::zeroed();
        let _ = ControlService(svc, SERVICE_CONTROL_STOP, &mut st);

        // Ждём STOPPED, а не «примерно секунду»: DeleteService у работающей службы
        // только помечает её, а exe остаётся занятым до выхода процесса.
        for _ in 0..40 {
            std::thread::sleep(Duration::from_millis(250));
            let mut now: SERVICE_STATUS = std::mem::zeroed();
            if QueryServiceStatus(svc, &mut now) != 0 && now.dwCurrentState == SERVICE_STOPPED {
                break;
            }
        }

        DeleteService(svc);
        let _ = CloseServiceHandle(svc);
        let _ = CloseServiceHandle(scm);
        Ok("служба остановлена и удалена".into())
    }
}

/// Служба сейчас запущена?
pub fn is_running() -> bool {
    unsafe {
        let scm = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT);
        if scm.is_null() {
            return false;
        }
        let name = wide(SERVICE_NAME);
        let svc = OpenServiceW(scm, name.as_ptr(), SERVICE_QUERY_STATUS);
        if svc.is_null() {
            let _ = CloseServiceHandle(scm);
            return false;
        }
        let mut st: SERVICE_STATUS = std::mem::zeroed();
        let ok = QueryServiceStatus(svc, &mut st);
        let running = ok != 0 && st.dwCurrentState == SERVICE_RUNNING;
        let _ = CloseServiceHandle(svc);
        let _ = CloseServiceHandle(scm);
        running
    }
}

/// Запустить уже установленную службу.
pub fn start_service() -> Result<String, String> {
    unsafe {
        let scm = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT);
        if scm.is_null() {
            return Err(format!("OpenSCManager: {}", GetLastError()));
        }
        let name = wide(SERVICE_NAME);
        let svc = OpenServiceW(scm, name.as_ptr(), SERVICE_START | SERVICE_QUERY_STATUS);
        if svc.is_null() {
            let _ = CloseServiceHandle(scm);
            return Err("служба не установлена".into());
        }
        let started = StartServiceW(svc, 0, std::ptr::null());
        let _ = CloseServiceHandle(svc);
        let _ = CloseServiceHandle(scm);
        if started != 0 {
            Ok("служба запущена".into())
        } else {
            let err = GetLastError();
            // ERROR_SERVICE_ALREADY_RUNNING — не ошибка для вызывающего.
            if err == 1056 {
                Ok("служба уже запущена".into())
            } else {
                Err(format!("StartService: ошибка Windows {err}"))
            }
        }
    }
}

/// Разрешить интерактивным пользователям запускать уже установленную службу.
/// CreateService по умолчанию даёт им только чтение/запрос; без права RP
/// обычный процесс, который SiaPublish запускает после сборки, не может
/// стартовать LocalSystem-службу и оставался бы без повышенных прав.
fn grant_interactive_start() -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    let out = std::process::Command::new("sc")
        .args(["sdshow", SERVICE_NAME])
        .creation_flags(0x0800_0000)
        .output()
        .map_err(|e| format!("sc sdshow: {e}"))?;
    if !out.status.success() {
        return Err("sc sdshow: служба не найдена".into());
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut sddl = text
        .lines()
        .find(|l| l.trim_start().starts_with("D:"))
        .map(|l| l.trim().to_string())
        .ok_or_else(|| "sc sdshow: нет DACL".to_string())?;
    if sddl.contains("(A;;RP;;;IU)") {
        return Ok(());
    }
    let extra = "(A;;RP;;;IU)(A;;RP;;;SU)";
    sddl = match sddl.find("S:(") {
        Some(pos) => format!("{}{}{}", &sddl[..pos], extra, &sddl[pos..]),
        None => format!("{sddl}{extra}"),
    };
    let out = std::process::Command::new("sc")
        .args(["sdset", SERVICE_NAME, &sddl])
        .creation_flags(0x0800_0000)
        .output()
        .map_err(|e| format!("sc sdset: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err("sc sdset: не удалось разрешить запуск службы пользователю".into())
    }
}

/// Поднять службу и дождаться, пока её SYSTEM-работник откроет порт.
/// Нужно и обычному процессу (делегирование после SiaPublish), и elevated-
/// ветке после установки службы.
pub fn start_service_and_wait(port: u16, timeout: Duration) -> Result<(), String> {
    if !is_running() {
        start_service()?;
    }
    let deadline = Instant::now() + timeout;
    loop {
        if is_running() && port_busy(port) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "служба не открыла порт {port} за {} с (нет SYSTEM-работника?)",
                timeout.as_secs()
            ));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Остановить службу (не удаляя) и ДОЖДАТЬСЯ, что она действительно встала.
/// Право на остановку — SERVICE_STOP (0x0020), а не SERVICE_CONTROL_STOP (это код
/// команды, а не право доступа: с ним OpenService отдаёт ручку без права Stop,
/// ControlService молча отвечает отказом, а служба продолжает работать).
pub fn stop_service() -> Result<String, String> {
    unsafe {
        let scm = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT);
        if scm.is_null() {
            return Err(format!("OpenSCManager: {}", GetLastError()));
        }
        let name = wide(SERVICE_NAME);
        let svc = OpenServiceW(scm, name.as_ptr(), SERVICE_STOP | SERVICE_QUERY_STATUS);
        if svc.is_null() {
            let err = GetLastError();
            let _ = CloseServiceHandle(scm);
            return Err(format!("OpenService: {err}"));
        }

        let mut st: SERVICE_STATUS = std::mem::zeroed();
        let ok = ControlService(svc, SERVICE_CONTROL_STOP, &mut st);
        let err = GetLastError();

        // Ждём STOPPED: пока служба жива, она держит exe и рабочий процесс.
        let mut stopped = false;
        for _ in 0..40 {
            std::thread::sleep(Duration::from_millis(250));
            let mut now: SERVICE_STATUS = std::mem::zeroed();
            if QueryServiceStatus(svc, &mut now) != 0 && now.dwCurrentState == SERVICE_STOPPED {
                stopped = true;
                break;
            }
        }

        let _ = CloseServiceHandle(svc);
        let _ = CloseServiceHandle(scm);

        if ok == 0 {
            return Err(format!("ControlService(STOP): {err}"));
        }
        if !stopped {
            return Err("служба не остановилась за 10 секунд".into());
        }
        Ok("служба остановлена".into())
    }
}
