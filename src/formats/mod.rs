//! 多格式电子书解析入口。
//!
//! 所有非 EPUB 格式统一转换成 [`FlatBook`]：**章节 = 一段 HTML**，图片等资源放进
//! 「路径 → 字节」表。转换完成后走的仍是既有的 `html::parse_chapter` +
//! `pagination::build_doc_range`，因此分页、双栏、主题、快捷键、目录、进度、
//! 位置记忆对新格式自动生效，不需要任何新渲染体系。
//!
//! 0.3.4 起只保留 EPUB / TXT / MOBI / AZW3 四种格式（EPUB 走 [`crate::epub`]）：
//! * TXT：[`plain`] 自写章节识别与段落切分
//! * MOBI / AZW3：[`palm`] 自写 PalmDB 记录解析 + PalmDOC 解压 + MOBI/KF8 头解析
//!
//! 全部为纯 Rust 实现，**不依赖任何外部 dll / exe**，因此 Release 可以只有一个 exe。
//! PDF（pdfium.dll）、DjVu（ddjvu.exe）以及 FB2/FB3/ODT/CHM/DOC/XPS/漫画包等
//! 格式在 0.3.4 一并取消。

pub mod palm;
pub mod plain;

use std::collections::HashMap;
use std::io::Read;
use std::path::Path;

use crate::book::{FlatBook, Lazy};
use crate::epub::TocEntry;

/// 按扩展名分派到对应解析器。
pub fn open(path: &Path, ext: &str) -> Result<FlatBook, String> {
    match ext {
        "txt" => plain::open_txt(path),
        "mobi" => palm::open_mobi(path),
        "azw3" => palm::open_azw3(path),
        _ => Err(format!("暂不支持的格式：{ext}")),
    }
}

/// 章节构造器：负责把「标题 + HTML 片段」攒成 [`FlatBook`]。
pub struct Builder {
    format: &'static str,
    title: String,
    author: String,
    /// (章节标题, 目录层级（从 0 开始）, HTML)
    chapters: Vec<(String, usize, String)>,
    files: HashMap<String, Vec<u8>>,
    manifest: Vec<(String, String, String)>,
    media: crate::css::MediaProfile,
    cover: Option<Vec<u8>>,
    lazy: Option<Lazy>,
    /// 超大 TXT 的惰性源：有值时正文不进 `files`，按字节区间现读
    txt_src: Option<crate::book::TxtSource>,
}

impl Builder {
    pub fn new(format: &'static str, title: String) -> Self {
        Self {
            format,
            title,
            author: String::new(),
            chapters: Vec::new(),
            files: HashMap::new(),
            manifest: Vec::new(),
            media: crate::css::MediaProfile::Screen,
            cover: None,
            lazy: None,
            txt_src: None,
        }
    }

    /// 设定渲染档案（KF8 / Mobi7），决定 Kindle 私有 `@media` 分支的取舍。
    pub fn media(&mut self, media: crate::css::MediaProfile) {
        self.media = media;
    }

    pub fn author(&mut self, author: impl Into<String>) {
        let a = author.into();
        if !a.trim().is_empty() {
            self.author = a;
        }
    }

    pub fn cover(&mut self, bytes: Vec<u8>) {
        if self.cover.is_none() && !bytes.is_empty() {
            self.cover = Some(bytes);
        }
    }

    pub fn lazy(&mut self, lazy: Lazy) {
        self.lazy = Some(lazy);
    }

    /// 登记惰性 TXT 源：有值时章节 HTML 不落进内存，翻到才按字节区间解析。
    pub fn txt_source(&mut self, src: crate::book::TxtSource) {
        self.txt_src = Some(src);
    }

    /// 追加一章（`level` 用于生成多级目录）。
    pub fn chapter(&mut self, title: impl Into<String>, level: usize, html: impl Into<String>) {
        self.chapters.push((title.into(), level, html.into()));
    }

    /// 登记一个资源（图片等），返回它的资源键。
    pub fn asset(&mut self, key: impl Into<String>, bytes: Vec<u8>) -> String {
        let key = key.into();
        self.files.insert(key.clone(), bytes);
        key
    }

