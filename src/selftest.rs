//! 无窗口自检（`epubrust --selftest <file.epub>`）。
//! 目的：在没有 GPU / 交互的情况下，用真实 EPUB 跑通「解析 → 章节转换 → 单双栏分页 →
//! 五套主题排版 → 翻页定位 → 配置持久化 → 损坏文件容错」全链路，并把结果写入
//! `%TEMP%\epubrust_selftest.txt`（也可用环境变量 EPUBRUST_SELFTEST_OUT 指定），
//! 便于自动化验证与回归。返回 0 表示全部通过。
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use eframe::egui;

use crate::epub::Epub;
use crate::css;
use crate::html;
use crate::pagination::{self, Doc, TextStyle};
use crate::settings::Settings;
use crate::{fonts, theme, util};

struct Report {
    out: String,
    fails: usize,
}

impl Report {
    fn new() -> Self {
        Self {
            out: String::new(),
            fails: 0,
        }
    }

    fn line(&mut self, s: impl AsRef<str>) {
        self.out.push_str(s.as_ref());
        self.out.push_str("\r\n");
    }

    fn check(&mut self, name: &str, cond: bool, detail: impl AsRef<str>) {
        if cond {
            self.line(format!("[PASS] {name} — {}", detail.as_ref()));
        } else {
            self.fails += 1;
            self.line(format!("[FAIL] {name} — {}", detail.as_ref()));
        }
    }
}

fn style(cols: usize) -> TextStyle {
    TextStyle {
        font_size: 19.0,
        line_spacing: 1.55,
        margin: 44.0,
        column_gap: 46.0,
        columns: cols,
    }
}

fn build(ctx: &egui::Context, ch: &html::Chapter, cols: usize) -> Doc {
    let colors = theme::by_index(0).colors();
    let st = style(cols);
    pagination::build_doc(ctx, ch, &st, 520.0, 660.0, &colors, &|_| None)
}

