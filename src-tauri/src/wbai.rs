//! 国际版 WorkBuddy AI 摆渡（WB AI Relay）。
//!
//! 定位：把**国际版账号**的模型额度摆渡给国内版 WorkBuddy 用。国内版账户不动、
//! 不占积分，模型下拉里多一条走自己国际账号的模型。
//!
//! 与 `ferry` 的区别：ferry 靠内置 Node sidecar 去驱动 opencode，本模块**全部是本进程内的
//! Rust 实现** —— 不依赖任何外部运行时，所以在 `.app` 里能直接分发，Windows 侧同样可跑。
//!
//! ## 协议（2026-10-29 实测，非推测，改之前先读）
//!
//! 国际版**没有公开开发者 API**，只有私有接口。整套流程可以自己走一遍，**不需要碰客户端
//! 的 `keyblob`**（那是 Keychain 包装的加密登录态，本模块一律不读）：
//!
//! ```text
//! POST {API}/v2/plugin/auth/state?platform=web   → { state, authUrl }
//!      浏览器打开 authUrl，用户登录
//! GET  {API}/v2/plugin/auth/token?state=...      → accessToken / refreshToken
//! POST {API}/v2/plugin/auth/token/refresh        → 头 X-Refresh-Token
//! POST {API}/v2/chat/completions                 → OpenAI 格式对话
//! ```
//!
//! `/v2/plugin` 这个前缀是 asar 里 `prefixPath` 常量，也是整件事唯一的坎：
//! 少了它 `/v2/auth/state` 会 404。
//!
//! ## 上游的三条硬性要求（少一条就是 400）
//!
//! 1. **只接受 `stream:true`**，非流式返回 `11101`。所以本模块对上游永远发流式，
//!    客户端要非流式时由 `aggregate()` 把 SSE 聚合成标准 `chat.completion`。
//! 2. **`messages[0]` 必须是 `system`**，否则 `11128 first message is not system prompt`。
//! 3. **必须带整套客户端指纹头**（UA 双写、`X-Conversation-*`、`acp-connection-id`、
//!    `traceparent`/`b3` 等），否则 `11128 request illegal`（提示「不是官方客户端发出的」）。
//!
//! ## 安全口径
//!
//! 转发口只绑回环。token 由本进程独立 OAuth 获得（与官方客户端的登录态互不影响，
//! 不会把它挤下线），落盘 0600。开关默认关闭，只能由用户显式启动。

use bytes::Bytes;
use futures_util::{StreamExt, TryStreamExt};
use http_body_util::{combinators::BoxBody, BodyExt, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::sync::OnceLock;
use std::time::Duration;

use crate::paths;

const PORT: u16 = 8799;
/// 国际版后端。国内域名直连最稳，见 `client()` 的说明。
const API: &str = "https://www.workbuddy.ai";
/// 请求头里伪装成官方客户端用的版本号。客户端升级后可同步改，不影响功能。
const IDE_VERSION: &str = "5.7.6";
/// 上游强制要求首条消息是 system；客户端没给就补这一条。
const DEFAULT_SYSTEM: &str =
    "You are WorkBuddy, a helpful AI assistant. Answer in the user's language.";
/// 登录会话有效期。用户在浏览器里登录一般 1 分钟内完成。
const LOGIN_TIMEOUT_SECONDS: i64 = 300;

/// 内置兜底清单：读不到国际版客户端的模型缓存时才用它，免得面板空着。
/// 真正的清单以客户端缓存里的产品配置为准，见 `catalog()`。
const BUILTIN: [&str; 9] = [
    "deepseek-v4.1-flash",
    "deepseek-v4.1-flash-sg",
    "deepseek-v4-pro",
    "hy3",
    "glm-5.3",
    "glm-5.3-flash",
    "minimax-m3.1-flash",
    "gpt-6-luna",
    "gpt-5.6-luna",
];

/// 导入到 models.json 的 id 前缀。带上它，国际版的 `glm-5.3` 就不会和你自己
/// 配的 `glm-5.3`（别的转发口）撞 id；转发时由 `strip_client_prefix` 再剥掉。
const CLIENT_PREFIX: &str = "wbai/";

/// 我们自己写进 models.json 的条目靠这个字段认领，只增删自己放的，用户手写的一条不动。
const OWNER_FIELD: &str = "wbaiOwner";
const OWNER: &str = "wbai-v1";

/// 探测结论缓存多久。模型能不能用是账号态问题，10 分钟内不会变。
const PROBE_TTL_MS: i64 = 10 * 60 * 1000;

// ---------------------------------------------------------------------------
// 目录与文件
// ---------------------------------------------------------------------------

pub fn data_dir() -> PathBuf {
    paths::data_dir().join("wbai")
}

fn token_file() -> PathBuf {
    data_dir().join("token.json")
}

fn enabled_marker() -> PathBuf {
    data_dir().join("enabled")
}

fn log_file() -> PathBuf {
    data_dir().join("wbai.log")
}

fn ensure_dir() -> Result<(), String> {
    paths::ensure_private_dir(&data_dir()).map_err(|error| format!("创建目录失败：{error}"))
}

/// 写一行日志。取不到文件就静默 —— 日志写不进去不该让功能失败。
fn log_line(text: &str) {
    let stamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    if let Ok(mut file) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_file())
    {
        let _ = writeln!(file, "[{stamp}] {text}");
    }
}

// ---------------------------------------------------------------------------
// HTTP 客户端
// ---------------------------------------------------------------------------

/// 访问上游用的客户端。
///
/// **必须 `no_proxy()`**：reqwest 默认吃 `HTTP(S)_PROXY` 或系统代理，而本机系统代理指向
/// 一个国外出口，走它时带 tools 的大请求和 SSE 长连接会被 TLS 层直接切断，症状是
/// `<urlopen error EOF occurred in violation of protocol>` / 「502 upstream unreachable」。
/// 这个坑在 Python 版上踩过一次，别退回去。
fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(600))
            .build()
            .expect("构建上游客户端失败")
    })
}

/// 短超时客户端：只用于登录/刷新这类元信息接口。
fn meta_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(25))
            .build()
            .expect("构建登录客户端失败")
    })
}

// ---------------------------------------------------------------------------
// 客户端指纹头
// ---------------------------------------------------------------------------

/// 32 位十六进制随机串（trace/span 用）。用 uuid 去掉横线，不额外引 rand。
fn hex32() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

fn hex16() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..16].to_string()
}

/// 构造一整套官方客户端请求头。
///
/// 这些头每一个都是实测出来的：只带 `X-Product` / `X-IDE-*` 而缺 UA、`X-Conversation-*`、
/// trace 系列时，上游返回 `11128 request illegal`，displayTips 明说「可能不是官方客户端发出的」。
/// 其中 **User-Agent 也是判据之一**，别以为换掉无所谓。
///
/// `conversation` 是这个请求所属的会话 id：上游按它做 prompt cache 与风控计数，
/// 每条请求都换新 id 等于每轮都开新对话 —— 长上下文会越用越慢。传 `None` 表示
/// 单次探测请求（不需要会话连续性）。
fn upstream_headers(token: &str, conversation: Option<&str>) -> reqwest::header::HeaderMap {
    use reqwest::header::{HeaderMap, HeaderName, HeaderValue};

    let trace = hex32();
    let span = hex16();
    let parent = hex16();
    let ua = format!("WorkBuddy/{IDE_VERSION} WorkBuddy/{IDE_VERSION}");
    let conversation = conversation
        .map(str::to_string)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

    let pairs: Vec<(&str, String)> = vec![
        ("Authorization", format!("Bearer {token}")),
        ("User-Agent", ua),
        ("Accept", "application/json".into()),
        ("x-requested-with", "XMLHttpRequest".into()),
        ("X-Product", "SaaS".into()),
        ("X-IDE-Type", "WorkBuddy".into()),
        ("X-IDE-Name", "WorkBuddy".into()),
        ("X-IDE-Version", IDE_VERSION.into()),
        ("X-Private-Data", "true".into()),
        ("X-Conversation-ID", conversation.clone()),
        ("X-Conversation-Request-ID", uuid::Uuid::new_v4().to_string()),
        ("acp-connection-id", conversation),
        ("X-Conversation-Message-ID", uuid::Uuid::new_v4().to_string()),
        ("X-Request-ID", uuid::Uuid::new_v4().to_string()),
        ("X-Agent-Intent", "craft".into()),
        ("X-Agent-Purpose", "conversation".into()),
        ("x-codebuddy-request", "1".into()),
        ("traceparent", format!("00-{trace}-{span}-01")),
        ("b3", format!("{trace}-{span}-1-{parent}")),
        ("X-B3-TraceId", trace),
        ("X-B3-ParentSpanId", parent),
        ("X-B3-SpanId", span),
        ("X-B3-Sampled", "1".into()),
        ("Accept-Encoding", "identity".into()),
    ];

    let mut headers = HeaderMap::new();
    for (name, value) in pairs {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(&value),
        ) {
            headers.insert(name, value);
        }
    }
    headers
}

/// 登录/刷新这类接口只需要最基础的几项，多带无益。
fn meta_headers(extra: Option<(&str, &str)>) -> reqwest::header::HeaderMap {
    use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
    let mut headers = HeaderMap::new();
    let mut pairs: Vec<(String, String)> = vec![
        ("X-Product".into(), "SaaS".into()),
        ("X-IDE-Type".into(), "WorkBuddy".into()),
        ("X-IDE-Name".into(), "WorkBuddy".into()),
        ("X-IDE-Version".into(), IDE_VERSION.into()),
        (
            "User-Agent".into(),
            format!("WorkBuddy/{IDE_VERSION} WorkBuddy/{IDE_VERSION}"),
        ),
    ];
    if let Some((name, value)) = extra {
        pairs.push((name.to_string(), value.to_string()));
    }
    for (name, value) in pairs {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(&value),
        ) {
            headers.insert(name, value);
        }
    }
    headers
}

// ---------------------------------------------------------------------------
// 会话身份
// ---------------------------------------------------------------------------

