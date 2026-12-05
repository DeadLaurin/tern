//! `tern update` and `tern version` — self-update with checksum verification.

use std::future::Future;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use flate2::Crc;
use flate2::read::{DeflateDecoder, GzDecoder};
use sha2::{Digest, Sha256};

use crate::Env;
use crate::cli::{UpdateArgs, VersionArgs};

/// Default GitHub repository that publishes tern releases.
pub const DEFAULT_UPDATE_REPO: &str = "DeadLaurin/tern";
/// Default GitHub API base.
pub const GITHUB_API_BASE: &str = "https://api.github.com";
/// Default GitHub download base.
pub const GITHUB_DOWNLOAD_BASE: &str = "https://github.com";
/// Maximum size of the decompressed binary.
pub const MAX_UPDATE_BINARY_SIZE: u64 = 256 * 1024 * 1024;

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Minimal HTTP abstraction so update logic can be tested without a network.
pub trait Transport: Send + Sync {
    /// Performs a GET and returns the response body.
    fn get<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<Vec<u8>, String>>;
}

/// Real HTTP transport used by the CLI.
pub struct ReqwestTransport {
    client: reqwest::Client,
}

impl ReqwestTransport {
    /// Builds a transport with a 60 second request timeout.
    pub fn new() -> Self {
        Self::with_timeout(std::time::Duration::from_secs(60))
    }

    /// Builds a transport with an explicit request timeout.
    pub fn with_timeout(timeout: std::time::Duration) -> Self {
        Self {
            client: reqwest::Client::builder()
                .timeout(timeout)
                .build()
                .unwrap_or_default(),
        }
    }
}

impl Default for ReqwestTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl Transport for ReqwestTransport {
    fn get<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<Vec<u8>, String>> {
        Box::pin(async move {
            let response = self
                .client
                .get(url)
                .header("User-Agent", "tern-updater")
                .send()
                .await
                .map_err(|error| error.to_string())?;
            if !response.status().is_success() {
                return Err(format!("GET {url}: HTTP {}", response.status()));
            }
            response
                .bytes()
                .await
                .map(|bytes| bytes.to_vec())
                .map_err(|error| error.to_string())
        })
    }
}

/// A published release.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct Release {
    /// Release tag (`v1.2.3` or `exp-v0.8.1`).
    #[serde(default)]
    pub tag_name: String,
    /// Free-form release notes.
    #[serde(default)]
    pub body: String,
    /// Whether this release is marked as a GitHub pre-release.
    #[serde(default)]
    pub prerelease: bool,
    /// Whether this release is still a draft.
    #[serde(default)]
    pub draft: bool,
}

/// Options controlling an update.
pub struct UpdateOptions {
    /// GitHub `owner/repo`.
    pub repo: String,
    /// Version currently running.
    pub current_version: String,
    /// Target OS (normalized to Go/release names: `darwin`, `linux`, `windows`).
    pub os: String,
    /// Target architecture (normalized to Go/release names: `arm64`, `amd64`).
    pub arch: String,
    /// GitHub API base.
    pub api_base: String,
    /// GitHub download base.
    pub download_base: String,
    /// Binary to replace; defaults to the running executable.
    pub target_path: Option<PathBuf>,
    /// Reinstall even when already up to date.
    pub force: bool,
    /// Fetch the latest experimental Rust pre-release instead of stable.
    pub experimental: bool,
    /// HTTP transport.
    pub transport: Arc<dyn Transport>,
}

/// Maps Rust `std::env::consts::OS` to tern's release asset OS name.
pub fn normalize_release_os(os: &str) -> String {
    match os.trim().to_ascii_lowercase().as_str() {
        "macos" => "darwin".to_string(),
        other => other.to_string(),
    }
}

/// Maps Rust `std::env::consts::ARCH` to tern's release asset arch name.
pub fn normalize_release_arch(arch: &str) -> String {
    match arch.trim().to_ascii_lowercase().as_str() {
        "aarch64" => "arm64".to_string(),
        "x86_64" => "amd64".to_string(),
        other => other.to_string(),
    }
}

/// Reports whether a tag or version string belongs to the experimental channel.
pub fn is_experimental_version(tag: &str) -> bool {
    let lower = tag.trim().to_ascii_lowercase();
    lower.starts_with("exp-")
        || lower.starts_with("experimental-")
        || lower.contains("-exp")
        || lower.contains("experimental")
}

impl UpdateOptions {
    /// Builds options with the process platform and the real HTTP client.
    pub fn new(current_version: impl Into<String>) -> Self {
        Self {
            repo: std::env::var("TERN_UPDATE_REPO")
                .ok()
                .map(|repo| repo.trim().to_string())
                .filter(|repo| !repo.is_empty())
                .unwrap_or_else(|| DEFAULT_UPDATE_REPO.to_string()),
            current_version: current_version.into(),
            os: normalize_release_os(std::env::consts::OS),
            arch: normalize_release_arch(std::env::consts::ARCH),
            api_base: GITHUB_API_BASE.to_string(),
            download_base: GITHUB_DOWNLOAD_BASE.to_string(),
            target_path: None,
            force: false,
            experimental: false,
            transport: Arc::new(ReqwestTransport::new()),
        }
    }
}

