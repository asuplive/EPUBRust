//! 快捷键：集中定义所有动作、按键绑定与帮助文本，UI 层只消费 `Action`。

use egui::{Context, Key, Modifiers};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Open,
    Recent,
    ToggleToc,
    ToggleColumns,
    NextTheme,
    PrevTheme,
    SetTheme(usize),
    NextPage,
    PrevPage,
    FirstPage,
    LastPage,
    NextChapter,
    PrevChapter,
    FontInc,
    FontDec,
    LineInc,
    LineDec,
    ToggleFullscreen,
    ToggleToolbar,
    Search,
    Help,
    /// 打开 / 关闭样式面板
    StylePanel,
    /// 打开 / 关闭设置窗口
    Settings,
    /// 立即检查在线更新
    CheckUpdate,
    /// 切换到第 N 种样式模式（0 原书 / 1 多看 / 2 标准书籍 / 3 标准 HTML / 4 自定义）
    SetStyleMode(usize),
    /// 循环到下一套样式模式
    NextStyleMode,
    /// 开关「使用书内 CSS」
    ToggleEmbeddedCss,
    /// 开关「使用书内内嵌字体」
    ToggleEmbeddedFonts,
    Escape,
    Quit,
}

/// 快捷键总表（同时用于帮助面板）
pub const HELP_TABLE: &[(&str, &str)] = &[
    ("Ctrl+O", "打开 EPUB 文件"),
    ("Ctrl+Shift+O", "最近打开列表"),
    ("Ctrl+T", "打开 / 关闭目录侧栏"),
    ("Ctrl+D", "单栏 / 双栏切换"),
    ("Ctrl+G", "循环切换主题（下一套）"),
    ("Ctrl+Shift+G", "循环切换主题（上一套）"),
    ("Ctrl+1 … Ctrl+5", "直接选择第 1-5 套主题"),
    ("→ / PageDown / 空格", "下一页"),
    ("← / PageUp", "上一页"),
    ("↓ / ↑", "下一行（滚动式翻页）"),
    ("Home / End", "跳到首页 / 末页"),
    ("] / Ctrl+→", "下一章"),
    ("[ / Ctrl+←", "上一章"),
    ("= 或 +", "增大字号"),
    ("- 或 _", "减小字号"),
    ("Ctrl+= / Ctrl+-", "增大 / 减小行距"),
    ("Ctrl+F", "在当前章节内搜索"),
    ("Ctrl+C / 选区上右键", "复制选中的文字（右键插图复制原图）"),
    ("Ctrl+Shift+S", "打开 / 关闭样式面板（模式、自定义 CSS、微调）"),
    ("左键单击正文插图", "放大悬浮查看原图（再点任意处或 Esc 关闭）"),
    ("Ctrl+,", "打开 / 关闭设置窗口"),
    ("Ctrl+Shift+1 … 5", "直接选择样式模式：原书 / 多看 / 标准书籍 / 标准 HTML / 自定义 CSS"),
    ("Ctrl+Shift+M", "循环切换样式模式"),
    ("Ctrl+Shift+E", "开关「使用书内 CSS」（KOReader 的 embedded style）"),
    ("Ctrl+Shift+F", "开关「使用书内内嵌字体」（@font-face）"),
    ("F11", "全屏切换"),
    ("Ctrl+H", "隐藏 / 显示工具栏（沉浸阅读）"),
    ("F1 或 ?", "打开 / 关闭本帮助面板"),
    ("Esc", "关闭面板 / 退出沉浸模式"),
    ("Ctrl+Q", "退出程序"),
    ("鼠标滚轮", "整屏翻页方式：上 / 下翻页；滚动翻页方式：连续滚动"),
    ("拖拽 .epub 到窗口", "直接打开"),
];

