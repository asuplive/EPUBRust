//! XPS / OpenXPS：ZIP 容器 + FixedDocumentSequence / FixedDocument / FixedPage。
//!
//! XPS 是「固定版式」文档：页面由 XAML 里的 `<Glyphs>`（一段带字号、坐标的文字）
//! 和 `<Path>` / `<ImageBrush>`（图形与图片）绘制出来，本身没有段落语义。这里把
//! 每一页的 Glyphs 按坐标重新拼回「行 → 段落」，再把标题行升级成 `h2`，图片作为
//! 独立资源插入，最终每页生成一个 HTML 章节，交给既有的 `html::parse_chapter` +
//! `pagination::build_doc_range`，于是分页 / 双栏 / 主题等能力对 XPS 同样生效。
//!
//! 纯 Rust 实现（zip 容器 + 自写 XAML 属性解析），不依赖任何外部 dll / exe。

use std::path::Path;

use crate::book::FlatBook;
use crate::formats::{self, Builder};
use crate::util;

/// 一页里的一行文字（由若干 Glyphs 拼成）。
struct Line {
    y: f32,
    size: f32,
    text: String,
    bold: bool,
    italic: bool,
}

/// 由若干行合成的一个段落。
struct Para {
    text: String,
    size: f32,
    bold: bool,
    italic: bool,
}

/// 一个 Glyphs 元素。
#[derive(Clone)]
struct Run {
    x: f32,
    y: f32,
    size: f32,
    text: String,
    bold: bool,
    italic: bool,
}

pub fn open(path: &Path) -> Result<FlatBook, String> {
    let mut zip = formats::open_zip_archive(path)?;
    let names = formats::zip_names(&zip);
    if names.is_empty() {
        return Err("XPS 包内没有任何条目（文件可能是空的或已损坏）".to_string());
    }

    // ---------------- 元数据：docProps/core.xml ----------------
    let mut title = String::new();
    let mut author = String::new();
    if let Some(core) = read_entry(&mut zip, &names, "docProps/core.xml") {
        let xml = util::decode_text(&core);
        title = tag_text(&xml, "dc:title");
        author = tag_text(&xml, "dc:creator");
        if author.is_empty() {
            author = tag_text(&xml, "cp:lastModifiedBy");
        }
    }
    if title.trim().is_empty() {
        title = util::file_stem(&path.to_string_lossy());
    }

    // ---------------- 页面清单：fdseq → fdoc → fpage ----------------
    let pages = page_list(&mut zip, &names);
    if pages.is_empty() {
        if names.iter().any(|n| n.to_ascii_lowercase().ends_with(".oxps")) {
            return Err("XPS 包内没有 FixedPage 页面（可能是 OpenXPS 变体或包结构不完整）".to_string());
        }
        return Err("XPS 包内没有找到 FixedPage 页面（缺少 .fdseq / .fdoc / .fpage 结构）".to_string());
    }

    // ---------------- 逐页排版 ----------------
    let mut b = Builder::new("XPS", title);
    b.author(author);
    let mut img_seq = 0usize;
    let mut cover_done = false;

    for (i, page) in pages.iter().enumerate() {
        let Some(bytes) = read_entry(&mut zip, &names, page) else {
            continue;
        };
        let xml = util::decode_text(&bytes);
        let (body, images) = page_body(&xml);

        let mut html = String::with_capacity(body.len() + 256);
        html.push_str(&body);

        for src in &images {
            let Some(data) = read_entry(&mut zip, &names, src) else {
                continue;
            };
            if data.is_empty() {
                continue;
            }
            if !cover_done {
                b.cover(data.clone());
                cover_done = true;
            }
            let key = formats::asset_key(img_seq + 1, src);
            img_seq += 1;
            b.asset(&key, data);
            html.push_str(&format!(
                "<div style=\"text-align:center\"><img src=\"{key}\"/></div>"
            ));
        }

        if html.trim().is_empty() {
            // 纯空白页（XPS 里常见空白封面 / 分隔页）：保留占位，避免页码错位。
            html.push_str("<p></p>");
        }

        let name = match body_title(&body) {
            Some(t) => t,
            None => format!("第 {} 页", i + 1),
        };
        b.chapter(name, 0, formats::html_doc("", &html));
    }

    if img_seq == 0 && b.chapter_count() == 0 {
        return Err("XPS 页面里既没有文字也没有图片（可能是纯矢量图形文档）".to_string());
    }
    b.finish(path)
}

