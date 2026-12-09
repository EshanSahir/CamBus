# CamBus Master Architecture & Engineering Plan

> **Target OS:** Windows 10 x64 (1903+ / verified host build `10.0.19045.0` 22H2) on both **Client** (secondary laptop with working camera) and **Server** (primary laptop whose camera is broken).
> **Verified Main Laptop Hardware & Tooling:** `Intel Core i5-6200U` + `Intel HD Graphics 520` (QuickSync / D3D11VA) + `Intel Dual Band Wireless-AC 8260` (5 GHz 802.11ac @ `866.7 Mbps`, `Hosted network: No` → WinRT Wi-Fi Direct) + `Intel I219-LM` GbE; `MSVC 14.44.35207`, `WinSDK 10.0.26100.0`, and `cargo` **already installed**.
> **Scope:** Dedicated Client ↔ Server remote camera only. Zero `testsigning`, zero Secure Boot changes, zero anti-cheat breakage in Phase 1.
> **Rule:** 100% first-party code and drivers — zero external virtual-cam wrappers, zero browser/OBS dependencies.

---

## 1. End-to-End Architecture

```mermaid
flowchart LR
    subgraph Client["Client Laptop (Win 10 - Camera Provider)"]
        Sensor["Physical Webcam (NV12 / MJPG / YUY2)"] --> Cap["MF SourceReader (Native Type, No SW VideoProc)"]
        Cap --> Prep["GPU D3D11 VideoProc / Fast MJPG->NV12"]
        Prep --> Enc["GPU H.264/HEVC MFT (Matched Adapter LUID, LowLatency=1, 0 B-frames)"]
        Enc --> Pkt["CamBus-RTM Packetizer + Systematic FEC + ChaCha20-Poly1305"]
        Pkt --> QosC["Bound UDP Socket + qWave AC_VI (NLA Bypass)"]
        CtrlC["TLS 1.3 / Noise_IK Control RPC (Wake/Sleep, Format, KSPROPERTY, PLI)"]
        CtrlC --> Sensor
        CtrlC --> Enc
    end

    subgraph Link["Tri-Plane Auto-Link Engine"]
        L1["1. Direct GbE Cable (fe80:: / 169.254.x.x)"]
        L2["2. Win10 Wi-Fi Direct (Headless CustomPairing, Concurrency-Checked)"]
        L3["3. Standard LAN / Wi-Fi (mDNS + UDP Beacon)"]
    end

    QosC --> Link
    CtrlC <--> Link

    subgraph Server["Server Laptop (Win 10 - Main PC, Camera Consumer)"]
        Link --> QosS["UDP Recv + Decrypt + FEC Reconstruct + 1-Frame Eviction"]
        QosS --> Dec["GPU D3D11VA MFT Decode -> Staging De-Stride (RowPitch -> NV12)"]
        Dec --> Shm["Lock-Free Shared Memory Triple-Buffer (Slot 0/1/2 + Active Consumer Refcount)"]
        Shm --> DShow["Primary Phase 1: Our C++ DirectShow Filter (cambus_dshow_x64/x86.dll, NV12, PIN_CATEGORY_CAPTURE)"]
        DShow --> Apps["Chrome / Edge / Discord / Zoom / Google Meet / OBS"]
        Link <--> CtrlS["Control RPC + IAMVideoProcAmp / IAMCameraControl / Consumer Wake"]
        DShow --> CtrlS
        Shm -. "Optional Phase 2 (If UWP Store Apps Needed)" .-> Drv["cambus_ks.sys (AVStream Kernel Driver -> FrameServer)"]
        Drv -.-> UWP["Win10 UWP Camera / Store Apps"]
    end
```

---

## 2. Planned Repository Structure (`D:\Projects\CamBus\`)

*(Created when implementation begins after theoretical sign-off.)*

```text
D:\Projects\CamBus\
├── README.md
├── PLAN.md
├── docs\                           # Complete verified theoretical & engineering specs
├── Cargo.toml                      # Rust workspace root (core daemons, protocol, media, networking)
├── crates\
│   ├── cambus-proto\               # Wire structs, Noise_IK + ChaCha20-Poly1305, FEC, control messages
│   ├── cambus-shm\                 # Shared-memory triple-buffer ABI + double-fetch safe readers/writers
│   ├── cambus-net\                 # Tri-plane link engine, Wi-Fi concurrency check, qWave QoS, MMCSS
│   ├── cambus-media\               # MF SourceReader, GPU LUID MFT matching, D3D11 YUY2/NV12/staging pipeline
│   ├── cambus-client\              # Client Windows service/daemon + tray indicator + hardware kill-switch
│   └── cambus-server\              # Server Windows service/daemon + kernel section bridge + tray UI
├── native\
│   ├── cambus_ks\                  # C++20 / WDK AVStream kernel minidriver (cambus_ks.sys + INF + CAT)
│   └── cambus_dshow\               # C++20 DirectShow Source Filter fallback (x64 & x86 DLLs)
├── scripts\
│   ├── setup-signing-and-qos.ps1   # Local cert / testsigning / ActiveStore QoS / firewall provisioning
│   └── bench-loopback.ps1          # Automated single-PC & two-PC glass-to-glass latency & loss harness
└── tests\
    ├── proto_fuzz\                 # FEC burst recovery, replay/decrypt rejection, 1-frame eviction invariants
    ├── shm_stress\                 # Concurrent reader/writer tearing, abrupt kill & rundown safety checks
    └── e2e_loopback\               # Single-PC loopback pipeline test before 2-laptop deployment
```

