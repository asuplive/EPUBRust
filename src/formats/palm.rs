//! PalmDoc 家族：PDB（PalmDOC 纯文本）、MOBI、AZW3（KF8）。
//!
//! 这三种格式共用一套容器：Palm Database（PDB）文件头 + 记录偏移表。
//! 记录 0 里依次是 PalmDOC 头（压缩方式 / 文本长度 / 记录数 / 记录长度）
//! 与 MOBI 头（编码、EXTH 元数据、图片起始记录号等）。
//!
//! 本模块只做「正文纯文本」这一件事：解压记录、按编码解码、剥掉 MOBI 的
//! 文件位标签，然后交给 [`crate::formats::plain::from_text`] 切章——切章、
//! 分页、双栏、主题、目录、位置记忆全部复用现有管线。

use std::path::Path;

use crate::book::FlatBook;
use crate::formats::plain;
use crate::util;

const COMPRESSION_NONE: u16 = 1;
const COMPRESSION_PALMDOC: u16 = 2;
const COMPRESSION_HUFFCDIC: u16 = 17480;

/// PDB 记录表。
struct Pdb {
    data: Vec<u8>,
    offsets: Vec<usize>,
}

impl Pdb {
    fn parse(bytes: Vec<u8>) -> Result<Pdb, String> {
        if bytes.len() < 78 {
            return Err("文件太小，不是有效的 PDB / MOBI 文件".to_string());
        }
        let declared = u16::from_be_bytes([bytes[76], bytes[77]]) as usize;
        if declared == 0 {
            return Err("PDB 记录数为 0，文件可能已损坏".to_string());
        }
        // 少数第三方 TXT→MOBI / AZW3 工具会把记录数写大，或者把记录表写在文件尾。
        // 这里按文件实际容量收敛记录数，避免「表比文件长」就把整本书判死。
        let cap = bytes.len().saturating_sub(78) / 8;
        if cap < 2 {
            return Err("PDB 记录表不完整，文件可能已损坏".to_string());
        }
        let n = declared.min(cap);
        // 记录表只有 n 项（不含「哨兵」）：第 i 项指向第 i 条记录的开头，
        // 最后一条记录的结尾没有存，等于文件末尾。早先把表当成 n+1 项，把表尾
        // 往后算了一条，导致第一条记录起点被抬到表尾之后若干字节——真实 MOBI
        // 的表尾与首条记录之间有 2 字节空隙，整体错位后 compression / encryption
        // 全读歪，于是像 Gutenberg 这种正常书也被判成「带 DRM 加密」。
        let table_end = 78 + 8 * n;
        if bytes.len() < table_end {
            return Err("PDB 记录表不完整，文件可能已损坏".to_string());
        }
        // 记录偏移：真实文件里偶有 0 值占位或轻微逆序（尤其带空记录、被外部工具
        // 重新打包过的书）。早先遇到逆序直接报「记录偏移顺序异常」把整本书挡在门外，
        // 现在统一做单调化修正——逆序/为 0 的那一条退化成空记录，其余记录照常解析。
        let mut offsets = Vec::with_capacity(n + 1);
        let mut prev = table_end;
        for i in 0..n {
            let p = 78 + 8 * i;
            let raw =
                u32::from_be_bytes([bytes[p], bytes[p + 1], bytes[p + 2], bytes[p + 3]]) as usize;
            let v = raw.min(bytes.len()).max(prev);
            offsets.push(v);
            prev = v;
        }
        // 哨兵：最后一条记录一直延伸到文件末尾
        offsets.push(bytes.len());
        Ok(Pdb {
            data: bytes,
            offsets,
        })
    }

    fn count(&self) -> usize {
        self.offsets.len().saturating_sub(1)
    }

    fn rec(&self, i: usize) -> Option<&[u8]> {
        if i + 1 >= self.offsets.len() {
            return None;
        }
        let a = self.offsets[i];
        let b = self.offsets[i + 1];
        if a > b || b > self.data.len() {
            return None;
        }
        Some(&self.data[a..b])
    }
}

/// 记录 0 里解析出的包信息。
struct Pkg {
    compression: u16,
    rec_count: u16,
    encoding: u32,
    first_image: Option<usize>,
    exth: Vec<(u32, Vec<u8>)>,
    full_name: String,
}

fn be16(b: &[u8], at: usize) -> Option<u16> {
    if at + 2 > b.len() {
        return None;
    }
    Some(u16::from_be_bytes([b[at], b[at + 1]]))
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    if at + 4 > b.len() {
        return None;
    }
    Some(u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]))
}

