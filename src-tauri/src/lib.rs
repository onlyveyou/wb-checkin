//! Tauri 层：命令注册、后台自动签到调度。
//!
//! 设计取舍：不启动任何本地 HTTP 服务，前端只通过 IPC 调用命令。
//! 这样就没有「本地端口无鉴权、可被同机进程或网页调用」的攻击面。

mod api;
#[cfg(target_os = "macos")]
mod axdrive;
// 非 macOS（当前是 Windows）的界面自动化：用 UI Automation 实现，
// 接口与 macOS 版一致，内部实现各自独立。
#[cfg(not(target_os = "macos"))]
#[path = "axdrive_windows.rs"]
mod axdrive;
mod antigravity;
mod loomy;
// Croli：读它本地已配好的通道，按勾选写进 WorkBuddy 模型列表。
mod croli;
// 内置网关配置的增量合并：升级时把模板新增的免费渠道/模型补进用户配置。
mod config_merge;
mod credits;
mod doubao;
// 「哪类模型报的错」的统一记录：本进程 + 8901 网关两路来源合并给前端。
mod errors;
mod ferry;
mod freehub;
mod growth;
mod localai;
// 蚂蚁数科 MaaS：只读查看 Token Plan 用量与邀请信息，不做反代。
mod maas;
// MegaSeek：每日 100M Token 免费额度，网页登录保存 profile、生成 / 保存 Key 并配置模型。
mod megaseek;
mod logs;
#[cfg(target_os = "macos")]
mod menubar;
// WorkBuddy 模型清单的兜底清理：渠道没开启，就不该在列表里留下它的模型。
mod models;
mod oauth;
mod orcaterm;
mod paths;
// 启动授权引导：列出真正需要的系统权限并把人送到对应的系统设置页。
mod permissions;
mod profile;
mod quota;
mod store;
mod switch;
mod sysmon;
// 软件内更新：检查 / 下载 / 签名校验 / 替换安装。
mod update;
mod wbai;

use serde_json::{json, Value};
use update::{update_app_version, update_check, update_install};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use tauri::{
    menu::{IsMenuItem, Menu, MenuItem, PredefinedMenuItem},
    menu::MenuEvent,
    tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent},
    AppHandle, Emitter, LogicalPosition, LogicalSize, Manager, WebviewUrl, WebviewWindow,
    WebviewWindowBuilder, WindowEvent,
};

/// 托盘 id：菜单栏标题要按 id 找回来，改这里就够。
pub(crate) const TRAY_ID: &str = "main-tray";
/// 网速单独占一个菜单栏图标，避免两行文字把硬盘指标挤走。
///
/// 只对 macOS 有意义 —— Windows 的系统托盘没有文字区，网速改为在
/// 气泡提示与右键菜单里显示（见 `tray_metrics_update`）。
#[cfg(target_os = "macos")]
pub(crate) const NET_TRAY_ID: &str = "net-tray";

/// 单轮闸：签到过程会反复读改写 accounts.json，同一时刻只允许一个签到流程在跑，
/// 否则后台调度与手动签到交叠可能互相覆盖写入。
static CYCLE_RUNNING: AtomicBool = AtomicBool::new(false);

struct CycleGuard;

impl CycleGuard {
    fn acquire() -> Option<Self> {
        CYCLE_RUNNING
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| CycleGuard)
    }
}

impl Drop for CycleGuard {
    fn drop(&mut self) {
        CYCLE_RUNNING.store(false, Ordering::SeqCst);
    }
}

fn display_name(account: &Value) -> String {
    store::get_str(account, "nickname")
        .or_else(|| store::get_str(account, "email"))
        .or_else(|| store::get_str(account, "uid"))
        .unwrap_or_else(|| "未知账号".to_string())
}

/// 跑一个账号的签到，落库并写日志。返回给前端的单条结果。
async fn perform(account: Value) -> Value {
    let id = store::get_str(&account, "id").unwrap_or_default();
    let label = display_name(&account);

    // 今天已经签过（成功或已签）的账号不再发签到请求：避免重复提交，也让重复点击
    // 「全部签到」与当天的自动兜底都成为空操作。今天签失败过的仍允许重试。
    let today = paths::today_local();
    if store::get_str(&account, "last_checkin_date").as_deref() == Some(today.as_str())
        && store::get_str(&account, "last_checkin_result")
            .map(|result| result != "error")
            .unwrap_or(false)
    {
        return json!({
            "id": id,
            "label": label,
            "ok": true,
            "result": "already",
            "message": "今日已签到，无需重复签到",
            "resynced": false,
        });
    }

    let mut outcome = api::checkin_account(&account).await;
    let mut resynced = false;

    // 刷新链被客户端轮换掉后，账号库里的副本必然失效（12153 / invalid_grant）。
    // 若官方客户端此刻登录的正是这个账号，把它的最新凭证同步回来再试一次即可，
    // 不必让用户重新登录。客户端登录的是别的账号时同步会失败，保持原错误。
    if outcome.get("ok").and_then(Value::as_bool) != Some(true) {
        let message = outcome.get("message").and_then(Value::as_str).unwrap_or_default();
        let uid = store::get_str(&account, "uid").unwrap_or_default();
        if api::chain_dead(message)
            && !uid.is_empty()
            && store::chain_owner(&account) == store::OWNER_CLIENT
            && switch::sync_from_client(&id, &uid).is_ok()
        {
            if let Some(fresh) = store::load_accounts()
                .into_iter()
                .find(|candidate| store::get_str(candidate, "id").as_deref() == Some(id.as_str()))
            {
                outcome = api::checkin_account(&fresh).await;
                resynced = true;
            }
        }
    }

    let ok = outcome.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let result = outcome
        .get("result")
        .and_then(Value::as_str)
        .unwrap_or("error")
        .to_string();
    let mut message = outcome
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if resynced && !ok {
        message = format!("{message}（已从客户端重同步 token 后重试）");
    }

    if let Some(patch) = outcome.get("patch") {
        let _ = store::apply_patch(&id, patch);
    }
    store::record_checkin(&id, &result, &message);
    logs::append(&id, &label, &result, &message);

    json!({
        "id": id,
        "label": label,
        "ok": ok,
        "result": result,
        "message": message,
        "resynced": resynced,
    })
}

/// 签到之后顺手处理成长中心，把结果挂到签到条目上并写一条日志。
///
/// 只做旅行（领奖/再次出发）与任务领奖，不碰盲盒。任何一项失败都不影响签到结果，
/// 因此这里不改 `item.ok`，只多挂一个 `growth` 字段。
async fn attach_growth(account: &Value, mut item: Value) -> Value {
    let outcome = growth::run_auto(account).await;
    let growth = growth_item(account, &outcome);

    let message = growth.get("message").and_then(Value::as_str).unwrap_or("");
    if !message.is_empty() {
        let id = store::get_str(account, "id").unwrap_or_default();
        let label = display_name(account);
        logs::append(&id, &label, "growth", &format!("成长 · {message}"));
    }

    if let Some(object) = item.as_object_mut() {
        object.insert("growth".to_string(), growth);
    }
    item
}

/// 跑一轮：所有账号依次签到。`app` 存在时逐条推送进度。
///
/// `with_growth` 为真时，每个账号签到之后顺手跑成长中心（旅行 + 任务）。只有自动
/// 调度会传 true：手动「一键签到」保持只签到，不让一次点击被成长中心拖长。
async fn run_cycle(app: Option<tauri::AppHandle>, with_growth: bool) -> Value {
    let Some(_guard) = CycleGuard::acquire() else {
        return json!({
            "total": 0, "succeeded": 0, "failed": 0, "items": [],
            "skipped": true, "finishedAt": paths::now_ms(),
        });
    };

    let accounts = store::load_accounts();
    let total = accounts.len();
    let mut items = Vec::with_capacity(total);
    let mut succeeded = 0usize;

    for (index, account) in accounts.into_iter().enumerate() {
        let mut item = perform(account.clone()).await;
        if with_growth {
            item = attach_growth(&account, item).await;
        }
        if item.get("ok").and_then(Value::as_bool) == Some(true) {
            succeeded += 1;
        }
        if let Some(handle) = app.as_ref() {
            let _ = handle.emit(
                "checkin://progress",
                json!({ "index": index + 1, "total": total, "item": item }),
            );
        }
        items.push(item);
    }

    let summary = json!({
        "total": total,
        "succeeded": succeeded,
        "failed": total.saturating_sub(succeeded),
        "items": items,
        "finishedAt": paths::now_ms(),
    });

    if let Some(handle) = app.as_ref() {
        let _ = handle.emit("checkin://finished", summary.clone());
    }
    // 签到结果马上反映到菜单栏那两行上，不用等下一轮轮询
    #[cfg(target_os = "macos")]
    tray_overview_refresh();
    summary
}

/// 条件满足时跑一轮；开关关闭或没有账号时直接跳过。
///
/// 国际版（workbuddyAI）账号也在这轮里一起签：与国内账号共用自动签到总开关和
/// 兜底时刻，任一集合为空都不影响另一个。
async fn run_scheduled(app: &tauri::AppHandle) {
    let config = paths::load_config();
    if !config.auto_enabled {
        return;
    }
    if !store::load_accounts().is_empty() {
        let _ = run_cycle(Some(app.clone()), config.auto_growth).await;
    }
    if wbai::has_accounts() {
        let _ = wbai::checkin_all().await;
    }
}

/// 后台调度：启动即签 + 每日兜底。
///
/// 签到一天只有一次机会，所以不做高频轮询：启动后先跑一轮覆盖当天，此后每天到达
/// 兜底时刻再跑一轮。兜底判定用墙钟比较而非「睡到目标时刻」的定时器，因此系统睡眠
/// 唤醒后也能正确补上；30 秒的检查粒度同时让配置改动（开关、时刻）半分钟内生效。
fn spawn_scheduler(app: tauri::AppHandle) {
    tauri::async_runtime::spawn(async move {
        // 给窗口和首屏留出加载时间，避免启动瞬间与界面渲染抢资源
        tokio::time::sleep(std::time::Duration::from_secs(8)).await;

        // 第一轮：启动即签
        run_scheduled(&app).await;

        // 启动时若今天的兜底时刻已过，当天的名额已被这次启动覆盖，不再补跑；
        // 若还没到则留空，等时刻到了再跑一次，这样「启动」与「兜底」各算一次。
        let config = paths::load_config();
        let mut last_backup_day = if paths::today_reached(config.backup_hour, config.backup_minute) {
            paths::today_local()
        } else {
            String::new()
        };

        loop {
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;

            // 菜单栏那两行数据跟着这个节拍走：跨天后「今日已签」要归零，
            // 别等到用户手动签到才更新。
            #[cfg(target_os = "macos")]
            tray_overview_refresh();

            let config = paths::load_config();
            let today = paths::today_local();
            if paths::today_reached(config.backup_hour, config.backup_minute)
                && today != last_backup_day
            {
                run_scheduled(&app).await;
                last_backup_day = today;
            }
        }
    });
}

// ---------------------------------------------------------------------------
// 命令
// ---------------------------------------------------------------------------

#[tauri::command]
fn list_accounts() -> Vec<Value> {
    store::view_all()
}

#[tauri::command]
fn store_paths() -> Value {
    json!({
        "dataDir": paths::data_dir().to_string_lossy(),
        "accounts": paths::accounts_file().to_string_lossy(),
        "logs": paths::logs_file().to_string_lossy(),
        "config": paths::config_file().to_string_lossy(),
    })
}

#[tauri::command]
fn add_account(
    uid: Option<String>,
    nickname: Option<String>,
    access_token: String,
    refresh_token: Option<String>,
    domain: Option<String>,
) -> Result<String, String> {
    store::add_manual(uid, nickname, access_token, refresh_token, domain)
}

#[tauri::command]
fn import_local_accounts() -> Value {
    store::import_local()
}

#[tauri::command]
fn delete_account(id: String) -> Result<(), String> {
    store::remove(&id)
}

#[tauri::command]
fn get_config() -> paths::AppConfig {
    paths::load_config()
}

