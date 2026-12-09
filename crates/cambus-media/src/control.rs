use crate::{win_err, MediaError, Result};
use serde::{Deserialize, Serialize};
use windows::Win32::Media::DirectShow::{
    CameraControlProperty, CameraControl_Exposure, CameraControl_Flags_Auto,
    CameraControl_Flags_Manual, CameraControl_Focus, CameraControl_Iris, CameraControl_Pan,
    CameraControl_Roll, CameraControl_Tilt, CameraControl_Zoom, IAMCameraControl,
    IAMVideoProcAmp, VideoProcAmpProperty, VideoProcAmp_BacklightCompensation,
    VideoProcAmp_Brightness, VideoProcAmp_ColorEnable, VideoProcAmp_Contrast,
    VideoProcAmp_Flags_Auto, VideoProcAmp_Flags_Manual, VideoProcAmp_Gain, VideoProcAmp_Gamma,
    VideoProcAmp_Hue, VideoProcAmp_Saturation, VideoProcAmp_Sharpness, VideoProcAmp_WhiteBalance,
};
use windows::Win32::Media::KernelStreaming::{
    IKsControl, KSIDENTIFIER, KSIDENTIFIER_0, KSIDENTIFIER_0_0,
    KSPROPERTY_CAMERACONTROL_AUTO_EXPOSURE_PRIORITY, KSPROPERTY_CAMERACONTROL_FLAGS_MANUAL,
    KSPROPERTY_CAMERACONTROL_S, KSPROPERTY_TYPE_GET, KSPROPERTY_TYPE_SET,
    PROPSETID_VIDCAP_CAMERACONTROL,
};
use windows::Win32::Media::MediaFoundation::{
    IMFMediaSource, IMFSourceReader, MF_SOURCE_READER_MEDIASOURCE,
};
use windows::core::{Interface, GUID};

/// DirectShow `IAMVideoProcAmp` property identifiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(i32)]
pub enum VideoProcAmpProp {
    Brightness = 0,
    Contrast = 1,
    Hue = 2,
    Saturation = 3,
    Sharpness = 4,
    Gamma = 5,
    ColorEnable = 6,
    WhiteBalance = 7,
    BacklightCompensation = 8,
    Gain = 9,
}

impl VideoProcAmpProp {
    pub fn from_i32(v: i32) -> Option<Self> {
        match v {
            0 => Some(Self::Brightness),
            1 => Some(Self::Contrast),
            2 => Some(Self::Hue),
            3 => Some(Self::Saturation),
            4 => Some(Self::Sharpness),
            5 => Some(Self::Gamma),
            6 => Some(Self::ColorEnable),
            7 => Some(Self::WhiteBalance),
            8 => Some(Self::BacklightCompensation),
            9 => Some(Self::Gain),
            _ => None,
        }
    }

    pub fn to_dshow(self) -> VideoProcAmpProperty {
        match self {
            Self::Brightness => VideoProcAmp_Brightness,
            Self::Contrast => VideoProcAmp_Contrast,
            Self::Hue => VideoProcAmp_Hue,
            Self::Saturation => VideoProcAmp_Saturation,
            Self::Sharpness => VideoProcAmp_Sharpness,
            Self::Gamma => VideoProcAmp_Gamma,
            Self::ColorEnable => VideoProcAmp_ColorEnable,
            Self::WhiteBalance => VideoProcAmp_WhiteBalance,
            Self::BacklightCompensation => VideoProcAmp_BacklightCompensation,
            Self::Gain => VideoProcAmp_Gain,
        }
    }
}

/// DirectShow `IAMCameraControl` + KS CameraControl property identifiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(i32)]
pub enum CameraControlProp {
    Pan = 0,
    Tilt = 1,
    Roll = 2,
    Zoom = 3,
    Exposure = 4,
    Iris = 5,
    Focus = 6,
    /// `KSPROPERTY_CAMERACONTROL_AUTO_EXPOSURE_PRIORITY` (`0` = lock smooth FPS in low light).
    AutoExposurePriority = 19,
}

impl CameraControlProp {
    pub fn from_i32(v: i32) -> Option<Self> {
        match v {
            0 => Some(Self::Pan),
            1 => Some(Self::Tilt),
            2 => Some(Self::Roll),
            3 => Some(Self::Zoom),
            4 => Some(Self::Exposure),
            5 => Some(Self::Iris),
            6 => Some(Self::Focus),
            19 => Some(Self::AutoExposurePriority),
            _ => None,
        }
    }

