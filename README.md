# CamBus

**100% first-party, low-latency remote webcam software for Windows 10/11 — turn a secondary laptop's camera into a native virtual webcam on your primary PC over Gigabit Ethernet, Wi-Fi Direct, or LAN.**

No OBS. No VDO.Ninja. No `usbip-win2`. No `libwebrtc`. Zero cloud servers or telemetry.

---

## Key Features

- **System-Wide Virtual Webcam (`cambus_dshow_x64/x86.dll`):** Self-contained C++20 DirectShow filter (`CamBus Virtual Camera`) with `PIN_CATEGORY_CAPTURE`, `MEDIASUBTYPE_NV12` primary format, multi-app concurrent reading, `IReferenceClock` pacing, and `IAMVideoProcAmp`/`IAMCameraControl` passthrough — works in **Chrome, Edge, Discord, Zoom, Google Meet, and OBS** with **zero `testsigning` and zero Secure Boot changes**.
- **GPU-Accelerated Zero-Copy Media Pipeline (`cambus-media`):** Media Foundation capture with low-light FPS lock, adapter-LUID-matched hardware H.264 encode (`CODECAPI_AVLowLatencyMode`, 0 B-frames), `D3D11VA` decode with `RowPitch` de-striding, and automatic recovery from GPU TDR (`DXGI_ERROR_DEVICE_REMOVED`) or webcam unplug.
- **Custom Loss-Resilient Protocol (`CamBus-RTM`):** Framed UDP (`<= 1180 B`) + systematic `GF(2^8)` Reed-Solomon/XOR FEC, 1-frame eviction ("latest frame wins"), `PLI` instant IDR recovery, and `qWave` `AC_VI` QoS prioritization.
- **Tri-Plane Zero-Router Link (`cambus-net`):** Automatically prioritizes **Direct Gigabit Ethernet** (`fe80::` / `169.254.x.x`) → **LAN/Wi-Fi** → **Headless WinRT Wi-Fi Direct** (concurrency-checked so single-radio internet isn't dropped).
- **Security & Privacy First:**
  - Explicit first-run consent gate (`consent.json`) & audit log (`audit.log`)
  - Mutual **TLS 1.3 + `Noise_IK`** with `tls-server-end-point` cert channel binding & 6-digit SAS PIN pairing
  - Salted `ChaCha20-Poly1305` AEAD with automatic key rotation (`600s` / `2^20` packets) and `ZeroizeOnDrop`
  - Client webcam closes completely when no app is viewing (`LED OFF`), plus `Ctrl + Alt + Backspace` panic kill-switch
  - ASLR, DEP, High-Entropy VA, Control Flow Guard (`/guard:cf`), `/GS`, `/MT` static CRT, `SetDefaultDllDirectories` DLL-hijack defense, and `Private`-profile-only firewall rules
- **Built-in SHA-256 Auto-Updater:** Both Client and Server check GitHub Releases over TLS 1.2/1.3 (`--check-update`, `--update`, or tray **Check for Updates...**), verify the installer against `CamBus-<version>-checksums.txt`, and upgrade cleanly via Inno Setup.

---

## Quick Start (End Users)

1. Download the latest **`CamBus-<version>-Setup-x64.exe`** (or `CamBus-<version>-win64-portable.zip`) from [GitHub Releases](https://github.com/EshanSahir/CamBus/releases) and verify its hash against `checksums.txt`.
2. Install on **both** Windows 10/11 laptops (on the **Client** laptop with the working webcam, and the **Server** laptop that needs the camera).
3. Accept the first-run Privacy & Terms prompt, launch **Server** on your main laptop and **Client** on the secondary laptop, and confirm the **6-digit pairing PIN** once.
4. Select **`CamBus Virtual Camera`** in Chrome, Edge, Discord, Zoom, or OBS.

> **Note on Windows SmartScreen (Unsigned Open-Source Builds):**
> Pre-built community binaries that are not yet signed with a commercial Authenticode/EV certificate may trigger a Windows Defender SmartScreen prompt on first launch. You can verify the `SHA256SUMS.txt` hash or build directly from source below. See [docs/06_DEPLOYMENT_AND_LEGAL_GUIDE.md](docs/06_DEPLOYMENT_AND_LEGAL_GUIDE.md) for signing and Windows Sandbox testing instructions.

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
