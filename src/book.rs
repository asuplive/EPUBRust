//! 统一的「书」抽象。
//!
//! 阅读器只认 [`Book`]：不管是 EPUB 还是 TXT / MOBI / CBZ 等格式，都能给出
//! 同一套东西——spine（章节顺序）、目录、封面、按路径取资源字节。
//! 这样后台线程（`bg.rs`）与界面（`app.rs`）里的分页、双栏、主题、快捷键、
//! 目录、进度、位置记忆全部无需区分格式，新增格式也不会另起渲染体系。
//!
//! * EPUB：直接包装 [`crate::epub::Epub`]，行为与旧版本完全一致。
//! * 其余格式：由 [`crate::formats`] 统一转成 [`FlatBook`]——章节 = 一段 HTML，
//!   图片等资源 = 一张「路径 → 字节」表，之后走的还是 `html::parse_chapter`
//!   与 `pagination::build_doc_range`。

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::epub::{Epub, TocEntry};
use crate::formats;

/// 对话框 / 拖拽 / 命令行共同认可的扩展名（不含 `.lnk`，快捷方式单独处理）。
///
/// 0.3.4 起收敛为 EPUB / TXT / MOBI / AZW3 四种：PDF、DjVu、漫画包、CHM、DOC、
/// XPS、FB2/FB3/ODT/RTF/HTML 等一律不再支持，换来零外部组件、单文件发行。
pub const SUPPORTED_EXTS: &[&str] = &["epub", "txt", "mobi", "azw3"];

/// 明确「暂不支持」的电子书格式（避免用户拖进来只有一句“格式不对”）。
const PENDING_EXTS: &[(&str, &str)] = &[
    (
        "azw",
        "AZW 是早期 Kindle 的 DRM 封装，加密书籍需要解密密钥，当前版本不做 DRM 解密",
    ),
    (
        "kfx",
        "KFX 是 Kindle 的新式容器，需要专有 DRM 组件才能解包",
    ),
    (
        "lit",
        "LIT 是微软 Reader 的格式（微软已停止支持），暂无解码实现",
    ),
];

/// 惰性资源：只保留「路径 → 容器内条目名」的映射，真正读取时按需解出并做有上限缓存。
///
/// 0.3.4 起漫画包 / PDF / DjVu 已移除，SevenZ、Pdf、Djvu 三种惰性来源随之删除，
/// 连带去掉 sevenz-rust / libloading 依赖。
#[allow(dead_code)]
pub enum Lazy {
    Zip {
        path: PathBuf,
        entries: HashMap<String, String>,
    },
    /// tar 不压缩，直接记「数据偏移 + 长度」，读取时 seek 定位。
    Tar {
        path: PathBuf,
        entries: HashMap<String, (u64, usize)>,
    },
}

impl Lazy {
    fn read(&self, key: &str) -> Option<Vec<u8>> {
        match self {
            Lazy::Zip { path, entries } => {
                let name = entries.get(key)?;
                let file = std::fs::File::open(path).ok()?;
                let mut zip = zip::ZipArchive::new(file).ok()?;
                let mut entry = zip.by_name(name).ok()?;
                let mut buf = Vec::with_capacity(entry.size() as usize);
                std::io::Read::read_to_end(&mut entry, &mut buf).ok()?;
                Some(buf)
            }
            Lazy::Tar { path, entries } => {
                let (offset, len) = *entries.get(key)?;
                use std::io::{Read, Seek, SeekFrom};
                let mut f = std::fs::File::open(path).ok()?;
                f.seek(SeekFrom::Start(offset)).ok()?;
                let mut buf = vec![0u8; len];
                f.read_exact(&mut buf).ok()?;
                Some(buf)
            }
        }
    }
}

/// 超大 TXT 的惰性正文源。
///
/// 打开几千万行的巨型 TXT 时，绝不把整本转成 HTML block 树（那样会瞬间吃掉数 GB
/// 内存、界面直接卡死）。这里只在打开阶段流式扫一遍文件，记下每个分片在原始
/// 文件里的字节区间；真正要显示某一章时，才按区间 seek 读取并现场转成 HTML。
#[derive(Clone)]
pub struct TxtSource {
    /// 原始 TXT 路径（按需 seek 读取）
    pub path: PathBuf,
    /// 与 spine 对齐的每章字节区间 `[start, end)`（按 UTF-8 行边界切，绝不切在字符中间）
    pub ranges: Vec<(u64, u64)>,
    /// 文件总字节数（进度条用）
    pub total: u64,
}

