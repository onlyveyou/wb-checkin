//! 撞限反推：从「撞限那一刻已经用了多少」倒推免费模型的额度上限。
//!
//! 官方没有公布每日额度的数值，也没有查询接口；唯一能从服务端拿到的信号是
//! 撞限错误（6004 + `resetAt`）。撞限时立刻回查该账号当天的逐请求明细，数出
//! 同一模型已经消耗的条数，把它当成「上限」的样本。多次样本一致才算数；
//! 不一致就把口径标成不稳（可能不是按条数计，或窗口不是自然日）。

use serde_json::{json, Value};
use std::path::{Path, PathBuf};

use crate::credits;
use crate::paths;

const MAX_SAMPLES: usize = 10;
/// 90 秒内同一模型的连续撞限（用户连点几次）只记一条样本。
const DEDUPE_MS: i64 = 90_000;

pub fn file() -> PathBuf {
    paths::data_dir().join("quota-observed.json")
}

fn key_of(source: &str, model: &str) -> String {
    format!("{source}:{model}")
}

fn read_at(path: &Path) -> Value {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .filter(|value| value.get("models").map(Value::is_object).unwrap_or(false))
        .unwrap_or_else(|| json!({ "models": {} }))
}

fn write_at(path: &Path, value: &Value) {
    if let Ok(text) = serde_json::to_string_pretty(value) {
        let _ = paths::write_private(path, &text);
    }
}

/// 样本里的「上限」：出现次数最多的 used；并列取最新那条（样本按时间追加）。
fn summarize(samples: &[Value]) -> (Option<i64>, bool) {
    let used: Vec<i64> = samples
        .iter()
        .filter_map(|sample| sample.get("used").and_then(Value::as_i64))
        .collect();
    if used.is_empty() {
        return (None, false);
    }
    let mut counts: std::collections::BTreeMap<i64, usize> = std::collections::BTreeMap::new();
    for value in &used {
        *counts.entry(*value).or_insert(0) += 1;
    }
    let mut best: Option<(i64, usize)> = None;
    for (value, count) in counts {
        // `>=` 让并列时后面的（较新的）值胜出
        if best.map(|(_, top)| count >= top).unwrap_or(true) {
            best = Some((value, count));
        }
    }
    let consistent = used.iter().all(|value| Some(*value) == best.map(|(v, _)| v));
    (best.map(|(value, _)| value), consistent)
}

