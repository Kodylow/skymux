use super::*;
use std::cell::RefCell;
use std::collections::BTreeMap;

const PAC: &str = "http://127.0.0.1:19840/proxy.pac";

#[derive(Clone, Default, Debug, PartialEq)]
struct Service {
    slots: BTreeMap<&'static str, ProxyEndpointState>,
    auto_proxy: AutoProxyState,
    bypass: Vec<String>,
}

/// An in-memory Mac that answers `networksetup` in its real output format.
struct FakeMac {
    services: RefCell<BTreeMap<String, Service>>,
    device: &'static str,
    fail_on: RefCell<Option<&'static str>>,
}

impl FakeMac {
    fn new() -> Self {
        let names = ["Wi-Fi", "USB 10/100/1000 LAN"];
        Self {
            services: RefCell::new(names.map(|n| (n.to_string(), Service::default())).into()),
            device: "en0",
            fail_on: RefCell::new(None),
        }
    }

    fn edit(&self, service: &str, change: impl FnOnce(&mut Service)) {
        change(self.services.borrow_mut().get_mut(service).unwrap());
    }

    fn state(&self, service: &str) -> Service {
        self.services.borrow()[service].clone()
    }

    /// True when nothing on this service points at SkyMux.
    fn is_clean(&self, service: &str) -> bool {
        let s = self.state(service);
        let slots_clean = s
            .slots
            .values()
            .all(|p| !(p.enabled && p.server == "127.0.0.1"));
        slots_clean && !(s.auto_proxy.enabled && s.auto_proxy.url == PAC)
    }
}

fn slot_key(verb: &str) -> &'static str {
    match verb {
        v if v.contains("socks") => "socks",
        v if v.contains("secureweb") => "secure",
        _ => "web",
    }
}

impl MacNetwork for FakeMac {
    fn networksetup(&self, args: &[&str]) -> Result<String> {
        if *self.fail_on.borrow() == Some(args[0]) {
            return Err(anyhow!("injected failure in {}", args[0]));
        }
        if args[0] == "-listnetworkserviceorder" {
            return Ok(
                "An asterisk (*) denotes that a network service is disabled.\n\
                (1) USB 10/100/1000 LAN\n(Hardware Port: USB 10/100/1000 LAN, Device: en7)\n\n\
                (*) Thunderbolt Bridge\n(Hardware Port: Thunderbolt Bridge, Device: bridge0)\n\n\
                (2) Wi-Fi\n(Hardware Port: Wi-Fi, Device: en0)\n"
                    .to_string(),
            );
        }
        let mut services = self.services.borrow_mut();
        if args[0] == "-listallnetworkservices" {
            let names: Vec<_> = services.keys().cloned().collect();
            return Ok(format!("An asterisk (*) denotes…\n{}\n", names.join("\n")));
        }
        let service = services
            .get_mut(args[1])
            .ok_or_else(|| anyhow!("{} is not a recognized network service.", args[1]))?;
        let yes = |b: bool| if b { "Yes" } else { "No" };
        Ok(match args[0] {
            "-getautoproxyurl" => {
                let auto = &service.auto_proxy;
                let url = if auto.url.is_empty() {
                    "(null)"
                } else {
                    &auto.url
                };
                format!("URL: {url}\nEnabled: {}\n", yes(auto.enabled))
            }
            "-setautoproxyurl" => {
                service.auto_proxy = AutoProxyState {
                    enabled: true,
                    url: args[2].to_string(),
                };
                String::new()
            }
            "-setautoproxystate" => {
                service.auto_proxy.enabled = args[2] == "on";
                String::new()
            }
            "-getproxybypassdomains" if service.bypass.is_empty() => {
                "There aren't any bypass domains set on this service.\n".to_string()
            }
            "-getproxybypassdomains" => service.bypass.join("\n"),
            "-setproxybypassdomains" => {
                let domains = args[2..].iter().filter(|d| **d != "Empty");
                service.bypass = domains.map(|d| d.to_string()).collect();
                String::new()
            }
            verb if verb.starts_with("-get") => {
                let p = service.slots.entry(slot_key(verb)).or_default();
                format!(
                    "Enabled: {}\nServer: {}\nPort: {}\nAuthenticated Proxy Enabled: 0\n",
                    yes(p.enabled),
                    p.server,
                    p.port
                )
            }
            verb if verb.ends_with("state") => {
                service.slots.entry(slot_key(verb)).or_default().enabled = args[2] == "on";
                String::new()
            }
            verb => {
                let state = ProxyEndpointState {
                    enabled: true,
                    server: args[2].to_string(),
                    port: args[3].parse()?,
                };
                service.slots.insert(slot_key(verb), state);
                String::new()
            }
        })
    }

