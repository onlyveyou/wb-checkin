//! MegaSeek（megaseek.dev）：每日 100M Token 免费额度的 OpenAI 兼容渠道。
//!
//! 和蚂蚁数科 MaaS 一样走「应用内网页登录 + 本机保存 profile」，但控制台接口
//! 与登录约束不同：
//!
//! - 登录页 `https://megaseek.dev/login?next=%2Fdashboard` 是邮箱 + 密码 + Cloudflare
//!   Turnstile 人机验证，登录成功后服务端下发 HttpOnly 会话 cookie `ms_session`（Path=/api）；
//! - 登录后控制台同源接口（`/api/customer/*`，带 `ms_session` cookie）：
//!     GET    /api/customer/me             → { account, limits, quota }
//!     GET    /api/customer/usage?days=15  → { data: [{ day, requests, prompt_tokens, completion_tokens, quota_tokens }] }
//!     GET    /api/customer/keys           → { data: [{ id, prefix, name, status, created_at }] }
//!     POST   /api/customer/keys  {}       → 明文 Key（msk-…）只在这一次返回
//! - 每个账号只能有一个 API Key（已有 Key 再 POST 返回 409）；明文拿不回，只能粘贴或删旧建新。
//! - 模型固定：免费档只有 `deepseek-v4.1-flash`（200K 上下文，10 RPM / 3 并发，UTC 00:00 重置）。
//! - 模型调用走 `https://api.megaseek.dev/v1/chat/completions`，用保存的 `msk-` Key，
//!   不经过本机反代；注入 WorkBuddy `models.json` 用裸模型名（`inject_channel_plain`）。
//!
//! 凭据只落在 `~/.wb-checkin/megaseek-accounts.json`（0600）：会话 cookie 只挑 `ms_session` 与 `ms_auth`，
//! API Key 只存本机、页面只显示掩码。不保存邮箱密码。

use reqwest::Method;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::Duration;
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindowBuilder};

/// 控制台域名（页面与 /api/customer 接口同源）。
const WEB_BASE: &str = "https://megaseek.dev";
const DASHBOARD_URL: &str = "https://megaseek.dev/dashboard";
const LOGIN_URL: &str = "https://megaseek.dev/login?next=%2Fdashboard";
/// 推理端点（OpenAI 兼容）。
pub const CHAT_URL: &str = "https://api.megaseek.dev/v1/chat/completions";
const API_BASE: &str = "https://api.megaseek.dev";
/// 写进 WorkBuddy `models.json` 的归属标记。
const OWNER: &str = "megaseek";
const VENDOR: &str = "MegaSeek";
/// 应用内登录窗口的 label（不带进 capabilities.windows，避免远程页面拥有 IPC 权限）。
pub const LOGIN_WINDOW: &str = "megaseek-login";
const USER_AGENT: &str =
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/152.0.0.0 Safari/537.36";

/// 免费档唯一模型（官网口径：deepseek-v4.1-flash，200K 上下文）。
pub const MODEL_ID: &str = "deepseek-v4.1-flash";
/// WorkBuddy 模型选择器会显示成 `name:id`，多个渠道都有 DeepSeek V4.1 Flash，
/// 名字带上渠道前缀才能和 MaaS / DevEco / OpenCode 等区分开。
const MODEL_NAME: &str = "MegaSeek · DeepSeek V4.1 Flash";
/// 实测确认的能力（与 `specs_for`、`entry_matches_spec` 共用，避免两处漂移）。
const SUPPORTS_IMAGES: bool = true;
const SUPPORTS_REASONING: bool = false;
/// 控制台没给上下文上限时的兜底（官网 /api/customer/catalog: free_context_tokens=200000）。
const FALLBACK_CONTEXT_TOKENS: u64 = 200_000;
/// 真正的会话凭据（HttpOnly，Path=/api，值 `mss-…`）：接口鉴权只认它。
const SESSION_COOKIE: &str = "ms_session";
/// 登录标记 cookie（`ms_auth=1`，Path=/）：单独发给 `/api/customer/*` 会 401。
const SESSION_MARKER: &str = "ms_auth";
/// 当前账号没有 Key 时，服务端免费档的默认每日额度。
const FALLBACK_DAILY_TOKENS: u64 = 100_000_000;

// ---------------------------------------------------------------------------
// 存储
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
struct Account {
    /// 账号标识：控制台返回的邮箱小写。
    id: String,
    email: String,
    /// 发给 megaseek.dev 的 `Cookie` 请求头（只含 `ms_session` 与 `ms_auth`，只存本机 0600 文件）。
    cookies: String,
    /// 本机保存的 `msk-` API Key（只存本机 0600 文件，不回显全文）。
    api_key: String,
    saved_at: i64,
    snapshot: Option<Value>,
    /// ok / unauthorized / error / unknown
    status: String,
    error: String,
    checked_at: i64,
}

#[derive(Default)]
struct Store {
    accounts: Vec<Account>,
    active: String,
}

fn file() -> PathBuf {
    crate::paths::data_dir().join("megaseek-accounts.json")
}

fn load_store() -> Store {
    let Some(value) = crate::paths::read_json_object(&file()) else {
        return Store::default();
    };
    let mut store = Store::default();
    let text_of = |item: &Value, key: &str| {
        item.get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    for item in value
        .get("accounts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
    {
        let id = text_of(&item, "id");
        let cookies = text_of(&item, "cookies");
        let api_key = text_of(&item, "apiKey");
        if id.is_empty() || (cookies.is_empty() && api_key.is_empty()) {
            continue;
        }
        store.accounts.push(Account {
            id,
            email: text_of(&item, "email"),
            cookies,
            api_key,
            saved_at: item.get("savedAt").and_then(Value::as_i64).unwrap_or(0),
            snapshot: item.get("snapshot").cloned().filter(|v| v.is_object()),
            status: text_of(&item, "status"),
            error: text_of(&item, "error"),
            checked_at: item.get("checkedAt").and_then(Value::as_i64).unwrap_or(0),
        });
    }
    store.active = value
        .get("activeId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if !store.accounts.iter().any(|a| a.id == store.active) {
        store.active = store
            .accounts
            .first()
            .map(|a| a.id.clone())
            .unwrap_or_default();
    }
    store
}

fn save_store(store: &Store) -> Result<(), String> {
    let body = json!({
        "version": 1,
        "activeId": store.active,
        "accounts": store.accounts.iter().map(|a| json!({
            "id": a.id,
            "email": a.email,
            "cookies": a.cookies,
            "apiKey": a.api_key,
            "savedAt": a.saved_at,
            "snapshot": a.snapshot,
            "status": a.status,
            "error": a.error,
            "checkedAt": a.checked_at,
        })).collect::<Vec<_>>(),
    });
    let text = serde_json::to_string_pretty(&body).map_err(|error| format!("序列化失败：{error}"))?;
    crate::paths::write_private(&file(), &text).map_err(|error| format!("写账号文件失败：{error}"))
}

fn active_account(store: &Store) -> Option<&Account> {
    store
        .accounts
        .iter()
        .find(|account| account.id == store.active)
        .or_else(|| store.accounts.first())
}

/// 只给前端看的掩码：保留头 6 位和尾 4 位，完整 Key 不出主进程。
fn mask_key(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    if chars.is_empty() {
        return String::new();
    }
    if chars.len() <= 10 {
        return "•".repeat(chars.len());
    }
    let head: String = chars[..6].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}…{tail}")
}

/// 规范化用户粘贴的 API Key：去首尾空白 / 引号 / `Bearer ` 前缀；空串表示清除。
/// MegaSeek 的 Key 以 `msk-` 开头，前缀不对直接报错，免得把别的平台的 Key 存进来。
fn normalize_key(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let unquoted = trimmed
        .trim_matches(|c| matches!(c, '"' | '\'' | '“' | '”' | '「' | '」'))
        .trim();
    let body = match unquoted.get(..7) {
        Some(head) if head.eq_ignore_ascii_case("bearer ") => unquoted[7..].trim(),
        _ => unquoted,
    };
    if body.is_empty() {
        return Ok(String::new());
    }
    if body.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("API Key 里不能有空格或换行，请回到控制台重新复制整段 Key。".to_string());
    }
    if body.chars().count() > 400 {
        return Err("内容太长了，请确认只粘贴了 API Key 本身。".to_string());
    }
    if !body.starts_with("msk-") || body.len() <= 4 {
        return Err("MegaSeek 的 API Key 以 msk- 开头，请确认复制的是控制台里的 API Key。".to_string());
    }
    Ok(body.to_string())
}

