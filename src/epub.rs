//! EPUB 2 / EPUB 3 解析：zip 容器、`META-INF/container.xml`、OPF（manifest /
//! spine / metadata）、目录（nav.xhtml 优先，toc.ncx 兜底）、封面与资源读取。
//!
//! 设计要点：
//! * `ZipArchive` 需要独占可变借用，所以资源按需读取（`read_file`），不做全书预解压，
//!   以支持超大文件。
//! * 所有解析失败都转换为 `Result`，不 panic。

use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use zip::ZipArchive;

use crate::util;
use crate::xmlparse::{self, Node};

/// 目录条目。
#[derive(Debug, Clone, Default)]
pub struct TocEntry {
    pub title: String,
    /// 目标资源 zip 内路径（已去掉 fragment）；保留供锚点级跳转扩展
    #[allow(dead_code)]
    pub href: String,
    /// fragment（锚点），可能为空；保留供锚点级跳转扩展
    #[allow(dead_code)]
    pub anchor: String,
    /// 对应 spine 下标（解析失败的条目为 None，仍会显示但不可跳转）
    pub spine_index: Option<usize>,
    pub children: Vec<TocEntry>,
}

impl TocEntry {
    pub fn walk<'a>(&'a self, f: &mut impl FnMut(&'a TocEntry)) {
        f(self);
        for c in &self.children {
            c.walk(f);
        }
    }
}

pub struct Epub {
    /// 书籍在磁盘上的路径（用于最近列表展示）
    #[allow(dead_code)]
    pub path: String,
    zip: ZipArchive<BufReader<File>>,
    /// zip 内全部文件名（归一化后），用于大小写不敏感查找
    names: Vec<String>,
    pub title: String,
    pub author: String,
    pub publisher: String,
    pub language: String,
    pub description: String,
    /// spine 顺序的章节： (zip 路径, 线性标记)
    pub spine: Vec<String>,
    /// manifest: id -> (zip 路径, media-type)
    pub manifest: Vec<(String, String, String)>,
    pub toc: Vec<TocEntry>,
    pub cover: Option<Vec<u8>>,
    pub cover_media: String,
    /// 用于相对路径解析的 OPF 所在目录
    pub opf_dir: String,
}

impl Epub {
    /// 打开并解析 EPUB。
    pub fn open(path: &Path) -> Result<Epub, String> {
        let ext_ok = path
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase() == "epub")
            .unwrap_or(false);
        let file = File::open(path).map_err(|e| format!("无法打开文件：{e}"))?;
        let meta_len = file.metadata().map(|m| m.len()).unwrap_or(0);
        if meta_len == 0 {
            return Err("文件为空（0 字节），不是有效的 EPUB".to_string());
        }
        if !ext_ok {
            // 仍尝试解析，但给出提示（多数情况会失败）
        }
        let reader = BufReader::new(file);
        let mut zip = ZipArchive::new(reader).map_err(|e| {
            format!("不是有效的 EPUB（ZIP 容器解析失败）：{e}\n请确认文件未损坏，且确实是 epub 格式。")
        })?;

        let mut names: Vec<String> = Vec::new();
        for i in 0..zip.len() {
            if let Ok(f) = zip.by_index_raw(i) {
                if let Ok(name) = f.name() {
                    names.push(util::normalize(name.as_ref()));
                }
            }
        }
        if names.is_empty() {
            return Err("EPUB 容器内没有任何文件，文件可能已损坏".to_string());
        }

        let mut book = Epub {
            path: path.to_string_lossy().to_string(),
            zip,
            names,
            title: String::new(),
            author: String::new(),
            publisher: String::new(),
            language: String::new(),
            description: String::new(),
            spine: Vec::new(),
            manifest: Vec::new(),
            toc: Vec::new(),
            cover: None,
            cover_media: String::new(),
            opf_dir: String::new(),
        };

        let opf_path = book.find_opf()?;
        let opf_bytes = book
            .read_file(&opf_path)
            .ok_or_else(|| format!("读取 OPF 失败：{opf_path}"))?;
        let opf_text = util::decode_text(&opf_bytes);
        let doc = xmlparse::parse(&opf_text);

