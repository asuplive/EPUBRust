//! 自检用的真实样本生成器。
//!
//! `--selftest` 要求「每种新增格式都要用真实样本实际打开验证」，所以这里
//! 现场把每种格式的**真实字节结构**写到临时目录，再交给 `crate::book::Book`
//! 走完整打开流程（.lnk 也会真的写一个 ShellLink 二进制）。
//!
//! 生成的都是最小但结构合法的文件：PDB/MOBI/AZW3 是真 PalmDOC 容器（含 EXTH），
//! FB3/ODT/CBZ 是真 zip，CBT 是真 tar，CB7 是真 7z，FB2 是真 XML。

use std::path::{Path, PathBuf};

use crate::formats;

/// 一个待验证样本。
pub struct Sample {
    /// 报告里显示的格式名
    pub label: &'static str,
    pub path: PathBuf,
}

/// 两章演示正文（标题 + 正文，正文段落用空行分隔）。
const CHAPTERS: &[(&str, &str)] = &[
    (
        "第一章 初见",
        "夜色像一层薄薄的雾，从河面上慢慢升起来。\n\n他把窗推开一条缝，听见远处有人在叫卖。",
    ),
    (
        "第二章 再会",
        "第二天清早，街角那家旧书店照常开着门。\n\n柜台上多了一只没有标签的纸箱。",
    ),
];

const BOOK_TITLE: &str = "多格式自检样本";
const BOOK_AUTHOR: &str = "自检";

/// 1x1 的 PNG（漫画包每页一张图）。
const PNG_1X1: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFAAH/q842iQAAAABJRU5ErkJggg==";

fn png() -> Vec<u8> {
    formats::base64_decode(PNG_1X1).unwrap_or_default()
}

fn write(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let p = dir.join(name);
    let _ = std::fs::write(&p, bytes);
    p
}

fn write_text(dir: &Path, name: &str, text: &str) -> PathBuf {
    write(dir, name, text.as_bytes())
}