    fn default_route(&self) -> Result<String> {
        Ok(format!(
            "   route to: default\n  interface: {}\n",
            self.device
        ))
    }
}

fn corporate_proxy() -> ProxyEndpointState {
    ProxyEndpointState {
        enabled: true,
        server: "proxy.corp.internal".to_string(),
        port: 3128,
    }
}

fn with_manager<T>(name: &str, mac: &FakeMac, run: impl FnOnce(&ProxyManager) -> T) -> T {
    let dir = std::env::temp_dir().join(format!("skymux-proxy-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let out = run(&ProxyManager {
        net: mac,
        snapshot_path: dir.join("snapshot.json"),
    });
    let _ = fs::remove_dir_all(&dir);
    out
}

const PORTS: (u16, u16) = (DEFAULT_SOCKS_PORT, DEFAULT_HTTP_PORT);

#[test]
fn pac_round_trip_restores_a_company_pac_file() {
    let mac = FakeMac::new();
    mac.edit("Wi-Fi", |s| {
        s.auto_proxy = AutoProxyState {
            enabled: true,
            url: "http://wpad.corp.example/proxy.pac?site=1&v=2".to_string(),
        };
    });
    let before = mac.state("Wi-Fi");
    with_manager("pac", &mac, |m| {
        m.turn_on("Wi-Fi", PORTS, None, Some(PAC.into())).unwrap();
        assert_eq!(mac.state("Wi-Fi").auto_proxy.url, PAC);
        assert_eq!(m.turn_off(None).unwrap(), ["Wi-Fi"]);
        assert!(!m.snapshot_path.exists());
    });
    assert_eq!(mac.state("Wi-Fi").auto_proxy, before.auto_proxy);
}

#[test]
fn manual_round_trip_restores_proxies_that_were_on_and_off() {
    let mac = FakeMac::new();
    mac.edit("Wi-Fi", |s| {
        s.slots.insert("web", corporate_proxy());
        let saved_but_off = ProxyEndpointState {
            enabled: false,
            ..corporate_proxy()
        };
        s.slots.insert("secure", saved_but_off);
        s.bypass = vec!["*.corp_internal".to_string()];
    });
    let before = mac.state("Wi-Fi");
    with_manager("manual", &mac, |m| {
        m.turn_on("Wi-Fi", PORTS, None, None).unwrap();
        let during = mac.state("Wi-Fi");
        assert_eq!(during.slots["web"].port, 8080);
        assert!(during.bypass.contains(&"*.southwestwifi.com".to_string()));
        assert!(during.bypass.contains(&"*.corp_internal".to_string()));
        m.turn_off(None).unwrap();
    });
    let after = mac.state("Wi-Fi");
    assert_eq!(after.slots["web"], before.slots["web"]);
    assert_eq!(after.slots["secure"], before.slots["secure"]);
    assert!(!after.slots["socks"].enabled);
    assert_eq!(after.bypass, before.bypass);
}

#[test]
fn turning_on_after_a_crash_never_saves_skymux_as_the_original() {
    let mac = FakeMac::new();
    mac.edit("Wi-Fi", |s| {
        s.slots.insert("web", corporate_proxy());
    });
    with_manager("crash", &mac, |m| {
        m.turn_on("Wi-Fi", PORTS, None, None).unwrap();
        // Crash: no turn_off. The next session uses other ports and a PAC file.
        m.turn_on("Wi-Fi", (11080, 18080), None, Some(PAC.into()))
            .unwrap();
        m.turn_off(None).unwrap();
    });
    assert!(mac.is_clean("Wi-Fi"));
    assert_eq!(mac.state("Wi-Fi").slots["web"], corporate_proxy());

    // Same crash, but the snapshot was deleted too.
    mac.edit("Wi-Fi", |s| {
        s.auto_proxy = AutoProxyState {
            enabled: true,
            url: PAC.to_string(),
        };
    });
    with_manager("crash-lost", &mac, |m| {
        m.turn_on("Wi-Fi", PORTS, None, Some(PAC.into())).unwrap();
        m.turn_off(None).unwrap();
    });
    assert!(mac.is_clean("Wi-Fi"));
}

#[test]
fn off_leaves_settings_the_person_changed_meanwhile() {
    let mac = FakeMac::new();
    with_manager("changed", &mac, |m| {
        m.turn_on("Wi-Fi", PORTS, None, None).unwrap();
        mac.edit("Wi-Fi", |s| {
            s.slots.insert("web", corporate_proxy());
        });
        m.turn_off(None).unwrap();
    });
    assert_eq!(mac.state("Wi-Fi").slots["web"], corporate_proxy());
    assert!(mac.is_clean("Wi-Fi"));
}