/// 给前端的账号视图：**绝不包含 cookies 与完整 API Key**。
fn account_view(account: &Account, active_id: &str) -> Value {
    json!({
        "id": account.id,
        "email": account.email,
        "active": account.id == active_id,
        "savedAt": account.saved_at,
        "status": if account.status.is_empty() { "unknown" } else { account.status.as_str() },
        "error": account.error,
        "checkedAt": account.checked_at,
        "hasApiKey": !account.api_key.is_empty(),
        "apiKeyMask": mask_key(&account.api_key),
        "snapshot": account.snapshot.clone().unwrap_or(Value::Null),
    })
}

/// 写进 `models.json` 的上下文上限：优先用控制台 limits.context_tokens，没拿到按 200K。
fn context_tokens_of(store: &Store) -> u64 {
    active_account(store)
        .and_then(|account| account.snapshot.as_ref())
        .and_then(|snapshot| snapshot.get("limits"))
        .and_then(|limits| limits.get("contextTokens"))
        .and_then(Value::as_u64)
        .filter(|value| *value > 0)
        .unwrap_or(FALLBACK_CONTEXT_TOKENS)
}

fn state_of(store: &Store) -> Value {
    let configured: Vec<String> = crate::models::channel_models(OWNER);
    let is_configured = configured
        .iter()
        .any(|id| id.eq_ignore_ascii_case(MODEL_ID));
    let context = context_tokens_of(store);
    json!({
        "accounts": store
            .accounts
            .iter()
            .map(|account| account_view(account, &store.active))
            .collect::<Vec<_>>(),
        "activeId": store.active,
        "models": [{
            "id": MODEL_ID,
            "name": MODEL_NAME,
            "vendor": "DeepSeek",
            "maxInputTokens": context,
            "dailyTokens": FALLBACK_DAILY_TOKENS,
            "rpm": 10,
            "concurrency": 3,
            "configured": is_configured,
        }],
        "configuredModels": configured,
    })
}

pub fn state() -> Value {
    let store = load_store();
    migrate_entries(&store);
    state_of(&store)
}

/// 之前写入的条目如果还是旧规格（带 `megaseek/` 前缀、缺上下文上限、Key 已换），
/// 按当前规格重写一次。只动带 `wbCheckinOwner=megaseek` 的条目。
fn migrate_entries(store: &Store) {
    let configured = crate::models::channel_models(OWNER);
    if configured.is_empty() {
        return;
    }
    if active_account(store)
        .map(|account| account.api_key.is_empty())
        .unwrap_or(true)
    {
        return;
    }
    let entries = crate::models::channel_entries(OWNER);
    if entries.is_empty() {
        return;
    }
    let prefix = format!("{OWNER}/");
    let legacy = entries.iter().any(|item| {
        item.get("id")
            .and_then(Value::as_str)
            .map(|id| id.starts_with(&prefix))
            .unwrap_or(false)
    });
    let stale = entries
        .iter()
        .any(|item| !entry_matches_spec(store, item));
    if legacy || stale {
        let _ = inject_ids(store, &[MODEL_ID.to_string()]);
    }
}

fn entry_matches_spec(store: &Store, entry: &Value) -> bool {
    let text_is = |key: &str, want: &str| entry.get(key).and_then(Value::as_str) == Some(want);
    if !text_is("url", CHAT_URL) || !text_is("vendor", VENDOR) || !text_is("name", MODEL_NAME) {
        return false;
    }
    if entry.get("maxInputTokens").and_then(Value::as_u64) != Some(context_tokens_of(store)) {
        return false;
    }
    // 注意这里要和 specs_for 的实际取值比对：旧实现在 supports_images=false 时写成了
    // 「true 即不匹配」，改成 true 后会每轮都判过期、反复重写 models.json。
    if entry.get("supportsImages").and_then(Value::as_bool).unwrap_or(false) != SUPPORTS_IMAGES {
        return false;
    }
    if entry.get("supportsReasoning").and_then(Value::as_bool).unwrap_or(false) != SUPPORTS_REASONING {
        return false;
    }
    if entry.get("supportsToolCall").and_then(Value::as_bool) != Some(true) {
        return false;
    }
    let key = active_account(store)
        .map(|account| account.api_key.as_str())
        .unwrap_or("");
    entry.get("apiKey").and_then(Value::as_str) == Some(key)
}

// ---------------------------------------------------------------------------
// 解析（纯函数，便于单测）
// ---------------------------------------------------------------------------

fn first_str(value: &Value, keys: &[&str]) -> String {
    for key in keys {
        match value.get(*key) {
            Some(Value::String(text)) => {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    return trimmed.to_string();
                }
            }
            Some(Value::Number(number)) => return number.to_string(),
            _ => {}
        }
    }
    String::new()
}

fn number_of(value: &Value, keys: &[&str]) -> Option<f64> {
    for key in keys {
        match value.get(*key) {
            Some(Value::Number(number)) => {
                if let Some(parsed) = number.as_f64() {
                    return Some(parsed);
                }
            }
            Some(Value::String(text)) => {
                if let Ok(parsed) = text.trim().parse::<f64>() {
                    return Some(parsed);
                }
            }
            _ => {}
        }
    }
    None
}

fn count_of(value: &Value, keys: &[&str]) -> Option<u64> {
    for key in keys {
        match value.get(*key) {
            Some(Value::Number(number)) => {
                if let Some(parsed) = number.as_u64() {
                    return Some(parsed);
                }
                if let Some(parsed) = number.as_f64() {
                    if parsed.is_finite() && parsed >= 0.0 {
                        return Some(parsed.round() as u64);
                    }
                }
            }
            Some(Value::String(text)) => {
                if let Ok(parsed) = text.trim().parse::<u64>() {
                    return Some(parsed);
                }
            }
            _ => {}
        }
    }
    None
}

