//! PDF：运行时动态加载 `pdfium.dll`，把每一页渲染成位图。
//!
//! 这里**不**做编译期链接，也**不**引入任何第三方 PDF 渲染 crate：
//! `pdfium.dll` 由 [`libloading`] 在运行时按需加载（见 [`api`]），加载失败时
//! 只返回中文提示，绝不 panic。渲染出的每页 PNG 走和 CBZ 漫画完全相同的
//! 「图片页」管线：章节 = `<img>`，图片按需渲染 + 有上限缓存（[`crate::book::Lazy`]），
//! 因此单双栏、翻页、目录、进度、位置记忆全部复用既有实现。
//!
//! dll 查找顺序（找到第一个就用）：
//! 1. 环境变量 `EPUBRUST_PDFIUM_DLL`（完整路径，调试/自定义部署用）
//! 2. 程序所在目录（`Epub Reader.exe` 同级的 `pdfium.dll`）
//! 3. 当前工作目录（`cargo run` / 开发者场景）
//!
//! 注意：程序**只**用随包分发的 pdfium.dll，不会去 `C:\Windows\WinSxS`
//! 找系统内部的旧版本（版本不匹配时 ABI 会直接崩）。

use std::collections::HashMap;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::book::{FlatBook, Lazy};
use crate::formats::{self, Builder};
use crate::util;

/// pdfium 的文档 / 页面 / 位图句柄都是不透明指针。
type Doc = *mut c_void;
type Page = *mut c_void;
type Bitmap = *mut c_void;

/// 位图格式常量：`FPDFBitmap_BGRA`（每像素 4 字节，B,G,R,A）
const BITMAP_BGRA: i32 = 4;
/// 渲染标志：`FPDF_ANNOT`（把注释一起画上，避免批注页显示不全）
const RENDER_ANNOT: i32 = 0x01;
/// 渲染目标宽度（像素）：A4 约等于 140 dpi，清晰度和内存的折中
const TARGET_WIDTH: f32 = 1100.0;
/// 单页像素上限（防止极端大页面吃光内存）
const MAX_PIXELS: f32 = 24_000_000.0;

/// `FPDF_LIBRARY_CONFIG`（按 version = 2 的布局声明）。
///
/// 后面两个字段是 pdfium 新版追加的（platform / renderer_type），
/// 声明成 0 一起传进去即可：version = 2 时 pdfium 不会去读它们。
#[repr(C)]
struct LibraryConfig {
    version: i32,
    user_font_paths: *const *const std::os::raw::c_char,
    isolate: *mut c_void,
    v8_embedder_slot: u32,
    platform: *mut c_void,
    renderer_type: *mut c_void,
}

type InitFn = unsafe extern "C" fn(*const LibraryConfig);
type LoadMem64 = unsafe extern "C" fn(*const c_void, usize, *const std::os::raw::c_char) -> Doc;
type LoadMem32 = unsafe extern "C" fn(*const c_void, i32, *const std::os::raw::c_char) -> Doc;

/// `FPDF_LoadMemDocument` 的两种签名（新版是 64 位长度，老版是 int）。
enum LoadMem {
    V64(LoadMem64),
    V32(LoadMem32),
}

/// 已解析出来的 pdfium 函数表；`_lib` 必须和函数指针同寿。
struct Api {
    _lib: libloading::Library,
    path: PathBuf,
    init: InitFn,
    load_mem: LoadMem,
    page_count: unsafe extern "C" fn(Doc) -> i32,
    load_page: unsafe extern "C" fn(Doc, i32) -> Page,
    close_page: unsafe extern "C" fn(Page),
    close_doc: unsafe extern "C" fn(Doc),
    page_w: unsafe extern "C" fn(Page) -> f32,
    page_h: unsafe extern "C" fn(Page) -> f32,
    bitmap_create_ex: unsafe extern "C" fn(i32, i32, i32, *mut c_void, i32) -> Bitmap,
    bitmap_fill_rect: unsafe extern "C" fn(Bitmap, i32, i32, i32, i32, u32),
    render: unsafe extern "C" fn(Bitmap, Page, i32, i32, i32, i32, i32, i32),
    bitmap_destroy: unsafe extern "C" fn(Bitmap),
    last_error: unsafe extern "C" fn() -> u32,
}

