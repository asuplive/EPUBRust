//! Windows 快捷方式（`.lnk` / [MS-SHLLINK]）解析。
//!
//! 目标：把用户拖入（或命令行传入）的 `.lnk` 还原成它指向的真实文件/目录，
//! 之后完全走与直接拖入目标文件相同的打开流程。
//!
//! 只做纯 Rust 的字节解析，不调用 COM（`IShellLink`），因此不受 STA 线程、
//! 目标不存在、网络位置等 COM 失败条件的影响：
//!
//! 1. 解析 ShellLinkHeader 的 `LinkFlags`；
//! 2. 跳过 `LinkTargetIDList`；
//! 3. 解析 `LinkInfo`（VolumeID / LocalBasePath / 网络路径 + 公共后缀）；
//! 4. 解析 StringData（RELATIVE_PATH / WORKING_DIR 拼出相对目标）；
//! 5. 以上都拿不到时，在原始字节里扫描形如 `X:\...` / `\\server\share\...` 的路径。
//!
//! 最终只返回**真实存在**的候选；全部不存在时给出中文可读的失败原因。

use std::path::{Path, PathBuf};

/// {00021401-0000-0000-C000-000000000046}，即 ShellLinkHeader 的 CLSID。
const LINK_CLSID: [u8; 16] = [
    0x01, 0x14, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46,
];

/// 判断路径是否以 `.lnk` 结尾（大小写不敏感）。
pub fn is_lnk(path: &Path) -> bool {
    path.extension()
        .map(|e| e.eq_ignore_ascii_case("lnk"))
        .unwrap_or(false)
}

/// 解析快捷方式链：`.lnk` 指向 `.lnk` 时最多跟 4 层。
pub fn resolve(path: &Path) -> Result<PathBuf, String> {
    let mut cur = path.to_path_buf();
    for _ in 0..4 {
        if !is_lnk(&cur) {
            return Ok(cur);
        }
        cur = resolve_once(&cur)?;
    }
    Err("快捷方式嵌套层数过多（疑似循环快捷方式）。".to_string())
}

/// 解析单个 `.lnk` 文件，返回它指向的目标（要求目标真实存在）。
fn resolve_once(path: &Path) -> Result<PathBuf, String> {
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| path.display().to_string());
    let data = std::fs::read(path).map_err(|e| format!("读取快捷方式《{name}》失败：{e}"))?;
    if data.len() < 0x4C {
        return Err(format!("《{name}》不是有效的 Windows 快捷方式（文件过小）。"));
    }
    let header_size = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    if header_size != 0x4C || data[4..20] != LINK_CLSID {
        return Err(format!(
            "《{name}》不是有效的 Windows 快捷方式（文件头不匹配）。"
        ));
    }
    let flags = u32::from_le_bytes([data[0x14], data[0x15], data[0x16], data[0x17]]);
    let wide = flags & 0x80 != 0; // IsUnicode

    // ---- 候选目标（按可信度从高到低）
    let mut cands: Vec<String> = Vec::new();
    let mut off = 0x4Cusize;

    // LinkTargetIDList：只有长度前缀，内容按 Shell Item 序列编码，这里整体跳过。
    if flags & 0x01 != 0 && data.len() >= off + 2 {
        let sz = u16::from_le_bytes([data[off], data[off + 1]]) as usize;
        off += 2 + sz;
    }

    // LinkInfo：本机绝对路径的主要来源
    if flags & 0x02 != 0 {
        let (mut info_paths, consumed) = parse_link_info(&data, off);
        cands.append(&mut info_paths);
        off += consumed;
    }

    // StringData：按 NAME / RELATIVE_PATH / WORKING_DIR 顺序出现
    let mut rel: Option<String> = None;
    let mut workdir: Option<String> = None;
    let mut p = off.min(data.len());
    for slot in 0u8..5 {
        let present = match slot {
            0 => flags & 0x04 != 0,
            1 => flags & 0x08 != 0,
            2 => flags & 0x10 != 0,
            3 => flags & 0x20 != 0,
            _ => flags & 0x40 != 0,
        };
        if !present {
            continue;
        }
        let Some((s, used)) = read_string_data(&data, p, wide) else {
            break;
        };
        p += used;
        match slot {
            1 => rel = Some(s),
            2 => workdir = Some(s),
            _ => {}
        }
    }
    if let (Some(w), Some(r)) = (workdir.as_deref(), rel.as_deref()) {
        if !w.trim().is_empty() && !r.trim().is_empty() {
            cands.push(
                Path::new(w)
                    .join(r)
                    .to_string_lossy()
                    .to_string(),
            );
        }
    }
    if let Some(r) = rel.as_deref() {
        if !r.trim().is_empty() {
            cands.push(r.to_string());
        }
    }

    // 兜底：直接在字节里扫路径（有些安装程序写的 .lnk 不带 LinkInfo）
    cands.extend(scan_paths(&data));

    for c in &cands {
        let cleaned = clean_path(c);
        if cleaned.is_empty() {
            continue;
        }
        let pb = PathBuf::from(&cleaned);
        if pb.exists() {
            return Ok(pb);
        }
    }

    // 全部不存在：给出最像目标的那条，便于用户自查
    let hint = cands
        .iter()
        .map(|c| clean_path(c))
        .find(|c| !c.is_empty());
    let tail = match hint {
        Some(h) => format!("快捷方式记录的目标是《{h}》，但它现在不存在（可能已被移动、删除或所在磁盘未连接）。"),
        None => "没有从快捷方式里解析出任何可用的路径信息（网络位置、UWP 应用快捷方式或已损坏）。".to_string(),
    };
    Err(format!(
        "无法通过快捷方式《{name}》打开文件：{tail}请右键该快捷方式查看「目标」，或直接拖入目标文件。"
    ))
}

