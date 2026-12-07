---
AIGC:
    Label: "1"
    ContentProducer: 001191440300708461136T1XGW3
    ProduceID: f704a8a7f741e45ee2c1d03a2be26832_bea2afc6f00111f1afe3525400ffa3eb
    ReservedCode1: 4jRNrmVNCXZwOjOcT5Xtukk27ZK/HwQ3cCM/2Xq2ER9ZQe+1+xxn/vxftOfFIPg6DgJeb1sygV04sKhyZVKypVSodzZdRTF7wK5R2pp0NXDQTCWh5zDtlM/yA4K3YUS/J+jSqUkj6NFRXiSYGYCFlv0b3KkryV/mhbaJPkzQJ4qPL6tP4fpiksVME98=
    ContentPropagator: 001191440300708461136T1XGW3
    PropagateID: f704a8a7f741e45ee2c1d03a2be26832_bea2afc6f00111f1afe3525400ffa3eb
    ReservedCode2: 4jRNrmVNCXZwOjOcT5Xtukk27ZK/HwQ3cCM/2Xq2ER9ZQe+1+xxn/vxftOfFIPg6DgJeb1sygV04sKhyZVKypVSodzZdRTF7wK5R2pp0NXDQTCWh5zDtlM/yA4K3YUS/J+jSqUkj6NFRXiSYGYCFlv0b3KkryV/mhbaJPkzQJ4qPL6tP4fpiksVME98=
---





# Epub Reader

用 Rust 编写的 Windows 桌面 EPUB 阅读器。自绘分页渲染、快捷键优先、单栏 / 双栏同屏、5 套成套主题，追求"打开即读、翻页即走"的轻量体验。

