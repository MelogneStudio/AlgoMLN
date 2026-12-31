use std::collections::HashMap;
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use flate2::read::GzDecoder;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::redirect::Policy;
use reqwest::StatusCode;
use rustls_pki_types::CertificateDer;
use zeroize::Zeroizing;

use crate::abi::{AuditLog, RunMode, ABI_ERR_RATE_LIMITED, ABI_ERR_UNSUPPORTED_MODE};
use crate::key_store::KeyStoreService;
use crate::manifest::ApiAccessCap;

pub const MAX_IN_FLIGHT_PER_PLUGIN: usize = 4;
pub const DEFAULT_RATE_BURST: f64 = 10.0;
pub const DEFAULT_RATE_PER_MIN: f64 = 200.0;
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub const DEFAULT_TOTAL_TIMEOUT: Duration = Duration::from_secs(30);
pub const MAX_REQUEST_BODY_BYTES: usize = 1024 * 1024;
pub const MAX_RESPONSE_BODY_BYTES: usize = 5 * 1024 * 1024;
pub const MAX_DECOMPRESSED_BYTES: usize = 10 * 1024 * 1024;
pub const MAX_REDIRECTS: usize = 3;
pub const MAX_AUDIT_PATH_CHARS: usize = 128;

const SAFE_REQUEST_HEADERS: &[&str] = &[
    "accept",
    "accept-encoding",
    "accept-language",
    "cache-control",
    "content-type",
    "if-modified-since",
    "if-none-match",
    "user-agent",
];

const FORBIDDEN_HEADERS: &[&str] = &[
    "authorization",
    "content-length",
    "cookie",
    "host",
    "transfer-encoding",
];

const FORBIDDEN_AUTH_HEADERS: &[&str] = &["content-length", "cookie", "host", "transfer-encoding"];

struct CancelState {
    owner: String,
    cancelled: bool,
    notify: Arc<tokio::sync::Notify>,
}

/// Auth key reference attached to an outbound plugin HTTP request (N18).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpAuthRef {
    pub header_name: String,
    pub key_name: String,
    pub prefix: Option<String>,
}

/// Outbound HTTP request descriptor supplied by a plugin (no scheme, port, or full URL).
#[derive(Debug, Clone)]
pub struct HttpRequest {
    pub method: String,
    pub host: String,
    pub port: Option<u16>,
    pub use_http_dev: bool,
    pub path_and_query: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub auth: Option<HttpAuthRef>,
    pub timeout_ms: Option<u64>,
}

/// Completed HTTP response delivered to `on_http_response`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Error returned by [`ApiAccessService`] with `PL07xx` code and optional ABI code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiAccessError {
    pub code: &'static str,
    pub abi_err: i32,
    pub message: String,
}

impl ApiAccessError {
    pub fn new(code: &'static str, abi_err: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            abi_err,
            message: message.into(),
        }
    }
}

/// Pluggable DNS resolver so tests can verify resolver call counts and DNS rebinding (N02, N07).
pub trait DnsResolver: Send + Sync {
    fn resolve(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>, String>;
}

/// Default OS DNS resolver using `std::net::ToSocketAddrs`.
#[derive(Debug, Default)]
pub struct SystemDnsResolver;

impl DnsResolver for SystemDnsResolver {
    fn resolve(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>, String> {
        (host, port)
            .to_socket_addrs()
            .map(|iter| iter.collect())
            .map_err(|e| e.to_string())
    }
}

/// Runtime options for [`ApiAccessService`] (timeouts, extra test CA certs, dev HTTP flag).
#[derive(Clone)]
pub struct ApiAccessConfig {
    pub connect_timeout: Duration,
    pub total_timeout: Duration,
    pub max_response_bytes: usize,
    pub max_decompressed_bytes: usize,
    pub dev_allow_http_localhost: bool,
    /// Test-only: allows connecting to loopback IPs after SSRF check (disabled in prod).
    pub test_allow_loopback: bool,
    pub test_extra_root_certs: Vec<CertificateDer<'static>>,
}

impl Default for ApiAccessConfig {
    fn default() -> Self {
        Self {
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            total_timeout: DEFAULT_TOTAL_TIMEOUT,
            max_response_bytes: MAX_RESPONSE_BODY_BYTES,
            max_decompressed_bytes: MAX_DECOMPRESSED_BYTES,
            dev_allow_http_localhost: false,
            test_allow_loopback: false,
            test_extra_root_certs: Vec::new(),
        }
    }
}

#[derive(Debug)]
struct TokenBucket {
    tokens: f64,
    capacity: f64,
    refill_per_sec: f64,
    last: Instant,
}

impl TokenBucket {
    fn new(max_rps: u32) -> Self {
        let cap = (max_rps as f64).clamp(1.0, DEFAULT_RATE_BURST);
        let per_min = ((max_rps as f64) * 60.0).min(DEFAULT_RATE_PER_MIN);
        Self {
            tokens: cap,
            capacity: cap,
            refill_per_sec: per_min / 60.0,
            last: Instant::now(),
        }
    }

