//! 迷你 CSS 引擎：把 EPUB 内的样式表还原成排版层可用的属性。
//!
//! 设计参考 KOReader 的样式体系：
//! * 三层样式来源叠加 —— 内置基线（UA 默认 / 标准书籍样式）、书内 CSS（manifest + 章节
//!   `<style>`）、元素 `style=""`；
//! * `!important` 优先于普通声明，普通声明按「特异性 → 出现顺序」层叠；
//! * 属性沿元素树继承，块级属性在块级元素处重新开始；
//! * 支持 `px / pt / em / rem / %` 与少量关键字、`margin / padding` 简写、
//!   `@media` 取舍与 `@font-face` 字体声明。
//!
//! 解析器对畸形输入完全容错：任何无法理解的选择器或声明都被忽略，绝不 panic。

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use egui::Color32;
use serde::{Deserialize, Serialize};

/// 根字号：`rem` 与默认字号的基准
pub const BASE_PX: f32 = 16.0;
/// 对齐取值：跟随样式表（不做覆盖）
pub const ALIGN_FOLLOW: u8 = 255;
pub const ALIGN_LEFT: u8 = 0;
pub const ALIGN_CENTER: u8 = 1;
pub const ALIGN_RIGHT: u8 = 2;
pub const ALIGN_JUSTIFY: u8 = 3;

/// 五种样式模式（与设置里的 `style_mode` 一一对应）
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Mode {
    /// 原书样式：书内 CSS + 章节 inline，缺失时回落标准书籍样式
    #[default]
    Book = 0,
    /// 标准书籍样式：首行缩进 2em、两端对齐、段间不空行
    StandardBook = 1,
    /// 标准 HTML 渲染样式：接近浏览器默认观感
    StandardHtml = 2,
    /// 自定义 CSS：设置里可编辑的一段覆盖样式
    Custom = 3,
    /// 多看样式：忽略书内 CSS，使用多看阅读器观感的中文排版基线
    Duokan = 4,
}

impl Mode {
    pub fn from_index(i: usize) -> Self {
        match i {
            1 => Self::StandardBook,
            2 => Self::StandardHtml,
            3 => Self::Custom,
            4 => Self::Duokan,
            _ => Self::Book,
        }
    }

    pub fn index(self) -> usize {
        self as usize
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Book => "原书样式",
            Self::StandardBook => "标准书籍样式",
            Self::StandardHtml => "标准 HTML 样式",
            Self::Custom => "自定义 CSS",
            Self::Duokan => "多看样式",
        }
    }

    pub fn desc(self) -> &'static str {
        match self {
            Self::Book => "优先使用书内 CSS（含章节 <style> 与元素 style），书内没有样式时回落标准书籍样式",
            Self::StandardBook => "忽略书内 CSS，使用首行缩进 2em、两端对齐、段间不空行的中文书籍排版",
            Self::StandardHtml => "忽略书内 CSS，使用接近浏览器的 HTML 默认渲染（段间留白、首行不缩进）",
            Self::Custom => "忽略书内 CSS，只使用下方自定义 CSS（可继续叠加在标准 HTML 之上）",
            Self::Duokan => {
                "忽略书内 CSS，按多看阅读器观感重排：首行缩进 2em、行高 1.8、段距 0.7em、\
                 标题/引用/诗歌/目录/脚注各自独立样式，图片居中不拉伸，链接低调"
            }
        }
    }

    pub fn all() -> [Mode; 5] {
        [
            Mode::Book,
            Mode::Duokan,
            Mode::StandardBook,
            Mode::StandardHtml,
            Mode::Custom,
        ]
    }
}

/// 样式微调：在样式表之上再叠加的用户偏好
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tweak {
    /// 字号缩放（相对样式表计算结果）
    pub font_scale: f32,
    /// 段间距倍数
    pub para_gap: f32,
    /// 首行缩进（em）；小于 0 表示跟随样式表
    pub indent_em: f32,
    /// 对齐覆盖；[`ALIGN_FOLLOW`] 表示跟随样式表
    pub align: u8,
    /// 忽略出版方的页边距 / 块内边距（KOReader「忽略页边距」同类开关）
    pub ignore_margins: bool,
    /// 忽略出版方行高，改用统一基准行高（KOReader「忽略行高」同类开关）
    pub ignore_line_height: bool,
    /// 忽略出版方字号，改用统一基准字号（KOReader「忽略字体大小」同类开关）
    pub ignore_font_size: bool,
}

impl Default for Tweak {
    fn default() -> Self {
        Self {
            font_scale: 1.0,
            para_gap: 1.0,
            indent_em: -1.0,
            align: ALIGN_FOLLOW,
            ignore_margins: false,
            ignore_line_height: false,
            ignore_font_size: false,
        }
    }
}

impl Tweak {
    pub fn from_config(c: &StyleConfig) -> Self {
        Self {
            font_scale: if c.font_scale.is_finite() {
                c.font_scale.clamp(0.6, 2.5)
            } else {
                1.0
            },
            para_gap: if c.para_gap.is_finite() {
                c.para_gap.clamp(0.0, 3.0)
            } else {
                1.0
            },
            indent_em: if c.indent_em.is_finite() {
                c.indent_em.clamp(-1.0, 6.0)
            } else {
                -1.0
            },
            align: c.align,
            ignore_margins: c.ignore_margins,
            ignore_line_height: c.ignore_line_height,
            ignore_font_size: c.ignore_font_size,
        }
    }

    /// 忽略出版方行高时使用的统一基准行高（KOReader 默认约 1.5 倍）
    pub const BASE_LINE_RATIO: f32 = 1.5;
}

/// 持久化在设置文件里的样式配置（不含书籍本身的信息）
///
/// 反序列化时缺失字段一律取默认值：老版本设置文件（没有 `style` 段）可以无缝升级。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct StyleConfig {
    /// 样式模式索引，见 [`Mode`]
    pub mode: usize,
    /// 是否使用书内 CSS（KOReader 的 embedded style 开关）
    pub embedded_css: bool,
    /// 是否使用书内 `@font-face` 字体
    pub embedded_fonts: bool,
    /// 自定义 CSS 文本
    pub custom_css: String,
    pub font_scale: f32,
    pub para_gap: f32,
    pub indent_em: f32,
    pub align: u8,
    /// 忽略出版方页边距（KOReader 微调开关）
    pub ignore_margins: bool,
    /// 忽略出版方行高（KOReader 微调开关）
    pub ignore_line_height: bool,
    /// 忽略出版方字号（KOReader 微调开关）
    pub ignore_font_size: bool,
}

impl Default for StyleConfig {
    fn default() -> Self {
        Self {
            mode: 0,
            embedded_css: true,
            embedded_fonts: true,
            custom_css: DEFAULT_CUSTOM_CSS.to_string(),
            font_scale: 1.0,
            para_gap: 1.0,
            indent_em: -1.0,
            align: ALIGN_FOLLOW,
            ignore_margins: false,
            ignore_line_height: false,
            ignore_font_size: false,
        }
    }
}

impl StyleConfig {
    pub fn mode_enum(&self) -> Mode {
        Mode::from_index(self.mode)
    }

    pub fn tweak(&self) -> Tweak {
        Tweak::from_config(self)
    }

    /// 排版缓存指纹：任一影响排版的字段变化都会改变指纹，从而触发重新排版
    pub fn fingerprint(&self) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        fnv(&mut h, &[self.mode as u8]);
        fnv(&mut h, &[self.embedded_css as u8, self.embedded_fonts as u8]);
        fnv(&mut h, self.custom_css.as_bytes());
        fnv(&mut h, &self.font_scale.to_bits().to_le_bytes());
        fnv(&mut h, &self.para_gap.to_bits().to_le_bytes());
        fnv(&mut h, &self.indent_em.to_bits().to_le_bytes());
        fnv(&mut h, &[self.align]);
        fnv(
            &mut h,
            &[
                self.ignore_margins as u8,
                self.ignore_line_height as u8,
                self.ignore_font_size as u8,
            ],
        );
        h
    }

    pub fn sanitize(&mut self) {
        // 上限跟随枚举最大值（0=原书 … 4=多看），新增模式时无需再改这里
        if self.mode > Mode::Duokan as usize {
            self.mode = 0;
        }
        if !self.font_scale.is_finite() {
            self.font_scale = 1.0;
        }
        self.font_scale = self.font_scale.clamp(0.6, 2.5);
        if !self.para_gap.is_finite() {
            self.para_gap = 1.0;
        }
        self.para_gap = self.para_gap.clamp(0.0, 3.0);
        if !self.indent_em.is_finite() {
            self.indent_em = -1.0;
        }
        self.indent_em = self.indent_em.clamp(-1.0, 6.0);
        if self.align != ALIGN_FOLLOW && self.align > ALIGN_JUSTIFY {
            self.align = ALIGN_FOLLOW;
        }
        if self.custom_css.len() > 200_000 {
            self.custom_css.truncate(200_000);
        }
    }
}

fn fnv(h: &mut u64, bytes: &[u8]) {
    for b in bytes {
        *h ^= *b as u64;
        *h = h.wrapping_mul(0x100_0000_01b3);
    }
}

// ------------------------------------------------------------------ 长度 / 单位

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unit {
    Px,
    Pt,
    Em,
    Rem,
    Pct,
    /// 无单位数值（行高、0 等）
    Num,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Len {
    pub v: f32,
    pub unit: Unit,
}

impl Len {
    pub fn new(v: f32, unit: Unit) -> Self {
        Self { v, unit }
    }

    /// 换算成 em（相对 `base_px`）
    pub fn em(self, base_px: f32) -> f32 {
        let b = if base_px > 1.0 { base_px } else { BASE_PX };
        match self.unit {
            Unit::Px => self.v / b,
            Unit::Pt => self.v * 4.0 / 3.0 / b,
            Unit::Em => self.v,
            Unit::Rem => self.v * BASE_PX / b,
            Unit::Pct => self.v / 100.0,
            Unit::Num => self.v,
        }
    }

    /// 换算成逻辑像素
    pub fn px(self, base_px: f32) -> f32 {
        match self.unit {
            Unit::Px => self.v,
            Unit::Pt => self.v * 4.0 / 3.0,
            Unit::Em => self.v * base_px,
            Unit::Rem => self.v * BASE_PX,
            Unit::Pct => self.v / 100.0 * base_px,
            Unit::Num => self.v,
        }
    }

    /// 行高换算成倍数
    pub fn line_ratio(self, font_px: f32) -> f32 {
        let r = match self.unit {
            Unit::Num => self.v,
            Unit::Pct => self.v / 100.0,
            _ => self.px(font_px) / if font_px > 1.0 { font_px } else { BASE_PX },
        };
        r.clamp(0.6, 4.0)
    }
}

// ------------------------------------------------------------------ 声明集合

/// 边框线型（论坛/网页型 EPUB 常用 solid / dotted / dashed）
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum BorderLine {
    #[default]
    Solid,
    Dotted,
    Dashed,
}

/// 单条边框（上 / 右 / 下 / 左）。
///
/// 旧实现把 `border` 压成一个布尔值，导致「只有下边框的标题」和
/// 「四周全框的帖子」在渲染层完全一样，论坛风的框线全部退化成一条
/// 左侧竖线或不画。这里保留方位、线宽、颜色与线型。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BorderEdge {
    /// 线宽（px）
    pub width: f32,
    /// 线色；None 交由主题前景色
    pub color: Option<Color32>,
    pub line: BorderLine,
}

