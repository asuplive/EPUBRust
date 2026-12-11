# Epub Reader 0.4.3 更新说明

发布日期：2026-12-11

## 文件关联：点一次就真正接管（不再弹「打开方式」对话框）

### 问题

0.4.0 起「设置 → 文件关联 → 设为默认」只写 `HKCU\Software\Classes` 的 ProgID 与扩展名
映射，最后一步靠弹出系统「打开方式」对话框让用户再点一次。实际上：

- 对话框里如果没勾上「始终使用此应用」或者被取消，**关联根本没接管**；
- 即使写完，双击 `.epub` 仍然由别的阅读器打开——资源和用户的感觉就是「点不了/接管不了」。

根因在于 Windows 10/11 资源管理器双击文件时读的是
`HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\FileExts\<ext>\UserChoice`，
其中 `Hash` 是 Windows 的防篡改签名（算法公开但不是标准 MD5），
签名不一致的键会被系统**静默重置**，所以程序不能用普通方式写这个键。

### 修复

新增 `src/userchoice.rs`，按 SetUserFTA / PS-SFTA 的做法直接写 UserChoice：

1. 删掉旧的 UserChoice 键（Windows 保护已存在的键，写值会 err=5，删了重建才可行）；
2. 重建键并写入 `ProgId = EPUBRust.<ext>`；
3. 读该键的 LastWriteTime（按分钟截断，16 位十六进制）作为签名时间戳，
   连同 `.ext + 用户 SID + ProgId + experience` 一起算出 `Hash` 写入：
   - `experience` 从 `shell32.dll` 里实际读取（读不到用已知常量兜底）；
   - 用户 SID 由进程令牌 `TokenUser` 取得；
   - 跨分钟边界时自动重算，读回不一致则报错（不会假装成功）；
4. 写 `ApplicationAssociationToasts\<ProgId>_.<ext>` 抑制「你希望如何打开此文件」提示；
5. `SHChangeNotify(SHCNE_ASSOCCHANGED)` 通知资源管理器立即刷新，不用重启。

设置界面「设为默认」现在**点一下即完成**：写 ProgID/映射 → 写签名 UserChoice → 刷新。
只有 UserChoice 被安全软件拦截时才回退到系统「打开方式」对话框，并明确提示原因。

另外：

- 「已设为默认 / 未接管」状态改为优先读 UserChoice（真正生效的那个键），
  不再被 Classes 下的候选映射误导；
- 修掉 `reg.exe` 输出按 UTF-8 解码的错误：中文 Windows 上它按 GBK 输出，
  用户名里的中文会变成乱码，导致「命令行是否指向本程序」的比对永远失败、
  状态误报「未接管」（改为先试 UTF-8、失败回退 GBK 解码）；
- 「移除」会同时删掉 UserChoice，否则 Windows 仍按它打开本程序；
- 命令行 `--assoc-set [ext...]` 同步改为一次点击即接管；
- 新增诊断命令 `--uchash <.ext> <ProgId> <hexDateTime>`，用于签名算法校准。

### 验证

签名算法用本机真实注册表样本校准：**164/164 条现存的 UserChoice 键全部复算命中**
（含 `txtfile`、`Honeyview.3fr`、`AppX…` 等不同来源的 ProgID）。

实测 `.epub` 一键接管后，UserChoice 中 `ProgId`/`Hash` 与按该键时间戳复算的结果一致，
状态显示「已设为默认」，双击 `.epub` 由 Epub Reader 打开。
