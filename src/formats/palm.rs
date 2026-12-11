//! PalmDoc 家族：PDB（PalmDOC 纯文本）、MOBI、AZW3（KF8）。
//!
//! 这三种格式共用一套容器：Palm Database（PDB）文件头 + 记录偏移表。
//! 记录 0 里依次是 PalmDOC 头（压缩方式 / 文本长度 / 记录数 / 记录长度）
//! 与 MOBI 头（编码、EXTH 元数据、图片起始记录号等）。
//!
//! 0.3.6 起本模块不再把正文拍平成纯文本，而是按 Kindle 内核的方式还原：
//!
//! * 容器层：分离 KF7 流与 KF8 流（`BOUNDARY` 双版本混合文件）、扫描图片 /
//!   内嵌字体 / FDST 流表记录，DRM 加密直接拒绝；
//! * 解压层：PalmDOC LZ77、HUFF/CDIC、资源记录的 zlib，都要先裁 trailered
//!   对齐填充再进解压；
//! * 语义层：保留原始 HTML/XHTML 标记，不做 `strip_markup` 式清洗，
//!   `mbp:pagebreak`、`<font>`、`<table>`、`<img>` 全部交给
//!   [`crate::html::parse_chapter`] 按 CSS 语义排版；
//! * 样式层：书内 `<style>` 汇总成一份虚拟样式表登记进 manifest，Kindle 私有
//!   `@media amzn-kf8` / `@media amzn-mobi` 由 [`crate::css::MediaProfile`] 分流；
//! * 资源层：图片与内嵌字体登记为 `res/img/`、`res/font/` 下的虚拟资源，
//!   上层解码与字体加载复用 EPUB 管线。
//!
//! 也就是说：AZW3 走 EPUB 那条完整排版管线（只多一层 Kindle 兼容补丁），
//! MOBI7 走同一管线的轻量子集（不套现代 CSS，只认块级 / 字体 / 分页标记）。

use std::path::Path;

use crate::book::FlatBook;
use crate::css::MediaProfile;
use crate::formats::plain;
use crate::util;

const COMPRESSION_NONE: u16 = 1;
const COMPRESSION_PALMDOC: u16 = 2;
const COMPRESSION_HUFFCDIC: u16 = 17480;

/// PDB 记录表。
struct Pdb {
    data: Vec<u8>,
    offsets: Vec<usize>,
}

impl Pdb {
    fn parse(bytes: Vec<u8>) -> Result<Pdb, String> {
        if bytes.len() < 78 {
            return Err("文件太小，不是有效的 PDB / MOBI 文件".to_string());
        }
        let declared = u16::from_be_bytes([bytes[76], bytes[77]]) as usize;
        if declared == 0 {
            return Err("PDB 记录数为 0，文件可能已损坏".to_string());
        }
        // 少数第三方 TXT→MOBI / AZW3 工具会把记录数写大，或者把记录表写在文件尾。
        // 这里按文件实际容量收敛记录数，避免「表比文件长」就把整本书判死。
        let cap = bytes.len().saturating_sub(78) / 8;
        if cap < 2 {
            return Err("PDB 记录表不完整，文件可能已损坏".to_string());
        }
        let n = declared.min(cap);
        // 记录表只有 n 项（不含「哨兵」）：第 i 项指向第 i 条记录的开头，
        // 最后一条记录的结尾没有存，等于文件末尾。早先把表当成 n+1 项，把表尾
        // 往后算了一条，导致第一条记录起点被抬到表尾之后若干字节——真实 MOBI
        // 的表尾与首条记录之间有 2 字节空隙，整体错位后 compression / encryption
        // 全读歪，于是像 Gutenberg 这种正常书也被判成「带 DRM 加密」。
        let table_end = 78 + 8 * n;
        if bytes.len() < table_end {
            return Err("PDB 记录表不完整，文件可能已损坏".to_string());
        }
        // 记录偏移：真实文件里偶有 0 值占位或轻微逆序（尤其带空记录、被外部工具
        // 重新打包过的书）。早先遇到逆序直接报「记录偏移顺序异常」把整本书挡在门外，
        // 现在统一做单调化修正——逆序/为 0 的那一条退化成空记录，其余记录照常解析。
        let mut offsets = Vec::with_capacity(n + 1);
        let mut prev = table_end;
        for i in 0..n {
            let p = 78 + 8 * i;
            let raw =
                u32::from_be_bytes([bytes[p], bytes[p + 1], bytes[p + 2], bytes[p + 3]]) as usize;
            let v = raw.min(bytes.len()).max(prev);
            offsets.push(v);
            prev = v;
        }
        // 哨兵：最后一条记录一直延伸到文件末尾
        offsets.push(bytes.len());
        Ok(Pdb {
            data: bytes,
            offsets,
        })
    }

    fn count(&self) -> usize {
        self.offsets.len().saturating_sub(1)
    }

    fn rec(&self, i: usize) -> Option<&[u8]> {
        if i + 1 >= self.offsets.len() {
            return None;
        }
        let a = self.offsets[i];
        let b = self.offsets[i + 1];
        if a > b || b > self.data.len() {
            return None;
        }
        Some(&self.data[a..b])
    }
}

/// 记录 0 里解析出的包信息。
#[derive(Clone)]
struct Pkg {
    compression: u16,
    rec_count: u16,
    encoding: u32,
    first_image: Option<usize>,
    exth: Vec<(u32, Vec<u8>)>,
    full_name: String,
    /// PalmDOC 头里的正文长度（解压后字节数），用于截掉尾部资源。
    text_len: usize,
    /// HUFF 记录号与该组记录条数（HUFF + CDIC），仅 compression = 17480 时有效。
    huff: Option<(usize, usize)>,
    /// MOBI 头的 extra flags（0xE2）：bit0 多字节对齐、其余位 trailer 个数。
    extra_flags: u16,
    /// MOBI 文件版本：4 = Mobi7，8 = KF8（AZW3）。
    version: u32,
    /// 第一条非正文记录（资源 / 索引区起点）。
    first_resource: Option<usize>,
}

fn be16(b: &[u8], at: usize) -> Option<u16> {
    if at + 2 > b.len() {
        return None;
    }
    Some(u16::from_be_bytes([b[at], b[at + 1]]))
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    if at + 4 > b.len() {
        return None;
    }
    Some(u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]))
}

