//! WorkBuddy 模型清单的兜底清理。
//!
//! 规则（2026-12-01 定）：**渠道没开启，就不该在 WorkBuddy 的模型列表里留下它的模型；
//! 开启之后再写进去。** 写入是各渠道自己的事（开启时写、关闭时摘），本模块只处理
//! 「关掉」这条路上写不进去的三种情况：
//!
//! - 进程被 `kill -9` / sidecar 崩溃，来不及摘；
//! - 应用异常退出（事件循环没跑到退出钩子）；
//! - 旧版本留下的、现在已经没有代码认领的条目。
//!
//! 判据只有一条：
//!
//! - 条目的 `url` 指向本应用的本地端点，而该端点当前没有服务在监听 —— 死链，删掉。
//!
//! 是否该写进 WorkBuddy 由各平台自己的开关决定（`freehub.rs`），巡查这里不掺开关状态：
//! 端口在听就留着。用户手写的模型、别的程序（`18900` 的 OFM 网关、`8800` 的
//! 本机后端）都不指向下面这三个端口，天然不受影响。
//!
//! 端点归属（只有这三个是本应用的，别的一律不碰）：
//!
//! | 端口 | 渠道 | 谁在监听 |
//! | --- | --- | --- |
//! | 8799 | 国际版摆渡 | 本进程内的 axum 转发服务 |
//! | 41980 | 模型摆渡 | sidecar（node，opencode 运行时） |
//! | 8901 | 免费渠道网关 | LaunchAgent，常驻 |

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

/// 本应用写入 WorkBuddy 的本地端点 → 渠道名（给日志看）。
pub const ENDPOINTS: &[(u16, &str)] = &[
    (8799, "国际版摆渡"),
    (41980, "模型摆渡"),
    (8901, "免费渠道网关"),
];

/// 退出时只清这两个：网关是 LaunchAgent 常驻，应用退了它还在跑，条目得留着。
const EXIT_PORTS: &[u16] = &[8799, 41980];

/// 本模块的写串行化。各渠道自己的写入走各自的路径，这里至少保证巡查不自我打架。
static WRITE_LOCK: Mutex<()> = Mutex::new(());

fn models_path() -> PathBuf {
    crate::paths::home_dir().join(".workbuddy/models.json")
}

#[cfg(not(test))]
fn log_file() -> PathBuf {
    crate::paths::data_dir().join("models.log")
}

#[cfg(not(test))]
pub(crate) fn log_line(text: &str) {
    use std::io::Write;
    let path = log_file();
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(&path) else {
        eprintln!("[models] {text}");
        return;
    };
    let stamp: chrono::DateTime<chrono::Local> = std::time::SystemTime::now().into();
    let _ = writeln!(file, "[{}] {text}", stamp.format("%m-%d %H:%M:%S"));
}

/// 单元测试跑在本机，别把测试用的临时路径写进用户真实的 `models.log`。
#[cfg(test)]
pub(crate) fn log_line(text: &str) {
    let _ = text;
}

/// 300ms 超时足够：本机回环上端口没人听会立刻 RST，不需要等。
fn port_open(port: u16) -> bool {
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok()
}

/// 各次探测之间留的空窗：网关正在 `launchctl kickstart`、sidecar 刚重启的那两三秒
/// 端口是不通的，一次探测就下结论会把正在启动的渠道判成「没开」。三次都失败才认。
fn port_dead(port: u16) -> bool {
    for attempt in 0..3 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(1500));
        }
        if port_open(port) {
            return false;
        }
    }
    true
}

fn owned_by_port(item: &Value, port: u16) -> bool {
    let v4 = format!("127.0.0.1:{port}");
    let host = format!("localhost:{port}");
    item.get("url")
        .and_then(Value::as_str)
        .map(|url| url.contains(&v4) || url.contains(&host))
        .unwrap_or(false)
}

/// 备份 models.json，只留最近 5 份。巡查每 5 分钟跑一次，不设上限会把用户目录塞满。
fn backup(path: &Path) {
    let Some(dir) = path.parent() else {
        return;
    };
    let target = dir.join(format!("models.json.prune-{}.bak", crate::paths::now_ms()));
    if fs::copy(path, &target).is_err() {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut backups: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|candidate| {
            candidate
                .file_name()
                .and_then(|name| name.to_str())
                .map(|name| name.starts_with("models.json.prune-") && name.ends_with(".bak"))
                .unwrap_or(false)
        })
        .collect();
    backups.sort();
    let excess = backups.len().saturating_sub(5);
    for path in backups.into_iter().take(excess) {
        let _ = fs::remove_file(path);
    }
}

/// 原子替换：先写临时文件再 rename，中途失败不会留下半份 models.json。
fn replace_file(path: &Path, text: &str) -> std::io::Result<()> {
    let temp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4().simple()));
    fs::write(&temp, text)?;
    match fs::rename(&temp, path) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = fs::remove_file(&temp);
            Err(error)
        }
    }
}

/// 旧版「自定义模型总开关」关掉时暂存的条目。文件本身留在 `~/.wb-checkin` 下，
/// 总开关那一层已经拿掉，`freehub.rs` 注入时会把它原样贴回 models.json 并删掉本文件。
pub fn stash_path() -> PathBuf {
    crate::paths::data_dir().join("models-stash.json")
}

/// 把指向 `port` 的条目**先整套存起来**再摘掉（现在只有测试与旧版遗留路径在用）。
///
/// 为什么不能直接 `prune_port`：这套渠道里有一部分条目不是本程序按 provider 前缀
/// 写的 —— 自填 key 的渠道，id 就是上游模型名（`auto`、`gemini/...`）、vendor 是
/// 上游厂商名，没有可识别的前缀。直接删掉就再也造不出来了。
#[cfg(test)]
fn detach_in(path: &Path, stash: &Path, port: u16) -> Vec<String> {
    // 暂存与摘除要在同一把锁里：中途被巡查插进来，会存一份与剩余内容不一致的快照。
    let _guard = WRITE_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let held = collect_owned(path, port);
    if !held.is_empty() {
        // 合并进已有 stash：连着开关两次，也不能把上一次存的覆盖掉。
        // 按 `(id, url)` 判重而不是只看 id —— 同一个模型名可以同时挂在两个端点上
        // （比如 `kilo-auto/free` 既在免费池网关，也在 OFM 的 18900），只看 id
        // 会把另一条误判成重复、直接丢掉。
        let mut stored = read_stash(stash);
        for item in held {
            if stored.iter().any(|old| same_entry(old, &item)) {
                continue;
            }
            stored.push(item);
        }
        if let Some(dir) = stash.parent() {
            let _ = fs::create_dir_all(dir);
        }
        if let Ok(text) = serde_json::to_string_pretty(&stored) {
            let _ = fs::write(stash, text);
        }
    }
    // 用 `prune_in` 而不是 `prune_port`：锁已经在上面拿到了，`prune_port` 会重复加锁死锁。
    prune_in(path, port)
}

