use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use algomln_plugin::{
    hmac_sha256, is_blocked_ip, normalize_and_validate_host, scan_and_validate_module,
    ApiAccessCap, ApiAccessConfig, ApiAccessService, AuditLog, Capabilities, DnsResolver,
    FailingKeyBackend, HostClock, HostRuntimeConfig, HttpAuthRef, HttpRequest, KeyStoreCap,
    KeyStoreService, Limits, Manifest, MemoryKeyBackend, PluginHost, PluginMeta, RunMode,
    ABI_ERR_PERMISSION_DENIED, ABI_ERR_RATE_LIMITED, ABI_ERR_UNSUPPORTED_MODE,
    ALLOWED_KEY_IPC_COMMANDS,
};
use flate2::write::GzEncoder;
use flate2::Compression;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn api_cap(
    hosts: Vec<&str>,
    ports: Vec<u16>,
    methods: Vec<&str>,
    headers: Vec<&str>,
) -> ApiAccessCap {
    ApiAccessCap {
        hosts: hosts.into_iter().map(String::from).collect(),
        ports,
        methods: methods.into_iter().map(String::from).collect(),
        headers: headers.into_iter().map(String::from).collect(),
        max_rps: 10,
    }
}

struct MockResolver {
    calls: AtomicUsize,
    responses: Mutex<Vec<Vec<SocketAddr>>>,
}

impl MockResolver {
    fn single(addr: SocketAddr) -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            responses: Mutex::new(vec![vec![addr]]),
        })
    }

    fn sequence(seq: Vec<Vec<SocketAddr>>) -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            responses: Mutex::new(seq),
        })
    }

    fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl DnsResolver for MockResolver {
    fn resolve(&self, _host: &str, _port: u16) -> Result<Vec<SocketAddr>, String> {
        let idx = self.calls.fetch_add(1, Ordering::SeqCst);
        let guard = self.responses.lock().unwrap();
        let chosen = guard.get(idx).or_else(|| guard.last()).cloned();
        chosen.ok_or_else(|| "no mock DNS records".to_string())
    }
}

fn spawn_http_server<F>(handler: F) -> u16
where
    F: Fn(String) -> Vec<u8> + Send + Sync + 'static,
{
    let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = std_listener.local_addr().unwrap().port();
    std_listener.set_nonblocking(true).unwrap();
    let handler = Arc::new(handler);

    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let listener = TcpListener::from_std(std_listener).unwrap();
            while let Ok((mut stream, _)) = listener.accept().await {
                let h = Arc::clone(&handler);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let resp = h(req);
                    let _ = stream.write_all(&resp).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
    });
    port
}

fn localhost_dev_config() -> ApiAccessConfig {
    ApiAccessConfig {
        dev_allow_http_localhost: true,
        test_allow_loopback: true,
        ..ApiAccessConfig::default()
    }
}

fn localhost_req(port: u16, method: &str, path: &str) -> HttpRequest {
    HttpRequest {
        method: method.to_string(),
        host: "localhost".to_string(),
        port: Some(port),
        use_http_dev: true,
        path_and_query: path.to_string(),
        headers: Vec::new(),
        body: Vec::new(),
        auth: None,
        timeout_ms: None,
    }
}

#[test]
fn n01_allowed_host_returns_response() {
    let port = spawn_http_server(|_| b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello".to_vec());
    let resolver = MockResolver::single(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port));
    let svc = ApiAccessService::new(
        resolver,
        KeyStoreService::default(),
        AuditLog::new(),
        localhost_dev_config(),
    )
    .unwrap();
    let cap = api_cap(vec!["localhost"], vec![port], vec!["GET"], vec![]);
    let resp = svc
        .execute_request(
            "p1",
            &cap,
            &localhost_req(port, "GET", "/ping"),
            RunMode::Paper,
        )
        .unwrap();
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, b"hello");
}

