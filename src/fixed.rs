//! 固定版式（fixed-layout）EPUB 的整页还原。
//!
//! DK / iBooks 一类图文书把每一页做成「一张整页插图 + 一层绝对定位文字」：
//! `META-INF/com.apple.ibooks.display-options.xml` 声明 `fixed-layout=true`，
//! 每个 `pageXXX.xhtml` 的 `<body>` 由 `<meta name="viewport">` 定死页面尺寸，
//! 内部用
//!
//! ```html
//! <div id="Page" style="position:absolute;width:1540.35px;height:2013.88px">
//!   <div id="ImageContainer"><img src="images/bg014_00.jpg" width="1540" height="2014"></div>
//!   <div id="TextContainer" style="transform:scale(0.043533);transform-origin:left bottom">
//!     <span class="s1 fs0 l1" style="left:1360.2px;bottom:43609.3px">Mammals</span>
//!   </div>
//! </div>
//! ```
//!
//! 这种结构交给流式排版（`html::parse_chapter` → `pagination::build_doc`）只能得到
//! 「一堆按文档顺序堆叠的段落和插图」——文字被挤到图片下方、坐标全部丢失，正是
//! 用户反馈的「文字浮在图片上面 / 后续章节无法排版」。
//!
//! 本模块把这些页面解析成**与页面同尺寸的绘制指令列表**（背景色 + 按文档顺序的
//! 图片 / 文本），由 `pagination` 原样装进一页，由 `app` 先铺背景再按绝对坐标绘制，
//! 不再参与流式分页。
//!
//! 只支持这类书真正用到的 CSS 子集：`position/left/top/right/bottom/width/height/
//! font-size/line-height/font-weight/font-style/color/letter-spacing/word-spacing/
//! transform/transform-origin/background-color`。遇到复杂选择器（后代、伪类、
//! `@media`）直接跳过，宁可少一点装饰也不能把坐标算错。

use std::collections::HashMap;

use egui::{Color32, Pos2, Rect};

use crate::util;
use crate::xmlparse::{self, Node, SeqItem};

/// 单页最多保留的绘制项（防畸形页面把内存吃光）
const MAX_ITEMS: usize = 4000;
/// 单个文本项的最大字符数
const MAX_TEXT_CHARS: usize = 600;
/// 默认行高倍数（CSS 未声明 line-height 时）
const DEFAULT_LINE: f32 = 1.2;

/// 一页固定版式内容：与 `viewport` 同尺寸的绘制指令。
#[derive(Debug, Clone)]
pub struct FixedPage {
    /// 页面逻辑宽（viewport 宽，px）
    pub width: f32,
    /// 页面逻辑高（viewport 高，px）
    pub height: f32,
    /// body 的背景色（灰度底，铺在背景图下面）
    pub bg: Option<Color32>,
    /// 按文档顺序排列的绘制项：背景图在前，文字在后
    pub items: Vec<FixedItem>,
}

/// 单个绘制项（保持文档顺序，先画的在下层）
#[derive(Debug, Clone)]
pub enum FixedItem {
    Text(FixedText),
    Img(FixedImg),
}

/// 一段绝对定位文字。`pos` 是页面坐标系里的左上角。
#[derive(Debug, Clone)]
pub struct FixedText {
    pub pos: Pos2,
    pub text: String,
    /// 已乘上父级 `transform` 缩放后的实际字号（px）
    pub font_px: f32,
    pub color: Color32,
    pub bold: bool,
    pub italic: bool,
    /// 已乘上缩放的字间距（px）
    pub letter_spacing: f32,
    /// 顺时针弧度（`transform` 里的旋转，弯曲的图注会用到）
    pub angle: f32,
}

/// 一张定位到页面上的图片。
#[derive(Debug, Clone)]
pub struct FixedImg {
    /// 页面坐标系里的矩形（已含 `transform`）
    pub rect: Rect,
    /// zip 内的资源路径（相对全书的根，可直接喂给 `ImageStore`）
    pub path: String,
    pub angle: f32,
}

impl FixedPage {
    /// 本页用到的图片路径（背景图也在这里）。
    pub fn image_paths(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for it in &self.items {
            if let FixedItem::Img(img) = it {
                if !out.iter().any(|p| p == &img.path) {
                    out.push(img.path.clone());
                }
            }
        }
        out
    }

    /// 本页纯文本（搜索高亮 / 字数统计用）
    pub fn plain_text(&self) -> String {
        let mut out = String::new();
        for it in &self.items {
            if let FixedItem::Text(t) = it {
                if !out.is_empty() {
                    out.push(' ');
                }
                out.push_str(&t.text);
            }
        }
        out
    }

    /// 渲染用的宽度（viewport 宽无效时兜底）
    pub fn safe_width(&self) -> f32 {
        if self.width.is_finite() && self.width > 16.0 {
            self.width
        } else {
            600.0
        }
    }

    /// 渲染用的高度（viewport 高无效时兜底）
    pub fn safe_height(&self) -> f32 {
        if self.height.is_finite() && self.height > 16.0 {
            self.height
        } else {
            800.0
        }
    }
}

// ---------------------------------------------------------------- 仿射变换

/// 2×3 仿射矩阵：`x' = a·x + c·y + e`，`y' = b·x + d·y + f`
type Aff = [f32; 6];

