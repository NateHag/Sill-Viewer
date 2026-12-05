//! Sill Host for Windows: share a Windows desktop with Sill on iPhone, iPad, Mac, Linux, or Windows.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod clipboard;
mod display;
mod files;
mod host;
mod identity;
mod input;
mod mdns;
mod net;
mod pairing;
mod settings;
mod ui;
mod video;
mod wire;

use host::{Host, HostConfig};
use input::CommandKey;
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
    };

    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-h" | "--help" => args.help = true,
            "--open" => args.open = true,
            "--headless" => args.headless = true,
            "--test-source" => args.test_source = true,
            "-v" | "--verbose" => args.verbose = true,
            "--name" => {
                args.name = it.next().ok_or("--name requires a value")?;
            }
            "--port" => {
                let p = it.next().ok_or("--port requires a value")?;
                args.port = p.parse().map_err(|_| format!("invalid port: {p}"))?;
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
           --headless             Run without system tray UI (for CLI/testing)\n\
           --test-source          Stream a GPU-rendered test pattern instead of desktop capture\n\
           -v, --verbose          Enable debug logging\n\
           -h, --help             Show this help message",
        env!("CARGO_PKG_VERSION")
    );
}

fn acquire_single_instance() -> Option<windows::Win32::Foundation::HANDLE> {
    let name: Vec<u16> = "Local\\SillWindowsHostSingleInstance"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let Ok(h) = CreateMutexW(None, false, PCWSTR(name.as_ptr())) else {
            return None;
        };
        if GetLastError() == ERROR_ALREADY_EXISTS {
            return None;
        }
        Some(h)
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

    let _single_guard = if args.port == 0 && !args.headless {
        match acquire_single_instance() {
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

    if headless {
        log::info!("running in headless mode (Ctrl+C to exit)");
        loop {
            std::thread::sleep(std::time::Duration::from_secs(3600));
        }
    } else if let Err(e) = ui::run_ui_loop(host) {
        log::error!("UI loop failed: {e}");
        std::process::exit(1);
    }
}
