//! DOC（Word 97-2003 二进制文档）。
//!
//! 只依赖纯 Rust 的 `cfb` 读 OLE 复合文档容器，自己解析 FIB 与片段表（Piece Table）：
//!
//! 1. `WordDocument` 流里的 FIB 给出 `fcClx` / `lcbClx`、`ccpText`、加密标志与用哪张表流；
//! 2. `1Table` / `0Table` 里的 CLX 给出片段表：每段一个 CP 区间 + 一个 FC，
//!    FC 最高位标记该段是「单字节 cp1252」还是「UTF-16LE」——Word 的快速保存正是靠它；
//! 3. 按片段表拼出主文档正文，处理域代码（0x13 指令 / 0x14 结果 / 0x15 结束），
//!    段落分隔符（0x0D、0x07 单元格标记、0x0C 分页）与常见控制字符；
//! 4. 段落按「编号模式 + 短行」识别标题层级，再走既有 HTML → 排版管线。
//!
//! 明确降级：不解析 PAPX/CHPX 属性表，所以**不加粗、不还原字号**，也无法读取 Word
//! 里手动套用的标题样式；标题层级靠文本特征识别（详见 README 已知限制）。
//! 这样做的好处是零外部依赖、单文件解析速度快，且不会因为属性表损坏而读不出正文。

use std::io::{Cursor, Read};
use std::path::Path;

use cfb::CompoundFile;

use crate::book::FlatBook;
use crate::formats::{self, Builder};
use crate::util;

pub fn open(path: &Path) -> Result<FlatBook, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("读取文件失败：{e}"))?;
    if bytes.is_empty() {
        return Err("文件为空（0 字节）".to_string());
    }
    build(path, &bytes)
}

