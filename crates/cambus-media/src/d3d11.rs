use crate::{classify_hresult, win_err, MediaError, Nv12Frame, Result, Yuy2Frame};
use windows::Win32::Foundation::{BOOL, LUID, RECT};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_DRIVER_TYPE_WARP,
    D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Resource,
    ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor,
    ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
    ID3D11VideoProcessorOutputView, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CPU_ACCESS_WRITE,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_MAP_WRITE, D3D11_SDK_VERSION,
    D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_STAGING, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_NV12, DXGI_FORMAT_YUY2, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1,
    DXGI_ADAPTER_FLAG_SOFTWARE,
};
use windows::Win32::Media::MediaFoundation::{IMFDXGIDeviceManager, MFCreateDXGIDeviceManager};
use windows::core::Interface;

/// Adapter Locally Unique Identifier matching Windows `LUID` (`MFT_ENUM_ADAPTER_LUID`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AdapterLuid {
    pub low_part: u32,
    pub high_part: i32,
}

impl AdapterLuid {
    pub fn from_win32(luid: LUID) -> Self {
        Self {
            low_part: luid.LowPart,
            high_part: luid.HighPart,
        }
    }

    /// Packed 64-bit representation matching `IMFAttributes::GetUINT64(MFT_ENUM_ADAPTER_LUID)`.
    pub fn as_u64(self) -> u64 {
        ((self.high_part as u32 as u64) << 32) | (self.low_part as u64)
    }
}

/// Enumerated DXGI adapter metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdapterInfo {
    pub index: u32,
    pub description: String,
    pub vendor_id: u32,
    pub device_id: u32,
    pub luid: AdapterLuid,
    pub is_software: bool,
}

impl AdapterInfo {
    /// PCI vendor string used by `MFT_ENUM_HARDWARE_VENDOR_ID_Attribute`, e.g. `"VEN_8086"`.
    pub fn vendor_id_attr(&self) -> String {
        format!("VEN_{:04X}", self.vendor_id)
    }
}

