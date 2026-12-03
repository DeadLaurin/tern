//! Cloudflare Pages/Workers integration.
//!
//! Ported from Go's `internal/integrations/cloudflare.go`. The module detects
//! `wrangler.toml`, `wrangler.json`, or `wrangler.jsonc`, validates project
//! names before they reach a URL or command line, and can query the Cloudflare
//! REST API for the latest Pages deployment.
//!
//! `wrangler` is only trusted when it resolves to an absolute `PATH` entry that
//! is outside the workspace, so a repository cannot plant `node_modules/.bin`
//! and have it executed.

use std::ffi::OsStr;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde::{Deserialize, Serialize};
use tern_safepath::{is_contained, read_workspace_file_capped, resolve_workspace_path};

use crate::Error;
use crate::command::{find_on_path_in, run_command};

/// Timeout for a `wrangler deploy` invocation.
pub const CF_DEPLOY_TIMEOUT: Duration = Duration::from_secs(120);
/// Timeout for the Cloudflare REST API.
const CF_API_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum bytes read from a wrangler configuration file.
const MAX_CONFIG_BYTES: u64 = 1 << 20;

const CONFIG_CANDIDATES: [&str; 3] = ["wrangler.toml", "wrangler.json", "wrangler.jsonc"];

static TOML_NAME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?m)^\s*name\s*=\s*"([^"]+)""#).expect("valid wrangler name regex")
});
static TOML_PAGES_DIR_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?m)^\s*pages_build_output_dir\s*=\s*"([^"]+)""#)
        .expect("valid wrangler pages dir regex")
});
static PROJECT_NAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-zA-Z0-9_-]+$").expect("valid Cloudflare project name regex"));

/// The latest Cloudflare Pages/Workers deployment.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudflareDeploy {
    /// Deployment identifier.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
    /// Deployment URL.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub url: String,
    /// Deployment stage status.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub status: String,
    /// Deployment environment.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub environment: String,
    /// Creation timestamp.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub created_at: String,
}

/// Detected Cloudflare Pages/Workers configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudflareStatus {
    /// Whether a wrangler configuration file was found.
    pub detected: bool,
    /// `pages` or `workers`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub kind: String,
    /// Cloudflare project name.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub project_name: String,
    /// Configuration file name that matched.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub config_file: String,
    /// Pages build output directory.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pages_dir: String,
    /// Whether a trusted `wrangler` binary is on `PATH`.
    pub wrangler_available: bool,
    /// Latest deployment, when credentials allow a lookup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_deploy: Option<CloudflareDeploy>,
    /// Configuration validation error.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
}

#[derive(Debug, Default, Deserialize)]
struct WranglerJson {
    #[serde(default)]
    name: String,
    #[serde(default, rename = "pages_build_output_dir")]
    pages_build_output_dir: String,
}

#[derive(Debug, Default, Deserialize)]
struct ApiPayload {
    #[serde(default)]
    result: Vec<ApiDeployment>,
}

#[derive(Debug, Default, Deserialize)]
struct ApiDeployment {
    #[serde(default)]
    id: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    environment: String,
    #[serde(default)]
    created_on: String,
    #[serde(default)]
    latest_stage: ApiStage,
}

#[derive(Debug, Default, Deserialize)]
struct ApiStage {
    #[serde(default)]
    status: String,
}

/// Reports whether `name` is a safe Cloudflare project slug.
///
/// Names are interpolated into REST URLs and passed to `wrangler`, so anything
/// outside `[a-zA-Z0-9_-]` is rejected rather than escaped-and-hoped-for.
pub fn valid_cloudflare_project_name(name: &str) -> bool {
    PROJECT_NAME_RE.is_match(name)
}

/// Returns the absolute path of a trusted `wrangler` binary, if any.
pub fn find_wrangler(work_dir: impl AsRef<Path>) -> Option<PathBuf> {
    find_wrangler_with(work_dir.as_ref(), None)
}

