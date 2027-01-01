//! Opt the process out of Windows background throttling so the capture/worker/
//! audio threads keep running at full speed while RealmHound is minimised,
//! otherwise EcoQoS delays loot notifications until restore.

use windows_sys::Win32::Foundation::{GetLastError, ERROR_INVALID_PARAMETER};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, ProcessPowerThrottling, SetProcessInformation,
    PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
    PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION, PROCESS_POWER_THROTTLING_STATE,
};

fn disable_throttling_policy(policy_mask: u32) -> Result<(), u32> {
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: policy_mask,
        StateMask: 0,
    };

    let ok = unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            &state as *const _ as *const core::ffi::c_void,
            core::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
    };

    if ok != 0 {
        Ok(())
    } else {
        Err(unsafe { GetLastError() })
    }
}

/// Best-effort: opt out of execution-speed and timer-resolution throttling.
///
/// Applied separately because `PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION`
/// requires Windows 11; combining both flags in one call fails with
/// `ERROR_INVALID_PARAMETER` (87) on Windows 10 and leaves execution-speed
/// throttling enabled.
pub fn disable_background_throttling() {
    match disable_throttling_policy(PROCESS_POWER_THROTTLING_EXECUTION_SPEED) {
        Ok(()) => {
            tracing::debug!("[POWER] Disabled background execution-speed throttling");
        }
        Err(err) => {
            tracing::warn!(
                "[POWER] Failed to disable background execution-speed throttling (error {err}, non-fatal)"
            );
        }
    }

    match disable_throttling_policy(PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION) {
        Ok(()) => {
            tracing::debug!("[POWER] Disabled timer-resolution throttling");
        }
        Err(err) if err == ERROR_INVALID_PARAMETER => {
            tracing::debug!(
                "[POWER] Timer-resolution throttling opt-out unsupported on this Windows version (error {err})"
            );
        }
        Err(err) => {
            tracing::warn!(
                "[POWER] Failed to disable timer-resolution throttling (error {err}, non-fatal)"
            );
        }
    }
}