fn find_sub(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

impl Pkg {
    fn parse(rec0: &[u8]) -> Result<Pkg, String> {
        if rec0.len() < 16 {
            return Err("记录 0 太短，不是有效的 PalmDoc / MOBI 头".to_string());
        }
        let compression = be16(rec0, 0).unwrap_or(1);
        let rec_count = be16(rec0, 8).unwrap_or(0);
        let encryption = be16(rec0, 12).unwrap_or(0);
        if encryption != 0 {
            return Err(format!(
                "这本书带 Kindle DRM 加密保护（PalmDOC 头 encryption={encryption}），本软件无法打开。\n\
                 加密的书只能用购买账号授权的 Kindle 应用 / Kindle 设备打开——这是版权保护，本软件不做解密。\n\
                 如果这本书实际上没有加密（比如出版方提供的不加密文件）却打不开，请到 GitHub 仓库 issue 反馈。"
            ));
        }

        let mut pkg = Pkg {
            compression,
            rec_count,
            encoding: 1252,
            first_image: None,
            exth: Vec::new(),
            full_name: String::new(),
            text_len: be32(rec0, 4).unwrap_or(0) as usize,
            huff: None,
            extra_flags: 0,
            version: 0,
            first_resource: None,
        };

        // MOBI 头（KF8 / MOBI 都有；纯 PalmDOC 没有）
        let Some(mobi) = find_sub(&rec0[..rec0.len().min(512)], b"MOBI") else {
            return Ok(pkg);
        };
        let mobi_len = be32(rec0, mobi + 4).unwrap_or(0) as usize;
        pkg.encoding = be32(rec0, mobi + 0x0C).unwrap_or(1252);
        pkg.version = be32(rec0, mobi + 0x14).unwrap_or(0);
        let first_image = be32(rec0, mobi + 0x5C).unwrap_or(0xFFFFFFFF);
        if first_image != 0xFFFFFFFF {
            pkg.first_image = Some(first_image as usize);
        }
        // 0x40：第一条非正文记录。老包有时写 0xFFFFFFFF 或越界值，越界就丢掉。
        if let Some(v) = be32(rec0, mobi + 0x40) {
            if v != 0xFFFFFFFF && (v as usize) > 0 {
                pkg.first_resource = Some(v as usize);
            }
        }
        // HUFF/CDIC 压缩：0x70 处是 HUFF 记录号，0x74 处是 HUFF + CDIC 记录总数。
        if let (Some(off), Some(cnt)) = (be32(rec0, mobi + 0x60), be32(rec0, mobi + 0x64)) {
            if off != 0xFFFFFFFF && cnt > 0 {
                pkg.huff = Some((off as usize, cnt as usize));
            }
        }
        // extra flags：bit0 = 多字节字符对齐填充，其余位 = 每条记录的 trailer 个数。
        if mobi_len >= 0xE4 {
            pkg.extra_flags = be16(rec0, mobi + 0xE2).unwrap_or(0);
        }
        // 全名（书名的兜底来源）
        if let (Some(off), Some(len)) = (be32(rec0, mobi + 0x44), be32(rec0, mobi + 0x48)) {
            let a = off as usize;
            let b = a.saturating_add(len as usize);
            if a < rec0.len() && b <= rec0.len() && b > a {
                pkg.full_name = decode(&rec0[a..b], pkg.encoding).trim().to_string();
            }
        }
        // EXTH
        if mobi_len > 0 {
            let at = mobi + mobi_len;
            pkg.exth = parse_exth(rec0, at);
        }
        Ok(pkg)
    }

    fn exth_string(&self, ty: u32) -> Option<String> {
        self.exth
            .iter()
            .find(|(t, _)| *t == ty)
            .map(|(_, v)| decode(v, self.encoding).trim().to_string())
            .filter(|s| !s.is_empty())
    }

    fn exth_u32(&self, ty: u32) -> Option<u32> {
        self.exth
            .iter()
            .find(|(t, _)| *t == ty)
            .and_then(|(_, v)| be32(v, 0))
    }
}

fn parse_exth(rec0: &[u8], at: usize) -> Vec<(u32, Vec<u8>)> {
    let mut out = Vec::new();
    if at + 12 > rec0.len() || &rec0[at..at + 4] != b"EXTH" {
        return out;
    }
    let count = be32(rec0, at + 8).unwrap_or(0);
    let mut p = at + 12;
    for _ in 0..count.min(1024) {
        let (Some(ty), Some(len)) = (be32(rec0, p), be32(rec0, p + 4)) else {
            break;
        };
        let len = len as usize;
        if len < 8 || p + len > rec0.len() {
            break;
        }
        out.push((ty, rec0[p + 8..p + len].to_vec()));
        p += len;
    }
    out
}

fn decode(bytes: &[u8], encoding: u32) -> String {
    match encoding {
        65001 => String::from_utf8_lossy(bytes).to_string(),
        1200 | 1201 => {
            // UTF-16（极少见）
            let mut u16s: Vec<u16> = Vec::with_capacity(bytes.len() / 2);
            for c in bytes.chunks_exact(2) {
                u16s.push(if encoding == 1200 {
                    u16::from_le_bytes([c[0], c[1]])
                } else {
                    u16::from_be_bytes([c[0], c[1]])
                });
            }
            String::from_utf16_lossy(&u16s)
        }
        _ => {
            let (s, _, _) = encoding_rs::WINDOWS_1252.decode(bytes);
            s.to_string()
        }
    }
}

/// PalmDOC 压缩（LZ77 变体）。
fn palmdoc_decompress(src: &[u8]) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::with_capacity(src.len() * 3);
    let mut i = 0usize;
    while i < src.len() {
        let c = src[i];
        i += 1;
        match c {
            0x00 => {}
            0x01..=0x08 => {
                let n = (c as usize).min(src.len().saturating_sub(i));
                out.extend_from_slice(&src[i..i + n]);
                i += n;
            }
            0x09..=0x7F => out.push(c),
            0x80..=0xBF => {
                if i >= src.len() {
                    break;
                }
                let pair = ((c as u16) << 8) | src[i] as u16;
                i += 1;
                let dist = ((pair >> 3) & 0x07FF) as usize;
                let len = ((pair & 0x0007) + 3) as usize;
                if dist == 0 || dist > out.len() {
                    // 损坏的引用：跳过，不 panic
                    continue;
                }
                let start = out.len() - dist;
                for k in 0..len {
                    let b = out[start + k];
                    out.push(b);
                }
            }
            _ => {
                out.push(b' ');
                out.push(c ^ 0x80);
            }
        }
    }
    out
}

/// 裁掉一条文本记录尾部的 trailer 与多字节对齐填充。
///
/// KF8 的每条文本记录后面会挂 0~几个 trailer（记录自身的附属数据），
/// 末尾还按 UTF-8 字符对齐补 1~4 个字节。不裁掉这些字节，解压时会把
/// CSS 片段、资源碎片一并当正文解出来，出现大量替换字符。
fn trailing_trimmed(rec: &[u8], multibyte: bool, trailers: u8) -> Vec<u8> {
    let mut end = rec.len();
    let mut left = trailers;
    while left > 0 && end > 4 {
        // trailer 长度写在它自己最后 4 个字节里：按 7 位分组累积，
        // 遇到最高位为 1 的字节表示这是分组长度的起点。
        let mut num: usize = 0;
        for v in &rec[end - 4..end] {
            if v & 0x80 != 0 {
                num = 0;
            }
            num = num.wrapping_shl(7) | ((v & 0x7F) as usize);
            if num > end {
                break;
            }
        }
        if num == 0 || num > end {
            break;
        }
        end -= num;
        left -= 1;
    }
    if multibyte && end > 0 {
        let pad = (rec[end - 1] & 0x03) as usize + 1;
        if pad <= end {
            end -= pad;
        }
    }
    rec[..end].to_vec()
}

/// HUFF / CDIC（Huffman + 短语词典）解压器。
///
/// 老版本遇到 `compression = 17480` 直接报「暂不支持」，AZW3 一律打不开。
/// 这里按 Kindle 的 HUFF/CDIC 规格实现：HUFF 记录给出码表，CDIC 记录给出
/// 短语词典，正文按 32 位滑窗逐符号查表展开。
struct HuffCdic {
    /// 256 项：码长、是否为叶子、该类最大码值。
    dict1: Vec<(u32, bool, u32)>,
    mincode: [u32; 33],
    maxcode: [u32; 33],
    /// 短语词典；`Some((bytes, expanded))`，展开后的项标记 expanded = true。
    dict: Vec<Option<(Vec<u8>, bool)>>,
    /// 防御畸形文件：解压输出上限。
    budget: usize,
}

impl HuffCdic {
    fn new() -> HuffCdic {
        HuffCdic {
            dict1: vec![(0, false, 0); 256],
            mincode: [0; 33],
            maxcode: [0; 33],
            dict: Vec::new(),
            budget: 64 * 1024 * 1024,
        }
    }

    fn load_huff(&mut self, huff: &[u8]) -> Result<(), String> {
        if huff.len() < 24 || &huff[..4] != b"HUFF" {
            return Err("HUFF 压缩码表损坏".to_string());
        }
        let off1 = be32(huff, 8).unwrap_or(0) as usize;
        let off2 = be32(huff, 12).unwrap_or(0) as usize;
        if off1 + 256 * 4 > huff.len() || off2 + 64 * 4 > huff.len() {
            return Err("HUFF 压缩码表越界，文件可能已损坏".to_string());
        }
        for i in 0..256 {
            let v = be32(huff, off1 + i * 4).unwrap_or(0);
            let codelen = v & 0x1F;
            let term = v & 0x80 != 0;
            if codelen == 0 || codelen > 32 {
                return Err("HUFF 压缩码表码长异常".to_string());
            }
            let maxcode = (((v >> 8) + 1) << (32 - codelen)).wrapping_sub(1);
            self.dict1[i] = (codelen, term, maxcode);
        }
        for codelen in 1..=32usize {
            let minv = be32(huff, off2 + (codelen - 1) * 8).unwrap_or(0);
            let maxv = be32(huff, off2 + (codelen - 1) * 8 + 4).unwrap_or(0);
            self.mincode[codelen] = minv << (32 - codelen);
            self.maxcode[codelen] = ((maxv + 1) << (32 - codelen)).wrapping_sub(1);
        }
        Ok(())
    }

    fn load_cdic(&mut self, cdic: &[u8]) -> Result<(), String> {
        if cdic.len() < 16 || &cdic[..4] != b"CDIC" {
            return Err("CDIC 词典损坏".to_string());
        }
        let phrases = be32(cdic, 8).unwrap_or(0) as usize;
        let bits = be32(cdic, 12).unwrap_or(0) as usize;
        if bits == 0 || bits > 16 {
            return Err("CDIC 词典位数异常".to_string());
        }
        let have = self.dict.len();
        let mut n = 1usize << bits;
        if phrases > have {
            n = n.min(phrases - have);
        } else {
            n = 0;
        }
        for i in 0..n {
            // CDIC 里 16 处起是偏移表：每项 2 字节，指向该项长度字段相对 16 的偏移，
            // 长度字段之后紧接短语数据。偏移表本身不参与定位，必须按表值跳。
            let Some(off) = be16(cdic, 16 + i * 2) else {
                break;
            };
            let off = off as usize;
            let Some(blen) = be16(cdic, 16 + off) else {
                break;
            };
            let len = (blen & 0x7FFF) as usize;
            // 高位为 1 表示这一项已是明文短语；为 0 表示它本身还是 huffman 压缩流，需递归解压。
            let plain = blen & 0x8000 != 0;
            let start = 18 + off;
            if start + len > cdic.len() {
                break;
            }
            self.dict.push(Some((cdic[start..start + len].to_vec(), plain)));
        }
        Ok(())
    }

    fn unpack(&mut self, data: &[u8]) -> Vec<u8> {
        let mut buf = data.to_vec();
        buf.extend_from_slice(&[0u8; 8]);
        let mut bitsleft: i64 = (data.len() * 8) as i64;
        let mut pos = 0usize;
        let mut x = read_u64(&buf, pos);
        let mut n: i32 = 32;
        let mut out: Vec<u8> = Vec::with_capacity(data.len() * 3);
        loop {
            if n <= 0 {
                pos += 4;
                if pos + 8 > buf.len() {
                    break;
                }
                x = read_u64(&buf, pos);
                n += 32;
            }
            let code = ((x >> n) & 0xFFFF_FFFF) as u32;
            let (mut codelen, term, mut maxcode) = self.dict1[(code >> 24) as usize];
            if !term {
                while (codelen as usize) < 33 && code < self.mincode[codelen as usize] {
                    codelen += 1;
                }
                if codelen > 32 {
                    break;
                }
                maxcode = self.maxcode[codelen as usize];
            }
            n -= codelen as i32;
            bitsleft -= codelen as i64;
            if bitsleft < 0 {
                break;
            }
            let diff = maxcode as i64 - code as i64;
            if diff < 0 {
                break;
            }
            let idx = (diff >> (32 - codelen)) as usize;
            let Some(slice) = self.expand(idx) else {
                break;
            };
            if out.len() + slice.len() > self.budget {
                break;
            }
            out.extend_from_slice(&slice);
        }
        out
    }

