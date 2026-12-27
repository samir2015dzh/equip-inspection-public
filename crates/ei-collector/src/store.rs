//! 采集端本机库（collector.db）：表结构、迁移与读写函数。
//!
//! 在双端架构里的位置：采集端（外网）不维护任何主数据——设备、模板、令牌、作废令牌全部来自主系统配置包，
//! 收到新配置包整体替换；本机只额外记「收下的记录」（等待打包送内网）、表单打开锚点、令牌维度的收件计数。
//! 收下的记录送出后仍留在本机，用于「本班已由谁提交过」的提醒与修改凭证核对（业务规格 第 5 条、#9 第 2 条）。

use chrono::NaiveDate;
use ei_core::calendar::{FactoryTime, Shift, parse_moment};
use ei_core::contract::{ConfigAbnormalReport, ConfigDivisionSwitch};
use ei_core::db::Migration;
use ei_core::item_rules::{FillKind, ItemRule, NormalRange};
use ei_core::work_hours::ShiftWorkHours;
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::Serialize;

/// 本机库迁移清单（只追加、不改写，见 ei_core::db 与 schema.rs 的说明）。
pub const MIGRATIONS: &[Migration] = &[Migration { version: 1, name: "采集端基准表结构", sql: crate::schema::BASELINE }];

/// 已封包任务载荷里令牌明文所在的位置（载荷形如 record.data.qr_token，见 web.rs 登记打包任务处）。
pub const TASK_PAYLOAD_TOKEN_PATH: &str = "$.record.data.qr_token";