#[tauri::command]
fn set_config(
    auto_enabled: bool,
    backup_hour: u32,
    backup_minute: u32,
    auto_growth: Option<bool>,
    free_model: Option<String>,
    client_auth_file: Option<String>,
    client_app_path: Option<String>,
) -> Result<paths::AppConfig, String> {
    // 先读后改：配置里还有本地 AI 监控等本命令不负责的字段，
    // 直接构造新结构会把它们重置成默认值。
    let mut config = paths::load_config();
    config.auto_enabled = auto_enabled;
    config.backup_hour = backup_hour;
    config.backup_minute = backup_minute;
    if let Some(auto_growth) = auto_growth {
        config.auto_growth = auto_growth;
    }
    if let Some(free_model) = free_model {
        config.free_model = free_model;
    }
    // 客户端路径留空 = 自动探测，所以空字符串是有效值，不能当「未提供」跳过。
    if let Some(client_auth_file) = client_auth_file {
        config.client_auth_file = client_auth_file;
    }
    if let Some(client_app_path) = client_app_path {
        config.client_app_path = client_app_path;
    }
    let config = config.normalized();
    paths::save_config(&config)?;
    Ok(config)
}

#[tauri::command]
fn get_logs(limit: Option<usize>) -> Vec<Value> {
    logs::list(limit.unwrap_or(80).min(500))
}

/// 即时采一次硬盘与内存，供面板首帧填充。
///
/// 网速与 CPU 要两次采样求差，这里给 `null`，由 `sysmon` 的常驻线程每秒补上。
#[tauri::command]
fn sys_metrics() -> Value {
    sysmon::snapshot()
}

/// 改菜单栏显示项，立即生效。
///
/// 勾选写进配置（重启后保留），同时更新 `sysmon` 里的位图，下一次采样就按新
/// 勾选拼标题 —— 不用重启，也不用等配置重新加载。
#[tauri::command]
fn set_menubar_items(app: AppHandle, items: Vec<String>) -> Result<paths::AppConfig, String> {
    let mut config = paths::load_config();
    config.menubar_items = sysmon::normalize(&items);
    let config = config.normalized();
    paths::save_config(&config)?;
    sysmon::set_items(&config.menubar_items);
    // 弹出菜单里「内存占用明细」这一组只在勾了内存时存在，勾选变化得重建菜单。
    rebuild_tray_menus(&app)?;
    Ok(config)
}

#[tauri::command]
async fn checkin_one(id: String) -> Value {
    let Some(_guard) = CycleGuard::acquire() else {
        return json!({
            "ok": false,
            "result": "error",
            "message": "已有签到任务在进行中，请稍候再试",
        });
    };

    let Some(account) = store::load_accounts()
        .into_iter()
        .find(|account| store::get_str(account, "id").as_deref() == Some(id.as_str()))
    else {
        return json!({ "ok": false, "result": "error", "message": "账号不存在" });
    };
    perform(account).await
}

#[tauri::command]
async fn checkin_all(app: tauri::AppHandle) -> Value {
    run_cycle(Some(app), false).await
}

// ---------------------------------------------------------------------------
// 独立授权登录
//
// 与「从本机导入」的区别：不读官方客户端的登录态文件，每个账号各自走一次官方
// 授权，所以不受「客户端同一时刻只能登录一个账号」的限制。
// ---------------------------------------------------------------------------

#[tauri::command]
async fn oauth_login_start() -> Result<Value, String> {
    oauth::start().await
}

#[tauri::command]
fn oauth_login_open(login_id: String) -> Result<(), String> {
    oauth::open_login_page(&login_id)
}

#[tauri::command]
async fn oauth_login_poll(login_id: String) -> Value {
    oauth::poll(&login_id).await
}

#[tauri::command]
fn oauth_login_cancel(login_id: String) -> bool {
    oauth::cancel(&login_id)
}

// ---------------------------------------------------------------------------
// 积分查询
//
// 只读接口：查余额不会消耗积分，也不影响签到。
// ---------------------------------------------------------------------------

/// 把积分查询结果整理成一条前端记录，并顺带落库刷新后的 token。
fn credits_item(account: &Value, outcome: &Value) -> Value {
    let id = store::get_str(account, "id").unwrap_or_default();

    // patch 里是新 token，属于账号库内部数据，不能随结果交给前端。
    if let Some(patch) = outcome.get("patch").filter(|value| !value.is_null()) {
        let _ = store::apply_patch(&id, patch);
    }

    let mut item = json!({ "id": id, "label": display_name(account) });
    if let (Some(target), Some(source)) = (item.as_object_mut(), outcome.as_object()) {
        for (key, value) in source {
            if key == "patch" {
                continue;
            }
            target.insert(key.clone(), value.clone());
        }
    }
    item
}

#[tauri::command]
async fn fetch_credits_one(id: String) -> Value {
    let Some(account) = store::load_accounts()
        .into_iter()
        .find(|account| store::get_str(account, "id").as_deref() == Some(id.as_str()))
    else {
        return json!({ "ok": false, "message": "账号不存在" });
    };

    credits_item(&account, &credits::fetch(&account).await)
}

/// 查所有账号的积分。串行执行：账号数量少，比起并发更在意不把网关打疼。
#[tauri::command]
async fn fetch_credits_all() -> Value {
    let accounts = store::load_accounts();
    let mut items = Vec::with_capacity(accounts.len());

    for account in &accounts {
        let outcome = credits::fetch(account).await;
        items.push(credits_item(account, &outcome));
    }

    json!({
        "total": accounts.len(),
        "items": items,
        "finishedAt": paths::now_ms(),
    })
}

// ---------------------------------------------------------------------------
// 账号切换
//
// 会覆写官方客户端的登录态；restart 为真时还会关闭并重启客户端。
// 界面必须在执行前把这些后果讲清楚。
// ---------------------------------------------------------------------------

#[tauri::command]
fn switch_preflight() -> Value {
    switch::preflight()
}

/// 客户端路径诊断：列出扫到的数据目录与登录态文件，供界面上手选。
///
/// 自动探测在 Windows 上依赖「目录名猜得中」，猜空时用户只能干看着一条路径。
/// 这个命令把探测过程摊开，让用户点一下就能定下来。
#[tauri::command]
fn probe_client_paths() -> Value {
    switch::probe()
}

#[tauri::command]
async fn switch_to_account(
    id: String,
    restart: bool,
    keep_session: bool,
    credits_only: Option<bool>,
    force: Option<bool>,
) -> Result<Value, String> {
    switch::switch_account(
        &id,
        restart,
        keep_session,
        credits_only.unwrap_or(false),
        force.unwrap_or(false),
    )
    .await
}

// ---------------------------------------------------------------------------
// 分层快照
//
// 一个账号一套现场（L1 登录态 / L2 用户目录 / L3 Chromium 会话 / L4 侧边栏与
// 当前会话路由）。切换时成套换回去，会话才不会因为换号而消失。
// ---------------------------------------------------------------------------

#[tauri::command]
fn profile_list() -> Value {
    profile::list()
}

/// 保存"当前登录账号"的现场。
///
/// 客户端在跑时 session 目录仍在被写，直接拷会拿到半份 Cookies。这里默认
/// `auto_close`：先优雅退出客户端，存完再拉起来——否则用户得先手动 ⌘Q，
/// 而按钮就在客户端旁边，这一步几乎必然被忘掉。
#[tauri::command]
async fn profile_save(auto_close: Option<bool>) -> Result<Value, String> {
    let auto = auto_close.unwrap_or(true);
    let mut closed = false;

    if switch::client_running() {
        if !auto {
            return Err("WorkBuddy 正在运行，请先退出客户端再保存现场".to_string());
        }
        switch::close_client(20)?;
        closed = true;
    }

    let uid = profile::current_uid().ok_or_else(|| "读不到当前登录账号".to_string())?;
    let saved = profile::save(&uid, &profile::label_of(&uid));

    // 存完（无论成败）都把客户端拉回来：失败时用户至少还在客户端里，
    // 不至于对着一个被关掉的窗口发呆。
    if closed {
        let _ = switch::launch_client();
    }

    let mut meta = saved?;
    if let Some(object) = meta.as_object_mut() {
        object.insert("restarted".to_string(), Value::Bool(closed));
    }
    Ok(meta)
}

#[tauri::command]
fn profile_delete(uid: String) -> Result<(), String> {
    profile::delete(&uid)
}

/// 当前「谁在登录」与「谁在付费」。
///
/// 直接读官方登录态文件：`account.uid` 是登录身份，accessToken 的 JWT `sub` 是付费账号。
/// 用「只换额度」切过之后两者不同，界面需要分开显示。
#[tauri::command]
fn current_identity() -> Value {
    switch::identity()
}

// ---------------------------------------------------------------------------
// 成长中心（旅行 / 盲盒 / 任务领奖）
//
// 三个动作各自独立容错，单项失败不影响其余项。遇凭证失效刷新一次后重跑。
// ---------------------------------------------------------------------------

fn growth_item(account: &Value, outcome: &Value) -> Value {
    let id = store::get_str(account, "id").unwrap_or_default();
    let label = display_name(account);
    if let Some(patch) = outcome.get("patch") {
        let _ = store::apply_patch(&id, patch);
    }
    let ok = outcome.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let message = ["travel", "lottery", "tasks"]
        .iter()
        .filter_map(|key| {
            outcome
                .get(*key)
                .and_then(|item| item.get("message"))
                .and_then(Value::as_str)
        })
        .collect::<Vec<_>>()
        .join("；");
    json!({
        "id": id,
        "label": label,
        "ok": ok,
        "message": message,
        "travel": outcome.get("travel").cloned().unwrap_or(Value::Null),
        "lottery": outcome.get("lottery").cloned().unwrap_or(Value::Null),
        "tasks": outcome.get("tasks").cloned().unwrap_or(Value::Null),
    })
}

#[tauri::command]
async fn growth_run_one(id: String) -> Value {
    let Some(account) = store::load_accounts()
        .into_iter()
        .find(|account| store::get_str(account, "id").as_deref() == Some(id.as_str()))
    else {
        return json!({ "ok": false, "message": "账号不存在" });
    };
    growth_item(&account, &growth::run(&account).await)
}

/// 所有账号依次跑一轮。账号之间留 1 秒间隔，避免把上游打急。
#[tauri::command]
async fn growth_run_all() -> Value {
    let accounts = store::load_accounts();
    let mut items = Vec::with_capacity(accounts.len());
    let mut succeeded = 0usize;

    for (index, account) in accounts.iter().enumerate() {
        if index > 0 {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        let outcome = growth::run(account).await;
        let item = growth_item(account, &outcome);
        if item.get("ok").and_then(Value::as_bool) == Some(true) {
            succeeded += 1;
        }
        items.push(item);
    }

    json!({
        "total": accounts.len(),
        "succeeded": succeeded,
        "failed": accounts.len().saturating_sub(succeeded),
        "items": items,
        "finishedAt": paths::now_ms(),
    })
}

// ---------------------------------------------------------------------------
// 待体验任务
//
// 成长中心的「体验类」任务（召唤某个专家对话一次、读一篇文档…）没法由接口代做：
// 进度只随客户端里的真实行为增长。能自动做的是三件：接取任务、把待办列出来、
// 做完之后把奖励领掉。这里负责中间那件——把清单交给界面，一键跳到对应页面。
// ---------------------------------------------------------------------------

#[tauri::command]
async fn growth_pending() -> Value {
    let accounts = store::load_accounts();
    let mut items = Vec::with_capacity(accounts.len());

    for (index, account) in accounts.iter().enumerate() {
        if index > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        }
        let outcome = growth::pending_only(account).await;
        items.push(json!({
            "id": store::get_str(account, "id"),
            "label": display_name(account),
            "ok": outcome.get("ok").and_then(Value::as_bool).unwrap_or(false),
            "message": outcome.get("message").cloned().unwrap_or(Value::Null),
            "tasks": outcome.get("pending").cloned().unwrap_or_else(|| json!([])),
        }));
    }

    json!({ "accounts": items })
}

