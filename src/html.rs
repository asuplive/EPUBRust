//! 章节 XHTML → 排版块（Block）转换，带 CSS 层叠计算。
//!
//! 与早期版本的差别：这里不再只做"语义抽取"，而是把 [`crate::css::Engine`]
//! 计算出的计算样式（字号、颜色、对齐、缩进、间距、下划线、上下标……）
//! 写进 `Run` 与 `Block`，由 `pagination` 直接消费。
//!
//! 解析流程：
//! 1. `xmlparse` 得到容错 DOM；
//! 2. 遍历时维护元素栈（`css::Elem`）与计算样式栈（`css::Style`），
//!    每个元素用 `Engine::apply` 做一次层叠（普通声明 + `!important`）；
//! 3. 块级元素开新块，行内元素累积 run；`<br>` 产生换行；
//! 4. 记录锚点（`id` / `<a name>`）与链接（`Chapter::links`），供跳转使用。

use egui::Color32;

use crate::css::{self, Elem, Engine, Style, ALIGN_CENTER, ALIGN_JUSTIFY, ALIGN_RIGHT};
use crate::util;
use crate::xmlparse::{self, SeqItem};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Align {
    #[default]
    Left,
    Center,
    Right,
    Justify,
}

impl Align {
    pub fn from_css(a: u8) -> Align {
        match a {
            ALIGN_CENTER => Align::Center,
            ALIGN_RIGHT => Align::Right,
            ALIGN_JUSTIFY => Align::Justify,
            _ => Align::Left,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BlockKind {
    #[default]
    Paragraph,
    /// 标题（h1..h6），字号由样式表决定
    Heading,
    Quote,
    ListItem,
    Pre,
    Image,
    /// 单图封面页，等比铺满可视区
    Cover,
    Rule,
    /// 表格行（单元格内容以竖线分隔，合并单元格降级）
    TableRow,
}

/// 行内片段样式（已包含 CSS 计算结果）。
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Run {
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    pub mono: bool,
    /// -1 下标 / 0 正常 / 1 上标
    pub valign: i8,
    pub color: Option<Color32>,
    pub bg: Option<Color32>,
    /// 相对样式表基线的字号（px）
    pub font_px: f32,
    pub letter_spacing: f32,
    /// 链接下标：0 = 无链接，否则 `Chapter::links[i - 1]`
    pub link: u16,
}

#[derive(Debug, Clone)]
pub struct StyledText {
    pub text: String,
    pub style: Run,
}

#[derive(Debug, Clone, Default)]
pub struct ImageRef {
    /// zip 内绝对路径
    pub src: String,
    /// 原始 HTML 中的宽度提示（百分比，0..=100）
    pub width_pct: Option<f32>,
    /// 样式表给出的固定宽度（em）：头像、图标等小图
    pub w_em: Option<f32>,
    /// 样式表给出的固定高度（em）
    pub h_em: Option<f32>,
    /// 图片自身的装饰盒（边框 / 圆角，论坛头像的圆圈）
    pub deco: Option<css::BoxFacts>,
}

#[derive(Debug, Clone, Default)]
pub struct Block {
    pub kind: BlockKind,
    pub align: Align,
    /// 两端对齐（`text-align: justify`）
    pub justify: bool,
    pub runs: Vec<StyledText>,
    /// 列表符号（`•` 或 `1.`）
    pub marker: Option<String>,
    /// 标题级别 1..=6；列表嵌套层级 1..=3
    pub level: u8,
    pub image: Option<ImageRef>,
    /// 块基准字号（px），用于缩进/间距换算
    pub font_px: f32,
    /// 行高倍数（相对字号）
    pub line_ratio: f32,
    /// 首行缩进（em）
    pub indent_em: f32,
    pub margin_top_em: f32,
    pub margin_bottom_em: f32,
    /// 左内边距（em），引用/代码块/表格用
    pub padding_left_em: f32,
    /// 段后不分页（标题不孤立在页尾），来自 `page-break-after: avoid`
    pub keep_next: bool,
    /// 本块自身的装饰盒（背景 / 边框 / 圆角 / 内边距）。
    ///
    /// 只有 CSS 真的给了背景或可见边框才为 `Some`，此时排版层把块画成盒子。
    pub deco: Option<css::BoxFacts>,
    /// 行首前置小图（论坛头像）：与首行文字同行，图片垂直居中于首行。
    pub lead_img: Option<ImageRef>,
    /// 本块必须另起一页：来自 Mobi7 私有空标签 `<mbp:pagebreak/>`。
    ///
    /// 这个标签在旧的 `strip_markup` 路径里被当成一次换行，等于把 Kindle 原书的
    /// 强制分页彻底丢掉；KF8/Mobi7 里它是「本章内部分页点」的唯一表达方式，
    /// 排版层必须按分页处理，而不是段落间距。
    pub page_break_before: bool,
}

impl Block {
    pub fn plain_text(&self) -> String {
        let mut s = String::new();
        for r in &self.runs {
            s.push_str(&r.text);
        }
        s
    }

    pub fn is_empty_text(&self) -> bool {
        self.image.is_none() && self.kind != BlockKind::Rule && self.plain_text().trim().is_empty()
    }
}

#[derive(Debug, Clone, Default)]
pub struct Chapter {
    pub blocks: Vec<Block>,
    /// 章节标题（无标题章节为空串）
    pub heading: String,
    /// 章节内外部/内部链接目标（按出现顺序）
    pub links: Vec<String>,
    /// 锚点：`id` / `<a name>` → 所在块下标
    pub anchors: Vec<(String, usize)>,
    /// 跨块的容器装饰盒（论坛帖子外框、引用框等）
    pub boxes: Vec<BoxRange>,
    /// `<body>` 的左外边距（px）：原书用 `margin: 0 .6em` 收窄版心
    pub margin_left_px: f32,
    /// `<body>` 的右外边距（px）
    pub margin_right_px: f32,
    /// `<body>` 的背景色（页面铺底）
    pub page_bg: Option<Color32>,
    /// `<body>` 的计算字号（px），版心与头图尺寸换算用
    pub base_px: f32,
    /// 固定版式页面（DK / iBooks 图文书的「整页插图 + 绝对定位文字」）。
    /// 非 `None` 时排版层整页还原，不再走流式分页。
    pub fixed: Option<crate::fixed::FixedPage>,
}

/// 跨块装饰盒：作用于 `blocks[start..=end]` 的整体矩形。
#[derive(Debug, Clone)]
pub struct BoxRange {
    pub start: usize,
    pub end: usize,
    pub facts: css::BoxFacts,
    /// 容器盒自身的上外边距（em，来自 `margin`/`margin-top`）
    pub mt_em: f32,
    /// 容器盒自身的下外边距（em）
    pub mb_em: f32,
    /// 计算该 margin 时的参考字号（CSS px，未缩放），排版期按字号缩放折算成 px
    pub em_px: f32,
}

impl Chapter {
    pub fn anchor_block(&self, name: &str) -> Option<usize> {
        self.anchors
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, b)| *b)
    }
}

/// 解析参数：字号基准与用户行距缩放（来自设置里的样式微调）。
#[derive(Debug, Clone, Copy)]
pub struct ParseOpts {
    /// 根字号（px），通常为 16 * 样式字号缩放
    pub base_px: f32,
    /// 用户行距倍数（相对样式表 1.45 的比值）
    pub line_scale: f32,
    /// 样式微调：段间距倍数、首行缩进与对齐覆盖
    pub tweak: css::Tweak,
}

impl Default for ParseOpts {
    fn default() -> Self {
        Self {
            base_px: css::BASE_PX,
            line_scale: 1.0,
            tweak: css::Tweak::default(),
        }
    }
}

impl ParseOpts {
    /// 由持久化的样式配置推出解析参数。
    pub fn from_config(cfg: &css::StyleConfig, line_spacing: f32) -> Self {
        Self {
            base_px: css::BASE_PX * cfg.font_scale.clamp(0.6, 2.5),
            line_scale: line_spacing / 1.45,
            tweak: cfg.tweak(),
        }
    }
}

/// 从原始 XHTML 里提取 `<style>` 内容（xmlparse 会跳过 style 文本，故单独扫描）。
pub fn extract_style_text(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let mut out = String::new();
    let mut from = 0usize;
    while let Some(p) = lower[from..].find("<style") {
        let start = from + p;
        let Some(gt) = lower[start..].find('>') else { break };
        let body_start = start + gt + 1;
        let Some(end_rel) = lower[body_start..].find("</style") else {
            break;
        };
        let body_end = body_start + end_rel;
        if body_end > body_start {
            out.push_str(&html[body_start..body_end]);
            out.push('\n');
        }
        from = body_end + "</style".len();
    }
    out
}

/// 解析一个章节 XHTML（应用样式引擎）。
pub fn parse_chapter(
    html: &str,
    base_dir: &str,
    fallback_title: &str,
    engine: &Engine,
    opts: &ParseOpts,
) -> Chapter {
    let doc = xmlparse::parse(html);
    let body = doc.find("body").unwrap_or(&doc);
    let root = Style {
        font_px: opts.base_px.max(4.0),
        ..Default::default()
    };
    // `<body>` 自身的计算样式：原书的版心收窄（margin: 0 .6em）、页面底色、
    // 基准字号、默认对齐（text-align: justify）都定义在这一层，必须真实解析，
    // 否则子元素继承不到「两端对齐」，正文会退化成左对齐。
    let mut body_style = Style::inherit(&root);
    let body_elem = elem_of(body, 0, 0, true, true);
    let body_stack = vec![body_elem];
    engine.apply(&body_stack, &mut body_style);
    if let Some(inline) = body.attr("style") {
        css::apply_inline(inline, &mut body_style, root.font_px);
    }
    let body_px = body_style.font_px.max(4.0);
    // 版心左右内缩：`Style::padding_left_em` 已是 margin-left + padding-left 的合并值，
    // 右侧则要 margin-right + padding-right 一起算——旧实现只取 margin-right，
    // 原书写 `body { padding: 0 1em }` 时右侧内缩直接丢失，版心左右不对称，
    // 表现为正文贴左、右端多出一截空白。
    let margin_left_px = (body_style.padding_left_em.max(0.0) * body_px).clamp(0.0, 240.0);
    let margin_right_px =
        ((body_style.margin_right_em.max(0.0) + body_style.pad_right_em.max(0.0)) * body_px)
            .clamp(0.0, 240.0);
    let page_bg = body_style.background;
    let mut ctx = Ctx {
        engine,
        opts: *opts,
        base: base_dir.to_string(),
        blocks: Vec::new(),
        runs: Vec::new(),
        stack: body_stack,
        styles: vec![body_style.clone()],
        block_style: body_style,
        kind: BlockKind::Paragraph,
        level: 0,
        marker: None,
        link: 0,
        pending_anchors: Vec::new(),
        links: Vec::new(),
        anchors: Vec::new(),
        boxes: Vec::new(),
        lead_img: None,
        in_li: 0,
        depth: 0,
        heading: String::new(),
        dropped_blocks: 0,
        pending_break: false,
    };
    ctx.walk(body);
    ctx.flush();
    let mut blocks = ctx.blocks;

    // 空块清理（同时把装饰盒的块下标重映射到清理后的位置）
    let old_to_new: Vec<Option<usize>> = {
        let mut map = Vec::with_capacity(blocks.len());
        let mut n = 0usize;
        for b in &blocks {
            if b.is_empty_text() {
                map.push(None);
            } else {
                map.push(Some(n));
                n += 1;
            }
        }
        map
    };
    blocks.retain(|b| !b.is_empty_text());
    let mut boxes = Vec::with_capacity(ctx.boxes.len());
    for r in ctx.boxes.drain(..) {
        let mut start = None;
        let mut end = None;
        for (old, new) in old_to_new
            .iter()
            .enumerate()
            .take(r.end + 1)
            .skip(r.start)
        {
            let _ = old;
            if let Some(ni) = new {
                if start.is_none() {
                    start = Some(*ni);
                }
                end = Some(*ni);
            }
        }
        if let (Some(s), Some(e)) = (start, end) {
            boxes.push(BoxRange {
                start: s,
                end: e,
                facts: r.facts,
                mt_em: r.mt_em,
                mb_em: r.mb_em,
                em_px: r.em_px,
            });
        }
    }
    let mut heading = String::new();
    for b in &blocks {
        if b.kind == BlockKind::Heading && heading.is_empty() && !b.plain_text().trim().is_empty() {
            heading = b.plain_text().trim().to_string();
            break;
        }
    }
    // 只有一张图、几乎没有文字的章节按封面处理（等比铺满）
    let image_count = blocks
        .iter()
        .filter(|b| b.kind == BlockKind::Image)
        .count();
    let text_len: usize = blocks.iter().map(|b| b.plain_text().len()).sum();
    if image_count == 1 && text_len < 40 {
        for b in &mut blocks {
            if b.kind == BlockKind::Image {
                b.kind = BlockKind::Cover;
            }
        }
    }

    let heading = if heading.is_empty() {
        fallback_title.to_string()
    } else {
        heading
    };
    Chapter {
        blocks,
        heading,
        links: ctx.links,
        anchors: ctx.anchors,
        boxes,
        margin_left_px,
        margin_right_px,
        page_bg,
        base_px: body_px,
        fixed: None,
    }
}

struct Ctx<'a> {
    engine: &'a Engine,
    opts: ParseOpts,
    base: String,
    blocks: Vec<Block>,
    runs: Vec<StyledText>,
    stack: Vec<Elem>,
    /// 与 `stack` 同长度的计算样式栈（末位为当前元素）
    styles: Vec<Style>,
    /// 当前块级元素的样式
    block_style: Style,
    kind: BlockKind,
    level: u8,
    marker: Option<String>,
    /// 当前 run 所属链接（0 = 无）
    link: u16,
    pending_anchors: Vec<String>,
    links: Vec<String>,
    anchors: Vec<(String, usize)>,
    /// 已登记的跨块装饰盒
    boxes: Vec<BoxRange>,
    /// 待挂到下一个块行首的小图（论坛头像）
    lead_img: Option<ImageRef>,
    depth: usize,
    heading: String,
    in_li: usize,
    /// 被 `display:none` 丢弃的块数（供自检参考）
    dropped_blocks: usize,
    /// 刚读到 `<mbp:pagebreak/>`，下一个产出的块要另起一页
    pending_break: bool,
}

