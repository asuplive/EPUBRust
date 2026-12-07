//! 纯文本类格式：TXT 与 RTF。
//!
//! TXT 没有结构信息，这里做两级处理：
//! 1. 能识别「第 N 章 / 楔子 / 番外 / Chapter N」之类的标题行 → 按标题切章，
//!    生成可点击的目录（目录条目直接指向对应章节）；
//! 2. 识别不到标题 → 按空白行 + 长度切成若干「第 N 部分」，保证单章不会长到
//!    影响分页与目录定位。
//!
//! RTF 自带大量控制字，这里实现一个够用的子集解析器：分组、`\'hh` 转义、
//! `\uN` Unicode、段落/换行、跳过字体表/颜色表/图片等目标，最终还原成纯文本
//! 再复用 TXT 的切章逻辑。

use std::path::Path;

use crate::book::FlatBook;
use crate::formats::{self, esc, text_to_html, Builder};
use crate::util;

/// TXT：按编码探测解码后切章。
pub fn open_txt(path: &Path) -> Result<FlatBook, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("读取文件失败：{e}"))?;
    if bytes.is_empty() {
        return Err("文件为空（0 字节）".to_string());
    }
    if looks_binary(&bytes) {
        return Err(
            "该文件是二进制内容，不是纯文本（可能扩展名被改错，或文件已损坏）".to_string(),
        );
    }
    let text = util::decode_text(&bytes);
    from_text(path, &text, "TXT", "", None)
}

/// RTF：先解析成纯文本，再走 TXT 的切章逻辑。
pub fn open_rtf(path: &Path) -> Result<FlatBook, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("读取文件失败：{e}"))?;
    if bytes.is_empty() {
        return Err("文件为空（0 字节）".to_string());
    }
    let src = util::decode_text(&bytes);
    if !src.trim_start().starts_with("{\\rtf") && !src.contains("\\rtf") {
        return Err("不是有效的 RTF 文件（缺少 {\\rtf 文件头）".to_string());
    }
    let text = rtf_to_text(&src);
    let author = rtf_author(&src);
    if text.trim().is_empty() {
        return Err("RTF 中没有解析出正文文本（可能是纯图片或结构异常）".to_string());
    }
    from_text(path, &text, "RTF", &author, None)
}

/// 把纯文本按章节标题切成扁平书。
///
/// `prefix` 用于「无标题的长文本」分段命名（如“第 1 部分”）。
pub fn from_text(
    path: &Path,
    text: &str,
    format: &'static str,
    author: &str,
    default_title: Option<String>,
) -> Result<FlatBook, String> {
    let display = path.display().to_string();
    let stem = default_title.unwrap_or_else(|| util::file_stem(&display));
    let norm = text.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = norm.split('\n').collect();
    let heads: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, l)| is_heading_line(l))
        .map(|(i, _)| i)
        .collect();

    let mut b = Builder::new(format, stem.clone());
    b.author(author);

    if heads.len() >= 2 {
        // 第一章之前的内容（书名、作者、简介等）作为「卷首」保留
        let first = heads[0];
        let preface: String = lines[..first].join("\n");
        if preface.trim().chars().count() >= 20 {
            b.chapter("卷首", 0, text_to_html(&preface));
        }
        // 章节标题后面没有正文的（页眉重复、孤立标题）不算一章：早期版本会给它
        // 塞一句「（本章无正文）」，MOBI/AZW3 里每页页眉都会重复一次章名，目录里
        // 就会冒出成片的空章。标题完全相同的相邻条目也只保留第一次出现。
        let mut last_title = String::new();
        for (n, &start) in heads.iter().enumerate() {
            let end = heads.get(n + 1).copied().unwrap_or(lines.len());
            let title = lines[start].trim().to_string();
            let body = lines[start + 1..end].join("\n");
            if body.trim().is_empty() {
                continue;
            }
            if title == last_title {
                continue;
            }
            b.chapter(title.clone(), 0, text_to_html(&body));
            last_title = title;
        }
    }
    if b.chapter_count() == 0 {
        // 没有可识别的章节标题（或标题后面全没正文）：按约 6000 字切分，切成多段保证目录可用
        let mut parts: Vec<String> = Vec::new();
        let mut cur = String::new();
        let mut chars = 0usize;
        for line in &lines {
            let n = line.chars().count();
            if chars >= 6000 && line.trim().is_empty() {
                parts.push(std::mem::take(&mut cur));
                chars = 0;
                continue;
            }
            cur.push_str(line);
            cur.push('\n');
            chars += n;
        }
        if !cur.trim().is_empty() {
            parts.push(cur);
        }
        if parts.is_empty() {
            return Err("文件中没有可显示的文本内容".to_string());
        }
        if parts.len() == 1 {
            b.chapter(stem.clone(), 0, text_to_html(&parts[0]));
        } else {
            for (i, p) in parts.iter().enumerate() {
                b.chapter(format!("第 {} 部分", i + 1), 0, text_to_html(p));
            }
        }
    }
    b.finish(path)
}

