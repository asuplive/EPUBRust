//! DjVu：调用外部 `ddjvu.exe`（DjVuLibre）把每一页渲染成 PPM，再编码成 PNG。
//!
//! DjVu 的核心是 JB2 位图编码 + IW44 小波编码，纯 Rust 侧没有可用实现，
//! 所以这里走「调用 DjVuLibre 命令行」的路线：`ddjvu.exe` 属于 DjVuLibre 发行包，
//! 由程序随包放在 `tools\ddjvu.exe`（也支持用户自己安装后指定路径）。
//!
//! 渲染出的每页 PNG 走和 CBZ 漫画、PDF 完全相同的「图片页」管线：章节 = `<img>`，
//! 图片按需渲染 + 有上限缓存（见 [`crate::book::Lazy`]），因此单双栏、翻页、目录、
//! 进度、位置记忆全部复用既有实现，本模块不需要关心排版。
//!
//! exe 查找顺序（找到第一个就用）：
//! 1. 环境变量 `EPUBRUST_DDJVU_EXE`（完整路径，调试/自定义部署用）
//! 2. 程序目录下的 `tools\ddjvu.exe`（随包分发的位置）
//! 3. 程序目录下的 `ddjvu.exe`
//! 4. 当前工作目录下的 `tools\ddjvu.exe` / `ddjvu.exe`（`cargo run` 开发者场景）
//!
//! 找不到 exe、或 exe 执行失败时只返回中文提示，绝不 panic。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::book::{FlatBook, Lazy};
use crate::formats::{self, Builder};
use crate::util;

/// 渲染目标宽度（像素）：与 PDF 保持一致，A4 约 140 dpi。
const TARGET_WIDTH: u32 = 1100;
/// `ddjvu -size` 必须给「宽x高」盒子，高度给足让它只受宽度约束。
const BOX_HEIGHT: u32 = 40000;

