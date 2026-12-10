# Changelog

All notable changes to CamBus are documented in this file.

## [0.2.2] - 2026-12-10
### Ultra-Low-Latency Direct UDP & Capture Pipeline
- **Zero-Hop Direct UDP Send (`cambus-client`):** `cambus-client-media` now writes encrypted `CamBus-RTM` datagrams directly via a cloned `std::net::UdpSocket`, eliminating the cross-thread Tokio `mpsc` channel hop and async task wakeups per packet.
- **Zero-Alloc Direct UDP Recv (`cambus-server`):** `cambus-server-decode` now reads directly from `std::net::UdpSocket` into a reusable 2 KB stack buffer with a 2 ms read timeout, eliminating per-packet `Vec<u8>` heap allocations, Tokio-to-`sync_channel` hops, and channel wakeup latency.
- **Media Foundation Low-Latency Capture (`cambus-media`):** Enabled `MF_LOW_LATENCY = 1` on `IMFSourceReader` in `create_raw_reader` to minimize internal webcam/MJPG buffering.

## [0.2.1] - 2026-12-09
### Low-Latency & FPS Fix
- **Eliminated 15.6ms-per-Packet Windows Timer Stall (`cambus-client`):** Removed `tokio::time::sleep(75us)` from the UDP media sender loop. On Windows, sub-millisecond `tokio::time::sleep` rounds up to the 15.625ms OS timer tick per packet, throttling multi-packet frames to ~3–5 FPS with heavy stutter.
- **Zero-Contention Server Decode Batching (`cambus-server`):** Added `ServerMediaReceiver::process_datagram_shared` so the shared-memory mutex is only acquired when a complete frame is ready to decode into SHM, and batched `pkt_rx.try_recv()` draining to eliminate per-packet mutex and wakeup overhead.

## [0.2.0] - 2026-12-09
### Auto-Updater & Installer Polish
- **Built-in Self-Updater (`cambus-net::updater`):** Both `cambus-client.exe` and `cambus-server.exe` now check `https://api.github.com/repos/EshanSahir/CamBus/releases/latest` over TLS 1.2/1.3 (WinHTTP, HTTPS-only allowlisted hosts, anti-downgrade semver check), verify `CamBus-<version>-Setup-x64.exe` against `CamBus-<version>-checksums.txt` (`SHA-256` via `ring`), and launch the UAC-elevated Inno Setup installer with `/SILENT /CLOSEAPPLICATIONS /RESTARTAPPLICATIONS`.
- **CLI & System Tray Integration:** Added `--check-update` and `--update` flags to both Client and Server CLIs, **"Check for Updates..."** in both tray menus, and a non-blocking background update check 6 seconds after tray startup.
- **Installer URL Fix:** Updated `AppURL` in `installer/CamBus.iss` to `https://github.com/EshanSahir/CamBus`.

## [0.1.0] - 2026-12-09
### Initial Public Release
- **100% First-Party Stack:** Custom Rust + C++20 remote webcam system for Windows 10/11 with zero third-party virtual-camera or WebRTC dependencies.
- **Virtual Camera (`cambus_dshow_x64.dll` & `cambus_dshow_x86.dll`):** Self-contained DirectShow source filter (`PIN_CATEGORY_CAPTURE`, `MEDIASUBTYPE_NV12` primary, `IReferenceClock` pacing, `IAMVideoProcAmp`/`IAMCameraControl`, static `/MT` CRT, `VERSIONINFO`, ASLR/DEP/CFG/High-Entropy VA).
- **Zero-Copy GPU Media Pipeline (`cambus-media`):** Media Foundation capture (without `MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING`), low-light FPS lock, adapter-LUID-matched hardware H.264 encode (`CODECAPI_AVLowLatencyMode`), `D3D11VA` decode with `RowPitch` de-striding, and GPU TDR / camera-disconnect recovery.
- **Wire Protocol & Tri-Plane Link (`cambus-proto`, `cambus-net`):** Custom `CamBus-RTM` UDP+FEC (`GF(2^8)`), 1-frame eviction, `Noise_IK` + TLS 1.3 `tls-server-end-point` channel binding, salted `ChaCha20-Poly1305` nonces + automatic key rotation, `<= 30s` beacon freshness, per-IP pairing rate limiter, `qWave` `AC_VI` QoS, Direct GbE, and concurrency-checked headless WinRT Wi-Fi Direct.
- **Deployment & Safety:** First-run consent gate, DPAPI trust store + `--unpair-all`, rotating logs + panic dump, single-instance mutexes, `SetDefaultDllDirectories` DLL-hijack defense, Private-only firewall scoping, Inno Setup 6 installer (`CamBus.iss`), portable ZIP, and `SHA256SUMS.txt`.