    fn try_acquire(&mut self) -> bool {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last).as_secs_f64();
        self.last = now;
        self.tokens = (self.tokens + elapsed * self.refill_per_sec).min(self.capacity);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

struct PluginNetState {
    in_flight: usize,
    bucket: TokenBucket,
}

/// Isolated outbound HTTP service for plugins with SSRF, DNS pinning, rate limits,
/// redirect validation, body caps, and audit logging.
pub struct ApiAccessService {
    resolver: Arc<dyn DnsResolver>,
    key_store: KeyStoreService,
    audit: AuditLog,
    config: ApiAccessConfig,
    runtime: tokio::runtime::Runtime,
    next_handle: AtomicU64,
    plugins: Mutex<HashMap<String, PluginNetState>>,
    cancelled: Mutex<HashMap<u64, CancelState>>,
}

struct HandleGuard<'a> {
    svc: &'a ApiAccessService,
    plugin_id: &'a str,
    handle: u64,
}

impl Drop for HandleGuard<'_> {
    fn drop(&mut self) {
        self.svc.release_handle(self.plugin_id, self.handle);
    }
}

impl ApiAccessService {
    pub fn new(
        resolver: Arc<dyn DnsResolver>,
        key_store: KeyStoreService,
        audit: AuditLog,
        config: ApiAccessConfig,
    ) -> Result<Self, ApiAccessError> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|e| {
                ApiAccessError::new(
                    "PL0711",
                    crate::abi::ABI_ERR_INTERNAL,
                    format!("tokio runtime init failed: {e}"),
                )
            })?;
        Ok(Self {
            resolver,
            key_store,
            audit,
            config,
            runtime,
            next_handle: AtomicU64::new(1),
            plugins: Mutex::new(HashMap::new()),
            cancelled: Mutex::new(HashMap::new()),
        })
    }

    /// Allocates an async request handle after checking run mode, concurrency, and rate limit.
    pub fn allocate_handle(
        &self,
        plugin_id: &str,
        cap: &ApiAccessCap,
        mode: RunMode,
    ) -> Result<u64, ApiAccessError> {
        if mode == RunMode::Backtest {
            return Err(ApiAccessError::new(
                "PL0711",
                ABI_ERR_UNSUPPORTED_MODE,
                "http_request is unavailable in backtest mode",
            ));
        }

        let mut map = self.plugins.lock().unwrap();
        let entry = map
            .entry(plugin_id.to_string())
            .or_insert_with(|| PluginNetState {
                in_flight: 0,
                bucket: TokenBucket::new(cap.max_rps),
            });

        if entry.in_flight >= MAX_IN_FLIGHT_PER_PLUGIN {
            return Err(ApiAccessError::new(
                "PL0710",
                crate::abi::ABI_ERR_RATE_LIMITED,
                "concurrency limit of 4 in-flight requests reached",
            ));
        }
        if !entry.bucket.try_acquire() {
            return Err(ApiAccessError::new(
                "PL0710",
                ABI_ERR_RATE_LIMITED,
                "http_request rate limit exceeded",
            ));
        }
        entry.in_flight += 1;

        let handle = self.next_handle.fetch_add(1, Ordering::Relaxed);
        self.cancelled.lock().unwrap().insert(
            handle,
            CancelState {
                owner: plugin_id.to_string(),
                cancelled: false,
                notify: Arc::new(tokio::sync::Notify::new()),
            },
        );
        Ok(handle)
    }

    pub fn release_handle(&self, plugin_id: &str, handle: u64) {
        if let Ok(mut map) = self.plugins.lock() {
            if let Some(st) = map.get_mut(plugin_id) {
                st.in_flight = st.in_flight.saturating_sub(1);
            }
        }
        if let Ok(mut c) = self.cancelled.lock() {
            c.remove(&handle);
        }
    }

    fn is_cancelled(&self, handle: u64) -> bool {
        self.cancelled
            .lock()
            .ok()
            .and_then(|c| c.get(&handle).map(|st| st.cancelled))
            .unwrap_or(false)
    }

    pub fn cancel(&self, plugin_id: &str, handle: u64) -> bool {
        let notify = {
            let mut c = self.cancelled.lock().unwrap();
            if let Some(st) = c.get_mut(&handle) {
                if st.owner == plugin_id {
                    st.cancelled = true;
                    Some(Arc::clone(&st.notify))
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(n) = notify {
            n.notify_waiters();
            true
        } else {
            false
        }
    }

    /// Executes a validated HTTP request synchronously on the isolated HTTP runtime,
    /// enforcing every Phase P6 rule (`N01`–`N21`).
    pub fn execute_request(
        &self,
        plugin_id: &str,
        cap: &ApiAccessCap,
        req: &HttpRequest,
        mode: RunMode,
    ) -> Result<HttpResponse, ApiAccessError> {
        let handle = self.allocate_handle(plugin_id, cap, mode)?;
        self.execute_with_handle(plugin_id, cap, req, handle)
    }

    /// Executes an already-allocated request handle synchronously and releases it
    /// (including on early error returns or panics).
    pub fn execute_with_handle(
        &self,
        plugin_id: &str,
        cap: &ApiAccessCap,
        req: &HttpRequest,
        handle: u64,
    ) -> Result<HttpResponse, ApiAccessError> {
        let _guard = HandleGuard {
            svc: self,
            plugin_id,
            handle,
        };
        self.execute_inner(plugin_id, cap, req, handle)
    }

    /// Dispatches an already-allocated request handle asynchronously, invoking `on_done`
    /// with the result after releasing the handle.
    pub fn dispatch_with_handle<F>(
        self: &Arc<Self>,
        plugin_id: String,
        cap: ApiAccessCap,
        req: HttpRequest,
        handle: u64,
        on_done: F,
    ) where
        F: FnOnce(u64, Result<HttpResponse, ApiAccessError>) + Send + 'static,
    {
        self.dispatch_with_spawner(plugin_id, cap, req, handle, on_done, |name, job| {
            std::thread::Builder::new().name(name).spawn(job).map(|_| ())
        });
    }

    fn dispatch_with_spawner<F, S>(
        self: &Arc<Self>,
        plugin_id: String,
        cap: ApiAccessCap,
        req: HttpRequest,
        handle: u64,
        on_done: F,
        spawner: S,
    ) where
        F: FnOnce(u64, Result<HttpResponse, ApiAccessError>) + Send + 'static,
        S: FnOnce(String, Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
    {
        let svc = Arc::clone(self);
        let plugin_id_for_err = plugin_id.clone();
        let on_done_slot = Arc::new(Mutex::new(Some(on_done)));
        let on_done_spawn = Arc::clone(&on_done_slot);
        let job: Box<dyn FnOnce() + Send> = Box::new(move || {
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                svc.execute_with_handle(&plugin_id, &cap, &req, handle)
            }))
            .unwrap_or_else(|_| {
                Err(ApiAccessError::new(
                    "PL0711",
                    crate::abi::ABI_ERR_INTERNAL,
                    "HTTP worker panicked",
                ))
            });
            if let Some(cb) = on_done_spawn
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                cb(handle, res);
            }
        });
        if let Err(err) = spawner(format!("algomln-http-{handle}"), job) {
            self.release_handle(&plugin_id_for_err, handle);
            if let Some(cb) = on_done_slot
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                cb(
                    handle,
                    Err(ApiAccessError::new(
                        "PL0711",
                        crate::abi::ABI_ERR_INTERNAL,
                        format!("HTTP worker thread spawn failed: {err}"),
                    )),
                );
            }
        }
    }

    fn execute_inner(
        &self,
        plugin_id: &str,
        cap: &ApiAccessCap,
        req: &HttpRequest,
        handle: u64,
    ) -> Result<HttpResponse, ApiAccessError> {
        // 1. Validate request fields BEFORE any DNS lookup.
        let method = validate_method(&req.method, cap)?;
        let ascii_host = normalize_and_validate_host(&req.host)?;
        if !host_in_allowlist(&ascii_host, &cap.hosts)? {
            return Err(ApiAccessError::new(
                "PL0701",
                crate::abi::ABI_ERR_PERMISSION_DENIED,
                format!("host '{ascii_host}' not in manifest allowlist"),
            ));
        }

        let (scheme, port) = validate_scheme_and_port(
            &ascii_host,
            req.port,
            req.use_http_dev,
            cap,
            self.config.dev_allow_http_localhost,
        )?;
        validate_path_and_query(&req.path_and_query)?;
        if req.body.len() > MAX_REQUEST_BODY_BYTES {
            return Err(ApiAccessError::new(
                "PL0707",
                crate::abi::ABI_ERR_TOO_LARGE,
                "request body exceeds 1 MiB limit",
            ));
        }

        let mut header_map = validate_headers(&req.headers, cap)?;

        // 2. Attach host-side auth header if requested (secret never enters guest or logs).
        let mut auth_header_name: Option<HeaderName> = None;
        if let Some(auth) = &req.auth {
            let lower = auth.header_name.to_ascii_lowercase();
            if FORBIDDEN_AUTH_HEADERS.contains(&lower.as_str()) {
                return Err(ApiAccessError::new(
                    "PL0706",
                    crate::abi::ABI_ERR_PERMISSION_DENIED,
                    format!("auth header '{}' cannot be set by plugins", auth.header_name),
                ));
            }
            let hname = HeaderName::from_bytes(auth.header_name.as_bytes()).map_err(|_| {
                ApiAccessError::new(
                    "PL0711",
                    crate::abi::ABI_ERR_INVALID_ARG,
                    "invalid auth header",
                )
            })?;
            let secret = self
                .key_store
                .resolve_secret_for_host(plugin_id, &auth.key_name)
                .map_err(|e| ApiAccessError::new(e.code, e.abi_err, e.message))?;
            let secret_str = std::str::from_utf8(&secret).map_err(|_| {
                ApiAccessError::new(
                    "PL0711",
                    crate::abi::ABI_ERR_INVALID_ARG,
                    "auth secret must be valid UTF-8 for HTTP header",
                )
            })?;
            let val_str = Zeroizing::new(match &auth.prefix {
                Some(pfx) => format!("{pfx}{secret_str}"),
                None => secret_str.to_string(),
            });
            let hval = HeaderValue::from_str(&val_str).map_err(|_| {
                ApiAccessError::new(
                    "PL0711",
                    crate::abi::ABI_ERR_INVALID_ARG,
                    "auth secret contains invalid header characters",
                )
            })?;
            header_map.insert(hname.clone(), hval);
            auth_header_name = Some(hname);
        }

        let total_timeout = req
            .timeout_ms
            .map(Duration::from_millis)
            .unwrap_or(self.config.total_timeout)
            .min(self.config.total_timeout);

        let started = Instant::now();
        let mut cur_scheme = scheme;
        let mut cur_host = ascii_host;
        let mut cur_port = port;
        let mut cur_path = req.path_and_query.clone();
        let mut cur_method = method;
        let mut cur_body = req.body.clone();
        let mut redirects = 0usize;

        let cancel_notify = self
            .cancelled
            .lock()
            .ok()
            .and_then(|c| c.get(&handle).map(|st| Arc::clone(&st.notify)));

        loop {
            if self
                .cancelled
                .lock()
                .ok()
                .and_then(|c| c.get(&handle).map(|st| st.cancelled))
                .unwrap_or(false)
            {
                return Err(ApiAccessError::new(
                    "PL0711",
                    crate::abi::ABI_ERR_INVALID_ARG,
                    "request cancelled",
                ));
            }

            let remaining = total_timeout
                .checked_sub(started.elapsed())
                .ok_or_else(|| {
                    ApiAccessError::new("PL0708", crate::abi::ABI_ERR_INTERNAL, "request timed out")
                })?;
            if remaining.is_zero() {
                return Err(ApiAccessError::new(
                    "PL0708",
                    crate::abi::ABI_ERR_INTERNAL,
                    "request timed out",
                ));
            }

            // 3. Resolve DNS ONCE for this hop, check EVERY address against SSRF, and pin.
            let addrs = self.resolver.resolve(&cur_host, cur_port).map_err(|e| {
                ApiAccessError::new(
                    "PL0702",
                    crate::abi::ABI_ERR_INTERNAL,
                    format!("DNS resolution failed: {e}"),
                )
            })?;
            if addrs.is_empty() {
                return Err(ApiAccessError::new(
                    "PL0702",
                    crate::abi::ABI_ERR_INTERNAL,
                    "DNS returned zero addresses",
                ));
            }
            for addr in &addrs {
                if is_blocked_ip(addr.ip())
                    && !(self.config.test_allow_loopback && addr.ip().is_loopback())
                {
                    return Err(ApiAccessError::new(
                        "PL0702",
                        crate::abi::ABI_ERR_PERMISSION_DENIED,
                        format!("resolved IP '{}' is blocked by SSRF policy", addr.ip()),
                    ));
                }
            }

            let client = self.build_pinned_client(&cur_host, &addrs, remaining)?;
            let url = format!("{cur_scheme}://{cur_host}:{cur_port}{cur_path}");

            let mut rb = client.request(cur_method.clone(), &url);
            rb = rb.headers(header_map.clone());
            if !cur_body.is_empty() {
                rb = rb.body(cur_body.clone());
            }

            let response = self.runtime.block_on(async {
                let send_fut = tokio::time::timeout(remaining, rb.send());
                let res = if let Some(ref notify) = cancel_notify {
                    let notified = notify.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    if self.is_cancelled(handle) {
                        return Err(ApiAccessError::new(
                            "PL0711",
                            crate::abi::ABI_ERR_INVALID_ARG,
                            "request cancelled",
                        ));
                    }
                    tokio::select! {
                        r = send_fut => r,
                        _ = &mut notified => {
                            return Err(ApiAccessError::new(
                                "PL0711",
                                crate::abi::ABI_ERR_INVALID_ARG,
                                "request cancelled",
                            ));
                        }
                    }
                } else {
                    send_fut.await
                };
                res.map_err(|_| {
                    ApiAccessError::new(
                        "PL0708",
                        crate::abi::ABI_ERR_INTERNAL,
                        "request total timeout exceeded",
                    )
                })?
                .map_err(map_reqwest_err)
            })?;

            let status = response.status();
            if status.is_redirection() {
                if redirects >= MAX_REDIRECTS {
                    return Err(ApiAccessError::new(
                        "PL0709",
                        crate::abi::ABI_ERR_PERMISSION_DENIED,
                        "redirect limit (3) exceeded",
                    ));
                }
                let Some(loc) = response.headers().get(reqwest::header::LOCATION) else {
                    return Err(ApiAccessError::new(
                        "PL0709",
                        crate::abi::ABI_ERR_PERMISSION_DENIED,
                        "redirect missing Location header",
                    ));
                };
                let loc_str = loc.to_str().map_err(|_| {
                    ApiAccessError::new("PL0709", crate::abi::ABI_ERR_INVALID_ARG, "bad Location")
                })?;
                let parsed = reqwest::Url::parse(loc_str)
                    .or_else(|_| reqwest::Url::parse(&url).and_then(|base| base.join(loc_str)))
                    .map_err(|_| {
                        ApiAccessError::new(
                            "PL0709",
                            crate::abi::ABI_ERR_INVALID_ARG,
                            "invalid redirect URL",
                        )
                    })?;

                if !parsed.username().is_empty() || parsed.password().is_some() {
                    return Err(ApiAccessError::new(
                        "PL0709",
                        crate::abi::ABI_ERR_PERMISSION_DENIED,
                        "redirect URL must not contain userinfo",
                    ));
                }

                let next_scheme = parsed.scheme();
                if cur_scheme == "https" && next_scheme == "http" {
                    return Err(ApiAccessError::new(
                        "PL0709",
                        crate::abi::ABI_ERR_PERMISSION_DENIED,
                        "HTTPS to HTTP redirect blocked",
                    ));
                }
                if next_scheme != "https"
                    && !(self.config.dev_allow_http_localhost
                        && cfg!(debug_assertions)
                        && parsed.host_str() == Some("localhost"))
                {
                    return Err(ApiAccessError::new(
                        "PL0709",
                        crate::abi::ABI_ERR_PERMISSION_DENIED,
                        "redirect scheme not allowed",
                    ));
                }

                let raw_host = parsed.host_str().ok_or_else(|| {
                    ApiAccessError::new("PL0709", crate::abi::ABI_ERR_INVALID_ARG, "missing host")
                })?;
                let next_host = normalize_and_validate_host(raw_host)
                    .map_err(|e| ApiAccessError::new("PL0709", e.abi_err, e.message))?;
                if !host_in_allowlist(&next_host, &cap.hosts)? {
                    return Err(ApiAccessError::new(
                        "PL0709",
                        crate::abi::ABI_ERR_PERMISSION_DENIED,
                        format!("redirect target host '{next_host}' not in allowlist"),
                    ));
                }
                let next_port =
                    parsed
                        .port()
                        .unwrap_or(if next_scheme == "https" { 443 } else { 80 });
                if !cap.ports.contains(&next_port) {
                    return Err(ApiAccessError::new(
                        "PL0709",
                        crate::abi::ABI_ERR_PERMISSION_DENIED,
                        format!("redirect port {next_port} not allowed"),
                    ));
                }

                // Never forward auth headers across host or port changes on redirect.
                if next_host != cur_host || next_port != cur_port {
                    if let Some(ref ah) = auth_header_name {
                        header_map.remove(ah);
                    }
                }

                cur_scheme = next_scheme.to_string();
                cur_host = next_host;
                cur_port = next_port;
                cur_path = match parsed.query() {
                    Some(q) => format!("{}?{}", parsed.path(), q),
                    None => parsed.path().to_string(),
                };
                if status == StatusCode::SEE_OTHER
                    || ((status == StatusCode::MOVED_PERMANENTLY || status == StatusCode::FOUND)
                        && cur_method == reqwest::Method::POST)
                {
                    cur_method = reqwest::Method::GET;
                    cur_body.clear();
                }
                redirects += 1;
                continue;
            }

            let is_gzip = response
                .headers()
                .get(reqwest::header::CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.eq_ignore_ascii_case("gzip"));

            // Drop Set-Cookie from returned headers (no cookie jar).
            let mut out_headers = Vec::new();
            for (k, v) in response.headers() {
                if k == reqwest::header::SET_COOKIE {
                    continue;
                }
                if let Ok(vs) = v.to_str() {
                    out_headers.push((k.as_str().to_string(), vs.to_string()));
                }
            }

            let raw_bytes = self.read_bounded_body(
                response,
                started,
                total_timeout,
                cancel_notify.as_deref().map(|n| (handle, n)),
            )?;
            let body = if is_gzip {
                decompress_gzip_bounded(&raw_bytes, self.config.max_decompressed_bytes)?
            } else {
                raw_bytes
            };

            let audit_path = sanitize_audit_path(&cur_path);
            let detail = format!(
                "{} {} path={} status={} req_bytes={} resp_bytes={}",
                cur_method,
                cur_host,
                audit_path,
                status.as_u16(),
                req.body.len(),
                body.len()
            );
            self.audit.record(
                plugin_id,
                "http_request",
                i32::from(status.as_u16()),
                &detail,
            );

            return Ok(HttpResponse {
                status: status.as_u16(),
                headers: out_headers,
                body,
            });
        }
    }

    fn build_pinned_client(
        &self,
        host: &str,
        addrs: &[SocketAddr],
        timeout: Duration,
    ) -> Result<reqwest::Client, ApiAccessError> {
        let connect_to = self.config.connect_timeout.min(timeout);
        let mut builder = reqwest::Client::builder()
            .use_rustls_tls()
            .no_proxy()
            .redirect(Policy::none())
            .connect_timeout(connect_to)
            .timeout(timeout)
            .resolve_to_addrs(host, addrs);

        for cert in &self.config.test_extra_root_certs {
            let reqwest_cert = reqwest::Certificate::from_der(cert.as_ref()).map_err(|e| {
                ApiAccessError::new(
                    "PL0712",
                    crate::abi::ABI_ERR_INTERNAL,
                    format!("invalid test root cert: {e}"),
                )
            })?;
            builder = builder.add_root_certificate(reqwest_cert);
        }

        builder.build().map_err(|e| {
            ApiAccessError::new(
                "PL0712",
                crate::abi::ABI_ERR_INTERNAL,
                format!("HTTP client build failed: {e}"),
            )
        })
    }

    fn read_bounded_body(
        &self,
        mut response: reqwest::Response,
        started: Instant,
        total_timeout: Duration,
        cancel_notify: Option<(u64, &tokio::sync::Notify)>,
    ) -> Result<Vec<u8>, ApiAccessError> {
        let max_bytes = self.config.max_response_bytes;
        self.runtime.block_on(async {
            let mut buf = Vec::new();
            loop {
                let remaining = total_timeout
                    .checked_sub(started.elapsed())
                    .ok_or_else(|| {
                        ApiAccessError::new(
                            "PL0708",
                            crate::abi::ABI_ERR_INTERNAL,
                            "request timed out",
                        )
                    })?;
                if remaining.is_zero() {
                    return Err(ApiAccessError::new(
                        "PL0708",
                        crate::abi::ABI_ERR_INTERNAL,
                        "request timed out",
                    ));
                }
                let chunk_fut = tokio::time::timeout(remaining, response.chunk());
                let chunk_res = if let Some((handle, notify)) = cancel_notify {
                    let notified = notify.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    if self.is_cancelled(handle) {
                        return Err(ApiAccessError::new(
                            "PL0711",
                            crate::abi::ABI_ERR_INVALID_ARG,
                            "request cancelled",
                        ));
                    }
                    tokio::select! {
                        r = chunk_fut => r,
                        _ = &mut notified => {
                            return Err(ApiAccessError::new(
                                "PL0711",
                                crate::abi::ABI_ERR_INVALID_ARG,
                                "request cancelled",
                            ));
                        }
                    }
                } else {
                    chunk_fut.await
                };
                let chunk = chunk_res
                    .map_err(|_| {
                        ApiAccessError::new(
                            "PL0708",
                            crate::abi::ABI_ERR_INTERNAL,
                            "response trickle timed out",
                        )
                    })?
                    .map_err(map_reqwest_err)?;
                let Some(bytes) = chunk else {
                    break;
                };
                if buf.len().saturating_add(bytes.len()) > max_bytes {
                    return Err(ApiAccessError::new(
                        "PL0707",
                        crate::abi::ABI_ERR_TOO_LARGE,
                        format!("response body exceeds {max_bytes} byte limit"),
                    ));
                }
                buf.extend_from_slice(&bytes);
            }
            Ok(buf)
        })
    }
}