/// Enumerate all DXGI adapters visible on this system.
pub fn enumerate_dxgi_adapters() -> Result<Vec<AdapterInfo>> {
    let factory: IDXGIFactory1 =
        unsafe { CreateDXGIFactory1() }.map_err(|e| win_err("CreateDXGIFactory1", e))?;

    let mut adapters = Vec::new();
    let mut idx = 0u32;
    loop {
        let adapter: IDXGIAdapter1 = match unsafe { factory.EnumAdapters1(idx) } {
            Ok(a) => a,
            Err(_) => break,
        };
        if let Ok(desc) = unsafe { adapter.GetDesc1() } {
            let nul = desc
                .Description
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(desc.Description.len());
            let description = String::from_utf16_lossy(&desc.Description[..nul]);
            let is_software = (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0;
            adapters.push(AdapterInfo {
                index: idx,
                description,
                vendor_id: desc.VendorId,
                device_id: desc.DeviceId,
                luid: AdapterLuid::from_win32(desc.AdapterLuid),
                is_software,
            });
        }
        idx += 1;
    }
    Ok(adapters)
}

/// Shared D3D11 device + immediate context + `IMFDXGIDeviceManager` bound to a specific adapter LUID.
#[derive(Clone)]
pub struct D3d11Context {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    dxgi_manager: IMFDXGIDeviceManager,
    reset_token: u32,
    adapter: AdapterInfo,
}

impl D3d11Context {
    /// Create a D3D11 device with `D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT`
    /// on the preferred hardware adapter (index `0`, or first non-software adapter; falls back to WARP
    /// only if no hardware adapter can be created).
    pub fn new_default() -> Result<Self> {
        let adapters = enumerate_dxgi_adapters().unwrap_or_default();
        if let Some(hw) = adapters.iter().find(|a| !a.is_software) {
            if let Ok(ctx) = Self::on_adapter_index(hw.index) {
                return Ok(ctx);
            }
        }
        Self::new_warp()
    }

    /// Create a D3D11 device bound to a specific DXGI adapter index (`0`, `1`, ...).
    pub fn on_adapter_index(adapter_index: u32) -> Result<Self> {
        let factory: IDXGIFactory1 =
            unsafe { CreateDXGIFactory1() }.map_err(|e| win_err("CreateDXGIFactory1", e))?;
        let adapter1: IDXGIAdapter1 = unsafe { factory.EnumAdapters1(adapter_index) }
            .map_err(|e| win_err("EnumAdapters1", e))?;
        let adapter_base: IDXGIAdapter = adapter1
            .cast()
            .map_err(|e| win_err("IDXGIAdapter1::cast", e))?;

        let flags = D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT;
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut chosen_level = D3D_FEATURE_LEVEL::default();
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;

        unsafe {
            D3D11CreateDevice(
                &adapter_base,
                D3D_DRIVER_TYPE_UNKNOWN,
                None,
                flags,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                Some(&mut chosen_level),
                Some(&mut context),
            )
        }
        .map_err(|e| win_err("D3D11CreateDevice(adapter)", e))?;

        let device = device.ok_or_else(|| {
            MediaError::InvalidArgument("D3D11CreateDevice returned null device".into())
        })?;
        let context = context.ok_or_else(|| {
            MediaError::InvalidArgument("D3D11CreateDevice returned null context".into())
        })?;

        Self::finish_init(device, context, Some(adapter_index))
    }

    /// Create a D3D11 WARP software device (useful in headless CI without GPU drivers).
    pub fn new_warp() -> Result<Self> {
        let flags = D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT;
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;

        let res = unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                None,
                flags,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        };

        if res.is_err() {
            unsafe {
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_WARP,
                    None,
                    flags,
                    Some(&levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
            }
            .map_err(|e| win_err("D3D11CreateDevice(WARP)", e))?;
        }

        let device = device.ok_or_else(|| {
            MediaError::InvalidArgument("D3D11CreateDevice returned null device".into())
        })?;
        let context = context.ok_or_else(|| {
            MediaError::InvalidArgument("D3D11CreateDevice returned null context".into())
        })?;

        Self::finish_init(device, context, None)
    }

    fn finish_init(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        known_index: Option<u32>,
    ) -> Result<Self> {
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }

        let dxgi_dev: IDXGIDevice = device
            .cast()
            .map_err(|e| win_err("ID3D11Device::cast::<IDXGIDevice>", e))?;
        let dxgi_adapter: IDXGIAdapter = unsafe { dxgi_dev.GetAdapter() }
            .map_err(|e| win_err("IDXGIDevice::GetAdapter", e))?;
        let desc = unsafe { dxgi_adapter.GetDesc() }
            .map_err(|e| win_err("IDXGIAdapter::GetDesc", e))?;

        let nul = desc
            .Description
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(desc.Description.len());
        let description = String::from_utf16_lossy(&desc.Description[..nul]);

        let adapter = AdapterInfo {
            index: known_index.unwrap_or(0),
            description,
            vendor_id: desc.VendorId,
            device_id: desc.DeviceId,
            luid: AdapterLuid::from_win32(desc.AdapterLuid),
            is_software: desc.VendorId == 0x1414,
        };

        let mut reset_token = 0u32;
        let mut dxgi_manager: Option<IMFDXGIDeviceManager> = None;
        unsafe { MFCreateDXGIDeviceManager(&mut reset_token, &mut dxgi_manager) }
            .map_err(|e| win_err("MFCreateDXGIDeviceManager", e))?;
        let dxgi_manager = dxgi_manager.ok_or_else(|| {
            MediaError::InvalidArgument("MFCreateDXGIDeviceManager returned null".into())
        })?;

        unsafe { dxgi_manager.ResetDevice(&device, reset_token) }
            .map_err(|e| win_err("IMFDXGIDeviceManager::ResetDevice", e))?;

        Ok(Self {
            device,
            context,
            dxgi_manager,
            reset_token,
            adapter,
        })
    }

    pub fn device(&self) -> &ID3D11Device {
        &self.device
    }

    pub fn immediate_context(&self) -> &ID3D11DeviceContext {
        &self.context
    }

    pub fn dxgi_manager(&self) -> &IMFDXGIDeviceManager {
        &self.dxgi_manager
    }

    pub fn reset_token(&self) -> u32 {
        self.reset_token
    }

    pub fn adapter(&self) -> &AdapterInfo {
        &self.adapter
    }

    pub fn adapter_luid(&self) -> AdapterLuid {
        self.adapter.luid
    }

    pub fn vendor_id(&self) -> u32 {
        self.adapter.vendor_id
    }

    /// Check `ID3D11Device::GetDeviceRemovedReason` — returns `Some(hresult)` if the GPU
    /// suffered a TDR reset or device removal.
    pub fn device_removed_reason(&self) -> Option<i32> {
        match unsafe { self.device.GetDeviceRemovedReason() } {
            Ok(()) => None,
            Err(e) => Some(e.code().0),
        }
    }

    /// Returns `true` if the underlying `ID3D11Device` is in a removed/hung/reset state.
    pub fn is_device_lost(&self) -> bool {
        self.device_removed_reason().is_some()
    }

    /// Classify a Windows error while also inspecting `GetDeviceRemovedReason()` on this device.
    pub fn classify_error(&self, context: &'static str, err: windows::core::Error) -> MediaError {
        classify_hresult(context, err, self.device_removed_reason())
    }

    /// Rebuild this `D3d11Context` (fresh `ID3D11Device`, `ID3D11DeviceContext`, and
    /// `IMFDXGIDeviceManager`) after a GPU TDR / device removal or sleep/resume transition.
    pub fn rebuild(&mut self) -> Result<()> {
        let rebuilt = if self.adapter.is_software {
            Self::new_warp()?
        } else {
            Self::on_adapter_index(self.adapter.index).or_else(|_| Self::new_default())?
        };
        *self = rebuilt;
        Ok(())
    }

    /// Create a GPU-default `ID3D11Texture2D` suitable for MFTs and `VideoProcessorBlt`.
    pub fn create_default_texture(
        &self,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
        bind_flags: u32,
    ) -> Result<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: bind_flags,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut tex: Option<ID3D11Texture2D> = None;
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut tex)) }
            .map_err(|e| self.classify_error("CreateTexture2D(default)", e))?;
        tex.ok_or_else(|| MediaError::InvalidArgument("CreateTexture2D returned null".into()))
    }

    /// Create a CPU-readable or CPU-writable `D3D11_USAGE_STAGING` texture.
    pub fn create_staging_texture(
        &self,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
        cpu_access_flags: u32,
    ) -> Result<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: cpu_access_flags,
            MiscFlags: 0,
        };
        let mut tex: Option<ID3D11Texture2D> = None;
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut tex)) }
            .map_err(|e| self.classify_error("CreateTexture2D(staging)", e))?;
        tex.ok_or_else(|| MediaError::InvalidArgument("CreateTexture2D returned null".into()))
    }

    /// Upload a tightly packed CPU [`Nv12Frame`] to a GPU-default `DXGI_FORMAT_NV12` texture.
    pub fn upload_nv12(&self, frame: &Nv12Frame) -> Result<ID3D11Texture2D> {
        let expected = Nv12Frame::expected_bytes(frame.width, frame.height);
        if frame.data.len() < expected {
            return Err(MediaError::BufferTooSmall {
                expected,
                actual: frame.data.len(),
            });
        }

        let staging = self.create_staging_texture(
            frame.width,
            frame.height,
            DXGI_FORMAT_NV12,
            D3D11_CPU_ACCESS_WRITE.0 as u32,
        )?;
        let gpu = self.create_default_texture(
            frame.width,
            frame.height,
            DXGI_FORMAT_NV12,
            D3D11_BIND_RENDER_TARGET.0 as u32 | D3D11_BIND_SHADER_RESOURCE.0 as u32,
        )?;

        unsafe {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&staging, 0, D3D11_MAP_WRITE, 0, Some(&mut mapped))
                .map_err(|e| self.classify_error("Map(NV12 staging write)", e))?;

            let pitch = mapped.RowPitch as usize;
            let w = frame.width as usize;
            let h = frame.height as usize;
            let dst_ptr = mapped.pData as *mut u8;

            for y in 0..h {
                let src_row = &frame.data[y * w..(y + 1) * w];
                std::ptr::copy_nonoverlapping(src_row.as_ptr(), dst_ptr.add(y * pitch), w);
            }
            let uv_src_base = w * h;
            let uv_dst_base = h * pitch;
            for y in 0..(h / 2) {
                let src_row = &frame.data[uv_src_base + y * w..uv_src_base + (y + 1) * w];
                std::ptr::copy_nonoverlapping(
                    src_row.as_ptr(),
                    dst_ptr.add(uv_dst_base + y * pitch),
                    w,
                );
            }

            self.context.Unmap(&staging, 0);
            self.context.CopyResource(&gpu, &staging);
        }

        Ok(gpu)
    }

    /// Upload a packed [`Yuy2Frame`] (`stride == width * 2`) to a GPU-default `DXGI_FORMAT_YUY2` texture.
    pub fn upload_yuy2(&self, frame: &Yuy2Frame) -> Result<ID3D11Texture2D> {
        let row_bytes = (frame.width as usize) * 2;
        let expected = row_bytes * (frame.height as usize);
        if frame.data.len() < expected {
            return Err(MediaError::BufferTooSmall {
                expected,
                actual: frame.data.len(),
            });
        }

        let staging = self.create_staging_texture(
            frame.width,
            frame.height,
            DXGI_FORMAT_YUY2,
            D3D11_CPU_ACCESS_WRITE.0 as u32,
        )?;
        let gpu = self.create_default_texture(
            frame.width,
            frame.height,
            DXGI_FORMAT_YUY2,
            0,
        )?;

        unsafe {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&staging, 0, D3D11_MAP_WRITE, 0, Some(&mut mapped))
                .map_err(|e| self.classify_error("Map(YUY2 staging write)", e))?;

            let pitch = mapped.RowPitch as usize;
            let h = frame.height as usize;
            let dst_ptr = mapped.pData as *mut u8;
            for y in 0..h {
                let src_row = &frame.data[y * row_bytes..(y + 1) * row_bytes];
                std::ptr::copy_nonoverlapping(src_row.as_ptr(), dst_ptr.add(y * pitch), row_bytes);
            }

            self.context.Unmap(&staging, 0);
            self.context.CopyResource(&gpu, &staging);
        }

        Ok(gpu)
    }
}