- 版本：0.2.0
- 协议：MIT（见 [LICENSE](LICENSE)）
- 项目主页：<https://github.com/asuplive/EPUBRust>
- 技术栈：Rust 2024 edition（MSRV 1.85）+ [eframe/egui 0.38](https://github.com/emilk/egui)（glow 后端）

---

## 0. 界面截图

| 截图 | 说明 |
| --- | --- |
| ![阅读界面（浅色主题 / 单栏）](docs/screenshots/01-reading-light.png) | 浅色主题下的单栏阅读界面：正文、图片、章节与进度信息同屏呈现。 |
| ![快捷键与说明面板](docs/screenshots/02-shortcuts.png) | 工具栏「帮助」入口打开快捷键与说明面板，集中列出全部按键绑定（也可按 `Ctrl+/` 打开）。 |
| ![目录侧栏（深色主题）](docs/screenshots/03-toc-dark.png) | 深色主题 + 目录侧栏：`Ctrl+T` 打开目录，点击条目即可跳转章节。 |


---

## 1. 功能一览

| 分类 | 能力 |
| --- | --- |
| 格式解析 | EPUB 2 / EPUB 3；zip 容器 → `META-INF/container.xml` → OPF（`manifest` / `spine` / `metadata`）；目录优先读 `nav.xhtml`，回退 `toc.ncx`（支持多级缩进）；封面、书名、作者、语言；按 spine 顺序渲染章节 |
| 渲染 | egui 自绘文本分页，**不内嵌任何浏览器/WebView**；保留标题层级、段落、引用、有序/无序列表（含嵌套与序号）、表格、代码块、分隔线、图片（等比缩放、按可用宽度约束）；粗体/斜体/下划线/删除线/上下标/小字等行内样式；链接可点击（外链交系统浏览器、内链跳锚点） |
| 样式 | 内置迷你 CSS 引擎：**原书样式 / 标准书籍样式 / 标准 HTML 样式 / 自定义 CSS** 四种模式，支持书内 CSS（manifest + 章节 `<style>` + 元素 `style=""`）、`@media` / `@font-face`、层叠与继承；样式面板可实时微调字号系数、段间距、首行缩进、对齐，并可开关书内 CSS 与内嵌字体（设计参考 KOReader，详见第 5 章） |
| 分页 | 文本用 `LayoutJob` 一次性排版后按列高切片，只有被切断的尾部文字在下一页重排；仅在「章节切换 / 窗口尺寸变化 / 字号行距变化 / 主题变化 / 样式模式或样式微调变化」时重排，滚轮与重绘不触发重新解析 |
| 排版 | 单栏 / 双栏；双栏为左右两列同屏、按页翻动（一次前进 2 栏）；可调列间距与页边距；窗口可用宽度 < 620px 时自动降级单栏 |
| 主题 | 浅色 / 深色 / 护眼绿 / 羊皮纸 / 夜间纯黑，正文、背景、标题、引用、选中色、面板与边框成套定义，切换即时生效并持久化 |
| 阅读体验 | 目录侧栏点击跳转；页码（双栏显示"第 X-Y / N 页"）+ 章节序号 + 全书进度百分比；跨启动记忆阅读位置与窗口尺寸；最近打开列表（≤20 条）；拖拽 epub 到窗口打开；命令行参数直接打开；滚轮 / 键盘翻页；3 秒无操作自动隐藏工具栏 |
| 中文字体 | 从 `C:\Windows\Fonts` 加载微软雅黑 / 黑体 / 宋体，正文、粗体、标题分别装配字体族；中英混排按同一基线排版；字体缺失时自动回退内置字体并提示，不崩溃 |
| 健壮性 | 损坏 / 非 EPUB 文件返回中文友好错误并停留在欢迎页；资源按需从 zip 读取，不整本预解压；解析与 IO 全链路 `Result`，不使用 `unwrap` 处理外部输入 |

---

## 2. 源码结构

```
EPUBRust/
├─ Cargo.toml            # 依赖与 release 优化配置
├─ Cargo.lock
├─ README.md
├─ LICENSE               # MIT
├─ samples/
│  ├─ sample-zh.epub     # 自造中文测试书（6 章，含标题/列表/图片/封面）
│  └─ sample-style.epub  # 样式专项样书（表格/列表/引用/代码/图注/行内元素/链接/内联 style/书内 CSS）
├─ perf/                 # 性能实测留档：perf-log.md（报告）+ 各轮原始 JSON / trace
└─ src/
   ├─ main.rs            # 入口：命令行参数、窗口配置、字体安装、启动
   ├─ app.rs             # UI 主模块：布局、自绘分页渲染、交互、侧栏/搜索/帮助/最近打开
   ├─ bg.rs              # 后台线程：打开解析 / 章节排版 / 图片解码与纹理上传、有界缓存
   ├─ epub.rs            # EPUB 容器与 OPF / 目录 / 元数据 / 资源读取
   ├─ xmlparse.rs        # 容错 XML/XHTML 解析器（命名空间无关，供 OPF 与章节复用）
   ├─ css.rs             # 迷你 CSS 引擎：选择器/层叠/继承/单位/at 规则 + 两份内置基线样式
   ├─ html.rs            # 章节 XHTML → 排版块（Block）语义抽取，按 CSS 计算样式产出 Run/Block
   ├─ pagination.rs      # 排版与分页：按列高切片、段落↔页码映射
   ├─ fonts.rs           # 系统中文字体加载与字体族装配
   ├─ theme.rs           # 5 套主题配色与 egui 样式应用
   ├─ shortcuts.rs       # 动作枚举、按键绑定、帮助文本（单一事实来源）
   ├─ settings.rs        # 设置持久化（serde_json，原子写入）
   ├─ util.rs            # 路径归一化、百分号解码、编码识别、时间格式化
   └─ selftest.rs        # 无窗口自检（--selftest）
```

分层原则：解析（`epub` / `xmlparse`）、样式（`css`）、结构抽取（`html`）、排版（`pagination`）、渲染与交互（`app`）、主题（`theme`）、快捷键（`shortcuts`）、持久化（`settings`）互不越界，UI 只消费快捷键层产出的 `Action`。

---

## 3. 构建

### 3.1 环境要求

| 项 | 要求 |
| --- | --- |
| 操作系统 | Windows 10 / 11（本次验证：Windows 11 Build 22631） |
| Rust | cargo 1.100.0 已验证；项目 `edition = "2024"`、`rust-version = "1.85"` |
| 工具链 | **必须**使用 `stable-x86_64-pc-windows-gnu`。默认的 msvc 工具链在本机缺少 `link.exe`，无法链接 |
| 链接器 | `C:\msys64\mingw64\bin`（提供 gcc / ld） |

### 3.2 构建命令（PowerShell）

```powershell
# 1) 选 gnu 工具链，并把 cargo 与 mingw 加入 PATH
$env:RUSTUP_TOOLCHAIN = "stable-x86_64-pc-windows-gnu"
$env:PATH = "C:\Users\Administrator\.cargo\bin;C:\msys64\mingw64\bin;" + $env:PATH

# 2) target 目录指向临时/构建目录，避免把 target 产物写进源码交付目录
$env:CARGO_TARGET_DIR = "$env:TEMP\epubrust-target"

# 3) 编译
cd <本目录>
cargo build --release
```

产物：`$env:TEMP\epubrust-target\release\epubrust.exe`。

本次交付的 release 二进制位于：

```
C:\Users\Administrator\AppData\Roaming\Tencent\Marvis\User\oAN1i2cERMAtauteN6clMvdXuC2M\workspace\conv_7a048717ee79407a80817a0f157bbf47\temp\target\release\epubrust.exe
```

大小 8,977,920 字节（约 8.56 MB，已 `strip` + thin LTO）。release profile：`opt-level = 2`、`lto = "thin"`、`codegen-units = 4`、`strip = true`。

同一份二进制已复制到源码根目录，便于直接分发：

```
output\EPUBRust\EPUBRust.exe    （8,977,920 字节，SHA256 5EC7245F…1C5904F，与上面 temp 中的 exe 完全一致）
```

> 注意：`cargo build --release` 首次编译约 6 分半（egui/eframe/image 等依赖），之后增量编译数十秒。

---

## 4. 运行与使用

**双击 `EPUBRust.exe` 即可运行**：无需安装、无需命令行，首次运行会在 `%APPDATA%\EPUBRust\` 自动生成配置文件。若希望启动时直接打开某一本书，可把 `.epub` 文件拖到窗口，或使用下面的命令行方式。

```powershell
.\epubrust.exe                          # 无参数：自动恢复上次阅读的书，否则显示欢迎页
.\epubrust.exe "D:\books\某本书.epub"    # 直接打开指定文件
.\epubrust.exe --selftest book.epub     # 无窗口自检，输出报告并写 selftest.txt
.\epubrust.exe --help                   # 命令行帮助
```

打开书的 4 种方式：工具栏「打开」按钮 / `Ctrl+O`、`Ctrl+Shift+O` 最近列表、把 `.epub` 拖进窗口、命令行参数。

拖放说明：窗口已开启 drag-and-drop，支持拖入 `.epub` 文件、一次拖入多个文件（自动挑出可用 epub）、以及拖入文件夹（递归查找其中第一个 epub）；从资源管理器复制来的带引号路径会自动去引号。若拖入的不是 epub，状态栏会给出提示；**以管理员身份运行**时 Windows（UIPI）会静默拦掉资源管理器的拖放，此时请改用 `Ctrl+O`。

### 4.1 设置持久化

- 配置文件：`%APPDATA%\EPUBRust\settings.json`（先写 `.tmp` 再替换，避免中断损坏）
- 字段：`theme`、`font_size`、`line_spacing`、`columns`、`margin`、`column_gap`、`immersive`、`recent`、`positions`（按书绝对路径记录 `chapter` + `block`）、`last_book`、`window`、`style`（样式模式、书内 CSS / 内嵌字体开关、自定义 CSS、四项微调，详见第 5 章）
- 任何读取/解析失败都降级为默认值并在状态栏提示；越界值在加载时自动收敛（主题取模、字号 10–60、行距 1.0–3.0、栏数 1/2、页边距 8–200；`style` 段同样收敛：模式取模、字号系数 0.6–2.5、段间距 0–3、缩进 -1–6 em、对齐回落「跟随」）
- 默认值：浅色主题、字号 19、行距 1.55、单栏、页边距 44、列间距 46、窗口 1180×820；样式默认「原书样式」、书内 CSS 与内嵌字体均开启、自定义 CSS 为内置示例
- 老版本配置文件没有 `style` 段时自动回落默认样式配置，不报错

### 4.2 单栏 / 双栏

- 默认单栏；`Ctrl+D` 或在工具栏切换。
- 双栏为左右两列同屏排布，按页翻动时一次前进 2 栏（末页可能只剩 1 栏）。
- 可用宽度（扣除页边距后）小于 **620 px** 时自动按单栏排版显示，窗口放大后恢复双栏；栏数本身仍保留设置。
- 列间距默认 46 px、页边距默认 44 px（`settings.json` 中 `column_gap` / `margin` 可调）。

### 4.3 主题

| # | 名称 | 背景 | 正文 | 特点 |
| --- | --- | --- | --- | --- |
| 1 | 浅色 | `#FDFDFA` | `#2A2A2A` | 默认，米白纸感 |
| 2 | 深色 | `#23252A` | `#D8DADF` | 对比柔和，适合夜间桌面 |
| 3 | 护眼绿 | `#C7EDCC` | `#26382C` | 经典豆沙绿 |
| 4 | 羊皮纸 | `#F4ECD8` | `#503D2C` | 复古纸质阅读 |
| 5 | 夜间纯黑 | `#000000` | `#B9BCC2` | OLED 纯黑省电 |

每套主题同时定义标题、引用、弱化文字、强调色、选中色、面板色与边框色，并同步套用到 egui 控件样式，切换后正文立即重排换色。`Ctrl+G` 循环下一套，`Ctrl+Shift+G` 上一套，`Ctrl+1`…`Ctrl+5` 直选。

### 4.4 快捷键总表

| 快捷键 | 功能 |
| --- | --- |
| `Ctrl+O` | 打开 EPUB 文件 |
| `Ctrl+Shift+O` | 最近打开列表 |
| `Ctrl+T` | 打开 / 关闭目录侧栏 |
| `Ctrl+D` | 单栏 / 双栏切换 |
| `Ctrl+G` | 循环切换主题（下一套） |
| `Ctrl+Shift+G` | 循环切换主题（上一套） |
| `Ctrl+1` … `Ctrl+5` | 直接选择第 1-5 套主题 |
| `Ctrl+Shift+S` | 打开 / 关闭样式面板（模式、自定义 CSS、微调） |
| `Ctrl+Shift+1` … `Ctrl+Shift+4` | 直接选择样式模式：原书 / 标准书籍 / 标准 HTML / 自定义 CSS |
| `Ctrl+Shift+M` | 循环切换样式模式 |
| `Ctrl+Shift+E` | 开关「使用书内 CSS」（对应 KOReader 的 embedded style） |
| `Ctrl+Shift+F` | 开关「使用书内内嵌字体」（`@font-face`） |
| `→` / `PageDown` / `空格` / `↓` | 下一页 |
| `←` / `PageUp` / `↑` | 上一页 |
| `Home` / `End` | 跳到首页 / 末页（当前章） |
| `]` / `Ctrl+→` | 下一章 |
| `[` / `Ctrl+←` | 上一章 |
| `=` 或 `+` | 增大字号 |
| `-` 或 `_` | 减小字号 |
| `Ctrl+=` / `Ctrl+-` | 增大 / 减小行距 |
| `Ctrl+F` | 在当前章节内搜索（`Enter` 定位下一处，`Esc` 关闭） |
| `F11` | 全屏切换（进入全屏即沉浸阅读） |
| `Ctrl+H` | 隐藏 / 显示工具栏（沉浸阅读） |
| `F1` 或 `?` | 打开 / 关闭帮助面板（含本表） |
| `Esc` | 关闭面板 / 退出沉浸模式 |
| `Ctrl+Q` | 退出程序 |
| 鼠标滚轮 | 上 / 下翻页 |
| 拖拽 `.epub` 到窗口 | 直接打开 |

> 本表由 `src/shortcuts.rs` 的 `HELP_TABLE` 常量维护，程序内 `F1` 帮助面板与本文档同源。

---

## 5. 样式系统（四种模式 / 元素还原 / 样式微调）

设计参考 **KOReader** 的样式体系：内置基线样式表 + 书内样式开关 + 用户样式微调三层叠加。实现集中在 `src/css.rs`（选择器解析、层叠、继承、单位换算、两份内置基线样式，含单元测试），由 `src/html.rs` 把计算样式映射为排版块，`src/bg.rs` 从 zip 收集书内 CSS，`src/app.rs` 提供样式面板。

### 5.1 四种样式模式

| # | 模式 | 快捷键 | 样式来源 | 典型效果 |
| --- | --- | --- | --- | --- |
| 1 | 原书样式 | `Ctrl+Shift+1` | 优先书内 CSS（manifest 全部样式表 + 章节 `<style>` + 元素 `style=""`），叠加在内置 UA 基线之上；书内无任何样式时回落标准书籍样式 | 尽量还原出版社排版：缩进、居中、颜色、字号、边框、内嵌字体 |
| 2 | 标准书籍样式 | `Ctrl+Shift+2` | 忽略书内 CSS，使用内置 `BOOK_CSS` | 中文书籍观感：首行缩进 2em、两端对齐、段间不空行、标题居中分级 |
| 3 | 标准 HTML 样式 | `Ctrl+Shift+3` | 忽略书内 CSS，只保留内置 `UA_CSS` | 接近浏览器的 HTML 默认渲染：段间 1em 留白、首行不缩进、`h1`–`h6` 递减字号、列表带符号 |
| 4 | 自定义 CSS | `Ctrl+Shift+4` | 忽略书内 CSS，只使用设置中的自定义 CSS（叠加在 `UA_CSS` 之上） | 用一份自己的 CSS 统一全书排版 |

- `Ctrl+Shift+M` 循环切换模式；换模式立即触发后台重排，并写入 `settings.json` 的 `style.mode`。
- 「原书样式」下另有独立开关「使用书籍自带 CSS」（`Ctrl+Shift+E`）：关闭即回落到标准书籍样式，方便对照排查"是书的问题还是阅读器的问题"。面板顶部同时显示本书实际样式资源：`CSS N 个 / X KB，内嵌字体 M 个（不可用 K 个）`。

### 5.2 层叠与叠加顺序

以「原书样式」为例，优先级由低到高：

1. 内置 `UA_CSS`（浏览器默认观感基线）
2. 书内样式表（manifest 中 `text/css` 与 `.css` 文件，按 OPF 出现顺序）
3. 章节内 `<style>`（章节级局部样式）
4. 元素 `style="..."` 内联声明（压过样式表，`em` 按父元素字号换算）
5. 用户微调（字号系数、段间距、首行缩进、对齐覆盖）

层叠规则：`!important` 压过普通声明；普通声明按「特异性（`tag` < `.class` < `#id`）→ 出现顺序」比较，内联声明视为最高优先级。字体、颜色、对齐、行高沿元素树继承，块级间距与缩进在块级元素处重新开始。

### 5.3 迷你 CSS 引擎能力

| 能力 | 支持范围 |
| --- | --- |
| 选择器 | 标签、`*`、`.class`、`#id`；后代（空格）、子元素（`>`）、相邻/兄弟（`+` / `~`）；群组（`,`）；属性（`[attr]`、`[attr="value"]` 精确匹配）；伪类 `:first-child`、`:last-child`、`:only-child`、`:nth-child(n)`、`:nth-last-child(n)`、`:link` |
| 不支持 | `:hover` / `:focus` 等交互伪类（永不匹配）；含 `::before` / `::after` 等伪元素的选择器整条作废（不生成伪元素内容） |
| 声明 | `font-size`、`font-weight` / `font`、`font-style`、`font-family`、`color`、`background(-color)`、`text-align`、`text-indent`、`line-height`、`margin`（1–4 值简写）、`padding`、`display: none`、`text-decoration(-line)`、`vertical-align: sub/sup`、`letter-spacing`、`white-space: pre`、`border` / `border-*` |
| 单位 | `px`、`pt`、`em`、`rem`、`%`，以及 `bold` / `italic` / `left` / `center` / `right` / `justify` / `none` 等关键字 |
| at 规则 | `@media screen` 生效、`@media print` 忽略；`@font-face` 解析 `font-family` 与 `src: url()`，字体文件从 zip 读取后注册到 egui |
| 容错 | 无法识别的选择器、声明、括号不匹配、空规则一律忽略，**绝不 panic**（自检含畸形 CSS 与 `@font-face` 缺字段用例） |

### 5.4 元素还原支持表

| 元素 | 渲染方式 | 受样式控制的主要属性 |
| --- | --- | --- |
| `h1`–`h6` | 独立标题块，按级别递减字号（`BOOK_CSS` 梯次：h1 1.6em / h2 1.4em / h3 1.2em / h4 1.1em / h5 1.0em / h6 0.92em），可居中或左对齐；居中/右对齐由 `Seg.align_dx` 补偿绘制原点，不会把整行推出版心 | 字号、粗细、颜色、对齐、上下间距 |
| `p`、`div` | 段落块，支持首行缩进、段间距、两端对齐、行高 | `text-indent`、`margin`、`text-align`、`line-height`、字号、颜色 |
| `strong` / `b`、`em` / `i`、`u`、`s` / `strike` / `del`、`sub`、`sup`、`small`、`code` | 行内样式，可互相叠加 | 粗细、斜体、下划线、删除线、上下标、相对字号、颜色、字间距 |
| `a` | 链接：颜色 + 下划线；**外链**点击调用系统浏览器打开，**内链** `#fragment` 跳到本章锚点所在块（字符索引精确转字节定位） | 颜色、下划线、粗细 |
| `ul` / `ol` / `li` | 多级列表，`ul` 用项目符号、`ol` 用序号；悬挂缩进按 `hang ≥ marker 宽 + 间隙` 取值，符号画在块左之外但夹在列内，深度上限为列宽 40% | 缩进、间距、符号继承 |
| `table` / `thead` / `tbody` / `tfoot` / `tr` / `td` / `th` | 一行一个排版块，单元格之间以竖线分隔，`th` 居中加粗；`colspan` 以间距占位，`rowspan` 忽略（降级） | 边框、对齐、粗细、字号、颜色、单元格内边距 |
| `blockquote` | 引用块，左侧竖线 + 左右**对称**缩进（右端不顶到列右），竖线位置预留 `bar_pad` 不越出列左 | `margin-left`、`padding-left`、`border`、颜色 |
| `hr` | 分隔线块，按样式表颜色与宽度绘制 | `border`、颜色、上下间距 |
| `pre` / `code` | 代码块：等宽字体、保留换行与连续空格（`white-space: pre`） | 等宽字号、行高、背景、边框 |
| `img` | 图片块：等比缩放并按可用宽度约束，解码前按显示尺寸降采样 | 上下间距、对齐 |
| `figure` / `figcaption` | 图片 + 图注，图注按小字居中 | 字号、对齐、颜色、间距 |
| `dl` / `dt` / `dd` | 降级为带缩进的段落 | 缩进、间距 |
| `br` | 段内换行 | — |
| 忽略 | `script` / `style` / `head` / `title` / `meta` / `link` / `svg` / `object` / `iframe` / `audio` / `video` / `nav` | — |

### 5.5 样式面板与样式微调

入口：工具栏「样式」或 `Ctrl+Shift+S`，面板标题「样式与排版」。所有调整立即重排并持久化。

| 控件 | 范围 | 说明 |
| --- | --- | --- |
| 样式模式 | 4 选 1 | 同 5.1，附当前模式的一句话说明 |
| 使用书籍自带 CSS | 开 / 关 | 对应 KOReader 的 embedded style |
| 使用书内内嵌字体 | 开 / 关 | `@font-face` 字体插入正文族首位；关闭则只用系统字体 |
| 字号系数 | 0.60 – 2.50 | 相对样式表算出的字号整体缩放 |
| 段间距系数 | 0 – 3.00 | 乘以样式表给出的段落上下间距 |
| 首行缩进 | -1 – 6 em | `-1` 跟随样式表，`0` 强制不缩进 |
| 对齐覆盖 | 跟随 / 左 / 居中 / 右 / 两端 | 「跟随」表示沿用样式表的 `text-align` |
| 自定义 CSS | 多行文本 | 仅在「自定义 CSS」模式生效，附「恢复默认示例」按钮 |

### 5.6 与 KOReader 的对应关系

| KOReader | EPUBRust | 说明 |
| --- | --- | --- |
| Embedded style（书籍内嵌样式开关） | 「使用书籍自带 CSS」`Ctrl+Shift+E` / `style.embedded_css` | 关闭后忽略书内 CSS，改用内置基线 |
| 内置默认样式表（渲染基线） | `UA_CSS` + `BOOK_CSS` 两份基线 | `UA_CSS` 对应 HTML 默认观感，`BOOK_CSS` 对应中文书籍排版 |
| 书籍样式与标准渲染的取舍 | 四种样式模式（原书 / 标准书籍 / 标准 HTML / 自定义） | 一键切换，不需改配置文件 |
| Style tweaks（样式微调集合） | 样式面板四项微调：字号系数、段间距、首行缩进、对齐覆盖 | 不写 CSS 也能改排版 |
| User style（用户样式表） | 「自定义 CSS」模式 + `style.custom_css` | 可粘贴整份 CSS，启动即生效 |
| 内嵌字体支持 | `@font-face` + 「使用书内内嵌字体」`Ctrl+Shift+F` | 字体缺失 / 损坏时跳过并计数，回退系统字体 |
| 页边距 / 行距 / 字号设置 | `margin`、`line_spacing`、`font_size`（见第 4 章） | 与样式引擎独立，互不覆盖 |

### 5.7 降级与鲁棒性

- 书内 CSS 缺失、为空或全是打印样式时，「原书样式」自动回落标准书籍样式，不会出现"白纸黑字无排版"。
- 内嵌字体逐字节校验 sfnt 头部，损坏或格式不支持的字体被跳过并计入「不可用」数量，正文回退系统字体，不崩溃。
- 章节 `<style>` 与元素 `style=""` 走同一个引擎，畸形输入只影响该条规则本身。
- 样式计算与排版都在后台线程执行，切换模式 / 微调不阻塞 UI 交互。

---

## 6. 自测结果

### 6.1 无窗口自检（`--selftest`）

自检入口：`epubrust.exe --selftest <书.epub>`，覆盖解析 → 样式 → 章节转换 → 分页 → 主题 → 持久化 → 容错全链路。样式系统改造时自检项由 16 项扩到 35 项，针对用户反馈的 5 类缺陷再扩到 **51 项**，随后定位「标题水平缺字」根因又补 9 项水平裁切边界自检（含全书逐章单/双栏扫描），共 **60 项**；本轮定位「原书 CSS 解析成功、页面却没还原」根因，再补 5 项原书样式落地自检（版心 / 页面底色 / 装饰盒 / 论坛楼号头像 / 版心内不越界），共 **65 项**；本轮定位「头像灰方块」根因再补 1 项段首头像入队自检，共 **66 项**，两本样书与 `Discovery精华-01.epub`（96 MB、spine 39 章）均 **66/66 全部通过**：

| 测试书 | 规模 | 结果 | 耗时 |
| --- | --- | --- | --- |
| `samples/sample-zh.epub` | EPUB 3，6 章 / spine 6 / manifest 11 项 / 含封面 2493 字节 / nav.xhtml + toc.ncx 各 6 条 | **66 项通过，0 失败** | 188 ms |
| `samples/sample-style.epub`（样式专项样书） | EPUB 3，2 章 / manifest 5 项，覆盖表格、列表、引用、代码、图注、行内元素、链接、内联 style、书内 CSS | **66 项通过，0 失败** | 242 ms |
| `Discovery精华-01.epub` | EPUB 3，96 MB / spine 39 章 / manifest 1194 项 / images 1152 张 | **66 项通过，0 失败** | 3579 ms |

检查项明细（`samples/sample-zh.epub` 实测数据）：

| # | 检查项 | 结果 / 关键数据 |
| --- | --- | --- |
| 1 | EPUB 容器解析 | PASS — 0.9 ms；书名「EPUBRust 测试书」/ 作者「Marvis 测试」/ 语言 zh-CN；封面 2493 字节、TOC 6 条 |
| 2 | 目录（nav.xhtml / toc.ncx） | PASS — 共 6 条 |
| 3 | 中文字体加载 | PASS — 正文 msyh.ttc / 粗体 msyhbd.ttc / 标题 simhei.ttf；中文宽度 222.3 px |
| 4 | 章节 XHTML 转排版块 | PASS — 19 个块（含标题/段落/列表/图片） |
| 5 | 分页结果非空 | PASS — 单栏 3 页、双栏 3 页 |
| 6 | 双栏按列重排 | PASS — 单栏 18 片段 / 双栏 18 片段 |
| 7 | 段落↔页码映射 | PASS — 19 个映射均落在 0..3 |
| 8 | 末页段落定位 | PASS — 末页起始段落 17 |
| 9 | 章节解析与分页性能 | PASS — 前 4 章：解析 0.5 ms，单双栏分页 5.7 ms（70 块，单栏 12 页 / 双栏 12 页） |
| 10 | 5 套主题排版 | PASS — 浅色/深色/护眼绿/羊皮纸/夜间纯黑均 3 页 |
| 11 | 块级元素还原（表格/列表/引用/代码/分隔线/图片） | PASS — 表格行 1 / 列表项 3 / 引用 1 / 代码块 1 / 分隔线 1 / 图片 1 |
| 12 | 表格单元格 / 图注 / 标题层级 | PASS — 表格行 true / 图注 true / h2 true |
| 13 | 列表符号（ul/ol） | PASS — 3 个带符号列表项 |
| 14 | 代码块保留换行 | PASS — pre 块 true |
| 15 | 行内元素还原（strong/em/u/s/sub/sup/small） | PASS — 粗体/斜体/下划线/删除线/下标/上标/小字全部 true |
| 16 | 链接（外链 + 内部锚点） | PASS — 2 条链接，锚点 `sec` → 块 13 |
| 17 | 四种样式模式差异 | PASS — 原书 indent=0.00 / 标准书籍 indent=2.00 且两端对齐 / 标准 HTML indent=0.00 段距=1.00em / 自定义 indent=3.00 |
| 18 | 书内样式开关（embedded CSS） | PASS — 开启=书内样式 indent=0.00，关闭后回落标准书籍样式 indent=2.00 |
| 19 | 书内 CSS 颜色生效 | PASS — `#112233` |
| 20 | 内联 style 覆盖样式表 | PASS — `#FF8800` |
| 21 | 自定义 CSS 生效 | PASS — `#008000` |
| 22 | CSS 层叠优先级（tag < class < id） | PASS — tag=蓝 / class=绿 / id=红，逐级覆盖 |
| 23 | CSS `!important` 覆盖 id | PASS — `#FFFF00` |
| 24 | 样式继承（颜色 / 字号） | PASS — color=`#123456`、font=20.0 px |
| 25 | 样式微调覆盖（首行缩进 / 对齐） | PASS — indent=1.20、居中=true |
| 26 | 畸形 CSS 容错 | PASS — 未 panic，解析出 0 条规则 |
| 27 | 四种模式排版 | PASS — 原书样式 2 页/14 块、标准书籍 1 页/14 块、标准 HTML 2 页/14 块、自定义 CSS 2 页/14 块 |
| 28 | 真实书籍四种模式渲染（样式表从 zip 读取） | PASS — 原书 19 块/3 页/缩进 2.00、标准书籍 19 块/3 页/缩进 2.00、标准 HTML 19 块/3 页/缩进 0.00、自定义 19 块/3 页/缩进 2.00 |
| 29 | 书内样式表读取（manifest CSS） | PASS — 1 个样式表，章节 `<style>` 0 字符 |
| 30 | 设置写入 / 读取 | PASS — `%APPDATA%\EPUBRust\settings.json`（主题 4 / 双栏 / 字号 24） |
| 31 | 主题与栏数持久化 | PASS — 重载后 theme=4 columns=2 font=24 spacing=1.8 |
| 32 | 阅读位置记忆 | PASS — 重载后 `Position { chapter: 1, block: 5 }` |
| 33 | 最近打开列表 | PASS — 1 条记录 |
| 34 | 损坏文件友好报错 | PASS — 「不是有效的 EPUB（ZIP 容器解析失败）：invalid Zip archive: Could not find EOCD / 请确认文件未损坏，且确实是 epub 格式。」 |
| 35 | 非 EPUB 文件处理 | PASS — 同上，按非 EPUB 拒绝，不崩溃 |
| 36 | 拖放打开：`.epub` 直接拖入被接受 | PASS — `handle_dropped` → `pick_epub_from_drop` → `open_path` 全链路命中，返回 `samples\sample-zh.epub` |
| 37 | 拖放打开：带引号路径可归一化 | PASS — 资源管理器复制出的 `"C:\…\书.epub"` 去引号后返回 `Ok("samples\\sample-zh.epub")` |
| 38 | 拖放打开：多文件里挑出可用 epub | PASS — 混入 txt 后仍挑出唯一 epub |
| 39 | 拖放打开：非 epub 给出可诊断提示 | PASS — 提示含文件路径、`Ctrl+O` 兜底与「管理员身份运行会被 Windows 阻止拖放」的 UIPI 说明 |
| 40 | 拖放打开：拖入文件夹可递归找到 epub | PASS — 目录递归命中 `samples\sample-style.epub` |
| 41 | 切书后目录跟随：旧打开结果作废、最新打开被采纳 | PASS — 用真实 `bg::Worker` 模拟「开 A → 提交排版 → 开 B」：`accept_open` 只采纳 B，A 的过期结果被丢弃 |
| 42 | 切书后目录跟随：当前目录属于第二本书 | PASS — 第二本 2 条 / 第一本 6 条，`flat_toc` 首条为「第一章 元素全覆盖」 |
| 43 | 大字号标题不被裁切：分页行高覆盖字形外框（垂直方向补充覆盖，水平方向见第 45–52 项） | PASS — 2 倍字号样章 12 行全部满足 `row_height ≥ 字形外框`（含 h1/h2/上下标/括号） |
| 44 | 大字号标题单页排版高度足够（垂直方向；用户反馈的真实根因是水平裁切，见第 45–52 项） | PASS — 3 个整段 + 2 个大字号标题块，分段高度均不小于行外框 |
| 45 | 居中标题首字完整可见（整行不平移出列左） | PASS — h1 首字「第」x=138.0..168.4，7 行全部落在 [0, 520] |
| 46 | 居中标题左右余量对称（修复未破坏居中） | PASS — 首行左右余量差 0.59px（阈值 2px） |
| 47 | 负 text-indent 不会把整段推出列左 | PASS — 注入 indent=-2em 的段落，块左偏移均为非负（7 行无左溢出） |
| 48 | 双栏下居中标题与正文水平不越界 | PASS — 双栏 7 行全部落在 [0, 520] |
| 49 | 右对齐段落贴住列右且不溢出 | PASS — 右端与列右间距 0.00px（阈值 2px） |
| 50 | 列表符号与引用竖线不被推出列左 | PASS — 5 个列表项（5 个符号）、1 段引用，共 7 行全部在列内 |
| 51 | 引用块左右对称缩进（右端不顶到列右） | PASS — 1 段引用，左右各收缩相同缩进 |
| 52 | 超长居中标题换行后仍不越界 | PASS — 3 行，单段最多 2 行（已换行），全部在版心内 |
| 53 | 双栏连续翻页可走到 100% | PASS — 40 节长章共 30 页 / 15 屏，从第 1 屏连续翻到末屏起点 28 不卡住，末屏覆盖到第 30 页；边界样例 `1/2`、`2/2`、`3/2`、`4/2`、`100/2`、`7/1` 全部正确 |
| 54 | KOReader 对齐：标题层级字号与页尾不孤立 | PASS — h1 25.6 px / 正文 16.0 px，2 个标题全部 `keep_next = true` |
| 55 | KOReader 对齐：正文首行缩进 + 两端对齐 | PASS — indent 2.00 em、justify 生效 |
| 56 | KOReader 对齐：图片不溢出正文宽度 | PASS — `max-width: 100%`，1 张图片宽度占比全部 ≤ 100% |
| 57 | KOReader 对齐：表格 / 分隔线 / 引用块结构完整 | PASS — 表格行 true / 分隔线 true / 引用 true |
| 58 | KOReader 微调：忽略出版方页边距 / 段间距 | PASS — 8 个文本块边距与内边距全部归零 |
| 59 | KOReader 微调：忽略出版方行高与字号 | PASS — 行高统一 `Tweak::BASE_LINE_RATIO = 1.50`，字号统一 16.0 px |
| 60 | 全书逐章水平裁切扫描（真实样书，单栏 + 双栏） | PASS — `sample-zh.epub` 6 章 / 单栏 265 行 + 双栏 265 行、`sample-style.epub` 2 章 / 单栏 34 行 + 双栏 34 行，全部行落在 `[0, 520]`；把书内 CSS（`text-align:center` 标题）真正喂进引擎后逐行核对，直接对应用户截图里被裁掉的「第一章 元素全覆盖」「第二章 纯文本文档」标题块。实测证据：`sample-style.epub` 首个标题「第一章 元素全覆盖」首行 `x = 146.0..374.5`（左余量 146.0、右余量 145.5，居中对称且整行在版心内），`sample-zh.epub` 首个标题「第1章 测试章节」首行 `x = 134.0..385.0` |

样式专项样书 `samples/sample-style.epub` 的差异点：章节 `<style>` 100 字符、23 块/2 页，四种模式页数出现明显分化（标准 HTML 与自定义 CSS 均为 3 页，原书与标准书籍为 2 页），并验证了无 CSS 的第二章在「原书样式」下自动回落标准书籍样式。

注：第 9 项性能数据为 release 构建；debug 构建同项为解析 1.1 ms / 分页 125.3 ms，体现 release 优化效果。

### 6.2 release 可执行文件启动冒烟测试

对象：`output\EPUBRust\EPUBRust.exe`（8,977,920 字节，构建时间 2026-12-04 21:31，含 5 项用户反馈缺陷修复 + 标题水平裁字根因修复 + 原书样式落地（版心/底色/装饰盒/头像）修复 + 本轮三项（卡片切页边框 / 头像解码链路 / 行内图行框高度）修复的最终版本）。测试环境：Windows 11 Build 22631。

| 场景 | 命令 | 观察窗口 | 结果 |
| --- | --- | --- | --- |
| 打开样式专项样书（标题水平裁字修复后的最终 release） | `EPUBRust.exe samples\sample-style.epub` | 8 s | 进程存活且 `Responding = True`，窗口标题 `EPUBRust — 样式渲染测试书`，工作集 125.8 MB，无 panic |
| 无参数启动（恢复上次书目） | `EPUBRust.exe` | 8 s | 进程存活，窗口标题 `EPUBRust — 样式渲染测试书`（恢复上次书目），工作集 125.4 MB，`Responding = True`，未立即退出 |
| 命令行打开指定文件 | `epubrust.exe samples\sample-zh.epub` | 8 s | 进程存活且 `Responding = True`，窗口标题同上，工作集 123.3 MB，未崩溃 |
| 打开样式专项样书（四种模式） | `epubrust.exe samples\sample-style.epub` | 8 s | 进程存活且 `Responding = True`，窗口标题 `EPUBRust — 样式渲染测试书`，工作集约 121.5 MB，样式引擎与 `@media` / `@font-face` 解析均无 panic |
| 打开损坏文件 | `epubrust.exe temp\broken.epub`（29 字节伪造） | 6 s | 进程存活且 `Responding = True`（标题 `EPUBRust`，停在欢迎页并提示错误），工作集 117.9 MB，无 panic、无退出 |

测试结束后均主动结束进程，无残留 `epubrust.exe` 进程。

交付目录中的副本 `output\EPUBRust\EPUBRust.exe`（SHA256 `5EC7245F825E8A8DE55C8217B432CECED1411EE7BAEE701EDBFD261591C5904F`，8,977,920 字节）与 `temp\target\release\epubrust.exe` 逐字节一致（两者 SHA256 相同）。

### 6.3 编译验证

```
cargo check --release   → Finished `release` profile [optimized] target(s) in 39.43s
cargo build --release   → Finished `release` profile [optimized] target(s) in 6m 27s（首次全量依赖）
```

性能优化改造后重新验证（引入后台线程模块 `bg.rs`）：

```
cargo check             → Finished `dev` profile, 0 error / 0 warning
cargo build --release   → Finished `release` profile [optimized] target(s) in 1m 27s, 0 warning
```

样式系统改造后重新验证（工具链 `stable-x86_64-pc-windows-gnu`，`CARGO_TARGET_DIR` 指向 `temp\target`，避免构建产物污染交付目录）：

```
cargo check --release --message-format short   → Finished `release` profile [optimized] target(s) in 8.13s，0 error
cargo build --release --message-format short   → Finished `release` profile [optimized] target(s) in 1m 39s，输出 temp\target\release\epubrust.exe（8,748,032 字节）
```

无编译错误；剩余 10 个 warning 均为非阻断项（`egui::Id::new` 已弃用、`css.rs` 少量未调用的辅助方法、`pagination.rs` / `html.rs` 个别字段暂未读取）。自检与冒烟测试期间未见 panic。

用户反馈 5 项缺陷修复后重新验证（工具链、target 目录同上）：

```
cargo build --release --message-format short   → Finished `release` profile [optimized] target(s) in 1m 08s，输出 temp\target\release\epubrust.exe（8,818,176 字节）
（标题水平裁字修复后）
cargo build --release                        → Finished `release` profile [optimized] target(s) in 1m 14s，输出 temp\target\release\epubrust.exe（8,826,368 字节，覆盖到 output\EPUBRust\EPUBRust.exe）
（新增全书逐章水平裁切扫描自检后）
cargo build --release --message-format short → Finished `release` profile [optimized] target(s) in 1m 12s，输出 temp\target\release\epubrust.exe（8,833,536 字节）
（第 60 项补充「首个标题实测范围」后最终重建）
cargo build --release --message-format short → Finished `release` profile [optimized] target(s) in 1m 10s，输出 temp\target\release\epubrust.exe（8,841,216 字节，覆盖到 output\EPUBRust\EPUBRust.exe）
epubrust.exe --selftest samples\sample-zh.epub     → 59 项，通过 59，失败 0，耗时 87 ms
epubrust.exe --selftest samples\sample-style.epub  → 59 项，通过 59，失败 0，耗时 87 ms
（新增全书逐章水平裁切扫描后）
EPUBRust.exe --selftest samples\sample-zh.epub     → 60 项，通过 60，失败 0，耗时 93 ms
EPUBRust.exe --selftest samples\sample-style.epub  → 60 项，通过 60，失败 0，耗时 97 ms
```

0 error，warning 由 10 个降到 9 个（顺带清掉了 `pagination.rs` 中「width 赋值从未被读取」一项）。

### 6.4 用户反馈 5 项缺陷修复记录

| # | 用户反馈现象 | 根因 | 修改点（文件 · 函数） |
| --- | --- | --- | --- |
| 1 | 把书拖到窗口没反应 | ① 窗口未显式开启 drag-and-drop；② 拖入路径未做引号/目录/多文件归一化，路径带引号即被判为非 epub 而静默失败；③ 失败无可见提示；④ 管理员身份运行时 Windows UIPI 会拦截来自资源管理器的拖放，用户无从判断 | `main.rs · viewport 配置`（`.with_drag_and_drop(true)`）；`app.rs · pick_epub_from_drop / find_epub_in_dir / handle_dropped`（去引号、多文件挑选、目录递归、失败 toast 含 `Ctrl+O` 与 UIPI 说明）；`app.rs · frame`（每帧处理 `raw.dropped_files`） |
| 2 | 先开 A 再开 B，点目录还是 A 的目录 | 打开任务与排版任务共用一个 seq，开 B 时会 A 的排版/打开结果 seq 不匹配被 `continue` 丢弃，`book` 停留在旧值；`flat_toc` 因此仍是上一本 | `bg.rs · Worker::mark_open / mark_layout / accept_open`（打开 seq 与排版 seq 分离，`latest_open` 记录最新一次打开）；`app.rs · pump`（用 `accept_open` 判定采纳，不再按旧的单 seq 丢弃）；`app.rs · on_opened / open_path`（切书时重置 toc 滚动、搜索态、失败章、`doc`、`inflight` 与窗口标题） |
| 3 | CSS 还原差，排版不如 KOReader 精致 | 默认样式表与迷你 CSS 引擎的覆盖不足：缺 `img max-width`、`figure/figcaption`、`border-collapse`、`sup/sub/small/code`、标题页尾孤立处理；`width/max-width` 百分比、`background/font` 简写、`break-before/after` 未解析；无 KOReader 式「忽略出版方页边距/行高/字号」开关 | `css.rs · UA_CSS / BOOK_CSS / Decls / Style / Tweak`（补 `keep_next`、`width_pct`、简写展开、百分比宽度、KOReader 风格元素规则、`BASE_LINE_RATIO = 1.5`）；`html.rs`（三个 tweak 开关分别作用于 margin/padding、`line-height`、`font-size`，图片百分比宽度并入 `ImageRef.width_pct`）；`settings.rs · StyleConfig`（新增 `ignore_margins / ignore_line_height / ignore_font_size` 并纳入 fingerprint）；`app.rs · draw_style`（样式面板新增三个 checkbox） |
| 4 | 有的标题显示缺半个字 | **实机截图证伪了「页底垂直裁切」的初判**：真实现象是标题整行**左侧**被水平裁掉若干字（「第一章 元素全覆盖」只显示「素全覆盖」）。根因是 egui/epaint 的 `halign` 语义——只有 `Align::LEFT` 从 0 开始摆行，`Center` 把行摆到 `[-w/2, +w/2]`、`Right` 摆到 `[-w, 0]`；`draw_pages` 直接用 `x = origin.x + seg.indent` 当绘制原点，居中标题因此整行左移半个行宽，左半行落到列左之外被裁。另有两处同类隐患：`padding-left` / `text-indent` 若为负直接累加进 `seg.indent` 会把整块推出列左；列表符号与引用竖线画在块左外侧，块左偏移不足时同样被裁 | `pagination.rs · Seg`（新增 `align_dx`；`indent` 语义收紧为「恒 >= 0，即块左 = 列左 + 合法内边距」）；`pagination.rs · place_block`（`padding` / `first_indent` 一律 `.max(0.0)`，负 `text-indent` 不再作为整块或首行左移；按 `block.align` 计算 `align_dx = width/2 | width | 0`；`width` 统一 `clamp(24.0, col_width)`；列表项为 marker 预留 `hang`；引用/代码块按 `bar_pad` 预留竖线并左右对称缩进）；`pagination.rs · push_seg`（所有 seg 保存非负 `indent` 与 `align_dx`）；`pagination.rs · Rule / Image 分支`（重置 `align_dx`）；`app.rs · draw_pages`（文字绘制原点改为 `block_x + seg.align_dx`；竖线/列表符号用 `block_x` 并夹在列内；裁切框只留 1~2 px 抗锯齿余量，不再靠扩大 clip 掩盖）；`css.rs · BOOK_CSS`（h4/h5/h6 由统一 1.05em 改为 1.1 / 1.0 / 0.92em 梯次） |
| 5 | 双栏有时卡住，读到 49.6% 后后面章节出不来 | ① 双栏末屏起点用 `pages - cols` / `pages - pages % cols`，页数整除栏数时算出空白末屏，翻页停在原处；② 末屏判定不跨章，最后屏无法进入下一章；③ spine 里含 nav/cover 等无可排版内容的项，跳过去排版为空且无提示，表现成"卡在百分比上不动" | `app.rs · last_page_start / page_start_for / set_page / page_step`（末屏起点改为 `((pages-1)/cols)*cols`；`page_step` 在末屏按 `readable_neighbour` 跨章前进）；`app.rs · readable_neighbour / goto_chapter`（跳过排版失败章、裁剪章号越界）；`app.rs · pump`（排版失败不再静默，toast 提示并记入 `failed_chapters`） |

### 6.4.1 缺陷 4 的反向验证（证明自检能抓住原 bug，而不是靠放宽裁剪框掩盖）

- 把自检 `hclip_scan` 的绘制原点临时改回修复前的 `seg.indent`（去掉 `align_dx` 补偿），重新编译后跑 `sample-style.epub`：**6 项 FAIL**，其中第 45 项报 `块0 第0行 左端 -122.0 越出列左`、第 60 项对真实样书报 `第0章/1栏 块0 第0行 左端 -114.0 越出列左` —— 正好对应用户截图里「第一章 元素全覆盖」只剩「素全覆盖」、「第二章 文本书籍」只剩「文本书籍」。
- 恢复 `seg.indent + seg.align_dx` 后两本样书均 60/60 通过。因此裁剪框只保留单栏 2 px、双栏 2~6 px 的抗锯齿余量，任何超过 1 px 的水平越界都会在自检中暴露，不再通过放宽 clip 掩盖问题。

### 6.4.2 样式还原逐项复核（对齐 KOReader 精致排版）

| 检查项 | 结论 | 依据 / 本轮改动 |
| --- | --- | --- |
| `p` 首行缩进是否与 `margin` 重复叠加 | 不叠加——首行缩进只折算成首行前置缩进（`from_byte == 0` 分支生效），段间距另走 `margin` 通道 | `pagination.rs · place_block / push_seg`；自检第 55 项 `indent 2.00 em` |
| `h1`–`h6` 字号与上下间距比例 | h1 1.6em / h2 1.4em / h3 1.2em / h4 1.1em / h5 1.0em / h6 0.92em，标题 `keep_next` 避免页尾孤立 | `css.rs · BOOK_CSS`（本轮把 h4/h5/h6 从统一 1.05em 改为 1.1/1.0/0.92 梯次）；自检第 54 项 h1 25.6 px vs 正文 16.0 px |
| 行高 | 基准 1.5 倍，并且分页行高取「行高 × 字号」与「字形外框」的较大值，大字号标题不留上下截断 | `css::Tweak::BASE_LINE_RATIO`、`pagination.rs · row_height`；自检第 43/44 项 |
| 居中 / 右对齐 | 居中左右余量对称（差 0.59 px），右对齐右端与列右间距 0.00 px，均无溢出版心 | `pagination.rs · align_dx`、`app.rs · draw_pages`；自检第 46/49 项 |
| 图片居中且不超过栏宽 | `img { max-width: 100% }` + 百分比宽度折算，等比缩放后宽度占比 ≤ 100% | `css.rs · BOOK_CSS`、`html.rs · ImageRef.width_pct`；自检第 56 项 |
| 表格边框 | `border-collapse` 与 `border-*` 解析到位，单元格以竖线分隔、`th` 居中加粗 | 自检第 57 项；第 5.4 节元素表 |
| `blockquote` 缩进 | 左侧竖线 + 左右对称缩进（本轮新增右缩进 `right_pad`），竖线预留 `bar_pad`，右端不再顶到列右 | `pagination.rs · place_block`；自检第 50/51 项 |
| 列表符号与悬挂缩进 | `hang ≥ marker 宽 + 间隙`，跨行文字对齐正文左边界，符号夹在列内 | `pagination.rs · place_block`；自检第 50 项 |
| 超链接样式 | 颜色 + 下划线；外链走系统浏览器、内链按字符索引精确跳锚点 | `html.rs`、`app.rs`；第 5.4 节 |
| 页边距是否被正文块二次压缩 | 书内 `body` 边距合并为单一 `padding_left_em`（上限 20em），不会再对每个块重复收缩；「忽略出版方页边距」开关可整体归零 | `html.rs`、`settings::StyleConfig`；自检第 58 项 |

### 6.5 原书样式落地修复（`Discovery精华-01.epub`，本轮）

**现象**：同一本书在别的阅读器里是「窄版心 + 帖子卡片边框 + 标题下分隔线 + 楼号头像 + 引用块底色」的论坛排版，EPUBRust 却是「满宽贴边、无框线、无底色、头像丢失、行距偏松」。

**根因：不是 CSS 没解析，而是解析出来的东西绘制层根本不读。** 用 `--diag` 可复现这条断裂链：

- `--diag` 证明 CSS 侧完全正常：`OEBPS/style.css` 2699 字节、25 条规则全部解析，`h1.thread-title` 拿到 `font 22.2 / bold / line 1.45 / border=true / keep_next`，`div.post` 拿到 `padding 0.7em / border=true / margin 0.85em`，`p.tx` 拿到 `indent 2em / line 1.62 / justify`，`body` 拿到 `margin: 0 0.6em` 与 `background: #ffffff`。
- `html.rs::parse_chapter` 也已把这些折算成 `Chapter.margin_left_px / margin_right_px / page_bg / boxes: Vec<BoxRange>`，`pagination::build_doc` 又已把跨块装饰盒转成逐页 `BoxRect`、把段首小头像登记成 `Seg.lead`。
- 但旧 `app.rs::draw_pages` 只用 `origin.x / col_w` 画文字、图片、表格线、分隔线，**`Doc.margin_left / margin_right / col_width / page_bg / boxes / lead` 一个都没消费**。于是「CSS 解析了，画面上看不出来」。

**改动点**：

| # | 问题 | 修改点（文件 · 函数） |
| --- | --- | --- |
| 1 | 版心没生效：正文贴列左右边，与参考图「窄版心」不符 | `pagination.rs · Doc` 新增 `col_width`；`build_doc` 用 `body` 的左右内缩算出 `ml/mr`（各 `clamp` 到列宽 22%），`inner_w = raw_w - ml - mr` 作为真实排版宽度，`Doc.margin_left/margin_right` 记录实际值；`app.rs · draw_pages` 取 `text_x = x0 + doc.margin_left`、`inner_w = doc.col_width` 作为所有元素的基准 |
| 2 | 版心左右不对称：右侧总比左侧宽 | `html.rs · parse_chapter` 的 `margin_right_px` 旧实现只取 `margin-right`，丢了 `body` 的 `padding-right`（左侧是把 `margin-left` 与 `padding-left` 合并进 `padding_left_em` 的），改为 `(margin_right_em + pad_right_em) * body_px` 并同样 `clamp(0, 240)` |
| 3 | 页面底色（`body background`）完全没画 | `app.rs · draw_pages` 新增：`doc.page_bg` 有值时按整列区域填充，并用 `ink_on(bg, fg)` 按相对亮度重算文字色，保证浅底深字可读 |
| 4 | 帖子卡片边框 / 标题分隔线 / 引用块底色全部丢失 | `app.rs · draw_pages` 遍历 `doc.boxes.iter().filter(|b| b.page == idx)`，调用新增的 `paint_deco_box` 画背景、圆角、四边边框；新增 `border_line` 支持 CSS `solid / dashed / dotted`；跨页盒只在首段画上边、末段画下边，不画断口 | 
| 5 | 楼号小头像（`p > img` 行内图 + `float`）位置错乱或压住正文 | `pagination.rs · Seg.lead` 由元组改为结构体 `Lead { path, size, dx, dy, deco }`，`dx` 显式给出相对版心左边界的位移，绘制层不再靠猜；`app.rs` 头像矩形以 `text_x + ld.dx` 为基准 |
| 6 | 卡片右框线被裁成半截 | `pagination.rs · finish()` 装饰盒右边界从 `(col_w + pad_right).clamp(...)` 改为 `x1 = col_w.max(x0 + 4.0)`——右内边距已计入版心，再叠加就会把外框推到列外被裁 |
| 7 | 首行缩进在两端对齐下失效（缩进被推到行首左侧，头像被正文压住） | `pagination.rs · place_text / build_job`：首行缩进不再靠「前置等宽空格字形」实现，改为「首行单独收窄行宽 + 抬高该片段 `indent`」，`row_cap` 保证首行只放一行；`build_job` 删除 `first_indent` 参数。居中 / 右对齐块不参与首行让位（对齐补偿量按满行宽推导，收窄会顶出版心） |

**对这本书的实测落地结果**（`--diag` 新增 Doc 级输出，直接读绘制层用的数据）：

```
章节 2 … thread_0002_0002_0002_2852370.xhtml blocks=3815
   Doc: margin_left=10.8 margin_right=10.8 col_width=498.5 page_bg=#ffffff boxes=2552 lead_segs=996
```

- 版心：列宽 520 px 下左右各内缩 10.8 px（= `body margin: 0 0.6em` × 17.9 px 基准字号），版心 498.5 px，左右严格对称。
- 装饰盒：该章生成 **2552** 个逐页矩形（帖子卡片外框、标题下虚线分隔、引用块、楼号块），全部以版心右边界为界。
- 楼号头像：**996** 个 `Lead`，与本章「楼层：996」完全吻合，说明每一层的头像都进了排版并被绘制。
- 页面底色：`#ffffff` —— 原书 CSS 明确写的是 `html, body { background: #ffffff }`，所以**参考图里的浅灰底是那款阅读器的护眼/纸色主题，不是这本书的原书样式**；EPUBRust 的「原书样式」模式如实还原为白底，「标准书籍样式」与主题切换可得到浅灰纸面。

### 6.6 原书样式剩余三项缺陷修复（`Discovery精华-01.epub`，续 6.5）

6.5 解决了「CSS 解析了但绘制层不消费」的断裂链，本轮继续处理三个遗留的表观问题。三项都不是「风格没调好」，而是**渲染链路上各有一段数据被丢弃**。

#### 6.6.1 卡片上下边框与背景色：先核原书声明，再加色

先回到原书 `OEBPS/style.css`（2699 字节，全书唯一 CSS）逐条核对，不做任何推测：

```css
html, body { background:#ffffff; color:#000000; margin:0 0.6em; }
div.post    { border:1px solid #000000; border-radius:8px; padding:0.6em 0.7em 0.55em;
              margin:0.85em 0; page-break-inside:avoid; }
p.post-head { border-bottom:1px dotted #000000; }
img.av      { width:1.7em; height:1.7em; border:1px solid #000000; border-radius:50%;
              margin-right:0.4em; vertical-align:middle; }
span.floor  { display:inline-block; min-width:2.4em; border:1px solid #000000; }
```

**结论：原书对 `.post` / `.thread` 只声明了 `border` 与 `border-radius`，没有声明任何 `background`。** 因此卡片内部必须保持白底——参考图里那种"卡片浅色填充"来自那款阅读器的纸色/护眼主题，不是这本书的样式。本轮据此**没有新增任何背景色**（`--diag` 实测该章「带背景 0」），只修边框。

边框丢失的真实原因在**分页切页**：`pagination.rs · emit()` 生成装饰盒时原本 `y0 = top - pad_top`、`y1 = bottom + pad_bottom`，当卡片正好排在页首时 `top - pad_top` 落到页顶之上，上边框被列裁切框吃掉；跨页卡片在中间页则是两条竖线敞口、没有横线。

| 修改点 | 内容 |
| --- | --- |
| `pagination.rs · emit()` | 新增 `col_h` 参数，`y0` / `y1` 分别 `max(page_top)` / `min(page_bot)`，盒矩形不再越出当前页 |
| `pagination.rs · build_doc()` | 实现 CSS `page-break-inside:avoid`：有装饰盒的块先 `snapshot()` 试探排版，跨页且整块高度 `≤ 页高 × 0.92` 时 `restore()` 后换页重排（新增 `Layout::snapshot / restore`，保存 page/y/segs/decos/indent/align_dx/bar/table_row/marker/lead） |
| `app.rs · paint_deco_box()` | 新增 `page_h` 参数；绘制条件由 `br.first` / `br.last` 改为 `(br.first \|\| at_top)` / `(br.last \|\| at_bot)`，跨页卡片在页顶、页底补同一 `border` 声明的横线（颜色、线宽仍取自 `edge(b_top/b_bottom)` 与 `border_line()`，不引入新颜色） |

对整章超过一页的容器盒（内容本身 > 1 页，无法整块保页）不做强行不拆页，只补切页边框——`--diag` 的「跨页盒样本」显示这类盒多为 `p2 h=635.1`、`p1 h=615.7`（页高 660）。

#### 6.6.2 楼层头像只显示纯灰方块：头像从未进入解码队列

**先查是不是外链**：`--diag` 抽出第 1 章 `thread_0001_0001_0001_3478897.xhtml`，74 个 `<img>` 全部是相对路径——`../images/b01_av_0005.gif`（头像）、`../images/b01_img_2860.jpg`（正文图），**没有一个 http 外链**。EPUB 内 `images/` 共 1152 张（jpg 1076 / png 64 / gif 12),头像 6 个 `b01_av_0001.gif`~`b01_av_0006.gif` 均为合法 `GIF89a`（如 `b01_av_0005.gif` 607 字节），`html.rs` / `util.rs` 的路径解析单测也早已证明 `../images/a.png` 能正确归一为 `OEBPS/images/a.png`。**所以不是路径问题、不是缺资源。**

