//! Windows desktop switching (Default <-> Winlogon lock screen <-> UAC) and
//! LocalSystem Windows Service management for pre-login / lock screen capture & input.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, GetLastError, BOOL, HANDLE, HWND, LPARAM};
use windows::Win32::Security::{
    DuplicateTokenEx, SetTokenInformation, SecurityImpersonation, TokenPrimary, TokenSessionId,
    TOKEN_ALL_ACCESS,
};
use windows::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;
use windows::Win32::System::Services::{
    ChangeServiceConfig2W, CloseServiceHandle, ControlService, CreateServiceW, DeleteService,
    OpenSCManagerW, OpenServiceW, QueryServiceStatus, RegisterServiceCtrlHandlerExW,
    SetServiceStatus, StartServiceCtrlDispatcherW, StartServiceW, SC_HANDLE, SC_MANAGER_ALL_ACCESS,
    SC_MANAGER_CONNECT, SERVICE_ACCEPT_SESSIONCHANGE, SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP,
    SERVICE_AUTO_START, SERVICE_CONFIG_DESCRIPTION, SERVICE_CONTROL_INTERROGATE,
    SERVICE_CONTROL_SESSIONCHANGE, SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP,
    SERVICE_DESCRIPTIONW, SERVICE_ERROR_NORMAL, SERVICE_RUNNING, SERVICE_START_PENDING,
    SERVICE_STATUS, SERVICE_STATUS_HANDLE, SERVICE_STOPPED, SERVICE_STOP_PENDING,
    SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS,
};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetThreadDesktop, GetUserObjectInformationW, OpenInputDesktop, SetThreadDesktop,
    DESKTOP_ACCESS_FLAGS, HDESK, UOI_NAME,
};
use windows::Win32::System::Threading::{
    CreateEventW, CreateProcessAsUserW, GetCurrentProcess, GetCurrentThreadId, OpenEventW,
    OpenProcessToken, SetEvent, TerminateProcess, WaitForSingleObject, CREATE_NO_WINDOW,
    CREATE_UNICODE_ENVIRONMENT, EVENT_MODIFY_STATE, PROCESS_INFORMATION, STARTUPINFOW,
    SYNCHRONIZATION_ACCESS_RIGHTS,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

pub const SERVICE_NAME: &str = "SillHost";
pub const SERVICE_DISPLAY_NAME: &str = "Sill Host (Desktop Sharing)";
pub const SERVICE_DESC: &str = "Shares this Windows desktop with Sill devices, including the lock screen and UAC prompts.";
pub const WORKER_STOP_EVENT: &str = "Global\\SillHostWorkerStop";

const DESKTOP_ACCESS_ALL: u32 = 0x000F_01FF; // GENERIC_ALL / DESKTOP_ALL_ACCESS
const DESKTOP_READ_WRITE: u32 = 0x0001 | 0x0002 | 0x0040 | 0x0080 | 0x0100; // READOBJECTS | CREATEWINDOW | HOOKCONTROL | WRITEOBJECTS | SWITCHDESKTOP

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

fn desktop_name(hdesk: HDESK) -> Option<String> {
    if hdesk.0.is_null() {
        return None;
    }
    let mut buf = [0u16; 128];
    let mut needed = 0u32;
    unsafe {
        if GetUserObjectInformationW(
            HANDLE(hdesk.0),
            UOI_NAME,
            Some(buf.as_mut_ptr() as *mut _),
            (buf.len() * 2) as u32,
            Some(&mut needed),
        )
        .is_ok()
        {
            let chars = (needed as usize / 2).min(buf.len());
            let end = buf[..chars].iter().position(|&c| c == 0).unwrap_or(chars);
            return Some(String::from_utf16_lossy(&buf[..end]));
        }
    }
    None
}

/// Attach the calling (windowless) thread to the current active input desktop (`Default` or `Winlogon`).
/// Returns `Ok(Some(name))` if switched to a different desktop, `Ok(None)` if already on it,
/// or `Err` if access was denied (e.g. non-elevated process while PC is locked).
pub fn attach_input_desktop() -> Result<Option<String>, String> {
    unsafe {
        let cur = GetThreadDesktop(GetCurrentThreadId()).ok();
        let cur_name = cur.and_then(desktop_name);

        let inp = OpenInputDesktop(Default::default(), false, DESKTOP_ACCESS_FLAGS(DESKTOP_ACCESS_ALL))
            .or_else(|_| OpenInputDesktop(Default::default(), false, DESKTOP_ACCESS_FLAGS(DESKTOP_READ_WRITE)))
            .map_err(|e| format!("OpenInputDesktop: {e}"))?;

        let inp_name = desktop_name(inp);
        if cur_name.is_some() && cur_name == inp_name {
            let _ = CloseDesktop(inp);
            return Ok(None);
        }

        let res = SetThreadDesktop(inp);
        let _ = CloseDesktop(inp);
        match res {
            Ok(()) => {
                let name = inp_name.unwrap_or_else(|| "unknown".into());
                log::info!("switched thread desktop: {:?} -> {}", cur_name, name);
                Ok(Some(name))
            }
            Err(e) => Err(format!("SetThreadDesktop: {e}")),
        }
    }
}

/// Check if the `SillHost` Windows Service is currently running or starting.
pub fn is_service_running() -> bool {
    unsafe {
        let Ok(scm) = OpenSCManagerW(None, None, SC_MANAGER_CONNECT) else {
            return false;
        };
        let name = to_wide(SERVICE_NAME);
        let running = match OpenServiceW(scm, PCWSTR(name.as_ptr()), 0x0004 /* SERVICE_QUERY_STATUS */) {
            Ok(h) => {
                let mut st = SERVICE_STATUS::default();
                let ok = QueryServiceStatus(h, &mut st).is_ok()
                    && (st.dwCurrentState == SERVICE_RUNNING || st.dwCurrentState == SERVICE_START_PENDING);
                let _ = CloseServiceHandle(h);
                ok
            }
            Err(_) => false,
        };
        let _ = CloseServiceHandle(scm);
        running
    }
}

/// Check if the `SillHost` Windows Service is currently installed.
pub fn is_service_installed() -> bool {
    unsafe {
        let Ok(scm) = OpenSCManagerW(None, None, SC_MANAGER_CONNECT) else {
            return false;
        };
        let name = to_wide(SERVICE_NAME);
        let svc = OpenServiceW(scm, PCWSTR(name.as_ptr()), 0x0004 /* SERVICE_QUERY_STATUS */);
        let exists = svc.is_ok();
        if let Ok(h) = svc {
            let _ = CloseServiceHandle(h);
        }
        let _ = CloseServiceHandle(scm);
        exists
    }
}

/// Trigger a standard Windows UAC prompt to install or uninstall the service.
pub fn elevate_self(args: &str) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let verb = to_wide("runas");
    let file = to_wide(&exe.to_string_lossy());
    let params = to_wide(args);
    unsafe {
        let h = ShellExecuteW(
            HWND::default(),
            PCWSTR(verb.as_ptr()),
            PCWSTR(file.as_ptr()),
            PCWSTR(params.as_ptr()),
            PCWSTR::null(),
            SW_HIDE,
        );
        if (h.0 as isize) <= 32 {
            return Err(format!("ShellExecuteW(runas) failed (code {})", h.0 as isize));
        }
    }
    Ok(())
}