/// GPU `ID3D11VideoProcessorBlt` converter for:
/// - `YUY2 -> NV12` (Client legacy uncompressed fallback, < 0.3 ms)
/// - `NV12 -> YUY2` (Server legacy DirectShow output)
/// - `NV12 (src_w x src_h) -> NV12 (dst_w x dst_h)` center-crop / scale guard
pub struct D3d11VideoConverter {
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: Option<ID3D11VideoProcessorEnumerator>,
    processor: Option<ID3D11VideoProcessor>,
    cached_dims: (u32, u32, u32, u32),
}

impl D3d11VideoConverter {
    pub fn new(ctx: &D3d11Context) -> Result<Self> {
        let video_device: ID3D11VideoDevice = ctx
            .device()
            .cast()
            .map_err(|e| win_err("ID3D11Device::cast::<ID3D11VideoDevice>", e))?;
        let video_context: ID3D11VideoContext = ctx
            .immediate_context()
            .cast()
            .map_err(|e| win_err("ID3D11DeviceContext::cast::<ID3D11VideoContext>", e))?;

        Ok(Self {
            video_device,
            video_context,
            enumerator: None,
            processor: None,
            cached_dims: (0, 0, 0, 0),
        })
    }

    /// Rebind this `D3d11VideoConverter` onto a newly rebuilt `D3d11Context` after GPU TDR.
    pub fn reset(&mut self, ctx: &D3d11Context) -> Result<()> {
        *self = Self::new(ctx)?;
        Ok(())
    }