/// 是否是章节标题行（尽量保守，避免把正文里带「第…章」的句子当成标题）。
pub fn is_heading_line(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() {
        return false;
    }
    let cs: Vec<char> = t.chars().collect();
    let n = cs.len();
    if n > 40 {
        return false;
    }
    // Chapter 12 / CHAPTER ONE / CHAPTER I. —— 英文标题常见形如「CHAPTER I.」，
    // 末尾那个句号不能当成「正文句子」的判据，否则整本书只能认出条把标题。
    let lower: String = t.to_ascii_lowercase();
    let bare = lower.trim_end_matches('.').trim_end();
    if bare.len() < lower.len() || !bare.is_empty() {
        for p in ["chapter ", "part ", "prologue", "epilogue"] {
            if bare.starts_with(p) && bare.chars().count() <= 32 {
                return true;
            }
        }
    }
    // 标题行不应以句号/逗号结尾（正文句子常见）
    if matches!(cs[n - 1], '。' | '，' | '、' | '；' | '：' | '.' | ',' | ';' | ':') {
        return false;
    }
    // 第X章 / 第X回 / 第X节 / 第X卷 …
    if cs[0] == '第' {
        // 「第 3 章」「第 三 章」这类带空格的写法也算标题
        let mut i = 1;
        while i < n && cs[i].is_whitespace() {
            i += 1;
        }
        let digit_start = i;
        while i < n
            && (cs[i].is_ascii_digit() || "零〇一二三四五六七八九十百千两".contains(cs[i]))
        {
            i += 1;
        }
        if i > digit_start {
            while i < n && cs[i].is_whitespace() {
                i += 1;
            }
            if i < n && "章回节卷部篇集话幕季册".contains(cs[i]) {
                return true;
            }
        }
        return false;
    }
    // 常见固定标题
    const FIXED: &[&str] = &[
        "序", "序章", "序言", "楔子", "引子", "前言", "后记", "尾声", "终章", "附录", "自序",
        "尾章", "大结局",
    ];
    if FIXED.contains(&t) {
        return true;
    }
    for p in ["番外", "序章", "楔子", "引子", "尾声", "后记"] {
        if t.starts_with(p) && n <= p.chars().count() + 10 {
            return true;
        }
    }
    false
}

/// 简单二进制探测：出现 NUL 或大量不可打印字节就认为是二进制。
fn looks_binary(bytes: &[u8]) -> bool {
    let head = &bytes[..bytes.len().min(8192)];
    if head.contains(&0u8) {
        return true;
    }
    let ctrl = head
        .iter()
        .filter(|b| **b < 0x09 || (**b > 0x0D && **b < 0x20))
        .count();
    ctrl * 20 > head.len()
}

// ---------------------------------------------------------------- RTF

/// RTF 里出现这些目标组时整组跳过（内容不是正文）。
const SKIP_DESTS: &[&str] = &[
    "fonttbl",
    "colortbl",
    "stylesheet",
    "info",
    "pict",
    "object",
    "header",
    "headerl",
    "headerr",
    "headerf",
    "footer",
    "footerl",
    "footerr",
    "footerf",
    "footnote",
    "annotation",
    "fldinst",
    "fldrslt",
    "themedata",
    "colorschememapping",
    "datastore",
    "latentstyles",
    "listtable",
    "listoverridetable",
    "revtbl",
    "rsidtbl",
    "generator",
    "filetbl",
    "xmlnstbl",
    "mmathPr",
    "pn",
    "pntext",
    "pntxta",
    "pntxtb",
    "bkmkstart",
    "bkmkend",
    "xe",
    "tc",
];