const UPDATE_CHECK_CACHE_FILE: &str = "update_check.json";
const UPDATE_CHECK_MAX_AGE_SECS: u64 = 24 * 60 * 60;
const UPDATE_CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct CachedUpdateCheck {
    checked_at: u64,
    latest: String,
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// Runs a quiet, cached release check suitable for startup paths.
///
/// Returns the newest release tag when it is newer than `current_version`.
/// Network failures, a disabled environment variable, and development builds
/// all return `None` without surfacing an error.
pub async fn check_update_cached(current_version: &str, config_dir: &Path) -> Option<String> {
    if std::env::var("TERN_NO_UPDATE_CHECK")
        .map(|value| value.trim() == "1" || value.trim().eq_ignore_ascii_case("true"))
        .unwrap_or(false)
    {
        return None;
    }
    let current = current_version.trim();
    if current.is_empty() || current.eq_ignore_ascii_case("dev") {
        return None;
    }

    let cache_path = config_dir.join(UPDATE_CHECK_CACHE_FILE);
    if let Ok(text) = std::fs::read_to_string(&cache_path)
        && let Ok(cache) = serde_json::from_str::<CachedUpdateCheck>(&text)
    {
        let fresh = unix_now().saturating_sub(cache.checked_at) < UPDATE_CHECK_MAX_AGE_SECS;
        let latest = cache.latest.trim();
        if fresh && !latest.is_empty() {
            return is_update_available(latest, current, false).then(|| latest.to_string());
        }
    }

    let mut options = UpdateOptions::new(current);
    options.transport = Arc::new(ReqwestTransport::with_timeout(UPDATE_CHECK_TIMEOUT));
    let release = match tokio::time::timeout(UPDATE_CHECK_TIMEOUT, latest_release(&options)).await {
        Ok(Ok(release)) => release,
        _ => return None,
    };
    let tag = release.tag_name.trim();
    if tag.is_empty() {
        return None;
    }

    let _ = std::fs::create_dir_all(config_dir);
    let cache = CachedUpdateCheck {
        checked_at: unix_now(),
        latest: tag.to_string(),
    };
    if let Ok(text) = serde_json::to_string(&cache) {
        let _ = std::fs::write(&cache_path, text);
    }

    is_update_available(tag, current, false).then(|| tag.to_string())
}

/// Builds the TUI callback that runs [`check_update_cached`] in the background.
pub fn build_update_checker(
    current_version: String,
    config_dir: PathBuf,
) -> tern_tui::UpdateChecker {
    Arc::new(move || {
        let current_version = current_version.clone();
        let config_dir = config_dir.clone();
        Box::pin(async move { check_update_cached(&current_version, &config_dir).await })
    })
}

/// Runs `tern update` (or `tern update experimental` / `tern experimental update`).
pub async fn run(args: UpdateArgs, env: &Env, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let mut experimental = args.experimental;
    if let Some(channel) = args.channel.as_deref() {
        match channel.trim().to_ascii_lowercase().as_str() {
            "experimental" | "exp" | "rust" => experimental = true,
            "stable" => experimental = false,
            other => {
                let _ = writeln!(
                    err,
                    "tern update: unknown channel {other:?} (expected \"experimental\" or \"stable\")"
                );
                return 2;
            }
        }
    }

    let mut options = UpdateOptions::new(env.version.clone());
    options.force = args.force;
    options.experimental = experimental;
    if let Err(error) = validate_update_repo(&options.repo) {
        let _ = writeln!(err, "tern update: {error}");
        return 1;
    }

    let channel_label = if experimental {
        "experimental"
    } else {
        "stable"
    };

    if args.check {
        match check_for_update(&options).await {
            Ok((release, available)) => {
                if available {
                    let _ = writeln!(
                        out,
                        "Update available ({channel_label}): {} (current {})",
                        release.tag_name, options.current_version
                    );
                    print_release_notes(out, &release.tag_name, &release.body);
                } else {
                    let _ = writeln!(
                        out,
                        "tern is already up to date on {channel_label} ({})",
                        release.tag_name
                    );
                }
                0
            }
            Err(error) => {
                let _ = writeln!(err, "tern update: {error}");
                1
            }
        }
    } else {
        let _ = writeln!(
            out,
            "Checking for tern {channel_label} updates from {}...",
            options.repo
        );
        match perform_update(&options).await {
            Ok((tag, updated)) => {
                if updated {
                    let _ = writeln!(out, "Updated tern to {tag}. Run tern to see what's new.");
                    mark_pending_changelog(env, &tag);
                } else {
                    let _ = writeln!(out, "tern is already up to date ({tag})");
                }
                0
            }
            Err(error) => {
                let _ = writeln!(err, "tern update: {error}");
                1
            }
        }
    }
}

/// Runs `tern version [--no-check]`.
pub async fn version(
    args: VersionArgs,
    env: &Env,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let _ = writeln!(out, "tern {}", env.version);
    if args.no_check {
        return 0;
    }
    let mut options = UpdateOptions::new(env.version.clone());
    options.transport = Arc::new(ReqwestTransport::new());
    match check_for_update(&options).await {
        Ok((release, true)) => {
            let _ = writeln!(out, "Update available: {}", release.tag_name);
            print_release_notes(out, &release.tag_name, &release.body);
        }
        Ok((release, false)) => {
            let _ = writeln!(out, "Up to date ({})", release.tag_name);
        }
        Err(error) => {
            let _ = writeln!(err, "tern version: update check failed: {error}");
        }
    }
    0
}

/// Fetches the latest release (stable or experimental) and reports whether an update is available.
pub async fn check_for_update(options: &UpdateOptions) -> Result<(Release, bool), String> {
    let release = resolve_target_release(options).await?;
    let available = is_update_available(
        &release.tag_name,
        &options.current_version,
        options.experimental,
    );
    Ok((release, available))
}

/// Reports whether installing `candidate` over `current` should proceed.
///
/// Cross-channel switches (stable ↔ experimental) are always treated as updates
/// whenever the normalized tags differ. Within the same channel, semantic
/// versions prevent silent downgrades.
pub fn is_update_available(candidate: &str, current: &str, experimental: bool) -> bool {
    let norm = |v: &str| v.trim().trim_start_matches('v').to_string();
    let cand_norm = norm(candidate);
    let curr_norm = norm(current);
    if cand_norm == curr_norm {
        return false;
    }
    let current_is_exp = is_experimental_version(current);
    if experimental != current_is_exp {
        return true;
    }
    if experimental {
        return true;
    }
    if parse_version(current).is_some() {
        is_newer_version(candidate, current)
    } else {
        true
    }
}

/// Fetches the target release for `options` (latest stable or latest experimental prerelease).
pub async fn resolve_target_release(options: &UpdateOptions) -> Result<Release, String> {
    if options.experimental {
        latest_experimental_release(options).await
    } else {
        latest_release(options).await
    }
}

/// Fetches the latest stable release metadata.
pub async fn latest_release(options: &UpdateOptions) -> Result<Release, String> {
    validate_update_repo(&options.repo)?;
    let url = format!(
        "{}/repos/{}/releases/latest",
        options.api_base.trim_end_matches('/'),
        options.repo
    );
    let body = options.transport.get(&url).await?;
    let release: Release =
        serde_json::from_slice(&body).map_err(|error| format!("decode release: {error}"))?;
    if release.tag_name.trim().is_empty() {
        return Err("release has no tag_name".to_string());
    }
    validate_release_tag(&release.tag_name)?;
    Ok(release)
}

/// Fetches the latest published experimental pre-release from GitHub Releases.
pub async fn latest_experimental_release(options: &UpdateOptions) -> Result<Release, String> {
    validate_update_repo(&options.repo)?;
    let url = format!(
        "{}/repos/{}/releases?per_page=30",
        options.api_base.trim_end_matches('/'),
        options.repo
    );
    let body = options.transport.get(&url).await?;
    let releases: Vec<Release> =
        serde_json::from_slice(&body).map_err(|error| format!("decode releases: {error}"))?;
    let chosen = releases
        .iter()
        .find(|rel| {
            !rel.draft
                && !rel.tag_name.trim().is_empty()
                && (rel.prerelease || is_experimental_version(&rel.tag_name))
                && is_experimental_version(&rel.tag_name)
        })
        .or_else(|| {
            releases
                .iter()
                .find(|rel| !rel.draft && rel.prerelease && !rel.tag_name.trim().is_empty())
        })
        .cloned()
        .ok_or_else(|| format!("no experimental release published yet for {}", options.repo))?;
    validate_release_tag(&chosen.tag_name)?;
    Ok(chosen)
}

/// Downloads, verifies and installs a release.
///
/// Returns the tag and whether the binary was replaced.
pub async fn perform_update(options: &UpdateOptions) -> Result<(String, bool), String> {
    let release = resolve_target_release(options).await?;
    let tag = release.tag_name.clone();
    if !options.force && !is_update_available(&tag, &options.current_version, options.experimental)
    {
        return Ok((tag, false));
    }

    let asset = asset_name(&tag, &options.os, &options.arch);
    let base = format!(
        "{}/{}/releases/download/{tag}",
        options.download_base.trim_end_matches('/'),
        options.repo
    );
    let checksum_url = format!("{base}/checksums.txt");
    let checksums = options.transport.get(&checksum_url).await?;
    let expected = checksum_for_asset(&String::from_utf8_lossy(&checksums), &asset)?;
    let archive_url = format!("{base}/{asset}");
    let archive = options.transport.get(&archive_url).await?;

    let actual = hex::encode(Sha256::digest(&archive));
    if !actual.eq_ignore_ascii_case(&expected) {
        return Err(format!(
            "checksum verification failed for {asset}: expected {expected}, got {actual}"
        ));
    }

    let binary = extract_binary(&archive, &asset, binary_name())?;
    if binary.len() as u64 > MAX_UPDATE_BINARY_SIZE {
        return Err(format!(
            "refusing to install binary larger than {MAX_UPDATE_BINARY_SIZE} bytes"
        ));
    }

    let target = match &options.target_path {
        Some(path) => path.clone(),
        None => std::env::current_exe()
            .map_err(|error| format!("locate current executable: {error}"))?,
    };
    install_binary(&target, &binary)?;
    Ok((tag, true))
}

/// Installs `binary` at `target`, preserving symlinks and using an atomic rename.
pub fn install_binary(target: &Path, binary: &[u8]) -> Result<(), String> {
    let final_path = std::fs::symlink_metadata(target)
        .map(|metadata| {
            if metadata.file_type().is_symlink() {
                std::fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf())
            } else {
                target.to_path_buf()
            }
        })
        .unwrap_or_else(|_| target.to_path_buf());

    let dir = final_path
        .parent()
        .ok_or_else(|| format!("no parent directory for {}", final_path.display()))?;
    std::fs::create_dir_all(dir).map_err(|error| format!("create {}: {error}", dir.display()))?;
    let temporary = dir.join(format!(
        ".{}.new-{}",
        final_path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "tern".to_string()),
        std::process::id()
    ));
    std::fs::write(&temporary, binary)
        .map_err(|error| format!("write {}: {error}", temporary.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let permissions = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(&temporary, permissions)
            .map_err(|error| format!("chmod {}: {error}", temporary.display()))?;
    }
    if let Err(error) = std::fs::rename(&temporary, &final_path) {
        // Windows refuses to overwrite a running executable directly, but it
        // allows moving the running `.exe` aside to `.old` before renaming the
        // replacement into place.
        let mut backup = final_path.as_os_str().to_os_string();
        backup.push(".old");
        let backup = PathBuf::from(backup);
        if let Err(remove_err) = std::fs::remove_file(&backup)
            && remove_err.kind() != io::ErrorKind::NotFound
        {
            let _ = std::fs::remove_file(&temporary);
            return Err(format!("install {}: {error}", final_path.display()));
        }
        if std::fs::rename(&final_path, &backup).is_err() {
            let _ = std::fs::remove_file(&temporary);
            return Err(format!("install {}: {error}", final_path.display()));
        }
        if let Err(retry_err) = std::fs::rename(&temporary, &final_path) {
            let _ = std::fs::rename(&backup, &final_path);
            let _ = std::fs::remove_file(&temporary);
            return Err(format!("install {}: {retry_err}", final_path.display()));
        }
        let _ = std::fs::remove_file(&backup);
    }
    Ok(())
}

