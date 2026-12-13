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

/// 超过此体积的 TXT 走惰性流式路径：打开时只扫索引，翻页才解析正文。
/// 8 MiB 以下的书仍走原来的精确章节识别（正文全在内存，目录更细）。
const LAZY_TXT_THRESHOLD: u64 = 8 * 1024 * 1024;
/// 惰性路径下单个分片的字节数。约 48 KiB：足够让一次解析只产生几千个块，
/// 首屏分片排版（400 块/片）能在毫秒级出图，同时目录不会膨胀到几十万条。
const LAZY_CHUNK_BYTES: usize = 48 * 1024;
/// 单行超过此字符数就强制按宽度切段。防止 base64 / 压缩内容 / 无换行长文
/// 被当成一个巨型段落，导致排版一次排几十万字符而 12 秒超时假死。
const MAX_LINE_CHARS: usize = 2000;

/// TXT：按体积分流——小书精确切章，超大书惰性流式索引。
pub fn open_txt(path: &Path) -> Result<FlatBook, String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("读取文件信息失败：{e}"))?;
    if meta.len() == 0 {
        return Err("文件为空（0 字节）".to_string());
    }
    if meta.len() >= LAZY_TXT_THRESHOLD {
        return open_txt_lazy(path, meta.len());
    }
    let bytes = std::fs::read(path).map_err(|e| format!("读取文件失败：{e}"))?;
    if looks_binary(&bytes) {
        return Err(
            "该文件是二进制内容，不是纯文本（可能扩展名被改错，或文件已损坏）".to_string(),
        );
    }
    // 伪装成 .txt 的 Base64 文件：解码后是 PDF/图片/压缩包等二进制。
    // 直接当文本排版会得到几十万字符的单行、排版超时假死；这里明确拦截并说明。
    if let Some(kind) = detect_base64_binary(&bytes) {
        return Err(format!(
            "这是一个 Base64 编码的 {kind} 文件（内容以 {kv} 开头），扩展名被改成了 .txt。当前阅读器不支持 {kind}，请用对应软件打开原文件。"
        , kv = kind_head(&bytes)));
    }
    let text = util::decode_text(&bytes);
    from_text(path, &text, "TXT", "", None)
}

/// 检测「文本内容其实是 Base64 编码的二进制文件」。
/// 只取开头若干字节做低成本判断：绝大多数是 base64 字母且解码头命中已知签名。
fn detect_base64_binary(bytes: &[u8]) -> Option<&'static str> {
    let head = &bytes[..bytes.len().min(4096)];
    // base64 的字符集合（忽略空白）
    let is_b64 = |b: u8| {
        b.is_ascii_alphanumeric() || b == b'+' || b == b'/' || b == b'='
    };
    let clean: Vec<u8> = head.iter().copied().filter(|b| !b.is_ascii_whitespace()).collect();
    if clean.len() < 64 {
        return None;
    }
    // 允许末尾填充 '='，其余必须全是 base64 字母
    let core = clean.trim_ascii_end();
    if !core.iter().all(|b| is_b64(*b) || *b == b'=') {
        return None;
    }
    // 取前 512 个 base64 字符解码，命中已知二进制签名才算
    let sample: Vec<u8> = core[..core.len().min(512)].iter().copied().collect();
    let dec = formats::base64_decode(std::str::from_utf8(&sample).ok()?)?;
    if dec.starts_with(b"%PDF-") {
        Some("PDF")
    } else if dec.starts_with(b"PK\x03\x04") {
        Some("ZIP/EPUB 压缩包")
    } else if dec.starts_with(b"\x89PNG") {
        Some("PNG 图片")
    } else if dec.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("JPEG 图片")
    } else if dec.starts_with(b"GIF8") {
        Some("GIF 图片")
    } else {
        None
    }
}

/// 给出原文开头的几个可打印字符，便于用户核对。
fn kind_head(bytes: &[u8]) -> String {
    String::from_utf8_lossy(&bytes[..bytes.len().min(12)]).into_owned()
}

