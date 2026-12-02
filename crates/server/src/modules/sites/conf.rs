//! Nginx 配置解析与保留式改写。
//!
//! 只替换、插入或删除目标指令所在的文本片段，其余内容（注释、格式、
//! 未识别的指令）原样保留。opsd 自行生成的配置放在带标记的区块里：
//!
//! ```text
//! # opsd:名称 begin {参数 JSON}
//! ...
//! # opsd:名称 end
//! ```

use anyhow::{bail, Context, Result};
use std::ops::Range;

const MAX_DEPTH: usize = 32;

#[derive(Debug, Clone)]
pub struct Node {
    pub name: String,
    pub args: Vec<String>,
    /// 从指令名到结尾分号或右花括号
    pub span: Range<usize>,
    /// 花括号内部
    pub body: Option<Range<usize>>,
    pub children: Vec<Node>,
}

impl Node {
    pub fn child(&self, name: &str) -> Option<&Node> {
        self.children.iter().find(|c| c.name == name)
    }

    pub fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Node> {
        self.children.iter().filter(move |c| c.name == name)
    }

    /// 精确匹配 `location /`
    pub fn root_location(&self) -> Option<&Node> {
        self.all("location").find(|l| l.args == ["/"])
    }
}

enum Token {
    Word(String),
    Semicolon,
    Open,
    Close,
}

fn tokens(text: &str) -> Result<Vec<(Token, Range<usize>)>> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let start = i;
        match bytes[i] {
            b' ' | b'\t' | b'\r' | b'\n' => i += 1,
            b'#' => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b';' => {
                i += 1;
                out.push((Token::Semicolon, start..i));
            }
            b'{' => {
                i += 1;
                out.push((Token::Open, start..i));
            }
            b'}' => {
                i += 1;
                out.push((Token::Close, start..i));
            }
            quote @ (b'"' | b'\'') => {
                i += 1;
                while i < bytes.len() && bytes[i] != quote {
                    i += if bytes[i] == b'\\' { 2 } else { 1 };
                }
                if i >= bytes.len() {
                    bail!("引号没有闭合");
                }
                i += 1;
                let word = String::from_utf8_lossy(&bytes[start + 1..i - 1]).into_owned();
                out.push((Token::Word(word), start..i));
            }
            _ => {
                while i < bytes.len() {
                    match bytes[i] {
                        b' ' | b'\t' | b'\r' | b'\n' | b';' => break,
                        // `${name}` 是变量引用，不是区块
                        b'{' if i > start && bytes[i - 1] == b'$' => {
                            while i < bytes.len() && bytes[i] != b'}' {
                                i += 1;
                            }
                            i += 1;
                        }
                        b'{' | b'}' => break,
                        b'\\' => i += 2,
                        _ => i += 1,
                    }
                }
                i = i.min(bytes.len());
                let word = String::from_utf8_lossy(&bytes[start..i]).into_owned();
                out.push((Token::Word(word), start..i));
            }
        }
    }
    Ok(out)
}

fn block(
    tokens: &[(Token, Range<usize>)],
    at: &mut usize,
    depth: usize,
) -> Result<(Vec<Node>, Option<Range<usize>>)> {
    if depth > MAX_DEPTH {
        bail!("配置嵌套过深");
    }
    let mut nodes = Vec::new();
    let mut words: Vec<(String, Range<usize>)> = Vec::new();
    while let Some((token, range)) = tokens.get(*at) {
        *at += 1;
        match token {
            Token::Word(w) => words.push((w.clone(), range.clone())),
            Token::Semicolon | Token::Open => {
                if words.is_empty() {
                    bail!("缺少指令名");
                }
                let start = words[0].1.start;
                let mut parts = words.drain(..).map(|w| w.0);
                let name = parts.next().unwrap_or_default();
                let args = parts.collect();
                let (children, body, end) = if matches!(token, Token::Open) {
                    let (children, close) = block(tokens, at, depth + 1)?;
                    let close = close.context("花括号没有闭合")?;
                    (children, Some(range.end..close.start), close.end)
                } else {
                    (Vec::new(), None, range.end)
                };
                nodes.push(Node {
                    name,
                    args,
                    span: start..end,
                    body,
                    children,
                });
            }
            Token::Close => {
                if depth == 0 || !words.is_empty() {
                    bail!("花括号不匹配");
                }
                return Ok((nodes, Some(range.clone())));
            }
        }
    }
    if !words.is_empty() {
        bail!("指令缺少分号");
    }
    Ok((nodes, None))
}