fn decompress_gzip_bounded(raw: &[u8], cap: usize) -> Result<Vec<u8>, ApiAccessError> {
    let decoder = GzDecoder::new(raw);
    let mut limited = decoder.take((cap as u64) + 1);
    let mut out = Vec::new();
    limited.read_to_end(&mut out).map_err(|e| {
        ApiAccessError::new(
            "PL0707",
            crate::abi::ABI_ERR_INVALID_ARG,
            format!("gzip decompression failed: {e}"),
        )
    })?;
    if out.len() > cap {
        return Err(ApiAccessError::new(
            "PL0707",
            crate::abi::ABI_ERR_TOO_LARGE,
            "decompressed response exceeds size limit",
        ));
    }
    Ok(out)
}

fn sanitize_audit_path(path_and_query: &str) -> String {
    let path_only = path_and_query
        .split_once('?')
        .map(|(p, _)| p)
        .unwrap_or(path_and_query);
    if path_only.chars().count() <= MAX_AUDIT_PATH_CHARS {
        path_only.to_string()
    } else {
        let mut s: String = path_only.chars().take(MAX_AUDIT_PATH_CHARS).collect();
        s.push_str("...");
        s
    }
}

/// Normalizes a host via IDNA (punycode) and rejects IP literals, wildcards,
/// userinfo/port/path/fragment/query delimiters, whitespace, and control chars (PL0711).
pub fn normalize_and_validate_host(host: &str) -> Result<String, ApiAccessError> {
    if host.is_empty() || host.len() > 253 {
        return Err(ApiAccessError::new(
            "PL0711",
            crate::abi::ABI_ERR_INVALID_ARG,
            "invalid host length",
        ));
    }
    for ch in host.chars() {
        if ch.is_control()
            || ch.is_whitespace()
            || matches!(ch, '@' | ':' | '/' | '?' | '#' | '\\' | '*' | '[' | ']')
        {
            return Err(ApiAccessError::new(
                "PL0711",
                crate::abi::ABI_ERR_INVALID_ARG,
                format!("invalid character in host '{host}'"),
            ));
        }
    }
    if host.parse::<IpAddr>().is_ok() {
        return Err(ApiAccessError::new(
            "PL0711",
            crate::abi::ABI_ERR_INVALID_ARG,
            "IP literals are not allowed in host field",
        ));
    }
    let ascii = idna::domain_to_ascii(host).map_err(|_| {
        ApiAccessError::new(
            "PL0711",
            crate::abi::ABI_ERR_INVALID_ARG,
            format!("IDNA normalization failed for host '{host}'"),
        )
    })?;
    if ascii.parse::<IpAddr>().is_ok() {
        return Err(ApiAccessError::new(
            "PL0711",
            crate::abi::ABI_ERR_INVALID_ARG,
            "IP literals are not allowed in host field",
        ));
    }
    Ok(ascii.to_ascii_lowercase())
}