impl BorderEdge {
    pub const NONE: BorderEdge = BorderEdge {
        width: 0.0,
        color: None,
        line: BorderLine::Solid,
    };

    pub fn visible(&self) -> bool {
        self.width >= 0.4 && self.width.is_finite()
    }
}

#[derive(Clone, Debug, Default)]
pub struct Decls {
    font_size: Option<Len>,
    font_weight: Option<i32>,
    bold: Option<bool>,
    italic: Option<bool>,
    /// 0 自动 / 1 衬线 / 2 无衬线 / 3 等宽
    family: Option<u8>,
    color: Option<Color32>,
    background: Option<Color32>,
    align: Option<u8>,
    indent: Option<Len>,
    line_height: Option<Len>,
    margin_top: Option<Len>,
    margin_bottom: Option<Len>,
    margin_left: Option<Len>,
    margin_right: Option<Len>,
    padding_left: Option<Len>,
    display_none: Option<bool>,
    underline: Option<bool>,
    strike: Option<bool>,
    decoration_none: Option<bool>,
    valign: Option<i8>,
    letter_spacing: Option<Len>,
    pre: Option<bool>,
    border: Option<bool>,
    /// 段后不分页（`page-break-after: avoid`），用于标题不孤立在页尾
    keep_next: Option<bool>,
    /// 段前强制分页（`page-break-before: always` / `break-before: page`）
    break_before: Option<bool>,
    /// 百分比宽度上限（`width: 90%` / `max-width: 100%`），图片横向还原用
    width_pct: Option<f32>,
    /// 四条边框分别保留（论坛风的帖子框 / 标题下分隔线 / 虚线签名栏）
    border_top: Option<BorderEdge>,
    border_right: Option<BorderEdge>,
    border_bottom: Option<BorderEdge>,
    border_left: Option<BorderEdge>,
    /// 圆角半径（px，`border-radius: 8px` / `50%`）
    radius: Option<f32>,
    padding_top: Option<Len>,
    padding_right: Option<Len>,
    padding_bottom: Option<Len>,
    /// 块级固定宽/高（em），用于头像、小图标等
    width_em: Option<f32>,
    height_em: Option<f32>,
    /// `display: block`（让 `span.miss` 这类行内标签按块渲染）
    display_block: Option<bool>,
}

impl Decls {
    pub fn is_empty(&self) -> bool {
        self.font_size.is_none()
            && self.font_weight.is_none()
            && self.bold.is_none()
            && self.italic.is_none()
            && self.family.is_none()
            && self.color.is_none()
            && self.background.is_none()
            && self.align.is_none()
            && self.indent.is_none()
            && self.line_height.is_none()
            && self.margin_top.is_none()
            && self.margin_bottom.is_none()
            && self.margin_left.is_none()
            && self.margin_right.is_none()
            && self.padding_left.is_none()
            && self.display_none.is_none()
            && self.underline.is_none()
            && self.strike.is_none()
            && self.decoration_none.is_none()
            && self.valign.is_none()
            && self.letter_spacing.is_none()
            && self.pre.is_none()
            && self.border.is_none()
            && self.keep_next.is_none()
            && self.break_before.is_none()
            && self.width_pct.is_none()
            && self.border_top.is_none()
            && self.border_right.is_none()
            && self.border_bottom.is_none()
            && self.border_left.is_none()
            && self.radius.is_none()
            && self.padding_top.is_none()
            && self.padding_right.is_none()
            && self.padding_bottom.is_none()
            && self.width_em.is_none()
            && self.height_em.is_none()
            && self.display_block.is_none()
    }

    fn apply(&self, st: &mut Style, base_px: f32) {
        if let Some(l) = self.font_size {
            let v = l.px(base_px);
            if v.is_finite() && v > 0.0 {
                st.font_px = v.clamp(4.0, 200.0);
            }
        }
        if let Some(w) = self.font_weight {
            st.bold = w >= 600;
        }
        if let Some(b) = self.bold {
            st.bold = b;
        }
        if let Some(i) = self.italic {
            st.italic = i;
        }
        if let Some(f) = self.family {
            st.mono = f == 3;
        }
        if let Some(c) = self.color {
            st.color = Some(c);
        }
        if let Some(c) = self.background {
            st.background = Some(c);
        }
        if let Some(a) = self.align {
            st.align = a;
        }
        if let Some(l) = self.indent {
            // text-indent 用**父级字号**换算：排版阶段首行缩进按版心基准字号乘算，
            // 若这里改用本元素刚设置的 font-size，`font-size:150% + text-indent:24px`
            // 会被算成 1em，实际画出来只有 16px 而非 24px。
            let v = l.em(base_px);
            st.indent_em = if v.is_finite() { v } else { 0.0 };
        }
        if let Some(l) = self.line_height {
            st.line_ratio = l.line_ratio(st.font_px);
        }
        if let Some(l) = self.margin_top {
            let v = l.em(st.font_px);
            st.margin_top_em = if v.is_finite() { v } else { 0.0 };
        }
        if let Some(l) = self.margin_bottom {
            let v = l.em(st.font_px);
            st.margin_bottom_em = if v.is_finite() { v } else { 0.0 };
        }
        let mut left_em = 0.0f32;
        if let Some(l) = self.margin_left {
            let v = l.em(st.font_px);
            if v.is_finite() && v > 0.0 {
                left_em += v;
            }
        }
        if let Some(l) = self.padding_left {
            let v = l.em(st.font_px);
            if v.is_finite() && v > 0.0 {
                left_em += v;
            }
        }
        if left_em > 0.0 {
            st.padding_left_em = left_em.min(20.0);
        }
        if let Some(l) = self.margin_right {
            let v = l.em(st.font_px);
            if v.is_finite() && v > 0.0 {
                st.margin_right_em = v.min(20.0);
            }
        }
        if let Some(d) = self.display_none {
            st.hidden = d;
        }
        if let Some(u) = self.underline {
            st.underline = u;
        }
        if let Some(s) = self.strike {
            st.strike = s;
        }
        if let Some(true) = self.decoration_none {
            st.underline = false;
            st.strike = false;
        }
        if let Some(v) = self.valign {
            st.valign = v;
        }
        if let Some(l) = self.letter_spacing {
            st.letter_spacing = l.em(st.font_px).clamp(-0.2, 1.0);
        }
        if let Some(p) = self.pre {
            st.pre = p;
        }
        if let Some(b) = self.border {
            st.border = b;
        }
        if let Some(k) = self.keep_next {
            st.keep_next = k;
        }
        if let Some(b) = self.break_before {
            st.break_before = b;
        }
        if let Some(w) = self.width_pct {
            st.width_pct = Some(w.clamp(1.0, 100.0));
        }
        // ---- 盒模型：方位边框 / 圆角 / 上下右内边距 / 固定尺寸 ----
        if let Some(e) = self.border_top {
            st.border_top = Some(e);
        }
        if let Some(e) = self.border_right {
            st.border_right = Some(e);
        }
        if let Some(e) = self.border_bottom {
            st.border_bottom = Some(e);
        }
        if let Some(e) = self.border_left {
            st.border_left = Some(e);
        }
        if st.border_top.is_some()
            || st.border_right.is_some()
            || st.border_bottom.is_some()
            || st.border_left.is_some()
        {
            let any = [st.border_top, st.border_right, st.border_bottom, st.border_left]
                .iter()
                .flatten()
                .any(|e| e.visible());
            st.border = any;
        }
        if let Some(r) = self.radius {
            st.radius_px = r.max(0.0).min(200.0);
        }
        if let Some(l) = self.padding_top {
            let v = l.em(st.font_px);
            if v.is_finite() && v >= 0.0 {
                st.pad_top_em = v.min(20.0);
            }
        }
        if let Some(l) = self.padding_right {
            let v = l.em(st.font_px);
            if v.is_finite() && v >= 0.0 {
                st.pad_right_em = v.min(20.0);
            }
        }
        if let Some(l) = self.padding_bottom {
            let v = l.em(st.font_px);
            if v.is_finite() && v >= 0.0 {
                st.pad_bottom_em = v.min(20.0);
            }
        }
        if let Some(w) = self.width_em
            && w.is_finite()
            && w > 0.0
        {
            st.width_em = Some(w.clamp(0.2, 40.0));
        }
        if let Some(h) = self.height_em
            && h.is_finite()
            && h > 0.0
        {
            st.height_em = Some(h.clamp(0.2, 40.0));
        }
        if let Some(b) = self.display_block {
            st.display_block = b;
        }
    }
}

// ------------------------------------------------------------------ 计算样式

/// 元素的计算样式（已合并继承与层叠结果）
#[derive(Clone, Debug)]
pub struct Style {
    pub font_px: f32,
    pub bold: bool,
    pub italic: bool,
    pub mono: bool,
    pub color: Option<Color32>,
    pub background: Option<Color32>,
    pub align: u8,
    pub indent_em: f32,
    pub line_ratio: f32,
    pub margin_top_em: f32,
    pub margin_bottom_em: f32,
    pub padding_left_em: f32,
    /// 右外边距（em）：`body { margin: 0 0.6em }` 这类版心内缩
    pub margin_right_em: f32,
    pub underline: bool,
    pub strike: bool,
    pub valign: i8,
    pub letter_spacing: f32,
    pub pre: bool,
    pub border: bool,
    pub hidden: bool,
    /// 段后不分页（标题不孤立在页尾）
    pub keep_next: bool,
    /// 段前强制分页（CSS `page-break-before: always`，Kindle KF8 常用）
    pub break_before: bool,
    /// 百分比宽度上限（图片），None 表示沿用样书宽度
    pub width_pct: Option<f32>,
    /// 上内边距（em）
    pub pad_top_em: f32,
    /// 右内边距（em）
    pub pad_right_em: f32,
    /// 下内边距（em）
    pub pad_bottom_em: f32,
    /// 圆角半径（px）
    pub radius_px: f32,
    pub border_top: Option<BorderEdge>,
    pub border_right: Option<BorderEdge>,
    pub border_bottom: Option<BorderEdge>,
    pub border_left: Option<BorderEdge>,
    /// 固定宽度（em），图片/头像用
    pub width_em: Option<f32>,
    /// 固定高度（em）
    pub height_em: Option<f32>,
    /// `display: block`：行内标签按块渲染
    pub display_block: bool,
}