/// 这个请求属于哪个会话。
///
/// 优先透传客户端自己带的会话 id（它才是真正的会话边界）；没有就按对话内容
/// 生成指纹。**不能每条请求都随机**：上游按会话做 prompt cache 与风控计数，
/// 每轮都当新对话等于每轮全量重算 —— 上下文一长就明显变慢。
fn conversation_id(headers: &reqwest::header::HeaderMap, payload: &Value) -> String {
    for name in ["x-conversation-id", "x-conversationid", "x-session-id"] {
        if let Some(value) = headers.get(name).and_then(|value| value.to_str().ok()) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    conversation_fingerprint(payload)
}

/// 按「第一条 user 消息」算一个稳定的会话 id。
///
/// 同一轮对话里历史只会往后追加，首条 user 消息不变，所以后续请求拿到同一个 id，
/// 上游的 prompt cache 才有命中机会（响应里的 `prompt_cache_hit_tokens` 就是它）。
/// 用两个固定种子的 hash 拼成 UUID 形状，跨进程稳定，不依赖随机数。
fn conversation_fingerprint(payload: &Value) -> String {
    use std::hash::{Hash, Hasher};

    let mut seed = String::new();
    if let Some(messages) = payload.get("messages").and_then(Value::as_array) {
        for message in messages {
            if message.get("role").and_then(Value::as_str) != Some("user") {
                continue;
            }
            match message.get("content") {
                Some(Value::String(text)) => seed = text.clone(),
                Some(Value::Array(parts)) => {
                    seed = parts
                        .iter()
                        .filter_map(|part| part.get("text").and_then(Value::as_str))
                        .collect::<String>();
                }
                _ => {}
            }
            break;
        }
    }

    let mut first = std::collections::hash_map::DefaultHasher::new();
    seed.hash(&mut first);
    let mut second = std::collections::hash_map::DefaultHasher::new();
    (seed.len(), &seed).hash(&mut second);
    let hex = format!("{:016x}{:016x}", first.finish(), second.finish());

    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

// ---------------------------------------------------------------------------
// Token
// ---------------------------------------------------------------------------

struct Token {
    access: String,
    account: Option<String>,
}

/// 多账号存储。一个账号一条，`current` 指向正在用的那条。
///
/// 老版本只有一份 `token.json`。第一次读不到 `accounts.json` 时把它搬进来
/// （只搬一次，原文件改名留档），用户升级后不需要重新登录。
fn accounts_file() -> PathBuf {
    data_dir().join("accounts.json")
}

/// 一条账号在列表里的稳定 id。
///
/// 优先 JWT 的 `sub`，其次邮箱：同一个账号再登一次必须覆盖原来那条，
/// 否则换一次令牌就多出一行，列表越用越长。
fn account_id_of(jwt: &str, account: Option<&str>) -> String {
    let claims = claims_of(jwt);
    claims
        .get("sub")
        .or_else(|| claims.get("email"))
        .or_else(|| claims.get("uid"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| account.map(str::to_string))
        .unwrap_or_else(|| "unknown".to_string())
}

struct Store {
    current: Option<String>,
    accounts: Vec<Value>,
    /// 自动路由：当前账号额度用尽 / 被限流时，是否自动换下一个账号重试这次请求。
    /// 默认关闭，只有用户在面板里明确打开才生效。
    auto_route: bool,
}

fn read_store() -> Store {
    if let Ok(text) = fs::read_to_string(accounts_file()) {
        if let Ok(value) = serde_json::from_str::<Value>(&text) {
            let accounts = value
                .get("accounts")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if !accounts.is_empty() {
                return Store {
                    current: value
                        .get("current")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    accounts,
                    auto_route: value
                        .get("autoRoute")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                };
            }
        }
    }
    migrate_legacy()
}

/// 把老的单账号文件并进多账号列表。
fn migrate_legacy() -> Store {
    let empty = Store {
        current: None,
        accounts: Vec::new(),
        auto_route: false,
    };
    let Ok(text) = fs::read_to_string(token_file()) else {
        return empty;
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return empty;
    };
    let Some(access) = value
        .get("accessToken")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
    else {
        return empty;
    };
    let account = value
        .get("account")
        .and_then(Value::as_str)
        .map(str::to_string);
    let id = account_id_of(access, account.as_deref());
    let store = Store {
        current: Some(id.clone()),
        accounts: vec![json!({
            "id": id,
            "account": account,
            "accessToken": access,
            "refreshToken": value.get("refreshToken").cloned().unwrap_or(Value::Null),
            "savedAt": value.get("savedAt").cloned().unwrap_or(json!(paths::now_ms())),
        })],
        auto_route: false,
    };
    // 写成功再改名：写失败就下次再迁，不能先把唯一的登录态弄丢。
    if write_store(&store).is_ok() {
        let _ = fs::rename(token_file(), data_dir().join("token.json.migrated"));
    }
    store
}

fn write_store(store: &Store) -> Result<(), String> {
    ensure_dir()?;
    let value = json!({
        "current": store.current,
        "accounts": store.accounts,
        "autoRoute": store.auto_route,
    });
    let text = serde_json::to_string_pretty(&value).map_err(|error| error.to_string())?;
    // write_private 会处理 0600 与跨平台差异。
    paths::write_private(&accounts_file(), &text)
        .map_err(|error| format!("保存登录态失败：{error}"))
}

fn entry_token(entry: &Value) -> Option<Token> {
    let access = entry
        .get("accessToken")
        .and_then(Value::as_str)?
        .trim()
        .to_string();
    if access.is_empty() {
        return None;
    }
    Some(Token {
        access,
        account: entry
            .get("account")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

fn current_entry(store: &Store) -> Option<&Value> {
    // current 可能指向一条已被删掉的记录（手改文件、旧版本残留）：退回第一条，
    // 总比「明明登录着却判成未登录」好。
    store
        .accounts
        .iter()
        .find(|item| item.get("id").and_then(Value::as_str) == store.current.as_deref())
        .or_else(|| store.accounts.first())
}

fn read_token() -> Option<Token> {
    token_of(&read_store())
}

fn token_of(store: &Store) -> Option<Token> {
    entry_token(current_entry(store)?)
}

/// 登录成功：写入/更新这个账号，并立刻切到它 —— 用户点「添加账号」就是为了用它。
fn save_token(access: &str, refresh: Option<&str>, account: Option<&str>) -> Result<(), String> {
    let mut store = read_store();
    upsert_token(&mut store, access, refresh, account);
    write_store(&store)
}

/// `save_token` 的纯逻辑：同 id 覆盖、新 id 追加，然后把 current 指向它。
fn upsert_token(
    store: &mut Store,
    access: &str,
    refresh: Option<&str>,
    account: Option<&str>,
) -> String {
    let id = account_id_of(access, account);
    let mut entry = json!({
        "id": id,
        "account": account,
        "accessToken": access,
        "refreshToken": refresh,
        "savedAt": paths::now_ms(),
    });
    match store
        .accounts
        .iter_mut()
        .find(|item| item.get("id").and_then(Value::as_str) == Some(id.as_str()))
    {
        Some(slot) => {
            // 重新登录同一个账号时保留当天的签到记录，否则刷新一次 token 就会把
            // 「今日已签」抹掉，界面上又变回待签到。
            if let Some(object) = entry.as_object_mut() {
                for key in CHECKIN_FIELDS {
                    if let Some(value) = slot.get(key) {
                        object.insert((*key).to_string(), value.clone());
                    }
                }
            }
            *slot = entry;
        }
        None => store.accounts.push(entry),
    }
    store.current = Some(id.clone());
    id
}

/// 把 JWT 里能公开读的字段解出来（只用于显示账号，不验签）。
fn claims_of(jwt: &str) -> Value {
    use base64::Engine;
    let Some(payload) = jwt.split('.').nth(1) else {
        return Value::Null;
    };
    let Ok(bytes) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload) else {
        return Value::Null;
    };
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

fn account_of(jwt: &str) -> Option<String> {
    let claims = claims_of(jwt);
    claims
        .get("email")
        .or_else(|| claims.get("preferred_username"))
        .or_else(|| claims.get("name"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// 刷新 token。串行化，避免并发请求同时刷新互相作废。
///
/// 用 tokio 的 Mutex 而不是 std 的：`std::sync::MutexGuard` 不是 `Send`，一旦跨 await
/// 持有，整个 handler 的 future 就变不成 `Send`，`tokio::spawn` 直接编译不过。
static REFRESH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn refresh_token() -> Result<String, String> {
    let store = read_store();
    let Some(token) = token_of(&store) else {
        return Err("还没有登录".into());
    };
    let Some(id) = current_entry(&store)
        .and_then(|entry| entry.get("id"))
        .and_then(Value::as_str)
    else {
        return Err("还没有登录".into());
    };
    refresh_entry(id, &token.access).await
}

/// 按账号 id 刷新令牌，并把新凭据写回该条目。
///
/// 签到要覆盖**所有**账号，所以按 id 定位条目，而不是只认 `current`。
/// `stale_access` 是调用方手上的旧 accessToken：进锁后若发现条目里的令牌已被
/// 别的链路换过，直接采用新值，避免拿同一个 refreshToken 再轮换一次。
async fn refresh_entry(id: &str, stale_access: &str) -> Result<String, String> {
    let _guard = REFRESH_LOCK.lock().await;
    let mut store = read_store();
    let Some(index) = store
        .accounts
        .iter()
        .position(|item| item.get("id").and_then(Value::as_str) == Some(id))
    else {
        return Err("账号已不在登录列表里，请重新登录".into());
    };
    let current = store.accounts[index]
        .get("accessToken")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if !current.is_empty() && current != stale_access {
        return Ok(current);
    }
    let Some(rt) = store.accounts[index]
        .get("refreshToken")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        return Err("没有 refreshToken，请重新登录".into());
    };

    let response = meta_client()
        .post(format!("{API}/v2/plugin/auth/token/refresh"))
        .headers(meta_headers(Some(("X-Refresh-Token", &rt))))
        .json(&json!({}))
        .send()
        .await
        .map_err(|error| format!("刷新请求失败：{error}"))?;

    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!("刷新返回 {status}：{}", text.chars().take(200).collect::<String>()));
    }
    let value: Value = serde_json::from_str(&text).map_err(|_| "刷新响应不是 JSON".to_string())?;
    let data = value.get("data").cloned().unwrap_or(Value::Null);
    let access = data
        .get("accessToken")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            format!(
                "刷新没有拿到 accessToken：{}",
                text.chars().take(200).collect::<String>()
            )
        })?
        .to_string();
    let new_refresh = data
        .get("refreshToken")
        .and_then(Value::as_str)
        .map(str::to_string);
    store.accounts[index]["accessToken"] = json!(&access);
    store.accounts[index]["refreshToken"] =
        json!(new_refresh.as_deref().unwrap_or(rt.as_str()));
    store.accounts[index]["savedAt"] = json!(paths::now_ms());
    write_store(&store)?;
    log_line("token 已刷新");
    Ok(access)
}

// ---------------------------------------------------------------------------
// 模型目录（读国际版客户端缓存里的产品配置）
// ---------------------------------------------------------------------------

/// 一个模型。`credits` 是面板直接显示的短文案：「免费」/「0.29×」/「—」。
#[derive(Clone)]
struct ModelEntry {
    id: String,
    name: String,
    credits: String,
    free: bool,
    input: i64,
    output: i64,
    images: bool,
    tools: bool,
    reasoning: bool,
}

#[derive(Clone)]
struct Catalog {
    models: Vec<ModelEntry>,
    source: String,
}

/// 国际版客户端把产品配置缓存在这里。里面有 `models` 数组，每项带 `credits`
/// （积分倍率）与能力位 —— 这就是「哪些模型免费」的唯一可靠来源。
///
/// 不硬编码：用户换套餐、官方上下架模型，缓存会跟着变；硬编码的清单会静默过期。
fn catalog_dir() -> PathBuf {
    paths::home_dir().join(".workbuddy-ai/cache")
}

fn credits_label(item: &Value) -> (String, bool) {
    let raw = item
        .get("credits")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if raw.is_empty() {
        return ("—".into(), false);
    }
    // "x0.00" / "x0.29 credits" / "x10.00 credits" 三种写法都见过。
    let number: String = raw
        .trim_start_matches('x')
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    match number.parse::<f64>() {
        Ok(value) if value == 0.0 => ("免费".into(), true),
        Ok(value) => (format!("{value:.2}×"), false),
        Err(_) => (raw.to_string(), false),
    }
}

/// 缓存目录里有两类文件，用途完全不同，混在一起就会得到一份「看着不是最新」的列表：
///
/// - **产品级** `acc-product-config-v3.json`：官方全量目录 + 计费倍率。它包含大量
///   当前账号根本用不了的模型（实测 `gpt-5.6-luna` 直接 400「账号类型不支持」）；
/// - **账号级** `acc-product-config-v3-<租户>-<uuid>.json`：服务端按套餐下发的**生效清单**。
///   新上架的模型只出现在这里（当前这份里就有 gpt-6 / gemini-3.8 / grok-4.7）。
///
/// 以前两者按 mtime 合并（新的先读、旧文件补缺），结果 25 + 17 = 42 条：既混进
/// gemini-2.5 / gpt-5.1 / kimi-k2.5 这些已下架的旧条目，又让同 id 的字段互相覆盖。
/// 现在以账号级为骨架，产品级只用来补账号级缺的字段（最典型的是倍率）。
fn scan_catalog_files(
    dir: &Path,
) -> (
    Vec<(std::time::SystemTime, PathBuf)>,
    Vec<(std::time::SystemTime, PathBuf)>,
) {
    let mut product = Vec::new();
    let mut account = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return (product, account);
    };

    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|part| part.to_str()) else {
            continue;
        };
        if !(name.starts_with("acc-product-config") && name.ends_with(".json")) {
            continue;
        }
        let Some(modified) = fs::metadata(&path)
            .ok()
            .and_then(|meta| meta.modified().ok())
        else {
            continue;
        };
        // 不以文件名硬编码版本号（v3 之后可能有 v4）。去掉公共前缀后看还有没有
        // 连字符段：`v3` 是产品级，`v3-<租户>-<uuid>` 是账号级。
        let stem = name.trim_end_matches(".json");
        let tail = stem.strip_prefix("acc-product-config").unwrap_or(stem);
        if tail.trim_start_matches('-').contains('-') {
            account.push((modified, path));
        } else {
            product.push((modified, path));
        }
    }

    product.sort_by(|left, right| right.0.cmp(&left.0));
    account.sort_by(|left, right| right.0.cmp(&left.0));
    (product, account)
}

/// 从一份配置里取出模型数组。账号级缓存与 `storage/.../wb-product-config.json`
/// 快照的嵌套层数不同，这里一并兼容。
fn read_models(path: &Path) -> Option<Vec<Value>> {
    let text = fs::read_to_string(path).ok()?;
    let value = serde_json::from_str::<Value>(&text).ok()?;
    if let Some(list) = value.get("models").and_then(Value::as_array) {
        return Some(list.clone());
    }
    value
        .pointer("/product-config-snapshot/data/models")
        .and_then(Value::as_array)
        .cloned()
}

/// 把一个模型条目转成界面用的结构。`fallback` 是产品级目录里同 id 的那条，
/// 只用来补当前条目缺的字段（倍率、上下文长度、能力位）。
fn entry_of(item: &Value, fallback: Option<&Value>) -> Option<ModelEntry> {
    let id = item
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())?
        .to_string();

    let number = |key: &str| {
        item.get(key).and_then(Value::as_i64).or_else(|| {
            fallback
                .and_then(|value| value.get(key))
                .and_then(Value::as_i64)
        })
    };
    // 没有上下文长度的是图片/视频模型，走不了对话接口，不列出来。
    let input = number("maxInputTokens")?;

    let word = |key: &str| {
        item.get(key)
            .and_then(Value::as_str)
            .or_else(|| {
                fallback
                    .and_then(|value| value.get(key))
                    .and_then(Value::as_str)
            })
            .map(str::to_string)
    };
    let flag = |key: &str, default: bool| {
        item.get(key)
            .and_then(Value::as_bool)
            .or_else(|| {
                fallback
                    .and_then(|value| value.get(key))
                    .and_then(Value::as_bool)
            })
            .unwrap_or(default)
    };

    // 账号级的 credits 经常是空串（服务端没下发），产品级有数，补上。
    let (mut credits, mut free) = credits_label(item);
    if credits == "—" {
        if let Some(value) = fallback {
            let (other, other_free) = credits_label(value);
            if other != "—" {
                credits = other;
                free = other_free;
            }
        }
    }

    Some(ModelEntry {
        id: id.clone(),
        name: word("name").unwrap_or(id),
        credits,
        free,
        input,
        output: number("maxOutputTokens").unwrap_or(0),
        images: flag("supportsImages", false),
        tools: flag("supportsToolCall", true),
        reasoning: flag("supportsReasoning", false),
    })
}

/// 客户端会把「当前生效的产品配置」快照写到 storage 下（每个工作区一份）。
/// cache 目录被清掉时它还在，作为账号清单的兜底来源。
fn read_account_snapshot() -> Option<(std::time::SystemTime, Vec<Value>)> {
    let root = paths::home_dir().join(".workbuddy-ai/storage");
    let mut newest: Option<(std::time::SystemTime, PathBuf)> = None;

    // 只钻固定两层：storage/user-<id>/scoped/<hash>/wb-product-config.json
    let users = fs::read_dir(root).ok()?;
    for user in users.flatten() {
        let Ok(dirs) = fs::read_dir(user.path().join("scoped")) else {
            continue;
        };
        for dir in dirs.flatten() {
            let path = dir.path().join("wb-product-config.json");
            let Some(modified) = fs::metadata(&path)
                .ok()
                .and_then(|meta| meta.modified().ok())
            else {
                continue;
            };
            if newest
                .as_ref()
                .map(|(at, _)| modified > *at)
                .unwrap_or(true)
            {
                newest = Some((modified, path));
            }
        }
    }

    let (at, path) = newest?;
    let list = read_models(&path)?;
    (!list.is_empty()).then_some((at, list))
}

/// 扫缓存目录建目录。不联网、不解密，纯读客户端已经落盘的明文配置。
fn catalog() -> Catalog {
    catalog_from(&catalog_dir(), read_account_snapshot())
}

