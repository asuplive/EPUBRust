//! 极简容错 XML 解析器。
//!
//! 只为解析 OPF / NCX / nav.xhtml / 章节 XHTML 服务：不校验命名空间、不校验 DTD，
//! 遇到不匹配的闭合标签时尽量恢复现场，绝不 panic。
//!
//! 每个元素节点保存：
//! * `children`：子元素（便于 `find` / `children_named` 之类的树查询）
//! * `seq`：**按文档顺序**混合排列的文本片段与子元素索引（渲染时需要保序）
//! * `path`：元素路径（如 `html/body/div/p`），用于简化 CSS 选择器匹配

#[derive(Debug, Clone)]
pub enum SeqItem {
    /// 直接文本（已做实体解码）
    Text(String),
    /// `children` 中的下标
    Elem(usize),
}

#[derive(Debug, Clone, Default)]
pub struct Node {
    /// 原始标签名（可能带命名空间前缀，如 `opf:item`）
    pub name: String,
    pub attrs: Vec<(String, String)>,
    pub children: Vec<Node>,
    /// 按文档顺序的文本 / 子元素序列
    pub seq: Vec<SeqItem>,
    /// 该元素自身的直接文本（合并后的简版，便于快速取纯文本）
    pub text: String,
    /// 元素路径（不含命名空间前缀），如 `html/body/p`
    pub path: String,
}

impl Node {
    fn new(name: String, attrs: Vec<(String, String)>, parent_path: &str) -> Self {
        let local = local_name(&name);
        let path = if parent_path.is_empty() {
            local.to_string()
        } else {
            format!("{parent_path}/{local}")
        };
        Self {
            name,
            attrs,
            children: Vec::new(),
            seq: Vec::new(),
            text: String::new(),
            path,
        }
    }

    /// 取属性（精确匹配，含命名空间前缀）。
    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    /// 取属性（忽略命名空间前缀），`href` 可匹配 `xlink:href`。
    #[allow(dead_code)] // 供需要忽略命名空间前缀的解析场景使用
    pub fn attr_local(&self, local: &str) -> Option<&str> {
        if let Some(v) = self.attr(local) {
            return Some(v);
        }
        self.attrs
            .iter()
            .find(|(k, _)| local_name(k) == local)
            .map(|(_, v)| v.as_str())
    }

    /// 本元素的本地名（去掉 `opf:` 之类前缀）。
    pub fn local(&self) -> &str {
        local_name(&self.name)
    }

    /// 深度优先查找第一个本地名匹配的后代。
    pub fn find(&self, local: &str) -> Option<&Node> {
        for child in &self.children {
            if child.local() == local {
                return Some(child);
            }
            if let Some(n) = child.find(local) {
                return Some(n);
            }
        }
        None
    }

    /// 深度优先查找全部本地名匹配的后代。
    pub fn find_all<'a>(&'a self, local: &str, out: &mut Vec<&'a Node>) {
        for child in &self.children {
            if child.local() == local {
                out.push(child);
            }
            child.find_all(local, out);
        }
    }

    /// 直接子元素中本地名匹配的节点。
    pub fn children_named<'a>(&'a self, local: &str) -> Vec<&'a Node> {
        self.children
            .iter()
            .filter(|c| c.local() == local)
            .collect()
    }

    /// 按文档顺序拼接所有后代文本（HTML 中的 `textContent`）。
    pub fn deep_text(&self) -> String {
        let mut out = String::new();
        self.collect_text(&mut out);
        out
    }

    fn collect_text(&self, out: &mut String) {
        if self.seq.is_empty() {
            out.push_str(&self.text);
            for c in &self.children {
                c.collect_text(out);
            }
            return;
        }
        for item in &self.seq {
            match item {
                SeqItem::Text(t) => out.push_str(t),
                SeqItem::Elem(i) => {
                    if let Some(child) = self.children.get(*i) {
                        child.collect_text(out);
                    }
                }
            }
        }
    }

    /// 元素路径，例如 `html/body/div/p`。
    pub fn path(&self) -> &str {
        &self.path
    }
}

fn local_name(name: &str) -> &str {
    match name.rfind(':') {
        Some(i) => &name[i + 1..],
        None => name,
    }
}

/// 解析 XML 文档，返回一个虚拟根节点（`children` 为顶层元素）。
pub fn parse(src: &str) -> Node {
    let mut p = Parser {
        b: src.as_bytes(),
        s: src,
        i: 0,
        stack: vec![Node::default()],
    };
    p.run();
    p.finish()
}

struct Parser<'a> {
    s: &'a str,
    b: &'a [u8],
    i: usize,
    stack: Vec<Node>,
}