    /// 登记一个「可被样式/字体收集器读到」的资源：等价于 EPUB manifest 的一条。
    ///
    /// MOBI/AZW3 没有 OPF，但书内 CSS 与内嵌字体也要参与层叠与字体链，
    /// 所以这里同时写进资源表和清单，让 `book.manifest()` 能像 EPUB 一样被遍历。
    pub fn document(
        &mut self,
        key: impl Into<String>,
        media_type: impl Into<String>,
        bytes: Vec<u8>,
    ) -> String {
        let key = key.into();
        self.files.insert(key.clone(), bytes);
        if !self.manifest.iter().any(|(_, p, _)| p == &key) {
            // 与 EPUB manifest 保持同一元组约定：(id, path, media-type)
            let id = format!("doc{}", self.manifest.len() + 1);
            self.manifest.push((id, key.clone(), media_type.into()));
        }
        key
    }

    /// 资源键是否已登记。
    pub fn has_asset(&self, key: &str) -> bool {
        self.files.contains_key(key)
    }

    pub fn chapter_count(&self) -> usize {
        self.chapters.len()
    }

    pub fn finish(self, path: &Path) -> Result<FlatBook, String> {
        if self.chapters.is_empty() {
            return Err("没有解析出任何正文内容（文件可能是空的、加密的或结构异常）".to_string());
        }
        let mut files = self.files;
        let txt_src = self.txt_src;
        let mut spine: Vec<String> = Vec::with_capacity(self.chapters.len());
        let mut titles: Vec<String> = Vec::with_capacity(self.chapters.len());
        let mut items: Vec<(String, usize, usize)> = Vec::with_capacity(self.chapters.len());
        for (i, (title, level, html)) in self.chapters.into_iter().enumerate() {
            let key = format!("ch{i}");
            // 惰性 TXT 的章节正文不缓存：否则打开时又把整本塞回内存，前功尽弃。
            if txt_src.is_none() {
                files.insert(key.clone(), html.into_bytes());
            }
            spine.push(key);
            titles.push(title.clone());
            items.push((title, level, i));
        }
        let toc = toc_entries(&items);
        Ok(FlatBook {
            format: self.format,
            path: path.display().to_string(),
            title: self.title,
            author: self.author,
            spine,
            titles,
            toc,
            cover: self.cover,
            files,
            manifest: self.manifest,
            media: self.media,
            lazy: self.lazy,
            txt_src,
            cache_bytes: 0,
        })
    }
}

/// 由（标题，层级，章节下标）生成多级目录。
fn toc_entries(items: &[(String, usize, usize)]) -> Vec<TocEntry> {
    // 关键点：`lv < level` 一律结束本层，**不因当前层还空着就继续吞条目**。
    // 早先写成 `lv < level && !out.is_empty()`，扁平目录（全部 level=0）会被
    // 逐条塞进上一层的第一条里，目录看起来就成了「第 1 部分、空一格的第 2 部分、
    // 空两格的第 3 部分」的斜形阶梯。
    fn build(items: &[(String, usize, usize)], pos: &mut usize, level: usize) -> Vec<TocEntry> {
        let mut out: Vec<TocEntry> = Vec::new();
        while *pos < items.len() {
            let (title, lv, idx) = items[*pos].clone();
            if lv < level {
                break;
            }
            *pos += 1;
            let mut e = TocEntry {
                title,
                href: String::new(),
                anchor: String::new(),
                spine_index: Some(idx),
                children: Vec::new(),
            };
            e.children = build(items, pos, lv + 1);
            out.push(e);
        }
        out
    }
    let mut pos = 0usize;
    // 起点取第一条的层级，兼容「首条就是二级标题」的目录，避免整份目录被塞进
    // 一个并不存在的虚拟根节点里。
    let base = items.first().map(|x| x.1).unwrap_or(0);
    build(items, &mut pos, base)
}

/// HTML / XML 文本转义。
pub fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
    out
}

/// 纯文本 → 段落 HTML。
///
/// 中文小说几乎都是「一行一段」，所以每个非空行单独成段；空行只做分隔，
/// 连续的多个空行不再额外插入空段落（避免排版出现大片空白）。
pub fn text_to_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / 8);
    for line in text.split('\n') {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        out.push_str("<p>");
        out.push_str(&esc(t));
        out.push_str("</p>");
    }
    out
}