    /// 取词典项；未展开的项递归解压后回填（带自引用保护）。
    fn expand(&mut self, idx: usize) -> Option<Vec<u8>> {
        let (bytes, plain) = self.dict.get(idx)?.clone()?;
        if plain {
            return Some(bytes);
        }
        self.dict[idx] = None;
        let out = if bytes.is_empty() {
            Vec::new()
        } else {
            self.unpack(&bytes)
        };
        self.dict[idx] = Some((out.clone(), true));
        Some(out)
    }
}

/// 把 64 位大端整数读成 u64，越界返回 0。
fn read_u64(b: &[u8], at: usize) -> u64 {
    if at + 8 > b.len() {
        return 0;
    }
    let mut v = 0u64;
    for i in 0..8 {
        v = (v << 8) | b[at + i] as u64;
    }
    v
}

/// 一条 Kindle 正文流：KF7 与 KF8 各占一份，双版本混合包里两条都在。
#[derive(Clone)]
struct Stream {
    /// 第一条正文记录号。
    first: usize,
    /// 正文记录条数。
    count: usize,
}

/// 找出文件里的全部正文流，顺序固定为「KF7 在前、KF8 在后」。
///
/// `Pkg::parse` 已经检查过 PalmDOC 头的 encryption 字段，带 DRM 的书在这
/// 一步就返回提示，不做任何强行渲染。混合包的结构是：
/// 记录 0 = KF7 头，记录 1..boundary = KF7 正文，boundary = KF8 头，
/// boundary+1.. = KF8 正文；单版本包只有记录 1.. 这一条流。
fn detect_streams(pdb: &Pdb) -> Result<Vec<(Stream, Pkg)>, String> {
    if pdb.count() == 0 {
        return Err("PDB 中没有记录".to_string());
    }
    let rec0 = pdb.rec(0).ok_or_else(|| "无法读取记录 0".to_string())?;
    // KF8（AZW3）：记录 0 里可能带 "BOUNDARY" 与边界记录号，
    // 表示后面还有一份独立的 KF8 头，正文在它之后。
    let kf7 = Pkg::parse(rec0)?;

    let mut boundary: Option<usize> = None;
    if let Some(pos) = find_sub(rec0, b"BOUNDARY") {
        if pos >= 4 {
            if let Some(v) = be32(rec0, pos - 4) {
                let v = v as usize;
                // `boundary == 1` 是合法的「纯 KF8 单版本包」：记录 1 直接就是
                // KF8 头，没有 KF7 正文。过去这里要求 > 1，这类包会退化成
                // 「从记录 1 开始当正文读」，把 KF8 头里的 MOBI/EXTH 字节当正文，
                // 表现为首章标题与正文全是乱码。
                if v >= 1 && v < pdb.count() {
                    boundary = Some(v);
                }
            }
        }
    }

    let mut out: Vec<(Stream, Pkg)> = Vec::new();
    match boundary {
        Some(b) => {
            // KF7 部分：记录 1..b 都是老式标记流，rec_count 常常过期，按边界推导。
            let n = b.saturating_sub(1);
            if n > 0 {
                out.push((
                    Stream {
                        first: 1,
                        count: n,
                    },
                    kf7,
                ));
            }
            if let Some(hdr) = pdb.rec(b) {
                let kf8 = Pkg::parse(hdr)?;
                let avail = pdb.count().saturating_sub(b + 1);
                let cnt = if kf8.rec_count > 0 {
                    (kf8.rec_count as usize).min(avail)
                } else {
                    avail
                };
                if cnt > 0 {
                    out.push((
                        Stream {
                            first: b + 1,
                            count: cnt,
                        },
                        kf8,
                    ));
                }
            }
        }
        None => {
            let avail = pdb.count().saturating_sub(1);
            let mut cnt = if kf7.rec_count > 0 {
                (kf7.rec_count as usize).min(avail)
            } else {
                avail
            };
            // rec_count 不可信时用「第一条非正文记录」兜底，免得把图片记录
            // 当成正文塞进解压器，解出一堆二进制垃圾。
            if let Some(res) = kf7.first_resource {
                let text_only = res.saturating_sub(1);
                if text_only > 0 && text_only < cnt {
                    cnt = text_only;
                }
            }
            if cnt > 0 {
                out.push((
                    Stream {
                        first: 1,
                        count: cnt,
                    },
                    kf7,
                ));
            }
        }
    }
    if out.is_empty() {
        return Err("文件中没有可读取的正文记录".to_string());
    }
    Ok(out)
}

/// 按流解压出原始字节（还没解码成字符串），顺带处理 HUFF/CDIC 与 trailer 裁剪。
fn read_stream_bytes(pdb: &Pdb, stream: &Stream, pkg: &Pkg) -> Result<Vec<u8>, String> {
    let mut huff: Option<HuffCdic> = None;
    match pkg.compression {
        COMPRESSION_NONE | COMPRESSION_PALMDOC => {}
        COMPRESSION_HUFFCDIC => {
            let (off, cnt) = pkg
                .huff
                .ok_or_else(|| "HUFF 压缩表记录号缺失，文件可能已损坏".to_string())?;
            if cnt < 2 {
                return Err("HUFF 压缩表记录不完整，文件可能已损坏".to_string());
            }
            let huff_rec = pdb
                .rec(off)
                .ok_or_else(|| "无法读取 HUFF 压缩表".to_string())?;
            let mut hc = HuffCdic::new();
            hc.load_huff(huff_rec)?;
            for k in 0..cnt - 1 {
                let cdic = pdb
                    .rec(off + 1 + k)
                    .ok_or_else(|| "无法读取 CDIC 词典".to_string())?;
                hc.load_cdic(cdic)?;
            }
            if hc.dict.is_empty() {
                return Err("CDIC 词典为空，文件可能已损坏".to_string());
            }
            huff = Some(hc);
        }
        other => return Err(format!("不支持的 MOBI 压缩方式：{other}")),
    }

    // extra flags：bit0 = 多字节对齐，其余位个数 = 每条记录的 trailer 数。
    let multibyte = pkg.extra_flags & 1 != 0;
    let mut trailers = 0u8;
    let mut f = pkg.extra_flags;
    while f > 1 {
        if f & 2 != 0 {
            trailers = trailers.saturating_add(1);
        }
        f >>= 1;
    }

    let mut raw: Vec<u8> = Vec::new();
    for i in 0..stream.count {
        let Some(rec) = pdb.rec(stream.first + i) else {
            break;
        };
        match pkg.compression {
            // PalmDOC 压缩的文本记录末尾同样挂着 multibyte 重叠与 trailer，
            // 不先裁就进解压，拼出来的正文里会夹着零星替换字符
            // （实测一本 MOBI6 会冒出 200 多处），中文段落读起来是断的。
            COMPRESSION_PALMDOC => {
                let body = trailing_trimmed(rec, multibyte, trailers);
                raw.extend_from_slice(&palmdoc_decompress(&body));
            }
            COMPRESSION_HUFFCDIC => {
                if let Some(hc) = huff.as_mut() {
                    let body = trailing_trimmed(rec, multibyte, trailers);
                    raw.extend_from_slice(&hc.unpack(&body));
                }
            }
            _ => raw.extend_from_slice(rec),
        }
    }
    if raw.is_empty() {
        return Err("没有解出任何正文内容".to_string());
    }
    // PalmDOC 头里的 textlen 是主 flow 的正文字节数，多出来的是资源 / 索引。
    // KF8 例外：rawml 里除主 flow 还塞着 FDST 指向的样式流，按 textlen 截断
    // 会把整段 CSS 切掉，导致 AZW3 只剩裸标签没有样式。
    if pkg.version < 8
        && pkg.compression != COMPRESSION_NONE
        && pkg.text_len > 0
        && pkg.text_len < raw.len()
    {
        raw.truncate(pkg.text_len);
    }
    Ok(raw)
}

/// 读取一本书的正文标记文本（诊断入口，保留给 `--raw`）。
fn extract_text(pdb: &Pdb) -> Result<(String, Pkg), String> {
    let streams = detect_streams(pdb)?;
    let (stream, pkg) = streams
        .last()
        .ok_or_else(|| "文件中没有可读取的正文".to_string())?;
    let raw = read_stream_bytes(pdb, stream, pkg)?;
    Ok((decode(&raw, pkg.encoding), pkg.clone()))
}

