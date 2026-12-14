//! WASAPI render endpoint classification and VB-CABLE playback pair verification
//! for HushMic Speakers.

use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
};

use cpal::traits::{DeviceTrait, HostTrait};
use windows::core::PCWSTR;
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_Parent, CM_Locate_DevNodeW, CM_LOCATE_DEVNODE_NORMAL, CR_NO_SUCH_DEVNODE, CR_SUCCESS,
};

use crate::appstate::OutputDevice;

use super::cable::{
    cable_for_endpoint, device_instance_id, hardware_ids, validate_pair, EndpointRecord, Flow,
};
use super::wasapi_id::device_id;

/// Opaque WASAPI endpoint identifier (prefixed `wasapi:{...}` matching `cpal::DeviceId::to_string()`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct EndpointId(pub String);

/// Render endpoint discovered on Windows with PnP hardware classification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderEndpoint {
    pub id: EndpointId,
    pub label: String,
    pub physical_adapter_id: Option<String>,
    pub is_virtual_cable: bool,
}

/// Verified VB-CABLE render+capture pair sharing a single base adapter instance ID.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaybackCablePair {
    pub render: RenderEndpoint,
    pub capture: EndpointId,
    pub adapter_id: String,
}

/// Snapshot of physical render endpoints and verified VB-CABLE playback pairs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpeakerDevices {
    pub physical_renders: Vec<RenderEndpoint>,
    pub default_physical_render_id: Option<EndpointId>,
    pub playback_pairs: Vec<PlaybackCablePair>,
}

impl SpeakerDevices {
    /// Enumerate physical render devices, default physical render device, and VB-CABLE playback pairs.
    pub fn enumerate() -> Result<Self, String> {
        let host = cpal::host_from_id(cpal::HostId::Wasapi)
            .map_err(|e| format!("WASAPI host unavailable: {e}"))?;
        let output_devices = host
            .output_devices()
            .map_err(|e| format!("enumerating WASAPI render endpoints: {e}"))?;
        let default_output_id = host
            .default_output_device()
            .and_then(|d| device_id(&d).ok())
            .map(|id| id.to_string());

        let mut physical_renders = Vec::new();
        let mut cable_renders = Vec::new();
        let mut default_physical_render_id = None;

        for device in output_devices {
            let dev_id = device_id(&device)
                .map_err(|e| format!("reading WASAPI render endpoint ID: {e}"))?;
            let id_str = dev_id.to_string();
            let native_id = dev_id.1.clone();
            let label = device
                .description()
                .map(|d| d.name().to_owned())
                .unwrap_or_else(|_| native_id.clone());
            let cable = cable_for_endpoint(&native_id)?;
            let is_virtual_cable = cable.is_some();
            let physical_adapter_id = if is_virtual_cable {
                None
            } else {
                physical_audio_adapter_id(&native_id).unwrap_or(None)
            };

            let endpoint = RenderEndpoint {
                id: EndpointId(id_str.clone()),
                label,
                physical_adapter_id: physical_adapter_id.clone(),
                is_virtual_cable,
            };

            if cable.is_some() {
                cable_renders.push((endpoint, native_id, cable));
            } else if physical_adapter_id.is_some() {
                if default_output_id.as_deref() == Some(id_str.as_str()) {
                    default_physical_render_id = Some(endpoint.id.clone());
                }
                physical_renders.push(endpoint);
            }
        }

        let input_devices = host
            .input_devices()
            .map_err(|e| format!("enumerating WASAPI capture endpoints: {e}"))?;
        let mut cable_captures = Vec::new();
        for device in input_devices {
            let Ok(dev_id) = device_id(&device) else { continue };
            let id_str = dev_id.to_string();
            let native_id = dev_id.1.clone();
            if let Ok(Some(cable)) = cable_for_endpoint(&native_id) {
                cable_captures.push((EndpointId(id_str), native_id, cable));
            }
        }

        let mut playback_pairs = Vec::new();
        for (ren_ep, ren_native, ren_cable) in &cable_renders {
            let ren_rec = EndpointRecord {
                id: ren_native.clone(),
                flow: Flow::Render,
                cable: ren_cable.clone(),
            };
            for (cap_id, cap_native, cap_cable) in &cable_captures {
                let cap_rec = EndpointRecord {
                    id: cap_native.clone(),
                    flow: Flow::Capture,
                    cable: Some(cap_cable.clone()),
                };
                if validate_pair(&cap_rec, &ren_rec).is_ok() {
                    playback_pairs.push(PlaybackCablePair {
                        render: ren_ep.clone(),
                        capture: cap_id.clone(),
                        adapter_id: cap_cable.adapter_id.clone(),
                    });
                }
            }
        }

        Ok(Self {
            physical_renders,
            default_physical_render_id,
            playback_pairs,
        })
    }

    /// Convert physical render endpoints into UI [`OutputDevice`] descriptors.
    pub fn output_devices(&self) -> Vec<OutputDevice> {
        self.physical_renders
            .iter()
            .map(|ep| OutputDevice {
                name: ep.id.0.clone(),
                description: ep.label.clone(),
                present: true,
            })
            .collect()
    }