/// 非 EPUB 格式统一转换后的「扁平书」。
pub struct FlatBook {
    /// 格式显示名（TXT / MOBI / CBZ …）
    pub format: &'static str,
    pub path: String,
    pub title: String,
    pub author: String,
    /// 章节资源键（`ch0`、`ch1`…），顺序即阅读顺序
    pub spine: Vec<String>,
    /// 与 `spine` 对齐的章节标题（目录、页眉用）
    pub titles: Vec<String>,
    pub toc: Vec<TocEntry>,
    pub cover: Option<Vec<u8>>,
    /// 资源表：章节 HTML 与体积可控的图片
    pub files: HashMap<String, Vec<u8>>,
    /// 资源清单（路径、媒体类型、属性），供书内 CSS / 字体收集复用 EPUB 的管线。
    ///
    /// MOBI/AZW3 的样式与内嵌字体原本藏在 PDB 记录里，格式层解析后把它们登记成
    /// 虚拟的 `res/style0001.css`、`res/font/f0001.ttf`，这里给出清单，
    /// `bg.rs` 的 `collect_css` / `collect_fonts` 就能按与 EPUB 相同的方式读取。
    pub manifest: Vec<(String, String, String)>,
    /// 渲染档案：KF8 / Mobi7 决定 Kindle 私有 `@media` 分支的取舍
    pub media: crate::css::MediaProfile,
    /// 大包惰性读取（漫画包）
    pub lazy: Option<Lazy>,
    /// 超大 TXT 的惰性正文源（有值时 `files` 里不放大段正文，按区间现读）
    pub txt_src: Option<TxtSource>,
    /// 惰性资源的缓存占用（超过上限整表回收）
    pub(crate) cache_bytes: usize,
}

/// 惰性资源缓存上限：64 MiB，足够放一本漫画的当前附近若干页。
const LAZY_CACHE_CAP: usize = 64 * 1024 * 1024;

impl FlatBook {
    pub fn read(&mut self, key: &str) -> Option<Vec<u8>> {
        if let Some(v) = self.files.get(key) {
            return Some(v.clone());
        }
        // 超大 TXT：按字节区间现读现转，只解析当前章，内存与耗时都与全书体积无关。
        if let Some(src) = self.txt_src.as_ref() {
            if let Some(rest) = key.strip_prefix("ch") {
                if let Ok(idx) = rest.parse::<usize>() {
                    if let Some(&(start, end)) = src.ranges.get(idx) {
                        return read_txt_range(&src.path, start, end).map(|s| s.into_bytes());
                    }
                }
            }
        }
        let bytes = self.lazy.as_ref()?.read(key)?;
        if bytes.len() <= LAZY_CACHE_CAP {
            if self.cache_bytes + bytes.len() > LAZY_CACHE_CAP {
                // 只保留章节 HTML，图片缓存整体回收
                self.files.retain(|k, _| k.starts_with("ch"));
                self.cache_bytes = 0;
            }
            self.cache_bytes += bytes.len();
            self.files.insert(key.to_string(), bytes.clone());
        }
        Some(bytes)
    }
}

/// 从原始 TXT 读取一个章节字节区间，现场转成段落 HTML。
///
/// `start`/`end` 是在打开阶段按换行边界算好的，因此不会把 UTF-8 汉字切在中间。
fn read_txt_range(path: &Path, start: u64, end: u64) -> Option<String> {
    if end < start || end - start > 16 * 1024 * 1024 {
        return None; // 单章上限 16 MiB，异常区间直接拒绝
    }
    let mut f = std::fs::File::open(path).ok()?;
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = vec![0u8; (end - start) as usize];
    f.read_exact(&mut buf).ok()?;
    let text = crate::util::decode_text(&buf);
    Some(crate::formats::text_to_html(&text))
}

/// 阅读器持有的书。
pub enum Book {
    Epub(Epub),
    Flat(FlatBook),
}

impl Book {
    /// 打开任意受支持的电子书；失败时返回中文原因。
    pub fn open(path: &Path) -> Result<Book, String> {
        // 快捷方式先还原到真实目标（命令行 / 拖拽 / 最近列表都走这里）
        let real: PathBuf = if crate::lnk::is_lnk(path) {
            crate::lnk::resolve(path)?
        } else {
            path.to_path_buf()
        };
        if !real.exists() {
            return Err(format!("文件不存在：{}", real.display()));
        }
        let ext = real
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        match ext.as_str() {
            "epub" => Epub::open(&real).map(Book::Epub),
            "txt" | "mobi" | "azw3" => formats::open(&real, &ext).map(Book::Flat),
            // 旧版支持过、现已移除的格式：给出明确说明，而不是笼统的“格式不对”
            "pdf" | "djvu" | "djv" | "xps" | "chm" | "doc" | "cbz" | "cbt" | "cb7" | "fb2"
            | "fb3" | "odt" | "rtf" | "htm" | "html" | "pdb" => {
                return Err(format!(
                    "0.3.4 起已取消 {} 格式支持，现在只支持 {}。",
                    ext.to_uppercase(),
                    SUPPORTED_EXTS.join(" / ")
                ))
            }
            "lnk" => {
                // resolve 已展开，理论上到不了这里
                let p = crate::lnk::resolve(&real)?;
                Book::open(&p)
            }
            other => {
                // 明确「暂不支持的电子书容器」（AZW/KFX/LIT）仍给专门原因，
                // 它们是有结构的封装格式，当纯文本读只会得到乱码。
                if let Some((_, reason)) = PENDING_EXTS.iter().find(|(e, _)| *e == other) {
                    return Err(format!(
                        "暂不支持 {} 格式：{reason}。当前支持：{}。",
                        other.to_uppercase(),
                        SUPPORTED_EXTS.join(" / ")
                    ));
                }
                // 没有扩展名或扩展名不认识：先按文件头猜一次（MOBI 等）。
                if let Some(guess) = sniff(&real) {
                    return Book::open(&real.with_extension(guess));
                }
                // 其余一律按纯文本读取（0.4.5 起不再卡死在四个白名单后缀上）。
                // .log / .md / .text / .ini / 无后缀等「本质是文本」的文件都能打开；
                // 真正的二进制会在 plain::open_txt 里由 looks_binary 明确拒绝，
                // 不会退化为满屏乱码。这样既覆盖了「后缀非标准 txt」的文本，
                // 又不会让 exe/zip 之类被误当成书。
                formats::open(&real, "txt")
                    .map(Book::Flat)
                    .map_err(|e| format!("按纯文本打开「{}」失败：{e}",
                        if other.is_empty() { "无扩展名文件" } else { other }))
            }
        }
    }

