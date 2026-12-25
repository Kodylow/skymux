//! npm's registry, with only the versions that an install needs. See `skymux_proto::packages`.

use super::origin::Origin;
use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use serde_json::value::RawValue;
use skymux_proto::packages::{PackageVersions, PackagesReply};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

pub(super) const HOST: &str = "registry.npmjs.org";
/// The description of one release, unpacked. The longest known ones take a few hundred KB.
const MAX_RELEASE_BYTES: usize = 4 * 1024 * 1024;
/// Most releases in one install.
const MAX_RELEASES: usize = 20_000;
/// Around the name in the address of a package's tags.
const TAGS: &str = "/-/package/";
const TAGS_END: &str = "/dist-tags";

/// What npm gets instead of the lists of all versions, by package.
pub(super) type Lists = HashMap<String, Vec<u8>>;

#[derive(Deserialize)]
struct Release {
    name: String,
    version: String,
}

/// Whether this can stand in an address. The relay chose it, and must not get to pick any other.
fn is_part(text: &str) -> bool {
    let allowed = |b: u8| b.is_ascii_alphanumeric() || b"-_.~+".contains(&b);
    !text.is_empty() && !text.starts_with('.') && text.bytes().all(allowed)
}

pub(super) fn is_name(name: &str) -> bool {
    match name.strip_prefix('@') {
        Some(scoped) => scoped
            .split_once('/')
            .is_some_and(|(scope, name)| is_part(scope) && is_part(name)),
        None => is_part(name),
    }
}

/// Reads the relay's answer.
pub(super) fn read_reply(reply: PackagesReply) -> Result<Vec<PackageVersions>> {
    let found = match reply {
        PackagesReply::Versions(found) => found,
        PackagesReply::Failed(reason) => anyhow::bail!("{reason}"),
        PackagesReply::TurnedOff => {
            anyhow::bail!("Looking up packages is off on this SkyMux server.")
        }
    };
    let releases: usize = found.iter().map(|p| p.versions.len()).sum();
    ensure!(releases <= MAX_RELEASES, "that is too many packages");
    let is_fine = |p: &PackageVersions| is_name(&p.name) && p.versions.iter().all(|v| is_part(v));
    ensure!(
        found.iter().all(is_fine),
        "the SkyMux server sent a wrong name"
    );
    Ok(found)
}

/// Gets the description of every release from the registry itself. The latest release is always asked
/// for by that word and always in the list. npm takes it wherever it will do, so there a relay can't
/// make npm install an old one. `tagged` are packages wanted by another word, such as `next`.
pub(super) async fn load(
    origin: &Arc<Origin>,
    found: &[PackageVersions],
    tagged: &HashSet<&str>,
) -> Result<Lists> {
    let mut paths = Vec::new();
    for package in found {
        let known = usize::from(package.starts_with_latest);
        paths.push(format!("/{}/latest", package.name));
        let others = package.versions.iter().skip(known);
        paths.extend(others.map(|version| format!("/{}/{version}", package.name)));
        if tagged.contains(&*package.name) {
            paths.push(format!("{TAGS}{}{TAGS_END}", package.name));
        }
    }
    let mut all = HashMap::<String, Package>::new();
    gather(origin, paths, &mut all).await?;
    // A package that got a new release a moment ago.
    let mut missing = Vec::new();
    for package in found {
        let have = all.get(&package.name);
        let is_missing = |v: &&String| !have.is_some_and(|p| p.releases.contains_key(*v));
        let versions = package.versions.iter().filter(is_missing);
        missing.extend(versions.map(|version| format!("/{}/{version}", package.name)));
    }
    gather(origin, missing, &mut all).await?;
    let mut lists = Lists::new();
    for package in found {
        let whole = all.remove(&package.name).context("a package is missing")?;
        for version in &package.versions {
            ensure!(whole.releases.contains_key(version), "a release is missing");
        }
        lists.insert(package.name.clone(), whole.write(&package.name)?);
    }
    Ok(lists)
}

#[derive(Default)]
struct Package {
    tags: BTreeMap<String, String>,
    releases: BTreeMap<String, Box<RawValue>>,
}

impl Package {
    fn write(&self, name: &str) -> Result<Vec<u8>> {
        #[derive(serde::Serialize)]
        struct List<'a> {
            name: &'a str,
            #[serde(rename = "dist-tags")]
            tags: &'a BTreeMap<String, String>,
            versions: &'a BTreeMap<String, Box<RawValue>>,
        }
        Ok(serde_json::to_vec(&List {
            name,
            tags: &self.tags,
            versions: &self.releases,
        })?)
    }
}

async fn gather(
    origin: &Arc<Origin>,
    paths: Vec<String>,
    all: &mut HashMap<String, Package>,
) -> Result<()> {
    let take = |path: &str, answer: super::origin::Answer| {
        ensure!(
            answer.status == 200,
            "the registry answered {}",
            answer.status
        );
        let tags = path
            .strip_prefix(TAGS)
            .and_then(|p| p.strip_suffix(TAGS_END));
        if let Some(name) = tags {
            all.entry(name.to_string())
                .or_default()
                .tags
                .extend(serde_json::from_slice::<BTreeMap<String, String>>(
                    &answer.body,
                )?);
            return Ok(());
        }
        let text = String::from_utf8(answer.body)?;
        let release = serde_json::from_str::<Release>(&text)?;
        let (name, asked) = path[1..].rsplit_once('/').context("not a release")?;
        let is_latest = asked == "latest";
        ensure!(
            release.name == name && (is_latest || release.version == asked),
            "the registry sent something else"
        );
        let package = all.entry(release.name).or_default();
        if is_latest {
            package
                .tags
                .insert(asked.to_string(), release.version.clone());
        }
        package
            .releases
            .insert(release.version, RawValue::from_string(text)?);
        Ok(())
    };
    origin
        .get_all(paths, "application/json", MAX_RELEASE_BYTES, take)
        .await
}