/// RTF → 纯文本。
pub fn rtf_to_text(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len() / 2);
    // 每组一个状态：是否处于跳过状态
    let mut stack: Vec<bool> = vec![false];
    let mut skip_next_group = false;
    // 待解码的原始字节（`\'hh` 与高位字节按代码页解释）
    let mut pend: Vec<u8> = Vec::new();
    let mut cp: &'static encoding_rs::Encoding = encoding_rs::GBK;
    let mut i = 0usize;
    let mut pending_uc_skip = 0usize;

    /// 把待解码的原始字节按当前代码页落成正文（跳过组不落）。
    fn flush(pend: &mut Vec<u8>, cp: &'static encoding_rs::Encoding, skip: bool, out: &mut String) {
        if pend.is_empty() {
            return;
        }
        let (s, _, _) = cp.decode(pend);
        if !skip {
            out.push_str(&s);
        }
        pend.clear();
    }

    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'{' => {
                flush(&mut pend, cp, *stack.last().unwrap_or(&false), &mut out);
                let parent = *stack.last().unwrap_or(&false);
                stack.push(parent || skip_next_group);
                skip_next_group = false;
                i += 1;
            }
            b'}' => {
                flush(&mut pend, cp, *stack.last().unwrap_or(&false), &mut out);
                if stack.len() > 1 {
                    stack.pop();
                }
                skip_next_group = false;
                i += 1;
            }
            b'\\' => {
                flush(&mut pend, cp, *stack.last().unwrap_or(&false), &mut out);
                i += 1;
                if i >= bytes.len() {
                    break;
                }
                let c = bytes[i];
                match c {
                    b'\'' => {
                        // \'hh：按当前代码页的字节
                        if i + 2 < bytes.len() {
                            let hex = &src[i + 1..i + 3];
                            if let Ok(v) = u8::from_str_radix(hex, 16) {
                                pend.push(v);
                            }
                            i += 3;
                        } else {
                            i += 1;
                        }
                    }
                    b'*' => {
                        skip_next_group = true;
                        i += 1;
                    }
                    b'\\' | b'{' | b'}' => {
                        let ch = c as char;
                        if !*stack.last().unwrap_or(&false) {
                            out.push(ch);
                        }
                        i += 1;
                    }
                    b'~' => {
                        if !*stack.last().unwrap_or(&false) {
                            out.push('\u{A0}');
                        }
                        i += 1;
                    }
                    b'_' | b'-' => {
                        if !*stack.last().unwrap_or(&false) {
                            out.push('-');
                        }
                        i += 1;
                    }
                    b'\n' | b'\r' => {
                        // 控制符号后的换行只是排版，忽略
                        i += 1;
                    }
                    _ => {
                        // 控制字：字母序列 + 可选数字参数 + 可选一个空格
                        let start = i;
                        while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                            i += 1;
                        }
                        let word = &src[start..i];
                        let num_start = i;
                        if i < bytes.len() && (bytes[i] == b'-' || bytes[i].is_ascii_digit()) {
                            i += 1;
                            while i < bytes.len() && bytes[i].is_ascii_digit() {
                                i += 1;
                            }
                        }
                        let num: Option<i32> = if i > num_start {
                            src[num_start..i].parse().ok()
                        } else {
                            None
                        };
                        if i < bytes.len() && bytes[i] == b' ' {
                            i += 1; // 控制字后面的空格是分隔符，不属于正文
                        }
                        if word.is_empty() {
                            continue;
                        }
                        if word == "uc" {
                            // 后续 `\uN` 后面要跳过的字符数
                            pending_uc_skip = num.unwrap_or(1).max(0) as usize;
                            continue;
                        }
                        if SKIP_DESTS.contains(&word) {
                            // 整个目标组跳过（内容不在正文里）
                            skip_next_group = true;
                            continue;
                        }
                        if *stack.last().unwrap_or(&false) {
                            continue;
                        }
                        match word {
                            "par" | "line" | "sect" | "row" => out.push('\n'),
                            "pard" | "plain" | "tab" => out.push('\t'),
                            "cell" => out.push(' '),
                            "page" => out.push('\n'),
                            "ansicpg" => {
                                cp = match num.unwrap_or(1252) {
                                    936 => encoding_rs::GBK,
                                    950 => encoding_rs::BIG5,
                                    932 => encoding_rs::SHIFT_JIS,
                                    949 => encoding_rs::EUC_KR,
                                    _ => encoding_rs::WINDOWS_1252,
                                };
                            }
                            "u" => {
                                let code = num.unwrap_or(63);
                                let code = if code < 0 {
                                    (code + 65536) as u32
                                } else {
                                    code as u32
                                };
                                if let Some(ch) = char::from_u32(code) {
                                    out.push(ch);
                                }
                                // 跳过 `\ucN` 个替代字符（通常是 \'hh）
                                let mut skip = pending_uc_skip.max(1);
                                while skip > 0 && i < bytes.len() {
                                    if bytes[i] == b'\\'
                                        && i + 1 < bytes.len()
                                        && bytes[i + 1] == b'\''
                                    {
                                        i += 4;
                                    } else if bytes[i] == b' ' {
                                        i += 1;
                                    } else {
                                        i += 1;
                                    }
                                    skip -= 1;
                                }
                            }
                            _ => {
                                // 其余控制字（字体、字号、粗斜体…）对纯文本无意义
                            }
                        }
                    }
                }
            }
            b'\r' => {
                if !*stack.last().unwrap_or(&false) {
                    out.push('\n');
                }
                i += 1;
                if i < bytes.len() && bytes[i] == b'\n' {
                    i += 1;
                }
            }
            b'\n' => {
                if !*stack.last().unwrap_or(&false) {
                    out.push('\n');
                }
                i += 1;
            }
            _ => {
                if b < 0x80 {
                    if !*stack.last().unwrap_or(&false) {
                        out.push(b as char);
                    }
                    i += 1;
                } else {
                    // 高位字节：交给代码页解码
                    pend.push(b);
                    i += 1;
                }
            }
        }
    }
    flush(&mut pend, cp, *stack.last().unwrap_or(&false), &mut out);
    tidy(&out)
}