const IDENTITY: Aff = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];

/// `m ∘ n`：先施加 `n`，再施加 `m`
fn aff_mul(m: Aff, n: Aff) -> Aff {
    [
        m[0] * n[0] + m[2] * n[1],
        m[1] * n[0] + m[3] * n[1],
        m[0] * n[2] + m[2] * n[3],
        m[1] * n[2] + m[3] * n[3],
        m[0] * n[4] + m[2] * n[5] + m[4],
        m[1] * n[4] + m[3] * n[5] + m[5],
    ]
}

fn aff_apply(m: Aff, x: f32, y: f32) -> (f32, f32) {
    (m[0] * x + m[2] * y + m[4], m[1] * x + m[3] * y + m[5])
}

fn aff_translate(x: f32, y: f32) -> Aff {
    [1.0, 0.0, 0.0, 1.0, x, y]
}

/// 围绕 `(ox, oy)` 施加矩阵 `m`
fn aff_about(m: Aff, ox: f32, oy: f32) -> Aff {
    aff_mul(aff_translate(ox, oy), aff_mul(m, aff_translate(-ox, -oy)))
}

/// 矩阵的平均缩放（用于把 CSS 大坐标里的字号 / 字距折算成页面像素）
fn aff_scale(m: Aff) -> f32 {
    let sx = (m[0] * m[0] + m[1] * m[1]).sqrt();
    let sy = (m[2] * m[2] + m[3] * m[3]).sqrt();
    let s = (sx + sy) * 0.5;
    if s.is_finite() && s > 0.0 { s } else { 1.0 }
}

fn aff_angle(m: Aff) -> f32 {
    let a = m[1].atan2(m[0]);
    if a.is_finite() { a } else { 0.0 }
}

// ---------------------------------------------------------------- 极简样式表

/// 一条只含简单选择器的规则（tag / #id / .class 任意组合）
#[derive(Debug, Clone)]
struct Rule {
    tag: Option<String>,
    id: Option<String>,
    classes: Vec<String>,
    decls: Vec<(String, String)>,
}

/// 固定版式专用样式表：只保留能精确匹配到单个元素的选择器。
///
/// 全书 `Styles.css` 有一百多万字节、几千条 `.tN` / `.fN` / `.fsN` 规则，
/// 但真正决定版式的都是「单类名」规则，用到的属性也就那十几个；
/// 这里预先把它们解析成「类名 → 规则下标」的索引，避免每次解析页面都全表扫描。
#[derive(Debug, Default)]
pub struct MiniCss {
    rules: Vec<Rule>,
    by_class: HashMap<String, Vec<usize>>,
    by_id: HashMap<String, Vec<usize>>,
    by_tag: HashMap<String, Vec<usize>>,
    /// 被跳过的复杂选择器数量（排查用）
    pub skipped: usize,
}

impl MiniCss {
    /// 已索引的规则条数（诊断 / 自检用）
    pub fn len(&self) -> usize {
        self.rules.len()
    }

    /// 规则是否为空
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    pub fn parse(sources: &[&str]) -> Self {
        let mut css = MiniCss::default();
        for text in sources {
            css.parse_into(text);
        }
        css
    }

    /// 复制一份样式索引，并把「页面内嵌 `<style>`」的规则追加在末尾。
    ///
    /// fixed-layout 书里真正的版式常常写在 xhtml 的 `<style>` 里（`#TextContainer14
    /// { transform: scale(...) }`），而整书 CSS 只提供字体、颜色。缺了这份页面内规则，
    /// 绝对定位的文字就会落到页面坐标系之外、字号也不会被缩放，看起来就是「文字全没了」。
    /// 页面内规则按 CSS 语义排在外部样式表之后，同优先级时覆盖后者。
    fn with_page_style(&self, extra: &str) -> MiniCss {
        let mut merged = MiniCss {
            rules: self.rules.clone(),
            by_class: self.by_class.clone(),
            by_id: self.by_id.clone(),
            by_tag: self.by_tag.clone(),
            skipped: self.skipped,
        };
        merged.parse_into(extra);
        merged
    }