/// 交给系统默认程序打开一个链接或文件。
///
/// macOS 用 `open`；Windows **必须**走 `ShellExecuteW`，不能用 `cmd /C start`：
/// cmd 把未加引号的 `&` 当命令分隔符，而登录地址恰恰是
/// `https://…/login?platform=workbuddy&state=<uuid>` —— 交给 cmd 会在 `&` 处截断，
/// 浏览器只拿到不带 state 的地址（表现为「登录链接不一样、点完登录永远等不到结果」）。
/// `Command::args` 只在参数含空格/制表符/引号时才加引号，`&` 不在其列，所以这条路修不了。
pub(crate) fn open_external(url: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(url)
            .spawn()
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

        let wide = |text: &str| -> Vec<u16> {
            text.encode_utf16().chain(std::iter::once(0)).collect()
        };
        let operation = wide("open");
        let target = wide(url);
        // SAFETY: 两个字符串都以 NUL 结尾且在调用期间存活；目录与参数允许为 NULL。
        let result = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                operation.as_ptr(),
                target.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        // ShellExecuteW 的返回值 >32 才算成功，其余是错误码。
        if result as isize <= 32 {
            return Err(format!(
                "打开链接失败（ShellExecuteW 返回 {}）",
                result as isize
            ));
        }
        Ok(())
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = url;
        Err("当前平台不支持打开外部链接".to_string())
    }
}

/// 打开一个链接（客户端 deeplink 或站内地址）。只放行这两种，避免变成任意命令入口。
#[tauri::command]
fn open_link(url: String) -> Result<(), String> {
    let target = url.trim();
    if !(target.starts_with("workbuddy://") || target.starts_with("https://www.workbuddy.cn/")) {
        return Err("只允许打开客户端链接与 workbuddy.cn 站内地址".to_string());
    }
    open_external(target)
}

// ---------------------------------------------------------------------------
// 辅助功能驱动（界面自动化）
//
// 只用于把「召唤专家」这类必须发生在客户端里的动作替你点一下。授权归用户所有，
// 未授权时本模块只回报状态，不做任何事。
// ---------------------------------------------------------------------------

/// 授权与客户端存活状态。
#[tauri::command]
fn ax_status() -> Value {
    axdrive::status()
}

/// dump 客户端窗口树，写 `~/.wb-checkin/ax-dump.txt`。
#[tauri::command]
fn ax_probe() -> Result<Value, String> {
    axdrive::probe()
}

/// 跳到系统设置的辅助功能面板。
#[tauri::command]
fn ax_open_settings() -> Result<(), String> {
    axdrive::open_settings()
}

/// 弹一次系统授权提示，再回到当前状态。
#[tauri::command]
fn ax_request_trust() -> Value {
    axdrive::request_trust()
}

/// 启动授权引导：需要的系统权限清单与当前状态（Windows 为空清单）。
#[tauri::command]
fn permissions_status() -> Value {
    permissions::status()
}

/// 跳到对应权限的系统设置面板。`id` 取 `permissions_status` 返回的条目 id。
#[tauri::command]
fn permissions_open(id: String) -> Result<(), String> {
    permissions::open_settings(&id)
}

/// 清掉旧的辅助功能授权记录并重启 App：旧 adhoc 构建留下的 TCC 条目按
/// 旧 cdhash 绑定，系统设置里开关开着也对当前版本无效，只能删掉重勾。
#[tauri::command]
fn permissions_reset_accessibility(app: tauri::AppHandle) -> Result<(), String> {
    permissions::reset_accessibility()?;
    app.restart()
}

/// 体验专家任务：完整走一遍「打开专家页 → 召唤 → 说一句话 → 等回复 → 回查进度」。
///
/// 专家 id 从任务的 `jump_url` 里取（可能是直接 deeplink，也可能是站内中转页里
/// 二次编码的 `deeplink` 参数）。链接里没有 expertId 的任务 —— 关注公众号、
/// 授权连接器、资料库 —— 返回 `skipped` 而不是报错：这不是失败，是「这个任务
/// 得你自己去」，界面据此退回「只打开链接」。
///
/// 界面自动化只负责「让对话发生」。**任务算不算完成必须回头问服务端** ——
/// 进度是从真实对话反推的，消息发出去不等于服务端认账。只报「已发送」就宣布
/// 成功是错的（0.10.6 就是这么误报的），所以这里发完还要盯着 `task_state` 变。
///
/// 必须走阻塞线程：界面驱动那一串是固定 sleep 加元素轮询，放在异步执行器上
/// 会把其它命令一起堵住。
#[tauri::command]
async fn ax_run_expert(
    jump_url: String,
    title: String,
    code: String,
    account: Option<String>,
) -> Result<Value, String> {
    let Some(expert) = growth::expert_id_from_url(&jump_url) else {
        return Ok(json!({
            "skipped": true,
            "note": "这个任务的链接里没有专家 id（只到专家广场），自动做不了，自己去客户端里点一下",
        }));
    };

    // 账号先对上，再动手。客户端只认自己当前登录的那个号：在别的号上召唤、发问，
    // 进度记在别的号头上，这条任务永远不会消失 —— 之前「做了也没完成」就是这里。
    // 传了 account 就只认它，**不要回落到第一个账号**（否则回查的又是别人的进度）。
    let accounts = store::load_accounts();
    let picked = account
        .filter(|id| !id.is_empty())
        .and_then(|id| {
            accounts
                .iter()
                .find(|item| store::get_str(item, "id").as_deref() == Some(id.as_str()))
                .cloned()
        });
    if let Some(picked) = &picked {
        let want = display_name(picked);
        if let Some(live) = axdrive::client_account() {
            if want != live {
                axdrive::note(&format!(
                    "[button] 账号不一致：任务属于 {want}，客户端登录的是 {live}，不自动做"
                ));
                return Ok(json!({
                    "skipped": true,
                    "note": format!(
                        "这条任务属于账号 {want}，但客户端现在登录的是 {live}。在客户端里切到 {want} 再做，否则进度记到另一个号上，任务不会消失。"
                    ),
                }));
            }
        }
    }

    let ask = expert_prompt(&title);
    axdrive::note(&format!("[button] 点了「去体验」：{title} → {expert}"));
    let outcome = tauri::async_runtime::spawn_blocking(move || axdrive::run_expert(&expert, &ask))
        .await
        .map_err(|error| format!("自动化线程异常退出：{error}"))?;
    if let Err(error) = &outcome {
        axdrive::note(&format!("[button] 自动化失败：{error}"));
    }
    let outcome = outcome?;

    let Some(picked) = picked else {
        return Ok(json!({
            "skipped": false,
            "model": outcome["model"],
            "steps": outcome["steps"],
            "completed": false,
            "note": "本机没有账号，没法回查进度",
        }));
    };

    // 助手回复要几十秒才结束，进度也是那时才动。每 5 秒问一次，最多等 100 秒。
    let mut state = growth::task_state(&picked, &code).await;
    let mut waited = 0u64;
    while !state["done"].as_bool().unwrap_or(false) && waited < 100 {
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        waited += 5;
        state = growth::task_state(&picked, &code).await;
    }

    let mut result = outcome;
    if let Some(object) = result.as_object_mut() {
        object.insert("skipped".to_string(), json!(false));
        object.insert("completed".to_string(), json!(state["done"]));
        object.insert("progress".to_string(), state);
        object.insert("waited".to_string(), json!(waited));
    }
    Ok(result)
}

/// 任务标题 → 一句自然的提问。
///
/// 标题形如「体验「中国电商运营专家」」，去掉包装再问一句最省事；包装没去掉就
/// 原样用，反正只要是一句真话，服务端不会因为措辞不认账。
fn expert_prompt(title: &str) -> String {
    let trimmed = title.trim();
    let bare = trimmed
        .strip_prefix("体验")
        .unwrap_or(trimmed)
        .trim()
        .trim_matches(|c: char| matches!(c, '「' | '」' | '“' | '”' | '"' | '《' | '》' | '\''))
        .trim();
    let name = if bare.is_empty() { trimmed } else { bare };
    format!("你好，{name}能帮我做哪些事？用一句话说明就行。")
}

// ---------------------------------------------------------------------------
// 积分趋势
//
// 官方 `get-user-request-usage` 直接返回最近 30 天的逐请求明细，日汇总在本地做。
// 每次成功查询都落一份缓存，界面首屏可以先用缓存渲染，不必等网络。
// ---------------------------------------------------------------------------

fn usage_cache_file() -> std::path::PathBuf {
    paths::data_dir().join("usage-cache.json")
}

fn save_usage_cache(payload: &Value) {
    if let Ok(text) = serde_json::to_string(payload) {
        let _ = paths::write_private(&usage_cache_file(), &text);
    }
}

#[tauri::command]
fn usage_cached() -> Value {
    std::fs::read_to_string(usage_cache_file())
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .unwrap_or_else(|| json!({ "accounts": [], "days": [], "cached": true }))
}

#[tauri::command]
async fn fetch_usage_all() -> Value {
    let accounts = store::load_accounts();
    let mut items = Vec::with_capacity(accounts.len());
    let mut aggregated: std::collections::BTreeMap<String, f64> = std::collections::BTreeMap::new();

    for account in &accounts {
        let outcome = credits::fetch_usage(account).await;
        if let (Some(patch), Some(id)) = (
            outcome.get("patch"),
            store::get_str(account, "id"),
        ) {
            let _ = store::apply_patch(&id, patch);
        }
        if outcome.get("ok").and_then(Value::as_bool) == Some(true) {
            if let Some(days) = outcome.get("days").and_then(Value::as_array) {
                for day in days {
                    if let (Some(date), Some(credit)) = (
                        day.get("date").and_then(Value::as_str),
                        day.get("credit").and_then(Value::as_f64),
                    ) {
                        *aggregated.entry(date.to_string()).or_insert(0.0) += credit;
                    }
                }
            }
        }
        items.push(json!({
            "id": store::get_str(account, "id").unwrap_or_default(),
            "label": display_name(account),
            "ok": outcome.get("ok").cloned().unwrap_or(json!(false)),
            "message": outcome.get("message").cloned().unwrap_or(Value::Null),
            "today": outcome.get("today").cloned().unwrap_or(json!(0.0)),
            "week": outcome.get("week").cloned().unwrap_or(json!(0.0)),
            "month": outcome.get("month").cloned().unwrap_or(json!(0.0)),
            "requests": outcome.get("requests").cloned().unwrap_or(json!(0)),
            "days": outcome.get("days").cloned().unwrap_or(json!([])),
        }));
    }

    let days: Vec<Value> = aggregated
        .into_iter()
        .map(|(date, credit)| json!({ "date": date, "credit": (credit * 100.0).round() / 100.0 }))
        .collect();

    let payload = json!({
        "accounts": items,
        "days": days,
        "finishedAt": paths::now_ms(),
    });
    save_usage_cache(&payload);
    payload
}

// ---------------------------------------------------------------------------
// 国内版免费模型上限（撞限反推）
//
// 国内免费模型（如 Hy4 flash 免费档）每日有按条数的上限，官方不公布数值。
// 客户端撞限时（6004 / HTTP 429）日志会留下 `SseMonitor qua.end` 记录，带
// 模型名；这时回查该账号当天这个模型的请求条数，把「撞限时已用条数」记为
// 样本。多次样本一致才可信，逻辑与 wbai 的 `quota` 共用一份存储。
// ---------------------------------------------------------------------------

/// 客户端当前登录的国内账号；认不出登录态时退回第一个账号。
fn domestic_active_account() -> Option<Value> {
    let accounts = store::load_accounts();
    if accounts.is_empty() {
        return None;
    }
    let who = switch::identity();
    if let Some(uid) = who.get("loginUid").and_then(Value::as_str) {
        if let Some(found) = accounts
            .iter()
            .find(|account| store::get_str(account, "uid").as_deref() == Some(uid))
        {
            return Some(found.clone());
        }
    }
    Some(accounts[0].clone())
}

fn find_json_key<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    match value {
        Value::Object(map) => {
            if let Some(found) = map.get(key) {
                return Some(found);
            }
            map.values().find_map(|child| find_json_key(child, key))
        }
        Value::Array(items) => items.iter().find_map(|child| find_json_key(child, key)),
        _ => None,
    }
}