    fn ensure_processor(&mut self, src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> Result<()> {
        if self.cached_dims == (src_w, src_h, dst_w, dst_h)
            && self.enumerator.is_some()
            && self.processor.is_some()
        {
            return Ok(());
        }

        let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL {
                Numerator: 30,
                Denominator: 1,
            },
            InputWidth: src_w,
            InputHeight: src_h,
            OutputFrameRate: DXGI_RATIONAL {
                Numerator: 30,
                Denominator: 1,
            },
            OutputWidth: dst_w,
            OutputHeight: dst_h,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };

        let enumerator = unsafe { self.video_device.CreateVideoProcessorEnumerator(&content_desc) }
            .map_err(|e| win_err("CreateVideoProcessorEnumerator", e))?;
        let processor = unsafe { self.video_device.CreateVideoProcessor(&enumerator, 0) }
            .map_err(|e| win_err("CreateVideoProcessor", e))?;

        self.enumerator = Some(enumerator);
        self.processor = Some(processor);
        self.cached_dims = (src_w, src_h, dst_w, dst_h);
        Ok(())
    }

    /// Execute `ID3D11VideoContext::VideoProcessorBlt` from `src_tex` into `dst_tex`
    /// with optional aspect-preserving center-crop when `(src_w, src_h)` differs from `(dst_w, dst_h)`.
    pub fn convert_texture(
        &mut self,
        src_tex: &ID3D11Texture2D,
        src_subresource: u32,
        dst_tex: &ID3D11Texture2D,
        center_crop: bool,
    ) -> Result<()> {
        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        let mut dst_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            src_tex.GetDesc(&mut src_desc);
            dst_tex.GetDesc(&mut dst_desc);
        }