fn find_wrangler_with(work_dir: &Path, search_path: Option<&OsStr>) -> Option<PathBuf> {
    let candidate = find_on_path_in("wrangler", search_path)?;
    if !candidate.is_absolute() {
        return None;
    }
    if !work_dir.as_os_str().is_empty() {
        match is_contained(work_dir, &candidate) {
            Ok(false) => {}
            // Err or containment: the binary is not trustworthy.
            _ => return None,
        }
    }
    Some(candidate)
}

/// Inspects `work_dir` for a wrangler configuration file and, when
/// `CLOUDFLARE_API_TOKEN` and `CLOUDFLARE_ACCOUNT_ID` are set, the latest Pages
/// deployment.
pub async fn detect_cloudflare(work_dir: impl AsRef<Path>) -> CloudflareStatus {
    let token = std::env::var("CLOUDFLARE_API_TOKEN").unwrap_or_default();
    let account_id = std::env::var("CLOUDFLARE_ACCOUNT_ID").unwrap_or_default();
    detect_cloudflare_with(work_dir.as_ref(), None, token.trim(), account_id.trim()).await
}

async fn detect_cloudflare_with(
    work_dir: &Path,
    search_path: Option<&OsStr>,
    api_token: &str,
    account_id: &str,
) -> CloudflareStatus {
    let mut status = CloudflareStatus::default();
    if work_dir.as_os_str().is_empty() || work_dir.to_string_lossy().trim().is_empty() {
        return status;
    }

    status.wrangler_available = find_wrangler_with(work_dir, search_path).is_some();

    for name in CONFIG_CANDIDATES {
        let Ok((data, _)) =
            read_workspace_file_capped(work_dir, name, MAX_CONFIG_BYTES, true, false)
        else {
            continue;
        };

        status.detected = true;
        status.config_file = name.to_string();
        let text = String::from_utf8_lossy(&data);

        if name.ends_with(".toml") {
            if let Some(capture) = TOML_NAME_RE.captures(&text)
                && let Some(value) = capture.get(1)
            {
                status.project_name = value.as_str().to_string();
            }
            if let Some(capture) = TOML_PAGES_DIR_RE.captures(&text)
                && let Some(value) = capture.get(1)
            {
                status.pages_dir = value.as_str().to_string();
            }
        } else {
            let cleaned = strip_json_comments(&text);
            if let Ok(config) = serde_json::from_str::<WranglerJson>(&cleaned) {
                status.project_name = config.name.trim().to_string();
                status.pages_dir = config.pages_build_output_dir.trim().to_string();
            }
        }

        status.kind = if status.pages_dir.is_empty() {
            "workers"
        } else {
            "pages"
        }
        .to_string();
        break;
    }

    if !status.detected {
        return status;
    }

    if !status.project_name.is_empty() && !valid_cloudflare_project_name(&status.project_name) {
        status.error = format!(
            "invalid Cloudflare project name {:?}: only [a-zA-Z0-9_-] are allowed",
            status.project_name
        );
        status.project_name.clear();
    }

    // When credentials and a Pages project are available, fetch the latest
    // deployment. Failures are non-fatal: detection still succeeds.
    if !api_token.is_empty()
        && !account_id.is_empty()
        && !status.project_name.is_empty()
        && status.kind == "pages"
        && let Ok(Some(deploy)) =
            fetch_latest_pages_deployment(account_id, api_token, &status.project_name).await
    {
        status.latest_deploy = Some(deploy);
    }

    status
}