impl<'a> Ctx<'a> {
    // ---------------------------------------------------------------- run

    fn run_style(&self) -> Run {
        let st = self.styles.last().cloned().unwrap_or_default();
        Run {
            bold: st.bold,
            italic: st.italic,
            underline: st.underline,
            strike: st.strike,
            mono: st.mono,
            valign: st.valign,
            color: st.color,
            bg: st.background,
            font_px: st.font_px,
            letter_spacing: st.letter_spacing,
            link: self.link,
        }
    }

    fn push_run(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        // 原书正文里的裸网址（`下载地址：https://…`）在内联 `style="…"` 之外、
        // 也没有 `<a>` 包裹，浏览器默认不会自动链接化；但论坛阅读器会把它们
        // 识别成可点链接。这里在纯文本 run 入库时做一次识别，把网址拆成独立
        // run 并挂上链接下标，从而复用既有的「链接色 + 下划线 + 点击命中」链路。
        // 已处于 `<a>` 内（self.link != 0）或代码块里则不再识别，避免二次包装。
        if self.link == 0 && !self.block_style.pre && self.push_linkified(text) {
            return;
        }
        let style = self.run_style();
        self.push_styled(text, style);
    }

    /// 按给定样式追加文本（与上一 run 样式相同则合并）。
    fn push_styled(&mut self, text: &str, style: Run) {
        if text.is_empty() {
            return;
        }
        if let Some(last) = self.runs.last_mut() {
            if last.style == style {
                last.text.push_str(text);
                return;
            }
        }
        self.runs.push(StyledText {
            text: text.to_string(),
            style,
        });
    }