/// 把 stash 里的条目贴回 models.json（按 id 去重），返回贴回条数；贴完删掉 stash。
///
/// `availableModels` 若存在也要同步登记 —— `prune_in` 当时把它们从那里删掉了，
/// 不同步就会留下「模型回来了但选项里没有」的半截状态。
pub fn restore_stash(stash: &Path) -> usize {
    restore_in(&models_path(), stash)
}

fn restore_in(path: &Path, stash: &Path) -> usize {
    let held = read_stash(stash);
    if held.is_empty() {
        return 0;
    }
    let _guard = WRITE_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let Ok(original) = fs::read_to_string(path) else {
        return 0;
    };
    let Ok(document) = serde_json::from_str::<Value>(&original) else {
        // 和清理同一条原则：不是合法 JSON 就绝不硬写
        return 0;
    };
    let (mut list, wrapper) = match document {
        Value::Array(items) => (items, None),
        Value::Object(object) => {
            let items = object
                .get("models")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            (items, Some(object))
        }
        _ => return 0,
    };

    let existing: std::collections::HashSet<(String, String)> =
        list.iter().map(entry_key).collect();
    let mut added: Vec<String> = Vec::new();
    for item in held {
        let key = entry_key(&item);
        if key.0.is_empty() || existing.contains(&key) {
            continue;
        }
        added.push(key.0.clone());
        list.push(item);
    }
    if added.is_empty() {
        let _ = fs::remove_file(stash);
        return 0;
    }

    let text = match wrapper {
        Some(mut object) => {
            object.insert("models".into(), Value::Array(list));
            if let Some(available) = object.get_mut("availableModels").and_then(Value::as_array_mut) {
                for id in &added {
                    if !available.iter().any(|value| value.as_str() == Some(id.as_str())) {
                        available.push(Value::String(id.clone()));
                    }
                }
            }
            serde_json::to_string_pretty(&Value::Object(object))
        }
        None => serde_json::to_string_pretty(&Value::Array(list)),
    };
    let Ok(text) = text else {
        return 0;
    };
    backup(path);
    if replace_file(path, &text).is_err() {
        return 0;
    }
    let _ = fs::remove_file(stash);
    added.len()
}

#[cfg(test)]
fn collect_owned(path: &Path, port: u16) -> Vec<Value> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(document) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    let list = match document {
        Value::Array(items) => items,
        Value::Object(object) => object
            .get("models")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        _ => return Vec::new(),
    };
    list.into_iter().filter(|item| owned_by_port(item, port)).collect()
}

fn read_stash(stash: &Path) -> Vec<Value> {
    fs::read_to_string(stash)
        .ok()
        .and_then(|text| serde_json::from_str::<Vec<Value>>(&text).ok())
        .unwrap_or_default()
}

/// 条目的身份：`(id, url)`。models.json 允许同名模型挂在多个端点上，
/// 只用 id 判重会把不同渠道的同名模型当成同一个。
fn entry_key(item: &Value) -> (String, String) {
    (
        item.get("id").and_then(Value::as_str).unwrap_or("").to_string(),
        item.get("url").and_then(Value::as_str).unwrap_or("").to_string(),
    )
}

#[cfg(test)]
fn same_entry(a: &Value, b: &Value) -> bool {
    entry_key(a) == entry_key(b)
}

/// 删掉 url 指向 `port` 的全部条目，返回被删掉的 id。
///
/// 很短的读-改-写窗口，但不做就等着和别的写入互相覆盖：连着三轮都被别人动过
/// 就放弃（下个巡查周期还会再来一次），绝不硬写。
pub fn prune_port(port: u16) -> Vec<String> {
    let _guard = WRITE_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    prune_in(&models_path(), port)
}

fn prune_in(path: &Path, port: u16) -> Vec<String> {
    if !path.exists() {
        return Vec::new();
    }
    for attempt in 0..3 {
        let original = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(_) => return Vec::new(),
        };
        if original.trim().is_empty() {
            return Vec::new();
        }
        let document: Value = match serde_json::from_str(&original) {
            Ok(value) => value,
            Err(_) => {
                // 不是合法 JSON 就一律不碰：宁可留一条死链，也不能把用户整份配置写坏。
                log_line(&format!("{} 不是合法 JSON，跳过清理", path.display()));
                return Vec::new();
            }
        };
        let (list, wrapper) = match document {
            Value::Array(items) => (items, None),
            Value::Object(object) => {
                let items = object
                    .get("models")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                (items, Some(object))
            }
            _ => return Vec::new(),
        };

        let removed: Vec<String> = list
            .iter()
            .filter(|item| owned_by_port(item, port))
            .filter_map(|item| item.get("id").and_then(Value::as_str).map(str::to_string))
            .collect();
        if removed.is_empty() {
            return Vec::new();
        }
        let kept: Vec<Value> = list
            .into_iter()
            .filter(|item| !owned_by_port(item, port))
            .collect();

        let text = match wrapper {
            Some(mut object) => {
                object.insert("models".into(), Value::Array(kept));
                // 新版本会在 availableModels 里同步登记 id，不同步会留下一个指向空气的选项。
                if let Some(available) = object.get_mut("availableModels").and_then(Value::as_array_mut) {
                    available.retain(|id| {
                        id.as_str()
                            .map(|id| !removed.iter().any(|gone| gone == id))
                            .unwrap_or(true)
                    });
                }
                serde_json::to_string_pretty(&Value::Object(object))
            }
            None => serde_json::to_string_pretty(&Value::Array(kept)),
        };
        let Ok(text) = text else {
            return Vec::new();
        };

        match fs::read_to_string(path) {
            Ok(current) if current != original => {
                if attempt == 2 {
                    log_line("models.json 一直在变，本轮跳过");
                    return Vec::new();
                }
                continue;
            }
            _ => {}
        }
        backup(path);
        if replace_file(path, &text).is_err() {
            return Vec::new();
        }
        return removed;
    }
    Vec::new()
}

