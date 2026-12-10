---
AIGC:
    Label: "1"
    ContentProducer: 001191440300708461136T1XGW3
    ProduceID: f704a8a7f741e45ee2c1d03a2be26832_58a0070df43c11f18ec4525400ffa3eb
    ReservedCode1: QvAtFOfScbyxVKLUAkFc236kdXf3NzytJ29bQfWCunwg284TK9+xtaTV40Mo+y23ikEXedRJizvCVcq4iTDhJYsKnEyF3k9iG5jnmtP4SJ/4OWi2gCyt3C1/LVNwodCDA1kNyvKcC9cEpOgyU4FLM9OHIZXz0Fj4nUd2Z3u3X/fslhtMpIlDnajP8Jk=
    ContentPropagator: 001191440300708461136T1XGW3
    PropagateID: f704a8a7f741e45ee2c1d03a2be26832_58a0070df43c11f18ec4525400ffa3eb
    ReservedCode2: QvAtFOfScbyxVKLUAkFc236kdXf3NzytJ29bQfWCunwg284TK9+xtaTV40Mo+y23ikEXedRJizvCVcq4iTDhJYsKnEyF3k9iG5jnmtP4SJ/4OWi2gCyt3C1/LVNwodCDA1kNyvKcC9cEpOgyU4FLM9OHIZXz0Fj4nUd2Z3u3X/fslhtMpIlDnajP8Jk=
---

# Epub Reader 0.3.6 更新说明

## 1. 现象

0.3.5 解决了 MOBI / AZW3「打不开、乱码、目录错」的问题，但正文只到「能读」这一层：

- 段落样式全丢：`<b>`、`<font color/size>`、`align`、`<p height width>` 一概不生效，整本书是一堆同字号、同颜色的纯文本。
- 图片不显示：`<img recindex="00005">` 被当作标签删掉，封面与正文插图都不出现。
- 内嵌字体不生效：书内自带的 `@font-face` 字体从未被登记为资源。
- 分页语义丢失：Mobi7 的 `<mbp:pagebreak/>` 只被当成一次换行，卷首、篇首该断页的地方不断。
- Kindle 私有 CSS 混用：`@media amzn-kf8` 与 `@media amzn-mobi` 两套规则被同时套用，同一本书出现两套互相冲突的排版。

根因不在渲染层，而在解析层：`src/formats/palm.rs` 的旧主路径把 MOBI/AZW3 正文 `strip_markup` 成纯文本后直接交给 `plain::from_text`，样式表、图片、字体在进入排版树之前就已经被丢弃。

## 2. 本轮改动

### 2.1 容器层：分离 Mobi7 / KF8 两条正文流

- 新增 `Stream` / `detect_streams` / `read_stream_bytes`：按 PDB 记录表推导「KF7 正文流」与「KF8 正文流」，混合包（记录 0 = KF7 头、`BOUNDARY` = KF8 头、其后为 KF8 正文）两条都识别，单版本包只取一条。
- **`boundary == 1` 修正**：过去要求边界记录号 `> 1`，纯 KF8 单版本包（记录 1 直接就是 KF8 头）会被判成「无边界」，退化为从记录 1 当正文读，把 KF8 头里的 MOBI / EXTH 字节读成正文，表现为首章标题和正文全是乱码。改为 `>= 1` 后这类包正常解出 2 章、首章标题正确。
- `Pkg` 增加 `version`、`first_resource`；`Pkg` 派生 `Clone`，两条流各自持有自己的 MOBI 头。
- `first_resource` 作为 `rec_count` 不可信时的兜底：只读 `first_resource - 1` 条正文记录，避免把图片记录塞进解压器解出二进制垃圾。
- 解压层不变：PalmDOC（compression=2）、HUFF/CDIC（compression=17480）、zlib 资源各自走原分支；DRM 书仍在 `Pkg::parse` 阶段直接给中文提示，不做强行渲染。

### 2.2 资源层：图片 / CSS / 字体真正登记进 FlatBook

- 新增 `image_of` / `payload_len` / `image_kinds`：识别裸 JPEG / PNG / GIF / BMP（真实 Kindle 书的图片记录就是裸 JPEG，不是 RIFF 或 WebP 包装），并按 `FF D9`、`IEND` 反向裁掉尾部 padding。
- 编号映射按 Kindle 规则落地：Mobi7 的 `recindex="00005"` 与 KF8 的 `kindle:embed:0002` 都换算成 PDB 记录号，再取记录字节。
- 新增 `collect_embeds` / `rewrite_embeds` / `rewrite_font_urls`：把正文里的图片引用重写成 `res/img/00005.jpg`，把 `@font-face` 的 `src` 重写成 `res/font/0001.ttf`。
- `FlatBook` 增加 `manifest: Vec<(String, String, String)>` 与 `media`；`Builder` 新增 `document(key, media_type, bytes)`，MOBI/AZW3 的 CSS 与内嵌字体以「虚拟文档」形式登记，随后由既有 EPUB 管线 `collect_css` / `collect_fonts` 统一处理，不再另写一套。

### 2.3 样式层：Kindle 私有媒体流严格隔离

