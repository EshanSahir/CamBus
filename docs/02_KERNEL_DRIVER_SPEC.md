# Virtual Camera Output Specification (`cambus_dshow` Primary + `cambus_ks` Optional Kernel Upgrade)

> **Phase 1 Primary Output:** **`cambus_dshow_x64.dll` + `cambus_dshow_x86.dll`** — 100% custom C++20 DirectShow COM Source Filter running on **stock Windows 10 (Secure Boot ON, zero `testsigning`, zero anti-cheat impact, zero WDK install needed)**. Covers Chrome, Edge, Discord, Zoom, Google Meet, and OBS.
> **Phase 2 / Optional UWP Upgrade:** **`cambus_ks.sys`** — 100% custom WDM `AVStream` kernel minidriver (for Windows Store/UWP Camera app support when `testsigning` or EV Attestation Signing is enabled).

---

## Part A — Primary Phase 1 Output: `cambus_dshow.dll` (x64 + x86)

### 1. Required COM Interfaces & Chromium/Discord Discovery Rules
Most custom DirectShow filters fail silently in Chrome/Discord because they miss `PIN_CATEGORY_CAPTURE` or put `RGB24` first:
- **Implemented Interfaces:**
  - Filter: `IBaseFilter`, `IPersist`, `IAMFilterMiscFlags` (returns `AM_FILTER_MISC_FLAGS_IS_SOURCE`), **`IAMVideoProcAmp`**, **`IAMCameraControl`**.
  - Output Pin: `IPin`, `IAMStreamConfig`, **`IKsPropertySet`**, `IAMDroppedFrames`, `IQualityControl`.
- **Mandatory `IKsPropertySet` Support (`PIN_CATEGORY_CAPTURE`):**
  - Chromium's `video_capture_device_win.cc` calls `ICaptureGraphBuilder2::FindInterface(&PIN_CATEGORY_CAPTURE, &MEDIATYPE_Video, ...)`.
  - Our pin responds to `KSPROPSETID_Pin` / `AMPROPERTY_PIN_CATEGORY` (`Get` and `QuerySupported`) by returning **`PIN_CATEGORY_CAPTURE`** (`{FB6C4281-0353-11d1-905F-0000C0CC16BA}`), and safely handles/stubs unknown `IKsPropertySet` queries without crashing.
- **Media Type Priority Order (`CEnumMediaTypes` & `IAMStreamConfig::GetStreamCaps`):**
  1. **`MEDIASUBTYPE_NV12`** (`FOURCC '21VN'`, `biBitCount = 12`, `biHeight = +H` top-down) — Chromium/WebRTC's native hardware encoder format; eliminates CPU RGB↔YUV conversion.
  2. **`MEDIASUBTYPE_YUY2`** (`FOURCC '2YUY'`, `biBitCount = 16`, `biHeight = +H`) — universal fallback for older desktop video apps.
  3. **`MEDIASUBTYPE_RGB24`** (listed *last* only for legacy tools that reject YUV).
- **Zero-Conflict Format Delivery:** Each `cambus_dshow` pin instance reads the `NV12` triple-buffer from `Local\CamBusRing`. If a specific legacy app forces `YUY2` or `RGB24`, that pin converts `NV12 → YUY2/RGB24` cleanly in SIMD on read (or requests GPU `YUY2` slot if Server enables it) without touching Chrome/Discord's zero-copy `NV12` path.

### 2. Multi-App Concurrent Sharing, Demand-Driven Wake & `IReferenceClock` Pacing
- **Multi-App Sharing:** Because `cambus_dshow.dll` maps `Local\CamBusRing` **read-only** (except an atomic consumer slot/refcount page `Local\CamBusCtrl`), Chrome, Discord, Zoom, and OBS can all open `CamBus Virtual Camera` simultaneously with zero exclusive lock errors.
- **Demand-Driven Hardware Wake (`active_consumers`):**
  - Pin transition `Pause/Run` atomically increments `active_consumers` (`InterlockedIncrement`) and signals a named Win32 Event (`Local\CamBusWakeEvent`) → `cambus-server.exe` sends `CMD_WAKE_CAMERA` to Client laptop.
  - While waiting ~150–300 ms for frame #1, pin delivers a crisp built-in `"Connecting Remote Camera..."` `NV12` frame so browsers never fail `getUserMedia()`!
  - Pin transition `Stop` / destructor atomically decrements `active_consumers` → when `0`, Client closes `IMFMediaSource` (webcam LED turns **OFF**).
