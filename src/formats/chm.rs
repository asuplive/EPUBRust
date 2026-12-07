//! CHM（Compiled HTML Help）：ITSF 容器 + LZX 解压 + 内部 HTML。
//!
//! CHM 本质是「一个被压缩的网站」：ITSF/ITSP 目录树索引包内文件，正文是 HTML，
//! 页面里的图片也是包内文件。这里用纯 Rust 的 `libchm` 解容器（自带的 LZX 解压，
//! 不需要 hhctrl.ocx / 7z.exe 之类的任何外部 dll 或 exe），然后：
//!
//! 1. 从 `/#SYSTEM` 里取书名与默认首页；
//! 2. 有 `.hhc` 站点地图就按它生成目录（含层级），没有就按 HTML 文件自然顺序；
//! 3. 每个页面抽 `<body>`、收集 `<style>`、把 `src` 指向的包内图片登记成资源，
//!    交给既有的 `html::parse_chapter` + `pagination::build_doc_range`。
//!
//! 于是分页 / 双栏 / 主题 / 目录 / 进度对新格式自动生效，不需要新的渲染体系。

use std::collections::HashMap;
use std::path::Path;

use libchm::{ChmFile, EntrySel};

use crate::book::FlatBook;
use crate::formats::{self, Builder};
use crate::util;

pub fn open(path: &Path) -> Result<FlatBook, String> {
    let mut chm = ChmFile::open(path)
        .map_err(|e| format!("CHM 容器解析失败（文件可能已损坏、被截断或加密）：{e}"))?;

    // ---------------- 包内文件表（大小写不敏感） ----------------
    let mut files: Vec<String> = Vec::new();
    match chm.entries(EntrySel::NORMAL | EntrySel::FILES) {
        Ok(list) => {
            for e in list {
                if e.is_file() {
                    files.push(e.path.clone());
                }
            }
        }
        Err(err) => return Err(format!("CHM 目录读取失败：{err}")),
    }
    let mut index: HashMap<String, String> = HashMap::new();
    for f in &files {
        index.entry(norm(f)).or_insert_with(|| f.clone());
    }

    // ---------------- 元信息：/#SYSTEM ----------------
    let mut title = String::new();
    if let Some(bytes) = read_inner(&mut chm, &index, "/#SYSTEM") {
        let sys = util::decode_text(&bytes);
        title = ini_value(&sys, "Title").unwrap_or_default();
    }
    if title.trim().is_empty() {
        title = util::file_stem(&path.display().to_string());
    }

    // ---------------- 正文页面 ----------------
    let mut pages: Vec<String> = files.iter().filter(|f| is_html(f)).cloned().collect();
    pages.sort_by(|a, b| formats::natural_cmp(a, b));
    if pages.is_empty() {
        return Err("CHM 里没有可显示的 HTML 页面（可能只包含索引或图片）".to_string());
    }

    // ---------------- 目录：.hhc 站点地图 ----------------
    let mut toc: Vec<(String, usize, String)> = Vec::new();
    if let Some(hhc) = files.iter().find(|f| f.to_ascii_lowercase().ends_with(".hhc")) {
        if let Some(bytes) = read_inner(&mut chm, &index, hhc) {
            let text = util::decode_text(&bytes);
            for (name, level, local) in parse_hhc(&text) {
                let clean = local.split('#').next().unwrap_or("").trim();
                if clean.is_empty() {
                    continue;
                }
                let target = resolve_path("/", clean);
                if let Some(real) = index.get(&norm(&target)) {
                    let real = real.clone();
                    if is_html(&real) {
                        toc.push((name, level, real));
                    }
                }
            }
        }
    }

    // 目录里没提到的页面追加在后面，保证内容完整
    let mut ordered: Vec<(String, usize, String)> = toc;
    let mut seen: HashMap<String, ()> = HashMap::new();
    for (_, _, p) in &ordered {
        seen.insert(norm(p), ());
    }
    for p in &pages {
        if seen.contains_key(&norm(p)) {
            continue;
        }
        ordered.push((String::new(), 0, p.clone()));
    }

    let mut b = Builder::new("CHM", title);
    let mut asset_seq = 0usize;
    let mut cover_done = false;
    let mut made = 0usize;

    for (i, (name, level, page)) in ordered.iter().enumerate() {
        let Some(bytes) = read_inner(&mut chm, &index, page) else {
            continue;
        };
        if bytes.is_empty() {
            continue;
        }
        let text = util::decode_text(&bytes);
        if text.trim().is_empty() {
            continue;
        }

        let lower = text.to_ascii_lowercase();
        let styles = collect_styles(&text, &lower);
        let body = slice_body(&text, &lower);
        let body = strip_script(body);

        let html = formats::rewrite_src(&body, &mut |src| {
            let s = src.trim();
            if s.is_empty() {
                return None;
            }
            let low = s.to_ascii_lowercase();
            if low.starts_with("http://") || low.starts_with("https://") {
                return Some(String::new());
            }
            if low.starts_with("data:") {
                let (meta, data) = s.split_once(',')?;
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
                asset_seq += 1;
                let key = formats::asset_key(asset_seq, &format!("inline.{ext}"));
                b.asset(key.clone(), bytes);
                return Some(key);
            }
            let target = resolve_path(page, &util::percent_decode(s));
            let real = index.get(&norm(&target))?.clone();
            let data = read_inner(&mut chm, &index, &real)?;
            if data.is_empty() {
                return None;
            }
            if !cover_done && data.len() > 1024 {
                b.cover(data.clone());
                cover_done = true;
            }
            asset_seq += 1;
            let key = formats::asset_key(asset_seq, &real);
            b.asset(key.clone(), data);
            Some(key)
        });

        let chapter_title = if name.trim().is_empty() {
            page_title(&text, &lower, page, i + 1)
        } else {
            name.clone()
        };
        b.chapter(chapter_title, *level, formats::html_doc(&styles, &html));
        made += 1;
    }

    if made == 0 {
        return Err("CHM 里的页面都没有可提取的正文（可能全部是脚本或二进制资源）".to_string());
    }
    b.finish(path)
}

