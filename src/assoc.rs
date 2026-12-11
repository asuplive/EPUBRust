//! 把 Epub Reader 注册为 .epub / .azw3 / .mobi / .txt 的默认打开程序（仅当前用户，HKCU）。
//!
//! 只写当前用户注册表，不碰 HKLM、不需要管理员权限，也不会弹出 UAC。
//! 每一步都通过 `reg.exe` 显式指定目标键值，可逆：把扩展名的默认值改回
//! 别的程序，或删掉 `HKCU\Software\Classes\EPUBRust.<ext>` 即可。
//!
//! Windows 10/11 里 Explorer 实际先看 `FileExts\<ext>\UserChoice`（有哈希保护，
//! 不能由程序直接写）。所以「设为默认」分两步：
//! 1. 写 HKCU\Software\Classes 注册 ProgID + 扩展名映射，让系统对话框里
//!    能看到带名字和图标的「Epub Reader」；
//! 2. 调用系统 `SHOpenWithDialog`（打开方式对话框），由 Windows 自己登记
//!    UserChoice —— 这一步才是真正生效的默认程序设置。

/// 支持关联的扩展名（与 book::SUPPORTED_EXTS 保持一致）
pub const EXTS: [&str; 4] = ["epub", "azw3", "mobi", "txt"];

/// 每种格式对应的类型显示名
pub fn type_name(ext: &str) -> &'static str {
    match ext {
        "epub" => "EPUB 电子书",
        "azw3" => "Kindle AZW3 电子书",
        "mobi" => "Kindle MOBI 电子书",
        "txt" => "文本文档",
        _ => "电子书",
    }
}

/// 各扩展名的自定义 ProgID（与市面上其他阅读器不冲突）
pub fn progid(ext: &str) -> String {
    format!("EPUBRust.{ext}")
}

/// 接管前扩展名原有默认值的备份值名，撤销关联时还原，避免弄丢用户原有设置
const BACKUP_VALUE: &str = "OriginalAssoc";

/// 当前 exe 的绝对路径
fn exe_path() -> String {
    std::env::current_exe()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| "EpubReader.exe".to_string())
}

/// open 命令的期望值：`"<exe>" "%1"`
fn open_command() -> String {
    format!("\"{}\" \"%1\"", exe_path())
}

/// 校验并规整扩展名（去掉开头的点、转小写、确认在支持列表里）
pub fn normalize_ext(ext: &str) -> Result<String, String> {
    let e = ext.trim_start_matches('.').to_ascii_lowercase();
    if EXTS.contains(&e.as_str()) {
        Ok(e)
    } else {
        Err(format!(
            "不支持的扩展名：{ext}（支持 {}）",
            EXTS.iter().map(|e| format!(".{e}")).collect::<Vec<_>>().join(" / ")
        ))
    }
}

/// 启动 reg.exe 并隐藏窗口（GUI 程序下避免黑框闪烁）
#[cfg(windows)]
fn run_reg(args: &[&str]) -> Result<String, String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let out = std::process::Command::new("reg")
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("无法调用 reg.exe：{e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() {
            "注册表写入被系统拒绝".to_string()
        } else {
            err
        });
    }
    Ok(stdout)
}

#[cfg(not(windows))]
fn run_reg(_args: &[&str]) -> Result<String, String> {
    Err("仅支持 Windows".to_string())
}

/// 读取某个键的具名值（REG_SZ），不存在时返回 None
fn query_value(key: &str, name: &str) -> Option<String> {
    let out = run_reg(&["query", key, "/v", name]).ok()?;
    parse_reg_sz(&out)
}

/// 从 reg query 输出里挑出 REG_SZ 的值文本
///
/// `reg query` 的每行形如 `    (Default)    REG_SZ    值` 或 `    值名    REG_SZ    值`，
/// 值文本在 `REG_SZ` 之后，不能假设行首就是 `REG_SZ`。
fn parse_reg_sz(out: &str) -> Option<String> {
    for line in out.lines() {
        let Some(pos) = line.find("REG_SZ") else {
            continue;
        };
        let rest = line[pos + "REG_SZ".len()..].trim();
        if rest.is_empty() {
            return None;
        }
        return Some(rest.to_string());
    }
    None
}

/// 读取某个键的默认值（REG_SZ），不存在时返回 None
fn query_default_value(key: &str) -> Option<String> {
    let out = run_reg(&["query", key, "/ve"]).ok()?;
    parse_reg_sz(&out)
}

