use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, ToSocketAddrs};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use corvid_protocol::wire::{PluginHttpHeader, PluginHttpRequest, PluginHttpResponse};
use corvid_protocol::{ProtocolFault, sanitize_fault_message};
use url::Url;

pub const MAX_HTTP_REQUEST_BODY_BYTES: usize = 192 * 1024;
pub const MAX_HTTP_RESPONSE_BODY_BYTES: usize = 192 * 1024;
pub const MAX_HTTP_HEADERS: usize = 32;
pub const MAX_HTTP_RESPONSE_HEADER_BYTES: usize = 16 * 1024;
pub const DEFAULT_HTTP_TIMEOUT_MS: u32 = 10_000;
pub const MAX_HTTP_TIMEOUT_MS: u32 = 15_000;

/// Returns `true` if `ip` is non-public (loopback, RFC1918, link-local / cloud metadata,
/// unspecified, multicast, broadcast, or IPv4-mapped private IPv6).
pub fn is_non_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_non_public_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_non_public_v4(mapped);
            }
            let seg = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || v6.is_unicast_link_local()
                || v6.is_unique_local()
                // Documentation 2001:db8::/32
                || (seg[0] == 0x2001 && seg[1] == 0x0db8)
                // NAT64 64:ff9b::/96
                || (seg[0] == 0x0064 && seg[1] == 0xff9b)
                // 6to4 2002::/16
                || seg[0] == 0x2002
                // Teredo 2001:0000::/32
                || (seg[0] == 0x2001 && seg[1] == 0x0000)
                // Deprecated IPv4-compatible IPv6 ::a.b.c.d
                || seg[0..6] == [0; 6]
                // SIIT IPv4-translated ::ffff:0:0/96
                || (seg[0..4] == [0; 4] && seg[4] == 0xffff && seg[5] == 0)
                // Discard-Only 100::/64
                || (seg[0] == 0x0100 && seg[1..4] == [0; 3])
        }
    }
}

fn is_non_public_v4(v4: Ipv4Addr) -> bool {
    let octets = v4.octets();
    octets[0] == 0
        || v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_unspecified()
        || v4.is_broadcast()
        || v4.is_multicast()
        // Carrier-grade NAT 100.64.0.0/10
        || (octets[0] == 100 && (64..=127).contains(&octets[1]))
        // IETF Protocol Assignments 192.0.0.0/24 & TEST-NET-1 192.0.2.0/24
        || (octets[0] == 192 && octets[1] == 0 && matches!(octets[2], 0 | 2))
        // Benchmarking 198.18.0.0/15
        || (octets[0] == 198 && matches!(octets[1], 18 | 19))
        // TEST-NET-2 198.51.100.0/24
        || (octets[0] == 198 && octets[1] == 51 && octets[2] == 100)
        // TEST-NET-3 203.0.113.0/24
        || (octets[0] == 203 && octets[1] == 0 && octets[2] == 113)
        // Documentation / test nets & reserved 240.0.0.0/4
        || octets[0] >= 240
}

