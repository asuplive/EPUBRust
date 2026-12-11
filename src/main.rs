//! EPUBRust 程序入口。
//!
//! 用法：
//! ```text
//! epubrust                    打开上次阅读的书（若有），否则显示欢迎页
//! epubrust <file>             直接打开指定文件（命令行参数，支持 .lnk 快捷方式）
//! epubrust --selftest <file>  无窗口自检，用于自动化验证
//! epubrust --formats          列出当前支持的全部电子书格式
//! epubrust --help             命令行帮助
//! ```

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod assoc;
mod bg;
mod book;
mod clipboard;
mod css;
mod epub;
mod fixed;
mod fonts;
mod formats;
mod html;
mod lnk;
mod pagination;
mod samples;
mod selftest;
mod settings;
mod shortcuts;
mod theme;
mod update;
mod userchoice;
mod util;
mod xmlparse;

use std::path::PathBuf;

use app::ReaderApp;
use eframe::egui;
use settings::Settings;

/// 窗口 / 任务栏图标（64x64，编译期嵌入）。
///
/// 与 exe 文件图标同源：`assets/icon_64.png` 和 `assets/icon.ico` 都由同一张原图生成
/// （见 `assets/icon.ico` 与 README 的图标说明）。解码失败时返回 `None`，
/// eframe 会退回默认图标，不影响启动。
fn window_icon() -> Option<egui::IconData> {
    let bytes = include_bytes!("../assets/icon_64.png");
    let img = image::load_from_memory(bytes).ok()?.to_rgba8();
    let (width, height) = img.dimensions();
    Some(egui::IconData {
        rgba: img.into_raw(),
        width,
        height,
    })
}