/// 解析 `GET /api/customer/me`（顶层 `{account, limits, quota}`）。
/// 返回 `(email, 归一化后的 profile)`；profile 里带 `email / planId / credits /
/// planExpiresAt / limits{dailyTokens,rpm,concurrency,contextTokens} / quota{used,resetAt}`。
fn profile_of(me: &Value) -> (String, Value) {
    let null = Value::Null;
    let account = me.get("account").unwrap_or(&null);
    let limits = me.get("limits").unwrap_or(&null);
    let plan = limits.get("plan").unwrap_or(&null);
    let quota = me.get("quota").unwrap_or(&null);

    let email = first_str(account, &["email"]);
    let daily_tokens = count_of(limits, &["daily_tokens", "dailyTokens"])
        .or_else(|| count_of(plan, &["daily_tokens", "dailyTokens"]))
        .unwrap_or(FALLBACK_DAILY_TOKENS);
    let rpm = count_of(limits, &["rpm"])
        .or_else(|| count_of(plan, &["rpm"]))
        .unwrap_or(10);
    let concurrency = count_of(limits, &["concurrency"])
        .or_else(|| count_of(plan, &["concurrency"]))
        .unwrap_or(3);
    let context_tokens = count_of(limits, &["context_tokens", "contextTokens"])
        .or_else(|| count_of(plan, &["context_tokens", "contextTokens"]))
        .unwrap_or(0);
    let mut plan_id = first_str(limits, &["plan_id", "planId"]);
    if plan_id.is_empty() {
        plan_id = first_str(account, &["plan_id", "planId"]);
    }
    let credits = number_of(account, &["credits"]).unwrap_or(0.0);
    let plan_expires_at = number_of(account, &["plan_expires_at", "planExpiresAt"]);
    let used = count_of(quota, &["used"]).unwrap_or(0);
    let reset_at = count_of(quota, &["reset_at", "resetAt"]).unwrap_or(0);

    let profile = json!({
        "email": email,
        "planId": plan_id,
        "credits": credits,
        "planExpiresAt": plan_expires_at,
        "limits": {
            "dailyTokens": daily_tokens,
            "rpm": rpm,
            "concurrency": concurrency,
            "contextTokens": context_tokens,
        },
        "quota": {
            "used": used,
            "resetAt": reset_at,
        },
    });
    (email, profile)
}

/// 密钥列表：`GET /api/customer/keys` 返回 `{data:[…]}`；也兼容裸数组。
/// 只保留 id / 前缀 / 名称 / 状态 / 创建时间，**永远不包含明文 Key**。
fn keys_list(value: &Value) -> Vec<Value> {
    let list = value
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| value.as_array())
        .cloned()
        .unwrap_or_default();
    list.iter()
        .filter(|item| item.is_object())
        .filter_map(|item| {
            let id = first_str(item, &["id"]);
            let prefix = first_str(item, &["prefix"]);
            if id.is_empty() && prefix.is_empty() {
                return None;
            }
            Some(json!({
                "id": id,
                "prefix": prefix,
                "name": first_str(item, &["name"]),
                "status": first_str(item, &["status"]),
                "createdAt": count_of(item, &["created_at", "createdAt"]).unwrap_or(0),
            }))
        })
        .collect()
}

/// 用量：`GET /api/customer/usage?days=15` 返回 `{data:[{day, requests, prompt_tokens,
/// completion_tokens, quota_tokens, credit_requests}]}`；按日期升序归一化。
fn usage_days(value: &Value) -> Vec<Value> {
    let list = value
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| value.as_array())
        .cloned()
        .unwrap_or_default();
    let mut out: Vec<Value> = list
        .iter()
        .filter(|item| item.is_object())
        .map(|item| {
            json!({
                "day": first_str(item, &["day"]),
                "requests": count_of(item, &["requests"]).unwrap_or(0),
                "promptTokens": count_of(item, &["prompt_tokens", "promptTokens"]).unwrap_or(0),
                "completionTokens": count_of(item, &["completion_tokens", "completionTokens"]).unwrap_or(0),
                "quotaTokens": count_of(item, &["quota_tokens", "quotaTokens"]).unwrap_or(0),
            })
        })
        .collect();
    out.sort_by(|a, b| {
        a.get("day")
            .and_then(Value::as_str)
            .unwrap_or("")
            .cmp(b.get("day").and_then(Value::as_str).unwrap_or(""))
    });
    out
}

fn snapshot_of(
    me: &Value,
    usage: Option<&Value>,
    keys: Option<&Value>,
    warnings: &[String],
) -> (String, Value) {
    let (email, mut snapshot) = profile_of(me);
    if let Some(object) = snapshot.as_object_mut() {
        object.insert(
            "usage".into(),
            json!(usage.map(usage_days).unwrap_or_default()),
        );
        object.insert("keys".into(), json!(keys.map(keys_list).unwrap_or_default()));
        object.insert("warnings".into(), json!(warnings));
    }
    (email, snapshot)
}

fn error_parts(value: &Value) -> (String, String) {
    match value.get("error") {
        Some(Value::Object(object)) => (
            object
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string(),
            object
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string(),
        ),
        Some(Value::String(text)) => (text.trim().to_string(), String::new()),
        _ => (String::new(), String::new()),
    }
}

/// 把 HTTP 状态与响应体判成错误：401 / authentication_error 视为登录态或 Key 失效；
/// 其它非 2xx 或带 error 的响应当接口失败。
fn error_of(status: u16, value: &Value) -> Option<ApiError> {
    let (message, kind) = error_parts(value);
    if status == 401 || kind == "authentication_error" {
        return Some(ApiError::Unauthorized);
    }
    let has_error = !message.is_empty() || !kind.is_empty();
    if !(200..300).contains(&status) || has_error {
        let reason = if message.is_empty() {
            if status >= 400 || has_error {
                format!("HTTP {status}")
            } else {
                "请求失败".to_string()
            }
        } else {
            message
        };
        return Some(ApiError::Failed(reason));
    }
    None
}

// ---------------------------------------------------------------------------
// 配置到 WorkBuddy（models.json）
// ---------------------------------------------------------------------------

fn result_of(store: &Store, ok: bool, message: impl Into<String>) -> Value {
    json!({ "ok": ok, "message": message.into(), "state": state_of(store) })
}

fn specs_for(store: &Store, ids: &[String]) -> Vec<crate::models::ChannelSpec> {
    let context = context_tokens_of(store);
    ids.iter()
        .filter(|id| id.eq_ignore_ascii_case(MODEL_ID))
        .map(|_| crate::models::ChannelSpec {
            id: MODEL_ID.to_string(),
            name: MODEL_NAME.to_string(),
            max_input_tokens: Some(context),
            // 官网只公布 200K 上下文与每日额度；输出上限未声明，留空交给默认值。
            // 思考档位未声明（模型内部有 reasoning_tokens，但不返回 reasoning_content、无档位参数），
            // 保持 supports_reasoning=false（migrate_entries 会在规格变化时自动重写旧条目）。
            max_output_tokens: None,
            // 实测 2026-12-23：传 image_url 纯蓝 8x8 PNG 正确答「蓝色」，prompt_tokens 上涨，确认视觉可用。
            supports_images: SUPPORTS_IMAGES,
            supports_reasoning: SUPPORTS_REASONING,
            reasoning: None,
        })
        .collect()
}