/// 包一层最小 HTML 外壳（正文解析只为取 `body` 内的内容和 `style`）。
pub fn html_doc(styles: &str, body: &str) -> String {
    format!(
        "<html><head><meta charset=\"utf-8\"/>{styles}</head><body>{body}</body></html>"
    )
}

/// 一页的章节 HTML：整幅图居中（漫画页、PDF / DjVu 页面共用）。
pub fn image_page_html(key: &str) -> String {
    html_doc(
        "",
        &format!("<div style=\"text-align:center\"><img src=\"{key}\"/></div>"),
    )
}

/// RGB/RGBA 原始像素 → PNG 字节（PDF / DjVu 渲染结果编码用）。
pub fn rgba_png(rgba: &[u8], w: i32, h: i32) -> Result<Vec<u8>, String> {
    use image::ImageEncoder;
    let mut out: Vec<u8> = Vec::with_capacity(rgba.len() / 8 + 1024);
    let enc = image::codecs::png::PngEncoder::new(&mut out);
    enc.write_image(rgba, w as u32, h as u32, image::ExtendedColorType::Rgba8)
        .map_err(|e| format!("页面图片编码失败：{e}"))?;
    Ok(out)
}

/// 把章节 HTML 里所有 `src="..."` 交给回调改写（用于把内嵌图片换成独立资源键）。
pub fn rewrite_src(html: &str, f: &mut dyn FnMut(&str) -> Option<String>) -> String {
    let bytes = html.as_bytes();
    let mut out = String::with_capacity(html.len() + 64);
    let mut i = 0usize;
    while i < bytes.len() {
        // 找 src= / xlink:href= （只处理我们自己生成的标签，够用）
        let rest = &html[i..];
        let hit = find_attr(rest);
        match hit {
            Some((pos, quote)) => {
                out.push_str(&rest[..pos]);
                let after = &rest[pos..];
                // after 以 `src="` 或 `src='` 开头
                let prefix_len = after.find(quote).map(|p| p + 1).unwrap_or(after.len());
                let (prefix, tail) = after.split_at(prefix_len);
                out.push_str(prefix);
                match tail.find(quote) {
                    Some(end) => {
                        let val = &tail[..end];
                        match f(val) {
                            Some(new_val) => out.push_str(&new_val),
                            None => out.push_str(val),
                        }
                        i += pos + prefix_len + end;
                    }
                    None => {
                        // 引号不闭合：原样保留剩余内容
                        out.push_str(tail);
                        i = bytes.len();
                    }
                }
            }
            None => {
                out.push_str(rest);
                break;
            }
        }
    }
    out
}

/// 在片段里找第一个 `src="` / `src='` / `xlink:href="`，返回（片段内偏移，引号）。
fn find_attr(s: &str) -> Option<(usize, char)> {
    let lower = s.to_ascii_lowercase();
    let mut best: Option<(usize, char)> = None;
    for key in ["src=\"", "src='"] {
        if let Some(p) = lower.find(key) {
            let q = if key.ends_with('"') { '"' } else { '\'' };
            // 避免把 `data-src=` 之类误当成源
            let prev = lower[..p].chars().next_back();
            let ok = !matches!(prev, Some(c) if c.is_ascii_alphanumeric() || c == '-' || c == '_');
            if ok && best.map(|(b, _)| p < b).unwrap_or(true) {
                best = Some((p, q));
            }
        }
    }
    best
}

/// 根据原始文件名与序号生成稳定的资源键（保留扩展名，便于按类型解码）。
pub fn asset_key(seq: usize, src: &str) -> String {
    let ext = Path::new(src)
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_else(|| "bin".to_string());
    format!("assets/{seq:05}.{ext}")
}

/// 按扩展名判断是否图片（漫画包筛选用）。
pub fn is_image_name(name: &str) -> bool {
    matches!(
        Path::new(name)
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default()
            .as_str(),
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp"
    )
}