fn host_in_allowlist(ascii_host: &str, allowlist: &[String]) -> Result<bool, ApiAccessError> {
    for allowed in allowlist {
        let norm = normalize_and_validate_host(allowed)?;
        if norm == ascii_host {
            return Ok(true);
        }
    }
    Ok(false)
}

fn validate_scheme_and_port(
    ascii_host: &str,
    port: Option<u16>,
    use_http_dev: bool,
    cap: &ApiAccessCap,
    dev_allow_http_localhost: bool,
) -> Result<(String, u16), ApiAccessError> {
    if use_http_dev {
        if !(dev_allow_http_localhost && cfg!(debug_assertions) && ascii_host == "localhost") {
            return Err(ApiAccessError::new(
                "PL0703",
                crate::abi::ABI_ERR_PERMISSION_DENIED,
                "plain HTTP scheme not allowed",
            ));
        }
        let p = port.unwrap_or(80);
        if !cap.ports.contains(&p) {
            return Err(ApiAccessError::new(
                "PL0705",
                crate::abi::ABI_ERR_PERMISSION_DENIED,
                format!("port {p} not allowed"),
            ));
        }
        return Ok(("http".to_string(), p));
    }

    let p = port.unwrap_or(443);
    if !cap.ports.contains(&p) {
        return Err(ApiAccessError::new(
            "PL0705",
            crate::abi::ABI_ERR_PERMISSION_DENIED,
            format!("port {p} not allowed"),
        ));
    }
    Ok(("https".to_string(), p))
}