#[test]
fn n02_disallowed_host_gives_pl0701_with_zero_dns_lookups() {
    let resolver = MockResolver::single(SocketAddr::new(
        IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
        443,
    ));
    let svc = ApiAccessService::new(
        resolver.clone(),
        KeyStoreService::default(),
        AuditLog::new(),
        ApiAccessConfig::default(),
    )
    .unwrap();
    let cap = api_cap(vec!["allowed.example.com"], vec![443], vec!["GET"], vec![]);
    let req = HttpRequest {
        method: "GET".to_string(),
        host: "evil.example.com".to_string(),
        port: Some(443),
        use_http_dev: false,
        path_and_query: "/".to_string(),
        headers: Vec::new(),
        body: Vec::new(),
        auth: None,
        timeout_ms: None,
    };
    let err = svc
        .execute_request("p1", &cap, &req, RunMode::Live)
        .unwrap_err();
    assert_eq!(err.code, "PL0701");
    assert_eq!(resolver.call_count(), 0);
}

#[test]
fn n03_case_insensitive_ascii_matches_while_cyrillic_homograph_does_not() {
    let ascii = normalize_and_validate_host("Example.COM").unwrap();
    assert_eq!(ascii, "example.com");

    // Cyrillic small letter 'е' (U+0435) look-alike
    let homograph = normalize_and_validate_host("\u{0435}xample.com").unwrap();
    assert_ne!(homograph, "example.com");
    assert!(homograph.starts_with("xn--"));
}

#[test]
fn n04_malformed_hosts_give_pl0711() {
    for bad in [
        "example.com@evil.com",
        "evil.com#.example.com",
        "example.com:80",
        "a b",
        "evil\\example.com",
        "127.0.0.1",
        "*.example.com",
    ] {
        let err = normalize_and_validate_host(bad).unwrap_err();
        assert_eq!(err.code, "PL0711", "expected PL0711 for {bad}");
    }
}

#[test]
fn n05_ssrf_blocked_ip_ranges_all_rejected() {
    let blocked = [
        "127.0.0.1",
        "10.1.1.1",
        "172.16.0.1",
        "192.168.1.1",
        "169.254.169.254",
        "100.64.0.1",
        "::1",
        "fe80::1",
        "fc00::1",
        "::ffff:127.0.0.1",
        "::ffff:10.0.0.1",
        "64:ff9b::7f00:1",
    ];
    for s in blocked {
        let ip: IpAddr = s.parse().unwrap();
        assert!(is_blocked_ip(ip), "expected {s} to be SSRF-blocked");
    }
    assert!(!is_blocked_ip("93.184.216.34".parse().unwrap()));
}

#[test]
fn n06_mixed_public_and_private_dns_response_rejected_whole_with_pl0702() {
    let resolver = MockResolver::sequence(vec![vec![
        SocketAddr::new("93.184.216.34".parse().unwrap(), 443),
        SocketAddr::new("10.0.0.1".parse().unwrap(), 443),
    ]]);
    let svc = ApiAccessService::new(
        resolver,
        KeyStoreService::default(),
        AuditLog::new(),
        ApiAccessConfig::default(),
    )
    .unwrap();
    let cap = api_cap(vec!["api.example.com"], vec![443], vec!["GET"], vec![]);
    let req = HttpRequest {
        method: "GET".to_string(),
        host: "api.example.com".to_string(),
        port: Some(443),
        use_http_dev: false,
        path_and_query: "/data".to_string(),
        headers: Vec::new(),
        body: Vec::new(),
        auth: None,
        timeout_ms: None,
    };
    let err = svc
        .execute_request("p1", &cap, &req, RunMode::Live)
        .unwrap_err();
    assert_eq!(err.code, "PL0702");
}

#[test]
fn n07_dns_rebinding_resolves_once_and_pins_checked_address() {
    let port = spawn_http_server(|_| b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec());
    let resolver = MockResolver::sequence(vec![
        vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)],
        vec![SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
            port,
        )],
    ]);
    let svc = ApiAccessService::new(
        resolver.clone(),
        KeyStoreService::default(),
        AuditLog::new(),
        localhost_dev_config(),
    )
    .unwrap();
    let cap = api_cap(vec!["localhost"], vec![port], vec!["GET"], vec![]);
    let resp = svc
        .execute_request("p1", &cap, &localhost_req(port, "GET", "/"), RunMode::Live)
        .unwrap();
    assert_eq!(resp.status, 200);
    assert_eq!(resolver.call_count(), 1);
}

