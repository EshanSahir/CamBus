# Changelog

All notable changes to CamBus are documented in this file.

## [0.1.0] - 2026-12-09
### Initial Public Release
- **100% First-Party Stack:** Custom Rust + C++20 remote webcam system for Windows 10/11 with zero third-party virtual-camera or WebRTC dependencies.
- **Virtual Camera (`cambus_dshow_x64.dll` & `cambus_dshow_x86.dll`):** Self-contained DirectShow source filter (`PIN_CATEGORY_CAPTURE`, `MEDIASUBTYPE_NV12` primary, `IReferenceClock` pacing, `IAMVideoProcAmp`/`IAMCameraControl`, static `/MT` CRT, `VERSIONINFO`, ASLR/DEP/CFG/High-Entropy VA).
- **Zero-Copy GPU Media Pipeline (`cambus-media`):** Media Foundation capture (without `MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING`), low-light FPS lock, adapter-LUID-matched hardware H.264 encode (`CODECAPI_AVLowLatencyMode`), `D3D11VA` decode with `RowPitch` de-striding, and GPU TDR / camera-disconnect recovery.
- **Wire Protocol & Tri-Plane Link (`cambus-proto`, `cambus-net`):** Custom `CamBus-RTM` UDP+FEC (`GF(2^8)`), 1-frame eviction, `Noise_IK` + TLS 1.3 `tls-server-end-point` channel binding, salted `ChaCha20-Poly1305` nonces + automatic key rotation, `<= 30s` beacon freshness, per-IP pairing rate limiter, `qWave` `AC_VI` QoS, Direct GbE, and concurrency-checked headless WinRT Wi-Fi Direct.
- **Deployment & Safety:** First-run consent gate, DPAPI trust store + `--unpair-all`, rotating logs + panic dump, single-instance mutexes, `SetDefaultDllDirectories` DLL-hijack defense, Private-only firewall scoping, Inno Setup 6 installer (`CamBus.iss`), portable ZIP, and `SHA256SUMS.txt`.