/// 超大 TXT：一次线性扫描建立「章节标题 / 分片字节区间」索引。
///
/// 关键点：绝不 `read` 整文件、绝不 `split('\n').collect()`、绝不把每行做
/// `chars().collect()`。1900 万行只要按字节扫一遍（约百毫秒），内存只跟
/// 章节数有关。真正显示某章时才由 `FlatBook::read` 按区间 seek + 解码。
fn open_txt_lazy(path: &Path, total: u64) -> Result<FlatBook, String> {
    use std::io::Read;

    let mut file = std::fs::File::open(path).map_err(|e| format!("打开文件失败：{e}"))?;
    // 二进制粗检只看头部，不读全书
    let mut probe = vec![0u8; 8192.min(total as usize)];
    let mut pf = file.try_clone().map_err(|e| format!("打开文件失败：{e}"))?;
    let pn = pf.read(&mut probe).map_err(|e| format!("读取文件失败：{e}"))?;
    // Windows 上 try_clone 与原句柄共享文件游标：探测读了 8 KiB，主句柄也被带走。
    // 必须显式回到文件头，否则开头 8 KiB（含第一章标题）会被整个跳过。
    {
        use std::io::Seek;
        file.seek(std::io::SeekFrom::Start(0))
            .map_err(|e| format!("定位文件失败：{e}"))?;
    }
    if looks_binary(&probe[..pn]) {
        return Err(
            "该文件是二进制内容，不是纯文本（可能扩展名被改错，或文件已损坏）".to_string(),
        );
    }

    let display = path.display().to_string();
    let stem = util::file_stem(&display);
    let mut b = Builder::new("TXT", stem);

    // 1 MiB 块读 + 字节级找换行：避免对 1900 万行逐行调用 read_until（那是打开慢的主因）。
    let mut reader = file;
    let mut buf = vec![0u8; 1 << 20];
    let mut carry: Vec<u8> = Vec::with_capacity(256); // 跨块残留的半行
    let mut base: u64 = 0u64; // buf 首字节在文件中的绝对偏移
    // (标题, 正文起点, 是否真标题, 同标题已切片段数)
    let mut cur: Option<(String, u64, bool, usize)> = None;
    let mut cur_end: u64 = 0u64;
    let mut cur_bytes: usize = 0usize;
    let mut part: usize = 0usize;
    let mut chapters: Vec<(String, u64, u64)> = Vec::new();

    // 一行一条索引。写成宏而不是闭包，省去每行的借用检查与函数调用开销。
    macro_rules! on_line {
        ($raw:expr, $line_start:expr, $line_end:expr) => {{
            let raw = $raw;
            let line_start = $line_start;
            let line_end = $line_end;
            let mut took_heading = false;
            // 只有「看起来像标题」的行才做 UTF-8 解码 + 完整判定。
            // hybrid.txt 这类千万级 `aaaa123` 短行只比一次首字节就否掉。
            if quick_heading(raw) {
                let title_text = util::decode_text(raw).trim().to_string();
                if is_heading_line(&title_text) {
                    if let Some((t, s, _, _)) = cur.take() {
                        if cur_end > s {
                            chapters.push((t, s, cur_end));
                        }
                    }
                    // 0.4.5：标题行本身也是原文的一行，保留在正文区间里。
                    // 旧实现从 line_end 起算，把标题行整行丢掉——翻页后读者看到
                    // 的是「本章内容…」直接接上页末尾，中间的标题行消失。
                    // 现在区间从 line_start 起算，标题随正文一起渲染。
                    cur = Some((title_text, line_start, true, 0));
                    cur_end = line_end;
                    cur_bytes = (line_end - line_start) as usize;
                    took_heading = true;
                }
            }
            if !took_heading {
                if cur.is_none() {
                    part += 1;
                    cur = Some((format!("第 {} 部分", part), line_start, false, 0));
                    cur_end = line_start;
                }
                cur_end = line_end;
                cur_bytes += (line_end - line_start) as usize;
                if cur_bytes >= LAZY_CHUNK_BYTES {
                    let (t, s, headed, pieces) = cur.take().unwrap();
                    if cur_end > s {
                        let name = if !headed || pieces == 0 {
                            t.clone()
                        } else {
                            format!("{t}（续 {pieces}）")
                        };
                        chapters.push((name, s, cur_end));
                    }
                    let next = if headed {
                        t
                    } else {
                        part += 1;
                        format!("第 {} 部分", part)
                    };
                    cur = Some((next, line_end, headed, pieces + 1));
                    cur_end = line_end;
                    cur_bytes = 0;
                }
            }
        }};
    }

    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("扫描文件失败：{e}"))?;
        if n == 0 {
            break;
        }
        let mut start = 0usize;
        for i in 0..n {
            if buf[i] != b'\n' {
                continue;
            }
            let line_start = if carry.is_empty() {
                base + start as u64
            } else {
                base - carry.len() as u64
            };
            let line_end = base + i as u64 + 1;
            if carry.is_empty() {
                let mut e = i;
                while e > start && buf[e - 1] == b'\r' {
                    e -= 1;
                }
                on_line!(&buf[start..e], line_start, line_end);
            } else {
                carry.extend_from_slice(&buf[start..i]);
                while carry.last() == Some(&b'\r') {
                    carry.pop();
                }
                on_line!(&carry[..], line_start, line_end);
                carry.clear();
            }
            start = i + 1;
        }
        if start < n {
            carry.extend_from_slice(&buf[start..n]);
        }
        base += n as u64;
    }
    // 文件末尾没有换行的最后一行
    if !carry.is_empty() {
        let line_start = base - carry.len() as u64;
        let line_end = base;
        while carry.last() == Some(&b'\r') {
            carry.pop();
        }
        on_line!(&carry[..], line_start, line_end);
    }
    if let Some((t, s, _, _)) = cur.take() {
        if cur_end > s {
            chapters.push((t, s, cur_end));
        }
    }
    if chapters.is_empty() {
        return Err("文件中没有可显示的文本内容".to_string());
    }

    let ranges: Vec<(u64, u64)> = chapters.iter().map(|(_, s, e)| (*s, *e)).collect();
    b.txt_source(crate::book::TxtSource {
        path: path.to_path_buf(),
        ranges,
        total,
    });
    for (title, _, _) in &chapters {
        b.chapter(title.clone(), 0, "");
    }
    b.finish(path)
}