/// 读取本帧触发的快捷键动作（输入焦点在文本框时不拦截按键）。
pub fn poll(ctx: &Context, text_focus: bool) -> Vec<Action> {
    let mut actions = Vec::new();
    if text_focus {
        return actions;
    }
    ctx.input_mut(|i| {
        // 样式模式直选（Ctrl+Shift+1..4）先于主题直选消费，避免键位抢占
        let style_keys = [Key::Num1, Key::Num2, Key::Num3, Key::Num4, Key::Num5];
        for (idx, key) in style_keys.iter().enumerate() {
            if i.consume_key(Modifiers::CTRL | Modifiers::SHIFT, *key) {
                actions.push(Action::SetStyleMode(idx));
            }
        }
        if i.consume_key(Modifiers::CTRL | Modifiers::SHIFT, Key::S) {
            actions.push(Action::StylePanel);
        }
        if i.consume_key(Modifiers::CTRL, Key::Comma) {
            actions.push(Action::Settings);
        }
        if i.consume_key(Modifiers::CTRL | Modifiers::SHIFT, Key::M) {
            actions.push(Action::NextStyleMode);
        }
        if i.consume_key(Modifiers::CTRL | Modifiers::SHIFT, Key::E) {
            actions.push(Action::ToggleEmbeddedCss);
        }
        if i.consume_key(Modifiers::CTRL | Modifiers::SHIFT, Key::F) {
            actions.push(Action::ToggleEmbeddedFonts);
        }
        // 主题直选
        let theme_keys = [Key::Num1, Key::Num2, Key::Num3, Key::Num4, Key::Num5];
        for (idx, key) in theme_keys.iter().enumerate() {
            if i.consume_key(Modifiers::CTRL, *key) {
                actions.push(Action::SetTheme(idx));
            }
        }
        if i.consume_key(Modifiers::CTRL, Key::O) {
            actions.push(Action::Open);
        }
        if i.consume_key(Modifiers::CTRL | Modifiers::SHIFT, Key::O) {
            actions.push(Action::Recent);
        }
        if i.consume_key(Modifiers::CTRL, Key::T) {
            actions.push(Action::ToggleToc);
        }
        if i.consume_key(Modifiers::CTRL, Key::D) {
            actions.push(Action::ToggleColumns);
        }
        if i.consume_key(Modifiers::CTRL | Modifiers::SHIFT, Key::G) {
            actions.push(Action::PrevTheme);
        }
        if i.consume_key(Modifiers::CTRL, Key::G) {
            actions.push(Action::NextTheme);
        }
        if i.consume_key(Modifiers::CTRL, Key::Q) {
            actions.push(Action::Quit);
        }
        if i.consume_key(Modifiers::CTRL, Key::F) {
            actions.push(Action::Search);
        }
        if i.consume_key(Modifiers::CTRL, Key::H) {
            actions.push(Action::ToggleToolbar);
        }
        if i.consume_key(Modifiers::CTRL, Key::Equals) || i.consume_key(Modifiers::CTRL, Key::Plus) {
            actions.push(Action::LineInc);
        }
        if i.consume_key(Modifiers::CTRL, Key::Minus) {
            actions.push(Action::LineDec);
        }
        if i.consume_key(Modifiers::CTRL, Key::ArrowRight) {
            actions.push(Action::NextChapter);
        }
        if i.consume_key(Modifiers::CTRL, Key::ArrowLeft) {
            actions.push(Action::PrevChapter);
        }

        // 翻页
        let none = Modifiers::NONE;
        if i.consume_key(none, Key::ArrowRight)
            || i.consume_key(none, Key::PageDown)
            || i.consume_key(none, Key::Space)
        {
            actions.push(Action::NextPage);
        }
        if i.consume_key(none, Key::ArrowLeft) || i.consume_key(none, Key::PageUp) {
            actions.push(Action::PrevPage);
        }
        if i.consume_key(none, Key::ArrowDown) {
            actions.push(Action::NextPage);
        }
        if i.consume_key(none, Key::ArrowUp) {
            actions.push(Action::PrevPage);
        }
        if i.consume_key(none, Key::Home) {
            actions.push(Action::FirstPage);
        }
        if i.consume_key(none, Key::End) {
            actions.push(Action::LastPage);
        }
        if i.consume_key(none, Key::CloseBracket) {
            actions.push(Action::NextChapter);
        }
        if i.consume_key(none, Key::OpenBracket) {
            actions.push(Action::PrevChapter);
        }
        if i.consume_key(none, Key::Equals) || i.consume_key(none, Key::Plus) {
            actions.push(Action::FontInc);
        }
        if i.consume_key(none, Key::Minus) {
            actions.push(Action::FontDec);
        }
        if i.consume_key(none, Key::F11) {
            actions.push(Action::ToggleFullscreen);
        }
        if i.consume_key(none, Key::F1) || i.consume_key(Modifiers::SHIFT, Key::Slash) {
            actions.push(Action::Help);
        }
        if i.consume_key(none, Key::Escape) {
            actions.push(Action::Escape);
        }
    });
    actions
}