fn find_sub(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

impl Pkg {
    fn parse(rec0: &[u8]) -> Result<Pkg, String> {
        if rec0.len() < 16 {
            return Err("记录 0 太短，不是有效的 PalmDoc / MOBI 头".to_string());
        }
        let compression = be16(rec0, 0).unwrap_or(1);
        let rec_count = be16(rec0, 8).unwrap_or(0);
        let encryption = be16(rec0, 12).unwrap_or(0);
        if encryption != 0 {
            return Err("该书带 DRM 加密，无法读取（不支持解密）".to_string());
        }

        let mut pkg = Pkg {
            compression,
            rec_count,
            encoding: 1252,
            first_image: None,
            exth: Vec::new(),
            full_name: String::new(),
        };

        // MOBI 头（KF8 / MOBI 都有；纯 PalmDOC 没有）
        let Some(mobi) = find_sub(&rec0[..rec0.len().min(512)], b"MOBI") else {
            return Ok(pkg);
        };
        let mobi_len = be32(rec0, mobi + 4).unwrap_or(0) as usize;
        pkg.encoding = be32(rec0, mobi + 0x0C).unwrap_or(1252);
        let first_image = be32(rec0, mobi + 0x5C).unwrap_or(0xFFFFFFFF);
        if first_image != 0xFFFFFFFF {
            pkg.first_image = Some(first_image as usize);
        }
        // 全名（书名的兜底来源）
        if let (Some(off), Some(len)) = (be32(rec0, mobi + 0x44), be32(rec0, mobi + 0x48)) {
            let a = off as usize;
            let b = a.saturating_add(len as usize);
            if a < rec0.len() && b <= rec0.len() && b > a {
                pkg.full_name = decode(&rec0[a..b], pkg.encoding).trim().to_string();
            }
        }
        // EXTH
        if mobi_len > 0 {
            let at = mobi + mobi_len;
            pkg.exth = parse_exth(rec0, at);
        }
        Ok(pkg)
    }

    fn exth_string(&self, ty: u32) -> Option<String> {
        self.exth
            .iter()
            .find(|(t, _)| *t == ty)
            .map(|(_, v)| decode(v, self.encoding).trim().to_string())
            .filter(|s| !s.is_empty())
    }

    fn exth_u32(&self, ty: u32) -> Option<u32> {
        self.exth
            .iter()
            .find(|(t, _)| *t == ty)
            .and_then(|(_, v)| be32(v, 0))
    }
}

fn parse_exth(rec0: &[u8], at: usize) -> Vec<(u32, Vec<u8>)> {
    let mut out = Vec::new();
    if at + 12 > rec0.len() || &rec0[at..at + 4] != b"EXTH" {
        return out;
    }
    let count = be32(rec0, at + 8).unwrap_or(0);
    let mut p = at + 12;
    for _ in 0..count.min(1024) {
        let (Some(ty), Some(len)) = (be32(rec0, p), be32(rec0, p + 4)) else {
            break;
        };
        let len = len as usize;
        if len < 8 || p + len > rec0.len() {
            break;
        }
        out.push((ty, rec0[p + 8..p + len].to_vec()));
        p += len;
    }
    out
}

fn decode(bytes: &[u8], encoding: u32) -> String {
    match encoding {
        65001 => String::from_utf8_lossy(bytes).to_string(),
        1200 | 1201 => {
            // UTF-16（极少见）
            let mut u16s: Vec<u16> = Vec::with_capacity(bytes.len() / 2);
            for c in bytes.chunks_exact(2) {
                u16s.push(if encoding == 1200 {
                    u16::from_le_bytes([c[0], c[1]])
                } else {
                    u16::from_be_bytes([c[0], c[1]])
                });
            }
            String::from_utf16_lossy(&u16s)
        }
        _ => {
            let (s, _, _) = encoding_rs::WINDOWS_1252.decode(bytes);
            s.to_string()
        }
    }
}

/// PalmDOC 压缩（LZ77 变体）。
fn palmdoc_decompress(src: &[u8]) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::with_capacity(src.len() * 3);
    let mut i = 0usize;
    while i < src.len() {
        let c = src[i];
        i += 1;
        match c {
            0x00 => {}
            0x01..=0x08 => {
                let n = (c as usize).min(src.len().saturating_sub(i));
                out.extend_from_slice(&src[i..i + n]);
                i += n;
            }
            0x09..=0x7F => out.push(c),
            0x80..=0xBF => {
                if i >= src.len() {
                    break;
                }
                let pair = ((c as u16) << 8) | src[i] as u16;
                i += 1;
                let dist = ((pair >> 3) & 0x07FF) as usize;
                let len = ((pair & 0x0007) + 3) as usize;
                if dist == 0 || dist > out.len() {
                    // 损坏的引用：跳过，不 panic
                    continue;
                }
                let start = out.len() - dist;
                for k in 0..len {
                    let b = out[start + k];
                    out.push(b);
                }
            }
            _ => {
                out.push(b' ');
                out.push(c ^ 0x80);
            }
        }
    }
    out
}

