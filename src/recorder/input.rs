use anyhow::Result;
use windows::Win32::Foundation::HWND;
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::UI::Input::{
    GetRawInputData, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RID_DEVICE_INFO_TYPE,
    RID_INPUT, RIDEV_INPUTSINK, RIM_TYPEKEYBOARD, RIM_TYPEMOUSE, RegisterRawInputDevices,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::w;

use super::Clock;
use super::events::{Event, Events, SessionEnd};
use super::target::Target;

pub struct Input(HWND);

impl Input {
    pub fn register() -> Result<Self> {
        let window = Self(unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!(""),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )?
        });
        let devices = [2, 6].map(|usage| RAWINPUTDEVICE {
            usUsagePage: 1,
            usUsage: usage,
            dwFlags: RIDEV_INPUTSINK,
            hwndTarget: window.0,
        });
        unsafe { RegisterRawInputDevices(&devices, size_of::<RAWINPUTDEVICE>() as u32)? };
        Ok(window)
    }

    pub fn run(
        input: Option<(&Self, &Target)>,
        events: &Events,
        end: &SessionEnd,
        clock: Clock,
        mut done: impl FnMut() -> bool,
    ) -> u64 {
        let target = input.map(|(_, target)| target);
        let mut focused = None;
        let mut focus_start = Clock::now();
        let mut focus_tick = unsafe { GetTickCount() };
        let mut focused_ticks = 0;
        let mut msg = MSG::default();
        let control_interval = clock.hz.div_ceil(100);
        let mut next_control_poll = 0;
        loop {
            let pending = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool();
            let now = Clock::now();
            // Check worker and target health at the idle polling cadence even
            // when a high-rate mouse keeps the input queue busy.
            let finished = if now >= next_control_poll {
                next_control_poll = now + control_interval;
                done() || target.is_some_and(|target| !target.is_open())
            } else {
                false
            };
            if finished || !events.includes(now) {
                if pending {
                    unsafe { DispatchMessageW(&msg) };
                }
                break;
            }
            let active = target.is_some_and(Target::focused);
            if let Some(target) = target
                && focused != Some(active)
            {
                if focused == Some(true) {
                    focused_ticks += now - focus_start;
                }
                focused = Some(active);
                focus_start = now;
                focus_tick = unsafe { GetTickCount() };
                events.send(
                    now,
                    Event::Focus {
                        focused: active,
                        rect: target.rect(),
                    },
                );
            }
            if pending {
                // Drop queued messages older than (or indistinguishable from) focus acquisition.
                if active
                    && msg.message == WM_INPUT
                    && input.is_some_and(|(input, _)| msg.hwnd == input.0)
                    && (msg.time.wrapping_sub(focus_tick) as i32) > 0
                {
                    read_packet(events, now, HRAWINPUT(msg.lParam.0 as _));
                }
                unsafe { DispatchMessageW(&msg) };
            } else {
                let wait_ms = ((next_control_poll - now) * 1_000).div_ceil(clock.hz) as u32;
                unsafe {
                    MsgWaitForMultipleObjectsEx(None, wait_ms, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
                };
            }
        }
        let end_qpc = end.stop();
        if let Some(target) = target
            && focused == Some(true)
        {
            focused_ticks += end_qpc - focus_start;
            events.send(
                end_qpc,
                Event::Focus {
                    focused: false,
                    rect: target.rect(),
                },
            );
        }
        focused_ticks
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

fn read_packet(events: &Events, now: u64, handle: HRAWINPUT) {
    let mut packet = RAWINPUT::default();
    let mut size = size_of::<RAWINPUT>() as u32;
    let bytes = unsafe {
        GetRawInputData(
            handle,
            RID_INPUT,
            Some((&mut packet as *mut RAWINPUT).cast()),
            &mut size,
            size_of::<RAWINPUTHEADER>() as u32,
        )
    };
    if bytes < size_of::<RAWINPUTHEADER>() as u32 || bytes == u32::MAX {
        return;
    }
    let device_id = packet.header.hDevice.0 as usize;
    match RID_DEVICE_INFO_TYPE(packet.header.dwType) {
        RIM_TYPEKEYBOARD => {
            let key = unsafe { packet.data.keyboard };
            if key.VKey != 0xff {
                events.send(
                    now,
                    Event::Key {
                        vkey: key.VKey,
                        scancode: key.MakeCode,
                        flags: key.Flags,
                        down: key.Flags & RI_KEY_BREAK as u16 == 0,
                        device_id,
                    },
                );
            }
        }
        RIM_TYPEMOUSE => {
            let mouse = unsafe { packet.data.mouse };
            if mouse.usFlags.0 & 1 == 0 && (mouse.lLastX != 0 || mouse.lLastY != 0) {
                events.send(
                    now,
                    Event::MouseMove {
                        dx: mouse.lLastX,
                        dy: mouse.lLastY,
                        device_id,
                    },
                );
            }
            let buttons = unsafe { mouse.Anonymous.Anonymous };
            let flags = buttons.usButtonFlags;
            for button in 0..5 {
                for (down, bit) in [(true, 1), (false, 2)] {
                    if flags & (bit << (2 * button)) != 0 {
                        events.send(
                            now,
                            Event::MouseButton {
                                button: button + 1,
                                down,
                                device_id,
                            },
                        );
                    }
                }
            }
            for (horizontal, bit) in [(false, RI_MOUSE_WHEEL), (true, RI_MOUSE_HWHEEL)] {
                if flags & bit as u16 != 0 {
                    events.send(
                        now,
                        Event::Wheel {
                            delta: buttons.usButtonData as i16,
                            horizontal,
                            device_id,
                        },
                    );
                }
            }
        }
        _ => {}
    }
}
