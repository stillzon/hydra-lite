<p align="center">
  <img src="assets/hydra-lite-icon.png" alt="Hydra Lite Icon" width="112" />
</p>

<h1 align="center">Hydra Lite</h1>

<p align="center">
  An ultra-lightweight, pure-Rust native desktop client for the <strong>Hydra</strong> ecosystem, built with <strong>GPUI</strong>.
</p>

<p align="center">
  <a href="https://github.com/stillzon/hydra-lite/releases/latest">
    <img src="https://img.shields.io/github/v/release/stillzon/hydra-lite?style=flat-square&color=facc15" alt="Latest Release" />
  </a>
  <img src="https://img.shields.io/badge/built%20with-Rust%20%2B%20GPUI-facc15?style=flat-square" alt="Rust + GPUI" />
  <img src="https://img.shields.io/badge/license-MIT-blue?style=flat-square" alt="MIT License" />
</p>

---

<p align="center">
  <img src="assets/screenshots/home.png" alt="Hydra Lite Home Screen" width="100%" />
</p>

## About & Base Project

**Hydra Lite** is an independent, unofficial lightweight client inspired by and compatible with the **[Hydra Launcher](https://github.com/hydralauncher/hydra)** (`hydralauncher/hydra`) ecosystem.

While the official Hydra Launcher is built on Electron (Chromium + Node.js), **Hydra Lite** is written from scratch in **Rust** using **Zed's GPUI** hardware-accelerated UI framework (`gpui 0.2.2`) — eliminating browser/Chromium overhead for instant startup, 120 FPS inertial scrolling, and a tiny memory footprint (**~90–130 MB** active RAM vs. 500 MB–1 GB+ in Electron-based launchers).

> **Credits:** All credit for the Hydra ecosystem, API, and source format goes to the original **[Hydra Launcher](https://github.com/hydralauncher/hydra)** team and contributors.

---

## Features

- **Pure-Rust Native UI (GPUI):** GPU-accelerated rendering (Vulkan/Wayland/X11 on Linux, DirectX 11 on Windows) with smooth inertial scrolling and automatic GPU image cache eviction.
- **Full Hydra Catalogue:** Browse 218,000+ games with full multi-page pagination, trending/weekly/achievements tabs, instant search, and detailed game pages.
- **Hydra Account Sync (Optional):** Sign in with your Hydra account (or import from an existing local Hydra Launcher database) to access your Library, Profile, Friends, Friend Requests, and Live Chat.
- **Built-in Download Engine:**
  - **BitTorrent / Magnet** downloads powered natively by [`librqbit`](https://github.com/ikatson/rqbit).
  - **Direct HTTP / PixelDrain** downloads with `Range`-based **Pause / Resume** and **Stop & Delete files**.
  - Automatic archive extraction (`.zip`, `.7z`, `.rar`).
- **Linux Proton Support:** Auto-discovers installed Steam Proton & GE-Proton versions (`compatibilitytools.d`) so you can choose your Proton runner when downloading or launching a game.
- **Custom Download Sources:** Supports standard Hydra JSON source URLs with local caching and one-click mirror selection.

---

## How It Works

Hydra Lite is organized into focused Rust modules under [`src/`](src/):

| Module | Purpose |
| :--- | :--- |
| [`src/main.rs`](src/main.rs) | GPUI application state, window management, views (Home, Catalogue, Library, Game Details, Downloads, Friends, Chat, Profile, Settings), and input handling. |
| [`src/hydra_api.rs`](src/hydra_api.rs) | Communicates with the Hydra API (`catalogue`, `profile`, `friends`, `chat`, `auth` token refresh) and fetches game metadata/assets. |
| [`src/downloads.rs`](src/downloads.rs) | Native download engine combining `librqbit` (torrents/magnets) and `reqwest` (resumable HTTP streams with byte-range pause/resume) plus 7z/zip extraction. |
| [`src/sources.rs`](src/sources.rs) | Parses and caches Hydra-compatible JSON download source feeds and ranks working mirrors (`Torrent`, `PixelDrain`, direct archives). |
| [`src/db.rs`](src/db.rs) | Local JSON persistence (`db.json`, `auth.json` with `0600` Unix permissions) stored in the OS config directory, plus optional one-click migration from Hydra Launcher's LevelDB (`hydra-db`). |
| [`src/img_cache.rs`](src/img_cache.rs) | Concurrent HTTP image fetcher and disk cache (`covers_v2/`) paired with GPUI's `RetainAllImageCache` to keep RAM/VRAM low. |
| [`src/launcher.rs`](src/launcher.rs) | Cross-platform game launcher, native folder picker (`kdialog` on Linux, PowerShell dialog on Windows), and Linux Proton / `umu-run` discovery. |

### Where Data Is Stored
Hydra Lite stores no personal data in the application itself. All user data (account tokens, library, sources, and cached covers) is stored locally on your machine:
- **Linux:** `~/.config/hydra-lite/`
- **Windows:** `%APPDATA%\hydra-lite\`

---

## Download & Install

Grab the latest binaries from the **[Releases](https://github.com/stillzon/hydra-lite/releases/latest)** page:

### Linux — AppImage
```bash
chmod +x Hydra-Lite-x86_64.AppImage
./Hydra-Lite-x86_64.AppImage
```

### Linux — `.tar.gz`
```bash
tar -xzf hydra-lite-linux-x86_64.tar.gz
cd hydra-lite
./install.sh
```
This installs the binary to `~/.local/bin/hydra-lite` and adds a desktop shortcut with the Hydra Lite icon.

### Windows
Download `hydra-lite-windows-x86_64.exe` and run it directly.

---

## Build from Source

### Prerequisites
- [Rust](https://rustup.rs/) (stable toolchain)
- **Linux:** Wayland / X11 / Vulkan / OpenSSL / fontconfig development libraries
- **Windows:** Windows 10/11 SDK (`fxc.exe` for DirectX shaders)

### Commands
```bash
git clone https://github.com/stillzon/hydra-lite.git
cd hydra-lite
cargo build --release
```

---

## Disclaimer

Hydra Lite is an unofficial, community-made lightweight client for the Hydra ecosystem. It does not host or distribute any game files or copyrighted content.

## License

Released under the [MIT License](LICENSE).
