//! 菜单栏与面板用的系统指标：硬盘、网速、CPU、内存。
//!
//! 四条读数全部走系统调用，不解析子进程输出 —— 采样线程每秒跑一次，起一次
//! `netstat` 大约 5~10 ms，叠起来比读几个内核计数器贵一个数量级。
//! 唯一例外是内存：`localai` 里已经有一套 `host_statistics64` 的实现，直接复用。

use std::process::Command;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tauri::AppHandle;

use crate::TRAY_ID;
/// 网速那个独立状态栏项只存在于 macOS；Windows 把网速塞进气泡提示与右键菜单。
#[cfg(target_os = "macos")]
use crate::NET_TRAY_ID;

// ---------------------------------------------------------------------------
// 指标标识
// ---------------------------------------------------------------------------

pub const ITEM_NET: &str = "net";
pub const ITEM_DISK: &str = "disk";
pub const ITEM_CPU: &str = "cpu";
pub const ITEM_MEM: &str = "mem";

/// 可勾选的全部标识。数组顺序即菜单栏里的显示顺序，与前端勾选框一致。
pub const ITEMS: [&str; 4] = [ITEM_NET, ITEM_DISK, ITEM_CPU, ITEM_MEM];

fn bit_of(item: &str) -> u8 {
    match item {
        ITEM_NET => 1,
        ITEM_DISK => 2,
        ITEM_CPU => 4,
        ITEM_MEM => 8,
        _ => 0,
    }
}

/// 菜单栏勾选状态的位图。采样线程每秒读一次、改配置时写一次，用原子量就够，
/// 不值得为一行配置上锁。
static MENUBAR_MASK: AtomicU8 = AtomicU8::new(1 | 2);

/// 把勾选项收敛成位图。非法标识直接丢弃，不报错。
pub fn set_items(items: &[String]) {
    let mut mask = 0u8;
    for item in items {
        mask |= bit_of(item);
    }
    MENUBAR_MASK.store(mask, Ordering::Relaxed);
}

/// 当前勾选的标识（保持 `ITEMS` 的固定顺序）。
pub fn selected() -> Vec<&'static str> {
    let mask = MENUBAR_MASK.load(Ordering::Relaxed);
    ITEMS
        .iter()
        .copied()
        .filter(|item| mask & bit_of(item) != 0)
        .collect()
}

/// 归一化一份配置里的勾选项：去重、排序、剔除未知值。
pub fn normalize(items: &[String]) -> Vec<String> {
    selected_from(items).iter().map(|item| item.to_string()).collect()
}

fn selected_from(items: &[String]) -> Vec<&'static str> {
    ITEMS
        .iter()
        .copied()
        .filter(|known| items.iter().any(|item| item == known))
        .collect()
}

// ---------------------------------------------------------------------------
// 硬盘
// ---------------------------------------------------------------------------

/// 根分区的「总量 / 已用」字节数。
///
/// APFS 的多个卷共享容器空间，`statvfs` 给出的可用量是整个容器口径，所以这里
/// 的百分比是「本机磁盘用了多少」，不是单个卷的配额占用。
#[cfg(target_os = "macos")]
pub fn disk() -> Option<(u64, u64)> {
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: 路径是以 NUL 结尾的静态字节串；`stat` 是栈上变量，由内核按
    // `statvfs` 的定义整块写入。
    let rc = unsafe { libc::statvfs(b"/\0".as_ptr() as *const libc::c_char, &mut stat) };
    if rc != 0 {
        return None;
    }
    let block = stat.f_frsize as u64;
    if block == 0 {
        return None;
    }
    let total = (stat.f_blocks as u64).saturating_mul(block);
    let free = (stat.f_bfree as u64).saturating_mul(block);
    (total > 0).then(|| (total, total.saturating_sub(free)))
}

// ---------------------------------------------------------------------------
// 交换空间（swap）
// ---------------------------------------------------------------------------

/// `struct xsw_usage`（`sysctl vm.swapusage`）：macOS 动态 swap 文件的用量。
///
/// 最后一个字段内核里是 `boolean_t`（4 字节 int），这里按 `u32` 对齐；
/// 整个结构 32 字节，与 `sizeof(xsw_usage)` 一致。
#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct XswUsage {
    total: u64,
    avail: u64,
    used: u64,
    pagesize: u32,
    encrypted: u32,
}