/// The release asset name for a platform.
pub fn asset_name(tag: &str, os: &str, arch: &str) -> String {
    let version = tag.trim_start_matches('v');
    let os = normalize_release_os(os);
    let arch = normalize_release_arch(arch);
    match os.as_str() {
        "windows" => format!("tern_{version}_{os}_{arch}.zip"),
        _ => format!("tern_{version}_{os}_{arch}.tar.gz"),
    }
}

/// The binary file name for the current platform.
pub fn binary_name() -> &'static str {
    if cfg!(windows) { "tern.exe" } else { "tern" }
}

/// Extracts `binary` from an in-memory `.tar.gz` or `.zip` release archive
/// without shelling out to external `unzip` or `tar` binaries.
pub fn extract_binary(archive: &[u8], asset: &str, binary: &str) -> Result<Vec<u8>, String> {
    if asset.ends_with(".zip") {
        extract_zip(archive, binary)
    } else {
        extract_tar_gz(archive, binary)
    }
}

fn archive_entry_matches(entry_name: &str, wanted: &str) -> bool {
    let normalized = entry_name.replace('\\', "/");
    let trimmed = normalized.trim_start_matches("./");
    if trimmed.is_empty() || trimmed.ends_with('/') {
        return false;
    }
    if trimmed
        .split('/')
        .any(|segment| segment == ".." || segment.is_empty())
    {
        return false;
    }
    let file_name = trimmed.rsplit('/').next().unwrap_or(trimmed);
    if cfg!(windows) {
        file_name.eq_ignore_ascii_case(wanted)
    } else {
        file_name == wanted
    }
}