// 函数指针与 Library 都是线程安全的，符号解析完就不再变动。
unsafe impl Send for Api {}
unsafe impl Sync for Api {}

static API: OnceLock<Result<Api, String>> = OnceLock::new();

/// 取得（首次调用时加载）pdfium 函数表。
fn api() -> Result<&'static Api, String> {
    API.get_or_init(load_api)
        .as_ref()
        .map_err(|e| e.clone())
}

/// 候选项：dll 路径 + 显示给用户的来源说明。
fn candidates() -> Vec<(PathBuf, &'static str)> {
    let mut out: Vec<(PathBuf, &'static str)> = Vec::new();
    if let Ok(p) = std::env::var("EPUBRUST_PDFIUM_DLL") {
        if !p.trim().is_empty() {
            out.push((PathBuf::from(p.trim()), "环境变量 EPUBRUST_PDFIUM_DLL"));
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            out.push((dir.join("pdfium.dll"), "程序目录"));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        out.push((cwd.join("pdfium.dll"), "当前工作目录"));
    }
    out
}

fn load_api() -> Result<Api, String> {
    let mut tried: Vec<String> = Vec::new();
    for (path, from) in candidates() {
        tried.push(format!("{}（{}）", path.display(), from));
        if !path.is_file() {
            continue;
        }
        let lib = match unsafe { libloading::Library::new(&path) } {
            Ok(l) => l,
            Err(e) => {
                tried.push(format!("  加载失败：{e}"));
                continue;
            }
        };
        match unsafe { resolve(lib, path.clone()) } {
            Ok(api) => {
                // 初始化 pdfium（进程内只做一次；Library 常驻静态，无需 DestroyLibrary）
                let cfg = LibraryConfig {
                    version: 2,
                    user_font_paths: std::ptr::null(),
                    isolate: std::ptr::null_mut(),
                    v8_embedder_slot: 0,
                    platform: std::ptr::null_mut(),
                    renderer_type: std::ptr::null_mut(),
                };
                unsafe { (api.init)(&cfg) };
                return Ok(api);
            }
            Err(e) => tried.push(format!("  符号解析失败：{e}")),
        }
    }
    Err(format!(
        "未找到可用的 pdfium.dll，PDF 无法渲染。\n\
         请把 pdfium.dll（Windows x64 版，来自 bblanchon/pdfium-binaries）放到程序目录，\
         或用环境变量 EPUBRUST_PDFIUM_DLL 指定完整路径。\n\
         已查找：{}",
        tried.join(" / ")
    ))
}

unsafe fn resolve(lib: libloading::Library, path: PathBuf) -> Result<Api, String> {
    // 逐个按真实签名取符号：签名对不上就等于拿到错误的函数指针，
    // 所以每一种都要写明类型，不能用统一的占位签名。
    // T 都是函数指针类型，天然满足 Copy，加约束即可解引用 Symbol。
    unsafe fn pf<T: Copy>(lib: &libloading::Library, name: &[u8]) -> Result<T, String> {
        let s = lib
            .get::<T>(name)
            .map_err(|e| format!("{}：{e}", String::from_utf8_lossy(name)))?;
        Ok(*s)
    }

    let init: InitFn = unsafe { pf(&lib, b"FPDF_InitLibraryWithConfig\0")? };
    let load_mem = match unsafe { pf::<LoadMem64>(&lib, b"FPDF_LoadMemDocument64\0") } {
        Ok(f) => LoadMem::V64(f),
        Err(_) => LoadMem::V32(unsafe { pf::<LoadMem32>(&lib, b"FPDF_LoadMemDocument\0")? }),
    };
    let page_count = unsafe { pf(&lib, b"FPDF_GetPageCount\0")? };
    let load_page = unsafe { pf(&lib, b"FPDF_LoadPage\0")? };
    let close_page = unsafe { pf(&lib, b"FPDF_ClosePage\0")? };
    let close_doc = unsafe { pf(&lib, b"FPDF_CloseDocument\0")? };
    let page_w = unsafe { pf(&lib, b"FPDF_GetPageWidthF\0")? };
    let page_h = unsafe { pf(&lib, b"FPDF_GetPageHeightF\0")? };
    let bitmap_create_ex = unsafe { pf(&lib, b"FPDFBitmap_CreateEx\0")? };
    let bitmap_fill_rect = unsafe { pf(&lib, b"FPDFBitmap_FillRect\0")? };
    let render = unsafe { pf(&lib, b"FPDF_RenderPageBitmap\0")? };
    let bitmap_destroy = unsafe { pf(&lib, b"FPDFBitmap_Destroy\0")? };
    let last_error = unsafe { pf(&lib, b"FPDF_GetLastError\0")? };

    Ok(Api {
        _lib: lib,
        path,
        init,
        load_mem,
        page_count,
        load_page,
        close_page,
        close_doc,
        page_w,
        page_h,
        bitmap_create_ex,
        bitmap_fill_rect,
        render,
        bitmap_destroy,
        last_error,
    })
}

/// 打开 PDF：每页一个章节，页面图片按需渲染。
pub fn open(path: &Path) -> Result<FlatBook, String> {
    let pages = page_count(path)?;
    if pages <= 0 {
        return Err("PDF 里没有页面（文件可能是空白的或结构异常）".to_string());
    }
    let mut b = Builder::new("PDF", util::file_stem(&path.display().to_string()));
    let mut entries: HashMap<String, usize> = HashMap::new();
    for i in 0..pages {
        let key = formats::asset_key(i + 1, "page.png");
        entries.insert(key.clone(), i);
        b.chapter(page_title(i), 0, formats::image_page_html(&key));
    }
    b.lazy(Lazy::Pdf {
        path: path.to_path_buf(),
        entries,
    });
    b.finish(path)
}

/// 当前实际加载的 pdfium.dll 路径（自检用来核对随包分发的是哪一份）。
pub fn dll_path() -> Option<PathBuf> {
    api().ok().map(|a| a.path.clone())
}

/// 页数（顺带完成一次「dll 能否加载」的检查，缺失时立刻给出中文提示）。
pub fn page_count(path: &Path) -> Result<usize, String> {
    let api = api()?;
    let bytes = std::fs::read(path).map_err(|e| format!("读取 PDF 失败：{e}"))?;
    let doc = unsafe { open_doc(api, &bytes)? };
    let n = unsafe { (api.page_count)(doc) };
    unsafe { (api.close_doc)(doc) };
    if n <= 0 {
        return Err(format!(
            "PDF 解析失败（{}）：文件可能已损坏、不是真正的 PDF，或使用了不支持的加密方式",
            err_text(unsafe { (api.last_error)() })
        ));
    }
    Ok(n as usize)
}

unsafe fn open_doc(api: &Api, bytes: &[u8]) -> Result<Doc, String> {
    let doc = unsafe {
        match api.load_mem {
            LoadMem::V64(f) => f(
                bytes.as_ptr() as *const c_void,
                bytes.len(),
                std::ptr::null(),
            ),
            LoadMem::V32(f) => {
                if bytes.len() > i32::MAX as usize {
                    return Err("PDF 文件过大（超过 2 GiB），当前版本无法打开".to_string());
                }
                f(
                    bytes.as_ptr() as *const c_void,
                    bytes.len() as i32,
                    std::ptr::null(),
                )
            }
        }
    };
    if doc.is_null() {
        let code = unsafe { (api.last_error)() };
        return Err(match code {
            4 => "PDF 已加密，需要打开密码（当前版本不支持带密码的 PDF）".to_string(),
            3 => "PDF 格式错误：文件头或文档结构不完整".to_string(),
            2 => "PDF 文件读取失败：文件可能被占用或已损坏".to_string(),
            other => format!("PDF 打开失败（pdfium 错误码 {other}）"),
        });
    }
    Ok(doc)
}

fn err_text(code: u32) -> String {
    match code {
        0 => "无错误".to_string(),
        2 => "文件读取错误".to_string(),
        3 => "格式错误".to_string(),
        4 => "需要密码".to_string(),
        5 => "安全策略限制".to_string(),
        6 => "页面错误".to_string(),
        other => format!("错误码 {other}"),
    }
}

/// 把第 `index` 页（0 起）渲染成 PNG 字节。
pub fn render_page(path: &Path, index: usize) -> Result<Vec<u8>, String> {
    let api = api()?;
    let bytes = std::fs::read(path).map_err(|e| format!("读取 PDF 失败：{e}"))?;
    let doc = unsafe { open_doc(api, &bytes)? };
    let page = unsafe { (api.load_page)(doc, index as i32) };
    if page.is_null() {
        unsafe { (api.close_doc)(doc) };
        return Err(format!("PDF 第 {} 页渲染失败：页面无法打开", index + 1));
    }
    let w = unsafe { (api.page_w)(page) };
    let h = unsafe { (api.page_h)(page) };
    let (pw, ph) = fit(w, h);
    let mut buf = vec![0u8; pw as usize * ph as usize * 4];
    let bitmap = unsafe {
        (api.bitmap_create_ex)(
            pw,
            ph,
            BITMAP_BGRA,
            buf.as_mut_ptr() as *mut c_void,
            pw * 4,
        )
    };
    if bitmap.is_null() {
        unsafe {
            (api.close_page)(page);
            (api.close_doc)(doc);
        }
        return Err("PDF 渲染失败：无法创建位图（内存不足？）".to_string());
    }
    unsafe {
        (api.bitmap_fill_rect)(bitmap, 0, 0, pw, ph, 0xFFFF_FFFF);
        (api.render)(bitmap, page, 0, 0, pw, ph, 0, RENDER_ANNOT);
        (api.bitmap_destroy)(bitmap);
        (api.close_page)(page);
        (api.close_doc)(doc);
    }
    // pdfium 给的是 BGRA：转成 RGBA 再编码 PNG
    for px in buf.chunks_exact_mut(4) {
        px.swap(0, 2);
        px[3] = 255;
    }
    encode_png(&buf, pw, ph)
}

/// 按目标宽度等比缩放，同时守住单页像素上限。
fn fit(w: f32, h: f32) -> (i32, i32) {
    let (w, h) = if w.is_finite() && h.is_finite() && w > 1.0 && h > 1.0 {
        (w, h)
    } else {
        (595.0, 842.0) // 页面尺寸异常时按 A4 兜底
    };
    let mut scale = TARGET_WIDTH / w;
    if h * scale > 6000.0 {
        scale = 6000.0 / h;
    }
    while (w * scale) * (h * scale) > MAX_PIXELS && scale > 0.05 {
        scale *= 0.9;
    }
    (
        ((w * scale).round() as i32).max(1),
        ((h * scale).round() as i32).max(1),
    )
}

/// RGB/RGBA 原始像素 → PNG。
pub fn encode_png(rgba: &[u8], w: i32, h: i32) -> Result<Vec<u8>, String> {
    use image::ImageEncoder;
    let mut out: Vec<u8> = Vec::with_capacity(rgba.len() / 8 + 1024);
    let enc = image::codecs::png::PngEncoder::new(&mut out);
    enc.write_image(
        rgba,
        w as u32,
        h as u32,
        image::ExtendedColorType::Rgba8,
    )
    .map_err(|e| format!("页面图片编码失败：{e}"))?;
    Ok(out)
}

fn page_title(i: usize) -> String {
    format!("第 {} 页", i + 1)
}