    fn parse_into(&mut self, text: &str) {
        let mut i = 0usize;
        // 注释先整体抹掉（长度不变，避免影响下标）
        let mut clean = text.to_string();
        if clean.contains("/*") {
            let mut out = String::with_capacity(clean.len());
            let mut rest = clean.as_str();
            while let Some(p) = rest.find("/*") {
                out.push_str(&rest[..p]);
                match rest[p + 2..].find("*/") {
                    Some(e) => rest = &rest[p + 2 + e + 2..],
                    None => {
                        rest = "";
                        break;
                    }
                }
            }
            out.push_str(rest);
            clean = out;
        }
        // 老式排版工具会用 HTML 注释把样式表包起来（`<style><!-- ... --></style>`）。
        // 不抹掉这两段标记，紧随其后的第一条规则选择器会带上 `<!--` 被整条跳过，
        // 而 fixed-layout 书里最关键的 `#TextContainer` 规则往往正好排在第一条。
        if clean.contains("<!--") || clean.contains("-->") {
            clean = clean.replace("<!--", "    ").replace("-->", "   ");
        }
        let s = clean.as_str();
        let bytes = s.as_bytes();
        let mut start = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'{' {
                let sel = s[start..i].trim();
                // 找配对的右花括号（@media 之类可以嵌套）
                let mut depth = 1usize;
                let mut j = i + 1;
                while j < bytes.len() && depth > 0 {
                    match bytes[j] {
                        b'{' => depth += 1,
                        b'}' => depth -= 1,
                        _ => {}
                    }
                    j += 1;
                }
                let body_end = j.saturating_sub(1).max(i + 1);
                let body = &s[(i + 1).min(body_end)..body_end];
                if !sel.starts_with('@') {
                    self.add_rule(sel, body);
                }
                i = j;
                start = i;
                continue;
            }
            if bytes[i] == b'}' {
                start = i + 1;
            }
            i += 1;
        }
    }

    fn add_rule(&mut self, sel: &str, body: &str) {
        let decls = parse_decls(body);
        if decls.is_empty() {
            return;
        }
        for part in sel.split(',') {
            let Some(rule) = simple_rule(part, decls.clone()) else {
                self.skipped += 1;
                continue;
            };
            let idx = self.rules.len();
            if let Some(c) = &rule.tag {
                self.by_tag.entry(c.clone()).or_default().push(idx);
            }
            if let Some(c) = &rule.id {
                self.by_id.entry(c.clone()).or_default().push(idx);
            }
            for c in &rule.classes {
                self.by_class.entry(c.clone()).or_default().push(idx);
            }
            self.rules.push(rule);
        }
    }

    /// 元素匹配到的声明（按样式表源顺序合并，后面的覆盖前面的）
    fn decls(&self, node: &Node) -> Vec<(String, String)> {
        let mut idxs: Vec<usize> = Vec::new();
        let tag = node.local();
        if let Some(list) = self.by_tag.get(tag) {
            idxs.extend_from_slice(list);
        }
        if let Some(id) = node.attr("id") {
            if let Some(list) = self.by_id.get(id) {
                idxs.extend_from_slice(list);
            }
        }
        if let Some(class) = node.attr("class") {
            for c in class.split_whitespace() {
                if let Some(list) = self.by_class.get(c) {
                    idxs.extend_from_slice(list);
                }
            }
        }
        if idxs.is_empty() {
            return Vec::new();
        }
        idxs.sort_unstable();
        idxs.dedup();
        let mut out: Vec<(String, String)> = Vec::new();
        for idx in idxs {
            let rule = &self.rules[idx];
            if !rule.matches(node) {
                continue;
            }
            for (k, v) in &rule.decls {
                out.push((k.clone(), v.clone()));
            }
        }
        out
    }
}

impl Rule {
    fn matches(&self, node: &Node) -> bool {
        if let Some(t) = &self.tag {
            if !t.eq_ignore_ascii_case(node.local()) {
                return false;
            }
        }
        if let Some(id) = &self.id {
            if node.attr("id") != Some(id.as_str()) {
                return false;
            }
        }
        if !self.classes.is_empty() {
            let class = node.attr("class").unwrap_or("");
            let have: Vec<&str> = class.split_whitespace().collect();
            for c in &self.classes {
                if !have.iter().any(|h| h == c) {
                    return false;
                }
            }
        }
        true
    }
}

/// 解析单个简单选择器；含后代 / 子代 / 伪类 / 属性选择器的一律放弃
fn simple_rule(sel: &str, decls: Vec<(String, String)>) -> Option<Rule> {
    let s = sel.trim();
    if s.is_empty()
        || s.contains(' ')
        || s.contains('>')
        || s.contains('+')
        || s.contains('~')
        || s.contains(':')
        || s.contains('[')
        || s.contains('*')
    {
        return None;
    }
    let mut rule = Rule {
        tag: None,
        id: None,
        classes: Vec::new(),
        decls,
    };
    let mut buf = String::new();
    let mut kind = '\0';
    let flush = |kind: char, buf: &mut String, rule: &mut Rule| {
        if buf.is_empty() {
            return;
        }
        match kind {
            '.' => rule.classes.push(buf.clone()),
            '#' => rule.id = Some(buf.clone()),
            _ => rule.tag = Some(buf.to_ascii_lowercase()),
        }
        buf.clear();
    };
    for ch in s.chars() {
        if ch == '.' || ch == '#' {
            flush(kind, &mut buf, &mut rule);
            kind = ch;
        } else {
            buf.push(ch);
        }
    }
    flush(kind, &mut buf, &mut rule);
    Some(rule)
}

fn parse_decls(text: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for part in text.split(';') {
        let Some(colon) = part.find(':') else {
            continue;
        };
        let name = part[..colon].trim().to_ascii_lowercase();
        let value = part[colon + 1..].trim().to_string();
        if name.is_empty() || value.is_empty() {
            continue;
        }
        // `-webkit-transform` 之类的厂商前缀统一按标准属性名收集
        let name = strip_vendor(&name);
        if name.is_empty() {
            continue;
        }
        out.retain(|(k, _)| k != &name);
        out.push((name, value));
    }
    out
}

fn strip_vendor(name: &str) -> String {
    let mut n = name.trim().to_ascii_lowercase();
    for p in ["-webkit-", "-moz-", "-ms-", "-o-"] {
        if let Some(rest) = n.strip_prefix(p) {
            n = rest.to_string();
            break;
        }
    }
    n
}