// ---------------------------------------------------------------- 页面清单

/// 按 FixedDocumentSequence → FixedDocument → FixedPage 取页序；结构缺失时退回按名排序。
fn page_list(zip: &mut zip::ZipArchive<std::fs::File>, names: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();

    // 1) .fdseq 里有 <DocumentReference Source="..."/>
    let mut seqs: Vec<String> = names
        .iter()
        .filter(|n| n.to_ascii_lowercase().ends_with(".fdseq"))
        .cloned()
        .collect();
    seqs.sort_by(|a, b| formats::natural_cmp(a, b));
    let mut docs: Vec<String> = Vec::new();
    for s in &seqs {
        if let Some(bytes) = read_entry(zip, names, s) {
            let xml = util::decode_text(&bytes);
            for src in tag_attrs(&xml, "DocumentReference", "Source") {
                if let Some(real) = resolve(names, &src) {
                    docs.push(real);
                }
            }
        }
    }

    // 2) .fdoc 里有 <PageContent Source="..."/>
    if docs.is_empty() {
        docs = names
            .iter()
            .filter(|n| n.to_ascii_lowercase().ends_with(".fdoc"))
            .cloned()
            .collect();
        docs.sort_by(|a, b| formats::natural_cmp(a, b));
    }
    for d in &docs {
        if let Some(bytes) = read_entry(zip, names, d) {
            let xml = util::decode_text(&bytes);
            for src in tag_attrs(&xml, "PageContent", "Source") {
                if let Some(real) = resolve(names, &src) {
                    if !out.contains(&real) {
                        out.push(real);
                    }
                }
            }
        }
    }

    // 3) 结构缺失：所有 .fpage 按自然序
    if out.is_empty() {
        out = names
            .iter()
            .filter(|n| n.to_ascii_lowercase().ends_with(".fpage"))
            .cloned()
            .collect();
        out.sort_by(|a, b| formats::natural_cmp(a, b));
    }
    out
}

// ---------------------------------------------------------------- 单页排版

/// 把一页 XAML 排成 HTML 片段，并返回这页引用的图片路径。
fn page_body(xml: &str) -> (String, Vec<String>) {
    let mut runs: Vec<Run> = Vec::new();
    let mut images: Vec<String> = Vec::new();

    for tag in tags(xml, "Glyphs") {
        // 手写/自检样本用 `Unicode`；Word、XPS 打印驱动等真实生成器用 `UnicodeString`。
        let Some(uni) = attr(&tag, "Unicode").or_else(|| attr(&tag, "UnicodeString")) else {
            continue;
        };
        let text = unescape(&uni);
        if text.trim().is_empty() {
            continue;
        }
        let (mut x, mut y) = origin(&tag);
        let mut size = attr(&tag, "FontRenderingEmSize")
            .and_then(|v| v.trim().parse::<f32>().ok())
            .filter(|v| *v > 0.1)
            .unwrap_or(12.0);
        // 真实 XPS 常把整体缩放写在 RenderTransform（如 "0.714518,0,0,0.714518,0,0"），
        // 不还原会导致字号偏大、坐标错位。
        let (sx, sy, dx, dy) = render_transform(&tag);
        x = x * sx + dx;
        y = y * sy + dy;
        size *= sy;
        let sim = attr(&tag, "StyleSimulations")
            .unwrap_or_default()
            .to_ascii_lowercase();
        runs.push(Run {
            x,
            y,
            size,
            text,
            bold: sim.contains("bold"),
            italic: sim.contains("italic"),
        });
    }

    for tag in tags(xml, "ImageBrush") {
        if let Some(src) = attr(&tag, "ImageSource") {
            let src = src.trim().to_string();
            if !src.is_empty() && !images.contains(&src) {
                images.push(src);
            }
        }
    }

    if runs.is_empty() {
        return (String::new(), images);
    }

    let body_size = median_size(&runs);
    let lines = group_lines(runs);
    let paras = group_paras(lines);

    let mut html = String::with_capacity(paras.len() * 96);
    for p in &paras {
        let heading = p.size >= body_size * 1.35 && p.text.chars().count() <= 60;
        let (open, close) = if heading { ("<h2>", "</h2>") } else { ("<p>", "</p>") };
        let mut inner = formats::esc(&p.text);
        if p.bold {
            inner = format!("<b>{inner}</b>");
        }
        if p.italic {
            inner = format!("<i>{inner}</i>");
        }
        html.push_str(open);
        html.push_str(&inner);
        html.push_str(close);
    }
    (html, images)
}