fn validate_method(method: &str, cap: &ApiAccessCap) -> Result<reqwest::Method, ApiAccessError> {
    let upper = method.to_ascii_uppercase();
    if upper == "CONNECT" || upper == "TRACE" {
        return Err(ApiAccessError::new(
            "PL0704",
            crate::abi::ABI_ERR_PERMISSION_DENIED,
            format!("method '{upper}' is never allowed"),
        ));
    }
    let allowed = cap.methods.iter().any(|m| m.eq_ignore_ascii_case(&upper));
    if !allowed {
        return Err(ApiAccessError::new(
            "PL0704",
            crate::abi::ABI_ERR_PERMISSION_DENIED,
            format!("method '{upper}' not allowed by manifest"),
        ));
    }
    match upper.as_str() {
        "GET" => Ok(reqwest::Method::GET),
        "HEAD" => Ok(reqwest::Method::HEAD),
        "POST" => Ok(reqwest::Method::POST),
        "PUT" => Ok(reqwest::Method::PUT),
        "PATCH" => Ok(reqwest::Method::PATCH),
        "DELETE" => Ok(reqwest::Method::DELETE),
        "OPTIONS" => Ok(reqwest::Method::OPTIONS),
        _ => Err(ApiAccessError::new(
            "PL0704",
            crate::abi::ABI_ERR_PERMISSION_DENIED,
            format!("unsupported method '{upper}'"),
        )),
    }
}