/// 读取一本书的正文纯文本。
fn extract_text(pdb: &Pdb) -> Result<(String, Pkg), String> {
    if pdb.count() == 0 {
        return Err("PDB 中没有记录".to_string());
    }
    let rec0 = pdb.rec(0).ok_or_else(|| "无法读取记录 0".to_string())?;

    // KF8（AZW3）：记录 0 里可能带 "BOUNDARY" 与边界记录号，
    // 表示后面还有一份独立的 KF8 头，正文在它之后。
    let mut base = 0usize;
    if let Some(pos) = find_sub(rec0, b"BOUNDARY") {
        if pos >= 4 {
            if let Some(v) = be32(rec0, pos - 4) {
                if (v as usize) < pdb.count() {
                    base = v as usize;
                }
            }
        }
    }
    let pkg_rec = pdb
        .rec(base)
        .ok_or_else(|| "无法读取 MOBI 头部记录".to_string())?;
    let pkg = Pkg::parse(pkg_rec)?;

    match pkg.compression {
        COMPRESSION_NONE | COMPRESSION_PALMDOC => {}
        COMPRESSION_HUFFCDIC => {
            return Err(
                "该 MOBI 使用 Huffman/CDIC 压缩（多见于旧版 Kindle 词典），暂不支持解压".to_string(),
            )
        }
        other => return Err(format!("不支持的 MOBI 压缩方式：{other}")),
    }

    let first_text = base + 1;
    let count = if pkg.rec_count == 0 {
        pdb.count().saturating_sub(first_text)
    } else {
        pkg.rec_count as usize
    };
    let mut raw: Vec<u8> = Vec::new();
    for i in 0..count {
        let Some(rec) = pdb.rec(first_text + i) else {
            break;
        };
        match pkg.compression {
            COMPRESSION_PALMDOC => raw.extend_from_slice(&palmdoc_decompress(rec)),
            _ => raw.extend_from_slice(rec),
        }
    }
    if raw.is_empty() {
        return Err("没有解出任何正文内容".to_string());
    }
    let text = decode(&raw, pkg.encoding);
    Ok((text, pkg))
}

/// 去掉 MOBI / KF8 的标记，只留纯文本；块级标签一律换成换行。
///
/// 早先只把 `</p>`、`</h1>` 等少数结束标签替换成换行，`<li>`、`<tr>`、`<p ...>`
/// 这些开始标签被整段丢掉，AZW3（KF8 的 XHTML 片段）就会把整章粘成一行，
/// 段落、标题全部糊在一起。现在改成扫标签：认识块级标签就输出换行，
/// 其余标签（`<b>`、`<font>`、`<a filepos=...>`、`<img ...>`）直接丢弃。
fn strip_markup(s: &str) -> String {
    let s = s.replace("\r\n", "\n").replace('\r', "\n");
    let s = s.replace('\u{0}', "");
    // KF8 的文本记录是完整 XHTML，先整段去掉 head/style/script，
    // 否则 CSS 会被当成正文排到每一章开头。
    let s = drop_blocks(&s, "head");
    let s = drop_blocks(&s, "style");
    let s = drop_blocks(&s, "script");

    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    let len = s.len();
    while i < len {
        let ch = match s[i..].chars().next() {
            Some(c) => c,
            None => break,
        };
        if ch == '<' {
            let rest = &s[i..];
            match rest.find('>') {
                Some(end) => {
                    let tag = &rest[1..end];
                    if is_block_tag(tag) {
                        out.push('\n');
                    }
                    i += end + 1;
                }
                None => {
                    // 没有闭合的 '<'：剩下的当正文
                    break;
                }
            }
            continue;
        }
        out.push(ch);
        i += ch.len_utf8();
    }

    let out = out
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&mdash;", "—")
        .replace("&ndash;", "–")
        .replace("&hellip;", "…")
        .replace("&rsquo;", "’")
        .replace("&lsquo;", "‘")
        .replace("&ldquo;", "“")
        .replace("&rdquo;", "”");
    decode_entities(&out)
}