    /// 把一段文本里的裸网址拆成「普通文本 + 链接 run」。
    ///
    /// 返回 true 表示至少识别到一个网址（已自行入栈，调用方无需再处理整段）。
    fn push_linkified(&mut self, text: &str) -> bool {
        let Some((a, b)) = find_url(text) else {
            return false;
        };
        let style = self.run_style();
        self.push_styled(&text[..a], style);
        let url = &text[a..b];
        let n = self.links.len() + 1;
        if n <= u16::MAX as usize {
            self.links.push(url.to_string());
            let mut ls = style;
            ls.link = n as u16;
            self.push_styled(url, ls);
        } else {
            self.push_styled(url, style);
        }
        let rest = &text[b..];
        if !rest.is_empty() {
            // 同一文本节点里可能有多条网址，继续往后扫
            self.push_linkified(rest);
        }
        true
    }

    // ---------------------------------------------------------------- block

    fn flush(&mut self) {
        if self.runs.is_empty() {
            return;
        }
        let mut runs = std::mem::take(&mut self.runs);
        trim_runs(&mut runs, self.block_style.pre);
        if !runs.iter().any(|r| !r.text.trim().is_empty()) && !self.block_style.pre {
            self.lead_img = None;
            return;
        }
        self.finish_block(runs);
    }

    /// 用当前块上下文把 `runs` 落成一个 [`Block`]。
    fn finish_block(&mut self, mut runs: Vec<StyledText>) {
        trim_runs(&mut runs, self.block_style.pre);
        let lead = self.lead_img.take();
        let bs = &self.block_style;
        let tw = self.opts.tweak;
        // 用户微调：对齐覆盖 → 首行缩进覆盖 → 段间距倍数（只作用于正文类块，
        // 标题/列表/代码保持样式表自身的节奏）
        let align = if tw.align == css::ALIGN_FOLLOW {
            bs.align
        } else {
            tw.align
        };
        let gap_scale = if matches!(self.kind, BlockKind::Paragraph | BlockKind::Quote) {
            tw.para_gap
        } else {
            1.0
        };
        let indent_em = if tw.indent_em >= 0.0 && matches!(self.kind, BlockKind::Paragraph) {
            tw.indent_em
        } else {
            bs.indent_em.max(0.0)
        };
        // KOReader 同类微调开关（样式面板可独立开关）：
        //  - ignore_margins：忽略出版方的块间距 / 左缩进，避免正文被挤成窄栏
        //  - ignore_line_height：忽略出版方行高，改用统一基准行高
        //  - ignore_font_size：忽略出版方字号，改用统一基准字号
        let margin_top_em = if tw.ignore_margins {
            0.0
        } else {
            (bs.margin_top_em.max(0.0) * gap_scale).clamp(0.0, 12.0)
        };
        let margin_bottom_em = if tw.ignore_margins {
            0.0
        } else {
            (bs.margin_bottom_em.max(0.0) * gap_scale).clamp(0.0, 12.0)
        };
        let padding_left_em = if tw.ignore_margins {
            0.0
        } else {
            bs.padding_left_em.max(0.0)
        };
        let font_px = if tw.ignore_font_size {
            self.opts.base_px
        } else {
            bs.font_px
        };
        let line_ratio = if tw.ignore_line_height {
            css::Tweak::BASE_LINE_RATIO
        } else {
            (bs.line_ratio * self.opts.line_scale).clamp(0.8, 3.2)
        };
        let block = Block {
            kind: self.kind,
            align: Align::from_css(align),
            justify: align == ALIGN_JUSTIFY,
            runs,
            marker: self.marker.clone(),
            level: self.level,
            image: None,
            font_px,
            line_ratio,
            indent_em,
            margin_top_em,
            margin_bottom_em,
            padding_left_em,
            keep_next: bs.keep_next,
            deco: bs.box_deco(),
            lead_img: lead,
            page_break_before: bs.break_before,
        };
        self.push_block(block);
    }

    fn push_block(&mut self, mut block: Block) {
        // `<mbp:pagebreak/>` 是空元素，本身不产块；它标记的是「紧随其后的那个块」另起一页。
        if self.pending_break && !block.is_empty_text() {
            block.page_break_before = true;
            self.pending_break = false;
        }
        let idx = self.blocks.len();
        self.blocks.push(block);
        for name in self.pending_anchors.drain(..) {
            self.anchors.push((name, idx));
        }
    }

    /// 打开新块：先落盘已有行内内容，再切换块上下文。
    fn open_block(&mut self, kind: BlockKind, level: u8, marker: Option<String>) -> (BlockKind, u8, Option<String>) {
        self.flush();
        let saved = (self.kind, self.level, self.marker.clone());
        self.kind = kind;
        self.level = level;
        self.marker = marker;
        saved
    }

    fn close_block(&mut self, saved: (BlockKind, u8, Option<String>)) {
        self.flush();
        self.kind = saved.0;
        self.level = saved.1;
        self.marker = saved.2;
    }

