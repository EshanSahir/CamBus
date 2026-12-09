#pragma once

#include <windows.h>
#include <dshow.h>
#include <dvdmedia.h>
#include <cstdint>
#include <vector>

namespace cambus {

enum class PixelFormat : uint32_t {
    NV12  = 0, // Primary: MEDIASUBTYPE_NV12 ('21VN')
    YUY2  = 1, // Secondary: MEDIASUBTYPE_YUY2 ('2YUY')
    RGB24 = 2, // Fallback: MEDIASUBTYPE_RGB24
};

struct VideoMode {
    uint32_t    width;
    uint32_t    height;
    uint32_t    fps;
    PixelFormat format;
    bool        topDownRgb = false; // RGB24 only: false = bottom-up (+H), true = top-down (-H)
};

// Standard capability table (ordered strictly: NV12 -> YUY2 -> RGB24)
const std::vector<VideoMode>& GetSupportedVideoModes();
int GetMediaTypeCount();

// Build AM_MEDIA_TYPE for a given VideoMode (allocated via CoTaskMemAlloc)
HRESULT BuildVideoMediaType(const VideoMode& mode, AM_MEDIA_TYPE** ppmt);
HRESULT BuildVideoMediaTypeByIndex(int index, AM_MEDIA_TYPE** ppmt);
HRESULT FillVideoStreamConfigCaps(int index, VIDEO_STREAM_CONFIG_CAPS* pScc);

// Validate and parse an incoming AM_MEDIA_TYPE into VideoMode
bool ParseAndValidateMediaType(const AM_MEDIA_TYPE* pmt, VideoMode* outMode);

// Compute exact image buffer size in bytes for a VideoMode
uint32_t ComputeFrameByteSize(const VideoMode& mode);

// Self-contained AM_MEDIA_TYPE lifetime helpers (no strmbase dependency)
void FreeMediaTypeContent(AM_MEDIA_TYPE& mt) noexcept;
void DeleteMediaType(AM_MEDIA_TYPE* pmt) noexcept;
HRESULT CopyMediaType(AM_MEDIA_TYPE* pDest, const AM_MEDIA_TYPE* pSrc) noexcept;
AM_MEDIA_TYPE* CreateMediaTypeCopy(const AM_MEDIA_TYPE* pSrc) noexcept;

} // namespace cambus
