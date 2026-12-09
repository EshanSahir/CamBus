# Verified Windows 10 Internals & Trap Research

Every architectural choice in CamBus rests on verified Windows 10 (`10.0.19045` / 1903+) system behavior rather than assumptions. Below are the specific traps that cause most remote-webcam projects to fail or suffer hidden latency, along with the exact fixes built into our specs.

---

## 1. Virtual Camera API Split on Windows 10
- **Finding:** Windows 11 introduced user-mode `MFCreateVirtualCamera`, **which does not exist on Windows 10**.
- **Consequence:** User-mode DirectShow filters (`CLSID_VideoInputDeviceCategory`) work in classic Win32 / Chromium / Electron desktop apps, **but are invisible inside AppContainer-sandboxed UWP apps** (e.g., Windows 10 Camera app, Store apps), which strictly enumerate Media Foundation / Windows Camera `FrameServer` (`CmFsSvc`) endpoints.
- **Solution:**
  1. **Primary Phase 1 driver (Zero `testsigning`, Zero Anti-Cheat Impact):** custom C++20 DirectShow COM filter (`cambus_dshow_x64.dll` + `cambus_dshow_x86.dll`) implementing `IKsPropertySet` (`PIN_CATEGORY_CAPTURE`), prioritizing `MEDIASUBTYPE_NV12` for Chromium/WebRTC, multi-app shared triple-buffer reading, and `IAMVideoProcAmp`/`IAMCameraControl` passthrough (`HKLM` for system-wide visibility or `HKCU` when unprivileged). Compiles immediately with existing `MSVC 14.44` + `WinSDK 10.0.26100.0`.
  2. **Optional Phase 2 kernel upgrade (for UWP Store apps):** custom WDM `AVStream` kernel minidriver (`cambus_ks.sys`) registered under `Class=Camera` (`{4D36E965-E325-11CE-BFC1-08002BE10318}`) and exposing `KSCATEGORY_VIDEO_CAMERA` (`{E5323777-F976-4f5b-9B55-B94699C46E44}`), `KSCATEGORY_VIDEO`, and `KSCATEGORY_CAPTURE`, plus `NV12` format support.

## 2. Kernel Driver Signing Reality on Windows 10
- **Finding:** Post-1809 Windows 10 x64 enforces Microsoft kernel-mode signing. Local self-signed root certificate injection **cannot** bypass kernel signing when Secure Boot is enabled; Azure Trusted Signing signs user-mode `.exe`/`.dll` files only and **cannot** submit kernel drivers to Hardware Dev Center. Public Secure-Boot-ON distribution requires an **EV Code Signing Certificate + Microsoft Partner Center Attestation Signing**.
- **Solution:**
  - Personal/development deployment on your two laptops uses automated local code-signing (`MakeCert`/`New-SelfSignedCertificate` + `.cat` + `SignTool`) with `bcdedit /set testsigning on` (Secure Boot toggled OFF once in BIOS on Server laptop).
  - Commercial/public graduation uses the exact same `.sys` + `.inf` packaged as `.cab` and attestation-signed via Partner Center (or SignPath + EV cert pipeline), while `cambus_dshow.dll` covers non-`testsigning` Win32/browser installs immediately.

## 3. User-Kernel Shared Memory BSOD Traps
- **Finding:** Sharing memory between a user-mode daemon (`cambus-server.exe`) and an `AVStream` driver (`cambus_ks.sys`) opened by `FrameServer` (`CmFsSvc`, Session 0 `LocalService`) fails or BSODs under naive patterns:
  - Pin `CCapturePin::Process()` runs in `FrameServer` or a kernel worker/DPC context—touching a `cambus-server.exe` user VA directly causes `PAGE_FAULT_IN_NONPAGED_AREA`.
  - Using pageable `ZwCreateSection` kernel views at `IRQL == DISPATCH_LEVEL` causes page-fault bugchecks if any page is paged out.
  - `MmMapLockedPagesSpecifyCache(UserMode)` **raises structured exceptions** instead of returning `NULL` on failure, requiring `__try/__except`.
  - Freeing/unmapping in `IRP_MJ_CLOSE` (arbitrary thread context) instead of `IRP_MJ_CLEANUP` (`PASSIVE_LEVEL` in the closing process context) corrupts page tables or causes use-after-free crashes on `taskkill /F`.
- **Solution:** Allocate non-contiguous, **physically resident locked pages** via **`MmAllocatePagesForMdlEx`**, map a kernel-resident system VA via **`MmGetSystemAddressForMdlSafe`**, map a user view into `cambus-server.exe` inside `IOCTL_CAMBUS_MAP_RING` wrapped in **`__try / __except`**, enforce **`PASSIVE_LEVEL`** pin execution (`KSPIN_FLAG_DO_NOT_INITIATE_PROCESSING` without `DISPATCH_LEVEL_PROCESSING`) triggered via `KsPinAttemptProcessing`, guard reads with **`EX_RUNDOWN_REF`**, and unmap strictly inside **`IRP_MJ_CLEANUP`** with double-fetch + bounds validation on every header field.