/// 解析 `LinkInfo` 结构；返回（候选路径列表，整个结构占用的字节数）。
fn parse_link_info(data: &[u8], base: usize) -> (Vec<String>, usize) {
    let mut out = Vec::new();
    if base + 4 > data.len() {
        return (out, 0);
    }
    let size = read_u32(data, base) as usize;
    if size == 0 || base + size > data.len() || size < 0x1C {
        return (out, 0);
    }
    let header = read_u32(data, base + 4) as usize;
    let flags = read_u32(data, base + 8);
    let vol_off = read_u32(data, base + 12) as usize;
    let local_off = read_u32(data, base + 16) as usize;
    let net_off = read_u32(data, base + 20) as usize;
    let suffix_off = read_u32(data, base + 24) as usize;
    // HeaderSize >= 0x24 才有 Unicode 版本的两条路径
    let local_off_u = if header >= 0x24 && base + 32 <= data.len() {
        read_u32(data, base + 28) as usize
    } else {
        0
    };
    let suffix_off_u = if header >= 0x24 && base + 32 <= data.len() {
        read_u32(data, base + 32) as usize
    } else {
        0
    };

    let suffix = read_z_string(data, base, suffix_off_u, true)
        .or_else(|| read_z_string(data, base, suffix_off, false))
        .unwrap_or_default();

    // VolumeIDAndLocalBasePath
    if flags & 0x01 != 0 {
        for wide in [true, false] {
            let o = if wide { local_off_u } else { local_off };
            if let Some(p) = read_z_string(data, base, o, wide) {
                if !p.trim().is_empty() {
                    out.push(format!("{p}{suffix}"));
                }
            }
        }
        // VolumeID 里的卷标没用，但 CommonPathSuffix 已经拼上了
        let _ = vol_off;
    }

    // CommonNetworkRelativeLink：\\server\share + 公共后缀
    if flags & 0x02 != 0 && net_off != 0 {
        if let Some(net) = parse_net_link(data, base + net_off, base, size, &suffix) {
            out.push(net);
        }
    }
    (out, size)
}

/// 解析 `CommonNetworkRelativeLink`，拼出 `\\server\share\dir\file`。
fn parse_net_link(data: &[u8], at: usize, base: usize, limit: usize, suffix: &str) -> Option<String> {
    if at + 0x14 > data.len() || at + 0x14 > base + limit {
        return None;
    }
    let size = read_u32(data, at) as usize;
    let flags = read_u32(data, at + 4);
    let _net_name_off = read_u32(data, at + 8);
    let net_name_off_u = read_u32(data, at + 12) as usize;
    let _device_name_off = read_u32(data, at + 16);
    let _provider = read_u32(data, at + 20);
    let usable_wide = size >= 0x1C && flag_net_unicode(flags);
    let _ = _net_name_off;
    let _ = _device_name_off;
    let net = read_z_string(data, at, net_name_off_u, usable_wide)
        .or_else(|| read_z_string(data, at, net_name_off_u, false))?;
    let net = net.trim_end_matches('\\');
    if net.trim().is_empty() {
        None
    } else {
        Some(format!("{net}\\{suffix}"))
    }
}

fn flag_net_unicode(flags: u32) -> bool {
    // ValidNetType(0x02) 之外，0x01 = ValidDevice，0x02 用于 NetType；
    // Unicode 版本靠 Size>=0x1C 判断，这里保守按 0x8000 位不存在处理。
    flags != 0
}

fn read_u32(data: &[u8], at: usize) -> u32 {
    if at + 4 > data.len() {
        return 0;
    }
    u32::from_le_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]])
}

