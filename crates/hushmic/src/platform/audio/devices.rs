//! WASAPI endpoint enumeration and physical-vs-virtual cable classification.

use cpal::traits::{DeviceTrait, HostTrait};
use hushmic_core::types::AudioSource;

use super::cable::{
    base_cable_registered, cable_for_endpoint, validate_pair, EndpointRecord, Flow,
};
use super::wasapi_id::device_id;

/// Verified virtual cable capture + render endpoint pair sharing one PnP adapter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CablePair {
    pub capture_id: String,
    pub render_id: String,
    pub adapter_id: String,
}

/// Overall VB-CABLE availability state for diagnostics and UI onboarding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CableHealth {
    Ready(CablePair),
    RegisteredNoPair,
    NotInstalled,
    Error(String),
}

/// Enumerate physical microphone capture endpoints, excluding VB-CABLE virtual
/// endpoints so users cannot accidentally create a feedback loop.
pub fn enumerate_microphones() -> Result<Vec<AudioSource>, String> {
    let host = cpal::host_from_id(cpal::HostId::Wasapi)
        .map_err(|e| format!("WASAPI host unavailable: {e}"))?;
    let captures = host
        .input_devices()
        .map_err(|e| format!("enumerating WASAPI capture devices: {e}"))?;
    let mut out = Vec::new();
    for dev in captures {
        let Ok(id) = device_id(&dev) else { continue };
        let native = id.1.clone();
        if cable_for_endpoint(&native).ok().flatten().is_some() {
            continue;
        }
        let description = dev
            .description()
            .map(|d| d.name().to_owned())
            .unwrap_or_else(|_| native.clone());
        out.push(AudioSource {
            name: id.to_string(),
            description,
        });
    }
    Ok(out)
}

/// Return the default physical microphone endpoint ID, ignoring VB-CABLE if the
/// OS default was previously routed through it.
pub fn default_microphone_id() -> Result<Option<String>, String> {
    let host = cpal::host_from_id(cpal::HostId::Wasapi)
        .map_err(|e| format!("WASAPI host unavailable: {e}"))?;
    let Some(dev) = host.default_input_device() else {
        return Ok(None);
    };
    let id = device_id(&dev)
        .map_err(|e| format!("reading default microphone ID: {e}"))?;
    if cable_for_endpoint(&id.1).ok().flatten().is_some() {
        return Ok(None);
    }
    Ok(Some(id.to_string()))
}

/// Locate a usable base VB-CABLE capture/render endpoint pair sharing one adapter.
pub fn cable_health() -> CableHealth {
    let host = match cpal::host_from_id(cpal::HostId::Wasapi) {
        Ok(h) => h,
        Err(e) => return CableHealth::Error(format!("WASAPI host unavailable: {e}")),
    };
    let captures = match inspect_endpoints(&host, Flow::Capture) {
        Ok(c) => c,
        Err(e) => return CableHealth::Error(e),
    };
    let renders = match inspect_endpoints(&host, Flow::Render) {
        Ok(r) => r,
        Err(e) => return CableHealth::Error(e),
    };
    for cap in &captures {
        for ren in &renders {
            if validate_pair(cap, ren).is_ok() {
                if let Some(cable) = &cap.cable {
                    return CableHealth::Ready(CablePair {
                        capture_id: cap.id.clone(),
                        render_id: ren.id.clone(),
                        adapter_id: cable.adapter_id.clone(),
                    });
                }
            }
        }
    }
    match base_cable_registered() {
        Ok(true) => CableHealth::RegisteredNoPair,
        Ok(false) => CableHealth::NotInstalled,
        Err(e) => CableHealth::Error(e),
    }
}

pub fn find_capture_device(id: &str) -> Result<cpal::Device, String> {
    let target = id.strip_prefix("wasapi:").unwrap_or(id);
    let host = cpal::host_from_id(cpal::HostId::Wasapi)
        .map_err(|e| format!("WASAPI host unavailable: {e}"))?;
    let devices = host
        .input_devices()
        .map_err(|e| format!("enumerating WASAPI capture devices: {e}"))?;
    for dev in devices {
        let dev_id = device_id(&dev)
            .map_err(|e| format!("reading capture endpoint ID: {e}"))?;
        if dev_id.1 == target {
            return Ok(dev);
        }
    }
    Err(format!("capture endpoint was not found: {id}"))
}

pub fn find_render_device(id: &str) -> Result<cpal::Device, String> {
    let target = id.strip_prefix("wasapi:").unwrap_or(id);
    let host = cpal::host_from_id(cpal::HostId::Wasapi)
        .map_err(|e| format!("WASAPI host unavailable: {e}"))?;
    let devices = host
        .output_devices()
        .map_err(|e| format!("enumerating WASAPI render devices: {e}"))?;
    for dev in devices {
        let dev_id = device_id(&dev)
            .map_err(|e| format!("reading render endpoint ID: {e}"))?;
        if dev_id.1 == target {
            return Ok(dev);
        }
    }
    Err(format!("render endpoint was not found: {id}"))
}

fn inspect_endpoints(host: &cpal::Host, flow: Flow) -> Result<Vec<EndpointRecord>, String> {
    let devices: Box<dyn Iterator<Item = cpal::Device>> = match flow {
        Flow::Capture => Box::new(
            host.input_devices()
                .map_err(|e| format!("enumerating capture devices: {e}"))?,
        ),
        Flow::Render => Box::new(
            host.output_devices()
                .map_err(|e| format!("enumerating render devices: {e}"))?,
        ),
    };
    let mut records = Vec::new();
    for dev in devices {
        let Ok(id) = device_id(&dev) else { continue };
        let cable = cable_for_endpoint(&id.1).ok().flatten();
        records.push(EndpointRecord {
            id: id.to_string(),
            flow,
            cable,
        });
    }
    Ok(records)
}
