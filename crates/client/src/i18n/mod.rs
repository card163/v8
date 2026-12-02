//! 界面多语言。源文案为简体中文，其他语言按原文查表，缺失时显示原文。
//!
//! 固定文案用 [`tr`]，带参数的用 [`crate::tf!`]：占位符 `{}` 按顺序填入，
//! 译文语序不同时可写 `{0}`、`{1}`。服务端返回的提示信息不在翻译范围内。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::LazyLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    Hans,
    Hant,
    En,
    Ja,
    Ko,
}

impl Lang {
    pub const ALL: [Lang; 5] = [Lang::Hans, Lang::Hant, Lang::En, Lang::Ja, Lang::Ko];

    /// 语言自身的名称
    pub fn name(self) -> &'static str {
        match self {
            Lang::Hans => "简体中文",
            Lang::Hant => "繁體中文",
            Lang::En => "English",
            Lang::Ja => "日本語",
            Lang::Ko => "한국어",
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Lang::Hans => "zh-CN",
            Lang::Hant => "zh-TW",
            Lang::En => "en",
            Lang::Ja => "ja",
            Lang::Ko => "ko",
        }
    }

    pub fn from_code(code: &str) -> Option<Lang> {
        Lang::ALL.into_iter().find(|l| l.code() == code.trim())
    }
}

static CURRENT: AtomicU8 = AtomicU8::new(0);

pub fn set(lang: Lang) {
    CURRENT.store(lang as u8, Ordering::Relaxed);
}

pub fn current() -> Lang {
    Lang::ALL[usize::from(CURRENT.load(Ordering::Relaxed)) % Lang::ALL.len()]
}

/// 每行：简体原文、繁体、英文、日文、韩文，以制表符分隔
const SOURCE: &str = include_str!("strings.tsv");

fn unescape(cell: &'static str) -> &'static str {
    if !cell.contains('\\') {
        return cell;
    }
    let mut out = String::new();
    let mut chars = cell.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    Box::leak(out.into_boxed_str())
}

static TABLE: LazyLock<HashMap<&'static str, [&'static str; 4]>> = LazyLock::new(|| {
    SOURCE
        .lines()
        .filter_map(|line| {
            let mut cells = line.split('\t').map(unescape);
            let key = cells.next()?;
            let row = [cells.next()?, cells.next()?, cells.next()?, cells.next()?];
            Some((key, row))
        })
        .collect()
});

/// 指定语言的译文
pub fn translate(lang: Lang, source: &'static str) -> &'static str {
    let column = match lang {
        Lang::Hans => return source,
        other => other as usize - 1,
    };
    TABLE
        .get(source)
        .map(|row| row[column])
        .filter(|text| !text.is_empty())
        .unwrap_or(source)
}

/// 当前语言的译文
pub fn tr(source: &'static str) -> &'static str {
    translate(current(), source)
}

/// 把参数填入 `{}` / `{N}` 占位符，`{{` 与 `}}` 表示花括号本身
pub fn fill(template: &str, args: &[String]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut next = 0;
    let mut rest = template;
    while let Some(i) = rest.find(['{', '}']) {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        if tail.starts_with("{{") || tail.starts_with("}}") {
            out.push_str(&tail[..1]);
            rest = &tail[2..];
            continue;
        }
        let index = tail.strip_prefix('{').and_then(|t| {
            let end = t.find('}')?;
            let inner = &t[..end];
            let index = if inner.is_empty() {
                next += 1;
                next - 1
            } else {
                inner.parse().ok()?
            };
            Some((index, end + 2))
        });
        match index {
            Some((index, used)) => {
                if let Some(value) = args.get(index) {
                    out.push_str(value);
                }
                rest = &tail[used..];
            }
            None => {
                out.push_str(&tail[..1]);
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// 带参数的翻译：`tf!("已选 {} 项", count)`
#[macro_export]
macro_rules! tf {
    ($source:literal $(, $arg:expr)* $(,)?) => {
        $crate::i18n::fill(
            $crate::i18n::tr($source),
            &[$(::std::string::ToString::to_string(&$arg)),*],
        )
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `{}` 与 `{N}` 占位符
    fn holes(text: &str) -> usize {
        let text = text.replace("{{", "").replace("}}", "");
        text.match_indices('{')
            .filter(|(i, _)| {
                let rest = &text[i + 1..];
                rest.find('}')
                    .is_some_and(|end| rest[..end].chars().all(|c| c.is_ascii_digit()))
            })
            .count()
    }

    #[test]
    fn table_is_complete_and_consistent() {
        let mut seen = std::collections::HashSet::new();
        for line in SOURCE.lines() {
            let cells: Vec<&str> = line.split('\t').collect();
            assert_eq!(cells.len(), 5, "{line}");
            assert!(seen.insert(cells[0]), "重复的原文: {}", cells[0]);
            for text in &cells[1..] {
                assert!(!text.is_empty(), "缺少译文: {line}");
                assert_eq!(holes(text), holes(cells[0]), "占位符不一致: {line}");
            }
        }
        assert!(seen.len() > 900);
    }

    #[test]
    fn lookup_and_fill() {
        assert_eq!(translate(Lang::Hans, "取消"), "取消");
        assert_eq!(translate(Lang::En, "取消"), "Cancel");
        assert_eq!(translate(Lang::Ja, "取消"), "キャンセル");
        assert_eq!(translate(Lang::Ko, "取消"), "취소");
        assert_eq!(translate(Lang::En, "表里没有的文字"), "表里没有的文字");
        // 转义的换行在读取时还原
        assert!(translate(Lang::En, "{}\n签发者: {}").contains('\n'));
        let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(fill("a {} b {}", &args(&["1", "2"])), "a 1 b 2");
        assert_eq!(fill("{1} then {0}", &args(&["x", "y"])), "y then x");
        assert_eq!(fill("{{p}} {} {oops}", &args(&["v"])), "{p} v {oops}");
        for lang in Lang::ALL {
            assert_eq!(Lang::from_code(lang.code()), Some(lang));
        }
    }
}
