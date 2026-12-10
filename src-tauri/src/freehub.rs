//! 免费渠道（本地网关）配置：把 `127.0.0.1:8901/admin/api/*` 代理给前端。
//!
//! 网关是一个独立的 LaunchAgent（`ai.wbgateway.openrouter-free`），有它时本模块
//! 只是转发一层；没装或没起时 `state()` 返回 `offline` 而不是报错，面板据此显示
//! 「网关未运行」，不会让整个界面变成一个红条。
//!
//! 仍然遵守本应用的总原则：**不新开端口、前端不直接发 HTTP**，出站只有这一条
//! 到本机回环地址的连接，且不带任何来自外部的输入拼进 URL 路径（一律走白名单路径）。

use serde_json::{json, Value};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// 网关正在解包 / 注册 / 重启。
///
/// 换一台电脑首发时，`ensure_installed` 要拷 100MB 的 node 和十几份脚本，慢机器上
/// 十几秒才轮到 `launchctl bootstrap`；升级时脚本一改就得 kickstart，中间也有一两秒
/// 端口是空的。这两段时间面板一定连不上 —— 这是「正在装」，不是「坏了」。
/// `bootstrap_on_launch` 会用这个标记把窗口框出来，读接口据此决定等多久。
static GATEWAY_STARTING: AtomicBool = AtomicBool::new(false);

pub fn gateway_starting() -> bool {
    GATEWAY_STARTING.load(Ordering::SeqCst)
}

/// 网关端口是否已能建连。同步实现：调用方是 app 启动的后台线程，不该为了探测引入 async。
fn gateway_listening() -> bool {
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], PORT));
    std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok()
}

/// OrcaTerm 模型显示名：只给「单独注入」的模型用，键是网关里的真实 ID。
const ORCATERM_LABELS: &[(&str, &str)] = &[
    ("TokenHub/deepseek-v4.1-flash", "DeepSeek V4.1 Flash"),
    ("TokenHub/deepseek-v4-flash",   "DeepSeek V4 Flash"),
    ("TokenHub/deepseek-v4-pro",     "DeepSeek V4 Pro"),
    ("TokenHub/kimi-k3",             "Kimi K3"),
    ("TokenHub/glm-5.3-flash",       "GLM 5.3 Flash"),
    ("TokenHub/glm-5.3",             "GLM 5.3"),
    ("TokenHub/glm-5.2",             "GLM 5.2"),
    ("Hunyuan3/hy3",                 "Hunyuan 3"),
];

/// 官方清单还没拉到时用的兜底名称；正常情况名字来自 config.json 的 doubao.catalog（动态，含第三方模型）
const DOUBAO_LABELS: &[(&str, &str)] = &[
    ("doubao",       "快速"),
    ("doubao-turbo", "专家"),
];

/// 三个「网页额度 / OAuth」平台。注入哪些模型由网关 config.json 的 `inject` 决定：
///   enabled —— 平台开关，关掉就把该平台条目从 models.json 全部清掉
///   inject  —— 真正写进 WorkBuddy 的条目，默认只有 `auto`（单独模型默认不写，模型列表才不臃肿）
const PROVIDERS: &[(&str, &str)] = &[
    ("orcaterm", "OrcaTerm"),
    ("doubao", "Doubao"),
    ("antigravity", "Antigravity"),
    ("loomy", "Loomy"),
    // 「Any」是免费池那十几家自填 key 的渠道，合成一个入口（auto）。
    // 它有自己的开关，只决定这一个入口写不写，跟上面四个平台互不影响。
    ("any", "Any"),
];

const PORT: u16 = 8901;
const LAUNCH_LABEL: &str = "ai.wbgateway.openrouter-free";
/// app 内置网关资源目录（在 bundle 的 Resources 下），首次启动解包到用户目录。
const BUNDLE_DIR: &str = "gateway-bundle";
/// 随包更新的脚本；config.json 不在其中 —— 那份一旦落盘就是用户私有配置，绝不覆盖。
///
/// `node` / `node-x64` / `node.exe` 是运行时二进制，不参与脚本的逐字节同步，
/// 由各自平台的分支单独处理（见 `install_node` 与 Windows 的 node.exe 段）。
const BUNDLE_FILES: &[&str] = &[
    "gateway.mjs", "admin.html", "orcaterm_auth.mjs", "doubao_bridge.mjs", "antigravity.mjs", "loomy.mjs",
    "loomy-login.html", "loomy-verify.html",
    "run.sh", "node", "node-x64", "README.md",
];

/// 二进制文件，不参与脚本内容比对。
fn is_binary(name: &str) -> bool {
    matches!(name, "node" | "node-x64" | "node.exe")
}

fn gateway_dir() -> PathBuf {
    crate::paths::home_dir().join(".wb-checkin-gateway")
}

fn plist_path() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        crate::paths::home_dir()
            .join("Library/LaunchAgents")
            .join(format!("{LAUNCH_LABEL}.plist"))
    }
    // Windows 没有 LaunchAgent，诊断面板里这一项改指 run.cmd（用户能双击自查）
    #[cfg(target_os = "windows")]
    {
        run_cmd_path()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        gateway_dir().join("run.sh")
    }
}

fn copy_file(src: &Path, dst: &Path, executable: bool) -> Result<(), String> {
    std::fs::copy(src, dst)
        .map_err(|error| format!("复制 {} 失败：{}", src.display(), error))?;
    #[cfg(unix)]
    if executable {
        std::fs::set_permissions(dst, std::fs::Permissions::from_mode(0o755))
            .map_err(|error| format!("设置可执行权限失败：{}", error))?;
    }
    Ok(())
}

/// 当前进程实际运行的 CPU 架构。通用包里 Rust 代码有两份，系统按机器选中的那份跑，
/// 所以这里的值等于「用户这台机器是什么架构」。
fn running_arch() -> &'static str {
    if cfg!(target_arch = "x86_64") { "x86_64" } else { "aarch64" }
}

/// 通用包里要解包哪一份 node：Apple 芯片用 `node`，Intel 用 `node-x64`。
#[cfg(target_os = "macos")]
fn node_source() -> &'static str {
    if cfg!(target_arch = "x86_64") { "node-x64" } else { "node" }
}

/// 从 app Resources 复制到家目录的 node 会被 macOS 打上 com.apple.provenance 隔离标记，
/// 直接执行会被 SIGKILL（exit 137）—— 症状就是扫码登录点了没反应、登录器秒退。
/// 必须 adhoc 重签才能清掉标记。
#[cfg(target_os = "macos")]
fn resign_node(path: &Path) -> Result<(), String> {
    let output = Command::new("/usr/bin/codesign")
        .args(["--force", "--sign", "-", &path.to_string_lossy()])
        .output()
        .map_err(|error| format!("调用 codesign 失败：{error}"))?;
    if output.status.success() {
        return Ok(());
    }
    Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
}

/// node 能不能真跑起来。只看 -x 权限不够：带 provenance 的文件有执行位但一跑就被杀。
#[cfg(target_os = "macos")]
fn node_runs(path: &Path) -> bool {
    Command::new(path)
        .args(["-e", ""])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// 每次启动自检：内置 node 跑不起来就自愈。两种成因都要覆盖 ——
/// ① 被系统打上 provenance 后 SIGKILL（重签）；② 架构不对（Intel 机器上留着 arm64 的 node）。
#[cfg(target_os = "macos")]
fn ensure_node_runnable(resource_dir: &Path) {
    let node = gateway_dir().join("node");
    if !node.exists() || node_runs(&node) {
        return;
    }
    let marker = gateway_dir().join(".node-arch");
    let installed = std::fs::read_to_string(&marker).unwrap_or_default();
    if installed.trim() != running_arch() {
        let src = resource_dir.join(BUNDLE_DIR).join(node_source());
        if src.exists() && copy_file(&src, &node, true).is_ok() {
            let _ = resign_node(&node);
            let _ = std::fs::write(&marker, running_arch());
            if node_runs(&node) {
                eprintln!("[freehub] node 架构不符，已换成 {} 版", running_arch());
                return;
            }
        }
    }
    eprintln!("[freehub] 内置 node 无法执行，尝试重签…");
    match resign_node(&node) {
        Ok(()) if node_runs(&node) => eprintln!("[freehub] node 重签成功，已恢复"),
        Ok(()) => eprintln!("[freehub] node 重签后仍无法执行"),
        Err(error) => eprintln!("[freehub] node 重签失败：{error}"),
    }
}

// ---------------------------------------------------------------------------
// Windows：没有 launchd，网关是一个独立 node 进程 —— app 启动时拉起、脚本变了就杀掉重拉。
// 端口探活比查进程名可靠：node.exe 可能是别家的进程。
// ---------------------------------------------------------------------------

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(target_os = "windows")]
fn gateway_pid_path() -> PathBuf {
    gateway_dir().join(".gateway.pid")
}

#[cfg(target_os = "windows")]
fn gateway_alive() -> bool {
    use std::net::{SocketAddr, TcpStream};
    let addr: SocketAddr = ([127, 0, 0, 1], PORT).into();
    TcpStream::connect_timeout(&addr, Duration::from_millis(400)).is_ok()
}

#[cfg(target_os = "windows")]
fn run_cmd_path() -> PathBuf {
    gateway_dir().join("run.cmd")
}