/// 生成全部样本（EPUB 由调用方传入，不在这里造）。
pub fn build_all(dir: &Path) -> Vec<Sample> {
    let _ = std::fs::create_dir_all(dir);
    let mut out: Vec<Sample> = Vec::new();

    // ---------------- TXT
    let txt_text = formats::fb::sample_txt(CHAPTERS);
    let txt = write_text(dir, "sample.txt", &txt_text);
    out.push(Sample {
        label: "TXT",
        path: txt.clone(),
    });

    // ---------------- RTF
    let paras: Vec<&str> = CHAPTERS
        .iter()
        .flat_map(|(t, body)| {
            let mut v: Vec<&str> = vec![*t];
            v.extend(body.split("\n\n").filter(|p| !p.trim().is_empty()));
            v
        })
        .collect();
    let rtf = formats::fb::sample_rtf(BOOK_TITLE, &paras);
    out.push(Sample {
        label: "RTF",
        path: write_text(dir, "sample.rtf", &rtf),
    });

    // ---------------- HTML
    let html = formats::fb::sample_html(BOOK_TITLE, CHAPTERS);
    out.push(Sample {
        label: "HTML",
        path: write_text(dir, "sample.html", &html),
    });

    // ---------------- FB2
    let fb2 = formats::fb::sample_fb2(BOOK_TITLE, CHAPTERS);
    out.push(Sample {
        label: "FB2",
        path: write_text(dir, "sample.fb2", &fb2),
    });

    // ---------------- FB3（zip：fb3 描述文件 + XHTML 章节）
    let mut fb3: Vec<(&str, Vec<u8>)> = Vec::new();
    fb3.push((
        "fb3",
        format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?><FictionBook><description><title-info>\
             <book-title>{}</book-title><author><nickname>{}</nickname></author>\
             </title-info></description></FictionBook>",
            formats::esc(BOOK_TITLE),
            formats::esc(BOOK_AUTHOR)
        )
        .into_bytes(),
    ));
    for (i, (t, body)) in CHAPTERS.iter().enumerate() {
        let mut xhtml = String::from(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?><html xmlns=\"http://www.w3.org/1999/xhtml\"><head>",
        );
        xhtml.push_str(&format!("<title>{}</title></head><body>", formats::esc(t)));
        for p in body.split("\n\n").filter(|p| !p.trim().is_empty()) {
            xhtml.push_str(&format!("<p>{}</p>", formats::esc(p.trim())));
        }
        xhtml.push_str("</body></html>");
        fb3.push((&["body/ch1.xhtml", "body/ch2.xhtml"][i], xhtml.into_bytes()));
    }
    out.push(Sample {
        label: "FB3",
        path: write(dir, "sample.fb3", &zip_bytes(&fb3)),
    });

    // ---------------- ODT（zip：mimetype + content.xml + meta.xml）
    let mut content = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <office:document-content \
         xmlns:office=\"urn:oasis:names:tc:opendocument:xmlns:office:1.0\" \
         xmlns:text=\"urn:oasis:names:tc:opendocument:xmlns:text:1.0\" \
         xmlns:table=\"urn:oasis:names:tc:opendocument:xmlns:table:1.0\" \
         xmlns:xlink=\"http://www.w3.org/1999/xlink\" office:version=\"1.3\">\
         <office:body><office:text>",
    );
    for (t, body) in CHAPTERS {
        content.push_str(&format!(
            "<text:h text:outline-level=\"1\">{}</text:h>",
            formats::esc(t)
        ));
        for p in body.split("\n\n").filter(|p| !p.trim().is_empty()) {
            content.push_str(&format!("<text:p>{}</text:p>", formats::esc(p.trim())));
        }
    }
    content.push_str("</office:text></office:body></office:document-content>");
    let meta = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <office:document-meta \
         xmlns:office=\"urn:oasis:names:tc:opendocument:xmlns:office:1.0\" \
         xmlns:dc=\"http://purl.org/dc/elements/1.1/\" \
         xmlns:meta=\"urn:oasis:names:tc:opendocument:xmlns:meta:1.0\" office:version=\"1.3\">\
         <office:meta><dc:title>{}</dc:title><meta:initial-creator>{}</meta:initial-creator>\
         </office:meta></office:document-meta>",
        formats::esc(BOOK_TITLE),
        formats::esc(BOOK_AUTHOR)
    );
    let odt_entries: Vec<(&str, Vec<u8>)> = vec![
        ("mimetype", b"application/vnd.oasis.opendocument.text".to_vec()),
        ("content.xml", content.into_bytes()),
        ("meta.xml", meta.into_bytes()),
    ];
    out.push(Sample {
        label: "ODT",
        path: write(dir, "sample.odt", &zip_bytes(&odt_entries)),
    });

    // ---------------- PDB（PalmDOC 压缩，覆盖解压分支）
    let pdb_text = formats::fb::sample_txt(CHAPTERS);
    out.push(Sample {
        label: "PDB",
        path: write(
            dir,
            "sample.pdb",
            &formats::palm::build_sample_pdb_compressed(BOOK_TITLE, &pdb_text),
        ),
    });

    // ---------------- MOBI / AZW3（真 PalmDOC + MOBI 头 + EXTH）
    let mobi_text = mobi_body();
    out.push(Sample {
        label: "MOBI",
        path: write(
            dir,
            "sample.mobi",
            &formats::palm::build_sample_mobi(BOOK_TITLE, BOOK_AUTHOR, &mobi_text),
        ),
    });
    out.push(Sample {
        label: "AZW3",
        path: write(
            dir,
            "sample.azw3",
            &formats::palm::build_sample_azw3(BOOK_TITLE, BOOK_AUTHOR, &mobi_text),
        ),
    });

    // ---------------- CBZ / CBT / CB7
    let pages: Vec<(String, Vec<u8>)> = vec![
        ("001.png".to_string(), png()),
        ("002.png".to_string(), png()),
        ("003.png".to_string(), png()),
    ];
    out.push(Sample {
        label: "CBZ",
        path: write(
            dir,
            "sample.cbz",
            &formats::comic::build_sample_cbz("sample", &pages),
        ),
    });
    out.push(Sample {
        label: "CBT",
        path: write(dir, "sample.cbt", &formats::comic::build_sample_cbt(&pages)),
    });
    let cb7_path = dir.join("sample.cb7");
    let cb7_ok = formats::comic::build_sample_cb7(&cb7_path, &pages).is_ok();
    if cb7_ok {
        out.push(Sample {
            label: "CB7",
            path: cb7_path,
        });
    }

    // ---------------- XPS（真 ZIP + FXPipeline/FixedPage XAML）
    let xps_pages: Vec<(String, String)> = vec![
        (
            "Documents/1/Pages/1.fpage".to_string(),
            formats::xps::sample_page(
                "第一章 初见",
                &[
                    "夜色像一层薄薄的雾，从河面上慢慢升起来。",
                    "他把窗推开一条缝，听见远处有人在叫卖。",
                ],
                Some("Resources/Images/p1.png"),
            ),
        ),
        (
            "Documents/1/Pages/2.fpage".to_string(),
            formats::xps::sample_page(
                "第二章 再会",
                &[
                    "第二天清早，街角那家旧书店照常开着门。",
                    "柜台上多了一只没有标签的纸箱。",
                ],
                None,
            ),
        ),
    ];
    out.push(Sample {
        label: "XPS",
        path: write(dir, "sample.xps", &formats::xps::build_sample_xps(&xps_pages)),
    });

    // ---------------- CHM（真 ITSF/ITSP/PMGL 容器 + 内部 HTML + HHC 目录）
    let chm_pages: Vec<(String, Vec<u8>)> = vec![
        (
            "index.html".to_string(),
            chm_html(BOOK_TITLE, "第一章 初见", "夜色像一层薄薄的雾，从河面上慢慢升起来。"),
        ),
        (
            "chapter2.html".to_string(),
            chm_html(BOOK_TITLE, "第二章 再会", "第二天清早，街角那家旧书店照常开着门。"),
        ),
    ];
    out.push(Sample {
        label: "CHM",
        path: write(dir, "sample.chm", &formats::chm::build_sample_chm(&chm_pages)),
    });

    // ---------------- DOC（真 OLE 复合文档 + 片段表，含 cp1252 与 UTF-16 两种片段）
    let doc_paras: Vec<(&str, usize)> = vec![
        ("Chapter One", 1),
        ("Night mist rose slowly from the river.", 0),
        ("第一章 初见", 1),
        ("夜色像一层薄薄的雾，从河面上慢慢升起来。", 0),
        ("他把窗推开一条缝，听见远处有人在叫卖。", 0),
        ("第二章 再会", 1),
        ("第二天清早，街角那家旧书店照常开着门。", 0),
    ];
    out.push(Sample {
        label: "DOC",
        path: write(
            dir,
            "sample.doc",
            &formats::doc::build_sample_doc(BOOK_TITLE, BOOK_AUTHOR, &doc_paras),
        ),
    });

    // ---------------- PDF（真 PDF 1.4 文件：两页 + 内建 Helvetica + 正确 xref）
    out.push(Sample {
        label: "PDF",
        path: write(dir, "sample.pdf", &build_sample_pdf()),
    });

    // ---------------- DjVu（真实 DjVuLibre 多页文件，交给随包的 ddjvu.exe 渲染）
    let djvu = formats::base64_decode(DJVU_SAMPLE_B64).unwrap_or_default();
    if !djvu.is_empty() {
        out.push(Sample {
            label: "DjVu",
            path: write(dir, "sample.djvu", &djvu),
        });
    }

    // ---------------- .lnk（指向 TXT 样本，验证快捷方式解析）
    let lnk = dir.join("sample_txt.lnk");
    if build_lnk(&lnk, &txt).is_ok() {
        out.push(Sample {
            label: "LNK",
            path: lnk,
        });
    }

    out
}