        self.ensure_processor(
            src_desc.Width,
            src_desc.Height,
            dst_desc.Width,
            dst_desc.Height,
        )?;

        let enumerator = self.enumerator.as_ref().unwrap();
        let processor = self.processor.as_ref().unwrap();

        let src_res: ID3D11Resource = src_tex
            .cast()
            .map_err(|e| win_err("src_tex::cast::<ID3D11Resource>", e))?;
        let dst_res: ID3D11Resource = dst_tex
            .cast()
            .map_err(|e| win_err("dst_tex::cast::<ID3D11Resource>", e))?;

        let in_view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: src_subresource,
                },
            },
        };
        let mut in_view: Option<ID3D11VideoProcessorInputView> = None;
        unsafe {
            self.video_device.CreateVideoProcessorInputView(
                &src_res,
                enumerator,
                &in_view_desc,
                Some(&mut in_view),
            )
        }
        .map_err(|e| win_err("CreateVideoProcessorInputView", e))?;

        let out_view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut out_view: Option<ID3D11VideoProcessorOutputView> = None;
        unsafe {
            self.video_device.CreateVideoProcessorOutputView(
                &dst_res,
                enumerator,
                &out_view_desc,
                Some(&mut out_view),
            )
        }
        .map_err(|e| win_err("CreateVideoProcessorOutputView", e))?;

        let out_view = out_view.ok_or_else(|| {
            MediaError::InvalidArgument("CreateVideoProcessorOutputView returned null".into())
        })?;

        let src_rect = if center_crop {
            compute_center_crop_rect(src_desc.Width, src_desc.Height, dst_desc.Width, dst_desc.Height)
        } else {
            RECT {
                left: 0,
                top: 0,
                right: src_desc.Width as i32,
                bottom: src_desc.Height as i32,
            }
        };
        let dst_rect = RECT {
            left: 0,
            top: 0,
            right: dst_desc.Width as i32,
            bottom: dst_desc.Height as i32,
        };

        unsafe {
            self.video_context.VideoProcessorSetStreamFrameFormat(
                processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            self.video_context.VideoProcessorSetStreamSourceRect(
                processor,
                0,
                BOOL(1),
                Some(&src_rect),
            );
            self.video_context.VideoProcessorSetStreamDestRect(
                processor,
                0,
                BOOL(1),
                Some(&dst_rect),
            );
        }

        let stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: BOOL(1),
            OutputIndex: 0,
            InputFrameOrField: 0,
            PastFrames: 0,
            FutureFrames: 0,
            ppPastSurfaces: std::ptr::null_mut(),
            pInputSurface: std::mem::ManuallyDrop::new(in_view),
            ppFutureSurfaces: std::ptr::null_mut(),
            ppPastSurfacesRight: std::ptr::null_mut(),
            pInputSurfaceRight: std::mem::ManuallyDrop::new(None),
            ppFutureSurfacesRight: std::ptr::null_mut(),
        };

        let blt_res = unsafe {
            self.video_context
                .VideoProcessorBlt(processor, &out_view, 0, std::slice::from_ref(&stream))
        };

        // Explicitly drop the ManuallyDrop input view after VideoProcessorBlt completes.
        unsafe {
            let mut stream = stream;
            std::mem::ManuallyDrop::drop(&mut stream.pInputSurface);
        }

        blt_res.map_err(|e| win_err("VideoProcessorBlt", e))?;
        Ok(())
    }

    /// Convenience helper: convert a GPU `YUY2` texture into a newly allocated GPU `NV12` texture.
    pub fn yuy2_to_nv12(
        &mut self,
        ctx: &D3d11Context,
        yuy2_tex: &ID3D11Texture2D,
    ) -> Result<ID3D11Texture2D> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { yuy2_tex.GetDesc(&mut desc) };
        let nv12_tex = ctx.create_default_texture(
            desc.Width,
            desc.Height,
            DXGI_FORMAT_NV12,
            D3D11_BIND_RENDER_TARGET.0 as u32 | D3D11_BIND_SHADER_RESOURCE.0 as u32,
        )?;
        self.convert_texture(yuy2_tex, 0, &nv12_tex, false)?;
        Ok(nv12_tex)
    }

    /// Convenience helper: convert a GPU `NV12` texture into a newly allocated GPU `YUY2` texture.
    pub fn nv12_to_yuy2(
        &mut self,
        ctx: &D3d11Context,
        nv12_tex: &ID3D11Texture2D,
    ) -> Result<ID3D11Texture2D> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { nv12_tex.GetDesc(&mut desc) };
        let yuy2_tex = ctx.create_default_texture(
            desc.Width,
            desc.Height,
            DXGI_FORMAT_YUY2,
            D3D11_BIND_RENDER_TARGET.0 as u32,
        )?;
        self.convert_texture(nv12_tex, 0, &yuy2_tex, false)?;
        Ok(yuy2_tex)
    }
}