// ---------------------------------------------------------------- 数值解析

fn num(v: &str) -> Option<f32> {
    let t = v.trim();
    let t = t.trim_end_matches('!').trim();
    t.trim_end_matches("important")
        .trim()
        .parse::<f32>()
        .ok()
}

fn len_px(v: &str, base: f32, font: f32) -> Option<f32> {
    let t = v.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("auto") || t.eq_ignore_ascii_case("none") {
        return None;
    }
    if let Some(p) = t.strip_suffix("px") {
        return num(p);
    }
    if let Some(p) = t.strip_suffix('%') {
        return num(p).map(|x| x * base / 100.0);
    }
    if let Some(p) = t.strip_suffix("pt") {
        return num(p).map(|x| x * 4.0 / 3.0);
    }
    if let Some(p) = t.strip_suffix("pc") {
        return num(p).map(|x| x * 16.0);
    }
    if let Some(p) = t.strip_suffix("em") {
        return num(p).map(|x| x * font);
    }
    if let Some(p) = t.strip_suffix("rem") {
        return num(p).map(|x| x * 16.0);
    }
    num(t)
}

fn parse_color(v: &str) -> Option<Color32> {
    let t = v.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("inherit") || t.eq_ignore_ascii_case("transparent") {
        return None;
    }
    if let Some(hex) = t.strip_prefix('#') {
        let hex = hex.trim();
        let parse = |s: &str| u8::from_str_radix(s, 16).ok();
        return match hex.len() {
            3 => {
                let r = parse(&hex[0..1])?;
                let g = parse(&hex[1..2])?;
                let b = parse(&hex[2..3])?;
                Some(Color32::from_rgb(r * 17, g * 17, b * 17))
            }
            6 => Some(Color32::from_rgb(
                parse(&hex[0..2])?,
                parse(&hex[2..4])?,
                parse(&hex[4..6])?,
            )),
            8 => Some(Color32::from_rgba_unmultiplied(
                parse(&hex[0..2])?,
                parse(&hex[2..4])?,
                parse(&hex[4..6])?,
                parse(&hex[6..8])?,
            )),
            _ => None,
        };
    }
    let lower = t.to_ascii_lowercase();
    for (name, rgb) in [
        ("black", (0u8, 0u8, 0u8)),
        ("white", (255, 255, 255)),
        ("red", (255, 0, 0)),
        ("green", (0, 128, 0)),
        ("blue", (0, 0, 255)),
        ("gray", (128, 128, 128)),
        ("grey", (128, 128, 128)),
        ("silver", (192, 192, 192)),
        ("navy", (0, 0, 128)),
        ("maroon", (128, 0, 0)),
        ("olive", (128, 128, 0)),
        ("purple", (128, 0, 128)),
        ("teal", (0, 128, 128)),
    ] {
        if lower == name {
            return Some(Color32::from_rgb(rgb.0, rgb.1, rgb.2));
        }
    }
    if let Some(rest) = lower.strip_prefix("rgb(").or(lower.strip_prefix("rgba(")) {
        let rest = rest.trim_end_matches(')');
        let parts: Vec<&str> = rest
            .split(|c| c == ',' || c == ' ' || c == '/')
            .filter(|p| !p.trim().is_empty())
            .collect();
        if parts.len() >= 3 {
            let ch = |s: &str| -> u8 {
                let s = s.trim();
                if let Some(p) = s.strip_suffix('%') {
                    let v = p.trim().parse::<f32>().unwrap_or(0.0);
                    return (v * 2.55).clamp(0.0, 255.0).round() as u8;
                }
                s.parse::<f32>().unwrap_or(0.0).clamp(0.0, 255.0).round() as u8
            };
            return Some(Color32::from_rgb(ch(parts[0]), ch(parts[1]), ch(parts[2])));
        }
    }
    None
}

/// `transform`：支持 matrix / scale / translate / rotate / matrix3d（取前 6 位）
fn parse_transform(v: &str) -> Option<Aff> {
    let mut m = IDENTITY;
    let mut found = false;
    let mut rest = v.trim();
    while let Some(open) = rest.find('(') {
        let name = rest[..open].trim().to_ascii_lowercase();
        let Some(close) = rest[open..].find(')') else {
            break;
        };
        let args: Vec<f32> = rest[open + 1..open + close]
            .split(|c| c == ',' || c == ' ')
            .filter(|s| !s.trim().is_empty())
            .filter_map(|s| {
                let t = s.trim().trim_end_matches("deg").trim_end_matches("rad");
                num(t)
            })
            .collect();
        let name = strip_vendor(&name);
        let step: Option<Aff> = match name.as_str() {
            "matrix" if args.len() >= 6 => Some([
                args[0], args[1], args[2], args[3], args[4], args[5],
            ]),
            "matrix3d" if args.len() >= 16 => Some([
                args[0], args[1], args[4], args[5], args[12], args[13],
            ]),
            "scale" if !args.is_empty() => {
                let sx = args[0];
                let sy = *args.get(1).unwrap_or(&sx);
                Some([sx, 0.0, 0.0, sy, 0.0, 0.0])
            }
            "scalex" if !args.is_empty() => Some([args[0], 0.0, 0.0, 1.0, 0.0, 0.0]),
            "scaley" if !args.is_empty() => Some([1.0, 0.0, 0.0, args[0], 0.0, 0.0]),
            "translate" if !args.is_empty() => {
                Some(aff_translate(args[0], *args.get(1).unwrap_or(&0.0)))
            }
            "translatex" if !args.is_empty() => Some(aff_translate(args[0], 0.0)),
            "translatey" if !args.is_empty() => Some(aff_translate(0.0, args[0])),
            "rotate" if !args.is_empty() => {
                let a = args[0].to_radians();
                Some([a.cos(), a.sin(), -a.sin(), a.cos(), 0.0, 0.0])
            }
            _ => None,
        };
        if let Some(step) = step {
            m = aff_mul(m, step);
            found = true;
        }
        rest = &rest[open + close + 1..];
    }
    if found { Some(m) } else { None }
}