/// 例行把 WAL 并回主库并截成 0 字节（#53）：封包后抹掉的令牌明文不在 WAL 的旧帧里久留。
/// 只等 1 秒：网页进程正在读写就跳过、下一轮例行清理再来，不让后台进程卡在这里。返回是否截成功。
pub fn truncate_wal(connection: &Connection) -> rusqlite::Result<bool> {
    connection.busy_timeout(std::time::Duration::from_secs(1))?;
    let outcome = connection.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get::<_, i64>(0));
    connection.busy_timeout(ei_core::db::LOCK_WAIT)?;
    match outcome {
        Ok(busy) => Ok(busy == 0),
        Err(rusqlite::Error::SqliteFailure(error, _)) if matches!(error.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked) => {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

/// 查一行，用这条连接上编译好的 SQL（见 pool.rs）。
pub fn one<T>(connection: &Connection, sql: &str, params: impl rusqlite::Params, read: impl FnOnce(&Row<'_>) -> rusqlite::Result<T>) -> rusqlite::Result<T> {
    connection.prepare_cached(sql)?.query_row(params, read)
}

/// 某事业部的故障快捷标签：主系统维护过就用配置包里的（可以是空清单），没维护过返回 None（调用方沿用初始默认）。
pub fn configured_fault_tags(connection: &Connection, division: &str) -> rusqlite::Result<Option<Vec<String>>> {
    let json: Option<String> =
        one(connection, "SELECT tags_json FROM fault_tag_lists WHERE division=?", [division], |row| row.get(0)).optional()?;
    Ok(json.map(|text| serde_json::from_str(&text).unwrap_or_default()))
}

/// 当前生效配置包里的「异常补充上报」开关（工单 #21 第 2 条，#35 起按事业部）：还没收到过配置包、或配置包是 #21 之前的老版本，都按关；
/// #35 之前的包是单个布尔，按全部事业部同值。
pub fn abnormal_report_switches(connection: &Connection) -> rusqlite::Result<ConfigAbnormalReport> {
    let row: Option<(bool, Option<String>)> =
        one(connection, "SELECT abnormal_report_enabled, abnormal_report_divisions FROM config_state WHERE id=1", [], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?;
    Ok(match row {
        None => ConfigAbnormalReport::default(),
        Some((whole, None)) => ConfigAbnormalReport::Whole(whole),
        // 存的是本机自己写进去的 JSON；万一读不出来按全部关（宁可不开入口，也不误开）
        Some((_, Some(json))) => serde_json::from_str::<Vec<ConfigDivisionSwitch>>(&json).map(ConfigAbnormalReport::ByDivision).unwrap_or_default(),
    })
}

/// 某事业部的设备能不能用「异常补充上报」（#35：各事业部各管各的，表里没有的事业部 = 关）。
pub fn abnormal_report_enabled(connection: &Connection, division: &str) -> rusqlite::Result<bool> {
    Ok(abnormal_report_switches(connection)?.enabled_for(division))
}

/// 现行配置包里的每班工作时间（#68）。None = 主系统还收不了补填的工时（没升级，或还没收到新配置包），补填入口不开。
pub fn shift_work_hours(connection: &Connection) -> rusqlite::Result<Option<ShiftWorkHours>> {
    let json: Option<Option<String>> =
        one(connection, "SELECT shift_work_hours FROM config_state WHERE id=1", [], |row| row.get(0)).optional()?;
    Ok(json.flatten().and_then(|text| serde_json::from_str(&text).ok()))
}

/// 配置包里的设备（本机副本）。
#[derive(Debug, Clone, Serialize)]
pub struct Device {
    /// 主系统档案主键
    pub device_id: i64,
    /// 编号
    pub code: String,
    /// 名称
    pub name: String,
    /// 事业部
    pub division: String,
    /// 班组
    pub team: String,
    /// 绑定模板
    pub template_id: Option<i64>,
    /// 现行令牌的摘要（#53：本机不存明文）
    pub qr_token_hash: String,
    /// 应检班次中文
    pub shift_plan_names: String,
    /// 状态
    pub status: String,
    /// 状态起始日
    pub status_since: String,
    /// 状态止期
    pub status_until: String,
    /// 最近班次（JSON）
    pub recent_shifts_json: String,
    /// 未关闭异常（JSON）
    pub open_abnormal_json: String,
}

fn device_from_row(row: &Row<'_>) -> rusqlite::Result<Device> {
    Ok(Device {
        device_id: row.get("device_id")?,
        code: row.get("code")?,
        name: row.get("name")?,
        division: row.get("division")?,
        team: row.get("team")?,
        template_id: row.get("template_id")?,
        qr_token_hash: row.get("qr_token_hash")?,
        shift_plan_names: row.get("shift_plan_names")?,
        status: row.get("status")?,
        status_since: row.get("status_since")?,
        status_until: row.get("status_until")?,
        recent_shifts_json: row.get("recent_shifts_json")?,
        open_abnormal_json: row.get("open_abnormal_json")?,
    })
}

/// 按令牌摘要找设备（#53：调用方在事务外先把网址里的令牌算成摘要）。
pub fn device_by_token_hash(connection: &Connection, token_hash: &str) -> rusqlite::Result<Option<Device>> {
    one(connection, "SELECT * FROM devices WHERE qr_token_hash=?", [token_hash], device_from_row).optional()
}

/// 作废令牌（摘要命中）。
#[derive(Debug, Clone, Serialize)]
pub struct RevokedToken {
    /// 设备编号
    pub device_code: String,
    /// 设备名称
    pub device_name: String,
    /// reissued / retired
    pub kind: String,
    /// 作废时刻
    pub revoked_at: String,
}

/// 按令牌摘要找作废记录（#6：旧标签扫码明确提示）。
pub fn revoked_token_by_hash(connection: &Connection, token_hash: &str) -> rusqlite::Result<Option<RevokedToken>> {
    one(
        connection,
        "SELECT device_code, device_name, kind, revoked_at FROM revoked_tokens WHERE token_hash=?",
        [token_hash],
        |row| Ok(RevokedToken { device_code: row.get(0)?, device_name: row.get(1)?, kind: row.get(2)?, revoked_at: row.get(3)? }),
    )
    .optional()
}

/// 模板里的一个点检项（填表用）。
#[derive(Debug, Clone, Serialize)]
pub struct Item {
    /// 编号
    pub id: i64,
    /// 序号
    pub seq: i64,
    /// 部位
    pub part: String,
    /// 名称
    pub name: String,
    /// 标准
    pub standard: String,
    /// 方法
    pub method: String,
    /// 填法键
    pub fill_kind: String,
    /// 下限
    pub range_low: Option<f64>,
    /// 上限
    pub range_high: Option<f64>,
    /// 下限含边界
    pub low_inclusive: bool,
    /// 上限含边界
    pub high_inclusive: bool,
    /// 单位
    pub range_unit: String,
    /// 必填（只对数值/文字项有意义）
    pub required: bool,
    /// 关键安全项
    pub safety_critical: bool,
}

impl Item {
    /// 判定规则（ei_core::item_rules 口径）。
    pub fn rule(&self) -> ItemRule {
        let range = if self.range_low.is_some() || self.range_high.is_some() {
            Some(NormalRange {
                low: self.range_low,
                high: self.range_high,
                low_inclusive: self.low_inclusive,
                high_inclusive: self.high_inclusive,
                unit: self.range_unit.clone(),
            })
        } else {
            None
        };
        ItemRule { fill_kind: FillKind::from_key(&self.fill_kind), range }
    }

    /// 是否数值项。
    pub fn is_numeric(&self) -> bool {
        self.fill_kind == FillKind::Numeric.key()
    }
}

/// 设备绑定模板的现行点检项（按序号）；未绑模板返回空。
pub fn template_items(connection: &Connection, device: &Device) -> rusqlite::Result<Vec<Item>> {
    let Some(template_id) = device.template_id else { return Ok(Vec::new()) };
    let mut statement = connection.prepare_cached("SELECT * FROM template_items WHERE template_id=? ORDER BY seq, id")?;
    let rows = statement.query_map([template_id], |row| {
        Ok(Item {
            id: row.get("id")?,
            seq: row.get("seq")?,
            part: row.get("part")?,
            name: row.get("name")?,
            standard: row.get("standard")?,
            method: row.get("method")?,
            fill_kind: row.get("fill_kind")?,
            range_low: row.get("range_low")?,
            range_high: row.get("range_high")?,
            low_inclusive: row.get::<_, i64>("low_inclusive")? != 0,
            high_inclusive: row.get::<_, i64>("high_inclusive")? != 0,
            range_unit: row.get("range_unit")?,
            required: row.get::<_, i64>("required")? != 0,
            safety_critical: row.get::<_, i64>("safety_critical")? != 0,
        })
    })?;
    rows.collect()
}

/// 模板现行版本号（提交包回带，#10：主系统据此固化记录所用的版本）。
pub fn template_version(connection: &Connection, template_id: i64) -> rusqlite::Result<Option<i64>> {
    one(connection, "SELECT version FROM templates WHERE id=?", [template_id], |row| row.get(0)).optional()
}

/// 本机收下的一条记录（摘要）。
#[derive(Debug, Clone, Serialize)]
pub struct LocalRecord {
    /// 记录编号
    pub submission_uuid: String,
    /// 种类
    pub record_kind: String,
    /// 设备档案主键
    pub device_id: i64,
    /// 归属日期
    pub biz_date: String,
    /// 班次键
    pub shift_key: String,
    /// 版本号
    pub version: i64,
    /// 签名
    pub signer: String,
    /// 收妥时刻
    pub received_at: String,
    /// 逐项摘要
    pub results_json: String,
    /// 修改凭证摘要
    pub edit_token_hash: Option<String>,
    /// 封包时刻
    pub packaged_at: Option<String>,
    /// 填写内容摘要（#62①）
    pub content_digest: String,
}

fn record_from_row(row: &Row<'_>) -> rusqlite::Result<LocalRecord> {
    Ok(LocalRecord {
        submission_uuid: row.get("submission_uuid")?,
        record_kind: row.get("record_kind")?,
        device_id: row.get("device_id")?,
        biz_date: row.get("biz_date")?,
        shift_key: row.get("shift_key")?,
        version: row.get("version")?,
        signer: row.get("signer")?,
        received_at: row.get("received_at")?,
        results_json: row.get("results_json")?,
        edit_token_hash: row.get("edit_token_hash")?,
        packaged_at: row.get("packaged_at")?,
        content_digest: row.get("content_digest")?,
    })
}

impl LocalRecord {
    /// 这次再发来的内容与已收下的是否一样（#62①）。
    pub fn same_content(&self, digest: &str) -> bool {
        self.content_digest == digest
    }

    /// 收妥时刻。
    pub fn received(&self) -> Option<FactoryTime> {
        parse_moment(&self.received_at)
    }
}

/// 本班最新版本的点检提交（不含补充上报、免检申报）。
pub fn latest_submission(connection: &Connection, device_id: i64, day: NaiveDate, shift: Shift) -> rusqlite::Result<Option<LocalRecord>> {
    one(
        connection,
        "SELECT * FROM records WHERE device_id=? AND biz_date=? AND shift_key=? AND record_kind='submission' \
        ORDER BY version DESC, received_at DESC LIMIT 1",
        params![device_id, day.to_string(), shift.key()],
        record_from_row,
    )
    .optional()
}

/// 本班首次提交（「本班已由谁于何时提交过」的提醒用）。
pub fn first_submission(connection: &Connection, device_id: i64, day: NaiveDate, shift: Shift) -> rusqlite::Result<Option<LocalRecord>> {
    one(
        connection,
        "SELECT * FROM records WHERE device_id=? AND biz_date=? AND shift_key=? AND record_kind='submission' \
        ORDER BY version, received_at LIMIT 1",
        params![device_id, day.to_string(), shift.key()],
        record_from_row,
    )
    .optional()
}

/// 本设备某班次在本机的全部记录（点检提交各版本、补充上报、免检申报），新的在前（本机记录页用）。
pub fn shift_records(connection: &Connection, device_id: i64, day: NaiveDate, shift: Shift) -> rusqlite::Result<Vec<LocalRecord>> {
    let mut statement = connection.prepare_cached(
        "SELECT * FROM records WHERE device_id=? AND biz_date=? AND shift_key=? ORDER BY version DESC, received_at DESC",
    )?;
    let rows = statement.query_map(params![device_id, day.to_string(), shift.key()], record_from_row)?;
    rows.collect()
}

/// 本班的点检提交各版本与补填的工时，按收妥先后（合成现在的工时用，#68）。
pub fn hour_history(connection: &Connection, device_id: i64, day: NaiveDate, shift: Shift) -> rusqlite::Result<Vec<LocalRecord>> {
    let mut statement = connection.prepare_cached(
        "SELECT * FROM records WHERE device_id=? AND biz_date=? AND shift_key=? AND record_kind IN ('submission','hours') \
         ORDER BY received_at, version, rowid",
    )?;
    let rows = statement.query_map(params![device_id, day.to_string(), shift.key()], record_from_row)?;
    rows.collect()
}

/// 按记录编号取本设备的记录。
pub fn record_by_uuid(connection: &Connection, device_id: i64, uuid: &str) -> rusqlite::Result<Option<LocalRecord>> {
    one(connection, "SELECT * FROM records WHERE submission_uuid=? AND device_id=?", params![uuid, device_id], record_from_row).optional()
}

/// 按页面提交编号取本设备的记录（重发命中，弱网幂等）。
pub fn record_by_client_submit_id(connection: &Connection, device_id: i64, submit_id: &str) -> rusqlite::Result<Option<LocalRecord>> {
    one(
        connection,
        "SELECT * FROM records WHERE client_submit_id=? AND device_id=?",
        params![submit_id, device_id],
        record_from_row,
    )
    .optional()
}

/// 令牌近一小时逐笔收下的（时刻文本, 照片张数），按时刻先后（超限提示里算「几点以后可再交」用，#9 第 1 条）。
/// 按令牌摘要计数（#53：计数表不存明文）。
pub fn token_accepted_since(connection: &Connection, token_hash: &str, since: &FactoryTime) -> rusqlite::Result<Vec<(String, i64)>> {
    let mut statement =
        connection.prepare_cached("SELECT at, photos FROM token_hits WHERE token_hash=? AND outcome='accepted' AND at>=? ORDER BY at, id")?;
    let rows = statement.query_map(params![token_hash, ei_core::calendar::moment_text(since)], |row| Ok((row.get(0)?, row.get(1)?)))?;
    rows.collect()
}

/// 记一笔令牌收件/拒收（拒收留痕：超限的不悄悄丢，#9 第 1 条）。只记令牌摘要（#53）。
pub fn record_token_hit(connection: &Connection, token_hash: &str, outcome: &str, photos: i64, at: &FactoryTime, note: &str) -> rusqlite::Result<()> {
    connection
        .prepare_cached("INSERT INTO token_hits(token_hash, outcome, photos, at, note) VALUES (?,?,?,?,?)")?
        .execute(params![token_hash, outcome, photos, ei_core::calendar::moment_text(at), note])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 基准表结构里的任务队列与读写它的代码一致() {
        // 队列的读写代码与表结构说明都在 ei_core::task_queue；它自己的单测按 QUEUE_SCHEMA 建表，两处不一致时那些单测就测了假的表
        assert!(crate::schema::BASELINE.contains(ei_core::task_queue::QUEUE_SCHEMA.trim()));
    }

    #[test]
    fn t33_采集端已发布迁移校验和钉死与落库一致() {
        // 采集端迁移只追加、不改写（#33）：改动任何一条历史迁移 SQL 都会在单元测试阶段立刻红灯。
        // 新加一版时把它的校验和也钉上，漏了同样红（#89 ③）
        const PINNED: &[(i64, &str)] = &[(1, "47382f0f500a27a98889ddf6defe0fa8fa8907f81052676f1b12c604377514ff")];
        let dir = tempfile::tempdir().expect("临时目录");
        let mut conn = ei_core::db::open_durable(&dir.path().join("collector.db")).expect("建库");
        assert_eq!(ei_core::db::migrate(&mut conn, MIGRATIONS).expect("迁移"), MIGRATIONS.len());
        for m in MIGRATIONS {
            assert!(PINNED.iter().any(|(version, _)| *version == m.version), "采集端迁移第 {} 版（{}）还没钉校验和，请在 PINNED 里补上：{}", m.version, m.name, ei_core::db::migration_checksum(m.sql));
        }
        for &(version, expected) in PINNED {
            let m = MIGRATIONS.iter().find(|m| m.version == version).expect("已发布版本仍在清单里");
            let actual = ei_core::db::migration_checksum(m.sql);
            assert_eq!(actual, expected, "采集端迁移第 {version} 版（{}）已被修改，已发布迁移只追加不改写", m.name);
            let stored: String = conn
                .query_row("SELECT checksum FROM schema_migrations WHERE version=?", [version], |r| r.get(0))
                .expect("读取落库校验和");
            assert_eq!(stored, expected, "第 {version} 版落库校验和与钉死值一致");
        }
    }
}