/// Install (or update) and start the `SillHost` Windows Service (must be run elevated / as Admin).
pub fn install_service(data_dir: &Path, downloads_dir: &Path) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let bin_path = format!(
        "\"{}\" --service --data-dir \"{}\" --downloads-dir \"{}\"",
        exe.display(),
        data_dir.display(),
        downloads_dir.display()
    );
    log::info!("installing Windows Service {SERVICE_NAME}: {bin_path}");

    unsafe {
        let scm = OpenSCManagerW(None, None, SC_MANAGER_ALL_ACCESS)
            .map_err(|e| format!("OpenSCManagerW (run as Administrator): {e}"))?;

        let w_name = to_wide(SERVICE_NAME);
        let w_disp = to_wide(SERVICE_DISPLAY_NAME);
        let w_bin = to_wide(&bin_path);

        // If already installed, stop and delete first so binary path/args update cleanly.
        if let Ok(existing) = OpenServiceW(scm, PCWSTR(w_name.as_ptr()), 0x000F_01FF) {
            stop_service_handle(existing);
            let _ = DeleteService(existing);
            let _ = CloseServiceHandle(existing);
            std::thread::sleep(Duration::from_millis(600));
        }

        let svc = CreateServiceW(
            scm,
            PCWSTR(w_name.as_ptr()),
            PCWSTR(w_disp.as_ptr()),
            0x000F_01FF,
            SERVICE_WIN32_OWN_PROCESS,
            SERVICE_AUTO_START,
            SERVICE_ERROR_NORMAL,
            PCWSTR(w_bin.as_ptr()),
            None,
            None,
            None,
            None, // LocalSystem
            None,
        )
        .map_err(|e| {
            let _ = CloseServiceHandle(scm);
            format!("CreateServiceW: {e}")
        })?;

        let mut w_desc = to_wide(SERVICE_DESC);
        let desc = SERVICE_DESCRIPTIONW {
            lpDescription: PWSTR(w_desc.as_mut_ptr()),
        };
        let _ = ChangeServiceConfig2W(
            svc,
            SERVICE_CONFIG_DESCRIPTION,
            Some(&desc as *const _ as *const _),
        );

        let start_res = StartServiceW(svc, None);
        let _ = CloseServiceHandle(svc);
        let _ = CloseServiceHandle(scm);
        start_res.map_err(|e| format!("StartServiceW: {e}"))?;
    }
    log::info!("service {SERVICE_NAME} installed and started");
    Ok(())
}

