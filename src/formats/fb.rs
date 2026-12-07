//! FB2（单文件 XML）与 FB3（zip 包 + XHTML 章节）。
//!
//! * FB2：`<body>` 下的 `<section>` 递归即天然章节树，`<binary>` 里是 base64 内嵌图片。
//!   这里把 section 递归拍平成「章节 + 多级目录」，正文元素转成 HTML 片段。
//! * FB3：本质是 zip 容器，章节是包内 XHTML 文件。按包内顺序取 XHTML 作为章节，
//!   引用的图片从包里读出并登记成资源。

use std::collections::HashMap;
use std::path::Path;

use crate::book::FlatBook;
use crate::formats::{self, text_to_html, Builder};
use crate::util;
use crate::xmlparse::{self, Node, SeqItem};

/// FB2 内嵌二进制资源的描述。
struct Media {
    ext: String,
    bytes: Vec<u8>,
}

pub fn open_fb2(path: &Path) -> Result<FlatBook, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("读取文件失败：{e}"))?;
    if bytes.is_empty() {
        return Err("文件为空（0 字节）".to_string());
    }
    let text = util::decode_text(&bytes);
    build_fb2(path, &text, "FB2")
}

pub fn build_fb2(path: &Path, text: &str, format: &'static str) -> Result<FlatBook, String> {
    let display = path.display().to_string();
    let stem = util::file_stem(&display);
    let doc = xmlparse::parse(text);
    let book = doc
        .children
        .iter()
        .find(|c| c.local() == "FictionBook" || c.local() == "fb3")
        .ok_or_else(|| "不是有效的 FB2 文件（缺少 FictionBook 根元素）".to_string())?;

    // ---- 元数据
    let mut title = String::new();
    let mut author = String::new();
    if let Some(desc) = book.find("description") {
        if let Some(ti) = desc.find("title-info") {
            if let Some(bt) = ti.find("book-title") {
                title = bt.deep_text().trim().to_string();
            }
            if let Some(a) = ti.find("author") {
                let mut parts: Vec<String> = Vec::new();
                for tag in ["first-name", "middle-name", "last-name", "nickname"] {
                    if let Some(n) = a.find(tag) {
                        let t = n.deep_text().trim().to_string();
                        if !t.is_empty() {
                            parts.push(t);
                        }
                    }
                }
                author = parts.join(" ");
            }
        }
    }
    if title.is_empty() {
        title = stem.clone();
    }

    // ---- 内嵌图片
    let mut media: HashMap<String, Media> = HashMap::new();
    let mut cover_id: Option<String> = None;
    if let Some(desc) = book.find("description") {
        if let Some(ti) = desc.find("title-info") {
            if let Some(c) = ti.find("coverpage") {
                if let Some(img) = c.find("image") {
                    if let Some(href) = img.attr_local("href") {
                        cover_id = Some(href.trim_start_matches('#').to_string());
                    }
                }
            }
        }
    }
    for node in &book.children {
        if node.local() != "binary" {
            continue;
        }
        let Some(id) = node.attr("id") else { continue };
        let ct = node.attr("content-type").unwrap_or("image/jpeg");
        let ext = match ct {
            x if x.contains("png") => "png",
            x if x.contains("gif") => "gif",
            x if x.contains("webp") => "webp",
            x if x.contains("bmp") => "bmp",
            _ => "jpg",
        };
        if let Some(data) = formats::base64_decode(&node.deep_text()) {
            if !data.is_empty() {
                media.insert(
                    id.to_string(),
                    Media {
                        ext: ext.to_string(),
                        bytes: data,
                    },
                );
            }
        }
    }

    let mut b = Builder::new(format, title);
    b.author(&author);
    let mut seq = 0usize;

    // 封面
    if let Some(id) = &cover_id {
        if let Some(m) = media.get(id) {
            b.cover(m.bytes.clone());
        }
    }

    // ---- 正文：每个 body 都遍历（第二个 body 通常是注释）
    for body in &book.children {
        if body.local() != "body" {
            continue;
        }
        let body_title = body
            .children
            .iter()
            .find(|c| c.local() == "title")
            .map(|t| t.deep_text().trim().to_string())
            .unwrap_or_default();
        let mut section_no = 0usize;
        for child in &body.children {
            if child.local() == "section" {
                walk_section(child, 0, &body_title, &media, &mut b, &mut seq, &mut section_no);
            }
        }
        // 没有 section 的 FB2（少见）：直接按 body 里的段落出一章
        if section_no == 0 && body.children.iter().all(|c| c.local() != "section") {
            let mut html = String::new();
            for child in &body.children {
                walk(child, &mut html, &media, &mut b, &mut seq);
            }
            let name = if body_title.is_empty() {
                "正文".to_string()
            } else {
                body_title.clone()
            };
            if !html.trim().is_empty() {
                b.chapter(name, 0, formats::html_doc("", &html));
            }
        }
    }

    if b.chapter_count() == 0 {
        return Err("FB2 中没有解析出任何正文内容".to_string());
    }
    b.finish(path)
}

