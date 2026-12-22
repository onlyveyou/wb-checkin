//! 软件内更新：检查新版本、下载、签名校验、替换安装并重启。
//!
//! 签名校验与各平台的替换逻辑全部复用 `tauri-plugin-updater`（Rust 侧
//! `UpdaterExt`），本模块只补三件插件默认不管的事：
//!   1. 代理兜底 —— Finder 启动的 App 拿不到 shell 里的代理环境变量，
//!      而发布产物挂载在 GitHub，直连在部分网络下不可达；
//!   2. 下载进度 —— 通过 `update://progress` / `update://installing` 事件推给前端；
//!   3. 并发保护 —— 同一时刻只允许一个下载/安装流程。
//!
//! 调试用环境变量（仅 debug 构建生效）：`WB_UPDATE_ENDPOINT` 可把清单地址指到
//! 任意 URL，用于本机端到端验证更新流程。`WB_UPDATE_PROXY` 可强制指定代理，
//! 设为 `none` 关闭代理探测。

use serde_json::{json, Value};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Url};
use tauri_plugin_updater::{Error as UpdaterError, Updater, UpdaterExt};

/// 下载/安装进行中的互斥锁。
static INSTALLING: AtomicBool = AtomicBool::new(false);

struct InstallGuard;

impl Drop for InstallGuard {
    fn drop(&mut self) {
        INSTALLING.store(false, Ordering::SeqCst);
    }
}

/// 把各种写法的代理地址归一成 `http(s)://host:port`。
/// 只接受 http/https：reqwest 当前没开 socks 特性，socks 地址直接忽略。
fn normalize_proxy(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let with_scheme = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    };
    let url = Url::parse(&with_scheme).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    url.host_str()?;
    url.port_or_known_default()?;
    Some(url.to_string())
}

fn proxy_reachable(proxy: &str) -> bool {
    let Ok(url) = Url::parse(proxy) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    let Some(port) = url.port_or_known_default() else {
        return false;
    };
    let Ok(addrs) = (host, port).to_socket_addrs() else {
        return false;
    };
    for addr in addrs.take(2) {
        if TcpStream::connect_timeout(&addr, Duration::from_millis(350)).is_ok() {
            return true;
        }
    }
    false
}