/// `transform-origin`：关键字 / px / %
#[derive(Clone, Copy, Debug)]
struct Origin {
    x_px: Option<f32>,
    x_pct: f32,
    y_px: Option<f32>,
    y_pct: f32,
}

impl Default for Origin {
    fn default() -> Self {
        Origin {
            x_px: None,
            x_pct: 50.0,
            y_px: None,
            y_pct: 50.0,
        }
    }
}

fn parse_origin(v: &str, font: f32) -> Origin {
    let mut o = Origin::default();
    let parts: Vec<&str> = v.split_whitespace().collect();
    let mut seen_x = false;
    let mut seen_y = false;
    for p in parts {
        let t = p.trim().to_ascii_lowercase();
        let is_y = matches!(t.as_str(), "top" | "bottom");
        let is_x = matches!(t.as_str(), "left" | "right");
        if t == "center" {
            if !seen_x {
                o.x_pct = 50.0;
                seen_x = true;
            } else {
                o.y_pct = 50.0;
                seen_y = true;
            }
            continue;
        }
        if is_y && !seen_y {
            o.y_px = None;
            o.y_pct = if t == "top" { 0.0 } else { 100.0 };
            seen_y = true;
            continue;
        }
        if is_x && !seen_x {
            o.x_px = None;
            o.x_pct = if t == "left" { 0.0 } else { 100.0 };
            seen_x = true;
            continue;
        }
        if let Some(px) = len_px(&t, 100.0, font) {
            if !seen_x {
                if t.ends_with('%') {
                    o.x_pct = px;
                } else {
                    o.x_px = Some(px);
                }
                seen_x = true;
            } else if !seen_y {
                if t.ends_with('%') {
                    o.y_pct = px;
                } else {
                    o.y_px = Some(px);
                }
                seen_y = true;
            }
        }
    }
    o
}

// ---------------------------------------------------------------- 元素计算样式

#[derive(Clone, Debug)]
struct St {
    absolute: bool,
    left: Option<f32>,
    top: Option<f32>,
    right: Option<f32>,
    bottom: Option<f32>,
    width: Option<f32>,
    height: Option<f32>,
    font_px: f32,
    line: f32,
    color: Color32,
    bold: bool,
    italic: bool,
    letter_spacing: f32,
    word_spacing: f32,
    background: Option<Color32>,
    transform: Option<Aff>,
    origin: Origin,
    hide: bool,
}

impl St {
    fn positioned(&self) -> bool {
        self.absolute
            || self.left.is_some()
            || self.top.is_some()
            || self.right.is_some()
            || self.bottom.is_some()
    }
}

fn computed(
    node: &Node,
    css: &MiniCss,
    parent_font: f32,
    parent_color: Color32,
    space_w: f32,
    space_h: f32,
) -> St {
    let mut st = St {
        absolute: false,
        left: None,
        top: None,
        right: None,
        bottom: None,
        width: None,
        height: None,
        font_px: parent_font,
        line: DEFAULT_LINE,
        color: parent_color,
        bold: false,
        italic: false,
        letter_spacing: 0.0,
        word_spacing: 0.0,
        background: None,
        transform: None,
        origin: Origin::default(),
        hide: false,
    };
    let mut decls = css.decls(node);
    if let Some(inline) = node.attr("style") {
        for (k, v) in parse_decls(inline) {
            decls.retain(|(a, _)| a != &k);
            decls.push((k, v));
        }
    }
    for (k, v) in &decls {
        match k.as_str() {
            "position" => st.absolute = v.trim().eq_ignore_ascii_case("absolute")
                || v.trim().eq_ignore_ascii_case("fixed"),
            "left" => st.left = len_px(v, space_w, st.font_px),
            "right" => st.right = len_px(v, space_w, st.font_px),
            "top" => st.top = len_px(v, space_h, st.font_px),
            "bottom" => st.bottom = len_px(v, space_h, st.font_px),
            "width" => st.width = len_px(v, space_w, st.font_px),
            "height" => st.height = len_px(v, space_h, st.font_px),
            "font-size" => {
                if let Some(px) = len_px(v, parent_font, parent_font) {
                    // 极小字号视为异常（这类书用大字号 + scale 缩放）
                    st.font_px = px.clamp(1.0, 20000.0);
                }
            }
            "line-height" => {
                if let Some(x) = num(v) {
                    if x > 4.0 {
                        // 绝对值（px）
                        let px = len_px(v, st.line, st.font_px).unwrap_or(x);
                        if st.font_px > 0.5 {
                            st.line = (px / st.font_px).clamp(0.5, 4.0);
                        }
                    } else if x > 0.3 {
                        st.line = x;
                    }
                }
            }
            "color" => {
                if let Some(c) = parse_color(v) {
                    st.color = c;
                }
            }
            "background-color" => st.background = parse_color(v),
            "font-weight" => {
                let t = v.trim().to_ascii_lowercase();
                st.bold = t == "bold" || t == "bolder" || t.parse::<u32>().map(|n| n >= 600).unwrap_or(false);
            }
            "font-style" => st.italic = v.trim().eq_ignore_ascii_case("italic"),
            "letter-spacing" => {
                st.letter_spacing = len_px(v, st.font_px, st.font_px).unwrap_or(0.0)
            }
            "word-spacing" => st.word_spacing = len_px(v, st.font_px, st.font_px).unwrap_or(0.0),
            "transform" => st.transform = parse_transform(v),
            "transform-origin" => st.origin = parse_origin(v, st.font_px),
            "display" => st.hide = v.trim().eq_ignore_ascii_case("none"),
            "visibility" => st.hide = st.hide || v.trim().eq_ignore_ascii_case("hidden"),
            _ => {}
        }
    }
    // width/height 属性（图片常用）
    if st.width.is_none() {
        if let Some(w) = node.attr("width") {
            st.width = len_px(w, space_w, st.font_px);
        }
    }
    if st.height.is_none() {
        if let Some(h) = node.attr("height") {
            st.height = len_px(h, space_h, st.font_px);
        }
    }
    st
}