pub fn run(path: &Path) -> i32 {
    let mut r = Report::new();
    let t_all = Instant::now();
    r.line("EPUBRust 自检报告");
    r.line(format!("目标文件: {}", path.display()));
    r.line(format!("时间: {}", util::format_time(util::now_secs())));
    r.line("");

    // ---------- 1. 解析 EPUB ----------
    let t = Instant::now();
    let mut epub = match Epub::open(path) {
        Ok(e) => e,
        Err(e) => {
            r.line(format!("[FAIL] 打开 EPUB 失败: {e}"));
            return finish(r);
        }
    };
    let open_ms = t.elapsed().as_secs_f64() * 1000.0;
    r.check(
        "EPUB 容器解析",
        !epub.spine.is_empty(),
        format!(
            "{:.1} ms，spine {} 章，manifest {} 项",
            open_ms,
            epub.spine.len(),
            epub.manifest.len()
        ),
    );
    r.line(format!(
        "  书名: {} / 作者: {} / 语言: {}",
        epub.title, epub.author, epub.language
    ));
    r.line(format!(
        "  封面: {}，TOC 顶层条目: {}",
        match &epub.cover {
            Some(b) => format!("有（{} 字节）", b.len()),
            None => "无".to_string(),
        },
        epub.toc.len()
    ));
    let mut toc_n = 0usize;
    for e in &epub.toc {
        e.walk(&mut |_| toc_n += 1);
    }
    r.check(
        "目录（nav.xhtml / toc.ncx）",
        toc_n > 0,
        format!("共 {toc_n} 条"),
    );

    // ---------- 2. 字体 ----------
    let ctx = egui::Context::default();
    let report = fonts::install(&ctx);
    // 用实际排版验证中文 glyph 能测到宽度（字体缺失时中文会被判定为不可用，宽度异常）
    let body_loaded = report.body.is_some();
    let mut font_detail = report.summary();
    if body_loaded {
        let galley = ctx.fonts_mut(|f| {
            f.layout_job(egui::text::LayoutJob::simple_singleline(
                "中文字体基线测试 ABC 123".to_owned(),
                egui::FontId::proportional(18.0),
                egui::Color32::WHITE,
            ))
        });
        let w = galley.size().x;
        font_detail = format!("{font_detail}；中文宽度 {w:.1}px");
    }
    r.check("中文字体加载", body_loaded, font_detail);

    // ---------- 3. 章节解析与分页 ----------
    let count = epub.spine.len().min(4);
    let mut total_blocks = 0usize;
    let mut single_pages = 0usize;
    let mut double_pages = 0usize;
    let mut parse_ms = 0.0f64;
    let mut page_ms = 0.0f64;
    let mut longest = (0usize, 0usize);
    // 绘制口径越界统计：按「绘制层实际使用的裁剪下沿」复核，
    // 而不是只看 Seg 区间是否重叠（Seg 不重叠但整块 galley 被画出来时仍会叠印）。
    let mut draw_over = 0usize;
    let mut draw_bad: Vec<String> = Vec::new();
    let mut draw_checked = 0usize;
    // 旧版绘制口径：整块 galley 直接落墨（不按行裁剪）。统计「若沿用旧口径会多画出
    // 多少行文字」，用数据说明叠印确实存在，而不是只靠结论自证。
    let mut spill_segs = 0usize;
    let mut spill_rows = 0usize;
    // 卡片敞口统计：盒段在页边界处该补的横线是否补得上（末页底边缺失同源）。
    let mut box_open = 0usize;
    let mut box_open_sample: Vec<String> = Vec::new();
    // 默认样式模式下的样式引擎与解析参数（与阅读器首启一致）
    let style_cfg = css::StyleConfig::default();
    let engine = css::Engine::build(&style_cfg, &[], None);
    let popts = html::ParseOpts::default();
    for idx in 0..count {
        let href = epub.spine[idx].clone();
        let Some(bytes) = epub.read_file(&href) else {
            r.check(
                &format!("章节 {idx} 读取"),
                false,
                format!("无法读取 {href}"),
            );
            continue;
        };
        let text = util::decode_text(&bytes);
        let base = util::parent_dir(&href);
        let title = epub.chapter_title(idx);
        let t = Instant::now();
        let ch = html::parse_chapter(&text, &base, &title, &engine, &popts);
        parse_ms += t.elapsed().as_secs_f64() * 1000.0;
        total_blocks += ch.blocks.len();

        let t = Instant::now();
        let d1 = build(&ctx, &ch, 1);
        let d2 = build(&ctx, &ch, 2);
        page_ms += t.elapsed().as_secs_f64() * 1000.0;
        single_pages += d1.pages.len();
        double_pages += d2.pages.len();
        if d2.pages.len() > longest.1 {
            longest = (idx, d2.pages.len());
        }
        // 绘制口径复核：每一段文字绘制时会被裁到「本段最后一个完整行」，
        // 若该裁剪下沿越过下一段顶部，屏幕上就是两行文字叠印。
        for w in d1.segs.windows(2) {
            let pagination::SegKind::Text { galley, .. } = &w[0].kind else {
                continue;
            };
            draw_checked += 1;
            let mut spill = 0usize;
            for pr in galley.rows.iter() {
                if pr.pos.y + pr.row.size.y > w[0].height + 0.75 {
                    spill += 1;
                }
            }
            if spill > 0 {
                spill_segs += 1;
                spill_rows += spill;
            }
            let clip_h = pagination::seg_row_bottom(galley, w[0].height);
            let over = (w[0].y + clip_h) - w[1].y;
            if over > 0.75 {
                draw_over += 1;
                if draw_bad.len() < 8 {
                    draw_bad.push(format!(
                        "ch{idx} s(块{} y={:.1}) 绘制下沿越界 {:.2}px（裁剪高 {:.1} / 段高 {:.1}）",
                        w[0].block, w[0].y, over, clip_h, w[0].height
                    ));
                }
            }
        }
        // 卡片敞口：盒子被页边界切开时，每段的上下横线必须补得上。
        // 判定口径与绘制层 `app::paint_deco_box` 完全一致（含放宽后的贴页底容差），
        // 否则「末页卡片底边被页边界截掉」这类缺失会在自检里查不出来。
        let col_h = d1.pages.first().map(|p| p.y1 - p.y0).unwrap_or(0.0);
        for br in &d1.boxes {
            let pt = br.page as f32 * col_h;
            let pb = pt + col_h;
            let tw = br.facts.b_top.map(|e| e.width.clamp(0.4, 6.0)).unwrap_or(1.0);
            let bw = br
                .facts
                .b_bottom
                .map(|e| e.width.clamp(0.4, 6.0))
                .unwrap_or(1.0);
            let at_top = (br.rect.top() - pt).abs() <= 0.75;
            let at_bot = (pb - br.rect.bottom()).abs() <= (bw * 0.5 + 1.5).max(2.0);
            let open_top = br.facts.b_top.is_some() && !(br.first || at_top);
            let open_bot = br.facts.b_bottom.is_some() && !(br.last || at_bot);
            if open_top || open_bot {
                box_open += 1;
                if box_open_sample.len() < 8 {
                    box_open_sample.push(format!(
                        "ch{idx} p{} top={:.1} bot={:.1} 页底={:.1} first={} last={} 缺{}",
                        br.page,
                        br.rect.top(),
                        br.rect.bottom(),
                        pb,
                        br.first,
                        br.last,
                        if open_top { "上边" } else { "下边" }
                    ));
                }
            }
            let _ = tw;
        }
        r.line(format!(
            "  章节 {idx}「{}」块 {} / 单栏 {} 页 / 双栏 {} 页",
            title,
            ch.blocks.len(),
            d1.pages.len(),
            d2.pages.len()
        ));
        if idx == 0 {
            r.check(
                "章节 XHTML 转排版块",
                !ch.blocks.is_empty(),
                format!("{} 个块（含标题/段落/列表/图片）", ch.blocks.len()),
            );
            r.check(
                "分页结果非空",
                !d1.pages.is_empty() && !d2.pages.is_empty(),
                format!("单栏 {} 页，双栏 {} 页", d1.pages.len(), d2.pages.len()),
            );
            // 单栏与双栏都按列高切分，双栏每页容纳内容体积应接近单栏的两倍
            let segs1 = d1.segs.len();
            let segs2 = d2.segs.len();
            r.check(
                "双栏按列重排",
                segs2 >= segs1,
                format!("单栏 {segs1} 片段 / 双栏 {segs2} 片段"),
            );
            // 上 -> 下 -> 上 往返一致
            let blocks = ch.blocks.len();
            let mut roundtrip_ok = true;
            for b in 0..blocks {
                let p = d2.page_of_block(b);
                if p >= d2.pages.len() {
                    roundtrip_ok = false;
                }
            }
            r.check(
                "段落↔页码映射",
                roundtrip_ok,
                format!("{blocks} 个段落映射均在 0..{} 内", d2.pages.len()),
            );
            let last_block = d2.block_at_page(d2.pages.len() - 1);
            r.check(
                "末页段落定位",
                last_block < blocks.max(1),
                format!("末页起始段落 {last_block}"),
            );
        }
    }
    r.check(
        "章节解析与分页性能",
        parse_ms + page_ms < 4000.0,
        format!(
            "共 {count} 章：解析 {:.1} ms，单双栏分页 {:.1} ms（共 {total_blocks} 块，单栏 {single_pages} 页 / 双栏 {double_pages} 页；最长章节 {} 双栏 {} 页）",
            parse_ms, page_ms, longest.0, longest.1
        ),
    );
    // 绘制口径：文字片段必须只绘出本段拥有的行。这一项与「Seg 区间不重叠」是两件事：
    // 旧实现每段都整块绘制完整 galley，Seg 区间本身不重叠（旧统计为 0），
    // 但屏幕上同一位置会叠出两份不同换行的文字。这里按绘制层真实的裁剪下沿复核。
    r.check(
        "文字片段绘制不越界（不叠印）",
        draw_over == 0 && draw_checked > 0,
        format!(
            "复核 {draw_checked} 个文字片段，裁剪下沿越过下一段顶部的有 {draw_over} 个；按旧版整块落墨口径会有 {spill_segs} 个片段多画出 {spill_rows} 行文字（即叠印来源）；样本 {:?}",
            draw_bad
        ),
    );
    r.check(
        "卡片跨页/末页边框闭合无敞口",
        box_open == 0,
        format!(
            "盒段敞口 {box_open} 处（缺上边或下边）；样本 {:?}",
            box_open_sample
        ),
    );

    // ---------- 4. 五套主题排版 ----------
    let href0 = epub.spine[0].clone();
    let text0 = epub
        .read_file(&href0)
        .map(|b| util::decode_text(&b))
        .unwrap_or_default();
    let ch0 = html::parse_chapter(
        &text0,
        &util::parent_dir(&href0),
        "第一章",
        &engine,
        &popts,
    );
    let mut theme_ok = true;
    let mut detail = String::new();
    for i in 0..theme::count() {
        let th = theme::by_index(i);
        let colors = th.colors();
        let st = style(2);
        let d = pagination::build_doc(&ctx, &ch0, &st, 520.0, 660.0, &colors, &|_| None);
        if d.pages.is_empty() {
            theme_ok = false;
        }
        detail.push_str(&format!("{}={}页", th.name, d.pages.len()));
    }
    r.check(
        &format!("{} 套主题排版", theme::count()),
        theme_ok && theme::count() >= 5,
        detail,
    );

    // ---------- 4.5 样式系统（CSS 引擎 / 四种模式 / 元素还原 / 样式微调） ----------
    let style_html = r##"<body>
  <p>普通段落</p>
  <p class="cls" id="pid" style="color:#ff8800">行内样式段落</p>
  <table><tr><th>表头</th><td>单元格</td></tr></table>
  <ul><li>无序项一</li><li>无序项二</li></ul>
  <ol><li>有序项一</li></ol>
  <blockquote>引用文字</blockquote>
  <hr/>
  <pre>代码块第一行\n代码块第二行</pre>
  <figure><img src="pic.png"/><figcaption>图注文字</figcaption></figure>
  <p><strong>粗体</strong><em>斜体</em><u>下划线</u><s>删除线</s><sub>下标</sub><sup>上标</sup><small>小字</small></p>
  <p><a href="https://example.com/a">外部链接</a><a href="#sec">内部锚点</a></p>
  <h2 id="sec">二级标题</h2>
</body>"##;
    let book_sheet = Arc::new(css::parse_sheet(
        "p { text-indent: 0em; text-align: left; color: #112233; }\nh2 { text-align: left; }",
    ));
    let book_sheets = [book_sheet];
    let cfg_mode = |mode: usize| {
        let mut c = css::StyleConfig::default();
        c.mode = mode;
        c
    };
    let eng_book = css::Engine::build(&cfg_mode(css::Mode::Book.index()), &book_sheets, None);
    let eng_std_book =
        css::Engine::build(&cfg_mode(css::Mode::StandardBook.index()), &book_sheets, None);
    let eng_html = css::Engine::build(&cfg_mode(css::Mode::StandardHtml.index()), &book_sheets, None);
    let mut cfg_custom = cfg_mode(css::Mode::Custom.index());
    cfg_custom.custom_css = "p { text-indent: 3em; color: #008000; }".to_string();
    let eng_custom = css::Engine::build(&cfg_custom, &[], None);
    let mut cfg_no_emb = cfg_mode(css::Mode::Book.index());
    cfg_no_emb.embedded_css = false;
    let eng_no_emb = css::Engine::build(&cfg_no_emb, &book_sheets, None);

    let parse_style = |eng: &css::Engine, opts: &html::ParseOpts| {
        html::parse_chapter(style_html, "OEBPS/Text", "样式样章", eng, opts)
    };
    let ch_book = parse_style(&eng_book, &popts);
    let ch_std_book = parse_style(&eng_std_book, &popts);
    let ch_html = parse_style(&eng_html, &popts);
    let ch_custom = parse_style(&eng_custom, &popts);
    let ch_no_emb = parse_style(&eng_no_emb, &popts);

    let run_of = |ch: &html::Chapter, t: &str| {
        ch.blocks
            .iter()
            .flat_map(|b| b.runs.iter())
            .find(|s| s.text.contains(t))
            .map(|s| s.style)
    };
    let para_of = |ch: &html::Chapter| {
        ch.blocks
            .iter()
            .find(|b| b.kind == html::BlockKind::Paragraph && b.plain_text().contains("普通段落"))
            .cloned()
    };
    let indent_of = |o: &Option<html::Block>| o.as_ref().map(|b| b.indent_em).unwrap_or(-1.0);

    // 块级元素覆盖
    let kinds = [
        ("表格行", html::BlockKind::TableRow),
        ("列表项", html::BlockKind::ListItem),
        ("引用", html::BlockKind::Quote),
        ("代码块", html::BlockKind::Pre),
        ("分隔线", html::BlockKind::Rule),
        ("图片", html::BlockKind::Image),
    ];
    let mut kind_ok = true;
    let mut kind_detail = String::new();
    for (name, k) in kinds {
        let n = ch_book.blocks.iter().filter(|b| b.kind == k).count();
        if n == 0 {
            kind_ok = false;
        }
        kind_detail.push_str(&format!("{name} {n} / "));
    }
    r.check(
        "块级元素还原（表格/列表/引用/代码/分隔线/图片）",
        kind_ok,
        kind_detail.trim_end_matches(" / "),
    );

    let cell_ok = ch_book.blocks.iter().any(|b| {
        b.kind == html::BlockKind::TableRow
            && b.plain_text().contains("表头")
            && b.plain_text().contains("单元格")
    });
    let cjk_cap_ok = ch_book
        .blocks
        .iter()
        .any(|b| b.plain_text().contains("图注文字"));
    let h2_ok = ch_book
        .blocks
        .iter()
        .any(|b| b.kind == html::BlockKind::Heading && b.level == 2);
    r.check(
        "表格单元格 / 图注 / 标题层级",
        cell_ok && cjk_cap_ok && h2_ok,
        format!("表格行={cell_ok} 图注={cjk_cap_ok} h2={h2_ok}"),
    );
    let markers = ch_book
        .blocks
        .iter()
        .filter(|b| b.kind == html::BlockKind::ListItem && b.marker.is_some())
        .count();
    r.check(
        "列表符号（ul/ol）",
        markers >= 3,
        format!("{markers} 个带符号列表项"),
    );
    let pre_ok = ch_book.blocks.iter().any(|b| {
        b.kind == html::BlockKind::Pre && b.plain_text().contains("代码块第二行")
    });
    r.check("代码块保留换行", pre_ok, format!("pre 块 {pre_ok}"));

    // 行内元素
    let bold = run_of(&ch_book, "粗体").map(|s| s.bold).unwrap_or(false);
    let italic = run_of(&ch_book, "斜体").map(|s| s.italic).unwrap_or(false);
    let underline = run_of(&ch_book, "下划线").map(|s| s.underline).unwrap_or(false);
    let strike = run_of(&ch_book, "删除线").map(|s| s.strike).unwrap_or(false);
    let sub = run_of(&ch_book, "下标").map(|s| s.valign == -1).unwrap_or(false);
    let sup = run_of(&ch_book, "上标").map(|s| s.valign == 1).unwrap_or(false);
    let small = run_of(&ch_book, "小字").map(|s| s.font_px < 16.0).unwrap_or(false);
    r.check(
        "行内元素还原（strong/em/u/s/sub/sup/small）",
        bold && italic && underline && strike && sub && sup && small,
        format!(
            "粗体={bold} 斜体={italic} 下划线={underline} 删除线={strike} 下标={sub} 上标={sup} 小字={small}"
        ),
    );

    // 链接与锚点
    let ext = ch_book.links.iter().any(|l| l.starts_with("http"));
    let link_run = ch_book
        .blocks
        .iter()
        .flat_map(|b| b.runs.iter())
        .any(|s| s.style.link != 0);
    let anchor = ch_book.anchor_block("sec");
    r.check(
        "链接（外链 + 内部锚点）",
        ext && link_run && anchor.is_some(),
        format!(
            "{} 条链接，锚点 sec -> {:?}",
            ch_book.links.len(),
            anchor
        ),
    );

    // 四种模式差异
    let ib = indent_of(&para_of(&ch_book));
    let isb = indent_of(&para_of(&ch_std_book));
    let ih = indent_of(&para_of(&ch_html));
    let ic = indent_of(&para_of(&ch_custom));
    let ie = indent_of(&para_of(&ch_no_emb));
    let justify_std = para_of(&ch_std_book)
        .map(|b| b.justify)
        .unwrap_or(false);
    let html_gap = para_of(&ch_html)
        .map(|b| b.margin_top_em)
        .unwrap_or(0.0);
    r.check(
        "四种样式模式差异",
        ib < 0.05
            && (isb - 2.0).abs() < 0.05
            && justify_std
            && ih < 0.05
            && html_gap > 0.5
            && (ic - 3.0).abs() < 0.05,
        format!(
            "原书 indent={ib:.2} / 标准书籍 indent={isb:.2} 两端对齐={justify_std} / 标准 HTML indent={ih:.2} 段距={html_gap:.2}em / 自定义 indent={ic:.2}"
        ),
    );
    r.check(
        "书内样式开关（embedded CSS）",
        (ie - 2.0).abs() < 0.05 && ib < 0.05,
        format!("开启=书内样式 indent={ib:.2}，关闭后回落标准书籍样式 indent={ie:.2}"),
    );

    // 颜色与内联样式覆盖
    let book_color = run_of(&ch_book, "普通段落").and_then(|s| s.color);
    let inline_color = run_of(&ch_book, "行内样式段落").and_then(|s| s.color);
    let custom_color = run_of(&ch_custom, "普通段落").and_then(|s| s.color);
    r.check(
        "书内 CSS 颜色生效",
        book_color.map(|c| c.r() == 0x11 && c.g() == 0x22).unwrap_or(false),
        format!("{book_color:?}"),
    );
    r.check(
        "内联 style 覆盖样式表",
        inline_color
            .map(|c| c.r() == 0xff && c.g() == 0x88)
            .unwrap_or(false),
        format!("{inline_color:?}"),
    );
    r.check(
        "自定义 CSS 生效",
        custom_color.map(|c| c.r() == 0x00 && c.g() == 0x80).unwrap_or(false),
        format!("{custom_color:?}"),
    );

    // CSS 层叠：tag < class < id，!important 覆盖高优先级
    let mk_elem = |tag: &str, class: Option<&str>, id: Option<&str>| css::Elem {
        tag: tag.to_string(),
        id: id.map(|s| s.to_string()),
        classes: class.map(|c| vec![c.to_string()]).unwrap_or_default(),
        ..Default::default()
    };
    let casc = Arc::new(css::parse_sheet(
        "p { color: #0000ff; } .cls { color: #00ff00; } #pid { color: #ff0000; }",
    ));
    let casc_imp = Arc::new(css::parse_sheet(
        "p { color: #0000ff; } #pid { color: #ff0000; } p { color: #ffff00 !important; }",
    ));
    let eng_casc = css::Engine::build(&cfg_mode(css::Mode::Book.index()), &[casc], None);
    let eng_imp = css::Engine::build(&cfg_mode(css::Mode::Book.index()), &[casc_imp], None);
    let base_style = css::Style::default();
    let c_tag = eng_casc
        .style_of(&mk_elem("p", None, None), &base_style)
        .color;
    let c_class = eng_casc
        .style_of(&mk_elem("p", Some("cls"), None), &base_style)
        .color;
    let c_id = eng_casc
        .style_of(&mk_elem("p", Some("cls"), Some("pid")), &base_style)
        .color;
    let c_imp = eng_imp
        .style_of(&mk_elem("p", Some("cls"), Some("pid")), &base_style)
        .color;
    let red = |c: Option<egui::Color32>| c.map(|c| c.r() == 0xff && c.g() == 0x00 && c.b() == 0x00).unwrap_or(false);
    let blue = |c: Option<egui::Color32>| c.map(|c| c.b() == 0xff && c.r() == 0x00).unwrap_or(false);
    let green = |c: Option<egui::Color32>| c.map(|c| c.g() == 0xff && c.r() == 0x00).unwrap_or(false);
    let yellow = |c: Option<egui::Color32>| c.map(|c| c.r() == 0xff && c.g() == 0xff && c.b() == 0x00).unwrap_or(false);
    r.check(
        "CSS 层叠优先级（tag < class < id）",
        blue(c_tag) && green(c_class) && red(c_id),
        format!("tag={c_tag:?} class={c_class:?} id={c_id:?}"),
    );
    r.check(
        "CSS !important 覆盖 id",
        yellow(c_imp),
        format!("{c_imp:?}"),
    );

    // 继承：父元素颜色/字号传给子元素
    let inh = Arc::new(css::parse_sheet(
        "body { color: #123456; font-size: 20px; }",
    ));
    let eng_inh = css::Engine::build(&cfg_mode(css::Mode::Book.index()), &[inh], None);
    let body_e = mk_elem("body", None, None);
    let p_e = mk_elem("p", None, None);
    let mut st_body = css::Style::default();
    eng_inh.apply(std::slice::from_ref(&body_e), &mut st_body);
    let mut st_p = css::Style::inherit(&st_body);
    eng_inh.apply(&[body_e, p_e], &mut st_p);
    r.check(
        "样式继承（颜色 / 字号）",
        st_p
            .color
            .map(|c| c.r() == 0x12 && c.b() == 0x56)
            .unwrap_or(false)
            && (st_p.font_px - 20.0).abs() < 0.01,
        format!("color={:?} font={:.1}px", st_p.color, st_p.font_px),
    );

    // 样式微调覆盖
    let mut tw = html::ParseOpts::default();
    tw.tweak.indent_em = 1.2;
    tw.tweak.align = css::ALIGN_CENTER;
    let ch_tw = parse_style(&eng_std_book, &tw);
    let p_tw = para_of(&ch_tw);
    let i_tw = indent_of(&p_tw);
    let a_tw = p_tw
        .as_ref()
        .map(|b| b.align == html::Align::Center)
        .unwrap_or(false);
    r.check(
        "样式微调覆盖（首行缩进 / 对齐）",
        (i_tw - 1.2).abs() < 0.05 && a_tw,
        format!("indent={i_tw:.2} 居中={a_tw}"),
    );

    // 畸形 CSS 容错
    let broken = css::parse_sheet("}}} @media @@@ { color:; p { font-size: } #a { color: ");
    r.check(
        "畸形 CSS 容错",
        true,
        format!("未 panic，解析出 {} 条规则", broken.len()),
    );

    // 四种模式实际排版（同一章节四种引擎 → 页数/块数）
    let mut mode_detail = String::new();
    let mut mode_ok = true;
    for (name, ch) in [
        ("原书样式", &ch_book),
        ("标准书籍样式", &ch_std_book),
        ("标准 HTML 样式", &ch_html),
        ("自定义 CSS", &ch_custom),
    ] {
        let d = build(&ctx, ch, 2);
        if d.pages.is_empty() || ch.blocks.is_empty() {
            mode_ok = false;
        }
        mode_detail.push_str(&format!("{name}={}页/{}块", d.pages.len(), ch.blocks.len()));
    }
    r.check("四种模式排版", mode_ok, mode_detail);

    // ---------- 4.6 真实书籍四模式渲染（书内 CSS 从 zip 读取 → 四种模式对比） ----------
    let raw_sheets = crate::bg::collect_css(&mut epub);
    let book_arcs: Vec<Arc<css::Sheet>> = raw_sheets
        .iter()
        .map(|(_, t)| Arc::new(css::parse_sheet(t)))
        .collect();
    let href_real = epub.spine[0].clone();
    let text_real = epub
        .read_file(&href_real)
        .map(|b| util::decode_text(&b))
        .unwrap_or_default();
    let style_raw = html::extract_style_text(&text_real);
    let chap_sheet = if style_raw.trim().is_empty() {
        None
    } else {
        Some(Arc::new(css::parse_sheet(&style_raw)))
    };
    let mut real_detail = String::new();
    let mut real_ok = true;
    let mut mode_indents: Vec<f32> = Vec::new();
    for m in css::Mode::all() {
        let mut c = css::StyleConfig::default();
        c.mode = m.index();
        let eng = css::Engine::build(&c, &book_arcs, chap_sheet.clone());
        let ch = html::parse_chapter(
            &text_real,
            &util::parent_dir(&href_real),
            &epub.chapter_title(0),
            &eng,
            &popts,
        );
        let d = build(&ctx, &ch, 1);
        if d.pages.is_empty() || ch.blocks.is_empty() {
            real_ok = false;
        }
        let first_p = ch
            .blocks
            .iter()
            .find(|b| b.kind == html::BlockKind::Paragraph)
            .map(|b| b.indent_em)
            .unwrap_or(-1.0);
        mode_indents.push(first_p);
        real_detail.push_str(&format!(
            "{}={}块/{}页/缩进{:.2} ",
            m.label(),
            ch.blocks.len(),
            d.pages.len(),
            first_p
        ));
    }
    // 原书样式与标准书籍样式应接近（书内有 p 缩进），标准 HTML 必然不同
    let distinct = mode_indents
        .iter()
        .fold(Vec::<f32>::new(), |mut acc, v| {
            if !acc.iter().any(|x| (x - v).abs() < 0.05) {
                acc.push(*v);
            }
            acc
        })
        .len();
    r.check(
        "真实书籍四种模式渲染",
        real_ok && distinct >= 2,
        real_detail.trim_end(),
    );
    r.check(
        "书内样式表读取（manifest CSS）",
        !raw_sheets.is_empty() || !style_raw.trim().is_empty(),
        format!(
            "{} 个样式表，章节 <style> {} 字符",
            raw_sheets.len(),
            style_raw.len()
        ),
    );

    // ---------- 5. 配置持久化（主题/字号/栏数/位置/最近列表） ----------
    let cfg_path = Settings::config_path();
    let backup = std::fs::read(&cfg_path).ok();
    let key = path.display().to_string();
    let mut s = Settings::default();
    s.theme = 4;
    s.columns = 2;
    s.font_size = 24.0;
    s.line_spacing = 1.8;
    s.touch_recent(&key, "自建样书");
    s.store_position(&key, 1, 5);
    let saved = s.save();
    let (loaded, warn) = Settings::load();
    r.check(
        "设置写入/读取",
        saved.is_ok() && warn.is_none(),
        match &saved {
            Ok(()) => format!("{}（主题 {} / 双栏 / 字号 {}）", cfg_path.display(), loaded.theme, loaded.font_size),
            Err(e) => format!("写入失败：{e}"),
        },
    );
    r.check(
        "主题与栏数持久化",
        loaded.theme == 4 && loaded.columns == 2 && (loaded.font_size - 24.0).abs() < 0.01,
        format!(
            "theme={} columns={} font={} spacing={}",
            loaded.theme, loaded.columns, loaded.font_size, loaded.line_spacing
        ),
    );
    r.check(
        "阅读位置记忆",
        loaded
            .position_of(&key)
            .map(|p| p.chapter == 1 && p.block == 5)
            .unwrap_or(false),
        format!("{:?}", loaded.position_of(&key)),
    );
    r.check(
        "最近打开列表",
        loaded.recent.first().map(|x| x.path == key).unwrap_or(false),
        format!("{} 条记录", loaded.recent.len()),
    );
    // 恢复原配置，避免影响用户真实设置
    match backup {
        Some(bytes) => {
            let _ = std::fs::write(&cfg_path, bytes);
        }
        None => {
            let _ = std::fs::remove_file(&cfg_path);
        }
    }

    // ---------- 6. 损坏文件容错 ----------
    let bad_dir = std::env::temp_dir();
    let bad = bad_dir.join("epubrust_selftest_bad.epub");
    let _ = std::fs::write(&bad, b"this is not a zip archive at all");
    match Epub::open(&bad) {
        Err(e) => r.check("损坏文件友好报错", true, format!("错误信息：{e}")),
        Ok(_) => r.check("损坏文件友好报错", false, "损坏文件竟然成功解析".to_string()),
    }
    let not_epub = bad_dir.join("epubrust_selftest_plain.txt");
    let _ = std::fs::write(&not_epub, "纯文本文件".as_bytes());
    match Epub::open(&not_epub) {
        Err(e) => r.check("非 EPUB 文件处理", true, format!("错误信息：{e}")),
        Ok(_) => r.check("非 EPUB 文件处理", false, "非 epub 被成功解析".to_string()),
    }
    let _ = std::fs::remove_file(&bad);
    let _ = std::fs::remove_file(&not_epub);

    // ---------- 7. 用户反馈缺陷回归（拖放 / 切书目录 / 标题裁切 / 双栏翻页 / KOReader 样式） ----------
    r.line("");
    r.line("--- 7. 用户反馈缺陷回归 ---");

    // 7.0 目录滚轮隔离：指针在目录窗口内时滚轮只滚目录，不带动正文翻页。
    //     逐帧绘制记录 toc_rect，handle_wheel 用 wheel_in_toc 判定拦截。
    let toc_rect = egui::Rect::from_min_max(
        egui::Pos2::new(20.0, 52.0),
        egui::Pos2::new(312.0, 572.0),
    );
    let inside = Some(egui::Pos2::new(160.0, 300.0));
    let body = Some(egui::Pos2::new(900.0, 400.0));
    let cases = [
        ("目录窗口内 → 滚轮被目录吃掉", inside, Some(toc_rect), true),
        ("正文区 → 滚轮正常翻页", body, Some(toc_rect), false),
        ("指针不在窗口 → 不拦截", None, Some(toc_rect), false),
        ("目录未打开 → 不拦截", body, None, false),
    ];
    let mut ok_all = true;
    let mut detail = String::new();
    for (name, p, t, want) in cases {
        let got = crate::app::wheel_in_toc(p, t);
        if got != want {
            ok_all = false;
            detail.push_str(&format!("{name} 期望 {want} 实得 {got}；"));
        }
    }
    if detail.is_empty() {
        detail = "4/4 组合均符合预期".to_string();
    }
    r.check("目录滚轮隔离：目录区滚动不带动正文翻页", ok_all, detail);

    // 7.0a 浮动面板滚轮隔离：指针在「快捷键与说明」等窗口内时，滚动只滚窗口内部的
    //      ScrollArea，书籍主界面不跟着翻页。判定同样抽成纯函数。
    let help_rect = egui::Rect::from_min_max(
        egui::Pos2::new(340.0, 90.0),
        egui::Pos2::new(770.0, 610.0),
    );
    let style_rect = egui::Rect::from_min_max(
        egui::Pos2::new(900.0, 120.0),
        egui::Pos2::new(1280.0, 640.0),
    );
    let panels = [help_rect, style_rect];
    let cases2 = [
        (
            "帮助窗口内 → 滚轮只滚窗口",
            Some(egui::Pos2::new(500.0, 300.0)),
            true,
        ),
        (
            "样式窗口内 → 滚轮只滚窗口",
            Some(egui::Pos2::new(1000.0, 400.0)),
            true,
        ),
        (
            "正文区 → 滚轮正常翻页",
            Some(egui::Pos2::new(200.0, 400.0)),
            false,
        ),
        ("无指针 → 不拦截", None, false),
    ];
    let mut ok_all2 = true;
    let mut detail2 = String::new();
    for (name, p, want) in cases2 {
        let got = crate::app::wheel_in_panels(p, &panels);
        if got != want {
            ok_all2 = false;
            detail2.push_str(&format!("{name} 期望 {want} 实得 {got}；"));
        }
    }
    if detail2.is_empty() {
        detail2 = format!(
            "4/4 组合均符合预期（覆盖 {} 个浮动窗口）",
            panels.len()
        );
    }
    r.check(
        "快捷键与说明窗口内滚动不带动书籍主界面",
        ok_all2,
        detail2,
    );

    // 7.0b 左上角菜单栏：鼠标靠近顶部才显示，离开即隐藏。
    //      热区 = TOP_BAR_H(34) + TOOLBAR_REVEAL_PAD(52) = 86px 高的横带。
    let bar = egui::Rect::from_min_max(
        egui::Pos2::new(8.0, 5.0),
        egui::Pos2::new(420.0, 36.0),
    );
    let cases3 = [
        ("指针在顶部热区 → 显示", Some(egui::Pos2::new(900.0, 40.0)), Some(bar), true),
        ("指针停在菜单栏上 → 显示（不闪）", Some(egui::Pos2::new(100.0, 20.0)), Some(bar), true),
        ("指针在正文区 → 隐藏", Some(egui::Pos2::new(900.0, 500.0)), Some(bar), false),
        ("指针在热区外偏下 → 隐藏", Some(egui::Pos2::new(900.0, 120.0)), Some(bar), false),
    ];
    let mut ok_all3 = true;
    let mut detail3 = String::new();
    for (name, p, rect, want) in cases3 {
        let got = crate::app::toolbar_visible(true, false, true, p, rect, false);
        if got != want {
            ok_all3 = false;
            detail3.push_str(&format!("{name} 期望 {want} 实得 {got}；"));
        }
    }
    // 无书 / 沉浸模式 / 面板打开 三种覆盖情形
    for (name, has_book, immersive, panel, want) in [
        ("未打开书 → 隐藏", false, false, false, false),
        ("沉浸模式 → 隐藏", true, true, false, false),
        ("帮助面板打开 → 显示", true, false, true, true),
    ] {
        let got = crate::app::toolbar_visible(has_book, immersive, true, None, None, panel);
        if got != want {
            ok_all3 = false;
            detail3.push_str(&format!("{name} 期望 {want} 实得 {got}；"));
        }
    }
    if detail3.is_empty() {
        detail3 = "7/7 组合均符合预期（热区高度 86px）".to_string();
    }
    r.check("左上角菜单栏鼠标靠近才显示", ok_all3, detail3);

    // 7.0c 图片纹理淘汰：正在显示的图片不能被优先淘汰。
    //      这是「小图片抖动 / 有的地方出现有的地方不出现」循环的根因：
    //      淘汰 → 补图 → 再淘汰，画面在灰块与原图之间来回跳。
    let cand = [(3u64, false), (1u64, true), (2u64, true)];
    let v1 = crate::app::evict_victim(&cand);
    // 全部被保护时退回纯 LRU
    let cand_pin = [(5u64, true), (2u64, true)];
    let v2 = crate::app::evict_victim(&cand_pin);
    let empty: [(u64, bool); 0] = [];
    let v3 = crate::app::evict_victim(&empty);
    r.check(
        "图片纹理淘汰：正在显示的图片优先保留（消除小图抖动）",
        v1 == Some(0) && v2 == Some(1) && v3.is_none(),
        format!(
            "混合候选淘汰下标={v1:?}（期望 0，即唯一未被保护的项）；全保护时退化为 LRU={v2:?}（期望 1）；空缓存={v3:?}（期望 None）"
        ),
    );

    // 7.0d 淘汰策略：正在显示的图**一张都不能动**，且同一状态下淘汰结果唯一。
    //      旧实现把整章图片都算「显示中」，淘汰只能退回纯 LRU；而整章图片的
    //      `used` 又被写成同一个时钟值，LRU 就退化成 HashMap 迭代顺序，
    //      同一页里这一帧丢这张、下一帧丢那张，屏幕上的图持续闪进闪出。
    //      修复后：只淘汰未钉住的图，全被钉住时返回 None（宁可短暂超额也不淘汰），
    //      且同一时刻按路径字典序定序，结果可重复。
    let keyed = [
        ("c.png".to_string(), 9u64, false),
        ("a.png".to_string(), 2u64, false),
        ("b.png".to_string(), 2u64, true),
    ];
    let kv = crate::app::evict_victim_keyed(&keyed);
    let all_pinned = [
        ("x.png".to_string(), 1u64, true),
        ("y.png".to_string(), 5u64, true),
    ];
    let kv_pin = crate::app::evict_victim_keyed(&all_pinned);
    let oldest = crate::app::evict_oldest_keyed(&all_pinned);
    r.check(
        "图片淘汰策略：只淘汰未在显示的图，全在显示时不淘汰（彻底断开闪图循环）",
        kv.as_deref() == Some("a.png") && kv_pin.is_none() && oldest.as_deref() == Some("x.png"),
        format!(
            "混合候选淘汰={kv:?}（期望 a.png：未保护且最久未用，同值时按路径定序）；全保护={kv_pin:?}（期望 None，不淘汰）；双倍预算兜底={oldest:?}（期望 x.png）"
        ),
    );

    // 7.1 拖放打开：frame() 里 handle_dropped 唯一的分支入口是 pick_epub_from_drop，
    //     这里注入资源管理器拖放实际会给出的各种路径形态，验证整条判定链路能选中 EPUB。
    let own = path.to_path_buf();
    let d_direct = crate::app::pick_book_from_drop(&[own.clone()]);
    r.check(
        "拖放打开：.epub 直接拖入被接受（handle_dropped → open_path）",
        matches!(&d_direct, Ok(p) if p == &own),
        match &d_direct {
            Ok(p) => format!("→ {}", p.display()),
            Err(e) => format!("被拒绝：{e}"),
        },
    );
    let d_quoted = crate::app::pick_book_from_drop(&[std::path::PathBuf::from(format!(
        "\"{}\"",
        own.display()
    ))]);
    r.check(
        "拖放打开：带引号路径可归一化",
        matches!(&d_quoted, Ok(p) if p == &own),
        format!("{:?}", d_quoted.as_ref().map(|p| p.display().to_string())),
    );
    let d_multi = crate::app::pick_book_from_drop(&[
        std::env::temp_dir().join("epubrust_selftest_absent.epub"),
        own.clone(),
    ]);
    r.check(
        "拖放打开：多文件里挑出可用 epub",
        matches!(&d_multi, Ok(p) if p == &own),
        format!("{:?}", d_multi.as_ref().map(|p| p.display().to_string())),
    );
    let d_bad = crate::app::pick_book_from_drop(&[std::env::temp_dir()
        .join("epubrust_selftest_not_epub.txt")]);
    r.check(
        "拖放打开：非 epub 给出可诊断提示（含 Ctrl+O / UIPI 说明）",
        match &d_bad {
            Err(e) => e.contains("Ctrl+O") && e.contains("epub"),
            Ok(_) => false,
        },
        match &d_bad {
            Err(e) => e.clone(),
            Ok(p) => format!("竟然接受了 {}", p.display()),
        },
    );
    match own.parent() {
        Some(dir) => {
            let d_dir = crate::app::pick_book_from_drop(&[dir.to_path_buf()]);
            r.check(
                "拖放打开：拖入文件夹可递归找到 epub",
                d_dir.is_ok(),
                match &d_dir {
                    Ok(p) => p.display().to_string(),
                    Err(e) => e.clone(),
                },
            );
        }
        None => r.line("[SKIP] 拖放打开：拖入文件夹可递归找到 epub — 目标文件没有父目录"),
    }

    // 7.2 切书后目录跟随：走真实后台线程，复现「开 A → 提交排版（旧实现会让 A 的打开结果过期）→ 开 B」的时序。
    //     旧实现打开/排版共用一个 seq，B 的打开结果会被 pump 判为过期丢弃，book 仍是 A，目录自然停在上一本。
    let sibling = own.parent().and_then(|dir| {
        let mut v: Vec<std::path::PathBuf> = std::fs::read_dir(dir)
            .ok()?
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p != &own
                    && p.extension()
                        .map(|e| e.eq_ignore_ascii_case("epub"))
                        .unwrap_or(false)
            })
            .collect();
        v.sort();
        v.into_iter().next()
    });
    match sibling {
        None => r.line("[SKIP] 切书后目录跟随 — 同目录下没有第二本 epub，无法模拟切书"),
        Some(second) => {
            let worker = crate::bg::Worker::spawn(&ctx);
            let seq_a = worker.mark_open();
            worker.send(crate::bg::Job::Open {
                seq: seq_a,
                path: own.clone(),
            });
            // 旧 bug 触发点：UI 接着提交排版任务，共用序号会顺手把 A 的打开结果判为过期
            let _ = worker.mark_layout();
            let seq_b = worker.mark_open();
            worker.send(crate::bg::Job::Open {
                seq: seq_b,
                path: second.clone(),
            });
            let mut got_a: Option<Box<Result<crate::bg::BookMeta, String>>> = None;
            let mut got_b: Option<Box<Result<crate::bg::BookMeta, String>>> = None;
            let deadline = Instant::now() + std::time::Duration::from_secs(30);
            while Instant::now() < deadline && (got_a.is_none() || got_b.is_none()) {
                while let Some(res) = worker.try_recv() {
                    if let crate::bg::Res::Opened { seq, meta } = res {
                        if seq == seq_a {
                            got_a = Some(meta);
                        } else if seq == seq_b {
                            got_b = Some(meta);
                        }
                    }
                }
                if got_a.is_some() && got_b.is_some() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
            let stale_dropped = !crate::bg::accept_open(seq_a, seq_b);
            let newest_kept = crate::bg::accept_open(seq_b, seq_b);
            r.check(
                "切书后目录跟随：旧打开结果作废、最新打开被采纳",
                stale_dropped && newest_kept && got_b.is_some(),
                format!(
                    "accept(A)={stale_dropped} accept(B)={newest_kept} 收到A={} 收到B={}",
                    got_a.is_some(),
                    got_b.is_some()
                ),
            );
            let titles_of = |p: &Path| -> Vec<String> {
                match Epub::open(p) {
                    Ok(e) => crate::bg::flatten_toc(&e)
                        .into_iter()
                        .map(|t| t.title)
                        .collect(),
                    Err(_) => Vec::new(),
                }
            };
            let want_a = titles_of(&own);
            let want_b = titles_of(&second);
            let toc_b: Vec<String> = match &got_b {
                Some(m) => match m.as_ref() {
                    Ok(meta) => meta.flat_toc.iter().map(|t| t.title.clone()).collect(),
                    Err(e) => {
                        r.line(format!("  （第二本打开失败：{e}）"));
                        Vec::new()
                    }
                },
                None => Vec::new(),
            };
            if want_a == want_b {
                r.line("[SKIP] 切书后目录跟随：两本样书目录内容相同，无法区分归属");
            } else {
                r.check(
                    "切书后目录跟随：当前目录属于第二本书",
                    !toc_b.is_empty() && toc_b == want_b && toc_b != want_a,
                    format!(
                        "第二本目录 {} 条 / 第一本目录 {} 条，当前目录首条：{}",
                        want_b.len(),
                        want_a.len(),
                        toc_b.first().cloned().unwrap_or_else(|| "（空）".to_string())
                    ),
                );
            }
        }
    }

    // 7.3 标题缺半个字：分段高度必须覆盖字形真实外框（大字号标题、含括号/上下标的行会超出行高），
    //     否则多栏与页边界裁切会切掉半行字。
    let big_html = r##"<body>
  <h1>第十二章 这是一个很长很长的大字号章节标题（含括号与标点）</h1>
  <h2>2.1 小节标题甲</h2>
  <p>正文段落用于撑开版面，重复文字以便观察行高与裁切是否一致。</p>
  <p><sup>上标字</sup><sub>下标字</sub>与正文混排的段落。</p>
</body>"##;
    let mut cfg_big = css::StyleConfig::default();
    cfg_big.mode = css::Mode::Book.index();
    let eng_big = css::Engine::build(&cfg_big, &[], None);
    let mut opts_big = html::ParseOpts::default();
    opts_big.base_px = css::BASE_PX * 2.0; // 放大两倍模拟用户调大字号
    let ch_big = html::parse_chapter(big_html, "OEBPS/Text", "大字号样章", &eng_big, &opts_big);
    let doc_big = build(&ctx, &ch_big, 1);

    // 7.3a 根因级：分页累计用的行高必须覆盖字形真实外框。
    //      旧实现只用 `row.size.y`，大字号标题 / 带括号与上下标的行外框更高，
    //      累计高度偏小 → 页边界判定放行、绘制时最后一行下缘被裁 → 标题缺半个字。
    let mut row_bad: Vec<String> = Vec::new();
    let mut row_n = 0usize;
    for seg in &doc_big.segs {
        if let pagination::SegKind::Text { galley, .. } = &seg.kind {
            for (i, row) in galley.rows.iter().enumerate() {
                row_n += 1;
                let h = pagination::row_height(row);
                let need = row.rect().height().max(row.row.size.y);
                if h + 0.01 < need {
                    row_bad.push(format!(
                        "块{} 第{}行: 行高 {:.1} < 外框 {:.1}",
                        seg.block, i, h, need
                    ));
                }
            }
        }
    }
    r.check(
        "大字号标题不被裁切：分页行高覆盖字形外框",
        row_bad.is_empty() && row_n > 0,
        if row_bad.is_empty() {
            format!("{row_n} 行全部覆盖（含 h1/h2/上下标/括号）")
        } else {
            row_bad.join("；")
        },
    );

    // 7.3b 端到端：单页内完整显示的文本片段，分段高度必须不小于其字形外框。
    //      跨页段落只容纳了部分行，故仅统计「该块只有一个片段」的情况。
    let mut seg_total: std::collections::HashMap<usize, usize> = std::collections::HashMap::new();
    for seg in &doc_big.segs {
        if matches!(&seg.kind, pagination::SegKind::Text { .. }) {
            *seg_total.entry(seg.block).or_insert(0) += 1;
        }
    }
    let mut clip_bad: Vec<String> = Vec::new();
    let mut whole = 0usize;
    for seg in &doc_big.segs {
        if let pagination::SegKind::Text { galley, .. } = &seg.kind {
            if seg_total.get(&seg.block).copied().unwrap_or(0) != 1 {
                continue;
            }
            whole += 1;
            let mut top = f32::MAX;
            let mut bot = f32::MIN;
            for row in &galley.rows {
                let rc = row.rect();
                top = top.min(rc.min.y);
                bot = bot.max(rc.max.y);
            }
            if bot > top && seg.height + 0.01 < bot - top {
                clip_bad.push(format!(
                    "块{}: 段高 {:.1} < 字形外框 {:.1}",
                    seg.block,
                    seg.height,
                    bot - top
                ));
            }
        }
    }
    // 再补一个「整页放得下」的大字号标题场景，确保标题块确实被端到端覆盖
    let h1_html = r##"<body><h1>大字号标题甲（含括号与标点）</h1><p>短段落。</p></body>"##;
    let ch_h1 = html::parse_chapter(h1_html, "OEBPS/Text", "大字号标题", &eng_big, &opts_big);
    let doc_h1 = build(&ctx, &ch_h1, 1);
    let mut h1_seen = 0usize;
    let mut h1_bad: Vec<String> = Vec::new();
    for seg in &doc_h1.segs {
        if let pagination::SegKind::Text { galley, .. } = &seg.kind {
            h1_seen += 1;
            let mut top = f32::MAX;
            let mut bot = f32::MIN;
            for row in &galley.rows {
                let rc = row.rect();
                top = top.min(rc.min.y);
                bot = bot.max(rc.max.y);
            }
            if bot > top && seg.height + 0.01 < bot - top {
                h1_bad.push(format!(
                    "块{}: 段高 {:.1} < 外框 {:.1}",
                    seg.block,
                    seg.height,
                    bot - top
                ));
            }
        }
    }
    r.check(
        "大字号标题单页排版高度足够（无半字裁切）",
        clip_bad.is_empty() && h1_bad.is_empty() && whole > 0 && h1_seen > 0,
        if clip_bad.is_empty() && h1_bad.is_empty() {
            format!("{whole} 个整段 + {h1_seen} 个大字号标题块全部覆盖")
        } else {
            let mut v = clip_bad;
            v.extend(h1_bad);
            v.join("；")
        },
    );

    // 7.3c 水平裁切回归：实机截图中「第一章 元素全覆盖」只显示「素全覆盖」、「第二章 纯文本书籍」
    //      只显示「文本书籍」——是整行左侧被**水平**裁掉，不是页底垂直裁切。
    //      根因：epaint 的 halign 在排版阶段就把居中/右对齐的行摆到以 0 为基准的坐标
    //      （Center → [-w/2, +w/2]，RIGHT → [-w, 0]），而绘制原点若只取「列左 + seg.indent」，
    //      整行会左移半个行宽，左侧若干字落到列左之外被 clip 裁掉。
    //      修复后不变量：段左偏移恒 >= 0，且每一行字形范围都落在 [列左 - 1px, 列右 + 1px]。
    const COL_W: f32 = 520.0; // 与 build() 传入的列宽保持一致

    fn hclip_scan(doc: &Doc, col_w: f32) -> (usize, Vec<String>) {
        let mut rows = 0usize;
        let mut bad: Vec<String> = Vec::new();
        for seg in &doc.segs {
            if let pagination::SegKind::Text { galley, .. } = &seg.kind {
                if seg.indent < -0.01 {
                    bad.push(format!("块{}: 段左偏移为负 {:.2}", seg.block, seg.indent));
                }
                let x0 = seg.indent + seg.align_dx; // 与 app.rs 的绘制原点保持一致
                // 绘制口径检查：绘制层按 `text_seg_clip` 裁剪每个片段，裁剪框必须
                // 覆盖片段的全部字形行框。旧版裁剪框以绘制原点为左沿（`[x, x+w]`），
                // 而居中/右对齐的 galley 字形落在 `[-w/2, +w/2]` / `[-w, 0]`，
                // 左半部分被裁掉——「原书样式下标题缺字」的根因。只检查列边界
                // （下方 minx/maxx）发现不了，必须连同裁剪框一起校验。
                let clipr = crate::app::ReaderApp::text_seg_clip(x0, 0.0, galley.size().x, seg.height, galley);
                for (i, row) in galley.rows.iter().enumerate() {
                    rows += 1;
                    let rc = row.rect();
                    let minx = x0 + rc.min.x;
                    let maxx = x0 + rc.max.x;
                    if minx < clipr.min.x - 0.5 || maxx > clipr.max.x + 0.5 {
                        bad.push(format!(
                            "块{} 第{}行: 字形[{:.1},{:.1}] 超出绘制裁剪框[{:.1},{:.1}]",
                            seg.block, i, minx, maxx, clipr.min.x, clipr.max.x
                        ));
                    }
                    if minx < -1.0 {
                        bad.push(format!("块{} 第{}行: 左端 {:.1} 越出列左", seg.block, i, minx));
                    } else if maxx > col_w + 1.0 {
                        bad.push(format!(
                            "块{} 第{}行: 右端 {:.1} 越出列右 {:.0}",
                            seg.block, i, maxx, col_w
                        ));
                    }
                }
            }
        }
        (rows, bad)
    }

    let edge_html = r##"<body>
  <h1>第一章 元素全覆盖</h1>
  <h2>第二章 纯文本书籍</h2>
  <p>正文段落用于验证负的首行缩进不会把整段推出列左边界，这里重复足够多的文字以便形成多行排版结果，再次重复以撑开版面。</p>
  <p>右对齐段落用于验证 align_dx 补偿，右端必须贴住列右而不溢出。</p>
</body>"##;
    let mut ch_edge = html::parse_chapter(edge_html, "OEBPS/Text", "水平裁切样章", &eng_std_book, &popts);
    let mut h1_idx: Option<usize> = None;
    let mut neg_idx: Option<usize> = None;
    let mut right_idx: Option<usize> = None;
    let mut para_seen = 0;
    for (i, b) in ch_edge.blocks.iter_mut().enumerate() {
        if b.kind == html::BlockKind::Heading {
            b.align = html::Align::Center; // 居中章标题（最常见的中文书籍标题写法）
            if b.level == 1 {
                h1_idx = Some(i);
            }
        } else if b.kind == html::BlockKind::Paragraph {
            para_seen += 1;
            if para_seen == 1 {
                b.indent_em = -2.0; // 人为注入负 text-indent（悬挂缩进）
                neg_idx = Some(i);
            } else if para_seen == 2 {
                b.align = html::Align::Right; // 右对齐段落
                right_idx = Some(i);
            }
        }
    }
    let doc_edge = build(&ctx, &ch_edge, 1);
    let (edge_rows, edge_bad) = hclip_scan(&doc_edge, COL_W);

    // 标题首个字符必须完整可见（不被左裁）
    let mut h1_first: Option<(char, f32, f32)> = None;
    let mut center_gap = f32::MAX;
    if let Some(hi) = h1_idx {
        for seg in &doc_edge.segs {
            if seg.block != hi {
                continue;
            }
            if let pagination::SegKind::Text { galley, .. } = &seg.kind {
                let x0 = seg.indent + seg.align_dx;
                if let Some(row) = galley.rows.first() {
                    if let Some(g) = row.glyphs.iter().find(|g| !g.chr.is_whitespace()) {
                        let gx = x0 + row.pos.x + g.pos.x;
                        h1_first = Some((g.chr, gx, gx + g.advance_width));
                    }
                    let rc = row.rect();
                    let l = x0 + rc.min.x - seg.indent;
                    let rr = COL_W - (x0 + rc.max.x);
                    center_gap = (l - rr).abs();
                }
                break;
            }
        }
    }
    let h1_visible = h1_first
        .map(|(_, l, r)| l >= -1.0 && r <= COL_W + 1.0)
        .unwrap_or(false);
    r.check(
        "居中标题首字完整可见（整行不平移出列左）",
        h1_visible && edge_bad.is_empty() && edge_rows > 0,
        match (h1_first, edge_bad.is_empty()) {
            (Some((c, l, r)), true) => format!(
                "h1 首字「{c}」x={l:.1}..{r:.1}，{edge_rows} 行全部落在 [0, {COL_W:.0}]"
            ),
            (None, _) => "未取到居中标题首字".to_string(),
            (Some((c, l, r)), false) => format!(
                "h1 首字「{c}」x={l:.1}..{r:.1}；越界：{}",
                edge_bad.join("；")
            ),
        },
    );
    r.check(
        "居中标题左右余量对称（修复未破坏居中）",
        center_gap <= 2.0,
        format!("首行左右余量差 {center_gap:.2}px（阈值 2px）"),
    );
    let neg_ok = neg_idx
        .map(|ni| {
            doc_edge
                .segs
                .iter()
                .filter(|s| s.block == ni)
                .all(|s| s.indent >= -0.01)
        })
        .unwrap_or(false);
    r.check(
        "负 text-indent 不会把整段推出列左",
        neg_ok && !edge_bad.iter().any(|s| s.contains("越出列左")),
        if neg_ok {
            format!("注入 indent=-2em 的段落，块左偏移均为非负（{edge_rows} 行无左溢出）")
        } else {
            format!("负缩进段落左偏移为负：{}", edge_bad.join("；"))
        },
    );

    // 双栏场景同样不得越界（双栏列宽更窄，居中标题更容易溢出）
    let doc_edge2 = build(&ctx, &ch_edge, 2);
    let (rows2, bad2) = hclip_scan(&doc_edge2, COL_W);
    r.check(
        "双栏下居中标题与正文水平不越界",
        bad2.is_empty() && rows2 > 0,
        if bad2.is_empty() {
            format!("双栏 {rows2} 行全部落在 [0, {COL_W:.0}]")
        } else {
            bad2.join("；")
        },
    );

    // 右对齐：align_dx 必须补 width，让行右端贴住列右而不是被推到列外
    let mut right_gap = f32::MAX;
    if let Some(ri) = right_idx {
        for seg in &doc_edge.segs {
            if seg.block != ri {
                continue;
            }
            if let pagination::SegKind::Text { galley, .. } = &seg.kind {
                if let Some(row) = galley.rows.first() {
                    let x0 = seg.indent + seg.align_dx;
                    right_gap = COL_W - (x0 + row.rect().max.x);
                }
                break;
            }
        }
    }
    r.check(
        "右对齐段落贴住列右且不溢出",
        right_gap.abs() <= 2.0 && edge_bad.is_empty(),
        format!("右端与列右间距 {right_gap:.2}px（阈值 2px）"),
    );

    // 7.3d 列表符号与引用竖线：都画在块左外侧，块左偏移必须容得下它们，否则被裁
    let list_html = r##"<body>
  <ul><li>一级无序列表项，文字足够长以便折行显示</li><li>另一个一级列表项<ul><li>二级嵌套列表项</li></ul></li></ul>
  <ol><li>第一项</li><li>第二项</li></ol>
  <blockquote><p>引用段落用于验证左侧竖线位置，文字再长一些形成两行。</p></blockquote>
</body>"##;
    let ch_list = html::parse_chapter(list_html, "OEBPS/Text", "列表样章", &eng_std_book, &popts);
    let doc_list = build(&ctx, &ch_list, 1);
    let (list_rows, list_bad) = hclip_scan(&doc_list, COL_W);
    let st_l = style(1);
    let need = st_l.font_size * 1.05; // 与 app.rs 中 marker 宽度一致
    let mut li_bad: Vec<String> = Vec::new();
    let mut bar_bad: Vec<String> = Vec::new();
    let mut li_n = 0usize;
    let mut mk_n = 0usize;
    let mut bar_n = 0usize;
    for seg in &doc_list.segs {
        if let pagination::SegKind::Text { marker, .. } = &seg.kind {
            if marker.is_some() {
                mk_n += 1;
            }
            if let Some(b) = ch_list.blocks.get(seg.block)
                && b.kind == html::BlockKind::ListItem
            {
                li_n += 1;
                if seg.indent + 1.0 < need {
                    li_bad.push(format!(
                        "块{}: 缩进 {:.1} 容不下符号宽 {:.1}",
                        seg.block, seg.indent, need
                    ));
                }
            }
            if seg.bar {
                bar_n += 1;
                let bx = seg.indent - seg.indent * 0.45 - 3.0;
                if bx < -0.5 {
                    bar_bad.push(format!("块{}: 竖线左端 {:.1} 越出列左", seg.block, bx));
                }
            }
        }
    }
    r.check(
        "列表符号与引用竖线不被推出列左",
        li_bad.is_empty() && bar_bad.is_empty() && list_bad.is_empty() && li_n > 0 && mk_n > 0 && bar_n > 0,
        if li_bad.is_empty() && bar_bad.is_empty() && list_bad.is_empty() {
            format!(
                "{li_n} 个列表项（{mk_n} 个符号）、{bar_n} 段引用，共 {list_rows} 行全部在列内"
            )
        } else {
            let mut v = li_bad;
            v.extend(bar_bad);
            v.extend(list_bad);
            v.join("；")
        },
    );

    // 引用块左右对称缩进：右端不能顶到列右（KOReader 的引用块是左右同时收缩）
    let mut quote_asym: Vec<String> = Vec::new();
    let mut quote_n = 0usize;
    for seg in &doc_list.segs {
        if let pagination::SegKind::Text { galley, .. } = &seg.kind {
            if !seg.bar {
                continue;
            }
            quote_n += 1;
            let x0 = seg.indent + seg.align_dx;
            let far = galley
                .rows
                .iter()
                .map(|r| x0 + r.rect().max.x)
                .fold(f32::MIN, f32::max);
            // x0 已含左缩进，对称边界即「列右 - 同样的缩进」
            let limit = COL_W - seg.indent + 1.5;
            if far > limit {
                quote_asym.push(format!(
                    "块{}: 行右端 {:.1} 超过对称边界 {:.1}",
                    seg.block, far, limit
                ));
            }
        }
    }
    r.check(
        "引用块左右对称缩进（右端不顶到列右）",
        quote_asym.is_empty() && quote_n > 0,
        if quote_asym.is_empty() {
            format!("{quote_n} 段引用，左右各收缩相同缩进")
        } else {
            quote_asym.join("；")
        },
    );

    // 超长居中标题：必须换行且换行后每行都不越界
    let longh_html = r##"<body><h2>第十二章 这是一个非常长的居中章节标题，需要自动换行才能完整显示在版心之内</h2><p>短段落。</p></body>"##;
    let mut ch_lh = html::parse_chapter(longh_html, "OEBPS/Text", "超长标题", &eng_std_book, &popts);
    for b in ch_lh.blocks.iter_mut() {
        if b.kind == html::BlockKind::Heading {
            b.align = html::Align::Center;
        }
    }
    let doc_lh = build(&ctx, &ch_lh, 1);
    let (lh_rows, lh_bad) = hclip_scan(&doc_lh, COL_W);
    let lh_max_rows = doc_lh
        .segs
        .iter()
        .filter_map(|s| match &s.kind {
            pagination::SegKind::Text { galley, .. } => Some(galley.rows.len()),
            _ => None,
        })
        .max()
        .unwrap_or(0);
    r.check(
        "超长居中标题换行后仍不越界",
        lh_bad.is_empty() && lh_rows > 0 && lh_max_rows > 1,
        if lh_bad.is_empty() {
            format!("{lh_rows} 行，单段最多 {lh_max_rows} 行（已换行），全部在版心内")
        } else {
            lh_bad.join("；")
        },
    );

    // 7.4 双栏连续翻页能一路走到 100%：末屏起点必须落在真实存在的页上（旧实现会算出空白末屏或回退一屏）。
    let edge_ok = crate::app::last_page_start(1, 2) == 0
        && crate::app::last_page_start(2, 2) == 0
        && crate::app::last_page_start(3, 2) == 2
        && crate::app::last_page_start(4, 2) == 2
        && crate::app::last_page_start(100, 2) == 98
        && crate::app::last_page_start(7, 1) == 6;
    let mut long_html = String::from("<body>");
    for i in 0..40 {
        long_html.push_str(&format!(
            "<h2>第 {i} 节标题</h2><p>这是用于双栏连续翻页验证的正文段落，内容需要足够长以形成多页排版结果，因此这里重复若干文字以撑开版面。</p>"
        ));
    }
    long_html.push_str("</body>");
    let ch_long = html::parse_chapter(&long_html, "OEBPS/Text", "双栏翻页样章", &eng_big, &opts_big);
    let doc_two = build(&ctx, &ch_long, 2);
    let pages = doc_two.pages.len().max(1);
    let last = crate::app::last_page_start(pages, 2);
    let mut page = 0usize;
    let mut screens = 1usize;
    let mut stuck = false;
    loop {
        if page >= last {
            break;
        }
        let next = crate::app::page_start_for(page + 2, pages, 2);
        if next <= page {
            stuck = true;
            break;
        }
        page = next;
        screens += 1;
        if screens > 20000 {
            stuck = true;
            break;
        }
    }
    let tail_ok = last + 2 >= pages;
    let clamp_ok = crate::app::page_start_for(pages - 1, pages, 2) == last;
    r.check(
        "双栏连续翻页可走到 100%（末屏不空白、不回退）",
        !stuck && page == last && tail_ok && clamp_ok && edge_ok,
        format!(
            "共 {pages} 页，{screens} 屏翻到末屏起点 {last}（末屏覆盖到第 {} 页）stuck={stuck} clamp={clamp_ok} edge={edge_ok}",
            last + 2
        ),
    );

    // 7.5 KOReader 样式还原：BOOK 模式的元素级规则（标题不孤立 / 图片不溢出 / 正文两端对齐 + 首行缩进）
    //     以及「忽略出版方排版」三个微调开关是否真正作用到排版块。
    let kro_html = r##"<body>
  <h1>一级标题</h1><h2>二级标题</h2>
  <p>首段带缩进的正文</p>
  <blockquote>引用段落文字</blockquote>
  <ul><li>列表项一</li></ul>
  <table><tr><th>表头</th><td>单元格</td></tr></table>
  <hr/>
  <figure><img src="pic.png"/><figcaption>图注文字</figcaption></figure>
  <p><sup>上标</sup><sub>下标</sub><small>小字</small><code>行内代码</code></p>
</body>"##;
    let ch_kro = html::parse_chapter(kro_html, "OEBPS/Text", "KOReader 对齐样章", &eng_big, &popts);
    let h1_px = ch_kro
        .blocks
        .iter()
        .find(|b| b.kind == html::BlockKind::Heading && b.level == 1)
        .map(|b| b.font_px)
        .unwrap_or(0.0);
    let p_block = ch_kro
        .blocks
        .iter()
        .find(|b| b.kind == html::BlockKind::Paragraph && b.plain_text().contains("首段带缩进"));
    let p_px = p_block.as_ref().map(|b| b.font_px).unwrap_or(0.0);
    let p_indent = p_block.as_ref().map(|b| b.indent_em).unwrap_or(-1.0);
    let p_justify = p_block.as_ref().map(|b| b.justify).unwrap_or(false);
    let headings_keep = ch_kro
        .blocks
        .iter()
        .filter(|b| b.kind == html::BlockKind::Heading)
        .all(|b| b.keep_next);
    let heading_n = ch_kro
        .blocks
        .iter()
        .filter(|b| b.kind == html::BlockKind::Heading)
        .count();
    let img_ok = ch_kro
        .blocks
        .iter()
        .filter_map(|b| b.image.as_ref())
        .all(|im| im.width_pct.map(|w| w <= 100.0 + 0.01).unwrap_or(true));
    let img_n = ch_kro.blocks.iter().filter(|b| b.image.is_some()).count();
    let has_rule = ch_kro.blocks.iter().any(|b| b.kind == html::BlockKind::Rule);
    let has_row = ch_kro
        .blocks
        .iter()
        .any(|b| b.kind == html::BlockKind::TableRow);
    let has_quote = ch_kro.blocks.iter().any(|b| b.kind == html::BlockKind::Quote);
    r.check(
        "KOReader 对齐：标题层级字号与页尾不孤立",
        h1_px > p_px * 1.3 && headings_keep && heading_n > 0,
        format!(
            "h1 {:.1}px / 正文 {:.1}px，{heading_n} 个标题全部 keep_next={headings_keep}",
            h1_px, p_px
        ),
    );
    r.check(
        "KOReader 对齐：正文首行缩进 + 两端对齐",
        p_indent > 0.5 && p_justify,
        format!("indent={p_indent:.2}em justify={p_justify}"),
    );
    r.check(
        "KOReader 对齐：图片不溢出正文宽度（max-width 100%）",
        img_n > 0 && img_ok,
        format!("{img_n} 张图片，全部 <=100% 宽度={img_ok}"),
    );
    r.check(
        "KOReader 对齐：表格/分隔线/引用块结构完整",
        has_row && has_rule && has_quote,
        format!("表格行={has_row} 分隔线={has_rule} 引用={has_quote}"),
    );

    let mut opts_tw = html::ParseOpts::default();
    opts_tw.tweak.ignore_margins = true;
    opts_tw.tweak.ignore_line_height = true;
    opts_tw.tweak.ignore_font_size = true;
    let ch_tw = html::parse_chapter(kro_html, "OEBPS/Text", "微调样章", &eng_big, &opts_tw);
    let text_blocks: Vec<&html::Block> = ch_tw
        .blocks
        .iter()
        .filter(|b| b.image.is_none() && b.kind != html::BlockKind::Rule)
        .collect();
    let margins_flat = !text_blocks.is_empty()
        && text_blocks.iter().all(|b| {
            b.margin_top_em.abs() < 0.001
                && b.margin_bottom_em.abs() < 0.001
                && b.padding_left_em.abs() < 0.001
        });
    let line_uniform = !text_blocks.is_empty()
        && text_blocks
            .iter()
            .all(|b| (b.line_ratio - css::Tweak::BASE_LINE_RATIO).abs() < 0.01);
    let font_uniform = !text_blocks.is_empty()
        && text_blocks
            .iter()
            .all(|b| (b.font_px - opts_tw.base_px).abs() < 0.01);
    r.check(
        "KOReader 微调：忽略出版方页边距 / 段间距",
        margins_flat,
        format!("{} 个文本块，边距与内边距全部归零={margins_flat}", text_blocks.len()),
    );
    r.check(
        "KOReader 微调：忽略出版方行高与字号",
        line_uniform && font_uniform,
        format!(
            "行高统一 {:.2}={line_uniform}，字号统一 {:.1}px={font_uniform}",
            css::Tweak::BASE_LINE_RATIO,
            opts_tw.base_px
        ),
    );

    // 7.6 出版商占位百分比不把大图压小：Quintessence 类 EPUB 把插图包进
    //     `<div class="image" style="width:38%">`（占比指印刷版面），旧逻辑照搬
    //     到窄版心后 700px 的正文插图只剩两三成宽。新规则：
    //     原图像素足够（≤1.25 倍放大）→ 铺满版心；小图标 → 出版商占比、最多 2 倍放大。
    let pub_html = r##"<body>
  <div class="illustype_image"><div class="image" style="width:38%"><img src="fig.jpg"/></div></div>
  <div class="illustype_image"><div class="image" style="width:28%"><img src="icon.jpg"/></div></div>
</body>"##;
    let ch_pub = html::parse_chapter(pub_html, "OEBPS/Text", "出版商占比样章", &eng_big, &popts);
    let lookup_pub = |src: &str| -> Option<(f32, f32)> {
        if src.ends_with("fig.jpg") {
            Some((735.0, 721.0))
        } else if src.ends_with("icon.jpg") {
            Some((124.0, 117.0))
        } else {
            None
        }
    };
    let col_w_pub = 520.0f32;
    let st_pub = style(1);
    let colors_pub = theme::by_index(0).colors();
    let doc_pub = pagination::build_doc(&ctx, &ch_pub, &st_pub, col_w_pub, 660.0, &colors_pub, &lookup_pub);
    let img_sizes_pub: Vec<(f32, f32)> = doc_pub
        .segs
        .iter()
        .filter_map(|s| match &s.kind {
            pagination::SegKind::Image { size, .. } => Some((size.x, size.y)),
            _ => None,
        })
        .collect();
    let pct_parse = ch_pub
        .blocks
        .iter()
        .filter_map(|b| b.image.as_ref())
        .map(|im| im.width_pct)
        .collect::<Vec<_>>();
    let (fig_w, icon_w) = match img_sizes_pub.as_slice() {
        [a, b] => (a.0, b.0),
        _ => (0.0, 0.0),
    };
    // 大图（735px）铺满版心；小图标（124px）按出版商 28% 显示且不超过原始清晰度
    let fig_fill = fig_w >= col_w_pub * 0.99;
    let icon_pct = if col_w_pub > 0.0 { icon_w / col_w_pub } else { 0.0 };
    r.check(
        "出版商占位百分比：大图铺满版心、小图标保持占比",
        fig_fill && (icon_pct - 0.28).abs() < 0.02 && icon_w <= 124.0 * 2.0 + 0.5,
        format!(
            "width_pct={:?} 版心 {col_w_pub:.0}pt：fig {:.0}pt（{:.0}%）icon {:.0}pt（{:.1}%）",
            pct_parse,
            fig_w,
            fig_w / col_w_pub * 100.0,
            icon_w,
            icon_pct * 100.0
        ),
    );

    // 7.7 `img { max-height:100% }` 不许把正文插图吸成图注行内的 1em 小头像。
    //     百分比高度相对不确定的容器高度，CSS 规范按 none 处理；旧实现把
    //     `100%` 折成 1.0em 固定高度 → html.rs 的头像判定（w_em<=4 && h_em.is_some）
    //     命中 → Quintessence 类书籍全部插图缩成图注行首的小缩略图。
    let pct_css = "img { max-width: 100%; max-height: 100%; }";
    let mut cfg_pct = css::StyleConfig::default();
    cfg_pct.mode = css::Mode::Book.index();
    cfg_pct.embedded_css = true;
    let eng_pct = css::Engine::build(
        &cfg_pct,
        &[std::sync::Arc::new(css::parse_sheet(pct_css))],
        None,
    );
    let pct_html2 = r##"<body>
  <div class="illustype_image_text"><div class="image_text" style="width:44%"><img src="fig2.jpg"/></div>
  <div class="caption"><p class="p">Fig 2-1a Class I: Microanastomosed free bone flap.</p></div></div>
</body>"##;
    let ch_pct =
        html::parse_chapter(pct_html2, "OEBPS/Text", "百分比高度样章", &eng_pct, &popts);
    let lead_n_pct = ch_pct.blocks.iter().filter(|b| b.lead_img.is_some()).count();
    let img_pct = ch_pct
        .blocks
        .iter()
        .find_map(|b| b.image.as_ref())
        .map(|im| (im.width_pct, im.w_em, im.h_em));
    let lookup_pct = |src: &str| -> Option<(f32, f32)> {
        if src.ends_with("fig2.jpg") {
            Some((732.0, 850.0))
        } else {
            None
        }
    };
    let doc_pct =
        pagination::build_doc(&ctx, &ch_pct, &st_pub, col_w_pub, 660.0, &colors_pub, &lookup_pct);
    let pct_seg_w = doc_pct
        .segs
        .iter()
        .find_map(|s| match &s.kind {
            pagination::SegKind::Image { size, .. } => Some(size.x),
            _ => None,
        })
        .unwrap_or(0.0);
    r.check(
        "百分比高度：max-height:100% 的插图按块排版、不被吸成行内小图",
        lead_n_pct == 0 && img_pct.is_some() && pct_seg_w >= col_w_pub * 0.85,
        format!(
            "lead_img={lead_n_pct} image={img_pct:?} 图宽 {pct_seg_w:.0}pt / 版心 {col_w_pub:.0}pt"
        ),
    );

    // ---------- 7.6 全书逐章水平裁切扫描（真实样书 + 书内 CSS，单栏与双栏各扫一遍） ----------
    // 前面 7.3c 用构造样章覆盖负 text-indent / 居中 / 右对齐 / 超长标题；这里直接用被测书本身，
    // 把书内 CSS（含中央标题的 text-align:center）真正喂进引擎，逐章逐页逐行核对字形水平边界，
    // 确保用户实机截图那类「标题整行左侧被裁掉几个字」不会再出现在任何一章。
    let mut all_bad: Vec<String> = Vec::new();
    let mut all_rows = 0usize;
    let mut all_rows2 = 0usize;
    let mut heading_ch = 0usize;
    let mut first_head: Option<(f32, f32, String)> = None;
    for idx in 0..epub.spine.len() {
        let href = epub.spine[idx].clone();
        let Some(bytes) = epub.read_file(&href) else {
            continue;
        };
        let text = util::decode_text(&bytes);
        let sraw = html::extract_style_text(&text);
        let sheet = if sraw.trim().is_empty() {
            None
        } else {
            Some(Arc::new(css::parse_sheet(&sraw)))
        };
        let eng = css::Engine::build(&cfg_mode(css::Mode::Book.index()), &book_arcs, sheet);
        let ch = html::parse_chapter(
            &text,
            &util::parent_dir(&href),
            &epub.chapter_title(idx),
            &eng,
            &popts,
        );
        if ch.blocks.iter().any(|b| b.kind == html::BlockKind::Heading) {
            heading_ch += 1;
        }
        for cols in [1usize, 2usize] {
            let d = build(&ctx, &ch, cols);
            let (n, bad) = hclip_scan(&d, COL_W);
            if cols == 1 {
                all_rows += n;
                // 记下本书第一个标题块的首行水平范围，作为「标题首字完整可见」的实测证据
                if first_head.is_none() {
                    for seg in &d.segs {
                        if let pagination::SegKind::Text { galley, .. } = &seg.kind {
                            let is_head = ch
                                .blocks
                                .get(seg.block)
                                .map(|b| b.kind == html::BlockKind::Heading)
                                .unwrap_or(false);
                            if is_head {
                                if let Some(r0) = galley.rows.first() {
                                    let rc = r0.rect();
                                    let x0 = seg.indent + seg.align_dx;
                                    first_head = Some((
                                        x0 + rc.min.x,
                                        x0 + rc.max.x,
                                        epub.chapter_title(idx),
                                    ));
                                    break;
                                }
                            }
                        }
                    }
                }
            } else {
                all_rows2 += n;
            }
            for b in bad {
                all_bad.push(format!("第{idx}章/{cols}栏 {b}"));
            }
        }
    }
    let head_note = match &first_head {
        Some((a, b, t)) => format!(
            "；首个标题「{t}」首行 x={a:.1}..{b:.1}（左余量 {a:.1}，右余量 {:.1}）",
            COL_W - b
        ),
        None => String::new(),
    };
    let book_detail = if all_bad.is_empty() {
        format!(
            "{} 章 / 单栏 {all_rows} 行 + 双栏 {all_rows2} 行全部落在 [0, {COL_W:.0}]，含 {heading_ch} 章标题块（书内 CSS 生效）{head_note}",
            epub.spine.len()
        )
    } else {
        let mut s = format!("{} 行越界：", all_bad.len());
        for b in all_bad.iter().take(6) {
            s.push_str(b);
            s.push_str("；");
        }
        s
    };
    r.check(
        "全书逐章水平裁切扫描（真实样书，单栏 + 双栏）",
        all_bad.is_empty() && all_rows > 0,
        book_detail,
    );

    // ---------- 7.7 原书样式落地（版心 / 页面底色 / 装饰盒 / 论坛头像） ----------
    // 用户实测 Discovery 精华：别的阅读器是「浅灰底 + 窄版心 + 帖子卡片带边框 + 标题下分隔线 +
    // 楼号头像」，EPUBRust 是「满宽贴边 + 无底色 + 无框线 + 头像丢失」。根因在渲染层：
    // Chapter 里已经解析出 page_bg / body 版心 / BoxRange 装饰盒 / lead 头像，但 app.rs 的
    // draw_pages 一个都没用，等于「CSS 解析了、绘制层不读」。下面用一份模拟该书的
    // XHTML + CSS 做端到端校验，确保这些数据真的流到 Doc 并满足绘制约束。
    let forum_sheet = Arc::new(css::parse_sheet(
        "body { background: #f4f4f4; margin: 0 0.6em; padding: 0 0.4em; }\n\
         .post { background: #ffffff; border: 1px solid #cfcfcf; padding: 0.5em; margin: 0 0 0.8em 0; }\n\
         .sep { border-top: 1px dashed #b0b0b0; margin: 0.4em 0; }\n\
         blockquote { background: #fafafa; border-left: 3px solid #c0c0c0; padding-left: 0.6em; margin: 0.6em 1em; }\n\
         h1 { text-align: left; font-size: 1.4em; }\n\
         p { text-indent: 0; text-align: justify; }",
    ));
    let eng_forum = css::Engine::build(
        &cfg_mode(css::Mode::Book.index()),
        std::slice::from_ref(&forum_sheet),
        Some(forum_sheet.clone()),
    );
    let forum_html = r##"<body>
  <div class="post">
    <h1>Discovery 精华 第一期</h1>
    <div class="sep"></div>
    <p><img src="avatar.png" style="width:1.7em;height:1.7em;float:left"/>这是帖子第一段正文，用来验证论坛楼号头像在首行左侧预留位置之后，正文不会再压到头像上。</p>
    <p>这是帖子第二段正文，两端对齐、段间距明显、不做首行缩进，用于观察版心宽度是否与参考排版一致。</p>
    <blockquote>引用块应当有底色与左侧竖线。</blockquote>
  </div>
</body>"##;
    let ch_forum = html::parse_chapter(forum_html, "OEBPS/Text", "论坛样章", &eng_forum, &popts);
    let d_forum = build(&ctx, &ch_forum, 1);
    // 片段内文字绘制起点 = 块左偏移 + 对齐补偿（与 app.rs::draw_pages 一致）
    let seg_base = |s: &pagination::Seg| s.indent + s.align_dx;

    // 7.7a 版心：body 的 margin/padding 必须真正收窄版心，且左右对称落入列宽
    let ml = d_forum.margin_left;
    let mr = d_forum.margin_right;
    let sum_ok = (ml + d_forum.col_width + mr - COL_W).abs() < 1.5;
    r.check(
        "原书版心：body 外边距收窄正文宽度（左右对称）",
        ml > 0.5 && mr > 0.5 && d_forum.col_width < COL_W - 1.0 && sum_ok,
        format!(
            "左 {ml:.1}px / 版心 {:.1}px / 右 {mr:.1}px，合计 {:.1}px（列宽 {COL_W:.0}px，对称={sum_ok}）",
            d_forum.col_width,
            ml + d_forum.col_width + mr
        ),
    );

    // 7.7b 页面底色：`body { background: #f4f4f4 }` 要进 Doc.page_bg，绘制层直接铺满整列
    let bg = d_forum.page_bg;
    let bg_ok = bg
        .map(|c| c.r() > 220 && c.r() < 250 && (c.r() as i32 - c.g() as i32).abs() <= 3)
        .unwrap_or(false);
    r.check(
        "原书页面底色进入排版结果（浅灰纸面）",
        bg_ok,
        match bg {
            Some(c) => format!("page_bg = #{:02x}{:02x}{:02x}", c.r(), c.g(), c.b()),
            None => "page_bg = None（底色丢失）".to_string(),
        },
    );

    // 7.7c 装饰盒：帖子外框 / 标题分隔线 / 引用块都要生成逐页矩形，且不越出列
    let box_bg = d_forum
        .boxes
        .iter()
        .filter(|b| b.facts.bg.is_some())
        .count();
    let box_border = d_forum
        .boxes
        .iter()
        .filter(|b| {
            b.facts.b_top.is_some()
                || b.facts.b_bottom.is_some()
                || b.facts.b_left.is_some()
                || b.facts.b_right.is_some()
        })
        .count();
    let box_in = d_forum.boxes.iter().all(|b| {
        b.rect.left() >= -0.6 && b.rect.right() <= d_forum.col_width + 1.0 && b.rect.width() > 1.0
    });
    r.check(
        "原书装饰盒：帖子外框 / 分隔线 / 引用块逐页生成且不出列",
        !d_forum.boxes.is_empty() && box_bg >= 2 && box_border >= 2 && box_in,
        format!(
            "共 {} 个盒（带背景 {box_bg}、带边框 {box_border}），全部落在 [0, {:.1}]={box_in}",
            d_forum.boxes.len(),
            d_forum.col_width
        ),
    );

    // 7.7d 论坛头像：`p > img` 小图（float:left）要作为段首图挂到首行，并让出首行缩进
    // 注意：首行缩进是用等宽空格撑出来的（见 pagination::build_job），空格属于 galley 字形，
    // 所以不能看 seg.indent（那是块左偏移），必须看首行第一个「可见字形」的 x。
    let lead = d_forum.segs.iter().find(|s| s.lead.is_some());
    let (lead_ok, lead_detail) = match lead {
        Some(s) => {
            let ld = s.lead.as_ref().unwrap();
            let mut first_x: Option<f32> = None;
            let mut head = String::new();
            if let pagination::SegKind::Text { galley, .. } = &s.kind {
                if let Some(row) = galley.rows.first() {
                    let r0 = row.rect();
                    head.push_str(&format!(
                        "[row0={:?} indent={:.1} align_dx={:.1}] ",
                        r0,
                        s.indent,
                        s.align_dx
                    ));
                    for (i, g) in row.row.glyphs.iter().enumerate() {
                        if i < 6 {
                            head.push_str(&format!("{}=>{:.1} ", g.chr.escape_default(), g.pos.x));
                        }
                        if !g.chr.is_whitespace() && g.chr != '\u{3000}' {
                            first_x = Some(seg_base(s) + g.pos.x);
                            break;
                        }
                    }
                }
            }
            let need = ld.dx + ld.size.x;
            match first_x {
                Some(x) => (
                    x + 1.0 >= need && ld.dx >= -0.6 && need <= d_forum.col_width + 1.0,
                    format!(
                        "头像 {:.1}x{:.1}px，左 dx={:.1}，首行首个文字 x={:.1}（头像右界 {:.1}，让位={}）；首行头部字形：{}",
                        ld.size.x,
                        ld.size.y,
                        ld.dx,
                        x,
                        need,
                        x + 1.0 >= need,
                        head
                    ),
                ),
                None => (false, "首行没有可见文字，无法校验头像让位".to_string()),
            }
        }
        None => (false, "未找到段首头像（lead 丢失）".to_string()),
    };
    r.check("原书论坛头像：段首小图挂到首行并让出首行缩进", lead_ok, lead_detail);

    // 7.7e 行内头像必须进入「缺图补取」队列。
    // 旧实现里 bg::chapter_images / bg::missing_images 只认 BlockKind::Image 与
    // SegKind::Image，段首小图在排版层被转成 Seg.lead（不是图片段），于是头像永远
    // 不会被解码，绘制分支拿不到纹理只能画灰方块。这里直接验证队列命中与去重。
    let (lead_q_ok, lead_q_detail) = match lead {
        Some(s) => match s.lead.as_ref() {
            Some(ld) => {
                let page = d_forum
                    .pages
                    .iter()
                    .position(|p| s.y + 0.01 >= p.y0 && s.y < p.y1)
                    .unwrap_or(0);
                let queued = crate::bg::missing_images(&d_forum, page, 1, &|_| false);
                let hit = queued.iter().any(|p| p == &ld.path);
                let loaded = crate::bg::missing_images(&d_forum, page, 1, &|p| p == ld.path);
                let no_repeat = !loaded.iter().any(|p| p == &ld.path);
                (
                    hit && no_repeat,
                    format!(
                        "段首头像 {} 已进入缺图队列={}（队列 {} 项），标记已加载后不再重复请求={}",
                        ld.path,
                        hit,
                        queued.len(),
                        no_repeat
                    ),
                )
            }
            None => (false, "段首小图丢失，无法校验图片队列".to_string()),
        },
        None => (false, "未找到段首头像，无法校验图片队列".to_string()),
    };
    r.check(
        "原书论坛头像：段首小图进入缺图补取队列（不再只画灰方块）",
        lead_q_ok,
        lead_q_detail,
    );

    // 7.7e2 翻页命中排版缓存时，纹理保护集要按「当前页引用到的图片」刷新。
    // 旧实现只在排版结果回传时设置保护集，翻页后新页的小图没被保护，插入其它
    // 纹理时可能被当作最久未用淘汰，再触发补图重排，表现为小图闪烁 / 时有时无。
    let (pin_ok, pin_detail) = match lead {
        Some(s) => {
            let page = d_forum
                .pages
                .iter()
                .position(|p| s.y + 0.01 >= p.y0 && s.y < p.y1)
                .unwrap_or(0);
            let pins = crate::app::page_image_paths(&d_forum, page, 1);
            let hit = s
                .lead
                .as_ref()
                .map(|ld| pins.iter().any(|p| p == &ld.path))
                .unwrap_or(false);
            let sorted = pins.windows(2).all(|w| w[0] <= w[1]);
            let dedup = {
                let mut u = pins.clone();
                u.dedup();
                u.len() == pins.len()
            };
            (
                hit && sorted && dedup && !pins.is_empty(),
                format!(
                    "第 {page} 页收集到 {} 个图片路径，含段首头像={hit}，有序去重={}",
                    pins.len(),
                    sorted && dedup
                ),
            )
        }
        None => (false, "未找到段首头像，无法校验当前页保护集".to_string()),
    };
    r.check(
        "图片保护集：翻页后按当前页刷新（含行内小图，消除抖动）",
        pin_ok,
        pin_detail,
    );

    // 7.7f 收窄版心后正文仍然不越界：seg.indent 是相对版心左的块偏移，
    // 绘制原点已是「列左 + margin_left」，所以这里按 [0, col_width] 判定。
    let (mut f_rows, mut f_bad) = hclip_scan(&d_forum, COL_W);
    for seg in &d_forum.segs {
        if let pagination::SegKind::Text { galley, .. } = &seg.kind {
            let base = seg_base(seg);
            for row in &galley.rows {
                let rc = row.rect();
                f_rows += 1;
                let x0 = base + rc.min.x;
                let x1 = base + rc.max.x;
                if x0 < -1.0 || x1 > d_forum.col_width + 1.0 {
                    f_bad.push(format!("块{}: [{x0:.1}, {x1:.1}]", seg.block));
                }
            }
        }
    }
    r.check(
        "收窄版心后正文全部落在版心内（左右均不越界）",
        f_bad.is_empty() && f_rows > 0,
        if f_bad.is_empty() {
            format!("{f_rows} 行全部落在 [0, {:.1}]", d_forum.col_width)
        } else {
            let mut s = format!("{} 行越界：", f_bad.len());
            for b in f_bad.iter().take(4) {
                s.push_str(b);
                s.push('；');
            }
            s
        },
    );

    // ---------------- fixed-layout：页面内嵌 <style> 的 transform 必须生效
    // DK 一类图文书的版式写在页面内的 <style> 里（#TextContainer{transform:scale(..)}），
    // 早年 xmlparse 直接把 style 内容整段丢弃，导致文字坐标不缩放、全部画到页面外，
    // 表现就是「文字浮在图片上 / 后续页面排不出来」。这里固定一段同构 HTML 做回归。
    let page_html = concat!(
        "<html><head>",
        "<meta name=\"viewport\" content=\"width=1000, height=1400\"/>",
        "<style type=\"text/css\"><!--\n",
        "#TextContainer1 {\n",
        "  -webkit-transform:scale(0.25);\n",
        "  transform:scale(0.25);\n",
        "  -webkit-transform-origin:left bottom;\n",
        "  transform-origin:left bottom;\n",
        "  position:absolute; left:0px; bottom:0px; width:2000px; height:4000px;\n",
        "}\n--></style></head><body style=\"margin:0px;\">",
        "<div id=\"PageContainer\" style=\"position:absolute;left:0px;top:0px;width:1000px;height:1400px;\">",
        "<img id=\"Bg1\" src=\"bg1.jpg\" style=\"position:absolute;left:0px;top:0px;width:1000px;height:1400px;\"/>",
        "<div id=\"TextContainer1\"><span style=\"position:absolute;left:100px;bottom:200px;font-size:80px;\">Hello</span></div>",
        "</div></body></html>"
    );
    let page_doc = crate::xmlparse::parse(page_html);
    let style_kept = page_doc
        .find("style")
        .map(|n| {
            n.text.contains("transform")
                || n.seq.iter().any(|it| match it {
                    crate::xmlparse::SeqItem::Text(t) => t.contains("transform"),
                    _ => false,
                })
        })
        .unwrap_or(false);
    r.check(
        "页面内嵌 <style> 的 CSS 文本不被丢弃",
        style_kept,
        if style_kept { "style 节点保留 transform 声明" } else { "style 节点为空" },
    );
    let empty_css = crate::fixed::MiniCss::parse(&[]);
    let fx = crate::fixed::extract(page_html, "", &empty_css);
    let hello = fx.as_ref().and_then(|pg| {
        pg.items.iter().find_map(|it| match it {
            crate::fixed::FixedItem::Text(t) if t.text.trim() == "Hello" => Some((t.pos, t.font_px)),
            _ => None,
        })
    });
    // 未应用 scale 时是 (100, ..) 且 fs=80；应用后 x 缩到 25、字号缩到 20，
    // 并且一定落在页面范围内（y 的精确值依赖容器高度推算，只校验在页内）。
    let fixed_ok = matches!(hello, Some((pos, fs))
        if (pos.x - 25.0).abs() < 3.0
            && (fs - 20.0).abs() < 1.5
            && pos.y >= 0.0
            && pos.y <= 1400.0);
    r.check(
        "fixed 版式：页面内 <style> 的 scale 缩放作用到文字坐标",
        fixed_ok,
        match hello {
            Some((pos, fs)) => format!(
                "Hello @ ({:.1},{:.1}) fs={:.1}，期望 x=25 fs=20 且 y 在 0~1400 页内",
                pos.x, pos.y, fs
            ),
            None => "未解析出 Hello 文本项".to_string(),
        },
    );

    // ---------- 7.8 Kindle 内核：私有 @media 分流 / Mobi7 呈现属性 / 资源登记 ----------
    {
        let kcfg = css::StyleConfig::default();
        let kopts = html::ParseOpts::from_config(&kcfg, 1.0);
        let kcss = "@media amzn-kf8 { p { color: #ff0000 } }\n\
                    @media amzn-mobi { p { color: #00ff00 } }\n\
                    p { margin-top: 0.5em }";
        let khtml = "<html><body><p>正文段落</p></body></html>";
        let run_one = |profile: css::MediaProfile| -> html::Chapter {
            let sh = Arc::new(css::parse_sheet_for(kcss, profile));
            let eng = css::Engine::build(&kcfg, &[sh], None);
            html::parse_chapter(khtml, "", "t", &eng, &kopts)
        };
        let ch_kf8 = run_one(css::MediaProfile::KindleKf8);
        let ch_mobi = run_one(css::MediaProfile::KindleMobi);
        let col = |ch: &html::Chapter| -> Option<[u8; 4]> {
            ch.blocks
                .iter()
                .flat_map(|b| b.runs.iter())
                .find_map(|r| r.style.color.map(|c| c.to_array()))
        };
        let (c_kf8, c_mobi) = (col(&ch_kf8), col(&ch_mobi));
        r.check(
            "Kindle 私有 @media 严格隔离（amzn-kf8 / amzn-mobi）",
            c_kf8 == Some([255, 0, 0, 255]) && c_mobi == Some([0, 255, 0, 255]),
            format!("kf8={c_kf8:?} mobi={c_mobi:?}"),
        );

        // Mobi7 老引擎的呈现属性必须落到排版树：字号档位 / 颜色 / 对齐 / 段前空白 / 首行缩进
        let mhtml = "<html><body>\
             <p height=\"1em\" width=\"2em\" align=\"center\">\
             <font size=\"5\" color=\"#3366ff\"><b>私有语义</b></font></p>\
             <p height=\"0pt\" width=\"0pt\">紧跟的正文段落</p></body></html>";
        let meng = css::Engine::build(&kcfg, &[], None);
        let mch = html::parse_chapter(mhtml, "", "t", &meng, &kopts);
        let head = mch.blocks.first().cloned();
        let body = mch.blocks.get(1).cloned();
        let head_font = head
            .as_ref()
            .and_then(|b| b.runs.iter().find(|r| !r.text.trim().is_empty()))
            .map(|r| (r.style.font_px, r.style.bold, r.style.color.map(|c| c.to_array())));
        let ok_attr = match (&head, &body, head_font) {
            (Some(h), Some(bd), Some((px, bold, color))) => {
                h.align == html::Align::Center
                    && (h.indent_em - 2.0).abs() < 0.05
                    && (h.margin_top_em - 1.0).abs() < 0.05
                    && bold
                    && color == Some([0x33, 0x66, 0xff, 255])
                    && px > kopts.base_px + 2.0
                    && bd.margin_top_em < 0.05
                    && bd.indent_em < 0.05
            }
            _ => false,
        };
        r.check(
            "Mobi7 呈现属性进入排版树（size/color/b/align/height/width）",
            ok_attr,
            format!(
                "head={:?} body_indent={:?}",
                head.as_ref().map(|b| (b.align, b.indent_em, b.margin_top_em)),
                body.as_ref().map(|b| (b.indent_em, b.margin_top_em))
            ),
        );

        // 格式层登记的虚拟资源必须能被 EPUB 那套收集器读到：CSS → manifest，@font-face → 字体，<img> → 图片块
        let mut bld = crate::formats::Builder::new("MOBI", "合成样本".to_string());
        bld.media(css::MediaProfile::KindleKf8);
        bld.chapter(
            "第一章",
            0,
            "<html><body><p class=\"k\">正文</p>\
             <div><img src=\"res/img/00001.jpg\"></div></body></html>",
        );
        bld.document(
            "res/style0001.css",
            "text/css",
            b"@font-face { font-family:\"songti\"; src: url(\"fonts/a.ttf\") }\n\
              p.k { color: #123456; font-weight: bold }"
                .to_vec(),
        );
        // 真实字体文件：系统里有就验证「字体可用」，没有就只验证路径解析不崩
        let ttf = std::fs::read("C:\\Windows\\Fonts\\consola.ttf").unwrap_or_default();
        let has_ttf = !ttf.is_empty();
        if has_ttf {
            bld.document("res/fonts/a.ttf", "application/x-font-ttf", ttf);
        }
        bld.asset("res/img/00001.jpg", vec![0xff, 0xd8, 0xff, 0xd9]);
        let flat = match bld.finish(Path::new("synthetic.mobi")) {
            Ok(f) => f,
            Err(e) => {
                r.check("Kindle 内核合成样本构建", false, e);
                return finish(r);
            }
        };
        let mut bk = crate::book::Book::Flat(flat);
        let sheets_raw = crate::bg::collect_css(&mut bk);
        let (faces, bad) = crate::bg::collect_fonts(&mut bk, &sheets_raw);
        let img_ok = {
            let sh = Arc::new(css::parse_sheet_for(&sheets_raw[0].1, css::MediaProfile::KindleKf8));
            let eng = css::Engine::build(&kcfg, &[sh], None);
            let bytes = bk.read_file("ch0").unwrap_or_default();
            let text = util::decode_text(&bytes);
            let ch = html::parse_chapter(&text, "", "第一章", &eng, &kopts);
            let img = ch.blocks.iter().find_map(|b| b.image.clone());
            let styled = ch
                .blocks
                .iter()
                .flat_map(|b| b.runs.iter())
                .find(|r| !r.text.trim().is_empty())
                .map(|r| (r.style.bold, r.style.color.map(|c| c.to_array())));
            (img.map(|i| i.src).unwrap_or_default(), styled)
        };
        r.check(
            "扁平书 CSS 登记进 manifest 并可被收集",
            sheets_raw.len() == 1 && bk.manifest().len() == 1 + usize::from(has_ttf),
            format!(
                "css={} manifest={}",
                sheets_raw.len(),
                bk.manifest().len()
            ),
        );
        r.check(
            "扁平书 @font-face 内嵌字体可加载",
            if has_ttf {
                faces.len() == 1 && bad == 0
            } else {
                faces.is_empty() && bad == 1
            },
            format!(
                "faces={} bad={} system_ttf={}",
                faces.len(),
                bad,
                if has_ttf { "有" } else { "无" }
            ),
        );
        // `<mbp:pagebreak/>` 必须是真的分页点：标记落在块上，且排版后页数明显变多
        let phtml = "<html><body><p>第一段</p><p>第二段</p>\
                     <mbp:pagebreak/><p>分页之后</p><p>继续</p></body></html>";
        let pch = html::parse_chapter(phtml, "", "t", &meng, &kopts);
        let brk_at = pch.blocks.iter().position(|b| b.page_break_before);
        let brk_text = brk_at
            .and_then(|i| pch.blocks.get(i))
            .map(|b| b.plain_text())
            .unwrap_or_default();
        let ctx = egui::Context::default();
        let doc_plain = build(&ctx, &html::parse_chapter(
            "<html><body><p>第一段</p><p>第二段</p><p>分页之后</p><p>继续</p></body></html>",
            "", "t", &meng, &kopts,
        ), 1);
        let pages_plain = doc_plain.pages.len();
        let pages_brk = build(&ctx, &pch, 1).pages.len();
        r.check(
            "mbp:pagebreak 产生真实分页（Mobi7 私有语义）",
            brk_at.is_some() && brk_text.contains("分页之后") && pages_brk > pages_plain,
            format!("break_block={brk_at:?} text={brk_text:?} pages {pages_plain} → {pages_brk}"),
        );
        // CSS `page-break-before: always`（Kindle KF8 的卷首/篇首）同样必须真分页
        let sh_brk = Arc::new(css::parse_sheet_for(
            "p.brk { page-break-before: always }",
            css::MediaProfile::KindleKf8,
        ));
        let beng = css::Engine::build(&kcfg, &[sh_brk], None);
        // 长段落才能确保「至少一页」的内容量，短句在 760x640 里凑不出分页
        let filler: String = "测".repeat(400);
        let chtml = format!(
            "<html><body><p>{filler}</p><p class=\"brk\">乙</p><p>{filler}</p></body></html>"
        );
        let cch = html::parse_chapter(&chtml, "", "t", &beng, &kopts);
        let cbrk = cch.blocks.iter().position(|b| b.page_break_before);
        let cbrk_text = cbrk
            .and_then(|i| cch.blocks.get(i))
            .map(|b| b.plain_text())
            .unwrap_or_default();
        let cpages = build(&ctx, &cch, 1).pages.len();
        let npages = build(&ctx, &html::parse_chapter(
            &format!("<html><body><p>{filler}</p><p>乙</p><p>{filler}</p></body></html>"),
            "", "t", &beng, &kopts,
        ), 1).pages.len();
        r.check(
            "CSS page-break-before 产生真实分页（KF8 卷首/篇首）",
            cbrk.is_some() && cbrk_text.contains('乙') && cpages > npages,
            format!("brk={cbrk:?} text={cbrk_text:?} pages {npages} → {cpages}"),
        );
        r.check(
            "扁平书正文样式与图片进入排版树",
            img_ok.0 == "res/img/00001.jpg"
                && img_ok
                    .1
                    .map(|(b, c)| b && c == Some([0x12, 0x34, 0x56, 255]))
                    .unwrap_or(false),
            format!("img={:?} styled={:?}", img_ok.0, img_ok.1),
        );
    }

    // ---------- 5. 多格式阅读与 .lnk 快捷方式（0.3.0 新增） ----------
    multi_format(&mut r, &ctx);

    r.line("");
    r.line(format!(
        "总计: {} 项，通过 {}，失败 {}，耗时 {:.0} ms",
        r.fails + count_pass(&r.out),
        count_pass(&r.out),
        r.fails,
        t_all.elapsed().as_secs_f64() * 1000.0
    ));
    finish(r)
}