/// Stop and remove the `SillHost` Windows Service (must be run elevated / as Admin).
pub fn uninstall_service() -> Result<(), String> {
    unsafe {
        let scm = OpenSCManagerW(None, None, SC_MANAGER_ALL_ACCESS)
            .map_err(|e| format!("OpenSCManagerW (run as Administrator): {e}"))?;
        let w_name = to_wide(SERVICE_NAME);
        let svc = OpenServiceW(scm, PCWSTR(w_name.as_ptr()), 0x000F_01FF).map_err(|e| {
            let _ = CloseServiceHandle(scm);
            format!("OpenServiceW: {e}")
        })?;
        stop_service_handle(svc);
        let del = DeleteService(svc);
        let _ = CloseServiceHandle(svc);
        let _ = CloseServiceHandle(scm);
        del.map_err(|e| format!("DeleteService: {e}"))?;
    }
    log::info!("service {SERVICE_NAME} uninstalled");
    Ok(())
}

/// Ask SCM to stop the `SillHost` service (works directly from the SYSTEM worker without UAC).
pub fn stop_service() -> Result<(), String> {
    unsafe {
        let scm = OpenSCManagerW(None, None, SC_MANAGER_CONNECT)
            .map_err(|e| format!("OpenSCManagerW: {e}"))?;
        let w_name = to_wide(SERVICE_NAME);
        let svc = OpenServiceW(scm, PCWSTR(w_name.as_ptr()), 0x0024 /* STOP | QUERY_STATUS */)
            .map_err(|e| {
                let _ = CloseServiceHandle(scm);
                format!("OpenServiceW: {e}")
            })?;
        stop_service_handle(svc);
        let _ = CloseServiceHandle(svc);
        let _ = CloseServiceHandle(scm);
    }
    Ok(())
}

