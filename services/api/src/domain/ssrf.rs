use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use url::{Host, Url};

use crate::error::{AppError, AppResult};

const MAX_COVER_BYTES: usize = 10 * 1024 * 1024;
const DNS_TIMEOUT: Duration = Duration::from_secs(5);

pub fn is_disallowed_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_disallowed_v4(v4),
        IpAddr::V6(v6) => is_disallowed_v6(v6),
    }
}

fn is_disallowed_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_unspecified()
        || ip.is_multicast()
        || o[0] == 0
        // Carrier-grade NAT 100.64.0.0/10
        || (o[0] == 100 && (o[1] & 0b1100_0000) == 64)
        // IETF protocol assignments 192.0.0.0/24
        || (o[0] == 192 && o[1] == 0 && o[2] == 0)
        // Benchmarking 198.18.0.0/15
        || (o[0] == 198 && (o[1] & 0b1111_1110) == 18)
        // Reserved 240.0.0.0/4
        || o[0] >= 240
}

fn is_disallowed_v6(ip: Ipv6Addr) -> bool {
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return is_disallowed_v4(mapped);
    }
    let seg = ip.segments();
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        // IPv4-compatible IPv6 (::/96)
        || (seg[0] == 0 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0 && seg[4] == 0 && seg[5] == 0)
        // IPv4-translated (::ffff:0:0:0/96)
        || (seg[0] == 0 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0 && seg[4] == 0xffff && seg[5] == 0)
        // Discard-only (100::/64)
        || (seg[0] == 0x0100 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0)
        // Teredo (2001::/32)
        || (seg[0] == 0x2001 && seg[1] == 0)
        // 6to4 (2002::/16)
        || seg[0] == 0x2002
        // Unique local (fc00::/7)
        || (seg[0] & 0xfe00) == 0xfc00
        // Link-local (fe80::/10)
        || (seg[0] & 0xffc0) == 0xfe80
        // Deprecated site-local (fec0::/10)
        || (seg[0] & 0xffc0) == 0xfec0
        // Documentation (2001:db8::/32)
        || (seg[0] == 0x2001 && seg[1] == 0x0db8)
        // NAT64 well-known prefix (64:ff9b::/96)
        || (seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2] == 0 && seg[3] == 0 && seg[4] == 0 && seg[5] == 0)
        // NAT64 local-use prefix (64:ff9b:1::/48)
        || (seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2] == 0x0001)
}

fn is_allowlisted_origin(url: &Url, allowlist: &str) -> bool {
    let origin = url.origin().ascii_serialization();
    allowlist
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .any(|allowed| allowed.eq_ignore_ascii_case(&origin))
}

pub fn validate_remote_image_url(raw_url: &str, allowlist: &str) -> AppResult<Url> {
    let url = Url::parse(raw_url).map_err(|e| AppError::msg(format!("Invalid cover URL: {e}")))?;

    if url.scheme() != "http" && url.scheme() != "https" {
        return Err(AppError::msg("Cover URL must use http or https"));
    }

    if is_allowlisted_origin(&url, allowlist) {
        return Ok(url);
    }

    match url.host() {
        Some(Host::Ipv4(v4)) => {
            if is_disallowed_v4(v4) {
                return Err(AppError::msg("Blocked private/loopback IP for cover URL"));
            }
        }
        Some(Host::Ipv6(v6)) => {
            if is_disallowed_v6(v6) {
                return Err(AppError::msg("Blocked private/loopback IP for cover URL"));
            }
        }
        Some(Host::Domain(domain)) => {
            let normalized = domain.trim_end_matches('.').to_ascii_lowercase();
            if normalized.is_empty()
                || normalized == "localhost"
                || normalized.ends_with(".localhost")
                || normalized.ends_with(".local")
                || normalized.ends_with(".internal")
            {
                return Err(AppError::msg("Blocked local cover URL"));
            }
        }
        None => return Err(AppError::msg("Cover URL missing host")),
    }

    Ok(url)
}

pub fn detect_image_extension(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some("jpg");
    }
    if bytes.len() >= 8 && bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("png");
    }
    if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        return Some("webp");
    }
    if bytes.len() >= 6 && (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        return Some("gif");
    }
    None
}

struct SsrfValidatingResolver {
    allow_private: bool,
}