pub fn validate_http_request(
    req: &PluginHttpRequest,
    allowed_domains: &[String],
) -> Result<(Url, String), ProtocolFault> {
    if !matches!(
        req.method.as_str(),
        "GET" | "HEAD" | "POST" | "PUT" | "PATCH" | "DELETE"
    ) {
        return Err(ProtocolFault::new(
            "InvalidArgument",
            "unsupported HTTP method",
        ));
    }
    if req.body.len() > MAX_HTTP_REQUEST_BODY_BYTES {
        return Err(ProtocolFault::new(
            "InvalidArgument",
            &format!("HTTP request body exceeds {MAX_HTTP_REQUEST_BODY_BYTES} bytes"),
        ));
    }
    if req.headers.len() > MAX_HTTP_HEADERS {
        return Err(ProtocolFault::new(
            "InvalidArgument",
            &format!("HTTP request exceeds {MAX_HTTP_HEADERS} headers"),
        ));
    }
    for header in &req.headers {
        validate_header(header)?;
    }

    let url = Url::parse(&req.url)
        .map_err(|_| ProtocolFault::new("InvalidArgument", "invalid HTTP URL"))?;
    if url.scheme() != "https" {
        return Err(ProtocolFault::new(
            "PermissionDenied",
            "only https:// URLs are allowed",
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ProtocolFault::new(
            "InvalidArgument",
            "URL userinfo is not allowed",
        ));
    }
    if let Some(port) = url.port()
        && port != 443
    {
        return Err(ProtocolFault::new(
            "PermissionDenied",
            "only default HTTPS port 443 is allowed",
        ));
    }
    let Some(host) = url.host_str() else {
        return Err(ProtocolFault::new("InvalidArgument", "missing URL host"));
    };
    let normalized_host = host.to_ascii_lowercase();
    if !allowed_domains.iter().any(|d| d == &normalized_host) {
        return Err(ProtocolFault::new(
            "PermissionDenied",
            &format!("domain '{normalized_host}' is not in sandbox.allow_http_domains"),
        ));
    }
    Ok((url, normalized_host))
}

fn validate_header(header: &PluginHttpHeader) -> Result<(), ProtocolFault> {
    let name = header.name.trim();
    if name.is_empty()
        || name.len() > 128
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(ProtocolFault::new(
            "InvalidArgument",
            "invalid HTTP header name",
        ));
    }
    let lower = name.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "host" | "connection" | "content-length" | "transfer-encoding" | "upgrade" | "te"
    ) || lower.starts_with("proxy-")
    {
        return Err(ProtocolFault::new(
            "PermissionDenied",
            &format!("header '{name}' cannot be overridden"),
        ));
    }
    if header.value.len() > 4096 || header.value.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(ProtocolFault::new(
            "InvalidArgument",
            "invalid HTTP header value",
        ));
    }
    Ok(())
}

pub fn resolve_public_ip(host: &str) -> Result<IpAddr, ProtocolFault> {
    let addrs: Vec<_> = (host, 443u16)
        .to_socket_addrs()
        .map_err(|err| {
            ProtocolFault::new("NetworkError", &format!("DNS resolution failed: {err}"))
        })?
        .collect();
    if addrs.is_empty() {
        return Err(ProtocolFault::new(
            "NetworkError",
            "DNS resolution returned no addresses",
        ));
    }
    for addr in &addrs {
        if is_non_public_ip(addr.ip()) {
            return Err(ProtocolFault::new(
                "PermissionDenied",
                "target domain resolved to a non-public IP address",
            ));
        }
    }
    Ok(addrs[0].ip())
}