/// 国内版产品配置里的限流降级行：`ModelRateLimitCap.lines[]` 的 `freeId` 与
/// 展示名。配置缓存在 `~/.workbuddy/cache/acc-product-config-v3-*.json`（取最新
/// 一份）；读不到时退回已知的 Hy4 flash 免费档，面板不至于空着。
fn domestic_rate_limit_models() -> Vec<(String, String)> {
    let fallback = vec![("hy4flash-free".to_string(), "Hy4 flash".to_string())];
    let cache = paths::home_dir().join(".workbuddy").join("cache");
    let Ok(entries) = std::fs::read_dir(&cache) else {
        return fallback;
    };
    let mut newest: Option<(std::time::SystemTime, std::path::PathBuf)> = None;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with("acc-product-config-v3-")
            || !name.ends_with(".json")
            || name.contains("-tpl-")
        {
            continue;
        }
        let Ok(modified) = entry.metadata().and_then(|meta| meta.modified()) else {
            continue;
        };
        if newest
            .as_ref()
            .map(|(best, _)| modified > *best)
            .unwrap_or(true)
        {
            newest = Some((modified, entry.path()));
        }
    }
    let Some((_, path)) = newest else {
        return fallback;
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return fallback;
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return fallback;
    };
    let Some(lines) = find_json_key(&value, "ModelRateLimitCap")
        .and_then(|cap| cap.get("lines"))
        .and_then(Value::as_array)
    else {
        return fallback;
    };
    let mut models: Vec<(String, String)> = Vec::new();
    for line in lines {
        let Some(free_id) = line.get("freeId").and_then(Value::as_str).map(str::trim) else {
            continue;
        };
        if free_id.is_empty() || models.iter().any(|(id, _)| id == free_id) {
            continue;
        }
        let name = line
            .get("displayName")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .unwrap_or(free_id)
            .to_string();
        models.push((free_id.to_string(), name));
    }
    if models.is_empty() {
        fallback
    } else {
        models
    }
}

/// 增量扫一次国内版客户端日志里的撞限（只读新增字节，不联网除非发现新 429）。
/// 前端定时调用；返回本次命中的模型数，> 0 时值得刷新一次额度展示。
#[tauri::command]
async fn workbuddy_quota_scan() -> Value {
    let Some(mut account) = domestic_active_account() else {
        return json!({ "hits": 0 });
    };
    let label = display_name(&account);
    if let Some(object) = account.as_object_mut() {
        object.insert("label".to_string(), json!(label));
    }
    let hits = quota::scan_workbuddy_client_logs(&account).await;
    json!({ "hits": hits })
}

/// 国内版免费模型上限面板：配置里的免费模型 + 撞限反推样本 + 今日已用条数。
#[tauri::command]
async fn workbuddy_quota() -> Value {
    let Some(account) = domestic_active_account() else {
        return json!({ "ok": false, "message": "还没有国内账号", "models": [] });
    };
    let (counts, usage_error) = match credits::today_model_counts(&account).await {
        Ok(counts) => (Some(counts), Value::Null),
        Err(error) => (None, json!(error)),
    };

    let sum_used = |counts: &Option<std::collections::BTreeMap<String, i64>>, id: &str| -> Option<i64> {
        counts.as_ref().map(|counts| {
            counts
                .iter()
                .filter(|(model, _)| credits::same_model(model, id))
                .map(|(_, count)| *count)
                .sum()
        })
    };

    let mut models: Vec<Value> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (id, name) in domestic_rate_limit_models() {
        models.push(json!({
            "id": id,
            "name": name,
            "usedToday": sum_used(&counts, &id),
            "observed": quota::observed("workbuddy", &id),
        }));
        seen.insert(id);
    }
    // 配置之外的模型也可能撞限（例如换了模型但产品配置缓存还没更新），有样本就列出
    for entry in quota::observed_all("workbuddy") {
        let Some(id) = entry.get("model").and_then(Value::as_str) else {
            continue;
        };
        if seen.contains(id) {
            continue;
        }
        let id = id.to_string();
        let mut observed = entry;
        if let Some(object) = observed.as_object_mut() {
            object.remove("model");
        }
        models.push(json!({
            "name": id.clone(),
            "usedToday": sum_used(&counts, &id),
            "observed": observed,
            "id": id,
        }));
        seen.insert(id);
    }

    json!({
        "ok": true,
        "account": display_name(&account),
        "models": models,
        "usageError": usage_error,
    })
}

// ---------------------------------------------------------------------------
// 本地 AI 监控（可选功能）
//
// 只读本机的推理后端与日志，不修改任何东西。功能默认关闭；关闭时后端不做
// 任何探测，不建连接、不读文件、不起进程。未部署本地 AI 的机器上打开也不会
// 报错，只会如实显示「没有服务在听」。
// ---------------------------------------------------------------------------

#[tauri::command]
async fn local_ai_status() -> Value {
    localai::status().await
}

#[tauri::command]
async fn local_ai_detect() -> Value {
    localai::detect().await
}

#[tauri::command]
fn local_ai_tail(file: String, lines: Option<usize>) -> Value {
    let config = paths::load_config().local_ai;
    localai::tail_log(&localai::log_dir(&config), &file, lines.unwrap_or(150))
}

#[tauri::command]
fn set_local_ai_config(
    enabled: bool,
    log_dir: String,
    smctemp_path: String,
) -> Result<paths::AppConfig, String> {
    localai::update_config(enabled, log_dir, smctemp_path)
}

/// 把本地 llama.cpp 后端一键写进 WorkBuddy 的模型列表。
#[tauri::command]
async fn local_ai_inject(port: u16) -> Result<Value, String> {
    localai::inject(port).await
}

/// 把本程序写进去的那条本地模型摘掉。
#[tauri::command]
fn local_ai_uninject(port: u16) -> Value {
    localai::uninject(port)
}

// ---------------------------------------------------------------------------
// 模型摆渡
//
// 这里是本应用唯一会开本地端口的模块：转发口只绑 127.0.0.1，口令一次一发，
// 任何带 Origin 的请求一律拒绝。管理动作全部走 IPC，前端不直接访问 HTTP。
// ---------------------------------------------------------------------------

#[tauri::command]
async fn ferry_status() -> Value {
    ferry::status().await
}

#[tauri::command]
async fn ferry_start() -> Result<Value, String> {
    ferry::start().await
}

#[tauri::command]
async fn ferry_stop() -> Result<Value, String> {
    ferry::stop().await
}

#[tauri::command]
async fn ferry_probe(model: Option<String>) -> Result<Value, String> {
    ferry::probe(model).await
}

#[tauri::command]
async fn ferry_refresh() -> Result<Value, String> {
    ferry::refresh().await
}

#[tauri::command]
async fn ferry_import() -> Result<Value, String> {
    ferry::import_models().await
}

#[tauri::command]
async fn ferry_selection(model: String, selected: bool) -> Result<Value, String> {
    ferry::selection(model, selected).await
}

#[tauri::command]
async fn ferry_set_proxy(enabled: bool) -> Result<Value, String> {
    ferry::set_proxy(enabled).await
}

#[tauri::command]
fn ferry_logs(lines: Option<usize>) -> Value {
    ferry::logs(lines.unwrap_or(120))
}

// ---------------------------------------------------------------------------
// 自定义模型（免费渠道）
//
// 渠道清单与 key 都在本机网关（127.0.0.1:8901）的 config.json 里，这里只是把它的
// /admin/api/* 转成 IPC。网关没装/没起时 state() 回 offline，面板显示提示而不是报错。
// ---------------------------------------------------------------------------

#[tauri::command]
async fn freehub_state() -> Value {
    freehub::state().await
}

#[tauri::command]
async fn freehub_save(name: String, patch: Value, create: Option<bool>) -> Result<Value, String> {
    freehub::save(&name, patch, create.unwrap_or(false)).await
}

#[tauri::command]
async fn freehub_delete(name: String) -> Result<Value, String> {
    freehub::remove(&name).await
}

#[tauri::command]
async fn freehub_tier(tier: String) -> Result<Value, String> {
    freehub::tier(&tier).await
}

#[tauri::command]
async fn freehub_test(name: String, model: Option<String>) -> Result<Value, String> {
    freehub::test(&name, model).await
}

/// 一键诊断：网关版本 / 注入结果 / 三平台登录态 / 日志尾部。面板复制用。
#[tauri::command]
async fn freehub_diagnostics() -> Value {
    freehub::diagnostics().await
}

/// 渠道自检：四个渠道各真发一次最小对话，逐条返回 通过 / 失败 / 跳过 + 原因。
#[tauri::command]
async fn freehub_selfcheck() -> Value {
    freehub::selfcheck().await
}

/// Any 里所有已配置渠道的每日可用性自检（当天缓存，force=true 强制重测）。
#[tauri::command]
async fn freehub_daily_check(force: Option<bool>) -> Value {
    freehub::daily_check(force.unwrap_or(false)).await
}

#[tauri::command]
async fn freehub_start(app: tauri::AppHandle) -> Result<Value, String> {
    let resource_dir = app.path().resource_dir().map_err(|e| e.to_string())?;
    freehub::start(&resource_dir).await
}

/// 登录类命令的统一兜底：网关没起、或跑着旧脚本（新接口 404）时自愈一次。
///
/// launchd 只在进程退出时重读脚本，覆盖文件不会让它重载 —— 升级后老进程里
/// 没有新路由，用户看到的就是「点登录豆包报未知接口」。这里重启网关再试一遍。
async fn gateway_retry<F, Fut>(app: &tauri::AppHandle, run: F) -> Result<Value, String>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<Value, String>>,
{
    let error = match run().await {
        Ok(value) => return Ok(value),
        Err(error) => error,
    };
    let stale = error.contains("网关无响应")
        || error.contains("未知接口")
        || error.contains("不允许的网关路径");
    if !stale {
        return Err(error);
    }
    eprintln!("[freehub] 网关疑似旧进程或未启动（{error}），重启后重试");
    let resource_dir = app.path().resource_dir().map_err(|e| e.to_string())?;
    if let Err(start_error) = freehub::start(&resource_dir).await {
        return Err(format!("{error}；重启网关也失败：{start_error}"));
    }
    run().await
}

/// 「申请 key」直达各家平台的注册页。与 open_link 分开：那条只放行 workbuddy 站内地址。
#[tauri::command]
fn freehub_open(url: String) -> Result<(), String> {
    freehub::open(&url)
}

// ---------------------------------------------------------------------------
// OrcaTerm 免费模型
//
// 凭据唯一事实来源是网关 config.json（WorkBuddy 也读它），这里只把网关的
// /admin/api/orcaterm/* 转成 IPC：登录由网关拉浏览器、进度由网关状态文件给，
// 本应用不另存一份 cookie。网关没起时 state() 回 offline，面板显示提示。
// ---------------------------------------------------------------------------

#[tauri::command]
async fn orcaterm_state() -> Value {
    orcaterm::state().await
}

/// 把 OrcaTerm 模型写进 WorkBuddy（面板按钮 + 启动时自动各调一次，幂等）。
#[tauri::command]
async fn orcaterm_inject_models() -> Result<String, String> {
    freehub::inject_workbuddy_models()
}

#[tauri::command]
async fn orcaterm_login(app: tauri::AppHandle) -> Result<Value, String> {
    gateway_retry(&app, || orcaterm::login()).await
}

#[tauri::command]
async fn orcaterm_login_status() -> Value {
    orcaterm::login_status().await
}

/// 多账号：切换启用中的 OrcaTerm 账号（其余账号凭据与模型勾选都不动）。
#[tauri::command]
async fn orcaterm_set_active(id: String) -> Result<Value, String> {
    orcaterm::set_active(id).await
}

#[tauri::command]
async fn orcaterm_remove_account(id: String) -> Result<Value, String> {
    orcaterm::remove_account(id).await
}

#[tauri::command]
#[allow(non_snake_case)]
async fn orcaterm_save(
    models: Value,
    injectSystem: Option<String>,
    autoLock: Option<bool>,
) -> Result<Value, String> {
    orcaterm::save(models, injectSystem, autoLock).await
}

#[tauri::command]
async fn orcaterm_test(model: Option<String>) -> Result<Value, String> {
    orcaterm::test(model).await
}

// ---------------------------------------------------------------------------
// 豆包网页额度：登录取 cookie、每日签到、模型配置都转发给本机网关
// ---------------------------------------------------------------------------

#[tauri::command]
async fn doubao_state() -> Value {
    doubao::state().await
}

#[tauri::command]
async fn doubao_login(app: tauri::AppHandle) -> Result<Value, String> {
    gateway_retry(&app, || doubao::login()).await
}

