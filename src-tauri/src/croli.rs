//! Croli 渠道：网页登录 + 多账号 + 每日签到。
//!
//! 这里的「登录」不是去驱动 Croli 桌面客户端，而是走它用的那套标准 OAuth 2
//! 授权码流程（Clerk 托管的身份服务 + PKCE + 本机回环回调）。四段：
//!
//! ```text
//! 打开 https://croli.net/cn/desktop/login/?authorize=<clerk /oauth/authorize?...>
//! 用户在浏览器里登录（Clerk 页面），授权后跳回
//! GET  http://127.0.0.1:<port>/callback?code=..&state=..      ← 本进程自己收
//! POST https://clerk.croli.net/oauth/token                     ← code + verifier 换 token
//! GET  https://clerk.croli.net/oauth/userinfo                  ← 邮箱 / 名字
//! ```
//!
//! 凭据口径：access / refresh token 只落在 `~/.wb-checkin/croli-accounts.json`（0600），
//! 到前端之前一律不出现。多账号是同一份存储里的多条记录，切换只改 `activeId`。
//!
//! 积分与签到不在 Clerk 上，在 `ds.croli.net/credits`，用同一个 access token：
//!
//! ```text
//! GET  /v1/account/balance
//! GET  /v1/ops/home                 → 任务清单（含每日签到任务）
//! POST /v1/ops/checkin { taskId }
//! ```
//!
//! 上游这两条接口的字段没有公开文档，解析一律走「宽松取值 + 保留原始 JSON」：
//! 拿不到就如实报错，不猜一个数字出来。

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Clerk 实例（Croli 自己的域名，不是 clerk.com）。
const ISSUER: &str = "https://clerk.croli.net";
/// 桌面客户端用的公开客户端 ID。取不到时登录页会直接报错，所以写死在这里。
const CLIENT_ID: &str = "znV4SkcUsY1AektQ";
const SCOPE: &str = "profile email offline_access";
/// 登录入口：它把 `authorize` 参数原样交给 Clerk，界面是中文。
const LOGIN_PAGE: &str = "https://croli.net/cn/desktop/login/";

/// Croli 的登录页把可用的回调地址写死成这四个（页面 JS 里的白名单），
/// 端口对不上就直接显示「桌面登录请求不可用」，所以只能照它的清单来。
const CALLBACK_PORTS: [u16; 4] = [28743, 25379, 23857, 45817];
/// 积分 / 任务中心。
const CREDITS: &str = "https://ds.croli.net/credits";
/// 模型网关。和积分服务同一台主机上的 new-api（OpenAI 兼容）：
/// `GET /v1/models`、`POST /v1/chat/completions`，Bearer 是一把 `sk-` key。
/// 这把 key 由 `/credits/v1/account/bootstrap` 按账号下发，登录后拿一次存下来即可。
const GATEWAY: &str = "https://ds.croli.net";
const GATEWAY_URL: &str = "https://ds.croli.net/v1/chat/completions";
/// 这个渠道写进 `models.json` 的归属标记。
const OWNER: &str = "croli";
const VENDOR: &str = "Croli";

const LOGIN_TIMEOUT_SECS: i64 = 300;
const API_TIMEOUT_SECS: u64 = 20;

// ---------------------------------------------------------------- 存储

#[derive(Clone, Debug)]
struct Account {
    id: String,
    email: String,
    name: String,
    access: String,
    refresh: String,
    expires_at_ms: i64,
    saved_at_ms: i64,
    /// 模型网关的 `sk-` key（按账号下发，长期有效）。空表示还没换过。
    gateway_key: String,
}

#[derive(Default)]
struct Store {
    accounts: Vec<Account>,
    active: String,
}

fn data_dir() -> PathBuf {
    crate::paths::home_dir().join(".wb-checkin")
}

fn store_file() -> PathBuf {
    data_dir().join("croli-accounts.json")
}

fn load_store() -> Store {
    let text = std::fs::read_to_string(store_file()).unwrap_or_default();
    if text.trim().is_empty() {
        return Store::default();
    }
    let value: Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(_) => return Store::default(),
    };
    let mut store = Store::default();
    for item in value.get("accounts").and_then(Value::as_array).cloned().unwrap_or_default() {
        let text_of = |key: &str| {
            item.get(key)
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        let id = text_of("id");
        if id.is_empty() || text_of("access").is_empty() {
            continue;
        }
        store.accounts.push(Account {
            id,
            email: text_of("email"),
            name: text_of("name"),
            access: text_of("access"),
            refresh: text_of("refresh"),
            expires_at_ms: item.get("expiresAt").and_then(Value::as_i64).unwrap_or(0),
            saved_at_ms: item.get("savedAt").and_then(Value::as_i64).unwrap_or(0),
            gateway_key: text_of("gatewayKey"),
        });
    }
    store.active = value
        .get("activeId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if !store.accounts.iter().any(|a| a.id == store.active) {
        store.active = store.accounts.first().map(|a| a.id.clone()).unwrap_or_default();
    }
    store
}

