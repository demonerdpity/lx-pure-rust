// GitHub Releases update checker, SHA-256 verified downloader, and installer launcher.

use anyhow::{Context, Result, bail};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;
use url::Url;

pub const REPO_OWNER: &str = "demonerdpity";
pub const REPO_NAME: &str = "lx-pure-rust";
// Dedicated Rust release channel: demonerdpity/lx-pure-rust.
const CHANNEL_ENABLED: bool = true;
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

const USER_AGENT: &str = "LXPureRust";
const MAX_INSTALLER_BYTES: u64 = 512 * 1024 * 1024;
const MAX_METADATA_BYTES: usize = 1_000_000;
const CHECKSUMS_FILE_NAME: &str = "SHA256SUMS.txt";
const MAX_CHECKSUMS_BYTES: usize = 64 * 1024;
const MAX_REDIRECTS: u32 = 5;
const REDIRECT_CODES: [u16; 5] = [301, 302, 303, 307, 308];
const OFFICIAL_ASSET_HOSTS: [&str; 3] = [
    "release-assets.githubusercontent.com",
    "objects.githubusercontent.com",
    "github-production-release-asset-2e65be.s3.amazonaws.com",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInstaller {
    pub tag: String,
    pub name: String,
    pub url: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheckResult {
    Current {
        current: String,
    },
    Available {
        tag: String,
        page_url: String,
        installer: ReleaseInstaller,
    },
    AssetsPending {
        tag: String,
        page_url: String,
        detail: String,
    },
    Unavailable(String),
}

pub fn parse_semver(raw: &str) -> Option<(u32, u32, u32)> {
    let trimmed = raw.strip_prefix(['v', 'V']).unwrap_or(raw);
    let mut parts = trimmed.split('.');
    let major = parse_semver_part(parts.next()?)?;
    let minor = parse_semver_part(parts.next()?)?;
    let patch = parse_semver_part(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

fn parse_semver_part(part: &str) -> Option<u32> {
    if part.is_empty() || part.len() > 5 || !part.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    part.parse().ok()
}

fn setup_installer_names(tag: &str) -> Option<[String; 1]> {
    let (major, minor, patch) = parse_semver(tag)?;
    let version = format!("{major}.{minor}.{patch}");
    Some([
        format!("LXPureRust-{version}-Setup.exe"),
    ])
}

fn is_setup_installer_name(tag: &str, name: &str) -> bool {
    setup_installer_names(tag).is_some_and(|names| names.iter().any(|candidate| candidate == name))
}

fn official_release_page(tag: &str) -> Option<String> {
    parse_semver(tag)?;
    Some(format!("https://github.com/{REPO_OWNER}/{REPO_NAME}/releases/tag/{tag}"))
}

pub fn is_official_release_file_url(tag: &str, filename: &str, url: &str) -> bool {
    let Ok(parsed) = Url::parse(url) else {
        return false;
    };
    parsed.scheme() == "https"
        && parsed.port_or_known_default() == Some(443)
        && parsed.host_str() == Some("github.com")
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.query().is_none()
        && parsed.fragment().is_none()
        && parsed.path() == format!("/{REPO_OWNER}/{REPO_NAME}/releases/download/{tag}/{filename}")
}

pub fn is_official_installer_url(tag: &str, name: &str, url: &str) -> bool {
    is_setup_installer_name(tag, name) && is_official_release_file_url(tag, name, url)
}

pub fn is_allowed_asset_redirect(url: &str) -> bool {
    let Ok(parsed) = Url::parse(url) else {
        return false;
    };
    if parsed.scheme() != "https"
        || parsed.port_or_known_default() != Some(443)
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return false;
    }
    match parsed.host_str() {
        Some("github.com") => parsed.query().is_none() && parsed.fragment().is_none(),
        Some(host) if OFFICIAL_ASSET_HOSTS.contains(&host) => parsed.fragment().is_none(),
        _ => false,
    }
}

fn parse_sha256_digest(raw: Option<&str>) -> Option<String> {
    let hex = raw?.strip_prefix("sha256:")?;
    is_valid_sha256_hex(hex).then(|| hex.to_ascii_lowercase())
}

fn is_valid_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn resolve_asset_redirect(
    current_url: &str,
    location: &str,
    tag: &str,
    name: &str,
) -> Option<String> {
    let base = Url::parse(current_url).ok()?;
    let target = base.join(location).ok()?;
    if !is_allowed_asset_redirect(target.as_str()) {
        return None;
    }
    if target.host_str() == Some("github.com")
        && !is_official_installer_url(tag, name, target.as_str())
    {
        return None;
    }
    Some(target.to_string())
}

fn resolve_release_file_redirect(
    current_url: &str,
    location: &str,
    tag: &str,
    filename: &str,
) -> Option<String> {
    let base = Url::parse(current_url).ok()?;
    let target = base.join(location).ok()?;
    if !is_allowed_asset_redirect(target.as_str()) {
        return None;
    }
    if target.host_str() == Some("github.com")
        && !is_official_release_file_url(tag, filename, target.as_str())
    {
        return None;
    }
    Some(target.to_string())
}

fn extract_tag_from_latest_redirect(base_url: &str, location: &str) -> Option<String> {
    let base = Url::parse(base_url).ok()?;
    let target = base.join(location).ok()?;
    if target.scheme() != "https"
        || target.port_or_known_default() != Some(443)
        || target.host_str() != Some("github.com")
        || !target.username().is_empty()
        || target.password().is_some()
        || target.query().is_some()
        || target.fragment().is_some()
    {
        return None;
    }
    let prefix = format!("/{REPO_OWNER}/{REPO_NAME}/releases/tag/");
    let tag = target.path().strip_prefix(&prefix)?;
    if tag.contains('/') || parse_semver(tag).is_none() {
        return None;
    }
    Some(tag.to_string())
}

fn parse_sha256sums(body: &str, expected_filename: &str) -> Option<String> {
    let body = body.strip_prefix('\u{feff}').unwrap_or(body);
    for line in body.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some((hash, rest)) = line.split_once(char::is_whitespace) else {
            continue;
        };
        let rest = rest.trim();
        let filename = rest.strip_prefix('*').unwrap_or(rest).trim();
        if filename == expected_filename && is_valid_sha256_hex(hash) {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

fn is_valid_installer_metadata(installer: &ReleaseInstaller) -> bool {
    is_official_installer_url(&installer.tag, &installer.name, &installer.url)
        && (1..=MAX_INSTALLER_BYTES).contains(&installer.size)
        && is_valid_sha256_hex(&installer.sha256)
}

fn evaluate_release(current_version: &str, body: &str) -> UpdateCheckResult {
    let Some(local) = parse_semver(current_version) else {
        return UpdateCheckResult::Unavailable("当前版本号无法识别。".to_string());
    };
    let anomalous = || {
        UpdateCheckResult::Unavailable(
            "GitHub 返回的发布信息异常，请前往官方发布页查看。".to_string(),
        )
    };
    let Ok(map) = serde_json::from_str::<Value>(body) else {
        return anomalous();
    };
    let Some(object) = map.as_object() else {
        return anomalous();
    };
    if object.get("draft").and_then(Value::as_bool) != Some(false)
        || object.get("prerelease").and_then(Value::as_bool) != Some(false)
    {
        return UpdateCheckResult::Unavailable("当前没有公开的正式版本。".to_string());
    }
    let Some(tag) = object
        .get("tag_name")
        .and_then(Value::as_str)
        .filter(|tag| parse_semver(tag).is_some())
    else {
        return anomalous();
    };
    let Some(page_url) = official_release_page(tag) else {
        return anomalous();
    };
    if object.get("html_url").and_then(Value::as_str) != Some(page_url.as_str()) {
        return anomalous();
    }
    let Some(remote) = parse_semver(tag) else {
        return anomalous();
    };
    if remote <= local {
        return UpdateCheckResult::Current {
            current: format!("{}.{}.{}", local.0, local.1, local.2),
        };
    }

    let assets = object
        .get("assets")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let setup_names = setup_installer_names(tag).unwrap_or_default();
    let matching: Vec<&Value> = assets
        .iter()
        .filter(|asset| {
            asset
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| setup_names.iter().any(|candidate| candidate == name))
        })
        .collect();
    if matching.is_empty() {
        return UpdateCheckResult::AssetsPending {
            tag: tag.to_string(),
            page_url,
            detail: "新版本已发布，但安装包尚未上传完成。请稍后重试，或打开官方发布页手动查看。"
                .to_string(),
        };
    }
    let official: Vec<&Value> = matching
        .into_iter()
        .filter(|asset| {
            let name = asset.get("name").and_then(Value::as_str).unwrap_or("");
            let url = asset
                .get("browser_download_url")
                .and_then(Value::as_str)
                .unwrap_or("");
            is_official_installer_url(tag, name, url)
        })
        .collect();
    if official.is_empty() {
        return UpdateCheckResult::AssetsPending {
            tag: tag.to_string(),
            page_url,
            detail: "安装包下载地址未通过 GitHub 官方校验，已禁用直接下载。请打开官方发布页手动下载。"
                .to_string(),
        };
    }
    let Some((name, url, sha256, size_value)) = official.iter().find_map(|asset| {
        let name = asset.get("name").and_then(Value::as_str)?;
        let url = asset.get("browser_download_url").and_then(Value::as_str)?;
        let sha256 = parse_sha256_digest(asset.get("digest").and_then(Value::as_str))?;
        Some((
            name.to_string(),
            url.to_string(),
            sha256,
            asset.get("size").and_then(Value::as_u64),
        ))
    }) else {
        return UpdateCheckResult::AssetsPending {
            tag: tag.to_string(),
            page_url,
            detail: "GitHub 未提供该安装包的可信 SHA-256 摘要，已禁用直接下载。请打开官方发布页手动下载。"
                .to_string(),
        };
    };
    let size = size_value.filter(|size| (1..=MAX_INSTALLER_BYTES).contains(size));
    let Some(size) = size else {
        return UpdateCheckResult::AssetsPending {
            tag: tag.to_string(),
            page_url,
            detail: "官方安装包大小异常或超过限制，已禁用直接下载。请打开官方发布页手动下载。"
                .to_string(),
        };
    };
    UpdateCheckResult::Available {
        tag: tag.to_string(),
        page_url,
        installer: ReleaseInstaller {
            tag: tag.to_string(),
            name,
            url,
            size,
            sha256,
        },
    }
}

pub fn check_latest_release(current_version: &str) -> UpdateCheckResult {
    if parse_semver(current_version).is_none() {
        return UpdateCheckResult::Unavailable("当前版本号无法识别。".to_string());
    }
    if !CHANNEL_ENABLED {
        return UpdateCheckResult::Unavailable("Rust 版尚未配置独立发布通道，在线更新已停用。".into());
    }
    let unavailable_anomalous = || {
        UpdateCheckResult::Unavailable(
            "GitHub 返回的发布信息异常，请前往官方发布页查看。".to_string(),
        )
    };
    let client = match reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(20))
        .user_agent(USER_AGENT)
        .build()
    {
        Ok(client) => client,
        Err(_) => return unavailable_anomalous(),
    };
    let url = format!("https://api.github.com/repos/{REPO_OWNER}/{REPO_NAME}/releases/latest");
    let response = match client
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .send()
    {
        Ok(response) => response,
        Err(_) => {
            return UpdateCheckResult::Unavailable(
                "无法连接 GitHub，请检查网络或代理设置后重试。".to_string(),
            );
        }
    };
    match response.status().as_u16() {
        200 => {}
        403 | 429 => {
            return check_latest_release_via_web_fallback(&client, current_version);
        }
        404 => {
            return UpdateCheckResult::Unavailable("当前没有公开的正式版本。".to_string());
        }
        500..=599 => {
            return UpdateCheckResult::Unavailable(
                "GitHub 服务暂时不可用，请稍后重试。".to_string(),
            );
        }
        _ => return unavailable_anomalous(),
    }
    let mut body = Vec::new();
    if response
        .take((MAX_METADATA_BYTES + 1) as u64)
        .read_to_end(&mut body)
        .is_err()
        || body.len() > MAX_METADATA_BYTES
    {
        return unavailable_anomalous();
    }
    let Ok(text) = String::from_utf8(body) else {
        return unavailable_anomalous();
    };
    evaluate_release(current_version, &text)
}

fn check_latest_release_via_web_fallback(
    client: &reqwest::blocking::Client,
    current_version: &str,
) -> UpdateCheckResult {
    check_web_fallback_with_policy(client, current_version, |url| url.to_string())
}

fn check_web_fallback_with_policy<F>(
    client: &reqwest::blocking::Client,
    current_version: &str,
    to_wire: F,
) -> UpdateCheckResult
where
    F: Fn(&str) -> String,
{
    let rate_limited = || {
        UpdateCheckResult::Unavailable(
            "GitHub 查询受到限流，请稍后重试，或打开官方发布页手动下载。".to_string(),
        )
    };
    let Some(local) = parse_semver(current_version) else {
        return UpdateCheckResult::Unavailable("当前版本号无法识别。".to_string());
    };
    let latest_url = format!("https://github.com/{REPO_OWNER}/{REPO_NAME}/releases/latest");
    let Ok(response) = client.head(to_wire(&latest_url)).send() else {
        return rate_limited();
    };
    if !REDIRECT_CODES.contains(&response.status().as_u16()) {
        return rate_limited();
    }
    let Some(location) = response
        .headers()
        .get(reqwest::header::LOCATION)
        .and_then(|value| value.to_str().ok())
    else {
        return rate_limited();
    };
    let Some(tag) = extract_tag_from_latest_redirect(&latest_url, location) else {
        return rate_limited();
    };
    let Some(remote) = parse_semver(&tag) else {
        return rate_limited();
    };
    if remote <= local {
        return UpdateCheckResult::Current {
            current: format!("{}.{}.{}", local.0, local.1, local.2),
        };
    }
    let Some(page_url) = official_release_page(&tag) else {
        return rate_limited();
    };
    let Some(name) = setup_installer_names(&tag).map(|names| names[0].clone()) else {
        return rate_limited();
    };
    let release_download =
        format!("https://github.com/{REPO_OWNER}/{REPO_NAME}/releases/download/{tag}");
    let checksums_url = format!("{release_download}/{CHECKSUMS_FILE_NAME}");
    let Some(sha256) = (|| -> Option<String> {
        let mut current_url = checksums_url;
        let mut redirects = 0u32;
        let response = loop {
            let response = client.get(to_wire(&current_url)).send().ok()?;
            let status = response.status();
            if REDIRECT_CODES.contains(&status.as_u16()) {
                redirects += 1;
                if redirects > MAX_REDIRECTS {
                    return None;
                }
                let location = response
                    .headers()
                    .get(reqwest::header::LOCATION)?
                    .to_str()
                    .ok()?;
                current_url = resolve_release_file_redirect(
                    &current_url,
                    location,
                    &tag,
                    CHECKSUMS_FILE_NAME,
                )?;
                continue;
            }
            if status != reqwest::StatusCode::OK {
                return None;
            }
            break response;
        };
        let mut body = Vec::new();
        response
            .take((MAX_CHECKSUMS_BYTES + 1) as u64)
            .read_to_end(&mut body)
            .ok()?;
        if body.len() > MAX_CHECKSUMS_BYTES {
            return None;
        }
        parse_sha256sums(&String::from_utf8(body).ok()?, &name)
    })() else {
        return UpdateCheckResult::AssetsPending {
            tag,
            page_url,
            detail: "已检测到新版本，但 GitHub API 限流且未找到官方 SHA-256 校验文件，已禁用直接下载。请打开官方发布页手动下载。".to_string(),
        };
    };
    let installer_url = format!("{release_download}/{name}");
    let Some(size) = (|| -> Option<u64> {
        let mut current_url = installer_url.clone();
        let mut redirects = 0u32;
        let response = loop {
            let response = client.head(to_wire(&current_url)).send().ok()?;
            let status = response.status();
            if REDIRECT_CODES.contains(&status.as_u16()) {
                redirects += 1;
                if redirects > MAX_REDIRECTS {
                    return None;
                }
                let location = response
                    .headers()
                    .get(reqwest::header::LOCATION)?
                    .to_str()
                    .ok()?;
                current_url = resolve_asset_redirect(&current_url, location, &tag, &name)?;
                continue;
            }
            if status != reqwest::StatusCode::OK {
                return None;
            }
            break response;
        };
        let size = response
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)?
            .to_str()
            .ok()?
            .trim()
            .parse::<u64>()
            .ok()?;
        (1..=MAX_INSTALLER_BYTES).contains(&size).then_some(size)
    })() else {
        return UpdateCheckResult::AssetsPending {
            tag,
            page_url,
            detail: "已检测到新版本，但无法获取安装包大小信息。请稍后重试，或打开官方发布页手动下载。".to_string(),
        };
    };
    let installer = ReleaseInstaller {
        tag: tag.clone(),
        name,
        url: installer_url,
        size,
        sha256,
    };
    if !is_valid_installer_metadata(&installer) {
        return UpdateCheckResult::AssetsPending {
            tag,
            page_url,
            detail: "已检测到新版本，但无法获取安装包大小信息。请稍后重试，或打开官方发布页手动下载。".to_string(),
        };
    }
    UpdateCheckResult::Available {
        tag,
        page_url,
        installer,
    }
}

pub fn download_and_verify_installer<F>(
    installer: &ReleaseInstaller,
    target_dir: &Path,
    on_progress: F,
) -> Result<PathBuf>
where
    F: FnMut(u64, u64),
{
    if !is_valid_installer_metadata(installer) {
        bail!("安装包信息无效，已拒绝下载。");
    }
    if !CHANNEL_ENABLED { bail!("Rust 更新通道未启用"); }
    download_with_policy(installer, target_dir, on_progress, |current, location| {
        resolve_asset_redirect(current, location, &installer.tag, &installer.name)
    })
}

fn download_with_policy<F, R>(
    installer: &ReleaseInstaller,
    target_dir: &Path,
    mut on_progress: F,
    resolve_redirect: R,
) -> Result<PathBuf>
where
    F: FnMut(u64, u64),
    R: Fn(&str, &str) -> Option<String>,
{
    std::fs::create_dir_all(target_dir)
        .with_context(|| format!("create download dir {}", target_dir.display()))?;
    let part_path = target_dir.join(format!("{}.part", installer.name));
    let target_path = target_dir.join(&installer.name);

    let result = (|| -> Result<PathBuf> {
        let client = reqwest::blocking::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(15))
            .user_agent("LXPureRustUpdate")
            .no_gzip()
            .no_deflate()
            .build()
            .context("无法创建下载客户端。")?;
        let mut current_url = installer.url.clone();
        let mut redirects = 0u32;
        let mut response = loop {
            let response = client
                .get(&current_url)
                .send()
                .map_err(|err| anyhow::anyhow!("无法连接下载服务器：{err}"))?;
            let status = response.status();
            if REDIRECT_CODES.contains(&status.as_u16()) {
                redirects += 1;
                if redirects > MAX_REDIRECTS {
                    bail!("更新下载跳转次数过多。");
                }
                let location = response
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|value| value.to_str().ok())
                    .context("更新下载缺少跳转地址。")?;
                current_url = resolve_redirect(&current_url, location)
                    .context("更新下载跳转地址未通过 GitHub 官方校验。")?;
                continue;
            }
            if status != reqwest::StatusCode::OK {
                bail!("下载失败（HTTP {}）。", status.as_u16());
            }
            break response;
        };
        if let Some(length) = response.content_length() {
            if length != installer.size {
                bail!("安装包大小与官方信息不一致。");
            }
        }
        let _ = std::fs::remove_file(&part_path);
        let mut file = std::fs::File::create(&part_path)
            .with_context(|| format!("create {}", part_path.display()))?;
        let mut hasher = Sha256::new();
        let mut total = 0u64;
        let mut buffer = vec![0u8; 64 * 1024];
        loop {
            let read = response
                .read(&mut buffer)
                .context("读取安装包失败。")?;
            if read == 0 {
                break;
            }
            total += read as u64;
            if total > installer.size || total > MAX_INSTALLER_BYTES {
                bail!("安装包大小超过官方信息限制。");
            }
            hasher.update(&buffer[..read]);
            file.write_all(&buffer[..read]).context("写入安装包失败。")?;
            on_progress(total, installer.size);
        }
        file.flush().context("写入安装包失败。")?;
        drop(file);
        if total != installer.size {
            bail!("安装包大小与官方信息不一致。");
        }
        let actual_sha = hex_lower(&hasher.finalize());
        if !actual_sha.eq_ignore_ascii_case(&installer.sha256) {
            bail!("安装包 SHA-256 校验失败。");
        }
        std::fs::rename(&part_path, &target_path)
            .with_context(|| format!("replace {}", target_path.display()))?;
        Ok(target_path.clone())
    })();

    if result.is_err() {
        let _ = std::fs::remove_file(&part_path);
        let _ = std::fs::remove_file(&target_path);
    }
    result
}

