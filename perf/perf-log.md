---
AIGC:
    Label: "1"
    ContentProducer: 001191440300708461136T1XGW3
    ProduceID: f704a8a7f741e45ee2c1d03a2be26832_08684be0ef6f11f1afe3525400ffa3eb
    ReservedCode1: vJQbN0eg5Sr6/5t5LKLYJd4iStSk8JWVyPCWq1ookJeUzbGlZtwynRv06VzkHzk+FBO8C/UOMfV8UcnwQLDLXQpya2ynkvDF8+LnwOElSQqnCI3PyqOvHAS+U+Z2PvUQsrC5PVy+JlSel9M8rH8XMUjumlL18PHPfndR85nk7+sqbVXUDtnhW50I5qY=
    ContentPropagator: 001191440300708461136T1XGW3
    PropagateID: f704a8a7f741e45ee2c1d03a2be26832_08684be0ef6f11f1afe3525400ffa3eb
    ReservedCode2: vJQbN0eg5Sr6/5t5LKLYJd4iStSk8JWVyPCWq1ookJeUzbGlZtwynRv06VzkHzk+FBO8C/UOMfV8UcnwQLDLXQpya2ynkvDF8+LnwOElSQqnCI3PyqOvHAS+U+Z2PvUQsrC5PVy+JlSel9M8rH8XMUjumlL18PHPfndR85nk7+sqbVXUDtnhW50I5qY=
---

# EPUBRust 性能实测日志

本文件记录一次完整的"优化前 / 优化后"性能实测，原始数据（JSON + trace）与本文件同目录。

- 实测日期：2026-12-03 ~ 2026-12-04
- 机器：Windows 11 Build 22631（物理机，非虚拟机）
- 优化前二进制：`epubrust-before.exe`，8,284,160 字节，SHA256 `75BED0E3608E53433F36159197EDCFEE24071D757930F185EEB2C6B614B977E6`
- 优化后二进制：`epubrust-after.exe`，8,391,680 字节，SHA256 `9A8555C8FF28416E674A2678BD0C229E4EE9A935BCBE2212E2AB2A1BB53E421B`
- 两次测量脚本、测量机、系统状态一致，仅在两者之间切换 exe 与书籍

## 1. 压测样本

用 `gen_book.py` 生成，结构与真实中文书籍一致（EPUB 3，`META-INF/container.xml` + OPF + nav.xhtml + toc.ncx + CSS + 章节 XHTML + 内嵌图片）：

| 样本 | 大小 | 章节 | 图片 | 特点 |
| --- | --- | --- | --- | --- |
| `big-book.epub` | 8.96 MB | 52 章 | 12 张 | 长文本为主，每张图片分散在不同章节 |
| `heavy-book.epub` | 8.96 MB | 52 章 | 12 张（首章 10 张） | 第一页即含 10 张大图，放大"打开即卡死"的典型场景 |

## 2. 测量方法

| 脚本 | 采集内容 | 做法 |
| --- | --- | --- |
| `measure.py` | 启动到窗口出现、到标题就绪、打开峰值/稳定工作集、空闲 CPU、连续翻章后内存 | `CreateProcess` 后以 8 ms 间隔轮询 `EnumWindows` + `GetWindowTextW` 判定窗口与标题；`IsHungAppWindow` 累计"无响应"时长；`psutil` 采集 RSS 与 CPU 时间；空闲阶段窗口保持前台、不做任何输入 |
| `plateau.py` | 连续翻章的内存曲线（前 50 章 + 回翻 50 章，每 10 章采样一次） | 向窗口投递 PageDown / PageUp，观察工作集是否收敛到平台 |
| `stress.py` | 稳定性：80 次快速翻页、10 次随机缩放、8 次切主题、6 次切栏、字号行距、目录/搜索、End/Home、连续切章 | 真实窗口消息 + 按键，全程 `IsHungAppWindow` 采样，结束截图留证 |
| `EPUBRUST_BENCH=1` | 首帧与后台阶段耗时时间线 | 程序内置 stderr 日志（`bench_log`），只统计耗时，不影响逻辑 |

所有脚本与原始输出：见同目录 `measure-*.json`、`plateau-*.json`、`stress-*.json`、`trace-*.txt`、`bench-log-after.txt`。

## 3. 主对比：big-book.epub（10 s 空闲 + 连续翻章 60 次）

| 指标 | 优化前 | 优化后 | 变化 |
| --- | --- | --- | --- |
| 进程启动 → 窗口出现 | 531 ms | **221 ms** | −58% |
| 进程启动 → 标题就绪（书籍已解析） | 531 ms | **322 ms** | −39% |
| 打开过程中窗口无响应累计 | 0 ms | 0 ms | 持平 |
| 打开峰值工作集 | 214.9 MB | **183.0 MB** | −32 MB |
| 打开后稳定工作集 | 148.1 MB | **131.6 MB** | −17 MB |
| 空闲 CPU（10 s 平均） | 0.00% | 0.00% | 持平 |
| 连续翻 60 章后工作集 | 258.5 MB | **171.2 MB** | −87 MB（−34%） |
| 翻章期间 CPU 均值 | 0.76% | 0.87% | 同量级 |