/// swap 的「总量 / 已用」字节数。macOS 未触发换页时 total 与 used 都是 0。
#[cfg(target_os = "macos")]
pub fn swap() -> Option<(u64, u64)> {
    let mut usage = XswUsage::default();
    let mut size = std::mem::size_of::<XswUsage>() as libc::size_t;
    // SAFETY: 名字是以 NUL 结尾的静态字节串；缓冲区大小正好是内核期望的
    // `xsw_usage`（32 字节），newp 传空表示只读不写。
    let rc = unsafe {
        libc::sysctlbyname(
            b"vm.swapusage\0".as_ptr() as *const libc::c_char,
            &mut usage as *mut XswUsage as *mut libc::c_void,
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0).then_some((usage.total, usage.used))
}

/// Windows 没有独立的 swap 计数器：`GlobalMemoryStatusEx` 的「提交上限」
/// 包含物理内存 + 分页文件，因此 swap 总量取两者之差、已用再减去分页文件空闲。
#[cfg(target_os = "windows")]
pub fn swap() -> Option<(u64, u64)> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    if unsafe { GlobalMemoryStatusEx(&mut status) } == 0 {
        return None;
    }
    let total = status.ullTotalPageFile.saturating_sub(status.ullTotalPhys);
    let free = status
        .ullAvailPageFile
        .saturating_sub(status.ullAvailPhys)
        .min(total);
    Some((total, total.saturating_sub(free)))
}

// ---------------------------------------------------------------------------
// 内存占用明细（菜单里列 TOP N 进程）
// ---------------------------------------------------------------------------

/// 菜单里最多列几个进程。再多就把菜单撑长，盖住下面的操作项。
pub const TOP_MEM_PROCESSES: usize = 5;

/// 进程名过长时截断，避免一条菜单项宽出屏幕；按字符截，不会切坏中文。
fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push('…');
    out
}

/// 由进程可执行文件路径得到展示名。
///
/// macOS 的 `.app/Contents/...` 里连 helper 一大串：都归到 `.app` 的包名，
/// 这样同一个应用的主进程和渲染/网络 helper 会合并成一行，不会占满前五。
fn display_name(path: &str) -> String {
    let path = path.trim();
    if let Some(index) = path.find(".app/") {
        let before = &path[..index];
        if let Some(name) = before.rsplit('/').next() {
            if !name.is_empty() {
                return name.to_string();
            }
        }
    }
    let base = path.rsplit('/').next().unwrap_or(path).trim();
    base.strip_suffix(".app").unwrap_or(base).to_string()
}

/// 解析 `ps -axo rss=,comm=` 的输出（rss 单位 KiB）。
fn parse_ps_output(text: &str) -> Vec<(String, u64)> {
    let mut rows = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some((rss, rest)) = line.split_once(' ') else {
            continue;
        };
        let Ok(rss) = rss.trim().parse::<u64>() else {
            continue;
        };
        let name = display_name(rest.trim());
        if name.is_empty() {
            continue;
        }
        rows.push((name, rss.saturating_mul(1024)));
    }
    rows
}

/// 解析 Windows `tasklist /FO CSV /NH` 的输出。
///
/// 每行形如 `"chrome.exe","1234","Console","1","123,456 K"`；内存列带千分位
/// 逗号和 K 后缀，需要拆开再换算成字节。
fn parse_tasklist_output(text: &str) -> Vec<(String, u64)> {
    let mut rows = Vec::new();
    for line in text.lines() {
        let line = line.trim().trim_matches('"');
        if line.is_empty() {
            continue;
        }
        let parts: Vec<&str> = line.split("\",\"").collect();
        if parts.len() < 5 {
            continue;
        }
        let name = parts[0].trim();
        if name.is_empty() {
            continue;
        }
        let mem = parts[4].trim().trim_matches('"').trim();
        let digits: String = mem.chars().filter(|ch| ch.is_ascii_digit()).collect();
        let Ok(value) = digits.parse::<u64>() else {
            continue;
        };
        rows.push((name.to_string(), value.saturating_mul(1024)));
    }
    rows
}

/// 同名进程合并后按内存降序排列，取前 `limit` 个。
fn top_processes(rows: Vec<(String, u64)>, limit: usize) -> Vec<(String, u64)> {
    let mut merged: std::collections::BTreeMap<String, u64> = std::collections::BTreeMap::new();
    for (name, bytes) in rows {
        let entry = merged.entry(name).or_insert(0);
        *entry = entry.saturating_add(bytes);
    }
    let mut list: Vec<(String, u64)> = merged.into_iter().collect();
    list.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    list.truncate(limit);
    list
}

#[cfg(target_os = "macos")]
fn platform_processes() -> Vec<(String, u64)> {
    let output = Command::new("/bin/ps")
        .args(["-axo", "rss=,comm="])
        .output();
    match output {
        Ok(result) if result.status.success() => {
            parse_ps_output(&String::from_utf8_lossy(&result.stdout))
        }
        _ => Vec::new(),
    }
}