/// 巡查三个端点：谁没在跑，就把指向它的条目清掉。返回 `(端口, 删除条数)`。
///
/// 这里只看「端口死没死」。是否该写入由各平台自己的开关决定，
/// 不再有总开关这一层 —— 有的话会出现「面板上开着、模型列表里却没有」。
pub fn prune_dead() -> Vec<(u16, usize)> {
    let mut report = Vec::new();
    for (port, name) in ENDPOINTS {
        if !port_dead(*port) {
            continue;
        }
        let removed = prune_port(*port);
        if removed.is_empty() {
            continue;
        }
        log_line(&format!(
            "{name}（:{port}）没有在运行，从 models.json 摘掉 {} 个条目：{}",
            removed.len(),
            removed.join(", ")
        ));
        report.push((*port, removed.len()));
    }
    report
}

/// 应用退出时兜底清两个进程内的前端点。网关是常驻服务，不在其中。
pub fn prune_local_ferries() {
    for port in EXIT_PORTS {
        let removed = prune_port(*port);
        if !removed.is_empty() {
            log_line(&format!(
                "应用退出，从 models.json 摘掉 {} 个指向 :{port} 的条目",
                removed.len()
            ));
        }
    }
}

/// 启动后延迟 2 分钟首次巡查，之后每 5 分钟一次。
///
/// 延迟是必须的：自动拉起是异步的，国际版 sidecar 冷启动要 9~29 秒，模型摆渡要等
/// opencode 就绪（最长 90 秒）。一启动就巡查会把正在启动的渠道判成「没开」，
/// 把人家刚写好的条目删掉。
pub fn spawn_watchdog() {
    std::thread::Builder::new()
        .name("models-watchdog".into())
        .spawn(|| {
            std::thread::sleep(Duration::from_secs(120));
            loop {
                let _ = prune_dead();
                std::thread::sleep(Duration::from_secs(300));
            }
        })
        .ok();
}

// ---------------------------------------------------------------------------
// 本地 AI 一键配置到 WorkBuddy
// ---------------------------------------------------------------------------
//
// 本地 AI 监控本身只读，不改任何配置。但 llama.cpp 的 `/v1` 本来就是 OpenAI 兼容
// 的，用户在 WorkBuddy 里手写过同样的条目（见 models.json 里 :8081 那条）——
// 既然监控已经知道端口和模型名，就没有理由让人再抄一遍。
//
// 与其它渠道的区别：这里写的条目**不会**被巡查清掉。本地后端是按需起的，
// 停了不等于「用户不要这个模型」，自动摘掉反而要在每次开机后重新配一遍。

/// 本程序写的本地 AI 条目带这个标记。只认自己写的 —— 用户手写过一模一样的
/// 条目时一条都不改，界面上也不给「移除」。
const LOCAL_OWNER_FIELD: &str = "wbCheckinOwner";
const LOCAL_OWNER: &str = "local-ai";

/// 从 `url` 里取端口。只认 `http://host:port/...` 这种形态。
fn port_of_url(item: &Value) -> Option<u16> {
    let url = item.get("url").and_then(Value::as_str)?;
    url.split("://")
        .nth(1)?
        .split('/')
        .next()?
        .rsplit(':')
        .next()?
        .parse()
        .ok()
}

fn is_ours_local(item: &Value) -> bool {
    item.get(LOCAL_OWNER_FIELD).and_then(Value::as_str) == Some(LOCAL_OWNER)
}

fn read_list(path: &Path) -> Vec<Value> {
    fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .map(|document| match document {
            Value::Array(items) => items,
            Value::Object(object) => object
                .get("models")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            _ => Vec::new(),
        })
        .unwrap_or_default()
}

/// 这个本地后端在 WorkBuddy 里的状态。
///
/// - `ours`    本程序写的，可以移除
/// - `present` 列表里已经有同 id 同端口的条目，但是用户手写的 —— 能用，别动
/// - `off`     还没写
pub fn local_state(port: u16, model_id: &str) -> &'static str {
    local_state_in(&models_path(), port, model_id)
}

fn local_state_in(path: &Path, port: u16, model_id: &str) -> &'static str {
    let list = read_list(path);
    if list
        .iter()
        .any(|item| is_ours_local(item) && port_of_url(item) == Some(port))
    {
        return "ours";
    }
    if list.iter().any(|item| {
        item.get("id").and_then(Value::as_str) == Some(model_id) && port_of_url(item) == Some(port)
    }) {
        return "present";
    }
    "off"
}

/// 把一个本地后端写进 WorkBuddy 的模型列表。返回 `(写入的 id, 状态)`。
pub fn inject_local(port: u16, model_id: &str, display: &str) -> Result<(String, &'static str), String> {
    upsert_local(&models_path(), port, model_id, display)
}

