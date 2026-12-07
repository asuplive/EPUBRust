//! ODT（OpenDocument Text）：本质是 zip 包，正文在 `content.xml`。
//!
//! 结构映射：
//! `office:text` 下的 `text:h`（带 `outline-level`）= 标题，一级标题切章；
//! `text:p` = 段落，`text:list` / `text:table` / `text:section` 递归展开；
//! `draw:image` 的 `xlink:href` 指向包内图片，按需读出并登记为资源。

use std::path::Path;

use crate::book::FlatBook;
use crate::formats::{self, esc, Builder};
use crate::util;
use crate::xmlparse::{self, Node, SeqItem};

/// 正文块（切章时按一级标题分组）。
enum Blk {
    Heading(String),
    Para(String),
}

pub fn open(path: &Path) -> Result<FlatBook, String> {
    let mut zip = formats::open_zip_archive(path)?;
    let content_name = formats::zip_find(&zip, "content.xml")
        .ok_or_else(|| "不是有效的 ODT 文件（包内缺少 content.xml）".to_string())?;
    let content = formats::zip_entry(&mut zip, &content_name)
        .ok_or_else(|| "ODT 内的 content.xml 读取失败".to_string())?;
    let text = util::decode_text(&content);
    if text.trim().is_empty() {
        return Err("ODT 的 content.xml 是空的".to_string());
    }

    let stem = util::file_stem(&path.display().to_string());
    let (title, author, cover_name) = read_meta(&mut zip);
    let title = if title.is_empty() { stem.clone() } else { title };
    let cover = read_cover(&mut zip, cover_name.as_deref());

    // ---- 正文
    let doc = xmlparse::parse(&text);
    let body = doc
        .find("body")
        .ok_or_else(|| "ODT 的 content.xml 缺少 office:body".to_string())?;
    let text_root = body
        .find("text")
        .ok_or_else(|| "ODT 的 content.xml 缺少 office:text".to_string())?;

    let mut b = Builder::new("ODT", title);
    b.author(&author);
    if let Some(c) = cover {
        b.cover(c);
    }
    let mut seq = 0usize;
    let mut blocks: Vec<Blk> = Vec::new();
    collect_blocks(text_root, &mut zip, &mut b, &mut seq, &mut blocks);

    // 一级标题切章
    let mut chapters: Vec<(String, String)> = Vec::new();
    let mut cur_title = String::new();
    let mut cur_html = String::new();
    for blk in blocks {
        match blk {
            Blk::Heading(t) => {
                if !cur_html.trim().is_empty() {
                    let name = if cur_title.is_empty() {
                        stem.clone()
                    } else {
                        cur_title.clone()
                    };
                    chapters.push((name, std::mem::take(&mut cur_html)));
                }
                cur_title = t.clone();
                cur_html.push_str(&format!("<h2>{}</h2>", esc(&t)));
            }
            Blk::Para(h) => cur_html.push_str(&h),
        }
    }
    if !cur_html.trim().is_empty() {
        let name = if cur_title.is_empty() {
            stem.clone()
        } else {
            cur_title
        };
        chapters.push((name, cur_html));
    }

    if chapters.is_empty() {
        return Err("ODT 中没有解析出任何正文内容".to_string());
    }
    for (name, html) in chapters {
        b.chapter(name, 0, formats::html_doc("", &html));
    }
    b.finish(path)
}

/// 读 meta.xml 里的标题 / 作者 / 封面引用。
fn read_meta(
    zip: &mut zip::ZipArchive<std::fs::File>,
) -> (String, String, Option<String>) {
    let mut title = String::new();
    let mut author = String::new();
    let mut cover: Option<String> = None;
    let Some(meta_name) = formats::zip_find(zip, "meta.xml") else {
        return (title, author, cover);
    };
    let Some(bytes) = formats::zip_entry(zip, &meta_name) else {
        return (title, author, cover);
    };
    let meta = util::decode_text(&bytes);
    let doc = xmlparse::parse(&meta);
    let mut titles: Vec<&Node> = Vec::new();
    doc.find_all("title", &mut titles);
    if let Some(t) = titles.first() {
        title = t.deep_text().trim().to_string();
    }
    let mut creators: Vec<&Node> = Vec::new();
    doc.find_all("creator", &mut creators);
    if let Some(c) = creators.first() {
        author = c.deep_text().trim().to_string();
    }
    let mut metas: Vec<&Node> = Vec::new();
    doc.find_all("meta", &mut metas);
    for m in metas {
        if m.attr("name") == Some("cover") {
            if let Some(v) = m.attr("content") {
                if !v.trim().is_empty() {
                    cover = Some(v.trim().to_string());
                }
            }
        }
    }
    (title, author, cover)
}

