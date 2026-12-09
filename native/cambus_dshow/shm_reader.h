#pragma once

#include <windows.h>
#include <cstdint>
#include <vector>
#include "../include/cambus_shm_abi.h"
#include "media_types.h"

namespace cambus {

enum class ShmFrameStatus {
    LiveFrame = 0,
    NoServer,
    Reconnecting,
    WaitingForClient,
    WakingCamera,
};

struct ShmReadResult {
    ShmFrameStatus status = ShmFrameStatus::NoServer;
    uint32_t       width = 0;
    uint32_t       height = 0;
    uint32_t       fourcc = 0;
    uint32_t       stride = 0;
    int32_t        frameCounter = 0;
};

class ShmReader {
public:
    ShmReader() noexcept = default;
    ~ShmReader() noexcept;

    ShmReader(const ShmReader&) = delete;
    ShmReader& operator=(const ShmReader&) = delete;

    // Attempt to open Local\CamBusRing and Local\CamBusWakeEvent (safe to call repeatedly)
    bool EnsureConnected() noexcept;
    void Disconnect() noexcept;

    // Consumer lifecycle (Stop <-> Pause/Run)
    void SetConsumerActive(bool active) noexcept;
    bool IsConsumerActive() const noexcept { return consumerDesired_; }

    // Signal format change request to cambus-server
    void NotifyRequestedFormat(const VideoMode& mode) noexcept;

    // Read/Write IAMVideoProcAmp & IAMCameraControl properties in SHM
    bool ReadProps(CAMBUS_CONTROL_PROPS* outProps) noexcept;
    void WritePropsAndNotify(const CAMBUS_CONTROL_PROPS& props) noexcept;

    // Lock-free read of the latest slot into caller's scratch buffer (NV12 or YUY2)
    ShmReadResult ReadLatestFrame(std::vector<uint8_t>& outBuffer) noexcept;

    // Read current server dropped/delivered counters if available
    bool GetTelemetry(uint32_t* droppedFrames, uint32_t* totalRx) noexcept;

private:
    void OpenWakeEvent() noexcept;
    void SignalWakeEvent() noexcept;
    bool ValidateHeader(const CAMBUS_SHM_HEADER* hdr, size_t regionBytes) const noexcept;

    HANDLE              hMap_ = nullptr;
    void*               view_ = nullptr;
    size_t              mappedBytes_ = 0;
    uint32_t            maxSlotBytes_ = 0;
    bool                canWrite_ = false;
    bool                everConnected_ = false;

    HANDLE              hWakeEvent_ = nullptr;

    bool                consumerDesired_ = false;
    bool                consumerAcquired_ = false;
    uint64_t            lastConnectAttemptTick_ = 0;
    int32_t             lastObservedServerGen_ = 0;
};

} // namespace cambus
