# Epub Reader 0.4.0 更新说明

发布日期：2026-12-11

## 文件关联：四种格式一键设为默认打开程序

设置窗口新增「文件关联」区，支持 **.epub / .azw3 / .mobi / .txt** 四种格式：

- 点击「设为默认」后自动分两步：
  1. 写入当前用户注册表（HKCU，免管理员、无 UAC）：登记 ProgID（带类型名和
     exe 图标）、扩展名映射、「打开方式」候选和 Applications\SupportedTypes；
  2. 弹出系统「打开方式」对话框（SHOpenWithDialog），选择 Epub Reader 并确认
     —— Windows 10/11 里只有这一步能真正写入 UserChoice，是唯一可靠的默认
     程序设置途径。
- 每种格式独立显示「已设为默认 / 未接管」状态；「移除」会还原接管前记录的
  原默认值（OriginalAssoc 备份），不会弄丢用户原有设置。
- 命令行同步支持：`--assoc-set [ext...]` / `--assoc-clear [ext...]` /
  `--assoc-status`，不指定扩展名时默认处理全部四种。
- 只写 HKCU，可逆、无管理员要求。

## 加密 Kindle AZW3 的识别与说明

- AZW3 / MOBI 带 Kindle DRM 加密（PalmDOC 头 encryption≠0）时，明确提示
  「该书带 Kindle DRM 加密保护」，并说明 DRM 属版权保护、只能用购买账号授权
  的 Kindle 应用/设备打开；本软件不实现 DRM 解密。
- 没有加密（encryption=0）的 AZW3 / MOBI 不受影响，照常打开。
- 提示信息区分「真加密」与「文件损坏」两种情形，方便用户判断。

## 其它

- 单元测试 62/62、自检 95/95 通过。
- 回归验证：FBI.mobi（272 章）、罗小黑.azw3（224 章）、hybrid.txt（4771 章）、
  样本 EPUB 均正常。