pub fn parse(text: &str) -> Result<Vec<Node>> {
    let tokens = tokens(text)?;
    Ok(block(&tokens, &mut 0, 0)?.0)
}

/// 顶层与 `http` 内的 `server` 区块
pub fn servers(nodes: &[Node]) -> Vec<&Node> {
    let mut list = Vec::new();
    for n in nodes {
        match n.name.as_str() {
            "server" if n.body.is_some() => list.push(n),
            "http" => list.extend(n.all("server")),
            _ => {}
        }
    }
    list
}

/// 将范围扩展到整行：去掉行首缩进、行尾注释与换行
fn whole_lines(text: &str, range: Range<usize>) -> Range<usize> {
    let line_start = text[..range.start].rfind('\n').map_or(0, |i| i + 1);
    let start = if text[line_start..range.start].trim().is_empty() {
        line_start
    } else {
        range.start
    };
    let rest = &text[range.end..];
    let line_end = rest.find('\n').map_or(rest.len(), |i| i + 1);
    let tail = rest[..line_end].trim_start();
    let end = if tail.is_empty() || tail.starts_with('#') {
        range.end + line_end
    } else {
        range.end
    };
    start..end
}

pub fn remove(text: &mut String, node: &Node) {
    let range = whole_lines(text, node.span.clone());
    text.replace_range(range, "");
}

/// 区块内指令使用的缩进
fn indent(text: &str, block: &Node) -> String {
    block
        .children
        .first()
        .and_then(|c| {
            let line = text[..c.span.start].rfind('\n')? + 1;
            let lead = &text[line..c.span.start];
            lead.trim().is_empty().then(|| lead.to_string())
        })
        .unwrap_or_else(|| "    ".into())
}

/// 在区块末尾插入若干行（按区块缩进排版）
pub fn append(text: &mut String, block: &Node, lines: &str) {
    let Some(body) = block.body.clone() else {
        return;
    };
    let pad = indent(text, block);
    let mut insert = String::new();
    for line in lines.lines() {
        if !line.is_empty() {
            insert.push_str(&pad);
            insert.push_str(line);
        }
        insert.push('\n');
    }
    // 插在右花括号所在行之前
    let before = &text[..body.end];
    let line_start = before.rfind('\n').map_or(0, |i| i + 1);
    if line_start > body.start && before[line_start..].trim().is_empty() {
        text.insert_str(line_start, &insert);
    } else {
        text.insert_str(body.end, &format!("\n{insert}"));
    }
}

/// 把区块中的某条指令设为给定值：替换第一处、删除其余；`value` 为 `None` 时全部删除。
/// `block_index` 指第几个 server 区块。
pub fn set(text: &mut String, block_index: usize, name: &str, value: Option<&str>) -> Result<()> {
    let mut replaced = false;
    // 每次修改后位置都会变化，从后向前逐条处理
    loop {
        let nodes = parse(text)?;
        let server = *servers(&nodes)
            .get(block_index)
            .context("找不到 server 区块")?;
        let managed = managed_ranges(text);
        let found: Vec<&Node> = server
            .all(name)
            .filter(|n| !managed.iter().any(|m| m.contains(&n.span.start)))
            .collect();
        let line = value.map(|v| format!("{name} {v};"));
        match (found.as_slice(), &line) {
            ([], Some(line)) if !replaced => {
                append(text, server, line);
                return Ok(());
            }
            ([], _) => return Ok(()),
            ([first, ..], Some(line)) if !replaced => {
                text.replace_range(first.span.clone(), line);
                replaced = true;
                if found.len() == 1 {
                    return Ok(());
                }
            }
            ([.., last], _) => {
                if replaced && found.len() == 1 {
                    return Ok(());
                }
                remove(text, last);
            }
        }
    }
}

fn begin_marker(name: &str) -> String {
    format!("# opsd:{name} begin")
}

/// 所有托管区块占用的范围
pub fn managed_ranges(text: &str) -> Vec<Range<usize>> {
    let mut found = Vec::new();
    let mut open: Option<(usize, String)> = None;
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        if let Some(rest) = line.trim().strip_prefix("# opsd:") {
            let mut words = rest.splitn(3, ' ');
            let name = words.next().unwrap_or("");
            match words.next() {
                Some("begin") => open = Some((offset, name.to_string())),
                Some("end") => {
                    if let Some((start, _)) = open.take().filter(|o| o.1 == name) {
                        found.push(start..offset + line.len());
                    }
                }
                _ => {}
            }
        }
        offset += line.len();
    }
    found
}

