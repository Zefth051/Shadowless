//! Production transport: the system `curl` (HTTPS only, no automatic redirects, size and time bounded). The Core never
//! links a TLS stack of its own; certificate verification is curl's, and TLS failures are reported as such.

use crate::{FetchError, Response, Transport};
use std::process::Command;

fn curl_command() -> Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut cmd = Command::new("curl.exe");
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd
    }
    #[cfg(not(windows))]
    {
        Command::new("curl")
    }
}

/// Whether a runnable system `curl` exists (the updater's only HTTPS transport).
pub fn curl_available() -> bool {
    curl_command().arg("--version").stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null())
        .status().is_ok_and(|s| s.success())
}

pub struct CurlTransport {
    pub user_agent: String,
}

impl Transport for CurlTransport {
    fn get(&self, url: &str, max_bytes: usize, accept_json: bool) -> Result<Response, FetchError> {
        if !url.starts_with("https://") {
            return Err(FetchError::Other("only HTTPS is allowed".into()));
        }
        let out = curl_command().args(args(max_bytes, accept_json, &self.user_agent)).arg("--").arg(url).output().map_err(|e| FetchError::Other(format!("curl is not available ({})", e.kind())))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            return Err(match out.status.code() {
                Some(35 | 51 | 58 | 60 | 77 | 82 | 83 | 90 | 91) => FetchError::Tls(err),
                _ => FetchError::Other(err),
            });
        }
        parse_response(&out.stdout)
    }
}

/// API calls are small and get a short total limit. The AppImage download is large: a fixed short limit would make it
/// fail on every slow connection, so it gets a long ceiling and is aborted only when it stalls (< 4 KiB/s for 60 s).
fn args(max_bytes: usize, accept_json: bool, user_agent: &str) -> Vec<String> {
    let mut args: Vec<String> = ["--silent", "--show-error", "--suppress-connect-headers", "--proto", "=https", "--max-redirs", "0", "--connect-timeout", "15"]
        .map(String::from).to_vec();
    if accept_json {
        args.extend(["--max-time", "120", "--header", "Accept: application/vnd.github+json", "--header", "X-GitHub-Api-Version: 2022-11-28"].map(String::from));
    } else {
        args.extend(["--max-time", "3600", "--speed-limit", "4096", "--speed-time", "60"].map(String::from));
    }
    args.extend(["--max-filesize".into(), max_bytes.to_string(), "--dump-header".into(), "-".into(), "--user-agent".into(), user_agent.into()]);
    args
}

#[cfg(test)]
#[test]
fn downloads_are_bounded_by_stall_not_by_a_short_total_time() {
    let api = args(1000, true, "ua").join(" ");
    assert!(api.contains("--max-time 120") && api.contains("--proto =https") && api.contains("--max-redirs 0"));
    let download = args(200_000_000, false, "ua").join(" ");
    assert!(download.contains("--max-time 3600") && download.contains("--speed-limit 4096 --speed-time 60"));
    assert!(download.contains("--max-filesize 200000000") && !download.contains("--max-time 120"));
}

/// Splits `--dump-header -` output, skipping informational responses and proxy CONNECT headers.
pub fn parse_response(raw: &[u8]) -> Result<Response, FetchError> {
    let mut rest = raw;
    loop {
        let end = find(rest, b"\r\n\r\n").ok_or_else(|| FetchError::Other("malformed HTTP response".into()))?;
        let head = String::from_utf8_lossy(&rest[..end]).into_owned();
        let body = &rest[end + 4..];
        let status: u16 = head.lines().next().and_then(|l| l.split_whitespace().nth(1)).and_then(|s| s.parse().ok()).ok_or_else(|| FetchError::Other("malformed HTTP status".into()))?;
        let connect = status == 200 && head.lines().next().is_some_and(|line| {
            line.splitn(3, ' ').nth(2).is_some_and(|reason| reason.trim().eq_ignore_ascii_case("connection established"))
        });
        if (100..200).contains(&status) || connect {
            rest = body;
            continue;
        }
        let header = |name: &str| head.lines().skip(1).find_map(|l| l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.trim().to_owned()));
        return Ok(Response {
            status,
            body: body.to_vec(),
            next_page: header("link").is_some_and(|l| l.contains("rel=\"next\"")),
            redirect: header("location"),
        });
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
#[test]
fn proxy_headers_do_not_hide_the_origin_response() {
    let response = parse_response(b"HTTP/1.1 200 Connection established\r\nProxy-Agent: fixture\r\n\r\nHTTP/2 103 Early Hints\r\n\r\nHTTP/2 302 Found\r\nLocation: https://github.com/file\r\n\r\nbody").unwrap();
    assert_eq!(response.status, 302);
    assert_eq!(response.redirect.as_deref(), Some("https://github.com/file"));
    assert_eq!(response.body, b"body");
    assert!(args(100, true, "fixture").iter().any(|arg| arg == "--suppress-connect-headers"));
    let body = b"HTTP/1.1 200 OK\r\n\r\nHTTP/1.1 500 this is body data";
    assert_eq!(parse_response(body).unwrap().body, b"HTTP/1.1 500 this is body data");
    assert!(parse_response(b"HTTP/1.1 200 Connection established\r\n\r\n").is_err());
}
