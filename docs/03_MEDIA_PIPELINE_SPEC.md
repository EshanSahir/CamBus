# Client & Server Media Pipeline Specification

## 1. Client Side (`cambus-client`) — Capture & Low-Latency Encode

### Step 1: Physical Camera Probing & Low-Light FPS Lock
1. Enumerate video capture devices via `MFEnumDeviceSources` (`MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID`) and store symbolic link + friendly name.
2. On `EVT_WAKE_CAMERA(width, height, fps)`:
   - Create `IMFMediaSource` → wrap in `IMFSourceReader` (`MFCreateSourceReaderFromMediaSource`).
   - Query `IAMCameraControl` via `GetServiceForStream` / `QueryInterface`:
     - Set `CameraControl_Exposure` / `KSPROPERTY_CAMERACONTROL_AUTO_EXPOSURE_PRIORITY = 0` when `"Lock Smooth FPS"` is enabled (stops webcams from silently dropping `30 fps → 15 fps` in indoor lighting).
   - **CRITICAL:** Do **NOT** enable `MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING`! (Per Microsoft docs, it forces unoptimized software video processing and adds real-time latency.)

### Step 2: Native Stream Selection & Zero-Waste Format Conversion
Enumerate all `IMFSourceReader::GetNativeMediaType(0, idx)` entries and pick the lowest-overhead stream matching `(width, height, >= fps)` in priority order:

| Priority | Camera Native Subtype | Conversion Pipeline on Client | Why |
| :---: | :--- | :--- | :--- |
| **1 (Ideal)** | `MFVideoFormat_NV12` | **None** — pass `ID3D11Texture2D` / NV12 straight to Encoder MFT. | Zero conversion overhead, lowest latency. |
| **2 (Most USB 2.0 Webcams)** | `MFVideoFormat_MJPG` | Read raw `MJPG` packets directly (zero `ENABLE_VIDEO_PROCESSING`), decode via GPU vendor Hardware MJPG MFT (`MFT_ENUM_FLAG_HARDWARE`) if available or Windows inbox Microsoft MJPEG Decoder MFT (`MFVideoFormat_MJPG → NV12`) → upload/map to GPU `NV12` `ID3D11Texture2D`. | USB 2.0 laptop webcams usually restrict 720p30/1080p30 exclusively to `MJPG`. Explicit MJPG decode avoids graph-wide SW processing lag and adds zero third-party JPEG libraries. |
| **3 (Uncompressed Legacy)** | `MFVideoFormat_YUY2` | Upload `YUY2` staging texture → **GPU `ID3D11VideoProcessorBlt` (`YUY2 → NV12`)**. | Offloads color conversion to GPU shader/video engine (< 0.3 ms at 1080p), zero CPU conversion loop. |

### Step 3: Multi-GPU Safe Hardware Encoder (`IMFDXGIDeviceManager`)
On dual-GPU Windows 10 laptops (e.g., Intel iGPU + NVIDIA dGPU), enumerating hardware MFTs naively can bind an MFT on the wrong GPU, causing silent GPU→CPU→GPU copies or `MF_E_DXGI_DEVICE_NOT_INITIALIZED`.

1. **Create D3D11 Device with Video Support:**
   - `D3D11CreateDevice(..., D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT)` on the selected adapter (record `adapter_luid`).
   - Create `IMFDXGIDeviceManager` (`MFCreateDXGIDeviceManager`), call `ResetDevice`.
2. **Match MFT to Adapter LUID:**
   - Enumerate via `MFTEnum2` / `MFTEnumEx` (`MFT_CATEGORY_VIDEO_ENCODER`, `MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER`).
   - Filter by matching `MFT_ENUM_ADAPTER_LUID` (or `MFT_ENUM_HARDWARE_VENDOR_ID_Attribute`: `VEN_8086`, `VEN_10DE`, `VEN_1002` matching adapter vendor ID).
   - Send `MFT_MESSAGE_SET_D3D_MANAGER` (`ULONG_PTR(dxgiManager)`). If a vendor MFT rejects it, verify the next matching MFT or fall back cleanly.
3. **Mandatory Low-Latency `ICodecAPI` Configuration:**
   - `CODECAPI_AVLowLatencyMode = TRUE` (**Disables B-frames & lookahead delay; enforces 1-in-1-out frame emission**)
   - `CODECAPI_AVEncCommonRealTime = TRUE`
   - `CODECAPI_AVEncCommonRateControlMode = eAVEncCommonRateControlMode_CBR` (or `LowDelayVBR` with tight VBV buffer = `1–2 frames` max!)
   - `CODECAPI_AVEncMPVGOPSize`: Probe `CODECAPI_AVEncVideoGradualRefresh` (`IsSupported`).
     - If supported: enable cyclic **Intra-Refresh (GDR)** across ~10–15 frames (smooth bandwidth, zero Wi-Fi keyframe spikes!).
     - If `E_NOTIMPL`: set GOP = `2–3 seconds` and drive instant recovery via `CODECAPI_AVEncVideoForceKeyFrame = TRUE` whenever Server sends `PLI`.
