//! 中文字体加载。
//!
//! Windows 自带字体足以覆盖简体中文，无需打包字体文件：
//! * 正文：`msyh.ttc`（微软雅黑）→ `msyh.ttf` → `simhei.ttf` → `simsun.ttc`
//! * 粗体：`msyhbd.ttc` → 正文候选
//! * 标题：`simhei.ttf`（黑体）→ 正文候选
//!
//! 书籍自带字体（EPUB 的 `@font-face`）可通过 [`install_with_embedded`] 插到正文族
//! 最前面，实现“使用书内内嵌字体”。字体文件损坏或格式不受支持时只记录说明，
//! 自动退回系统字体，不崩溃。
//!
//! 任何一步失败都只记录到 `FontReport`，程序继续使用 egui 内置字体（西文可读，
//! 中文会显示为方框），不会崩溃。

use std::sync::Arc;

use egui::{Context, FontData, FontDefinitions, FontFamily};

/// 粗体字体族名（供排版层使用）
pub const FAMILY_BOLD: &str = "epubrust-bold";
/// 标题字体族名
pub const FAMILY_HEI: &str = "epubrust-hei";

/// 用户可选的正文字体：key 存进设置，label 显示，paths 为候选字体文件（按优先级）。
/// 空 key = 自动（原书衬线），与出厂默认一致。
pub struct FontChoice {
    pub key: &'static str,
    pub label: &'static str,
    pub paths: &'static [&'static str],
}

pub const FONT_CHOICES: &[FontChoice] = &[
    FontChoice {
        key: "",
        label: "自动（原书衬线）",
        paths: &[
            "C:\\Windows\\Fonts\\NotoSerifSC-VF.ttf",
            "C:\\Windows\\Fonts\\msyh.ttc",
            "C:\\Windows\\Fonts\\msyh.ttf",
            "C:\\Windows\\Fonts\\simhei.ttf",
            "C:\\Windows\\Fonts\\simsun.ttc",
        ],
    },
    FontChoice {
        key: "noto-serif",
        label: "Noto Serif SC（思源宋体）",
        paths: &["C:\\Windows\\Fonts\\NotoSerifSC-VF.ttf"],
    },
    FontChoice {
        key: "simsun",
        label: "宋体",
        paths: &["C:\\Windows\\Fonts\\simsun.ttc"],
    },
    FontChoice {
        key: "simhei",
        label: "黑体",
        paths: &["C:\\Windows\\Fonts\\simhei.ttf"],
    },
    FontChoice {
        key: "msyh",
        label: "微软雅黑",
        paths: &["C:\\Windows\\Fonts\\msyh.ttc", "C:\\Windows\\Fonts\\msyh.ttf"],
    },
    FontChoice {
        key: "simkai",
        label: "楷体",
        paths: &["C:\\Windows\\Fonts\\simkai.ttf"],
    },
    FontChoice {
        key: "noto-sans",
        label: "Noto Sans SC（思源黑体）",
        paths: &["C:\\Windows\\Fonts\\NotoSansSC-VF.ttf"],
    },
    FontChoice {
        key: "consolas",
        label: "Consolas（等宽）",
        paths: &["C:\\Windows\\Fonts\\consola.ttf"],
    },
];

/// 把设置里的字体 key 显示成人话。
pub fn font_label(key: &str) -> &'static str {
    FONT_CHOICES
        .iter()
        .find(|c| c.key == key)
        .map(|c| c.label)
        .unwrap_or("自动（原书衬线）")
}

const F_BODY: &str = "epubrust-body";
const F_BOLD: &str = "epubrust-bold-face";
const F_HEI: &str = "epubrust-hei-face";

/// 书籍自带的内嵌字体（来自 zip 内的 `@font-face` 资源）
#[derive(Debug, Clone)]
pub struct EmbeddedFace {
    /// `@font-face` 声明的字体族名
    pub family: String,
    /// zip 内路径（用于提示信息）
    pub path: String,
    /// 字体文件字节
    pub bytes: Vec<u8>,
}

#[derive(Debug, Default, Clone)]
pub struct FontReport {
    pub body: Option<String>,
    pub bold: Option<String>,
    pub hei: Option<String>,
    /// 成功加载的书内字体族名
    pub embedded: Vec<String>,
    pub notes: Vec<String>,
}

