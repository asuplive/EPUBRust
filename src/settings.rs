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
    /// 正文字体：fonts::FONT_CHOICES 的 key，空串 = 自动（原书衬线）
    pub font_family: String,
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
    /// 翻页方式：0 = 整屏翻页（默认），1 = 滚动翻页
    pub page_mode: u8,
    /// 工具栏（菜单栏）是否自动隐藏，默认开启
    pub auto_hide_bar: bool,
    /// 是否自动检查更新，默认开启
    pub auto_update: bool,
    /// 上次检查更新的时间（Unix 秒，0 表示从未检查）
    pub last_update_check: u64,
    /// 蓝奏云下载页地址（用户自定义，默认空；空时设置窗口里提示先填写）
    pub lanzou_url: String,
    /// 底部信息栏是否显示（默认关闭：出厂状态最下一行完全留给正文）
    pub status_bar: bool,
    /// 底部信息栏显示内容的位掩码：bit0 页码 / bit1 全书比例 / bit2 书名 / bit3 章节
    pub status_items: u8,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: 0,
            // 正文基准字号 / 行距对齐本机 EPUB Lite Reader（`temp/pix.py` 逐像素实测标定）：
            // 该书 `body { font-size:112%; line-height:1.62 }`，渲染字号 = font_size × 1.12。
            //
            // 基准 EPUB Lite Reader 是 WebView2 应用，正文实际命中原书声明的
            // 「Noto Serif CJK SC」（本机即 C:\Windows\Fonts\NotoSerifSC-VF.ttf），
            // 所以我们改用同一款衬线字体后，字形比之前用的微软雅黑小一档、字缝也宽回来。
            // 20XX-12-06 逐像素复核（chapter 3 同页对比 lite-1.png）：
            //   font_size=13.4/line_spacing=1.79 + 雅黑 → 墨高 14px，字间空白中位 1px，`gap<=1` 占 50%
            //   font_size=15.0/line_spacing=1.60 + Noto Serif SC → 墨高 15px，行距 30px，字间空白中位 2px，`gap<=1` 占 35%
            //   基准 lite-1.png → 墨高 15px，行距 30px，字间空白中位 2px，`gap<=1` 占 33.5%
            // 后者三项指标全部落进基准公差，故选为出厂默认。
            // 行距与字号解耦：块行比 = 1.62 × (line_spacing / 1.45)，
            // 16.8 × 1.62 × (1.60 / 1.45) = 30.0px。
            font_size: 15.0,
            font_family: String::new(),
            line_spacing: 1.60,
            columns: 1,
            // 页边距对齐基准版心：`margin` 是页面矩形到版心的**净留白参数**，不是截图里的
            // 实测留白——窗口边框 + `body { margin: 0 0.6em }` 还会各叠一截。
            // 1600×900 截图实测：margin=54 → 正文左边界 73px；margin=36 → 55px。
            // 基准 EPUB Lite Reader 实测左边界 54px，故取 36。左右仍严格对称。
            margin: 36.0,
            column_gap: 46.0,
            immersive: false,
            style: css::StyleConfig::default(),
            recent: Vec::new(),
            positions: HashMap::new(),
            last_book: None,
            window: Some([1180.0, 820.0]),
            page_mode: PAGE_MODE_PAGED,
            auto_hide_bar: true,
            auto_update: true,
            last_update_check: 0,
            lanzou_url: DEFAULT_LANZOU_URL.to_string(),
            status_bar: false,
            status_items: 0,
        }
    }
}

/// 旧版本的出厂默认字号 / 行距 / 页边距。仅当配置文件里恰好是列出的这些「旧默认值」时，
/// 才在读取后升级为新默认值；用户自己调过的数值一律保留。
const LEGACY_LAYOUT: [(f32, f32, f32); 7] = [
    // 更早的出厂默认
    (19.0, 1.55, 44.0),
    // 上一版出厂默认（已换 Noto Serif SC，但页边距参数仍是 54，实测正文左边界比基准多 19px 的那一版）
    (15.0, 1.60, 54.0),
    // 上一版出厂默认（章首用微软雅黑、字体度量与基准不同，墨高只有 14px、字缝普遍 1px 的那一版）
    (13.4, 1.79, 54.0),
    // 上一版出厂默认（墨高只有 12px、段间距被 0.28em 撑到 47px 的那一版）
    (12.5, 1.92, 44.0),
    // 再上一版出厂默认（墨高 12px、卡片间隙 8~15px 的那一版）
    (15.8, 1.54, 54.0),
    // 上一版出厂默认（字号被 CSS 二次放大，墨高 22px、段距 55px 的那一版）
    (19.6, 1.24, 54.0),
    // 上一版出厂默认（墨高已到 18px、行距 30px，但仍比基准 15px 大一档的那一版）
    (16.0, 1.50, 54.0),
];