// ---------------------------------------------------------------- 包内读取

/// CHM 内部路径归一：去首斜杠、反斜杠转正斜杠、小写化用于查表。
fn norm(p: &str) -> String {
    let mut s = p.trim().replace('\\', "/");
    while let Some(rest) = s.strip_prefix('/') {
        s = rest.to_string();
    }
    s.to_ascii_lowercase()
}

/// 相对路径解析：`base` 是当前页面在包内的绝对路径。
fn resolve_path(base: &str, src: &str) -> String {
    let src = src.replace('\\', "/");
    let src = src.split('#').next().unwrap_or("");
    let src = src.split('?').next().unwrap_or("");
    if src.starts_with('/') {
        return format!("/{}", norm(src));
    }
    let mut parts: Vec<&str> = base
        .rsplit_once('/')
        .map(|(dir, _)| dir)
        .unwrap_or("")
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    for seg in src.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    format!("/{}", parts.join("/"))
}

fn read_inner(
    chm: &mut ChmFile,
    index: &HashMap<String, String>,
    want: &str,
) -> Option<Vec<u8>> {
    let real = index.get(&norm(want))?.clone();
    chm.read_path(&real).ok()
}

fn is_html(p: &str) -> bool {
    let l = p.to_ascii_lowercase();
    l.ends_with(".htm") || l.ends_with(".html") || l.ends_with(".xhtml")
}

// ---------------------------------------------------------------- 元信息

/// `/#SYSTEM` 是 INI 文本，取某个键的值。
fn ini_value(text: &str, key: &str) -> Option<String> {
    let want = key.to_ascii_lowercase();
    for line in text.split(['\n', '\r']) {
        let line = line.trim();
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        if k.trim().to_ascii_lowercase() == want {
            let v = v.trim().to_string();
            if !v.is_empty() {
                return Some(v);
            }
        }
    }
    None
}

// ---------------------------------------------------------------- .hhc 目录

