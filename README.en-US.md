<p align="center">
  <img src="src-tauri/icons/128x128@2x.png" width="128" alt="PeriTray Logo">
</p>

<h1 align="center">PeriTray</h1>

<p align="center">
  <a href="README.md">简体中文</a> · <a href="README.en-US.md">English</a>
</p>

<p align="center">
  A lightweight Windows system-tray tool that monitors connected peripherals and shows their live status.
</p>

<p align="center">
  <img src="https://img.shields.io/badge/Rust-1.98.1-black?style=flat-square&logo=rust" alt="Rust">
  <img src="https://img.shields.io/badge/Tauri-2.x-blue?style=flat-square&logo=tauri" alt="Tauri">
  <img src="https://img.shields.io/badge/Platform-Windows%2010%2F11%20(x64%2FARM64)-0078d4?style=flat-square&logo=windows" alt="Platform">
  <img src="https://img.shields.io/badge/License-GPL--3.0-blue?style=flat-square" alt="License">
</p>

---

## Introduction

PeriTray lives in the Windows system tray and monitors audio, USB, Bluetooth, battery and monitor devices in real time. It also provides volume control, Bluetooth management, Bluetooth audio receiving, global hotkeys and taskbar widgets.

Built with Tauri v2 (Rust backend + plain HTML/CSS/JS frontend), the UI follows the WinUI style and supports light and dark themes.

## Features

- **Device monitoring**
  - Live detection of audio, USB, Bluetooth, battery and monitor devices
  - Connection status, battery level and connection-type badges (Bluetooth / 2.4G)
  - Edit info (name / device type / connection type), hide devices, regex filters, de-duplication and custom groups

- **2.4G device battery**
  - Queries battery level through the receiver vendor's private HID protocol, refreshed from a background cache
  - The refresh button forces an immediate re-query of connection status and battery level
  - Supports Razer, Logitech, Flydigi and AULA receivers

- **Bluetooth**
  - Shows connection/pairing status and battery level (BLE GATT / BTC paths)
  - Connect/disconnect, with a shortcut to the Windows Bluetooth settings

- **Bluetooth audio receiving** (experimental, requires Windows 10 2004+)
  - Turns this PC into a Bluetooth speaker: audio played on your phone comes out of the PC's speakers/headphones
  - Connect the phone from the "Device info" section in Settings, or right-click a device card in the popup and choose "Play through this PC"
  - Optionally restores the previous connection at startup and retries after disconnects (both can be turned off)

- **Volume control**
  - Switch the default output device, adjust volume and mute
  - Fine adjustment: slider and wheel steps of 0.1
  - Mute lock: clicking the icon locks mute so dragging the slider does not unmute
  - Force mute: mute devices in one action even when they normally need several clicks
  - Spatial sound: Windows Sonic / Dolby Atmos / DTS
  - Per-app volume, including assigning audio output/input devices to individual apps
  - Device context menu offers edit info, hide and spatial-sound settings

- **Global hotkeys**
  - Record hotkeys for volume up/down/mute and for switching output devices
  - Optional shared cycling hotkey that rotates through multiple devices

- **Taskbar widgets** (off by default; enable them on the "Taskbar" tab in Settings)
  - Device widget: one icon per added device inside the taskbar, showing battery level and volume at a glance; hover for that device's details
  - Music widget (experimental): album art, title and artist; hovering switches to previous / play-pause / next
  - Scroll on a widget to adjust that app's volume; click the album art to open the music app
  - The position can be dragged and is remembered; the "Taskbar window position" option includes an "Auto" mode that finds a gap between existing taskbar icons and follows within about half a second after apps open or close
  - Switch between the two widgets with one click; devices are managed via "Pin to taskbar / Unpin" in the popup's context menu

- **LAN control** (off by default; enable it on the "General" tab in Settings)
  - Open a control page in a browser on a phone or tablet in the same network — the same layout as the popup window — to adjust volume, mute and switch devices
  - A music bar stays at the bottom of that page: previous / play-pause / next, and swipe left or right to switch music sessions
  - Set your own access password and it is remembered (saved as soon as you leave the field, still the same one after a restart); you can also hide or copy it, generate a random one, or leave it empty to require no password. Putting in a new password, or generating a random one, disconnects every device that is already signed in
  - The phone page has no sign-out entry, so the host takes the session back: it expires after at most 8 hours, or immediately when the feature is turned off, the app quits, or a new password is set
  - Choose which network adapter serves the page, or let the app pick one for you

