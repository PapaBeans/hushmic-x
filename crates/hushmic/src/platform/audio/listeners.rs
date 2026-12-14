//! Best-effort discovery of applications with active audio sessions on the
//! verified VB-CABLE capture endpoint.

use std::{collections::BTreeMap, ffi::OsString, os::windows::ffi::OsStringExt};

use windows::{
    core::{Interface, PCWSTR},
    Win32::{
        Foundation::{CloseHandle, ERROR_INSUFFICIENT_BUFFER, RPC_E_CHANGED_MODE},
        Media::Audio::{
            eCapture, AudioSessionStateActive, IAudioSessionControl2, IAudioSessionEnumerator,
            IAudioSessionManager2, IMMDevice, IMMDeviceEnumerator, IMMEndpoint, MMDeviceEnumerator,
        },
        System::{
            Com::{
                CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
            },
            Threading::{
                OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_FORMAT,
                PROCESS_QUERY_LIMITED_INFORMATION,
            },
        },
    },
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListenerApp {
    pub process_id: u32,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ListenerStatus {
    Available,
    NoSessions,
    Partial { inaccessible: usize },
    Unavailable(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListenerSnapshot {
    pub apps: Vec<ListenerApp>,
    pub status: ListenerStatus,
}

impl ListenerSnapshot {
    fn unavailable(error: impl Into<String>) -> Self {
        Self {
            apps: Vec::new(),
            status: ListenerStatus::Unavailable(error.into()),
        }
    }
}

pub fn enumerate(cable_capture_id: &str) -> ListenerSnapshot {
    let cable_capture_id = cable_capture_id
        .strip_prefix("wasapi:")
        .unwrap_or(cable_capture_id);
    if cable_capture_id.is_empty() {
        return ListenerSnapshot::unavailable("the VB-CABLE capture endpoint ID is empty");
    }
    enumerate_mta(cable_capture_id, true)
}

fn enumerate_mta(cable_capture_id: &str, allow_worker: bool) -> ListenerSnapshot {
    let initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    if initialized == RPC_E_CHANGED_MODE && allow_worker {
        return std::thread::scope(|scope| {
            match std::thread::Builder::new()
                .name("hushmic-audio-sessions".into())
                .spawn_scoped(scope, || enumerate_mta(cable_capture_id, false))
            {
                Ok(worker) => worker.join().unwrap_or_else(|_| {
                    ListenerSnapshot::unavailable("Windows audio session check stopped unexpectedly")
                }),
                Err(error) => ListenerSnapshot::unavailable(format!(
                    "could not start Windows audio session check: {error}"
                )),
            }
        });
    }
    if let Err(error) = initialized.ok() {
        return ListenerSnapshot::unavailable(format!(
            "could not initialize Windows Core Audio enumeration: {error}"
        ));
    }
    let result = enumerate_initialized(cable_capture_id);
    unsafe { CoUninitialize() };
    result
}

fn enumerate_initialized(cable_capture_id: &str) -> ListenerSnapshot {
    let device_id: Vec<u16> = cable_capture_id.encode_utf16().chain(Some(0)).collect();
    let enumerator: IMMDeviceEnumerator =
        match unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) } {
            Ok(value) => value,
            Err(error) => {
                return ListenerSnapshot::unavailable(format!(
                    "could not create the Windows audio endpoint enumerator: {error}"
                ))
            }
        };
    let device: IMMDevice = match unsafe { enumerator.GetDevice(PCWSTR(device_id.as_ptr())) } {
        Ok(value) => value,
        Err(error) => {
            return ListenerSnapshot::unavailable(format!(
                "the pinned VB-CABLE capture endpoint is unavailable: {error}"
            ))
        }
    };
    match super::cable::cable_for_endpoint(cable_capture_id) {
        Ok(Some(cable)) if cable.supported_base => {}
        Ok(_) => {
            return ListenerSnapshot::unavailable(
                "the selected endpoint is not the supported base VB-CABLE device",
            )
        }
        Err(error) => return ListenerSnapshot::unavailable(error),
    }
    let endpoint: IMMEndpoint = match device.cast() {
        Ok(endpoint) => endpoint,
        Err(error) => {
            return ListenerSnapshot::unavailable(format!(
                "could not verify the VB-CABLE endpoint interface: {error}"
            ))
        }
    };
    match unsafe { endpoint.GetDataFlow() } {
        Ok(flow) if flow == eCapture => {}
        Ok(_) => {
            return ListenerSnapshot::unavailable(
                "the selected VB-CABLE endpoint is not a capture endpoint",
            )
        }
        Err(error) => {
            return ListenerSnapshot::unavailable(format!(
                "could not verify the VB-CABLE endpoint flow: {error}"
            ))
        }
    }
    let manager: IAudioSessionManager2 = match unsafe { device.Activate(CLSCTX_ALL, None) } {
        Ok(value) => value,
        Err(error) => {
            return ListenerSnapshot::unavailable(format!(
                "could not read audio sessions on the VB-CABLE capture endpoint: {error}"
            ))
        }
    };
    let sessions: IAudioSessionEnumerator = match unsafe { manager.GetSessionEnumerator() } {
        Ok(value) => value,
        Err(error) => {
            return ListenerSnapshot::unavailable(format!(
                "could not enumerate VB-CABLE capture sessions: {error}"
            ))
        }
    };
    let count = match unsafe { sessions.GetCount() } {
        Ok(value) => value,
        Err(error) => {
            return ListenerSnapshot::unavailable(format!(
                "could not read the VB-CABLE capture session count: {error}"
            ))
        }
    };

    let mut apps = BTreeMap::<u32, ListenerApp>::new();
    let mut inaccessible = 0usize;
    let mut active_sessions = 0usize;
    for index in 0..count {
        let session: IAudioSessionControl2 =
            match unsafe { sessions.GetSession(index) }.and_then(|session| session.cast()) {
                Ok(value) => value,
                Err(_) => {
                    inaccessible += 1;
                    continue;
                }
            };
        let state = match unsafe { session.GetState() } {
            Ok(value) => value,
            Err(_) => {
                inaccessible += 1;
                continue;
            }
        };
        if state != AudioSessionStateActive {
            continue;
        }
        active_sessions += 1;
        let pid = match unsafe { session.GetProcessId() } {
            Ok(value) if value != 0 => value,
            _ => {
                inaccessible += 1;
                continue;
            }
        };
        match session_display_name(&session).or_else(|| process_name(pid)) {
            Some(name) => {
                apps.entry(pid).or_insert(ListenerApp {
                    process_id: pid,
                    name,
                });
            }
            None => inaccessible += 1,
        }
    }
    let apps: Vec<_> = apps.into_values().collect();
    let status = if inaccessible > 0 {
        ListenerStatus::Partial { inaccessible }
    } else if active_sessions == 0 {
        ListenerStatus::NoSessions
    } else {
        ListenerStatus::Available
    };
    ListenerSnapshot { apps, status }
}

fn session_display_name(session: &IAudioSessionControl2) -> Option<String> {
    use windows::Win32::System::Com::CoTaskMemFree;

    let display_name = unsafe { session.GetDisplayName() }.ok()?;
    let result = unsafe { display_name.to_string() }.ok();
    unsafe { CoTaskMemFree(Some(display_name.0 as *const _)) };
    result
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
}

fn process_name(pid: u32) -> Option<String> {
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let mut stack = [0u16; 512];
    let mut length = stack.len() as u32;
    let queried = unsafe {
        QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_FORMAT(0),
            windows::core::PWSTR(stack.as_mut_ptr()),
            &mut length,
        )
    };
    let mut heap = Vec::new();
    let wide_path: Option<&[u16]> = match queried {
        Ok(()) => Some(&stack[..length as usize]),
        Err(error) if error.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() => {
            heap.resize(32_768, 0);
            let mut heap_len = heap.len() as u32;
            let retry = unsafe {
                QueryFullProcessImageNameW(
                    process,
                    PROCESS_NAME_FORMAT(0),
                    windows::core::PWSTR(heap.as_mut_ptr()),
                    &mut heap_len,
                )
            };
            retry.ok().map(|()| &heap[..heap_len as usize])
        }
        Err(_) => None,
    };
    unsafe { CloseHandle(process) }.ok()?;
    let path = OsString::from_wide(wide_path?);
    let name = std::path::Path::new(&path)
        .file_name()?
        .to_string_lossy()
        .into_owned();
    (!name.is_empty()).then_some(name)
}