    pub fn to_dshow(self) -> Option<CameraControlProperty> {
        match self {
            Self::Pan => Some(CameraControl_Pan),
            Self::Tilt => Some(CameraControl_Tilt),
            Self::Roll => Some(CameraControl_Roll),
            Self::Zoom => Some(CameraControl_Zoom),
            Self::Exposure => Some(CameraControl_Exposure),
            Self::Iris => Some(CameraControl_Iris),
            Self::Focus => Some(CameraControl_Focus),
            Self::AutoExposurePriority => None,
        }
    }
}

/// Unified property selector across `IAMVideoProcAmp` and `IAMCameraControl`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PropertyKind {
    VideoProcAmp(VideoProcAmpProp),
    CameraControl(CameraControlProp),
}

impl PropertyKind {
    /// Convert `(group, prop_id)` wire tuple (`group == 0` -> VideoProcAmp, `group == 1` -> CameraControl).
    pub fn from_wire_ids(group: u8, prop_id: i32) -> Option<Self> {
        match group {
            0 => VideoProcAmpProp::from_i32(prop_id).map(Self::VideoProcAmp),
            1 => CameraControlProp::from_i32(prop_id).map(Self::CameraControl),
            _ => None,
        }
    }

    pub fn to_wire_ids(self) -> (u8, i32) {
        match self {
            Self::VideoProcAmp(p) => (0, p as i32),
            Self::CameraControl(p) => (1, p as i32),
        }
    }

    /// Map `cambus_proto::CameraPropId` onto the local DirectShow/KS property enum.
    pub fn from_proto(id: cambus_proto::CameraPropId) -> Self {
        use cambus_proto::CameraPropId as P;
        match id {
            P::Brightness => Self::VideoProcAmp(VideoProcAmpProp::Brightness),
            P::Contrast => Self::VideoProcAmp(VideoProcAmpProp::Contrast),
            P::Hue => Self::VideoProcAmp(VideoProcAmpProp::Hue),
            P::Saturation => Self::VideoProcAmp(VideoProcAmpProp::Saturation),
            P::Sharpness => Self::VideoProcAmp(VideoProcAmpProp::Sharpness),
            P::Gamma => Self::VideoProcAmp(VideoProcAmpProp::Gamma),
            P::WhiteBalance => Self::VideoProcAmp(VideoProcAmpProp::WhiteBalance),
            P::BacklightComp => Self::VideoProcAmp(VideoProcAmpProp::BacklightCompensation),
            P::Gain => Self::VideoProcAmp(VideoProcAmpProp::Gain),
            P::Exposure => Self::CameraControl(CameraControlProp::Exposure),
            P::Focus => Self::CameraControl(CameraControlProp::Focus),
            P::Zoom => Self::CameraControl(CameraControlProp::Zoom),
            P::Pan => Self::CameraControl(CameraControlProp::Pan),
            P::Tilt => Self::CameraControl(CameraControlProp::Tilt),
            P::Roll => Self::CameraControl(CameraControlProp::Roll),
            P::Iris => Self::CameraControl(CameraControlProp::Iris),
            P::LowLightComp => Self::CameraControl(CameraControlProp::AutoExposurePriority),
        }
    }