/// 把当前配置的 MegaSeek 模型按当前账号的 Key 重写进 models.json。
/// 空集合 = 摘掉全部 megaseek 条目。
fn inject_ids(store: &Store, ids: &[String]) -> Result<usize, String> {
    if ids.is_empty() {
        return Ok(crate::models::remove_channel(OWNER));
    }
    let key = active_account(store)
        .map(|account| account.api_key.clone())
        .unwrap_or_default();
    if key.is_empty() {
        return Err("当前账号还没有保存 API Key。".to_string());
    }
    let specs = specs_for(store, ids);
    if specs.is_empty() {
        return Ok(0);
    }
    crate::models::inject_channel_plain(OWNER, VENDOR, CHAT_URL, &key, &specs)
}

/// 保存（或清除）某个账号的 API Key。
/// 改的是当前账号时，WorkBuddy 里已配置的 MegaSeek 条目会跟着用新 Key 重写；
/// 清空 Key 则顺手把条目摘掉（不再保留旧 Key 的副本）。
pub fn set_api_key(account_id: &str, raw: &str) -> Value {
    let key = match normalize_key(raw) {
        Ok(key) => key,
        Err(message) => return result_of(&load_store(), false, message),
    };
    let mut store = load_store();
    let Some(slot) = store.accounts.iter_mut().find(|account| account.id == account_id) else {
        return result_of(&store, false, "账号不存在，请刷新后重试。");
    };
    slot.api_key = key.clone();
    if let Err(error) = save_store(&store) {
        return result_of(&store, false, error);
    }
    let configured = crate::models::channel_models(OWNER);
    if account_id != store.active {
        let message = if configured.is_empty() || key.is_empty() {
            "API Key 已保存（只存在本机 0600 文件里）。"
        } else {
            "API Key 已保存（只存在本机 0600 文件里）；切到这个账号后，已配置的模型会用它的 Key 更新。"
        };
        return result_of(&store, true, message);
    }
    if key.is_empty() {
        if configured.is_empty() {
            return result_of(&store, true, "已清除 API Key。");
        }
        let removed = crate::models::remove_channel(OWNER);
        return result_of(
            &store,
            true,
            format!("已清除 API Key，并从 WorkBuddy 移除 {removed} 个 MegaSeek 模型条目。"),
        );
    }
    if configured.is_empty() {
        return result_of(&store, true, "API Key 已保存（只存在本机 0600 文件里）。");
    }
    match inject_ids(&store, &[MODEL_ID.to_string()]) {
        Ok(count) => result_of(
            &store,
            true,
            format!("API Key 已保存，并用新 Key 更新了 WorkBuddy 里的 {count} 个 MegaSeek 模型条目。"),
        ),
        Err(error) => result_of(
            &store,
            false,
            format!("API Key 已保存，但更新 WorkBuddy 模型条目失败：{error}"),
        ),
    }
}

/// 点模型的「配置 / 移除」：把唯一免费模型 deepseek-v4.1-flash 写进 / 移出 WorkBuddy。
pub fn config_model(model_id: &str, enabled: bool) -> Value {
    let store = load_store();
    let id = model_id.trim();
    if !id.eq_ignore_ascii_case(MODEL_ID) {
        return result_of(&store, false, format!("MegaSeek 免费档只有 {MODEL_ID} 这一个模型。"));
    }
    let key = active_account(&store)
        .map(|account| account.api_key.clone())
        .unwrap_or_default();

    if !enabled {
        let removed = crate::models::remove_channel(OWNER);
        let message = if removed > 0 {
            format!("已把「{MODEL_NAME}」从 WorkBuddy 移除。")
        } else {
            "这个模型本来就没有配置到 WorkBuddy。".to_string()
        };
        return result_of(&store, true, message);
    }

    if key.is_empty() {
        return result_of(
            &store,
            false,
            "当前账号还没有保存 API Key：先在「API Key」区生成或粘贴保存，再点配置。",
        );
    }
    match inject_ids(&store, &[MODEL_ID.to_string()]) {
        Ok(_)
            if !crate::models::channel_models(OWNER)
                .iter()
                .any(|item| item.eq_ignore_ascii_case(MODEL_ID)) =>
        {
            result_of(
                &store,
                false,
                format!("WorkBuddy 里已有同名自定义模型「{MODEL_ID}」，为避免冲突没有写入；请先在 WorkBuddy 里删除或改名那个模型。"),
            )
        }
        Ok(_) => result_of(
            &store,
            true,
            format!("已把「{MODEL_NAME}」配置到 WorkBuddy（模型 id：{MODEL_ID}）。重启 WorkBuddy 后在模型列表里可见。"),
        ),
        Err(error) => result_of(&store, false, error),
    }
}

// ---------------------------------------------------------------------------
// HTTP
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum ApiError {
    Unauthorized,
    Failed(String),
}

fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        // 与 MaaS 模块一致：控制台 / 推理接口都直连（本机直连 megaseek.dev 可用），
        // 不走系统代理，避免代理未启动时把正常请求一起拖挂。
        reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(25))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

async fn customer_request(
    method: Method,
    path: &str,
    cookies: &str,
    body: Option<&Value>,
    timeout: Duration,
) -> Result<(Value, Vec<String>), ApiError> {
    let mut request = client()
        .request(method, format!("{WEB_BASE}{path}"))
        .timeout(timeout)
        .header("Cookie", cookies)
        .header("Accept", "application/json, text/plain, */*")
        .header("Accept-Language", "zh-CN,zh;q=0.9")
        .header("Referer", DASHBOARD_URL)
        .header("Origin", WEB_BASE)
        .header("User-Agent", USER_AGENT);
    if let Some(body) = body {
        let text = serde_json::to_string(body).unwrap_or_else(|_| "{}".to_string());
        request = request
            .header("Content-Type", "application/json")
            .body(text);
    }
    let response = request
        .send()
        .await
        .map_err(|error| ApiError::Failed(format!("网络请求失败：{error}")))?;

    let status = response.status().as_u16();
    let set_cookies: Vec<String> = response
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|value| value.to_str().ok().map(str::to_string))
        .collect();
    let text = response
        .text()
        .await
        .map_err(|error| ApiError::Failed(format!("读取响应失败（HTTP {status}）：{error}")))?;
    let value: Value = match serde_json::from_str(&text) {
        Ok(parsed) => parsed,
        Err(_) => {
            if status == 401 {
                return Err(ApiError::Unauthorized);
            }
            let preview: String = text.chars().take(120).collect();
            return Err(ApiError::Failed(format!(
                "响应不是 JSON（HTTP {status}）：{preview}"
            )));
        }
    };
    if let Some(error) = error_of(status, &value) {
        return Err(error);
    }
    Ok((value, set_cookies))
}

/// 用 `msk-` Key 调 `GET /v1/models` 校验 Key 是否有效（不消耗 Token）。
async fn api_models(key: &str, timeout: Duration) -> Result<Value, ApiError> {
    let response = client()
        .get(format!("{API_BASE}/v1/models"))
        .timeout(timeout)
        .header("Authorization", format!("Bearer {key}"))
        .header("Accept", "application/json")
        .header("User-Agent", USER_AGENT)
        .send()
        .await
        .map_err(|error| ApiError::Failed(format!("网络请求失败：{error}")))?;
    let status = response.status().as_u16();
    let text = response
        .text()
        .await
        .map_err(|error| ApiError::Failed(format!("读取响应失败（HTTP {status}）：{error}")))?;
    let value: Value = match serde_json::from_str(&text) {
        Ok(parsed) => parsed,
        Err(_) => {
            if status == 401 {
                return Err(ApiError::Unauthorized);
            }
            let preview: String = text.chars().take(120).collect();
            return Err(ApiError::Failed(format!(
                "响应不是 JSON（HTTP {status}）：{preview}"
            )));
        }
    };
    if let Some(error) = error_of(status, &value) {
        return Err(error);
    }
    Ok(value)
}

