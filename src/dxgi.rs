/* MIT License · Copyright (c) 2026 Elena Me, SiaGlobe, SiaPLC. Source: http://siaplc.ru · Part of SIA GLOBE Ecosystem. · MANIFEST-CODE-MIT */
// dxgi.rs — захват экрана через DXGI Desktop Duplication и переключение потока
// на нужный рабочий стол.
//
// Зачем: на экране входа/блокировки Windows (стол "Winlogon") GDI/BitBlt отдаёт
// чёрный кадр. Снять защищённый экран можно только через DirectX, прикрепившись
// к активному входному столу (OpenInputDesktop + SetThreadDesktop).

use windows::core::Interface;
use windows::Win32::Foundation::{HANDLE, HMODULE};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIAdapter, IDXGIDevice, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
    DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, SetThreadDesktop, DESKTOP_ACCESS_FLAGS,
    DESKTOP_CONTROL_FLAGS, HDESK, UOI_NAME,
};

/// Прикрепить текущий поток к активному входному столу. Возвращает
/// (это обычный стол пользователя "Default"?, имя стола).
pub fn attach_input_desktop() -> (bool, String) {
    unsafe {
        // 0x01FF — DESKTOP_ALL_ACCESS-подобный набор (как в рекомендации).
        let desk = match OpenInputDesktop(
            DESKTOP_CONTROL_FLAGS(0),
            false,
            DESKTOP_ACCESS_FLAGS(0x01FF),
        ) {
            Ok(d) => d,
            Err(_) => return (true, "Default".to_string()),
        };
        let name = desktop_name(desk);
        let _ = SetThreadDesktop(desk);
        let _ = CloseDesktop(desk);
        let is_default = name.eq_ignore_ascii_case("Default");
        (is_default, name)
    }
}

fn desktop_name(desk: HDESK) -> String {
    unsafe {
        let mut buf = [0u16; 64];
        let mut need: u32 = 0;
        let ok = GetUserObjectInformationW(
            HANDLE(desk.0),
            UOI_NAME,
            Some(buf.as_mut_ptr() as *mut core::ffi::c_void),
            (buf.len() * 2) as u32,
            Some(&mut need),
        )
        .is_ok();
        if ok {
            let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            String::from_utf16_lossy(&buf[..len])
        } else {
            "Default".to_string()
        }
    }
}

/// Имя активного входного стола (без привязки потока).
pub fn input_desktop_name() -> String {
    unsafe {
        match OpenInputDesktop(
            DESKTOP_CONTROL_FLAGS(0),
            false,
            DESKTOP_ACCESS_FLAGS(0x0001), // DESKTOP_READOBJECTS — хватает для имени
        ) {
            Ok(d) => {
                let n = desktop_name(d);
                let _ = CloseDesktop(d);
                n
            }
            Err(_) => "Default".to_string(),
        }
    }
}

/// Создать устройство D3D11 на заданном адаптере (None — адаптер по умолчанию).
unsafe fn create_device(
    drv: windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE,
    adapter: Option<&IDXGIAdapter>,
) -> Option<(ID3D11Device, ID3D11DeviceContext)> {
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    D3D11CreateDevice(
        adapter,
        drv,
        HMODULE::default(),
        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        Some(&[D3D_FEATURE_LEVEL_11_0]),
        7u32, // D3D11_SDK_VERSION
        Some(&mut device),
        None,
        Some(&mut context),
    )
    .ok()?;
    Some((device?, context?))
}

/// Найти адаптер и выход (монитор), реально подключённый к рабочему столу.
/// Берём выход с координатами (0,0) — он и есть основной дисплей.
fn pick_adapter_output() -> Option<(IDXGIAdapter, windows::Win32::Graphics::Dxgi::IDXGIOutput)> {
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let mut fallback: Option<(
            IDXGIAdapter,
            windows::Win32::Graphics::Dxgi::IDXGIOutput,
        )> = None;
        for a in 0..8u32 {
            let adapter = match factory.EnumAdapters(a) {
                Ok(x) => x,
                Err(_) => break,
            };
            for o in 0..8u32 {
                let output = match adapter.EnumOutputs(o) {
                    Ok(x) => x,
                    Err(_) => break,
                };
                let desc = output.GetDesc().ok();
                let attached = desc
                    .as_ref()
                    .map(|d| d.AttachedToDesktop.as_bool())
                    .unwrap_or(false);
                let at_origin = desc
                    .as_ref()
                    .map(|d| d.DesktopCoordinates.left == 0 && d.DesktopCoordinates.top == 0)
                    .unwrap_or(false);
                if attached && at_origin {
                    return Some((adapter, output));
                }
                if fallback.is_none() && attached {
                    fallback = Some((adapter.clone(), output));
                }
            }
        }
        fallback
    }
}

/// Первый подключённый выход адаптера (запасной путь).
fn pick_output(adapter: &IDXGIAdapter) -> Option<windows::Win32::Graphics::Dxgi::IDXGIOutput> {
    let mut first: Option<windows::Win32::Graphics::Dxgi::IDXGIOutput> = None;
    for i in 0..8u32 {
        match unsafe { adapter.EnumOutputs(i) } {
            Ok(o) => {
                let desc = unsafe { o.GetDesc() }.ok();
                let attached = desc
                    .as_ref()
                    .map(|d| d.AttachedToDesktop.as_bool())
                    .unwrap_or(false);
                if first.is_none() {
                    first = Some(o.clone());
                }
                if attached {
                    return Some(o);
                }
            }
            Err(_) => break,
        }
    }
    first
}

