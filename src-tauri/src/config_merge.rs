//! 内置网关配置的增量合并。
//!
//! ## 为什么需要
//!
//! `ensure_installed()` 只在**首次安装**时把 `gateway-bundle/config.json` 复制到家目录，
//! 之后升级只覆盖脚本。于是内置模板里新增的免费渠道 / 模型，老用户永远拿不到。
//!
//! 本模块负责在版本变化时把「模板有、本地没有」的部分补进去。设计约束：
//!
//! 1. **只增不改** —— 绝不覆盖已有的任何字段（尤其是 apiKey / cookie / refresh_token），
//!    绝不删除用户自己加的条目。
//! 2. **幂等** —— 同一份模板合并两次，第二次报告 `changed() == false`，不产生任何写入。
//! 3. **不产生悬空引用** —— 只有当 provider 和 model 在本地真实存在时，才往 tier 里加条目；
//!    否则网关队列会出现撞一次就失败的无效项。
//! 4. **尊重删除意图** —— 本地 config 的 `_removed` 数组里列出的 provider 名会被跳过，
//!    避免用户主动删掉的渠道每次升级都复活。
//!
//! ## 接入方法（三个改动点）
//!
//! ### 1. `src-tauri/src/lib.rs`
//!
//! 在现有 `mod freehub;` 旁边加一行：
//!
//! ```ignore
//! mod config_merge;
//! ```
//!
//! ### 2. `src-tauri/src/freehub.rs` —— `ensure_installed()`
//!
//! 插在「复制 `BUNDLE_FILES` 循环结束之后、`std::fs::write(&marker, version)` 之前」，
//! 也就是 `if first_install { copy config }` 那个块的后方。此时 `bundle` / `dir` /
//! `cfg` / `version` 四个变量都已在作用域内：
//!
//! ```ignore
//! // 升级场景下把模板新增的渠道/模型补进用户配置；首装时模板已完整复制，这里是 no-op。
//! if !first_install {
//!     merge_builtin_config(&bundle, &dir, &cfg)?;
//! }
//! ```
//!
//! 配套函数（同文件内，`ensure_installed` 之后）：
//!
//! ```ignore
//! /// 把内置模板里本地缺失的渠道/模型合并进用户配置。失败不致命，保留原文件。
//! fn merge_builtin_config(bundle: &Path, dir: &Path, cfg: &Path) -> Result<(), String> {
//!     let local_text = match std::fs::read_to_string(cfg) {
//!         Ok(text) => text,
//!         Err(_) => return Ok(()), // 读不到就不动它，让首次安装逻辑去处理
//!     };
//!     let mut local: serde_json::Value = match serde_json::from_str(&local_text) {
//!         Ok(value) => value,
//!         Err(error) => {
//!             eprintln!("[freehub] 本地 config 解析失败，跳过合并：{error}");
//!             return Ok(());
//!         }
//!     };
//!     let template: serde_json::Value = serde_json::from_str(
//!         &std::fs::read_to_string(bundle.join("config.json"))
//!             .map_err(|error| format!("读取内置模板失败：{error}"))?,
//!     )
//!     .map_err(|error| format!("解析内置模板失败：{error}"))?;
//!
//!     let report = crate::config_merge::merge_seed(&mut local, &template);
//!     if !report.changed() {
//!         return Ok(());
//!     }
//!
//!     // 先备份再原子替换：合并一旦写坏，用户会丢 apiKey / cookie。
//!     let backup = dir.join("config.json.bak-merge");
//!     let _ = std::fs::copy(cfg, &backup);
//!
//!     let tmp = dir.join("config.json.tmp");
//!     let write = serde_json::to_string_pretty(&local)
//!         .map_err(|error| error.to_string())
//!         .and_then(|text| std::fs::write(&tmp, text + "\n").map_err(|e| e.to_string()))
//!         .and_then(|_| std::fs::rename(&tmp, cfg).map_err(|e| e.to_string()));
//!     match write {
//!         Ok(()) => {
//!             eprintln!("[freehub] 内置配置合并完成：{}", report.summary());
//!             Ok(())
//!         }
//!         Err(error) => {
//!             let _ = std::fs::remove_file(&tmp);
//!             Err(format!("写入合并结果失败：{error}"))
//!         }
//!     }
//! }
//! ```
//!
//! ### 3. 失败时的取舍
//!
//! `merge_builtin_config` 返回 `Err` 时，`ensure_installed` 会**不写** `.bundle-version`
//! 直接返回错误。这样下次启动会重新走一遍升级分支、重试合并 —— 磁盘满 / 权限问题修好之后
//! 能自愈，不需要用户手动删 marker。代价是失败期间每次启动都重复复制一次脚本（幂等，无害）。
//!
//! 因此第 2 步的调用点是 `merge_builtin_config(&bundle, &dir, &cfg)?;`，
//! 用 `?` 把错误往上传，**不要** `let _ = ...` 吞掉。
//!
//! ## 已知边界
//!
//! - 模板里已有 provider 的 `endpoint` / `proxy` 一旦变更，合并**不会**更新到本地
//!   （只增不改的代价）。这类迁移需要单独的显式流程，不能靠 seed 合并偷偷改。
//! - 模板里若被人误填了凭据，`scrub_secrets()` 会在入口处清空，不会扩散到每台机器。
//! - 合并只在版本号变化时发生。想手动触发：删掉 `~/.wb-checkin-gateway/.bundle-version`
//!   再重启 app。