#[test]
fn n08_redirects_off_list_and_excess_hops_blocked_with_pl0709() {
    // 1. Redirect to host off allowlist -> PL0709
    let port1 = spawn_http_server(|_| {
        b"HTTP/1.1 302 Found\r\nLocation: https://evil.example.com/x\r\nContent-Length: 0\r\n\r\n"
            .to_vec()
    });
    let resolver1 = MockResolver::single(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port1));
    let svc1 = ApiAccessService::new(
        resolver1,
        KeyStoreService::default(),
        AuditLog::new(),
        localhost_dev_config(),
    )
    .unwrap();
    let cap1 = api_cap(vec!["localhost"], vec![port1], vec!["GET"], vec![]);
    let err1 = svc1
        .execute_request(
            "p1",
            &cap1,
            &localhost_req(port1, "GET", "/r"),
            RunMode::Live,
        )
        .unwrap_err();
    assert_eq!(err1.code, "PL0709");

    // 2. Four redirects -> PL0709
    let port2 = spawn_http_server(|_| {
        b"HTTP/1.1 302 Found\r\nLocation: /next\r\nContent-Length: 0\r\n\r\n".to_vec()
    });
    let resolver2 = MockResolver::single(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port2));
    let svc2 = ApiAccessService::new(
        resolver2,
        KeyStoreService::default(),
        AuditLog::new(),
        localhost_dev_config(),
    )
    .unwrap();
    let cap2 = api_cap(vec!["localhost"], vec![port2], vec!["GET"], vec![]);
    let err2 = svc2
        .execute_request(
            "p1",
            &cap2,
            &localhost_req(port2, "GET", "/loop"),
            RunMode::Live,
        )
        .unwrap_err();
    assert_eq!(err2.code, "PL0709");
}

#[test]
fn n09_method_enforcement_pl0704() {
    let port = spawn_http_server(|_| b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".to_vec());
    let resolver = MockResolver::single(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port));
    let svc = ApiAccessService::new(
        resolver,
        KeyStoreService::default(),
        AuditLog::new(),
        localhost_dev_config(),
    )
    .unwrap();

    let cap_no_del = api_cap(vec!["localhost"], vec![port], vec!["GET"], vec![]);
    let err_del = svc
        .execute_request(
            "p1",
            &cap_no_del,
            &localhost_req(port, "DELETE", "/"),
            RunMode::Live,
        )
        .unwrap_err();
    assert_eq!(err_del.code, "PL0704");

    let cap_with_del = api_cap(vec!["localhost"], vec![port], vec!["GET", "DELETE"], vec![]);
    assert_eq!(
        svc.execute_request(
            "p1",
            &cap_with_del,
            &localhost_req(port, "DELETE", "/"),
            RunMode::Live
        )
        .unwrap()
        .status,
        200
    );

    for forbidden in ["CONNECT", "TRACE"] {
        let cap_all = api_cap(
            vec!["localhost"],
            vec![port],
            vec!["GET", "CONNECT", "TRACE"],
            vec![],
        );
        let err = svc
            .execute_request(
                "p1",
                &cap_all,
                &localhost_req(port, forbidden, "/"),
                RunMode::Live,
            )
            .unwrap_err();
        assert_eq!(err.code, "PL0704");
    }
}

#[test]
fn n10_unlisted_port_gives_pl0705() {
    let svc = ApiAccessService::new(
        MockResolver::single("93.184.216.34:8443".parse().unwrap()),
        KeyStoreService::default(),
        AuditLog::new(),
        ApiAccessConfig::default(),
    )
    .unwrap();
    let cap = api_cap(vec!["api.example.com"], vec![443], vec!["GET"], vec![]);
    let req = HttpRequest {
        method: "GET".to_string(),
        host: "api.example.com".to_string(),
        port: Some(8443),
        use_http_dev: false,
        path_and_query: "/".to_string(),
        headers: Vec::new(),
        body: Vec::new(),
        auth: None,
        timeout_ms: None,
    };
    let err = svc
        .execute_request("p1", &cap, &req, RunMode::Live)
        .unwrap_err();
    assert_eq!(err.code, "PL0705");
}

