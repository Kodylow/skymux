mod abi;
mod config;
mod fix;
mod job;
mod marshal;
mod pack;
mod record;
mod runtime;

pub use abi::{
    skymux_attach_tun, skymux_diagnostics_json, skymux_fix, skymux_fix_step, skymux_fix_stop,
    skymux_fix_traffic, skymux_free_string, skymux_is_page_saved, skymux_last_error,
    skymux_load_next_pages, skymux_network_event, skymux_pack, skymux_pack_change,
    skymux_pack_json, skymux_pack_stop, skymux_page_times, skymux_prepare, skymux_prepare_stop,
    skymux_record_step, skymux_record_stop, skymux_record_wifi, skymux_remove_saved_page,
    skymux_save_page, skymux_saved_page_json, skymux_saved_pages_json, skymux_set_direct_sites,
    skymux_set_metered, skymux_share_learning, skymux_start, skymux_status_json, skymux_stop,
    skymux_use_dns_servers, skymux_use_fast_names,
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::marshal::ffi_guard;
    use std::ffi::{CStr, CString};
    use std::sync::{Mutex, OnceLock};

    static TEST_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

    fn lock_ffi_tests() -> std::sync::MutexGuard<'static, ()> {
        TEST_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn take_last_error() -> Option<String> {
        let ptr = skymux_last_error();
        if ptr.is_null() {
            return None;
        }
        let s = unsafe { CStr::from_ptr(ptr) }
            .to_string_lossy()
            .into_owned();
        unsafe { skymux_free_string(ptr) };
        Some(s)
    }

    #[test]
    fn ffi_guard_catches_panics_and_records_last_error() {
        let _guard = lock_ffi_tests();
        let rc = ffi_guard("test_panic_fn", -99, || -> i32 {
            panic!("simulated internal panic");
        });
        assert_eq!(rc, -99);
        let err = take_last_error().expect("expected last error after panic");
        assert!(
            err.contains("internal panic in test_panic_fn"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn skymux_start_rejects_non_loopback_listeners() {
        let _guard = lock_ffi_tests();
        let cases = [
            serde_json::json!({
                "relay": "wss://relay.example.com/ws",
                "socks_listen": "0.0.0.0:1080",
                "http_listen": "127.0.0.1:8080"
            }),
            serde_json::json!({
                "relay": "wss://relay.example.com/ws",
                "socks_listen": "127.0.0.1:1080",
                "http_listen": "0.0.0.0:8080"
            }),
            serde_json::json!({
                "relay": "wss://relay.example.com/ws",
                "socks_listen": "127.0.0.1:1080",
                "http_listen": "127.0.0.1:8080",
                "control_listen": "0.0.0.0:19840"
            }),
        ];

        for cfg in cases {
            let cstr = CString::new(cfg.to_string()).unwrap();
            let rc = unsafe { skymux_start(cstr.as_ptr()) };
            assert_ne!(rc, 0, "expected non-zero rc for config {cfg}");
            let err = take_last_error().unwrap_or_default();
            assert!(
                err.contains("loopback"),
                "expected loopback error for {cfg}, got: {err}"
            );
        }
    }

    #[test]
    fn skymux_start_validates_spki_pin_and_requires_wss() {
        let _guard = lock_ffi_tests();
        let bad_pin_cfg = serde_json::json!({
            "relay": "wss://relay.example.com/ws",
            "relay_spki_pin_sha256": "sha256/not-valid"
        });
        let cstr = CString::new(bad_pin_cfg.to_string()).unwrap();
        let rc = unsafe { skymux_start(cstr.as_ptr()) };
        assert_ne!(rc, 0);

        let ws_pin_cfg = serde_json::json!({
            "relay": "ws://relay.example.com/ws",
            "relay_spki_pin_sha256": "sha256/QUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUE="
        });
        let cstr = CString::new(ws_pin_cfg.to_string()).unwrap();
        let rc = unsafe { skymux_start(cstr.as_ptr()) };
        assert_ne!(rc, 0);
        let err = take_last_error().unwrap_or_default();
        assert!(
            err.contains("wss://"),
            "expected wss:// error for SPKI pin on ws://, got: {err}"
        );
    }

    #[test]
    fn null_inputs_and_page_times_when_stopped_are_safe() {
        let _guard = lock_ffi_tests();
        skymux_stop();
        for event in [-1, 0, 1, 2, 3] {
            skymux_network_event(event);
        }
        skymux_set_metered(0);
        skymux_use_fast_names(1);
        skymux_load_next_pages(1);
        skymux_share_learning(1);
        assert_eq!(unsafe { skymux_start(std::ptr::null()) }, -1);
        assert_eq!(unsafe { skymux_use_dns_servers(std::ptr::null()) }, -1);
        assert_eq!(
            unsafe { skymux_use_dns_servers(c"[\"fd00::1\"]".as_ptr()) },
            0
        );
        assert_eq!(unsafe { skymux_use_dns_servers(c"router".as_ptr()) }, -3);
        unsafe { skymux_free_string(std::ptr::null_mut()) };
        let times = skymux_page_times(3);
        assert!(times.is_null());
        let err = take_last_error().unwrap_or_default();
        assert!(
            err.contains("not running"),
            "expected not-running error, got: {err}"
        );
    }

    #[test]
    fn direct_mode_starts_without_relay_and_reports_status_and_diagnostics() {
        let _guard = lock_ffi_tests();
        let cfg = CString::new(
            r#"{
                "mode": "direct",
                "socks_listen": "127.0.0.1:0",
                "http_listen": "127.0.0.1:0"
            }"#,
        )
        .unwrap();
        let rc = unsafe { skymux_start(cfg.as_ptr()) };
        assert_eq!(rc, 0, "direct mode start failed: {:?}", take_last_error());
        for event in [0, 1, 2] {
            skymux_network_event(event);
        }
        skymux_set_metered(0);
        skymux_use_fast_names(1);
        skymux_load_next_pages(1);

        let ptr = skymux_status_json();
        assert!(!ptr.is_null(), "expected direct mode status JSON");
        let status_str = unsafe { CStr::from_ptr(ptr).to_string_lossy().into_owned() };
        unsafe { skymux_free_string(ptr) };
        let parsed: serde_json::Value = serde_json::from_str(&status_str).unwrap();
        assert_eq!(parsed.get("mode").and_then(|v| v.as_str()), Some("direct"));
        assert_eq!(
            parsed.get("healthy_carriers").and_then(|v| v.as_u64()),
            Some(1)
        );

        let diag_ptr = skymux_diagnostics_json();
        assert!(!diag_ptr.is_null(), "expected direct mode diagnostics JSON");
        let diag_str = unsafe { CStr::from_ptr(diag_ptr).to_string_lossy().into_owned() };
        unsafe { skymux_free_string(diag_ptr) };
        let diag_parsed: serde_json::Value = serde_json::from_str(&diag_str).unwrap();
        assert!(
            diag_parsed.is_object(),
            "expected diagnostics JSON object, got: {diag_str}"
        );

        skymux_stop();
    }

    #[test]
    fn the_engine_closes_a_vpn_interface_on_stop_and_on_failure() {
        use std::os::fd::IntoRawFd;
        use std::os::unix::net::UnixStream;
        use tokio::io::AsyncReadExt;

        // Reads end of file only once every copy of the other end is closed.
        fn assert_closed(peer: UnixStream) {
            peer.set_nonblocking(true).unwrap();
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    let mut peer = tokio::net::UnixStream::from_std(peer).unwrap();
                    let mut byte = [0];
                    let read = tokio::time::timeout(
                        std::time::Duration::from_secs(5),
                        peer.read(&mut byte),
                    )
                    .await
                    .expect("still open")
                    .unwrap();
                    assert_eq!(read, 0);
                });
        }

        let _guard = lock_ffi_tests();
        skymux_stop();
        let options = CString::new(r#"{"mtu": 1500, "dns_servers": ["192.0.2.1"]}"#).unwrap();
        assert_ne!(unsafe { skymux_attach_tun(-1, options.as_ptr()) }, 0);

        let (tun, peer) = UnixStream::pair().unwrap();
        let rc = unsafe { skymux_attach_tun(tun.into_raw_fd(), options.as_ptr()) };
        assert_ne!(rc, 0, "attached to a stopped engine");
        assert_closed(peer);

        assert_eq!(unsafe { skymux_start(direct_config(0, 0).as_ptr()) }, 0);
        let (tun, peer) = UnixStream::pair().unwrap();
        let rc = unsafe { skymux_attach_tun(tun.into_raw_fd(), options.as_ptr()) };
        assert_eq!(rc, 0, "{:?}", take_last_error());
        skymux_stop();
        assert_closed(peer);
    }

    fn direct_config(socks: u16, http: u16) -> CString {
        CString::new(format!(
            r#"{{"mode":"direct","socks_listen":"127.0.0.1:{socks}","http_listen":"127.0.0.1:{http}"}}"#
        ))
        .unwrap()
    }

    fn accepts_connections(port: u16) -> bool {
        (0..100).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(10));
            std::net::TcpStream::connect(("127.0.0.1", port)).is_ok()
        })
    }

    #[test]
    fn restarting_a_running_engine_keeps_the_proxy_ports_open() {
        let _guard = lock_ffi_tests();
        let ports: Vec<u16> = {
            let held = [0, 0].map(|p| std::net::TcpListener::bind(("127.0.0.1", p)).unwrap());
            held.iter()
                .map(|l| l.local_addr().unwrap().port())
                .collect()
        };
        let cfg = direct_config(ports[0], ports[1]);
        for _ in 0..3 {
            assert_eq!(unsafe { skymux_start(cfg.as_ptr()) }, 0);
            // Long enough for listeners that lost a bind race to have exited.
            std::thread::sleep(std::time::Duration::from_millis(50));
            assert!(ports.iter().all(|p| accepts_connections(*p)));
        }
        skymux_stop();
    }

    #[test]
    fn a_prepared_engine_carries_on_when_started_and_ends_when_it_is_not() {
        let _guard = lock_ffi_tests();
        skymux_stop();
        let cfg = |http: u16| {
            // Nothing listens at the relay, which must not matter here.
            let cfg = serde_json::json!({
                "relay": "ws://127.0.0.1:9", "allow_insecure_ws": true,
                "socks_listen": "127.0.0.1:0", "http_listen": format!("127.0.0.1:{http}")
            });
            CString::new(cfg.to_string()).unwrap()
        };
        let is_running = || {
            let json = skymux_status_json();
            unsafe { skymux_free_string(json) };
            !json.is_null()
        };
        let port = {
            let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            held.local_addr().unwrap().port()
        };
        assert_eq!(unsafe { skymux_prepare(std::ptr::null()) }, -1);

        assert_eq!(unsafe { skymux_prepare(cfg(port).as_ptr()) }, 0);
        assert!(is_running());
        skymux_prepare_stop();
        assert!(!is_running());

        assert_eq!(unsafe { skymux_prepare(cfg(port).as_ptr()) }, 0);
        assert!(accepts_connections(port));
        // A connection to the proxy survives only if the engine is the same one.
        let mut app = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        app.set_read_timeout(Some(std::time::Duration::from_millis(500)))
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(unsafe { skymux_start(cfg(port).as_ptr()) }, 0);
        let kept = std::io::Read::read(&mut app, &mut [0]);
        assert!(kept.is_err(), "the engine was replaced: {kept:?}");
        skymux_prepare_stop();
        assert!(is_running(), "stopped after it was turned on");

        assert_eq!(unsafe { skymux_prepare(cfg(0).as_ptr()) }, 0);
        assert!(accepts_connections(port), "replaced a running engine");
        skymux_stop();
        assert_eq!(unsafe { skymux_prepare(cfg(0).as_ptr()) }, 0);
        assert_eq!(unsafe { skymux_start(cfg(port).as_ptr()) }, 0);
        assert!(
            accepts_connections(port),
            "kept an engine with another config"
        );
        skymux_stop();
    }

    #[test]
    fn start_fails_when_a_proxy_port_is_taken() {
        let _guard = lock_ffi_tests();
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = taken.local_addr().unwrap().port();
        let cfg = direct_config(0, port);
        assert_ne!(unsafe { skymux_start(cfg.as_ptr()) }, 0);
        let err = take_last_error().unwrap_or_default();
        assert!(err.contains("cannot listen on"), "unexpected error: {err}");
        assert!(skymux_status_json().is_null());
    }

    #[test]
    fn saved_pages_are_listed_in_ascii_and_removed_without_an_engine() {
        let _guard = lock_ffi_tests();
        let dir = std::env::temp_dir().join(format!("skymux-ffi-saved-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let info = "{\"url\":\"https://a.b/\",\"title\":\"Kafé ✈️ 🛫\",\"saved_at\":5}\n";
        std::fs::write(dir.join("x.page"), info).unwrap();
        let c_dir = CString::new(dir.to_str().unwrap()).unwrap();
        let url = CString::new("https://a.b/").unwrap();
        let empty = CString::new("").unwrap();

        let list = unsafe { skymux_saved_pages_json(c_dir.as_ptr()) };
        let json = unsafe { CStr::from_ptr(list) }
            .to_str()
            .unwrap()
            .to_string();
        unsafe { skymux_free_string(list) };
        assert!(json.is_ascii(), "{json}");
        let pages: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(pages[0]["title"], "Kafé ✈️ 🛫");
        assert_eq!(pages[0]["bytes"], info.len());

        unsafe {
            assert_eq!(skymux_is_page_saved(c_dir.as_ptr(), url.as_ptr()), 0);
            assert_eq!(skymux_remove_saved_page(c_dir.as_ptr(), url.as_ptr()), 0);
            assert!(skymux_is_page_saved(std::ptr::null(), url.as_ptr()) < 0);
            assert!(skymux_saved_page_json(c_dir.as_ptr(), url.as_ptr()).is_null());
            let saved = skymux_save_page(url.as_ptr(), empty.as_ptr(), empty.as_ptr());
            assert_eq!(saved, 1, "nothing is running");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn packing_choices_need_no_engine_and_nothing_loads_without_them() {
        let _guard = lock_ffi_tests();
        let dir = std::env::temp_dir().join(format!("skymux-ffi-pack-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let c = |s: &str| CString::new(s).unwrap();
        let c_dir = c(dir.to_str().unwrap());
        let take = |json: *mut std::os::raw::c_char| -> serde_json::Value {
            assert!(!json.is_null(), "{:?}", take_last_error());
            let value = serde_json::from_slice(unsafe { CStr::from_ptr(json) }.to_bytes()).unwrap();
            unsafe { skymux_free_string(json) };
            value
        };
        let change = |json: &str| unsafe { skymux_pack_change(c_dir.as_ptr(), c(json).as_ptr()) };
        let status = || take(unsafe { skymux_pack_json(c_dir.as_ptr()) });
        // Nothing listens there, so this would fail if it tried to connect.
        let config = serde_json::json!({
            "relay": "ws://127.0.0.1:9", "allow_insecure_ws": true, "saved_pages_dir": dir
        });
        let (config, empty) = (c(&config.to_string()), c(""));
        let pack = |is_metered| unsafe {
            skymux_pack(config.as_ptr(), empty.as_ptr(), empty.as_ptr(), is_metered)
        };

        assert_eq!(status()["is_on"], false);
        assert_eq!(take(pack(0))["loaded"], 0);
        assert_eq!(change(r#"{"choices": {"is_on": true, "links": true}}"#), 0);
        assert_eq!(change(r#"{"later": "https://a.b/c"}"#), 0);
        let now = status();
        assert_eq!(
            (&now["is_on"], &now["sites"]),
            (&true.into(), &false.into())
        );
        assert_eq!(now["later"][0]["url"], "https://a.b/c");
        assert_eq!(take(pack(1))["loaded"], 0, "used mobile data");

        for wrong in [
            "{",
            r#"{"later": "https://a.b/?token=1"}"#,
            r#"{"choices": {"all": true}}"#,
        ] {
            assert_ne!(change(wrong), 0, "{wrong}");
            assert!(take_last_error().unwrap().contains("packing list"));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
