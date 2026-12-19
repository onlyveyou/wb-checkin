//! 蚂蚁数科 MaaS（Token Plan for Agent）只读面板。
//!
//! 这里**不做反代、不写 models.json、不改 API Key**：WorkBuddy 里仍然用用户自己的
//! API Key 配置。本模块只负责用蚂蚁云账号登录控制台，看套餐用量 / 剩余 Credit，
//! 以及邀请码与邀请链接。
//!
//! 登录走应用内嵌 WebView：打开控制台页面，用户在窗口里完成蚂蚁云 SSO（Ant Cloud
//! IAM），页面在 `maas.antdigital.com` 下发 `authorization` cookie。本进程轮询窗口
//! cookie，用同一份 cookie 调 `/onexapi/common/spi/userInfo` 确认登录成功后落盘。
//!
//! 控制台接口（2026-12 从控制台前端 bundle 核对）：
//!   GET /onexapi/common/spi/userInfo                     → userId / tenantId（未登录 403 + errorCode 10002）
//!   GET /onexapi/common/spi/authUrl                      → 登录页地址（未登录也能调，返回字符串）
//!   GET /api/v1/tenants/{tenantId}/credit/plan/overview  → totalCredit / totalRemainingCredit / totalConsumedCredit /
//!                                                          monthlyConsumedCredit / activePackages / nearestExpire*
//!   GET /api/v1/tenants/{tenantId}/credit/plan/packages  → 套餐包列表数组
//!   GET /api/v1/referral/summary                         → referralCode / inviteUrl / invitedCount / earnedCredit / recentRecords
//!
//! 响应外层统一 `{ success, errorMsg, errorCode, data }`；`success !== false` 时取 `data`。

use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindowBuilder};

/// 控制台域名（API 与页面同源）。
const BASE: &str = "https://maas.antdigital.com";
/// 登录完成后要回到的页面：Token Plan for Agent 的额度总览页。
const CONSOLE_URL: &str = "https://maas.antdigital.com/console/token-plan-agent";
/// 应用内登录窗口的 label（不带进 capabilities.windows，避免远程页面拥有 IPC 权限）。
const LOGIN_WINDOW: &str = "maas-login";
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
        if id.is_empty() || cookies.is_empty() {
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

/// 给前端的账号视图：**绝不包含 cookies**。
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
        "snapshot": account.snapshot.clone().unwrap_or(Value::Null),
    })
}

fn state_of(store: &Store) -> Value {
    json!({
        "accounts": store
            .accounts
            .iter()
            .map(|account| account_view(account, &store.active))
            .collect::<Vec<_>>(),
        "activeId": store.active,
    })
}

pub fn state() -> Value {
    state_of(&load_store())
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
    let response = client()
        .get(format!("{BASE}{path}"))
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
    let text = response.text().await.unwrap_or_default();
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
    Ok(match value.get("data") {
        Some(data) => data.clone(),
        None => value,
    })
}

async fn fetch_snapshot(account: &Account) -> Result<Value, ApiError> {
    let tenant = if account.tenant_id.is_empty() {
        account.uid.as_str()
    } else {
        account.tenant_id.as_str()
    };
    let tenant_segment = encode_segment(tenant);

    // 额度总览是主数据：失败（尤其是登录态失效）直接往上抛。
    let overview_value =
        get_with_cookie(&account.cookies, &format!("/api/v1/tenants/{tenant_segment}/credit/plan/overview"))
            .await?;
    let mut warnings: Vec<String> = Vec::new();

    let packages = match get_with_cookie(
        &account.cookies,
        &format!("/api/v1/tenants/{tenant_segment}/credit/plan/packages"),
    )
    .await
    {
        Ok(value) => packages_of(&value),
        Err(ApiError::Unauthorized) => return Err(ApiError::Unauthorized),
        Err(ApiError::Failed(message)) => {
            warnings.push(format!("套餐包读取失败：{message}"));
            Vec::new()
        }
    };

    let referral = match get_with_cookie(&account.cookies, "/api/v1/referral/summary").await {
        Ok(value) => referral_of(&value),
        Err(ApiError::Unauthorized) => {
            warnings.push("邀请信息读取失败：登录态无权限".to_string());
            Value::Null
        }
        Err(ApiError::Failed(message)) => {
            warnings.push(format!("邀请信息读取失败：{message}"));
            Value::Null
        }
    };

    Ok(json!({
        "fetchedAt": crate::paths::now_ms(),
        "overview": overview_of(&overview_value),
        "packages": packages,
        "referral": referral,
        "warnings": warnings,
    }))
}

