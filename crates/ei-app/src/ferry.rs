//! 模拟摆渡：在采集端与主系统之间搬运摆渡包文件，模拟网闸/人工摆渡（业务规格「推进方式」）。
//!
//! 在双端架构里的位置：
//!   采集端 FERRY_OUTBOX ──（外→内：点检提交、免检申报、补充上报、心跳）──> 主系统 FERRY_INBOX
//!   主系统 CONFIG_OUTBOX ──（内→外：采集端配置）────────────────────────> 采集端 CONFIG_INBOX
//! 只搬文件、不解包、不看内容，与真实摆渡一样「不需要知道包里是什么」；完整性由导入端校验。
//! 正式部署时由厂里真实通道替代本程序，包格式与目录约定不变（内→外方向在真实网闸下是否允许，属待明确清单第 4 项）。
//!
//! 搬运保证：只搬已写完整的 .pkg；先复制成目标目录里的 .part 临时文件、落盘后再改名为 .pkg，最后删源文件。
//! 任一步中断，源文件仍在，下一轮重搬；目标侧最多留下一个 .part 残片，导入端不认 .part。

use ei_core::ferry_package::{PARTIAL_SUFFIX, list_ready_packages};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// 一条单向通道：（名称, 源目录, 目标目录）。
pub struct Channel {
    /// 通道名（日志用）
    pub name: &'static str,
    /// 源目录
    pub source: PathBuf,
    /// 目标目录
    pub target: PathBuf,
}

/// 从环境变量读两条通道（默认指向仓库内 bus/ 下的目录，便于本地进程方式运行）。
pub fn channels_from_env() -> Vec<Channel> {
    vec![
        Channel { name: "外→内", source: ei_core::env_path("FERRY_OUTBOX", "bus/outbox"), target: ei_core::env_path("FERRY_INBOX", "bus/inbox") },
        Channel {
            name: "内→外",
            source: ei_core::env_path("CONFIG_OUTBOX", "bus/config-outbox"),
            target: ei_core::env_path("CONFIG_INBOX", "bus/config-inbox"),
        },
    ]
}

fn move_package(source_dir: &Path, target_dir: &Path, filename: &str) -> std::io::Result<()> {
    let source = source_dir.join(filename);
    let partial = target_dir.join(format!("{filename}{PARTIAL_SUFFIX}"));
    let data = fs::read(&source)?;
    {
        let mut file = fs::File::create(&partial)?;
        file.write_all(&data)?;
        file.sync_all()?;
    }
    fs::rename(&partial, target_dir.join(filename))?;
    fs::remove_file(&source)
}

/// 把所有通道里已就绪的包各搬一遍，返回搬运总数。搬失败的留在源目录，下一轮重试。
pub fn ferry_once(channels: &[Channel]) -> usize {
    let mut moved = 0;
    for channel in channels {
        if let Err(error) = fs::create_dir_all(&channel.source).and_then(|_| fs::create_dir_all(&channel.target)) {
            tracing::warn!("[摆渡] {} 目录不可用：{error}", channel.name);
            continue;
        }
        let mut count = 0;
        for filename in list_ready_packages(&channel.source) {
            match move_package(&channel.source, &channel.target, &filename) {
                Ok(()) => count += 1,
                Err(error) => tracing::warn!("[摆渡] {} 搬运 {filename} 失败，下一轮重试：{error}", channel.name),
            }
        }
        if count > 0 {
            tracing::info!("[摆渡] {} 搬运 {count} 个包", channel.name);
        }
        moved += count;
    }
    moved
}

/// 摆渡循环：每 FERRY_INTERVAL 秒（默认 10）搬一轮；once 时只搬一轮。
pub fn run(once: bool) -> anyhow::Result<()> {
    let channels = channels_from_env();
    // 摆渡周期：演示环境 10 秒一轮，模拟「定时同步脚本」；真实通道的时效由厂里摆渡频率决定
    let interval = std::env::var("FERRY_INTERVAL").ok().and_then(|v| v.parse::<f64>().ok()).unwrap_or(10.0);
    loop {
        ferry_once(&channels);
        if once {
            return Ok(());
        }
        std::thread::sleep(Duration::from_secs_f64(interval.max(0.2)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 只搬完整包_不搬半截文件() {
        let dir = tempfile::tempdir().expect("临时目录");
        let channel = Channel { name: "测试", source: dir.path().join("out"), target: dir.path().join("in") };
        fs::create_dir_all(&channel.source).expect("建目录");
        fs::write(channel.source.join("a_batch_1.pkg"), b"x").expect("写");
        fs::write(channel.source.join("b_batch_2.pkg.part"), b"x").expect("写");
        assert_eq!(ferry_once(std::slice::from_ref(&channel)), 1);
        assert!(channel.target.join("a_batch_1.pkg").exists());
        assert!(!channel.source.join("a_batch_1.pkg").exists());
        assert!(channel.source.join("b_batch_2.pkg.part").exists());
    }
}
