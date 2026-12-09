#pragma once

#include "media_types.h"
#include <cstdint>

namespace cambus {

// Render a crisp NV12 placeholder frame (tight stride == w) with animated activity indicator
void RenderPlaceholderNv12(
    uint8_t* dstNv12,
    uint32_t width,
    uint32_t height,
    const char* statusLine,
    uint64_t frameIndex) noexcept;

// Convert/scale a source NV12 frame into the negotiated pin VideoMode buffer.
// Both srcSizeBytes and dstSizeBytes are validated with overflow-safe math.
bool ConvertNv12ToTarget(
    const uint8_t* srcNv12,
    uint32_t srcSizeBytes,
    uint32_t srcWidth,
    uint32_t srcHeight,
    uint32_t srcStride,
    uint8_t* dst,
    uint32_t dstSizeBytes,
    const VideoMode& dstMode) noexcept;

} // namespace cambus