/// Compute aspect-ratio-preserving center-crop `RECT` in source coordinates.
pub fn compute_center_crop_rect(src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> RECT {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return RECT {
            left: 0,
            top: 0,
            right: src_w as i32,
            bottom: src_h as i32,
        };
    }

    let src_ratio = (src_w as f64) / (src_h as f64);
    let dst_ratio = (dst_w as f64) / (dst_h as f64);

    if (src_ratio - dst_ratio).abs() < 1e-4 {
        RECT {
            left: 0,
            top: 0,
            right: src_w as i32,
            bottom: src_h as i32,
        }
    } else if src_ratio > dst_ratio {
        // Source is wider: crop width, keep even alignment.
        let crop_w = (((src_h as f64) * dst_ratio).round() as u32).min(src_w) & !1;
        let x0 = ((src_w - crop_w) / 2) & !1;
        RECT {
            left: x0 as i32,
            top: 0,
            right: (x0 + crop_w) as i32,
            bottom: src_h as i32,
        }
    } else {
        // Source is taller: crop height, keep even alignment.
        let crop_h = (((src_w as f64) / dst_ratio).round() as u32).min(src_h) & !1;
        let y0 = ((src_h - crop_h) / 2) & !1;
        RECT {
            left: 0,
            top: y0 as i32,
            right: src_w as i32,
            bottom: (y0 + crop_h) as i32,
        }
    }
}

/// Two-slot `D3D11_USAGE_STAGING` (`D3D11_CPU_ACCESS_READ`) ring for zero-stall
/// `D3D11_BIND_DECODER` -> CPU NV12 readback with `RowPitch != width` de-striding.
pub struct StagingNv12Ring {
    slots: [Option<ID3D11Texture2D>; 2],
    width: u32,
    height: u32,
    cursor: usize,
}

