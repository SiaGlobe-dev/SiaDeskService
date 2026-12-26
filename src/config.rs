/* MIT License · Copyright (c) 2026 Elena Me, SiaGlobe, SiaPLC. Source: http://siaplc.ru · Part of SIA GLOBE Ecosystem. · MANIFEST-CODE-MIT */
// config.rs — настройки SiaDeskService.
// Порт берётся из Глобального Диспетчера Стека (БД → снимок
// platform_stack_dispatcher.json, блок services.SiaDesk.port);
// если Диспетчера нет (чужая машина, Windows Server 2019) — законный
// дефолт 48803 и автономная работа с локальным config.json.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const DEFAULT_PORT: u16 = 48803;
/// Локальный порт трей-копии (пользователь). Служба/рабочий процесс шлёт сюда
/// команды интерфейса (например «открой окно просмотра») — окна рисует трей.
pub const DEFAULT_TRAY_PORT: u16 = 48804;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub port: Option<u16>,
    pub bind: String,
    /// Режим захвата: "high" — весь виртуальный рабочий стол (все мониторы,
    /// без обрезки); "primary" — только основной монитор.
    pub mode: String,
    /// Качество JPEG (1..=100) для /api/screen.jpg и /stream.mjpg.
    pub quality: u8,
    /// Кадров в секунду для MJPEG-потока.
    pub fps: u32,
    /// Дополнительное уменьшение кадра (0.1..1.0) — для медленных каналов.
    pub scale: f32,
    pub debug_log: bool,
    /// Режим разработчика: разрешить DevTools (F12) в окне настроек.
    /// По умолчанию выключен — обычному пользователю инспектор закрыт.
    pub dev_mode: bool,
    /// Устаревшее поле для совместимости со старыми config.json.
    /// Принудительно сбрасывается в false: открытого доступа больше нет.
    #[serde(default)]
    pub open_access: bool,
    /// Доверенная локальная сеть: подключение с локального/частного адреса
    /// (127.0.0.1, 192.168.*, 10.*, 172.16–31.*) не требует ключа устройства —
    /// достаточно логина и пароля. Снаружи ключ обязателен. По умолчанию включено.
    #[serde(default = "default_true")]
    pub trust_local_network: bool,
    /// Дополнительные доверенные IPv4/IPv6-адреса или сети CIDR, явно
    /// добавленные администратором к подсетям этого ПК. Работают только при
    /// включённом trust_local_network. Одиночный адрес хранится как /32 или /128.
    #[serde(default)]
    pub extra_trusted_ips: Vec<String>,
    /// Автообновление: проверять новую версию при запуске.
    pub auto_update: bool,
    /// Адрес Sia Store (если задан); иначе берётся из Диспетчера.
    pub store: Option<String>,
    /// URL, откуда брать внешний IP. Пусто — встроенный список публичных сервисов.
    #[serde(default = "default_ext_ip_url")]
    pub ext_ip_url: String,
    /// Предлагать обновления-релизы (канал release).
    #[serde(default = "default_true")]
    pub offer_release: bool,
    /// Предлагать обновления-beta (канал beta).
    #[serde(default)]
    pub offer_beta: bool,
    /// Рисовать системный курсор прямо в кадр. По умолчанию НЕТ: курсор шлётся
    /// отдельным сообщением, клиент рисует свой — так движение мыши не «грязнит»
    /// плитки и не раздувает трафик.
    #[serde(default)]
    pub draw_cursor: bool,
    /// Запускать с правами администратора. Нужно, чтобы управлять окнами
    /// повышенных прав (Диспетчер задач, regedit, UAC): Windows не пропускает
    /// ввод из процесса обычного уровня (UIPI). При включении при старте будет
    /// запрос UAC. Отключается ключом --no-elevate.
    #[serde(default = "default_true")]
    pub elevate: bool,
    /// Ставить SiaDesk системной службой (SYSTEM, наивысшие права). После
    /// первого запуска от администратора служба сама держит рабочий процесс в
    /// сессии пользователя — управляются и окна повышенных прав.
    #[serde(default = "default_true")]
    pub service: bool,
    /// Локальный порт трей-копии (пользовательский интерфейс). Служба/рабочий
    /// процесс не рисует окна сам — он просит трей открыть форму/окно просмотра.
    #[serde(default)]
    pub tray_port: Option<u16>,
    /// Файл-реестр ключей для обновлений: сюда пишем соль и хеш ключа устройства,
    /// чтобы магазин пускал к DEBUG-архивам снаружи. Пусто — в магазин не пишем.
    #[serde(default)]
    pub debug_keys: String,
    /// Свой номер узла: «unix-время-случайные байты», как номер книги у клиента.
    /// Пишется один раз при первом старте и больше не меняется — по нему в обмене
    /// видно, кто именно кому копирует файлы.
    #[serde(default)]
    pub book_number: String,
}

