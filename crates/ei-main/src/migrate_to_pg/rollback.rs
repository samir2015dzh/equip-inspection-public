//! 回切对账（工单 #45 第 3 条）：切到 PostgreSQL 版之后若要退回 SQLite 版，用旧版的「恢复」把切换前最后一次备份写回，
//! 旧版恢复会把摆渡归档（ferry-archive，新旧两版共用同一个目录与同一套归档规则）里晚于备份点的包重放一遍，
//! 切换后从外网收进来的点检记录因此补得回来；切换后在管理端直接做的操作（改设备、复核、作废等）补不回来，
//! 项目方已接受（2026-12-13：「反正还没正式上线所以无所谓」）。
//!
//! 旧版恢复自带的对账拿「当前主库」当基准，切换后旧主库已冻结、不再收数据，那份对账看不到切换后的入账。所以：
//!   - `rollback-list`：回切前在新库上列出切换时刻之后经摆渡入账的记录编号（写成文件），并数出切换后的管理端操作留痕
//!     （回切后会丢的那部分，给人心里有数）；
//!   - `rollback-verify`：旧版恢复做完后，只读打开旧主库，逐条核对清单里的记录都回来了，缺的列出来、退出码非 0。
//!
//! 「在库的记录」口径与旧版恢复对账一致：点检提交（submissions）与班次例外（shift_exceptions）里的 submission_uuid。

use anyhow::{Context, ensure};
use rusqlite::Connection;
use std::collections::BTreeSet;
use std::io::Write;
use std::path::Path;

use super::{Source, latest_move, open_source};

/// 回切清单。
#[derive(Debug, Clone)]
pub struct RollbackList {
    /// 切换时刻（data_moves.verified_at）
    pub switched_at: String,
    /// 切换后经摆渡入账的记录编号
    pub imported: BTreeSet<String>,
    /// 切换后的操作留痕条数（回切后丢失的管理端操作的规模）
    pub audit_after: i64,
    /// 切换后收到的摆渡包个数（按包内逐条结果的包名去重）
    pub packages_after: i64,
}

/// 在新库上列清单。
pub fn build_list(client: &mut postgres::Client) -> anyhow::Result<RollbackList> {
    let row = latest_move(client)?.context("新库里没有搬数登记：这个库不是从 SQLite 旧库搬来的，没有可回切的旧库")?;
    let switched_at = row.verified_at.with_context(|| format!("第 {} 次搬数还没校验通过，新库还没启用过，直接重新搬即可，不用回切", row.id))?;
    let imported = client
        .query(
            "SELECT DISTINCT submission_uuid FROM ferry_records WHERE result='入账' AND created_at >= $1 AND submission_uuid IS NOT NULL",
            &[&switched_at],
        )?
        .iter()
        .map(|r| r.get::<_, String>(0))
        .collect();
    let audit_after: i64 = client.query_one("SELECT COUNT(*) FROM audit_log WHERE ts >= $1", &[&switched_at])?.get(0);
    let packages_after: i64 = client.query_one("SELECT COUNT(DISTINCT filename) FROM ferry_records WHERE created_at >= $1", &[&switched_at])?.get(0);
    Ok(RollbackList { switched_at, imported, audit_after, packages_after })
}

impl RollbackList {
    /// 写文件：头两行是注释（# 开头），之后每行一个记录编号。
    pub fn write(&self, path: &Path) -> anyhow::Result<()> {
        let mut file = std::fs::File::create(path).with_context(|| format!("写回切清单 {}", path.display()))?;
        writeln!(file, "# 回切清单：切换时刻 {}，之后经摆渡入账 {} 条（每行一个记录编号）", self.switched_at, self.imported.len())?;
        writeln!(file, "# 切换后管理端操作留痕 {} 条：回切后这些操作不在旧库里，需要的话人工重做", self.audit_after)?;
        for uuid in &self.imported {
            writeln!(file, "{uuid}")?;
        }
        Ok(())
    }

    pub fn to_text(&self, path: &Path) -> String {
        format!(
            "回切清单已写到 {}：切换时刻 {}；之后收到摆渡包 {} 个、入账 {} 条（旧版恢复重放归档后应全部回来）；\n\
             切换后管理端操作留痕 {} 条（回切后丢失，需要的话人工重做）",
            path.display(),
            self.switched_at,
            self.packages_after,
            self.imported.len(),
            self.audit_after
        )
    }
}

/// 读清单文件。
pub fn read_list(path: &Path) -> anyhow::Result<BTreeSet<String>> {
    let text = std::fs::read_to_string(path).with_context(|| format!("读回切清单 {}", path.display()))?;
    Ok(text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).map(String::from).collect())
}

/// 核对结果。
#[derive(Debug, Clone)]
pub struct VerifyOutcome {
    pub expected: usize,
    pub missing: Vec<String>,
}

impl VerifyOutcome {
    pub fn to_text(&self) -> String {
        if self.missing.is_empty() {
            format!("回切核对通过：清单里 {} 条切换后入账的记录都已回到旧库", self.expected)
        } else {
            let shown: Vec<&str> = self.missing.iter().take(50).map(String::as_str).collect();
            format!(
                "回切核对：清单 {} 条，旧库里缺 {} 条（多半是摆渡归档已过保留期被清掉，需人工补录）：\n  {}{}",
                self.expected,
                self.missing.len(),
                shown.join("\n  "),
                if self.missing.len() > shown.len() { "\n  ……" } else { "" }
            )
        }
    }
}

/// 旧库里已在库的记录编号（与旧版恢复对账同一口径）。
pub fn recorded_uuids(connection: &Connection) -> anyhow::Result<BTreeSet<String>> {
    let mut uuids = BTreeSet::new();
    for sql in ["SELECT submission_uuid FROM submissions", "SELECT submission_uuid FROM shift_exceptions WHERE submission_uuid IS NOT NULL"] {
        let mut statement = connection.prepare(sql)?;
        for uuid in statement.query_map([], |r| r.get::<_, String>(0))? {
            uuids.insert(uuid?);
        }
    }
    Ok(uuids)
}

/// 旧版恢复做完后核对：只读打开旧主库，清单里的记录都要在。
pub fn verify_list(sqlite_dir: &Path, list: &Path) -> anyhow::Result<VerifyOutcome> {
    let expected = read_list(list)?;
    ensure!(
        !sqlite_dir.join(crate::restore::MAINTENANCE_FLAG_FILE).exists(),
        "旧数据目录里还有「恢复中」标记：旧版恢复还没做完，等它做完再核对"
    );
    let connection = open_source(sqlite_dir, Source::Main)?;
    let present = recorded_uuids(&connection)?;
    let missing = expected.difference(&present).cloned().collect();
    Ok(VerifyOutcome { expected: expected.len(), missing })
}