/// 整理 RTF 输出：收敛多余空行、去掉首尾空白。
fn tidy(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut blank = 0usize;
    for line in s.split('\n') {
        let t = line.trim_end();
        if t.trim().is_empty() {
            blank += 1;
            if blank > 1 {
                continue;
            }
            out.push('\n');
        } else {
            blank = 0;
            out.push_str(t);
            out.push('\n');
        }
    }
    out.trim().to_string()
}

/// 从 RTF 的 `{\info ... {\author ...}}` 里取作者。
fn rtf_author(src: &str) -> String {
    let Some(p) = src.find("{\\author") else {
        return String::new();
    };
    let rest = &src[p..];
    let body = rest.trim_start_matches("{\\author");
    let mut depth = 1;
    let mut end = body.len();
    for (i, c) in body.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    end = i;
                    break;
                }
            }
            _ => {}
        }
    }
    let raw = &body[..end.min(body.len())];
    let t = rtf_to_text(raw);
    t.trim().to_string()
}

/// 生成一段「纯文本样章」HTML（自检与样本生成共用，避免重复代码）。
pub fn demo_html(paragraphs: &[&str]) -> String {
    let mut s = String::new();
    for p in paragraphs {
        s.push_str(&format!("<p>{}</p>", esc(p)));
    }
    s
}

/// 便捷入口：用内存文本直接构造书（自检用）。
pub fn book_from_text(
    path: &Path,
    text: &str,
    format: &'static str,
) -> Result<FlatBook, String> {
    formats::plain::from_text(path, text, format, "", None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn english_chapter_with_period_is_heading() {
        // MOBI/AZW3 里章名常写成「CHAPTER I.」，末尾句号不能否决标题判断
        assert!(is_heading_line("CHAPTER I."));
        assert!(is_heading_line("Chapter 12"));
        assert!(is_heading_line("第一章 初见"));
        assert!(is_heading_line("第 3 章"));
        assert!(!is_heading_line("他翻到第一章，看了很久才合上书。"));
    }

    #[test]
    fn flat_chinese_toc_is_flat() {
        let text = "第一章 甲\n正文甲\n第二章 乙\n正文乙\n第三章 丙\n正文丙\n";
        let b = from_text(Path::new("t.txt"), text, "TXT", "", None).unwrap();
        assert_eq!(b.toc.len(), 3);
        assert!(b.toc.iter().all(|e| e.children.is_empty()));
        assert_eq!(b.titles, vec!["第一章 甲", "第二章 乙", "第三章 丙"]);
    }

    #[test]
    fn empty_section_is_skipped() {
        // 页眉重复导致的「标题后无正文」不应在目录里留下空章
        let text = "第一章 甲\n正文甲\n第二章 乙\n第一章 甲\n正文甲续\n";
        let b = from_text(Path::new("t.txt"), text, "TXT", "", None).unwrap();
        assert_eq!(b.titles, vec!["第一章 甲"]);
    }
}