/// 递归处理 section：本节正文成一章，子 section 依次成为后续章节（层级 +1）。
fn walk_section(
    node: &Node,
    depth: usize,
    parent_title: &str,
    media: &HashMap<String, Media>,
    b: &mut Builder,
    seq: &mut usize,
    counter: &mut usize,
) {
    *counter += 1;
    let title = node
        .children
        .iter()
        .find(|c| c.local() == "title")
        .map(|t| t.deep_text().trim().to_string())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| {
            if depth == 0 && !parent_title.is_empty() {
                parent_title.to_string()
            } else {
                format!("第 {} 节", *counter)
            }
        });

    let mut html = String::new();
    if let Some(t) = node.children.iter().find(|c| c.local() == "title") {
        html.push_str("<h2>");
        html.push_str(&formats::esc(&t.deep_text().trim().to_string()));
        html.push_str("</h2>");
    }
    for child in &node.children {
        match child.local() {
            "title" | "section" => continue,
            _ => walk(child, &mut html, media, b, seq),
        }
    }
    if !html.trim().is_empty() {
        b.chapter(title.clone(), depth, formats::html_doc("", &html));
    }

    for child in &node.children {
        if child.local() == "section" {
            walk_section(child, depth + 1, &title, media, b, seq, counter);
        }
    }
}

/// 把 FB2 的一个元素转成 HTML 片段。
fn walk(
    node: &Node,
    out: &mut String,
    media: &HashMap<String, Media>,
    b: &mut Builder,
    seq: &mut usize,
) {
    let name = node.local();
    match name {
        "p" | "v" | "text-author" | "date" | "subtitle" | "strong" | "emphasis" | "strikethrough"
        | "code" | "sup" | "sub" | "cite" | "epigraph" | "annotation" | "poem" | "stanza"
        | "table" | "tr" | "td" | "th" | "style" => {
            let tag = match name {
                "subtitle" => "h3",
                "strong" => "b",
                "emphasis" => "em",
                "strikethrough" => "s",
                "code" => "code",
                "sup" => "sup",
                "sub" => "sub",
                "epigraph" | "annotation" | "cite" => "blockquote",
                "table" => "table",
                "tr" => "tr",
                "td" => "td",
                "th" => "th",
                _ => "p",
            };
            out.push('<');
            out.push_str(tag);
            out.push('>');
            walk_children(node, out, media, b, seq);
            out.push_str("</");
            out.push_str(tag);
            out.push('>');
        }
        "empty-line" => out.push_str("<p>&nbsp;</p>"),
        "image" => {
            if let Some(href) = node.attr_local("href") {
                let id = href.trim_start_matches('#');
                if let Some(m) = media.get(id) {
                    *seq += 1;
                    let key = formats::asset_key(*seq, &format!("img.{}", m.ext));
                    b.asset(key.clone(), m.bytes.clone());
                    out.push_str(&format!("<img src=\"{key}\"/>"));
                }
            }
        }
        "a" => {
            // 脚注 / 外链在纯文本阅读里没有跳转目标，只保留文字，避免死链
            walk_children(node, out, media, b, seq);
        }
        "title" | "section" | "binary" => {}
        _ => walk_children(node, out, media, b, seq),
    }
}