impl Default for Style {
    fn default() -> Self {
        Self {
            font_px: BASE_PX,
            bold: false,
            italic: false,
            mono: false,
            color: None,
            background: None,
            align: ALIGN_LEFT,
            indent_em: 0.0,
            line_ratio: 1.45,
            margin_top_em: 0.0,
            margin_bottom_em: 0.0,
            padding_left_em: 0.0,
            margin_right_em: 0.0,
            underline: false,
            strike: false,
            valign: 0,
            letter_spacing: 0.0,
            pre: false,
            border: false,
            hidden: false,
            keep_next: false,
            break_before: false,
            width_pct: None,
            pad_top_em: 0.0,
            pad_right_em: 0.0,
            pad_bottom_em: 0.0,
            radius_px: 0.0,
            border_top: None,
            border_right: None,
            border_bottom: None,
            border_left: None,
            width_em: None,
            height_em: None,
            display_block: false,
        }
    }
}

impl Style {
    /// 从父元素样式派生：可继承属性保留，块级属性归零
    pub fn inherit(parent: &Style) -> Style {
        Style {
            font_px: parent.font_px,
            bold: parent.bold,
            italic: parent.italic,
            mono: parent.mono,
            color: parent.color,
            align: parent.align,
            line_ratio: parent.line_ratio,
            letter_spacing: parent.letter_spacing,
            pre: parent.pre,
            background: None,
            indent_em: 0.0,
            margin_top_em: 0.0,
            margin_bottom_em: 0.0,
            padding_left_em: 0.0,
            margin_right_em: 0.0,
            underline: false,
            strike: false,
            valign: 0,
            border: false,
            hidden: false,
            keep_next: false,
            break_before: false,
            width_pct: None,
            pad_top_em: 0.0,
            pad_right_em: 0.0,
            pad_bottom_em: 0.0,
            radius_px: 0.0,
            border_top: None,
            border_right: None,
            border_bottom: None,
            border_left: None,
            width_em: None,
            height_em: None,
            display_block: false,
        }
    }

    /// 是否存在需要绘制/占位的装饰盒（背景、任一方位可见边框、上下内边距）。
    ///
    /// 只有这些属性存在时，排版层才把元素当作「盒子」处理；否则保持旧的
    /// 纯文字块行为，避免给普通段落凭空加出内边距。
    pub fn box_deco(&self) -> Option<BoxFacts> {
        let bt = self.border_top.filter(|e| e.visible());
        let br = self.border_right.filter(|e| e.visible());
        let bb = self.border_bottom.filter(|e| e.visible());
        let bl = self.border_left.filter(|e| e.visible());
        let has_border = bt.is_some() || br.is_some() || bb.is_some() || bl.is_some();
        let pad_top = (self.pad_top_em * self.font_px).max(0.0);
        let pad_right = (self.pad_right_em * self.font_px).max(0.0);
        let pad_bottom = (self.pad_bottom_em * self.font_px).max(0.0);
        // 左内边距已并入 `padding_left_em`（排版层一直按块左缩进消费它），
        // 盒子模式下同样作为盒内左留白，因此这里单独取出。
        let pad_left = (self.padding_left_em * self.font_px).max(0.0);
        let has_pad = pad_top > 0.5 || pad_right > 0.5 || pad_bottom > 0.5;
        let has_left = pad_left > 0.5 && has_border;
        if !has_border && self.background.is_none() && !has_pad && !has_left {
            return None;
        }
        Some(BoxFacts {
            bg: self.background,
            b_top: bt,
            b_right: br,
            b_bottom: bb,
            b_left: bl,
            radius_px: self.radius_px,
            pad_top,
            pad_right,
            pad_bottom,
            pad_left,
        })
    }
}

/// 元素盒模型事实（px），由 [`Style::box_deco`] 从计算样式提炼。
#[derive(Clone, Copy, Debug, Default)]
pub struct BoxFacts {
    pub bg: Option<Color32>,
    pub b_top: Option<BorderEdge>,
    pub b_right: Option<BorderEdge>,
    pub b_bottom: Option<BorderEdge>,
    pub b_left: Option<BorderEdge>,
    pub radius_px: f32,
    pub pad_top: f32,
    pub pad_right: f32,
    pub pad_bottom: f32,
    pub pad_left: f32,
}

// ------------------------------------------------------------------ 选择器

#[derive(Clone, Debug, PartialEq)]
enum Simple {
    Tag(String),
    Class(String),
    Id(String),
    Attr(String, Option<String>),
    Universal,
}

