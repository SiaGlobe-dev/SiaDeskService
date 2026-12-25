/* MIT License · Copyright (c) 2026 Elena Me, SiaGlobe, SiaPLC. Source: http://siaplc.ru · Part of SIA GLOBE Ecosystem. · MANIFEST-CODE-MIT */
// build.rs — встраивание версии и имени в SiaDeskService.exe (ресурс VERSIONINFO).
//
// Зачем: у Rust-сборки по умолчанию в exe нет ни версии, ни описания. Из-за этого
// SiaUpdater видел «версию 0.0.0», а антивирусы относятся к «анонимному» файлу хуже.
//
// Версия берётся из Cargo.toml (CARGO_PKG_VERSION) — SiaPublish поднимает её там
// перед сборкой, отдельного источника не нужно.
// Схема: version.rc → windres (w64devkit) → version.o → линкуется в exe.
// Если windres нет (чужая машина) — просто пропускаем, сборка не падает.

fn main() {
    println!("cargo:rerun-if-env-changed=CARGO_PKG_VERSION");

    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".to_string());
    let out_dir = std::env::var("OUT_DIR").expect("OUT_DIR не задан");
    let rc = std::path::Path::new(&out_dir).join("version.rc");
    let obj = std::path::Path::new(&out_dir).join("version.o");

    let _ = std::fs::write(&rc, version_rc(&version));

    let ok = std::process::Command::new("windres")
        .args(["-O", "coff"])
        .arg(&rc)
        .args(["-o", obj.to_str().unwrap()])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    if ok && obj.exists() {
        println!("cargo:rustc-link-arg={}", obj.display());
    }
}

/// Числовой вид версии: "0.1.38" → "0,1,38,0" (первые три числа).
fn version_ver(v: &str) -> String {
    let nums: Vec<u32> = v
        .split(|c| c == '-' || c == '.' || c == '+')
        .filter_map(|p| p.parse::<u32>().ok())
        .take(3)
        .collect();

    let a = nums.first().copied().unwrap_or(0);
    let b = nums.get(1).copied().unwrap_or(0);
    let c = nums.get(2).copied().unwrap_or(0);
    format!("{a},{b},{c},0")
}

fn version_rc(version: &str) -> String {
    let ver = version_ver(version);

    // Имя ресурса — число 1 (VS_VERSION_INFO == 1), а не строка: со строкой
    // Win32-API (GetFileVersionInfo) ресурс не находит. Отлажено на SiaUpdater.
    format!(
        r#"#pragma code_page(65001)
#define STR_VERSION "{version}"

1 VERSIONINFO
FILEVERSION    {ver}
PRODUCTVERSION {ver}
FILEFLAGSMASK  0x3fL
FILEFLAGS      0x0L
FILEOS         0x40004L
FILETYPE       0x1L
FILESUBTYPE    0x0L
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904b0"
        BEGIN
            VALUE "CompanyName",      "Elena Me, SiaGlobe"
            VALUE "FileDescription",  "SiaDeskService — захват экрана и удалённый ввод (служба)"
            VALUE "FileVersion",      STR_VERSION
            VALUE "InternalName",     "SiaDeskService"
            VALUE "LegalCopyright",   "Copyright (c) 2026 Elena Me, SiaGlobe. Free."
            VALUE "OriginalFilename", "SiaDeskService.exe"
            VALUE "ProductName",      "SiaDeskService"
            VALUE "ProductVersion",   STR_VERSION
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x409, 1200
    END
END
"#
    )
}