fn validate_path_and_query(path_and_query: &str) -> Result<(), ApiAccessError> {
    if !path_and_query.starts_with('/')
        || path_and_query.contains('\r')
        || path_and_query.contains('\n')
    {
        return Err(ApiAccessError::new(
            "PL0711",
            crate::abi::ABI_ERR_INVALID_ARG,
            "path_and_query must start with '/' and contain no CR/LF",
        ));
    }
    Ok(())
}

fn validate_headers(
    headers: &[(String, String)],
    cap: &ApiAccessCap,
) -> Result<HeaderMap, ApiAccessError> {
    let mut out = HeaderMap::new();
    for (name, value) in headers {
        if name.contains('\r')
            || name.contains('\n')
            || value.contains('\r')
            || value.contains('\n')
        {
            return Err(ApiAccessError::new(
                "PL0711",
                crate::abi::ABI_ERR_INVALID_ARG,
                "CR/LF not allowed in headers",
            ));
        }
        let lower = name.to_ascii_lowercase();
        if FORBIDDEN_HEADERS.contains(&lower.as_str()) {
            return Err(ApiAccessError::new(
                "PL0706",
                crate::abi::ABI_ERR_PERMISSION_DENIED,
                format!("header '{name}' cannot be set by plugins"),
            ));
        }
        let in_safe = SAFE_REQUEST_HEADERS.contains(&lower.as_str());
        let in_manifest = cap.headers.iter().any(|h| h.eq_ignore_ascii_case(&lower));
        if !in_safe && !in_manifest {
            return Err(ApiAccessError::new(
                "PL0706",
                crate::abi::ABI_ERR_PERMISSION_DENIED,
                format!("header '{name}' not declared in manifest"),
            ));
        }
        let hn = HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
            ApiAccessError::new(
                "PL0711",
                crate::abi::ABI_ERR_INVALID_ARG,
                "invalid header name",
            )
        })?;
        let hv = HeaderValue::from_str(value).map_err(|_| {
            ApiAccessError::new(
                "PL0711",
                crate::abi::ABI_ERR_INVALID_ARG,
                "invalid header value",
            )
        })?;
        out.insert(hn, hv);
    }
    Ok(out)
}