    /// 处理一个自带背景/边框的块级元素。
    ///
    /// 原书的论坛风排版完全依赖盒装饰（帖子外框、标题下分隔线、引用框、虚线提示框），
    /// 因此这里把装饰盒显式登记给排版层：
    /// - 只有 1 个内容块 → 叶子盒，由该块自己绘制（可同时承载上下边框、四周 padding）；
    /// - 多个内容块 → 容器盒，按整体矩形绘制（帖子外框），并把左内边距并进内容缩进。
    fn boxed<F: FnOnce(&mut Self)>(&mut self, st: &Style, f: F) {
        let facts = st.box_deco();
        let mut inner = st.clone();
        if facts.is_some() {
            // 盒装饰由外层统一绘制，内容块不再重复画一次
            inner.background = None;
            inner.border = false;
            inner.border_top = None;
            inner.border_right = None;
            inner.border_bottom = None;
            inner.border_left = None;
            inner.radius_px = 0.0;
            inner.pad_top_em = 0.0;
            inner.pad_right_em = 0.0;
            inner.pad_bottom_em = 0.0;
        }
        let saved_bs = self.block_style.clone();
        self.block_style = inner;
        let start = self.blocks.len();
        f(self);
        self.flush();
        self.block_style = saved_bs;
        let Some(facts) = facts else { return };
        let end = self.blocks.len();
        if end <= start {
            return;
        }
        if end == start + 1 {
            let b = &mut self.blocks[start];
            if !matches!(b.kind, BlockKind::Image | BlockKind::Cover) {
                b.deco = Some(facts);
            }
            return;
        }
        if facts.pad_left > 0.5 {
            for b in &mut self.blocks[start..end] {
                let px = b.font_px.max(4.0);
                b.padding_left_em += facts.pad_left / px;
            }
        }
        self.boxes.push(BoxRange {
            start,
            end: end - 1,
            facts,
            // 容器盒自身的 `margin`（原书 `div.post { margin: 0.85em 0 }`）不能丢：
            // 浏览器里卡片间距由容器 margin 决定，子段落自己的 margin 会被折叠掉。
            // 旧实现只保留子块 margin，卡片间距被压成 9px 左右且不随字号变化。
            mt_em: st.margin_top_em.max(0.0),
            mb_em: st.margin_bottom_em.max(0.0),
            em_px: st.font_px.max(4.0),
        });
    }

    // ---------------------------------------------------------------- walk

    fn walk(&mut self, node: &xmlparse::Node) {
        if self.depth > 96 {
            return;
        }
        self.depth += 1;
        let total_elems = node
            .seq
            .iter()
            .filter(|it| matches!(it, SeqItem::Elem(_)))
            .count();
        let mut seen = 0usize;
        for item in &node.seq {
            match item {
                SeqItem::Text(t) => {
                    let text = if self.styles.last().map(|s| s.pre).unwrap_or(false) {
                        normalize_pre(t)
                    } else {
                        normalize_ws(t)
                    };
                    self.push_run(&text);
                }
                SeqItem::Elem(i) => {
                    if let Some(child) = node.children.get(*i) {
                        let idx = seen;
                        seen += 1;
                        let rev = total_elems.saturating_sub(1).saturating_sub(idx);
                        self.element(child, idx, rev, idx == 0, idx + 1 == total_elems);
                    }
                }
            }
        }
        if node.seq.is_empty() && !node.text.is_empty() {
            let text = normalize_ws(&node.text);
            self.push_run(&text);
        }
        self.depth -= 1;
    }

    /// 计算元素的计算样式并执行闭包（元素入栈/出栈）。
    fn styled<F: FnOnce(&mut Self)>(&mut self, node: &xmlparse::Node, idx: usize, rev: usize, first: bool, last: bool, f: F) {
        let parent = self.styles.last().cloned().unwrap_or_default();
        let mut st = Style::inherit(&parent);
        let elem = elem_of(node, idx, rev, first, last);
        self.stack.push(elem);
        self.styles.push(st.clone());
        self.engine.apply(&self.stack, &mut st);
        // Kindle 老引擎（Mobi7）没有 CSS，样式全部写在呈现属性上
        // （`<font size/color>`、`align`、`bgcolor`）；KF8 也保留了这套写法。
        // 属性优先级高于样式表、低于元素内联 `style`，与 Kindle 原生渲染一致。
        apply_legacy_attrs(node, &mut st, self.opts.base_px);
        // 内联 `style="..."`（作者内联声明，优先级最高）
        if let Some(inline) = node.attr("style") {
            css::apply_inline(inline, &mut st, parent.font_px);
        }
        if st.hidden {
            self.stack.pop();
            self.styles.pop();
            self.dropped_blocks += 1;
            return;
        }
        if let Some(last_st) = self.styles.last_mut() {
            *last_st = st;
        }
        if let Some(id) = node.attr("id") {
            if !id.trim().is_empty() {
                self.pending_anchors.push(id.trim().to_string());
            }
        }
        f(self);
        self.stack.pop();
        self.styles.pop();
    }

    fn element(&mut self, node: &xmlparse::Node, idx: usize, rev: usize, first: bool, last: bool) {
        let name = node.local();
        match name {
            "script" | "style" | "head" | "title" | "meta" | "link" | "object"
            | "iframe" | "audio" | "video" | "nav" => {}
            // EPUB3 固定版式（日本排版常见的 `fixed-layout-jp`）把整页做成
            // `<svg viewBox="0 0 1515 2048"><image xlink:href="../image/p001.jpg"/></svg>`。
            // 旧实现把 `svg` 整体跳过 → 整章 0 个块、每页全空白，看起来就是「打不开」。
            // 这里把 svg 里的位图（`<image>`）按插图处理；纯矢量的 svg 仍然跳过。
            "svg" => {
                if let Some(img) = first_svg_bitmap(node) {
                    self.image(img);
                }
            }
            // Kindle 私有分页点：`<mbp:pagebreak/>`（Mobi7 与 KF8 通用）。
            // `node.local()` 会剥掉 `mbp:` 前缀返回 `pagebreak`，两种写法都认。
            "pagebreak" | "mbp:pagebreak" => {
                self.flush();
                self.pending_break = true;
            }
            "img" => self.styled(node, idx, rev, first, last, |s| s.image(node)),
            "br" => {
                if !self.runs.is_empty() {
                    self.push_run("\n");
                }
            }
            "hr" => {
                self.styled(node, idx, rev, first, last, |s| {
                    s.flush();
                    let bs = s.block_style.clone();
                    let mut b = s.make_block(BlockKind::Rule, &bs);
                    b.margin_top_em = bs.margin_top_em.max(0.6);
                    b.margin_bottom_em = bs.margin_bottom_em.max(0.6);
                    s.push_block(b);
                });
            }
            "ul" | "ol" => {
                if self.in_li == 0 {
                    self.styled(node, idx, rev, first, last, |s| {
                        s.flush();
                        let ordered = name == "ol";
                        let start = node
                            .attr("start")
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(1);
                        s.list(node, ordered, 1, start);
                    });
                }
            }
            "table" | "thead" | "tbody" | "tfoot" => {
                self.styled(node, idx, rev, first, last, |s| {
                    s.flush();
                    s.styled_children(node);
                    s.flush();
                });
            }
            "tr" => {
                self.styled(node, idx, rev, first, last, |s| {
                    let saved = s.open_block(BlockKind::TableRow, 0, None);
                    let mut first_cell = true;
                    for (ci, cell) in node
                        .children
                        .iter()
                        .filter(|c| matches!(c.local(), "td" | "th"))
                        .enumerate()
                    {
                        let total = node
                            .children
                            .iter()
                            .filter(|c| matches!(c.local(), "td" | "th"))
                            .count();
                        if !first_cell {
                            s.push_run("  │  ");
                        }
                        first_cell = false;
                        let revc = total.saturating_sub(1).saturating_sub(ci);
                        let span = cell
                            .attr("colspan")
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(1)
                            .clamp(1, 8);
                        s.styled(cell, ci, revc, ci == 0, ci + 1 == total, |s| {
                            s.walk(cell);
                            if span > 1 {
                                s.push_run("      ");
                            }
                        });
                    }
                    s.close_block(saved);
                });
            }
            "td" | "th" => {
                // 游离单元格（未包在 tr 内）：按普通段落处理
                self.styled(node, idx, rev, first, last, |s| {
                    s.walk(node);
                    s.push_run("  ");
                });
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                self.styled(node, idx, rev, first, last, |s| {
                    let level = name[1..].parse::<u8>().unwrap_or(2).clamp(1, 6);
                    let saved = s.open_block(BlockKind::Heading, level, None);
                    s.block_style = s.styles.last().cloned().unwrap_or_default();
                    s.walk(node);
                    s.close_block(saved);
                    s.block_style = s.styles.last().cloned().unwrap_or_default();
                });
            }
            "blockquote" => {
                self.styled(node, idx, rev, first, last, |s| {
                    let saved = s.open_block(BlockKind::Quote, 0, None);
                    s.block_style = s.styles.last().cloned().unwrap_or_default();
                    if s.block_style.padding_left_em <= 0.0 {
                        s.block_style.padding_left_em = 1.2;
                    }
                    s.walk(node);
                    s.close_block(saved);
                    s.block_style = s.styles.last().cloned().unwrap_or_default();
                });
            }
            "pre" => {
                self.styled(node, idx, rev, first, last, |s| {
                    let saved = s.open_block(BlockKind::Pre, 0, None);
                    s.block_style = s.styles.last().cloned().unwrap_or_default();
                    s.block_style.pre = true;
                    s.walk(node);
                    s.close_block(saved);
                    s.block_style = s.styles.last().cloned().unwrap_or_default();
                });
            }
            "center" => {
                self.styled(node, idx, rev, first, last, |s| {
                    let saved = s.open_block(BlockKind::Paragraph, 0, None);
                    s.block_style = s.styles.last().cloned().unwrap_or_default();
                    s.block_style.align = ALIGN_CENTER;
                    s.walk(node);
                    s.close_block(saved);
                    s.block_style = s.styles.last().cloned().unwrap_or_default();
                });
            }
            "a" => {
                self.styled(node, idx, rev, first, last, |s| {
                    let href = node.attr("href").unwrap_or("");
                    let saved_link = s.link;
                    if !href.trim().is_empty() {
                        let target = resolve_href(&s.base, href);
                        if !target.is_empty() {
                            s.links.push(target);
                            let n = s.links.len();
                            if n <= u16::MAX as usize {
                                s.link = n as u16;
                            }
                        }
                    }
                    if let Some(nm) = node.attr("name") {
                        if !nm.trim().is_empty() {
                            s.pending_anchors.push(nm.trim().to_string());
                        }
                    }
                    s.walk(node);
                    s.link = saved_link;
                });
            }
            _ => {
                let is_block = is_block_tag(name)
                    || self
                        .styles
                        .last()
                        .map(|st| st.display_block)
                        .unwrap_or(false);
                self.styled(node, idx, rev, first, last, |s| {
                    let st = s.styles.last().cloned().unwrap_or_default();
                    // 论坛元信息行（楼层号 / 作者名 / 版块导航）在原书里没有 `<a>`，
                    // 但阅读器把它们呈现成蓝色可点链接。这里按 class 追加一个
                    // `meta:` 伪链接，仅用于着色与鼠标可点，点击不产生任何跳转。
                    let saved_link = s.link;
                    if let Some(tag) = meta_link_tag(node) {
                        s.links.push(format!("meta:{tag}"));
                        let n = s.links.len();
                        if n <= u16::MAX as usize {
                            s.link = n as u16;
                        }
                    }
                    if is_block {
                        s.boxed(&st, |s| s.walk(node));
                    } else {
                        s.walk(node);
                    }
                    s.link = saved_link;
                });
            }
        }
    }

