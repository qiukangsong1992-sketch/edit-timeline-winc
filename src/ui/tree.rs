use super::{brief, button, muted, row};
use crate::{
    capture::digest,
    history::{self, Change, Turn},
};
use anyhow::{Context, Result};
use chrono::{DateTime, Local};
use imara_diff::{diff, intern::InternedInput, sink::Counter, Algorithm};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::collections::HashMap;

const INITIAL: usize = 100;
const BATCH: usize = 50;
// 每个独立的回合行包含树、横排和恢复按钮。更早的折叠行共用原生树，
// 只在展开后显示完整操作，追加时不移除上方的行。
const RICH_TURNS: usize = 300;
const FILES_PER_TURN: usize = 15;

pub(super) struct Window {
    pub start: usize,
    pub len: usize,
    pub more: bool,
    pub append: bool,
}

impl Default for Window {
    fn default() -> Self {
        Self {
            start: 0,
            len: INITIAL,
            more: false,
            append: false,
        }
    }
}

impl Window {
    // 同时受 Winc 页面节点、树项和消息大小的约束。达到安全上限后
    // 由用户主动切换历史范围，滚动过程中不替换已读内容。
    pub fn older(&mut self, capacity: usize) {
        if self.len < capacity {
            self.len += BATCH;
            self.append = true;
        } else {
            self.start += capacity;
            self.len = INITIAL;
        }
    }

    pub fn newer(&mut self, capacity: usize) {
        self.start = self.start.saturating_sub(capacity);
        self.len = INITIAL;
    }
}

fn push_archive(rows: &mut Vec<Value>, items: &mut Vec<Value>) {
    if let Some(first) = items.first() {
        let id = format!("row:archive:{}", first["id"].as_str().unwrap());
        rows.push(json!({"type":"tree","id":id,"items":std::mem::take(items)}));
    }
}

#[derive(Default)]
pub(super) struct Tree {
    pub window: Window,
    pub selected: String,
    pub confirming: Option<String>,
    pub expanded: HashMap<String, bool>,
    // 不同回合可以同时展开，文件翻页互不影响。
    file_offsets: HashMap<String, usize>,
    file_step: usize,
    targets: HashMap<String, Target>,
    // 只缓存可见行的统计结果，不保存解压后的正文。任一快照变化都会产生新的键。
    counts: HashMap<(Option<String>, Option<String>), String>,
}

pub(super) struct Target {
    pub turn: String,
    pub file: Option<String>,
}

fn summary(prompt: &str) -> String {
    // 粘贴设计稿时，链接可能比实际任务长很多。只精简行标题，搜索仍使用原文。
    let words = prompt
        .split_whitespace()
        .filter(|word| !word.starts_with("https://") && !word.starts_with("http://"))
        .collect::<Vec<_>>();
    if !words.is_empty() {
        return brief(&words.join(" "), 100);
    }
    if prompt.trim().is_empty() {
        "未捕获提示词".into()
    } else if prompt.contains("figma.com/") {
        "Figma 设计稿".into()
    } else {
        "链接".into()
    }
}

fn parts(path: &str) -> (&str, &str) {
    path.rsplit_once(['/', '\\']).unwrap_or(("", path))
}

// Winc 按快照栏标题识别语言，超过 80 字符会截掉末尾。优先保留文件扩展名。
pub(super) fn diff_name(path: &str) -> String {
    let name = parts(path).1;
    if let Some((start, _)) = name.char_indices().rev().nth(59) {
        if start > 0 {
            return format!("…{}", &name[start..]);
        }
    }
    name.to_owned()
}

// Winc 0.4 的树项没有行内操作槽。文件名沿用原生树项，按钮放在同一横排。
fn action(id: &str, icon: &str, text: &str, tooltip: &str) -> Value {
    json!({
        "type":"button", "id":id, "icon":icon, "text":text,
        "tooltip":tooltip, "compact":true, "subtle":true
    })
}

