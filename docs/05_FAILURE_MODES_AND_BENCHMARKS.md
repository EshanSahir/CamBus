# Failure Modes (FMEA) & Verification Benchmarks

## 1. Comprehensive Failure Mode & Mitigation Matrix

| Failure Mode | Trigger | Without Mitigation | CamBus Built-In Mitigation |
| :--- | :--- | :--- | :--- |
| **`cambus-server.exe` killed (`taskkill /F`) during Zoom call** | User kills tray app or crash happens mid-stream | BSOD (`PAGE_FAULT` / dangling MDL) or Zoom camera crashes | Kernel owns `MmAllocatePagesForMdlEx` physical pages; `IRP_MJ_CLEANUP` runs at `PASSIVE_LEVEL` in dying process context, clears `g_ServerConnected`, waits on `EX_RUNDOWN_REF`, calls `MmUnmapLockedPages`; `cambus_ks.sys` emits `"Reconnecting..."` NV12 frame cleanly. |
| **Cross-laptop QPC timestamp mismatch (`FrameServer` drops frames)** | Client QPC clock differs from Server QPC epoch/drift | Black screen or stutter in Chrome/Zoom | `cambus_ks.sys` stamps every frame strictly with Server's local `IKsReferenceClock` / `KeQueryPerformanceCounter`; Client PTS used solely for jitter telemetry. |
| **Duplicate virtual cameras appear in apps** | Both `cambus_ks.sys` and `cambus_dshow.dll` registered | Two `"CamBus Virtual Camera"` entries | `cambus_dshow.dll` is automatically unregistered when `cambus_ks.sys` is active (`ksproxy.ax` already exposes `cambus_ks.sys` to DirectShow). |
| **Client laptop lid closed / sleeps / unplugged** | Power saver throttles NIC or suspends OS | Stream stalls for 10s or disconnects | `SetThreadExecutionState` holds system awake while camera active; tray detects lid-close sleep risk & alerts user; heartbeat timeout (`1.5s`) gracefully shows `"Client Disconnected"` NV12 frame without crashing Server apps. |
| **Multi-GPU laptop texture mismatch (Intel iGPU + NVIDIA dGPU)** | `MFTEnumEx` picks MFT on wrong GPU | `MF_E_DXGI_DEVICE_NOT_INITIALIZED` or 50% CPU copy penalty | Adapter LUID + Vendor ID (`VEN_8086`/`10DE`/`1002`) matched explicitly before `MFT_MESSAGE_SET_D3D_MANAGER`. |
| **Green diagonal slant / garbage video in Chrome** | `D3D11_USAGE_STAGING` `RowPitch != Width` copied flat | Unaligned stride causes diagonal shear | Decoder staging mapper checks `RowPitch != width` and performs line-by-line Y and UV de-striding into tight `NV12` shared slot. |
| **Webcam drops to 15 fps in dim room** | `AUTO_EXPOSURE_PRIORITY` enabled by default | Glass-to-glass lag doubles (`33ms -> 66ms`) | `IAMCameraControl` explicitly locks `AUTO_EXPOSURE_PRIORITY = 0` when Low-Latency Mode is ON. |
| **USB 2.0 webcam delivers 5 fps in YUY2** | App requests raw `YUY2` at 1080p | 1080p YUY2 exceeds USB 2.0 ~35 MB/s limit | Capture probes `NV12` first, then `MJPG` at 30/60fps (explicit fast MJPG decode without `ENABLE_VIDEO_PROCESSING`), avoiding slow `YUY2` modes. |
| **DSCP `AC_VI` ignored on Windows 10 Home/Pro** | Non-domain NLA strips DSCP to `0` | Background Windows Updates choke Wi-Fi camera stream | Installer sets `Do not use NLA = 1` + `ActiveStore` QoS policy; socket bound *before* `QOSAddSocketToFlow`. |
| **Wi-Fi Direct kills Server Internet on single-radio card** | Non-concurrent WLAN chip forced into P2P | Zoom/Discord disconnects from internet | `WlanQueryInterface` / `wirelesscapabilities` concurrency check gates auto-WFD; warns user & prefers LAN/Ethernet if non-concurrent. |
| **Client webcam stays ON after call ends** | App forgets to close handle or crash leaves cam open | Battery drain + creepy always-on webcam LED | `cambus_ks.sys` `KSSTATE_STOP` immediately triggers `CMD_SLEEP` + Client closes `IMFMediaSource`; failsafe 3s heartbeat loss also closes webcam. |
| **Malicious LAN packet / replay attack** | Spoofed UDP datagram sent to port `47772` | Crashes FEC/decoder or injects fake video | `ChaCha20-Poly1305` AEAD check + AAD header verification + `frame_id` replay window drops forged packets before memory allocation. |
| **Server runs on locked-down PC blocking `testsigning`** | User cannot disable Secure Boot on work laptop | `cambus_ks.sys` fails to load (`ERROR_INVALID_IMAGE_HASH`) | Server detects `testsigning == OFF` / driver error and automatically activates `cambus_dshow.dll` (x64/x86) on the identical shared-memory ring buffer. |

