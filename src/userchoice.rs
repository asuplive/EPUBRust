//! 一键接管文件关联的「最后一步」：由本程序自己写入 `UserChoice`。
//!
//! Windows 10/11 里资源管理器双击文件实际读取的是
//! `HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\FileExts\<ext>\UserChoice`，
//! 该键带 `Hash` 签名（算法公开但非标准 MD5），签名不对会被系统静默重置。
//! 所以旧版本只能弹系统「打开方式」对话框让用户再点一次——这正是
//! 「点了设置里的按钮，关联没接管」的根因。
//!
//! 这里按 SetUserFTA / PS-SFTA 的做法自己算签名并写键：
//! 1. 删掉旧的 UserChoice（Windows 对已存在键的写入做了保护，删了重建才写得进）；
//! 2. 重建键、写 `ProgId`；
//! 3. 读该键的 LastWriteTime（按分钟截断）作为签名时间戳，算出 `Hash` 写入；
//! 4. 读回校验，写 `ApplicationAssociationToasts`（抑制「如何打开」提示），
//!    再 `SHChangeNotify(SHCNE_ASSOCCHANGED)` 让资源管理器立即刷新。
//!
//! 全部只动 HKCU，不需要管理员权限。

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;

const FILEEXTS: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\FileExts";
const TOASTS: &str = r"Software\Microsoft\Windows\CurrentVersion\ApplicationAssociationToasts";

/// shell32.dll 里签名用的固定字符串（读不到资源时兜底）
const EXPERIENCE_FALLBACK: &str =
    "User Choice set via Windows User Experience {D18B6DD5-6124-4341-9318-804003BAFA0B}";

fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

// ---------------------------------------------------------------- MD5

const MD5_S: [u32; 64] = [
    7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9,
    14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10, 15,
    21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
];

const MD5_K: [u32; 64] = [
    0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
    0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
    0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
    0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
    0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
    0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
    0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
    0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
];

