//! 记忆整理（借鉴 Sodium 的两阶段闸门与 Anthropic dreaming）：
//! 学习器提取的候选先入队，空闲时批量整理进 `user.md` / `memory.md`。
//!
//! - 第一阶段（不花钱）：与现有条目及同批候选做规范化精确去重；
//! - 第二阶段（一次低价调用）：模型只给出增、改、删操作，由本模块确定性地应用；
//!   每个文件守住字数上限，单次删除有上限，超限的新增按先后放弃；单条超长的新增或修改整条放弃、原句保留，从不截断；
//! - 调用方在写文件前保存修订（整理前后全文），供 `/learn` 查看与撤销。

use crate::MEMORY_FILE_LIMIT;
pub use lyrabot_core::memory_file::{MEMORY_SEP as SEP, parse_memory_entries as entries, render_memory_entries as render};
use lyrabot_core::{Effort, Message};
use lyrabot_llm::{ChatRequest, Provider};
use serde::Deserialize;
use std::collections::BTreeMap;
use tokio_util::sync::CancellationToken;

/// 单次整理最多删除的条数，防止误判导致大面积丢失。
const MAX_REMOVALS: usize = 3;
/// 单条记忆上限（字）。修改一条本来就更长的条目（如手动写入的）时，以原条目长度为上限。
pub const ENTRY_CHARS: usize = 80;
/// 单条超长而放弃的变更说明里共有的标记，`/learn` 据此与“文件快满”分开统计。
pub const TOO_LONG: &str = "单条超过 ";

/// 两份记忆文件：user（关于用户）与 memory（角色与用户之间的约定、没做完的事与重要时刻）。
pub const TARGETS: [(&str, char); 2] = [("user", 'u'), ("memory", 'm')];

/// 按当前用户名生成记忆分类标题。
pub fn target_label(target: &str, user_name: &str) -> String {
    if target == "user" { format!("关于{user_name}") } else { "约定、没做完的事与重要时刻".to_owned() }
}

/// 一条待整理的候选（`id` 为候选在存储中的编号）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub id: i64,
    pub target: String,
    pub text: String,
    pub basis: String,
}

/// 整理结果：新的文件条目、变更说明、被处理的候选编号。
#[derive(Debug, Default, PartialEq)]
pub struct Outcome {
    pub files: BTreeMap<String, Vec<String>>,
    pub changes: Vec<String>,
    pub processed: Vec<i64>,
}

/// 去重键：只去掉空白与句末标点并转小写，保留词内有意义的符号（C++ 与 C# 不同）。
fn norm(s: &str) -> String {
    let flat: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    flat.trim_end_matches(['。', '.', '！', '!', '？', '?', '；', ';', '，', ',']).to_lowercase()
}

/// 第一阶段：去掉与现有条目或同批更早候选规范化后完全相同的候选。返回（保留的，丢弃的编号）。
pub fn prefilter(files: &BTreeMap<String, Vec<String>>, cands: Vec<Candidate>) -> (Vec<Candidate>, Vec<i64>) {
    let mut seen: Vec<String> = files.values().flatten().map(|e| norm(e)).collect();
    let (mut keep, mut dropped) = (Vec::new(), Vec::new());
    for c in cands {
        let n = norm(&c.text);
        if n.is_empty() || seen.contains(&n) {
            dropped.push(c.id);
        } else {
            seen.push(n);
            keep.push(c);
        }
    }
    (keep, dropped)
}