/// 去掉 MOBI / KF8 的标记，只留纯文本；块级标签一律换成换行。
///
/// 早先只把 `</p>`、`</h1>` 等少数结束标签替换成换行，`<li>`、`<tr>`、`<p ...>`
/// 这些开始标签被整段丢掉，AZW3（KF8 的 XHTML 片段）就会把整章粘成一行，
/// 段落、标题全部糊在一起。现在改成扫标签：认识块级标签就输出换行，
/// 其余标签（`<b>`、`<font>`、`<a filepos=...>`、`<img ...>`）直接丢弃。
fn strip_markup(s: &str) -> String {
    let s = s.replace("\r\n", "\n").replace('\r', "\n");
    let s = s.replace('\u{0}', "");
    // KF8 的文本记录是完整 XHTML，先整段去掉 head/style/script，
    // 否则 CSS 会被当成正文排到每一章开头。
    let s = drop_blocks(&s, "head");
    let s = drop_blocks(&s, "style");
    let s = drop_blocks(&s, "script");

    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    let len = s.len();
    while i < len {
        let ch = match s[i..].chars().next() {
            Some(c) => c,
            None => break,
        };
        if ch == '<' {
            let rest = &s[i..];
            match rest.find('>') {
                Some(end) => {
                    let tag = &rest[1..end];
                    if is_block_tag(tag) {
                        out.push('\n');
                    }
                    i += end + 1;
                }
                None => {
                    // 没有闭合的 '<'：剩下的当正文
                    break;
                }
            }
            continue;
        }
        out.push(ch);
        i += ch.len_utf8();
    }

    let out = out
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&mdash;", "—")
        .replace("&ndash;", "–")
        .replace("&hellip;", "…")
        .replace("&rsquo;", "’")
        .replace("&lsquo;", "‘")
        .replace("&ldquo;", "“")
        .replace("&rdquo;", "”");
    decode_entities(&out)
}

/// 该标签是否应换成换行（块级 / 换行 / 分页标签）。
fn is_block_tag(tag: &str) -> bool {
    let t = tag.trim_start_matches('/').trim_start();
    let name: String = t
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == ':' || *c == '-' || *c == '_')
        .collect::<String>()
        .to_ascii_lowercase();
    matches!(
        name.as_str(),
        "p" | "div"
            | "br"
            | "hr"
            | "li"
            | "tr"
            | "ul"
            | "ol"
            | "table"
            | "section"
            | "article"
            | "blockquote"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "mbp:pagebreak"
            | "body"
            | "html"
            | "title"
    )
}

/// 去掉 `<tag ...> ... </tag>` 整块（大小写不敏感，缺闭合时保留原文）。
fn drop_blocks(s: &str, tag: &str) -> String {
    let lower = s.to_ascii_lowercase();
    let open = format!("<{tag}");
    let close = format!("</{tag}");
    let mut out = String::with_capacity(s.len());
    let mut at = 0usize;
    while let Some(p) = lower[at..].find(&open) {
        let p = at + p;
        out.push_str(&s[at..p]);
        match lower[p..].find(&close) {
            Some(q) => match lower[p + q..].find('>') {
                Some(r) => at = p + q + r + 1,
                None => {
                    at = p;
                    break;
                }
            },
            None => {
                at = p;
                break;
            }
        }
    }
    out.push_str(&s[at.min(s.len())..]);
    out
}

/// 解码 `&#123;` / `&#x1F600;` 形式的数字实体。
fn decode_entities(s: &str) -> String {
    if !s.contains("&#") {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(p) = rest.find("&#") {
        out.push_str(&rest[..p]);
        let tail = &rest[p + 2..];
        let Some(semi) = tail.find(';') else {
            out.push_str(&rest[p..]);
            return out;
        };
        let body = &tail[..semi];
        let code = if let Some(hex) = body.strip_prefix(['x', 'X']) {
            u32::from_str_radix(hex, 16).ok()
        } else {
            body.parse::<u32>().ok()
        };
        match code.and_then(char::from_u32) {
            Some(c) => out.push(c),
            None => out.push_str(&rest[p..p + 2 + semi + 1]),
        }
        rest = &tail[semi + 1..];
    }
    out.push_str(rest);
    out
}

/// 诊断用：返回解压后的原始标记文本（未做 strip_markup）。
pub fn raw_markup(path: &Path) -> Result<String, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("读取文件失败：{e}"))?;
    let pdb = Pdb::parse(bytes)?;
    let (text, _pkg) = extract_text(&pdb)?;
    Ok(text)
}

/// 打开 PDB（PalmDOC 纯文本）。
pub fn open_pdb(path: &Path) -> Result<FlatBook, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("读取文件失败：{e}"))?;
    let pdb = Pdb::parse(bytes)?;
    let (text, pkg) = extract_text(&pdb)?;
    let clean = strip_markup(&text);
    if clean.trim().is_empty() {
        return Err("PDB 中没有可显示的文本内容".to_string());
    }
    let title = title_of(path, &pkg);
    plain::from_text(path, &clean, "PDB", "", Some(title))
}

/// 打开 MOBI（Mobi7：走独立轻量排版路径）。
///
/// Mobi7 没有 CSS，语义全在标签里（`<font>`、`<b>`、`<mbp:pagebreak>`），
/// 所以保留原始标记交给 HTML 解析器，再叠加 `amzn-mobi` 那一支的兼容样式，
/// 不硬套现代 CSS。
pub fn open_mobi(path: &Path) -> Result<FlatBook, String> {
    open_mobi_like(path, "MOBI")
}

/// 打开 AZW3（KF8：复用 EPUB 排版管线 + Kindle 兼容补丁）。
///
/// KF8 是 HTML5 + CSS3 子集，`<style>` 与 FDST 样式流汇总成一张虚拟样式表，
/// `@media amzn-kf8` 由 `MediaProfile::KindleKf8` 分流，图片与内嵌字体登记为
/// 虚拟资源，剩下的排版工作全部交给 EPUB 那条管线。
pub fn open_azw3(path: &Path) -> Result<FlatBook, String> {
    open_mobi_like(path, "AZW3")
}

fn open_mobi_like(path: &Path, format: &'static str) -> Result<FlatBook, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("读取文件失败：{e}"))?;
    let pdb = Pdb::parse(bytes)?;
    let k = read_kernel(&pdb)?;
    let title = title_of(path, &k.pkg);
    let author = k.pkg.exth_string(100).unwrap_or_default();

    let mut b = crate::formats::Builder::new(format, title);
    b.author(&author);
    b.media(if k.kf8 {
        MediaProfile::KindleKf8
    } else {
        MediaProfile::KindleMobi
    });

    // 内嵌字体与样式表登记成虚拟资源，让 collect_css / collect_fonts 把它们
    // 当成 EPUB manifest 条目读——排版侧不需要为 Kindle 再加一条路径。
    // 注意：CSS 里引用字体必须写相对 CSS 自身的路径（font/xxx.ttf），
    // 因为 collect_fonts 会以 CSS 所在目录 `res` 作为解析基准。
    for (key, data) in &k.fonts {
        b.document(key, "application/vnd.ms-opentype", data.clone());
    }
    if !k.css.trim().is_empty() {
        b.document(
            "res/style0001.css",
            "text/css",
            k.css.clone().into_bytes(),
        );
    }
    for (key, data) in &k.images {
        b.asset(key, data.clone());
    }
    if let Some(c) = &k.cover {
        b.cover(c.clone());
    }

    let segs = segments(&k.html);
    if segs.is_empty() {
        return Err(format!("{format} 中没有可显示的正文内容"));
    }
    for (title, level, frag) in segs {
        b.chapter(title, level, wrap_fragment(&frag));
    }
    if b.chapter_count() == 0 {
        return Err(format!("{format} 中没有可显示的正文内容"));
    }
    b.finish(path)
}

/// 内核解析产物：正文标记、样式表、图片、字体、封面。
struct Kernel {
    pkg: Pkg,
    /// 主正文（已规整，图片引用已重写成虚拟资源键）。
    html: String,
    /// 书内样式表汇总（`<style>` + FDST 里的样式流）。
    css: String,
    /// 图片资源：(虚拟键, 字节)。
    images: Vec<(String, Vec<u8>)>,
    /// 内嵌字体：(虚拟键, 字节)。
    fonts: Vec<(String, Vec<u8>)>,
    cover: Option<Vec<u8>>,
    /// 是否 KF8（AZW3）。
    kf8: bool,
}