#[test]
fn a_failed_on_puts_everything_back() {
    let mac = FakeMac::new();
    with_manager("partial", &mac, |m| {
        *mac.fail_on.borrow_mut() = Some("-setsecurewebproxy");
        let err = m.turn_on("Wi-Fi", PORTS, None, None).unwrap_err();
        assert!(format!("{err:#}").contains("previous settings were put back"));
        assert!(!m.snapshot_path.exists());
    });
    assert!(mac.is_clean("Wi-Fi"));
}

#[test]
fn a_failed_off_keeps_the_snapshot_so_it_can_be_retried() {
    let mac = FakeMac::new();
    with_manager("retry", &mac, |m| {
        m.turn_on("Wi-Fi", PORTS, None, None).unwrap();
        *mac.fail_on.borrow_mut() = Some("-setwebproxystate");
        assert!(m.turn_off(None).is_err());
        let state = mac.state("Wi-Fi");
        assert!(!state.slots["socks"].enabled && !state.slots["secure"].enabled);
        *mac.fail_on.borrow_mut() = None;
        m.turn_off(None).unwrap();
        assert!(!m.snapshot_path.exists());
    });
    assert!(mac.is_clean("Wi-Fi"));
}

#[test]
fn off_restores_every_network_used_and_forgets_removed_ones() {
    let mac = FakeMac::new();
    with_manager("networks", &mac, |m| {
        for service in ["Wi-Fi", "USB 10/100/1000 LAN"] {
            m.turn_on(service, PORTS, None, Some(PAC.into())).unwrap();
        }
        mac.services.borrow_mut().remove("USB 10/100/1000 LAN");
        assert_eq!(m.turn_off(None).unwrap(), ["Wi-Fi"]);
        assert!(!m.snapshot_path.exists());
        assert!(m.turn_off(None).unwrap().is_empty());
    });
    assert!(mac.is_clean("Wi-Fi"));
}

#[test]
fn picks_the_service_that_carries_traffic() {
    let mut mac = FakeMac::new();
    for (device, expected) in [
        ("en0", "Wi-Fi"),
        ("en7", "USB 10/100/1000 LAN"),
        ("utun4", "Wi-Fi"),
    ] {
        mac.device = device;
        with_manager("active", &mac, |m| assert_eq!(m.active_service(), expected));
    }
}

#[test]
fn only_accepts_our_own_pac_url() {
    assert!(validate_pac_url(PAC).is_ok());
    for bad in [
        "http://evil.example/proxy.pac",
        "http://127.0.0.1:0/proxy.pac",
        "http://127.0.0.1:19840@evil.example/proxy.pac",
        "-setwebproxy",
    ] {
        assert!(validate_pac_url(bad).is_err(), "accepted {bad:?}");
    }
}

#[test]
fn parses_networksetup_output_accurately() {
    let sample =
        "Enabled: Yes\nServer: proxy.corp.internal\nPort: 8888\nAuthenticated Proxy Enabled: 0\n";
    let st = parse_networksetup_proxy(sample);
    assert_eq!(
        st,
        ProxyEndpointState {
            enabled: true,
            server: "proxy.corp.internal".to_string(),
            port: 8888,
        }
    );
}

#[test]
fn networksetup_validators_reject_flag_and_control_char_injection() {
    // Legitimate macOS network service names and hosts.
    for ok_svc in [
        "Wi-Fi",
        "USB 10/100/1000 LAN",
        "Thunderbolt Bridge",
        "iPhone USB (2)",
        "Kody's Wi-Fi",
        "無線LAN",
    ] {
        assert!(
            validate_networksetup_service(ok_svc).is_ok(),
            "expected valid service {ok_svc:?}"
        );
    }
    for ok_host in [
        "127.0.0.1",
        "localhost",
        "*.local",
        "169.254/16",
        "relay.example.com",
        "[::1]",
    ] {
        assert!(
            validate_networksetup_host_or_bypass(ok_host, "relay_host").is_ok(),
            "expected valid host {ok_host:?}"
        );
    }

    // Flag injection and control characters must be rejected.
    for bad_svc in [
        "",
        "-setwebproxy",
        "--help",
        "Wi-Fi\n-setwebproxy",
        "Wi-Fi\0evil",
        " Wi-Fi",
        "Wi-Fi;rm -rf /",
    ] {
        assert!(
            validate_networksetup_service(bad_svc).is_err(),
            "expected invalid service {bad_svc:?} to be rejected"
        );
    }
    for bad_host in [
        "",
        "-setproxybypassdomains",
        "evil.com\nfoo",
        "evil.com bar",
        "evil.com;id",
        "evil.com\0",
    ] {
        assert!(
            validate_networksetup_host_or_bypass(bad_host, "relay_host").is_err(),
            "expected invalid host {bad_host:?} to be rejected"
        );
    }
}
