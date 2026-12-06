//! 系统剪贴板写入（文本 + 位图）。
//!
//! egui / eframe 自带的复制通道只有文本（`Context::copy_text`），阅读器里
//! 「选中图片 → Ctrl+C」必须自己落到 Win32 剪贴板。这里只做两件事：
//!
//! * [`set_text`]：写 `CF_UNICODETEXT`（UTF-16LE + 结尾 NUL）；
//! * [`set_image_rgba`]：把 RGBA8 像素转成 32 位 `CF_DIB`（BITMAPINFOHEADER，
//!   bottom-up，BI_RGB）写进剪贴板。DIB 是 Word / 画图 / 微信 / QQ 粘贴时
//!   接受度最高的位图格式；`CF_BITMAP`（DDB）贴到 Word 里经常变成空白。
//!
//! 三种格式可以同时塞进同一个剪贴板：`set_all` 只 `OpenClipboard` 一次、
//! `EmptyClipboard` 一次，先放文本再放位图，这样粘到编辑器拿到文字、粘到
//! 画图拿到图片。分两次 Open/Empty 会互相清空，所以必须合并。

/// 把 RGBA8 像素写成 32 位 DIB 字节块（含 BITMAPINFOHEADER）。
///
/// 兼容性说明：这里固定 32bpp + `BI_RGB` + 自底向上行序。32bpp 的 DIB 在
/// Windows 上按 BMP 规范要带 alpha 通道，但多数应用（画图、Office、聊天工具）
/// 都按「忽略 alpha、按 BGRA 读」处理，因此 alpha 一律写 0xFF 而不是原始值，
/// 避免半透明像素粘出去变成黑洞。
pub fn rgba_to_dib(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    let w = width.max(1);
    let h = height.max(1);
    let px_bytes = (w as usize) * (h as usize) * 4;
    let mut out = Vec::with_capacity(40 + px_bytes);
    // BITMAPINFOHEADER
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(w as i32).to_le_bytes());
    out.extend_from_slice(&(h as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    out.extend_from_slice(&(px_bytes as u32).to_le_bytes());
    out.extend_from_slice(&2835i32.to_le_bytes()); // 72 dpi
    out.extend_from_slice(&2835i32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    // 像素：bottom-up，BGRA
    for y in (0..h).rev() {
        let row = (y as usize) * (w as usize) * 4;
        for x in 0..w as usize {
            let i = row + x * 4;
            if i + 3 < rgba.len() {
                out.push(rgba[i + 2]);
                out.push(rgba[i + 1]);
                out.push(rgba[i]);
                out.push(0xff);
            } else {
                out.extend_from_slice(&[0, 0, 0, 0xff]);
            }
        }
    }
    out
}

#[cfg(windows)]
mod win {
    use std::ffi::c_void;

    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{
        GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock,
    };
    // windows-sys 0.61 把剪贴板格式常量放在 Win32::System::Ole 下
    use windows_sys::Win32::System::Ole::{CF_DIB, CF_UNICODETEXT};

    // windows-sys 0.61 的 Memory 模块只导出 Alloc/Lock/Unlock/ReAlloc，
    // 没有 GlobalFree；失败回滚要释放这块全局内存，这里直接链 kernel32。
    unsafe extern "system" {
        fn GlobalFree(hmem: *mut c_void) -> *mut c_void;
    }

    /// 打开剪贴板并清空，失败返回 false（被其它进程占用时很常见）。
    fn open() -> bool {
        // 焦点窗口传空：剪贴板本身不属于某个窗口，空句柄合法。
        unsafe { OpenClipboard(std::ptr::null_mut::<c_void>() as HWND) != 0 }
    }

    /// 把一段字节搬进全局内存句柄并交给剪贴板（失败时自己释放）。
    unsafe fn put(format: u32, bytes: &[u8]) -> bool {
        unsafe {
            let h = GlobalAlloc(GMEM_MOVEABLE, bytes.len());
            if h.is_null() {
                return false;
            }
            let p = GlobalLock(h) as *mut u8;
            if p.is_null() {
                GlobalFree(h);
                return false;
            }
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
            GlobalUnlock(h);
            if SetClipboardData(format, h).is_null() {
                GlobalFree(h);
                return false;
            }
            // 成功 Set 之后内存归系统所有，不能再 GlobalFree
            true
        }
    }

    /// 一次写入：可选 UTF-16 文本 + 可选 DIB 位图。返回是否至少写入一种格式。
    pub fn set_all(text: Option<&str>, dib: Option<&[u8]>) -> bool {
        if text.is_none() && dib.is_none() {
            return false;
        }
        if !open() {
            return false;
        }
        let mut ok = false;
        unsafe {
            EmptyClipboard();
            if let Some(t) = text {
                // CF_UNICODETEXT 要求 UTF-16LE 且以 NUL 结尾
                let mut units: Vec<u16> = t.encode_utf16().collect();
                units.push(0);
                let mut bytes = Vec::with_capacity(units.len() * 2);
                for u in units {
                    bytes.extend_from_slice(&u.to_le_bytes());
                }
                ok |= put(CF_UNICODETEXT as u32, &bytes);
            }
            if let Some(b) = dib {
                ok |= put(CF_DIB as u32, b);
            }
            CloseClipboard();
        }
        ok
    }
}

/// 写文本到系统剪贴板。
#[cfg(windows)]
pub fn set_text(text: &str) -> bool {
    win::set_all(Some(text), None)
}

/// 写 RGBA8 位图到系统剪贴板（内部转 32 位 DIB）。
#[cfg(windows)]
pub fn set_image_rgba(width: u32, height: u32, rgba: &[u8]) -> bool {
    let dib = rgba_to_dib(width, height, rgba);
    win::set_all(None, Some(&dib))
}

/// 文本 + 位图同时写入（可在同一剪贴板里共存）。
#[cfg(windows)]
pub fn set_text_and_image(text: &str, width: u32, height: u32, rgba: &[u8]) -> bool {
    let dib = rgba_to_dib(width, height, rgba);
    win::set_all(Some(text), Some(&dib))
}

#[cfg(not(windows))]
pub fn set_text(_text: &str) -> bool {
    false
}

#[cfg(not(windows))]
pub fn set_image_rgba(_width: u32, _height: u32, _rgba: &[u8]) -> bool {
    false
}

#[cfg(not(windows))]
pub fn set_text_and_image(_text: &str, _width: u32, _height: u32, _rgba: &[u8]) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dib_header_is_40_bytes_and_bottom_up() {
        // 2×2：左上红、右上绿、左下蓝、右下白
        let rgba = [
            255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
        ];
        let dib = rgba_to_dib(2, 2, &rgba);
        assert_eq!(dib.len(), 40 + 2 * 2 * 4);
        let mut hdr = [0u8; 4];
        hdr.copy_from_slice(&dib[0..4]);
        assert_eq!(u32::from_le_bytes(hdr), 40);
        let mut w = [0u8; 4];
        w.copy_from_slice(&dib[4..8]);
        assert_eq!(i32::from_le_bytes(w), 2);
        // bottom-up：第一行像素应是原图最后一行（蓝、白）
        assert_eq!(&dib[40..44], &[255, 0, 0, 255]);
    }
}