/// `catalog()` 的实现体。目录与兜底快照都作为参数传进来，测试才能造一份合成缓存、
/// 又不会被这台机器上真实的账号快照污染。
fn catalog_from(
    dir: &Path,
    snapshot: Option<(std::time::SystemTime, Vec<Value>)>,
) -> Catalog {
    let (product_files, account_files) = scan_catalog_files(dir);

    // 产品级：同 id 以最新那份为准，只当字段补齐的字典用。
    let mut product: HashMap<String, Value> = HashMap::new();
    for (_, path) in product_files.iter().rev() {
        for item in read_models(path).unwrap_or_default() {
            if let Some(id) = item.get("id").and_then(Value::as_str) {
                product.insert(id.to_string(), item);
            }
        }
    }

    // 账号级：只取最新的一份（多账号时不能把两个账号的清单混起来）。
    let mut account: Option<(std::time::SystemTime, Vec<Value>)> = None;
    for (at, path) in &account_files {
        if let Some(list) = read_models(path) {
            if !list.is_empty() {
                account = Some((*at, list));
                break;
            }
        }
    }
    // cache 被清掉时还有客户端自己保存的「当前生效配置」快照可退。
    if account.is_none() {
        account = snapshot;
    }

    let (items, from_account, updated_at) = match account {
        Some((at, list)) => (list, true, Some(at)),
        None => (
            product.values().cloned().collect::<Vec<Value>>(),
            false,
            product_files.first().map(|(at, _)| *at),
        ),
    };

    let mut models: Vec<ModelEntry> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for item in &items {
        let Some(id) = item
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        if !seen.insert(id.to_string()) {
            continue;
        }
        if let Some(entry) = entry_of(item, product.get(id)) {
            models.push(entry);
        }
    }

    let source = if models.is_empty() {
        models = BUILTIN
            .iter()
            .map(|id| ModelEntry {
                id: (*id).to_string(),
                name: (*id).to_string(),
                credits: "—".into(),
                free: false,
                input: 0,
                output: 0,
                images: false,
                tools: true,
                reasoning: false,
            })
            .collect();
        "内置清单（没找到国际版客户端的模型缓存，打开一次国际版即可刷新）".to_string()
    } else {
        let when = updated_at
            .map(|at| {
                let stamp: chrono::DateTime<chrono::Local> = at.into();
                stamp.format("%m-%d %H:%M").to_string()
            })
            .unwrap_or_else(|| "未知".to_string());
        // 客户端只有在启动时才会刷新这份缓存。超过三天就提醒一句，
        // 免得用户以为「官方没有新模型」，其实只是缓存没更新。
        let stale = updated_at
            .and_then(|at| std::time::SystemTime::now().duration_since(at).ok())
            .map(|age| age.as_secs() > 3 * 24 * 3600)
            .unwrap_or(false);
        let hint = if stale {
            "，打开一次国际版客户端可更新"
        } else {
            ""
        };
        if from_account {
            format!(
                "来自国际版客户端的账号清单 · {} 个模型（缓存更新于 {when}{hint}）",
                models.len()
            )
        } else {
            format!(
                "来自国际版客户端的产品目录 · {} 个模型（缓存更新于 {when}{hint}，未找到账号清单）",
                models.len()
            )
        }
    };

    // 免费的排前面：用户要的就是它们，翻半天找一个免费模型不合理。
    models.sort_by(|a, b| {
        b.free
            .cmp(&a.free)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    Catalog { models, source }
}

/// 面板 2.5 秒刷一次状态，每次重扫 + 重解析 700KB JSON 是不可接受的，缓存 30 秒。
fn catalog_cached() -> Catalog {
    static CACHE: OnceLock<Mutex<Option<(i64, Catalog)>>> = OnceLock::new();
    let cell = CACHE.get_or_init(|| Mutex::new(None));
    let now = paths::now_ms();
    if let Some((at, catalog)) = cell
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_ref()
    {
        if now - *at < 30_000 {
            return catalog.clone();
        }
    }
    let fresh = catalog();
    *cell.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some((now, fresh.clone()));
    fresh
}

// ---------------------------------------------------------------------------
// 选择：哪些模型要导入
// ---------------------------------------------------------------------------

fn selection_file() -> PathBuf {
    data_dir().join("selection.json")
}

/// 读用户的选择。`None` = 从没选过（用默认：免费的都选上），
/// `Some([])` = 用户全关掉了，这是合法状态，不能当成「没选过」。
fn read_selection() -> Option<Vec<String>> {
    let text = fs::read_to_string(selection_file()).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    let array = value.get("selected")?.as_array()?;
    Some(
        array
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
    )
}

fn write_selection(selected: &[String]) -> Result<(), String> {
    ensure_dir()?;
    let value = json!({ "selected": selected, "savedAt": paths::now_ms() });
    let text = serde_json::to_string_pretty(&value).map_err(|error| error.to_string())?;
    paths::write_private(&selection_file(), &text).map_err(|error| format!("保存选择失败：{error}"))
}

/// 生效的选择：存过就用存的（只保留目录里还在的，下架的模型不留幽灵条目），
/// 没存过就默认选中免费的。
fn effective_selection(models: &[ModelEntry]) -> Vec<String> {
    let known: std::collections::HashSet<&str> = models.iter().map(|m| m.id.as_str()).collect();
    let default_free = || -> Vec<String> {
        models
            .iter()
            .filter(|m| m.free)
            .map(|m| m.id.clone())
            .collect()
    };
    match read_selection() {
        Some(list) => {
            let kept: Vec<String> = list
                .into_iter()
                .filter(|id| known.contains(id.as_str()))
                .collect();
            // 存过的模型全被下架了：当作没选过，回到默认，否则面板会显示 0 个勾选
            // 而用户根本没动过。
            if kept.is_empty() {
                default_free()
            } else {
                kept
            }
        }
        None => default_free(),
    }
}

// ---------------------------------------------------------------------------
// 探测：模型到底能不能用
// ---------------------------------------------------------------------------

fn probe_file() -> PathBuf {
    data_dir().join("probe.json")
}

fn active_account_id() -> String {
    let store = read_store();
    current_entry(&store)
        .and_then(|entry| entry.get("id").and_then(Value::as_str))
        .map(str::to_string)
        .unwrap_or_default()
}

/// 解析探测缓存文件。新格式是 `{ "version": 2, "accounts": { "<账号id>": { 模型: 结论 } } }`；
/// 旧格式只有一层 `{ 模型: 结论 }`，全部归到 `legacy_owner`（当前账号）名下。
fn probe_accounts_of(raw: &Value, legacy_owner: &str) -> serde_json::Map<String, Value> {
    if let Some(accounts) = raw.get("accounts").and_then(Value::as_object) {
        return accounts.clone();
    }
    if let Some(object) = raw.as_object() {
        let legacy = object
            .values()
            .any(|value| value.get("ok").is_some() || value.get("status").is_some());
        if legacy && !legacy_owner.is_empty() {
            let mut accounts = serde_json::Map::new();
            accounts.insert(legacy_owner.to_string(), Value::Object(object.clone()));
            return accounts;
        }
    }
    serde_json::Map::new()
}

fn read_probe_accounts() -> serde_json::Map<String, Value> {
    let raw = fs::read_to_string(probe_file())
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .unwrap_or(Value::Null);
    probe_accounts_of(&raw, &active_account_id())
}

fn probe_cache_of(accounts: &serde_json::Map<String, Value>, account_id: &str) -> HashMap<String, Value> {
    accounts
        .get(account_id)
        .and_then(Value::as_object)
        .map(|object| object.clone().into_iter().collect())
        .unwrap_or_default()
}

/// 当前账号的探测结论（按模型 id 索引）。缓存按账号隔离：切到别的账号再切回来，
/// 原来账号的「用量已用完 + resetAt」还在，恢复倒计时不会丢。
fn read_probe_cache() -> HashMap<String, Value> {
    let account_id = active_account_id();
    if account_id.is_empty() {
        return HashMap::new();
    }
    probe_cache_of(&read_probe_accounts(), &account_id)
}

/// 把某个模型的一条结论写到指定账号名下（自动路由场景：失败的是当前账号，
/// 但「使用中」随后会切到下一个账号，不能按写入时的当前账号归属）。
fn write_probe_for(account_id: &str, model: &str, verdict: Value) {
    if account_id.is_empty() || ensure_dir().is_err() {
        return;
    }
    let mut accounts = read_probe_accounts();
    let mut map = probe_cache_of(&accounts, account_id);
    map.insert(model.to_string(), verdict);
    accounts.insert(
        account_id.to_string(),
        serde_json::to_value(map).unwrap_or(Value::Null),
    );
    write_probe_accounts(&accounts);
}

fn write_probe_cache(map: &HashMap<String, Value>) {
    let account_id = active_account_id();
    if account_id.is_empty() || ensure_dir().is_err() {
        return;
    }
    let mut accounts = read_probe_accounts();
    accounts.insert(
        account_id,
        serde_json::to_value(map).unwrap_or(Value::Null),
    );
    write_probe_accounts(&accounts);
}

fn write_probe_accounts(accounts: &serde_json::Map<String, Value>) {
    if ensure_dir().is_err() {
        return;
    }
    let payload = json!({ "version": 2, "accounts": Value::Object(accounts.clone()) });
    if let Ok(text) = serde_json::to_string_pretty(&payload) {
        let _ = paths::write_private(&probe_file(), &text);
    }
}

/// 只清掉某个被移除账号的探测结论，不动其它账号的缓存。
fn remove_probe_account(account_id: &str) {
    let mut accounts = read_probe_accounts();
    if accounts.remove(account_id).is_none() {
        return;
    }
    if accounts.is_empty() {
        let _ = fs::remove_file(probe_file());
        return;
    }
    write_probe_accounts(&accounts);
}

/// 把上游错误归成面板能直说的几档。
fn classify_probe_error(code: Option<i64>, message: &str) -> (&'static str, String) {
    let lowered = message.to_lowercase();
    if code == Some(11158) {
        return ("not_allowed", "账号类型不支持这个模型".into());
    }
    if code == Some(11128) {
        return ("illegal", "请求被判非法（客户端指纹不完整）".into());
    }
    if lowered.contains("not allowed for user type") {
        return ("not_allowed", "账号类型不支持这个模型".into());
    }
    if lowered.contains("not exist") || lowered.contains("not found") {
        return ("not_found", "上游没有这个模型".into());
    }
    if lowered.contains("quota") || lowered.contains("credit") {
        return ("quota", "额度不足".into());
    }
    // 免费额度/频率用尽：上游带 `resetAt`（unix 秒），到点自动恢复。
    if code == Some(6004)
        || lowered.contains("frequency limit")
        || lowered.contains("usage exceeds")
    {
        return ("quota", "用量已用完".into());
    }
    if lowered.contains("rate limit") || lowered.contains("too many") {
        return ("rate_limit", "被上游限流".into());
    }
    ("error", message.chars().take(200).collect())
}

/// 上游「用量超出频率限制」错误体里的 `resetAt` 统一成毫秒时间戳。
/// 10 位是秒、13 位是毫秒；已经过去的值视为无效（恢复时间到了，不该再显示倒计时）。
fn reset_at_ms(body: &str) -> Option<i64> {
    let value: Value = serde_json::from_str(body).ok()?;
    let raw = value
        .get("resetAt")
        .or_else(|| value.pointer("/data/resetAt"))?;
    let number = raw
        .as_i64()
        .or_else(|| raw.as_f64().map(|value| value as i64))?;
    if number <= 0 {
        return None;
    }
    let ms = if number < 10_000_000_000 {
        number * 1000
    } else {
        number
    };
    (ms > paths::now_ms()).then_some(ms)
}

/// 单模型探活：发一个最小流式请求，读到第一个数据块就算通。
async fn probe_one(model: &str) -> Value {
    let start = std::time::Instant::now();
    let Some(token) = read_token() else {
        return json!({ "ok": false, "status": "no_login", "error": "还没有登录国际版账号", "at": paths::now_ms() });
    };
    let body = json!({
        "model": model,
        "stream": true,
        "max_tokens": 16,
        "messages": [
            { "role": "system", "content": DEFAULT_SYSTEM },
            { "role": "user", "content": "ping" },
        ],
    });

    let mut access = token.access;
    for attempt in 0..2 {
        let sent = client()
            .post(format!("{API}/v2/chat/completions"))
            .headers(upstream_headers(&access, None))
            .json(&body)
            .send()
            .await;

        let mut response = match sent {
            Ok(response) => response,
            Err(error) => {
                if attempt == 0 {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    continue;
                }
                return json!({
                    "ok": false, "status": "unreachable",
                    "error": format!("连不上上游：{error}"),
                    "ms": start.elapsed().as_millis() as i64, "at": paths::now_ms(),
                });
            }
        };

        let status = response.status();
        if matches!(status.as_u16(), 401 | 403) && attempt == 0 {
            if let Ok(fresh) = refresh_token().await {
                access = fresh;
                continue;
            }
        }
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            let code = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|value| value.get("code").and_then(Value::as_i64));
            let (kind, message) = classify_probe_error(code, &text);
            let mut verdict = json!({
                "ok": false, "status": kind, "error": message,
                "ms": start.elapsed().as_millis() as i64, "at": paths::now_ms(),
            });
            if let Some(reset) = reset_at_ms(&text) {
                verdict["resetAt"] = json!(reset);
            }
            return verdict;
        }

        // 200 也可能是空流，必须读到第一块才算真的能出字。
        match tokio::time::timeout(Duration::from_secs(40), response.chunk()).await {
            Ok(Ok(_)) => {
                return json!({
                    "ok": true, "status": "ok", "error": Value::Null,
                    "ms": start.elapsed().as_millis() as i64, "at": paths::now_ms(),
                });
            }
            Ok(Err(error)) => {
                return json!({
                    "ok": false, "status": "error",
                    "error": format!("读取响应失败：{error}"),
                    "ms": start.elapsed().as_millis() as i64, "at": paths::now_ms(),
                });
            }
            Err(_) => {
                return json!({
                    "ok": false, "status": "timeout", "error": "40 秒内没有产出",
                    "ms": start.elapsed().as_millis() as i64, "at": paths::now_ms(),
                });
            }
        }
    }

    json!({
        "ok": false, "status": "error", "error": "探测失败",
        "ms": start.elapsed().as_millis() as i64, "at": paths::now_ms(),
    })
}

/// 探测一批模型。`scope` 为 `"all"` 时测整个目录，否则只测已勾选的。
///
/// 并发 4：国际版对同一账号的并发比较宽松，但没必要压满 —— 用户等 10 个模型
/// 逐个探测等不起，并发 4 已经能把 40 秒的串行压到十秒级。
pub async fn probe_models(scope: &str, force: bool) -> Value {
    let catalog = catalog_cached();
    let targets: Vec<String> = if scope == "all" {
        catalog.models.iter().map(|m| m.id.clone()).collect()
    } else {
        effective_selection(&catalog.models)
    };
    if targets.is_empty() {
        return json!({ "ok": false, "error": "没有要检测的模型：先在列表里打开几个" });
    }

    let now = paths::now_ms();
    let mut cache = read_probe_cache();
    let pending: Vec<String> = targets
        .iter()
        .filter(|id| {
            if force {
                return true;
            }
            let Some(value) = cache.get(*id) else {
                return true;
            };
            // 冷却期已过（resetAt 到点）就当作过期，重测一次，别一直挂着旧的「用完」结论。
            if value
                .get("resetAt")
                .and_then(Value::as_i64)
                .map(|reset| reset <= now)
                .unwrap_or(false)
            {
                return true;
            }
            match value.get("at").and_then(Value::as_i64) {
                Some(at) => now - at > PROBE_TTL_MS,
                None => true,
            }
        })
        .cloned()
        .collect();

    let started = std::time::Instant::now();
    if !pending.is_empty() {
        use futures_util::StreamExt;
        let results: Vec<(String, Value)> = futures_util::stream::iter(pending.into_iter())
            .map(|id| async move {
                let value = probe_one(&id).await;
                (id, value)
            })
            .buffer_unordered(4)
            .collect()
            .await;
        for (id, value) in results {
            if value.get("ok").and_then(Value::as_bool) == Some(true) {
                log_line(&format!("探测通过 {id}"));
            } else {
                log_line(&format!(
                    "探测失败 {id}：{}",
                    value.get("error").and_then(Value::as_str).unwrap_or("")
                ));
            }
            cache.insert(id, value);
        }
        write_probe_cache(&cache);
    }

    let mut out = serde_json::Map::new();
    for id in &targets {
        if let Some(value) = cache.get(id) {
            out.insert(id.clone(), value.clone());
        }
    }
    json!({
        "ok": true,
        "results": Value::Object(out),
        "probed": targets.len(),
        "taken": started.elapsed().as_millis() as i64,
    })
}

// ---------------------------------------------------------------------------
// 登录（state → authUrl → 轮询）
// ---------------------------------------------------------------------------

struct Login {
    state: String,
    auth_url: String,
    expires_at_ms: i64,
    done: bool,
    result: Option<Value>,
    error: Option<String>,
}

static LOGINS: OnceLock<Mutex<HashMap<String, Login>>> = OnceLock::new();

fn logins() -> &'static Mutex<HashMap<String, Login>> {
    LOGINS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lock_logins() -> std::sync::MutexGuard<'static, HashMap<String, Login>> {
    logins().lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 第一步：申请登录状态，拿到 `authUrl`。
pub async fn start_login() -> Result<Value, String> {
    let response = meta_client()
        .post(format!("{API}/v2/plugin/auth/state?platform=web"))
        .headers(meta_headers(None))
        .json(&json!({}))
        .send()
        .await
        .map_err(|error| format!("申请登录状态失败：{error}"))?;

    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!("申请登录状态返回 {status}：{}", text.chars().take(200).collect::<String>()));
    }
    let value: Value = serde_json::from_str(&text).map_err(|_| "登录响应不是 JSON".to_string())?;
    let data = value.get("data").cloned().unwrap_or(Value::Null);
    let state = data
        .get("state")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("没有拿到 state：{}", text.chars().take(200).collect::<String>()))?
        .to_string();
    let auth_url = data
        .get("authUrl")
        .and_then(Value::as_str)
        .ok_or_else(|| "没有拿到 authUrl".to_string())?
        .to_string();

    // authUrl 必须是官方域名，避免把用户带去别处。
    if !auth_url.starts_with("https://www.workbuddy.ai/") {
        return Err(format!("登录地址不在官方域名内，已拒绝：{auth_url}"));
    }

    let login_id = uuid::Uuid::new_v4().to_string();
    lock_logins().insert(
        login_id.clone(),
        Login {
            state,
            auth_url: auth_url.clone(),
            expires_at_ms: paths::now_ms() + LOGIN_TIMEOUT_SECONDS * 1000,
            done: false,
            result: None,
            error: None,
        },
    );

    Ok(json!({
        "loginId": login_id,
        "authUrl": auth_url,
        "expiresIn": LOGIN_TIMEOUT_SECONDS,
    }))
}

/// 打开登录页。只接受本进程自己申请的地址，前端无法诱导打开任意 URL。
pub fn open_login_page(login_id: &str) -> Result<(), String> {
    let url = {
        let map = lock_logins();
        let session = map
            .get(login_id)
            .ok_or_else(|| "登录会话不存在或已取消".to_string())?;
        session.auth_url.clone()
    };
    crate::open_external(&url).map_err(|error| format!("打开浏览器失败：{error}"))
}

pub fn cancel_login(login_id: &str) -> bool {
    lock_logins().remove(login_id).is_some()
}

/// 第二步：轮询一次。前端每 2 秒调一次，与国内版登录（`oauth::poll`）同一套交互。
pub async fn poll_login(login_id: &str) -> Value {
    let state = {
        let mut map = lock_logins();
        let Some(session) = map.get_mut(login_id) else {
            return json!({
                "done": true, "status": "error",
                "error": "登录会话不存在或已取消", "expiresIn": 0,
            });
        };
        if session.done {
            return snapshot(session);
        }
        if paths::now_ms() > session.expires_at_ms {
            session.done = true;
            session.error = Some("登录超时，请重新发起".into());
            return snapshot(session);
        }
        session.state.clone()
    };

    let result = fetch_login_token(&state).await;

    let mut map = lock_logins();
    let Some(session) = map.get_mut(login_id) else {
        return json!({ "done": true, "status": "error", "error": "登录会话已取消", "expiresIn": 0 });
    };
    match result {
        Ok(Fetched::Pending) => {
            session.done = false;
            snapshot(session)
        }
        Ok(Fetched::Token(access, refresh, account)) => {
            session.done = true;
            session.result = Some(json!({
                "access": access, "refresh": refresh, "account": account,
            }));
            snapshot(session)
        }
        Err(error) => {
            // 单次网络抖动不判死，只有明确失败才结束会话。
            session.done = true;
            session.error = Some(error);
            snapshot(session)
        }
    }
}

enum Fetched {
    Pending,
    Token(String, Option<String>, Option<String>),
}

async fn fetch_login_token(state: &str) -> Result<Fetched, String> {
    let response = meta_client()
        .get(format!("{API}/v2/plugin/auth/token?state={state}"))
        .headers(meta_headers(None))
        .send()
        .await
        .map_err(|error| format!("轮询失败：{error}"))?;

    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!("轮询返回 {status}：{}", text.chars().take(200).collect::<String>()));
    }
    let value: Value = serde_json::from_str(&text).map_err(|_| "轮询响应不是 JSON".to_string())?;
    let code = value.get("code").and_then(Value::as_i64).unwrap_or(-1);
    let message = value
        .get("msg")
        .or_else(|| value.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_lowercase();

    // 11217 = 还在等用户登录，属于正常中间态。
    if code == 11217 || message.contains("login ing") {
        return Ok(Fetched::Pending);
    }

    let data = value.get("data").cloned().unwrap_or(Value::Null);
    let Some(access) = data.get("accessToken").and_then(Value::as_str) else {
        return Err(format!(
            "登录未完成：{}",
            text.chars().take(200).collect::<String>()
        ));
    };
    let access = access.to_string();
    let refresh = data
        .get("refreshToken")
        .and_then(Value::as_str)
        .map(str::to_string);
    let account = account_of(&access);
    save_token(&access, refresh.as_deref(), account.as_deref())?;
    log_line(&format!("登录成功：{}", account.clone().unwrap_or_else(|| "未知账号".into())));
    // 自动签到开启时，新登录的账号当天就补一次签到，不用等下一次启动或兜底时刻。
    if crate::paths::load_config().auto_enabled {
        tauri::async_runtime::spawn(async {
            let _ = checkin_all().await;
        });
    }
    Ok(Fetched::Token(access, refresh, account))
}

