//! 试运行数据清理（主系统，内网；#11 第 8 条，裁定④）：命令行 `equip-inspection main trial-purge`。
//!
//! 在双端架构里的位置：一次性的运维命令行工具，只在【正式投产前】由系统运维员执行：把试点/试运行期间指定设备的
//! 点检数据清掉，让正式投产从干净的账开始。不提供网页入口（#11 第 1 条：审计与历史在应用界面里任何角色都不能删改）。
//!
//! 清什么（按设备，范围用设备编号清单或试点标签圈定）：
//!   点检记录（submissions / submission_items，含后台更正与补充上报的版本）、标红（flags）、异常事件（abnormal_events）
//!   及删项迁移记录、班次例外（shift_exceptions，含批量免检的条目）、漏检结论（missed_shift_verdicts）、
//!   「有疑问」标记、期后修订单、照片登记与照片文件（原图、工作副本）、独立指纹库里这些设备的指纹（photo_fingerprints）。
//! 不清什么（裁定④）：
//!   设备档案本身（device_id、编号、令牌、应检班次、状态历史）——设备照常进入正式期；
//!   只追加的留痕（audit_log、record_corrections、flag_reviews、export_audit、trial_purges、device_transfers 等，库里触发器禁止删改）——
//!   试运行期间谁改过什么照样可查，清理动作本身也记进 trial_purges 与 audit_log；
//!   摆渡导入流水、已导入包归档、点检月汇总包文件——属于运维档案，按各自的保留期处理；
//!   采集端本机的临时数据——采集端只是外网临时采集点，按其自身的清理口径处理。
//!
//! 清理之后从哪天起算应检（工单 #77③，项目方 2026-12-23 定）：从清理时刻起。清理记录 trial_purges 里记着这次清了哪些设备、
//!   什么时刻清的，判定账（`ledger.rs` 的 `ShiftLedger::state`）读它：清理之前已经结束的班次不算应检、不计入分母，
//!   清理时正在进行的班次没有新记录也不算——否则漏检冻结回看 7 天时会把试运行期间点检过的班次全判成漏检。
//!
//! 保险：
//!   - 必须给 --confirm 与提示一致的确认词，且先打印将清理的条数（--dry-run 只打印不清）；
//!   - 部署配置设 TRIAL_PURGE_DISABLED=1（正式投产时设上）后本工具一律拒绝执行（含 --dry-run）；
//!   - 全部数据库改动在一个事务里，任何一步失败整体回滚；照片文件在提交后才清（删文件失败只打印、不影响库）。
//!
//! 命令行入口与清理本身在 `pg.rs`。本文件留不碰库的确认词、禁用开关、拒绝类型。


/// 确认词：命令行 --confirm 必须原样给出。
pub const CONFIRM_WORD: &str = "清理试运行数据";
/// 正式投产禁用开关（环境变量）：值为 1 时本工具一律拒绝执行。
pub const DISABLE_ENV: &str = "TRIAL_PURGE_DISABLED";

/// 指纹库的计数键（counts 里与主库各表并列）。
pub const FINGERPRINT_KEY: &str = "photo_fingerprints";

/// 拒绝执行（范围不对、确认词不符、已禁用等）：文字直接给运维员看。
#[derive(Debug)]
pub struct PurgeRefused(pub String);

impl std::fmt::Display for PurgeRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PurgeRefused {}

/// 是否已设正式投产禁用开关。
pub fn disabled() -> bool {
    std::env::var(DISABLE_ENV).as_deref() == Ok("1")
}

/// 清理范围内的一台设备。
#[derive(Debug, Clone)]
pub struct Target {
    /// 档案主键
    pub id: i64,
    /// 编号
    pub code: String,
}

/// 删文件（原图归档是只读的，先去掉只读属性）。
fn remove_file(path: &std::path::Path) -> std::io::Result<()> {
    let mut permissions = std::fs::metadata(path)?.permissions();
    if permissions.readonly() {
        #[allow(clippy::permissions_set_readonly_false)] // 只对要删的这一个文件去掉只读，随即删除
        permissions.set_readonly(false);
        std::fs::set_permissions(path, permissions)?;
    }
    std::fs::remove_file(path)
}

/// 现行实现（PostgreSQL，#43）。
pub mod pg;