fn save_store(store: &Store) -> Result<(), String> {
    let dir = data_dir();
    std::fs::create_dir_all(&dir).map_err(|error| format!("建目录失败：{error}"))?;
    let body = json!({
        "version": 1,
        "activeId": store.active,
        "accounts": store.accounts.iter().map(|a| json!({
            "id": a.id,
            "email": a.email,
            "name": a.name,
            "access": a.access,
            "refresh": a.refresh,
            "expiresAt": a.expires_at_ms,
            "savedAt": a.saved_at_ms,
            "gatewayKey": a.gateway_key,
        })).collect::<Vec<_>>(),
    });
    let path = store_file();
    std::fs::write(&path, serde_json::to_vec_pretty(&body).unwrap_or_default())
        .map_err(|error| format!("写账号文件失败：{error}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

fn active_account(store: &Store) -> Option<Account> {
    store.accounts.iter().find(|a| a.id == store.active).cloned()
}

fn upsert(account: Account) {
    let mut store = load_store();
    let now = crate::paths::now_ms();
    match store.accounts.iter_mut().find(|a| a.id == account.id) {
        Some(slot) => {
            slot.access = account.access;
            if !account.refresh.is_empty() {
                slot.refresh = account.refresh;
            }
            slot.expires_at_ms = account.expires_at_ms;
            slot.saved_at_ms = now;
            if !account.email.is_empty() {
                slot.email = account.email;
            }
            if !account.name.is_empty() {
                slot.name = account.name;
            }
            if !account.gateway_key.is_empty() {
                slot.gateway_key = account.gateway_key;
            }
        }
        None => {
            store.accounts.push(Account {
                saved_at_ms: now,
                ..account
            });
        }
    }
    store.active = store.accounts.last().map(|a| a.id.clone()).unwrap_or_default();
    let _ = save_store(&store);
}

// ---------------------------------------------------------------- 工具

fn http() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(API_TIMEOUT_SECS))
        .build()
        .map_err(|error| format!("构建 HTTP 客户端失败：{error}"))
}

fn random_token(bytes: usize) -> String {
    let mut buffer: Vec<u8> = Vec::with_capacity(bytes + 16);
    while buffer.len() < bytes {
        buffer.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    }
    buffer.truncate(bytes);
    URL_SAFE_NO_PAD.encode(&buffer)
}

fn url_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// JWT 的载荷。不验签：这里只用它读 `sub` / `exp` / `email`，令牌本身由上游校验。
fn jwt_claims(token: &str) -> Value {
    let payload = token.split('.').nth(1).unwrap_or("");
    if payload.is_empty() {
        return Value::Null;
    }
    let decoded = URL_SAFE_NO_PAD
        .decode(payload)
        .or_else(|_| {
            base64::engine::general_purpose::URL_SAFE.decode(payload.trim_end_matches('='))
        })
        .or_else(|_| base64::engine::general_purpose::STANDARD.decode(payload));
    match decoded {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        Err(_) => Value::Null,
    }
}

fn claim_text(claims: &Value, keys: &[&str]) -> String {
    for key in keys {
        if let Some(text) = claims.get(*key).and_then(Value::as_str) {
            if !text.trim().is_empty() {
                return text.trim().to_string();
            }
        }
    }
    String::new()
}

// ---------------------------------------------------------------- 登录会话

struct Login {
    verifier: String,
    state: String,
    redirect: String,
    page: String,
    expires_at_ms: i64,
    code: Option<String>,
    error: Option<String>,
    done: bool,
    exchanging: bool,
}

static LOGINS: OnceLock<Mutex<HashMap<String, Login>>> = OnceLock::new();

fn logins() -> &'static Mutex<HashMap<String, Login>> {
    LOGINS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lock_logins() -> std::sync::MutexGuard<'static, HashMap<String, Login>> {
    logins().lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 在回环地址上等一次回调。只接受自己这一轮申请的 state；收到即返回。
///
/// 浏览器会先发预连接、可能还来一条 `/favicon.ico`，所以不能 accept 一次就走：
/// 循环收连接，只认 `/callback` 上带 code 或 error 的那一条，其余回个空响应继续等。
async fn accept_callback(listener: TcpListener, login_id: String, state: String) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(LOGIN_TIMEOUT_SECS as u64);
    loop {
        let Ok(Ok((mut socket, _peer))) = tokio::time::timeout_at(deadline, listener.accept()).await
        else {
            let mut map = lock_logins();
            if let Some(session) = map.get_mut(&login_id) {
                if !session.done && session.code.is_none() {
                    session.done = true;
                    session.error = Some("登录超时，请重新发起".into());
                }
            }
            return;
        };

        let mut buffer = vec![0u8; 8192];
        let read = tokio::time::timeout(Duration::from_secs(10), socket.read(&mut buffer))
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or(0);
        if read == 0 {
            let _ = socket.shutdown().await;
            continue;
        }
        let request = String::from_utf8_lossy(&buffer[..read]).to_string();
        let line = request.lines().next().unwrap_or("");
        // GET /callback?code=..&state=.. HTTP/1.1
        let target = line.split_whitespace().nth(1).unwrap_or("");
        let path = target.split('?').next().unwrap_or("");
        let query = target.split_once('?').map(|(_, q)| q).unwrap_or("");

        if !path.starts_with("/callback") {
            let body = "not found";
            let response = format!(
                "HTTP/1.1 404 Not Found\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = socket.write_all(response.as_bytes()).await;
            let _ = socket.shutdown().await;
            continue;
        }

        let mut code = String::new();
        let mut got_state = String::new();
        let mut failure = String::new();
        for pair in query.split('&') {
            let Some((key, raw)) = pair.split_once('=') else {
                continue;
            };
            let value = percent_decode(raw);
            match key {
                "code" => code = value,
                "state" => got_state = value,
                "error" => failure = value,
                "error_description" => {
                    if failure.is_empty() {
                        failure = value;
                    }
                }
                _ => {}
            }
        }

        // 预连接到 /callback 但没有参数：回个空页继续等真正的回调。
        if failure.is_empty() && code.is_empty() {
            let body = "<!doctype html><meta charset=\"utf-8\"><title>Croli</title><p>waiting…</p>";
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.as_bytes().len(),
                body
            );
            let _ = socket.write_all(response.as_bytes()).await;
            let _ = socket.shutdown().await;
            continue;
        }

        let ok = failure.is_empty() && !code.is_empty() && got_state == state;
        {
            let mut map = lock_logins();
            if let Some(session) = map.get_mut(&login_id) {
                if session.done {
                    // 已经结束（超时或被取消），不再改状态
                } else if !failure.is_empty() {
                    session.done = true;
                    session.error = Some(format!("授权被拒绝：{failure}"));
                } else if got_state != state {
                    session.error = Some("回调的 state 对不上，已忽略".into());
                } else if !code.is_empty() {
                    session.code = Some(code);
                }
            }
        }

        let page = if ok {
            "<h2>Croli 登录已完成</h2><p>可以关闭这个页面，回到 WB-Checkin。</p>"
        } else {
            "<h2>Croli 登录没有完成</h2><p>回到 WB-Checkin 重新发起登录。</p>"
        };
        let body = format!(
            "<!doctype html><meta charset=\"utf-8\"><title>Croli</title>\
             <div style=\"font:15px/1.7 -apple-system,BlinkMacSystemFont,'Segoe UI',sans-serif;\
             max-width:420px;margin:14vh auto;color:#1d1d1f\">{page}</div>"
        );
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.as_bytes().len(),
            body
        );
        let _ = socket.write_all(response.as_bytes()).await;
        let _ = socket.shutdown().await;
        return;
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(byte) => {
                        out.push(byte);
                        index += 3;
                    }
                    Err(_) => {
                        out.push(b'%');
                        index += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

fn snapshot(session: &Login) -> Value {
    let expires_in = ((session.expires_at_ms - crate::paths::now_ms()) / 1000).max(0);
    if session.done {
        if let Some(error) = &session.error {
            return json!({ "done": true, "status": "error", "error": error, "expiresIn": 0 });
        }
        return json!({ "done": true, "status": "ok", "expiresIn": 0 });
    }
    if session.code.is_some() || session.exchanging {
        return json!({ "done": false, "status": "exchanging", "expiresIn": expires_in });
    }
    json!({ "done": false, "status": "pending", "expiresIn": expires_in })
}

// ---------------------------------------------------------------- 登录：三步

/// 按 Croli 登录页的白名单端口依次试，第一个能绑上的就用它。
async fn bind_callback() -> Result<(TcpListener, String), String> {
    let mut last = String::new();
    for port in CALLBACK_PORTS {
        match TcpListener::bind(("127.0.0.1", port)).await {
            Ok(listener) => {
                return Ok((listener, format!("http://127.0.0.1:{port}/callback")));
            }
            Err(error) => last = format!("{port}（{error}）"),
        }
    }
    Err(format!(
        "Croli 登录要用的本机端口都被占用了：{last}。把之前打开的登录窗口关掉，隔几秒再试。"
    ))
}

/// 第一步：申请一轮授权，返回浏览器该打开的地址。
pub async fn start_login() -> Result<Value, String> {
    let (listener, redirect) = bind_callback().await?;

    let verifier = random_token(48);
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let state = random_token(24);

    let authorize = format!(
        "{ISSUER}/oauth/authorize?response_type=code&client_id={CLIENT_ID}\
         &redirect_uri={}&scope={}&code_challenge={challenge}\
         &code_challenge_method=S256&state={state}",
        url_encode(&redirect),
        url_encode(SCOPE),
    );
    let page = format!("{LOGIN_PAGE}?authorize={}", url_encode(&authorize));

    let login_id = uuid::Uuid::new_v4().to_string();
    lock_logins().insert(
        login_id.clone(),
        Login {
            verifier,
            state: state.clone(),
            redirect,
            page: page.clone(),
            expires_at_ms: crate::paths::now_ms() + LOGIN_TIMEOUT_SECS * 1000,
            code: None,
            error: None,
            done: false,
            exchanging: false,
        },
    );

    let id = login_id.clone();
    tokio::spawn(async move { accept_callback(listener, id, state).await });

    Ok(json!({
        "loginId": login_id,
        "authUrl": page,
        "expiresIn": LOGIN_TIMEOUT_SECS,
    }))
}

/// 第二步：打开登录页。只接受本进程申请过的地址。
pub fn open_login_page(login_id: &str) -> Result<(), String> {
    let url = {
        let map = lock_logins();
        let session = map
            .get(login_id)
            .ok_or_else(|| "登录会话不存在或已取消".to_string())?;
        session.page.clone()
    };
    crate::open_external(&url).map_err(|error| format!("打开浏览器失败：{error}"))
}

pub fn cancel_login(login_id: &str) -> bool {
    lock_logins().remove(login_id).is_some()
}

/// 第三步：轮询。前端每 1.5 秒调一次，回调一到就用 code 换 token。
pub async fn poll_login(login_id: &str) -> Value {
    let (code, verifier, redirect, state) = {
        let mut map = lock_logins();
        let Some(session) = map.get_mut(login_id) else {
            return json!({
                "done": true, "status": "error",
                "error": "登录会话不存在或已取消", "expiresIn": 0,
            });
        };
        if session.done || session.exchanging {
            return snapshot(session);
        }
        if crate::paths::now_ms() > session.expires_at_ms {
            session.done = true;
            session.error = Some("登录超时，请重新发起".into());
            return snapshot(session);
        }
        let Some(code) = session.code.clone() else {
            return snapshot(session);
        };
        session.exchanging = true;
        (
            code,
            session.verifier.clone(),
            session.redirect.clone(),
            session.state.clone(),
        )
    };
    let _ = state;

    match exchange_code(&code, &verifier, &redirect).await {
        Ok(account) => {
            upsert(account);
            let mut map = lock_logins();
            if let Some(session) = map.get_mut(login_id) {
                session.done = true;
                session.exchanging = false;
            }
            snapshot(&map.get(login_id).expect("会话还在"))
        }
        Err(error) => {
            let mut map = lock_logins();
            if let Some(session) = map.get_mut(login_id) {
                session.done = true;
                session.exchanging = false;
                session.error = Some(error);
            }
            snapshot(&map.get(login_id).expect("会话还在"))
        }
    }
}

async fn exchange_code(code: &str, verifier: &str, redirect: &str) -> Result<Account, String> {
    let client = http()?;
    let form = [
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", redirect),
        ("client_id", CLIENT_ID),
        ("code_verifier", verifier),
    ];
    let response = client
        .post(format!("{ISSUER}/oauth/token"))
        .form(&form)
        .send()
        .await
        .map_err(|error| format!("换取令牌失败：{error}"))?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!(
            "换令牌返回 {status}：{}",
            text.chars().take(240).collect::<String>()
        ));
    }
    let value: Value = serde_json::from_str(&text).map_err(|_| "换令牌的响应不是 JSON".to_string())?;
    let access = value
        .get("access_token")
        .and_then(Value::as_str)
        .ok_or_else(|| "换令牌没有返回 access_token".to_string())?
        .to_string();
    let refresh = value
        .get("refresh_token")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let claims = jwt_claims(&access);
    let mut id = claim_text(&claims, &["sub"]);
    if id.is_empty() {
        return Err("令牌里没有 sub，无法确定是哪个账号".into());
    }
    let (email, name) = userinfo(&client, &access).await;
    if email.is_empty() {
        // 有些实例把邮箱放在 claims 里，兜一下
        id = {
            let claimed = claim_text(&claims, &["sub"]);
            if claimed.is_empty() { id } else { claimed }
        };
    }
    let expires_at_ms = claims
        .get("exp")
        .and_then(Value::as_i64)
        .map(|sec| sec * 1000)
        .unwrap_or_else(|| crate::paths::now_ms() + 3600_000);
    Ok(Account {
        id,
        email,
        name,
        access,
        refresh,
        expires_at_ms,
        saved_at_ms: crate::paths::now_ms(),
        // 同一账号重新登录时沿用旧 key：upsert 会保留已有值。
        gateway_key: String::new(),
    })
}

