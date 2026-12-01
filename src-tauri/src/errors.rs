//! 「哪类模型报的错」的统一记录。
//!
//! 为什么要单独一个模块：聊天流量不都走本进程 ——
//!
//! - **国际版摆渡（8799）**：转发在本进程内，错误当场就知道，直接写这里；
//! - **免费渠道网关（8901）**：WorkBuddy 是直连它的，本进程看不到请求，
//!   只能由网关自己维护一份记录，再由这里通过 `/admin/api/errors` 拉回来合并。
//!
//! 两条来源最后并成一张表，前端按 `channel` 归到对应页面：用的是国际版模型就显示在
//! 国际版摆渡页，用的是豆包就显示在豆包页。
//!
//! 只放内存（最近 [`CAP`] 条，重启即清）：这里记的是「此刻什么在报错」，
//! 需要长期排查的看各自的日志文件（`wbai.log` / 网关 `stderr.log`）。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{json, Value};

/// 保留的条数。再多也没人翻，真正排查看日志文件。
const CAP: usize = 100;

/// 同一条错误在该窗口内重复出现只累加次数，不新增一行。
const DEDUP_MS: u64 = 60_000;

/// 单条消息的截断长度：面板一行放不下，弹框也不该铺满屏幕。
const MAX_MESSAGE: usize = 240;

#[derive(Serialize, Clone, Debug)]
pub struct ErrorRecord {
    /// 单调递增，前端用它判断「有没有新错误」。
    pub id: u64,
    /// 毫秒时间戳。
    pub ts: u64,
    /// 归属页面：`wbai` / `custom` / `doubao` / `orcaterm` / `antigravity`。
    pub channel: String,
    /// 具体渠道，例如 `国际版` / `groq` / `豆包`。
    pub source: String,
    pub model: String,
    /// 上游状态码；没有 HTTP 语义的（流中断）用 0。
    pub status: u16,
    pub message: String,
    /// 同一错误在去重窗口内出现过几次。
    pub count: u32,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn ring() -> &'static Mutex<VecDeque<ErrorRecord>> {
    static RING: OnceLock<Mutex<VecDeque<ErrorRecord>>> = OnceLock::new();
    RING.get_or_init(|| Mutex::new(VecDeque::with_capacity(CAP)))
}

fn seq() -> &'static AtomicU64 {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    &SEQ
}

/// 从上游返回体里抠一句人话。
///
/// 国际版的错误体长这样：`{"code":14003,"msg":"too many requests","displayMsg":{"zh":"模型繁忙…"}}`，
/// 直接扔 JSON 给用户看等于没说。优先 `displayMsg.zh`，其次 `msg` / `error.message` / `message`，
/// 都不是就截断原文。已经是纯文本的原样返回。
pub fn brief(body: &str) -> String {
    let text = body.trim();
    if let Ok(value) = serde_json::from_str::<Value>(text) {
        for pointer in [
            "/displayMsg/zh",
            "/error/message",
            "/msg",
            "/message",
            "/error",
        ] {
            if let Some(found) = value.pointer(pointer).and_then(Value::as_str) {
                let found = found.trim();
                if !found.is_empty() {
                    return truncate(found);
                }
            }
        }
    }
    truncate(text)
}

fn truncate(text: &str) -> String {
    let flat = text.replace(['\n', '\r'], " ");
    let flat = flat.trim();
    if flat.chars().count() <= MAX_MESSAGE {
        return flat.to_string();
    }
    let head: String = flat.chars().take(MAX_MESSAGE).collect();
    format!("{head}…")
}

/// 往环形表里插一条。抽成独立函数是为了能脱离全局状态测去重逻辑
/// （全局那份会被并行测试互相干扰，断言「最后一行」必然不稳）。
fn insert(
    list: &mut VecDeque<ErrorRecord>,
    id: u64,
    now: u64,
    channel: &str,
    source: &str,
    model: &str,
    status: u16,
    message: &str,
) {
    // 重试风暴下同一条错误会连刷几十次：窗口内只保留一行，次数 +1，
    // 但 id 换成新的 —— 前端按 id 轮询，需要知道「又发生了一次」。
    if let Some(last) = list.back_mut() {
        let same = last.channel == channel
            && last.source == source
            && last.model == model
            && last.status == status
            && last.message == message
            && now.saturating_sub(last.ts) < DEDUP_MS;
        if same {
            last.id = id;
            last.ts = now;
            last.count = last.count.saturating_add(1);
            return;
        }
    }

    list.push_back(ErrorRecord {
        id,
        ts: now,
        channel: channel.to_string(),
        source: source.to_string(),
        model: model.to_string(),
        status,
        message: message.to_string(),
        count: 1,
    });
    while list.len() > CAP {
        list.pop_front();
    }
}

