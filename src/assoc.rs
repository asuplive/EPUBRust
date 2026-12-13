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

/// 各格式在 exe 内的图标索引，与 `assets/app.rc` 的 ICON 声明顺序一一对应。
/// 应用图标固定为索引 0；epub/azw3/mobi/txt 依次是 1/2/3/4。
/// 未知扩展名回退到应用图标（0）。
pub fn icon_index(ext: &str) -> i32 {
    match ext.trim_start_matches('.').to_ascii_lowercase().as_str() {
        "epub" => 1,
        "azw3" => 2,
        "mobi" => 3,
        "txt" => 4,
        _ => 0,
    }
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
    let stdout = decode_reg_bytes(&out.stdout);
    if !out.status.success() {
        let err = decode_reg_bytes(&out.stderr).trim().to_string();
        return Err(if err.is_empty() {
            "注册表写入被系统拒绝".to_string()
        } else {
            err
        });
    }
    Ok(stdout)
}

/// 解码 reg.exe 的输出。
///
/// 中文 Windows 上 reg.exe 按系统 ANSI 代码页（GBK）输出，路径里的中文用户名
/// 直接按 UTF-8 解码会变成替换字符 —— 命令行比对就永远不相等，状态会误报
/// 「未接管」。先试 UTF-8，失败再按 GBK 解码。
fn decode_reg_bytes(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(_) => encoding_rs::GBK.decode(bytes).0.into_owned(),
    }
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

/// 当前是否已经由本程序接管 `<ext>`。
///
/// 双击文件时 Explorer 优先看 `FileExts\<ext>\UserChoice`，有该键时它才是
/// **真正生效**的默认程序（Classes 下的默认值只是「打开方式」候选与旧版回退）。
/// 所以这里先看 UserChoice：它指向本 ProgID 才算接管成功。
pub fn is_default_handler(ext: &str) -> bool {
    let Ok(ext) = normalize_ext(ext) else {
        return false;
    };
    let mine = progid(&ext);
    let uc = crate::userchoice::current_progid(&ext);
    let effective = match uc {
        Some(p) => p,
        None => match query_default_value(&format!(r"HKCU\Software\Classes\.{ext}")) {
            Some(p) => p,
            None => return false,
        },
    };
    if effective != mine {
        return false;
    }
    // 命令行必须指向当前 exe（程序被移动/换版本时状态要如实变成「未接管」）
    let cmd = query_default_value(&format!(
        r"HKCU\Software\Classes\{mine}\shell\open\command"
    ));
    cmd.map(|c| normalize(&c) == normalize(&open_command()))
        .unwrap_or(false)
}

/// 只写「扩展名 → ProgID」映射与「打开方式」候选（不弹对话框、不碰 UserChoice）。
///
/// 由 [`crate::userchoice::claim`] 在写完 UserChoice 后调用，也可单独使用。
pub fn register_ext_mapping(ext: &str, progid: &str) -> Result<(), String> {
    let ext = normalize_ext(ext)?;
    let ext_key = format!(r"HKCU\Software\Classes\.{ext}");
    run_reg(&[
        "add", &ext_key, "/ve", "/t", "REG_SZ", "/d", progid, "/f",
    ])?;
    run_reg(&[
        "add",
        &format!("{ext_key}\\OpenWithProgids"),
        "/v",
        progid,
        "/t",
        "REG_SZ",
        "/d",
        "",
        "/f",
    ])
    .ok();
    Ok(())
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
    // 3) 默认图标 = 该格式的专用图标（exe 内嵌的第 N 个图标组，0 是应用图标）
    run_reg(&[
        "add",
        &format!(r"HKCU\Software\Classes\{progid}\DefaultIcon"),
        "/ve",
        "/t",
        "REG_SZ",
        "/d",
        &format!("{exe},{}", icon_index(&ext)),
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
    Ok(format!("已登记 .{ext} 的「Epub Reader」打开方式。"))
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

/// 校正已经由本程序接管的格式的图标（升级到新版图标后无需用户重新点「设为默认」）。
///
/// 只在确认该格式确实由本程序接管、且当前 DefaultIcon 与期望值不一致时才写注册表，
/// 因此是幂等的，也不会碰用户的其他关联。
pub fn sync_icons() {
    let exe = exe_path();
    for ext in EXTS {
        if !is_default_handler(ext) {
            continue;
        }
        let key = format!(r"HKCU\Software\Classes\{}\DefaultIcon", progid(ext));
        let want = format!("{exe},{}", icon_index(ext));
        if query_default_value(&key).as_deref() != Some(want.as_str()) {
            let _ = run_reg(&[
                "add", &key, "/ve", "/t", "REG_SZ", "/d", &want, "/f",
            ]);
        }
    }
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
    // 关键：删掉本程序写过的 UserChoice，否则 Windows 仍会按它打开本程序
    let _ = crate::userchoice::drop_claim(&ext);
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
        // 图标索引必须与 assets/app.rc 的 ICON 声明顺序一致：0=应用, 1=epub, 2=azw3, 3=mobi, 4=txt
        assert_eq!(icon_index("epub"), 1);
        assert_eq!(icon_index("azw3"), 2);
        assert_eq!(icon_index("mobi"), 3);
        assert_eq!(icon_index("txt"), 4);
        assert_eq!(icon_index(".TXT"), 4);
        assert_eq!(icon_index("pdf"), 0, "未知格式回退到应用图标");
        // 四种格式都能规整，且 ProgID 各不相同
        let ids: Vec<_> = EXTS.iter().map(|e| progid(e)).collect();
        let mut sorted = ids.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(ids.len(), sorted.len(), "ProgID 不应重复");
    }
}