pub fn execute_http_proxy(
    req: &PluginHttpRequest,
    allowed_domains: &[String],
) -> Result<PluginHttpResponse, ProtocolFault> {
    let (url, host) = validate_http_request(req, allowed_domains)?;
    let pinned_ip = resolve_public_ip(&host)?;
    let timeout_ms = req
        .timeout_ms
        .unwrap_or(DEFAULT_HTTP_TIMEOUT_MS)
        .clamp(1000, MAX_HTTP_TIMEOUT_MS);
    let timeout_secs = timeout_ms.div_ceil(1000).to_string();

    let temp_dir = tempfile::tempdir().map_err(|err| {
        ProtocolFault::new(
            "NetworkError",
            &sanitize_fault_message(&format!("failed to create temp dir: {err}")),
        )
    })?;
    let headers_path = temp_dir.path().join("headers.txt");

    let resolve_pin = match pinned_ip {
        IpAddr::V4(v4) => format!("{host}:443:{v4}"),
        IpAddr::V6(v6) => format!("{host}:443:[{v6}]"),
    };

    let mut cmd = Command::new(if cfg!(windows) { "curl.exe" } else { "curl" });
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd.args([
        "--disable",
        "--globoff",
        "--silent",
        "--show-error",
        "--noproxy",
        "*",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--max-redirs",
        "0",
        "--max-time",
        &timeout_secs,
        "--resolve",
        &resolve_pin,
        "--request",
        &req.method,
        "--header",
        "Expect:",
        "--dump-header",
    ])
    .arg(&headers_path);

    for h in &req.headers {
        let header_arg = if h.value.is_empty() {
            format!("{};", h.name.trim())
        } else {
            format!("{}: {}", h.name.trim(), h.value)
        };
        cmd.arg("--header").arg(header_arg);
    }
    if !req.body.is_empty() {
        cmd.args(["--data-binary", "@-"]);
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    cmd.arg(url.as_str());
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|err| {
        ProtocolFault::new(
            "NetworkError",
            &sanitize_fault_message(&format!("failed to start curl: {err}")),
        )
    })?;

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let stdout_handle = std::thread::spawn(move || {
        let mut out = Vec::new();
        if let Some(ref mut pipe) = stdout_pipe {
            let _ = pipe
                .take((MAX_HTTP_RESPONSE_BODY_BYTES as u64).saturating_add(1))
                .read_to_end(&mut out);
        }
        out
    });
    let stderr_handle = std::thread::spawn(move || {
        let mut err = Vec::new();
        if let Some(ref mut pipe) = stderr_pipe {
            let _ = pipe.take(16 * 1024).read_to_end(&mut err);
        }
        err
    });
    let stdin_handle = if !req.body.is_empty() {
        let stdin_pipe = child.stdin.take();
        let req_body = req.body.clone();
        Some(std::thread::spawn(move || {
            if let Some(mut stdin) = stdin_pipe {
                let _ = stdin.write_all(&req_body);
            }
        }))
    } else {
        None
    };

    let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64 + 2_000);
    let child_status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(h) = stdin_handle {
                    let _ = h.join();
                }
                let _ = stdout_handle.join();
                let _ = stderr_handle.join();
                return Err(ProtocolFault::new(
                    "Timeout",
                    "HTTP proxy request timed out",
                ));
            }
            Err(err) => {
                if let Some(h) = stdin_handle {
                    let _ = h.join();
                }
                let _ = stdout_handle.join();
                let _ = stderr_handle.join();
                return Err(ProtocolFault::new(
                    "NetworkError",
                    &sanitize_fault_message(&format!("HTTP proxy wait failed: {err}")),
                ));
            }
        }
    };
    if let Some(h) = stdin_handle {
        let _ = h.join();
    }

    let body = stdout_handle.join().unwrap_or_default();
    let stderr_bytes = stderr_handle.join().unwrap_or_default();
    if body.len() > MAX_HTTP_RESPONSE_BODY_BYTES {
        return Err(ProtocolFault::new(
            "NetworkError",
            "HTTP response body exceeded limit",
        ));
    }
    if !child_status.success() {
        let err_msg = sanitize_fault_message(&String::from_utf8_lossy(&stderr_bytes));
        return Err(ProtocolFault::new("NetworkError", &err_msg));
    }

    let header_file = std::fs::File::open(&headers_path).map_err(|err| {
        ProtocolFault::new(
            "NetworkError",
            &sanitize_fault_message(&format!("failed to read HTTP response headers: {err}")),
        )
    })?;
    let mut raw_headers_bytes = Vec::new();
    header_file
        .take((MAX_HTTP_RESPONSE_HEADER_BYTES as u64).saturating_add(1))
        .read_to_end(&mut raw_headers_bytes)
        .map_err(|err| {
            ProtocolFault::new(
                "NetworkError",
                &sanitize_fault_message(&format!("failed to read HTTP response headers: {err}")),
            )
        })?;
    if raw_headers_bytes.len() > MAX_HTTP_RESPONSE_HEADER_BYTES {
        return Err(ProtocolFault::new(
            "NetworkError",
            "HTTP response headers exceeded limit",
        ));
    }
    let raw_headers = String::from_utf8_lossy(&raw_headers_bytes);
    let (status, headers) = parse_final_http_response_headers(&raw_headers)?;

    Ok(PluginHttpResponse {
        status,
        headers,
        body,
    })
}

fn parse_final_http_response_headers(
    raw: &str,
) -> Result<(u32, Vec<PluginHttpHeader>), ProtocolFault> {
    let normalized = raw.replace("\r\n", "\n");
    let final_block = normalized
        .rsplit("\n\n")
        .map(str::trim)
        .find(|block| !block.is_empty() && block.starts_with("HTTP/"))
        .ok_or_else(|| ProtocolFault::new("NetworkError", "missing HTTP status line from proxy"))?;

    let mut lines = final_block.lines();
    let status_line = lines
        .next()
        .ok_or_else(|| ProtocolFault::new("NetworkError", "missing HTTP status line from proxy"))?;
    let status: u32 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| ProtocolFault::new("NetworkError", "invalid HTTP status code from proxy"))?;

    let mut headers = Vec::new();
    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            headers.push(PluginHttpHeader {
                name: name.trim().to_owned(),
                value: value.trim().to_owned(),
            });
            if headers.len() >= MAX_HTTP_HEADERS {
                break;
            }
        }
    }
    Ok((status, headers))
}

