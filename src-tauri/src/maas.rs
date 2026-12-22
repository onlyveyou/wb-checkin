//! 蚂蚁数科 MaaS（Token Plan for Agent）面板。
//!
//! 做四件事：
//! 1. 用蚂蚁云账号登录控制台（应用内 WebView），看套餐用量 / 剩余 Credit；
//! 2. 看邀请码与邀请链接；
//! 3. 保存用户从官网复制来的 API Key（和登录 cookie 存在同一个 0600 文件里）；
//! 4. 用保存的 API Key 把 Token Plan 的模型配置进 WorkBuddy 的 `models.json`
//!    （直连 `https://maas-api.antdigital.com/v1`，不经过本机反代）。
//!
//! 登录走应用内嵌 WebView：打开控制台页面，用户在窗口里完成蚂蚁云 SSO（Ant Cloud
//! IAM），页面在 `maas.antdigital.com` 下发 `authorization` cookie。本进程轮询窗口
//! cookie，用同一份 cookie 调 `/onexapi/common/spi/userInfo` 确认登录成功后落盘。
//!
//! 蚂蚁云 IAM 的 `authorization` 会话约 1 天过期；为了尽量少让用户重新登录，登录时
//! 除了 `antdigital.com` 域的请求头，还会把 `alipay.com` / `antdigital.com` 的完整
//! cookie jar（含蚂蚁云 SSO 会话）存进同一个 0600 文件。刷新遇到 403 时，会开一个
//! 隐藏 WebView 注入这些 cookie 走一遍 SSO，若 SSO 会话还有效就自动换回新的
//! `authorization`（静默续期）；失败再让用户手动重新登录。
//!
//! 控制台接口（2026-12 从控制台前端 bundle 核对）：
//!   GET /onexapi/common/spi/userInfo                     → userId / tenantId（未登录 403 + errorCode 10002）
//!   GET /onexapi/common/spi/authUrl                      → 登录页地址（未登录也能调，返回字符串）
//!   GET /api/v1/tenants/{tenantId}/credit/plan/overview  → totalCredit / totalRemainingCredit / totalConsumedCredit /
//!                                                          monthlyConsumedCredit / activePackages / nearestExpire*
//!   GET /api/v1/tenants/{tenantId}/credit/plan/packages  → 套餐包列表数组
//!   GET /api/v1/referral/summary                         → referralCode / inviteUrl / invitedCount / earnedCredit / recentRecords
//!   GET /api/v1/model-service/public/page-list            → 模型市场公开清单（含 buyTypes / typeList / tagList；
//!                                                          取 BY_CREDIT 且输出为文本的模型，降级失败时用内置文档快照）
//!
//! 响应外层统一 `{ success, errorMsg, errorCode, data }`；`success !== false` 时取 `data`。

use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering};
use std::sync::OnceLock;
use std::time::Duration;
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindowBuilder};

/// 控制台域名（API 与页面同源）。
const BASE: &str = "https://maas.antdigital.com";
/// 登录完成后要回到的页面：Token Plan for Agent 的额度总览页。
const CONSOLE_URL: &str = "https://maas.antdigital.com/console/token-plan-agent";
/// 推理端点（OpenAI 兼容，见官网 docs/quick-access）。
pub const CHAT_URL: &str = "https://maas-api.antdigital.com/v1/chat/completions";
/// 写进 WorkBuddy `models.json` 的归属标记（条目 id 就是模型名本身，不带前缀）。
const OWNER: &str = "maas";
const VENDOR: &str = "MaaS";
/// 应用内登录窗口的 label（不带进 capabilities.windows，避免远程页面拥有 IPC 权限）。
pub const LOGIN_WINDOW: &str = "maas-login";
/// 自动续期用的隐藏窗口 label（同样不带进 capabilities）。
const RELOGIN_WINDOW: &str = "maas-relogin";
const USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/152.0.0.0 Safari/537.36";

// ---------------------------------------------------------------------------
// 存储
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
struct Account {
    /// userId（或拿不到时用 tenantId）作为多账号的唯一键。
    id: String,
    uid: String,
    tenant_id: String,
    name: String,
    login_name: String,
    email: String,
    /// 发给 maas.antdigital.com 的 `Cookie` 头（只存本机 0600 文件，不出前端）。
    cookies: String,
    /// 登录窗口的完整 cookie jar（JSON 数组，antdigital + alipay 域），用于静默续期。
    sso_cookies: String,
    /// 用户手动粘贴的 Token Plan for Agent API Key（同样只在本机 0600 文件里，不回显全文）。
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
    crate::paths::data_dir().join("maas-accounts.json")
}

