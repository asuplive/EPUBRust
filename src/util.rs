//! 通用工具：EPUB 内部路径归一化、href 解析、文本编码识别。
//!
//! EPUB 内部路径总是使用 `/` 作为分隔符，并且可能是相对路径、含 `./`、`../`、
//! URL 百分号编码或带 `#fragment`。这里统一归一化成 zip 内可直接查找的形式。

/// 取路径的父目录（zip 内路径，使用 `/`）。
pub fn parent_dir(path: &str) -> String {
    match path.rfind('/') {
        Some(i) => path[..i].to_string(),
        None => String::new(),
    }
}

/// 去掉 `#fragment` 与 `?query`。
pub fn strip_fragment(s: &str) -> String {
    let s = match s.find('#') {
        Some(i) => &s[..i],
        None => s,
    };
    match s.find('?') {
        Some(i) => s[..i].to_string(),
        None => s.to_string(),
    }
}

/// 百分号解码（`%E4%B8%AD` -> 字节流 -> UTF-8 文本）。
pub fn percent_decode(s: &str) -> String {
    if !s.contains('%') {
        return s.to_string();
    }
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push((hi * 16 + lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    match String::from_utf8(out) {
        Ok(text) => text,
        // 解码失败时退回原字符串，保证不 panic
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    }
}

/// 归一化 zip 内路径：解析 `.` 与 `..`，去掉重复斜杠与开头的 `/`。
pub fn normalize(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}

/// 把 `href` 相对 `base_dir` 解析为 zip 内的绝对路径。
pub fn resolve_path(base_dir: &str, href: &str) -> String {
    let href = percent_decode(&strip_fragment(href.trim()));
    let joined = if let Some(rest) = href.strip_prefix('/') {
        rest.to_string()
    } else if base_dir.is_empty() {
        href.clone()
    } else {
        format!("{}/{}", base_dir.trim_end_matches('/'), href)
    };
    normalize(&joined)
}

/// 文本解码：优先 UTF-8；失败时尝试 GB18030（中文电子书常见），最后退化为 Latin-1。
pub fn decode_text(bytes: &[u8]) -> String {
    let b = if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        &bytes[3..]
    } else {
        bytes
    };
    // UTF-32 BOM 必须先判（LE 的前两字节与 UTF-16LE BOM 相同）。
    if b.starts_with(&[0xFF, 0xFE, 0x00, 0x00]) {
        return decode_utf32(&b[4..], true);
    }
    if b.starts_with(&[0x00, 0x00, 0xFE, 0xFF]) {
        return decode_utf32(&b[4..], false);
    }
    if b.starts_with(&[0xFF, 0xFE]) {
        return decode_utf16(&b[2..], true);
    }
    if b.starts_with(&[0xFE, 0xFF]) {
        return decode_utf16(&b[2..], false);
    }
    if let Ok(s) = std::str::from_utf8(b) {
        return s.to_string();
    }
    // 非 UTF-8：先按 GB18030 试解，若能得到中文则采用。
    let (gbk, _, _) = encoding_rs::GBK.decode(b);
    if gbk.chars().any(|c| is_cjk(c)) {
        return gbk.into_owned();
    }
    let (latin, _, _) = encoding_rs::WINDOWS_1252.decode(b);
    latin.into_owned()
}

fn is_cjk(c: char) -> bool {
    matches!(c as u32, 0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0x3000..=0x303F)
}

fn decode_utf16(bytes: &[u8], little_endian: bool) -> String {
    let mut units: Vec<u16> = Vec::with_capacity(bytes.len() / 2);
    let mut i = 0;
    while i + 1 < bytes.len() {
        let v = if little_endian {
            u16::from_le_bytes([bytes[i], bytes[i + 1]])
        } else {
            u16::from_be_bytes([bytes[i], bytes[i + 1]])
        };
        units.push(v);
        i += 2;
    }
    String::from_utf16_lossy(&units)
}

/// UTF-32 解码（带 BOM 的 .txt/.log 偶见，按 Unicode 标量逐个转换）。
fn decode_utf32(bytes: &[u8], little_endian: bool) -> String {
    let mut out = String::with_capacity(bytes.len() / 4);
    let mut i = 0;
    while i + 3 < bytes.len() {
        let v = if little_endian {
            u32::from_le_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]])
        } else {
            u32::from_be_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]])
        };
        if let Some(c) = char::from_u32(v) {
            out.push(c);
        }
        i += 4;
    }
    out
}

/// 取文件名（含扩展名）。
pub fn file_name(path: &str) -> String {
    // 同时按 '/' 与 '\\' 切分：zip 内部路径用 '/'，Windows 本地路径用 '\\'。
    path.rsplit(['/', '\\']).next().unwrap_or(path).to_string()
}

/// 取去掉扩展名的文件名，用于章节标题兜底。
pub fn file_stem(path: &str) -> String {
    let name = file_name(path);
    match name.rfind('.') {
        Some(i) => name[..i].to_string(),
        None => name,
    }
}

/// Unix 秒时间戳。
pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 把 Unix 秒转换为 `YYYY-MM-DD HH:MM` 文本（不依赖 chrono）。
pub fn format_time(ts: u64) -> String {
    if ts == 0 {
        return "-".to_string();
    }
    // 以 1970-01-01 为基准做民用历换算
    let days = (ts / 86_400) as i64;
    let secs_of_day = ts % 86_400;
    let (y, m, d) = civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        y,
        m,
        d,
        secs_of_day / 3600,
        (secs_of_day % 3600) / 60
    )
}

/// Howard Hinnant 的 civil_from_days 算法。
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// 固定版式诊断日志：设置 `EPUBRUST_DEBUG_FIXED=1` 后，把版式识别与绘制
/// 计数追加到 exe 同目录的 `fixed_debug.log`。
///
/// release 版以 `windows_subsystem = "windows"` 链接，没有控制台，
/// `eprintln!` 的内容看不见，所以诊断只能落文件。
pub fn fixed_log(msg: &str) {
    let off = std::env::var("EPUBRUST_DEBUG_FIXED")
        .map(|v| v != "1")
        .unwrap_or(true);
    if off {
        return;
    }
    let path = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("fixed_debug.log")))
        .unwrap_or_else(|| std::path::PathBuf::from("fixed_debug.log"));
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        use std::io::Write;
        let _ = writeln!(f, "{}", msg);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_relative() {
        assert_eq!(resolve_path("OEBPS/text", "../images/a.png"), "OEBPS/images/a.png");
        assert_eq!(resolve_path("", "content.opf"), "content.opf");
        assert_eq!(resolve_path("OEBPS", "./chapter-1.xhtml#p3"), "OEBPS/chapter-1.xhtml");
        assert_eq!(resolve_path("OEBPS", "/OEBPS/nav.xhtml"), "OEBPS/nav.xhtml");
    }

    #[test]
    fn percent() {
        assert_eq!(percent_decode("%E4%B8%AD%E6%96%87.xhtml"), "中文.xhtml");
    }

    #[test]
    fn decode_utf8_and_gbk() {
        assert_eq!(decode_text("中文".as_bytes()), "中文");
        // GBK 编码的“中文”
        assert_eq!(decode_text(&[0xD6, 0xD0, 0xCE, 0xC4]), "中文");
    }
}
