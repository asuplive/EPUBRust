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
use crate::settings::Settings;
use crate::shortcuts::{self, Action};
use crate::theme::{self, Theme};
use crate::util;

/// 顶部工具栏预留高度（逻辑像素）
const TOP_BAR_H: f32 = 34.0;
/// 底部状态条预留高度
const BOTTOM_BAR_H: f32 = 22.0;
/// 基准阅读器右侧的滚动条槽位宽度：正文右边界比左侧多缩进这一档（实测 16px）。
const SCROLLBAR_GUTTER_W: f32 = 16.0;
/// 空闲多少秒后自动隐藏工具栏
const IDLE_HIDE_SECS: f64 = 3.0;
/// 双栏所需的最小可用宽度，低于此值自动降级单栏
const TWO_COLUMN_MIN_WIDTH: f32 = 620.0;
/// 纹理缓存允许的总字节数（约 64 MB）
const IMG_BUDGET_BYTES: u64 = 64 * 1024 * 1024;
/// 纹理缓存允许的最大张数
const IMG_MAX_TEX: usize = 48;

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
    /// 加载状态（用于显示加载页并请求重绘）
    loading: Option<Loading>,
    /// 需要定位到的段落（排版完成后生效，usize::MAX 表示本章最后一页）
    pending_block: Option<usize>,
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

    /// 标记若干图片为「刚刚使用」，避免随后的淘汰把它们清掉
    fn touch(&mut self, keys: &[String]) {
        self.clock += 1;
        let clock = self.clock;
        for k in keys {
            if let Some(e) = self.tex.get_mut(k) {
                e.used = clock;
            }
        }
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
        while self.tex.len() > IMG_MAX_TEX || self.bytes > IMG_BUDGET_BYTES {
            let victim = self
                .tex
                .iter()
                .min_by_key(|(_, e)| e.used)
                .map(|(k, _)| k.clone());
            let Some(key) = victim else { break };
            if let Some(e) = self.tex.remove(&key) {
                self.bytes = self.bytes.saturating_sub(e.bytes);
                free_texture(ctx, e.tex);
            }
        }
    }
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

/// 从拖放路径里挑出可打开的 EPUB：
/// - 兼容资源管理器偶尔给出的带引号路径
/// - 支持直接拖文件夹（递归查找第一本 .epub）
/// - 非 EPUB 给出明确原因，并提示管理员权限下 Windows UIPI 会阻断拖放
pub fn pick_epub_from_drop(paths: &[PathBuf]) -> Result<PathBuf, String> {
    if paths.is_empty() {
        return Err("没有收到拖入的文件".to_string());
    }
    let mut skipped: Vec<String> = Vec::new();
    for raw in paths {
        let cleaned = raw.to_string_lossy().trim().trim_matches('"').to_string();
        let path = PathBuf::from(cleaned);
        if path.is_dir() {
            match find_epub_in_dir(&path, 0) {
                Some(found) => return Ok(found),
                None => {
                    skipped.push(format!("{}（目录里没有 .epub）", path.display()));
                    continue;
                }
            }
        }
        if !path.exists() {
            skipped.push(format!("{}（路径不存在）", path.display()));
            continue;
        }
        let is_epub = path
            .extension()
            .map(|e| e.eq_ignore_ascii_case("epub"))
            .unwrap_or(false);
        if is_epub || crate::epub::looks_like_epub(&path) {
            return Ok(path);
        }
        skipped.push(format!("{}（不是 EPUB）", path.display()));
    }
    let head = skipped
        .first()
        .cloned()
        .unwrap_or_else(|| "未知文件".to_string());
    Err(format!(
        "只支持拖入 .epub 文件：{head}。若本程序以管理员身份运行，Windows 会阻止资源管理器拖放，请改用 Ctrl+O 打开。"
    ))
}