/// 杀掉网关进程：pid 由 gateway.mjs 启动时写进 `.gateway.pid`。
/// 只认这个 pid，别用 `taskkill /IM node.exe` —— 会把用户自己跑的 node 一起杀掉。
#[cfg(target_os = "windows")]
fn kill_gateway() {
    use std::os::windows::process::CommandExt;
    let pid = std::fs::read_to_string(gateway_pid_path())
        .ok()
        .and_then(|text| text.trim().parse::<u32>().ok());
    if let Some(pid) = pid {
        // pid 会被系统复用。上一次异常退出留下 pid 文件时，直接 taskkill 可能打到
        // 用户自己的无关进程 —— 先确认这个 pid 现在真的是 node.exe 再杀。
        let looks_like_node = Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map(|output| {
                String::from_utf8_lossy(&output.stdout)
                    .to_ascii_lowercase()
                    .contains("node.exe")
            })
            .unwrap_or(false);
        if looks_like_node {
            let _ = Command::new("taskkill")
                .args(["/PID", &pid.to_string(), "/F"])
                .creation_flags(CREATE_NO_WINDOW)
                .output();
        } else {
            eprintln!("[freehub] pid {pid} 已不是网关进程，跳过 kill");
        }
    }
    let _ = std::fs::remove_file(gateway_pid_path());
    // 等端口真正释放，否则新进程 bind 会 EADDRINUSE
    for _ in 0..20 {
        if !gateway_alive() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(target_os = "windows")]
fn spawn_gateway() -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    use std::process::Stdio;
    let dir = gateway_dir();
    let builtin = dir.join("node.exe");
    let node = if builtin.exists() { builtin } else { PathBuf::from("node") };
    let log = |name: &str| -> Result<std::fs::File, String> {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join(name))
            .map_err(|error| format!("打开 {name} 失败：{error}"))
    };
    Command::new(&node)
        .arg(dir.join("gateway.mjs"))
        .current_dir(&dir)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log("stdout.log")?))
        .stderr(Stdio::from(log("stderr.log")?))
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|error| format!("启动网关进程失败：{error}（node={}）", node.display()))?;
    Ok(())
}

/// 给用户留一个能自己双击试的入口（诊断面板里会显示这个路径）。
#[cfg(target_os = "windows")]
fn write_run_cmd(dir: &Path) -> Result<(), String> {
    let body = "@echo off\r\nchcp 65001 >nul\r\ncd /d \"%~dp0\"\r\n\
if exist node.exe ( node.exe gateway.mjs ) else ( node gateway.mjs )\r\n";
    std::fs::write(dir.join("run.cmd"), body).map_err(|error| format!("写 run.cmd 失败：{error}"))
}

#[cfg(target_os = "windows")]
fn ensure_installed_windows(resource_dir: &Path) -> Result<bool, String> {
    let bundle = resource_dir.join(BUNDLE_DIR);
    if !bundle.is_dir() {
        return Err(format!("app 内置网关缺失：{}", bundle.display()));
    }
    let dir = gateway_dir();
    std::fs::create_dir_all(&dir).map_err(|error| format!("创建网关目录失败：{error}"))?;
    let cfg = dir.join("config.json");
    let first_install = !cfg.exists();
    let version = env!("CARGO_PKG_VERSION");
    let marker = dir.join(".bundle-version");
    let installed_version = std::fs::read_to_string(&marker).unwrap_or_default();
    let version_changed = installed_version.trim() != version;
    let mut changed = false;

    // 脚本逐个按内容比对：版本号没动但打了新包也能同步过去。
    // 包里缺席的文件跳过（Windows 包里没有 mac 的 node / node-x64），不因此中断安装。
    for name in BUNDLE_FILES
        .iter()
        .filter(|name| !is_binary(name) && **name != "run.sh")
    {
        let src = bundle.join(name);
        if !src.exists() {
            continue;
        }
        let dst = dir.join(name);
        if same_content(&src, &dst) {
            continue;
        }
        copy_file(&src, &dst, false)?;
        eprintln!("[freehub] gateway script updated: {name}");
        changed = true;
    }

    // node.exe 同样是几十 MB 的二进制，只在首次安装或版本变化时复制
    let node = dir.join("node.exe");
    let src_node = bundle.join("node.exe");
    if first_install || !node.exists() || version_changed {
        if src_node.exists() {
            copy_file(&src_node, &node, false)?;
            changed = true;
        } else {
            // 不直接报错：机器上装了 node 也能跑（run.cmd 里有兜底）。
            // 但这种情况要在诊断面板里能看见，否则用户只会看到「网关未运行」。
            eprintln!("[freehub] bundle has no node.exe, falling back to system node in PATH");
        }
    }

    write_run_cmd(&dir)?;
    if first_install {
        let src_cfg = bundle.join("config.json");
        if !src_cfg.exists() {
            return Err(format!("app 内置网关配置缺失：{}", src_cfg.display()));
        }
        copy_file(&src_cfg, &cfg, false)?;
    }
    // 与 macOS 分支一致：升级时补齐模板新增的渠道/模型，失败则不写 marker 以便下次重试。
    if version_changed {
        merge_builtin_config(&bundle, &dir, &cfg)?;
        std::fs::write(&marker, version)
            .map_err(|error| format!("写版本标记失败：{error}"))?;
    }
    Ok(changed)
}

