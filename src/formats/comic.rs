//! 漫画包：CBZ（zip）、CBT（tar）、CB7（7z）。
//!
//! 结构与阅读方式完全一致：包内每张图片就是一页，按自然顺序（`page2` 在
//! `page10` 之前）排列，每页生成一个只含 `<img>` 的章节。图片本身**不预读**，
//! 只登记「资源键 → 包内条目名」，真正翻到该页时才从包里解出（见
//! [`crate::book::Lazy`]），因此几百页的漫画也不会一次性占满内存。

use std::collections::HashMap;
use std::path::Path;

use crate::book::{FlatBook, Lazy};
use crate::formats::{self, Builder};
use crate::util;

/// CBZ：zip 容器。
pub fn open_zip(path: &Path) -> Result<FlatBook, String> {
    let zip = formats::open_zip_archive(path)?;
    let pages = page_list(formats::zip_names(&zip));
    if pages.is_empty() {
        return Err("压缩包里没有图片：CBZ 需要包含 jpg / jpeg / png / gif / webp / bmp".to_string());
    }
    let mut b = Builder::new("CBZ", title_of(path));
    let mut entries: HashMap<String, String> = HashMap::new();
    for (i, name) in pages.iter().enumerate() {
        let key = formats::asset_key(i + 1, name);
        entries.insert(key.clone(), name.clone());
        b.chapter(page_title(i), 0, page_html(&key));
    }
    b.lazy(Lazy::Zip {
        path: path.to_path_buf(),
        entries,
    });
    b.finish(path)
}

/// CBT：tar 容器（不压缩的 tar，直接解析 512 字节头）。
pub fn open_tar(path: &Path) -> Result<FlatBook, String> {
    let pages = tar_pages(path)?;
    if pages.is_empty() {
        return Err("tar 包里没有图片：CBT 需要包含 jpg / jpeg / png / gif / webp / bmp".to_string());
    }
    let mut b = Builder::new("CBT", title_of(path));
    let mut entries: HashMap<String, (u64, usize)> = HashMap::new();
    for (i, (name, offset, len)) in pages.iter().enumerate() {
        let key = formats::asset_key(i + 1, name);
        entries.insert(key.clone(), (*offset, *len));
        b.chapter(page_title(i), 0, page_html(&key));
    }
    b.lazy(Lazy::Tar {
        path: path.to_path_buf(),
        entries,
    });
    b.finish(path)
}

/// CB7：7z 容器（纯 Rust sevenz-rust，不依赖 7z.dll / 7z.exe）。
pub fn open_7z(path: &Path) -> Result<FlatBook, String> {
    let mut names: Vec<String> = Vec::new();
    let mut reader = sevenz_rust::SevenZReader::open(path, sevenz_rust::Password::empty())
        .map_err(|e| format!("7z 包解析失败（可能已损坏或加密）：{e}"))?;
    let mut err: Option<String> = None;
    let res = reader.for_each_entries(&mut |entry: &sevenz_rust::SevenZArchiveEntry,
                                               _data: &mut dyn std::io::Read|
                                               -> Result<bool, sevenz_rust::Error> {
        if entry.is_directory() {
            return Ok(true);
        }
        names.push(entry.name().replace('\\', "/"));
        Ok(true)
    });
    if let Err(e) = res {
        err = Some(format!("{e}"));
    }
    if names.is_empty() {
        return Err(match err {
            Some(e) => format!("7z 包读取失败：{e}"),
            None => "7z 包里没有文件".to_string(),
        });
    }
    let pages = page_list(names);
    if pages.is_empty() {
        return Err("7z 包里没有图片：CB7 需要包含 jpg / jpeg / png / gif / webp / bmp".to_string());
    }
    let mut b = Builder::new("CB7", title_of(path));
    let mut entries: HashMap<String, String> = HashMap::new();
    for (i, name) in pages.iter().enumerate() {
        let key = formats::asset_key(i + 1, name);
        entries.insert(key.clone(), name.clone());
        b.chapter(page_title(i), 0, page_html(&key));
    }
    b.lazy(Lazy::SevenZ {
        path: path.to_path_buf(),
        entries,
    });
    b.finish(path)
}

fn title_of(path: &Path) -> String {
    util::file_stem(&path.display().to_string())
}

fn page_title(i: usize) -> String {
    format!("第 {} 页", i + 1)
}

/// 一页的章节 HTML：整幅图居中。
fn page_html(key: &str) -> String {
    formats::html_doc(
        "",
        &format!("<div style=\"text-align:center\"><img src=\"{key}\"/></div>"),
    )
}

/// 筛出图片条目、剔除系统垃圾、按自然顺序排序。
fn page_list(names: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = names
        .into_iter()
        .map(|n| n.replace('\\', "/"))
        .filter(|n| !is_junk(n))
        .filter(|n| formats::is_image_name(n))
        .collect();
    out.sort_by(|a, b| formats::natural_cmp(a, b));
    out.dedup();
    out
}