    /// 只遍历子元素（跳过文本），用于表格容器。
    fn styled_children(&mut self, node: &xmlparse::Node) {
        let total = node
            .seq
            .iter()
            .filter(|it| matches!(it, SeqItem::Elem(_)))
            .count();
        let mut seen = 0usize;
        for item in &node.seq {
            if let SeqItem::Elem(i) = item {
                if let Some(child) = node.children.get(*i) {
                    let idx = seen;
                    seen += 1;
                    let rev = total.saturating_sub(1).saturating_sub(idx);
                    self.element(child, idx, rev, idx == 0, idx + 1 == total);
                }
            }
        }
        if node.seq.is_empty() {
            for (i, child) in node.children.iter().enumerate() {
                let rev = node.children.len().saturating_sub(1).saturating_sub(i);
                self.element(child, i, rev, i == 0, i + 1 == node.children.len());
            }
        }
    }

    fn make_block(&self, kind: BlockKind, bs: &Style) -> Block {
        Block {
            kind,
            align: Align::from_css(bs.align),
            justify: bs.align == ALIGN_JUSTIFY,
            runs: Vec::new(),
            marker: None,
            level: 0,
            image: None,
            font_px: bs.font_px,
            line_ratio: (bs.line_ratio * self.opts.line_scale).clamp(0.8, 3.2),
            indent_em: bs.indent_em.max(0.0),
            margin_top_em: bs.margin_top_em.max(0.0),
            margin_bottom_em: bs.margin_bottom_em.max(0.0),
            padding_left_em: bs.padding_left_em.max(0.0),
            keep_next: bs.keep_next,
            deco: bs.box_deco(),
            lead_img: None,
            page_break_before: bs.break_before,
        }
    }

    fn list(&mut self, node: &xmlparse::Node, ordered: bool, level: u8, start: usize) {
        let level = level.clamp(1, 4);
        let mut index = start.max(1);
        let items: Vec<&xmlparse::Node> = node.children_named("li");
        let total = items.len();
        for (i, li) in items.iter().enumerate() {
            let marker = if ordered {
                let m = format!("{index}.");
                index += 1;
                m
            } else {
                bullet_for(level).to_string()
            };
            let rev = total.saturating_sub(1).saturating_sub(i);
            self.styled(li, i, rev, i == 0, i + 1 == total, |s| {
                let saved = s.open_block(BlockKind::ListItem, level, Some(marker));
                s.block_style = s.styles.last().cloned().unwrap_or_default();
                s.in_li += 1;
                // 只取 li 的非列表内容，嵌套列表随后单独展开
                for item in &li.seq {
                    match item {
                        SeqItem::Text(t) => {
                            let text = normalize_ws(t);
                            s.push_run(&text);
                        }
                        SeqItem::Elem(ii) => {
                            if let Some(child) = li.children.get(*ii) {
                                let n = child.local();
                                if n == "ul" || n == "ol" {
                                    continue;
                                }
                                s.element(child, 0, 0, false, false);
                            }
                        }
                    }
                }
                s.in_li -= 1;
                s.close_block(saved);
                s.block_style = s.styles.last().cloned().unwrap_or_default();
            });
            // li 内嵌套列表
            for (ci, child) in li.children.iter().enumerate() {
                let n = child.local();
                if n == "ul" || n == "ol" {
                    let sub_start = child
                        .attr("start")
                        .and_then(|v| v.trim().parse::<usize>().ok())
                        .unwrap_or(1);
                    let revc = li.children.len().saturating_sub(1).saturating_sub(ci);
                    self.styled(child, ci, revc, false, false, |s| {
                        s.flush();
                        s.list(child, n == "ol", level + 1, sub_start);
                    });
                }
            }
        }
    }