/// 估算元素自身高度（用于 `bottom` 定位与 `transform-origin` 百分比）。
///
/// 这类书的文字元素只声明 `left/bottom`，不声明高度；高度必须从字号推出来，
/// 否则「元素上下沿」错位，缩放后文字会整体偏移。
fn estimate_height(node: &Node, css: &MiniCss, font: f32, depth: usize) -> f32 {
    if depth > 6 {
        return font * DEFAULT_LINE;
    }
    if !node.text.trim().is_empty() {
        return font * DEFAULT_LINE;
    }
    for c in &node.children {
        let tag = c.local();
        if tag == "img" {
            if let Some(h) = c.attr("height").and_then(|v| len_px(v, 0.0, font)) {
                return h;
            }
            continue;
        }
        let cs = computed(c, css, font, Color32::BLACK, 1000.0, 1000.0);
        if cs.hide {
            continue;
        }
        if !c.text.trim().is_empty() {
            return cs.font_px * cs.line;
        }
        let nested = estimate_height(c, css, cs.font_px, depth + 1);
        if nested > 0.0 {
            return nested;
        }
    }
    font * DEFAULT_LINE
}

// ---------------------------------------------------------------- 页面提取

/// 从章节 XHTML 中提取固定版式页面。
///
/// 只有同时满足「viewport 尺寸可用」且「至少解析出一个绘制项」时才返回 `Some`，
/// 其余情况返回 `None`，由调用方回退到流式排版（普通 EPUB 不受影响）。
pub fn extract(html: &str, base_dir: &str, css: &MiniCss) -> Option<FixedPage> {
    let doc = xmlparse::parse(html);
    // 页面内嵌 `<style>`：DK / iBooks 这类 fixed-layout 书把真正的版式（`#TextContainer
    // { transform: scale(...) }`）写在 xhtml 自己身上，整书 CSS 只给字体与颜色。
    // 只用外部样式表的话，缩放不会生效，绝对定位的文字会跑到页面外 → 版式全丢。
    let mut page_css = String::new();
    collect_style(&doc, &mut page_css);
    let merged;
    let css: &MiniCss = if page_css.trim().is_empty() {
        css
    } else {
        merged = css.with_page_style(&page_css);
        &merged
    };
    let (mut page_w, mut page_h) = viewport(&doc).unwrap_or((0.0, 0.0));
    let body = doc.find("body").unwrap_or(&doc);
    let body_st = computed(body, css, 16.0, Color32::BLACK, page_w.max(600.0), page_h.max(800.0));
    if page_w <= 16.0 {
        page_w = body_st.width.unwrap_or(0.0);
    }
    if page_h <= 16.0 {
        page_h = body_st.height.unwrap_or(0.0);
    }
    // 没有任何固定尺寸线索：不是固定版式页面
    if page_w < 32.0 || page_h < 32.0 || !page_w.is_finite() || !page_h.is_finite() {
        return None;
    }
    let mut walker = Walker {
        css,
        base: base_dir,
        items: Vec::new(),
        budget: MAX_ITEMS,
    };
    walker.walk(body, IDENTITY, page_w, page_h, 16.0, Color32::BLACK, 0);
    if walker.items.is_empty() {
        return None;
    }
    Some(FixedPage {
        width: page_w,
        height: page_h,
        bg: body_st.background,
        items: walker.items,
    })
}

/// 收集文档里所有 `<style>` 元素的文本（页面内嵌样式表）
fn collect_style(node: &Node, out: &mut String) {
    if node.local().eq_ignore_ascii_case("style") {
        let mut buf = String::new();
        for s in &node.seq {
            if let SeqItem::Text(t) = s {
                buf.push_str(t);
            }
        }
        if buf.trim().is_empty() {
            buf.push_str(&node.text);
        }
        out.push_str(&buf);
        out.push('\n');
        return;
    }
    for c in &node.children {
        collect_style(c, out);
    }
}