#[tauri::command]
async fn doubao_login_status() -> Value {
    doubao::login_status().await
}

#[tauri::command]
async fn doubao_checkin(force: Option<bool>) -> Result<Value, String> {
    doubao::checkin(force).await
}

#[tauri::command]
#[allow(non_snake_case)]
async fn doubao_save(models: Value, autoCheckin: Option<bool>) -> Result<Value, String> {
    doubao::save(models, autoCheckin).await
}

#[tauri::command]
async fn doubao_quota() -> Result<Value, String> {
    doubao::quota().await
}

#[tauri::command]
async fn doubao_test(model: Option<String>) -> Result<Value, String> {
    doubao::test(model).await
}

/// 面板「重新配置」：和 app 启动时一样，把三个平台的模型覆盖式写进 WorkBuddy。
#[tauri::command]
async fn doubao_inject_models() -> Result<String, String> {
    freehub::inject_workbuddy_models()
}

// ---------------------------------------------------------------------------
// Antigravity（Google Cloud Code Assist）：OAuth 反代，额度与模型走网关
// ---------------------------------------------------------------------------

#[tauri::command]
async fn antigravity_state() -> Value {
    antigravity::state().await
}

#[tauri::command]
async fn antigravity_login() -> Result<Value, String> {
    antigravity::login().await
}

#[tauri::command]
async fn antigravity_login_status() -> Value {
    antigravity::login_status().await
}

#[tauri::command]
async fn antigravity_quota(force: Option<bool>) -> Result<Value, String> {
    antigravity::quota(force).await
}

#[tauri::command]
async fn antigravity_save(models: Value) -> Result<Value, String> {
    antigravity::save(models).await
}

#[tauri::command]
async fn antigravity_test(model: Option<String>) -> Result<Value, String> {
    antigravity::test(model).await
}

// ---------------------------------------------------------------------------
// Croli：网页登录（Clerk OAuth + PKCE + 本机回环）、多账号、积分与每日签到
// ---------------------------------------------------------------------------

#[tauri::command]
async fn croli_state() -> Value {
    croli::state().await
}

#[tauri::command]
async fn croli_login_start() -> Result<Value, String> {
    croli::start_login().await
}

#[tauri::command]
fn croli_login_open(login_id: String) -> Result<(), String> {
    croli::open_login_page(&login_id)
}

#[tauri::command]
async fn croli_login_poll(login_id: String) -> Value {
    croli::poll_login(&login_id).await
}

#[tauri::command]
fn croli_login_cancel(login_id: String) -> bool {
    croli::cancel_login(&login_id)
}

#[tauri::command]
fn croli_switch(id: String) -> Result<Value, String> {
    croli::switch_account(&id)
}

#[tauri::command]
fn croli_remove(id: String) -> Value {
    croli::remove_account(&id)
}

#[tauri::command]
async fn croli_checkin() -> Value {
    croli::checkin().await
}

#[tauri::command]
async fn croli_models() -> Value {
    croli::models().await
}

#[tauri::command]
async fn croli_inject() -> Value {
    croli::inject().await
}

#[tauri::command]
async fn croli_probe() -> Value {
    croli::probe().await
}

// ---------------------------------------------------------------------------
// Loomy（讯飞桌面 AI 助理）：网页登录（浏览器收短信）+ 多账号，模型额度直连 OpenAI 兼容网关
// ---------------------------------------------------------------------------

#[tauri::command]
async fn loomy_state() -> Value {
    loomy::state().await
}
#[tauri::command]
async fn loomy_login() -> Result<Value, String> {
    loomy::login_start().await
}

#[tauri::command]
async fn loomy_login_status() -> Value {
    loomy::login_status().await
}

#[tauri::command]
async fn loomy_set_active(id: String) -> Result<Value, String> {
    loomy::set_active(id).await
}

#[tauri::command]
async fn loomy_remove(id: String) -> Result<Value, String> {
    loomy::remove(id).await
}

#[tauri::command]
async fn loomy_quota(force: Option<bool>) -> Result<Value, String> {
    loomy::quota(force).await
}

#[tauri::command]
async fn loomy_points() -> Result<Value, String> {
    loomy::points().await
}

#[tauri::command]
async fn loomy_checkin() -> Result<Value, String> {
    loomy::checkin().await
}

#[tauri::command]
async fn loomy_set_auto_checkin(enabled: bool) -> Result<Value, String> {
    loomy::set_auto_checkin(enabled).await
}

#[tauri::command]
async fn loomy_save(models: Value) -> Result<Value, String> {
    loomy::save(models).await
}

#[tauri::command]
async fn loomy_logout() -> Result<Value, String> {
    loomy::logout().await
}

#[tauri::command]
async fn loomy_test(model: Option<String>) -> Result<Value, String> {
    loomy::test(model).await
}

// ---------------------------------------------------------------------------
// 注入开关：决定哪些模型出现在 WorkBuddy 的模型列表里
// ---------------------------------------------------------------------------

/// 通用「重新配置」：三个平台一起覆盖写。前端任何面板保存开关后都调它。
#[tauri::command]
async fn freehub_inject_models() -> Result<String, String> {
    freehub::inject_workbuddy_models()
}

#[tauri::command]
async fn freehub_inject_state() -> Value {
    freehub::inject_state().await
}

