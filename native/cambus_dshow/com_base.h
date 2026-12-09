#pragma once

#include <windows.h>
#include <atomic>

namespace cambus {

inline std::atomic<LONG> g_dllLockCount{0};

inline void DllAddRef() noexcept {
    g_dllLockCount.fetch_add(1, std::memory_order_relaxed);
}

inline void DllRelease() noexcept {
    g_dllLockCount.fetch_sub(1, std::memory_order_acq_rel);
}

class CriticalSection {
public:
    CriticalSection() noexcept { InitializeCriticalSection(&cs_); }
    ~CriticalSection() noexcept { DeleteCriticalSection(&cs_); }
    CriticalSection(const CriticalSection&) = delete;
    CriticalSection& operator=(const CriticalSection&) = delete;

    void Lock() noexcept { EnterCriticalSection(&cs_); }
    void Unlock() noexcept { LeaveCriticalSection(&cs_); }

private:
    CRITICAL_SECTION cs_{};
};

class AutoLock {
public:
    explicit AutoLock(CriticalSection& cs) noexcept : cs_(cs) { cs_.Lock(); }
    ~AutoLock() noexcept { cs_.Unlock(); }
    AutoLock(const AutoLock&) = delete;
    AutoLock& operator=(const AutoLock&) = delete;

private:
    CriticalSection& cs_;
};

} // namespace cambus
