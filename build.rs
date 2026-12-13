//! 构建脚本：把 `assets/app.rc`（应用图标 + 版本信息）编译成 COFF 目标文件，
//! 再通过 `cargo:rustc-link-arg` 链进 exe。
//!
//! 为什么不用 winres / embed-resource：本项目在 Windows 上用
//! `stable-x86_64-pc-windows-gnu` 工具链构建，mingw64 自带 `windres`，
//! 直接调用它就能嵌入资源，不必再引入额外依赖，也不会因缺少 MSVC 工具链而失败。
//! 找不到 windres 时只给一条 warning，不影响构建（只是 exe 没有自定义图标/版本信息）。

use std::path::Path;
use std::process::Command;

const WINDERS_FALLBACK: &str = r"C:\msys64\mingw64\bin\windres.exe";

fn windres() -> Option<String> {
    for cand in ["windres", "windres.exe", WINDERS_FALLBACK] {
        let ok = Command::new(cand)
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if ok {
            return Some(cand.to_string());
        }
    }
    None
}

fn main() {
    println!("cargo:rerun-if-changed=assets/app.rc");
    println!("cargo:rerun-if-changed=assets/icon.ico");
    println!("cargo:rerun-if-changed=assets/icon.png");
    // 四种格式的专用图标：改动后必须重编资源，否则 exe 里还是旧图标
    for f in ["icon_epub.ico", "icon_azw3.ico", "icon_mobi.ico", "icon_txt.ico"] {
        println!("cargo:rerun-if-changed=assets/{f}");
    }

    if !cfg!(windows) {
        return;
    }
    if !Path::new("assets/app.rc").exists() {
        println!("cargo:warning=assets/app.rc 不存在，跳过图标与版本资源");
        return;
    }
    let Some(wr) = windres() else {
        println!("cargo:warning=未找到 windres，跳过图标与版本资源（exe 将使用默认图标）");
        return;
    };

    let out_dir = std::env::var("OUT_DIR").expect("OUT_DIR");
    let obj = format!("{out_dir}{}app_res.o", std::path::MAIN_SEPARATOR);
    let st = Command::new(&wr)
        .args([
            "--input",
            "assets/app.rc",
            "--input-format=rc",
            "--output",
            &obj,
            "--output-format=coff",
            "-I",
            "assets",
        ])
        .status();

    match st {
        Ok(s) if s.success() => {
            println!("cargo:rustc-link-arg={obj}");
        }
        other => println!("cargo:warning=windres 编译资源失败: {other:?}"),
    }
}