/// 两个文件字节完全相同？只比对大小 + 全量内容，脚本都是几十 KB，开销可忽略。
fn same_content(src: &Path, dst: &Path) -> bool {
    match (std::fs::metadata(src), std::fs::metadata(dst)) {
        (Ok(a), Ok(b)) if a.len() == b.len() => {}
        _ => return false,
    }
    match (std::fs::read(src), std::fs::read(dst)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// 把内置模板里本地缺失的渠道/模型合并进用户配置。
///
/// `ensure_installed` 只在首装时复制 config.json，之后升级只覆盖脚本 —— 模板里新增的
/// 免费渠道 / 模型老用户永远拿不到。这里补上这一环，规则见 `config_merge` 模块：
/// 只增不改、幂等、不产生悬空 tier 项、`_removed` 里列出的渠道跳过。
///
/// 失败返回 Err 而不是吞掉：调用方会因此不写 `.bundle-version`，下次启动自动重试，
/// 磁盘满 / 权限问题修好之后能自愈，不需要用户手动删 marker。
fn merge_builtin_config(bundle: &Path, dir: &Path, cfg: &Path) -> Result<(), String> {
    let local_text = match std::fs::read_to_string(cfg) {
        Ok(text) => text,
        Err(_) => return Ok(()), // 读不到就不动它，交给首装逻辑处理
    };
    let mut local: Value = match serde_json::from_str(&local_text) {
        Ok(value) => value,
        Err(error) => {
            eprintln!("[freehub] local config unparsable, merge skipped: {error}");
            return Ok(());
        }
    };
    let template_text = std::fs::read_to_string(bundle.join("config.json"))
        .map_err(|error| format!("读取内置模板失败：{error}"))?;
    let template: Value = serde_json::from_str(&template_text)
        .map_err(|error| format!("解析内置模板失败：{error}"))?;

    let report = crate::config_merge::merge_seed(&mut local, &template);
    if !report.changed() {
        return Ok(());
    }

    // 先备份再原子替换：合并一旦写坏，用户会丢 apiKey / cookie。
    let backup = dir.join("config.json.bak-merge");
    if let Err(error) = std::fs::copy(cfg, &backup) {
        eprintln!("[freehub] config backup before merge failed (continue): {error}");
    }

    let tmp = dir.join("config.json.tmp");
    let written = serde_json::to_string_pretty(&local)
        .map_err(|error| error.to_string())
        .and_then(|text| std::fs::write(&tmp, text + "\n").map_err(|e| e.to_string()))
        .and_then(|_| std::fs::rename(&tmp, cfg).map_err(|e| e.to_string()));
    match written {
        Ok(()) => {
            eprintln!(
                "[freehub] builtin config merged: +{} providers, +{} models, +{} queue entries",
                report.providers_added.len(),
                report.models_added.len(),
                report.tiers_added.len()
            );
            Ok(())
        }
        Err(error) => {
            let _ = std::fs::remove_file(&tmp);
            Err(format!("写入合并结果失败：{error}"))
        }
    }
}

/// 把 app 内置的网关解包到 ~/.wb-checkin-gateway（幂等）：
/// - 首次：复制全部脚本 + 无凭据的 config 模板（0600）；
/// - 升级：只覆盖脚本，config 原样保留（里面有用户自己申请的 key / cookie）；
/// - plist 每次按当前 $HOME 重写 —— fix 掉旧版写死 /Users/apreslavie 的问题。
///
/// 返回 `true` 表示脚本/二进制被改写过，调用方必须重启网关进程 ——
/// launchd 只在进程退出时重新读脚本，否则网关一直跑内存里的旧路由，
/// 表现就是升级后点豆包登录回「未知接口」(404)。
pub fn ensure_installed(resource_dir: &Path) -> Result<bool, String> {
    #[cfg(target_os = "macos")]
    {
        let bundle = resource_dir.join(BUNDLE_DIR);
        if !bundle.is_dir() {
            return Err(format!("app 内置网关缺失：{}", bundle.display()));
        }
        let dir = gateway_dir();
        std::fs::create_dir_all(&dir)
            .map_err(|error| format!("创建网关目录失败：{}", error))?;
        let cfg = dir.join("config.json");
        let first_install = !cfg.exists();
        let version = env!("CARGO_PKG_VERSION");
        let marker = dir.join(".bundle-version");
        let installed_version = std::fs::read_to_string(&marker).unwrap_or_default();
        let version_changed = installed_version.trim() != version;
        let mut changed = false;

        // 脚本逐个按内容比对：版本号相同但打了新包（或上次覆盖失败）也能同步过去。
        // 包里没有的文件直接跳过 —— Windows 包里没有 run.sh 之外的东西、通用包里两份 node，
        // 不该因为某份资源缺席就让整次安装失败。
        for name in BUNDLE_FILES.iter().filter(|name| !is_binary(name)) {
            let src = bundle.join(name);
            if !src.exists() {
                continue;
            }
            let dst = dir.join(name);
            if same_content(&src, &dst) {
                continue;
            }
            copy_file(&src, &dst, *name == "run.sh")?;
            eprintln!("[freehub] 网关脚本已更新：{name}");
            changed = true;
        }

        // node 是 100MB+ 的二进制，不参与逐字节比对：首次安装、版本变化或架构不匹配时才复制。
        // 包里带两份（node=arm64、node-x64=Intel），通用包在两种 Mac 上装出来的 app 是同一份，
        // 必须按当前机器挑 —— 挑错的表现是 node 一执行就退，网关永远不在线。
        let node = dir.join("node");
        let arch_marker = dir.join(".node-arch");
        let installed_arch = std::fs::read_to_string(&arch_marker).unwrap_or_default();
        let arch_changed = installed_arch.trim() != running_arch();
        if first_install || !node.exists() || arch_changed
            || (version_changed && !installed_version.trim().is_empty())
        {
            let src = bundle.join(node_source());
            if !src.exists() {
                return Err(format!(
                    "app 内置 node 缺失：{}（本机是 {} 架构）",
                    src.display(),
                    running_arch()
                ));
            }
            copy_file(&src, &node, true)?;
            // 复制后重签 node：跨目录复制会带 provenance，不重签会被系统 SIGKILL
            if let Err(error) = resign_node(&node) {
                eprintln!("[freehub] node 重签失败：{error}");
            }
            let _ = std::fs::write(&arch_marker, running_arch());
            changed = true;
        }

        if first_install {
            copy_file(&bundle.join("config.json"), &cfg, false)?;
            #[cfg(unix)]
            std::fs::set_permissions(&cfg, std::fs::Permissions::from_mode(0o600))
                .map_err(|error| format!("设置配置权限失败：{}", error))?;
        }
        // 升级时把模板新增的渠道/模型补进用户配置。首装时本地就是模板，合并为空操作。
        // 合并出错就不写 marker：下次启动重走升级分支即可重试，磁盘满/权限修好即自愈。
        if version_changed {
            merge_builtin_config(&bundle, &dir, &cfg)?;
            std::fs::write(&marker, version)
                .map_err(|error| format!("写版本标记失败：{}", error))?;
        }

        // 动态生成 plist：路径全用当前用户的 $HOME，不再写死任何用户名。
        let plist = plist_path();
        if let Some(parent) = plist.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("创建 LaunchAgents 目录失败：{}", error))?;
        }
        let run = dir.join("run.sh").display().to_string();
        let work = dir.display().to_string();
        let xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
<plist version=\"1.0\"><dict>\n\
<key>Label</key><string>{label}</string>\n\
<key>ProgramArguments</key><array><string>/bin/bash</string><string>{run}</string></array>\n\
<key>WorkingDirectory</key><string>{work}</string>\n\
<key>RunAtLoad</key><true/>\n\
<key>KeepAlive</key><true/>\n\
<key>ThrottleInterval</key><integer>10</integer>\n\
<key>StandardOutPath</key><string>{work}/stdout.log</string>\n\
<key>StandardErrorPath</key><string>{work}/stderr.log</string>\n\
</dict></plist>\n",
            label = LAUNCH_LABEL,
            run = run,
            work = work,
        );
        std::fs::write(&plist, xml)
            .map_err(|error| format!("写 LaunchAgent plist 失败：{}", error))?;
        Ok(changed)
    }
    #[cfg(target_os = "windows")]
    {
        ensure_installed_windows(resource_dir)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = resource_dir;
        Ok(false)
    }
}

/// 强制重启常驻网关（`kickstart -k`）。脚本被覆盖后必须走这一步，
/// 否则进程里跑的还是旧代码 —— 升级后新接口全变 404「未知接口」。
#[cfg(target_os = "macos")]
fn launchctl_kickstart() -> Result<(), String> {
    let script = format!("/bin/launchctl kickstart -k \"gui/$(id -u)/{LAUNCH_LABEL}\"");
    let output = Command::new("/bin/sh")
        .arg("-c")
        .arg(&script)
        .output()
        .map_err(|error| format!("调用 launchctl 失败：{error}"))?;
    if output.status.success() {
        return Ok(());
    }
    let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
    Err(if detail.is_empty() { "kickstart 失败".to_string() } else { detail })
}

/// 服务已加载就跳过 bootstrap；未加载则按当前 plist 注册（不覆盖用户已有服务）。
#[cfg(target_os = "macos")]
fn launchctl_bootstrap() -> Result<(), String> {
    let uid_output = Command::new("/usr/bin/id")
        .arg("-u")
        .output()
        .map_err(|error| format!("读取 uid 失败：{}", error))?;
    let uid = String::from_utf8_lossy(&uid_output.stdout).trim().to_string();
    let domain = format!("gui/{uid}");
    let service = format!("{domain}/{LAUNCH_LABEL}");
    let loaded = Command::new("/bin/launchctl")
        .args(["print", &service])
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false);
    if loaded {
        return Ok(());
    }
    let output = Command::new("/bin/launchctl")
        .args(["bootstrap", &domain, &plist_path().to_string_lossy()])
        .output()
        .map_err(|error| format!("调用 launchctl 失败：{}", error))?;
    if output.status.success() {
        return Ok(());
    }
    let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
    // 并发启动或旧接口加载过时会报 already loaded，视为成功
    if detail.contains("already") || detail.contains("service already") {
        return Ok(());
    }
    Err(if detail.is_empty() { "bootstrap 失败".to_string() } else { detail })
}

/// app 启动钩子调用：首次解包 + 注册常驻服务。失败只写日志，不阻断签到主流程。
pub fn bootstrap_on_launch(resource_dir: &Path) {
    GATEWAY_STARTING.store(true, Ordering::SeqCst);
    #[cfg(target_os = "macos")]
    {
        match ensure_installed(resource_dir) {
            Ok(changed) => {
                match launchctl_bootstrap() {
                    Ok(()) => eprintln!("[freehub] builtin gateway installed / loaded"),
                    Err(error) => eprintln!("[freehub] builtin gateway bootstrap failed: {error}"),
                }
                // 脚本有变化必须重启进程：launchd 不会因为文件改动去重载，
                // 不重启就一直吃旧路由（升级后豆包 / Antigravity 接口全部 404）。
                if changed {
                    match launchctl_kickstart() {
                        Ok(()) => eprintln!("[freehub] gateway restarted to load new scripts"),
                        Err(error) => eprintln!("[freehub] gateway restart failed: {error}"),
                    }
                }
            }
            Err(error) => eprintln!("[freehub] builtin gateway bootstrap failed: {error}"),
        }
        // 旧版本解包时没重签的 node：每次启动自检一次，发现被执行不了就自愈
        ensure_node_runnable(resource_dir);
    }
    #[cfg(target_os = "windows")]
    {
        match ensure_installed_windows(resource_dir) {
            Ok(changed) => {
                if !gateway_alive() {
                    match spawn_gateway() {
                        Ok(()) => eprintln!("[freehub] gateway started"),
                        Err(error) => eprintln!("[freehub] gateway start failed: {error}"),
                    }
                } else if changed {
                    // 脚本变了但进程还在跑旧代码：杀掉重拉，否则新接口全 404
                    kill_gateway();
                    match spawn_gateway() {
                        Ok(()) => eprintln!("[freehub] gateway restarted to load new scripts"),
                        Err(error) => eprintln!("[freehub] gateway restart failed: {error}"),
                    }
                }
            }
            Err(error) => eprintln!("[freehub] builtin gateway install failed: {error}"),
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = resource_dir;
    }
    // 等网关真能建连再撤掉「启动中」标记。面板拿这个标记决定等多久，撤早了它就
    // 回到「1 秒内连不上就判 offline」的短预算，首装那十几秒照样弹红字。
    if !gateway_listening() {
        for _ in 0..66 {
            if gateway_listening() {
                break;
            }
            std::thread::sleep(Duration::from_millis(300));
        }
    }
    let awake = gateway_listening();
    GATEWAY_STARTING.store(false, Ordering::SeqCst);
    if !awake {
        eprintln!("[freehub] 网关 20 秒内仍未监听 {PORT}，看 ~/.wb-checkin-gateway/gateway.log");
    }
    // 装了 app 就该能在 WorkBuddy 里选到模型：自动把条目写进 ~/.workbuddy/models.json
    match inject_workbuddy_models() {
        Ok(message) => eprintln!("[freehub] workbuddy models: {message}"),
        Err(error) => eprintln!("[freehub] workbuddy models inject failed: {error}"),
    }
}

fn wb_models_path() -> PathBuf {
    crate::paths::home_dir().join(".workbuddy").join("models.json")
}

/// 网关 config.json 的路径（注入开关存在这里，是「写哪些模型」的唯一事实来源）
fn gateway_config() -> Value {
    let path = gateway_dir().join("config.json");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(_) => return Value::Null,
    };
    serde_json::from_str(&text).unwrap_or(Value::Null)
}