impl StagingNv12Ring {
    pub fn new(ctx: &D3d11Context, width: u32, height: u32) -> Result<Self> {
        let mut ring = Self {
            slots: [None, None],
            width: 0,
            height: 0,
            cursor: 0,
        };
        ring.ensure_size(ctx, width, height)?;
        Ok(ring)
    }

    pub fn ensure_size(&mut self, ctx: &D3d11Context, width: u32, height: u32) -> Result<()> {
        if width == 0 || height == 0 || (width % 2) != 0 || (height % 2) != 0 {
            return Err(MediaError::InvalidArgument(format!(
                "StagingNv12Ring requires positive even dimensions, got {width}x{height}"
            )));
        }
        if self.width == width && self.height == height && self.slots[0].is_some() && self.slots[1].is_some() {
            return Ok(());
        }
        let s0 = ctx.create_staging_texture(
            width,
            height,
            DXGI_FORMAT_NV12,
            D3D11_CPU_ACCESS_READ.0 as u32,
        )?;
        let s1 = ctx.create_staging_texture(
            width,
            height,
            DXGI_FORMAT_NV12,
            D3D11_CPU_ACCESS_READ.0 as u32,
        )?;
        self.slots = [Some(s0), Some(s1)];
        self.width = width;
        self.height = height;
        self.cursor = 0;
        Ok(())
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Drop stale staging textures and reallocate on a rebuilt `D3d11Context` after GPU TDR.
    pub fn reset(&mut self, ctx: &D3d11Context) -> Result<()> {
        let prev_w = self.width;
        let prev_h = self.height;
        self.slots = [None, None];
        self.width = 0;
        self.height = 0;
        self.cursor = 0;
        if prev_w > 0 && prev_h > 0 {
            self.ensure_size(ctx, prev_w, prev_h)?;
        }
        Ok(())
    }

    /// Copy `src_tex` (`src_subresource`) into the next staging slot, map it, and de-stride into a
    /// tightly packed [`Nv12Frame`] (`stride == width`).
    pub fn download_nv12(
        &mut self,
        ctx: &D3d11Context,
        src_tex: &ID3D11Texture2D,
        src_subresource: u32,
        pts_us: u64,
    ) -> Result<Nv12Frame> {
        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { src_tex.GetDesc(&mut src_desc) };
        self.download_nv12_cropped(
            ctx,
            src_tex,
            src_subresource,
            src_desc.Width,
            src_desc.Height,
            pts_us,
        )
    }

    /// Copy `src_tex` into the next staging slot, map it, and de-stride `active_w x active_h`
    /// (handling hardware decoder coded surface alignment such as `1920x1088` -> `1920x1080`).
    pub fn download_nv12_cropped(
        &mut self,
        ctx: &D3d11Context,
        src_tex: &ID3D11Texture2D,
        src_subresource: u32,
        active_w: u32,
        active_h: u32,
        pts_us: u64,
    ) -> Result<Nv12Frame> {
        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { src_tex.GetDesc(&mut src_desc) };

        let coded_w = src_desc.Width;
        let coded_h = src_desc.Height;
        let out_w = active_w.min(coded_w).max(2) & !1;
        let out_h = active_h.min(coded_h).max(2) & !1;

        if coded_w != self.width || coded_h != self.height {
            self.ensure_size(ctx, coded_w, coded_h)?;
        }

        let slot_idx = self.cursor % 2;
        self.cursor = self.cursor.wrapping_add(1);
        let staging = self.slots[slot_idx].as_ref().unwrap();

        let src_box = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: coded_w,
            bottom: coded_h,
            back: 1,
        };

        unsafe {
            ctx.immediate_context().CopySubresourceRegion(
                staging,
                0,
                0,
                0,
                0,
                src_tex,
                src_subresource,
                Some(&src_box),
            );

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.immediate_context()
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| ctx.classify_error("Map(staging NV12 read)", e))?;

            let row_pitch = mapped.RowPitch as usize;
            let total_rows = (coded_h as usize) * 3 / 2;
            let mapped_len = if total_rows == 0 {
                0
            } else {
                row_pitch * total_rows
            };
            let src_slice = std::slice::from_raw_parts(mapped.pData as *const u8, mapped_len);

            let mut out = Vec::new();
            let copy_res = destride_nv12_cropped_into(
                src_slice,
                row_pitch,
                coded_h,
                out_w,
                out_h,
                &mut out,
            );
            ctx.immediate_context().Unmap(staging, 0);
            copy_res?;

            Ok(Nv12Frame {
                width: out_w,
                height: out_h,
                pts_us,
                data: out,
            })
        }
    }
}