use serde_json::{json, Value};
use std::time::{SystemTime, UNIX_EPOCH};

/// 合并时必须清空的字段。
///
/// 模板理论上全部为空，但这是「一旦写错就污染所有用户」的高危位置，所以做兜底，
/// 而不是依赖模板维护者的自觉。
const SECRET_FIELDS: &[&str] = &[
    "apiKey",
    "cookie",
    "cookies",
    "refresh_token",
    "access_token",
    "sessionid",
    "csrf",
    "uin",
    "device_id",
    "fp",
    "web_id",
    "email",
    "project",
    "conversation",
    "catalog",
];

/// 一次合并做了什么。全部为空即「无需变更」。
#[derive(Debug, Default, PartialEq, Eq)]
pub struct MergeReport {
    /// 整块新增的 provider 名
    pub providers_added: Vec<String>,
    /// 新增的模型，形如 `provider::model`
    pub models_added: Vec<String>,
    /// 追加进分组的队列项，形如 `group:provider::model`
    pub tiers_added: Vec<String>,
    /// 因为出现在 `_removed` 里而被跳过的 provider
    pub skipped_removed: Vec<String>,
}

impl MergeReport {
    pub fn changed(&self) -> bool {
        !(self.providers_added.is_empty()
            && self.models_added.is_empty()
            && self.tiers_added.is_empty())
    }

    pub fn summary(&self) -> String {
        format!(
            "新增渠道 {} 个、模型 {} 个、队列项 {} 个",
            self.providers_added.len(),
            self.models_added.len(),
            self.tiers_added.len()
        )
    }
}

/// 把模板里本地缺失的部分合并进 `local`。就地修改，不落盘。
pub fn merge_seed(local: &mut Value, template: &Value) -> MergeReport {
    let mut report = MergeReport::default();

    if !local.is_object() {
        return report;
    }

    let removed = removed_list(local);
    merge_providers(local, template, &removed, &mut report);
    merge_tiers(local, template, &removed, &mut report);

    if report.changed() {
        let at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        local["_lastMerge"] = json!({
            "at": at,
            "report": report.summary(),
            "providers": report.providers_added,
            "models": report.models_added,
            "tiers": report.tiers_added,
        });
    }

    report
}