fn snapshot(session: &Login) -> Value {
    let expires_in = ((session.expires_at_ms - paths::now_ms()) / 1000).max(0);
    if session.done {
        if let Some(error) = &session.error {
            return json!({
                "done": true, "status": "error", "error": error, "expiresIn": 0,
            });
        }
        let result = session.result.clone().unwrap_or(Value::Null);
        return json!({
            "done": true, "status": "ok",
            "account": result.get("account").cloned().unwrap_or(Value::Null),
            "expiresIn": 0,
        });
    }
    json!({ "done": false, "status": "pending", "expiresIn": expires_in })
}

/// 当前登录态 + 本机已登录的全部账号（不联网）。
pub fn account() -> Value {
    account_view(&read_store())
}

/// 签到记录写进账号条目的字段，重新登录覆盖条目时要保留。
const CHECKIN_FIELDS: [&str; 4] = [
    "lastCheckinDate",
    "lastCheckinResult",
    "lastCheckinMessage",
    "lastCheckinAt",
];

/// 今天该账号是否已经签过（成功或已签）。失败不算，留着重试。
fn entry_done_today(entry: &Value) -> bool {
    entry.get("lastCheckinDate").and_then(Value::as_str) == Some(paths::today_local().as_str())
        && entry
            .get("lastCheckinResult")
            .and_then(Value::as_str)
            .map(|result| result != "error")
            .unwrap_or(false)
}

/// 把一次签到结果写回账号条目。每次重新读一次账号库，避免覆盖同时发生的续期。
fn record_checkin(id: &str, result: &str, message: &str) {
    let mut store = read_store();
    let Some(entry) = store
        .accounts
        .iter_mut()
        .find(|item| item.get("id").and_then(Value::as_str) == Some(id))
    else {
        return;
    };
    if let Some(object) = entry.as_object_mut() {
        object.insert("lastCheckinAt".into(), json!(paths::now_ms()));
        object.insert("lastCheckinDate".into(), json!(paths::today_local()));
        object.insert("lastCheckinResult".into(), json!(result));
        object.insert("lastCheckinMessage".into(), json!(message));
    }
    if let Err(error) = write_store(&store) {
        log_line(&format!("记录签到状态失败：{error}"));
    }
}

