//! 后台工作线程：打开书（EPUB 及 TXT / MOBI / CBZ 等多格式）、章节解析、分页排版、
//! 图片解码全部在独立线程执行。
//! 只把结果（纹理句柄 + 排版好的 [`Doc`]）通过 channel 回传 UI 线程。
//!
//! 设计要点：
//! * UI 线程不再做任何 zip 解压 / XML 解析 / 文字排版 / 图片解码，打开大书时窗口
//!   始终可拖动、可响应。
//! * `generation` 计数用于丢弃过期结果：窗口缩放或快速切章时旧任务的结果会被忽略，
//!   后台线程在开始耗时工作前也会先检查自己是否已经过期，避免无谓计算堆积。
//! * 章节缓存按条数有界（[`CHAPTER_CACHE_CAP`]），图片原始尺寸缓存只保存宽高
//!   （每张约 16 字节），纹理本体由 UI 线程按 LRU 持有，便于统一淘汰。
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::thread;

use egui::{Context, TextureHandle, Vec2};

use crate::book::Book;
use crate::css;
use crate::fixed;
use crate::fonts::{self, EmbeddedFace};
use crate::html::{self, BlockKind, Chapter};
use crate::pagination::{self, Colors, Doc, TextStyle};
use crate::util;

/// 单张图片解码后允许的最大边长（像素）。
pub const IMG_MAX_EDGE: u32 = 2048;
/// 单张图片允许的最大像素数，超过则继续降采样（控制单图显存占用）。
pub const IMG_MAX_PIXELS: u64 = 4_000_000;
/// 章节缓存条数上限（当前章 + 前后若干章）
const CHAPTER_CACHE_CAP: usize = 4;
/// 单次排版的块数上限（分片排版）。
///
/// 知乎合集这类书一章能有 12 万块 / 13 万个 `<img>`，一次排完整章要按分钟计，
/// UI 只能停在「正在排版」，12 秒兜底超时后直接报错、用户看到的就是
/// 「这一章根本排不出来」。分片后首片只排这么几百块，首屏百毫秒级可见，
/// 翻到片末再续排下一片并接在后面。
pub const CHUNK_BLOCKS: usize = 400;
/// 一片内最多解码多少张图（图像密集章节据此收缩分片）。
///
/// 图文书（每两三块就是一张 1592×2200 的图）如果按 400 块取片，首片要解码
/// 一两百张大图，实机上十几秒到一分钟都出不来，界面一直停在「正在排版第 1 章」，
/// 看起来就是「打不开这本书」。收缩到十几张图一批，首屏 1~3 秒可见，
/// 后续片在翻页时静默续排。
const CHUNK_MAX_IMAGES: usize = 12;
/// 收缩分片时的最少块数，避免极端图文书退化成「一块一片」。
const CHUNK_MIN_BLOCKS: usize = 24;
/// 封面纹理的目标边长（像素）。
const COVER_EDGE: u32 = 512;

/// 排版缓存键：任一字段变化都需要重新排版。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct LayoutKey {
    pub size: i32,
    pub spacing: i32,
    pub cols: usize,
    pub w: i32,
    pub h: i32,
    pub theme: usize,
    /// 样式配置指纹（模式 / 书内 CSS / 自定义 CSS / 微调），变化即需重排
    pub style: u64,
}

/// 拍平后的目录条目（供侧栏渲染）。
pub struct FlatToc {
    pub level: usize,
    pub title: String,
    pub spine: Option<usize>,
    /// 条目指向的锚点（`#filepos0000123456` 之类）。
    ///
    /// 单文件「一整本书」的 EPUB（Kindle/Calibre 转换的合集）spine 只有 1 项，
    /// 几百条目录全落在同一章的锚点上；没有锚点就只能跳到章首，
    /// 目录等于失效。
    pub anchor: Option<String>,
}

/// 打开成功后的书籍元数据（UI 线程只需要这些，不再持有 `Epub`）。
pub struct BookMeta {
    pub path: String,
    /// 格式显示名（EPUB / TXT / MOBI / CBZ …）
    pub format: &'static str,
    pub spine_len: usize,
    pub title: String,
    pub author: String,
    pub flat_toc: Vec<FlatToc>,
    pub cover: Option<(TextureHandle, u64)>,
    /// spine 顺序的 zip 内路径（供内部链接跳章匹配）
    pub spine: Vec<String>,
    /// 书内样式表数量与总字节数（界面提示用）。
    pub css_files: usize,
    pub css_bytes: usize,
    /// 书内 `@font-face` 声明的字体（已通过 SFNT 校验，可直接注册）。
    pub faces: Vec<EmbeddedFace>,
    /// 检测到但不可用（缺失 / 损坏 / 非 ttf-otf）的字体数量
    pub bad_faces: usize,
}