/// 一次性把容器、解压、资源、样式全部处理掉，产出可直接排版的标记文本。
fn read_kernel(pdb: &Pdb) -> Result<Kernel, String> {
    let streams = detect_streams(pdb)?;
    // KF8 优先：混合包里只有 KF8 那份带完整 CSS3 与语义化标签，
    // KF7 那份是给老机型退化用的，样式信息少得多。
    let mut picked: Option<(Stream, Pkg, Vec<u8>)> = None;
    for (s, p) in streams.iter().rev() {
        if let Ok(raw) = read_stream_bytes(pdb, s, p) {
            picked = Some((s.clone(), p.clone(), raw));
            break;
        }
    }
    let (stream, pkg, raw) =
        picked.ok_or_else(|| "无法解出正文：文件可能已损坏或受 DRM 保护".to_string())?;
    let kf8 = pkg.version >= 8;

    // FDST 流表：rawml 里可能塞了多段 flow（主骨架 + 若干样式流），
    // 直接整段当 HTML 解析会把 CSS 文本排进正文。
    let flows = split_flows(pdb, &pkg, &raw);
    let main = decode(flows.first().copied().unwrap_or(&raw[..]), pkg.encoding);
    let (mut style, body) = take_styles(&main);
    for f in flows.iter().skip(1) {
        let t = decode(f, pkg.encoding);
        let tl = t.to_ascii_lowercase();
        if t.trim().len() > 8 && tl.contains('{') && !tl.contains("<html") {
            style.push_str(&t);
            style.push('\n');
        }
    }

    // 资源区起点：图片流 → 非正文记录 → 正文末尾，逐级兜底。
    let start = pkg
        .first_image
        .or(pkg.first_resource)
        .unwrap_or(stream.first + stream.count);

    // 只登记正文真正引用到的图片，避免把整本书的插图一次性读进内存。
    let kinds = image_kinds(pdb, start);
    let mut want: Vec<usize> = Vec::new();
    collect_embeds(&body, &mut want);
    let cover_idx = exth_u32(&pkg, 201).map(|v| v as usize + 1);
    if let Some(c) = cover_idx {
        want.push(c);
    }
    want.sort_unstable();
    want.dedup();

    let mut map: Vec<Option<String>> = vec![None; kinds.len() + 1];
    let mut images: Vec<(String, Vec<u8>)> = Vec::new();
    for n in want {
        if n == 0 || n > kinds.len() {
            continue;
        }
        let Some(ext) = kinds[n - 1] else { continue };
        let Some(rec) = pdb.rec(start + n - 1) else {
            continue;
        };
        let Some((off, len, _)) = image_of(rec) else {
            continue;
        };
        if len == 0 || off + len > rec.len() {
            continue;
        }
        let key = format!("res/img/{n:05}.{ext}");
        images.push((key.clone(), rec[off..off + len].to_vec()));
        map[n] = Some(key);
    }
    let cover = cover_idx.and_then(|n| {
        let key = map.get(n).and_then(|k| k.as_ref())?;
        images
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, d)| d.clone())
    });

    // 内嵌字体：FONT 记录，解包后必须是合法 SFNT，否则当噪声丢掉。
    let mut fonts: Vec<(String, Vec<u8>)> = Vec::new();
    let mut fi = 0usize;
    for r in start..pdb.count() {
        let Some(rec) = pdb.rec(r) else { break };
        if rec.len() < 8 || &rec[0..4] != b"FONT" {
            continue;
        }
        if let Some(data) = font_of(rec) {
            fi += 1;
            fonts.push((format!("res/font/f{fi:04}.ttf"), data));
        }
    }
    // 书内 CSS 的 @font-face 用的是 kindle:embed 编号，改成可解析的相对路径。
    if !style.is_empty() && !fonts.is_empty() {
        style = rewrite_font_urls(&style, fonts.len());
    } else if style.is_empty() && !fonts.is_empty() {
        // 老 KF8 包有时把 @font-face 放在别的地方，补一份让字体真正生效。
        for i in 0..fonts.len() {
            style.push_str(&format!(
                "@font-face{{font-family:\"KF8Font{}\";src:url(font/f{:04}.ttf);}}\n",
                i + 1,
                i + 1
            ));
        }
        style.push_str("body{font-family:\"KF8Font1\",serif;}\n");
    }

    let html = rewrite_embeds(&body, &map);
    Ok(Kernel {
        pkg,
        html,
        css: style,
        images,
        fonts,
        cover,
        kf8,
    })
}

/// FDST 流表切分；没有 FDST 时整段就是一条流。
fn split_flows<'a>(pdb: &Pdb, pkg: &Pkg, raw: &'a [u8]) -> Vec<&'a [u8]> {
    let from = pkg.first_resource.or(pkg.first_image).unwrap_or(1).max(1);
    for r in from..pdb.count() {
        let Some(rec) = pdb.rec(r) else { break };
        if rec.len() < 12 || &rec[0..4] != b"FDST" {
            continue;
        }
        let Some(cnt) = be32(rec, 8).map(|v| v as usize) else {
            continue;
        };
        if cnt == 0 || cnt > 4096 {
            continue;
        }
        let mut out = Vec::with_capacity(cnt);
        let mut ok = true;
        for i in 0..cnt {
            let at = 12 + i * 8;
            match (be32(rec, at), be32(rec, at + 4)) {
                (Some(s), Some(e)) => {
                    let (s, e) = (s as usize, e as usize);
                    if s >= e || e > raw.len() {
                        ok = false;
                        break;
                    }
                    out.push(&raw[s..e]);
                }
                _ => {
                    ok = false;
                    break;
                }
            }
        }
        if ok && !out.is_empty() {
            return out;
        }
    }
    vec![raw]
}

/// 资源区每条记录是不是图片，返回按 recindex 顺序排列的扩展名表。
fn image_kinds(pdb: &Pdb, start: usize) -> Vec<Option<&'static str>> {
    let mut out = Vec::new();
    for r in start..pdb.count() {
        let Some(rec) = pdb.rec(r) else { break };
        out.push(image_of(rec).map(|(_, _, ext)| ext));
    }
    out
}

/// 判定 RIFF 记录里的图片负载：返回 (数据偏移, 长度, 扩展名)。
///
/// Kindle 的图片记录统一包一层 `RIFF <len> <tag>`；tag 是 `WEBP` 时整个记录
/// 就是合法 webp 文件，其余情况（`IMAG` 等）后 12 字节之后才是真正的图片。
fn image_of(rec: &[u8]) -> Option<(usize, usize, &'static str)> {
    // 裸图：Mobi7 与相当一部分 KF8 包直接把 JPEG/PNG 存进记录，外面没有
    // RIFF 容器。以前只认 RIFF 导致正文里有 <img> 却一张图都取不出来。
    if let Some(ext) = sniff_image_ext(rec) {
        return Some((0, payload_len(rec, ext), ext));
    }
    if rec.len() < 16 || &rec[0..4] != b"RIFF" {
        return None;
    }
    if &rec[8..12] == b"WEBP" {
        return Some((0, rec.len(), "webp"));
    }
    let payload = &rec[12..];
    let ext = sniff_image_ext(payload)?;
    Some((12, payload.len(), ext))
}

/// 裁掉图片记录尾部的对齐填充，避免解码器把 padding 当数据。
fn payload_len(b: &[u8], ext: &'static str) -> usize {
    match ext {
        // JPEG 以 FFD9 结束，后面常跟 0x00 对齐填充。
        "jpg" => {
            let mut i = b.len();
            while i >= 4 {
                if b[i - 2] == 0xFF && b[i - 1] == 0xD9 {
                    return i;
                }
                i -= 1;
            }
            b.len()
        }
        // PNG 以 IEND 块收尾。
        "png" => {
            if let Some(p) = b.windows(8).rposition(|w| w == b"IEND\xaeB`\x82") {
                return (p + 8).min(b.len());
            }
            b.len()
        }
        _ => b.len(),
    }
}

/// 按魔数猜图片格式。
fn sniff_image_ext(b: &[u8]) -> Option<&'static str> {
    if b.len() < 8 {
        return None;
    }
    if b[0] == 0xFF && b[1] == 0xD8 && b[2] == 0xFF {
        return Some("jpg");
    }
    if &b[0..4] == b"\x89PNG" {
        return Some("png");
    }
    if &b[0..4] == b"GIF8" {
        return Some("gif");
    }
    if &b[0..2] == b"BM" {
        return Some("bmp");
    }
    None
}

/// 解包一条 FONT 记录：可选 xor 密钥解密 + zlib，最后必须通过 SFNT 校验。
fn font_of(rec: &[u8]) -> Option<Vec<u8>> {
    if rec.len() < 24 || &rec[0..4] != b"FONT" {
        return None;
    }
    let flags = be32(rec, 8).unwrap_or(0) as usize;
    let data_off = be32(rec, 12).unwrap_or(0) as usize;
    let xor_len = be32(rec, 16).unwrap_or(0) as usize;

    let mut body: Vec<u8> = if data_off > 20 && data_off < rec.len() {
        rec[data_off..].to_vec()
    } else {
        rec[4..].to_vec()
    };
    if (1..=32).contains(&xor_len) && 20 + xor_len <= rec.len() {
        let key: Vec<u8> = rec[20..20 + xor_len].to_vec();
        for (i, b) in body.iter_mut().enumerate() {
            *b ^= key[i % key.len()];
        }
    }
    if flags & 2 != 0 {
        if let Ok(d) = inflate(&body) {
            body = d;
        }
    }
    if crate::fonts::plausible_sfnt(&body) {
        return Some(body);
    }
    if let Ok(d) = inflate(&body) {
        if crate::fonts::plausible_sfnt(&d) {
            return Some(d);
        }
    }
    // 兜底：头部字段不可信时，按 zlib 魔数在记录里找压缩块。
    let mut i = 4usize;
    while i + 2 < rec.len() {
        if rec[i] == 0x78 && matches!(rec[i + 1], 0x01 | 0x5E | 0x9C | 0xDA) {
            if let Ok(d) = inflate(&rec[i..]) {
                if crate::fonts::plausible_sfnt(&d) {
                    return Some(d);
                }
            }
        }
        i += 1;
    }
    None
}

/// zlib inflate。
fn inflate(data: &[u8]) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let mut d = flate2::read::ZlibDecoder::new(data);
    let mut out = Vec::new();
    d.read_to_end(&mut out).map_err(|e| e.to_string())?;
    if out.is_empty() {
        return Err("解压结果为空".to_string());
    }
    Ok(out)
}