    /// Validate that `(cable_render, cable_capture)` is a verified VB-CABLE pair
    /// and `physical_render` is a distinct verified physical audio device.
    pub fn validate_route(
        &self,
        cable_render: &EndpointId,
        cable_capture: &EndpointId,
        physical_render: &EndpointId,
    ) -> Result<(), String> {
        if cable_render == physical_render || cable_capture == physical_render {
            return Err(
                "Speakers output must be a physical endpoint separate from both VB-CABLE endpoints"
                    .into(),
            );
        }
        let pair = self
            .playback_pairs
            .iter()
            .find(|pair| &pair.render.id == cable_render && &pair.capture == cable_capture)
            .ok_or_else(|| "selected VB-CABLE endpoints are not a verified virtual pair".to_owned())?;
        let physical = self
            .physical_renders
            .iter()
            .find(|endpoint| &endpoint.id == physical_render)
            .ok_or_else(|| {
                "selected Speakers output is not a verified physical render endpoint".to_owned()
            })?;
        let Some(physical_adapter) = physical.physical_adapter_id.as_deref() else {
            return Err("selected Speakers output lacks a verified physical PnP adapter".into());
        };
        if physical.is_virtual_cable || physical_adapter == pair.adapter_id {
            return Err(
                "Speakers output resolves to the VB-CABLE adapter rather than a physical speaker"
                    .into(),
            );
        }
        Ok(())
    }
}

fn physical_adapter_cache() -> &'static Mutex<HashMap<String, Option<String>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Option<String>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn physical_audio_adapter_id(endpoint_id: &str) -> Result<Option<String>, String> {
    let clean = endpoint_id.strip_prefix("wasapi:").unwrap_or(endpoint_id);
    if clean.is_empty() {
        return Ok(None);
    }
    if let Some(cached) = physical_adapter_cache()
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
            "Windows could not resolve render endpoint ID to a PnP devnode ({:#x})",
            located.0
        ));
    }

    let mut visited = [0u32; 32];
    let mut visited_len = 0usize;
    let mut resolved = None;
    for _ in 0..32 {
        if visited[..visited_len].contains(&node) {
            return Err("Windows returned a cycle in the render endpoint PnP chain".into());
        }
        visited[visited_len] = node;
        visited_len += 1;
        let ids = hardware_ids(node)?;
        if ids.iter().any(|id| is_physical_audio_hardware_id(id)) {
            resolved = Some(device_instance_id(node)?);
            break;
        }
        let mut parent = 0u32;
        let result = unsafe { CM_Get_Parent(&mut parent, node, 0) };
        if result == CR_NO_SUCH_DEVNODE {
            break;
        }
        if result != CR_SUCCESS {
            return Err(format!(
                "Windows could not inspect render endpoint PnP ancestry ({:#x})",
                result.0
            ));
        }
        node = parent;
    }
    if visited_len == 32 && resolved.is_none() {
        let mut parent = 0u32;
        if unsafe { CM_Get_Parent(&mut parent, node, 0) } != CR_NO_SUCH_DEVNODE {
            return Err("Windows render endpoint PnP ancestry exceeded 32 nodes".into());
        }
    }

    let mut cache = physical_adapter_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if cache.len() >= 128 {
        cache.clear();
    }
    cache.insert(clean.to_owned(), resolved.clone());
    Ok(resolved)
}

fn is_physical_audio_hardware_id(id: &str) -> bool {
    const PREFIXES: [&[u8]; 7] = [
        b"HDAUDIO\\",
        b"INTELAUDIO\\",
        b"USB\\VID_",
        b"BTHENUM\\",
        b"BTHHFENUM\\",
        b"PCI\\VEN_",
        b"ACPI\\",
    ];
    let bytes = id.as_bytes();
    PREFIXES.iter().any(|prefix| {
        bytes
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn physical(id: &str, adapter: &str) -> RenderEndpoint {
        RenderEndpoint {
            id: EndpointId(id.into()),
            label: id.into(),
            physical_adapter_id: Some(adapter.into()),
            is_virtual_cable: false,
        }
    }

    fn cable_render(id: &str) -> RenderEndpoint {
        RenderEndpoint {
            id: EndpointId(id.into()),
            label: "CABLE Input".into(),
            physical_adapter_id: None,
            is_virtual_cable: true,
        }
    }

    #[test]
    fn validate_route_rejects_loopback_and_unverified_outputs() {
        let devices = SpeakerDevices {
            physical_renders: vec![physical("wasapi:spk", "HDAUDIO\\DEV1")],
            default_physical_render_id: Some(EndpointId("wasapi:spk".into())),
            playback_pairs: vec![PlaybackCablePair {
                render: cable_render("wasapi:cable-out"),
                capture: EndpointId("wasapi:cable-in".into()),
                adapter_id: "ROOT\\VBAUDIO\\0000".into(),
            }],
        };

        assert!(devices
            .validate_route(
                &EndpointId("wasapi:cable-out".into()),
                &EndpointId("wasapi:cable-in".into()),
                &EndpointId("wasapi:spk".into()),
            )
            .is_ok());

        // Loopback onto either VB-CABLE endpoint must fail closed.
        assert!(devices
            .validate_route(
                &EndpointId("wasapi:cable-out".into()),
                &EndpointId("wasapi:cable-in".into()),
                &EndpointId("wasapi:cable-out".into()),
            )
            .is_err());
        assert!(devices
            .validate_route(
                &EndpointId("wasapi:cable-out".into()),
                &EndpointId("wasapi:cable-in".into()),
                &EndpointId("wasapi:unknown".into()),
            )
            .is_err());
    }
}