async fn userinfo(client: &reqwest::Client, access: &str) -> (String, String) {
    let Ok(response) = client
        .get(format!("{ISSUER}/oauth/userinfo"))
        .bearer_auth(access)
        .send()
        .await
    else {
        return (String::new(), String::new());
    };
    if !response.status().is_success() {
        return (String::new(), String::new());
    }
    let Ok(value) = response.json::<Value>().await else {
        return (String::new(), String::new());
    };
    let email = claim_text(&value, &["email", "primary_email_address", "email_address"]);
    let name = claim_text(&value, &["name", "full_name", "display_name", "given_name"]);
    (email, name)
}

// ---------------------------------------------------------------- 令牌刷新

async fn ensure_access(account: &Account) -> Result<String, String> {
    if account.expires_at_ms > crate::paths::now_ms() + 60_000 {
        return Ok(account.access.clone());
    }
    if account.refresh.is_empty() {
        return Err("登录已过期，请重新登录".into());
    }
    let client = http()?;
    let form = [
        ("grant_type", "refresh_token"),
        ("refresh_token", account.refresh.as_str()),
        ("client_id", CLIENT_ID),
    ];
    let response = client
        .post(format!("{ISSUER}/oauth/token"))
        .form(&form)
        .send()
        .await
        .map_err(|error| format!("刷新令牌失败：{error}"))?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!(
            "刷新令牌返回 {status}：{}",
            text.chars().take(200).collect::<String>()
        ));
    }
    let value: Value = serde_json::from_str(&text).map_err(|_| "刷新响应不是 JSON".to_string())?;
    let access = value
        .get("access_token")
        .and_then(Value::as_str)
        .ok_or_else(|| "刷新没有返回 access_token".to_string())?
        .to_string();
    let refresh = value
        .get("refresh_token")
        .and_then(Value::as_str)
        .unwrap_or(&account.refresh)
        .to_string();
    let expires_at_ms = jwt_claims(&access)
        .get("exp")
        .and_then(Value::as_i64)
        .map(|sec| sec * 1000)
        .unwrap_or_else(|| crate::paths::now_ms() + 3600_000);
    upsert(Account {
        id: account.id.clone(),
        email: account.email.clone(),
        name: account.name.clone(),
        access: access.clone(),
        refresh,
        expires_at_ms,
        saved_at_ms: crate::paths::now_ms(),
        gateway_key: account.gateway_key.clone(),
    });
    Ok(access)
}

