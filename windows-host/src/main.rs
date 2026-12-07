//! Sill Host for Windows: share a Windows desktop with Sill on iPhone, iPad, Mac, Linux, or Windows.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod clipboard;
mod cursor;
mod display;
mod files;
mod host;
mod identity;
mod input;
mod mdns;
mod net;
mod pairing;
mod service;
mod settings;
mod ui;
mod video;
mod wire;

use host::{Host, HostConfig};
use input::CommandKey;
use std::path::PathBuf;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
use windows::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};

struct Args {
    name: String,
    port: u16,
    open: bool,
    command_key: CommandKey,
    headless: bool,
    test_source: bool,
    verbose: bool,
    help: bool,
    install_service: bool,
    uninstall_service: bool,
    service: bool,
    service_worker: bool,
    data_dir: Option<PathBuf>,
    downloads_dir: Option<PathBuf>,
}

fn parse_args() -> Result<Args, String> {
    let default_name = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Windows PC".into());
    let mut args = Args {
        name: default_name,
        port: 0,
        open: false,
        command_key: CommandKey::Ctrl,
        headless: false,
        test_source: false,
        verbose: false,
        help: false,
        install_service: false,
        uninstall_service: false,
        service: false,
        service_worker: false,
        data_dir: None,
        downloads_dir: None,
    };

    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-h" | "--help" => args.help = true,
            "--open" => args.open = true,
            "--headless" => args.headless = true,
            "--test-source" => args.test_source = true,
            "-v" | "--verbose" => args.verbose = true,
            "--install-service" => args.install_service = true,
            "--uninstall-service" => args.uninstall_service = true,
            "--service" => args.service = true,
            "--service-worker" => args.service_worker = true,
            "--name" => {
                args.name = it.next().ok_or("--name requires a value")?;
            }
            "--port" => {
                let p = it.next().ok_or("--port requires a value")?;
                args.port = p.parse().map_err(|_| format!("invalid port: {p}"))?;
            }
            "--data-dir" => {
                args.data_dir = Some(PathBuf::from(it.next().ok_or("--data-dir requires a path")?));
            }
            "--downloads-dir" => {
                args.downloads_dir = Some(PathBuf::from(
                    it.next().ok_or("--downloads-dir requires a path")?,
                ));
            }
            "--command-key" => {
                let v = it.next().ok_or("--command-key requires ctrl or win")?;
                args.command_key = match v.to_lowercase().as_str() {
                    "ctrl" | "control" => CommandKey::Ctrl,
                    "win" | "super" | "meta" => CommandKey::Win,
                    _ => return Err(format!("invalid --command-key: {v} (expected ctrl or win)")),
                };
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(args)
}

fn print_help() {
    println!(
        "Sill Host for Windows v{}\n\
         \n\
         Usage: sill-host [OPTIONS]\n\
         \n\
         Options:\n\
           --name <NAME>          Name shown to Sill devices (default: COMPUTERNAME)\n\
           --port <PORT>          TCP port to bind (default: 0 = automatic)\n\
           --open                 Allow any device without pairing\n\
           --command-key <KEY>    Map Mac Command key to 'ctrl' (default) or 'win'\n\
           --install-service      Install and start as a Windows System Service (enables Lock Screen & UAC)\n\
           --uninstall-service    Stop and remove the Windows System Service\n\
           --data-dir <PATH>      Override key/device/settings directory\n\
           --downloads-dir <PATH> Override incoming file Downloads directory\n\
           --headless             Run without system tray UI (for CLI/testing)\n\
           --test-source          Stream a GPU-rendered test pattern instead of desktop capture\n\
           -v, --verbose          Enable debug logging\n\
           -h, --help             Show this help message",
        env!("CARGO_PKG_VERSION")
    );
}

fn acquire_single_instance(wait_ms: u64) -> Option<windows::Win32::Foundation::HANDLE> {
    let name: Vec<u16> = "Local\\SillWindowsHostSingleInstance"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(wait_ms);
    loop {
        unsafe {
            if let Ok(h) = CreateMutexW(None, false, PCWSTR(name.as_ptr())) {
                if GetLastError() != ERROR_ALREADY_EXISTS {
                    return Some(h);
                }
                let _ = windows::Win32::Foundation::CloseHandle(h);
            }
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

fn main() {
    unsafe {
        // Attach to parent terminal if launched from PowerShell/cmd so logs & --help are visible.
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}\nRun with --help for usage.");
            std::process::exit(2);
        }
    };
    if args.help {
        print_help();
        return;
    }

    let default_level = if args.verbose { "debug" } else { "info" };
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(default_level))
        .format_timestamp_secs()
        .init();

    if let Some(ref d) = args.data_dir {
        identity::set_data_dir(d.clone());
    }
    if let Some(ref d) = args.downloads_dir {
        files::set_downloads_dir(d.clone());
    }

    if args.install_service {
        let data = args.data_dir.unwrap_or_else(identity::data_dir);
        let dl = args.downloads_dir.unwrap_or_else(files::downloads_dir);
        if let Err(e) = service::install_service(&data, &dl) {
            eprintln!("Failed to install service: {e}");
            log::error!("install_service: {e}");
            std::process::exit(1);
        }
        println!("Sill Host service installed and started.");
        return;
    }

    if args.uninstall_service {
        if let Err(e) = service::uninstall_service() {
            eprintln!("Failed to uninstall service: {e}");
            log::error!("uninstall_service: {e}");
            std::process::exit(1);
        }
        println!("Sill Host service uninstalled.");
        return;
    }

    if args.service {
        let data = args.data_dir.unwrap_or_else(identity::data_dir);
        let dl = args.downloads_dir.unwrap_or_else(files::downloads_dir);
        let mut extra = Vec::new();
        if args.open {
            extra.push("--open".into());
        }
        if args.verbose {
            extra.push("--verbose".into());
        }
        if args.command_key == CommandKey::Win {
            extra.push("--command-key".into());
            extra.push("win".into());
        }
        if let Err(e) = service::run_service_dispatcher(data, dl, extra) {
            log::error!("service dispatcher failed: {e}");
            std::process::exit(1);
        }
        return;
    }

    if !args.service_worker && !args.headless && args.port == 0 && service::is_service_running() {
        log::info!("Sill Host Windows Service is already running.");
        return;
    }

    let wait_ms = if args.service_worker { 3000 } else { 0 };
    let _single_guard = if args.port == 0 && !args.headless {
        match acquire_single_instance(wait_ms) {
            Some(h) => Some(h),
            None => {
                log::info!("Sill Host is already running.");
                return;
            }
        }
    } else {
        None
    };

    let headless = args.headless;
    let service_worker = args.service_worker;
    let host = match Host::start(
        HostConfig {
            name: args.name,
            port: args.port,
            open: args.open,
            command_key: args.command_key,
            test_source: args.test_source,
        },
        move |ev| {
            if headless {
                if let pairing::PairEvent::Show(info) = ev {
                    log::info!("PAIRING CODE: {}  |  LINK: {}", info.grouped_code, info.link);
                }
            } else {
                ui::handle_pair_event(ev);
            }
        },
    ) {
        Ok(h) => h,
        Err(e) => {
            log::error!("failed to start Sill Host: {e}");
            std::process::exit(1);
        }
    };

    if service_worker {
        service::spawn_worker_stop_watcher(|| {
            ui::request_quit();
        });
    }

    if headless {
        log::info!("running in headless mode (Ctrl+C to exit)");
        loop {
            std::thread::sleep(std::time::Duration::from_secs(3600));
        }
    } else if let Err(e) = ui::run_ui_loop(host, service_worker) {
        log::error!("UI loop failed: {e}");
        std::process::exit(1);
    }
}
