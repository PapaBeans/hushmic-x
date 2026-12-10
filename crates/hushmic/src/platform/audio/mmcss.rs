//! RAII guard for Windows Multimedia Class Scheduler Service (MMCSS) "Pro Audio"
//! thread scheduling priority.

use windows::{
    core::w,
    Win32::{
        Foundation::HANDLE,
        System::Threading::{
            AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW,
            AvSetMmThreadPriority, AVRT_PRIORITY_HIGH,
        },
    },
};

pub struct MmcssGuard {
    handle: HANDLE,
}

impl MmcssGuard {
    /// Register the current thread under the `"Pro Audio"` MMCSS task and
    /// elevate priority within that class. Fails gracefully (`None`) if the
    /// OS rejects registration so tests and constrained sandboxes never abort.
    pub fn pro_audio() -> Option<Self> {
        let mut task_index = 0u32;
        let handle =
            unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task_index) }.ok()?;
        let _ = unsafe { AvSetMmThreadPriority(handle, AVRT_PRIORITY_HIGH) };
        Some(Self { handle })
    }
}

impl Drop for MmcssGuard {
    fn drop(&mut self) {
        let _ = unsafe { AvRevertMmThreadCharacteristics(self.handle) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pro_audio_mmcss_guard_constructs_and_drops_cleanly() {
        let guard = MmcssGuard::pro_audio();
        drop(guard);
    }
}