- **System tray**
  - Left click opens the main window (device info / volume control tabs)
  - Right-click menu with entry points to every feature
  - Hovering the icon shows device status

- **Settings**
  - General, hotkeys, device info, volume control and more
  - Dark theme and window-backdrop material (Mica / Acrylic, Windows 11 22H2+)
  - UI language: Simplified Chinese / English, switches instantly without a restart

- **Update check**
  - Checks GitHub for new versions at startup, with a pre-release switch and a manual check

Security note: LAN control runs over unencrypted HTTP, so other devices on the same network segment may be able to read what is transmitted. Only devices on the same local network (subnet) can reach it, and a correct access password is required by default (you can switch that off). The feature is off by default. The access password is stored in a data file on this computer (`data/lan_code.txt`, same directory and same permissions as the config file) and never written to the log; leaving the field empty means no password is required, and then nothing secret is stored. A phone's sign-in survives closing its page and expires by itself after at most 8 hours, or immediately when the feature is turned off, the app quits, or a new access password is set on this computer — the phone page has no sign-out button, so access is revoked from this computer. Turn it on only on networks you trust (home or office).

## Screenshots

- Device info

  <img width="300" alt="Device info" src="https://github.com/user-attachments/assets/76740ebe-dd26-426e-bf6e-06ea50596c14" />

- Volume control

  <img width="300" alt="Volume control" src="https://github.com/user-attachments/assets/d0981c19-8bdc-4383-b230-eca6a731aebd" />

- Tray tooltip

  <img width="300" alt="Tray tooltip" src="https://github.com/user-attachments/assets/68e51f47-3d78-43fc-baa4-67c753301566" />

- Settings

  <img width="300" alt="Settings" src="https://github.com/user-attachments/assets/d2958924-e1b3-40dd-9252-b59c7c7d6ae8" />


## Tech stack

| Component | Technology |
|------|------|
| Framework | Tauri v2 (Rust backend + plain HTML/CSS/JS frontend) |
| Device detection | WMI + WinRT Bluetooth + Win32 SetupDi |
| Bluetooth audio receiving | WinRT AudioPlaybackConnection (Windows 10 2004+) + SetupDi endpoint liveness |
| Volume control | Windows Core Audio API (event-driven) |
| Taskbar widgets | Win32 layered child-window custom painting + UI Automation (accessibility layer) for position avoidance |
| 2.4G identification | USB VID/PID matching (built-in driver declarations + user files) |
| Battery | BLE GATT Battery Service / BTC SetupDi device properties / HID Feature Report (hidapi) |
| Async / network | tokio / WinHTTP |

## Project structure

```
PeriTray/
├── tools/check.mjs                  # Frontend integrity guard (invoked by pre-commit)
├── src-tauri/
│   ├── src/                         # Rust backend (audio, Bluetooth, tray, hotkeys, materials, update check, ...)
│   ├── dist/                        # Frontend (no build step; edit directly)
│   │   ├── popup.html / settings.html
│   │   ├── styles/                  # base.css shared primitives + popup.css + settings.css
│   │   └── scripts/                 # common.js + mirrored per-page section scripts + page entries
│   ├── icons/                       # App icons
│   └── tauri.conf.json
└── .github/workflows/               # CI/CD (x64 / ARM64 builds and releases)
```

## 2.4G device support

Battery level is queried through the vendor-specific HID interface (Feature Report) exposed by the receiver, refreshed from a background cache without blocking the device list. The refresh button at the top of the device info page forces an immediate query of connection status and battery level (may take a few seconds while a device is asleep).

### Supported brands

| Brand | Notes |
|------|------|
| Razer | 76 VID/PID pairs across mice and keyboards (Orochi V2 verified on hardware; the rest ported from the same protocol family) |
| Logitech | Unifying / Lightspeed / Bolt / Nano receivers (heuristic PID-range matching; name and battery shown with a single downstream device) |
| Flydigi | Vader 4 Pro, Vader 5 Pro and special editions (V2 GET_INFO protocol, shared by 2.4G and wired) |
| AULA | F75 Max (2.4G receiver mode only) |