/// 取这页第一行有意义的文字，作为章节标题。
fn body_title(body: &str) -> Option<String> {
    let mut start = 0usize;
    while let Some(p) = body[start..].find('<') {
        let abs = start + p;
        let Some(gt) = body[abs..].find('>') else { break };
        let tag_end = abs + gt + 1;
        if body[abs + 1..].starts_with("h2") || body[abs + 1..].starts_with("p") {
            if let Some(close) = body[tag_end..].find("</") {
                let text = strip_tags(&body[tag_end..tag_end + close]);
                let t = text.trim();
                if !t.is_empty() {
                    let chars: String = t.chars().take(40).collect();
                    return Some(chars);
                }
            }
        }
        start = tag_end;
        if start >= body.len() {
            break;
        }
    }
    None
}

fn median_size(runs: &[Run]) -> f32 {
    let mut sizes: Vec<f32> = runs.iter().map(|r| r.size).collect();
    sizes.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    sizes[sizes.len() / 2]
}

/// 按 y 坐标聚成行，行内按 x 排序并用字宽估算决定是否补空格。
fn group_lines(mut runs: Vec<Run>) -> Vec<Line> {
    // XPS 的 y 轴向下增长：y 越小越靠上，因此按 y 升序排（从上到下）。
    runs.sort_by(|a, b| {
        a.y.partial_cmp(&b.y)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.x.partial_cmp(&b.x).unwrap_or(std::cmp::Ordering::Equal))
    });
    let mut lines: Vec<Vec<Run>> = Vec::new();
    for r in runs {
        let mut placed = false;
        if let Some(last) = lines.last_mut() {
            let base = last.first().map(|f| f.y).unwrap_or(r.y);
            let tol = (r.size.max(last[0].size) * 0.5).max(2.0);
            if (base - r.y).abs() <= tol {
                last.push(r.clone());
                placed = true;
            }
        }
        if !placed {
            lines.push(vec![r]);
        }
    }

    let mut out: Vec<Line> = Vec::with_capacity(lines.len());
    for mut group in lines {
        group.sort_by(|a, b| a.x.partial_cmp(&b.x).unwrap_or(std::cmp::Ordering::Equal));
        let y = group.first().map(|r| r.y).unwrap_or(0.0);
        let size = group
            .iter()
            .map(|r| r.size)
            .fold(0.0f32, |a, b| if b > a { b } else { a });
        let bold = group.iter().all(|r| r.bold);
        let italic = group.iter().all(|r| r.italic);
        let mut text = String::new();
        let mut prev_end: Option<f32> = None;
        for r in &group {
            if let Some(pe) = prev_end {
                if r.x - pe > r.size * 0.28 {
                    text.push(' ');
                }
            }
            text.push_str(&r.text);
            prev_end = Some(r.x + run_width(&r.text, r.size));
        }
        let text = collapse_ws(&text);
        if text.is_empty() {
            continue;
        }
        out.push(Line { y, size, text, bold, italic });
    }
    out
}