/// Base64 解码（FB2 / ODT 的内嵌资源用；只依赖标准库）。
pub fn base64_decode(src: &str) -> Option<Vec<u8>> {
    let mut out: Vec<u8> = Vec::with_capacity(src.len() * 3 / 4 + 4);
    let mut buf: u32 = 0;
    let mut bits = 0u32;
    for b in src.bytes() {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            b'\n' | b'\r' | b' ' | b'\t' => continue,
            _ => return None,
        } as u32;
        buf = (buf << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    Some(out)
}

/// 读 zip 内某个条目的全部字节。
pub fn zip_entry(zip: &mut zip::ZipArchive<std::fs::File>, name: &str) -> Option<Vec<u8>> {
    let mut entry = zip.by_name(name).ok()?;
    let mut buf = Vec::with_capacity(entry.size() as usize);
    entry.read_to_end(&mut buf).ok()?;
    Some(buf)
}

/// 列出 zip 内全部条目名（顺序与包内一致）。
pub fn zip_names(zip: &zip::ZipArchive<std::fs::File>) -> Vec<String> {
    zip.file_names()
        .filter_map(|n| n.ok().map(|s| s.to_string()))
        .collect()
}

/// 大小写不敏感地在 zip 内找条目（不同工具写出的容器大小写很随意）。
pub fn zip_find(zip: &zip::ZipArchive<std::fs::File>, want: &str) -> Option<String> {
    let want_l = want.to_ascii_lowercase();
    zip_names(zip)
        .into_iter()
        .find(|n| n.to_ascii_lowercase() == want_l)
}

/// 打开 zip 包（带中文错误）。
pub fn open_zip_archive(path: &Path) -> Result<zip::ZipArchive<std::fs::File>, String> {
    let f = std::fs::File::open(path).map_err(|e| format!("打开压缩包失败：{e}"))?;
    zip::ZipArchive::new(f).map_err(|e| format!("压缩包解析失败（可能已损坏或加密）：{e}"))
}

/// 自然排序：`page2.jpg` 排在 `page10.jpg` 前面（漫画页序必须正确）。
pub fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let (mut i, mut j) = (0usize, 0usize);
    while i < ab.len() && j < bb.len() {
        if ab[i].is_ascii_digit() && bb[j].is_ascii_digit() {
            let (si, ei) = (i, digits_end(ab, i));
            let (sj, ej) = (j, digits_end(bb, j));
            let na: u128 = a[si..ei].parse().unwrap_or(0);
            let nb: u128 = b[sj..ej].parse().unwrap_or(0);
            match na.cmp(&nb) {
                std::cmp::Ordering::Equal => {
                    i = ei;
                    j = ej;
                    continue;
                }
                ord => return ord,
            }
        }
        match ab[i].to_ascii_lowercase().cmp(&bb[j].to_ascii_lowercase()) {
            std::cmp::Ordering::Equal => {
                i += 1;
                j += 1;
            }
            ord => return ord,
        }
    }
    (ab.len() - i).cmp(&(bb.len() - j))
}

fn digits_end(b: &[u8], from: usize) -> usize {
    let mut i = from;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat(n: usize) -> Vec<(String, usize, usize)> {
        (0..n).map(|i| (format!("第 {} 部分", i + 1), 0, i)).collect()
    }

    #[test]
    fn flat_levels_do_not_nest() {
        // 回归：全部 level=0 的扁平目录必须保持平铺，不能出现「斜形缩进」阶梯
        let out = toc_entries(&flat(4));
        assert_eq!(out.len(), 4);
        assert!(out.iter().all(|e| e.children.is_empty()));
        assert_eq!(out[2].title, "第 3 部分");
    }

    #[test]
    fn nested_levels_keep_hierarchy() {
        let items = vec![
            ("第一卷".to_string(), 0usize, 0usize),
            ("第一章".to_string(), 1, 1),
            ("第二章".to_string(), 1, 2),
            ("第二卷".to_string(), 0, 3),
        ];
        let out = toc_entries(&items);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].children.len(), 2);
        assert_eq!(out[1].title, "第二卷");
    }

    #[test]
    fn toc_starting_at_second_level_is_not_nested_under_ghost() {
        let items = vec![
            ("第一章".to_string(), 1usize, 0usize),
            ("第二章".to_string(), 1, 1),
        ];
        let out = toc_entries(&items);
        assert_eq!(out.len(), 2);
        assert!(out.iter().all(|e| e.children.is_empty()));
    }
}