unsafe fn stop_service_handle(svc: SC_HANDLE) {
    let mut status = SERVICE_STATUS::default();
    let _ = ControlService(svc, SERVICE_CONTROL_STOP, &mut status);
    for _ in 0..30 {
        if QueryServiceStatus(svc, &mut status).is_ok() && status.dwCurrentState == SERVICE_STOPPED {
            break;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}

/// Watch for the service's `Global\SillHostWorkerStop` event in `--service-worker` mode.
pub fn spawn_worker_stop_watcher(on_stop: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .name("worker-stop-watch".into())
        .spawn(move || unsafe {
            let w_ev = to_wide(WORKER_STOP_EVENT);
            if let Ok(h) = OpenEventW(SYNCHRONIZATION_ACCESS_RIGHTS(0x0010_0000), false, PCWSTR(w_ev.as_ptr())) {
                let _ = WaitForSingleObject(h, u32::MAX);
                let _ = CloseHandle(h);
                on_stop();
            }
        })
        .ok();
}

// --- Windows Service Control Manager (SCM) Host Loop (`--service`) ------------------------------

struct ServiceRuntime {
    data_dir: PathBuf,
    downloads_dir: PathBuf,
    extra_args: Vec<String>,
    stop_flag: AtomicBool,
    session_changed: AtomicBool,
    status_handle: Mutex<isize>,
}

static SVC_RT: OnceLock<ServiceRuntime> = OnceLock::new();

pub fn run_service_dispatcher(
    data_dir: PathBuf,
    downloads_dir: PathBuf,
    extra_args: Vec<String>,
) -> Result<(), String> {
    let _ = SVC_RT.set(ServiceRuntime {
        data_dir,
        downloads_dir,
        extra_args,
        stop_flag: AtomicBool::new(false),
        session_changed: AtomicBool::new(false),
        status_handle: Mutex::new(0),
    });

    let mut w_name = to_wide(SERVICE_NAME);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(w_name.as_mut_ptr()),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR::null(),
            lpServiceProc: None,
        },
    ];

    unsafe {
        StartServiceCtrlDispatcherW(table.as_ptr())
            .map_err(|e| format!("StartServiceCtrlDispatcherW: {e}"))?;
    }
    Ok(())
}

unsafe fn report_status(state: u32, exit_code: u32, wait_hint: u32) {
    let Some(rt) = SVC_RT.get() else { return };
    let h = SERVICE_STATUS_HANDLE(*rt.status_handle.lock().unwrap() as *mut _);
    if h.0.is_null() {
        return;
    }
    let controls = if state == SERVICE_RUNNING.0 {
        SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE
    } else {
        0
    };
    let st = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: windows::Win32::System::Services::SERVICE_STATUS_CURRENT_STATE(state),
        dwControlsAccepted: controls,
        dwWin32ExitCode: exit_code,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: wait_hint,
    };
    let _ = SetServiceStatus(h, &st);
}

unsafe extern "system" fn service_ctrl_handler(
    control: u32,
    _event_type: u32,
    _event_data: *mut core::ffi::c_void,
    _context: *mut core::ffi::c_void,
) -> u32 {
    let Some(rt) = SVC_RT.get() else { return 0 };
    match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            report_status(SERVICE_STOP_PENDING.0, 0, 4000);
            rt.stop_flag.store(true, Ordering::SeqCst);
        }
        SERVICE_CONTROL_SESSIONCHANGE => {
            rt.session_changed.store(true, Ordering::SeqCst);
        }
        SERVICE_CONTROL_INTERROGATE => {
            report_status(SERVICE_RUNNING.0, 0, 0);
        }
        _ => {}
    }
    0
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
    let Some(rt) = SVC_RT.get() else { return };
    let w_name = to_wide(SERVICE_NAME);
    let Ok(h) = RegisterServiceCtrlHandlerExW(
        PCWSTR(w_name.as_ptr()),
        Some(service_ctrl_handler),
        None,
    ) else {
        return;
    };
    *rt.status_handle.lock().unwrap() = h.0 as isize;
    report_status(SERVICE_START_PENDING.0, 0, 3000);

    // Manual-reset named event to ask the session worker to exit cleanly.
    let w_ev = to_wide(WORKER_STOP_EVENT);
    let stop_event = CreateEventW(None, true, false, PCWSTR(w_ev.as_ptr())).ok();

    report_status(SERVICE_RUNNING.0, 0, 0);

    let mut worker: Option<(u32, HANDLE)> = None;

    while !rt.stop_flag.load(Ordering::Relaxed) {
        let active_sid = WTSGetActiveConsoleSessionId();
        let session_dirty = rt.session_changed.swap(false, Ordering::SeqCst);

        // Check if current worker exited or is in the wrong console session.
        if let Some((sid, proc_h)) = worker {
            let exited = WaitForSingleObject(proc_h, 0).0 == 0;
            if exited || (active_sid != 0xFFFF_FFFF && active_sid != sid) || (session_dirty && active_sid != sid) {
                if !exited {
                    signal_and_stop_worker(stop_event, proc_h);
                }
                let _ = CloseHandle(proc_h);
                worker = None;
                if exited {
                    // Brief backoff before respawning after an unexpected exit.
                    std::thread::sleep(Duration::from_secs(1));
                }
            }
        }

        if worker.is_none() && active_sid != 0xFFFF_FFFF && !rt.stop_flag.load(Ordering::Relaxed) {
            if let Some(ev) = stop_event {
                let _ = windows::Win32::System::Threading::ResetEvent(ev);
            }
            if let Ok(proc_h) = spawn_system_worker_in_session(active_sid, rt) {
                worker = Some((active_sid, proc_h));
            } else {
                std::thread::sleep(Duration::from_secs(2));
            }
        }

        std::thread::sleep(Duration::from_millis(300));
    }

    if let Some((_, proc_h)) = worker.take() {
        signal_and_stop_worker(stop_event, proc_h);
        let _ = CloseHandle(proc_h);
    }
    if let Some(ev) = stop_event {
        let _ = CloseHandle(ev);
    }

    report_status(SERVICE_STOPPED.0, 0, 0);
}