/// De-stride a GPU-mapped NV12 buffer (`RowPitch >= width`) into a tightly packed
/// `Nv12Frame` payload (`stride == width`, `width * height * 3 / 2` bytes).
///
/// - Fast path (`row_pitch == width`): two contiguous slice copies (Y plane, UV plane).
/// - Padded stride path (`row_pitch > width`): row-by-row copy stripping padding bytes so
///   diagonal green slant / stride shear never occurs.
pub fn destride_nv12(src: &[u8], row_pitch: usize, width: u32, height: u32) -> Result<Vec<u8>> {
    let mut dst = Vec::new();
    destride_nv12_into(src, row_pitch, width, height, &mut dst)?;
    Ok(dst)
}

/// De-stride an NV12 buffer into an existing `Vec<u8>` buffer (`stride == width`).
pub fn destride_nv12_into(
    src: &[u8],
    row_pitch: usize,
    width: u32,
    height: u32,
    dst: &mut Vec<u8>,
) -> Result<()> {
    destride_nv12_cropped_into(src, row_pitch, height, width, height, dst)
}

/// De-stride an NV12 surface whose UV plane starts at `coded_height * row_pitch` into a tightly
/// packed `out_width x out_height` NV12 buffer (`stride == out_width`).
pub fn destride_nv12_cropped_into(
    src: &[u8],
    row_pitch: usize,
    coded_height: u32,
    out_width: u32,
    out_height: u32,
    dst: &mut Vec<u8>,
) -> Result<()> {
    if out_width == 0 || out_height == 0 || (out_width % 2) != 0 || (out_height % 2) != 0 {
        return Err(MediaError::InvalidArgument(format!(
            "NV12 dimensions must be positive even integers, got {out_width}x{out_height}"
        )));
    }
    let w = out_width as usize;
    let h = out_height as usize;
    let ch = (coded_height.max(out_height) as usize) & !1;
    if row_pitch < w {
        return Err(MediaError::InvalidArgument(format!(
            "row_pitch ({row_pitch}) cannot be smaller than width ({w})"
        )));
    }

    let min_src_bytes = (ch + h / 2 - 1) * row_pitch + w;
    if src.len() < min_src_bytes {
        return Err(MediaError::BufferTooSmall {
            expected: min_src_bytes,
            actual: src.len(),
        });
    }

    let y_bytes = w * h;
    let uv_bytes = w * (h / 2);
    let out_bytes = y_bytes + uv_bytes;
    dst.resize(out_bytes, 0);

    if row_pitch == w && ch == h {
        // Fast path: two single memcpy calls (Y plane + UV plane).
        dst[..y_bytes].copy_from_slice(&src[..y_bytes]);
        dst[y_bytes..out_bytes].copy_from_slice(&src[y_bytes..out_bytes]);
    } else {
        // Padded stride / coded-alignment path: row-by-row copy stripping RowPitch padding.
        for y in 0..h {
            let s_off = y * row_pitch;
            let d_off = y * w;
            dst[d_off..d_off + w].copy_from_slice(&src[s_off..s_off + w]);
        }
        let uv_src_base = ch * row_pitch;
        for y in 0..(h / 2) {
            let s_off = uv_src_base + y * row_pitch;
            let d_off = y_bytes + y * w;
            dst[d_off..d_off + w].copy_from_slice(&src[s_off..s_off + w]);
        }
    }

    Ok(())
}