/// Захват через DXGI Desktop Duplication (основной выход/монитор).
pub struct DxgiCapturer {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: Option<IDXGIOutputDuplication>,
    staging: Option<ID3D11Texture2D>,
    staging_w: u32,
    staging_h: u32,
    last_rgb: Vec<u8>,
    last_w: u32,
    last_h: u32,
}

impl DxgiCapturer {
    pub fn new() -> Option<Self> {
        unsafe {
            // 1) Адаптер, который реально владеет подключённым выходом (0,0).
            if let Some((adapter, output)) = pick_adapter_output() {
                if let Some((device, context)) = create_device(D3D_DRIVER_TYPE_HARDWARE, Some(&adapter))
                    .or_else(|| create_device(D3D_DRIVER_TYPE_WARP, Some(&adapter)))
                {
                    if let Ok(output1) = output.cast::<IDXGIOutput1>() {
                        if let Ok(duplication) = output1.DuplicateOutput(&device) {
                            return Some(DxgiCapturer {
                                device,
                                context,
                                duplication: Some(duplication),
                                staging: None,
                                staging_w: 0,
                                staging_h: 0,
                                last_rgb: Vec::new(),
                                last_w: 0,
                                last_h: 0,
                            });
                        }
                    }
                }
            }
            // 2) Запасной путь: устройство по умолчанию → его адаптер → выход.
            let (device, context) = create_device(D3D_DRIVER_TYPE_HARDWARE, None)
                .or_else(|| create_device(D3D_DRIVER_TYPE_WARP, None))?;
            let dxgi_device: IDXGIDevice = device.cast().ok()?;
            let adapter = dxgi_device.GetAdapter().ok()?;
            let output = pick_output(&adapter)?;
            let output1: IDXGIOutput1 = output.cast().ok()?;
            let duplication = output1.DuplicateOutput(&device).ok()?;
            Some(DxgiCapturer {
                device,
                context,
                duplication: Some(duplication),
                staging: None,
                staging_w: 0,
                staging_h: 0,
                last_rgb: Vec::new(),
                last_w: 0,
                last_h: 0,
            })
        }
    }

    /// Полный кадр основного монитора в RGB (top-down). При отсутствии изменений
    /// отдаёт последний снятый кадр.
    pub fn grab_rgb(&mut self) -> Result<(Vec<u8>, u32, u32), String> {
        unsafe {
            let dup = match self.duplication.as_ref() {
                Some(d) => d,
                None => return Err("DXGI: дублирование не создано".to_string()),
            };
            let mut info: DXGI_OUTDUPL_FRAME_INFO = std::mem::zeroed();
            let mut res: Option<IDXGIResource> = None;
            match dup.AcquireNextFrame(1000, &mut info, &mut res) {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                    if !self.last_rgb.is_empty() {
                        return Ok((self.last_rgb.clone(), self.last_w, self.last_h));
                    }
                    return Err("DXGI: экран без изменений".to_string());
                }
                Err(e) => return Err(format!("DXGI AcquireNextFrame: {e}")),
            }
            let res = res.ok_or_else(|| "DXGI: нет кадра".to_string())?;
            let tex: ID3D11Texture2D = res.cast().map_err(|e| e.to_string())?;
            let mut d: D3D11_TEXTURE2D_DESC = std::mem::zeroed();
            tex.GetDesc(&mut d);
            let (w, h) = (d.Width, d.Height);
            if w == 0 || h == 0 {
                let _ = dup.ReleaseFrame();
                return Err("DXGI: нулевой размер кадра".to_string());
            }
            if self.staging.is_none() || self.staging_w != w || self.staging_h != h {
                let mut sd: D3D11_TEXTURE2D_DESC = std::mem::zeroed();
                sd.Width = w;
                sd.Height = h;
                sd.MipLevels = 1;
                sd.ArraySize = 1;
                sd.Format = d.Format;
                sd.SampleDesc.Count = 1;
                sd.SampleDesc.Quality = 0;
                sd.Usage = D3D11_USAGE_STAGING;
                sd.BindFlags = 0;
                sd.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                sd.MiscFlags = 0;
                let mut st: Option<ID3D11Texture2D> = None;
                self.device
                    .CreateTexture2D(&sd, None, Some(&mut st))
                    .map_err(|e| format!("DXGI CreateTexture2D: {e}"))?;
                self.staging = st;
                self.staging_w = w;
                self.staging_h = h;
            }
            let staging = self.staging.as_ref().ok_or("DXGI: staging не создан")?;
            self.context.CopyResource(staging, &tex);
            let mut mapped: D3D11_MAPPED_SUBRESOURCE = std::mem::zeroed();
            self.context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| format!("DXGI Map: {e}"))?;
            let row = (w as usize) * 4;
            let mut bgra = vec![0u8; row * (h as usize)];
            let src = mapped.pData as *const u8;
            for y in 0..h as usize {
                let sptr = src.add(y * mapped.RowPitch as usize);
                let dptr = bgra.as_mut_ptr().add(y * row);
                std::ptr::copy_nonoverlapping(sptr, dptr, row);
            }
            self.context.Unmap(staging, 0);
            let _ = dup.ReleaseFrame();

            let mut rgb = vec![0u8; (w as usize) * (h as usize) * 3];
            for (s, o) in bgra.chunks_exact(4).zip(rgb.chunks_exact_mut(3)) {
                o[0] = s[2];
                o[1] = s[1];
                o[2] = s[0];
            }
            self.last_rgb = rgb.clone();
            self.last_w = w;
            self.last_h = h;
            Ok((rgb, w, h))
        }
    }
}