/// 标准 MD5（只用于算 UserChoice 签名，输入是 UTF-16LE 字节流）
fn md5(input: &[u8]) -> [u8; 16] {
    let mut a0: u32 = 0x67452301;
    let mut b0: u32 = 0xefcdab89;
    let mut c0: u32 = 0x98badcfe;
    let mut d0: u32 = 0x10325476;

    let mut msg = input.to_vec();
    let bit_len = (input.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    for chunk in msg.chunks(64) {
        let mut m = [0u32; 16];
        for (i, slot) in m.iter_mut().enumerate() {
            *slot = u32::from_le_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let tmp = d;
            d = c;
            c = b;
            let sum = a
                .wrapping_add(f)
                .wrapping_add(MD5_K[i])
                .wrapping_add(m[g]);
            b = b.wrapping_add(sum.rotate_left(MD5_S[i]));
            a = tmp;
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&a0.to_le_bytes());
    out[4..8].copy_from_slice(&b0.to_le_bytes());
    out[8..12].copy_from_slice(&c0.to_le_bytes());
    out[12..16].copy_from_slice(&d0.to_le_bytes());
    out
}

// -------------------------------------------------- UserChoice 签名（PS-SFTA 算法）

fn get_long(bytes: &[u8], idx: usize) -> u32 {
    u32::from_le_bytes([
        bytes[idx],
        bytes[idx + 1],
        bytes[idx + 2],
        bytes[idx + 3],
    ])
}

fn base64(bytes: &[u8]) -> String {
    const TBL: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TBL[(n >> 18) as usize & 63] as char);
        out.push(TBL[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            TBL[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TBL[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// 计算 UserChoice 的 `Hash` 值。
///
/// `base` = 小写化后的 `ext + sid + progid + hexDateTime + experience`，
/// `hexDateTime` 是 UserChoice 键 LastWriteTime 的 FILETIME（按分钟截断、16 位小写十六进制）。
pub fn compute_hash(base: &str) -> String {
    // UTF-16LE 字节流 + 结尾 0x0000，与系统写入时的内存布局一致
    let mut bytes: Vec<u8> = base
        .encode_utf16()
        .flat_map(|u| u.to_le_bytes())
        .collect();
    bytes.push(0);
    bytes.push(0);
    let digest = md5(&bytes);

    // 后续按 8 字节块读取，补足够的 0 避免越界（补 0 不影响数值）
    let mut buf = bytes.clone();
    buf.extend_from_slice(&[0u8; 16]);

    let length_base = bytes.len() as u32;
    let length = ((if length_base & 4 == 0 { 1 } else { 0 }) + (length_base >> 2)) - 1;
    if length <= 1 {
        return String::new();
    }
    let index = (length - 2) >> 1;
    let counter = index + 1;

    let mut out = [0u8; 16];

    // 第一遍
    let mut md51 = (get_long(&digest, 0) | 1).wrapping_add(0x69FB0000);
    let mut md52 = (get_long(&digest, 4) | 1).wrapping_add(0x13DB0000);
    let mut outhash1: u32 = 0;
    let mut cache: u32 = 0;
    let mut pdata = 0usize;
    for _ in 0..counter {
        let r0 = get_long(&buf, pdata).wrapping_add(outhash1);
        let r1 = get_long(&buf, pdata + 4);
        pdata += 8;
        let r2_0 = r0
            .wrapping_mul(md51)
            .wrapping_sub(0x10FA9605u32.wrapping_mul(r0 >> 16));
        let r2_1 = 0x79F8A395u32
            .wrapping_mul(r2_0)
            .wrapping_add(0x689B6B9Fu32.wrapping_mul(r2_0 >> 16));
        let r3 = 0xEA970001u32
            .wrapping_mul(r2_1)
            .wrapping_sub(0x3C101569u32.wrapping_mul(r2_1 >> 16));
        let r4 = r3.wrapping_add(r1);
        let r5 = cache.wrapping_add(r3);
        let r6_0 = r4
            .wrapping_mul(md52)
            .wrapping_sub(0x3CE8EC25u32.wrapping_mul(r4 >> 16));
        let r6_1 = 0x59C3AF2Du32
            .wrapping_mul(r6_0)
            .wrapping_sub(0x2232E0F1u32.wrapping_mul(r6_0 >> 16));
        outhash1 = 0x1EC90001u32
            .wrapping_mul(r6_1)
            .wrapping_add(0x35BD1EC9u32.wrapping_mul(r6_1 >> 16));
        let outhash2 = r5.wrapping_add(outhash1);
        cache = outhash2;
    }
    out[0..4].copy_from_slice(&outhash1.to_le_bytes());
    out[4..8].copy_from_slice(&cache.to_le_bytes());

    // 第二遍
    let mut md51 = get_long(&digest, 0) | 1;
    let md52 = get_long(&digest, 4) | 1;
    let mut outhash1: u32 = 0;
    let mut cache: u32 = 0;
    let mut pdata = 0usize;
    for _ in 0..counter {
        let r0 = get_long(&buf, pdata).wrapping_add(outhash1);
        pdata += 8;
        let r1_0 = r0.wrapping_mul(md51);
        let r1_1 = 0xB1110000u32
            .wrapping_mul(r1_0)
            .wrapping_sub(0x30674EEFu32.wrapping_mul(r1_0 >> 16));
        let r2_0 = 0x5B9F0000u32
            .wrapping_mul(r1_1)
            .wrapping_sub(0x78F7A461u32.wrapping_mul(r1_1 >> 16));
        let r2_1 = 0x12CEB96Du32
            .wrapping_mul(r2_0 >> 16)
            .wrapping_sub(0x46930000u32.wrapping_mul(r2_0));
        let r3 = 0x1D830000u32
            .wrapping_mul(r2_1)
            .wrapping_add(0x257E1D83u32.wrapping_mul(r2_1 >> 16));
        let r4 = md52.wrapping_mul(r3.wrapping_add(get_long(&buf, pdata - 4)));
        let r4_1 = 0x16F50000u32
            .wrapping_mul(r4)
            .wrapping_sub(0x5D8BE90Bu32.wrapping_mul(r4 >> 16));
        let r5_0 = 0x96FF0000u32
            .wrapping_mul(r4_1)
            .wrapping_sub(0x2C7C6901u32.wrapping_mul(r4_1 >> 16));
        let r5_1 = 0x2B890000u32
            .wrapping_mul(r5_0)
            .wrapping_add(0x7C932B89u32.wrapping_mul(r5_0 >> 16));
        outhash1 = 0x9F690000u32
            .wrapping_mul(r5_1)
            .wrapping_sub(0x405B6097u32.wrapping_mul(r5_1 >> 16));
        let outhash2 = outhash1.wrapping_add(cache).wrapping_add(r3);
        cache = outhash2;
    }
    out[8..12].copy_from_slice(&outhash1.to_le_bytes());
    out[12..16].copy_from_slice(&cache.to_le_bytes());

    let v1 = get_long(&out, 8) ^ get_long(&out, 0);
    let v2 = get_long(&out, 12) ^ get_long(&out, 4);
    let mut final_bytes = [0u8; 8];
    final_bytes[0..4].copy_from_slice(&v1.to_le_bytes());
    final_bytes[4..8].copy_from_slice(&v2.to_le_bytes());
    base64(&final_bytes)
}

/// 把 FILETIME 按「分钟」截断后格式化成 16 位小写十六进制
pub fn hex_datetime(ft: u64) -> String {
    let truncated = ft - (ft % 600_000_000);
    format!("{truncated:016x}")
}

/// 拼签名原文：ext（带点）+ SID + ProgId + 时间戳 + experience，整体小写
pub fn hash_base(ext: &str, sid: &str, progid: &str, hex_dt: &str, experience: &str) -> String {
    format!("{ext}{sid}{progid}{hex_dt}{experience}").to_lowercase()
}

// -------------------------------------------------- 当前用户 SID / experience

/// 当前进程令牌里的用户 SID 字符串（`S-1-5-21-...`）
pub fn current_sid() -> Result<String, String> {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LocalFree};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err("无法读取当前用户令牌（OpenProcessToken 失败）".to_string());
        }
        let mut needed: u32 = 0;
        GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
        if needed == 0 {
            CloseHandle(token);
            return Err("无法查询令牌用户信息".to_string());
        }
        let mut buf = vec![0u8; needed as usize];
        let ok = GetTokenInformation(
            token,
            TokenUser,
            buf.as_mut_ptr() as *mut core::ffi::c_void,
            needed,
            &mut needed,
        );
        CloseHandle(token);
        if ok == 0 {
            return Err("无法读取令牌用户信息".to_string());
        }
        let token_user = &*(buf.as_ptr() as *const TOKEN_USER);
        let mut sid_str: *mut u16 = std::ptr::null_mut();
        if ConvertSidToStringSidW(token_user.User.Sid, &mut sid_str) == 0 {
            return Err("无法把用户 SID 转成字符串".to_string());
        }
        let mut len = 0usize;
        while *sid_str.add(len) != 0 {
            len += 1;
        }
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(sid_str, len));
        LocalFree(sid_str as *mut core::ffi::c_void);
        Ok(s)
    }
}

/// 从 shell32.dll 里取出签名用的 experience 字符串（取不到就用已知常量）
pub fn experience_string() -> String {
    let sysroot = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
    let dll = std::path::Path::new(&sysroot)
        .join("System32")
        .join("shell32.dll");
    let Ok(bytes) = std::fs::read(&dll) else {
        return EXPERIENCE_FALLBACK.to_string();
    };
    const MARK: &str = "User Choice set via Windows User Experience";
    let needle: Vec<u8> = MARK.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
    // 逐字节找 UTF-16 编码的标记串
    let mut found = None;
    if bytes.len() >= needle.len() {
        for i in 0..=(bytes.len() - needle.len()) {
            if bytes[i..i + needle.len()] == needle[..] {
                found = Some(i);
                break;
            }
        }
    }
    let Some(start) = found else {
        return EXPERIENCE_FALLBACK.to_string();
    };
    // 一直读到 `}`（含），按 UTF-16 解码
    let mut u16s = Vec::new();
    let mut i = start;
    while i + 1 < bytes.len() {
        let c = u16::from_le_bytes([bytes[i], bytes[i + 1]]);
        u16s.push(c);
        i += 2;
        if c == u16::from(b'}') {
            break;
        }
    }
    let s = String::from_utf16_lossy(&u16s);
    if s.starts_with(MARK) && s.ends_with('}') {
        s
    } else {
        EXPERIENCE_FALLBACK.to_string()
    }
}

// -------------------------------------------------- 注册表读写（HKCU）

#[cfg(windows)]
mod reg {
    use super::wide;
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_CREATE_KEY_DISPOSITION,
        REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey, RegCreateKeyExW, RegDeleteKeyW,
        RegOpenKeyExW, RegQueryInfoKeyW, RegQueryValueExW, RegSetValueExW,
    };

    pub struct Key(pub HKEY);

    impl Drop for Key {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { RegCloseKey(self.0) };
            }
        }
    }

    fn err(code: u32, what: &str) -> String {
        format!("{what}失败（Win32 错误码 {code}，通常是安全软件拦截了注册表写入）")
    }

    /// 打开（不存在时可创建）普通子键
    pub fn create(path: &str) -> Result<Key, String> {
        let mut key: HKEY = std::ptr::null_mut();
        let mut disp: REG_CREATE_KEY_DISPOSITION = 0;
        let rc = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                wide(path).as_ptr(),
                0,
                std::ptr::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_READ | KEY_WRITE,
                std::ptr::null(),
                &mut key,
                &mut disp,
            )
        };
        if rc != ERROR_SUCCESS {
            return Err(err(rc, &format!("创建注册表键 {path} ")));
        }
        Ok(Key(key))
    }

    /// 以只读方式打开子键
    pub fn open(path: &str) -> Result<Key, String> {
        let mut key: HKEY = std::ptr::null_mut();
        let rc = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                wide(path).as_ptr(),
                0,
                KEY_READ,
                &mut key,
            )
        };
        if rc != ERROR_SUCCESS {
            return Err(err(rc, &format!("打开注册表键 {path} ")));
        }
        Ok(Key(key))
    }

    /// 删除子键：先按子键删除，失败再尝试用「打开 + 删」的路径
    pub fn delete_subkey(parent: &str, sub: &str) -> Result<(), String> {
        let parent_key = create(parent)?;
        let rc = unsafe { RegDeleteKeyW(parent_key.0, wide(sub).as_ptr()) };
        if rc == ERROR_SUCCESS || rc == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        Err(err(rc, &format!("删除 {parent}\\{sub} ")))
    }

    pub fn set_sz(key: &Key, name: &str, value: &str) -> Result<(), String> {
        let data = wide(value);
        let bytes =
            unsafe { std::slice::from_raw_parts(data.as_ptr() as *const u8, data.len() * 2) };
        let rc = unsafe {
            RegSetValueExW(
                key.0,
                wide(name).as_ptr(),
                0,
                REG_SZ,
                bytes.as_ptr(),
                bytes.len() as u32,
            )
        };
        if rc != ERROR_SUCCESS {
            return Err(err(rc, &format!("写入值 {name} ")));
        }
        Ok(())
    }

    pub fn set_dword(key: &Key, name: &str, value: u32) -> Result<(), String> {
        let bytes = value.to_le_bytes();
        let rc = unsafe {
            RegSetValueExW(
                key.0,
                wide(name).as_ptr(),
                0,
                4, // REG_DWORD
                bytes.as_ptr(),
                bytes.len() as u32,
            )
        };
        if rc != ERROR_SUCCESS {
            return Err(err(rc, &format!("写入值 {name} ")));
        }
        Ok(())
    }

    pub fn get_sz(key: &Key, name: &str) -> Option<String> {
        let mut ty: u32 = 0;
        let mut size: u32 = 0;
        let rc = unsafe {
            RegQueryValueExW(
                key.0,
                wide(name).as_ptr(),
                std::ptr::null_mut(),
                &mut ty,
                std::ptr::null_mut(),
                &mut size,
            )
        };
        if rc != ERROR_SUCCESS || size == 0 {
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        let rc = unsafe {
            RegQueryValueExW(
                key.0,
                wide(name).as_ptr(),
                std::ptr::null_mut(),
                &mut ty,
                buf.as_mut_ptr(),
                &mut size,
            )
        };
        if rc != ERROR_SUCCESS {
            return None;
        }
        let u16s: Vec<u16> = buf
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .take_while(|c| *c != 0)
            .collect();
        Some(String::from_utf16_lossy(&u16s))
    }

    /// 该键的 LastWriteTime（FILETIME 计数）
    pub fn last_write(key: &Key) -> Option<u64> {
        let mut ft = windows_sys::Win32::Foundation::FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let rc = unsafe {
            RegQueryInfoKeyW(
                key.0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut ft,
            )
        };
        if rc != ERROR_SUCCESS {
            return None;
        }
        Some(((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64)
    }
}

/// 读某个扩展名当前生效的 ProgId（优先 UserChoice，其次 Classes 默认值）
pub fn current_progid(ext: &str) -> Option<String> {
    #[cfg(windows)]
    {
        let path = format!(r"{FILEEXTS}\.{ext}\UserChoice");
        if let Ok(k) = reg::open(&path) {
            if let Some(p) = reg::get_sz(&k, "ProgId") {
                if !p.trim().is_empty() {
                    return Some(p);
                }
            }
        }
    }
    None
}

/// 一键接管 `<ext>` → `progid`：写 UserChoice（含签名）并通知资源管理器刷新。
///
/// 成功后双击 `<ext>` 文件就直接用 `progid` 打开，无需再点任何对话框。
pub fn claim(ext: &str, progid: &str) -> Result<(), String> {
    let ext_dot = format!(".{}", ext.trim_start_matches('.'));
    let sid = current_sid()?;
    let experience = experience_string();
    let uc_path = format!(r"{FILEEXTS}\{ext_dot}\UserChoice");

    // 1) Windows 保护已存在的 UserChoice 键（写值会被拒绝），必须删了重建
    #[cfg(windows)]
    {
        reg::delete_subkey(&format!(r"{FILEEXTS}\{ext_dot}"), "UserChoice")
            .map_err(|e| format!("无法清除旧的 UserChoice：{e}"))?;
    }

    #[cfg(windows)]
    {
        // 2) 建键 + 写 ProgId
        let key = reg::create(&uc_path)?;
        reg::set_sz(&key, "ProgId", progid)?;

        // 3) 用该键的 LastWriteTime（分钟截断）算签名，写 Hash；
        //    跨分钟边界时时间戳会变，重算一次即可
        let mut written = None;
        for _ in 0..3 {
            let ft = reg::last_write(&key).ok_or("无法读取 UserChoice 键的时间戳")?;
            let hex = hex_datetime(ft);
            let base = hash_base(&ext_dot, &sid, progid, &hex, &experience);
            let hash = compute_hash(&base);
            if hash.is_empty() {
                return Err("签名计算失败（base 串过长）".to_string());
            }
            reg::set_sz(&key, "Hash", &hash)?;
            let ft2 = reg::last_write(&key).ok_or("无法读取 UserChoice 键的时间戳")?;
            if hex_datetime(ft2) == hex {
                written = Some(hash);
                break;
            }
        }
        let hash = written.ok_or("写入签名时多次跨分钟边界，请重试")?;

        // 4) 读回校验
        let back_p = reg::get_sz(&key, "ProgId").unwrap_or_default();
        let back_h = reg::get_sz(&key, "Hash").unwrap_or_default();
        if back_p != progid || back_h != hash {
            return Err("签名写入后读回不一致（可能被安全软件拦截）".to_string());
        }

        // 5) 抑制「你希望如何打开此文件」提示
        if let Ok(t) = reg::create(TOASTS) {
            let _ = reg::set_dword(&t, &format!("{progid}_{ext_dot}"), 0);
        }

        // 6) 通知资源管理器关联已改变（立即生效，不用重启）
        use windows_sys::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};
        unsafe {
            SHChangeNotify(
                SHCNE_ASSOCCHANGED as i32,
                SHCNF_IDLIST,
                std::ptr::null(),
                std::ptr::null(),
            );
        }
    }

    // 顺带把 Classes 下 .ext 默认值也指向本 ProgId（旧版资源管理器与
    // 「打开方式」列表都看这个），这一步失败不影响 UserChoice 生效
    let _ = crate::assoc::register_ext_mapping(ext, progid);
    Ok(())
}

/// 撤销本程序写过的 UserChoice（「移除关联」时调用），并刷新资源管理器
pub fn drop_claim(ext: &str) -> Result<(), String> {
    let ext_dot = format!(".{}", ext.trim_start_matches('.'));
    #[cfg(windows)]
    {
        reg::delete_subkey(&format!(r"{FILEEXTS}\{ext_dot}"), "UserChoice")?;
        use windows_sys::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};
        unsafe {
            SHChangeNotify(
                SHCNE_ASSOCCHANGED as i32,
                SHCNF_IDLIST,
                std::ptr::null(),
                std::ptr::null(),
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn hex(bytes: &[u8; 16]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn md5_known_vectors() {
        assert_eq!(hex(&md5(b"")), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(hex(&md5(b"abc")), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            hex(&md5(b"The quick brown fox jumps over the lazy dog")),
            "9e107d9d372bb6826bd81d3542a419d6"
        );
    }

    #[test]
    fn hex_datetime_truncates_to_minute() {
        // 600000000 = 1 分钟（以 100ns 为单位）。
        // 注意期望值必须按 `ft - ft % 600_000_000` 计算：0.4.4 里原期望串
        // 「01dd49084349d400 / 00000005f5e10000」是笔误（毫秒与 100ns 混用），
        // 与本函数无关，导致该测试必然失败。这里修正为真实截断结果。
        assert_eq!(hex_datetime(0x01dd49084349d40e), "01dd49082fb5ea00");
        assert_eq!(hex_datetime(600_000_000), "0000000023c34600");
    }

    #[test]
    fn hash_base_lowercases() {
        let b = hash_base(".EPUB", "S-1-5-21-1", "EPUBRust.Epub", "ABC123", "Exp {X}");
        assert_eq!(b, ".epubS-1-5-21-1".to_lowercase() + &"epubrust.epubabc123exp {x}");
    }

    #[test]
    fn base64_matches_known() {
        assert_eq!(base64(b"\x00\x00"), "AAA=");
        assert_eq!(base64(b"abcd"), "YWJjZA==");
    }
}