fn default_true() -> bool {
    true
}

fn default_ext_ip_url() -> String {
    String::new()
}

impl Default for Config {
    fn default() -> Self {
        Config {
            port: None,
            bind: "0.0.0.0".to_string(),
            mode: "high".to_string(),
            quality: 80,
            fps: 5,
            scale: 1.0,
            debug_log: false,
            dev_mode: false,
            open_access: false,
            trust_local_network: true,
            extra_trusted_ips: Vec::new(),
            auto_update: true,
            store: None,
            ext_ip_url: default_ext_ip_url(),
            offer_release: true,
            offer_beta: false,
            draw_cursor: false,
            elevate: true,
            service: true,
            tray_port: None,
            debug_keys: String::new(),
            book_number: String::new(),
        }
    }
}

impl Config {
    pub fn normalized(mut self) -> Self {
        // Открытого доступа без логина и пароля нет. Доверие к LAN — явная
        // настройка: она не отключает логин/пароль и не открывает внешние адреса.
        self.open_access = false;
        self.extra_trusted_ips = crate::networks::normalize_extra_rules(&self.extra_trusted_ips);
        if self.mode != "primary" {
            self.mode = "high".to_string();
        }
        self.quality = self.quality.clamp(1, 100);
        self.fps = self.fps.clamp(1, 30);
        self.scale = self.scale.clamp(0.1, 1.0);
        if self.bind.is_empty() {
            self.bind = "0.0.0.0".to_string();
        }
        self
    }

    pub fn load(path: &Path) -> Config {
        let mut cfg = match std::fs::read_to_string(path) {
            Ok(text) => serde_json::from_str::<Config>(&text).unwrap_or_default(),
            Err(_) => Config::default(),
        };

        cfg = cfg.normalized();

        // Номер узла — один навсегда: без него обмен не знает, кто отправитель.
        if cfg.book_number.trim().is_empty() {
            cfg.book_number = Config::new_book_number();
            cfg.save(path);
        }

        cfg
    }

    /// Номер узла в том же виде, что номер книги у клиента:
    /// «1794447402-10ea1bd6-3d7e-416c-aa2d-b564b5f03305».
    fn new_book_number() -> String {
        use rand::RngCore;

        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);

        let mut raw = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut raw);

        let hex: String = raw.iter().map(|b| format!("{b:02x}")).collect();

        format!(
            "{}-{}-{}-{}-{}-{}",
            secs,
            &hex[0..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..32]
        )
    }

    pub fn save(&self, path: &Path) {
        if let Ok(data) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(path, data);
        }
    }

    pub fn resolved_port(&self) -> u16 {
        self.port.unwrap_or(DEFAULT_PORT).max(1)
    }

    pub fn resolved_tray_port(&self) -> u16 {
        self.tray_port.unwrap_or(DEFAULT_TRAY_PORT).max(1)
    }
}

pub struct Context {
    pub cfg: Config,
    pub exe_dir: PathBuf,
    pub config_path: PathBuf,
    pub log_path: PathBuf,
}

/// Порт приёма (если приёмник на другой машине) — из своего config.json или дефолт.
/// Общий JSON-файл Диспетчера больше не читаем.
pub fn dispatcher_port() -> u16 {
    DEFAULT_PORT
}