async fn credits_get(path: &str) -> Result<Value, String> {
    let store = load_store();
    let account = active_account(&store).ok_or_else(|| "还没有登录 Croli".to_string())?;
    let access = ensure_access(&account).await?;
    let client = http()?;
    let response = client
        .get(format!("{CREDITS}{path}"))
        .bearer_auth(&access)
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|error| format!("请求积分服务失败：{error}"))?;
    read_credits_response(response).await
}

async fn credits_post(path: &str, body: Value) -> Result<Value, String> {
    let store = load_store();
    let account = active_account(&store).ok_or_else(|| "还没有登录 Croli".to_string())?;
    let access = ensure_access(&account).await?;
    let client = http()?;
    let response = client
        .post(format!("{CREDITS}{path}"))
        .bearer_auth(&access)
        .json(&body)
        .send()
        .await
        .map_err(|error| format!("请求积分服务失败：{error}"))?;
    read_credits_response(response).await
}

async fn read_credits_response(response: reqwest::Response) -> Result<Value, String> {
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    if status.is_success() {
        return Ok(parsed);
    }
    let message = parsed
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| parsed.get("code").and_then(Value::as_str))
        .unwrap_or("上游返回错误")
        .to_string();
    if status.as_u16() == 401 {
        return Err("登录已失效，请重新登录 Croli".into());
    }
    Err(format!("{message}（HTTP {status}）"))
}