/// 是不是打包工具塞进来的垃圾条目（macOS 元数据、缩略图缓存等）。
fn is_junk(name: &str) -> bool {
    if name.ends_with('/') {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    if lower.starts_with("__macosx/") || lower.contains("/__macosx/") {
        return true;
    }
    if lower.contains("/.") || lower.starts_with('.') {
        return true;
    }
    matches!(
        lower.rsplit('/').next().unwrap_or(""),
        "thumbs.db" | "desktop.ini" | ".ds_store" | "comicinfo.xml"
    )
}

/// 解析 tar，返回（条目名，数据偏移，长度），只保留图片。
fn tar_pages(path: &Path) -> Result<Vec<(String, u64, usize)>, String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).map_err(|e| format!("打开 tar 包失败：{e}"))?;
    let size = f.metadata().map(|m| m.len()).unwrap_or(0);
    let mut out: Vec<(String, u64, usize)> = Vec::new();
    let mut pos: u64 = 0;
    let mut header = [0u8; 512];
    while pos + 512 <= size {
        f.seek(SeekFrom::Start(pos)).map_err(|e| format!("tar 定位失败：{e}"))?;
        if f.read_exact(&mut header).is_err() {
            break;
        }
        // 全零块 = 归档结束
        if header.iter().all(|b| *b == 0) {
            break;
        }
        let name = tar_name(&header);
        let size_field = tar_octal(&header[124..136]);
        let typeflag = header[156];
        let data_pos = pos + 512;
        let is_file = typeflag == b'0' || typeflag == 0;
        if is_file && !name.is_empty() && formats::is_image_name(&name) && !is_junk(&name) {
            out.push((name, data_pos, size_field as usize));
        }
        // 数据区按 512 对齐
        let padded = (size_field + 511) / 512 * 512;
        pos = data_pos + padded;
    }
    out.sort_by(|a, b| formats::natural_cmp(&a.0, &b.0));
    Ok(out)
}

/// tar 文件名（兼容 ustar 的 prefix 字段与 GNU 长名）。
fn tar_name(header: &[u8; 512]) -> String {
    let raw = |s: &[u8]| -> String {
        let end = s.iter().position(|b| *b == 0).unwrap_or(s.len());
        String::from_utf8_lossy(&s[..end]).to_string()
    };
    let name = raw(&header[0..100]);
    let prefix = raw(&header[345..500]);
    if prefix.is_empty() {
        name
    } else {
        format!("{prefix}/{name}")
    }
}

/// tar 的八进制数字字段（也兼容 GNU base-256 大数值写法）。
fn tar_octal(s: &[u8]) -> u64 {
    if s.first().map(|b| b & 0x80 != 0).unwrap_or(false) {
        let mut v: u64 = 0;
        for b in &s[1..] {
            v = (v << 8) | (*b as u64);
        }
        return v;
    }
    let text: String = s
        .iter()
        .take_while(|b| **b != 0 && **b != b' ')
        .map(|b| *b as char)
        .collect();
    u64::from_str_radix(text.trim(), 8).unwrap_or(0)
}

// ---------------------------------------------------------------- 样本生成

/// 自检用：把一组（文件名，PNG 字节）打成 CBZ。
pub fn build_sample_cbz(name: &str, pages: &[(String, Vec<u8>)]) -> Vec<u8> {
    use std::io::Write;
    let mut buf: Vec<u8> = Vec::new();
    {
        let mut zw = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
        let opts: zip::write::FileOptions<'_, '_, ()> =
            zip::write::FileOptions::default().compression_method(zip::CompressionMethod::Stored);
        for (fname, data) in pages {
            zw.start_file(fname.clone(), opts).expect("zip 样本写入失败");
            zw.write_all(data).expect("zip 样本写入失败");
        }
        zw.finish().expect("zip 样本写入失败");
    }
    let _ = name;
    buf
}

/// 自检用：把一组（文件名，字节）打成 CBT（不压缩 tar）。
pub fn build_sample_cbt(pages: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    for (fname, data) in pages {
        let mut header = [0u8; 512];
        let nb = fname.as_bytes();
        let n = nb.len().min(100);
        header[..n].copy_from_slice(&nb[..n]);
        let mode = b"0000644\0";
        header[100..108].copy_from_slice(mode);
        let uid = b"0000000\0";
        header[108..116].copy_from_slice(uid);
        header[116..124].copy_from_slice(uid);
        let size_str = format!("{:011o}\0", data.len());
        header[124..136].copy_from_slice(size_str.as_bytes());
        let mtime = b"00000000000\0";
        header[136..148].copy_from_slice(mtime);
        header[148..156].copy_from_slice(b"        ");
        header[156] = b'0';
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        // 校验和：先填空格再按八进制写回
        for b in &mut header[148..156] {
            *b = b' ';
        }
        let sum: u32 = header.iter().map(|b| *b as u32).sum();
        let sum_str = format!("{:06o}\0 ", sum);
        header[148..156].copy_from_slice(sum_str.as_bytes());
        out.extend_from_slice(&header);
        out.extend_from_slice(data);
        let pad = (512 - data.len() % 512) % 512;
        out.extend(std::iter::repeat(0u8).take(pad));
    }
    // 两段全零块表示结束
    out.extend(std::iter::repeat(0u8).take(1024));
    out
}

/// 自检用：把一组（文件名，字节）打成 CB7（7z 归档，sevenz-rust 写入）。
pub fn build_sample_cb7(path: &Path, pages: &[(String, Vec<u8>)]) -> Result<(), String> {
    use std::io::Cursor;
    let _ = std::fs::remove_file(path);
    let mut w = sevenz_rust::SevenZWriter::create(path)
        .map_err(|e| format!("创建 7z 样本失败：{e}"))?;
    // 头部不加密，否则读取端需要密码
    w.set_encrypt_header(false);
    for (fname, data) in pages {
        let mut entry = sevenz_rust::SevenZArchiveEntry::new();
        entry.name = fname.clone();
        entry.has_stream = true;
        entry.size = data.len() as u64;
        w.push_archive_entry(entry, Some(Cursor::new(data.clone())))
            .map_err(|e| format!("写入 7z 条目失败：{e}"))?;
    }
    w.finish().map_err(|e| format!("完成 7z 归档失败：{e}"))?;
    Ok(())
}