/// 平台显示名 / 上下文上限
fn provider_meta(provider: &str) -> (&'static str, u64, &'static str) {
    match provider {
        "orcaterm" => ("OrcaTerm", 1_000_000, "OrcaTerm"),
        "doubao" => ("豆包", 128_000, "Doubao"),
        "loomy" => ("Loomy", 1_048_576, "Loomy"),
        // Any 一个入口代表整组免费池，上下文按里面最大的一档给
        "any" => ("Any", 1_000_000, "Any"),
        _ => ("Antigravity", 1_000_000, "Antigravity"),
    }
}

fn prettify(model: &str) -> String {
    let base = model.trim_start_matches("models/");
    base.split(|c| c == '-' || c == '_')
        .filter(|s| !s.is_empty())
        .map(|s| {
            let mut chars = s.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// 给「单独注入」的模型起个可读名字。auto 单独处理（自动轮换）。
fn entry_name(provider: &str, model: &str, cfg: &Value) -> String {
    let (vendor, _, _) = provider_meta(provider);
    if model == "auto" {
        return format!("{vendor} · 自动轮换");
    }
    let short = match provider {
        "orcaterm" => ORCATERM_LABELS
            .iter()
            .find(|(id, _)| *id == model)
            .map(|(_, name)| (*name).to_string()),
        "doubao" => cfg
            .pointer("/doubao/catalog/models")
            .and_then(Value::as_array)
            .and_then(|list| {
                list.iter()
                    .find(|m| m.get("id").and_then(Value::as_str) == Some(model))
                    .and_then(|m| m.get("name").and_then(Value::as_str))
                    .map(|s| s.to_string())
            })
            .or_else(|| {
                DOUBAO_LABELS
                    .iter()
                    .find(|(id, _)| *id == model)
                    .map(|(_, name)| (*name).to_string())
            }),
        "loomy" => cfg
            .pointer(&format!("/loomy/labels/{}", model.replace('~', "~0").replace('/', "~1")))
            .and_then(Value::as_str)
            .map(|s| s.to_string()),
        _ => cfg
            .pointer(&format!("/antigravity/labels/{}", model.replace('~', "~0").replace('/', "~1")))
            .and_then(Value::as_str)
            .map(|s| s.to_string()),
    };
    match short {
        Some(name) => format!("{vendor} · {name}"),
        None => format!("{vendor} · {}", prettify(model)),
    }
}

fn model_entry(provider: &str, model: &str, name: &str) -> Value {
    let (_, max_input, vendor) = provider_meta(provider);
    // Any 的入口就叫 auto（网关的「按分组挑一个能用的上游」），不加前缀 ——
    // 这样它跟老版本写进去的那条 auto 是同一条，不会在列表里出现两个 auto。
    let id = if provider == "any" {
        model.to_string()
    } else {
        format!("{provider}/{model}")
    };
    json!({
        "apiKey": "local",
        "id": id,
        "name": name,
        "maxInputTokens": max_input,
        "maxOutputTokens": 8096,
        "supportsImages": false,
        // 网关把上游 reasoning 拼进普通 content，不返回独立的 reasoning_content 帧。
        // 声明 true 会让 WorkBuddy 尝试「关闭思考」并在客户端校验时报错
        // （Current model does not support disabling thinking）。
        "supportsReasoning": false,
        "supportsToolCall": false,
        "url": format!("http://127.0.0.1:{PORT}/v1/chat/completions"),
        "useCustomProtocol": false,
        "vendor": vendor
    })
}

/// 读 config.json 里某个平台的注入计划：`(启用, 要写进 models.json 的模型列表)`
fn inject_plan(cfg: &Value, provider: &str) -> (bool, Vec<String>) {
    // 老配置没有 inject 节点：一律按「不开」处理。没显式打开就不写 models.json，
    // 打开这件事只由用户在面板里做，登录成功也不替用户做决定。
    let default_enabled = false;
    let node = cfg.get("inject").and_then(|v| v.get(provider));
    let enabled = node
        .and_then(|v| v.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(default_enabled);
    let mut models: Vec<String> = node
        .and_then(|v| v.get("inject"))
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    if models.is_empty() {
        models.push("auto".to_string());
    }
    (enabled, models)
}

/// 网关记下的「上游明确拒过这份凭据」的渠道，值是凭据指纹。
///
/// 面板说「已登录」不等于能用：cookie 过期、账号地区不开放，上游回了 401/403，
/// 而 refresh_token 还在。这种情况下把它写进 models.json，用户选中就是一句
/// 「鉴权失败」，比列表里没有这个模型更让人困惑。
fn auth_failed_channels() -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    let Ok(text) = std::fs::read_to_string(gateway_dir().join(".auth-failed.json")) else {
        return out;
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return out;
    };
    if let Some(map) = value.as_object() {
        for (kind, record) in map {
            if let Some(fp) = record.get("fp").and_then(Value::as_str) {
                out.insert(kind.clone(), fp.to_string());
            }
        }
    }
    out
}

/// 与网关 `credFp()` 同一算法（字符数 + FNV-1a 32 位），用来判断凭据是否换过。
fn cred_fp(value: &str) -> String {
    let mut hash: u32 = 2_166_136_261;
    for unit in value.chars() {
        hash ^= unit as u32;
        hash = hash.wrapping_mul(16_777_619);
    }
    format!("{}-{hash:x}", value.chars().count())
}

/// 取渠道当前凭据，顺序与网关 `credOf()` 一致。
fn provider_credential(cfg: &Value, provider: &str) -> String {
    let node = cfg.pointer(&format!("/providers/{provider}")).cloned().unwrap_or(Value::Null);
    for key in ["cookie", "refresh_token", "session", "apiKey"] {
        if let Some(text) = node.get(key).and_then(Value::as_str) {
            if !text.is_empty() {
                return text.to_string();
            }
        }
    }
    String::new()
}

/// models.json 的真实结构：历史版本是纯数组，新版可能包成 `{"models":[...]}`。
/// 两种都认，且**按原结构写回** —— 把别人的配置格式改坏，WorkBuddy 会直接读不出来。
struct ModelsFile {
    path: PathBuf,
    list: Vec<Value>,
    wrapper: Option<Value>,
}

impl ModelsFile {
    fn load() -> Result<Self, String> {
        // 国内版 ~/.workbuddy，国际版 ~/.workbuddy-ai：存在哪个写哪个，都不存在就建国内版。
        let home = crate::paths::home_dir();
        let candidates = [
            home.join(".workbuddy").join("models.json"),
            home.join(".workbuddy-ai").join("models.json"),
        ];
        let path = candidates
            .iter()
            .find(|path| path.exists())
            .cloned()
            .unwrap_or_else(|| candidates[0].clone());
        if !path.exists() {
            return Ok(Self { path, list: Vec::new(), wrapper: None });
        }
        let text = std::fs::read_to_string(&path)
            .map_err(|error| format!("读取 {} 失败：{error}", path.display()))?;
        if text.trim().is_empty() {
            return Ok(Self { path, list: Vec::new(), wrapper: None });
        }
        let value: Value = serde_json::from_str(&text)
            .map_err(|error| format!("{} 不是合法 JSON（{error}），未改动", path.display()))?;
        match value {
            Value::Array(list) => Ok(Self { path, list, wrapper: None }),
            Value::Object(_) => {
                let list = value
                    .get("models")
                    .and_then(Value::as_array)
                    .cloned()
                    .ok_or_else(|| format!("{} 是对象但没有 models 数组，未改动", path.display()))?;
                Ok(Self { path, list, wrapper: Some(value) })
            }
            _ => Err(format!("{} 既不是数组也不是对象，未改动", path.display())),
        }
    }

    fn serialize(&self, list: &[Value]) -> Result<String, String> {
        let value = match &self.wrapper {
            Some(wrapper) => {
                let mut wrapper = wrapper.clone();
                wrapper["models"] = Value::Array(list.to_vec());
                wrapper
            }
            None => Value::Array(list.to_vec()),
        };
        serde_json::to_string_pretty(&value).map_err(|error| format!("序列化失败：{error}"))
    }
}

fn inject_status_path() -> PathBuf {
    gateway_dir().join(".inject-status.json")
}

/// 每次注入的结果落盘：面板「诊断」直接读它 —— 别人机器上不用再猜「为什么模型列表是空的」。
fn write_inject_status(result: &Result<String, String>, path: &Path, count: usize) {
    let payload = json!({
        "at": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or_default(),
        "ok": result.is_ok(),
        "message": match result { Ok(message) => message.clone(), Err(error) => error.clone() },
        "modelsPath": path.display().to_string(),
        "modelsCount": count,
        "appVersion": env!("CARGO_PKG_VERSION"),
    });
    if let Ok(text) = serde_json::to_string_pretty(&payload) {
        let _ = std::fs::write(inject_status_path(), text);
    }
}

/// 把各平台的模型写进 WorkBuddy 的 models.json（每次都覆盖旧配置）：
/// - 先删掉本应用写入过的全部条目（含已下线 / 已关闭平台的旧 ID），再写当前这一套；
/// - 平台开关关闭 → 该平台一个条目都不写（等于从 WorkBuddy 里清掉）；
/// - 平台下的模型勾选决定写哪些，默认只有「自动轮换」一个；
/// - 其余渠道的模型条目一个不动；每次真正改动前都备份原文件。
pub fn inject_workbuddy_models() -> Result<String, String> {
    // 迁移：以前有一层「自定义模型总开关」，关掉时会把指向 :8901 的条目整套暂存到
    // models-stash.json。那层已经拿掉了（每个平台只认自己的开关），也就再没有
    // 「重新打开总开关」这个动作 —— 暂存必须在这里贴回去，否则自填 key 那十几条
    // 模型永远回不来。贴回后 stash 文件即删，重复调用没有副作用。
    let restored = crate::models::restore_stash(&crate::models::stash_path());
    match inject_workbuddy_models_inner() {
        Ok((message, path, count)) => {
            let message = if restored > 0 {
                format!("{message}；已贴回 {restored} 条当初被总开关摘掉的条目")
            } else {
                message
            };
            write_inject_status(&Ok(message.clone()), &path, count);
            Ok(message)
        }
        Err(error) => {
            write_inject_status(&Err(error.clone()), &wb_models_path(), 0);
            Err(error)
        }
    }
}

/// 这一轮要写哪些平台：全部。写不写由各平台自己的开关决定，
/// 不再有一个"总开关"挡在前面 —— 那层隐藏前置会让面板上开着开关的平台其实没生效。
fn inject_targets() -> &'static [(&'static str, &'static str)] {
    PROVIDERS
}

fn inject_workbuddy_models_inner() -> Result<(String, PathBuf, usize), String> {
    let file = ModelsFile::load()?;
    let path = file.path.clone();
    let mut models = file.list.clone();
    let before = file.serialize(&models)?;

    // 旧版本写入过不带 TokenHub/ 前缀的 ID、已下线的模型、以及刚被关掉平台的整套条目，
    // 重新配置时一律按前缀 + vendor 清掉（只清本应用写入的，别的渠道不动）。
    let total = models.len();
    let mut kept: Vec<Value> = Vec::with_capacity(total);
    for model in models.drain(..) {
        let id = model.get("id").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
        let vendor = model.get("vendor").and_then(Value::as_str).unwrap_or("").trim().to_ascii_lowercase();
        // Any 的条目没有平台前缀（id 就是 auto），只认「指向本机网关」的那条 ——
        // 别人的同名模型、别的渠道写的 auto 一律不动。
        let url = model.get("url").and_then(Value::as_str).unwrap_or("");
        let any_owned = (id == "auto" || id == "any/auto")
            && url.contains(&format!("127.0.0.1:{PORT}"));
        let owned = any_owned
            || PROVIDERS.iter().any(|(p, v)| {
                id.starts_with(&format!("{p}/")) || vendor == p.to_ascii_lowercase() || vendor == v.to_ascii_lowercase()
            });
        if !owned {
            kept.push(model);
        }
    }
    let removed = total - kept.len();
    let kept_count = kept.len();
    let mut models = kept;

    let cfg = gateway_config();
    let failed_channels = auth_failed_channels();
    let mut written: Vec<(&str, usize)> = Vec::new();
    let mut disabled: Vec<String> = Vec::new();
    // 每个平台各写各的：写不写只由它自己的开关决定，没有跨平台的前置条件。
    let providers: &[(&str, &str)] = inject_targets();
    for (provider, _) in providers {
        let (enabled, list) = inject_plan(&cfg, provider);
        if !enabled {
            disabled.push(provider_meta(provider).0.to_string());
            continue;
        }
        // Any 一个入口代表整组免费池：一家可用渠道都没有时写进去也是必 401，先不写。
        if *provider == "any" {
            let ready = cfg
                .get("providers")
                .and_then(Value::as_object)
                .map(|map| {
                    map.iter().any(|(name, node)| {
                        // 四个平台由各自的开关管，不算进 Any 的可用性
                        if PROVIDERS.iter().any(|(key, _)| key == name) {
                            return false;
                        }
                        let off = node.get("disabled").and_then(Value::as_bool).unwrap_or(false);
                        let key = node
                            .get("apiKey")
                            .and_then(Value::as_str)
                            .map(|text| !text.trim().is_empty())
                            .unwrap_or(false)
                            || node.get("allowNoKey").and_then(Value::as_bool).unwrap_or(false);
                        !off && key
                    })
                })
                .unwrap_or(false);
            if !ready {
                disabled.push("Any（没有可用渠道）".to_string());
                continue;
            }
        }
        // 上游拒过这份凭据（地区不开放 / cookie 过期）就先不写：凭据一换指纹对不上，
        // 下次注入会自动回来，这里不需要用户去清任何标记。
        if let Some(fp) = failed_channels.get(*provider) {
            if *fp == cred_fp(&provider_credential(&cfg, provider)) {
                disabled.push(format!("{}（上游拒绝凭据）", provider_meta(provider).0));
                continue;
            }
        }
        // 没登录就别写：WorkBuddy 里挂着一个必然 401 的模型，比没有更让人困惑
        if *provider == "antigravity" {
            let logged = cfg
                .pointer("/providers/antigravity/refresh_token")
                .and_then(Value::as_str)
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false);
            if !logged {
                disabled.push("Antigravity（未登录）".to_string());
                continue;
            }
        }
        // Loomy 同理：没 session 时写进去的条目必然 401
        if *provider == "loomy" {
            let logged = cfg
                .pointer("/providers/loomy/session")
                .and_then(Value::as_str)
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false);
            if !logged {
                disabled.push("Loomy（未登录）".to_string());
                continue;
            }
        }
        let mut seen: Vec<String> = Vec::new();
        for model in list {
            if seen.iter().any(|m| m == &model) {
                continue;
            }
            seen.push(model.clone());
            let name = entry_name(provider, &model, &cfg);
            models.push(model_entry(provider, &model, &name));
        }
        written.push((provider_meta(provider).0, seen.len()));
    }

    let text = file.serialize(&models)?;
    let summary = || {
        if written.is_empty() {
            // 每个平台开关都关着时是常态：没有渠道被写入，别输出一个空字符串。
            return "没有启用的平台".to_string();
        }
        written
            .iter()
            .map(|(name, count)| format!("{name} {count} 个"))
            .collect::<Vec<_>>()
            .join(" + ")
    };
    let tail = |prefix: &str| {
        if disabled.is_empty() {
            String::new()
        } else {
            format!("{prefix}{} 未写入", disabled.join("、"))
        }
    };

    if text == before {
        let note = format!("WorkBuddy 配置已是最新（{}）{}", summary(), tail("；"));
        return Ok((note, path, models.len()));
    }

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("创建 {} 失败：{error}", parent.display()))?;
    }
    if path.exists() {
        let backup = path.with_extension(format!(
            "json.bak-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or_default()
        ));
        let _ = std::fs::copy(&path, &backup);
    }
    std::fs::write(&path, text)
        .map_err(|error| format!("写入 {} 失败：{error}", path.display()))?;
    Ok((
        format!(
            "已覆盖旧配置：清理 {removed} 条旧条目，写入 {}，合计 {} 条{}；其他 {kept_count} 条模型保留。重启 WorkBuddy 生效",
            summary(),
            models.len(),
            tail("，"),
        ),
        path,
        models.len(),
    ))
}