/// Checks if an IP address belongs to any SSRF-blocked IPv4 or IPv6 range (N05).
pub fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_ipv4(v4),
        IpAddr::V6(v6) => is_blocked_ipv6(v6),
    }
}

fn is_blocked_ipv4(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    o[0] == 0 // 0.0.0.0/8
        || o[0] == 10 // 10.0.0.0/8
        || (o[0] == 100 && (o[1] & 0xc0) == 64) // 100.64.0.0/10
        || o[0] == 127 // 127.0.0.0/8
        || (o[0] == 169 && o[1] == 254) // 169.254.0.0/16
        || (o[0] == 172 && (16..=31).contains(&o[1])) // 172.16.0.0/12
        || (o[0] == 192 && o[1] == 0 && o[2] == 0) // 192.0.0.0/24
        || (o[0] == 192 && o[1] == 0 && o[2] == 2) // 192.0.2.0/24 (TEST-NET-1)
        || (o[0] == 192 && o[1] == 168) // 192.168.0.0/16
        || (o[0] == 198 && (o[1] == 18 || o[1] == 19)) // 198.18.0.0/15
        || (o[0] == 198 && o[1] == 51 && o[2] == 100) // 198.51.100.0/24 (TEST-NET-2)
        || (o[0] == 203 && o[1] == 0 && o[2] == 113) // 203.0.113.0/24 (TEST-NET-3)
        || o[0] >= 224 // 224.0.0.0/4 multicast + 240.0.0.0/4 reserved
}

fn is_blocked_ipv6(v6: Ipv6Addr) -> bool {
    if v6.is_unspecified() || v6.is_loopback() || v6.is_multicast() {
        return true;
    }
    if let Some(v4) = v6.to_ipv4_mapped() {
        return is_blocked_ipv4(v4);
    }
    let seg = v6.segments();
    // Deprecated IPv4-compatible ::/96 -> check embedded IPv4
    if seg[0] == 0 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0 && seg[4] == 0 && seg[5] == 0 {
        let embedded = Ipv4Addr::from(((seg[6] as u32) << 16) | (seg[7] as u32));
        return is_blocked_ipv4(embedded);
    }
    // fe80::/10 link-local
    if (seg[0] & 0xffc0) == 0xfe80 {
        return true;
    }
    // fc00::/7 unique local
    if (seg[0] & 0xfe00) == 0xfc00 {
        return true;
    }
    // Local-use NAT64 64:ff9b:1::/48 (RFC 8215)
    if seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2] == 0x0001 {
        return true;
    }
    // NAT64 64:ff9b::/96 -> check embedded IPv4
    if seg[0] == 0x0064
        && seg[1] == 0xff9b
        && seg[2] == 0
        && seg[3] == 0
        && seg[4] == 0
        && seg[5] == 0
    {
        let embedded = Ipv4Addr::from(((seg[6] as u32) << 16) | (seg[7] as u32));
        return is_blocked_ipv4(embedded);
    }
    // 6to4 2002::/16 -> check embedded IPv4
    if seg[0] == 0x2002 {
        let embedded = Ipv4Addr::from(((seg[1] as u32) << 16) | (seg[2] as u32));
        return is_blocked_ipv4(embedded);
    }
    // Teredo 2001:0000::/32 -> check inverted embedded IPv4
    if seg[0] == 0x2001 && seg[1] == 0x0000 {
        let embedded = Ipv4Addr::from(
            (((seg[6] ^ 0xffff) as u32) << 16) | ((seg[7] ^ 0xffff) as u32),
        );
        return is_blocked_ipv4(embedded);
    }
    false
}

