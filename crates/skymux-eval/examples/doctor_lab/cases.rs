//! Homes whose fault is known, made from a seed.

use crate::home::{Detour, Home, Line, Router, Wifi};
use crate::link::Rng;
use crate::servers::{BOOST, SITE};
use serde::{Deserialize, Serialize};
use skymux_client::doctor::Cause;
use skymux_client::radio_info::RadioInfo;

/// What the servers behind the line do.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Servers {
    pub sign_in: bool,
    /// Servers send with BBR, which keeps queues shorter, instead of Cubic.
    pub bbr: bool,
    pub names_ms: f64,
    pub names_lost: f64,
    pub site_ms: f64,
    pub boost_down: bool,
    /// An app on the device downloads or uploads all the time.
    pub app_down: bool,
    pub app_up: bool,
    /// The check is told about a website, or a Boost server.
    pub ask_site: bool,
    pub use_boost: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Case {
    pub seed: u64,
    pub base: String,
    pub home: Home,
    pub servers: Servers,
    /// What the device is told about its Wi-Fi.
    #[serde(default)]
    pub radio: RadioInfo,
    /// The causes that were put in.
    pub causes: Vec<Cause>,
    /// Real side effects of those, right to mention but not required.
    pub also_true: Vec<Cause>,
}

/// In megahertz.
const SLOW_BAND: u32 = 2437;

struct Dice(Rng);

impl Dice {
    fn between(&mut self, low: f64, high: f64) -> f64 {
        low + (high - low) * self.0.next_f64()
    }

    /// Evenly spread over orders of magnitude.
    fn scale(&mut self, low: f64, high: f64) -> f64 {
        (self.between(low.ln(), high.ln())).exp()
    }

    fn chance(&mut self, p: f64) -> bool {
        self.0.next_f64() < p
    }

    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[(self.0.next_f64() * from.len() as f64) as usize]
    }
}

const FAULTS: [Cause; 13] = [
    Cause::Wifi,
    Cause::RouterQueue,
    Cause::OthersBusy,
    Cause::BackgroundApp,
    Cause::SlowLine,
    Cause::LineLoss,
    Cause::FarLink,
    Cause::ConnectionLimit,
    Cause::SlowNames,
    Cause::BigPacketsLost,
    Cause::Route,
    Cause::SlowSite,
    Cause::BoostServer,
];

/// One in six homes has no fault, two in six have two, and one in fifty has a sign-in page.
pub fn case(seed: u64) -> Case {
    // Spreads the seeds out, because neighbors would make nearly the same home.
    let mut dice = Dice(Rng::new(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15)));
    let mut case = healthy(seed, &mut dice);
    if dice.chance(0.02) {
        case.servers.sign_in = true;
        case.causes.push(Cause::SignInNeeded);
        return case;
    }
    let roll = dice.between(0.0, 6.0);
    if roll < 1.0 {
        return case;
    }
    let first = dice.pick(&FAULTS);
    case.add(first, &mut dice);
    if roll > 4.0 {
        let second = dice.pick(&FAULTS);
        if go_together(first, second) {
            case.add(second, &mut dice);
        }
    }
    case
}

/// Pairs in which one fault doesn't hide the other completely.
fn go_together(a: Cause, b: Cause) -> bool {
    use Cause::*;
    let either = |x, y| (a, b) == (x, y) || (a, b) == (y, x);
    let speed = [
        Wifi,
        SlowLine,
        ConnectionLimit,
        OthersBusy,
        BackgroundApp,
        BigPacketsLost,
        FarLink,
    ];
    let is_both_about_speed = speed.contains(&a) && speed.contains(&b);
    a != b
        && !is_both_about_speed
        && a != BigPacketsLost
        && b != BigPacketsLost
        && !either(RouterQueue, OthersBusy)
        && !either(RouterQueue, BackgroundApp)
        && !either(RouterQueue, ConnectionLimit)
        && !either(RouterQueue, Wifi)
        // With packets lost, a connection never fills the queue.
        && !either(RouterQueue, LineLoss)
        && !either(LineLoss, OthersBusy)
        && !either(LineLoss, BackgroundApp)
        && !either(LineLoss, Wifi)
        && !either(Route, SlowSite)
}

