//! Minimal HTTP transport abstraction for exporter modules.
//!
//! Desktop builds use the system `curl` binary (already relied on by Afterburn's updater) so no
//! additional TLS/HTTP crates are needed. Sensitive headers are passed via a temporary config file
//! (deleted immediately on drop) rather than argv, keeping tokens out of process listings.

use std::collections::BTreeMap;

/// An outgoing HTTP request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
    pub timeout_secs: u64,
}

impl HttpRequest {
    pub fn post_json(url: impl Into<String>, bearer_token: &str, body: String) -> Self {
        Self {
            method: "POST".into(),
            url: url.into(),
            headers: vec![
                ("Authorization".into(), format!("Bearer {bearer_token}")),
                ("Accept".into(), "application/json".into()),
                ("Content-Type".into(), "application/json".into()),
            ],
            body: Some(body),
            timeout_secs: 30,
        }
    }

    pub fn get_json(url: impl Into<String>, bearer_token: &str) -> Self {
        Self {
            method: "GET".into(),
            url: url.into(),
            headers: vec![("Authorization".into(), format!("Bearer {bearer_token}")), ("Accept".into(), "application/json".into())],
            body: None,
            timeout_secs: 30,
        }
    }
}

/// An HTTP response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: String,
}

impl HttpResponse {
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// Lower-cased header lookup.
    pub fn header(&self, name: &str) -> Option<&str> {
        let key = name.to_ascii_lowercase();
        self.headers.get(&key).map(String::as_str)
    }
}

/// Transport trait implemented by [`CurlHttpClient`] on desktop and mocks in tests.
pub trait HttpClient: Send + Sync {
    fn send(&self, req: &HttpRequest) -> Result<HttpResponse, String>;
}

/// Desktop HTTP client backed by the system `curl` executable.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy, Debug, Default)]
pub struct CurlHttpClient;

#[cfg(not(target_arch = "wasm32"))]
struct TempFileGuard(std::path::PathBuf);

#[cfg(not(target_arch = "wasm32"))]
impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn write_temp_file(prefix: &str, contents: &[u8]) -> Result<TempFileGuard, String> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let pid = std::process::id();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let path = std::env::temp_dir().join(format!("afterburn-{prefix}-{pid}-{seq}-{nanos}.tmp"));

    #[cfg(unix)]
    let mut file = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&path)
            .map_err(|e| format!("Could not create temporary HTTP file: {e}"))?
    };
    #[cfg(not(unix))]
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&path)
        .map_err(|e| format!("Could not create temporary HTTP file: {e}"))?;

    file.write_all(contents).map_err(|e| format!("Could not write temporary HTTP file: {e}"))?;
    Ok(TempFileGuard(path))
}

#[cfg(not(target_arch = "wasm32"))]
fn escape_curl_config_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\r' | '\n' => {}
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(not(target_arch = "wasm32"))]
fn parse_headers(raw: &str) -> BTreeMap<String, String> {
    // When redirects occur, curl dumps multiple HTTP status blocks; keep the last block's headers.
    let mut map = BTreeMap::new();
    for line in raw.lines() {
        let trimmed = line.trim_end_matches('\r');
        if trimmed.starts_with("HTTP/") {
            map.clear();
            continue;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            map.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    map
}

#[cfg(not(target_arch = "wasm32"))]
impl HttpClient for CurlHttpClient {
    fn send(&self, req: &HttpRequest) -> Result<HttpResponse, String> {
        use std::io::Write;
        use std::process::{Command, Stdio};

        if !req.url.starts_with("https://") {
            return Err(format!("Refusing non-HTTPS URL: {}", req.url));
        }

        // Put headers in a short-lived config file so Bearer tokens never appear in process argv.
        let mut cfg = String::new();
        for (name, value) in &req.headers {
            let line = format!("{name}: {value}");
            cfg.push_str("header = \"");
            cfg.push_str(&escape_curl_config_value(&line));
            cfg.push_str("\"\n");
        }
        let cfg_guard = write_temp_file("curl-cfg", cfg.as_bytes())?;
        let hdr_guard = write_temp_file("curl-hdr", b"")?;

        let mut cmd = Command::new("curl");
        cmd.args([
            "-sS",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--max-time",
            &req.timeout_secs.max(1).to_string(),
            "-X",
            &req.method,
            "-K",
        ])
        .arg(&cfg_guard.0)
        .arg("-D")
        .arg(&hdr_guard.0)
        .args(["-w", "\n%{http_code}"]);

        if req.body.is_some() {
            cmd.args(["--data-binary", "@-"]);
            cmd.stdin(Stdio::piped());
        } else {
            cmd.stdin(Stdio::null());
        }
        cmd.arg("--").arg(&req.url);
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = cmd.spawn().map_err(|e| format!("Could not run curl: {e}"))?;
        if let Some(body) = &req.body
            && let Some(mut stdin) = child.stdin.take()
        {
            stdin.write_all(body.as_bytes()).map_err(|e| format!("Could not send HTTP request body: {e}"))?;
        }
        let output = child.wait_with_output().map_err(|e| format!("HTTP request failed: {e}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(if stderr.is_empty() {
                "Network request failed. Check your connection and try again.".into()
            } else {
                format!("Network request failed: {stderr}")
            });
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let (body, status_str) = stdout.rsplit_once('\n').unwrap_or(("", stdout.as_ref()));
        let status = status_str
            .trim()
            .parse::<u16>()
            .map_err(|_| format!("Unexpected HTTP status from curl: {:?}", status_str.trim()))?;
        let raw_headers = std::fs::read_to_string(&hdr_guard.0).unwrap_or_default();
        let headers = parse_headers(&raw_headers);
        Ok(HttpResponse { status, headers, body: body.to_string() })
    }
}

/// Stub client for wasm32 builds where desktop subprocess HTTP is unavailable.
#[cfg(target_arch = "wasm32")]
#[derive(Clone, Copy, Debug, Default)]
pub struct CurlHttpClient;

#[cfg(target_arch = "wasm32")]
impl HttpClient for CurlHttpClient {
    fn send(&self, _req: &HttpRequest) -> Result<HttpResponse, String> {
        Err("Direct HTTP export modules require the desktop app.".into())
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    #[test]
    fn refuses_non_https_urls() {
        let req = HttpRequest::get_json("http://api.miro.com/v2/boards", "secret");
        assert!(CurlHttpClient.send(&req).unwrap_err().contains("non-HTTPS"));
    }

    #[test]
    fn parses_last_http_header_block_case_insensitively() {
        let raw = "HTTP/1.1 301 Moved\r\nLocation: https://example.com\r\n\r\nHTTP/2 429\r\nRetry-After: 3\r\nContent-Type: application/json\r\n";
        let headers = parse_headers(raw);
        assert_eq!(headers.get("retry-after").map(String::as_str), Some("3"));
        assert!(!headers.contains_key("location"));
    }

    #[test]
    fn escapes_curl_config_quotes_and_newlines() {
        assert_eq!(escape_curl_config_value("a\"b\\c\r\nd"), "a\\\"b\\\\cd");
    }
}
