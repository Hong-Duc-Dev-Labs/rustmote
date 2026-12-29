//! SudoVDA IOCTL ABI client (pinned to upstream
//! `Common/Include/sudovda-ioctl.h`, protocol 0.2.1).
//!
//! All framing structs are `#[repr(C)]` and tested against the exact header
//! sizes/offsets so a driver ABI change fails in unit tests before touching a
//! device.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rustmote_core::{
    CoreError, DriverStatus, ModeUpdateResult, VirtualDisplayBackend, VirtualDisplaySpec,
    VirtualMonitorHandle,
};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_GET_DEVICE_INTERFACE_LIST_PRESENT, CM_Get_Device_Interface_ListW,
    CM_Get_Device_Interface_List_SizeW, CR_SUCCESS,
};
use windows::Win32::Foundation::{CloseHandle, HANDLE, LUID};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::core::{GUID, PCWSTR};

/// `FILE_DEVICE_UNKNOWN` (0x22) + `METHOD_BUFFERED` (0) + `FILE_ANY_ACCESS` (0).
const fn ctl_code(function: u32) -> u32 {
    (0x22 << 16) | (function << 2)
}

pub const IOCTL_ADD_VIRTUAL_DISPLAY: u32 = ctl_code(0x800);
pub const IOCTL_REMOVE_VIRTUAL_DISPLAY: u32 = ctl_code(0x801);
pub const IOCTL_SET_RENDER_ADAPTER: u32 = ctl_code(0x802);
pub const IOCTL_GET_WATCHDOG: u32 = ctl_code(0x803);
pub const IOCTL_DRIVER_PING: u32 = ctl_code(0x888);
pub const IOCTL_GET_PROTOCOL_VERSION: u32 = ctl_code(0x8FF);

/// `{e5bcc234-1e0c-418a-a0d4-ef8b7501414d}` from `sudovda-ioctl.h`.
pub const SUDOVDA_INTERFACE_GUID: GUID = GUID::from_u128(0xe5bcc234_1e0c_418a_a0d4_ef8b7501414d);

pub const PROTOCOL_MAJOR: u8 = 0;
pub const PROTOCOL_MINOR_MIN: u8 = 2;
/// Driver watchdog timeout accepted by the host (upstream default is 3 s).
pub const MAX_WATCHDOG_SECS: u32 = 5;
pub const ACTIVE_DISPLAYS_FILE: &str = "vdd-active-monitors.txt";

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VdaProtocolVersion {
    pub major: u8,
    pub minor: u8,
    pub incremental: u8,
    pub test_build: u8,
}

impl VdaProtocolVersion {
    #[must_use]
    pub fn display(&self) -> String {
        format!(
            "{}.{}.{}{}",
            self.major,
            self.minor,
            self.incremental,
            if self.test_build != 0 { "-test" } else { "" }
        )
    }

