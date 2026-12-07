//! 把 Epub Reader 注册为 .epub 的默认打开程序（仅当前用户，HKCU）。
//!
//! 只写当前用户注册表，不碰 HKLM、不需要管理员权限，也不会弹出 UAC。
//! 每一步都通过 `reg.exe` 显式指定目标键值，可逆：把 `.epub` 的默认值改回
//! 别的程序，或删掉 `HKCU\Software\Classes\EPUBRust.epub` 即可。

/// 自定义 ProgID（与市面上其他阅读器不冲突）
pub const PROGID: &str = "EPUBRust.epub";
/// 文件类型显示名
pub const TYPE_NAME: &str = "EPUB 电子书";
/// 接管前 `.epub` 原有默认值的备份值名，撤销关联时还原，避免弄丢用户原有设置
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

/// 当前是否已经由本程序接管 .epub（ProgID 一致且命令行指向当前 exe）
pub fn is_default_handler() -> bool {
    let assoc = query_default_value(r"HKCU\Software\Classes\.epub");
    if assoc.as_deref() != Some(PROGID) {
        return false;
    }
    let cmd = query_default_value(&format!(
        r"HKCU\Software\Classes\{PROGID}\shell\open\command"
    ));
    cmd.map(|c| normalize(&c) == normalize(&open_command()))
        .unwrap_or(false)
}

/// 归一化路径大小写与多余空格，避免 `"C:\...\Epub Reader.exe"` 与 `"c:\...\epub reader.exe"` 误判
fn normalize(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

/// 注册为 .epub 默认打开程序，返回给用户看的中文结果
pub fn set_default_handler() -> Result<String, String> {
    let exe = exe_path();
    if !std::path::Path::new(&exe).exists() {
        return Err(format!("找不到当前程序路径：{exe}"));
    }
    // 0) 记录接管前的 .epub 默认值，撤销关联时据此还原
    if let Some(prev) = query_default_value(r"HKCU\Software\Classes\.epub") {
        if prev != PROGID && !prev.trim().is_empty() {
            run_reg(&[
                "add",
                &format!(r"HKCU\Software\Classes\{PROGID}"),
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
        &format!(r"HKCU\Software\Classes\{PROGID}"),
        "/ve",
        "/t",
        "REG_SZ",
        "/d",
        TYPE_NAME,
        "/f",
    ])?;
    // 2) 打开命令：有引号地传文件路径，才能兼容带空格的目录
    run_reg(&[
        "add",
        &format!(r"HKCU\Software\Classes\{PROGID}\shell\open\command"),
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
        &format!(r"HKCU\Software\Classes\{PROGID}\DefaultIcon"),
        "/ve",
        "/t",
        "REG_SZ",
        "/d",
        &format!("{exe},0"),
        "/f",
    ])?;
    // 4) 关联 .epub → 本 ProgID
    run_reg(&[
        "add",
        r"HKCU\Software\Classes\.epub",
        "/ve",
        "/t",
        "REG_SZ",
        "/d",
        PROGID,
        "/f",
    ])?;
    // 5) 顺手登记「打开方式」候选，资源管理器右键菜单里能看到 Epub Reader
    run_reg(&[
        "add",
        &format!(r"HKCU\Software\Classes\.epub\OpenWithProgids"),
        "/v",
        PROGID,
        "/t",
        "REG_SZ",
        "/d",
        "",
        "/f",
    ])?;
    // 6) 通知外壳刷新关联（部分系统需要显式通知才会立刻生效）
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
    if is_default_handler() {
        Ok("已设置为 .epub 默认打开程序（当前用户）。双击 EPUB 将直接用 Epub Reader 打开。".to_string())
    } else {
        Ok("已写入关联注册项。若双击仍由其他程序打开，请在 Windows「设置 → 应用 → 默认应用」里把 .epub 选为 Epub Reader。".to_string())
    }
}

/// 撤销本程序的关联（有备份就还原原有默认值，否则交给系统重新询问）
pub fn clear_default_handler() -> Result<String, String> {
    let backup = query_value(&format!(r"HKCU\Software\Classes\{PROGID}"), BACKUP_VALUE);
    let restored = match backup {
        Some(prev) if !prev.trim().is_empty() => {
            run_reg(&[
                "add",
                r"HKCU\Software\Classes\.epub",
                "/ve",
                "/t",
                "REG_SZ",
                "/d",
                &prev,
                "/f",
            ])
            .ok();
            true
        }
        _ => {
            run_reg(&["delete", r"HKCU\Software\Classes\.epub", "/ve", "/f"]).ok();
            false
        }
    };
    let _ = run_reg(&["delete", &format!(r"HKCU\Software\Classes\{PROGID}"), "/f"]);
    let _ = run_reg(&["delete", &format!(r"HKCU\Software\Classes\.epub\OpenWithProgids"), PROGID, "/f"]);
    Ok(if restored {
        "已移除 Epub Reader 的 .epub 关联，并还原了接管前的默认打开方式。".to_string()
    } else {
        "已移除 Epub Reader 的 .epub 关联，系统会重新询问打开方式。".to_string()
    })
}

/// 供命令行/诊断使用：打印当前关联状态
pub fn status_line() -> String {
    let assoc = query_default_value(r"HKCU\Software\Classes\.epub")
        .unwrap_or_else(|| "（无默认值）".to_string());
    let cmd = query_default_value(&format!(r"HKCU\Software\Classes\{PROGID}\shell\open\command"))
        .unwrap_or_else(|| "（未注册）".to_string());
    format!(
        ".epub 默认值: {assoc}\nProgID {PROGID} 打开命令: {cmd}\n当前是否由 Epub Reader 接管: {}\n本程序路径: {}",
        if is_default_handler() { "是" } else { "否" },
        exe_path()
    )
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
}
