//! `skymux fix`: finds out why the internet is slow here, tries what SkyMux can do about it, and
//! shows whether that helped.

use crate::args::FixArgs;
use crate::connect::pool_config;
use crate::private_file::write_private_file;
use crate::relay_http::RelayUrl;
use crate::saved::{self, SavedRelay};
use crate::setup::Setup;
use anyhow::{anyhow, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use skymux_client::doctor::{
    examine, judge, treat, Advise, Device, Exam, Fix, Report, Stage, Treatment, Verdict,
    MAX_DATA_MB, TRIAL_MB,
};
use skymux_client::share_checkup;
use skymux_core::CarrierPool;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// As many as `skymux connect` opens.
const CARRIERS: usize = 8;

/// One check, and what was tried.
#[derive(Debug, Serialize, Deserialize)]
struct Checkup {
    /// Seconds since 1970.
    checked_at: u64,
    verdict: Verdict,
    /// `None` if there was no connection to try anything on, or only a check was asked for.
    treatment: Option<Treatment>,
}

pub(crate) async fn run_fix(args: &FixArgs) -> Result<()> {
    let setup = Setup::check(args).await?;
    if args.setup_only {
        if args.json {
            println!("{}", serde_json::to_string_pretty(&setup)?);
        } else {
            setup.print();
        }
        ensure!(setup.ok, "SkyMux isn't set up right yet");
        return Ok(());
    }
    if !args.json {
        setup.print_problems();
    }

    let mut exam = Exam::new(Device::detect());
    let radio = &mut exam.device.radio;
    if let Some(raw) = args.radio_json.as_deref() {
        *radio = serde_json::from_str(raw).context("invalid --radio-json")?;
    }
    radio.signal_dbm = args.signal_dbm.or(radio.signal_dbm);
    radio.frequency_mhz = args.frequency_mhz.or(radio.frequency_mhz);
    exam.site = args.website.as_deref().map(host_of).transpose()?;
    let relay = relay(args)?;
    let address = relay.as_ref().map(|r| RelayUrl::parse(&r.relay));
    exam.relay = address.transpose()?.map(|url| url.host_and_port());

    let most = MAX_DATA_MB + if args.check_only { 0 } else { TRIAL_MB };
    eprintln!(
        "Checking your connection. It takes about half a minute and up to {most} MB of data."
    );
    let evidence = examine(&exam, |stage| eprintln!("  {}…", describe(stage))).await;
    let verdict = judge(&evidence);

    let mut checkup = Checkup {
        checked_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs()),
        treatment: None,
        verdict,
    };
    let is_blocked = checkup.verdict.is_blocked();
    if !args.json {
        println!();
        print_verdict(&checkup.verdict);
    }
    if !args.check_only && !is_blocked {
        eprintln!("\n  Opening a test page a few times…");
        let boost = relay.map(|relay| move || connect(&relay));
        checkup.treatment = Some(treat(&exam, &checkup.verdict, boost).await);
    }
    let before = last_checkup();
    if let Err(e) = save(&checkup) {
        eprintln!("Couldn't keep the result for next time: {e:#}");
    }
    let treatment = checkup.treatment.filter(|_| saved::shares());
    if let Some(found) = treatment.and_then(|t| t.to_share(&checkup.verdict)) {
        if let Err(e) = share_checkup(&saved::lesson_path()?, &found) {
            eprintln!("Couldn't keep the result for your relay: {e:#}");
        }
    }
    if args.json {
        let report = Report::new(&checkup.verdict, checkup.treatment);
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    print_trial(&checkup);
    if let Some(before) = before {
        print_change(&before, &checkup);
    }
    Ok(())
}

/// The relay to try Boost with, if its token is known.
fn relay(args: &FixArgs) -> Result<Option<SavedRelay>> {
    if args.certs.get().is_some() {
        return Ok(None);
    }
    let Some(relay) = args.relay.clone() else {
        return saved::load();
    };
    let auth_token = args
        .token
        .resolve()?
        .context("--relay needs its token, in SKYMUX_AUTH_TOKEN or --auth-token-file")?;
    Ok(Some(SavedRelay { relay, auth_token }))
}

fn connect(relay: &SavedRelay) -> Result<Arc<CarrierPool>> {
    let url = RelayUrl::parse(&relay.relay)?;
    url.require_private()?;
    let token = Some(relay.auth_token.clone());
    let config = pool_config(
        CARRIERS,
        "localhost".to_string(),
        url.ws_url(),
        token,
        Vec::new(),
    );
    CarrierPool::start_ws(config)
}

/// Takes what people paste: a name or a whole address.
fn host_of(website: &str) -> Result<String> {
    let rest = website.split_once("://").map_or(website, |(_, rest)| rest);
    let host = rest.split(['/', '?', '#', ':']).next().unwrap_or_default();
    if host.is_empty() || !host.contains('.') {
        return Err(anyhow!("{website} isn't a website. Try example.com"));
    }
    Ok(host.to_ascii_lowercase())
}

fn describe(stage: Stage) -> &'static str {
    match stage {
        Stage::Looking => "Reaching the internet",
        Stage::Listening => "Timing the Wi-Fi, the internet and looking up websites",
        Stage::Downloading => "Downloading",
        Stage::Uploading => "Uploading",
    }
}