## 4. `IMFSourceReader` Hidden Latency & USB 2.0 Webcam Quirks
- **Finding:**
  - `MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING = TRUE` inserts software color converters / resizers that Microsoft explicitly warns are **not optimized for real-time low-latency playback**.
  - Built-in laptop webcams are almost universally wired to internal USB 2.0 buses (~35 MB/s usable). Most can only deliver 30/60 fps in **`MFVideoFormat_MJPG`** (dropping to 5–15 fps in uncompressed `YUY2`), and many halve FPS from 30 to 15 in dim rooms when `Auto Low Light Compensation` (`AUTO_EXPOSURE_PRIORITY`) is left on.
- **Solution:**
  - Query `IMFSourceReader::GetNativeMediaType` directly without `ENABLE_VIDEO_PROCESSING`.
  - Prefer native `NV12` → fallback to raw `MJPG` (decoded via explicit fast MFT/SIMD path) → fallback to `YUY2` (converted to `NV12` on GPU via `ID3D11VideoProcessorBlt`).
  - Explicitly clear `KSPROPERTY_CAMERACONTROL_AUTO_EXPOSURE_PRIORITY` (`0`) when Low-Latency FPS Lock is active.

## 5. Multi-GPU Laptop MFT Selection & Intra-Refresh Traps
- **Finding:**
  - On dual-GPU laptops (Intel iGPU + NVIDIA dGPU), `MFTEnumEx(MFT_ENUM_FLAG_HARDWARE)` does not guarantee all vendor MFTs honor `MFT_ENUM_ADAPTER_LUID`. Feeding an Intel D3D11 texture to an NVIDIA MFT silently bounces frames across CPU memory or fails with `MF_E_DXGI_DEVICE_NOT_INITIALIZED`.
  - Vendor MFTs vary in `CODECAPI_AVEncVideoGradualRefresh` (Intra-Refresh) support—some return `E_NOTIMPL`.
- **Solution:**
  - Enumerate `MFTEnum2` / `MFTEnumEx` and match `MFT_ENUM_ADAPTER_LUID` AND `MFT_ENUM_HARDWARE_VENDOR_ID_Attribute` (`VEN_8086` / `VEN_10DE` / `VEN_1002`), then verify `MFT_MESSAGE_SET_D3D_MANAGER` succeeds on the capture `ID3D11Device`.
  - Probe `ICodecAPI::IsSupported` for `CODECAPI_AVLowLatencyMode` (mandatory `0` B-frame path) and Intra-Refresh; if Intra-Refresh is `E_NOTIMPL`, automatically use short GOP / `CODECAPI_AVEncVideoForceKeyFrame` on `PLI`.

## 6. Windows 10 Silent DSCP Stripping (`qWave` / Non-Domain Trap)
- **Finding:** On non-domain Windows 10 machines (Home/Pro workgroup laptops), `QOSAddSocketToFlow` and `IP_TOS` DSCP markings are **silently stripped to `0` (`Best Effort`)** by Windows NLA/QoS enforcement unless overridden, AND `QOSAddSocketToFlow` fails silently if called before `bind()`.
- **Solution:**
  1. Always `bind()` the UDP socket *before* calling `QOSAddSocketToFlow(..., QOSTrafficTypeAudioVideo)`.
  2. During setup (`setup-signing-and-qos.ps1`), set `HKLM\SYSTEM\CurrentControlSet\Services\Tcpip\QoS\Do not use NLA = 1` + register `New-NetQoSPolicy -PolicyStore ActiveStore` + enable application DSCP override so Wi-Fi WMM `AC_VI` prioritization actually appears in IP headers.

## 7. Wi-Fi Direct Headless Pairing & Single-Radio Internet Drops
- **Finding:**
  - Standard `WiFiDirectDevice` connection attempts pop up an interactive Windows PIN/consent UI dialog that breaks automated background connection.
  - Wi-Fi Direct shares the physical Wi-Fi radio with normal Wi-Fi internet (`STA` mode). On cards without simultaneous P2P+STA concurrency (checkable via `netsh wlan show wirelesscapabilities`) or across different channels (MCC 2.4 GHz STA vs 5 GHz P2P), Wi-Fi Direct either kills Internet connectivity or induces 30–100 ms off-channel radio switching stalls.
- **Solution:**
  - Use **`WiFiDirectAdvertisementPublisher`** + **`DeviceInformation.Pairing.Custom.TryRegisterForAllInboundPairingRequests`** (`DevicePairingKinds.ConfirmOnly | ProvidePin`) for zero-popup headless pairing.
  - Query adapter concurrency capabilities first: automatically prefer Direct GbE → Existing 5 GHz LAN → Wi-Fi Direct P2P (matching STA band/channel when concurrent, and alerting/refusing auto-WFD if the radio would drop the user's active internet call!).