// ------------------------------------------------------- 多格式与快捷方式自检

/// 样本落地目录：默认 `%TEMP%\epubrust_samples`，可用 `EPUBRUST_SAMPLE_DIR` 指定。
fn sample_dir() -> std::path::PathBuf {
    if let Ok(d) = std::env::var("EPUBRUST_SAMPLE_DIR") {
        if !d.trim().is_empty() {
            return std::path::PathBuf::from(d);
        }
    }
    std::env::temp_dir().join("epubrust_samples")
}

/// 多格式链路自检：格式清单 → 未支持格式提示 → 真实样本生成 → 逐格式打开 + 分页。
///
/// 这里刻意不复用 EPUB 分支的任何结果：每种新增格式都重新走一次
/// `book::Book::open` → `formats::*` → `html::parse_chapter` → `pagination::build_doc`，
/// 和阅读器实际打开时是同一条路径，只是把渲染换成了单/双栏各排一次。
fn multi_format(r: &mut Report, ctx: &egui::Context) {
    r.line("");
    r.line("== 四种格式阅读与 .lnk 快捷方式（0.3.4） ==");

    // ---------- 5.1 支持格式清单 ----------
    let want = ["epub", "txt", "mobi", "azw3"];
    let missing: Vec<&str> = want
        .iter()
        .copied()
        .filter(|e| !crate::book::SUPPORTED_EXTS.contains(e))
        .collect();
    r.check(
        "支持格式清单（4 种 + .lnk）",
        missing.is_empty(),
        if missing.is_empty() {
            format!("{} 个扩展名全部在册", want.len())
        } else {
            format!("缺失 {missing:?}")
        },
    );

    // ---------- 5.2 仍不支持的格式要给出中文原因 ----------
    let pending = ["azw", "kfx", "lit"];
    let mut pending_ok = true;
    let mut pending_detail = String::new();
    for ext in pending {
        match crate::book::unsupported_hint(ext) {
            Some(h) if !h.trim().is_empty() => pending_detail.push_str(&format!("{ext}:{h}；")),
            _ => {
                pending_ok = false;
                pending_detail.push_str(&format!("{ext}:<无原因>；"));
            }
        }
    }
    r.check(
        "仍不支持格式（AZW/KFX/LIT）有中文原因",
        pending_ok,
        pending_detail,
    );

    // ---------- 5.3 真实样本生成 ----------
    let dir = sample_dir();
    let t = Instant::now();
    let samples = crate::samples::build_all(&dir);
    let gen_ms = t.elapsed().as_secs_f64() * 1000.0;
    let labels: Vec<&str> = samples.iter().map(|s| s.label).collect();
    r.check(
        "支持格式真实样本生成",
        samples.len() >= 4,
        format!(
            "{:.1} ms，{} 个样本 [{}] → {}",
            gen_ms,
            samples.len(),
            labels.join(" "),
            dir.display()
        ),
    );

    // ---------- 5.4 逐格式真实打开 + 排版 ----------
    let cfg = css::StyleConfig::default();
    let eng = css::Engine::build(&cfg, &[], None);
    let popts = html::ParseOpts::default();
    let mut all_ok = true;
    let mut total_pages = 0usize;
    for s in &samples {
        let t = Instant::now();
        let mut book = match crate::book::Book::open(&s.path) {
            Ok(b) => b,
            Err(e) => {
                all_ok = false;
                r.check(
                    &format!("{} 打开与阅读", s.label),
                    false,
                    format!("打开失败：{e}"),
                );
                continue;
            }
        };
        let open_ms = t.elapsed().as_secs_f64() * 1000.0;
        let format = book.format_name();
        let title = book.title().to_string();
        let spine_n = book.spine_len();
        let mut toc_n = 0usize;
        for e in book.toc() {
            e.walk(&mut |_| toc_n += 1);
        }
        // 首章：解析成 Block 后单/双栏各排一次，确认走的是同一条排版管线
        let href0 = book.spine().first().cloned().unwrap_or_default();
        let text = book
            .read_file(&href0)
            .map(|b| util::decode_text(&b))
            .unwrap_or_default();
        let ctitle = book.chapter_title(0);
        let ch = html::parse_chapter(&text, &util::parent_dir(&href0), &ctitle, &eng, &popts);
        let blocks = ch.blocks.len();
        let d1 = build(ctx, &ch, 1);
        let d2 = build(ctx, &ch, 2);
        total_pages += d1.pages.len() + d2.pages.len();
        let ok = spine_n > 0
            && !title.trim().is_empty()
            && blocks > 0
            && !d1.pages.is_empty()
            && !d2.pages.is_empty();
        if !ok {
            all_ok = false;
        }
        r.check(
            &format!("{} 打开与阅读", s.label),
            ok,
            format!(
                "{:.1} ms，格式 {}，书名《{}》，章节 {}，目录 {} 条，首章「{}」{} 块，单栏 {} 页 / 双栏 {} 页",
                open_ms,
                format,
                title,
                spine_n,
                toc_n,
                ctitle,
                blocks,
                d1.pages.len(),
                d2.pages.len()
            ),
        );
    }
    r.check(
        "支持格式全部可打开并排版",
        all_ok,
        format!(
            "{} 个样本，累计单/双栏 {} 页",
            samples.len(),
            total_pages
        ),
    );

    // ---------- 5.5 .lnk 快捷方式：解析后按目标扩展名走同一流程 ----------
    let lnk_path = dir.join("sample_txt.lnk");
    match crate::book::Book::open(&lnk_path) {
        Ok(mut b) => {
            let fmt = b.format_name();
            let title = b.title().to_string();
            let spine_n = b.spine_len();
            let href0 = b.spine().first().cloned().unwrap_or_default();
            let text = b
                .read_file(&href0)
                .map(|x| util::decode_text(&x))
                .unwrap_or_default();
            let lnk_ok = fmt == "TXT" && spine_n > 0 && !text.trim().is_empty();
            r.check(
                ".lnk 快捷方式解析并打开目标",
                lnk_ok,
                format!(
                    "{} → 目标格式 {}，书名《{}》，章节 {}，首章 {} 字",
                    lnk_path.display(),
                    fmt,
                    title,
                    spine_n,
                    text.chars().count()
                ),
            );
            // 与直接打开目标的一致性
            let direct = crate::book::Book::open(&dir.join("sample.txt"));
            let same = match direct {
                Ok(mut d) => {
                    let dh = d.spine().first().cloned().unwrap_or_default();
                    let dt = d
                        .read_file(&dh)
                        .map(|x| util::decode_text(&x))
                        .unwrap_or_default();
                    dt == text
                }
                Err(_) => false,
            };
            r.check(
                ".lnk 与直接打开目标结果一致",
                same,
                if same {
                    "首章正文逐字相同".to_string()
                } else {
                    "首章正文不同".to_string()
                },
            );
        }
        Err(e) => {
            r.check(".lnk 快捷方式解析并打开目标", false, format!("打开失败：{e}"));
        }
    }

    // ---------- 5.5b 拖放入口（handle_dropped → pick_book_from_drop）也必须接受 .lnk ----------
    let dropped = crate::app::pick_book_from_drop(&[lnk_path.clone()]);
    let drop_ok = matches!(&dropped, Ok(p) if crate::lnk::is_lnk(p));
    r.check(
        "拖放 .lnk 快捷方式被接受（handle_dropped 入口）",
        drop_ok,
        match &dropped {
            Ok(p) => format!(
                "{} 通过拖放判定，打开时按目标真实格式解析",
                p.display()
            ),
            Err(e) => format!("拖放被拒绝：{e}"),
        },
    );

    // ---------- 5.6 未知后缀按纯文本处理（0.4.5 起不再卡在四后缀白名单） ----------
    // 非标准后缀的「真文本」应能打开；真二进制仍要明确拒绝，不能崩。
    let bogus = dir.join("sample_unsupported.xyz");
    let _ = std::fs::write(&bogus, "第三章 日志文本\n本章内容：纯文本可打开。");
    let text_res = crate::book::Book::open(&bogus);
    let text_ok = matches!(&text_res, Ok(_));
    r.check(
        "未知后缀的纯文本按 TXT 打开",
        text_ok,
        match &text_res {
            Ok(b) => format!("已按 {} 打开", b.format_name()),
            Err(e) => format!("被拒绝：{e}"),
        },
    );
    let bin = dir.join("sample_binary.xyz");
    let _ = std::fs::write(&bin, b"\x00\x01\x02\x03\xff\xfe\x00\x01binary\x00\x02");
    let bin_res = crate::book::Book::open(&bin);
    let bin_ok = matches!(&bin_res, Err(e) if !e.trim().is_empty());
    r.check(
        "未知后缀的二进制明确拒绝且不崩溃",
        bin_ok,
        match bin_res {
            Err(e) => e,
            Ok(_) => "二进制居然被当成文本打开".to_string(),
        },
    );
}

