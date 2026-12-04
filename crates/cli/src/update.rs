//! Self-update for the `codesmith` binary.
//!
//! The `update` subcommand fetches the latest release from
//! `github.com/camilesing/CodeSmith/releases/latest`, downloads the
//! platform-correct binary, verifies its SHA256 checksum, and atomically
//! replaces the currently running binary.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use codesmith_release::{
    CHECKSUM_MANIFEST_ASSET, ReleaseChannel, ReleaseQuery, UPDATE_USER_AGENT,
    compare_release_versions, mirror_asset_url, parse_release_version, resolve_release_query,
    update_is_needed, update_network_fallback_hint, version_is_beta,
};
use reqwest::Proxy;
use std::io::Write;

/// Run the self-update workflow.
///
/// `reqwest::blocking` panics on a tokio runtime worker, and this is
/// dispatched directly from the async `real_main`; hop to a plain thread
/// when an async context is active (mirroring the
/// `refresh_kimi_oauth_token` guard).
pub fn run_update(beta: bool, check_only: bool, proxy_arg: Option<String>) -> Result<()> {
    match tokio::runtime::Handle::try_current() {
        Ok(_) => std::thread::spawn(move || run_update_impl(beta, check_only, proxy_arg))
            .join()
            .map_err(|_| anyhow::anyhow!("update worker thread panicked"))?,
        Err(_) => run_update_impl(beta, check_only, proxy_arg),
    }
}

