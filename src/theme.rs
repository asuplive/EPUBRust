//! 主题：5 套成套配色，覆盖正文 / 背景 / 标题 / 选中色，切换即时生效并持久化。

use egui::{Color32, Context, Style, Visuals};

use crate::pagination::Colors;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Theme {
    pub name: &'static str,
    pub bg: Color32,
    pub fg: Color32,
    pub heading: Color32,
    pub quote: Color32,
    pub muted: Color32,
    pub accent: Color32,
    pub selection: Color32,
    pub panel: Color32,
    pub border: Color32,
    pub dark: bool,
}

const fn rgb(r: u8, g: u8, b: u8) -> Color32 {
    Color32::from_rgb(r, g, b)
}

/// 主题表（顺序即快捷键循环顺序）。
pub const THEMES: [Theme; 5] = [
    Theme {
        name: "浅色",
        // 基准阅读器页面外区域是纯白 (255,255,255)；旧的 (253,253,250) 偏暖，
        // 与正文列底色之间会出现一条肉眼可辨的米黄竖带。
        bg: rgb(0xFF, 0xFF, 0xFF),
        fg: rgb(0x2A, 0x2A, 0x2A),
        heading: rgb(0x11, 0x11, 0x11),
        quote: rgb(0x50, 0x50, 0x50),
        muted: rgb(0x78, 0x78, 0x78),
        // 链接色对齐基准阅读器实测主色：
        // 旧值 #0000EE 是纯饱和蓝，基准截图里几乎不存在（那只是抗锯齿边缘的偶发值），
        // 基准正文链接/裸网址的实际主色是 #1A6EBD（另有 #1A4298 作为深色变体）。
        // 用纯饱和蓝会让整页蓝色像素只有两位数，看着像「链接根本没上色」。
        accent: rgb(0x1A, 0x6E, 0xBD),
        selection: rgb(0xCB, 0xDD, 0xF5),
        panel: rgb(0xEC, 0xEC, 0xE7),
        border: rgb(0xC8, 0xC8, 0xC0),
        dark: false,
    },
    Theme {
        name: "深色",
        bg: rgb(0x23, 0x25, 0x2A),
        fg: rgb(0xD8, 0xDA, 0xDF),
        heading: rgb(0xFF, 0xFF, 0xFF),
        quote: rgb(0xA8, 0xAD, 0xB8),
        muted: rgb(0x8A, 0x90, 0x9A),
        accent: rgb(0x5A, 0xA9, 0xE6),
        selection: rgb(0x39, 0x5A, 0x80),
        panel: rgb(0x1A, 0x1C, 0x20),
        border: rgb(0x3A, 0x3D, 0x44),
        dark: true,
    },
    Theme {
        name: "护眼绿",
        bg: rgb(0xC7, 0xED, 0xCC),
        fg: rgb(0x26, 0x38, 0x2C),
        heading: rgb(0x14, 0x2C, 0x1C),
        quote: rgb(0x3A, 0x50, 0x40),
        muted: rgb(0x4F, 0x6A, 0x56),
        accent: rgb(0x2E, 0x7D, 0x4F),
        selection: rgb(0x9F, 0xD8, 0xA8),
        panel: rgb(0xB4, 0xDF, 0xBB),
        border: rgb(0x8F, 0xC6, 0x98),
        dark: false,
    },
    Theme {
        name: "羊皮纸",
        bg: rgb(0xF4, 0xEC, 0xD8),
        fg: rgb(0x50, 0x3D, 0x2C),
        heading: rgb(0x36, 0x26, 0x18),
        quote: rgb(0x6A, 0x55, 0x40),
        muted: rgb(0x8A, 0x75, 0x5C),
        accent: rgb(0x9A, 0x6B, 0x3F),
        selection: rgb(0xE0, 0xC9, 0x9E),
        panel: rgb(0xE7, 0xDB, 0xBE),
        border: rgb(0xCF, 0xBC, 0x95),
        dark: false,
    },
    Theme {
        name: "夜间纯黑",
        bg: rgb(0x00, 0x00, 0x00),
        fg: rgb(0xB9, 0xBC, 0xC2),
        heading: rgb(0xE8, 0xE8, 0xE8),
        quote: rgb(0x9A, 0x9D, 0xA3),
        muted: rgb(0x6E, 0x71, 0x77),
        accent: rgb(0x6E, 0xA8, 0xFE),
        selection: rgb(0x2C, 0x3E, 0x5C),
        panel: rgb(0x08, 0x08, 0x08),
        border: rgb(0x2A, 0x2A, 0x2A),
        dark: true,
    },
];

pub fn count() -> usize {
    THEMES.len()
}

pub fn by_index(i: usize) -> Theme {
    THEMES[i % THEMES.len()]
}

impl Theme {
    pub fn colors(&self) -> Colors {
        Colors {
            fg: self.fg,
            heading: self.heading,
            quote: self.quote,
            code: self.fg,
            link: self.accent,
        }
    }

    pub fn visuals(&self) -> Visuals {
        let mut v = if self.dark {
            Visuals::dark()
        } else {
            Visuals::light()
        };
        v.override_text_color = Some(self.fg);
        v.panel_fill = self.panel;
        v.window_fill = self.panel;
        v.extreme_bg_color = self.bg;
        v.faint_bg_color = self.selection;
        v.window_stroke = egui::Stroke::new(1.0, self.border);
        v.selection.bg_fill = self.selection;
        v.selection.stroke = egui::Stroke::new(1.0, self.accent);
        v.hyperlink_color = self.accent;
        v.widgets.noninteractive.bg_fill = self.panel;
        v.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0, self.fg);
        v.widgets.inactive.bg_fill = self.panel;
        v.widgets.inactive.weak_bg_fill = self.panel;
        v.widgets.inactive.fg_stroke = egui::Stroke::new(1.0, self.fg);
        v.widgets.hovered.bg_fill = self.selection;
        v.widgets.hovered.weak_bg_fill = self.selection;
        v.widgets.hovered.fg_stroke = egui::Stroke::new(1.5, self.heading);
        v.widgets.active.bg_fill = self.selection;
        v.widgets.active.weak_bg_fill = self.selection;
        v.widgets.active.fg_stroke = egui::Stroke::new(1.5, self.heading);
        v
    }

    /// 应用到全局样式（切换主题时调用）。
    pub fn apply(&self, ctx: &Context) {
        let mut style = Style::default();
        style.visuals = self.visuals();
        style.spacing.item_spacing = egui::vec2(8.0, 6.0);
        style.spacing.button_padding = egui::vec2(8.0, 4.0);
        // egui 0.38 起没有 Context::set_style，改为同时写入 light/dark 两套样式，
        // 保证系统主题切换时阅读器配色不被覆盖。
        ctx.all_styles_mut(|s| *s = style.clone());
    }
}