// ------------------------------------------------------------------ 开发诊断

/// 诊断入口：打印书内 CSS 收集 / 解析结果与章节实际计算样式。
pub fn diag(path: &Path) -> i32 {
    let mut out = String::new();

    let mut epub = match Epub::open(path) {
        Ok(e) => e,
        Err(e) => {
            println!("打开 EPUB 失败: {e}");
            return 1;
        }
    };
    out.push_str(&format!(
        "EPUB: {}\nspine={} manifest={} title={}\n",
        epub.path,
        epub.spine.len(),
        epub.manifest.len(),
        epub.title
    ));

    // 设置实际读到的值
    let (s, warn) = Settings::load();
    out.push_str(&format!(
        "settings: mode={} embedded_css={} embedded_fonts={} font_scale={} para_gap={} indent_em={} align={} ignore(m/l/f)={}/{}/{}\nwarn={:?}\n",
        s.style.mode,
        s.style.embedded_css,
        s.style.embedded_fonts,
        s.style.font_scale,
        s.style.para_gap,
        s.style.indent_em,
        s.style.align,
        s.style.ignore_margins,
        s.style.ignore_line_height,
        s.style.ignore_font_size,
        warn
    ));

    let css_items: Vec<String> = epub
        .manifest
        .iter()
        .filter(|(_, pt, m)| {
            m.eq_ignore_ascii_case("text/css") || pt.to_ascii_lowercase().ends_with(".css")
        })
        .map(|(id, pt, m)| format!("{id} -> {pt} ({m})"))
        .collect();
    out.push_str(&format!("manifest CSS 项 {}: {:?}\n", css_items.len(), css_items));

    let sources = crate::bg::collect_css(&mut epub);
    out.push_str(&format!("collect_css 返回 {} 张样式表\n", sources.len()));
    let mut sheets: Vec<Arc<css::Sheet>> = Vec::new();
    for (sp, text) in &sources {
        let sh = Arc::new(css::parse_sheet(text));
        let mut rules: Vec<String> = Vec::new();
        let _ = &mut rules;
        out.push_str(&format!(
            "  [{sp}] {} 字节 / {} 字符, 解析规则 {} 条\n",
            text.len(),
            text.chars().count(),
            sh.len()
        ));
        out.push_str(&format!(
            "    头部: {:?}\n",
            text.chars().take(160).collect::<String>().replace('\n', " ")
        ));
        sheets.push(sh);
    }

    let cfg = css::StyleConfig::default();
    let eng = css::Engine::build(&cfg, &sheets, None);
    out.push_str(&format!(
        "Engine: mode={:?} rule_count={} (含 UA 表)\n",
        eng.mode(),
        eng.rule_count()
    ));

    let mk = |tag: &str, cls: &[&str]| {
        let mut e = css::Elem::default();
        e.tag = tag.to_string();
        e.classes = cls.iter().map(|s| s.to_string()).collect();
        e
    };
    let dump = |name: &str, st: &css::Style| -> String {
        format!(
            "  {name}: font={:.1} bold={} line={:.2} indent={:.2} mt={:.2} mb={:.2} padL={:.2} align={} colcor={:?} bg={:?} border={} keep={} w={:?}\n",
            st.font_px,
            st.bold,
            st.line_ratio,
            st.indent_em,
            st.margin_top_em,
            st.margin_bottom_em,
            st.padding_left_em,
            st.align,
            st.color,
            st.background,
            st.border,
            st.keep_next,
            st.width_pct
        )
    };

    let body = mk("body", &[]);
    let mut st_body = css::Style::default();
    eng.apply(std::slice::from_ref(&body), &mut st_body);
    out.push_str("计算样式验证:\n");
    out.push_str(&dump("body", &st_body));

    let h1 = mk("h1", &["thread-title"]);
    let mut st_h1 = css::Style::inherit(&st_body);
    eng.apply(&[body.clone(), h1.clone()], &mut st_h1);
    out.push_str(&dump("[body h1.thread-title]", &st_h1));

    let post = mk("div", &["post"]);
    let mut st_post = css::Style::inherit(&st_body);
    eng.apply(&[body.clone(), post.clone()], &mut st_post);
    out.push_str(&dump("[body div.post]", &st_post));

    let phead = mk("p", &["post-head"]);
    let mut st_head = css::Style::inherit(&st_post);
    eng.apply(&[body.clone(), post.clone(), phead.clone()], &mut st_head);
    out.push_str(&dump("[body div.post p.post-head]", &st_head));

    let ptx = mk("p", &["tx"]);
    let mut st_tx = css::Style::inherit(&st_post);
    eng.apply(&[body.clone(), post.clone(), ptx.clone()], &mut st_tx);
    out.push_str(&dump("[body div.post p.tx]", &st_tx));

    let pimg = mk("p", &["tx", "img-p"]);
    let mut st_img = css::Style::inherit(&st_post);
    eng.apply(&[body.clone(), post.clone(), pimg.clone()], &mut st_img);
    out.push_str(&dump("[body div.post p.tx.img-p]", &st_img));

    let divq = mk("div", &["quote"]);
    let mut st_q = css::Style::inherit(&st_post);
    eng.apply(&[body.clone(), post.clone(), divq.clone()], &mut st_q);
    out.push_str(&dump("[body div.post div.quote]", &st_q));

    let spanf = mk("span", &["floor"]);
    let mut st_f = css::Style::inherit(&st_head);
    eng.apply(&[body.clone(), post.clone(), phead.clone(), spanf.clone()], &mut st_f);
    out.push_str(&dump("[... span.floor]", &st_f));

    // 章节实际块
    let popts = html::ParseOpts::default();
    for ci in [0usize, 1usize] {
        if ci >= epub.spine.len() {
            continue;
        }
        let href = epub.spine[ci].clone();
        let Some(bytes) = epub.read_file(&href) else {
            continue;
        };
        let text = util::decode_text(&bytes);
        let raw = html::extract_style_text(&text);
        let sheet = if raw.trim().is_empty() {
            None
        } else {
            Some(Arc::new(css::parse_sheet(&raw)))
        };
        let title = epub.chapter_title(ci);
        let e2 = css::Engine::build(&cfg, &sheets, sheet);
        let ch = html::parse_chapter(&text, &util::parent_dir(&href), &title, &e2, &popts);
        out.push_str(&format!(
            "\n== 章节 {ci} {href} blocks={} heading={:?}\n",
            ch.blocks.len(),
            ch.heading
        ));
        // Doc 级落地结果：绘制层真正读取的版心 / 页面底色 / 装饰盒 / 楼号头像。
        // 这几项是「CSS 解析了但页面还是满宽平铺」的直接判据。
        let dctx = egui::Context::default();
        let doc = build(&dctx, &ch, 1);
        let lead_n = doc
            .segs
            .iter()
            .filter(|s| s.lead.is_some())
            .count();
        out.push_str(&format!(
            "   Doc: margin_left={:.1} margin_right={:.1} col_width={:.1} page_bg={:?} boxes={} lead_segs={}\n",
            doc.margin_left,
            doc.margin_right,
            doc.col_width,
            doc.page_bg.map(|c| format!("#{:02x}{:02x}{:02x}", c.r(), c.g(), c.b())),
            doc.boxes.len(),
            lead_n
        ));
        // 逐段落地数据 + 重叠 / 盒越界扫描：
        // 用于定位「第 1 章行内串字」到底是片段重叠、行高不足，还是装饰盒被页边裁掉。
        if ci == 1 {
            let col_h = doc.pages.first().map(|p| p.y1 - p.y0).unwrap_or(0.0);
            let brief = |s: &pagination::Seg| -> String {
                match &s.kind {
                    pagination::SegKind::Text { galley, .. } => {
                        galley.text().chars().take(14).collect::<String>().replace('\n', " ")
                    }
                    pagination::SegKind::Image { path, .. } => format!("<img {path}>"),
                    pagination::SegKind::Rule => "<rule>".to_string(),
                }
            };
            out.push_str("  -- seg 前 90 段（block/y/h/indent/lead/text）--\n");
            for (i, s) in doc.segs.iter().enumerate().take(90) {
                out.push_str(&format!(
                    "   s{i:03} b{:03} y={:8.2} h={:6.2} ind={:6.2} lead=[{}] | {}\n",
                    s.block,
                    s.y,
                    s.height,
                    s.indent,
                    s.lead
                        .as_ref()
                        .map(|l| format!(
                            "{:.1}x{:.1} dx={:.1} dy={:.1} {}",
                            l.size.x, l.size.y, l.dx, l.dy, l.path
                        ))
                        .unwrap_or_default(),
                    brief(s)
                ));
            }
            // 垂直重叠：前一段底部越过下一段顶部
            let mut ov = 0usize;
            let mut ovs: Vec<String> = Vec::new();
            for w in doc.segs.windows(2) {
                let over = w[0].bottom() - w[1].y;
                if over > 0.5 {
                    ov += 1;
                    if ovs.len() < 12 {
                        ovs.push(format!(
                            "b{}->b{} 重叠{:.2}px 「{}」/「{}」",
                            w[0].block,
                            w[1].block,
                            over,
                            brief(&w[0]),
                            brief(&w[1])
                        ));
                    }
                }
            }
            out.push_str(&format!("   seg 垂直重叠对数={ov} 样本={ovs:?}\n"));
            // 装饰盒越界：盒矩形超出所在页的上下边界（上下边框会被页面裁掉）
            let mut over_box = 0usize;
            let mut ovb: Vec<String> = Vec::new();
            for br in &doc.boxes {
                let top_page = br.page as f32 * col_h;
                let bot_page = top_page + col_h;
                let up = top_page - br.rect.top();
                let dn = br.rect.bottom() - bot_page;
                if up > 0.5 || dn > 0.5 {
                    over_box += 1;
                    if ovb.len() < 12 {
                        ovb.push(format!(
                            "p{} top={:.1} bot={:.1} 越界上={:.1} 下={:.1} first={} last={} b_top={} b_bottom={} bg={}",
                            br.page,
                            br.rect.top(),
                            br.rect.bottom(),
                            up,
                            dn,
                            br.first,
                            br.last,
                            br.facts.b_top.is_some(),
                            br.facts.b_bottom.is_some(),
                            br.facts.bg.is_some()
                        ));
                    }
                }
            }
            out.push_str(&format!(
                "   装饰盒越界数={over_box}/{} 样本={ovb:?}\n",
                doc.boxes.len()
            ));
            // 盒分类统计：跨页盒（分段盒）会导致上下边框分别落到两页，是「卡片缺上下边」的根因。
            let split = doc.boxes.iter().filter(|br| !br.first || !br.last).count();
            let with_bg = doc.boxes.iter().filter(|br| br.facts.bg.is_some()).count();
            let with_top = doc.boxes.iter().filter(|br| br.facts.b_top.is_some()).count();
            let with_bot = doc.boxes.iter().filter(|br| br.facts.b_bottom.is_some()).count();
            out.push_str(&format!(
                "   装饰盒分类: 总数={} 跨页分段={} 带背景={} 带上边={} 带下边={}\n",
                doc.boxes.len(),
                split,
                with_bg,
                with_top,
                with_bot
            ));
            // 跨页分段盒样本：高度接近页高说明是「内容本身就超过一页」的容器盒（无法整块保页），
            // 高度远小于页高则说明整块保页逻辑没覆盖到这类盒（应继续修）。
            let mut sp: Vec<String> = Vec::new();
            for br in doc.boxes.iter().filter(|br| !br.first || !br.last) {
                if sp.len() < 8 {
                    sp.push(format!(
                        "p{} h={:.1} first={} last={} b_top={} b_bot={}",
                        br.page,
                        br.rect.height(),
                        br.first,
                        br.last,
                        br.facts.b_top.is_some(),
                        br.facts.b_bottom.is_some()
                    ));
                }
            }
            out.push_str(&format!("   跨页盒样本={sp:?} col_h={col_h:.1}\n"));
            // 行内小图（头像）与文字的重叠：图片底越过本段底部 / 越过下一段顶部即视为压字。
            let mut lead_over = 0usize;
            let mut lead_bad: Vec<String> = Vec::new();
            for (i, s) in doc.segs.iter().enumerate() {
                let Some(ld) = &s.lead else { continue };
                let lb = s.y + ld.dy + ld.size.y;
                let next_y = doc.segs.get(i + 1).map(|n| n.y).unwrap_or(f32::MAX);
                let over_self = lb - s.bottom();
                let over_next = lb - next_y;
                if over_self > 0.5 || over_next > 0.5 {
                    lead_over += 1;
                    if lead_bad.len() < 8 {
                        lead_bad.push(format!(
                            "s{i:03} 图{:.1}px 段高{:.1} 溢段{:.2} 压下一段{:.2} {}",
                            ld.size.y, s.height, over_self, over_next, ld.path
                        ));
                    }
                }
            }
            out.push_str(&format!(
                "   头像压字数={lead_over} 样本={lead_bad:?}\n"
            ));
        }
        for (i, b) in ch.blocks.iter().enumerate().take(26) {
            let t: String = b.plain_text().chars().take(28).collect();
            out.push_str(&format!(
                "  #{i} {:?} align={:?} just={} ind={:.2} mt={:.2} mb={:.2} padL={:.2} font={:.1} lh={:.2} img={} | {}\n",
                b.kind,
                b.align,
                b.justify,
                b.indent_em,
                b.margin_top_em,
                b.margin_bottom_em,
                b.padding_left_em,
                b.font_px,
                b.line_ratio,
                b.image.is_some(),
                t.replace('\n', " ")
            ));
        }
    }

    let out_path = std::env::var("EPUBRUST_DIAG_OUT")
        .ok()
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("epubrust_diag.txt"));
    let _ = std::fs::write(&out_path, &out);
    println!("diag written: {}", out_path.display());
    0
}

