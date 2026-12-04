use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, HeaderValue, Method, Request, header};
use ipnet::IpNet;
use tower_governor::GovernorLayer;
use tower_governor::errors::GovernorError;
use tower_governor::governor::GovernorConfigBuilder;
use tower_governor::key_extractor::KeyExtractor;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::set_header::SetResponseHeaderLayer;

use crate::config::AppConfig;

#[derive(Default)]
pub struct RateLimiterRegistry {
    cleanups: Vec<Box<dyn Fn() + Send + Sync>>,
}

impl RateLimiterRegistry {
    pub fn push<F>(&mut self, f: F)
    where
        F: Fn() + Send + Sync + 'static,
    {
        self.cleanups.push(Box::new(f));
    }

    pub fn spawn_cleanup(self) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut interval = tokio::time::interval_at(
                tokio::time::Instant::now() + Duration::from_secs(60),
                Duration::from_secs(60),
            );
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                for cleanup in &self.cleanups {
                    cleanup();
                }
            }
        })
    }
}

pub fn resolve_client_ip(
    headers: &HeaderMap,
    peer_ip: Option<IpAddr>,
    trust_proxy_headers: bool,
    trusted_proxies: &[IpNet],
) -> Option<IpAddr> {
    let peer_is_trusted = if !trusted_proxies.is_empty() {
        peer_ip.is_some_and(|ip| trusted_proxies.iter().any(|net| net.contains(&ip)))
    } else {
        trust_proxy_headers
    };

    if peer_is_trusted {
        if let Some(fwd) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
            let mut valid_ips = fwd
                .rsplit(',')
                .map(str::trim)
                .filter_map(|s| s.parse::<IpAddr>().ok());
            let mut fallback_leftmost = None;
            for ip in valid_ips.by_ref() {
                fallback_leftmost = Some(ip);
                if !trusted_proxies.iter().any(|net| net.contains(&ip)) {
                    return Some(ip);
                }
            }
            if let Some(ip) = fallback_leftmost {
                return Some(ip);
            }
        }
        if let Some(ip) = headers
            .get("x-real-ip")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .and_then(|s| s.parse::<IpAddr>().ok())
        {
            return Some(ip);
        }
    }

    peer_ip
}

#[derive(Debug, Clone)]
pub struct LibrisIpKeyExtractor {
    pub trust_proxy_headers: bool,
    pub trusted_proxies: Arc<Vec<IpNet>>,
}

impl KeyExtractor for LibrisIpKeyExtractor {
    type Key = IpAddr;

    fn extract<T>(&self, req: &Request<T>) -> Result<Self::Key, GovernorError> {
        let peer_ip = req.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip());
        if let Some(ip) = resolve_client_ip(req.headers(), peer_ip, self.trust_proxy_headers, &self.trusted_proxies) {
            return Ok(ip);
        }

        // Fallback for in-process `oneshot` tests without a TCP peer.
        Ok(IpAddr::V4(Ipv4Addr::LOCALHOST))
    }
}

pub fn with_router_rate_limit(
    router: axum::Router<crate::state::AppState>,
    per_period: u32,
    period: Duration,
    trust_proxy_headers: bool,
    trusted_proxies: Arc<Vec<IpNet>>,
    registry: &mut RateLimiterRegistry,
) -> axum::Router<crate::state::AppState> {
    let secs_per_token = (period.as_secs_f64() / per_period.max(1) as f64).max(0.05);
    let config = Arc::new(
        GovernorConfigBuilder::default()
            .per_millisecond((secs_per_token * 1000.0) as u64)
            .burst_size(per_period.max(1))
            .key_extractor(LibrisIpKeyExtractor {
                trust_proxy_headers,
                trusted_proxies,
            })
            .finish()
            .expect("valid governor config"),
    );
    let limiter = Arc::clone(config.limiter());
    registry.push(move || {
        limiter.retain_recent();
        limiter.shrink_to_fit();
    });
    router.layer(GovernorLayer::new(config))
}

pub fn with_rate_limit(
    router: utoipa_axum::router::OpenApiRouter<crate::state::AppState>,
    per_period: u32,
    period: Duration,
    trust_proxy_headers: bool,
    trusted_proxies: Arc<Vec<IpNet>>,
    registry: &mut RateLimiterRegistry,
) -> utoipa_axum::router::OpenApiRouter<crate::state::AppState> {
    let secs_per_token = (period.as_secs_f64() / per_period.max(1) as f64).max(0.05);
    let config = Arc::new(
        GovernorConfigBuilder::default()
            .per_millisecond((secs_per_token * 1000.0) as u64)
            .burst_size(per_period.max(1))
            .key_extractor(LibrisIpKeyExtractor {
                trust_proxy_headers,
                trusted_proxies,
            })
            .finish()
            .expect("valid governor config"),
    );
    let limiter = Arc::clone(config.limiter());
    registry.push(move || {
        limiter.retain_recent();
        limiter.shrink_to_fit();
    });
    router.layer(GovernorLayer::new(config))
}

pub fn cors_layer(config: &AppConfig) -> CorsLayer {
    let origins: Vec<HeaderValue> = config
        .cors_allowed_origins
        .iter()
        .filter_map(|o| HeaderValue::from_str(o).ok())
        .collect();

    let layer = CorsLayer::new()
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers([
            header::CONTENT_TYPE,
            header::AUTHORIZATION,
            header::ACCEPT,
            header::HeaderName::from_static("x-api-key"),
        ])
        .allow_credentials(true);

    if origins.is_empty() {
        layer
    } else {
        layer.allow_origin(AllowOrigin::list(origins))
    }
}

pub fn nosniff_layer() -> SetResponseHeaderLayer<HeaderValue> {
    SetResponseHeaderLayer::if_not_present(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"))
}