/// WorkBuddy 是否正在运行。models.json 是它启动时读一次的，注入完不重启就看不到新模型 ——
/// 这一条能解释大半「装完了但模型列表还是空的」。
fn workbuddy_running() -> bool {
    #[cfg(target_os = "macos")]
    {
        Command::new("/usr/bin/pgrep")
            .args(["-f", "WorkBuddy.app/Contents/MacOS"])
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false)
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        Command::new("tasklist")
            .args(["/FI", "IMAGENAME eq WorkBuddy.exe", "/NH"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map(|output| String::from_utf8_lossy(&output.stdout).contains("WorkBuddy.exe"))
            .unwrap_or(false)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        false
    }
}

/// 读日志尾部若干行（只读最后 16KB，网关日志可能已经几十 MB）。
fn tail_log(path: &Path, lines: usize) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(_) => return String::new(),
    };
    let len = file.metadata().map(|meta| meta.len()).unwrap_or(0);
    let _ = file.seek(SeekFrom::Start(len.saturating_sub(16 * 1024)));
    let mut buffer = String::new();
    let _ = file.read_to_string(&mut buffer);
    let collected: Vec<&str> = buffer.lines().filter(|line| !line.trim().is_empty()).collect();
    collected[collected.len().saturating_sub(lines)..].join("\n")
}

