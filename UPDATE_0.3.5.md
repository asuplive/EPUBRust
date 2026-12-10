---
AIGC:
    Label: "1"
    ContentProducer: 001191440300708461136T1XGW3
    ProduceID: f704a8a7f741e45ee2c1d03a2be26832_27b3a88af32a11f1ba5f525400ffa3eb
    ReservedCode1: yxKUEM5mYlM7U6UBt++kBbuI6yBlZNatGmJcqBS5dzKFasdoD2padJEOzvKmcSrZOQDSV1EgA/I8wsaVn7c3gC1edhq2NFS76vgSxOV1QBotnTAuC+V/UK0l2o6xkEXCfubkZ5II4uxvWtPi3yDbYokVkpnxcHukPj7dLrg7Y8k1y1uJB2vrS7yRx7k=
    ContentPropagator: 001191440300708461136T1XGW3
    PropagateID: f704a8a7f741e45ee2c1d03a2be26832_27b3a88af32a11f1ba5f525400ffa3eb
    ReservedCode2: yxKUEM5mYlM7U6UBt++kBbuI6yBlZNatGmJcqBS5dzKFasdoD2padJEOzvKmcSrZOQDSV1EgA/I8wsaVn7c3gC1edhq2NFS76vgSxOV1QBotnTAuC+V/UK0l2o6xkEXCfubkZ5II4uxvWtPi3yDbYokVkpnxcHukPj7dLrg7Y8k1y1uJB2vrS7yRx7k=
---

# Epub Reader 0.3.5 更新说明

> 主题：MOBI / AZW3 打开报「PDB 记录偏移顺序异常，文件可能已损坏」——彻底解决，并把这两类格式的排版做干净。

## 1. 现象

现场文件（`G:\书`）：

| 文件 | 格式 | 大小 |
| --- | --- | --- |
| 成功就靠.mobi | MOBI（PalmDOC 压缩） | 1,976,677 B |
| 微信帝国：张小龙的内争与外伐.azw3 | AZW3 / KF8（Huffman/CDIC 压缩） | 202,820 B |

用旧版本打开，两者都弹「PDB 记录偏移顺序异常，文件可能已损坏」，书打不开。

## 2. 根因（三处独立缺陷）

1. **PDB 记录表多算一个哨兵项**（0.3.4 已修）：记录表按 `78 + 8*(n+1)` 读取，比真实项数多算一项，导致每条记录起点后移，`compression` / `encryption` 字段读歪，误报「偏移逆序」。正确做法是按 `78 + 8*n` 读 n 项，最后一条记录终点用文件末尾补齐。
   → 用户手上若是 0.3.4 之前的版本，看到的正是这条中文报错。

2. **AZW3 的 HUFF/CDIC 压缩从未实现**（0.3.4 只会回一句「暂不支持解压」）：AZW3/KF8 常见 `compression = 17480`（`0x4448`），正文记录必须先用 `HUFF` 码表 + `CDIC` 词典做 Huffman 展开才能得到 XHTML。0.3.4 里这条路径直接返回错误。

3. **MOBI 的 PalmDOC 记录尾部未裁剪**（本轮新发现）：每条文本记录尾部带有 trailer / multibyte 重叠字节，未裁剪就送进解压器，会把二进制当正文，表现为大量 U+FFFD 替换字符（本书 209 处，出现在 CIP 数据与正文中间）。

## 3. 本轮改动

| 文件 | 改动 |
| --- | --- |
| `src/formats/palm.rs` | ① 新增 `trailing_trimmed`：按 MOBI 头 extra flags（`0xE2`）解析 multibyte / trailers，逐条剔除尾部 trailer 与多字节重叠；② 新增 `HuffCdic`：`HUFF` 码表（`codelen` / `term` / `mincode` / `maxcode` 闭区间）+ `CDIC` 词典（偏移表 `16+off` 取 blen、数据 `18+off`、高位标记明文/压缩短语、压缩项递归展开并回填）；③ `extract_text` 的 `COMPRESSION_HUFFCDIC` 分支由「暂不支持」改为真正解压；④ PalmDOC 分支同样先裁剪再解压；⑤ 解压后统一按 PalmDOC 头 `text_len` 截断，避免尾部资源混入正文；⑥ `chapters_by_headings` 修正：`strip_markup` 拍平后必须先滤空行再取标题，否则每章标题被当成重复标题跳过，目录退化成「第 1/2/3 部分」 |
| `src/selftest.rs` | 新增 `--text <book> <out.txt>`（导出各章纯文本，用于正文质量核对）、`--raw <book> <out.html>`（导出解压后的原始标记，用于结构核对） |
| `Cargo.toml` / `assets/app.rc` | 版本 0.3.4 → 0.3.5（`FILEVERSION` / `PRODUCTVERSION` 与字符串版本一并改为 0.3.5.0，exe 文件属性 FileVersion / ProductVersion 均为 0.3.5.0） |
| `src/settings.rs` | 新增出厂内置常量 `DEFAULT_LANZOU_URL = https://wwr.lanzoui.com/b01i62ui6d`、`LANZOU_CODE = 9di0`；`Settings::default()` 的 `lanzou_url` 由空改为该地址；`Settings::load()` 对旧配置里为空的 `lanzou_url` 自动补齐并回写（用户自填过的不覆盖） |
| `src/update.rs` | `UpdateState::default()` 的 `lanzou` 同步取内置地址，避免首帧更新面板蓝奏按钮空白 |
| `src/app.rs` | 设置窗口标题改为「设置 — 版本 0.3.5」，蓝奏地址输入框旁新增「复制提取码」按钮（写入剪贴板 `9di0`）与提取码提示行；帮助窗口标题与内容显示版本号，并在蓝奏地址后标注提取码 |
| `src/main.rs` / `src/app.rs` | 主窗口标题改为「Epub Reader 0.3.5」，打开书籍后标题为「Epub Reader 0.3.5 — 书名」；欢迎页正文新增「版本 0.3.5」 |