/// `account` 的纯逻辑，测试可以直接塞一份内存里的账号列表。
fn account_view(store: &Store) -> Value {
    let now = paths::now_ms() / 1000;
    let accounts: Vec<Value> = store
        .accounts
        .iter()
        .map(|entry| {
            let id = entry.get("id").and_then(Value::as_str).unwrap_or("");
            let access = entry.get("accessToken").and_then(Value::as_str).unwrap_or("");
            let exp = claims_of(access).get("exp").and_then(Value::as_i64);
            json!({
                "id": id,
                "account": entry.get("account").cloned().unwrap_or(Value::Null),
                "current": store.current.as_deref() == Some(id),
                "expiresAt": exp.map(|value| value * 1000),
                "remainingDays": exp.map(|value| ((value - now) as f64 / 86400.0).floor() as i64),
                "expired": exp.map(|value| value <= now).unwrap_or(false),
                "hasRefresh": entry.get("refreshToken").and_then(Value::as_str).is_some(),
                "savedAt": entry.get("savedAt").cloned().unwrap_or(Value::Null),
                "checkedToday": entry_done_today(entry),
                "checkinFailedToday": entry.get("lastCheckinDate").and_then(Value::as_str)
                    == Some(paths::today_local().as_str())
                    && entry.get("lastCheckinResult").and_then(Value::as_str) == Some("error"),
                "lastCheckinMessage": entry.get("lastCheckinMessage").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();

    // 顶部那行按「当前账号」渲染。current 指向的条目可能已被删掉，
    // 这时按 current_entry 的同一口径退回第一条，面板才不会显示「未登录」。
    let current = current_entry(store).and_then(|entry| {
        let id = entry.get("id").and_then(Value::as_str)?;
        accounts
            .iter()
            .find(|item| item.get("id").and_then(Value::as_str) == Some(id))
            .cloned()
    });
    match current {
        Some(item) => json!({
            "loggedIn": true,
            "account": item.get("account").cloned().unwrap_or(Value::Null),
            "expiresAt": item.get("expiresAt").cloned().unwrap_or(Value::Null),
            "remainingDays": item.get("remainingDays").cloned().unwrap_or(Value::Null),
            "hasRefresh": item.get("hasRefresh").cloned().unwrap_or(json!(false)),
            "currentId": item.get("id").cloned().unwrap_or(Value::Null),
            "accounts": accounts,
        }),
        None => json!({ "loggedIn": false, "accounts": accounts }),
    }
}

// ---------------------------------------------------------------------------
// 余额与用量
//
// 国际版与国内版用的是同一套计费接口（`/billing/meter/*`），返回结构逐字段一致，
// 差别只在域名。所以不另写一套解析，把登录态包成 `credits` 模块认得的账号形状
// （它按 `domain` 选域名）直接复用即可 —— 实测 `get-user-resource-summary` 与
// `get-user-request-usage` 在国际版域名上都能正常返回。
// ---------------------------------------------------------------------------

/// 把一条国际版登录记录包成 `credits` / `api` 模块认得的账号形状。
fn credit_account(entry: &Value) -> Value {
    json!({
        "id": entry.get("id").cloned().unwrap_or(Value::Null),
        "label": entry.get("account").cloned().unwrap_or(Value::Null),
        "access_token": entry.get("accessToken").cloned().unwrap_or(Value::Null),
        "domain": "www.workbuddy.ai",
    })
}

fn credit_accounts() -> Vec<Value> {
    read_store().accounts.iter().map(credit_account).collect()
}

/// 全部账号的余额。
pub async fn credits() -> Value {
    let accounts = credit_accounts();
    if accounts.is_empty() {
        return json!({ "ok": false, "items": [], "message": "还没有登录账号" });
    }

    let mut items = Vec::new();
    for account in &accounts {
        let mut outcome = crate::credits::fetch(account).await;
        // `patch` 是续期后的新 token，属于本地凭据，不能随结果交给前端。
        if let Some(map) = outcome.as_object_mut() {
            map.remove("patch");
        }
        items.push(json!({
            "id": account.get("id").cloned().unwrap_or(Value::Null),
            "label": account.get("label").cloned().unwrap_or(Value::Null),
            "ok": outcome.get("ok").cloned().unwrap_or(json!(false)),
            "message": outcome.get("message").cloned().unwrap_or(Value::Null),
            "total": outcome.get("total").cloned().unwrap_or(Value::Null),
            "remain": outcome.get("remain").cloned().unwrap_or(Value::Null),
            "used": outcome.get("used").cloned().unwrap_or(Value::Null),
            "unit": outcome.get("unit").cloned().unwrap_or(Value::Null),
            "nearestExpiry": outcome.get("nearestExpiry").cloned().unwrap_or(Value::Null),
            "packages": outcome.get("packages").cloned().unwrap_or(json!([])),
            "planName": outcome.get("planName").cloned().unwrap_or(Value::Null),
            "planCode": outcome.get("planCode").cloned().unwrap_or(Value::Null),
            "planPaid": outcome.get("planPaid").cloned().unwrap_or(json!(false)),
            "planExpiresAt": outcome.get("planExpiresAt").cloned().unwrap_or(Value::Null),
            "planAutoRenew": outcome.get("planAutoRenew").cloned().unwrap_or(Value::Null),
        }));
    }

    json!({ "ok": true, "items": items, "finishedAt": crate::paths::now_ms() })
}

/// 全部账号的最近 30 天用量，按日合并。
///
/// credit 与请求条数各留一份：国际版的免费模型不计费，`credit` 常年贴着 0，
/// 界面上要能按条数看活跃度。
pub async fn usage() -> Value {
    let accounts = credit_accounts();
    if accounts.is_empty() {
        return json!({ "ok": false, "accounts": [], "days": [], "message": "还没有登录账号" });
    }

    let mut day_credit: std::collections::BTreeMap<String, f64> = Default::default();
    let mut day_count: std::collections::BTreeMap<String, i64> = Default::default();
    let mut rows = Vec::new();

    for account in &accounts {
        let outcome = crate::credits::fetch_usage(account).await;
        let ok = outcome.get("ok").and_then(Value::as_bool).unwrap_or(false);
        let counts = outcome.get("counts").cloned().unwrap_or(json!({}));
        rows.push(json!({
            "id": account.get("id").cloned().unwrap_or(Value::Null),
            "label": account.get("label").cloned().unwrap_or(Value::Null),
            "ok": ok,
            "message": outcome.get("message").cloned().unwrap_or(Value::Null),
            "today": counts.get("today").cloned().unwrap_or(json!(0)),
            "week": counts.get("week").cloned().unwrap_or(json!(0)),
            "month": counts.get("month").cloned().unwrap_or(json!(0)),
            "requests": outcome.get("requests").cloned().unwrap_or(json!(0)),
        }));

        let Some(days) = outcome.get("days").and_then(Value::as_array) else {
            continue;
        };
        for day in days {
            let Some(date) = day.get("date").and_then(Value::as_str) else {
                continue;
            };
            *day_credit.entry(date.to_string()).or_insert(0.0) +=
                day.get("credit").and_then(Value::as_f64).unwrap_or(0.0);
            *day_count.entry(date.to_string()).or_insert(0) +=
                day.get("count").and_then(Value::as_i64).unwrap_or(0);
        }
    }

    let days: Vec<Value> = day_credit
        .keys()
        .map(|date| {
            json!({
                "date": date,
                "credit": ((day_credit.get(date).copied().unwrap_or(0.0)) * 100.0).round() / 100.0,
                "count": day_count.get(date).copied().unwrap_or(0),
            })
        })
        .collect();

    let (today_count, week_count, month_count) = (
        count_sum(&days, 1),
        count_sum(&days, 7),
        count_sum(&days, days.len()),
    );

    json!({
        "ok": true,
        "accounts": rows,
        "days": days,
        "counts": { "today": today_count, "week": week_count, "month": month_count },
        "finishedAt": crate::paths::now_ms(),
    })
}

/// 尾部 N 天的请求条数合计。
fn count_sum(days: &[Value], take: usize) -> i64 {
    let slice = days.len().saturating_sub(take);
    days[slice..]
        .iter()
        .filter_map(|day| day.get("count").and_then(Value::as_i64))
        .sum()
}

// ---------------------------------------------------------------------------
// 每日签到
//
// workbuddyAI 的签到与国内版共用同一套计费接口（`/v2/billing/meter/*`），
// 差别只在域名和请求头。实测要点：
// - 状态在 `data.today_checked_in`（snake_case，客户端会转成驼峰显示）；
// - 正常签到返回 `data.credit` / `data.streak_days` 等；
// - 重复签到返回 HTTP 400 + code 10001「今天已签到，请明天再来」。
// ---------------------------------------------------------------------------

const CHECKIN_STATUS_PATH: &str = "/v2/billing/meter/checkin-activity-status";
const CHECKIN_CLAIM_PATH: &str = "/v2/billing/meter/daily-checkin";

fn checkin_message(value: &Value) -> String {
    value
        .get("msg")
        .or_else(|| value.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

/// 鉴权失效（需要续期后重试）的判定。只看明确信号，网络错误不算。
fn checkin_auth_failure(http: u16, value: &Value) -> bool {
    if http == 401 || http == 403 {
        return true;
    }
    let code = value.get("code").and_then(Value::as_i64).unwrap_or(0);
    if code == 401 || code == 12153 {
        return true;
    }
    let message = checkin_message(value).to_lowercase();
    [
        "unauthorized",
        "invalid_token",
        "invalid token",
        "token expired",
        "token has expired",
    ]
    .iter()
    .any(|needle| message.contains(needle))
}

fn checkin_already(message: &str) -> bool {
    let lower = message.to_lowercase();
    message.contains("已签到") || lower.contains("already") || lower.contains("repeat")
}

fn checkin_done(value: &Value) -> bool {
    value
        .pointer("/data/today_checked_in")
        .or_else(|| value.pointer("/data/todayCheckedIn"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// 签到请求的统一出口：返回 HTTP 状态和 JSON（非 JSON 响应体折成 message）。
async fn checkin_post(path: &str, token: &str, uid: &str) -> (u16, Value) {
    let mut headers = meta_headers(None);
    let pairs = [
        ("Authorization", format!("Bearer {token}")),
        ("Accept", "application/json".to_string()),
        ("Content-Type", "application/json".to_string()),
        ("X-User-Id", uid.to_string()),
        ("X-Domain", "www.workbuddy.ai".to_string()),
    ];
    for (name, value) in pairs {
        if let (Ok(name), Ok(value)) = (
            reqwest::header::HeaderName::from_bytes(name.as_bytes()),
            reqwest::header::HeaderValue::from_str(&value),
        ) {
            headers.insert(name, value);
        }
    }
    match meta_client()
        .post(format!("{API}{path}"))
        .headers(headers)
        .json(&json!({}))
        .send()
        .await
    {
        Ok(response) => {
            let status = response.status().as_u16();
            let text = response.text().await.unwrap_or_default();
            (
                status,
                serde_json::from_str(&text).unwrap_or_else(|_| {
                    json!({ "message": text.chars().take(200).collect::<String>() })
                }),
            )
        }
        Err(error) => (0, json!({ "message": format!("网络错误：{error}") })),
    }
}

fn checkin_item(id: &str, label: &str, ok: bool, result: &str, message: String) -> Value {
    json!({ "id": id, "label": label, "ok": ok, "result": result, "message": message })
}

fn claim_message(data: &Value) -> String {
    let credit = data.get("credit").and_then(Value::as_f64).unwrap_or(0.0);
    let streak = data.get("streak_days").and_then(Value::as_i64).unwrap_or(0);
    let amount = if credit.fract() == 0.0 {
        format!("{}", credit as i64)
    } else {
        format!("{credit:.2}")
    };
    match (credit > 0.0, streak > 0) {
        (true, true) => format!("签到成功 +{amount}（连续 {streak} 天）"),
        (true, false) => format!("签到成功 +{amount}"),
        _ => "签到成功".to_string(),
    }
}

/// 给一个账号签到：先查状态，已签直接返回；未签才提交。遇到 401 续期后重试一次。
async fn checkin_entry(entry: &Value) -> Value {
    let id = entry.get("id").and_then(Value::as_str).unwrap_or("").to_string();
    let label = entry
        .get("account")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| id.clone());
    let mut token = entry
        .get("accessToken")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if token.is_empty() {
        return checkin_item(&id, &label, false, "error", "没有 accessToken，请重新登录".into());
    }
    let uid = claims_of(&token)
        .get("sub")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| id.clone());

    let mut refreshed = false;
    loop {
        let (http, status) = checkin_post(CHECKIN_STATUS_PATH, &token, &uid).await;
        if http == 200 && status.get("code").and_then(Value::as_i64) == Some(0) {
            if checkin_done(&status) {
                return checkin_item(&id, &label, true, "already", "今日已签到".into());
            }
            let (claim_http, claim) = checkin_post(CHECKIN_CLAIM_PATH, &token, &uid).await;
            if claim_http == 200 && claim.get("code").and_then(Value::as_i64) == Some(0) {
                let data = claim.get("data").cloned().unwrap_or_else(|| json!({}));
                return checkin_item(&id, &label, true, "ok", claim_message(&data));
            }
            let message = checkin_message(&claim);
            if checkin_already(&message) {
                return checkin_item(&id, &label, true, "already", "今日已签到".into());
            }
            if !refreshed && checkin_auth_failure(claim_http, &claim) {
                refreshed = true;
                match refresh_entry(&id, &token).await {
                    Ok(next) => {
                        token = next;
                        continue;
                    }
                    Err(error) => return checkin_item(&id, &label, false, "error", error),
                }
            }
            let message = if message.is_empty() {
                format!("签到失败（HTTP {claim_http}）")
            } else {
                message
            };
            return checkin_item(&id, &label, false, "error", message);
        }

        if !refreshed && checkin_auth_failure(http, &status) {
            refreshed = true;
            match refresh_entry(&id, &token).await {
                Ok(next) => {
                    token = next;
                    continue;
                }
                Err(error) => return checkin_item(&id, &label, false, "error", error),
            }
        }
        let message = checkin_message(&status);
        let message = if message.is_empty() {
            format!("查询签到状态失败（HTTP {http}）")
        } else {
            message
        };
        return checkin_item(&id, &label, false, "error", message);
    }
}

/// 给所有已登录的 workbuddyAI 账号签到。同一时刻只跑一轮，并发调用直接跳过。
pub async fn checkin_all() -> Value {
    static RUNNING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = match RUNNING.try_lock() {
        Ok(guard) => guard,
        Err(_) => {
            return json!({
                "ok": true, "skipped": true, "total": 0, "succeeded": 0, "failed": 0,
                "items": [], "message": "签到正在进行中",
            });
        }
    };
    let store = read_store();
    if store.accounts.is_empty() {
        return json!({
            "ok": true, "skipped": true, "total": 0, "succeeded": 0, "failed": 0,
            "items": [], "message": "还没有登录账号",
        });
    }
    let mut items = Vec::with_capacity(store.accounts.len());
    let mut succeeded = 0usize;
    for entry in &store.accounts {
        let id = entry.get("id").and_then(Value::as_str).unwrap_or("").to_string();
        let label = entry
            .get("account")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| id.clone());
        // 今天已经签过的账号直接本地跳过，不再请求接口，避免重复签到。
        let item = if entry_done_today(entry) {
            checkin_item(&id, &label, true, "already", "今日已签到".into())
        } else {
            let item = checkin_entry(entry).await;
            let result = item.get("result").and_then(Value::as_str).unwrap_or("error");
            let message = item.get("message").and_then(Value::as_str).unwrap_or("");
            record_checkin(&id, result, message);
            item
        };
        if item.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            succeeded += 1;
        }
        let message = item.get("message").and_then(Value::as_str).unwrap_or("");
        if item.get("result").and_then(Value::as_str) != Some("already")
            || !entry_done_today(entry)
        {
            log_line(&format!("签到 {label}：{message}"));
        }
        items.push(item);
    }
    let total = items.len();
    json!({
        "ok": true,
        "total": total,
        "succeeded": succeeded,
        "failed": total.saturating_sub(succeeded),
        "items": items,
        "finishedAt": paths::now_ms(),
    })
}

/// 是否有已登录账号（自动签到调度用，不联网）。
pub fn has_accounts() -> bool {
    !read_store().accounts.is_empty()
}

/// 切换当前账号。切换只影响之后的请求，正在跑的流式回答不打断。
pub fn switch_account(id: &str) -> Result<Value, String> {
    let mut store = read_store();
    let who = store
        .accounts
        .iter()
        .find(|item| item.get("id").and_then(Value::as_str) == Some(id))
        .and_then(|item| item.get("account").and_then(Value::as_str))
        .map(str::to_string)
        .ok_or_else(|| "这个账号不在本机登录列表里".to_string())?;
    store.current = Some(id.to_string());
    write_store(&store)?;
    // 探测结论按「账号 + 模型」隔离缓存，切换账号不清缓存：切回来时原来的恢复倒计时还在。
    log_line(&format!("切换账号：{who}"));
    Ok(account())
}

// ---------------------------------------------------------------------------
// 自动路由
// ---------------------------------------------------------------------------

/// 自动路由的候选账号：当前账号排第一，其余按登录列表顺序顺延（尾部回绕到头部）。
/// 只取还有 accessToken 的条目；空壳记录直接跳过，不让它占掉一次重试。
#[derive(Clone)]
struct RouteCandidate {
    id: String,
    access: String,
    account: Option<String>,
}

fn route_candidates(store: &Store) -> Vec<RouteCandidate> {
    let total = store.accounts.len();
    if total == 0 {
        return Vec::new();
    }
    let current_id = current_entry(store)
        .and_then(|entry| entry.get("id").and_then(Value::as_str))
        .map(str::to_string);
    let start = store
        .accounts
        .iter()
        .position(|entry| entry.get("id").and_then(Value::as_str) == current_id.as_deref())
        .unwrap_or(0);
    let mut out = Vec::with_capacity(total);
    for offset in 0..total {
        let entry = &store.accounts[(start + offset) % total];
        let Some(id) = entry.get("id").and_then(Value::as_str) else {
            continue;
        };
        let Some(token) = entry_token(entry) else {
            continue;
        };
        out.push(RouteCandidate {
            id: id.to_string(),
            access: token.access,
            account: token.account,
        });
    }
    out
}

fn candidate_label(candidate: &RouteCandidate) -> String {
    candidate
        .account
        .clone()
        .unwrap_or_else(|| candidate.id.clone())
}

/// 自动路由开关（持久化在 accounts.json 的 `autoRoute`，默认关）。
pub fn set_auto_route(enabled: bool) -> Result<Value, String> {
    let mut store = read_store();
    store.auto_route = enabled;
    write_store(&store)?;
    log_line(&format!(
        "自动路由：{}",
        if enabled { "已开启（额度用尽自动切下一个账号）" } else { "已关闭" }
    ));
    Ok(json!({ "autoRoute": enabled }))
}

/// 自动路由成功后把「使用中」切到真正出字的账号：后续请求直接走它，不用每次再
/// 把已经空了的号试一遍。探测缓存按账号隔离，切换时不用清空。
fn auto_switch_to(candidate: &RouteCandidate) {
    let mut store = read_store();
    if !store
        .accounts
        .iter()
        .any(|entry| entry.get("id").and_then(Value::as_str) == Some(candidate.id.as_str()))
    {
        return;
    }
    store.current = Some(candidate.id.clone());
    if let Err(error) = write_store(&store) {
        log_line(&format!("自动路由写回当前账号失败：{error}"));
    }
}

/// 一次转发失败。`status: None` 表示压根没连上（TLS / 超时）。
struct AttemptError {
    status: Option<u16>,
    text: String,
    retryable: bool,
}

impl AttemptError {
    fn describe(&self) -> String {
        match self.status {
            Some(code) => format!("HTTP {code}"),
            None => "连不上".into(),
        }
    }
}

/// 这次失败该不该换下一个账号再试。
///
/// 值得换号：额度用尽（quota / 6004 / resetAt）、被限流（429）、账号类型不支持这个
/// 模型（换个高等级账号可能就行）、以及令牌彻底失效（401/403 刷新也救不回来、402）。
/// 不值得换号：请求本身有问题（400 参数错、404 模型不存在等）—— 换谁结果都一样。
fn switchable_failure(status: u16, body: &str) -> bool {
    if matches!(status, 401 | 402 | 403 | 429) {
        return true;
    }
    let code = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|value| value.get("code").and_then(Value::as_i64));
    matches!(
        classify_probe_error(code, body).0,
        "quota" | "rate_limit" | "not_allowed"
    )
}

/// 用指定账号把一次对话请求发到上游。401/403 先用该账号自己的 refreshToken 刷一次，
/// 连不上重试两次（上游偶发 TLS 抖动）。成功（2xx）返回响应；否则返回失败详情。
async fn send_chat(
    candidate: &RouteCandidate,
    conversation: &str,
    payload: &Value,
) -> Result<reqwest::Response, AttemptError> {
    let mut access = candidate.access.clone();
    let mut refreshed = false;
    let mut attempt = 0usize;
    loop {
        let sent = client()
            .post(format!("{API}/v2/chat/completions"))
            .headers(upstream_headers(&access, Some(conversation)))
            .json(payload)
            .send()
            .await;
        match sent {
            Ok(response) => {
                let status = response.status();
                if matches!(status.as_u16(), 401 | 403) && !refreshed {
                    refreshed = true;
                    match refresh_entry(&candidate.id, &access).await {
                        Ok(fresh) => {
                            access = fresh;
                            continue;
                        }
                        Err(error) => log_line(&format!("刷新失败：{error}")),
                    }
                }
                if status.is_success() {
                    return Ok(response);
                }
                let text = response.text().await.unwrap_or_default();
                return Err(AttemptError {
                    status: Some(status.as_u16()),
                    retryable: switchable_failure(status.as_u16(), &text),
                    text,
                });
            }
            Err(error) => {
                log_line(&format!("建连失败 第{}次：{error}", attempt + 1));
                if attempt == 2 {
                    return Err(AttemptError {
                        status: None,
                        text: format!("连不上国际版（试了 3 次）：{error}"),
                        retryable: false,
                    });
                }
                tokio::time::sleep(Duration::from_millis(400 * (1 << attempt))).await;
                attempt += 1;
            }
        }
    }
}

/// 所有候选账号都失败后，把第一个失败（也就是用户正在用的那个号的原始错误）原样
/// 交回客户端：记错误列表、写探测缓存（带 resetAt 时给模型行显示恢复倒计时）、透传 body。
fn upstream_failure(model: &str, failure: AttemptError) -> Response<Body> {
    let Some(status) = failure.status else {
        crate::errors::record("wbai", "国际版", model, 502, &failure.text);
        return error_response(
            StatusCode::BAD_GATEWAY,
            format!("上游不可达：{}", failure.text),
        );
    };
    let text = failure.text;
    log_line(&format!(
        "上游 {status} model={model}：{}",
        text.chars().take(300).collect::<String>()
    ));
    // 免费额度用尽会带 resetAt：把结论写进探测缓存，模型行才能显示恢复倒计时。
    if let Some(reset) = reset_at_ms(&text) {
        let mut cache = read_probe_cache();
        cache.insert(
            model.to_string(),
            json!({
                "ok": false,
                "status": "quota",
                "error": "用量已用完",
                "resetAt": reset,
                "at": paths::now_ms(),
            }),
        );
        write_probe_cache(&cache);
    }
    // 面板/弹框要的是「哪类模型 + 一句人话」，原始 JSON 里 displayMsg.zh 才是这句。
    crate::errors::record("wbai", "国际版", model, status, &crate::errors::brief(&text));
    let code = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
    match serde_json::from_str::<Value>(&text) {
        Ok(value) => json_response(code, value),
        Err(_) => json_response(
            code,
            json!({ "error": { "message": text.chars().take(600).collect::<String>() } }),
        ),
    }
}

/// 从本机移除一个账号。移除当前账号时自动切到列表里的下一个。
pub fn remove_account(id: &str) -> Value {
    let mut store = read_store();
    if !drop_account(&mut store, id) {
        return account();
    }
    if let Err(error) = write_store(&store) {
        log_line(&format!("移除账号失败：{error}"));
        return account();
    }
    remove_probe_account(id);
    log_line(&format!("移除账号 {id}"));
    account()
}

/// `remove_account` 的纯逻辑：删完如果删的是当前账号，current 落到剩下的第一条。
fn drop_account(store: &mut Store, id: &str) -> bool {
    let before = store.accounts.len();
    store
        .accounts
        .retain(|item| item.get("id").and_then(Value::as_str) != Some(id));
    let removed = store.accounts.len() != before;
    if removed && store.current.as_deref() == Some(id) {
        store.current = store
            .accounts
            .first()
            .and_then(|item| item.get("id").and_then(Value::as_str))
            .map(str::to_string);
    }
    removed
}

/// 退出当前账号。等价于「从列表里删掉当前这条」，其它账号原样保留。
pub fn logout() -> Value {
    let store = read_store();
    let Some(id) = current_entry(&store)
        .and_then(|entry| entry.get("id").and_then(Value::as_str))
        .map(str::to_string)
    else {
        return account();
    };
    remove_account(&id)
}

// ---------------------------------------------------------------------------
// 托盘调度：本地 OpenAI 兼容服务
// ---------------------------------------------------------------------------

static SERVER: Mutex<Option<tokio::task::JoinHandle<()>>> = Mutex::new(None);
static STARTING: Mutex<bool> = Mutex::new(false);

fn running() -> bool {
    let mut guard = SERVER.lock().unwrap_or_else(|p| p.into_inner());
    match guard.as_ref() {
        Some(handle) => {
            if handle.is_finished() {
                *guard = None;
                false
            } else {
                true
            }
        }
        None => false,
    }
}

pub async fn start() -> Result<Value, String> {
    {
        let mut starting = STARTING.lock().unwrap_or_else(|p| p.into_inner());
        if *starting {
            return Err("正在启动中".into());
        }
        *starting = true;
    }
    let result = start_inner().await;
    *STARTING.lock().unwrap_or_else(|p| p.into_inner()) = false;
    result
}

async fn start_inner() -> Result<Value, String> {
    if running() {
        return Ok(status().await);
    }
    if read_token().is_none() {
        return Err("还没有登录国际版账号，请先点「登录国际版」".into());
    }
    if std::net::TcpStream::connect(("127.0.0.1", PORT)).is_ok() {
        return Err(format!(
            "端口 {PORT} 已被占用。若之前用独立脚本跑过摆渡，请先停掉它再启动。"
        ));
    }
    ensure_dir()?;

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", PORT))
        .await
        .map_err(|error| format!("绑定端口 {PORT} 失败：{error}"))?;

    let handle = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let io = TokioIo::new(stream);
            tokio::spawn(async move {
                let service = service_fn(route);
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(io, service)
                    .await;
            });
        }
    });

    *SERVER.lock().unwrap_or_else(|p| p.into_inner()) = Some(handle);
    let _ = fs::write(enabled_marker(), b"1");
    log_line(&format!("服务已启动 http://127.0.0.1:{PORT}/v1"));
    // 上一次停止时把 models.json 里的条目摘掉了，这里按勾选补回来 ——
    // 否则用户「停了再开」，WorkBuddy 里就看不到国际版模型了。
    let _ = import_selected();
    Ok(status().await)
}

pub async fn stop() -> Result<Value, String> {
    let handle = SERVER.lock().unwrap_or_else(|p| p.into_inner()).take();
    if let Some(handle) = handle {
        handle.abort();
        // abort 到端口真正释放有一小段延迟，等它一下，避免「刚停就起」撞端口。
        for _ in 0..50 {
            if std::net::TcpStream::connect(("127.0.0.1", PORT)).is_err() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    let _ = fs::remove_file(enabled_marker());
    log_line("服务已停止");
    // 转发口已经没了：models.json 里指向它的条目必须一起清掉，否则 WorkBuddy
    // 的模型下拉里还是那两个「国际 · xxx」，一选就报连接失败。
    let cleaned = unimport_owned();
    Ok(json!({
        "running": false,
        "phase": "stopped",
        "message": "已停止",
        "unimport": cleaned,
    }))
}

/// 退出钩子用的同步版本：事件循环退出时没有 tokio 运行时可以 await。
pub fn stop_blocking() {
    if let Some(handle) = SERVER.lock().unwrap_or_else(|p| p.into_inner()).take() {
        handle.abort();
    }
}

/// 进程退出时用：先停服务，再把 `models.json` 里指向它的条目摘掉。
///
/// 摆渡是**进程内**服务，进程一没，8799 就不存在了。以前退出只 abort 不清理，
/// WorkBuddy 的下拉里还挂着「国际 · xxx」，选中就是一次连不上 ——
/// 这正是「没启动但模型还在」的来源。`enabled` marker 保留不动，
/// 下次启动会照常自动拉起并补回条目。
pub fn shutdown() {
    stop_blocking();
    // `unimport_owned` 自己会记「摘掉了哪几个」，这里不再重复打一行。
    let _ = unimport_owned();
}

pub async fn status() -> Value {
    let token = read_token();
    let is_running = running();
    // 直连 WorkBuddy AI 客户端撞限时，客户端日志里的 429 同样触发反推 —— 用当前
    // 账号去查明细。增量扫描，首次见到某个日志文件从末尾开始，不回放历史。
    let scan_account = {
        let store = read_store();
        current_entry(&store).map(credit_account)
    };
    if let Some(account) = scan_account {
        tokio::spawn(async move {
            crate::quota::scan_wbai_client_logs(&account).await;
        });
    }
    let mut base = json!({
        "running": is_running,
        "port": PORT,
        "endpoint": format!("http://127.0.0.1:{PORT}/v1"),
        "dataDir": data_dir().to_string_lossy(),
        "loggedIn": token.is_some(),
        "account": token.as_ref().and_then(|t| t.account.clone()),
        "autoRoute": read_store().auto_route,
    });
    // 头部一行要显示「共 N 个 · M 个免费 · K 个已选」，目录有 30 秒缓存，成本可忽略。
    let catalog = catalog_cached();
    base["models"] = json!({
        "total": catalog.models.len(),
        "free": catalog.models.iter().filter(|model| model.free).count(),
        "selected": effective_selection(&catalog.models).len(),
    });
    if !is_running {
        base["phase"] = json!("stopped");
        base["message"] = json!(if token.is_some() { "未在运行" } else { "未登录" });
        return base;
    }
    base["phase"] = json!("ready");
    base["message"] = json!("运行中");
    base
}

/// 应用启动时的自动拉起：只有用户上次主动开过才启动。
pub fn autostart_on_launch() {
    if !enabled_marker().exists() {
        // 没打算跑：顺手把 models.json 里残留的条目清掉。老版本停摆渡时不清模型，
        // 升级上来会停在「服务已停、模型还挂着」的状态，选一次就报连接失败。
        let _ = unimport_owned();
        return;
    }
    tauri::async_runtime::spawn(async {
        if let Err(error) = start().await {
            // 拉起失败（token 失效、端口被占）时服务并不存在，模型就不能继续挂在
            // WorkBuddy 里。删掉 marker 免得每次开机都白试一遍，用户想用时自己开。
            log_line(&format!("[autostart] {error}（已停用自动启动并清理残留模型）"));
            let _ = fs::remove_file(enabled_marker());
            let _ = unimport_owned();
        }
    });
}

/// 日志尾部：一行一条，前端只读不写。
pub fn logs(lines: usize) -> Value {
    let text = fs::read_to_string(log_file()).unwrap_or_default();
    let tail: Vec<String> = text
        .lines()
        .rev()
        .take(lines)
        .map(str::to_string)
        .collect();
    json!({
        "lines": tail.into_iter().rev().collect::<Vec<String>>(),
        "file": log_file().to_string_lossy(),
    })
}

// ---------------------------------------------------------------------------
// 请求体归一化与 SSE 聚合
// ---------------------------------------------------------------------------

/// 上游只收流式、且首条必须是 system。这里统一补齐，客户端不需要知道这些约束。
fn normalize(mut body: Value) -> Value {
    if let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) {
        let first_is_system = messages
            .first()
            .and_then(|message| message.get("role"))
            .and_then(Value::as_str)
            == Some("system");
        if !first_is_system {
            messages.insert(0, json!({ "role": "system", "content": DEFAULT_SYSTEM }));
        }
    } else {
        body["messages"] = json!([
            { "role": "system", "content": DEFAULT_SYSTEM }
        ]);
    }
    body["stream"] = json!(true);
    if let Some(object) = body.as_object_mut() {
        // stream_options 是 OpenAI 的用法，上游不认，去掉免得判非法请求。
        object.remove("stream_options");
    }
    body
}

#[derive(Default)]
struct Agg {
    id: Option<String>,
    model: Option<String>,
    created: Option<i64>,
    text: String,
    reason: String,
    usage: Option<Value>,
    finish: Option<String>,
    role: Option<String>,
    /// index → (id, name, arguments)
    tools: HashMap<u32, (String, String, String)>,
}

impl Agg {
    fn feed_line(&mut self, line: &str) {
        let line = line.trim();
        let Some(payload) = line.strip_prefix("data:") else {
            return;
        };
        let payload = payload.trim();
        if payload.is_empty() || payload == "[DONE]" {
            return;
        }
        let Ok(value) = serde_json::from_str::<Value>(payload) else {
            return;
        };
        if self.id.is_none() {
            self.id = value.get("id").and_then(Value::as_str).map(str::to_string);
        }
        if self.model.is_none() {
            self.model = value.get("model").and_then(Value::as_str).map(str::to_string);
        }
        if let Some(created) = value.get("created").and_then(Value::as_i64) {
            self.created = Some(created);
        }
        if let Some(usage) = value.get("usage").filter(|v| !v.is_null()) {
            self.usage = Some(usage.clone());
        }
        let Some(choices) = value.get("choices").and_then(Value::as_array) else {
            return;
        };
        for choice in choices {
            if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
                if !reason.is_empty() {
                    self.finish = Some(reason.to_string());
                }
            }
            let Some(delta) = choice.get("delta") else {
                continue;
            };
            if let Some(role) = delta.get("role").and_then(Value::as_str) {
                self.role = Some(role.to_string());
            }
            if let Some(text) = delta.get("content").and_then(Value::as_str) {
                self.text.push_str(text);
            }
            if let Some(reason) = delta
                .get("reasoning_content")
                .or_else(|| delta.get("reasoning"))
                .and_then(Value::as_str)
            {
                self.reason.push_str(reason);
            }
            if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                for call in calls {
                    let index = call.get("index").and_then(Value::as_u64).unwrap_or(0) as u32;
                    let slot = self.tools.entry(index).or_default();
                    if let Some(id) = call.get("id").and_then(Value::as_str) {
                        slot.0 = id.to_string();
                    }
                    if let Some(function) = call.get("function") {
                        if let Some(name) = function.get("name").and_then(Value::as_str) {
                            slot.1.push_str(name);
                        }
                        if let Some(arguments) = function.get("arguments").and_then(Value::as_str) {
                            slot.2.push_str(arguments);
                        }
                    }
                }
            }
        }
    }

    fn into_completion(self) -> Value {
        let has_tools = !self.tools.is_empty();
        let mut message = json!({
            "role": self.role.unwrap_or_else(|| "assistant".into()),
            "content": if self.text.is_empty() && has_tools { Value::Null } else { json!(self.text) },
        });
        if !self.reason.is_empty() {
            message["reasoning_content"] = json!(self.reason);
        }
        if has_tools {
            let mut indexes: Vec<&u32> = self.tools.keys().collect();
            indexes.sort();
            let calls: Vec<Value> = indexes
                .into_iter()
                .map(|index| {
                    let (id, name, arguments) = &self.tools[index];
                    json!({
                        "id": if id.is_empty() { format!("call_{index}") } else { id.clone() },
                        "type": "function",
                        "function": {
                            "name": name,
                            "arguments": if arguments.is_empty() { "{}".into() } else { arguments.clone() },
                        },
                    })
                })
                .collect();
            message["tool_calls"] = json!(calls);
        }
        let finish = self.finish.unwrap_or_else(|| {
            if has_tools {
                "tool_calls".into()
            } else {
                "stop".into()
            }
        });
        let mut out = json!({
            "id": self.id.unwrap_or_else(|| format!("chatcmpl-{}", uuid::Uuid::new_v4().simple())),
            "object": "chat.completion",
            "created": self.created.unwrap_or_else(|| paths::now_ms() / 1000),
            "model": self.model.unwrap_or_else(|| "deepseek-v4.1-flash".into()),
            "choices": [{ "index": 0, "message": message, "finish_reason": finish }],
        });
        if let Some(usage) = self.usage {
            out["usage"] = usage;
        }
        out
    }
}

