// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Minimal HTTPS POST client shared by the driver's outbound legs and the
// developer-only bridge role. TLS verification uses the platform trust store.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;

use rustls::{pki_types::ServerName, StreamOwned};

/// Resolve a host for the optional vendor leg.
///
/// The on-device binary is statically linked, and a statically linked glibc
/// `getaddrinfo` needs the shared libraries of the glibc it was linked against
/// at runtime — which the battery does not have. So an in-process lookup that
/// fails falls back to the system resolver (`getent`), which is always correct
/// for the running system.
fn resolve(host: &str, port: u16) -> Result<SocketAddr, String> {
    if let Ok(mut addrs) = std::net::ToSocketAddrs::to_socket_addrs(&(host, port)) {
        if let Some(a) = addrs.next() {
            return Ok(a);
        }
    }
    let out = std::process::Command::new("getent")
        .args(["ahostsv4", host])
        .output()
        .map_err(|e| {
            format!("dns {host}: in-process lookup failed and no system resolver is available: {e}")
        })?;
    if !out.status.success() {
        return Err(format!("dns {host}: the system resolver has no answer"));
    }
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let ip = text
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().next())
        .and_then(|s| s.parse::<std::net::IpAddr>().ok())
        .ok_or(format!("dns {host}: unparsible resolver output"))?;
    Ok(SocketAddr::new(ip, port))
}

/// Plain-HTTPS POST client. TLS verification uses the platform trust store
/// compiled into rustls' webpki provider, which is what vendor calls need.
#[cfg_attr(not(feature = "bridge"), allow(dead_code))]
pub fn https_post(url: &str, body: &[u8], content_type: &str) -> Result<Vec<u8>, String> {
    https_post_headers(url, body, content_type, &[])
}

/// `https_post` with extra request headers (the vendor cloud client identifies
/// itself as go-resty, and some vendor endpoints are picky about the shape of
/// the request). Same TLS rules: verify against the system trust store, no
/// IP-literal hosts (the TLS name must be verifiable).
//
// [vendor_cloud] seam: used by the official-server leg and the bridge role.
pub fn https_post_headers(
    url: &str,
    body: &[u8],
    content_type: &str,
    extra: &[(&str, &str)],
) -> Result<Vec<u8>, String> {
    let (host, port, path) = split_url(url)?;
    let ip_hack = host.parse::<std::net::IpAddr>().ok();
    if ip_hack.is_some() {
        return Err(format!(
            "vendor URL {url} has an IP host; TLS name verification impossible"
        ));
    }
    let addr = resolve(&host, port)?;
    let name: ServerName<'_> = host
        .as_str()
        .try_into()
        .map_err(|e: rustls::pki_types::InvalidDnsNameError| e.to_string())?;
    let mut roots = rustls::RootCertStore::empty();
    // Load the platform trust store (hashed PEM links under /etc/ssl/certs on
    // Debian); a vendor call must verify against real roots.
    let mut loaded = 0usize;
    for dir in ["/etc/ssl/certs", "/etc/pki/tls/certs"] {
        if let Ok(rd) = std::fs::read_dir(dir) {
            for entry in rd.flatten() {
                let p = entry.path();
                if p.extension().and_then(|e| e.to_str()) != Some("pem") {
                    continue;
                }
                if let Ok(pem) = std::fs::read(&p) {
                    for c in rustls_pemfile::certs(&mut pem.as_slice()).flatten() {
                        if roots.add(c).is_ok() {
                            loaded += 1;
                        }
                    }
                }
            }
        }
    }
    if loaded == 0 {
        return Err("no TLS root certificates found in /etc/ssl/certs".into());
    }
    rustls_rustcrypto::provider().install_default().ok();
    let cfg = rustls::ClientConfig::builder_with_protocol_versions(&[
        &rustls::version::TLS12,
        &rustls::version::TLS13,
    ])
    .with_root_certificates(roots)
    .with_no_client_auth();
    let conn = rustls::ClientConnection::new(Arc::new(cfg), name.to_owned())
        .map_err(|e: rustls::Error| e.to_string())?;
    let tcp = TcpStream::connect_timeout(&addr, std::time::Duration::from_secs(15))
        .map_err(|e| e.to_string())?;
    tcp.set_read_timeout(Some(std::time::Duration::from_secs(20)))
        .map_err(|e| e.to_string())?;
    tcp.set_write_timeout(Some(std::time::Duration::from_secs(20)))
        .map_err(|e| e.to_string())?;
    let mut tls: StreamOwned<rustls::ClientConnection, TcpStream> = StreamOwned::new(conn, tcp);

    let mut headers = String::new();
    for (k, v) in extra {
        // Header values are our own constants; reject anything that could
        // split the request line.
        if k.contains('\r') || k.contains('\n') || v.contains('\r') || v.contains('\n') {
            return Err("bad header".into());
        }
        headers.push_str(&format!("{k}: {v}\r\n"));
    }
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {host}\r\n{headers}Content-Type: {content_type}\r\n\
         Content-Length: {}\r\nConnection: close\r\nAccept-Encoding: identity\r\n\r\n",
        body.len()
    );
    tls.write_all(req.as_bytes())
        .map_err(|e: std::io::Error| e.to_string())?;
    tls.write_all(body)
        .map_err(|e: std::io::Error| e.to_string())?;
    tls.flush().map_err(|e: std::io::Error| e.to_string())?;

    let mut all = Vec::new();
    tls.read_to_end(&mut all)
        .map_err(|e: std::io::Error| e.to_string())?;
    let split = find_headers_end(&all).ok_or("malformed HTTP response")?;
    let header_text = String::from_utf8_lossy(&all[..split]).to_ascii_lowercase();
    let body = &all[split..];
    if header_text.contains("transfer-encoding: chunked") {
        decode_chunked(body)
    } else {
        Ok(body.to_vec())
    }
}

/// Decode an HTTP/1.1 `Transfer-Encoding: chunked` body (the vendor's dp plane
/// uses it for larger responses).
fn decode_chunked(mut b: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let line_end = b
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or("truncated chunked response")?;
        let line = std::str::from_utf8(&b[..line_end]).map_err(|_| "bad chunk header")?;
        let size_text = line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_text, 16).map_err(|_| "bad chunk size")?;
        b = &b[line_end + 2..];
        if size == 0 {
            break;
        }
        if b.len() < size + 2 {
            return Err("truncated chunk body".into());
        }
        out.extend_from_slice(&b[..size]);
        b = &b[size..];
        if !b.starts_with(b"\r\n") {
            return Err("bad chunk terminator".into());
        }
        b = &b[2..];
    }
    Ok(out)
}

pub(crate) fn find_headers_end(b: &[u8]) -> Option<usize> {
    b.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
}

fn split_url(url: &str) -> Result<(String, u16, String), String> {
    let rest = url
        .strip_prefix("https://")
        .ok_or_else(|| format!("only https:// supported: {url}"))?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h.to_string(), p.parse().map_err(|_| "bad port")?),
        None => (authority.to_string(), 443),
    };
    Ok((host, port, path.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunked_response_bodies_are_decoded() {
        assert_eq!(
            decode_chunked(b"4\r\nWiki\r\n5;ext=1\r\npedia\r\n0\r\n\r\n").unwrap(),
            b"Wikipedia"
        );
        assert!(decode_chunked(b"5\r\nabc").is_err());
    }

    #[test]
    fn split_url_requires_https_and_defaults_port() {
        assert_eq!(
            split_url("https://example.test/x").unwrap(),
            ("example.test".into(), 443, "/x".into())
        );
        assert!(split_url("http://example.test/x").is_err());
    }
}