## 4. 验证结果（本机实测）

### 4.1 两本书的实际打开结果

| 文件 | 结果 | 目录 | 章节 | 正文 |
| --- | --- | --- | --- | --- |
| 成功就靠.mobi | OK，13.9 ms | 43 条 | 43 章 | 130,847 字，替换字符 0 |
| 微信帝国：张小龙的内争与外伐.azw3 | OK，16.1 ms | 6 条（真实章节名） | 6 章 | 11,940 字，替换字符 0 |

AZW3 目录由「第 1/2/3 部分」恢复为书内真实标题：目录 / 与权力先离后合的政治隐形者 / 失败天才的商业翻身 / 颠覆之初的内部"狼斗" / 独裁者的控制之舞 / 人性操控师的性与暴力。

### 4.2 正文质量

- 解压后原始标记：40631 字节（AZW3）、234116 字符（MOBI），`<p>` 段落 136 / 2350 个，`<h2>` 标题 6 个
- 替换字符（U+FFFD）：**0**（修复前 MOBI 为 209 处）
- 残留 CSS / HTML 关键字（`position:`、`font-size`、`!important`、`kindle:flow`）：**0**
- 与参考实现（calibre `mobi` 包解包出的 EPUB）逐段比对：段落边界与中文内容一致

### 4.3 回归自检

`--selftest samples\sample-zh.epub` → **总计 88 项，通过 88，失败 0**（39.7 s），其中含「MOBI 打开与阅读」「AZW3 打开与阅读」「支持格式全部可打开并排版」三项。

### 4.4 版本号与蓝奏云可见性（本轮实测）

| 位置 | 实际显示 |
| --- | --- |
| 主窗口标题 | `Epub Reader 0.3.5`（打开书籍后为 `Epub Reader 0.3.5 — 书名`） |
| 欢迎页 | `版本 0.3.5` |
| 设置窗口 | 标题 `设置 — 版本 0.3.5`；蓝奏云地址输入框预填 `https://wwr.lanzoui.com/b01i62ui6d`，旁有「复制提取码」按钮与提示 `蓝奏云提取码：9di0` |
| 帮助窗口 | 标题 `快捷键与说明 — 版本 0.3.5`，正文显示版本与蓝奏云地址（含提取码） |
| 文件属性 | 两个 exe 的 FileVersion / ProductVersion 均为 `0.3.5.0`，Win7 版导入表已无 `combase.dll` |

## 5. 产物

| 文件 | 大小 | SHA256 |
| --- | --- | --- |
| `Epub Reader 0.3.5.exe` | 9,712,640 B | `C30665523B948DE04C0AAAFD8AA00D0FD2F47396D129B3703B4C4E141AAEF7D4` |
| `Epub Reader 0.3.5-win7.exe` | 9,757,696 B | `4D2D5AD2E9DD821C02180BE3DCE78DEBAD639937B53C5AB7D55CE5C70664CF4F` |

- 两个都是单文件 exe，无任何外部 dll / 子目录，拷一个文件即可运行。
- `win7` 版按 `x86_64-win7-windows-gnu` 目标构建（`build-std` 自带 std），并把静态导入的 `combase.dll!CoTaskMemFree` 重定向为 `ole32.dll!CoTaskMemFree`，避免 Windows 7 缺少 `combase.dll` 导致启动失败；GUI 启动存活与两本书打开均已在 Windows 11 上验证，Win7 实机待用户确认。

## 6. 命令行核验方式

```
Epub Reader 0.3.5.exe --open "G:\书\成功就靠.mobi"
Epub Reader 0.3.5.exe --open "G:\书\微信帝国：张小龙的内争与外伐.azw3"
Epub Reader 0.3.5.exe --text "G:\书\微信帝国：张小龙的内争与外伐.azw3" out.txt
Epub Reader 0.3.5.exe --selftest samples\sample-zh.epub
```

## 7. 已知边界

- 未加密（`encryption = 0`）的 MOBI / AZW3 全部可读；带 DRM 的文件仍按原逻辑给中文提示，不做绕过。
- KF8 的精细锚点（`sigil_toc_id` 一级的页内跳转）尚未解析，目录按书内 `<h1>`~`<h6>` 切章；本书 6 条标题与参考 EPUB 的 `toc.ncx` 完全一致。
- MOBI 6 中「部分标题页 + 短引言」会被切成较短章节（本书最短 83 字），这是按标题切分的正常结果，不影响阅读顺序。
*（内容由AI生成，仅供参考）*