/// 候选 ddjvu.exe 路径（按优先级）。
fn candidates() -> Vec<(PathBuf, &'static str)> {
    let mut out: Vec<(PathBuf, &'static str)> = Vec::new();
    if let Ok(p) = std::env::var("EPUBRUST_DDJVU_EXE") {
        let p = p.trim();
        if !p.is_empty() {
            out.push((PathBuf::from(p), "环境变量 EPUBRUST_DDJVU_EXE"));
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            out.push((dir.join("tools").join("ddjvu.exe"), "程序目录 tools"));
            out.push((dir.join("ddjvu.exe"), "程序目录"));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        out.push((cwd.join("tools").join("ddjvu.exe"), "当前目录 tools"));
        out.push((cwd.join("ddjvu.exe"), "当前目录"));
    }
    out
}

/// 当前可用的 ddjvu.exe 路径（自检用来核对随包分发的是哪一份）。
pub fn exe_path() -> Option<PathBuf> {
    candidates()
        .into_iter()
        .map(|(p, _)| p)
        .find(|p| p.is_file())
}

/// 取 exe，缺失时给中文安装指引。
fn require_exe() -> Result<PathBuf, String> {
    if let Some(p) = exe_path() {
        return Ok(p);
    }
    let tried: Vec<String> = candidates()
        .into_iter()
        .map(|(p, from)| format!("{}（{from}）", p.display()))
        .collect();
    Err(format!(
        "未找到 ddjvu.exe，DjVu 无法渲染。\n\
         请把 DjVuLibre 的 ddjvu.exe 放到程序目录下的 tools\\ddjvu.exe，\
         或用环境变量 EPUBRUST_DDJVU_EXE 指定完整路径\
         （DjVuLibre 下载：https://djvu.sourceforge.net/）。\n\
         已查找：{}",
        tried.join(" / ")
    ))
}

/// 打开 DjVu：每页一个章节，页面图片按需渲染。
pub fn open(path: &Path) -> Result<FlatBook, String> {
    let pages = page_count(path)?;
    if pages == 0 {
        return Err("DjVu 里没有页面（文件可能是空白的或结构异常）".to_string());
    }
    let mut b = Builder::new("DjVu", util::file_stem(&path.display().to_string()));
    let mut entries: HashMap<String, usize> = HashMap::new();
    for i in 0..pages {
        let key = formats::asset_key(i + 1, "page.png");
        entries.insert(key.clone(), i);
        b.chapter(page_title(i), 0, formats::image_page_html(&key));
    }
    b.lazy(Lazy::Djvu {
        path: path.to_path_buf(),
        entries,
    });
    b.finish(path)
}

/// 页数：直接解析 IFF 容器结构（DjVu 就是 IFF，不需要解码图像）。
///
/// 顺带做一次「exe 能否找到」的检查，缺失时立刻给出中文提示，
/// 而不是等用户翻页时才报错。
pub fn page_count(path: &Path) -> Result<usize, String> {
    require_exe()?;
    let bytes = std::fs::read(path).map_err(|e| format!("读取 DjVu 失败：{e}"))?;
    match count_pages(&bytes) {
        Some(n) if n > 0 => Ok(n),
        _ => Err(
            "DjVu 解析失败：文件结构异常，或不是真正的 DjVu（需要 AT&T FORM 头）".to_string(),
        ),
    }
}

/// 解析 IFF 结构统计页数。
///
/// * 单页文件是 `FORM:DJVU`
/// * 多页文件是 `FORM:DJVM`，里面逐个 `FORM:DJVU`
fn count_pages(bytes: &[u8]) -> Option<usize> {
    // 老文件可能带 "AT&T" 前缀，规范里可以省略
    let start = if bytes.starts_with(b"AT&T") { 4 } else { 0 };
    let total = count_form(bytes, start)?;
    Some(total)
}

/// 从 `pos` 开始解析一个 FORM 块，返回它包含的页数。
fn count_form(bytes: &[u8], pos: usize) -> Option<usize> {
    if pos + 12 > bytes.len() || &bytes[pos..pos + 4] != b"FORM" {
        return None;
    }
    let len = be_u32(bytes, pos + 4)? as usize;
    let form = &bytes[pos + 8..pos + 12];
    let end = (pos + 8 + len).min(bytes.len());
    match form {
        b"DJVU" | b"DJVI" => Some(1),
        b"DJVM" => {
            let mut pages = 0usize;
            let mut p = pos + 12;
            // 顶层 chunk 依次排布：ID(4) + 长度(4) + 数据(长度)
            while p + 8 <= end {
                let id = &bytes[p..p + 4];
                let size = be_u32(bytes, p + 4)? as usize;
                if id == b"FORM" {
                    if let Some(n) = count_form(bytes, p) {
                        pages += n;
                    }
                }
                // IFF 的块长度是偶数对齐的，奇数长度后补 1 字节
                p += 8 + size + (size & 1);
            }
            Some(pages)
        }
        _ => Some(0),
    }
}

fn be_u32(b: &[u8], at: usize) -> Option<u32> {
    let s = b.get(at..at + 4)?;
    Some(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

/// 把第 `index` 页（0 起）渲染成 PNG 字节。
pub fn render_page(path: &Path, index: usize) -> Result<Vec<u8>, String> {
    let exe = require_exe()?;
    let ppm = run_decode(&exe, path, index)?;
    let (rgba, w, h) = parse_ppm(&ppm)?;
    formats::rgba_png(&rgba, w, h)
}

/// 调用 `ddjvu` 把一页转成 PPM（输出到 stdout，不在磁盘留临时文件）。
fn run_decode(exe: &Path, path: &Path, index: usize) -> Result<Vec<u8>, String> {
    let mut cmd = Command::new(exe);
    cmd.arg("-format=ppm")
        .arg(format!("-size={TARGET_WIDTH}x{BOX_HEIGHT}"))
        .arg(format!("-page={}", index + 1))
        .arg(path)
        .arg("-")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW：调用命令行工具时不闪黑框
        cmd.creation_flags(0x0800_0000);
    }
    let out = cmd
        .output()
        .map_err(|e| format!("调用 ddjvu.exe 失败：{e}"))?;
    if !out.status.success() {
        // 0xC0000135 / -1073741515：STATUS_DLL_NOT_FOUND，最常见的原因是
        // 只拷了 ddjvu.exe，没把 DjVuLibre 的配套 DLL 一起放到同一目录。
        if out.status.code() == Some(-1073741515) {
            return Err(format!(
                "DjVu 第 {} 页渲染失败：ddjvu.exe 缺少配套 DLL（libdjvulibre-21.dll 等）。\
                 请把 DjVuLibre 的 DLL 与 ddjvu.exe 放在同一个目录。",
                index + 1
            ));
        }
        let msg = String::from_utf8_lossy(&out.stderr);
        let msg = msg.trim();
        return Err(format!(
            "DjVu 第 {} 页渲染失败（ddjvu 退出码 {:?}）：{}",
            index + 1,
            out.status.code(),
            if msg.is_empty() {
                "ddjvu 没有给出原因".to_string()
            } else {
                msg.chars().take(300).collect::<String>()
            }
        ));
    }
    if out.stdout.is_empty() {
        return Err(format!(
            "DjVu 第 {} 页渲染失败：ddjvu 没有输出图像（文件可能已损坏）",
            index + 1
        ));
    }
    Ok(out.stdout)
}

/// 解析 PPM：DjVu 页面是二值/灰度/彩色混合，ddjvu 会按内容给 P5（灰度）或 P6（彩色）。
fn parse_ppm(buf: &[u8]) -> Result<(Vec<u8>, i32, i32), String> {
    let mut pos = 0usize;
    let magic = next_token(buf, &mut pos)
        .ok_or_else(|| "DjVu 渲染结果解析失败：缺少 PPM 头".to_string())?;
    let channels = match magic.as_slice() {
        b"P6" => 3usize,
        b"P5" => 1usize,
        other => {
            return Err(format!(
                "DjVu 渲染结果不是 PPM（P5/P6）：{}",
                String::from_utf8_lossy(other)
            ));
        }
    };
    let w = parse_usize(&next_token(buf, &mut pos))?;
    let h = parse_usize(&next_token(buf, &mut pos))?;
    let maxval = parse_usize(&next_token(buf, &mut pos))?;
    if w == 0 || h == 0 || maxval == 0 {
        return Err(format!("DjVu 渲染结果尺寸异常：{w}x{h}（最大值 {maxval}）"));
    }
    // 头部之后是单个空白字节，紧接着就是二进制像素
    if pos >= buf.len() {
        return Err("DjVu 渲染结果缺少像素数据".to_string());
    }
    pos += 1;
    let sample_bytes = if maxval > 255 { 2usize } else { 1usize };
    let need = w
        .checked_mul(h)
        .and_then(|n| n.checked_mul(channels))
        .and_then(|n| n.checked_mul(sample_bytes))
        .ok_or_else(|| "DjVu 渲染结果尺寸过大".to_string())?;
    if buf.len() < pos + need {
        return Err(format!(
            "DjVu 渲染结果不完整：需要 {} 字节像素，实际只有 {} 字节",
            need,
            buf.len() - pos
        ));
    }
    let data = &buf[pos..pos + need];
    let mut rgba = vec![0u8; w * h * 4];
    let scale = |v: usize| -> u8 {
        if maxval == 255 {
            v as u8
        } else {
            ((v.min(maxval) * 255) / maxval) as u8
        }
    };
    let step = sample_bytes;
    if channels == 3 {
        for i in 0..(w * h) {
            let base = i * 3 * step;
            let (r, g, b) = if step == 2 {
                (
                    u16::from_be_bytes([data[base], data[base + 1]]) as usize,
                    u16::from_be_bytes([data[base + 2], data[base + 3]]) as usize,
                    u16::from_be_bytes([data[base + 4], data[base + 5]]) as usize,
                )
            } else {
                (
                    data[base] as usize,
                    data[base + 1] as usize,
                    data[base + 2] as usize,
                )
            };
            let o = i * 4;
            rgba[o] = scale(r);
            rgba[o + 1] = scale(g);
            rgba[o + 2] = scale(b);
            rgba[o + 3] = 255;
        }
    } else {
        for i in 0..(w * h) {
            let base = i * step;
            let v = if step == 2 {
                u16::from_be_bytes([data[base], data[base + 1]]) as usize
            } else {
                data[base] as usize
            };
            let g = scale(v);
            let o = i * 4;
            rgba[o] = g;
            rgba[o + 1] = g;
            rgba[o + 2] = g;
            rgba[o + 3] = 255;
        }
    }
    Ok((rgba, w as i32, h as i32))
}

/// 取下一个 PPM 头字段（跳过空白与 `#` 注释行）。
fn next_token(buf: &[u8], pos: &mut usize) -> Option<Vec<u8>> {
    loop {
        while *pos < buf.len() && buf[*pos].is_ascii_whitespace() {
            *pos += 1;
        }
        if *pos < buf.len() && buf[*pos] == b'#' {
            while *pos < buf.len() && buf[*pos] != b'\n' {
                *pos += 1;
            }
            continue;
        }
        break;
    }
    let start = *pos;
    while *pos < buf.len() && !buf[*pos].is_ascii_whitespace() {
        *pos += 1;
    }
    if start == *pos {
        None
    } else {
        Some(buf[start..*pos].to_vec())
    }
}

fn parse_usize(t: &Option<Vec<u8>>) -> Result<usize, String> {
    let t = t
        .as_ref()
        .ok_or_else(|| "DjVu 渲染结果解析失败：PPM 头字段缺失".to_string())?;
    std::str::from_utf8(t)
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .ok_or_else(|| {
            format!(
                "DjVu 渲染结果解析失败：PPM 头字段不是数字（{}）",
                String::from_utf8_lossy(t)
            )
        })
}

fn page_title(i: usize) -> String {
    format!("第 {} 页", i + 1)
}

/// 自检用：解析一段 PPM 头部，返回（宽，高，通道数），不复制像素。
pub fn ppm_size(buf: &[u8]) -> Option<(usize, usize, usize)> {
    let mut pos = 0usize;
    let magic = next_token(buf, &mut pos)?;
    let channels = match magic.as_slice() {
        b"P6" => 3,
        b"P5" => 1,
        _ => return None,
    };
    let w = parse_usize(&next_token(buf, &mut pos)).ok()?;
    let h = parse_usize(&next_token(buf, &mut pos)).ok()?;
    Some((w, h, channels))
}