fn removed_list(local: &Value) -> Vec<String> {
    local
        .get("_removed")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn is_removed(removed: &[String], name: &str) -> bool {
    removed.iter().any(|r| r == name)
}

fn merge_providers(
    local: &mut Value,
    template: &Value,
    removed: &[String],
    report: &mut MergeReport,
) {
    let Some(tpl_providers) = template.get("providers").and_then(Value::as_object) else {
        return;
    };
    if !local.get("providers").map(Value::is_object).unwrap_or(false) {
        local["providers"] = json!({});
    }

    for (name, tpl) in tpl_providers {
        if is_removed(removed, name) {
            report.skipped_removed.push(name.clone());
            continue;
        }

        if local["providers"].get(name).is_none() {
            let mut clean = tpl.clone();
            scrub_secrets(&mut clean);
            local["providers"][name] = clean;
            report.providers_added.push(name.clone());
            continue;
        }

        // provider 已存在：只补 limits 里缺的模型，其它字段一律不碰。
        let Some(tpl_limits) = tpl.get("limits").and_then(Value::as_object) else {
            continue;
        };
        for (model, limit) in tpl_limits {
            let has = local["providers"][name]
                .get("limits")
                .and_then(|l| l.get(model))
                .is_some();
            if has {
                continue;
            }
            if !local["providers"][name]
                .get("limits")
                .map(Value::is_object)
                .unwrap_or(false)
            {
                local["providers"][name]["limits"] = json!({});
            }
            local["providers"][name]["limits"][model] = limit.clone();
            report.models_added.push(format!("{name}::{model}"));
        }
    }
}

fn merge_tiers(local: &mut Value, template: &Value, removed: &[String], report: &mut MergeReport) {
    let Some(tpl_tiers) = template.get("tiers").and_then(Value::as_object) else {
        return;
    };
    if !local.get("tiers").map(Value::is_object).unwrap_or(false) {
        local["tiers"] = json!({});
    }

    for (group, entries) in tpl_tiers {
        let Some(tpl_list) = entries.as_array() else {
            continue;
        };

        if local["tiers"].get(group).is_none() || !local["tiers"][group].is_array() {
            local["tiers"][group] = json!([]);
        }

        let existing: Vec<String> = local["tiers"][group]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();

        let mut append: Vec<String> = Vec::new();
        for entry in tpl_list {
            let Some(key) = entry.as_str() else {
                continue;
            };
            if existing.contains(&key.to_string()) || append.iter().any(|x| x == key) {
                continue;
            }
            let Some((provider, model)) = key.split_once("::") else {
                continue;
            };
            if is_removed(removed, provider) {
                continue;
            }
            // 只加本地真实可用的组合，避免队列里出现必然失败的悬空项。
            let provider_ok = local["providers"].get(provider).is_some();
            let model_ok = model == "auto"
                || local["providers"][provider]
                    .get("limits")
                    .and_then(|l| l.get(model))
                    .is_some();
            if !provider_ok || !model_ok {
                continue;
            }
            append.push(key.to_string());
        }

        if append.is_empty() {
            continue;
        }
        if let Some(arr) = local["tiers"][group].as_array_mut() {
            for key in append {
                report.tiers_added.push(format!("{group}:{key}"));
                arr.push(Value::String(key));
            }
        }
    }
}

fn scrub_secrets(value: &mut Value) {
    let Some(obj) = value.as_object_mut() else {
        return;
    };
    for field in SECRET_FIELDS {
        if obj.contains_key(*field) {
            obj.insert((*field).to_string(), Value::String(String::new()));
        }
    }
    if let Some(limits) = obj.get_mut("limits") {
        if let Some(map) = limits.as_object_mut() {
            for (_, limit) in map.iter_mut() {
                if let Some(inner) = limit.as_object_mut() {
                    for field in SECRET_FIELDS {
                        if inner.contains_key(*field) {
                            inner.insert((*field).to_string(), Value::String(String::new()));
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn template() -> Value {
        json!({
            "providers": {
                "groq": {
                    "endpoint": "https://api.groq.com/openai/v1/chat/completions",
                    "apiKey": "",
                    "limits": { "qwen/qwen3.8-27b": { "maxIn": 131072, "maxOut": 32768 } }
                },
                "pollinations": {
                    "endpoint": "https://text.pollinations.ai/openai",
                    "allowNoKey": true,
                    "apiKey": "SHOULD_BE_SCRUBBED",
                    "limits": { "openai-fast": { "maxIn": 131072, "maxOut": 32768 } }
                }
            },
            "tiers": {
                "high": ["groq::qwen/qwen3.8-27b"],
                "all": [
                    "groq::qwen/qwen3.8-27b",
                    "pollinations::openai-fast",
                    "ghost::no-such-model"
                ]
            }
        })
    }

    #[test]
    fn empty_local_gets_everything() {
        let mut local = json!({ "providers": {}, "tiers": { "all": [] } });
        let report = merge_seed(&mut local, &template());

        assert_eq!(report.providers_added, vec!["groq", "pollinations"]);
        assert!(report.changed());
        assert_eq!(local["providers"]["pollinations"]["allowNoKey"], json!(true));
        // 悬空条目必须被丢掉
        assert_eq!(
            local["tiers"]["all"],
            json!(["groq::qwen/qwen3.8-27b", "pollinations::openai-fast"])
        );
    }

    #[test]
    fn template_credentials_never_leak() {
        let mut local = json!({ "providers": {} });
        merge_seed(&mut local, &template());
        assert_eq!(local["providers"]["pollinations"]["apiKey"], json!(""));
    }

    #[test]
    fn existing_provider_keeps_credentials_and_only_gains_models() {
        let mut local = json!({
            "providers": {
                "groq": {
                    "endpoint": "https://old-endpoint",
                    "apiKey": "gsk_real_key",
                    "limits": {}
                }
            },
            "tiers": { "all": [] }
        });
        let report = merge_seed(&mut local, &template());

        assert_eq!(local["providers"]["groq"]["apiKey"], json!("gsk_real_key"));
        // endpoint 属于 provider 级字段，只增不改 —— 保持用户值
        assert_eq!(
            local["providers"]["groq"]["endpoint"],
            json!("https://old-endpoint")
        );
        assert_eq!(report.models_added, vec!["groq::qwen/qwen3.8-27b"]);
        assert_eq!(report.providers_added, vec!["pollinations"]);
    }

    #[test]
    fn idempotent() {
        let mut local = json!({ "providers": {}, "tiers": {} });
        merge_seed(&mut local, &template());
        let snapshot = local.clone();

        let second = merge_seed(&mut local, &template());
        assert!(!second.changed(), "第二次合并不应产生变更：{second:?}");
        assert_eq!(local, snapshot, "第二次合并不应改动内容");
    }

    #[test]
    fn tombstone_blocks_provider_and_its_tier_entries() {
        let mut local = json!({
            "_removed": ["pollinations"],
            "providers": {},
            "tiers": { "all": [] }
        });
        let report = merge_seed(&mut local, &template());

        assert!(local["providers"].get("pollinations").is_none());
        assert!(report.skipped_removed.contains(&"pollinations".to_string()));
        assert_eq!(local["tiers"]["all"], json!(["groq::qwen/qwen3.8-27b"]));
    }

    #[test]
    fn new_group_is_created_and_order_preserved() {
        let mut local = json!({
            "providers": { "groq": { "limits": { "qwen/qwen3.8-27b": {} } } },
            "tiers": { "all": ["custom::keep-me"] }
        });
        merge_seed(&mut local, &template());

        // 已有条目位置不变，新条目追加到末尾
        assert_eq!(
            local["tiers"]["all"],
            json!([
                "custom::keep-me",
                "groq::qwen/qwen3.8-27b",
                "pollinations::openai-fast"
            ])
        );
        assert_eq!(local["tiers"]["high"], json!(["groq::qwen/qwen3.8-27b"]));
    }

    #[test]
    fn malformed_shapes_do_not_panic() {
        let mut local = json!({ "providers": "oops", "tiers": 42 });
        let report = merge_seed(&mut local, &template());
        assert!(report.changed());
        assert!(local["providers"].is_object());
        assert!(local["tiers"].is_object());

        let mut not_object = json!([1, 2, 3]);
        let report = merge_seed(&mut not_object, &template());
        assert!(!report.changed());
    }

    #[test]
    fn missing_template_sections_are_noop() {
        let mut local = json!({ "providers": {}, "tiers": {} });
        let before = local.clone();
        let report = merge_seed(&mut local, &json!({ "port": 8901 }));
        assert!(!report.changed());
        assert_eq!(local, before);
    }
}
