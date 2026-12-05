//! EPUBRust 程序入口。
//!
//! 用法：
//! ```text
//! epubrust                    打开上次阅读的书（若有），否则显示欢迎页
//! epubrust <file.epub>        直接打开指定文件（支持命令行参数）
//! epubrust --selftest <file>  无窗口自检，用于自动化验证
//! epubrust --help             命令行帮助
//! ```

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod bg;
mod css;
mod epub;
mod fonts;
mod html;
mod pagination;
mod selftest;
mod settings;
mod shortcuts;
mod theme;
mod util;
mod xmlparse;

use std::path::PathBuf;

use app::ReaderApp;
use eframe::egui;
use settings::Settings;

fn main() {
    // 计时日志起点（仅 EPUBRUST_BENCH=1 时输出）
    app::bench_t0();
    let args: Vec<String> = std::env::args().skip(1).collect();

    if let Some(i) = args.iter().position(|a| a == "--selftest") {
        let target = args.get(i + 1).map(|s| s.trim_matches('"').to_string());
        let code = match target {
            Some(t) => selftest::run(std::path::Path::new(&t)),
            None => {
                println!("用法: epubrust --selftest <file.epub>");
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

    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "EPUBRust — Rust 编写的 Windows EPUB 阅读器\n\
             \n\
             用法:\n  \
             epubrust [file.epub]        打开指定 EPUB\n  \
             epubrust --selftest <file>  无界面自检\n  \
             epubrust --help             显示本帮助\n\
             \n\
             快捷键: 程序内按 F1 查看，或见 README.md"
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

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("EPUBRust")
            .with_app_id("EPUBRust")
            .with_inner_size(size)
            .with_min_inner_size([620.0, 460.0])
            // 显式打开窗口拖放：没有这一项时部分平台/窗口后端不会向应用投递拖放事件
            .with_drag_and_drop(true),
        ..Default::default()
    };

    let result = eframe::run_native(
        "EPUBRust",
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
        eprintln!("EPUBRust 启动失败: {e}");
        std::process::exit(1);
    }
}