/// `<meta name="viewport" content="width=1540.35, height=2013.88">`
fn viewport(doc: &Node) -> Option<(f32, f32)> {
    let mut metas: Vec<&Node> = Vec::new();
    doc.find_all("meta", &mut metas);
    for m in metas {
        let is_viewport = m
            .attr("name")
            .map(|n| n.eq_ignore_ascii_case("viewport"))
            .unwrap_or(false);
        if !is_viewport {
            continue;
        }
        let Some(content) = m.attr("content") else {
            continue;
        };
        let mut w = 0.0;
        let mut h = 0.0;
        for part in content.split(|c| c == ',' || c == ';' || c == ' ') {
            let Some(eq) = part.find('=') else { continue };
            let key = part[..eq].trim().to_ascii_lowercase();
            let val = part[eq + 1..].trim();
            let Ok(v) = val.parse::<f32>() else { continue };
            match key.as_str() {
                "width" => w = v,
                "height" => h = v,
                _ => {}
            }
        }
        if w > 16.0 && h > 16.0 {
            return Some((w, h));
        }
    }
    None
}

struct Walker<'a> {
    css: &'a MiniCss,
    base: &'a str,
    items: Vec<FixedItem>,
    budget: usize,
}

impl<'a> Walker<'a> {
    #[allow(clippy::too_many_arguments)]
    fn walk(
        &mut self,
        node: &Node,
        parent: Aff,
        space_w: f32,
        space_h: f32,
        parent_font: f32,
        parent_color: Color32,
        depth: usize,
    ) {
        if self.budget == 0 || depth > 24 {
            return;
        }
        let tag = node.local().to_ascii_lowercase();
        // 图片：单独成项（背景整页图 / 插图 / 小图标）
        if tag == "img" {
            self.push_img(node, parent, space_w, space_h, parent_font);
            self.budget = self.budget.saturating_sub(1);
            return;
        }
        let st = computed(node, self.css, parent_font, parent_color, space_w, space_h);
        if st.hide {
            return;
        }
        let font = st.font_px;
        let color = st.color;
        let positioned = st.positioned();
        // 元素在父坐标系里的位置与自身变换
        let (frame, own_w, own_h) = if positioned {
            let own_h = st
                .height
                .unwrap_or_else(|| estimate_height(node, self.css, font, depth));
            let own_w = st.width.unwrap_or(0.0);
            let x = if let Some(l) = st.left {
                l
            } else if let Some(r) = st.right {
                space_w - r - own_w
            } else {
                0.0
            };
            let y = if let Some(t) = st.top {
                t
            } else if let Some(b) = st.bottom {
                space_h - b - own_h
            } else {
                0.0
            };
            let ox = st.origin.x_px.unwrap_or(st.origin.x_pct / 100.0 * own_w);
            let oy = st.origin.y_px.unwrap_or(st.origin.y_pct / 100.0 * own_h);
            let local = match st.transform {
                Some(m) => aff_about(m, ox, oy),
                None => IDENTITY,
            };
            (
                aff_mul(parent, aff_mul(aff_translate(x, y), local)),
                own_w,
                own_h,
            )
        } else {
            (parent, 0.0, 0.0)
        };

        // 文本：归属到最近的定位元素，避免同一句话被父子重复收集
        if positioned {
            let text = self.collect_text(node);
            if !text.is_empty() {
                let (px, py) = aff_apply(frame, 0.0, 0.0);
                let scale = aff_scale(parent);
                self.items.push(FixedItem::Text(FixedText {
                    pos: Pos2::new(px, py),
                    text,
                    font_px: (font * scale).clamp(1.0, 900.0),
                    color,
                    bold: st.bold,
                    italic: st.italic,
                    letter_spacing: (st.letter_spacing * scale).clamp(-40.0, 40.0),
                    angle: aff_angle(frame),
                }));
                self.budget = self.budget.saturating_sub(1);
            }
        }

        // 子元素：定位子元素单独处理；非定位子元素只在父元素没有产出文本时下潜，
        // 否则会把同一段文字画两遍。
        let child_space_w = if own_w > 0.0 { own_w } else { space_w };
        let child_space_h = if own_h > 0.0 { own_h } else { space_h };
        for c in &node.children {
            if self.budget == 0 {
                break;
            }
            let ctag = c.local().to_ascii_lowercase();
            if ctag == "img" {
                self.push_img(c, frame, child_space_w, child_space_h, font);
                self.budget = self.budget.saturating_sub(1);
                continue;
            }
            let cs = computed(c, self.css, font, color, child_space_w, child_space_h);
            if cs.hide {
                continue;
            }
            if cs.positioned() {
                self.walk(c, frame, child_space_w, child_space_h, font, color, depth + 1);
            } else if !positioned || !self.item_has_text(node) {
                self.walk(c, frame, child_space_w, child_space_h, font, color, depth + 1);
            }
        }
    }

    /// 当前元素是否已经产出了文本项（用文本长度粗判，够用且不额外算样式）
    fn item_has_text(&self, node: &Node) -> bool {
        !node.text.trim().is_empty()
    }