impl Resolve for SsrfValidatingResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let allow_private = self.allow_private;
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let addrs: Vec<SocketAddr> = tokio::time::timeout(DNS_TIMEOUT, tokio::net::lookup_host((host.as_str(), 0)))
                .await
                .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "DNS lookup timed out"))??
                .collect();
            if addrs.is_empty() {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "Cover URL DNS returned no addresses",
                )) as Box<dyn std::error::Error + Send + Sync>);
            }
            if !allow_private && addrs.iter().any(|addr| is_disallowed_ip(addr.ip())) {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "Blocked private/loopback DNS resolution for cover URL",
                )) as Box<dyn std::error::Error + Send + Sync>);
            }
            let iter: Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

fn cover_http_client(allowlisted: bool) -> AppResult<&'static reqwest::Client> {
    static STRICT_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    static ALLOWLIST_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

    let cell = if allowlisted { &ALLOWLIST_CLIENT } else { &STRICT_CLIENT };
    if let Some(c) = cell.get() {
        return Ok(c);
    }
    let built = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(15))
        .dns_resolver(Arc::new(SsrfValidatingResolver {
            allow_private: allowlisted,
        }))
        .build()
        .map_err(|e| AppError::msg(format!("Failed to build HTTP client: {e}")))?;
    let _ = cell.set(built);
    Ok(cell.get().expect("client initialized"))
}

pub async fn fetch_cover_image(raw_url: &str, allowlist: &str) -> AppResult<(Vec<u8>, &'static str)> {
    let url = validate_remote_image_url(raw_url, allowlist)?;
    let allowlisted = is_allowlisted_origin(&url, allowlist);
    let client = cover_http_client(allowlisted)?;

    let mut resp = client
        .get(url.as_str())
        .send()
        .await
        .map_err(|e| AppError::msg(format!("Cover download error: {e}")))?;
    if !resp.status().is_success() {
        return Err(AppError::msg(format!(
            "Cover download failed with status {}",
            resp.status()
        )));
    }

    if let Some(len) = resp.content_length()
        && len > MAX_COVER_BYTES as u64
    {
        return Err(AppError::msg("Cover image exceeds 10 MB limit"));
    }

    let mut bytes = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| AppError::msg(format!("Cover stream error: {e}")))?
    {
        if bytes.len() + chunk.len() > MAX_COVER_BYTES {
            return Err(AppError::msg("Cover image exceeds 10 MB limit"));
        }
        bytes.extend_from_slice(&chunk);
    }

    let ext = detect_image_extension(&bytes).ok_or_else(|| AppError::msg("Downloaded cover is not a valid image"))?;
    Ok((bytes, ext))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_private_ipv4_ipv6_and_local_domains() {
        for bad in [
            "http://127.0.0.1/cover.jpg",
            "http://169.254.169.254/latest/meta-data/",
            "http://10.0.0.5/cover.jpg",
            "http://100.64.0.1/cover.jpg",
            "http://[::1]/cover.jpg",
            "http://[::ffff:127.0.0.1]/cover.jpg",
            "http://[fe80::1]/cover.jpg",
            "http://localhost./cover.jpg",
            "http://LOCALHOST/cover.jpg",
            "http://metadata.google.internal/computeMetadata/v1/",
            "file:///etc/passwd",
        ] {
            assert!(
                validate_remote_image_url(bad, "").is_err(),
                "expected SSRF block for {bad}"
            );
        }

        assert!(validate_remote_image_url("https://covers.example.com/1.jpg", "").is_ok());
        assert!(validate_remote_image_url("http://127.0.0.1:9000/1.jpg", "http://127.0.0.1:9000").is_ok());
    }

    #[test]
    fn sniffs_supported_image_magic_bytes() {
        assert_eq!(detect_image_extension(&[0xFF, 0xD8, 0xFF, 0xE0]), Some("jpg"));
        assert_eq!(detect_image_extension(b"\x89PNG\r\n\x1a\n\x00"), Some("png"));
        assert_eq!(detect_image_extension(b"RIFF\x00\x00\x00\x00WEBP"), Some("webp"));
        assert_eq!(detect_image_extension(b"GIF89a"), Some("gif"));
        assert_eq!(detect_image_extension(b"<svg></svg>"), None);
    }
}