/// 解析 CHM 站点地图（.hhc）：按 `<UL>` 嵌套得到层级，`OBJECT` 里的
/// `Name` / `Local` 参数给出标题与目标页面。
fn parse_hhc(text: &str) -> Vec<(String, usize, String)> {
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut out: Vec<(String, usize, String)> = Vec::new();
    let mut level = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            // 逐字符推进，避免 index 落在多字节 UTF-8 字符内部导致切片 panic
            i += step(text, i);
            continue;
        }
        let rest = &lower[i..];
        if rest.starts_with("<ul") {
            level += 1;
            i += 3;
            continue;
        }
        if rest.starts_with("</ul") {
            level = level.saturating_sub(1);
            i += 4;
            continue;
        }
        if rest.starts_with("<object") {
            let Some(gt) = text[i..].find('>') else { break };
            let block_start = i + gt + 1;
            let Some(end_rel) = lower[block_start..].find("</object") else {
                break;
            };
            let block = &text[block_start..block_start + end_rel];
            let block_l = &lower[block_start..block_start + end_rel];
            let name = param_value(block, block_l, "name");
            let local = param_value(block, block_l, "local");
            if let (Some(name), Some(local)) = (name, local) {
                let n = name.trim().to_string();
                if !n.is_empty() {
                    out.push((n, level.saturating_sub(1), local.trim().to_string()));
                }
            }
            i = block_start + end_rel + 8;
            continue;
        }
        i += 1;
    }
    out
}

/// 取 `<param name="X" value="Y">` 里的 Y。
fn param_value(block: &str, block_l: &str, want: &str) -> Option<String> {
    let mut from = 0usize;
    while let Some(p) = block_l[from..].find("<param") {
        let start = from + p;
        let Some(gt) = block[start..].find('>') else { return None };
        let tag = &block[start..start + gt + 1];
        let tag_l = &block_l[start..start + gt + 1];
        let name = plain_attr(tag, tag_l, "name");
        if name.map(|n| n.trim().eq_ignore_ascii_case(want)).unwrap_or(false) {
            if let Some(v) = plain_attr(tag, tag_l, "value") {
                return Some(v);
            }
        }
        from = start + gt + 1;
    }
    None
}

fn plain_attr(tag: &str, tag_l: &str, name: &str) -> Option<String> {
    let key = format!("{}=", name.to_ascii_lowercase());
    let mut from = 0usize;
    while let Some(p) = tag_l[from..].find(&key) {
        let start = from + p;
        let prev = tag_l[..start].chars().next_back();
        let ok = matches!(prev, None | Some(' ') | Some('\t') | Some('\n') | Some('\r') | Some('<'));
        if ok {
            let rest = tag[start + key.len()..].trim_start();
            if let Some(q) = rest.chars().next() {
                if q == '"' || q == '\'' {
                    let body = &rest[1..];
                    if let Some(end) = body.find(q) {
                        return Some(decode_entities(&body[..end]));
                    }
                }
            }
        }
        from = start + key.len();
    }
    None
}

// ---------------------------------------------------------------- HTML 处理

fn collect_styles(text: &str, lower: &str) -> String {
    let mut out = String::new();
    let mut from = 0usize;
    while let Some(p) = lower[from..].find("<style") {
        let start = from + p;
        let Some(gt) = text[start..].find('>') else { break };
        let body_start = start + gt + 1;
        let Some(end) = lower[body_start..].find("</style") else { break };
        out.push_str("<style>");
        out.push_str(&text[body_start..body_start + end]);
        out.push_str("</style>");
        from = body_start + end;
    }
    out
}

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

/// 从 `i` 起前进一个字符的字节数，保证切片 index 始终落在字符边界上。
fn step(s: &str, i: usize) -> usize {
    s[i..].chars().next().map(char::len_utf8).unwrap_or(1)
}

/// 去掉 `<script>` 与 `<noscript>` 块（CHM 页面里通常有一堆 IE 时代的 JS）。
fn strip_script(body: &str) -> String {
    let lower = body.to_ascii_lowercase();
    let mut out = String::with_capacity(body.len());
    let mut from = 0usize;
    let mut i = 0usize;
    while i < body.len() {
        if lower[i..].starts_with("<script") || lower[i..].starts_with("<noscript") {
            let is_script = lower[i..].starts_with("<script");
            let close = if is_script { "</script" } else { "</noscript" };
            match lower[i..].find(close) {
                Some(e) => {
                    out.push_str(&body[from..i]);
                    let after = i + e + close.len();
                    let skip = lower[after..].find('>').map(|g| after + g + 1).unwrap_or(body.len());
                    from = skip;
                    i = skip;
                }
                None => {
                    i += step(body, i);
                }
            }
            continue;
        }
        i += step(body, i);
    }
    out.push_str(&body[from..]);
    out
}