    /// 收集属于本元素的文本：跳过定位后代（它们自己成项）与图片
    fn collect_text(&self, node: &Node) -> String {
        let mut out = String::new();
        self.collect_into(node, &mut out, 0);
        normalize_text(&out)
    }

    fn collect_into(&self, node: &Node, out: &mut String, depth: usize) {
        if depth > 12 || out.chars().count() > MAX_TEXT_CHARS * 2 {
            return;
        }
        for s in &node.seq {
            match s {
                SeqItem::Text(t) => out.push_str(t),
                SeqItem::Elem(i) => {
                    let Some(c) = node.children.get(*i) else {
                        continue;
                    };
                    let tag = c.local().to_ascii_lowercase();
                    if tag == "img" || tag == "br" {
                        continue;
                    }
                    // 定位后代自己成项，不能并在父项里
                    let cs = computed(c, self.css, 16.0, Color32::BLACK, 1000.0, 1000.0);
                    if cs.positioned() {
                        continue;
                    }
                    self.collect_into(c, out, depth + 1);
                }
            }
        }
    }

    fn push_img(
        &mut self,
        node: &Node,
        parent: Aff,
        space_w: f32,
        space_h: f32,
        font: f32,
    ) {
        let Some(src) = node
            .attr("src")
            .or_else(|| node.attr_local("href"))
            .map(|s| s.trim().to_string())
        else {
            return;
        };
        if src.is_empty() || src.starts_with("data:") {
            return;
        }
        let st = computed(node, self.css, font, Color32::BLACK, space_w, space_h);
        let w = st.width.unwrap_or(space_w).max(0.0);
        let h = st.height.unwrap_or(space_h).max(0.0);
        // 位置：图片自身若无定位，则沿用父元素位置（整页背景图就是这种）
        let x = st.left.unwrap_or(0.0);
        let y = match (st.top, st.bottom) {
            (Some(t), _) => t,
            (None, Some(b)) => space_h - b - h,
            _ => 0.0,
        };
        let local = match st.transform {
            Some(m) => {
                let ox = st.origin.x_px.unwrap_or(st.origin.x_pct / 100.0 * w);
                let oy = st.origin.y_px.unwrap_or(st.origin.y_pct / 100.0 * h);
                aff_about(m, ox, oy)
            }
            None => IDENTITY,
        };
        let frame = if st.positioned() {
            aff_mul(parent, aff_mul(aff_translate(x, y), local))
        } else {
            aff_mul(parent, local)
        };
        let (x0, y0) = aff_apply(frame, 0.0, 0.0);
        let (x1, y1) = aff_apply(frame, w, h);
        let rect = Rect::from_min_max(
            Pos2::new(x0.min(x1), y0.min(y1)),
            Pos2::new(x0.max(x1), y0.max(y1)),
        );
        self.items.push(FixedItem::Img(FixedImg {
            rect,
            path: util::resolve_path(self.base, &src),
            angle: 0.0,
        }));
    }
}

/// 合并空白（`white-space:pre` 在源文件里的换行缩进不能带进来）
fn normalize_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut space = false;
    for ch in s.chars() {
        if ch == '\n' || ch == '\r' || ch == '\t' || ch == '\u{a0}' || ch == ' ' {
            space = true;
            continue;
        }
        if space && !out.is_empty() {
            out.push(' ');
        }
        space = false;
        out.push(ch);
    }
    let t = out.trim();
    t.chars().take(MAX_TEXT_CHARS).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_matrix_and_origin() {
        let m = parse_transform("matrix(0.043533,0,0,0.043533,0,0)").unwrap();
        assert!((m[0] - 0.043533).abs() < 1e-6);
        let o = parse_origin("left bottom", 16.0);
        assert_eq!(o.x_pct, 0.0);
        assert_eq!(o.y_pct, 100.0);
    }

    #[test]
    fn parses_page_with_absolute_text() {
        let css = MiniCss::parse(&["\
.s1{position:absolute;white-space:pre}\n\
.fs0{font-size:100px}\n"]);
        let html = r#"<html><head><meta name="viewport" content="width=600, height=800"/></head>
<body style="background-color:#808080">
<div id="Page" style="position:absolute;top:0px;left:0px;width:600px;height:800px">
<div><img src="images/bg.jpg" width="600" height="800" style="position:absolute"/></div>
<div style="position:absolute;height:100%;width:100%;transform:scale(0.5);transform-origin:left bottom">
<span class="s1 fs0" style="left:200px;bottom:1000px">Hello</span>
</div>
</div></body></html>"#;
        let page = extract(html, "OEBPS", &css).expect("fixed page");
        assert_eq!(page.items.len(), 2);
        match &page.items[0] {
            FixedItem::Img(img) => assert!(img.path.ends_with("bg.jpg")),
            _ => panic!("first item should be the background image"),
        }
        match &page.items[1] {
            FixedItem::Text(t) => {
                assert_eq!(t.text, "Hello");
                assert!((t.font_px - 50.0).abs() < 1.0, "font {}", t.font_px);
                assert!((t.pos.x - 100.0).abs() < 1.0, "x {}", t.pos.x);
            }
            _ => panic!("second item should be text"),
        }
    }
}