fn walk_children(
    node: &Node,
    out: &mut String,
    media: &HashMap<String, Media>,
    b: &mut Builder,
    seq: &mut usize,
) {
    if node.seq.is_empty() {
        out.push_str(&formats::esc(&node.text));
        for child in &node.children {
            walk(child, out, media, b, seq);
        }
        return;
    }
    for item in &node.seq {
        match item {
            SeqItem::Text(t) => out.push_str(&formats::esc(t)),
            SeqItem::Elem(i) => {
                if let Some(child) = node.children.get(*i) {
                    walk(child, out, media, b, seq);
                }
            }
        }
    }
}

// ---------------------------------------------------------------- FB3

/// FB3：zip 包，章节是包内的 XHTML 文件。
pub fn open_fb3(path: &Path) -> Result<FlatBook, String> {
    let mut zip = formats::open_zip_archive(path)?;
    let names: Vec<String> = formats::zip_names(&mut zip);

    // 包内若有 fb3 描述文件，先从它里面取书名
    let mut title = String::new();
    if let Some(fb3) = names
        .iter()
        .find(|n| n.to_ascii_lowercase().ends_with("/fb3") || n.to_ascii_lowercase() == "fb3")
    {
        if let Some(bytes) = formats::zip_entry(&mut zip, fb3) {
            let txt = util::decode_text(&bytes);
            let doc = xmlparse::parse(&txt);
            let mut v: Vec<&Node> = Vec::new();
            doc.find_all("book-title", &mut v);
            if let Some(t) = v.first() {
                title = t.deep_text().trim().to_string();
            }
        }
    }
    let stem = util::file_stem(&path.display().to_string());
    if title.is_empty() {
        title = stem.clone();
    }

    // 章节：包内 xhtml / html
    let mut chapters: Vec<String> = names
        .iter()
        .filter(|n| {
            let l = n.to_ascii_lowercase();
            (l.ends_with(".xhtml") || l.ends_with(".html") || l.ends_with(".htm")) && !n.ends_with('/')
        })
        .cloned()
        .collect();
    chapters.sort_by(|a, b| formats::natural_cmp(a, b));

    let mut b = Builder::new("FB3", title);
    let mut seq = 0usize;

    // 封面 / 图片资源都按需从包里取
    let cover = chapters
        .iter()
        .find_map(|n| {
            let l = n.to_ascii_lowercase();
            if l.contains("cover") && formats::is_image_name(&l) {
                formats::zip_entry(&mut zip, n.as_str())
            } else {
                None
            }
        })
        .or_else(|| {
            names.iter().find_map(|n| {
                let l = n.to_ascii_lowercase();
                if l.contains("cover") && formats::is_image_name(&l) {
                    formats::zip_entry(&mut zip, n.as_str())
                } else {
                    None
                }
            })
        });
    if let Some(c) = cover {
        b.cover(c);
    }

    for name in &chapters {
        let Some(bytes) = formats::zip_entry(&mut zip, name) else {
            continue;
        };
        let text = util::decode_text(&bytes);
        let lower = text.to_ascii_lowercase();
        let chapter_title = lower
            .find("<title")
            .and_then(|p| {
                let gt = text[p..].find('>')? + p;
                let end = lower[gt..].find("</title").map(|e| gt + e)?;
                Some(text[gt + 1..end].trim().to_string())
            })
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| format!("第 {} 节", seq + 1));

        // 图片：包内相对路径
        let base = util::parent_dir(name);
        let html = formats::rewrite_src(&text, &mut |src| {
            let s = src.trim();
            if s.is_empty() || s.starts_with("data:") || s.starts_with("http") {
                return None;
            }
            if s.starts_with('#') {
                return None;
            }
            let rel = util::percent_decode(s);
            let full = util::resolve_path(&base, &rel);
            let entry = formats::zip_find(&zip, &full)?;
            let bytes = formats::zip_entry(&mut zip, &entry)?;
            seq += 1;
            let key = formats::asset_key(seq, &entry);
            b.asset(key.clone(), bytes);
            Some(key)
        });
        b.chapter(chapter_title, 0, formats::html_doc("", &html));
    }

    if b.chapter_count() == 0 {
        return Err("FB3 中没有找到可阅读的 XHTML 章节".to_string());
    }
    b.finish(path)
}

