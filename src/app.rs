//! UI 主模块：窗口布局、自绘分页渲染、交互（滚轮 / 拖拽 / 快捷键）、侧栏与浮层。
//!
//! 性能设计要点：
//! - UI 线程只做绘制与输入分发：打开 EPUB、解析章节、分页排版、图片解码全部交给
//!   [`crate::bg`] 的后台线程，结果通过 channel 回传，因此大书打开时窗口始终可拖动；
//! - 每帧先取回后台结果，再按需发起新任务；同一「章节 + 排版键」只会有一个任务在途，
//!   过期结果按代号丢弃；
//! - 纹理走 LRU：张数与总字节双限制，超过上限立即释放（`tex_manager().free`）；
//! - 没有常驻定时重绘，只有加载中、提示条计时、工具栏隐藏等确有需要时才请求重绘。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use egui::{Align2, Color32, Context, Pos2, Rect, Stroke, Vec2};

use crate::bg::{BookMeta, DocRes, Job, LayoutKey, Res, Worker};
use crate::css::{self, Mode, StyleConfig};
use crate::fonts::{self, EmbeddedFace, FontReport};
use crate::html::Chapter;
use crate::pagination::{self, Doc, SegKind, TextStyle};
use crate::settings::{self, Settings};
use crate::shortcuts::{self, Action};
use crate::theme::{self, Theme};
use crate::update;
use crate::util;

/// 用系统默认浏览器打开一个链接。
///
/// 走 `cmd /c start "" <url>`：不依赖额外 crate，也不需要额外的 Win32 feature；
/// `CREATE_NO_WINDOW` 避免闪一个黑框。
fn open_url(url: &str) -> Result<(), String> {
    let url = url.trim();
    if url.is_empty() {
        return Err("地址为空".to_string());
    }
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err(format!("不是有效的网页地址：{url}"));
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::process::Command::new("cmd")
            .args(["/c", "start", "", url])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("无法打开浏览器：{e}"))?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        Err("仅支持 Windows".to_string())
    }
}

/// 顶部工具栏预留高度（逻辑像素）
const TOP_BAR_H: f32 = 34.0;
/// 底部状态条预留高度
const BOTTOM_BAR_H: f32 = 22.0;
/// 基准阅读器右侧的滚动条槽位宽度：正文右边界比左侧多缩进这一档（实测 16px）。
const SCROLLBAR_GUTTER_W: f32 = 16.0;
/// 空闲多少秒后自动隐藏工具栏
const IDLE_HIDE_SECS: f64 = 3.0;
/// 左上角菜单栏的「靠近」热区：指针纵向进入 `TOP_BAR_H + 本值` 以内就露出工具栏。
/// 菜单栏不再按空闲计时自动隐藏，而是跟随指针靠近 / 远离，正文始终占据完整版面。
const TOOLBAR_REVEAL_PAD: f32 = 52.0;
/// 双栏所需的最小可用宽度，低于此值自动降级单栏
const TWO_COLUMN_MIN_WIDTH: f32 = 620.0;
/// 纹理缓存允许的总字节数（约 64 MB）
const IMG_BUDGET_BYTES: u64 = 64 * 1024 * 1024;
/// 纹理缓存允许的最大张数
///
/// 论坛类 EPUB 一页可能带几十个帖内小头像，上限过小（旧值 48）会让
/// 「淘汰 → 补图 → 再淘汰」在同一页内反复发生：画面上一部分小图不停地在
/// 「灰块 / 原图」之间切换，观感就是小图片抖动、有的地方出现有的地方不出现。
/// 这里放宽到 192 张，真正的内存闸门仍然是上面的字节预算。
const IMG_MAX_TEX: usize = 192;

/// 进程启动时刻（用于 `EPUBRUST_BENCH=1` 时的计时日志）
pub fn bench_t0() -> std::time::Instant {
    static T0: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    *T0.get_or_init(std::time::Instant::now)
}

/// 打印一条计时日志（仅当设置了环境变量 `EPUBRUST_BENCH`）
pub fn bench_log(tag: &str) {
    if std::env::var_os("EPUBRUST_BENCH").is_some() {
        eprintln!(
            "[bench] {:>8.1} ms  {}",
            bench_t0().elapsed().as_secs_f64() * 1000.0,
            tag
        );
    }
}

pub struct ReaderApp {
    pub settings: Settings,
    pub fonts: FontReport,
    book: Option<Book>,
    doc: Option<CachedDoc>,
    /// 后台线程（打开 / 排版 / 图片解码）
    worker: Worker,
    /// 最近一次打开请求的代号（只用于丢弃过期的打开结果）
    open_seq: u64,
    /// 最近一次排版请求的代号（只用于丢弃过期的排版结果）
    layout_seq: u64,
    /// 在途的排版请求（章节 + 排版键 + 代号）
    inflight: Option<Inflight>,
    /// 排版失败的章节：连续翻页时自动跳过，避免停在某处不动
    failed_chapters: HashSet<usize>,
    /// 解码失败过的图片（章节, 资源路径）。
    ///
    /// 必须记住失败集合：正文里的 `pda.com` 附件外链图片会返回 HTTP 429，
    /// `missing_images` 只按「有没有纹理」判断缺失，失败图永远没有纹理，于是
    /// 每帧都会重新提交补图任务、每帧都 request_repaint —— 连续翻页 / 切章后
    /// 事件循环被这种无进展的补图循环占满，表现为窗口失去响应、CPU 归零、
    /// 新旧两帧内容叠在屏幕上。记住失败项后，坏图只尝试一次。
    img_failed: HashSet<(usize, String)>,
    /// 补图退避表：（章号, 图片路径）→（已尝试次数, 允许再次尝试的时刻）。
    ///
    /// 即便保护集已经按当前页重建，极端情况下（单页图片总量超过双倍预算）仍可能
    /// 出现「淘汰 → 补图」的循环。这里给它加指数退避：同一张图不会每帧都重排一次，
    /// 最坏也只是慢一点出图，而不是屏幕上一直在闪。
    img_retry: std::collections::HashMap<(usize, String), (u32, f64)>,
    /// 加载状态（用于显示加载页并请求重绘）
    loading: Option<Loading>,
    /// 需要定位到的段落（排版完成后生效，usize::MAX 表示本章最后一页）
    pending_block: Option<usize>,
    /// 下一次排版请求从本章第几块开始（分片排版，0 表示章首）。
    ///
    /// 超大单章一次排完整章要按分钟计，UI 只能干等并最终 12 秒超时。改为按
    /// `bg::CHUNK_BLOCKS` 分片：首片排完即可显示，翻到片末再续排下一片。
    chunk_from: usize,
    /// 在途排版任务是否为「续排分片」——结果要接到已有页后面而不是替换
    inflight_append: bool,
    /// 请求续排下一片（翻到片末时置位，由 `ensure_doc` 在下一帧发起任务）
    want_chunk: bool,
    pending_open: Option<PathBuf>,
    toast: Option<Toast>,
    pub status: Option<String>,
    show_help: bool,
    show_recent: bool,
    show_search: bool,
    /// 样式面板（模式 / 书内 CSS / 内嵌字体 / 自定义 CSS / 微调）
    show_style: bool,
    /// 排版完成后需要定位到的锚点名（内部链接跳转）
    pending_anchor: Option<String>,
    focus_search: bool,
    search_query: String,
    search_msg: Option<String>,
    last_activity: f64,
    fullscreen: bool,
    last_save: f64,
    wheel_accum: f32,
    last_wheel: f64,
    now: f64,
    /// 已绘制帧数（仅用于计时日志）
    frames: u64,
    /// 上一帧目录窗口的屏幕矩形。
    ///
    /// 滚轮处理发生在 UI 绘制之前，无法直接知道指针是否落在目录窗口内，
    /// 因此这里记下上一帧的窗口矩形：指针在其内部时把滚轮完全让给目录的
    /// `ScrollArea`，正文不再跟着翻页（目录内滚动不带动 EPUB 正文）。
    toc_rect: Option<Rect>,
    /// 上一帧左上角菜单栏（工具栏）的屏幕矩形：指针停在其上时保持显示，不会闪掉。
    toolbar_rect: Option<Rect>,
    /// 上一帧全部浮动面板（搜索 / 样式 / 快捷键与说明 / 最近打开）的屏幕矩形。
    ///
    /// 与 `toc_rect` 同一套思路：滚轮与正文命中都发生在面板绘制之前，只能依据
    /// 上一帧记录的矩形判断指针是否落在面板内。落在任意面板内时滚轮只滚该面板
    /// 自己的 `ScrollArea`，正文不跟着翻页（例如「快捷键与说明」窗口内滚动时
    /// 书籍主界面必须保持不动）。
    float_rects: Vec<Rect>,
    /// 正文文字选择状态（鼠标拖选 / Ctrl+C 复制）
    sel: Option<Selection>,
    /// 后台「复制图片」任务的结果槽；非空时每帧取一次并弹提示
    clip_job: Option<Arc<std::sync::Mutex<Option<String>>>>,
    /// 设置窗口（翻页方式 / 默认 CSS / 样式微调 / 菜单栏 / 更新 / 文件关联）
    show_settings: bool,
    /// 滚动翻页方式：页内滚动偏移（像素，0..page_h）
    scroll_dy: f32,
    /// 上一帧阅读区高度（滚动模式的滚动步长基准）
    page_h: f32,
    /// 打开书时待恢复的章节内滚动进度（0..1），排版完成后按它定位
    pending_progress: f32,
    /// 左键点击放大的图片资源路径（浮层显示）
    zoom_img: Option<String>,
    /// 在线更新状态（后台检查 / 下载进度 / 结果）
    update: crate::update::UpdateState,
    /// 单击放大浮层遮蔽的正文点击（避免放大与选区冲突）
    zoom_click_seen: bool,
    /// 打开设置窗口时查询一次各格式的关联状态（reg 子进程很贵，不能每帧查）
    /// 顺序与 assoc::EXTS 一致：epub / azw3 / mobi / txt
    assoc_status: [bool; 4],
}

/// 选择端点：文本片段下标 + 片段内字符下标
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SelPoint {
    seg: usize,
    ci: usize,
}

/// 一次正文选择（仅在同一页同一栏内有效，跨栏拖动会被夹到本栏边界）
#[derive(Clone, Copy, Debug)]
struct Selection {
    page: usize,
    col: usize,
    anchor: SelPoint,
    focus: SelPoint,
}

impl Selection {
    /// 按文档顺序返回 (起, 止)
    fn ordered(&self) -> (SelPoint, SelPoint) {
        if (self.anchor.seg, self.anchor.ci) <= (self.focus.seg, self.focus.ci) {
            (self.anchor, self.focus)
        } else {
            (self.focus, self.anchor)
        }
    }

    fn is_empty(&self) -> bool {
        self.anchor == self.focus
    }
}

/// 加载状态：只在后台任务进行中短暂存在
struct Loading {
    label: String,
}

/// 排版结果状态
enum DocState {
    Ready(Arc<Doc>),
    /// 正在后台排版
    Loading,
    /// 没有打开任何书
    Empty,
}

struct Toast {
    text: String,
    until: f64,
    error: bool,
}

/// 打开中的书：元数据 + 图片纹理缓存 + 当前阅读位置
struct Book {
    path: String,
    /// 格式显示名（EPUB / TXT / MOBI / CBZ …），仅用于界面提示
    format: &'static str,
    spine_len: usize,
    images: ImageStore,
    cover: Option<egui::TextureHandle>,
    chapter: usize,
    page: usize,
    toc_open: bool,
    flat_toc: Vec<crate::bg::FlatToc>,
    title: String,
    author: String,
    /// spine 顺序的 zip 内路径（内部链接跳章时用）
    spine: Vec<String>,
    /// 书内样式表数量 / 字节数（样式面板提示）
    css_files: usize,
    css_bytes: usize,
    /// 书内 @font-face 字体（已校验，可注册）
    faces: Vec<EmbeddedFace>,
    /// 检测到但不可用的字体数量
    bad_faces: usize,
}

/// 纹理缓存：张数与总字节双上限，最久未使用的先淘汰
#[derive(Default)]
struct ImageStore {
    tex: HashMap<String, TexEntry>,
    /// 累计估算字节数
    bytes: u64,
    /// 逻辑时钟，用于 LRU
    clock: u64,
    /// 当前**正在显示的那一页**引用到的图片：淘汰时绝对不动它们。
    ///
    /// 这里必须是「当前页」而不是「整章」：旧实现把整章所有 seg 的图片都塞进来，
    /// 一页几十张头像的论坛书整章动辄上千条，保护集直接盖住整个缓存，
    /// 淘汰就只能退化成「随便挑一张」——挑中的常常正是屏幕上的那张，
    /// 于是「淘汰 → 下一帧发现缺图 → 后台补解码 → 又淘汰」在同一页内循环，
    /// 肉眼就是图片不停地在一有、一没有之间跳动，中间露出「图片无法显示」。
    pinned: std::collections::HashSet<String>,
}

struct TexEntry {
    tex: Option<egui::TextureHandle>,
    bytes: u64,
    used: u64,
}

impl ImageStore {
    fn get(&self, key: &str) -> Option<&egui::TextureHandle> {
        self.tex.get(key).and_then(|e| e.tex.as_ref())
    }

    fn keys(&self) -> Vec<String> {
        self.tex.keys().cloned().collect()
    }

    /// 标记若干图片为「刚刚使用」，逐个递增逻辑时钟。
    ///
    /// 必须逐个递增而不是统一设成同一个时钟值：LRU 靠 `used` 排序，若一批图片
    /// 全被写成同一个值，排序就退化成 HashMap 迭代顺序，淘汰出来的对象每帧都可能
    /// 不同（同一页里这一帧丢这张、下一帧丢那张），画面就会持续抖动。
    fn touch(&mut self, keys: &[String]) {
        for k in keys {
            self.clock += 1;
            let clock = self.clock;
            if let Some(e) = self.tex.get_mut(k) {
                e.used = clock;
            }
        }
    }

    /// 把保护集**整体替换**成「当前显示页引用到的图片」。
    ///
    /// 只增不减的写法（旧的 `protect_add`）会让保护集随着翻页不断膨胀，
    /// 几页之后又盖满了整张缓存，等于没保护。这里每帧按当前页重建。
    fn set_pinned(&mut self, keys: Vec<String>) {
        self.pinned = keys.into_iter().collect();
    }

    /// 放入一张纹理并按上限淘汰
    fn insert(&mut self, ctx: &Context, key: String, tex: Option<egui::TextureHandle>, bytes: u64) {
        self.clock += 1;
        let clock = self.clock;
        if let Some(old) = self.tex.remove(&key) {
            self.bytes = self.bytes.saturating_sub(old.bytes);
            free_texture(ctx, old.tex);
        }
        self.bytes = self.bytes.saturating_add(bytes);
        self.tex.insert(
            key,
            TexEntry {
                tex,
                bytes,
                used: clock,
            },
        );
        self.evict(ctx);
    }

    fn evict(&mut self, ctx: &Context) {
        loop {
            if self.tex.len() <= IMG_MAX_TEX && self.bytes <= IMG_BUDGET_BYTES {
                break;
            }
            let mut cand: Vec<(String, u64, bool)> = Vec::with_capacity(self.tex.len());
            for (k, e) in self.tex.iter() {
                cand.push((k.clone(), e.used, self.pinned.contains(k)));
            }
            // 只淘汰「当前页没在用」的图。当前页的图一个都不动：一旦动它，
            // 下一帧就必然判定缺图、重新提交补解码，补完再被淘汰，
            // 屏幕上就是图片持续闪进闪出。
            if let Some(key) = evict_victim_keyed(&cand) {
                if let Some(e) = self.tex.remove(&key) {
                    self.bytes = self.bytes.saturating_sub(e.bytes);
                    free_texture(ctx, e.tex);
                }
                continue;
            }
            // 走到这里说明缓存里全是当前页要显示的图（单页图特别多 / 单页图特别大）。
            // 只要还没到「双倍预算」这种硬上限，就宁可超一点内存也不淘汰：
            // 淘汰只会换来下一次补图，抖动的代价远大于几兆显存。
            if self.bytes > IMG_BUDGET_BYTES.saturating_mul(2) && self.tex.len() > 1 {
                if let Some(key) = evict_oldest_keyed(&cand) {
                    if let Some(e) = self.tex.remove(&key) {
                        self.bytes = self.bytes.saturating_sub(e.bytes);
                        free_texture(ctx, e.tex);
                    }
                    continue;
                }
            }
            break;
        }
    }
}

/// 在纹理缓存里挑一个淘汰对象：只在「当前页没在用」的图里挑最久未用的那张。
///
/// 同一时刻（`used` 相同）时按路径字典序取，保证淘汰结果确定，不会每帧换一张。
/// 全部都在显示时返回 `None`——交给调用方决定是容忍超额还是走硬上限。
/// 抽成纯函数便于自检直接断言优先级，不需要真实的 GPU 纹理。
pub fn evict_victim_keyed(entries: &[(String, u64, bool)]) -> Option<String> {
    entries
        .iter()
        .filter(|(_, _, pinned)| !*pinned)
        .min_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)))
        .map(|(k, _, _)| k.clone())
}

/// 兜底淘汰：连当前页的图也算进来，取最久未用的一张（同样按路径字典序定序）。
pub fn evict_oldest_keyed(entries: &[(String, u64, bool)]) -> Option<String> {
    entries
        .iter()
        .min_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)))
        .map(|(k, _, _)| k.clone())
}

/// 旧接口：按（最近使用时刻, 是否正在显示）挑淘汰下标，供自检与历史用例复用。
///
/// 语义与 [`evict_victim_keyed`] 一致：优先挑没在显示的最久未用项；
/// 整张缓存都在显示时退回纯 LRU。抽成纯函数便于自检直接断言优先级。
pub fn evict_victim(entries: &[(u64, bool)]) -> Option<usize> {
    entries
        .iter()
        .enumerate()
        .filter(|(_, (_, pinned))| !*pinned)
        .min_by_key(|(_, (used, _))| *used)
        .map(|(i, _)| i)
        .or_else(|| {
            entries
                .iter()
                .enumerate()
                .min_by_key(|(_, (used, _))| *used)
                .map(|(i, _)| i)
        })
}

/// 某一页（含并列栏）里被引用的全部图片路径：块级插图 + 行内小图（原书论坛头像）。
///
/// 翻页命中排版缓存时没有新的排版结果回传，如果保护集不跟着当前页刷新，新页上的
/// 小图就可能在后续解码插入纹理时被当成「最久未用」淘汰掉，接着又触发静默补图与
/// 重排，用户看到的就是小图闪烁 / 同一位置有时出现有时不出现。抽成纯函数便于自检。
pub fn page_image_paths(doc: &crate::pagination::Doc, page: usize, cols: usize) -> Vec<String> {
    // 固定版式：整章就是一页，图片全挂在这张页面上（背景图也在其中）
    if let Some(fx) = &doc.fixed {
        return fx.image_paths();
    }
    let cols = cols.max(1);
    let mut out: Vec<String> = Vec::new();
    for c in 0..cols {
        let idx = page * cols + c;
        let Some(p) = doc.pages.get(idx) else { continue };
        let mut i = p.seg_start;
        while i < doc.segs.len() {
            let seg = &doc.segs[i];
            if seg.y >= p.y1 - 0.01 {
                break;
            }
            if let crate::pagination::SegKind::Image { path, .. } = &seg.kind {
                out.push(path.clone());
            }
            if let Some(lead) = &seg.lead {
                out.push(lead.path.clone());
            }
            i += 1;
        }
    }
    out.sort();
    out.dedup();
    out
}

/// 显式释放 GPU 纹理，避免只 drop 句柄时显存/内存滞留
fn free_texture(ctx: &Context, tex: Option<egui::TextureHandle>) {
    if let Some(t) = tex {
        let id = t.id();
        drop(t);
        ctx.tex_manager().write().free(id);
    }
}

/// 把 galley 的字符索引（egui 按 char 计数）换算成 UTF-8 字节偏移，
/// 供 `Chapter::links`（记录字节区间）做命中判断。越界返回 `None`。
fn char_to_byte(text: &str, ci: usize) -> Option<usize> {
    if ci == 0 {
        return Some(0);
    }
    let mut chars = 0usize;
    for (byte, _) in text.char_indices() {
        if chars == ci {
            return Some(byte);
        }
        chars += 1;
    }
    if chars == ci { Some(text.len()) } else { None }
}

/// 样式微调里「对齐覆盖」下拉框的显示文本
fn align_label(v: u8) -> &'static str {
    match v {
        css::ALIGN_LEFT => "左对齐",
        css::ALIGN_CENTER => "居中",
        css::ALIGN_RIGHT => "右对齐",
        css::ALIGN_JUSTIFY => "两端对齐",
        _ => "跟随样式",
    }
}

/// 在途的排版请求：章节与版式键用于去重，代号用于丢弃过期结果
#[derive(Clone, Copy, PartialEq)]
struct Inflight {
    chapter: usize,
    key: LayoutKey,
    seq: u64,
    /// 提交时刻：后台任务若 panic / 丢结果，靠它超时兜底，避免永久停在加载页
    since: std::time::Instant,
}

/// 滚轮是否应该被目录窗口吃掉：
/// 指针落在上一帧记录的目录窗口矩形内时，滚轮只滚目录条目、不带动正文翻页。
/// 抽成纯函数便于自检直接断言四种组合（目录内 / 正文区 / 无指针 / 目录未打开）。
pub fn wheel_in_toc(ptr: Option<Pos2>, toc: Option<Rect>) -> bool {
    match (ptr, toc) {
        (Some(p), Some(r)) => r.contains(p),
        _ => false,
    }
}

/// 滚轮是否应该被某个浮动面板吃掉（搜索 / 样式 / 快捷键与说明 / 最近打开）。
///
/// 指针落在上一帧记录的任一浮动面板矩形内时，滚轮只滚该面板内部的
/// `ScrollArea`，正文不跟着翻页。抽成纯函数便于自检直接断言
/// 「面板内 / 面板外 / 无指针 / 没有面板」四种组合。
pub fn wheel_in_panels(ptr: Option<Pos2>, rects: &[Rect]) -> bool {
    match ptr {
        Some(p) => rects.iter().any(|r| r.contains(p)),
        None => false,
    }
}

/// 左上角菜单栏是否显示：鼠标靠近时显示、远离时隐藏。
///
/// 判定顺序：
/// 1. 没打开书 / 处于沉浸模式 → 永不显示；
/// 2. 有面板打开（帮助、搜索）→ 显示，避免用户找不到工具栏；
/// 3. 指针落在顶部热区（`TOP_BAR_H + TOOLBAR_REVEAL_PAD` 的横带）→ 显示；
/// 4. 指针停在上一帧工具栏矩形内 → 显示（防止指针停在按钮上时因半像素误差闪掉）。
///
/// 抽成纯函数便于自检直接断言各种指针位置，不依赖真实窗口。
pub fn toolbar_visible(
    has_book: bool,
    immersive: bool,
    auto_hide: bool,
    ptr: Option<Pos2>,
    toolbar_rect: Option<Rect>,
    panel_open: bool,
) -> bool {
    if !has_book || immersive {
        return false;
    }
    if !auto_hide {
        // 关闭自动隐藏 = 常显（沉浸模式仍然隐藏，Ctrl+H 可恢复）
        return true;
    }
    if panel_open {
        return true;
    }
    let near_top = match ptr {
        Some(p) => p.y <= TOP_BAR_H + TOOLBAR_REVEAL_PAD,
        None => false,
    };
    let over_bar = match (ptr, toolbar_rect) {
        (Some(p), Some(r)) => r.contains(p),
        _ => false,
    };
    near_top || over_bar
}