unsafe fn signal_and_stop_worker(stop_event: Option<HANDLE>, proc_h: HANDLE) {
    if let Some(ev) = stop_event {
        let _ = SetEvent(ev);
    } else {
        let w_ev = to_wide(WORKER_STOP_EVENT);
        if let Ok(ev) = OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(w_ev.as_ptr())) {
            let _ = SetEvent(ev);
            let _ = CloseHandle(ev);
        }
    }
    if WaitForSingleObject(proc_h, 3000).0 != 0 {
        let _ = TerminateProcess(proc_h, 0);
    }
}

/// Spawn `sill-host.exe --service-worker ...` in `session_id` with a LocalSystem token.
unsafe fn spawn_system_worker_in_session(session_id: u32, rt: &ServiceRuntime) -> Result<HANDLE, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut cmd = format!(
        "\"{}\" --service-worker --data-dir \"{}\" --downloads-dir \"{}\"",
        exe.display(),
        rt.data_dir.display(),
        rt.downloads_dir.display()
    );
    for a in &rt.extra_args {
        cmd.push(' ');
        cmd.push_str(a);
    }

    let mut cur_tok = HANDLE::default();
    OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut cur_tok)
        .map_err(|e| format!("OpenProcessToken: {e}"))?;

    let mut dup_tok = HANDLE::default();
    let dup_res = DuplicateTokenEx(
        cur_tok,
        TOKEN_ALL_ACCESS,
        None,
        SecurityImpersonation,
        TokenPrimary,
        &mut dup_tok,
    );
    let _ = CloseHandle(cur_tok);
    dup_res.map_err(|e| format!("DuplicateTokenEx: {e}"))?;

    let set_res = SetTokenInformation(
        dup_tok,
        TokenSessionId,
        &session_id as *const u32 as *const _,
        std::mem::size_of::<u32>() as u32,
    );
    if let Err(e) = set_res {
        let _ = CloseHandle(dup_tok);
        return Err(format!("SetTokenInformation(TokenSessionId={session_id}): {e}"));
    }

    let mut w_desk = to_wide("winsta0\\default");
    let mut w_cmd = to_wide(&cmd);
    let si = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        lpDesktop: PWSTR(w_desk.as_mut_ptr()),
        ..Default::default()
    };
    let mut pi = PROCESS_INFORMATION::default();
    let create_res = CreateProcessAsUserW(
        dup_tok,
        PCWSTR::null(),
        PWSTR(w_cmd.as_mut_ptr()),
        None,
        None,
        BOOL(0),
        CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
        None,
        PCWSTR::null(),
        &si,
        &mut pi,
    );
    let _ = CloseHandle(dup_tok);
    if let Err(e) = create_res {
        let _ = GetLastError();
        return Err(format!("CreateProcessAsUserW: {e}"));
    }
    let _ = CloseHandle(pi.hThread);
    Ok(pi.hProcess)
}

#[allow(dead_code)]
fn _unused(_: LPARAM) {}