/// 把若干条 `Set-Cookie` 合并进现有的 `Cookie` 请求头字符串。
/// 同名 cookie 覆盖旧值；带 `Max-Age=0`（或负值）的视为删除。没有新 cookie 时原样返回。
fn merge_set_cookies(base: &str, set_cookies: &[String]) -> String {
    if set_cookies.is_empty() {
        return base.to_string();
    }
    let mut jar: Vec<(String, String)> = base
        .split(';')
        .filter_map(|part| {
            let (name, value) = part.trim().split_once('=')?;
            let name = name.trim();
            if name.is_empty() {
                return None;
            }
            Some((name.to_string(), value.trim().to_string()))
        })
        .collect();
    let mut changed = false;
    for raw in set_cookies {
        let mut segments = raw.split(';');
        let Some(first) = segments.next() else {
            continue;
        };
        let Some((name, value)) = first.split_once('=') else {
            continue;
        };
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        let value = value.trim();
        let mut deleted = value.is_empty();
        for attr in segments {
            let attr = attr.trim();
            if let Some((key, val)) = attr.split_once('=') {
                if key.trim().eq_ignore_ascii_case("max-age") {
                    if let Ok(seconds) = val.trim().parse::<i64>() {
                        if seconds <= 0 {
                            deleted = true;
                        }
                    }
                }
            }
        }
        if deleted {
            if let Some(index) = jar.iter().position(|(n, _)| n == name) {
                jar.remove(index);
                changed = true;
            }
            continue;
        }
        match jar.iter_mut().find(|(n, _)| n == name) {
            Some((_, old)) => {
                if old != value {
                    *old = value.to_string();
                    changed = true;
                }
            }
            None => {
                jar.push((name.to_string(), value.to_string()));
                changed = true;
            }
        }
    }
    if !changed {
        return base.to_string();
    }
    jar.into_iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("; ")
}

/// 拉当前账号的控制台数据：`/me` 为主数据，`/usage` 与 `/keys` 为锦上添花。
async fn fetch_snapshot(account: &Account) -> Result<(String, Value, String), ApiError> {
    let timeout = Duration::from_secs(20);
    let (me_result, usage_result, keys_result) = tokio::join!(
        customer_request(Method::GET, "/api/customer/me", &account.cookies, None, timeout),
        customer_request(
            Method::GET,
            "/api/customer/usage?days=15",
            &account.cookies,
            None,
            timeout
        ),
        customer_request(Method::GET, "/api/customer/keys", &account.cookies, None, timeout),
    );

    // /me 是主数据：登录态失效直接往上抛。
    let (me_value, mut set_cookies) = me_result?;
    let mut warnings: Vec<String> = Vec::new();

    let usage_value = match usage_result {
        Ok((value, extra)) => {
            set_cookies.extend(extra);
            Some(value)
        }
        Err(ApiError::Unauthorized) => {
            warnings.push("用量记录读取失败：登录态无权限".to_string());
            None
        }
        Err(ApiError::Failed(message)) => {
            warnings.push(format!("用量记录读取失败：{message}"));
            None
        }
    };
    let keys_value = match keys_result {
        Ok((value, extra)) => {
            set_cookies.extend(extra);
            Some(value)
        }
        Err(ApiError::Unauthorized) => {
            warnings.push("Key 列表读取失败：登录态无权限".to_string());
            None
        }
        Err(ApiError::Failed(message)) => {
            warnings.push(format!("Key 列表读取失败：{message}"));
            None
        }
    };

    let merged_cookies = merge_set_cookies(&account.cookies, &set_cookies);
    let (email, mut snapshot) = snapshot_of(&me_value, usage_value.as_ref(), keys_value.as_ref(), &warnings);
    snapshot["fetchedAt"] = json!(crate::paths::now_ms());
    Ok((email, snapshot, merged_cookies))
}

// ---------------------------------------------------------------------------
// 刷新 / 切换 / 删除
// ---------------------------------------------------------------------------

/// 拉取指定账号（缺省为当前账号）的额度、用量与 Key 列表。网络失败不清掉上次成功的快照。
pub async fn refresh(account_id: Option<&str>) -> Value {
    let initial = load_store();
    let target = match account_id {
        Some(id) if !id.is_empty() => id.to_string(),
        _ => initial.active.clone(),
    };
    if target.is_empty() {
        return state_of(&initial);
    }
    let Some(account) = initial.accounts.iter().find(|a| a.id == target).cloned() else {
        return state_of(&initial);
    };

    let outcome = fetch_snapshot(&account).await;
    let mut store = load_store();
    let now = crate::paths::now_ms();
    match outcome {
        Ok((email, snapshot, merged_cookies)) => {
            if let Some(slot) = store.accounts.iter_mut().find(|a| a.id == target) {
                slot.snapshot = Some(snapshot);
                if !email.is_empty() {
                    slot.email = email;
                }
                if !merged_cookies.is_empty() && merged_cookies != slot.cookies {
                    slot.cookies = merged_cookies;
                }
                slot.status = "ok".into();
                slot.error.clear();
                slot.checked_at = now;
            }
        }
        Err(ApiError::Unauthorized) => {
            if let Some(slot) = store.accounts.iter_mut().find(|a| a.id == target) {
                slot.status = "unauthorized".into();
                slot.error = "登录态已过期，请重新登录".into();
                slot.checked_at = now;
            }
        }
        Err(ApiError::Failed(message)) => {
            if let Some(slot) = store.accounts.iter_mut().find(|a| a.id == target) {
                slot.status = "error".into();
                slot.error = message;
                slot.checked_at = now;
            }
        }
    }
    let _ = save_store(&store);
    migrate_entries(&store);
    state_of(&store)
}

pub fn switch_account(account_id: &str) -> Result<Value, String> {
    let mut store = load_store();
    if !store.accounts.iter().any(|a| a.id == account_id) {
        return Err("账号不存在".to_string());
    }
    store.active = account_id.to_string();
    save_store(&store)?;
    // 已配置的 MegaSeek 条目跟着当前账号的 Key 走：新账号存了 Key 就重写一遍；
    // 没存 Key 则保持原样（面板会提示当前账号未保存 Key）。
    let configured = crate::models::channel_models(OWNER);
    let key = active_account(&store)
        .map(|account| account.api_key.clone())
        .unwrap_or_default();
    if !configured.is_empty() && !key.is_empty() {
        let _ = inject_ids(&store, &[MODEL_ID.to_string()]);
    }
    Ok(state_of(&store))
}