    #[must_use]
    pub fn is_compatible(&self) -> bool {
        self.major == PROTOCOL_MAJOR && self.minor >= PROTOCOL_MINOR_MIN
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtualDisplayAddParams {
    pub width: u32,
    pub height: u32,
    pub refresh_rate: u32,
    pub monitor_guid: GUID,
    pub device_name: [u8; 14],
    pub serial_number: [u8; 14],
}

impl VirtualDisplayAddParams {
    /// Build the exact 56-byte `VIRTUAL_DISPLAY_ADD_PARAMS` payload.
    #[must_use]
    pub fn new(spec: &VirtualDisplaySpec, guid: GUID) -> Self {
        let mut device_name = [0u8; 14];
        device_name[..8].copy_from_slice(b"Rustmote");
        let mut serial_number = [0u8; 14];
        let serial = format!("RM{:08X}", spec.display_key as u32);
        let len = serial.len().min(13);
        serial_number[..len].copy_from_slice(&serial.as_bytes()[..len]);
        Self {
            width: spec.width,
            height: spec.height,
            refresh_rate: spec.refresh_mhz,
            monitor_guid: guid,
            device_name,
            serial_number,
        }
    }

    #[must_use]
    pub fn to_bytes(&self) -> [u8; 56] {
        let mut out = [0u8; 56];
        out[0..4].copy_from_slice(&self.width.to_le_bytes());
        out[4..8].copy_from_slice(&self.height.to_le_bytes());
        out[8..12].copy_from_slice(&self.refresh_rate.to_le_bytes());
        out[12..28].copy_from_slice(&guid_to_bytes(self.monitor_guid));
        out[28..42].copy_from_slice(&self.device_name);
        out[42..56].copy_from_slice(&self.serial_number);
        out
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VirtualDisplayAddOut {
    pub adapter_luid: LUID,
    pub target_id: u32,
}

impl VirtualDisplayAddOut {
    /// Decode the 12-byte `VIRTUAL_DISPLAY_ADD_OUT` result.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, CoreError> {
        if bytes.len() < 12 {
            return Err(CoreError::Backend(format!(
                "SudoVDA add output too small: {} bytes",
                bytes.len()
            )));
        }
        Ok(Self {
            adapter_luid: LUID {
                LowPart: u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
                HighPart: i32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
            },
            target_id: u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
        })
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtualDisplayRemoveParams {
    pub monitor_guid: GUID,
}

impl VirtualDisplayRemoveParams {
    #[must_use]
    pub fn to_bytes(&self) -> [u8; 16] {
        guid_to_bytes(self.monitor_guid)
    }
}

/// `VIRTUAL_DISPLAY_GET_WATCHDOG_OUT`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WatchdogState {
    pub timeout_secs: u32,
    pub countdown_secs: u32,
}

impl WatchdogState {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, CoreError> {
        if bytes.len() < 8 {
            return Err(CoreError::Backend("SudoVDA watchdog output too small".into()));
        }
        Ok(Self {
            timeout_secs: u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
            countdown_secs: u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
        })
    }
}

pub fn validate_watchdog(timeout_secs: u32) -> Result<(), String> {
    if (1..=MAX_WATCHDOG_SECS).contains(&timeout_secs) {
        Ok(())
    } else if timeout_secs == 0 {
        Err(
            "SudoVDA watchdog is disabled (registry watchdog=0); set it to 3 seconds and reload the driver"
                .into(),
        )
    } else {
        Err(format!(
            "SudoVDA watchdog timeout {timeout_secs}s exceeds safe maximum {MAX_WATCHDOG_SECS}s"
        ))
    }
}

/// Pack a Win32 `LUID` (`HighPart << 32 | LowPart`) into `u64`.
#[must_use]
pub fn pack_luid(luid: LUID) -> u64 {
    ((luid.HighPart as u32 as u64) << 32) | u64::from(luid.LowPart)
}

/// Unpack a `u64` into a Win32 `LUID`.
#[must_use]
pub fn unpack_luid(luid: u64) -> LUID {
    LUID {
        LowPart: luid as u32,
        HighPart: (luid >> 32) as i32,
    }
}

/// Convert a GUID to the host's stable 16-byte little-endian layout.
#[must_use]
pub fn guid_to_bytes(guid: GUID) -> [u8; 16] {
    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&guid.data1.to_le_bytes());
    out[4..6].copy_from_slice(&guid.data2.to_le_bytes());
    out[6..8].copy_from_slice(&guid.data3.to_le_bytes());
    out[8..16].copy_from_slice(&guid.data4);
    out
}

/// Inverse of [`guid_to_bytes`].
#[must_use]
pub fn guid_from_bytes(bytes: [u8; 16]) -> GUID {
    GUID {
        data1: u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
        data2: u16::from_le_bytes([bytes[4], bytes[5]]),
        data3: u16::from_le_bytes([bytes[6], bytes[7]]),
        data4: [
            bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
        ],
    }
}

/// Deterministic SudoVDA monitor container GUID derived from the peer key.
#[must_use]
pub fn monitor_guid_for_key(display_key: u64) -> GUID {
    let key = if display_key == 0 {
        0x5255_5354_4D4F_5445
    } else {
        display_key
    };
    let mut bytes = [0u8; 16];
    bytes[0..8].copy_from_slice(&key.to_le_bytes());
    bytes[8..16].copy_from_slice(b"RUSTMOTE");
    guid_from_bytes(bytes)
}

/// SudoVDA backend talking to the optional `root\sudomaker\sudovda` UMDF device.
pub struct SudoVdaBackend {
    data_dir: PathBuf,
    registry_lock: Mutex<()>,
}

impl SudoVdaBackend {
    #[must_use]
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            registry_lock: Mutex::new(()),
        }
    }

    #[must_use]
    pub fn registry_path(&self) -> PathBuf {
        self.data_dir.join(ACTIVE_DISPLAYS_FILE)
    }

    fn remember(&self, guid: [u8; 16]) {
        let _guard = self.registry_lock.lock().unwrap_or_else(|e| e.into_inner());
        let path = self.registry_path();
        let mut guids = read_registry(&path);
        if !guids.contains(&guid) {
            guids.push(guid);
            let _ = write_registry(&path, &guids);
        }
    }

    fn forget(&self, guid: [u8; 16]) {
        let _guard = self.registry_lock.lock().unwrap_or_else(|e| e.into_inner());
        let path = self.registry_path();
        let mut guids = read_registry(&path);
        guids.retain(|g| *g != guid);
        let _ = write_registry(&path, &guids);
    }

    fn attach_with_guid(
        &self,
        spec: &VirtualDisplaySpec,
        guid: GUID,
    ) -> Result<VirtualMonitorHandle, CoreError> {
        let device = SudoVdaDevice::open()?;
        let version = device.protocol_version()?;
        if !version.is_compatible() {
            return Err(CoreError::Backend(format!(
                "unsupported SudoVDA protocol {} (need 0.{PROTOCOL_MINOR_MIN}+)",
                version.display()
            )));
        }
        let watchdog = device.watchdog()?;
        validate_watchdog(watchdog.timeout_secs).map_err(CoreError::Backend)?;
        if let Some(luid) = crate::gpu::preferred_render_gpu_luid() {
            let mut args = [0u8; 8];
            args.copy_from_slice(&luid.to_le_bytes());
            if let Err(err) = device.ioctl(IOCTL_SET_RENDER_ADAPTER, Some(&args), 0) {
                tracing::warn!(luid = format!("{luid:#x}"), error = %err, "SudoVDA set render adapter failed");
            }
        }
        let params = VirtualDisplayAddParams::new(spec, guid);
        let out = device.ioctl(IOCTL_ADD_VIRTUAL_DISPLAY, Some(&params.to_bytes()), 12)?;
        let add_out = VirtualDisplayAddOut::from_bytes(&out)?;
        let monitor_guid = guid_to_bytes(guid);
        let handle = VirtualMonitorHandle {
            monitor_guid,
            adapter_luid: pack_luid(add_out.adapter_luid),
            target_id: add_out.target_id,
            spec: *spec,
        };
        self.remember(handle.monitor_guid);
        Ok(handle)
    }
}

impl std::fmt::Debug for SudoVdaBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SudoVdaBackend")
            .field("data_dir", &self.data_dir)
            .finish()
    }
}