- **`IReferenceClock` Frame Pacing:** Worker loop paces delivery via `IReferenceClock::AdvisePeriodic` (or high-res waitable timer `CREATE_WAITABLE_TIMER_HIGH_RESOLUTION`) stamping `IMediaSample::SetTime(&rtStart, &rtStop)` strictly from **Server's local graph clock** (`0` cross-laptop clock drift, `0` busy-wait CPU spin).

### 3. Bitness & Registry Rules (`x64` + `x86`)
- Build **both** `cambus_dshow_x64.dll` and `cambus_dshow_x86.dll` with `MSVC` (auto-discovered via `vswhere.exe` by `scripts\build-dshow.ps1`).
- Register under `CLSID_VideoInputDeviceCategory` (`{860BB310-5D01-11d0-BD3B-00A0C911CE86}`) in **`HKLM`** (via 1-time elevated setup) so 64-bit apps (`Chrome`, `Edge`, `Discord`, `OBS`) and 32-bit apps both see `"CamBus Virtual Camera"` consistently (or `HKCU` for unprivileged user-only installs when apps run non-elevated).

---

## Part B — Optional Phase 2 Kernel Driver: `cambus_ks.sys` (WDM AVStream for UWP / Store Apps)

### 1. Driver Identity & INF Registration (FrameServer / UWP Compliance)
- **Architecture:** Pin-centric WDM AVStream minidriver (`ks.sys` + `avstream` C++ architecture modeled cleanly after Microsoft's `AvsCamera` / `avshws` Universal patterns).
- **INF Setup Class:**
  - `Class = Camera`
  - `ClassGuid = {4D36E965-E325-11CE-BFC1-08002BE10318}`
- **Required Device Interface Registrations:**
  - `KSCATEGORY_CAPTURE` (`{65E8773D-8F56-11D0-A3B9-00A0C9223196}`)
  - `KSCATEGORY_VIDEO` (`{6994AD05-93EF-11D0-A3CC-00A0C9223196}`)
  - `KSCATEGORY_VIDEO_CAMERA` (`{E5323777-F976-4f5b-9B55-B94699C46E44}`) — **Mandatory for Win10 `FrameServer` (`CmFsSvc`) & UWP `MediaCapture`.**
- **Device Friendly Name:** `CamBus Virtual Camera` (enumerated uniformly across Chrome, Edge, Discord, Zoom, OBS, Teams, and Windows 10 Camera UWP app).

### 2. Supported Pin Data Ranges (`KS_DATARANGE_VIDEO`)
- **Primary Native Format:** `MEDIASUBTYPE_NV12` (`FOURCC '21VN'`, `0x3231564E`)
  - `biBitCount = 12`
  - `biWidth = W`, **`biHeight = +H` (strictly positive for YUV/NV12; top-down)**
  - `biSizeImage = W * H * 3 / 2` (for even `W`, `H`)
  - **Why NV12 first:** Matches `D3D11VA` decoder output directly and satisfies `FrameServer`/WinRT `MediaCapture` hardware pipelines without CPU `YUY2 ↔ NV12` conversion.
- **Secondary Compatibility Format:** `MEDIASUBTYPE_YUY2` (`biBitCount = 16`, `biSizeImage = W * H * 2`) converted inside `cambus-server` only if an old legacy DirectShow client forces `YUY2` and refuses `NV12`.
- **Dynamic Mode Filtering (`CCapturePin::IntersectHandler`):**
  - `KS_VIDEO_STREAM_CONFIG_CAPS` declares discrete/range capability bounds (`320x240` up to `1920x1080` / `3840x2160` @ up to `60 fps`).
  - `CCapturePin::IntersectHandler` (`PFNKSINTERSECTHANDLEREX`) queries the active Client Capability Table stored in the driver's shared control page: if Client's physical webcam only supports `[1280x720@30, 640x480@30]`, `IntersectHandler` intersects against those real modes so apps see true sensor aspect ratios & frame rates.
  - On format change (`DispatchSetFormat`), driver updates `active_width`, `active_height`, `active_fps` and signals `CAMBUS_EVT_FORMAT_CHANGED` to `cambus-server.exe`.

### 3. BSOD-Safe Shared Memory ABI (`MmAllocatePagesForMdlEx` + `EX_RUNDOWN_REF`)

Never pass raw user-mode `VirtualAlloc` pointers into `CCapturePin::Process()`, and never rely on pageable sections if DPC timers interact with the ring. Instead, `cambus_ks.sys` allocates and owns physically resident non-paged pages via MDL:

#### Control Device Object & MDL Allocation / Dual Mapping
1. Alongside the KS filter factory, `cambus_ks.sys` creates a restricted Control Interface (`\\.\CamBusCtrl`, ACL restricted via `IoCreateDeviceSecure` / SDDL `D:P(A;;GA;;;SY)(A;;GA;;;BA)` or authenticated local service + interactive admin SID).
2. `cambus-server.exe` opens `\\.\CamBusCtrl` and calls `IOCTL_CAMBUS_MAP_RING` (executed at `PASSIVE_LEVEL` inside `cambus-server.exe` context):
   - Driver allocates physically resident pages (even non-contiguous, eliminating large contiguous pool failures) via **`MmAllocatePagesForMdlEx`** sized for `4096`-byte header + 3 page-aligned `1080p NV12` slots (**~9.4 MB** total).
   - Driver maps those locked pages into **Kernel System Space** using **`MmGetSystemAddressForMdlSafe(Mdl, NormalPagePriority)`** (returns `NULL` cleanly instead of bugchecking on PTE exhaustion).
   - Driver maps the exact same physical pages into **`cambus-server.exe` User Space** inside an explicit **`__try / __except (EXCEPTION_EXECUTE_HANDLER)`** block via **`MmMapLockedPagesSpecifyCache(Mdl, UserMode, MmCached, NULL, FALSE, NormalPagePriority)`** (since `UserMode` mapping raises exceptions rather than returning `NULL`).
   - Driver initializes `EX_RUNDOWN_REF RingRundown` (`ExInitializeRundownProtection`), stores the owning `PEPROCESS` / `PFILE_OBJECT` + `user_va`, and sets `g_ServerConnected = 1`.

#### Lock-Free Triple-Buffer Memory Layout (64-Byte Cache-Line Aligned)
```c
#define CAMBUS_SHM_MAGIC 0x434D4253u // "CMBS"
#define CAMBUS_SLOTS     3

typedef struct _CAMBUS_SLOT_META {
    uint32_t        width;
    uint32_t        height;
    uint32_t        fourcc;       // '21VN' (NV12) or '2YUY' (YUY2)
    uint32_t        stride;       // Tight byte stride == width for NV12
    uint32_t        payload_bytes;// Exact validated byte count
    uint64_t        client_pts_us;// Telemetry only (NEVER passed directly as KS timestamp)
    uint8_t         _pad[36];
} CAMBUS_SLOT_META;

typedef struct _CAMBUS_SHM_HEADER {
    uint32_t        magic;
    uint32_t        version;
    uint32_t        max_slot_bytes;
    volatile LONG   latest_slot;  // 0, 1, or 2 — updated via InterlockedExchange AFTER slot write completes
    volatile LONG   frame_counter;// Monotonic increment per published frame
    volatile LONG   server_alive; // Heartbeat / connection flag
    uint8_t         _pad[40];
    CAMBUS_SLOT_META meta[CAMBUS_SLOTS];
} CAMBUS_SHM_HEADER;
// Followed at offset 4096 by: Slot[0], Slot[1], Slot[2] (each max_slot_bytes, page-aligned)
```

#### Pin Processing IRQL, `KsPinAttemptProcessing`, Clock Normalization & Anti-TOCTOU Validation
1. **Manual `PASSIVE_LEVEL` Pin Scheduling:**
   - Pin descriptor sets **`KSPIN_FLAG_DO_NOT_INITIATE_PROCESSING`** and omits `KSPIN_FLAG_DISPATCH_LEVEL_PROCESSING`, guaranteeing `CCapturePin::Process()` always executes safely at **`PASSIVE_LEVEL`**.
   - **Zero-Wait Live Trigger:** When `cambus-server.exe` publishes a new frame, it triggers `IOCTL_CAMBUS_NOTIFY_FRAME` (fast-path), which calls **`KsPinAttemptProcessing(Pin, TRUE)`** immediately for minimum latency.
   - **Failsafe Timer:** A `KTIMER` DPC fires at `1000 / active_fps` ms *only* if no live frame arrived within the frame interval, calling `KsPinAttemptProcessing(Pin, TRUE)` (AVStream automatically defers DPC triggers safely to `PASSIVE_LEVEL`) so `FrameServer` gets deterministic `"Connecting..."` / `"Reconnecting..."` NV12 frames and never hangs.
2. **Inside `CCapturePin::Process()`:**
   - Acquire `ExAcquireRundownProtection(&RingRundown)`. If `FALSE` or `g_ServerConnected == 0` or `frame_counter == 0`: write deterministic built-in NV12 `"Waiting / Reconnecting..."` frame into the leading-edge `KSSTREAM_POINTER`.
   - Read `slot = (ULONG)ReadAcquire(&header->latest_slot) % CAMBUS_SLOTS`.
   - **Anti-TOCTOU Local Stack Validation:** Copy `meta = header->meta[slot]` onto the **kernel stack** with a read barrier (`MemoryBarrier()`). Verify `meta.width == active_width`, `meta.height == active_height`, `meta.payload_bytes <= g_MaxSlotBytes`, and `meta.payload_bytes <= stream_ptr->OffsetOut.Remaining`.
   - `RtlCopyMemory(stream_ptr->OffsetOut.Data, kernel_slot_base, meta.payload_bytes)`.
   - **Server Clock Normalization (Fixes Cross-Laptop Clock Skew):** Stamp `KSSTREAM_HEADER.PresentationTime.Time` strictly from **Server's own local `IKsReferenceClock` / `KeQueryPerformanceCounter`** (`100 ns` units), **never** using Client's `client_pts_us` directly (preventing black-screen timestamp discontinuities in `FrameServer`/Chrome).
   - Unlock & advance via `KsStreamPointerAdvanceOffsetsAndUnlock` / `KsStreamPointerDelete`, then `ExReleaseRundownProtection(&RingRundown)`.

#### Crash-Proof Teardown (`IRP_MJ_CLEANUP` + `IRP_MJ_CLOSE`)
If `cambus-server.exe` crashes or is killed via `taskkill /F`:
1. Windows guarantees **`IRP_MJ_CLEANUP`** runs at **`PASSIVE_LEVEL` in the exact closing `cambus-server.exe` process context**.
2. Driver atomically sets `g_ServerConnected = 0`.
3. Driver calls **`ExWaitForRundownProtectionRelease(&RingRundown)`** so any in-flight `CCapturePin::Process()` completes safely.
4. Driver calls **`MmUnmapLockedPages(user_va, Mdl)`** safely while still inside the owning process context.
5. When `IRP_MJ_CLOSE` fires later (or on driver unload), driver frees kernel system mapping and calls `MmFreePagesFromMdl(Mdl)` + `ExFreePool(Mdl)`. **Result: 0 dangling page tables, 0 BSODs; active Zoom/Discord call smoothly displays `"Reconnecting..."` until `cambus-server.exe` restarts.**

### 4. Demand-Driven Wake/Sleep & `KSPROPERTY` Tunnel
- **Pin State Hooks:**
  - `CCapturePin::SetDeviceState(To = KSSTATE_RUN, From != KSSTATE_RUN)`: Signals `IOCTL_CAMBUS_WAIT_CONTROL_EVENT` with `EVT_WAKE_CAMERA (width, height, fps)`. Immediately drives a `KTIMER` / DPC timer at `1000 / fps` ms so `CCapturePin::Process()` outputs placeholder NV12 frames cleanly until frame #1 arrives from the Client laptop.
  - `CCapturePin::SetDeviceState(To = KSSTATE_STOP)`: Signals `EVT_SLEEP_CAMERA` → Client closes physical `IMFMediaSource` (webcam LED turns OFF).
- **Two-Way Hardware Property Passthrough:**
  - Pin/Filter automation tables implement `KSPROPSETID_VIDCAP_VIDEOPROCAMP` (Brightness, Contrast, Hue, Saturation, Sharpness, White Balance) and `KSPROPSETID_VIDCAP_CAMERACONTROL` (Exposure, Focus, Zoom).
  - `Set`/`Get` handlers cache defaults locally and forward `EVT_SET_PROP` / `EVT_GET_PROP` to `cambus-server.exe` → Client's `IAMVideoProcAmp` / `IAMCameraControl`.

### 5. Duplicate Camera Prevention (When `cambus_ks.sys` Is Enabled)
- **Duplicate Prevention Rule:** Whenever `cambus_ks.sys` is installed and active (Phase 2 or attested build), `cambus_dshow.dll` is automatically unregistered—because Windows `ksproxy.ax` already exposes `cambus_ks.sys` to DirectShow apps automatically. That guarantees apps always see **one** clean `"CamBus Virtual Camera"`.