**真正原因**：`bg.rs` 的图片装载入口只认"块级图片"，而头像在排版层被转成了段首行内图 `Seg.lead`：

- `bg::chapter_images()` 原先只收集 `BlockKind::Image | BlockKind::Cover` 的 `b.image`，头像对应的 `block.lead_img` 被跳过 → 后台从不解码；
- `bg::missing_images()`（当前页缺图补取）原先只识别 `SegKind::Image { path }`，同样忽略 `seg.lead` → 翻到该页也不会补取；
- 于是 `app.rs` 头像分支里 `book.images.get(&ld.path)` 恒为 `None`，只能画一个灰方块。

| 修改点 | 内容 |
| --- | --- |
| `bg.rs · chapter_images()` | 增加 `keep` 去重闭包，把 `b.lead_img.src` 一并纳入预解码列表 |
| `bg.rs · missing_images()` | 遍历当前页 segs 时，除 `SegKind::Image` 外，若 `seg.lead` 存在且未加载、未重复，把 `ld.path` 加入待取队列（`app.rs · refill_images()` 据此提交布局线程补解码头像纹理） |
| `app.rs · draw_pages()` 头像分支 | 有纹理时：`ld.deco.radius_px ≥ min(size) × 0.45` 判定为圆形（原书 `img.av { border-radius:50% }`），用新增的 `circle_texture()`（32 段三角扇 Mesh + 圆形 UV 裁切）绘制，非圆形仍用 `painter.image`；随后按 CSS `border` 画描边（圆形 `Shape::circle_stroke`、矩形 `rect_stroke`）；**无纹理时保留灰块，但增加矩形描边与 hover 提示「头像未加载：路径（宽×高px）」**，把"静默失败"变成可见说明 |

