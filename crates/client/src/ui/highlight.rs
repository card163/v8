//! Nginx / Caddy 配置的轻量语法着色。

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Plain,
    Directive,
    Comment,
    Text,
}

/// 将一行（含换行符）切分为着色片段，片段首尾相接覆盖整行。
pub fn spans(line: &str) -> Vec<(&str, Kind)> {
    let mut out = Vec::new();
    let indent = line.len() - line.trim_start().len();
    if indent > 0 {
        out.push((&line[..indent], Kind::Plain));
    }
    let mut rest = &line[indent..];
    if !rest.is_empty() && !rest.starts_with(['#', '"', '\'', '{', '}']) {
        let end = rest
            .find(|c: char| c.is_whitespace() || c == ';' || c == '{')
            .unwrap_or(rest.len());
        out.push((&rest[..end], Kind::Directive));
        rest = &rest[end..];
    }
    let bytes = rest.as_bytes();
    let (mut start, mut i) = (0, 0);
    while i < bytes.len() {
        match bytes[i] {
            // `#` 位于开头或空白之后才是注释
            b'#' if i == 0 || bytes[i - 1].is_ascii_whitespace() => {
                if i > start {
                    out.push((&rest[start..i], Kind::Plain));
                }
                out.push((&rest[i..], Kind::Comment));
                return out;
            }
            q @ (b'"' | b'\'') => {
                if i > start {
                    out.push((&rest[start..i], Kind::Plain));
                }
                // 引号字节不会出现在 UTF-8 多字节序列中，切分位置总是合法的
                let end = bytes[i + 1..]
                    .iter()
                    .position(|b| *b == q)
                    .map_or(bytes.len(), |p| i + p + 2);
                out.push((&rest[i..end], Kind::Text));
                start = end;
                i = end;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    if start < rest.len() {
        out.push((&rest[start..], Kind::Plain));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn covers_whole_line() {
        for line in [
            "    server_name a.com; # 注释\n",
            "# 整行注释",
            "add_header X \"中文 # 不是注释\";",
            "return 200 'unterminated",
            "}\n",
            "",
            "\n",
        ] {
            let joined: String = spans(line).iter().map(|(s, _)| *s).collect();
            assert_eq!(joined, line);
        }
    }

    #[test]
    fn kinds() {
        let s = spans("  listen 80; # web");
        assert!(s.contains(&("listen", Kind::Directive)));
        assert!(s.contains(&("# web", Kind::Comment)));
        assert!(spans("x \"a#b\";").contains(&("\"a#b\"", Kind::Text)));
    }
}