fn read_le_u16(buf: &[u8], offset: usize) -> Option<u16> {
    let bytes: [u8; 2] = buf.get(offset..offset + 2)?.try_into().ok()?;
    Some(u16::from_le_bytes(bytes))
}

fn read_le_u32(buf: &[u8], offset: usize) -> Option<u32> {
    let bytes: [u8; 4] = buf.get(offset..offset + 4)?.try_into().ok()?;
    Some(u32::from_le_bytes(bytes))
}

fn extract_zip(archive: &[u8], binary: &str) -> Result<Vec<u8>, String> {
    const EOCD_SIG: [u8; 4] = [0x50, 0x4b, 0x05, 0x06];
    const CD_SIG: [u8; 4] = [0x50, 0x4b, 0x01, 0x02];
    const LFH_SIG: [u8; 4] = [0x50, 0x4b, 0x03, 0x04];

    if archive.len() < 22 {
        return Err("zip archive is truncated".to_string());
    }
    let min_eocd = archive.len().saturating_sub(22 + 65_535);
    let mut eocd_pos = None;
    for pos in (min_eocd..=archive.len() - 22).rev() {
        if archive[pos..pos + 4] == EOCD_SIG {
            let comment_len = read_le_u16(archive, pos + 20).unwrap_or(u16::MAX) as usize;
            if pos + 22 + comment_len == archive.len() {
                eocd_pos = Some(pos);
                break;
            }
        }
    }
    let eocd_pos = eocd_pos.ok_or_else(|| "zip archive missing central directory".to_string())?;
    let entry_count = read_le_u16(archive, eocd_pos + 10)
        .ok_or_else(|| "invalid zip entry count".to_string())? as usize;
    let cd_size = read_le_u32(archive, eocd_pos + 12)
        .ok_or_else(|| "invalid zip central directory size".to_string())?
        as usize;
    let cd_offset = read_le_u32(archive, eocd_pos + 16)
        .ok_or_else(|| "invalid zip central directory offset".to_string())?
        as usize;
    let cd_end = cd_offset
        .checked_add(cd_size)
        .filter(|end| *end <= eocd_pos)
        .ok_or_else(|| "zip central directory out of bounds".to_string())?;

    let mut cursor = cd_offset;
    for _ in 0..entry_count {
        if cursor + 46 > cd_end || archive[cursor..cursor + 4] != CD_SIG {
            return Err("corrupt zip central directory entry".to_string());
        }
        let method = read_le_u16(archive, cursor + 10).unwrap_or(u16::MAX);
        let expected_crc = read_le_u32(archive, cursor + 16).unwrap_or(0);
        let compressed_size = read_le_u32(archive, cursor + 20).unwrap_or(0) as usize;
        let uncompressed_size = read_le_u32(archive, cursor + 24).unwrap_or(0) as u64;
        let name_len = read_le_u16(archive, cursor + 28).unwrap_or(0) as usize;
        let extra_len = read_le_u16(archive, cursor + 30).unwrap_or(0) as usize;
        let comment_len = read_le_u16(archive, cursor + 32).unwrap_or(0) as usize;
        let external_attrs = read_le_u32(archive, cursor + 38).unwrap_or(0);
        let local_offset = read_le_u32(archive, cursor + 42).unwrap_or(0) as usize;

        let name_start = cursor + 46;
        let name_end = name_start
            .checked_add(name_len)
            .filter(|end| *end <= cd_end)
            .ok_or_else(|| "zip entry name out of bounds".to_string())?;
        let next = name_end
            .checked_add(extra_len)
            .and_then(|v| v.checked_add(comment_len))
            .filter(|end| *end <= cd_end)
            .ok_or_else(|| "zip entry metadata out of bounds".to_string())?;
        let name = String::from_utf8_lossy(&archive[name_start..name_end]);
        cursor = next;

        // Skip Unix symlinks recorded in external attributes.
        let unix_mode = (external_attrs >> 16) & 0o170_000;
        if unix_mode == 0o120_000 {
            continue;
        }
        if !archive_entry_matches(&name, binary) {
            continue;
        }
        if uncompressed_size > MAX_UPDATE_BINARY_SIZE {
            return Err("binary in archive is too large".to_string());
        }
        if local_offset + 30 > archive.len() || archive[local_offset..local_offset + 4] != LFH_SIG {
            return Err("corrupt zip local file header".to_string());
        }
        let local_name_len = read_le_u16(archive, local_offset + 26).unwrap_or(0) as usize;
        let local_extra_len = read_le_u16(archive, local_offset + 28).unwrap_or(0) as usize;
        let data_start = local_offset
            .checked_add(30)
            .and_then(|v| v.checked_add(local_name_len))
            .and_then(|v| v.checked_add(local_extra_len))
            .ok_or_else(|| "zip data offset overflow".to_string())?;
        let data_end = data_start
            .checked_add(compressed_size)
            .filter(|end| *end <= archive.len())
            .ok_or_else(|| "zip entry payload out of bounds".to_string())?;
        let payload = &archive[data_start..data_end];

        let out = match method {
            0 => {
                if payload.len() as u64 > MAX_UPDATE_BINARY_SIZE {
                    return Err("binary in archive is too large".to_string());
                }
                payload.to_vec()
            }
            8 => {
                let mut decoder = DeflateDecoder::new(payload).take(MAX_UPDATE_BINARY_SIZE + 1);
                let mut buf = Vec::with_capacity(uncompressed_size.min(8 * 1024 * 1024) as usize);
                decoder
                    .read_to_end(&mut buf)
                    .map_err(|error| format!("inflate zip entry: {error}"))?;
                if buf.len() as u64 > MAX_UPDATE_BINARY_SIZE {
                    return Err("binary in archive is too large".to_string());
                }
                buf
            }
            other => {
                return Err(format!("unsupported zip compression method {other}"));
            }
        };

        let mut crc = Crc::new();
        crc.update(&out);
        if crc.sum() != expected_crc {
            return Err(format!(
                "zip CRC-32 mismatch for {binary}: expected {expected_crc:#010x}, got {:#010x}",
                crc.sum()
            ));
        }
        return Ok(out);
    }

    Err(format!("release archive does not contain {binary}"))
}

