//! 启动时的系统权限引导（macOS）。
//!
//! 系统设置里的「辅助功能」「App 管理」只能由用户自己勾，程序无法代劳 ——
//! macOS 没给任何 API 能绕过 TCC。以前这些授权藏在设置页角落里，用户要等
//! 某个功能失败（`trusted=false`）才发现。这里改成：启动时一次列清真正需要
//! 的权限，缺哪项就把人送到哪一页，勾完切回来状态自动更新。
//!
//! Windows 没有这套授权（UIA 同权限级别直接可读，写登录态只受文件占用影响），
//! 返回空清单，前端据此不弹引导。

use serde_json::{json, Value};
use std::sync::OnceLock;

const BUNDLE_ID: &str = "com.wbcheckin.desktop";

/// 当前 macOS 版本号（如 `27.2.1`）；非 macOS 返回空串。
fn os_version() -> String {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("/usr/bin/sw_vers")
            .arg("-productVersion")
            .output()
            .ok()
            .and_then(|out| String::from_utf8(out.stdout).ok())
            .map(|text| text.trim().to_string())
            .unwrap_or_default()
    }
    #[cfg(not(target_os = "macos"))]
    {
        String::new()
    }
}

/// 系统设置里这个面板的显示名。macOS 27 起「辅助功能」改叫「设备控制和数据访问」，
/// 引导里的标题与路径要跟实际打开的那一页对上，否则用户照着找不到。
fn ax_panel_name() -> &'static str {
    static NAME: OnceLock<&'static str> = OnceLock::new();
    NAME.get_or_init(|| {
        let major = os_version()
            .split('.')
            .next()
            .and_then(|part| part.parse::<u32>().ok())
            .unwrap_or(0);
        if major >= 27 {
            "设备控制和数据访问"
        } else {
            "辅助功能"
        }
    })
}

/// 当前运行的是哪份 App。用来诊断「授权对不上」：从 dmg 挂载卷或
/// App Translocation 临时目录里运行，系统设置登记的路径/身份就可能和
/// 重装后拖进「应用程序」的那份不一致。
fn app_bundle_path() -> String {
    let exe = std::env::current_exe().unwrap_or_default();
    // .../WB-Checkin.app/Contents/MacOS/wb-checkin → .../WB-Checkin.app
    let bundle = exe
        .parent()
        .and_then(|macos| macos.parent())
        .and_then(|contents| contents.parent())
        .unwrap_or(exe.as_path());
    bundle.to_string_lossy().to_string()
}

fn running_transient(app_path: &str) -> bool {
    app_path.starts_with("/Volumes/") || app_path.contains("/AppTranslocation/")
}

/// 需要的系统权限清单与当前状态。
pub fn status() -> Value {
    #[cfg(target_os = "macos")]
    {
        let ax = crate::axdrive::status();
        let accessibility = ax.get("trusted").and_then(Value::as_bool).unwrap_or(false);

        let pre = crate::switch::preflight();
        let auth_file = pre
            .get("authFilePath")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let auth_dir_exists = std::path::Path::new(auth_file)
            .parent()
            .map(|dir| dir.exists())
            .unwrap_or(false);
        let writable = pre
            .get("authFileWritable")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let ax_panel = ax_panel_name();
        let mut items = vec![json!({
            "id": "accessibility",
            "title": ax_panel,
            "ok": accessibility,
            "detail": "替你在 WorkBuddy 客户端里点一下界面 —— 「待体验」里的召唤专家这类任务只能这样完成。",
            "where": format!("系统设置 → 隐私与安全性 → {ax_panel}"),
        })];

        // 登录态目录不存在（客户端还没装）时没得写，也就谈不上缺授权；
        // 不把它列进清单，免得还没装客户端就先弹一个查不了的权限。
        if auth_dir_exists {
            items.push(json!({
                "id": "app_management",
                "title": "App 管理",
                "ok": writable,
                "detail": "切换账号要改写 WorkBuddy 的登录态文件。",
                "where": "系统设置 → 隐私与安全性 → App 管理",
            }));
        }

        let app_path = app_bundle_path();
        json!({
            "platform": "macos",
            "items": items,
            "osVersion": os_version(),
            "appPath": app_path,
            "transient": running_transient(&app_path),
        })
    }

    #[cfg(not(target_os = "macos"))]
    {
        json!({ "platform": "windows", "items": [] })
    }
}

/// 把用户送到对应权限的系统设置面板。
///
/// 「辅助功能」走 `axdrive::request_trust`：它先弹一次系统授权提示，再打开
/// 对应面板（系统自己的引导比纯跳转清楚）。「App 管理」没有查询/请求 API，
/// 直接打开「隐私与安全性 → App 管理」子页（锚点取自系统 SecurityPrivacy
/// 的 TCCServiceList：kTCCServiceSystemPolicyAppBundles → Privacy_AppBundles）。
pub fn open_settings(id: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        match id {
            "accessibility" => {
                let _ = crate::axdrive::request_trust();
                Ok(())
            }
            "app_management" => std::process::Command::new("open")
                .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_AppBundles")
                .spawn()
                .map(|_| ())
                .map_err(|error| format!("打开系统设置失败：{error}")),
            other => Err(format!("未知的权限项：{other}")),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = id;
        Ok(())
    }
}

/// 清掉本 App 的「辅助功能 / 设备控制和数据访问」授权记录。
///
/// 旧版（adhoc 构建）留下的 TCC 记录按旧二进制 cdhash 绑定：系统设置里开关
/// 看着是开的，当前证书签名的 App 调 `AXIsProcessTrusted()` 仍是 false。
/// 这种记录只能整个移除后重新勾一次，不能靠重启 App 解决。
pub fn reset_accessibility() -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new("/usr/bin/tccutil")
            .args(["reset", "Accessibility", BUNDLE_ID])
            .output()
            .map_err(|error| format!("tccutil 执行失败：{error}"))?;
        if !out.status.success() {
            let detail = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(format!("tccutil 重置授权失败：{detail}"));
        }
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(())
    }
}