    pub fn to_proto(self) -> Option<cambus_proto::CameraPropId> {
        use cambus_proto::CameraPropId as P;
        match self {
            Self::VideoProcAmp(VideoProcAmpProp::Brightness) => Some(P::Brightness),
            Self::VideoProcAmp(VideoProcAmpProp::Contrast) => Some(P::Contrast),
            Self::VideoProcAmp(VideoProcAmpProp::Hue) => Some(P::Hue),
            Self::VideoProcAmp(VideoProcAmpProp::Saturation) => Some(P::Saturation),
            Self::VideoProcAmp(VideoProcAmpProp::Sharpness) => Some(P::Sharpness),
            Self::VideoProcAmp(VideoProcAmpProp::Gamma) => Some(P::Gamma),
            Self::VideoProcAmp(VideoProcAmpProp::WhiteBalance) => Some(P::WhiteBalance),
            Self::VideoProcAmp(VideoProcAmpProp::BacklightCompensation) => Some(P::BacklightComp),
            Self::VideoProcAmp(VideoProcAmpProp::Gain) => Some(P::Gain),
            Self::VideoProcAmp(VideoProcAmpProp::ColorEnable) => None,
            Self::CameraControl(CameraControlProp::Exposure) => Some(P::Exposure),
            Self::CameraControl(CameraControlProp::Focus) => Some(P::Focus),
            Self::CameraControl(CameraControlProp::Zoom) => Some(P::Zoom),
            Self::CameraControl(CameraControlProp::Pan) => Some(P::Pan),
            Self::CameraControl(CameraControlProp::Tilt) => Some(P::Tilt),
            Self::CameraControl(CameraControlProp::Roll) => Some(P::Roll),
            Self::CameraControl(CameraControlProp::Iris) => Some(P::Iris),
            Self::CameraControl(CameraControlProp::AutoExposurePriority) => Some(P::LowLightComp),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PropertyValue {
    pub value: i32,
    pub is_auto: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PropertyRange {
    pub min: i32,
    pub max: i32,
    pub step: i32,
    pub default: i32,
    pub supports_auto: bool,
    pub supports_manual: bool,
}

/// Bridge to `IAMCameraControl`, `IAMVideoProcAmp`, and `IKsControl` on a physical webcam source.
#[derive(Clone)]
pub struct CameraControlBridge {
    cam_ctrl: Option<IAMCameraControl>,
    proc_amp: Option<IAMVideoProcAmp>,
    ks_ctrl: Option<IKsControl>,
}

impl CameraControlBridge {
    /// Query `IAMCameraControl`, `IAMVideoProcAmp`, and `IKsControl` from an active `IMFSourceReader`.
    pub fn from_source_reader(reader: &IMFSourceReader) -> Self {
        let mut cam_ctrl: Option<IAMCameraControl> = None;
        let mut proc_amp: Option<IAMVideoProcAmp> = None;
        let mut ks_ctrl: Option<IKsControl> = None;

        let stream = MF_SOURCE_READER_MEDIASOURCE.0 as u32;
        let zero_guid = GUID::zeroed();

        unsafe {
            let mut raw = std::ptr::null_mut();
            if reader
                .GetServiceForStream(stream, &zero_guid, &IAMCameraControl::IID, &mut raw)
                .is_ok()
                && !raw.is_null()
            {
                cam_ctrl = Some(IAMCameraControl::from_raw(raw));
            }

            let mut raw = std::ptr::null_mut();
            if reader
                .GetServiceForStream(stream, &zero_guid, &IAMVideoProcAmp::IID, &mut raw)
                .is_ok()
                && !raw.is_null()
            {
                proc_amp = Some(IAMVideoProcAmp::from_raw(raw));
            }

            let mut raw = std::ptr::null_mut();
            if reader
                .GetServiceForStream(stream, &zero_guid, &IKsControl::IID, &mut raw)
                .is_ok()
                && !raw.is_null()
            {
                ks_ctrl = Some(IKsControl::from_raw(raw));
            }
        }

        Self {
            cam_ctrl,
            proc_amp,
            ks_ctrl,
        }
    }

    /// Query `IAMCameraControl`, `IAMVideoProcAmp`, and `IKsControl` directly from `IMFMediaSource`.
    pub fn from_media_source(source: &IMFMediaSource) -> Self {
        Self {
            cam_ctrl: source.cast::<IAMCameraControl>().ok(),
            proc_amp: source.cast::<IAMVideoProcAmp>().ok(),
            ks_ctrl: source.cast::<IKsControl>().ok(),
        }
    }

    pub fn has_camera_control(&self) -> bool {
        self.cam_ctrl.is_some()
    }

    pub fn has_video_proc_amp(&self) -> bool {
        self.proc_amp.is_some()
    }

    pub fn has_ks_control(&self) -> bool {
        self.ks_ctrl.is_some()
    }

    /// Lock smooth FPS in low-light rooms by clearing `KSPROPERTY_CAMERACONTROL_AUTO_EXPOSURE_PRIORITY = 0`
    /// (when `lock_smooth_fps == true`), or re-enable dynamic low-light exposure priority (`1`) when `false`.
    pub fn set_low_light_fps_lock(&self, lock_smooth_fps: bool) -> Result<()> {
        let target_val = if lock_smooth_fps { 0 } else { 1 };
        self.set_ks_auto_exposure_priority(target_val)
    }

    /// Read current `KSPROPERTY_CAMERACONTROL_AUTO_EXPOSURE_PRIORITY`; returns `true` when locked (`0`).
    pub fn get_low_light_fps_lock(&self) -> Result<bool> {
        let val = self.get_ks_auto_exposure_priority()?;
        Ok(val.value == 0)
    }

    fn set_ks_auto_exposure_priority(&self, value: i32) -> Result<()> {
        let ks = self.ks_ctrl.as_ref().ok_or_else(|| {
            MediaError::PropertyUnsupported("IKsControl unavailable on camera source".into())
        })?;

        let mut req = KSPROPERTY_CAMERACONTROL_S {
            Property: KSIDENTIFIER {
                Anonymous: KSIDENTIFIER_0 {
                    Anonymous: KSIDENTIFIER_0_0 {
                        Set: PROPSETID_VIDCAP_CAMERACONTROL,
                        Id: KSPROPERTY_CAMERACONTROL_AUTO_EXPOSURE_PRIORITY.0 as u32,
                        Flags: KSPROPERTY_TYPE_SET,
                    },
                },
            },
            Value: value,
            Flags: KSPROPERTY_CAMERACONTROL_FLAGS_MANUAL as u32,
            Capabilities: 0,
        };

        let mut bytes_ret = 0u32;
        unsafe {
            ks.KsProperty(
                &req.Property,
                std::mem::size_of::<KSIDENTIFIER>() as u32,
                (&mut req as *mut KSPROPERTY_CAMERACONTROL_S).cast(),
                std::mem::size_of::<KSPROPERTY_CAMERACONTROL_S>() as u32,
                &mut bytes_ret,
            )
        }
        .map_err(|e| win_err("IKsControl::KsProperty(SET AUTO_EXPOSURE_PRIORITY)", e))
    }

    fn get_ks_auto_exposure_priority(&self) -> Result<PropertyValue> {
        let ks = self.ks_ctrl.as_ref().ok_or_else(|| {
            MediaError::PropertyUnsupported("IKsControl unavailable on camera source".into())
        })?;

        let mut req = KSPROPERTY_CAMERACONTROL_S {
            Property: KSIDENTIFIER {
                Anonymous: KSIDENTIFIER_0 {
                    Anonymous: KSIDENTIFIER_0_0 {
                        Set: PROPSETID_VIDCAP_CAMERACONTROL,
                        Id: KSPROPERTY_CAMERACONTROL_AUTO_EXPOSURE_PRIORITY.0 as u32,
                        Flags: KSPROPERTY_TYPE_GET,
                    },
                },
            },
            Value: 0,
            Flags: 0,
            Capabilities: 0,
        };

        let mut bytes_ret = 0u32;
        unsafe {
            ks.KsProperty(
                &req.Property,
                std::mem::size_of::<KSIDENTIFIER>() as u32,
                (&mut req as *mut KSPROPERTY_CAMERACONTROL_S).cast(),
                std::mem::size_of::<KSPROPERTY_CAMERACONTROL_S>() as u32,
                &mut bytes_ret,
            )
        }
        .map_err(|e| win_err("IKsControl::KsProperty(GET AUTO_EXPOSURE_PRIORITY)", e))?;

        Ok(PropertyValue {
            value: req.Value,
            is_auto: (req.Flags as i32 & CameraControl_Flags_Auto.0) != 0,
        })
    }

    pub fn get_proc_amp(&self, prop: VideoProcAmpProp) -> Result<PropertyValue> {
        let pa = self.proc_amp.as_ref().ok_or_else(|| {
            MediaError::PropertyUnsupported("IAMVideoProcAmp unavailable on camera source".into())
        })?;
        let mut value = 0i32;
        let mut flags = 0i32;
        unsafe { pa.Get(prop.to_dshow().0, &mut value, &mut flags) }
            .map_err(|e| win_err("IAMVideoProcAmp::Get", e))?;
        Ok(PropertyValue {
            value,
            is_auto: (flags & VideoProcAmp_Flags_Auto.0) != 0,
        })
    }

    pub fn set_proc_amp(&self, prop: VideoProcAmpProp, val: PropertyValue) -> Result<()> {
        let pa = self.proc_amp.as_ref().ok_or_else(|| {
            MediaError::PropertyUnsupported("IAMVideoProcAmp unavailable on camera source".into())
        })?;
        let flags = if val.is_auto {
            VideoProcAmp_Flags_Auto.0
        } else {
            VideoProcAmp_Flags_Manual.0
        };
        unsafe { pa.Set(prop.to_dshow().0, val.value, flags) }
            .map_err(|e| win_err("IAMVideoProcAmp::Set", e))
    }

    pub fn get_proc_amp_range(&self, prop: VideoProcAmpProp) -> Result<PropertyRange> {
        let pa = self.proc_amp.as_ref().ok_or_else(|| {
            MediaError::PropertyUnsupported("IAMVideoProcAmp unavailable on camera source".into())
        })?;
        let mut min = 0i32;
        let mut max = 0i32;
        let mut step = 0i32;
        let mut default = 0i32;
        let mut caps = 0i32;
        unsafe {
            pa.GetRange(
                prop.to_dshow().0,
                &mut min,
                &mut max,
                &mut step,
                &mut default,
                &mut caps,
            )
        }
        .map_err(|e| win_err("IAMVideoProcAmp::GetRange", e))?;

        Ok(PropertyRange {
            min,
            max,
            step,
            default,
            supports_auto: (caps & VideoProcAmp_Flags_Auto.0) != 0,
            supports_manual: (caps & VideoProcAmp_Flags_Manual.0) != 0,
        })
    }

    pub fn get_camera_control(&self, prop: CameraControlProp) -> Result<PropertyValue> {
        if prop == CameraControlProp::AutoExposurePriority {
            return self.get_ks_auto_exposure_priority();
        }
        let cc = self.cam_ctrl.as_ref().ok_or_else(|| {
            MediaError::PropertyUnsupported("IAMCameraControl unavailable on camera source".into())
        })?;
        let ds_prop = prop.to_dshow().unwrap();
        let mut value = 0i32;
        let mut flags = 0i32;
        unsafe { cc.Get(ds_prop.0, &mut value, &mut flags) }
            .map_err(|e| win_err("IAMCameraControl::Get", e))?;
        Ok(PropertyValue {
            value,
            is_auto: (flags & CameraControl_Flags_Auto.0) != 0,
        })
    }

    pub fn set_camera_control(&self, prop: CameraControlProp, val: PropertyValue) -> Result<()> {
        if prop == CameraControlProp::AutoExposurePriority {
            return self.set_ks_auto_exposure_priority(val.value);
        }
        let cc = self.cam_ctrl.as_ref().ok_or_else(|| {
            MediaError::PropertyUnsupported("IAMCameraControl unavailable on camera source".into())
        })?;
        let ds_prop = prop.to_dshow().unwrap();
        let flags = if val.is_auto {
            CameraControl_Flags_Auto.0
        } else {
            CameraControl_Flags_Manual.0
        };
        unsafe { cc.Set(ds_prop.0, val.value, flags) }
            .map_err(|e| win_err("IAMCameraControl::Set", e))
    }

    pub fn get_camera_control_range(&self, prop: CameraControlProp) -> Result<PropertyRange> {
        if prop == CameraControlProp::AutoExposurePriority {
            return Ok(PropertyRange {
                min: 0,
                max: 1,
                step: 1,
                default: 0,
                supports_auto: false,
                supports_manual: true,
            });
        }
        let cc = self.cam_ctrl.as_ref().ok_or_else(|| {
            MediaError::PropertyUnsupported("IAMCameraControl unavailable on camera source".into())
        })?;
        let ds_prop = prop.to_dshow().unwrap();
        let mut min = 0i32;
        let mut max = 0i32;
        let mut step = 0i32;
        let mut default = 0i32;
        let mut caps = 0i32;
        unsafe {
            cc.GetRange(
                ds_prop.0,
                &mut min,
                &mut max,
                &mut step,
                &mut default,
                &mut caps,
            )
        }
        .map_err(|e| win_err("IAMCameraControl::GetRange", e))?;

        Ok(PropertyRange {
            min,
            max,
            step,
            default,
            supports_auto: (caps & CameraControl_Flags_Auto.0) != 0,
            supports_manual: (caps & CameraControl_Flags_Manual.0) != 0,
        })
    }

    pub fn get_property(&self, kind: PropertyKind) -> Result<PropertyValue> {
        match kind {
            PropertyKind::VideoProcAmp(p) => self.get_proc_amp(p),
            PropertyKind::CameraControl(p) => self.get_camera_control(p),
        }
    }

    pub fn set_property(&self, kind: PropertyKind, val: PropertyValue) -> Result<()> {
        match kind {
            PropertyKind::VideoProcAmp(p) => self.set_proc_amp(p, val),
            PropertyKind::CameraControl(p) => self.set_camera_control(p, val),
        }
    }

    pub fn get_property_range(&self, kind: PropertyKind) -> Result<PropertyRange> {
        match kind {
            PropertyKind::VideoProcAmp(p) => self.get_proc_amp_range(p),
            PropertyKind::CameraControl(p) => self.get_camera_control_range(p),
        }
    }
}