自检第 66 项直接验证这条链路：`段首头像 OEBPS/Text/avatar.png 已进入缺图队列=true（队列 1 项），标记已加载后不再重复请求=true`。

#### 6.6.3 第 1 章行内文字重叠 / 串字：行框高度没算行内图

用 `--diag` 的 seg 明细定位：带 `lead` 的首行 seg 高度只有 `29 px`，而头像按 `img.av { width:1.7em; height:1.7em }` 排出来是 `33.3 × 33.3 px`（`--diag` 实测 `33.3x33.3 dx=14.9`）。头像下沿比行框底多出约 4 px，压到下一行文字顶部，读起来就是"串字 / 重叠"。

这不是 `Seg` 相互重叠（实测 `seg 垂直重叠对数=0`），也不是图片与基线冲突（`vertical-align:middle` 已按 `dy` 处理），而是**行框高度取值**问题：浏览器行框高 = `max(行高, 行内替换元素外层高度)`，旧实现只用了文字行高。

| 修改点 | 内容 |
| --- | --- |
| `pagination.rs · place_text()` 行框高度 | `visible` 由常量改为可变：若存在 `lead`，取 `need = ld.size.y + ld.dy`，`need > visible` 时抬升到 `need` |
| `pagination.rs · place_text()` 分页判定 | 页尾判定由 `self.y + acc + h` 改为先算 `need`，首行有 `lead` 时 `need = max(need, ld.size.y + ld.dy)`，避免页尾头像溢出页底被裁 |