/// 把一次撞限记成样本。同一模型 90 秒内的重复撞限、或同一 `resetAt` 的重复
/// 撞限不重复记。返回该模型的最新汇总。
pub fn record_sample_at(
    path: &Path,
    source: &str,
    model: &str,
    account: &str,
    used: i64,
    at: i64,
    reset_at: Option<i64>,
) -> Value {
    let mut doc = read_at(path);
    let key = key_of(source, model);
    let existing: Vec<Value> = doc
        .pointer(&format!("/models/{key}/samples"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let duplicate = existing.iter().any(|sample| {
        let same_reset = match (
            reset_at,
            sample.get("resetAt").and_then(Value::as_i64),
        ) {
            (Some(a), Some(b)) => a == b,
            _ => false,
        };
        let near = sample
            .get("at")
            .and_then(Value::as_i64)
            .map(|previous| (previous - at).abs() < DEDUPE_MS)
            .unwrap_or(false);
        same_reset || near
    });
    if duplicate {
        return doc
            .pointer(&format!("/models/{key}"))
            .cloned()
            .unwrap_or_else(|| json!({}));
    }

    let mut samples = existing;
    samples.push(json!({
        "used": used,
        "at": at,
        "resetAt": reset_at,
        "account": account,
    }));
    let excess = samples.len().saturating_sub(MAX_SAMPLES);
    if excess > 0 {
        samples.drain(0..excess);
    }
    let (limit, consistent) = summarize(&samples);
    let entry = json!({
        "source": source,
        "model": model,
        "limit": limit,
        "consistent": consistent,
        "samples": samples,
        "updatedAt": at,
    });
    if let Some(models) = doc.get_mut("models").and_then(Value::as_object_mut) {
        models.insert(key, entry.clone());
    }
    doc["updatedAt"] = json!(at);
    write_at(path, &doc);
    entry
}

/// 撞限信号到了：回查该账号当天 0 点到撞限时刻这个模型的请求条数，记为样本。
/// 查询失败就静默放弃 —— 反推是旁路信息，不能影响请求本身的返回。
///
/// `reset_at` 可以为空：国际版 6004 错误文本里有精确重置时刻，国内版客户端日志
/// 只有 HTTP 429 + 模型名，拿不到重置时刻，就靠「当天已用条数」与时间窗去重。
pub async fn observe(source: &'static str, account: &Value, model: &str, reset_at: Option<i64>) {
    let now = chrono::Local::now();
    let start = now.format("%Y-%m-%d 00:00:00").to_string();
    let end = now.format("%Y-%m-%d %H:%M:%S").to_string();
    let label = account
        .get("label")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if let Ok(used) = credits::count_model_requests(account, model, &start, &end).await {
        record_sample_at(
            &file(),
            source,
            model,
            &label,
            used as i64,
            paths::now_ms(),
            reset_at,
        );
    }
}

fn summary_of(entry: &Value) -> Value {
    let samples = entry.get("samples").and_then(Value::as_array);
    let last = samples.and_then(|list| list.last());
    json!({
        "limit": entry.get("limit").cloned().unwrap_or(Value::Null),
        "consistent": entry.get("consistent").cloned().unwrap_or(json!(false)),
        "samples": samples.map(Vec::len).unwrap_or(0),
        "at": last.and_then(|s| s.get("at")).cloned().unwrap_or(Value::Null),
        "resetAt": last.and_then(|s| s.get("resetAt")).cloned().unwrap_or(Value::Null),
    })
}

/// 给面板用的一行汇总。没样本时为 None。
pub fn observed(source: &str, model: &str) -> Option<Value> {
    let doc = read_at(&file());
    let entry = doc
        .get("models")
        .and_then(|models| models.get(key_of(source, model)))?;
    Some(summary_of(entry))
}

/// 某个来源下的全部观察结果（每个条目多带一个 `model` 字段）。
/// 国内版面板用它在配置里的免费模型之外补上出现过的撞限模型。
pub fn observed_all(source: &str) -> Vec<Value> {
    let doc = read_at(&file());
    let Some(models) = doc.get("models").and_then(Value::as_object) else {
        return Vec::new();
    };
    let prefix = format!("{source}:");
    let mut entries: Vec<Value> = Vec::new();
    for (key, entry) in models {
        let Some(model) = key.strip_prefix(&prefix) else {
            continue;
        };
        let mut summary = summary_of(entry);
        if let Some(object) = summary.as_object_mut() {
            object.insert("model".to_string(), json!(model));
        }
        entries.push(summary);
    }
    entries
}

// ---------------------------------------------------------------------------
// 客户端日志里的撞限（直连 WorkBuddy AI 客户端、不经转发时）
//
// 客户端日志会先写一行 `"http_end_status_code":"429"` + `"model":"<id>"`，
// 紧接着写 `usage exceeds frequency limit ... your usage will reset at
// 2026-12-15 11:04:18 UTC+8`。增量读当天日志的新增字节，就能在直连撞限时
// 也把样本补上。读过的位置按文件记在内存里，首次见到某个文件从末尾开始，
// 不回放历史，避免把升级前的旧撞限当成新样本。
// ---------------------------------------------------------------------------

use std::collections::HashMap;
use std::sync::Mutex;

static LOG_OFFSETS: Mutex<Option<HashMap<PathBuf, u64>>> = Mutex::new(None);

/// 读文件尾部时多回看一点，防止「429 模型行」与「usage exceeds 行」被
/// 一次增量读取切在两段里。重复解析无害：record_sample 会去重。
const LOG_OVERLAP_BYTES: u64 = 16 * 1024;
/// 单次最多读这么多新增字节，避免日志暴涨时卡住。
const LOG_READ_CAP: u64 = 4 * 1024 * 1024;

fn extract_model(line: &str) -> Option<String> {
    let start = line.find("\"model\":\"")? + "\"model\":\"".len();
    let rest = &line[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

/// 从 `reset at 2026-12-15 11:04:18` 解析本地毫秒时间戳。
fn extract_reset_ms(line: &str) -> Option<i64> {
    use chrono::TimeZone;
    let start = line.find("reset at ")? + "reset at ".len();
    let rest = &line[start..];
    if rest.len() < 19 {
        return None;
    }
    let naive = chrono::NaiveDateTime::parse_from_str(&rest[..19], "%Y-%m-%d %H:%M:%S").ok()?;
    chrono::Local
        .from_local_datetime(&naive)
        .single()
        .map(|time| time.timestamp_millis())
}

/// 从一段日志文本里解析撞限：找 `usage exceeds frequency limit` 行，配它前面
/// 最近的、带 `"http_end_status_code":"429"` 的模型行，取出模型与重置时间。
pub fn parse_client_hits(text: &str) -> Vec<(String, i64)> {
    let mut hits = Vec::new();
    let mut pending_model: Option<String> = None;
    for line in text.lines() {
        if line.contains("\"http_end_status_code\":\"429\"") {
            if let Some(model) = extract_model(line) {
                pending_model = Some(model);
            }
            continue;
        }
        if line.contains("usage exceeds frequency limit") {
            if let Some(model) = pending_model.take() {
                if let Some(reset) = extract_reset_ms(line) {
                    hits.push((model, reset));
                }
            }
        }
    }
    hits
}

fn client_log_files() -> Vec<PathBuf> {
    let dir = paths::home_dir().join(".workbuddy-ai").join("logs");
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let mut files: Vec<PathBuf> = Vec::new();
    for base in [dir.join(today), dir] {
        let Ok(entries) = std::fs::read_dir(&base) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() && path.extension().and_then(|value| value.to_str()) == Some("log") {
                files.push(path);
            }
        }
    }
    files
}

/// 读新增字节，返回解析出的撞限列表（同步部分，不联网）。
fn collect_new_hits<T>(
    offsets: &Mutex<Option<HashMap<PathBuf, u64>>>,
    files: Vec<PathBuf>,
    parse: fn(&str) -> Vec<T>,
) -> Vec<T> {
    use std::io::{Read, Seek, SeekFrom};

    let mut hits = Vec::new();
    let mut guard = offsets
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    for path in files {
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        let size = meta.len();
        // 首次见到：从末尾开始，不回放历史
        let offset = *map.entry(path.clone()).or_insert(size);
        if size == offset {
            continue;
        }
        // 文件被截断/重建（小于上次读到的位置）时从头重读
        let base_offset = if size < offset { 0 } else { offset };
        let start = base_offset.saturating_sub(LOG_OVERLAP_BYTES);
        let take = (size - start).min(LOG_READ_CAP);
        let Ok(mut file) = std::fs::File::open(&path) else {
            continue;
        };
        if file.seek(SeekFrom::Start(start)).is_err() {
            continue;
        }
        let mut buffer = vec![0u8; take as usize];
        let Ok(read) = file.read(&mut buffer) else {
            continue;
        };
        buffer.truncate(read);
        let text = String::from_utf8_lossy(&buffer);
        hits.extend(parse(&text));
        map.insert(path, (start + read as u64).max(base_offset));
    }
    hits
}

fn collect_new_client_hits() -> Vec<(String, i64)> {
    collect_new_hits(&LOG_OFFSETS, client_log_files(), parse_client_hits)
}

/// 直连 WorkBuddy AI 客户端的撞限：扫日志里的新 429，按模型补样本。
/// 由 `wbai::status` 触发，有界增量读，不会每次轮询把日志读一遍。
pub async fn scan_wbai_client_logs(account: &Value) {
    let hits = collect_new_client_hits();
    for (model, reset) in hits {
        observe("wbai", account, &model, Some(reset)).await;
    }
}

// ---------------------------------------------------------------------------
// 国内版 WorkBuddy 客户端日志里的撞限
//
// 客户端每次模型请求结束都会写一行 `[SseMonitor#<tag>] qua.end: {...}`，
// JSON 里同时有 `model` 与 `http_end_status_code`。国内免费模型撞限（6004）
// 在 HTTP 上就是 429，错误处理路径同样会走到 reportEnd 写这一行，所以从
// `"http_end_status_code":"429"` 能拿到模型名。国内日志里没有 6004 的详情
// 文本（重置时刻只在渲染层的错误里），所以 resetAt 拿不到，留空。
// ---------------------------------------------------------------------------

static WORKBUDDY_LOG_OFFSETS: Mutex<Option<HashMap<PathBuf, u64>>> = Mutex::new(None);

fn workbuddy_log_files() -> Vec<PathBuf> {
    let dir = paths::home_dir()
        .join(".workbuddy")
        .join("logs")
        .join(chrono::Local::now().format("%Y-%m-%d").to_string());
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file() && path.extension().and_then(|value| value.to_str()) == Some("log")
        })
        .collect()
}

/// 从一段国内客户端日志里解析撞限模型：只认带时间戳/pid 的真实日志行里的
/// `SseMonitor.qua.end` JSON（避免把代码片段里同名字符串当成撞限）。
/// 日期前缀限定为今天，防止增量读取回看字节时把昨天残留的 429 算到今天的条数上。
pub fn parse_workbuddy_client_hits(text: &str) -> Vec<String> {
    let prefix = format!("[{},", chrono::Local::now().format("%-m/%-d/%Y"));
    parse_workbuddy_client_hits_for_day(text, &prefix)
}

pub fn parse_workbuddy_client_hits_for_day(text: &str, day_prefix: &str) -> Vec<String> {
    let mut hits: Vec<String> = Vec::new();
    for line in text.lines() {
        if !line.starts_with(day_prefix) {
            continue;
        }
        if !line.contains("[pid=") || !line.contains("] [SseMonitor#") {
            continue;
        }
        let Some(marker) = line.find("] qua.end: ") else {
            continue;
        };
        let payload = line[marker + "] qua.end: ".len()..].trim();
        let Ok(value) = serde_json::from_str::<Value>(payload) else {
            continue;
        };
        if value.get("http_end_status_code").and_then(Value::as_str) != Some("429") {
            continue;
        }
        let Some(model) = value.get("model").and_then(Value::as_str).map(str::trim) else {
            continue;
        };
        if model.is_empty() || hits.iter().any(|seen| seen == model) {
            continue;
        }
        hits.push(model.to_string());
    }
    hits
}

fn collect_new_workbuddy_hits() -> Vec<String> {
    collect_new_hits(
        &WORKBUDDY_LOG_OFFSETS,
        workbuddy_log_files(),
        parse_workbuddy_client_hits,
    )
}

/// 国内版客户端撞限：增量扫当天日志的新 429，按模型回查当天条数补样本。
/// 返回本次真正确认到撞限的模型数（前端据此决定要不要刷新展示）。
pub async fn scan_workbuddy_client_logs(account: &Value) -> usize {
    let hits = collect_new_workbuddy_hits();
    let count = hits.len();
    for model in hits {
        observe("workbuddy", account, &model, None).await;
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "wb-quota-test-{tag}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("quota-observed.json")
    }

    #[test]
    fn samples_pick_the_mode_and_flag_inconsistency() {
        let path = temp_path("mode");
        let first = record_sample_at(&path, "wbai", "deepseek-v4.1-flash", "a@x", 62, 1_000_000, Some(9_000_000));
        assert_eq!(first["limit"], json!(62));
        assert_eq!(first["consistent"], json!(true));

        // 第二次样本条数不同 → 不稳定，取出现次数最多的（并列取新的）
        let second = record_sample_at(&path, "wbai", "deepseek-v4.1-flash", "a@x", 70, 2_000_000, Some(9_500_000));
        assert_eq!(second["consistent"], json!(false));
        assert_eq!(second["limit"], json!(70), "1:1 并列时取较新的样本");
        assert_eq!(second["samples"].as_array().unwrap().len(), 2);

        // 第三次再出现 62 → 62 出现两次，成为众数
        let third = record_sample_at(&path, "wbai", "deepseek-v4.1-flash", "b@x", 62, 3_000_000, Some(9_800_000));
        assert_eq!(third["limit"], json!(62));
        assert_eq!(third["consistent"], json!(false));

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn duplicate_hits_within_window_are_collapsed() {
        let path = temp_path("dedupe");
        record_sample_at(&path, "wbai", "m", "a", 10, 1_000_000, Some(5_000_000));
        // 同一 resetAt：不重复记
        let same = record_sample_at(&path, "wbai", "m", "a", 11, 2_000_000, Some(5_000_000));
        assert_eq!(same["samples"].as_array().unwrap().len(), 1);
        // 90 秒内的另一条：也不重复记
        let near = record_sample_at(&path, "wbai", "m", "a", 12, 1_030_000, Some(6_000_000));
        assert_eq!(near["samples"].as_array().unwrap().len(), 1);
        // 超过窗口 → 新样本
        let later = record_sample_at(&path, "wbai", "m", "a", 10, 2_000_000, Some(6_000_000));
        assert_eq!(later["samples"].as_array().unwrap().len(), 2);
        assert_eq!(later["consistent"], json!(true), "两次都是 10，应判一致");

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn observed_reads_back_summary_from_file() {
        let path = temp_path("view");
        record_sample_at(&path, "wbai", "m", "a", 42, 1_000_000, Some(7_000_000));
        // 读回用同一口径（真实文件是 data_dir/quota-observed.json，这里直接读临时文件）
        let doc = read_at(&path);
        let entry = doc.pointer("/models/wbai:m").unwrap();
        assert_eq!(entry["limit"], json!(42));
        let last = entry["samples"].as_array().unwrap().last().unwrap();
        assert_eq!(last["resetAt"], json!(7_000_000));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn client_log_parser_matches_429_model_line_with_reset_time() {
        let text = r#" [12/15/2026, 8:58:15 AM.991] [Error] [pid=1] [ModelProvider] Request failed: status 429
[12/15/2026, 8:58:15 AM.991] [Info] [SseMonitor#01a27735] qua.end: {"conversation_id":"01a27735","model":"deepseek-v4.1-flash","http_end_status_code":"429","finish_flag":"interrupt"}
[12/15/2026, 8:58:15 AM.995] [Error] [pid=1] Failed to generate session title: Error: 429 usage exceeds frequency limit, but don't worry, your usage will reset at 2026-12-15 11:04:18 UTC+8, alternatively, you can switch to the other models to continue using it.
[12/15/2026, 8:58:16 AM.100] [Info] [SseMonitor] unrelated line with "model":"hy4flash-free" but no 429
"#;
        let hits = parse_client_hits(text);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, "deepseek-v4.1-flash");
        use chrono::TimeZone;
        let expected = chrono::Local
            .with_ymd_and_hms(2026, 12, 15, 11, 4, 18)
            .single()
            .unwrap()
            .timestamp_millis();
        assert_eq!(hits[0].1, expected);
    }

    #[test]
    fn client_log_parser_ignores_lines_without_model_or_reset() {
        let text = "some random usage exceeds frequency limit without reset\n\
                    [x] qua.end: {\"model\":\"m\",\"http_end_status_code\":\"429\"}\n\
                    429 usage exceeds frequency limit, reset at bad-time\n";
        assert!(parse_client_hits(text).is_empty());
    }

    #[test]
    fn workbuddy_client_log_parser_matches_429_qua_end_line() {
        let text = r#"[12/16/2026, 1:49:18 PM.269] [Info] [pid=1125] [SseMonitor#01a27d5e] qua.end: {"conversation_id":"c1","conversation_request_id":"r1","prompt_request_id":"p1","trace_id":"t1","message_id":"m1","model":"hy4flash-free","agent_name":"cli","scene":"craft","request_type":"chat","report_version":"1","report_source":"agent-cli","http_begin_status_code":"429","http_end_status_code":"429","model_error":"","model_error_code":"","finish_flag":"modelError","finish_reason":"","total_cost_ms":"120","sse_connect_cost_ms":"40","ttft_ms":"0"}
[12/16/2026, 1:49:19 PM.000] [Info] [pid=1125] [SseMonitor#01a27d5f] qua.end: {"conversation_id":"c2","model":"deepseek-v4.1-flash","agent_name":"cli","http_begin_status_code":"200","http_end_status_code":"200","model_error":"","model_error_code":"","finish_flag":"done"}
[12/16/2026, 1:49:20 PM.100] [Info] [pid=1125] [SseMonitor#01a27d60] qua.end: {"conversation_id":"c3","model":"hy4flash-free","agent_name":"cli","http_begin_status_code":"429","http_end_status_code":"429","finish_flag":"modelError"}
// 代码片段里出现同名字符串不算真实撞限
[x] [SseMonitor] qua.end: {"model":"hy4flash","http_end_status_code":"429"}
// 昨天的日志行不算今天
[12/15/2026, 11:59:59 PM.000] [Info] [pid=1125] [SseMonitor#01a27d5a] qua.end: {"conversation_id":"c0","model":"hy4flash-free","agent_name":"cli","http_begin_status_code":"429","http_end_status_code":"429","finish_flag":"modelError"}
"#;
        assert_eq!(
            parse_workbuddy_client_hits_for_day(text, "[12/16/2026,"),
            vec!["hy4flash-free".to_string()]
        );
    }

    #[test]
    fn workbuddy_client_log_parser_requires_real_log_shape() {
        let day = "[12/16/2026,";
        assert!(parse_workbuddy_client_hits_for_day(
            "[12/16/2026, 1:00:00 PM.000] [Info] [pid=1] unrelated line with \"http_end_status_code\":\"429\"\n",
            day
        )
        .is_empty());
        assert!(parse_workbuddy_client_hits_for_day(
            "[12/16/2026, 1:00:00 PM.000] [Info] [pid=1] [SseMonitor#tag] qua.end: not-json\n",
            day
        )
        .is_empty());
    }

    #[test]
    fn summary_of_reads_limit_and_reset_from_entry() {
        let entry = json!({
            "limit": 40,
            "consistent": true,
            "samples": [
                { "used": 38, "at": 1000, "resetAt": null, "account": "a" },
                { "used": 40, "at": 2000, "resetAt": null, "account": "a" }
            ]
        });
        let summary = summary_of(&entry);
        assert_eq!(summary["limit"], json!(40));
        assert_eq!(summary["consistent"], json!(true));
        assert_eq!(summary["samples"], json!(2));
        assert_eq!(summary["at"], json!(2000));
        assert_eq!(summary["resetAt"], Value::Null);
    }
}