/// 一键诊断：把「别人机器上为什么用不了」要看的全部信息收成一块，
/// 面板复制出来就能定位问题，不用再一条条反问。
///
/// 关键判据只有四条：网关在不在跑、跑的是哪版脚本、models.json 写没写进去、三个平台登没登录。
pub async fn diagnostics() -> Value {
    let dir = gateway_dir();
    let cfg = gateway_config();
    let state_value = state().await;
    let online = !state_value.get("offline").and_then(Value::as_bool).unwrap_or(false);

    let bundle_version = std::fs::read_to_string(dir.join(".bundle-version"))
        .map(|text| text.trim().to_string())
        .unwrap_or_default();
    let models = ModelsFile::load();
    let (models_path, models_count, models_exists) = match &models {
        Ok(file) => (file.path.display().to_string(), file.list.len(), file.path.exists()),
        Err(_) => (wb_models_path().display().to_string(), 0, false),
    };
    let inject = std::fs::read_to_string(inject_status_path())
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .unwrap_or(Value::Null);

    // 平台登录态：网关在线时以它为准（它就是真正在发请求的那份进程）；
    // 离线时退回看 config.json 里有没有凭据，便于判断「是没登录还是网关没起」。
    let non_empty = |pointer: &str| {
        cfg.pointer(pointer)
            .and_then(Value::as_str)
            .map(|text| !text.trim().is_empty())
            .unwrap_or(false)
    };
    let platforms = json!({
        "orcaterm": {
            "cookie": non_empty("/providers/orcaterm/cookie"),
            // 用 credential 而不是「cookie 里有没有 skey」：cookie 过期但还在时，
            // 前者会说「不可用」，后者只会让人以为一切正常。
            "loggedIn": state_value.pointer("/orcaterm/credential").cloned().unwrap_or(Value::Null),
            "expired": state_value.pointer("/orcaterm/expired").and_then(Value::as_bool).unwrap_or(false),
            "error": state_value.pointer("/orcaterm/error").and_then(Value::as_str).unwrap_or(""),
        },
        "doubao": {
            "cookie": non_empty("/providers/doubao/cookie"),
            "catalog": state_value.pointer("/doubao/catalog").and_then(Value::as_array).map(|list| list.len()).unwrap_or(0),
            "fallbackModels": cfg.pointer("/doubao/models").and_then(Value::as_array).map(|list| list.len()).unwrap_or(0),
        },
        "antigravity": {
            "refreshToken": non_empty("/providers/antigravity/refresh_token"),
            "loggedIn": state_value.pointer("/antigravity/credential").cloned().unwrap_or(Value::Null),
            "expired": state_value.pointer("/antigravity/expired").and_then(Value::as_bool).unwrap_or(false),
            "error": state_value.pointer("/antigravity/error").and_then(Value::as_str).unwrap_or(""),
            "quota": state_value.pointer("/antigravity/quota").cloned().unwrap_or(Value::Null),
        },
        "loomy": {
            "session": non_empty("/providers/loomy/session"),
            "phone": non_empty("/providers/loomy/phone"),
            "loggedIn": state_value.pointer("/loomy/credential").cloned().unwrap_or(Value::Null),
            "expired": state_value.pointer("/loomy/expired").and_then(Value::as_bool).unwrap_or(false),
            "error": state_value.pointer("/loomy/error").and_then(Value::as_str).unwrap_or(""),
            "quota": state_value.pointer("/loomy/quota").cloned().unwrap_or(Value::Null),
        },
    });

    #[cfg(target_os = "macos")]
    let node_ok = node_runs(&dir.join("node"));
    #[cfg(target_os = "windows")]
    let node_ok = {
        use std::os::windows::process::CommandExt;
        let exe = dir.join("node.exe");
        exe.exists()
            && Command::new(&exe)
                .arg("-v")
                .creation_flags(CREATE_NO_WINDOW)
                .output()
                .map(|output| output.status.success())
                .unwrap_or(false)
    };
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let node_ok = false;

    let providers_with_key = cfg
        .get("providers")
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .filter(|(_, value)| {
                    value.get("apiKey").and_then(Value::as_str).map(|key| !key.trim().is_empty()).unwrap_or(false)
                })
                .count()
        })
        .unwrap_or(0);

    json!({
        "appVersion": env!("CARGO_PKG_VERSION"),
        "workbuddyRunning": workbuddy_running(),
        "gateway": {
            "url": format!("http://127.0.0.1:{PORT}"),
            "online": online,
            "runningVersion": state_value.get("version").cloned().unwrap_or(Value::Null),
            "bundleVersion": bundle_version,
            "uptimeSec": state_value.get("uptimeSec").cloned().unwrap_or(Value::Null),
            "queueSize": state_value.get("queueSize").cloned().unwrap_or(Value::Null),
            "skipped": state_value.get("skipped").cloned().unwrap_or(Value::Null),
            "message": state_value.get("message").cloned().unwrap_or(Value::Null),
            "nodeRunnable": node_ok,
        },
        "paths": {
            "dir": dir.display().to_string(),
            "config": dir.join("config.json").display().to_string(),
            "models": models_path,
            "modelsExists": models_exists,
            "modelsCount": models_count,
            "plist": plist_path().display().to_string(),
        },
        "providersWithKey": providers_with_key,
        "inject": inject,
        "platforms": platforms,
        "logs": {
            "stderr": tail_log(&dir.join("stderr.log"), 20),
            "stdout": tail_log(&dir.join("stdout.log"), 20),
            // 登录器是 detached 起的，崩了只会写这里（Chrome 不在 / node 被杀 / 二维码没出来）
            "doubaoLogin": tail_log(&dir.join("doubao-login.log"), 15),
            "orcatermLogin": tail_log(&dir.join("orcaterm-login.log"), 15),
        },
    })
}

fn endpoint() -> String {
    format!("http://127.0.0.1:{PORT}/admin/api")
}

fn client(timeout: u64) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(timeout))
        .build()
        .map_err(|error| format!("构建 HTTP 客户端失败：{error}"))
}

/// 网关被 kickstart 之后会有 1~2 秒端口是空的（launchd 只在进程退出时重读脚本，
/// 所以脚本一变就得重启进程）；换一台电脑首发时更久 —— `ensure_installed` 要拷
/// 100MB 的 node 加十几份脚本。面板打开的第一件事就是拉 /state，正好撞上这个窗口。
///
/// 只对「连不上」重试，把启动窗口吃掉；网关活着但回 4xx / 非 JSON 时不重试，
/// 错误原样抛出去 —— 那是真的配置问题，重试只会把报错拖慢。
fn state_budget_ms() -> u64 {
    if gateway_starting() {
        25_000
    } else {
        1_200
    }
}

async fn fetch_state(budget_ms: u64) -> Result<Value, String> {
    let started = std::time::Instant::now();
    loop {
        match call(reqwest::Method::GET, "/state", None, 8).await {
            Ok(value) => return Ok(value),
            Err(error) => {
                let retryable = error.starts_with("网关无响应");
                if !retryable || started.elapsed().as_millis() as u64 >= budget_ms {
                    return Err(error);
                }
                tokio::time::sleep(Duration::from_millis(400)).await;
            }
        }
    }
}

/// 只允许这几个管理路径，别的一律拒绝：这个函数是唯一的出站口。
fn allowed(path: &str) -> bool {
    matches!(
        path,
        "/state" | "/provider" | "/delete" | "/tier" | "/test" | "/inject" | "/errors"
    )
}

/// 网关自己记下的报错。
///
/// 聊天流量是 WorkBuddy 直连 8901 的，本进程看不到请求，只能问网关要。
/// 网关没起 / 旧版本没有这个接口时返回空清单 —— 拉不到错误不该让整个面板报错。
pub async fn recent_errors() -> Vec<Value> {
    match call(reqwest::Method::GET, "/errors", None, 2).await {
        Ok(value) => value
            .get("errors")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        Err(_) => Vec::new(),
    }
}

async fn call(method: reqwest::Method, path: &str, body: Option<Value>, timeout: u64) -> Result<Value, String> {
    if !allowed(path) {
        return Err(format!("不允许的网关路径：{path}"));
    }
    let mut request = client(timeout)?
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
        // 网关的 4xx 一律带 {ok:false,error}：把原文透给前端，别改写成笼统的一句话
        let reason = parsed
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("未知错误")
            .to_string();
        return Err(reason);
    }
    Ok(parsed)
}

/// 每日自检缓存：只留当天 results，跨天自动作废。路径与 config.json 同目录，
/// 不写进网关配置本身（那是渠道清单，混进探测结果会让 config 体量无意义地膨胀）。
fn daily_check_path() -> PathBuf {
    gateway_dir().join("daily-check.json")
}

fn local_day_key() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

/// 读缓存；跨天或格式不对一律当作「今天还没测」。返回的是带 `day` 的完整对象。
fn read_daily_check() -> Value {
    let empty = json!({ "ok": false, "day": local_day_key(), "items": [], "passed": 0, "total": 0 });
    let text = match std::fs::read_to_string(daily_check_path()) {
        Ok(text) => text,
        Err(_) => return empty,
    };
    let cached: Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(_) => return empty,
    };
    if cached.get("day").and_then(Value::as_str) != Some(local_day_key().as_str()) {
        return empty;
    }
    cached
}

/**
 * Any 里所有已配置渠道的每日可用性自检。
 *
 * - 同一天重复调用直接返回缓存，不重复打上游（免费额度很贵，尤其按次计费的）。
 * - `force = true` 才真发请求（用户点「重新自检」时用）。
 * - 逐平台并发探测，每个平台只发一次最小对话；没配 key / 已停用的记 skipped。
 */