/// 封面：先在 manifest 里按 meta name="cover" 的 id 找路径，再退回缩略图。
fn read_cover(
    zip: &mut zip::ZipArchive<std::fs::File>,
    cover_id: Option<&str>,
) -> Option<Vec<u8>> {
    if let Some(id) = cover_id {
        if let Some(man) = formats::zip_find(zip, "META-INF/manifest.xml") {
            if let Some(bytes) = formats::zip_entry(zip, &man) {
                let m = util::decode_text(&bytes);
                let d = xmlparse::parse(&m);
                let mut entries: Vec<&Node> = Vec::new();
                d.find_all("file-entry", &mut entries);
                for e in entries {
                    if e.attr_local("id") == Some(id) {
                        if let Some(full) = e.attr_local("full-path") {
                            if let Some(b) = formats::zip_entry(zip, full) {
                                if !b.is_empty() {
                                    return Some(b);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    let n = formats::zip_find(zip, "Thumbnails/thumbnail.png")?;
    formats::zip_entry(zip, &n)
}

/// 遍历 office:text（及 list / table / section / frame）的子块。
fn collect_blocks(
    node: &Node,
    zip: &mut zip::ZipArchive<std::fs::File>,
    b: &mut Builder,
    seq: &mut usize,
    out: &mut Vec<Blk>,
) {
    for child in &node.children {
        match child.local() {
            "h" => {
                let level = child
                    .attr_local("outline-level")
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .unwrap_or(1);
                let t = inline_text(child, zip, b, seq).trim().to_string();
                if t.is_empty() {
                    continue;
                }
                if level <= 1 {
                    out.push(Blk::Heading(t));
                } else {
                    out.push(Blk::Para(format!("<h3>{}</h3>", esc(&t))));
                }
            }
            "p" => {
                let inner = inline_text(child, zip, b, seq);
                if inner.trim().is_empty() {
                    continue;
                }
                out.push(Blk::Para(format!("<p>{inner}</p>")));
            }
            _ => collect_blocks(child, zip, b, seq, out),
        }
    }
}

/// 取段落内部的文字（保留行内强调关系，图片转成资源引用）。
fn inline_text(
    node: &Node,
    zip: &mut zip::ZipArchive<std::fs::File>,
    b: &mut Builder,
    seq: &mut usize,
) -> String {
    let mut out = String::new();
    if node.seq.is_empty() {
        out.push_str(&esc(&node.text));
    }
    for item in &node.seq {
        match item {
            SeqItem::Text(t) => out.push_str(&esc(t)),
            SeqItem::Elem(i) => {
                let Some(child) = node.children.get(*i) else {
                    continue;
                };
                match child.local() {
                    "s" => {
                        let n = child
                            .attr_local("c")
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(1)
                            .clamp(1, 64);
                        for _ in 0..n {
                            out.push(' ');
                        }
                    }
                    "tab" => out.push('\t'),
                    "line-break" => out.push_str("<br/>"),
                    "image" => {
                        if let Some(src) = child.attr_local("href") {
                            if let Some(key) = push_image(src, zip, b, seq) {
                                out.push_str(&format!("<img src=\"{key}\"/>"));
                            }
                        }
                    }
                    "frame" => {
                        // 文本框 / 图片框：里面可能挂着一张图
                        let mut imgs: Vec<&Node> = Vec::new();
                        child.find_all("image", &mut imgs);
                        for im in imgs {
                            if let Some(src) = im.attr_local("href") {
                                if let Some(key) = push_image(src, zip, b, seq) {
                                    out.push_str(&format!("<img src=\"{key}\"/>"));
                                }
                            }
                        }
                    }
                    "bookmark" | "soft-page-break" | "note" | "note-citation" => {}
                    _ => out.push_str(&inline_text(child, zip, b, seq)),
                }
            }
        }
    }
    out
}

/// 把包内图片登记成资源，返回可用作 `src` 的资源键。
fn push_image(
    href: &str,
    zip: &mut zip::ZipArchive<std::fs::File>,
    b: &mut Builder,
    seq: &mut usize,
) -> Option<String> {
    let rel = util::percent_decode(href.trim());
    let rel = rel.trim_start_matches("./").trim_start_matches('/');
    if rel.is_empty() {
        return None;
    }
    let entry = formats::zip_find(zip, rel)?;
    let bytes = formats::zip_entry(zip, &entry)?;
    if bytes.is_empty() {
        return None;
    }
    *seq += 1;
    let key = formats::asset_key(*seq, &entry);
    b.asset(key.clone(), bytes);
    Some(key)
}