pub fn remove_account(account_id: &str) -> Value {
    let mut store = load_store();
    let was_active = store.active == account_id;
    store.accounts.retain(|a| a.id != account_id);
    if !store.accounts.iter().any(|a| a.id == store.active) {
        store.active = store
            .accounts
            .first()
            .map(|a| a.id.clone())
            .unwrap_or_default();
    }
    let _ = save_store(&store);
    // 删的是当前账号：它保存的 Key 已经从本机抹掉，WorkBuddy 里的副本也要跟着处理 ——
    // 下一个账号有 Key 就换成它的，没有就把 megaseek 条目摘掉。
    if was_active {
        let configured = crate::models::channel_models(OWNER);
        if !configured.is_empty() {
            let key = active_account(&store)
                .map(|account| account.api_key.clone())
                .unwrap_or_default();
            if key.is_empty() {
                crate::models::remove_channel(OWNER);
            } else {
                let _ = inject_ids(&store, &[MODEL_ID.to_string()]);
            }
        }
    }
    state_of(&store)
}

// ---------------------------------------------------------------------------
// 生成 / 测试 API Key
// ---------------------------------------------------------------------------

fn unauthorized_result(account_id: &str, message: &str) -> Value {
    let mut store = load_store();
    if let Some(slot) = store.accounts.iter_mut().find(|a| a.id == account_id) {
        slot.status = "unauthorized".into();
        slot.error = message.to_string();
        slot.checked_at = crate::paths::now_ms();
    }
    let _ = save_store(&store);
    result_of(&store, false, message)
}