#[cfg(test)]
mod tests {
    use std::net::Ipv6Addr;

    use super::*;

    #[test]
    fn blocks_ssrf_and_non_public_ips() {
        assert!(is_non_public_ip(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        assert!(is_non_public_ip(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))));
        assert!(is_non_public_ip(IpAddr::V4(Ipv4Addr::new(172, 16, 5, 4))));
        assert!(is_non_public_ip(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1))));
        assert!(is_non_public_ip(IpAddr::V4(Ipv4Addr::new(
            169, 254, 169, 254
        ))));
        assert!(is_non_public_ip(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1))));
        assert!(is_non_public_ip(IpAddr::V6(Ipv6Addr::LOCALHOST)));
        assert!(is_non_public_ip(IpAddr::V6(
            Ipv4Addr::new(127, 0, 0, 1).to_ipv6_mapped()
        )));
        assert!(is_non_public_ip(IpAddr::V6(
            Ipv4Addr::new(169, 254, 169, 254).to_ipv6_mapped()
        )));
        assert!(is_non_public_ip("64:ff9b::127.0.0.1".parse().unwrap()));
        assert!(is_non_public_ip("2002:7f00:0001::1".parse().unwrap()));
        assert!(is_non_public_ip("2001::1".parse().unwrap()));
        assert!(is_non_public_ip(IpAddr::V4(Ipv4Addr::new(0, 0, 0, 1))));
        assert!(is_non_public_ip(IpAddr::V4(Ipv4Addr::new(192, 0, 0, 1))));
        assert!(is_non_public_ip(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1))));
        assert!(is_non_public_ip(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1))));
        assert!(is_non_public_ip(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 1))));
        assert!(is_non_public_ip("::127.0.0.1".parse().unwrap()));
        assert!(is_non_public_ip("::ffff:0:127.0.0.1".parse().unwrap()));
        assert!(is_non_public_ip("100::1".parse().unwrap()));
        assert!(!is_non_public_ip(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))));
    }

    #[test]
    fn parses_final_response_headers_skipping_100_continue() {
        let raw = "HTTP/1.1 100 Continue\r\n\r\nHTTP/2 200 OK\r\nContent-Type: application/json\r\nX-Test: ok\r\n\r\n";
        let (status, headers) = parse_final_http_response_headers(raw).unwrap();
        assert_eq!(status, 200);
        assert_eq!(headers.len(), 2);
        assert_eq!(headers[0].name, "Content-Type");
        assert_eq!(headers[1].value, "ok");
    }

    #[test]
    fn validates_http_request_domains_scheme_and_headers() {
        let allowed = vec!["api.github.com".to_owned()];
        let ok_req = PluginHttpRequest {
            plugin_id: "corvid.sample".into(),
            method: "GET".into(),
            url: "https://api.github.com/repos/DosangGu/corvid".into(),
            headers: vec![PluginHttpHeader {
                name: "Accept".into(),
                value: "application/vnd.github+json".into(),
            }],
            body: Vec::new(),
            timeout_ms: None,
        };
        assert!(validate_http_request(&ok_req, &allowed).is_ok());

        let mut bad_scheme = ok_req.clone();
        bad_scheme.url = "http://api.github.com/repos/DosangGu/corvid".into();
        assert!(validate_http_request(&bad_scheme, &allowed).is_err());

        let mut bad_domain = ok_req.clone();
        bad_domain.url = "https://evil.example.com/steal".into();
        assert!(validate_http_request(&bad_domain, &allowed).is_err());

        let mut bad_port = ok_req.clone();
        bad_port.url = "https://api.github.com:8443/".into();
        assert!(validate_http_request(&bad_port, &allowed).is_err());

        let mut bad_header = ok_req.clone();
        bad_header.headers.push(PluginHttpHeader {
            name: "Host".into(),
            value: "evil.com".into(),
        });
        assert!(validate_http_request(&bad_header, &allowed).is_err());

        for forbidden_name in ["Content-Length", "Transfer-Encoding", "Upgrade", "TE"] {
            let mut bad_req = ok_req.clone();
            bad_req.headers.push(PluginHttpHeader {
                name: forbidden_name.into(),
                value: "1".into(),
            });
            assert!(
                validate_http_request(&bad_req, &allowed).is_err(),
                "expected forbidden header {forbidden_name} to be rejected"
            );
        }
    }
}