/// 从拖放路径里挑出可打开的电子书：
/// - 兼容资源管理器偶尔给出的带引号路径
/// - 支持 `.lnk` 快捷方式：解析到真实目标后按目标扩展名判断（返回的仍是 `.lnk`
///   原路径，真正展开由 [`crate::book::Book::open`] 统一完成，保证命令行 / 拖拽
///    / 最近列表三条入口行为一致）
/// - 支持直接拖文件夹（递归查找第一本受支持的电子书）
/// - 不支持的格式给出明确原因，并提示管理员权限下 Windows UIPI 会阻断拖放
pub fn pick_book_from_drop(paths: &[PathBuf]) -> Result<PathBuf, String> {
    if paths.is_empty() {
        return Err("没有收到拖入的文件".to_string());
    }
    let mut skipped: Vec<String> = Vec::new();
    for raw in paths {
        let cleaned = raw.to_string_lossy().trim().trim_matches('"').to_string();
        let path = PathBuf::from(cleaned);
        if path.is_dir() {
            match find_book_in_dir(&path, 0) {
                Some(found) => return Ok(found),
                None => {
                    skipped.push(format!("{}（目录里没有可识别的电子书）", path.display()));
                    continue;
                }
            }
        }
        if !path.exists() {
            skipped.push(format!("{}（路径不存在）", path.display()));
            continue;
        }
        // .lnk 先展开，按真实目标的扩展名判断能否打开
        let target = if crate::lnk::is_lnk(&path) {
            match crate::lnk::resolve(&path) {
                Ok(t) => t,
                Err(e) => {
                    skipped.push(format!("{}（{e}）", path.display()));
                    continue;
                }
            }
        } else {
            path.clone()
        };
        if target.is_dir() {
            match find_book_in_dir(&target, 0) {
                Some(found) => return Ok(found),
                None => {
                    skipped.push(format!(
                        "{}（快捷方式指向的目录里没有可识别的电子书）",
                        path.display()
                    ));
                    continue;
                }
            }
        }
        if is_book_file(&target) {
            return Ok(path);
        }
        let ext = target
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        match crate::book::unsupported_hint(&ext) {
            Some(reason) => skipped.push(format!("{}（{reason}）", path.display())),
            None => skipped.push(format!(
                "{}（不是受支持的电子书格式）",
                path.display()
            )),
        }
    }
    let head = skipped
        .first()
        .cloned()
        .unwrap_or_else(|| "未知文件".to_string());
    Err(format!(
        "这个文件打不开：{head}。支持 {}、任意后缀的纯文本（含 .log）以及 .lnk 快捷方式。\
         若本程序以管理员身份运行，Windows 会阻止资源管理器拖放，请改用 Ctrl+O 打开。",
        crate::book::SUPPORTED_EXTS
            .iter()
            .map(|e| format!(".{e}"))
            .collect::<Vec<_>>()
            .join(" / ")
    ))
}

/// 是不是本程序能打开的文件。
///
/// 0.4.5 起不再只认四个白名单后缀：受支持格式、文件头能认出的容器、
/// 以及**任何未知后缀**（.log / .md / .text / 无后缀等）都接受，按纯文本读取；
/// 真正二进制由 `plain::open_txt` 的编码探测明确拒绝。仅「明确暂不支持的
/// 电子书容器」（AZW/KFX/LIT）直接判否，它们当文本读只会得到乱码。
fn is_book_file(path: &Path) -> bool {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if crate::book::SUPPORTED_EXTS
        .iter()
        .any(|e| *e == ext.as_str())
    {
        return true;
    }
    if crate::book::unsupported_hint(&ext).is_some() {
        return false;
    }
    if crate::book::looks_like_book(path) {
        return true;
    }
    // 其余后缀（含无后缀）统一当纯文本候选，交给打开阶段做编码校验。
    true
}

/// 在目录里递归找第一本可打开的电子书（深度上限 4，避免扫到系统目录）
fn find_book_in_dir(dir: &Path, depth: usize) -> Option<PathBuf> {
    if depth > 4 {
        return None;
    }
    let rd = std::fs::read_dir(dir).ok()?;
    let mut subdirs: Vec<PathBuf> = Vec::new();
    let mut files: Vec<PathBuf> = Vec::new();
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            subdirs.push(p);
        } else if is_book_file(&p) {
            files.push(p);
        }
    }
    files.sort();
    if let Some(f) = files.into_iter().next() {
        return Some(f);
    }
    subdirs.sort();
    for d in subdirs {
        if let Some(f) = find_book_in_dir(&d, depth + 1) {
            return Some(f);
        }
    }
    None
}

/// 末屏起点：最后一个「真实存在页」所在的屏起点。
/// 两种历史错误都会让阅读停在 49.6% 之类的位置：
/// 1) 用 `pages - cols` 当最大起点：末屏不足一栏时最后几页被挤回上一屏，永远翻不到末页；
/// 2) 用 `pages - pages % cols`：页数恰好是栏数整数倍时起点等于 `pages`，
///    落在全部页之外（空白屏），表现为「最后一屏空白、后续章节再也出不来」。
/// 正解是按最后一页 `pages - 1` 向下对齐到栏起点。
pub fn last_page_start(pages: usize, cols: usize) -> usize {
    let cols = cols.max(1);
    let pages = pages.max(1);
    if pages <= cols {
        0
    } else {
        ((pages - 1) / cols) * cols
    }
}

/// 把页码裁剪到 [0, 末屏起点] 并对齐到栏起点（末屏起点本身就是栏对齐的）
pub fn page_start_for(page: usize, pages: usize, cols: usize) -> usize {
    let cols = cols.max(1);
    let last = last_page_start(pages, cols);
    let p = page.min(last);
    p - p % cols
}

struct CachedDoc {
    chapter: usize,
    key: LayoutKey,
    chapter_data: Arc<Chapter>,
    doc: Arc<Doc>,
}

impl ReaderApp {
    /// 像素验收模式：`EPUBRUST_SHOT=1` 时整个窗口只画正文页，隐藏工具栏 / 状态条 /
    /// 进度条 / 弹层，便于 `temp/pix.py` 用「最大近白矩形」定位版心。
    fn shot_mode() -> bool {
        std::env::var("EPUBRUST_SHOT")
            .map(|v| v == "1")
            .unwrap_or(false)
    }

    pub fn new(
        ctx: &Context,
        settings: Settings,
        fonts: FontReport,
        initial: Option<PathBuf>,
    ) -> Self {
        let app = Self {
            settings,
            fonts,
            book: None,
            doc: None,
            worker: Worker::spawn(ctx),
            open_seq: 0,
            layout_seq: 0,
            inflight: None,
            failed_chapters: HashSet::new(),
            img_failed: HashSet::new(),
            img_retry: std::collections::HashMap::new(),
            loading: None,
            pending_block: None,
            chunk_from: 0,
            inflight_append: false,
            want_chunk: false,
            pending_open: initial,
            toast: None,
            status: None,
            show_help: false,
            show_recent: false,
            show_search: false,
            show_style: false,
            pending_anchor: None,
            focus_search: false,
            search_query: String::new(),
            search_msg: None,
            last_activity: 0.0,
            fullscreen: false,
            last_save: 0.0,
            wheel_accum: 0.0,
            last_wheel: 0.0,
            now: 0.0,
            frames: 0,
            toc_rect: None,
            toolbar_rect: None,
            float_rects: Vec::new(),
            sel: None,
            clip_job: None,
            show_settings: false,
            scroll_dy: 0.0,
            page_h: 0.0,
            pending_progress: 0.0,
            zoom_img: None,
            update: crate::update::UpdateState::default(),
            zoom_click_seen: false,
            assoc_status: [false; 4],
        };
        bench_log("app constructed (settings + fonts ready)");
        app
    }

    // ---------------------------------------------------------------- 主循环

    fn frame(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let now = ctx.input(|i| i.time);
        self.now = now;

        // 主题即时生效：每帧设置全局样式（幂等操作）
        self.settings.theme %= theme::count();
        let theme = theme::by_index(self.settings.theme);
        theme.apply(&ctx);

        // 先取回后台线程的结果（打开 / 排版 / 图片解码）
        self.pump(&ctx);
        // 再取回「复制图片」后台任务的结果（写入剪贴板可能耗时）
        self.poll_clip_job();

        if let Some(path) = self.pending_open.take() {
            self.open_path(&ctx, &path);
        }
        self.handle_dropped(&ctx);
        self.apply_seek(&ctx);

        // 用户活动检测（用于工具栏自动隐藏）
        let active = ctx.input(|i| !i.events.is_empty() || i.pointer.delta() != Vec2::ZERO);
        if active {
            self.last_activity = now;
        }

        let text_focus = self.show_search || self.show_style || self.show_settings;
        let actions = shortcuts::poll(&ctx, text_focus);
        for action in actions {
            self.apply_action(&ctx, action);
        }

        self.handle_wheel(&ctx, now);
        self.tick_update(&ctx);

        let full = ui.max_rect();
        ui.painter().rect_filled(full, 0.0, theme.bg);

        // 阅读区：上下留出工具栏 / 状态条
        // 像素验收模式（EPUBRUST_SHOT=1）下整窗只画正文页：`temp/pix.py` 靠
        // 「最大近白页面矩形」定位版心并统计墨迹，工具栏、状态条、进度条、
        // 目录/弹层混进来会把左右留白与墨高统计污染成噪声值。
        let clean = Self::shot_mode();
        // 底部信息栏只在开启且至少选了一项内容时才预留高度；默认关闭，
        // 这 22px 全部归还给正文（底部进度线只有 2px，叠在页面矩形边缘，
        // 与正文最底一行隔 6px 的页边距，互不遮挡）。
        let bottom_reserve = if clean || !self.settings.status_bar || self.settings.status_items == 0
        {
            0.0
        } else {
            BOTTOM_BAR_H
        };
        let content = if clean {
            full
        } else {
            Rect::from_min_max(
                Pos2::new(full.left(), full.top() + TOP_BAR_H),
                Pos2::new(full.right(), full.bottom() - bottom_reserve),
            )
        };
        let margin = self.settings.margin;
        // 页边距必须左右严格对称：脚本实测要求左 / 右留白差 ≤3px。
        // 旧实现额外扣掉 16px 滚动条槽位，1600 宽窗口实测左 54 / 右 92，肉眼可见
        // 「右边空一截」。这里不再扣槽位，左右都只吃同一个 margin，
        // 版心 = [margin, width - margin]，两侧留白完全相等。
        let usable = Rect::from_min_max(
            Pos2::new(content.left() + margin, content.top() + 12.0),
            Pos2::new(content.right() - margin, content.bottom() - 6.0),
        );
        let cols = self.cols_effective(usable.width());
        let style = TextStyle {
            font_size: self.settings.font_size,
            line_spacing: self.settings.line_spacing,
            margin,
            column_gap: self.settings.column_gap,
            columns: cols,
        };
        let gap = self.settings.column_gap;
        let col_w = ((usable.width() - gap * cols.saturating_sub(1) as f32) / cols as f32).max(60.0);
        let col_h = usable.height().max(60.0);

        self.page_h = col_h;
        let state = self.ensure_doc(&ctx, &style, col_w, col_h);
        // 上次阅读位置里的章节内进度（滚动翻页方式）在这里落地：此刻 col_h 已知，
        // 页码也已由 `ensure_doc` 定位完成。
        if self.pending_progress > 0.0 {
            let pr = self.pending_progress;
            self.pending_progress = 0.0;
            self.scroll_dy = if self.settings.page_mode == settings::PAGE_MODE_SCROLL {
                pr.clamp(0.0, 0.999) * col_h
            } else {
                0.0
            };
        }
        if self.settings.page_mode != settings::PAGE_MODE_SCROLL {
            self.scroll_dy = 0.0;
        } else {
            self.scroll_dy = self.scroll_dy.clamp(0.0, (col_h - 1.0).max(0.0));
        }
        match state {
            DocState::Ready(d) => {
                if self.settings.page_mode == settings::PAGE_MODE_SCROLL {
                    self.draw_pages_scroll(ui, d, &style, usable, cols, theme, col_w, col_h);
                } else {
                    self.draw_pages(ui, d, &style, usable, cols, theme, col_w);
                }
            }
            DocState::Loading => self.draw_loading(ui, usable, theme),
            DocState::Empty => self.draw_welcome(ui, full, theme),
        }

        // 记录窗口尺寸，退出前持久化
        self.settings.window = Some([full.width(), full.height()]);

        self.draw_progress_line(ui, theme, full);
        // 正文已经用完上一帧的面板矩形（选择命中过滤），此处再重建本帧清单：
        // 各浮动面板绘制时把自己的窗口矩形登记进来，供下一帧的滚轮 / 命中判定使用。
        self.float_rects.clear();
        self.draw_toolbar(&ctx, theme, now);
        self.draw_status(&ctx, theme, now);
        self.draw_toc(&ctx, theme);
        self.draw_search(&ctx, theme);
        self.draw_style(&ctx, theme);
        self.draw_settings(&ctx, theme);
        self.draw_update(&ctx, theme);
        self.draw_help(&ctx, theme);
        self.draw_recent(&ctx, theme);
        self.draw_toast(&ctx, theme);
        self.draw_image_zoom(&ctx, theme);

        // 事件驱动重绘：只在确有需要时请求，空闲时不再定时刷新
        self.request_repaint(&ctx, now);

        if self.frames == 0 {
            bench_log("first frame completed");
        }
        self.frames = self.frames.saturating_add(1);
    }

    /// 按需请求重绘：加载中 / 提示条计时 / 工具栏自动隐藏
    fn request_repaint(&self, ctx: &Context, now: f64) {
        if self.loading.is_some() {
            ctx.request_repaint();
            return;
        }
        let mut wait: Option<f64> = None;
        if self.book.is_some() && !self.settings.immersive {
            let idle = now - self.last_activity;
            if idle < IDLE_HIDE_SECS {
                let left = (IDLE_HIDE_SECS - idle).clamp(0.01, IDLE_HIDE_SECS);
                wait = Some(wait.map_or(left, |w| w.min(left)));
            }
        }
        if let Some(t) = &self.toast {
            let left = t.until - now;
            if left > 0.0 {
                wait = Some(wait.map_or(left, |w| w.min(left)));
            }
        }
        // 后台排版 / 补图任务在飞行中时给一个低频兜底唤醒：
        // 后台 worker 不持有 egui Context，任务完成时无法主动 request_repaint，
        // 只靠输入事件唤醒会出现「结果已经在通道里、画面却停在旧帧」的状态，
        // 用户观感就是连续翻页 / 切章后窗口假死、CPU 归零。这里 80ms 轮询一次，
        // 既能及时采纳结果，又不会像每帧 request_repaint 那样让事件循环连轴转。
        if self.inflight.is_some() {
            wait = Some(wait.map_or(0.08, |w| w.min(0.08)));
        }
        if let Some(w) = wait {
            ctx.request_repaint_after(Duration::from_secs_f64(w.clamp(0.01, 5.0)));
        }
    }

    // ------------------------------------------------------- 后台结果回传

    /// 收取后台线程结果并更新 UI 状态
    fn pump(&mut self, ctx: &Context) {
        while let Some(res) = self.worker.try_recv() {
            match res {
                Res::Opened { seq, meta } => {
                    // 只有最新一次打开的结果被采纳。排版任务有独立代号，
                    // 不会再让还在排队的打开结果被误判为过期而丢弃（目录停在上一本书的根因）。
                    if !crate::bg::accept_open(seq, self.open_seq) {
                        continue;
                    }
                    self.loading = None;
                    match *meta {
                        Ok(m) => self.on_opened(ctx, m),
                        Err(e) => {
                            self.book = None;
                            self.doc = None;
                            self.inflight = None;
                            self.pending_block = None;
                            self.toast_err(e);
                        }
                    }
                }
                Res::Doc(res) => self.on_layout(ctx, *res),
                Res::Failed { seq, msg } => {
                    if seq != self.layout_seq {
                        continue;
                    }
                    self.loading = None;
                    self.inflight = None;
                    // 记下失败章节：继续翻页时跳过它，不再原地卡住
                    if let Some(b) = self.book.as_ref() {
                        let c = b.chapter;
                        self.failed_chapters.insert(c);
                    }
                    self.toast_err(format!("{msg}（第 {} 章）", self.book.as_ref().map(|b| b.chapter + 1).unwrap_or(0)));
                }
            }
        }
    }

    /// 打开成功：安装书籍元数据并恢复上次阅读位置
    fn on_opened(&mut self, ctx: &Context, meta: BookMeta) {
        let mut toc_open = self.book.as_ref().map(|b| b.toc_open).unwrap_or(true);
        // 截图 / 像素验收模式：目录侧栏默认会遮住半个窗口，脚本又无法可靠地
        // PostMessage 关闭它，因此设置 EPUBRUST_SHOT=1 时直接以「目录关闭」启动。
        if std::env::var("EPUBRUST_SHOT").map(|v| v == "1").unwrap_or(false) {
            toc_open = false;
        }
        let pos = self.settings.position_of(&meta.path);
        let mut book = Book {
            path: meta.path.clone(),
            format: meta.format,
            spine_len: meta.spine_len.max(1),
            images: ImageStore::default(),
            cover: meta.cover.map(|(t, _)| t),
            chapter: 0,
            page: 0,
            toc_open,
            flat_toc: meta.flat_toc,
            title: meta.title.clone(),
            author: meta.author,
            spine: meta.spine,
            css_files: meta.css_files,
            css_bytes: meta.css_bytes,
            faces: meta.faces,
            bad_faces: meta.bad_faces,
        };
        let block = pos.map(|p| p.block).unwrap_or(0);
        if let Some(p) = pos {
            book.chapter = p.chapter.min(book.spine_len.saturating_sub(1));
        }
        self.book = Some(book);
        self.doc = None;
        self.inflight = None;
        self.loading = None;
        // 换书必须彻底重置上一本书的界面状态
        self.search_msg = None;
        self.search_query.clear();
        self.show_search = false;
        self.focus_search = false;
        self.show_recent = false;
        self.failed_chapters.clear();
        self.img_failed.clear();
        self.img_retry.clear();
        self.pending_block = Some(block);
        self.pending_progress = pos.map(|p| p.progress).unwrap_or(0.0);
        self.scroll_dy = 0.0;
        self.zoom_img = None;
        self.pending_anchor = None;
        // 书内 @font-face 字体在此注册（关闭「使用书内内嵌字体」时自动跳过）
        self.install_fonts(ctx);
        if let Some(b) = self.book.as_ref() {
            let mut note = format!(
                "格式：{} · 样式：{}",
                b.format,
                self.settings.style.mode_enum().label()
            );
            if b.css_files > 0 {
                note.push_str(&format!(
                    " · 书内样式表 {} 个（{:.1} KB）",
                    b.css_files,
                    b.css_bytes as f32 / 1024.0
                ));
            }
            if !b.faces.is_empty() {
                note.push_str(&format!(" · 内嵌字体 {} 个", b.faces.len()));
            }
            if b.bad_faces > 0 {
                note.push_str(&format!(" · {} 个字体不可用", b.bad_faces));
            }
            self.status = Some(note);
        }
        self.settings.touch_recent(&meta.path, &meta.title);
        self.persist(true);
        ctx.send_viewport_cmd(egui::ViewportCommand::Title(format!(
            "Epub Reader {} — {}",
            update::current_version(),
            meta.title
        )));
        bench_log(&format!(
            "book opened: chapters={} title={}",
            self.book.as_ref().map(|b| b.spine_len).unwrap_or(0),
            self.book.as_ref().map(|b| b.title.as_str()).unwrap_or("")
        ));
    }

    /// 排版完成：写入缓存、恢复页码
    fn on_layout(&mut self, ctx: &Context, res: DocRes) {
        if res.seq != self.layout_seq {
            return;
        }
        let Some(book) = self.book.as_mut() else { return };
        // 结果已回来：无论章节是否仍然匹配都要清掉在途标记。
        // 否则翻页跨章后旧结果被丢弃、新章节又因「在途」不再提交，界面会永久停在加载中。
        self.inflight = None;
        self.loading = None;
        if book.chapter != res.chapter {
            return;
        }
        // 记住本章确定拿不到的图片（外链 429 / 坏文件），补图流程据此不再重复尝试
        let res_chapter = res.chapter;
        for p in res.failed_imgs.iter() {
            self.img_failed.insert((res_chapter, p.clone()));
        }
        // 这批纹理先暂存，等「当前显示页」算出来、把它引用的图片钉住之后再入库。
        // 先入库的写法有问题：入库触发的淘汰只能看到上一页（或空）的保护集，
        // 刚解码好的本页图片可能立刻被淘汰，下一帧又判定缺图、补图重排，
        // 屏幕上的图就会持续闪进闪出。
        let textures = res.textures;
        let mut used: Vec<String> = Vec::new();
        for seg in &res.doc.segs {
            if let SegKind::Image { path, .. } = &seg.kind {
                used.push(path.clone());
            }
            // 段首小图（论坛头像）是独立绘制的 lead，不在 SegKind::Image 里。
            // 旧实现漏掉它，导致这些头像纹理刚解码就因「本轮未被 touch」被判为
            // 最久未用而被淘汰，下一帧又补图重排：画面上小图一会儿灰块一会儿原图，
            // 也就是用户看到的「小图片抖动 / 有的地方出现有的地方不出现」。
            if let Some(lead) = &seg.lead {
                used.push(lead.path.clone());
            }
        }
        used.sort();
        used.dedup();
        let page = book.page;

        if let Some(note) = res.note {
            self.status = Some(note);
        }
        // 分片续排：把新一片接在已有页后面，页码与定位保持不变
        let append = std::mem::take(&mut self.inflight_append);
        let can_append = append
            && self
                .doc
                .as_ref()
                .map(|c| {
                    c.chapter == res.chapter
                        && c.key == res.key
                        && c.doc.block_to == res.doc.block_from
                        && c.doc.fixed.is_none()
                })
                .unwrap_or(false);
        let doc = if can_append {
            let mut merged = self
                .doc
                .take()
                .map(|c| (*c.doc).clone())
                .unwrap_or_else(|| (*res.doc).clone());
            merged.append_range((*res.doc).clone(), res.key.h as f32);
            Arc::new(merged)
        } else {
            res.doc.clone()
        };
        let pages = doc.pages.len().max(1);
        let cols = res.key.cols.max(1);
        let target = match self.pending_block.take() {
            Some(b) if b == usize::MAX => pages.saturating_sub(1),
            Some(b) => doc.page_of_block(b),
            None => page.min(pages.saturating_sub(1)),
        };
        self.doc = Some(CachedDoc {
            chapter: res.chapter,
            key: res.key,
            chapter_data: res.chapter_data,
            doc,
        });
        self.inflight = None;
        self.loading = None;
        self.set_page(target, cols, pages);
        // 内部链接 / 目录条目跳到别的章节时，排版完成后按锚点再精确定位
        if let Some(name) = self.pending_anchor.take()
            && let Some(cd) = self.doc.as_ref()
            && let Some(b) = cd.chapter_data.anchor_block(&name)
        {
            // 锚点落在本次分片之后（单文件合集书常见：整章几百块、目录条目散落全章）：
            // 直接算页码会落回片末最后一页，看起来「点了目录没跳」。
            // 这里转成定位请求，下一帧会按目标块重排该分片，排完再精确落位。
            if b >= cd.doc.block_to && cd.doc.has_more() {
                // 不在这里清 doc：下一帧 ensure_doc 依据 pending_block 与 block_to
                // 判定「目标块未排到」，按目标块重排分片后再精确落位。
                self.pending_block = Some(b);
            } else {
                let p = cd.doc.page_of_block(b);
                self.set_page(p, cols, pages);
            }
        }
        self.save_position();
        // 先把「最终显示的这一页」引用的图片钉住，再入库这批纹理：
        // 入库过程中的淘汰从此不会碰到本页的图。
        self.refresh_image_pins();
        if let Some(b) = self.book.as_mut() {
            for (key, tex, bytes) in textures {
                if tex.is_some() {
                    // 这张图已经拿到纹理，退避记录作废，下次真被淘汰后可以立刻补
                    self.img_retry.remove(&(res_chapter, key.clone()));
                }
                b.images.insert(ctx, key, tex, bytes);
            }
            // 按阅读顺序刷使用时刻（逐个递增，LRU 才有真实先后）
            b.images.touch(&used);
        }
        // 入库时可能挤掉别的图，最后再按当前页确认一次保护集
        self.refresh_image_pins();
        bench_log(&format!(
            "layout ready: chapter={} pages={} images={}",
            res.chapter,
            pages,
            used.len()
        ));
    }