---

## 3. Why Every Major Component Uses This Exact Design

1. **Zero-`testsigning` Primary Camera (`cambus_dshow_x64/x86.dll`) + Optional Kernel Upgrade (`cambus_ks.sys`):**
   - **Why smart default:** Enabling `testsigning` + disabling Secure Boot breaks kernel anti-cheat games (Valorant/Vanguard, FACEIT), triggers BitLocker prompts, and shows a desktop watermark—while Windows 10 lacks Win11's `MFCreateVirtualCamera`.
   - **Phase 1 Primary:** Our own custom C++20 DirectShow COM Source Filter (`cambus_dshow_x64.dll` + `x86.dll`) implementing `PIN_CATEGORY_CAPTURE` via `IKsPropertySet`, `MEDIASUBTYPE_NV12` first (matching Chromium/WebRTC + GPU `D3D11VA`), multi-app shared triple-buffer reading, `IReferenceClock` frame pacing, and `IAMVideoProcAmp`/`IAMCameraControl` passthrough. Works cleanly in Chrome, Edge, Discord, Zoom, Meet, and OBS with **zero BIOS/Secure Boot changes** and compiles immediately with existing `MSVC 14.44` + `WinSDK 10.0.26100.0`!
   - **Optional Phase 2 (UWP Upgrade):** Our full BSOD-safe WDM `AVStream` kernel driver (`cambus_ks.sys` using `MmAllocatePagesForMdlEx` + `EX_RUNDOWN_REF` + `IRP_MJ_CLEANUP` + `KSCATEGORY_VIDEO_CAMERA`) remains ready whenever Windows Store/UWP app support (or EV Attestation Signing) is desired.
2. **Capture Without `MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING`:**
   - Microsoft docs note `ENABLE_VIDEO_PROCESSING` runs unoptimized CPU conversion unsuitable for real-time low latency. We read the sensor's native subtype (`NV12`, `MJPG`, or `YUY2`), convert `YUY2→NV12` on GPU (or decode `MJPG` explicitly without graph-wide SW processing), and lock `AUTO_EXPOSURE_PRIORITY = 0` so dim rooms don't halve FPS (`30 → 15 fps`).
3. **Adapter-LUID-Matched GPU Encode & `D3D11_USAGE_STAGING` De-Stride:**
   - Hybrid Intel+NVIDIA laptops silently bounce textures across PCIe if the MFT picks the wrong GPU. We match `MFT_ENUM_ADAPTER_LUID` / `MFT_ENUM_HARDWARE_VENDOR_ID_Attribute` to the `ID3D11Device` adapter, enforce `CODECAPI_AVLowLatencyMode = TRUE` (`0` B-frames), and handle `MappedResource.RowPitch != Width` cleanly on Server decode.
4. **Custom UDP+FEC+`qWave` (`CamBus-RTM`):**
   - Pure Rust UDP datagrams (`<= 1180 B`) + systematic XOR/RS FEC + 1-frame eviction + `PLI` IDR recovery + ChaCha20-Poly1305 AEAD.
   - Binds socket *before* `QOSAddSocketToFlow` AND provisions `Do not use NLA = 1` / `ActiveStore` policy so Windows 10 does not silently strip DSCP `AC_VI` markings to `0`.
5. **Tri-Plane Link with Concurrency Guard:**
   - Prefers Direct GbE (`fe80::`) → Home/Office 5 GHz LAN → Headless WinRT `WiFiDirectAdvertisementPublisher` (`DeviceInformationCustomPairing`) *only* after checking `netsh wlan show wirelesscapabilities` concurrency so Wi-Fi Direct never accidentally kills the Server's internet connection on single-radio cards.

---

## 4. Staged Implementation Plan (Once Theory Is Approved)

| Stage | Deliverable | Exit Gate (Must Pass Before Moving On) |
| :--- | :--- | :--- |
| **Stage 0** | `cambus-proto`, `cambus-shm`, `cambus-media` + single-PC loopback harness | `< 20 ms` capture→encode→lossy-UDP(5% loss)→decode latency; 0 queue growth; 0 memory tears under 10k frame stress. |
| **Stage 1** | `cambus_dshow_x64.dll` + `cambus_dshow_x86.dll` (zero `testsigning`) | Virtual cam enumerates (`PIN_CATEGORY_CAPTURE`, `NV12` primary) & streams in Chrome, Edge, Discord, Zoom, and OBS; supports multiple simultaneous apps + `taskkill /F` reconnect with 0 hangs. |
| **Stage 2** | `cambus-net`, `cambus-client`, `cambus-server` (Tri-Plane + `Noise_IK` + `qWave` + wake/sleep) | Client LED turns OFF < 1s after closing app on Server; wakes `< 400 ms`; Wireshark confirms non-zero DSCP (`AC_VI`); glass-to-glass latency verified on GbE, Wi-Fi Direct, and Wi-Fi. |
| **Stage 3** | `IAMVideoProcAmp` / `IAMCameraControl` passthrough, tray UI, panic hotkey (`Ctrl+Alt+Backspace`), clean uninstaller | Brightness/exposure/zoom & `720p↔1080p` dynamic switches apply end-to-end cleanly; full install/uninstall leaves zero orphan COM keys/firewall rules. |
| **Stage 4 (Optional)** | WDK `cambus_ks.sys` kernel driver (`KSCATEGORY_VIDEO_CAMERA` for UWP/Store apps) | Tested with `testsigning` or EV Attestation Signing across Windows 10 UWP Camera app + 50× `taskkill /F` BSOD torture check. |