/// Fetches the latest deployment for `project` from the Cloudflare REST API.
///
/// The project and account identifiers are validated first so they cannot alter
/// the request path.
pub async fn fetch_latest_pages_deployment(
    account_id: &str,
    token: &str,
    project: &str,
) -> Result<Option<CloudflareDeploy>, Error> {
    let project = project.trim();
    if !valid_cloudflare_project_name(project) {
        return Err(Error::InvalidProjectName {
            value: project.to_string(),
        });
    }

    let account_id = account_id.trim();
    if account_id.is_empty()
        || account_id
            .chars()
            .any(|character| matches!(character, '/' | '?' | '#') || character.is_whitespace())
    {
        return Err(Error::InvalidAccountId {
            value: account_id.to_string(),
        });
    }

    let url = format!(
        "https://api.cloudflare.com/client/v4/accounts/{}/pages/projects/{}/deployments?per_page=1",
        percent_encode_path(account_id),
        percent_encode_path(project)
    );

    let client = tern_provider::build_http_client(Some(CF_API_TIMEOUT))
        .map_err(|err| Error::Message(format!("cloudflare api client: {err}")))?;
    let response = client
        .get(url)
        .bearer_auth(token)
        .send()
        .await
        .map_err(|err| Error::Message(format!("cloudflare api: {err}")))?;

    let status = response.status().as_u16();
    if status != 200 {
        return Err(Error::CloudflareApi { status });
    }

    let body = response
        .text()
        .await
        .map_err(|err| Error::Message(format!("cloudflare api: {err}")))?;
    let payload: ApiPayload = serde_json::from_str(&body)?;
    let Some(deploy) = payload.result.into_iter().next() else {
        return Ok(None);
    };

    Ok(Some(CloudflareDeploy {
        id: deploy.id,
        url: deploy.url,
        status: deploy.latest_stage.status,
        environment: deploy.environment,
        created_at: deploy.created_on,
    }))
}

fn percent_encode_path(segment: &str) -> String {
    let mut encoded = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                encoded.push(byte as char);
            }
            _ => {
                let _ = write!(encoded, "%{byte:02X}");
            }
        }
    }
    encoded
}

/// Deploys the detected Cloudflare Pages or Workers project with `wrangler`.
pub async fn deploy_cloudflare(work_dir: impl AsRef<Path>) -> Result<String, Error> {
    deploy_cloudflare_with(work_dir.as_ref(), None).await
}

async fn deploy_cloudflare_with(
    work_dir: &Path,
    search_path: Option<&OsStr>,
) -> Result<String, Error> {
    // Deployment only needs the detected config; skip the optional REST lookup.
    let status = detect_cloudflare_with(work_dir, search_path, "", "").await;
    if !status.detected {
        return Err(Error::NoWranglerConfig);
    }
    if !status.error.is_empty() {
        return Err(Error::Message(status.error));
    }

    let wrangler = find_wrangler_with(work_dir, search_path).ok_or(Error::WranglerNotFound)?;

    let mut args: Vec<String> = Vec::new();
    if status.kind == "pages" && !status.pages_dir.is_empty() {
        if status.pages_dir.starts_with('-') {
            return Err(Error::InvalidPagesDirLeadingDash {
                value: status.pages_dir.clone(),
            });
        }
        let resolved = resolve_workspace_path(work_dir, &status.pages_dir).map_err(|source| {
            Error::InvalidPagesDir {
                value: status.pages_dir.clone(),
                source,
            }
        })?;

        args.push("pages".to_string());
        args.push("deploy".to_string());
        if !status.project_name.is_empty() {
            // Single-token flag form avoids splitting/injecting options.
            args.push(format!("--project-name={}", status.project_name));
        }
        args.push("--".to_string());
        args.push(resolved.to_string_lossy().into_owned());
    } else {
        args.push("deploy".to_string());
    }

    let output = run_command(work_dir, &wrangler, args, CF_DEPLOY_TIMEOUT).await?;
    Ok(if output.is_empty() {
        "Cloudflare deployment succeeded.".to_string()
    } else {
        output
    })
}

