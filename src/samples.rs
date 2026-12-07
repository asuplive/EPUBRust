//! 自检用的真实样本生成器。
//!
//! `--selftest` 要求「每种支持格式都要用真实样本实际打开验证」，所以这里现场把
//! 每种格式的**真实字节结构**写到临时目录，再交给 `crate::book::Book` 走完整打开流程
//! （.lnk 也会真的写一个 ShellLink 二进制）。
//!
//! 0.3.4 起只生成 EPUB / TXT / MOBI / AZW3 四类样本（EPUB 由调用方传入）：
//! MOBI / AZW3 是真 PalmDOC 容器（含 MOBI 头与 EXTH），TXT 是真纯文本。

use std::path::{Path, PathBuf};

use crate::formats;

/// 一个待验证样本。
pub struct Sample {
    /// 报告里显示的格式名
    pub label: &'static str,
    pub path: PathBuf,
}

/// 两章演示正文（标题 + 正文，正文段落用空行分隔）。
const CHAPTERS: &[(&str, &str)] = &[
    (
        "第一章 初见",
        "夜色像一层薄薄的雾，从河面上慢慢升起来。\n\n他把窗推开一条缝，听见远处有人在叫卖。",
    ),
    (
        "第二章 再会",
        "第二天清早，街角那家旧书店照常开着门。\n\n柜台上多了一只没有标签的纸箱。",
    ),
];

const BOOK_TITLE: &str = "多格式自检样本";
const BOOK_AUTHOR: &str = "自检";

fn write(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let p = dir.join(name);
    let _ = std::fs::write(&p, bytes);
    p
}

fn write_text(dir: &Path, name: &str, text: &str) -> PathBuf {
    write(dir, name, text.as_bytes())
}

/// 生成全部样本（EPUB 由调用方传入，不在这里造）。
pub fn build_all(dir: &Path) -> Vec<Sample> {
    let _ = std::fs::create_dir_all(dir);
    let mut out: Vec<Sample> = Vec::new();

    // ---------------- TXT（章节标题 + 空行分段）
    let mut txt_text = String::new();
    for (t, body) in CHAPTERS {
        txt_text.push_str(t);
        txt_text.push_str("\n\n");
        for p in body.split("\n\n").filter(|p| !p.trim().is_empty()) {
            txt_text.push_str(p.trim());
            txt_text.push_str("\n\n");
        }
    }
    let txt = write_text(dir, "sample.txt", &txt_text);
    out.push(Sample {
        label: "TXT",
        path: txt.clone(),
    });

    // ---------------- MOBI / AZW3（真 PalmDOC + MOBI 头 + EXTH）
    let mobi_text = mobi_body();
    out.push(Sample {
        label: "MOBI",
        path: write(
            dir,
            "sample.mobi",
            &formats::palm::build_sample_mobi(BOOK_TITLE, BOOK_AUTHOR, &mobi_text),
        ),
    });
    out.push(Sample {
        label: "AZW3",
        path: write(
            dir,
            "sample.azw3",
            &formats::palm::build_sample_azw3(BOOK_TITLE, BOOK_AUTHOR, &mobi_text),
        ),
    });

    // ---------------- .lnk（指向 TXT 样本，验证快捷方式解析）
    let lnk = dir.join("sample_txt.lnk");
    if build_lnk(&lnk, &txt).is_ok() {
        out.push(Sample {
            label: "LNK",
            path: lnk,
        });
    }

    out
}

/// MOBI 正文：MOBI 里的正文是带文件位标签的 HTML 片段。
fn mobi_body() -> String {
    let mut s = String::new();
    for (t, body) in CHAPTERS {
        s.push_str(&format!("<h1>{}</h1>", formats::esc(t)));
        for p in body.split("\n\n").filter(|p| !p.trim().is_empty()) {
            s.push_str(&format!("<p>{}</p>", formats::esc(p.trim())));
        }
        s.push_str("<mbp:pagebreak/>");
    }
    s
}

/// 写一个最小的 Windows 快捷方式（ShellLinkHeader + LinkInfo/LocalBasePath）。
pub fn build_lnk(path: &Path, target: &Path) -> Result<(), String> {
    const LINK_CLSID: [u8; 16] = [
        0x01, 0x14, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x46,
    ];
    let local = target.to_string_lossy().to_string();
    let mut lp: Vec<u8> = local.into_bytes();
    lp.push(0); // ANSI 零结尾

    let mut info: Vec<u8> = Vec::new();
    let size = 0x1C + lp.len();
    info.extend_from_slice(&(size as u32).to_le_bytes()); // LinkInfoSize
    info.extend_from_slice(&0x1Cu32.to_le_bytes()); // LinkInfoHeaderSize
    info.extend_from_slice(&0x01u32.to_le_bytes()); // VolumeIDAndLocalBasePath
    info.extend_from_slice(&0u32.to_le_bytes()); // VolumeIDOffset
    info.extend_from_slice(&0x1Cu32.to_le_bytes()); // LocalBasePathOffset
    info.extend_from_slice(&0u32.to_le_bytes()); // CommonNetworkRelativeLinkOffset
    info.extend_from_slice(&0u32.to_le_bytes()); // CommonPathSuffixOffset
    info.extend_from_slice(&lp);

    let mut out: Vec<u8> = vec![0u8; 0x4C];
    out[0..4].copy_from_slice(&0x4Cu32.to_le_bytes()); // HeaderSize
    out[4..20].copy_from_slice(&LINK_CLSID);
    out[0x14..0x18].copy_from_slice(&0x02u32.to_le_bytes()); // HasLinkInfo
    out[0x18..0x1C].copy_from_slice(&0x20u32.to_le_bytes()); // FileAttributes
    out.extend_from_slice(&info);
    out.extend_from_slice(&0u32.to_le_bytes()); // TerminalBlock

    std::fs::write(path, &out).map_err(|e| format!("写入 .lnk 样本失败：{e}"))
}
