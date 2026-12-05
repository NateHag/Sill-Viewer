# Sill Host for Windows (`sill-host`)

A native, single-executable Sill host for Windows. Share your Windows desktop with Sill on iPhone,
iPad, Mac, Linux, or another Windows PC — with zero external runtime dependencies.

## Features

- **Native Sill protocol:** TLS 1.3 with mutually pinned P-256 keys, 12-digit Damm-checked pairing
  code and QR link (`sill://pair?...`), and Bonjour discovery (`_sill._tcp`).
- **Zero-copy GPU capture & hardware HEVC encoding:** DXGI Desktop Duplication → D3D11
  VideoProcessor (BGRA → NV12) → Media Foundation hardware HEVC encoder MFT (NVIDIA NVENC,
  AMD AMF, or Intel QSV, with automatic software fallback).
- **Full remote input:** DPI-aware multi-monitor mouse, buttons, horizontal/vertical scroll,
  USB HID → Windows scancode keyboard (Command → Ctrl by default, or `--command-key win`), and
  Unicode text input. Automatically releases held keys on disconnect.
- **Bidirectional clipboard & files:** Syncs text both ways (`SILL_CLIPBOARD` kind 32 and legacy
  kind 200), receives dropped files into your `Downloads` folder, and sends files copied in
  Explorer (`Ctrl+C`) when requested by Sill Viewer.
- **System tray & QR pairing window:** Native Win32 tray icon with status, Pair New Device,
  Pause/Resume, Paired Devices management, Release Stuck Keys, and Start at Login.

## Build

Requires Rust (`x86_64-pc-windows-msvc` or `x86_64-pc-windows-gnu` with MinGW GCC):

```powershell
cd windows-host
cargo build --release
```

The standalone binary is produced at `target\release\sill-host.exe`.

## Run

Double-click `sill-host.exe` (or run from PowerShell):

```powershell
.\target\release\sill-host.exe
```

Useful CLI flags:

- `--name <NAME>` — Name shown to Sill devices (defaults to `COMPUTERNAME`)
- `--port <PORT>` — TCP port to bind (default `0` = automatic)
- `--open` — Allow any device without pairing
- `--command-key ctrl|win` — Map Mac Command key to `ctrl` (default) or `win`
- `--headless` — Run without the tray icon (logs pairing code to console)
- `--test-source` — Stream a GPU-rendered test pattern instead of desktop capture
- `-v`, `--verbose` — Enable debug logging

> **Windows Firewall:** On first launch, allow `sill-host.exe` on your Private network when
> Windows Defender Firewall prompts so iPhone/iPad/Mac/Linux devices on your LAN can connect.

## Lock Screen & UAC Unlock (System Service)

By default, Windows isolates the **Lock Screen (`Winlogon`)** and **UAC prompts** on a separate
secure desktop that normal user apps cannot capture or type into.

To unlock Windows from your phone/iPad/Mac and control elevated apps:

1. Click the Sill Host tray icon → **Enable Lock Screen Unlock (Install Service)…** (accept the UAC prompt), **or**
2. Run once in an Administrator PowerShell:
   ```powershell
   .\target\release\sill-host.exe --install-service
   ```

The `SillHost` Windows Service runs at boot (even before login), keeps your existing pairings and
Downloads folder, and automatically switches between `Default` and `Winlogon` desktops so you can
dismiss the lock screen and enter your PIN or password remotely. To remove it, choose **Uninstall
System Service…** in the tray menu or run `sill-host.exe --uninstall-service` as Administrator.

## Data files

Keys, paired devices, and settings are stored in `%LOCALAPPDATA%\sill-host\`:

- `identity.pem` — This PC's P-256 identity key
- `recognition.key` — Bonjour recognition HMAC key
- `devices.json` — Paired devices
- `settings.json` — Stream settings (`maxFPS`, `bitrate`, `captureScale`, `prioritizeSpeed`, `paused`)