impl<'a> Parser<'a> {
    fn run(&mut self) {
        while self.i < self.b.len() {
            if self.b[self.i] == b'<' {
                if self.b[self.i..].starts_with(b"<!--") {
                    self.skip_until("-->");
                } else if self.b[self.i..].starts_with(b"<![CDATA[") {
                    self.i += 9;
                    let end = self.find_from("]]>").unwrap_or(self.b.len());
                    let text = self.s[self.i..end].to_string();
                    self.push_text(&text);
                    self.i = (end + 3).min(self.b.len());
                } else if self.b[self.i..].starts_with(b"<!") {
                    self.skip_until(">");
                } else if self.b[self.i..].starts_with(b"<?") {
                    self.skip_until("?>");
                } else if self.b[self.i..].starts_with(b"</") {
                    self.read_end_tag();
                } else {
                    self.read_start_tag();
                }
            } else {
                let end = self.find_from("<").unwrap_or(self.b.len());
                let raw = self.s[self.i..end].to_string();
                let text = unescape(&raw);
                self.push_text(&text);
                self.i = end;
            }
        }
    }

    /// 收尾：把栈里未闭合的元素依次挂到父节点上。
    fn finish(&mut self) -> Node {
        while self.stack.len() > 1 {
            let node = match self.stack.pop() {
                Some(n) => n,
                None => break,
            };
            self.attach(node);
        }
        self.stack.pop().unwrap_or_default()
    }

    fn attach(&mut self, node: Node) {
        if let Some(parent) = self.stack.last_mut() {
            let idx = parent.children.len();
            parent.children.push(node);
            parent.seq.push(SeqItem::Elem(idx));
        }
    }

    fn push_text(&mut self, text: &str) {
        if let Some(top) = self.stack.last_mut() {
            top.text.push_str(text);
            top.seq.push(SeqItem::Text(text.to_string()));
        }
    }

    fn find_from(&self, needle: &str) -> Option<usize> {
        let from = self.i.min(self.b.len());
        self.s.get(from..)?.find(needle).map(|p| from + p)
    }

    fn skip_until(&mut self, needle: &str) {
        match self.find_from(needle) {
            Some(p) => self.i = p + needle.len(),
            None => self.i = self.b.len(),
        }
    }

    fn read_end_tag(&mut self) {
        self.i += 2;
        let start = self.i;
        while self.i < self.b.len() && !is_name_end(self.b[self.i]) {
            self.i += 1;
        }
        let name = self.s[start..self.i].to_string();
        self.skip_until(">");
        // 从栈顶向下找同名元素，弹到它为止（容错）
        let pos = self
            .stack
            .iter()
            .rposition(|n| n.name.eq_ignore_ascii_case(&name));
        match pos {
            Some(0) | None => {}
            Some(p) => {
                while self.stack.len() > p {
                    let node = match self.stack.pop() {
                        Some(n) => n,
                        None => break,
                    };
                    self.attach(node);
                }
            }
        }
    }

    fn read_start_tag(&mut self) {
        self.i += 1; // 跳过 '<'
        let start = self.i;
        while self.i < self.b.len() && !is_name_end(self.b[self.i]) {
            self.i += 1;
        }
        let name = self.s[start..self.i].to_string();
        let mut attrs: Vec<(String, String)> = Vec::new();
        let mut self_closing = false;

        loop {
            self.skip_ws();
            if self.i >= self.b.len() {
                break;
            }
            match self.b[self.i] {
                b'>' => {
                    self.i += 1;
                    break;
                }
                b'/' => {
                    self.i += 1;
                    if self.i < self.b.len() && self.b[self.i] == b'>' {
                        self.i += 1;
                        self_closing = true;
                        break;
                    }
                }
                _ => {
                    let name_start = self.i;
                    while self.i < self.b.len() && !is_attr_end(self.b[self.i]) {
                        self.i += 1;
                    }
                    let attr_name = self.s[name_start..self.i].to_string();
                    self.skip_ws();
                    let mut value = String::new();
                    if self.i < self.b.len() && self.b[self.i] == b'=' {
                        self.i += 1;
                        self.skip_ws();
                        if self.i < self.b.len()
                            && (self.b[self.i] == b'"' || self.b[self.i] == b'\'')
                        {
                            let quote = self.b[self.i];
                            self.i += 1;
                            let vstart = self.i;
                            while self.i < self.b.len() && self.b[self.i] != quote {
                                self.i += 1;
                            }
                            value = unescape(&self.s[vstart..self.i]);
                            if self.i < self.b.len() {
                                self.i += 1;
                            }
                        } else {
                            let vstart = self.i;
                            while self.i < self.b.len()
                                && !self.b[self.i].is_ascii_whitespace()
                                && self.b[self.i] != b'>'
                            {
                                self.i += 1;
                            }
                            value = unescape(&self.s[vstart..self.i]);
                        }
                    }
                    if !attr_name.is_empty() {
                        attrs.push((attr_name, value));
                    }
                }
            }
        }

        if name.is_empty() {
            return;
        }
        let parent_path = self
            .stack
            .last()
            .map(|n| n.path.clone())
            .unwrap_or_default();
        let node = Node::new(name.clone(), attrs, &parent_path);

        if self_closing {
            self.attach(node);
            return;
        }
        if matches!(local_name(&name), "script" | "style") {
            // script / style 内容按原样整段跳过解析（里面不是标记语言），
            // 但 `<style>` 的文本要留下来：fixed-layout 电子书把真正的版式
            // （`#TextContainer{transform:scale(...)}`）写在页面内嵌样式表里，
            // 丢了这段 CSS 就无法还原图文位置。script 直接丢弃。
            let local = local_name(&name).to_lowercase();
            let keep = local == "style";
            let needle = format!("</{}", local);
            let from = self.i.min(self.b.len());
            let mut node = node;
            let (text, advance) = match find_ci(&self.b[from..], needle.as_bytes()) {
                Some(p) => (
                    if keep {
                        String::from_utf8_lossy(&self.b[from..from + p]).to_string()
                    } else {
                        String::new()
                    },
                    from + p,
                ),
                None => (
                    if keep {
                        String::from_utf8_lossy(&self.b[from..]).to_string()
                    } else {
                        String::new()
                    },
                    self.b.len(),
                ),
            };
            if !text.is_empty() {
                node.text.push_str(&text);
                node.seq.push(SeqItem::Text(text));
            }
            self.i = advance;
            self.attach(node);
            self.skip_until(">");
            return;
        }
        self.stack.push(node);
    }

