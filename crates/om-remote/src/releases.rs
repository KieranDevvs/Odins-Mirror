//! The latest release on GitHub: what both apps ask to tell you about a new
//! version.

use std::io::Read;
use std::time::Duration;

use anyhow::{anyhow, Context as _, Result};
use serde::Deserialize;

pub use semver::Version;

/// The public repository releases come from.
pub const REPO: &str = "KieranDevvs/Odins-Mirror";
/// How often an app looks for a new release.
pub const CHECK_EVERY: Duration = Duration::from_secs(6 * 60 * 60);

pub fn current_version() -> Version {
    Version::parse(om_proto::APP_VERSION).unwrap_or_else(|_| Version::new(0, 0, 0))
}

#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    pub version: Version,
    /// The release's page on GitHub ("what's new").
    pub page: String,
    pub asset_url: String,
    /// The file with the asset's SHA-256, if it's published.
    pub sha_url: Option<String>,
    pub size: u64,
}

#[derive(Deserialize)]
struct GhRelease {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    assets: Vec<GhAsset>,
}

#[derive(Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    size: u64,
}

pub fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(30))
        .user_agent(&format!("odins-mirror-updater/{}", om_proto::APP_VERSION))
        .build()
}

/// The latest release, if it's newer than this one and has a file named `asset`.
pub fn newer(asset: &str) -> Result<Option<Release>> {
    // ODINS_MIRROR_RELEASES_URL: a stand-in for GitHub's "latest release" (testing).
    let url = std::env::var("ODINS_MIRROR_RELEASES_URL").unwrap_or_else(|_| format!("https://api.github.com/repos/{REPO}/releases/latest"));
    let resp = match agent().get(&url).set("Accept", "application/vnd.github+json").call() {
        Ok(r) => r,
        // No releases yet.
        Err(ureq::Error::Status(404, _)) => return Ok(None),
        Err(e) => return Err(anyhow!("{e}")).context("ask GitHub for the latest release"),
    };
    pick(resp.into_reader(), asset, &current_version())
}

fn pick(json: impl Read, asset: &str, current: &Version) -> Result<Option<Release>> {
    let rel: GhRelease = serde_json::from_reader(json).context("read the release")?;
    if rel.draft || rel.prerelease {
        return Ok(None);
    }
    let version = Version::parse(rel.tag_name.trim_start_matches('v')).with_context(|| format!("release tag '{}'", rel.tag_name))?;
    if version <= *current {
        return Ok(None);
    }
    let Some(file) = rel.assets.iter().find(|a| a.name == asset) else {
        tracing::info!("release {version} has no {asset} yet");
        return Ok(None);
    };
    let sha = rel.assets.iter().find(|a| a.name == format!("{asset}.sha256"));
    Ok(Some(Release {
        version,
        page: rel.html_url,
        asset_url: file.browser_download_url.clone(),
        sha_url: sha.map(|a| a.browser_download_url.clone()),
        size: file.size,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_newer_releases_with_the_file() {
        let json = |tag: &str, more: &str| {
            format!(r#"{{"tag_name":"{tag}","html_url":"https://x/r"{more},"assets":[{{"name":"a.apk","browser_download_url":"https://x/a","size":5}}]}}"#)
        };
        let now = Version::new(1, 5, 0);
        let get = |j: String, asset: &str| pick(j.as_bytes(), asset, &now);
        let r = get(json("v1.6.0", ""), "a.apk").unwrap().unwrap();
        assert_eq!((r.version, r.page.as_str(), r.sha_url), (Version::new(1, 6, 0), "https://x/r", None));
        assert_eq!(get(json("v1.6.0", ""), "b.exe").unwrap(), None);
        assert_eq!(get(json("v1.5.0", ""), "a.apk").unwrap(), None);
        assert_eq!(get(json("v1.6.0", r#","prerelease":true"#), "a.apk").unwrap(), None);
        assert!(get(json("latest", ""), "a.apk").is_err());
    }
}