/// 快速预判一行是否「可能是章节标题」，只对通过者做完整解码与 `is_heading_line`。
///
/// 对 hybrid.txt 这种 1900 万行 `aaaa+数字` 的字典文件，这里只比较首字节即可
/// 全部否掉；否则逐行 `chars().collect()` 会直接把主线程拖死。
fn quick_heading(line: &[u8]) -> bool {
    let n = line.len();
    if n < 3 || n > 120 {
        return false;
    }
    let f = line[0];
    // 「第」的 UTF-8 编码是 E7 AC AC
    if f == 0xE7 && line.get(1) == Some(&0xAC) && line.get(2) == Some(&0xAC) {
        return true;
    }
    // 英文 Chapter / Part / Prologue / Epilogue
    if f.is_ascii_alphabetic() {
        let l = f.to_ascii_lowercase();
        if l == b'c' || l == b'p' || l == b'e' {
            let m = n.min(48);
            let s = String::from_utf8_lossy(&line[..m]).to_ascii_lowercase();
            return s.starts_with("chapter ")
                || s.starts_with("part ")
                || s.starts_with("prologue")
                || s.starts_with("epilogue");
        }
        return false;
    }
    // 短中文行：「序」「楔子」「番外」等固定标题
    if f >= 0xE0 && n <= 15 {
        return true;
    }
    false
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
/// 把超过 `max` 字符的单行按字符宽度切成多行（按 UTF-8 字符边界，不切坏汉字）。
/// 短行原样保留。返回值拥有数据，调用方后续统一借用即可。
fn wrap_long_lines(text: &str, max: usize) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / max + 16);
    let mut need_newline = false;
    for line in text.split('\n') {
        if need_newline {
            out.push('\n');
        }
        need_newline = true;
        let len = line.chars().count();
        if len <= max {
            out.push_str(line);
            continue;
        }
        let mut n = 0usize;
        for ch in line.chars() {
            if n == max {
                out.push('\n');
                n = 0;
            }
            out.push(ch);
            n += 1;
        }
    }
    out
}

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
    // 超长单行保护：base64 编码文件、压缩内容、无换行长文会整行塞进来，
    // 排版引擎一次排几十万字符必然超时假死。按固定字符宽度拆成多段，
    // 既保证单段能毫秒级排版，又不丢失任何字符。
    let norm = wrap_long_lines(&norm, MAX_LINE_CHARS);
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
        //
        // 0.4.5：标题行本身也是原文的一行，必须留在正文里。旧实现只把标题写进
        // 目录、正文从下一行开始，于是「第三章 构成逆商的三大支柱」这类标题在
        // 翻页时整行消失——用户读到的是「上页末尾 → 本章内容…」，中间的标题被
        // 吃掉。这里把 [标题行 .. 下一标题前] 全部作为正文，保证原文每一行都
        // 按原顺序渲染；目录仍用同一标题，二者不再二选一。
        let mut last_title = String::new();
        for (n, &start) in heads.iter().enumerate() {
            let end = heads.get(n + 1).copied().unwrap_or(lines.len());
            let title = lines[start].trim().to_string();
            let after = lines[start + 1..end].join("\n");
            if after.trim().is_empty() {
                continue;
            }
            if title == last_title {
                continue;
            }
            let body = lines[start..end].join("\n");
            b.chapter(title.clone(), 0, text_to_html(&body));
            last_title = title;
        }
    }
    if b.chapter_count() == 0 {
        // 没有可识别的章节标题（或标题后面全没正文）：按约 6000 字切分，切成多段保证目录可用。
        // 空行是优先切点；但像 base64 / 单行长文这样完全没有空行的，也要按字数硬切，
        // 否则一章几十万字符会在排版阶段超时假死。
        const PART_CHARS: usize = 6000;
        let mut parts: Vec<String> = Vec::new();
        let mut cur = String::new();
        let mut chars = 0usize;
        for line in &lines {
            let n = line.chars().count();
            let at_break = chars >= PART_CHARS;
            if at_break && (line.trim().is_empty() || chars + n > PART_CHARS * 2) {
                parts.push(std::mem::take(&mut cur));
                chars = 0;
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
///
/// UTF-16 / UTF-32 是合法的文本编码，其高位字节天然是 NUL（如 UTF-16LE 的
/// `'第'` = `0x2B 0x7B` 不含 NUL，但 ASCII 字符 `A` = `0x41 0x00` 含 NUL）。
/// 旧实现见到第一个 NUL 就判二进制，把 Windows 记事本另存为 Unicode 的
/// `.txt`（UTF-16LE BOM）、`.log` 等文本一律拒绝。这里先认 BOM：只要带
/// UTF-16/UTF-32 BOM 就按文本放行，`decode_text` 已经能正确解码这些编码。
fn looks_binary(bytes: &[u8]) -> bool {
    let head = &bytes[..bytes.len().min(8192)];
    // UTF-8 / UTF-16LE / UTF-16BE / UTF-32LE / UTF-32BE 的 BOM 一律视为文本。
    // 注意 UTF-32LE 的前两字节与 UTF-16LE 相同，必须先判 UTF-32。
    let has_text_bom = head.starts_with(&[0xEF, 0xBB, 0xBF])
        || head.starts_with(&[0xFF, 0xFE, 0x00, 0x00])
        || head.starts_with(&[0x00, 0x00, 0xFE, 0xFF])
        || head.starts_with(&[0xFF, 0xFE])
        || head.starts_with(&[0xFE, 0xFF]);
    if has_text_bom {
        return false;
    }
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

    #[test]
    fn quick_filter_skips_dictionary_lines() {
        // hybrid.txt 这类千万级字典短行必须在标题预判阶段就被否掉
        assert!(!quick_heading(b"aaaa123"));
        assert!(!quick_heading(b"aaahockey520"));
        assert!(!quick_heading(b"a1"));
        assert!(quick_heading("第一章 初见".as_bytes()));
        assert!(quick_heading(b"Chapter 12"));
        assert!(quick_heading("楔子".as_bytes()));
    }

    #[test]
    fn lazy_txt_indexes_without_loading_body() {
        use std::io::Write;
        let dir = std::env::temp_dir().join("epubrust_lazy_txt");
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("big.txt");
        let line = b"aaaa123\n";
        let mut f = std::fs::File::create(&p).unwrap();
        // 9 MiB 超过惰性阈值：全是无空行、无标题的短行
        for _ in 0..(9 * 1024 * 1024 / line.len()) {
            f.write_all(line).unwrap();
        }
        drop(f);

        let mut b = open_txt(&p).unwrap();
        assert!(b.txt_src.is_some(), "超大 TXT 必须走惰性路径");
        assert!(b.spine.len() > 100, "应按字节切成多片");
        let cached: usize = b.files.values().map(|v| v.len()).sum();
        assert!(cached < 4096, "正文不得在打开阶段进入内存");

        // 惰性读取中段章节：只解出这一片，内容正确
        let mid = b.spine.len() / 2;
        let href = b.spine[mid].clone();
        let html = b.read(&href).unwrap();
        assert!(String::from_utf8_lossy(&html).contains("aaaa123"));
        assert!(String::from_utf8_lossy(&html).contains("<p>"));

        std::fs::remove_file(&p).ok();
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn wrap_long_lines_splits_and_keeps_all_chars() {
        // 无换行的超长中文行必须按宽度切开，且一个字符都不能丢
        let one: String = "中文测试".repeat(1000);
        let wrapped = wrap_long_lines(&one, 2000);
        assert!(wrapped.contains('\n'), "超长行应被切开");
        let total: usize = wrapped.chars().filter(|c| *c != '\n').count();
        assert_eq!(total, one.chars().count(), "切分不能丢字符");

        // 短行保持原样，不多加换行
        assert_eq!(wrap_long_lines("甲乙\n丙丁", 2000), "甲乙\n丙丁");
        // UTF-8 汉字不会被切坏（能正常解析回原字）
        for line in wrapped.split('\n') {
            assert!(line.chars().all(|c| "中文测试".contains(c)));
        }
    }

    #[test]
    fn no_heading_long_single_line_splits_into_parts() {
        // 无标题、无空行的单行长文，必须切成多章，避免一章几十万字符排版超时
        let text = "这是一段连续正文".repeat(3000);
        let b = from_text(Path::new("t.txt"), &text, "TXT", "", None).unwrap();
        assert!(
            b.spine.len() > 1,
            "无空行长文应被切成多部分，实际 {} 章",
            b.spine.len()
        );
        // 每章正文都不能是巨型段落
        let max_html = b.files.values().map(|v| v.len()).max().unwrap_or(0);
        assert!(max_html < 40000, "单章 HTML 不应超过 40KB，实际 {max_html}");
    }

    #[test]
    fn base64_pdf_is_detected() {
        // 真实病历样本：Base64 编码的 PDF 伪装成 .txt
        let raw = b"JVBERi0xLjQKJdPr6eEKMSAwIG9iago8PC9UaXRsZSA8RkVGRjUxNjU5NjYyOEJCMDVGNTU+Ci9DcmVhdG9yIENocm9taXVt";
        assert_eq!(detect_base64_binary(raw), Some("PDF"));
        // 普通中文文本不应被误判
        assert_eq!(detect_base64_binary("第一章 这是一段正常中文正文".as_bytes()), None);
    }

    #[test]
    fn heading_line_stays_in_body() {
        // 0.4.5 回归：章节标题行必须留在正文，翻页时不能被吃掉
        let text = "第一章 开始\n正文一\n第三章 构成逆商的三大支柱\n本章内容：支柱一是认知心理学\n第四章 结束\n正文四\n";
        let b = from_text(Path::new("t.txt"), text, "TXT", "", None).unwrap();
        let key = b.spine[1].clone();
        let ch1 = String::from_utf8(b.files.get(&key).cloned().unwrap()).unwrap();
        assert!(
            ch1.contains("第三章 构成逆商的三大支柱"),
            "标题行必须作为正文第一行保留，实际：{ch1}"
        );
        assert!(ch1.contains("本章内容：支柱一是认知心理学"));
        // 目录仍然保留同一标题，正文与目录一致
        assert!(b.titles.iter().any(|t| t == "第三章 构成逆商的三大支柱"));
    }

    #[test]
    fn utf16_bom_is_text_not_binary() {
        // 0.4.5 回归：UTF-16LE BOM 的文本（ai.txt 同类）不能判为二进制
        let mut bytes = vec![0xFF, 0xFE];
        for u in "第三章 测试\n正文".encode_utf16() {
            bytes.extend_from_slice(&u.to_le_bytes());
        }
        assert!(!looks_binary(&bytes), "UTF-16LE 文本应视为纯文本");
        let text = util::decode_text(&bytes);
        assert!(text.contains("第三章 测试"));
        // UTF-16BE / UTF-32 同理
        let mut be = vec![0xFE, 0xFF];
        for u in "正文".encode_utf16() {
            be.extend_from_slice(&u.to_be_bytes());
        }
        assert!(!looks_binary(&be));
        // 真二进制仍要拒绝
        assert!(looks_binary(b"\x00\x01\x02\x03\xff\xfe\xfd\xfc"));
    }
}
