//! 在线更新：查询 GitHub Releases 最新版本，蓝奏云作为备用下载入口。
//!
//! 设计取舍：
//! - 不引入 TLS 依赖。更新检查是一次性的轻请求，直接复用系统自带的
//!   PowerShell 调 GitHub API，编译体积与依赖链都不受影响。
//! - 不在后台静默替换正在运行的 exe（杀软易误报、Windows 文件占用也会失败），
//!   「自动更新」= 启动后自动检查并提示新版本 + 一键打开下载页。

use std::sync::mpsc::{Receiver, channel};
use std::time::{SystemTime, UNIX_EPOCH};

/// 官方仓库（owner/repo）
pub const GITHUB_REPO: &str = "asuplive/EPUBRust";
/// 最新版本下载页
pub const GITHUB_LATEST: &str = "https://github.com/asuplive/EPUBRust/releases/latest";
/// 全部版本列表
pub const GITHUB_RELEASES: &str = "https://github.com/asuplive/EPUBRust/releases";

/// 远端版本信息
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Release {
    pub tag: String,
    pub url: String,
    pub name: String,
}

impl Release {
    pub fn version(&self) -> String {
        self.tag.trim_start_matches(['v', 'V']).to_string()
    }
}

/// 更新检查的界面状态
#[derive(Clone, Debug, PartialEq)]
pub enum Phase {
    /// 从未检查
    Idle,
    Checking,
    /// 已是最新
    Latest(String),
    /// 有新版本
    Newer(Release),
    Failed(String),
}

pub struct UpdateState {
    pub phase: Phase,
    rx: Option<Receiver<Result<Release, String>>>,
    /// 本次运行是否已经做过一次自动检查
    pub auto_done: bool,
    /// 首次 tick 的界面时间，用于给自动检查留一点启动余量
    started_at: f64,
    /// 蓝奏云分享页（出厂内置，见 `settings::DEFAULT_LANZOU_URL`，用户可改）
    pub lanzou: String,
}

impl Default for UpdateState {
    fn default() -> Self {
        Self {
            phase: Phase::Idle,
            rx: None,
            auto_done: false,
            started_at: 0.0,
            lanzou: crate::settings::DEFAULT_LANZOU_URL.to_string(),
        }
    }
}

impl UpdateState {
    /// 是否正在检查
    pub fn busy(&self) -> bool {
        self.rx.is_some()
    }

    /// 发起一次检查（后台线程）
    pub fn start(&mut self) {
        if self.rx.is_some() {
            return;
        }
        self.phase = Phase::Checking;
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let _ = tx.send(query_latest());
        });
        self.rx = Some(rx);
    }

    /// 收取检查结果
    pub fn poll(&mut self) -> bool {
        let Some(rx) = self.rx.as_ref() else {
            return false;
        };
        match rx.try_recv() {
            Ok(res) => {
                self.rx = None;
                self.phase = match res {
                    Ok(rel) => {
                        if is_newer(&rel.version(), current_version()) {
                            Phase::Newer(rel)
                        } else {
                            Phase::Latest(rel.tag)
                        }
                    }
                    Err(e) => Phase::Failed(e),
                };
                true
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => false,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.rx = None;
                self.phase = Phase::Failed("更新检查线程异常退出".to_string());
                true
            }
        }
    }

    /// 自动检查时机：界面稳定后（3 秒）且距上次检查超过 24 小时
    pub fn should_auto_check(&mut self, now: f64, last_check_unix: u64) -> bool {
        if self.auto_done {
            return false;
        }
        if self.started_at == 0.0 {
            self.started_at = now;
            return false;
        }
        if now - self.started_at < 3.0 {
            return false;
        }
        self.auto_done = true;
        let now_unix = now_unix();
        last_check_unix == 0 || now_unix.saturating_sub(last_check_unix) > 24 * 3600
    }
}

/// 当前程序版本（Cargo 包版本）
pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 解析 `1.2.3` / `v1.2.3` 形式的版本号，缺位补 0
pub fn version_tuple(v: &str) -> (u32, u32, u32) {
    let mut it = v
        .trim()
        .trim_start_matches(['v', 'V'])
        .split(['.', '-', '+']);
    let mut next = || {
        it.next()
            .map(|s| {
                s.chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect::<String>()
                    .parse::<u32>()
                    .unwrap_or(0)
            })
            .unwrap_or(0)
    };
    (next(), next(), next())
}

/// 远端版本是否比本地新
pub fn is_newer(remote: &str, local: &str) -> bool {
    version_tuple(remote) > version_tuple(local)
}

/// 查询 GitHub 最新 release（阻塞调用，只应在后台线程执行）
fn query_latest() -> Result<Release, String> {
    let script = format!(
        "$ProgressPreference='SilentlyContinue'; \
         try {{ \
           $r = Invoke-RestMethod -Uri 'https://api.github.com/repos/{repo}/releases/latest' \
                -Headers @{{ 'User-Agent' = 'EpubReader-UpdateCheck' }} -TimeoutSec 15; \
           Write-Output $r.tag_name; Write-Output $r.html_url; Write-Output $r.name \
         }} catch {{ Write-Output ('ERR:' + $_.Exception.Message); exit 1 }}",
        repo = GITHUB_REPO
    );
    let out = std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &script,
        ])
        .output()
        .map_err(|e| format!("无法启动 PowerShell 检查更新：{e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !out.status.success() {
        let msg = stdout
            .lines()
            .find_map(|l| l.trim().strip_prefix("ERR:"))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                stderr
                    .lines()
                    .map(|l| l.trim())
                    .find(|l| !l.is_empty())
                    .map(|s| s.to_string())
            })
            .unwrap_or_else(|| "网络不可达或 GitHub 请求失败".to_string());
        return Err(format!("检查更新失败：{msg}"));
    }
    let mut lines = stdout.lines().map(|l| l.trim()).filter(|l| !l.is_empty());
    let tag = lines.next().unwrap_or("").to_string();
    if tag.is_empty() || tag.starts_with("ERR:") {
        return Err("检查更新失败：GitHub 返回内容为空".to_string());
    }
    let url = lines
        .next()
        .filter(|s| s.starts_with("http"))
        .unwrap_or(GITHUB_LATEST)
        .to_string();
    let name = lines.next().unwrap_or("").to_string();
    Ok(Release { tag, url, name })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_compare() {
        assert!(is_newer("v0.4.0", "0.3.2"));
        assert!(is_newer("0.3.3", "0.3.2"));
        assert!(!is_newer("0.3.2", "0.3.2"));
        assert!(!is_newer("v0.3.1", "0.3.2"));
        assert_eq!(version_tuple("v1.2"), (1, 2, 0));
    }

    #[test]
    fn auto_check_once() {
        let mut st = UpdateState::default();
        assert!(!st.should_auto_check(10.0, 0)); // 记起点
        assert!(!st.should_auto_check(11.0, 0)); // 启动余量未到
        assert!(st.should_auto_check(20.0, 0)); // 首次自动检查
        st.auto_done = true;
        assert!(!st.should_auto_check(100.0, 0)); // 本次运行不再重复
        let mut st2 = UpdateState::default();
        st2.started_at = 1.0;
        // 24 小时内检查过 → 不自动检查
        assert!(!st2.should_auto_check(10.0, now_unix()));
    }
}