impl FontReport {
    pub fn summary(&self) -> String {
        let base = match (&self.body, &self.bold, &self.hei) {
            (Some(b), Some(bd), Some(h)) => format!("字体：{b} / 粗体 {bd} / 标题 {h}"),
            (Some(b), _, _) => format!("字体：{b}（粗体/标题已回退）"),
            _ => "字体：未找到中文字体，已回退到内置字体".to_string(),
        };
        if self.embedded.is_empty() {
            base
        } else {
            format!("{base}；书内字体：{}", self.embedded.join("、"))
        }
    }
}

fn read_font(path: &str) -> Option<Vec<u8>> {
    let data = std::fs::read(path).ok()?;
    if data.len() < 1024 {
        return None;
    }
    // 粗检：TTF/OTF/TTC 魔数
    let magic_ok = matches!(&data[..4], b"\x00\x01\x00\x00" | b"OTTO" | b"true" | b"ttcf");
    if magic_ok { Some(data) } else { None }
}

fn first_available(candidates: &[&str], report: &mut FontReport) -> Option<(String, Vec<u8>)> {
    for path in candidates {
        if let Some(bytes) = read_font(path) {
            return Some(((*path).to_string(), bytes));
        }
        report.notes.push(format!("未找到字体：{path}"));
    }
    None
}

/// 安装字体并返回加载报告。
pub fn install(ctx: &Context) -> FontReport {
    install_with_embedded(ctx, &[], "")
}