/// 一章的排版结果
pub struct DocRes {
    pub seq: u64,
    pub chapter: usize,
    pub key: LayoutKey,
    pub chapter_data: Arc<Chapter>,
    pub doc: Arc<Doc>,
    /// 新解码的纹理：（资源路径, 纹理, 估算字节数）
    pub textures: Vec<(String, Option<TextureHandle>, u64)>,
    /// 本章确定无法解码的图片（含此前已判定失败、本次被跳过的项）。
    /// UI 必须把这份清单记成「别再补」，否则补图会无限重排。
    pub failed_imgs: Vec<String>,
    pub note: Option<String>,
}

/// 后台任务
pub enum Job {
    /// 打开文件（任意受支持格式，`.lnk` 会先展开）
    Open { seq: u64, path: PathBuf },
    /// 解析章节 + 分页排版 + 解码本章图片
    Layout {
        seq: u64,
        chapter: usize,
        key: LayoutKey,
        style: TextStyle,
        /// 样式配置：模式、书内 CSS、自定义 CSS、微调
        cfg: css::StyleConfig,
        col_w: f32,
        col_h: f32,
        colors: Colors,
        /// 每逻辑像素对应的物理像素，用于决定图片解码尺寸
        ppp: f32,
        /// UI 线程当前已持有的纹理，无需重复解码
        have: Vec<String>,
        /// 只补解码这些图片（为空表示按章节内全部图片处理）
        only: Vec<String>,
        /// 本次排版从第几块开始（分片排版；0 表示从章首）
        block_from: usize,
        /// 本次排版到第几块结束（不含）；0 表示默认只排一片 [`CHUNK_BLOCKS`]
        block_end: usize,
    },
}

/// 后台任务结果
pub enum Res {
    Opened {
        seq: u64,
        meta: Box<Result<BookMeta, String>>,
    },
    Doc(Box<DocRes>),
    Failed {
        seq: u64,
        msg: String,
    },
}

/// 打开结果是否有效：只采纳最新一次打开请求的结果。
/// 打开与排版各有独立代号，排版任务不会让刚发出的打开结果过期。
pub fn accept_open(seq: u64, open_seq: u64) -> bool {
    seq == open_seq
}

/// UI 线程持有的后台线程句柄。
pub struct Worker {
    tx: Sender<Job>,
    rx: Receiver<Res>,
    /// 打开任务代号：只由 open 递增，排版任务不会让打开结果过期
    latest_open: Arc<AtomicU64>,
    /// 排版任务代号：只由 layout 递增
    latest_layout: Arc<AtomicU64>,
}

impl Worker {
    pub fn spawn(ctx: &Context) -> Self {
        let (job_tx, job_rx) = channel::<Job>();
        let (res_tx, res_rx) = channel::<Res>();
        let latest_open = Arc::new(AtomicU64::new(0));
        let latest_layout = Arc::new(AtomicU64::new(0));
        let inner = Inner {
            ctx: ctx.clone(),
            tx: res_tx,
            latest_layout: latest_layout.clone(),
            book: None,
            chapters: ChapterCache::new(),
            book_css: Vec::new(),
            media: css::MediaProfile::Screen,
            fixed_css: None,
            sizes: HashMap::new(),
            failed: HashSet::new(),
            path: String::new(),
        };
        // 独立线程，栈给足（XML / HTML 解析存在递归）。
        let _ = thread::Builder::new()
            .name("epubrust-worker".to_string())
            .stack_size(8 * 1024 * 1024)
            .spawn(move || inner.run(job_rx));
        Self {
            tx: job_tx,
            rx: res_rx,
            latest_open,
            latest_layout,
        }
    }