fn run_update_impl(beta: bool, check_only: bool, proxy_arg: Option<String>) -> Result<()> {
    let current_exe =
        std::env::current_exe().context("failed to determine current executable path")?;
    // macOS reports the invoked path, so a symlinked `codes` alias would
    // otherwise be replaced by the downloaded file while `codesmith` went
    // stale. Update the real binary; the link keeps pointing at it.
    let current_exe = current_exe.canonicalize().unwrap_or(current_exe);
    let targets = update_targets_for_exe(&current_exe);
    let channel = ReleaseChannel::from_beta_flag(beta);
    let current_version = env!("CARGO_PKG_VERSION");
    let proxy = proxy_arg
        .as_deref()
        .map(validate_and_build_proxy)
        .transpose()?;

    println!("Checking for {} updates...", channel.label());
    println!("Current binary: {}", current_exe.display());
    println!("Current version: v{current_version}");

    if check_only {
        let latest_tag = latest_release_tag(channel, proxy.as_ref())
            .with_context(update_network_fallback_hint)?;
        println!("Latest {} release: {latest_tag}", channel.label());
        if update_is_needed(channel, current_version, &latest_tag)? {
            println!("Update available. Run `codesmith update` to install {latest_tag}.");
        } else {
            match compare_release_versions(current_version, &latest_tag)? {
                Ordering::Greater => {
                    println!("Current build is newer than the latest published release.");
                }
                Ordering::Less | Ordering::Equal => {
                    println!("Already up to date.");
                }
            }
        }
        return Ok(());
    }

    // Step 1: Fetch latest release metadata
    let fetched =
        fetch_latest_release(channel, proxy.as_ref()).with_context(update_network_fallback_hint)?;
    let release = &fetched.release;
    let latest_tag = &release.tag_name;
    println!("Latest {} release: {latest_tag}", channel.label());

    if let UpdateReleaseSource::Mirror { base_url } = &fetched.source {
        if channel == ReleaseChannel::Beta {
            println!(
                "Using release mirror {}; --beta does not select GitHub beta releases in mirror mode.",
                base_url
            );
        }
        // Mirror mode honours the same version guard as GitHub: without it
        // a plain `update` replaced the binary with whatever the mirror
        // advertised, silently downgrading while `--check` (which does run
        // the guard) reported "up to date".
        if !update_is_needed(channel, current_version, latest_tag)? {
            println!(
                "Mirror version {latest_tag} is not newer than the current build; no download needed."
            );
            return Ok(());
        }
        println!(
            "warning: a release mirror is a full trust anchor — the SHA256 \
             manifest is served by the same origin, so it only guards \
             transport, not a compromised mirror."
        );
    } else if !update_is_needed(channel, current_version, latest_tag)? {
        println!("Already up to date; no download needed.");
        return Ok(());
    }

    // Step 2: Download the aggregated SHA256 checksum manifest. It is
    // mandatory: every release published by this project ships one, so a
    // missing manifest means a broken or tampered release — refuse to
    // install unverified binaries.
    let checksum_asset = select_checksum_manifest_asset(release).ok_or_else(|| {
        anyhow::anyhow!(
            "release {latest_tag} has no SHA256 checksum manifest; refusing to install unverified binaries"
        )
    })?;
    println!("Downloading {}...", checksum_asset.name);
    let checksum_bytes = download_url(&checksum_asset.browser_download_url, proxy.as_ref())
        .with_context(|| {
            format!(
                "failed to download {}\n{}",
                checksum_asset.name,
                update_network_fallback_hint()
            )
        })?;
    let checksum_text = std::str::from_utf8(&checksum_bytes)
        .with_context(|| format!("{} is not valid UTF-8", checksum_asset.name))?;
    let checksum_manifest = parse_checksum_manifest(checksum_text)?;

    // Step 3: Download and verify every colocated binary in the install.
    let mut downloads = Vec::new();
    for target in &targets {
        let asset = select_platform_asset(release, &target.asset_stem).with_context(|| {
            format!(
                "no asset found for platform {} in release {latest_tag}. \
                     Available assets: {}",
                target.asset_stem,
                release
                    .assets
                    .iter()
                    .map(|a| a.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })?;

        println!("Downloading {}...", asset.name);
        let bytes =
            download_url(&asset.browser_download_url, proxy.as_ref()).with_context(|| {
                format!(
                    "failed to download {}\n{}",
                    asset.name,
                    update_network_fallback_hint()
                )
            })?;

        {
            let expected = expected_sha256_from_manifest(&checksum_manifest, &asset.name)?;
            let actual = sha256_hex(&bytes);
            if !actual.eq_ignore_ascii_case(expected) {
                bail!(
                    "SHA256 mismatch for {}!\n  expected: {expected}\n  actual:   {actual}",
                    asset.name
                );
            }
        }

        downloads.push((target.path.clone(), asset.name.clone(), bytes));
    }

    println!("SHA256 checksum verified.");

    // Step 4: Replace binaries atomically after all downloads verify.
    for (path, _, bytes) in downloads.iter().rev() {
        replace_binary(path, bytes)?;
    }

    println!(
        "\n✅ Successfully updated to {latest_tag}!\n\
         Updated binaries:\n{}\n\
         \n\
         Restart the application to use the new version.",
        downloads
            .iter()
            .map(|(path, asset, _)| format!("  - {} ({asset})", path.display()))
            .collect::<Vec<_>>()
            .join("\n")
    );

    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FetchedRelease {
    release: Release,
    source: UpdateReleaseSource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum UpdateReleaseSource {
    GitHub,
    /// User-configured mirror origin (`CODESMITH_RELEASE_BASE_URL`).
    ///
    /// # Known limitations (deliberate)
    ///
    /// A mirror is a **full trust anchor**: the SHA256 manifest and every
    /// binary are fetched from the same mirror origin, so verification only
    /// guards transport corruption and asset mixups — a compromised mirror
    /// can regenerate both. Cross-checking digests against GitHub would
    /// defeat the mirror's purpose (reachability), and release signing
    /// (minisign/cosign with a baked-in public key) is the eventual fix;
    /// until then the install warns that the mirror owns the whole chain.
    Mirror {
        base_url: String,
    },
}

pub(crate) fn release_arch_for_rust_arch(arch: &str) -> &str {
    match arch {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        other => other,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct UpdateTarget {
    path: PathBuf,
    asset_stem: String,
}

pub(crate) fn binary_prefix_for_exe(_current_exe: &Path) -> &'static str {
    // Single-binary builds: every executable named codesmith* updates from
    // the `codesmith-<platform>` asset. Installs still carrying a legacy
    // `codesmith-tui` binary should reinstall (release notes say so).
    "codesmith"
}

fn update_targets_for_exe(current_exe: &Path) -> Vec<UpdateTarget> {
    let current_prefix = binary_prefix_for_exe(current_exe);
    vec![UpdateTarget {
        path: current_exe.to_path_buf(),
        asset_stem: release_asset_stem_for_prefix(
            current_prefix,
            std::env::consts::OS,
            std::env::consts::ARCH,
        ),
    }]
}

fn release_asset_stem_for_prefix(prefix: &str, os: &str, rust_arch: &str) -> String {
    let arch = release_arch_for_rust_arch(rust_arch);
    format!("{prefix}-{os}-{arch}")
}

fn release_asset_name_for_prefix(prefix: &str, os: &str, rust_arch: &str) -> String {
    let stem = release_asset_stem_for_prefix(prefix, os, rust_arch);
    if os == "windows" {
        format!("{stem}.exe")
    } else {
        stem
    }
}

fn select_platform_asset<'a>(release: &'a Release, binary_name: &str) -> Option<&'a Asset> {
    // Exact names only (the platform stem, plus `.exe` on Windows): a
    // dotted-suffix prefix match let any sidecar (`codesmith-x64.zip`,
    // `.sig`, `.txt`) win in server-controlled asset order, and the
    // manifest lookup keys on the selected asset's exact name — so a
    // non-executable could pass verification and be written over the
    // binary.
    let exe_name = format!("{binary_name}.exe");
    release
        .assets
        .iter()
        .find(|asset| asset.name == binary_name || asset.name == exe_name)
}

fn select_checksum_manifest_asset(release: &Release) -> Option<&Asset> {
    release
        .assets
        .iter()
        .find(|asset| asset.name == CHECKSUM_MANIFEST_ASSET)
}

fn parse_checksum_manifest(text: &str) -> Result<HashMap<String, String>> {
    let mut checksums = HashMap::new();

    for (index, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        // `split_at(64)` panics when byte offset 64 falls inside a
        // multi-byte character (crafted manifest) — gate the boundary.
        if trimmed.len() < 66 || !trimmed.is_char_boundary(64) {
            bail!("invalid SHA256 manifest line {}: {trimmed}", index + 1);
        }

        let (hash, rest) = trimmed.split_at(64);
        if !hash.chars().all(|ch| ch.is_ascii_hexdigit())
            || rest.is_empty()
            || !rest.chars().next().is_some_and(char::is_whitespace)
        {
            bail!("invalid SHA256 manifest line {}: {trimmed}", index + 1);
        }

        let mut asset_name = rest.trim_start();
        if let Some(stripped) = asset_name.strip_prefix('*') {
            asset_name = stripped;
        }
        if asset_name.is_empty() {
            bail!("invalid SHA256 manifest line {}: {trimmed}", index + 1);
        }

        checksums.insert(asset_name.to_string(), hash.to_ascii_lowercase());
    }

    Ok(checksums)
}

/// The manifest's SHA256 for one asset — `Err` when the manifest does not
/// list it. Takes the parsed manifest: a malformed one is refused once, by
/// `parse_checksum_manifest`, before any asset downloads.
fn expected_sha256_from_manifest<'a>(
    checksums: &'a HashMap<String, String>,
    asset_name: &str,
) -> Result<&'a str> {
    checksums
        .get(asset_name)
        .map(String::as_str)
        .with_context(|| format!("checksum manifest is missing {asset_name}"))
}

/// GitHub release metadata.
#[derive(serde::Deserialize, Debug, Clone, PartialEq, Eq)]
struct Release {
    tag_name: String,
    #[serde(default)]
    prerelease: bool,
    assets: Vec<Asset>,
}

/// A single release asset.
#[derive(serde::Deserialize, Debug, Clone, PartialEq, Eq)]
struct Asset {
    name: String,
    browser_download_url: String,
}

/// Validate the proxy URL format and build a proxy for update HTTP requests.
pub(crate) fn validate_and_build_proxy(proxy_str: &str) -> Result<Proxy> {
    let proxy_url = reqwest::Url::parse(proxy_str).with_context(|| {
        format!(
            "invalid proxy URL: {proxy_str}\n\
             Expected format: http://host:port, https://host:port, or socks5://host:port"
        )
    })?;
    Proxy::all(proxy_url).context("failed to configure update proxy")
}

fn update_http_client(proxy: Option<&Proxy>) -> Result<reqwest::blocking::Client> {
    // No default timeout existed: one stalled metadata probe or download
    // blocked `codesmith update` indefinitely. 300s comfortably covers the
    // largest platform archive on a slow link while metadata stays fast.
    let mut builder = reqwest::blocking::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(300));
    if let Some(proxy) = proxy {
        builder = builder.proxy(proxy.clone());
    }
    builder
        .user_agent(UPDATE_USER_AGENT)
        .build()
        .context("failed to build update HTTP client")
}

