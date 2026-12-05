//! 持久化：主题、字号、行距、栏数、页边距、样式模式与自定义 CSS、最近打开、各书阅读位置。
//!
//! 存放位置：`%APPDATA%\EPUBRust\settings.json`。任何读写失败都只降级为默认值，
//! 并在界面状态栏提示，不影响阅读。

use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::css;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Settings {
    pub theme: usize,
    pub font_size: f32,
    pub line_spacing: f32,
    pub columns: usize,
    /// 页边距（逻辑像素）
    pub margin: f32,
    /// 双栏列间距（逻辑像素）
    pub column_gap: f32,
    /// 工具栏是否被手动隐藏（沉浸模式）
    pub immersive: bool,
    /// 样式系统配置：模式、书内 CSS / 内嵌字体开关、自定义 CSS、微调
    pub style: css::StyleConfig,
    pub recent: Vec<RecentEntry>,
    /// 每本书的阅读位置：key 为书文件的绝对路径
    pub positions: HashMap<String, Position>,
    pub last_book: Option<String>,
    /// 窗口尺寸（逻辑像素）
    pub window: Option<[f32; 2]>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: 0,
            // 正文基准字号 / 行距对齐本机 EPUB Lite Reader（`temp/pix.py` 逐像素实测标定）：
            // 该书 `body { font-size:112%; line-height:1.62 }`，渲染字号 = font_size × 1.12。
            // 实测 font_size=16 时汉字墨高中位 18px（目标 15±1px），按 15/17.92 折算到 13.4，
            // 渲染字号正好 15.0px。之前「字号越大墨高越大」的倍率猜测已作废。
            // 行距与字号解耦：块行比 = 1.62 × (line_spacing / 1.45)，
            // 15.0 × 1.62 × (1.79 / 1.45) = 30.0px，落进基准行距 30±1px。
            font_size: 13.4,
            line_spacing: 1.79,
            columns: 1,
            // 页边距对齐基准版心：左边界 54px（右侧另有 16px 滚动条槽位，见 app.rs）。
            margin: 54.0,
            column_gap: 46.0,
            immersive: false,
            style: css::StyleConfig::default(),
            recent: Vec::new(),
            positions: HashMap::new(),
            last_book: None,
            window: Some([1180.0, 820.0]),
        }
    }
}

