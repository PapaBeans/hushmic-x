//! Named-mutex reservation for a verified virtual audio cable adapter so Live
//! and Speakers never contend for the same adapter pair.

use std::{marker::PhantomData, rc::Rc};

use windows::{
    core::HSTRING,
    Win32::{
        Foundation::{CloseHandle, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT},
        System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject},
    },
};

pub struct CableUse {
    handle: HANDLE,
    // Windows mutex ownership belongs to the acquiring thread.
    _thread: PhantomData<Rc<()>>,
}

impl CableUse {
    pub fn acquire(adapter_id: &str) -> Result<Self, String> {
        let hash = adapter_id
            .bytes()
            .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
                (hash ^ u64::from(byte.to_ascii_uppercase())).wrapping_mul(0x100_0000_01b3)
            });
        let name = HSTRING::from(format!("Local\\HushMic.AudioAdapter.{hash:016x}"));
        let handle = unsafe { CreateMutexW(None, false, &name) }
            .map_err(|error| format!("reserving virtual cable: {error}"))?;
        let result = unsafe { WaitForSingleObject(handle, 0) };
        if result == WAIT_OBJECT_0 || result == WAIT_ABANDONED {
            return Ok(Self {
                handle,
                _thread: PhantomData,
            });
        }
        let error = if result == WAIT_TIMEOUT {
            "This virtual cable is already in use by HushMic. Select a separate cable or stop the other route.".into()
        } else {
            format!(
                "waiting for virtual cable: {}",
                windows::core::Error::from_thread()
            )
        };
        let _ = unsafe { CloseHandle(handle) };
        Err(error)
    }
}

impl Drop for CableUse {
    fn drop(&mut self) {
        unsafe {
            let _ = ReleaseMutex(self.handle);
            let _ = CloseHandle(self.handle);
        }
    }
}