// ---------------------------------------------------------------------------
// 刷新 / 切换 / 删除
// ---------------------------------------------------------------------------

/// 拉取指定账号（缺省为当前账号）的额度与邀请信息。网络失败不清掉上次成功的快照。
pub async fn refresh(account_id: Option<&str>) -> Value {
    let mut store = load_store();
    let target = match account_id {
        Some(id) if !id.is_empty() => id.to_string(),
        _ => store.active.clone(),
    };
    if target.is_empty() {
        return state_of(&store);
    }
    let Some(account) = store.accounts.iter().find(|a| a.id == target).cloned() else {
        return state_of(&store);
    };

    let outcome = fetch_snapshot(&account).await;
    let now = crate::paths::now_ms();
    match outcome {
        Ok(snapshot) => {
            if let Some(slot) = store.accounts.iter_mut().find(|a| a.id == target) {
                slot.snapshot = Some(snapshot);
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
    state_of(&store)
}

pub fn switch_account(account_id: &str) -> Result<Value, String> {
    let mut store = load_store();
    if !store.accounts.iter().any(|a| a.id == account_id) {
        return Err("账号不存在".to_string());
    }
    store.active = account_id.to_string();
    save_store(&store)?;
    Ok(state_of(&store))
}

pub fn remove_account(account_id: &str) -> Value {
    let mut store = load_store();
    store.accounts.retain(|a| a.id != account_id);
    if !store.accounts.iter().any(|a| a.id == store.active) {
        store.active = store
            .accounts
            .first()
            .map(|a| a.id.clone())
            .unwrap_or_default();
    }
    let _ = save_store(&store);
    state_of(&store)
}

// ---------------------------------------------------------------------------
// 登录（应用内 WebView）
// ---------------------------------------------------------------------------

/// 打开应用内登录窗口，打开控制台的 Token Plan for Agent 页面。
/// 未登录时控制台 SPA 会自己跳到蚂蚁云 SSO 登录页。
pub fn open_login(app: &AppHandle) -> Result<Value, String> {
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

/// 轮询一次登录窗口：还是未登录就 pending；userInfo 成功就保存账号、关窗并拉一次数据。
pub async fn poll_login(app: &AppHandle) -> Value {
    let Some(window) = app.get_webview_window(LOGIN_WINDOW) else {
        return json!({ "done": true, "status": "cancelled" });
    };
    // 窗口被隐藏（旧版关窗只是 hide）也算用户放弃：销毁后回 cancelled，
    // 否则残留的登录页 cookie 会让轮询永远停在 pending。
    if window.is_visible().ok() == Some(false) {
        let _ = window.destroy();
        return json!({ "done": true, "status": "cancelled" });
    }

    let cookies = match window.cookies() {
        Ok(list) => cookie_header_of(&list),
        Err(_) => String::new(),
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

    let (uid, tenant_id, name, login_name, email) = identity_of(&user_info);
    let id = if uid.is_empty() { tenant_id.clone() } else { uid.clone() };
    if id.is_empty() {
        return json!({ "done": false, "status": "pending", "message": "userInfo 缺少账号标识" });
    }

    let mut store = load_store();
    let now = crate::paths::now_ms();
    match store.accounts.iter_mut().find(|a| a.id == id) {
        Some(slot) => {
            slot.cookies = cookies;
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
                saved_at: now,
                snapshot: None,
                status: "ok".into(),
                error: String::new(),
                checked_at: 0,
            });
        }
    }
    store.active = id.clone();
    if let Err(error) = save_store(&store) {
        return json!({ "done": true, "status": "error", "error": error });
    }
    let _ = window.destroy();

    // 登录成功先把账号交回去；首次拉数据失败不影响「已登录」这一步，面板里可手动刷新。
    let next = refresh(Some(&id)).await;
    json!({ "done": true, "status": "ok", "state": next })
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
}
