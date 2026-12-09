#pragma once

#include <windows.h>
#include <dshow.h>
#include <atomic>

namespace cambus {

class EnumMediaTypes final : public IEnumMediaTypes {
public:
    explicit EnumMediaTypes(int startPos = 0) noexcept;
    ~EnumMediaTypes() noexcept;

    // IUnknown
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID riid, void** ppv) override;
    ULONG   STDMETHODCALLTYPE AddRef() override;
    ULONG   STDMETHODCALLTYPE Release() override;

    // IEnumMediaTypes
    HRESULT STDMETHODCALLTYPE Next(ULONG cMediaTypes, AM_MEDIA_TYPE** ppMediaTypes, ULONG* pcFetched) override;
    HRESULT STDMETHODCALLTYPE Skip(ULONG cMediaTypes) override;
    HRESULT STDMETHODCALLTYPE Reset() override;
    HRESULT STDMETHODCALLTYPE Clone(IEnumMediaTypes** ppEnum) override;

private:
    std::atomic<ULONG> refCount_{1};
    int                pos_{0};
};

} // namespace cambus
