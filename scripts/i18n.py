#!/usr/bin/env python3
"""界面文案工具。

    scripts/i18n.py keys      列出源码中需要翻译的简体原文
    scripts/i18n.py missing   列出译文表里缺少的原文（有缺少时退出码为 1）
"""
import glob
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TABLE = ROOT / "crates/client/src/i18n/strings.tsv"
HAN = re.compile(r"[\u3000-\u303f\u4e00-\u9fff\uff00-\uffef]")
# 不显示在界面上的内容：服务端消息匹配、标准错误输出
IGNORE = {"标题：", "未能启动", "仍未通过", "无法保存历史通知: {e}"}


def literals(source):
    """依次给出 (起始位置, 结束位置) 的普通字符串字面量，跳过注释与字符字面量"""
    i, n = 0, len(source)
    while i < n:
        c = source[i]
        if source.startswith("//", i):
            j = source.find("\n", i)
            i = n if j < 0 else j
        elif source.startswith("/*", i):
            i = source.find("*/", i) + 2
        elif c == "r" and re.match(r'r#*"', source[i:]) and not source[i - 1].isalnum():
            hashes = re.match(r'r(#*)"', source[i:]).group(1)
            i = source.index('"' + hashes, i + 2 + len(hashes)) + 1 + len(hashes)
        elif c == '"':
            j = i + 1
            while source[j] != '"':
                j += 2 if source[j] == "\\" else 1
            yield i, j + 1
            i = j + 1
        elif c == "'":
            m = re.match(r"'(\\.[^']*|[^'\\])'", source[i:])
            i += m.end() if m else 1
        else:
            i += 1


def decode(body):
    """Rust 字符串内容 → 表中使用的单行形式（保留 \\n、\\t 转义）"""
    body = re.sub(r"\\\n\s*", "", body)
    body = re.sub(r"\\u\{([0-9a-fA-F]+)\}", lambda m: chr(int(m.group(1), 16)), body)
    return body.replace('\\"', '"').replace("\\'", "'")


def keys():
    found = []
    files = sorted(glob.glob(str(ROOT / "crates/client/src/**/*.rs"), recursive=True))
    files += sorted(glob.glob(str(ROOT / "crates/proto/src/*.rs")))
    for name in files:
        if "/i18n/" in name or name.endswith("fonts.rs"):
            continue
        source = Path(name).read_text()
        tests = re.search(r"#\[cfg\(test\)\]\s*\n\s*mod \w+", source)
        end = tests.start() if tests else len(source)
        for a, b in literals(source):
            if a >= end:
                break
            text = decode(source[a + 1 : b - 1])
            if not HAN.search(text) or text in IGNORE:
                continue
            # 协议库中只有名称类文字会显示在界面上
            if "/proto/" in name and not re.search(r"(=>|\{)\s*$", source[:a]):
                continue
            if text not in found:
                found.append(text)
    return found


def table():
    rows = {}
    for number, line in enumerate(TABLE.read_text().splitlines(), 1):
        cells = line.split("\t")
        if len(cells) != 5:
            sys.exit(f"strings.tsv 第 {number} 行应有 5 列")
        rows[cells[0]] = cells[1:]
    return rows


def main():
    command = sys.argv[1] if len(sys.argv) > 1 else "missing"
    if command == "keys":
        print("\n".join(keys()))
        return
    rows = table()
    missing = [k for k in keys() if k not in rows or not all(rows[k])]
    print("\n".join(missing))
    sys.exit(1 if missing else 0)


if __name__ == "__main__":
    main()
