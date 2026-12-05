//! HTML pages served on the LAN (share page) and to the PC browser (pairing page). Text matches the Python server.

use crate::util::escape_html;

const PAGE_TEMPLATE: &str = r#"<!doctype html><html lang="en"><meta charset="utf-8">{head}
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>{title}</title>
<style>
body{font:16px system-ui;max-width:700px;margin:2rem auto;padding:0 1rem}
video{width:100%;background:#111} img{max-width:100%;height:auto}
a.download{display:block;padding:1rem;background:#1769aa;color:white;text-align:center;border-radius:8px;margin-top:1rem}
li{margin:0.5rem 0} form{display:inline}
.recorder-warning{color:#a62020;font-weight:bold}
</style><main>{body}</main></html>
"#;

pub fn page(title: &str, body: &str, refresh: bool) -> String {
    let head = if refresh { r#"<meta http-equiv="refresh" content="30">"# } else { "" };
    PAGE_TEMPLATE
        .replace("{head}", head)
        .replace("{title}", &escape_html(title))
        .replace("{body}", body)
}

pub fn share(name: &str, poster: Option<&str>, stream_url: &str, download_url: &str) -> String {
    let poster_attr = poster.map(|url| format!(r#" poster="{url}""#)).unwrap_or_default();
    let body = format!(
        r#"<h1>{name}</h1><video controls playsinline preload="metadata"{poster_attr} src="{stream_url}"></video><a class="download" href="{download_url}">Download</a><p>On iPhone, open Files → Downloads, tap the video, then tap Share → Save Video to move it to Photos. You can also ask staff to send it with AirDrop.</p>"#,
        name = escape_html(name),
    );
    page("Share video", &body, false)
}

pub fn pairing(qr_available: bool, nonce: &str, devices: &[(String, String, Option<String>)]) -> String {
    let form = format!(r#"<form action="/pair/manage" method="post"><input type="hidden" name="nonce" value="{nonce}">"#);
    let items: String = devices
        .iter()
        .map(|(id, name, recorder)| {
            format!(
                r#"<li>{name}{recorder} {form}<button name="remove" value="{id}">Remove</button></form></li>"#,
                name = escape_html(name),
                recorder = recorder.clone().unwrap_or_default(),
                id = escape_html(id),
            )
        })
        .collect();
    let items = if items.is_empty() { "<li>No devices paired</li>".to_string() } else { items };
    let qr = if qr_available {
        r#"<p>Scan this code in the Saver or Reader app.</p><img src="/pair/qr.png" alt="Pairing QR code">"#
    } else {
        "<p>Join the booth Wi-Fi to generate a pairing code.</p>"
    };
    let body = format!(
        "<h1>Pair a device</h1>{qr}{form}<button>Renew pairing code</button></form><h2>Paired devices</h2><ul>{items}</ul>"
    );
    page("Pair a device", &body, true)
}

pub fn recorder_label(status: &str, last_seen: Option<&str>) -> String {
    if status == "not_reporting" {
        let label = match last_seen {
            Some(seen) => format!("Not reporting since {seen}"),
            None => "Not reporting".to_string(),
        };
        return format!(r#" <span class="recorder-warning">{label}</span>"#);
    }
    let mut chars = status.chars();
    let capitalised = match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    };
    format!(" · {capitalised} · Last seen {}", last_seen.unwrap_or("never"))
}