    /// 把纹理保护集刷新成「当前显示页引用到的图片」，并把这些图标成最近使用。
    ///
    /// 每帧绘制前都会调用一次（命中排版缓存的翻页路径同样调用）：
    /// 保护集只跟当前页走，翻页后旧页的图重新变成可淘汰对象，本页的图一定留到
    /// 下一帧之后，绘制路径就不会在「有纹理 / 没有纹理」之间来回摆动。
    fn refresh_image_pins(&mut self) {
        let Some((doc, cols)) = self
            .doc
            .as_ref()
            .map(|cd| (cd.doc.clone(), cd.key.cols.max(1)))
        else {
            return;
        };
        let page = self.book.as_ref().map(|b| b.page).unwrap_or(0);
        let pins = page_image_paths(&doc, page, cols);
        // 本页要显示的图立刻清掉补图退避：翻回上一页时能马上重取，
        // 不会因为退避时间没到而先显示一段「图片无法显示」。
        let chapter = self.book.as_ref().map(|b| b.chapter).unwrap_or(0);
        for p in &pins {
            self.img_retry.remove(&(chapter, p.clone()));
        }
        // 放大浮层正在看的那张图也必须留在缓存里，否则会被本帧的整页重建挤掉
        let mut pins = pins;
        if let Some(z) = self.zoom_img.clone()
            && !pins.iter().any(|p| *p == z)
        {
            pins.push(z);
        }
        if let Some(b) = self.book.as_mut() {
            b.images.touch(&pins);
            b.images.set_pinned(pins);
        }
    }