impl VirtualDisplayBackend for SudoVdaBackend {
    fn is_installed(&self) -> DriverStatus {
        match SudoVdaDevice::open() {
            Ok(device) => match device.protocol_version() {
                Ok(version) if version.is_compatible() => match device.watchdog() {
                    Ok(watchdog) => match validate_watchdog(watchdog.timeout_secs) {
                        Ok(()) => DriverStatus::Ready {
                            version: version.display(),
                            watchdog_timeout_secs: watchdog.timeout_secs,
                        },
                        Err(msg) => DriverStatus::Unavailable(msg),
                    },
                    Err(err) => DriverStatus::Unavailable(err.to_string()),
                },
                Ok(version) => DriverStatus::Unavailable(format!(
                    "unsupported SudoVDA protocol {}",
                    version.display()
                )),
                Err(err) => DriverStatus::Unavailable(err.to_string()),
            },
            Err(err) => {
                if driver_files_present() {
                    DriverStatus::Unavailable(format!(
                        "SudoVDA installed but device interface unavailable: {err}"
                    ))
                } else {
                    DriverStatus::NotInstalled
                }
            }
        }
    }

    fn attach_display(&self, spec: VirtualDisplaySpec) -> Result<VirtualMonitorHandle, CoreError> {
        let spec = spec.clamped();
        let guid = monitor_guid_for_key(spec.display_key);
        self.attach_with_guid(&spec, guid)
    }

