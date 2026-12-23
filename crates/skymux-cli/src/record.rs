//! `skymux record`: measures the Wi-Fi this computer is on and keeps the result.

use crate::saved;
use anyhow::{Context, Result};
use skymux_client::recorder::{record, store, Plan, Step, Summary, Targets, MAX_DATA_MB};
use std::time::{Duration, UNIX_EPOCH};

/// Gain from several connections below which a relay has little to offer.
const WORTH_A_RELAY: f64 = 1.5;

/// Measures once and saves the record. Only the result goes to standard output.
pub(crate) async fn run_record(note: Option<String>, json: bool) -> Result<()> {
    let dir = saved::folder()?.join("wifi-records");
    eprintln!("Measuring this Wi-Fi. It takes about a minute and up to {MAX_DATA_MB} MB of data.");
    let context = serde_json::json!({ "note": note });
    let result = record(&Targets::default(), &Plan::default(), context, |step| {
        eprintln!("  {}/{} {}…", step as i32, Step::COUNT, describe(step));
    })
    .await?;
    let path = store::save(&dir, &result)
        .with_context(|| format!("can't save the record in {}", dir.display()))?;
    if json {
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else {
        println!("\n{}", lines(&result.summary).join("\n"));
    }
    eprintln!("\nSaved to {}", path.display());
    Ok(())
}

/// Prints every saved record, newest first.
pub(crate) fn list_records(json: bool) -> Result<()> {
    let dir = saved::folder()?.join("wifi-records");
    let records = store::load_all(&dir).with_context(|| format!("can't read {}", dir.display()))?;
    if json {
        println!("{}", serde_json::to_string_pretty(&records)?);
        return Ok(());
    }
    if records.is_empty() {
        println!("No records yet. Run `skymux record` on a flight.");
    }
    for r in &records {
        let when = UNIX_EPOCH + Duration::from_secs(r.recorded_at);
        let note = r.context["note"].as_str().unwrap_or("");
        println!("{}  {note}", httpdate::fmt_http_date(when));
        println!("{}\n", lines(&r.summary).join("\n"));
    }
    Ok(())
}

fn describe(step: Step) -> &'static str {
    match step {
        Step::Connecting => "Reaching the internet",
        Step::Ports => "Trying ports",
        Step::Packets => "Counting lost packets",
        Step::Download => "Downloading on one connection",
        Step::DownloadMany => "Downloading on eight",
        Step::Upload => "Uploading",
    }
}

fn lines(s: &Summary) -> Vec<String> {
    let or_unknown = |text: Option<String>| text.unwrap_or_else(|| "not measured".to_string());
    let mbps = |value: Option<f64>| or_unknown(value.map(|v| format!("{v} Mbps")));
    let ports = |list: &[u16]| {
        let list: Vec<_> = list.iter().map(u16::to_string).collect();
        if list.is_empty() {
            "none".to_string()
        } else {
            list.join(", ")
        }
    };
    let loss = s.loss_percent.map(|loss| {
        let (low, high) = s.loss_range_percent.unwrap_or((loss, loss));
        format!("{loss}% (likely {low} to {high}%)")
    });
    let in_a_row = match s.most_lost_in_a_row {
        Some(n) if n > 1 => format!(", up to {n} in a row"),
        _ => String::new(),
    };
    let mut lines = vec![
        format!(
            "Delay          {}",
            or_unknown(s.delay_ms.map(|ms| format!("{ms} ms")))
        ),
        format!("Packets lost   {}{in_a_row}", or_unknown(loss)),
        format!(
            "  when busy    {}",
            or_unknown(s.loss_busy_percent.map(|p| format!("{p}%")))
        ),
        format!(
            "Download       {} on one connection, {} on eight",
            mbps(s.download_one_connection_mbps),
            mbps(s.download_mbps)
        ),
        format!("Upload         {}", mbps(s.upload_mbps)),
        format!(
            "UDP            {}",
            match (s.udp_works, s.quic_works) {
                (true, true) => "works, QUIC too",
                (true, false) => "works, but not QUIC",
                (false, _) => "blocked",
            }
        ),
        format!("Ports open     {}", ports(&s.ports_open)),
        format!("Ports blocked  {}", ports(&s.ports_blocked)),
    ];
    if let (Some(one @ 0.01..), Some(eight)) = (s.download_one_connection_mbps, s.download_mbps) {
        let gain = eight / one;
        lines.push(if gain >= WORTH_A_RELAY {
            format!("Eight connections were {gain:.1} times as fast as one, so a relay may help on this Wi-Fi.")
        } else {
            "One connection was about as fast as eight, so a relay may not make downloads faster here."
                .to_string()
        });
    }
    if s.handshakes_answered_early {
        lines.push("Something on the way answers connections before the server does.".to_string());
    }
    if s.idle_connections_dropped {
        lines.push("Connections left idle for a minute were dropped.".to_string());
    }
    lines
}
