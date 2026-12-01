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
//! 判据有两条：
//!
//! - 条目的 `url` 指向本应用的本地端点，而该端点当前没有服务在监听 —— 死链，删掉；
//! - 渠道的总开关被用户关掉了（目前只有自定义模型 `8901` 有这个开关）。这种渠道
//!   端口还在听，但用户明确表示「不要写进来」，所以同样要清 —— 否则面板上写着
//!   「已关闭」、WorkBuddy 的模型列表里却还能选到，比留着死链更让人困惑。用户手写的模型、别的程序（`18900` 的 OFM 网关、`8800` 的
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
fn log_line(text: &str) {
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
fn log_line(text: &str) {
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

/// 关闭总开关时暂存的条目。文件本身留在 `~/.wb-checkin` 下，
/// 关掉后马上又打开（或关闭状态下重启应用）都能原样贴回去。
pub fn stash_path() -> PathBuf {
    crate::paths::data_dir().join("models-stash.json")
}

/// 总开关关闭时用：把指向 `port` 的条目**先整套存起来**再摘掉。
///
/// 为什么不能直接 `prune_port`：这套渠道里有一部分条目不是本程序按 provider 前缀
/// 写的 —— 自填 key 的渠道，id 就是上游模型名（`auto`、`gemini/...`）、vendor 是
/// 上游厂商名，没有可识别的前缀。直接删掉，重新打开开关时 inject 只能重造三个
/// 网页平台的条目，剩下十几条再也回不来，等于开关吃掉一次用户配置。
///
/// 所以关闭时留一份完整对象，打开时按原样贴回去（`restore_stash`）。
pub fn detach_port(port: u16) -> Vec<String> {
    detach_in(&models_path(), &stash_path(), port)
}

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

/// 总开关重新打开时：把 stash 里的条目贴回 models.json（按 id 去重），返回贴回条数。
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

/// 巡查三个端点：谁没在跑 —— 或者被总开关关掉了 —— 就把指向它的条目清掉。
/// 返回 `(端口, 删除条数)`。
pub fn prune_dead() -> Vec<(u16, usize)> {
    let mut report = Vec::new();
    for (port, name) in ENDPOINTS {
        // 8901 是常驻网关：「端口在听」不等于「用户开着它」。自定义模型的总开关
        // 关掉后，这套渠道就不该在 WorkBuddy 里留条目 —— 否则别处再写一次就复活了，
        // 面板上显示的是「已关闭」，模型列表里却还能选，比不清理更糟。
        let master_off = *port == 8901 && !crate::paths::load_config().freehub_inject;
        let reason = if master_off {
            Some("总开关已关闭")
        } else if port_dead(*port) {
            Some("没有在运行")
        } else {
            None
        };
        let Some(reason) = reason else {
            continue;
        };
        let removed = if master_off {
            // 这类条目也要先暂存：可能是关闭期间又被别处写进来的，重新打开时应原样回来。
            detach_port(*port)
        } else {
            prune_port(*port)
        };
        if removed.is_empty() {
            continue;
        }
        log_line(&format!(
            "{name}（:{port}）{reason}，从 models.json 摘掉 {} 个条目：{}",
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
}