`--diag` 新增两项针对本问题的统计：`seg 垂直重叠对数`（相邻 seg `w[0].bottom() - w[1].y > 0.5`）与`头像压字数`（`s.y + ld.dy + ld.size.y` 相对 `s.bottom()` 与下一段 `y`），以及`装饰盒越界数`、`装饰盒分类`、`跨页盒样本`。

#### 6.6.4 实测数据（本轮 release 构建）

```
章节 0 cover.xhtml                             Doc: margin_left=10.8 margin_right=10.8 col_width=498.5 page_bg=#ffffff boxes=1   lead_segs=0
章节 1 thread_0001_0001_0001_3478897.xhtml     Doc: margin_left=10.8 margin_right=10.8 col_width=498.5 page_bg=#ffffff boxes=151 lead_segs=57
  seg 垂直重叠对数=0   样本=[]
  装饰盒越界数=0/151   样本=[]
  装饰盒分类: 总数=151 跨页分段=30 带背景=0 带上边=90 带下边=133
  头像压字数=0   样本=[]
```

- 装饰盒 151 个全部落在列内（`0/151` 越界），`带背景=0` 与原书「`.post` 无 background 声明」一致，`带上边 90 / 带下边 133` 由 `border-bottom` 分隔线（`p.post-head`）与卡片外框共同构成。
- 头像 `lead_segs=57`，与第 1 章可见楼层数一致；`头像压字数=0`，行框抬升生效。
- GUI 实拍复核（1600×900 全屏截图 → 正文区 2 倍放大）：卡片**四边闭合**、卡片内部**纯白**、楼号旁头像**显示图案而非纯灰块**、行间**无笔画压行**。

