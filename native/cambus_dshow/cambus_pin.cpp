#include "cambus_pin.h"
#include "cambus_filter.h"
#include "enum_media_types.h"
#include "guids.h"
#include "nv12_convert.h"

#include <algorithm>
#include <cstring>
#include <new>

namespace cambus {

namespace {

bool IsPinCategoryQuery(REFGUID guidPropSet, DWORD dwPropID, DWORD cbPropData, bool isQuerySupported) noexcept {
    if (IsEqualGUID(guidPropSet, CAMBUS_AMPROPSETID_Pin) && dwPropID == AMPROPERTY_PIN_CATEGORY) {
        return true;
    }
    if (IsEqualGUID(guidPropSet, CAMBUS_KSPROPSETID_Pin)) {
        // KSPROPERTY_PIN_CATEGORY == 11; also tolerate AMPROPERTY_PIN_CATEGORY (0) if caller asks for GUID size
        if (dwPropID == 11u) return true;
        if (dwPropID == AMPROPERTY_PIN_CATEGORY && (isQuerySupported || cbPropData == 0 || cbPropData >= sizeof(GUID))) {
            return true;
        }
    }
    return false;
}

bool MediaTypeMatchesConstraint(const AM_MEDIA_TYPE* candidate, const AM_MEDIA_TYPE* constraint) noexcept {
    if (!constraint) return true;
    if (!IsEqualGUID(constraint->majortype, GUID_NULL) &&
        !IsEqualGUID(constraint->majortype, candidate->majortype)) {
        return false;
    }
    if (!IsEqualGUID(constraint->subtype, GUID_NULL) &&
        !IsEqualGUID(constraint->subtype, candidate->subtype)) {
        return false;
    }
    if (!IsEqualGUID(constraint->formattype, GUID_NULL) &&
        !IsEqualGUID(constraint->formattype, candidate->formattype)) {
        return false;
    }
    return true;
}

#ifndef CREATE_WAITABLE_TIMER_HIGH_RESOLUTION
#define CREATE_WAITABLE_TIMER_HIGH_RESOLUTION 0x00000002
#endif

} // namespace

CamBusPin::CamBusPin(CamBusFilter* filter) noexcept : filter_(filter) {
    stopEvent_ = CreateEventW(nullptr, TRUE, FALSE, nullptr);
    runEvent_ = CreateEventW(nullptr, TRUE, FALSE, nullptr);
}

CamBusPin::~CamBusPin() noexcept {
    Inactive();
    CleanupConnection();
    SetClock(nullptr);
    if (runEvent_) {
        CloseHandle(runEvent_);
        runEvent_ = nullptr;
    }
    if (stopEvent_) {
        CloseHandle(stopEvent_);
        stopEvent_ = nullptr;
    }
}

HRESULT STDMETHODCALLTYPE CamBusPin::QueryInterface(REFIID riid, void** ppv) {
    if (!ppv) return E_POINTER;

    if (IsEqualIID(riid, IID_IUnknown) || IsEqualIID(riid, IID_IPin)) {
        *ppv = static_cast<IPin*>(this);
    } else if (IsEqualIID(riid, IID_IAMStreamConfig)) {
        *ppv = static_cast<IAMStreamConfig*>(this);
    } else if (IsEqualIID(riid, IID_IKsPropertySet)) {
        *ppv = static_cast<IKsPropertySet*>(this);
    } else if (IsEqualIID(riid, IID_IAMDroppedFrames)) {
        *ppv = static_cast<IAMDroppedFrames*>(this);
    } else if (IsEqualIID(riid, IID_IQualityControl)) {
        *ppv = static_cast<IQualityControl*>(this);
    } else {
        *ppv = nullptr;
        return E_NOINTERFACE;
    }

    AddRef();
    return S_OK;
}

ULONG STDMETHODCALLTYPE CamBusPin::AddRef() {
    return filter_->AddRef();
}

ULONG STDMETHODCALLTYPE CamBusPin::Release() {
    return filter_->Release();
}

void CamBusPin::SetClock(IReferenceClock* clock) noexcept {
    AutoLock lock(clockLock_);
    if (clock_ == clock) return;
    if (clock_) clock_->Release();
    clock_ = clock;
    if (clock_) clock_->AddRef();
}

REFERENCE_TIME CamBusPin::GetCurrentClockTime(bool* hasClock) noexcept {
    IReferenceClock* clk = nullptr;
    {
        AutoLock lock(clockLock_);
        clk = clock_;
        if (clk) clk->AddRef();
    }

    REFERENCE_TIME now = 0;
    if (clk) {
        const HRESULT hr = clk->GetTime(&now);
        clk->Release();
        if (SUCCEEDED(hr)) {
            if (hasClock) *hasClock = true;
            return now;
        }
    }

    if (hasClock) *hasClock = false;
    LARGE_INTEGER freq{}, counter{};
    QueryPerformanceFrequency(&freq);
    QueryPerformanceCounter(&counter);
    if (freq.QuadPart > 0) {
        return static_cast<REFERENCE_TIME>((counter.QuadPart * 10000000LL) / freq.QuadPart);
    }
    return static_cast<REFERENCE_TIME>(GetTickCount64()) * 10000LL;
}

HRESULT CamBusPin::Active() noexcept {
    {
        AutoLock lock(lock_);
        if (!connectedPin_ || !memInputPin_ || !allocator_) {
            return S_OK; // Unconnected pin does nothing in Active
        }

        if (!allocatorCommitted_) {
            const HRESULT hr = allocator_->Commit();
            if (FAILED(hr)) return hr;
            allocatorCommitted_ = true;
        }

        framesDelivered_.store(0, std::memory_order_relaxed);
        framesDropped_.store(0, std::memory_order_relaxed);
        shm_.SetConsumerActive(true);
        shm_.NotifyRequestedFormat(activeMode_);

        if (!workerThread_) {
            ResetEvent(stopEvent_);
            ResetEvent(runEvent_);
            workerThread_ = CreateThread(nullptr, 0, &CamBusPin::StreamingThreadProc, this, 0, nullptr);
            if (!workerThread_) {
                shm_.SetConsumerActive(false);
                allocator_->Decommit();
                allocatorCommitted_ = false;
                return HRESULT_FROM_WIN32(GetLastError());
            }
        }
    }
    return S_OK;
}

HRESULT CamBusPin::Run(REFERENCE_TIME tStart) noexcept {
    streamStartTime_.store(tStart, std::memory_order_release);
    const HRESULT hr = Active();
    if (FAILED(hr)) return hr;
    if (runEvent_) {
        SetEvent(runEvent_);
    }
    return S_OK;
}

HRESULT CamBusPin::PauseFromRun() noexcept {
    if (runEvent_) {
        ResetEvent(runEvent_);
    }
    return S_OK;
}

HRESULT CamBusPin::Inactive() noexcept {
    HANDLE threadToWait = nullptr;
    IMemAllocator* allocToDecommit = nullptr;

    {
        AutoLock lock(lock_);
        if (stopEvent_) SetEvent(stopEvent_);
        if (runEvent_) ResetEvent(runEvent_);

        if (allocatorCommitted_ && allocator_) {
            allocToDecommit = allocator_;
            allocToDecommit->AddRef();
            allocatorCommitted_ = false;
        }
        threadToWait = workerThread_;
        workerThread_ = nullptr;
    }

    if (allocToDecommit) {
        allocToDecommit->Decommit();
        allocToDecommit->Release();
    }

    if (threadToWait) {
        WaitForSingleObject(threadToWait, 5000);
        CloseHandle(threadToWait);
    }

    shm_.SetConsumerActive(false);
    return S_OK;
}

HRESULT CamBusPin::NegotiateAndConnect(IPin* pReceivePin, const AM_MEDIA_TYPE* pmt) noexcept {
    VideoMode chosenMode{};
    AM_MEDIA_TYPE* chosenMt = nullptr;

    // 1. If caller supplied a full video media type, try it directly
    if (pmt && ParseAndValidateMediaType(pmt, &chosenMode)) {
        chosenMt = CreateMediaTypeCopy(pmt);
        if (!chosenMt) return E_OUTOFMEMORY;
        const HRESULT hr = pReceivePin->ReceiveConnection(this, chosenMt);
        if (FAILED(hr)) {
            DeleteMediaType(chosenMt);
            return hr;
        }
    } else {
        // 2. Try preferredMode_ first if it matches any partial constraint
        bool connected = false;
        {
            AM_MEDIA_TYPE* prefMt = nullptr;
            if (SUCCEEDED(BuildVideoMediaType(preferredMode_, &prefMt)) && prefMt) {
                if (MediaTypeMatchesConstraint(prefMt, pmt)) {
                    if (SUCCEEDED(pReceivePin->ReceiveConnection(this, prefMt))) {
                        chosenMt = prefMt;
                        chosenMode = preferredMode_;
                        connected = true;
                    }
                }
                if (!connected) DeleteMediaType(prefMt);
            }
        }

        // 3. Otherwise walk our priority-ordered capability table (NV12 -> YUY2 -> RGB24)
        if (!connected) {
            const auto& modes = GetSupportedVideoModes();
            for (const auto& candidate : modes) {
                AM_MEDIA_TYPE* tryMt = nullptr;
                if (FAILED(BuildVideoMediaType(candidate, &tryMt)) || !tryMt) continue;
                if (!MediaTypeMatchesConstraint(tryMt, pmt)) {
                    DeleteMediaType(tryMt);
                    continue;
                }
                if (SUCCEEDED(pReceivePin->ReceiveConnection(this, tryMt))) {
                    chosenMt = tryMt;
                    chosenMode = candidate;
                    connected = true;
                    break;
                }
                DeleteMediaType(tryMt);
            }
        }

        if (!connected || !chosenMt) {
            return VFW_E_NO_ACCEPTABLE_TYPES;
        }
    }

    IMemInputPin* memInput = nullptr;
    HRESULT hr = pReceivePin->QueryInterface(IID_IMemInputPin, reinterpret_cast<void**>(&memInput));
    if (FAILED(hr) || !memInput) {
        pReceivePin->Disconnect();
        DeleteMediaType(chosenMt);
        return FAILED(hr) ? hr : E_NOINTERFACE;
    }

    hr = DecideAllocator(memInput, chosenMode);
    if (FAILED(hr)) {
        memInput->Release();
        pReceivePin->Disconnect();
        DeleteMediaType(chosenMt);
        return hr;
    }

    connectedPin_ = pReceivePin;
    connectedPin_->AddRef();
    memInputPin_ = memInput;
    CopyMediaType(&connectedMt_, chosenMt);
    hasConnectedMt_ = true;
    activeMode_ = chosenMode;
    preferredMode_ = chosenMode;
    DeleteMediaType(chosenMt);
    return S_OK;
}

HRESULT CamBusPin::DecideAllocator(IMemInputPin* pMemInputPin, const VideoMode& mode) noexcept {
    ALLOCATOR_PROPERTIES req{};
    pMemInputPin->GetAllocatorRequirements(&req);

    const long neededBytes = static_cast<long>(ComputeFrameByteSize(mode));
    if (req.cBuffers < 3) req.cBuffers = 3;
    if (req.cbBuffer < neededBytes) req.cbBuffer = neededBytes;
    if (req.cbAlign < 16) req.cbAlign = 16;

    IMemAllocator* pAlloc = nullptr;
    HRESULT hr = pMemInputPin->GetAllocator(&pAlloc);
    if (FAILED(hr) || !pAlloc) {
        hr = CoCreateInstance(
            CLSID_MemoryAllocator,
            nullptr,
            CLSCTX_INPROC_SERVER,
            IID_IMemAllocator,
            reinterpret_cast<void**>(&pAlloc));
        if (FAILED(hr) || !pAlloc) {
            return FAILED(hr) ? hr : E_OUTOFMEMORY;
        }
    }

    ALLOCATOR_PROPERTIES actual{};
    hr = pAlloc->SetProperties(&req, &actual);
    if (FAILED(hr) || actual.cbBuffer < neededBytes) {
        pAlloc->Release();
        return FAILED(hr) ? hr : VFW_E_BADALIGN;
    }

    hr = pMemInputPin->NotifyAllocator(pAlloc, FALSE);
    if (FAILED(hr)) {
        pAlloc->Release();
        return hr;
    }

    if (allocator_) allocator_->Release();
    allocator_ = pAlloc;
    return S_OK;
}

void CamBusPin::CleanupConnection() noexcept {
    if (allocator_) {
        if (allocatorCommitted_) {
            allocator_->Decommit();
            allocatorCommitted_ = false;
        }
        allocator_->Release();
        allocator_ = nullptr;
    }
    if (memInputPin_) {
        memInputPin_->Release();
        memInputPin_ = nullptr;
    }
    if (connectedPin_) {
        connectedPin_->Release();
        connectedPin_ = nullptr;
    }
    if (hasConnectedMt_) {
        FreeMediaTypeContent(connectedMt_);
        hasConnectedMt_ = false;
    }
}

HRESULT STDMETHODCALLTYPE CamBusPin::Connect(IPin* pReceivePin, const AM_MEDIA_TYPE* pmt) {
    if (!pReceivePin) return E_POINTER;
    AutoLock lock(lock_);
    if (!filter_->IsStopped()) return VFW_E_NOT_STOPPED;
    if (connectedPin_) return VFW_E_ALREADY_CONNECTED;
    return NegotiateAndConnect(pReceivePin, pmt);
}

HRESULT STDMETHODCALLTYPE CamBusPin::ReceiveConnection(IPin*, const AM_MEDIA_TYPE*) {
    return E_UNEXPECTED; // Output pin never accepts incoming Connect()
}

HRESULT STDMETHODCALLTYPE CamBusPin::Disconnect() {
    AutoLock lock(lock_);
    if (!filter_->IsStopped()) return VFW_E_NOT_STOPPED;
    if (!connectedPin_) return S_FALSE;
    CleanupConnection();
    return S_OK;
}

HRESULT STDMETHODCALLTYPE CamBusPin::ConnectedTo(IPin** pPin) {
    if (!pPin) return E_POINTER;
    AutoLock lock(lock_);
    if (!connectedPin_) {
        *pPin = nullptr;
        return VFW_E_NOT_CONNECTED;
    }
    *pPin = connectedPin_;
    connectedPin_->AddRef();
    return S_OK;
}

HRESULT STDMETHODCALLTYPE CamBusPin::ConnectionMediaType(AM_MEDIA_TYPE* pmt) {
    if (!pmt) return E_POINTER;
    AutoLock lock(lock_);
    if (!connectedPin_ || !hasConnectedMt_) {
        std::memset(pmt, 0, sizeof(AM_MEDIA_TYPE));
        return VFW_E_NOT_CONNECTED;
    }
    return CopyMediaType(pmt, &connectedMt_);
}

HRESULT STDMETHODCALLTYPE CamBusPin::QueryPinInfo(PIN_INFO* pInfo) {
    if (!pInfo) return E_POINTER;
    pInfo->pFilter = static_cast<IBaseFilter*>(filter_);
    pInfo->pFilter->AddRef();
    pInfo->dir = PINDIR_OUTPUT;
    wcsncpy_s(pInfo->achName, kCamBusPinName, _TRUNCATE);
    return S_OK;
}

HRESULT STDMETHODCALLTYPE CamBusPin::QueryDirection(PIN_DIRECTION* pPinDir) {
    if (!pPinDir) return E_POINTER;
    *pPinDir = PINDIR_OUTPUT;
    return S_OK;
}

HRESULT STDMETHODCALLTYPE CamBusPin::QueryId(LPWSTR* Id) {
    if (!Id) return E_POINTER;
    const size_t bytes = (wcslen(kCamBusPinId) + 1) * sizeof(wchar_t);
    auto* buf = static_cast<wchar_t*>(CoTaskMemAlloc(bytes));
    if (!buf) {
        *Id = nullptr;
        return E_OUTOFMEMORY;
    }
    std::memcpy(buf, kCamBusPinId, bytes);
    *Id = buf;
    return S_OK;
}

HRESULT STDMETHODCALLTYPE CamBusPin::QueryAccept(const AM_MEDIA_TYPE* pmt) {
    if (!pmt) return E_POINTER;
    return ParseAndValidateMediaType(pmt, nullptr) ? S_OK : S_FALSE;
}

HRESULT STDMETHODCALLTYPE CamBusPin::EnumMediaTypes(IEnumMediaTypes** ppEnum) {
    if (!ppEnum) return E_POINTER;
    auto* enumMt = new (std::nothrow) cambus::EnumMediaTypes(0);
    if (!enumMt) {
        *ppEnum = nullptr;
        return E_OUTOFMEMORY;
    }
    *ppEnum = enumMt;
    return S_OK;
}

HRESULT STDMETHODCALLTYPE CamBusPin::QueryInternalConnections(IPin**, ULONG*) {
    return E_NOTIMPL;
}

HRESULT STDMETHODCALLTYPE CamBusPin::EndOfStream() {
    return E_UNEXPECTED;
}

HRESULT STDMETHODCALLTYPE CamBusPin::BeginFlush() {
    return E_UNEXPECTED;
}

HRESULT STDMETHODCALLTYPE CamBusPin::EndFlush() {
    return E_UNEXPECTED;
}

HRESULT STDMETHODCALLTYPE CamBusPin::NewSegment(REFERENCE_TIME, REFERENCE_TIME, double) {
    return E_UNEXPECTED;
}

HRESULT STDMETHODCALLTYPE CamBusPin::SetFormat(AM_MEDIA_TYPE* pmt) {
    AutoLock lock(lock_);
    if (!pmt) {
        if (!filter_->IsStopped()) return VFW_E_NOT_STOPPED;
        preferredMode_ = VideoMode{ 1280, 720, 30, PixelFormat::NV12, false };
        if (!connectedPin_) activeMode_ = preferredMode_;
        shm_.NotifyRequestedFormat(preferredMode_);
        return S_OK;
    }

    VideoMode newMode{};
    if (!ParseAndValidateMediaType(pmt, &newMode)) {
        return VFW_E_INVALIDMEDIATYPE;
    }

    if (connectedPin_) {
        if (!filter_->IsStopped()) return VFW_E_NOT_STOPPED;
        const HRESULT hr = connectedPin_->QueryAccept(pmt);
        if (hr != S_OK) return VFW_E_TYPE_NOT_ACCEPTED;

        FreeMediaTypeContent(connectedMt_);
        CopyMediaType(&connectedMt_, pmt);
        hasConnectedMt_ = true;
        activeMode_ = newMode;
    } else {
        activeMode_ = newMode;
    }

    preferredMode_ = newMode;
    shm_.NotifyRequestedFormat(newMode);
    return S_OK;
}

HRESULT STDMETHODCALLTYPE CamBusPin::GetFormat(AM_MEDIA_TYPE** ppmt) {
    if (!ppmt) return E_POINTER;
    AutoLock lock(lock_);
    if (connectedPin_ && hasConnectedMt_) {
        *ppmt = CreateMediaTypeCopy(&connectedMt_);
        return *ppmt ? S_OK : E_OUTOFMEMORY;
    }
    return BuildVideoMediaType(preferredMode_, ppmt);
}

HRESULT STDMETHODCALLTYPE CamBusPin::GetNumberOfCapabilities(int* piCount, int* piSize) {
    if (!piCount || !piSize) return E_POINTER;
    *piCount = GetMediaTypeCount();
    *piSize = sizeof(VIDEO_STREAM_CONFIG_CAPS);
    return S_OK;
}

HRESULT STDMETHODCALLTYPE CamBusPin::GetStreamCaps(int iIndex, AM_MEDIA_TYPE** ppmt, BYTE* pSCC) {
    if (!ppmt || !pSCC) return E_POINTER;
    *ppmt = nullptr;

    const int count = GetMediaTypeCount();
    if (iIndex < 0) return E_INVALIDARG;
    if (iIndex >= count) return S_FALSE;

    HRESULT hr = FillVideoStreamConfigCaps(iIndex, reinterpret_cast<VIDEO_STREAM_CONFIG_CAPS*>(pSCC));
    if (FAILED(hr)) return hr;

    hr = BuildVideoMediaTypeByIndex(iIndex, ppmt);
    return hr;
}

HRESULT STDMETHODCALLTYPE CamBusPin::Set(
    REFGUID guidPropSet, DWORD dwPropID,
    LPVOID, DWORD, LPVOID, DWORD)
{
    if (IsPinCategoryQuery(guidPropSet, dwPropID, 0, true)) {
        return E_ACCESSDENIED; // Pin category is read-only
    }
    if (IsEqualGUID(guidPropSet, CAMBUS_AMPROPSETID_Pin) ||
        IsEqualGUID(guidPropSet, CAMBUS_KSPROPSETID_Pin)) {
        return E_PROP_ID_UNSUPPORTED;
    }
    return E_PROP_SET_UNSUPPORTED;
}

HRESULT STDMETHODCALLTYPE CamBusPin::Get(
    REFGUID guidPropSet, DWORD dwPropID,
    LPVOID, DWORD,
    LPVOID pPropData, DWORD cbPropData,
    DWORD* pcbReturned)
{
    if (!IsPinCategoryQuery(guidPropSet, dwPropID, cbPropData, false)) {
        if (IsEqualGUID(guidPropSet, CAMBUS_AMPROPSETID_Pin) ||
            IsEqualGUID(guidPropSet, CAMBUS_KSPROPSETID_Pin)) {
            return E_PROP_ID_UNSUPPORTED;
        }
        return E_PROP_SET_UNSUPPORTED;
    }

    if (pcbReturned) {
        *pcbReturned = sizeof(GUID);
    }
    if (!pPropData) {
        return (cbPropData == 0 && pcbReturned != nullptr) ? S_OK : E_POINTER;
    }
    if (cbPropData < sizeof(GUID)) {
        return HRESULT_FROM_WIN32(ERROR_INSUFFICIENT_BUFFER);
    }

    std::memcpy(pPropData, &CAMBUS_PIN_CATEGORY_CAPTURE, sizeof(GUID));
    return S_OK;
}

HRESULT STDMETHODCALLTYPE CamBusPin::QuerySupported(
    REFGUID guidPropSet, DWORD dwPropID,
    DWORD* pTypeSupport)
{
    if (!IsPinCategoryQuery(guidPropSet, dwPropID, 0, true)) {
        if (IsEqualGUID(guidPropSet, CAMBUS_AMPROPSETID_Pin) ||
            IsEqualGUID(guidPropSet, CAMBUS_KSPROPSETID_Pin)) {
            return E_PROP_ID_UNSUPPORTED;
        }
        return E_PROP_SET_UNSUPPORTED;
    }
    if (pTypeSupport) {
        *pTypeSupport = KSPROPERTY_SUPPORT_GET;
    }
    return S_OK;
}

HRESULT STDMETHODCALLTYPE CamBusPin::GetNumDropped(long* plDropped) {
    if (!plDropped) return E_POINTER;
    uint32_t shmDropped = 0;
    shm_.GetTelemetry(&shmDropped, nullptr);
    *plDropped = framesDropped_.load(std::memory_order_relaxed) + static_cast<long>(shmDropped);
    return S_OK;
}

HRESULT STDMETHODCALLTYPE CamBusPin::GetNumNotDropped(long* plNotDropped) {
    if (!plNotDropped) return E_POINTER;
    *plNotDropped = framesDelivered_.load(std::memory_order_relaxed);
    return S_OK;
}

HRESULT STDMETHODCALLTYPE CamBusPin::GetDroppedInfo(long, long*, long* plNumCopied) {
    if (plNumCopied) *plNumCopied = 0;
    return S_OK;
}

HRESULT STDMETHODCALLTYPE CamBusPin::GetAverageFrameSize(long* plAverageSize) {
    if (!plAverageSize) return E_POINTER;
    AutoLock lock(lock_);
    *plAverageSize = static_cast<long>(ComputeFrameByteSize(activeMode_));
    return S_OK;
}

HRESULT STDMETHODCALLTYPE CamBusPin::Notify(IBaseFilter*, Quality) {
    return S_OK;
}

HRESULT STDMETHODCALLTYPE CamBusPin::SetSink(IQualityControl*) {
    return S_OK;
}

DWORD WINAPI CamBusPin::StreamingThreadProc(LPVOID param) noexcept {
    auto* self = static_cast<CamBusPin*>(param);
    if (self) self->StreamingLoop();
    return 0;
}

void CamBusPin::StreamingLoop() noexcept {
    HANDLE waitTimer = CreateWaitableTimerExW(
        nullptr, nullptr, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS);
    if (!waitTimer) {
        waitTimer = CreateWaitableTimerW(nullptr, FALSE, nullptr);
    }

    std::vector<uint8_t> shmScratch;
    std::vector<uint8_t> placeholderNv12;
    uint64_t frameIndex = 0;
    REFERENCE_TIME nextTick100ns = 0;

    while (true) {
        const HANDLE waitStart[2] = { stopEvent_, runEvent_ };
        const DWORD startRes = WaitForMultipleObjects(2, waitStart, FALSE, INFINITE);
        if (startRes == WAIT_OBJECT_0 || startRes == WAIT_FAILED) {
            break; // Stop signaled
        }

        // Snapshot active mode and interfaces safely
        VideoMode mode{};
        IMemAllocator* alloc = nullptr;
        IMemInputPin* memIn = nullptr;
        {
            AutoLock lock(lock_);
            mode = activeMode_;
            alloc = allocator_;
            memIn = memInputPin_;
            if (alloc) alloc->AddRef();
            if (memIn) memIn->AddRef();
        }

        if (!alloc || !memIn) {
            if (alloc) alloc->Release();
            if (memIn) memIn->Release();
            break;
        }

        const uint32_t fps = std::clamp(mode.fps, 1u, 120u);
        const REFERENCE_TIME frameDur100ns = 10000000LL / static_cast<REFERENCE_TIME>(fps);

        if (nextTick100ns == 0) {
            nextTick100ns = GetCurrentClockTime();
        }

        IMediaSample* pSample = nullptr;
        const HRESULT hrBuf = alloc->GetBuffer(&pSample, nullptr, nullptr, 0);
        if (FAILED(hrBuf) || !pSample) {
            alloc->Release();
            memIn->Release();
            // Decommit() unblocks GetBuffer on Stop; check if stopping
            if (WaitForSingleObject(stopEvent_, 0) == WAIT_OBJECT_0) break;
            Sleep(5);
            continue;
        }

        BYTE* pDst = nullptr;
        const long dstCapacity = pSample->GetSize();
        const uint32_t requiredBytes = ComputeFrameByteSize(mode);
        if (SUCCEEDED(pSample->GetPointer(&pDst)) && pDst &&
            dstCapacity >= static_cast<long>(requiredBytes))
        {
            const ShmReadResult shmRes = shm_.ReadLatestFrame(shmScratch);
            bool converted = false;

            if (shmRes.status == ShmFrameStatus::LiveFrame &&
                shmRes.fourcc == CAMBUS_FOURCC_NV12)
            {
                converted = ConvertNv12ToTarget(
                    shmScratch.data(),
                    static_cast<uint32_t>(shmScratch.size()),
                    shmRes.width,
                    shmRes.height,
                    shmRes.stride,
                    pDst,
                    static_cast<uint32_t>(dstCapacity),
                    mode);
            }

            if (!converted) {
                const char* msg = "CONNECTING REMOTE CAMERA...";
                switch (shmRes.status) {
                    case ShmFrameStatus::NoServer:         msg = "WAITING FOR CAMBUS SERVER..."; break;
                    case ShmFrameStatus::Reconnecting:     msg = "RECONNECTING TO SERVER..."; break;
                    case ShmFrameStatus::WaitingForClient: msg = "WAITING FOR REMOTE CLIENT..."; break;
                    case ShmFrameStatus::WakingCamera:     msg = "WAKING REMOTE CAMERA..."; break;
                    case ShmFrameStatus::LiveFrame:        msg = "STREAM FORMAT ADAPTING..."; break;
                }
                const size_t phSize = static_cast<size_t>(mode.width) * mode.height * 3u / 2u;
                placeholderNv12.resize(phSize);
                RenderPlaceholderNv12(placeholderNv12.data(), mode.width, mode.height, msg, frameIndex);
                ConvertNv12ToTarget(
                    placeholderNv12.data(),
                    static_cast<uint32_t>(placeholderNv12.size()),
                    mode.width,
                    mode.height,
                    mode.width,
                    pDst,
                    static_cast<uint32_t>(dstCapacity),
                    mode);
            }

            pSample->SetActualDataLength(static_cast<long>(requiredBytes));
            pSample->SetSyncPoint(TRUE);
            pSample->SetDiscontinuity(frameIndex == 0 ? TRUE : FALSE);
            pSample->SetPreroll(FALSE);

            // Timestamp strictly from Server local IReferenceClock (relative to Run tStart)
            const REFERENCE_TIME now100ns = GetCurrentClockTime();
            const REFERENCE_TIME tStart = streamStartTime_.load(std::memory_order_acquire);
            REFERENCE_TIME rtStart = now100ns - tStart;
            if (rtStart < 0) rtStart = 0;
            REFERENCE_TIME rtStop = rtStart + frameDur100ns;
            pSample->SetTime(&rtStart, &rtStop);

            const HRESULT hrRecv = memIn->Receive(pSample);
            if (SUCCEEDED(hrRecv)) {
                framesDelivered_.fetch_add(1, std::memory_order_relaxed);
            } else {
                framesDropped_.fetch_add(1, std::memory_order_relaxed);
            }
        } else {
            framesDropped_.fetch_add(1, std::memory_order_relaxed);
        }

        pSample->Release();
        alloc->Release();
        memIn->Release();

        ++frameIndex;
        nextTick100ns += frameDur100ns;
        const REFERENCE_TIME after100ns = GetCurrentClockTime();
        REFERENCE_TIME wait100ns = nextTick100ns - after100ns;

        // If we fell behind by more than 2 frames, resync pacing clock
        if (wait100ns < -2 * frameDur100ns) {
            nextTick100ns = after100ns;
            wait100ns = 0;
        }

        if (wait100ns > 1000LL) {
            if (waitTimer) {
                LARGE_INTEGER due{};
                due.QuadPart = -wait100ns; // relative 100ns intervals
                SetWaitableTimer(waitTimer, &due, 0, nullptr, nullptr, FALSE);
                const HANDLE waitHandles[2] = { stopEvent_, waitTimer };
                if (WaitForMultipleObjects(2, waitHandles, FALSE, INFINITE) == WAIT_OBJECT_0) {
                    break;
                }
            } else {
                const DWORD ms = static_cast<DWORD>(wait100ns / 10000LL);
                if (ms > 0 && WaitForSingleObject(stopEvent_, ms) == WAIT_OBJECT_0) {
                    break;
                }
            }
        } else if (WaitForSingleObject(stopEvent_, 0) == WAIT_OBJECT_0) {
            break;
        }
    }

    if (waitTimer) {
        CloseHandle(waitTimer);
    }
}

} // namespace cambus