fn upsert_local(
    path: &Path,
    port: u16,
    model_id: &str,
    display: &str,
) -> Result<(String, &'static str), String> {
    // 与其它渠道共用一把锁：用户点「一键配置」的同时，巡查 / 摆渡也可能在写。
    let _guard = WRITE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    for attempt in 0..3 {
        let original = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => "[]".to_string(),
            Err(error) => return Err(format!("读 models.json 失败：{error}")),
        };
        let document: Value = serde_json::from_str(&original)
            .map_err(|error| format!("models.json 不是合法 JSON，没有改动：{error}"))?;
        let (list, mut wrapper) = match document {
            Value::Array(items) => (items, None),
            Value::Object(object) => {
                let items = object
                    .get("models")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                (items, Some(object))
            }
            _ => return Err("models.json 结构不认识，没有改动".to_string()),
        };

        // 用户手写过同一个后端：保持原样，不重复加一条，也不接管归它。
        let hand_written = list.iter().any(|item| {
            !is_ours_local(item)
                && item.get("id").and_then(Value::as_str) == Some(model_id)
                && port_of_url(item) == Some(port)
        });
        if hand_written {
            return Ok((model_id.to_string(), "present"));
        }

        // 先摘掉上一次写的（同一个端口）：换模型、或重复点按钮，都只该留一条。
        let mut replaced: Vec<String> = Vec::new();
        let mut kept: Vec<Value> = Vec::new();
        for item in list {
            if is_ours_local(&item) && port_of_url(&item) == Some(port) {
                if let Some(id) = item.get("id").and_then(Value::as_str) {
                    replaced.push(id.to_string());
                }
                continue;
            }
            kept.push(item);
        }

        let taken: std::collections::HashSet<String> = kept
            .iter()
            .filter_map(|item| item.get("id").and_then(Value::as_str).map(str::to_string))
            .collect();
        // 同一个模型文件可能同时挂在两个端口上：id 撞了就加端口后缀。
        // llama.cpp 不校验 model 字段，后缀只影响显示不影响到转发。
        let id = if taken.contains(model_id) {
            format!("{model_id}@{port}")
        } else {
            model_id.to_string()
        };
        if taken.contains(&id) {
            return Err(format!("模型 id 冲突（{id} 已在列表里），没有改动"));
        }

        let entry = serde_json::json!({
            "id": id,
            "name": format!("本地 · {display}"),
            "vendor": "Custom",
            "url": format!("http://127.0.0.1:{port}/v1/chat/completions"),
            "apiKey": "local",
            "maxInputTokens": Value::Null,
            "maxOutputTokens": Value::Null,
            "supportsToolCall": false,
            "supportsImages": false,
            "supportsReasoning": false,
            "useCustomProtocol": false,
            LOCAL_OWNER_FIELD: LOCAL_OWNER,
        });

        let mut combined = kept;
        combined.push(entry);
        let text = match wrapper.as_mut() {
            Some(object) => {
                object.insert("models".into(), Value::Array(combined));
                if let Some(available) = object
                    .get_mut("availableModels")
                    .and_then(Value::as_array_mut)
                {
                    available.retain(|value| {
                        value
                            .as_str()
                            .map(|value| !replaced.iter().any(|gone| gone == value))
                            .unwrap_or(true)
                    });
                    if !available.iter().any(|value| value.as_str() == Some(id.as_str())) {
                        available.push(Value::String(id.clone()));
                    }
                }
                serde_json::to_string_pretty(&Value::Object(object.clone()))
            }
            None => serde_json::to_string_pretty(&Value::Array(combined)),
        };
        let Ok(text) = text else {
            return Err("序列化 models.json 失败".to_string());
        };

        // 别人在这几毫秒里改过就重来，最多三轮 —— 和清理走同一条规矩：绝不硬写。
        if let Ok(current) = fs::read_to_string(path) {
            if current != original {
                if attempt == 2 {
                    return Err("models.json 正在被其它程序修改，稍后重试".to_string());
                }
                continue;
            }
        }
        if path.exists() {
            backup(path);
        }
        replace_file(path, &text).map_err(|error| format!("写 models.json 失败：{error}"))?;
        return Ok((id, "ours"));
    }
    Err("models.json 一直在变，稍后重试".to_string())
}

/// 从 WorkBuddy 里摘掉本程序为这个端口写的条目。只动带标记的，手写的不碰。
pub fn remove_local(port: u16) -> usize {
    remove_local_in(&models_path(), port)
}

fn remove_local_in(path: &Path, port: u16) -> usize {
    let _guard = WRITE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    for attempt in 0..3 {
        let Ok(original) = fs::read_to_string(path) else {
            return 0;
        };
        let Ok(document) = serde_json::from_str::<Value>(&original) else {
            return 0;
        };
        let (list, mut wrapper) = match document {
            Value::Array(items) => (items, None),
            Value::Object(object) => {
                let items = object
                    .get("models")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                (items, Some(object))
            }
            _ => return 0,
        };
        let removed: Vec<String> = list
            .iter()
            .filter(|item| is_ours_local(item) && port_of_url(item) == Some(port))
            .filter_map(|item| item.get("id").and_then(Value::as_str).map(str::to_string))
            .collect();
        if removed.is_empty() {
            return 0;
        }
        let kept: Vec<Value> = list
            .into_iter()
            .filter(|item| !(is_ours_local(item) && port_of_url(item) == Some(port)))
            .collect();

        let text = match wrapper.as_mut() {
            Some(object) => {
                object.insert("models".into(), Value::Array(kept));
                if let Some(available) = object
                    .get_mut("availableModels")
                    .and_then(Value::as_array_mut)
                {
                    available.retain(|value| {
                        value
                            .as_str()
                            .map(|value| !removed.iter().any(|gone| gone == value))
                            .unwrap_or(true)
                    });
                }
                serde_json::to_string_pretty(&Value::Object(object.clone()))
            }
            None => serde_json::to_string_pretty(&Value::Array(kept)),
        };
        let Ok(text) = text else {
            return 0;
        };
        if let Ok(current) = fs::read_to_string(path) {
            if current != original {
                if attempt == 2 {
                    return 0;
                }
                continue;
            }
        }
        backup(path);
        if replace_file(path, &text).is_err() {
            return 0;
        }
        log_line(&format!(
            "本地 AI（:{port}）从 models.json 摘掉 {} 条：{}",
            removed.len(),
            removed.join(", ")
        ));
        return removed.len();
    }
    0
}

// ---------------------------------------------------------------------------
// 远端渠道（自带 apiKey 的平台）一键配置到 WorkBuddy
// ---------------------------------------------------------------------------
//
// Croli 这类渠道不在本机：模型挂在它自己的 OpenAI 兼容网关上
// （`https://ds.croli.net/v1`），凭据是一把长期的 `sk-` key。
// 这里只负责把「已经验证可用的模型清单」写进 models.json：
// 同一个渠道重复注入只留最新一轮；删账号时整批摘掉。

fn is_ours_channel(item: &Value, owner: &str) -> bool {
    item.get(LOCAL_OWNER_FIELD).and_then(Value::as_str) == Some(owner)
}

/// 写进 `models.json` 的一条模型：除了 id / 展示名，还可以带上上游声明的
/// 上下文与输出上限、图片输入能力。留空的字段不写，WorkBuddy 会按「跟随
/// 供应商默认」处理（自定义模型上下文缺省只有约 200K 的自动压缩窗口）。
#[derive(Debug, Clone)]
pub struct ChannelSpec {
    pub id: String,
    pub name: String,
    pub max_input_tokens: Option<u64>,
    pub max_output_tokens: Option<u64>,
    pub supports_images: bool,
    /// 是否启用思考档位；开启后 WorkBuddy 才会向该模型发送 `reasoning_effort`。
    pub supports_reasoning: bool,
    /// 写进条目的 `reasoning` 对象（`defaultEffort` / `supportedEfforts` / `canDisableThinking`）。
    pub reasoning: Option<Value>,
}