/// 该标签是否应换成换行（块级 / 换行 / 分页标签）。
fn is_block_tag(tag: &str) -> bool {
    let t = tag.trim_start_matches('/').trim_start();
    let name: String = t
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == ':' || *c == '-' || *c == '_')
        .collect::<String>()
        .to_ascii_lowercase();
    matches!(
        name.as_str(),
        "p" | "div"
            | "br"
            | "hr"
            | "li"
            | "tr"
            | "ul"
            | "ol"
            | "table"
            | "section"
            | "article"
            | "blockquote"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "mbp:pagebreak"
            | "body"
            | "html"
            | "title"
    )
}

/// 去掉 `<tag ...> ... </tag>` 整块（大小写不敏感，缺闭合时保留原文）。
fn drop_blocks(s: &str, tag: &str) -> String {
    let lower = s.to_ascii_lowercase();
    let open = format!("<{tag}");
    let close = format!("</{tag}");
    let mut out = String::with_capacity(s.len());
    let mut at = 0usize;
    while let Some(p) = lower[at..].find(&open) {
        let p = at + p;
        out.push_str(&s[at..p]);
        match lower[p..].find(&close) {
            Some(q) => match lower[p + q..].find('>') {
                Some(r) => at = p + q + r + 1,
                None => {
                    at = p;
                    break;
                }
            },
            None => {
                at = p;
                break;
            }
        }
    }
    out.push_str(&s[at.min(s.len())..]);
    out
}

/// 解码 `&#123;` / `&#x1F600;` 形式的数字实体。
fn decode_entities(s: &str) -> String {
    if !s.contains("&#") {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(p) = rest.find("&#") {
        out.push_str(&rest[..p]);
        let tail = &rest[p + 2..];
        let Some(semi) = tail.find(';') else {
            out.push_str(&rest[p..]);
            return out;
        };
        let body = &tail[..semi];
        let code = if let Some(hex) = body.strip_prefix(['x', 'X']) {
            u32::from_str_radix(hex, 16).ok()
        } else {
            body.parse::<u32>().ok()
        };
        match code.and_then(char::from_u32) {
            Some(c) => out.push(c),
            None => out.push_str(&rest[p..p + 2 + semi + 1]),
        }
        rest = &tail[semi + 1..];
    }
    out.push_str(rest);
    out
}

/// 打开 PDB（PalmDOC 纯文本）。
pub fn open_pdb(path: &Path) -> Result<FlatBook, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("读取文件失败：{e}"))?;
    let pdb = Pdb::parse(bytes)?;
    let (text, pkg) = extract_text(&pdb)?;
    let clean = strip_markup(&text);
    if clean.trim().is_empty() {
        return Err("PDB 中没有可显示的文本内容".to_string());
    }
    let title = title_of(path, &pkg);
    plain::from_text(path, &clean, "PDB", "", Some(title))
}

/// 打开 MOBI（PalmDOC / 未压缩）。
pub fn open_mobi(path: &Path) -> Result<FlatBook, String> {
    open_mobi_like(path, "MOBI")
}

/// 打开 AZW3（KF8）。
///
/// KF8 的正文记录是「skeleton + fragment」拆开的碎片，`<html>...</html>` 空壳后
/// 才跟着真正的正文 fragment，所以这里不做按文件切块，统一拼成文本流后交给
/// [`plain::from_text`] 按标题行切章——和 MOBI6 一致，目录层级也保持一致。
pub fn open_azw3(path: &Path) -> Result<FlatBook, String> {
    open_mobi_like(path, "AZW3")
}

fn open_mobi_like(path: &Path, format: &'static str) -> Result<FlatBook, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("读取文件失败：{e}"))?;
    let pdb = Pdb::parse(bytes)?;
    let (text, pkg) = extract_text(&pdb)?;
    let clean = strip_markup(&text);
    if clean.trim().is_empty() {
        return Err(format!(
            "{format} 中没有可显示的文本内容（可能只含图片或目录）"
        ));
    }
    let title = title_of(path, &pkg);
    let author = pkg.exth_string(100).unwrap_or_default();
    plain::from_text(path, &clean, format, &author, Some(title))
}

