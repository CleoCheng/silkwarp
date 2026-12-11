//! On-demand Virtual Display controller (`SudoMaker Virtual Display Adapter` / SudoVDA IddCx).
//!
//! When a remote Windows host is headless, lid-closed, or left with 0 attached displays after a
//! third-party virtual display (such as UU Remote Super Screen) disconnects, Windows DWM stops
//! compositing and both DXGI and GDI BitBlt return solid black.
//!
//! `VirtualDisplayGuard` detects an installed SudoVDA IddCx driver (no admin privileges needed),
//! binds it to the host's hardware GPU adapter LUID, plugs in a session-scoped virtual display,
//! keeps SudoVDA's kernel watchdog alive with an 800ms ping ONLY during the active remote session,
//! and cleanly removes the virtual display on session end / drop (leaving zero ghost monitors).

#[cfg(windows)]
mod win_vda {
    use anyhow::{anyhow, Result};
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread::{self, JoinHandle};
    use std::time::Duration;
    use windows::{
        core::{GUID, PCWSTR},
        Win32::{
            Devices::DeviceAndDriverInstallation::{
                SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW,
                SetupDiGetDeviceInterfaceDetailW, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT,
                SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W,
            },
            Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, LUID},
            Storage::FileSystem::{
                CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE,
                OPEN_EXISTING,
            },
            System::IO::DeviceIoControl,
        },
    };

    // SudoVDA device interface GUID: {e5bcc234-1e0c-418a-a0d4-ef8b7501414d}
    const SUVDA_INTERFACE_GUID: GUID = GUID::from_u128(0xe5bc_c234_1e0c_418a_a0d4_ef8b_7501_414d);

    // Deterministic SilkWarp v5 virtual monitor GUID: {5114a505-5a1e-4b72-9c83-53696c6b5761}
    const SILKWARP_VIRTUAL_MONITOR_GUID: GUID =
        GUID::from_u128(0x5114_a505_5a1e_4b72_9c83_5369_6c6b_5761);

    // CTL_CODE(FILE_DEVICE_UNKNOWN = 0x22, fn, METHOD_BUFFERED = 0, FILE_ANY_ACCESS = 0)
    const IOCTL_ADD_VIRTUAL_DISPLAY: u32 = (0x22 << 16) | (0x800 << 2);
    const IOCTL_REMOVE_VIRTUAL_DISPLAY: u32 = (0x22 << 16) | (0x801 << 2);
    const IOCTL_SET_RENDER_ADAPTER: u32 = (0x22 << 16) | (0x802 << 2);
    const IOCTL_GET_WATCHDOG: u32 = (0x22 << 16) | (0x803 << 2);
    const IOCTL_DRIVER_PING: u32 = (0x22 << 16) | (0x888 << 2);
    const IOCTL_GET_PROTOCOL_VERSION: u32 = (0x22 << 16) | (0x8FF << 2);

    #[repr(C)]
    #[derive(Debug, Clone, Copy, Default)]
    pub struct SudoVdaProtocolVersion {
        pub major: u8,
        pub minor: u8,
        pub incremental: u8,
        pub test_build: u8,
    }

    #[repr(C)]
    #[derive(Debug, Clone, Copy, Default)]
    pub struct SudoVdaWatchdogInfo {
        pub timeout_secs: u32,
        pub countdown_secs: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct VirtualDisplayAddParams {
        width: u32,
        height: u32,
        refresh_rate_mhz: u32,
        monitor_guid: GUID,
        device_name: [u8; 14],
        serial_number: [u8; 14],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct VirtualDisplayRemoveParams {
        monitor_guid: GUID,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct VirtualDisplayAddOut {
        adapter_luid: LUID,
        target_id: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct VirtualDisplaySetRenderAdapterParams {
        adapter_luid: LUID,
    }

    #[derive(Debug, Clone, Copy)]
    pub struct SudoVdaProbeInfo {
        pub version: SudoVdaProtocolVersion,
        pub watchdog: SudoVdaWatchdogInfo,
    }

    fn open_sudovda_handle() -> Result<HANDLE> {
        unsafe {
            let dev_info = SetupDiGetClassDevsW(
                Some(&SUVDA_INTERFACE_GUID),
                None,
                None,
                DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
            )?;
            if dev_info.is_invalid() {
                return Err(anyhow!("SetupDiGetClassDevsW returned invalid handle"));
            }

            let mut opened: Option<HANDLE> = None;
            let mut idx = 0u32;
            loop {
                let mut if_data = SP_DEVICE_INTERFACE_DATA {
                    cbSize: std::mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
                    ..Default::default()
                };
                if SetupDiEnumDeviceInterfaces(
                    dev_info,
                    None,
                    &SUVDA_INTERFACE_GUID,
                    idx,
                    &mut if_data,
                )
                .is_err()
                {
                    break;
                }
                idx += 1;

                let mut required_bytes = 0u32;
                let _ = SetupDiGetDeviceInterfaceDetailW(
                    dev_info,
                    &if_data,
                    None,
                    0,
                    Some(&mut required_bytes),
                    None,
                );
                if required_bytes < 8 {
                    continue;
                }

                let mut buf = vec![0u8; required_bytes as usize];
                let detail_ptr = buf.as_mut_ptr().cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
                (*detail_ptr).cbSize = std::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;

                if SetupDiGetDeviceInterfaceDetailW(
                    dev_info,
                    &if_data,
                    Some(detail_ptr),
                    required_bytes,
                    Some(&mut required_bytes),
                    None,
                )
                .is_ok()
                {
                    let path_ptr = std::ptr::addr_of!((*detail_ptr).DevicePath).cast::<u16>();
                    if let Ok(h) = CreateFileW(
                        PCWSTR(path_ptr),
                        GENERIC_READ.0 | GENERIC_WRITE.0,
                        FILE_SHARE_READ | FILE_SHARE_WRITE,
                        None,
                        OPEN_EXISTING,
                        FILE_ATTRIBUTE_NORMAL,
                        None,
                    ) {
                        if !h.is_invalid() && h != INVALID_HANDLE_VALUE {
                            opened = Some(h);
                            break;
                        }
                    }
                }
            }

            let _ = SetupDiDestroyDeviceInfoList(dev_info);
            opened.ok_or_else(|| anyhow!("SudoMaker Virtual Display Adapter (SudoVDA) not found"))
        }
    }

    unsafe fn ioctl_ping(handle: HANDLE) -> bool {
        let mut br = 0u32;
        DeviceIoControl(
            handle,
            IOCTL_DRIVER_PING,
            None,
            0,
            None,
            0,
            Some(&mut br),
            None,
        )
        .is_ok()
    }

    unsafe fn query_protocol_and_watchdog(handle: HANDLE) -> Result<SudoVdaProbeInfo> {
        let mut ver = SudoVdaProtocolVersion::default();
        let mut br = 0u32;
        DeviceIoControl(
            handle,
            IOCTL_GET_PROTOCOL_VERSION,
            None,
            0,
            Some((&mut ver as *mut SudoVdaProtocolVersion).cast::<c_void>()),
            std::mem::size_of::<SudoVdaProtocolVersion>() as u32,
            Some(&mut br),
            None,
        )?;
        if ver.major != 0 || ver.minor < 2 {
            return Err(anyhow!(
                "Incompatible SudoVDA protocol version {}.{}.{}",
                ver.major,
                ver.minor,
                ver.incremental
            ));
        }

        let mut wd = SudoVdaWatchdogInfo::default();
        let _ = DeviceIoControl(
            handle,
            IOCTL_GET_WATCHDOG,
            None,
            0,
            Some((&mut wd as *mut SudoVdaWatchdogInfo).cast::<c_void>()),
            std::mem::size_of::<SudoVdaWatchdogInfo>() as u32,
            Some(&mut br),
            None,
        );
        Ok(SudoVdaProbeInfo {
            version: ver,
            watchdog: wd,
        })
    }

    /// Non-disruptively checks whether SudoVDA is installed & responsive on this host.
    pub fn probe_sudovda() -> Option<SudoVdaProbeInfo> {
        let handle = open_sudovda_handle().ok()?;
        let res = unsafe { query_protocol_and_watchdog(handle) }.ok();
        unsafe {
            let _ = CloseHandle(handle);
        }
        res
    }

    /// Session-scoped RAII virtual display plugged into Windows via SudoVDA.
    /// Automatically removed and closed on Drop!
    pub struct VirtualDisplayGuard {
        raw_handle: isize,
        monitor_guid: GUID,
        stop_ping: Arc<AtomicBool>,
        ping_thread: Option<JoinHandle<()>>,
        pub width: u32,
        pub height: u32,
        pub fps: u16,
    }

    impl VirtualDisplayGuard {
        /// Plugs in a hardware-accelerated virtual display for a headless / 0-monitor host session.
        pub fn activate(
            width: u32,
            height: u32,
            fps: u16,
            render_adapter_luid: Option<LUID>,
        ) -> Result<Self> {
            let w = width.clamp(1280, 3840) & !1;
            let h = height.clamp(720, 2160) & !1;
            let f = fps.clamp(30, 120);

            let handle = open_sudovda_handle()?;
            let info = match unsafe { query_protocol_and_watchdog(handle) } {
                Ok(i) => i,
                Err(e) => {
                    unsafe {
                        let _ = CloseHandle(handle);
                    }
                    return Err(e);
                }
            };

            if let Some(luid) = render_adapter_luid {
                let params = VirtualDisplaySetRenderAdapterParams { adapter_luid: luid };
                let mut br = 0u32;
                let ok = unsafe {
                    DeviceIoControl(
                        handle,
                        IOCTL_SET_RENDER_ADAPTER,
                        Some((&params as *const VirtualDisplaySetRenderAdapterParams).cast::<c_void>()),
                        std::mem::size_of::<VirtualDisplaySetRenderAdapterParams>() as u32,
                        None,
                        0,
                        Some(&mut br),
                        None,
                    )
                    .is_ok()
                };
                tracing::debug!(
                    luid_low = luid.LowPart,
                    luid_high = luid.HighPart,
                    ok,
                    "Configured SudoVDA render GPU adapter"
                );
            }

            // Prime watchdog ping immediately before adding virtual display!
            unsafe {
                let _ = ioctl_ping(handle);
            }

            let mut dev_name = [0u8; 14];
            let name_src = b"SilkWarpV5";
            dev_name[..name_src.len()].copy_from_slice(name_src);
            let mut serial = [0u8; 14];
            let serial_src = b"SW5VD0001";
            serial[..serial_src.len()].copy_from_slice(serial_src);

            let add_params = VirtualDisplayAddParams {
                width: w,
                height: h,
                refresh_rate_mhz: u32::from(f) * 1000,
                monitor_guid: SILKWARP_VIRTUAL_MONITOR_GUID,
                device_name: dev_name,
                serial_number: serial,
            };
            let mut add_out = VirtualDisplayAddOut::default();
            let mut br = 0u32;
            let mut add_res = unsafe {
                DeviceIoControl(
                    handle,
                    IOCTL_ADD_VIRTUAL_DISPLAY,
                    Some((&add_params as *const VirtualDisplayAddParams).cast::<c_void>()),
                    std::mem::size_of::<VirtualDisplayAddParams>() as u32,
                    Some((&mut add_out as *mut VirtualDisplayAddOut).cast::<c_void>()),
                    std::mem::size_of::<VirtualDisplayAddOut>() as u32,
                    Some(&mut br),
                    None,
                )
            };
            if add_res.is_err() {
                // Clean up any stale SilkWarp virtual monitor left by a sudden process termination within the 3s watchdog window and retry once.
                let rem = VirtualDisplayRemoveParams {
                    monitor_guid: SILKWARP_VIRTUAL_MONITOR_GUID,
                };
                unsafe {
                    let _ = DeviceIoControl(
                        handle,
                        IOCTL_REMOVE_VIRTUAL_DISPLAY,
                        Some((&rem as *const VirtualDisplayRemoveParams).cast::<c_void>()),
                        std::mem::size_of::<VirtualDisplayRemoveParams>() as u32,
                        None,
                        0,
                        Some(&mut br),
                        None,
                    );
                    let _ = ioctl_ping(handle);
                }
                thread::sleep(Duration::from_millis(80));
                add_out = VirtualDisplayAddOut::default();
                add_res = unsafe {
                    DeviceIoControl(
                        handle,
                        IOCTL_ADD_VIRTUAL_DISPLAY,
                        Some((&add_params as *const VirtualDisplayAddParams).cast::<c_void>()),
                        std::mem::size_of::<VirtualDisplayAddParams>() as u32,
                        Some((&mut add_out as *mut VirtualDisplayAddOut).cast::<c_void>()),
                        std::mem::size_of::<VirtualDisplayAddOut>() as u32,
                        Some(&mut br),
                        None,
                    )
                };
            }
            if let Err(err) = add_res {
                unsafe {
                    let _ = CloseHandle(handle);
                }
                return Err(anyhow!("SudoVDA IOCTL_ADD_VIRTUAL_DISPLAY failed: {err}"));
            }

            // Keep SudoVDA watchdog alive strictly during the active remote session
            let ping_interval_ms = if info.watchdog.timeout_secs >= 2 {
                (u64::from(info.watchdog.timeout_secs) * 1000 / 4).clamp(400, 1000)
            } else {
                700
            };
            let stop_ping = Arc::new(AtomicBool::new(false));
            let stop_clone = stop_ping.clone();
            let raw_handle = handle.0 as isize;
            let ping_thread = thread::spawn(move || {
                let h = HANDLE(raw_handle as *mut c_void);
                let step = Duration::from_millis(100);
                let mut elapsed_ms = 0u64;
                while !stop_clone.load(Ordering::Relaxed) {
                    thread::sleep(step);
                    elapsed_ms += 100;
                    if elapsed_ms >= ping_interval_ms {
                        elapsed_ms = 0;
                        if stop_clone.load(Ordering::Relaxed) {
                            break;
                        }
                        unsafe {
                            let _ = ioctl_ping(h);
                        }
                    }
                }
            });

            tracing::info!(
                width = w,
                height = h,
                fps = f,
                target_id = add_out.target_id,
                vda_ver = format!("{}.{}.{}", info.version.major, info.version.minor, info.version.incremental),
                watchdog_s = info.watchdog.timeout_secs,
                "Activated session-scoped SilkWarp v5 virtual display via SudoVDA (headless recovery)"
            );

            Ok(Self {
                raw_handle,
                monitor_guid: SILKWARP_VIRTUAL_MONITOR_GUID,
                stop_ping,
                ping_thread: Some(ping_thread),
                width: w,
                height: h,
                fps: f,
            })
        }
    }

    impl Drop for VirtualDisplayGuard {
        fn drop(&mut self) {
            self.stop_ping.store(true, Ordering::Relaxed);
            if let Some(t) = self.ping_thread.take() {
                let _ = t.join();
            }
            let h = HANDLE(self.raw_handle as *mut c_void);
            let rem = VirtualDisplayRemoveParams {
                monitor_guid: self.monitor_guid,
            };
            let mut br = 0u32;
            unsafe {
                let _ = DeviceIoControl(
                    h,
                    IOCTL_REMOVE_VIRTUAL_DISPLAY,
                    Some((&rem as *const VirtualDisplayRemoveParams).cast::<c_void>()),
                    std::mem::size_of::<VirtualDisplayRemoveParams>() as u32,
                    None,
                    0,
                    Some(&mut br),
                    None,
                );
                let _ = CloseHandle(h);
            }
            tracing::info!("Removed session-scoped SilkWarp v5 virtual display cleanly");
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn sudovda_ioctl_structs_match_exact_abi_sizes() {
            assert_eq!(IOCTL_ADD_VIRTUAL_DISPLAY, 0x0022_2000);
            assert_eq!(IOCTL_REMOVE_VIRTUAL_DISPLAY, 0x0022_2004);
            assert_eq!(IOCTL_SET_RENDER_ADAPTER, 0x0022_2008);
            assert_eq!(IOCTL_GET_WATCHDOG, 0x0022_200C);
            assert_eq!(IOCTL_DRIVER_PING, 0x0022_2220);
            assert_eq!(IOCTL_GET_PROTOCOL_VERSION, 0x0022_23FC);
            assert_eq!(std::mem::size_of::<VirtualDisplayAddParams>(), 56);
            assert_eq!(std::mem::size_of::<VirtualDisplayRemoveParams>(), 16);
            assert_eq!(std::mem::size_of::<VirtualDisplayAddOut>(), 12);
            assert_eq!(std::mem::size_of::<VirtualDisplaySetRenderAdapterParams>(), 8);
            assert_eq!(std::mem::size_of::<SudoVdaProtocolVersion>(), 4);
            assert_eq!(std::mem::size_of::<SudoVdaWatchdogInfo>(), 8);
        }

        #[test]
        fn sudovda_non_disruptive_probe_succeeds_or_skips_cleanly() {
            if let Some(info) = probe_sudovda() {
                assert_eq!(info.version.major, 0);
                assert!(info.version.minor >= 2);
                println!("SUDOVDA_LIVE_PROBE={info:?}");
            }
        }
    }
}

#[cfg(windows)]
pub use win_vda::{probe_sudovda, SudoVdaProbeInfo, VirtualDisplayGuard};

/// Cross-platform, side-effect-free SudoVDA virtual display driver status summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VirtualDisplayDriverStatus {
    pub installed: bool,
    pub version: Option<String>,
    pub watchdog_timeout_secs: Option<u32>,
}

/// Non-intrusive, zero-side-effect check for whether the SudoVDA IddCx virtual display driver
/// is installed and responsive on this host.
pub fn detect_virtual_display_driver() -> VirtualDisplayDriverStatus {
    #[cfg(windows)]
    {
        if let Some(info) = win_vda::probe_sudovda() {
            return VirtualDisplayDriverStatus {
                installed: true,
                version: Some(format!(
                    "{}.{}.{}",
                    info.version.major, info.version.minor, info.version.incremental
                )),
                watchdog_timeout_secs: Some(info.watchdog.timeout_secs),
            };
        }
    }
    VirtualDisplayDriverStatus {
        installed: false,
        version: None,
        watchdog_timeout_secs: None,
    }
}

/// Convenience helper returning `true` when SudoVDA is installed and responsive.
pub fn is_sudovda_installed() -> bool {
    detect_virtual_display_driver().installed
}

#[cfg(test)]
mod status_api_tests {
    use super::*;

    #[test]
    fn detect_virtual_display_driver_is_consistent_with_is_installed() {
        let status = detect_virtual_display_driver();
        assert_eq!(status.installed, is_sudovda_installed());
        if status.installed {
            assert!(status.version.as_deref().is_some_and(|v| !v.is_empty()));
            assert!(status.watchdog_timeout_secs.is_some());
        } else {
            assert!(status.version.is_none());
            assert!(status.watchdog_timeout_secs.is_none());
        }
    }
}