/// 读 `LinkInfo` 内的以 0 结尾字符串：`wide=true` 按 UTF-16LE，否则按 ANSI。
fn read_z_string(data: &[u8], base: usize, off: usize, wide: bool) -> Option<String> {
    if off == 0 {
        return None;
    }
    let start = base + off;
    if start >= data.len() {
        return None;
    }
    if wide {
        let mut units: Vec<u16> = Vec::new();
        let mut i = start;
        while i + 1 < data.len() {
            let u = u16::from_le_bytes([data[i], data[i + 1]]);
            if u == 0 {
                break;
            }
            units.push(u);
            i += 2;
            if units.len() > 4096 {
                break;
            }
        }
        Some(String::from_utf16_lossy(&units))
    } else {
        let mut bytes: Vec<u8> = Vec::new();
        let mut i = start;
        while i < data.len() {
            if data[i] == 0 {
                break;
            }
            bytes.push(data[i]);
            i += 1;
            if bytes.len() > 4096 {
                break;
            }
        }
        Some(crate::util::decode_text(&bytes))
    }
}

/// 读 StringData 记录（`u16` 字符数 + 字符）；返回（字符串，占用的字节数）。
fn read_string_data(data: &[u8], at: usize, wide: bool) -> Option<(String, usize)> {
    if at + 2 > data.len() {
        return None;
    }
    let count = u16::from_le_bytes([data[at], data[at + 1]]) as usize;
    let mut i = at + 2;
    if wide {
        let mut units: Vec<u16> = Vec::with_capacity(count);
        for _ in 0..count {
            if i + 2 > data.len() {
                return None;
            }
            units.push(u16::from_le_bytes([data[i], data[i + 1]]));
            i += 2;
        }
        Some((String::from_utf16_lossy(&units), i - at))
    } else {
        if i + count > data.len() {
            return None;
        }
        let s = crate::util::decode_text(&data[i..i + count]);
        Some((s, 2 + count))
    }
}

/// 在原始字节里扫描形如 `X:\path` 或 `\\server\share` 的字符串。
fn scan_paths(data: &[u8]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();

    // UTF-16LE：把整段按宽字符解码后按控制字符切段
    if data.len() >= 8 {
        let units: Vec<u16> = data
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        let s = String::from_utf16_lossy(&units);
        for seg in s.split(|c: char| c.is_control() || c == '\u{0}' || c == '"') {
            let t = seg.trim();
            if looks_like_path(t) {
                out.push(t.to_string());
            }
        }
    }

    // ANSI / 本地代码页：整段解码后同样切段
    let ansi = crate::util::decode_text(data);
    for seg in ansi.split(|c: char| c.is_control() || c == '\u{0}' || c == '"') {
        let t = seg.trim();
        if looks_like_path(t) {
            out.push(t.to_string());
        }
    }
    out
}

fn looks_like_path(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() < 4 {
        return false;
    }
    // 盘符路径：C:\ 或 C:/
    let drive = b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/');
    // UNC：\\server\share
    let unc = b[0] == b'\\' && b[1] == b'\\' && b.len() > 4;
    (drive || unc) && !s.contains('\u{FFFD}')
}

/// 去掉引号、展开 `%VAR%`，并裁剪首尾空白。
fn clean_path(raw: &str) -> String {
    let mut s = raw.trim().trim_matches('"').trim().to_string();
    if s.starts_with("file://") {
        s = crate::util::percent_decode(s.trim_start_matches("file://"));
        // `file:///C:/a/b` 这类 URI 常见正斜杠，统一成 Windows 分隔符
        s = s.replace('/', "\\");
        // URI 形式是 `/C:/...`，去掉盘符前的多余斜杠
        if s.starts_with('\\') && s.len() > 3 && s.as_bytes()[2] == b':' {
            s = s[1..].to_string();
        }
    }
    // 转义写法的 `C:\\a\\b` 折叠成单反斜杠；UNC 前缀 `\\server` 必须保留
    if !s.starts_with("\\\\") && s.contains("\\\\") {
        while s.contains("\\\\") {
            s = s.replace("\\\\", "\\");
        }
    }
    // %USERPROFILE%\... 之类：用当前进程环境变量展开
    if s.contains('%') {
        let mut out = String::new();
        let mut rest = s.as_str();
        while let Some(i) = rest.find('%') {
            out.push_str(&rest[..i]);
            let after = &rest[i + 1..];
            match after.find('%') {
                Some(j) => {
                    let key = &after[..j];
                    match std::env::var(key) {
                        Ok(v) => out.push_str(&v),
                        Err(_) => {
                            out.push('%');
                            out.push_str(key);
                            out.push('%');
                        }
                    }
                    rest = &after[j + 1..];
                }
                None => {
                    out.push_str(&rest[i..]);
                    rest = "";
                    break;
                }
            }
        }
        out.push_str(rest);
        s = out;
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_expands_env() {
        let s = clean_path("  \"C:\\\\a\\\\b.txt\"  ");
        assert_eq!(s, r"C:\a\b.txt");
    }

    #[test]
    fn looks_like_path_basic() {
        assert!(looks_like_path(r"D:\books\a.txt"));
        assert!(looks_like_path(r"\\nas\share\a.epub"));
        assert!(!looks_like_path("C:"));
        assert!(!looks_like_path("hello"));
    }
}