    fn image(&mut self, node: &xmlparse::Node) {
        let src = node
            .attr("src")
            .or_else(|| node.attr("xlink:href"))
            .or_else(|| node.attr("data-src"))
            .unwrap_or("");
        if src.is_empty() {
            return;
        }
        let path = util::resolve_path(&self.base, src);
        if path.is_empty() {
            return;
        }
        let width_attr = node.attr("width").map(|v| v.trim()).unwrap_or("");
        // 只有带 `%` 的 width 才是「相对版心的宽度」。Mobi7 的 `<img width="44">`
        // 是 CSS px（老 HTML 的像素宽度），过去被当成百分比，导致小图标被拉成
        // 「44% 屏宽」、正文插图则一律顶满版心。
        let attr_pct = if width_attr.ends_with('%') {
            parse_pct(width_attr)
        } else {
            None
        };
        let style_pct = node.attr("style").and_then(|st| {
            let lower = st.to_ascii_lowercase();
            let pos = lower.find("width")?;
            let rest = &lower[pos + 5..];
            let rest = rest.trim_start().trim_start_matches(':').trim();
            let end = rest
                .find(|c: char| c == ';' || c.is_whitespace())
                .unwrap_or(rest.len());
            parse_pct(&rest[..end])
        });
        let width_pct = attr_pct
            .or(style_pct)
            .map(|v| v.clamp(1.0, 100.0));
        self.flush();
        let bs = self.block_style.clone();
        let own = self.styles.last().cloned().unwrap_or_default();
        // 样式表里的百分比宽度（img { max-width: 100% } / width: 80%）与 HTML 属性取较小者，
        // 避免宽图溢出正文栏（KOReader 的 img max-width 行为）
        let width_pct = match (width_pct, bs.width_pct.or(own.width_pct)) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let facts = own.box_deco();
        // 属性里的像素宽高换算成 em：只有图标级别的尺寸才固定，
        // 正文插图继续交给排版层按版心等比缩放（Kindle 的表现也是等比缩放）。
        let base_px = if self.opts.base_px > 4.0 {
            self.opts.base_px
        } else {
            css::BASE_PX
        };
        let attr_em = |v: Option<&str>| -> Option<f32> {
            let t = v?.trim().trim_end_matches(['p', 'x']).trim();
            let px: f32 = t.parse().ok()?;
            if px <= 0.0 {
                return None;
            }
            let em = px / base_px;
            if em <= 3.4 { Some(em) } else { None }
        };
        let attr_w = attr_em(Some(width_attr));
        let attr_h = attr_em(node.attr("height"));
        let w_em = own.width_em.or(attr_w).or(own.height_em);
        let h_em = own.height_em.or(attr_h).or(own.width_em);
        // 楼里头像这类「宽度由样式表按 em 固定、常带边框圆角」的小图，
        // 应与紧随其后的楼层文字排在同一行，而不是各占一整块。
        let is_avatar = w_em.map(|w| w <= 4.0).unwrap_or(false)
            && (facts.is_some() || h_em.is_some());
        if is_avatar && self.runs.is_empty() {
            self.lead_img = Some(ImageRef {
                src: path,
                width_pct,
                w_em,
                h_em,
                deco: facts,
            });
            return;
        }
        let mut b = self.make_block(BlockKind::Image, &bs);
        b.align = Align::Center;
        b.deco = None;
        b.image = Some(ImageRef {
            src: path,
            width_pct,
            w_em,
            h_em,
            deco: facts,
        });
        self.push_block(b);
    }
}

/// svg 里的位图（`<image href|xlink:href="…"/>`）：EPUB3 固定版式的整页图。
///
/// 纯矢量 svg（没有 `<image>` 或多边形之类）返回 None，交给调用方整体跳过。
fn first_svg_bitmap(svg: &xmlparse::Node) -> Option<&xmlparse::Node> {
    let img = svg.find("image")?;
    let src = img
        .attr("xlink:href")
        .or_else(|| img.attr_local("href"))
        .or_else(|| img.attr("href"))?;
    if src.trim().is_empty() {
        None
    } else {
        Some(img)
    }
}

fn parse_pct(s: &str) -> Option<f32> {
    let t = s.trim();
    let t = t.strip_suffix('%').unwrap_or(t);
    t.trim().parse::<f32>().ok()
}

/// 把 Kindle 老引擎的「呈现属性」折算进计算样式。
///
/// Mobi7 引擎不支持 CSS，字号、颜色、对齐、背景全部写在 HTML 属性里
/// （`<font size="+1" color="#333">`、`<p align="center">`、`<body bgcolor>`）；
/// KF8 文档也大量保留了这套老写法。这里按 Kindle 的解释规则换算，
/// 优先级为「样式表 < 呈现属性 < 元素内联 style」。
fn apply_legacy_attrs(node: &xmlparse::Node, st: &mut Style, base_px: f32) {
    let base_px = if base_px > 4.0 { base_px } else { css::BASE_PX };
    match node.local() {
        "font" => {
            if let Some(color) = node.attr("color").and_then(css::parse_color) {
                st.color = Some(color);
            }
            if let Some(size) = node.attr("size") {
                if let Some(px) = legacy_font_px(size, base_px) {
                    st.font_px = px;
                }
            }
            // `face` 指向 Mobi7 的字体名（如 "songti"），需要映射到系统字体链；
            // 当前 Run 还没有字体族字段，留待字体链改造后接入。
        }
        // `<big>` / `<small>` 是 Mobi7 表达相对字号的主要手段
        "big" => st.font_px = (st.font_px * 1.2).min(base_px * 3.0),
        "small" => st.font_px = (st.font_px * 0.83).max(6.0),
        _ => {}
    }
    // 对齐：Mobi7 的居中/右对齐几乎全靠 `align` 属性，UA 样式表默认是两端对齐，
    // 若不覆盖，`<p align="center">` 会被排成正文。
    if let Some(align) = node.attr("align") {
        match align.trim().to_ascii_lowercase().as_str() {
            "center" | "middle" => st.align = ALIGN_CENTER,
            "right" => st.align = ALIGN_RIGHT,
            "justify" => st.align = ALIGN_JUSTIFY,
            "left" => st.align = css::ALIGN_LEFT,
            _ => {}
        }
    }
    if let Some(bg) = node.attr("bgcolor").and_then(css::parse_color) {
        st.background = Some(bg);
    }
    // Mobi7 的块级呈现属性：`height` 是该段前的空白高度，`width` 是首行缩进。
    // 老引擎不认 CSS，整本书的段距与中文首行缩进全靠这两个属性表达，
    // 丢掉就会变成「所有段落顶格且无间距」的纯文本观感。
    if let Some(h) = node.attr("height") {
        if let Some(em) = legacy_len_em(h) {
            st.margin_top_em = em;
        }
    }
    if let Some(w) = node.attr("width") {
        if let Some(em) = legacy_len_em(w) {
            st.indent_em = em;
        }
    }
}

/// Mobi7 长度属性（`0pt` / `2em` / `12pt` / `2`）折算成 em。
fn legacy_len_em(raw: &str) -> Option<f32> {
    let t = raw.trim().to_ascii_lowercase();
    if t.is_empty() {
        return None;
    }
    let (num, unit) = if let Some(v) = t.strip_suffix("em") {
        (v, "em")
    } else if let Some(v) = t.strip_suffix("pt") {
        (v, "pt")
    } else if let Some(v) = t.strip_suffix("px") {
        (v, "px")
    } else {
        (t.as_str(), "em")
    };
    let n: f32 = num.trim().parse().ok()?;
    if !n.is_finite() || n < 0.0 {
        return None;
    }
    Some(match unit {
        // 1em = 12pt（Kindle 老引擎按正文字号 16px、1pt = 1/12em 折算）
        "pt" => n / 12.0,
        "px" => n / css::BASE_PX,
        _ => n,
    })
}

