use std::thread::{self, JoinHandle};

use anyhow::{Context, Result, anyhow};
use windows::Win32::Foundation::ERROR_CANCELLED;
use windows::Win32::System::Diagnostics::Etw::*;
use windows::core::{GUID, PCWSTR, PWSTR};

use super::events::{Event, Events};

// Microsoft-Windows-DXGI and Microsoft-Windows-D3D9 runtime Present_Start events.
const DXGI: GUID = GUID::from_u128(0xca11c036_0102_4a2d_a6ad_f03cfed5d3c9);
const D3D9: GUID = GUID::from_u128(0x783aca0a_790e_4d7f_8451_aa850511c6b9);

#[repr(C)]
struct Properties {
    header: EVENT_TRACE_PROPERTIES,
    name: [u16; 128],
}

impl Properties {
    fn new() -> Self {
        let mut header = EVENT_TRACE_PROPERTIES {
            LogFileMode: EVENT_TRACE_REAL_TIME_MODE,
            LoggerNameOffset: std::mem::offset_of!(Self, name) as u32,
            FlushTimer: 1,
            ..Default::default()
        };
        header.Wnode.BufferSize = size_of::<Self>() as u32;
        header.Wnode.Flags = WNODE_FLAG_TRACED_GUID;
        header.Wnode.ClientContext = 1; // QueryPerformanceCounter
        Self {
            header,
            name: [0; 128],
        }
    }
}

struct Callback {
    pid: u32,
    events: Events,
}

unsafe extern "system" fn record(ptr: *mut EVENT_RECORD) {
    // The ETW worker owns the callback context until ProcessTrace returns.
    let record = unsafe { &*ptr };
    let context = unsafe { &*record.UserContext.cast::<Callback>() };
    let header = &record.EventHeader;
    if header.ProcessId != context.pid || header.TimeStamp <= 0 {
        return;
    }
    let runtime = match (header.ProviderId, header.EventDescriptor.Id) {
        (DXGI, 42 | 55) => "dxgi",
        (D3D9, 1) => "d3d9",
        _ => return,
    };
    let present_qpc = header.TimeStamp as u64;
    context.events.send(
        present_qpc,
        Event::Present {
            present_qpc,
            runtime,
        },
    );
}

pub struct PresentTrace {
    handle: CONTROLTRACE_HANDLE,
    consumer: Option<PROCESSTRACE_HANDLE>,
    worker: Option<JoinHandle<Result<()>>>,
}

impl PresentTrace {
    pub fn start(pid: u32, events: Events) -> Result<Self> {
        let mut props = Properties::new();
        let mut name: Vec<u16> = format!("WalnutRecorder-{}", std::process::id())
            .encode_utf16()
            .chain([0])
            .collect();
        let mut handle = CONTROLTRACE_HANDLE::default();
        unsafe { StartTraceW(&mut handle, PCWSTR(name.as_ptr()), &mut props.header) }
            .ok()
            .context("Starting ETW. Try an administrator terminal")?;
        let mut trace = Self {
            handle,
            consumer: None,
            worker: None,
        };
        let mut filter = EVENT_FILTER_DESCRIPTOR {
            Ptr: (&pid as *const u32) as u64,
            Size: size_of::<u32>() as u32,
            Type: EVENT_FILTER_TYPE_PID,
        };
        let params = ENABLE_TRACE_PARAMETERS {
            Version: 2,
            EnableFilterDesc: &mut filter,
            FilterDescCount: 1,
            ..Default::default()
        };
        for provider in [DXGI, D3D9] {
            unsafe {
                EnableTraceEx2(
                    handle,
                    &provider,
                    EVENT_CONTROL_CODE_ENABLE_PROVIDER.0,
                    TRACE_LEVEL_VERBOSE as u8,
                    2,
                    0,
                    0,
                    Some(&params),
                )
            }
            .ok()?;
        }
        let mut context = Box::new(Callback { pid, events });
        let mut logfile = EVENT_TRACE_LOGFILEW {
            LoggerName: PWSTR(name.as_mut_ptr()),
            Anonymous1: EVENT_TRACE_LOGFILEW_0 {
                ProcessTraceMode: PROCESS_TRACE_MODE_REAL_TIME
                    | PROCESS_TRACE_MODE_EVENT_RECORD
                    | PROCESS_TRACE_MODE_RAW_TIMESTAMP,
            },
            Anonymous2: EVENT_TRACE_LOGFILEW_1 {
                EventRecordCallback: Some(record),
            },
            Context: (&mut *context as *mut Callback).cast(),
            ..Default::default()
        };
        let consumer = unsafe { OpenTraceW(&mut logfile) };
        if consumer.Value == u64::MAX {
            return Err(windows::core::Error::from_thread()).context("Opening ETW consumer");
        }
        trace.consumer = Some(consumer);
        trace.worker = Some(thread::spawn(move || {
            let status = unsafe { ProcessTrace(&[consumer], None, None) };
            drop(context);
            drop(name);
            if status != ERROR_CANCELLED {
                status.ok()?;
            }
            Ok(())
        }));
        Ok(trace)
    }

    fn stop_session(&mut self) -> Result<u32> {
        let mut props = Properties::new();
        let status = unsafe {
            ControlTraceW(
                self.handle,
                PCWSTR::null(),
                &mut props.header,
                EVENT_TRACE_CONTROL_STOP,
            )
        };
        self.handle = CONTROLTRACE_HANDLE::default();
        status.ok()?;
        Ok(props.header.EventsLost)
    }

    pub fn finish(mut self) -> Result<u32> {
        let lost = self.stop_session();
        if lost.is_err() {
            self.close_consumer();
        }
        if let Some(worker) = self.worker.take() {
            worker
                .join()
                .map_err(|_| anyhow!("ETW thread panicked"))??;
        }
        self.close_consumer();
        lost
    }

    fn close_consumer(&mut self) {
        if let Some(consumer) = self.consumer.take() {
            let _ = unsafe { CloseTrace(consumer) };
        }
    }
}

impl Drop for PresentTrace {
    fn drop(&mut self) {
        if self.handle.Value != 0 {
            let _ = self.stop_session();
        }
        self.close_consumer();
    }
}