/// 旧版本的出厂默认字号 / 行距 / 页边距。仅当配置文件里恰好是列出的这些「旧默认值」时，
/// 才在读取后升级为新默认值；用户自己调过的数值一律保留。
const LEGACY_LAYOUT: [(f32, f32, f32); 5] = [
    // 更早的出厂默认
    (19.0, 1.55, 44.0),
    // 上一版出厂默认（墨高只有 12px、段间距被 0.28em 撑到 47px 的那一版）
    (12.5, 1.92, 44.0),
    // 再上一版出厂默认（墨高 12px、卡片间隙 8~15px 的那一版）
    (15.8, 1.54, 54.0),
    // 上一版出厂默认（字号被 CSS 二次放大，墨高 22px、段距 55px 的那一版）
    (19.6, 1.24, 54.0),
    // 上一版出厂默认（墨高已到 18px、行距 30px，但仍比基准 15px 大一档的那一版）
    (16.0, 1.50, 54.0),
];

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct RecentEntry {
    pub path: String,
    pub title: String,
    pub opened_at: u64,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct Position {
    pub chapter: usize,
    pub block: usize,
}

impl Settings {
    pub fn config_path() -> PathBuf {
        let base = std::env::var("APPDATA")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("EPUBRust").join("settings.json")
    }

    pub fn load() -> (Self, Option<String>) {
        let path = Self::config_path();
        if !path.exists() {
            return (Self::default(), None);
        }
        match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<Settings>(&bytes) {
                Ok(s) => {
                    let mut s = s.sanitized();
                    // 出厂默认值升级：只有配置里原封不动是旧默认值时才对号入座，
                    // 用户自行调过的字号 / 行距 / 页边距不会被改写。
                    let legacy = LEGACY_LAYOUT.iter().any(|(f, l, m)| {
                        (s.font_size - f).abs() < 0.01
                            && (s.line_spacing - l).abs() < 0.005
                            && (s.margin - m).abs() < 0.01
                    });
                    if legacy {
                        let d = Self::default();
                        s.font_size = d.font_size;
                        s.line_spacing = d.line_spacing;
                        s.margin = d.margin;
                        if let Err(e) = s.save() {
                            return (s, Some(format!("默认排版参数迁移后保存失败：{e}")));
                        }
                    }
                    (s, None)
                }
                Err(e) => (
                    Self::default(),
                    Some(format!("配置文件解析失败（{e}），已使用默认设置")),
                ),
            },
            Err(e) => (
                Self::default(),
                Some(format!("配置文件读取失败（{e}），已使用默认设置")),
            ),
        }
    }

    /// 像素标定用运行时覆盖：EPUBRUST_FONT / EPUBRUST_LINE / EPUBRUST_MARGIN。
    /// 仅影响本次进程，不写入配置文件，便于一次编译多轮标定。
    pub fn apply_env_overrides(&mut self) {
        fn env_f32(key: &str) -> Option<f32> {
            std::env::var(key)
                .ok()
                .and_then(|s| s.trim().parse::<f32>().ok())
                .filter(|v| v.is_finite())
        }
        if let Some(v) = env_f32("EPUBRUST_FONT") {
            self.font_size = v.clamp(10.0, 60.0);
        }
        if let Some(v) = env_f32("EPUBRUST_LINE") {
            self.line_spacing = v.clamp(1.0, 3.0);
        }
        if let Some(v) = env_f32("EPUBRUST_MARGIN") {
            self.margin = v.clamp(8.0, 200.0);
        }
    }
    pub fn save(&self) -> Result<(), String> {
        let path = Self::config_path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("创建配置目录失败：{e}"))?;
        }
        let json =
            serde_json::to_vec_pretty(self).map_err(|e| format!("序列化配置失败：{e}"))?;
        // 先写临时文件再替换，避免中断导致配置损坏
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, json).map_err(|e| format!("写入配置失败：{e}"))?;
        std::fs::rename(&tmp, &path).map_err(|e| format!("替换配置失败：{e}"))?;
        Ok(())
    }

    /// 把可能损坏 / 越界的字段收敛到合法范围。
    pub fn sanitized(mut self) -> Self {
        let d = Self::default();
        self.theme %= crate::theme::count();
        self.font_size = self.font_size.clamp(10.0, 60.0);
        self.line_spacing = self.line_spacing.clamp(1.0, 3.0);
        self.columns = if self.columns >= 2 { 2 } else { 1 };
        self.margin = self.margin.clamp(8.0, 200.0);
        self.column_gap = self.column_gap.clamp(0.0, 200.0);
        if self.recent.len() > 20 {
            self.recent.truncate(20);
        }
        if !self.font_size.is_finite() {
            self.font_size = d.font_size;
        }
        if !self.line_spacing.is_finite() {
            self.line_spacing = d.line_spacing;
        }
        if !self.margin.is_finite() {
            self.margin = d.margin;
        }
        if !self.column_gap.is_finite() {
            self.column_gap = d.column_gap;
        }
        self.style.sanitize();
        self
    }

    pub fn touch_recent(&mut self, path: &str, title: &str) {
        self.recent.retain(|r| r.path != path);
        self.recent.insert(
            0,
            RecentEntry {
                path: path.to_string(),
                title: title.to_string(),
                opened_at: crate::util::now_secs(),
            },
        );
        if self.recent.len() > 20 {
            self.recent.truncate(20);
        }
        self.last_book = Some(path.to_string());
    }

    pub fn store_position(&mut self, path: &str, chapter: usize, block: usize) {
        self.positions.insert(
            path.to_string(),
            Position {
                chapter,
                block,
            },
        );
    }

    pub fn position_of(&self, path: &str) -> Option<Position> {
        self.positions.get(path).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_json() {
        let mut s = Settings::default();
        s.theme = 3;
        s.font_size = 22.0;
        s.touch_recent("C:/a.epub", "示例书");
        s.store_position("C:/a.epub", 2, 10);
        let json = serde_json::to_string(&s).expect("序列化");
        let back: Settings = serde_json::from_str(&json).expect("反序列化");
        assert_eq!(back.theme, 3);
        assert_eq!(back.recent.len(), 1);
        assert_eq!(back.position_of("C:/a.epub").map(|p| p.chapter), Some(2));
    }

    #[test]
    fn sanitize_bad_values() {
        let s = Settings {
            theme: 99,
            font_size: 1000.0,
            columns: 7,
            ..Default::default()
        };
        let s = s.sanitized();
        assert!(s.theme < crate::theme::count());
        assert!(s.font_size <= 60.0);
        assert_eq!(s.columns, 2);
    }

    #[test]
    fn style_config_roundtrip() {
        let mut s = Settings::default();
        s.style.mode = 3;
        s.style.embedded_css = false;
        s.style.embedded_fonts = false;
        s.style.custom_css = "p { text-indent: 0; }".to_string();
        s.style.font_scale = 1.25;
        s.style.para_gap = 0.5;
        s.style.indent_em = 0.0;
        s.style.align = crate::css::ALIGN_LEFT;
        let json = serde_json::to_string(&s).expect("序列化");
        let back: Settings = serde_json::from_str(&json).expect("反序列化");
        assert_eq!(back.style, s.style);
        assert_eq!(back.style.fingerprint(), s.style.fingerprint());
    }

    #[test]
    fn old_settings_without_style_section() {
        // 老版本设置文件没有 style 段，应回落默认样式配置（原书样式）
        let json = r#"{"theme":2,"font_size":21.0,"columns":2}"#;
        let s: Settings = serde_json::from_str(json).expect("老配置");
        let s = s.sanitized();
        assert_eq!(s.style.mode, 0);
        assert!(s.style.embedded_css);
        assert!(!s.style.custom_css.is_empty());
    }

    #[test]
    fn style_config_sanitized() {
        let mut s = Settings::default();
        s.style.mode = 9;
        s.style.font_scale = 99.0;
        s.style.para_gap = f32::NAN;
        s.style.align = 42;
        let s = s.sanitized();
        assert_eq!(s.style.mode, 0);
        assert!((s.style.font_scale - 2.5).abs() < 1e-6);
        assert!((s.style.para_gap - 1.0).abs() < 1e-6);
        assert_eq!(s.style.align, crate::css::ALIGN_FOLLOW);
    }
}