/// 行合成段落：行距明显变大处断开（XPS 没有段落标记，只能靠行距判断）。
fn group_paras(lines: Vec<Line>) -> Vec<Para> {
    let mut out: Vec<Para> = Vec::new();
    let mut cur: Option<Para> = None;
    let mut prev_y: Option<f32> = None;
    let mut prev_size = 12.0f32;

    for l in lines {
        let new_para = match prev_y {
            None => true,
            Some(py) => {
                // 正常情况是自上而下（l.y 更大），取正向差值；方向异常时退回绝对值
                let gap = if l.y >= py { l.y - py } else { py - l.y };
                // 行距超过 1.55 倍字号即视为段落间隔
                gap > prev_size * 1.55 || (l.size - prev_size).abs() > prev_size * 0.18
            }
        };
        if new_para {
            if let Some(p) = cur.take() {
                out.push(p);
            }
            cur = Some(Para {
                text: l.text.clone(),
                size: l.size,
                bold: l.bold,
                italic: l.italic,
            });
        } else if let Some(p) = cur.as_mut() {
            // 中文直接接，西文补空格
            let need_space = p
                .text
                .chars()
                .next_back()
                .map(|c| c.is_ascii_alphanumeric())
                .unwrap_or(false)
                && l.text.chars().next().map(|c| c.is_ascii_alphanumeric()).unwrap_or(false);
            if need_space {
                p.text.push(' ');
            }
            p.text.push_str(&l.text);
            p.bold = p.bold && l.bold;
            p.italic = p.italic && l.italic;
        }
        prev_y = Some(l.y);
        prev_size = l.size;
    }
    if let Some(p) = cur {
        out.push(p);
    }
    out
}

fn run_width(text: &str, size: f32) -> f32 {
    text.chars()
        .map(|c| if (c as u32) >= 0x2E80 { size } else { size * 0.5 })
        .sum()
}

fn collapse_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut space = false;
    for c in s.chars() {
        if c.is_whitespace() {
            space = true;
            continue;
        }
        if space && !out.is_empty() {
            out.push(' ');
        }
        space = false;
        out.push(c);
    }
    out
}

fn strip_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut depth = false;
    for c in s.chars() {
        match c {
            '<' => depth = true,
            '>' => depth = false,
            _ if !depth => out.push(c),
            _ => {}
        }
    }
    out
}

// ---------------------------------------------------------------- 包内路径

/// 把包内相对路径规整成 zip 条目名风格：去首斜杠、反斜杠归一、百分号解码。
fn normalize_name(s: &str) -> String {
    let s = s.trim().replace('\\', "/");
    let s = s.trim_start_matches('/');
    util::percent_decode(s)
}

/// 在条目表里大小写不敏感地定位某个引用路径。
fn resolve(names: &[String], want: &str) -> Option<String> {
    let base = normalize_name(want.split('#').next().unwrap_or(want));
    if base.is_empty() {
        return None;
    }
    names
        .iter()
        .find(|n| normalize_name(n).eq_ignore_ascii_case(&base))
        .cloned()
}

/// 读一个包内条目（大小写不敏感）。
fn read_entry(
    zip: &mut zip::ZipArchive<std::fs::File>,
    names: &[String],
    want: &str,
) -> Option<Vec<u8>> {
    let real = resolve(names, want)?;
    formats::zip_entry(zip, &real)
}

// ---------------------------------------------------------------- XAML 文本工具

/// 依次取出所有指定标签的完整开标签文本（含属性）。
fn tags<'a>(xml: &'a str, name: &str) -> Vec<String> {
    let lower = xml.to_ascii_lowercase();
    let key = format!("<{}", name.to_ascii_lowercase());
    let mut out: Vec<String> = Vec::new();
    let mut from = 0usize;
    while let Some(p) = lower[from..].find(&key) {
        let start = from + p;
        let after = &lower[start + key.len()..];
        // 标签名后必须是空白或 '>' 或 '/'，避免 <GlyphsXxx 误命中
        let ok = after
            .chars()
            .next()
            .map(|c| c.is_whitespace() || c == '>' || c == '/')
            .unwrap_or(false);
        if !ok {
            from = start + key.len();
            continue;
        }
        let Some(end) = xml[start..].find('>') else { break };
        out.push(xml[start..start + end + 1].to_string());
        from = start + end + 1;
    }
    out
}

/// 取指定标签里某个属性的所有取值。
fn tag_attrs(xml: &str, tag: &str, attr_name: &str) -> Vec<String> {
    tags(xml, tag)
        .iter()
        .filter_map(|t| attr(t, attr_name))
        .collect()
}