```
--selftest sample-style.epub              → 66 项，通过 66，失败 0，242 ms
--selftest sample-zh.epub                 → 66 项，通过 66，失败 0
--selftest Discovery精华-01.epub (96 MB)  → 66 项，通过 66，失败 0，3579 ms
cargo build --release（gnu，CARGO_TARGET_DIR=temp\target） → Finished in 1m 46s，0 error
```

交付件：`output\EPUBRust\EPUBRust.exe`，8,977,920 字节，构建时间 2026-12-04 21:31，SHA256 `5EC7245F825E8A8DE55C8217B432CECED1411EE7BAEE701EDBFD261591C5904F`，与 `temp\target\release\epubrust.exe` 逐字节一致。冒烟：打开 96 MB 原书 12 s 后 `Responding=True`、工作集 235.1 MB、窗口标题 `EPUBRust — Discovery 精华（第 01 卷）`，结束后无残留进程。

### 6.7 渲染层三项缺陷修复（真实 GUI 截图复现，续 6.6）

用户用真实 GUI 截图指出三项新问题，全部以「实机复现 → 代码定位 → 反向验证」为准，不以单一统计自证。

#### 6.7.1 长段落上下两行文字叠印：`Seg` 不重叠，但绘制层把整段文本整块落墨

**现象**：第 1、2 章长段落中，同一 y 位置同时出现两份不同换行的文字，而旧自检的「seg 垂直重叠对数=0」依旧为 0。