#[cfg(target_os = "windows")]
fn platform_processes() -> Vec<(String, u64)> {
    let output = Command::new("tasklist")
        .args(["/FO", "CSV", "/NH"])
        .output();
    match output {
        Ok(result) if result.status.success() => {
            parse_tasklist_output(&String::from_utf8_lossy(&result.stdout))
        }
        _ => Vec::new(),
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn platform_processes() -> Vec<(String, u64)> {
    Vec::new()
}

/// 当前内存占用最高的几个进程（已合并同名进程）。
pub fn memory_processes(limit: usize) -> Vec<(String, u64)> {
    top_processes(platform_processes(), limit)
}

/// 把字节数写成菜单栏短文案：≥1G 用 `21.4G`，否则用 `512M`。
fn human_size(bytes: u64) -> String {
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    let value = bytes as f64;
    if value >= GB {
        format!("{:.1}G", value / GB)
    } else if value >= MB {
        format!("{:.0}M", value / MB)
    } else {
        format!("{:.0}K", value / 1024.0)
    }
}

/// 菜单里「内存占用」那一组的文案：标题行 + 进程行。
pub fn memory_menu_lines() -> (String, Vec<String>) {
    let memory = crate::localai::read_memory();
    let total = memory.get("total").and_then(Value::as_u64);
    let used = memory.get("used").and_then(Value::as_u64);
    let header = match (used, total) {
        (Some(used), Some(total)) if total > 0 => {
            format!("内存占用 {} / {}", human_size(used), human_size(total))
        }
        _ => "内存占用".to_string(),
    };
    let rows = memory_processes(TOP_MEM_PROCESSES)
        .into_iter()
        .map(|(name, bytes)| format!("{}  {}", truncate_chars(&name, 22), human_size(bytes)))
        .collect();
    (header, rows)
}

// ---------------------------------------------------------------------------
// 网速
// ---------------------------------------------------------------------------

/// `struct if_data` 里 `ifi_ibytes` / `ifi_obytes` 的字节偏移。
///
/// 前 8 个字段是 `u_char`（type / typelen / physical / addrlen / hdrlen /
/// recvquota / xmitquota / unused1），占 8 字节；随后 8 个 `u_int32_t`
/// （mtu / metric / baudrate / ipackets / ierrors / opackets / oerrors /
/// collisions），ibytes 落在 8 + 8*4 = 40，obytes 紧随其后。
/// 两个偏移在本机用 ctypes 直接读 `getifaddrs` 的 `ifa_data` 与 `netstat -ibn`
/// 对照过，数值一致。
const IF_DATA_IBYTES: usize = 40;
const IF_DATA_OBYTES: usize = 44;

/// `sa_family` 在 `sockaddr` 里的偏移。macOS 的 `sockaddr` 以 `sa_len` 开头，
/// 不像 Linux 那样 `sa_family` 打头 —— 按 Linux 习惯读第 0 字节会永远读不到
/// `AF_LINK`，结果是网速恒为 0。
const SOCKADDR_FAMILY_OFFSET: usize = 1;
const AF_LINK: u8 = 18;

/// 全部物理接口的累计收发字节数。
///
/// 计数器是 32 位的，超过 4 GB 会回绕；调用方用差值时必须用 `wrapping_sub`。
/// `lo0` 排除在外，否则本机回环流量会让网速看起来虚高。
#[cfg(target_os = "macos")]
pub fn net_totals() -> Option<(u64, u64)> {
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: 按 libc 约定传入链表头指针，成功后由 `freeifaddrs` 释放。
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return None;
    }

    let mut rx = 0u64;
    let mut tx = 0u64;
    let mut seen: Vec<String> = Vec::new();
    let mut cursor = list;

    while !cursor.is_null() {
        // SAFETY: 链表节点在 freeifaddrs 之前一直有效，指针逐个前移不越界。
        let entry = unsafe { &*cursor };
        cursor = entry.ifa_next;

        if entry.ifa_data.is_null() || entry.ifa_addr.is_null() {
            continue;
        }
        // SAFETY: ifa_addr 指向内核填好的 sockaddr，前两字节固定是长度与协议族。
        let family = unsafe { *(entry.ifa_addr as *const u8).add(SOCKADDR_FAMILY_OFFSET) };
        if family != AF_LINK {
            continue;
        }

        // SAFETY: ifa_name 由 getifaddrs 保证是以 NUL 结尾的字符串。
        let name = unsafe { std::ffi::CStr::from_ptr(entry.ifa_name) }
            .to_string_lossy()
            .to_string();
        // 同一接口在链表里可能出现多次（不同地址族），只算 AF_LINK 那条，
        // 但仍按名字去重，避免重复累加。
        if name.starts_with("lo") || seen.iter().any(|item| item == &name) {
            continue;
        }

        let base = entry.ifa_data as *const u8;
        // SAFETY: 偏移来自内核头文件的 if_data 布局；read_unaligned 允许非对齐访问。
        let read = |offset: usize| unsafe { (base.add(offset) as *const u32).read_unaligned() } as u64;
        rx = rx.saturating_add(read(IF_DATA_IBYTES));
        tx = tx.saturating_add(read(IF_DATA_OBYTES));
        seen.push(name);
    }

    // SAFETY: list 由 getifaddrs 分配，这里成对释放且不再使用。
    unsafe { libc::freeifaddrs(list) };
    Some((rx, tx))
}

// ---------------------------------------------------------------------------
// CPU
// ---------------------------------------------------------------------------

/// `host_cpu_load_info`（`mach/host_info.h`）：四个 tick 计数。
///
/// 顺序是 user / system / idle / nice，内核按 `[u32; 4]` 整块写回。
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct HostCpuLoadInfo {
    ticks: [u32; 4],
}

const HOST_CPU_LOAD_INFO: i32 = 3;
const HOST_CPU_LOAD_INFO_COUNT: u32 = 4;

#[cfg(target_os = "macos")]
extern "C" {
    fn mach_host_self() -> u32;
    fn host_statistics(host: u32, flavor: i32, info: *mut i32, count: *mut u32) -> i32;
}

#[cfg(target_os = "macos")]
fn cpu_ticks() -> Option<[u32; 4]> {
    let mut info = HostCpuLoadInfo::default();
    let mut count = HOST_CPU_LOAD_INFO_COUNT;
    // SAFETY: `info` 的大小正好等于 count 个整数，内核不会写出边界。
    let rc = unsafe {
        host_statistics(
            mach_host_self(),
            HOST_CPU_LOAD_INFO,
            &mut info as *mut HostCpuLoadInfo as *mut i32,
            &mut count,
        )
    };
    (rc == 0).then_some(info.ticks)
}

/// 由两次 tick 快照算占用率。计数器是 32 位，长时间不采样也会回绕，
/// 因此按 `wrapping_sub` 求增量。
fn cpu_percent(prev: [u32; 4], now: [u32; 4]) -> Option<f64> {
    let mut delta = [0u32; 4];
    for index in 0..4 {
        delta[index] = now[index].wrapping_sub(prev[index]);
    }
    let total: u64 = delta.iter().map(|value| u64::from(*value)).sum();
    if total == 0 {
        return None;
    }
    let idle = u64::from(delta[2]);
    Some(((total - idle) as f64 / total as f64) * 100.0)
}

// ---------------------------------------------------------------------------
// 采样
// ---------------------------------------------------------------------------

/// 一次采样的结果。`None` 表示这次没读到，界面按「—」显示，而不是显示 0。
#[derive(Clone, Copy, Default)]
pub struct Sample {
    pub disk_total: Option<u64>,
    pub disk_used: Option<u64>,
    pub disk_percent: Option<f64>,
    pub swap_total: Option<u64>,
    pub swap_used: Option<u64>,
    pub swap_percent: Option<f64>,
    pub net_down: Option<f64>,
    pub net_up: Option<f64>,
    pub cpu_percent: Option<f64>,
    pub mem_percent: Option<f64>,
}

/// 最近一次采样。前端面板每秒取一次，与菜单栏共用同一份读数 —— 两处显示
/// 同一个数字，比各自采一遍更不容易出现「菜单栏和面板对不上」的困惑。
static LAST: Mutex<Sample> = Mutex::new(Sample {
    disk_total: None,
    disk_used: None,
    disk_percent: None,
    swap_total: None,
    swap_used: None,
    swap_percent: None,
    net_down: None,
    net_up: None,
    cpu_percent: None,
    mem_percent: None,
});

impl Sample {
    fn to_json(self) -> Value {
        json!({
            "diskPercent": self.disk_percent,
            "diskTotal": self.disk_total,
            "diskUsed": self.disk_used,
            "swapPercent": self.swap_percent,
            "swapTotal": self.swap_total,
            "swapUsed": self.swap_used,
            "netDown": self.net_down,
            "netUp": self.net_up,
            "cpuPercent": self.cpu_percent,
            "memPercent": self.mem_percent,
            "items": selected(),
        })
    }
}

fn percent(used: u64, total: u64) -> f64 {
    if total == 0 {
        return 0.0;
    }
    ((used as f64 / total as f64) * 1000.0).round() / 10.0
}

fn read_memory_percent() -> Option<f64> {
    crate::localai::read_memory()
        .get("usedPercent")
        .and_then(Value::as_f64)
}

/// 取最近一次采样。
///
/// 采样线程在启动时先采一次，正常情况下这里不会是空值；线程还没跑到时才退回
/// 即时读硬盘与内存，保证面板首帧不空。
pub fn snapshot() -> Value {
    let cached = LAST.lock().map(|guard| *guard).unwrap_or_default();
    if cached.disk_percent.is_some() {
        return cached.to_json();
    }

    let disk = self::disk();
    let swap = self::swap();
    Sample {
        disk_total: disk.map(|(total, _)| total),
        disk_used: disk.map(|(_, used)| used),
        disk_percent: disk.map(|(total, used)| percent(used, total)),
        swap_total: swap.map(|(total, _)| total),
        swap_used: swap.map(|(_, used)| used),
        swap_percent: swap.map(|(total, used)| percent(used, total)),
        mem_percent: read_memory_percent(),
        ..Sample::default()
    }
    .to_json()
}

/// 字节速率格式化：`1.2M` / `300K` / `850B`。
///
/// 菜单栏空间紧张，省掉 `/s` 后缀；面板上会自行补上单位说明。
fn human_rate(rate: f64) -> String {
    const UNITS: [&str; 4] = ["B", "K", "M", "G"];
    let mut value = rate.max(0.0);
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{value:.0}{}", UNITS[unit])
    } else {
        format!("{value:.1}{}", UNITS[unit])
    }
}

