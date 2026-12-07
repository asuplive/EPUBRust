---
AIGC:
    Label: "1"
    ContentProducer: 001191440300708461136T1XGW3
    ProduceID: f704a8a7f741e45ee2c1d03a2be26832_1718d912f26211f1ba5f525400ffa3eb
    ReservedCode1: scdAsgUXyhqkLbmMr6+c/Or9I7J3UN0FwIWYf4+9BoMErQhApgZFb7o5WBsuqoOaS6kMx5QZ6FjnRxkFaXVvGbzsXPy6NvycjGs1gjtUVKpSPTGoYNRK/19oU0Y6TGTEZYtBf2JlgMXW/0weRHQyDBpVeAu/PaJikpJZGilQgkWQWnzxf3SqhvfIEh8=
    ContentPropagator: 001191440300708461136T1XGW3
    PropagateID: f704a8a7f741e45ee2c1d03a2be26832_1718d912f26211f1ba5f525400ffa3eb
    ReservedCode2: scdAsgUXyhqkLbmMr6+c/Or9I7J3UN0FwIWYf4+9BoMErQhApgZFb7o5WBsuqoOaS6kMx5QZ6FjnRxkFaXVvGbzsXPy6NvycjGs1gjtUVKpSPTGoYNRK/19oU0Y6TGTEZYtBf2JlgMXW/0weRHQyDBpVeAu/PaJikpJZGilQgkWQWnzxf3SqhvfIEh8=
---

# Epub Reader 0.3.4 更新说明

发布日期：2026-12-08

本版是「修问题 + 收范围」的版本：修好 MOBI / AZW3 完全打不开的硬故障、修好 TXT 目录的斜形缩进，同时把支持格式收敛为 EPUB / TXT / MOBI / AZW3 四种，取消 PDF / DjVu 等 16 种格式与全部外部组件，发布即**单个 exe**。

---

## 一、修复：MOBI / AZW3 打不开（PDB 记录偏移顺序异常）

**现象**：打开任何 `.mobi` 或 `.azw3` 都提示「PDB 记录偏移顺序异常，文件可能已损坏。」，一本书都读不了。

**根因**：PDB 记录表被按 `78 + 8*n + 8` 解析（多算了一个并不存在的结尾哨兵），首条记录的起点因此整体后移 8 字节，随后把正文首字节当成 `compression` / `encryption` 读取，得出「偏移逆序」或「带 DRM 加密」的错误判断。

**修复**：按规范读 `n` 项偏移（`78 + 8*n`），最后一条记录的终点用文件长度补齐；偏移不再因逆序直接报错，越界值收敛到文件长度。

**结果**（Project Gutenberg《Pride and Prejudice》，Release 二进制）：

| 文件 | 修复后 |
| --- | --- |
| `pg1342.mobi`（540 KB） | 打开成功 62 ms，目录 62 条，卷首 + Chapter 1…61，正文正常 |
| `pg1342.azw3`（25 MB KF8） | 打开成功 303 ms，目录 75 条，卷首 + Chapter I. / CHAPTER II. …，正文正常 |

同时改进了正文清洗：HTML 标签按块级扫描换行（`p` / `div` / `br` / `h1-h6` / `mbp:pagebreak` 等），`head` / `style` / `script` 整段丢弃，数字实体正常还原，不再出现正文与 CSS 粘连。

## 二、修复：TXT 目录斜形分布

**现象**：目录里第二部分比第一部分多缩进一格、第三部分再多一格，形成斜梯。

**根因**：目录树生成函数 `toc_entries` 的递归终止条件写成 `if lv < level && !out.is_empty()`，对全是同级的章节（TXT / MOBI / AZW3 都属于这种）会把后一条同层条目当成前一条的子节点，逐级嵌套下去。

**修复**：终止条件改为 `if lv < level`，并把首层基准取第一条的层级，兼容起始就是二级标题的文件。

**结果**：含「第 1 部分 / 第 1 章」混合层级的测试文件，目录 15 条全部为顶层，无任何递增缩进；EPUB 自己的多级 nav / ncx 层级不受影响。

顺带修了 TXT 切章的两处误判：`CHAPTER I.` 这类英文标题末尾的句号不再被当成正文句子丢弃；`第 3 章` 这种带空格的中文序号也能识别；标题后面没有正文的空章、以及重复标题都会被跳过，不再出现成片空目录。

## 三、格式收敛：只保留 EPUB / TXT / MOBI / AZW3

取消的格式（源码模块一并删除，打开时给中文提示）：PDF、DjVu、XPS、CHM、DOC、FB2 / FB3、ODT、RTF、HTML、CBZ / CBT / CB7、PDB。

| 项 | 0.3.3 | 0.3.4 |
| --- | --- | --- |
| 支持格式 | 20 种扩展名 + `.lnk` | **4 种 + `.lnk`** |
| 外部组件 | `pdfium.dll`（约 7.9 MB）+ `tools\ddjvu.exe` 及 15 个 DLL | **无** |
| 依赖 crate | 含 `sevenz-rust`、`libchm`、`cfb`、`libloading` | 全部移除 |
| 发布形态 | exe + dll + tools 目录 | **单个 exe** |
| exe 大小 | 10,901,504 B | **9,683,968 B** |

打开已取消格式时的提示示例：「0.3.4 起已取消 PDF 格式支持，现在只支持 epub / txt / mobi / azw3。」

## 四、验证

- 自检：`Epub Reader 0.3.4.exe --selftest samples\sample-zh.epub` → **88 项全部通过，0 失败**（234 ms）。
- 单元测试：`cargo test` → **48 passed / 0 failed**，新增 6 项针对本轮缺陷的回归用例（目录层级 3 项、TXT 切章 3 项）。
- 真实书验证：Gutenberg MOBI / AZW3 各一本，均正常打开、目录与正文完整。
- 单文件验证：exe 目录下不放任何 dll / 子目录，四种格式均可打开。

## 五、交付物

| 文件 | 大小 | SHA256 |
| --- | --- | --- |
| `Epub Reader 0.3.4.exe` | 9,683,968 B | `E009FC8AB7C0E535FB6D16364D8C6FBC862D9B648D33C008142E5B46F9116F94` |

不需要安装，双击即用；不需要 `pdfium.dll`，也不需要 `tools\` 目录。

## 六、已知限制（不变项）

- 不支持 DRM 加密的 MOBI / AZW3，打开时给明确中文提示。
- MOBI / AZW3 的章节按正文标题行切分，目录为平铺一级，不做 Kindle 原生 NCX 层级还原。
- `azw`（旧版，未加密时可改名 `.mobi` 打开）、`kfx`、`lit` 仍不支持。
*（内容由AI生成，仅供参考）*