/// 把上游 SSE 读干净并聚合成一条 `chat.completion`。
async fn aggregate(mut response: reqwest::Response) -> Result<Value, String> {
    let mut agg = Agg::default();
    let mut buffer = String::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| format!("读取上游数据失败：{error}"))?
    {
        buffer.push_str(&String::from_utf8_lossy(&chunk));
        while let Some(position) = buffer.find('\n') {
            let line: String = buffer.drain(..=position).collect();
            agg.feed_line(line.trim_end_matches(['\r', '\n']));
        }
    }
    if !buffer.trim().is_empty() {
        agg.feed_line(buffer.trim_end_matches(['\r', '\n']));
    }
    Ok(agg.into_completion())
}

// ---------------------------------------------------------------------------
// HTTP 服务
// ---------------------------------------------------------------------------

type Body = BoxBody<Bytes, std::io::Error>;

fn json_response(status: StatusCode, value: Value) -> Response<Body> {
    let bytes = Bytes::from(serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec()));
    Response::builder()
        .status(status)
        .header("Content-Type", "application/json; charset=utf-8")
        .header("Access-Control-Allow-Origin", "*")
        .body(
            Full::new(bytes)
                .map_err(|never| match never {})
                .boxed(),
        )
        .expect("构造 JSON 响应失败")
}

fn error_response(status: StatusCode, message: impl Into<String>) -> Response<Body> {
    json_response(status, json!({ "error": { "message": message.into() } }))
}

async fn route(request: Request<Incoming>) -> Result<Response<Body>, std::convert::Infallible> {
    let path = request.uri().path().trim_end_matches('/').to_string();
    let method = request.method().clone();

    let response = match (method, path.as_str()) {
        (Method::OPTIONS, _) => Response::builder()
            .status(StatusCode::NO_CONTENT)
            .header("Access-Control-Allow-Origin", "*")
            .header("Access-Control-Allow-Headers", "*")
            .header("Access-Control-Allow-Methods", "GET,POST,OPTIONS")
            .body(Full::new(Bytes::new()).map_err(|never| match never {}).boxed())
            .expect("构造预检响应失败"),
        (Method::GET, p) if p.ends_with("/models") => {
            let catalog = catalog_cached();
            json_response(
                StatusCode::OK,
                json!({
                    "object": "list",
                    "data": catalog.models.iter().map(|model| json!({
                        "id": client_model_id(model),
                        "object": "model",
                        "owned_by": "workbuddy-ai",
                        "name": model.name,
                        "credits": model.credits,
                    })).collect::<Vec<Value>>(),
                }),
            )
        }
        (Method::GET, p) if p.ends_with("/health") => json_response(
            StatusCode::OK,
            json!({ "ok": true, "upstream": format!("{API}/v2/chat/completions"), "channel": "direct" }),
        ),
        (Method::POST, p) if p.ends_with("/chat/completions") => {
            chat(request).await
        }
        _ => error_response(StatusCode::NOT_FOUND, "未知路径"),
    };
    Ok(response)
}

async fn chat(request: Request<Incoming>) -> Response<Body> {
    let started = std::time::Instant::now();
    // 会话 id 可能在请求头里，读 body 之前先留下来
    let inbound = request.headers().clone();
    let body_bytes = match request.into_body().collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(error) => return error_response(StatusCode::BAD_REQUEST, format!("读取请求体失败：{error}")),
    };
    let body: Value = match serde_json::from_slice(&body_bytes) {
        Ok(value) => value,
        Err(error) => return error_response(StatusCode::BAD_REQUEST, format!("请求体不是 JSON：{error}")),
    };

    let want_stream = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let mut payload = normalize(body);
    // 客户端发过来的是我们导入时加的 `wbai/xxx`，上游只认裸 id，这里剥掉。
    let requested = payload
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let model = strip_client_prefix(&requested).to_string();
    payload["model"] = json!(model);
    if model.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "请求里没有 model");
    }
    // 同一个会话要复用同一个 id，否则上游每轮都按新对话处理（prompt cache 全落空）。
    let conversation = conversation_id(&inbound, &payload);
    // 只统计、不改请求体：客户端发什么就转发什么，摘字段反而可能让它等不到想要的帧。
    let tools_count = payload
        .get("tools")
        .and_then(Value::as_array)
        .map(|list| list.len())
        .unwrap_or(0);

    let store = read_store();
    let auto_route = store.auto_route;
    let mut candidates = route_candidates(&store);
    if !auto_route {
        // 关着自动路由时只认当前账号，行为和以前完全一致。
        candidates.truncate(1);
    }
    if candidates.is_empty() {
        crate::errors::record("wbai", "国际版", &model, 401, "还没有登录国际版账号");
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, "还没有登录国际版账号");
    }
    let started_id = candidates[0].id.clone();
    let started_label = candidate_label(&candidates[0]);

    // 按候选顺序尝试：只有当前账号失败在「账号侧」（额度用尽 / 限流 / 不支持 / 令牌失效）
    // 且自动路由开着，才轮到下一个账号。失败都发生在流开始之前，客户端还没拿到任何
    // 字节，换号重发对它完全透明。
    let mut chosen: Option<(RouteCandidate, reqwest::Response)> = None;
    let mut first_failure: Option<AttemptError> = None;
    let total = candidates.len();
    for (index, candidate) in candidates.iter().enumerate() {
        match send_chat(candidate, &conversation, &payload).await {
            Ok(response) => {
                chosen = Some((candidate.clone(), response));
                break;
            }
            Err(failure) => {
                // 撞限反推：6004 + resetAt 是「这个号在这个模型上到上限了」的信号，
                // 当场回查当天该模型已用的条数，记为额度样本（旁路异步，不阻塞请求）。
                if let Some(reset) = reset_at_ms(&failure.text) {
                    // 同时把这个账号的恢复倒计时写进它自己的探测缓存：就算自动路由
                    // 随后切到别的账号，切回这个号时模型行仍能看到剩余时间。
                    write_probe_for(
                        &candidate.id,
                        &model,
                        json!({
                            "ok": false,
                            "status": "quota",
                            "error": "用量已用完",
                            "resetAt": reset,
                            "at": paths::now_ms(),
                        }),
                    );
                    let account = json!({
                        "id": candidate.id.clone(),
                        "label": candidate_label(candidate),
                        "access_token": candidate.access.clone(),
                        "domain": "www.workbuddy.ai",
                    });
                    let hit_model = model.clone();
                    tokio::spawn(async move {
                        crate::quota::observe("wbai", &account, &hit_model, Some(reset)).await;
                    });
                }
                let more = auto_route && failure.retryable && index + 1 < total;
                if auto_route && failure.retryable {
                    log_line(&format!(
                        "账号 {} 不可用（{}），{}",
                        candidate_label(candidate),
                        failure.describe(),
                        if more {
                            "自动换下一个账号重试"
                        } else {
                            "后面没有可用账号了"
                        }
                    ));
                }
                if first_failure.is_none() {
                    first_failure = Some(failure);
                }
                if !more {
                    break;
                }
            }
        }
    }

    let Some((candidate, response)) = chosen else {
        let Some(failure) = first_failure else {
            return error_response(StatusCode::BAD_GATEWAY, "上游没有返回");
        };
        return upstream_failure(&model, failure);
    };

    // 真的用上了后面的账号：把「使用中」落到它上面，后续请求直接走它，不用每次再白试
    // 一遍已经空了的号。
    if candidate.id != started_id {
        auto_switch_to(&candidate);
        log_line(&format!(
            "自动路由：{} → {}（后续请求直接用新账号）",
            started_label,
            candidate_label(&candidate)
        ));
    }

    if !want_stream {
        return match aggregate(response).await {
            Ok(completion) => {
                let finish = completion["choices"][0]["finish_reason"]
                    .as_str()
                    .unwrap_or("stop");
                log_line(&format!(
                    "完成 model={model} finish={finish} 非流式 tools={tools_count} 耗时={}ms",
                    started.elapsed().as_millis()
                ));
                json_response(StatusCode::OK, completion)
            }
            Err(error) => {
                log_line(&format!("非流式失败 model={model}：{error}"));
                crate::errors::record("wbai", "国际版", &model, 502, &error);
                error_response(StatusCode::BAD_GATEWAY, error)
            }
        };
    }

    log_line(&format!(
        "开始流式 model={model} tools={tools_count} 请求体={}KB",
        body_bytes.len() / 1024
    ));

    // 上游偶发在最后一个数据帧后直接关连接、不发 `data: [DONE]`。客户端会一直等
    // 结束标记 —— 表现就是「请求很久」或「忽然报错」。这里自己盯着流，结束前
    // 没见到 [DONE] 就补一个，并顺手打一行统计（字节数 / 耗时 / 是否补过）。
    let done_seen = Arc::new(AtomicBool::new(false));
    let done_in_body = done_seen.clone();
    let tail_done = done_seen.clone();
    let stats_done = done_seen.clone();
    let bytes_out = Arc::new(AtomicU64::new(0));
    let bytes_in_body = bytes_out.clone();
    let stats_bytes = bytes_out.clone();
    let head_seen = Arc::new(AtomicBool::new(false));
    let head_probe = head_seen.clone();
    let head_model = model.clone();
    let stats_model = model.clone();

    let err_model = model.clone();
    let head = response
        .bytes_stream()
        .map_err(move |error| {
            // 流在半路断开：客户端看到的是「回答到一半停了」，这里记一条才好对上。
            crate::errors::record(
                "wbai",
                "国际版",
                &err_model,
                0,
                &format!("流式响应中断：{error}"),
            );
            std::io::Error::other(error)
        })
        .map_ok(move |chunk| {
            if chunk.windows(6).any(|window| window == b"[DONE]") {
                done_in_body.store(true, Ordering::Relaxed);
            }
            if !head_probe.swap(true, Ordering::Relaxed) {
                log_line(&format!("首帧已到达 model={head_model}"));
            }
            bytes_in_body.fetch_add(chunk.len() as u64, Ordering::Relaxed);
            Frame::data(chunk)
        });

    let tail = futures_util::stream::once(async move {
        if tail_done.load(Ordering::Relaxed) {
            return None;
        }
        Some(Ok::<_, std::io::Error>(Frame::data(Bytes::from_static(
            b"\n\ndata: [DONE]\n\n",
        ))))
    })
    .filter_map(|item| async move { item });

    let stats = futures_util::stream::once(async move {
        log_line(&format!(
            "流式结束 model={stats_model} 字节={} done={} 耗时={}ms",
            stats_bytes.load(Ordering::Relaxed),
            stats_done.load(Ordering::Relaxed),
            started.elapsed().as_millis()
        ));
        None::<Result<Frame<Bytes>, std::io::Error>>
    })
    .filter_map(|item| async move { item });

    let body = BodyExt::boxed(StreamBody::new(head.chain(tail).chain(stats)));
    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "text/event-stream; charset=utf-8")
        .header("Cache-Control", "no-cache")
        .header("Access-Control-Allow-Origin", "*")
        .body(body)
        .unwrap_or_else(|_| error_response(StatusCode::INTERNAL_SERVER_ERROR, "构造流式响应失败"))
}