const PROMPT: &str = "你负责整理{{char}}的长期记忆。输入是今天的日期、两份现有记忆（u 开头是关于{{user}}本人的条目，\
m 开头是{{char}}与{{user}}之间的约定、没做完的事与重要时刻）和一批新候选。\n\
逐条判断每个候选：\n\
- 已有条目表达的是同一件事、没有新信息：不输出任何操作；\n\
- 与已有条目是同一件事但有补充或更新：update 该条，text 写合并后的完整一句；\n\
- 与已有条目矛盾：以候选（{{user}}最新的说法）为准，update 旧条，确实作废时 remove；\n\
- 说某件没做完的事已经完成或取消：remove 对应条目，值得留念的改写成一句带日期的经历；\n\
- 新的事：add 到 target 对应的文件。\n\
现有条目里已经过时的阶段性进度（被更新的条目或候选取代、写明的日期已过去且不再有用）也可以 remove；仍然成立的事实和偏好，时间再久也不要删。\
除此之外不要改动与候选无关的条目，不要编造候选里没有的内容。\n\
每条一句话，写清主语和关键细节，提到{{user}}时直接写“{{user}}”，不用代词。新增不超过 60 字；合并时保留原条目的全部关键信息，\
合并后不超过 80 字（原条目本来更长的，不超过原条目），放不下就不要合并。\n\
只输出 JSON 数组，不要解释：[{\"op\":\"add\",\"target\":\"user\",\"text\":\"…\"},{\"op\":\"update\",\"id\":\"u2\",\"text\":\"…\"},{\"op\":\"remove\",\"id\":\"m1\"}]；没有需要的改动就输出 []。";