#[test]
fn n11_forbidden_and_crlf_headers_rejected_with_pl0706_or_pl0711() {
    let svc = ApiAccessService::new(
        MockResolver::single("93.184.216.34:443".parse().unwrap()),
        KeyStoreService::default(),
        AuditLog::new(),
        ApiAccessConfig::default(),
    )
    .unwrap();
    let cap = api_cap(
        vec!["api.example.com"],
        vec![443],
        vec!["GET"],
        vec!["Authorization", "Cookie", "X-Allowed"],
    );

    for (hname, hval, expected) in [
        ("Authorization", "Bearer abc", "PL0706"),
        ("Cookie", "a=1", "PL0706"),
        ("Host", "other.com", "PL0706"),
        ("Content-Length", "5", "PL0706"),
        ("X-Undeclared", "1", "PL0706"),
        ("X-Allowed", "bad\r\nInjected: 1", "PL0711"),
    ] {
        let req = HttpRequest {
            method: "GET".to_string(),
            host: "api.example.com".to_string(),
            port: Some(443),
            use_http_dev: false,
            path_and_query: "/".to_string(),
            headers: vec![(hname.to_string(), hval.to_string())],
            body: Vec::new(),
            auth: None,
            timeout_ms: None,
        };
        let err = svc
            .execute_request("p1", &cap, &req, RunMode::Live)
            .unwrap_err();
        assert_eq!(err.code, expected, "header {hname}");
    }
}

#[test]
fn n12_set_cookie_dropped_and_second_request_carries_no_cookie() {
    let seen_cookie = Arc::new(Mutex::new(false));
    let seen_flag = Arc::clone(&seen_cookie);
    let port = spawn_http_server(move |raw| {
        if raw.to_ascii_lowercase().contains("cookie:") {
            *seen_flag.lock().unwrap() = true;
        }
        b"HTTP/1.1 200 OK\r\nSet-Cookie: sid=secret\r\nContent-Length: 2\r\n\r\nok".to_vec()
    });
    let resolver = MockResolver::single(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port));
    let svc = ApiAccessService::new(
        resolver,
        KeyStoreService::default(),
        AuditLog::new(),
        localhost_dev_config(),
    )
    .unwrap();
    let cap = api_cap(vec!["localhost"], vec![port], vec!["GET"], vec![]);

    let r1 = svc
        .execute_request("p1", &cap, &localhost_req(port, "GET", "/1"), RunMode::Live)
        .unwrap();
    assert!(!r1
        .headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("set-cookie")));
    let _ = svc
        .execute_request("p1", &cap, &localhost_req(port, "GET", "/2"), RunMode::Live)
        .unwrap();
    assert!(!*seen_cookie.lock().unwrap());
}

#[test]
fn n13_concurrency_cap_4_gives_pl0710_and_burst_11_gives_neg3() {
    let svc = ApiAccessService::new(
        MockResolver::single("93.184.216.34:443".parse().unwrap()),
        KeyStoreService::default(),
        AuditLog::new(),
        ApiAccessConfig::default(),
    )
    .unwrap();
    let cap = api_cap(vec!["api.example.com"], vec![443], vec!["GET"], vec![]);

    let mut handles = Vec::new();
    for _ in 0..4 {
        handles.push(svc.allocate_handle("p1", &cap, RunMode::Live).unwrap());
    }
    let err_5th = svc.allocate_handle("p1", &cap, RunMode::Live).unwrap_err();
    assert_eq!(err_5th.code, "PL0710");

    for h in handles {
        svc.release_handle("p1", h);
    }

    // 10 burst requests succeed, 11th hits token bucket (-3).
    for _ in 0..6 {
        let h = svc.allocate_handle("p2", &cap, RunMode::Live).unwrap();
        svc.release_handle("p2", h);
    }
    for _ in 0..4 {
        let h = svc.allocate_handle("p2", &cap, RunMode::Live).unwrap();
        svc.release_handle("p2", h);
    }
    let err_11th = svc.allocate_handle("p2", &cap, RunMode::Live).unwrap_err();
    assert_eq!(err_11th.abi_err, ABI_ERR_RATE_LIMITED);
}

#[test]
fn n14_hanging_server_times_out_with_pl0708() {
    let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = std_listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        while let Ok((_sock, _)) = std_listener.accept() {
            std::thread::sleep(Duration::from_secs(2));
        }
    });

    let mut cfg = localhost_dev_config();
    cfg.total_timeout = Duration::from_millis(120);
    let resolver = MockResolver::single(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port));
    let svc =
        ApiAccessService::new(resolver, KeyStoreService::default(), AuditLog::new(), cfg).unwrap();
    let cap = api_cap(vec!["localhost"], vec![port], vec!["GET"], vec![]);
    let err = svc
        .execute_request(
            "p1",
            &cap,
            &localhost_req(port, "GET", "/hang"),
            RunMode::Live,
        )
        .unwrap_err();
    assert_eq!(err.code, "PL0708");
}