/// 出厂内置的蓝奏云分享页（收录本版本发布包所在文件夹，无需用户自行填写）
pub const DEFAULT_LANZOU_URL: &str = "https://wwr.lanzoui.com/b01i62ui6d";
/// 蓝奏云分享页提取码（与上面的分享页配套）
pub const LANZOU_CODE: &str = "9di0";

/// 翻页方式：整屏翻页（默认）
pub const PAGE_MODE_PAGED: u8 = 0;
/// 翻页方式：滚动翻页（连续纵向滚动）
pub const PAGE_MODE_SCROLL: u8 = 1;

/// 底部信息栏内容：显示页码（含双栏时的「第 x-y / n 页」）
pub const STATUS_PAGE: u8 = 1;
/// 底部信息栏内容：显示位于全书的比例（百分比，按 spine 章节 + 章内页数折算）
pub const STATUS_PCT: u8 = 2;
/// 底部信息栏内容：显示书名
pub const STATUS_TITLE: u8 = 4;
/// 底部信息栏内容：显示章节（序号 + 目录标题）
pub const STATUS_CHAPTER: u8 = 8;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct RecentEntry {
    pub path: String,
    pub title: String,
    pub opened_at: u64,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Default)]
#[serde(default)]
pub struct Position {
    pub chapter: usize,
    pub block: usize,
    /// 章节内进度（0..1）：滚动翻页方式下用它还原精确的滚动位置，
    /// 整屏翻页方式下作为块定位之外的二次校正。
    pub progress: f32,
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
                    // 蓝奏云地址迁移：旧配置里该字段为空（0.3.4 及更早），
                    // 升级后自动补上内置分享页，用户已填过的地址一律保留。
                    if s.lanzou_url.trim().is_empty() {
                        s.lanzou_url = DEFAULT_LANZOU_URL.to_string();
                        if let Err(e) = s.save() {
                            return (s, Some(format!("蓝奏云地址迁移后保存失败：{e}")));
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
        self.page_mode %= 2;
        self.status_items &= 0b1111;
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
        let progress = self
            .positions
            .get(path)
            .filter(|p| p.chapter == chapter && p.block == block)
            .map(|p| p.progress)
            .unwrap_or(0.0);
        self.positions.insert(
            path.to_string(),
            Position {
                chapter,
                block,
                progress,
            },
        );
    }

    /// 保存阅读位置（含章节内进度，滚动翻页方式下用于还原滚动偏移）
    pub fn store_position_progress(
        &mut self,
        path: &str,
        chapter: usize,
        block: usize,
        progress: f32,
    ) {
        self.positions.insert(
            path.to_string(),
            Position {
                chapter,
                block,
                progress: if progress.is_finite() {
                    progress.clamp(0.0, 1.0)
                } else {
                    0.0
                },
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
    fn old_position_without_progress() {
        // 老版本 positions 只有 chapter / block，缺 progress 时按 0 处理
        let json = r#"{"positions":{"C:/a.epub":{"chapter":2,"block":7}}}"#;
        let s: Settings = serde_json::from_str(json).expect("老配置");
        let pos = s.position_of("C:/a.epub").expect("位置存在");
        assert_eq!(pos.chapter, 2);
        assert_eq!(pos.block, 7);
        assert_eq!(pos.progress, 0.0);
        assert_eq!(s.page_mode, PAGE_MODE_PAGED);
        assert!(s.auto_hide_bar);
        assert!(s.auto_update);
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
    fn duokan_mode_survives_sanitize() {
        // 多看样式（mode=4）不应被 sanitize 清回原书样式
        let mut s = Settings::default();
        s.style.mode = crate::css::Mode::Duokan as usize;
        let mut s = s.sanitized();
        assert_eq!(s.style.mode_enum(), crate::css::Mode::Duokan);
        s.style.sanitize();
        assert_eq!(s.style.mode, crate::css::Mode::Duokan as usize);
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
