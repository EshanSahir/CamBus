#pragma once

#include <windows.h>
#include <dshow.h>
#include <atomic>

namespace cambus {

class EnumPins final : public IEnumPins {
public:
    EnumPins(IPin* pin, int startPos = 0) noexcept;
    ~EnumPins() noexcept;

    // IUnknown
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID riid, void** ppv) override;
    ULONG   STDMETHODCALLTYPE AddRef() override;
    ULONG   STDMETHODCALLTYPE Release() override;

    // IEnumPins
    HRESULT STDMETHODCALLTYPE Next(ULONG cPins, IPin** ppPins, ULONG* pcFetched) override;
    HRESULT STDMETHODCALLTYPE Skip(ULONG cPins) override;
    HRESULT STDMETHODCALLTYPE Reset() override;
    HRESULT STDMETHODCALLTYPE Clone(IEnumPins** ppEnum) override;

private:
    std::atomic<ULONG> refCount_{1};
    IPin*              pin_{nullptr};
    int                pos_{0};
};

} // namespace cambus
