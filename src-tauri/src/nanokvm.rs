//! What a NanoKVM's web interface expects at login, worked out from its public files before
//! anything is sent.
//!
//! - The original NanoKVM's web UI encrypts the password with a key built into its JavaScript
//!   (see `crypto.rs`) and posts that.
//! - NanoKVM Go firmware posts the password as typed (over its HTTPS connection), so the encrypted
//!   form is rejected as a wrong password.
//!
//! Guessing wrong costs a failed login, and NanoKVMs lock accounts after a few of those. So instead
//! of trying both, this reads the device's own (unauthenticated) web UI scripts: if they contain
//! the encryption key, the device wants the encrypted password. It also follows a redirect from
//! `http://` to `https://` on the same host, so the console, its certificate pin and auto-login
//! use the address the device actually serves.

use std::{collections::HashMap, sync::Mutex, time::Duration};

/// Key the original web UI encrypts passwords with (as in `crypto.rs`).
const KEY_MARKER: &str = "nanokvm-sipeed-2024";
/// Limits for reading the web UI's scripts.
const MAX_FILES: usize = 200;
const MAX_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PasswordFormat {
    /// The original NanoKVM: password encrypted as its web UI does.
    Encrypted,
    /// NanoKVM Go: password as typed.
    Plain,
}

pub struct Probe {
    /// Origin the web interface is served from (the saved one, or its HTTPS upgrade).
    pub origin: String,
    pub format: PasswordFormat,
}

/// Results by web UI build (origin plus its entry scripts), so a firmware update is noticed.
#[derive(Default)]
pub struct Formats(Mutex<HashMap<String, PasswordFormat>>);

fn same_host(a: &tauri::Url, b: &tauri::Url) -> bool {
    a.host_str().is_some() && a.host_str() == b.host_str()
}

/// Script paths (`/assets/x.js`) a page or script refers to.
fn script_refs(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    // In HTML: src="/assets/x.js", href="/assets/x.js".
    for part in text.split("=\"/").skip(1) {
        if let Some(path) = part.split('"').next() {
            if path.ends_with(".js") && !path.contains("..") && !path.contains("//") {
                out.push(format!("/{path}"));
            }
        }
    }
    // In scripts: imports of sibling chunks, "./x.js" (any quote style).
    for quote in ['"', '\'', '`'] {
        let open = format!("{quote}./");
        for part in text.split(open.as_str()).skip(1) {
            if let Some(name) = part.split(quote).next() {
                if name.ends_with(".js") && !name.contains('/') && name.len() < 200 {
                    out.push(format!("/assets/{name}"));
                }
            }
        }
    }
    out
}

async fn text(http: &reqwest::Client, url: &str) -> Result<(tauri::Url, String), String> {
    let resp = tokio::time::timeout(Duration::from_secs(10), http.get(url).send())
        .await
        .map_err(|_| "timed out".to_string())?
        .map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }
    let final_url = resp.url().clone();
    let body = resp.text().await.map_err(|e| e.to_string())?;
    Ok((final_url, body))
}

/// Reads the web UI at `base` (an origin) and works out its login format. `http` must accept the
/// device's certificate; only public files are fetched, nothing is sent.
pub async fn probe(http: &reqwest::Client, formats: &Formats, base: &str) -> Result<Probe, String> {
    let saved = tauri::Url::parse(base).map_err(|e| e.to_string())?;
    let (landed, html) = text(http, &format!("{base}/")).await?;
    // Follow an upgrade to HTTPS on the same host; ignore redirects anywhere else.
    let origin = if landed.scheme() == "https" && saved.scheme() == "http" && same_host(&landed, &saved) {
        landed.origin().ascii_serialization()
    } else {
        base.to_string()
    };
    let mut todo = script_refs(&html);
    let build = format!("{origin}|{}", todo.join(","));
    if let Some(format) = formats.0.lock().unwrap().get(&build) {
        return Ok(Probe { origin, format: *format });
    }
    let mut seen = std::collections::HashSet::new();
    let mut bytes = 0usize;
    let mut format = PasswordFormat::Plain;
    while let Some(path) = todo.pop() {
        if !seen.insert(path.clone()) {
            continue;
        }
        if seen.len() > MAX_FILES || bytes > MAX_BYTES {
            return Err("its web interface is larger than expected".into());
        }
        let (_, js) = text(http, &format!("{origin}{path}")).await?;
        bytes += js.len();
        if js.contains(KEY_MARKER) {
            format = PasswordFormat::Encrypted;
            break;
        }
        todo.extend(script_refs(&js));
    }
    if seen.is_empty() {
        return Err("no scripts found on its web page".into());
    }
    formats.0.lock().unwrap().insert(build, format);
    Ok(Probe { origin, format })
}

#[cfg(test)]
mod tests {
    use super::script_refs;

    #[test]
    fn finds_scripts_in_pages_and_imports() {
        let html = r#"<script type="module" src="/assets/index-A1.js"></script>
            <link rel="modulepreload" href="/assets/react-B2.js"><link rel="stylesheet" href="/assets/x.css">"#;
        assert_eq!(script_refs(html), ["/assets/index-A1.js", "/assets/react-B2.js"]);
        let js = r#"import{a}from"./http-C3.js";const l=()=>import(`./login-D4.js`);import('./x/../evil.js')"#;
        assert_eq!(script_refs(js), ["/assets/http-C3.js", "/assets/login-D4.js"]);
    }
}
