#include "shm_reader.h"

#include <aclapi.h>
#include <sddl.h>
#include <atomic>
#include <cstring>
#include <string>
#include <vector>

namespace cambus {

namespace {

uint32_t ToCambusFourcc(PixelFormat fmt) noexcept {
    switch (fmt) {
        case PixelFormat::NV12:  return CAMBUS_FOURCC_NV12;
        case PixelFormat::YUY2:  return CAMBUS_FOURCC_YUY2;
        case PixelFormat::RGB24: return CAMBUS_FOURCC_RGB24;
    }
    return CAMBUS_FOURCC_NV12;
}

static_assert(sizeof(int32_t) == sizeof(LONG), "int32_t and LONG must match size");

inline LONG InterlockedInc32(volatile int32_t* p) noexcept {
    return InterlockedIncrement(reinterpret_cast<volatile LONG*>(p));
}

inline LONG InterlockedDec32(volatile int32_t* p) noexcept {
    return InterlockedDecrement(reinterpret_cast<volatile LONG*>(p));
}

inline LONG InterlockedCas32(volatile int32_t* p, LONG exchange, LONG comparand) noexcept {
    return InterlockedCompareExchange(reinterpret_cast<volatile LONG*>(p), exchange, comparand);
}

inline void StampConsumerPoll(CAMBUS_SHM_HEADER* mutHdr) noexcept {
    if (!mutHdr) return;
    const LONG64 nowMs = static_cast<LONG64>(GetTickCount64());
    InterlockedExchange64(reinterpret_cast<volatile LONG64*>(&mutHdr->last_consumer_poll_ms), nowMs);
}

bool VerifyKernelObjectOwner(HANDLE hObj) noexcept {
    if (!hObj || hObj == INVALID_HANDLE_VALUE) return false;

    PSID ownerSid = nullptr;
    PSECURITY_DESCRIPTOR sd = nullptr;
    const DWORD secRes = GetSecurityInfo(
        hObj,
        SE_KERNEL_OBJECT,
        OWNER_SECURITY_INFORMATION,
        &ownerSid,
        nullptr,
        nullptr,
        nullptr,
        &sd);
    if (secRes != ERROR_SUCCESS || !ownerSid || !IsValidSid(ownerSid)) {
        if (sd) LocalFree(sd);
        return false;
    }

    bool trusted = false;
    if (IsWellKnownSid(ownerSid, WinBuiltinAdministratorsSid) ||
        IsWellKnownSid(ownerSid, WinLocalSystemSid))
    {
        trusted = true;
    } else {
        HANDLE hToken = nullptr;
        if (OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &hToken) && hToken) {
            DWORD needed = 0;
            GetTokenInformation(hToken, TokenUser, nullptr, 0, &needed);
            if (needed > 0 && needed <= 4096) {
                std::vector<uint8_t> buf(needed);
                if (GetTokenInformation(hToken, TokenUser, buf.data(), needed, &needed)) {
                    const auto* tokUser = reinterpret_cast<const TOKEN_USER*>(buf.data());
                    if (tokUser->User.Sid && IsValidSid(tokUser->User.Sid) &&
                        EqualSid(ownerSid, tokUser->User.Sid))
                    {
                        trusted = true;
                    }
                }
            }
            CloseHandle(hToken);
        }
    }

    LocalFree(sd);
    return trusted;
}

bool BuildRestrictiveWakeEventSd(PSECURITY_DESCRIPTOR* outSd) noexcept {
    if (!outSd) return false;
    *outSd = nullptr;

    HANDLE hToken = nullptr;
    if (!OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &hToken) || !hToken) {
        return false;
    }

    DWORD needed = 0;
    GetTokenInformation(hToken, TokenUser, nullptr, 0, &needed);
    std::wstring userSidStr;
    if (needed > 0 && needed <= 4096) {
        std::vector<uint8_t> buf(needed);
        if (GetTokenInformation(hToken, TokenUser, buf.data(), needed, &needed)) {
            const auto* tokUser = reinterpret_cast<const TOKEN_USER*>(buf.data());
            LPWSTR sidWide = nullptr;
            if (tokUser->User.Sid && IsValidSid(tokUser->User.Sid) &&
                ConvertSidToStringSidW(tokUser->User.Sid, &sidWide) && sidWide)
            {
                userSidStr.assign(sidWide);
                LocalFree(sidWide);
            }
        }
    }
    CloseHandle(hToken);

    if (userSidStr.empty()) return false;

    const std::wstring sddl =
        L"D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;" + userSidStr + L")";
    return ConvertStringSecurityDescriptorToSecurityDescriptorW(
               sddl.c_str(), SDDL_REVISION_1, outSd, nullptr) != FALSE;
}

} // namespace