/// 网速那个图标的两行文字：下行在上、上行在下。
///
/// 没勾网速、或还没算出速率时返回空串，调用方会把这个图标藏起来。
/// 两行靠 `crate::menubar` 把 9pt 的富文本标题扣到状态栏按钮上实现 ——
/// Tauri 的 `set_title` 用系统默认字号，两行会被裁掉（实测第一行溢出到屏幕上方）。
pub fn net_title(sample: &Sample) -> String {
    if !selected().contains(&ITEM_NET) {
        return String::new();
    }
    match (sample.net_down, sample.net_up) {
        (Some(down), Some(up)) => format!("↓{}\n↑{}", human_rate(down), human_rate(up)),
        _ => String::new(),
    }
}

/// 主图标上的文字：硬盘、CPU、内存排成一行。
///
/// 网速不在这里 —— 它占两行，混进来会把硬盘百分比挤到第二行去。
pub fn info_title(sample: &Sample) -> String {
    let mut parts: Vec<String> = Vec::new();

    for item in selected() {
        match item {
            ITEM_DISK => {
                if let Some(value) = sample.disk_percent {
                    parts.push(format!("HD {value:.0}%"));
                }
            }
            ITEM_CPU => {
                if let Some(value) = sample.cpu_percent {
                    parts.push(format!("CPU {value:.0}%"));
                }
            }
            ITEM_MEM => {
                if let Some(value) = sample.mem_percent {
                    parts.push(format!("MEM {value:.0}%"));
                }
            }
            _ => {}
        }
    }

    parts.join(" · ")
}

