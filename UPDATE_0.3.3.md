---
AIGC:
    Label: "1"
    ContentProducer: 001191440300708461136T1XGW3
    ProduceID: f704a8a7f741e45ee2c1d03a2be26832_49265db3f23a11f1913e525400dc9a98
    ReservedCode1: LiPEgAM247c/ZBbNEXAMTF8UpOynycEuuFuV5cdoYaS1X7DL2C6rn+8aYdWahSklCzw8XUABabcuD/gseOUzyyy9i4e/OSGlfKECSXgPklDobWUGFdXKp3I8iWsOUzJXjgKgRYKbjI7lDnEanBfytNWInEToj/KonE7FYzlMPlR9Tnx7tksx3/P/V18=
    ContentPropagator: 001191440300708461136T1XGW3
    PropagateID: f704a8a7f741e45ee2c1d03a2be26832_49265db3f23a11f1913e525400dc9a98
    ReservedCode2: LiPEgAM247c/ZBbNEXAMTF8UpOynycEuuFuV5cdoYaS1X7DL2C6rn+8aYdWahSklCzw8XUABabcuD/gseOUzyyy9i4e/OSGlfKECSXgPklDobWUGFdXKp3I8iWsOUzJXjgKgRYKbjI7lDnEanBfytNWInEToj/KonE7FYzlMPlR9Tnx7tksx3/P/V18=
---

# Epub Reader 0.3.3 更新说明

发布日期：2026-12-07
适用范围：Windows 10 / 11（x64）
相对版本：v0.3.2 → v0.3.3（v0.3.2 的 PDF / DjVu / 20 种格式能力保持不变）

---

## 一、本次落地的新需求（6 项）

| # | 需求 | 实现 | 怎么用 |
| --- | --- | --- | --- |
| 1 | 图片左键放大悬浮 | 左键单击正文插图，弹出黑幕 + 居中放大图；任意点击或 `Esc` 关闭；打开期间该图纹理被钉住不被 LRU 淘汰 | 鼠标左键点图；右键仍是「复制原图到剪贴板」 |
| 2 | 阅读位置记忆恢复 | 分页模式记到「章节 + 块」，滚动模式额外记「章节内进度比例（0–1）」；重开书直接回到上次位置 | 无需设置，关闭再打开自动生效 |
| 3 | 多看样式 | 新增第 2 种内置样式 `Mode::Duokan` + `DUOKAN_CSS`：正文首行缩进 2em、行高 1.8、段距 0.7em、标题 / 段落 / 引用 / 诗歌 / 目录 / 脚注各自样式、中文标点禁则与挤压悬挂、Windows 本地中文字体回退链、图片居中不拉伸、链接低调、兼容 `duokan-footnote-content` / `duokan-footnote-item` 与标准 EPUB 脚注降级 | 工具栏「样式」或 `Ctrl+Shift+2`（样式快捷键整体变为 1–5：原书 / 多看 / 标准书籍 / 标准 HTML / 自定义） |
| 4 | 统一设置按钮与设置内容 | 工具栏新增「设置」，`Ctrl+,` 打开统一设置窗口：阅读与界面（翻页方式、菜单栏自动隐藏、字号 / 行距 / 页边距 / 栏间距）、样式（默认 CSS、书籍自带 CSS、内嵌字体、样式微调）、在线更新、文件关联、恢复默认设置。所有控件先改本地副本，**关闭窗口时统一落地**，涉及排版的项按当前位置重排 | 工具栏「设置」或 `Ctrl+,` |
| 5 | 在线更新 | 工具栏新增「更新」按钮；启动 3 秒后自动检查，间隔满 24 小时才再查；用系统自带 PowerShell 查 GitHub `asuplive/EPUBRust` 的 releases/latest，语义化版本比较，界面显示「当前版本 / 是否最新」，并提供 GitHub 仓库、最新版本下载页、蓝奏云下载页三个入口 | 「更新」按钮或设置窗口「检查更新」 |
| 6 | 设为 EPUB 默认打开程序 | 写 `HKCU\Software\Classes`：`EPUBRust.epub` ProgID + `.epub` 默认值 + `OpenWithProgids` + `Applications\EpubReader.exe`；接管前把原值备份进 `OriginalAssoc`，「移除关联」按备份还原而不是简单清空 | 设置 → 文件关联 →「设为 EPUB 默认打开程序」/「移除关联」；命令行 `--assoc-status` / `--assoc-set` / `--assoc-clear` |

另外顺带的两处调整：工具栏支持「自动隐藏」（3 秒无操作隐藏，默认开，可在设置里固定显示）；`Esc` 现在是「关图片浮层 → 关搜索 / 样式 / 帮助 / 最近 → 退沉浸模式」的优先级顺序。

---

## 二、验证结果

| 项 | 结果 |
| --- | --- |
| 单元测试 | `40 passed; 0 failed`（v0.3.2 为 39 项，新增注册表输出解析 1 项） |
| 无窗口自检 | `--selftest samples\sample-zh.epub` → **102 项全部通过**，耗时 0.3–0.7 s，PDF / DjVu / `.lnk` 均 PASS |
| GUI 实测 | 工具栏新按钮、设置窗口全部分区、多看样式排版、滚动翻页、位置记忆（整屏 / 滚动两种）、图片放大浮层（左键开 / 左键关 / `Esc` 关）、在线更新状态、文件关联接管与还原，均逐项截图核对通过 |
| 便携包验证 | 解压后独立运行自检 102/102 通过；`--assoc-status` 正常输出，`exe` 哈希与源码目录一致 |

实测中发现并修复的真实缺陷：`Esc` 无法关闭图片放大浮层——`Esc` 已被映射为 `Action::Escape`，但该分支只处理搜索 / 样式 / 帮助等面板，没有优先关闭浮层；现已在分支最前面插入浮层判断，并复位点击抑制标志，避免下一次点击被误吞。

---

## 三、交付物

| 文件 | 大小 | SHA256 |
| --- | --- | --- |
| `Epub Reader 0.3.3.exe` | 10,901,504 B | `44C867D4A296F49C32E37E58ED8B9833411AFE6952DD0ED92F91C43C1C4EC2C9` |
| `Epub Reader 0.3.3 (portable).zip` | 12,793,339 B | `DB7A6EB8C288165A6A22EFD7FB762ADEBECDDEEC5A6328D1649D2E8685748EC5` |
| `README.md` | — | 完整说明文档，已同步到 0.3.3 |

便携包内容：`Epub Reader 0.3.3.exe` + `README.md` + `pdfium.dll` + `tools\`（`ddjvu.exe` 及其 15 个配套 DLL），解压即用，不需要安装。

---

## 四、升级须知

1. PDF / DjVu 仍依赖随包组件：只拷单个 exe 时这两种格式会给出中文缺组件提示，其余 18 种格式不受影响。
2. 沿用旧配置可直接升级：`%APPDATA%\EPUBRust\settings.json` 新增字段（`page_mode`、`auto_hide_bar`、`auto_update`、`lanzou_url`、`last_update_check`、`Position.progress`）缺失时按默认值补齐，旧记录不会失效。
3. 默认值：翻页方式=整屏翻页、菜单栏自动隐藏=开、自动更新检查=开、样式=原书样式；需要长期固定工具栏时到设置里关掉「菜单栏自动隐藏」。
4. 文件关联只写当前用户级注册表，不需要管理员权限；若系统「默认应用」里已有手动指定的强关联，Windows 可能仍按用户选择打开，需要到系统设置里确认。
5. 在线更新按钮只负责「检查版本 + 打开下载页」，不会静默下载或自动替换程序。
*（内容由AI生成，仅供参考）*