/// 最近报错：本进程（国际版摆渡）记的 + 8901 网关自己记的，按时间倒序合并。
///
/// 前端拿到后按 `channel` 分派：国际版的显示在国际版摆渡页，豆包的显示在豆包页；
/// 同时把没见过的条目弹成推送卡片。
#[tauri::command]
async fn errors_recent(limit: Option<usize>) -> Value {
    let limit = limit.unwrap_or(30).clamp(1, 100);
    let mut items: Vec<Value> = errors::recent(0)["errors"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    items.extend(freehub::recent_errors().await);
    items.sort_by_key(|item| std::cmp::Reverse(item["ts"].as_u64().unwrap_or(0)));
    items.truncate(limit);
    serde_json::json!({ "errors": items })
}

#[tauri::command]
#[allow(non_snake_case)]
async fn freehub_set_inject(
    provider: String,
    enabled: Option<bool>,
    rotate: Option<Value>,
    inject: Option<Value>,
) -> Result<Value, String> {
    freehub::set_inject(&provider, enabled, rotate, inject).await
}

/// 网关没起时由面板调用。复用 freehub 的 launchctl 拉起逻辑（同一个 LaunchAgent）。
#[tauri::command]
async fn orcaterm_start(app: tauri::AppHandle) -> Result<Value, String> {
    let resource_dir = app.path().resource_dir().map_err(|e| e.to_string())?;
    freehub::start(&resource_dir).await
}

// ---------------------------------------------------------------------------
// 国际版摆渡
//
// 与 ferry 同一套交互：登录走「申请 state → 系统浏览器打开 → 前端轮询」，服务起停走 IPC。
// 差别在实现：ferry 靠内置 Node sidecar 驱动 opencode，这里全部是本进程内的 Rust，
// 不依赖任何外部运行时，所以能直接打进 .app 分发。
// ---------------------------------------------------------------------------

#[tauri::command]
async fn wbai_status() -> Value {
    wbai::status().await
}

#[tauri::command]
fn wbai_account() -> Value {
    wbai::account()
}

/// 国际版账号的余额：走国际版域名上的同一套计费接口。
#[tauri::command]
async fn wbai_credits() -> Value {
    wbai::credits().await
}

/// 最近 30 天用量，credit 与请求条数各一份，按日合并。
#[tauri::command]
async fn wbai_usage() -> Value {
    wbai::usage().await
}

/// 立即给全部 workbuddyAI 账号签到。自动签到走同一套逻辑。
#[tauri::command]
async fn wbai_checkin() -> Value {
    wbai::checkin_all().await
}

#[tauri::command]
async fn wbai_start() -> Result<Value, String> {
    wbai::start().await
}

#[tauri::command]
async fn wbai_stop() -> Result<Value, String> {
    wbai::stop().await
}

#[tauri::command]
async fn wbai_login_start() -> Result<Value, String> {
    wbai::start_login().await
}

#[tauri::command]
fn wbai_login_open(login_id: String) -> Result<(), String> {
    wbai::open_login_page(&login_id)
}

#[tauri::command]
async fn wbai_login_poll(login_id: String) -> Value {
    wbai::poll_login(&login_id).await
}

#[tauri::command]
fn wbai_login_cancel(login_id: String) -> bool {
    wbai::cancel_login(&login_id)
}

#[tauri::command]
fn wbai_logout() -> Value {
    wbai::logout()
}

#[tauri::command]
fn wbai_switch_account(account_id: String) -> Result<Value, String> {
    wbai::switch_account(&account_id)
}

#[tauri::command]
fn wbai_remove_account(account_id: String) -> Value {
    wbai::remove_account(&account_id)
}

/// 自动路由开关：当前账号额度用尽 / 被限流时，自动换下一个账号重试这次请求。
#[tauri::command]
fn wbai_auto_route(enabled: bool) -> Result<Value, String> {
    wbai::set_auto_route(enabled)
}

#[tauri::command]
fn wbai_models() -> Value {
    wbai::models_view()
}

#[tauri::command]
async fn wbai_probe(scope: Option<String>, force: Option<bool>) -> Value {
    wbai::probe_models(scope.as_deref().unwrap_or("selected"), force.unwrap_or(false)).await
}

#[tauri::command]
fn wbai_selection(model: String, selected: bool) -> Result<Value, String> {
    wbai::set_selection(model, selected)
}

#[tauri::command]
fn wbai_import() -> Value {
    wbai::import_selected()
}

#[tauri::command]
fn wbai_logs(lines: Option<usize>) -> Value {
    wbai::logs(lines.unwrap_or(120))
}


// ---------------------------------------------------------------------------
// 蚂蚁数科 MaaS（Token Plan for Agent）面板
//
// 登录看用量剩余与邀请信息（应用内 WebView 登录，cookie 存本机 0600 文件）；
// 手动粘贴的 API Key 与 cookie 存在同一个账号记录里，用来把模型一键配置进
// WorkBuddy 的 models.json（直连官方端点，不经过本机反代）。
// ---------------------------------------------------------------------------

#[tauri::command]
fn maas_state() -> Value {
    maas::state()
}

#[tauri::command]
fn maas_login_start(app: tauri::AppHandle) -> Result<Value, String> {
    maas::open_login(&app)
}

#[tauri::command]
async fn maas_login_poll(app: tauri::AppHandle) -> Value {
    maas::poll_login(&app).await
}

#[tauri::command]
fn maas_login_cancel(app: tauri::AppHandle) -> bool {
    maas::cancel_login(&app)
}

#[tauri::command]
async fn maas_refresh(app: tauri::AppHandle, account_id: Option<String>) -> Value {
    maas::refresh(Some(&app), account_id.as_deref()).await
}

#[tauri::command]
fn maas_switch(account_id: String) -> Result<Value, String> {
    maas::switch_account(&account_id)
}

#[tauri::command]
fn maas_remove(account_id: String) -> Value {
    maas::remove_account(&account_id)
}

#[tauri::command]
fn maas_set_api_key(account_id: String, api_key: String) -> Value {
    maas::set_api_key(&account_id, &api_key)
}

#[tauri::command]
fn maas_config_model(model_id: String, enabled: bool) -> Value {
    maas::config_model(&model_id, enabled)
}

#[tauri::command]
fn maas_config_all() -> Value {
    maas::config_all()
}

// ---------------------------------------------------------------------------
// MegaSeek（megaseek.dev）
//
// 应用内 WebView 登录（邮箱 + 密码 + Turnstile），保存 ms_session 会话 cookie 作 profile；
// 用同源 /api/customer/* 接口读今日额度 / 用量 / Key 列表，可在服务端创建一次性明文
// API Key（msk-），并把它存进本机 0600 账号文件，用来把 deepseek-v4.1-flash
// 配置进 WorkBuddy 的 models.json（直连 api.megaseek.dev/v1）。
// ---------------------------------------------------------------------------

#[tauri::command]
fn megaseek_state() -> Value {
    megaseek::state()
}

#[tauri::command]
fn megaseek_login_start(app: tauri::AppHandle) -> Result<Value, String> {
    megaseek::open_login(&app)
}

#[tauri::command]
async fn megaseek_login_poll(app: tauri::AppHandle) -> Value {
    megaseek::poll_login(&app).await
}

#[tauri::command]
fn megaseek_login_cancel(app: tauri::AppHandle) -> bool {
    megaseek::cancel_login(&app)
}

#[tauri::command]
async fn megaseek_refresh(account_id: Option<String>) -> Value {
    megaseek::refresh(account_id.as_deref()).await
}

#[tauri::command]
fn megaseek_switch(account_id: String) -> Result<Value, String> {
    megaseek::switch_account(&account_id)
}

#[tauri::command]
fn megaseek_remove(account_id: String) -> Value {
    megaseek::remove_account(&account_id)
}

#[tauri::command]
fn megaseek_set_api_key(account_id: String, api_key: String) -> Value {
    megaseek::set_api_key(&account_id, &api_key)
}

#[tauri::command]
async fn megaseek_create_key(account_id: String) -> Value {
    megaseek::create_key(&account_id).await
}

#[tauri::command]
async fn megaseek_test_key(account_id: String) -> Value {
    megaseek::test_key(&account_id).await
}

#[tauri::command]
fn megaseek_config_model(model_id: String, enabled: bool) -> Value {
    megaseek::config_model(&model_id, enabled)
}


// ---------------------------------------------------------------------------
// 菜单栏常驻
//
// 点窗口关闭按钮不退出进程，只把窗口收起来，签到调度继续在后台跑——这是
// 「自动签到」能按时触发的前提：进程一旦退出，兜底时刻就没人守了。
// 要真正退出，走菜单栏图标里的「退出 WB 签到」，或 ⌘Q。
// ---------------------------------------------------------------------------

/// 把主窗口显示出来并置于前台。
fn show_main_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

// ---------------------------------------------------------------------------
// 菜单栏弹出面板
// ---------------------------------------------------------------------------

const POPOVER_LABEL: &str = "popover";

/// 面板宽度（逻辑点）固定；高度由前端量完内容回传，见 `popover_resize`。
const POPOVER_WIDTH: f64 = 352.0;

/// 面板初始高度，只在首帧测量回传之前顶一下。
const POPOVER_HEIGHT: f64 = 420.0;

/// 面板与屏幕边缘的留白。
const POPOVER_MARGIN: f64 = 8.0;

/// 面板每次弹出时发给前端的信号，用于触发数据刷新。
const POPOVER_SHOWN: &str = "popover-shown";

/// 面板收起时发给前端的信号，用于让它停下来（前端据此暂停轮询）。
const POPOVER_HIDDEN: &str = "popover-hidden";

/// 最近一次面板失焦的时刻（毫秒），用来消除「点不掉」。
///
/// 面板可见时点托盘图标，系统会**先让面板失焦、再派发托盘点击事件**。
/// 不记这个时刻的话，toggle 会把「用户想关掉」误判成「用户想打开」，
/// 表现为面板闪一下又回来、怎么点都关不掉。250ms 内的失焦归因于本次点击。
static LAST_POPOVER_BLUR_MS: AtomicU64 = AtomicU64::new(0);

/// 最近一次弹出面板的时刻（毫秒）。
///
/// 窗口从 `show` 到真正拿到焦点之间，系统可能先送一个失焦事件 ——
/// app 原本不在前台时尤其明显（实测在启动阶段弹出的面板会被自己立刻收掉）。
/// 不设这道闸，用户看到的就是「点开一闪就没」。300ms 内的失焦一律算作激活抖动。
static LAST_POPOVER_SHOW_MS: AtomicU64 = AtomicU64::new(0);

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 取面板窗口，没有就建一个（建好即隐藏）。
///
/// 无边框 + 透明 + 置顶，接近系统面板观感；透明依赖 `macos-private-api`。
/// 之所以在启动阶段就预创建，是因为 webview 需要时间加载 —— 等首次点击才建，
/// 用户会看到空白面板一闪。预创建的窗口一直后台渲染，点开即显示。
///
/// Windows 上不开透明：WebView2 的透明合成要额外配置，一旦没生效圆角外就是黑边，
/// 比「方角」难看得多。面板本身的背景色是实色的，关掉透明只是少了圆角。
fn popover_window(app: &AppHandle) -> tauri::Result<WebviewWindow> {
    if let Some(win) = app.get_webview_window(POPOVER_LABEL) {
        return Ok(win);
    }
    WebviewWindowBuilder::new(app, POPOVER_LABEL, WebviewUrl::App("index.html".into()))
        .title("WB 签到")
        .inner_size(POPOVER_WIDTH, POPOVER_HEIGHT)
        .decorations(false)
        .transparent(cfg!(target_os = "macos"))
        .always_on_top(true)
        .resizable(false)
        .shadow(cfg!(target_os = "macos"))
        .skip_taskbar(true)
        .visible(false)
        .build()
}

/// 把面板摆到托盘图标正下方。
///
/// y 取自 `Monitor::work_area()`（菜单栏下沿），**刻意不用**托盘事件里的
/// `rect` / `position` —— 那两处在 `tray-icon` 内部是拿 `CGDisplayPixelsHigh`
/// 的结果当逻辑点去翻转 Retina 屏上的 y，算出来会掉到屏幕外。
/// `work_area` 是权威值，且天然适配刘海屏与外接屏。
/// x 用事件里的鼠标横坐标对齐图标中心：该字段未经那处翻转，可信。
#[cfg(target_os = "macos")]
fn place_popover(win: &WebviewWindow, cursor_x_physical: Option<f64>) -> tauri::Result<()> {
    let Some(monitor) = win.primary_monitor()? else {
        return Ok(());
    };
    let scale = monitor.scale_factor();
    let area = monitor.work_area();
    let left = area.position.x as f64 / scale;
    let right = (area.position.x as f64 + area.size.width as f64) / scale;

    let desired = match cursor_x_physical {
        Some(x) => x / scale - POPOVER_WIDTH / 2.0,
        None => right - POPOVER_WIDTH - POPOVER_MARGIN,
    };
    // 夹在可用区内，免得图标贴近屏幕边缘时面板被切掉
    let min_x = left + POPOVER_MARGIN;
    let max_x = (right - POPOVER_WIDTH - POPOVER_MARGIN).max(min_x);

    // 纵向锚在菜单栏下沿再留一点空，免得贴着菜单栏显得挤
    win.set_position(LogicalPosition::new(
        desired.clamp(min_x, max_x),
        area.position.y as f64 / scale + POPOVER_MARGIN / 2.0,
    ))
}

/// Windows：托盘在任务栏里，面板要贴在**可用区右下角**（也就是任务栏上沿）往上弹。
///
/// `work_area` 已经扣掉任务栏，所以它的下边界就是面板该贴着的那条线。
#[cfg(not(target_os = "macos"))]
fn place_popover(win: &WebviewWindow, cursor_x_physical: Option<f64>) -> tauri::Result<()> {
    let Some(monitor) = win.primary_monitor()? else {
        return Ok(());
    };
    let scale = monitor.scale_factor();
    let area = monitor.work_area();
    let left = area.position.x as f64 / scale;
    let right = (area.position.x as f64 + area.size.width as f64) / scale;
    let top = area.position.y as f64 / scale;
    let bottom = (area.position.y as f64 + area.size.height as f64) / scale;

    let desired = match cursor_x_physical {
        Some(x) => x / scale - POPOVER_WIDTH / 2.0,
        None => right - POPOVER_WIDTH - POPOVER_MARGIN,
    };
    let min_x = left + POPOVER_MARGIN;
    let max_x = (right - POPOVER_WIDTH - POPOVER_MARGIN).max(min_x);

    // 面板高度随内容变（popover_resize 会改），这里按当前高度往上排
    let height = win
        .outer_size()
        .map(|size| size.height as f64 / scale)
        .unwrap_or(POPOVER_HEIGHT);

    win.set_position(LogicalPosition::new(
        desired.clamp(min_x, max_x),
        (bottom - height - POPOVER_MARGIN).max(top),
    ))
}

/// 收起面板，并告诉前端「已经收起了」。
///
/// 前端靠这个信号决定要不要继续轮询：窗口是常驻的，没人看的时候还每 5 秒去探一次
/// 端口、读一遍温度纯属白耗电。窗口失焦事件也能起到同样作用，但那属于系统行为，
/// 由后端明确告知一声，就不必赌某条系统事件一定会来。
fn hide_popover(app: &AppHandle, win: &WebviewWindow) {
    let _ = win.hide();
    let _ = app.emit(POPOVER_HIDDEN, ());
}

/// 托盘左键：面板开着就收起，关着就弹出。
fn toggle_popover(app: &AppHandle, cursor_x_physical: Option<f64>) {
    let Ok(win) = popover_window(app) else {
        return;
    };
    if win.is_visible().unwrap_or(false) {
        hide_popover(app, &win);
        return;
    }
    // 刚因这次点击而失焦收起，说明用户要的是「关掉」，别再弹回来
    if now_ms().saturating_sub(LAST_POPOVER_BLUR_MS.load(Ordering::SeqCst)) < 250 {
        return;
    }
    if place_popover(&win, cursor_x_physical).is_err() {
        return;
    }
    LAST_POPOVER_SHOW_MS.store(now_ms(), Ordering::SeqCst);
    let _ = win.show();
    let _ = win.set_focus();
    // 面板是常驻窗口，显隐不会让它重新挂载，所以由后端发信号叫它刷新。
    // 用 app 级（EventTarget::Any）而不是 win 级：前端 listen 默认注册的目标也是
    // Any，这条链路与应用内其它事件（checkin://finished）一致，省得卡在目标匹配上。
    let _ = app.emit(POPOVER_SHOWN, ());
}

/// 收起面板（面板内按钮用）。
#[tauri::command]
fn popover_hide(app: AppHandle) {
    if let Some(win) = app.get_webview_window(POPOVER_LABEL) {
        hide_popover(&app, &win);
    }
}

/// 收起面板并唤出主窗口。
#[tauri::command]
fn popover_open_main(app: AppHandle) {
    popover_hide(app.clone());
    show_main_window(&app);
}

/// 真正退出进程。面板里的「退出」入口，等价于菜单栏那个。
#[tauri::command]
fn quit_app(app: AppHandle) {
    // app.exit 不会触发 ExitRequested，退出钩子在这里不会跑；
    // 不显式停一次，sidecar 会被过继给 launchd 继续占着 41980。
    ferry::stop_blocking();
    // 国际版摆渡同时也是「退出即摘模型」：8799 没了，WorkBuddy 里就不该再挂着它。
    wbai::shutdown();
    // 兜底：sidecar 若没来得及自己摘（收到信号到退出之间被杀），这里补一刀。
    models::prune_local_ferries();
    app.exit(0);
}

/// 面板高度贴合内容。
///
/// 固定高度在内容少时会留一大块空白（AI 监控关掉的那台机器尤其明显），
/// 所以由前端量完实际高度回传。宽度不动 —— 面板是贴着图标摆的，宽度跳会显得晃。
#[tauri::command]
fn popover_resize(app: AppHandle, height: f64) {
    let Some(win) = app.get_webview_window(POPOVER_LABEL) else {
        return;
    };
    // 上限取屏幕可用高度，免得内容太长时面板伸出屏幕外
    let cap = win
        .primary_monitor()
        .ok()
        .flatten()
        .map(|m| m.work_area().size.height as f64 / m.scale_factor() - 40.0)
        .unwrap_or(900.0);
    let h = height.clamp(220.0, cap.max(220.0));
    let _ = win.set_size(LogicalSize::new(POPOVER_WIDTH, h));
}

/// 建系统托盘。
///
/// macOS 上是右上角菜单栏图标，一共两个：主图标放硬盘/CPU/内存，另一个只放网速。
/// 网速要占两行，和硬盘挤在同一个图标里会把硬盘百分比挤到第二行去，
/// 拆开之后两边各占一个图标位，互不影响。
///
/// 左键弹自定义面板；原生菜单只留给右键 —— 面板万一没出来，右键仍能进主窗口
/// 或退出，不至于卡死在一个没有入口的后台进程里。图标以模板图模式加载，
/// 由系统按菜单栏深浅色自动反色。
#[cfg(target_os = "macos")]
fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    // 先按配置灌入勾选位图：建菜单时要据此决定是否带「内存占用」那一组。
    sysmon::set_items(&paths::load_config().menubar_items);
    // 先建网速、后建主图标：macOS 把新的状态栏项插在左边，
    // 这样排出来才是「硬盘/CPU/内存 在左，网速在右」。
    // 网速这个只显示文字，不给图标 —— 两个一模一样的图标并排反而难认。
    TrayIconBuilder::with_id(NET_TRAY_ID)
        .tooltip("实时网速")
        .menu(&build_tray_menu(app)?)
        .show_menu_on_left_click(false)
        .on_menu_event(tray_menu_event)
        .on_tray_icon_event(tray_icon_event)
        .build(app)?;

    TrayIconBuilder::with_id(TRAY_ID)
        .icon(tauri::include_image!("icons/tray.png"))
        .icon_as_template(true)
        .tooltip("WB 签到 · 后台运行中")
        .menu(&build_tray_menu(app)?)
        .show_menu_on_left_click(false)
        .on_menu_event(tray_menu_event)
        .on_tray_icon_event(tray_icon_event)
        .build(app)?;

    // 两份菜单都挂好了，立刻填一次真实数据（此前是占位文字）
    tray_overview_refresh();

    Ok(())
}