fn healthy(seed: u64, dice: &mut Dice) -> Case {
    // Name, download, upload, one-way delay.
    let (base, down, up, one_way) = dice.pick(&[
        ("fibre", 140.0, 60.0, 3.0),
        ("cable", 110.0, 20.0, 8.0),
        ("dsl", 40.0, 9.0, 11.0),
        ("5g", 80.0, 15.0, 18.0),
        ("leo", 100.0, 14.0, 21.0),
    ]);
    let vary = |dice: &mut Dice| dice.between(0.8, 1.2);
    let mut case = Case {
        seed,
        base: base.to_string(),
        ..Case::default()
    };
    case.home = Home {
        wifi: Wifi {
            mbps: dice.scale(60.0, 200.0),
            wait_ms: dice.scale(0.3, 2.5),
            loss: 0.0,
            queue_ms: dice.between(10.0, 40.0),
            ..Wifi::default()
        },
        router: Router {
            ignores_ping: dice.chance(0.15),
            ignores_knocks: dice.chance(0.3),
            ping_ms: if dice.chance(0.2) {
                dice.between(2.0, 12.0)
            } else {
                0.2
            },
        },
        line: Line {
            down_mbps: down * vary(dice),
            up_mbps: up * vary(dice),
            one_way_ms: one_way * vary(dice),
            loss: if dice.chance(0.3) { 0.001 } else { 0.0 },
            down_queue_ms: dice.between(10.0, 45.0),
            up_queue_ms: dice.between(10.0, 45.0),
            ..Line::default()
        },
        detours: Vec::new(),
        seed,
    };
    case.radio = RadioInfo {
        signal_dbm: Some(dice.between(-65.0, -40.0) as i32),
        frequency_mhz: Some(if dice.chance(0.3) { SLOW_BAND } else { 5180 }),
        ..RadioInfo::default()
    };
    case.servers = Servers {
        bbr: dice.chance(0.4),
        names_ms: dice.between(0.0, 25.0),
        site_ms: dice.between(20.0, 350.0),
        ask_site: dice.chance(0.5),
        use_boost: dice.chance(0.3),
        ..Servers::default()
    };
    case.detour(SITE, dice.between(0.0, 12.0), 0.0);
    case.detour(BOOST, dice.between(0.0, 25.0), 0.0);
    case
}

impl Case {
    fn detour(&mut self, to: std::net::Ipv4Addr, one_way_ms: f64, loss: f64) {
        self.home.detours.retain(|d| d.to != to);
        self.home.detours.push(Detour {
            to,
            one_way_ms,
            loss,
        });
    }