fn arg_value(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

pub fn ctx_from_args() -> Context {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("SiaDeskService.exe"));
    let exe_dir = exe
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));

    let config_path = arg_value(&args, "--config")
        .map(PathBuf::from)
        .unwrap_or_else(|| exe_dir.join("config.json"));

    let mut cfg = Config::load(&config_path);
    if let Some(port) = arg_value(&args, "--port").and_then(|p| p.parse::<u16>().ok()) {
        cfg.port = Some(port);
    }
    if let Some(bind) = arg_value(&args, "--bind") {
        cfg.bind = bind;
    }
    if let Some(mode) = arg_value(&args, "--mode") {
        cfg.mode = mode;
    }
    if args.iter().any(|a| a == "--debug") {
        cfg.debug_log = true;
    }
    if args.iter().any(|a| a == "--dev") {
        cfg.dev_mode = true;
    }
    if args.iter().any(|a| a == "--no-elevate") {
        cfg.elevate = false;
    }
    cfg = cfg.normalized();

    if cfg.port.is_none() {
        cfg.port = Some(cfg.resolved_port());
        cfg.save(&config_path);
    }
    // Убираем устаревшее поле input_port (порт 48806) из config.json, если осталось.
    if std::fs::read_to_string(&config_path)
        .map(|t| t.contains("input_port"))
        .unwrap_or(false)
    {
        cfg.save(&config_path);
    }

    let log_dir = config_path
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| exe_dir.clone());
    let log_path = log_dir.join("sia_desk_server.log");

    Context {
        cfg,
        exe_dir,
        config_path,
        log_path,
    }
}

pub fn log_line_path(path: &Path, msg: &str) {
    let ts = chrono_now();
    let line = format!("[{ts}] {msg}\r\n");
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = f.write_all(line.as_bytes());
    }
}

pub fn log_line(ctx: &Context, msg: &str) {
    if ctx.cfg.debug_log {
        log_line_path(&ctx.log_path, msg);
    }
}

/// Метка времени (локальное время).
pub fn chrono_now() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

/// Точное имя файла сборки (как в магазине): SiaDesk-<версия>[_<дата>].zip.
/// Версия и дата-время вшиты при публикации — значит, программа знает своё имя.
pub fn artifact_name() -> String {
    let ver = env!("CARGO_PKG_VERSION");
    let mode = if cfg!(debug_assertions) { "debug" } else { "release" };
    let stamp = option_env!("SIA_BUILD_DATE")
        .map(|s| s.replace(' ', "_").replace(':', "-"))
        .unwrap_or_default();
    if stamp.is_empty() {
        format!("SiaDesk-{}-{}.zip", ver, mode)
    } else {
        format!("SiaDesk-{}-{}_{}.zip", ver, mode, stamp)
    }
}

/// Блок «О компании» для страницы настроек (СТАНДАРТ docs/STANDARD-FOOTER.md).
/// Данные — из Диспетчера (`sia_globe_site.footer.about`); при его отсутствии —
/// законный дефолт (тот же текст). Ссылки ведут на сайт экосистемы.
pub fn legal_html() -> String {
    // Подвал закреплён внизу окна: полный текст манифеста + версия программы
    // и канал сборки (debug/release) — чтобы сразу видеть, что за сборка.
    let mode = if cfg!(debug_assertions) { "DEBUG" } else { "RELEASE" };
    format!(
        "<div class=\"legal-footer\"><span style=\"flex:1;text-align:center;font-size:14px;font-weight:700;color:var(--muted,#39404f)\">SIA GLOBE © 2026 · Сайт: http://siaplc.ru · Разработчик: Elena Me · Лицензия: Free · MANIFEST-FOOTER-MIT · Версия: {} · {}</span></div>",
        env!("CARGO_PKG_VERSION"),
        mode
    )
}

/// Внешний адрес магазина: config.json ("store") → Диспетчер (store.url) → дефолт.
/// Один источник пути для ссылок на файлы.
fn store_url() -> String {
    if let Ok(t) = std::fs::read_to_string(config_json_path()) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&t) {
            if let Some(s) = v.get("store").and_then(|x| x.as_str()) {
                let s = s.trim_end_matches('/');
                if !s.is_empty() {
                    return s.to_string();
                }
            }
        }
    }
    "http://siaplc.ru".to_string()
}

/// Путь к config.json рядом с EXE (для чтения поля "store").
fn config_json_path() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("config.json")))
        .unwrap_or_else(|| PathBuf::from("config.json"))
}