#[test]
fn n15_n16_oversized_response_gzip_bomb_and_2mib_request_give_pl0707() {
    // 1. Oversized response (> cap) -> PL0707
    let port1 = spawn_http_server(|_| {
        let body = vec![b'A'; 4096];
        let mut out =
            format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
        out.extend_from_slice(&body);
        out
    });
    let mut cfg1 = localhost_dev_config();
    cfg1.max_response_bytes = 1024;
    let svc1 = ApiAccessService::new(
        MockResolver::single(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port1)),
        KeyStoreService::default(),
        AuditLog::new(),
        cfg1,
    )
    .unwrap();
    let cap1 = api_cap(vec!["localhost"], vec![port1], vec!["GET"], vec![]);
    assert_eq!(
        svc1.execute_request(
            "p1",
            &cap1,
            &localhost_req(port1, "GET", "/big"),
            RunMode::Live
        )
        .unwrap_err()
        .code,
        "PL0707"
    );

    // 2. Gzip bomb -> PL0707
    let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
    enc.write_all(&vec![0u8; 64 * 1024]).unwrap();
    let gz = enc.finish().unwrap();
    let gz_len = gz.len();
    let port2 = spawn_http_server(move |_| {
        let mut out = format!(
            "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: {gz_len}\r\n\r\n"
        )
        .into_bytes();
        out.extend_from_slice(&gz);
        out
    });
    let mut cfg2 = localhost_dev_config();
    cfg2.max_decompressed_bytes = 1024;
    let svc2 = ApiAccessService::new(
        MockResolver::single(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port2)),
        KeyStoreService::default(),
        AuditLog::new(),
        cfg2,
    )
    .unwrap();
    let cap2 = api_cap(vec!["localhost"], vec![port2], vec!["GET"], vec![]);
    assert_eq!(
        svc2.execute_request(
            "p1",
            &cap2,
            &localhost_req(port2, "GET", "/gz"),
            RunMode::Live
        )
        .unwrap_err()
        .code,
        "PL0707"
    );

    // 3. 2 MiB request body -> PL0707
    let mut big_req = localhost_req(port1, "POST", "/up");
    big_req.body = vec![b'x'; 2 * 1024 * 1024];
    assert_eq!(
        svc1.execute_request("p1", &cap1, &big_req, RunMode::Live)
            .unwrap_err()
            .code,
        "PL0707"
    );
}

#[test]
fn n17_n18_n21_auth_key_injected_no_broker_headers_and_audit_strips_query() {
    let captured_req = Arc::new(Mutex::new(String::new()));
    let cap_clone = Arc::clone(&captured_req);
    let port = spawn_http_server(move |raw| {
        *cap_clone.lock().unwrap() = raw;
        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec()
    });

    let ks = KeyStoreService::default();
    ks.key_put("p1", 4, "api_key", b"SUPER_SECRET_TOKEN", RunMode::Live)
        .unwrap();
    let audit = AuditLog::new();
    let svc = ApiAccessService::new(
        MockResolver::single(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)),
        ks,
        audit.clone(),
        localhost_dev_config(),
    )
    .unwrap();
    let cap = api_cap(vec!["localhost"], vec![port], vec!["GET"], vec![]);
    let mut req = localhost_req(port, "GET", "/v1/quote?token=leakme");
    req.auth = Some(HttpAuthRef {
        header_name: "Authorization".to_string(),
        key_name: "api_key".to_string(),
        prefix: Some("Bearer ".to_string()),
    });

    let resp = svc
        .execute_request("p1", &cap, &req, RunMode::Paper)
        .unwrap();
    assert_eq!(resp.status, 200);

    let raw_http = captured_req.lock().unwrap().clone();
    assert!(
        raw_http.contains("authorization: Bearer SUPER_SECRET_TOKEN")
            || raw_http.contains("Authorization: Bearer SUPER_SECRET_TOKEN")
    );
    assert!(!raw_http.to_ascii_lowercase().contains("access-token")); // no broker headers

    let entries = audit.entries();
    assert_eq!(entries.len(), 1);
    assert!(entries[0]
        .detail
        .contains("GET localhost path=/v1/quote status=200"));
    assert!(!entries[0].detail.contains("leakme"));
    assert!(!entries[0].detail.contains("SUPER_SECRET_TOKEN"));
}