/// 在服务端创建该账号唯一的 API Key（`POST /api/customer/keys`），把一次性明文立刻
/// 存到本机 0600 文件；已有 Key 时拒绝（明文拿不回，不替用户删旧 Key）。
pub async fn create_key(account_id: &str) -> Value {
    let store = load_store();
    let Some(account) = store.accounts.iter().find(|a| a.id == account_id).cloned() else {
        return result_of(&store, false, "账号不存在，请刷新后重试。");
    };
    if account.cookies.is_empty() {
        return result_of(&store, false, "先登录账号，再生成 API Key。");
    }
    let timeout = Duration::from_secs(25);
    let existing = match customer_request(
        Method::GET,
        "/api/customer/keys",
        &account.cookies,
        None,
        timeout,
    )
    .await
    {
        Ok((value, _)) => keys_list(&value),
        Err(ApiError::Unauthorized) => {
            return unauthorized_result(account_id, "登录态已过期，请重新登录后再生成 API Key。")
        }
        Err(ApiError::Failed(message)) => {
            return result_of(&load_store(), false, format!("读取 Key 列表失败：{message}"))
        }
    };
    if let Some(first) = existing.first() {
        let prefix = first.get("prefix").and_then(Value::as_str).unwrap_or("");
        let hint = if prefix.is_empty() {
            String::new()
        } else {
            format!("（前缀 {prefix}…）")
        };
        return result_of(
            &load_store(),
            false,
            format!(
                "这个账号已经有一个 API Key{hint}，明文只在创建时显示一次。请粘贴你保存的 Key；要重新生成，先在 megaseek.dev 控制台删除旧 Key，再回来点「生成 API Key」。"
            ),
        );
    }

    let created = match customer_request(
        Method::POST,
        "/api/customer/keys",
        &account.cookies,
        Some(&json!({})),
        Duration::from_secs(35),
    )
    .await
    {
        Ok((value, _)) => value,
        Err(ApiError::Unauthorized) => {
            return unauthorized_result(account_id, "登录态已过期，请重新登录后再生成 API Key。")
        }
        Err(ApiError::Failed(message)) => {
            return result_of(&load_store(), false, format!("生成 API Key 失败：{message}"))
        }
    };
    let key = created
        .get("key")
        .and_then(Value::as_str)
        .or_else(|| {
            created
                .get("data")
                .and_then(|data| data.get("key"))
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    if key.is_empty() {
        return result_of(
            &load_store(),
            false,
            "服务端没有返回明文 Key；请到 megaseek.dev 控制台确认 Key 状态。",
        );
    }

    let mut store = load_store();
    if let Some(slot) = store.accounts.iter_mut().find(|a| a.id == account_id) {
        slot.api_key = key.clone();
        slot.status = "ok".into();
        slot.error.clear();
    }
    if let Err(error) = save_store(&store) {
        return result_of(&store, false, error);
    }

    let configured = crate::models::channel_models(OWNER);
    let mut tail = String::new();
    if !configured.is_empty() {
        match inject_ids(&store, &[MODEL_ID.to_string()]) {
            Ok(count) => {
                tail = format!("，并用新 Key 更新了 WorkBuddy 里的 {count} 个 MegaSeek 模型条目")
            }
            Err(error) => tail = format!("；但更新 WorkBuddy 模型条目失败：{error}"),
        }
    }
    let state = refresh(Some(account_id)).await;
    json!({
        "ok": true,
        "message": format!("已生成并保存 API Key（{}）{tail}。", mask_key(&key)),
        "state": state,
    })
}

/// 用 `GET /v1/models` 校验本机保存的 API Key 是否有效（不消耗 Token）。
pub async fn test_key(account_id: &str) -> Value {
    let store = load_store();
    let Some(account) = store.accounts.iter().find(|a| a.id == account_id).cloned() else {
        return result_of(&store, false, "账号不存在，请刷新后重试。");
    };
    if account.api_key.trim().is_empty() {
        return result_of(&store, false, "当前账号还没有保存 API Key。");
    }
    match api_models(&account.api_key, Duration::from_secs(20)).await {
        Ok(value) => {
            let ids: Vec<String> = value
                .get("data")
                .and_then(Value::as_array)
                .map(|list| {
                    list.iter()
                        .filter_map(|item| item.get("id").and_then(Value::as_str).map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            if ids.iter().any(|id| id.eq_ignore_ascii_case(MODEL_ID)) {
                json!({
                    "ok": true,
                    "message": format!("API Key 有效：MegaSeek 返回了模型 {MODEL_ID}。"),
                    "state": state_of(&store),
                })
            } else if ids.is_empty() {
                json!({
                    "ok": true,
                    "message": "API Key 有效（/v1/models 返回空列表）。",
                    "state": state_of(&store),
                })
            } else {
                json!({
                    "ok": false,
                    "message": format!("API Key 有效，但模型列表里没有 {MODEL_ID}：{}", ids.join("、")),
                    "state": state_of(&store),
                })
            }
        }
        Err(ApiError::Unauthorized) => result_of(&store, false, "API Key 无效或已被撤销（401）。"),
        Err(ApiError::Failed(message)) => result_of(&store, false, format!("测试失败：{message}")),
    }
}

// ---------------------------------------------------------------------------
// 登录（应用内 WebView）
// ---------------------------------------------------------------------------

/// 用户刚登录完就把登录窗口关掉时置真：`poll_login` 下一轮会按「已登录」而不是
/// 「已取消」返回，避免用户顺手关窗后界面提示「未保存账号」。
static LOGIN_SAVED_ON_CLOSE: AtomicBool = AtomicBool::new(false);

/// 打开应用内登录窗口。MegaSeek 登录页是邮箱 + 密码 + Turnstile，登录成功后
/// 页面跳到 `next=/dashboard` 并下发 HttpOnly 的 `ms_session`（Path=/api）与 `ms_auth` cookie。
pub fn open_login(app: &AppHandle) -> Result<Value, String> {
    LOGIN_SAVED_ON_CLOSE.store(false, Ordering::SeqCst);
    if let Some(window) = app.get_webview_window(LOGIN_WINDOW) {
        // destroy 而不是 close：close 会走 CloseRequested，窗口可能只是被隐藏，
        // 同 label 再次创建也会失败。
        let _ = window.destroy();
    }
    let url: tauri::Url = LOGIN_URL
        .parse()
        .map_err(|error| format!("登录地址无效：{error}"))?;
    // 必须用 incognito（macOS 上是 nonPersistentDataStore，Windows 上是 InPrivate）：
    // 主窗口与登录窗默认共享同一个 WebView cookie 存储，之前登录过的账号会话还在里面，
    // 再次点「添加账号」打开登录页会直接带着旧会话跳 dashboard，轮询立刻认出旧账号并关窗，
    // 根本进不到邮箱/密码页。用独立的临时数据存储，每次登录都是干净会话，关窗即丢弃。
    WebviewWindowBuilder::new(app, LOGIN_WINDOW, WebviewUrl::External(url))
        .title("登录 MegaSeek")
        .inner_size(1040.0, 800.0)
        .center()
        .incognito(true)
        .build()
        .map_err(|error| format!("打开登录窗口失败：{error}"))?;
    Ok(json!({ "started": true }))
}

pub fn cancel_login(app: &AppHandle) -> bool {
    if let Some(window) = app.get_webview_window(LOGIN_WINDOW) {
        let _ = window.destroy();
        return true;
    }
    false
}

fn is_megaseek_domain(domain: &str) -> bool {
    let normalized = domain.trim_start_matches('.').to_ascii_lowercase();
    normalized == "megaseek.dev" || normalized.ends_with(".megaseek.dev")
}

/// 从登录窗口的 cookie store 里挑出 megaseek.dev 域的会话 cookie（`ms_session` + `ms_auth`）。
/// 不把 Cloudflare 的 `__cf_bm` / `cf_clearance` 等带进本进程的 reqwest 请求：
/// 它们与 WebView 的 UA / TLS 指纹绑定，换客户端发送反而可能被 Cloudflare 拒。
fn cookie_header_of(cookies: &[tauri::webview::Cookie<'static>]) -> String {
    cookies
        .iter()
        .filter(|cookie| is_megaseek_domain(cookie.domain().unwrap_or("")))
        .filter(|cookie| {
            matches!(cookie.name(), SESSION_COOKIE | SESSION_MARKER) && !cookie.value().is_empty()
        })
        .map(|cookie| format!("{}={}", cookie.name(), cookie.value()))
        .collect::<Vec<_>>()
        .join("; ")
}

fn has_session(header: &str) -> bool {
    header.split(';').any(|part| {
        part.trim()
            .strip_prefix(&format!("{SESSION_COOKIE}="))
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false)
    })
}

/// 把邮箱与 cookie 写进账号 store（新增或更新），并把该账号设为当前账号。
/// 重新登录同一账号时保留本机已保存的 API Key。
fn persist_login(email: &str, cookies: String) -> Result<String, String> {
    let email = email.trim();
    if email.is_empty() {
        return Err("账号信息缺少邮箱，无法保存".to_string());
    }
    let id = email.to_lowercase();
    let mut store = load_store();
    let now = crate::paths::now_ms();
    match store.accounts.iter_mut().find(|a| a.id == id) {
        Some(slot) => {
            slot.cookies = cookies;
            slot.email = email.to_string();
            slot.saved_at = now;
            slot.status = "ok".into();
            slot.error.clear();
        }
        None => {
            store.accounts.push(Account {
                id: id.clone(),
                email: email.to_string(),
                cookies,
                api_key: String::new(),
                saved_at: now,
                snapshot: None,
                status: "ok".into(),
                error: String::new(),
                checked_at: 0,
            });
        }
    }
    store.active = id.clone();
    save_store(&store)?;
    Ok(id)
}

/// 用户手动关闭登录窗口时的最后一搏：读窗口里现成的 cookie 再查一次 `/me`，
/// 已登录就照样保存账号；无论成败随后销毁窗口。
pub async fn finish_login_on_close(app: &AppHandle) {
    let Some(window) = app.get_webview_window(LOGIN_WINDOW) else {
        return;
    };
    let header = window
        .cookies()
        .map(|list| cookie_header_of(&list))
        .unwrap_or_default();
    if has_session(&header) {
        if let Ok((me, _)) = customer_request(
            Method::GET,
            "/api/customer/me",
            &header,
            None,
            Duration::from_secs(6),
        )
        .await
        {
            let (email, _) = profile_of(&me);
            if persist_login(&email, header).is_ok() {
                LOGIN_SAVED_ON_CLOSE.store(true, Ordering::SeqCst);
            }
        }
    }
    let _ = window.destroy();
}

/// 轮询一次登录窗口：还没拿到可用会话就 pending；`/me` 成功就保存账号、关窗并返回最新 state。
pub async fn poll_login(app: &AppHandle) -> Value {
    let Some(window) = app.get_webview_window(LOGIN_WINDOW) else {
        if LOGIN_SAVED_ON_CLOSE.swap(false, Ordering::SeqCst) {
            return json!({ "done": true, "status": "ok", "state": state_of(&load_store()) });
        }
        return json!({ "done": true, "status": "cancelled" });
    };
    if window.is_visible().ok() == Some(false) {
        let _ = window.destroy();
        return json!({ "done": true, "status": "cancelled" });
    }

    let header = match window.cookies() {
        Ok(list) => cookie_header_of(&list),
        Err(_) => String::new(),
    };
    if !has_session(&header) {
        return json!({ "done": false, "status": "pending" });
    }

    let me = match customer_request(
        Method::GET,
        "/api/customer/me",
        &header,
        None,
        Duration::from_secs(10),
    )
    .await
    {
        Ok((value, _)) => value,
        Err(ApiError::Unauthorized) => return json!({ "done": false, "status": "pending" }),
        // 网络抖动之类的失败不判死，下一次轮询再试。
        Err(ApiError::Failed(message)) => {
            return json!({ "done": false, "status": "pending", "message": message })
        }
    };

    let (email, _) = profile_of(&me);
    if let Err(error) = persist_login(&email, header) {
        if error.starts_with("账号信息缺少邮箱") {
            return json!({ "done": false, "status": "pending", "message": error });
        }
        return json!({ "done": true, "status": "error", "error": error });
    }
    let _ = window.destroy();

    // 登录成功立刻把「已保存账号」的状态交回界面，不在这里等用量 / Key 接口：
    // 那些请求一慢，关掉登录窗后要等半天面板才动，看起来就像没刷新。
    // 额度与用量由前端拿到账号后紧接着静默刷新。
    json!({ "done": true, "status": "ok", "state": state_of(&load_store()) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_of_reads_me_shape() {
        let me = json!({
            "account": { "email": "User@Example.com", "credits": 0, "plan_id": "free", "plan_expires_at": null },
            "limits": { "daily_tokens": 100000000, "rpm": 10, "concurrency": 3, "context_tokens": 200000, "plan_id": "free" },
            "quota": { "used": 37412880, "reset_at": 1795910400u64 }
        });
        let (email, profile) = profile_of(&me);
        assert_eq!(email, "User@Example.com");
        assert_eq!(profile["limits"]["dailyTokens"], 100_000_000u64);
        assert_eq!(profile["limits"]["rpm"], 10);
        assert_eq!(profile["limits"]["concurrency"], 3);
        assert_eq!(profile["limits"]["contextTokens"], 200_000u64);
        assert_eq!(profile["quota"]["used"], 37_412_880u64);
        assert_eq!(profile["quota"]["resetAt"], 1_795_910_400u64);
        assert_eq!(profile["planId"], "free");
        assert!(profile["planExpiresAt"].is_null());

        // 字段缺失时回落到免费档默认值，不 panic。
        let (email, profile) = profile_of(&json!({ "account": { "email": "" } }));
        assert!(email.is_empty());
        assert_eq!(profile["limits"]["dailyTokens"], 100_000_000u64);
        assert_eq!(profile["limits"]["rpm"], 10);
        assert_eq!(profile["limits"]["concurrency"], 3);
    }

    #[test]
    fn keys_and_usage_normalize() {
        let keys = json!({ "data": [{
            "id": "k1", "prefix": "msk-abc", "name": "default", "status": "active", "created_at": 1795900000u64
        }] });
        let list = keys_list(&keys);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["prefix"], "msk-abc");
        assert_eq!(list[0]["createdAt"], 1_795_900_000u64);
        // 裸数组也认。
        let bare = keys_list(&json!([{ "id": "k2", "prefix": "msk-x" }]));
        assert_eq!(bare.len(), 1);
        assert_eq!(bare[0]["id"], "k2");
        // 明文 Key 字段不会被带出来。
        let with_secret = keys_list(&json!({ "data": [{ "id": "k3", "prefix": "msk-y", "key": "msk-secret" }] }));
        assert!(with_secret[0].get("key").is_none());

        let usage = json!({ "data": [
            { "day": "2026-12-23", "requests": 3, "prompt_tokens": 2140, "completion_tokens": 612, "quota_tokens": 2752 },
            { "day": "2026-12-21", "requests": 1, "prompt_tokens": 10, "completion_tokens": 5, "quota_tokens": 15 }
        ] });
        let days = usage_days(&usage);
        assert_eq!(days.len(), 2);
        assert_eq!(days[0]["day"], "2026-12-21");
        assert_eq!(days[1]["promptTokens"], 2140);
        assert_eq!(days[1]["completionTokens"], 612);
        assert_eq!(days[1]["quotaTokens"], 2752);
    }

    #[test]
    fn snapshot_carries_sections_and_warnings() {
        let me = json!({
            "account": { "email": "a@example.com" },
            "limits": { "daily_tokens": 100000000, "context_tokens": 200000 },
            "quota": { "used": 10, "reset_at": 1795910400u64 }
        });
        let usage = json!({ "data": [{ "day": "2026-12-23", "prompt_tokens": 8, "completion_tokens": 2 }] });
        let keys = json!({ "data": [{ "id": "k1", "prefix": "msk-a" }] });
        let warnings = vec!["示例警告".to_string()];
        let (email, snapshot) = snapshot_of(&me, Some(&usage), Some(&keys), &warnings);
        assert_eq!(email, "a@example.com");
        assert_eq!(snapshot["usage"][0]["promptTokens"], 8);
        assert_eq!(snapshot["keys"][0]["prefix"], "msk-a");
        assert_eq!(snapshot["warnings"][0], "示例警告");

        let (_, snapshot) = snapshot_of(&me, None, None, &[]);
        assert_eq!(snapshot["usage"].as_array().map(|a| a.len()), Some(0));
        assert_eq!(snapshot["keys"].as_array().map(|a| a.len()), Some(0));
    }

    #[test]
    fn key_normalization_enforces_prefix() {
        assert_eq!(normalize_key("  msk-abc123  ").unwrap(), "msk-abc123");
        assert_eq!(normalize_key("Bearer msk-abc123").unwrap(), "msk-abc123");
        assert_eq!(normalize_key("\"msk-abc123\"").unwrap(), "msk-abc123");
        assert_eq!(normalize_key("   ").unwrap(), "");
        assert!(normalize_key("sk-other").is_err());
        assert!(normalize_key("msk-a b").is_err());
        assert!(normalize_key("msk-").is_err());
    }

    #[test]
    fn merge_cookies_updates_and_deletes() {
        let merged = merge_set_cookies(
            "ms_auth=old; other=1",
            &["ms_auth=new; Path=/; HttpOnly; Max-Age=2592000; SameSite=Lax".to_string()],
        );
        assert_eq!(merged, "ms_auth=new; other=1");

        let cleared = merge_set_cookies(
            "ms_auth=old; other=1",
            &["ms_auth=; Path=/; Max-Age=0".to_string()],
        );
        assert_eq!(cleared, "other=1");

        let unchanged = merge_set_cookies("ms_auth=old", &[]);
        assert_eq!(unchanged, "ms_auth=old");
    }

    #[test]
    fn domain_and_session_checks() {
        assert!(is_megaseek_domain("megaseek.dev"));
        assert!(is_megaseek_domain(".megaseek.dev"));
        assert!(is_megaseek_domain("api.megaseek.dev"));
        assert!(!is_megaseek_domain("evil-megaseek.dev"));
        assert!(!is_megaseek_domain("example.com"));
        assert!(has_session("ms_session=mss-abc; ms_auth=1"));
        assert!(!has_session("ms_auth=1; foo=1"));
        assert!(!has_session("ms_session=; ms_auth=1"));
        assert!(!has_session("other=1"));
    }

    /// 回归：条目按 specs_for 写入后必须被认作「匹配」，否则每轮 state 都判过期重写；
    /// 改名（区分渠道）或能力变化后也必须识别为过期并触发迁移。
    #[test]
    fn entry_matches_spec_tracks_spec_and_name() {
        let store = Store {
            active: "a@example.com".into(),
            accounts: vec![Account {
                id: "a@example.com".into(),
                email: "a@example.com".into(),
                cookies: "ms_session=x".into(),
                api_key: "msk-test".into(),
                saved_at: 1,
                snapshot: Some(json!({ "limits": { "contextTokens": 200_000 } })),
                status: "ok".into(),
                error: String::new(),
                checked_at: 0,
            }],
        };
        let spec = specs_for(&store, &[MODEL_ID.to_string()]).remove(0);
        let entry = json!({
            "id": spec.id,
            "name": spec.name,
            "url": CHAT_URL,
            "vendor": VENDOR,
            "maxInputTokens": spec.max_input_tokens,
            "supportsImages": spec.supports_images,
            "supportsReasoning": spec.supports_reasoning,
            "supportsToolCall": true,
            "apiKey": "msk-test",
        });
        assert!(entry_matches_spec(&store, &entry));
        assert_eq!(spec.name, "MegaSeek · DeepSeek V4.1 Flash");

        let mut old_images = entry.clone();
        old_images["supportsImages"] = json!(false);
        assert!(!entry_matches_spec(&store, &old_images));

        let mut old_name = entry.clone();
        old_name["name"] = json!("DeepSeek V4.1 Flash");
        assert!(!entry_matches_spec(&store, &old_name));

        let mut old_key = entry.clone();
        old_key["apiKey"] = json!("msk-other");
        assert!(!entry_matches_spec(&store, &old_key));
    }
}