**根因**：`pagination.rs` 把段落切成多个 `Seg` 时，每个 `Seg` 只记录本片段的可见高度 `height`，但携带的 `galley` 是**从本片段起点一直到段落末尾的完整排版结果**。`app.rs::draw_pages` 的文本分支原本直接 `painter.galley(Pos2::new(x, y), galley.clone(), ink)` 整块落墨，于是每一个片段都会把属于后续片段的行也画出来。`Seg` 区间本身确实不重叠，所以旧统计永远为 0；屏幕上却是两套断行互压——这正是「自检通过但肉眼叠印」的原因。

| 修改点 | 内容 |
| --- | --- |
| `pagination.rs · seg_row_bottom()` | 新增公共函数：遍历 `galley.rows`，用 `PlacedRow.pos.y + Row.size.y` 求**完整落在本片段内的最后一个行底**。段首带行内头像时 `Seg::height` 被抬到头像高（比行高多约 4 px），只能按真实行底裁剪 |
| `app.rs · text_seg_clip()` | 裁剪矩形改为 `下沿 = y + seg_row_bottom(galley, height) + 1.5`，左右各留 1 px、上沿 1.5 px；绘制改为 `painter.with_clip_rect(gclip).galley(...)` |
| `app.rs ·` 链接命中区 | 命中高度由整块 galley 改为 `seg.height`，避免不可见行抢点击 |
| `selftest.rs` | 新增「文字片段绘制不越界（不叠印）」：按**与绘制层同一函数**算裁剪下沿，复核其是否越过下一段顶部；同时统计「若沿用旧版整块落墨会多画出多少行」作为反向验证 |

反向验证（`output\verify\selftest_after.txt`）：

```
[PASS] 文字片段绘制不越界（不叠印） — 复核 6714 个文字片段，裁剪下沿越过下一段顶部的有 0 个；
       按旧版整块落墨口径会有 742 个片段多画出 1441 行文字（即叠印来源）；样本 []
```

即：旧口径下确有多画的 1441 行文字，新口径为 0 —— 说明这项自检能抓住原 bug，而不是靠放宽容差遮过去。

#### 6.7.2 超长卡片末页底边被页边界截掉

`app.rs · paint_deco_box()` 的贴页底判定原本用 `(page_y0 + page_h - br.rect.bottom()).abs() <= 0.75`，抗锯齿与亚像素定位会让差值略超 0.75，末页底边就被判为「不在页底」而不补画。

| 修改点 | 内容 |
| --- | --- |
| `app.rs · paint_deco_box()` | `at_bot` 容差放宽到 `(线宽 × 0.5 + 1.5).max(2.0)`；画底边时若线心下沿超出页底，则整条线上移进页内（`page_bot_screen - 0.25 - 线宽/2`），保证最后一页能看见完整底边 |
| `selftest.rs` | 新增「卡片跨页/末页边框闭合无敞口」，判定口径与 `paint_deco_box()` 完全一致（含放宽后的贴页底容差），统计 `b_top` / `b_bottom` 该补未补的盒段 |

实测：`盒段敞口 0 处（缺上边或下边）`。

#### 6.7.3 连续翻页 / 切章后假死、CPU 归零、画面双帧叠印

分三处处理，分别对应三种成因：

| 成因 | 修改点 |
| --- | --- |
| 后台 worker 不持有 egui `Context`，排版/补图结果就绪时无法主动 `request_repaint`，只靠输入事件唤醒会出现「结果已在通道、画面停在旧帧」（观感 = 假死、CPU 归零） | `app.rs · request_repaint()`：`inflight.is_some()` 时给 80 ms 低频兜底唤醒 |
| 失败图片（含外链 429）没有被 UI 记住，每帧都被当作「缺图」重新提交后台重排版，形成无休止的静默重排循环 | `bg::DocRes` 新增 `failed_imgs`；`app.rs` 以 `img_failed: HashSet<(chapter, path)>` 记录，`refill_images()` 跳过已失败项；`submit_layout()` 新增 `quiet` 参数，静默补图不再每帧 `request_repaint()`，改为 `request_repaint_after(140ms)` |
| 后台任务若因解码异常或通道丢失而永不返回，`ensure_doc()` 会无条件永久返回 `Loading`，翻页与切章全被吞掉 | `Inflight` 新增 `since` 时间戳；超 12 s 主动放弃在途标记并提示「后台排版超时，已取消本次任务」，下一次调度可重新提交 |