fn validate_release_page_url(url: &str) -> Result<()> {
    let parsed = Url::parse(url).context("发布页地址无效。")?;
    let releases_path = format!("/{REPO_OWNER}/{REPO_NAME}/releases");
    let valid = parsed.scheme() == "https"
        && parsed.port_or_known_default() == Some(443)
        && parsed.host_str() == Some("github.com")
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.query().is_none()
        && parsed.fragment().is_none()
        && (parsed.path() == releases_path
            || parsed.path().starts_with(&format!("{releases_path}/")));
    if !valid {
        bail!("仅允许打开 GitHub 官方发布页。");
    }
    Ok(())
}

pub fn open_release_page(url: &str) -> Result<()> {
    if !CHANNEL_ENABLED { bail!("Rust 更新通道未启用"); }
    validate_release_page_url(url)?;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let verb: Vec<u16> = "open".encode_utf16().chain(Some(0)).collect();
    let target: Vec<u16> = url.encode_utf16().chain(Some(0)).collect();
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if result as isize <= 32 {
        bail!("无法打开浏览器。");
    }
    Ok(())
}

pub fn launch_installer(path: &Path) -> Result<()> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    let valid = name.strip_prefix("LXPureRust-").and_then(|s| s.strip_suffix("-Setup.exe"))
        .is_some_and(|tag| is_setup_installer_name(tag, name));
    if !CHANNEL_ENABLED || !valid || !path.is_file() {
        bail!("安装包文件无效，未启动安装程序。");
    }
    let mut command = std::process::Command::new(path);
    if let Some(parent) = path.parent() {
        command.current_dir(parent);
    }
    command.spawn().context("无法启动安装程序。")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lx_pure_rust_updater_{label}_{}_{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn spawn_http_server(responses: Vec<Vec<u8>>) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = thread::spawn(move || {
            for response in responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut buf = Vec::new();
                let mut chunk = [0u8; 1024];
                loop {
                    let Ok(read) = stream.read(&mut chunk) else {
                        break;
                    };
                    if read == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..read]);
                    if buf.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                let _ = stream.write_all(&response);
                let _ = stream.flush();
            }
        });
        (format!("http://127.0.0.1:{port}"), handle)
    }

    fn ok_response(body: &[u8]) -> Vec<u8> {
        let mut response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        response.extend_from_slice(body);
        response
    }

    fn redirect_response(location: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .into_bytes()
    }

    fn release_json(tag: &str, assets: Value) -> String {
        json!({
            "tag_name": tag,
            "html_url": format!("https://github.com/demonerdpity/lx-pure-rust/releases/tag/{tag}"),
            "draft": false,
            "prerelease": false,
            "assets": assets,
        })
        .to_string()
    }

    #[test]
    fn semver_parsing_and_comparison() {
        assert_eq!(parse_semver("v0.6.12"), Some((0, 6, 12)));
        assert_eq!(parse_semver("V1.20.300"), Some((1, 20, 300)));
        assert_eq!(parse_semver("0.6.12"), Some((0, 6, 12)));
        assert_eq!(parse_semver("1.2"), None);
        assert_eq!(parse_semver("1.2.3.4"), None);
        assert_eq!(parse_semver("1.2.3-beta"), None);
        assert_eq!(parse_semver("1.2.x"), None);
        assert_eq!(parse_semver("123456.1.1"), None);
        assert_eq!(parse_semver(""), None);
        assert!(parse_semver("0.6.12").unwrap() > parse_semver("0.6.9").unwrap());
        assert!(parse_semver("0.10.0").unwrap() > parse_semver("0.9.9").unwrap());
    }

    #[test]
    fn release_json_evaluation_covers_all_outcomes() {
        let current = evaluate_release("0.1.0", &release_json("v0.1.0", json!([])));
        assert_eq!(
            current,
            UpdateCheckResult::Current {
                current: "0.1.0".to_string()
            }
        );
        let older_tag = evaluate_release("V0.1.0", &release_json("v0.0.9", json!([])));
        assert_eq!(
            older_tag,
            UpdateCheckResult::Current {
                current: "0.1.0".to_string()
            }
        );

        let digest = format!("sha256:{}", "AB".repeat(32));
        let url = "https://github.com/demonerdpity/lx-pure-rust/releases/download/v0.6.12/LXPureRust-0.6.12-Setup.exe";
        let available = evaluate_release(
            "0.1.0",
            &release_json(
                "v0.6.12",
                json!([{
                    "name": "LXPureRust-0.6.12-Setup.exe",
                    "browser_download_url": url,
                    "size": 4096,
                    "digest": digest,
                }]),
            ),
        );
        assert_eq!(
            available,
            UpdateCheckResult::Available {
                tag: "v0.6.12".to_string(),
                page_url: "https://github.com/demonerdpity/lx-pure-rust/releases/tag/v0.6.12"
                    .to_string(),
                installer: ReleaseInstaller {
                    tag: "v0.6.12".to_string(),
                    name: "LXPureRust-0.6.12-Setup.exe".to_string(),
                    url: url.to_string(),
                    size: 4096,
                    sha256: "ab".repeat(32),
                },
            }
        );

        let rust_url = "https://github.com/demonerdpity/lx-pure-rust/releases/download/v0.6.12/LXPureRust-0.6.12-Setup.exe";
        let available_rust = evaluate_release(
            "0.1.0",
            &release_json(
                "v0.6.12",
                json!([{
                    "name": "LXPureRust-0.6.12-Setup.exe",
                    "browser_download_url": rust_url,
                    "size": 2048,
                    "digest": format!("sha256:{}", "CD".repeat(32)),
                }]),
            ),
        );
        assert!(matches!(
            available_rust,
            UpdateCheckResult::Available { ref installer, .. }
                if installer.name == "LXPureRust-0.6.12-Setup.exe"
                    && installer.sha256 == "cd".repeat(32)
        ));

        let pending_missing = evaluate_release("0.1.0", &release_json("v0.6.12", json!([])));
        assert!(matches!(
            pending_missing,
            UpdateCheckResult::AssetsPending { ref tag, .. } if tag == "v0.6.12"
        ));
        let pending_untrusted = evaluate_release(
            "0.1.0",
            &release_json(
                "v0.6.12",
                json!([{
                    "name": "LXPureRust-0.6.12-Setup.exe",
                    "browser_download_url": "https://evil.example/LXPureRust-0.6.12-Setup.exe",
                    "size": 4096,
                    "digest": digest,
                }]),
            ),
        );
        assert!(matches!(pending_untrusted, UpdateCheckResult::AssetsPending { .. }));
        let pending_digest = evaluate_release(
            "0.1.0",
            &release_json(
                "v0.6.12",
                json!([{
                    "name": "LXPureRust-0.6.12-Setup.exe",
                    "browser_download_url": url,
                    "size": 4096,
                }]),
            ),
        );
        assert!(matches!(pending_digest, UpdateCheckResult::AssetsPending { .. }));
        let pending_size = evaluate_release(
            "0.1.0",
            &release_json(
                "v0.6.12",
                json!([{
                    "name": "LXPureRust-0.6.12-Setup.exe",
                    "browser_download_url": url,
                    "size": 0,
                    "digest": digest,
                }]),
            ),
        );
        assert!(matches!(pending_size, UpdateCheckResult::AssetsPending { .. }));

        let bad_page = release_json("v0.6.12", json!([]))
            .replace("github.com/demonerdpity", "github.com/attacker");
        assert!(matches!(
            evaluate_release("0.1.0", &bad_page),
            UpdateCheckResult::Unavailable(_)
        ));
        let draft = json!({
            "draft": true,
            "prerelease": false,
            "tag_name": "v9.9.9",
            "html_url": "https://github.com/demonerdpity/lx-pure-rust/releases/tag/v9.9.9",
            "assets": [],
        })
        .to_string();
        assert!(matches!(
            evaluate_release("0.1.0", &draft),
            UpdateCheckResult::Unavailable(_)
        ));
        assert!(matches!(
            evaluate_release("not-a-version", &release_json("v0.6.12", json!([]))),
            UpdateCheckResult::Unavailable(_)
        ));
    }

    #[test]
    fn rejects_desktop_channel_assets() {
        let name = "LXPureDesk-1.2.3-Setup.exe";
        assert!(!is_official_installer_url("v1.2.3", name, &format!("https://github.com/{REPO_OWNER}/{REPO_NAME}/releases/download/v1.2.3/{name}")));
        assert!(!is_official_installer_url("v1.2.3", "LXPureRust-1.2.3-Setup.exe", "https://github.com/demonerdpity/lx-pure-desktop/releases/download/v1.2.3/LXPureRust-1.2.3-Setup.exe"));
        assert!(CHANNEL_ENABLED);
        assert!(matches!(check_latest_release("bad"), UpdateCheckResult::Unavailable(_)));
    }

    #[test]
    fn official_installer_url_validation() {
        let name = "LXPureRust-0.6.12-Setup.exe";
        let url = "https://github.com/demonerdpity/lx-pure-rust/releases/download/v0.6.12/LXPureRust-0.6.12-Setup.exe";
        assert!(is_official_installer_url("v0.6.12", name, url));
        assert!(is_official_installer_url(
            "0.6.12",
            name,
            &url.replace("v0.6.12", "0.6.12")
        ));
        assert!(is_official_installer_url(
            "v0.6.12",
            "LXPureRust-0.6.12-Setup.exe",
            "https://github.com/demonerdpity/lx-pure-rust/releases/download/v0.6.12/LXPureRust-0.6.12-Setup.exe"
        ));
        assert!(!is_official_installer_url("v0.6.13", name, url));
        assert!(!is_official_installer_url(
            "v0.6.12",
            "LXPureRust-0.6.12-Setup.exe.exe",
            url
        ));
        assert!(!is_official_installer_url(
            "v0.6.12",
            name,
            &url.replace("https://", "http://")
        ));
        assert!(!is_official_installer_url(
            "v0.6.12",
            name,
            &url.replace("github.com", "github.com.evil.com")
        ));
        assert!(!is_official_installer_url("v0.6.12", name, &format!("{url}?download=1")));
        assert!(!is_official_installer_url("v0.6.12", name, &format!("{url}#frag")));
        assert!(!is_official_installer_url(
            "v0.6.12",
            name,
            &url.replace("github.com", "user@github.com")
        ));
    }

    #[test]
    fn asset_redirect_host_validation() {
        assert!(is_allowed_asset_redirect(
            "https://github.com/demonerdpity/lx-pure-rust/releases/download/v0.6.12/LXPureRust-0.6.12-Setup.exe"
        ));
        assert!(is_allowed_asset_redirect(
            "https://release-assets.githubusercontent.com/github-production-release-asset/123/abc?sig=x"
        ));
        assert!(is_allowed_asset_redirect(
            "https://objects.githubusercontent.com/github-production-release-asset-2e65be/1/2"
        ));
        assert!(is_allowed_asset_redirect(
            "https://github-production-release-asset-2e65be.s3.amazonaws.com/123/abc"
        ));
        assert!(!is_allowed_asset_redirect(
            "http://release-assets.githubusercontent.com/asset"
        ));
        assert!(!is_allowed_asset_redirect("https://evil.example/asset"));
        assert!(!is_allowed_asset_redirect("https://github.com/asset?x=1"));
        assert!(!is_allowed_asset_redirect("https://github.com/asset#frag"));
        assert!(!is_allowed_asset_redirect("https://user:pass@github.com/asset"));
        assert!(!is_allowed_asset_redirect("https://github.com:8443/asset"));
        assert!(!is_allowed_asset_redirect("not a url"));
    }

    #[test]
    fn release_page_url_validation() {
        assert!(validate_release_page_url(
            "https://github.com/demonerdpity/lx-pure-rust/releases/tag/v0.6.12"
        )
        .is_ok());
        assert!(
            validate_release_page_url("https://github.com/demonerdpity/lx-pure-rust/releases")
                .is_ok()
        );
        assert!(validate_release_page_url(
            "http://github.com/demonerdpity/lx-pure-rust/releases/tag/v0.6.12"
        )
        .is_err());
        assert!(validate_release_page_url(
            "https://evil.example/demonerdpity/lx-pure-rust/releases"
        )
        .is_err());
        assert!(
            validate_release_page_url("https://github.com/other/repo/releases").is_err()
        );
        assert!(validate_release_page_url(
            "https://github.com/demonerdpity/lx-pure-rust/releases/tag/v0.6.12?x=1"
        )
        .is_err());
    }

    #[test]
    fn download_verifies_sha256_and_follows_redirects() {
        let payload = b"verified installer bytes \x00\x01\x02".repeat(100);
        let sha = hex_lower(&Sha256::digest(&payload));
        let (base, handle) = spawn_http_server(vec![
            redirect_response("/final-installer"),
            ok_response(&payload),
        ]);
        let installer = ReleaseInstaller {
            tag: "v1.2.3".into(),
            name: "LXPureRust-1.2.3-Setup.exe".into(),
            url: format!("{base}/start"),
            size: payload.len() as u64,
            sha256: sha,
        };
        let dir = temp_dir("download_ok");
        let mut progress = Vec::new();
        let path = download_with_policy(
            &installer,
            &dir,
            |done, total| progress.push((done, total)),
            |current, location| {
                Url::parse(current)
                    .ok()?
                    .join(location)
                    .ok()
                    .map(|url| url.to_string())
            },
        )
        .unwrap();
        handle.join().unwrap();
        assert_eq!(path, dir.join(&installer.name));
        assert_eq!(std::fs::read(&path).unwrap(), payload);
        assert!(!dir.join(format!("{}.part", installer.name)).exists());
        assert_eq!(
            progress.last().copied(),
            Some((payload.len() as u64, payload.len() as u64))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn download_rejects_sha256_mismatch_and_cleans_up() {
        let payload = b"tampered installer bytes".to_vec();
        let (base, handle) = spawn_http_server(vec![ok_response(&payload)]);
        let installer = ReleaseInstaller {
            tag: "v1.2.3".into(),
            name: "LXPureRust-1.2.3-Setup.exe".into(),
            url: format!("{base}/file"),
            size: payload.len() as u64,
            sha256: "0".repeat(64),
        };
        let dir = temp_dir("download_bad_sha");
        let result = download_with_policy(
            &installer,
            &dir,
            |_, _| {},
            |current, location| {
                Url::parse(current)
                    .ok()?
                    .join(location)
                    .ok()
                    .map(|url| url.to_string())
            },
        );
        handle.join().unwrap();
        let err = result.unwrap_err().to_string();
        assert!(err.contains("SHA-256"), "unexpected error: {err}");
        assert!(!dir.join(&installer.name).exists());
        assert!(!dir.join(format!("{}.part", installer.name)).exists());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn download_rejects_size_mismatch() {
        let payload = b"short".to_vec();
        let sha = hex_lower(&Sha256::digest(&payload));
        let (base, handle) = spawn_http_server(vec![ok_response(&payload)]);
        let installer = ReleaseInstaller {
            tag: "v1.2.3".into(),
            name: "LXPureRust-1.2.3-Setup.exe".into(),
            url: format!("{base}/file"),
            size: 999,
            sha256: sha,
        };
        let dir = temp_dir("download_bad_size");
        let result = download_with_policy(
            &installer,
            &dir,
            |_, _| {},
            |current, location| {
                Url::parse(current)
                    .ok()?
                    .join(location)
                    .ok()
                    .map(|url| url.to_string())
            },
        );
        handle.join().unwrap();
        let err = result.unwrap_err().to_string();
        assert!(err.contains("大小"), "unexpected error: {err}");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn public_download_rejects_untrusted_installer_metadata() {
        let dir = temp_dir("download_metadata");
        let installer = ReleaseInstaller {
            tag: "v1.2.3".into(),
            name: "LXPureRust-1.2.3-Setup.exe".into(),
            url: "https://evil.example/LXPureRust-1.2.3-Setup.exe".into(),
            size: 10,
            sha256: "0".repeat(64),
        };
        let err = download_and_verify_installer(&installer, &dir, |_, _| {})
            .unwrap_err()
            .to_string();
        assert!(err.contains("安装包信息无效"), "unexpected error: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn launch_installer_rejects_invalid_paths() {
        let dir = temp_dir("launch");
        let txt = dir.join("notes.txt");
        std::fs::write(&txt, b"x").unwrap();
        assert!(launch_installer(&txt).is_err());
        assert!(launch_installer(&dir.join("missing.exe")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn latest_redirect_extraction_validates_host_and_tag() {
        let base = "https://github.com/demonerdpity/lx-pure-rust/releases/latest";
        assert_eq!(
            extract_tag_from_latest_redirect(
                base,
                "https://github.com/demonerdpity/lx-pure-rust/releases/tag/v0.6.12",
            ),
            Some("v0.6.12".to_string())
        );
        assert_eq!(
            extract_tag_from_latest_redirect(
                base,
                "/demonerdpity/lx-pure-rust/releases/tag/v0.6.12",
            ),
            Some("v0.6.12".to_string())
        );
        assert_eq!(
            extract_tag_from_latest_redirect(
                base,
                "https://github.com/demonerdpity/lx-pure-desktop/releases/tag/v0.6.12",
            ),
            None
        );
        assert_eq!(
            extract_tag_from_latest_redirect(
                base,
                "http://github.com/demonerdpity/lx-pure-rust/releases/tag/v0.6.12",
            ),
            None
        );
        assert_eq!(
            extract_tag_from_latest_redirect(
                base,
                "https://github.com/demonerdpity/lx-pure-rust/releases/tag/v0.6.12?x=1",
            ),
            None
        );
        assert_eq!(
            extract_tag_from_latest_redirect(
                base,
                "https://github.com/demonerdpity/lx-pure-rust/releases/tag/v0.6.12#frag",
            ),
            None
        );
        assert_eq!(
            extract_tag_from_latest_redirect(
                base,
                "https://github.com/demonerdpity/lx-pure-rust/releases/tag/not-semver",
            ),
            None
        );
    }

    #[test]
    fn checksums_parsing_handles_formats_and_rejects_invalid() {
        let hash = "ab".repeat(32);
        let name = "LXPureRust-0.6.12-Setup.exe";
        assert_eq!(
            parse_sha256sums(&format!("{hash}  {name}\n"), name),
            Some(hash.clone())
        );
        assert_eq!(
            parse_sha256sums(&format!("{hash} *{name}\n"), name),
            Some(hash.clone())
        );
        assert_eq!(
            parse_sha256sums(&format!("\u{feff}{hash} *{name}\r\n"), name),
            Some(hash.clone())
        );
        assert_eq!(
            parse_sha256sums(&format!("{hash}  LXPureDesk-0.6.12-Setup.exe\n"), name),
            None
        );
        assert_eq!(
            parse_sha256sums(&format!("{}  {name}\n", "zz".repeat(32)), name),
            None
        );
    }

    fn test_client() -> reqwest::blocking::Client {
        reqwest::blocking::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap()
    }

    fn head_length_response(length: u64) -> Vec<u8> {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
        )
        .into_bytes()
    }

    #[test]
    fn web_fallback_resolves_available_installer() {
        let hash = "ab".repeat(32);
        let name = "LXPureRust-0.6.12-Setup.exe";
        let checksums = format!("{hash} *{name}\n");
        let (base, handle) = spawn_http_server(vec![
            redirect_response(
                "https://github.com/demonerdpity/lx-pure-rust/releases/tag/v0.6.12",
            ),
            ok_response(checksums.as_bytes()),
            head_length_response(4096),
        ]);
        let client = test_client();
        let result =
            check_web_fallback_with_policy(&client, "0.5.0", |_| format!("{base}/request"));
        handle.join().unwrap();
        assert_eq!(
            result,
            UpdateCheckResult::Available {
                tag: "v0.6.12".to_string(),
                page_url:
                    "https://github.com/demonerdpity/lx-pure-rust/releases/tag/v0.6.12"
                        .to_string(),
                installer: ReleaseInstaller {
                    tag: "v0.6.12".to_string(),
                    name: name.to_string(),
                    url: format!(
                        "https://github.com/demonerdpity/lx-pure-rust/releases/download/v0.6.12/{name}"
                    ),
                    size: 4096,
                    sha256: hash,
                },
            }
        );
    }

    #[test]
    fn web_fallback_reports_current_release() {
        let (base, handle) = spawn_http_server(vec![redirect_response(
            "https://github.com/demonerdpity/lx-pure-rust/releases/tag/v0.6.12",
        )]);
        let client = test_client();
        let result =
            check_web_fallback_with_policy(&client, "0.6.12", |_| format!("{base}/request"));
        handle.join().unwrap();
        assert_eq!(
            result,
            UpdateCheckResult::Current {
                current: "0.6.12".to_string(),
            }
        );
    }

    #[test]
    fn web_fallback_requires_official_checksums() {
        let (base, handle) = spawn_http_server(vec![
            redirect_response(
                "https://github.com/demonerdpity/lx-pure-rust/releases/tag/v0.6.12",
            ),
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
        ]);
        let client = test_client();
        let result =
            check_web_fallback_with_policy(&client, "0.5.0", |_| format!("{base}/request"));
        handle.join().unwrap();
        assert!(matches!(
            result,
            UpdateCheckResult::AssetsPending { ref tag, ref detail, .. }
                if tag == "v0.6.12" && detail.contains("SHA-256")
        ));
    }
}