fn parse_tar_size(field: &[u8]) -> Result<u64, String> {
    if field.first().copied().unwrap_or(0) & 0x80 != 0 {
        let mut size = 0u64;
        for &byte in &field[1..] {
            size = size
                .checked_shl(8)
                .and_then(|v| v.checked_add(u64::from(byte)))
                .ok_or_else(|| "tar entry size overflow".to_string())?;
        }
        return Ok(size);
    }
    let text = std::str::from_utf8(field)
        .map_err(|_| "invalid tar size header".to_string())?
        .trim_matches(|ch: char| ch == '\0' || ch.is_ascii_whitespace());
    if text.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(text, 8).map_err(|_| format!("invalid octal tar size {text:?}"))
}

fn extract_tar_gz(archive: &[u8], binary: &str) -> Result<Vec<u8>, String> {
    let mut decoder = GzDecoder::new(archive);
    let mut header = [0u8; 512];

    loop {
        let mut filled = 0usize;
        while filled < header.len() {
            let read = decoder
                .read(&mut header[filled..])
                .map_err(|error| format!("decompress tar.gz archive: {error}"))?;
            if read == 0 {
                break;
            }
            filled += read;
        }
        if filled == 0 || header.iter().all(|&byte| byte == 0) {
            break;
        }
        if filled < header.len() {
            return Err("tar archive is truncated".to_string());
        }

        let raw_name = header[0..100].split(|&b| b == 0).next().unwrap_or_default();
        let mut name = String::from_utf8_lossy(raw_name).into_owned();
        if &header[257..262] == b"ustar" {
            let raw_prefix = header[345..500]
                .split(|&b| b == 0)
                .next()
                .unwrap_or_default();
            if !raw_prefix.is_empty() {
                let prefix = String::from_utf8_lossy(raw_prefix);
                name = format!("{prefix}/{name}");
            }
        }
        let size = parse_tar_size(&header[124..136])?;
        let typeflag = header[156];
        let is_regular = typeflag == b'0' || typeflag == 0;

        if is_regular && archive_entry_matches(&name, binary) {
            if size > MAX_UPDATE_BINARY_SIZE {
                return Err("binary in archive is too large".to_string());
            }
            let mut out = vec![0u8; size as usize];
            decoder
                .read_exact(&mut out)
                .map_err(|error| format!("read binary from tar.gz: {error}"))?;
            return Ok(out);
        }

        let padded = size
            .checked_add(511)
            .map(|v| (v / 512) * 512)
            .ok_or_else(|| "tar entry padding overflow".to_string())?;
        if padded > 0 {
            let copied = io::copy(&mut decoder.by_ref().take(padded), &mut io::sink())
                .map_err(|error| format!("skip tar entry: {error}"))?;
            if copied < padded {
                return Err("tar archive is truncated".to_string());
            }
        }
    }

    Err(format!("release archive does not contain {binary}"))
}

/// Parses `checksums.txt` and returns the digest for `asset`.
pub fn checksum_for_asset(checksums: &str, asset: &str) -> Result<String, String> {
    for line in checksums.lines() {
        let mut parts = line.split_whitespace();
        let Some(digest) = parts.next() else {
            continue;
        };
        let Some(name) = parts.next() else {
            continue;
        };
        let name = name.trim_start_matches('*');
        if name == asset && digest.len() == 64 && digest.chars().all(|c| c.is_ascii_hexdigit()) {
            return Ok(digest.to_ascii_lowercase());
        }
    }
    Err(format!("checksums.txt has no entry for {asset}"))
}