/// 书名：EXTH 503（更新后的书名）→ 文件内全名 → 文件名。
fn title_of(path: &Path, pkg: &Pkg) -> String {
    pkg.exth_string(503)
        .or_else(|| pkg.exth_string(0x21C))
        .or_else(|| {
            if pkg.full_name.trim().is_empty() {
                None
            } else {
                Some(pkg.full_name.trim().to_string())
            }
        })
        .unwrap_or_else(|| util::file_stem(&path.display().to_string()))
}

// ---------------------------------------------------------------- 样本生成

/// 自检用：把纯文本按 PalmDOC 方式压成 PDB 记录（此处直接用「不压缩」记录，
/// 压缩方式写 1，等价于真实 PalmDOC 未压缩档）。
pub fn build_sample_pdb(title: &str, text: &str) -> Vec<u8> {
    build_pdb_with_compression(title, text, COMPRESSION_NONE)
}

/// 自检用：构造一段用 PalmDOC 压缩算法压缩过的记录，覆盖解压路径。
pub fn build_sample_pdb_compressed(title: &str, text: &str) -> Vec<u8> {
    let raw = text.as_bytes();
    let compressed = palmdoc_compress(raw);
    build_pdb_raw(title, &[compressed], COMPRESSION_PALMDOC, raw.len())
}

fn build_pdb_with_compression(title: &str, text: &str, compression: u16) -> Vec<u8> {
    build_pdb_raw(title, &[text.as_bytes().to_vec()], compression, text.len())
}

/// 组装一个最小但结构完整的 PDB（记录 0 = PalmDOC 头，记录 1.. = 文本记录）。
fn build_pdb_raw(title: &str, text_recs: &[Vec<u8>], compression: u16, text_len: usize) -> Vec<u8> {
    let name = format!("{title}\0");
    let rec_count = text_recs.len() as u16;

    // 记录 0：PalmDOC 头（16 字节）+ 标题字符串
    let mut rec0: Vec<u8> = Vec::new();
    rec0.extend_from_slice(&compression.to_be_bytes());
    rec0.extend_from_slice(&0u16.to_be_bytes());
    rec0.extend_from_slice(&(text_len as u32).to_be_bytes());
    rec0.extend_from_slice(&rec_count.to_be_bytes());
    rec0.extend_from_slice(&4096u16.to_be_bytes());
    rec0.extend_from_slice(&0u16.to_be_bytes()); // encryption = none
    rec0.extend_from_slice(&0u16.to_be_bytes());
    rec0.extend_from_slice(name.as_bytes());

    let mut recs: Vec<Vec<u8>> = vec![rec0];
    recs.extend(text_recs.iter().cloned());
    build_pdb_container(title, b"TEXt", b"REAd", &recs)
}

/// 按「文件头 + 记录偏移表 + 记录内容」组装任意内容的 PDB 容器。
fn build_pdb_container(title: &str, ty: &[u8; 4], creator: &[u8; 4], recs: &[Vec<u8>]) -> Vec<u8> {
    let name = format!("{title}\0");
    let mut name_bytes = vec![0u8; 32];
    for (i, b) in name.as_bytes().iter().take(31).enumerate() {
        name_bytes[i] = *b;
    }
    let n = recs.len();

    let mut out: Vec<u8> = vec![0u8; 78];
    out[..32].copy_from_slice(&name_bytes);
    out[60..64].copy_from_slice(ty);
    out[64..68].copy_from_slice(creator);
    out[76..78].copy_from_slice(&(n as u16).to_be_bytes()); // 记录数（含记录 0）

    let table = 78 + 8 * (n + 1);
    let mut off = table;
    for (i, r) in recs.iter().enumerate() {
        out.extend_from_slice(&(off as u32).to_be_bytes());
        out.extend_from_slice(&(i as u32).to_be_bytes());
        off += r.len();
    }
    out.extend_from_slice(&(off as u32).to_be_bytes()); // 末尾哨兵偏移
    out.extend_from_slice(&0u32.to_be_bytes());
    for r in recs {
        out.extend_from_slice(r);
    }
    out
}