/// 从字节构建扁平书（自检可直接调用）。
pub fn build(path: &Path, bytes: &[u8]) -> Result<FlatBook, String> {
    if bytes.len() < 8 || &bytes[0..8] != b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1" {
        return Err("不是 Word 97-2003 文档（缺少 OLE 复合文档签名），请另存为 .docx 或 .pdf".to_string());
    }
    let mut comp = CompoundFile::open(Cursor::new(bytes.to_vec()))
        .map_err(|e| format!("DOC 复合文档容器解析失败：{e}"))?;

    let wd = read_stream(&mut comp, "WordDocument")
        .ok_or_else(|| "DOC 里没有 WordDocument 流（可能不是 Word 文档）".to_string())?;
    if wd.len() < 0x200 {
        return Err("WordDocument 流过短，文档头部不完整".to_string());
    }
    let ident = le16(&wd, 0).unwrap_or(0);
    if ident != 0xA5EC {
        return Err("WordDocument 流标识异常，无法按 Word 二进制格式解析".to_string());
    }
    let nfib = le16(&wd, 2).unwrap_or(0);
    let _ = nfib;
    let flags = le16(&wd, 0x0A).unwrap_or(0);
    if flags & 0x0100 != 0 {
        return Err("文档已加密（设置了打开密码），当前版本不支持解密".to_string());
    }
    let use_1table = flags & 0x0200 != 0;

    let table = read_stream(&mut comp, if use_1table { "1Table" } else { "0Table" })
        .or_else(|| read_stream(&mut comp, if use_1table { "0Table" } else { "1Table" }))
        .unwrap_or_default();

    // 文档属性：标题 / 作者
    let (doc_title, doc_author) = summary_info(&mut comp);
    let stem = util::file_stem(&path.display().to_string());
    let title = if doc_title.trim().is_empty() {
        stem.clone()
    } else {
        doc_title.trim().to_string()
    };

    let ccp_text = le32(&wd, 0x4C).unwrap_or(0) as usize;
    let clx_off = le32(&wd, 0x01A2).unwrap_or(0) as usize;
    let clx_len = le32(&wd, 0x01A6).unwrap_or(0) as usize;

    let mut raw = String::new();
    if clx_len > 0 && clx_off + clx_len <= table.len() {
        if let Some(t) = pieces_text(&table[clx_off..clx_off + clx_len], &wd, ccp_text) {
            raw = t;
        }
    }
    if raw.trim().is_empty() {
        // 老版本（Word 6/95）或片段表损坏：退回 fcMin..fcMac 的连续文本
        let fc_min = le32(&wd, 0x18).unwrap_or(0) as usize;
        let fc_mac = le32(&wd, 0x1C).unwrap_or(0) as usize;
        if fc_min < wd.len() && fc_mac > fc_min {
            let end = fc_mac.min(wd.len());
            raw = util::decode_text(&wd[fc_min..end]);
        }
    }

    let text = clean_text(&raw);
    let paras = split_paragraphs(&text);
    if paras.iter().all(|p| p.trim().is_empty()) {
        return Err("未能从 DOC 中提取到正文（文档可能只有图形、表格或已损坏）".to_string());
    }

    // ---------------- 按标题切章 ----------------
    let mut b = Builder::new("DOC", title);
    if !doc_author.trim().is_empty() {
        b.author(doc_author.trim().to_string());
    }

    struct Chap {
        name: String,
        level: usize,
        body: Vec<String>,
    }
    let mut chaps: Vec<Chap> = Vec::new();
    let mut cur: Option<Chap> = None;

    for (i, p) in paras.iter().enumerate() {
        let trimmed = p.trim();
        let heading = heading_level(&paras, i);
        match heading {
            Some(level) if !trimmed.is_empty() => {
                if let Some(c) = cur.take() {
                    if !c.body.is_empty() || !c.name.is_empty() {
                        chaps.push(c);
                    }
                }
                cur = Some(Chap {
                    name: trimmed.chars().take(80).collect(),
                    level: level.saturating_sub(1),
                    body: Vec::new(),
                });
            }
            _ => {
                if trimmed.is_empty() {
                    continue;
                }
                if cur.is_none() {
                    cur = Some(Chap {
                        name: String::new(),
                        level: 0,
                        body: Vec::new(),
                    });
                }
                if let Some(c) = cur.as_mut() {
                    c.body.push(trimmed.to_string());
                }
            }
        }
    }
    if let Some(c) = cur.take() {
        if !c.body.is_empty() || !c.name.is_empty() {
            chaps.push(c);
        }
    }
    if chaps.is_empty() {
        return Err("DOC 正文里没有可显示的段落".to_string());
    }

    for (n, c) in chaps.iter().enumerate() {
        let name = if c.name.trim().is_empty() {
            if n == 0 {
                "正文".to_string()
            } else {
                format!("第 {} 节", n + 1)
            }
        } else {
            c.name.clone()
        };
        let mut html = String::new();
        for p in &c.body {
            html.push_str("<p>");
            html.push_str(&esc_keep_spaces(p));
            html.push_str("</p>\n");
        }
        b.chapter(name, c.level, formats::html_doc("", &html));
    }
    b.finish(path)
}

// ---------------------------------------------------------------- 流与头部

fn read_stream(comp: &mut CompoundFile<Cursor<Vec<u8>>>, name: &str) -> Option<Vec<u8>> {
    let path = format!("/{name}");
    let mut s = comp.open_stream(&path).or_else(|_| comp.open_stream(name)).ok()?;
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).ok()?;
    Some(buf)
}

fn le16(b: &[u8], at: usize) -> Option<u16> {
    let s = b.get(at..at + 2)?;
    Some(u16::from_le_bytes([s[0], s[1]]))
}