/// 记一条错误。
///
/// `channel` 决定它显示在哪个页面，`source` 是具体渠道名（同一页面里可能有好几家上游）。
pub fn record(channel: &str, source: &str, model: &str, status: u16, message: &str) {
    let message = truncate(message);
    if message.is_empty() {
        return;
    }
    let mut list = match ring().lock() {
        Ok(list) => list,
        // 锁中毒说明别处 panic 过，记录这件事不该再拖垮调用方。
        Err(poisoned) => poisoned.into_inner(),
    };
    insert(
        &mut list,
        seq().fetch_add(1, Ordering::Relaxed),
        now_ms(),
        channel,
        source,
        model,
        status,
        &message,
    );
}

/// 本进程记下的错误，`since` 之后的部分。
pub fn recent(since: u64) -> Value {
    let list = match ring().lock() {
        Ok(list) => list,
        Err(poisoned) => poisoned.into_inner(),
    };
    let items: Vec<&ErrorRecord> = list.iter().filter(|item| item.id > since).collect();
    let last_id = list.back().map(|item| item.id).unwrap_or(since);
    json!({ "errors": items, "lastId": last_id })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brief_prefers_chinese_display_message() {
        let body = r#"{"code":14003,"msg":"too many requests","displayMsg":{"zh":"模型繁忙，请换模型或稍后重试"}}"#;
        assert_eq!(brief(body), "模型繁忙，请换模型或稍后重试");
    }

    #[test]
    fn brief_falls_back_to_plain_text_and_flattens_newlines() {
        assert_eq!(brief("上游不可达\n连接被重置"), "上游不可达 连接被重置");
    }

    #[test]
    fn duplicate_errors_collapse_into_one_row_with_a_new_id() {
        let mut list = VecDeque::new();
        insert(&mut list, 1, 1_000, "wbai", "国际版", "m1", 429, "模型繁忙");
        insert(&mut list, 2, 2_000, "wbai", "国际版", "m1", 429, "模型繁忙");

        assert_eq!(list.len(), 1, "窗口内的重复错误不应新增行");
        let row = list.front().expect("一行");
        assert_eq!(row.count, 2);
        assert_eq!(row.id, 2, "重复出现要换新 id，前端才知道又发生了一次");
        assert_eq!(row.ts, 2_000, "时间要跟着最新一次走");
    }

    #[test]
    fn different_model_or_slow_repeat_stays_on_its_own_row() {
        let mut list = VecDeque::new();
        insert(&mut list, 1, 1_000, "wbai", "国际版", "m1", 429, "模型繁忙");
        // 换了模型：本来就该分开记
        insert(&mut list, 2, 2_000, "wbai", "国际版", "m2", 429, "模型繁忙");
        // 同一条但超出窗口：也不合并，否则「一直没好」会被压成一行 1 次
        insert(&mut list, 3, 2_000 + DEDUP_MS + 1, "wbai", "国际版", "m2", 429, "模型繁忙");
        assert_eq!(list.len(), 3);
    }

    #[test]
    fn ring_drops_the_oldest_beyond_capacity() {
        let mut list = VecDeque::new();
        for index in 0..(CAP + 5) {
            insert(&mut list, index as u64 + 1, index as u64, "c", "s", "m", 500, &format!("x{index}"));
        }
        assert_eq!(list.len(), CAP);
        assert_eq!(list.front().map(|row| row.id), Some(6), "先挤掉最早的几条");
    }

    #[test]
    fn recent_only_returns_newer_items() {
        record("test-since", "src", "m2", 500, "挂了");
        let last = recent(0)["lastId"].as_u64().expect("lastId");
        let after = recent(last);
        assert!(
            after["errors"]
                .as_array()
                .expect("数组")
                .iter()
                .all(|item| item["channel"] != "test-since"),
            "since 之后不应再返回旧条目"
        );
    }
}