// ---------------------------------------------------------------- 模型注入

/// 从任意 JSON 里捞一把 `sk-` key。
///
/// bootstrap 的响应字段名没有文档（Rust 客户端里有 `apiKey` / `api_key` 两种写法），
/// 所以按**值**认：整串只由可见 ASCII 组成、以 `sk-` 开头、长度够，就当 key。
fn scan_gateway_key(value: &Value) -> Option<String> {
    fn looks_like_key(text: &str) -> bool {
        let trimmed = text.trim();
        trimmed.len() >= 20
            && trimmed.starts_with("sk-")
            && trimmed.chars().all(|c| c.is_ascii_graphic())
    }
    fn walk(value: &Value, deep: usize) -> Option<String> {
        if deep > 8 {
            return None;
        }
        match value {
            Value::String(text) => looks_like_key(text).then(|| text.trim().to_string()),
            Value::Object(map) => map.values().find_map(|child| walk(child, deep + 1)),
            Value::Array(items) => items.iter().find_map(|child| walk(child, deep + 1)),
            _ => None,
        }
    }
    walk(value, 0)
}

/// 让上游按账号「开通 / 取回」模型网关的 key。只做一次，结果落盘。
async fn bootstrap(access: &str) -> Result<Value, String> {
    let client = http()?;
    let mut last = String::from("没有可用的请求体");
    // 这个接口要什么字段没有文档：先空对象，422 时再补 `kind`。
    for body in [json!({}), json!({ "kind": "desktop" }), json!({ "kind": "app" })] {
        let response = client
            .post(format!("{CREDITS}/v1/account/bootstrap"))
            .bearer_auth(access)
            .json(&body)
            .send()
            .await
            .map_err(|error| format!("请求 bootstrap 失败：{error}"))?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        if status.is_success() {
            return serde_json::from_str(&text)
                .map_err(|_| "bootstrap 的响应不是 JSON".to_string());
        }
        if status.as_u16() == 401 {
            return Err("登录已失效，请重新登录 Croli".into());
        }
        last = format!("HTTP {status}：{}", text.chars().take(200).collect::<String>());
        if status.as_u16() != 400 && status.as_u16() != 422 {
            break;
        }
    }
    Err(format!("bootstrap 没有成功（{last}）"))
}

/// 用某个凭据读模型清单。凭据不对时上游回 401，这里把原文带出去。
async fn fetch_models(key: &str) -> Result<Vec<Value>, String> {
    let client = http()?;
    let response = client
        .get(format!("{GATEWAY}/v1/models"))
        .bearer_auth(key)
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|error| format!("请求模型清单失败：{error}"))?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!(
            "HTTP {status}：{}",
            text.chars().take(180).collect::<String>()
        ));
    }
    let value: Value =
        serde_json::from_str(&text).map_err(|_| "模型清单不是 JSON".to_string())?;
    let items = value
        .get("data")
        .and_then(Value::as_array)
        .cloned()
        .or_else(|| value.as_array().cloned())
        .unwrap_or_default();
    Ok(items)
}

/// 上游把「同一把 key 能访问的所有模型」都列出来，里面混着嵌入、语音、绘图、重排。
/// WorkBuddy 的模型列表只用来聊天，这些混进去只会点了报错，直接滤掉。
fn chat_capable(id: &str) -> bool {
    const NOISE: &[&str] = &[
        "embed",
        "embedding",
        "rerank",
        "tts",
        "whisper",
        "speech",
        "transcri",
        "dall-e",
        "gpt-image",
        "stable-diffusion",
        "imagen",
        "moderation",
        "flux",
        "kling",
        "sora",
        "veo-",
        "midjourney",
    ];
    let lowered = id.to_ascii_lowercase();
    !NOISE.iter().any(|word| lowered.contains(word))
}

fn model_pairs(items: &[Value]) -> Vec<(String, String)> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if id.is_empty() || !chat_capable(id) || !seen.insert(id.to_string()) {
            continue;
        }
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .unwrap_or(id);
        out.push((id.to_string(), name.to_string()));
    }
    out.sort_by(|a, b| a.1.to_lowercase().cmp(&b.1.to_lowercase()));
    out
}

fn save_gateway_key(account_id: &str, key: &str) {
    let mut store = load_store();
    if let Some(slot) = store.accounts.iter_mut().find(|a| a.id == account_id) {
        slot.gateway_key = key.to_string();
        let _ = save_store(&store);
    }
}

struct Channel {
    key: String,
    models: Vec<(String, String)>,
}

