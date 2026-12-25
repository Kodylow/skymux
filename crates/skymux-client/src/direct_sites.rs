//! Sites that someone chose to open without the relay, for example because they turn away visitors
//! from data centres. Such a site, and the network, sees this device as it would without SkyMux.

use anyhow::{anyhow, Result};
use std::collections::BTreeSet;
use tokio::sync::watch;
use url::{Host, Url};

/// The list, which may change while SkyMux runs.
pub struct DirectSites(watch::Sender<BTreeSet<String>>);

impl DirectSites {
    pub fn none() -> Self {
        Self(watch::Sender::default())
    }

    pub fn new<S: AsRef<str>>(sites: &[S]) -> Result<Self> {
        Ok(Self(watch::Sender::new(parse(sites)?)))
    }

    /// Replaces the list. If one entry is wrong, nothing changes.
    pub fn set<S: AsRef<str>>(&self, sites: &[S]) -> Result<()> {
        self.0.send_replace(parse(sites)?);
        Ok(())
    }

    /// Whether `host` is one of the sites or belongs to one.
    pub(crate) fn contains(&self, host: &str) -> bool {
        holds(&self.0.borrow(), host)
    }

    /// Waits until `contains(host)` is `wanted`.
    pub(crate) async fn until(&self, host: &str, wanted: bool) {
        let mut list = self.0.subscribe();
        // The sender is in `self`, so this can't fail while someone waits.
        let _ = list.wait_for(|sites| holds(sites, host) == wanted).await;
    }
}

fn holds(sites: &BTreeSet<String>, host: &str) -> bool {
    if sites.is_empty() {
        return false;
    }
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let mut rest = Some(host.as_str());
    while let Some(name) = rest {
        if sites.contains(name) {
            return true;
        }
        rest = name.split_once('.').map(|(_, parent)| parent);
    }
    false
}

fn parse<S: AsRef<str>>(sites: &[S]) -> Result<BTreeSet<String>> {
    sites.iter().map(|site| site_of(site.as_ref())).collect()
}

/// The site that an address or a name stands for: `https://www.example.com/a` is `example.com`.
pub fn site_of(typed: &str) -> Result<String> {
    let typed = typed.trim();
    let wrong = || anyhow!("\"{typed}\" is not a site, expected a name such as example.com");
    let address = if typed.contains("://") {
        typed.to_string()
    } else {
        format!("https://{typed}")
    };
    match Url::parse(&address).map_err(|_| wrong())?.host() {
        Some(Host::Domain(name)) => {
            let name = name.trim_end_matches('.');
            let name = name.strip_prefix("www.").unwrap_or(name);
            // A bare ending such as "com" would take most of the web along.
            let has_parts = name.contains('.') && name.split('.').all(|part| !part.is_empty());
            has_parts.then(|| name.to_string()).ok_or_else(wrong)
        }
        Some(Host::Ipv4(ip)) => Ok(ip.to_string()),
        _ => Err(wrong()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_site_covers_its_subdomains_and_nothing_else() {
        let sites = DirectSites::new(&["https://www.Example.com/jobs?q=1", "192.0.2.7"]).unwrap();
        for host in [
            "example.com",
            "www.example.com",
            "A.B.example.com.",
            "192.0.2.7",
        ] {
            assert!(sites.contains(host), "{host}");
        }
        for host in [
            "notexample.com",
            "example.com.evil.test",
            "com",
            "0.2.7",
            "",
        ] {
            assert!(!sites.contains(host), "{host}");
        }
    }

    #[test]
    fn a_wrong_entry_leaves_the_list_as_it_was() {
        let sites = DirectSites::new(&["example.com"]).unwrap();
        for wrong in ["", "com", "www.com", "two words", "a..b", "[::1]"] {
            assert!(sites.set(&["other.test", wrong]).is_err(), "{wrong}");
        }
        assert!(sites.contains("example.com") && !sites.contains("other.test"));
    }
}
