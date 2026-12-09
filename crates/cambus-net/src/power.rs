use std::marker::PhantomData;

use windows::core::PCWSTR;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Power::{
    SetThreadExecutionState, ES_CONTINUOUS, ES_SYSTEM_REQUIRED, EXECUTION_STATE,
};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, GetCurrentProcess,
    ProcessPowerThrottling, SetProcessInformation, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
    PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE,
};

use crate::NetError;

/// RAII guard keeping the Windows system awake (`ES_CONTINUOUS | ES_SYSTEM_REQUIRED`)
/// on the calling thread while `KSSTATE_RUN` / streaming is active.
///
/// `SetThreadExecutionState` is thread-affine on Windows, so this guard is `!Send`.
pub struct ExecutionGuard {
    _not_send: PhantomData<*mut ()>,
}

impl ExecutionGuard {
    pub fn acquire() -> Result<Self, NetError> {
        let prev = unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED) };
        if prev == EXECUTION_STATE(0) {
            return Err(NetError::InvalidState(
                "SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED) returned 0".into(),
            ));
        }
        Ok(Self {
            _not_send: PhantomData,
        })
    }
}

impl Drop for ExecutionGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = SetThreadExecutionState(ES_CONTINUOUS);
        }
    }
}

/// Convenience alias for `ExecutionGuard::acquire()`.
pub fn keep_system_awake() -> Result<ExecutionGuard, NetError> {
    ExecutionGuard::acquire()
}

/// Disables Windows 10 EcoQoS / background power throttling for the current process
/// via `SetProcessInformation(ProcessPowerThrottling)`.
pub fn disable_process_power_throttling() -> Result<(), NetError> {
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: 0,
    };

    unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            (&state as *const PROCESS_POWER_THROTTLING_STATE).cast(),
            std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
        .map_err(|e| NetError::Windows {
            context: "SetProcessInformation(ProcessPowerThrottling)",
            source: e,
        })
    }
}

/// RAII guard that disables `PROCESS_POWER_THROTTLING_EXECUTION_SPEED` on creation
/// and clears `ControlMask` (returning control to OS defaults) on drop.
pub struct ProcessPowerThrottlingGuard;

impl ProcessPowerThrottlingGuard {
    pub fn disable() -> Result<Self, NetError> {
        disable_process_power_throttling()?;
        Ok(Self)
    }
}

impl Drop for ProcessPowerThrottlingGuard {
    fn drop(&mut self) {
        let reset = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: 0,
            StateMask: 0,
        };
        unsafe {
            let _ = SetProcessInformation(
                GetCurrentProcess(),
                ProcessPowerThrottling,
                (&reset as *const PROCESS_POWER_THROTTLING_STATE).cast(),
                std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
            );
        }
    }
}

/// RAII guard for MMCSS thread priority registration (`AvSetMmThreadCharacteristicsW`).
pub struct MmcssThreadGuard {
    handle: HANDLE,
    task_index: u32,
    task_name: String,
    _not_send: PhantomData<*mut ()>,
}

impl MmcssThreadGuard {
    pub fn new(task_name: &str) -> Result<Self, NetError> {
        let wide: Vec<u16> = task_name.encode_utf16().chain(std::iter::once(0)).collect();
        let mut task_index = 0u32;
        let handle = unsafe { AvSetMmThreadCharacteristicsW(PCWSTR(wide.as_ptr()), &mut task_index) }
            .map_err(|e| NetError::Windows {
                context: "AvSetMmThreadCharacteristicsW",
                source: e,
            })?;

        Ok(Self {
            handle,
            task_index,
            task_name: task_name.to_string(),
            _not_send: PhantomData,
        })
    }

    pub fn task_index(&self) -> u32 {
        self.task_index
    }

    pub fn task_name(&self) -> &str {
        &self.task_name
    }
}

impl Drop for MmcssThreadGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = AvRevertMmThreadCharacteristics(self.handle);
        }
    }
}

pub fn boost_mmcss_thread(task_name: &str) -> Result<MmcssThreadGuard, NetError> {
    MmcssThreadGuard::new(task_name)
}

pub fn boost_distribution_thread() -> Result<MmcssThreadGuard, NetError> {
    MmcssThreadGuard::new("Distribution")
}