ShmReader::~ShmReader() noexcept {
    SetConsumerActive(false);
    Disconnect();
    if (hWakeEvent_) {
        CloseHandle(hWakeEvent_);
        hWakeEvent_ = nullptr;
    }
}

void ShmReader::OpenWakeEvent() noexcept {
    if (!hWakeEvent_) {
        PSECURITY_DESCRIPTOR sd = nullptr;
        SECURITY_ATTRIBUTES sa{};
        SECURITY_ATTRIBUTES* pSa = nullptr;
        if (BuildRestrictiveWakeEventSd(&sd) && sd) {
            sa.nLength = sizeof(sa);
            sa.lpSecurityDescriptor = sd;
            sa.bInheritHandle = FALSE;
            pSa = &sa;
        }

        HANDLE hEvt = CreateEventW(pSa, FALSE, FALSE, CAMBUS_WAKE_EVENT_NAME_W);
        const DWORD err = GetLastError();
        if (sd) LocalFree(sd);

        if (hEvt) {
            if (err == ERROR_ALREADY_EXISTS && !VerifyKernelObjectOwner(hEvt)) {
                CloseHandle(hEvt);
                return;
            }
            hWakeEvent_ = hEvt;
        }
    }
}

void ShmReader::SignalWakeEvent() noexcept {
    OpenWakeEvent();
    if (hWakeEvent_) {
        SetEvent(hWakeEvent_);
    }
}

bool ShmReader::ValidateHeader(const CAMBUS_SHM_HEADER* hdr, size_t regionBytes) const noexcept {
    if (!hdr) return false;
    if (regionBytes < CAMBUS_SHM_HEADER_SIZE) return false;
    if (hdr->magic != CAMBUS_SHM_MAGIC) return false;
    if (hdr->version != CAMBUS_SHM_VERSION) return false;
    if (hdr->header_bytes != CAMBUS_SHM_HEADER_SIZE) return false;
    if (hdr->max_slot_bytes == 0 || hdr->max_slot_bytes > (64u * 1024u * 1024u)) return false;
    const uint64_t expectedTotal =
        static_cast<uint64_t>(CAMBUS_SHM_HEADER_SIZE) +
        static_cast<uint64_t>(CAMBUS_SLOTS) * static_cast<uint64_t>(hdr->max_slot_bytes);
    if (static_cast<uint64_t>(regionBytes) < expectedTotal) return false;
    return true;
}

bool ShmReader::EnsureConnected() noexcept {
    if (view_) {
        // Check if server restarted with a fresh mapping or still valid
        const auto* hdr = static_cast<const CAMBUS_SHM_HEADER*>(view_);
        if (hdr->magic == CAMBUS_SHM_MAGIC && hdr->server_alive != 0) {
            if (consumerDesired_ && !consumerAcquired_ && canWrite_) {
                auto* mutHdr = static_cast<CAMBUS_SHM_HEADER*>(view_);
                StampConsumerPoll(mutHdr);
                InterlockedInc32(&mutHdr->active_consumers);
                consumerAcquired_ = true;
                SignalWakeEvent();
            }
            return true;
        }
        // Server went away (server_alive == 0); keep mapping to detect restart or re-open periodically
        const uint64_t now = GetTickCount64();
        if (now - lastConnectAttemptTick_ < 500) {
            return false;
        }
        // Re-open in case server recreated Local\CamBusRing
        Disconnect();
    }

    const uint64_t now = GetTickCount64();
    if (lastConnectAttemptTick_ != 0 && (now - lastConnectAttemptTick_) < 200) {
        return false;
    }
    lastConnectAttemptTick_ = now;

    bool writable = true;
    HANDLE hMap = OpenFileMappingW(FILE_MAP_READ | FILE_MAP_WRITE | READ_CONTROL, FALSE, CAMBUS_SHM_NAME_W);
    if (!hMap) {
        writable = false;
        hMap = OpenFileMappingW(FILE_MAP_READ | READ_CONTROL, FALSE, CAMBUS_SHM_NAME_W);
    }
    if (!hMap) {
        return false;
    }

    // Reject squatted/untrusted shared-memory mappings before mapping into process space
    if (!VerifyKernelObjectOwner(hMap)) {
        CloseHandle(hMap);
        return false;
    }

    void* view = MapViewOfFile(
        hMap,
        writable ? (FILE_MAP_READ | FILE_MAP_WRITE) : FILE_MAP_READ,
        0, 0, 0);
    if (!view) {
        CloseHandle(hMap);
        return false;
    }

    MEMORY_BASIC_INFORMATION mbi{};
    if (VirtualQuery(view, &mbi, sizeof(mbi)) == 0) {
        UnmapViewOfFile(view);
        CloseHandle(hMap);
        return false;
    }

    const auto* hdr = static_cast<const CAMBUS_SHM_HEADER*>(view);
    if (!ValidateHeader(hdr, mbi.RegionSize)) {
        UnmapViewOfFile(view);
        CloseHandle(hMap);
        return false;
    }

    hMap_ = hMap;
    view_ = view;
    mappedBytes_ = mbi.RegionSize;
    maxSlotBytes_ = hdr->max_slot_bytes;
    canWrite_ = writable;
    everConnected_ = true;
    consumerAcquired_ = false;

    if (consumerDesired_ && canWrite_) {
        auto* mutHdr = static_cast<CAMBUS_SHM_HEADER*>(view_);
        StampConsumerPoll(mutHdr);
        InterlockedInc32(&mutHdr->active_consumers);
        consumerAcquired_ = true;
        SignalWakeEvent();
    }

    return hdr->server_alive != 0;
}