    fn update_mode(
        &self,
        handle: &VirtualMonitorHandle,
        spec: VirtualDisplaySpec,
    ) -> Result<ModeUpdateResult, CoreError> {
        let spec = spec.clamped();
        let guid = guid_from_bytes(handle.monitor_guid);
        let device = SudoVdaDevice::open()?;
        let remove = VirtualDisplayRemoveParams { monitor_guid: guid };
        match device.ioctl(IOCTL_REMOVE_VIRTUAL_DISPLAY, Some(&remove.to_bytes()), 0) {
            Ok(_) => {}
            Err(err) if is_not_found(&err) => {}
            Err(err) => {
                // The previous mode is still active; report failure without losing the handle.
                return Ok(ModeUpdateResult::RolledBack {
                    handle: handle.clone(),
                    error: err.to_string(),
                });
            }
        }
        match self.attach_with_guid(&spec, guid) {
            Ok(new_handle) => Ok(ModeUpdateResult::Applied(new_handle)),
            Err(err) => {
                // Restore the previous mode and report the re-attached handle
                // (SudoVDA may hand out a new target_id on rollback).
                match self.attach_with_guid(&handle.spec, guid) {
                    Ok(restored) => Ok(ModeUpdateResult::RolledBack {
                        handle: restored,
                        error: err.to_string(),
                    }),
                    Err(rollback_err) => Err(CoreError::Backend(format!(
                        "update failed: {err}; rollback failed: {rollback_err}"
                    ))),
                }
            }
        }
    }

    fn ping(&self, _handle: &VirtualMonitorHandle) -> Result<(), CoreError> {
        let device = SudoVdaDevice::open()?;
        device.ioctl(IOCTL_DRIVER_PING, None, 0).map(|_| ())
    }

    fn detach_display(&self, handle: &VirtualMonitorHandle) -> Result<(), CoreError> {
        let device = SudoVdaDevice::open()?;
        let remove = VirtualDisplayRemoveParams {
            monitor_guid: guid_from_bytes(handle.monitor_guid),
        };
        match device.ioctl(IOCTL_REMOVE_VIRTUAL_DISPLAY, Some(&remove.to_bytes()), 0) {
            Ok(_) => {
                self.forget(handle.monitor_guid);
                Ok(())
            }
            Err(err) if is_not_found(&err) => {
                self.forget(handle.monitor_guid);
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    fn sweep_stale(&self) -> Result<usize, CoreError> {
        let _guard = self.registry_lock.lock().unwrap_or_else(|e| e.into_inner());
        let path = self.registry_path();
        let guids = read_registry(&path);
        if guids.is_empty() {
            return Ok(0);
        }
        let device = match SudoVdaDevice::open() {
            Ok(device) => device,
            Err(err) => {
                if driver_files_present() {
                    // Preserve the journal so the next sweep can retry.
                    return Err(err);
                }
                // Driver not installed: no monitor can be alive, drop the journal.
                let _ = fs::remove_file(&path);
                return Ok(0);
            }
        };
        let (removed, _retained) = sweep_registry_guids(&path, &guids, |guid| {
            let remove = VirtualDisplayRemoveParams {
                monitor_guid: guid_from_bytes(guid),
            };
            device
                .ioctl(IOCTL_REMOVE_VIRTUAL_DISPLAY, Some(&remove.to_bytes()), 0)
                .map(|_| ())
        });
        Ok(removed)
    }
}

fn sweep_registry_guids(
    path: &Path,
    guids: &[[u8; 16]],
    mut remove: impl FnMut([u8; 16]) -> Result<(), CoreError>,
) -> (usize, Vec<[u8; 16]>) {
    let mut removed = 0usize;
    let mut retained = Vec::new();
    for guid in guids {
        match remove(*guid) {
            Ok(()) => removed += 1,
            Err(err) if is_not_found(&err) => {}
            Err(err) => {
                tracing::warn!(error = %err, "SudoVDA stale display sweep failed");
                retained.push(*guid);
            }
        }
    }
    let _ = write_registry(path, &retained);
    (removed, retained)
}

/// Windows maps SudoVDA's `STATUS_NOT_FOUND` (`0xC0000225`) to
/// `ERROR_NOT_FOUND` (1168, HRESULT `0x80070490`).
#[must_use]
pub const fn hresult_is_not_found(hresult: u32) -> bool {
    matches!(hresult, 0x8007_0490 | 0x8007_0002 | 0xC000_0225)
}

fn is_not_found(err: &CoreError) -> bool {
    let text = err.to_string().to_ascii_lowercase();
    text.contains("0x80070490")
        || text.contains("0x80070002")
        || text.contains("0xc0000225")
        || text.contains("c0000225")
        || text.contains("not found")
}

fn driver_files_present() -> bool {
    let root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let repo = root.join("System32").join("DriverStore").join("FileRepository");
    let Ok(entries) = fs::read_dir(repo) else {
        return false;
    };
    entries.flatten().any(|entry| {
        entry
            .file_name()
            .to_string_lossy()
            .to_ascii_lowercase()
            .starts_with("sudovda.inf")
    })
}

fn read_registry(path: &Path) -> Vec<[u8; 16]> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    parse_registry(&text)
}

fn parse_registry(text: &str) -> Vec<[u8; 16]> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.len() != 32 {
                return None;
            }
            let mut out = [0u8; 16];
            for (i, byte) in out.iter_mut().enumerate() {
                *byte = u8::from_str_radix(&line[i * 2..i * 2 + 2], 16).ok()?;
            }
            Some(out)
        })
        .collect()
}