/// MOBI 正文：MOBI 里的正文是带文件位标签的 HTML 片段。
fn mobi_body() -> String {
    let mut s = String::new();
    for (t, body) in CHAPTERS {
        s.push_str(&format!("<h1>{}</h1>", formats::esc(t)));
        for p in body.split("\n\n").filter(|p| !p.trim().is_empty()) {
            s.push_str(&format!("<p>{}</p>", formats::esc(p.trim())));
        }
        s.push_str("<mbp:pagebreak/>");
    }
    s
}

/// 用 zip 容器打包一组（条目名，字节）。
fn zip_bytes(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
    use std::io::Write;
    let mut buf: Vec<u8> = Vec::new();
    {
        let mut zw = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
        let opts: zip::write::FileOptions<'_, '_, ()> =
            zip::write::FileOptions::default().compression_method(zip::CompressionMethod::Stored);
        for (name, data) in entries {
            zw.start_file(*name, opts).expect("zip 样本写入失败");
            zw.write_all(data).expect("zip 样本写入失败");
        }
        zw.finish().expect("zip 样本写入失败");
    }
    buf
}

/// 写一个最小的 Windows 快捷方式（ShellLinkHeader + LinkInfo/LocalBasePath）。
pub fn build_lnk(path: &Path, target: &Path) -> Result<(), String> {
    const LINK_CLSID: [u8; 16] = [
        0x01, 0x14, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x46,
    ];
    let local = target.to_string_lossy().to_string();
    let mut lp: Vec<u8> = local.into_bytes();
    lp.push(0); // ANSI 零结尾

    let mut info: Vec<u8> = Vec::new();
    let size = 0x1C + lp.len();
    info.extend_from_slice(&(size as u32).to_le_bytes()); // LinkInfoSize
    info.extend_from_slice(&0x1Cu32.to_le_bytes()); // LinkInfoHeaderSize
    info.extend_from_slice(&0x01u32.to_le_bytes()); // VolumeIDAndLocalBasePath
    info.extend_from_slice(&0u32.to_le_bytes()); // VolumeIDOffset
    info.extend_from_slice(&0x1Cu32.to_le_bytes()); // LocalBasePathOffset
    info.extend_from_slice(&0u32.to_le_bytes()); // CommonNetworkRelativeLinkOffset
    info.extend_from_slice(&0u32.to_le_bytes()); // CommonPathSuffixOffset
    info.extend_from_slice(&lp);

    let mut out: Vec<u8> = vec![0u8; 0x4C];
    out[0..4].copy_from_slice(&0x4Cu32.to_le_bytes()); // HeaderSize
    out[4..20].copy_from_slice(&LINK_CLSID);
    out[0x14..0x18].copy_from_slice(&0x02u32.to_le_bytes()); // HasLinkInfo
    out[0x18..0x1C].copy_from_slice(&0x20u32.to_le_bytes()); // FileAttributes
    out.extend_from_slice(&info);
    out.extend_from_slice(&0u32.to_le_bytes()); // TerminalBlock

    std::fs::write(path, &out).map_err(|e| format!("写入 .lnk 样本失败：{e}"))
}