void ShmReader::Disconnect() noexcept {
    if (consumerAcquired_ && view_ && canWrite_) {
        auto* mutHdr = static_cast<CAMBUS_SHM_HEADER*>(view_);
        LONG val = InterlockedDec32(&mutHdr->active_consumers);
        if (val < 0) {
            InterlockedCas32(&mutHdr->active_consumers, 0, val);
        }
        SignalWakeEvent();
    }
    consumerAcquired_ = false;

    if (view_) {
        UnmapViewOfFile(view_);
        view_ = nullptr;
    }
    if (hMap_) {
        CloseHandle(hMap_);
        hMap_ = nullptr;
    }
    mappedBytes_ = 0;
    maxSlotBytes_ = 0;
    canWrite_ = false;
}

void ShmReader::SetConsumerActive(bool active) noexcept {
    consumerDesired_ = active;
    if (active) {
        EnsureConnected();
        if (view_ && canWrite_) {
            auto* mutHdr = static_cast<CAMBUS_SHM_HEADER*>(view_);
            StampConsumerPoll(mutHdr);
            if (!consumerAcquired_) {
                InterlockedInc32(&mutHdr->active_consumers);
                consumerAcquired_ = true;
            }
            SignalWakeEvent();
        } else {
            SignalWakeEvent();
        }
    } else {
        if (consumerAcquired_ && view_ && canWrite_) {
            auto* mutHdr = static_cast<CAMBUS_SHM_HEADER*>(view_);
            LONG val = InterlockedDec32(&mutHdr->active_consumers);
            if (val < 0) {
                InterlockedCas32(&mutHdr->active_consumers, 0, val);
            }
            SignalWakeEvent();
        }
        consumerAcquired_ = false;
    }
}

void ShmReader::NotifyRequestedFormat(const VideoMode& mode) noexcept {
    if (!EnsureConnected() || !view_ || !canWrite_) return;
    auto* mutHdr = static_cast<CAMBUS_SHM_HEADER*>(view_);
    mutHdr->requested_width = mode.width;
    mutHdr->requested_height = mode.height;
    mutHdr->requested_fourcc = ToCambusFourcc(mode.format);
    mutHdr->requested_fps_num = mode.fps;
    mutHdr->requested_fps_den = 1;
    std::atomic_thread_fence(std::memory_order_release);
    InterlockedInc32(&mutHdr->format_seq);
    SignalWakeEvent();
}

bool ShmReader::ReadProps(CAMBUS_CONTROL_PROPS* outProps) noexcept {
    if (!outProps) return false;
    if (!view_) return false;
    const auto* hdr = static_cast<const CAMBUS_SHM_HEADER*>(view_);
    if (hdr->magic != CAMBUS_SHM_MAGIC) return false;
    std::atomic_thread_fence(std::memory_order_acquire);
    *outProps = hdr->props;
    return true;
}

void ShmReader::WritePropsAndNotify(const CAMBUS_CONTROL_PROPS& props) noexcept {
    if (!EnsureConnected() || !view_ || !canWrite_) return;
    auto* mutHdr = static_cast<CAMBUS_SHM_HEADER*>(view_);
    mutHdr->props = props;
    std::atomic_thread_fence(std::memory_order_release);
    InterlockedInc32(&mutHdr->props_seq);
    SignalWakeEvent();
}

bool ShmReader::GetTelemetry(uint32_t* droppedFrames, uint32_t* totalRx) noexcept {
    if (!view_) return false;
    const auto* hdr = static_cast<const CAMBUS_SHM_HEADER*>(view_);
    if (hdr->magic != CAMBUS_SHM_MAGIC) return false;
    if (droppedFrames) *droppedFrames = hdr->dropped_frames;
    if (totalRx) *totalRx = hdr->total_frames_rx;
    return true;
}