fn format_registry(guids: &[[u8; 16]]) -> String {
    let mut out = String::new();
    for guid in guids {
        for byte in guid {
            out.push_str(&format!("{byte:02x}"));
        }
        out.push('\n');
    }
    out
}

fn write_registry(path: &Path, guids: &[[u8; 16]]) -> Result<(), CoreError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| CoreError::Backend(e.to_string()))?;
    }
    if guids.is_empty() {
        let _ = fs::remove_file(path);
        return Ok(());
    }
    fs::write(path, format_registry(guids)).map_err(|e| CoreError::Backend(e.to_string()))
}

struct SudoVdaDevice {
    handle: HANDLE,
}

impl SudoVdaDevice {
    fn open() -> Result<Self, CoreError> {
        let path = device_interface_path()?;
        let handle = unsafe {
            CreateFileW(
                PCWSTR(path.as_ptr()),
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
        }
        .map_err(|e| CoreError::Backend(format!("open SudoVDA device interface: {e}")))?;
        Ok(Self { handle })
    }

    fn ioctl(
        &self,
        code: u32,
        input: Option<&[u8]>,
        out_len: usize,
    ) -> Result<Vec<u8>, CoreError> {
        let mut output = vec![0u8; out_len];
        let mut returned = 0u32;
        unsafe {
            DeviceIoControl(
                self.handle,
                code,
                input.map(|bytes| bytes.as_ptr().cast()),
                input.map_or(0, |bytes| bytes.len() as u32),
                (!output.is_empty()).then_some(output.as_mut_ptr().cast()),
                output.len() as u32,
                Some(&mut returned),
                None,
            )
        }
        .map_err(|e| {
            let hr = e.code().0 as u32;
            CoreError::Backend(format!("SudoVDA ioctl {code:#010x}: 0x{hr:08X} {e}"))
        })?;
        output.truncate(returned as usize);
        Ok(output)
    }

    fn protocol_version(&self) -> Result<VdaProtocolVersion, CoreError> {
        let out = self.ioctl(IOCTL_GET_PROTOCOL_VERSION, None, 4)?;
        if out.len() < 4 {
            return Err(CoreError::Backend(
                "SudoVDA protocol version output too small".into(),
            ));
        }
        Ok(VdaProtocolVersion {
            major: out[0],
            minor: out[1],
            incremental: out[2],
            test_build: out[3],
        })
    }

    fn watchdog(&self) -> Result<WatchdogState, CoreError> {
        let out = self.ioctl(IOCTL_GET_WATCHDOG, None, 8)?;
        WatchdogState::from_bytes(&out)
    }
}

impl Drop for SudoVdaDevice {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

fn device_interface_path() -> Result<Vec<u16>, CoreError> {
    let mut len = 0u32;
    let status = unsafe {
        CM_Get_Device_Interface_List_SizeW(
            &mut len,
            &SUDOVDA_INTERFACE_GUID,
            PCWSTR::null(),
            CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
        )
    };
    if status != CR_SUCCESS || len == 0 {
        return Err(CoreError::Backend(
            "SudoVDA device interface not present".into(),
        ));
    }
    let mut buffer = vec![0u16; len as usize];
    let status = unsafe {
        CM_Get_Device_Interface_ListW(
            &SUDOVDA_INTERFACE_GUID,
            PCWSTR::null(),
            &mut buffer,
            CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
        )
    };
    if status != CR_SUCCESS {
        return Err(CoreError::Backend(
            "SudoVDA device interface enumeration failed".into(),
        ));
    }
    let end = buffer
        .iter()
        .position(|&unit| unit == 0)
        .ok_or_else(|| {
            CoreError::Backend("SudoVDA device interface path not NUL-terminated".into())
        })?;
    if end == 0 {
        return Err(CoreError::Backend(
            "SudoVDA device interface path empty".into(),
        ));
    }
    buffer.truncate(end + 1);
    Ok(buffer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ioctl_codes_match_upstream_header() {
        assert_eq!(IOCTL_ADD_VIRTUAL_DISPLAY, 0x0022_2000);
        assert_eq!(IOCTL_REMOVE_VIRTUAL_DISPLAY, 0x0022_2004);
        assert_eq!(IOCTL_SET_RENDER_ADAPTER, 0x0022_2008);
        assert_eq!(IOCTL_GET_WATCHDOG, 0x0022_200C);
        assert_eq!(IOCTL_DRIVER_PING, 0x0022_2220);
        assert_eq!(IOCTL_GET_PROTOCOL_VERSION, 0x0022_23FC);
    }

    #[test]
    fn ioctl_framing_structs_match_header_sizes() {
        assert_eq!(std::mem::size_of::<VirtualDisplayAddParams>(), 56);
        assert_eq!(std::mem::size_of::<VirtualDisplayAddOut>(), 12);
        assert_eq!(std::mem::size_of::<VirtualDisplayRemoveParams>(), 16);
        assert_eq!(std::mem::size_of::<WatchdogState>(), 8);
        assert_eq!(std::mem::size_of::<VdaProtocolVersion>(), 4);
        // Offsets from VIRTUAL_DISPLAY_ADD_PARAMS.
        assert_eq!(std::mem::offset_of!(VirtualDisplayAddParams, width), 0);
        assert_eq!(std::mem::offset_of!(VirtualDisplayAddParams, height), 4);
        assert_eq!(std::mem::offset_of!(VirtualDisplayAddParams, refresh_rate), 8);
        assert_eq!(std::mem::offset_of!(VirtualDisplayAddParams, monitor_guid), 12);
        assert_eq!(std::mem::offset_of!(VirtualDisplayAddParams, device_name), 28);
        assert_eq!(std::mem::offset_of!(VirtualDisplayAddParams, serial_number), 42);
    }

    #[test]
    fn add_params_encode_20_9_mobile_request() {
        let mut spec = VirtualDisplaySpec::new(2400, 1080, 60_000, 2.0).clamped();
        spec.display_key = 0x1122_3344_5566_7788;
        let guid = monitor_guid_for_key(spec.display_key);
        let params = VirtualDisplayAddParams::new(&spec, guid);
        let bytes = params.to_bytes();

        assert_eq!(&bytes[0..4], &2400u32.to_le_bytes());
        assert_eq!(&bytes[4..8], &1080u32.to_le_bytes());
        assert_eq!(&bytes[8..12], &60_000u32.to_le_bytes());
        assert_eq!(&bytes[12..28], &guid_to_bytes(guid));
        assert_eq!(&bytes[28..36], b"Rustmote");
        assert_eq!(bytes[36], 0, "device name must stay NUL terminated");
        assert_eq!(&bytes[42..52], b"RM55667788");
        assert_eq!(bytes[55], 0, "serial must stay NUL terminated");

        // Same key is stable; different keys are distinct.
        assert_eq!(guid_to_bytes(monitor_guid_for_key(7)), guid_to_bytes(monitor_guid_for_key(7)));
        assert_ne!(guid_to_bytes(monitor_guid_for_key(7)), guid_to_bytes(monitor_guid_for_key(8)));
        assert_eq!(guid_from_bytes(guid_to_bytes(guid)), guid);
    }

    #[test]
    fn add_out_and_watchdog_frames_decode_little_endian_layout() {
        let mut bytes = [0u8; 12];
        bytes[0..4].copy_from_slice(&0xABCD_1234u32.to_le_bytes());
        bytes[4..8].copy_from_slice(&(-2i32).to_le_bytes());
        bytes[8..12].copy_from_slice(&99u32.to_le_bytes());
        let out = VirtualDisplayAddOut::from_bytes(&bytes).unwrap();
        assert_eq!(pack_luid(out.adapter_luid), 0xFFFF_FFFE_ABCD_1234);
        assert_eq!(unpack_luid(0xFFFF_FFFE_ABCD_1234), out.adapter_luid);
        assert_eq!(out.target_id, 99);
        assert!(VirtualDisplayAddOut::from_bytes(&bytes[..8]).is_err());

        let mut wd = [0u8; 8];
        wd[0..4].copy_from_slice(&3u32.to_le_bytes());
        wd[4..8].copy_from_slice(&2u32.to_le_bytes());
        let state = WatchdogState::from_bytes(&wd).unwrap();
        assert_eq!(state.timeout_secs, 3);
        assert_eq!(state.countdown_secs, 2);
        assert!(validate_watchdog(3).is_ok());
        assert!(validate_watchdog(1).is_ok());
        assert!(validate_watchdog(5).is_ok());
        assert!(validate_watchdog(0).is_err(), "disabled watchdog must be rejected");
        assert!(validate_watchdog(6).is_err(), "too-long watchdog must be rejected");

        let version = VdaProtocolVersion {
            major: 0,
            minor: 2,
            incremental: 1,
            test_build: 1,
        };
        assert!(version.is_compatible());
        assert_eq!(version.display(), "0.2.1-test");
        assert!(!VdaProtocolVersion { major: 0, minor: 1, incremental: 9, test_build: 0 }.is_compatible());
    }

    #[test]
    fn active_display_registry_roundtrips_hex_lines() {
        let a = [0xAB; 16];
        let b = guid_to_bytes(monitor_guid_for_key(42));
        let text = format_registry(&[a, b]);
        let parsed = parse_registry(&text);
        assert_eq!(parsed, vec![a, b]);
        // Malformed lines are ignored, not fatal at startup.
        assert_eq!(parse_registry("zz\nshort\n"), Vec::<[u8; 16]>::new());
    }

    #[test]
    fn not_found_detection_matches_hrresult_independent_of_windows_locale() {
        assert!(hresult_is_not_found(0x8007_0490));
        assert!(hresult_is_not_found(0x8007_0002));
        assert!(hresult_is_not_found(0xC000_0225));
        assert!(!hresult_is_not_found(0x8007_0005)); // access denied
        // Localized message (e.g. Vietnamese "Không tìm thấy") still matches
        // through the preserved HRESULT code from DeviceIoControl.
        let localized = CoreError::Backend(
            "SudoVDA ioctl 0x00222004: 0x80070490 Không tìm thấy tệp.".into(),
        );
        assert!(is_not_found(&localized));
        assert!(!is_not_found(&CoreError::Backend(
            "SudoVDA ioctl 0x00222004: 0x80070005 Access denied.".into()
        )));
    }

    #[test]
    fn sweep_preserves_journal_entries_whose_removal_failed_transiently() {
        let dir = std::env::temp_dir().join(format!("rustmote-vdd-sweep-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join(ACTIVE_DISPLAYS_FILE);
        let a = [0x11; 16];
        let b = [0x22; 16];
        let c = [0x33; 16];
        let guids = [a, b, c];
        let (removed, retained) = sweep_registry_guids(&path, &guids, |guid| {
            if guid == a {
                Ok(())
            } else if guid == b {
                Err(CoreError::Backend(
                    "SudoVDA ioctl 0x00222004: 0x80070490 not found".into(),
                ))
            } else {
                Err(CoreError::Backend(
                    "SudoVDA ioctl 0x00222004: 0x8007000E out of memory".into(),
                ))
            }
        });
        assert_eq!(removed, 1);
        assert_eq!(retained, vec![c]);
        assert_eq!(read_registry(&path), vec![c], "failed GUID preserved on disk");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sweep_stale_acquires_registry_lock_before_touching_journal() {
        let dir = std::env::temp_dir().join(format!("rustmote-vdd-lock-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let backend = std::sync::Arc::new(SudoVdaBackend::new(dir.clone()));
        let guard = backend.registry_lock.lock().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = backend.clone();
        let handle = std::thread::spawn(move || {
            let result = worker.sweep_stale();
            let _ = tx.send(result);
        });
        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(80)).is_err(),
            "sweep_stale must wait for the registry lock"
        );
        drop(guard);
        let result = rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("sweep completes once lock is released");
        assert!(result.is_ok());
        handle.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }
}