/// 解析 `scutil --proxy` 的输出，返回 HTTP/HTTPS 代理地址（不探测连通性）。
fn parse_scutil_proxy(text: &str) -> Option<String> {
    let mut map = std::collections::HashMap::new();
    for line in text.lines() {
        if let Some((key, value)) = line.split_once(':') {
            map.insert(key.trim().to_string(), value.trim().to_string());
        }
    }
    for (enable_key, host_key, port_key) in [
        ("HTTPSEnable", "HTTPSProxy", "HTTPSPort"),
        ("HTTPEnable", "HTTPProxy", "HTTPPort"),
    ] {
        if map.get(enable_key).map(|v| v == "1").unwrap_or(false) {
            if let (Some(host), Some(port)) = (map.get(host_key), map.get(port_key)) {
                if let Some(proxy) = normalize_proxy(&format!("{host}:{port}")) {
                    return Some(proxy);
                }
            }
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn system_proxy_macos() -> Option<String> {
    let output = std::process::Command::new("/usr/sbin/scutil")
        .arg("--proxy")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let proxy = parse_scutil_proxy(&text)?;
    if proxy_reachable(&proxy) {
        Some(proxy)
    } else {
        None
    }
}

/// 代理探测顺序：显式环境变量 → 进程环境代理 → macOS 系统代理 → 本机常见端口。
/// 只有 TCP 能连上的地址才会被采用，避免被一个失效的代理配置拖死所有请求。
pub fn detect_proxy() -> Option<String> {
    if let Ok(raw) = std::env::var("WB_UPDATE_PROXY") {
        let value = raw.trim();
        if value.eq_ignore_ascii_case("none") {
            return None;
        }
        if let Some(proxy) = normalize_proxy(value) {
            return Some(proxy);
        }
    }

    for key in [
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
        "HTTP_PROXY",
        "http_proxy",
    ] {
        if let Ok(raw) = std::env::var(key) {
            if let Some(proxy) = normalize_proxy(&raw) {
                if proxy_reachable(&proxy) {
                    return Some(proxy);
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    if let Some(proxy) = system_proxy_macos() {
        return Some(proxy);
    }

    // Finder 启动既没有 shell 环境变量，也未必开了「系统设置 → 代理」；
    // 常见本机代理客户端默认端口做最后兜底。
    for addr in ["127.0.0.1:10808", "127.0.0.1:7890", "127.0.0.1:10809"] {
        if let Ok(sock) = addr.parse() {
            if TcpStream::connect_timeout(&sock, Duration::from_millis(120)).is_ok() {
                return Some(format!("http://{addr}"));
            }
        }
    }
    None
}

fn friendly_error(error: UpdaterError) -> String {
    match &error {
        UpdaterError::Reqwest(cause) if cause.is_timeout() => {
            "连接更新服务器超时：检查网络，或启动本机代理后重试".to_string()
        }
        UpdaterError::Reqwest(cause) if cause.is_connect() => {
            "连接更新服务器失败：检查网络，或启动本机代理后重试".to_string()
        }
        UpdaterError::Reqwest(_) => format!("网络请求失败：{error}"),
        UpdaterError::TargetNotFound(target) => {
            format!("更新清单里没有当前平台（{target}）的安装包")
        }
        UpdaterError::ReleaseNotFound => {
            "读取更新清单失败：发布页可能还没有 latest.json，或网络不可达".to_string()
        }
        UpdaterError::InsecureTransportProtocol => "更新地址必须是 HTTPS".to_string(),
        UpdaterError::Minisign(_) => "更新包签名校验失败，已拒绝安装".to_string(),
        UpdaterError::Io(cause) if cause.kind() == std::io::ErrorKind::PermissionDenied => {
            "没有权限替换应用：请确认 WB-Checkin 在 /Applications 下且当前用户可写".to_string()
        }
        _ => format!("更新失败：{error}"),
    }
}

fn build_updater(app: &AppHandle, timeout: Option<Duration>) -> Result<Updater, String> {
    let mut builder = app.updater_builder();

    if let Some(proxy) = detect_proxy() {
        let url = Url::parse(&proxy).map_err(|cause| format!("代理地址无效：{cause}"))?;
        builder = builder.proxy(url);
    }

    // 仅调试构建允许改清单地址，方便本机起 HTTP 服务做端到端验证；
    // 正式构建永远使用 tauri.conf.json 里配置的发布地址。
    #[cfg(debug_assertions)]
    if let Ok(raw) = std::env::var("WB_UPDATE_ENDPOINT") {
        let value = raw.trim();
        if !value.is_empty() {
            let url = Url::parse(value).map_err(|cause| format!("更新地址无效：{cause}"))?;
            builder = builder
                .endpoints(vec![url])
                .map_err(|cause| format!("更新地址无效：{cause}"))?;
        }
    }

    if let Some(timeout) = timeout {
        builder = builder.timeout(timeout);
    }

    builder.build().map_err(friendly_error)
}

/// 当前软件版本（来自 Cargo.toml / tauri.conf.json 的 version）。
#[tauri::command]
pub fn update_app_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

/// 检查更新。没有新版本时 `available` 为 false，不视为错误。
#[tauri::command]
pub async fn update_check(app: AppHandle) -> Result<Value, String> {
    let updater = build_updater(&app, Some(Duration::from_secs(15)))?;
    let current = env!("CARGO_PKG_VERSION").to_string();

    match updater.check().await.map_err(friendly_error)? {
        Some(update) => Ok(json!({
            "available": true,
            "currentVersion": current,
            "version": update.version,
            "notes": update.body,
            "pubDate": update.raw_json.get("pub_date").and_then(Value::as_str),
        })),
        None => Ok(json!({
            "available": false,
            "currentVersion": current,
        })),
    }
}

/// 下载并安装更新。成功后自动重启到新版本（Windows 交给 NSIS 安装器重启）。
/// 进度事件：
///   - `update://progress` `{ downloaded, total }`（total 可能为 null）
///   - `update://installing` 空载荷，表示下载完成、开始替换安装
#[tauri::command]
pub async fn update_install(app: AppHandle) -> Result<(), String> {
    if INSTALLING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Err("已有更新正在下载或安装".to_string());
    }
    let _guard = InstallGuard;

    // 下载可能很久，不设总超时（check 阶段已单独限时）。
    let updater = build_updater(&app, None)?;
    let Some(update) = updater.check().await.map_err(friendly_error)? else {
        return Err("当前已经是最新版本".to_string());
    };

    let progress_app = app.clone();
    let finish_app = app.clone();
    let install_app = app.clone();
    let mut downloaded: u64 = 0;
    let mut last_emit = Instant::now();
    let mut last_bucket: i64 = -1;

    update
        .download_and_install(
            move |chunk_len, content_length| {
                downloaded += chunk_len as u64;
                let bucket = content_length
                    .filter(|total| *total > 0)
                    .map(|total| ((downloaded.min(total) * 100) / total) as i64)
                    .unwrap_or(-1);
                // 进度每 1% 或每 150ms 推一次，避免大包下载时刷爆 IPC。
                if bucket != last_bucket || last_emit.elapsed() >= Duration::from_millis(150) {
                    last_bucket = bucket;
                    last_emit = Instant::now();
                    let _ = progress_app.emit(
                        "update://progress",
                        json!({ "downloaded": downloaded, "total": content_length }),
                    );
                }
            },
            move || {
                let _ = finish_app.emit("update://installing", ());
            },
        )
        .await
        .map_err(friendly_error)?;

    // macOS / Linux：替换完成后自己拉起新进程；Windows 在安装器分支里已经退出。
    let _ = install_app.emit("update://installing", ());
    app.restart();
    #[allow(unreachable_code)]
    Err("应用没有自动重启，请手动退出后重新打开".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_proxy_variants() {
        assert_eq!(
            normalize_proxy("127.0.0.1:10808").as_deref(),
            Some("http://127.0.0.1:10808/")
        );
        assert_eq!(
            normalize_proxy("  http://127.0.0.1:7890  ").as_deref(),
            Some("http://127.0.0.1:7890/")
        );
        assert_eq!(
            normalize_proxy("https://proxy.local:8443").as_deref(),
            Some("https://proxy.local:8443/")
        );
        assert_eq!(normalize_proxy(""), None);
        assert_eq!(normalize_proxy("socks5://127.0.0.1:1080"), None);
    }

    #[test]
    fn scutil_proxy_prefers_https_and_respects_enable() {
        let text = "HTTPEnable : 1\nHTTPProxy : 127.0.0.1\nHTTPPort : 7890\nHTTPSEnable : 1\nHTTPSProxy : 127.0.0.1\nHTTPSPort : 10808\nSOCKSEnable : 0\n";
        assert_eq!(parse_scutil_proxy(text).as_deref(), Some("http://127.0.0.1:10808/"));
        let text = "HTTPEnable : 1\nHTTPProxy : 10.0.0.2\nHTTPPort : 3128\nHTTPSEnable : 0\n";
        assert_eq!(parse_scutil_proxy(text).as_deref(), Some("http://10.0.0.2:3128/"));
        let text = "HTTPSEnable : 0\nHTTPEnable : 0\n";
        assert_eq!(parse_scutil_proxy(text), None);
    }
}