/// 给模型的输入：今天的日期、带编号的现有条目与候选。
pub fn prompt_input(files: &BTreeMap<String, Vec<String>>, cands: &[Candidate], user_name: &str, today: &str) -> String {
    let mut s = format!("【今天】{today}\n");
    for (name, prefix) in TARGETS {
        let label = target_label(name, user_name);
        s.push_str(&format!("【现有记忆：{label}（{name}）】\n"));
        let list = files.get(name).map(Vec::as_slice).unwrap_or_default();
        if list.is_empty() {
            s.push_str("（空）\n");
        }
        for (i, e) in list.iter().enumerate() {
            s.push_str(&format!("{prefix}{} {e}\n", i + 1));
        }
    }
    s.push_str("【新候选】\n");
    for c in cands {
        s.push_str(&format!("- target={} basis={} {}\n", c.target, c.basis, c.text));
    }
    s
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum Op {
    Add { target: String, text: String },
    Update { id: String, text: String },
    Remove { id: String },
}

pub fn parse_ops(output: &str) -> Option<Vec<Op>> {
    let body = output.trim();
    let (a, b) = (body.find('[')?, body.rfind(']')?);
    if b < a {
        return None;
    }
    // 任何一项无法解释都视为整批无效（候选保留重试），避免静默丢掉候选
    serde_json::from_str::<Vec<Op>>(&body[a..=b]).ok()
}

fn locate(id: &str) -> Option<(&'static str, usize)> {
    let mut cs = id.trim().chars();
    let prefix = cs.next()?;
    let n: usize = cs.as_str().parse().ok()?;
    let name = TARGETS.iter().find(|(_, p)| *p == prefix)?.0;
    n.checked_sub(1).map(|i| (name, i))
}

/// 规范化模型给出的条目：去首尾空白，把会被当成分隔符的独立 `§` 行换成分号。不截断，超长由调用方整条放弃。
fn normalize(s: &str) -> String {
    s.trim().replace(SEP, "；")
}

/// 第二阶段的确定性应用：先按原编号处理改与删，再追加新增；守住删除条数与每个文件的字数上限。
pub fn apply(files: &BTreeMap<String, Vec<String>>, ops: Vec<Op>, user_name: &str) -> (BTreeMap<String, Vec<String>>, Vec<String>) {
    let mut out = files.clone();
    for (name, _) in TARGETS {
        out.entry(name.to_owned()).or_default();
    }
    let mut changes = Vec::new();
    let mut removed: Vec<(&str, usize)> = Vec::new();
    let mut adds: Vec<(String, String)> = Vec::new();
    for op in ops {
        match op {
            Op::Update { id, text } => {
                let Some((name, i)) = locate(&id) else { continue };
                let text = normalize(&text);
                let Some(slot) = out.get_mut(name).and_then(|l| l.get_mut(i)) else { continue };
                if text.is_empty() || *slot == text {
                    continue;
                }
                // 截断会留下半句话、丢掉原条目的信息：超长时整条放弃，原句保留
                let limit = ENTRY_CHARS.max(slot.chars().count());
                if text.chars().count() > limit {
                    changes.push(format!("未修改 {id}（{TOO_LONG}{limit} 字，原句保留）：{text}"));
                    continue;
                }
                changes.push(format!("修改 {id}：{slot} → {text}"));
                *slot = text;
            }
            Op::Remove { id } => {
                let Some((name, i)) = locate(&id) else { continue };
                if removed.len() < MAX_REMOVALS && out.get(name).is_some_and(|l| i < l.len()) && !removed.contains(&(name, i)) {
                    removed.push((name, i));
                }
            }
            Op::Add { target, text } => {
                let text = normalize(&text);
                if !TARGETS.iter().any(|(n, _)| *n == target) || text.is_empty() {
                    continue;
                }
                if text.chars().count() > ENTRY_CHARS {
                    changes.push(format!("未新增（{TOO_LONG}{ENTRY_CHARS} 字）：{text}"));
                    continue;
                }
                adds.push((target, text));
            }
        }
    }
    // 删除按下标从大到小进行，避免错位
    removed.sort_by_key(|r| std::cmp::Reverse(r.1));
    for (name, i) in removed {
        let list = out.get_mut(name).expect("目标已初始化");
        let old = list.remove(i);
        let prefix = TARGETS.iter().find(|(n, _)| *n == name).map_or('?', |t| t.1);
        changes.push(format!("删除 {prefix}{}：{old}", i + 1));
    }
    for (target, text) in adds {
        let list = out.get_mut(&target).expect("目标已校验");
        let total: usize = list.iter().map(|e| e.chars().count()).sum::<usize>() + text.chars().count();
        if list.contains(&text) {
            continue;
        }
        if total > MEMORY_FILE_LIMIT {
            changes.push(format!("未新增（{target} 已接近 {MEMORY_FILE_LIMIT} 字上限）：{text}"));
            continue;
        }
        let label = target_label(&target, user_name);
        changes.push(format!("新增（{label}）：{text}"));
        list.push(text);
    }
    // 修改使文件超限时，该文件整体保持原样，并撤掉它的变更说明
    for (name, prefix) in TARGETS {
        let label = target_label(name, user_name);
        let total: usize = out[name].iter().map(|e| e.chars().count()).sum();
        if total > MEMORY_FILE_LIMIT {
            out.insert(name.to_owned(), files.get(name).cloned().unwrap_or_default());
            let (edit, del, add) = (format!("修改 {prefix}"), format!("删除 {prefix}"), format!("（{label}）"));
            changes.retain(|c| !c.starts_with(&edit) && !c.starts_with(&del) && !c.contains(&add));
            changes.push(format!("{label} 整理后会超过 {MEMORY_FILE_LIMIT} 字，本次保持原样"));
        }
    }
    (out, changes)
}

/// 整理一批候选：第一阶段免费去重，有剩余时再调用一次低价模型。模型失败时保留候选，等下次再试。
/// 输入里带上今天的日期，供模型判断写明日期的条目是否已经过时。
pub async fn consolidate(
    provider: &dyn Provider,
    model: &str,
    effort: Effort,
    persona: &crate::Persona,
    files: &BTreeMap<String, Vec<String>>,
    cands: Vec<Candidate>,
    cancel: CancellationToken,
) -> Result<Outcome, lyrabot_llm::LlmError> {
    let (keep, mut processed) = prefilter(files, cands);
    if keep.is_empty() {
        return Ok(Outcome { files: files.clone(), changes: Vec::new(), processed });
    }
    let user_name = persona.user_name();
    let char_name = persona.name();
    let sys = PROMPT.replace("{{user}}", user_name).replace("{{char}}", char_name);
    let req = ChatRequest {
        model: model.to_owned(),
        system: vec![sys],
        messages: vec![Message::user(prompt_input(files, &keep, user_name, &persona.date_label(jiff::Timestamp::now().as_millisecond())))],
        tools: Vec::new(),
        effort: Some(effort),
        max_tokens: Some(4000),
        cache_key: None,
        strip_video: false,
    };
    let reply = provider.complete(req, cancel).await?.message.text();
    let Some(ops) = parse_ops(&reply) else {
        tracing::warn!("记忆整理输出不是合法 JSON，候选保留到下次");
        return Ok(Outcome { files: files.clone(), changes: Vec::new(), processed });
    };
    let (files, changes) = apply(files, ops, user_name);
    processed.extend(keep.iter().map(|c| c.id));
    Ok(Outcome { files, changes, processed })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(user: &[&str], memory: &[&str]) -> BTreeMap<String, Vec<String>> {
        BTreeMap::from([
            ("user".to_owned(), user.iter().map(|s| s.to_string()).collect()),
            ("memory".to_owned(), memory.iter().map(|s| s.to_string()).collect()),
        ])
    }

    fn cand(id: i64, target: &str, text: &str) -> Candidate {
        Candidate { id, target: target.into(), text: text.into(), basis: "stated".into() }
    }

    #[test]
    fn prefilter_drops_exact_duplicates() {
        let f = files(&["用户喜欢少糖奶茶。", "用户常用 C++"], &[]);
        let (keep, dropped) = prefilter(
            &f,
            vec![cand(1, "user", "用户喜欢少糖奶茶"), cand(2, "user", "用户养了一只猫"), cand(3, "user", "用户养了 一只猫！"), cand(4, "user", "用户常用 C#")],
        );
        assert_eq!(dropped, vec![1, 3]);
        assert_eq!(keep.iter().map(|c| c.id).collect::<Vec<_>>(), vec![2, 4], "C# 与 C++ 不是同一条");
    }

    #[test]
    fn apply_update_remove_add_with_limits() {
        let f = files(&["用户喜欢少糖奶茶", "用户在上海"], &["约好周日复盘"]);
        assert!(parse_ops(r#"[{"op":"add","target":"user","text":"甲"},{"op":"merge","id":"u1"}]"#).is_none(), "含无法解释的操作时整批无效");
        let ops = parse_ops(
            r#"[{"op":"update","id":"u1","text":"用户改喝无糖奶茶"},{"op":"remove","id":"u2"},
                {"op":"add","target":"user","text":"用户搬到了杭州"},{"op":"add","target":"other","text":"无效"},
                {"op":"update","id":"u9","text":"越界"},{"op":"remove","id":"x1"}]"#,
        )
        .unwrap();
        let (out, changes) = apply(&f, ops, "用户");
        assert_eq!(out["user"], vec!["用户改喝无糖奶茶", "用户搬到了杭州"]);
        assert_eq!(out["memory"], vec!["约好周日复盘"], "无关文件不变");
        assert_eq!(changes, vec!["修改 u1：用户喜欢少糖奶茶 → 用户改喝无糖奶茶", "删除 u2：用户在上海", "新增（关于用户）：用户搬到了杭州"]);
    }

    #[test]
    fn removals_are_capped_and_limit_is_kept() {
        let f = files(&["一一一一", "二二二二", "三三三三", "四四四四", "五五五五"], &[]);
        let ops = (1..=5).map(|i| Op::Remove { id: format!("u{i}") }).collect();
        let (out, _) = apply(&f, ops, "用户");
        assert_eq!(out["user"].len(), 2, "单次最多删除 3 条");
        let full = files(&[&"满".repeat(MEMORY_FILE_LIMIT - 2)], &[]);
        let (out, changes) = apply(&full, vec![Op::Add { target: "user".into(), text: "再加一条新内容".into() }], "用户");
        assert_eq!(out["user"].len(), 1);
        assert!(changes[0].starts_with("未新增"));
        // 修改让 user 超限：user 回滚且其修改说明撤掉，memory 的新增照常保留
        let near = files(&[&"满".repeat(MEMORY_FILE_LIMIT - 30), "短条目"], &[]);
        let (out, changes) = apply(
            &near,
            vec![
                Op::Update { id: "u2".into(), text: "改".repeat(70) },
                Op::Add { target: "memory".into(), text: "约好周日复盘".into() },
            ],
            "用户",
        );
        assert_eq!(out["user"], near["user"]);
        assert_eq!(out["memory"], vec!["约好周日复盘"]);
        assert!(!changes.iter().any(|c| c.starts_with("修改 u2")), "{changes:?}");
        assert!(changes.iter().any(|c| c.contains("（约定、没做完的事与重要时刻）")));
    }

    /// 回归（2026-12-06 线上事故）：合并后的句子超过单条上限时，曾被硬截成半句、丢掉原条目后半段。
    #[test]
    fn overlong_update_keeps_original_instead_of_truncating() {
        let long_old = "抖音发布流程：封面先看效果、生成预览核对（实时预览仅15分钟有效、无法截图转发），用户发送「确认发布+计划ID」口令才算同意正式发布；发布成功后程序自动收尾，不需要再派专员清理";
        assert!(long_old.chars().count() > ENTRY_CHARS, "原条目本来就比单条上限长（人工写入）");
        let f = files(&["短条目"], &[long_old]);
        let merged = format!("{long_old}，过期需重新 prepare→stage");
        let (out, changes) = apply(&f, vec![Op::Update { id: "m1".into(), text: merged.clone() }], "用户");
        assert_eq!(out["memory"], vec![long_old], "原句完整保留，不出现半句话");
        assert_eq!(changes.len(), 1);
        assert!(changes[0].starts_with("未修改 m1") && changes[0].contains(&merged), "{changes:?}");

        // 边界：改写后与原条目等长（超过 ENTRY_CHARS）可以写入，更长一个字就放弃
        let same_len: String = long_old.chars().rev().collect();
        let (out, _) = apply(&f, vec![Op::Update { id: "m1".into(), text: same_len.clone() }], "用户");
        assert_eq!(out["memory"], vec![same_len]);

        // 边界：普通条目以 ENTRY_CHARS 为上限，恰好等于上限可写，多一个字放弃
        let at_limit = "字".repeat(ENTRY_CHARS);
        let (out, _) = apply(&f, vec![Op::Update { id: "u1".into(), text: at_limit.clone() }], "用户");
        assert_eq!(out["user"], vec![at_limit.clone()]);
        let (out, changes) = apply(&f, vec![Op::Update { id: "u1".into(), text: format!("{at_limit}多") }], "用户");
        assert_eq!(out["user"], vec!["短条目"]);
        assert!(changes[0].starts_with("未修改 u1"));
    }

    #[test]
    fn overlong_add_is_skipped_whole() {
        let f = files(&[], &[]);
        let at_limit = "字".repeat(ENTRY_CHARS);
        let ops = vec![
            Op::Add { target: "user".into(), text: at_limit.clone() },
            Op::Add { target: "memory".into(), text: "长".repeat(ENTRY_CHARS + 1) },
        ];
        let (out, changes) = apply(&f, ops, "用户");
        assert_eq!(out["user"], vec![at_limit]);
        assert!(out["memory"].is_empty(), "超长新增整条放弃，不截断写入");
        assert!(changes.iter().any(|c| c.starts_with("未新增") && c.contains(TOO_LONG)), "{changes:?}");
        // 规范化：首尾空白去掉、独立 § 行不会变成新的分隔符
        let (out, _) = apply(&f, vec![Op::Add { target: "user".into(), text: "  甲\n§\n乙  ".into() }], "用户");
        assert_eq!(out["user"], vec!["甲；乙"]);
        // 空文本与原样修改不产生变更
        let g = files(&["原句"], &[]);
        let (out, changes) = apply(&g, vec![Op::Update { id: "u1".into(), text: "   ".into() }, Op::Update { id: "u1".into(), text: "原句".into() }], "用户");
        assert_eq!((out["user"].clone(), changes.len()), (vec!["原句".to_owned()], 0));
    }

    #[test]
    fn prompt_input_carries_date_and_numbering() {
        let f = files(&["用户在杭州"], &[]);
        let s = prompt_input(&f, &[cand(7, "memory", "约好周末去爬山")], "阿明", "2026-12-07");
        assert!(s.starts_with("【今天】2026-12-07\n"), "{s}");
        assert!(s.contains("【现有记忆：关于阿明（user）】\nu1 用户在杭州\n"));
        assert!(s.contains("【现有记忆：约定、没做完的事与重要时刻（memory）】\n（空）\n"));
        assert!(s.ends_with("【新候选】\n- target=memory basis=stated 约好周末去爬山\n"), "{s}");
    }

    #[test]
    fn entries_roundtrip() {
        let list = entries("甲\n§\n乙\n§\n\n");
        assert_eq!(list, vec!["甲", "乙"]);
        assert_eq!(render(&list), "甲\n§\n乙\n");
        assert_eq!(render(&[]), "");
        assert!(parse_ops("不是 JSON").is_none());
    }
}
