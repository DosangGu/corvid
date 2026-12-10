use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, ToSocketAddrs};
use std::process::{Command, Stdio};

use corvid_protocol::ProtocolFault;
use corvid_protocol::wire::{PluginHttpHeader, PluginHttpRequest, PluginHttpResponse};
use url::Url;

pub const MAX_HTTP_REQUEST_BODY_BYTES: usize = 512 * 1024;
pub const MAX_HTTP_RESPONSE_BODY_BYTES: usize = 1024 * 1024;
pub const MAX_HTTP_HEADERS: usize = 32;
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
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || v6.is_unicast_link_local()
                || v6.is_unique_local()
                // Discard/documentation/reserved prefixes
                || (v6.segments()[0] == 0x2001 && v6.segments()[1] == 0x0db8)
        }
    }
}

fn is_non_public_v4(v4: Ipv4Addr) -> bool {
    let octets = v4.octets();
    v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_unspecified()
        || v4.is_broadcast()
        || v4.is_multicast()
        // Carrier-grade NAT 100.64.0.0/10
        || (octets[0] == 100 && (64..=127).contains(&octets[1]))
        // Benchmarking 198.18.0.0/15
        || (octets[0] == 198 && matches!(octets[1], 18 | 19))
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
    if lower == "host" || lower.starts_with("proxy-") || lower == "connection" {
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
        ProtocolFault::new("NetworkError", &format!("failed to create temp dir: {err}"))
    })?;
    let headers_path = temp_dir.path().join("headers.txt");
    let body_path = temp_dir.path().join("body.bin");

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
        "--silent",
        "--show-error",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--max-redirs",
        "0",
        "--max-time",
        &timeout_secs,
        "--max-filesize",
        &MAX_HTTP_RESPONSE_BODY_BYTES.to_string(),
        "--resolve",
        &resolve_pin,
        "--request",
        &req.method,
        "--dump-header",
    ])
    .arg(&headers_path)
    .arg("--output")
    .arg(&body_path)
    .arg("--write-out")
    .arg("%{http_code}");

    for h in &req.headers {
        cmd.arg("--header")
            .arg(format!("{}: {}", h.name.trim(), h.value));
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
        ProtocolFault::new("NetworkError", &format!("failed to start curl: {err}"))
    })?;
    if !req.body.is_empty()
        && let Some(mut stdin) = child.stdin.take()
    {
        let _ = stdin.write_all(&req.body);
    }
    let output = child.wait_with_output().map_err(|err| {
        ProtocolFault::new(
            "NetworkError",
            &format!("HTTP proxy execution failed: {err}"),
        )
    })?;
    if !output.status.success() {
        let err_msg = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(ProtocolFault::new(
            "NetworkError",
            if err_msg.is_empty() {
                "HTTP request failed"
            } else {
                &err_msg
            },
        ));
    }

    let status_str = String::from_utf8_lossy(&output.stdout);
    let status: u32 = status_str
        .trim()
        .parse()
        .map_err(|_| ProtocolFault::new("NetworkError", "invalid HTTP status code from proxy"))?;
    let body = std::fs::read(&body_path).unwrap_or_default();
    if body.len() > MAX_HTTP_RESPONSE_BODY_BYTES {
        return Err(ProtocolFault::new(
            "NetworkError",
            "HTTP response body exceeded limit",
        ));
    }
    let raw_headers = std::fs::read_to_string(&headers_path).unwrap_or_default();
    let headers = parse_response_headers(&raw_headers);
    Ok(PluginHttpResponse {
        status,
        headers,
        body,
    })
}

fn parse_response_headers(raw: &str) -> Vec<PluginHttpHeader> {
    let mut headers = Vec::new();
    for line in raw.lines().skip(1) {
        let trimmed = line.trim_end_matches('\r');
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
    headers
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
        assert!(!is_non_public_ip(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))));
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

        let mut bad_header = ok_req;
        bad_header.headers.push(PluginHttpHeader {
            name: "Host".into(),
            value: "evil.com".into(),
        });
        assert!(validate_http_request(&bad_header, &allowed).is_err());
    }
}