/// 认领状态栏按钮用的一次性标记。必须足够独特，且不会出现在真实文字里。
#[cfg(target_os = "macos")]
const MARK_NET: &str = "wb#net";
#[cfg(target_os = "macos")]
const MARK_INFO: &str = "wb#info";

/// 把一行指标文字压成单行（供 Windows 气泡提示使用）。
fn flatten(text: &str) -> String {
    text.replace('\n', "  ")
}

/// 把采样结果刷到托盘上。
///
/// 两个平台呈现方式不同：
/// - macOS：菜单栏能放文字，主图标放硬盘/CPU/内存，网速单独一个状态栏项（两行）；
/// - Windows：系统托盘只有 16×16 图标，没有文字区。按 Windows 惯例改成
///   「悬停气泡 + 右键菜单」：气泡里两行并排，菜单里两行只读项，每秒跟着变。
fn paint_all(app: &AppHandle, info: &str, net: &str) {
    #[cfg(target_os = "macos")]
    {
        // 网速图标只是显示用，没内容就整个藏起来，不占菜单栏位置。
        if let Some(tray) = app.tray_by_id(NET_TRAY_ID) {
            if net.is_empty() {
                let _ = tray.set_visible(false);
            } else {
                // 勾回来时状态栏项是新建的，按钮也得重新认领一次。
                let _ = tray.set_visible(true);
                paint(app, NET_TRAY_ID, MARK_NET, net);
            }
        }
        // 主图标始终留着，它是这个后台进程唯一的入口。
        paint(app, TRAY_ID, MARK_INFO, info);
    }

    #[cfg(not(target_os = "macos"))]
    {
        use tauri::Manager;

        let mut tooltip = String::new();
        if !info.is_empty() {
            tooltip.push_str(info);
        }
        if !net.is_empty() {
            if !tooltip.is_empty() {
                tooltip.push('\n');
            }
            tooltip.push_str(&flatten(net));
        }

        if let Some(tray) = app.tray_by_id(TRAY_ID) {
            let text = if tooltip.is_empty() {
                "WB 签到 · 后台运行中".to_string()
            } else {
                format!("WB 签到\n{tooltip}")
            };
            let _ = tray.set_tooltip(Some(text.as_str()));
        }
        crate::tray_metrics_update(info, net);
    }
}

/// macOS：给某个托盘刷文字（富文本两行）。
///
/// 富文本标题没法按 id 直接寻址到按钮，所以先给托盘打一个独特的纯文本标记，
/// `menubar` 按这个标记认领按钮后立刻换成 9pt 富文本 —— 两步在同一轮事件循环里
/// 完成，标记不会被真的画出来。认领失败就退回单行纯文本，至少不会留空白。
#[cfg(target_os = "macos")]
fn paint(app: &AppHandle, tray_id: &str, mark: &str, text: &str) {
    let Some(tray) = app.tray_by_id(tray_id) else {
        return;
    };
    if text.is_empty() {
        let _ = tray.set_title(Some(""));
        return;
    }

    let _ = tray.set_title(Some(mark));
    if crate::menubar::apply_marked(mark, text) {
        return;
    }

    let flat = flatten(text);
    let _ = tray.set_title(Some(flat.as_str()));
}