/// 记录 0 用的 PalmDOC + MOBI 头（含 EXTH 元数据与全名）。
fn mobi_header(title: &str, author: &str, text_len: usize, rec_count: u16) -> Vec<u8> {
    const MOBI_LEN: usize = 0xE8;

    let mut m: Vec<u8> = vec![0u8; MOBI_LEN];
    m[0..4].copy_from_slice(b"MOBI");
    m[4..8].copy_from_slice(&(MOBI_LEN as u32).to_be_bytes());
    m[0x0C..0x10].copy_from_slice(&65001u32.to_be_bytes()); // UTF-8
    m[0x5C..0x60].copy_from_slice(&0xFFFFFFFFu32.to_be_bytes()); // 无内嵌图片

    // EXTH：503 = 更新后的书名，100 = 作者
    let mut kv: Vec<(u32, &[u8])> = vec![(503, title.as_bytes()), (100, author.as_bytes())];
    kv.retain(|(_, v)| !v.is_empty());
    let mut exth: Vec<u8> = Vec::new();
    let total = 12 + kv.iter().map(|(_, v)| 8 + v.len()).sum::<usize>();
    exth.extend_from_slice(b"EXTH");
    exth.extend_from_slice(&(total as u32).to_be_bytes());
    exth.extend_from_slice(&(kv.len() as u32).to_be_bytes());
    for (t, v) in &kv {
        exth.extend_from_slice(&t.to_be_bytes());
        exth.extend_from_slice(&((8 + v.len()) as u32).to_be_bytes());
        exth.extend_from_slice(v);
    }

    // 全名放在 EXTH 之后，偏移相对记录起点
    let full = title.as_bytes();
    let full_off = 16 + MOBI_LEN + exth.len();
    m[0x44..0x48].copy_from_slice(&(full_off as u32).to_be_bytes());
    m[0x48..0x4C].copy_from_slice(&(full.len() as u32).to_be_bytes());

    let mut h: Vec<u8> = Vec::with_capacity(full_off + full.len());
    h.extend_from_slice(&COMPRESSION_NONE.to_be_bytes());
    h.extend_from_slice(&0u16.to_be_bytes());
    h.extend_from_slice(&(text_len as u32).to_be_bytes());
    h.extend_from_slice(&rec_count.to_be_bytes());
    h.extend_from_slice(&4096u16.to_be_bytes());
    h.extend_from_slice(&0u16.to_be_bytes()); // encryption = none
    h.extend_from_slice(&0u16.to_be_bytes());
    h.extend_from_slice(&m);
    h.extend_from_slice(&exth);
    h.extend_from_slice(full);
    h
}

/// 自检用：构造一个真实结构的 MOBI（PalmDOC 未压缩 + MOBI 头 + EXTH）。
pub fn build_sample_mobi(title: &str, author: &str, text: &str) -> Vec<u8> {
    let recs = vec![
        mobi_header(title, author, text.len(), 1),
        text.as_bytes().to_vec(),
    ];
    build_pdb_container(title, b"BOOK", b"MOBI", &recs)
}

/// 自检用：构造一个 KF8（AZW3）结构——记录 0 带 BOUNDARY，正文在 KF8 头之后。
pub fn build_sample_azw3(title: &str, author: &str, text: &str) -> Vec<u8> {
    let hdr = mobi_header(title, author, text.len(), 1);
    let mut r0 = hdr.clone();
    r0.extend_from_slice(&1u32.to_be_bytes()); // 边界记录号：KF8 头在记录 1
    r0.extend_from_slice(b"BOUNDARY");
    let recs = vec![r0, hdr, text.as_bytes().to_vec()];
    build_pdb_container(title, b"BOOK", b"MOBI", &recs)
}

/// 简易 PalmDOC 压缩（只为自检覆盖解压分支，不追求压缩率）。
fn palmdoc_compress(src: &[u8]) -> Vec<u8> {
    // 在已输入区域里找最长重复片段，长度 >= 5 时写成 LZ77 引用。
    let mut out: Vec<u8> = Vec::with_capacity(src.len());
    let mut i = 0usize;
    while i < src.len() {
        let mut best_len = 0usize;
        let mut best_dist = 0usize;
        let max_dist = i.min(2047);
        let max_len = 10.min(src.len() - i);
        for dist in 1..=max_dist {
            let mut l = 0usize;
            while l < max_len && src[i - dist + l] == src[i + l] {
                l += 1;
            }
            if l > best_len {
                best_len = l;
                best_dist = dist;
                if l == max_len {
                    break;
                }
            }
        }
        if best_len >= 5 {
            let pair: u16 = ((best_dist as u16) << 3) | ((best_len as u16 - 3) & 0x7);
            out.push(0x80 | (pair >> 8) as u8);
            out.push((pair & 0xFF) as u8);
            for k in 0..best_len {
                out.push(src[i + k]);
            }
            i += best_len;
        } else {
            out.push(src[i]);
            i += 1;
        }
    }
    out
}