fn latest_release_tag(channel: ReleaseChannel, proxy: Option<&Proxy>) -> Result<String> {
    let FetchedRelease { release, .. } = fetch_latest_release(channel, proxy)?;
    Ok(release.tag_name)
}

/// Fetch the latest release metadata from GitHub.
fn fetch_latest_release(channel: ReleaseChannel, proxy: Option<&Proxy>) -> Result<FetchedRelease> {
    match resolve_release_query(channel)? {
        ReleaseQuery::Mirror { base_url, version } => Ok(FetchedRelease {
            release: release_from_mirror_base_url(
                &base_url,
                &version,
                std::env::consts::OS,
                std::env::consts::ARCH,
            ),
            source: UpdateReleaseSource::Mirror { base_url },
        }),
        ReleaseQuery::GitHubLatest { url } => Ok(FetchedRelease {
            release: fetch_latest_release_from_url(url, proxy)?,
            source: UpdateReleaseSource::GitHub,
        }),
        ReleaseQuery::GitHubReleaseList { url } => Ok(FetchedRelease {
            release: fetch_latest_beta_release_from_url(url, proxy)?,
            source: UpdateReleaseSource::GitHub,
        }),
    }
}

fn release_from_mirror_base_url(
    base_url: &str,
    version: &str,
    os: &str,
    rust_arch: &str,
) -> Release {
    let tag_name = format!("v{}", version.trim_start_matches('v'));
    let mut assets = vec![Asset {
        name: CHECKSUM_MANIFEST_ASSET.to_string(),
        browser_download_url: mirror_asset_url(base_url, CHECKSUM_MANIFEST_ASSET),
    }];

    {
        let name = release_asset_name_for_prefix("codesmith", os, rust_arch);
        assets.push(Asset {
            browser_download_url: mirror_asset_url(base_url, &name),
            name,
        });
    }

    Release {
        tag_name,
        prerelease: false,
        assets,
    }
}

