//! 单文件 HTML / HTM。
//!
//! 直接把文件当成「一整本书」：抽取 `<head>` 里的 `<style>` 一起带给排版引擎，
//! 按 `<h1>` / `<h2>` 切成章节，相对路径的图片从 HTML 同目录读入并登记成独立资源，
//! 之后交给 `html::parse_chapter` 解析——与 EPUB 章节走的是同一条管线。

use std::path::Path;

use crate::book::FlatBook;
use crate::formats::{self, Builder};
use crate::util;

pub fn open(path: &Path) -> Result<FlatBook, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("读取文件失败：{e}"))?;
    if bytes.is_empty() {
        return Err("文件为空（0 字节）".to_string());
    }
    let text = util::decode_text(&bytes);
    build(path, &text)
}

/// 从 HTML 源码构建扁平书（自检可直接调用）。
pub fn build(path: &Path, text: &str) -> Result<FlatBook, String> {
    let display = path.display().to_string();
    let stem = util::file_stem(&display);
    let lower = text.to_ascii_lowercase();
    let title = extract_tag_text(text, &lower, "title")
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| stem.clone());

    // head 里的 <style> 全部收集起来（只取样式，元素本身由正文解析负责）
    let styles = collect_styles(text, &lower);

    // 只保留 body 内部内容：外面那层 html/head 对排版没意义
    let body = slice_body(text, &lower);

    let mut b = Builder::new("HTML", title);
    let dir = path.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    let mut asset_seq = 0usize;

    // 按 h1 / h2 切章
    let cuts = heading_positions(body);
    let mut sections: Vec<(String, usize, &str)> = Vec::new();
    if cuts.is_empty() {
        sections.push((stem.clone(), 0, body));
    } else {
        let first = cuts[0].0;
        if body[..first].trim().chars().count() >= 20 {
            sections.push((stem.clone(), 0, &body[..first]));
        }
        for (n, (pos, level)) in cuts.iter().enumerate() {
            let end = cuts.get(n + 1).map(|(p, _)| *p).unwrap_or(body.len());
            let frag = &body[*pos..end];
            let name = heading_text(frag).unwrap_or_else(|| format!("第 {} 节", n + 1));
            sections.push((name, *level, frag));
        }
    }

    for (name, level, frag) in sections {
        let html = rewrite_images(frag, &dir, &mut b, &mut asset_seq);
        let doc = formats::html_doc(&styles, &html);
        b.chapter(name, level, doc);
    }
    b.finish(path)
}

/// 把章节片段里的图片引用改成独立资源键，返回改写后的 HTML。
fn rewrite_images(
    frag: &str,
    dir: &Path,
    b: &mut Builder,
    seq: &mut usize,
) -> String {
    formats::rewrite_src(frag, &mut |src| {
        let src_trim = src.trim();
        if src_trim.is_empty() {
            return None;
        }
        let lower = src_trim.to_ascii_lowercase();
        if lower.starts_with("http://") || lower.starts_with("https://") {
            // 联网取图既慢又可能失败，直接跳过（留空 src 会被忽略）
            return Some(String::new());
        }
        if lower.starts_with("data:") {
            let (meta, data) = src_trim.split_once(',')?;
            let ext = if meta.contains("png") {
                "png"
            } else if meta.contains("gif") {
                "gif"
            } else if meta.contains("webp") {
                "webp"
            } else if meta.contains("bmp") {
                "bmp"
            } else {
                "jpg"
            };
            let bytes = formats::base64_decode(data)?;
            if bytes.is_empty() {
                return None;
            }
            *seq += 1;
            let key = formats::asset_key(*seq, &format!("inline.{ext}"));
            b.asset(key.clone(), bytes);
            return Some(key);
        }
        let rel = util::percent_decode(src_trim);
        let full = dir.join(rel.trim_start_matches('/').replace('/', std::path::MAIN_SEPARATOR_STR));
        let bytes = std::fs::read(&full).ok()?;
        *seq += 1;
        let key = formats::asset_key(*seq, src_trim);
        b.asset(key.clone(), bytes);
        Some(key)
    })
}

/// 收集所有 `<style>` 的内容，拼成一段可以塞回 head 的样式块。
fn collect_styles(text: &str, lower: &str) -> String {
    let mut out = String::new();
    let mut from = 0usize;
    while let Some(p) = lower[from..].find("<style") {
        let start = from + p;
        let Some(gt) = text[start..].find('>') else { break };
        let body_start = start + gt + 1;
        let Some(end) = lower[body_start..].find("</style") else {
            break;
        };
        out.push_str("<style>");
        out.push_str(&text[body_start..body_start + end]);
        out.push_str("</style>");
        from = body_start + end;
    }
    out
}

/// 取 `<tag>…</tag>` 里的纯文本。
fn extract_tag_text(text: &str, lower: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}");
    let close = format!("</{tag}");
    let p = lower.find(&open)?;
    let gt = text[p..].find('>')?;
    let body_start = p + gt + 1;
    let end = lower[body_start..].find(&close)?;
    Some(strip_tags(&text[body_start..body_start + end]))
}

/// 取 body 内部文本；没有 body 就用整份文档。
fn slice_body<'a>(text: &'a str, lower: &str) -> &'a str {
    let Some(p) = lower.find("<body") else {
        return text;
    };
    let Some(gt) = text[p..].find('>') else {
        return text;
    };
    let start = p + gt + 1;
    let end = lower[start..]
        .find("</body")
        .map(|e| start + e)
        .unwrap_or(text.len());
    &text[start..end]
}

/// 找所有一级 / 二级标题标签的位置（字节偏移 + 层级）。
fn heading_positions(body: &str) -> Vec<(usize, usize)> {
    let lower = body.to_ascii_lowercase();
    let mut out: Vec<(usize, usize)> = Vec::new();
    let mut from = 0usize;
    while let Some(p) = lower[from..].find('<') {
        let at = from + p;
        let rest = &lower[at..];
        let level = if rest.starts_with("<h1") {
            0
        } else if rest.starts_with("<h2") {
            1
        } else {
            from = at + 1;
            continue;
        };
        // 排除 <h1x 这类非法标签
        let after = rest.as_bytes().get(3).copied().unwrap_or(b'>');
        if !(after == b'>' || after == b' ' || after == b'\t' || after == b'\r' || after == b'\n') {
            from = at + 1;
            continue;
        }
        out.push((at, level));
        from = at + 3;
    }
    out
}

/// 从一个以 `<h1…>` / `<h2…>` 开头的片段里取标题文本。
fn heading_text(frag: &str) -> Option<String> {
    let gt = frag.find('>')?;
    let rest = &frag[gt + 1..];
    let lower = rest.to_ascii_lowercase();
    let end = lower
        .find("</h1")
        .into_iter()
        .chain(lower.find("</h2"))
        .min()
        .unwrap_or(rest.len().min(120));
    let t = strip_tags(&rest[..end]);
    let t = t.trim().to_string();
    if t.is_empty() { None } else { Some(t) }
}

/// 去掉标签、解码常见实体，只留纯文本。
fn strip_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for c in s.chars() {
        match c {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                out.push(' ');
            }
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    let t = out
        .replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&");
    t.split_whitespace().collect::<Vec<_>>().join(" ")
}