fn page_title(text: &str, lower: &str, page: &str, idx: usize) -> String {
    if let Some(t) = tag_text(text, lower, "title") {
        let t = t.trim();
        if !t.is_empty() {
            return t.chars().take(60).collect();
        }
    }
    if let Some(t) = first_heading(text, lower) {
        return t.chars().take(60).collect();
    }
    util::file_stem(page)
        .trim()
        .to_string()
        .trim_end_matches(".htm")
        .to_string()
        .pipe_nonempty(idx)
}

/// 小工具：空串时退回「第 n 节」。
trait NonEmpty {
    fn pipe_nonempty(self, idx: usize) -> String;
}

impl NonEmpty for String {
    fn pipe_nonempty(self, idx: usize) -> String {
        if self.trim().is_empty() {
            format!("第 {idx} 节")
        } else {
            self
        }
    }
}

fn tag_text(text: &str, lower: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}");
    let close = format!("</{tag}");
    let p = lower.find(&open)?;
    let gt = text[p..].find('>')?;
    let body_start = p + gt + 1;
    let end = lower[body_start..].find(&close)?;
    Some(strip_tags(&text[body_start..body_start + end]))
}

fn first_heading(text: &str, lower: &str) -> Option<String> {
    for tag in ["h1", "h2", "h3"] {
        if let Some(t) = tag_text(text, lower, tag) {
            let t = t.trim().to_string();
            if !t.is_empty() {
                return Some(t);
            }
        }
    }
    None
}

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
    decode_entities(&out)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn decode_entities(s: &str) -> String {
    s.replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

// ---------------------------------------------------------------- 样本生成

/// 自检用：生成一个自包含的最小 CHM 样本（未压缩 ITSF/ITSP/PMGL 结构）。
///
/// 之所以不走 LZX：真实 LZX 压缩需要复位表 + block 分块，构造成本高且对
/// 「解析器能否正确解包并渲染 HTML」这件事没有额外验证价值——压缩路径已用
/// 系统与 7-Zip 的真实 CHM 在实测中覆盖。
pub fn build_sample_chm(pages: &[(String, Vec<u8>)]) -> Vec<u8> {
    // 文件条目：(包内路径, 内容)，第一条固定为 /#SYSTEM
    let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
    entries.push(("/#SYSTEM".to_string(), system_bytes(pages)));
    for (name, data) in pages {
        entries.push((format!("/{name}"), data.clone()));
    }

    // 数据空间从 0x1000 开始，目录块从 0x100 开始
    let data_offset: u32 = 0x1000;
    let mut data: Vec<u8> = Vec::new();
    let mut placed: Vec<(String, u32, u32)> = Vec::new();
    for (path, bytes) in &entries {
        let start = data.len() as u32;
        data.extend_from_slice(bytes);
        placed.push((path.clone(), start, bytes.len() as u32));
    }

    // 目录块：单个 PMGL 叶子块（header 0x14，entry：path cword + space + start + length cword）
    let block_len = 0x1000usize;
    let mut block: Vec<u8> = vec![0u8; block_len];
    block[0..4].copy_from_slice(b"PMGL");
    block[4..8].copy_from_slice(&(-1i32).to_le_bytes()); // free_space 占位
    block[8..12].copy_from_slice(&0u32.to_le_bytes()); // 保留
    block[12..16].copy_from_slice(&(-1i32).to_le_bytes()); // prev
    block[16..20].copy_from_slice(&(-1i32).to_le_bytes()); // next（libchm 从 0x10 读 chain）
    let mut at = 0x14usize;
    for (path, start, len) in &placed {
        // 条目布局：path_len(cword) + path + space(cword) + start(cword) + length(cword)
        let mut rec: Vec<u8> = Vec::new();
        rec.extend_from_slice(&encode_cword(path.as_bytes().len() as u64));
        rec.extend_from_slice(path.as_bytes());
        rec.extend_from_slice(&encode_cword(0)); // space = 0（未压缩）
        rec.extend_from_slice(&encode_cword(*start as u64));
        rec.extend_from_slice(&encode_cword(*len as u64));
        block[at..at + rec.len()].copy_from_slice(&rec);
        at += rec.len();
    }
    let free_space = (block_len - at) as i32;
    block[4..8].copy_from_slice(&free_space.to_le_bytes());

    // ITSP 头（0x54 字节）
    let mut itsp: Vec<u8> = vec![0u8; 0x54];
    itsp[0..4].copy_from_slice(b"ITSP");
    itsp[4..8].copy_from_slice(&1u32.to_le_bytes()); // version
    itsp[8..12].copy_from_slice(&0x54u32.to_le_bytes()); // header_len
    itsp[12..16].copy_from_slice(&1u32.to_le_bytes()); // unknown
    itsp[16..20].copy_from_slice(&(block_len as u32).to_le_bytes()); // block_len
    itsp[20..24].copy_from_slice(&1u32.to_le_bytes()); // index_depth
    itsp[24..28].copy_from_slice(&(-1i32).to_le_bytes()); // index_root
    itsp[28..32].copy_from_slice(&0u32.to_le_bytes()); // index_head
    itsp[32..36].copy_from_slice(&0u32.to_le_bytes()); // index_tail

    let dir_offset: u32 = 0x100;
    let dir_len: u32 = (itsp.len() + block.len()) as u32;

    // ITSF V3（0x60 字节）
    let mut out: Vec<u8> = vec![0u8; 0x60];
    out[0..4].copy_from_slice(b"ITSF");
    out[4..8].copy_from_slice(&3u32.to_le_bytes());
    out[8..12].copy_from_slice(&0x60u32.to_le_bytes());
    out[12..16].copy_from_slice(&1u32.to_le_bytes());
    out[20..24].copy_from_slice(&0u32.to_le_bytes());
    out[24..28].copy_from_slice(&0x804u32.to_le_bytes());
    out[0x48..0x50].copy_from_slice(&(dir_offset as u64).to_le_bytes());
    out[0x50..0x58].copy_from_slice(&(dir_len as u64).to_le_bytes());
    out[0x58..0x60].copy_from_slice(&(data_offset as u64).to_le_bytes());
    out.resize(dir_offset as usize, 0);
    out.extend_from_slice(&itsp);
    out.extend_from_slice(&block);
    out.resize(data_offset as usize, 0);
    out.extend_from_slice(&data);
    out
}

fn system_bytes(pages: &[(String, Vec<u8>)]) -> Vec<u8> {
    let default = pages
        .iter()
        .map(|(n, _)| n.as_str())
        .find(|n| is_html(n))
        .unwrap_or("/index.html");
    let sys = format!(
        "[OPTIONS]\nCompatibility=1.1 or later\nCompiled file=sample.chm\nContents file={}\nDefault topic={}\nDisplay compile progress=No\nFull-text search=Yes\nLanguage=0x804 中文(简体，中国)\nTitle=多格式自检样本 CHM\n\n[WINDOWS]\ndefault=,,\"\",\"\",\"\",\"\",\"\",\"\",\"\",0x2350,,0x386e0000,,,,,,,,0,0,0,0,0,0\n\n[FILES]\n",
        pages
            .iter()
            .map(|(n, _)| n.as_str())
            .find(|n| n.to_ascii_lowercase().ends_with(".hhc"))
            .unwrap_or("toc.hhc"),
        default
    );
    sys.into_bytes()
}

/// CHM 目录里的「压缩整数」：大端 7-bit 变长编码。
fn encode_cword(v: u64) -> Vec<u8> {
    // CHM 目录里的 cword 是「高比特续位」的大端 7-bit 变长整数
    let mut n = v;
    let mut groups: Vec<u8> = Vec::new();
    loop {
        groups.push((n & 0x7F) as u8);
        n >>= 7;
        if n == 0 {
            break;
        }
    }
    groups.reverse();
    let last = groups.len().saturating_sub(1);
    for (i, b) in groups.iter_mut().enumerate() {
        if i != last {
            *b |= 0x80;
        }
    }
    groups
}