/// 起常驻采样线程：每秒读一次计数、刷新菜单栏标题。
///
/// 线程不随窗口开关启停 —— 窗口收起后菜单栏仍要显示数据，这正是它存在的意义。
pub fn spawn(app: AppHandle) {
    // 启动时把配置里的勾选项灌进位图，否则会用到默认值。
    let configured = crate::paths::load_config().menubar_items;
    set_items(&configured);

    std::thread::spawn(move || {
        let mut previous_net = net_totals();
        let mut previous_cpu = cpu_ticks();
        let mut previous_at = Instant::now();
        let mut last_net = String::new();
        let mut last_info = String::new();
        let mut last_mem: Option<(String, Vec<String>)> = None;
        let mut mem_sampled_at: Option<Instant> = None;
        let mut first = true;

        loop {
            // 第一轮不睡：面板一打开就该看到硬盘与内存读数，网速差一秒才有值。
            if !first {
                std::thread::sleep(Duration::from_secs(1));
            }
            first = false;

            let tick_at = Instant::now();
            let elapsed = tick_at.duration_since(previous_at).as_secs_f64().max(0.001);
            previous_at = tick_at;

            let disk = disk();
            let swap = swap();
            let mut sample = Sample {
                disk_total: disk.map(|(total, _)| total),
                disk_used: disk.map(|(_, used)| used),
                disk_percent: disk.map(|(total, used)| percent(used, total)),
                swap_total: swap.map(|(total, _)| total),
                swap_used: swap.map(|(_, used)| used),
                swap_percent: swap.map(|(total, used)| percent(used, total)),
                mem_percent: read_memory_percent(),
                ..Sample::default()
            };

            if let Some((rx, tx)) = net_totals() {
                if let Some((prev_rx, prev_tx)) = previous_net {
                    // 32 位计数器回绕时 wrapping_sub 给出的仍是正确增量。
                    let down = rx.wrapping_sub(prev_rx) as f64 / elapsed;
                    let up = tx.wrapping_sub(prev_tx) as f64 / elapsed;
                    sample.net_down = Some(down);
                    sample.net_up = Some(up);
                }
                previous_net = Some((rx, tx));
            }

            if let Some(ticks) = cpu_ticks() {
                if let Some(previous) = previous_cpu {
                    sample.cpu_percent = cpu_percent(previous, ticks);
                }
                previous_cpu = Some(ticks);
            }

            if let Ok(mut guard) = LAST.lock() {
                *guard = sample;
            }

            let net = net_title(&sample);
            let info = info_title(&sample);
            // 文字没变就不碰托盘，省掉一次不必要的界面重绘。
            if net != last_net || info != last_info {
                // 界面对象只能在主线程动，采样线程算完把文字丢过去。
                let handle = app.clone();
                let (net_next, info_next) = (net.clone(), info.clone());
                let _ = app.run_on_main_thread(move || {
                    paint_all(&handle, &info_next, &net_next);
                });
                last_net = net;
                last_info = info;
            }

            // 内存占用明细：起 `ps` 比读内核计数贵，没勾内存监控就不采；
            // 勾着也最多 2 秒一次，菜单里的数字不需要逐秒跳。
            if !selected().contains(&ITEM_MEM) {
                last_mem = None;
                mem_sampled_at = None;
            } else if mem_sampled_at
                .map(|at| tick_at.duration_since(at).as_secs_f64() >= 2.0)
                .unwrap_or(true)
            {
                mem_sampled_at = Some(tick_at);
                let lines = memory_menu_lines();
                if last_mem.as_ref() != Some(&lines) {
                    let handle = app.clone();
                    let (header, rows) = lines.clone();
                    let _ = app.run_on_main_thread(move || {
                        crate::tray_mem_refresh(&handle, &header, &rows);
                    });
                    last_mem = Some(lines);
                }
            }
        }
    });
}