/// Windows：只有一个托盘图标（系统托盘没有文字区），指标显示在气泡提示与右键菜单里。
///
/// 图标用彩色应用图标，而不是 macOS 那张模板图 —— 模板图在 Windows 上会是一团黑。
#[cfg(not(target_os = "macos"))]
fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    sysmon::set_items(&paths::load_config().menubar_items);
    TrayIconBuilder::with_id(TRAY_ID)
        .icon(tauri::include_image!("icons/32x32.png"))
        .tooltip("WB 签到 · 后台运行中")
        .menu(&build_tray_menu(app)?)
        .show_menu_on_left_click(false)
        .on_menu_event(tray_menu_event)
        .on_tray_icon_event(tray_icon_event)
        .build(app)?;

    Ok(())
}

/// Windows 右键菜单里的两行只读指标项。
///
/// 存成全局是因为它们每秒都要改文字，而 `build_tray_menu` 只跑一次；
/// 菜单项本身能 `set_text`，不必每秒重建菜单（重建会让正打开的菜单闪一下）。
#[cfg(not(target_os = "macos"))]
static TRAY_METRICS: std::sync::Mutex<Option<(MenuItem<tauri::Wry>, MenuItem<tauri::Wry>)>> =
    std::sync::Mutex::new(None);

/// 更新右键菜单里的指标文字。空字符串时换成占位符，免得菜单里出现空行。
#[cfg(not(target_os = "macos"))]
pub(crate) fn tray_metrics_update(info: &str, net: &str) {
    let Ok(guard) = TRAY_METRICS.lock() else {
        return;
    };
    let Some((info_item, net_item)) = guard.as_ref() else {
        return;
    };
    let info_text = if info.is_empty() { "硬盘 / CPU / 内存：未勾选" } else { info };
    let net_text = if net.is_empty() {
        "网速：未勾选".to_string()
    } else {
        net.replace('\n', "  ")
    };
    let _ = info_item.set_text(info_text);
    let _ = net_item.set_text(net_text);
}

/// macOS 右键菜单顶部的两行数据（只读项）。
///
/// 两个托盘图标各有一份菜单，所以存成 Vec，刷新时逐份改文字 ——
/// 重建菜单会让正打开的菜单闪一下，能 set_text 就别重建。
#[cfg(target_os = "macos")]
static TRAY_OVERVIEW: std::sync::Mutex<Vec<(MenuItem<tauri::Wry>, MenuItem<tauri::Wry>)>> =
    std::sync::Mutex::new(Vec::new());

/// 弹出菜单里的「内存占用明细」组：每组第一项是标题，后面是进程行。
/// 每份菜单各存一组（macOS 两个托盘各有一份，Windows 只有一份）。
static TRAY_MEM: std::sync::Mutex<Vec<Vec<MenuItem<tauri::Wry>>>> =
    std::sync::Mutex::new(Vec::new());

/// 刷新菜单里的内存占用明细文案。调用方在主线程或后台线程都可以 ——
/// `MenuItem::set_text` 自己会切回主线程。
pub(crate) fn tray_mem_refresh(_app: &AppHandle, header: &str, rows: &[String]) {
    let groups: Vec<Vec<MenuItem<tauri::Wry>>> = match TRAY_MEM.lock() {
        Ok(guard) => guard.clone(),
        Err(_) => return,
    };
    for group in groups {
        for (index, item) in group.iter().enumerate() {
            let text = if index == 0 {
                header.to_string()
            } else {
                rows.get(index - 1)
                    .cloned()
                    .unwrap_or_else(|| "—".to_string())
            };
            let _ = item.set_text(text);
        }
    }
}

