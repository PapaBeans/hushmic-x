//! Single-instance Win32 mutex and Show/Setup wakeup events for the desktop UI.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, SetLastError, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS,
    ERROR_FILE_NOT_FOUND, HANDLE, WAIT_OBJECT_0, WIN32_ERROR,
};
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, OpenMutexW, SetEvent, WaitForSingleObject, INFINITE,
    SYNCHRONIZATION_SYNCHRONIZE,
};
use windows::Win32::UI::WindowsAndMessaging::{AllowSetForegroundWindow, ASFW_ANY};

const DEFAULT_MUTEX_NAME: &str = "Local\\HushMic.SingleInstance.v1";
const DEFAULT_SHOW_EVENT: &str = "Local\\HushMic.SingleInstance.v1.Show";
const DEFAULT_SETUP_EVENT: &str = "Local\\HushMic.SingleInstance.v1.Setup";

struct Handles {
    mutex: HANDLE,
    show: HANDLE,
    setup: HANDLE,
}

unsafe impl Send for Handles {}
unsafe impl Sync for Handles {}

impl Drop for Handles {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.mutex);
            let _ = CloseHandle(self.show);
            let _ = CloseHandle(self.setup);
        }
    }
}

/// Guards single-instance ownership of the desktop UI process.
/// When a second launch occurs, `acquire` signals the running instance's
/// Show (and optional Setup) event and returns `Ok(None)`.
pub struct Instance {
    handles: Arc<Handles>,
    show_pending: Arc<AtomicBool>,
    setup_pending: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    listener: Option<JoinHandle<()>>,
}

impl Instance {
    /// Check whether the desktop process has the instance mutex open.
    /// This only opens the existing object for synchronization and never signals it.
    pub fn is_running() -> Result<bool, String> {
        Self::is_running_named(DEFAULT_MUTEX_NAME)
    }

    /// Named variant used by isolated liveness tests.
    fn is_running_named(mutex_name: &str) -> Result<bool, String> {
        let mutex_wide = wide(mutex_name);
        match unsafe {
            OpenMutexW(
                SYNCHRONIZATION_SYNCHRONIZE,
                false,
                PCWSTR(mutex_wide.as_ptr()),
            )
        } {
            Ok(mutex) => {
                unsafe {
                    let _ = CloseHandle(mutex);
                }
                Ok(true)
            }
            Err(error) => {
                if error.code() == ERROR_FILE_NOT_FOUND.to_hresult() {
                    Ok(false)
                } else if error.code() == ERROR_ACCESS_DENIED.to_hresult() {
                    // An elevated instance owns the session mutex; it exists and is running.
                    Ok(true)
                } else {
                    Err(format!(
                        "checking the HushMic instance mutex failed: {error}"
                    ))
                }
            }
        }
    }

    /// Acquire the default single-instance mutex, or wake the running instance.
    pub fn acquire(open_setup: bool) -> Result<Option<Self>, String> {
        Self::acquire_named(
            open_setup,
            DEFAULT_MUTEX_NAME,
            DEFAULT_SHOW_EVENT,
            DEFAULT_SETUP_EVENT,
        )
    }

    /// Acquire a named single-instance mutex and pair of wakeup events.
    pub fn acquire_named(
        open_setup: bool,
        mutex_name: &str,
        show_name: &str,
        setup_name: &str,
    ) -> Result<Option<Self>, String> {
        let show_wide = wide(show_name);
        let show = unsafe { CreateEventW(None, false, false, PCWSTR(show_wide.as_ptr())) }
            .map_err(|error| format!("creating the HushMic show event failed: {error}"))?;

        let setup_wide = wide(setup_name);
        let setup = match unsafe { CreateEventW(None, false, false, PCWSTR(setup_wide.as_ptr())) } {
            Ok(event) => event,
            Err(error) => {
                unsafe {
                    let _ = CloseHandle(show);
                }
                return Err(format!("creating the HushMic setup event failed: {error}"));
            }
        };

        // Publish wakeup events before taking the mutex so a second launcher
        // finding an existing mutex always finds an openable event handle.
        let mutex_wide = wide(mutex_name);
        unsafe { SetLastError(WIN32_ERROR(0)) };
        let mutex = match unsafe { CreateMutexW(None, false, PCWSTR(mutex_wide.as_ptr())) } {
            Ok(mutex) => mutex,
            Err(error) => {
                unsafe {
                    let _ = CloseHandle(show);
                    let _ = CloseHandle(setup);
                }
                return Err(format!(
                    "creating the HushMic instance mutex failed: {error}"
                ));
            }
        };
        let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;

        if already_exists {
            let handles = Handles { mutex, show, setup };
            // Allow the background process to raise its newly created window.
            unsafe {
                let _ = AllowSetForegroundWindow(ASFW_ANY);
            }
            if open_setup {
                unsafe { SetEvent(handles.setup) }.map_err(|error| {
                    format!("opening setup in the running HushMic window failed: {error}")
                })?;
            }
            unsafe { SetEvent(handles.show) }
                .map_err(|error| format!("signaling the running HushMic window failed: {error}"))?;
            return Ok(None);
        }

        Ok(Some(Self {
            handles: Arc::new(Handles { mutex, show, setup }),
            show_pending: Arc::new(AtomicBool::new(false)),
            setup_pending: Arc::new(AtomicBool::new(false)),
            stop: Arc::new(AtomicBool::new(false)),
            listener: None,
        }))
    }