/// CHM 样本里的一个内部 HTML 页面（带样式和标题，便于验证 HTML 管线复用）。
fn chm_html(title: &str, heading: &str, body: &str) -> Vec<u8> {
    format!(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"/><title>{}</title>\
         <style>body{{font-family:serif}}h1{{text-align:center}}</style></head>\
         <body><h1>{}</h1><p>{}</p></body></html>",
        formats::esc(title),
        formats::esc(heading),
        formats::esc(body)
    )
    .into_bytes()
}

/// 真实 DjVu 样本（DjVuLibre 生成的多页文件：`AT&T FORM:DJVM` 内含 3 个 `FORM:DJVU`）。
///
/// DjVu 的图像是 JB2 / IW44 编码，没法像 TXT/PDF 那样在源码里现写一个「最小合法文件」，
/// 所以这里直接内嵌一份真实文件的字节（6 KB），保证自检跑的是真实 DjVu，而不是空壳。
const DJVU_SAMPLE_B64: &str = concat!(
    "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",
);

/// 造一份最小的真实 PDF（PDF 1.4）：两页、内建 Helvetica 字体、带正确 xref。
///
/// pdfium 要真的能渲染出非空白页面，所以这里按规范把对象表、内容流、交叉引用表
/// 全部按字节偏移写对，不依赖解析器的容错。
fn build_sample_pdf() -> Vec<u8> {
    let pages: [&str; 2] = ["Sample PDF page one", "Sample PDF page two"];
    let mut out: Vec<u8> = Vec::new();
    out.extend_from_slice(b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n");
    let mut offsets: Vec<usize> = Vec::new();

    // 1: Catalog  2: Pages  3/4: 第 1 页与其内容流  5/6: 第 2 页与其内容流  7: Font
    push_pdf_obj(&mut out, &mut offsets, 1, b"<< /Type /Catalog /Pages 2 0 R >>");
    let kids: String = (0..pages.len())
        .map(|i| format!("{} 0 R", 3 + i * 2))
        .collect::<Vec<_>>()
        .join(" ");
    push_pdf_obj(
        &mut out,
        &mut offsets,
        2,
        format!(
            "<< /Type /Pages /Kids [{}] /Count {} >>",
            kids,
            pages.len()
        )
        .as_bytes(),
    );
    for (i, text) in pages.iter().enumerate() {
        let page_no = 3 + i * 2;
        let content_no = page_no + 1;
        push_pdf_obj(
            &mut out,
            &mut offsets,
            page_no,
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] \
                 /Resources << /Font << /F1 7 0 R >> >> /Contents {} 0 R >>",
                content_no
            )
            .as_bytes(),
        );
        let stream = format!(
            "BT /F1 28 Tf 60 720 Td ({}) Tj ET\n\
             0.55 0.55 0.55 RG 0.8 w 60 700 m 535 700 l S\n\
             BT /F1 12 Tf 60 660 Td (Rendered by pdfium through Epub Reader.) Tj ET",
            text
        );
        let mut body: Vec<u8> = Vec::new();
        body.extend_from_slice(format!("<< /Length {} >>\nstream\n", stream.len()).as_bytes());
        body.extend_from_slice(stream.as_bytes());
        body.extend_from_slice(b"\nendstream");
        push_pdf_obj(&mut out, &mut offsets, content_no, &body);
    }
    push_pdf_obj(
        &mut out,
        &mut offsets,
        7,
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>",
    );

    let xref_at = out.len();
    let total = offsets.len() + 1;
    out.extend_from_slice(format!("xref\n0 {}\n", total).as_bytes());
    out.extend_from_slice(b"0000000000 65535 f \n");
    for off in &offsets {
        out.extend_from_slice(format!("{:010} 00000 n \n", off).as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
            total, xref_at
        )
        .as_bytes(),
    );
    out
}

fn push_pdf_obj(out: &mut Vec<u8>, offsets: &mut Vec<usize>, num: usize, body: &[u8]) {
    debug_assert_eq!(offsets.len() + 1, num);
    offsets.push(out.len());
    out.extend_from_slice(format!("{} 0 obj\n", num).as_bytes());
    out.extend_from_slice(body);
    out.extend_from_slice(b"\nendobj\n");
}