/// 固定版式诊断：`--fixed <file.epub>`
///
/// 「文字浮在图片上」这类整页图文书，一旦被当成流式文本排版就会错位。
/// 这个入口逐章打印识别结果（页面尺寸 / 图片数 / 文字数 / 旋转片段），
/// 并列出首个固定页的文字坐标，用来核对还原坐标是否与原书一致。
pub fn fixed(path: &Path) -> i32 {
    let mut epub = match Epub::open(path) {
        Ok(e) => e,
        Err(e) => {
            println!("打开失败: {e}");
            return 2;
        }
    };
    let sources = crate::bg::collect_css(&mut epub);
    let texts: Vec<&str> = sources.iter().map(|(_, t)| t.as_str()).collect();
    let mini = crate::fixed::MiniCss::parse(&texts);
    println!(
        "spine {} 章，样式表 {} 份，MiniCss 类 {} 条",
        epub.spine.len(),
        sources.len(),
        mini.len()
    );

    let mut fixed_pages = 0usize;
    let mut detail_printed = false;
    for idx in 0..epub.spine.len() {
        let href = epub.spine[idx].clone();
        let Some(bytes) = epub.read_file(&href) else {
            println!("章 {idx:3} 读取失败：{href}");
            continue;
        };
        let text = util::decode_text(&bytes);
        let base = util::parent_dir(&href);
        let rough = crate::bg::looks_fixed_page(&text);
        let page = crate::fixed::extract(&text, &base, &mini);
        match (page, rough) {
            (Some(p), _) => {
                fixed_pages += 1;
                let imgs = p.image_paths();
                let mut n_text = 0usize;
                let mut n_rot = 0usize;
                let mut first_text = String::new();
                for it in &p.items {
                    if let crate::fixed::FixedItem::Text(t) = it {
                        n_text += 1;
                        if t.angle.abs() > 0.002 {
                            n_rot += 1;
                        }
                        if first_text.is_empty() {
                            first_text = t.text.chars().take(24).collect();
                        }
                    }
                }
                println!(
                    "章 {idx:3} FIXED {:.1}x{:.1} items={} 图={} 文字={} 旋转={} 首段={:?}",
                    p.width,
                    p.height,
                    p.items.len(),
                    imgs.len(),
                    n_text,
                    n_rot,
                    first_text
                );
                if !detail_printed && n_text > 0 {
                    detail_printed = true;
                    println!("  坐标样本（页面逻辑坐标，左上角原点）：");
                    let mut shown = 0;
                    for it in &p.items {
                        if let crate::fixed::FixedItem::Text(t) = it {
                            println!(
                                "    ({:7.1},{:7.1}) fs={:5.1} ls={:4.2} ang={:+.2} {:?}",
                                t.pos.x,
                                t.pos.y,
                                t.font_px,
                                t.letter_spacing,
                                t.angle,
                                t.text.chars().take(18).collect::<String>()
                            );
                            shown += 1;
                            if shown >= 6 {
                                break;
                            }
                        }
                    }
                }
            }
            (None, true) => println!("章 {idx:3} 有固定版式特征但解析失败：{href}"),
            (None, false) => println!("章 {idx:3} 流式：{href}"),
        }
    }
    println!("\n合计：{} 章中 {} 章按整页版式还原", epub.spine.len(), fixed_pages);
    if fixed_pages == 0 { 1 } else { 0 }
}

