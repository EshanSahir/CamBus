#include <windows.h>
#include <dshow.h>
#include <objbase.h>
#include <atomic>
#include <cstring>
#include <new>

#include "cambus_filter.h"
#include "com_base.h"
#include "guids.h"

namespace {

HMODULE g_hModule = nullptr;

class CamBusClassFactory final : public IClassFactory {
public:
    CamBusClassFactory() noexcept { cambus::DllAddRef(); }
    ~CamBusClassFactory() noexcept { cambus::DllRelease(); }

    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID riid, void** ppv) override {
        if (!ppv) return E_POINTER;
        if (IsEqualIID(riid, IID_IUnknown) || IsEqualIID(riid, IID_IClassFactory)) {
            *ppv = static_cast<IClassFactory*>(this);
            AddRef();
            return S_OK;
        }
        *ppv = nullptr;
        return E_NOINTERFACE;
    }

    ULONG STDMETHODCALLTYPE AddRef() override {
        return refCount_.fetch_add(1, std::memory_order_relaxed) + 1;
    }

    ULONG STDMETHODCALLTYPE Release() override {
        const ULONG count = refCount_.fetch_sub(1, std::memory_order_acq_rel) - 1;
        if (count == 0) {
            delete this;
        }
        return count;
    }

    HRESULT STDMETHODCALLTYPE CreateInstance(IUnknown* pUnkOuter, REFIID riid, void** ppv) override {
        if (!ppv) return E_POINTER;
        *ppv = nullptr;
        if (pUnkOuter) return CLASS_E_NOAGGREGATION;

        auto* filter = new (std::nothrow) cambus::CamBusFilter();
        if (!filter) return E_OUTOFMEMORY;

        const HRESULT hr = filter->QueryInterface(riid, ppv);
        filter->Release();
        return hr;
    }

    HRESULT STDMETHODCALLTYPE LockServer(BOOL fLock) override {
        if (fLock) cambus::DllAddRef();
        else cambus::DllRelease();
        return S_OK;
    }

private:
    std::atomic<ULONG> refCount_{1};
};

bool FormatGuidString(REFGUID guid, wchar_t* out, size_t cch) noexcept {
    return StringFromGUID2(guid, out, static_cast<int>(cch)) > 0;
}

LSTATUS SetRegString(HKEY root, const wchar_t* subkey, const wchar_t* valueName, const wchar_t* data) noexcept {
    HKEY hKey = nullptr;
    const LSTATUS st = RegCreateKeyExW(
        root, subkey, 0, nullptr, REG_OPTION_NON_VOLATILE, KEY_SET_VALUE | KEY_CREATE_SUB_KEY, nullptr, &hKey, nullptr);
    if (st != ERROR_SUCCESS) return st;

    const DWORD bytes = static_cast<DWORD>((wcslen(data) + 1) * sizeof(wchar_t));
    const LSTATUS setSt = RegSetValueExW(hKey, valueName, 0, REG_SZ, reinterpret_cast<const BYTE*>(data), bytes);
    RegCloseKey(hKey);
    return setSt;
}

void RegisterWithFilterMapper(HKEY classesRootKey, const wchar_t* clsidStr) noexcept {
    // Redirect HKCR temporarily so IFilterMapper2 writes FilterData into the exact chosen hive (HKLM or HKCU)
    const LSTATUS ovr = RegOverridePredefKey(HKEY_CLASSES_ROOT, classesRootKey);

    const HRESULT hrInit = CoInitializeEx(nullptr, COINIT_APARTMENTTHREADED);
    const bool needUninit = (hrInit == S_OK || hrInit == S_FALSE);

    if (SUCCEEDED(hrInit) || hrInit == RPC_E_CHANGED_MODE) {
        IFilterMapper2* mapper = nullptr;
        if (SUCCEEDED(CoCreateInstance(CLSID_FilterMapper2, nullptr, CLSCTX_INPROC_SERVER,
                                       IID_IFilterMapper2, reinterpret_cast<void**>(&mapper))) && mapper)
        {
            static const REGPINTYPES pinTypes[] = {
                { &MEDIATYPE_Video, &MEDIASUBTYPE_NV12 },
                { &MEDIATYPE_Video, &MEDIASUBTYPE_YUY2 },
                { &MEDIATYPE_Video, &MEDIASUBTYPE_RGB24 },
            };
            REGFILTERPINS2 pinInfo{};
            pinInfo.dwFlags = REG_PINFLAG_B_OUTPUT;
            pinInfo.cInstances = 1;
            pinInfo.nMediaTypes = static_cast<UINT>(std::size(pinTypes));
            pinInfo.lpMediaType = pinTypes;
            pinInfo.nMediums = 0;
            pinInfo.lpMedium = nullptr;
            pinInfo.clsPinCategory = &cambus::CAMBUS_PIN_CATEGORY_CAPTURE;

            REGFILTER2 rf2{};
            rf2.dwVersion = 2;
            rf2.dwMerit = MERIT_DO_NOT_USE;
            rf2.cPins2 = 1;
            rf2.rgPins2 = &pinInfo;

            IMoniker* moniker = nullptr;
            if (SUCCEEDED(mapper->RegisterFilter(
                    cambus::CLSID_CamBusVideoSource,
                    cambus::kCamBusFilterName,
                    &moniker,
                    &CLSID_VideoInputDeviceCategory,
                    clsidStr,
                    &rf2)) && moniker)
            {
                moniker->Release();
            }
            mapper->Release();
        }
    }

    if (needUninit) CoUninitialize();
    if (ovr == ERROR_SUCCESS) {
        RegOverridePredefKey(HKEY_CLASSES_ROOT, nullptr);
    }
}

