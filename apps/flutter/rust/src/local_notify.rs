//! Native Windows local toast notifications for background domain-block
//! notices (`PeakPass.PPVPN` AppUserModelID registered in [`crate::aumid`]).

#[cfg(any(windows, test))]
fn escape_xml(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(any(windows, test))]
fn build_toast_xml(title: &str, body: &str) -> String {
    let safe_title = escape_xml(title.trim());
    let safe_body = escape_xml(body.trim());
    format!(
        "<toast><visual><binding template=\"ToastGeneric\"><text>{safe_title}</text><text>{safe_body}</text></binding></visual></toast>"
    )
}

#[cfg(windows)]
pub(crate) fn show_windows_toast(domain: &str, title: &str, body: &str) -> bool {
    use windows::core::HSTRING;
    use windows::Data::Xml::Dom::XmlDocument;
    use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};

    if domain.trim().is_empty() || (title.trim().is_empty() && body.trim().is_empty()) {
        return false;
    }
    let xml = build_toast_xml(
        if title.trim().is_empty() {
            "PPVPN"
        } else {
            title
        },
        body,
    );
    let Ok(doc) = XmlDocument::new() else {
        return false;
    };
    if doc.LoadXml(&HSTRING::from(xml)).is_err() {
        return false;
    }
    let Ok(toast) = ToastNotification::CreateToastNotification(&doc) else {
        return false;
    };
    // Tag limits length on Windows to 16 chars; hash/prefix keeps per-domain replacement stable.
    let tag: String = domain
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .take(16)
        .collect();
    if !tag.is_empty() {
        let _ = toast.SetTag(&HSTRING::from(tag));
    }
    let Ok(notifier) =
        ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from("PeakPass.PPVPN"))
    else {
        return false;
    };
    notifier.Show(&toast).is_ok()
}

#[cfg(not(windows))]
pub(crate) fn show_windows_toast(_domain: &str, _title: &str, _body: &str) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toast_xml_escapes_special_and_control_characters() {
        let xml = build_toast_xml("Blocked <domain> & \"quote\"", "Line '1'\x07 > 0");
        assert_eq!(
            xml,
            "<toast><visual><binding template=\"ToastGeneric\"><text>Blocked &lt;domain&gt; &amp; &quot;quote&quot;</text><text>Line &apos;1&apos; &gt; 0</text></binding></visual></toast>"
        );
    }
}