fn fetch_release_json(url: &str, description: &str, proxy: Option<&Proxy>) -> Result<String> {
    let client = update_http_client(proxy)?;
    let response = client
        .get(url)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .send()
        .with_context(|| format!("failed to fetch {description} from {url}"))?;
    let status = response.status();
    let body = response
        .text()
        .with_context(|| format!("failed to read {description} response body from {url}"))?;
    if !status.is_success() {
        bail!(
            "{}",
            release_fetch_error_message(url, description, status, &body)
        );
    }
    Ok(body)
}

/// How much of a response body an error message echoes: a proxy's HTML
/// error or consent page can be megabytes (the `release` crate's
/// `release_response_body` bounds its snippet the same way).
const ERROR_BODY_EXCERPT_CHARS: usize = 512;

fn release_fetch_error_message(
    url: &str,
    description: &str,
    status: reqwest::StatusCode,
    body: &str,
) -> String {
    let excerpt: String = body.chars().take(ERROR_BODY_EXCERPT_CHARS).collect();
    format!("failed to fetch {description} from {url}: HTTP {status}\n{excerpt}")
}

fn release_parse_error_message(what: &str, body: &str) -> String {
    let excerpt: String = body.chars().take(ERROR_BODY_EXCERPT_CHARS).collect();
    format!("failed to parse {what} from GitHub API. Response: {excerpt}")
}

fn fetch_latest_release_from_url(url: &str, proxy: Option<&Proxy>) -> Result<Release> {
    let body = fetch_release_json(url, "release info", proxy)?;
    let release: Release = serde_json::from_str(&body)
        .with_context(|| release_parse_error_message("release JSON", &body))?;

    Ok(release)
}

fn fetch_latest_beta_release_from_url(url: &str, proxy: Option<&Proxy>) -> Result<Release> {
    let body = fetch_release_json(url, "release list", proxy)?;
    // GitHub caps this endpoint at 100 releases per page. CodeSmith uses the
    // first page as the latest-beta search window, matching GitHub's ordering.
    let releases: Vec<Release> = serde_json::from_str(&body)
        .with_context(|| release_parse_error_message("release list JSON", &body))?;

    releases
        .into_iter()
        .filter_map(|release| {
            // Parse-gated: a substring "beta" match (e.g. `v1.5.0+beta`,
            // malformed `beta-2024.10`) must not be selected here only to
            // disagree with (or fail inside) `update_is_needed` later.
            let version = parse_release_version(&release.tag_name).ok()?;
            version_is_beta(&version).then_some(release)
        })
        .next()
        .context("no beta release found in GitHub releases")
}

/// Hard sanity ceiling for downloads: the updater fetches checksum manifests
/// (KBs) and release binaries (tens of MB); anything past this is a
/// misdirected URL or a hostile mirror, not a real asset.
const MAX_DOWNLOAD_BYTES: usize = 512 * 1024 * 1024;

/// Download a URL to bytes.
///
/// Status is checked *before* the body is read (an error response no longer
/// lands whole in memory), and the success body is capped at
/// [`MAX_DOWNLOAD_BYTES`] — declared up front via `Content-Length` when the
/// server sends one.
fn download_url(url: &str, proxy: Option<&Proxy>) -> Result<Vec<u8>> {
    use std::io::Read as _;

    let client = update_http_client(proxy)?;
    let response = client
        .get(url)
        .send()
        .with_context(|| format!("failed to download {url}"))?;
    let status = response.status();
    if !status.is_success() {
        // A short snippet for the error message; never the full body of an
        // error response.
        let mut snippet = Vec::new();
        let _ = response.take(4096).read_to_end(&mut snippet);
        bail!(
            "download failed with HTTP {status}: {}",
            String::from_utf8_lossy(&snippet)
        );
    }
    if let Some(len) = response.content_length()
        && len > MAX_DOWNLOAD_BYTES as u64
    {
        bail!(
            "download from {url} declares {len} bytes, over the {MAX_DOWNLOAD_BYTES}-byte cap; refusing"
        );
    }
    let mut bytes = Vec::new();
    response
        .take(MAX_DOWNLOAD_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("failed to read response body from {url}"))?;
    if bytes.len() > MAX_DOWNLOAD_BYTES {
        bail!("download from {url} exceeded the {MAX_DOWNLOAD_BYTES}-byte cap");
    }
    Ok(bytes)
}

/// Compute the SHA256 hex digest of data.
fn sha256_hex(data: &[u8]) -> String {
    use sha2::Digest;
    let hash = sha2::Sha256::digest(data);
    format!("{hash:x}")
}

