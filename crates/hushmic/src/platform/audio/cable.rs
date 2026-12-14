//! Windows endpoint ownership checks. Friendly names are intentionally ignored:
//! they are user-editable and localized. CPAL's WASAPI ID is opaque; use it only
//! to locate the corresponding MMDEVAPI PnP devnode, then inspect hardware IDs
//! along its parent chain.

use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
};

use windows::{
    core::PCWSTR,
    Win32::Devices::{
        DeviceAndDriverInstallation::{
            CM_Get_DevNode_PropertyW, CM_Get_Device_IDW, CM_Get_Device_ID_ListW,
            CM_Get_Device_ID_List_SizeW, CM_Get_Parent, CM_Locate_DevNodeW,
            CM_GETIDLIST_FILTER_SERVICE, CM_LOCATE_DEVNODE_NORMAL, CR_BUFFER_SMALL,
            CR_NO_SUCH_DEVNODE, CR_NO_SUCH_VALUE, CR_SUCCESS,
        },
        Properties::{DEVPKEY_Device_HardwareIds, DEVPROP_TYPE_STRING_LIST},
    },
};

pub const SUPPORTED_HARDWARE_ID: &str = "VBAudioVACWDM";

/// The base Pack 46 INF registers this service. Include non-present device
/// instances so a disabled or incompletely installed cable never triggers the
/// vendor setup's remove flow.
pub fn base_cable_registered() -> Result<bool, String> {
    let service = windows::core::w!("VBAudioVACMME");
    for _ in 0..3 {
        let mut size = 0;
        let result =
            unsafe { CM_Get_Device_ID_List_SizeW(&mut size, service, CM_GETIDLIST_FILTER_SERVICE) };
        if result != CR_SUCCESS {
            return Err(format!(
                "could not check VB-CABLE registration ({:#x})",
                result.0
            ));
        }
        if size == 0 {
            return Err("Windows returned an empty buffer size for VB-CABLE registration".into());
        }
        let mut devices = vec![0; size as usize];
        let result =
            unsafe { CM_Get_Device_ID_ListW(service, &mut devices, CM_GETIDLIST_FILTER_SERVICE) };
        match result {
            CR_SUCCESS => return Ok(devices[0] != 0),
            CR_BUFFER_SMALL => continue,
            _ => {
                return Err(format!(
                    "could not read VB-CABLE registration ({:#x})",
                    result.0
                ))
            }
        }
    }
    Err("the VB-CABLE device list changed while checking registration".into())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CableEndpoint {
    /// The adapter devnode instance ID, stable across its capture/render children.
    pub adapter_id: String,
    /// True only for the explicitly supported single base VB-CABLE device.
    pub supported_base: bool,
}

fn cable_cache() -> &'static Mutex<HashMap<String, Option<CableEndpoint>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Option<CableEndpoint>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Resolve an opaque WASAPI endpoint ID to a recognized VB-CABLE adapter.
///
/// `Ok(None)` means this is a readable PnP endpoint that is not the supported
/// base VB-CABLE. `Err` means Windows could not provide identity metadata and
/// callers must fail closed rather than treating the endpoint as physical.
pub fn cable_for_endpoint(endpoint_id: &str) -> Result<Option<CableEndpoint>, String> {
    let clean = endpoint_id.strip_prefix("wasapi:").unwrap_or(endpoint_id);
    if let Some(cached) = cable_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(clean)
        .cloned()
    {
        return Ok(cached);
    }

    let pnp_id: Vec<u16> = format!("SWD\\MMDEVAPI\\{clean}")
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut node = 0u32;
    let located =
        unsafe { CM_Locate_DevNodeW(&mut node, PCWSTR(pnp_id.as_ptr()), CM_LOCATE_DEVNODE_NORMAL) };
    if located != CR_SUCCESS {
        return Err(format!(
            "Windows could not resolve endpoint ID to a PnP devnode (configuration result {:#x}); refusing unverified audio routing",
            located.0
        ));
    }

    let mut visited = [0u32; 32];
    let mut visited_len = 0usize;
    let mut resolved = None;
    for _ in 0..32 {
        if visited[..visited_len].contains(&node) {
            return Err("Windows returned a cycle in the endpoint PnP parent chain".into());
        }
        visited[visited_len] = node;
        visited_len += 1;
        let ids = hardware_ids(node)?;
        let (is_vb_audio, supported_base) = classify_hardware_ids(&ids);
        if is_vb_audio {
            resolved = Some(CableEndpoint {
                adapter_id: device_instance_id(node)?,
                supported_base,
            });
            break;
        }
        let mut parent = 0u32;
        let result = unsafe { CM_Get_Parent(&mut parent, node, 0) };
        if result != CR_SUCCESS {
            if result == CR_NO_SUCH_DEVNODE {
                break;
            }
            return Err(format!(
                "Windows could not inspect the endpoint's PnP parent chain (configuration result {:#x})",
                result.0
            ));
        }
        node = parent;
    }
    if visited_len == 32 && resolved.is_none() {
        let mut parent = 0u32;
        if unsafe { CM_Get_Parent(&mut parent, node, 0) } != CR_NO_SUCH_DEVNODE {
            return Err("Windows endpoint PnP parent chain exceeded 32 nodes".into());
        }
    }

    let mut cache = cable_cache().lock().unwrap_or_else(|e| e.into_inner());
    if cache.len() >= 128 {
        cache.clear();
    }
    cache.insert(clean.to_owned(), resolved.clone());
    Ok(resolved)
}

pub(super) fn hardware_ids(node: u32) -> Result<Vec<String>, String> {
    let mut ty = DEVPROP_TYPE_STRING_LIST;
    let mut size = 0u32;
    let first = unsafe {
        CM_Get_DevNode_PropertyW(
            node,
            &DEVPKEY_Device_HardwareIds,
            &mut ty,
            None,
            &mut size,
            0,
        )
    };
    if size == 0 {
        if first == CR_SUCCESS || first == CR_NO_SUCH_VALUE {
            return Ok(Vec::new());
        }
        if first != CR_BUFFER_SMALL {
            return Err(format!(
                "Windows did not expose PnP hardware IDs (configuration result {:#x})",
                first.0
            ));
        }
    }
    let mut bytes = vec![0u8; size as usize];
    let result = unsafe {
        CM_Get_DevNode_PropertyW(
            node,
            &DEVPKEY_Device_HardwareIds,
            &mut ty,
            Some(bytes.as_mut_ptr()),
            &mut size,
            0,
        )
    };
    if result == CR_NO_SUCH_VALUE {
        return Ok(Vec::new());
    }
    if result != CR_SUCCESS {
        return Err(format!(
            "Windows could not read PnP hardware IDs (configuration result {:#x})",
            result.0
        ));
    }
    bytes.truncate((size as usize).min(bytes.len()));
    if ty != DEVPROP_TYPE_STRING_LIST || !bytes.len().is_multiple_of(2) {
        return Err("Windows returned PnP hardware IDs in an unexpected format".into());
    }
    let words: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    Ok(words
        .split(|word| *word == 0)
        .filter(|part| !part.is_empty())
        .map(String::from_utf16_lossy)
        .collect())
}

pub(super) fn device_instance_id(node: u32) -> Result<String, String> {
    let mut buffer = vec![0u16; 512];
    let result = unsafe { CM_Get_Device_IDW(node, &mut buffer, 0) };
    if result != CR_SUCCESS {
        return Err(format!(
            "Windows could not read the VB-CABLE adapter instance ID (configuration result {:#x})",
            result.0
        ));
    }
    let end = buffer.iter().position(|c| *c == 0).unwrap_or(buffer.len());
    Ok(String::from_utf16_lossy(&buffer[..end]))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flow {
    Capture,
    Render,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EndpointRecord {
    pub id: String,
    pub flow: Flow,
    pub cable: Option<CableEndpoint>,
}

/// Select only a supported base VB-CABLE render endpoint paired with its
/// capture endpoint on the same installed adapter instance.
pub fn validate_pair(capture: &EndpointRecord, render: &EndpointRecord) -> Result<(), String> {
    if capture.flow != Flow::Capture {
        return Err("declared cable capture ID is not a capture endpoint".into());
    }
    if render.flow != Flow::Render {
        return Err("declared output ID is not a render endpoint".into());
    }
    if capture.id == render.id {
        return Err("cable capture and render endpoints must have different IDs".into());
    }
    let cap = capture.cable.as_ref().ok_or_else(|| {
        "declared cable capture endpoint is not a recognized base VB-CABLE endpoint (VBAudioVACWDM); install/enable VB-CABLE Pack 46 and choose its matching endpoints".to_owned()
    })?;
    let out = render.cable.as_ref().ok_or_else(|| {
        "selected render endpoint is not a recognized base VB-CABLE endpoint (VBAudioVACWDM); refusing to send audio to a physical or unsupported output".to_owned()
    })?;
    if !cap.supported_base || !out.supported_base {
        return Err("detected VB-Audio cable variant is unsupported; this HushMic build supports only base VB-CABLE hardware ID VBAudioVACWDM".into());
    }
    if cap.adapter_id != out.adapter_id {
        return Err(
            "declared capture and render endpoints belong to different VB-CABLE adapter instances"
                .into(),
        );
    }
    Ok(())
}

pub fn validate_source(source: &EndpointRecord) -> Result<(), String> {
    if source.flow != Flow::Capture {
        return Err("selected source ID is not a capture endpoint".into());
    }
    if source.cable.is_some() {
        return Err("a VB-CABLE capture endpoint cannot be selected as the physical source".into());
    }
    Ok(())
}

fn is_vb_audio_hardware_id(id: &str) -> bool {
    const NEEDLE: &[u8; 7] = b"VBAUDIO";
    id.as_bytes()
        .windows(NEEDLE.len())
        .any(|window| window.eq_ignore_ascii_case(NEEDLE))
}

fn classify_hardware_ids(ids: &[String]) -> (bool, bool) {
    let vb_audio = ids.iter().any(|id| is_vb_audio_hardware_id(id));
    let base = ids
        .iter()
        .any(|id| id.eq_ignore_ascii_case(SUPPORTED_HARDWARE_ID));
    (vb_audio, base)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint(id: &str, flow: Flow, adapter_id: Option<&str>) -> EndpointRecord {
        EndpointRecord {
            id: id.into(),
            flow,
            cable: adapter_id.map(|adapter_id| CableEndpoint {
                adapter_id: adapter_id.into(),
                supported_base: true,
            }),
        }
    }

    #[test]
    fn accepts_only_pair_sharing_one_adapter_instance() {
        let input = endpoint("cap", Flow::Capture, Some("adapter-1"));
        let output = endpoint("render", Flow::Render, Some("adapter-1"));
        assert_eq!(validate_pair(&input, &output), Ok(()));
        let other = endpoint("render-2", Flow::Render, Some("adapter-2"));
        assert!(validate_pair(&input, &other)
            .unwrap_err()
            .contains("different"));
    }

    #[test]
    fn rejects_physical_or_unrecognized_render_endpoint() {
        let input = endpoint("cap", Flow::Capture, Some("adapter-1"));
        let physical = endpoint("speaker", Flow::Render, None);
        assert!(validate_pair(&input, &physical)
            .unwrap_err()
            .contains("physical"));
    }

    #[test]
    fn rejects_cable_capture_as_source_even_when_user_renamed() {
        let cable_capture = endpoint("opaque-id", Flow::Capture, Some("adapter-1"));
        assert!(validate_source(&cable_capture)
            .unwrap_err()
            .contains("cannot"));
    }

    #[test]
    fn validates_role_independently_from_endpoint_identity() {
        let render = endpoint("render", Flow::Render, Some("adapter-1"));
        let capture = endpoint("cap", Flow::Capture, Some("adapter-1"));
        assert!(validate_pair(&render, &capture)
            .unwrap_err()
            .contains("capture"));
    }

    #[test]
    fn recognizes_vendor_hardware_ids_without_using_names() {
        assert_eq!(
            classify_hardware_ids(&["VBAudioVACWDM".into()]),
            (true, true)
        );
        assert_eq!(
            classify_hardware_ids(&["VBAUDIO\\VBAudioVACWDM".into()]),
            (true, false)
        );
        assert_eq!(
            classify_hardware_ids(&["VBAUDIO\\VBAudioCableA".into()]),
            (true, false)
        );
        assert_eq!(
            classify_hardware_ids(&["ROOT\\MEDIA\\Renamed-Cable".into()]),
            (false, false)
        );
        assert_eq!(
            classify_hardware_ids(&["VBAUDIO\\VBAudioVACWDM-spoof".into()]),
            (true, false)
        );
    }
}