/// 某个 server 区块内名为 `name` 的托管区块：(范围, 参数)
pub fn managed(text: &str, server: &Node, name: &str) -> Option<(Range<usize>, String)> {
    let body = server.body.clone()?;
    managed_ranges(text)
        .into_iter()
        .filter(|r| body.contains(&r.start))
        .find_map(|r| {
            let first = text[r.clone()].lines().next()?.trim();
            let params = first.strip_prefix(&begin_marker(name))?;
            // 避免 `ssl` 匹配到 `ssl-x`
            (params.is_empty() || params.starts_with(' ')).then(|| (r, params.trim().to_string()))
        })
}

/// 写入、替换或删除（`content` 为 `None`）某个 server 区块里的托管区块
pub fn set_managed(
    text: &mut String,
    block_index: usize,
    name: &str,
    content: Option<(&str, &str)>,
) -> Result<()> {
    let nodes = parse(text)?;
    let server = *servers(&nodes)
        .get(block_index)
        .context("找不到 server 区块")?;
    if let Some((range, _)) = managed(text, server, name) {
        text.replace_range(range, "");
    }
    if let Some((params, body)) = content {
        let nodes = parse(text)?;
        let server = *servers(&nodes)
            .get(block_index)
            .context("找不到 server 区块")?;
        let head = format!("{} {params}", begin_marker(name));
        let block = format!("{}\n{body}\n# opsd:{name} end", head.trim_end());
        append(text, server, &block);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SITE: &str = r#"# 手写注释
server {
    listen 80;   # http
    server_name a.test;
    set $x "a;{b}";
    location ~ "\.(png|jpg){1,2}$" { expires 1d; }
    if ($host = ${x}) { return 404; }
    location / {
        try_files $uri $uri/ =404;
    }
}
"#;

    #[test]
    fn parses_quotes_variables_and_nesting() {
        let nodes = parse(SITE).unwrap();
        let server = servers(&nodes)[0];
        assert_eq!(server.child("server_name").unwrap().args, ["a.test"]);
        assert_eq!(server.child("set").unwrap().args, ["$x", "a;{b}"]);
        assert_eq!(server.all("location").count(), 2);
        assert!(server.root_location().unwrap().child("try_files").is_some());
        assert!(parse("server { listen 80 }").is_err());
        assert!(parse("server {").is_err());
        assert!(parse("}").is_err());
        let nested = parse("http { server { listen 1; } }").unwrap();
        assert_eq!(servers(&nested).len(), 1);
    }

    #[test]
    fn edits_preserve_everything_else() {
        let mut text = SITE.to_string();
        set(&mut text, 0, "server_name", Some("b.test c.test")).unwrap();
        assert_eq!(
            text,
            SITE.replace("server_name a.test;", "server_name b.test c.test;")
        );
        set(&mut text, 0, "root", Some("/srv/x")).unwrap();
        assert!(text.contains("    }\n    root /srv/x;\n}\n"));
        set(&mut text, 0, "root", None).unwrap();
        set(&mut text, 0, "listen", None).unwrap();
        assert!(!text.contains("listen") && !text.contains("# http"));
        assert!(text.starts_with("# 手写注释\nserver {\n    server_name"));

        let mut many =
            "server {\n  listen 80;\n  index a;\n  index b;\n  index c;\n}\n".to_string();
        set(&mut many, 0, "index", Some("z")).unwrap();
        assert_eq!(many, "server {\n  listen 80;\n  index z;\n}\n");
        let mut one_line = "server { listen 80; }".to_string();
        set(&mut one_line, 0, "root", Some("/a")).unwrap();
        assert_eq!(servers(&parse(&one_line).unwrap())[0].children.len(), 2);
    }

    #[test]
    fn managed_blocks_round_trip() {
        let mut text = SITE.to_string();
        set_managed(
            &mut text,
            0,
            "limit",
            Some(("{\"a\":1}", "limit_rate 10k;")),
        )
        .unwrap();
        let nodes = parse(&text).unwrap();
        let server = servers(&nodes)[0];
        assert_eq!(managed(&text, server, "limit").unwrap().1, "{\"a\":1}");
        assert!(managed(&text, server, "lim").is_none());
        // 托管区块内的指令不受普通改写影响
        set(&mut text, 0, "limit_rate", None).unwrap();
        assert!(text.contains("limit_rate 10k;"));
        set_managed(&mut text, 0, "limit", Some(("{}", "limit_rate 20k;"))).unwrap();
        assert!(!text.contains("10k"));
        set_managed(&mut text, 0, "limit", None).unwrap();
        assert_eq!(text, SITE);
    }
}