/// 拿到「当前账号可用的 key + 模型清单」。
///
/// 三步，前一步不行才走下一步：
/// 1. 已经存下来的 key（最快，登录后第二次起就走这条）；
/// 2. 直接拿登录 token 当 Bearer —— 有些部署是这么配的；
/// 3. 找 bootstrap 换一把 `sk-` key。
async fn resolve_channel() -> Result<Channel, String> {
    let store = load_store();
    let account = active_account(&store).ok_or_else(|| "还没有登录 Croli".to_string())?;
    let access = ensure_access(&account).await?;

    if !account.gateway_key.is_empty() {
        if let Ok(items) = fetch_models(&account.gateway_key).await {
            let models = model_pairs(&items);
            if !models.is_empty() {
                return Ok(Channel {
                    key: account.gateway_key.clone(),
                    models,
                });
            }
        }
    }

    if let Ok(items) = fetch_models(&access).await {
        let models = model_pairs(&items);
        if !models.is_empty() {
            save_gateway_key(&account.id, &access);
            return Ok(Channel { key: access, models });
        }
    }

    let body = bootstrap(&access).await?;
    let key = scan_gateway_key(&body)
        .ok_or_else(|| "bootstrap 的响应里没有找到 sk- 开头的 key".to_string())?;
    let items = fetch_models(&key)
        .await
        .map_err(|error| format!("拿到 key 但模型清单读不出来（{error}）"))?;
    let models = model_pairs(&items);
    if models.is_empty() {
        return Err("模型清单是空的：这个账号可能还没开通模型额度".into());
    }
    save_gateway_key(&account.id, &key);
    Ok(Channel { key, models })
}

/// 面板用：当前账号能用的模型 + 已经注入几条。
pub async fn models() -> Value {
    let injected = crate::models::channel_count(OWNER);
    match resolve_channel().await {
        Ok(channel) => json!({
            "ok": true,
            "count": channel.models.len(),
            "models": channel.models.iter().map(|(id, name)| json!({ "id": id, "name": name })).collect::<Vec<_>>(),
            "injected": injected,
            "url": GATEWAY_URL,
            "error": "",
        }),
        Err(error) => json!({
            "ok": false,
            "count": 0,
            "models": [],
            "injected": injected,
            "url": GATEWAY_URL,
            "error": error,
        }),
    }
}

/// 把当前账号的模型写进 `~/.workbuddy/models.json`。登录成功后自动调一次。
pub async fn inject() -> Value {
    match resolve_channel().await {
        Ok(channel) => match crate::models::inject_channel(
            OWNER,
            VENDOR,
            GATEWAY_URL,
            &channel.key,
            &channel.models,
        ) {
            Ok(count) => json!({
                "ok": true,
                "count": count,
                "message": format!("已写入 WorkBuddy 模型列表：{count} 个"),
            }),
            Err(error) => json!({ "ok": false, "count": 0, "error": error }),
        },
        Err(error) => json!({ "ok": false, "count": 0, "error": error }),
    }
}

// ---------------------------------------------------------------- 宽松取值

fn number_at(value: &Value, keys: &[&str]) -> Option<f64> {
    for key in keys {
        if let Some(number) = value.get(*key).and_then(Value::as_f64) {
            return Some(number);
        }
        if let Some(text) = value.get(*key).and_then(Value::as_str) {
            if let Ok(number) = text.trim().parse::<f64>() {
                return Some(number);
            }
        }
    }
    for key in ["data", "account", "balance", "credits", "wallet"] {
        if let Some(inner) = value.get(key) {
            if let Some(number) = number_at(inner, keys) {
                return Some(number);
            }
        }
    }
    None
}

fn bool_at(value: &Value, keys: &[&str]) -> Option<bool> {
    for key in keys {
        if let Some(flag) = value.get(*key).and_then(Value::as_bool) {
            return Some(flag);
        }
    }
    for key in ["data", "account", "checkin", "status"] {
        if let Some(inner) = value.get(key) {
            if let Some(flag) = bool_at(inner, keys) {
                return Some(flag);
            }
        }
    }
    None
}

/// 在整棵 JSON 里找「每日签到」任务，返回它的 id。
///
/// 上游没有文档，任务对象的字段名不确定，所以按「哪个字段像签到就用哪个」：
/// 先找 `kind` / `type` / `action` / `slug` / `code` 里含 checkin 的对象，
/// 再退一步找任何字符串值含 `daily_checkin` 的对象。
fn find_checkin_task(value: &Value) -> Option<(String, String)> {
    fn text_fields(object: &serde_json::Map<String, Value>) -> Vec<String> {
        [
            "kind", "type", "action", "slug", "code", "key", "name", "title", "label", "id",
        ]
        .iter()
        .filter_map(|key| object.get(*key).and_then(Value::as_str).map(str::to_string))
        .collect()
    }
    fn id_of(object: &serde_json::Map<String, Value>) -> Option<String> {
        ["id", "taskId", "task_id"]
            .iter()
            .find_map(|key| object.get(*key).and_then(Value::as_str).map(str::to_string))
            .or_else(|| {
                ["id", "taskId", "task_id"]
                    .iter()
                    .find_map(|key| object.get(*key).and_then(Value::as_i64).map(|n| n.to_string()))
            })
    }

    fn walk(value: &Value, best: &mut Option<(String, String)>, deep: usize) {
        if deep > 6 {
            return;
        }
        match value {
            Value::Object(object) => {
                let fields = text_fields(object);
                let looks = fields
                    .iter()
                    .any(|text| {
                        let lowered = text.to_lowercase();
                        lowered.contains("checkin") || lowered.contains("check_in")
                    });
                if looks {
                    if let Some(id) = id_of(object) {
                        let label = fields
                            .iter()
                            .find(|text| text.as_str() != id.as_str())
                            .cloned()
                            .unwrap_or_else(|| "每日签到".into());
                        // 「daily」优先
                        let daily = fields
                            .iter()
                            .any(|text| text.to_lowercase().contains("daily"));
                        if daily || best.is_none() {
                            *best = Some((id, label));
                        }
                    }
                }
                for child in object.values() {
                    walk(child, best, deep + 1);
                }
            }
            Value::Array(items) => {
                for child in items {
                    walk(child, best, deep + 1);
                }
            }
            _ => {}
        }
    }

    let mut best = None;
    walk(value, &mut best, 0);
    best
}