/// Validates a GitHub `owner/repo` string.
pub fn validate_update_repo(repo: &str) -> Result<(), String> {
    let repo = repo.trim();
    if repo.is_empty() {
        return Err("update repository is empty".to_string());
    }
    let mut parts = repo.split('/');
    let (Some(owner), Some(name), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(format!(
            "invalid update repository {repo:?} (want owner/repo)"
        ));
    };
    let valid = |value: &str| {
        !value.is_empty()
            && value
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-'))
    };
    if !valid(owner) || !valid(name) {
        return Err(format!("invalid update repository {repo:?}"));
    }
    Ok(())
}

/// Validates a release tag.
pub fn validate_release_tag(tag: &str) -> Result<(), String> {
    let tag = tag.trim();
    if tag.is_empty() {
        return Err("release tag is empty".to_string());
    }
    if !tag
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '+' | '-'))
    {
        return Err(format!("invalid release tag {tag:?}"));
    }
    Ok(())
}

/// Reports whether `candidate` is a newer semantic version than `current`.
pub fn is_newer_version(candidate: &str, current: &str) -> bool {
    let Some(candidate) = parse_version(candidate) else {
        return false;
    };
    let Some(current) = parse_version(current) else {
        return false;
    };
    candidate > current
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Version {
    major: u64,
    minor: u64,
    patch: u64,
    prerelease: Option<String>,
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (&self.prerelease, &other.prerelease) {
                // A final release outranks any prerelease of the same core.
                (None, None) => std::cmp::Ordering::Equal,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (Some(_), None) => std::cmp::Ordering::Less,
                (Some(a), Some(b)) => a.cmp(b),
            })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

fn parse_version(raw: &str) -> Option<Version> {
    let raw = raw.trim().trim_start_matches('v');
    if raw.is_empty() || raw.eq_ignore_ascii_case("dev") {
        return None;
    }
    let (core, prerelease) = match raw.split_once('-') {
        Some((core, pre)) => (core, Some(pre.to_string())),
        None => (raw, None),
    };
    let core = core.split('+').next().unwrap_or(core);
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().unwrap_or("0").parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(Version {
        major,
        minor,
        patch,
        prerelease,
    })
}

/// Formats release notes, capped at `max_lines` (`0` means no cap).
pub fn format_release_notes(body: &str, max_lines: usize) -> String {
    let body = body.replace("\r\n", "\n").replace('\r', "\n");
    let mut cleaned: Vec<String> = Vec::new();
    let mut blank = false;
    for line in body.split('\n') {
        let line = line.trim_end();
        if line.trim().is_empty() {
            if cleaned.is_empty() || blank {
                continue;
            }
            blank = true;
            cleaned.push(String::new());
            continue;
        }
        blank = false;
        cleaned.push(line.to_string());
    }
    while cleaned.last().is_some_and(|line| line.is_empty()) {
        cleaned.pop();
    }
    let mut truncated = false;
    if max_lines > 0 && cleaned.len() > max_lines {
        cleaned.truncate(max_lines);
        while cleaned.last().is_some_and(|line| line.is_empty()) {
            cleaned.pop();
        }
        truncated = true;
    }
    if cleaned.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    for line in &cleaned {
        if line.is_empty() {
            out.push('\n');
        } else {
            out.push_str("  ");
            out.push_str(line);
            out.push('\n');
        }
    }
    if truncated {
        out.push_str("  ...\n");
    }
    out.trim_end_matches('\n').to_string()
}

fn print_release_notes(out: &mut dyn Write, tag: &str, body: &str) {
    let notes = format_release_notes(body, 16);
    if notes.is_empty() {
        return;
    }
    let _ = writeln!(out, "What's new in {tag}:\n{notes}");
}

fn mark_pending_changelog(env: &Env, tag: &str) {
    let _ = std::fs::create_dir_all(&env.config_dir);
    let _ = std::fs::write(
        env.config_dir.join("pending_changelog"),
        format!("{}\n", tag.trim()),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeTransport {
        responses: std::collections::BTreeMap<String, Vec<u8>>,
    }

    impl Transport for FakeTransport {
        fn get<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<Vec<u8>, String>> {
            let response = self.responses.get(url).cloned();
            Box::pin(async move { response.ok_or_else(|| format!("no fake response for {url}")) })
        }
    }

    fn fake(responses: &[(&str, &str)]) -> Arc<dyn Transport> {
        Arc::new(FakeTransport {
            responses: responses
                .iter()
                .map(|(url, body)| ((*url).to_string(), body.as_bytes().to_vec()))
                .collect(),
        })
    }

    #[test]
    fn repository_and_tag_validation_reject_traversal() {
        for bad in [
            "",
            "owner",
            "owner/repo/extra",
            "../owner/repo",
            "owner/repo?x",
        ] {
            assert!(validate_update_repo(bad).is_err(), "{bad}");
        }
        for good in ["owner/repo", "DeadLaurin/tern", "a_b.c-d/e_f.g"] {
            assert!(validate_update_repo(good).is_ok(), "{good}");
        }
        for bad in ["../v1", "v1/../../x", "v1?x=1", "v1 tag"] {
            assert!(validate_release_tag(bad).is_err(), "{bad}");
        }
        for good in ["v1.2.3", "v1.2.3-rc.1", "1.2.3+build"] {
            assert!(validate_release_tag(good).is_ok(), "{good}");
        }
    }

    #[test]
    fn semver_comparison_handles_prereleases_and_dev() {
        assert!(is_newer_version("v0.4.0", "v0.3.1"));
        assert!(!is_newer_version("v0.3.1", "v0.3.1"));
        assert!(!is_newer_version("v0.3.0", "v0.3.1"));
        assert!(!is_newer_version("v0.4.0", "dev"));
        assert!(is_newer_version("v1.0.0", "v1.0.0-rc.1"));
        assert!(!is_newer_version("v1.0.0-rc.1", "v1.0.0"));
    }

    #[test]
    fn release_notes_are_collapsed_and_capped() {
        let notes = format_release_notes("one\n\n\n\ntwo\nthree\nfour", 2);
        assert_eq!(notes, "  one\n  ...");
        assert_eq!(format_release_notes("\n \n", 16), "");
        assert_eq!(
            format_release_notes("single\r\nline", 16),
            "  single\n  line"
        );
    }

    #[test]
    fn checksum_lookup_parses_gnu_and_bsd_formats() {
        let digest = "a".repeat(64);
        let checksums = format!("{digest}  tern_1.2.3_linux_amd64.tar.gz\n{digest} *other\n");
        assert_eq!(
            checksum_for_asset(&checksums, "tern_1.2.3_linux_amd64.tar.gz").unwrap(),
            digest
        );
        assert!(checksum_for_asset(&checksums, "missing").is_err());
    }

    #[test]
    fn asset_names_use_the_release_layout() {
        assert_eq!(
            asset_name("v1.2.3", "linux", "amd64"),
            "tern_1.2.3_linux_amd64.tar.gz"
        );
        assert_eq!(
            asset_name("v1.2.3", "windows", "amd64"),
            "tern_1.2.3_windows_amd64.zip"
        );
    }

    #[tokio::test]
    async fn checksum_mismatch_leaves_the_target_untouched() {
        let root = tempfile::TempDir::new().unwrap();
        let target = root.path().join("tern");
        std::fs::write(&target, "old").unwrap();
        let api = "https://example.test/api";
        let download = "https://example.test/dl";
        let asset = asset_name("v1.2.3", "linux", "amd64");
        let checksums = format!("{}  {asset}\n", "0".repeat(64));
        let asset_url = format!("https://example.test/dl/o/r/releases/download/v1.2.3/{asset}");
        let transport = fake(&[
            (
                "https://example.test/api/repos/o/r/releases/latest",
                r#"{"tag_name":"v1.2.3","body":"notes"}"#,
            ),
            (
                "https://example.test/dl/o/r/releases/download/v1.2.3/checksums.txt",
                &checksums,
            ),
            (&asset_url, "not-the-binary"),
        ]);
        let options = UpdateOptions {
            repo: "o/r".into(),
            current_version: "v1.0.0".into(),
            os: "linux".into(),
            arch: "amd64".into(),
            api_base: api.into(),
            download_base: download.into(),
            target_path: Some(target.clone()),
            force: false,
            experimental: false,
            transport,
        };
        let error = perform_update(&options).await.unwrap_err();
        assert!(error.contains("checksum verification failed"), "{error}");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "old");
    }

    #[tokio::test]
    async fn already_up_to_date_does_not_download() {
        let transport = fake(&[(
            "https://example.test/api/repos/o/r/releases/latest",
            r#"{"tag_name":"v1.0.0"}"#,
        )]);
        let options = UpdateOptions {
            repo: "o/r".into(),
            current_version: "v1.0.0".into(),
            os: "linux".into(),
            arch: "amd64".into(),
            api_base: "https://example.test/api".into(),
            download_base: "https://example.test/dl".into(),
            target_path: None,
            force: false,
            experimental: false,
            transport,
        };
        let (tag, updated) = perform_update(&options).await.unwrap();
        assert_eq!(tag, "v1.0.0");
        assert!(!updated);
    }

    #[tokio::test]
    async fn experimental_channel_selects_latest_exp_prerelease_and_normalizes_platform() {
        assert_eq!(
            asset_name("exp-v0.8.1", "macos", "aarch64"),
            "tern_exp-v0.8.1_darwin_arm64.tar.gz"
        );
        assert_eq!(
            asset_name("exp-v0.8.1", "linux", "x86_64"),
            "tern_exp-v0.8.1_linux_amd64.tar.gz"
        );

        let transport = fake(&[(
            "https://example.test/api/repos/o/r/releases?per_page=30",
            r#"[
                {"tag_name":"v0.8.1","prerelease":false,"draft":false,"body":"stable"},
                {"tag_name":"exp-v0.8.1","prerelease":true,"draft":false,"body":"rust experimental"}
            ]"#,
        )]);
        let options = UpdateOptions {
            repo: "o/r".into(),
            current_version: "v0.8.1".into(),
            os: "macos".into(),
            arch: "aarch64".into(),
            api_base: "https://example.test/api".into(),
            download_base: "https://example.test/dl".into(),
            target_path: None,
            force: false,
            experimental: true,
            transport,
        };
        let (release, available) = check_for_update(&options).await.unwrap();
        assert_eq!(release.tag_name, "exp-v0.8.1");
        assert!(available);
        // Switching back from experimental to stable is also offered without --force.
        assert!(is_update_available("v0.8.1", "exp-v0.8.1", false));
        assert!(!is_update_available("exp-v0.8.1", "exp-v0.8.1", true));
    }

    fn build_test_zip(
        entry_name: &str,
        data: &[u8],
        deflate: bool,
        data_descriptor: bool,
    ) -> Vec<u8> {
        use flate2::Compression;
        use flate2::write::DeflateEncoder;

        let mut crc = Crc::new();
        crc.update(data);
        let crc_val = crc.sum();

        let payload = if deflate {
            let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
            enc.write_all(data).unwrap();
            enc.finish().unwrap()
        } else {
            data.to_vec()
        };
        let method: u16 = if deflate { 8 } else { 0 };
        let flags: u16 = if data_descriptor { 0x0008 } else { 0 };
        let name_bytes = entry_name.as_bytes();

        let mut out = Vec::new();
        // Local File Header
        out.extend_from_slice(&[0x50, 0x4b, 0x03, 0x04]);
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0u16.to_le_bytes()); // mod date
        if data_descriptor {
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
        } else {
            out.extend_from_slice(&crc_val.to_le_bytes());
            out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        }
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(&payload);
        if data_descriptor {
            out.extend_from_slice(&[0x50, 0x4b, 0x07, 0x08]);
            out.extend_from_slice(&crc_val.to_le_bytes());
            out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        }

        // Central Directory Header
        let cd_offset = out.len() as u32;
        out.extend_from_slice(&[0x50, 0x4b, 0x01, 0x02]);
        out.extend_from_slice(&20u16.to_le_bytes()); // version made by
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc_val.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(&0u16.to_le_bytes()); // comment len
        out.extend_from_slice(&0u16.to_le_bytes()); // disk start
        out.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        out.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        out.extend_from_slice(&0u32.to_le_bytes()); // local header offset
        out.extend_from_slice(name_bytes);
        let cd_size = out.len() as u32 - cd_offset;

        // End of Central Directory
        out.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    fn build_test_tar_gz(entry_name: &str, data: &[u8]) -> Vec<u8> {
        use flate2::Compression;
        use flate2::write::GzEncoder;

        let mut header = [0u8; 512];
        let name_bytes = entry_name.as_bytes();
        header[..name_bytes.len()].copy_from_slice(name_bytes);
        header[100..108].copy_from_slice(b"0000755\0");
        let size_octal = format!("{:011o}\0", data.len());
        header[124..136].copy_from_slice(size_octal.as_bytes());
        header[156] = b'0';
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        header[148..156].fill(b' ');
        let sum: u32 = header.iter().map(|&b| u32::from(b)).sum();
        let checksum = format!("{sum:06o}\0 ");
        header[148..156].copy_from_slice(checksum.as_bytes());

        let mut tar = Vec::new();
        tar.extend_from_slice(&header);
        tar.extend_from_slice(data);
        let pad = (512 - (data.len() % 512)) % 512;
        tar.resize(tar.len() + pad, 0);
        tar.resize(tar.len() + 1024, 0);

        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(&tar).unwrap();
        gz.finish().unwrap()
    }

    #[test]
    fn native_zip_and_tar_gz_extractors_work_without_external_tools() {
        let payload = b"MZ-fake-tern-windows-binary-payload-0123456789".repeat(32);

        // Deflate + Data Descriptor (matches PowerShell Compress-Archive / 7z).
        let deflated = build_test_zip("tern.exe", &payload, true, true);
        let extracted = extract_binary(&deflated, "tern_0.9.1_windows_amd64.zip", "tern.exe")
            .expect("extract deflated zip");
        assert_eq!(extracted, payload);

        // Store (uncompressed) zip.
        let stored = build_test_zip("./tern.exe", &payload, false, false);
        let extracted = extract_binary(&stored, "tern_0.9.1_windows_amd64.zip", "tern.exe")
            .expect("extract stored zip");
        assert_eq!(extracted, payload);

        // Zip-slip path is rejected.
        let evil = build_test_zip("../tern.exe", &payload, false, false);
        assert!(extract_binary(&evil, "tern_0.9.1_windows_amd64.zip", "tern.exe").is_err());

        // Corrupt payload is caught by the CRC-32 check.
        let mut bad_crc = stored.clone();
        bad_crc[50] ^= 0xff;
        let err = extract_binary(&bad_crc, "tern_0.9.1_windows_amd64.zip", "tern.exe")
            .expect_err("corrupt zip payload must fail CRC check");
        assert!(err.contains("CRC-32 mismatch"), "{err}");

        // Native tar.gz extraction.
        let tgz = build_test_tar_gz("./tern", &payload);
        let extracted =
            extract_binary(&tgz, "tern_0.9.1_linux_amd64.tar.gz", "tern").expect("extract tar.gz");
        assert_eq!(extracted, payload);
    }

    #[test]
    fn install_binary_replaces_existing_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let target = dir.path().join("tern.exe");
        std::fs::write(&target, b"old-binary").unwrap();
        install_binary(&target, b"new-binary").expect("install");
        assert_eq!(std::fs::read(&target).unwrap(), b"new-binary");
    }

    fn write_cache(dir: &Path, checked_at: u64, latest: &str) {
        let cache = serde_json::json!({ "checked_at": checked_at, "latest": latest });
        std::fs::write(
            dir.join(UPDATE_CHECK_CACHE_FILE),
            serde_json::to_vec(&cache).unwrap(),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn cached_update_check_handles_cache_hits_dev_builds_and_no_check() {
        let dir = tempfile::TempDir::new().unwrap();
        write_cache(dir.path(), unix_now(), "v99.0.0");
        assert_eq!(
            check_update_cached("v0.9.3", dir.path()).await,
            Some("v99.0.0".to_string())
        );

        write_cache(dir.path(), unix_now(), "v0.9.2");
        assert_eq!(check_update_cached("v0.9.3", dir.path()).await, None);

        write_cache(dir.path(), unix_now(), "v99.0.0");
        assert_eq!(check_update_cached("dev", dir.path()).await, None);
        assert_eq!(check_update_cached("", dir.path()).await, None);

        // SAFETY: this is the only test that touches this environment variable.
        unsafe {
            std::env::set_var("TERN_NO_UPDATE_CHECK", "1");
        }
        let result = check_update_cached("v0.9.3", dir.path()).await;
        unsafe {
            std::env::remove_var("TERN_NO_UPDATE_CHECK");
        }
        assert_eq!(result, None);
    }
}