/// 版式量化诊断（`epubrust --layout <file.epub>`）。
///
/// 用**当前真实默认设置**（含 `Settings::load` 的迁移结果）和真实书内 CSS 构建
/// `Doc`，把「字号 / 行高 / 段间空隙 / 卡片节奏 / 版心 / 链接 run 颜色」直接打印成
/// 数字。截图只能测到字形墨迹（受抗锯齿和 DPI 缩放影响），而这套数字是排版模型
/// 的真实输出，可与截图互证：截图墨高对不上 → 看 font_px；行距对不上 → 看 line_h；
/// 卡片周期对不上 → 看 box 的 top/bottom 区间。
pub fn layout(path: &Path) -> i32 {
    let mut out = String::new();
    let mut epub = match Epub::open(path) {
        Ok(e) => e,
        Err(e) => {
            println!("打开失败: {e}");
            return 2;
        }
    };
    let (s, _warn) = Settings::load();
    out.push_str(&format!(
        "settings: font_size={:.2} line_spacing={:.3} margin={:.1} columns={} column_gap={:.1} style_mode={:?}\n",
        s.font_size, s.line_spacing, s.margin, s.columns, s.column_gap, s.style.mode
    ));
    // 窗口几何按 app.rs 常量还原（1600x900 屏 / 窗口 1584x861 的实测值）
    let (win_w, win_h) = (1584.0f32, 861.0f32);
    let (top_bar, bottom_bar, gutter) = (34.0f32, 22.0f32, 16.0f32);
    let usable_w = win_w - 2.0 * s.margin - gutter;
    let usable_h = (win_h - top_bar - bottom_bar) - 12.0 - 6.0;
    let cols = if s.columns >= 2 && usable_w >= 620.0 {
        s.columns
    } else {
        1
    };
    let gap = s.column_gap;
    let col_w = ((usable_w - gap * cols.saturating_sub(1) as f32) / cols as f32).max(60.0);
    let col_h = usable_h.max(60.0);
    out.push_str(&format!(
        "geometry: usable={usable_w:.1}x{usable_h:.1} cols={cols} col_w={col_w:.1} col_h={col_h:.1}\n"
    ));

    let sources = crate::bg::collect_css(&mut epub);
    let sheets: Vec<Arc<css::Sheet>> = sources
        .iter()
        .map(|(_, t)| Arc::new(css::parse_sheet(t)))
        .collect();
    let cfg = css::StyleConfig::default();
    let eng = css::Engine::build(&cfg, &sheets, None);
    // 与 bg.rs 一致：解析参数由样式配置 + 用户行距推出（行距 = line_spacing/1.45 缩放）
    let popts = html::ParseOpts::from_config(&cfg, s.line_spacing);
    let st = TextStyle {
        font_size: s.font_size,
        line_spacing: s.line_spacing,
        margin: s.margin,
        column_gap: s.column_gap,
        columns: cols,
    };
    out.push_str(&format!(
        "parse: base_px={:.2} line_scale={:.4} style_scale={:.4} 正文行高≈{:.2}px\n",
        popts.base_px,
        popts.line_scale,
        st.style_scale(),
        popts.base_px * 1.12 * st.style_scale() * (1.62 * popts.line_scale)
    ));
    let colors = theme::by_index(s.theme).colors();
    out.push_str(&format!(
        "colors: fg={:?} link={:?}\n",
        colors.fg, colors.link
    ));
    let ctx = egui::Context::default();
    for idx in 0..epub.spine.len().min(3) {
        let href = epub.spine[idx].clone();
        let Some(bytes) = epub.read_file(&href) else {
            continue;
        };
        let text = util::decode_text(&bytes);
        let base = util::parent_dir(&href);
        let title = epub.chapter_title(idx);
        let t_parse = std::time::Instant::now();
        let ch = html::parse_chapter(&text, &base, &title, &eng, &popts);
        out.push_str(&format!(
            "  [timing] 章 {idx} 解析耗时={}ms text={}KB\n",
            t_parse.elapsed().as_millis(),
            text.len() / 1024
        ));
        // 超大章：只诊断第一片（与阅读器一致按块分片），否则整章排版要按分钟计
        if ch.blocks.len() > crate::bg::CHUNK_BLOCKS {
            let t0 = std::time::Instant::now();
            let doc = pagination::build_doc_range(
                &ctx,
                &ch,
                &st,
                col_w,
                col_h,
                &colors,
                &|_| None,
                0,
                crate::bg::CHUNK_BLOCKS,
            );
            out.push_str(&format!(
                "\n章 {idx} [{title}] blocks={} 分片排版 [{}, {}) 耗时={:.0}ms segs={} pages={} has_more={}\n",
                ch.blocks.len(),
                0,
                crate::bg::CHUNK_BLOCKS,
                t0.elapsed().as_millis(),
                doc.segs.len(),
                doc.pages.len(),
                doc.has_more()
            ));
            continue;
        }
        let doc = pagination::build_doc(&ctx, &ch, &st, col_w, col_h, &colors, &|_| None);
        out.push_str(&format!(
            "\n章 {idx} [{title}] blocks={} segs={} boxes={} pages={} base_px={:.2}\n",
            ch.blocks.len(),
            doc.segs.len(),
            doc.boxes.len(),
            doc.pages.len(),
            ch.base_px
        ));
        out.push_str(&format!(
            "  body: ml={:.1} mr={:.1} doc_col_w={:.1} bg={:?}\n",
            ch.margin_left_px, ch.margin_right_px, doc.col_width, doc.page_bg
        ));
        for (i, b) in ch.blocks.iter().enumerate().take(24) {
            let t: String = b.plain_text().chars().take(20).collect();
            out.push_str(&format!(
                "  #{i} {:?} font={:.2} ratio={:.3} lh={:.2} mt={:.2} mb={:.2} ind={:.2} deco={} | {}\n",
                b.kind,
                b.font_px,
                b.line_ratio,
                b.font_px * b.line_ratio,
                b.margin_top_em,
                b.margin_bottom_em,
                b.indent_em,
                b.deco.is_some(),
                t.replace('\n', " ")
            ));
        }
        // 文本片段序列：段内行高与段间空隙都由这里读出
        out.push_str("  片段(前 26): ");
        for (i, sg) in doc.segs.iter().enumerate().take(26) {
            out.push_str(&format!(
                "[{i} b{} y{:.1} h{:.1}] ",
                sg.block, sg.y, sg.height
            ));
        }
        out.push('\n');
        // 段间空隙分布：>1px 的即为「额外段距」
        let mut zero = 0usize;
        let mut small = 0usize;
        let mut big: Vec<(usize, f32)> = Vec::new();
        for w in doc.segs.windows(2) {
            let g = w[1].y - w[0].bottom();
            if g <= 0.5 {
                zero += 1;
            } else if g <= 2.0 {
                small += 1;
            } else if big.len() < 10 {
                big.push((w[1].block, g));
            }
        }
        out.push_str(&format!(
            "  相邻片段空隙: <=0.5px {zero} 处 / 0.5~2px {small} 处 / >2px 样本 {big:?}\n"
        ));
        // 卡片盒节奏：只看「高度像楼层卡片」的盒子（60~200px），列出盒高与相邻间隙
        let mut cards: Vec<String> = Vec::new();
        let mut card_gaps: Vec<f32> = Vec::new();
        // 全量诊断：所有装饰盒按页相邻，记录 (间隙, 页, 上盒底, 下盒顶, 上盒高)
        let mut all_gaps: Vec<(f32, usize, f32, f32, f32)> = Vec::new();
        let mut prev: Option<(usize, f32, f32)> = None;
        for br in doc.boxes.iter() {
            let h = br.rect.height();
            let top = br.rect.top();
            if let Some((pp, pb, ph)) = prev {
                if pp == br.page {
                    all_gaps.push((top - pb, pp, pb, top, ph));
                    if (60.0..=200.0).contains(&h) && (60.0..=200.0).contains(&ph) {
                        card_gaps.push(top - pb);
                    }
                }
            }
            prev = Some((br.page, br.rect.bottom(), h));
            if cards.len() < 12 {
                cards.push(format!("p{} top{top:.1} h{h:.1}", br.page));
            }
        }
        all_gaps.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
        let tight: Vec<String> = all_gaps
            .iter()
            .take(10)
            .map(|(g, p, pb, pt, ph)| {
                format!("gap={:.1} p{p} 上盒底{pb:.1} h{ph:.1} 下盒顶{pt:.1}", g)
            })
            .collect();
        out.push_str(&format!("  最紧相邻盒(全量): {tight:?}\n"));
        // 页边界贴线诊断：上一页盒底几乎顶到页底、同时下一页盒顶几乎顶到页顶时，
        // 这两条框线在文档坐标里几乎重合，视觉上就是「上下两条线贴在一起」。
        let mut seam: Vec<String> = Vec::new();
        for (pi, p) in doc.pages.iter().enumerate() {
            let bot_gap = doc
                .boxes
                .iter()
                .filter(|b| b.page == pi)
                .map(|b| p.y1 - b.rect.bottom())
                .fold(f32::MAX, f32::min);
            let top_gap = doc
                .boxes
                .iter()
                .filter(|b| b.page == pi + 1)
                .map(|b| b.rect.top() - p.y1)
                .fold(f32::MAX, f32::min);
            if bot_gap < 3.0 && top_gap < 3.0 && seam.len() < 10 {
                let up = doc
                    .boxes
                    .iter()
                    .filter(|b| b.page == pi)
                    .min_by(|a, b| {
                        (p.y1 - a.rect.bottom())
                            .partial_cmp(&(p.y1 - b.rect.bottom()))
                            .unwrap()
                    });
                let dn = doc
                    .boxes
                    .iter()
                    .filter(|b| b.page == pi + 1)
                    .min_by(|a, b| {
                        (a.rect.top() - p.y1)
                            .partial_cmp(&(b.rect.top() - p.y1))
                            .unwrap()
                    });
                let u = up
                    .map(|b| format!("h{:.0} f{} l{}", b.rect.height(), b.first, b.last))
                    .unwrap_or_default();
                let d = dn
                    .map(|b| format!("h{:.0} f{} l{}", b.rect.height(), b.first, b.last))
                    .unwrap_or_default();
                seam.push(format!(
                    "p{pi} 底距{bot_gap:.1} 下页顶距{top_gap:.1} 上盒[{u}] 下盒[{d}]"
                ));
            }
        }
        out.push_str(&format!("  页边界贴线: {seam:?}\n"));
        out.push_str(&format!("  卡片盒(60~200px): {cards:?}\n"));
        // 圆角诊断：确认 border-radius 是否真的进到装饰盒事实里
        let mut radii: Vec<String> = Vec::new();
        for br in doc.boxes.iter() {
            let h = br.rect.height();
            if !(60.0..=200.0).contains(&h) {
                continue;
            }
            if radii.len() >= 10 {
                break;
            }
            radii.push(format!(
                "r={:.1} first={} last={} bt={} bb={} bl={} br={}",
                br.facts.radius_px,
                br.first,
                br.last,
                br.facts.b_top.is_some(),
                br.facts.b_bottom.is_some(),
                br.facts.b_left.is_some(),
                br.facts.b_right.is_some(),
            ));
        }
        out.push_str(&format!("  卡片圆角: {radii:?}\n"));
        out.push_str(&format!(
            "  卡片间隙(同页相邻): {:?}\n",
            card_gaps
                .iter()
                .take(10)
                .map(|v| (*v * 10.0).round() / 10.0)
                .collect::<Vec<f32>>()
        ));
        // 链接 run：确认着色是否真的落到 run 上
        let mut n_link = 0usize;
        let mut chars = 0usize;
        let mut sample: Vec<String> = Vec::new();
        for (bi, b) in ch.blocks.iter().enumerate() {
            for r in &b.runs {
                if r.style.link == 0 {
                    continue;
                }
                n_link += 1;
                chars += r.text.chars().count();
                if sample.len() < 6 {
                    sample.push(format!(
                        "b{bi} \"{}\" color={:?}",
                        r.text.chars().take(24).collect::<String>(),
                        r.style.color
                    ));
                }
            }
        }
        out.push_str(&format!("  链接 run: {n_link} 个 / {chars} 字符 样本={sample:?}\n"));
    }
    let out_path = std::env::var("EPUBRUST_LAYOUT_OUT")
        .ok()
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("epubrust_layout.txt"));
    let _ = std::fs::write(&out_path, &out);
    println!("layout written: {}", out_path.display());
    0
}

