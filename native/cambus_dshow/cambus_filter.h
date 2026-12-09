#pragma once

#include <windows.h>
#include <dshow.h>
#include <atomic>
#include "com_base.h"
#include "cambus_pin.h"

namespace cambus {

class CamBusFilter final :
    public IBaseFilter,
    public IAMFilterMiscFlags,
    public IAMVideoProcAmp,
    public IAMCameraControl
{
public:
    CamBusFilter() noexcept;
    ~CamBusFilter() noexcept;

    CamBusFilter(const CamBusFilter&) = delete;
    CamBusFilter& operator=(const CamBusFilter&) = delete;

    bool IsStopped() const noexcept {
        return state_.load(std::memory_order_acquire) == State_Stopped;
    }

    // IUnknown
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID riid, void** ppv) override;
    ULONG   STDMETHODCALLTYPE AddRef() override;
    ULONG   STDMETHODCALLTYPE Release() override;

    // IPersist
    HRESULT STDMETHODCALLTYPE GetClassID(CLSID* pClassID) override;

    // IMediaFilter
    HRESULT STDMETHODCALLTYPE Stop() override;
    HRESULT STDMETHODCALLTYPE Pause() override;
    HRESULT STDMETHODCALLTYPE Run(REFERENCE_TIME tStart) override;
    HRESULT STDMETHODCALLTYPE GetState(DWORD dwMilliSecsTimeout, FILTER_STATE* State) override;
    HRESULT STDMETHODCALLTYPE SetSyncSource(IReferenceClock* pClock) override;
    HRESULT STDMETHODCALLTYPE GetSyncSource(IReferenceClock** pClock) override;

    // IBaseFilter
    HRESULT STDMETHODCALLTYPE EnumPins(IEnumPins** ppEnum) override;
    HRESULT STDMETHODCALLTYPE FindPin(LPCWSTR Id, IPin** ppPin) override;
    HRESULT STDMETHODCALLTYPE QueryFilterInfo(FILTER_INFO* pInfo) override;
    HRESULT STDMETHODCALLTYPE JoinFilterGraph(IFilterGraph* pGraph, LPCWSTR pName) override;
    HRESULT STDMETHODCALLTYPE QueryVendorInfo(LPWSTR* pVendorInfo) override;

    // IAMFilterMiscFlags
    ULONG STDMETHODCALLTYPE GetMiscFlags() override;

    // IAMVideoProcAmp
    HRESULT STDMETHODCALLTYPE GetRange(
        long Property, long* pMin, long* pMax,
        long* pSteppingDelta, long* pDefault, long* pCapsFlags) override;
    HRESULT STDMETHODCALLTYPE Set(long Property, long lValue, long Flags) override;
    HRESULT STDMETHODCALLTYPE Get(long Property, long* lValue, long* Flags) override;

    // IAMCameraControl (note: GetRange/Set/Get share signatures? No, IAMCameraControl has identical method names/signatures!)
    // Actually both IAMVideoProcAmp and IAMCameraControl have GetRange/Set/Get with identical parameter lists!
    // Use thin sub-interface dispatchers or verify they can share or disambiguate cleanly.

private:
    // Because IAMVideoProcAmp and IAMCameraControl share identical method names and signatures,
    // we host lightweight sub-objects forwarding to helper methods on CamBusFilter.
    class VideoProcAmpImpl final : public IAMVideoProcAmp {
    public:
        explicit VideoProcAmpImpl(CamBusFilter* owner) noexcept : owner_(owner) {}
        HRESULT STDMETHODCALLTYPE QueryInterface(REFIID riid, void** ppv) override { return owner_->QueryInterface(riid, ppv); }
        ULONG   STDMETHODCALLTYPE AddRef() override { return owner_->AddRef(); }
        ULONG   STDMETHODCALLTYPE Release() override { return owner_->Release(); }
        HRESULT STDMETHODCALLTYPE GetRange(long p, long* minV, long* maxV, long* step, long* def, long* flags) override {
            return owner_->ProcAmpGetRange(p, minV, maxV, step, def, flags);
        }
        HRESULT STDMETHODCALLTYPE Set(long p, long val, long flags) override {
            return owner_->ProcAmpSet(p, val, flags);
        }
        HRESULT STDMETHODCALLTYPE Get(long p, long* val, long* flags) override {
            return owner_->ProcAmpGet(p, val, flags);
        }
    private:
        CamBusFilter* owner_;
    };

    class CameraControlImpl final : public IAMCameraControl {
    public:
        explicit CameraControlImpl(CamBusFilter* owner) noexcept : owner_(owner) {}
        HRESULT STDMETHODCALLTYPE QueryInterface(REFIID riid, void** ppv) override { return owner_->QueryInterface(riid, ppv); }
        ULONG   STDMETHODCALLTYPE AddRef() override { return owner_->AddRef(); }
        ULONG   STDMETHODCALLTYPE Release() override { return owner_->Release(); }
        HRESULT STDMETHODCALLTYPE GetRange(long p, long* minV, long* maxV, long* step, long* def, long* flags) override {
            return owner_->CamCtrlGetRange(p, minV, maxV, step, def, flags);
        }
        HRESULT STDMETHODCALLTYPE Set(long p, long val, long flags) override {
            return owner_->CamCtrlSet(p, val, flags);
        }
        HRESULT STDMETHODCALLTYPE Get(long p, long* val, long* flags) override {
            return owner_->CamCtrlGet(p, val, flags);
        }
    private:
        CamBusFilter* owner_;
    };

    HRESULT ProcAmpGetRange(long prop, long* pMin, long* pMax, long* pStep, long* pDef, long* pFlags) noexcept;
    HRESULT ProcAmpSet(long prop, long val, long flags) noexcept;
    HRESULT ProcAmpGet(long prop, long* pVal, long* pFlags) noexcept;

    HRESULT CamCtrlGetRange(long prop, long* pMin, long* pMax, long* pStep, long* pDef, long* pFlags) noexcept;
    HRESULT CamCtrlSet(long prop, long val, long flags) noexcept;
    HRESULT CamCtrlGet(long prop, long* pVal, long* pFlags) noexcept;

    void InitDefaultProps() noexcept;

    std::atomic<ULONG>        refCount_{1};
    std::atomic<FILTER_STATE> state_{State_Stopped};
    CriticalSection           stateLock_;
    CriticalSection           propsLock_;

    IFilterGraph*             graph_ = nullptr; // Weak ref per DirectShow COM rules
    wchar_t                   filterName_[128]{};
    IReferenceClock*          clock_ = nullptr;

    CamBusPin                 pin_;
    VideoProcAmpImpl          procAmp_{this};
    CameraControlImpl         camCtrl_{this};
    CAMBUS_CONTROL_PROPS      props_{};
};

} // namespace cambus