impl ChannelSpec {
    pub fn plain(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            max_input_tokens: None,
            max_output_tokens: None,
            supports_images: false,
            supports_reasoning: false,
            reasoning: None,
        }
    }
}

/// 把某个远端渠道的模型写进 `models.json`（覆盖上一轮同名渠道的条目）。
///
/// `models` 是上游 `/v1/models` 给出的 `(id, 显示名)`。空清单直接返回 0 且
/// **不动文件** —— 空清单多半是凭据失效或接口变了，这时候把用户已有条目清掉更糟。
pub fn inject_channel(
    owner: &str,
    vendor: &str,
    url: &str,
    api_key: &str,
    models: &[(String, String)],
) -> Result<usize, String> {
    inject_channel_in(&models_path(), owner, vendor, url, api_key, models)
}

fn inject_channel_in(
    path: &Path,
    owner: &str,
    vendor: &str,
    url: &str,
    api_key: &str,
    models: &[(String, String)],
) -> Result<usize, String> {
    let specs: Vec<ChannelSpec> = models
        .iter()
        .map(|(id, display)| ChannelSpec::plain(id.clone(), display.clone()))
        .collect();
    inject_channel_with(path, owner, vendor, url, api_key, &specs, true)
}

/// 同 `inject_channel`，但条目的 `id` 直接用上游模型名、不加 `owner/` 前缀。
///
/// WorkBuddy 发请求时会把条目 `id` 原样当作请求体的 `model`；上游只认裸模型名、
/// 见到 `owner/xxx` 会回 403 `Model not allowed` 时走这条路径。与其它条目同名
/// （忽略大小写）的模型直接跳过：加后缀上游同样拒收，覆盖又会破坏用户自己的配置。
pub fn inject_channel_plain(
    owner: &str,
    vendor: &str,
    url: &str,
    api_key: &str,
    models: &[ChannelSpec],
) -> Result<usize, String> {
    inject_channel_plain_in(&models_path(), owner, vendor, url, api_key, models)
}

fn inject_channel_plain_in(
    path: &Path,
    owner: &str,
    vendor: &str,
    url: &str,
    api_key: &str,
    models: &[ChannelSpec],
) -> Result<usize, String> {
    inject_channel_with(path, owner, vendor, url, api_key, models, false)
}

fn inject_channel_with(
    path: &Path,
    owner: &str,
    vendor: &str,
    url: &str,
    api_key: &str,
    models: &[ChannelSpec],
    prefixed: bool,
) -> Result<usize, String> {
    if models.is_empty() {
        return Ok(0);
    }
    let _guard = WRITE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    for attempt in 0..3 {
        let original = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => "[]".to_string(),
            Err(error) => return Err(format!("读 models.json 失败：{error}")),
        };
        let document: Value = serde_json::from_str(&original)
            .map_err(|error| format!("models.json 不是合法 JSON，没有改动：{error}"))?;
        let (list, mut wrapper) = match document {
            Value::Array(items) => (items, None),
            Value::Object(object) => {
                let items = object
                    .get("models")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                (items, Some(object))
            }
            _ => return Err("models.json 结构不认识，没有改动".to_string()),
        };

        // 旧一轮的条目（包括被删掉的模型）先整批摘掉，再按这一轮写回去。
        let stale: Vec<String> = list
            .iter()
            .filter(|item| is_ours_channel(item, owner))
            .filter_map(|item| item.get("id").and_then(Value::as_str).map(str::to_string))
            .collect();
        let mut kept: Vec<Value> = list
            .into_iter()
            .filter(|item| !is_ours_channel(item, owner))
            .collect();

        let mut taken: std::collections::HashSet<String> = kept
            .iter()
            .filter_map(|item| item.get("id").and_then(Value::as_str).map(str::to_string))
            .collect();

        let mut written = 0usize;
        let mut new_ids: Vec<String> = Vec::with_capacity(models.len());
        for spec in models {
            let model_id = &spec.id;
            let display = &spec.name;
            let id = if prefixed {
                let mut id = format!("{owner}/{model_id}");
                // 用户自己配过同名条目：不覆盖，也不跳过这一个模型 —— 加后缀区分。
                while taken.contains(&id) {
                    id.push('~');
                }
                id
            } else {
                // WorkBuddy 按 id 精确匹配（区分大小写），只有完全同名才需要让路。
                let clean = model_id.trim();
                if clean.is_empty()
                    || clean.contains('/')
                    || clean.chars().any(char::is_whitespace)
                    || taken.contains(clean)
                {
                    continue;
                }
                clean.to_string()
            };
            taken.insert(id.clone());
            new_ids.push(id.clone());
            let mut entry = serde_json::json!({
                "id": id,
                "name": display,
                "vendor": vendor,
                "url": url,
                "apiKey": api_key,
                "supportsToolCall": true,
                "supportsImages": spec.supports_images,
                "supportsReasoning": spec.supports_reasoning,
                "useCustomProtocol": false,
                LOCAL_OWNER_FIELD: owner,
            });
            if let Some(limit) = spec.max_input_tokens {
                entry["maxInputTokens"] = serde_json::json!(limit);
            }
            if let Some(limit) = spec.max_output_tokens {
                entry["maxOutputTokens"] = serde_json::json!(limit);
            }
            if spec.supports_reasoning {
                if let Some(reasoning) = &spec.reasoning {
                    entry["reasoning"] = reasoning.clone();
                }
            }
            kept.push(entry);
            written += 1;
        }

        let text = match wrapper.as_mut() {
            Some(object) => {
                object.insert("models".into(), Value::Array(kept));
                if let Some(available) = object
                    .get_mut("availableModels")
                    .and_then(Value::as_array_mut)
                {
                    available.retain(|value| {
                        value
                            .as_str()
                            .map(|value| !stale.iter().any(|gone| gone == value))
                            .unwrap_or(true)
                    });
                    for id in &new_ids {
                        if !available.iter().any(|value| value.as_str() == Some(id.as_str())) {
                            available.push(Value::String(id.clone()));
                        }
                    }
                }
                serde_json::to_string_pretty(&Value::Object(object.clone()))
            }
            None => serde_json::to_string_pretty(&Value::Array(kept)),
        };
        let Ok(text) = text else {
            return Err("序列化 models.json 失败".to_string());
        };
        if let Ok(current) = fs::read_to_string(&path) {
            if current != original {
                if attempt == 2 {
                    return Err("models.json 正在被其它程序修改，稍后重试".to_string());
                }
                continue;
            }
        }
        if path.exists() {
            backup(path);
        }
        replace_file(path, &text).map_err(|error| format!("写 models.json 失败：{error}"))?;
        log_line(&format!(
            "渠道 {owner} 写入 {written} 条模型；替换掉上一轮 {} 条",
            stale.len()
        ));
        return Ok(written);
    }
    Err("models.json 一直在变，稍后重试".to_string())
}

