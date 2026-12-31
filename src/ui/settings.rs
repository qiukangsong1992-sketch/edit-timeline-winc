use super::{button, muted, row, Project};
use crate::retention::{Limits, Scope};
use anyhow::{Context, Result};
use serde_json::{json, Value};

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Confirmation {
    Clear(Scope),
    RemoveHooks,
}

pub(super) struct Settings {
    days: String,
    turns: String,
    saved: Option<Limits>,
    note: String,
    pub confirm: Option<Confirmation>,
}

impl Settings {
    pub fn open() -> Result<Self> {
        let base = crate::data_dir()?;
        // 设置文件损坏时允许重新填写，不用较短的默认值覆盖已有保留规则。
        let (saved, note) = match Limits::load(&base) {
            Ok(limits) => (Some(limits), String::new()),
            Err(e) => (None, e.to_string()),
        };
        let limits = saved.unwrap_or_default();
        Ok(Self {
            days: limits.days.to_string(),
            turns: limits.turns.to_string(),
            saved,
            note,
            confirm: None,
        })
    }

    pub fn refresh(&mut self) -> Result<()> {
        self.confirm = None;
        // 其他窗口保存时，同步未编辑的表单，保留正在输入的内容。
        if self.saved.is_some_and(|limits| {
            self.days == limits.days.to_string() && self.turns == limits.turns.to_string()
        }) {
            *self = Self::open()?;
        }
        Ok(())
    }

    pub fn edit(&mut self, id: &str, value: &str) {
        self.confirm = None;
        self.note.clear();
        match id {
            "days" => self.days = value.into(),
            "turns" => self.turns = value.into(),
            _ => {}
        }
    }

    pub fn save(&mut self) -> Result<()> {
        let limits = Limits {
            days: self.days.trim().parse().context("保留天数请输入正整数")?,
            turns: self.turns.trim().parse().context("回合上限请输入正整数")?,
        }
        .validate()?;
        limits.save(&crate::data_dir()?)?;
        self.days = limits.days.to_string();
        self.turns = limits.turns.to_string();
        self.saved = Some(limits);
        self.note = "已保存，适用于所有项目".into();
        Ok(())
    }

    pub fn render(
        &self,
        project: &Project,
        notice: Value,
        count: usize,
        controls: Vec<Value>,
        busy: bool,
    ) -> Vec<Value> {
        let header = json!({
            "type":"box","gap":6,"children":[{
                "type":"button", "id":"settings", "icon":"winc:history",
                "text":"返回时间线", "tooltip":format!("收起设置 · {count} 条记录")
            },notice]
        });
        let mut capture = vec![json!({"type":"heading","text":"采集范围"})];
        capture.extend(controls);
        capture.push(muted(
            "启用 MCP 会更新 config.toml 和 hooks.json。全局采集包括未在 Winc 打开的项目，退出 Winc 后停止。",
        ));

        // 每个输入框用独立容器占一列，窄侧栏由 Winc 自动换行。
        let number = |id: &str, label: &str, value: &str| {
            json!({
                "type":"box", "gap":4, "children":[
                    muted(label),
                    {"type":"input", "kind":"int", "id":id, "value":value, "tooltip":label}
                ]
            })
        };
        let mut retention = vec![
            json!({"type":"heading","text":"快照保留"}),
            row(vec![
                number("days", "保留天数", &self.days),
                number("turns", "每项目回合上限", &self.turns),
            ]),
            muted("所有项目通用。下次采集或恢复时，超过任一上限的旧记录会被清理。"),
        ];
        let mut actions =
            vec![json!({"type":"button","id":"save-limits","text":"保存规则","primary":true})];
        if !self.note.is_empty() {
            actions.push(muted(&self.note));
        }
        retention.push(row(actions));

        let mut cleanup = vec![json!({"type":"heading","text":"清理快照"})];
        if busy {
            cleanup.push(muted("正在清理快照并回收磁盘空间…"));
        } else if let Some(Confirmation::Clear(scope)) = self.confirm {
            let (target, id) = match scope {
                Scope::Current => {
                    let name = project
                        .root
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy();
                    (format!("当前项目「{name}」"), "confirm-current")
                }
                Scope::All => (
                    "所有项目（含已关闭和已排除的项目）".to_owned(),
                    "confirm-all",
                ),
            };
            cleanup.push(json!({
                "type":"text","tone":"warning",
                "text":format!("清空{target}的提示词、快照和恢复记录？包含旧版长期保留的记录。保留项目文件和采集设置，清空后无法撤销。")
            }));
            cleanup.push(row(vec![
                button("cancel-clear", "取消"),
                button(id, "确认清空"),
            ]));
        } else {
            let bytes: u64 = ["history.sqlite", "history.sqlite-wal"]
                .iter()
                .filter_map(|name| project.dir.join(name).metadata().ok())
                .map(|meta| meta.len())
                .sum();
            let size = if bytes < 1024 * 1024 {
                format!("{} KiB", bytes.div_ceil(1024))
            } else {
                format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
            };
            cleanup.push(muted(&format!(
                "本项目 · {count} 条记录 · 数据库占用 {size}"
            )));
            cleanup.push(row(vec![
                button("clear-current", "清空当前项目"),
                button("clear-all", "清空所有项目"),
            ]));
        }
        let section = |children: Vec<Value>| json!({"type":"box","gap":7,"children":children});
        vec![
            header,
            json!({"type":"separator"}),
            section(capture),
            json!({"type":"separator"}),
            section(retention),
            json!({"type":"separator"}),
            section(cleanup),
        ]
    }
}