/// 按当前勾选重建两份托盘菜单。勾选「内存」时菜单里多一组进程明细，
/// 不勾时这组整个不出现 —— 只能重建菜单，不能隐藏单项。
#[cfg(target_os = "macos")]
pub(crate) fn rebuild_tray_menus(app: &AppHandle) -> Result<(), String> {
    if let Ok(mut guard) = TRAY_OVERVIEW.lock() {
        guard.clear();
    }
    if let Ok(mut guard) = TRAY_MEM.lock() {
        guard.clear();
    }
    for id in [NET_TRAY_ID, TRAY_ID] {
        if let Some(tray) = app.tray_by_id(id) {
            let menu = build_tray_menu(app).map_err(|error| error.to_string())?;
            tray.set_menu(Some(menu)).map_err(|error| error.to_string())?;
        }
    }
    tray_overview_refresh();
    sysmon::refresh_tray_memory(app);
    Ok(())
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn rebuild_tray_menus(app: &AppHandle) -> Result<(), String> {
    if let Ok(mut guard) = TRAY_MEM.lock() {
        guard.clear();
    }
    if let Some(tray) = app.tray_by_id(TRAY_ID) {
        let menu = build_tray_menu(app).map_err(|error| error.to_string())?;
        tray.set_menu(Some(menu)).map_err(|error| error.to_string())?;
    }
    sysmon::refresh_tray_memory(app);
    Ok(())
}

/// 菜单里那两行写什么。只读本地账号文件，不发任何请求。
#[cfg(target_os = "macos")]
fn checkin_overview() -> (String, String) {
    use chrono::TimeZone as _;

    let accounts = store::view_all();
    if accounts.is_empty() {
        return ("还没有账号".to_string(), "从主窗口添加".to_string());
    }

    let today = paths::today_local();
    let total = accounts.len();
    let (mut done, mut failed) = (0usize, 0usize);
    let mut latest: Option<i64> = None;

    for item in &accounts {
        let date = item
            .get("lastCheckinDate")
            .and_then(Value::as_str)
            .unwrap_or("");
        if date == today {
            match item
                .get("lastCheckinResult")
                .and_then(Value::as_str)
                .unwrap_or("")
            {
                "ok" | "already" => done += 1,
                "error" => failed += 1,
                _ => {}
            }
        }
        if let Some(at) = item.get("lastCheckinAt").and_then(Value::as_i64) {
            latest = Some(latest.map_or(at, |prev| prev.max(at)));
        }
    }

    let pending = total.saturating_sub(done + failed);
    let mut line = format!("共 {total} 个账号 · 今日已签 {done}");
    if failed > 0 {
        line.push_str(&format!(" · 失败 {failed}"));
    }
    if pending > 0 {
        line.push_str(&format!(" · 待签 {pending}"));
    }

    let note = match latest {
        Some(at) if at > 0 => match chrono::Local.timestamp_millis_opt(at).single() {
            Some(stamp) => format!("最近一次 {}", stamp.format("%m-%d %H:%M")),
            None => "最近一次 时间未知".to_string(),
        },
        _ => "今天还没签到".to_string(),
    };

    (line, note)
}

/// 把 `checkin_overview()` 的结果写到两份菜单里。
#[cfg(target_os = "macos")]
pub(crate) fn tray_overview_refresh() {
    let targets: Vec<_> = match TRAY_OVERVIEW.lock() {
        Ok(guard) => guard.clone(),
        Err(_) => return,
    };
    if targets.is_empty() {
        return;
    }
    let (line, note) = checkin_overview();
    for (first, second) in targets {
        let _ = first.set_text(line.clone());
        let _ = second.set_text(note.clone());
    }
}

/// macOS：两个图标共用同一套菜单项（各自建一份，NSMenu 只能挂在一个状态栏项上）。
#[cfg(target_os = "macos")]
fn build_tray_menu(app: &AppHandle) -> tauri::Result<Menu<tauri::Wry>> {
    let overview_item = MenuItem::with_id(app, "overview-line", "正在统计签到…", false, None::<&str>)?;
    let overview_note = MenuItem::with_id(app, "overview-note", "", false, None::<&str>)?;
    let show_item = MenuItem::with_id(app, "show", "显示主窗口", true, None::<&str>)?;
    let checkin_item = MenuItem::with_id(app, "checkin", "立即签到全部账号", true, None::<&str>)?;
    let quit_item = MenuItem::with_id(app, "quit", "退出 WB 签到", true, None::<&str>)?;
    let separator = PredefinedMenuItem::separator(app)?;
    let separator2 = PredefinedMenuItem::separator(app)?;

    if let Ok(mut guard) = TRAY_OVERVIEW.lock() {
        guard.push((overview_item.clone(), overview_note.clone()));
    }

    let show_memory = sysmon::selected().contains(&sysmon::ITEM_MEM);
    if show_memory {
        let header = MenuItem::with_id(app, "mem-header", "内存占用 读取中…", false, None::<&str>)?;
        let mut rows = Vec::with_capacity(sysmon::TOP_MEM_PROCESSES);
        for index in 0..sysmon::TOP_MEM_PROCESSES {
            rows.push(MenuItem::with_id(
                app,
                format!("mem-row-{index}"),
                "—",
                false,
                None::<&str>,
            )?);
        }
        let mut group = Vec::with_capacity(rows.len() + 1);
        group.push(header.clone());
        group.extend(rows.iter().cloned());
        if let Ok(mut guard) = TRAY_MEM.lock() {
            guard.push(group);
        }

        let mut items: Vec<&dyn IsMenuItem<tauri::Wry>> = vec![
            &overview_item,
            &overview_note,
            &separator,
            &header,
        ];
        for row in &rows {
            items.push(row);
        }
        items.extend([
            &separator2 as &dyn IsMenuItem<tauri::Wry>,
            &show_item,
            &checkin_item,
        ]);
        let separator3 = PredefinedMenuItem::separator(app)?;
        items.push(&separator3);
        items.push(&quit_item);
        return Menu::with_items(app, &items);
    }

    Menu::with_items(
        app,
        &[
            &overview_item,
            &overview_note,
            &separator,
            &show_item,
            &checkin_item,
            &separator2,
            &quit_item,
        ],
    )
}

/// Windows：右键菜单顶部先列当前指标（只读、禁用态），再接操作项。
///
/// 这是 Windows 托盘程序的常规做法：系统不在图标旁边显示文字，
/// 所以「当前 CPU/内存/网速」只能摆在菜单里，且不必点进主窗口。
#[cfg(not(target_os = "macos"))]
fn build_tray_menu(app: &AppHandle) -> tauri::Result<Menu<tauri::Wry>> {
    let info_item = MenuItem::with_id(
        app,
        "metrics-info",
        "硬盘 / CPU / 内存：采样中…",
        false,
        None::<&str>,
    )?;
    let net_item = MenuItem::with_id(app, "metrics-net", "网速：采样中…", false, None::<&str>)?;
    let show_item = MenuItem::with_id(app, "show", "显示主窗口", true, None::<&str>)?;
    let checkin_item = MenuItem::with_id(app, "checkin", "立即签到全部账号", true, None::<&str>)?;
    let quit_item = MenuItem::with_id(app, "quit", "退出 WB 签到", true, None::<&str>)?;
    let separator = PredefinedMenuItem::separator(app)?;
    let separator2 = PredefinedMenuItem::separator(app)?;

    if let Ok(mut guard) = TRAY_METRICS.lock() {
        *guard = Some((info_item.clone(), net_item.clone()));
    }

    let show_memory = sysmon::selected().contains(&sysmon::ITEM_MEM);
    if show_memory {
        let header = MenuItem::with_id(app, "mem-header", "内存占用 读取中…", false, None::<&str>)?;
        let mut rows = Vec::with_capacity(sysmon::TOP_MEM_PROCESSES);
        for index in 0..sysmon::TOP_MEM_PROCESSES {
            rows.push(MenuItem::with_id(
                app,
                format!("mem-row-{index}"),
                "—",
                false,
                None::<&str>,
            )?);
        }
        let mut group = Vec::with_capacity(rows.len() + 1);
        group.push(header.clone());
        group.extend(rows.iter().cloned());
        if let Ok(mut guard) = TRAY_MEM.lock() {
            guard.push(group);
        }

        let mut items: Vec<&dyn IsMenuItem<tauri::Wry>> = vec![&info_item, &net_item, &separator, &header];
        for row in &rows {
            items.push(row);
        }
        items.push(&separator2);
        items.extend([&show_item as &dyn IsMenuItem<tauri::Wry>, &checkin_item]);
        let separator3 = PredefinedMenuItem::separator(app)?;
        items.push(&separator3);
        items.push(&quit_item);
        return Menu::with_items(app, &items);
    }

    Menu::with_items(
        app,
        &[
            &info_item,
            &net_item,
            &separator,
            &show_item,
            &checkin_item,
            &separator2,
            &quit_item,
        ],
    )
}

fn tray_menu_event(app: &AppHandle, event: MenuEvent) {
    match event.id.as_ref() {
        "show" => show_main_window(app),
        "checkin" => {
            // 菜单回调是同步的，签到要发网络请求，丢到异步运行时里跑
            let handle = app.clone();
            tauri::async_runtime::spawn(async move {
                let _ = run_cycle(Some(handle), false).await;
            });
        }
        "quit" => {
            ferry::stop_blocking();
            app.exit(0);
        }
        _ => {}
    }
}

fn tray_icon_event(tray: &TrayIcon, event: TrayIconEvent) {
    // 只在「左键抬起」时切换，避免按下、抬起各触发一次
    if let TrayIconEvent::Click {
        button: MouseButton::Left,
        button_state: MouseButtonState::Up,
        position,
        ..
    } = event
    {
        // position.x 用来把面板对齐到图标中心（见 place_popover 的说明）
        toggle_popover(tray.app_handle(), Some(position.x));
    }
}

// ---------------------------------------------------------------------------
// 入口
// ---------------------------------------------------------------------------

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(|app| {
            let _ = paths::ensure_private_dir(&paths::data_dir());
            // 界面树 dump 可能上千行，别放在主线程里拖慢启动。
            std::thread::spawn(axdrive::startup_check);
            axdrive::spawn_watcher();
            build_tray(app.handle())?;
            // 菜单栏指标要跟着托盘一起活：窗口收起后仍要每秒刷新。
            sysmon::spawn(app.handle().clone());

            // 面板预先建好并隐藏：webview 提前加载完，首次点击才能秒开
            let _ = popover_window(app.handle());
            spawn_scheduler(app.handle().clone());
            // 上次退出前主动开过「模型摆渡」才自动拉起；默认关闭，不占端口。
            ferry::autostart_on_launch();
            // 国际版摆渡同理：开过才拉起，且必须有已保存的登录态才会真的起。
            wbai::autostart_on_launch();
            // 内置网关：首次启动解包脚本+node 并注册 LaunchAgent（后台线程，避免 108MB 拷贝卡界面）。
            // 已装过则只补差异脚本 + 按当前 $HOME 重写 plist，不覆盖用户自己的 config。
            if let Ok(resource_dir) = app.handle().path().resource_dir() {
                std::thread::spawn(move || freehub::bootstrap_on_launch(&resource_dir));
            }
            // 巡查「已经死掉的渠道」并摘掉它在 WorkBuddy 里的模型：崩溃、强杀、
            // 旧版本残留都靠这一遍收干净。延迟 2 分钟起步，避开自动拉起的启动窗口。
            models::spawn_watchdog();
            Ok(())
        })
        .on_window_event(|window, event| match event {
            // 关闭按钮 = 收起窗口，不退出进程。
            // 进程常驻是自动签到能按时触发的前提，退出入口只保留在菜单栏。
            // 只对主窗口和 popover 生效：应用内登录窗口（如 maas-login）关闭必须真的销毁，
            // 否则窗口被隐藏后还在、登录轮询会一直以为用户还开着登录页。
            WindowEvent::CloseRequested { api, .. } if matches!(window.label(), "main" | POPOVER_LABEL) => {
                api.prevent_close();
                let _ = window.hide();
            }
            // 用户手动关蚂蚁数科登录窗：别立刻销毁，先拿窗口里现成的 cookie 再查一次
            // userInfo（登录完顺手关窗的情况很常见），已登录就照样保存账号，随后销毁窗口。
            WindowEvent::CloseRequested { api, .. } if window.label() == maas::LOGIN_WINDOW => {
                api.prevent_close();
                let handle = window.app_handle().clone();
                tauri::async_runtime::spawn(async move {
                    maas::finish_login_on_close(&handle).await;
                });
            }
            // 用户手动关 MegaSeek 登录窗：同样先拿窗口里的 ms_session cookie 调一次 /me，
            // 已登录就照样保存账号，随后销毁窗口。
            WindowEvent::CloseRequested { api, .. } if window.label() == megaseek::LOGIN_WINDOW => {
                api.prevent_close();
                let handle = window.app_handle().clone();
                tauri::async_runtime::spawn(async move {
                    megaseek::finish_login_on_close(&handle).await;
                });
            }
            // 面板失焦即收起：点面板以外的任何地方都该把它关掉。
            // 顺手记下时刻给 toggle_popover 去重，否则点托盘关不掉面板。
            WindowEvent::Focused(false) if window.label() == POPOVER_LABEL => {
                let now = now_ms();
                // 刚弹出时的失焦是激活过程抖动，不代表用户点了外面，别理它
                if now.saturating_sub(LAST_POPOVER_SHOW_MS.load(Ordering::SeqCst)) < 300 {
                    return;
                }
                LAST_POPOVER_BLUR_MS.store(now, Ordering::SeqCst);
                let _ = window.hide();
                let _ = window.app_handle().emit(POPOVER_HIDDEN, ());
            }
            _ => {}
        })
        .invoke_handler(tauri::generate_handler![
            list_accounts,
            store_paths,
            add_account,
            import_local_accounts,
            delete_account,
            get_config,
            set_config,
            get_logs,
            checkin_one,
            checkin_all,
            oauth_login_start,
            oauth_login_open,
            oauth_login_poll,
            oauth_login_cancel,
            fetch_credits_one,
            fetch_credits_all,
            switch_preflight,
            probe_client_paths,
            switch_to_account,
            profile_list,
            profile_save,
            profile_delete,
            current_identity,
            growth_run_one,
            growth_run_all,
            growth_pending,
            open_link,
            ax_status,
            ax_probe,
            ax_open_settings,
            ax_request_trust,
            permissions_status,
            permissions_open,
            permissions_reset_accessibility,
            ax_run_expert,
            usage_cached,
            fetch_usage_all,
            workbuddy_quota,
            workbuddy_quota_scan,
            local_ai_status,
            local_ai_detect,
            local_ai_tail,
            set_local_ai_config,
            local_ai_inject,
            local_ai_uninject,
            sys_metrics,
            set_menubar_items,
            ferry_status,
            ferry_start,
            ferry_stop,
            ferry_probe,
            ferry_refresh,
            freehub_state,
            freehub_save,
            freehub_delete,
            freehub_tier,
            freehub_test,
            freehub_start,
            freehub_diagnostics,
            freehub_selfcheck,
            freehub_daily_check,
            freehub_open,
            orcaterm_inject_models,
            orcaterm_state,
            orcaterm_login,
            orcaterm_login_status,
            orcaterm_set_active,
            orcaterm_remove_account,
            orcaterm_save,
            orcaterm_test,
            orcaterm_start,
            doubao_state,
            doubao_login,
            doubao_login_status,
            doubao_checkin,
            doubao_save,
            doubao_quota,
            doubao_test,
            doubao_inject_models,
            antigravity_state,
            antigravity_login,
            antigravity_login_status,
            antigravity_quota,
            antigravity_save,
            antigravity_test,
            croli_state,
            croli_login_start,
            croli_login_open,
            croli_login_poll,
            croli_login_cancel,
            croli_switch,
            croli_remove,
            croli_checkin,
            croli_models,
            croli_inject,
            croli_probe,
            loomy_state,
            loomy_login,
            loomy_login_status,
            loomy_set_active,
            loomy_remove,
            loomy_quota,
            loomy_points,
            loomy_checkin,
            loomy_set_auto_checkin,
            loomy_save,
            loomy_logout,
            loomy_test,
            freehub_inject_models,
            freehub_inject_state,
            freehub_set_inject,
            errors_recent,
            ferry_import,
            ferry_selection,
            ferry_set_proxy,
            ferry_logs,
            wbai_status,
            wbai_account,
            wbai_credits,
            wbai_usage,
            wbai_checkin,
            wbai_switch_account,
            wbai_remove_account,
            wbai_auto_route,
            wbai_start,
            wbai_stop,
            wbai_login_start,
            wbai_login_open,
            wbai_login_poll,
            wbai_login_cancel,
            wbai_logout,
            wbai_models,
            wbai_probe,
            wbai_selection,
            wbai_import,
            wbai_logs,
            maas_state,
            maas_login_start,
            maas_login_poll,
            maas_login_cancel,
            maas_refresh,
            maas_switch,
            maas_remove,
            maas_set_api_key,
            maas_config_model,
            maas_config_all,
            megaseek_state,
            megaseek_login_start,
            megaseek_login_poll,
            megaseek_login_cancel,
            megaseek_refresh,
            megaseek_switch,
            megaseek_remove,
            megaseek_set_api_key,
            megaseek_create_key,
            megaseek_test_key,
            megaseek_config_model,
            update_app_version,
            update_check,
            update_install,
            popover_hide,
            popover_open_main,
            popover_resize,
            quit_app,
        ])
        .build(tauri::generate_context!())
        .expect("启动应用失败");

    app.run(|handle, event| {
        // 退出前把摆渡子进程收掉：否则它会变成孤儿进程继续占着 41980。
        //
        // 两个事件都要接：`ExitRequested` 只在"关窗 / 显式 exit"时来，
        // 而 macOS 的 ⟩退出 / AppleScript `quit` 走 NSApp terminate，只发 `Exit`。
        // 实测只接前者时，退出后子进程仍活着并握着端口。`stop_blocking` 是幂等的。
        match event {
            tauri::RunEvent::ExitRequested { .. } => {
                // 只停服务、**不**摘模型：这个事件在「关窗」时也会来，而关窗只是
                // 收起到菜单栏，摆渡还在跑。真正的清理放在下面的 Exit。
                ferry::stop_blocking();
                wbai::stop_blocking();
                // 但 stop_blocking 是会把 sidecar 带走的。服务真的没了、条目还挂着，
                // 用户在 WorkBuddy 里选中的就是一条死链 —— 交给巡查按端口实际情况判断：
                // 端口还在就原样保留，端口没了才摘。放后台线程，别卡住退出流程。
                std::thread::spawn(|| {
                    let _ = models::prune_dead();
                });
            }
            tauri::RunEvent::Exit => {
                ferry::stop_blocking();
                // 进程真要没了：8799 随之消失，models.json 里的条目必须一起摘掉，
                // 否则下次 WorkBuddy 单独启动时选中「国际 · xxx」就是一条死链。
                wbai::shutdown();
                // sidecar 可能没等到 SIGTERM 就被杀，41980 的条目在这里兜底。
                models::prune_local_ferries();
            }
            _ => {}
        }

        // 窗口收起后点 Dock 图标，系统发 Reopen，把主窗口重新调出来
        #[cfg(target_os = "macos")]
        if let tauri::RunEvent::Reopen { .. } = event {
            show_main_window(handle);
        }

        #[cfg(not(target_os = "macos"))]
        let _ = (handle, event);
    });
}
