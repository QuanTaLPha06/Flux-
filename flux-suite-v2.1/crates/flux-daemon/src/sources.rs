//! Real Win32 source enumeration for OBS-style Scenes & Sources:
//! - Displays (DXGI outputs with resolution)
//! - Windows (visible top-level windows with titles)
//! - Audio Outputs (WASAPI active render endpoints)
//! - Audio Inputs (WASAPI active capture endpoints / microphones)

use flux_protocol::EnumeratedSources;
use windows::core::PWSTR;
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, TRUE};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
use windows::Win32::Media::Audio::{
    eCapture, eRender, IMMDeviceEnumerator, MMDeviceEnumerator, DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PropVariantToStringAlloc};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowLongW, GetWindowTextLengthW, GetWindowTextW, IsWindowVisible,
    GWL_EXSTYLE, WS_EX_TOOLWINDOW,
};

// PKEY_Device_FriendlyName = {a45c254e-df1c-4efd-8020-67d146a850e0}, 14
const PKEY_DEVICE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: windows::core::GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
    pid: 14,
};

pub fn list_available_sources() -> EnumeratedSources {
    EnumeratedSources {
        displays: enumerate_displays(),
        windows: enumerate_windows(),
        audio_outputs: enumerate_audio_devices(true),
        audio_inputs: enumerate_audio_devices(false),
    }
}

pub fn display_count() -> u32 {
    unsafe {
        if let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() {
            if let Ok(adapter) = factory.EnumAdapters1(0) {
                let mut i = 0u32;
                while adapter.EnumOutputs(i).is_ok() {
                    i += 1;
                }
                return i;
            }
        }
    }
    0
}

fn enumerate_displays() -> Vec<String> {
    let mut out = Vec::new();
    unsafe {
        if let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() {
            if let Ok(adapter) = factory.EnumAdapters1(0) {
                let mut i = 0u32;
                while let Ok(output) = adapter.EnumOutputs(i) {
                    if let Ok(desc) = output.GetDesc() {
                        let w = desc.DesktopCoordinates.right - desc.DesktopCoordinates.left;
                        let h = desc.DesktopCoordinates.bottom - desc.DesktopCoordinates.top;
                        out.push(format!("Display {i} ({w}x{h})"));
                    } else {
                        out.push(format!("Display {i}"));
                    }
                    i += 1;
                }
            }
        }
    }
    if out.is_empty() {
        out.push("Display 0 (Primary)".into());
    }
    out
}

fn enumerate_windows() -> Vec<String> {
    let mut list: Vec<String> = Vec::new();
    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        if !IsWindowVisible(hwnd).as_bool() {
            return TRUE;
        }
        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if (ex_style & WS_EX_TOOLWINDOW.0) != 0 {
            return TRUE;
        }
        // Skip hidden cloaked UWP background windows (Store, Calculator, Weather, Widgets).
        let mut cloaked = 0u32;
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut _,
            std::mem::size_of::<u32>() as u32,
        )
        .is_ok()
            && cloaked != 0
        {
            return TRUE;
        }
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return TRUE;
        }
        let mut buf = vec![0u16; (len + 1) as usize];
        let copied = GetWindowTextW(hwnd, &mut buf);
        if copied <= 0 {
            return TRUE;
        }
        let title = String::from_utf16_lossy(&buf[..copied as usize]).trim().to_string();
        if title.is_empty()
            || title == "Flux Studio"
            || title == "Flux Overlay"
            || title == "Program Manager"
            || title == "Windows Input Experience"
            || title == "Microsoft Text Input Application"
            || title == "Settings"
        {
            return TRUE;
        }
        let out = &mut *(lparam.0 as *mut Vec<String>);
        if out.len() < 24 && !out.contains(&title) {
            out.push(title);
        }
        TRUE
    }
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut list as *mut Vec<String> as isize));
    }
    list
}

fn enumerate_audio_devices(is_render: bool) -> Vec<String> {
    let mut out = Vec::new();
    unsafe {
        let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let res = (|| -> windows::core::Result<()> {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let flow = if is_render { eRender } else { eCapture };
            let coll = enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)?;
            let count = coll.GetCount()?;
            for i in 0..count.min(16) {
                let dev = coll.Item(i)?;
                let store = dev.OpenPropertyStore(STGM_READ)?;
                if let Ok(mut pv) = store.GetValue(&PKEY_DEVICE_FRIENDLY_NAME) {
                    if let Ok(pwstr) = PropVariantToStringAlloc(&pv) {
                        if let Ok(name) = pwstr.to_string() {
                            let trimmed = name.trim().to_string();
                            if !trimmed.is_empty() {
                                out.push(trimmed);
                            }
                        }
                        CoTaskMemFree(Some(pwstr.0 as *const _));
                    }
                    let _ = PropVariantClear(&mut pv);
                } else {
                    let fallback: PWSTR = dev.GetId()?;
                    if let Ok(id) = fallback.to_string() {
                        out.push(id);
                    }
                    CoTaskMemFree(Some(fallback.0 as *const _));
                }
            }
            Ok(())
        })();
        if com_ok {
            CoUninitialize();
        }
        let _ = res;
    }
    if out.is_empty() {
        out.push(if is_render {
            "Default Desktop Audio".into()
        } else {
            "Default Microphone".into()
        });
    }
    out
}