// ---------------------------------------------------------------- 对外

fn account_view(store: &Store) -> Vec<Value> {
    store
        .accounts
        .iter()
        .map(|account| {
            json!({
                "id": account.id,
                "email": account.email,
                "name": account.name,
                "active": account.id == store.active,
                "expiresAt": account.expires_at_ms,
                "expired": account.expires_at_ms > 0 && account.expires_at_ms < crate::paths::now_ms(),
                "daysLeft": if account.expires_at_ms > 0 {
                    (((account.expires_at_ms - crate::paths::now_ms()) as f64) / 86_400_000.0 * 10.0).round() / 10.0
                } else { 0.0 },
                "savedAt": account.saved_at_ms,
            })
        })
        .collect()
}

pub async fn state() -> Value {
    let store = load_store();
    let accounts = account_view(&store);
    let logged_in = !store.active.is_empty();
    let mut out = json!({
        "ok": true,
        "accounts": accounts,
        "activeId": store.active,
        "loggedIn": logged_in,
        "issuer": ISSUER,
        "balance": Value::Null,
        "checkin": Value::Null,
        "error": "",
    });
    if !logged_in {
        return out;
    }

    let balance = credits_get("/v1/account/balance").await;
    let home = credits_get("/v1/ops/home").await;

    if let Some(object) = out.as_object_mut() {
        match &balance {
            Ok(value) => {
                object.insert(
                    "balance".into(),
                    json!({
                        "ok": true,
                        "amount": number_at(value, &["balance", "available", "remaining", "credits", "total", "amount"]),
                        "raw": value,
                    }),
                );
            }
            Err(message) => {
                object.insert("error".into(), Value::String(message.clone()));
                object.insert("balance".into(), json!({ "ok": false, "error": message, "amount": Value::Null }));
            }
        }
        match &home {
            Ok(value) => {
                let task = find_checkin_task(value);
                let done = bool_at(value, &["checkedIn", "checked_in", "done", "completed", "claimed"])
                    .unwrap_or(false);
                object.insert(
                    "checkin".into(),
                    json!({
                        "ok": true,
                        "done": done,
                        "taskId": task.as_ref().map(|(id, _)| id.clone()),
                        "label": task.as_ref().map(|(_, label)| label.clone()),
                        "raw": value,
                    }),
                );
            }
            Err(message) => {
                object.insert(
                    "checkin".into(),
                    json!({ "ok": false, "error": message, "done": false, "taskId": Value::Null }),
                );
            }
        }
    }
    out
}

pub fn switch_account(id: &str) -> Result<Value, String> {
    let mut store = load_store();
    if !store.accounts.iter().any(|account| account.id == id) {
        return Err("没有这个账号".into());
    }
    store.active = id.to_string();
    save_store(&store)?;
    Ok(json!({ "ok": true, "activeId": store.active }))
}

pub fn remove_account(id: &str) -> Value {
    let mut store = load_store();
    store.accounts.retain(|account| account.id != id);
    if store.active == id {
        store.active = store.accounts.first().map(|a| a.id.clone()).unwrap_or_default();
    }
    let _ = save_store(&store);
    // 一个账号都不剩了：模型也一起摘掉，别在 WorkBuddy 里留一批调不通的条目。
    if store.accounts.is_empty() {
        crate::models::remove_channel(OWNER);
    }
    json!({ "ok": true, "activeId": store.active, "left": store.accounts.len() })
}

/// 每日签到：先拿任务清单找到签到任务，再提交。
pub async fn checkin() -> Value {
    let home = match credits_get("/v1/ops/home").await {
        Ok(value) => value,
        Err(message) => return json!({ "ok": false, "error": message }),
    };
    let Some((task_id, label)) = find_checkin_task(&home) else {
        return json!({
            "ok": false,
            "error": "任务清单里没有找到签到任务",
            "raw": home,
        });
    };
    match credits_post("/v1/ops/checkin", json!({ "taskId": task_id })).await {
        Ok(value) => {
            let message = value
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| format!("已提交签到：{label}"));
            let awarded = number_at(&value, &["awarded", "credits", "reward", "amount", "points"]);
            json!({ "ok": true, "message": message, "awarded": awarded, "raw": value })
        }
        Err(message) => json!({ "ok": false, "error": message }),
    }
}

