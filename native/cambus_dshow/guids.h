#pragma once

#include <windows.h>
#include <guiddef.h>

namespace cambus {

// {6D4B8C1E-9A2F-4E3D-8B7C-1F5A2E9C4D01}
// CLSID for CamBus Virtual Camera DirectShow Source Filter
inline constexpr GUID CLSID_CamBusVideoSource = {
    0x6d4b8c1e, 0x9a2f, 0x4e3d,
    { 0x8b, 0x7c, 0x1f, 0x5a, 0x2e, 0x9c, 0x4d, 0x01 }
};

inline constexpr wchar_t kCamBusFilterName[] = L"CamBus Virtual Camera";
inline constexpr wchar_t kCamBusPinName[]    = L"Capture";
inline constexpr wchar_t kCamBusPinId[]      = L"Capture";
inline constexpr wchar_t kCamBusVendorInfo[] = L"CamBus Virtual Camera Project";

// {9B00F101-1567-11D1-B3F1-00AA003761C5}
inline constexpr GUID CAMBUS_AMPROPSETID_Pin = {
    0x9b00f101, 0x1567, 0x11d1,
    { 0xb3, 0xf1, 0x00, 0xaa, 0x00, 0x37, 0x61, 0xc5 }
};

// {8C134960-51AD-11CF-878A-94F801C10000}
inline constexpr GUID CAMBUS_KSPROPSETID_Pin = {
    0x8c134960, 0x51ad, 0x11cf,
    { 0x87, 0x8a, 0x94, 0xf8, 0x01, 0xc1, 0x00, 0x00 }
};

// {FB6C4281-0353-11D1-905F-0000C0CC16BA}
inline constexpr GUID CAMBUS_PIN_CATEGORY_CAPTURE = {
    0xfb6c4281, 0x0353, 0x11d1,
    { 0x90, 0x5f, 0x00, 0x00, 0xc0, 0xcc, 0x16, 0xba }
};

} // namespace cambus