fn le32(b: &[u8], at: usize) -> Option<u32> {
    let s = b.get(at..at + 4)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

/// 解析片段表（CLX 里的 Pcdt），拼出主文档文本。
fn pieces_text(clx: &[u8], wd: &[u8], ccp_text: usize) -> Option<String> {
    let mut pos = 0usize;
    let mut plc: &[u8] = &[];
    while pos < clx.len() {
        match clx[pos] {
            0x01 => {
                // Prc：跳过一段属性数据
                let cb = le16(clx, pos + 1)? as usize;
                pos += 3 + cb;
            }
            0x02 => {
                let lcb = le32(clx, pos + 1)? as usize;
                let start = pos + 5;
                let end = start.checked_add(lcb)?;
                if end > clx.len() {
                    return None;
                }
                plc = &clx[start..end];
                break;
            }
            _ => return None,
        }
    }
    if plc.len() < 16 {
        return None;
    }
    let n = (plc.len() - 4) / 12;
    if n == 0 {
        return None;
    }
    let pcd_base = (n + 1) * 4;
    let mut out = String::new();
    let mut taken = 0usize;
    for i in 0..n {
        let cp_start = le32(plc, i * 4)? as usize;
        let cp_end = le32(plc, (i + 1) * 4)? as usize;
        if cp_end <= cp_start {
            continue;
        }
        let pcd = plc.get(pcd_base + i * 8..pcd_base + i * 8 + 8)?;
        let fc_raw = le32(pcd, 2)?;
        let compressed = fc_raw & 0x4000_0000 != 0;
        let fc = (fc_raw & 0x3FFF_FFFF) as usize;
        let want = cp_end - cp_start;
        let want = if ccp_text > 0 {
            want.min(ccp_text.saturating_sub(taken))
        } else {
            want
        };
        if want == 0 {
            break;
        }
        if compressed {
            let off = fc / 2;
            let len = want;
            let slice = wd.get(off..off + len)?;
            let (s, _, _) = encoding_rs::WINDOWS_1252.decode(slice);
            out.push_str(&s);
        } else {
            let off = fc;
            let len = want * 2;
            let slice = wd.get(off..off + len)?;
            let mut u16s: Vec<u16> = Vec::with_capacity(want);
            for c in slice.chunks_exact(2) {
                u16s.push(u16::from_le_bytes([c[0], c[1]]));
            }
            out.push_str(&String::from_utf16_lossy(&u16s));
        }
        taken += want;
        if ccp_text > 0 && taken >= ccp_text {
            break;
        }
    }
    Some(out)
}

/// 清理 Word 的控制字符与域代码。
fn clean_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut depth = 0usize; // 0x13 开始，0x15 结束
    let mut in_instr = 0usize;
    for ch in raw.chars() {
        match ch {
            '\u{13}' => {
                depth += 1;
                in_instr += 1;
            }
            '\u{14}' => {
                in_instr = in_instr.saturating_sub(1);
            }
            '\u{15}' => {
                depth = depth.saturating_sub(1);
                in_instr = 0;
            }
            _ if in_instr > 0 => {}
            '\r' | '\u{0C}' | '\u{07}' => out.push('\n'),
            '\u{0B}' => out.push(' '),
            '\u{1E}' => out.push('-'),
            '\u{1F}' | '\u{01}' | '\u{02}' | '\u{05}' | '\u{08}' | '\u{03}' | '\u{04}' => {}
            '\u{0E}' | '\u{0F}' => {}
            '\u{A0}' => out.push(' '),
            '\t' => out.push(' '),
            other => out.push(other),
        }
    }
    let _ = depth;
    out
}

fn split_paragraphs(text: &str) -> Vec<String> {
    text.split('\n').map(|s| s.trim_end().to_string()).collect()
}

/// 标题识别：编号模式优先，其次是「前后空行包裹的短行」。
fn heading_level(paras: &[String], i: usize) -> Option<usize> {
    let p = paras[i].trim();
    if p.is_empty() || p.chars().count() > 60 {
        return None;
    }
    let has_tail_punct = p.ends_with('。')
        || p.ends_with('，')
        || p.ends_with(',')
        || p.ends_with('、')
        || p.ends_with('；')
        || p.ends_with(';')
        || p.ends_with('.')
        || p.ends_with('！')
        || p.ends_with('？');
    // 第一章 / 第1节 / 第一部分
    if let Some(lv) = numbered_heading(p) {
        return Some(lv);
    }
    if p.chars().count() > 40 || has_tail_punct {
        return None;
    }
    // 「前后是空行」的短行视为二级标题：中文书里常见「序」「后记」这类无编号标题
    let before_blank = i == 0 || paras[i - 1].trim().is_empty();
    let after_body = paras
        .get(i + 1)
        .map(|n| n.trim().chars().count() > 20)
        .unwrap_or(false);
    if before_blank && after_body && !p.contains('：') && !p.contains(':') {
        return Some(2);
    }
    None
}

