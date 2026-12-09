#include "nv12_convert.h"

#include <algorithm>
#include <cstring>

namespace cambus {

namespace {

// Minimal 5x7 uppercase ASCII font for crisp status overlays (characters 32..95)
// Each glyph is 5 columns x 7 rows; bit (1 << row) in col byte.
struct Glyph5x7 {
    char ch;
    uint8_t cols[5];
};

constexpr Glyph5x7 kFont[] = {
    { ' ', { 0x00, 0x00, 0x00, 0x00, 0x00 } },
    { '.', { 0x00, 0x60, 0x60, 0x00, 0x00 } },
    { '-', { 0x08, 0x08, 0x08, 0x08, 0x08 } },
    { ':', { 0x00, 0x36, 0x36, 0x00, 0x00 } },
    { '/', { 0x20, 0x10, 0x08, 0x04, 0x02 } },
    { '0', { 0x3E, 0x51, 0x49, 0x45, 0x3E } },
    { '1', { 0x00, 0x42, 0x7F, 0x40, 0x00 } },
    { '2', { 0x42, 0x61, 0x51, 0x49, 0x46 } },
    { '3', { 0x21, 0x41, 0x45, 0x4B, 0x31 } },
    { '4', { 0x18, 0x14, 0x12, 0x7F, 0x10 } },
    { '5', { 0x27, 0x45, 0x45, 0x45, 0x39 } },
    { '6', { 0x3C, 0x4A, 0x49, 0x49, 0x30 } },
    { '7', { 0x01, 0x71, 0x09, 0x05, 0x03 } },
    { '8', { 0x36, 0x49, 0x49, 0x49, 0x36 } },
    { '9', { 0x06, 0x49, 0x49, 0x29, 0x1E } },
    { 'A', { 0x7E, 0x11, 0x11, 0x11, 0x7E } },
    { 'B', { 0x7F, 0x49, 0x49, 0x49, 0x36 } },
    { 'C', { 0x3E, 0x41, 0x41, 0x41, 0x22 } },
    { 'D', { 0x7F, 0x41, 0x41, 0x22, 0x1C } },
    { 'E', { 0x7F, 0x49, 0x49, 0x49, 0x41 } },
    { 'F', { 0x7F, 0x09, 0x09, 0x09, 0x01 } },
    { 'G', { 0x3E, 0x41, 0x49, 0x49, 0x7A } },
    { 'H', { 0x7F, 0x08, 0x08, 0x08, 0x7F } },
    { 'I', { 0x00, 0x41, 0x7F, 0x41, 0x00 } },
    { 'J', { 0x20, 0x40, 0x41, 0x3F, 0x01 } },
    { 'K', { 0x7F, 0x08, 0x14, 0x22, 0x41 } },
    { 'L', { 0x7F, 0x40, 0x40, 0x40, 0x40 } },
    { 'M', { 0x7F, 0x02, 0x0C, 0x02, 0x7F } },
    { 'N', { 0x7F, 0x04, 0x08, 0x10, 0x7F } },
    { 'O', { 0x3E, 0x41, 0x41, 0x41, 0x3E } },
    { 'P', { 0x7F, 0x09, 0x09, 0x09, 0x06 } },
    { 'Q', { 0x3E, 0x41, 0x51, 0x21, 0x5E } },
    { 'R', { 0x7F, 0x09, 0x19, 0x29, 0x46 } },
    { 'S', { 0x46, 0x49, 0x49, 0x49, 0x31 } },
    { 'T', { 0x01, 0x01, 0x7F, 0x01, 0x01 } },
    { 'U', { 0x3F, 0x40, 0x40, 0x40, 0x3F } },
    { 'V', { 0x1F, 0x20, 0x40, 0x20, 0x1F } },
    { 'W', { 0x3F, 0x40, 0x38, 0x40, 0x3F } },
    { 'X', { 0x63, 0x14, 0x08, 0x14, 0x63 } },
    { 'Y', { 0x07, 0x08, 0x70, 0x08, 0x07 } },
    { 'Z', { 0x61, 0x51, 0x49, 0x45, 0x43 } },
};

const uint8_t* LookupGlyph(char c) noexcept {
    if (c >= 'a' && c <= 'z') c = static_cast<char>(c - 'a' + 'A');
    for (const auto& g : kFont) {
        if (g.ch == c) return g.cols;
    }
    return kFont[0].cols;
}

void DrawRectNv12(
    uint8_t* yPlane,
    uint8_t* uvPlane,
    uint32_t w,
    uint32_t h,
    uint32_t rx,
    uint32_t ry,
    uint32_t rw,
    uint32_t rh,
    uint8_t yVal,
    uint8_t uVal,
    uint8_t vVal) noexcept
{
    const uint32_t x0 = std::min(rx, w);
    const uint32_t y0 = std::min(ry, h);
    const uint32_t x1 = std::min(rx + rw, w);
    const uint32_t y1 = std::min(ry + rh, h);

    for (uint32_t y = y0; y < y1; ++y) {
        std::memset(yPlane + static_cast<size_t>(y) * w + x0, yVal, x1 - x0);
        if ((y & 1u) == 0u) {
            uint8_t* uvRow = uvPlane + static_cast<size_t>(y >> 1) * w;
            for (uint32_t x = (x0 & ~1u); x + 1u < x1; x += 2u) {
                uvRow[x] = uVal;
                uvRow[x + 1u] = vVal;
            }
        }
    }
}

void DrawTextNv12(
    uint8_t* yPlane,
    uint8_t* uvPlane,
    uint32_t w,
    uint32_t h,
    uint32_t startX,
    uint32_t startY,
    const char* text,
    uint32_t scale,
    uint8_t yVal,
    uint8_t uVal,
    uint8_t vVal) noexcept
{
    if (!text) return;
    uint32_t cursorX = startX;
    for (const char* p = text; *p != '\0'; ++p) {
        const uint8_t* cols = LookupGlyph(*p);
        for (uint32_t col = 0; col < 5; ++col) {
            const uint8_t bits = cols[col];
            for (uint32_t row = 0; row < 7; ++row) {
                if ((bits >> row) & 1u) {
                    DrawRectNv12(
                        yPlane, uvPlane, w, h,
                        cursorX + col * scale,
                        startY + row * scale,
                        scale, scale,
                        yVal, uVal, vVal);
                }
            }
        }
        cursorX += 6 * scale;
    }
}

inline uint8_t ClampU8(int32_t v) noexcept {
    return static_cast<uint8_t>(std::clamp(v, 0, 255));
}

// Convert one BT.601 YUV pixel to BGR24 (B, G, R)
inline void YuvToBgr24(int32_t y, int32_t u, int32_t v, uint8_t* bgr) noexcept {
    const int32_t c = y - 16;
    const int32_t d = u - 128;
    const int32_t e = v - 128;
    const int32_t r = (298 * c + 409 * e + 128) >> 8;
    const int32_t g = (298 * c - 100 * d - 208 * e + 128) >> 8;
    const int32_t b = (298 * c + 516 * d + 128) >> 8;
    bgr[0] = ClampU8(b);
    bgr[1] = ClampU8(g);
    bgr[2] = ClampU8(r);
}

} // namespace

void RenderPlaceholderNv12(
    uint8_t* dstNv12,
    uint32_t width,
    uint32_t height,
    const char* statusLine,
    uint64_t frameIndex) noexcept
{
    if (!dstNv12 || width < 2 || height < 2) return;

    uint8_t* yPlane = dstNv12;
    uint8_t* uvPlane = dstNv12 + static_cast<size_t>(width) * height;

    // Deep slate gradient background (Y = 24..40, UV = (134, 122))
    for (uint32_t y = 0; y < height; ++y) {
        const uint8_t yBg = static_cast<uint8_t>(22 + (y * 22u) / height);
        std::memset(yPlane + static_cast<size_t>(y) * width, yBg, width);
    }
    const uint32_t uvRows = height / 2;
    for (uint32_t y = 0; y < uvRows; ++y) {
        uint8_t* row = uvPlane + static_cast<size_t>(y) * width;
        for (uint32_t x = 0; x + 1 < width; x += 2) {
            row[x] = 136;     // subtle cool blue U
            row[x + 1] = 122; // subtle V
        }
    }

    // Center card border
    const uint32_t cardW = std::min(width - (width / 8u), 760u);
    const uint32_t cardH = std::min(height - (height / 6u), 240u);
    const uint32_t cardX = (width - cardW) / 2u;
    const uint32_t cardY = (height - cardH) / 2u;
    DrawRectNv12(yPlane, uvPlane, width, height, cardX, cardY, cardW, cardH, 38, 134, 124);
    if (cardW > 8 && cardH > 8) {
        DrawRectNv12(yPlane, uvPlane, width, height, cardX + 2, cardY + 2, cardW - 4, cardH - 4, 28, 134, 124);
    }

    // Title + Status text
    const uint32_t titleScale = (width >= 1280) ? 4u : 2u;
    const char* title = "CAMBUS VIRTUAL CAMERA";
    const uint32_t titleLen = static_cast<uint32_t>(std::strlen(title));
    const uint32_t titleW = titleLen * 6u * titleScale;
    const uint32_t titleX = (width > titleW) ? (width - titleW) / 2u : 8u;
    const uint32_t titleY = cardY + cardH / 5u;
    DrawTextNv12(yPlane, uvPlane, width, height, titleX, titleY, title, titleScale, 235, 128, 128);

    const char* sub = (statusLine && statusLine[0]) ? statusLine : "CONNECTING REMOTE CAMERA...";
    const uint32_t subScale = (width >= 1280) ? 3u : 2u;
    const uint32_t subLen = static_cast<uint32_t>(std::strlen(sub));
    const uint32_t subW = subLen * 6u * subScale;
    const uint32_t subX = (width > subW) ? (width - subW) / 2u : 8u;
    const uint32_t subY = titleY + 11u * titleScale;
    DrawTextNv12(yPlane, uvPlane, width, height, subX, subY, sub, subScale, 195, 148, 118);

    // Animated progress pill near bottom of card so consumers see live motion
    const uint32_t barW = std::max(cardW / 2u, 64u);
    const uint32_t barH = std::max(6u, height / 90u);
    const uint32_t barX = (width - barW) / 2u;
    const uint32_t barY = cardY + (cardH * 3u) / 4u;
    DrawRectNv12(yPlane, uvPlane, width, height, barX, barY, barW, barH, 52, 128, 128);

    const uint32_t pillW = std::max(barW / 5u, 16u);
    const uint32_t travel = barW - pillW;
    const uint32_t phase = static_cast<uint32_t>((frameIndex * 4u) % std::max(travel * 2u, 1u));
    const uint32_t offset = (phase <= travel) ? phase : (travel * 2u - phase);
    DrawRectNv12(yPlane, uvPlane, width, height, barX + offset, barY, pillW, barH, 200, 170, 96);
}

bool ConvertNv12ToTarget(
    const uint8_t* srcNv12,
    uint32_t srcSizeBytes,
    uint32_t srcWidth,
    uint32_t srcHeight,
    uint32_t srcStride,
    uint8_t* dst,
    uint32_t dstSizeBytes,
    const VideoMode& dstMode) noexcept
{
    if (!srcNv12 || !dst || srcWidth < 2 || srcHeight < 2 ||
        (srcWidth % 2u) != 0 || (srcHeight % 2u) != 0 ||
        srcWidth > 4096u || srcHeight > 4096u ||
        srcStride < srcWidth || srcStride > 16384u)
    {
        return false;
    }

    const uint64_t srcNeeded =
        static_cast<uint64_t>(srcStride) * static_cast<uint64_t>(srcHeight) +
        static_cast<uint64_t>(srcStride) * static_cast<uint64_t>(srcHeight / 2u);
    if (static_cast<uint64_t>(srcSizeBytes) < srcNeeded) {
        return false;
    }

    const uint32_t needed = ComputeFrameByteSize(dstMode);
    if (needed == 0 || dstSizeBytes < needed) {
        return false;
    }

    const uint32_t dstW = dstMode.width;
    const uint32_t dstH = dstMode.height;
    const uint8_t* srcY = srcNv12;
    const uint8_t* srcUV = srcNv12 + static_cast<size_t>(srcStride) * srcHeight;

    if (dstMode.format == PixelFormat::NV12) {
        uint8_t* dstY = dst;
        uint8_t* dstUV = dst + static_cast<size_t>(dstW) * dstH;

        if (srcWidth == dstW && srcHeight == dstH) {
            if (srcStride == dstW) {
                std::memcpy(dst, srcNv12, needed);
            } else {
                for (uint32_t y = 0; y < dstH; ++y) {
                    std::memcpy(dstY + static_cast<size_t>(y) * dstW,
                                srcY + static_cast<size_t>(y) * srcStride, dstW);
                }
                for (uint32_t y = 0; y < dstH / 2u; ++y) {
                    std::memcpy(dstUV + static_cast<size_t>(y) * dstW,
                                srcUV + static_cast<size_t>(y) * srcStride, dstW);
                }
            }
            return true;
        }

        // Nearest-neighbor scale for mismatched resolution
        for (uint32_t y = 0; y < dstH; ++y) {
            const uint32_t sy = (y * srcHeight) / dstH;
            const uint8_t* sRow = srcY + static_cast<size_t>(sy) * srcStride;
            uint8_t* dRow = dstY + static_cast<size_t>(y) * dstW;
            for (uint32_t x = 0; x < dstW; ++x) {
                dRow[x] = sRow[(x * srcWidth) / dstW];
            }
        }
        for (uint32_t y = 0; y < dstH / 2u; ++y) {
            const uint32_t sy = (y * (srcHeight / 2u)) / (dstH / 2u);
            const uint8_t* sRow = srcUV + static_cast<size_t>(sy) * srcStride;
            uint8_t* dRow = dstUV + static_cast<size_t>(y) * dstW;
            for (uint32_t x = 0; x < dstW; x += 2u) {
                const uint32_t sx = ((x * srcWidth) / dstW) & ~1u;
                dRow[x] = sRow[sx];
                dRow[x + 1u] = sRow[sx + 1u];
            }
        }
        return true;
    }

    if (dstMode.format == PixelFormat::YUY2) {
        const bool sameSize = (srcWidth == dstW && srcHeight == dstH);
        for (uint32_t y = 0; y < dstH; ++y) {
            const uint32_t sy = sameSize ? y : (y * srcHeight) / dstH;
            const uint8_t* yRow = srcY + static_cast<size_t>(sy) * srcStride;
            const uint8_t* uvRow = srcUV + static_cast<size_t>(sy >> 1) * srcStride;
            uint8_t* dRow = dst + static_cast<size_t>(y) * dstW * 2u;

            for (uint32_t x = 0; x < dstW; x += 2u) {
                const uint32_t sx0 = sameSize ? x : (x * srcWidth) / dstW;
                const uint32_t sx1 = sameSize ? (x + 1u) : ((x + 1u) * srcWidth) / dstW;
                const uint32_t uvx = sx0 & ~1u;
                dRow[x * 2u + 0u] = yRow[sx0];
                dRow[x * 2u + 1u] = uvRow[uvx];
                dRow[x * 2u + 2u] = yRow[sx1];
                dRow[x * 2u + 3u] = uvRow[uvx + 1u];
            }
        }
        return true;
    }

    // PixelFormat::RGB24 (BGR24 byte order; bottom-up unless topDownRgb is set)
    const uint32_t dstStride = (dstW * 3u + 3u) & ~3u;
    const bool sameSize = (srcWidth == dstW && srcHeight == dstH);
    for (uint32_t y = 0; y < dstH; ++y) {
        const uint32_t sy = sameSize ? y : (y * srcHeight) / dstH;
        const uint8_t* yRow = srcY + static_cast<size_t>(sy) * srcStride;
        const uint8_t* uvRow = srcUV + static_cast<size_t>(sy >> 1) * srcStride;
        const uint32_t outY = dstMode.topDownRgb ? y : (dstH - 1u - y);
        uint8_t* dRow = dst + static_cast<size_t>(outY) * dstStride;

        for (uint32_t x = 0; x < dstW; x += 2u) {
            const uint32_t sx0 = sameSize ? x : (x * srcWidth) / dstW;
            const uint32_t sx1 = sameSize ? (x + 1u) : ((x + 1u) * srcWidth) / dstW;
            const uint32_t uvx = sx0 & ~1u;
            const int32_t u = uvRow[uvx];
            const int32_t v = uvRow[uvx + 1u];
            YuvToBgr24(yRow[sx0], u, v, dRow + static_cast<size_t>(x) * 3u);
            YuvToBgr24(yRow[sx1], u, v, dRow + static_cast<size_t>(x + 1u) * 3u);
        }
    }
    return true;
}

} // namespace cambus
