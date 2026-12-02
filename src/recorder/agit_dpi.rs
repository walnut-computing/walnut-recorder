use std::env;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows::Win32::UI::Input::{
    GetRawInputDeviceInfoW, GetRawInputDeviceList, RAWINPUTDEVICELIST, RIDI_DEVICENAME,
    RIM_TYPEMOUSE,
};
use windows::Win32::UI::WindowsAndMessaging::FindWindowW;
use windows::core::w;

use super::Clock;
use super::events::{Event, Events};

pub(super) const SOURCE: &str = "maple_agit_profile";

const POLL_INTERVAL: Duration = Duration::from_millis(250);
const SQLITE_OK: c_int = 0;
const SQLITE_ROW: c_int = 100;
const SQLITE_DONE: c_int = 101;
const SQLITE_OPEN_READONLY: c_int = 1;

const QUERY: &CStr = c"
    SELECT dpi.value
    FROM t_profile_data AS profile
    JOIN t_configdata AS selected
      ON selected.profile = profile.profile AND selected.key = 'dpi_index'
    JOIN t_configdata AS dpi
      ON dpi.profile = profile.profile AND dpi.key = 'dpi_group' || selected.value || '_value'
    WHERE profile.status = 1
";

#[link(name = "winsqlite3", kind = "raw-dylib")]
unsafe extern "C" {
    fn sqlite3_open_v2(
        filename: *const c_char,
        db: *mut *mut c_void,
        flags: c_int,
        vfs: *const c_char,
    ) -> c_int;
    fn sqlite3_close(db: *mut c_void) -> c_int;
    fn sqlite3_prepare_v2(
        db: *mut c_void,
        sql: *const c_char,
        bytes: c_int,
        statement: *mut *mut c_void,
        tail: *mut *const c_char,
    ) -> c_int;
    fn sqlite3_step(statement: *mut c_void) -> c_int;
    fn sqlite3_column_text(statement: *mut c_void, column: c_int) -> *const c_char;
    fn sqlite3_finalize(statement: *mut c_void) -> c_int;
}

pub(super) struct AgitDpi {
    profile_path: CString,
}

impl AgitDpi {
    pub(super) fn detect() -> Option<Self> {
        // The utility keeps the profile database in sync while it is running.
        if unsafe { FindWindowW(None, w!("MAPLE AGIT MOUSE")) }.is_err() || !mouse_connected() {
            return None;
        }
        let path = PathBuf::from(env::var_os("LOCALAPPDATA")?)
            .join("MAPLE AGIT MOUSE Files/db/mouse-m3_datav1.db");
        let profile_path = CString::new(path.to_str()?).ok()?;
        Some(Self { profile_path })
    }

    pub(super) fn read(&self) -> Option<u32> {
        let mut db = null_mut();
        let mut statement = null_mut();
        unsafe {
            let open = sqlite3_open_v2(
                self.profile_path.as_ptr(),
                &mut db,
                SQLITE_OPEN_READONLY,
                null(),
            );
            let dpi = if open == SQLITE_OK
                && sqlite3_prepare_v2(db, QUERY.as_ptr(), -1, &mut statement, null_mut())
                    == SQLITE_OK
                && sqlite3_step(statement) == SQLITE_ROW
            {
                let text = sqlite3_column_text(statement, 0);
                let value = if text.is_null() {
                    None
                } else {
                    CStr::from_ptr(text)
                        .to_str()
                        .ok()
                        .and_then(|s| s.parse::<u32>().ok())
                };
                // An ambiguous profile or a failed query is an unavailable reading.
                value.filter(|&dpi| dpi > 0 && sqlite3_step(statement) == SQLITE_DONE)
            } else {
                None
            };
            sqlite3_finalize(statement);
            if !db.is_null() {
                sqlite3_close(db);
            }
            dpi
        }
    }

    pub(super) fn watch(
        self,
        events: Events,
        mut latest: Option<u32>,
    ) -> std::io::Result<(Sender<()>, JoinHandle<()>)> {
        let (stop, stopped) = mpsc::channel::<()>();
        let worker = thread::Builder::new()
            .name("maple-agit-dpi".into())
            .spawn(move || {
                while let Err(RecvTimeoutError::Timeout) = stopped.recv_timeout(POLL_INTERVAL) {
                    if let Some(dpi) = self.read()
                        && latest != Some(dpi)
                    {
                        events.send(
                            Clock::now(),
                            Event::MouseDpi {
                                dpi,
                                source: SOURCE,
                            },
                        );
                        latest = Some(dpi);
                    }
                }
            })?;
        Ok((stop, worker))
    }
}

fn mouse_connected() -> bool {
    let mut count = 0;
    let size = size_of::<RAWINPUTDEVICELIST>() as u32;
    if unsafe { GetRawInputDeviceList(None, &mut count, size) } != 0 || count == 0 {
        return false;
    }
    let mut devices = vec![RAWINPUTDEVICELIST::default(); count as usize];
    let found = unsafe { GetRawInputDeviceList(Some(devices.as_mut_ptr()), &mut count, size) };
    if found == u32::MAX {
        return false;
    }
    devices.truncate(found as usize);
    devices
        .into_iter()
        .filter(|device| device.dwType == RIM_TYPEMOUSE)
        .any(|device| {
            let mut chars = 0;
            if unsafe {
                GetRawInputDeviceInfoW(Some(device.hDevice), RIDI_DEVICENAME, None, &mut chars)
            } != 0
                || chars == 0
            {
                return false;
            }
            let mut name = vec![0u16; chars as usize];
            let len = unsafe {
                GetRawInputDeviceInfoW(
                    Some(device.hDevice),
                    RIDI_DEVICENAME,
                    Some(name.as_mut_ptr().cast()),
                    &mut chars,
                )
            };
            if len == u32::MAX {
                return false;
            }
            let name = String::from_utf16_lossy(&name).to_ascii_lowercase();
            // USB cable and 2.4 GHz receiver identities from the utility's config.xml.
            name.contains("vid_248a&pid_8208") || name.contains("vid_248a&pid_8373")
        })
}