fn confirmation(id: &str, message: &str, label: &str) -> Value {
    json!({
        "type":"box", "style":"surface", "gap":6,
        "children":[
            muted(message),
            muted("请先保存编辑器里的修改。磁盘内容已变化的文件会跳过。"),
            row(vec![button("cancel", "取消"), button(&format!("yes:{id}"), label)])
        ]
    })
}

fn line_counts(before: &str, after: &str) -> String {
    if before.is_empty() && after.is_empty() {
        return "0".into();
    }
    if before.is_empty() {
        return format!("+{}", after.lines().count());
    }
    if after.is_empty() {
        return format!("-{}", before.lines().count());
    }

    // 比较回合首尾的行内容，同一行多次修改只计一次，忽略 CRLF 和 LF 的差异。
    let input = InternedInput::new(before, after);
    let stats = diff(Algorithm::Histogram, &input, Counter::default());
    match (stats.insertions, stats.removals) {
        (0, 0) => "0".into(),
        (n, 0) => format!("+{n}"),
        (0, n) => format!("-{n}"),
        (added, deleted) => format!("+{added} -{deleted}"),
    }
}

// Winc 的普通链接不能分色，富文本会与文件名平分宽度。
// 用定宽数字按位数排版，整块数字仍能点击查看差异。
fn count_label(id: &str, counts: &str) -> Value {
    let mut x = 1;
    let mut text = String::new();
    // counts 只来自 line_counts 或快照缺失标记，不拼入文件名等外部内容。
    for part in counts.split_whitespace() {
        let color = match part.as_bytes()[0] {
            b'+' => "#52BC77",
            b'-' => "#F16C70",
            _ => "#9299A6",
        };
        if !text.is_empty() {
            x += 4;
        }
        text.push_str(&format!(
            r#"<text x="{x}" y="14" fill="{color}">{part}</text>"#
        ));
        x += part.chars().count() * 7;
    }
    let width = (x + 1).max(14);
    let source = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="20" viewBox="0 0 {width} 20">
            <g font-family="Consolas, monospace" font-size="12" font-weight="600">{text}</g>
        </svg>"#
    );
    json!({
        "type":"svg", "source":source, "width":width, "height":20, "alt":counts,
        "hotspots":[{
            "id":format!("diff:{id}"), "x":0, "y":0, "w":width, "h":20,
            "tooltip":format!("查看差异 · {counts}")
        }]
    })
}

impl Tree {
    fn stats(&mut self, db: &Connection, change: &Change) -> Result<String> {
        let key = (change.before.clone(), change.after.clone());
        if let Some(value) = self.counts.get(&key) {
            return Ok(value.clone());
        }
        let before = history::text(db, &change.before)?;
        let after = history::text(db, &change.after)?;
        let value = line_counts(&before, &after);
        if self.counts.len() >= 2 * RICH_TURNS {
            self.counts.clear();
        }
        self.counts.insert(key, value.clone());
        Ok(value)
    }

    pub fn target(&self, id: &str) -> Option<&Target> {
        self.targets.get(id)
    }

    fn entry(&self, id: &str, mut item: Value) -> Value {
        item["id"] = json!(id);
        json!({
            "type":"tree", "id":format!("row:{id}"),
            "selected":(self.selected == id).then_some(id), "items":[item]
        })
    }

    pub fn switch_files(&mut self, item: &str) {
        if let Some(turn) = item.strip_prefix("later:") {
            *self.file_offsets.entry(turn.into()).or_default() += self.file_step;
        } else if let Some(turn) = item.strip_prefix("earlier:") {
            let offset = self.file_offsets.entry(turn.into()).or_default();
            *offset = offset.saturating_sub(self.file_step);
        }
    }