/// 给自检用的最小 FB2 生成器。
pub fn sample_fb2(title: &str, chapters: &[(&str, &str)]) -> String {
    let mut s = String::new();
    s.push_str("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<FictionBook xmlns=\"http://www.gribuser.ru/xml/fictionbook/2.0\" xmlns:l=\"http://www.w3.org/1999/xlink\">\n");
    s.push_str("<description><title-info>");
    s.push_str(&format!("<book-title>{}</book-title>", formats::esc(title)));
    s.push_str("<author><first-name>测试</first-name><last-name>作者</last-name></author>");
    s.push_str("</title-info></description>\n<body>");
    for (t, body) in chapters {
        s.push_str("<section><title><p>");
        s.push_str(&formats::esc(t));
        s.push_str("</p></title>");
        for p in body.split("\n\n") {
            if p.trim().is_empty() {
                continue;
            }
            s.push_str(&format!("<p>{}</p>", formats::esc(p.trim())));
        }
        s.push_str("</section>");
    }
    s.push_str("</body>\n</FictionBook>\n");
    s
}

/// 给自检用的最小 HTML 生成器。
pub fn sample_html(title: &str, chapters: &[(&str, &str)]) -> String {
    let mut s = String::new();
    s.push_str("<!DOCTYPE html><html><head><meta charset=\"utf-8\">");
    s.push_str(&format!("<title>{}</title>", formats::esc(title)));
    s.push_str("<style>body{font-size:16pt;line-height:1.6}h1{font-size:20pt}</style></head><body>");
    for (t, body) in chapters {
        s.push_str(&format!("<h1>{}</h1>", formats::esc(t)));
        for p in body.split("\n\n") {
            if p.trim().is_empty() {
                continue;
            }
            s.push_str(&format!("<p>{}</p>", formats::esc(p.trim())));
        }
    }
    s.push_str("</body></html>\n");
    s
}

/// 给自检用的最小 RTF 生成器（纯 ASCII + `\uN` 中文转义）。
pub fn sample_rtf(title: &str, paragraphs: &[&str]) -> String {
    fn esc_rtf(s: &str) -> String {
        let mut out = String::new();
        for c in s.chars() {
            match c {
                '\\' => out.push_str("\\\\"),
                '{' => out.push_str("\\{"),
                '}' => out.push_str("\\}"),
                c if (c as u32) > 127 => {
                    let v = c as i32;
                    let signed = if v > 32767 { v - 65536 } else { v };
                    out.push_str(&format!("\\u{}\\'3f", signed));
                }
                c => out.push(c),
            }
        }
        out
    }
    let mut s = String::from("{\\rtf1\\ansi\\ansicpg936\\deff0{\\fonttbl{\\f0 SimSun;}}\n");
    s.push_str(&format!(
        "{{\\info{{\\title {}}}}}\n",
        esc_rtf(title)
    ));
    for (i, p) in paragraphs.iter().enumerate() {
        if i > 0 {
            s.push_str("\\par\n");
        }
        s.push_str(&esc_rtf(p));
    }
    s.push_str("\\par}\n");
    s
}

/// 给自检用的最小 TXT 生成器。
pub fn sample_txt(chapters: &[(&str, &str)]) -> String {
    let mut s = String::new();
    for (t, body) in chapters {
        s.push_str(t);
        s.push_str("\n\n");
        s.push_str(body.trim());
        s.push_str("\n\n");
    }
    s
}

/// 供 ODT 自检复用的正文段落 HTML。
pub fn paragraphs_html(paras: &[&str]) -> String {
    let mut s = String::new();
    for p in paras {
        s.push_str(&format!("<p>{}</p>", formats::esc(p)));
    }
    s
}

/// 供 ODT 自检复用的纯文本段落。
pub fn plain_paragraphs(paras: &[&str]) -> String {
    paras.join("\n")
}

/// 兜底：任何纯文本都能转成章节（ODT / PDB 等解析到纯文本时复用）。
pub fn chapters_from_plain_text(text: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut cur_title = "正文".to_string();
    let mut cur = String::new();
    for line in text.split('\n') {
        if crate::formats::plain::is_heading_line(line) {
            if !cur.trim().is_empty() {
                out.push((cur_title.clone(), cur.clone()));
            }
            cur_title = line.trim().to_string();
            cur.clear();
            continue;
        }
        cur.push_str(line);
        cur.push('\n');
    }
    if !cur.trim().is_empty() {
        out.push((cur_title, cur));
    }
    out.into_iter()
        .map(|(t, body)| (t, text_to_html(&body)))
        .collect()
}