    /// 递增并返回新的打开代号：只有最新一次打开的结果会被 UI 采纳。
    /// 排版任务不再参与该代号，避免排版把还在排队的打开结果判为过期而丢弃。
    pub fn mark_open(&self) -> u64 {
        self.latest_open.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// 递增并返回新的排版代号：小于该代号的排版任务会被后台跳过
    pub fn mark_layout(&self) -> u64 {
        self.latest_layout.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub fn send(&self, job: Job) {
        let _ = self.tx.send(job);
    }

    /// 非阻塞取一个结果。
    pub fn try_recv(&self) -> Option<Res> {
        self.rx.try_recv().ok()
    }
}

struct Inner {
    ctx: Context,
    tx: Sender<Res>,
    latest_layout: Arc<AtomicU64>,
    book: Option<Book>,
    path: String,
    chapters: ChapterCache,
    /// 打开的书的样式表（manifest 里 text/css，已解析）。
    book_css: Vec<Arc<css::Sheet>>,
    /// 样式渲染档案：Kindle 书按 KF8 / Mobi7 分流 `@media` 分支
    media: css::MediaProfile,
    /// 固定版式专用样式索引（见 [`crate::fixed::MiniCss`]）。
    ///
    /// 整页图文书的 `Styles.css` 动辄上兆、几千条 `.tN/.fN/.fsN` 单类名规则，
    /// 逐页过一次通用 CSS 引擎太慢，所以单独建一份只认单类名的轻量表。
    /// 打开书时建一次，全书章节共用。
    fixed_css: Option<Arc<fixed::MiniCss>>,
    /// 图片原始像素尺寸（只存宽高，体积可忽略）
    sizes: HashMap<String, (f32, f32)>,
    failed: HashSet<String>,
}

impl Inner {
    fn run(mut self, rx: Receiver<Job>) {
        // 发送方（ReaderApp）被释放、channel 关闭，线程自然退出。
        for job in rx {
            match job {
                Job::Open { seq, path } => self.open(seq, &path),
                Job::Layout {
                    seq,
                    chapter,
                    key,
                    style,
                    cfg,
                    col_w,
                    col_h,
                    colors,
                    ppp,
                    have,
                    only,
                    block_from,
                    block_end,
                } => self.layout(
                    seq,
                    chapter,
                    key,
                    &style,
                    &cfg,
                    col_w,
                    col_h,
                    &colors,
                    ppp,
                    &have,
                    &only,
                    block_from,
                    block_end,
                ),
            }
        }
    }

    /// 是否已过期（有更新的排版任务在排队）
    fn stale(&self, seq: u64) -> bool {
        seq < self.latest_layout.load(Ordering::Relaxed)
    }

    fn open(&mut self, seq: u64, path: &Path) {
        let meta = self.open_inner(path);
        let _ = self.tx.send(Res::Opened {
            seq,
            meta: Box::new(meta),
        });
        self.ctx.request_repaint();
    }

    fn open_inner(&mut self, path: &Path) -> Result<BookMeta, String> {
        let mut book = Book::open(path)?;
        if book.spine_len() == 0 {
            return Err(format!(
                "{} 里没有可阅读的章节（文件可能是空的或结构异常）",
                book.format_name()
            ));
        }
        let path_str = path.display().to_string();
        let title = if book.title().trim().is_empty() {
            util::file_stem(&path_str)
        } else {
            book.title().to_string()
        };
        let flat_toc = flatten_book_toc(&book);
        let cover = book
            .take_cover()
            .and_then(|b| decode_image(&self.ctx, "__cover", &b, COVER_EDGE))
            .map(|(_, tex, bytes)| (tex, bytes));
        let spine = book.spine().to_vec();
        // 样式档案：Kindle 书只让对应的私有 @media 分支生效（KF8 不看 amzn-mobi，反之亦然）
        self.media = book.media_profile();
        // 书内样式：manifest 里的 text/css 资源 + @font-face 字体
        // （EPUB 来自 OPF，MOBI/AZW3 由格式层解析后登记成虚拟资源）
        let css_sources = collect_css(&mut book);
        let css_files = css_sources.len();
        let css_bytes = css_sources.iter().map(|(_, t)| t.len()).sum::<usize>();
        self.book_css = css_sources
            .iter()
            .map(|(_, text)| Arc::new(css::parse_sheet_for(text, self.media)))
            .collect();
        // 固定版式样式索引：只对「整页图文」类 EPUB 有用，其余书白白占内存，
        // 所以先看样式表里有没有绝对定位 / transform 这类版式特征再决定建不建。
        let looks_like_fixed_book = css_sources.iter().any(|(_, text)| {
            text.contains("position:absolute")
                || text.contains("position: absolute")
                || text.contains("transform:")
        });
        self.fixed_css = if looks_like_fixed_book {
            let texts: Vec<&str> = css_sources.iter().map(|(_, t)| t.as_str()).collect();
            let idx = fixed::MiniCss::parse(&texts);
            util::fixed_log(&format!(
                "[open] fixed_book=true css_files={} mini_rules={}",
                texts.len(),
                idx.len()
            ));
            Some(Arc::new(idx))
        } else {
            util::fixed_log(&format!("[open] fixed_book=false css_files={}", css_files));
            None
        };
        let (faces, bad_faces) = collect_fonts(&mut book, &css_sources);
        let format = book.format_name();
        let meta = BookMeta {
            path: path_str.clone(),
            format,
            spine_len: book.spine_len(),
            title,
            author: book.author().to_string(),
            flat_toc,
            cover,
            spine,
            css_files,
            css_bytes,
            faces,
            bad_faces,
        };
        self.book = Some(book);
        self.path = path_str;
        self.chapters.clear();
        self.sizes.clear();
        self.failed.clear();
        Ok(meta)
    }

    #[allow(clippy::too_many_arguments)]
    fn layout(
        &mut self,
        seq: u64,
        chapter: usize,
        key: LayoutKey,
        style: &TextStyle,
        cfg: &css::StyleConfig,
        col_w: f32,
        col_h: f32,
        colors: &Colors,
        ppp: f32,
        have: &[String],
        only: &[String],
        block_from: usize,
        block_end: usize,
    ) {
        if self.stale(seq) {
            return;
        }
        let Some(data) = self.chapter_data(chapter, cfg, style.line_spacing) else {
            let _ = self.tx.send(Res::Failed {
                seq,
                msg: "无法读取章节内容".to_string(),
            });
            self.ctx.request_repaint();
            return;
        };

        // 图片：先按列宽和 DPI 决定解码尺寸，再交给排版层。
        let mut textures: Vec<(String, Option<TextureHandle>, u64)> = Vec::new();
        let mut failed = 0usize;
        // 本章内「确定拿不到」的图片（本次新失败 + 之前已失败）必须回报给 UI。
        // 否则 UI 的 missing_images 只看「有没有纹理」，失败图永远没有纹理，
        // 就会每帧重新提交补图任务、每帧 request_repaint，形成无进展的补图死循环
        // （连续翻页 / 切章后假死、CPU 归零、画面双帧叠印的根因）。
        let mut failed_imgs: Vec<String> = Vec::new();
        let have_set: HashSet<&str> = have.iter().map(|s| s.as_str()).collect();
        let max_edge = ((col_w.max(120.0) * ppp.max(0.5) * 1.15).round() as u32)
            .clamp(240, IMG_MAX_EDGE);
        // 本次要排的块数：显式给了结束块就用它（补图重排需要覆盖已排过的全部块），
        // 否则默认只排一片；图像密集章节按图片数量收缩，避免首片解码上百张大图。
        let span = if block_end > block_from {
            block_end - block_from
        } else {
            chunk_span(&data, block_from, CHUNK_BLOCKS)
        };
        let mut paths = if only.is_empty() {
            // 只解码本次要排的这一片涉及的图片：整章十万级块里有上万个 `<img>`，
            // 逐张解压 + 试探解码本身就是分钟级的开销，而首屏根本用不到。
            chapter_images_range(&data, block_from, block_from.saturating_add(span))
        } else {
            chapter_images(&data)
        };
        if !only.is_empty() {
            paths.retain(|s| only.iter().any(|o| o == s));
        }
        for src in paths {
            if have_set.contains(src.as_str()) {
                continue;
            }
            if self.failed.contains(&src) {
                // 之前已判定无法解析：不再重试，但必须回报，供 UI 记住失败
                failed_imgs.push(src);
                continue;
            }
            if self.stale(seq) {
                return;
            }
            let decoded = self
                .book
                .as_mut()
                .and_then(|b| b.read_file(&src))
                .and_then(|bytes| decode_image(&self.ctx, &src, &bytes, max_edge));
            match decoded {
                Some((size, tex, bytes)) => {
                    self.sizes.insert(src.clone(), size);
                    textures.push((src, Some(tex), bytes));
                }
                None => {
                    self.failed.insert(src.clone());
                    textures.push((src.clone(), None, 0));
                    failed_imgs.push(src);
                    failed += 1;
                }
            }
        }

        if self.stale(seq) {
            return; // 纹理句柄随 Drop 回收，不污染最新结果。
        }

        let sizes = &self.sizes;
        let doc = pagination::build_doc_range(
            &self.ctx,
            &data,
            style,
            col_w,
            col_h,
            colors,
            &|p| sizes.get(p).copied(),
            block_from,
            span,
        );

        let note = if failed > 0 {
            Some(format!("本章有 {failed} 张图片无法解析，已跳过"))
        } else {
            None
        };
        let _ = self.tx.send(Res::Doc(Box::new(DocRes {
            seq,
            chapter,
            key,
            chapter_data: data,
            doc: Arc::new(doc),
            textures,
            failed_imgs,
            note,
        })));
        self.ctx.request_repaint();
    }

    /// 取章节数据（带条数上限的缓存）。
    ///
    /// 缓存键包含样式指纹与行距：切换样式模式 / 自定义 CSS / 微调后会重新解析，
    /// 保证 CSS 层叠结果真正作用于排版。
    fn chapter_data(
        &mut self,
        idx: usize,
        cfg: &css::StyleConfig,
        line_spacing: f32,
    ) -> Option<Arc<Chapter>> {
        let fp = chapter_fingerprint(cfg, line_spacing);
        if let Some(c) = self.chapters.get(idx, fp) {
            return Some(c);
        }
        // 先取出固定版式样式索引（下面要可变借用 self.book）。
        let fixed_css = self.fixed_css.clone();
        let book = self.book.as_mut()?;
        let href = book.spine().get(idx)?.clone();
        let bytes = book.read_file(&href)?;
        let text = util::decode_text(&bytes);
        let base = util::parent_dir(&href);
        let title = book.chapter_title(idx);
        // 章节内 <style> 作为最后一层样式表参与层叠
        let chapter_sheet = if cfg.embedded_css {
            let raw = html::extract_style_text(&text);
            if raw.trim().is_empty() {
                None
            } else {
                Some(Arc::new(css::parse_sheet_for(&raw, self.media)))
            }
        } else {
            None
        };
        let engine = css::Engine::build(cfg, &self.book_css, chapter_sheet);
        let opts = html::ParseOpts::from_config(cfg, line_spacing);
        let mut chapter = html::parse_chapter(&text, &base, &title, &engine, &opts);
        // 整页图文（fixed-layout）：每章就是一张整页版面，文字靠绝对定位压在插图上。
        // 这类书走流式排版必然错位（文字被挤到图片下方、后续章节也排不开），
        // 所以这里单独识别一次，交给排版层按固定页还原。
        if let Some(css) = fixed_css.as_deref() {
            if looks_fixed_page(&text) {
                match fixed::extract(&text, &base, css) {
                    Some(page) => {
                        util::fixed_log(&format!(
                            "[chapter] idx={} href={} FIXED size={:.1}x{:.1} items={} text={}",
                            idx,
                            href,
                            page.width,
                            page.height,
                            page.items.len(),
                            page.items
                                .iter()
                                .filter(|i| matches!(i, fixed::FixedItem::Text(_)))
                                .count()
                        ));
                        chapter.fixed = Some(page);
                    }
                    None => util::fixed_log(&format!(
                        "[chapter] idx={} href={} looks_fixed_but_extract_none",
                        idx, href
                    )),
                }
            } else {
                util::fixed_log(&format!(
                    "[chapter] idx={} href={} not_fixed_page",
                    idx, href
                ));
            }
        } else {
            util::fixed_log(&format!("[chapter] idx={} href={} no_fixed_css", idx, href));
        }
        let chapter = Arc::new(chapter);
        self.chapters.put(idx, fp, chapter.clone());
        Some(chapter)
    }
}

/// 章节是否具备「整页图文」的外形特征（先粗筛，再交给 [`fixed::extract`] 精解析）。
///
/// 普通流式书既不写数字尺寸的 viewport，也不用绝对定位摆字；两者同时出现才值得
/// 走固定版式解析。这样既不给正常书籍增加开销，也不至于把它们误判成整页版式。
pub fn looks_fixed_page(html: &str) -> bool {
    let has_viewport = html.contains("name=\"viewport\"") || html.contains("name='viewport'");
    if !has_viewport {
        return false;
    }
    html.contains("position:absolute")
        || html.contains("position: absolute")
        || html.contains("transform:scale")
        || html.contains("transform: scale")
}

/// 章节缓存的样式维度：模式 / 书内 CSS / 自定义 CSS / 微调 / 行距
fn chapter_fingerprint(cfg: &css::StyleConfig, line_spacing: f32) -> u64 {
    // line_spacing 先量化成 1/1000，避免浮点抖动导致缓存不停失效。
    let ls = (line_spacing * 1000.0).round().max(0.0) as u64;
    cfg.fingerprint() ^ ls.wrapping_mul(0x9E37_79B9_7F4A_7C15)
}

/// 资源来源：EPUB（lib 内条目）与非 EPUB 扁平书都要能被样式/字体收集复用。
pub(crate) trait AssetSource {
    fn assets(&self) -> &[(String, String, String)];
    fn asset_bytes(&mut self, path: &str) -> Option<Vec<u8>>;
}

impl AssetSource for Book {
    fn assets(&self) -> &[(String, String, String)] {
        self.manifest()
    }
    fn asset_bytes(&mut self, path: &str) -> Option<Vec<u8>> {
        self.read_file(path)
    }
}

impl AssetSource for crate::epub::Epub {
    fn assets(&self) -> &[(String, String, String)] {
        &self.manifest
    }
    fn asset_bytes(&mut self, path: &str) -> Option<Vec<u8>> {
        self.read_file(path)
    }
}

/// 收集 manifest 里的样式表（zip 内路径 + 原文），损坏的样式直接跳过。
pub(crate) fn collect_css<S: AssetSource + ?Sized>(book: &mut S) -> Vec<(String, String)> {
    let list: Vec<String> = book
        .assets()
        .iter()
        .filter(|(_, path, media)| {
            media.eq_ignore_ascii_case("text/css") || path.to_ascii_lowercase().ends_with(".css")
        })
        .map(|(_, path, _)| path.clone())
        .collect();
    let mut out: Vec<(String, String)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for path in list {
        if !seen.insert(path.clone()) {
            continue;
        }
        let Some(bytes) = book.asset_bytes(&path) else {
            continue;
        };
        let text = util::decode_text(&bytes);
        if !text.trim().is_empty() {
            out.push((path, text));
        }
    }
    out
}

/// 从样式表里提取 `@font-face`，读取 zip 内字体文件并做 SFNT 校验。
/// 返回（可用字体列表，不可用字体数量）。
pub(crate) fn collect_fonts<S: AssetSource + ?Sized>(
    book: &mut S,
    css_sources: &[(String, String)],
) -> (Vec<EmbeddedFace>, usize) {
    /// 单个字体文件上限（超出视为异常，避免内存暴涨）。
    const MAX_FONT_BYTES: usize = 16 * 1024 * 1024;
    let mut out: Vec<EmbeddedFace> = Vec::new();
    let mut bad = 0usize;
    let mut seen: HashSet<String> = HashSet::new();
    for (css_path, text) in css_sources {
        let dir = util::parent_dir(css_path);
        for face in css::parse_font_faces(text) {
            let raw = face.src.trim();
            if raw.is_empty() || raw.starts_with("data:") {
                bad += 1;
                continue;
            }
            // src 里可能带 format("...") 尾巴，只取 url 部分
            let cleaned = strip_url(raw);
            // Kindle KF8 书的 `@font-face` 常被出版社清洗成占位串
            // （`url(XXXXXXXXXXXXXXXX)`、`url(@@@@)`、纯 `local("宋体")`），
            // 这些不是「字体损坏」，直接跳过，不计入 bad，避免诊断噪音。
            if is_placeholder_font_src(&cleaned) {
                continue;
            }
            let path = util::resolve_path(&dir, &cleaned);
            if !seen.insert(path.clone()) {
                continue;
            }
            let Some(bytes) = book.asset_bytes(&path) else {
                bad += 1;
                continue;
            };
            if bytes.is_empty() || bytes.len() > MAX_FONT_BYTES || !fonts::plausible_sfnt(&bytes) {
                bad += 1;
                continue;
            }
            out.push(EmbeddedFace {
                family: face.family,
                path,
                bytes,
            });
        }
    }
    (out, bad)
}

/// 判断 `@font-face` 的 src 是否只是清洗后的占位串（不是真实字体路径）
fn is_placeholder_font_src(src: &str) -> bool {
    let t = src.trim();
    if t.len() < 4 {
        return true;
    }
    // 全是同一个字符反复出现：`XXXX...`、`@@@@`、`****`
    let mut chars = t.chars();
    let first = chars.next().unwrap_or(' ');
    if t.chars().all(|c| c == first) {
        return true;
    }
    // 没有目录分隔、也没有字体扩展名 → 不是书内资源（多为 local("宋体") 之类）
    let lower = t.to_ascii_lowercase();
    let has_sep = t.contains('/') || t.contains('\\');
    let has_ext = [".ttf", ".otf", ".ttc", ".otc", ".woff", ".woff2"]
        .iter()
        .any(|e| lower.ends_with(e));
    !has_sep && !has_ext
}

/// 从 `url(xxx) format("truetype")` 之类的写法里取出路径
fn strip_url(src: &str) -> String {
    let t = src.trim();
    let inner = if let Some(rest) = t.strip_prefix("url(") {
        let rest = rest.trim_start_matches(['"', '\'']);
        match rest.find(['"', '\'']) {
            Some(pos) => rest[..pos].to_string(),
            None => rest.trim_end_matches(')').to_string(),
        }
    } else {
        t.split(['"', '\'']).next().unwrap_or(t).to_string()
    };
    inner.trim().to_string()
}

/// 章节缓存：条数有界，按最近使用淘汰；键为（章节下标，样式指纹）
struct ChapterCache {
    map: HashMap<(usize, u64), (Arc<Chapter>, u64)>,
    clock: u64,
}

impl ChapterCache {
    fn new() -> Self {
        Self {
            map: HashMap::new(),
            clock: 0,
        }
    }

    fn clear(&mut self) {
        self.map.clear();
    }

    fn get(&mut self, k: usize, fp: u64) -> Option<Arc<Chapter>> {
        self.clock += 1;
        let clock = self.clock;
        self.map.get_mut(&(k, fp)).map(|(c, used)| {
            *used = clock;
            c.clone()
        })
    }

    fn put(&mut self, k: usize, fp: u64, c: Arc<Chapter>) {
        self.clock += 1;
        let clock = self.clock;
        self.map.insert((k, fp), (c, clock));
        while self.map.len() > CHAPTER_CACHE_CAP {
            let victim = self
                .map
                .iter()
                .min_by_key(|(_, (_, used))| *used)
                .map(|(k, _)| *k);
            match victim {
                Some(v) => {
                    self.map.remove(&v);
                }
                None => break,
            }
        }
    }
}

/// 本章涉及的图片路径（去重、保持顺序）
///
/// 除块级 `Image / Cover` 外，还必须收集**行内小图**（论坛楼号头像、`block.lead_img`）：
/// 头像在排版层被转成 `Seg.lead` 单独绘制，既不经 `BlockKind::Image` 分支，
/// 也不会进 `missing_images()` 的旧判定，导致纹理永远不加载、只画灰方块。
fn chapter_images(ch: &Chapter) -> Vec<String> {
    chapter_images_range(ch, 0, usize::MAX)
}

/// 本章某个块区间 `[from, to)` 涉及的图片路径（去重、保持顺序）。
///
/// 去重必须用 `HashSet`：知乎合集这类书一章上万个 `<img>`，旧实现用
/// `Vec::iter().any()` 边查边插，是 O(n²) 的字符串比较（上亿次），
/// 单是收集图片路径就能吃掉十几秒。
fn chapter_images_range(ch: &Chapter, from: usize, to: usize) -> Vec<String> {
    // 固定版式：图片全部挂在整页版面上，流式解析出来的块基本是空的。
    // 若不在这里补上，背景大图和插图都不会被解码，整页只剩文字。
    if let Some(fx) = &ch.fixed {
        return fx.image_paths();
    }
    let mut out: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let end = to.min(ch.blocks.len());
    let mut keep = |src: &str, out: &mut Vec<String>, seen: &mut HashSet<String>| {
        if seen.insert(src.to_string()) {
            out.push(src.to_string());
        }
    };
    for b in ch.blocks.iter().take(end).skip(from) {
        if let Some(img) = &b.lead_img {
            keep(&img.src, &mut out, &mut seen);
        }
        if !matches!(b.kind, BlockKind::Image | BlockKind::Cover) {
            continue;
        }
        let Some(img) = &b.image else { continue };
        keep(&img.src, &mut out, &mut seen);
    }
    out
}

/// 分片长度：从 `from` 起排多少块，按「块数上限」与「图片张数上限」双重约束。
///
/// 纯文字章节按 [`CHUNK_BLOCKS`] 取满；图文书（每两三块一张大图）则在
/// 累计到 [`CHUNK_MAX_IMAGES`] 张图时立刻收尾，保证首片解码量可控。
fn chunk_span(ch: &Chapter, from: usize, max_blocks: usize) -> usize {
    let total = ch.blocks.len();
    if from >= total {
        return 0;
    }
    let end = (from + max_blocks).min(total);
    let mut images = 0usize;
    for (i, b) in ch.blocks.iter().enumerate().take(end).skip(from) {
        let has_img = b.lead_img.is_some()
            || (matches!(b.kind, BlockKind::Image | BlockKind::Cover) && b.image.is_some());
        if has_img {
            images += 1;
            if images > CHUNK_MAX_IMAGES && i + 1 - from >= CHUNK_MIN_BLOCKS {
                return i + 1 - from;
            }
        }
    }
    end - from
}

/// 目录拍平为一维列表，便于侧栏渲染
pub fn flatten_toc(epub: &crate::epub::Epub) -> Vec<FlatToc> {    flatten_entries(epub.toc.as_slice())
}

/// 统一书籍抽象（EPUB / 各种单文件格式）的目录拍平。
pub fn flatten_book_toc(book: &Book) -> Vec<FlatToc> {
    flatten_entries(book.toc())
}

fn flatten_entries(entries: &[crate::epub::TocEntry]) -> Vec<FlatToc> {
    let mut out = Vec::new();
    fn walk(entry: &crate::epub::TocEntry, level: usize, out: &mut Vec<FlatToc>) {
        out.push(FlatToc {
            level,
            title: entry.title.clone(),
            spine: entry.spine_index,
            anchor: {
                let a = entry.anchor.trim();
                if a.is_empty() {
                    None
                } else {
                    Some(a.to_string())
                }
            },
        });
        for child in &entry.children {
            walk(child, level + 1, out);
        }
    }
    for e in entries {
        walk(e, 0, &mut out);
    }
    out
}

/// 解码图片：按 `max_edge` 与 [`IMG_MAX_PIXELS`] 双重限制降采样后上传为纹理。
///
/// 返回（原始像素尺寸, 纹理, 估算字节数）。原始尺寸用于排版等比缩放。
fn decode_image(
    ctx: &Context,
    key: &str,
    bytes: &[u8],
    max_edge: u32,
) -> Option<((f32, f32), TextureHandle, u64)> {
    let img = image::load_from_memory(bytes).ok()?;
    let (w, h) = (img.width().max(1), img.height().max(1));
    let (wf, hf) = (w as f32, h as f32);

    let mut scale = (max_edge.max(1) as f32 / wf.max(hf)).min(1.0);
    let px = wf * hf * scale * scale;
    if px > IMG_MAX_PIXELS as f32 {
        scale *= (IMG_MAX_PIXELS as f32 / px).sqrt();
    }
    let (tw, th) = if scale < 0.995 {
        (
            ((wf * scale).round() as u32).max(1),
            ((hf * scale).round() as u32).max(1),
        )
    } else {
        (w, h)
    };

    let rgba = if (tw, th) == (w, h) {
        img.to_rgba8()
    } else {
        image::imageops::resize(&img.to_rgba8(), tw, th, image::imageops::FilterType::Triangle)
    };
    let (cw, ch) = (rgba.width(), rgba.height());
    let color = egui::ColorImage::from_rgba_unmultiplied([cw as usize, ch as usize], rgba.as_raw());
    let tex = ctx.load_texture(key, color, egui::TextureOptions::LINEAR);
    Some(((wf, hf), tex, cw as u64 * ch as u64 * 4))
}

#[allow(dead_code)]
fn _assert_send() {
    fn is_send<T: Send>() {}
    is_send::<Vec2>();
    is_send::<BookMeta>();
}

/// 某几页（含并列栏）需要显示、但 UI 线程尚无纹理的图片路径
pub fn missing_images(doc: &Doc, page: usize, cols: usize, has: &dyn Fn(&str) -> bool) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let end = (page + cols.max(1)).min(doc.pages.len());
    for i in page..end {
        let start = doc.pages[i].seg_start;
        let stop = doc
            .pages
            .get(i + 1)
            .map(|p| p.seg_start)
            .unwrap_or(doc.segs.len());
        for seg in doc.segs.get(start..stop).unwrap_or(&[]) {
            if let pagination::SegKind::Image { path, .. } = &seg.kind {
                if !has(path) && !out.iter().any(|s| s == path) {
                    out.push(path.clone());
                }
            }
            // 行内小图（楼号头像）同样要预取：否则绘制层拿不到纹理，只能画灰方块。
            if let Some(ld) = &seg.lead {
                if !has(&ld.path) && !out.iter().any(|s| s == &ld.path) {
                    out.push(ld.path.clone());
                }
            }
        }
    }
    out
}