- `css::MediaProfile::{Screen, KindleKf8, KindleMobi}`，`MediaProfile::for_format` 按书格式取值，`parse_sheet_for(src, profile)` 按 profile 解析。
- `media_ok(head, profile)` 只放行当前书对应的私有流：KF8 书看 `amzn-kf8`，Mobi7 书看 `amzn-mobi`，`screen` / `all` / 无媒体串照常生效，另一套 Kindle 私有块整体跳过。
- `Book::media_profile()` 暴露给排版层，`bg::Inner` 持有 `media`，book CSS 与章节内 `<style>` 都按它解析。

### 2.4 排版层：Mobi7 旧式呈现属性进样式树

- `html::styled` 在样式引擎 `apply` 之后追加 `apply_legacy_attrs`，优先级明确为「样式表 < 呈现属性 < 元素内联 `style`」。
- `legacy_font_px` 支持 `<font size="1..7">` 的七档字号与 `+n` / `-n` 相对档位；`<big>` / `<small>`、`align`、`bgcolor`、`<font color>` 一并折算。
- `legacy_len_em` 把 Mobi7 的 `<p height="1em" width="0.5em">`（段距 / 缩进）折算成块的 `margin_top_em` / `indent_em`。
- `css::parse_color` 提升为 `pub`，供呈现属性复用同一套颜色解析。
- 分页语义接进排版树：
  - `<mbp:pagebreak/>` 在 `xmlparse` 里 `node.local()` 返回 `pagebreak`，按上下文识别后设置下一块的 `page_break_before`；
  - `css::Decls` / `Style` 新增独立 `break_before` 字段，`page-break-before` / `break-before` 从原来错误映射到 `keep_next` 改为真实段前强制分页（`always` / `page` / `left` / `right` / `recto` / `verso`），`page-break-after` 仍只影响 `keep_next`；
  - `Block.page_break_before` 由 `Style.break_before` 初始化，由 `pagination::place_block()` 消费。
- 图片尺寸处理修正：HTML `width="44"` 不再被当成百分比，只有带 `%` 的才是相对版心宽度；像素宽高按 `<= 3.4em` 判定小图标，小图标可作段首 lead image。

### 2.5 诊断与自检

- 新增 `--flatlayout <书> <out.md>`：走完整链路（打开 → 收集 CSS/字体 → 按 media profile 建引擎 → 逐章 `html::parse_chapter` + `pagination::build_doc`），输出每章的 blocks、runs、粗体/颜色/字号 run 数、imgs、imgs_ok、img_segs、leads、segs、pages、耗时，用来证明样式与图片真的进了排版树，而不只是标签还在文本里。
- 新增 `--html <书> <out.html>`：导出 FlatBook 章节 HTML、资源清单、manifest 与 CSS 内容，用于核对 `<img>`、`@font-face`、Kindle `href="kindle:pos:fid:..."` 等原始标记。
- `bg::collect_fonts` 增加占位字体过滤：`@font-face` 里 `url(XXXXXXXXXXXXXXXX)`、`local(...)` 这类清洗占位串不再计入「不可用字体」，避免诊断误报。
- 自检新增 4 项 Kindle 专项：`@media` 严格隔离、Mobi7 呈现属性进排版树、`mbp:pagebreak` 产生真实分页、CSS `page-break-before` 产生真实分页。
- 单元测试新增 4 项：Mobi7 字号档位换算、`height`/`width` 折算成段距与缩进、`mbp:pagebreak` 标记下一块、`<p height width>` 落地到 `Block`。

## 3. 验证结果

### 3.1 自检

`Epub Reader 0.3.6.exe --selftest samples\sample-zh.epub` → **总计 95 项，通过 95，失败 0，耗时 252 ms**（Win7 版 295 ms）。0.3.6 专段：

| 自检项 | 结果 |
| --- | --- |
| Kindle 私有 `@media` 严格隔离（amzn-kf8 / amzn-mobi） | PASS，kf8 取红、mobi 取绿，互不串色 |
| Mobi7 呈现属性进入排版树（size/color/b/align/height/width） | PASS，head 对齐居中 + 字号 2em + 段距 1em |
| `mbp:pagebreak` 产生真实分页（Mobi7 私有语义） | PASS，pages 1 → 2，断页块正文「分页之后」 |
| CSS `page-break-before` 产生真实分页（KF8 卷首/篇首） | PASS，pages 1 → 2 |
| AZW3 打开与阅读（含 `boundary == 1` 修复） | PASS，2 章 / 目录 2 条 / 首章「卷首」 |

### 3.2 单元测试

`cargo test` → **52 passed / 0 failed**。

### 3.3 真实书回归（`G:\书`）

| 文件 | 打开 | 章节 | 块 | 图片块 / 图片资源 | 分页 | 强制分页块 |
| --- | --- | --- | --- | --- | --- | --- |
| `成功就靠.mobi`（Mobi7，PDB 169 记录） | OK 65.4 ms | 32 | 2462 | 63 / 64 | 217 页 | 31 |
| `微信帝国：张小龙的内争与外伐.azw3`（KF8，PDB 50 记录，含 FDST） | OK 23.3 ms | 6 | 150 | 2 / 2 | 16 页 | 0 |