fn numbered_heading(p: &str) -> Option<usize> {
    let c: Vec<char> = p.chars().collect();
    if c.len() < 2 {
        return None;
    }
    let head: String = c.iter().take(6).collect();
    if head.starts_with("第") {
        // 第X章 / 第X节 / 第X篇 / 第X部分
        let rest: String = c.iter().skip(1).collect();
        let (num, tail) = split_num_head(&rest);
        if num.is_empty() {
            return None;
        }
        let tail = tail.trim_start();
        for (kw, lv) in [("章", 1usize), ("篇", 1), ("卷", 1), ("部", 1), ("节", 2), ("回", 1)] {
            if tail.starts_with(kw) {
                return Some(lv);
            }
        }
        if tail.starts_with("部分") {
            return Some(1);
        }
        return None;
    }
    // 一、二、三、
    let cn = ['一', '二', '三', '四', '五', '六', '七', '八', '九', '十'];
    if cn.contains(&c[0]) && (c[1] == '、' || c[1] == '．') {
        return Some(2);
    }
    // 1. / 1.2 / 1.2.3
    if c[0].is_ascii_digit() {
        let mut level = 1usize;
        let mut j = 0usize;
        while j < c.len() {
            if c[j].is_ascii_digit() {
                j += 1;
                continue;
            }
            if c[j] == '.' && j + 1 < c.len() && c[j + 1].is_ascii_digit() {
                level += 1;
                j += 1;
                continue;
            }
            break;
        }
        let rest: String = c[j..].iter().collect();
        let trimmed = rest.trim_start();
        if trimmed.is_empty() || trimmed.starts_with(' ') || trimmed.starts_with('.') || trimmed.starts_with('、') {
            // 只有编号本身就是标题的情况（如「1.2 背景」）才认，避免误判
            if !rest.is_empty() || p.chars().count() <= 12 {
                return Some(level.min(3));
            }
        }
        return None;
    }
    // Chapter N
    let low = p.to_ascii_lowercase();
    if low.starts_with("chapter ") || low.starts_with("part ") {
        return Some(1);
    }
    None
}

fn split_num_head(s: &str) -> (String, String) {
    let mut num = String::new();
    let mut cut: Option<usize> = None;
    for (idx, ch) in s.char_indices() {
        if ch.is_ascii_digit() || ch.is_whitespace() || "一二三四五六七八九十零百千".contains(ch) {
            num.push(ch);
        } else {
            cut = Some(idx);
            break;
        }
    }
    match cut {
        Some(idx) => (num, s[idx..].to_string()),
        None => (num, String::new()),
    }
}