See the [Wiki · Supported devices](https://github.com/oneday5799/PeriTray/wiki/11-%E6%94%AF%E6%8C%81%E8%AE%BE%E5%A4%87%E5%88%97%E8%A1%A8) for the complete list.

**Only some devices have been verified on hardware** — if your model shows wrong data, open an issue with the `[24g]` lines from `debug.log`.

### Custom devices

In Settings, click "Open" to edit `wireless_24g_devices_user.json` and add devices that are not built in (the file survives app updates; user entries win over built-in ones for the same VID/PID). You can look up VID/PID with a [USB device viewer](https://www.codertools.net/tools/usb-device-viewer.php?lang=en):

```json
{
  "VID": {
    "PID": { "name": "Device name", "type": "mouse|keyboard|audio|other" }
  }
}
```

`mouse`/`keyboard` are treated as input devices, `audio` as audio devices, and `other` (or an empty value) as other devices.

### Extending support

New brands require a driver file under `src-tauri/src/wireless_24g/drivers/` following the protocol family (implementing the `BatteryDriver` trait). To reverse-engineer another brand's protocol yourself, the methodology in [2.4G wireless device battery level acquisition](https://github.com/Rainbow132/2.4G-wireless-device-battery-level-acquisition) is a good reference. **Contributions and ideas are welcome.**

## Build

```bash
npm install
npm run tauri dev
```

> The Rust toolchain version is **pinned** by `rust-toolchain.toml` at the repository root (currently `1.98.1`); local and CI use the same version. rustup installs that version automatically, so there is no need to switch manually or change your local `rustup default`. The badge shows this pinned version — it is **not a minimum supported version**; see the upgrade process in that file's header comment.

## Development notes

The frontend lives in `src-tauri/dist/` (no build step; edit directly). Commits touching `dist/` automatically run the frontend integrity guard. After a fresh clone, install the hook:

```bash
cp tools/pre-commit .git/hooks/pre-commit && chmod +x .git/hooks/pre-commit
```

You can also run it manually: `node tools/check.mjs`. See [AGENTS.md](AGENTS.md) for details.

Architecture, module breakdown and the development guide live in the [project Wiki](https://github.com/oneday5799/PeriTray/wiki).

The UI supports Simplified Chinese and English; translation PRs for the language packs are welcome — you only need to change the strings, not the code.

## Download

Download the latest build from the [Releases](https://github.com/oneday5799/PeriTray/releases) page; x64 and ARM64 are supported.

- `*-setup.exe`: NSIS installer
- `*_portable.zip`: portable build — unzip and run, no installation; config/logs are written next to the exe, and upgrades only need the new exe to overwrite the old one (requires the WebView2 runtime to be installed)

## CI/CD

Pushing a tag matching `v*` builds x64 / ARM64 installers and portable builds and creates a GitHub Release (tags containing `-` are marked as Pre-release):

```bash
git tag v1.1.0 && git push origin v1.1.0
```

## License

[GPL-3.0 LICENSE](LICENSE)

## Acknowledgements

- [BluetoothAutoConnect](https://github.com/lvusyy/BluetoothAutoConnect) — Bluetooth connection approach reference
- [BlueGauge](https://github.com/iKineticate/BlueGauge) — Bluetooth battery approach reference (PnP device property reads)
- [EarTrumpet](https://github.com/File-New-Project/EarTrumpet) — tray volume entry reference
- [win11React](https://github.com/blueedgetechno/win11React) — WinUI style reference
- [WinUIonWeb](https://github.com/Furry-Xiyi/WinUIonWeb) — WinUI style reference
- [2.4G-wireless-device-battery](https://github.com/Rainbow132/2.4G-wireless-device-battery-level-acquisition) — 2.4G private-protocol reverse-engineering methodology
- [OpenRazer](https://github.com/openrazer/openrazer) — Razer private-protocol reference
- [Solaar](https://github.com/pwr-Solaar/Solaar) — Logitech battery read-path reference
- [OpenLogi](https://github.com/AprilNEA/OpenLogi) — Logitech HID++ Rust reference implementation