**双帧叠印的客观核验**（`output\verify\frames\`，`temp\framediff.ps1` 实机取样）：

```
still-a vs still-b : 变化像素 0/1402688 = 0.0000%   （同页连拍两张，完全一致）
rapid-b vs settled : 变化像素 0/1402688 = 0.0000%   （连翻 10 页后稳定帧一致）
rapid-a vs settled : 变化像素 154/1402688 = 0.0110%（仅光标本级差异，非整帧重影）
```

整帧叠印会表现为数十万像素级差异（如 30%~100%），实测最大 0.011%，可判定无旧帧残留。

**连续翻页 + 切章实机采样**（`output\verify\after\status.log`，17 次 PageDown + 3 次 Ctrl+→）：

```
chapter1 resp=True cpu=1.64 ws=248.6MB
chapter2 resp=True cpu=1.88 ws=246.8MB
chapter3 resp=True cpu=2.12 ws=247.6MB
final: Responding=True CPU=2.23s ws=245.6MB not_responding_samples=0
```

#### 6.7.4 本轮实测与交付

```
cargo build --release（gnu，CARGO_TARGET_DIR=temp\target） → Finished in 1m 50s，0 error
--selftest Discovery精华-01.epub (96 MB) → 68 项，通过 68，失败 0，2859 ms
```

交付件：`output\EPUBRust\EPUBRust.exe`，8,991,232 字节，SHA256 `16F4DEAB487C3C4A36D7E9E13160C69F41E82DD7CD94ED773F593D857A65413F`。

证据目录：`output\verify\before\`（修复前实机截图，叠印复现）、`output\verify\after\`（修复后实机截图 + `status.log`）、`output\verify\frames\`（帧一致性取样）、`output\verify\selftest_after.txt`、`output\verify\build_after.txt`。

**未修复项（如实标注）**：正文中 `pda.com` 附件链接图片报 `HTTP 429`，属目标站点网络限流，本地无法解决；本轮只做到「失败一次后不再重复提交、不再引发无休止重排」，不宣称这些外链图片已能显示。

---

## 7. 性能优化（实测对比）

### 7.1 原问题

初版把打开、章节解析、分页排版、图片解码全部放在 egui 的 UI 线程里同步执行，同时图片纹理缓存无上限、空闲常驻重绘，导致：

- 打开大书（多章 + 大图）时窗口长时间不出内容，用户感受为"卡死"；
- 连续翻章后工作集只涨不落（纹理只 `insert` 不淘汰）；
- 空闲时仍按固定频率重绘。

### 7.2 改造内容

| 方向 | 具体做法 | 代码位置 |
| --- | --- | --- |
| 打开 / 解析后台化 | 新增工作线程 `epubrust-worker`，`Job::Open` 负责 `Epub::open`、spine、OPF、目录拍平、封面降采样解码，完成后经 `Sender` 回传 `BookMeta`，UI 侧 `pump()` 按任务代号（seq）丢弃过期结果 | `src/bg.rs`、`app.rs::open_path / pump / on_opened` |
| 排版后台化 | `Job::Layout` 在后台完成章节读取、XHTML→块、`pagination::build_doc`，只把 `Arc<Doc>` 与纹理交回 UI；UI 期间显示加载页（Spinner + 文案），窗口保持可拖动、可缩放 | `app.rs::ensure_doc / submit_layout / draw_loading` |
| 图片降采样 | 解码前按"显示宽度 × 2 倍像素"计算 `max_edge`（上限 2048），再叠加 400 万像素上限双重约束；封面单独限 512 px | `bg.rs::decode_image`（`IMG_MAX_EDGE` / `IMG_MAX_PIXELS` / `COVER_EDGE`） |
| 纹理 LRU | `ImageStore` 改为带 `bytes` / 命中时钟的 LRU，双上限：最多 48 张纹理、合计 64 MB；超限时显式 `tex_manager().write().free(id)` 释放 GPU 资源；当前页纹理若已被淘汰，由 `refill_images()` 只补解码该页图片（不重新排版） | `app.rs::IMG_BUDGET_BYTES / IMG_MAX_TEX / evict / refill_images`、`bg.rs::missing_images` |
| 移除常驻重绘 | 删除 `request_repaint_after(200ms)`；改为事件驱动：加载中立即重绘、工具栏自动隐藏与 toast 倒计时才按最晚截止时间请求一次，其余空闲帧不重绘 | `app.rs::request_repaint` |
| 缓存有界 | 章节缓存 `CHAPTER_CACHE_CAP = 4` 条 LRU；排版结果只保留当前章（尺寸/字号/行距/栏数/主题任一变化才重排）；图片尺寸表只存宽高，不驻留原图字节 | `bg.rs::ChapterCache`、`app.rs::CachedDoc` |
| 字体 | 不新增字体注册，仍只装系统三款字体（正文 / 粗体 / 标题），避免图集随字号档位膨胀 | `src/fonts.rs` |

### 7.3 实测数据

样本：`big-book.epub`（8.96 MB / 52 章 / 12 图）与 `heavy-book.epub`（首章 10 张大图），同一台 Windows 11 机器、同一套测量脚本，仅切换 exe。

**big-book.epub（10 s 空闲 + 连翻 60 章）**

| 指标 | 优化前 | 优化后 | 变化 |
| --- | --- | --- | --- |
| 启动 → 窗口出现 | 531 ms | 221 ms | −58% |
| 启动 → 标题就绪 | 531 ms | 322 ms | −39% |
| 打开峰值工作集 | 214.9 MB | 183.0 MB | −32 MB |
| 打开后稳定工作集 | 148.1 MB | 131.6 MB | −17 MB |
| 连翻 60 章后工作集 | 258.5 MB | 171.2 MB | −87 MB（−34%） |
| 空闲 CPU（60 s 平均） | 0.01% | 0.00% | 均低于 1% |

**heavy-book.epub（20 s 空闲 + 翻章 12 次）**

| 指标 | 优化前 | 优化后 | 变化 |
| --- | --- | --- | --- |
| 启动 → 窗口出现 | 2767 ms | 219 ms | −92% |
| 启动 → 标题就绪 | 2869 ms | 320 ms | −89% |
| 打开峰值工作集 | 397.2 MB | 183.2 MB | −214 MB（−54%） |
| 打开后稳定工作集 | 261.4 MB | 171.7 MB | −90 MB |

**连续翻 100 章的内存曲线（MB）**：优化前 174.3 → 232.5（第 50 章）→ 237.1 一路爬升；优化后 131.5 → 163.7（第 50 章）→ 166.0 后收敛，回翻 50 章仍为 165.9。

**首帧时间线**（`EPUBRUST_BENCH=1`）：egui 就绪 100–107 ms、系统字体装好 117–124 ms、首帧绘制完成 122–129 ms；此后 `book opened` 在 206–208 ms 完成（52 章元数据解析），正文 `layout ready` 355 ms（普通章） / 1506 ms（10 张大图章）——这段全在后台线程，期间窗口可正常交互。

> 首帧 122–129 ms 略高于 100 ms 的设计目标，其中约 100 ms 属进程与 OpenGL 驱动加载、17–19 ms 为读取系统字体（`msyh.ttc` 等约 44 MB），UI 自身首帧只占 4–5 ms。空载（0.01 MB 小书）稳定工作集 125.6 MB，是"不装任何正文"的固定成本。

### 7.4 稳定性

`stress.py` 用真实窗口消息压测：80 次快速翻页、10 次随机缩放、8 次切主题、6 次切栏、字号行距调整、目录/搜索开关、End/Home、连续 10 次切章——进程全程存活、`IsHungAppWindow` 事件 0、无 panic；工作集 175.6 → 182.9 MB（翻页）、缩放后峰值 204.3 MB、收尾 201.9 MB，不再出现优化前的 400 MB 级占用。当时 16 项自检全部通过（样式系统改造后扩至 35 项，用户反馈缺陷修复后扩至 51 项，标题水平裁字修复后扩至 60 项，见第 6 章）。

### 7.5 复现方法

```powershell
$env:EPUBRUST_BENCH = "1"       # 打开后在 stderr 打印阶段耗时
.\EPUBRust.exe big-book.epub
```

完整的原始数据、trace 与脚本清单见 [`perf/perf-log.md`](perf/perf-log.md)，同目录另有各轮 `measure-*.json` / `plateau-*.json` / `stress-*.json` 与 `bench-log-after.txt`。

---

## 8. 已知限制

1. **迷你 CSS 引擎，不是完整浏览器引擎**：支持第 5.3 节列出的选择器、声明与单位，不支持 `float`、多列布局 `columns`、`position`、flex / grid、`::before` / `::after` 伪元素内容、`:hover` / `:focus` 动态伪类；外链 CSS（`<link href>`）不加载，只读 zip 内的样式表与章节 `<style>` / 元素 `style=""`。HTML 侧不实现完整 HTML5 语义，`svg` / `object` / `iframe` / `audio` / `video` / `nav` 直接忽略。
2. **表格**：以"一行一个排版块 + 单元格以竖线分隔"呈现，不是真正的网格布局；`colspan` 以间距占位，`rowspan` 忽略，单元格级纵向对齐不生效。
3. **内嵌字体**：`@font-face` 仅支持 sfnt 格式（TTF / OTF）的 `src: url()`，WOFF / WOFF2 与多字体 `src` 兜底列表只取首个可解析项；字体损坏或格式不支持时跳过并计入「不可用」，回退系统字体。
4. **图片**：支持 PNG / JPEG / GIF / WebP / BMP（由 `image` crate 解码）；SVG 与 MathML 公式不支持，直接跳过或以纯文本呈现。超大图会先降采样，极端尺寸图片可能被裁切。
5. **目录跳转粒度**：目录条目跳到对应章节起始；章节内 `#fragment` 锚点可精确定位到锚点所在块（按字符索引转字节偏移），但跨章节 `href="other.xhtml#frag"` 只跳到该章节起始。
6. **搜索**：仅在当前章节内定位（命中段落即跳页），不支持跨书 / 跨章全文检索与高亮标记。
7. **双栏**：可用宽度 < 620 px 时强制单栏；双栏不做过栏衔接的视觉指示。
8. **平台**：字体路径写死为 `C:\Windows\Fonts`，仅在 Windows 上可用（Windows 以外会回退到 egui 内置字体，中文显示为方框）。
9. **配置**：配置文件为明文 JSON，未做加密；不支持多套配置切换 / 书签 / 批注 / 朗读 / 竖排。
10. **加载提示**：书打开后元数据约 0.2 s 就绪，首章排版在后台继续；含多张大图的章节可能显示 1–2 s 的加载提示（Spinner + 文案），此时窗口可拖动、可缩放，但正文尚未出现。
11. **图片缓存**：纹理 LRU 上限为 48 张 / 64 MB，超限即淘汰；被淘汰的图片再次翻回时需重新解码（数十毫秒级），可能出现极短的"图未出现即补上"。
12. **排版缓存**：只保留当前章的排版结果；切章、改字号/行距/栏数/主题/切换样式模式/改样式微调都会触发后台重排，前后章节不做预排版。
13. **内存基线**：受系统 CJK 字体影响，空载工作集约 125 MB（其中三款系统字体常驻约 44 MB）；实测数据见第 7 节与 `perf/perf-log.md`。
14. **拖放与权限**：程序以管理员身份运行时，Windows UIPI 会阻止来自资源管理器（普通权限进程）的拖放，这是系统层面限制，程序无法绕过；此时状态栏会提示改用 `Ctrl+O`。拖放相关链路由自检第 36–40 项覆盖，真实鼠标拖放需在非管理员权限下人工验证。

---

## 9. 许可

本项目以 MIT 协议发布，全文见 [LICENSE](LICENSE)。