/// 归一化路径大小写与多余空格，避免 `"C:\...\Epub Reader.exe"` 与 `"c:\...\epub reader.exe"` 误判
fn normalize(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

/// 当前是否已经由本程序接管 `<ext>`（ProgID 一致且命令行指向当前 exe）
pub fn is_default_handler(ext: &str) -> bool {
    let Ok(ext) = normalize_ext(ext) else {
        return false;
    };
    let assoc = query_default_value(&format!(r"HKCU\Software\Classes\.{ext}"));
    if assoc.as_deref() != Some(progid(&ext).as_str()) {
        return false;
    }
    let cmd = query_default_value(&format!(
        r"HKCU\Software\Classes\{}\shell\open\command",
        progid(&ext)
    ));
    cmd.map(|c| normalize(&c) == normalize(&open_command()))
        .unwrap_or(false)
}

/// 注册为 `<ext>` 默认打开程序（写注册表），返回给用户看的中文结果
pub fn set_default_handler(ext: &str) -> Result<String, String> {
    let ext = normalize_ext(ext)?;
    let progid = progid(&ext);
    let exe = exe_path();
    if !std::path::Path::new(&exe).exists() {
        return Err(format!("找不到当前程序路径：{exe}"));
    }
    // 0) 记录接管前的扩展名默认值，撤销关联时据此还原
    let ext_key = format!(r"HKCU\Software\Classes\.{ext}");
    if let Some(prev) = query_default_value(&ext_key) {
        if prev != progid && !prev.trim().is_empty() {
            run_reg(&[
                "add",
                &format!(r"HKCU\Software\Classes\{progid}"),
                "/v",
                BACKUP_VALUE,
                "/t",
                "REG_SZ",
                "/d",
                &prev,
                "/f",
            ])
            .ok();
        }
    }
    // 1) ProgID 显示名
    run_reg(&[
        "add",
        &format!(r"HKCU\Software\Classes\{progid}"),
        "/ve",
        "/t",
        "REG_SZ",
        "/d",
        type_name(&ext),
        "/f",
    ])?;
    // 2) 打开命令：有引号地传文件路径，才能兼容带空格的目录
    run_reg(&[
        "add",
        &format!(r"HKCU\Software\Classes\{progid}\shell\open\command"),
        "/ve",
        "/t",
        "REG_SZ",
        "/d",
        &open_command(),
        "/f",
    ])?;
    // 3) 默认图标 = exe 自身图标
    run_reg(&[
        "add",
        &format!(r"HKCU\Software\Classes\{progid}\DefaultIcon"),
        "/ve",
        "/t",
        "REG_SZ",
        "/d",
        &format!("{exe},0"),
        "/f",
    ])?;
    // 4) 关联扩展名 → 本 ProgID
    run_reg(&["add", &ext_key, "/ve", "/t", "REG_SZ", "/d", &progid, "/f"])?;
    // 5) 顺手登记「打开方式」候选，资源管理器右键菜单里能看到 Epub Reader
    run_reg(&[
        "add",
        &format!("{ext_key}\\OpenWithProgids"),
        "/v",
        &progid,
        "/t",
        "REG_SZ",
        "/d",
        "",
        "/f",
    ])?;
    // 6) 登记 Applications 项，系统「打开方式」列表里能直接找到本程序
    run_reg(&[
        "add",
        r"HKCU\Software\Classes\Applications\EpubReader.exe\shell\open\command",
        "/ve",
        "/t",
        "REG_SZ",
        "/d",
        &open_command(),
        "/f",
    ])
    .ok();
    // 7) SupportedTypes 登记，让系统「打开方式」知道本程序支持这个扩展名
    run_reg(&[
        "add",
        r"HKCU\Software\Classes\Applications\EpubReader.exe\SupportedTypes",
        "/v",
        &format!(".{ext}"),
        "/t",
        "REG_SZ",
        "/d",
        "",
        "/f",
    ])
    .ok();
    Ok(format!(
        "已写入 .{ext} 关联注册项。接下来会弹出系统「打开方式」对话框——选择 Epub Reader 并确认即可设为默认。"
    ))
}

/// 弹出系统「打开方式」对话框，由 Windows 正式登记默认程序（Win10/11 必要步骤）。
///
/// `sample` 是带该扩展名的文件路径（优先传当前打开的书）；不传则在临时目录
/// 造一个空样例文件。对话框里选 Epub Reader 并确认后，Windows 自己写
/// UserChoice，这是唯一可靠的「设为默认」途径。
#[cfg(windows)]
pub fn open_system_dialog(ext: &str, sample: Option<&std::path::Path>) -> Result<(), String> {
    let ext = normalize_ext(ext)?;
    let sample_path = match sample {
        Some(p) => p.to_path_buf(),
        None => {
            let p = std::env::temp_dir().join(format!("EpubReader 示例.{ext}"));
            let _ = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(false)
                .open(&p);
            p
        }
    };
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::{SHOpenWithDialog, OPENASINFO, OAIF_ALLOW_REGISTRATION};
    // windows-sys 0.61 未导出 OAIF_REGISTER_DEFAULT(0x2)：确定后直接登记为默认
    const OAIF_REGISTER_DEFAULT: i32 = 0x2;

    let wfile: Vec<u16> = std::ffi::OsStr::new(&sample_path)
        .encode_wide()
        .chain(Some(0))
        .collect();
    let info = OPENASINFO {
        pcszFile: wfile.as_ptr(),
        pcszClass: std::ptr::null(),
        oaifInFlags: OAIF_ALLOW_REGISTRATION | OAIF_REGISTER_DEFAULT,
    };
    let ok = unsafe { SHOpenWithDialog(std::ptr::null_mut(), &info) };
    if ok != 0 {
        return Err("系统「打开方式」对话框未完成（可能被取消）。可稍后在 Windows「设置 → 默认应用」里手动确认。".to_string());
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn open_system_dialog(_ext: &str, _sample: Option<&std::path::Path>) -> Result<(), String> {
    Err("仅支持 Windows".to_string())
}

/// 撤销本程序的关联（有备份就还原原有默认值，否则交给系统重新询问）
pub fn clear_default_handler(ext: &str) -> Result<String, String> {
    let ext = normalize_ext(ext)?;
    let progid = progid(&ext);
    let ext_key = format!(r"HKCU\Software\Classes\.{ext}");
    let backup = query_value(&format!(r"HKCU\Software\Classes\{progid}"), BACKUP_VALUE);
    let restored = match backup {
        Some(prev) if !prev.trim().is_empty() => {
            run_reg(&["add", &ext_key, "/ve", "/t", "REG_SZ", "/d", &prev, "/f"]).ok();
            true
        }
        _ => {
            run_reg(&["delete", &ext_key, "/ve", "/f"]).ok();
            false
        }
    };
    let _ = run_reg(&["delete", &format!(r"HKCU\Software\Classes\{progid}"), "/f"]);
    let _ = run_reg(&["delete", &format!("{ext_key}\\OpenWithProgids"), &progid, "/f"]);
    Ok(if restored {
        format!("已移除 Epub Reader 的 .{ext} 关联，并还原了接管前的默认打开方式。")
    } else {
        format!("已移除 Epub Reader 的 .{ext} 关联，系统会重新询问打开方式。")
    })
}

/// 供命令行/诊断使用：打印四种格式的当前关联状态
pub fn status_line() -> String {
    let mut lines = vec![format!("本程序路径: {}", exe_path())];
    for ext in EXTS {
        let assoc = query_default_value(&format!(r"HKCU\Software\Classes\.{ext}"))
            .unwrap_or_else(|| "（无默认值）".to_string());
        let mine = if is_default_handler(ext) { "是" } else { "否" };
        lines.push(format!(".{ext} 当前关联: {assoc} | 由 Epub Reader 接管: {mine}"));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_case_and_space() {
        assert_eq!(normalize("\"C:\\A B\\x.exe\" \"%1\""), "\"c:\\a b\\x.exe\" \"%1\"");
        assert_eq!(normalize("a   b"), "a b");
    }

    #[test]
    fn parses_reg_query_output() {
        // reg query 的真实输出：值名在前、REG_SZ 在中间、值在最后
        let out = "\r\nHKEY_CURRENT_USER\\Software\\Classes\\.epub\r\n    (Default)    REG_SZ    application/epub\r\n\r\n";
        assert_eq!(parse_reg_sz(out).as_deref(), Some("application/epub"));
        assert_eq!(
            parse_reg_sz("    OriginalAssoc    REG_SZ    PROGID.X").as_deref(),
            Some("PROGID.X")
        );
        assert_eq!(parse_reg_sz("    (Default)    REG_SZ    "), None);
        assert_eq!(parse_reg_sz("没有任何值"), None);
    }

    #[test]
    fn command_shape() {
        // 命令行必须把文件参数带引号，否则带空格的路径打不开
        assert!(open_command().ends_with("\"%1\""));
    }

    #[test]
    fn ext_normalize_and_progids() {
        assert_eq!(normalize_ext(".AZW3").as_deref(), Ok("azw3"));
        assert_eq!(progid("azw3"), "EPUBRust.azw3");
        assert_eq!(progid("txt"), "EPUBRust.txt");
        assert_eq!(type_name("txt"), "文本文档");
        assert!(normalize_ext("pdf").is_err());
        // 四种格式都能规整，且 ProgID 各不相同
        let ids: Vec<_> = EXTS.iter().map(|e| progid(e)).collect();
        let mut sorted = ids.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(ids.len(), sorted.len(), "ProgID 不应重复");
    }
}
