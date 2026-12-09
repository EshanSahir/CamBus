#pragma once

#include <windows.h>
#include <dshow.h>
#include <atomic>
#include <vector>
#include "com_base.h"
#include "media_types.h"
#include "shm_reader.h"

namespace cambus {

class CamBusFilter;

class CamBusPin final :
    public IPin,
    public IAMStreamConfig,
    public IKsPropertySet,
    public IAMDroppedFrames,
    public IQualityControl
{
public:
    explicit CamBusPin(CamBusFilter* filter) noexcept;
    ~CamBusPin() noexcept;

    CamBusPin(const CamBusPin&) = delete;
    CamBusPin& operator=(const CamBusPin&) = delete;

    // Lifecycle driven by CamBusFilter
    HRESULT Active() noexcept;
    HRESULT Run(REFERENCE_TIME tStart) noexcept;
    HRESULT PauseFromRun() noexcept;
    HRESULT Inactive() noexcept;
    void    SetClock(IReferenceClock* clock) noexcept;

    ShmReader& GetShmReader() noexcept { return shm_; }
    bool IsConnected() const noexcept { return connectedPin_ != nullptr; }

    // IUnknown (delegated to owning CamBusFilter)
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID riid, void** ppv) override;
    ULONG   STDMETHODCALLTYPE AddRef() override;
    ULONG   STDMETHODCALLTYPE Release() override;

    // IPin
    HRESULT STDMETHODCALLTYPE Connect(IPin* pReceivePin, const AM_MEDIA_TYPE* pmt) override;
    HRESULT STDMETHODCALLTYPE ReceiveConnection(IPin* pConnector, const AM_MEDIA_TYPE* pmt) override;
    HRESULT STDMETHODCALLTYPE Disconnect() override;
    HRESULT STDMETHODCALLTYPE ConnectedTo(IPin** pPin) override;
    HRESULT STDMETHODCALLTYPE ConnectionMediaType(AM_MEDIA_TYPE* pmt) override;
    HRESULT STDMETHODCALLTYPE QueryPinInfo(PIN_INFO* pInfo) override;
    HRESULT STDMETHODCALLTYPE QueryDirection(PIN_DIRECTION* pPinDir) override;
    HRESULT STDMETHODCALLTYPE QueryId(LPWSTR* Id) override;
    HRESULT STDMETHODCALLTYPE QueryAccept(const AM_MEDIA_TYPE* pmt) override;
    HRESULT STDMETHODCALLTYPE EnumMediaTypes(IEnumMediaTypes** ppEnum) override;
    HRESULT STDMETHODCALLTYPE QueryInternalConnections(IPin** apPin, ULONG* nPin) override;
    HRESULT STDMETHODCALLTYPE EndOfStream() override;
    HRESULT STDMETHODCALLTYPE BeginFlush() override;
    HRESULT STDMETHODCALLTYPE EndFlush() override;
    HRESULT STDMETHODCALLTYPE NewSegment(REFERENCE_TIME tStart, REFERENCE_TIME tStop, double dRate) override;

    // IAMStreamConfig
    HRESULT STDMETHODCALLTYPE SetFormat(AM_MEDIA_TYPE* pmt) override;
    HRESULT STDMETHODCALLTYPE GetFormat(AM_MEDIA_TYPE** ppmt) override;
    HRESULT STDMETHODCALLTYPE GetNumberOfCapabilities(int* piCount, int* piSize) override;
    HRESULT STDMETHODCALLTYPE GetStreamCaps(int iIndex, AM_MEDIA_TYPE** ppmt, BYTE* pSCC) override;

    // IKsPropertySet
    HRESULT STDMETHODCALLTYPE Set(
        REFGUID guidPropSet, DWORD dwPropID,
        LPVOID pInstanceData, DWORD cbInstanceData,
        LPVOID pPropData, DWORD cbPropData) override;
    HRESULT STDMETHODCALLTYPE Get(
        REFGUID guidPropSet, DWORD dwPropID,
        LPVOID pInstanceData, DWORD cbInstanceData,
        LPVOID pPropData, DWORD cbPropData,
        DWORD* pcbReturned) override;
    HRESULT STDMETHODCALLTYPE QuerySupported(
        REFGUID guidPropSet, DWORD dwPropID,
        DWORD* pTypeSupport) override;

    // IAMDroppedFrames
    HRESULT STDMETHODCALLTYPE GetNumDropped(long* plDropped) override;
    HRESULT STDMETHODCALLTYPE GetNumNotDropped(long* plNotDropped) override;
    HRESULT STDMETHODCALLTYPE GetDroppedInfo(long lSize, long* plArray, long* plNumCopied) override;
    HRESULT STDMETHODCALLTYPE GetAverageFrameSize(long* plAverageSize) override;

    // IQualityControl
    HRESULT STDMETHODCALLTYPE Notify(IBaseFilter* pSelf, Quality q) override;
    HRESULT STDMETHODCALLTYPE SetSink(IQualityControl* piqc) override;

private:
    HRESULT NegotiateAndConnect(IPin* pReceivePin, const AM_MEDIA_TYPE* pmt) noexcept;
    HRESULT DecideAllocator(IMemInputPin* pMemInputPin, const VideoMode& mode) noexcept;
    void    CleanupConnection() noexcept;

    static DWORD WINAPI StreamingThreadProc(LPVOID param) noexcept;
    void StreamingLoop() noexcept;
    REFERENCE_TIME GetCurrentClockTime(bool* hasClock = nullptr) noexcept;

    CamBusFilter*     filter_;
    mutable CriticalSection lock_;

    // Connection state
    IPin*             connectedPin_ = nullptr;
    IMemInputPin*     memInputPin_  = nullptr;
    IMemAllocator*    allocator_    = nullptr;
    AM_MEDIA_TYPE     connectedMt_{};
    bool              hasConnectedMt_ = false;

    VideoMode         preferredMode_{ 1280, 720, 30, PixelFormat::NV12, false };
    VideoMode         activeMode_{ 1280, 720, 30, PixelFormat::NV12, false };

    // Clock & streaming thread
    CriticalSection   clockLock_;
    IReferenceClock*  clock_ = nullptr;
    std::atomic<REFERENCE_TIME> streamStartTime_{0};

    HANDLE            stopEvent_ = nullptr;
    HANDLE            runEvent_  = nullptr;
    HANDLE            workerThread_ = nullptr;
    bool              allocatorCommitted_ = false;

    // Shared memory reader & telemetry
    ShmReader         shm_;
    std::atomic<LONG> framesDelivered_{0};
    std::atomic<LONG> framesDropped_{0};
};

} // namespace cambus
