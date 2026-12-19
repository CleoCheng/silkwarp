//! Windows native FFI bindings (SCM service queries, UAC `ShellExecuteExW`, COM STA guard,
//! RAII handles, named stop-event signaling, hidden `Command` spawning) plus cross-platform shells.

use crate::models::HostServiceStatus;
#[cfg(any(windows, test))]
use std::path::Path;
use std::process::Command;
#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub(crate) fn configure_hidden_cmd(cmd: &mut Command) {
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        let _ = cmd;
    }
}


pub(crate) fn is_legacy_apollo_running() -> bool {
    #[cfg(windows)]
    {
        let mut cmd = Command::new("tasklist");
        configure_hidden_cmd(&mut cmd);
        if let Ok(out) = cmd.args(["/NH"]).output() {
            let txt = String::from_utf8_lossy(&out.stdout).to_ascii_lowercase();
            return txt.contains("apollo.exe") || txt.contains("sunshine.exe");
        }
        false
    }
    #[cfg(not(windows))]
    {
        false
    }
}


#[cfg(any(windows, test))]
pub(crate) fn quote_win_arg(arg: &str) -> String {
    if arg.is_empty() {
        return "\"\"".to_string();
    }
    let needs_quotes = arg
        .chars()
        .any(|c| c == ' ' || c == '\t' || c == '"' || c == '\n' || c == '\r');
    if !needs_quotes {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..(backslashes * 2 + 1) {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            backslashes = 0;
            out.push(ch);
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

#[cfg(any(windows, test))]
pub(crate) fn join_win_args(args: &[String]) -> String {
    args.iter()
        .map(|a| quote_win_arg(a))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(any(windows, test))]
pub(crate) fn strip_win_verbatim_prefix(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(stripped) = raw.strip_prefix(r"\\?\") {
        stripped.to_string()
    } else {
        raw.into_owned()
    }
}


#[cfg(windows)]
mod imp {
    use crate::models::{HostServiceStatus, HOST_SERVICE_NAME};
    use crate::process::{
        default_service_config_path, extract_service_config_from_bin_path, service_state_name,
        user_host_stop_event_name,
    };
    use crate::win_native::{configure_hidden_cmd, join_win_args, strip_win_verbatim_prefix};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::os::windows::ffi::OsStrExt;

    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_ELEVATION_CLASS: u32 = 20;
    const SC_MANAGER_CONNECT: u32 = 0x0001;
    const SERVICE_QUERY_CONFIG: u32 = 0x0001;
    const SERVICE_QUERY_STATUS: u32 = 0x0004;
    const SERVICE_RUNNING: u32 = 4;
    const ERROR_ACCESS_DENIED: u32 = 5;
    const ERROR_SERVICE_DOES_NOT_EXIST: u32 = 1060;
    const ERROR_CANCELLED: u32 = 1223;
    const SEE_MASK_NOCLOSEPROCESS: u32 = 0x0000_0040;
    const SEE_MASK_NOASYNC: u32 = 0x0000_0100;
    const COINIT_APARTMENTTHREADED: u32 = 0x2;
    const COINIT_DISABLE_OLE1DDE: u32 = 0x4;
    const SW_HIDE: i32 = 0;
    const SW_SHOWNORMAL: i32 = 1;
    const WAIT_OBJECT_0: u32 = 0x0000_0000;
    const WAIT_TIMEOUT: u32 = 0x0000_0102;
    const EVENT_MODIFY_STATE: u32 = 0x0002;

    #[repr(C)]
    struct TokenElevation {
        token_is_elevated: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct ServiceStatus {
        dw_service_type: u32,
        dw_current_state: u32,
        dw_controls_accepted: u32,
        dw_win32_exit_code: u32,
        dw_service_specific_exit_code: u32,
        dw_check_point: u32,
        dw_wait_hint: u32,
    }

    #[repr(C)]
    struct QueryServiceConfigW {
        dw_service_type: u32,
        dw_start_type: u32,
        dw_error_control: u32,
        lp_binary_path_name: *const u16,
        lp_load_order_group: *const u16,
        dw_tag_id: u32,
        lp_dependencies: *const u16,
        lp_service_start_name: *const u16,
        lp_display_name: *const u16,
    }

    #[repr(C)]
    pub(crate) struct ShellExecuteInfoW {
        cb_size: u32,
        f_mask: u32,
        hwnd: isize,
        lp_verb: *const u16,
        lp_file: *const u16,
        lp_parameters: *const u16,
        lp_directory: *const u16,
        n_show: i32,
        h_inst_app: isize,
        lp_id_list: *mut core::ffi::c_void,
        lp_class: *const u16,
        hkey_class: isize,
        dw_hot_key: u32,
        h_icon_or_monitor: isize,
        h_process: isize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> isize;
        fn CloseHandle(h: isize) -> i32;
        fn GetLastError() -> u32;
        fn WaitForSingleObject(h_handle: isize, dw_milliseconds: u32) -> u32;
        fn GetExitCodeProcess(h_process: isize, lp_exit_code: *mut u32) -> i32;
        fn OpenEventW(dw_desired_access: u32, b_inherit_handle: i32, lp_name: *const u16) -> isize;
        fn SetEvent(h_event: isize) -> i32;
        #[cfg(test)]
        fn CreateEventW(
            lp_event_attributes: *const core::ffi::c_void,
            b_manual_reset: i32,
            b_initial_state: i32,
            lp_name: *const u16,
        ) -> isize;
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn OpenProcessToken(proc_h: isize, access: u32, token: *mut isize) -> i32;
        fn GetTokenInformation(
            token: isize,
            class: u32,
            info: *mut core::ffi::c_void,
            len: u32,
            ret_len: *mut u32,
        ) -> i32;
        fn OpenSCManagerW(
            lp_machine_name: *const u16,
            lp_database_name: *const u16,
            dw_desired_access: u32,
        ) -> isize;
        fn OpenServiceW(
            h_sc_manager: isize,
            lp_service_name: *const u16,
            dw_desired_access: u32,
        ) -> isize;
        fn QueryServiceStatus(h_service: isize, lp_service_status: *mut ServiceStatus) -> i32;
        fn QueryServiceConfigW(
            h_service: isize,
            lp_service_config: *mut u8,
            cb_buf_size: u32,
            pcb_bytes_needed: *mut u32,
        ) -> i32;
        fn CloseServiceHandle(h_sc_object: isize) -> i32;
    }

    #[link(name = "shell32")]
    extern "system" {
        fn ShellExecuteW(
            hwnd: isize,
            lp_operation: *const u16,
            lp_file: *const u16,
            lp_parameters: *const u16,
            lp_directory: *const u16,
            n_show_cmd: i32,
        ) -> isize;
        fn ShellExecuteExW(p_exec_info: *mut ShellExecuteInfoW) -> i32;
    }

    #[link(name = "ole32")]
    extern "system" {
        fn CoInitializeEx(pv_reserved: *mut core::ffi::c_void, dw_co_init: u32) -> i32;
        fn CoUninitialize();
    }

    /// RAII STA COM guard required by Microsoft docs when invoking `ShellExecute(Ex)W`
    /// from background (`spawn_blocking`) worker threads.
    struct ComStaGuard {
        should_uninit: bool,
    }

    impl ComStaGuard {
        fn enter() -> Self {
            let hr = unsafe {
                CoInitializeEx(
                    std::ptr::null_mut(),
                    COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE,
                )
            };
            // S_OK (0) or S_FALSE (1) require balanced CoUninitialize; RPC_E_CHANGED_MODE does not.
            Self {
                should_uninit: hr == 0 || hr == 1,
            }
        }
    }

    impl Drop for ComStaGuard {
        fn drop(&mut self) {
            if self.should_uninit {
                unsafe {
                    CoUninitialize();
                }
            }
        }
    }

    struct WinHandleGuard(isize);

    impl WinHandleGuard {
        fn new(h: isize) -> Option<Self> {
            if h == 0 || h == -1 {
                None
            } else {
                Some(Self(h))
            }
        }

        fn raw(&self) -> isize {
            self.0
        }
    }

    impl Drop for WinHandleGuard {
        fn drop(&mut self) {
            if self.0 != 0 && self.0 != -1 {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    struct ScHandleGuard(isize);

    impl ScHandleGuard {
        fn new(h: isize) -> Option<Self> {
            if h == 0 {
                None
            } else {
                Some(Self(h))
            }
        }

        fn raw(&self) -> isize {
            self.0
        }
    }

    impl Drop for ScHandleGuard {
        fn drop(&mut self) {
            if self.0 != 0 {
                unsafe {
                    let _ = CloseServiceHandle(self.0);
                }
            }
        }
    }

    fn to_wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn path_to_wide_null(p: &Path) -> Vec<u16> {
        p.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    unsafe fn wide_ptr_to_string(ptr: *const u16) -> String {
        if ptr.is_null() {
            return String::new();
        }
        let mut len = 0usize;
        while len < 32_768 && *ptr.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
    }

    pub(crate) fn is_process_elevated() -> bool {
        unsafe {
            let mut raw_token: isize = 0;
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token) == 0 {
                return false;
            }
            let Some(token) = WinHandleGuard::new(raw_token) else {
                return false;
            };
            let mut elev = TokenElevation {
                token_is_elevated: 0,
            };
            let mut ret_len: u32 = 0;
            let ok = GetTokenInformation(
                token.raw(),
                TOKEN_ELEVATION_CLASS,
                (&mut elev as *mut TokenElevation).cast(),
                std::mem::size_of::<TokenElevation>() as u32,
                &mut ret_len,
            );
            ok != 0 && elev.token_is_elevated != 0
        }
    }

    pub(crate) fn relaunch_self_elevated() -> Result<(), String> {
        let exe = std::env::current_exe().map_err(|e| format!("无法获取程序路径: {e}"))?;
        let verb = to_wide_null("runas");
        let file = path_to_wide_null(&exe);
        let res = unsafe {
            ShellExecuteW(
                0,
                verb.as_ptr(),
                file.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        if res > 32 {
            Ok(())
        } else {
            Err("管理员权限授权已取消或失败，请点击 Windows UAC 弹窗中的「是」".to_string())
        }
    }

    pub(crate) fn open_url_in_browser(url: &str) -> Result<(), String> {
        if !url.starts_with("https://") {
            return Err("仅允许打开受信任的 HTTPS 官方引导页面".to_string());
        }
        let _com = ComStaGuard::enter();
        let verb = to_wide_null("open");
        let target = to_wide_null(url);
        let res = unsafe {
            ShellExecuteW(
                0,
                verb.as_ptr(),
                target.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        if res > 32 {
            Ok(())
        } else {
            Err("无法自动拉起系统默认浏览器，请手动访问官方发布页".to_string())
        }
    }

    pub(crate) fn query_host_service_status() -> HostServiceStatus {
        let default_cfg = default_service_config_path()
            .to_string_lossy()
            .to_string();
        unsafe {
            let Some(scm) = ScHandleGuard::new(OpenSCManagerW(
                std::ptr::null(),
                std::ptr::null(),
                SC_MANAGER_CONNECT,
            )) else {
                return HostServiceStatus {
                    installed: false,
                    running: false,
                    state: "unknown".to_string(),
                    binary_path: String::new(),
                    config_path: default_cfg,
                };
            };

            let svc_name = to_wide_null(HOST_SERVICE_NAME);
            let mut has_config_access = true;
            let mut svc_opt = ScHandleGuard::new(OpenServiceW(
                scm.raw(),
                svc_name.as_ptr(),
                SERVICE_QUERY_STATUS | SERVICE_QUERY_CONFIG,
            ));
            if svc_opt.is_none() {
                let err = GetLastError();
                if err == ERROR_SERVICE_DOES_NOT_EXIST {
                    return HostServiceStatus {
                        installed: false,
                        running: false,
                        state: "not_installed".to_string(),
                        binary_path: String::new(),
                        config_path: default_cfg,
                    };
                }
                if err == ERROR_ACCESS_DENIED {
                    has_config_access = false;
                    svc_opt = ScHandleGuard::new(OpenServiceW(
                        scm.raw(),
                        svc_name.as_ptr(),
                        SERVICE_QUERY_STATUS,
                    ));
                }
            }

            let Some(svc) = svc_opt else {
                return HostServiceStatus {
                    installed: false,
                    running: false,
                    state: "unknown".to_string(),
                    binary_path: String::new(),
                    config_path: default_cfg,
                };
            };

            let mut status = ServiceStatus::default();
            let state = if QueryServiceStatus(svc.raw(), &mut status) != 0 {
                service_state_name(status.dw_current_state).to_string()
            } else {
                "unknown".to_string()
            };
            let running = status.dw_current_state == SERVICE_RUNNING;

            let mut binary_path = String::new();
            if has_config_access {
                let mut needed: u32 = 0;
                let _ = QueryServiceConfigW(svc.raw(), std::ptr::null_mut(), 0, &mut needed);
                if needed > 0 && needed <= 65_536 {
                    let words = (needed as usize).div_ceil(std::mem::size_of::<u64>()).max(16);
                    let mut aligned_buf = vec![0u64; words];
                    let buf_bytes = (aligned_buf.len() * std::mem::size_of::<u64>()) as u32;
                    let mut needed2: u32 = 0;
                    if QueryServiceConfigW(
                        svc.raw(),
                        aligned_buf.as_mut_ptr().cast::<u8>(),
                        buf_bytes,
                        &mut needed2,
                    ) != 0
                    {
                        let cfg_ptr = aligned_buf.as_ptr().cast::<QueryServiceConfigW>();
                        binary_path = wide_ptr_to_string((*cfg_ptr).lp_binary_path_name);
                    }
                }
            }

            let config_path = extract_service_config_from_bin_path(&binary_path)
                .unwrap_or(default_cfg);

            HostServiceStatus {
                installed: true,
                running,
                state,
                binary_path,
                config_path,
            }
        }
    }

    pub(crate) fn run_elevated_and_wait(
        exe: &Path,
        args: &[String],
        timeout_ms: u32,
    ) -> Result<u32, String> {
        let canonical = fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
        let clean_exe = strip_win_verbatim_prefix(&canonical);

        if is_process_elevated() {
            let mut cmd = Command::new(&clean_exe);
            configure_hidden_cmd(&mut cmd);
            cmd.args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let mut child = cmd.spawn().map_err(|e| format!("执行提权命令失败: {e}"))?;
            let deadline = std::time::Instant::now()
                + std::time::Duration::from_millis(u64::from(timeout_ms));
            loop {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        return Ok(status.code().unwrap_or(1) as u32);
                    }
                    Ok(None) => {
                        if std::time::Instant::now() >= deadline {
                            let _ = child.kill();
                            let _ = child.wait();
                            return Err("等待管理员操作完成超时，请稍后刷新状态核查结果".to_string());
                        }
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                    Err(e) => return Err(format!("等待子进程状态失败: {e}")),
                }
            }
        }

        let _com = ComStaGuard::enter();
        let verb = to_wide_null("runas");
        let file = to_wide_null(&clean_exe);
        let params_str = join_win_args(args);
        let params_wide = to_wide_null(&params_str);
        let mut sei = ShellExecuteInfoW {
            cb_size: std::mem::size_of::<ShellExecuteInfoW>() as u32,
            f_mask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
            hwnd: 0,
            lp_verb: verb.as_ptr(),
            lp_file: file.as_ptr(),
            lp_parameters: if args.is_empty() {
                std::ptr::null()
            } else {
                params_wide.as_ptr()
            },
            lp_directory: std::ptr::null(),
            n_show: SW_HIDE,
            h_inst_app: 0,
            lp_id_list: std::ptr::null_mut(),
            lp_class: std::ptr::null(),
            hkey_class: 0,
            dw_hot_key: 0,
            h_icon_or_monitor: 0,
            h_process: 0,
        };

        let ok = unsafe { ShellExecuteExW(&mut sei) };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            if err == ERROR_CANCELLED {
                return Err(
                    "管理员权限授权已取消，请点击 Windows UAC 弹窗中的「是」以完成操作"
                        .to_string(),
                );
            }
            return Err(format!("拉起管理员权限执行失败（Windows 错误码 {err}）"));
        }

        let Some(proc_guard) = WinHandleGuard::new(sei.h_process) else {
            return Err("提权进程句柄无效，无法确认执行结果".to_string());
        };

        let wait_res = unsafe { WaitForSingleObject(proc_guard.raw(), timeout_ms) };
        if wait_res == WAIT_TIMEOUT {
            return Err("等待管理员操作完成超时，请稍后点击刷新核查状态".to_string());
        }
        if wait_res != WAIT_OBJECT_0 {
            return Err("等待管理员进程退出时发生异常".to_string());
        }

        let mut exit_code: u32 = 1;
        let got_code = unsafe { GetExitCodeProcess(proc_guard.raw(), &mut exit_code) };
        if got_code == 0 {
            return Err("无法读取管理员操作退出码".to_string());
        }
        Ok(exit_code)
    }

    /// Signals a running user-mode `sw-host.exe` to perform graceful shutdown via its
    /// same-session Win32 named event `Local\SilkWarpV5UserHostStop_<pid>`.
    pub(crate) fn signal_user_host_stop_event(pid: u32) -> bool {
        let name = user_host_stop_event_name(pid);
        let wide = to_wide_null(&name);
        let raw = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, wide.as_ptr()) };
        let Some(guard) = WinHandleGuard::new(raw) else {
            return false;
        };
        unsafe { SetEvent(guard.raw()) != 0 }
    }

    #[cfg(test)]
    pub(crate) fn test_signal_wakes_created_event(pid: u32) -> bool {
        let name = user_host_stop_event_name(pid);
        let wide = to_wide_null(&name);
        let raw = unsafe { CreateEventW(std::ptr::null(), 1, 0, wide.as_ptr()) };
        let Some(guard) = WinHandleGuard::new(raw) else {
            return false;
        };
        // Initially unsignaled
        if unsafe { WaitForSingleObject(guard.raw(), 0) } != WAIT_TIMEOUT {
            return false;
        }
        if !signal_user_host_stop_event(pid) {
            return false;
        }
        unsafe { WaitForSingleObject(guard.raw(), 500) == WAIT_OBJECT_0 }
    }

    pub(crate) fn find_local_sudovda_inf() -> Option<String> {
        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Ok(cur) = std::env::current_exe() {
            if let Some(dir) = cur.parent() {
                candidates.push(dir.join("drivers").join("sudovda").join("SudoVDA.inf"));
                candidates.push(
                    dir.join("bin")
                        .join("drivers")
                        .join("sudovda")
                        .join("SudoVDA.inf"),
                );
            }
        }
        let program_data = std::env::var("ProgramData")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| r"C:\ProgramData".to_string());
        candidates.push(
            PathBuf::from(program_data)
                .join("SilkWarpV5")
                .join("drivers")
                .join("sudovda")
                .join("SudoVDA.inf"),
        );
        candidates.push(PathBuf::from(
            r"C:\Program Files\Apollo\tools\sudovda\SudoVDA.inf",
        ));

        for cand in candidates {
            let Ok(meta) = fs::symlink_metadata(&cand) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.is_file() {
                continue;
            }
            let Ok(canonical) = fs::canonicalize(&cand) else {
                continue;
            };
            let is_expected_inf = canonical
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.eq_ignore_ascii_case("SudoVDA.inf"))
                .unwrap_or(false);
            if is_expected_inf {
                return Some(strip_win_verbatim_prefix(&canonical));
            }
        }
        None
    }

    pub(crate) fn pnputil_exe_path() -> PathBuf {
        let sys_root = std::env::var("SystemRoot")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| r"C:\Windows".to_string());
        PathBuf::from(sys_root).join("System32").join("pnputil.exe")
    }
}

#[cfg(windows)]
pub(crate) use imp::{
    find_local_sudovda_inf, open_url_in_browser, pnputil_exe_path, run_elevated_and_wait,
    signal_user_host_stop_event,
};
#[cfg(all(windows, test))]
pub(crate) use imp::{test_signal_wakes_created_event, ShellExecuteInfoW};

pub(crate) fn is_process_elevated() -> bool {
    #[cfg(windows)]
    {
        imp::is_process_elevated()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

pub(crate) fn relaunch_self_elevated() -> Result<(), String> {
    #[cfg(windows)]
    {
        imp::relaunch_self_elevated()
    }
    #[cfg(not(windows))]
    {
        Err("当前平台无需 Windows 管理员提权".to_string())
    }
}

pub(crate) fn query_host_service_status_sync() -> HostServiceStatus {
    #[cfg(windows)]
    {
        imp::query_host_service_status()
    }
    #[cfg(not(windows))]
    {
        HostServiceStatus {
            installed: false,
            running: false,
            state: "unsupported".to_string(),
            binary_path: String::new(),
            config_path: String::new(),
        }
    }
}