/// Kindle 老引擎的 7 档字号，3 号等于正文字号；`+n` / `-n` 是相对档位。
fn legacy_font_px(size: &str, base_px: f32) -> Option<f32> {
    /// 1..7 档相对正文字号的缩放，数值取自 Kindle 老引擎的实际渲染比例
    const SCALE: [f32; 8] = [0.0, 0.70, 0.85, 1.0, 1.15, 1.32, 1.52, 1.75];
    let t = size.trim();
    if t.is_empty() {
        return None;
    }
    if let Some(rest) = t.strip_prefix('+') {
        let n: f32 = rest.trim().parse().ok()?;
        return Some((base_px * (1.0 + 0.15 * n)).clamp(6.0, base_px * 3.0));
    }
    if let Some(rest) = t.strip_prefix('-') {
        let n: f32 = rest.trim().parse().ok()?;
        return Some((base_px * (1.0 - 0.12 * n)).clamp(6.0, base_px * 3.0));
    }
    let n: i32 = t.parse().ok()?;
    if (1..=7).contains(&n) {
        Some((base_px * SCALE[n as usize]).max(6.0))
    } else {
        None
    }
}

fn bullet_for(level: u8) -> &'static str {
    match level {
        1 => "•",
        2 => "◦",
        3 => "▪",
        _ => "·",
    }
}

fn elem_of(node: &xmlparse::Node, idx: usize, rev: usize, first: bool, last: bool) -> Elem {
    let mut classes = Vec::new();
    if let Some(c) = node.attr("class") {
        for part in c.split_whitespace() {
            classes.push(part.to_string());
        }
    }
    let attrs: Vec<(String, String)> = node
        .attrs
        .iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
        .collect();
    Elem {
        tag: node.local().to_ascii_lowercase(),
        id: node.attr("id").map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
        classes,
        attrs,
        index: idx,
        rev_index: rev,
        first,
        last,
    }
}

/// 链接目标规范化：
/// * `#frag` → 章内锚点；
/// * `http/https/mailto/file` → 原样保留；
/// * 其余相对路径 → `file:<zip 内绝对路径>[#frag]`
pub fn resolve_href(base: &str, href: &str) -> String {
    let h = href.trim();
    if h.is_empty() {
        return String::new();
    }
    if let Some(frag) = h.strip_prefix('#') {
        return format!("#{frag}");
    }
    let lower = h.to_ascii_lowercase();
    for scheme in ["http://", "https://", "mailto:", "file:", "tel:", "ftp://"] {
        if lower.starts_with(scheme) {
            return h.to_string();
        }
    }
    let (path, frag) = match h.split_once('#') {
        Some((p, f)) => (p, Some(f)),
        None => (h, None),
    };
    let path = util::strip_fragment(path);
    let resolved = if path.is_empty() {
        String::new()
    } else {
        util::resolve_path(base, &path)
    };
    match frag {
        Some(f) => format!("file:{resolved}#{f}"),
        None => format!("file:{resolved}"),
    }
}

fn is_block_tag(local: &str) -> bool {
    matches!(
        local,
        "p" | "div"
            | "section"
            | "article"
            | "header"
            | "footer"
            | "main"
            | "aside"
            | "address"
            | "figure"
            | "figcaption"
            | "dl"
            | "dt"
            | "dd"
            | "form"
            | "fieldset"
            | "hgroup"
            | "body"
            | "html"
    )
}

fn trim_runs(runs: &mut Vec<StyledText>, pre: bool) {
    if pre {
        if let Some(first) = runs.first_mut() {
            // 去掉 <pre> 紧跟的换行
            first.text = first.text.trim_start_matches(['\r', '\n']).to_string();
        }
        if let Some(last) = runs.last_mut() {
            last.text = last.text.trim_end_matches(['\r', '\n', ' ']).to_string();
        }
        runs.retain(|r| !r.text.is_empty());
        return;
    }
    if let Some(first) = runs.first_mut() {
        let trimmed = first.text.trim_start().to_string();
        first.text = trimmed;
    }
    if let Some(last) = runs.last_mut() {
        let trimmed = last.text.trim_end().to_string();
        last.text = trimmed;
    }
    runs.retain(|r| !r.text.is_empty());
}

/// 空白归一化：折叠连续空白；CJK 字符之间的换行不产生空格。
fn normalize_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut pending_space = false;
    for c in s.chars() {
        if c.is_whitespace() {
            pending_space = true;
            continue;
        }
        if pending_space {
            if let Some(prev) = out.chars().last() {
                if !(is_cjk(prev) || is_cjk(c)) {
                    out.push(' ');
                }
            }
            pending_space = false;
        }
        out.push(c);
    }
    if pending_space {
        if let Some(prev) = out.chars().last() {
            if !is_cjk(prev) {
                out.push(' ');
            }
        }
    }
    out
}

/// `<pre>` 内保留空白，只统一换行符。
fn normalize_pre(s: &str) -> String {
    s.replace("\r\n", "\n").replace('\r', "\n")
}

fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x2E80..=0x2EFF | 0x3000..=0x303F | 0x3040..=0x30FF | 0x3400..=0x4DBF
        | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0xFE30..=0xFE4F | 0xFF00..=0xFFEF
        | 0x20000..=0x2FA1F)
}

/// 论坛元信息行里需要「像链接一样」呈现的 class 白名单。
///
/// 只覆盖原书实际用到的三类：`span.floor`（楼层号）、`span.author`（作者名）、
/// `p.toc-line`（板块·楼层·页数导航）。其它 class 一律保持正文色。
fn meta_link_tag(node: &xmlparse::Node) -> Option<&'static str> {
    let cls = node.attr("class")?;
    for tok in cls.split_whitespace() {
        match tok {
            "floor" => return Some("floor"),
            "author" => return Some("author"),
            "toc-line" => return Some("toc-line"),
            _ => {}
        }
    }
    None
}

