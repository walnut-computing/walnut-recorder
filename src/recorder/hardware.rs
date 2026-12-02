use serde_json::{Value, json};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIDevice, IDXGIFactory1,
};
use windows::Win32::System::Registry::{
    HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegGetValueW,
};
use windows::Win32::System::SystemInformation::{
    GetLogicalProcessorInformationEx, GetPhysicallyInstalledSystemMemory, GlobalMemoryStatusEx,
    IMAGE_FILE_MACHINE, IMAGE_FILE_MACHINE_AMD64, IMAGE_FILE_MACHINE_ARM64,
    IMAGE_FILE_MACHINE_I386, MEMORYSTATUSEX, RelationProcessorCore,
};
use windows::Win32::System::Threading::{
    ALL_PROCESSOR_GROUPS, GetActiveProcessorCount, GetCurrentProcess, IsWow64Process2,
};
use windows::core::{Interface, PCWSTR, w};

const CPU_REGISTRY_KEY: PCWSTR = w!(r"HARDWARE\DESCRIPTION\System\CentralProcessor\0");
const OS_REGISTRY_KEY: PCWSTR = w!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion");

pub(super) fn snapshot() -> Value {
    let logical_processors = unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) };
    json!({
        "source": "probe",
        "cpu": {
            "name": registry_string(CPU_REGISTRY_KEY, w!("ProcessorNameString")),
            "architecture": system_architecture(),
            "cores": physical_cores(),
            "logical_processors": (logical_processors != 0).then_some(logical_processors),
        },
        "memory": memory(),
        "graphics_adapters": graphics_adapters(),
        "os": {
            "family": "windows",
            "major": registry_dword(OS_REGISTRY_KEY, w!("CurrentMajorVersionNumber")),
            "minor": registry_dword(OS_REGISTRY_KEY, w!("CurrentMinorVersionNumber")),
            "build": registry_string(OS_REGISTRY_KEY, w!("CurrentBuildNumber"))
                .and_then(|value| value.parse::<u32>().ok()),
            "revision": registry_dword(OS_REGISTRY_KEY, w!("UBR")),
            "edition": registry_string(OS_REGISTRY_KEY, w!("EditionID")),
            "display_version": registry_string(OS_REGISTRY_KEY, w!("DisplayVersion")),
        },
    })
}

fn registry_string(subkey: PCWSTR, value: PCWSTR) -> Option<String> {
    let mut buffer = [0u16; 256];
    let mut bytes = size_of_val(&buffer) as u32;
    unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            subkey,
            value,
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
    }
    .ok()
    .ok()?;
    utf16_string(&buffer)
}

fn registry_dword(subkey: PCWSTR, name: PCWSTR) -> Option<u32> {
    let mut value = 0u32;
    let mut bytes = size_of_val(&value) as u32;
    unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            subkey,
            name,
            RRF_RT_REG_DWORD,
            None,
            Some((&mut value as *mut u32).cast()),
            Some(&mut bytes),
        )
    }
    .ok()
    .ok()?;
    Some(value)
}

fn utf16_string(buffer: &[u16]) -> Option<String> {
    let end = buffer
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(buffer.len());
    let value = String::from_utf16_lossy(&buffer[..end]).trim().to_owned();
    (!value.is_empty()).then_some(value)
}

fn system_architecture() -> Option<&'static str> {
    let mut process = IMAGE_FILE_MACHINE::default();
    let mut native = IMAGE_FILE_MACHINE::default();
    unsafe { IsWow64Process2(GetCurrentProcess(), &mut process, Some(&mut native)) }.ok()?;
    match native {
        IMAGE_FILE_MACHINE_AMD64 => Some("x86_64"),
        IMAGE_FILE_MACHINE_ARM64 => Some("aarch64"),
        IMAGE_FILE_MACHINE_I386 => Some("x86"),
        _ => None,
    }
}

fn physical_cores() -> Option<u32> {
    let mut bytes = 0u32;
    // Windows reports the required buffer size when queried with no buffer.
    let _ = unsafe { GetLogicalProcessorInformationEx(RelationProcessorCore, None, &mut bytes) };
    if bytes == 0 {
        return None;
    }

    let mut buffer = vec![0u64; (bytes as usize).div_ceil(size_of::<u64>())];
    unsafe {
        GetLogicalProcessorInformationEx(
            RelationProcessorCore,
            Some(buffer.as_mut_ptr().cast()),
            &mut bytes,
        )
    }
    .ok()?;
    // The buffer is initialized, aligned for the call, and still alive while parsing.
    if bytes as usize > size_of_val(buffer.as_slice()) {
        return None;
    }
    let mut records =
        unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), bytes as usize) };

    let mut count = 0;
    while !records.is_empty() {
        // SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX starts with a 32-bit relationship and size.
        let size = u32::from_le_bytes(records.get(4..8)?.try_into().ok()?) as usize;
        if size < 8 {
            return None;
        }
        records = records.get(size..)?;
        count += 1;
    }
    (count != 0).then_some(count)
}

fn memory() -> Value {
    let mut installed_kib = 0u64;
    let installed = unsafe { GetPhysicallyInstalledSystemMemory(&mut installed_kib) }
        .ok()
        .and_then(|_| installed_kib.checked_mul(1024));
    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    let status = unsafe { GlobalMemoryStatusEx(&mut status) }
        .ok()
        .map(|_| status);
    json!({
        "installed_bytes": installed,
        "usable_bytes": status.as_ref().map(|memory| memory.ullTotalPhys),
        "available_bytes": status.map(|memory| memory.ullAvailPhys),
    })
}

fn graphics_adapters() -> Option<Vec<Value>> {
    let factory = unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }.ok()?;
    let mut adapters = Vec::new();
    for index in 0.. {
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(index) }) else {
            break;
        };
        let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
            continue;
        };
        if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
            continue;
        }
        // DXGI documents the IDXGIDevice IID as a query for the user-mode driver version.
        let driver_version = unsafe { adapter.CheckInterfaceSupport(&IDXGIDevice::IID) }
            .ok()
            .map(driver_version_string);
        adapters.push(json!({
            "name": utf16_string(&desc.Description),
            "vendor_id": desc.VendorId,
            "device_id": desc.DeviceId,
            "dedicated_video_memory_bytes": desc.DedicatedVideoMemory,
            "shared_system_memory_bytes": desc.SharedSystemMemory,
            "driver_version": driver_version,
        }));
    }
    Some(adapters)
}

fn driver_version_string(version: i64) -> String {
    let version = version as u64;
    format!(
        "{}.{}.{}.{}",
        version >> 48,
        (version >> 32) & 0xffff,
        (version >> 16) & 0xffff,
        version & 0xffff,
    )
}