排版树细节（`--flatlayout` 汇总）：

- MOBI：缩进块 2086、粗体 run 314、带色 run 65、非默认字号 run 480，说明 `<font>`、`<b>`、`height/width` 已真正进入 run 级样式；31 个 `<mbp:pagebreak/>` 与正文里 31 处分页标记逐一对上。
- AZW3：缩进块 134、带色 run 12、非默认字号 run 147；书内 FDST 样式流已抽成 `res/style0001.css`（CITIC 中文电子书样式表），`href="kindle:pos:fid:..."` 与 `<p aid="...">` 等 KF8 私有标记原样保留。
- 图片块 63 与图片资源 64 的差异来自 1 张段首 lead image（头像类小图并入行内，不单独成块），不是丢图。

### 3.4 产物

| 交付物 | 大小 | SHA256 |
| --- | --- | --- |
| `Epub Reader 0.3.6.exe` | 9,679,360 B | `5F58BC052C56802DD57D110EDDA79DC890EF302695A1C2A532B19E7ABBDB70D1` |
| `Epub Reader 0.3.6-win7.exe` | 9,858,048 B | `81B1D55A5B1B5D1F5F8A6CF21AF676DD44918EAB2219BC808E2C77547CF509BE` |

Win7 版按 `x86_64-win7-windows-gnu` 目标 + `-Z build-std=std,panic_abort` 构建，并把静态导入 `combase.dll!CoTaskMemFree` 重定向为 `ole32.dll!CoTaskMemFree`；`objdump -p` 复查导入表已无 `combase.dll`，自检 95/95 通过。

## 4. 命令行核验方式

```powershell
# 自检（含 Kindle 专项）
.\Epub Reader 0.3.6.exe --selftest samples\sample-zh.epub

# 排版树诊断：证明样式 / 图片 / 分页真的进了排版层
.\Epub Reader 0.3.6.exe --flatlayout "G:\书\成功就靠.mobi" .\mobi.md
.\Epub Reader 0.3.6.exe --flatlayout "G:\书\微信帝国：张小龙的内争与外伐.azw3" .\azw3.md

# 结构导出：核对 <img>、@font-face、kindle:pos 等原始标记
.\Epub Reader 0.3.6.exe --html "G:\书\成功就靠.mobi" .\mobi.html
```

`--flatlayout` 报告头形如 `# format=MOBI media=KindleMobi spine=32 manifest=0 css=0 fonts=0 bad_fonts=0`，逐章一行，字段含义：

| 字段 | 含义 |
| --- | --- |
| `blocks` | 该章排版块数 |
| `bold` / `color` / `sized` | 粗体、带非默认颜色、带非默认字号的 run 数 |
| `imgs` / `imgs_ok` | 块级图片数 / 成功预取尺寸的图片资源数 |
| `img_segs` | 排版层 image segment 数 |
| `brk_blocks` | 带 `page_break_before` 的块数 |
| `pages` | 单栏分页页数 |

## 5. 本轮改动文件

`src/formats/palm.rs`（流检测、KF8 边界修正、图片/字体/CSS 资源登记、引用重写）、`src/css.rs`（`MediaProfile`、`parse_sheet_for`、`break_before`、`parse_color` 公开）、`src/html.rs`（`apply_legacy_attrs` / `legacy_font_px` / `legacy_len_em`、图片尺寸判定、`pagebreak` 语义、4 项单元测试）、`src/book.rs`（`media_profile`、`manifest`）、`src/bg.rs`（`media` 注入、占位字体过滤）、`src/pagination.rs`（分页消费点核对）、`src/selftest.rs`（`flat_layout`、`dump_html`、4 项 Kindle 自检）、`src/main.rs`（`--flatlayout` / `--html`）、`Cargo.toml`（0.3.6）、`assets/app.rc`（0.3.6.0）、`README.md`、`UPDATE_0.3.6.md`。

## 6. 已知边界

- **仍是迷你 CSS 引擎**：不支持 `float`、`columns`、`position`、flex / grid、伪元素内容、`:hover`；外链 CSS 不加载。Kindle 书里依赖这些特性的复杂版式仍会退化。
- **KF8 skeleton / fragment 未做完整重建**：本轮做的是「按 FDST 分流 + CSS/图片/字体还原」，未实现 KF8 的 skeleton 骨架与 fragment 逐段回填的完整重建，个别商业书的脚注弹层、侧栏、图文绕排仍是线性呈现。
- **WOFF / WOFF2 内嵌字体不支持**：只认 sfnt（TTF / OTF），其它格式跳过并回退系统字体。
- **DRM 仍然拒绝**：`azw`、加密 `mobi` / `azw3` 一律给中文提示，不做解密。
- **双版本混合包只渲染 KF8**：识别得出 KF7 流，但最终只取 KF8 一份正文，避免同一本书出现两套顺序不同的目录。

---

*（内容由AI生成，仅供参考）*
*（内容由AI生成，仅供参考）*