/// 列出各章插图段所在 block 与页码（`epubrust --imgmap <file.epub>`）。
/// 交互验证时用输出里的 chapter/block 写入 settings.positions，直接定位到含图页，
/// 避免依赖键盘 / 滚轮合成事件翻页（这些事件在部分会话里无法送达窗口）。
pub fn imgmap(path: &Path) -> i32 {
    let mut epub = match Epub::open(path) {
        Ok(e) => e,
        Err(e) => {
            println!("打开失败: {e}");
            return 2;
        }
    };
    let (s, _warn) = Settings::load();
    let (win_w, win_h) = (1584.0f32, 861.0f32);
    let (top_bar, bottom_bar, gutter) = (34.0f32, 22.0f32, 16.0f32);
    let usable_w = win_w - 2.0 * s.margin - gutter;
    let usable_h = (win_h - top_bar - bottom_bar) - 12.0 - 6.0;
    let cols = if s.columns >= 2 && usable_w >= 620.0 {
        s.columns
    } else {
        1
    };
    let gap = s.column_gap;
    let col_w = ((usable_w - gap * cols.saturating_sub(1) as f32) / cols as f32).max(60.0);
    let col_h = usable_h.max(60.0);

    let sources = crate::bg::collect_css(&mut epub);
    let sheets: Vec<Arc<css::Sheet>> = sources
        .iter()
        .map(|(_, t)| Arc::new(css::parse_sheet(t)))
        .collect();
    let cfg = css::StyleConfig::default();
    let eng = css::Engine::build(&cfg, &sheets, None);
    let popts = html::ParseOpts::from_config(&cfg, s.line_spacing);
    let st = TextStyle {
        font_size: s.font_size,
        line_spacing: s.line_spacing,
        margin: s.margin,
        column_gap: s.column_gap,
        columns: cols,
    };
    let colors = theme::by_index(s.theme).colors();
    let ctx = egui::Context::default();
    let limit: usize = std::env::var("EPUBRUST_IMGMAP_CHAPTERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(8);
    let mut total = 0usize;
    for idx in 0..epub.spine.len().min(limit) {
        let href = epub.spine[idx].clone();
        let Some(bytes) = epub.read_file(&href) else {
            continue;
        };
        let text = util::decode_text(&bytes);
        let base = util::parent_dir(&href);
        let title = epub.chapter_title(idx);
        let ch = html::parse_chapter(&text, &base, &title, &eng, &popts);
        // 只为定位插图所在 block：像素尺寸给一个占位值，避免在无纹理上下文里
        // 逐张解码（尺寸不准只会影响本命令里的页码估算，不影响 block 定位）。
        let doc = pagination::build_doc(&ctx, &ch, &st, col_w, col_h, &colors, &|_| {
            Some((600.0, 400.0))
        });
        let mut head = false;
        for seg in doc.segs.iter() {
            let pagination::SegKind::Image { path: src, size } = &seg.kind else {
                continue;
            };
            if !head {
                println!(
                    "CH {idx} [{title}] blocks={} segs={} pages={}",
                    ch.blocks.len(),
                    doc.segs.len(),
                    doc.pages.len()
                );
                head = true;
            }
            let page = doc
                .pages
                .iter()
                .position(|p| seg.y >= p.y0 - 0.01 && seg.y < p.y1 - 0.01);
            println!(
                "  block={} page={:?} y={:.1} size={:.0}x{:.0} src={}",
                seg.block, page, seg.y, size.x, size.y, src
            );
            total += 1;
            if total >= 40 {
                break;
            }
        }
        if total >= 40 {
            break;
        }
    }
    println!("total images found: {total}");
    0
}

fn count_pass(out: &str) -> usize {
    out.lines().filter(|l| l.starts_with("[PASS]")).count()
}

fn finish(r: Report) -> i32 {
    let out_path = std::env::var("EPUBRUST_SELFTEST_OUT")
        .ok()
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("epubrust_selftest.txt"));
    if let Some(dir) = out_path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(&out_path, &r.out);
    print!("{}", r.out);
    println!("报告已写入: {}", out_path.display());
    if r.fails == 0 { 0 } else { 1 }
}