    fn add(&mut self, cause: Cause, dice: &mut Dice) {
        if cause != Cause::Wifi {
            self.causes.push(cause);
        }
        let (home, servers) = (&mut self.home, &mut self.servers);
        // The radio tells which kind it is.
        let busy = match self.radio.frequency_mhz {
            Some(SLOW_BAND) => Cause::SlowBand,
            _ => Cause::CrowdedWifi,
        };
        match cause {
            Cause::Wifi => match dice.pick(&["weak", "crowded", "pauses"]) {
                "weak" => {
                    self.causes.push(Cause::WeakSignal);
                    self.radio.signal_dbm = Some(dice.between(-88.0, -72.0) as i32);
                    home.wifi.mbps = dice.scale(1.5, 7.0);
                    home.wifi.wait_ms = dice.between(4.0, 20.0);
                    home.wifi.loss = dice.scale(0.005, 0.05);
                    home.wifi.queue_ms = dice.between(80.0, 400.0);
                }
                "crowded" => {
                    self.causes.push(busy);
                    home.wifi.mbps = dice.scale(8.0, 40.0);
                    home.wifi.wait_ms = dice.between(35.0, 90.0);
                    home.wifi.loss = dice.between(0.0, 0.01);
                    home.wifi.queue_ms = dice.between(100.0, 400.0);
                }
                _ => {
                    self.causes.push(busy);
                    home.wifi.pause_every_ms = dice.between(700.0, 2000.0);
                    home.wifi.pause_ms = dice.between(350.0, 700.0);
                    home.wifi.queue_ms = 800.0;
                }
            },
            Cause::RouterQueue => {
                if dice.chance(0.7) {
                    home.line.up_queue_ms = dice.scale(350.0, 1500.0);
                } else {
                    home.line.down_queue_ms = dice.scale(350.0, 900.0);
                }
            }
            Cause::OthersBusy => {
                let connections = dice.pick(&[2, 4, 8]);
                if dice.chance(0.5) {
                    home.line.others_down = connections;
                    home.line.down_queue_ms = dice.scale(150.0, 600.0);
                } else {
                    home.line.others_up = connections;
                    home.line.up_queue_ms = dice.scale(150.0, 900.0);
                }
                self.also_true.extend([Cause::RouterQueue, Cause::SlowLine]);
            }
            Cause::BackgroundApp => {
                if dice.chance(0.5) {
                    servers.app_down = true;
                    // BBR would leave the queue short and room for others.
                    servers.bbr = false;
                    home.line.down_queue_ms = dice.scale(150.0, 600.0);
                } else {
                    servers.app_up = true;
                    home.line.up_queue_ms = dice.scale(150.0, 900.0);
                }
                self.also_true.extend([Cause::RouterQueue, Cause::SlowLine]);
            }
            Cause::SlowLine => {
                home.line.down_mbps = dice.scale(1.0, 6.0);
                home.line.up_mbps = home.line.down_mbps * dice.between(0.15, 0.6);
                home.line.down_queue_ms = dice.between(60.0, 200.0);
                home.line.up_queue_ms = dice.between(60.0, 200.0);
                self.also_true.push(Cause::RouterQueue);
            }
            Cause::LineLoss => home.line.loss = dice.scale(0.02, 0.08),
            Cause::FarLink => {
                home.line.one_way_ms = dice.between(120.0, 330.0);
                home.line.down_mbps = home.line.down_mbps.min(dice.between(20.0, 60.0));
            }
            Cause::ConnectionLimit => home.line.each_mbps = Some(dice.scale(0.8, 3.0)),
            Cause::SlowNames => {
                if dice.chance(0.6) {
                    servers.names_ms = dice.scale(450.0, 1800.0);
                } else {
                    servers.names_lost = dice.between(0.25, 0.7);
                }
            }
            Cause::BigPacketsLost => home.line.max_packet = Some(dice.pick(&[1400, 1440, 1460])),
            Cause::Route => {
                servers.ask_site = true;
                let one_way = dice.between(75.0, 250.0);
                self.detour(SITE, one_way, 0.01);
            }
            Cause::SlowSite => {
                servers.ask_site = true;
                servers.site_ms = dice.scale(1600.0, 5000.0);
            }
            Cause::BoostServer => {
                servers.use_boost = true;
                if dice.chance(0.3) {
                    servers.boost_down = true;
                } else {
                    let one_way = dice.between(90.0, 250.0);
                    self.detour(BOOST, one_way, 0.0);
                }
            }
            // These stand for kinds of `Cause::Wifi` or device-side radio states.
            Cause::WeakSignal
            | Cause::SlowBand
            | Cause::BetterBandAvailable
            | Cause::StickyAccessPoint
            | Cause::WeakUploadLink
            | Cause::CrowdedChannel
            | Cause::BluetoothInterference
            | Cause::LowPowerMode
            | Cause::CrowdedWifi
            | Cause::SignInNeeded
            | Cause::Offline
            | Cause::BrokenIpv6 => {}
        }
    }
}