pub async fn daily_check(force: bool) -> Value {
    let today = local_day_key();
    if !force {
        let cached = read_daily_check();
        if cached.get("ok").and_then(Value::as_bool) == Some(true)
            && cached.get("day").and_then(Value::as_str) == Some(today.as_str())
        {
            return cached;
        }
    }

    let state = state_raw().await;
    if state.get("offline").and_then(Value::as_bool).unwrap_or(false) {
        return json!({ "ok": false, "offline": true, "day": today,
            "message": "网关没有在运行", "items": [], "at": stamp_ms() });
    }
    let providers = state
        .get("providers")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    // 为每个已配置渠道起一个探测任务：用它的第一个模型打一次最小对话。
    // 没 key 又不允许匿名、或已停用的，直接记 skipped，不发请求。
    let tasks: Vec<_> = providers
        .iter()
        .filter_map(|p| {
            let name = p.get("name")?.as_str()?.to_string();
            let title = p
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or(&name)
                .to_string();
            let model = p
                .get("models")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let disabled = p.get("disabled").and_then(Value::as_bool).unwrap_or(false);
            let has_key = p.get("keyPresent").and_then(Value::as_bool).unwrap_or(false);
            let no_key = p.get("allowNoKey").and_then(Value::as_bool).unwrap_or(false);
            let skip = if disabled {
                Some("已停用".to_string())
            } else if !has_key && !no_key {
                Some("缺 key：在 Any 里给这家填 API Key".to_string())
            } else {
                None
            };
            let name2 = name.clone();
            let title2 = title.clone();
            let model2 = model.clone();
            Some(async move {
                if let Some(reason) = skip {
                    return json!({ "key": name2, "title": title2, "model": model2,
                        "status": "skipped", "message": reason, "ms": 0 });
                }
                if model2.is_empty() {
                    return json!({ "key": name2, "title": title2, "model": model2,
                        "status": "skipped", "message": "这家没有配模型 ID", "ms": 0 });
                }
                match crate::freehub::test(&name2, Some(model2.clone())).await {
                    Ok(result) => {
                        let ok = result.get("ok").and_then(Value::as_bool).unwrap_or(false);
                        let ms = result.get("ms").and_then(Value::as_u64).unwrap_or(0);
                        if ok {
                            json!({ "key": name2, "title": title2, "model": model2,
                                "status": "ok", "ms": ms,
                                "answer": result.get("content").and_then(Value::as_str).unwrap_or("") })
                        } else {
                            let message = result
                                .get("error")
                                .and_then(Value::as_str)
                                .unwrap_or("试连失败");
                            json!({ "key": name2, "title": title2, "model": model2,
                                "status": "failed", "ms": ms, "message": message })
                        }
                    }
                    Err(error) => json!({ "key": name2, "title": title2, "model": model2,
                        "status": "failed", "ms": 0, "message": error }),
                }
            })
        })
        .collect();

    let items: Vec<Value> = futures_util::future::join_all(tasks).await;
    let passed = items
        .iter()
        .filter(|item| item.get("status").and_then(Value::as_str) == Some("ok"))
        .count();
    let result = json!({ "ok": true, "day": today, "items": items,
        "passed": passed, "total": items.len(), "at": stamp_ms() });

    // 写缓存失败不该让整次自检失败：最坏情况是明天再测一次。
    if let Ok(text) = serde_json::to_string_pretty(&result) {
        let path = daily_check_path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(path, text);
    }
    result
}

/// 不带 dailyCheck 的原始 state：daily_check 内部用它拿渠道清单，避免递归。
async fn state_raw() -> Value {
    match fetch_state(state_budget_ms()).await {
        Ok(value) => value,
        Err(message) => json!({ "ok": false, "offline": true, "message": message }),
    }
}

/// 面板状态。网关不可达不是异常，是「没装/没起」这个正常状态。
pub async fn state() -> Value {
    let mut value = state_raw().await;
    // 每日可用性结果随 state 一起带出：侧栏状态点与 Any 列表共用同一份数据，
    // 不必等用户点「自检」才知道哪家今天通、哪家挂了。
    if let Some(obj) = value.as_object_mut() {
        obj.insert("dailyCheck".into(), read_daily_check());
    }
    value
}

/// 三个平台的注入开关（enabled / rotate / inject），面板用来初始化勾选状态。
/// 关掉网关时返回空对象，面板按默认值渲染。
pub async fn inject_state() -> Value {
    match fetch_state(state_budget_ms()).await {
        Ok(value) => value.get("inject").cloned().unwrap_or_else(|| json!({})),
        Err(_) => json!({}),
    }
}

/// 改某个平台的注入开关。只写网关 config.json，写 models.json 由
/// `inject_workbuddy_models()` 接着做（前端拿到结果后会再调一次刷新）。
pub async fn set_inject(
    provider: &str,
    enabled: Option<bool>,
    rotate: Option<Value>,
    inject: Option<Value>,
) -> Result<Value, String> {
    let mut body = json!({ "provider": provider });
    if let Some(value) = enabled {
        body["enabled"] = json!(value);
    }
    if let Some(value) = rotate {
        body["rotate"] = value;
    }
    if let Some(value) = inject {
        body["inject"] = value;
    }
    call(reqwest::Method::POST, "/inject", Some(body), 20).await
}

pub async fn save(name: &str, patch: Value, create: bool) -> Result<Value, String> {    if name.trim().is_empty() {
        return Err("渠道标识不能为空".to_string());
    }
    call(
        reqwest::Method::POST,
        "/provider",
        Some(json!({ "name": name, "patch": patch, "create": create })),
        15,
    )
    .await
}

pub async fn remove(name: &str) -> Result<Value, String> {
    call(reqwest::Method::POST, "/delete", Some(json!({ "name": name })), 15).await
}

pub async fn tier(tier: &str) -> Result<Value, String> {
    call(reqwest::Method::POST, "/tier", Some(json!({ "tier": tier })), 15).await
}

/// 真发一次请求量延迟。上游慢模型可能 60 秒以上，预算给到 150 秒。
pub async fn test(name: &str, model: Option<String>) -> Result<Value, String> {
    call(
        reqwest::Method::POST,
        "/test",
        Some(json!({ "name": name, "model": model })),
        150,
    )
    .await
}

/// 拉起网关：先确保内置资源已解包、服务已注册，再 kickstart。
/// 新电脑上即使从未手动装过网关，这一步也能自愈。
pub async fn start(resource_dir: &Path) -> Result<Value, String> {
    #[cfg(target_os = "macos")]
    {
        let _ = ensure_installed(resource_dir)?;
        launchctl_bootstrap()?;
        launchctl_kickstart()?;
        // KeepAlive 拉起有节流，轮询到 /state 能通为止，最多 12 秒
        for _ in 0..24 {
            tokio::time::sleep(Duration::from_millis(500)).await;
            if call(reqwest::Method::GET, "/state", None, 3).await.is_ok() {
                return Ok(json!({ "ok": true }));
            }
        }
        Err("已发起启动，但网关 12 秒内没有响应，看 ~/.wb-checkin-gateway/gateway.log".to_string())
    }
    #[cfg(target_os = "windows")]
    {
        let changed = ensure_installed_windows(resource_dir)?;
        if gateway_alive() && changed {
            kill_gateway();
        }
        if !gateway_alive() {
            spawn_gateway()?;
        }
        // 进程拉起有启动开销（要读 config、扫模型），轮询到 /state 通为止，最多 12 秒
        let mut ready = false;
        for _ in 0..24 {
            tokio::time::sleep(Duration::from_millis(500)).await;
            if call(reqwest::Method::GET, "/state", None, 3).await.is_ok() {
                ready = true;
                break;
            }
        }
        if ready {
            Ok(json!({ "ok": true }))
        } else {
            Err(format!(
                "已发起启动，但网关 12 秒内没有响应，看 {}\\gateway.log",
                gateway_dir().display()
            ))
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = resource_dir;
        Err("本平台暂不支持自动启动网关".to_string())
    }
}

/// 打开「申请 key」这类外部页面（各家平台的注册 / 控制台地址）。
///
/// 不能复用 `open_link`：那条命令只放行 `workbuddy://` 与 `workbuddy.cn` 站内地址
/// （签到跳转用），拿它开 `https://dash.cloudflare.com/...` 会被拒，而且拒绝是异步的，
/// 界面上就是「点了没反应」。这里只放行 http/https —— 不给 `file://` 或自定义 scheme
/// 开口子，链接本身来自网关的 config.json，不是用户随手粘的任意命令。
pub fn open(url: &str) -> Result<(), String> {
    let target = url.trim();
    if target.is_empty() {
        return Err("没有可打开的地址".to_string());
    }
    if !(target.starts_with("https://") || target.starts_with("http://")) {
        return Err(format!("只允许打开 http/https 链接：{target}"));
    }
    crate::open_external(target)
}

// ---------------------------------------------------------------------------
// 渠道自检
//
// 「面板显示已登录」和「实际能用」是两件事：cookie 过期、地区限制、端口没起，
// 界面都看不出来，用户只有到 WorkBuddy 里选中模型、等半天报错才知道。
// 这里对每个渠道真发一次最小对话（16 token），把结果连上游原话一起摆出来。
// ---------------------------------------------------------------------------

/// 时间戳（毫秒），前端用来显示「刚才测的」。
fn stamp_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 单个渠道的探测。`skip` 有值时直接返回跳过原因，不发请求。
async fn probe_channel(
    key: &str,
    title: &str,
    model: &str,
    timeout_secs: u64,
    skip: Option<String>,
) -> Value {
    if let Some(reason) = skip {
        return json!({ "key": key, "title": title, "model": model,
            "status": "skipped", "message": reason, "ms": 0 });
    }
    let started = std::time::Instant::now();
    let payload = json!({
        "model": model,
        "messages": [{ "role": "user", "content": "只回复两个字：正常" }],
        "max_tokens": 16,
        "stream": false,
    });
    let request = match client(timeout_secs) {
        Ok(http) => http
            .post(format!("http://127.0.0.1:{PORT}/v1/chat/completions"))
            .header("Content-Type", "application/json")
            .json(&payload),
        Err(error) => {
            return json!({ "key": key, "title": title, "model": model, "status": "failed",
                "message": error, "ms": started.elapsed().as_millis() as u64 })
        }
    };
    match request.send().await {
        Ok(response) => {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            let elapsed = started.elapsed().as_millis() as u64;
            if status.is_success() {
                let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                let answer = parsed
                    .pointer("/choices/0/message/content")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let upstream = parsed
                    .get("model")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                return json!({ "key": key, "title": title, "model": model,
                    "status": "ok", "ms": elapsed, "answer": answer, "upstream": upstream });
            }
            let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            let message = parsed
                .pointer("/error/message")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| text.chars().take(300).collect());
            json!({ "key": key, "title": title, "model": model, "status": "failed",
                "code": status.as_u16(), "message": message, "ms": elapsed })
        }
        Err(error) => {
            let elapsed = started.elapsed().as_millis() as u64;
            let message = if error.is_timeout() {
                format!("{timeout_secs} 秒内没有回应（上游卡住或网络不通）")
            } else {
                format!("请求失败：{error}")
            };
            json!({ "key": key, "title": title, "model": model, "status": "failed",
                "message": message, "ms": elapsed })
        }
    }
}