/// 摘掉某个远端渠道写过的全部条目（删账号 / 关渠道时用）。只动带标记的。
pub fn remove_channel(owner: &str) -> usize {
    remove_channel_in(&models_path(), owner)
}

fn remove_channel_in(path: &Path, owner: &str) -> usize {
    let _guard = WRITE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    for attempt in 0..3 {
        let Ok(original) = fs::read_to_string(&path) else {
            return 0;
        };
        let Ok(document) = serde_json::from_str::<Value>(&original) else {
            return 0;
        };
        let (list, mut wrapper) = match document {
            Value::Array(items) => (items, None),
            Value::Object(object) => {
                let items = object
                    .get("models")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                (items, Some(object))
            }
            _ => return 0,
        };
        let removed: Vec<String> = list
            .iter()
            .filter(|item| is_ours_channel(item, owner))
            .filter_map(|item| item.get("id").and_then(Value::as_str).map(str::to_string))
            .collect();
        if removed.is_empty() {
            return 0;
        }
        let kept: Vec<Value> = list
            .into_iter()
            .filter(|item| !is_ours_channel(item, owner))
            .collect();
        let text = match wrapper.as_mut() {
            Some(object) => {
                object.insert("models".into(), Value::Array(kept));
                if let Some(available) = object
                    .get_mut("availableModels")
                    .and_then(Value::as_array_mut)
                {
                    available.retain(|value| {
                        value
                            .as_str()
                            .map(|value| !removed.iter().any(|gone| gone == value))
                            .unwrap_or(true)
                    });
                }
                serde_json::to_string_pretty(&Value::Object(object.clone()))
            }
            None => serde_json::to_string_pretty(&Value::Array(kept)),
        };
        let Ok(text) = text else {
            return 0;
        };
        if let Ok(current) = fs::read_to_string(&path) {
            if current != original {
                if attempt == 2 {
                    return 0;
                }
                continue;
            }
        }
        backup(path);
        if replace_file(path, &text).is_err() {
            return 0;
        }
        log_line(&format!(
            "渠道 {owner} 从 models.json 摘掉 {} 条",
            removed.len()
        ));
        return removed.len();
    }
    0
}

/// `models.json` 里这个渠道当前写了几条（界面显示用）。
pub fn channel_count(owner: &str) -> usize {
    channel_count_in(&models_path(), owner)
}

/// `models.json` 里这个渠道当前写着的原始条目（迁移时对照快照元数据判断要不要重写）。
pub fn channel_entries(owner: &str) -> Vec<Value> {
    read_list(&models_path())
        .into_iter()
        .filter(|item| is_ours_channel(item, owner))
        .collect()
}

fn channel_count_in(path: &Path, owner: &str) -> usize {
    read_list(path)
        .iter()
        .filter(|item| is_ours_channel(item, owner))
        .count()
}

/// `models.json` 里这个渠道当前写着的模型 id（去掉 `owner/` 前缀，`~` 后缀也去掉）。
/// 给需要「只改其中一个模型」的渠道用：拿它算新集合，再整体交回 `inject_channel`。
pub fn channel_models(owner: &str) -> Vec<String> {
    channel_models_in(&models_path(), owner)
}

