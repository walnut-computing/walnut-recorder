use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use serde_json::{Value, json};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, RECT, WAIT_TIMEOUT};
use windows::Win32::Graphics::Gdi::{
    DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW, GetMonitorInfoW,
    MONITOR_DEFAULTTONEAREST, MONITORINFOEXW, MonitorFromWindow,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    QueryFullProcessImageNameW, WaitForSingleObject,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowRect, IsIconic, IsWindow, SPI_GETMOUSE, SPI_GETMOUSESPEED,
    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
};
use windows::core::{PCWSTR, PWSTR};
use windows_capture::window::Window;

struct Process(HANDLE);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

pub struct Target {
    pub window: Window,
    pub hwnd: HWND,
    pub pid: u32,
    pub path: PathBuf,
    pub title: String,
    process: Process,
}

impl Target {
    pub fn find(exe: &str) -> Result<Self> {
        let foreground = unsafe { GetForegroundWindow() };
        let mut candidates = Window::enumerate()?;
        candidates.sort_by_key(|window| window.as_raw_hwnd() != foreground.0);
        let mut path_buffer = vec![0u16; 32768];
        let mut found_minimized = false;

        for window in candidates {
            if !window.is_valid() {
                continue;
            }
            let hwnd = HWND(window.as_raw_hwnd());
            let Ok(pid) = window.process_id() else {
                continue;
            };
            let Ok(handle) = (unsafe {
                OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                    false,
                    pid,
                )
            }) else {
                continue;
            };
            let process = Process(handle);
            let mut length = path_buffer.len() as u32;
            if unsafe {
                QueryFullProcessImageNameW(
                    handle,
                    PROCESS_NAME_FORMAT(0),
                    PWSTR(path_buffer.as_mut_ptr()),
                    &mut length,
                )
            }
            .is_err()
            {
                continue;
            }
            let path = PathBuf::from(String::from_utf16_lossy(&path_buffer[..length as usize]));
            let candidate =
                if Path::new(exe).file_name().and_then(|name| name.to_str()) == Some(exe) {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or_default()
                } else {
                    path.to_str().unwrap_or_default()
                };
            if candidate.eq_ignore_ascii_case(exe) {
                if unsafe { IsIconic(hwnd) }.as_bool() {
                    found_minimized = true;
                    continue;
                }
                let title = window.title().unwrap_or_default();
                return Ok(Self {
                    window,
                    hwnd,
                    pid,
                    path,
                    title,
                    process,
                });
            }
        }
        if found_minimized {
            bail!("The window for {exe} is minimized. Restore the game window before recording.");
        }
        bail!(
            "No visible window found for {exe}. Open the game first and pass its executable name."
        );
    }

    pub fn minimized(&self) -> bool {
        unsafe { IsIconic(self.hwnd) }.as_bool()
    }

    pub fn is_open(&self) -> bool {
        unsafe {
            WaitForSingleObject(self.process.0, 0) == WAIT_TIMEOUT
                && IsWindow(Some(self.hwnd)).as_bool()
        }
    }

    pub fn focused(&self) -> bool {
        (unsafe { GetForegroundWindow() }) == self.hwnd
    }

    pub fn rect(&self) -> Option<[i32; 4]> {
        let mut rect = RECT::default();
        unsafe { GetWindowRect(self.hwnd, &mut rect) }.ok()?;
        Some([rect.left, rect.top, rect.right, rect.bottom])
    }

    pub fn display(&self) -> Option<Value> {
        let mut monitor = MONITORINFOEXW::default();
        monitor.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        unsafe {
            let handle = MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST);
            GetMonitorInfoW(handle, &mut monitor.monitorInfo)
                .ok()
                .ok()?;
        }
        let mut mode = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        unsafe {
            EnumDisplaySettingsW(
                PCWSTR(monitor.szDevice.as_ptr()),
                ENUM_CURRENT_SETTINGS,
                &mut mode,
            )
        }
        .ok()
        .ok()?;
        let rect = monitor.monitorInfo.rcMonitor;
        Some(json!({
            "source": "probe", "width": mode.dmPelsWidth, "height": mode.dmPelsHeight,
            "refresh_hz": (mode.dmDisplayFrequency > 1).then_some(mode.dmDisplayFrequency),
            "window_covers_monitor": self.rect() == Some([rect.left, rect.top, rect.right, rect.bottom]),
        }))
    }
}

pub fn mouse_settings(dpi: Option<u32>) -> Value {
    let mut speed = 0i32;
    let mut acceleration = [0i32; 3];
    let none = SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0);
    let speed = unsafe {
        SystemParametersInfoW(
            SPI_GETMOUSESPEED,
            0,
            Some((&mut speed as *mut i32).cast()),
            none,
        )
    }
    .ok()
    .map(|_| speed);
    let acceleration = unsafe {
        SystemParametersInfoW(
            SPI_GETMOUSE,
            0,
            Some(acceleration.as_mut_ptr().cast()),
            none,
        )
    }
    .ok()
    .map(|_| acceleration);
    json!({
        "speed": {"source": "probe", "value": speed},
        "acceleration": {"source": "probe", "value": acceleration},
        "dpi": dpi.map(|value| json!({"source": "user", "value": value})),
    })
}