#[test]
fn n19_bad_tls_handshake_gives_pl0712() {
    // Plain TCP server returning invalid TLS record bytes on an HTTPS request triggers PL0712.
    let port = spawn_http_server(|_| b"NOT_TLS_DATA\r\n".to_vec());
    let cfg = ApiAccessConfig {
        test_allow_loopback: true,
        ..ApiAccessConfig::default()
    };
    let svc = ApiAccessService::new(
        MockResolver::single(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)),
        KeyStoreService::default(),
        AuditLog::new(),
        cfg,
    )
    .unwrap();
    let cap = api_cap(vec!["localhost"], vec![port], vec!["GET"], vec![]);
    let req = HttpRequest {
        method: "GET".to_string(),
        host: "localhost".to_string(),
        port: Some(port),
        use_http_dev: false,
        path_and_query: "/".to_string(),
        headers: Vec::new(),
        body: Vec::new(),
        auth: None,
        timeout_ms: None,
    };
    let err = svc
        .execute_request("p1", &cap, &req, RunMode::Live)
        .unwrap_err();
    assert_eq!(err.code, "PL0712");
}

#[test]
fn n20_backtest_returns_neg7_and_paper_mode_works() {
    let port = spawn_http_server(|_| b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec());
    let svc = ApiAccessService::new(
        MockResolver::single(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)),
        KeyStoreService::default(),
        AuditLog::new(),
        localhost_dev_config(),
    )
    .unwrap();
    let cap = api_cap(vec!["localhost"], vec![port], vec!["GET"], vec![]);
    let err = svc
        .execute_request(
            "p1",
            &cap,
            &localhost_req(port, "GET", "/"),
            RunMode::Backtest,
        )
        .unwrap_err();
    assert_eq!(err.abi_err, ABI_ERR_UNSUPPORTED_MODE);

    assert_eq!(
        svc.execute_request("p1", &cap, &localhost_req(port, "GET", "/"), RunMode::Paper)
            .unwrap()
            .status,
        200
    );
}

