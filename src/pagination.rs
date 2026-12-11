//! 排版与分页：把 `html::Chapter` 转换成按列高切好的「段落片段（Seg）」序列。
//!
//! 关键设计：
//! * 文本用 egui 的 `LayoutJob` 做一次排版，再按「列高」把 galley 的行切成多段，
//!   每段记录可见高度，绘制时用裁剪矩形截断，避免为每页重复排版整章文字。
//! * 只有被切断的那部分文字会在下一页重新排版一次（`byte_from` 之后的剩余文本），
//!   因此排版复杂度与页数线性相关，不会出现每帧解析。
//! * 样式全部来自 `html::Block` / `html::Run`（已由 CSS 引擎计算完毕）：
//!   字号、颜色、背景、粗细、斜体、下划线、删除线、上下标、字距、行高、对齐、
//!   首行缩进、段间距与左右内边距。
//! * 图片按已知的原始像素尺寸等比缩放，不支持的格式直接跳过。
use std::sync::Arc;

use egui::text::{FontFamily, LayoutJob, TextFormat};
use egui::{Align, Color32, FontId, Galley, Stroke, Vec2};

use crate::css;
use crate::fixed::FixedPage;
use crate::fonts;
use crate::html::{Align as HAlign, Block, BlockKind, Chapter};

/// 楼层卡片（带外框的容器盒）之间的恒定间距。
///
/// 基准阅读器逐像素实测：卡片高 86~87px、卡片间隙恒定 42px、卡片周边 128~129px。
/// 旧实现按原书 `div.post { margin: 0.85em 0 }` 折算，卡片间隙只有 8~15px，
/// 相邻卡片挤在一起，且首张卡片（前面没有兄弟可折叠）与后续卡片的间隙还不一致。
pub const CARD_GAP_PX: f32 = 18.0;

/// 卡片间隙（楼层卡上下外边距兜底）。默认对齐基准阅读器实测的 14~22px 卡间隙，
/// 支持 `EPUBRUST_GAP` 环境变量覆盖，便于像素脚本标定而不必重编译。
pub fn card_gap() -> f32 {
    static ENV: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
    *ENV.get_or_init(|| {
        std::env::var("EPUBRUST_GAP")
            .ok()
            .and_then(|s| s.trim().parse::<f32>().ok())
            .map(|v| v.clamp(0.0, 120.0))
            .unwrap_or(CARD_GAP_PX)
    })
}

/// 正文文字块的纵向外边距缩放系数。
///
/// 基准阅读器的段间距恒等于行距：正文段落不额外叠加上下外边距。
/// 而本书 `p.tx { margin: 0.28em 0 }` 会在每段上下各撑出 0.28 行高，
/// 实测段间距被拉到 47px（基准 30px，正好等于一个行盒）。
/// 正文看上去像被逐段折断。因此段落 / 引用 / 列表这类纯文字块只保留行距节奏；
/// 标题、分隔线、图片仍按原始 margin 推进，避免标题与正文黏连。
fn vgap_scale(kind: BlockKind) -> f32 {
    match kind {
        BlockKind::Paragraph | BlockKind::Quote | BlockKind::ListItem => 0.0,
        _ => 1.0,
    }
}

/// 片段内「最后一个完整行」的行底高度（相对片段顶部）。
///
/// 排版层把一个段落按列高切成多段时，每一段携带的 galley 是从**本段起点到段落
/// 末尾的完整 galley**，只在绘制时用裁剪框截出本段该显示的行。因此裁剪下沿必须
/// 按 galley 的真实行框算出，不能用 `Seg::height`：
/// 段首带行内头像（`Seg.lead`）时 `height` 被抬到头像高度，比行高多出几像素。
/// 拿它当裁剪下沿就会漏出下一行字 —— 真实截图上表现为「上下两行文字叠印」，
/// 但 `Seg` 区间本身并不重叠（所以旧自检计数是 0）。
///
/// 绘制层（`app::text_seg_clip`）与自检（`selftest`）共用本函数，
/// 保证「检查口径」=「绘制口径」。
pub fn seg_row_bottom(galley: &Galley, h: f32) -> f32 {
    let mut row_bottom = 0.0f32;
    for pr in galley.rows.iter() {
        // PlacedRow.pos 是该行左上角，Row.size 是该行实际占位尺寸。
        let top = pr.pos.y;
        // 该行起点已经落在片段之外：后续行一律不要
        if top > h - 0.25 {
            break;
        }
        let bottom = pr.pos.y + pr.row.size.y;
        if bottom <= h + 0.75 {
            row_bottom = row_bottom.max(bottom);
        } else {
            break;
        }
    }
    // 一行都取不到（极端窄高片段）时退回片段高度。
    if row_bottom > 0.5 { row_bottom } else { h }
}

/// 与主题相关的文字颜色（排版时写入 galley，主题变化会触发重新排版）。
#[derive(Clone, Copy, Debug)]
pub struct Colors {
    pub fg: Color32,
    pub heading: Color32,
    pub quote: Color32,
    pub code: Color32,
    /// 链接色（样式表未指定颜色时使用）
    pub link: Color32,
}

/// 影响排版结果的版式参数。
#[derive(Clone, Copy, Debug)]
pub struct TextStyle {
    /// 用户设定的正文字号（px）。CSS 里的字号会按 `font_size / 16` 等比缩放。
    pub font_size: f32,
    /// 行距倍数（1.0 = 单倍），已由 `ParseOpts::line_scale` 折算进块样式
    pub line_spacing: f32,
    /// 页边距（由 app 层在计算可用区域时已扣除，字段保留供排版扩展）。
    #[allow(dead_code)]
    pub margin: f32,
    pub column_gap: f32,
    /// 实际生效的列数（1 或 2）。
    pub columns: usize,
}

impl TextStyle {
    pub fn line_height(&self) -> f32 {
        (self.font_size * self.line_spacing).max(self.font_size * 1.05)
    }

    /// 样式缩放系数：把 CSS 里的 px 换算成当前用户字号下的 px。
    pub fn style_scale(&self) -> f32 {
        (self.font_size / css::BASE_PX).clamp(0.3, 4.0)
    }
}

/// 一个排版片段：要么是一段（可能被裁剪的）文字，要么是图片，要么是分隔线。
#[derive(Clone)]
pub enum SegKind {
    Text {
        galley: Arc<Galley>,
        /// 列表符号（绘制在缩进左侧）。
        marker: Option<String>,
    },
    Image { path: String, size: Vec2 },
    Rule,
}

#[derive(Clone)]
pub struct Seg {
    /// 文档内的纵向起点（自文档顶部算起）。
    pub y: f32,
    /// 实际占用高度（文字段可能小于 galley 高度，超出部分被裁剪）。
    pub height: f32,
    /// 对应的 block 下标（用于进度 / 锚点定位）。
    pub block: usize,
    /// 该文本段起始字节偏移（相对 block 全文）。
    #[allow(dead_code)]
    pub byte_from: usize,
    /// 文字左侧缩进（列左 + 引用 / 内边距）。恒为 >= 0，即块左边界永远是
    /// 「列左 + 合法内边距」，绝不允许被推出列左边界之外。
    pub indent: f32,
    /// 水平对齐补偿（绘制原点右移量）。
    ///
    /// epaint 的 `halign` 已经在排版阶段把行内字形平移到以 0 为基准：
    /// Center 下字形落在 `[-w/2, +w/2]`，RIGHT 下落在 `[-w, 0]`。
    /// 而 `Painter::galley(pos, ..)` 的 `pos` 就是 galley 的一个绝对零点，
    /// 所以居中 / 右对齐的段必须把绘制原点右移 `w/2` / `w`，否则整行会向左
    /// 溢出列左边界并被裁剪 —— 表现正是「标题整行左侧缺若干字」。
    pub align_dx: f32,
    /// 是否在左侧画引用竖线
    pub bar: bool,
    /// 表格行（上下画横线）
    pub table_row: bool,
    /// 段内链接区间（起始字节, 结束字节, 链接下标），供点击跳转
    pub links: Vec<(usize, usize, u16)>,
    /// 行首前置小图（论坛楼里头号头像等），绘制在块左、与本段首行顶部对齐
    pub lead: Option<Lead>,
    pub kind: SegKind,
}