/// 取标签内某个属性的值（允许 `"` 或 `'`，属性名大小写不敏感）。
fn attr(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let key = format!("{}=", name.to_ascii_lowercase());
    let mut from = 0usize;
    while let Some(p) = lower[from..].find(&key) {
        let start = from + p;
        let prev = lower[..start].chars().next_back();
        let ok = matches!(
            prev,
            None | Some(' ') | Some('\t') | Some('\n') | Some('\r') | Some('<') | Some('/')
        );
        if ok {
            let rest = tag[start + key.len()..].trim_start();
            if let Some(q) = rest.chars().next() {
                if q == '"' || q == '\'' {
                    let body = &rest[1..];
                    if let Some(end) = body.find(q) {
                        return Some(body[..end].to_string());
                    }
                }
            }
        }
        from = start + key.len();
    }
    None
}

/// `Origin="x,y"`；真实生成器常写成 `OriginX` / `OriginY` 两个属性。
fn origin(tag: &str) -> (f32, f32) {
    if let Some(o) = attr(tag, "Origin") {
        let mut parts = o.split(',');
        let x = parts
            .next()
            .and_then(|v| v.trim().parse::<f32>().ok())
            .unwrap_or(0.0);
        let y = parts
            .next()
            .and_then(|v| v.trim().parse::<f32>().ok())
            .unwrap_or(0.0);
        return (x, y);
    }
    let x = attr(tag, "OriginX")
        .and_then(|v| v.trim().parse::<f32>().ok())
        .unwrap_or(0.0);
    let y = attr(tag, "OriginY")
        .and_then(|v| v.trim().parse::<f32>().ok())
        .unwrap_or(0.0);
    (x, y)
}

/// `RenderTransform="a,b,c,d,e,f"` → 缩放 (sx, sy) 与平移 (dx, dy)。
///
/// 只取对角缩放和平移：XPS 里 Glyphs 的 RenderTransform 实际只用到等比缩放，
/// 旋转/斜切（b、c）保持忽略，避免把文字排歪。
fn render_transform(tag: &str) -> (f32, f32, f32, f32) {
    let Some(t) = attr(tag, "RenderTransform") else {
        return (1.0, 1.0, 0.0, 0.0);
    };
    let v: Vec<f32> = t
        .split(|c| c == ',' || c == ' ')
        .filter(|s| !s.trim().is_empty())
        .filter_map(|s| s.trim().parse::<f32>().ok())
        .collect();
    if v.len() < 6 {
        return (1.0, 1.0, 0.0, 0.0);
    }
    let (a, d) = (v[0], v[3]);
    let (e, f) = (v[4], v[5]);
    let sx = if a.abs() > 0.01 && a.abs() < 100.0 { a } else { 1.0 };
    let sy = if d.abs() > 0.01 && d.abs() < 100.0 { d } else { 1.0 };
    (sx, sy, e, f)
}

/// 取 `<tag>文本</tag>`。
fn tag_text(xml: &str, tag: &str) -> String {
    let lower = xml.to_ascii_lowercase();
    let open = format!("<{}", tag.to_ascii_lowercase());
    let close = format!("</{}>", tag.to_ascii_lowercase());
    let Some(p) = lower.find(&open) else {
        return String::new();
    };
    let Some(gt) = xml[p..].find('>') else {
        return String::new();
    };
    let body_start = p + gt + 1;
    let Some(end) = lower[body_start..].find(&close) else {
        return String::new();
    };
    unescape(xml[body_start..body_start + end].trim())
}

fn unescape(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(p) = rest.find('&') {
        out.push_str(&rest[..p]);
        let tail = &rest[p..];
        let Some(semi) = tail.find(';') else {
            out.push_str(tail);
            return out;
        };
        let ent = &tail[1..semi];
        match ent {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            "nbsp" => out.push(' '),
            _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                if let Ok(v) = u32::from_str_radix(&ent[2..], 16) {
                    if let Some(c) = char::from_u32(v) {
                        out.push(c);
                    }
                }
            }
            _ if ent.starts_with('#') => {
                if let Ok(v) = ent[1..].parse::<u32>() {
                    if let Some(c) = char::from_u32(v) {
                        out.push(c);
                    }
                }
            }
            _ => {
                out.push('&');
                out.push_str(ent);
                out.push(';');
            }
        }
        rest = &tail[semi + 1..];
    }
    out.push_str(rest);
    out
}

// ---------------------------------------------------------------- 样本生成

