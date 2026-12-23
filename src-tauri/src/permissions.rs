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
        static VERSION: OnceLock<String> = OnceLock::new();
        VERSION
            .get_or_init(|| {
                std::process::Command::new("/usr/bin/sw_vers")
                    .arg("-productVersion")
                    .output()
                    .ok()
                    .and_then(|out| String::from_utf8(out.stdout).ok())
                    .map(|text| text.trim().to_string())
                    .unwrap_or_default()
            })
            .clone()
    }
    #[cfg(not(target_os = "macos"))]
    {
        String::new()
    }
}

/// 把 `27.2.1` 这类版本号解析成 `(major, minor)`，解析不出来的部分按 0 处理。
fn version_tuple(text: &str) -> (u32, u32) {
    let mut parts = text.split('.');
    let major = parts.next().and_then(|part| part.parse().ok()).unwrap_or(0);
    let minor = parts.next().and_then(|part| part.parse().ok()).unwrap_or(0);
    (major, minor)
}

/// 系统设置里控制其他应用那一页的标题、说明与操作步骤。
struct AxPanel {
    title: &'static str,
    where_: &'static str,
    detail: &'static str,
    steps: Vec<&'static str>,
}

/// 按 macOS 版本给出对应的授权页与引导。
///
/// 苹果这几年连着改这套权限的名字和授予方式：
/// - macOS 26 及以前：「辅助功能」，列表里打勾；
/// - macOS 27.0–27.2：「设备控制和数据访问」，还是列表里打勾；
/// - macOS 27.3 起拆成「系统与 App 保护覆盖」与「辅助功能（仅辅助技术）」，
///   控制其他 App 归前者，而且不再弹系统提示、也不能直接打勾，必须在设置里
///   点「+」手动添加本应用并选择「覆盖系统保护」（其他窗口管理 / 自动化工具
///   如 LaunchOS、LinguaX 也都在引导用户走这套流程）。
fn ax_panel_for(major: u32, minor: u32) -> AxPanel {
    if (major, minor) >= (27, 3) {
        AxPanel {
            title: "系统与 App 保护覆盖",
            where_: "系统设置 → 隐私与安全性 → 系统与 App 保护覆盖",
            detail: "替你在 WorkBuddy 客户端里点一下界面 —— 「待体验」里的「去体验」只能这样完成。本应用只操作 WorkBuddy，但模拟按键需要「覆盖系统保护」。",
            steps: vec![
                "点「去授权」打开系统设置；没跳到对应页就手动进「隐私与安全性 → 系统与 App 保护覆盖」。",
                "点应用列表左下角「+」，选取「应用程序」里的 WB-Checkin.app。",
                "在弹窗左下角点「覆盖系统保护」，按顺序逐项点「好」，最后点「允许系统与 App 保护覆盖」。",
                "切回本窗口会自动变成已授权；没变就按 ⌘Q 退出本应用再打开一次。",
            ],
        }
    } else if major >= 27 {
        AxPanel {
            title: "设备控制和数据访问",
            where_: "系统设置 → 隐私与安全性 → 设备控制和数据访问",
            detail: "替你在 WorkBuddy 客户端里点一下界面 —— 「待体验」里的「去体验」只能这样完成。",
            steps: vec![
                "点「去授权」打开系统设置，在列表里打开 WB-Checkin 的开关（列表里没有就点左下角「+」添加；可能需要输入密码）。",
                "勾完切回本应用，会自动变成已授权。",
            ],
        }
    } else {
        AxPanel {
            title: "辅助功能",
            where_: "系统设置 → 隐私与安全性 → 辅助功能",
            detail: "替你在 WorkBuddy 客户端里点一下界面 —— 「待体验」里的「去体验」只能这样完成。",
            steps: vec![
                "点「去授权」打开系统设置，在列表里勾选 WB-Checkin（列表里没有就点左下角「+」添加）。",
                "勾完切回本应用，会自动变成已授权。",
            ],
        }
    }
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

        let (major, minor) = version_tuple(&os_version());
        let panel = ax_panel_for(major, minor);
        let partial = ax.get("targetTrusted").and_then(Value::as_bool).unwrap_or(false)
            && !accessibility;
        let mut items = vec![json!({
            "id": "accessibility",
            "title": panel.title,
            "ok": accessibility,
            "detail": panel.detail,
            "where": panel.where_,
            "steps": panel.steps,
            "partialAccess": partial,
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
                "steps": [
                    "点「去授权」打开系统设置，在「App 管理」里打开 WB-Checkin 的开关；列表里没有就点左下角「+」添加本应用。",
                    "按提示输入密码确认，切回本应用会自动刷新。",
                ],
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
/// 「辅助功能 / 设备控制和数据访问」走 `axdrive::request_trust`：只打开对应面板
/// （27.3 起顺带按目标 App 发起一次请求，不再弹旧的系统提示——设置页本身就能勾选，
/// 再弹一个提示既重复，勾完开关后它也不会自动消失）。「App 管理」没有查询/请求 API，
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_tuple_parses_major_and_minor() {
        assert_eq!(version_tuple("27.3"), (27, 3));
        assert_eq!(version_tuple("27.2.1"), (27, 2));
        assert_eq!(version_tuple("26"), (26, 0));
        assert_eq!(version_tuple(""), (0, 0));
    }

    #[test]
    fn panel_follows_macos_permission_renames() {
        let legacy = ax_panel_for(26, 6);
        assert_eq!(legacy.title, "辅助功能");
        assert!(legacy.where_.contains("辅助功能"));

        let dev = ax_panel_for(27, 2);
        assert_eq!(dev.title, "设备控制和数据访问");

        // 27.3 起拆分权限，控制其他 App 走「系统与 App 保护覆盖」，且必须手动 + 添加
        for (major, minor) in [(27, 3), (27, 4), (28, 0)] {
            let split = ax_panel_for(major, minor);
            assert_eq!(split.title, "系统与 App 保护覆盖");
            assert!(split.where_.contains("系统与 App 保护覆盖"));
            assert!(split.steps.iter().any(|step| step.contains("+")));
            assert!(split.steps.iter().any(|step| step.contains("覆盖系统保护")));
        }
    }
}