fn channel_models_in(path: &Path, owner: &str) -> Vec<String> {
    let prefix = format!("{owner}/");
    let mut out = Vec::new();
    for item in read_list(path) {
        if !is_ours_channel(&item, owner) {
            continue;
        }
        let Some(id) = item.get("id").and_then(Value::as_str) else {
            continue;
        };
        let model = id.strip_prefix(&prefix).unwrap_or(id).trim_end_matches('~');
        if !model.is_empty() {
            out.push(model.to_string());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn temp_models(content: Value) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("wb-models-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).expect("建临时目录");
        let path = dir.join("models.json");
        fs::write(&path, serde_json::to_string_pretty(&content).unwrap()).expect("写测试配置");
        path
    }

    #[test]
    fn prune_only_touches_the_given_port() {
        let path = temp_models(json!([
            {"id": "OC · Big Pickle", "url": "http://127.0.0.1:41980/v1/chat/completions"},
            {"id": "wbai/hy3", "url": "http://127.0.0.1:8799/v1/chat/completions"},
            {"id": "deepseek-chat", "url": "http://127.0.0.1:8800/v1/chat/completions"},
            {"id": "custom", "url": "https://api.example.com/v1/chat/completions"}
        ]));

        let removed = prune_in(&path, 41980);
        assert_eq!(removed, vec!["OC · Big Pickle".to_string()]);

        let left: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let ids: Vec<&str> = left
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].as_str().unwrap())
            .collect();
        // 别的端口、别的渠道、用户手写的一条都不能动
        assert_eq!(ids, vec!["wbai/hy3", "deepseek-chat", "custom"]);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn prune_keeps_available_models_in_sync() {
        let path = temp_models(json!({
            "models": [
                {"id": "wbai/hy3", "url": "http://127.0.0.1:8799/v1/chat/completions"},
                {"id": "custom", "url": "https://api.example.com/v1/chat/completions"}
            ],
            "availableModels": ["wbai/hy3", "custom"]
        }));

        let removed = prune_in(&path, 8799);
        assert_eq!(removed.len(), 1);

        let left: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(left["models"].as_array().unwrap().len(), 1);
        assert_eq!(left["availableModels"], json!(["custom"]));
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn prune_is_noop_when_nothing_matches() {
        let path = temp_models(json!([
            {"id": "custom", "url": "https://api.example.com/v1/chat/completions"}
        ]));
        let before = fs::read_to_string(&path).unwrap();
        assert!(prune_in(&path, 8901).is_empty());
        assert_eq!(fs::read_to_string(&path).unwrap(), before, "没有匹配项时不该重写文件");
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn broken_json_is_left_alone() {
        let dir = std::env::temp_dir().join(format!("wb-models-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).expect("建临时目录");
        let path = dir.join("models.json");
        fs::write(&path, "{ not json").unwrap();
        assert!(prune_in(&path, 8799).is_empty());
        assert_eq!(fs::read_to_string(&path).unwrap(), "{ not json");
        let _ = fs::remove_dir_all(&dir);
    }

    /// 总开关关闭 → 摘掉但暂存；重新打开 → 原样贴回。这条链路要是断了，
    /// 用户关一次开关就等于丢掉十几条自己配的模型。
    #[test]
    fn detach_stashes_entries_and_restore_puts_them_back() {
        let dir = std::env::temp_dir().join(format!("wb-models-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).expect("建临时目录");
        let path = dir.join("models.json");
        let stash = dir.join("stash.json");
        fs::write(
            &path,
            serde_json::to_string_pretty(&json!([
                {"id": "gemini/gemini-4-hydrogen", "url": "http://127.0.0.1:8901/v1/chat/completions", "vendor": "Google Gemini"},
                {"id": "wbai/hy3", "url": "http://127.0.0.1:8799/v1/chat/completions"},
                {"id": "custom", "url": "https://api.example.com/v1/chat/completions"}
            ]))
            .unwrap(),
        )
        .expect("写测试配置");

        let removed = detach_in(&path, &stash, 8901);
        assert_eq!(removed, vec!["gemini/gemini-4-hydrogen".to_string()]);
        let left: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(left.as_array().unwrap().len(), 2, "只摘 8901 的那一条");

        let restored = restore_in(&path, &stash);
        assert_eq!(restored, 1);
        let back: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let ids: Vec<&str> = back
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].as_str().unwrap())
            .collect();
        assert!(ids.contains(&"gemini/gemini-4-hydrogen"), "暂存的条目应贴回");
        assert!(!stash.exists(), "贴回后暂存文件应清掉");
        assert_eq!(restore_in(&path, &stash), 0, "重复恢复不能重复添加");
        let _ = fs::remove_dir_all(&dir);
    }

    // ── 本地 AI 一键配置 ────────────────────────────────────────────────────

    #[test]
    fn inject_local_writes_one_entry_and_is_idempotent() {
        let path = temp_models(json!([]));
        let (id, state) = upsert_local(&path, 8081, "mlx-community/Qwen3-1.7B-4bit", "Qwen3-1.7B-4bit")
            .expect("应写入");
        assert_eq!(state, "ours");
        assert_eq!(id, "mlx-community/Qwen3-1.7B-4bit");

        let list: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let items = list.as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["url"], json!("http://127.0.0.1:8081/v1/chat/completions"));
        assert_eq!(items[0]["apiKey"], json!("local"));
        assert_eq!(items[0]["name"], json!("本地 · Qwen3-1.7B-4bit"));

        // 再点一次：还是只有一条，id 不变（名字跟随后端当前的模型名刷新）
        let (again, _) = upsert_local(&path, 8081, "mlx-community/Qwen3-1.7B-4bit", "Qwen3").unwrap();
        assert_eq!(again, id);
        let list: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(list.as_array().unwrap().len(), 1);
        assert_eq!(local_state_in(&path, 8081, "mlx-community/Qwen3-1.7B-4bit"), "ours");
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn inject_local_leaves_a_hand_written_entry_alone() {
        // 用户在自定义模型里手写过同一个后端：能用，但不归本程序管
        let path = temp_models(json!([
            {"id": "mlx-community/Qwen3-1.7B-4bit", "name": "我自己的", "url": "http://127.0.0.1:8081/v1/chat/completions"}
        ]));
        let (id, state) = upsert_local(&path, 8081, "mlx-community/Qwen3-1.7B-4bit", "Qwen3").unwrap();
        assert_eq!(state, "present");
        assert_eq!(id, "mlx-community/Qwen3-1.7B-4bit");
        let list: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(list.as_array().unwrap().len(), 1, "不能重复写一条");
        assert_eq!(list[0]["name"], json!("我自己的"), "手写条目的字段不能改");
        // 手写条目也不该被移除按钮删掉
        assert_eq!(remove_local_in(&path, 8081), 0);
        assert_eq!(local_state_in(&path, 8081, "mlx-community/Qwen3-1.7B-4bit"), "present");
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn same_model_on_two_ports_gets_a_port_suffix() {
        let path = temp_models(json!([
            {"id": "qwen3", "name": "别的程序的", "url": "http://127.0.0.1:8081/v1/chat/completions"}
        ]));
        let (id, state) = upsert_local(&path, 18080, "qwen3", "qwen3").unwrap();
        assert_eq!(state, "ours");
        assert_eq!(id, "qwen3@18080", "id 撞了要加端口后缀，不能吞掉另一条");
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn remove_local_only_drops_ours_and_keeps_available_models_in_sync() {
        let path = temp_models(json!({
            "models": [
                {"id": "qwen3", "name": "本地 · qwen3", "url": "http://127.0.0.1:8081/v1/chat/completions", "wbCheckinOwner": "local-ai"},
                {"id": "custom", "url": "https://api.example.com/v1/chat/completions"}
            ],
            "availableModels": ["qwen3", "custom"]
        }));
        assert_eq!(local_state_in(&path, 8081, "qwen3"), "ours");
        assert_eq!(remove_local_in(&path, 8081), 1);
        let left: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(left["models"].as_array().unwrap().len(), 1);
        assert_eq!(left["availableModels"], json!(["custom"]));
        assert_eq!(local_state_in(&path, 8081, "qwen3"), "off");
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn channel_inject_is_idempotent_and_only_touches_its_own_entries() {
        let path = temp_models(json!([
            {"id": "deepseek-chat", "name": "自己的", "url": "https://api.deepseek.com/v1/chat/completions"}
        ]));
        let url = "https://gateway.example/v1/chat/completions";
        let first = vec![
            ("deepseek-v4".to_string(), "DeepSeek V4".to_string()),
            ("glm-5".to_string(), "GLM-5".to_string()),
        ];
        assert_eq!(inject_channel_in(&path, "croli", "Croli", url, "sk-1", &first).unwrap(), 2);
        assert_eq!(channel_count_in(&path, "croli"), 2);

        // 第二轮少一个模型：上一轮多出来的那条要被摘掉，自己的条目不能动
        let second = vec![("glm-5".to_string(), "GLM-5".to_string())];
        assert_eq!(inject_channel_in(&path, "croli", "Croli", url, "sk-2", &second).unwrap(), 1);
        let list: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let items = list.as_array().unwrap();
        assert_eq!(items.len(), 2, "自己的 1 条 + 渠道的 1 条");
        assert!(items.iter().any(|item| item["id"] == json!("deepseek-chat")));
        assert!(items.iter().any(|item| item["id"] == json!("croli/glm-5") && item["apiKey"] == json!("sk-2")));

        // 空清单不清已有条目（凭据失效时别把用户配置抹掉）
        assert_eq!(inject_channel_in(&path, "croli", "Croli", url, "sk-2", &[]).unwrap(), 0);
        assert_eq!(channel_count_in(&path, "croli"), 1);

        assert_eq!(remove_channel_in(&path, "croli"), 1);
        assert_eq!(channel_count_in(&path, "croli"), 0);
        let left: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(left.as_array().unwrap().len(), 1);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn channel_inject_keeps_hand_written_namesakes() {
        let path = temp_models(json!([
            {"id": "croli/glm-5", "name": "我手写的", "url": "https://other.example/v1/chat/completions"}
        ]));
        let models = vec![("glm-5".to_string(), "GLM-5".to_string())];
        assert_eq!(
            inject_channel_in(&path, "croli", "Croli", "https://gateway.example/v1/chat/completions", "sk", &models)
                .unwrap(),
            1
        );
        let list: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let items = list.as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["name"], json!("我手写的"), "手写条目原样保留");
        assert_eq!(items[1]["id"], json!("croli/glm-5~"), "撞名加后缀，不覆盖");
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn channel_models_strips_owner_prefix_and_trailing_tilde() {
        let path = temp_models(json!([
            {"id": "deepseek-chat", "name": "自己的", "url": "https://api.deepseek.com/v1/chat/completions"},
            {"id": "maas/a", "name": "A", "url": "https://x/v1/chat/completions", "wbCheckinOwner": "maas"},
            {"id": "maas/b~", "name": "B", "url": "https://x/v1/chat/completions", "wbCheckinOwner": "maas"},
            {"id": "croli/glm-5", "name": "GLM-5", "url": "https://y/v1/chat/completions", "wbCheckinOwner": "croli"}
        ]));
        assert_eq!(channel_models_in(&path, "maas"), vec!["a".to_string(), "b".to_string()]);
        assert_eq!(channel_models_in(&path, "croli"), vec!["glm-5".to_string()]);
        assert!(channel_models_in(&path, "nobody").is_empty());
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn channel_plain_inject_writes_bare_ids_and_skips_namesakes() {
        let path = temp_models(json!([
            {"id": "deepseek-chat", "name": "自己的", "url": "https://api.deepseek.com/v1/chat/completions"},
            {"id": "GLM-5.2", "name": "自己的 GLM", "url": "https://ark.example/v3"},
            {"id": "maas/old-model", "name": "旧条目", "url": "https://maas-api.antdigital.com/v1/chat/completions", "wbCheckinOwner": "maas"}
        ]));
        let url = "https://maas-api.antdigital.com/v1/chat/completions";
        let models = vec![
            ChannelSpec {
                id: "deepseek-v4".to_string(),
                name: "DeepSeek V4".to_string(),
                max_input_tokens: Some(1_000_000),
                max_output_tokens: Some(384_000),
                supports_images: true,
                supports_reasoning: true,
                reasoning: Some(json!({
                    "canDisableThinking": false,
                    "defaultEffort": "low",
                    "supportedEfforts": ["low", "high", "max"]
                })),
            },
            ChannelSpec::plain("deepseek-chat", "DeepSeek Chat"),
            ChannelSpec::plain("glm-5.2", "GLM-5.2"),
        ];
        assert_eq!(inject_channel_plain_in(&path, "maas", "MaaS", url, "sk", &models).unwrap(), 2);
        let list: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let items = list.as_array().unwrap();
        assert_eq!(items.len(), 4, "自己的 2 条 + 裸 id 的 2 条");
        assert!(items.iter().any(|item| item["id"] == json!("deepseek-chat") && item["name"] == json!("自己的")));
        assert!(items.iter().any(|item| item["id"] == json!("GLM-5.2") && item["name"] == json!("自己的 GLM")));
        assert!(items.iter().any(|item| item["id"] == json!("deepseek-v4") && item["wbCheckinOwner"] == json!("maas")));
        assert!(items.iter().any(|item| item["id"] == json!("glm-5.2")), "仅大小写不同可以共存（WorkBuddy 精确匹配 id）");
        assert!(!items.iter().any(|item| item["id"] == json!("maas/old-model")), "旧的前缀条目被摘掉");
        let v4 = items.iter().find(|item| item["id"] == json!("deepseek-v4")).unwrap();
        assert_eq!(v4["maxInputTokens"], json!(1_000_000));
        assert_eq!(v4["maxOutputTokens"], json!(384_000));
        assert_eq!(v4["supportsImages"], json!(true));
        assert_eq!(v4["supportsReasoning"], json!(true));
        assert_eq!(v4["reasoning"]["defaultEffort"], json!("low"));
        assert_eq!(v4["reasoning"]["supportedEfforts"], json!(["low", "high", "max"]));
        assert_eq!(v4["reasoning"]["canDisableThinking"], json!(false));
        let plain_entry = items.iter().find(|item| item["id"] == json!("glm-5.2")).unwrap();
        assert!(plain_entry.get("maxInputTokens").is_none(), "无元数据的渠道不凭空写上限");
        assert_eq!(plain_entry["supportsImages"], json!(false));
        assert_eq!(plain_entry["supportsReasoning"], json!(false));
        assert!(plain_entry.get("reasoning").is_none(), "不启用思考的条目不写 reasoning");
        assert_eq!(channel_models_in(&path, "maas"), vec!["deepseek-v4".to_string(), "glm-5.2".to_string()]);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }
}