/// Replace the running binary.
///
/// Writes the new binary to a secure temp file in the target directory, then
/// installs it in place. Unix can atomically replace the executable path. On
/// Windows, replacing a running executable can fail, so rename the current file
/// out of the way before moving the new binary into the original path.
fn replace_binary(target: &Path, new_bytes: &[u8]) -> Result<()> {
    let parent = target
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    let mut tmp = tempfile::Builder::new()
        .prefix(".codesmith-update-")
        .tempfile_in(parent)
        .with_context(|| format!("failed to create temp file in {}", parent.display()))?;
    tmp.write_all(new_bytes)
        .with_context(|| format!("failed to write temp file at {}", tmp.path().display()))?;
    // Durability: flush the content to stable storage before the rename —
    // without the fsync, a crash right after `persist` can leave a renamed
    // file whose data never hit the disk (empty/partial binary).
    tmp.as_file()
        .sync_all()
        .with_context(|| format!("failed to fsync temp file at {}", tmp.path().display()))?;

    // Preserve permissions from the original binary (if it exists)
    if target.exists() {
        if let Ok(meta) = std::fs::metadata(target) {
            let _ = std::fs::set_permissions(tmp.path(), meta.permissions());
        }
    } else {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o755));
        }
    }

    #[cfg(windows)]
    {
        // Backups earlier updates could not remove: removable now.
        sweep_stale_backups(target);
        let backup = backup_path_for(target);
        if target.exists() {
            std::fs::rename(target, &backup).with_context(|| {
                format!(
                    "failed to move current executable {} to {}",
                    target.display(),
                    backup.display()
                )
            })?;
        }

        if let Err(err) = tmp.persist(target) {
            // A failed restore must not leave the user with NO executable
            // while the original sits under the `.old-<pid>` name with no
            // pointer to it — surface both failures and the backup path so
            // recovery is possible.
            if backup.exists() {
                if let Err(restore_err) = std::fs::rename(&backup, target) {
                    bail!(
                        "failed to install new binary at {}: {}; restoring the \
                         previous binary also failed: {restore_err}; recover it \
                         manually from {}",
                        target.display(),
                        err.error,
                        backup.display()
                    );
                }
            }
            bail!(
                "failed to install new binary at {}: {}",
                target.display(),
                err.error
            );
        }

        let _ = std::fs::remove_file(&backup);
    }

    #[cfg(not(windows))]
    {
        tmp.persist(target)
            .map_err(|err| err.error)
            .with_context(|| format!("failed to rename temp file to {}", target.display()))?;
    }

    Ok(())
}