fn esc_keep_spaces(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

// ---------------------------------------------------------------- 文档属性

/// 从 `\x05SummaryInformation` 里取标题与作者（取不到就用空串）。
fn summary_info(comp: &mut CompoundFile<Cursor<Vec<u8>>>) -> (String, String) {
    let Some(buf) = read_stream(comp, "\u{5}SummaryInformation") else {
        return (String::new(), String::new());
    };
    let mut title = String::new();
    let mut author = String::new();
    if let Some(props) = property_set(&buf) {
        for (pid, val) in props {
            match pid {
                0x02 if title.is_empty() => title = val,
                0x04 if author.is_empty() => author = val,
                _ => {}
            }
        }
    }
    (title, author)
}

/// 文档属性的单字节字符串解码。
///
/// Word 97 的 `\x05SummaryInformation` 里 VT_LPSTR 用的是写出时的 ANSI 代码页，
/// 文件本身不记录代码页，只能按「最可能」顺序试：严格 UTF-8 → GB18030（中文
/// Word 的默认 ANSI 页）→ windows-1252 兜底。三条都是纯 Rust 表驱动解码，
/// 不会因为猜错而解码失败（最坏只是个别字符不准），比固定 cp1252 明显更稳。
fn decode_prop_str(raw: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(raw) {
        if !s.contains('\u{FFFD}') {
            return s.trim().to_string();
        }
    }
    let (gb, _, bad) = encoding_rs::GB18030.decode(raw);
    if !bad && !gb.contains('\u{FFFD}') {
        return gb.trim().to_string();
    }
    let (s, _, _) = encoding_rs::WINDOWS_1252.decode(raw);
    s.trim().to_string()
}

/// 极简属性集（OLE PS）解析：只取 VT_LPSTR 字符串。
fn property_set(buf: &[u8]) -> Option<Vec<(u32, String)>> {
    if le16(buf, 0)? != 0xFFFE {
        return None;
    }
    let sections = le32(buf, 24)? as usize;
    if sections == 0 {
        return None;
    }
    let sec_off = le32(buf, 28 + 16)? as usize;
    let num_props = le32(buf, sec_off + 4)? as usize;
    let mut out = Vec::new();
    for i in 0..num_props {
        let entry = sec_off + 8 + i * 8;
        let pid = le32(buf, entry)?;
        let poff = le32(buf, entry + 4)? as usize;
        let at = sec_off + poff;
        let vt = le32(buf, at)?;
        if vt != 0x1E {
            continue;
        }
        let len = le32(buf, at + 4)? as usize;
        let start = at + 8;
        if len == 0 {
            continue;
        }
        let end = (start + len).min(buf.len());
        let raw = &buf[start..end];
        let raw = raw.split(|b| *b == 0).next().unwrap_or(&[]);
        let s = decode_prop_str(raw);
        if !s.is_empty() {
            out.push((pid, s));
        }
    }
    Some(out)
}

// ---------------------------------------------------------------- 样本生成

/// 自检用：生成一个真实的 Word 97 二进制文档。
///
/// 结构：OLE 复合文档（`cfb` 写）→ `WordDocument` 流（FIB + 两段正文）+
/// `1Table` 流（CLX 片段表）＋ `\x05SummaryInformation`（标题/作者）。
/// 两段正文刻意一段走 cp1252 单字节、一段走 UTF-16LE，把片段表的两个分支都覆盖到。
pub fn build_sample_doc(title: &str, author: &str, paras: &[(&str, usize)]) -> Vec<u8> {
    // paras: (文本, 标题级别)，级别 0 表示正文段落
    let mut ascii_part = String::new();
    let mut wide_part = String::new();
    for (text, lv) in paras {
        let line = if *lv == 0 {
            format!("{text}\r")
        } else {
            format!("{text}\r")
        };
        if line.is_ascii() {
            ascii_part.push_str(&line);
        } else {
            wide_part.push_str(&line);
        }
    }
    if ascii_part.is_empty() {
        ascii_part.push_str("Sample\r");
    }

    let ascii_bytes = ascii_part.as_bytes();
    let wide_bytes: Vec<u8> = wide_part
        .encode_utf16()
        .flat_map(|u| u.to_le_bytes())
        .collect();

    let wd_base = 0x400usize;
    let ascii_at = wd_base;
    let wide_at = wd_base + ascii_bytes.len() + 0x10;

    let mut wd = vec![0u8; wide_at + wide_bytes.len() + 0x10];
    wd[0..2].copy_from_slice(&0xA5ECu16.to_le_bytes());
    wd[2..4].copy_from_slice(&193u16.to_le_bytes()); // nFib = Word 97
    wd[0x0A..0x0C].copy_from_slice(&(0x0200u16 | 0x0004u16).to_le_bytes()); // 1Table + fComplex
    wd[0x18..0x1C].copy_from_slice(&(wd_base as u32).to_le_bytes()); // fcMin
    let fc_mac = (wd.len().saturating_sub(8)) as u32;
    wd[0x1C..0x20].copy_from_slice(&fc_mac.to_le_bytes()); // fcMac
    wd[ascii_at..ascii_at + ascii_bytes.len()].copy_from_slice(ascii_bytes);
    wd[wide_at..wide_at + wide_bytes.len()].copy_from_slice(&wide_bytes);

    let cp0 = ascii_part.chars().count() as u32;
    let cp1 = cp0 + wide_part.chars().count() as u32;

    // CLX：仅一个 Pcdt（0x02 + lcb + PlcPcd）
    let mut plc: Vec<u8> = Vec::new();
    for cp in [0u32, cp0, cp1] {
        plc.extend_from_slice(&cp.to_le_bytes());
    }
    // PCD0：压缩（cp1252），fc = (offset*2) | 0x40000000
    let fc0 = ((ascii_at as u32) << 1) | 0x4000_0000;
    plc.extend_from_slice(&[0u8, 0u8]); // flags
    plc.extend_from_slice(&fc0.to_le_bytes());
    plc.extend_from_slice(&[0u8, 0u8]); // prm
    // PCD1：UTF-16LE
    plc.extend_from_slice(&[0u8, 0u8]);
    plc.extend_from_slice(&(wide_at as u32).to_le_bytes());
    plc.extend_from_slice(&[0u8, 0u8]);

    let mut table: Vec<u8> = Vec::new();
    table.push(0x02);
    table.extend_from_slice(&(plc.len() as u32).to_le_bytes());
    table.extend_from_slice(&plc);

    wd[0x4C..0x50].copy_from_slice(&cp1.to_le_bytes()); // ccpText
    wd[0x01A2..0x01A6].copy_from_slice(&0u32.to_le_bytes()); // fcClx（占位，下面回填）
    wd[0x01A6..0x01AA].copy_from_slice(&(table.len() as u32).to_le_bytes());

    let summary = build_summary_information(title, author);

    let mut comp = CompoundFile::create(Cursor::new(Vec::new())).expect("DOC 样本容器创建失败");
    {
        let mut s = comp.create_stream("/WordDocument").expect("WordDocument 流创建失败");
        use std::io::Write;
        s.write_all(&wd).expect("WordDocument 写入失败");
    }
    {
        let mut s = comp.create_stream("/1Table").expect("1Table 流创建失败");
        use std::io::Write;
        s.write_all(&table).expect("1Table 写入失败");
    }
    {
        let mut s = comp
            .create_stream("/\u{5}SummaryInformation")
            .expect("SummaryInformation 流创建失败");
        use std::io::Write;
        s.write_all(&summary).expect("SummaryInformation 写入失败");
    }
    let cursor = comp.into_inner();
    let out: Vec<u8> = cursor.into_inner();
    // fcClx 指到表流偏移 0；读取端是 `table[clx_off..clx_off+clx_len]`，自洽。
    out
}

fn build_summary_information(title: &str, author: &str) -> Vec<u8> {
    // 标题/作者都按 cp1252 无法表示的字符会被替换，样本里用 ASCII 更稳
    let t = title.as_bytes().to_vec();
    let a = author.as_bytes().to_vec();
    let mut body: Vec<u8> = Vec::new();
    // 属性区：numProps(4) + (pid, offset)*
    let mut props: Vec<(u32, Vec<u8>)> = Vec::new();
    for (pid, val) in [(0x02u32, t), (0x04u32, a)] {
        let mut v: Vec<u8> = Vec::new();
        v.extend_from_slice(&0x1Eu32.to_le_bytes()); // VT_LPSTR
        v.extend_from_slice(&((val.len() + 1) as u32).to_le_bytes());
        v.extend_from_slice(&val);
        v.push(0);
        props.push((pid, v));
    }
    let header_len = 8 + props.len() * 8;
    let mut offsets: Vec<u32> = Vec::new();
    let mut at = header_len as u32;
    for (_, v) in &props {
        offsets.push(at);
        at += v.len() as u32;
    }
    body.extend_from_slice(&(props.len() as u32).to_le_bytes());
    for (i, (pid, _)) in props.iter().enumerate() {
        body.extend_from_slice(&pid.to_le_bytes());
        body.extend_from_slice(&offsets[i].to_le_bytes());
    }
    for (_, v) in &props {
        body.extend_from_slice(v);
    }

    let mut out: Vec<u8> = vec![0u8; 48];
    out[0..2].copy_from_slice(&0xFFFEu16.to_le_bytes());
    out[2..4].copy_from_slice(&0u16.to_le_bytes());
    out[24..28].copy_from_slice(&1u32.to_le_bytes()); // section 数
    out[28 + 16..28 + 20].copy_from_slice(&48u32.to_le_bytes()); // 第一段偏移
    out.extend_from_slice(&((body.len() + 8) as u32).to_le_bytes()); // 段长度
    out.extend_from_slice(&(props.len() as u32).to_le_bytes());
    out.extend_from_slice(&body[4..]);
    out
}