/// 自检用：把若干页（页名，FixedPage XAML）打成最小可用的 XPS 包。
pub fn build_sample_xps(pages: &[(String, String)]) -> Vec<u8> {
    use std::io::Write;
    let mut buf: Vec<u8> = Vec::new();
    {
        let mut zw = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
        let opts: zip::write::FileOptions<'_, '_, ()> =
            zip::write::FileOptions::default().compression_method(zip::CompressionMethod::Stored);

        let seq = String::from(
            "<FixedDocumentSequence xmlns=\"http://schemas.microsoft.com/xps/2005/06\"><DocumentReference Source=\"Documents/1/FixedDoc.fdoc\"/></FixedDocumentSequence>",
        );
        let mut fdoc = String::from(
            "<FixedDocument xmlns=\"http://schemas.microsoft.com/xps/2005/06\">",
        );
        for (name, _) in pages {
            fdoc.push_str(&format!(
                "<PageContent Source=\"Documents/1/Pages/{name}\"/>"
            ));
        }
        fdoc.push_str("</FixedDocument>");

        let entries: Vec<(String, Vec<u8>)> = vec![
            (
                "[Content_Types].xml".to_string(),
                b"<?xml version=\"1.0\" encoding=\"utf-8\"?><Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\"><Default Extension=\"fdseq\" ContentType=\"application/vnd.ms-package.xps-fixeddocumentsequence+xml\"/><Default Extension=\"fdoc\" ContentType=\"application/vnd.ms-package.xps-fixeddocument+xml\"/><Default Extension=\"fpage\" ContentType=\"application/vnd.ms-package.xps-fixedpage+xml\"/><Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/><Default Extension=\"xml\" ContentType=\"application/xml\"/></Types>".to_vec(),
            ),
            (
                "_rels/.rels".to_string(),
                b"<?xml version=\"1.0\" encoding=\"utf-8\"?><Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"R1\" Type=\"http://schemas.microsoft.com/xps/2005/06/fixedrepresentation\" Target=\"FixedDocSeq.fdseq\"/></Relationships>".to_vec(),
            ),
            (
                "docProps/core.xml".to_string(),
                format!(
                    "<?xml version=\"1.0\" encoding=\"utf-8\"?><cp:coreProperties xmlns:cp=\"http://schemas.openxmlformats.org/package/2006/metadata/core-properties\" xmlns:dc=\"http://purl.org/dc/elements/1.1/\"><dc:title>{}</dc:title></cp:coreProperties>",
                    formats::esc("多格式自检样本")
                )
                .into_bytes(),
            ),
            ("FixedDocSeq.fdseq".to_string(), seq.into_bytes()),
            ("Documents/1/FixedDoc.fdoc".to_string(), fdoc.into_bytes()),
        ];
        let mut all = entries;
        for (name, xaml) in pages {
            all.push((format!("Documents/1/Pages/{name}"), xaml.clone().into_bytes()));
        }
        for (fname, data) in all {
            zw.start_file(fname, opts).expect("XPS 样本写入失败");
            zw.write_all(&data).expect("XPS 样本写入失败");
        }
        zw.finish().expect("XPS 样本写入失败");
    }
    buf
}

/// 自检用：生成一页 FixedPage XAML（含标题、正文与可选图片）。
pub fn sample_page(title: &str, body: &[&str], image: Option<&str>) -> String {
    let mut x = String::from(
        "<FixedPage xmlns=\"http://schemas.microsoft.com/xps/2005/06\" Width=\"816\" Height=\"1056\">",
    );
    let esc = |s: &str| formats::esc(s);
    x.push_str(&format!(
        "<Glyphs Origin=\"72,80\" FontRenderingEmSize=\"24\" StyleSimulations=\"BoldSimulation\" Unicode=\"{}\"/>",
        esc(title)
    ));
    let mut y = 130;
    for line in body {
        x.push_str(&format!(
            "<Glyphs Origin=\"72,{y}\" FontRenderingEmSize=\"14\" Unicode=\"{}\"/>",
            esc(line)
        ));
        y += 24;
    }
    if let Some(img) = image {
        x.push_str(&format!(
            "<Path Data=\"M 72,{y} L 400,{y} L 400,{z} L 72,{z} Z\"><Path.Fill><ImageBrush ImageSource=\"{img}\"/></Path.Fill></Path>",
            y = y + 10,
            z = y + 200
        ));
    }
    x.push_str("</FixedPage>");
    x
}