fn main() {
    // 计时日志起点（仅 EPUBRUST_BENCH=1 时输出）
    app::bench_t0();
    let args: Vec<String> = std::env::args().skip(1).collect();

    if let Some(i) = args.iter().position(|a| a == "--selftest") {
        let target = args.get(i + 1).map(|s| s.trim_matches('"').to_string());
        let code = match target {
            Some(t) => selftest::run(std::path::Path::new(&t)),
            None => {
                println!("用法: epubrust --selftest <file>");
                2
            }
        };
        std::process::exit(code);
    }

    if args.iter().any(|a| a == "--clip-test") {
        // 自测：向系统剪贴板写入一张 64x64 渐变位图，用于验证图片复制通道
        let (w, h) = (64u32, 64u32);
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                rgba.push((x * 4) as u8);
                rgba.push((y * 4) as u8);
                rgba.push(128);
                rgba.push(255);
            }
        }
        let text_ok = clipboard::set_text("epubrust-clip-test");
        let img_ok = clipboard::set_image_rgba(w, h, &rgba);
        println!("text_ok={} img_ok={} size={}x{}", text_ok, img_ok, w, h);
        std::process::exit(if img_ok { 0 } else { 1 });
    }

    if let Some(i) = args.iter().position(|a| a == "--open") {
        let target = args.get(i + 1).map(|s| s.trim_matches('"').to_string());
        let code = match target {
            Some(t) => selftest::open_probe(std::path::Path::new(&t)),
            None => {
                println!("用法: epubrust --open <file>");
                2
            }
        };
        std::process::exit(code);
    }

    if let Some(i) = args.iter().position(|a| a == "--txtpage") {
        let target = args.get(i + 1).map(|s| s.trim_matches('"').to_string());
        let chapter = args
            .get(i + 2)
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(0);
        let code = match target {
            Some(t) => selftest::txt_page_probe(std::path::Path::new(&t), chapter),
            None => {
                println!("用法: epubrust --txtpage <file> <chapter>");
                2
            }
        };
        std::process::exit(code);
    }

    if let Some(i) = args.iter().position(|a| a == "--diag") {
        let target = args.get(i + 1).map(|s| s.trim_matches('"').to_string());
        let code = match target {
            Some(t) => selftest::diag(std::path::Path::new(&t)),
            None => {
                println!("用法: epubrust --diag <file.epub>");
                2
            }
        };
        std::process::exit(code);
    }

    if let Some(i) = args.iter().position(|a| a == "--raw") {
        let target = args.get(i + 1).map(|s| s.trim_matches('"').to_string());
        let out = args.get(i + 2).map(|s| s.trim_matches('"').to_string());
        let code = match (target, out) {
            (Some(t), Some(o)) => selftest::dump_raw(std::path::Path::new(&t), std::path::Path::new(&o)),
            _ => {
                println!("用法: epubrust --raw <file> <out.html>");
                2
            }
        };
        std::process::exit(code);
    }

    if let Some(i) = args.iter().position(|a| a == "--text") {
        let target = args.get(i + 1).map(|s| s.trim_matches('"').to_string());
        let out = args.get(i + 2).map(|s| s.trim_matches('"').to_string());
        let code = match (target, out) {
            (Some(t), Some(o)) => {
                selftest::dump_text(std::path::Path::new(&t), std::path::Path::new(&o))
            }
            _ => {
                println!("用法: epubrust --text <file> <out.txt>");
                2
            }
        };
        std::process::exit(code);
    }

    if let Some(i) = args.iter().position(|a| a == "--html") {
        let target = args.get(i + 1).map(|s| s.trim_matches('"').to_string());
        let out = args.get(i + 2).map(|s| s.trim_matches('"').to_string());
        let code = match (target, out) {
            (Some(t), Some(o)) => {
                selftest::dump_html(std::path::Path::new(&t), std::path::Path::new(&o))
            }
            _ => {
                println!("用法: epubrust --html <file> <out.html>");
                2
            }
        };
        std::process::exit(code);
    }

    if let Some(i) = args.iter().position(|a| a == "--flatlayout") {
        let target = args.get(i + 1).map(|s| s.trim_matches('"').to_string());
        let out = args.get(i + 2).map(|s| s.trim_matches('"').to_string());
        let code = match (target, out) {
            (Some(t), Some(o)) => {
                selftest::flat_layout(std::path::Path::new(&t), std::path::Path::new(&o))
            }
            _ => {
                println!("用法: epubrust --flatlayout <file> <out.md>");
                2
            }
        };
        std::process::exit(code);
    }

    if let Some(i) = args.iter().position(|a| a == "--layout") {
        let target = args.get(i + 1).map(|s| s.trim_matches('"').to_string());
        let code = match target {
            Some(t) => selftest::layout(std::path::Path::new(&t)),
            None => {
                println!("用法: epubrust --layout <file.epub>");
                2
            }
        };
        std::process::exit(code);
    }

    if let Some(i) = args.iter().position(|a| a == "--fixed") {
        let target = args.get(i + 1).map(|s| s.trim_matches('"').to_string());
        let code = match target {
            Some(t) => selftest::fixed(std::path::Path::new(&t)),
            None => {
                println!("用法: epubrust --fixed <file.epub>");
                2
            }
        };
        std::process::exit(code);
    }

    if let Some(i) = args.iter().position(|a| a == "--imgmap") {
        let target = args.get(i + 1).map(|s| s.trim_matches('"').to_string());
        let code = match target {
            Some(t) => selftest::imgmap(std::path::Path::new(&t)),
            None => {
                println!("用法: epubrust --imgmap <file.epub>");
                2
            }
        };
        std::process::exit(code);
    }

    if args.iter().any(|a| a == "--assoc-status") {
        println!("{}", assoc::status_line());
        return;
    }

    // --assoc-set / --assoc-clear [ext...]：不指定扩展名时默认处理全部四种
    for (flag, f) in [("--assoc-set", 0), ("--assoc-clear", 1)] {
        if let Some(pos) = args.iter().position(|a| a == flag) {
            let exts: Vec<String> = args[pos + 1..]
                .iter()
                .take_while(|a| !a.starts_with("--"))
                .cloned()
                .collect();
            let list: Vec<String> = if exts.is_empty() {
                assoc::EXTS.iter().map(|s| s.to_string()).collect()
            } else {
                exts
            };
            for e in &list {
                let r = if f == 0 {
                    assoc::set_default_handler(e).and_then(|_| {
                        // 关键一步：自己写 UserChoice（带签名），点一次即生效
                        let ext = assoc::normalize_ext(e)?;
                        userchoice::claim(&ext, &assoc::progid(&ext))
                            .map(|()| format!("已将 Epub Reader 设为 .{ext} 的默认打开程序（已写入 UserChoice）"))
                    })
                } else {
                    assoc::clear_default_handler(e)
                };
                match r {
                    Ok(msg) => println!("[{e}] {msg}"),
                    Err(err) => {
                        eprintln!("[{e}] 失败：{err}");
                        std::process::exit(1);
                    }
                }
            }
            println!("---\n{}", assoc::status_line());
            return;
        }
    }

    // --uchash <ext> <progid> <hexDateTime>：签名算法校准（与注册表里的 Hash 对比）
    if let Some(i) = args.iter().position(|a| a == "--uchash") {
        let ext = args.get(i + 1).cloned().unwrap_or_default();
        let progid = args.get(i + 2).cloned().unwrap_or_default();
        let hexdt = args.get(i + 3).cloned().unwrap_or_default();
        if ext.is_empty() || progid.is_empty() || hexdt.is_empty() {
            println!("用法: epubrust --uchash <.ext> <ProgId> <hexDateTime>");
            return;
        }
        let sid = match userchoice::current_sid() {
            Ok(s) => s,
            Err(e) => {
                eprintln!("读取用户 SID 失败：{e}");
                return;
            }
        };
        let exp = userchoice::experience_string();
        let base = userchoice::hash_base(&ext, &sid, &progid, &hexdt, &exp);
        println!("sid={sid}");
        println!("experience={exp}");
        println!("base={base}");
        println!("hash={}", userchoice::compute_hash(&base));
        return;
    }

    if args.iter().any(|a| a == "--formats") {
        println!("Epub Reader — 支持的电子书格式：");
        for ext in book::SUPPORTED_EXTS {
            println!("  .{ext}");
        }
        println!("  .lnk  （快捷方式，解析后按目标文件的真实格式打开）");
        return;
    }

    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "Epub Reader — Rust 编写的 Windows 多格式电子书阅读器\n\
             \n\
             用法:\n  \
             epubrust [file]             打开指定文件（可拖入 .lnk 快捷方式）\n  \
             epubrust --formats          列出支持的格式\n  \
             epubrust --selftest <file>  无界面自检\n  \
             epubrust --open <file>      打开单个文件并打印解析结果\n  \
             epubrust --fixed <file>     整页图文书的版式识别诊断\n  \
             epubrust --assoc-status     查看 epub/azw3/mobi/txt 文件关联状态\n  \
             epubrust --assoc-set [ext]  一键设为默认打开程序（ext=epub/azw3/mobi/txt，缺省全部）\n  \
             epubrust --assoc-clear [ext] 移除关联（ext 缺省全部，还原接管前的设置）\n  \
             epubrust --uchash <.ext> <ProgId> <hexDateTime>  UserChoice 签名校准\n  \
             epubrust --help             显示本帮助\n\
             \n\
             支持格式: {}\n\
             快捷键: 程序内按 F1 查看，或见 README.md",
            book::SUPPORTED_EXTS
                .iter()
                .map(|e| format!(".{e}"))
                .collect::<Vec<_>>()
                .join(" / ")
        );
        return;
    }

    let initial: Option<PathBuf> = args
        .iter()
        .find(|a| !a.starts_with('-'))
        .map(|s| PathBuf::from(s.trim_matches('"')))
        .filter(|p| p.exists())
        // 无命令行参数时尝试恢复上次阅读的书
        .or_else(|| {
            let (s, _) = Settings::load();
            s.last_book
                .map(PathBuf::from)
                .filter(|p| p.exists())
        });

    let (settings, warn) = Settings::load();
    let mut settings = settings.sanitized();
    // 像素标定用运行时覆盖（仅进程内生效，不落盘）
    settings.apply_env_overrides();
    let win = settings.window.unwrap_or([1180.0, 820.0]);
    let size = [win[0].max(640.0), win[1].max(480.0)];

    // 截图验收开关 `EPUBRUST_MAX=1`：以最大化窗口启动。整页图文书的版心
    // 按窗口高度等比缩放，默认 1180x820 的窗口只有 600px 左右宽，肉眼和
    // 截图脚本都难以判断文字与插图的相对位置是否还原正确。
    let maximized = std::env::var("EPUBRUST_MAX").map(|v| v == "1").unwrap_or(false);
    let mut viewport = egui::ViewportBuilder::default()
        // 标题栏带上版本号，便于用户直接确认自己跑的是哪一版
        .with_title(format!("Epub Reader {}", env!("CARGO_PKG_VERSION")))
        .with_app_id("Epub Reader")
        .with_inner_size(size)
        .with_min_inner_size([620.0, 460.0])
        // 显式打开窗口拖放：没有这一项时部分平台/窗口后端不会向应用投递拖放事件
        .with_drag_and_drop(true);
    // 窗口 / 任务栏图标：编译期嵌入 `assets/icon_64.png`（与 exe 图标同源）
    if let Some(icon) = window_icon() {
        viewport = viewport.with_icon(icon);
    }
    if maximized {
        viewport = viewport.with_maximized(true);
    }

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    let result = eframe::run_native(
        "Epub Reader",
        options,
        Box::new(move |cc| {
            app::bench_log("egui context ready");
            let report = fonts::install(&cc.egui_ctx);
            app::bench_log(&format!(
                "fonts installed: body={:?} bold={:?} title={:?}",
                report.body, report.bold, report.hei
            ));
            let mut app = ReaderApp::new(&cc.egui_ctx, settings, report, initial);
            app.status = warn;
            Ok(Box::new(app) as Box<dyn eframe::App>)
        }),
    );

    if let Err(e) = result {
        eprintln!("Epub Reader 启动失败: {e}");
        std::process::exit(1);
    }
}
