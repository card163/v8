//! AI 助手的会话记录：每段对话一个 JSON 文件，按服务器分目录，放在客户端配置目录下的
//! `assistant/` 里。图片预览不落盘，只记录附件名称。

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

/// 恢复会话时发给 agent 的历史上限（字符数），超出时保留最近的部分
const RESUME_LIMIT: usize = 16_000;
const TITLE_CHARS: usize = 40;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Saved {
    User(String),
    Agent(String),
    Thought(String),
    Tool {
        id: String,
        title: String,
        kind: String,
        status: String,
    },
    Plan(Vec<(String, String)>),
    Operation {
        summary: String,
        outcome: String,
    },
    Note(String),
    Attachments(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub id: String,
    pub title: String,
    /// 对话所用的 agent
    pub agent: Option<String>,
    pub created: u64,
    pub updated: u64,
    pub items: Vec<Saved>,
}

/// 列表里显示的摘要
#[derive(Debug, Clone, PartialEq)]
pub struct Meta {
    pub id: String,
    pub title: String,
    pub updated: u64,
    /// 用户发出的消息数
    pub turns: usize,
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// 新对话的编号：毫秒时间戳，按文件名排序即按时间排序
pub fn new_id() -> String {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    format!("{ms:015}")
}

/// 第一条用户消息的开头作为标题
pub fn title_of(items: &[Saved]) -> String {
    let first = items.iter().find_map(|i| match i {
        Saved::User(t) => Some(t.as_str()),
        _ => None,
    });
    let text = first
        .unwrap_or_default()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let mut title: String = text.chars().take(TITLE_CHARS).collect();
    if text.chars().count() > TITLE_CHARS {
        title.push('…');
    }
    title
}

fn dir(server: &str) -> Option<PathBuf> {
    let key: String = server
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '@') {
                c
            } else {
                '_'
            }
        })
        .collect();
    Some(
        crate::profiles::config_dir()
            .ok()?
            .join("assistant")
            .join(key),
    )
}

fn file(server: &str, id: &str) -> Option<PathBuf> {
    // 编号只会是数字；拒绝其他内容，避免被拼出目录之外的路径
    id.bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| dir(server).map(|d| d.join(format!("{id}.json"))))
        .flatten()
}

pub fn save(server: &str, record: &Record) -> std::io::Result<()> {
    let invalid = || std::io::Error::other("invalid history path");
    let path = file(server, &record.id).ok_or_else(invalid)?;
    std::fs::create_dir_all(path.parent().ok_or_else(invalid)?)?;
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_vec(record)?)?;
    std::fs::rename(tmp, path)
}

pub fn load(server: &str, id: &str) -> Option<Record> {
    let data = std::fs::read(file(server, id)?).ok()?;
    serde_json::from_slice(&data).ok()
}

pub fn delete(server: &str, id: &str) {
    if let Some(path) = file(server, id) {
        let _ = std::fs::remove_file(path);
    }
}

/// 这台服务器上的全部会话，最近更新的在前
pub fn list(server: &str) -> Vec<Meta> {
    let Some(dir) = dir(server) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut metas: Vec<Meta> = entries
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| {
            let record: Record = serde_json::from_slice(&std::fs::read(e.path()).ok()?).ok()?;
            Some(Meta {
                turns: record
                    .items
                    .iter()
                    .filter(|i| matches!(i, Saved::User(_)))
                    .count(),
                id: record.id,
                title: record.title,
                updated: record.updated,
            })
        })
        .collect();
    metas.sort_by(|a, b| b.updated.cmp(&a.updated).then(b.id.cmp(&a.id)));
    metas
}

/// 把之前的对话整理成文字，随恢复后的第一条消息交给 agent，让它接着聊
pub fn transcript(items: &[Saved]) -> String {
    let mut lines: Vec<String> = Vec::new();
    for item in items {
        match item {
            Saved::User(t) => lines.push(format!("User: {t}")),
            Saved::Agent(t) => lines.push(format!("Assistant: {t}")),
            Saved::Operation { summary, outcome } => {
                lines.push(format!("[ran on server] {summary} -> {outcome}"))
            }
            Saved::Attachments(names) => {
                lines.push(format!("[user attached] {}", names.join(", ")))
            }
            _ => {}
        }
    }
    // 从后往前取，直到达到上限
    let mut kept: Vec<&String> = Vec::new();
    let mut size = 0;
    for line in lines.iter().rev() {
        size += line.chars().count() + 1;
        if size > RESUME_LIMIT && !kept.is_empty() {
            break;
        }
        kept.push(line);
    }
    kept.reverse();
    kept.iter()
        .map(|s| s.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// 把时间戳转成 (月, 日)，UTC
pub fn month_day(ts: u64) -> (u32, u32) {
    // Howard Hinnant 的 civil_from_days
    let z = (ts / 86_400) as i64 + 719_468;
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_is_first_user_message_trimmed() {
        let items = vec![
            Saved::Note("x".into()),
            Saved::User("  检查\n磁盘  ".into()),
        ];
        assert_eq!(title_of(&items), "检查 磁盘");
        let long = vec![Saved::User("a".repeat(100))];
        assert_eq!(title_of(&long).chars().count(), TITLE_CHARS + 1);
    }

    #[test]
    fn transcript_keeps_the_tail_when_too_long() {
        let items: Vec<Saved> = (0..2000)
            .flat_map(|i| {
                [
                    Saved::User(format!("question {i}")),
                    Saved::Agent("a".repeat(50)),
                ]
            })
            .collect();
        let text = transcript(&items);
        assert!(text.chars().count() <= RESUME_LIMIT + 100);
        assert!(text.contains("question 1999"));
        assert!(!text.contains("question 0\n"));
    }

    #[test]
    fn ids_must_be_digits() {
        assert!(file("srv", "../etc").is_none());
        assert!(file("srv", "000123").is_some());
    }

    #[test]
    fn month_day_matches_known_dates() {
        // 2026-12-04 00:00:00 UTC
        assert_eq!(month_day(1_796_342_400), (12, 4));
        assert_eq!(month_day(0), (1, 1));
        // 2024-02-29
        assert_eq!(month_day(1_709_164_800), (2, 29));
    }
}