fn load_store() -> Store {
    let Some(value) = crate::paths::read_json_object(&file()) else {
        return Store::default();
    };
    let mut store = Store::default();
    for item in value
        .get("accounts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
    {
        let text_of = |key: &str| {
            item.get(key)
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        let id = text_of("id");
        let cookies = text_of("cookies");
        let api_key = text_of("apiKey");
        if id.is_empty() || (cookies.is_empty() && api_key.is_empty()) {
            continue;
        }
        store.accounts.push(Account {
            id,
            uid: text_of("uid"),
            tenant_id: text_of("tenantId"),
            name: text_of("name"),
            login_name: text_of("loginName"),
            email: text_of("email"),
            cookies,
            sso_cookies: text_of("ssoCookies"),
            api_key,
            saved_at: item.get("savedAt").and_then(Value::as_i64).unwrap_or(0),
            snapshot: item.get("snapshot").cloned().filter(|v| v.is_object()),
            status: text_of("status"),
            error: text_of("error"),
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
            "uid": a.uid,
            "tenantId": a.tenant_id,
            "name": a.name,
            "loginName": a.login_name,
            "email": a.email,
            "cookies": a.cookies,
            "ssoCookies": a.sso_cookies,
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
fn normalize_key(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let unquoted = trimmed.trim_matches(|c| matches!(c, '"' | '\'' | '“' | '”' | '「' | '」')).trim();
    let body = match unquoted.get(..7) {
        Some(head) if head.eq_ignore_ascii_case("bearer ") => unquoted[7..].trim(),
        _ => unquoted,
    };
    if body.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("API Key 里不能有空格或换行，请回到官网重新复制整段 Key。".to_string());
    }
    if body.chars().count() > 400 {
        return Err("内容太长了，请确认只粘贴了 API Key 本身。".to_string());
    }
    Ok(body.to_string())
}

/// 给前端的账号视图：**绝不包含 cookies 与完整 API Key**。
fn account_view(account: &Account, active_id: &str) -> Value {
    json!({
        "id": account.id,
        "uid": account.uid,
        "tenantId": account.tenant_id,
        "name": account.name,
        "loginName": account.login_name,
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

fn state_of(store: &Store) -> Value {
    let configured: Vec<String> = crate::models::channel_models(OWNER);
    json!({
        "accounts": store
            .accounts
            .iter()
            .map(|account| account_view(account, &store.active))
            .collect::<Vec<_>>(),
        "activeId": store.active,
        "models": catalog_view(store, &configured),
        "configuredModels": configured,
    })
}

pub fn state() -> Value {
    let store = load_store();
    migrate_legacy_entries(&store);
    state_of(&store)
}

/// 1.10.x–1.11.0 写进 `models.json` 的条目 id 带 `maas/` 前缀，WorkBuddy 发给上游会
/// 403 `Model not allowed`。发现旧条目就按已配置集合自动重写成裸模型名。
/// 旧版本写出的条目还缺上下文/输出上限、图片能力与思考档位配置（WorkBuddy 会按约
/// 200K 的默认压缩窗口运行、思考强度也用不了），快照里已经有对应元数据时一并重写补上。
fn migrate_legacy_entries(store: &Store) {
    let configured = crate::models::channel_models(OWNER);
    if configured.is_empty() {
        return;
    }
    let prefix = format!("{OWNER}/");
    let entries = crate::models::channel_entries(OWNER);
    let legacy = entries.iter().any(|item| {
        item.get("id")
            .and_then(Value::as_str)
            .map(|id| id.starts_with(&prefix))
            .unwrap_or(false)
    });
    let stale = entries
        .iter()
        .any(|item| !entry_matches_snapshot(store, item));
    if !legacy && !stale {
        return;
    }
    let _ = inject_ids(store, &configured);
}

/// `models.json` 里这个渠道的条目与当前快照里的模型元数据是否一致。
/// 只比较快照里确实有的字段，快照没有（例如刷新失败沿用旧清单）时不算过期，
/// 避免每次打开面板都无意义地重写文件。
fn entry_matches_snapshot(store: &Store, entry: &Value) -> bool {
    let Some(id) = entry.get("id").and_then(Value::as_str) else {
        return true;
    };
    let Some(snapshot_model) = active_account(store)
        .and_then(|account| account.snapshot.as_ref())
        .and_then(|snapshot| snapshot.get("models"))
        .and_then(Value::as_array)
        .and_then(|models| {
            models.iter().find(|item| {
                item.get("id")
                    .and_then(Value::as_str)
                    .map(|value| value.eq_ignore_ascii_case(id))
                    .unwrap_or(false)
            })
        })
    else {
        return true;
    };
    if let Some(want) = snapshot_model.get("maxInputTokens").and_then(Value::as_u64) {
        if entry.get("maxInputTokens").and_then(Value::as_u64) != Some(want) {
            return false;
        }
    }
    if let Some(want) = snapshot_model.get("maxOutputTokens").and_then(Value::as_u64) {
        if entry.get("maxOutputTokens").and_then(Value::as_u64) != Some(want) {
            return false;
        }
    }
    if let Some(want) = snapshot_model.get("supportsImages").and_then(Value::as_bool) {
        if entry.get("supportsImages").and_then(Value::as_bool).unwrap_or(false) != want {
            return false;
        }
    }
    let reasoning = model_reasoning_of(Some(snapshot_model), id);
    let want_reasoning = snapshot_model
        .get("supportsReasoning")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| id.to_ascii_lowercase().starts_with("deepseek"));
    if entry.get("supportsReasoning").and_then(Value::as_bool).unwrap_or(false) != want_reasoning {
        return false;
    }
    if let Some(config) = reasoning {
        if entry.get("reasoning") != Some(&config) {
            return false;
        }
    }
    true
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
                if let Some(f) = number.as_f64() {
                    return Some(f);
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

/// 从 `/onexapi/common/spi/userInfo` 的 `data` 里取账号标识与展示名。
/// 返回 `(uid, tenant_id, name, login_name, email)`。
fn identity_of(user_info: &Value) -> (String, String, String, String, String) {
    let uid = first_str(user_info, &["userId", "id", "uid"]);
    let tenant = first_str(user_info, &["tenantId"]);
    let tenant_id = if tenant.is_empty() {
        uid.clone()
    } else {
        tenant
    };
    let login_name = first_str(user_info, &["loginName", "login_name", "userName"]);
    let email = first_str(user_info, &["email"]);
    let mut name = first_str(user_info, &["name", "nickName", "nickname", "displayName"]);
    if name.is_empty() {
        name = if !login_name.is_empty() {
            login_name.clone()
        } else if !email.is_empty() {
            email.clone()
        } else {
            uid.clone()
        };
    }
    (uid, tenant_id, name, login_name, email)
}

fn normalize_packages(list: &[Value]) -> Vec<Value> {
    list.iter()
        .filter(|item| item.is_object())
        .map(|item| {
            json!({
                "instanceUniqueId": first_str(item, &["instanceUniqueId", "instanceId", "id"]),
                "packageCode": first_str(item, &["packageCode"]),
                "packageName": first_str(item, &["packageName"]),
                "packageDisplayName": first_str(item, &["packageDisplayName"]),
                "totalCredit": number_of(item, &["totalCredit"]),
                "remainingCredit": number_of(item, &["remainingCredit"]),
                "usedCredit": number_of(item, &["usedCredit"]),
                "effectiveTime": first_str(item, &["effectiveTime"]),
                "expireTime": first_str(item, &["expireTime"]),
                "status": first_str(item, &["status"]),
                "expireDays": number_of(item, &["expireDays"]),
                "isCurrentDeducting": item.get("isCurrentDeducting").and_then(Value::as_bool),
                "sourceType": first_str(item, &["sourceType"]),
            })
        })
        .collect()
}

/// 套餐接口可能直接返回数组，也可能包在 `{packages|list|items|records}` 里。
fn packages_of(value: &Value) -> Vec<Value> {
    if let Some(array) = value.as_array() {
        return normalize_packages(array);
    }
    for key in ["packages", "list", "items", "records"] {
        if let Some(array) = value.get(key).and_then(Value::as_array) {
            return normalize_packages(array);
        }
    }
    Vec::new()
}

fn overview_of(value: &Value) -> Value {
    let active_packages = value
        .get("activePackages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    json!({
        "totalCredit": number_of(value, &["totalCredit"]),
        "totalRemainingCredit": number_of(value, &["totalRemainingCredit"]),
        "totalConsumedCredit": number_of(value, &["totalConsumedCredit"]),
        "monthlyConsumedCredit": number_of(value, &["monthlyConsumedCredit"]),
        "nearestExpireDays": number_of(value, &["nearestExpireDays"]),
        "nearestExpirePackageName": first_str(value, &["nearestExpirePackageName"]),
        "activePackages": normalize_packages(&active_packages),
    })
}

fn referral_of(value: &Value) -> Value {
    json!({
        "eligible": value.get("eligible").and_then(Value::as_bool).unwrap_or(false),
        "referralCode": first_str(value, &["referralCode", "code"]),
        "inviteUrl": first_str(value, &["inviteUrl", "url"]),
        "invitedCount": number_of(value, &["invitedCount"]),
        "earnedCredit": number_of(value, &["earnedCredit"]),
        "recentRecords": value
            .get("recentRecords")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
    })
}

/// 把响应状态与 `{success,...}` 包络判成错误。
/// 401/403、errorCode 10002、errorMsg=Forbidden 都视为登录态失效；
/// `success === false` 或非 2xx 视为接口失败。
fn error_of(status: u16, value: &Value) -> Option<ApiError> {
    let code = value.get("errorCode").and_then(Value::as_i64);
    let success = value.get("success").and_then(Value::as_bool);
    let message = value
        .get("errorMsg")
        .or_else(|| value.get("errorMessage"))
        .or_else(|| value.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let forbidden = message.eq_ignore_ascii_case("forbidden")
        || message.eq_ignore_ascii_case("unauthorized");
    if status == 401 || status == 403 || code == Some(10002) || forbidden {
        return Some(ApiError::Unauthorized);
    }
    if success == Some(false) || !(200..300).contains(&status) {
        let reason = if message.is_empty() {
            format!("HTTP {status}")
        } else {
            message
        };
        return Some(ApiError::Failed(reason));
    }
    None
}

fn is_antdigital_domain(domain: &str) -> bool {
    let normalized = domain.trim_start_matches('.').to_ascii_lowercase();
    normalized == "antdigital.com" || normalized.ends_with(".antdigital.com")
}

/// 路径段编码：租户 id 通常是 UUID，做最小转义即可。
fn encode_segment(input: &str) -> String {
    let mut out = String::new();
    for byte in input.bytes() {
        let ch = byte as char;
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | '~') {
            out.push(ch);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// 模型清单：官方文档快照 + 控制台实时清单
// ---------------------------------------------------------------------------
//
// 倍率取自官网文档《Token Plan for Agent》§4.1「文本与代码模型消耗倍率」（2026-12 快照），
// 以 qwen3.7-plus = 1x 为基准；`multiplier: None` 表示官方没有公布固定倍率
// （区间值或未列出）。§3 的图片 / 视频 / 语音 / 向量模型在这里标成 chat=false，
// 只用来识别并过滤控制台实时清单里的非对话模型。

#[derive(Clone, Copy, Debug)]
struct DocModel {
    id: &'static str,
    vendor: &'static str,
    multiplier_text: &'static str,
    multiplier: Option<f64>,
    scene: &'static str,
    chat: bool,
}

const DOC_MODELS: &[DocModel] = &[
    // §3.1 文本与多模态
    DocModel { id: "ling-3.2-air", vendor: "Ling", multiplier_text: "0.2x", multiplier: Some(0.2), scene: "日常问答、文本处理", chat: true },
    DocModel { id: "ling-3.2-flash", vendor: "Ling", multiplier_text: "0.8x", multiplier: Some(0.8), scene: "日常对话、文本处理与 Agent 应用", chat: true },
    DocModel { id: "lingdt-decision-1.1-27b", vendor: "LingDT", multiplier_text: "", multiplier: None, scene: "", chat: true },
    DocModel { id: "lingdt-decision-1.1-4b", vendor: "LingDT", multiplier_text: "", multiplier: None, scene: "", chat: true },
    DocModel { id: "lingdt-decision-vl-1.0-4b", vendor: "LingDT", multiplier_text: "", multiplier: None, scene: "", chat: true },
    DocModel { id: "lingsante-3.1-flash", vendor: "LingSante", multiplier_text: "", multiplier: None, scene: "", chat: true },
    DocModel { id: "lingsante-3.1-air-vl", vendor: "LingSante", multiplier_text: "", multiplier: None, scene: "", chat: true },
    DocModel { id: "lingsante-medguard-4b", vendor: "LingSante", multiplier_text: "", multiplier: None, scene: "", chat: true },
    DocModel { id: "qwen4-max", vendor: "Qwen", multiplier_text: "4x", multiplier: Some(4.0), scene: "文本生成、内容理解与 Agent 应用", chat: true },
    DocModel { id: "qwen3.8-max", vendor: "Qwen", multiplier_text: "", multiplier: None, scene: "", chat: true },
    DocModel { id: "qwen3.8-flash", vendor: "Qwen", multiplier_text: "", multiplier: None, scene: "", chat: true },
    DocModel { id: "qwen3.7-plus", vendor: "Qwen", multiplier_text: "1x（基准）", multiplier: Some(1.0), scene: "Agent、编程与办公任务", chat: true },
    DocModel { id: "qwen3-vl-plus", vendor: "Qwen", multiplier_text: "", multiplier: None, scene: "视觉理解", chat: true },
    DocModel { id: "deepseek-v4-pro-0813", vendor: "DeepSeek", multiplier_text: "", multiplier: None, scene: "", chat: true },
    DocModel { id: "deepseek-v4.1-flash-1017", vendor: "DeepSeek", multiplier_text: "闲时 0.5x／忙时 1x", multiplier: None, scene: "内容创作、知识问答与 RAG 应用", chat: true },
    DocModel { id: "kimi-k3.1-pro", vendor: "Kimi", multiplier_text: "8.1x", multiplier: Some(8.1), scene: "文档处理、知识工作与 Agent 任务", chat: true },
    DocModel { id: "glm-5.4", vendor: "GLM", multiplier_text: "3.6x", multiplier: Some(3.6), scene: "代码生成、推理与 Agent 应用", chat: true },
    DocModel { id: "glm-5.3", vendor: "GLM", multiplier_text: "", multiplier: None, scene: "", chat: true },
    DocModel { id: "glm-5.3-flash", vendor: "GLM", multiplier_text: "", multiplier: None, scene: "", chat: true },
    DocModel { id: "minimax-m4", vendor: "MiniMax", multiplier_text: "2.5x", multiplier: Some(2.5), scene: "文本生成与代码任务", chat: true },
    DocModel { id: "minimax-m3.1-flash", vendor: "MiniMax", multiplier_text: "", multiplier: None, scene: "", chat: true },
    DocModel { id: "minimax-m3", vendor: "MiniMax", multiplier_text: "", multiplier: None, scene: "", chat: true },
    DocModel { id: "step-3.7-flash", vendor: "Step", multiplier_text: "", multiplier: None, scene: "", chat: true },
    // §3.2 代码模型
    DocModel { id: "qwen3-coder-flash", vendor: "Qwen", multiplier_text: "0.5–3x（随上下文档位）", multiplier: None, scene: "代码生成、补全与修改", chat: true },
    DocModel { id: "kimi-k2.7-code", vendor: "Kimi", multiplier_text: "3.35x", multiplier: Some(3.35), scene: "长程代码编写与代码处理", chat: true },
    // §3.3 图像生成（chat=false，只用于过滤）
    DocModel { id: "qwen-image-2.0", vendor: "Qwen", multiplier_text: "", multiplier: None, scene: "", chat: false },
    DocModel { id: "wan2.7-image", vendor: "Wan", multiplier_text: "", multiplier: None, scene: "", chat: false },
    DocModel { id: "minimax-h3-image", vendor: "MiniMax", multiplier_text: "", multiplier: None, scene: "", chat: false },
    DocModel { id: "minimax-h3-image-highspeed", vendor: "MiniMax", multiplier_text: "", multiplier: None, scene: "", chat: false },
    // §3.4 视频生成
    DocModel { id: "wan3.0-video", vendor: "Wan", multiplier_text: "", multiplier: None, scene: "", chat: false },
    DocModel { id: "wan2.7-t2v", vendor: "Wan", multiplier_text: "", multiplier: None, scene: "", chat: false },
    DocModel { id: "wan2.7-i2v", vendor: "Wan", multiplier_text: "", multiplier: None, scene: "", chat: false },
    DocModel { id: "wan2.7-r2v", vendor: "Wan", multiplier_text: "", multiplier: None, scene: "", chat: false },
    DocModel { id: "wan2.7-videoedit", vendor: "Wan", multiplier_text: "", multiplier: None, scene: "", chat: false },
    DocModel { id: "happyhorse-1.1-t2v", vendor: "HappyHorse", multiplier_text: "", multiplier: None, scene: "", chat: false },
    DocModel { id: "happyhorse-1.1-i2v", vendor: "HappyHorse", multiplier_text: "", multiplier: None, scene: "", chat: false },
    DocModel { id: "happyhorse-1.1-r2v", vendor: "HappyHorse", multiplier_text: "", multiplier: None, scene: "", chat: false },
    DocModel { id: "happywan-prime", vendor: "HappyWan", multiplier_text: "", multiplier: None, scene: "", chat: false },
    DocModel { id: "happywan", vendor: "HappyWan", multiplier_text: "", multiplier: None, scene: "", chat: false },
    DocModel { id: "minimax-h3", vendor: "MiniMax", multiplier_text: "", multiplier: None, scene: "", chat: false },
    DocModel { id: "minimax-h3-fast", vendor: "MiniMax", multiplier_text: "", multiplier: None, scene: "", chat: false },
    // §3.5 语音 / 向量 / 排序
    DocModel { id: "qwen-audio-3.1-tts-next", vendor: "Qwen", multiplier_text: "", multiplier: None, scene: "", chat: false },
    DocModel { id: "qwen3-asr-flash-filetrans", vendor: "Qwen", multiplier_text: "", multiplier: None, scene: "", chat: false },
    DocModel { id: "qwen3-asr-flash", vendor: "Qwen", multiplier_text: "", multiplier: None, scene: "", chat: false },
    DocModel { id: "text-embedding-v4", vendor: "Text Embedding", multiplier_text: "", multiplier: None, scene: "", chat: false },
    DocModel { id: "qwen3-rerank", vendor: "Qwen", multiplier_text: "", multiplier: None, scene: "", chat: false },
];

fn doc_model(id: &str) -> Option<&'static DocModel> {
    DOC_MODELS.iter().find(|model| model.id.eq_ignore_ascii_case(id))
}

/// 能不能当 WorkBuddy 的对话模型用。文档里的非文本模型直接排除；控制台新上架、
/// 文档快照里没有的 id 按常见非对话命名排除，其余当作对话模型。
fn is_chat_model(id: &str) -> bool {
    if let Some(entry) = doc_model(id) {
        return entry.chat;
    }
    let lower = id.to_ascii_lowercase();
    const EXCLUDED: &[&str] = &[
        "embedding", "rerank", "asr", "tts", "whisper", "speech", "audio", "-image", "image-", "t2v",
        "i2v", "r2v", "video", "wan2", "wan3", "happyhorse", "happywan",
    ];
    !EXCLUDED.iter().any(|word| lower.contains(word))
}

/// 解析模型市场公开清单 `/api/v1/model-service/public/page-list`（兼容裸数组、
/// `{items}` 和 `{data:{items}}` 包络）。返回给前端的是归一化后的
/// `{id, name, provider}`：
/// - `id` 取 `name`（真正的调用参数，如 `deepseek-v4.1-flash-1214`；`uniqueId`
///   只是模型市场主键 `modelservice-...`，不能当 model 用）；
/// - 只保留 `buyTypes` 含 `BY_CREDIT`（Token Plan for Agent 的 Credit 能扣）的模型；
/// - 只保留输出为文本的模型（看 `tagList.OUTPUT_TYPE`，再看 `typeList`）。
fn live_models_of(value: &Value) -> Vec<Value> {
    let list = value
        .as_array()
        .or_else(|| {
            ["items", "models", "list", "records"]
                .iter()
                .find_map(|key| value.get(*key).and_then(Value::as_array))
        })
        .or_else(|| value.get("data").and_then(Value::as_array))
        .or_else(|| {
            value.get("data").and_then(|data| {
                ["items", "models", "list", "records"]
                    .iter()
                    .find_map(|key| data.get(*key).and_then(Value::as_array))
            })
        })
        .cloned()
        .unwrap_or_default();
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for item in list.iter().filter(|item| item.is_object()) {
        let id = first_str(item, &["name", "model", "modelId", "id", "uniqueId"]);
        if id.is_empty() || !seen.insert(id.to_ascii_lowercase()) {
            continue;
        }
        if let Some(buy_types) = item.get("buyTypes").and_then(Value::as_array) {
            if !buy_types.iter().any(|kind| kind.as_str() == Some("BY_CREDIT")) {
                continue;
            }
        }
        if !live_item_is_chat(item, &id) {
            continue;
        }
        let name = first_str(item, &["displayName", "name"]);
        let context_length = number_of(item, &["contextLength", "context_length"])
            .filter(|value| *value > 0.0)
            .map(|value| value as u64);
        let max_output = number_of(item, &["maxTokens", "maxCompletionTokens", "max_output_tokens"])
            .filter(|value| *value > 0.0)
            .map(|value| value as u64);
        let supports_images = live_item_supports_images(item);
        let supports_reasoning = live_item_supports_thinking(item)
            && id.to_ascii_lowercase().starts_with("deepseek");
        let mut model = json!({
            "id": id,
            "name": if name.is_empty() { id.clone() } else { name },
            "provider": first_str(item, &["provider", "vendor", "brand"]),
            "supportsImages": supports_images,
            "supportsReasoning": supports_reasoning,
        });
        if let Some(limit) = context_length {
            model["maxInputTokens"] = json!(limit);
        }
        if let Some(limit) = max_output {
            model["maxOutputTokens"] = json!(limit);
        }
        if supports_reasoning {
            model["reasoning"] = deepseek_reasoning_spec();
        }
        out.push(model);
    }
    out
}

/// 模型市场条目声明了思考参数（`enable_thinking` / `thinking_budget`）就算支持思考控制。
fn live_item_supports_thinking(item: &Value) -> bool {
    item.get("supportedParametersDefaultValue")
        .and_then(Value::as_object)
        .map(|params| params.contains_key("enable_thinking") || params.contains_key("thinking_budget"))
        .unwrap_or(false)
}

/// DeepSeek V4.1 系列支持 low / high / max 三档思考强度，默认 high（思考很久）。
/// 这里把默认档位调成 low 让日常对话更快，同时保留 high / max 供 WorkBuddy 里切换；
/// 不开放「关闭思考」，避免不支持的参数组合被上游拒收。
fn deepseek_reasoning_spec() -> Value {
    json!({
        "canDisableThinking": false,
        "defaultEffort": "low",
        "supportedEfforts": ["low", "high", "max"]
    })
}

/// 快照里该模型应写入的 `reasoning` 配置：优先用快照显式声明的能力；
/// 1.11.2 及更早版本拉到的旧快照没有该字段时，DeepSeek 系列按支持思考处理，
/// 这样旧快照也能在升级后把思考档位配置补进已有条目。
fn model_reasoning_of(item: Option<&Value>, id: &str) -> Option<Value> {
    let item = item?;
    let supported = item
        .get("supportsReasoning")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| id.to_ascii_lowercase().starts_with("deepseek"));
    if !supported {
        return None;
    }
    Some(
        item.get("reasoning")
            .cloned()
            .unwrap_or_else(deepseek_reasoning_spec),
    )
}

/// 模型市场清单里的图片输入能力：优先看 `tagList` 的 INPUT_TYPE（有就只看它），
/// 没有再看 `typeList` 是否含 VISUAL_UNDERSTANDING。
fn live_item_supports_images(item: &Value) -> bool {
    if let Some(tags) = item.get("tagList").and_then(Value::as_array) {
        let inputs: Vec<&str> = tags
            .iter()
            .filter(|tag| tag.get("type").and_then(Value::as_str) == Some("INPUT_TYPE"))
            .filter_map(|tag| tag.get("key").and_then(Value::as_str))
            .collect();
        if !inputs.is_empty() {
            return inputs.contains(&"IMAGE");
        }
    }
    item.get("typeList")
        .and_then(Value::as_array)
        .map(|types| types.iter().any(|kind| kind.as_str() == Some("VISUAL_UNDERSTANDING")))
        .unwrap_or(false)
}

/// 模型市场条目能不能当对话模型用：优先看 `tagList` 里的 OUTPUT_TYPE
/// （TEXT / IMAGE / ...），没有再看 `typeList`，最后退回按名字排除。
fn live_item_is_chat(item: &Value, id: &str) -> bool {
    if let Some(tags) = item.get("tagList").and_then(Value::as_array) {
        let outputs: Vec<&str> = tags
            .iter()
            .filter(|tag| tag.get("type").and_then(Value::as_str) == Some("OUTPUT_TYPE"))
            .filter_map(|tag| tag.get("key").and_then(Value::as_str))
            .collect();
        if !outputs.is_empty() {
            return outputs.contains(&"TEXT") && !outputs.iter().any(|key| *key != "TEXT");
        }
    }
    if let Some(types) = item.get("typeList").and_then(Value::as_array) {
        let has_type = |wanted: &str| types.iter().any(|kind| kind.as_str() == Some(wanted));
        if has_type("IMAGE_GENERATE") || has_type("VIDEO_GENERATE") || has_type("AUDIO_GENERATE") {
            return false;
        }
        if has_type("TEXT_GENERATE") || has_type("CODE_GENERATE") || has_type("VISUAL_UNDERSTANDING") {
            return true;
        }
    }
    is_chat_model(id)
}

fn model_view(
    id: &str,
    name: &str,
    vendor: &str,
    multiplier_text: &str,
    multiplier: Option<f64>,
    scene: &str,
    source: &str,
    configured: bool,
) -> Value {
    json!({
        "id": id,
        "name": if name.is_empty() { id } else { name },
        "vendor": vendor,
        "multiplierText": multiplier_text,
        "multiplier": multiplier,
        "scene": scene,
        "source": source,
        "configured": configured,
    })
}

/// 面板上的模型清单：当前账号的实时模型清单优先（控制台返回了就用它），
/// 拿不到时退回内置的文档快照；倍率与适用场景按 id 从文档表里合并进来。
fn catalog_view(store: &Store, configured: &[String]) -> Vec<Value> {
    let configured_set: HashSet<String> = configured.iter().map(|id| id.to_ascii_lowercase()).collect();
    let live: Vec<Value> = store
        .accounts
        .iter()
        .find(|account| account.id == store.active)
        .and_then(|account| account.snapshot.as_ref())
        .and_then(|snapshot| snapshot.get("models"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut out: Vec<Value> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    if live.is_empty() {
        for entry in DOC_MODELS.iter().filter(|model| model.chat) {
            if seen.insert(entry.id.to_ascii_lowercase()) {
                out.push(model_view(
                    entry.id,
                    entry.id,
                    entry.vendor,
                    entry.multiplier_text,
                    entry.multiplier,
                    entry.scene,
                    "docs",
                    configured_set.contains(&entry.id.to_ascii_lowercase()),
                ));
            }
        }
    } else {
        for item in live {
            let id = item.get("id").and_then(Value::as_str).unwrap_or("").trim().to_string();
            if id.is_empty() || !seen.insert(id.to_ascii_lowercase()) || !is_chat_model(&id) {
                continue;
            }
            let name = item.get("name").and_then(Value::as_str).unwrap_or("");
            let doc = doc_model(&id);
            let vendor = doc
                .map(|entry| entry.vendor)
                .filter(|value| !value.is_empty())
                .or_else(|| item.get("provider").and_then(Value::as_str).filter(|value| !value.is_empty()))
                .unwrap_or("MaaS")
                .to_string();
            let mut view = model_view(
                &id,
                name,
                &vendor,
                doc.map(|entry| entry.multiplier_text).unwrap_or(""),
                doc.and_then(|entry| entry.multiplier),
                doc.map(|entry| entry.scene).unwrap_or(""),
                "live",
                configured_set.contains(&id.to_ascii_lowercase()),
            );
            if let Some(limit) = item.get("maxInputTokens") {
                view["maxInputTokens"] = limit.clone();
            }
            if let Some(limit) = item.get("maxOutputTokens") {
                view["maxOutputTokens"] = limit.clone();
            }
            if let Some(image) = item.get("supportsImages") {
                view["supportsImages"] = image.clone();
            }
            if let Some(reasoning) = item.get("supportsReasoning") {
                view["supportsReasoning"] = reasoning.clone();
            }
            if let Some(config) = item.get("reasoning") {
                view["reasoning"] = config.clone();
            }
            out.push(view);
        }
    }

    // 有倍率的排前面（按倍率升序），没公布倍率的按名字排后面。
    out.sort_by(|a, b| {
        let ma = a.get("multiplier").and_then(Value::as_f64);
        let mb = b.get("multiplier").and_then(Value::as_f64);
        match (ma, mb) {
            (Some(x), Some(y)) => x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        }
        .then_with(|| {
            let na = a.get("id").and_then(Value::as_str).unwrap_or("");
            let nb = b.get("id").and_then(Value::as_str).unwrap_or("");
            na.cmp(nb)
        })
    });
    out
}

// ---------------------------------------------------------------------------
// 配置到 WorkBuddy（models.json）
// ---------------------------------------------------------------------------

fn active_account(store: &Store) -> Option<&Account> {
    store
        .accounts
        .iter()
        .find(|account| account.id == store.active)
        .or_else(|| store.accounts.first())
}

fn result_of(store: &Store, ok: bool, message: impl Into<String>) -> Value {
    json!({ "ok": ok, "message": message.into(), "state": state_of(store) })
}

/// 把一串模型 id 补成写进 `models.json` 的完整规格：展示名、上下文/输出上限、
/// 图片输入能力都从当前目录（实时清单快照）里取，找不到就只用 id 本身。
fn specs_for(store: &Store, ids: &[String]) -> Vec<crate::models::ChannelSpec> {
    let configured: Vec<String> = ids.to_vec();
    let catalog = catalog_view(store, &configured);
    ids.iter()
        .map(|id| {
            let item = catalog.iter().find(|item| {
                item.get("id")
                    .and_then(Value::as_str)
                    .map(|value| value.eq_ignore_ascii_case(id))
                    .unwrap_or(false)
            });
            let name = item
                .and_then(|item| item.get("name").and_then(Value::as_str))
                .filter(|value| !value.is_empty())
                .unwrap_or(id.as_str())
                .to_string();
            let limit = |key: &str| {
                item.and_then(|item| item.get(key))
                    .and_then(Value::as_u64)
                    .filter(|value| *value > 0)
            };
            let reasoning = model_reasoning_of(item, id);
            crate::models::ChannelSpec {
                id: id.clone(),
                name,
                max_input_tokens: limit("maxInputTokens"),
                max_output_tokens: limit("maxOutputTokens"),
                supports_images: item
                    .and_then(|item| item.get("supportsImages"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                supports_reasoning: reasoning.is_some(),
                reasoning,
            }
        })
        .collect()
}

/// 把「已配置模型集合」按当前账号的 API Key 重写进 models.json。
/// 空集合 = 摘掉全部 maas 条目。
fn inject_ids(store: &Store, ids: &[String]) -> Result<usize, String> {
    if ids.is_empty() {
        return Ok(crate::models::remove_channel(OWNER));
    }
    let key = active_account(store).map(|account| account.api_key.clone()).unwrap_or_default();
    if key.is_empty() {
        return Err("当前账号还没有保存 API Key。".to_string());
    }
    let specs = specs_for(store, ids);
    // 不写 `maas/` 前缀：WorkBuddy 会把条目 id 原样当作请求体的 `model`，
    // 而 MaaS 只认裸模型名，带前缀会回 403 `Model not allowed`。
    crate::models::inject_channel_plain(OWNER, VENDOR, CHAT_URL, &key, &specs)
}

/// 保存（或清除）某个账号的 API Key。
/// 改的是当前账号时，WorkBuddy 里已配置的 MaaS 条目会跟着用新 Key 重写；
/// 清空 Key 则顺手把 MaaS 条目摘掉（不再保留旧 Key 的副本）。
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
            format!("已清除 API Key，并从 WorkBuddy 移除 {removed} 个 MaaS 模型条目。"),
        );
    }
    if configured.is_empty() {
        return result_of(&store, true, "API Key 已保存（只存在本机 0600 文件里）。");
    }
    match inject_ids(&store, &configured) {
        Ok(count) => result_of(
            &store,
            true,
            format!("API Key 已保存，并用新 Key 更新了 WorkBuddy 里的 {count} 个 MaaS 模型条目。"),
        ),
        Err(error) => result_of(&store, false, format!("API Key 已保存，但更新 WorkBuddy 模型条目失败：{error}")),
    }
}

/// 点某个模型的「配置 / 移除」：只增删这一个，其余已配置模型原样保留。
pub fn config_model(model_id: &str, enabled: bool) -> Value {
    let store = load_store();
    let id = model_id.trim();
    if id.is_empty() || id.contains('/') || id.chars().any(|c| c.is_whitespace()) {
        return result_of(&store, false, "模型 id 不合法。");
    }
    let mut ids: Vec<String> = crate::models::channel_models(OWNER);
    let position = ids.iter().position(|item| item.eq_ignore_ascii_case(id));
    let key = active_account(&store).map(|account| account.api_key.clone()).unwrap_or_default();

    if enabled {
        let catalog = catalog_view(&store, &ids);
        let known = catalog
            .iter()
            .any(|item| item.get("id").and_then(Value::as_str).map(|value| value.eq_ignore_ascii_case(id)).unwrap_or(false));
        if !known {
            return result_of(&store, false, format!("当前模型清单里没有「{id}」，先点右上角「刷新」。"));
        }
        if key.is_empty() {
            return result_of(&store, false, "当前账号还没保存 API Key：先在上方「API Key」粘贴保存，再点配置。");
        }
        if position.is_none() {
            ids.push(id.to_string());
        }
    } else if let Some(index) = position {
        ids.remove(index);
    } else {
        return result_of(&store, true, "这个模型本来就没有配置到 WorkBuddy。");
    }

    let display = {
        let catalog = catalog_view(&store, &ids);
        catalog
            .iter()
            .find(|item| item.get("id").and_then(Value::as_str).map(|value| value.eq_ignore_ascii_case(id)).unwrap_or(false))
            .and_then(|item| item.get("name").and_then(Value::as_str))
            .unwrap_or(id)
            .to_string()
    };
    match inject_ids(&store, &ids) {
        Ok(_) if enabled && !crate::models::channel_models(OWNER).iter().any(|item| item == id) => result_of(
            &store,
            false,
            format!("WorkBuddy 里已有同名自定义模型「{id}」，为避免冲突没有写入；请先在 WorkBuddy 里删除或改名那个模型。"),
        ),
        Ok(_) if enabled => result_of(
            &store,
            true,
            format!("已把「{display}」配置到 WorkBuddy（模型 id：{id}）。重启 WorkBuddy 后在模型列表里可见。"),
        ),
        Ok(_) if ids.is_empty() => result_of(&store, true, format!("已把「{display}」从 WorkBuddy 移除，MaaS 条目已清空。")),
        Ok(_) => result_of(&store, true, format!("已把「{display}」从 WorkBuddy 移除。")),
        Err(error) => result_of(&store, false, error),
    }
}

/// 一键把当前清单里的全部对话模型配置到 WorkBuddy（用当前账号保存的 API Key）。
pub fn config_all() -> Value {
    let store = load_store();
    let key = active_account(&store).map(|account| account.api_key.clone()).unwrap_or_default();
    if key.is_empty() {
        return result_of(&store, false, "当前账号还没保存 API Key：先在上方「API Key」粘贴保存，再一键配置。");
    }
    let configured = crate::models::channel_models(OWNER);
    let catalog = catalog_view(&store, &configured);
    let ids: Vec<String> = catalog
        .iter()
        .filter_map(|item| item.get("id").and_then(Value::as_str).map(str::to_string))
        .collect();
    if ids.is_empty() {
        return result_of(&store, false, "模型清单是空的，点右上角「刷新」后再试。");
    }
    match inject_ids(&store, &ids) {
        Ok(count) => {
            let skipped = ids.len().saturating_sub(count);
            let tail = if skipped > 0 {
                format!("；另有 {skipped} 个与已有自定义模型同名，为避免冲突已跳过")
            } else {
                String::new()
            };
            result_of(
                &store,
                true,
                format!("已把 {count} 个 MaaS 模型配置到 WorkBuddy（全部使用当前账号保存的 API Key）{tail}。重启 WorkBuddy 后可见。"),
            )
        }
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
        reqwest::Client::builder()
            // 走系统代理会绕到国外出口，国内域名的控制台接口直连更稳。
            .no_proxy()
            .timeout(Duration::from_secs(25))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

async fn get_with_cookie(cookies: &str, path: &str) -> Result<Value, ApiError> {
    get_with_cookie_timeout(cookies, path, Duration::from_secs(25)).await
}

async fn get_with_cookie_timeout(cookies: &str, path: &str, timeout: Duration) -> Result<Value, ApiError> {
    get_full(cookies, path, timeout).await.map(|(value, _)| value)
}

/// 发一个 GET，并顺带把响应里的 `Set-Cookie` 原样带回来（服务端若滑动续期
/// `authorization`，调用方可以合并回账号 cookie）。
async fn get_full(cookies: &str, path: &str, timeout: Duration) -> Result<(Value, Vec<String>), ApiError> {
    let response = client()
        .get(format!("{BASE}{path}"))
        .timeout(timeout)
        .header("Cookie", cookies)
        .header("Accept", "application/json, text/plain, */*")
        .header("Accept-Language", "zh-CN")
        .header("Referer", CONSOLE_URL)
        .header("Origin", BASE)
        .header("User-Agent", USER_AGENT)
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
            if status == 401 || status == 403 {
                return Err(ApiError::Unauthorized);
            }
            let preview: String = text.chars().take(120).collect();
            return Err(ApiError::Failed(format!("响应不是 JSON（HTTP {status}）：{preview}")));
        }
    };
    if let Some(error) = error_of(status, &value) {
        return Err(error);
    }
    let data = match value.get("data") {
        Some(data) => data.clone(),
        None => value,
    };
    Ok((data, set_cookies))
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

async fn fetch_snapshot(account: &Account) -> Result<(Value, String), ApiError> {
    let tenant = if account.tenant_id.is_empty() {
        account.uid.as_str()
    } else {
        account.tenant_id.as_str()
    };
    let tenant_segment = encode_segment(tenant);

    let mut warnings: Vec<String> = Vec::new();
    let overview_path = format!("/api/v1/tenants/{tenant_segment}/credit/plan/overview");
    let packages_path = format!("/api/v1/tenants/{tenant_segment}/credit/plan/packages");

    // 四个接口并发跑：模型市场清单偶发慢响应，不能让它拖住额度总览。
    let timeout = Duration::from_secs(25);
    let (overview_result, packages_result, referral_result, models_result) = tokio::join!(
        get_full(&account.cookies, &overview_path, timeout),
        get_full(&account.cookies, &packages_path, timeout),
        get_full(&account.cookies, "/api/v1/referral/summary", timeout),
        fetch_live_models(&account.cookies),
    );

    // 额度总览是主数据：失败（尤其是登录态失效）直接往上抛。
    let (overview_value, mut set_cookies) = overview_result?;

    let packages = match packages_result {
        Ok((value, extra)) => {
            set_cookies.extend(extra);
            packages_of(&value)
        }
        Err(ApiError::Unauthorized) => return Err(ApiError::Unauthorized),
        Err(ApiError::Failed(message)) => {
            warnings.push(format!("套餐包读取失败：{message}"));
            Vec::new()
        }
    };

    let referral = match referral_result {
        Ok((value, extra)) => {
            set_cookies.extend(extra);
            referral_of(&value)
        }
        Err(ApiError::Unauthorized) => {
            warnings.push("邀请信息读取失败：登录态无权限".to_string());
            Value::Null
        }
        Err(ApiError::Failed(message)) => {
            warnings.push(format!("邀请信息读取失败：{message}"));
            Value::Null
        }
    };

    // 模型清单只是锦上添花：拿不到就退回内置的文档快照（或上一次成功的清单），不影响额度与邀请。
    let models = match models_result {
        Ok(models) => models,
        Err(message) => {
            warnings.push(format!("模型清单读取失败：{message}"));
            Vec::new()
        }
    };

    let merged_cookies = merge_set_cookies(&account.cookies, &set_cookies);
    let snapshot = json!({
        "fetchedAt": crate::paths::now_ms(),
        "overview": overview_of(&overview_value),
        "packages": packages,
        "referral": referral,
        "models": models,
        "warnings": warnings,
    });
    Ok((snapshot, merged_cookies))
}

/// 拉模型市场的公开清单。
/// 这个接口偶发「headers 已回 200、响应体却迟迟不来」（实测约一半请求会这样卡到超时），
/// 所以每次请求只等 6 秒、失败重试 4 次；全失败返回错误字符串，由调用方降级。
async fn fetch_live_models(cookies: &str) -> Result<Vec<Value>, String> {
    const PATH: &str = "/api/v1/model-service/public/page-list?page=1&pageSize=1000&includeGrantInvocationModels=true";
    let mut last_error = String::new();
    for _ in 0..4 {
        match get_with_cookie_timeout(cookies, PATH, Duration::from_secs(6)).await {
            Ok(value) => return Ok(live_models_of(&value)),
            Err(ApiError::Unauthorized) => return Err("登录态无权限".to_string()),
            Err(ApiError::Failed(message)) => last_error = message,
        }
    }
    Err(last_error)
}

// ---------------------------------------------------------------------------
// 刷新 / 切换 / 删除
// ---------------------------------------------------------------------------

/// 拉取指定账号（缺省为当前账号）的额度与邀请信息。网络失败不清掉上次成功的快照。
/// 登录态过期（403）时，若保存了 SSO cookie jar 且有应用句柄，会先尝试隐藏窗口静默续期再重拉一次。
pub async fn refresh(app: Option<&AppHandle>, account_id: Option<&str>) -> Value {
    let initial = load_store();
    let target = match account_id {
        Some(id) if !id.is_empty() => id.to_string(),
        _ => initial.active.clone(),
    };
    if target.is_empty() {
        return state_of(&initial);
    }
    let Some(mut account) = initial.accounts.iter().find(|a| a.id == target).cloned() else {
        return state_of(&initial);
    };

    let mut outcome = fetch_snapshot(&account).await;
    let mut renewed = false;
    if matches!(&outcome, Err(ApiError::Unauthorized)) {
        if let Some(app) = app {
            if try_silent_relogin(app, &account).await {
                renewed = true;
                // 静默续期会自己写 store（新 cookie / jar），重新读一份再拉数据。
                let latest = load_store();
                if let Some(fresh) = latest.accounts.iter().find(|a| a.id == target).cloned() {
                    account = fresh;
                    outcome = fetch_snapshot(&account).await;
                }
            }
        }
    }

    let mut store = load_store();
    let now = crate::paths::now_ms();
    match outcome {
        Ok((mut snapshot, merged_cookies)) => {
            // 模型清单拉取失败时沿用上一次成功的清单，别把模型区清空退回文档快照。
            let fresh_empty = snapshot
                .get("models")
                .and_then(Value::as_array)
                .map(|list| list.is_empty())
                .unwrap_or(true);
            if fresh_empty {
                let previous = store
                    .accounts
                    .iter()
                    .find(|a| a.id == target)
                    .and_then(|a| a.snapshot.as_ref())
                    .and_then(|old| old.get("models"))
                    .filter(|old| old.as_array().map(|list| !list.is_empty()).unwrap_or(false))
                    .cloned();
                if let Some(previous) = previous {
                    snapshot["models"] = previous;
                }
            }
            if let Some(slot) = store.accounts.iter_mut().find(|a| a.id == target) {
                slot.snapshot = Some(snapshot);
                // 服务端若在响应里续期/更新了 cookie（Set-Cookie），合并回账号文件。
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
                slot.error = if renewed {
                    "自动续期后登录态仍无效，请重新登录".into()
                } else {
                    "登录态已过期，请重新登录".into()
                };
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
    // 刷新拿到新快照后（上下文 / 图片 / 思考档位元数据可能刚补齐），立即把旧条目同步一次。
    migrate_legacy_entries(&store);
    state_of(&store)
}

pub fn switch_account(account_id: &str) -> Result<Value, String> {
    let mut store = load_store();
    if !store.accounts.iter().any(|a| a.id == account_id) {
        return Err("账号不存在".to_string());
    }
    store.active = account_id.to_string();
    save_store(&store)?;
    // WorkBuddy 里已配置的 MaaS 条目跟着当前账号的 Key 走：新账号存了 Key 就重写一遍；
    // 没存 Key 则保持原样（面板会提示当前账号未保存 Key）。
    let configured = crate::models::channel_models(OWNER);
    let key = active_account(&store).map(|a| a.api_key.clone()).unwrap_or_default();
    if !configured.is_empty() && !key.is_empty() {
        let _ = inject_ids(&store, &configured);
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
    // 下一个账号有 Key 就换成它的，没有就把 maas 条目整批摘掉。
    if was_active {
        let configured = crate::models::channel_models(OWNER);
        if !configured.is_empty() {
            let key = active_account(&store).map(|a| a.api_key.clone()).unwrap_or_default();
            if key.is_empty() {
                crate::models::remove_channel(OWNER);
            } else {
                let _ = inject_ids(&store, &configured);
            }
        }
    }
    state_of(&store)
}

// ---------------------------------------------------------------------------
// 登录（应用内 WebView）
// ---------------------------------------------------------------------------

/// 用户刚登录完就把登录窗口关掉时置真：`poll_login` 下一轮会按「已登录」而不是
/// 「已取消」返回，避免用户顺手关窗后界面提示「未保存账号」。
static LOGIN_SAVED_ON_CLOSE: AtomicBool = AtomicBool::new(false);

/// 打开应用内登录窗口，打开控制台的 Token Plan for Agent 页面。
/// 未登录时控制台 SPA 会自己跳到蚂蚁云 SSO 登录页。
pub fn open_login(app: &AppHandle) -> Result<Value, String> {
    LOGIN_SAVED_ON_CLOSE.store(false, Ordering::SeqCst);
    if let Some(window) = app.get_webview_window(LOGIN_WINDOW) {
        // destroy 而不是 close：close 会走 CloseRequested，窗口可能只是被隐藏，
        // 同 label 再次创建也会失败。
        let _ = window.destroy();
    }
    let url: tauri::Url = CONSOLE_URL
        .parse()
        .map_err(|error| format!("登录地址无效：{error}"))?;
    WebviewWindowBuilder::new(app, LOGIN_WINDOW, WebviewUrl::External(url))
        .title("登录蚂蚁数科 MaaS")
        .inner_size(1120.0, 790.0)
        .center()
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

/// 从登录窗口的 cookie store 里挑出 antdigital.com 域的 cookie，拼成请求头。
/// 不能只用 `cookies_for_url`：wry 按 `domain == url.domain()` 精确比较，
/// 而 `.antdigital.com`（带前导点）的域 cookie 会被它漏掉。
fn cookie_header_of(cookies: &[tauri::webview::Cookie<'static>]) -> String {
    cookies
        .iter()
        .filter(|cookie| is_antdigital_domain(cookie.domain().unwrap_or("")))
        .filter(|cookie| !cookie.name().is_empty() && !cookie.value().is_empty())
        .map(|cookie| format!("{}={}", cookie.name(), cookie.value()))
        .collect::<Vec<_>>()
        .join("; ")
}

fn is_alipay_domain(domain: &str) -> bool {
    let normalized = domain.trim_start_matches('.').to_ascii_lowercase();
    ["alipay.com", "alipay.cn", "antgroup.com"]
        .iter()
        .any(|base| normalized == *base || normalized.ends_with(&format!(".{base}")))
}

/// 需要存进 cookie jar 的域：控制台自身 + 蚂蚁云 SSO（支付宝域）。
fn is_sso_domain(domain: &str) -> bool {
    is_antdigital_domain(domain) || is_alipay_domain(domain)
}

/// 把窗口的完整 cookie jar（只留 antdigital / alipay 域）序列化成 JSON 数组。
/// 静默续期时再按字段重建后 `set_cookie` 回隐藏窗口。
fn saved_jar_of(cookies: &[tauri::webview::Cookie<'static>]) -> String {
    let now_seconds = crate::paths::now_ms() / 1000;
    let entries: Vec<Value> = cookies
        .iter()
        .filter(|cookie| !cookie.name().is_empty() && !cookie.value().is_empty())
        .filter(|cookie| is_sso_domain(cookie.domain().unwrap_or("")))
        .filter(|cookie| cookie.expires_datetime().map(|dt| dt.unix_timestamp() > now_seconds).unwrap_or(true))
        .map(|cookie| {
            let same_site = match cookie.same_site() {
                Some(tauri::webview::cookie::SameSite::Lax) => "lax",
                Some(tauri::webview::cookie::SameSite::Strict) => "strict",
                Some(tauri::webview::cookie::SameSite::None) => "none",
                None => "",
            };
            json!({
                "name": cookie.name(),
                "value": cookie.value(),
                "domain": cookie.domain().unwrap_or(""),
                "path": cookie.path().unwrap_or("/"),
                "secure": cookie.secure().unwrap_or(false),
                "httpOnly": cookie.http_only().unwrap_or(false),
                "sameSite": same_site,
                "expires": cookie.expires_datetime().map(|dt| dt.unix_timestamp()),
            })
        })
        .collect();
    Value::Array(entries).to_string()
}

/// 按 JSON 数组里的字段重建一个可写回 WebView 的 cookie；字段不全就跳过。
fn restored_cookie(entry: &Value) -> Option<tauri::webview::Cookie<'static>> {
    let name = entry.get("name").and_then(Value::as_str)?;
    let value = entry.get("value").and_then(Value::as_str)?;
    let domain = entry.get("domain").and_then(Value::as_str)?;
    if name.is_empty() || domain.is_empty() {
        return None;
    }
    let path = entry
        .get("path")
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
        .unwrap_or("/");
    // cookie crate 的 `domain()` 会剥掉一个前导点，而 wry 写回 WKWebView 时又直接用它当
    // NSHTTPCookieDomain；只传 “alipay.com” 会被当成 host-only（不会发给 auth.cloud.alipay.com）。
    // 这里多垫一个点：内部存 “..alipay.com”，wry 拿到的就是 “.alipay.com”（域 cookie）。
    let dot_domain = format!("..{}", domain.trim_start_matches('.'));
    let mut builder = tauri::webview::cookie::Cookie::build((name.to_string(), value.to_string()))
        .domain(dot_domain)
        .path(path.to_string())
        .secure(entry.get("secure").and_then(Value::as_bool).unwrap_or(false))
        .http_only(entry.get("httpOnly").and_then(Value::as_bool).unwrap_or(false));
    match entry.get("sameSite").and_then(Value::as_str).unwrap_or("") {
        "lax" => builder = builder.same_site(tauri::webview::cookie::SameSite::Lax),
        "strict" => builder = builder.same_site(tauri::webview::cookie::SameSite::Strict),
        "none" => builder = builder.same_site(tauri::webview::cookie::SameSite::None),
        _ => {}
    }
    if let Some(seconds) = entry.get("expires").and_then(Value::as_i64) {
        if let Ok(datetime) = tauri::webview::cookie::time::OffsetDateTime::from_unix_timestamp(seconds) {
            builder = builder.expires(tauri::webview::cookie::Expiration::DateTime(datetime));
        }
    }
    Some(builder.build())
}

/// 把当前 `Cookie` 请求头里的值覆盖到保存的 jar 上（同名覆盖；jar 里没有的补一条
/// `maas.antdigital.com` 主机 cookie），保证 HTTP 侧拿到的最新值也会被注回窗口。
fn jar_with_header(jar_json: &str, header: &str) -> Vec<Value> {
    let parsed: Vec<Value> = serde_json::from_str::<Value>(jar_json)
        .ok()
        .and_then(|value| value.as_array().cloned())
        .unwrap_or_default();
    let mut entries: Vec<Value> = parsed
        .into_iter()
        .filter(|entry| {
            entry
                .get("domain")
                .and_then(Value::as_str)
                .map(is_sso_domain)
                .unwrap_or(false)
        })
        .collect();
    for part in header.split(';') {
        let Some((name, value)) = part.trim().split_once('=') else {
            continue;
        };
        let name = name.trim();
        let value = value.trim();
        if name.is_empty() || value.is_empty() {
            continue;
        }
        // 同名 cookie 可能同时存在于多个域；优先改 antdigital 域名下那条。
        let position = entries.iter().position(|entry| {
            entry.get("name").and_then(Value::as_str) == Some(name)
                && entry
                    .get("domain")
                    .and_then(Value::as_str)
                    .map(is_antdigital_domain)
                    .unwrap_or(false)
        });
        match position {
            Some(index) => entries[index]["value"] = json!(value),
            None => entries.push(json!({
                "name": name,
                "value": value,
                "domain": "maas.antdigital.com",
                "path": "/",
                "secure": true,
                "httpOnly": true,
                "sameSite": "",
                "expires": null,
            })),
        }
    }
    entries
}

/// 从窗口 cookie 列表同时拿到「请求头」和「完整 jar」。
fn capture_cookies(cookies: &[tauri::webview::Cookie<'static>]) -> (String, String) {
    (cookie_header_of(cookies), saved_jar_of(cookies))
}

/// 把 userInfo 与 cookie 写进账号 store（新增或更新），并把该账号设为当前账号。
fn persist_login(user_info: &Value, cookies: String, sso_cookies: String) -> Result<String, String> {
    let (uid, tenant_id, name, login_name, email) = identity_of(user_info);
    let id = if uid.is_empty() { tenant_id.clone() } else { uid.clone() };
    if id.is_empty() {
        return Err("userInfo 缺少账号标识".to_string());
    }

    let mut store = load_store();
    let now = crate::paths::now_ms();
    match store.accounts.iter_mut().find(|a| a.id == id) {
        Some(slot) => {
            slot.cookies = cookies;
            if !sso_cookies.is_empty() {
                slot.sso_cookies = sso_cookies;
            }
            slot.uid = uid;
            slot.tenant_id = tenant_id;
            if !name.is_empty() {
                slot.name = name;
            }
            if !login_name.is_empty() {
                slot.login_name = login_name;
            }
            if !email.is_empty() {
                slot.email = email;
            }
            slot.saved_at = now;
            slot.status = "ok".into();
            slot.error.clear();
        }
        None => {
            store.accounts.push(Account {
                id: id.clone(),
                uid,
                tenant_id,
                name,
                login_name,
                email,
                cookies,
                sso_cookies,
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
    // 刚登录成功（手动或静默续期）：自动续期的冷却计数清零。
    RELOGIN_ATTEMPTS.store(0, Ordering::SeqCst);
    RELOGIN_LAST_MS.store(0, Ordering::SeqCst);
    save_store(&store)?;
    Ok(id)
}

// ---- 自动续期（隐藏 WebView 重走蚂蚁云 SSO）----------------------------------

static RELOGIN_BUSY: AtomicBool = AtomicBool::new(false);
static RELOGIN_ATTEMPTS: AtomicU32 = AtomicU32::new(0);
static RELOGIN_LAST_MS: AtomicI64 = AtomicI64::new(0);
/// 一次应用运行里最多尝试几次自动续期，避免 SSO 也失效时反复开隐藏窗口。
const RELOGIN_MAX_PER_RUN: u32 = 4;
/// 两次自动续期尝试之间的最短间隔。
const RELOGIN_COOLDOWN_MS: i64 = 3 * 60 * 1000;

/// 登录态过期时，用保存的 cookie jar 开一个隐藏窗口重走蚂蚁云 SSO：
/// 若支付宝侧的 SSO 会话还在，页面会自动跳回控制台并下发新的 `authorization`。
async fn try_silent_relogin(app: &AppHandle, account: &Account) -> bool {
    if account.sso_cookies.trim().is_empty() {
        return false;
    }
    if RELOGIN_ATTEMPTS.load(Ordering::SeqCst) >= RELOGIN_MAX_PER_RUN {
        return false;
    }
    let now = crate::paths::now_ms();
    let last = RELOGIN_LAST_MS.load(Ordering::SeqCst);
    if last != 0 && now - last < RELOGIN_COOLDOWN_MS {
        return false;
    }
    if RELOGIN_BUSY
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return false;
    }
    RELOGIN_ATTEMPTS.fetch_add(1, Ordering::SeqCst);
    RELOGIN_LAST_MS.store(now, Ordering::SeqCst);

    let renewed = silent_relogin_inner(app, account).await;
    RELOGIN_BUSY.store(false, Ordering::SeqCst);
    renewed
}

async fn silent_relogin_inner(app: &AppHandle, account: &Account) -> bool {
    if let Some(previous) = app.get_webview_window(RELOGIN_WINDOW) {
        let _ = previous.destroy();
    }
    let Ok(url) = CONSOLE_URL.parse::<tauri::Url>() else {
        return false;
    };
    let window = match WebviewWindowBuilder::new(app, RELOGIN_WINDOW, WebviewUrl::External(url))
        .title("蚂蚁数科 MaaS 自动续期")
        .inner_size(1120.0, 790.0)
        .visible(false)
        .build()
    {
        Ok(window) => window,
        Err(_) => return false,
    };

    let entries = jar_with_header(&account.sso_cookies, &account.cookies);
    for entry in entries.iter() {
        if let Some(cookie) = restored_cookie(entry) {
            let _ = window.set_cookie(cookie);
        }
    }
    // 带着注入好的 cookie 重新进控制台，让 SPA 自己判断登录态并跳转 SSO。
    if let Ok(url) = CONSOLE_URL.parse::<tauri::Url>() {
        let _ = window.navigate(url);
    }

    for _ in 0..15 {
        tokio::time::sleep(Duration::from_millis(1200)).await;
        let Ok(list) = window.cookies() else {
            continue;
        };
        let (header, jar) = capture_cookies(&list);
        let has_authorization = header
            .split(';')
            .any(|part| part.trim_start().starts_with("authorization="));
        if !has_authorization {
            continue;
        }
        match get_with_cookie_timeout(&header, "/onexapi/common/spi/userInfo", Duration::from_secs(6)).await {
            Ok(user_info) => {
                let saved = persist_login(&user_info, header, jar).is_ok();
                let _ = window.destroy();
                return saved;
            }
            Err(_) => continue,
        }
    }
    let _ = window.destroy();
    false
}

/// 用户手动关闭登录窗口时的最后一搏：读窗口里现成的 cookie 再查一次 userInfo，
/// 已登录就照样保存账号；无论成败随后销毁窗口。
/// 否则「登录完顺手点红叉」会赶在下一次轮询之前把窗口关掉，账号就丢了。
pub async fn finish_login_on_close(app: &AppHandle) {
    let Some(window) = app.get_webview_window(LOGIN_WINDOW) else {
        return;
    };
    let (cookies, jar) = window
        .cookies()
        .map(|list| capture_cookies(&list))
        .unwrap_or_default();
    if !cookies.is_empty() {
        if let Ok(user_info) =
            get_with_cookie_timeout(&cookies, "/onexapi/common/spi/userInfo", Duration::from_secs(6)).await
        {
            if persist_login(&user_info, cookies, jar).is_ok() {
                LOGIN_SAVED_ON_CLOSE.store(true, Ordering::SeqCst);
            }
        }
    }
    let _ = window.destroy();
}

/// 轮询一次登录窗口：还是未登录就 pending；userInfo 成功就保存账号、关窗并返回最新 state。
pub async fn poll_login(app: &AppHandle) -> Value {
    let Some(window) = app.get_webview_window(LOGIN_WINDOW) else {
        // 窗口没了：如果是在关闭前最后一次捕获里保存成功的，按已登录返回。
        if LOGIN_SAVED_ON_CLOSE.swap(false, Ordering::SeqCst) {
            return json!({ "done": true, "status": "ok", "state": state_of(&load_store()) });
        }
        return json!({ "done": true, "status": "cancelled" });
    };
    // 窗口被隐藏（旧版关窗只是 hide）也算用户放弃：销毁后回 cancelled，
    // 否则残留的登录页 cookie 会让轮询永远停在 pending。
    if window.is_visible().ok() == Some(false) {
        let _ = window.destroy();
        return json!({ "done": true, "status": "cancelled" });
    }

    let (cookies, jar) = match window.cookies() {
        Ok(list) => capture_cookies(&list),
        Err(_) => (String::new(), String::new()),
    };
    if cookies.is_empty() {
        return json!({ "done": false, "status": "pending" });
    }

    let user_info = match get_with_cookie(&cookies, "/onexapi/common/spi/userInfo").await {
        Ok(value) => value,
        Err(ApiError::Unauthorized) => return json!({ "done": false, "status": "pending" }),
        // 网络抖动之类的失败不判死，下一次轮询再试。
        Err(ApiError::Failed(message)) => {
            return json!({ "done": false, "status": "pending", "message": message })
        }
    };

    if let Err(error) = persist_login(&user_info, cookies, jar) {
        if error.starts_with("userInfo 缺少账号标识") {
            return json!({ "done": false, "status": "pending", "message": error });
        }
        return json!({ "done": true, "status": "error", "error": error });
    }
    let _ = window.destroy();

    // 登录成功立刻把「已保存账号」的状态交回界面，不在这里等额度/模型接口：
    // 那些请求一慢，关掉登录窗后要等半分钟面板才动，看起来就像没刷新。
    // 额度与模型清单由前端拿到账号后紧接着静默刷新。
    json!({ "done": true, "status": "ok", "state": state_of(&load_store()) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_prefers_name_then_login_name() {
        let info = json!({
            "userId": "u-1", "tenantId": "t-1", "name": "张三",
            "loginName": "zhangsan", "email": "z@example.com"
        });
        let (uid, tenant, name, login, email) = identity_of(&info);
        assert_eq!(uid, "u-1");
        assert_eq!(tenant, "t-1");
        assert_eq!(name, "张三");
        assert_eq!(login, "zhangsan");
        assert_eq!(email, "z@example.com");

        let only_login = json!({ "userId": 42, "loginName": "lisi" });
        let (uid, tenant, name, _, _) = identity_of(&only_login);
        assert_eq!(uid, "42");
        // 没 tenantId 时退回 userId
        assert_eq!(tenant, "42");
        assert_eq!(name, "lisi");
    }

    #[test]
    fn packages_accept_array_or_wrapped_list() {
        let item = json!({
            "instanceUniqueId": "p-1", "packageName": "Free", "packageDisplayName": "体验版",
            "totalCredit": 1000, "remainingCredit": "620", "usedCredit": 380.5,
            "effectiveTime": "2026-12-01", "expireTime": "2026-12-31",
            "status": "ACTIVE", "expireDays": 12, "isCurrentDeducting": true
        });
        let from_array = packages_of(&json!([item]));
        assert_eq!(from_array.len(), 1);
        assert_eq!(from_array[0]["remainingCredit"], 620.0);
        assert_eq!(from_array[0]["packageDisplayName"], "体验版");
        assert_eq!(from_array[0]["isCurrentDeducting"], true);

        let wrapped = packages_of(&json!({ "packages": [item] }));
        assert_eq!(wrapped.len(), 1);
        assert_eq!(wrapped[0]["usedCredit"], 380.5);
        assert!(packages_of(&json!({})).is_empty());
    }

    #[test]
    fn overview_and_referral_fill_defaults() {
        let overview = overview_of(&json!({
            "totalCredit": 5000, "totalRemainingCredit": 3200,
            "totalConsumedCredit": 1800, "monthlyConsumedCredit": 600,
            "nearestExpireDays": 5, "nearestExpirePackageName": "体验版",
            "activePackages": [{ "packageName": "Free", "remainingCredit": 3200, "totalCredit": 5000 }]
        }));
        assert_eq!(overview["totalRemainingCredit"], 3200.0);
        assert_eq!(overview["nearestExpireDays"], 5.0);
        assert_eq!(overview["activePackages"][0]["packageName"], "Free");

        let referral = referral_of(&json!({
            "eligible": true, "referralCode": "AB123", "inviteUrl": "https://maas.antdigital.com/invite/AB123",
            "invitedCount": 2, "earnedCredit": 4000,
            "recentRecords": [{ "friendIdMasked": "208****89" }]
        }));
        assert_eq!(referral["referralCode"], "AB123");
        assert_eq!(referral["earnedCredit"], 4000.0);
        assert_eq!(referral["recentRecords"].as_array().map(Vec::len), Some(1));

        let empty = referral_of(&json!({}));
        assert_eq!(empty["eligible"], false);
        assert_eq!(empty["referralCode"], "");
        assert!(empty["recentRecords"].as_array().unwrap().is_empty());
    }

    #[test]
    fn error_of_distinguishes_unauthorized_from_failure() {
        assert!(matches!(
            error_of(403, &json!({ "success": false, "errorCode": 10002, "errorMsg": "Forbidden" })),
            Some(ApiError::Unauthorized)
        ));
        assert!(matches!(
            error_of(403, &json!({})),
            Some(ApiError::Unauthorized)
        ));
        assert!(matches!(
            error_of(200, &json!({ "success": false, "errorMsg": "参数错误" })),
            Some(ApiError::Failed(message)) if message == "参数错误"
        ));
        assert!(matches!(
            error_of(500, &json!({})),
            Some(ApiError::Failed(message)) if message == "HTTP 500"
        ));
        assert!(error_of(200, &json!({ "success": true, "data": {} })).is_none());
    }

    #[test]
    fn cookie_filter_keeps_only_antdigital_domains() {
        assert!(is_antdigital_domain(".antdigital.com"));
        assert!(is_antdigital_domain("maas.antdigital.com"));
        assert!(is_antdigital_domain("antdigital.com"));
        assert!(!is_antdigital_domain("alipay.com"));
        assert!(!is_antdigital_domain("notantdigital.com"));
        assert!(!is_antdigital_domain(""));
    }

    #[test]
    fn encode_segment_escapes_non_safe_chars() {
        assert_eq!(encode_segment("tenant-1_abc.9"), "tenant-1_abc.9");
        assert_eq!(encode_segment("a/b c"), "a%2Fb%20c");
    }

    #[test]
    fn mask_key_keeps_head_and_tail_only() {
        assert_eq!(mask_key(""), "");
        assert_eq!(mask_key("short"), "•••••");
        assert_eq!(mask_key("sk-dt-1234567890abcd"), "sk-dt-…abcd");
    }

    #[test]
    fn normalize_key_accepts_pasted_forms_and_rejects_spaces() {
        assert_eq!(normalize_key("  sk-dt-abc123  ").unwrap(), "sk-dt-abc123");
        assert_eq!(normalize_key("\"sk-dt-abc123\"").unwrap(), "sk-dt-abc123");
        assert_eq!(normalize_key("Bearer sk-dt-abc123").unwrap(), "sk-dt-abc123");
        assert_eq!(normalize_key("bearer   sk-dt-abc123 ").unwrap(), "sk-dt-abc123");
        assert_eq!(normalize_key("").unwrap(), "");
        assert_eq!(normalize_key("   ").unwrap(), "");
        assert!(normalize_key("sk-dt-abc 123").is_err());
        assert!(normalize_key("sk-dt-abc\n123").is_err());
        // 多字节前缀不能因为切片 panic
        assert_eq!(normalize_key("「sk-dt-abc123」").unwrap(), "sk-dt-abc123");
        assert_eq!(normalize_key("中文sk").unwrap(), "中文sk");
    }

    #[test]
    fn is_chat_model_filters_out_non_text_models() {
        assert!(is_chat_model("qwen3.7-plus"));
        assert!(is_chat_model("kimi-k2.7-code"));
        assert!(is_chat_model("some-brand-new-chat-model"));
        assert!(!is_chat_model("text-embedding-v4"));
        assert!(!is_chat_model("qwen-image-2.0"));
        assert!(!is_chat_model("wan2.7-t2v"));
        assert!(!is_chat_model("qwen3-asr-flash"));
        assert!(!is_chat_model("unknown-embedding-model"));
    }

    #[test]
    fn live_models_use_callable_name_and_keep_only_credit_chat_models() {
        let text_tag = json!([{ "type": "OUTPUT_TYPE", "key": "TEXT", "value": "文本" }]);
        let image_tag = json!([{ "type": "OUTPUT_TYPE", "key": "IMAGE", "value": "图像" }]);
        let items = json!({
            "items": [
                {
                    "uniqueId": "modelservice-1797306432695001537",
                    "name": "deepseek-v4.1-flash-1214",
                    "displayName": "DeepSeek-V4.1-Flash-1214",
                    "provider": "DeepSeek",
                    "buyTypes": ["BY_AMOUNT", "BY_CREDIT"],
                    "typeList": ["VISUAL_UNDERSTANDING", "TEXT_GENERATE", "CODE_GENERATE"],
                    "contextLength": "1000000",
                    "maxTokens": 384000,
                    "supportedParametersDefaultValue": {
                        "enable_thinking": { "enable": false, "defaultValue": null },
                        "thinking_budget": { "enable": false, "defaultValue": null }
                    },
                    "tagList": [
                        { "type": "OUTPUT_TYPE", "key": "TEXT", "value": "文本" },
                        { "type": "INPUT_TYPE", "key": "TEXT", "value": "文本" },
                        { "type": "INPUT_TYPE", "key": "IMAGE", "value": "图像" }
                    ]
                },
                {
                    "uniqueId": "modelservice-image",
                    "name": "minimax-h3-image",
                    "displayName": "MiniMax-H3-Image",
                    "provider": "MiniMax",
                    "buyTypes": ["BY_AMOUNT", "BY_CREDIT"],
                    "typeList": ["VISUAL_UNDERSTANDING", "IMAGE_GENERATE"],
                    "tagList": image_tag
                },
                {
                    "uniqueId": "modelservice-payg-only",
                    "name": "qwen-long",
                    "displayName": "Qwen Long",
                    "provider": "Qwen",
                    "buyTypes": ["BY_AMOUNT"],
                    "typeList": ["TEXT_GENERATE"],
                    "tagList": text_tag
                },
                {
                    "uniqueId": "modelservice-embedding",
                    "name": "text-embedding-v4",
                    "displayName": "Embedding",
                    "provider": "Qwen",
                    "buyTypes": ["BY_CREDIT"],
                    "typeList": ["EMBEDDING"],
                    "tagList": []
                }
            ],
            "total": 4
        });
        let out = live_models_of(&items);
        assert_eq!(out.len(), 1);
        // 写进 models.json 的必须是 name（调用参数），不是 modelservice-... 主键。
        assert_eq!(out[0]["id"], "deepseek-v4.1-flash-1214");
        assert_eq!(out[0]["name"], "DeepSeek-V4.1-Flash-1214");
        assert_eq!(out[0]["provider"], "DeepSeek");
        assert_eq!(out[0]["maxInputTokens"], json!(1_000_000));
        assert_eq!(out[0]["maxOutputTokens"], json!(384_000));
        assert_eq!(out[0]["supportsReasoning"], json!(true));
        assert_eq!(out[0]["reasoning"]["defaultEffort"], json!("low"));
        assert_eq!(out[0]["reasoning"]["supportedEfforts"], json!(["low", "high", "max"]));
        assert_eq!(out[0]["reasoning"]["canDisableThinking"], json!(false));
        assert_eq!(out[0]["supportsImages"], json!(true));

        // 裸数组（旧结构，没有 buyTypes/tagList）也能解析，按名字排除非对话模型。
        let arr = live_models_of(&json!([
            { "uniqueId": "a", "name": "glm-5.4", "displayName": "GLM 5.4", "provider": "Zhipu" },
            { "uniqueId": "b", "name": "qwen-image-2.0", "displayName": "Qwen-Image" }
        ]));
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["id"], "glm-5.4");
        assert_eq!(arr[0]["name"], "GLM 5.4");
        assert!(arr[0].get("maxInputTokens").is_none(), "没声明上下文时不要编一个");
        assert_eq!(arr[0]["supportsImages"], json!(false));
        assert!(live_models_of(&json!({})).is_empty());
    }

    #[test]
    fn catalog_falls_back_to_docs_and_merges_live_models() {
        let mut store = Store { accounts: vec![], active: "a1".into() };
        let docs = catalog_view(&store, &[]);
        assert!(docs.len() >= 20, "文档快照应该覆盖文本与代码模型");
        assert!(docs.iter().all(|m| m["source"] == "docs"));
        // 有倍率的按倍率升序排在最前，第一个应该是 0.2x 的 ling-3.2-air
        assert_eq!(docs[0]["id"], "ling-3.2-air");
        assert_eq!(docs[0]["multiplier"], 0.2);
        let qwen = docs.iter().find(|m| m["id"] == "qwen3.7-plus").unwrap();
        assert_eq!(qwen["multiplier"], 1.0);
        assert_eq!(qwen["multiplierText"], "1x（基准）");

        // 实时清单里的模型：合并文档倍率，非对话模型被过滤，未知模型保留
        store.accounts.push(Account {
            id: "a1".into(),
            snapshot: Some(json!({
                "models": [
                    { "id": "kimi-k2.7-code", "name": "Kimi K2.7 Code", "provider": "MOONSHOT" },
                    { "id": "qwen-image-2.0", "name": "qwen-image-2.0" },
                    { "id": "fresh-model-x", "name": "Fresh X", "provider": "ACME" }
                ]
            })),
            ..Default::default()
        });
        let live = catalog_view(&store, &["kimi-k2.7-code".to_string()]);
        let ids: Vec<&str> = live.iter().map(|m| m["id"].as_str().unwrap()).collect();
        assert_eq!(ids, vec!["kimi-k2.7-code", "fresh-model-x"]);
        assert_eq!(live[0]["multiplier"], 3.35);
        assert_eq!(live[0]["vendor"], "Kimi");
        assert_eq!(live[0]["name"], "Kimi K2.7 Code");
        assert_eq!(live[0]["configured"], true);
        assert_eq!(live[1]["vendor"], "ACME");
        assert_eq!(live[1]["source"], "live");
        assert_eq!(live[1]["configured"], false);
    }

    #[test]
    fn specs_for_carries_context_output_and_image_flags() {
        let mut store = Store { accounts: vec![], active: "a1".into() };
        store.accounts.push(Account {
            id: "a1".into(),
            snapshot: Some(json!({
                "models": [
                    {
                        "id": "deepseek-v4.1-flash-1214",
                        "name": "DeepSeek-V4.1-Flash-1214",
                        "provider": "DeepSeek",
                        "maxInputTokens": 1000000,
                        "maxOutputTokens": 384000,
                        "supportsImages": true,
                        "supportsReasoning": true,
                        "reasoning": {
                            "canDisableThinking": false,
                            "defaultEffort": "low",
                            "supportedEfforts": ["low", "high", "max"]
                        }
                    },
                    { "id": "glm-5.4", "name": "GLM 5.4", "provider": "Zhipu" }
                ]
            })),
            ..Default::default()
        });
        let specs = specs_for(&store, &["deepseek-v4.1-flash-1214".to_string(), "glm-5.4".to_string()]);
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[0].name, "DeepSeek-V4.1-Flash-1214");
        assert_eq!(specs[0].max_input_tokens, Some(1_000_000));
        assert_eq!(specs[0].max_output_tokens, Some(384_000));
        assert!(specs[0].supports_images);
        assert!(specs[0].supports_reasoning);
        assert_eq!(
            specs[0].reasoning,
            Some(json!({
                "canDisableThinking": false,
                "defaultEffort": "low",
                "supportedEfforts": ["low", "high", "max"]
            }))
        );
        assert_eq!(specs[1].max_input_tokens, None);
        assert_eq!(specs[1].max_output_tokens, None);
        assert!(!specs[1].supports_images);
        assert!(!specs[1].supports_reasoning);
        assert!(specs[1].reasoning.is_none());
    }

    #[test]
    fn entry_matches_snapshot_flags_missing_reasoning_config() {
        let mut store = Store { accounts: vec![], active: "a1".into() };
        store.accounts.push(Account {
            id: "a1".into(),
            snapshot: Some(json!({
                "models": [{
                    "id": "deepseek-v4.1-flash-1214",
                    "maxInputTokens": 1000000,
                    "supportsReasoning": true,
                    "reasoning": {
                        "canDisableThinking": false,
                        "defaultEffort": "low",
                        "supportedEfforts": ["low", "high", "max"]
                    }
                }]
            })),
            ..Default::default()
        });
        let bare = json!({
            "id": "deepseek-v4.1-flash-1214",
            "maxInputTokens": 1000000,
            "supportsReasoning": false
        });
        assert!(!entry_matches_snapshot(&store, &bare));
        let ready = json!({
            "id": "deepseek-v4.1-flash-1214",
            "maxInputTokens": 1000000,
            "supportsReasoning": true,
            "reasoning": {
                "canDisableThinking": false,
                "defaultEffort": "low",
                "supportedEfforts": ["low", "high", "max"]
            }
        });
        assert!(entry_matches_snapshot(&store, &ready));
    }

    #[test]
    fn merge_set_cookies_updates_adds_and_deletes() {
        let base = "a=1; authorization=old; b=2";
        let merged = merge_set_cookies(
            base,
            &[
                "authorization=new; Path=/; HttpOnly".to_string(),
                "c=3; Path=/".to_string(),
            ],
        );
        assert_eq!(merged, "a=1; authorization=new; b=2; c=3");
        assert_eq!(merge_set_cookies(base, &[]), base);
        assert_eq!(merge_set_cookies(base, &["a=1; Path=/".to_string()]), base);

        let removed = merge_set_cookies(&merged, &["b=; Max-Age=0".to_string()]);
        assert!(!removed.contains("b="));
        assert!(removed.contains("authorization=new"));
    }

    #[test]
    fn saved_jar_keeps_sso_domains_and_restores_cookie_fields() {
        use tauri::webview::cookie::Cookie;
        let list: Vec<Cookie<'static>> = vec![
            Cookie::build(("authorization", "hmac-x"))
                .domain(".antdigital.com")
                .path("/")
                .secure(true)
                .http_only(true)
                .build(),
            Cookie::build(("ALIPAYJSESSIONID", "sso"))
                .domain(".alipay.com")
                .path("/")
                .secure(true)
                .http_only(true)
                .build(),
            Cookie::build(("track", "no")).domain(".example.com").path("/").build(),
        ];
        let (header, jar) = capture_cookies(&list);
        assert!(header.contains("authorization=hmac-x"));
        assert!(!header.contains("ALIPAYJSESSIONID"));
        let entries: Vec<Value> = serde_json::from_str(&jar).unwrap();
        assert_eq!(entries.len(), 2);
        let restored = restored_cookie(&entries[1]).unwrap();
        assert_eq!(restored.name(), "ALIPAYJSESSIONID");
        // cookie 的 getter 剥一个点，内部是 “..alipay.com” → 给 WKWebView 的是 “.alipay.com”
        assert_eq!(restored.domain(), Some(".alipay.com"));
        assert_eq!(restored.secure(), Some(true));

        let with_header = jar_with_header(&jar, "authorization=fresh; extra=1");
        let auth = with_header.iter().find(|e| e["name"] == "authorization").unwrap();
        assert_eq!(auth["value"], "fresh");
        let extra = with_header.iter().find(|e| e["name"] == "extra").unwrap();
        assert_eq!(extra["domain"], "maas.antdigital.com");
        assert_eq!(with_header.len(), 3);
    }
}
