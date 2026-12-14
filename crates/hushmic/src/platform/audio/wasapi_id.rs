use cpal::{platform::DeviceInner, Device, DeviceId};
use windows::Win32::System::Com::CoTaskMemFree;

struct TaskMemString(windows::core::PWSTR);

impl Drop for TaskMemString {
    fn drop(&mut self) {
        // IMMDevice::GetId transfers a COM task allocation to the caller.
        unsafe { CoTaskMemFree(Some(self.0.as_ptr().cast())) };
    }
}

/// Read a WASAPI endpoint ID without CPAL's leaking `DeviceTrait::id()` path.
pub(super) fn device_id(device: &Device) -> Result<DeviceId, String> {
    let DeviceInner::Wasapi(wasapi) = device.as_inner();
    let raw = unsafe { wasapi.immdevice().GetId() }
        .map_err(|error| format!("reading WASAPI endpoint ID: {error}"))?;
    let owned = TaskMemString(raw);
    if raw.is_null() {
        return Err("WASAPI returned a null endpoint ID".into());
    }
    let value = unsafe { owned.0.to_string() }
        .map_err(|error| format!("decoding WASAPI endpoint ID: {error}"))?;
    Ok(DeviceId(cpal::HostId::Wasapi, value))
}