/// 抽出全部 `<style>...</style>` 内容，并把标签本身从正文里删掉。
fn take_styles(html: &str) -> (String, String) {
    let lower = html.to_ascii_lowercase();
    let mut css = String::new();
    let mut out = String::with_capacity(html.len());
    let mut at = 0usize;
    while let Some(p) = lower[at..].find("<style") {
        let p = at + p;
        out.push_str(&html[at..p]);
        let Some(e) = lower[p..].find('>') else {
            at = html.len();
            break;
        };
        let body_start = p + e + 1;
        match lower[body_start..].find("</style") {
            Some(q) => {
                let q = body_start + q;
                css.push_str(&html[body_start..q]);
                css.push('\n');
                at = match lower[q..].find('>') {
                    Some(r) => q + r + 1,
                    None => html.len(),
                };
            }
            None => {
                at = html.len();
            }
        }
    }
    out.push_str(&html[at.min(html.len())..]);
    (css, out)
}

/// 收集正文里引用到的图片序号：`recindex="N"` 与 `kindle:embed:XXXX`。
fn collect_embeds(html: &str, out: &mut Vec<usize>) {
    let lower = html.to_ascii_lowercase();
    let mut at = 0usize;
    while let Some(p) = lower[at..].find("recindex") {
        let p = at + p;
        if let Some(n) = attr_num(&html[p..]) {
            out.push(n);
        }
        at = p + 7;
    }
    let mut at = 0usize;
    while let Some(p) = lower[at..].find("kindle:embed:") {
        let p = at + p;
        if let Some(n) = embed_num(&html[p + 13..]) {
            out.push(n);
        }
        at = p + 13;
    }
}

/// 解析 `recindex="00012"` 这种写法里的数字。
fn attr_num(s: &str) -> Option<usize> {
    let rest = s.get("recindex".len()..)?;
    let rest = rest.trim_start();
    let rest = rest.strip_prefix('=')?;
    let rest = rest.trim_start();
    let rest = rest.trim_start_matches(['"', '\'']);
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse::<usize>().ok().filter(|n| *n > 0)
}

/// Kindle 的 `kindle:embed:XXXX` 是 32 进制序号（0-9 + a-v），最长 4 位。
fn embed_num(s: &str) -> Option<usize> {
    let mut v = 0usize;
    let mut n = 0usize;
    for c in s.chars() {
        let d = match c {
            '0'..='9' => c as usize - '0' as usize,
            'a'..='v' => c as usize - 'a' as usize + 10,
            'A'..='V' => c as usize - 'A' as usize + 10,
            _ => break,
        };
        v = v * 32 + d;
        n += 1;
        if n >= 8 {
            break;
        }
    }
    if v == 0 { None } else { Some(v) }
}

/// 把 `<img recindex>` / `<img src="kindle:embed:...">` 换成真实资源键。
fn rewrite_embeds(html: &str, map: &[Option<String>]) -> String {
    let lower = html.to_ascii_lowercase();
    let mut out = String::with_capacity(html.len() + 128);
    let mut i = 0usize;
    while let Some(p) = lower[i..].find('<') {
        let p = i + p;
        out.push_str(&html[i..p]);
        let Some(e) = lower[p..].find('>') else {
            out.push_str(&html[p..]);
            return out;
        };
        let e = p + e + 1;
        let tag = &html[p..e];
        let tl = &lower[p..e];
        if tl.starts_with("<img") || tl.starts_with("<image") {
            out.push_str(&fix_img_tag(tag, map));
        } else if tl.starts_with("<link") && tl.contains("kindle:flow") {
            // 流式样式表没有实体文件，CSS 已经单独汇总，标签直接丢掉。
        } else {
            out.push_str(tag);
        }
        i = e;
    }
    out.push_str(&html[i.min(html.len())..]);
    out
}

/// 重写单个 `<img>` 标签：保留其余属性，换成 `src="res/img/xxxxx.jpg"`。
fn fix_img_tag(tag: &str, map: &[Option<String>]) -> String {
    let inner = tag
        .trim_start_matches('<')
        .trim_end_matches('>')
        .trim_end_matches('/')
        .trim();
    let name_end = inner
        .find(|c: char| c.is_whitespace())
        .unwrap_or(inner.len());
    let name = &inner[..name_end];
    let attrs = parse_attrs(&inner[name_end..]);

    let mut idx: Option<usize> = None;
    for (k, v) in &attrs {
        match k.as_str() {
            "recindex" => idx = v.trim().parse::<usize>().ok(),
            "src" | "xlink:href" => {
                if v.to_ascii_lowercase().starts_with("kindle:embed:") {
                    idx = embed_num(&v[13..]);
                }
            }
            _ => {}
        }
    }
    let Some(n) = idx else { return tag.to_string() };
    let Some(Some(key)) = map.get(n) else {
        return tag.to_string();
    };

    let mut out = format!("<{name}");
    for (k, v) in &attrs {
        if k == "src" || k == "recindex" || k == "xlink:href" {
            continue;
        }
        out.push_str(&format!(" {k}=\"{v}\""));
    }
    out.push_str(&format!(" src=\"{key}\">"));
    out
}

/// 极简属性解析：返回 (小写属性名, 属性值)。
fn parse_attrs(s: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut i = 0usize;
    let len = s.len();
    while i < len {
        while i < len {
            let c = match s[i..].chars().next() {
                Some(c) => c,
                None => return out,
            };
            if !c.is_whitespace() {
                break;
            }
            i += c.len_utf8();
        }
        let start = i;
        while i < len {
            let c = match s[i..].chars().next() {
                Some(c) => c,
                None => return out,
            };
            if c.is_whitespace() || c == '=' {
                break;
            }
            i += c.len_utf8();
        }
        if start == i {
            break;
        }
        let key = s[start..i].to_ascii_lowercase();
        while i < len {
            let c = match s[i..].chars().next() {
                Some(c) => c,
                None => break,
            };
            if !c.is_whitespace() {
                break;
            }
            i += c.len_utf8();
        }
        if i >= len || s[i..].chars().next() != Some('=') {
            out.push((key, String::new()));
            continue;
        }
        i += 1;
        while i < len {
            let c = match s[i..].chars().next() {
                Some(c) => c,
                None => break,
            };
            if !c.is_whitespace() {
                break;
            }
            i += c.len_utf8();
        }
        if i >= len {
            break;
        }
        let quote = s[i..].chars().next().unwrap_or(' ');
        let val = if quote == '"' || quote == '\'' {
            i += 1;
            let vs = i;
            while i < len && !s[i..].starts_with(quote) {
                match s[i..].chars().next() {
                    Some(c) => i += c.len_utf8(),
                    None => break,
                }
            }
            let v = s[vs..i].to_string();
            if i < len {
                i += 1;
            }
            v
        } else {
            let vs = i;
            while i < len {
                let c = match s[i..].chars().next() {
                    Some(c) => c,
                    None => break,
                };
                if c.is_whitespace() {
                    break;
                }
                i += c.len_utf8();
            }
            s[vs..i].to_string()
        };
        out.push((key, val));
    }
    out
}

/// 把 `@font-face` 里的 `url(kindle:embed:NNNN)` 换成虚拟字体路径。
fn rewrite_font_urls(css: &str, font_count: usize) -> String {
    let lower = css.to_ascii_lowercase();
    let mut out = String::with_capacity(css.len() + 32);
    let mut i = 0usize;
    while let Some(p) = lower[i..].find("kindle:embed:") {
        let p = i + p;
        out.push_str(&css[i..p]);
        let tail = &css[p + 13..];
        match embed_num(tail) {
            Some(n) if n >= 1 && n <= font_count => {
                out.push_str(&format!("font/f{n:04}.ttf"));
                // 跳过原来的数字串
                let mut k = 0usize;
                for c in tail.chars() {
                    let ok = c.is_ascii_digit() || ('a'..='v').contains(&c) || ('A'..='V').contains(&c);
                    if !ok {
                        break;
                    }
                    k += c.len_utf8();
                }
                i = p + 13 + k;
            }
            _ => {
                out.push_str("kindle:embed:");
                i = p + 13;
            }
        }
    }
    out.push_str(&css[i.min(css.len())..]);
    out
}

/// EXTH 里的 4 字节数值项（如 201 封面偏移）。
fn exth_u32(pkg: &Pkg, kind: u32) -> Option<u32> {
    pkg.exth
        .iter()
        .find(|(k, _)| *k == kind)
        .and_then(|(_, v)| be32(v, 0))
}

/// 删掉包在片段外面的 `<?xml>`、`<!DOCTYPE>`、`<html>`、`<body>`、`<head>`。
fn strip_wrappers(s: &str) -> String {
    let s = drop_blocks(s, "head");
    let s = drop_blocks(&s, "title");
    let s = s.as_str();
    let lower = s.to_ascii_lowercase();
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    while let Some(p) = lower[i..].find('<') {
        let p = i + p;
        out.push_str(&s[i..p]);
        let Some(e) = lower[p..].find('>') else {
            out.push_str(&s[p..]);
            return out;
        };
        let e = p + e + 1;
        let tag = &s[p..e];
        let tl = &lower[p..e];
        let drop_it = if tl.starts_with("<?") || tl.starts_with("<!") {
            true
        } else {
            let name: String = tl
                .trim_start_matches('<')
                .trim_start_matches('/')
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == ':')
                .collect();
            matches!(name.as_str(), "html" | "body" | "head" | "title" | "link" | "meta")
        };
        if !drop_it {
            out.push_str(tag);
        }
        i = e;
    }
    out.push_str(&s[i.min(s.len())..]);
    out
}

/// 把片段包成最小 HTML 文档，交给 [`crate::html::parse_chapter`] 排版。
fn wrap_fragment(frag: &str) -> String {
    let body = strip_wrappers(frag);
    format!("<html><head></head><body>{body}</body></html>")
}