/// Builds a compact, human-readable report for `/cf`.
pub fn format_cloudflare_summary(status: &CloudflareStatus) -> String {
    if !status.detected {
        return "No Cloudflare project detected (add wrangler.toml, wrangler.json, or wrangler.jsonc)."
            .to_string();
    }

    let name = if status.project_name.is_empty() {
        "(unnamed)"
    } else {
        status.project_name.as_str()
    };
    let mut output = format!(
        "Cloudflare {}: {} ({})",
        status.kind, name, status.config_file
    );
    if !status.pages_dir.is_empty() {
        let _ = write!(output, "\nOutput dir: {}", status.pages_dir);
    }
    if status.wrangler_available {
        output.push_str("\nCLI: wrangler available");
    } else {
        output.push_str("\nCLI: wrangler not on PATH (install with: npm i -g wrangler)");
    }
    if let Some(deploy) = &status.latest_deploy {
        let _ = write!(
            output,
            "\nLatest deploy: {} ({})",
            deploy.status, deploy.url
        );
    }
    output
}

/// Strips `//` and `/* */` comments from JSONC while keeping strings intact.
pub fn strip_json_comments(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut output: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut in_string = false;
    let mut escaped = false;
    let mut index = 0;

    while index < bytes.len() {
        let byte = bytes[index];

        if in_string {
            output.push(byte);
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            index += 1;
            continue;
        }

        if byte == b'"' {
            in_string = true;
            output.push(byte);
            index += 1;
            continue;
        }

        if byte == b'/' && index + 1 < bytes.len() {
            if bytes[index + 1] == b'/' {
                while index < bytes.len() && bytes[index] != b'\n' {
                    index += 1;
                }
                if index < bytes.len() {
                    output.push(b'\n');
                    index += 1;
                }
                continue;
            }
            if bytes[index + 1] == b'*' {
                index += 2;
                while index + 1 < bytes.len() && !(bytes[index] == b'*' && bytes[index + 1] == b'/')
                {
                    index += 1;
                }
                index = (index + 2).min(bytes.len());
                continue;
            }
        }

        output.push(byte);
        index += 1;
    }

    String::from_utf8_lossy(&output).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    use tempfile::TempDir;

    fn write(work_dir: &Path, name: &str, data: &str) {
        fs::write(work_dir.join(name), data).unwrap();
    }

    #[tokio::test]
    async fn detects_wrangler_configs() {
        let empty = TempDir::new().unwrap();
        assert!(
            !detect_cloudflare_with(empty.path(), None, "", "")
                .await
                .detected
        );

        let pages = TempDir::new().unwrap();
        write(
            pages.path(),
            "wrangler.toml",
            "name = \"tern-site\"\npages_build_output_dir = \"docs\"\n",
        );
        let status = detect_cloudflare_with(pages.path(), None, "", "").await;
        assert!(status.detected);
        assert_eq!(status.kind, "pages");
        assert_eq!(status.project_name, "tern-site");
        assert_eq!(status.pages_dir, "docs");

        let workers = TempDir::new().unwrap();
        write(
            workers.path(),
            "wrangler.jsonc",
            "{\n  // worker config\n  \"name\": \"tern-worker\",\n  \"main\": \"src/index.ts\"\n}\n",
        );
        let status = detect_cloudflare_with(workers.path(), None, "", "").await;
        assert!(status.detected);
        assert_eq!(status.kind, "workers");
        assert_eq!(status.project_name, "tern-worker");
    }

    #[tokio::test]
    async fn rejects_unsafe_project_name() {
        let dir = TempDir::new().unwrap();
        write(
            dir.path(),
            "wrangler.toml",
            "name = \"../evil/name\"\npages_build_output_dir = \"docs\"\n",
        );

        let status = detect_cloudflare_with(dir.path(), None, "", "").await;
        assert_eq!(status.project_name, "");
        assert!(!status.error.is_empty());

        assert!(
            fetch_latest_pages_deployment("acct", "token", "../evil")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn rejects_unsafe_account_ids() {
        assert!(
            fetch_latest_pages_deployment("acct/../x", "token", "tern-site")
                .await
                .is_err()
        );
        assert!(
            fetch_latest_pages_deployment("", "token", "tern-site")
                .await
                .is_err()
        );
    }

    #[cfg(unix)]
    fn install_fake_wrangler() -> TempDir {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().unwrap();
        let script = dir.path().join("wrangler");
        fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
        let mut permissions = fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&script, permissions).unwrap();
        dir
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn deploy_rejects_unsafe_output_directory() {
        let wrangler = install_fake_wrangler();
        let dir = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();

        write(
            dir.path(),
            "wrangler.toml",
            "name = \"tern-site\"\npages_build_output_dir = \"../outside\"\n",
        );
        assert!(
            deploy_cloudflare_with(dir.path(), Some(wrangler.path().as_os_str()))
                .await
                .is_err()
        );

        // A symlinked output directory that escapes the workspace must fail.
        std::os::unix::fs::symlink(outside.path(), dir.path().join("pages")).unwrap();
        write(
            dir.path(),
            "wrangler.toml",
            "name = \"tern-site\"\npages_build_output_dir = \"pages\"\n",
        );
        assert!(
            deploy_cloudflare_with(dir.path(), Some(wrangler.path().as_os_str()))
                .await
                .is_err()
        );

        // A leading '-' could be parsed as a wrangler option.
        write(
            dir.path(),
            "wrangler.toml",
            "name = \"tern-site\"\npages_build_output_dir = \"-oops\"\n",
        );
        assert!(
            deploy_cloudflare_with(dir.path(), Some(wrangler.path().as_os_str()))
                .await
                .is_err()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn deploy_requires_wrangler() {
        let empty = TempDir::new().unwrap();
        let dir = TempDir::new().unwrap();
        write(
            dir.path(),
            "wrangler.toml",
            "name = \"tern-site\"\npages_build_output_dir = \"docs\"\n",
        );

        let err = deploy_cloudflare_with(dir.path(), Some(empty.path().as_os_str()))
            .await
            .unwrap_err();
        let message = err.to_string();
        assert!(message.contains("wrangler CLI not found"), "{message}");
        assert!(!message.contains("npx"), "{message}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn deploy_runs_trusted_wrangler() {
        let wrangler = install_fake_wrangler();
        let dir = TempDir::new().unwrap();
        fs::create_dir(dir.path().join("docs")).unwrap();
        write(
            dir.path(),
            "wrangler.toml",
            "name = \"tern-site\"\npages_build_output_dir = \"docs\"\n",
        );

        let output = deploy_cloudflare_with(dir.path(), Some(wrangler.path().as_os_str()))
            .await
            .unwrap();
        assert_eq!(output, "Cloudflare deployment succeeded.");
    }

    #[test]
    fn strips_json_comments_without_touching_strings() {
        let source = r#"{
  // line comment
  "url": "https://example.test/a//b",
  /* block comment */
  "name": "tern"
}"#;
        let stripped = strip_json_comments(source);
        let value: serde_json::Value = serde_json::from_str(&stripped).unwrap();
        assert_eq!(value["url"], "https://example.test/a//b");
        assert_eq!(value["name"], "tern");
    }

    #[test]
    fn formats_detected_status() {
        let status = CloudflareStatus {
            detected: true,
            kind: "pages".to_string(),
            project_name: "tern-site".to_string(),
            config_file: "wrangler.toml".to_string(),
            pages_dir: "docs".to_string(),
            wrangler_available: true,
            latest_deploy: Some(CloudflareDeploy {
                status: "success".to_string(),
                url: "https://tern.pages.dev".to_string(),
                ..CloudflareDeploy::default()
            }),
            error: String::new(),
        };
        let summary = format_cloudflare_summary(&status);
        assert!(summary.contains("Cloudflare pages: tern-site (wrangler.toml)"));
        assert!(summary.contains("Output dir: docs"));
        assert!(summary.contains("CLI: wrangler available"));
        assert!(summary.contains("Latest deploy: success (https://tern.pages.dev)"));
    }
}