#[derive(Clone, Debug, PartialEq)]
enum Pseudo {
    FirstChild,
    LastChild,
    OnlyChild,
    NthChild(usize),
    NthLastChild(usize),
    Link,
    /// 暂不支持的伪类（:hover / :focus 等）：一律不匹配
    Never,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Comb {
    /// 后代
    Desc,
    /// 子元素
    Child,
    /// 相邻/兄弟（降级为后代匹配）
    Sibling,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Compound {
    simples: Vec<Simple>,
    pseudos: Vec<Pseudo>,
}

impl Compound {
    fn specificity(&self) -> u32 {
        let mut a = 0;
        let mut b = 0;
        let mut c = 0;
        for s in &self.simples {
            match s {
                Simple::Id(_) => a += 1,
                Simple::Class(_) | Simple::Attr(..) => b += 1,
                Simple::Tag(_) => c += 1,
                Simple::Universal => {}
            }
        }
        for _ in &self.pseudos {
            b += 1;
        }
        a * 10_000 + b * 100 + c
    }

    fn key(&self) -> Option<Simple> {
        for s in &self.simples {
            match s {
                Simple::Id(v) => return Some(Simple::Id(v.clone())),
                _ => {}
            }
        }
        for s in &self.simples {
            if let Simple::Class(v) = s {
                return Some(Simple::Class(v.clone()));
            }
        }
        for s in &self.simples {
            if let Simple::Tag(v) = s {
                return Some(Simple::Tag(v.clone()));
            }
        }
        None
    }

    fn matches(&self, e: &Elem) -> bool {
        for s in &self.simples {
            let ok = match s {
                Simple::Universal => true,
                Simple::Tag(t) => e.tag.eq_ignore_ascii_case(t),
                Simple::Class(c) => e.classes.iter().any(|x| x == c),
                Simple::Id(i) => e.id.as_deref() == Some(i.as_str()),
                Simple::Attr(k, v) => match e.attr(k) {
                    Some(val) => v
                        .as_ref()
                        .map_or(true, |want| val.eq_ignore_ascii_case(want)),
                    None => false,
                },
            };
            if !ok {
                return false;
            }
        }
        for p in &self.pseudos {
            let ok = match p {
                Pseudo::FirstChild => e.first,
                Pseudo::LastChild => e.last,
                Pseudo::OnlyChild => e.first && e.last,
                Pseudo::NthChild(n) => e.index + 1 == *n,
                Pseudo::NthLastChild(n) => e.rev_index + 1 == *n,
                Pseudo::Link => e.attr("href").is_some(),
                Pseudo::Never => false,
            };
            if !ok {
                return false;
            }
        }
        true
    }
}

/// 选择器：`parts` 从左到右，每项带「与左侧复合选择器的关系」
#[derive(Clone, Debug)]
pub struct Selector {
    parts: Vec<(Comb, Compound)>,
    spec: u32,
}

impl Selector {
    fn matches(&self, stack: &[Elem]) -> bool {
        let Some(last) = stack.last() else {
            return false;
        };
        let Some((_, right)) = self.parts.last() else {
            return false;
        };
        if !right.matches(last) {
            return false;
        }
        // `parts[k].0` 描述的是 `parts[k-1]` 与 `parts[k]` 之间的关系，
        // 从右往左匹配时必须取右侧那一项的关系，否则 `body > p` 会退化成后代选择器。
        let mut i = stack.len() - 1;
        for k in (1..self.parts.len()).rev() {
            let comb = self.parts[k].0;
            let comp = &self.parts[k - 1].1;
            match comb {
                Comb::Child => {
                    if i == 0 || !comp.matches(&stack[i - 1]) {
                        return false;
                    }
                    i -= 1;
                }
                Comb::Desc | Comb::Sibling => {
                    let mut found = false;
                    while i > 0 {
                        i -= 1;
                        if comp.matches(&stack[i]) {
                            found = true;
                            break;
                        }
                    }
                    if !found {
                        return false;
                    }
                }
            }
        }
        true
    }
}

/// 参与匹配的元素上下文（由 HTML 解析器在遍历时维护）
#[derive(Clone, Debug, Default)]
pub struct Elem {
    pub tag: String,
    pub id: Option<String>,
    pub classes: Vec<String>,
    pub attrs: Vec<(String, String)>,
    /// 在兄弟元素中的序号（0 起）
    pub index: usize,
    /// 倒数序号（0 起）
    pub rev_index: usize,
    pub first: bool,
    pub last: bool,
}

impl Elem {
    pub fn attr(&self, k: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(k))
            .map(|(_, v)| v.as_str())
    }
}

// ------------------------------------------------------------------ 规则与样式表

#[derive(Clone, Debug)]
pub struct Rule {
    sel: Selector,
    spec: u32,
    order: u32,
    decls: Decls,
    imp: Decls,
}

/// 一张解析后的样式表（带右端选择器索引，避免逐条全量匹配）
#[derive(Clone, Debug, Default)]
pub struct Sheet {
    rules: Vec<Rule>,
    by_tag: HashMap<String, Vec<usize>>,
    by_class: HashMap<String, Vec<usize>>,
    by_id: HashMap<String, Vec<usize>>,
    universal: Vec<usize>,
}

impl Sheet {
    pub fn len(&self) -> usize {
        self.rules.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    fn rebuild_index(&mut self) {
        self.by_tag.clear();
        self.by_class.clear();
        self.by_id.clear();
        self.universal.clear();
        for (i, r) in self.rules.iter().enumerate() {
            let key = r
                .sel
                .parts
                .last()
                .and_then(|(_, c)| c.key());
            match key {
                Some(Simple::Tag(t)) => self.by_tag.entry(t).or_default().push(i),
                Some(Simple::Class(c)) => self.by_class.entry(c).or_default().push(i),
                Some(Simple::Id(id)) => self.by_id.entry(id).or_default().push(i),
                _ => self.universal.push(i),
            }
        }
    }

    fn candidates(&self, e: &Elem) -> Vec<usize> {
        let mut out = self.universal.clone();
        let tag = e.tag.to_lowercase();
        if let Some(v) = self.by_tag.get(&tag) {
            out.extend_from_slice(v);
        }
        for c in &e.classes {
            if let Some(v) = self.by_class.get(c) {
                out.extend_from_slice(v);
            }
        }
        if let Some(id) = &e.id {
            if let Some(v) = self.by_id.get(id) {
                out.extend_from_slice(v);
            }
        }
        out.sort_unstable();
        out.dedup();
        out
    }
}

/// `@font-face` 声明
#[derive(Clone, Debug, PartialEq)]
pub struct FontFace {
    pub family: String,
    /// `src: url(...)` 里的相对路径（未解析）
    pub src: String,
}

/// 一本书的全部样式资源
#[derive(Clone, Debug, Default)]
pub struct CssBundle {
    /// manifest 中按顺序排列的样式表
    pub sheets: Vec<Arc<Sheet>>,
    /// 待解析的样式表原始文本（含相对基准目录）
    pub sources: Vec<(String, String)>,
    pub font_faces: Vec<FontFace>,
    /// 书内 CSS 总字节数（用于界面提示）
    pub bytes: usize,
}

impl CssBundle {
    pub fn finish(&mut self) {
        self.sheets = self
            .sources
            .iter()
            .map(|(text, _)| Arc::new(parse_sheet(text)))
            .collect();
    }
}

/// 样式引擎：按层叠顺序持有若干样式表
pub struct Engine {
    sheets: Vec<Arc<Sheet>>,
    mode: Mode,
}

impl Engine {
    pub fn build(config: &StyleConfig, book: &[Arc<Sheet>], chapter: Option<Arc<Sheet>>) -> Engine {
        let mode = config.mode_enum();
        let mut sheets: Vec<Arc<Sheet>> = vec![ua_sheet()];
        match mode {
            Mode::Book => {
                if config.embedded_css && !book.is_empty() {
                    sheets.extend(book.iter().cloned());
                    if let Some(c) = chapter {
                        sheets.push(c);
                    }
                } else {
                    // 书内没有样式（或用户关闭了书内样式）→ 回落标准书籍样式
                    sheets.push(book_sheet());
                }
            }
            Mode::Duokan => sheets.push(duokan_sheet()),
            Mode::StandardBook => sheets.push(book_sheet()),
            Mode::StandardHtml => {}
            Mode::Custom => sheets.push(Arc::new(parse_sheet(&config.custom_css))),
        }
        Engine { sheets, mode }
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    pub fn rule_count(&self) -> usize {
        self.sheets.iter().map(|s| s.len()).sum()
    }

    /// 在父样式基础上计算元素自身的计算样式
    pub fn apply(&self, stack: &[Elem], st: &mut Style) {
        let Some(e) = stack.last() else { return };
        let base = st.font_px;
        let mut hits: Vec<(u32, u32, usize, usize)> = Vec::new();
        for (si, sheet) in self.sheets.iter().enumerate() {
            for idx in sheet.candidates(e) {
                let rule = &sheet.rules[idx];
                if rule.sel.matches(stack) {
                    hits.push((rule.spec, si as u32 * 100_000 + rule.order, si, idx));
                }
            }
        }
        if hits.is_empty() {
            return;
        }
        hits.sort_by_key(|h| (h.0, h.1));
        for (_, _, si, idx) in &hits {
            self.sheets[*si].rules[*idx].decls.apply(st, base);
        }
        // `!important` 永远压过普通声明
        for (_, _, si, idx) in &hits {
            let imp = &self.sheets[*si].rules[*idx].imp;
            if !imp.is_empty() {
                imp.apply(st, base);
            }
        }
    }

    /// 只有一处声明的快捷查询（用于少量特殊标签，如 body 默认字号）
    pub fn style_of(&self, e: &Elem, base: &Style) -> Style {
        let stack = vec![e.clone()];
        let mut st = Style::inherit(base);
        self.apply(&stack, &mut st);
        st
    }
}

/// 把 `style="..."` 内联声明叠加到计算样式上。
///
/// 内联样式的优先级高于样式表（作者内联声明），因此这里在
/// `Engine::apply` 之后调用；`base_px` 用父元素字号，保证 `em` 换算正确。
pub fn apply_inline(text: &str, st: &mut Style, base_px: f32) {
    if text.trim().is_empty() {
        return;
    }
    let (normal, imp) = parse_decls(text);
    normal.apply(st, base_px);
    imp.apply(st, base_px);
}

// ------------------------------------------------------------------ 内置基线样式

/// 标准 HTML 渲染样式（接近浏览器默认观感）
pub const UA_CSS: &str = r#"
html, body { margin: 0; padding: 0; }
body { font-size: 16px; line-height: 1.45; text-align: left; text-indent: 0; }
p { margin: 1em 0; text-indent: 0; }
div, section, article, header, footer, main, aside, nav, figure, figcaption,
blockquote, dl, dt, dd, table, thead, tbody, tfoot, tr, ul, ol, li, pre, address { display: block; }
h1 { font-size: 2em; font-weight: bold; margin: 0.67em 0; }
h2 { font-size: 1.5em; font-weight: bold; margin: 0.83em 0; }
h3 { font-size: 1.17em; font-weight: bold; margin: 1em 0; }
h4 { font-size: 1em; font-weight: bold; margin: 1.33em 0; }
h5 { font-size: 0.83em; font-weight: bold; margin: 1.67em 0; }
h6 { font-size: 0.67em; font-weight: bold; margin: 2.33em 0; }
b, strong, th, dt { font-weight: bold; }
i, em, cite, var, dfn, address { font-style: italic; }
u, ins { text-decoration: underline; }
s, strike, del { text-decoration: line-through; }
small { font-size: 0.83em; }
big { font-size: 1.17em; }
sup { font-size: 0.72em; vertical-align: super; }
sub { font-size: 0.72em; vertical-align: sub; }
code, kbd, samp, tt { font-family: monospace; font-size: 0.92em; }
pre { font-family: monospace; white-space: pre; margin: 1em 0; }
blockquote { margin: 1em 2.5em; }
hr { border: 1px solid #808080; margin: 0.6em 0; }
ul, ol { margin: 1em 0; padding-left: 2em; }
li { margin: 0.1em 0; }
a { color: #1a6ebd; text-decoration: underline; }
table { margin: 1em 0; }
th, td { border: 1px solid #999999; padding: 0.2em 0.4em; text-align: left; }
th { text-align: center; }
center { text-align: center; }
figcaption { font-size: 0.9em; text-align: center; margin: 0.4em 0 1em 0; }
img { max-width: 100%; }
figure { margin: 1em 0; }
dt { font-weight: bold; }
dd { margin: 0 0 0.4em 2em; }
table { border-collapse: collapse; }
caption { text-align: center; }
h1, h2, h3, h4, h5, h6 { page-break-after: avoid; }
"#;

/// 标准书籍样式（中文书籍观感：首行缩进 2em、两端对齐、段间不空行）
pub const BOOK_CSS: &str = r#"
body { font-size: 16px; line-height: 1.5; text-align: justify; text-indent: 0; margin: 0; padding: 0; }
p { margin: 0; text-indent: 2em; text-align: justify; }
div, section, article, main, header, footer { margin: 0; text-indent: 0; }
h1, h2, h3, h4, h5, h6 { text-align: center; text-indent: 0; font-weight: bold; line-height: 1.3; margin: 1.2em 0 0.8em 0; }
h1 { font-size: 1.6em; }
h2 { font-size: 1.4em; }
h3 { font-size: 1.2em; }
/* h4-h6 逐级递减（KOReader/crengine 的层级梯次，避免四级以下大小相同） */
h4 { font-size: 1.1em; }
h5 { font-size: 1.0em; }
h6 { font-size: 0.92em; }
blockquote { margin: 1em 1.5em; text-indent: 0; }
ul, ol { margin: 0.5em 0 0.5em 1.5em; padding-left: 0; }
li { text-indent: 0; margin: 0.15em 0; }
a { color: #1a6ebd; text-decoration: none; }
pre { text-indent: 0; margin: 0.8em 0; font-family: monospace; font-size: 0.9em; white-space: pre; }
table { margin: 0.8em 0; }
th, td { border: 1px solid #999999; padding: 0.2em 0.4em; text-align: left; }
th { font-weight: bold; text-align: center; }
hr { margin: 1em 0; }
figcaption { font-size: 0.9em; text-align: center; margin: 0.3em 0 0.8em 0; }

/* ---- 以下为 KOReader 精致排版的关键还原点 ---- */
/* 标题不孤立在页尾：段后避免分页（KOReader 的 keep with next） */
h1, h2, h3, h4, h5, h6 { page-break-after: avoid; text-indent: 0; }
h1 { margin: 1.4em 0 0.9em 0; }
h2 { margin: 1.3em 0 0.8em 0; }
/* 图片：不超出正文宽度、水平居中（KOReader 的 img max-width: 100%） */
img { max-width: 100%; margin: 0.6em auto; text-indent: 0; }
figure { margin: 1em 0; text-align: center; text-indent: 0; }
figure img { margin: 0 auto; }
/* 引用块：段内不再叠加首行缩进（避免双重缩进） */
blockquote { margin: 0.9em 1.4em; padding-left: 0.6em; text-indent: 0; }
blockquote p { text-indent: 0; margin: 0.35em 0; }
/* 列表：悬挂缩进由排版引擎的 marker 处理，正文不再缩进 */
ul, ol { margin: 0.6em 0 0.6em 1.4em; padding-left: 0; text-indent: 0; }
li p { text-indent: 0; margin: 0.2em 0; }
/* 定义列表（KOReader 同样处理 dt/dd 缩进） */
dl { margin: 0.8em 0; text-indent: 0; }
dt { font-weight: bold; text-indent: 0; margin: 0.45em 0 0.15em 0; }
dd { margin: 0 0 0.45em 1.6em; text-indent: 0; }
/* 表格：合并边框、表内不缩进 */
table { margin: 0.9em 0; border-collapse: collapse; font-size: 0.95em; }
caption { text-align: center; font-size: 0.92em; text-indent: 0; margin-bottom: 0.4em; }
th, td { border: 1px solid #bbbbbb; padding: 0.25em 0.5em; text-indent: 0; }
/* 上下标/小字/行内代码：不继承首行缩进，行内不撑高行距 */
sup, sub { line-height: 1.15; text-indent: 0; }
small { font-size: 0.85em; }
code, kbd, samp { font-family: monospace; font-size: 0.92em; }
/* 分隔线：细线，上下留白（KOReader 的 hr 处理） */
hr { margin: 1.2em 0; border: 1px solid #bbbbbb; }
"#;

/// 多看样式基线（多看阅读器观感的中文排版）。
///
/// 与 [`BOOK_CSS`] 的差别：
/// - 正文首行缩进用 `text-indent: 2em` 表达，不依赖多看私有属性；
/// - 标题、段落、引用、诗歌（`verse`/`poem`）、目录、脚注分别独立成条；
/// - 行高 1.8、段距 0.7em，页边距克制（由排版层再叠加用户设置）；
/// - 图片居中不拉伸、链接低调（不用亮蓝色）。
pub const DUOKAN_CSS: &str = r#"
html { margin: 0; padding: 0; }
body { font-size: 16px; line-height: 1.8; text-align: justify; text-indent: 0; margin: 0; padding: 0; }

/* ---- 段落：首行缩进 2em，段间距 0.7em ---- */
p { margin: 0.7em 0; text-indent: 2em; text-align: justify; }
p.first, p.noindent, p.no-indent { text-indent: 0; }
div, section, article, main, header, footer, aside, nav { margin: 0; text-indent: 0; }
/* 标题后第一段顶格（多看习惯：标题下的首段不再缩进） */
h1 + p, h2 + p, h3 + p, h4 + p, h5 + p, h6 + p { text-indent: 0; }

/* ---- 标题：不缩进、居中、与后文至少两行同页 ---- */
h1, h2, h3, h4, h5, h6 {
    text-indent: 0;
    text-align: center;
    font-weight: bold;
    line-height: 1.45;
    margin: 1.2em 0 0.7em 0;
    page-break-after: avoid;
    page-break-inside: avoid;
}
h1 { font-size: 1.5em; }
h2 { font-size: 1.32em; }
h3 { font-size: 1.18em; }
h4 { font-size: 1.06em; }
h5 { font-size: 1.0em; }
h6 { font-size: 0.94em; }
hgroup { text-indent: 0; }

/* ---- 引用：左侧细线 + 略小字号，段内不再缩进 ---- */
blockquote {
    margin: 0.8em 1.2em;
    padding: 0.15em 0 0.15em 0.7em;
    border-left: 1px solid #d0d0d0;
    color: #444444;
    font-size: 0.96em;
    text-indent: 0;
}
blockquote p { text-indent: 0; margin: 0.3em 0; }

/* ---- 诗歌 / 韵文：居中偏左，保留换行，不缩进 ---- */
.verse, .poem, .poetry, div.verse, div.poem, p.verse, p.poem {
    text-indent: 0;
    text-align: left;
    margin: 0.35em 2em;
    line-height: 1.7;
}

/* ---- 列表：悬挂缩进交给排版层，正文不再缩进 ---- */
ul, ol { margin: 0.6em 0 0.6em 1.5em; padding-left: 0; text-indent: 0; }
li { text-indent: 0; margin: 0.2em 0; }
li p { text-indent: 0; margin: 0.15em 0; }
dl { margin: 0.8em 0; text-indent: 0; }
dt { font-weight: bold; text-indent: 0; margin: 0.45em 0 0.15em 0; }
dd { margin: 0 0 0.45em 1.6em; text-indent: 0; }

/* ---- 目录：层级清晰、不缩进、条目紧凑 ---- */
nav, .toc, .tocpage, ul.toc, ol.toc { text-indent: 0; margin: 0.8em 0; }
.toc li, nav li, ul.toc li, ol.toc li { text-indent: 0; margin: 0.28em 0; list-style: none; }
.toc a, nav a { color: #333333; text-decoration: none; }
.toc li ul, nav li ul { margin: 0.2em 0 0.2em 1.2em; }

/* ---- 脚注：页底脚注条与文内脚注标号 ---- */
.footnote, .footnotes, .duokan-footnote-content, .duokan-footnote-item {
    text-indent: 0;
    font-size: 0.88em;
    line-height: 1.55;
    color: #555555;
    margin: 0.3em 0;
}
.footnote p, .footnotes p, .duokan-footnote-content p { text-indent: 0; margin: 0.2em 0; }
sup.footnote-ref, a.footnote-ref, .duokan-footnote { font-size: 0.75em; vertical-align: super; line-height: 1.1; }

/* ---- 图片：居中、不拉伸、不超出页宽 ---- */
img { max-width: 100%; margin: 0.5em auto; text-indent: 0; }
figure { margin: 0.8em 0; text-align: center; text-indent: 0; }
figure img { margin: 0 auto; }
figcaption { font-size: 0.88em; text-align: center; color: #666666; text-indent: 0; margin: 0.25em 0 0.8em 0; }

/* ---- 表格 ---- */
table { margin: 0.8em 0; border-collapse: collapse; font-size: 0.94em; }
caption { text-align: center; font-size: 0.9em; text-indent: 0; margin-bottom: 0.4em; }
th, td { border: 1px solid #cccccc; padding: 0.22em 0.5em; text-indent: 0; }
th { font-weight: bold; text-align: center; }

/* ---- 行内元素与分隔线 ---- */
a { color: #4a4a4a; text-decoration: none; border-bottom: 1px solid #d5d5d5; }
hr { margin: 1.1em 0; border: 1px solid #dddddd; }
sup, sub { line-height: 1.15; text-indent: 0; }
small { font-size: 0.86em; }
code, kbd, samp { font-family: monospace; font-size: 0.9em; }
pre { text-indent: 0; margin: 0.7em 0; font-family: monospace; font-size: 0.9em; white-space: pre; }
"#;

/// 自定义 CSS 的默认内容（带说明，便于用户直接改）
pub const DEFAULT_CUSTOM_CSS: &str = r#"/* 自定义样式：仅在「自定义 CSS」模式下生效。
   它叠加在内置「标准 HTML 渲染样式」之上，可覆盖任意元素。
   例如下面这段就是常见的中文书籍排版： */
body { font-size: 16px; line-height: 1.6; text-align: justify; }
p { text-indent: 2em; margin: 0; }
h1, h2, h3 { text-align: center; text-indent: 0; }
a { color: #0b6bcb; text-decoration: underline; }
blockquote { margin: 1em 1.5em; color: #555555; }
pre, code { font-family: monospace; }
"#;

fn ua_sheet() -> Arc<Sheet> {
    static S: OnceLock<Arc<Sheet>> = OnceLock::new();
    S.get_or_init(|| Arc::new(parse_sheet(UA_CSS))).clone()
}

fn duokan_sheet() -> Arc<Sheet> {
    static S: OnceLock<Arc<Sheet>> = OnceLock::new();
    S.get_or_init(|| Arc::new(parse_sheet(DUOKAN_CSS))).clone()
}

fn book_sheet() -> Arc<Sheet> {
    static S: OnceLock<Arc<Sheet>> = OnceLock::new();
    S.get_or_init(|| Arc::new(parse_sheet(BOOK_CSS))).clone()
}

// ------------------------------------------------------------------ 解析器

/// 样式表所属的「渲染档案」：决定 Kindle 私有 `@media` 分支怎么取舍。
///
/// Kindle 书的样式表里常见 `@media amzn-kf8 { ... }` / `@media amzn-mobi { ... }`，
/// 两者描述的是**同一本书在两套排版引擎下的不同外观**，混在一起用会互相覆盖，
/// 所以必须按书的真实格式二选一，不能像普通屏幕样式那样全量生效。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum MediaProfile {
    /// 通用（EPUB / TXT / 用户自定义 CSS）：Kindle 私有分支一律忽略
    #[default]
    Screen,
    /// KF8（AZW3）排版引擎：`amzn-kf8` 生效，`amzn-mobi` 丢弃
    KindleKf8,
    /// Mobi7 排版引擎：`amzn-mobi` 生效，`amzn-kf8` 丢弃
    KindleMobi,
}

impl MediaProfile {
    /// 把书里读到的格式描述映射成档案（未知格式按通用处理）
    pub fn for_format(format: &str) -> MediaProfile {
        match format {
            "azw3" | "kf8" => MediaProfile::KindleKf8,
            "mobi" => MediaProfile::KindleMobi,
            _ => MediaProfile::Screen,
        }
    }
}

/// 解析一张样式表（通用档案）
pub fn parse_sheet(src: &str) -> Sheet {
    parse_sheet_for(src, MediaProfile::Screen)
}

/// 按指定渲染档案解析样式表。
///
/// 除了 `@media` 取舍不同，其余解析与 [`parse_sheet`] 完全一致，
/// 因此同一份 Kindle CSS 可以在 KF8 / Mobi7 两条路径下得到两套互不干扰的规则集。
pub fn parse_sheet_for(src: &str, profile: MediaProfile) -> Sheet {
    let mut sheet = Sheet::default();
    let chars: Vec<char> = src.chars().collect();
    parse_rules(&chars, 0, chars.len(), &mut sheet, 0, profile);
    sheet.rebuild_index();
    sheet
}

fn parse_rules(
    chars: &[char],
    from: usize,
    to: usize,
    sheet: &mut Sheet,
    depth: usize,
    profile: MediaProfile,
) {
    let mut i = from;
    let mut order = sheet.rules.len() as u32;
    while i < to {
        skip_ws_comments(chars, &mut i, to);
        if i >= to {
            break;
        }
        if depth > 6 {
            break;
        }
        let start = i;
        let mut j = i;
        let mut brace = false;
        while j < to {
            let c = chars[j];
            if c == '{' {
                brace = true;
                break;
            }
            if c == ';' || c == '}' {
                break;
            }
            j += 1;
        }
        if j >= to {
            break;
        }
        let head: String = chars[start..j].iter().collect::<String>().trim().to_string();
        if !brace {
            // `@import ...;` 或无块声明：直接跳过
            i = j + 1;
            continue;
        }
        let (body, next) = read_block(chars, j, to);
        i = next;
        if head.starts_with('@') {
            let lower = head.to_lowercase();
            if lower.starts_with("@media") {
                if media_ok(&lower, profile) {
                    let body_chars: Vec<char> = body.chars().collect();
                    parse_rules(&body_chars, 0, body_chars.len(), sheet, depth + 1, profile);
                }
            }
            continue;
        }
        if head.is_empty() {
            continue;
        }
        let (decls, imp) = parse_decls(&body);
        if decls.is_empty() && imp.is_empty() {
            continue;
        }
        for sel_text in split_top(&head, ',') {
            if let Some(sel) = parse_selector(&sel_text) {
                sheet.rules.push(Rule {
                    spec: sel.spec,
                    sel,
                    order,
                    decls: decls.clone(),
                    imp: imp.clone(),
                });
                order = order.wrapping_add(1);
            }
        }
    }
}

/// `@media` 取舍：屏幕样式与通用样式生效，纯打印样式忽略；
/// Kindle 私有分支（`amzn-kf8` / `amzn-mobi`）只对对应档案生效，绝不混用。
fn media_ok(head: &str, profile: MediaProfile) -> bool {
    let kf8 = head.contains("amzn-kf8");
    let mobi = head.contains("amzn-mobi");
    if kf8 || mobi {
        // `@media amzn-mobi, amzn-kf8` 会把两套分支写在一起，任一匹配即可
        return (kf8 && profile == MediaProfile::KindleKf8)
            || (mobi && profile == MediaProfile::KindleMobi);
    }
    let has_print = head.contains("print");
    if !has_print {
        return true;
    }
    head.contains("screen") || head.contains("all")
}

fn read_block(chars: &[char], brace: usize, to: usize) -> (String, usize) {
    let mut depth = 0usize;
    let mut i = brace;
    let mut out = String::new();
    while i < to {
        let c = chars[i];
        if c == '{' {
            depth += 1;
            if depth == 1 {
                i += 1;
                continue;
            }
        } else if c == '}' {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return (out, i + 1);
            }
        }
        out.push(c);
        i += 1;
    }
    (out, to)
}

fn skip_ws_comments(chars: &[char], i: &mut usize, to: usize) {
    loop {
        while *i < to && chars[*i].is_whitespace() {
            *i += 1;
        }
        if *i + 1 < to && chars[*i] == '/' && chars[*i + 1] == '*' {
            *i += 2;
            while *i + 1 < to && !(chars[*i] == '*' && chars[*i + 1] == '/') {
                *i += 1;
            }
            *i = (*i + 2).min(to);
            continue;
        }
        break;
    }
}

fn strip_comments(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '/' && i + 1 < chars.len() && chars[i + 1] == '*' {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i = (i + 2).min(chars.len());
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// 按分隔符切分，忽略括号与引号内部的字符
fn split_top(text: &str, sep: char) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    for c in text.chars() {
        if let Some(q) = quote {
            cur.push(c);
            if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '"' | '\'' => {
                quote = Some(c);
                cur.push(c);
            }
            '(' | '[' => {
                depth += 1;
                cur.push(c);
            }
            ')' | ']' => {
                depth -= 1;
                cur.push(c);
            }
            _ if c == sep && depth <= 0 => {
                out.push(cur.trim().to_string());
                cur.clear();
            }
            _ => cur.push(c),
        }
    }
    out.push(cur.trim().to_string());
    out.retain(|s| !s.is_empty());
    out
}

fn parse_decls(body: &str) -> (Decls, Decls) {
    let clean = strip_comments(body);
    let mut normal = Decls::default();
    let mut imp = Decls::default();
    for part in split_top(&clean, ';') {
        let Some((p, v)) = part.split_once(':') else {
            continue;
        };
        let prop = p.trim().to_lowercase();
        if prop.is_empty() {
            continue;
        }
        let mut val = v.trim().to_string();
        let lower = val.to_lowercase();
        let important = lower.contains("!important");
        if important {
            if let Some(pos) = lower.find("!important") {
                val.truncate(pos);
            }
            val = val.trim().to_string();
        }
        if important {
            declare(&mut imp, &prop, &val);
        } else {
            declare(&mut normal, &prop, &val);
        }
    }
    (normal, imp)
}

fn declare(d: &mut Decls, prop: &str, val: &str) {
    let low = val.to_lowercase();
    match prop {
        "font-size" => {
            if let Some(l) = parse_len(val) {
                d.font_size = Some(l);
            } else if let Some(px) = keyword_size(&low) {
                d.font_size = Some(Len::new(px, Unit::Px));
            }
        }
        "font-weight" => {
            let w = if low.contains("bold") && !low.contains("lighter") {
                700
            } else if low.contains("normal") || low.contains("lighter") {
                400
            } else {
                low.parse::<i32>().unwrap_or(400)
            };
            d.font_weight = Some(w);
        }
        "font-style" => {
            d.italic = Some(low.contains("italic") || low.contains("oblique"));
        }
        "font-family" => {
            let f = if low.contains("mono") || low.contains("courier") || low.contains("consol") {
                3
            } else if low.contains("sans") {
                2
            } else if low.contains("serif") || low.contains("song") || low.contains("ming") {
                1
            } else {
                2
            };
            d.family = Some(f);
        }
        "color" => {
            if let Some(c) = parse_color(val) {
                d.color = Some(c);
            }
        }
        "background" | "background-color" => {
            // background 可能是简写（含 url()/repeat/position），退化为逐个 token 找颜色
            let c = parse_color(val).or_else(|| {
                val.split_whitespace()
                    .filter(|t| t.starts_with('#') || t.to_ascii_lowercase().starts_with("rgb"))
                    .find_map(parse_color)
            });
            if let Some(c) = c {
                d.background = Some(c);
            }
        }
        "text-align" => {
            d.align = Some(if low.starts_with("center") {
                ALIGN_CENTER
            } else if low.starts_with("right") || low.starts_with("end") {
                ALIGN_RIGHT
            } else if low.starts_with("justify") {
                ALIGN_JUSTIFY
            } else {
                ALIGN_LEFT
            });
        }
        "text-indent" => {
            if low.contains("hanging") {
                if let Some(l) = parse_len(val.split_whitespace().last().unwrap_or(val)) {
                    d.indent = Some(Len::new(-l.px(BASE_PX), l.unit));
                }
            } else if let Some(l) = parse_len(val) {
                d.indent = Some(l);
            }
        }
        "line-height" => {
            if let Some(l) = parse_len(val) {
                d.line_height = Some(l);
            } else if low == "normal" {
                d.line_height = Some(Len::new(1.3, Unit::Num));
            }
        }
        "margin" => {
            // CSS 简写：1 值全同 / 2 值上下·左右 / 3 值上·左右·下 / 4 值上·右·下·左
            if let Some(list) = len_list(val) {
                if !list.is_empty() {
                    let top = list[0];
                    let right = *list.get(1).unwrap_or(&top);
                    let bottom = *list.get(2).unwrap_or(&top);
                    let left = *list.get(3).unwrap_or(&right);
                    d.margin_top = Some(top);
                    d.margin_bottom = Some(bottom);
                    d.margin_left = Some(left);
                    d.margin_right = Some(right);
                }
            }
        }
        "margin-right" => {
            // 右外边距：`body { margin: 0 0.6em }` 的窄版心靠它还原
            if let Some(l) = parse_len(val) {
                d.margin_right = Some(l);
            }
        }
        "margin-top" => {
            if let Some(l) = parse_len(val) {
                d.margin_top = Some(l);
            }
        }
        "margin-bottom" => {
            if let Some(l) = parse_len(val) {
                d.margin_bottom = Some(l);
            }
        }
        "margin-left" => {
            if let Some(l) = parse_len(val) {
                d.margin_left = Some(l);
            }
        }
        "padding" => {
            // CSS 简写：1 值全同 / 2 值上下·左右 / 3 值上·左右·下 / 4 值上·右·下·左
            if let Some(list) = len_list(val) {
                if !list.is_empty() {
                    let top = list[0];
                    let right = *list.get(1).unwrap_or(&top);
                    let bottom = *list.get(2).unwrap_or(&top);
                    let left = *list.get(3).unwrap_or(&right);
                    d.padding_top = Some(top);
                    d.padding_right = Some(right);
                    d.padding_bottom = Some(bottom);
                    d.padding_left = Some(left);
                }
            }
        }
        "padding-left" => {
            if let Some(l) = parse_len(val) {
                d.padding_left = Some(l);
            }
        }
        "padding-top" => {
            if let Some(l) = parse_len(val) {
                d.padding_top = Some(l);
            }
        }
        "padding-right" => {
            if let Some(l) = parse_len(val) {
                d.padding_right = Some(l);
            }
        }
        "padding-bottom" => {
            if let Some(l) = parse_len(val) {
                d.padding_bottom = Some(l);
            }
        }
        "display" => {
            d.display_none = Some(low.starts_with("none"));
            // `span.miss` 一类行内标签用 display:block 变成独立块（否则虚线框丢失）
            d.display_block = Some(low.trim() == "block" || low.trim() == "list-item");
        }
        "visibility" => {
            if low.starts_with("hidden") {
                d.display_none = Some(true);
            }
        }
        "text-decoration" | "text-decoration-line" => {
            if low.contains("none") {
                d.decoration_none = Some(true);
            } else {
                d.underline = Some(low.contains("underline"));
                if low.contains("line-through") {
                    d.strike = Some(true);
                }
            }
        }
        "vertical-align" => {
            d.valign = Some(if low.contains("super") {
                1
            } else if low.contains("sub") {
                -1
            } else {
                0
            });
        }
        "letter-spacing" => {
            if let Some(l) = parse_len(val) {
                d.letter_spacing = Some(l);
            }
        }
        "white-space" => {
            d.pre = Some(low.contains("pre"));
        }
        "font" => {
            // font 简写：font: [style] [weight] size[/line-height] family
            for token in val.split_whitespace() {
                let t = token.trim();
                if let Some((size, lh)) = t.split_once('/') {
                    if let Some(l) = parse_len(size) {
                        d.font_size = Some(l);
                    }
                    if let Some(l) = parse_len(lh) {
                        d.line_height = Some(l);
                    }
                } else if let Some(l) = parse_len(t) {
                    // 裸数字（如 1.6）不当作字号，避免把 line-height 误判成字号
                    if !matches!(l.unit, Unit::Num) {
                        d.font_size = Some(l);
                    }
                }
            }
            if low.contains("bold") && !low.contains("lighter") {
                d.font_weight = Some(700);
            }
            if low.contains("italic") || low.contains("oblique") {
                d.italic = Some(true);
            }
            if low.contains("mono") || low.contains("courier") || low.contains("consol") {
                d.family = Some(3);
            } else if low.contains("sans") {
                d.family = Some(2);
            } else if low.contains("serif") || low.contains("song") || low.contains("ming") {
                d.family = Some(1);
            }
        }
        "page-break-after" | "break-after" => {
            // 标题「段后避免分页」：避免标题孤零零留在页尾、正文翻到下一页
            d.keep_next = Some(low.contains("avoid"));
        }
        "page-break-before" | "break-before" => {
            // 段前强制分页（Kindle KF8 排版里卷首/篇首大量使用）；
            // `avoid` 只表示「尽量别在这里分页」，本引擎不做垂直均衡，忽略即可
            let v = low.trim();
            d.break_before = Some(
                v.contains("always") || v.contains("page") || v.contains("left")
                    || v.contains("right") || v.contains("recto") || v.contains("verso"),
            );
        }
        "page-break-inside" | "break-inside" => {
            // 本引擎按行分页，块内不断页无法保证，识别后忽略（保持与原书一致的行数）
        }
        "width" | "max-width" | "min-width" => {
            // 百分比 → 图片百分比宽度；em/px → 固定盒宽（头像 1.7em 之类）
            if let Some(p) = val.trim().strip_suffix('%') {
                if let Ok(v) = p.trim().parse::<f32>() {
                    if v.is_finite() && v > 0.0 {
                        d.width_pct = Some(v.clamp(1.0, 100.0));
                    }
                }
            } else if let Some(l) = parse_len(val) {
                let em = l.em(BASE_PX);
                if em.is_finite() && em > 0.0 {
                    d.width_em = Some(em);
                }
            }
        }
        "height" | "max-height" | "min-height" => {
            // 百分比高度（`img { max-height: 100% }`）相对「容器的高度」解析，
            // 而流式排版里容器高度不确定，CSS 规范里应视为 none。
            // 旧实现按 Len::em 的 Pct 分支折成 `v/100` em，100% 变成 1.0em 固定高度，
            // 结果正文插图被当成 1em 小图标：html.rs 的头像判定
            // （w_em<=4 && h_em.is_some）命中，插图全部吸进图注行内的 lead_img 路径，
            // 整本书的医学插图缩成贴在图注行首的小缩略图。
            if let Some(l) = parse_len(val) {
                if matches!(l.unit, Unit::Pct) {
                    // 百分比高度不可解析：忽略，保持高度自适应
                } else {
                    let em = l.em(BASE_PX);
                    if em.is_finite() && em > 0.0 {
                        d.height_em = Some(em);
                    }
                }
            }
        }
        "border" | "border-style" | "border-width" => {
            // 简写：一次性写入四条边（论坛帖子框、封面信息框）
            let edge = parse_edge(val);
            d.border_top = Some(edge);
            d.border_right = Some(edge);
            d.border_bottom = Some(edge);
            d.border_left = Some(edge);
            d.border = Some(edge.visible());
        }
        "border-top" => {
            let e = parse_edge(val);
            d.border_top = Some(e);
            d.border = Some(e.visible());
        }
        "border-right" => {
            let e = parse_edge(val);
            d.border_right = Some(e);
            d.border = Some(e.visible());
        }
        "border-bottom" => {
            let e = parse_edge(val);
            d.border_bottom = Some(e);
            d.border = Some(e.visible());
        }
        "border-left" => {
            let e = parse_edge(val);
            d.border_left = Some(e);
            d.border = Some(e.visible());
        }
        "border-top-style" | "border-top-width" | "border-top-color" => {
            d.border_top = Some(merge_edge(d.border_top, prop, val));
        }
        "border-bottom-style" | "border-bottom-width" | "border-bottom-color" => {
            d.border_bottom = Some(merge_edge(d.border_bottom, prop, val));
        }
        "border-left-style" | "border-left-width" | "border-left-color" => {
            d.border_left = Some(merge_edge(d.border_left, prop, val));
        }
        "border-right-style" | "border-right-width" | "border-right-color" => {
            d.border_right = Some(merge_edge(d.border_right, prop, val));
        }
        "border-color" => {
            if let Some(c) = parse_color(val) {
                for e in [
                    d.border_top.as_mut(),
                    d.border_right.as_mut(),
                    d.border_bottom.as_mut(),
                    d.border_left.as_mut(),
                ]
                .into_iter()
                .flatten()
                {
                    e.color = Some(c);
                }
            }
        }
        "border-radius" => {
            // 只取第一个分量；50% 按「足够大的圆角」处理，头像即为圆形
            if let Some(first) = val.split(['/', ' ']).find(|s| !s.trim().is_empty()) {
                let f = first.trim();
                if let Some(p) = f.strip_suffix('%') {
                    if let Ok(v) = p.trim().parse::<f32>() {
                        d.radius = Some(if v >= 50.0 { 999.0 } else { 20.0 });
                    }
                } else if let Some(l) = parse_len(f) {
                    let px = l.px(BASE_PX);
                    if px.is_finite() && px >= 0.0 {
                        d.radius = Some(px);
                    }
                }
            }
        }
        _ => {}
    }
}

fn parse_edge(v: &str) -> BorderEdge {
    let low = v.to_ascii_lowercase();
    if low.contains("none") || low.contains("hidden") || low.trim() == "0" {
        return BorderEdge::NONE;
    }
    if low.trim() == "0px" || low.trim() == "0em" {
        return BorderEdge::NONE;
    }
    let line = if low.contains("dotted") {
        BorderLine::Dotted
    } else if low.contains("dashed") {
        BorderLine::Dashed
    } else {
        BorderLine::Solid
    };
    let mut width = None;
    let mut color = None;
    for tok in v.split_whitespace() {
        let t = tok.trim();
        if t.is_empty() {
            continue;
        }
        if let Some(c) = parse_color(t) {
            color = Some(c);
            continue;
        }
        if let Some(l) = parse_len(t) {
            let px = l.px(BASE_PX);
            if px.is_finite() {
                width = Some(px.max(0.0));
            }
        }
    }
    BorderEdge {
        width: width.unwrap_or(1.0),
        color,
        line,
    }
}

/// 合并 `border-top-style` 之类的单属性（保留已有的宽/色，仅替换对应分量）。
fn merge_edge(prev: Option<BorderEdge>, prop: &str, val: &str) -> BorderEdge {
    let mut e = prev.unwrap_or(BorderEdge {
        width: 1.0,
        color: None,
        line: BorderLine::Solid,
    });
    let low = val.to_ascii_lowercase();
    if prop.ends_with("-style") {
        e.line = if low.contains("none") || low.contains("hidden") {
            e.width = 0.0;
            BorderLine::Solid
        } else if low.contains("dotted") {
            BorderLine::Dotted
        } else if low.contains("dashed") {
            BorderLine::Dashed
        } else {
            BorderLine::Solid
        };
        if low.contains("none") || low.contains("hidden") {
            return BorderEdge::NONE;
        }
    } else if prop.ends_with("-width") {
        if let Some(l) = parse_len(val) {
            let px = l.px(BASE_PX);
            if px.is_finite() {
                e.width = px.max(0.0);
            }
        }
    } else if prop.ends_with("-color")
        && let Some(c) = parse_color(val)
    {
        e.color = Some(c);
    }
    e
}

fn keyword_size(v: &str) -> Option<f32> {
    let px = match v.trim().to_ascii_lowercase().as_str() {
        "xx-small" => 9.0,
        "x-small" => 10.0,
        "small" => 13.0,
        "medium" => BASE_PX,
        "large" => 18.0,
        "x-large" => 24.0,
        "xx-large" => 32.0,
        _ => return None,
    };
    Some(px)
}

fn parse_len(v: &str) -> Option<Len> {
    let t = v.trim().trim_end_matches([';', ',']);
    if t.is_empty() || t.eq_ignore_ascii_case("auto") || t.eq_ignore_ascii_case("inherit") {
        return None;
    }
    let lower = t.to_lowercase();
    let (num_str, unit) = if let Some(s) = lower.strip_suffix("px") {
        (s, Unit::Px)
    } else if let Some(s) = lower.strip_suffix("pt") {
        (s, Unit::Pt)
    } else if let Some(s) = lower.strip_suffix("rem") {
        (s, Unit::Rem)
    } else if let Some(s) = lower.strip_suffix("em") {
        (s, Unit::Em)
    } else if let Some(s) = lower.strip_suffix('%') {
        (s, Unit::Pct)
    } else if let Some(s) = lower.strip_suffix("ch") {
        (s, Unit::Em)
    } else if let Some(s) = lower.strip_suffix("ex") {
        (s, Unit::Em)
    } else {
        (lower.as_str(), Unit::Num)
    };
    let n: f32 = num_str.trim().parse().ok()?;
    if !n.is_finite() {
        return None;
    }
    Some(Len::new(n, unit))
}

fn len_list(v: &str) -> Option<Vec<Len>> {
    let mut out = Vec::new();
    for tok in v.split_whitespace() {
        if tok.eq_ignore_ascii_case("auto") {
            out.push(Len::new(0.0, Unit::Px));
            continue;
        }
        match parse_len(tok) {
            Some(l) => out.push(l),
            None => return None,
        }
        if out.len() >= 4 {
            break;
        }
    }
    if out.is_empty() { None } else { Some(out) }
}

pub fn parse_color(v: &str) -> Option<Color32> {
    let t = v.trim().trim_end_matches([';', ',']);
    let low = t.to_lowercase();
    if low == "transparent" || low == "inherit" || low == "currentcolor" {
        return None;
    }
    if let Some(hex) = low.strip_prefix('#') {
        let h: Vec<char> = hex.chars().collect();
        let parse = |s: &str| u8::from_str_radix(s, 16).ok();
        return match h.len() {
            3 => {
                let r = parse(&h[0].to_string().repeat(2))?;
                let g = parse(&h[1].to_string().repeat(2))?;
                let b = parse(&h[2].to_string().repeat(2))?;
                Some(Color32::from_rgb(r, g, b))
            }
            4 => {
                let r = parse(&h[0].to_string().repeat(2))?;
                let g = parse(&h[1].to_string().repeat(2))?;
                let b = parse(&h[2].to_string().repeat(2))?;
                Some(Color32::from_rgb(r, g, b))
            }
            6 | 8 => {
                let r = parse(&hex[0..2])?;
                let g = parse(&hex[2..4])?;
                let b = parse(&hex[4..6])?;
                Some(Color32::from_rgb(r, g, b))
            }
            _ => None,
        };
    }
    if low.starts_with("rgb") {
        let inner = low
            .trim_start_matches("rgba")
            .trim_start_matches("rgb")
            .trim_start_matches('(')
            .trim_end_matches(')');
        let nums: Vec<f32> = inner
            .split([',', ' ', '/'])
            .filter(|s| !s.trim().is_empty())
            .filter_map(|s| s.trim().parse::<f32>().ok())
            .collect();
        if nums.len() >= 3 {
            return Some(Color32::from_rgb(
                nums[0].clamp(0.0, 255.0) as u8,
                nums[1].clamp(0.0, 255.0) as u8,
                nums[2].clamp(0.0, 255.0) as u8,
            ));
        }
        return None;
    }
    let rgba = match low.as_str() {
        "black" => (0, 0, 0),
        "white" => (255, 255, 255),
        "silver" => (192, 192, 192),
        "gray" | "grey" => (128, 128, 128),
        "darkgray" | "darkgrey" => (64, 64, 64),
        "lightgray" | "lightgrey" => (211, 211, 211),
        "red" => (200, 30, 30),
        "maroon" => (128, 0, 0),
        "orange" => (230, 130, 20),
        "yellow" => (220, 200, 40),
        "olive" => (128, 128, 0),
        "lime" => (60, 180, 60),
        "green" => (20, 120, 40),
        "teal" => (0, 128, 128),
        "aqua" | "cyan" => (0, 200, 200),
        "blue" => (30, 60, 190),
        "navy" => (0, 0, 128),
        "purple" => (128, 0, 128),
        "fuchsia" | "magenta" => (200, 0, 180),
        "brown" => (140, 80, 40),
        "pink" => (230, 150, 170),
        _ => return None,
    };
    Some(Color32::from_rgb(rgba.0, rgba.1, rgba.2))
}

fn parse_selector(text: &str) -> Option<Selector> {
    let t = text.trim().to_string();
    if t.is_empty() {
        return None;
    }
    let t = t.replace('>', " > ").replace('+', " + ").replace('~', " ~ ");
    let mut parts: Vec<(Comb, Compound)> = Vec::new();
    let mut comb = Comb::Desc;
    for tok in t.split_whitespace() {
        match tok {
            ">" => {
                comb = Comb::Child;
                continue;
            }
            "+" | "~" => {
                comb = Comb::Sibling;
                continue;
            }
            _ => {}
        }
        let comp = parse_compound(tok)?;
        parts.push((comb, comp));
        comb = Comb::Desc;
    }
    if parts.is_empty() {
        return None;
    }
    let spec = parts.iter().map(|(_, c)| c.specificity()).sum::<u32>()
        + (parts.len() as u32).saturating_sub(1) * 1000;
    Some(Selector { parts, spec })
}

fn parse_compound(tok: &str) -> Option<Compound> {
    let chars: Vec<char> = tok.chars().collect();
    if chars.is_empty() {
        return None;
    }
    let mut c = Compound::default();
    let mut i = 0usize;
    if chars[0] == '*' {
        c.simples.push(Simple::Universal);
        i = 1;
    } else if !matches!(chars[0], '.' | '#' | '[' | ':') {
        let mut name = String::new();
        while i < chars.len() && !matches!(chars[i], '.' | '#' | '[' | ':') {
            name.push(chars[i]);
            i += 1;
        }
        if name.is_empty() {
            return None;
        }
        c.simples.push(Simple::Tag(name.to_lowercase()));
    }
    while i < chars.len() {
        match chars[i] {
            '.' => {
                i += 1;
                let mut s = String::new();
                while i < chars.len() && !matches!(chars[i], '.' | '#' | '[' | ':') {
                    s.push(chars[i]);
                    i += 1;
                }
                if s.is_empty() {
                    return None;
                }
                c.simples.push(Simple::Class(s));
            }
            '#' => {
                i += 1;
                let mut s = String::new();
                while i < chars.len() && !matches!(chars[i], '.' | '#' | '[' | ':') {
                    s.push(chars[i]);
                    i += 1;
                }
                if s.is_empty() {
                    return None;
                }
                c.simples.push(Simple::Id(s));
            }
            '[' => {
                i += 1;
                let mut s = String::new();
                while i < chars.len() && chars[i] != ']' {
                    s.push(chars[i]);
                    i += 1;
                }
                i += 1;
                let (k, v) = match s.split_once('=') {
                    Some((k, v)) => (
                        k.trim().to_lowercase(),
                        Some(v.trim().trim_matches(['"', '\'']).to_string()),
                    ),
                    None => (s.trim().to_lowercase(), None),
                };
                if k.is_empty() {
                    return None;
                }
                c.simples.push(Simple::Attr(k, v));
            }
            ':' => {
                i += 1;
                if i < chars.len() && chars[i] == ':' {
                    // 伪元素（::before/::first-line）内容无法排版，整条选择器作废
                    return None;
                }
                let mut s = String::new();
                while i < chars.len() && !matches!(chars[i], '.' | '#' | '[' | ':') {
                    s.push(chars[i]);
                    i += 1;
                }
                let s = s.to_lowercase();
                if s == "first-child" {
                    c.pseudos.push(Pseudo::FirstChild);
                } else if s == "last-child" {
                    c.pseudos.push(Pseudo::LastChild);
                } else if s == "only-child" {
                    c.pseudos.push(Pseudo::OnlyChild);
                } else if s == "link" {
                    c.pseudos.push(Pseudo::Link);
                } else if let Some(rest) = s.strip_prefix("nth-child(") {
                    let n = rest.trim_end_matches(')');
                    if let Ok(n) = n.trim().parse::<usize>() {
                        c.pseudos.push(Pseudo::NthChild(n));
                    } else {
                        c.pseudos.push(Pseudo::Never);
                    }
                } else if let Some(rest) = s.strip_prefix("nth-last-child(") {
                    let n = rest.trim_end_matches(')');
                    if let Ok(n) = n.trim().parse::<usize>() {
                        c.pseudos.push(Pseudo::NthLastChild(n));
                    } else {
                        c.pseudos.push(Pseudo::Never);
                    }
                } else {
                    c.pseudos.push(Pseudo::Never);
                }
            }
            _ => {
                i += 1;
            }
        }
    }
    Some(c)
}

/// 从 CSS 文本里提取 `@font-face` 声明
pub fn parse_font_faces(src: &str) -> Vec<FontFace> {
    let chars: Vec<char> = src.chars().collect();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        skip_ws_comments(&chars, &mut i, chars.len());
        if i >= chars.len() {
            break;
        }
        let start = i;
        let mut j = i;
        while j < chars.len() && chars[j] != '{' && chars[j] != ';' {
            j += 1;
        }
        if j >= chars.len() {
            break;
        }
        if chars[j] == ';' {
            i = j + 1;
            continue;
        }
        let head: String = chars[start..j].iter().collect::<String>().trim().to_lowercase();
        let (body, next) = read_block(&chars, j, chars.len());
        i = next;
        if !head.starts_with("@font-face") {
            continue;
        }
        let clean = strip_comments(&body);
        let mut family = String::new();
        let mut url = String::new();
        for part in split_top(&clean, ';') {
            let Some((p, v)) = part.split_once(':') else {
                continue;
            };
            let p = p.trim().to_lowercase();
            let v = v.trim();
            if p == "font-family" {
                family = v.trim_matches(['"', '\'']).to_string();
            } else if p == "src" {
                if let Some(u) = extract_url(v) {
                    url = u;
                }
            }
        }
        if !family.is_empty() && !url.is_empty() {
            out.push(FontFace { family, src: url });
        }
    }
    out
}

fn extract_url(v: &str) -> Option<String> {
    let low = v.to_lowercase();
    let start = low.find("url(")? + 4;
    let rest = &v[start..];
    let end = rest.find(')')?;
    let u = rest[..end].trim().trim_matches(['"', '\'']).to_string();
    if u.is_empty() || u.starts_with("data:") {
        return None;
    }
    Some(u)
}

#[cfg(test)]
mod tests {
    #[test]
    fn mode_all_order_matches_labels() {
        use super::Mode;
        let all = Mode::all();
        assert_eq!(all.len(), 5);
        assert_eq!(all[0], Mode::Book);
        assert_eq!(all[1], Mode::Duokan);
        assert_eq!(all[2].label(), "标准书籍样式");
        assert_eq!(all[3].label(), "标准 HTML 样式");
        assert_eq!(all[4].label(), "自定义 CSS");
        // 持久化值必须与枚举值一致，且能被 from_index 还原
        for m in all {
            assert_eq!(Mode::from_index(m as usize), m);
        }
    }

    use super::*;

    fn elem(tag: &str, class: &str) -> Elem {
        Elem {
            tag: tag.to_string(),
            classes: if class.is_empty() {
                Vec::new()
            } else {
                class.split_whitespace().map(|s| s.to_string()).collect()
            },
            index: 0,
            rev_index: 0,
            first: true,
            last: true,
            ..Default::default()
        }
    }

    fn style_of(css: &str, chain: &[Elem]) -> Style {
        let sheet = Arc::new(parse_sheet(css));
        let eng = Engine {
            sheets: vec![sheet],
            mode: Mode::Custom,
        };
        let mut st = Style::default();
        eng.apply(chain, &mut st);
        st
    }

    #[test]
    fn cascade_specificity_and_important() {
        let css = "p { color: #ff0000 } .note { color: #00ff00 } #x { color: #0000ff } p { color: #123456 !important }";
        let mut e = elem("p", "note");
        e.id = Some("x".to_string());
        let st = style_of(css, &[e]);
        // !important 压过 id 选择器
        assert_eq!(st.color, Some(Color32::from_rgb(0x12, 0x34, 0x56)));
    }

    #[test]
    fn specific_id_beats_class() {
        let css = "p { color: #ff0000 } .note { color: #00ff00 } #x { color: #0000bb }";
        let mut e = elem("p", "note");
        e.id = Some("x".to_string());
        let st = style_of(css, &[e]);
        assert_eq!(st.color, Some(Color32::from_rgb(0, 0, 0xbb)));
    }

    #[test]
    fn descendant_and_child() {
        let css = "div p { text-indent: 0 } body > p { text-indent: 1em }";
        let body = elem("body", "");
        let div = elem("div", "");
        let mut p = elem("p", "");
        p.first = false;
        let s1 = style_of(css, &[body.clone(), div.clone(), p.clone()]);
        assert!((s1.indent_em - 0.0).abs() < 0.01);
        let s2 = style_of(css, &[body, p]);
        assert!((s2.indent_em - 1.0).abs() < 0.01);
    }

    #[test]
    fn units_and_margin_shorthand() {
        let css = "p { font-size: 150% ; margin: 1em 0 2em ; text-indent: 24px }";
        let st = style_of(css, &[elem("p", "")]);
        assert!((st.font_px - 24.0).abs() < 0.01);
        assert!((st.margin_top_em - 1.0).abs() < 0.01);
        assert!((st.margin_bottom_em - 2.0).abs() < 0.01);
        assert!((st.indent_em - 1.5).abs() < 0.01);
    }

    #[test]
    fn media_and_font_face() {
        let css = "@media print { p { color: #ff0000 } } @media screen { p { color: #00ff00 } } @font-face { font-family: \"Song\"; src: url('../Fonts/song.ttf'); }";
        let st = style_of(css, &[elem("p", "")]);
        assert_eq!(st.color, Some(Color32::from_rgb(0, 0xff, 0)));
        let faces = parse_font_faces(css);
        assert_eq!(faces.len(), 1);
        assert_eq!(faces[0].family, "Song");
        assert_eq!(faces[0].src, "../Fonts/song.ttf");
    }

    #[test]
    fn malformed_css_never_panics() {
        for bad in [
            "",
            "}}}",
            "p {",
            "@media {",
            "p { color: }",
            ":::: {}",
            ".a { color: #zzzzzz }",
            "p { margin: 1px 2px 3px 4px 5px }",
            "@font-face { family: x }",
            "[=] {}",
            "p{color:#fff",
        ] {
            let _ = parse_sheet(bad);
            let _ = parse_font_faces(bad);
        }
    }

    #[test]
    fn inheritance_keeps_font_but_resets_margin() {
        let css = ".lead { font-weight: bold; color: #ff0000 } p { margin: 2em 0 }";
        let sheet = Arc::new(parse_sheet(css));
        let eng = Engine {
            sheets: vec![sheet],
            mode: Mode::Custom,
        };
        let mut parent = Style::default();
        eng.apply(&[elem("p", "lead")], &mut parent);
        let mut child = Style::inherit(&parent);
        eng.apply(&[elem("span", "")], &mut child);
        assert!(child.bold && parent.bold);
        assert_eq!(child.color, parent.color);
        assert_eq!(child.margin_top_em, 0.0);
    }
}