/// Remove the `.old-<pid>` backups earlier updates left beside `target`.
/// Windows renames a running image out of the way and cannot delete it from
/// the process it runs, so an update's own backup only becomes removable
/// later — here, at the next update. A backup another process still runs
/// from stays (the removal fails and is skipped).
#[cfg(any(windows, test))]
fn sweep_stale_backups(target: &Path) -> usize {
    let Some(stem) = target.file_stem().and_then(|stem| stem.to_str()) else {
        return 0;
    };
    let prefix = format!("{stem}.old-");
    let parent = target
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let Ok(entries) = std::fs::read_dir(parent) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let is_backup = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(&prefix));
        if is_backup && std::fs::remove_file(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

#[cfg(windows)]
fn backup_path_for(target: &Path) -> std::path::PathBuf {
    let pid = std::process::id();
    for index in 0..100 {
        let mut candidate = target.to_path_buf();
        let suffix = if index == 0 {
            format!("old-{pid}")
        } else {
            format!("old-{pid}-{index}")
        };
        candidate.set_extension(suffix);
        if !candidate.exists() {
            return candidate;
        }
    }
    target.with_extension(format!("old-{pid}-fallback"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;

    /// Only the exact platform asset name (plus `.exe`) may be selected —
    /// the old dotted-prefix rule let any sidecar listed first
    /// (`codesmith-x64.zip`, `.sig`) win and pass manifest verification.
    #[test]
    fn platform_asset_selection_is_exact() {
        let release = Release {
            tag_name: "v9.9.9".to_string(),
            prerelease: false,
            assets: vec![
                Asset {
                    name: "codesmith-macos-arm64.zip".to_string(),
                    browser_download_url: "https://mirror/codesmith-macos-arm64.zip".to_string(),
                },
                Asset {
                    name: "codesmith-macos-arm64".to_string(),
                    browser_download_url: "https://mirror/codesmith-macos-arm64".to_string(),
                },
            ],
        };
        let selected =
            select_platform_asset(&release, "codesmith-macos-arm64").expect("exact asset selected");
        assert_eq!(selected.name, "codesmith-macos-arm64");

        let with_exe = Release {
            tag_name: "v9.9.9".to_string(),
            prerelease: false,
            assets: vec![Asset {
                name: "codesmith-windows-x64.exe".to_string(),
                browser_download_url: "https://mirror/e".to_string(),
            }],
        };
        let exe_name = select_platform_asset(&with_exe, "codesmith-windows-x64")
            .expect("exe asset selected")
            .name
            .clone();
        assert_eq!(exe_name, "codesmith-windows-x64.exe");

        // A release whose only "binary" is a dotted sidecar selects nothing.
        let sidecar_only = Release {
            tag_name: "v9.9.9".to_string(),
            prerelease: false,
            assets: vec![Asset {
                name: "codesmith-macos-arm64.tar.gz".to_string(),
                browser_download_url: "https://mirror/t".to_string(),
            }],
        };
        assert!(select_platform_asset(&sidecar_only, "codesmith-macos-arm64").is_none());
    }

    /// Verify the arch mapping used when constructing asset names.
    /// The mapping must use release-asset naming (arm64/x64), not Rust
    /// stdlib constants (aarch64/x86_64).
    #[test]
    fn test_arch_mapping() {
        assert_eq!(release_arch_for_rust_arch("aarch64"), "arm64");
        assert_eq!(release_arch_for_rust_arch("x86_64"), "x64");
        // Pass-through for unknown arches
        assert_eq!(release_arch_for_rust_arch("riscv64"), "riscv64");
        // The currently-compiled arch maps to a release asset name
        let compiled_arch = std::env::consts::ARCH;
        let asset_arch = release_arch_for_rust_arch(compiled_arch);
        // Must not contain the raw Rust constant names
        assert!(
            !asset_arch.contains("aarch64") && !asset_arch.contains("x86_64"),
            "asset arch '{asset_arch}' still uses raw Rust constant name"
        );
    }

    #[test]
    fn update_targets_skip_missing_sibling() {
        let dir = tempfile::TempDir::new().unwrap();
        let dispatcher = dir
            .path()
            .join(format!("codesmith{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&dispatcher, b"dispatcher").unwrap();

        let targets = update_targets_for_exe(&dispatcher);

        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].path, dispatcher);
        assert!(targets[0].asset_stem.starts_with("codesmith-"));
    }

    #[test]
    fn test_sha256_hex_known_value() {
        let data = b"hello";
        let hash = sha256_hex(data);
        assert_eq!(
            hash,
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
    }

    #[test]
    fn test_sha256_hex_empty() {
        let hash = sha256_hex(b"");
        assert_eq!(
            hash,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn parse_checksum_manifest_rejects_multibyte_prefix_without_panicking() {
        // 63 hex chars + a 2-byte char + padding: byte offset 64 falls
        // mid-character, and split_at(64) used to panic instead of
        // returning the intended invalid-line error.
        let crafted = format!(
            "{}\u{80}00  codesmith-aarch64-apple-darwin.tar.gz",
            "a".repeat(63)
        );
        let res = parse_checksum_manifest(&crafted);
        assert!(res.is_err(), "crafted manifest must be rejected, not panic");
    }

    #[test]
    fn parse_checksum_manifest_accepts_sha256sum_format() {
        let manifest = "\
2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824  codesmith-macos-arm64
E3B0C44298FC1C149AFBF4C8996FB92427AE41E4649B934CA495991B7852B855  *codesmith-windows-x64.exe
";
        let checksums = parse_checksum_manifest(manifest).expect("valid manifest");

        assert_eq!(
            checksums.get("codesmith-macos-arm64").map(String::as_str),
            Some("2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824")
        );
        assert_eq!(
            checksums
                .get("codesmith-windows-x64.exe")
                .map(String::as_str),
            Some("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
        );
    }

    #[test]
    fn parse_checksum_manifest_rejects_malformed_lines() {
        let err = parse_checksum_manifest("not-a-hash  codesmith-macos-arm64")
            .expect_err("invalid manifest line should fail");
        assert!(
            err.to_string().contains("invalid SHA256 manifest line"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn expected_sha256_from_manifest_requires_matching_asset() {
        // The lookup `run_update_impl` makes for every asset it downloads.
        let manifest =
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824  other-asset\n";
        let checksums = parse_checksum_manifest(manifest).expect("valid manifest");
        let err = expected_sha256_from_manifest(&checksums, "codesmith-macos-arm64")
            .expect_err("missing asset should fail");
        assert!(
            err.to_string()
                .contains("checksum manifest is missing codesmith-macos-arm64"),
            "unexpected error: {err:#}"
        );
        // The asset the manifest does list is found, with its parsed hash.
        assert_eq!(
            expected_sha256_from_manifest(&checksums, "other-asset").expect("listed asset"),
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
    }

    #[test]
    fn test_replace_binary_creates_and_replaces() {
        let dir = tempfile::TempDir::new().unwrap();
        let target = dir.path().join("codesmith-test");
        // Write initial content
        std::fs::write(&target, b"old binary").unwrap();

        replace_binary(&target, b"new binary content").unwrap();
        let content = std::fs::read_to_string(&target).unwrap();
        assert_eq!(content, "new binary content");
    }

    #[test]
    fn test_replace_binary_creates_new_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let target = dir.path().join("codesmith-new-test");

        replace_binary(&target, b"fresh binary").unwrap();
        let content = std::fs::read_to_string(&target).unwrap();
        assert_eq!(content, "fresh binary");
    }

    #[test]
    fn cnb_release_base_url_includes_tag_directory() {
        assert_eq!(
            codesmith_release::cnb_release_base_url("0.8.47"),
            "https://cnb.cool/camilesing/CodeSmith/-/releases/v0.8.47"
        );
        assert_eq!(
            codesmith_release::cnb_release_base_url("v0.8.47"),
            "https://cnb.cool/camilesing/CodeSmith/-/releases/v0.8.47"
        );
    }

    #[test]
    fn stable_update_is_needed_only_when_latest_is_newer() {
        assert!(update_is_needed(ReleaseChannel::Stable, "0.8.45", "v0.8.46").unwrap());
        assert!(update_is_needed(ReleaseChannel::Stable, "0.8.45", "v0.9.0-beta.1").unwrap());
        assert!(!update_is_needed(ReleaseChannel::Stable, "0.8.45", "v0.8.45").unwrap());
        assert!(!update_is_needed(ReleaseChannel::Stable, "0.9.0", "v0.9.0-beta.1").unwrap());
        assert!(
            !update_is_needed(ReleaseChannel::Stable, "0.9.0-beta.2", "v0.9.0-beta.1").unwrap()
        );
    }

    #[test]
    fn beta_update_allows_switching_from_same_stable_to_beta() {
        assert!(update_is_needed(ReleaseChannel::Beta, "1.0.0", "v1.0.0-beta.2").unwrap());
        assert!(!update_is_needed(ReleaseChannel::Beta, "1.0.0-beta.2", "v1.0.0-beta.2").unwrap());
        assert!(!update_is_needed(ReleaseChannel::Beta, "1.0.0-beta.3", "v1.0.0-beta.2").unwrap());
        assert!(update_is_needed(ReleaseChannel::Beta, "1.0.0-beta.2", "v1.0.0-beta.3").unwrap());
        assert!(!update_is_needed(ReleaseChannel::Beta, "2.0.0", "v1.0.0-beta.3").unwrap());
        assert!(!update_is_needed(ReleaseChannel::Beta, "1.0.0-rc.1", "v1.0.0-beta.3").unwrap());
    }

    #[test]
    fn parse_release_version_accepts_tags_and_build_suffixes() {
        assert_eq!(
            codesmith_release::parse_release_version("v0.9.0-beta.1").unwrap(),
            semver::Version::parse("0.9.0-beta.1").unwrap()
        );
        assert_eq!(
            codesmith_release::parse_release_version("0.8.45 (abcdef123456)").unwrap(),
            semver::Version::parse("0.8.45").unwrap()
        );
    }

    #[test]
    fn beta_release_detection_requires_beta_tag() {
        let rc_prerelease = Release {
            tag_name: "v0.9.0-rc.1".to_string(),
            prerelease: true,
            assets: vec![],
        };
        let beta_tag = Release {
            tag_name: "v0.9.0-beta.1".to_string(),
            prerelease: false,
            assets: vec![],
        };
        let stable = Release {
            tag_name: "v0.9.0".to_string(),
            prerelease: false,
            assets: vec![],
        };

        assert!(!codesmith_release::is_beta_tag(&rc_prerelease.tag_name));
        assert!(codesmith_release::is_beta_tag(&beta_tag.tag_name));
        assert!(!codesmith_release::is_beta_tag(&stable.tag_name));
    }

    /// A proxy's error or consent page can be megabytes: the messages that
    /// echo a body carry an excerpt, not the page. They used to print all
    /// of it.
    #[test]
    fn error_messages_carry_an_excerpt_of_the_body() {
        let page = format!("<html>{}", "x".repeat(100_000));

        let fetch = release_fetch_error_message(
            "http://mirror/release",
            "release info",
            reqwest::StatusCode::BAD_GATEWAY,
            &page,
        );
        assert!(fetch.contains("HTTP 502"), "{fetch}");
        assert!(fetch.len() < 1_200, "{} chars", fetch.len());

        let parse = release_parse_error_message("release JSON", &page);
        assert!(parse.contains("failed to parse release JSON"), "{parse}");
        assert!(parse.len() < 1_200, "{} chars", parse.len());
    }

    /// Every Windows update used to strand one full copy of the previous
    /// binary: the backup it made could not be deleted, and nothing swept.
    #[test]
    fn stale_backup_sweep_removes_only_this_binaries_backups() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("codesmith.exe");
        std::fs::write(&target, b"current").expect("target");
        for name in ["codesmith.old-1", "codesmith.old-2-fallback"] {
            std::fs::write(dir.path().join(name), b"stale").expect(name);
        }
        for name in ["other.old-1", "codesmith.exe.old-1", "codesmith-old-1"] {
            std::fs::write(dir.path().join(name), b"keep").expect(name);
        }

        assert_eq!(sweep_stale_backups(&target), 2);
        assert!(!dir.path().join("codesmith.old-1").exists());
        assert!(!dir.path().join("codesmith.old-2-fallback").exists());
        for name in ["other.old-1", "codesmith.exe.old-1", "codesmith-old-1"] {
            assert!(dir.path().join(name).exists(), "{name} must stay");
        }
        assert!(target.exists());
    }

    fn serve_http_once(
        status: &'static str,
        content_type: &'static str,
        body: &'static [u8],
    ) -> (String, mpsc::Receiver<String>, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let addr = listener.local_addr().expect("test server addr");
        let (request_tx, request_rx) = mpsc::channel();

        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept test request");
            let mut buf = [0_u8; 4096];
            let n = stream.read(&mut buf).expect("read test request");
            request_tx
                .send(String::from_utf8_lossy(&buf[..n]).to_string())
                .expect("send captured request");

            write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .expect("write test response headers");
            stream.write_all(body).expect("write test response body");
        });

        (format!("http://{addr}/release"), request_rx, handle)
    }

    #[test]
    fn validate_and_build_proxy_accepts_supported_proxy_urls() {
        validate_and_build_proxy("http://localhost:7897").expect("http proxy");
        validate_and_build_proxy("https://proxy.example.com:8080").expect("https proxy");
        validate_and_build_proxy("socks5://127.0.0.1:1080").expect("socks proxy");
    }

    #[test]
    fn validate_and_build_proxy_rejects_malformed_urls() {
        let err = validate_and_build_proxy("not a valid url").expect_err("malformed URL");
        assert!(err.to_string().contains("invalid proxy URL"));
    }

    #[test]
    fn fetch_latest_release_from_url_reads_mocked_release_json() {
        let body = br#"{
          "tag_name": "v9.9.9",
          "assets": [
            { "name": "codesmith-linux-x64", "browser_download_url": "http://example.invalid/codesmith-linux-x64" },
            { "name": "codesmith-artifacts-sha256.txt", "browser_download_url": "http://example.invalid/codesmith-artifacts-sha256.txt" }
          ]
        }"#;
        let (url, request_rx, handle) = serve_http_once("200 OK", "application/json", body);
        let release = fetch_latest_release_from_url(&url, None).expect("release JSON should parse");

        assert_eq!(release.tag_name, "v9.9.9");
        assert_eq!(release.assets.len(), 2);

        let request = request_rx.recv().expect("captured request");
        let request_lower = request.to_ascii_lowercase();
        assert!(request.starts_with("GET /release "), "got {request:?}");
        assert!(
            request_lower.contains("accept: application/vnd.github+json"),
            "got {request:?}"
        );
        assert!(
            request_lower.contains("user-agent: codesmith-updater"),
            "got {request:?}"
        );
        handle.join().expect("test server thread");
    }

    #[test]
    fn fetch_latest_release_from_url_reports_http_errors() {
        let (url, _request_rx, handle) =
            serve_http_once("500 Internal Server Error", "text/plain", b"server broke");
        let err = fetch_latest_release_from_url(&url, None).expect_err("HTTP 500 should fail");

        assert!(
            err.to_string().contains("HTTP 500"),
            "unexpected error: {err:#}"
        );
        handle.join().expect("test server thread");
    }

    #[test]
    fn fetch_latest_beta_release_from_url_selects_first_beta_release() {
        let body = br#"[
          { "tag_name": "v0.9.0", "prerelease": false, "assets": [] },
          { "tag_name": "v0.9.0-rc.1", "prerelease": true, "assets": [] },
          { "tag_name": "v0.9.0-beta.2", "prerelease": true, "assets": [
            { "name": "codesmith-linux-x64", "browser_download_url": "http://example.invalid/codesmith-linux-x64" }
          ] },
          { "tag_name": "v0.9.0-beta.1", "prerelease": true, "assets": [] }
        ]"#;
        let (url, request_rx, handle) = serve_http_once("200 OK", "application/json", body);
        let release =
            fetch_latest_beta_release_from_url(&url, None).expect("beta release JSON should parse");

        assert_eq!(release.tag_name, "v0.9.0-beta.2");
        assert!(release.prerelease);

        let request = request_rx.recv().expect("captured request");
        let request_lower = request.to_ascii_lowercase();
        assert!(request.starts_with("GET /release "), "got {request:?}");
        assert!(
            request_lower.contains("accept: application/vnd.github+json"),
            "got {request:?}"
        );
        handle.join().expect("test server thread");
    }

    #[test]
    fn fetch_latest_beta_release_from_url_reports_missing_beta() {
        let body = br#"[
          { "tag_name": "v0.9.0", "prerelease": false, "assets": [] }
        ]"#;
        let (url, _request_rx, handle) = serve_http_once("200 OK", "application/json", body);
        let err =
            fetch_latest_beta_release_from_url(&url, None).expect_err("missing beta should fail");

        assert!(
            err.to_string().contains("no beta release found"),
            "unexpected error: {err:#}"
        );
        handle.join().expect("test server thread");
    }

    #[test]
    fn download_url_reads_binary_body_with_updater_user_agent() {
        let (url, request_rx, handle) =
            serve_http_once("200 OK", "application/octet-stream", b"\0binary bytes");
        let bytes = download_url(&url, None).expect("binary download should succeed");

        assert_eq!(bytes, b"\0binary bytes");

        let request = request_rx.recv().expect("captured request");
        let request_lower = request.to_ascii_lowercase();
        assert!(request.starts_with("GET /release "), "got {request:?}");
        assert!(
            request_lower.contains("user-agent: codesmith-updater"),
            "got {request:?}"
        );
        handle.join().expect("test server thread");
    }
}