/// 在纯文本里查找第一条裸网址，返回字节区间 `[start, end)`。
///
/// 识别规则（贴近浏览器自动链接 + 论坛阅读器的行为）：
/// - 协议前缀只认 `http://` / `https://` / `www.`（`ftp`、`mailto` 在正文里罕见，
///   且容易误伤 `C:\` 之类路径）；
/// - 起始处必须是行首或空白 / 中文标点 / 左括号，避免 `abc https` 之外的误切；
/// - 结束于空白、控制字符、中文标点、尖括号与引号；
/// - 末尾的英文标点（`. , ; : ! ? ) ] }`）不属于网址，逐字回退。
fn find_url(text: &str) -> Option<(usize, usize)> {
    const PREFIXES: [&str; 3] = ["https://", "http://", "www."];
    const STOP: &str =
        "，。；：！？、（）【】《》〈〉「」『』“”‘’\"'<>｜|\\^`";
    let mut i = 0usize;
    while i < text.len() {
        let rest = &text[i..];
        for pfx in PREFIXES {
            if !rest.starts_with(pfx) {
                continue;
            }
            let head_ok = match text[..i].chars().last() {
                None => true,
                Some(c) => c.is_whitespace() || STOP.contains(c) || matches!(c, '(' | '[' | '{'),
            };
            if !head_ok {
                continue;
            }
            let mut end = i + pfx.len();
            for (k, ch) in rest.char_indices().skip(1) {
                if ch.is_whitespace() || ch.is_control() || STOP.contains(ch) {
                    break;
                }
                end = i + k + ch.len_utf8();
            }
            // 抹掉尾随的英文标点
            while end > i + pfx.len() {
                let last = text[i..end].chars().last().unwrap_or(' ');
                if matches!(last, '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '}' | '\'' | '"') {
                    end -= last.len_utf8();
                } else {
                    break;
                }
            }
            if end > i + pfx.len() {
                return Some((i, end));
            }
        }
        let step = rest.chars().next().map(|c| c.len_utf8()).unwrap_or(1);
        i += step;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::css::StyleConfig;

    fn engine(mode: usize) -> Engine {
        let cfg = StyleConfig {
            mode,
            ..Default::default()
        };
        Engine::build(&cfg, &[], None)
    }

    fn parse(html: &str, mode: usize) -> Chapter {
        parse_chapter(html, "OEBPS/text", "回退标题", &engine(mode), &ParseOpts::default())
    }

    #[test]
    fn mobi7_font_size_shorthand_scales() {
        // Mobi7 的 <font size> 只有 1–7 档，±n 相对基准字号
        let base = 16.0f32;
        assert!(legacy_font_px("7", base).unwrap() > legacy_font_px("3", base).unwrap());
        assert!(legacy_font_px("1", base).unwrap() < base);
        assert!(legacy_font_px("+2", base).unwrap() > base);
        assert!(legacy_font_px("-1", base).unwrap() < base);
        assert!(legacy_font_px("abc", base).is_none());
    }

    #[test]
    fn mobi7_height_width_become_spacing_and_indent() {
        // height 在 Mobi7 里表示段前空白，width 表示首行缩进
        assert!((legacy_len_em("1em").unwrap() - 1.0).abs() < 1e-3);
        assert!((legacy_len_em("12pt").unwrap() - 1.0).abs() < 1e-3);
        assert!((legacy_len_em("2").unwrap() - 2.0).abs() < 1e-3);
        assert!(legacy_len_em("-3").is_none());
        assert!(legacy_len_em("").is_none());
    }

    #[test]
    fn mobi7_pagebreak_marks_next_block() {
        let html = r#"<html><body><p>甲</p><mbp:pagebreak/><p>乙</p></body></html>"#;
        let ch = parse(html, 1);
        let idx = ch.blocks.iter().position(|b| b.page_break_before).expect("应有分页块");
        assert!(ch.blocks[idx].plain_text().contains('乙'));
        assert!(!ch.blocks[0].page_break_before);
    }

    #[test]
    fn mobi7_paragraph_attrs_reach_block() {
        // 真实 Mobi7 书的段距/缩进就靠这两个属性，丢了正文会全部顶格
        let html = r#"<html><body><p height="1em" width="0.5em">缩进段</p><p>普通段</p></body></html>"#;
        let ch = parse(html, 1);
        assert!((ch.blocks[0].margin_top_em - 1.0).abs() < 1e-3);
        assert!((ch.blocks[0].indent_em - 0.5).abs() < 1e-3);
        // 无属性段沿用样式模式的默认缩进，不被前一段的 width 牵连
        assert!(ch.blocks[1].indent_em > ch.blocks[0].indent_em);
    }

    #[test]
    fn paragraphs_and_inline() {
        let html = r#"<html><body><h1>标题</h1><p>第一段 <b>粗体</b> 与 <i>斜体</i>。</p><p>第二段</p></body></html>"#;
        let ch = parse(html, 1);
        assert_eq!(ch.heading, "标题");
        assert!(ch.blocks.len() >= 3);
        let p = ch
            .blocks
            .iter()
            .find(|b| b.plain_text().contains("第一段"))
            .expect("段落");
        assert!(p.runs.iter().any(|r| r.style.bold));
        assert!(p.runs.iter().any(|r| r.style.italic));
    }

    #[test]
    fn list_items() {
        let html = r#"<body><ol><li>甲</li><li>乙<ul><li>乙一</li></ul></li></ol></body>"#;
        let ch = parse(html, 1);
        let items: Vec<&Block> = ch
            .blocks
            .iter()
            .filter(|b| b.kind == BlockKind::ListItem)
            .collect();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].marker.as_deref(), Some("1."));
        assert_eq!(items[2].level, 2);
    }

    #[test]
    fn image_block() {
        let html = r#"<body><p><img src="../Images/a.png" width="80%"/></p></body>"#;
        let ch = parse_chapter(
            html,
            "OEBPS/Text",
            "t",
            &engine(1),
            &ParseOpts::default(),
        );
        let img = ch
            .blocks
            .iter()
            .find(|b| b.image.is_some())
            .expect("图片块");
        assert_eq!(
            img.image.as_ref().map(|i| i.src.as_str()),
            Some("OEBPS/Images/a.png")
        );
        assert_eq!(img.image.as_ref().and_then(|i| i.width_pct), Some(80.0));
    }

    #[test]
    fn book_style_indent() {
        let html = r#"<body><p>正文</p></body>"#;
        let ch = parse(html, 1);
        let p = ch.blocks.first().expect("段落");
        assert!(p.indent_em > 1.5, "标准书籍样式应有 2em 首行缩进");
        assert!(p.justify);
        assert_eq!(p.margin_top_em, 0.0);
    }

    #[test]
    fn standard_html_has_margins() {
        let html = r#"<body><p>正文</p></body>"#;
        let ch = parse(html, 2);
        let p = ch.blocks.first().expect("段落");
        assert!(p.margin_top_em > 0.5);
        assert_eq!(p.indent_em, 0.0);
    }

    #[test]
    fn inline_style_and_color() {
        let html = r#"<body><p style="color:#ff0000;font-size:20px">红字</p></body>"#;
        let ch = parse(html, 2);
        let p = ch.blocks.first().expect("段落");
        let r = &p.runs[0];
        assert_eq!(r.style.color, Some(Color32::from_rgb(255, 0, 0)));
        assert!((r.style.font_px - 20.0).abs() < 0.5);
    }

    #[test]
    fn links_and_anchors() {
        let html = r##"<body><p id="top">首</p><p><a href="#top">回顶部</a> 与 <a href="https://e.com/x">外链</a></p></body>"##;
        let ch = parse(html, 1);
        assert_eq!(ch.anchor_block("top"), Some(0));
        assert_eq!(ch.links.len(), 2);
        assert_eq!(ch.links[0], "#top");
        assert!(ch.links[1].starts_with("https://"));
        let p = ch.blocks.last().unwrap();
        assert!(p.runs.iter().any(|r| r.style.link > 0));
    }

    #[test]
    fn hidden_elements_dropped() {
        let html = r#"<body><p style="display:none">隐藏</p><p>可见</p></body>"#;
        let ch = parse(html, 2);
        assert!(!ch.blocks.iter().any(|b| b.plain_text().contains("隐藏")));
        assert!(ch.blocks.iter().any(|b| b.plain_text().contains("可见")));
    }

    #[test]
    fn table_rows() {
        let html = r#"<body><table><tr><th>名</th><th>值</th></tr><tr><td>a</td><td>1</td></tr></table></body>"#;
        let ch = parse(html, 2);
        let rows: Vec<&Block> = ch
            .blocks
            .iter()
            .filter(|b| b.kind == BlockKind::TableRow)
            .collect();
        assert_eq!(rows.len(), 2);
        assert!(rows[0].plain_text().contains("名"));
        assert!(rows[0].runs.iter().any(|r| r.style.bold));
    }
}