#[test]
fn k01_to_k10_key_store_lifecycle_isolation_hmac_canary_and_uninstall() {
    // K01: key_put, key_exists, key_list (names only)
    let ks = KeyStoreService::new(Arc::new(MemoryKeyBackend::new()));
    ks.key_put("p1", 2, "my_key", b"CANARY_SECRET_999", RunMode::Live)
        .unwrap();
    assert!(ks.key_exists("p1", "my_key", RunMode::Live).unwrap());
    assert_eq!(ks.key_list("p1", RunMode::Live).unwrap(), vec!["my_key"]);

    // K02: WASM module importing `key_get` fails with PL0203
    let bad_wasm = wat::parse_str(
        r#"
        (module
          (import "algomln" "key_get" (func $kg (param i32 i32 i32 i32) (result i32)))
          (func (export "_algomln_abi_version") (result i32) (i32.const 1))
          (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 0))
          (func (export "_algomln_free") (param i32 i32))
        )
        "#,
    )
    .unwrap();
    let scan_errs =
        scan_and_validate_module(&bad_wasm, &[algomln_plugin::Capability::KeyStore]).unwrap_err();
    assert!(scan_errs.iter().any(|d| d.code == "PL0203"));

    // K03: invalid key names (PL0803), slot limit (PL0802), 5 KiB secret (PL0804)
    for bad_name in ["A B", "../x", "", &"a".repeat(65)] {
        assert_eq!(
            ks.key_put("p1", 2, bad_name, b"v", RunMode::Live)
                .unwrap_err()
                .code,
            "PL0803"
        );
    }
    ks.key_put("p1", 2, "k2", b"v2", RunMode::Live).unwrap();
    assert_eq!(
        ks.key_put("p1", 2, "k3", b"v3", RunMode::Live)
            .unwrap_err()
            .code,
        "PL0802"
    );
    assert_eq!(
        ks.key_put("p1", 5, "big", &vec![b'x'; 5120], RunMode::Live)
            .unwrap_err()
            .code,
        "PL0804"
    );

    // K04: Cross-plugin isolation
    assert!(!ks.key_exists("p2", "my_key", RunMode::Live).unwrap());
    assert!(ks.key_list("p2", RunMode::Live).unwrap().is_empty());
    assert_eq!(
        ks.key_hmac("p2", "my_key", "sha256", b"msg", RunMode::Live)
            .unwrap_err()
            .code,
        "PL0801"
    );

    // K05: RFC 4231 Test Case 2: key = "Jefe", data = "what do ya want for nothing?"
    let rfc_mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
    assert_eq!(
        rfc_mac,
        [
            0x5b, 0xdc, 0xc1, 0x46, 0xbf, 0x60, 0x75, 0x4e, 0x6a, 0x04, 0x24, 0x26, 0x08, 0x95,
            0x75, 0xc7, 0x5a, 0x00, 0x3f, 0x08, 0x9d, 0x27, 0x39, 0x83, 0x9d, 0xec, 0x58, 0xb9,
            0x64, 0xec, 0x38, 0x43,
        ]
    );
    assert_eq!(
        ks.key_hmac("p1", "missing", "sha256", b"hi", RunMode::Live)
            .unwrap_err()
            .code,
        "PL0801"
    );

    // K06 & K07: Canary never in list/IPC; IPC allowlist contains no key_get
    let list_json = serde_json::to_string(&ks.key_list("p1", RunMode::Live).unwrap()).unwrap();
    assert!(!list_json.contains("CANARY_SECRET_999"));
    assert!(!ALLOWED_KEY_IPC_COMMANDS.contains(&"key_get"));

    // K08: Failing backend gives PL0805 without panicking
    let failing_ks = KeyStoreService::new(Arc::new(FailingKeyBackend));
    assert_eq!(
        failing_ks
            .key_put("p1", 2, "k1", b"val", RunMode::Live)
            .unwrap_err()
            .code,
        "PL0805"
    );

    // K09: Backtest mode returns -7
    assert_eq!(
        ks.key_put("p1", 2, "k1", b"val", RunMode::Backtest)
            .unwrap_err()
            .abi_err,
        ABI_ERR_UNSUPPORTED_MODE
    );
    assert_eq!(
        ks.key_list("p1", RunMode::Backtest).unwrap_err().abi_err,
        ABI_ERR_UNSUPPORTED_MODE
    );

    // K10: Uninstall cleanup removes plugin's keychain entries when confirmed
    let host = PluginHost::with_services(
        HostRuntimeConfig::default(),
        HostClock::new(RunMode::Live),
        algomln_plugin::TradesService::new(),
        AuditLog::new(),
        None,
    )
    .unwrap();
    let wasm = wat::parse_str(
        r#"
        (module
          (memory (export "memory") 1)
          (func (export "_algomln_abi_version") (result i32) (i32.const 1))
          (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 0))
          (func (export "_algomln_free") (param i32 i32))
        )
        "#,
    )
    .unwrap();
    let manifest = Manifest {
        schema: 1,
        plugin: PluginMeta {
            id: "keyplug".to_string(),
            name: "KeyPlug".to_string(),
            version: "1.0.0".to_string(),
            description: None,
            entrypoint: "plugin.wasm".to_string(),
            sha256: None,
            min_host: None,
        },
        capabilities: Capabilities {
            key_store: Some(KeyStoreCap { slots: 2 }),
            ..Capabilities::default()
        },
        config: Vec::new(),
        limits: Limits::default(),
        backtest: None,
        dsl: Default::default(),
        visual: Default::default(),
    };
    host.load_plugin(&manifest, &wasm).unwrap();
    host.key_store()
        .key_put("keyplug", 2, "secret1", b"val", RunMode::Live)
        .unwrap();
    assert!(host
        .key_store()
        .key_exists("keyplug", "secret1", RunMode::Live)
        .unwrap());
    host.uninstall_plugin("keyplug", true).unwrap();
    assert!(!host
        .key_store()
        .key_exists("keyplug", "secret1", RunMode::Live)
        .unwrap());
    let _ = ABI_ERR_PERMISSION_DENIED;
}