    /// 重新安装字体：启用「使用书内内嵌字体」时把书籍字体插到正文族最前面
    fn install_fonts(&mut self, ctx: &Context) {
        let faces: Vec<EmbeddedFace> = if self.settings.style.embedded_fonts {
            self.book
                .as_ref()
                .map(|b| b.faces.clone())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        self.fonts =
            fonts::install_with_embedded(ctx, &faces, &self.settings.font_family);
    }

    /// 样式配置变化后调用：作废排版缓存、重装字体（如需要）、持久化
    fn after_style_change(&mut self, ctx: &Context, fonts_changed: bool) {
        self.doc = None;
        self.inflight = None;
        self.pending_anchor = None;
        if fonts_changed {
            self.install_fonts(ctx);
        }
        self.persist(false);
    }

    /// 切换样式模式（索引按 `Mode::all()` 顺序，越界忽略）
    fn set_style_mode(&mut self, ctx: &Context, idx: usize) {
        let Some(m) = Mode::all().get(idx).copied() else {
            return;
        };
        if self.settings.style.mode == m as usize {
            return;
        }
        self.settings.style.mode = m as usize;
        self.toast_ok(format!("样式模式：{}", m.label()));
        self.after_style_change(ctx, false);
    }

    /// 加载中页面：转圈 + 文本提示（后台任务完成前一直显示）
    fn draw_loading(&mut self, ui: &mut egui::Ui, area: Rect, theme: Theme) {
        let painter = ui.painter();
        let center = area.center();
        let label = self
            .loading
            .as_ref()
            .map(|l| l.label.clone())
            .unwrap_or_else(|| "正在加载…".to_string());
        painter.text(
            Pos2::new(center.x, center.y + 4.0),
            Align2::CENTER_TOP,
            &label,
            pagination::font_id(13.0, false, false),
            theme.muted,
        );
        let spin = Rect::from_center_size(Pos2::new(center.x, center.y - 26.0), Vec2::splat(22.0));
        ui.put(
            spin,
            egui::Spinner::new().color(theme.accent),
        );
    }

    /// 有效列数：用户选择双栏 + 窗口足够宽，否则降级单栏
    fn cols_effective(&self, usable_width: f32) -> usize {
        if self.settings.page_mode == settings::PAGE_MODE_SCROLL {
            return 1;
        }
        if self.settings.columns >= 2 && usable_width >= TWO_COLUMN_MIN_WIDTH {
            2
        } else {
            1
        }
    }

    // ---------------------------------------------------------------- 输入

    fn handle_dropped(&mut self, ctx: &Context) {
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .collect()
        });
        if dropped.is_empty() {
            return;
        }
        match pick_book_from_drop(&dropped) {
            Ok(path) => {
                self.toast_ok(format!(
                    "正在打开拖入的《{}》",
                    util::file_stem(&path.display().to_string())
                ));
                self.open_path(ctx, &path);
            }
            Err(msg) => self.toast_err(msg),
        }
    }

    fn handle_wheel(&mut self, ctx: &Context, now: f64) {
        if self.book.is_none() {
            return;
        }
        // 指针停在目录窗口内时，滚轮完全交给目录自己的 ScrollArea：
        // 只滚动目录条目，不再带动 EPUB 正文翻页。窗口矩形取上一帧绘制时
        // 记录的值（滚轮处理早于本帧 UI 绘制），首次打开的那一帧不拦截。
        // 其它浮动面板（尤其「快捷键与说明」）同理：面板内滚动只滚面板，
        // 书籍主界面不能跟着翻页。
        let ptr = ctx.input(|i| i.pointer.hover_pos());
        if wheel_in_toc(ptr, self.toc_rect) || wheel_in_panels(ptr, &self.float_rects) {
            self.wheel_accum = 0.0;
            return;
        }
        let dy = ctx.input(|i| i.smooth_scroll_delta.y);
        if dy.abs() < 0.5 {
            if now - self.last_wheel > 0.35 {
                self.wheel_accum = 0.0;
            }
            return;
        }
        // 滚动翻页方式：滚轮直接推动页内偏移，观感是连续滚动；
        // 整屏翻页方式仍按阈值累积，一次滚一格。
        if self.settings.page_mode == settings::PAGE_MODE_SCROLL {
            self.scroll_by(ctx, dy);
            return;
        }
        self.wheel_accum += dy;
        if now - self.last_wheel < 0.13 {
            return;
        }
        if self.wheel_accum.abs() >= 40.0 {
            let dir = if self.wheel_accum < 0.0 { 1 } else { -1 };
            self.wheel_accum = 0.0;
            self.last_wheel = now;
            self.page_step(ctx, dir);
        }
    }

    /// 滚动翻页：按像素推动页内偏移，越过页边界时自动换页 / 换章。
    fn scroll_by(&mut self, ctx: &Context, dy: f32) {
        let ph = self.page_h.max(1.0);
        self.scroll_dy -= dy;
        self.last_activity = self.now;
        let mut guard = 0;
        while guard < 12 {
            guard += 1;
            let before = self.book.as_ref().map(|b| (b.chapter, b.page));
            if self.scroll_dy >= ph {
                self.scroll_dy -= ph;
                self.page_step(ctx, 1);
            } else if self.scroll_dy < 0.0 {
                self.scroll_dy += ph;
                self.page_step(ctx, -1);
            } else {
                break;
            }
            let after = self.book.as_ref().map(|b| (b.chapter, b.page));
            if before == after {
                // 到底 / 到顶：夹住偏移，不再空转
                self.scroll_dy = self.scroll_dy.clamp(0.0, (ph - 1.0).max(0.0));
                break;
            }
        }
        self.scroll_dy = self.scroll_dy.clamp(0.0, (ph - 1.0).max(0.0));
        self.save_position();
        self.persist(false);
    }

    fn apply_action(&mut self, ctx: &Context, action: Action) {
        self.last_activity = self.now;
        match action {
            Action::Open => self.open_dialog(ctx),
            Action::Recent => self.show_recent = !self.show_recent,
            Action::ToggleToc => {
                if let Some(b) = self.book.as_mut() {
                    b.toc_open = !b.toc_open;
                }
            }
            Action::ToggleColumns => {
                self.settings.columns = if self.settings.columns >= 2 { 1 } else { 2 };
                let name = if self.settings.columns >= 2 {
                    "双栏"
                } else {
                    "单栏"
                };
                self.toast_ok(format!("已切换为{name}阅读"));
                self.persist(false);
            }
            Action::NextTheme => {
                self.settings.theme = (self.settings.theme + 1) % theme::count();
                self.toast_ok(format!("主题：{}", theme::by_index(self.settings.theme).name));
                self.persist(false);
            }
            Action::PrevTheme => {
                let n = theme::count();
                self.settings.theme = (self.settings.theme + n - 1) % n;
                self.toast_ok(format!("主题：{}", theme::by_index(self.settings.theme).name));
                self.persist(false);
            }
            Action::SetTheme(i) => {
                if i < theme::count() {
                    self.settings.theme = i;
                    self.toast_ok(format!("主题：{}", theme::by_index(i).name));
                    self.persist(false);
                }
            }
            Action::NextPage => self.page_step(ctx, 1),
            Action::PrevPage => self.page_step(ctx, -1),
            Action::FirstPage => self.goto_chapter(0, 0),
            Action::LastPage => {
                let last = self
                    .book
                    .as_ref()
                    .map(|b| b.spine_len.saturating_sub(1))
                    .unwrap_or(0);
                self.goto_chapter(last, usize::MAX);
            }
            Action::NextChapter => {
                let (cur, total) = match &self.book {
                    Some(b) => (b.chapter, b.spine_len),
                    None => return,
                };
                if cur + 1 < total {
                    self.goto_chapter(cur + 1, 0);
                } else {
                    self.toast_ok("已是最后一章");
                }
            }
            Action::PrevChapter => {
                let cur = match &self.book {
                    Some(b) => b.chapter,
                    None => return,
                };
                if cur > 0 {
                    self.goto_chapter(cur - 1, 0);
                } else {
                    self.toast_ok("已是第一章");
                }
            }
            Action::FontInc => {
                self.settings.font_size = (self.settings.font_size + 1.0).min(60.0);
                self.toast_ok(format!("字号 {:.0}", self.settings.font_size));
                self.persist(false);
            }
            Action::FontDec => {
                self.settings.font_size = (self.settings.font_size - 1.0).max(10.0);
                self.toast_ok(format!("字号 {:.0}", self.settings.font_size));
                self.persist(false);
            }
            Action::LineInc => {
                self.settings.line_spacing = (self.settings.line_spacing + 0.08).min(3.0);
                self.toast_ok(format!("行距 {:.2}", self.settings.line_spacing));
                self.persist(false);
            }
            Action::LineDec => {
                self.settings.line_spacing = (self.settings.line_spacing - 0.08).max(1.0);
                self.toast_ok(format!("行距 {:.2}", self.settings.line_spacing));
                self.persist(false);
            }
            Action::ToggleFullscreen => {
                self.fullscreen = !self.fullscreen;
                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.fullscreen));
                self.settings.immersive = self.fullscreen;
                self.persist(false);
            }
            Action::ToggleToolbar => {
                self.settings.immersive = !self.settings.immersive;
                let msg = if self.settings.immersive {
                    "沉浸模式：工具栏已隐藏（Ctrl+H 恢复）"
                } else {
                    "工具栏已显示"
                };
                self.toast_ok(msg);
                self.persist(false);
            }
            Action::Search => {
                self.show_search = true;
                self.focus_search = true;
            }
            Action::Help => self.show_help = !self.show_help,
            Action::StylePanel => self.show_style = !self.show_style,
            Action::CheckUpdate => {
                if self.update.busy() {
                    self.toast_ok("正在检查更新…");
                } else {
                    self.update.start();
                    self.settings.last_update_check = crate::update::now_unix();
                    self.persist(false);
                    self.toast_ok("开始检查更新…");
                    self.show_settings = true;
                }
            }
            Action::Settings => {
                self.show_settings = !self.show_settings;
                self.update.lanzou = self.settings.lanzou_url.clone();
                if self.show_settings {
                    // 升级到新版后自动把已接管格式的图标校正为专用图标（幂等）
                    crate::assoc::sync_icons();
                    self.assoc_status = crate::assoc::EXTS.map(crate::assoc::is_default_handler);
                }
            }
            Action::SetStyleMode(i) => self.set_style_mode(ctx, i),
            Action::NextStyleMode => {
                let all = Mode::all();
                let cur = self.settings.style.mode_enum();
                let pos = all.iter().position(|m| *m == cur).unwrap_or(0);
                self.set_style_mode(ctx, (pos + 1) % all.len());
            }
            Action::ToggleEmbeddedCss => {
                self.settings.style.embedded_css = !self.settings.style.embedded_css;
                let on = self.settings.style.embedded_css;
                self.toast_ok(format!(
                    "书内 CSS：{}",
                    if on { "使用" } else { "忽略（用回退样式）" }
                ));
                self.after_style_change(ctx, false);
            }
            Action::ToggleEmbeddedFonts => {
                self.settings.style.embedded_fonts = !self.settings.style.embedded_fonts;
                let on = self.settings.style.embedded_fonts;
                self.toast_ok(format!(
                    "书内内嵌字体：{}",
                    if on { "使用" } else { "忽略（用系统字体）" }
                ));
                self.after_style_change(ctx, true);
            }
            Action::Escape => {
                if self.zoom_img.is_some() {
                    // 图片放大浮层优先级最高：Esc 先关浮层
                    self.zoom_img = None;
                    self.zoom_click_seen = false;
                } else if self.show_search {
                    self.show_search = false;
                } else if self.show_style {
                    self.show_style = false;
                } else if self.show_help {
                    self.show_help = false;
                } else if self.show_recent {
                    self.show_recent = false;
                } else if self.settings.immersive {
                    self.settings.immersive = false;
                } else if self.fullscreen {
                    self.fullscreen = false;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
                }
            }
            Action::Quit => {
                self.save_position();
                self.persist(true);
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
    }

    // ---------------------------------------------------------------- 打开 / 关闭

    fn open_dialog(&mut self, ctx: &Context) {
        let picked = rfd::FileDialog::new()
            .add_filter(
                "电子书（全部支持格式）",
                &["epub", "txt", "mobi", "azw3", "lnk"],
            )
            .add_filter("EPUB 电子书", &["epub"])
            .add_filter("纯文本（.txt / .log 等）", &["txt", "log", "md", "text"])
            .add_filter("Kindle（MOBI / AZW3）", &["mobi", "azw3"])
            .add_filter("书签快捷方式（.lnk）", &["lnk"])
            .add_filter("所有文件", &["*"])
            .set_title("选择电子书文件")
            .pick_file();
        if let Some(path) = picked {
            self.open_path(ctx, &path);
        }
    }

    fn open_path(&mut self, ctx: &Context, path: &Path) {
        if !path.exists() {
            self.toast_err(format!("文件不存在：{}", path.display()));
            return;
        }
        // 打开与解析全部交给后台线程，UI 线程立即返回并显示加载状态。
        // 打开代号与排版代号彼此独立：排版请求不会再让这次打开的结果过期。
        self.open_seq = self.worker.mark_open();
        self.layout_seq = 0;
        self.inflight = None;
        self.doc = None;
        self.search_msg = None;
        self.search_query.clear();
        self.pending_anchor = None;
        self.pending_block = None;
        self.failed_chapters.clear();
        self.img_failed.clear();
        self.img_retry.clear();
        self.loading = Some(Loading {
            label: format!(
                "正在打开《{}》…",
                util::file_stem(&path.display().to_string())
            ),
        });
        self.worker.send(Job::Open {
            seq: self.open_seq,
            path: path.to_path_buf(),
        });
        ctx.request_repaint();
    }

    // ---------------------------------------------------------------- 排版缓存

    /// 取得当前章节的排版结果（必要时提交后台任务），并应用待定位位置。
    fn ensure_doc(&mut self, ctx: &Context, style: &TextStyle, col_w: f32, col_h: f32) -> DocState {
        let Some(b) = self.book.as_ref() else {
            return DocState::Empty;
        };
        let chapter_idx = b.chapter;
        let key = LayoutKey {
            size: (style.font_size * 10.0) as i32,
            spacing: (style.line_spacing * 100.0) as i32,
            cols: style.columns.max(1),
            w: col_w as i32,
            h: col_h as i32,
            theme: self.settings.theme,
            style: self.settings.style.fingerprint(),
        };

        // 翻到片末要求续排：把本章下一片静默接到已有页后面
        if self.want_chunk {
            self.want_chunk = false;
            if let Some(c) = self.doc.as_ref().filter(|c| {
                c.chapter == chapter_idx && c.key == key && c.doc.has_more() && c.doc.fixed.is_none()
            }) {
                let from = c.doc.block_to;
                let same_job = self
                    .inflight
                    .map(|f| f.chapter == chapter_idx && f.key == key)
                    .unwrap_or(false);
                if !same_job {
                    self.submit_layout(
                        ctx, chapter_idx, key, style, col_w, col_h, &[], true, from, 0, true,
                    );
                    return DocState::Ready(self.doc.as_ref().map(|c| c.doc.clone()).unwrap());
                }
            }
        }

        // 定位目标还没排到（分片排版只排到 block_to）：以目标块所在分片起点重排。
        // 目录 / 搜索结果 / 上次阅读位置都可能落在未排区间，直接复用旧分片会
        // 定位到一个错误的页码。
        let need_chunk = match self.pending_block {
            Some(b) if b != usize::MAX => self
                .doc
                .as_ref()
                .filter(|c| c.chapter == chapter_idx && c.key == key)
                .map(|c| b >= c.doc.block_to && c.doc.has_more())
                .unwrap_or(false),
            _ => false,
        };
        if need_chunk {
            let b = self.pending_block.take().unwrap_or(0);
            self.chunk_from = b - b % crate::bg::CHUNK_BLOCKS;
            self.doc = None;
            self.inflight = None;
            // 必须显式给到目标块（block_end = b + 1）：分片长度现在会按图片数量
            // 自适应收缩，只给起点的话这一片可能够不到目标块，定位请求会无限重排。
            self.submit_layout(
                ctx,
                chapter_idx,
                key,
                style,
                col_w,
                col_h,
                &[],
                false,
                self.chunk_from,
                b + 1,
                false,
            );
            return DocState::Loading;
        }

        // 已命中缓存：先应用定位请求；纹理若被淘汰则后台补齐后继续用当前排版绘制
        let cached_doc = self
            .doc
            .as_ref()
            .filter(|c| c.chapter == chapter_idx)
            .map(|c| (c.key, c.doc.clone()));
        if let Some((ckey, doc)) = cached_doc {
            // 用现成缓存，不再需要预置的分片起点
            self.chunk_from = 0;
            let pages = doc.pages.len().max(1);
            let block = self.pending_block.take();
            let target = block.map(|b| {
                if b == usize::MAX {
                    pages.saturating_sub(1)
                } else {
                    doc.page_of_block(b)
                }
            });
            if let Some(t) = target {
                self.set_page(t, key.cols, pages);
            }
            if ckey == key {
                // 翻页 / 切成双栏都命中缓存，没有新的排版结果回传：这里必须把纹理保护集
                // 跟着当前页重建（整体替换，不是追加），否则本页的小图在后续解码插入
                // 纹理时可能被当成最久未用淘汰，接着又补图重排，肉眼就是小图闪烁。
                self.refresh_image_pins();
                let same_job = self
                    .inflight
                    .map(|f| f.chapter == chapter_idx && f.key == key)
                    .unwrap_or(false);
                if !same_job {
                    self.refill_images(ctx, chapter_idx, key, style, col_w, col_h, &doc);
                }
                return DocState::Ready(doc);
            }
        }

        // 同一版式已有在途任务：等待即可，不重复提交；已过期的在途标记直接丢弃重提
        if let Some(f) = self.inflight {
            if f.chapter == chapter_idx && f.key == key {
                if f.seq == self.layout_seq {
                    // 死锁兜底：后台排版若因解码异常 / 通道丢失而永不返回，这里之前会
                    // 无条件永久返回 Loading，窗口停在“正在排版”，翻页与切章全被吞掉，
                    // 用户观感就是假死。超时后放弃在途标记，让下一次调度重新提交。
                    if f.since.elapsed() > Duration::from_secs(12) {
                        self.inflight = None;
                        self.toast_err(
                            "后台排版超时，已取消本次任务，可直接重试或翻页".to_string(),
                        );
                        ctx.request_repaint();
                    } else {
                        return DocState::Loading;
                    }
                } else {
                    self.inflight = None;
                }
            }
        }

        // 首次排版：从 chunk_from 开始排一片（跳转/续排会预先设好起点）
        let from = std::mem::take(&mut self.chunk_from);
        self.submit_layout(ctx, chapter_idx, key, style, col_w, col_h, &[], false, from, 0, false);
        DocState::Loading
    }

    /// 当前页需要、但纹理已被 LRU 淘汰的图片：只补解码，不重排
    fn refill_images(
        &mut self,
        ctx: &Context,
        chapter_idx: usize,
        key: LayoutKey,
        style: &TextStyle,
        col_w: f32,
        col_h: f32,
        doc: &Arc<Doc>,
    ) {
        let page = self.book.as_ref().map(|b| b.page).unwrap_or(0);
        let failed = &self.img_failed;
        let missing = match self.book.as_ref() {
            Some(b) => crate::bg::missing_images(doc, page, key.cols, &|p: &str| {
                // 失败过的图当作「已就绪」：它永远不会有纹理，若仍算缺失，
                // 补图任务会一轮接一轮提交，形成假死。
                b.images.tex.contains_key(p)
                    || failed.contains(&(chapter_idx, p.to_string()))
            }),
            None => Vec::new(),
        };
        if missing.is_empty() {
            return;
        }
        // 退避：同一张图刚补过就等一会儿再补。这是保护集失效时的最后一道保险，
        // 保证最坏情况是「出图慢一点」，而不是整页图片持续闪进闪出。
        let now = self.now;
        let missing: Vec<String> = missing
            .into_iter()
            .filter(|p| {
                self.img_retry
                    .get(&(chapter_idx, p.clone()))
                    .map(|(_, next)| *next <= now)
                    .unwrap_or(true)
            })
            .collect();
        if missing.is_empty() {
            return;
        }
        for p in missing.iter() {
            let slot = self
                .img_retry
                .entry((chapter_idx, p.clone()))
                .or_insert((0, 0.0));
            slot.0 = slot.0.saturating_add(1);
            // 0.8s → 1.6s → 3.2s …，封顶 5s
            let backoff = (0.4f64 * (1u32 << slot.0.min(4)) as f64).min(5.0);
            slot.1 = now + backoff;
        }
        // 补图是「静默重排」：不显示加载页，避免每帧闪一次加载态
        self.submit_layout(
            ctx,
            chapter_idx,
            key,
            style,
            col_w,
            col_h,
            &missing,
            true,
            doc.block_from,
            doc.block_to,
            false,
        );
    }

    /// 提交后台排版任务（章节解析 + 图片解码 + 分页全部在后台线程完成）
    #[allow(clippy::too_many_arguments)]
    fn submit_layout(
        &mut self,
        ctx: &Context,
        chapter_idx: usize,
        key: LayoutKey,
        style: &TextStyle,
        col_w: f32,
        col_h: f32,
        only: &[String],
        quiet: bool,
        block_from: usize,
        block_end: usize,
        append: bool,
    ) {
        let (have, colors) = match self.book.as_ref() {
            Some(b) => (b.images.keys(), theme::by_index(self.settings.theme).colors()),
            None => return,
        };
        self.layout_seq = self.worker.mark_layout();
        self.worker.send(Job::Layout {
            seq: self.layout_seq,
            chapter: chapter_idx,
            key,
            style: *style,
            cfg: self.settings.style.clone(),
            col_w,
            col_h,
            colors,
            ppp: ctx.pixels_per_point(),
            have,
            only: only.to_vec(),
            block_from,
            block_end,
        });
        self.inflight = Some(Inflight {
            chapter: chapter_idx,
            key,
            seq: self.layout_seq,
            since: std::time::Instant::now(),
        });
        self.inflight_append = append;
        if quiet {
            // 静默补图 / 静默续排：不挂加载页，靠一次性延时重绘去收结果。
            // 绝不能每帧 request_repaint —— 那会让事件循环连轴转，
            // 表现为连续翻页后窗口失去响应。
            ctx.request_repaint_after(std::time::Duration::from_millis(140));
        } else {
            self.loading = Some(Loading {
                label: if block_from == 0 {
                    format!("正在排版第 {} 章…", chapter_idx + 1)
                } else {
                    format!("正在续排第 {} 章…", chapter_idx + 1)
                },
            });
            ctx.request_repaint();
        }
    }

    /// 本章是否还有未排完的分片
    fn has_more_chunk(&self) -> bool {
        self.doc.as_ref().map(|c| c.doc.has_more()).unwrap_or(false)
    }

    /// 请求续排下一片（真正的提交在下一帧 `ensure_doc` 里，那里才有版面几何）
    fn request_chunk(&mut self, ctx: &Context) {
        if self.inflight.is_some() {
            return;
        }
        self.want_chunk = true;
        ctx.request_repaint();
    }

    /// 设置页码：裁剪到合法起点并按栏对齐（末屏允许不满一栏，保证能一路翻到最后一页）
    fn set_page(&mut self, page: usize, cols: usize, pages: usize) {
        let p = page_start_for(page, pages, cols);
        if let Some(b) = self.book.as_mut() {
            b.page = p;
        }
    }

    // ---------------------------------------------------------------- 导航

    fn page_step(&mut self, ctx: &Context, dir: i32) {
        let Some(cache) = &self.doc else { return };
        let pages = cache.doc.pages.len().max(1);
        let step = cache.key.cols.max(1);
        let (cur_chapter, page) = match &self.book {
            Some(b) => (b.chapter, b.page),
            None => return,
        };
        let last = last_page_start(pages, step);
        if dir < 0 {
            if page > 0 {
                self.set_page(page.saturating_sub(step), step, pages);
                self.last_activity = self.now;
                self.save_position();
                self.persist(false);
                return;
            }
            match self.readable_neighbour(cur_chapter, -1) {
                Some(prev) => self.goto_chapter(prev, usize::MAX),
                None => self.toast_ok("已是第一页"),
            }
            return;
        }
        if page >= last {
            // 本章还有没排到的分片：先续排下一片，别急着跳到下一章
            if self.has_more_chunk() {
                self.request_chunk(ctx);
                return;
            }
            match self.readable_neighbour(cur_chapter, 1) {
                Some(next) => self.goto_chapter(next, 0),
                None => {
                    if self.failed_chapters.is_empty() {
                        self.toast_ok("已是最后一页");
                    } else {
                        self.toast_err("后续章节内容无法排版，已到可读范围末尾");
                    }
                }
            }
            return;
        }
        self.set_page(page + step, step, pages);
        self.last_activity = self.now;
        self.save_position();
        self.persist(false);
    }

    /// 跳过排版失败的章节，找下一/上一个可读章节（避免停在原地无法继续）
    fn readable_neighbour(&self, from: usize, dir: i32) -> Option<usize> {
        let total = self.book.as_ref().map(|b| b.spine_len).unwrap_or(0);
        let mut i = from as i64 + dir as i64;
        while i >= 0 && i < total as i64 {
            if !self.failed_chapters.contains(&(i as usize)) {
                return Some(i as usize);
            }
            i += dir as i64;
        }
        None
    }

    fn goto_chapter(&mut self, chapter: usize, block: usize) {
        self.chunk_from = 0;
        self.want_chunk = false;
        self.inflight_append = false;
        let Some(book) = self.book.as_mut() else { return };
        let chapter = chapter.min(book.spine_len.saturating_sub(1));
        book.chapter = chapter;
        book.page = 0;
        self.pending_anchor = None;
        self.pending_block = Some(block);
        self.save_position();
        self.persist(false);
    }

    /// 验收辅助跳章：`EPUBRUST_CHAPTER=<n>` 在书打开后跳到第 n 章（从 0 计）。
    ///
    /// 整页图文书的还原效果只能靠截图核对，而按键驱动翻页在自动化脚本里
    /// 常因窗口焦点问题送不进去。这个开关让截图脚本能直接落到指定页，
    /// 只跳一次，跳完即失效，不影响正常阅读交互。
    fn apply_seek(&mut self, ctx: &Context) {
        static PENDING: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
        static DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if DONE.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        let target = *PENDING.get_or_init(|| {
            std::env::var("EPUBRUST_CHAPTER")
                .ok()
                .and_then(|v| v.trim().parse::<usize>().ok())
        });
        let Some(idx) = target else {
            DONE.store(true, std::sync::atomic::Ordering::Relaxed);
            return;
        };
        // 等后台把书打开、首章排版完成再跳，否则会被打开流程覆盖
        if self.book.is_none() || self.loading.is_some() || self.doc.is_none() {
            ctx.request_repaint();
            return;
        }
        DONE.store(true, std::sync::atomic::Ordering::Relaxed);
        // 不走 goto_chapter：那条路会把阅读位置写盘，验收脚本跑一次就会改掉
        // 用户真实的「上次读到哪」。这里只改内存里的当前章并丢弃旧排版。
        if let Some(b) = self.book.as_mut() {
            let last = b.spine_len.saturating_sub(1);
            b.chapter = idx.min(last);
            b.page = 0;
        }
        self.scroll_dy = 0.0;
        self.doc = None;
        self.pending_block = None;
        ctx.request_repaint();
    }

    fn save_position(&mut self) {
        let (path, chapter, page) = match &self.book {
            Some(b) => (b.path.clone(), b.chapter, b.page),
            None => return,
        };
        let block = self
            .doc
            .as_ref()
            .map(|c| c.doc.block_at_page(page))
            .unwrap_or(0);
        if self.settings.page_mode == settings::PAGE_MODE_SCROLL {
            let ph = self.page_h.max(1.0);
            self.settings
                .store_position_progress(&path, chapter, block, self.scroll_dy / ph);
        } else {
            self.settings.store_position(&path, chapter, block);
        }
    }

    fn persist(&mut self, force: bool) {
        if !force && self.now - self.last_save < 1.0 {
            return;
        }
        self.last_save = self.now;
        if let Err(e) = self.settings.save() {
            self.status = Some(e);
        }
    }

    // ---------------------------------------------------------------- 提示

    fn toast_ok(&mut self, text: impl Into<String>) {
        self.toast = Some(Toast {
            text: text.into(),
            until: self.now + 2.2,
            error: false,
        });
    }

    fn toast_err(&mut self, text: impl Into<String>) {
        self.toast = Some(Toast {
            text: text.into(),
            until: self.now + 4.5,
            error: true,
        });
    }

    // ---------------------------------------------------------------- 绘制：正文

    /// 几何诊断开关：设置环境变量 `EPUBRUST_DEBUG_GEO=1` 后，绘制层遇到非法 /
    /// 超限的盒矩形、行内图像尺寸、圆环半径时会向 stderr 打印一行 `[geo] ...`，
    /// 便于在不改变界面的前提下定位「线条变斜线」这类几何异常的真实来源。
    fn debug_geo() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("EPUBRUST_DEBUG_GEO").map(|v| v == "1").unwrap_or(false))
    }

    /// 选择命中诊断开关：`EPUBRUST_DEBUG_SEL=1` 时把每次按下 / 右键的指针坐标、
    /// 版心矩形与命中结果追加到 `%APPDATA%\EPUBRust\sel_debug.log`。
    /// GUI 子系统没有 stderr，诊断只能落盘。
    fn debug_sel() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("EPUBRUST_DEBUG_SEL").map(|v| v == "1").unwrap_or(false))
    }

    /// 单个文本片段的落墨区域（只在本片段高度内绘制）。
    ///
    /// 排版层有两条路径会在同一页产生多个 `SegKind::Text` 片段：
    /// 1) 段首行让位（`text-indent`）时首行单独成一个片段，随后满行宽继续排余下各行；
    /// 2) 跨页时同一段落被切成「本页行区间」的多个片段。
    /// 但 `egui::Galley` 一旦布局完成就无法裁剪行区间，每个片段携带的都是
    /// 「从片段起点到段落末尾」的全部剩余文本。旧绘制层直接
    /// `painter.galley(pos, galley)` 整块落墨，于是片段会把属于后续片段的行也画在
    /// 自己起点之下：与后一个片段重新排版的结果叠在同一 y 上，两套断行不同的字形
    /// 互相穿插——这就是真实截图里「同一位置上下两行文字叠印」的根因。
    /// 而 `Seg` 的 y 区间本身并不重叠，所以只用 Seg 区间做的重叠统计恒为 0，
    /// 看不到这类越界绘制。
    ///
    /// 这里按片段高度裁剪；上下各留 1.5px、左右各留 1px 仅用于抗锯齿，
    /// 不会漏出整行，也不会切掉本行字形外框。
    ///
    /// 但只按 `seg.height` 裁还不够：段首带行内头像时 `seg.height` 会被抬到
    /// 「头像高（约 33px）」，比单行行高（约 29px）高出一截，裁剪框底部会多出
    /// 约 4px，正好漏出下一行字头 —— 视觉上仍是「上一行底部压着下一行字顶」。
    /// 所以这里再用 galley 的真实行框（`PlacedRow.pos + Row.rect`）算出
    /// 「完整落在片段高度内的最后一行行底」，以它作为裁剪下沿。
    pub(crate) fn text_seg_clip(x: f32, y: f32, w: f32, h: f32, galley: &egui::text::Galley) -> egui::Rect {
        let clip_h = pagination::seg_row_bottom(galley, h);
        // 横向不能以绘制原点 `x` 当左沿：epaint 的 `halign_and_justify_row` 会把
        // 字形平移到「以 0 为基准」——Center → [-w/2, +w/2]，Right → [-w, 0]。
        // 因此居中/右对齐片段的 `galley.rect.min.x` 为负值，字形左半（居中）
        // 或整行（右对齐）都落在 `[x, x + w]` 之外。旧实现按 `x` 起算裁剪框，
        // 于是「原书样式下居中标题左侧缺字/缺半个字」——自检统计的是
        // `row.rect()` 与 `seg.align_dx` 的真实字形范围，看不到这条裁剪路径，
        // 才一直漏检。这里按 galley 的真实外框取横向范围，再各留 1px 抗锯齿余量。
        let gx0 = x + galley.rect.min.x.min(0.0);
        let gx1 = x + w.max(galley.rect.width().max(1.0));
        egui::Rect::from_min_max(
            egui::Pos2::new(gx0 - 1.0, y - 1.5),
            egui::Pos2::new(gx1 + 1.0, y + clip_h.max(1.0) + 1.5),
        )
    }

    /// 命中测试：把屏幕坐标换算成「页 / 栏 / 文本片段 / 字符下标」。
    ///
    /// 只用排版层已经算好的东西（片段坐标、galley 行框），不做二次排版，
    /// 因此不会因为字号、行距、双栏等参数变化而与实际渲染错位。
    fn hit_text(
        doc: &Doc,
        page0: usize,
        cols: usize,
        style: &TextStyle,
        col_w: f32,
        usable: Rect,
        pos: Pos2,
    ) -> Option<(usize, usize, SelPoint)> {
        for c in 0..cols {
            let idx = page0 + c;
            if idx >= doc.pages.len() {
                break;
            }
            let page = doc.pages[idx];
            let x0 = usable.left() + c as f32 * (col_w + style.column_gap);
            if pos.x < x0 - 1.0 || pos.x > x0 + col_w + 1.0 {
                continue;
            }
            let text_x = x0 + doc.margin_left;
            let mut i = page.seg_start;
            while i < doc.segs.len() {
                let seg = &doc.segs[i];
                if seg.y >= page.y1 - 0.01 {
                    break;
                }
                if let SegKind::Text { galley, .. } = &seg.kind {
                    let y = usable.top() + (seg.y - page.y0);
                    let x = text_x + seg.indent + seg.align_dx;
                    let w = galley.size().x.max(1.0);
                    // 纵向只认落在本片段可见行内的点，横向按 galley 真实外框
                    if pos.y >= y - 1.0 && pos.y <= y + seg.height + 1.0 && pos.x >= x - 1.0 && pos.x <= x + w + 1.0
                    {
                        let cur = galley.cursor_from_pos(pos - Pos2::new(x, y));
                        let ci = cur.index.0.min(galley.text().chars().count());
                        return Some((idx, c, SelPoint { seg: i, ci }));
                    }
                }
                i += 1;
            }
        }
        None
    }

    /// 计算 [from, to) 字符区间在屏幕上的高亮矩形（按行切分）。
    ///
    /// 只输出完整落在片段可见高度 `max_bottom` 内的行，避免高亮溢出到下一页。
    fn sel_row_rects(
        galley: &egui::text::Galley,
        origin: Pos2,
        from: usize,
        to: usize,
        max_bottom: f32,
    ) -> Vec<Rect> {
        let mut out: Vec<Rect> = Vec::new();
        let mut ci = 0usize;
        for pr in galley.rows.iter() {
            if pr.pos.y > max_bottom - 0.25 {
                break;
            }
            let glyphs = &pr.row.glyphs;
            let n = glyphs.len();
            let a = from.max(ci);
            let b = to.min(ci + n);
            if a < b && n > 0 {
                let g0 = &glyphs[a - ci];
                let g1 = &glyphs[b - ci - 1];
                let x0 = origin.x + g0.pos.x;
                let x1 = origin.x + g1.pos.x + g1.advance_width;
                let y0 = origin.y + pr.pos.y;
                let h = pr.row.size.y.max(g0.line_height).max(1.0);
                if x1 > x0 && x0.is_finite() && x1.is_finite() {
                    out.push(Rect::from_min_max(
                        Pos2::new(x0, y0),
                        Pos2::new(x1, y0 + h),
                    ));
                }
            }
            ci += n + 1; // +1：行尾换行符也占一个字符
        }
        out
    }

    /// 把一个片段 [from, to) 字符区间拼成纯文本（跨片段时按段落补换行）。
    fn seg_slice_text(seg: &pagination::Seg, from: usize, to: usize) -> Option<String> {
        let SegKind::Text { galley, .. } = &seg.kind else {
            return None;
        };
        let text = galley.text();
        let chars = text.chars().count();
        let from = from.min(chars);
        let to = to.min(chars);
        if to <= from {
            return None;
        }
        let bf = char_to_byte(text, from)?;
        let bt = char_to_byte(text, to).unwrap_or(text.len());
        let slice = text.get(bf..bt.min(text.len()))?;
        if slice.trim().is_empty() {
            None
        } else {
            Some(slice.to_string())
        }
    }

    /// 取选区对应的纯文本：同段落连续拼接，跨段落换行。
    fn selection_text(doc: &Doc, sel: &Selection) -> String {
        let (a, b) = sel.ordered();
        let mut out = String::new();
        let mut last_block: Option<usize> = None;
        let end_seg = b.seg.min(doc.segs.len().saturating_sub(1));
        for i in a.seg..=end_seg {
            let seg = &doc.segs[i];
            let chars = match &seg.kind {
                SegKind::Text { galley, .. } => galley.text().chars().count(),
                _ => continue,
            };
            let from = if i == a.seg { a.ci } else { 0 };
            let to = if i == b.seg { b.ci } else { chars };
            if let Some(piece) = Self::seg_slice_text(seg, from, to) {
                if let Some(prev) = last_block
                    && prev != seg.block
                    && !out.is_empty()
                {
                    out.push('\n');
                }
                out.push_str(&piece);
                last_block = Some(seg.block);
            }
        }
        out
    }

    /// 取一个片段的完整可见文字（右键未拖选时「复制这一段」用）。
    fn seg_full_text(doc: &Doc, seg_index: usize) -> Option<String> {
        let seg = doc.segs.get(seg_index)?;
        let chars = match &seg.kind {
            SegKind::Text { galley, .. } => galley.text().chars().count(),
            _ => return None,
        };
        Self::seg_slice_text(seg, 0, chars)
    }

    /// 复制选区（或退化为整段）到系统剪贴板，并给出提示。
    fn copy_selection(&mut self, doc: &Doc) -> bool {
        let mut text = String::new();
        match self.sel {
            Some(sel) if !sel.is_empty() => text = Self::selection_text(doc, &sel),
            // 只点了一下没拖：复制光标所在那一段
            Some(sel) => text = Self::seg_full_text(doc, sel.anchor.seg).unwrap_or_default(),
            None => text.clear(),
        }
        if text.trim().is_empty() {
            self.toast_err("请先在正文里按住左键拖动选中文字");
            return false;
        }
        let chars = text.chars().count();
        if crate::clipboard::set_text(&text) {
            self.toast_ok(format!("已复制 {chars} 个字"));
            true
        } else {
            self.toast_err("复制失败：系统剪贴板不可用");
            false
        }
    }

    /// 复制正文图片：按原始分辨率写入剪贴板（不受界面缩放/裁剪影响）。
    ///
    /// 解码与写剪贴板放到后台线程：100MB 级 EPUB 重新打开 + 大图解码
    /// 若放在 UI 线程会明显卡顿；结果通过 `clip_job` 回传，下一帧弹提示。
    fn copy_image(&mut self, ctx: &Context, src: &str) {
        let Some(book) = self.book.as_ref() else {
            return;
        };
        let epub_path = book.path.clone();
        let ctx2 = ctx.clone();
        let src2 = src.to_string();
        let slot: Arc<std::sync::Mutex<Option<String>>> =
            Arc::new(std::sync::Mutex::new(None));
        let slot2 = slot.clone();
        std::thread::spawn(move || {
            let msg = match crate::book::Book::open(Path::new(&epub_path)) {
                Ok(mut ep) => match ep.read_file(&src2) {
                    Some(bytes) => match image::load_from_memory(&bytes) {
                        Ok(img) => {
                            let rgba = img.to_rgba8();
                            let (w, h) = (rgba.width(), rgba.height());
                            if crate::clipboard::set_image_rgba(w, h, rgba.as_raw()) {
                                format!("已复制图片（{w}×{h}）")
                            } else {
                                "复制图片失败：系统剪贴板不可用".to_string()
                            }
                        }
                        Err(e) => format!("图片解码失败：{e}"),
                    },
                    None => "读取图片失败（文件可能已移动）".to_string(),
                },
                Err(_) => "打开 EPUB 失败（文件可能已移动）".to_string(),
            };
            if let Ok(mut guard) = slot2.lock() {
                *guard = Some(msg);
            }
            ctx2.request_repaint();
        });
        self.clip_job = Some(slot);
    }

    /// 取回后台复制任务的结果（在 `frame` 里每帧调用一次）。
    fn poll_clip_job(&mut self) {
        let Some(slot) = self.clip_job.as_ref() else {
            return;
        };
        let msg = slot.lock().ok().and_then(|mut g| g.take());
        if let Some(msg) = msg {
            self.clip_job = None;
            if msg.contains("失败") {
                self.toast_err(msg);
            } else {
                self.toast_ok(msg);
            }
        }
    }

    /// 固定版式整页绘制：整页等比缩放进当前列，再按页面坐标系逐项还原。
    ///
    /// 关键点：
    /// - 缩放取「宽、高两个比例的更小值」，整页完整可见，不裁切也不横向溢出；
    /// - 页面在列内水平居中、上下留白均分；
    /// - 先铺底色与整页插图，再画文字，文字必然压在插图上（这正是原书的样子）；
    /// - 文字不换行：固定版式里每段文字的位置都是算死的，一换行整页就错位；
    /// - 旋转角交给 `TextShape.angle`，弯曲的图注不会被摆平。
    fn draw_fixed_page(
        &self,
        ui: &egui::Ui,
        painter: &egui::Painter,
        fx: &crate::fixed::FixedPage,
        origin: Pos2,
        col_w: f32,
        col_h: f32,
    ) {
        let pw = fx.safe_width();
        let ph = fx.safe_height();
        let ratio = (col_w / pw).min(col_h / ph);
        if !ratio.is_finite() || ratio <= 0.0 {
            return;
        }
        let dw = (pw * ratio).min(col_w);
        let dh = (ph * ratio).min(col_h);
        let px = origin.x + (col_w - dw).max(0.0) * 0.5;
        let py = origin.y + (col_h - dh).max(0.0) * 0.5;
        let page = Rect::from_min_size(Pos2::new(px, py), Vec2::new(dw, dh));
        // 页面底：原书 `body` 常写灰色画布底（那是浏览器里的页面外围），
        // 真正的内容区 `PageContainer` 是白底。浅色底一律按白纸处理，
        // 只有深色底（夜读版式）才照搬，否则整本书会糊成一片灰。
        let paper = match fx.bg {
            Some(c) if (c.r() as u32 * 3 + c.g() as u32 * 5 + c.b() as u32 * 2) / 10 < 100 => c,
            _ => Color32::WHITE,
        };
        painter.rect_filled(page, egui::CornerRadius::ZERO, paper);

        for it in &fx.items {
            match it {
                crate::fixed::FixedItem::Img(img) => {
                    let r = Rect::from_min_max(
                        Pos2::new(px + img.rect.min.x * ratio, py + img.rect.min.y * ratio),
                        Pos2::new(px + img.rect.max.x * ratio, py + img.rect.max.y * ratio),
                    );
                    let r = r.intersect(page);
                    if r.width() < 0.5 || r.height() < 0.5 {
                        continue;
                    }
                    match self.book.as_ref().and_then(|b| b.images.get(&img.path)) {
                        Some(t) => {
                            painter.image(
                                t.id(),
                                r,
                                Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0)),
                                Color32::WHITE,
                            );
                        }
                        // 纹理未就绪 / 解码失败：留浅灰占位，用户能看出
                        // 「这里本该有图」，而不是面对一张白纸。
                        None => {
                            painter.rect_filled(r, egui::CornerRadius::ZERO, Color32::from_gray(226));
                        }
                    }
                }
                crate::fixed::FixedItem::Text(t) => {
                    if t.text.trim().is_empty() {
                        continue;
                    }
                    let size = (t.font_px * ratio).clamp(2.0, 400.0);
                    let mut job = egui::text::LayoutJob::default();
                    job.wrap = egui::text::TextWrapping::no_max_width();
                    job.break_on_newline = false;
                    job.append(
                        &t.text,
                        0.0,
                        egui::text::TextFormat {
                            font_id: pagination::font_id(size, t.bold, false),
                            color: t.color,
                            extra_letter_spacing: t.letter_spacing * ratio,
                            ..Default::default()
                        },
                    );
                    let galley = ui.ctx().fonts_mut(|f| f.layout_job(job));
                    let pos = Pos2::new(px + t.pos.x * ratio, py + t.pos.y * ratio);
                    if t.angle.abs() > 0.002 {
                        painter.add(egui::epaint::TextShape {
                            pos,
                            galley,
                            underline: Stroke::NONE,
                            fallback_color: Color32::PLACEHOLDER,
                            override_text_color: None,
                            opacity_factor: 1.0,
                            angle: t.angle,
                        });
                    } else {
                        painter.galley(pos, galley, Color32::PLACEHOLDER);
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// 滚动翻页方式的绘制：当前页按页内偏移整体上移，下方接续下一页顶部内容，
    /// 观感是连续滚动；分页模型、阅读位置记录与图片保护集全部沿用原实现。
    fn draw_pages_scroll(
        &mut self,
        ui: &mut egui::Ui,
        doc: Arc<Doc>,
        style: &TextStyle,
        usable: Rect,
        cols: usize,
        theme: Theme,
        col_w: f32,
        page_h: f32,
    ) {
        let Some(page) = self.book.as_ref().map(|b| b.page) else {
            return;
        };
        let pages = doc.pages.len().max(1);
        let dy = self.scroll_dy.clamp(0.0, (page_h - 1.0).max(0.0));
        let clip_old = ui.clip_rect();
        ui.set_clip_rect(usable.intersect(clip_old));
        // 本页：整体上移 dy；矩形高度保持 page_h，保证版心宽度与行距不变
        let rect_cur = Rect::from_min_max(
            Pos2::new(usable.left(), usable.top() - dy),
            Pos2::new(usable.right(), usable.bottom() - dy),
        );
        self.draw_pages(ui, doc.clone(), style, rect_cur, cols, theme, col_w);
        if dy > 0.5 {
            let next = page + cols;
            if next < pages {
                if let Some(b) = self.book.as_mut() {
                    b.page = next;
                }
                let rect_next = Rect::from_min_max(
                    Pos2::new(usable.left(), usable.top() + (page_h - dy)),
                    Pos2::new(usable.right(), usable.bottom() + (page_h - dy)),
                );
                self.draw_pages(ui, doc.clone(), style, rect_next, cols, theme, col_w);
                if let Some(b) = self.book.as_mut() {
                    b.page = page;
                }
            }
        }
        ui.set_clip_rect(clip_old);
    }

    /// 图片放大浮层：左键点击正文图片后全屏居中悬浮显示原图，
    /// 点击任意位置 / Esc 关闭。放大期间该图加入纹理保护集，不会被 LRU 淘汰。
    fn draw_image_zoom(&mut self, ctx: &Context, theme: Theme) {
        let Some(path) = self.zoom_img.clone() else {
            return;
        };
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.zoom_img = None;
            self.zoom_click_seen = false;
            return;
        }
        let clicked = ctx.input(|i| i.pointer.any_click());
        if clicked {
            if self.zoom_click_seen {
                // 打开浮层的那一次点击不算关闭
                self.zoom_click_seen = false;
            } else {
                self.zoom_img = None;
                return;
            }
        }
        let screen = ctx.viewport_rect();
        let tex = {
            let mut got = None;
            if let Some(b) = self.book.as_mut() {
                b.images.touch(std::slice::from_ref(&path));
                got = b.images.get(&path).map(|t| (t.id(), t.size_vec2()));
            }
            got
        };
        let (tex_id, size) = match tex {
            Some((id, size)) => (Some(id), size),
            None => (None, Vec2::new(360.0, 260.0)),
        };
        let avail = Vec2::new(screen.width() * 0.92, screen.height() * 0.88);
        // 小图不放大到糊，大图按屏幕缩放；至少保留原大的 1/8 以免极端比例溢出
        let scale = (avail.x / size.x.max(1.0))
            .min(avail.y / size.y.max(1.0))
            .max(0.02);
        let draw = Vec2::new(size.x * scale, size.y * scale);
        let rect = Rect::from_center_size(screen.center(), draw);
        let layer = egui::LayerId::new(
            egui::Order::Tooltip,
            egui::Id::new("epubrust_img_zoom_layer"),
        );
        let painter = ctx.layer_painter(layer);
        painter.rect_filled(
            screen,
            egui::CornerRadius::ZERO,
            Color32::from_black_alpha(180),
        );
        painter.rect_filled(rect, egui::CornerRadius::same(3), theme.panel);
        match tex_id {
            Some(id) => {
                painter.image(
                    id,
                    rect,
                    Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0)),
                    Color32::WHITE,
                );
            }
            None => {
                painter.text(
                    rect.center(),
                    Align2::CENTER_CENTER,
                    "图片正在解码，请稍候…",
                    pagination::font_id(14.0, false, false),
                    theme.fg,
                );
                // 缺纹理时给一个低频唤醒，等后台补图完成
                ctx.request_repaint_after(Duration::from_millis(200));
            }
        }
        painter.rect_stroke(
            rect,
            egui::CornerRadius::same(3),
            Stroke::new(1.0, theme.border),
            egui::StrokeKind::Inside,
        );
        painter.text(
            Pos2::new(screen.center().x, screen.bottom() - 28.0),
            Align2::CENTER_BOTTOM,
            format!(
                "{} × {} 像素 · 左键任意处或 Esc 关闭 · 右键图片可复制原图",
                size.x.round() as i64,
                size.y.round() as i64
            ),
            pagination::font_id(12.5, false, false),
            theme.muted,
        );
    }

    fn draw_pages(
        &mut self,
        ui: &mut egui::Ui,
        doc: Arc<Doc>,
        style: &TextStyle,
        usable: Rect,
        cols: usize,
        theme: Theme,
        col_w: f32,
    ) {
        let page0 = self.book.as_ref().map(|b| b.page).unwrap_or(0);
        let painter_all = ui.painter().clone();
        // 本帧命中的链接（1-based，对应 Chapter::links）
        let mut clicked: Option<usize> = None;
        let mut hovered_link = false;

        // ---------------------------------------------------------- 选择 / 复制输入
        // 一节内只读一次输入快照，避免在绘制循环里反复加锁。
        let raw_ptr = ui.ctx().input(|i| i.pointer.hover_pos());
        let pressed = ui.ctx().input(|i| i.pointer.primary_pressed());
        let down = ui.ctx().input(|i| i.pointer.primary_down());
        let secondary = ui.ctx().input(|i| i.pointer.secondary_clicked());
        // 指针落在目录窗口 / 其它浮动面板 / 版心之外时不参与正文命中
        let ptr = raw_ptr.filter(|p| {
            // 放大查看浮层打开时正文不吃点击：点击的唯一含义是「关闭浮层」
            self.zoom_img.is_none()
                && usable.expand(1.0).contains(*p)
                && !self.toc_rect.map(|r| r.contains(*p)).unwrap_or(false)
                && !wheel_in_panels(Some(*p), &self.float_rects)
        });
        let hit = ptr.and_then(|p| Self::hit_text(&doc, page0, cols, style, col_w, usable, p));
        // 选择命中诊断：EPUBRUST_DEBUG_SEL=1 时把每次点击的坐标与命中结果落盘，
        // 便于在无人值守的截图脚本里定位「点了却没选中」的坐标错配。
        if Self::debug_sel() && (pressed || secondary) {
            use std::io::Write as _;
            // 未命中时给出「离指针最近的几个文本片段」，用来判断是坐标基准错了
            // 还是指针恰好落在行间空白。
            let mut cand = String::new();
            let mut imgs = String::new();
            if let Some(p) = ptr
                && let Some(page) = doc.pages.get(page0)
            {
                let text_x = usable.left() + doc.margin_left;
                let mut best: Vec<(f32, usize, f32, f32, f32)> = Vec::new();
                let mut i = page.seg_start;
                while i < doc.segs.len() {
                    let seg = &doc.segs[i];
                    if seg.y >= page.y1 - 0.01 {
                        break;
                    }
                    if let SegKind::Image { path, size } = &seg.kind {
                        let y = usable.top() + (seg.y - page.y0);
                        let iw = if doc.col_width > 10.0 {
                            doc.col_width.min(col_w)
                        } else {
                            col_w
                        };
                        let r = Rect::from_min_size(
                            Pos2::new(text_x + (iw - size.x).max(0.0) / 2.0, y),
                            *size,
                        );
                        imgs.push_str(&format!(
                            " | img seg{i} rect=[{:.0},{:.0},{:.0},{:.0}] inside={} src={path}",
                            r.min.x,
                            r.min.y,
                            r.max.x,
                            r.max.y,
                            ptr.map(|p| r.contains(p)).unwrap_or(false)
                        ));
                    }
                    if let SegKind::Text { galley, .. } = &seg.kind {
                        let y = usable.top() + (seg.y - page.y0);
                        let x = text_x + seg.indent + seg.align_dx;
                        let w = galley.size().x.max(1.0);
                        let dy = if p.y < y {
                            y - p.y
                        } else if p.y > y + seg.height {
                            p.y - y - seg.height
                        } else {
                            0.0
                        };
                        let dx = if p.x < x {
                            x - p.x
                        } else if p.x > x + w {
                            p.x - x - w
                        } else {
                            0.0
                        };
                        best.push((dy.max(0.0) + dx.max(0.0), i, y, seg.height, w));
                    }
                    i += 1;
                }
                best.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
                for b in best.iter().take(3) {
                    cand.push_str(&format!(
                        " | seg{} d={:.1} y={:.1} h={:.1} w={:.1}",
                        b.1, b.0, b.2, b.3, b.4
                    ));
                }
                cand.push_str(&format!(
                    " | page{} y0={:.1} y1={:.1} segs={}",
                    page0,
                    page.y0,
                    page.y1,
                    doc.segs.len()
                ));
            }
            let line = format!(
                "pressed={pressed} sec={secondary} raw={:?} ptr={:?} usable={:?} cols={cols} col_w={col_w:.1} text_x={:.1} hit={:?}{cand}{imgs}\n",
                raw_ptr,
                ptr,
                usable,
                usable.left() + doc.margin_left,
                hit.map(|(p, c, s)| (p, c, s.seg, s.ci))
            );
            if let Some(dir) = crate::settings::Settings::config_path().parent() {
                let _ = std::fs::create_dir_all(dir);
                if let Ok(mut f) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(dir.join("sel_debug.log"))
                {
                    let _ = f.write_all(line.as_bytes());
                }
            }
        }
        if pressed {
            match hit {
                Some((pg, col, pt)) => {
                    self.sel = Some(Selection {
                        page: pg,
                        col,
                        anchor: pt,
                        focus: pt,
                    });
                }
                // 点正文空白：取消选择
                None if ptr.is_some() => self.sel = None,
                None => {}
            }
        } else if down
            && let Some((pg, col, pt)) = hit
            && let Some(sel) = self.sel.as_mut()
            && sel.page == pg
            && sel.col == col
        {
            // 同一栏内继续拖动：只移动焦点，锚点保持不动
            sel.focus = pt;
        }
        // 右键复制：拖选过就复制选区，否则复制光标所在整段
        if secondary
            && let Some((pg, col, pt)) = hit
        {
            let matched = self
                .sel
                .map(|s| s.page == pg && s.col == col)
                .unwrap_or(false);
            if !matched {
                self.sel = Some(Selection {
                    page: pg,
                    col,
                    anchor: pt,
                    focus: pt,
                });
            }
            self.copy_selection(&doc);
        }
        // 指针下的图片（本帧记录）：右键即复制，供用户把插图直接粘进文档
        let mut hovered_image: Option<String> = None;

        for c in 0..cols {
            let idx = page0 + c;
            if idx >= doc.pages.len() {
                break;
            }
            let page = doc.pages[idx];
            let x0 = usable.left() + c as f32 * (col_w + style.column_gap);
            let origin = Pos2::new(x0, usable.top());
            // 原书版心：`body { margin: 0 .6em }` 收窄后的正文宽度与左边界。
            // 旧版这里直接用列宽 col_w 与列左 origin.x，原书的版心内缩被完全忽略，
            // 表现就是「EPUBRust 正文贴边、右端留白与原书对不上」。
            let inner_w = if doc.col_width > 10.0 {
                doc.col_width.min(col_w)
            } else {
                col_w
            };
            let text_x = x0 + doc.margin_left;
            // 文字裁切框：仅留 1~2px 抗锯齿余量。字形水平溢出（居中标题左移）
            // 绝不靠放大裁切框掩盖，而是由 seg.indent（恒 >= 0）+ seg.align_dx
            // 保证文字落在 [列左, 列右] 内；垂直方向大字号字形外框略高于行高，
            // 上下各留一点余量避免末行描边被切。双栏时右扩不超过栏间距一半。
            let side_pad = if cols > 1 {
                (style.column_gap * 0.5 - 1.0).clamp(2.0, 6.0)
            } else {
                2.0
            };
            let clip = Rect::from_min_size(
                Pos2::new(origin.x - side_pad, origin.y - 5.0),
                Vec2::new(col_w + side_pad * 2.0, usable.height() + 12.0),
            );
            let painter = painter_all.with_clip_rect(clip);

            // ---------- 原书页面底色 ----------
            // 原书 `body { background: #f4f4f4 }` 让整页是浅灰底、正文深色字。
            // 旧版绘制层从未消费 `doc.page_bg`，始终白底黑字，这是与原书观感
            // 差距最大的一处。底色铺满整列，随后所有文字改用 `ink`（按底色深浅挑的墨色）。
            let ink = match doc.page_bg {
                Some(bg) => {
                    painter.rect_filled(
                        Rect::from_min_size(
                            Pos2::new(origin.x, usable.top()),
                            Vec2::new(col_w, usable.height()),
                        ),
                        egui::CornerRadius::ZERO,
                        bg,
                    );
                    ink_on(bg, theme.fg)
                }
                None => theme.fg,
            };

            // ---------- 固定版式整页 ----------
            // DK 这类图文书的每一页 = 一张整页插图 + 一层绝对定位文字。
            // 流式排版把两者当独立块串起来画，文字就落到图片下方、后续页也排不开。
            // 这里改走整页还原：先铺底色/插图，再按页面逻辑坐标压上文字。
            if let Some(fx) = &doc.fixed {
                // 固定版式不用双栏：整页本来就该独占一屏，硬套双栏只会让右半边
                // 空着（用户看到的「右侧整片空白」正是这个原因）。
                // 裁剪区也要从「单列」放大到「整个版心」，否则整页会被裁到一列宽。
                let gap = self.settings.column_gap;
                let full_w = (col_w * cols as f32 + gap * cols.saturating_sub(1) as f32).max(col_w);
                crate::util::fixed_log(&format!(
                    "[draw] fixed page={} items={} cols={} col={:.1}x{:.1} usable={:.0},{:.0},{:.0}x{:.0}",
                    idx,
                    fx.items.len(),
                    cols,
                    full_w,
                    usable.height(),
                    usable.min.x,
                    usable.min.y,
                    usable.width(),
                    usable.height()
                ));
                let full = painter_all.with_clip_rect(usable.expand(1.0));
                self.draw_fixed_page(ui, &full, fx, usable.left_top(), full_w, usable.height());
                continue;
            }

            // ---------- 原书装饰盒 ----------
            // 帖子外框、引用虚线框、标题下分隔线都由排版层按「块 × 页」算成矩形
            // （`Doc::boxes`，已按面积从大到小排好）。旧版从未绘制这些矩形，
            // 于是论坛风的卡片、边框、分隔线全部消失。这里先画盒再画文字，
            // 保证文字压在盒背景之上。
            for br in doc.boxes.iter().filter(|b| b.page == idx) {
                // 盒坐标是「版心内」的相对坐标：横向必须叠加 body margin 后的
                // text_x，而不是列左 origin.x。旧版传 origin.x，整个卡片框相对
                // 正文左移了一个 `body{margin:0 .6em}`，左右框线错位并被裁切，
                // 看起来就是「文字贴着框、框不居中」。
                paint_deco_box(&painter, Pos2::new(text_x, origin.y), page.y0, page.y1 - page.y0, br, ink);
            }

            let mut i = page.seg_start;
            while i < doc.segs.len() {
                let seg = &doc.segs[i];
                if seg.y >= page.y1 - 0.01 {
                    break;
                }
                let y = origin.y + (seg.y - page.y0);
                // 表格行：上下各一条极淡的横线，模拟默认表格边框
                if seg.table_row {
                    let dy = (seg.height - 1.0).max(0.0);
                    let line = Stroke::new(1.0, theme.border.linear_multiply(0.55));
                    let left = text_x + seg.indent.max(0.0);
                    let right = text_x + inner_w;
                    painter.line_segment([Pos2::new(left, y), Pos2::new(right, y)], line);
                    painter.line_segment(
                        [Pos2::new(left, y + dy), Pos2::new(right, y + dy)],
                        line,
                    );
                }
                match &seg.kind {
                    SegKind::Text { galley, marker } => {
                        // 块左边界：版心左 + 合法内边距（seg.indent 已保证 >= 0）
                        let block_x = text_x + seg.indent;
                        // 绘制原点：居中/右对齐的 galley 以 0 为基准（字形落在
                        // [-w/2, w/2] 或 [-w, 0]），必须右移 align_dx 才落在列内，
                        // 否则整行左侧会被裁掉（旧版「标题缺半个字」的真正原因）。
                        let x = block_x + seg.align_dx;
                        // 论坛楼号头像：原书把头像写成 `p > img{float:left}`，
                        // 排版层已把宽度并进首行缩进，绘制层按 Lead 记录的位置画图。
                        if let Some(ld) = &seg.lead {
                            // ---------- 行内图像几何加固 ----------
                            // 原书 `img.av{width:1.7em;height:1.7em;border-radius:50%}`。
                            // 一旦尺寸退化成图片原始像素（样式表缺失 / em 基准异常），
                            // 圆环半径就会远超视口，`circle_stroke` 只剩其中一小段弧，
                            // 落到屏幕上就是一条横贯正文的细斜线——正是「本该是一圈的
                            // 边框变成斜线」的成因。这里把尺寸夹进版心可视范围，尺寸本身
                            // 非法（NaN / 非正）时降级成零尺寸，后续绘制自然变成空操作。
                            let mut lsize = ld.size;
                            let bad = !(lsize.x.is_finite() && lsize.y.is_finite())
                                || lsize.x <= 0.5
                                || lsize.y <= 0.5;
                            if bad {
                                if Self::debug_geo() {
                                    eprintln!("[geo] lead {} 尺寸非法 {:?}", ld.path, lsize);
                                }
                                lsize = Vec2::ZERO;
                            } else if lsize.x > col_w + 1.0 || lsize.y > usable.height() * 0.9 {
                                if Self::debug_geo() {
                                    eprintln!(
                                        "[geo] lead {} 尺寸超限 {:?}（版心 {:.0}×{:.0}）",
                                        ld.path,
                                        lsize,
                                        col_w,
                                        usable.height()
                                    );
                                }
                                lsize.x = lsize.x.min(col_w);
                                lsize.y = lsize.y.min(usable.height() * 0.5);
                            }
                            let lr = Rect::from_min_size(
                                Pos2::new(text_x + ld.dx, y + ld.dy),
                                lsize,
                            );
                            // 原书 `img.av { width:1.7em; height:1.7em; border:1px solid #000000;
                            // border-radius:50% }`：头像本体是「圆形裁切 + 1px 描边」。
                            // 半径 >= 短边一半即视为圆形（CSS 里 50% 会解析成大于半边的值）。
                            let round = ld
                                .deco
                                .map(|d| d.radius_px >= lsize.x.min(lsize.y) * 0.45)
                                .unwrap_or(false);
                            let tex = self.book.as_ref().and_then(|b| b.images.get(&ld.path));
                            match tex {
                                Some(t) => {
                                    if round {
                                        painter.add(circle_texture(t.id(), lr));
                                    } else {
                                        painter.image(
                                            t.id(),
                                            lr,
                                            Rect::from_min_max(
                                                Pos2::new(0.0, 0.0),
                                                Pos2::new(1.0, 1.0),
                                            ),
                                            Color32::WHITE,
                                        );
                                    }
                                }
                                None => {
                                    // 纹理未就绪 / 解码失败时的可见占位：灰块 + 描边，
                                    // 悬停给出「头像未加载 + 文件路径」，不再留下一个
                                    // 来路不明的纯灰方块（用户无法判断是占位还是原图）。
                                    painter.rect_filled(
                                        lr,
                                        egui::CornerRadius::same(2),
                                        theme.muted.linear_multiply(0.35),
                                    );
                                    painter.rect_stroke(
                                        lr,
                                        egui::CornerRadius::same(2),
                                        Stroke::new(1.0, theme.muted),
                                        egui::StrokeKind::Inside,
                                    );
                                    let rid =
                                        egui::Id::new(("epubrust-avatar-missing", idx, i));
                                    ui.interact(lr, rid, egui::Sense::hover())
                                        .on_hover_text(format!(
                                            "头像未加载：{}（{}×{}px）",
                                            ld.path, ld.size.x, ld.size.y
                                        ));
                                }
                            }
                            // 头像描边（CSS border）：圆形走圆环，矩形走矩形描边。
                            if let Some(d) = ld.deco
                                && let Some(e) = d.b_left.or(d.b_top).or(d.b_right)
                                && e.width > 0.0
                            {
                                let stroke = Stroke::new(e.width.max(1.0), e.color.unwrap_or(theme.fg));
                                if round {
                                    let half = lr.width().min(lr.height()) * 0.5;
                                    let r = half - e.width * 0.5;
                                    // 半径必须是有限正数且不超过图形自身短边一半：
                                    // 半径异常（NaN / 负数 / 远大于图形）时 epaint 的圆
                                    // 只剩下一段长直弦，屏幕上就是一条斜线，因此直接跳过。
                                    if r.is_finite() && r >= 0.75 && r <= half + 0.5 && r <= 512.0 {
                                        painter
                                            .add(egui::Shape::circle_stroke(lr.center(), r, stroke));
                                    } else if Self::debug_geo() {
                                        eprintln!(
                                            "[geo] 圆环半径异常 r={r} half={half} 跳过描边 {}",
                                            ld.path
                                        );
                                    }
                                } else {
                                    painter.rect_stroke(
                                        lr,
                                        egui::CornerRadius::same(
                                            d.radius_px.clamp(0.0, 6.0).round() as u8,
                                        ),
                                        stroke,
                                        egui::StrokeKind::Inside,
                                    );
                                }
                            }
                        }
                        if seg.bar {
                            // 引用竖线画在块左外侧，必须夹在列内，否则缩进很小时
                            // 竖线会落到列左之外被裁掉（同属水平裁切）
                            let bx = (block_x - seg.indent * 0.45 - 3.0).max(text_x + 0.5);
                            let bar = Rect::from_min_size(
                                Pos2::new(bx, y),
                                Vec2::new(2.5, seg.height.max(4.0)),
                            );
                            painter.rect_filled(bar, egui::CornerRadius::same(1), theme.border);
                        }
                        if let Some(m) = marker {
                            let mw = style.font_size * 1.05;
                            // 符号画在块左外侧：最小夹到版心左，保证圆点/编号不被裁
                            let mx = (block_x - mw).max(text_x - 0.5);
                            painter.text(
                                Pos2::new(mx, y),
                                Align2::LEFT_TOP,
                                m,
                                pagination::font_id(style.font_size, false, false),
                                theme.muted,
                            );
                        }
                        // 只在本片段高度内落墨：galley 携带到段落末尾的全部剩余文本，
                        // 整块绘制会与后续片段叠印（详见 text_seg_clip 注释）。
                        // 选区高亮：铺在文字底下（文字仍按原色落墨，保证可读）
                        if let Some(sel) = self.sel
                            && sel.page == idx
                            && sel.col == c
                        {
                            let (a, b) = sel.ordered();
                            if i >= a.seg && i <= b.seg {
                                let chars = galley.text().chars().count();
                                let from = if i == a.seg { a.ci } else { 0 };
                                let to = if i == b.seg { b.ci.min(chars) } else { chars };
                                if to > from {
                                    let clip_h =
                                        pagination::seg_row_bottom(galley.as_ref(), seg.height);
                                    // 半透明强调色：深浅底色下都能看出选区又不遮字
                                    let hl = Color32::from_rgba_unmultiplied(
                                        theme.selection.r(),
                                        theme.selection.g(),
                                        theme.selection.b(),
                                        92,
                                    );
                                    for r in Self::sel_row_rects(
                                        galley.as_ref(),
                                        Pos2::new(x, y),
                                        from,
                                        to,
                                        clip_h,
                                    ) {
                                        painter.rect_filled(r, egui::CornerRadius::same(1), hl);
                                    }
                                }
                            }
                        }
                        let gclip = Self::text_seg_clip(x, y, galley.size().x, seg.height, galley);
                        painter
                            .with_clip_rect(gclip)
                            // 第三参数是「回退色」：传实数时 epaint 会把 galley 内所有
                            // 字形统统改写成该色，链接色、标题色、引用色全部丢失
                            // （这正是正文链接截图里只剩 #2A2A2A 黑、蓝色像素不足 700 的
                            // 根因）。传 PLACEHOLDER 表示「不做覆盖」，保留 galley 自带的
                            // 每段文字颜色（链接 = 主题 accent #1A6EBD）。
                            .galley(Pos2::new(x, y), galley.clone(), Color32::PLACEHOLDER);
                        // 链接命中：把指针位置换算成 galley 字符偏移，再转 UTF-8 字节偏移
                        if !seg.links.is_empty() {
                            let gsize = galley.size();
                            // 命中区同样夹到片段高度，避免不可见行抢走点击
                            let rect = Rect::from_min_size(
                                Pos2::new(x, y),
                                Vec2::new(gsize.x.max(1.0), seg.height.max(1.0)),
                            );
                            let rid = egui::Id::new(("epubrust-link", idx, i));
                            let resp = ui.interact(rect, rid, egui::Sense::click());
                            if resp.hovered() {
                                hovered_link = true;
                                if let Some(p) = resp.hover_pos() {
                                    let ci = galley
                                        .cursor_from_pos(p - Pos2::new(x, y))
                                        .index
                                        .0;
                                    if let Some(byte) = char_to_byte(galley.text(), ci)
                                        && seg.link_at(byte).is_some()
                                    {
                                        ui.ctx()
                                            .set_cursor_icon(egui::CursorIcon::PointingHand);
                                    }
                                }
                            }
                            if resp.clicked()
                                && let Some(p) = resp.interact_pointer_pos()
                            {
                                let ci = galley
                                    .cursor_from_pos(p - Pos2::new(x, y))
                                    .index
                                    .0;
                                if let Some(byte) = char_to_byte(galley.text(), ci)
                                    && let Some(li) = seg.link_at(byte)
                                {
                                    clicked = Some(li as usize);
                                }
                            }
                        }
                    }
                    SegKind::Image { path, size } => {
                        let rect = Rect::from_min_size(
                            Pos2::new(text_x + (inner_w - size.x).max(0.0) / 2.0, y),
                            *size,
                        );
                        // 指针停在图片上：左键放大查看、右键复制原图
                        if ptr.map(|p| rect.contains(p)).unwrap_or(false) {
                            hovered_image = Some(path.clone());
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                            if pressed && self.zoom_img.is_none() {
                                // 左键单击图片 → 打开放大浮层（正文点击不再参与选区）
                                self.zoom_img = Some(path.clone());
                                self.zoom_click_seen = true;
                                self.sel = None;
                            }
                        }
                        let tex = self.book.as_ref().and_then(|b| b.images.get(path));
                        match tex {
                            Some(t) => {
                                painter.image(
                                    t.id(),
                                    rect,
                                    Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0)),
                                    Color32::WHITE,
                                );
                            }
                            None => {
                                painter.rect_filled(
                                    rect,
                                    egui::CornerRadius::same(3),
                                    theme.selection,
                                );
                                painter.text(
                                    rect.center(),
                                    Align2::CENTER_CENTER,
                                    "图片无法显示",
                                    pagination::font_id(12.0, false, false),
                                    theme.muted,
                                );
                            }
                        }
                    }
                    SegKind::Rule => {
                        let yy = y + seg.height / 2.0;
                        painter.line_segment(
                            [
                                Pos2::new(text_x + inner_w * 0.12, yy),
                                Pos2::new(text_x + inner_w * 0.88, yy),
                            ],
                            Stroke::new(1.0, theme.border),
                        );
                    }
                }
                i += 1;
            }
        }

        // 右键点在插图上：复制原图（原分辨率，粘到 Word/微信/画图都能保持清晰）
        if secondary
            && let Some(src) = hovered_image
        {
            self.sel = None;
            self.copy_image(ui.ctx(), &src);
        }

        // 双栏时画一条极淡的分隔线
        if cols >= 2 {
            let gx = usable.left() + col_w + style.column_gap / 2.0;
            painter_all.line_segment(
                [
                    Pos2::new(gx, usable.top() + 4.0),
                    Pos2::new(gx, usable.bottom() - 4.0),
                ],
                Stroke::new(1.0, theme.border.linear_multiply(0.45)),
            );
        }

        // Ctrl+C：有选区就复制文字（搜索/样式面板输入框聚焦时不抢键）
        // 两条通道并行识别：显式修饰键 + egui 的 Event::Copy。
        // 不同输入法 / 键盘布局下有时只有其中一条能拿到，双通道可以少踩坑。
        if self.sel.is_some() && !self.show_search && !self.show_style {
            let copy_key = ui
                .ctx()
                .input(|i| i.modifiers.command && i.key_pressed(egui::Key::C));
            let copy_evt = ui
                .ctx()
                .input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Copy)));
            if copy_key || copy_evt {
                self.copy_selection(&doc);
            }
        }

        // 链接：内部锚点跳页 / 跨章节内链 / 外部地址交给系统浏览器
        if let Some(li) = clicked {
            self.follow_link(ui.ctx(), li);
        } else if hovered_link {
            // 悬停手型已在上面设置，这里仅保持重绘以更新指针形态
        }
    }

    /// 跟随一个链接：`#frag` 本章锚点、`file:<zip 路径>[#frag]` 书内跳转、其他交给浏览器
    fn follow_link(&mut self, ctx: &Context, link_idx: usize) {
        // 先在只读借用里取出全部信息，避免与后续 set_page/toast 的可变借用冲突
        let (href, cols, pages, anchor_page) = {
            let Some(cache) = self.doc.as_ref() else { return };
            let href = match cache.chapter_data.links.get(link_idx.saturating_sub(1)) {
                Some(h) => h.clone(),
                None => return,
            };
            let pages = cache.doc.pages.len().max(1);
            let cols = cache.key.cols.max(1);
            let anchor_page = href
                .strip_prefix('#')
                .and_then(|f| cache.chapter_data.anchor_block(f))
                .map(|b| cache.doc.page_of_block(b));
            (href, cols, pages, anchor_page)
        };
        if href.is_empty() {
            return;
        }
        // 0) 论坛元信息伪链接（楼层号 / 作者名 / 版块导航）：只做视觉着色，
        //    没有真实目标地址，点击时静默忽略，避免弹「不支持的链接」误报。
        if href.starts_with("meta:") {
            return;
        }
        // 1) 本章锚点
        if let Some(frag) = href.strip_prefix('#') {
            match anchor_page {
                Some(page) => {
                    self.set_page(page, cols, pages);
                    self.save_position();
                    self.toast_ok(format!("已跳到 #{frag}"));
                }
                None => self.toast_err(format!("本章未找到锚点 #{frag}")),
            }
            return;
        }
        // 2) 书内其他章节（html 已把相对路径解析成 file:<zip 内绝对路径>[#frag]）
        if let Some(rest) = href.strip_prefix("file:") {
            let (path, frag) = match rest.find('#') {
                Some(i) => (&rest[..i], Some(rest[i + 1..].to_string())),
                None => (rest, None),
            };
            let target = self
                .book
                .as_ref()
                .and_then(|b| b.spine.iter().position(|p| p == path));
            match target {
                Some(i) => {
                    self.pending_anchor = frag.filter(|f| !f.is_empty());
                    self.goto_chapter(i, 0);
                }
                None => self.toast_err(format!("书内链接目标不存在：{path}")),
            }
            return;
        }
        // 3) 外部链接
        if href.starts_with("http://")
            || href.starts_with("https://")
            || href.starts_with("mailto:")
            || href.starts_with("tel:")
            || href.starts_with("ftp://")
        {
            ctx.open_url(egui::OpenUrl::new_tab(&href));
            self.toast_ok(format!("已在浏览器打开：{href}"));
            return;
        }
        self.toast_err(format!("不支持的链接：{href}"));
    }

    // ---------------------------------------------------------------- 绘制：浮层

    fn draw_progress_line(&self, ui: &egui::Ui, theme: Theme, full: Rect) {
        let Some(pct) = self.progress() else { return };
        let h = 2.0;
        let bg = Rect::from_min_max(
            Pos2::new(full.left(), full.bottom() - h),
            Pos2::new(full.right(), full.bottom()),
        );
        ui.painter()
            .rect_filled(bg, 0.0, theme.border.linear_multiply(0.35));
        let fg = Rect::from_min_max(
            Pos2::new(full.left(), full.bottom() - h),
            Pos2::new(full.left() + full.width() * pct, full.bottom()),
        );
        ui.painter().rect_filled(fg, 0.0, theme.accent);
    }

    fn progress(&self) -> Option<f32> {
        let book = self.book.as_ref()?;
        let total_ch = book.spine_len.max(1);
        let pages = self.doc.as_ref().map(|c| c.doc.pages.len()).unwrap_or(1);
        let in_chapter = ((book.page + 1) as f32 / pages.max(1) as f32).min(1.0);
        let p = (book.chapter as f32 + in_chapter) / total_ch as f32;
        Some(p.clamp(0.0, 1.0))
    }

    fn draw_toolbar(&mut self, ctx: &Context, theme: Theme, now: f64) {
        let _ = now;
        let ptr = ctx.input(|i| i.pointer.hover_pos());
        // 左上角菜单栏：鼠标靠近时才显示（判定见 `toolbar_visible`）。
        let visible = toolbar_visible(
            self.book.is_some(),
            self.settings.immersive,
            self.settings.auto_hide_bar,
            ptr,
            self.toolbar_rect,
            self.show_help || self.show_search || self.show_settings,
        );
        if !visible {
            self.toolbar_rect = None;
            return;
        }
        let mut cmds: Vec<Action> = Vec::new();
        let theme_name = theme.name;
        let col_label = if self.settings.columns >= 2 {
            "双栏"
        } else {
            "单栏"
        };
        let font_size = self.settings.font_size;
        let shown = egui::Area::new(egui::Id::unique("epubrust_toolbar"))
            .anchor(Align2::LEFT_TOP, Vec2::new(8.0, 5.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(theme.panel)
                    .stroke(Stroke::new(1.0, theme.border))
                    .corner_radius(egui::CornerRadius::same(6))
                    .inner_margin(egui::Margin::symmetric(6, 3))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            if ui.button("打开").on_hover_text("Ctrl+O").clicked() {
                                cmds.push(Action::Open);
                            }
                            if ui.button("目录").on_hover_text("Ctrl+T").clicked() {
                                cmds.push(Action::ToggleToc);
                            }
                            if ui
                                .button(col_label)
                                .on_hover_text("Ctrl+D 单栏 / 双栏")
                                .clicked()
                            {
                                cmds.push(Action::ToggleColumns);
                            }
                            if ui
                                .button(format!("主题·{theme_name}"))
                                .on_hover_text("Ctrl+G 循环，Ctrl+1…5 直选")
                                .clicked()
                            {
                                cmds.push(Action::NextTheme);
                            }
                            if ui.button("A-").on_hover_text("-").clicked() {
                                cmds.push(Action::FontDec);
                            }
                            ui.label(format!("{font_size:.0}"))
                                .on_hover_text("当前字号");
                            if ui.button("A+").on_hover_text("=").clicked() {
                                cmds.push(Action::FontInc);
                            }
                            if ui.button("搜索").on_hover_text("Ctrl+F").clicked() {
                                cmds.push(Action::Search);
                            }
                            if ui.button("最近").on_hover_text("Ctrl+Shift+O").clicked() {
                                cmds.push(Action::Recent);
                            }
                            if ui.button("设置").on_hover_text("Ctrl+,").clicked() {
                                cmds.push(Action::Settings);
                            }
                            if ui.button("更新").on_hover_text("立即检查在线更新").clicked() {
                                cmds.push(Action::CheckUpdate);
                            }
                            if ui.button("帮助").on_hover_text("F1").clicked() {
                                cmds.push(Action::Help);
                            }
                            if ui.button("全屏").on_hover_text("F11").clicked() {
                                cmds.push(Action::ToggleFullscreen);
                            }
                        });
                    });
            });
        // 记下本帧工具栏矩形：下一帧的「靠近」判定与滚轮隔离都以它为准
        self.toolbar_rect = Some(shown.response.rect);
        self.float_rects.push(shown.response.rect);
        for c in cmds {
            self.apply_action(ctx, c);
        }
    }

    /// 底部信息栏：按 `settings.status_items` 位掩码拼内容，平铺在最下一行。
    ///
    /// - 默认关闭（`status_bar=false`），什么都不画；开启后常驻显示，
    ///   不再按空闲计时隐藏（是否显示完全由设置决定）。
    /// - 内容放不下一行时 egui 的 label 会在可用宽度内自动折行，锚点在左下，
    ///   折出的第二行向上生长，视觉上就是「从下面一行折到下面第 2 行」。
    fn draw_status(&self, ctx: &Context, theme: Theme, now: f64) {
        let _ = now;
        let Some(book) = self.book.as_ref() else { return };
        if !self.settings.status_bar
            || self.settings.status_items == 0
            || self.settings.immersive
        {
            return;
        }
        let items = self.settings.status_items;
        let pages = self.doc.as_ref().map(|c| c.doc.pages.len()).unwrap_or(1);
        let cols = self.doc.as_ref().map(|c| c.key.cols).unwrap_or(1);
        let page = book.page;
        let mut parts: Vec<String> = Vec::new();
        if items & settings::STATUS_PAGE != 0 {
            parts.push(if cols >= 2 && page + 1 < pages {
                format!("第 {}-{} / {pages} 页", page + 1, page + cols)
            } else {
                format!("第 {} / {pages} 页", page + 1)
            });
        }
        if items & settings::STATUS_PCT != 0 {
            parts.push(format!(
                "{:.1}%",
                self.progress().unwrap_or(0.0) * 100.0
            ));
        }
        if items & settings::STATUS_CHAPTER != 0 {
            let no = format!("第 {}/{} 章", book.chapter + 1, book.spine_len);
            let title = book
                .flat_toc
                .iter()
                .find(|e| e.spine == Some(book.chapter))
                .map(|e| e.title.trim().to_string())
                .filter(|t| !t.is_empty());
            parts.push(match title {
                Some(t) => format!("{no} · {t}"),
                None => no,
            });
        }
        if items & settings::STATUS_TITLE != 0 {
            parts.push(book.title.clone());
        }
        if parts.is_empty() {
            return;
        }
        let text = parts.join("  ·  ");
        egui::Area::new(egui::Id::unique("epubrust_status"))
            .anchor(Align2::LEFT_BOTTOM, Vec2::new(12.0, -3.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                ui.label(egui::RichText::new(text).color(theme.muted).size(12.0));
            });
    }

    fn draw_toc(&mut self, ctx: &Context, theme: Theme) {
        if !self.book.as_ref().map(|b| b.toc_open).unwrap_or(false) {
            // 目录关闭时清掉上一帧记录的矩形，否则滚轮会被一个已经不存在的窗口继续拦截
            self.toc_rect = None;
            return;
        }
        let Some(book) = self.book.as_ref() else { return };
        let entries: Vec<(usize, String, Option<usize>, Option<String>)> = book
            .flat_toc
            .iter()
            .map(|e| (e.level, e.title.clone(), e.spine, e.anchor.clone()))
            .collect();
        let current = book.chapter;
        let cover = book.cover.clone();
        let title = book.title.clone();
        let author = if book.author.trim().is_empty() {
            "未知作者".to_string()
        } else {
            book.author.clone()
        };
        let mut open = true;
        let mut jump: Option<(usize, Option<String>)> = None;
        let shown = egui::Window::new("目录")
            .open(&mut open)
            .default_width(292.0)
            .default_pos(Pos2::new(20.0, 52.0))
            .collapsible(false)
            .resizable(true)
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(theme.panel)
                    .inner_margin(egui::Margin::same(8))
                    .show(ui, |ui| {
                        if let Some(t) = &cover {
                            let size = t.resolution_vec2();
                            let scale = (150.0 / size.x.max(1.0)).min(1.0);
                            ui.add(
                                egui::Image::new((t.id(), size * scale))
                                    .fit_to_exact_size(size * scale),
                            );
                            ui.add_space(4.0);
                        }
                        ui.label(
                            egui::RichText::new(&title)
                                .color(theme.heading)
                                .size(15.0)
                                .strong(),
                        );
                        ui.label(egui::RichText::new(&author).color(theme.muted).size(12.0));
                        ui.separator();
                        egui::ScrollArea::vertical()
                            .auto_shrink([false, false])
                            .max_height(520.0)
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing.y = 1.0;
                                for (level, name, spine, anchor) in &entries {
                                    ui.horizontal(|ui| {
                                        ui.add_space(*level as f32 * 11.0);
                                        // 同章内不同锚点的条目（单文件合集书）也要能区分当前读数：
                                        // 当前位置的章节一致即高亮，具体到没到某个锚点不再细分
                                        let selected = *spine == Some(current);
                                        let label = egui::RichText::new(name)
                                            .size(13.5)
                                            .color(if selected {
                                                theme.accent
                                            } else {
                                                theme.fg
                                            });
                                        if ui.selectable_label(selected, label).clicked() {
                                            if let Some(s) = spine {
                                                jump = Some((*s, anchor.clone()));
                                            }
                                        }
                                    });
                                }
                            });
                    });
            });
        // 记下窗口矩形（含标题栏），供下一帧的滚轮处理判断指针是否在目录内
        self.toc_rect = shown.as_ref().map(|r| r.response.rect);
        if let Some((ch, anchor)) = jump {
            // 目录条目带锚点时按锚点精确定位（单文件合集 EPUB 全靠这一步）
            self.pending_anchor = anchor.filter(|a| !a.is_empty());
            self.goto_chapter(ch, 0);
        }
        if !open {
            if let Some(b) = self.book.as_mut() {
                b.toc_open = false;
            }
            self.toc_rect = None;
        }
    }

    fn draw_search(&mut self, ctx: &Context, theme: Theme) {
        if !self.show_search {
            return;
        }
        let mut close = false;
        let mut do_search = false;
        let mut need_focus = self.focus_search;
        let msg = self.search_msg.clone().unwrap_or_default();
        let shown = egui::Area::new(egui::Id::unique("epubrust_search"))
            .anchor(Align2::CENTER_TOP, Vec2::new(0.0, TOP_BAR_H + 8.0))
            .order(egui::Order::Tooltip)
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(theme.panel)
                    .stroke(Stroke::new(1.0, theme.border))
                    .corner_radius(egui::CornerRadius::same(6))
                    .inner_margin(egui::Margin::symmetric(8, 5))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("本章搜索").color(theme.muted));
                            let resp = ui.add(
                                egui::TextEdit::singleline(&mut self.search_query)
                                    .desired_width(220.0)
                                    .hint_text("输入关键字后回车"),
                            );
                            if need_focus {
                                resp.request_focus();
                                need_focus = false;
                            }
                            if resp.lost_focus()
                                && ui.input(|i| i.key_pressed(egui::Key::Enter))
                            {
                                do_search = true;
                            }
                            if ui.button("查找").clicked() {
                                do_search = true;
                            }
                            if ui.button("关闭").clicked() {
                                close = true;
                            }
                            if !msg.is_empty() {
                                ui.label(egui::RichText::new(&msg).color(theme.accent).size(12.0));
                            }
                        });
                    });
            });
        self.focus_search = false;
        self.float_rects.push(shown.response.rect);
        if do_search {
            self.search_next();
        }
        if close {
            self.show_search = false;
        }
    }

    fn search_next(&mut self) {
        let query = self.search_query.trim().to_lowercase();
        if query.is_empty() {
            self.search_msg = Some("请输入关键字".into());
            return;
        }
        let Some(cache) = &self.doc else {
            self.search_msg = Some("请先打开书籍".into());
            return;
        };
        let blocks = &cache.chapter_data.blocks;
        if blocks.is_empty() {
            self.search_msg = Some("本章无可搜索文本".into());
            return;
        }
        let start = cache.doc.block_at_page(self.book.as_ref().map(|b| b.page).unwrap_or(0));
        let n = blocks.len();
        for k in 0..n {
            let i = (start + k) % n;
            if blocks[i].plain_text().to_lowercase().contains(&query) {
                let page = cache.doc.page_of_block(i);
                let cols = cache.key.cols;
                let pages = cache.doc.pages.len().max(1);
                self.set_page(page, cols, pages);
                self.save_position();
                self.search_msg = Some(format!("命中第 {}/{} 段", i + 1, n));
                return;
            }
        }
        self.search_msg = Some("本章未找到匹配内容".into());
    }

    /// 记录当前位置并作废排版缓存：重排后仍回到同一段。
    ///
    /// 字号 / 行距 / 页边距 / 栏数 / 翻页方式变化都会触发重排，若不先把当前位置
    /// 转成 block 记住，重排完页码会归零，读者就被扔回章首。
    fn reflow_keep_position(&mut self) {
        let blk = match (self.doc.as_ref(), self.book.as_ref()) {
            (Some(cd), Some(b)) => Some(cd.doc.block_at_page(b.page)),
            _ => None,
        };
        if let Some(b) = blk {
            self.pending_block = Some(b);
        }
        self.doc = None;
        self.inflight = None;
        self.pending_anchor = None;
        self.scroll_dy = 0.0;
        self.pending_progress = 0.0;
    }

    /// 在线更新：到点自动检查、收取后台结果。
    ///
    /// 自动检查只在「开启自动更新 + 距上次检查超过 24 小时 + 本次运行尚未检查过」时触发，
    /// 且只弹提示不自动下载替换 —— 静默替换正在运行的 exe 会被杀软误报，也会因文件占用失败。
    fn tick_update(&mut self, ctx: &Context) {
        let t = ctx.input(|i| i.time);
        if self.settings.auto_update
            && !self.update.busy()
            && self.update.should_auto_check(t, self.settings.last_update_check)
        {
            self.update.start();
            self.settings.last_update_check = crate::update::now_unix();
            self.persist(false);
        }
        if self.update.poll() {
            match self.update.phase.clone() {
                update::Phase::Newer(r) => self.toast_ok(format!(
                    "发现新版本 {}（当前 {}）",
                    r.tag,
                    update::current_version()
                )),
                update::Phase::Latest(tag) => {
                    if self.show_settings {
                        self.toast_ok(format!("已是最新版本（{tag}）"));
                    }
                }
                update::Phase::Failed(e) => {
                    if self.show_settings {
                        self.toast_err(e);
                    }
                }
                _ => {}
            }
        }
        if self.update.busy() {
            ctx.request_repaint_after(std::time::Duration::from_millis(250));
        }
    }

    /// 右下角「有新版本」提示条（自动检查发现新版本时出现，可一键查看或忽略）
    fn draw_update(&mut self, ctx: &Context, theme: Theme) {
        let update::Phase::Newer(rel) = self.update.phase.clone() else {
            return;
        };
        let mut dismiss = false;
        let mut go = false;
        let shown = egui::Area::new(egui::Id::new("epubrust_update_notice"))
            .anchor(Align2::RIGHT_BOTTOM, Vec2::new(-14.0, -34.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(theme.panel)
                    .stroke(Stroke::new(1.0, theme.border))
                    .corner_radius(egui::CornerRadius::same(6))
                    .inner_margin(egui::Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(format!(
                                    "有新版本 {}（当前 {}）",
                                    rel.tag,
                                    update::current_version()
                                ))
                                .color(theme.heading)
                                .size(12.5),
                            );
                            if ui.button("查看").clicked() {
                                go = true;
                            }
                            if ui.button("忽略").clicked() {
                                dismiss = true;
                            }
                        });
                    });
            });
        self.float_rects.push(shown.response.rect);
        if go {
            self.show_settings = true;
            if let Err(e) = open_url(&rel.url) {
                self.toast_err(e);
            }
        }
        if dismiss {
            self.update.phase = update::Phase::Idle;
        }
    }

    /// 设置窗口：翻页方式 / 默认 CSS / 样式微调入口 / 菜单栏自动隐藏 / 在线更新 / 文件关联。
    ///
    /// 窗口内所有控件只改本地副本，关闭窗口后再统一比对落地：这样一次拖动滑块
    /// 只在松开（或值真正变化）后重排一次，不会边拖边重排把界面拖卡。
    fn draw_settings(&mut self, ctx: &Context, theme: Theme) {
        if !self.show_settings {
            return;
        }
        let mut open = true;
        let mut page_mode = self.settings.page_mode;
        let mut auto_hide = self.settings.auto_hide_bar;
        let mut status_bar = self.settings.status_bar;
        let mut status_items = self.settings.status_items;
        let mut auto_update = self.settings.auto_update;
        let mut lanzou = self.settings.lanzou_url.clone();
        let mut cfg = self.settings.style.clone();
        let mut font_size = self.settings.font_size;
        let mut font_family = self.settings.font_family.clone();
        let mut line_spacing = self.settings.line_spacing;
        let mut margin = self.settings.margin;
        let mut gap = self.settings.column_gap;
        let phase = self.update.phase.clone();
        let busy = self.update.busy();
        let assoc_status = self.assoc_status;
        let cur_ver = update::current_version().to_string();
        let mut do_check = false;
        let mut copy_code = false;
        let mut assoc_set: Option<String> = None;
        let mut assoc_clear: Option<String> = None;
        let mut open_style = false;
        let mut reset_all = false;
        let mut url: Option<String> = None;

        let muted = |t: &str| {
            egui::RichText::new(t.to_string())
                .color(theme.muted)
                .size(11.5)
        };
        let head = |t: &str| {
            egui::RichText::new(t.to_string())
                .color(theme.heading)
                .size(13.0)
                .strong()
        };
        let status_text = match &phase {
            update::Phase::Idle => format!("当前版本 {cur_ver}（本次运行尚未检查）"),
            update::Phase::Checking => format!("当前版本 {cur_ver}，正在检查…"),
            update::Phase::Latest(tag) => format!("当前版本 {cur_ver}，已是最新（远端 {tag}）"),
            update::Phase::Newer(r) => format!("当前版本 {cur_ver} → 可更新到 {}", r.tag),
            update::Phase::Failed(e) => format!("检查失败：{e}"),
        };
        let newer_url = match &phase {
            update::Phase::Newer(r) => Some(r.url.clone()),
            _ => None,
        };

        let shown = egui::Window::new(format!("设置 — 版本 {cur_ver}"))
            .open(&mut open)
            .default_width(520.0)
            .default_pos(Pos2::new(330.0, 70.0))
            .collapsible(false)
            .resizable(true)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("epubrust_settings_scroll")
                    .max_height(560.0)
                    .show(ui, |ui| {
                        // -------------------------------------------------- 阅读
                        ui.label(head("阅读与界面"));
                        ui.horizontal(|ui| {
                            ui.label("翻页方式");
                            ui.radio_value(
                                &mut page_mode,
                                settings::PAGE_MODE_PAGED,
                                "整屏翻页（默认）",
                            );
                            ui.radio_value(
                                &mut page_mode,
                                settings::PAGE_MODE_SCROLL,
                                "滚动翻页",
                            );
                        });
                        ui.label(muted(
                            "整屏翻页：滚轮 / 方向键一次翻一整屏；滚动翻页：连续纵向滚动，自动单栏。",
                        ));
                        ui.checkbox(
                            &mut auto_hide,
                            "菜单栏自动隐藏（默认开启，鼠标移到左上角或 Ctrl+H 唤出）",
                        );
                        // ------------------------------------------------ 底部信息栏
                        ui.checkbox(
                            &mut status_bar,
                            "显示底部信息栏（默认关闭：页码 / 全书比例 / 书名 / 章节）",
                        );
                        if status_bar {
                            let mut b_page = status_items & settings::STATUS_PAGE != 0;
                            let mut b_pct = status_items & settings::STATUS_PCT != 0;
                            let mut b_title = status_items & settings::STATUS_TITLE != 0;
                            let mut b_chap = status_items & settings::STATUS_CHAPTER != 0;
                            ui.horizontal(|ui| {
                                ui.label("显示内容");
                                ui.checkbox(&mut b_page, "页码");
                                ui.checkbox(&mut b_pct, "全书比例");
                                ui.checkbox(&mut b_title, "书名");
                                ui.checkbox(&mut b_chap, "章节");
                            });
                            status_items = (b_page as u8)
                                | ((b_pct as u8) << 1)
                                | ((b_title as u8) << 2)
                                | ((b_chap as u8) << 3);
                            ui.label(muted(
                                "信息平铺在最下一行，放不下时自动折到第二行；全不勾选则只留空行高。",
                            ));
                        }
                        ui.horizontal(|ui| {
                            ui.label("正文字体");
                            egui::ComboBox::from_id_salt("epubrust_font_family")
                                .selected_text(fonts::font_label(&font_family))
                                .width(210.0)
                                .show_ui(ui, |ui| {
                                    for c in fonts::FONT_CHOICES {
                                        ui.selectable_value(
                                            &mut font_family,
                                            c.key.to_string(),
                                            c.label,
                                        );
                                    }
                                });
                        });
                        ui.label(muted("字体对所有书生效；切换后立即重排。缺字会自动回退。"));
                        ui.add(
                            egui::Slider::new(&mut font_size, 10.0..=60.0)
                                .text("字号")
                                .fixed_decimals(0),
                        );
                        ui.add(
                            egui::Slider::new(&mut line_spacing, 1.0..=3.0)
                                .text("行距")
                                .fixed_decimals(2),
                        );
                        ui.add(
                            egui::Slider::new(&mut margin, 8.0..=200.0)
                                .text("页边距")
                                .fixed_decimals(0),
                        );
                        ui.add(
                            egui::Slider::new(&mut gap, 0.0..=120.0)
                                .text("栏间距")
                                .fixed_decimals(0),
                        );
                        ui.add_space(4.0);
                        ui.separator();

                        // -------------------------------------------------- 样式
                        ui.label(head("样式"));
                        ui.horizontal(|ui| {
                            ui.label("默认使用 CSS");
                            egui::ComboBox::from_id_salt("epubrust_default_css")
                                .selected_text(cfg.mode_enum().label())
                                .show_ui(ui, |ui| {
                                    for m in Mode::all() {
                                        ui.selectable_value(&mut cfg.mode, m as usize, m.label());
                                    }
                                });
                        });
                        ui.label(muted(cfg.mode_enum().desc()));
                        ui.checkbox(&mut cfg.embedded_css, "使用书籍自带 CSS（选择「原书样式」时生效）");
                        ui.checkbox(&mut cfg.embedded_fonts, "使用书籍内嵌字体");
                        ui.horizontal(|ui| {
                            if ui.button("样式微调（KOReader 式）").clicked() {
                                open_style = true;
                            }
                            ui.label(muted("字号系数 / 段间距 / 缩进 / 对齐 / 自定义 CSS"));
                        });
                        ui.add_space(4.0);
                        ui.separator();

                        // -------------------------------------------------- 更新
                        ui.label(head("在线更新"));
                        ui.checkbox(&mut auto_update, "自动检查更新（默认开启，启动后每 24 小时最多一次）");
                        ui.horizontal(|ui| {
                            if ui
                                .add_enabled(!busy, egui::Button::new("检查更新"))
                                .clicked()
                            {
                                do_check = true;
                            }
                            ui.label(muted(&status_text));
                        });
                        ui.horizontal(|ui| {
                            if ui.button("GitHub 仓库").clicked() {
                                url = Some(update::GITHUB_RELEASES.to_string());
                            }
                            if ui.button("最新版本下载页").clicked() {
                                url = Some(newer_url.clone().unwrap_or_else(|| {
                                    update::GITHUB_LATEST.to_string()
                                }));
                            }
                            if ui
                                .add_enabled(
                                    !lanzou.trim().is_empty(),
                                    egui::Button::new("蓝奏云下载页"),
                                )
                                .clicked()
                            {
                                url = Some(lanzou.trim().to_string());
                            }
                        });
                        ui.horizontal(|ui| {
                            ui.label("蓝奏云地址");
                            ui.add(
                                egui::TextEdit::singleline(&mut lanzou)
                                    .desired_width(300.0)
                                    .hint_text("https://xxx.lanzou…（留空则隐藏按钮）"),
                            );
                            if ui
                                .small_button("复制提取码")
                                .on_hover_text(format!("提取码 {}", settings::LANZOU_CODE))
                                .clicked()
                            {
                                copy_code = crate::clipboard::set_text(settings::LANZOU_CODE);
                            }
                        });
                        ui.label(muted(&format!(
                            "蓝奏云提取码：{}（打开分享页后按提示填入；下载不限速，内容与 GitHub 发布页一致）",
                            settings::LANZOU_CODE
                        )));
                        ui.label(muted(
                            "自动更新 = 自动检查并提示新版本，不会静默替换正在运行的程序；更新包请从上面的下载页获取。",
                        ));
                        ui.add_space(4.0);
                        ui.separator();

                        // -------------------------------------------------- 文件关联
                        ui.label(head("文件关联（设为默认打开程序）"));
                        ui.label(muted(
                            "点击「设为默认」一次即可接管：程序会自行写入当前用户注册表并登记系统默认程序（UserChoice 含签名），不弹任何对话框、不需要管理员。双击文件即用 Epub Reader 打开。",
                        ));
                        for (i, ext) in crate::assoc::EXTS.iter().enumerate() {
                            ui.horizontal(|ui| {
                                let st = assoc_status[i];
                                ui.label(if st {
                                    format!(".{ext}：已设为默认")
                                } else {
                                    format!(".{ext}：未接管")
                                });
                                if ui.button("设为默认").clicked() {
                                    assoc_set = Some((*ext).to_string());
                                }
                                if ui.add_enabled(st, egui::Button::new("移除")).clicked() {
                                    assoc_clear = Some((*ext).to_string());
                                }
                            });
                        }
                        ui.add_space(6.0);
                        ui.separator();
                        ui.horizontal(|ui| {
                            if ui.button("恢复默认设置").clicked() {
                                reset_all = true;
                            }
                            ui.label(muted("保留书架、每本书的阅读位置与蓝奏云地址"));
                        });
                    });
            });
        if let Some(r) = shown {
            self.float_rects.push(r.response.rect);
        }
        if !open {
            self.show_settings = false;
        }
        if copy_code {
            self.toast_ok(format!("已复制蓝奏云提取码 {}", settings::LANZOU_CODE));
        }
        if open_style {
            self.show_style = true;
        }

        // ---------------------------------------------------------------- 落地
        cfg.sanitize();
        let old_style = self.settings.style.clone();
        let style_changed = cfg != old_style;
        let family_changed = font_family != self.settings.font_family;
        let fonts_changed = cfg.embedded_fonts != old_style.embedded_fonts || family_changed;
        let layout_changed = page_mode != self.settings.page_mode
            || (font_size - self.settings.font_size).abs() > 0.001
            || (line_spacing - self.settings.line_spacing).abs() > 0.001
            || (margin - self.settings.margin).abs() > 0.001
            || (gap - self.settings.column_gap).abs() > 0.001;

        if reset_all {
            let keep_recent = std::mem::take(&mut self.settings.recent);
            let keep_positions = std::mem::take(&mut self.settings.positions);
            let keep_last = self.settings.last_book.clone();
            let keep_window = self.settings.window;
            let keep_lanzou = self.settings.lanzou_url.clone();
            self.settings = Settings::default();
            self.settings.recent = keep_recent;
            self.settings.positions = keep_positions;
            self.settings.last_book = keep_last;
            self.settings.window = keep_window;
            self.settings.lanzou_url = keep_lanzou.clone();
            self.update.lanzou = keep_lanzou;
            self.reflow_keep_position();
            self.install_fonts(ctx);
            self.persist(true);
            self.toast_ok("已恢复默认设置（书架与阅读位置保留）");
            return;
        }

        self.settings.auto_hide_bar = auto_hide;
        self.settings.auto_update = auto_update;
        // 底部信息栏：开关或内容变化只影响最下一行是否预留高度，
        // 预留变化会让 ensure_doc 拿到新的版式键自动重排，无需手动 reflow。
        let status_changed = status_bar != self.settings.status_bar
            || status_items != self.settings.status_items;
        self.settings.status_bar = status_bar;
        self.settings.status_items = status_items;
        if status_changed {
            self.persist(false);
        }
        if lanzou.trim() != self.settings.lanzou_url {
            self.settings.lanzou_url = lanzou.trim().to_string();
            self.update.lanzou = self.settings.lanzou_url.clone();
            self.persist(true);
        }
        // 字体必须先落盘再安装，否则 install_fonts 读到的还是旧字体。
        self.settings.page_mode = page_mode;
        self.settings.font_size = font_size;
        self.settings.font_family = font_family;
        self.settings.line_spacing = line_spacing;
        self.settings.margin = margin;
        self.settings.column_gap = gap;
        if fonts_changed {
            self.install_fonts(ctx);
        }
        if layout_changed || style_changed || fonts_changed {
            self.reflow_keep_position();
        }
        if style_changed {
            self.settings.style = cfg;
            self.after_style_change(ctx, false);
        } else if layout_changed || fonts_changed {
            self.persist(false);
        }

        if do_check {
            if !self.update.busy() {
                self.update.start();
                self.settings.last_update_check = crate::update::now_unix();
                self.persist(false);
            }
        }
        if let Some(ext) = assoc_set {
            // 一次点击完成接管：写 ProgID/映射 → 自己写 UserChoice（含签名）→ 刷新资源管理器。
            // 只有 UserChoice 写不进去（安全软件拦截等）时才回退到系统「打开方式」对话框。
            match crate::assoc::set_default_handler(&ext) {
                Ok(_) => {
                    let claimed = crate::assoc::normalize_ext(&ext).and_then(|e| {
                        crate::userchoice::claim(&e, &crate::assoc::progid(&e))
                            .map(|()| e)
                    });
                    match claimed {
                        Ok(e) => self.toast_ok(format!(
                            "已将 Epub Reader 设为 .{e} 的默认打开程序，双击文件即用本程序打开。"
                        )),
                        Err(e) => {
                            self.toast_err(format!("系统默认程序登记失败：{e}"));
                            // 回退：弹系统「打开方式」对话框，由用户手动确认一次
                            let sample = self
                                .book
                                .as_ref()
                                .map(|b| std::path::PathBuf::from(b.path.clone()))
                                .filter(|p| {
                                    p.extension()
                                        .is_some_and(|x| x.eq_ignore_ascii_case(&ext))
                                        && p.exists()
                                });
                            if let Err(err) =
                                crate::assoc::open_system_dialog(&ext, sample.as_deref())
                            {
                                self.toast_err(format!("{err}"));
                            }
                        }
                    }
                    self.assoc_status = crate::assoc::EXTS.map(crate::assoc::is_default_handler);
                }
                Err(e) => self.toast_err(format!("设置 .{ext} 默认打开程序失败：{e}")),
            }
        }
        if let Some(ext) = assoc_clear {
            match crate::assoc::clear_default_handler(&ext) {
                Ok(msg) => {
                    self.toast_ok(msg);
                    self.assoc_status = crate::assoc::EXTS.map(crate::assoc::is_default_handler);
                }
                Err(e) => self.toast_err(format!("移除 .{ext} 关联失败：{e}")),
            }
        }
        if let Some(u) = url
            && let Err(e) = open_url(&u)
        {
            self.toast_err(e);
        }
    }

    fn draw_style(&mut self, ctx: &Context, theme: Theme) {
        if !self.show_style {
            return;
        }
        let mut cfg = self.settings.style.clone();
        let mut open = true;
        let mut reset = false;
        // 书籍样式资源统计（用于让用户知道“原书样式”是否真的存在）
        let (css_files, css_bytes, faces, bad_faces) = match self.book.as_ref() {
            Some(b) => (b.css_files, b.css_bytes, b.faces.len(), b.bad_faces),
            None => (0, 0, 0, 0),
        };
        let shown = egui::Window::new("样式与排版")
            .open(&mut open)
            .default_width(470.0)
            .default_pos(Pos2::new(300.0, 80.0))
            .collapsible(false)
            .resizable(true)
            .show(ctx, |ui| {
                ui.label(
                    egui::RichText::new("样式模式（Ctrl+Shift+1…5 直选，Ctrl+Shift+M 循环）")
                        .color(theme.heading)
                        .size(13.0)
                        .strong(),
                );
                for m in Mode::all() {
                    let selected = cfg.mode == m as usize;
                    if ui.selectable_label(selected, m.label()).clicked() {
                        cfg.mode = m as usize;
                    }
                    ui.label(
                        egui::RichText::new(format!("　{}", m.desc()))
                            .color(theme.muted)
                            .size(11.5),
                    );
                }
                ui.add_space(4.0);
                ui.separator();
                ui.label(
                    egui::RichText::new(format!(
                        "本书样式资源：CSS {css_files} 个 / {:.1} KB，内嵌字体 {} 个（不可用 {} 个）",
                        css_bytes as f32 / 1024.0,
                        faces,
                        bad_faces
                    ))
                    .color(theme.muted)
                    .size(11.5),
                );
                ui.checkbox(&mut cfg.embedded_css, "使用书籍自带 CSS（关闭则用回退样式）");
                ui.checkbox(&mut cfg.embedded_fonts, "使用书籍内嵌字体（关闭则用系统字体）");
                ui.add_space(2.0);
                ui.label(
                    egui::RichText::new("KOReader 同类微调（忽略出版方排版）")
                        .color(theme.heading)
                        .size(12.5)
                        .strong(),
                );
                ui.checkbox(&mut cfg.ignore_margins, "忽略出版方页边距/段间距（KOReader: ignore_publisher_margins）");
                ui.checkbox(&mut cfg.ignore_line_height, "忽略出版方行高（KOReader: line_height 统一）");
                ui.checkbox(&mut cfg.ignore_font_size, "忽略出版方字号（KOReader: font_size 统一）");
                ui.add_space(4.0);
                ui.separator();
                ui.label(
                    egui::RichText::new("样式微调（0 表示跟随书籍样式）")
                        .color(theme.heading)
                        .size(13.0)
                        .strong(),
                );
                ui.add(
                    egui::Slider::new(&mut cfg.font_scale, 0.6..=2.5)
                        .text("字号系数")
                        .fixed_decimals(2),
                );
                ui.add(
                    egui::Slider::new(&mut cfg.para_gap, 0.0..=3.0)
                        .text("段间距系数")
                        .fixed_decimals(2),
                );
                ui.add(
                    egui::Slider::new(&mut cfg.indent_em, -1.0..=6.0)
                        .text("首行缩进 (em，-1 跟随)")
                        .fixed_decimals(1),
                );
                ui.horizontal(|ui| {
                    ui.label("对齐覆盖");
                    egui::ComboBox::from_id_salt("epubrust_align")
                        .selected_text(align_label(cfg.align))
                        .show_ui(ui, |ui| {
                            for (v, name) in [
                                (css::ALIGN_FOLLOW, "跟随样式"),
                                (css::ALIGN_LEFT, "左对齐"),
                                (css::ALIGN_CENTER, "居中"),
                                (css::ALIGN_RIGHT, "右对齐"),
                                (css::ALIGN_JUSTIFY, "两端对齐"),
                            ] {
                                ui.selectable_value(&mut cfg.align, v, name);
                            }
                        });
                });
                ui.add_space(4.0);
                ui.separator();
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("自定义 CSS（“自定义 CSS”模式下生效）")
                            .color(theme.heading)
                            .size(13.0)
                            .strong(),
                    );
                    if ui.button("恢复默认示例").clicked() {
                        cfg.custom_css = css::DEFAULT_CUSTOM_CSS.to_string();
                    }
                });
                egui::ScrollArea::vertical()
                    .id_salt("epubrust_css_scroll")
                    .max_height(220.0)
                    .show(ui, |ui| {
                        ui.add(
                            egui::TextEdit::multiline(&mut cfg.custom_css)
                                .code_editor()
                                .desired_rows(12)
                                .desired_width(f32::INFINITY),
                        );
                    });
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if ui.button("恢复全部默认").clicked() {
                        reset = true;
                    }
                    ui.label(
                        egui::RichText::new(format!(
                            "文件 {} · 正文样式表叠加顺序：UA → EPUB 书籍 → 章节 → 自定义",
                            "settings.json"
                        ))
                        .color(theme.muted)
                        .size(11.0),
                    );
                });
            });
        // 登记本窗口矩形：在样式面板内滚动时只滚面板，正文不跟着翻页
        if let Some(r) = shown {
            self.float_rects.push(r.response.rect);
        }
        if reset {
            cfg = StyleConfig::default();
        }
        cfg.sanitize();
        if cfg != self.settings.style {
            let fonts_changed = cfg.embedded_fonts != self.settings.style.embedded_fonts;
            self.settings.style = cfg;
            self.after_style_change(ctx, fonts_changed);
        }
        if !open {
            self.show_style = false;
        }
    }

    fn draw_help(&mut self, ctx: &Context, theme: Theme) {
        if !self.show_help {
            return;
        }
        let mut open = true;
        let lanzou = self.settings.lanzou_url.trim().to_string();
        let shown = egui::Window::new(format!("快捷键与说明 — 版本 {}", update::current_version()))
            .open(&mut open)
            .default_width(430.0)
            .default_pos(Pos2::new(340.0, 90.0))
            .collapsible(false)
            .resizable(true)
            .show(ctx, |ui| {
                ui.label(
                    egui::RichText::new(format!(
                        "Epub Reader Rust 版本 {}",
                        update::current_version()
                    ))
                    .color(theme.heading)
                    .strong(),
                );
                ui.label(
                    egui::RichText::new("纯 Rust 自绘 EPUB 阅读器")
                        .color(theme.heading)
                        .size(12.5),
                );
                ui.label(
                    egui::RichText::new("GitHub: https://github.com/asuplive/EPUBRust")
                        .color(theme.muted)
                        .size(12.0),
                );
                if !lanzou.is_empty() {
                    ui.label(
                        egui::RichText::new(format!(
                            "蓝奏云: {lanzou}（提取码 {}）",
                            settings::LANZOU_CODE
                        ))
                        .color(theme.muted)
                        .size(12.0),
                    );
                }
                ui.add_space(6.0);
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .max_height(430.0)
                    .show(ui, |ui| {
                        egui::Grid::new("help_grid")
                            .num_columns(2)
                            .spacing([18.0, 5.0])
                            .striped(true)
                            .show(ui, |ui| {
                                for (key, desc) in shortcuts::HELP_TABLE {
                                    ui.label(
                                        egui::RichText::new(*key)
                                            .color(theme.accent)
                                            .monospace()
                                            .size(12.5),
                                    );
                                    ui.label(egui::RichText::new(*desc).size(12.5));
                                    ui.end_row();
                                }
                            });
                    });
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new(&self.fonts.summary())
                        .color(theme.muted)
                        .size(11.5),
                );
                ui.label(
                    egui::RichText::new(format!(
                        "配置文件：{}",
                        Settings::config_path().display()
                    ))
                    .color(theme.muted)
                    .size(11.5),
                );
            });
        // 登记本窗口矩形：在窗口内滚动时只滚这份说明，书籍正文不跟着翻页
        if let Some(r) = shown {
            self.float_rects.push(r.response.rect);
        }
        if !open {
            self.show_help = false;
        }
    }

    fn draw_recent(&mut self, ctx: &Context, theme: Theme) {
        if !self.show_recent {
            return;
        }
        let mut open = true;
        let mut pick: Option<String> = None;
        let mut clear = false;
        let entries: Vec<(String, String, u64)> = self
            .settings
            .recent
            .iter()
            .map(|r| (r.path.clone(), r.title.clone(), r.opened_at))
            .collect();
        let shown = egui::Window::new("最近打开")
            .open(&mut open)
            .default_width(420.0)
            .default_pos(Pos2::new(300.0, 120.0))
            .collapsible(false)
            .show(ctx, |ui| {
                if entries.is_empty() {
                    ui.label(egui::RichText::new("暂无记录").color(theme.muted));
                    return;
                }
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .max_height(360.0)
                    .show(ui, |ui| {
                        for (path, title, at) in &entries {
                            ui.horizontal(|ui| {
                                let label = format!("{}  ·  {}", title, util::format_time(*at));
                                if ui.link(label).on_hover_text(path).clicked() {
                                    pick = Some(path.clone());
                                }
                            });
                        }
                    });
                ui.separator();
                if ui.button("清空记录").clicked() {
                    clear = true;
                }
            });
        // 登记本窗口矩形：在最近打开窗口内滚动时只滚窗口，正文不跟着翻页
        if let Some(r) = shown {
            self.float_rects.push(r.response.rect);
        }
        if let Some(p) = pick {
            self.show_recent = false;
            self.open_path(ctx, Path::new(&p));
        }
        if clear {
            self.settings.recent.clear();
            self.settings.last_book = None;
            self.persist(true);
        }
        if !open {
            self.show_recent = false;
        }
    }

    fn draw_welcome(&mut self, ui: &mut egui::Ui, full: Rect, theme: Theme) {
        let mut open_dialog = false;
        let mut pick: Option<String> = None;
        let center = full.center();
        egui::Area::new(egui::Id::unique("epubrust_welcome"))
            .fixed_pos(Pos2::new(center.x - 260.0, center.y - 170.0))
            .order(egui::Order::Middle)
            .show(ui.ctx(), |ui| {
                ui.set_width(520.0);
                ui.vertical_centered(|ui| {
                    ui.add_space(10.0);
                    ui.label(
                        egui::RichText::new("Epub Reader")
                            .size(40.0)
                            .strong()
                            .color(theme.heading),
                    );
                    ui.label(
                        egui::RichText::new("Rust 编写的极速 EPUB 阅读器 · 单/双栏 · 五套主题")
                            .size(14.0)
                            .color(theme.muted),
                    );
                    ui.label(
                        egui::RichText::new(format!("版本 {}", update::current_version()))
                            .size(12.0)
                            .color(theme.muted),
                    );
                    ui.add_space(14.0);
                    if ui
                        .add_sized([200.0, 34.0], egui::Button::new("打开 EPUB  (Ctrl+O)"))
                        .clicked()
                    {
                        open_dialog = true;
                    }
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new("也可以把电子书文件或 .lnk 快捷方式直接拖进窗口")
                            .size(12.0)
                            .color(theme.muted),
                    );
                });
                ui.add_space(12.0);
                let recent: Vec<(String, String, u64)> = self
                    .settings
                    .recent
                    .iter()
                    .take(8)
                    .map(|r| (r.path.clone(), r.title.clone(), r.opened_at))
                    .collect();
                if recent.is_empty() {
                    ui.vertical_centered(|ui| {
                        ui.label(
                            egui::RichText::new("最近没有打开过书籍")
                                .size(12.5)
                                .color(theme.muted),
                        );
                    });
                } else {
                    ui.label(egui::RichText::new("最近打开").size(13.0).color(theme.heading));
                    ui.add_space(2.0);
                    egui::Frame::NONE
                        .fill(theme.panel)
                        .stroke(Stroke::new(1.0, theme.border))
                        .corner_radius(egui::CornerRadius::same(6))
                        .inner_margin(egui::Margin::same(8))
                        .show(ui, |ui| {
                            for (path, title, at) in &recent {
                                ui.horizontal(|ui| {
                                    let text = format!(
                                        "{}   ({})",
                                        title,
                                        util::format_time(*at)
                                    );
                                    if ui.link(text).on_hover_text(path).clicked() {
                                        pick = Some(path.clone());
                                    }
                                });
                            }
                        });
                }
                ui.add_space(10.0);
                if let Some(s) = &self.status {
                    ui.label(egui::RichText::new(s).size(11.5).color(theme.muted));
                }
                ui.label(
                    egui::RichText::new(&self.fonts.summary())
                        .size(11.5)
                        .color(theme.muted),
                );
                ui.label(
                    egui::RichText::new("F1 查看全部快捷键 · Ctrl+Q 退出")
                        .size(11.5)
                        .color(theme.muted),
                );
            });
        if open_dialog {
            let ctx = ui.ctx().clone();
            self.open_dialog(&ctx);
        }
        if let Some(p) = pick {
            let ctx = ui.ctx().clone();
            self.open_path(&ctx, Path::new(&p));
        }
    }

    fn draw_toast(&mut self, ctx: &Context, theme: Theme) {
        let Some(t) = &self.toast else { return };
        if self.now > t.until {
            self.toast = None;
            return;
        }
        let color = if t.error { theme.accent } else { theme.muted };
        let text = t.text.clone();
        let is_err = t.error;
        egui::Area::new(egui::Id::unique("epubrust_toast"))
            .anchor(Align2::CENTER_BOTTOM, Vec2::new(0.0, -40.0))
            .order(egui::Order::Tooltip)
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(theme.panel)
                    .stroke(Stroke::new(
                        1.0,
                        if is_err { theme.accent } else { theme.border },
                    ))
                    .corner_radius(egui::CornerRadius::same(6))
                    .inner_margin(egui::Margin::symmetric(12, 7))
                    .show(ui, |ui| {
                        ui.label(egui::RichText::new(text).color(color).size(13.0));
                    });
            });
    }
}