    pub fn format_name(&self) -> &'static str {
        match self {
            Book::Epub(_) => "EPUB",
            Book::Flat(b) => b.format,
        }
    }

    pub fn spine(&self) -> &[String] {
        match self {
            Book::Epub(e) => &e.spine,
            Book::Flat(b) => &b.spine,
        }
    }

    pub fn spine_len(&self) -> usize {
        self.spine().len()
    }

    pub fn title(&self) -> &str {
        match self {
            Book::Epub(e) => &e.title,
            Book::Flat(b) => &b.title,
        }
    }

    pub fn author(&self) -> &str {
        match self {
            Book::Epub(e) => &e.author,
            Book::Flat(b) => &b.author,
        }
    }

    pub fn toc(&self) -> &[TocEntry] {
        match self {
            Book::Epub(e) => &e.toc,
            Book::Flat(b) => &b.toc,
        }
    }

    /// 资源清单：EPUB 来自 OPF manifest；扁平格式（MOBI/AZW3）由格式层解析时登记。
    pub fn manifest(&self) -> &[(String, String, String)] {
        match self {
            Book::Epub(e) => &e.manifest,
            Book::Flat(b) => &b.manifest,
        }
    }

    /// 样式渲染档案：决定 `@media amzn-kf8` / `@media amzn-mobi` 谁生效。
    pub fn media_profile(&self) -> crate::css::MediaProfile {
        match self {
            Book::Epub(_) => crate::css::MediaProfile::Screen,
            Book::Flat(b) => b.media,
        }
    }

    /// 取走封面字节（打开时一次性送给界面做纹理，之后不再驻留）。
    pub fn take_cover(&mut self) -> Option<Vec<u8>> {
        match self {
            Book::Epub(e) => e.cover.take(),
            Book::Flat(b) => b.cover.take(),
        }
    }

    /// 按资源路径读取字节。EPUB 走 zip，其余格式走内存表 / 惰性解包。
    pub fn read_file(&mut self, path: &str) -> Option<Vec<u8>> {
        match self {
            Book::Epub(e) => e.read_file(path),
            Book::Flat(b) => b.read(path),
        }
    }

    /// 章节标题：优先目录标题，其次章节自带标题，最后用文件名。
    pub fn chapter_title(&self, index: usize) -> String {
        match self {
            Book::Epub(e) => e.chapter_title(index),
            Book::Flat(b) => {
                if let Some(t) = b.titles.get(index) {
                    if !t.trim().is_empty() {
                        return t.clone();
                    }
                }
                match b.spine.get(index) {
                    Some(href) => crate::util::file_stem(href),
                    None => "正文".to_string(),
                }
            }
        }
    }
}

/// 该扩展名是否属于「明确暂不支持」的电子书格式，返回中文原因。
pub fn unsupported_hint(ext: &str) -> Option<&'static str> {
    PENDING_EXTS
        .iter()
        .find(|(e, _)| e.eq_ignore_ascii_case(ext))
        .map(|(_, reason)| *reason)
}

/// 文件头能否认出是受支持的电子书容器（用于无扩展名 / 扩展名不认识的情况）。
pub fn looks_like_book(path: &Path) -> bool {
    if crate::epub::looks_like_epub(path) {
        return true;
    }
    sniff(path).is_some()
}

/// 按文件头猜测扩展名（用于「拖进来的文件没扩展名」的情况）。
fn sniff(path: &Path) -> Option<&'static str> {
    let head = {
        let mut f = std::fs::File::open(path).ok()?;
        let mut buf = [0u8; 16];
        let n = std::io::Read::read(&mut f, &mut buf).ok()?;
        buf[..n].to_vec()
    };
    if head.starts_with(b"BOOKMOBI") || head.len() >= 68 && &head[60..68] == b"BOOKMOBI" {
        return Some("mobi");
    }
    None
}