ShmReadResult ShmReader::ReadLatestFrame(std::vector<uint8_t>& outBuffer) noexcept {
    ShmReadResult res{};

    if (!EnsureConnected() || !view_) {
        res.status = everConnected_ ? ShmFrameStatus::Reconnecting : ShmFrameStatus::NoServer;
        return res;
    }

    const auto* hdr = static_cast<const CAMBUS_SHM_HEADER*>(view_);
    if (hdr->magic != CAMBUS_SHM_MAGIC || hdr->server_alive == 0) {
        res.status = everConnected_ ? ShmFrameStatus::Reconnecting : ShmFrameStatus::NoServer;
        return res;
    }

    if (canWrite_) {
        StampConsumerPoll(static_cast<CAMBUS_SHM_HEADER*>(view_));
    }

    // Retry up to 3 times if producer wraps all 3 slots mid-copy
    for (int attempt = 0; attempt < 3; ++attempt) {
        const int32_t fc1 = hdr->frame_counter;
        std::atomic_thread_fence(std::memory_order_acquire);

        if (fc1 <= 0) {
            res.status = (hdr->client_connected == 0)
                ? ShmFrameStatus::WaitingForClient
                : ShmFrameStatus::WakingCamera;
            return res;
        }

        const int32_t slot = hdr->latest_slot;
        if (slot < 0 || slot >= static_cast<int32_t>(CAMBUS_SLOTS)) {
            res.status = ShmFrameStatus::WakingCamera;
            return res;
        }

        const CAMBUS_SLOT_META meta = hdr->meta[slot];
        std::atomic_thread_fence(std::memory_order_acquire);

        if (meta.width < 16u || meta.height < 16u ||
            meta.width > 4096u || meta.height > 4096u ||
            (meta.width % 2u) != 0u || (meta.height % 2u) != 0u ||
            meta.payload_bytes == 0u || meta.payload_bytes > maxSlotBytes_)
        {
            res.status = ShmFrameStatus::WakingCamera;
            return res;
        }

        // Overflow-safe validation against mapped region size and slot capacity
        uint64_t minNeeded = 0;
        if (meta.fourcc == CAMBUS_FOURCC_NV12) {
            if (meta.stride < meta.width || meta.stride > 16384u) {
                res.status = ShmFrameStatus::WakingCamera;
                return res;
            }
            const uint64_t yBytes  = static_cast<uint64_t>(meta.stride) * static_cast<uint64_t>(meta.height);
            const uint64_t uvBytes = static_cast<uint64_t>(meta.stride) * static_cast<uint64_t>(meta.height / 2u);
            minNeeded = yBytes + uvBytes;
        } else if (meta.fourcc == CAMBUS_FOURCC_YUY2) {
            const uint64_t minRow = static_cast<uint64_t>(meta.width) * 2ULL;
            if (static_cast<uint64_t>(meta.stride) < minRow || meta.stride > 32768u) {
                res.status = ShmFrameStatus::WakingCamera;
                return res;
            }
            minNeeded = static_cast<uint64_t>(meta.stride) * static_cast<uint64_t>(meta.height);
        } else {
            res.status = ShmFrameStatus::WakingCamera;
            return res;
        }

        if (static_cast<uint64_t>(meta.payload_bytes) < minNeeded) {
            res.status = ShmFrameStatus::WakingCamera;
            return res;
        }

        const uint64_t offset =
            static_cast<uint64_t>(CAMBUS_SHM_HEADER_SIZE) +
            static_cast<uint64_t>(slot) * static_cast<uint64_t>(maxSlotBytes_);
        if (offset > static_cast<uint64_t>(mappedBytes_) ||
            static_cast<uint64_t>(meta.payload_bytes) > (static_cast<uint64_t>(mappedBytes_) - offset))
        {
            res.status = ShmFrameStatus::Reconnecting;
            return res;
        }

        const uint8_t* slotPtr = static_cast<const uint8_t*>(view_) + static_cast<size_t>(offset);
        outBuffer.resize(meta.payload_bytes);
        std::memcpy(outBuffer.data(), slotPtr, meta.payload_bytes);

        std::atomic_thread_fence(std::memory_order_acquire);
        const int32_t fc2 = hdr->frame_counter;
        if (fc2 != fc1 && (fc2 - fc1) >= static_cast<int32_t>(CAMBUS_SLOTS - 1)) {
            // Writer may have lapped this slot; retry
            continue;
        }

        res.status = ShmFrameStatus::LiveFrame;
        res.width = meta.width;
        res.height = meta.height;
        res.fourcc = meta.fourcc;
        res.stride = meta.stride;
        res.frameCounter = fc1;
        return res;
    }

    res.status = ShmFrameStatus::WakingCamera;
    return res;
}

} // namespace cambus