// ---------------------------------------------------------------------------
// 面板数据：目录 + 选择 + 探测缓存
// ---------------------------------------------------------------------------

/// 给面板一整份数据。面板只在切到本页和操作后拉一次，不走状态轮询 ——
/// 目录有 30 秒缓存，探测结论有 10 分钟缓存，重复拉也不贵。
pub fn models_view() -> Value {
    let catalog = catalog_cached();
    let selected = effective_selection(&catalog.models);
    let chosen: std::collections::HashSet<&str> = selected.iter().map(String::as_str).collect();
    let probes = read_probe_cache();

    let items: Vec<Value> = catalog
        .models
        .iter()
        .map(|model| {
            json!({
                "id": model.id,
                "name": model.name,
                "credits": model.credits,
                "free": model.free,
                "input": model.input,
                "output": model.output,
                "images": model.images,
                "tools": model.tools,
                "reasoning": model.reasoning,
                "selected": chosen.contains(model.id.as_str()),
                "verdict": probes.get(&model.id).cloned().unwrap_or(Value::Null),
                // 撞限反推出来的额度上限（没撞过限就是 null）
                "observed": crate::quota::observed("wbai", &model.id),
            })
        })
        .collect();

    let free = catalog.models.iter().filter(|m| m.free).count();
    let ready = probes
        .values()
        .filter(|value| value.get("ok").and_then(Value::as_bool) == Some(true))
        .count();

    json!({
        "models": items,
        "source": catalog.source,
        "total": catalog.models.len(),
        "free": free,
        "selected": selected.len(),
        "ready": ready,
        "catalogDir": catalog_dir().to_string_lossy(),
        "endpoint": format!("http://127.0.0.1:{PORT}/v1"),
    })
}

/// 勾选/取消一个模型。面板的开关只落到 `selection.json`，不碰 models.json ——
/// 用户可以先挑好，再一次性导入。
pub fn set_selection(model: String, selected: bool) -> Result<Value, String> {
    let catalog = catalog_cached();
    if !catalog.models.iter().any(|entry| entry.id == model) {
        return Err(format!("目录里没有这个模型：{model}"));
    }
    let mut list = effective_selection(&catalog.models);
    let position = list.iter().position(|id| id == &model);
    match (selected, position) {
        (true, None) => list.push(model.clone()),
        (false, Some(index)) => {
            list.remove(index);
        }
        _ => {}
    }
    write_selection(&list)?;
    Ok(json!({ "ok": true, "model": model, "selected": selected, "count": list.len() }))
}

// ---------------------------------------------------------------------------
// 导入到国内版模型列表
// ---------------------------------------------------------------------------

fn models_file() -> PathBuf {
    paths::home_dir().join(".workbuddy/models.json")
}

/// 这条记录是不是我们放的。
///
/// 除了认 `wbaiOwner` 字段，还认指向本机转发口的 url —— 上一版导入的条目没有
/// 那个字段，靠 url 才能一起清掉，否则升级后会留下一条旧 id 的重复模型。
fn is_owned_entry(item: &Value) -> bool {
    if item.get(OWNER_FIELD).and_then(Value::as_str) == Some(OWNER) {
        return true;
    }
    item.get("url")
        .and_then(Value::as_str)
        .map(|url| {
            url.contains(&format!("127.0.0.1:{PORT}")) || url.contains(&format!("localhost:{PORT}"))
        })
        .unwrap_or(false)
}

fn client_model_id(model: &ModelEntry) -> String {
    format!("{CLIENT_PREFIX}{}", model.id)
}

/// 客户端可见 id（`wbai/xxx`）还原成上游真实 id。用户在 WorkBuddy 里看到的就是
/// 我们加的 id，原样发上去会被上游判成「不认识这个模型」。
fn strip_client_prefix(model: &str) -> &str {
    model.strip_prefix(CLIENT_PREFIX).unwrap_or(model)
}

/// 备份 models.json。只留最近 5 份：重启频繁时别把用户目录塞满。
fn backup_models(path: &PathBuf) {
    let Some(dir) = path.parent() else {
        return;
    };
    let stamp = paths::now_ms();
    let target = dir.join(format!("models.json.wbai-{stamp}.bak"));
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
                .map(|name| name.starts_with("models.json.wbai-") && name.ends_with(".bak"))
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
fn replace_file(path: &PathBuf, text: &str) -> std::io::Result<()> {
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

/// 把勾选的模型写进国内版 `~/.workbuddy/models.json`。
///
/// 规则与「模型摆渡」一致：只增删自己标记过的条目，用户手写的模型一条都不改；
/// id 撞上了就跳过（宁可少导一个，也不能覆盖别人的配置）。
pub fn import_selected() -> Value {
    import_into(&models_file())
}

/// 从 `models.json` 里摘掉本功能写进去的条目。
///
/// 用户主动停掉摆渡时调用：转发服务（本进程内的 8799）已经不在了，条目还留着的
/// 话，WorkBuddy 模型下拉里仍然是「国际 · xxx」，选中就是一条连不上的死链 ——
/// 用户看到的是「功能坏了」，其实只是停摆渡时没清干净。
/// 只动自己认领的条目（`is_owned_entry`），用户手写的一条不碰。
pub fn unimport_owned() -> Value {
    unimport_into(&models_file())
}

fn unimport_into(path: &PathBuf) -> Value {
    for attempt in 0..3 {
        let original = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return json!({ "ok": true, "removed": 0, "file": path.to_string_lossy() })
            }
            Err(error) => {
                return json!({ "ok": false, "error": format!("读 models.json 失败：{error}") })
            }
        };
        let document: Value = match serde_json::from_str(&original) {
            Ok(value) => value,
            Err(error) => {
                return json!({
                    "ok": false,
                    "error": format!("models.json 不是合法 JSON，没有改动：{error}"),
                })
            }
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
            _ => return json!({ "ok": false, "error": "models.json 结构不认识，没有改动" }),
        };

        let removed: Vec<String> = list
            .iter()
            .filter(|item| is_owned_entry(item))
            .filter_map(|item| item.get("id").and_then(Value::as_str).map(str::to_string))
            .collect();
        if removed.is_empty() {
            return json!({ "ok": true, "removed": 0, "file": path.to_string_lossy() });
        }
        let kept: Vec<Value> = list.into_iter().filter(|item| !is_owned_entry(item)).collect();

        let text = match wrapper.as_mut() {
            Some(object) => {
                object.insert("models".into(), json!(kept));
                if let Some(available) = object.get_mut("availableModels").and_then(Value::as_array_mut) {
                    available.retain(|id| {
                        id.as_str()
                            .map(|id| !removed.iter().any(|gone| gone == id))
                            .unwrap_or(true)
                    });
                }
                serde_json::to_string_pretty(&Value::Object(object.clone()))
            }
            None => serde_json::to_string_pretty(&Value::Array(kept)),
        };
        let Ok(text) = text else {
            return json!({ "ok": false, "error": "序列化 models.json 失败" });
        };

        match fs::read_to_string(path) {
            Ok(current) if current != original => {
                if attempt == 2 {
                    return json!({ "ok": false, "error": "models.json 正在被其它程序修改，稍后重试" });
                }
                continue;
            }
            _ => {}
        }
        if path.exists() {
            backup_models(path);
        }
        if let Err(error) = replace_file(path, &text) {
            return json!({ "ok": false, "error": format!("写 models.json 失败：{error}") });
        }
        log_line(&format!(
            "摆渡已停止，从 models.json 摘掉 {} 个国际版模型：{}",
            removed.len(),
            removed.join(", ")
        ));
        return json!({
            "ok": true,
            "removed": removed.len(),
            "ids": removed,
            "file": path.to_string_lossy(),
        });
    }
    json!({ "ok": false, "error": "models.json 一直在变，稍后重试" })
}

/// 真正干活的版本，路径可注入 —— 单元测试要在临时目录里验证合并规则，
/// 不能拿用户真实的 models.json 做实验。
fn import_into(path: &PathBuf) -> Value {
    let catalog = catalog_cached();
    let selected = effective_selection(&catalog.models);
    if selected.is_empty() {
        return json!({ "ok": false, "error": "没勾选任何模型。先在列表里打开要导入的模型。" });
    }
    let chosen: std::collections::HashSet<&str> = selected.iter().map(String::as_str).collect();
    let endpoint = format!("http://127.0.0.1:{PORT}/v1/chat/completions");

    // 读-改-写之间可能被别的工具（模型摆渡、用户手改）动过，被动了就重来一遍，
    // 最多三轮；三轮还撞就如实报错，绝不硬写覆盖。
    for attempt in 0..3 {
        let original = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => "[]".to_string(),
            Err(error) => {
                return json!({ "ok": false, "error": format!("读 models.json 失败：{error}") })
            }
        };
        let document: Value = match serde_json::from_str(&original) {
            Ok(value) => value,
            Err(error) => {
                return json!({
                    "ok": false,
                    "error": format!("models.json 不是合法 JSON，没有改动：{error}"),
                })
            }
        };

        // 兼容两种形态：数组，或 `{ models: [...] }`。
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
            _ => {
                return json!({ "ok": false, "error": "models.json 结构不认识，没有改动" });
            }
        };

        let removed: Vec<String> = list
            .iter()
            .filter(|item| is_owned_entry(item))
            .filter_map(|item| item.get("id").and_then(Value::as_str).map(str::to_string))
            .collect();
        let kept: Vec<Value> = list
            .into_iter()
            .filter(|item| !is_owned_entry(item))
            .collect();
        let mut taken: std::collections::HashSet<String> = kept
            .iter()
            .filter_map(|item| item.get("id").and_then(Value::as_str).map(str::to_string))
            .collect();

        let mut entries: Vec<Value> = Vec::new();
        let mut skipped: Vec<String> = Vec::new();
        for model in catalog.models.iter().filter(|m| chosen.contains(m.id.as_str())) {
            let id = client_model_id(model);
            if taken.contains(&id) || taken.contains(&model.id) {
                skipped.push(model.id.clone());
                continue;
            }
            taken.insert(id.clone());
            entries.push(json!({
                "id": id,
                // 名字里带「国际」是为了在 WorkBuddy 的下拉里一眼看出走的是哪条链路。
                "name": format!("国际 · {}", model.name),
                "vendor": "Custom",
                "url": endpoint,
                "apiKey": "local",
                "maxInputTokens": if model.input > 0 { json!(model.input) } else { Value::Null },
                "maxOutputTokens": if model.output > 0 { json!(model.output) } else { Value::Null },
                "supportsToolCall": model.tools,
                "supportsImages": model.images,
                "supportsReasoning": model.reasoning,
                "useCustomProtocol": false,
                OWNER_FIELD: OWNER,
            }));
        }

        let count = entries.len();
        let mut combined = kept.clone();
        combined.extend(entries);

        let text = match wrapper.as_mut() {
            Some(object) => {
                object.insert("models".into(), json!(combined));
                // 对象形态里可能还有一份可用 id 列表：把自己刚摘掉的 id 一起摘掉，
                // 用户自己加进这份列表的 id 保持原样。
                if let Some(available) = object.get_mut("availableModels").and_then(Value::as_array_mut) {
                    available.retain(|id| {
                        id.as_str()
                            .map(|id| !removed.iter().any(|gone| gone == id))
                            .unwrap_or(true)
                    });
                }
                serde_json::to_string_pretty(&Value::Object(object.clone()))
            }
            None => serde_json::to_string_pretty(&Value::Array(combined)),
        };
        let Ok(text) = text else {
            return json!({ "ok": false, "error": "序列化 models.json 失败" });
        };

        // rename 之前再确认一次：原文没被别人改过才落盘。
        match fs::read_to_string(path) {
            Ok(current) if current != original => {
                if attempt == 2 {
                    return json!({ "ok": false, "error": "models.json 正在被其它程序修改，稍后重试" });
                }
                continue;
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return json!({ "ok": false, "error": format!("复核 models.json 失败：{error}") })
            }
        }

        if path.exists() {
            backup_models(path);
        }
        if let Err(error) = replace_file(path, &text) {
            return json!({ "ok": false, "error": format!("写 models.json 失败：{error}") });
        }
        log_line(&format!("已导入 {count} 个模型到 {}", path.to_string_lossy()));
        return json!({
            "ok": true,
            "count": count,
            "skipped": skipped,
            "file": path.to_string_lossy(),
            "endpoint": format!("http://127.0.0.1:{PORT}/v1"),
            "restart": "需要完全退出并重开国内版 WorkBuddy 才能在模型列表里看到",
        });
    }

    json!({ "ok": false, "error": "写 models.json 失败：重试三轮仍未拿到稳定的文件" })
}

