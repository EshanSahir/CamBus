#include "media_types.h"

#include <cstring>
#include <algorithm>

namespace cambus {

namespace {

constexpr uint32_t kFourccNV12 = MAKEFOURCC('N', 'V', '1', '2');
constexpr uint32_t kFourccYUY2 = MAKEFOURCC('Y', 'U', 'Y', '2');

std::vector<VideoMode> BuildSupportedModes() {
    struct ResFps { uint32_t w; uint32_t h; uint32_t fps; };
    static constexpr ResFps kResList[] = {
        { 1280,  720, 30 },
        { 1920, 1080, 30 },
        { 1280,  720, 60 },
        { 1920, 1080, 60 },
        {  640,  480, 30 },
        {  640,  360, 30 },
    };
    static constexpr PixelFormat kFormats[] = {
        PixelFormat::NV12,
        PixelFormat::YUY2,
        PixelFormat::RGB24,
    };

    std::vector<VideoMode> modes;
    modes.reserve(std::size(kResList) * std::size(kFormats));
    // Priority order: all NV12 modes first, then YUY2, then RGB24
    for (PixelFormat fmt : kFormats) {
        for (const auto& rf : kResList) {
            modes.push_back(VideoMode{ rf.w, rf.h, rf.fps, fmt, false });
        }
    }
    return modes;
}

GUID SubtypeForFormat(PixelFormat fmt) noexcept {
    switch (fmt) {
        case PixelFormat::NV12:  return MEDIASUBTYPE_NV12;
        case PixelFormat::YUY2:  return MEDIASUBTYPE_YUY2;
        case PixelFormat::RGB24: return MEDIASUBTYPE_RGB24;
    }
    return MEDIASUBTYPE_NV12;
}

void FillBitmapInfoHeader(const VideoMode& mode, BITMAPINFOHEADER& bih) noexcept {
    std::memset(&bih, 0, sizeof(bih));
    bih.biSize = sizeof(BITMAPINFOHEADER);
    bih.biWidth = static_cast<LONG>(mode.width);
    bih.biPlanes = 1;
    bih.biSizeImage = ComputeFrameByteSize(mode);

    switch (mode.format) {
        case PixelFormat::NV12:
            bih.biHeight = static_cast<LONG>(mode.height); // Strictly +H top-down for NV12
            bih.biBitCount = 12;
            bih.biCompression = kFourccNV12;
            break;
        case PixelFormat::YUY2:
            bih.biHeight = static_cast<LONG>(mode.height); // Strictly +H top-down for YUY2
            bih.biBitCount = 16;
            bih.biCompression = kFourccYUY2;
            break;
        case PixelFormat::RGB24:
            bih.biHeight = mode.topDownRgb
                ? -static_cast<LONG>(mode.height)
                : static_cast<LONG>(mode.height);
            bih.biBitCount = 24;
            bih.biCompression = BI_RGB;
            break;
    }
}

} // namespace

const std::vector<VideoMode>& GetSupportedVideoModes() {
    static const std::vector<VideoMode> kModes = BuildSupportedModes();
    return kModes;
}

int GetMediaTypeCount() {
    return static_cast<int>(GetSupportedVideoModes().size());
}

uint32_t ComputeFrameByteSize(const VideoMode& mode) {
    const uint64_t w = mode.width;
    const uint64_t h = mode.height;
    switch (mode.format) {
        case PixelFormat::NV12:
            return static_cast<uint32_t>((w * h * 3ULL) / 2ULL);
        case PixelFormat::YUY2:
            return static_cast<uint32_t>(w * h * 2ULL);
        case PixelFormat::RGB24: {
            const uint64_t stride = (w * 3ULL + 3ULL) & ~3ULL;
            return static_cast<uint32_t>(stride * h);
        }
    }
    return 0;
}

HRESULT BuildVideoMediaType(const VideoMode& mode, AM_MEDIA_TYPE** ppmt) {
    if (!ppmt) return E_POINTER;
    *ppmt = nullptr;

    auto* pmt = static_cast<AM_MEDIA_TYPE*>(CoTaskMemAlloc(sizeof(AM_MEDIA_TYPE)));
    if (!pmt) return E_OUTOFMEMORY;
    std::memset(pmt, 0, sizeof(AM_MEDIA_TYPE));

    auto* vih = static_cast<VIDEOINFOHEADER*>(CoTaskMemAlloc(sizeof(VIDEOINFOHEADER)));
    if (!vih) {
        CoTaskMemFree(pmt);
        return E_OUTOFMEMORY;
    }
    std::memset(vih, 0, sizeof(VIDEOINFOHEADER));

    const uint32_t fps = std::clamp(mode.fps, 1u, 120u);
    const uint32_t imgSize = ComputeFrameByteSize(mode);

    vih->rcSource = { 0, 0, static_cast<LONG>(mode.width), static_cast<LONG>(mode.height) };
    vih->rcTarget = { 0, 0, static_cast<LONG>(mode.width), static_cast<LONG>(mode.height) };
    vih->AvgTimePerFrame = 10000000LL / static_cast<REFERENCE_TIME>(fps);
    vih->dwBitRate = static_cast<DWORD>(std::min<uint64_t>(
        static_cast<uint64_t>(imgSize) * 8ULL * fps, 0xFFFFFFFFULL));
    FillBitmapInfoHeader(mode, vih->bmiHeader);

    pmt->majortype = MEDIATYPE_Video;
    pmt->subtype = SubtypeForFormat(mode.format);
    pmt->bFixedSizeSamples = TRUE;
    pmt->bTemporalCompression = FALSE;
    pmt->lSampleSize = imgSize;
    pmt->formattype = FORMAT_VideoInfo;
    pmt->pUnk = nullptr;
    pmt->cbFormat = sizeof(VIDEOINFOHEADER);
    pmt->pbFormat = reinterpret_cast<BYTE*>(vih);

    *ppmt = pmt;
    return S_OK;
}

HRESULT BuildVideoMediaTypeByIndex(int index, AM_MEDIA_TYPE** ppmt) {
    const auto& modes = GetSupportedVideoModes();
    if (index < 0) return E_INVALIDARG;
    if (index >= static_cast<int>(modes.size())) return S_FALSE;
    return BuildVideoMediaType(modes[static_cast<size_t>(index)], ppmt);
}

HRESULT FillVideoStreamConfigCaps(int index, VIDEO_STREAM_CONFIG_CAPS* pScc) {
    if (!pScc) return E_POINTER;
    const auto& modes = GetSupportedVideoModes();
    if (index < 0) return E_INVALIDARG;
    if (index >= static_cast<int>(modes.size())) return S_FALSE;

    const VideoMode& mode = modes[static_cast<size_t>(index)];
    std::memset(pScc, 0, sizeof(VIDEO_STREAM_CONFIG_CAPS));

    pScc->guid = FORMAT_VideoInfo;
    pScc->VideoStandard = AnalogVideo_None;
    pScc->InputSize.cx = static_cast<LONG>(mode.width);
    pScc->InputSize.cy = static_cast<LONG>(mode.height);
    pScc->MinCroppingSize.cx = 320;
    pScc->MinCroppingSize.cy = 240;
    pScc->MaxCroppingSize.cx = 3840;
    pScc->MaxCroppingSize.cy = 2160;
    pScc->CropGranularityX = 2;
    pScc->CropGranularityY = 2;
    pScc->CropAlignX = 2;
    pScc->CropAlignY = 2;

    pScc->MinOutputSize.cx = 320;
    pScc->MinOutputSize.cy = 240;
    pScc->MaxOutputSize.cx = 3840;
    pScc->MaxOutputSize.cy = 2160;
    pScc->OutputGranularityX = 2;
    pScc->OutputGranularityY = 2;
    pScc->StretchTapsX = 1;
    pScc->StretchTapsY = 1;
    pScc->ShrinkTapsX = 1;
    pScc->ShrinkTapsY = 1;

    pScc->MinFrameInterval = 10000000LL / 60;  // 60 fps
    pScc->MaxFrameInterval = 10000000LL / 5;   // 5 fps

    const uint64_t frameBits = static_cast<uint64_t>(ComputeFrameByteSize(mode)) * 8ULL;
    pScc->MinBitsPerSecond = static_cast<LONG>(std::min<uint64_t>(frameBits * 5ULL, 0x7FFFFFFFULL));
    pScc->MaxBitsPerSecond = static_cast<LONG>(std::min<uint64_t>(frameBits * 60ULL, 0x7FFFFFFFULL));

    return S_OK;
}

bool ParseAndValidateMediaType(const AM_MEDIA_TYPE* pmt, VideoMode* outMode) {
    if (!pmt) return false;
    if (!IsEqualGUID(pmt->majortype, MEDIATYPE_Video)) return false;

    PixelFormat fmt{};
    if (IsEqualGUID(pmt->subtype, MEDIASUBTYPE_NV12)) {
        fmt = PixelFormat::NV12;
    } else if (IsEqualGUID(pmt->subtype, MEDIASUBTYPE_YUY2)) {
        fmt = PixelFormat::YUY2;
    } else if (IsEqualGUID(pmt->subtype, MEDIASUBTYPE_RGB24)) {
        fmt = PixelFormat::RGB24;
    } else {
        return false;
    }

    const BITMAPINFOHEADER* bih = nullptr;
    REFERENCE_TIME avgTime = 0;

    if (IsEqualGUID(pmt->formattype, FORMAT_VideoInfo)) {
        if (!pmt->pbFormat || pmt->cbFormat < sizeof(VIDEOINFOHEADER)) return false;
        const auto* vih = reinterpret_cast<const VIDEOINFOHEADER*>(pmt->pbFormat);
        bih = &vih->bmiHeader;
        avgTime = vih->AvgTimePerFrame;
    } else if (IsEqualGUID(pmt->formattype, FORMAT_VideoInfo2)) {
        if (!pmt->pbFormat || pmt->cbFormat < sizeof(VIDEOINFOHEADER2)) return false;
        const auto* vih2 = reinterpret_cast<const VIDEOINFOHEADER2*>(pmt->pbFormat);
        bih = &vih2->bmiHeader;
        avgTime = vih2->AvgTimePerFrame;
    } else {
        return false;
    }

    if (bih->biWidth < 160 || bih->biWidth > 3840) return false;
    const LONG absH = (bih->biHeight < 0) ? -bih->biHeight : bih->biHeight;
    if (absH < 120 || absH > 2160) return false;
    if ((bih->biWidth % 2) != 0 || (absH % 2) != 0) return false;

    // NV12 and YUY2 require top-down positive height per spec
    if (fmt == PixelFormat::NV12) {
        if (bih->biHeight <= 0 || bih->biCompression != kFourccNV12 || bih->biBitCount != 12) {
            return false;
        }
    } else if (fmt == PixelFormat::YUY2) {
        if (bih->biHeight <= 0 || bih->biCompression != kFourccYUY2 || bih->biBitCount != 16) {
            return false;
        }
    } else { // RGB24
        if (bih->biCompression != BI_RGB || bih->biBitCount != 24) {
            return false;
        }
    }

    uint32_t fps = 30;
    if (avgTime > 0) {
        const uint64_t computed = (10000000ULL + static_cast<uint64_t>(avgTime) / 2ULL) /
                                  static_cast<uint64_t>(avgTime);
        fps = static_cast<uint32_t>(std::clamp<uint64_t>(computed, 1ULL, 120ULL));
    }

    if (outMode) {
        outMode->width = static_cast<uint32_t>(bih->biWidth);
        outMode->height = static_cast<uint32_t>(absH);
        outMode->fps = fps;
        outMode->format = fmt;
        outMode->topDownRgb = (fmt == PixelFormat::RGB24 && bih->biHeight < 0);
    }
    return true;
}

void FreeMediaTypeContent(AM_MEDIA_TYPE& mt) noexcept {
    if (mt.cbFormat != 0 && mt.pbFormat != nullptr) {
        CoTaskMemFree(mt.pbFormat);
        mt.cbFormat = 0;
        mt.pbFormat = nullptr;
    }
    if (mt.pUnk != nullptr) {
        mt.pUnk->Release();
        mt.pUnk = nullptr;
    }
}

void DeleteMediaType(AM_MEDIA_TYPE* pmt) noexcept {
    if (pmt) {
        FreeMediaTypeContent(*pmt);
        CoTaskMemFree(pmt);
    }
}

HRESULT CopyMediaType(AM_MEDIA_TYPE* pDest, const AM_MEDIA_TYPE* pSrc) noexcept {
    if (!pDest || !pSrc) return E_POINTER;
    if (pDest == pSrc) return S_OK;

    *pDest = *pSrc;
    pDest->pbFormat = nullptr;
    pDest->pUnk = nullptr;

    if (pSrc->cbFormat != 0 && pSrc->pbFormat != nullptr) {
        pDest->pbFormat = static_cast<BYTE*>(CoTaskMemAlloc(pSrc->cbFormat));
        if (!pDest->pbFormat) {
            pDest->cbFormat = 0;
            return E_OUTOFMEMORY;
        }
        std::memcpy(pDest->pbFormat, pSrc->pbFormat, pSrc->cbFormat);
    } else {
        pDest->cbFormat = 0;
    }

    if (pSrc->pUnk != nullptr) {
        pDest->pUnk = pSrc->pUnk;
        pDest->pUnk->AddRef();
    }
    return S_OK;
}

AM_MEDIA_TYPE* CreateMediaTypeCopy(const AM_MEDIA_TYPE* pSrc) noexcept {
    if (!pSrc) return nullptr;
    auto* pmt = static_cast<AM_MEDIA_TYPE*>(CoTaskMemAlloc(sizeof(AM_MEDIA_TYPE)));
    if (!pmt) return nullptr;
    if (FAILED(CopyMediaType(pmt, pSrc))) {
        CoTaskMemFree(pmt);
        return nullptr;
    }
    return pmt;
}

} // namespace cambus