    fn files(&mut self, db: &Connection, turn: &Turn) -> Vec<Value> {
        let offset = self.file_offsets.entry(turn.id.clone()).or_default();
        if *offset >= turn.files.len() {
            *offset = 0;
        }
        let offset = *offset;
        let mut items = vec![];
        if offset > 0 {
            items.push(button(&format!("earlier:{}", turn.id), "上一组文件"));
        }
        for (path, change) in turn.files.iter().skip(offset).take(self.file_step) {
            let (dir, name) = parts(path);
            let (mark, label) = if change.before.is_none() {
                ("added", "新增")
            } else if change.after.is_none() {
                ("deleted", "删除")
            } else {
                ("modified", "修改")
            };
            // 同一回合可能持续新增文件，不能用会随排序变化的行号定位差异和恢复目标。
            let id = digest(format!("{}\0{path}", turn.id).as_bytes());
            let file = self.entry(
                &id,
                json!({
                    "file":name, "text":name, "detail":brief(dir, 64),
                    "mark":mark, "tooltip":format!("{label} · {}", brief(path, 490))
                }),
            );
            // 其他窗口清空历史时，缺失的快照只影响当前行。
            let counts = self.stats(db, change).unwrap_or_else(|_| "—".into());
            let stats = count_label(&id, &counts);
            let restore = action(
                &format!("restore:{id}"),
                "winc:restart",
                "撤销此文件的修改",
                &format!("仅撤销此文件的修改 · {path}"),
            );
            items.push(json!({
                "type":"box", "direction":"row", "align":"center", "gap":2, "children":[file, stats, restore]
            }));
            if self.confirming.as_deref() == Some(&id) {
                let message = match mark {
                    "added" => format!("撤销新增会删除文件 {path}。"),
                    "deleted" => format!("重新创建已删除的文件 {path}？"),
                    _ => format!("仅将 {path} 恢复到本回合修改前？"),
                };
                items.push(confirmation(&id, &message, "确认撤销"));
            }
            self.targets.insert(
                id,
                Target {
                    turn: turn.id.clone(),
                    file: Some(path.clone()),
                },
            );
        }
        if offset + self.file_step < turn.files.len() {
            items.push(button(&format!("later:{}", turn.id), "下一组文件"));
        }
        items
    }