/// 一键自检：四个渠道并行各打一次，逐条给出 通过 / 失败 / 跳过。
pub async fn selfcheck() -> Value {
    let state = state().await;
    if state
        .get("offline")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return json!({ "ok": false, "offline": true,
            "message": "网关没有在运行，先在「自定义模型」里点「启动网关」", "items": [], "at": stamp_ms() });
    }
    let inject = state.get("inject").cloned().unwrap_or_else(|| json!({}));
    let enabled = |kind: &str| {
        inject
            .get(kind)
            .and_then(|v| v.get("enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    };
    let flag = |kind: &str, name: &str| {
        state
            .get(kind)
            .and_then(|v| v.get(name))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    };
    let error_of = |kind: &str| {
        state
            .get(kind)
            .and_then(|v| v.get("error"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };

    // 网页额度渠道：没启用、凭据已失效、根本没登录，三种情况都不必再发请求 ——
    // 发出去也是白等一个超时，直接把确定的原因写在结果里。
    let web_skip = |kind: &str, login_hint: &str| -> Option<String> {
        if !enabled(kind) {
            return Some(format!(
                "没有启用：在「{}」标签里打开「启用这个平台」，它的模型才会进 WorkBuddy",
                kind
            ));
        }
        if let Some(message) = error_of(kind) {
            return Some(message);
        }
        if !flag(kind, "credential") {
            return Some(login_hint.to_string());
        }
        None
    };

    let (custom, orca, doubao, ag, lm) = tokio::join!(
        probe_channel(
            "custom",
            "自定义模型（13 家上游轮换）",
            "wb-free-auto",
            45,
            None
        ),
        probe_channel(
            "orcaterm",
            "OrcaTerm",
            "orcaterm/auto",
            60,
            web_skip("orcaterm", "未登录：在「OrcaTerm」标签点「扫码登录」")
        ),
        probe_channel(
            "doubao",
            "豆包",
            "doubao/auto",
            120,
            web_skip("doubao", "未登录：在「豆包」标签点「登录」")
        ),
        probe_channel(
            "antigravity",
            "Antigravity",
            "antigravity/auto",
            75,
            web_skip("antigravity", "未登录：在「Antigravity」标签点「Google 登录」")
        ),
        probe_channel(
            "loomy",
            "Loomy",
            "loomy/auto",
            120,
            web_skip("loomy", "未登录：在「Loomy」标签点「网页登录」")
        ),
    );

    let items = vec![custom, orca, doubao, ag, lm];
    let passed = items
        .iter()
        .filter(|item| item.get("status").and_then(Value::as_str) == Some("ok"))
        .count();
    json!({ "ok": true, "items": items, "passed": passed, "total": items.len(), "at": stamp_ms() })
}

#[cfg(test)]
mod merge_io_tests {
    use super::*;

    /// 造一个隔离的 bundle + 家目录，避免测试碰真实 ~/.wb-checkin-gateway。
    fn sandbox(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("wb-merge-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let bundle = root.join("bundle");
        let home = root.join("home");
        std::fs::create_dir_all(&bundle).expect("建 bundle 目录");
        std::fs::create_dir_all(&home).expect("建 home 目录");
        (root, bundle, home)
    }

    const TEMPLATE: &str = r#"{
        "providers": {
            "newprov": {
                "endpoint": "https://example.test/v1",
                "apiKey": "",
                "allowNoKey": true,
                "limits": { "m1": { "maxIn": 1, "maxOut": 1 } }
            }
        },
        "tiers": { "all": ["newprov::m1"] }
    }"#;

    const USER_CFG: &str = r#"{
        "providers": { "old": { "apiKey": "secret-key", "limits": { "m0": {} } } },
        "tiers": { "all": ["old::m0"] }
    }"#;

    #[test]
    fn merge_adds_missing_keeps_credentials_and_backs_up() {
        let (root, bundle, home) = sandbox("add");
        let cfg = home.join("config.json");
        std::fs::write(bundle.join("config.json"), TEMPLATE).expect("写模板");
        std::fs::write(&cfg, USER_CFG).expect("写用户配置");

        merge_builtin_config(&bundle, &home, &cfg).expect("首次合并应成功");

        let merged: Value =
            serde_json::from_str(&std::fs::read_to_string(&cfg).expect("读合并结果")).expect("解析");
        assert!(merged["providers"].get("newprov").is_some(), "模板渠道应被补入");
        assert_eq!(
            merged["providers"]["old"]["apiKey"], "secret-key",
            "用户凭据不得被改动"
        );
        assert_eq!(
            merged["tiers"]["all"],
            json!(["old::m0", "newprov::m1"]),
            "已有队列项保持原序，新项追加末尾"
        );
        assert!(
            home.join("config.json.bak-merge").exists(),
            "合并前必须留备份"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn second_merge_does_not_rewrite_file() {
        let (root, bundle, home) = sandbox("idem");
        let cfg = home.join("config.json");
        std::fs::write(bundle.join("config.json"), TEMPLATE).expect("写模板");
        std::fs::write(&cfg, USER_CFG).expect("写用户配置");

        merge_builtin_config(&bundle, &home, &cfg).expect("首次合并");
        let first = std::fs::read_to_string(&cfg).expect("读第一次结果");

        merge_builtin_config(&bundle, &home, &cfg).expect("第二次合并");
        let second = std::fs::read_to_string(&cfg).expect("读第二次结果");

        // 不重写 = 不重排键序、不刷新 mtime，网关不会被无谓触发热重载
        assert_eq!(first, second, "已是最新时不得改写配置文件");
        assert!(
            !home.join("config.json.tmp").exists(),
            "不得残留临时文件"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_template_is_an_error_not_a_crash() {
        let (root, bundle, home) = sandbox("notpl");
        let cfg = home.join("config.json");
        std::fs::write(&cfg, USER_CFG).expect("写用户配置");

        assert!(
            merge_builtin_config(&bundle, &home, &cfg).is_err(),
            "模板缺失应报错，交给调用方不写 marker 以便重试"
        );
        let untouched = std::fs::read_to_string(&cfg).expect("读用户配置");
        assert_eq!(untouched, USER_CFG, "失败时不得改动用户配置");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn unparsable_user_config_is_skipped_silently() {
        let (root, bundle, home) = sandbox("badcfg");
        let cfg = home.join("config.json");
        std::fs::write(bundle.join("config.json"), TEMPLATE).expect("写模板");
        std::fs::write(&cfg, "{ this is not json").expect("写坏配置");

        // 解析不了就跳过，不要让 app 启动失败
        merge_builtin_config(&bundle, &home, &cfg).expect("损坏配置应被跳过");
        assert_eq!(
            std::fs::read_to_string(&cfg).expect("读回"),
            "{ this is not json",
            "损坏的用户配置必须原样保留"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn platforms_are_off_until_explicitly_enabled() {
        // 空配置 = 谁都没打开过：三个平台一律不写，免得升级后模型自己冒出来。
        let empty = json!({});
        for (provider, _) in PROVIDERS {
            let (enabled, list) = inject_plan(&empty, provider);
            assert!(!enabled, "没有显式打开时 {} 不得写入", provider);
            assert_eq!(list, vec!["auto".to_string()]);
        }
    }

    #[test]
    fn every_platform_is_a_candidate() {
        // 写入范围永远是全部平台；写不写由各自 inject_plan 的 enabled 决定，
        // 没有跨平台的前置开关 —— 那层隐藏闸会让「已启用」的平台其实不生效。
        assert_eq!(inject_targets().len(), PROVIDERS.len());
        for provider in ["orcaterm", "doubao", "antigravity", "loomy"] {
            assert!(
                inject_targets().iter().any(|(key, _)| *key == provider),
                "{provider} 必须在候选里"
            );
        }
    }
}