/// 安装系统字体，并把书籍自带字体插到正文族最前面。
///
/// `faces` 为空等价于 [`install`]；损坏 / 不支持的字体文件会被跳过并写入
/// [`FontReport::notes`]，正文自动退回系统中文字体。
pub fn install_with_embedded(
    ctx: &Context,
    faces: &[EmbeddedFace],
    family_key: &str,
) -> FontReport {
    let mut report = FontReport::default();
    let mut defs = FontDefinitions::default();

    // 用户没指定时沿用出厂的「原书衬线」候选顺序（Noto Serif SC 优先，
    // 雅黑/宋体只作缺字兜底）；指定后严格用用户选的字体，缺字仍由 egui 回退。
    let body_candidates: &[&str] = FONT_CHOICES
        .iter()
        .find(|c| c.key == family_key)
        .map(|c| c.paths)
        .unwrap_or(FONT_CHOICES[0].paths);
    let bold_candidates = [
        "C:\\Windows\\Fonts\\msyhbd.ttc",
        "C:\\Windows\\Fonts\\simhei.ttf",
        "C:\\Windows\\Fonts\\simsun.ttc",
    ];
    let hei_candidates = [
        "C:\\Windows\\Fonts\\simhei.ttf",
        "C:\\Windows\\Fonts\\msyhbd.ttc",
    ];

    let body = first_available(&body_candidates, &mut report);
    let bold = first_available(&bold_candidates, &mut report);
    let hei = first_available(&hei_candidates, &mut report);

    let mut body_name: Option<String> = None;
    if let Some((path, bytes)) = body {
        defs.font_data.insert(F_BODY.to_owned(), Arc::new(FontData::from_owned(bytes)));
        // 正文族：中文字体优先，其余默认字体作为缺字回退
        let prop = defs
            .families
            .entry(FontFamily::Proportional)
            .or_default();
        prop.insert(0, F_BODY.to_owned());
        // 等宽族：保留等宽字体优先，中文字体放末尾兜底
        let mono = defs.families.entry(FontFamily::Monospace).or_default();
        if !mono.iter().any(|n| n == F_BODY) {
            mono.push(F_BODY.to_owned());
        }
        report.body = Some(short_name(&path));
        body_name = Some(F_BODY.to_owned());
    }

    let mut bold_name: Option<String> = None;
    if let Some((path, bytes)) = bold {
        defs.font_data
            .insert(F_BOLD.to_owned(), Arc::new(FontData::from_owned(bytes)));
        report.bold = Some(short_name(&path));
        bold_name = Some(F_BOLD.to_owned());
    }

    let mut hei_name: Option<String> = None;
    if let Some((path, bytes)) = hei {
        defs.font_data
            .insert(F_HEI.to_owned(), Arc::new(FontData::from_owned(bytes)));
        report.hei = Some(short_name(&path));
        hei_name = Some(F_HEI.to_owned());
    }

    // 书内自带字体：插到正文族最前面，未启用时 faces 为空
    let mut embedded_names: Vec<String> = Vec::new();
    for (i, face) in faces.iter().enumerate() {
        if !plausible_sfnt(&face.bytes) {
            report.notes.push(format!(
                "书内字体 {} 格式不受支持，已改用系统字体",
                face.path
            ));
            continue;
        }
        let key = format!("epubrust-book-{i}");
        defs.font_data
            .insert(key.clone(), Arc::new(FontData::from_owned(face.bytes.clone())));
        embedded_names.push(key);
        let label = if face.family.trim().is_empty() {
            face.path.clone()
        } else {
            face.family.clone()
        };
        report.embedded.push(label);
    }

    // 书内字体优先于系统中文字体（正文族最前），等宽族末尾兜底
    if !embedded_names.is_empty() {
        let prop = defs.families.entry(FontFamily::Proportional).or_default();
        for (i, name) in embedded_names.iter().enumerate() {
            prop.insert(i, name.clone());
        }
        let mono = defs.families.entry(FontFamily::Monospace).or_default();
        for name in &embedded_names {
            if !mono.iter().any(|n| n == name) {
                mono.push(name.clone());
            }
        }
    }

    // 组装自定义字体族：加粗 / 标题
    let proportional = defs
        .families
        .get(&FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();

    let build_family = |face: Option<&String>, fallback: &Option<String>| -> Vec<String> {
        let mut list: Vec<String> = Vec::new();
        if let Some(f) = face {
            list.push(f.clone());
        }
        if let Some(b) = fallback {
            if !list.iter().any(|n| n == b) {
                list.push(b.clone());
            }
        }
        for name in &proportional {
            if !list.iter().any(|n| n == name) {
                list.push(name.clone());
            }
        }
        list
    };

    defs.families.insert(
        FontFamily::Name(FAMILY_BOLD.into()),
        build_family(bold_name.as_ref().or(body_name.as_ref()), &body_name),
    );
    defs.families.insert(
        FontFamily::Name(FAMILY_HEI.into()),
        build_family(hei_name.as_ref().or(body_name.as_ref()), &body_name),
    );

    if report.body.is_none() {
        report
            .notes
            .push("未能从中文字体文件加载字体，中文可能显示为方框".to_string());
    }
    ctx.set_fonts(defs);
    report
}

fn short_name(path: &str) -> String {
    path.rsplit(['\\', '/']).next().unwrap_or(path).to_string()
}

/// 粗检书内字体是否是可用的 SFNT（ttf / otf / ttc）：
/// 检查魔数、表目录是否落在文件范围内，并要求存在 `cmap` 与字形表。
/// 只做结构校验，避免把损坏字体交给 egui 造成后续布局 panic。
pub fn plausible_sfnt(bytes: &[u8]) -> bool {
    if bytes.len() < 512 {
        return false;
    }
    let be32 = |at: usize| -> Option<u32> {
        bytes
            .get(at..at + 4)
            .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    };
    let be16 = |at: usize| -> Option<u16> {
        bytes
            .get(at..at + 2)
            .map(|b| u16::from_be_bytes([b[0], b[1]]))
    };
    let magic = match bytes.get(..4) {
        Some(m) => m,
        None => return false,
    };
    let base = if magic == b"ttcf" {
        // TrueType Collection：取第一个字体
        match be32(12) {
            Some(off) => off as usize,
            None => return false,
        }
    } else if matches!(magic, b"\x00\x01\x00\x00" | b"OTTO" | b"true") {
        0
    } else {
        return false;
    };
    let num_tables = match be16(base + 4) {
        Some(n) => n as usize,
        None => return false,
    };
    if num_tables == 0 || num_tables > 256 {
        return false;
    }
    let dir_end = base + 12 + num_tables * 16;
    if dir_end > bytes.len() {
        return false;
    }
    let mut has_cmap = false;
    let mut has_glyphs = false;
    for i in 0..num_tables {
        let rec = base + 12 + i * 16;
        let tag = match bytes.get(rec..rec + 4) {
            Some(t) => t,
            None => return false,
        };
        match tag {
            b"cmap" => has_cmap = true,
            b"glyf" | b"CFF " | b"CFF2" => has_glyphs = true,
            _ => {}
        }
    }
    has_cmap && has_glyphs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_system_font() {
        let found = read_font("C:\\Windows\\Fonts\\simhei.ttf");
        assert!(found.is_some(), "本机应存在 simhei.ttf");
    }

    #[test]
    fn font_choices_are_resolvable() {
        assert_eq!(font_label(""), "自动（原书衬线）");
        assert_eq!(font_label("simsun"), "宋体");
        let hei = FONT_CHOICES.iter().find(|c| c.key == "simhei").unwrap();
        assert!(
            std::path::Path::new(hei.paths[0]).exists(),
            "设置里的黑体必须能落到真实字体文件"
        );
        // 未知 key（旧配置）要安全回退到自动，不能崩溃
        assert_eq!(font_label("not-a-font"), "自动（原书衬线）");
    }
}