impl eframe::App for ReaderApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.frame(ui);
    }
}

// ---------------------------------------------------------------- 原书样式绘制辅助

/// 相对亮度（sRGB → 线性近似），只用于判断底色深浅。
fn rel_lum(c: Color32) -> f32 {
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

/// 在原书页面底色上挑一个可读的墨色。
///
/// 原书按纸白背景设计（例如 `#333` 字 + `#f4f4f4` 底），EPUBRust 还支持暗色主题：
/// 暗色主题下深灰字压浅灰底会糊成一片，因此按底色亮度把文字拉到可读区间，
/// 但只在「明显不可读」时才改色，尽量保留原书设定的文字色。
fn ink_on(bg: Color32, fg: Color32) -> Color32 {
    let bg_l = rel_lum(bg);
    let fg_l = rel_lum(fg);
    if bg_l > 0.5 && fg_l > 0.42 {
        // 浅底 + 浅字 → 换深墨
        Color32::from_rgb(0x22, 0x22, 0x22)
    } else if bg_l <= 0.5 && fg_l < 0.18 {
        // 深底 + 近黑字 → 换浅墨
        Color32::from_rgb(0xe6, 0xe6, 0xe6)
    } else {
        fg
    }
}

/// 画一段可能为虚线/点线的直线（CSS `border-style: dashed / dotted`）。
fn border_line(painter: &egui::Painter, a: Pos2, b: Pos2, stroke: Stroke, line: css::BorderLine) {
    match line {
        css::BorderLine::Solid => {
            painter.line_segment([a, b], stroke);
        }
        css::BorderLine::Dashed | css::BorderLine::Dotted => {
            let (dash, gap) = if line == css::BorderLine::Dotted {
                (1.6, 1.9)
            } else {
                (5.0, 3.2)
            };
            let v = b - a;
            let len = v.length();
            if len <= 0.5 {
                return;
            }
            let dir = v / len;
            let mut t = 0.0;
            while t < len {
                let t2 = (t + dash).min(len);
                painter.line_segment([a + dir * t, a + dir * t2], stroke);
                t = t2 + gap;
            }
        }
    }
}

/// 把矩形纹理按「圆内采样」绘制成圆形图（还原 CSS `border-radius:50%` 的头像）。
///
/// egui 没有「把纹理几何裁成圆」的能力，`painter.image` 只能画矩形；这里手搓一个
/// 三角扇 Mesh，把圆内的每个圆周顶点映射到方形纹理对应的 UV 上——视觉上等价于
/// 用圆形窗口裁切原图，四角不再出现裸露的方形底色。
fn circle_texture(tex: egui::TextureId, rect: Rect) -> egui::Shape {
    const SEG: usize = 32;
    let c = rect.center();
    let r = rect.width().min(rect.height()) * 0.5;
    let mut mesh = egui::Mesh::with_texture(tex);
    let center_idx = mesh.vertices.len() as u32;
    mesh.vertices.push(egui::epaint::Vertex {
        pos: c,
        uv: Pos2::new(0.5, 0.5),
        color: Color32::WHITE,
    });
    for k in 0..=SEG {
        let a = std::f32::consts::TAU * k as f32 / SEG as f32;
        let (s, co) = (a.sin(), a.cos());
        mesh.vertices.push(egui::epaint::Vertex {
            pos: Pos2::new(c.x + r * co, c.y + r * s),
            uv: Pos2::new(0.5 + 0.5 * co, 0.5 + 0.5 * s),
            color: Color32::WHITE,
        });
        if k > 0 {
            let a1 = center_idx + k as u32;
            let a2 = center_idx + k as u32 + 1;
            mesh.indices.extend_from_slice(&[center_idx, a1, a2]);
        }
    }
    egui::Shape::mesh(mesh)
}

/// 生成装饰盒的「可带圆角」描边路径。
///
/// `egui` 自带的 `rect_stroke` 只能画完整的闭合框，而分页阅读器里的卡片经常被页
/// 边界切开：首页要画顶边 + 两个上圆角，末页要画底边 + 两个下圆角。因此这里按需
/// 拼出折线路径（圆角用 6 段采样近似），交由调用方一次性描边。
fn deco_box_path(rect: Rect, r_top: f32, r_bot: f32, draw_top: bool, draw_bottom: bool) -> Vec<Vec<Pos2>> {
    use std::f32::consts::PI;
    fn arc(out: &mut Vec<Pos2>, cx: f32, cy: f32, r: f32, a0: f32, a1: f32) {
        const N: usize = 8;
        if r <= 0.01 {
            return;
        }
        for i in 1..=N {
            let t = a0 + (a1 - a0) * (i as f32 / N as f32);
            out.push(Pos2::new(cx + r * t.cos(), cy + r * t.sin()));
        }
    }
    let (x0, y0, x1, y1) = (rect.left(), rect.top(), rect.right(), rect.bottom());
    let rt = if draw_top { r_top.max(0.0) } else { 0.0 };
    let rb = if draw_bottom { r_bot.max(0.0) } else { 0.0 };
    // 关键：四条边拆成「上边带角 / 左边 / 右边 / 下边带角」四条独立折线。
    // 早期版本把它们串成一条折线，当盒子只有上边没有下边（卡片跨页的第一段）时，
    // 折线会从右边末端直接连回左边起点，横跨整个盒子画出一条对角线——这正是
    // 单栏偶尔、双栏频繁出现的「斜线」。拆开画后任意边组合都不会跨接。
    let mut segs: Vec<Vec<Pos2>> = Vec::with_capacity(4);
    if draw_top {
        let mut s: Vec<Pos2> = Vec::with_capacity(20);
        s.push(Pos2::new(x0, y0 + rt));
        arc(&mut s, x0 + rt, y0 + rt, rt, PI, PI * 1.5);
        s.push(Pos2::new(x1 - rt, y0));
        arc(&mut s, x1 - rt, y0 + rt, rt, PI * 1.5, PI * 2.0);
        s.push(Pos2::new(x1, y0 + rt));
        segs.push(s);
    }
    let mut left: Vec<Pos2> = Vec::with_capacity(12);
    left.push(Pos2::new(x0, if draw_top { y0 + rt } else { y0 }));
    if draw_bottom {
        left.push(Pos2::new(x0, y1 - rb));
        arc(&mut left, x0 + rb, y1 - rb, rb, PI, PI * 0.5);
    } else {
        left.push(Pos2::new(x0, y1));
    }
    segs.push(left);
    let mut right: Vec<Pos2> = Vec::with_capacity(12);
    right.push(Pos2::new(x1, if draw_top { y0 + rt } else { y0 }));
    if draw_bottom {
        right.push(Pos2::new(x1, y1 - rb));
        arc(&mut right, x1 - rb, y1 - rb, rb, 0.0, PI * 0.5);
    } else {
        right.push(Pos2::new(x1, y1));
    }
    segs.push(right);
    if draw_bottom {
        let mut s: Vec<Pos2> = Vec::with_capacity(20);
        s.push(Pos2::new(x0, y1 - rb));
        arc(&mut s, x0 + rb, y1 - rb, rb, PI, PI * 0.5);
        s.push(Pos2::new(x1 - rb, y1));
        arc(&mut s, x1 - rb, y1 - rb, rb, PI * 0.5, 0.0);
        segs.push(s);
    }
    segs.retain(|s| s.len() >= 2);
    segs
}

/// 绘制一个原书装饰盒（论坛帖子外框 / 引用虚线框 / 标题下分隔线）。
///
/// `origin` 是当前列左上角，`page_y0` 是该页在文档坐标系里的起点，
/// `rect` 用文档坐标记录，因此纵向要减掉 `page_y0` 才能落到屏幕。
/// `page_h` 是该页列高，用于判断盒子是否被分页切断、在切页处补边框线。
fn paint_deco_box(
    painter: &egui::Painter,
    origin: Pos2,
    page_y0: f32,
    page_h: f32,
    br: &pagination::BoxRect,
    ink: Color32,
) {
    // 盒矩形必须是有限坐标：排版层若因样式值异常（NaN / inf）算出坏矩形，
    // 后续每条边都会变成跨越整屏的怪线。这里先挡掉，避免把污染扩散到绘制层。
    if !(br.rect.min.x.is_finite()
        && br.rect.min.y.is_finite()
        && br.rect.max.x.is_finite()
        && br.rect.max.y.is_finite())
    {
        if ReaderApp::debug_geo() {
            eprintln!("[geo] 盒矩形非法 {:?}", br.rect);
        }
        return;
    }
    let y0 = (origin.y + (br.rect.top() - page_y0)).clamp(origin.y - 4.0, origin.y + page_h + 4.0);
    let y1 = (origin.y + (br.rect.bottom() - page_y0)).clamp(origin.y - 4.0, origin.y + page_h + 4.0);
    let x0 = origin.x + br.rect.left();
    let x1 = origin.x + br.rect.right();
    if y1 - y0 < 0.5 || x1 - x0 < 2.0 {
        return;
    }
    let rect = Rect::from_min_max(Pos2::new(x0, y0), Pos2::new(x1, y1));
    // 贴页顶 / 贴页底的判定（跨页盒在切页处要敞开：只画本页真实存在的边）
    let at_top = (br.rect.top() - page_y0).abs() <= 0.75;
    let bottom_line_w = br.facts.b_bottom.map(|e| e.width.clamp(0.4, 6.0)).unwrap_or(1.0);
    let at_bot = (page_y0 + page_h - br.rect.bottom()).abs() <= (bottom_line_w * 0.5 + 1.5).max(2.0);
    let draw_top = br.first || at_top;
    let draw_bottom = br.last || at_bot;
    // 圆角半径：按 CSS 语义封顶到「短边一半」（超过即胶囊）。旧实现粗暴截到
    // 6px，原书 `border-radius:8px` 被削得几乎看不出；更关键的是四条边框各自
    // 画成直线段，四角永远是尖角，声明的圆角在边框上完全不显示。
    let radius = br
        .facts
        .radius_px
        .max(0.0)
        .min(rect.height().min(rect.width()) * 0.5);
    let ri = radius.round().clamp(0.0, 120.0) as u8;
    if let Some(bg) = br.facts.bg {
        // 圆角背景只在真正有角的那一侧生效（跨页盒被切开的一侧是直边）
        painter.rect_filled(
            rect,
            egui::CornerRadius {
                nw: if draw_top { ri } else { 0 },
                ne: if draw_top { ri } else { 0 },
                sw: if draw_bottom { ri } else { 0 },
                se: if draw_bottom { ri } else { 0 },
            },
            bg,
        );
    }
    let edge = |e: Option<css::BorderEdge>| -> Option<(Stroke, css::BorderLine)> {
        e.filter(|e| e.visible()).map(|e| {
            let col = e.color.unwrap_or(ink);
            (Stroke::new(e.width.clamp(0.4, 6.0), col), e.line)
        })
    };
    // 四边框同色 / 同宽 / 同为实线的「整圈框」走圆角路径。
    let uniform_edge = match (br.facts.b_top, br.facts.b_right, br.facts.b_bottom, br.facts.b_left) {
        (Some(t), Some(rg), Some(b), Some(l))
            if t.line == css::BorderLine::Solid
                && rg.line == css::BorderLine::Solid
                && b.line == css::BorderLine::Solid
                && l.line == css::BorderLine::Solid =>
        {
            let w = t.width;
            let same = t.color == rg.color
                && t.color == b.color
                && t.color == l.color
                && (rg.width - w).abs() < 0.05
                && (b.width - w).abs() < 0.05
                && (l.width - w).abs() < 0.05;
            same.then_some((w, t.color))
        }
        _ => None,
    };
    if let Some((w, col)) = uniform_edge.filter(|_| draw_top || draw_bottom) {
        let w = w.clamp(0.4, 6.0);
        let stroke = Stroke::new(w, col.unwrap_or(ink));
        // 线心落在矩形内侧半个线宽处，与旧的直线绘制保持同一基准
        let mut inner = rect.shrink(w * 0.5);
        // 底边贴页底时整体上移进页内，避免被页级裁剪切掉一半
        let max_bot = origin.y + page_h - w * 0.5 - 0.25;
        if inner.bottom() > max_bot {
            let nb = max_bot.max(inner.top() + 1.0);
            inner = Rect::from_min_max(inner.min, Pos2::new(inner.max.x, nb));
        }
        let r_tb = if draw_top {
            radius
                .min(inner.width() * 0.5)
                .min(inner.height() * 0.5)
        } else {
            0.0
        };
        let r_bb = if draw_bottom {
            radius
                .min(inner.width() * 0.5)
                .min(inner.height() * 0.5)
        } else {
            0.0
        };
        let segs = deco_box_path(inner, r_tb, r_bb, draw_top, draw_bottom);
        // 折线一律拆成独立线段落墨：即便某个端点异常，最多坏一段短线段，
        // 不会被 epaint 连成一条贯穿版面的长斜线（「一圈方框变斜线」的兜底）。
        for pts in segs {
            for w in pts.windows(2) {
                let (a, b) = (w[0], w[1]);
                if !(a.x.is_finite() && a.y.is_finite() && b.x.is_finite() && b.y.is_finite()) {
                    if ReaderApp::debug_geo() {
                        eprintln!("[geo] 盒边端点非法 {a:?} -> {b:?}");
                    }
                    continue;
                }
                painter.line_segment([a, b], stroke);
            }
        }
        return;
    }
    // 跨页盒：原书 `page-break-inside: avoid` 只对「不超过一页」的卡片有效；内容本身
    // 超过一页的帖子在分页阅读器里必然被切开。此时盒段在页底 / 页首会敞口，这里在
    // 切页处补画同色同宽的横线（颜色、线宽全部取自原书 border 声明，不额外造色），
    // 让被切开的卡片在每页看起来仍是闭合的。段贴页顶画上边、贴页底画下边。
    if (br.first || at_top)
        && let Some((s, l)) = edge(br.facts.b_top)
    {
        let y = y0 + s.width * 0.5;
        border_line(painter, Pos2::new(x0, y), Pos2::new(x1, y), s, l);
    }
    if (br.last || at_bot)
        && let Some((s, l)) = edge(br.facts.b_bottom)
    {
        // 底边线心落在页底上时，页级裁剪会把线切掉一半以上，视觉上等于没有底边。
        // 这里把整条线整体上移到页内，保证在最后一页也能看到完整的一条底边。
        let page_bot_screen = origin.y + page_h;
        let mut y = y1 - s.width * 0.5;
        if y + s.width * 0.5 > page_bot_screen - 0.25 {
            y = (page_bot_screen - 0.25 - s.width * 0.5).max(y0);
        }
        border_line(painter, Pos2::new(x0, y), Pos2::new(x1, y), s, l);
    }
    if let Some((s, l)) = edge(br.facts.b_left) {
        let x = x0 + s.width * 0.5;
        border_line(painter, Pos2::new(x, y0), Pos2::new(x, y1), s, l);
    }
    if let Some((s, l)) = edge(br.facts.b_right) {
        let x = x1 - s.width * 0.5;
        border_line(painter, Pos2::new(x, y0), Pos2::new(x, y1), s, l);
    }
}