    pub fn render(&mut self, db: &Connection, turns: &[&Turn]) -> Result<Value> {
        self.targets.clear();
        let today = Local::now().date_naive();
        let mut dated = Vec::new();
        for turn in turns {
            let stamp = DateTime::from_timestamp_millis(turn.time)
                .context("时间无效")?
                .with_timezone(&Local);
            dated.push((stamp, *turn));
        }

        // 即使同时展开数百个回合，也不能超过 Winc 的 4096 个节点。
        // 只在展开很多回合时减小每组文件数，已展开的回合不强制收起。
        let open_count = turns
            .iter()
            .filter(|turn| {
                self.expanded
                    .get(&format!("open:{}", turn.id))
                    .copied()
                    .unwrap_or(self.window.start == 0 && turn.id == turns[0].id)
            })
            .count();
        self.file_step = FILES_PER_TURN.min(RICH_TURNS / open_count.max(1)).max(1);

        let mut rows = vec![];
        let mut archive = Vec::new();
        let mut index = 0;
        for group in dated.chunk_by(|a, b| a.0.date_naive() == b.0.date_naive()) {
            let date = group[0].0.date_naive();
            let label = if date == today {
                "今天".to_owned()
            } else if Some(date) == today.pred_opt() {
                "昨天".to_owned()
            } else {
                date.to_string()
            };
            let day = format!("day:{date}");
            let expanded = self.expanded.get(&day).copied().unwrap_or(true);
            rows.push(self.entry(
                &day,
                json!({
                    "text":label, "icon":"winc:history", "count":group.len(),
                    "expandable":true, "expanded":expanded
                }),
            ));
            if !expanded {
                continue;
            }

            for (stamp, turn) in group {
                index += 1;
                let id = format!("open:{}", turn.id);
                let expanded = self
                    .expanded
                    .get(&id)
                    .copied()
                    .unwrap_or(self.window.start == 0 && turn.id == turns[0].id);
                let count = turn.files.len();
                let title = summary(&turn.prompt);
                if index > RICH_TURNS && !expanded {
                    archive.push(json!({
                        "id":id, "icon":"winc:generate", "expandable":true,
                        "text":format!("{}  {title}",stamp.format("%H:%M")),
                        "count":count, "expanded":false
                    }));
                    continue;
                }
                push_archive(&mut rows, &mut archive);
                let heading = self.entry(
                    &id,
                    json!({
                        "icon":"winc:generate", "expandable":true, "expanded":expanded,
                        "text":format!("{}  {title}",stamp.format("%H:%M")),
                        "tooltip":format!("{} · {count} 个文件\n{}",stamp.format("%H:%M:%S"),
                            brief(&turn.prompt, 470)), "count":count
                    }),
                );
                let restore = action(
                    &format!("restore:{id}"),
                    "winc:layers",
                    "恢复本回合",
                    &format!("恢复本回合全部 {count} 个文件"),
                );
                rows.push(json!({
                    "type":"box", "direction":"row", "gap":2, "children":[heading, restore]
                }));
                if self.confirming.as_deref() == Some(&id) {
                    let message =
                        format!("恢复本回合全部 {count} 个文件？本回合新增的文件会被删除。");
                    rows.push(confirmation(&id, &message, "恢复全部"));
                }
                self.targets.insert(
                    id,
                    Target {
                        turn: turn.id.clone(),
                        file: None,
                    },
                );
                if expanded {
                    rows.push(json!({
                        "type":"box", "gap":0, "children":self.files(db, turn)
                    }));
                }
            }
            push_archive(&mut rows, &mut archive);
        }
        Ok(json!({"type":"box", "gap":0, "children":rows}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collapsed_turns_skip_stats_and_keep_their_own_state() {
        let db = Connection::open_in_memory().unwrap();
        let mut tree = Tree::default();
        let records: Vec<_> = (0..RICH_TURNS)
            .map(|n| Turn {
                id: format!("{n:064}"),
                time: Local::now().timestamp_millis(),
                prompt: "测试".repeat(256),
                files: (0..15)
                    .map(|i| {
                        (
                            format!("src/{n}/{i}.js"),
                            Change {
                                before: None,
                                after: None,
                            },
                        )
                    })
                    .collect(),
            })
            .collect();
        let turns: Vec<_> = records.iter().collect();
        tree.expanded.insert(format!("open:{}", turns[0].id), false);
        tree.render(&db, &turns).unwrap();
        assert!(tree.counts.is_empty());
        assert_eq!(tree.targets.len(), RICH_TURNS);
        for turn in &turns {
            tree.expanded.insert(format!("open:{}", turn.id), true);
        }
        let rows = tree.render(&db, &turns).unwrap();
        assert_eq!(tree.counts.len(), 1);
        assert_eq!(tree.targets.len(), 2 * RICH_TURNS);
        assert!(rows.to_string().contains("下一组文件"));
        assert!(serde_json::to_vec(&rows).unwrap().len() < 4 * 1024 * 1024);
    }

    #[test]
    fn compact_counts_color_each_sign_and_keep_one_click_target() {
        for (counts, width) in [
            ("+13 -7", 41),
            ("+1 -1", 34),
            ("+76", 23),
            ("-60", 23),
            ("0", 14),
            ("—", 14),
        ] {
            let node = count_label("file", counts);
            assert_eq!(node["alt"], counts);
            assert_eq!(node["width"], width);
            let svg = node["source"].as_str().unwrap();
            assert!(svg.contains(r#"font-size="12""#));
            assert_eq!(svg.contains(r##"fill="#52BC77">+"##), counts.contains('+'));
            assert_eq!(svg.contains(r##"fill="#F16C70">-"##), counts.contains('-'));
            let hit = &node["hotspots"][0];
            assert_eq!(hit["id"], "diff:file");
            assert_eq!(hit["w"], node["width"]);
            assert_eq!(hit["h"], node["height"]);
        }
    }

    #[test]
    fn counts_match_final_lines() {
        assert_eq!(line_counts("", ""), "0");
        assert_eq!(line_counts("", "一\n二\n"), "+2");
        assert_eq!(line_counts("一\n二", ""), "-2");
        assert_eq!(line_counts("a\r\nb\r\n", "a\nb\n"), "0");
        assert_eq!(line_counts("a\nb", "a\nc\nd"), "+2 -1");
        assert_eq!(line_counts("a\nb", "a\nx\nb"), "+1");
        assert_eq!(line_counts("a\nx\nb", "a\nb"), "-1");
    }

    #[test]
    fn prompt_and_diff_titles() {
        assert_eq!(summary("https://figma.com/abc\n开发注册页"), "开发注册页");
        assert_eq!(summary("https://figma.com/abc"), "Figma 设计稿");
        assert_eq!(diff_name("src\\api\\douyin-system.js"), "douyin-system.js");
        let name = diff_name(&format!("src/{}.vue", "组件".repeat(80)));
        assert!(name.ends_with(".vue"));
        assert!(format!("12-29 15:14:14 · {name}").chars().count() <= 80);
    }

    #[test]
    fn inline_confirmation_tracks_visible_file_and_change_kind() {
        let mut turn = Turn {
            id: "t".into(),
            time: Local::now().timestamp_millis(),
            prompt: "测试".into(),
            files: [(
                "src/a.js".into(),
                Change {
                    before: None,
                    after: Some("v1".into()),
                },
            )]
            .into_iter()
            .collect(),
        };
        let db = Connection::open_in_memory().unwrap();
        let mut tree = Tree::default();
        let key = digest(b"t\0src/a.js");
        tree.confirming = Some(key.clone());
        let added = tree.render(&db, &[&turn]).unwrap();
        let rows = &added["children"][2]["children"];
        assert_eq!(rows[0]["children"][2]["id"], format!("restore:{key}"));
        assert!(rows[1].to_string().contains("删除文件 src/a.js"));

        turn.files.insert(
            "src/a.js".into(),
            Change {
                before: Some("v1".into()),
                after: None,
            },
        );
        let deleted = tree.render(&db, &[&turn]).unwrap();
        assert!(deleted
            .to_string()
            .contains("重新创建已删除的文件 src/a.js"));

        tree.expanded.insert("open:t".into(), false);
        let folded = tree.render(&db, &[&turn]).unwrap();
        assert!(!folded.to_string().contains("src/a.js"));
        assert!(tree.target(&key).is_none());
        assert!(tree.target("open:t").is_some());
    }

    #[test]
    fn file_identity_survives_reordering_and_paging() {
        let added = Change {
            before: None,
            after: Some("v1".into()),
        };
        let mut turn = Turn {
            id: "abc".into(),
            time: Local::now().timestamp_millis(),
            prompt: "测试".into(),
            files: (1..=16)
                .map(|i| (format!("src/{i:02}.js"), added.clone()))
                .collect(),
        };
        let db = Connection::open_in_memory().unwrap();
        let mut tree = Tree::default();
        let first = tree.render(&db, &[&turn]).unwrap();
        let row = &first["children"][2]["children"][0]["children"][0]["items"][0];
        assert_eq!(row["mark"], "added");
        assert_eq!(row["detail"], "src");
        let key = row["id"].as_str().unwrap();
        turn.files.insert("src/00.js".into(), added);
        tree.render(&db, &[&turn]).unwrap();
        assert_eq!(tree.target(key).unwrap().file.as_deref(), Some("src/01.js"));
        tree.switch_files("later:abc");
        let next = tree.render(&db, &[&turn]).unwrap();
        assert!(tree.target(key).is_none());
        assert!(next.to_string().contains("16.js"));
        tree.switch_files("earlier:abc");
        assert_eq!(
            tree.render(&db, &[&turn]).unwrap()["children"][2]["children"][0]["children"][0]
                ["items"][0]["text"],
            "00.js"
        );
    }
}