4. **Software Fallback (Ultra-Old Hardware):**
   - If zero hardware H.264 MFT initializes, fall back gracefully to `CLSID_CMSH264EncoderMFT` with `CODECAPI_AVLowLatencyMode = TRUE` capped at `1280x720@30` (`2.5 Mbps`).

---

## 2. Server Side (`cambus-server`) — Hardware Decode & Stride-Safe Output

### Step 1: Zero-Delay Hardware Decode (`D3D11VA` MFT)
1. Instantiate hardware H.264 Decoder MFT (`MFTEnumEx(MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG_HARDWARE)`) bound via `IMFDXGIDeviceManager` (`D3D11_CREATE_DEVICE_VIDEO_SUPPORT`).
2. Set `CODECAPI_AVLowLatencyMode = TRUE` on the decoder MFT so it **never buffers future frames** waiting for B-frames (since Client emits zero B-frames).
3. Feed complete H.264 Annex-B Access Units (`SPS + PPS` always prepended to every `IDR` frame, including startup, resolution change, and `PLI` recovery) directly to `ProcessInput()`, and drain `ProcessOutput()` immediately.
4. **Resolution / Aspect-Ratio Mismatch Guard:** If `FrameServer` requests a mode before Client capabilities settle (or an app forces 4:3 on a 16:9 Client sensor), run a single GPU `ID3D11VideoProcessorBlt` scale/center-crop on Server so `cambus_ks.sys` always receives exact `(active_width, active_height)`.

### Step 2: GPU Staging Ring & `RowPitch != Width` De-Striding (Critical Anti-Corruption Fix!)
Hardware decoder output `ID3D11Texture2D` surfaces have `D3D11_BIND_DECODER` and **cannot be mapped directly by CPU**. Furthermore, GPU staging textures frequently pad row stride (`RowPitch`) to 64/128/256 bytes (e.g., `1280` px width may return `RowPitch = 1408` or `1536`).

1. Maintain a **2-texture `D3D11_USAGE_STAGING` (`D3D11_CPU_ACCESS_READ`) ring** matching `(width, height, DXGI_FORMAT_NV12)`:
   - Call `ID3D11DeviceContext::CopySubresourceRegion` from the decoder output texture/array-slice (`subresource_idx`) to staging texture `k`.
   - Map `MappedResource` (`pData`, `RowPitch`).
2. **Write Directly into `cambus_ks.sys` Triple-Buffer (`next_slot = (latest + 1) % 3`):**
   - **Fast Path (`RowPitch == width`):** Two single `memcpy` calls (Y plane `width * height`, UV plane `width * (height / 2)`).
   - **Padded Stride Path (`RowPitch > width`):** Row-by-row copy (`for y in 0..height` copying `width` bytes advancing source by `RowPitch`; `for y in 0..height/2` copying `width` bytes advancing source by `RowPitch`) so output in `cambus_ks.sys` always has **tight `stride == width`**.
   - *(If `cambus_ks.sys` currently has an app requesting `YUY2` instead of `NV12`, run a `D3D11VideoProcessorBlt` `NV12 -> YUY2` on GPU before staging so CPU stays idle!)*
3. Set `meta[next_slot]` fields, issue a release memory barrier (`std::sync::atomic::fence(Release)`), then atomically publish `InterlockedExchange(&header->latest_slot, next_slot)` and increment `frame_counter`.

---

## 3. Adaptive Bitrate & Dynamic Resolution Switching

- **Bitrate Telemetry Loop (Every `200 ms`):** Server sends `(pkt_loss_pct, rtt_ms, jitter_ms, fec_recovered_pct)`.
  - **Loss `> 2%` or RTT spike `> 2× baseline`:** Multiplicative decrease (`bitrate *= 0.75`, min `1.0 Mbps`) + increase FEC parity (`K: 8→6`).
  - **Loss `== 0%` for `2s`:** Additive increase (`bitrate += 500 kbps`, max `20 Mbps` on GbE / `10 Mbps` on Wi-Fi).
  - **Zero Camera Reset:** Changing encoder bitrate via `CODECAPI_AVEncCommonMeanBitRate` never touches output `(W, H)` in `cambus_ks.sys`, so Zoom/Discord/Chrome never flicker or drop the webcam!
- **App-Requested Resolution Switch:** When `cambus_ks.sys` invokes `DispatchSetFormat` (e.g., `720p30 → 1080p30`), Server sends `CMD_SET_FORMAT(W, H, FPS)` to Client, Client reconfigures `IMFSourceReader` + Encoder MFT seamlessly, and Server swaps its staging ring on arrival of the first decoded `1080p` frame matching the new header dimensions.