/// 片段第一行纯文本（标题兜底用）。
fn first_line_text(frag: &str) -> String {
    let plain = strip_markup(frag);
    for line in plain.split('\n') {
        let t = line.trim();
        if !t.is_empty() {
            return t.chars().take(24).collect();
        }
    }
    String::new()
}

/// 扫描 `<img ...>` / `<img ...></img>` 的字节区间（图片页切分用）。
fn img_spans(html: &str) -> Vec<(usize, usize)> {
    let lower = html.to_ascii_lowercase();
    let mut out = Vec::new();
    let mut at = 0usize;
    while let Some(p) = lower[at..].find("<img") {
        let p = at + p;
        let Some(gt) = lower[p..].find('>') else { break };
        let mut end = p + gt + 1;
        if lower[end..].starts_with("</img") {
            if let Some(q) = lower[end..].find('>') {
                end += q + 1;
            }
        }
        out.push((p, end));
        at = end;
    }
    out
}

/// 图片主导的章节按「一页一图」拆成多章。
///
/// 扫描版 / 漫画类 Kindle 书（Mobi7 的 `<p><img recindex=...></p>`、
/// KF8 的 `<div aid=...><img src=...></div>`）正文就是几百张整页图。
/// 过去整本塞进 1 章：目录点进去只有一章，GUI 还要一次解码整章图片，
/// 表现为「只能显示目录」「排版极慢」。这里按 `<img>` 拆成单图章节，
/// 图片连同外层 `<p>` / `<div>` 原样保留，CSS 与尺寸属性不会丢。
fn split_image_pages(parts: Vec<(String, usize, String)>) -> Vec<(String, usize, String)> {
    let mut out = Vec::new();
    for (title, level, frag) in parts {
        let spans = img_spans(&frag);
        if spans.len() < 2 {
            out.push((title, level, frag));
            continue;
        }
        // 图片主导：至少 8 张图，且平均每张图配文不足 120 字符。
        // 扫描版 / 漫画页的 style 属性、aid 空白都会抬高 strip_markup 的计数，
        // 阈值过紧（原来 24）会把它们误判成图文混排，整本挤回 1 章。
        // 普通图文混排正文（每图几百字）不受影响。
        let text_len = strip_markup(&frag).chars().count();
        if spans.len() < 8 || text_len > spans.len() * 120 {
            out.push((title, level, frag));
            continue;
        }
        let lower = frag.to_ascii_lowercase();
        let mut pages: Vec<String> = Vec::new();
        let mut carry = String::new();
        let mut at = 0usize;
        for &(s, e) in &spans {
            // 图片外层块起点：<p ...> 或 <div ...>（只回溯 256 字节，避免吞掉正文）
            let before = &lower[..s];
            let cand = [before.rfind("<div"), before.rfind("<p "), before.rfind("<p>")]
                .into_iter()
                .flatten()
                .max();
            let a = cand.filter(|&x| s.saturating_sub(x) <= 256).unwrap_or(s);
            if a > at {
                carry.push_str(&frag[at..a]);
            }
            let close = if lower[a..].starts_with("<div") { "</div>" } else { "</p>" };
            let b = lower[e..]
                .find(close)
                .map(|x| e + x + close.len())
                .unwrap_or(e);
            carry.push_str(&frag[a..b]);
            pages.push(std::mem::take(&mut carry));
            at = b;
        }
        if at < frag.len() {
            carry.push_str(&frag[at..]);
        }
        if !carry.trim().is_empty() {
            if let Some(last) = pages.last_mut() {
                last.push_str(&carry);
            } else {
                pages.push(carry);
            }
        }
        for (i, page) in pages.into_iter().enumerate() {
            let name = format!("第 {} 页", i + 1);
            out.push((name, level, page));
        }
    }
    out
}

/// 切章：优先按 Kindle 原生的 `mbp:pagebreak` 分页标记，其次按 `<hN>` 标题。
///
/// 保留原始标记而不是拍平成纯文本，段落缩进、加粗、图文位置、表格全部由
/// CSS 引擎决定——这正是「原生还原模式」与纯文本回退的差别。
fn segments(html: &str) -> Vec<(String, usize, String)> {
    let lower = html.to_ascii_lowercase();
    let mut cuts: Vec<usize> = Vec::new();
    let mut at = 0usize;
    while let Some(p) = lower[at..].find("<mbp:pagebreak") {
        let p = at + p;
        cuts.push(p);
        at = p + 1;
    }
    let marks = heading_marks(html);
    if cuts.len() < 2 {
        cuts = marks.iter().map(|m| m.0).collect();
    }
    if cuts.len() < 2 {
        let t = first_line_text(html);
        let t = if t.is_empty() {
            "正文".to_string()
        } else {
            t
        };
        return split_image_pages(vec![(t, 0, html.to_string())]);
    }

    let min_level = marks.iter().map(|m| m.1).min().unwrap_or(1);
    let mut out: Vec<(String, usize, String)> = Vec::new();
    let preface = &html[..cuts[0]];
    if strip_markup(preface).trim().chars().count() >= 20 {
        out.push(("卷首".to_string(), 0, preface.to_string()));
    }
    for (i, start) in cuts.iter().enumerate() {
        let end = cuts.get(i + 1).copied().unwrap_or(html.len());
        let frag = &html[*start..end];
        // 纯图片页的 strip_markup 结果为空，但它是扫描版书的正文，不能丢。
        if strip_markup(frag).trim().is_empty() && !frag.to_ascii_lowercase().contains("<img") {
            continue;
        }
        let inner = heading_marks(frag);
        let (title, level) = match inner.first() {
            Some(m) => (m.2.clone(), m.1.saturating_sub(min_level).min(3)),
            None => {
                let t = first_line_text(frag);
                if t.is_empty() {
                    (format!("第 {} 部分", out.len() + 1), 0)
                } else {
                    (t, 0)
                }
            }
        };
        out.push((title, level, frag.to_string()));
    }
    split_image_pages(out)
}

/// 扫描 `<hN>...</hN>`，返回 (起始下标, 层级, 标题文本)。
///
/// 只认带闭合标签的写法；标题文本去掉内嵌标签、实体解码后长度需在 1..=60 之间，
/// 避免把整段正文误当成标题。
fn heading_marks(html: &str) -> Vec<(usize, usize, String)> {
    let lower = html.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut out: Vec<(usize, usize, String)> = Vec::new();
    let mut i = 0usize;
    while i + 3 < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        let maybe = lower[i + 1..].chars().next().unwrap_or(' ');
        let level = match maybe {
            'h' => {
                let d = lower.as_bytes().get(i + 2).copied().unwrap_or(b'0');
                if (b'1'..=b'6').contains(&d) {
                    (d - b'0') as usize
                } else {
                    i += 1;
                    continue;
                }
            }
            _ => {
                i += 1;
                continue;
            }
        };
        // 必须是 <hN> / <hN ...>（而不是 <hr>、<html> 之类）
        let after = lower.as_bytes().get(i + 3).copied().unwrap_or(b'>');
        if !(after == b'>' || after == b' ') {
            i += 1;
            continue;
        }
        let Some(open_end) = lower[i..].find('>') else {
            break;
        };
        let open_end = i + open_end + 1;
        let close_tag = format!("</h{level}>");
        let Some(close_off) = lower[open_end..].find(&close_tag) else {
            i = open_end;
            continue;
        };
        let raw = &html[open_end..open_end + close_off];
        // 去掉内嵌标签（`<span>`、`<a>` 等）后取纯文本
        let mut t = String::with_capacity(raw.len());
        let mut skip = false;
        for c in raw.chars() {
            match c {
                '<' => skip = true,
                '>' => skip = false,
                _ if !skip => t.push(c),
                _ => {}
            }
        }
        let text = decode_entities(t.trim());
        let n = text.chars().count();
        if n > 0 && n <= 60 {
            out.push((i, level, text));
        }
        i = open_end + close_off + close_tag.len();
    }
    out
}

/// 书名：EXTH 503（更新后的书名）→ 文件内全名 → 文件名。
fn title_of(path: &Path, pkg: &Pkg) -> String {
    pkg.exth_string(503)
        .or_else(|| pkg.exth_string(0x21C))
        .or_else(|| {
            if pkg.full_name.trim().is_empty() {
                None
            } else {
                Some(pkg.full_name.trim().to_string())
            }
        })
        .unwrap_or_else(|| util::file_stem(&path.display().to_string()))
}

// ---------------------------------------------------------------- 样本生成

/// 自检用：把纯文本按 PalmDOC 方式压成 PDB 记录（此处直接用「不压缩」记录，
/// 压缩方式写 1，等价于真实 PalmDOC 未压缩档）。
pub fn build_sample_pdb(title: &str, text: &str) -> Vec<u8> {
    build_pdb_with_compression(title, text, COMPRESSION_NONE)
}

/// 自检用：构造一段用 PalmDOC 压缩算法压缩过的记录，覆盖解压路径。
pub fn build_sample_pdb_compressed(title: &str, text: &str) -> Vec<u8> {
    let raw = text.as_bytes();
    let compressed = palmdoc_compress(raw);
    build_pdb_raw(title, &[compressed], COMPRESSION_PALMDOC, raw.len())
}

fn build_pdb_with_compression(title: &str, text: &str, compression: u16) -> Vec<u8> {
    build_pdb_raw(title, &[text.as_bytes().to_vec()], compression, text.len())
}