/// 面板诊断用：把上游接口的原始回答交出去，字段变了能直接看见。
pub async fn probe() -> Value {
    let balance = credits_get("/v1/account/balance").await;
    let home = credits_get("/v1/ops/home").await;

    let store = load_store();
    let account = active_account(&store);
    let (bootstrap_raw, models_raw) = match &account {
        Some(account) => {
            let access = ensure_access(account).await;
            let bootstrap = match &access {
                Ok(access) => bootstrap(access).await,
                Err(error) => Err(error.clone()),
            };
            let models = match &account.gateway_key {
                key if !key.is_empty() => fetch_models(key).await,
                _ => Err("还没有换到 sk- key".to_string()),
            };
            (bootstrap, models)
        }
        None => (
            Err("还没有登录 Croli".to_string()),
            Err("还没有登录 Croli".to_string()),
        ),
    };

    json!({
        "balance": match balance { Ok(value) => json!({ "ok": true, "raw": value }), Err(message) => json!({ "ok": false, "error": message }) },
        "home": match home { Ok(value) => json!({ "ok": true, "raw": value }), Err(message) => json!({ "ok": false, "error": message }) },
        "bootstrap": match bootstrap_raw { Ok(value) => json!({ "ok": true, "raw": value }), Err(message) => json!({ "ok": false, "error": message }) },
        "models": match models_raw { Ok(value) => json!({ "ok": true, "raw": value }), Err(message) => json!({ "ok": false, "error": message }) },
        "injected": crate::models::channel_count(OWNER),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_daily_checkin_task() {
        let home = json!({
            "data": {
                "tasks": [
                    { "id": "abc", "kind": "read_docs", "title": "读文档" },
                    { "id": "xyz", "kind": "daily_checkin", "title": "每日签到" }
                ]
            }
        });
        let found = find_checkin_task(&home).expect("应当找到");
        assert_eq!(found.0, "xyz");
    }

    #[test]
    fn prefers_numeric_task_id() {
        let home = json!({ "items": [{ "taskId": 42, "action": "checkin" }] });
        assert_eq!(find_checkin_task(&home).expect("应当找到").0, "42");
    }

    #[test]
    fn balance_walks_nested() {
        let body = json!({ "data": { "wallet": { "available": "128.5" } } });
        assert_eq!(number_at(&body, &["available"]), Some(128.5));
    }

    #[test]
    fn finds_gateway_key_by_value_not_by_field_name() {
        let body = json!({
            "data": {
                "account": { "id": "u1" },
                "gateway": { "baseUrl": "https://ds.croli.net/v1", "api_key": "sk-abcdefghijklmnopqrstuvwx" }
            }
        });
        assert_eq!(scan_gateway_key(&body).as_deref(), Some("sk-abcdefghijklmnopqrstuvwx"));
    }

    #[test]
    fn ignores_short_or_non_sk_strings() {
        let body = json!({ "url": "https://ds.croli.net/v1", "hint": "sk-短", "token": "abc" });
        assert_eq!(scan_gateway_key(&body), None);
    }

    #[test]
    fn model_pairs_dedupes_and_falls_back_to_id() {
        let items = vec![
            json!({ "id": "glm-5" }),
            json!({ "id": "glm-5", "name": "GLM-5" }),
            json!({ "id": "deepseek-v4", "name": "DeepSeek V4" }),
            json!({ "name": "没有 id" }),
        ];
        let pairs = model_pairs(&items);
        assert_eq!(pairs.len(), 2);
        assert!(pairs.iter().any(|(id, name)| id == "glm-5" && name == "glm-5"));
        assert!(pairs.iter().any(|(id, name)| id == "deepseek-v4" && name == "DeepSeek V4"));
    }

    #[test]
    fn model_pairs_skips_non_chat_models() {
        let items = vec![
            json!({ "id": "glm-5" }),
            json!({ "id": "text-embedding-3-large" }),
            json!({ "id": "gpt-image-1" }),
            json!({ "id": "whisper-1" }),
        ];
        let pairs = model_pairs(&items);
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].0, "glm-5");
    }

    /// 登录页只认这四个端口，改多了会被它判成「请求不可用」。
    #[tokio::test]
    async fn callback_redirect_matches_croli_allowlist() {
        let (listener, redirect) = bind_callback().await.expect("绑回调端口");
        let port = listener.local_addr().unwrap().port();
        assert!(CALLBACK_PORTS.contains(&port), "端口 {port} 不在白名单里");
        assert_eq!(redirect, format!("http://127.0.0.1:{port}/callback"));
    }

    /// 浏览器会先建一条空连接、可能再来要 favicon，真正带 code 的那条不能因此丢掉。
    #[tokio::test]
    async fn callback_ignores_preconnect_and_foreign_paths() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let id = format!("test-{}", port);
        let state = "state-abc".to_string();
        lock_logins().insert(
            id.clone(),
            Login {
                verifier: "v".into(),
                state: state.clone(),
                redirect: format!("http://127.0.0.1:{port}/callback"),
                page: String::new(),
                expires_at_ms: crate::paths::now_ms() + 60_000,
                code: None,
                error: None,
                done: false,
                exchanging: false,
            },
        );
        let handle = tokio::spawn(accept_callback(listener, id.clone(), state.clone()));

        // 1) 预连接后立刻断开
        let first = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        drop(first);

        // 2) 无关路径
        let mut noise = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        noise
            .write_all(b"GET /favicon.ico HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .unwrap();
        let mut sink = [0u8; 64];
        let _ = noise.read(&mut sink).await;

        // 3) 真正的回调
        let mut real = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let request = format!("GET /callback?code=abc123&state={state} HTTP/1.1\r\nHost: x\r\n\r\n");
        real.write_all(request.as_bytes()).await.unwrap();
        let mut page = [0u8; 256];
        let _ = real.read(&mut page).await;

        handle.await.unwrap();
        let map = lock_logins();
        let session = map.get(&id).expect("会话还在");
        assert_eq!(session.code.as_deref(), Some("abc123"));
        assert!(session.error.is_none(), "{:?}", session.error);
    }
}
