//! Windows WinRT desktop toast notifications attributed to HushMic's AUMID.

use std::thread;

use windows::core::HSTRING;
use windows::Data::Xml::Dom::XmlDocument;
use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};
use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};

use super::desktop_window::APP_USER_MODEL_ID;

/// Asynchronous toast notification dispatcher that never blocks the UI or audio loop.
#[derive(Clone, Debug, Default)]
pub struct Notifier {
    app_id: &'static str,
}

impl Notifier {
    /// Construct a notifier bound to [`APP_USER_MODEL_ID`].
    pub fn new() -> Self {
        Self {
            app_id: APP_USER_MODEL_ID,
        }
    }

    /// Show a Windows toast notification on a detached MTA thread.
    pub fn show(&self, title: impl Into<String>, body: impl Into<String>) {
        let title = title.into();
        let body = body.into();
        let app_id = self.app_id;
        let _ = thread::Builder::new()
            .name("hushmic-toast".into())
            .spawn(move || {
                let _ = show_blocking(app_id, &title, &body);
            });
    }
}

fn show_blocking(app_id: &str, title: &str, body: &str) -> Result<(), String> {
    let _ro = RoGuard::init()?;
    let xml = format!(
        "<toast><visual><binding template=\"ToastGeneric\"><text>{}</text><text>{}</text></binding></visual></toast>",
        escape_xml(title),
        escape_xml(body),
    );
    let doc = XmlDocument::new().map_err(|e| format!("XmlDocument::new failed: {e}"))?;
    doc.LoadXml(&HSTRING::from(xml))
        .map_err(|e| format!("XmlDocument::LoadXml failed: {e}"))?;
    let toast = ToastNotification::CreateToastNotification(&doc)
        .map_err(|e| format!("CreateToastNotification failed: {e}"))?;
    let notifier = ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(app_id))
        .or_else(|_| ToastNotificationManager::CreateToastNotifier())
        .map_err(|e| format!("CreateToastNotifier failed: {e}"))?;
    notifier
        .Show(&toast)
        .map_err(|e| format!("ToastNotifier::Show failed: {e}"))?;
    Ok(())
}

struct RoGuard;

impl RoGuard {
    fn init() -> Result<Self, String> {
        unsafe { RoInitialize(RO_INIT_MULTITHREADED) }
            .map_err(|e| format!("RoInitialize failed: {e}"))?;
        Ok(Self)
    }
}

impl Drop for RoGuard {
    fn drop(&mut self) {
        unsafe { RoUninitialize() };
    }
}

fn escape_xml(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            '\t' | '\n' | '\r' => escaped.push(ch),
            ch if (ch as u32) >= 0x20 && !matches!(ch as u32, 0xfffe | 0xffff) => escaped.push(ch),
            _ => escaped.push('\u{fffd}'),
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_xml_special_characters() {
        assert_eq!(
            escape_xml("Mic <\"USB\" & 'Line'>"),
            "Mic &lt;&quot;USB&quot; &amp; &apos;Line&apos;&gt;"
        );
    }
}