    fn skip_ws(&mut self) {
        while self.i < self.b.len() && self.b[self.i].is_ascii_whitespace() {
            self.i += 1;
        }
    }
}

/// 大小写不敏感地在字节串里查找 ASCII 子串（用于定位 `</style>` 之类的结束标签）。
fn find_ci(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    (0..=hay.len() - needle.len()).find(|&i| {
        hay[i..i + needle.len()]
            .iter()
            .zip(needle)
            .all(|(a, b)| a.to_ascii_lowercase() == *b)
    })
}

fn is_name_end(b: u8) -> bool {
    b.is_ascii_whitespace() || b == b'>' || b == b'/'
}

fn is_attr_end(b: u8) -> bool {
    b.is_ascii_whitespace() || b == b'=' || b == b'>' || b == b'/'
}

/// 实体解码（含数字实体，未知实体原样保留）。
pub fn unescape(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        let after = &rest[pos..];
        match after.find(';') {
            Some(semi) if semi <= 10 => {
                let entity = &after[1..semi];
                if let Some(ch) = decode_entity(entity) {
                    out.push(ch);
                    rest = &after[semi + 1..];
                } else {
                    out.push('&');
                    rest = &after[1..];
                }
            }
            _ => {
                out.push('&');
                rest = &after[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn decode_entity(e: &str) -> Option<char> {
    if let Some(num) = e.strip_prefix("#x").or_else(|| e.strip_prefix("#X")) {
        return u32::from_str_radix(num, 16).ok().and_then(char::from_u32);
    }
    if let Some(num) = e.strip_prefix('#') {
        return num.parse::<u32>().ok().and_then(char::from_u32);
    }
    Some(match e {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => '\u{00A0}',
        "hellip" => '…',
        "mdash" => '—',
        "ndash" => '–',
        "lsquo" => '‘',
        "rsquo" => '’',
        "ldquo" => '“',
        "rdquo" => '”',
        "middot" => '·',
        "copy" => '©',
        "reg" => '®',
        "trade" => '™',
        "deg" => '°',
        "times" => '×',
        "divide" => '÷',
        "bull" => '•',
        "emsp" => ' ',
        "ensp" => ' ',
        "thinsp" => ' ',
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_tree() {
        let doc = parse(
            r#"<?xml version="1.0"?><html xmlns="http://www.w3.org/1999/xhtml"><body><div class="a"><p>Hello <b>world</b>!</p></div></body></html>"#,
        );
        let p = doc.find("p").expect("p 应存在");
        assert_eq!(p.deep_text(), "Hello world!");
        assert_eq!(p.path(), "html/body/div/p");
        let div = doc.find("div").expect("div 应存在");
        assert_eq!(div.attr("class"), Some("a"));
    }

    #[test]
    fn keeps_order() {
        let doc = parse("<p>a<b>B</b>c</p>");
        let p = doc.find("p").expect("p");
        assert_eq!(p.deep_text(), "aBc");
    }

    #[test]
    fn entities_and_cdata() {
        let doc = parse("<r><t>A &amp; B &#20013;<![CDATA[<raw>]]></t></r>");
        let t = doc.find("t").expect("t");
        assert_eq!(t.deep_text(), "A & B 中<raw>");
    }

    #[test]
    fn tolerant_on_mismatch() {
        let doc = parse("<r><a><b>x</a></r>");
        assert!(doc.find("b").is_some() || doc.find("a").is_some());
    }
}