/// `availableModels` 里上一次留下的自有 id 要被摘掉，判断依据就是刚才被清掉的
/// 自有条目 id。用户自己加进这份列表的 id 原样留着。
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_inserts_system() {
        let body = json!({ "model": "x", "messages": [{ "role": "user", "content": "hi" }] });
        let out = normalize(body);
        assert_eq!(out["messages"][0]["role"], "system");
        assert_eq!(out["stream"], true);
    }

    #[test]
    fn normalize_keeps_existing_system() {
        let body = json!({
            "messages": [
                { "role": "system", "content": "a" },
                { "role": "user", "content": "b" }
            ]
        });
        let out = normalize(body);
        assert_eq!(out["messages"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn aggregate_collects_text_and_tools() {
        let mut agg = Agg::default();
        agg.feed_line(r#"data: {"id":"x","model":"m","choices":[{"index":0,"delta":{"content":"你"}}]}"#);
        agg.feed_line(r#"data: {"id":"x","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"f","arguments":"{}"}}]}}]}"#);
        let out = agg.into_completion();
        assert_eq!(out["choices"][0]["message"]["content"], "你");
        assert_eq!(out["choices"][0]["finish_reason"], "tool_calls");
    }

    #[test]
    fn credits_label_reads_all_known_shapes() {
        assert_eq!(credits_label(&json!({ "credits": "x0.00" })), ("免费".into(), true));
        assert_eq!(
            credits_label(&json!({ "credits": "x0.29 credits" })),
            ("0.29×".into(), false)
        );
        assert_eq!(
            credits_label(&json!({ "credits": "x10.00 credits" })),
            ("10.00×".into(), false)
        );
        let (label, free) = credits_label(&json!({}));
        assert_eq!(label, "—");
        assert!(!free);
    }

    #[test]
    fn client_prefix_is_reversible() {
        for model in catalog().models {
            let client = client_model_id(&model);
            assert_eq!(strip_client_prefix(&client), model.id);
        }
        // 用户手写的裸 id 不能被误伤。
        assert_eq!(strip_client_prefix("hy3"), "hy3");
    }

    #[test]
    fn owned_entries_are_recognized_by_field_or_url() {
        assert!(is_owned_entry(
            &json!({ "url": format!("http://127.0.0.1:{PORT}/v1/chat/completions") })
        ));
        assert!(is_owned_entry(&json!({ OWNER_FIELD: OWNER })));
        assert!(!is_owned_entry(
            &json!({ "url": "https://api.deepseek.com/chat/completions" })
        ));
    }

    #[test]
    fn probe_errors_are_classified() {
        // 11158 是「账号类型不支持」，实测 personal_free_user 调 gpt-5.6-luna 就是它。
        assert_eq!(
            classify_probe_error(Some(11158), "model is not allowed for user type").0,
            "not_allowed"
        );
        assert_eq!(
            classify_probe_error(None, "This model is not available in your country").0,
            "error"
        );
        assert_eq!(
            classify_probe_error(None, "model [x] does not exist").0,
            "not_found"
        );
        assert_eq!(classify_probe_error(Some(0), "").0, "error");
        // 免费额度用尽（6004）归到 quota，方便面板显示恢复倒计时
        assert_eq!(
            classify_probe_error(
                Some(6004),
                r#"{"code":6004,"msg":"usage exceeds frequency limit, your usage will reset at ...","resetAt":1796437718}"#
            )
            .0,
            "quota"
        );
    }

    #[test]
    fn reset_at_ms_reads_seconds_and_rejects_expired() {
        let future = (paths::now_ms() / 1000) + 3600;
        let body = json!({ "resetAt": future }).to_string();
        assert_eq!(reset_at_ms(&body), Some(future * 1000));
        // 13 位毫秒也能认
        let future_ms = paths::now_ms() + 3_600_000;
        let body_ms = json!({ "resetAt": future_ms }).to_string();
        assert_eq!(reset_at_ms(&body_ms), Some(future_ms));
        // 已过期、缺失、垃圾值都当没有
        assert_eq!(reset_at_ms(r#"{"resetAt":1000}"#), None);
        assert_eq!(reset_at_ms(r#"{"msg":"no field"}"#), None);
        assert_eq!(reset_at_ms("not json"), None);
    }

    #[test]
    fn probe_cache_is_isolated_per_account_and_migrates_legacy() {
        // 旧格式（按模型名平铺）归到当前账号，不影响其它账号。
        let legacy = json!({
            "deepseek-v4.1-flash": { "ok": false, "status": "quota", "resetAt": 123 }
        });
        let accounts = probe_accounts_of(&legacy, "a1");
        assert_eq!(
            probe_cache_of(&accounts, "a1")["deepseek-v4.1-flash"]["resetAt"],
            json!(123)
        );
        assert!(probe_cache_of(&accounts, "a2").is_empty());

        // 新格式：A 账号的恢复时间与 B 账号的可用结论互不覆盖。
        let stored = json!({
            "version": 2,
            "accounts": {
                "a1": { "m": { "ok": false, "status": "quota", "resetAt": 456 } },
                "a2": { "m": { "ok": true, "status": "ok" } }
            }
        });
        let accounts = probe_accounts_of(&stored, "a2");
        assert_eq!(probe_cache_of(&accounts, "a1")["m"]["resetAt"], json!(456));
        assert_eq!(probe_cache_of(&accounts, "a2")["m"]["ok"], json!(true));
    }

    #[test]
    fn catalog_never_empty() {
        let catalog = catalog();
        assert!(!catalog.models.is_empty(), "目录必须有兜底清单");
        // 没有上下文长度的图片/视频模型不该被列成对话模型。
        assert!(catalog.models.iter().all(|model| model.input > 0));
    }

    /// 账号级清单是骨架、产品级只补字段。以前两者混起来会让已下架的旧模型
    /// 和不可用的模型一起出现在面板里。
    #[test]
    fn account_catalog_wins_and_product_backfills_credits() {
        let dir = std::env::temp_dir().join(format!("wbai-cat-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();

        // 产品级：全量目录，含一个账号清单里没有的 model-product-only
        fs::write(
            dir.join("acc-product-config-v3.json"),
            json!({ "models": [
                { "id": "m-old", "name": "Default", "credits": "x0.30 credits", "maxInputTokens": 128000 },
                { "id": "m-shared", "credits": "x1.00 credits", "maxInputTokens": 200000 },
                { "id": "model-product-only", "name": "Retired", "maxInputTokens": 96000 }
            ]})
            .to_string(),
        )
        .unwrap();

        // 账号级：生效清单，名称以它为准，credits 留空由产品级补；
        // m-new 与 model-product-only 之外的都是账号真正能用的。
        fs::write(
            dir.join("acc-product-config-v3-1234-e3ec2f34-5bcb-46d5-bb14-902a2b032af5.json"),
            json!({ "models": [
                { "id": "m-old", "name": "Auto", "credits": "", "maxInputTokens": 176000 },
                { "id": "m-shared", "name": "Shared", "maxInputTokens": 200000 },
                { "id": "m-new", "name": "Fresh", "credits": "x0.00", "maxInputTokens": 400000 }
            ]})
            .to_string(),
        )
        .unwrap();

        let catalog = catalog_from(&dir, None);
        let ids: Vec<&str> = catalog.models.iter().map(|m| m.id.as_str()).collect();

        assert_eq!(catalog.models.len(), 3, "集合只由账号清单决定，实际 {ids:?}");
        assert!(!ids.contains(&"model-product-only"), "产品级独有的旧模型不该出现");

        // 免费优先排序
        assert_eq!(catalog.models[0].id, "m-new");
        assert!(catalog.models[0].free);

        let old = catalog.models.iter().find(|m| m.id == "m-old").unwrap();
        assert_eq!(old.name, "Auto", "名称以账号清单为准");
        assert_eq!(old.credits, "0.30×", "账号清单 credits 为空时用产品级补");
        assert_eq!(old.input, 176000, "上下文长度以账号清单为准");

        let shared = catalog.models.iter().find(|m| m.id == "m-shared").unwrap();
        assert_eq!(shared.credits, "1.00×", "账号清单没写倍率时同样要补");

        assert!(catalog.source.contains("账号清单"), "来源文案要说明是账号清单");
        assert!(catalog.source.contains("3 个模型"));

        let _ = fs::remove_dir_all(&dir);
    }

    /// 只有产品级配置时退回全量目录，并在文案里说清「未找到账号清单」。
    #[test]
    fn falls_back_to_product_catalog_without_account_file() {
        let dir = std::env::temp_dir().join(format!("wbai-cat-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("acc-product-config-v3.json"),
            json!({ "models": [
                { "id": "only", "name": "Only", "credits": "x0.10 credits", "maxInputTokens": 64000 }
            ]})
            .to_string(),
        )
        .unwrap();

        let catalog = catalog_from(&dir, None);
        assert_eq!(catalog.models.len(), 1);
        assert_eq!(catalog.models[0].id, "only");
        assert!(catalog.source.contains("产品目录"));
        assert!(catalog.source.contains("未找到账号清单"));

        let _ = fs::remove_dir_all(&dir);
    }

    /// 导入规则的回归：只动自己的条目、用户手写的一条不少、重复导入不累加。
    /// 全程在临时目录里跑，不碰真实的 `~/.workbuddy/models.json`。
    #[test]
    fn import_keeps_user_entries_and_is_idempotent() {
        let dir = std::env::temp_dir().join(format!("wbai-test-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("models.json");
        let user_entry = json!({
            "id": "hy3",
            "name": "我自己配的 hy3",
            "url": "https://example.com/v1/chat/completions",
            "apiKey": "sk-test",
        });
        fs::write(&path, serde_json::to_string_pretty(&json!([user_entry.clone()])).unwrap()).unwrap();

        let first = import_into(&path);
        assert_eq!(first["ok"], true, "第一次导入应成功：{first}");
        let items: Vec<Value> = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert!(
            items.iter().any(|item| item["id"] == "hy3" && item["url"] == "https://example.com/v1/chat/completions"),
            "用户自己的条目被改动了"
        );
        let ours: Vec<&Value> = items
            .iter()
            .filter(|item| item.get(OWNER_FIELD).and_then(Value::as_str) == Some(OWNER))
            .collect();
        assert!(!ours.is_empty(), "没有写入任何自有条目");
        assert!(ours
            .iter()
            .all(|item| item["id"].as_str().unwrap_or("").starts_with(CLIENT_PREFIX)));
        assert!(
            !ours.iter().any(|item| item["id"] == "hy3"),
            "和用户条目撞 id 时应当跳过而不是覆盖"
        );

        let before = items.len();
        let second = import_into(&path);
        assert_eq!(second["ok"], true, "第二次导入应成功：{second}");
        let again: Vec<Value> = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(again.len(), before, "重复导入不该累加条目");
        assert!(again.iter().any(|item| item["id"] == "hy3" && item["url"] == "https://example.com/v1/chat/completions"));

        let _ = fs::remove_dir_all(&dir);
    }

    /// 真跑一次「写入真实 models.json」的端到端验证：会留下备份，条目带自己的标记，
    /// 下次从面板导入会整体替换掉，不会累积。手动执行：
    /// `cargo test --lib import_selected_real -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "会写真实 models.json，手动执行"]
    async fn import_selected_real() {
        let result = import_selected();
        println!("{result}");
        assert_eq!(result["ok"], true, "导入失败：{result}");
        let items: Vec<Value> =
            serde_json::from_str(&fs::read_to_string(models_file()).unwrap()).unwrap();
        let ours = items
            .iter()
            .filter(|item| item.get(OWNER_FIELD).and_then(Value::as_str) == Some(OWNER))
            .count();
        assert_eq!(ours, result["count"].as_u64().unwrap_or(0) as usize);
    }

    /// 联网冒烟：验证「在应用里能发起国际版登录」这条链路本身是通的。
    /// 只申请 state 与 authUrl，不代替用户完成登录，跑完不留任何副作用。
    /// 手动执行：`cargo test wbai_login -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "联网测试，手动执行"]
    async fn login_start_returns_official_url() {
        let started = start_login().await.expect("申请登录状态失败");
        let url = started["authUrl"].as_str().unwrap_or_default();
        assert!(url.starts_with("https://www.workbuddy.ai/"), "登录地址不在官方域名内：{url}");
        let login_id = started["loginId"].as_str().expect("没有 loginId");
        assert!(cancel_login(login_id));
    }

    // ── 多账号 ──────────────────────────────────────────────────────────────

    /// 造一个只有 payload 有意义的 JWT —— 只用来解 sub/email，不验签。
    fn fake_jwt(payload: Value) -> String {
        use base64::Engine;
        let body = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&payload).expect("序列化 payload"));
        format!("eyJhbGciOiJub25lIn0.{body}.sig")
    }

    fn account_entry(id: &str, account: &str, access: &str) -> Value {
        json!({
            "id": id,
            "account": account,
            "accessToken": access,
            "refreshToken": Value::Null,
            "savedAt": 1,
        })
    }

    #[test]
    fn re_login_same_account_replaces_instead_of_appending() {
        let first = fake_jwt(json!({"email": "a@b.c", "exp": 2_000_000_000i64}));
        let second = fake_jwt(json!({"email": "a@b.c", "exp": 2_000_100_000i64}));
        let mut store = Store { current: None, accounts: Vec::new(), auto_route: false };

        upsert_token(&mut store, &first, None, Some("a@b.c"));
        upsert_token(&mut store, &second, Some("r2"), Some("a@b.c"));

        assert_eq!(store.accounts.len(), 1, "同一账号再登一次不该多出一行");
        assert_eq!(
            store.accounts[0]["accessToken"].as_str(),
            Some(second.as_str()),
            "应当用新令牌覆盖旧令牌"
        );
        assert_eq!(store.current.as_deref(), Some("a@b.c"));
    }

    #[test]
    fn second_account_is_appended_and_becomes_current() {
        let a = fake_jwt(json!({"sub": "u1"}));
        let b = fake_jwt(json!({"sub": "u2"}));
        let mut store = Store { current: None, accounts: Vec::new(), auto_route: false };

        upsert_token(&mut store, &a, None, Some("a"));
        upsert_token(&mut store, &b, None, Some("b"));

        assert_eq!(store.accounts.len(), 2);
        assert_eq!(store.current.as_deref(), Some("u2"), "新登录的账号立即生效");

        let view = account_view(&store);
        let list = view["accounts"].as_array().expect("accounts");
        assert_eq!(
            list.iter().filter(|item| item["current"] == json!(true)).count(),
            1,
            "同时只能有一个当前账号"
        );
        assert_eq!(view["account"], "b");
    }

    #[test]
    fn missing_current_falls_back_to_the_first_account() {
        // current 指向一条已不存在的记录（手改文件、旧版本残留）
        let store = Store {
            current: Some("gone".into()),
            accounts: vec![
                account_entry("u1", "a", "tok-a"),
                account_entry("u2", "b", "tok-b"),
            ],
            auto_route: false,
        };
        assert_eq!(token_of(&store).map(|t| t.access).as_deref(), Some("tok-a"));
        assert_eq!(account_view(&store)["account"], "a");
    }

    #[test]
    fn checkin_status_and_repeat_are_parsed() {
        let done = json!({ "code": 0, "data": { "today_checked_in": true } });
        let pending = json!({ "code": 0, "data": { "today_checked_in": false } });
        assert!(checkin_done(&done));
        assert!(!checkin_done(&pending));
        assert!(checkin_done(&json!({ "data": { "todayCheckedIn": true } })));

        assert!(checkin_already("今天已签到，请明天再来"));
        assert!(checkin_already("Already checked in today"));
        assert!(!checkin_already("today checked in ok"));

        let repeat = json!({ "code": 10001, "msg": "今天已签到，请明天再来" });
        assert!(!checkin_auth_failure(400, &repeat));
        assert!(checkin_auth_failure(401, &json!({})));
        assert!(checkin_auth_failure(200, &json!({ "code": 401, "msg": "unauthorized" })));
        assert!(!checkin_auth_failure(0, &json!({ "message": "网络错误：timeout" })));
    }

    #[test]
    fn claim_message_formats_credit_and_streak() {
        assert_eq!(
            claim_message(&json!({ "credit": 25, "streak_days": 3 })),
            "签到成功 +25（连续 3 天）"
        );
        assert_eq!(claim_message(&json!({ "credit": 0 })), "签到成功");
        assert_eq!(claim_message(&json!({})), "签到成功");
    }

    #[test]
    fn dropping_current_account_switches_to_the_next_one() {
        let mut store = Store {
            current: Some("u1".into()),
            accounts: vec![
                account_entry("u1", "a", "tok-a"),
                account_entry("u2", "b", "tok-b"),
            ],
            auto_route: false,
        };
        assert!(drop_account(&mut store, "u1"));
        assert_eq!(store.accounts.len(), 1);
        assert_eq!(store.current.as_deref(), Some("u2"), "删掉当前账号后要落到剩下那条");
        assert!(!drop_account(&mut store, "not-there"), "删不存在的 id 返回 false");
    }

    #[test]
    fn today_checkin_state_is_detected_and_surfaced() {
        let today = paths::today_local();
        let done = json!({
            "id": "u1",
            "lastCheckinDate": today,
            "lastCheckinResult": "ok",
        });
        assert!(entry_done_today(&done), "今天签成功过就不该再签");

        let already = json!({
            "id": "u1",
            "lastCheckinDate": today,
            "lastCheckinResult": "already",
        });
        assert!(entry_done_today(&already), "服务端说已签到也算今日已签");

        let failed = json!({
            "id": "u1",
            "lastCheckinDate": today,
            "lastCheckinResult": "error",
        });
        assert!(!entry_done_today(&failed), "今天失败过的仍允许重试");

        let yesterday = json!({
            "id": "u1",
            "lastCheckinDate": "2000-01-01",
            "lastCheckinResult": "ok",
        });
        assert!(!entry_done_today(&yesterday), "昨天的记录不算今天已签");
        assert!(!entry_done_today(&json!({})), "没有记录就是待签到");

        let store = Store {
            current: Some("u1".into()),
            accounts: vec![
                {
                    let mut entry = account_entry("u1", "a", "tok-a");
                    entry["lastCheckinDate"] = json!(today);
                    entry["lastCheckinResult"] = json!("ok");
                    entry
                },
                account_entry("u2", "b", "tok-b"),
            ],
            auto_route: false,
        };
        let view = account_view(&store);
        let accounts = view["accounts"].as_array().unwrap();
        assert_eq!(accounts[0]["checkedToday"], true);
        assert_eq!(accounts[0]["checkinFailedToday"], false);
        assert_eq!(accounts[1]["checkedToday"], false);
        assert_eq!(accounts[1]["checkinFailedToday"], false);
    }

    #[test]
    fn route_candidates_start_with_current_and_wrap_around() {
        let store = Store {
            current: Some("u2".into()),
            accounts: vec![
                account_entry("u1", "a", "tok-a"),
                account_entry("u2", "b", "tok-b"),
                account_entry("u3", "c", "tok-c"),
            ],
            auto_route: true,
        };
        let ids: Vec<String> = route_candidates(&store).into_iter().map(|c| c.id).collect();
        assert_eq!(ids, vec!["u2", "u3", "u1"], "当前账号优先，其余按列表顺序顺延");

        // token 为空的记录不能占掉一次重试
        let broken = Store {
            current: Some("u1".into()),
            accounts: vec![
                account_entry("u1", "a", ""),
                account_entry("u2", "b", "tok-b"),
            ],
            auto_route: true,
        };
        let ids: Vec<String> = route_candidates(&broken).into_iter().map(|c| c.id).collect();
        assert_eq!(ids, vec!["u2"]);
    }

    #[test]
    fn switchable_failures_cover_quota_and_skip_bad_requests() {
        // 免费额度用尽（6004 + resetAt）→ 换号
        assert!(switchable_failure(
            400,
            r#"{"code":6004,"msg":"usage exceeds frequency limit","resetAt":1796437718}"#
        ));
        // 限流 / 账号类型不支持 → 换号
        assert!(switchable_failure(429, "rate limit"));
        assert!(switchable_failure(400, r#"{"code":11158,"msg":"not allowed for user type"}"#));
        // 令牌彻底失效 → 换号
        assert!(switchable_failure(401, "unauthorized"));
        assert!(switchable_failure(403, "forbidden"));
        // 请求本身写错 → 不换号
        assert!(!switchable_failure(400, r#"{"code":11128,"msg":"bad request"}"#));
        assert!(!switchable_failure(404, r#"{"msg":"model does not exist"}"#));
        assert!(!switchable_failure(500, r#"{"msg":"internal error"}"#));
    }
}
