#include <windows.h>
#include <dshow.h>
#include <cstdio>
#include <cstring>
#include <vector>
#include "../include/cambus_shm_abi.h"
#include "guids.h"
#include "media_types.h"

namespace {

class TestMemInputPin final : public IMemInputPin, public IPin {
public:
    explicit TestMemInputPin(HRESULT (*onSample)(IMediaSample*, void*), void* ctx) noexcept
        : onSample_(onSample), ctx_(ctx) {}
    ~TestMemInputPin() noexcept {
        if (alloc_) alloc_->Release();
        if (peer_) peer_->Release();
        cambus::FreeMediaTypeContent(mt_);
    }

    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID riid, void** ppv) override {
        if (!ppv) return E_POINTER;
        if (IsEqualIID(riid, IID_IUnknown) || IsEqualIID(riid, IID_IPin)) {
            *ppv = static_cast<IPin*>(this);
        } else if (IsEqualIID(riid, IID_IMemInputPin)) {
            *ppv = static_cast<IMemInputPin*>(this);
        } else {
            *ppv = nullptr;
            return E_NOINTERFACE;
        }
        AddRef();
        return S_OK;
    }
    ULONG STDMETHODCALLTYPE AddRef() override { return ++ref_; }
    ULONG STDMETHODCALLTYPE Release() override {
        ULONG r = --ref_;
        if (r == 0) delete this;
        return r;
    }