---

## 2. Deterministic Verification & Benchmark Criteria (Must Pass Before "Done")

### Stage 0 Benchmarks (Single-Laptop Loopback)
- **Test Harness:** `tests/e2e_loopback` + `scripts/bench-loopback.ps1`
- **Pass Criteria:**
  - `Capture → Encode → Lossy UDP (5% random + 3-packet burst drop) → FEC → Decode → Staging NV12` completes with **0 visual macroblock freezes** and **<= 20 ms pipeline processing latency** (`p95`) at `1280x720@30` and `1920x1080@30`.
  - Queue memory stays bounded to **<= 2 frames** across a 10-minute stress run.

### Stage 1 Benchmarks (`cambus_dshow.dll` Zero-`testsigning` Primary)
- **App Compatibility Matrix:** `cambus_dshow_x64.dll` and `cambus_dshow_x86.dll` must enumerate (`PIN_CATEGORY_CAPTURE`, `NV12` primary), open simultaneously across multiple apps, switch `720p ↔ 1080p`, adjust brightness/exposure (`IAMVideoProcAmp`/`IAMCameraControl`), and close cleanly across:
  1. **Google Chrome** (`chrome://settings/content/camera` + WebRTC test)
  2. **Microsoft Edge**
  3. **Discord Desktop**
  4. **Zoom Desktop**
  5. **OBS Studio**
- **Daemon Crash Resilience:** Run `taskkill /F /IM cambus-server.exe` while Chrome/Discord hold the filter open **20 consecutive times**; verify filter outputs clean `"Reconnecting..."` NV12 frame with zero Chrome/Discord crash and reconnects cleanly when Server restarts.

### Optional Stage 4 Benchmarks (`cambus_ks.sys` Kernel Driver for UWP Apps)
- **BSOD / Rundown Torture Test:** Run `FrameServer` / Windows 10 UWP Camera continuously while running `taskkill /F /IM cambus-server.exe` **50 consecutive times**. **Pass = 0 bugchecks, 0 leaked handles, clean automatic reconnect on daemon restart.**

### Stage 2 & 3 Benchmarks (Two-Laptop Real Hardware Matrix)
- **Glass-to-Glass Latency Test:** Point Client webcam at a high-precision millisecond timer displayed on Server screen; take 10 high-speed frame captures of `[displayed_client_timer vs live_server_timer]` under normal usage and while running a background HTTP download on the same Wi-Fi:
  - **Direct GbE Cable:** Target **`< 15 ms` glass-to-glass** (including camera exposure + LCD refresh budget).
  - **Wi-Fi Direct 5 GHz:** Target **`< 30 ms` glass-to-glass**.
  - **Home Wi-Fi (with background download + `qWave` `AC_VI` active):** Verify Wireshark shows non-zero DSCP (`34` / `AF41`) on Client UDP packets and `< 45 ms` p95 latency without stalls.
- **Privacy LED Test:** Measure time from closing the last camera consumer on Server (`KSSTATE_STOP`) to physical camera LED turning OFF on Client (**Pass = `< 1.0 s`**); measure wake time from opening Windows Camera app to first live frame (**Pass = `< 400 ms`**).