/// 勾选变化后立刻刷一次内存明细，不用等下一个 2 秒周期。
pub fn refresh_tray_memory(app: &AppHandle) {
    if !selected().contains(&ITEM_MEM) {
        return;
    }
    let handle = app.clone();
    let (header, rows) = memory_menu_lines();
    // `tray_mem_refresh` 内部走菜单项 set_text，本身会切回主线程；
    // 这里直接调即可，不必再包一层 run_on_main_thread。
    crate::tray_mem_refresh(&handle, &header, &rows);
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Windows 实现
//
// 与 macOS 逐项对应：GetDiskFreeSpaceExW / GetIfTable2 / GetSystemTimes。
// 计数器口径保持一致（net 返回累计字节、cpu_ticks 第 3 位是 idle），
// 上层 `snapshot` 与托盘绘制不用区分平台。
// ---------------------------------------------------------------------------

#[cfg(target_os = "windows")]
pub fn disk() -> Option<(u64, u64)> {
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    // 系统盘用 %SystemDrive%（默认 C:），拼成宽字符路径交给 W 版接口。
    let root = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".to_string());
    let path = format!("{root}\\");
    let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();

    let mut free_to_caller: u64 = 0;
    let mut total: u64 = 0;
    let mut total_free: u64 = 0;
    // SAFETY: wide 以 NUL 结尾；三个出参都是栈上 u64。
    let ok = unsafe {
        GetDiskFreeSpaceExW(wide.as_ptr(), &mut free_to_caller, &mut total, &mut total_free)
    };
    if ok == 0 || total == 0 {
        return None;
    }
    Some((total, total.saturating_sub(total_free)))
}

#[cfg(target_os = "windows")]
pub fn net_totals() -> Option<(u64, u64)> {
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        FreeMibTable, GetIfTable2, MIB_IF_TABLE2,
    };

    let mut table: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
    // SAFETY: 成功后 table 由系统分配，必须用 FreeMibTable 释放。
    if unsafe { GetIfTable2(&mut table) } != 0 || table.is_null() {
        return None;
    }

    let mut rx = 0u64;
    let mut tx = 0u64;
    // SAFETY: NumEntries 与紧随其后的 Table 数组由 API 保证一致。
    unsafe {
        let entries = (*table).NumEntries as usize;
        let rows = std::slice::from_raw_parts((*table).Table.as_ptr(), entries);
        for row in rows {
            // 本机回环不算（对应 mac 侧排除 lo0），否则网速会虚高。
            const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;
            if row.Type == IF_TYPE_SOFTWARE_LOOPBACK {
                continue;
            }
            rx = rx.saturating_add(row.InOctets);
            tx = tx.saturating_add(row.OutOctets);
        }
        FreeMibTable(table as *const _);
    }
    Some((rx, tx))
}