    // IPin
    HRESULT STDMETHODCALLTYPE Connect(IPin*, const AM_MEDIA_TYPE*) override { return E_NOTIMPL; }
    HRESULT STDMETHODCALLTYPE ReceiveConnection(IPin* pConnector, const AM_MEDIA_TYPE* pmt) override {
        if (!pConnector || !pmt) return E_POINTER;
        if (peer_) peer_->Release();
        peer_ = pConnector;
        peer_->AddRef();
        cambus::FreeMediaTypeContent(mt_);
        return cambus::CopyMediaType(&mt_, pmt);
    }
    HRESULT STDMETHODCALLTYPE Disconnect() override {
        if (peer_) { peer_->Release(); peer_ = nullptr; }
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE ConnectedTo(IPin** pPin) override {
        if (!pPin) return E_POINTER;
        *pPin = peer_;
        if (peer_) peer_->AddRef();
        return peer_ ? S_OK : VFW_E_NOT_CONNECTED;
    }
    HRESULT STDMETHODCALLTYPE ConnectionMediaType(AM_MEDIA_TYPE* pmt) override {
        return cambus::CopyMediaType(pmt, &mt_);
    }
    HRESULT STDMETHODCALLTYPE QueryPinInfo(PIN_INFO* pInfo) override {
        if (!pInfo) return E_POINTER;
        std::memset(pInfo, 0, sizeof(*pInfo));
        pInfo->dir = PINDIR_INPUT;
        wcscpy_s(pInfo->achName, L"In");
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE QueryDirection(PIN_DIRECTION* pPinDir) override {
        *pPinDir = PINDIR_INPUT;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE QueryId(LPWSTR* Id) override {
        auto* p = static_cast<wchar_t*>(CoTaskMemAlloc(6));
        wcscpy_s(p, 3, L"In");
        *Id = p;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE QueryAccept(const AM_MEDIA_TYPE*) override { return S_OK; }
    HRESULT STDMETHODCALLTYPE EnumMediaTypes(IEnumMediaTypes**) override { return E_NOTIMPL; }
    HRESULT STDMETHODCALLTYPE QueryInternalConnections(IPin**, ULONG*) override { return E_NOTIMPL; }
    HRESULT STDMETHODCALLTYPE EndOfStream() override { return S_OK; }
    HRESULT STDMETHODCALLTYPE BeginFlush() override { return S_OK; }
    HRESULT STDMETHODCALLTYPE EndFlush() override { return S_OK; }
    HRESULT STDMETHODCALLTYPE NewSegment(REFERENCE_TIME, REFERENCE_TIME, double) override { return S_OK; }

    // IMemInputPin
    HRESULT STDMETHODCALLTYPE GetAllocator(IMemAllocator** ppAllocator) override {
        if (!ppAllocator) return E_POINTER;
        if (!alloc_) {
            HRESULT hr = CoCreateInstance(CLSID_MemoryAllocator, nullptr, CLSCTX_INPROC_SERVER,
                                          IID_IMemAllocator, reinterpret_cast<void**>(&alloc_));
            if (FAILED(hr)) return hr;
        }
        *ppAllocator = alloc_;
        alloc_->AddRef();
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE NotifyAllocator(IMemAllocator* pAllocator, BOOL) override {
        if (alloc_) alloc_->Release();
        alloc_ = pAllocator;
        if (alloc_) alloc_->AddRef();
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetAllocatorRequirements(ALLOCATOR_PROPERTIES* pProps) override {
        if (!pProps) return E_POINTER;
        std::memset(pProps, 0, sizeof(*pProps));
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE Receive(IMediaSample* pSample) override {
        return onSample_ ? onSample_(pSample, ctx_) : S_OK;
    }
    HRESULT STDMETHODCALLTYPE ReceiveMultiple(IMediaSample** pSamples, long nSamples, long* nProcessed) override {
        long done = 0;
        for (long i = 0; i < nSamples; ++i) {
            if (SUCCEEDED(Receive(pSamples[i]))) ++done;
        }
        if (nProcessed) *nProcessed = done;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE ReceiveCanBlock() override { return S_FALSE; }

private:
    ULONG ref_ = 1;
    IPin* peer_ = nullptr;
    IMemAllocator* alloc_ = nullptr;
    AM_MEDIA_TYPE mt_{};
    HRESULT (*onSample_)(IMediaSample*, void*) = nullptr;
    void* ctx_ = nullptr;
};

struct CaptureStats {
    HANDLE eventDone = nullptr;
    LONG count = 0;
    long firstLen = 0;
    uint8_t firstByte = 0;
    LONG liveMatchCount = 0;
};

HRESULT OnSample(IMediaSample* s, void* ctx) {
    auto* st = static_cast<CaptureStats*>(ctx);
    BYTE* ptr = nullptr;
    if (SUCCEEDED(s->GetPointer(&ptr)) && ptr) {
        const long len = s->GetActualDataLength();
        if (st->count == 0) {
            st->firstLen = len;
            st->firstByte = ptr[0];
        }
        if (len >= 64 && ptr[0] == 0xA5 && ptr[1000] == 0xA5) {
            InterlockedIncrement(&st->liveMatchCount);
        }
    }
    if (InterlockedIncrement(&st->count) >= 3) {
        SetEvent(st->eventDone);
    }
    return S_OK;
}

} // namespace

int wmain(int argc, wchar_t** argv) {
    if (argc < 2) {
        std::printf("Usage: dshow_smoke_test <path-to-dll>\n");
        return 2;
    }

    SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32);
    CoInitializeEx(nullptr, COINIT_MULTITHREADED);

    wchar_t fullDllPath[MAX_PATH]{};
    if (GetFullPathNameW(argv[1], MAX_PATH, fullDllPath, nullptr) == 0) {
        std::printf("GetFullPathNameW failed: %lu\n", GetLastError());
        return 1;
    }

    HMODULE mod = LoadLibraryExW(
        fullDllPath,
        nullptr,
        LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32);
    if (!mod) {
        std::printf("LoadLibraryExW failed: %lu\n", GetLastError());
        return 1;
    }

    using FnDllGetClassObject = HRESULT(STDAPICALLTYPE*)(REFCLSID, REFIID, LPVOID*);
    using FnDllCanUnloadNow = HRESULT(STDAPICALLTYPE*)();
    auto fnGetClassObject = reinterpret_cast<FnDllGetClassObject>(GetProcAddress(mod, "DllGetClassObject"));
    auto fnCanUnloadNow = reinterpret_cast<FnDllCanUnloadNow>(GetProcAddress(mod, "DllCanUnloadNow"));
    if (!fnGetClassObject || !fnCanUnloadNow) {
        std::printf("Missing COM exports\n");
        return 1;
    }

    IClassFactory* factory = nullptr;
    if (FAILED(fnGetClassObject(cambus::CLSID_CamBusVideoSource, IID_IClassFactory, reinterpret_cast<void**>(&factory)))) {
        std::printf("DllGetClassObject failed\n");
        return 1;
    }

    IBaseFilter* filter = nullptr;
    if (FAILED(factory->CreateInstance(nullptr, IID_IBaseFilter, reinterpret_cast<void**>(&filter)))) {
        std::printf("CreateInstance(IBaseFilter) failed\n");
        return 1;
    }
    factory->Release();

    // 1. Check IAMFilterMiscFlags
    IAMFilterMiscFlags* misc = nullptr;
    if (FAILED(filter->QueryInterface(IID_IAMFilterMiscFlags, reinterpret_cast<void**>(&misc))) ||
        misc->GetMiscFlags() != AM_FILTER_MISC_FLAGS_IS_SOURCE)
    {
        std::printf("IAMFilterMiscFlags failed\n");
        return 1;
    }
    misc->Release();

    // 2. Check IAMVideoProcAmp & IAMCameraControl
    IAMVideoProcAmp* procAmp = nullptr;
    IAMCameraControl* camCtrl = nullptr;
    if (FAILED(filter->QueryInterface(IID_IAMVideoProcAmp, reinterpret_cast<void**>(&procAmp))) ||
        FAILED(filter->QueryInterface(IID_IAMCameraControl, reinterpret_cast<void**>(&camCtrl))))
    {
        std::printf("ProcAmp/CamCtrl QI failed\n");
        return 1;
    }
    long val = 0, flags = 0;
    if (FAILED(procAmp->Set(VideoProcAmp_Brightness, 25, VideoProcAmp_Flags_Manual)) ||
        FAILED(procAmp->Get(VideoProcAmp_Brightness, &val, &flags)) || val != 25)
    {
        std::printf("ProcAmp Set/Get failed\n");
        return 1;
    }
    if (FAILED(camCtrl->Set(CameraControl_Zoom, 150, CameraControl_Flags_Manual)) ||
        FAILED(camCtrl->Get(CameraControl_Zoom, &val, &flags)) || val != 150)
    {
        std::printf("CamCtrl Set/Get failed\n");
        return 1;
    }
    procAmp->Release();
    camCtrl->Release();

    // 3. EnumPins -> IPin -> IKsPropertySet & IAMStreamConfig
    IEnumPins* enumPins = nullptr;
    IPin* pin = nullptr;
    ULONG fetched = 0;
    if (FAILED(filter->EnumPins(&enumPins)) || enumPins->Next(1, &pin, &fetched) != S_OK || !pin) {
        std::printf("EnumPins failed\n");
        return 1;
    }
    enumPins->Release();

    IKsPropertySet* ksProp = nullptr;
    GUID cat{};
    DWORD retBytes = 0;
    if (FAILED(pin->QueryInterface(IID_IKsPropertySet, reinterpret_cast<void**>(&ksProp))) ||
        FAILED(ksProp->Get(cambus::CAMBUS_AMPROPSETID_Pin, AMPROPERTY_PIN_CATEGORY, nullptr, 0, &cat, sizeof(cat), &retBytes)) ||
        !IsEqualGUID(cat, cambus::CAMBUS_PIN_CATEGORY_CAPTURE))
    {
        std::printf("IKsPropertySet PIN_CATEGORY_CAPTURE failed\n");
        return 1;
    }
    ksProp->Release();

    IAMStreamConfig* sc = nullptr;
    int capCount = 0, capSize = 0;
    AM_MEDIA_TYPE* pmt0 = nullptr;
    std::vector<BYTE> scc(sizeof(VIDEO_STREAM_CONFIG_CAPS));
    if (FAILED(pin->QueryInterface(IID_IAMStreamConfig, reinterpret_cast<void**>(&sc))) ||
        FAILED(sc->GetNumberOfCapabilities(&capCount, &capSize)) || capCount <= 0 ||
        FAILED(sc->GetStreamCaps(0, &pmt0, scc.data())) ||
        !IsEqualGUID(pmt0->subtype, MEDIASUBTYPE_NV12))
    {
        std::printf("IAMStreamConfig NV12 primary check failed\n");
        return 1;
    }
    cambus::DeleteMediaType(pmt0);
    sc->Release();

    // 4. Connect to mock sink, Run, verify placeholder frames + SHM live frames
    IReferenceClock* sysClock = nullptr;
    CoCreateInstance(CLSID_SystemClock, nullptr, CLSCTX_INPROC_SERVER, IID_IReferenceClock, reinterpret_cast<void**>(&sysClock));
    filter->SetSyncSource(sysClock);

    CaptureStats stats{};
    stats.eventDone = CreateEventW(nullptr, TRUE, FALSE, nullptr);
    auto* sink = new TestMemInputPin(&OnSample, &stats);

    if (FAILED(pin->Connect(sink, nullptr))) {
        std::printf("Pin Connect failed\n");
        return 1;
    }

    FILTER_STATE fs = State_Stopped;
    if (FAILED(filter->Pause()) || filter->GetState(0, &fs) != VFW_S_CANT_CUE || fs != State_Paused) {
        std::printf("Pause/GetState VFW_S_CANT_CUE check failed\n");
        return 1;
    }

    REFERENCE_TIME now = 0;
    sysClock->GetTime(&now);
    if (FAILED(filter->Run(now))) {
        std::printf("Run failed\n");
        return 1;
    }

    if (WaitForSingleObject(stats.eventDone, 3000) != WAIT_OBJECT_0) {
        std::printf("Timed out waiting for 3 streaming samples (count=%ld)\n", stats.count);
        return 1;
    }

    // 5. Create synthetic Local\CamBusRing and verify live SHM frame + active_consumers
    HANDLE hMap = CreateFileMappingW(
        INVALID_HANDLE_VALUE, nullptr, PAGE_READWRITE, 0,
        static_cast<DWORD>(cambus_shm_total_size(CAMBUS_DEFAULT_MAX_SLOT_BYTES)),
        CAMBUS_SHM_NAME_W);
    auto* hdr = static_cast<CAMBUS_SHM_HEADER*>(MapViewOfFile(hMap, FILE_MAP_ALL_ACCESS, 0, 0, 0));
    std::memset(hdr, 0, CAMBUS_SHM_HEADER_SIZE);
    hdr->magic = CAMBUS_SHM_MAGIC;
    hdr->version = CAMBUS_SHM_VERSION;
    hdr->header_bytes = CAMBUS_SHM_HEADER_SIZE;
    hdr->max_slot_bytes = CAMBUS_DEFAULT_MAX_SLOT_BYTES;
    hdr->server_alive = 1;
    hdr->client_connected = 1;
    hdr->meta[0].width = 1280;
    hdr->meta[0].height = 720;
    hdr->meta[0].fourcc = CAMBUS_FOURCC_NV12;
    hdr->meta[0].stride = 1280;
    hdr->meta[0].payload_bytes = 1280 * 720 * 3 / 2;
    uint8_t* slot0 = reinterpret_cast<uint8_t*>(hdr) + cambus_shm_slot_offset(CAMBUS_DEFAULT_MAX_SLOT_BYTES, 0);
    std::memset(slot0, 0xA5, hdr->meta[0].payload_bytes);
    hdr->latest_slot = 0;
    InterlockedIncrement(reinterpret_cast<volatile LONG*>(&hdr->frame_counter));

    Sleep(350);
    const LONG consumersWhileRunning = hdr->active_consumers;
    const uint64_t pollMsWhileRunning = hdr->last_consumer_poll_ms;

    // Tamper test: corrupt slot metadata & latest_slot, verify streaming keeps running safely
    hdr->meta[0].width = 0xFFFFFFFFu;
    hdr->meta[0].height = 0xFFFFFFFFu;
    hdr->meta[0].payload_bytes = 0x7FFFFFFFu;
    hdr->latest_slot = 99;
    InterlockedIncrement(reinterpret_cast<volatile LONG*>(&hdr->frame_counter));
    Sleep(120);

    filter->Stop();
    const LONG consumersAfterStop = hdr->active_consumers;

    IAMDroppedFrames* dropped = nullptr;
    long notDropped = 0;
    if (SUCCEEDED(pin->QueryInterface(IID_IAMDroppedFrames, reinterpret_cast<void**>(&dropped)))) {
        dropped->GetNumNotDropped(&notDropped);
        dropped->Release();
    }

    pin->Disconnect();
    pin->Release();
    sink->Release();
    filter->SetSyncSource(nullptr);
    sysClock->Release();
    filter->Release();

    UnmapViewOfFile(hdr);
    CloseHandle(hMap);
    CloseHandle(stats.eventDone);

    const HRESULT canUnload = fnCanUnloadNow();
    FreeLibrary(mod);
    CoUninitialize();

    std::printf("PASS: samples=%ld firstLen=%ld liveMatches=%ld pollMs=%llu active_running=%ld active_stopped=%ld canUnload=%s\n",
                notDropped, stats.firstLen, stats.liveMatchCount,
                static_cast<unsigned long long>(pollMsWhileRunning),
                consumersWhileRunning, consumersAfterStop,
                (canUnload == S_OK) ? "S_OK" : "S_FALSE");
    return (notDropped >= 3 && stats.liveMatchCount >= 1 && pollMsWhileRunning > 0 &&
            consumersWhileRunning >= 1 && consumersAfterStop == 0 && canUnload == S_OK) ? 0 : 1;
}