> "无响应"为 0 不代表旧版不卡：旧版把解析、排版全放在窗口创建之后的首帧里同步做，窗口在完成前不绘制，Windows 会把这段计为"启动"而非"未响应"。旧版的用户感受是"点了没反应、白屏/黑屏几秒"，新版是先出窗口与加载提示，正文在后台就绪。

## 4. 重图场景：heavy-book.epub（20 s 空闲 + 翻章 12 次）

| 指标 | 优化前 | 优化后 | 变化 |
| --- | --- | --- | --- |
| 进程启动 → 窗口出现 | 2767 ms | **219 ms** | −92% |
| 进程启动 → 标题就绪 | 2869 ms | **320 ms** | −89% |
| 打开峰值工作集 | 397.2 MB | **183.2 MB** | −214 MB（−54%） |
| 打开后稳定工作集 | 261.4 MB | **171.7 MB** | −90 MB |
| 连续翻 12 章后工作集 | 266.5 MB | **170.5 MB** | −96 MB |
| 空闲 CPU（20 s 平均） | 0.01% | 0.00% | 持平 |

## 5. 长翻内存曲线：是否"越翻越大"

`plateau.py`，big-book.epub，前 50 章 PageDown + 回翻 50 章 PageUp，单位 MB：

| 阶段 | 优化前 | 优化后 |
| --- | --- | --- |
| 刚打开 | 174.3 | 131.5 |
| 翻 10 章 | 189.5 | 139.8 |
| 翻 20 章 | 204.3 | 146.8 |
| 翻 30 章 | 205.9 | 152.7 |
| 翻 40 章 | 219.4 | 158.3 |
| 翻 50 章 | 232.5 | 163.7 |
| 翻 60 章 | 234.0 | 164.7 |
| 翻 70 章 | 235.1 | 165.6 |
| 翻 80 章 | 236.2 | 166.0 |
| 翻 90 章 | 237.0 | 166.1 |
| 翻 100 章 | 237.1 | **166.0（已收敛）** |
| 静置 1 s | 237.0 | 165.9 |
| 全程无响应次数 | 0 | 0 |

结论：优化前是单调爬升（章节与图片纹理只进不出，−0 淘汰），优化后在 50 章附近到达平台（约 166 MB）不再增长，符合 LRU 上限预期。

## 6. 首帧与后台阶段时间线（`EPUBRUST_BENCH=1`）

big-book.epub：

```
egui context ready   106.5 ms
fonts installed      124.3 ms
app constructed      124.6 ms
first frame done     129.4 ms   ← 窗口已可交互（拖动/缩放/菜单）
book opened          207.6 ms   ← 52 章 spine、OPF、目录、封面解析完成（后台线程）
layout ready         355.1 ms   ← 第 0 章排版完成（8 页 / 1 图）
```

heavy-book.epub：

```
egui context ready   100.0 ms
fonts installed      117.2 ms
app constructed      117.5 ms
first frame done     121.7 ms
book opened          205.9 ms
layout ready        1506.2 ms   ← 第 0 章含 10 张大图，解码+排版在后台，期间窗口正常响应
```

说明：首帧 122–129 ms 中约 100 ms 是进程启动（EXE 与 OpenGL 驱动加载）、17–19 ms 是系统字体读取（`msyh.ttc` 18.8 MB 等）。egui 自己的首帧绘制只占 4–5 ms。也就是说，用户看到窗口时界面已经可用，剩下的时间都在后台。

## 7. 空载基线

小书 `sample-zh.epub`（0.01 MB，6 章）在同一台机器上：窗口 223 ms 出现，稳定工作集 **125.6 MB**。即本程序的固定成本约 125 MB，其中系统字体常驻 44.2 MB（`msyh.ttc` 18.8 + `msyhbd.ttc` 16.1 + `simhei.ttf` 9.3），其余为 OpenGL 上下文、egui 与图像解码库。压测书 8.96 MB 打开后只比空载多 6 MB（131.6 MB），说明新增占用主要受图片纹理预算控制。

## 8. 稳定性压测（stress.py，heavy-book.epub）

| 项 | 优化前 | 优化后 |
| --- | --- | --- |
| 进程存活到结束 | 是 | 是 |
| 窗口无响应事件 | 0 | 0 |
| 工作集变化（80 次翻页阶段） | 400.3 → 408.0 MB | 175.6 → 182.9 MB |
| 工作集变化（缩放/主题/栏位/目录/搜索） | 回落后约 297.6 MB | 峰值 204.3 MB，回落后 201.9 MB |
| 崩溃 / panic | 无 | 无 |

## 9. 自检回归

优化后 `--selftest` 仍为 **16 项全部通过、0 失败**，总耗时 146 ms；第 9 项性能：前 4 章解析 0.3 ms、单双栏分页 5.9 ms。
*（内容由AI生成，仅供参考）*