/// 在目录里递归找第一本 .epub（深度上限 4，避免扫到系统目录）
fn find_epub_in_dir(dir: &Path, depth: usize) -> Option<PathBuf> {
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
        } else if p
            .extension()
            .map(|e| e.eq_ignore_ascii_case("epub"))
            .unwrap_or(false)
        {
            files.push(p);
        }
    }
    files.sort();
    if let Some(f) = files.into_iter().next() {
        return Some(f);
    }
    subdirs.sort();
    for d in subdirs {
        if let Some(f) = find_epub_in_dir(&d, depth + 1) {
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
            loading: None,
            pending_block: None,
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

        if let Some(path) = self.pending_open.take() {
            self.open_path(&ctx, &path);
        }
        self.handle_dropped(&ctx);

        // 用户活动检测（用于工具栏自动隐藏）
        let active = ctx.input(|i| !i.events.is_empty() || i.pointer.delta() != Vec2::ZERO);
        if active {
            self.last_activity = now;
        }

        let text_focus = self.show_search || self.show_style;
        let actions = shortcuts::poll(&ctx, text_focus);
        for action in actions {
            self.apply_action(&ctx, action);
        }

        self.handle_wheel(&ctx, now);

        let full = ui.max_rect();
        ui.painter().rect_filled(full, 0.0, theme.bg);

        // 阅读区：上下留出工具栏 / 状态条
        // 像素验收模式（EPUBRUST_SHOT=1）下整窗只画正文页：`temp/pix.py` 靠
        // 「最大近白页面矩形」定位版心并统计墨迹，工具栏、状态条、进度条、
        // 目录/弹层混进来会把左右留白与墨高统计污染成噪声值。
        let clean = Self::shot_mode();
        let content = if clean {
            full
        } else {
            Rect::from_min_max(
                Pos2::new(full.left(), full.top() + TOP_BAR_H),
                Pos2::new(full.right(), full.bottom() - BOTTOM_BAR_H),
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

        let state = self.ensure_doc(&ctx, &style, col_w, col_h);
        match state {
            DocState::Ready(d) => self.draw_pages(ui, d, &style, usable, cols, theme, col_w),
            DocState::Loading => self.draw_loading(ui, usable, theme),
            DocState::Empty => self.draw_welcome(ui, full, theme),
        }

        // 记录窗口尺寸，退出前持久化
        self.settings.window = Some([full.width(), full.height()]);

        self.draw_progress_line(ui, theme, full);
        self.draw_toolbar(&ctx, theme, now);
        self.draw_status(&ctx, theme, now);
        self.draw_toc(&ctx, theme);
        self.draw_search(&ctx, theme);
        self.draw_style(&ctx, theme);
        self.draw_help(&ctx, theme);
        self.draw_recent(&ctx, theme);
        self.draw_toast(&ctx, theme);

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
        self.pending_block = Some(block);
        self.pending_anchor = None;
        // 书内 @font-face 字体在此注册（关闭「使用书内内嵌字体」时自动跳过）
        self.install_fonts(ctx);
        if let Some(b) = self.book.as_ref() {
            let mut note = format!(
                "样式：{} · 书内样式表 {} 个（{:.1} KB）",
                self.settings.style.mode_enum().label(),
                b.css_files,
                b.css_bytes as f32 / 1024.0
            );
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
            "EPUBRust — {}",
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
        for (key, tex, bytes) in res.textures {
            book.images.insert(ctx, key, tex, bytes);
        }
        let mut used: Vec<String> = Vec::new();
        for seg in &res.doc.segs {
            if let SegKind::Image { path, .. } = &seg.kind {
                used.push(path.clone());
            }
        }
        book.images.touch(&used);
        let page = book.page;

        if let Some(note) = res.note {
            self.status = Some(note);
        }
        let pages = res.doc.pages.len().max(1);
        let cols = res.key.cols.max(1);
        let target = match self.pending_block.take() {
            Some(b) if b == usize::MAX => pages.saturating_sub(1),
            Some(b) => res.doc.page_of_block(b),
            None => page.min(pages.saturating_sub(1)),
        };
        self.doc = Some(CachedDoc {
            chapter: res.chapter,
            key: res.key,
            chapter_data: res.chapter_data,
            doc: res.doc,
        });
        self.inflight = None;
        self.loading = None;
        self.set_page(target, cols, pages);
        // 内部链接跳到别的章节时，排版完成后按锚点再精确定位
        if let Some(name) = self.pending_anchor.take()
            && let Some(cd) = self.doc.as_ref()
            && let Some(b) = cd.chapter_data.anchor_block(&name)
        {
            let p = cd.doc.page_of_block(b);
            self.set_page(p, cols, pages);
        }
        self.save_position();
        bench_log(&format!(
            "layout ready: chapter={} pages={} images={}",
            res.chapter,
            pages,
            used.len()
        ));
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
        self.fonts = fonts::install_with_embedded(ctx, &faces);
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

    /// 切换样式模式（0..3），越界忽略
    fn set_style_mode(&mut self, ctx: &Context, idx: usize) {
        if idx > 3 {
            return;
        }
        if self.settings.style.mode == idx {
            return;
        }
        self.settings.style.mode = idx;
        let label = self.settings.style.mode_enum().label();
        self.toast_ok(format!("样式模式：{label}"));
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
        match pick_epub_from_drop(&dropped) {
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
        let dy = ctx.input(|i| i.smooth_scroll_delta.y);
        if dy.abs() < 0.5 {
            if now - self.last_wheel > 0.35 {
                self.wheel_accum = 0.0;
            }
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
            self.page_step(dir);
        }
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
            Action::NextPage => self.page_step(1),
            Action::PrevPage => self.page_step(-1),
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
            Action::SetStyleMode(i) => self.set_style_mode(ctx, i),
            Action::NextStyleMode => {
                let next = (self.settings.style.mode + 1) % 4;
                self.set_style_mode(ctx, next);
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
                if self.show_search {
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
            .add_filter("EPUB 电子书", &["epub"])
            .set_title("选择 EPUB 文件")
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

        // 已命中缓存：先应用定位请求；纹理若被淘汰则后台补齐后继续用当前排版绘制
        let cached_doc = self
            .doc
            .as_ref()
            .filter(|c| c.chapter == chapter_idx)
            .map(|c| (c.key, c.doc.clone()));
        if let Some((ckey, doc)) = cached_doc {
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

        self.submit_layout(ctx, chapter_idx, key, style, col_w, col_h, &[], false);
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
        // 补图是「静默重排」：不显示加载页，避免每帧闪一次加载态
        self.submit_layout(ctx, chapter_idx, key, style, col_w, col_h, &missing, true);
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
        });
        self.inflight = Some(Inflight {
            chapter: chapter_idx,
            key,
            seq: self.layout_seq,
            since: std::time::Instant::now(),
        });
        if quiet {
            // 静默补图：不挂加载页，靠一次性延时重绘去收结果。
            // 绝不能每帧 request_repaint —— 那会让事件循环连轴转，
            // 表现为连续翻页后窗口失去响应。
            ctx.request_repaint_after(std::time::Duration::from_millis(140));
        } else {
            self.loading = Some(Loading {
                label: format!("正在排版第 {} 章…", chapter_idx + 1),
            });
            ctx.request_repaint();
        }
    }

    /// 设置页码：裁剪到合法起点并按栏对齐（末屏允许不满一栏，保证能一路翻到最后一页）
    fn set_page(&mut self, page: usize, cols: usize, pages: usize) {
        let p = page_start_for(page, pages, cols);
        if let Some(b) = self.book.as_mut() {
            b.page = p;
        }
    }

    // ---------------------------------------------------------------- 导航

    fn page_step(&mut self, dir: i32) {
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
        let Some(book) = self.book.as_mut() else { return };
        let chapter = chapter.min(book.spine_len.saturating_sub(1));
        book.chapter = chapter;
        book.page = 0;
        self.pending_anchor = None;
        self.pending_block = Some(block);
        self.save_position();
        self.persist(false);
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
        self.settings.store_position(&path, chapter, block);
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
        egui::Rect::from_min_max(
            egui::Pos2::new(x - 1.0, y - 1.5),
            egui::Pos2::new(x + w.max(1.0) + 1.0, y + clip_h.max(1.0) + 1.5),
        )
    }

    #[allow(clippy::too_many_arguments)]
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
                            let lr = Rect::from_min_size(
                                Pos2::new(text_x + ld.dx, y + ld.dy),
                                ld.size,
                            );
                            // 原书 `img.av { width:1.7em; height:1.7em; border:1px solid #000000;
                            // border-radius:50% }`：头像本体是「圆形裁切 + 1px 描边」。
                            // 半径 >= 短边一半即视为圆形（CSS 里 50% 会解析成大于半边的值）。
                            let round = ld
                                .deco
                                .map(|d| d.radius_px >= ld.size.x.min(ld.size.y) * 0.45)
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
                                    let r = lr.width().min(lr.height()) * 0.5 - e.width * 0.5;
                                    painter.add(egui::Shape::circle_stroke(lr.center(), r, stroke));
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
        let idle = now - self.last_activity;
        let visible = self.book.is_some()
            && !self.settings.immersive
            && (idle < IDLE_HIDE_SECS || self.show_help || self.show_search);
        if !visible {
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
        egui::Area::new(egui::Id::unique("epubrust_toolbar"))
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
                            if ui.button("帮助").on_hover_text("F1").clicked() {
                                cmds.push(Action::Help);
                            }
                            if ui.button("全屏").on_hover_text("F11").clicked() {
                                cmds.push(Action::ToggleFullscreen);
                            }
                        });
                    });
            });
        for c in cmds {
            self.apply_action(ctx, c);
        }
    }

    fn draw_status(&self, ctx: &Context, theme: Theme, now: f64) {
        let Some(book) = self.book.as_ref() else { return };
        let pages = self.doc.as_ref().map(|c| c.doc.pages.len()).unwrap_or(1);
        let cols = self.doc.as_ref().map(|c| c.key.cols).unwrap_or(1);
        let page = book.page;
        let page_text = if cols >= 2 && page + 1 < pages {
            format!("第 {}-{} / {pages} 页", page + 1, page + cols)
        } else {
            format!("第 {} / {pages} 页", page + 1)
        };
        let pct = self.progress().unwrap_or(0.0) * 100.0;
        let text = format!(
            "{}  ·  第 {}/{} 章  ·  {}  ·  {:.1}%",
            book.title,
            book.chapter + 1,
            book.spine_len,
            page_text,
            pct
        );
        let idle = now - self.last_activity;
        let visible = !self.settings.immersive && idle < IDLE_HIDE_SECS;
        if !visible {
            return;
        }
        egui::Area::new(egui::Id::unique("epubrust_status"))
            .anchor(Align2::LEFT_BOTTOM, Vec2::new(12.0, -6.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                ui.label(egui::RichText::new(text).color(theme.muted).size(12.0));
            });
    }

    fn draw_toc(&mut self, ctx: &Context, theme: Theme) {
        let Some(book) = self.book.as_ref() else { return };
        if !book.toc_open {
            return;
        }
        let entries: Vec<(usize, String, Option<usize>)> = book
            .flat_toc
            .iter()
            .map(|e| (e.level, e.title.clone(), e.spine))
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
        let mut jump: Option<usize> = None;
        egui::Window::new("目录")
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
                                for (level, name, spine) in &entries {
                                    ui.horizontal(|ui| {
                                        ui.add_space(*level as f32 * 11.0);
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
                                                jump = Some(*s);
                                            }
                                        }
                                    });
                                }
                            });
                    });
            });
        if let Some(ch) = jump {
            self.goto_chapter(ch, 0);
        }
        if !open {
            if let Some(b) = self.book.as_mut() {
                b.toc_open = false;
            }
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
        egui::Area::new(egui::Id::unique("epubrust_search"))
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
        egui::Window::new("样式与排版")
            .open(&mut open)
            .default_width(470.0)
            .default_pos(Pos2::new(300.0, 80.0))
            .collapsible(false)
            .resizable(true)
            .show(ctx, |ui| {
                ui.label(
                    egui::RichText::new("样式模式（Ctrl+Shift+1…4 直选，Ctrl+Shift+M 循环）")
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
        egui::Window::new("快捷键与说明")
            .open(&mut open)
            .default_width(430.0)
            .default_pos(Pos2::new(340.0, 90.0))
            .collapsible(false)
            .resizable(true)
            .show(ctx, |ui| {
                ui.label(
                    egui::RichText::new("EPUBRust · 纯 Rust 自绘 EPUB 阅读器")
                        .color(theme.heading)
                        .strong(),
                );
                ui.label(
                    egui::RichText::new("参考 EPUB Lite Reader（Green Yoga Inc，MIT）设计")
                        .color(theme.muted)
                        .size(12.0),
                );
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
        egui::Window::new("最近打开")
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
                        egui::RichText::new("EPUBRust")
                            .size(40.0)
                            .strong()
                            .color(theme.heading),
                    );
                    ui.label(
                        egui::RichText::new("Rust 编写的极速 EPUB 阅读器 · 单/双栏 · 五套主题")
                            .size(14.0)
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
                        egui::RichText::new("也可以把 .epub 文件直接拖进窗口")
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
    let y0 = origin.y + (br.rect.top() - page_y0);
    let y1 = origin.y + (br.rect.bottom() - page_y0);
    let x0 = origin.x + br.rect.left();
    let x1 = origin.x + br.rect.right();
    if y1 - y0 < 0.5 || x1 - x0 < 2.0 {
        return;
    }
    let rect = Rect::from_min_max(Pos2::new(x0, y0), Pos2::new(x1, y1));
    // 圆角只做轻度还原：CSS 的 radius 常写成大值，完全照搬会把卡片画成胶囊
    let r = br.facts.radius_px.clamp(0.0, 6.0).round() as u8;
    if let Some(bg) = br.facts.bg {
        painter.rect_filled(rect, egui::CornerRadius::same(r), bg);
    }
    let edge = |e: Option<css::BorderEdge>| -> Option<(Stroke, css::BorderLine)> {
        e.filter(|e| e.visible()).map(|e| {
            let col = e.color.unwrap_or(ink);
            (Stroke::new(e.width.clamp(0.4, 6.0), col), e.line)
        })
    };
    // 跨页盒：原书 `page-break-inside: avoid` 只对「不超过一页」的卡片有效；内容本身
    // 超过一页的帖子在分页阅读器里必然被切开。此时盒段在页底 / 页首会敞口，这里在
    // 切页处补画同色同宽的横线（颜色、线宽全部取自原书 border 声明，不额外造色），
    // 让被切开的卡片在每页看起来仍是闭合的。段贴页顶画上边、贴页底画下边。
    let at_top = (br.rect.top() - page_y0).abs() <= 0.75;
    // 贴页底的判定要放宽到一个线宽：分页时 y1 会被夹到页底，但抗锯齿余量、
    // 亚像素取整会让差值略大于 0.75，判定失败就整条底边不画 —— 用户看到的就是
    // 「1 楼超长卡片最后一页底部被页边界截掉」。宁可多画一条同色边框线闭合卡片。
    let bottom_line_w = br.facts.b_bottom.map(|e| e.width.clamp(0.4, 6.0)).unwrap_or(1.0);
    let at_bot = (page_y0 + page_h - br.rect.bottom()).abs() <= (bottom_line_w * 0.5 + 1.5).max(2.0);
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