        book.opf_dir = util::parent_dir(&opf_path);
        book.parse_metadata(&doc);
        book.parse_manifest(&doc);
        book.parse_spine(&doc);
        if book.spine.is_empty() {
            return Err("EPUB 的 spine 为空，没有可阅读的章节".to_string());
        }
        book.parse_cover(&doc);
        book.parse_toc(&doc);
        if book.title.trim().is_empty() {
            book.title = path
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "未命名书籍".to_string());
        }
        Ok(book)
    }

    /// 通过 `META-INF/container.xml` 找到 OPF 路径。
    fn find_opf(&mut self) -> Result<String, String> {
        if let Some(bytes) = self.read_file("META-INF/container.xml") {
            let text = util::decode_text(&bytes);
            let doc = xmlparse::parse(&text);
            let mut roots: Vec<&Node> = Vec::new();
            doc.find_all("rootfile", &mut roots);
            if let Some(rf) = roots.first() {
                if let Some(fp) = rf.attr("full-path") {
                    let p = util::normalize(fp);
                    if !p.is_empty() {
                        return Ok(p);
                    }
                }
            }
        }
        // 兜底：扫描 zip 里任意 .opf
        let mut candidates: Vec<String> = self
            .names
            .iter()
            .filter(|n| n.to_lowercase().ends_with(".opf"))
            .cloned()
            .collect();
        candidates.sort();
        candidates
            .into_iter()
            .next()
            .ok_or_else(|| "EPUB 中找不到 OPF 文件（content.opf），文件可能损坏".to_string())
    }

    fn parse_metadata(&mut self, doc: &Node) {
        let mut metas: Vec<&Node> = Vec::new();
        doc.find_all("meta", &mut metas);
        for m in &metas {
            let name = m.attr("name").unwrap_or("");
            let property = m.attr("property").unwrap_or("");
            let content = m.attr("content").unwrap_or("");
            let text = m.text.trim().to_string();
            let value = if !content.is_empty() { content } else { &text };
            match (name, property) {
                ("cover", _) => {
                    self.cover_media = format!("meta:{value}");
                }
                (_, "dcterms:modified") | (_, "dcterms:date") => {}
                _ => {}
            }
        }
        let mut titles: Vec<&Node> = Vec::new();
        doc.find_all("title", &mut titles);
        if let Some(t) = titles.first() {
            self.title = t.deep_text().trim().to_string();
        }
        let mut creators: Vec<&Node> = Vec::new();
        doc.find_all("creator", &mut creators);
        let names: Vec<String> = creators
            .iter()
            .map(|n| n.deep_text().trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        self.author = names.join("、");
        let mut publishers: Vec<&Node> = Vec::new();
        doc.find_all("publisher", &mut publishers);
        if let Some(p) = publishers.first() {
            self.publisher = p.deep_text().trim().to_string();
        }
        let mut langs: Vec<&Node> = Vec::new();
        doc.find_all("language", &mut langs);
        if let Some(l) = langs.first() {
            self.language = l.deep_text().trim().to_string();
        }
        let mut descs: Vec<&Node> = Vec::new();
        doc.find_all("description", &mut descs);
        if let Some(d) = descs.first() {
            self.description = d.deep_text().trim().to_string();
        }
    }

    fn parse_manifest(&mut self, doc: &Node) {
        let mut items: Vec<&Node> = Vec::new();
        doc.find_all("item", &mut items);
        for item in items {
            let id = item.attr("id").unwrap_or("").to_string();
            let href = item.attr("href").unwrap_or("");
            let media = item.attr("media-type").unwrap_or("").to_string();
            if id.is_empty() || href.is_empty() {
                continue;
            }
            let full = util::resolve_path(&self.opf_dir, href);
            self.manifest.push((id, full, media));
        }
    }

    fn parse_spine(&mut self, doc: &Node) {
        let mut refs: Vec<&Node> = Vec::new();
        doc.find_all("itemref", &mut refs);
        for r in refs {
            let idref = r.attr("idref").unwrap_or("");
            if idref.is_empty() {
                continue;
            }
            if let Some((_, path, _)) = self.manifest.iter().find(|(id, _, _)| id == idref) {
                self.spine.push(path.clone());
            }
        }
    }

    fn parse_cover(&mut self, doc: &Node) {
        // 1) EPUB3：manifest item 带 properties="cover-image"
        let mut cover_id: Option<String> = None;
        let mut cover_path: Option<String> = None;
        let mut items: Vec<&Node> = Vec::new();
        doc.find_all("item", &mut items);
        for item in items {
            let props = item.attr("properties").unwrap_or("");
            if props.split_whitespace().any(|p| p == "cover-image") {
                let id = item.attr("id").unwrap_or("").to_string();
                if let Some((_, path, media)) = self.manifest.iter().find(|(mid, _, _)| *mid == id) {
                    cover_path = Some(path.clone());
                    self.cover_media = media.clone();
                }
            }
            if item.attr("id") == Some("cover-image") && cover_path.is_none() {
                let id = item.attr("id").unwrap_or("").to_string();
                if let Some((_, path, media)) = self.manifest.iter().find(|(mid, _, _)| *mid == id) {
                    cover_path = Some(path.clone());
                    self.cover_media = media.clone();
                }
            }
        }
        // 2) EPUB2：<meta name="cover" content="id">
        if cover_path.is_none() && self.cover_media.starts_with("meta:") {
            let id = self.cover_media.trim_start_matches("meta:").to_string();
            cover_id = Some(id);
        }
        if cover_path.is_none() {
            if let Some(id) = cover_id {
                if let Some((_, path, media)) = self.manifest.iter().find(|(mid, _, _)| *mid == id) {
                    cover_path = Some(path.clone());
                    self.cover_media = media.clone();
                }
            }
        }
        // 3) 兜底：manifest 中名字含 cover 的图片
        if cover_path.is_none() {
            if let Some((_, path, media)) = self.manifest.iter().find(|(id, path, media)| {
                media.starts_with("image")
                    && (id.to_lowercase().contains("cover")
                        || path.to_lowercase().contains("cover"))
            }) {
                cover_path = Some(path.clone());
                self.cover_media = media.clone();
            }
        }
        if let Some(p) = cover_path {
            self.cover = self.read_file(&p);
        }
    }

    fn parse_toc(&mut self, doc: &Node) {
        // EPUB3 nav.xhtml：manifest 中 properties 含 nav
        let mut nav_path: Option<String> = None;
        let mut items: Vec<&Node> = Vec::new();
        doc.find_all("item", &mut items);
        for item in items {
            let props = item.attr("properties").unwrap_or("");
            if props.split_whitespace().any(|p| p == "nav") {
                if let Some(href) = item.attr("href") {
                    nav_path = Some(util::resolve_path(&self.opf_dir, href));
                    break;
                }
            }
        }
        if let Some(p) = nav_path {
            if let Some(bytes) = self.read_file(&p) {
                let text = util::decode_text(&bytes);
                let nav_doc = xmlparse::parse(&text);
                let base = util::parent_dir(&p);
                self.toc = self.parse_nav(&nav_doc, &base);
            }
        }
        // 兜底 EPUB2 toc.ncx
        if self.toc.is_empty() {
            let mut ncx_path: Option<String> = None;
            let mut spines: Vec<&Node> = Vec::new();
            doc.find_all("spine", &mut spines);
            if let Some(sp) = spines.first() {
                if let Some(toc_id) = sp.attr("toc") {
                    if let Some((_, path, _)) = self.manifest.iter().find(|(id, _, _)| id == toc_id) {
                        ncx_path = Some(path.clone());
                    }
                }
            }
            if ncx_path.is_none() {
                ncx_path = self
                    .names
                    .iter()
                    .find(|n| n.to_lowercase().ends_with(".ncx"))
                    .cloned();
            }
            if let Some(p) = ncx_path {
                if let Some(bytes) = self.read_file(&p) {
                    let text = util::decode_text(&bytes);
                    let ncx = xmlparse::parse(&text);
                    let base = util::parent_dir(&p);
                    self.toc = self.parse_ncx(&ncx, &base);
                }
            }
        }
        // 全无目录时用 spine 生成
        if self.toc.is_empty() {
            self.toc = self
                .spine
                .iter()
                .enumerate()
                .map(|(i, href)| TocEntry {
                    title: format!("第 {} 节 · {}", i + 1, util::file_stem(href)),
                    href: href.clone(),
                    anchor: String::new(),
                    spine_index: Some(i),
                    children: Vec::new(),
                })
                .collect();
        }
    }

    fn parse_nav(&self, doc: &Node, base: &str) -> Vec<TocEntry> {
        // 取第一个 nav（优先 epub:type="toc"）
        let mut navs: Vec<&Node> = Vec::new();
        doc.find_all("nav", &mut navs);
        let nav = navs
            .iter()
            .find(|n| {
                n.attr("epub:type").unwrap_or("").contains("toc")
                    || n.attr("type").unwrap_or("").contains("toc")
            })
            .or_else(|| navs.first());
        let Some(nav) = nav else {
            return Vec::new();
        };
        let mut lists: Vec<&Node> = Vec::new();
        nav.find_all("ol", &mut lists);
        match lists.first() {
            Some(ol) => self.parse_nav_list(ol, base),
            None => Vec::new(),
        }
    }

    fn parse_nav_list(&self, ol: &Node, base: &str) -> Vec<TocEntry> {
        let mut out: Vec<TocEntry> = Vec::new();
        for li in ol.children_named("li") {
            let mut entries: Vec<TocEntry> = Vec::new();
            let mut anchor: Option<&Node> = None;
            let mut nested: Option<&Node> = None;
            for child in &li.children {
                match child.local() {
                    "a" => anchor = Some(child),
                    "span" => anchor = Some(child),
                    "ol" => nested = Some(child),
                    _ => {}
                }
            }
            if let Some(a) = anchor {
                let title = a.deep_text().trim().to_string();
                let href_raw = a.attr("href").unwrap_or("");
                let anchor_id = match href_raw.find('#') {
                    Some(i) => href_raw[i + 1..].to_string(),
                    None => String::new(),
                };
                let full = if href_raw.is_empty() {
                    String::new()
                } else {
                    util::resolve_path(base, href_raw)
                };
                entries.push(TocEntry {
                    title: if title.is_empty() { "（无标题）".into() } else { title },
                    spine_index: self.spine_index_of(&full),
                    href: full,
                    anchor: anchor_id,
                    children: Vec::new(),
                });
            }
            if let Some(ol2) = nested {
                let mut kids = self.parse_nav_list(ol2, base);
                if let Some(last) = entries.last_mut() {
                    last.children.append(&mut kids);
                } else {
                    entries.append(&mut kids);
                }
            }
            out.append(&mut entries);
        }
        out
    }

    fn parse_ncx(&self, doc: &Node, base: &str) -> Vec<TocEntry> {
        let mut points: Vec<&Node> = Vec::new();
        doc.find_all("navPoint", &mut points);
        // 只取顶层：路径层级最少的那些 navPoint
        let min_depth = points.iter().map(|p| p.path().matches('/').count()).min();
        let roots: Vec<&Node> = points
            .into_iter()
            .filter(|p| Some(p.path().matches('/').count()) == min_depth)
            .collect();
        roots
            .into_iter()
            .map(|p| self.ncx_point(p, base))
            .collect()
    }

    fn ncx_point(&self, point: &Node, base: &str) -> TocEntry {
        let label = point
            .children_named("navLabel")
            .into_iter()
            .next()
            .and_then(|l| l.children_named("text").into_iter().next())
            .map(|t| t.deep_text().trim().to_string())
            .unwrap_or_default();
        let src = point
            .children_named("content")
            .first()
            .and_then(|c| c.attr("src"))
            .unwrap_or("");
        let anchor = match src.find('#') {
            Some(i) => src[i + 1..].to_string(),
            None => String::new(),
        };
        let full = if src.is_empty() {
            String::new()
        } else {
            util::resolve_path(base, src)
        };
        let children = point
            .children_named("navPoint")
            .into_iter()
            .map(|c| self.ncx_point(c, base))
            .collect();
        TocEntry {
            title: if label.is_empty() {
                "（无标题）".into()
            } else {
                label
            },
            spine_index: self.spine_index_of(&full),
            href: full,
            anchor,
            children,
        }
    }

    fn spine_index_of(&self, href: &str) -> Option<usize> {
        if href.is_empty() {
            return None;
        }
        self.spine.iter().position(|s| s == href)
    }

    /// 按 zip 路径读取文件内容。查找时先精确匹配，再忽略大小写匹配。
    pub fn read_file(&mut self, path: &str) -> Option<Vec<u8>> {
        let key = util::normalize(path);
        let actual = if self.names.iter().any(|n| n == &key) {
            key
        } else {
            let lower = key.to_lowercase();
            self.names
                .iter()
                .find(|n| n.to_lowercase() == lower)
                .cloned()?
        };
        let mut file = self.zip.by_name(&actual).ok()?;
        let mut buf: Vec<u8> = Vec::new();
        match file.read_to_end(&mut buf) {
            Ok(_) => Some(buf),
            Err(_) => None,
        }
    }

    /// 章节标题：优先 CUE 目录标题，其次文件名。
    pub fn chapter_title(&self, index: usize) -> String {
        if let Some(href) = self.spine.get(index) {
            let mut found: Option<String> = None;
            for entry in &self.toc {
                entry.walk(&mut |e| {
                    if found.is_none() && e.spine_index == Some(index) {
                        found = Some(e.title.clone());
                    }
                });
            }
            if let Some(t) = found {
                return t;
            }
            return util::file_stem(href);
        }
        "正文".to_string()
    }
}

/// 快速判断文件是否可能是 EPUB（供打开文件时给出更友好的提示）。
pub fn looks_like_epub(path: &Path) -> bool {
    let Ok(file) = File::open(path) else {
        return false;
    };
    let mut buf = [0u8; 4];
    let mut reader = BufReader::new(file);
    matches!(reader.read_exact(&mut buf), Ok(())) && &buf == b"PK\x03\x04"
}
