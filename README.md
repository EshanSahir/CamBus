# CamBus

**Turn a spare Windows laptop's webcam into a real, low-latency camera on your main PC — over Wi-Fi or Ethernet.**

[![Latest Release](https://img.shields.io/github/v/release/EshanSahir/CamBus?style=flat-square)](https://github.com/EshanSahir/CamBus/releases/latest)
[![Platform](https://img.shields.io/badge/platform-Windows%2010%20%2F%2011-blue?style=flat-square)](#quick-start)
[![License: MIT](https://img.shields.io/badge/license-MIT-green?style=flat-square)](LICENSE)

Broken webcam on your main laptop? Have a spare Windows 10/11 laptop sitting nearby?  
**CamBus** lets your main PC use that other laptop's camera **directly inside Zoom, Google Meet, Discord, Chrome, Edge, and OBS** — with **no OBS plugins, no browser tabs, no cloud servers, and no accounts**.

---

## Why CamBus?

- **Works in every app automatically:** Installs as a real Windows webcam (`CamBus Virtual Camera`), not a browser window or screen share.
- **Fast & smooth over local Wi-Fi or cable:** Hardware-accelerated video encoding + custom low-latency UDP streaming (plus automatic Gigabit Ethernet priority if you plug in a cable).
- **Private by design:**
  - **100% local:** Video never leaves your room or touches the internet.
  - **Webcam LED stays OFF** on the second laptop until an app on your main PC actually turns the camera on.
  - **Encrypted & PIN-paired:** Both laptops confirm a 6-digit PIN once, then auto-connect securely.
  - **Instant panic kill-switch:** Press `Ctrl + Alt + Backspace` anytime to cut the camera immediately.
- **Built-in auto-updater & clean uninstaller:** Prompts automatically when a new version is released, verifies downloads with SHA-256, and uninstalls cleanly from Windows Settings.

---

## Quick Start (3 Steps)

1. **Download & install on both laptops:**  
   Grab the latest **`CamBus-Setup-x64.exe`** from [**GitHub Releases**](https://github.com/EshanSahir/CamBus/releases/latest) and run it on both Windows 10/11 laptops.
2. **Launch the right app on each laptop:**
   - On your **main PC** (where you want the camera): open **CamBus Server**.
   - On your **camera laptop** (the one with the working webcam): open **CamBus Client**.
3. **Confirm the 6-digit PIN once:**  
   Click **Yes** on both laptops when the pairing PIN pops up. Then open **Zoom, Discord, Meet, Chrome, or OBS** on your main PC and choose **`CamBus Virtual Camera`**.

> **Note on Windows SmartScreen (Unsigned Open-Source Builds):**  
> Pre-built community installers are not yet signed with a paid commercial certificate, so Windows SmartScreen may show a warning on first run. Click **More info → Run anyway**, verify the download using the `checksums.txt` file on the release page, or build from source below. See [docs/06_DEPLOYMENT_AND_LEGAL_GUIDE.md](docs/06_DEPLOYMENT_AND_LEGAL_GUIDE.md) for details.

---

## Under the Hood (Technical Architecture)

For developers and systems engineers, CamBus is a **100% first-party Rust + C++20 stack** with zero third-party virtual-camera, WebRTC, or USB/IP dependencies:

- **System-Wide Virtual Webcam (`cambus_dshow_x64.dll` & `cambus_dshow_x86.dll`):** Self-contained C++20 DirectShow source filter (`CamBus Virtual Camera`) with `PIN_CATEGORY_CAPTURE`, `MEDIASUBTYPE_NV12` primary format, multi-app concurrent reading, high-resolution `IReferenceClock` pacing, and `IAMVideoProcAmp` / `IAMCameraControl` passthrough — works across **Chrome, Edge, Discord, Zoom, Google Meet, and OBS** with **zero `testsigning` and zero Secure Boot changes**.
- **Zero-Copy GPU Media Pipeline (`cambus-media`):** Media Foundation capture (`MF_LOW_LATENCY = 1`, `MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING = 0`) with low-light FPS lock, adapter-LUID-matched hardware H.264 encode (`CODECAPI_AVLowLatencyMode`, 0 B-frames), `D3D11VA` decode with `RowPitch` de-striding, and automatic recovery from GPU TDR (`DXGI_ERROR_DEVICE_REMOVED`) or webcam unplug.
- **Custom Loss-Resilient Protocol (`CamBus-RTM`):** Zero-hop direct UDP (`<= 1180 B` MTU) + systematic `GF(2^8)` Reed-Solomon/XOR FEC, 1-frame eviction ("latest frame wins"), `PLI` instant IDR recovery, and `qWave` `AC_VI` (DSCP 34) QoS prioritization.
- **Tri-Plane Zero-Router Link (`cambus-net`):** Automatically prioritizes **Direct Gigabit Ethernet** (`fe80::` / `169.254.x.x`) → **LAN/Wi-Fi** → **Headless WinRT Wi-Fi Direct** (concurrency-checked so single-radio internet isn't dropped).
- **Security & Hardening:**
  - Explicit first-run consent gate (`consent.json`) & rotating audit log (`audit.log`)
  - Mutual **TLS 1.3 + `Noise_IK`** with `tls-server-end-point` cert channel binding & 6-digit SAS PIN pairing
  - Salted `ChaCha20-Poly1305` AEAD with automatic key rotation (`600s` / `2^20` packets) and `ZeroizeOnDrop`
  - ASLR, DEP, High-Entropy VA, Control Flow Guard (`/guard:cf`), `/GS`, `/MT` static CRT, `SetDefaultDllDirectories` DLL-hijack defense, and `Private`-profile-only firewall rules
- **Built-in SHA-256 Auto-Updater:** Both Client and Server check GitHub Releases over TLS 1.2/1.3 (`--check-update`, `--update`, or tray **Check for Updates...**), verify the installer against `CamBus-<version>-checksums.txt`, and upgrade cleanly via Inno Setup.

---

## Building From Source

See [CONTRIBUTING.md](CONTRIBUTING.md) for prerequisites and build commands (`.\scripts\build-dshow.ps1`, `cargo test --workspace --locked`, and `.\installer\build-release.ps1`).

---

## Documentation

- [PLAN.md](PLAN.md) — Architecture overview and staged roadmap
- [docs/01_WINDOWS10_RESEARCH_FINDINGS.md](docs/01_WINDOWS10_RESEARCH_FINDINGS.md) — Windows 10 kernel, Media Foundation, DirectShow, QoS, and Wi-Fi Direct internals
- [docs/02_KERNEL_DRIVER_SPEC.md](docs/02_KERNEL_DRIVER_SPEC.md) — Virtual camera (`cambus_dshow` & optional Phase 2 `cambus_ks.sys` AVStream) specification
- [docs/03_MEDIA_PIPELINE_SPEC.md](docs/03_MEDIA_PIPELINE_SPEC.md) — Capture, GPU encode/decode, and staging de-striding specification
- [docs/04_WIRE_PROTOCOL_AND_NET_SPEC.md](docs/04_WIRE_PROTOCOL_AND_NET_SPEC.md) — `CamBus-RTM` packet layout, FEC, crypto, and Tri-Plane Link Engine
- [docs/05_FAILURE_MODES_AND_BENCHMARKS.md](docs/05_FAILURE_MODES_AND_BENCHMARKS.md) — Failure-mode matrix and benchmark criteria
- [docs/06_DEPLOYMENT_AND_LEGAL_GUIDE.md](docs/06_DEPLOYMENT_AND_LEGAL_GUIDE.md) — Code signing, SmartScreen, and sandbox testing guide
- [PRIVACY.md](PRIVACY.md) · [SECURITY.md](SECURITY.md) · [EULA.txt](EULA.txt) · [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)

## License

MIT License — see [LICENSE](LICENSE).