    /// Spawn a background listener that restores/wakes the UI on second launch.
    pub fn start_listener(&mut self, wake: impl Fn() + Send + 'static) -> Result<(), String> {
        if self.listener.is_some() {
            return Ok(());
        }
        let show = self.handles.show.0 as usize;
        let setup = self.handles.setup.0 as usize;
        let pending = Arc::clone(&self.show_pending);
        let setup_pending = Arc::clone(&self.setup_pending);
        let stop = Arc::clone(&self.stop);
        self.listener = Some(
            thread::Builder::new()
                .name("hushmic-show-listener".into())
                .spawn(move || loop {
                    let result = unsafe { WaitForSingleObject(HANDLE(show as *mut _), INFINITE) };
                    if result != WAIT_OBJECT_0 || stop.load(Ordering::Acquire) {
                        break;
                    }
                    if unsafe { WaitForSingleObject(HANDLE(setup as *mut _), 0) } == WAIT_OBJECT_0 {
                        setup_pending.store(true, Ordering::Release);
                    }
                    pending.store(true, Ordering::Release);
                    wake();
                })
                .map_err(|error| format!("starting the HushMic show listener failed: {error}"))?,
        );
        Ok(())
    }

    /// Consume any pending show request raised by a second instance.
    pub fn take_show(&self) -> bool {
        self.show_pending.swap(false, Ordering::AcqRel)
    }

    /// Consume any pending setup-wizard request raised by a second instance.
    pub fn take_setup(&self) -> bool {
        self.setup_pending.swap(false, Ordering::AcqRel)
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        unsafe {
            let _ = SetEvent(self.handles.show);
        }
        if let Some(listener) = self.listener.take() {
            let _ = listener.join();
        }
    }
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn liveness_check_is_read_only_and_tracks_instance_mutex() {
        let base = format!("Local\\HushMic.LivenessTest.{}", std::process::id());
        let show = format!("{base}.Show");
        let setup = format!("{base}.Setup");
        assert!(!Instance::is_running_named(&base).unwrap());

        let mut primary = Instance::acquire_named(false, &base, &show, &setup)
            .unwrap()
            .unwrap();
        primary.start_listener(|| {}).unwrap();
        assert!(Instance::is_running_named(&base).unwrap());
        assert!(!primary.take_show(), "liveness check signaled the UI");
        assert!(!primary.take_setup(), "liveness check signaled setup");

        drop(primary);
        assert!(!Instance::is_running_named(&base).unwrap());
    }

    #[test]
    fn second_launch_can_reopen_setup_in_the_running_window() {
        let base = format!("Local\\HushMic.InstanceTest.{}", std::process::id());
        let show = format!("{base}.Show");
        let setup = format!("{base}.Setup");
        let mut primary = Instance::acquire_named(false, &base, &show, &setup)
            .unwrap()
            .unwrap();
        primary.start_listener(|| {}).unwrap();
        assert!(Instance::acquire_named(true, &base, &show, &setup)
            .unwrap()
            .is_none());
        let deadline = Instant::now() + Duration::from_secs(2);
        while !primary.take_show() {
            assert!(
                Instant::now() < deadline,
                "setup launch did not wake the existing window"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert!(primary.take_setup());
        assert!(!primary.take_setup());
    }
}
