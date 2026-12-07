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
use std::path::{Path, PathBuf};

use crate::epub::{Epub, TocEntry};
use crate::formats;

/// 对话框 / 拖拽 / 命令行共同认可的扩展名（不含 `.lnk`，快捷方式单独处理）。
pub const SUPPORTED_EXTS: &[&str] = &[
    "epub", "txt", "rtf", "htm", "html", "fb2", "fb3", "odt", "pdb", "mobi", "azw3", "cbz", "cbt",
    "cb7", "xps", "chm", "doc", "pdf", "djvu", "djv",
];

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

/// 惰性资源：漫画包动辄几百张图，全量驻留内存会撑爆进程，
/// 所以只保留「路径 → 包内条目名」的映射，真正读取时按需解出并做有上限缓存。
pub enum Lazy {
    Zip {
        path: PathBuf,
        entries: HashMap<String, String>,
    },
    SevenZ {
        path: PathBuf,
        entries: HashMap<String, String>,
    },
    /// CBT：tar 不压缩，直接记「数据偏移 + 长度」，读取时 seek 定位。
    Tar {
        path: PathBuf,
        entries: HashMap<String, (u64, usize)>,
    },
    /// PDF：不预渲染，只记「资源键 → 页序号」，翻到该页时调 pdfium 渲染成 PNG。
    Pdf {
        path: PathBuf,
        entries: HashMap<String, usize>,
    },
    /// DjVu：同样按需渲染，通过外部 ddjvu.exe 转 PPM 再编码 PNG。
    Djvu {
        path: PathBuf,
        entries: HashMap<String, usize>,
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
            Lazy::SevenZ { path, entries } => {
                let name = entries.get(key)?;
                let mut want = name.clone();
                let mut got: Option<Vec<u8>> = None;
                let mut sz = sevenz_rust::SevenZReader::open(path, sevenz_rust::Password::empty())
                    .ok()?;
                let _ = sz.for_each_entries(
                    &mut |entry: &sevenz_rust::SevenZArchiveEntry,
                          reader: &mut dyn std::io::Read|
                          -> Result<bool, sevenz_rust::Error> {
                        if entry.name() == want {
                            let mut buf = Vec::new();
                            std::io::Read::read_to_end(reader, &mut buf)?;
                            got = Some(buf);
                            Ok(false)
                        } else {
                            Ok(true)
                        }
                    },
                );
                let _ = &mut want;
                got
            }
            Lazy::Pdf { path, entries } => {
                let page = *entries.get(key)?;
                formats::pdf::render_page(path, page).ok()
            }
            Lazy::Djvu { path, entries } => {
                let page = *entries.get(key)?;
                formats::djvu::render_page(path, page).ok()
            }
        }
    }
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
    /// 大包惰性读取（漫画包）
    pub lazy: Option<Lazy>,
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
            "txt" | "rtf" | "htm" | "html" | "fb2" | "fb3" | "odt" | "pdb" | "mobi" | "azw3"
            | "cbz" | "cbt" | "cb7" | "xps" | "chm" | "doc" | "pdf" | "djvu" | "djv" => {
                formats::open(&real, &ext).map(Book::Flat)
            }
            "lnk" => {
                // resolve 已展开，理论上到不了这里
                let p = crate::lnk::resolve(&real)?;
                Book::open(&p)
            }
            other => {
                if let Some((_, reason)) = PENDING_EXTS.iter().find(|(e, _)| *e == other) {
                    return Err(format!(
                        "暂不支持 {} 格式：{reason}。当前支持：{}。",
                        other.to_uppercase(),
                        SUPPORTED_EXTS.join(" / ")
                    ));
                }
                // 没有扩展名或扩展名不认识：按文件头猜一次，猜不出再报错
                if let Some(guess) = sniff(&real) {
                    return Book::open(&real.with_extension(guess));
                }
                Err(format!(
                    "不支持的文件类型「{}」：当前支持 {} 以及 .lnk 快捷方式。",
                    if other.is_empty() { "无扩展名" } else { other },
                    SUPPORTED_EXTS.join(" / ")
                ))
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

    /// manifest 只对 EPUB 有意义（书内 CSS / 字体收集用）。
    pub fn manifest(&self) -> &[(String, String, String)] {
        match self {
            Book::Epub(e) => &e.manifest,
            Book::Flat(_) => &[],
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
    if head.starts_with(b"PK\x03\x04") {
        return Some("cbz");
    }
    if head.starts_with(b"BOOKMOBI") || head.len() >= 68 && &head[60..68] == b"BOOKMOBI" {
        return Some("mobi");
    }
    if head.starts_with(b"7z\xBC\xAF\x27\x1C") {
        return Some("cb7");
    }
    if head.starts_with("<?xml".as_bytes()) {
        return Some("fb2");
    }
    // PDF 规范要求文件头为 "%PDF-"（个别生成器前面会垫少量垃圾字节，这里只认文件开头）
    if head.starts_with(b"%PDF-") {
        return Some("pdf");
    }
    // DjVu 是 IFF 容器：`AT&T` + `FORM` + 长度 + `DJVU`/`DJVM`；`AT&T` 前缀可省略
    let iff = if head.starts_with(b"AT&T") {
        Some(4usize)
    } else if head.starts_with(b"FORM") {
        Some(0usize)
    } else {
        None
    };
    if let Some(at) = iff {
        if head.len() >= at + 12
            && &head[at..at + 4] == b"FORM"
            && matches!(&head[at + 8..at + 12], b"DJVU" | b"DJVM" | b"DJVI")
        {
            return Some("djvu");
        }
    }
    None
}