/// `--raw` 用：导出 MOBI / AZW3 解压后的原始标记文本，供核对解压质量。
pub fn dump_raw(path: &std::path::Path, out: &std::path::Path) -> i32 {
    match crate::formats::palm::raw_markup(path) {
        Ok(text) => {
            if std::fs::write(out, &text).is_err() {
                println!("FAIL 写入失败：{}", out.display());
                return 1;
            }
            println!("OK 原始标记 {} 字节", text.len());
            0
        }
        Err(e) => {
            println!("FAIL {}", e);
            1
        }
    }
}

/// `--html` 用：导出 MOBI / AZW3 / TXT 每章保留的原始 HTML 与资源清单。
///
/// 用途：确认 Kindle 内核是否真正保留了标签结构、图片引用、内嵌 CSS 与字体资源，
/// 而不是又退回纯文本。
pub fn dump_html(path: &std::path::Path, out: &std::path::Path) -> i32 {
    let book = match crate::book::Book::open(path) {
        Ok(b) => b,
        Err(e) => {
            println!("FAIL {}", e);
            return 1;
        }
    };
    let crate::book::Book::Flat(mut f) = book else {
        println!("EPUB 不走 --html");
        return 2;
    };
    let media = match f.media {
        crate::css::MediaProfile::Screen => "screen",
        crate::css::MediaProfile::KindleKf8 => "kf8",
        crate::css::MediaProfile::KindleMobi => "mobi",
    };
    let mut buf = String::new();
    buf.push_str(&format!(
        "# format={} media={} spine={} files={} manifest={}\n",
        f.format,
        media,
        f.spine.len(),
        f.files.len(),
        f.manifest.len()
    ));
    let mut keys: Vec<String> = f.files.keys().cloned().collect();
    keys.sort();
    for k in &keys {
        let n = f.files.get(k).map(|v| v.len()).unwrap_or(0);
        buf.push_str(&format!("# res {} ({} B)\n", k, n));
    }
    for m in &f.manifest {
        buf.push_str(&format!("# man {} | {} | {}\n", m.0, m.1, m.2));
    }
    // 样式表内容直接摆出来，方便核对 Kindle 私有 @media 与 @font-face 是否保留。
    for k in &keys {
        if !k.to_ascii_lowercase().ends_with(".css") {
            continue;
        }
        let css = f
            .read(k)
            .map(|b| String::from_utf8_lossy(&b).to_string())
            .unwrap_or_default();
        // 样式表整份导出：Kindle 书的 @font-face 往往在文件尾部，截断会漏检。
        buf.push_str(&format!("\n##### css {} #####\n{}\n##### end css #####\n", k, css));
    }
    for key in f.spine.clone() {
        let html = f
            .read(&key)
            .map(|b| String::from_utf8_lossy(&b).to_string())
            .unwrap_or_default();
        buf.push_str(&format!("\n===== {} =====\n", key));
        buf.push_str(&html);
        buf.push('\n');
    }
    if std::fs::write(out, buf.as_bytes()).is_err() {
        println!("FAIL 写入失败");
        return 1;
    }
    println!("OK 已导出 {} 字节", buf.len());
    0
}

/// MOBI / AZW3 排版树导出（`--flatlayout <file> <out.txt>`）。
///
/// 与 `--html`（只导出原始章节 HTML）不同，这里跑完整链路：
/// 「容器解析 → 章节 HTML → `html::parse_chapter` 排版树 → 分页」，
/// 用结构化统计核对 Kindle 书的样式、图片、内嵌字体是否**真的进入排版层**，
/// 而不只是停留在标签层面。
pub fn flat_layout(path: &Path, out: &Path) -> i32 {
    let mut book = match crate::book::Book::open(path) {
        Ok(b) => b,
        Err(e) => {
            println!("打开失败: {e}");
            return 2;
        }
    };
    let media = book.media_profile();
    let css_sources = crate::bg::collect_css(&mut book);
    let (faces, bad_faces) = crate::bg::collect_fonts(&mut book, &css_sources);
    let sheets: Vec<Arc<css::Sheet>> = css_sources
        .iter()
        .map(|(_, t)| Arc::new(css::parse_sheet_for(t, media)))
        .collect();
    let cfg = css::StyleConfig::default();
    let eng = css::Engine::build(&cfg, &sheets, None);
    let (s, _warn) = Settings::load();
    let popts = html::ParseOpts::from_config(&cfg, s.line_spacing);
    let st = TextStyle {
        font_size: s.font_size,
        line_spacing: s.line_spacing,
        margin: s.margin,
        column_gap: s.column_gap,
        columns: 1,
    };
    let colors = theme::by_index(s.theme).colors();
    // 固定几何，便于不同版本之间横向对比排版树规模
    let (col_w, col_h) = (760.0f32, 640.0f32);
    let ctx = egui::Context::default();
    let mut rep = Report::new();
    rep.line(format!(
        "# format={} media={:?} spine={} manifest={} css={} fonts={} bad_fonts={}",
        book.format_name(),
        media,
        book.spine_len(),
        book.manifest().len(),
        css_sources.len(),
        faces.len(),
        bad_faces
    ));
    rep.line(format!(
        "parse: base_px={:.2} line_scale={:.4} col={:.0}x{:.0}",
        popts.base_px, popts.line_scale, col_w, col_h
    ));
    let spine = book.spine().to_vec();
    for idx in 0..spine.len() {
        let href = spine[idx].clone();
        let Some(bytes) = book.read_file(&href) else {
            rep.line(format!("章 {idx} 读取失败: {href}"));
            continue;
        };
        let text = util::decode_text(&bytes);
        let base = util::parent_dir(&href);
        let title = book.chapter_title(idx);
        let t0 = Instant::now();
        let ch = html::parse_chapter(&text, &base, &title, &eng, &popts);
        let t_parse = t0.elapsed().as_millis();
        // 排版层要真实图片尺寸才能判断「图片占了多少版面」；先预取，
        // 避免在排版回调里再借用 book。
        let mut sizes: std::collections::HashMap<String, (f32, f32)> =
            std::collections::HashMap::new();
        let mut paths: Vec<String> = Vec::new();
        for b in &ch.blocks {
            if let Some(img) = &b.image {
                paths.push(img.src.clone());
            }
            if let Some(li) = &b.lead_img {
                paths.push(li.src.clone());
            }
        }
        for p in &paths {
            if sizes.contains_key(p) {
                continue;
            }
            let Some(raw) = book.read_file(p) else {
                continue;
            };
            if let Ok(im) = image::load_from_memory(&raw) {
                sizes.insert(p.clone(), (im.width() as f32, im.height() as f32));
            }
        }
        let t1 = Instant::now();
        let lookup = |src: &str| sizes.get(src).copied();
        let doc = pagination::build_doc(&ctx, &ch, &st, col_w, col_h, &colors, &lookup);
        let t_page = t1.elapsed().as_millis();
        let img_blocks = ch
            .blocks
            .iter()
            .filter(|b| {
                matches!(
                    b.kind,
                    html::BlockKind::Image | html::BlockKind::Cover
                )
            })
            .count();
        let img_segs = doc
            .segs
            .iter()
            .filter(|g| matches!(g.kind, pagination::SegKind::Image { .. }))
            .count();
        let lead_segs = doc.segs.iter().filter(|g| g.lead.is_some()).count();
        let chars: usize = ch
            .blocks
            .iter()
            .flat_map(|b| b.runs.iter())
            .map(|r| r.text.chars().count())
            .sum();
        let bold = ch
            .blocks
            .iter()
            .flat_map(|b| b.runs.iter())
            .filter(|r| r.style.bold)
            .count();
        let colored = ch
            .blocks
            .iter()
            .flat_map(|b| b.runs.iter())
            .filter(|r| r.style.color.is_some())
            .count();
        let sized = ch
            .blocks
            .iter()
            .flat_map(|b| b.runs.iter())
            .filter(|r| (r.style.font_px - popts.base_px).abs() > 0.5)
            .count();
        rep.line(format!(
            "章 {idx} [{title}] blocks={} runs_chars={} bold_runs={} color_runs={} sized_runs={} \
             indent_blocks={} lead_blocks={} brk_blocks={} \
             imgs={} imgs_ok={} img_segs={} leads={} segs={} pages={} charts={} parse={}ms page={}ms",
            ch.blocks.len(),
            chars,
            bold,
            colored,
            sized,
            ch.blocks.iter().filter(|b| b.indent_em > 0.01).count(),
            ch.blocks.iter().filter(|b| b.margin_top_em > 0.01).count(),
            ch.blocks.iter().filter(|b| b.page_break_before).count(),
            img_blocks,
            sizes.len(),
            img_segs,
            lead_segs,
            doc.segs.len(),
            doc.pages.len(),
            img_blocks,
            t_parse,
            t_page
        ));
    }
    if let Err(e) = std::fs::write(out, &rep.out) {
        println!("写出失败: {e}");
        return 2;
    }
    println!("{}", rep.out);
    0
}

/// `--text` 用：把每章纯文本导出到文件，供核对 MOBI / AZW3 / TXT 的解析与排版质量。
pub fn dump_text(path: &std::path::Path, out: &std::path::Path) -> i32 {
    let book = match crate::book::Book::open(path) {
        Ok(b) => b,
        Err(e) => {
            println!("FAIL {}", e);
            return 1;
        }
    };
    let mut buf = String::new();
    match book {
        crate::book::Book::Flat(mut f) => {
            let keys: Vec<String> = f.spine.iter().cloned().collect();
            for key in keys {
                let html = f
                    .read(&key)
                    .map(|b| String::from_utf8_lossy(&b).to_string())
                    .unwrap_or_default();
                buf.push_str(&format!("===== {} =====\n", key));
                buf.push_str(&strip_tags(&html));
                buf.push('\n');
            }
        }
        crate::book::Book::Epub(_) => {
            println!("EPUB 不走 --text");
            return 2;
        }
    }
    if std::fs::write(out, buf.as_bytes()).is_err() {
        println!("FAIL 写入失败");
        return 1;
    }
    println!("OK 已导出 {} 字节", buf.len());
    0
}

/// `--open` 用：不启动界面，直接把一个文件按完整流程打开，打印解析结果。
///
/// 用途：拿真实书（MOBI / AZW3 / TXT / EPUB）验证解析是否正常，
/// 比只能看「能不能开」的自检样本覆盖面更接近真实文件。
pub fn open_probe(path: &std::path::Path) -> i32 {
    let t0 = std::time::Instant::now();
    let book = match crate::book::Book::open(path) {
        Ok(b) => b,
        Err(e) => {
            println!("FAIL {}", e);
            return 1;
        }
    };
    let ms = t0.elapsed().as_secs_f64() * 1000.0;
    println!("OK 打开成功（{:.1} ms）", ms);
    let flat_toc = crate::bg::flatten_book_toc(&book);
    println!("目录: {} 条", flat_toc.len());
    for (i, e) in flat_toc.iter().take(12).enumerate() {
        println!("  {:>2}. [{}] {}", i + 1, e.level, e.title);
    }
    match book {
        crate::book::Book::Epub(e) => {
            println!("格式: EPUB");
            println!("书名: {}", e.title);
            println!("作者: {}", e.author);
            println!("章节: {} 条", e.spine.len());
        }
        crate::book::Book::Flat(mut f) => {
            println!("格式: {}", f.format);
            println!("书名: {}", f.title);
            println!("作者: {}", f.author);
            println!("章节: {}", f.spine.len());
            let keys: Vec<String> = f.spine.iter().take(2).cloned().collect();
            for key in keys {
                let html = f
                    .read(&key)
                    .map(|b| String::from_utf8_lossy(&b).to_string())
                    .unwrap_or_default();
                let text = strip_tags(&html);
                let head: String = text.chars().take(100).collect();
                println!(
                    "章节 {}：HTML {} 字节，纯文本 {} 字，开头：{}",
                    key,
                    html.len(),
                    text.chars().count(),
                    head.replace('\n', " ")
                );
            }
        }
    }
    0
}

/// 极简去标签，只用于探针里看正文开头。
fn strip_tags(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut in_tag = false;
    for c in html.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            c if !in_tag => out.push(c),
            _ => {}
        }
    }
    out
}

/// `--txtpage <file> <chapter>`：测超大 TXT 的
/// 「打开索引 → 按需读章 → 解析 → 排版首片」全链路耗时，验证翻页是否流畅。
pub fn txt_page_probe(path: &Path, chapter: usize) -> i32 {
    let t_all = Instant::now();
    let t0 = Instant::now();
    let mut book = match crate::book::Book::open(path) {
        Ok(b) => b,
        Err(e) => {
            println!("FAIL {e}");
            return 1;
        }
    };
    println!(
        "打开索引: {:.1} ms（{} 章）",
        t0.elapsed().as_secs_f64() * 1000.0,
        book.spine_len()
    );
    if chapter >= book.spine_len() {
        println!("章节越界：{} >= {}", chapter, book.spine_len());
        return 1;
    }
    let t1 = Instant::now();
    let href = book.spine()[chapter].to_string();
    let bytes = match book.read_file(&href) {
        Some(b) => b,
        None => {
            println!("读取失败 {href}");
            return 1;
        }
    };
    println!(
        "按需读章: {:.2} ms（生成 {} 字节 HTML）",
        t1.elapsed().as_secs_f64() * 1000.0,
        bytes.len()
    );

    let (s, _) = Settings::load();
    let cfg = css::StyleConfig::default();
    let eng = css::Engine::build(&cfg, &[], None);
    let opts = html::ParseOpts::from_config(&cfg, s.line_spacing);
    let t2 = Instant::now();
    let text = util::decode_text(&bytes);
    let ch = html::parse_chapter(&text, "", &book.chapter_title(chapter), &eng, &opts);
    println!(
        "解析排版树: {:.1} ms（{} 块）",
        t2.elapsed().as_secs_f64() * 1000.0,
        ch.blocks.len()
    );

    let t3 = Instant::now();
    let st = TextStyle {
        font_size: s.font_size,
        line_spacing: s.line_spacing,
        margin: s.margin,
        column_gap: s.column_gap,
        columns: 1,
    };
    let colors = theme::by_index(s.theme).colors();
    let ctx = egui::Context::default();
    let _doc = pagination::build_doc_range(
        &ctx,
        &ch,
        &st,
        760.0,
        640.0,
        &colors,
        &|_| None,
        0,
        400,
    );
    println!(
        "排版首片: {:.1} ms",
        t3.elapsed().as_secs_f64() * 1000.0
    );
    println!("合计: {:.1} ms", t_all.elapsed().as_secs_f64() * 1000.0);
    0
}