HRESULT RegisterInHive(HKEY baseHive) noexcept {
    HKEY classesRoot = nullptr;
    LSTATUS st = RegOpenKeyExW(
        baseHive, L"Software\\Classes", 0, KEY_READ | KEY_WRITE | KEY_CREATE_SUB_KEY, &classesRoot);
    if (st != ERROR_SUCCESS) {
        return HRESULT_FROM_WIN32(st);
    }

    wchar_t dllPath[4096]{};
    const DWORD pathLen = GetModuleFileNameW(g_hModule, dllPath, static_cast<DWORD>(std::size(dllPath)));
    if (pathLen == 0 || pathLen >= std::size(dllPath)) {
        RegCloseKey(classesRoot);
        return HRESULT_FROM_WIN32(GetLastError());
    }

    wchar_t clsidStr[64]{};
    wchar_t catStr[64]{};
    if (!FormatGuidString(cambus::CLSID_CamBusVideoSource, clsidStr, std::size(clsidStr)) ||
        !FormatGuidString(CLSID_VideoInputDeviceCategory, catStr, std::size(catStr)))
    {
        RegCloseKey(classesRoot);
        return E_FAIL;
    }

    wchar_t clsidSubkey[160]{};
    wchar_t inprocSubkey[192]{};
    wchar_t instanceSubkey[256]{};
    swprintf_s(clsidSubkey, L"CLSID\\%s", clsidStr);
    swprintf_s(inprocSubkey, L"CLSID\\%s\\InprocServer32", clsidStr);
    swprintf_s(instanceSubkey, L"CLSID\\%s\\Instance\\%s", catStr, clsidStr);

    st = SetRegString(classesRoot, clsidSubkey, nullptr, cambus::kCamBusFilterName);
    if (st == ERROR_SUCCESS) st = SetRegString(classesRoot, inprocSubkey, nullptr, dllPath);
    if (st == ERROR_SUCCESS) st = SetRegString(classesRoot, inprocSubkey, L"ThreadingModel", L"Both");
    if (st == ERROR_SUCCESS) st = SetRegString(classesRoot, instanceSubkey, L"FriendlyName", cambus::kCamBusFilterName);
    if (st == ERROR_SUCCESS) st = SetRegString(classesRoot, instanceSubkey, L"CLSID", clsidStr);

    if (st == ERROR_SUCCESS) {
        RegisterWithFilterMapper(classesRoot, clsidStr);
    }

    RegCloseKey(classesRoot);
    return HRESULT_FROM_WIN32(st);
}

void UnregisterInHive(HKEY baseHive) noexcept {
    HKEY classesRoot = nullptr;
    if (RegOpenKeyExW(baseHive, L"Software\\Classes", 0, KEY_READ | KEY_WRITE, &classesRoot) != ERROR_SUCCESS) {
        return;
    }

    wchar_t clsidStr[64]{};
    wchar_t catStr[64]{};
    if (FormatGuidString(cambus::CLSID_CamBusVideoSource, clsidStr, std::size(clsidStr)) &&
        FormatGuidString(CLSID_VideoInputDeviceCategory, catStr, std::size(catStr)))
    {
        wchar_t clsidSubkey[160]{};
        wchar_t instanceSubkey[256]{};
        swprintf_s(clsidSubkey, L"CLSID\\%s", clsidStr);
        swprintf_s(instanceSubkey, L"CLSID\\%s\\Instance\\%s", catStr, clsidStr);

        RegDeleteTreeW(classesRoot, instanceSubkey);
        RegDeleteTreeW(classesRoot, clsidSubkey);
    }

    RegCloseKey(classesRoot);
}

} // namespace

BOOL APIENTRY DllMain(HMODULE hModule, DWORD ulReasonForCall, LPVOID) {
    if (ulReasonForCall == DLL_PROCESS_ATTACH) {
        g_hModule = hModule;
        DisableThreadLibraryCalls(hModule);
    }
    return TRUE;
}

STDAPI DllCanUnloadNow() {
    return (cambus::g_dllLockCount.load(std::memory_order_acquire) == 0) ? S_OK : S_FALSE;
}

STDAPI DllGetClassObject(REFCLSID rclsid, REFIID riid, LPVOID* ppv) {
    if (!ppv) return E_POINTER;
    *ppv = nullptr;

    if (!IsEqualCLSID(rclsid, cambus::CLSID_CamBusVideoSource)) {
        return CLASS_E_CLASSNOTAVAILABLE;
    }

    auto* factory = new (std::nothrow) CamBusClassFactory();
    if (!factory) return E_OUTOFMEMORY;

    const HRESULT hr = factory->QueryInterface(riid, ppv);
    factory->Release();
    return hr;
}

STDAPI DllRegisterServer() {
    // Try HKLM first; fall back cleanly to HKCU when running non-elevated
    HRESULT hr = RegisterInHive(HKEY_LOCAL_MACHINE);
    if (hr == HRESULT_FROM_WIN32(ERROR_ACCESS_DENIED)) {
        hr = RegisterInHive(HKEY_CURRENT_USER);
    }
    return hr;
}

STDAPI DllUnregisterServer() {
    UnregisterInHive(HKEY_LOCAL_MACHINE);
    UnregisterInHive(HKEY_CURRENT_USER);
    return S_OK;
}
