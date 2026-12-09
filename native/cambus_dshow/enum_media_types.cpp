#include "enum_media_types.h"
#include "com_base.h"
#include "media_types.h"

namespace cambus {

EnumMediaTypes::EnumMediaTypes(int startPos) noexcept : pos_(startPos) {
    DllAddRef();
}

EnumMediaTypes::~EnumMediaTypes() noexcept {
    DllRelease();
}

HRESULT STDMETHODCALLTYPE EnumMediaTypes::QueryInterface(REFIID riid, void** ppv) {
    if (!ppv) return E_POINTER;
    if (IsEqualIID(riid, IID_IUnknown) || IsEqualIID(riid, IID_IEnumMediaTypes)) {
        *ppv = static_cast<IEnumMediaTypes*>(this);
        AddRef();
        return S_OK;
    }
    *ppv = nullptr;
    return E_NOINTERFACE;
}

ULONG STDMETHODCALLTYPE EnumMediaTypes::AddRef() {
    return refCount_.fetch_add(1, std::memory_order_relaxed) + 1;
}

ULONG STDMETHODCALLTYPE EnumMediaTypes::Release() {
    const ULONG count = refCount_.fetch_sub(1, std::memory_order_acq_rel) - 1;
    if (count == 0) {
        delete this;
    }
    return count;
}

HRESULT STDMETHODCALLTYPE EnumMediaTypes::Next(
    ULONG cMediaTypes,
    AM_MEDIA_TYPE** ppMediaTypes,
    ULONG* pcFetched)
{
    if (!ppMediaTypes) return E_POINTER;
    if (cMediaTypes != 1 && !pcFetched) return E_INVALIDARG;

    ULONG fetched = 0;
    const int total = GetMediaTypeCount();

    while (fetched < cMediaTypes && pos_ < total) {
        AM_MEDIA_TYPE* pmt = nullptr;
        const HRESULT hr = BuildVideoMediaTypeByIndex(pos_, &pmt);
        if (FAILED(hr) || !pmt) {
            for (ULONG i = 0; i < fetched; ++i) {
                DeleteMediaType(ppMediaTypes[i]);
                ppMediaTypes[i] = nullptr;
            }
            if (pcFetched) *pcFetched = 0;
            return FAILED(hr) ? hr : E_OUTOFMEMORY;
        }
        ppMediaTypes[fetched] = pmt;
        ++fetched;
        ++pos_;
    }

    if (pcFetched) *pcFetched = fetched;
    return (fetched == cMediaTypes) ? S_OK : S_FALSE;
}

HRESULT STDMETHODCALLTYPE EnumMediaTypes::Skip(ULONG cMediaTypes) {
    const int total = GetMediaTypeCount();
    const int remain = total - pos_;
    if (cMediaTypes > static_cast<ULONG>(remain)) {
        pos_ = total;
        return S_FALSE;
    }
    pos_ += static_cast<int>(cMediaTypes);
    return S_OK;
}

HRESULT STDMETHODCALLTYPE EnumMediaTypes::Reset() {
    pos_ = 0;
    return S_OK;
}

HRESULT STDMETHODCALLTYPE EnumMediaTypes::Clone(IEnumMediaTypes** ppEnum) {
    if (!ppEnum) return E_POINTER;
    auto* clone = new (std::nothrow) EnumMediaTypes(pos_);
    if (!clone) {
        *ppEnum = nullptr;
        return E_OUTOFMEMORY;
    }
    *ppEnum = clone;
    return S_OK;
}

} // namespace cambus
