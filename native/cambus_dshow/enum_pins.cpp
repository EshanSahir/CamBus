#include "enum_pins.h"
#include "com_base.h"
#include <new>

namespace cambus {

EnumPins::EnumPins(IPin* pin, int startPos) noexcept : pin_(pin), pos_(startPos) {
    DllAddRef();
    if (pin_) {
        pin_->AddRef();
    }
}

EnumPins::~EnumPins() noexcept {
    if (pin_) {
        pin_->Release();
        pin_ = nullptr;
    }
    DllRelease();
}

HRESULT STDMETHODCALLTYPE EnumPins::QueryInterface(REFIID riid, void** ppv) {
    if (!ppv) return E_POINTER;
    if (IsEqualIID(riid, IID_IUnknown) || IsEqualIID(riid, IID_IEnumPins)) {
        *ppv = static_cast<IEnumPins*>(this);
        AddRef();
        return S_OK;
    }
    *ppv = nullptr;
    return E_NOINTERFACE;
}

ULONG STDMETHODCALLTYPE EnumPins::AddRef() {
    return refCount_.fetch_add(1, std::memory_order_relaxed) + 1;
}

ULONG STDMETHODCALLTYPE EnumPins::Release() {
    const ULONG count = refCount_.fetch_sub(1, std::memory_order_acq_rel) - 1;
    if (count == 0) {
        delete this;
    }
    return count;
}

HRESULT STDMETHODCALLTYPE EnumPins::Next(ULONG cPins, IPin** ppPins, ULONG* pcFetched) {
    if (!ppPins) return E_POINTER;
    if (cPins != 1 && !pcFetched) return E_INVALIDARG;

    ULONG fetched = 0;
    if (pos_ == 0 && cPins > 0 && pin_) {
        ppPins[0] = pin_;
        pin_->AddRef();
        fetched = 1;
        pos_ = 1;
    }

    if (pcFetched) *pcFetched = fetched;
    return (fetched == cPins) ? S_OK : S_FALSE;
}

HRESULT STDMETHODCALLTYPE EnumPins::Skip(ULONG cPins) {
    if (cPins == 0) return S_OK;
    if (pos_ == 0 && cPins == 1) {
        pos_ = 1;
        return S_OK;
    }
    pos_ = 1;
    return S_FALSE;
}

HRESULT STDMETHODCALLTYPE EnumPins::Reset() {
    pos_ = 0;
    return S_OK;
}

HRESULT STDMETHODCALLTYPE EnumPins::Clone(IEnumPins** ppEnum) {
    if (!ppEnum) return E_POINTER;
    auto* clone = new (std::nothrow) EnumPins(pin_, pos_);
    if (!clone) {
        *ppEnum = nullptr;
        return E_OUTOFMEMORY;
    }
    *ppEnum = clone;
    return S_OK;
}

} // namespace cambus