fn map_reqwest_err(err: reqwest::Error) -> ApiAccessError {
    if err.is_timeout() {
        ApiAccessError::new(
            "PL0708",
            crate::abi::ABI_ERR_INTERNAL,
            format!("HTTP timeout: {err}"),
        )
    } else if err.is_connect()
        || err.to_string().to_ascii_lowercase().contains("tls")
        || err.to_string().to_ascii_lowercase().contains("cert")
    {
        ApiAccessError::new(
            "PL0712",
            crate::abi::ABI_ERR_INTERNAL,
            format!("TLS/connection error: {err}"),
        )
    } else {
        ApiAccessError::new(
            "PL0711",
            crate::abi::ABI_ERR_INTERNAL,
            format!("HTTP request failed: {err}"),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cap_with_methods(methods: &[&str]) -> ApiAccessCap {
        ApiAccessCap {
            hosts: vec!["api.example.com".to_string()],
            ports: vec![443],
            methods: methods.iter().map(|m| (*m).to_string()).collect(),
            headers: Vec::new(),
            max_rps: 10,
        }
    }

    #[test]
    fn validate_method_blocks_post_on_get_only_manifest() {
        let cap = cap_with_methods(&["GET"]);
        assert_eq!(validate_method("GET", &cap).unwrap(), reqwest::Method::GET);
        assert_eq!(validate_method("get", &cap).unwrap(), reqwest::Method::GET);
        for denied in ["POST", "post", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"] {
            assert_eq!(
                validate_method(denied, &cap).unwrap_err().code,
                "PL0704",
                "expected {denied} to be denied on GET-only manifest"
            );
        }
    }

    #[test]
    fn validate_method_allows_explicit_opt_in_and_always_denies_connect_trace() {
        let cap = cap_with_methods(&[
            "GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS", "CONNECT", "TRACE",
            "PROPFIND",
        ]);
        assert_eq!(validate_method("HEAD", &cap).unwrap(), reqwest::Method::HEAD);
        assert_eq!(validate_method("post", &cap).unwrap(), reqwest::Method::POST);
        assert_eq!(validate_method("PATCH", &cap).unwrap(), reqwest::Method::PATCH);
        assert_eq!(
            validate_method("OPTIONS", &cap).unwrap(),
            reqwest::Method::OPTIONS
        );
        assert_eq!(validate_method("PUT", &cap).unwrap(), reqwest::Method::PUT);
        assert_eq!(
            validate_method("DELETE", &cap).unwrap(),
            reqwest::Method::DELETE
        );
        for denied in ["CONNECT", "TRACE", "PROPFIND"] {
            assert_eq!(validate_method(denied, &cap).unwrap_err().code, "PL0704");
        }
    }

    #[test]
    fn handle_guard_releases_in_flight_slot_on_panic() {
        let svc = ApiAccessService::new(
            Arc::new(SystemDnsResolver),
            KeyStoreService::default(),
            AuditLog::new(),
            ApiAccessConfig::default(),
        )
        .unwrap();
        let cap = cap_with_methods(&["GET"]);
        let mut handles = Vec::new();
        for _ in 0..MAX_IN_FLIGHT_PER_PLUGIN {
            handles.push(svc.allocate_handle("p1", &cap, RunMode::Live).unwrap());
        }
        assert_eq!(
            svc.allocate_handle("p1", &cap, RunMode::Live)
                .unwrap_err()
                .code,
            "PL0710"
        );

        let h0 = handles.remove(0);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = HandleGuard {
                svc: &svc,
                plugin_id: "p1",
                handle: h0,
            };
            panic!("boom");
        }));

        // Slot released despite unwind.
        let replacement = svc.allocate_handle("p1", &cap, RunMode::Live).unwrap();
        handles.push(replacement);
        for h in handles {
            svc.release_handle("p1", h);
        }
    }

    #[test]
    fn dispatch_spawn_failure_releases_handle_and_notifies_callback() {
        let svc = Arc::new(
            ApiAccessService::new(
                Arc::new(SystemDnsResolver),
                KeyStoreService::default(),
                AuditLog::new(),
                ApiAccessConfig::default(),
            )
            .unwrap(),
        );
        let cap = cap_with_methods(&["GET"]);
        let mut handles = Vec::new();
        for _ in 0..MAX_IN_FLIGHT_PER_PLUGIN {
            handles.push(svc.allocate_handle("p1", &cap, RunMode::Live).unwrap());
        }
        let target = handles.remove(0);
        let req = HttpRequest {
            method: "GET".to_string(),
            host: "api.example.com".to_string(),
            port: Some(443),
            use_http_dev: false,
            path_and_query: "/".to_string(),
            headers: Vec::new(),
            body: Vec::new(),
            auth: None,
            timeout_ms: None,
        };
        let seen = Arc::new(Mutex::new(None));
        let seen_cb = Arc::clone(&seen);
        svc.dispatch_with_spawner(
            "p1".to_string(),
            cap.clone(),
            req,
            target,
            move |h, res| {
                *seen_cb.lock().unwrap() = Some((h, res.unwrap_err().code));
            },
            |_name, _job| Err(std::io::Error::new(std::io::ErrorKind::Other, "no threads")),
        );

        assert_eq!(*seen.lock().unwrap(), Some((target, "PL0711")));
        let replacement = svc.allocate_handle("p1", &cap, RunMode::Live).unwrap();
        handles.push(replacement);
        for h in handles {
            svc.release_handle("p1", h);
        }
    }

    #[test]
    fn is_blocked_ip_blocks_extended_ipv6_and_doc_ipv4_ranges() {
        for addr in [
            "192.0.2.1",
            "198.51.100.5",
            "203.0.113.9",
            "ff02::1",
            "64:ff9b:1::1",
            "2002:7f00:0001::", // 6to4 -> 127.0.0.1
            "2002:0a00:0001::", // 6to4 -> 10.0.0.1
            "2001:0000:4136:e378:8000:63bf:80ff:fffe", // Teredo -> ~80ff:fffe = 127.0.0.1
            "::127.0.0.1",
            "::10.0.0.1",
        ] {
            let ip: IpAddr = addr.parse().unwrap();
            assert!(is_blocked_ip(ip), "expected {addr} to be blocked");
        }
        // Public addresses remain allowed.
        for addr in ["93.184.216.34", "2606:2800:220:1:248:1893:25c8:1946"] {
            let ip: IpAddr = addr.parse().unwrap();
            assert!(!is_blocked_ip(ip), "expected {addr} to be allowed");
        }
    }
}