/// 组装一个最小但结构完整的 PDB（记录 0 = PalmDOC 头，记录 1.. = 文本记录）。
fn build_pdb_raw(title: &str, text_recs: &[Vec<u8>], compression: u16, text_len: usize) -> Vec<u8> {
    let name = format!("{title}\0");
    let rec_count = text_recs.len() as u16;

    // 记录 0：PalmDOC 头（16 字节）+ 标题字符串
    let mut rec0: Vec<u8> = Vec::new();
    rec0.extend_from_slice(&compression.to_be_bytes());
    rec0.extend_from_slice(&0u16.to_be_bytes());
    rec0.extend_from_slice(&(text_len as u32).to_be_bytes());
    rec0.extend_from_slice(&rec_count.to_be_bytes());
    rec0.extend_from_slice(&4096u16.to_be_bytes());
    rec0.extend_from_slice(&0u16.to_be_bytes()); // encryption = none
    rec0.extend_from_slice(&0u16.to_be_bytes());
    rec0.extend_from_slice(name.as_bytes());

    let mut recs: Vec<Vec<u8>> = vec![rec0];
    recs.extend(text_recs.iter().cloned());
    build_pdb_container(title, b"TEXt", b"REAd", &recs)
}

/// 按「文件头 + 记录偏移表 + 记录内容」组装任意内容的 PDB 容器。
fn build_pdb_container(title: &str, ty: &[u8; 4], creator: &[u8; 4], recs: &[Vec<u8>]) -> Vec<u8> {
    let name = format!("{title}\0");
    let mut name_bytes = vec![0u8; 32];
    for (i, b) in name.as_bytes().iter().take(31).enumerate() {
        name_bytes[i] = *b;
    }
    let n = recs.len();

    let mut out: Vec<u8> = vec![0u8; 78];
    out[..32].copy_from_slice(&name_bytes);
    out[60..64].copy_from_slice(ty);
    out[64..68].copy_from_slice(creator);
    out[76..78].copy_from_slice(&(n as u16).to_be_bytes()); // 记录数（含记录 0）

    let table = 78 + 8 * (n + 1);
    let mut off = table;
    for (i, r) in recs.iter().enumerate() {
        out.extend_from_slice(&(off as u32).to_be_bytes());
        out.extend_from_slice(&(i as u32).to_be_bytes());
        off += r.len();
    }
    out.extend_from_slice(&(off as u32).to_be_bytes()); // 末尾哨兵偏移
    out.extend_from_slice(&0u32.to_be_bytes());
    for r in recs {
        out.extend_from_slice(r);
    }
    out
}

/// 记录 0 用的 PalmDOC + MOBI 头（含 EXTH 元数据与全名）。
fn mobi_header(title: &str, author: &str, text_len: usize, rec_count: u16) -> Vec<u8> {
    const MOBI_LEN: usize = 0xE8;

    let mut m: Vec<u8> = vec![0u8; MOBI_LEN];
    m[0..4].copy_from_slice(b"MOBI");
    m[4..8].copy_from_slice(&(MOBI_LEN as u32).to_be_bytes());
    m[0x0C..0x10].copy_from_slice(&65001u32.to_be_bytes()); // UTF-8
    m[0x5C..0x60].copy_from_slice(&0xFFFFFFFFu32.to_be_bytes()); // 无内嵌图片

    // EXTH：503 = 更新后的书名，100 = 作者
    let mut kv: Vec<(u32, &[u8])> = vec![(503, title.as_bytes()), (100, author.as_bytes())];
    kv.retain(|(_, v)| !v.is_empty());
    let mut exth: Vec<u8> = Vec::new();
    let total = 12 + kv.iter().map(|(_, v)| 8 + v.len()).sum::<usize>();
    exth.extend_from_slice(b"EXTH");
    exth.extend_from_slice(&(total as u32).to_be_bytes());
    exth.extend_from_slice(&(kv.len() as u32).to_be_bytes());
    for (t, v) in &kv {
        exth.extend_from_slice(&t.to_be_bytes());
        exth.extend_from_slice(&((8 + v.len()) as u32).to_be_bytes());
        exth.extend_from_slice(v);
    }

    // 全名放在 EXTH 之后，偏移相对记录起点
    let full = title.as_bytes();
    let full_off = 16 + MOBI_LEN + exth.len();
    m[0x44..0x48].copy_from_slice(&(full_off as u32).to_be_bytes());
    m[0x48..0x4C].copy_from_slice(&(full.len() as u32).to_be_bytes());

    let mut h: Vec<u8> = Vec::with_capacity(full_off + full.len());
    h.extend_from_slice(&COMPRESSION_NONE.to_be_bytes());
    h.extend_from_slice(&0u16.to_be_bytes());
    h.extend_from_slice(&(text_len as u32).to_be_bytes());
    h.extend_from_slice(&rec_count.to_be_bytes());
    h.extend_from_slice(&4096u16.to_be_bytes());
    h.extend_from_slice(&0u16.to_be_bytes()); // encryption = none
    h.extend_from_slice(&0u16.to_be_bytes());
    h.extend_from_slice(&m);
    h.extend_from_slice(&exth);
    h.extend_from_slice(full);
    h
}

/// 自检用：构造一个真实结构的 MOBI（PalmDOC 未压缩 + MOBI 头 + EXTH）。
pub fn build_sample_mobi(title: &str, author: &str, text: &str) -> Vec<u8> {
    let recs = vec![
        mobi_header(title, author, text.len(), 1),
        text.as_bytes().to_vec(),
    ];
    build_pdb_container(title, b"BOOK", b"MOBI", &recs)
}

/// 自检用：构造一个 KF8（AZW3）结构——记录 0 带 BOUNDARY，正文在 KF8 头之后。
pub fn build_sample_azw3(title: &str, author: &str, text: &str) -> Vec<u8> {
    let hdr = mobi_header(title, author, text.len(), 1);
    let mut r0 = hdr.clone();
    r0.extend_from_slice(&1u32.to_be_bytes()); // 边界记录号：KF8 头在记录 1
    r0.extend_from_slice(b"BOUNDARY");
    let recs = vec![r0, hdr, text.as_bytes().to_vec()];
    build_pdb_container(title, b"BOOK", b"MOBI", &recs)
}

/// 简易 PalmDOC 压缩（只为自检覆盖解压分支，不追求压缩率）。
fn palmdoc_compress(src: &[u8]) -> Vec<u8> {
    // 在已输入区域里找最长重复片段，长度 >= 5 时写成 LZ77 引用。
    let mut out: Vec<u8> = Vec::with_capacity(src.len());
    let mut i = 0usize;
    while i < src.len() {
        let mut best_len = 0usize;
        let mut best_dist = 0usize;
        let max_dist = i.min(2047);
        let max_len = 10.min(src.len() - i);
        for dist in 1..=max_dist {
            let mut l = 0usize;
            while l < max_len && src[i - dist + l] == src[i + l] {
                l += 1;
            }
            if l > best_len {
                best_len = l;
                best_dist = dist;
                if l == max_len {
                    break;
                }
            }
        }
        if best_len >= 5 {
            let pair: u16 = ((best_dist as u16) << 3) | ((best_len as u16 - 3) & 0x7);
            out.push(0x80 | (pair >> 8) as u8);
            out.push((pair & 0xFF) as u8);
            for k in 0..best_len {
                out.push(src[i + k]);
            }
            i += best_len;
        } else {
            out.push(src[i]);
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod page_tests {
    use super::*;

    /// 扫描版 MOBI：目录之后的 12 张 `<p><img recindex></p>` 必须拆成 12 页。
    #[test]
    fn scanned_mobi_splits_into_pages() {
        let mut html = String::from("<p>Table of Contents 目录索命杰克</p><mbp:pagebreak/>");
        for i in 1..=12 {
            html.push_str(&format!(
                "<p height=\"1em\" width=\"0pt\"><img align=\"baseline\" height=\"2938\" recindex=\"{:05}\" width=\"1964\"></img></p>",
                i
            ));
        }
        let segs = segments(&html);
        let pages: Vec<_> = segs.iter().filter(|(t, _, _)| t.starts_with("第 ")).collect();
        assert_eq!(pages.len(), 12, "扫描页应一页一章");
        assert!(pages.iter().all(|(_, _, f)| f.contains("recindex")));
        assert!(
            segs.iter().any(|(_, _, f)| f.contains("Table of Contents")),
            "目录段要保留"
        );
    }

    /// KF8 漫画：`<div aid><img style src></div>` 同样按页拆，保留 style。
    #[test]
    fn kf8_comic_splits_into_pages() {
        let mut html = String::new();
        for i in 1..=10 {
            html.push_str(&format!(
                "<div aid=\"a{i}\"><img style=\"width:800px;height:1107px;margin-top:86px;\" src=\"res/img/{i:05}.jpg\"></div>"
            ));
        }
        let segs = segments(&html);
        assert_eq!(segs.len(), 10);
        assert!(segs[0].2.contains("margin-top:86px"));
        assert!(segs[9].2.contains("res/img/00010.jpg"));
    }

    /// 图文混排正文（每图配大段文字）不能被误拆。
    #[test]
    fn text_with_a_few_images_stays_one_chapter() {
        let mut html = String::new();
        for i in 1..=3 {
            html.push_str(&format!(
                "<p><img src=\"res/img/{i:05}.jpg\"></p><p>{}</p>",
                "正文内容".repeat(60)
            ));
        }
        let segs = segments(&html);
        assert_eq!(segs.len(), 1);
    }
}