fn print_verdict(verdict: &Verdict) {
    if let Some(summary) = verdict.network_summary.as_deref() {
        println!("Network: {summary}");
    }
    if !verdict.is_complete() {
        println!("This network blocks part of the check, so there may be causes it can't see.");
    } else if verdict.findings.is_empty() {
        println!("Your connection is fine. Nothing here slows websites down.");
    }
    for (i, finding) in verdict.findings.iter().enumerate() {
        let advice = finding.cause.advice();
        let lead = match i {
            _ if verdict.is_blocked() => "",
            0 => "Slowest part: ",
            _ => "Also: ",
        };
        println!("{lead}{}", advice.title);
        println!("  {}", advice.explanation);
        if !verdict.is_blocked() {
            println!(
                "  Adds about {} s to an ordinary page (estimate).",
                finding.page_seconds
            );
        }
        println!(
            "  What you can do: {}",
            finding.cause.personalized_you(&verdict.radio)
        );
    }
    let ms =
        |value: Option<f64>| value.map_or("not measured".to_string(), |v| format!("{v:.0} ms"));
    let mbps =
        |value: Option<f64>| value.map_or("not measured".to_string(), |v| format!("{v:.1} Mbps"));
    println!();
    println!("  Delay to the router    {}", ms(verdict.wifi_ms));
    println!("  Delay to the internet  {}", ms(verdict.internet_ms));
    println!("  The same, when busy    {}", ms(verdict.busy_ms));
    println!("  Download               {}", mbps(verdict.download_mbps));
    println!("  Upload                 {}", mbps(verdict.upload_mbps));
}

fn print_trial(checkup: &Checkup) {
    let Some(Treatment { tried, page }) = checkup.treatment else {
        return;
    };
    println!();
    let (Some(with), Some(fix)) = (page.with, tried) else {
        println!("The test page opens in {} s.", page.without);
        if checkup.verdict.wants_boost() {
            println!("Boost may help here. Connect a server to try it: skymux connect --help");
        }
        return;
    };
    println!(
        "The test page opens in {} s, and in {with} s with SkyMux.",
        page.without
    );
    if page.is_better() {
        println!("Keep it on with: {}", command(fix));
        if fix == Fix::FastNames {
            println!(
                "Cloudflare then learns which sites you open, and filters in your router are skipped."
            );
        }
    } else {
        println!("SkyMux isn't helping on this connection right now.");
    }
}

fn command(fix: Fix) -> &'static str {
    match fix {
        Fix::FastNames => "skymux connect --fast-names",
        Fix::TurnOnBoost => "skymux connect",
        Fix::TurnOn | Fix::TurnOffBoost => "skymux connect --direct",
    }
}

/// Shows whether what the person did since the last check helped.
fn print_change(before: &Checkup, now: &Checkup) {
    let (Some(old), Some(new)) = (before.treatment, now.treatment) else {
        return;
    };
    let minutes = now.checked_at.saturating_sub(before.checked_at) / 60;
    // Older checks were probably on another network.
    if minutes < 120 {
        println!(
            "Last check, {minutes} minutes ago: {} s without SkyMux. Now: {} s.",
            old.page.without, new.page.without
        );
    }
}

fn last_checkup() -> Option<Checkup> {
    let raw = std::fs::read(saved::folder().ok()?.join("last-check.json")).ok()?;
    serde_json::from_slice(&raw).ok()
}

fn save(checkup: &Checkup) -> Result<()> {
    let path = saved::folder()?.join("last-check.json");
    write_private_file(&path, &serde_json::to_vec_pretty(checkup)?)
        .with_context(|| format!("can't write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_help_text_tells_the_most_data_it_uses() {
        assert_eq!((MAX_DATA_MB + TRIAL_MB).next_multiple_of(10), 60);
    }

    #[test]
    fn a_pasted_address_becomes_its_host() {
        for pasted in [
            "https://Shop.example.com/cart?id=1",
            "shop.example.com",
            "shop.example.com:443/cart",
        ] {
            assert_eq!(host_of(pasted).unwrap(), "shop.example.com", "{pasted}");
        }
        assert!(host_of("https:///x").is_err());
        assert!(host_of("shop").is_err());
    }
}
