#include "cambus_filter.h"
#include "enum_pins.h"
#include "guids.h"

#include <algorithm>
#include <cstring>
#include <new>

namespace cambus {

namespace {

constexpr long kAutoExposurePriorityPropId = 19; // KSPROPERTY_CAMERACONTROL_AUTO_EXPOSURE_PRIORITY

struct PropRangeSpec {
    long minVal;
    long maxVal;
    long step;
    long defVal;
    long capsFlags;
};

bool LookupProcAmpRange(long prop, PropRangeSpec* out) noexcept {
    switch (prop) {
        case VideoProcAmp_Brightness:
            *out = { -100, 100, 1, 0, VideoProcAmp_Flags_Manual | VideoProcAmp_Flags_Auto }; return true;
        case VideoProcAmp_Contrast:
            *out = { 0, 200, 1, 100, VideoProcAmp_Flags_Manual | VideoProcAmp_Flags_Auto }; return true;
        case VideoProcAmp_Hue:
            *out = { -180, 180, 1, 0, VideoProcAmp_Flags_Manual | VideoProcAmp_Flags_Auto }; return true;
        case VideoProcAmp_Saturation:
            *out = { 0, 200, 1, 100, VideoProcAmp_Flags_Manual | VideoProcAmp_Flags_Auto }; return true;
        case VideoProcAmp_Sharpness:
            *out = { 0, 100, 1, 50, VideoProcAmp_Flags_Manual | VideoProcAmp_Flags_Auto }; return true;
        case VideoProcAmp_Gamma:
            *out = { 1, 500, 1, 100, VideoProcAmp_Flags_Manual | VideoProcAmp_Flags_Auto }; return true;
        case VideoProcAmp_WhiteBalance:
            *out = { 2800, 6500, 10, 4600, VideoProcAmp_Flags_Manual | VideoProcAmp_Flags_Auto }; return true;
        case VideoProcAmp_BacklightCompensation:
            *out = { 0, 1, 1, 0, VideoProcAmp_Flags_Manual | VideoProcAmp_Flags_Auto }; return true;
        case VideoProcAmp_Gain:
            *out = { 0, 100, 1, 0, VideoProcAmp_Flags_Manual | VideoProcAmp_Flags_Auto }; return true;
        default:
            return false;
    }
}

bool LookupCamCtrlRange(long prop, PropRangeSpec* out) noexcept {
    switch (prop) {
        case CameraControl_Pan:
            *out = { -180, 180, 1, 0, CameraControl_Flags_Manual | CameraControl_Flags_Auto }; return true;
        case CameraControl_Tilt:
            *out = { -180, 180, 1, 0, CameraControl_Flags_Manual | CameraControl_Flags_Auto }; return true;
        case CameraControl_Roll:
            *out = { -180, 180, 1, 0, CameraControl_Flags_Manual | CameraControl_Flags_Auto }; return true;
        case CameraControl_Zoom:
            *out = { 10, 400, 1, 100, CameraControl_Flags_Manual | CameraControl_Flags_Auto }; return true;
        case CameraControl_Exposure:
            *out = { -13, -1, 1, -5, CameraControl_Flags_Manual | CameraControl_Flags_Auto }; return true;
        case CameraControl_Iris:
            *out = { 0, 255, 1, 128, CameraControl_Flags_Manual | CameraControl_Flags_Auto }; return true;
        case CameraControl_Focus:
            *out = { 0, 255, 1, 0, CameraControl_Flags_Manual | CameraControl_Flags_Auto }; return true;
        case kAutoExposurePriorityPropId:
            *out = { 0, 1, 1, 0, CameraControl_Flags_Manual }; return true;
        default:
            return false;
    }
}

} // namespace

CamBusFilter::CamBusFilter() noexcept : pin_(this) {
    DllAddRef();
    wcsncpy_s(filterName_, kCamBusFilterName, _TRUNCATE);
    InitDefaultProps();
}

CamBusFilter::~CamBusFilter() noexcept {
    Stop();
    if (clock_) {
        clock_->Release();
        clock_ = nullptr;
    }
    DllRelease();
}

void CamBusFilter::InitDefaultProps() noexcept {
    std::memset(&props_, 0, sizeof(props_));
    props_.brightness = 0;
    props_.contrast = 100;
    props_.hue = 0;
    props_.saturation = 100;
    props_.sharpness = 50;
    props_.gamma = 100;
    props_.white_balance = 4600;
    props_.backlight_comp = 0;
    props_.gain = 0;
    props_.proc_amp_auto_mask = CAMBUS_PROCAMP_AUTO_WHITE_BALANCE;

    props_.exposure = -5;
    props_.focus = 0;
    props_.zoom = 100;
    props_.pan = 0;
    props_.tilt = 0;
    props_.roll = 0;
    props_.iris = 128;
    props_.low_light_comp = 0;
    props_.cam_ctrl_auto_mask = CAMBUS_CAMCTRL_AUTO_EXPOSURE | CAMBUS_CAMCTRL_AUTO_FOCUS;
}

HRESULT STDMETHODCALLTYPE CamBusFilter::QueryInterface(REFIID riid, void** ppv) {
    if (!ppv) return E_POINTER;

    if (IsEqualIID(riid, IID_IUnknown) ||
        IsEqualIID(riid, IID_IPersist) ||
        IsEqualIID(riid, IID_IMediaFilter) ||
        IsEqualIID(riid, IID_IBaseFilter))
    {
        *ppv = static_cast<IBaseFilter*>(this);
    } else if (IsEqualIID(riid, IID_IAMFilterMiscFlags)) {
        *ppv = static_cast<IAMFilterMiscFlags*>(this);
    } else if (IsEqualIID(riid, IID_IAMVideoProcAmp)) {
        *ppv = static_cast<IAMVideoProcAmp*>(&procAmp_);
    } else if (IsEqualIID(riid, IID_IAMCameraControl)) {
        *ppv = static_cast<IAMCameraControl*>(&camCtrl_);
    } else {
        *ppv = nullptr;
        return E_NOINTERFACE;
    }

    AddRef();
    return S_OK;
}

ULONG STDMETHODCALLTYPE CamBusFilter::AddRef() {
    return refCount_.fetch_add(1, std::memory_order_relaxed) + 1;
}

ULONG STDMETHODCALLTYPE CamBusFilter::Release() {
    const ULONG count = refCount_.fetch_sub(1, std::memory_order_acq_rel) - 1;
    if (count == 0) {
        delete this;
    }
    return count;
}

HRESULT STDMETHODCALLTYPE CamBusFilter::GetClassID(CLSID* pClassID) {
    if (!pClassID) return E_POINTER;
    *pClassID = CLSID_CamBusVideoSource;
    return S_OK;
}

HRESULT STDMETHODCALLTYPE CamBusFilter::Stop() {
    {
        AutoLock lock(stateLock_);
        state_.store(State_Stopped, std::memory_order_release);
    }
    return pin_.Inactive();
}

HRESULT STDMETHODCALLTYPE CamBusFilter::Pause() {
    AutoLock lock(stateLock_);
    const FILTER_STATE prev = state_.load(std::memory_order_acquire);
    if (prev == State_Paused) return S_OK;

    HRESULT hr = S_OK;
    if (prev == State_Stopped) {
        hr = pin_.Active();
    } else if (prev == State_Running) {
        hr = pin_.PauseFromRun();
    }

    if (SUCCEEDED(hr)) {
        state_.store(State_Paused, std::memory_order_release);
    }
    return hr;
}

HRESULT STDMETHODCALLTYPE CamBusFilter::Run(REFERENCE_TIME tStart) {
    AutoLock lock(stateLock_);
    const FILTER_STATE prev = state_.load(std::memory_order_acquire);
    if (prev == State_Running) return S_OK;

    const HRESULT hr = pin_.Run(tStart);
    if (SUCCEEDED(hr)) {
        state_.store(State_Running, std::memory_order_release);
    }
    return hr;
}

HRESULT STDMETHODCALLTYPE CamBusFilter::GetState(DWORD, FILTER_STATE* State) {
    if (!State) return E_POINTER;
    const FILTER_STATE s = state_.load(std::memory_order_acquire);
    *State = s;
    return (s == State_Paused) ? VFW_S_CANT_CUE : S_OK;
}

HRESULT STDMETHODCALLTYPE CamBusFilter::SetSyncSource(IReferenceClock* pClock) {
    AutoLock lock(stateLock_);
    if (clock_ != pClock) {
        if (clock_) clock_->Release();
        clock_ = pClock;
        if (clock_) clock_->AddRef();
    }
    pin_.SetClock(clock_);
    return S_OK;
}

HRESULT STDMETHODCALLTYPE CamBusFilter::GetSyncSource(IReferenceClock** pClock) {
    if (!pClock) return E_POINTER;
    AutoLock lock(stateLock_);
    *pClock = clock_;
    if (clock_) clock_->AddRef();
    return S_OK;
}

HRESULT STDMETHODCALLTYPE CamBusFilter::EnumPins(IEnumPins** ppEnum) {
    if (!ppEnum) return E_POINTER;
    auto* enumPins = new (std::nothrow) cambus::EnumPins(&pin_, 0);
    if (!enumPins) {
        *ppEnum = nullptr;
        return E_OUTOFMEMORY;
    }
    *ppEnum = enumPins;
    return S_OK;
}

HRESULT STDMETHODCALLTYPE CamBusFilter::FindPin(LPCWSTR Id, IPin** ppPin) {
    if (!ppPin) return E_POINTER;
    *ppPin = nullptr;
    if (!Id) return E_POINTER;

    if (wcscmp(Id, kCamBusPinId) == 0) {
        *ppPin = static_cast<IPin*>(&pin_);
        pin_.AddRef();
        return S_OK;
    }
    return VFW_E_NOT_FOUND;
}

HRESULT STDMETHODCALLTYPE CamBusFilter::QueryFilterInfo(FILTER_INFO* pInfo) {
    if (!pInfo) return E_POINTER;
    AutoLock lock(stateLock_);
    wcsncpy_s(pInfo->achName, filterName_, _TRUNCATE);
    pInfo->pGraph = graph_;
    if (pInfo->pGraph) pInfo->pGraph->AddRef();
    return S_OK;
}

HRESULT STDMETHODCALLTYPE CamBusFilter::JoinFilterGraph(IFilterGraph* pGraph, LPCWSTR pName) {
    AutoLock lock(stateLock_);
    graph_ = pGraph; // Weak reference per DirectShow COM rules
    if (pName && pName[0] != L'\0') {
        wcsncpy_s(filterName_, pName, _TRUNCATE);
    } else {
        wcsncpy_s(filterName_, kCamBusFilterName, _TRUNCATE);
    }
    return S_OK;
}

HRESULT STDMETHODCALLTYPE CamBusFilter::QueryVendorInfo(LPWSTR* pVendorInfo) {
    if (!pVendorInfo) return E_POINTER;
    const size_t bytes = (wcslen(kCamBusVendorInfo) + 1) * sizeof(wchar_t);
    auto* buf = static_cast<wchar_t*>(CoTaskMemAlloc(bytes));
    if (!buf) {
        *pVendorInfo = nullptr;
        return E_OUTOFMEMORY;
    }
    std::memcpy(buf, kCamBusVendorInfo, bytes);
    *pVendorInfo = buf;
    return S_OK;
}

ULONG STDMETHODCALLTYPE CamBusFilter::GetMiscFlags() {
    return AM_FILTER_MISC_FLAGS_IS_SOURCE;
}

// Unused direct overrides (interfaces are exposed via VideoProcAmpImpl/CameraControlImpl)
HRESULT STDMETHODCALLTYPE CamBusFilter::GetRange(long p, long* a, long* b, long* c, long* d, long* e) {
    return ProcAmpGetRange(p, a, b, c, d, e);
}
HRESULT STDMETHODCALLTYPE CamBusFilter::Set(long p, long a, long b) {
    return ProcAmpSet(p, a, b);
}
HRESULT STDMETHODCALLTYPE CamBusFilter::Get(long p, long* a, long* b) {
    return ProcAmpGet(p, a, b);
}

HRESULT CamBusFilter::ProcAmpGetRange(
    long prop, long* pMin, long* pMax, long* pStep, long* pDef, long* pFlags) noexcept
{
    if (!pMin || !pMax || !pStep || !pDef || !pFlags) return E_POINTER;
    PropRangeSpec spec{};
    if (!LookupProcAmpRange(prop, &spec)) return E_PROP_ID_UNSUPPORTED;
    *pMin = spec.minVal;
    *pMax = spec.maxVal;
    *pStep = spec.step;
    *pDef = spec.defVal;
    *pFlags = spec.capsFlags;
    return S_OK;
}

HRESULT CamBusFilter::ProcAmpSet(long prop, long val, long flags) noexcept {
    PropRangeSpec spec{};
    if (!LookupProcAmpRange(prop, &spec)) return E_PROP_ID_UNSUPPORTED;
    if ((flags & (VideoProcAmp_Flags_Auto | VideoProcAmp_Flags_Manual)) == 0) {
        return E_INVALIDARG;
    }

    const int32_t clamped = static_cast<int32_t>(std::clamp(val, spec.minVal, spec.maxVal));
    const bool isAuto = (flags & VideoProcAmp_Flags_Auto) != 0;

    AutoLock lock(propsLock_);
    pin_.GetShmReader().ReadProps(&props_);

    auto updateAuto = [&](uint32_t bit) {
        if (isAuto) props_.proc_amp_auto_mask |= bit;
        else props_.proc_amp_auto_mask &= ~bit;
    };

    switch (prop) {
        case VideoProcAmp_Brightness: props_.brightness = clamped; updateAuto(CAMBUS_PROCAMP_AUTO_BRIGHTNESS); break;
        case VideoProcAmp_Contrast:   props_.contrast = clamped;   updateAuto(CAMBUS_PROCAMP_AUTO_CONTRAST); break;
        case VideoProcAmp_Hue:        props_.hue = clamped;        updateAuto(CAMBUS_PROCAMP_AUTO_HUE); break;
        case VideoProcAmp_Saturation: props_.saturation = clamped; updateAuto(CAMBUS_PROCAMP_AUTO_SATURATION); break;
        case VideoProcAmp_Sharpness:  props_.sharpness = clamped;  updateAuto(CAMBUS_PROCAMP_AUTO_SHARPNESS); break;
        case VideoProcAmp_Gamma:      props_.gamma = clamped;      updateAuto(CAMBUS_PROCAMP_AUTO_GAMMA); break;
        case VideoProcAmp_WhiteBalance: props_.white_balance = clamped; updateAuto(CAMBUS_PROCAMP_AUTO_WHITE_BALANCE); break;
        case VideoProcAmp_BacklightCompensation: props_.backlight_comp = clamped; updateAuto(CAMBUS_PROCAMP_AUTO_BACKLIGHT); break;
        case VideoProcAmp_Gain:       props_.gain = clamped;       updateAuto(CAMBUS_PROCAMP_AUTO_GAIN); break;
        default: return E_PROP_ID_UNSUPPORTED;
    }

    pin_.GetShmReader().WritePropsAndNotify(props_);
    return S_OK;
}

HRESULT CamBusFilter::ProcAmpGet(long prop, long* pVal, long* pFlags) noexcept {
    if (!pVal || !pFlags) return E_POINTER;
    PropRangeSpec spec{};
    if (!LookupProcAmpRange(prop, &spec)) return E_PROP_ID_UNSUPPORTED;

    AutoLock lock(propsLock_);
    pin_.GetShmReader().ReadProps(&props_);

    uint32_t bit = 0;
    long v = spec.defVal;
    switch (prop) {
        case VideoProcAmp_Brightness: v = props_.brightness; bit = CAMBUS_PROCAMP_AUTO_BRIGHTNESS; break;
        case VideoProcAmp_Contrast:   v = props_.contrast;   bit = CAMBUS_PROCAMP_AUTO_CONTRAST; break;
        case VideoProcAmp_Hue:        v = props_.hue;        bit = CAMBUS_PROCAMP_AUTO_HUE; break;
        case VideoProcAmp_Saturation: v = props_.saturation; bit = CAMBUS_PROCAMP_AUTO_SATURATION; break;
        case VideoProcAmp_Sharpness:  v = props_.sharpness;  bit = CAMBUS_PROCAMP_AUTO_SHARPNESS; break;
        case VideoProcAmp_Gamma:      v = props_.gamma;      bit = CAMBUS_PROCAMP_AUTO_GAMMA; break;
        case VideoProcAmp_WhiteBalance: v = props_.white_balance; bit = CAMBUS_PROCAMP_AUTO_WHITE_BALANCE; break;
        case VideoProcAmp_BacklightCompensation: v = props_.backlight_comp; bit = CAMBUS_PROCAMP_AUTO_BACKLIGHT; break;
        case VideoProcAmp_Gain:       v = props_.gain;       bit = CAMBUS_PROCAMP_AUTO_GAIN; break;
        default: return E_PROP_ID_UNSUPPORTED;
    }

    *pVal = v;
    *pFlags = (props_.proc_amp_auto_mask & bit) ? VideoProcAmp_Flags_Auto : VideoProcAmp_Flags_Manual;
    return S_OK;
}

HRESULT CamBusFilter::CamCtrlGetRange(
    long prop, long* pMin, long* pMax, long* pStep, long* pDef, long* pFlags) noexcept
{
    if (!pMin || !pMax || !pStep || !pDef || !pFlags) return E_POINTER;
    PropRangeSpec spec{};
    if (!LookupCamCtrlRange(prop, &spec)) return E_PROP_ID_UNSUPPORTED;
    *pMin = spec.minVal;
    *pMax = spec.maxVal;
    *pStep = spec.step;
    *pDef = spec.defVal;
    *pFlags = spec.capsFlags;
    return S_OK;
}

HRESULT CamBusFilter::CamCtrlSet(long prop, long val, long flags) noexcept {
    PropRangeSpec spec{};
    if (!LookupCamCtrlRange(prop, &spec)) return E_PROP_ID_UNSUPPORTED;
    if ((flags & (CameraControl_Flags_Auto | CameraControl_Flags_Manual)) == 0) {
        return E_INVALIDARG;
    }

    const int32_t clamped = static_cast<int32_t>(std::clamp(val, spec.minVal, spec.maxVal));
    const bool isAuto = (flags & CameraControl_Flags_Auto) != 0;

    AutoLock lock(propsLock_);
    pin_.GetShmReader().ReadProps(&props_);

    auto updateAuto = [&](uint32_t bit) {
        if (isAuto) props_.cam_ctrl_auto_mask |= bit;
        else props_.cam_ctrl_auto_mask &= ~bit;
    };

    switch (prop) {
        case CameraControl_Pan:      props_.pan = clamped;      updateAuto(CAMBUS_CAMCTRL_AUTO_PAN); break;
        case CameraControl_Tilt:     props_.tilt = clamped;     updateAuto(CAMBUS_CAMCTRL_AUTO_TILT); break;
        case CameraControl_Roll:     props_.roll = clamped;     updateAuto(CAMBUS_CAMCTRL_AUTO_ROLL); break;
        case CameraControl_Zoom:     props_.zoom = clamped;     updateAuto(CAMBUS_CAMCTRL_AUTO_ZOOM); break;
        case CameraControl_Exposure: props_.exposure = clamped; updateAuto(CAMBUS_CAMCTRL_AUTO_EXPOSURE); break;
        case CameraControl_Iris:     props_.iris = clamped;     updateAuto(CAMBUS_CAMCTRL_AUTO_IRIS); break;
        case CameraControl_Focus:    props_.focus = clamped;    updateAuto(CAMBUS_CAMCTRL_AUTO_FOCUS); break;
        case kAutoExposurePriorityPropId:
            props_.low_light_comp = clamped;
            updateAuto(CAMBUS_CAMCTRL_LOW_LIGHT_COMP);
            break;
        default: return E_PROP_ID_UNSUPPORTED;
    }

    pin_.GetShmReader().WritePropsAndNotify(props_);
    return S_OK;
}

HRESULT CamBusFilter::CamCtrlGet(long prop, long* pVal, long* pFlags) noexcept {
    if (!pVal || !pFlags) return E_POINTER;
    PropRangeSpec spec{};
    if (!LookupCamCtrlRange(prop, &spec)) return E_PROP_ID_UNSUPPORTED;

    AutoLock lock(propsLock_);
    pin_.GetShmReader().ReadProps(&props_);

    uint32_t bit = 0;
    long v = spec.defVal;
    switch (prop) {
        case CameraControl_Pan:      v = props_.pan;      bit = CAMBUS_CAMCTRL_AUTO_PAN; break;
        case CameraControl_Tilt:     v = props_.tilt;     bit = CAMBUS_CAMCTRL_AUTO_TILT; break;
        case CameraControl_Roll:     v = props_.roll;     bit = CAMBUS_CAMCTRL_AUTO_ROLL; break;
        case CameraControl_Zoom:     v = props_.zoom;     bit = CAMBUS_CAMCTRL_AUTO_ZOOM; break;
        case CameraControl_Exposure: v = props_.exposure; bit = CAMBUS_CAMCTRL_AUTO_EXPOSURE; break;
        case CameraControl_Iris:     v = props_.iris;     bit = CAMBUS_CAMCTRL_AUTO_IRIS; break;
        case CameraControl_Focus:    v = props_.focus;    bit = CAMBUS_CAMCTRL_AUTO_FOCUS; break;
        case kAutoExposurePriorityPropId:
            v = props_.low_light_comp;
            bit = CAMBUS_CAMCTRL_LOW_LIGHT_COMP;
            break;
        default: return E_PROP_ID_UNSUPPORTED;
    }

    *pVal = v;
    *pFlags = (props_.cam_ctrl_auto_mask & bit) ? CameraControl_Flags_Auto : CameraControl_Flags_Manual;
    return S_OK;
}

} // namespace cambus
