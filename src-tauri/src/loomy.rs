//! Loomy（讯飞桌面 AI 助理）：把本机网关的 /admin/api/loomy/* 转成 IPC。
//!
//! 登录是「网页登录」：网关起一个本机登录页（http://127.0.0.1:8901/loomy/login），
//! 用户在自己浏览器里收短信验证码，登录成功后网关写配置。本模块只负责触发与查询，
//! 凭据（session）只存网关 config.json，这里不接触。
//!
//! 多账号：账号列表与「当前启用」都在网关侧维护，面板读 /state 里的 accounts。

use serde_json::{json, Value};
use std::time::Duration;

const PORT: u16 = 8901;

fn endpoint() -> String {
    format!("http://127.0.0.1:{PORT}/admin/api")
}

fn allowed(path: &str) -> bool {
    matches!(
        path,
        "/state"
            | "/loomy"
            | "/loomy/login"
            | "/loomy/loginStatus"
            | "/loomy/quota"
            | "/loomy/points"
            | "/loomy/checkin"
            | "/loomy/autoCheckin"
            | "/loomy/logout"
            | "/loomy/accounts/active"
            | "/loomy/accounts/remove"
            | "/test"
    )
}

async fn call(method: reqwest::Method, path: &str, body: Option<Value>, timeout: u64) -> Result<Value, String> {
    if !allowed(path) {
        return Err(format!("不允许的网关路径：{path}"));
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(timeout))
        .build()
        .map_err(|error| format!("构建 HTTP 客户端失败：{error}"))?;
    let mut request = client
        .request(method, format!("{}{}", endpoint(), path))
        .header("Accept", "application/json");
    if let Some(payload) = body {
        request = request.json(&payload);
    }
    let response = request
        .send()
        .await
        .map_err(|error| format!("网关无响应：{error}"))?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    let parsed: Value = serde_json::from_str(&text)
        .map_err(|error| format!("网关响应不是 JSON：{error}"))?;
    if !status.is_success() {
        let reason = parsed
            .get("error")
            .and_then(Value::as_str)
            .or_else(|| parsed.get("message").and_then(Value::as_str))
            .unwrap_or("未知错误")
            .to_string();
        return Err(reason);
    }
    Ok(parsed)
}

pub async fn state() -> Value {
    match call(reqwest::Method::GET, "/state", None, 8).await {
        Ok(value) => {
            let l = value.get("loomy").cloned().unwrap_or(json!({}));
            json!({
                "ok": true,
                "offline": false,
                "credential": l.get("credential").and_then(Value::as_bool).unwrap_or(false),
                "expired": l.get("expired").and_then(Value::as_bool).unwrap_or(false),
                "error": l.get("error").and_then(Value::as_str).unwrap_or(""),
                "phone": l.get("phone").and_then(Value::as_str).unwrap_or(""),
                "userid": l.get("userid").and_then(Value::as_str).unwrap_or(""),
                "expireAt": l.get("expireAt").and_then(Value::as_u64).unwrap_or(0),
                "daysLeft": l.get("daysLeft").cloned().unwrap_or(Value::Null),
                "models": l.get("models").cloned().unwrap_or(json!([])),
                "labels": l.get("labels").cloned().unwrap_or(json!({})),
                "catalog": l.get("catalog").cloned().unwrap_or(json!([])),
                "accounts": l.get("accounts").cloned().unwrap_or(json!([])),
                "activeId": l.get("activeId").and_then(Value::as_str).unwrap_or(""),
                "quota": l.get("quota").cloned().unwrap_or(Value::Null),
                // 每日签到态（服务端 summary + 本机记录），面板只读这一份
                "checkin": l.get("checkin").cloned().unwrap_or(Value::Null),
                "inject": value.get("inject").and_then(|v| v.get("loomy")).cloned().unwrap_or(json!({})),
            })
        }
        Err(message) => json!({ "ok": false, "offline": true, "message": message }),
    }
}

/// 打开本机登录页；返回 `{ok, started, url, opened, message}`
pub async fn login_start() -> Result<Value, String> {
    call(reqwest::Method::POST, "/loomy/login", Some(json!({})), 15).await
}

pub async fn login_status() -> Value {
    match call(reqwest::Method::POST, "/loomy/loginStatus", Some(json!({})), 8).await {
        Ok(value) => value,
        Err(message) => json!({ "ok": false, "message": message }),
    }
}

pub async fn quota(force: Option<bool>) -> Result<Value, String> {
    call(
        reqwest::Method::POST,
        "/loomy/quota",
        Some(json!({ "force": force.unwrap_or(false) })),
        45,
    )
    .await
}

/// 读积分 + 今日签到态（workspace 域名，session 与模型网关通用）
pub async fn points() -> Result<Value, String> {
    call(reqwest::Method::POST, "/loomy/points", Some(json!({})), 45).await
}

/// 每日签到；被风控要求人机验证时会回 `needVerify: true` + `verifyUrl`，
/// 面板据此在浏览器里打开验证页，验完由验证页自己回传结果。
pub async fn checkin() -> Result<Value, String> {
    call(
        reqwest::Method::POST,
        "/loomy/checkin",
        Some(json!({})),
        45,
    )
    .await
}

pub async fn set_auto_checkin(enabled: bool) -> Result<Value, String> {
    call(
        reqwest::Method::POST,
        "/loomy/autoCheckin",
        Some(json!({ "enabled": enabled })),
        15,
    )
    .await
}

pub async fn save(models: Value) -> Result<Value, String> {
    call(reqwest::Method::POST, "/loomy", Some(json!({ "models": models })), 15).await
}

/// 切换启用中的账号（同一时间只启用一个）
pub async fn set_active(id: String) -> Result<Value, String> {
    call(
        reqwest::Method::POST,
        "/loomy/accounts/active",
        Some(json!({ "id": id })),
        15,
    )
    .await
}

pub async fn remove(id: String) -> Result<Value, String> {
    call(
        reqwest::Method::POST,
        "/loomy/accounts/remove",
        Some(json!({ "id": id })),
        15,
    )
    .await
}

pub async fn logout() -> Result<Value, String> {
    call(reqwest::Method::POST, "/loomy/logout", Some(json!({})), 15).await
}

pub async fn test(model: Option<String>) -> Result<Value, String> {
    call(
        reqwest::Method::POST,
        "/test",
        Some(json!({ "name": "loomy", "model": model })),
        180,
    )
    .await
}