#[cfg(target_os = "windows")]
fn cpu_ticks() -> Option<[u32; 4]> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::GetSystemTimes;

    // SAFETY: FILETIME 是纯 POD，全零是合法初值。
    let (mut idle, mut kernel, mut user): (FILETIME, FILETIME, FILETIME) =
        unsafe { (std::mem::zeroed(), std::mem::zeroed(), std::mem::zeroed()) };
    // SAFETY: 三个出参都是栈上的 FILETIME。
    if unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } == 0 {
        return None;
    }
    // FILETIME 是 64 位 100ns 计数。上层用 wrapping_sub 求差值，取低 32 位即可。
    let idle_ticks = idle.dwLowDateTime;
    let kernel_ticks = kernel.dwLowDateTime;
    let user_ticks = user.dwLowDateTime;
    // Windows 的 kernel 时间已包含 idle，必须减掉，否则 idle 被重复计入。
    let system = kernel_ticks.wrapping_sub(idle_ticks);
    Some([user_ticks, system, idle_ticks, 0])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bit_of_maps_every_known_item() {
        assert_eq!(bit_of(ITEM_NET), 1);
        assert_eq!(bit_of(ITEM_DISK), 2);
        assert_eq!(bit_of(ITEM_CPU), 4);
        assert_eq!(bit_of(ITEM_MEM), 8);
        assert_eq!(bit_of("bogus"), 0);
    }

    #[test]
    fn normalize_drops_unknown_and_restores_order() {
        let input = vec!["mem".to_string(), "bogus".to_string(), "disk".to_string()];
        assert_eq!(normalize(&input), vec!["disk".to_string(), "mem".to_string()]);
    }

    #[test]
    fn human_rate_switches_units_at_1024() {
        assert_eq!(human_rate(0.0), "0B");
        assert_eq!(human_rate(1023.0), "1023B");
        assert_eq!(human_rate(1024.0), "1.0K");
        assert_eq!(human_rate(1536.0), "1.5K");
        assert_eq!(human_rate(1024.0 * 1024.0), "1.0M");
        assert_eq!(human_rate(1024.0 * 1024.0 * 1024.0), "1.0G");
    }

    #[test]
    fn cpu_percent_uses_wrapping_delta() {
        // 总增量 4 个 tick，其中 idle 3 个，占用应为 25%
        let prev = [10, 10, 10, 0];
        let now = [11, 10, 13, 0];
        let value = cpu_percent(prev, now).expect("应有结果");
        assert!((value - 25.0).abs() < 0.01, "实际 {value}");
    }

    #[test]
    fn cpu_percent_handles_counter_wrap() {
        // 计数器从 u32::MAX 附近回绕，增量仍应为 10
        let prev = [u32::MAX - 4, 0, 0, 0];
        let now = [5, 0, 0, 0];
        let value = cpu_percent(prev, now).expect("应有结果");
        assert!((value - 100.0).abs() < 0.01, "全部 tick 都在 user 上，占用应为 100%，实际 {value}");
    }

    #[test]
    fn disk_reads_a_plausible_root_volume() {
        let (total, used) = disk().expect("应能读到根分区");
        assert!(total > 1024 * 1024 * 1024, "总量异常小: {total}");
        assert!(used <= total, "已用 {used} 超过总量 {total}");
    }

    #[test]
    fn net_totals_returns_a_reading() {
        let (rx, tx) = net_totals().expect("应能读到网卡计数");
        assert!(rx > 0 || tx > 0, "收发计数不应同时为 0");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn xsw_usage_layout_matches_kernel_header() {
        // sizeof(struct xsw_usage) = 32：三个 u64 + u32 + 4 字节布尔
        assert_eq!(std::mem::size_of::<XswUsage>(), 32);
    }

    #[test]
    fn swap_returns_a_reading() {
        let (total, used) = swap().expect("应能读到 swap 用量");
        // macOS 未触发换页时两者都为 0，这是合法读数
        assert!(used <= total, "已用 {used} 超过总量 {total}");
    }

    #[test]
    fn titles_split_between_two_trays() {
        set_items(&["disk".to_string()]);
        let sample = Sample {
            disk_percent: Some(72.4),
            net_down: Some(1024.0 * 1024.0),
            net_up: Some(300.0 * 1024.0),
            cpu_percent: Some(35.0),
            mem_percent: Some(61.0),
            ..Sample::default()
        };
        assert_eq!(info_title(&sample), "HD 72%");
        // 网速不再混进主图标：它自己占一个图标，两行分别是下行和上行。
        assert_eq!(net_title(&sample), "");

        set_items(&[ITEM_NET.to_string(), ITEM_MEM.to_string()]);
        assert_eq!(net_title(&sample), "↓1.0M\n↑300.0K");
        assert_eq!(info_title(&sample), "MEM 61%");

        set_items(&[ITEM_NET.to_string()]);
        assert_eq!(net_title(&sample), "↓1.0M\n↑300.0K");
        // 只勾网速时主图标上不留文字，只剩图标本身当入口
        assert_eq!(info_title(&sample), "");
    }

    #[test]
    fn display_name_collapses_app_helpers_to_bundle_name() {
        assert_eq!(
            display_name("/Applications/Google Chrome.app/Contents/Frameworks/Google Chrome Helper.app/Contents/MacOS/Google Chrome Helper (Renderer)"),
            "Google Chrome"
        );
        assert_eq!(display_name("/usr/bin/node"), "node");
        assert_eq!(display_name("kernel_task"), "kernel_task");
        assert_eq!(display_name("/Applications/WeChat.app"), "WeChat");
    }

    #[test]
    fn parse_ps_output_reads_rss_and_skips_junk() {
        let text = " 204800 /Applications/WeChat.app/Contents/MacOS/WeChat\n\
                       102400 /Applications/WeChat.app/Contents/Frameworks/WeChat Helper.app/Contents/MacOS/WeChat Helper\n\
                       51200 /usr/bin/node\n\
                       not a valid line\n";
        let rows = parse_ps_output(text);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0], ("WeChat".to_string(), 204800 * 1024));
        assert_eq!(rows[1], ("WeChat".to_string(), 102400 * 1024));
        assert_eq!(rows[2], ("node".to_string(), 51200 * 1024));
    }

    #[test]
    fn parse_tasklist_output_reads_memory_column() {
        let text = "\"chrome.exe\",\"1234\",\"Console\",\"1\",\"1,234,560 K\"\n\
                    \"node.exe\",\"5678\",\"Console\",\"1\",\"51,200 K\"\n\
                    bad line\n";
        let rows = parse_tasklist_output(text);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0], ("chrome.exe".to_string(), 1_234_560 * 1024));
        assert_eq!(rows[1], ("node.exe".to_string(), 51_200 * 1024));
    }

    #[test]
    fn top_processes_merges_names_and_sorts_desc() {
        let rows = vec![
            ("WeChat".to_string(), 100),
            ("node".to_string(), 900),
            ("WeChat".to_string(), 800),
            ("Chrome".to_string(), 500),
        ];
        let top = top_processes(rows, 2);
        assert_eq!(top.len(), 2);
        assert_eq!(top[0], ("WeChat".to_string(), 900));
        assert_eq!(top[1], ("node".to_string(), 900));
    }

    #[test]
    fn human_size_switches_units() {
        assert_eq!(human_size(0), "0K");
        assert_eq!(human_size(1536 * 1024), "2M");
        assert_eq!(human_size(1536 * 1024 * 1024), "1.5G");
    }

    #[test]
    fn memory_menu_lines_has_header_and_top_rows() {
        let (header, rows) = memory_menu_lines();
        assert!(header.starts_with("内存占用"), "实际 {header}");
        assert!(!rows.is_empty(), "至少应有几个进程");
        assert!(rows.len() <= TOP_MEM_PROCESSES);
    }
}