/// 段落首行左侧的行内小图（论坛楼号头像）。
///
/// 原书 CSS 把头像写成 `p > img` 行内小图（`width:1.7em; float:left`），
/// 排版时已把「头像宽 + 间隙」并进首行缩进，这里额外记录**相对列左的绘制位置**，
/// 让绘制层不必反推缩进构成（缩进里还混着 padding / text-indent，无法区分）。
#[derive(Clone, Debug)]
pub struct Lead {
    pub path: String,
    pub size: Vec2,
    /// 相对列左的水平位移（= 该块的左内边距边界）
    pub dx: f32,
    /// 相对本段首行顶部的垂直位置。
    pub dy: f32,
    pub deco: Option<css::BoxFacts>,
}

impl Seg {
    pub fn bottom(&self) -> f32 {
        self.y + self.height
    }

    /// 命中测试：给定 galley 内字节位置，返回链接下标（0-based）。
    pub fn link_at(&self, byte: usize) -> Option<u16> {
        self.links
            .iter()
            .find(|(a, b, _)| byte >= *a && byte < *b)
            .map(|(_, _, l)| *l)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Page {
    pub y0: f32,
    pub y1: f32,
    /// 本页第一个片段的下标
    pub seg_start: usize,
    /// 本页第一个片段所属的 block
    pub block: usize,
}

/// 一个装饰盒（论坛帖子外框 / 引用虚线框 / 标题分隔线等）在当前页上的矩形。
#[derive(Clone, Copy, Debug)]
pub struct BoxRect {
    /// 所在页（0-based）。
    pub page: usize,
    /// 文档坐标系下的矩形（y 与 `Seg::y` 同一基准）。
    pub rect: egui::Rect,
    pub facts: css::BoxFacts,
    /// 盒子在本页的这一段是否为整盒的第一段（只有首段画上边框 / 留上内边距）
    pub first: bool,
    /// 是否为整盒的最后一段（只有末段画下边框 / 留下内边距）
    pub last: bool,
}

#[derive(Clone)]
pub struct Doc {
    pub segs: Vec<Seg>,
    pub pages: Vec<Page>,
    /// 装饰盒矩形（按页面顺序排列）
    pub boxes: Vec<BoxRect>,
    /// body 背景色（原书 CSS 的浅灰版心底色）
    pub page_bg: Option<Color32>,
    /// body 左右外边距（版心内缩，px）。
    pub margin_left: f32,
    pub margin_right: f32,
    /// 收窄后的版心宽度（列宽 - 左右外边距）。
    ///
    /// 绘制层必须用它而不是原始列宽：原书 `body { margin: 0 .6em }` 把版心收窄后，
    /// 文字、分隔线、表格行、装饰盒都应止于版心右边界，否则右端会拖出一条空白。
    pub col_width: f32,
    #[allow(dead_code)]
    pub total_height: f32,
    /// 本次排版覆盖的块区间 `[block_from, block_to)`（全局块下标）。
    ///
    /// 超大单章（知乎合集这类一本书十万级块）一次排完整章要几十秒到几分钟，
    /// 期间界面只能等。这里把章节切成若干「排版分片」，一次只排一片，
    /// 翻到片末再续排下一片，首屏立刻可见。
    pub block_from: usize,
    pub block_to: usize,
    /// 本章块总数（判断是否还有未排的分片）。
    pub blocks_total: usize,
    /// 固定版式页面：整章就是一页「整页插图 + 绝对定位文字」。
    ///
    /// 为 `None` 时 `segs` / `boxes` 全为空，绘制层改走 `app::draw_fixed_page`
    /// —— 按页面逻辑坐标缩放后原样还原，文字压在插图之上，不再被流式排版
    /// 挤到图片下方。
    pub fixed: Option<FixedPage>,
}

impl Doc {
    /// 本章是否还有尚未排版的分片（`block_to` 之后还有块）。
    pub fn has_more(&self) -> bool {
        self.fixed.is_none() && self.block_to < self.blocks_total
    }

    /// 把后续分片的排版结果接到本片之后（页码、坐标、装饰盒整体后移）。
    ///
    /// 分片各自从文档坐标 0 开始排版，拼接时整体后移到「已排片占用页数」之后，
    /// 这样页码在全章内连续，翻页 / 进度 / 书签都不需要区分分片。
    pub fn append_range(&mut self, more: Doc, col_height: f32) {
        if more.segs.is_empty() && more.pages.is_empty() {
            self.block_to = self.block_to.max(more.block_to);
            return;
        }
        let page_off = self.pages.len();
        let seg_off = self.segs.len();
        let y_off = page_off as f32 * col_height;
        let box_off = self.boxes.len();

        for mut seg in more.segs {
            seg.y += y_off;
            self.segs.push(seg);
        }
        for mut page in more.pages {
            page.y0 += y_off;
            page.y1 += y_off;
            page.seg_start += seg_off;
            self.pages.push(page);
        }
        for mut b in more.boxes {
            b.page += page_off;
            b.rect = egui::Rect::from_min_max(
                egui::Pos2::new(b.rect.min.x, b.rect.min.y + y_off),
                egui::Pos2::new(b.rect.max.x, b.rect.max.y + y_off),
            );
            self.boxes.insert(box_off, b);
        }
        self.block_to = more.block_to;
        self.blocks_total = more.blocks_total;
        self.total_height = self.segs.last().map(|s| s.bottom()).unwrap_or(0.0);
    }

    /// 每个 block 所在的页码（0-based）。
    pub fn page_of_block(&self, block: usize) -> usize {
        for (i, p) in self.pages.iter().enumerate() {
            if p.block >= block {
                return i;
            }
        }
        self.pages.len().saturating_sub(1)
    }

    /// 页码对应的 block（用于书签 / 进度）。
    pub fn block_at_page(&self, page: usize) -> usize {
        self.pages
            .get(page)
            .map(|p| p.block)
            .unwrap_or_else(|| self.pages.last().map(|p| p.block).unwrap_or(0))
    }
}

/// 固定版式章节的 `Doc`：整章 == 一页。
///
/// 这里不做任何流式分页，只保留一条 `Page` 记录（翻页、进度、书签都按页数组
/// 计算，缺一条会被当成空章直接跳过）。`margin_left/right` 归零、`col_width`
/// 记整列宽，让绘制层拿到干净的整列矩形去等比缩放整页。
fn build_fixed_doc(page: &FixedPage, col_width: f32, col_height: f32) -> Doc {
    let w = col_width.max(40.0);
    let h = col_height.max(40.0);
    Doc {
        segs: Vec::new(),
        pages: vec![Page {
            y0: 0.0,
            y1: h,
            seg_start: 0,
            block: 0,
        }],
        boxes: Vec::new(),
        page_bg: page.bg,
        margin_left: 0.0,
        margin_right: 0.0,
        col_width: w,
        total_height: h,
        block_from: 0,
        block_to: 0,
        blocks_total: 0,
        fixed: Some(page.clone()),
    }
}

/// 构造整章排版结果。
pub fn build_doc(
    ctx: &egui::Context,
    chapter: &Chapter,
    style: &TextStyle,
    col_width: f32,
    col_height: f32,
    colors: &Colors,
    img_size: &dyn Fn(&str) -> Option<(f32, f32)>,
) -> Doc {
    build_doc_range(
        ctx,
        chapter,
        style,
        col_width,
        col_height,
        colors,
        img_size,
        0,
        usize::MAX,
    )
}

/// 按块区间构造排版结果（分片排版）。
///
/// `block_from` 是本次从第几块开始排，`max_blocks` 是最多排多少块。
/// 一次排完整章在超大单章（十万级块）上要几十秒，分片后首屏只需排一小段，
/// 翻到片末再由 UI 请求下一片并拼接到已有页上。
#[allow(clippy::too_many_arguments)]
pub fn build_doc_range(
    ctx: &egui::Context,
    chapter: &Chapter,
    style: &TextStyle,
    col_width: f32,
    col_height: f32,
    colors: &Colors,
    img_size: &dyn Fn(&str) -> Option<(f32, f32)>,
    block_from: usize,
    max_blocks: usize,
) -> Doc {
    // 固定版式（DK 图文书）：一章即一页，整页插图 + 绝对定位文字。
    // 交给流式排版只会把「文字层」和「图片层」前后的内容各排一遍（书里 145 个
    // pageXXX 都带绝对定位，坐标被丢弃后它们按文档顺序堆成一列），
    // 于是文字被挤到图片下方、后续章节彻底乱序 —— 必须走整页还原。
    if let Some(page) = &chapter.fixed {
        crate::util::fixed_log(&format!(
            "[build_doc] fixed chapter items={} size={:.1}x{:.1} col={:.1}x{:.1}",
            page.items.len(),
            page.width,
            page.height,
            col_width,
            col_height
        ));
        return build_fixed_doc(page, col_width, col_height);
    }
    // 原书版心：`body { margin: 0 .6em; padding: 0 1em }` 这类声明把正文整体内缩。
    // 旧实现把 margin 存进 Doc 却从不使用，版心宽度按整列算，于是
    // 「原书是窄版心 + 页面浅灰底，EPUBRust 是满宽 + 无底色」——这是用户反馈
    // 「原书排版还原不了」最直观的一条。这里在排版阶段就把版心收窄，
    // 让分页、换行、装饰盒宽度全部基于真实版心。
    let raw_w = col_width.max(40.0);
    let limit = raw_w * 0.22;
    let ml = chapter.margin_left_px.clamp(0.0, limit);
    // 只写了左外边距时按对称处理（原书 `margin: 0 .6em` 的简写解析后左右可能不等长）
    let mr_raw = if chapter.margin_right_px > 0.5 {
        chapter.margin_right_px
    } else {
        ml
    };
    let mr = mr_raw.clamp(0.0, limit);
    let inner_w = (raw_w - ml - mr).max(raw_w * 0.5);
    let total_blocks = chapter.blocks.len();
    let from = block_from.min(total_blocks);
    let end = from.saturating_add(max_blocks).min(total_blocks);
    let mut l = Layout {
        ctx,
        style: *style,
        col_width: inner_w,
        col_height: col_height.max(40.0),
        colors: *colors,
        img_size,
        y: 0.0,
        page: 0usize,
        segs: Vec::new(),
        cur_block: 0,
        marker: None,
        indent: 0.0,
        align_dx: 0.0,
        bar: false,
        table_row: false,
        space_w: std::cell::Cell::new(0.0),
        block_decos: Vec::new(),
        ranges: chapter.boxes.clone(),
        lead: None,
        page_bg: chapter.page_bg,
        margin_left: ml,
        margin_right: mr,
        pending_mb: 0.0,
        block_from: from,
        block_to: end,
        blocks_total: total_blocks,
    };
    // 「整卡片不拆页」：容器盒（`div.post` 帖子卡片）同样是
    // `page-break-inside: avoid`，必须整卡落在同一页。旧实现只对「单块装饰盒」
    // 做试探—回滚，多段容器卡片照旧被页边界切开：上一页底部画一条封口底边线，
    // 下一页顶部画一条封口顶边线，两页在文档坐标里是连续的，于是这两条线贴成
    // 紧挨的两根横线（用户反馈「上下两个线条贴在一起」）。
    // 这里以容器范围为粒度重做一次试探—回滚：整卡装得下一页时，整卡推到下页。
    let mut forced: std::collections::HashSet<usize> = std::collections::HashSet::new();
    // 已进入但还没排完的卡片：卡首块索引 -> 进入前的状态。
    // 整卡是否跨页只能看**卡尾块**（`range.end`）才能判断——卡首块刚排完时页面
    // 当然还没变，旧写法在卡首块上判断，条件永远不成立，卡片照样被页边界切开。
    let mut card_snaps: std::collections::HashMap<usize, Snap> = std::collections::HashMap::new();
    let mut i = from;
    while i < end {
        let block = &chapter.blocks[i];
        l.cur_block = i;
        // 容器盒（`div.post` 卡片等）自带的外边距：原书 `margin:0.85em 0`。
        // 旧实现只把容器盒当装饰矩形，margin 被彻底丢弃，卡片之间只剩内层段落的
        // 边距，实测间距约 9px；按 0.85em 随字号还原后间距回到约 14px。
        l.enter_containers(i);
        // 本块若是一张卡片的起始块，记住进入卡片前的状态，供整卡回退重排
        let card_start = l.ranges.iter().find(|r| r.start == i).map(|r| r.start);
        if let Some(cs) = card_start {
            card_snaps.insert(cs, l.snapshot());
        }
        // 「整块不拆页」：原书 `div.post { page-break-inside: avoid }` 要求一张帖子卡
        // 不被从中间切开。旧实现按段无脑往下排，卡片一旦跨页，首段落在上一页底部、
        // 末段落在下一页顶部，上下两条边框分别被两页的页边裁掉，出现「卡片没有上下边框」。
        let snap = l.snapshot();
        l.place_block(block);
        if block.deco.is_some() && l.page != snap.page {
            // 跨页了：整块高度能装进一页、且当前页已经排过内容时，整体推到下一页重排。
            let need = l.segs[snap.segs..]
                .last()
                .map(|s| s.bottom())
                .unwrap_or(snap.y)
                - snap.y;
            let page_h = l.col_height;
            let used = snap.y - snap.page as f32 * page_h;
            if need <= page_h * 0.92 && used > 1.0 {
                l.restore(snap);
                l.new_page();
                l.place_block(block);
            }
        }
        l.leave_containers(i);
        // 整卡跨页处理：排到卡片的**末块**时才知道这张卡是否被页边界切开。
        // 若切开且整卡装得下一页，回滚到卡首之前、换页、整卡重排。
        let card_end = l.ranges.iter().find(|r| r.end == i).map(|r| r.start);
        if let Some(cs) = card_end {
            if let Some(card_snap) = card_snaps.remove(&cs) {
                if l.page != card_snap.page && !forced.contains(&cs) {
                    let need = l.segs[card_snap.segs..]
                        .last()
                        .map(|s| s.bottom())
                        .unwrap_or(card_snap.y)
                        - card_snap.y;
                    let page_h = l.col_height;
                    let used = card_snap.y - card_snap.page as f32 * page_h;
                    if need <= page_h * 0.92 && used > 1.0 {
                        l.restore(card_snap);
                        l.new_page();
                        forced.insert(cs);
                        i = cs;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }
    l.finish()
}

/// 排版状态快照：用于「整块不拆页」的试探—回滚。
struct Snap {
    page: usize,
    y: f32,
    segs: usize,
    decos: usize,
    indent: f32,
    align_dx: f32,
    bar: bool,
    table_row: bool,
    marker: Option<String>,
    lead: Option<Lead>,
    /// 上一张容器盒（卡片）已推进的下外边距，用于与下一张卡片的
    /// 上外边距（CSS 折叠：取较大者，而不是相加）
    pending_mb: f32,
}

struct Layout<'a> {
    ctx: &'a egui::Context,
    style: TextStyle,
    col_width: f32,
    col_height: f32,
    colors: Colors,
    img_size: &'a dyn Fn(&str) -> Option<(f32, f32)>,
    y: f32,
    page: usize,
    segs: Vec<Seg>,
    cur_block: usize,
    marker: Option<String>,
    indent: f32,
    /// 当前块的水平对齐补偿（见 `Seg::align_dx`）。
    align_dx: f32,
    bar: bool,
    table_row: bool,
    space_w: std::cell::Cell<f32>,
    /// 单块装饰盒：块下标 → 装饰盒
    block_decos: Vec<(usize, css::BoxFacts)>,
    /// 跨块容器装饰盒（来自 `Chapter::boxes`）
    ranges: Vec<crate::html::BoxRange>,
    /// 待挂到下一段首行的前置小图（论坛头像）
    lead: Option<Lead>,
    page_bg: Option<Color32>,
    margin_left: f32,
    margin_right: f32,
    /// 上一张容器盒已推进的下外边距（px），与下一张卡片的 `margin_top` 折叠
    pending_mb: f32,
    /// 本次排版的块区间（全局块下标）与本章块总数，写进 `Doc` 供分片续排判断
    block_from: usize,
    block_to: usize,
    blocks_total: usize,
}

impl<'a> Layout<'a> {
    /// 记录当前排版状态，供「整块不拆页」试探失败后回滚。
    fn snapshot(&self) -> Snap {
        Snap {
            page: self.page,
            y: self.y,
            segs: self.segs.len(),
            decos: self.block_decos.len(),
            indent: self.indent,
            align_dx: self.align_dx,
            bar: self.bar,
            table_row: self.table_row,
            marker: self.marker.clone(),
            lead: self.lead.clone(),
            pending_mb: self.pending_mb,
        }
    }

    fn restore(&mut self, s: Snap) {
        self.page = s.page;
        self.y = s.y;
        self.segs.truncate(s.segs);
        self.block_decos.truncate(s.decos);
        self.indent = s.indent;
        self.align_dx = s.align_dx;
        self.bar = s.bar;
        self.table_row = s.table_row;
        self.marker = s.marker;
        self.lead = s.lead;
        self.pending_mb = s.pending_mb;
    }

    fn page_top(&self) -> f32 {
        self.page as f32 * self.col_height
    }

    fn page_bottom(&self) -> f32 {
        self.page_top() + self.col_height
    }

    fn new_page(&mut self) {
        self.page += 1;
        self.y = self.page_top();
    }

    /// 确保下一段内容能放进当前页；返回 false 表示空间不足需要换页。
    fn fits(&self, height: f32) -> bool {
        self.y + height <= self.page_bottom() + 0.5
    }

    fn push_seg(&mut self, kind: SegKind, height: f32, byte_from: usize) {
        self.push_seg_links(kind, height, byte_from, Vec::new());
    }

    fn push_seg_links(
        &mut self,
        kind: SegKind,
        height: f32,
        byte_from: usize,
        links: Vec<(usize, usize, u16)>,
    ) {
        let seg = Seg {
            y: self.y,
            height,
            block: self.cur_block,
            byte_from,
            indent: self.indent.max(0.0),
            align_dx: self.align_dx.max(0.0),
            bar: self.bar,
            table_row: self.table_row,
            links,
            lead: self.lead.take(),
            kind,
        };
        self.y += height;
        self.segs.push(seg);
    }

    /// 段前间距：如果放不下就直接换页（避免页首出现大片空白）。
    fn advance(&mut self, gap: f32) {
        if self.y <= self.page_top() + 0.01 {
            return; // 页首不加间距
        }
        if gap <= 0.0 {
            return;
        }
        if self.fits(gap) {
            self.y += gap;
        } else {
            self.new_page();
        }
    }

    /// 容器盒上外边距：原书 `div.post { margin: 0.85em 0 }`。
    ///
    /// CSS 规定相邻兄弟的上下外边距会折叠（取较大者，而不是相加），所以这里扣掉
    /// 上一张卡片已经推进的下外边距，只补差额。
    ///
    /// 间距值不再直接取 `0.85em × 字号`（本书只有约 15px，卡片会挤成一坨，
    /// 与基准阅读器实测的 42px 差一倍多），而是用基准实测的卡片间隙
    /// `CARD_GAP_PX` 兜底：出版方明明写了更大的外边距时仍尊重原书。
    fn enter_containers(&mut self, block: usize) {
        let scale = self.style.style_scale();
        let mut mt = 0.0f32;
        let mut pad_top = 0.0f32;
        for r in &self.ranges {
            if r.start == block {
                let px = r.mt_em.max(0.0) * r.em_px.max(4.0) * scale;
                if px > mt {
                    mt = px;
                }
                pad_top = pad_top.max(r.facts.pad_top.max(0.0));
            }
        }
        if mt > 0.0 {
            mt = mt.max(card_gap());
        }
        // 盒子矩形在 `emit()` 里是「内容顶 - pad_top」，所以卡片之间的空白要留出
        // 两张卡各自的 padding 才等价于两张外框之间的间距；只推进 margin 会让
        // 上卡底边与下卡顶边相互压住（实测 -2.6px，看上去两条线贴在一起）。
        let prev_mb = self.pending_mb;
        self.pending_mb = 0.0;
        if mt <= 0.0 && pad_top <= 0.0 && prev_mb <= 0.0 {
            return;
        }
        // 页首也要保留本卡的间距：分页时上一页底部的卡底框线往往正好被裁到
        // 页底（`emit()` 把盒子 min 到 page_bot），而新一页是从 page_top 起排，
        // 若在页首把间距整个吞掉，上一页的卡底线与本页的卡顶线就会落在同一个
        // y 上，看上去就是「上下两条线贴在一起」。这里只在承接上一页内容时
        // （prev_mb > 0）补回间距，章节首页仍从页顶开始。
        if self.y <= self.page_top() + 0.01 && prev_mb > 0.0 {
            let keep = (mt + pad_top).min(self.col_height * 0.25);
            self.y += keep.max(card_gap().min(self.col_height * 0.25));
            return;
        }
        // 折叠：上一张卡已推进的 margin-bottom 与本卡 margin-top 取较大者，
        // 差额在这里补；本卡的 pad_top 始终另外补（上一卡的 pad_bottom 已在
        // `leave_containers` 推进），合起来才是两张外框之间的净间距。
        let extra = (mt - prev_mb).max(0.0);
        self.advance_gap(extra + pad_top);
    }

    /// 容器盒下外边距：卡片收尾后推进 `margin-bottom`（同样以 `CARD_GAP_PX` 兜底），
    /// 并记入 `pending_mb` 供下一张卡片做折叠。
    ///
    /// 与上边距同理，`pad_bottom` 必须一起推进：外框底边比最后一行文字低
    /// `pad_bottom`，漏掉它会让下一张卡的外框顶线落到本卡外框内部。
    fn leave_containers(&mut self, block: usize) {
        let scale = self.style.style_scale();
        let mut mb = 0.0f32;
        let mut pad_bottom = 0.0f32;
        for r in &self.ranges {
            if r.end == block {
                let px = r.mb_em.max(0.0) * r.em_px.max(4.0) * scale;
                if px > mb {
                    mb = px;
                }
                pad_bottom = pad_bottom.max(r.facts.pad_bottom.max(0.0));
            }
        }
        if mb <= 0.0 && pad_bottom <= 0.0 {
            return;
        }
        let mb = if mb > 0.0 { mb.max(card_gap()) } else { 0.0 };
        self.advance_gap(pad_bottom);
        self.advance_gap(mb);
        self.pending_mb = mb;
    }

    /// 只推进间距、不额外制造空页：用于容器盒的外边距。
    ///
    /// 放不下时必须**换页并把间距带到新页顶部**。旧实现只是把 `y` 顶到页底、等下一块
    /// 块自己换页，于是新页从 `page_top` 直接开排、间距被整段吞掉：上一页那张卡片的
    /// 底框线（正好被裁到页底）与新一页那张卡片的顶框线（正好在页顶）只差 1~3px，
    /// 看上去就是「上下两条线贴在一起」。
    fn advance_gap(&mut self, gap: f32) {
        if gap <= 0.0 || self.y <= self.page_top() + 0.01 {
            return;
        }
        if self.fits(gap) {
            self.y += gap;
        } else {
            self.new_page();
            self.y += gap.min(self.col_height * 0.25);
        }
    }

    fn place_block(&mut self, block: &Block) {
        // Kindle 私有分页点（`<mbp:pagebreak/>`）：本块必须从新页顶部开始。
        // 页面已有内容才换页，避免章首连续两个分页点白白产生空白页。
        if block.page_break_before && self.y > self.page_top() + 0.5 {
            self.new_page();
        }
        let scale = self.style.style_scale();
        let base_px = (block.font_px.max(1.0) * scale).clamp(4.0, 400.0);
        let line_h = (base_px * block.line_ratio.max(0.8)).max(base_px * 1.02);
        // 段间距策略：纯文字块不叠加原始 margin（详见 `vgap_scale`）。
        let vgap = vgap_scale(block.kind);
        // 记录块级装饰盒（论坛帖子外框 / 标题分隔线等），finish 阶段换算成页面矩形。
        if let Some(d) = block.deco {
            self.block_decos.push((self.cur_block, d));
        }
        match block.kind {
            BlockKind::Rule => {
                self.advance(block.margin_top_em * line_h + line_h * 0.4);
                let h = (line_h * 0.5).max(8.0);
                if !self.fits(h) {
                    self.new_page();
                }
                self.indent = 0.0;
                self.align_dx = 0.0;
                self.bar = false;
                self.table_row = false;
                self.marker = None;
                self.push_seg(SegKind::Rule, h, 0);
                self.advance(block.margin_bottom_em * line_h);
            }
            BlockKind::Image | BlockKind::Cover => {
                let Some(img) = &block.image else { return };
                let Some((w, h)) = (self.img_size)(&img.src) else {
                    return; // 图片无法解析：直接跳过，不影响正文
                };
                if w <= 0.0 || h <= 0.0 {
                    return;
                }
                let is_cover = block.kind == BlockKind::Cover;
                let avail_w = if is_cover {
                    self.col_width
                } else {
                    self.col_width * (img.width_pct.unwrap_or(100.0) / 100.0).clamp(0.1, 1.0)
                };
                let max_h = if is_cover {
                    self.col_height * 0.94
                } else {
                    self.col_height * 0.88
                };
                // 出版商 EPUB 常把插图包进 `<div class="image" style="width:38%">`
                // （占比指的是原书印刷版面），再叠一层 `img { max-width:100% }`。
                // html.rs 把容器百分比折进 width_pct 后，窄版心电子屏上照搬这个
                // 百分比，会让 700px 的正文插图只剩版心的两三成宽，小到没法看。
                // 缩放规则（1px ≈ 1pt 作为「原始清晰度」基准）：
                // · 原图像素足以铺满版心（不需要明显放大）→ 直接铺满版心，
                //   出版商占比只适用于印刷版面，在电子屏上照搬会把大图压小；
                // · 原图偏小 → 按出版商占比显示，但最多放大 2 倍，
                //   避免小图标被拉满版心糊成一团（旧行为是无上限放大）。
                const MAX_UPSCALE: f32 = 2.0;
                const FILL_TOLERANCE: f32 = 1.25;
                let scale_full = f32::min(self.col_width / w, max_h / h);
                let scale_pub = f32::min(avail_w / w, max_h / h);
                let scale_img = if !is_cover && scale_full <= FILL_TOLERANCE {
                    scale_full
                } else {
                    scale_pub.min(MAX_UPSCALE)
                };
                let size = Vec2::new((w * scale_img).max(1.0), (h * scale_img).max(1.0));
                self.advance(block.margin_top_em * line_h + line_h * 0.4);
                if !self.fits(size.y) {
                    self.new_page();
                }
                self.indent = 0.0;
                self.align_dx = 0.0;
                self.bar = false;
                self.table_row = false;
                self.marker = None;
                self.push_seg(
                    SegKind::Image {
                        path: img.src.clone(),
                        size,
                    },
                    size.y,
                    0,
                );
                self.advance(block.margin_bottom_em * line_h);
            }
            _ => {
                // 块左边界恒等于「列左 + 合法内边距」：padding 只接受非负值，
                // 负 padding / 负 text-indent 绝不能变成整块的绘制左偏移，
                // 否则文字被推出列左边界、被 clip 裁掉。
                let padding = (block.padding_left_em * base_px).max(0.0);
                // 首行缩进只影响首行：正值靠占位空格撑出，负值（悬挂缩进）直接归零，
                // 不允许把首行或整段往左拉出列外。
                let mut first_indent = (block.indent_em * base_px).max(0.0);
                // 论坛楼里头像：CSS 里是行内侧的小图，视觉上与「楼 / 作者」同一行，
                // 这里把头像宽度并入首行缩进（首行让位给头像），并把头像登记到
                // 本块第一个片段上，由绘制层画在块左、与首行顶部对齐。
                let mut lead_w = 0.0f32;
                if let Some(img) = &block.lead_img {
                    let w = (img.w_em.unwrap_or(1.7) * base_px)
                        .clamp(8.0, self.col_width * 0.4);
                    let h = match (img.h_em, (self.img_size)(&img.src)) {
                        (Some(he), _) => (he * base_px).clamp(8.0, self.col_height),
                        (None, Some((iw, ih))) if iw > 0.0 && ih > 0.0 => {
                            (w * ih / iw).clamp(8.0, self.col_height)
                        }
                        _ => w,
                    };
                    first_indent += w + base_px * 0.4;
                    lead_w = w + base_px * 0.4;
                    self.lead = Some(Lead {
                        path: img.src.clone(),
                        size: Vec2::new(w, h),
                        // 头像贴在块的左内边距边界上（缩进里已含 padding + 头像宽 + 间隙），
                        // 绘制层直接用 dx 定位，不反推缩进构成。
                        dx: padding,
                        dy: 0.0,
                        deco: img.deco,
                    });
                }
                let width;
                self.bar = matches!(block.kind, BlockKind::Quote | BlockKind::Pre);
                self.table_row = block.kind == BlockKind::TableRow;
                match block.kind {
                    BlockKind::Heading => {
                        self.marker = None;
                        self.indent = padding;
                        // 行宽不超过列宽，保证「块左 + 行宽 <= 列右」
                        width = (self.col_width - padding).clamp(24.0, self.col_width.max(24.0));
                    }
                    BlockKind::ListItem => {
                        let level = block.level.clamp(1, 3);
                        // 语义缩进：一级 0.55em，每深一级 +0.85em
                        let extra = base_px * (0.55 + 0.85 * (level - 1) as f32);
                        let marker_w = base_px * 0.95;
                        // 悬挂缩进：列表符号画在「块左 - 符号宽 - 间隙」处（见 app.rs 的
                        // marker 绘制），所以块左偏移必须至少容纳「符号宽 + 间隙」，
                        // 否则圆点/编号会被推到列左之外被 clip 裁掉 —— 这与居中标题
                        // 被左裁属于同一类水平裁切缺陷。
                        let hang = extra.max(marker_w + base_px * 0.45);
                        // 极端层级也不把正文挤没：块左偏移不超过列宽的 40%
                        self.indent = (padding + hang).min(self.col_width * 0.4);
                        self.marker = block.marker.clone();
                        // 符号在块左之外，正文占满剩余列宽即可，无需再预留符号位
                        width = (self.col_width - self.indent).max(24.0);
                    }
                    _ => {
                        self.marker = None;
                        // 引用块 / 代码块左侧要画竖线（seg.bar），必须预留出竖线位置：
                        // 出版社 CSS 常把 blockquote 的 margin 归零，此时 padding 为 0，
                        // 竖线会画到列左之外被 clip 裁掉（与标题左裁同一类缺陷）。
                        let bar_pad = if matches!(block.kind, BlockKind::Quote | BlockKind::Pre) {
                            base_px * 0.7
                        } else {
                            0.0
                        };
                        self.indent = padding.max(bar_pad);
                        // 引用块 / 代码块左右对称缩进（KOReader 观感）：
                        // 只吃左侧 margin 会让引用文字一直顶到列右，视觉不对称。
                        let right_pad = if matches!(block.kind, BlockKind::Quote | BlockKind::Pre) {
                            self.indent.min(self.col_width * 0.25)
                        } else {
                            0.0
                        };
                        width = (self.col_width - self.indent - right_pad)
                            .clamp(24.0, self.col_width.max(24.0));
                    }
                }
                // 水平对齐补偿：epaint 的 halign 已把字形平移到以 0 为基准
                // （Center 下 [-w/2, w/2]，RIGHT 下 [-w, 0]），绘制原点必须右移
                // w/2 或 w，居中 / 右对齐才会落在 [indent, indent + width] 内。
                // 旧实现漏了这一步，居中标题整行左移半宽 → 左侧若干字被裁。
                self.align_dx = match block.align {
                    HAlign::Center => width * 0.5,
                    HAlign::Right => width,
                    HAlign::Left | HAlign::Justify => 0.0,
                };
                // 标题不孤立在页尾：放不下「标题 + 两行正文」就提前换页（KOReader 的
                // keep-with-next 行为），避免标题孤零零留在页底、正文翻到下一页。
                if block.keep_next || matches!(block.kind, BlockKind::Heading) {
                    let need = if matches!(block.kind, BlockKind::Heading) {
                        line_h * 2.6
                    } else {
                        line_h * 1.8
                    };
                    if !self.fits(need) && self.y > self.page_top() + 0.5 {
                        self.new_page();
                    }
                }
                self.advance(block.margin_top_em * line_h * vgap);
                self.place_text(block, base_px, first_indent, width);
                self.advance(block.margin_bottom_em * line_h * vgap);
            }
        }
    }

    /// 排版一段文字：按列高切成若干片段，跨页继续。
    ///
    /// `first_indent` 是首行的水平让位量（CSS `text-indent` 与段首浮动小图宽度之和）。
    /// 旧实现用「前置等宽空格」撑首行缩进，但段落在两端对齐（`justify`）时这些行首
    /// 空格会被排版器推到行首左侧（实测字形 x 为负值），首行实际呈现为零缩进，
    /// 论坛楼里头像因此直接压住正文首字。这里改为「首行单独收窄行宽 + 抬高块左偏移」：
    /// 首行行宽 = `width - first_indent`，本片段 `indent` 相应增加，右端仍与版心右边界
    /// 对齐，与 CSS 的 text-indent 语义完全一致，也不依赖空格字形。
    fn place_text(&mut self, block: &Block, base_px: f32, first_indent: f32, width: f32) {
        let total_bytes: usize = block.runs.iter().map(|r| r.text.len()).sum();
        if total_bytes == 0 {
            return;
        }
        // 首行让位：上限 70% 列宽，避免极端 CSS 把首行挤成一个字宽。
        // 居中 / 右对齐块不做首行让位：这类块的对齐补偿量按满行宽推导，收窄行宽会
        // 破坏「字行不越出版心」的既有约束（居中标题整行右溢），且 CSS 的
        // text-align:center 与 text-indent 同时使用也极少见。
        let may_shift = matches!(block.align, HAlign::Left | HAlign::Justify);
        let mut reserve = if may_shift {
            first_indent.max(0.0).min((width * 0.7).max(0.0))
        } else {
            0.0
        };
        let mut byte_from = 0usize;
        let mut guard = 0;
        while byte_from < total_bytes {
            guard += 1;
            if guard > 512 {
                break; // 防御：极端行高下避免死循环
            }
            let cur = reserve;
            reserve = 0.0;
            let row_w = (width - cur).max(24.0);
            let (job, links) = self.build_job(block, byte_from, base_px, row_w);
            let galley = self.ctx.fonts_mut(|f| f.layout_job(job));
            if galley.rows.is_empty() {
                break;
            }
            // 首行让位时本片段只放第一行，后续行回到满行宽继续。
            let row_cap = if cur > 0.5 { 1usize } else { usize::MAX };

            let bottom = self.page_bottom();
            let mut acc = 0.0f32;
            let mut shown = 0usize;
            let mut next_byte = total_bytes;
            let mut byte_cursor = byte_from;

            for (i, pr) in galley.rows.iter().enumerate() {
                if shown >= row_cap {
                    break;
                }
                let h = row_height(pr);
                let row_bytes: usize = pr.row.glyphs.iter().map(|g| g.chr.len_utf8()).sum();
                // 首行带行内小图时，放行判定要按「撑高后的行框」算，否则页尾会放进一行
                // 但头像溢出页底被裁掉半截。
                let mut need = acc + h;
                if i == 0 {
                    if let Some(ld) = &self.lead {
                        need = need.max(ld.size.y + ld.dy);
                    }
                }
                if self.y + need > bottom - 0.5 {
                    next_byte = byte_cursor;
                    break;
                }
                acc += h;
                byte_cursor += row_bytes;
                shown = i + 1;
                if shown >= row_cap {
                    next_byte = byte_cursor;
                    break;
                }
            }

            if shown == 0 {
                // 当前页连一行都放不下
                if self.y > self.page_top() + 0.5 {
                    self.new_page();
                    reserve = cur; // 换页后仍要让出首行，避免缩进丢失
                    continue;
                }
                // 整页都放不下：强行放一行，避免死循环。
                let h = row_height(&galley.rows[0]).min(self.col_height);
                let row_bytes: usize = galley.rows[0]
                    .row
                    .glyphs
                    .iter()
                    .map(|g| g.chr.len_utf8())
                    .sum();
                let marker = self.marker.take();
                self.push_seg_links(
                    SegKind::Text {
                        galley: galley.clone(),
                        marker,
                    },
                    h,
                    byte_from,
                    clip_links(&links, byte_from, byte_from + row_bytes.max(1)),
                );
                byte_from += row_bytes.max(1);
                self.new_page();
                continue;
            }

            let mut visible = acc.max(1.0);
            // 行内小图（论坛楼号头像）会把首行「行框」撑高：原书给它 `vertical-align:middle`、
            // `width/height:1.7em`（约 33px），而行高只有 ~29px。旧实现按行高给片段高度，
            // 头像下沿超出片段 4px 以上，直接压到下一行文字顶部 —— 这就是「行内文字重叠
            // / 串字」。浏览器行为是：行框高度取 max(行高, 图片外层高度)，这里照做。
            if let Some(ld) = &self.lead {
                let need = ld.size.y + ld.dy;
                if need > visible {
                    visible = need;
                }
            }
            let marker = self.marker.take();
            let end_byte = next_byte.min(total_bytes);
            let limit_by_cap = shown >= row_cap && shown < galley.rows.len();
            // 首行让位：本片段整体右移 cur，行宽已相应收窄，右端仍与版心右边界对齐。
            // 仅左对齐 / 两端对齐块会走到这里，居中与右对齐不参与首行让位。
            let saved_indent = self.indent;
            let saved_align = self.align_dx;
            if cur > 0.0 {
                self.indent = (saved_indent + cur).max(0.0);
            }
            self.push_seg_links(
                SegKind::Text {
                    galley: galley.clone(),
                    marker,
                },
                visible,
                byte_from,
                clip_links(&links, byte_from, end_byte),
            );
            self.indent = saved_indent;
            self.align_dx = saved_align;

            if shown >= galley.rows.len() {
                break; // 本段文字已排完
            }
            byte_from = next_byte.max(byte_from + 1);
            if !limit_by_cap {
                self.new_page();
            }
        }
    }

    fn space_width(&self, px: f32) -> f32 {
        let cached = self.space_w.get();
        if cached > 0.0 {
            return cached;
        }
        let mut job = LayoutJob::default();
        job.append(
            " ",
            0.0,
            TextFormat {
                font_id: font_id(px * 0.5, false, false),
                color: self.colors.fg,
                ..Default::default()
            },
        );
        let w = self.ctx.fonts_mut(|f| f.layout_job(job)).size().x;
        let w = (w * 0.5).max(1.0);
        self.space_w.set(w);
        w
    }

    fn build_job(
        &self,
        block: &Block,
        from_byte: usize,
        base_px: f32,
        width: f32,
    ) -> (LayoutJob, Vec<(usize, usize, u16)>) {
        let mut job = LayoutJob::default();
        job.wrap.max_width = width;
        job.break_on_newline = true;
        job.justify = block.justify;
        job.halign = match block.align {
            HAlign::Center => Align::Center,
            HAlign::Right => Align::RIGHT,
            HAlign::Left | HAlign::Justify => Align::LEFT,
        };
        let base_color = match block.kind {
            BlockKind::Heading => self.colors.heading,
            BlockKind::Quote => self.colors.quote,
            BlockKind::Pre => self.colors.code,
            _ => self.colors.fg,
        };
        let line_height = (base_px * block.line_ratio.max(0.8)).max(base_px * 1.02);

        // 首行缩进不再用「前置空格」撑：见 place_text 的说明（justify 下空格会被
        // 推到行首左侧，导致缩进失效、段首浮动小图压住正文）。首行让位改为
        // place_text 收窄首行行宽 + 抬高片段缩进来实现。
        let mut produced = 0usize;

        let mut links: Vec<(usize, usize, u16)> = Vec::new();
        let mut consumed = 0usize;
        for run in &block.runs {
            let run_len = run.text.len();
            let run_start = consumed;
            consumed += run_len;
            if consumed <= from_byte {
                continue;
            }
            let slice_start = from_byte.saturating_sub(run_start).min(run_len);
            let slice_start = char_boundary(&run.text, slice_start);
            let text = &run.text[slice_start..];
            if text.is_empty() {
                continue;
            }
            let st = run.style;
            let size = if st.font_px > 0.0 {
                (st.font_px * self.style.style_scale()).clamp(4.0, 400.0)
            } else {
                base_px
            };
            let (size, valign) = if st.valign < 0 {
                ((size * 0.75).max(4.0), Align::BOTTOM)
            } else if st.valign > 0 {
                ((size * 0.75).max(4.0), Align::TOP)
            } else {
                (size, Align::Center)
            };
            // 链接色绝不走「可读性洗白」：`readable()` 会把亮度 < 0.25 的深色向白色
            // 混合 55%，#1A6EBD 变成 #98B7DD，截图里正文链接就只剩抗锯齿级的淡蓝色
            // （实测蓝色像素 0~300，且主色是 #7A7AA4 这类灰蓝），与基准阅读器的
            // #1A6EBD / #1A4298 实心蓝差一个量级。链接色本身就是设计色，直接用，
            // 非链接文字仍保留洗白，保证原书深色小字在浅色底上可读。
            // 链接色优先级：本书 `html, body { color:#000000 }` 会被 CSS 引擎当作
            // 「继承色」写进每一个 run 的 `st.color`，于是旧写法 `st.color.unwrap_or(link)`
            // 永远拿到 #000000 —— auto-link 识别出来的 URL 全部画成黑字。
            // 这正是截图里链接整片黑、蓝色像素只有几十个的根因。
            // 现在只有「作者为这一处显式指定了非正文色」时才用 run 自带颜色，
            // 其余一律回退主题链接色（#1A6EBD），并跳过 readable() 洗白。
            let color = if st.link > 0 {
                match st.color {
                    Some(c) if !near_ink(c, self.colors.fg) && !near_ink(c, base_color) => {
                        readable(c, self.colors.fg)
                    }
                    _ => self.colors.link,
                }
            } else {
                match st.color {
                    Some(c) => readable(c, self.colors.fg),
                    None => base_color,
                }
            };
            let underline = if st.underline || st.link > 0 {
                Stroke::new((size * 0.06).clamp(1.0, 2.0), color)
            } else {
                Stroke::NONE
            };
            let strike = if st.strike {
                Stroke::new((size * 0.06).clamp(1.0, 2.0), color)
            } else {
                Stroke::NONE
            };
            let start = produced;
            produced += text.len();
            if st.link > 0 {
                links.push((start, produced, st.link));
            }
            let fmt = TextFormat {
                font_id: font_id(size, st.bold, st.mono),
                color,
                background: st.bg.unwrap_or(Color32::TRANSPARENT),
                extra_letter_spacing: st.letter_spacing,
                italics: st.italic,
                underline,
                strikethrough: strike,
                valign,
                line_height: Some((line_height * size / base_px).max(size * 1.02)),
                ..Default::default()
            };
            job.append(text, 0.0, fmt);
        }
        (job, links)
    }

    fn finish(self) -> Doc {
        let segs = self.segs;
        let col_h = self.col_height;
        let col_w = self.col_width;
        // 每个「块 × 页」的纵向范围与最小缩进，用于把块级 / 跨块装饰盒换算成页面矩形。
        // segs 的 y 递增，block 单调不减，因此相邻同名 (block, page) 的片段直接合并。
        let mut groups: Vec<(usize, usize, f32, f32, f32)> = Vec::new();
        for seg in &segs {
            let page = (seg.y / col_h).floor() as usize;
            let top = seg.y;
            let bottom = seg.bottom();
            let ind = seg.indent;
            match groups.last_mut() {
                Some(g) if g.0 == seg.block && g.1 == page => {
                    g.3 = g.3.max(bottom);
                    g.4 = g.4.min(ind);
                }
                _ => groups.push((seg.block, page, top, bottom, ind)),
            }
        }

        /// 由「块集合 + 装饰盒」生成逐页矩形。
        fn emit(
            groups: &[(usize, usize, f32, f32, f32)],
            member: &dyn Fn(usize) -> bool,
            facts: css::BoxFacts,
            col_w: f32,
            col_h: f32,
            // 盒子可用的版心宽度（已扣 body margin）。装饰盒必须落在版心内，
            // 用列宽会让右边框越过版心、被绘制层裁掉半截。
            box_w: f32,
            out: &mut Vec<BoxRect>,
        ) {
            // 按页收集片段
            let mut per_page: Vec<(usize, f32, f32, f32)> = Vec::new();
            for g in groups {
                if !member(g.0) {
                    continue;
                }
                match per_page.last_mut() {
                    Some(p) if p.0 == g.1 => {
                        p.1 = p.1.min(g.2);
                        p.2 = p.2.max(g.3);
                        p.3 = p.3.min(g.4);
                    }
                    _ => per_page.push((g.1, g.2, g.3, g.4)),
                }
            }
            let n = per_page.len();
            for (i, (page, top, bottom, min_indent)) in per_page.into_iter().enumerate() {
                let first = i == 0;
                let last = i + 1 == n;
                // 盒子上 / 下边界必须夹在本页范围内。
                // 帖子卡片被排到页首时，`top - pad_top` 会落到页顶之上（越界 10.8px），
                // 上边框随之画到页外被裁掉 —— 用户看到的就是「卡片没有上边框」。
                let page_top = page as f32 * col_h;
                let page_bot = page_top + col_h;
                let y0 = (top - if first { facts.pad_top } else { 0.0 }).max(page_top);
                // 末段底边不要顶到 page_bot：盒子正好收在页底时，这一页的卡底框线与
                // 下一页的卡顶框线会落在同一个文档坐标上，翻页 / 连续滚动时看上去就是
                // 「上下两条线贴在一起」。留 1px 让两条线分得开。
                let y1 = (bottom + if last { facts.pad_bottom } else { 0.0 }).min(page_bot - 1.0);
                // 左边线 = 本段最小文本缩进 - 左内边距，即「内容盒外面的框线位置」。
                // 子块的缩进里已经含了容器 padding-left（见 html.rs `boxed()`），
                // 这里再减一次 pad_left 才是卡片外框；不能只 clamp 到 0，否则
                // 卡片左框线会与首字左缘重合，视觉上就是文字紧贴边框。
                let x0 = (min_indent - facts.pad_left).clamp(0.0, box_w);
                // 右边界取版心右边界：原书帖子外框横跨整个版心，`padding-right`
                // 已含在版心宽度之内，若再叠加就会画出列外、被裁成半截线。
                // 之前这里用列宽 col_w，而绘制时又以列左为基准，导致左右各偏
                // 一个 body margin，框线整体错位并被裁掉。
                let x1 = box_w.max(x0 + 4.0);
                out.push(BoxRect {
                    page,
                    rect: egui::Rect::from_min_max(
                        egui::Pos2::new(x0, y0),
                        egui::Pos2::new(x1, y1),
                    ),
                    facts,
                    first,
                    last,
                });
            }
        }

        let mut boxes: Vec<BoxRect> = Vec::new();
        let box_w = if self.col_width > 10.0 { self.col_width } else { col_w };
        for (block, facts) in &self.block_decos {
            let b = *block;
            emit(&groups, &|x| x == b, *facts, col_w, col_h, box_w, &mut boxes);
        }
        for r in &self.ranges {
            let (s, e) = (r.start, r.end);
            emit(&groups, &|x| x >= s && x <= e, r.facts, col_w, col_h, box_w, &mut boxes);
        }
        // 大盒（外层容器）先画，嵌套的小盒后画，保证覆盖关系正确。
        boxes.sort_by(|a, b| {
            let aa = a.rect.width() * a.rect.height();
            let bb = b.rect.width() * b.rect.height();
            bb.partial_cmp(&aa).unwrap_or(std::cmp::Ordering::Equal)
        });

        let total_height = segs.last().map(|s| s.bottom()).unwrap_or(0.0);
        let mut pages: Vec<Page> = Vec::new();
        let mut current = 0usize;
        let mut seg_start = 0usize;
        let mut block = segs.first().map(|s| s.block).unwrap_or(0);
        for (i, seg) in segs.iter().enumerate() {
            let page_of_seg = (seg.y / col_h).floor() as usize;
            while current < page_of_seg {
                pages.push(Page {
                    y0: current as f32 * col_h,
                    y1: (current + 1) as f32 * col_h,
                    seg_start,
                    block,
                });
                current += 1;
                seg_start = i;
                block = seg.block;
            }
        }
        pages.push(Page {
            y0: current as f32 * col_h,
            y1: (current + 1) as f32 * col_h,
            seg_start,
            block,
        });
        Doc {
            segs,
            pages,
            boxes,
            page_bg: self.page_bg,
            margin_left: self.margin_left,
            margin_right: self.margin_right,
            col_width: col_w,
            total_height,
            block_from: self.block_from,
            block_to: self.block_to,
            blocks_total: self.blocks_total,
            fixed: None,
        }
    }
}

/// 把整块的链接区间裁剪到当前片段范围，并转成片段内相对偏移。
fn clip_links(links: &[(usize, usize, u16)], from: usize, to: usize) -> Vec<(usize, usize, u16)> {
    let mut out = Vec::new();
    for (a, b, l) in links {
        if *b <= from || *a >= to {
            continue;
        }
        out.push((a.saturating_sub(from), b.saturating_sub(from).min(to - from), *l));
    }
    out
}

/// 两个颜色是否属于「同一个墨色」：用于区分「CSS 继承来的正文字色」和
/// 「作者显式写在这段文字上的强调色」。三通道差值之和不超过 24 视为同一墨色。
fn near_ink(a: Color32, b: Color32) -> bool {
    let d = (a.r() as i32 - b.r() as i32).abs()
        + (a.g() as i32 - b.g() as i32).abs()
        + (a.b() as i32 - b.b() as i32).abs();
    d <= 24
}

fn luminance(c: Color32) -> f32 {
    let f = |v: u8| -> f32 {
        let s = v as f32 / 255.0;
        if s <= 0.03928 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * f(c.r()) + 0.7152 * f(c.g()) + 0.0722 * f(c.b())
}

/// 主题可读性修正：暗色主题下过深的文字色、亮色主题下过浅的文字色会被拉回可读区间。
fn readable(c: Color32, fg: Color32) -> Color32 {
    let c_lum = luminance(c);
    let fg_lum = luminance(fg);
    if fg_lum > 0.5 && c_lum < 0.25 {
        // 亮色背景 + 深色字：向白色混合 55%，保留色相
        let mix = |v: u8| -> u8 { (v as f32 * 0.45 + 255.0 * 0.55).round().min(255.0) as u8 };
        return Color32::from_rgb(mix(c.r()), mix(c.g()), mix(c.b()));
    }
    if fg_lum <= 0.5 && c_lum > 0.72 {
        let mix = |v: u8| -> u8 { (v as f32 * 0.45 + 0.0).round() as u8 };
        return Color32::from_rgb(mix(c.r()), mix(c.g()), mix(c.b()));
    }
    if fg_lum <= 0.5 && c_lum < 0.08 {
        // 暗色主题下近乎纯黑 ⟶ 用前景色
        return fg;
    }
    c
}

fn char_boundary(s: &str, mut i: usize) -> usize {
    if i >= s.len() {
        return s.len();
    }
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

pub(crate) fn row_height(row: &egui::epaint::text::PlacedRow) -> f32 {
    // 行高必须覆盖字形真实外框：`row.size.y` 只是排版行高，大字号标题 / 含括号、
    // 上下标的行，其字形外框会高于行高。只用 `row.size.y` 累计会让分段高度偏小，
    // 绘制时最后一行下缘被页边界或 clip 裁掉，表现就是「标题缺半个字」。
    let layout_h = row.row.size.y;
    let frame_h = row.rect().height();
    layout_h.max(frame_h).max(1.0)
}

/// 根据字号与样式选择字体族（中文字体由 fonts.rs 里注入）。
pub fn font_id(size: f32, bold: bool, mono: bool) -> FontId {
    let family = if mono {
        FontFamily::Monospace
    } else if bold {
        FontFamily::Name(fonts::FAMILY_BOLD.into())
    } else {
        FontFamily::Proportional
    };
    FontId::new(size, family)
}
