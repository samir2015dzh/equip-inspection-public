//! 采集端本机库（collector.db）：表结构、迁移与读写函数。
//!
//! 在双端架构里的位置：采集端（外网）不维护任何主数据——设备、模板、令牌、作废令牌全部来自主系统配置包，
//! 收到新配置包整体替换；本机只额外记「收下的记录」（等待打包送内网）、表单打开锚点、令牌维度的收件计数。
//! 收下的记录送出后仍留在本机，用于「本班已由谁提交过」的提醒与修改凭证核对（业务规格 第 5 条、#9 第 2 条）。

use chrono::NaiveDate;
use ei_core::calendar::{FactoryTime, Shift, parse_moment};
use ei_core::db::Migration;
use ei_core::item_rules::{FillKind, ItemRule, NormalRange};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::Serialize;

/// 本机库迁移清单（只追加，见 ei_core::db）。
pub const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "采集端初始表结构（#18 一期）",
        sql: "
CREATE TABLE devices(                     -- 设备（来自主系统配置包，整体替换）
    device_id INTEGER PRIMARY KEY,        -- 主系统设备档案主键：提交时回带，主系统按它认档案（编号可被报废后的新设备复用）
    code TEXT NOT NULL, name TEXT NOT NULL, division TEXT NOT NULL, team TEXT NOT NULL,
    template_id INTEGER,                  -- 未绑模板为空：扫码只给明确提示，不出空表
    qr_token TEXT NOT NULL UNIQUE,        -- 现行二维码令牌
    shift_plan_names TEXT NOT NULL,       -- 应检班次中文
    status TEXT NOT NULL, status_since TEXT NOT NULL, status_until TEXT NOT NULL,
    recent_shifts_json TEXT NOT NULL,     -- 最近班次收到情况（白名单④）
    open_abnormal_json TEXT NOT NULL      -- 未关闭异常项（白名单⑤）
);
CREATE TABLE templates(id INTEGER PRIMARY KEY, name TEXT NOT NULL, version INTEGER NOT NULL);
CREATE TABLE template_items(              -- 现行版本的点检项（只含填表所需字段，白名单②）
    template_id INTEGER NOT NULL, id INTEGER NOT NULL, seq INTEGER NOT NULL,
    part TEXT NOT NULL, name TEXT NOT NULL, standard TEXT NOT NULL, method TEXT NOT NULL,
    fill_kind TEXT NOT NULL, range_low REAL, range_high REAL,
    low_inclusive INTEGER NOT NULL, high_inclusive INTEGER NOT NULL, range_unit TEXT NOT NULL,
    required INTEGER NOT NULL, safety_critical INTEGER NOT NULL,
    PRIMARY KEY(template_id, id)
);
CREATE TABLE revoked_tokens(              -- 已作废令牌（只有摘要，#6：旧标签扫码明确提示）
    token_hash TEXT PRIMARY KEY, device_code TEXT NOT NULL, device_name TEXT NOT NULL,
    kind TEXT NOT NULL, revoked_at TEXT NOT NULL
);
CREATE TABLE config_state(                -- 当前生效的配置包
    id INTEGER PRIMARY KEY CHECK(id = 1), generated_at TEXT NOT NULL, imported_at TEXT NOT NULL
);
CREATE TABLE form_opens(                  -- 表单打开锚点（Q7：提交按打开时可选的班次校验，不信手机自报）
    open_id TEXT PRIMARY KEY, device_id INTEGER NOT NULL, opened_at TEXT NOT NULL,
    choices_json TEXT NOT NULL            -- 打开时可选的班次取值，如 [\"2026-12-21.early\"]
);
CREATE TABLE records(                     -- 本机收下的记录（点检提交 / 补充上报 / 免检申报）
    submission_uuid TEXT PRIMARY KEY,     -- 全局唯一记录编号（#8 第 3 条），跟着记录走完全程
    record_kind TEXT NOT NULL,            -- submission / supplement / exception
    device_id INTEGER NOT NULL, device_code TEXT NOT NULL,
    biz_date TEXT NOT NULL, shift_key TEXT NOT NULL,
    version INTEGER NOT NULL,             -- 点检提交的本班版本号；补充上报与免检申报为 0（不进版本链）
    signer TEXT NOT NULL,
    received_at TEXT NOT NULL,            -- 服务器收妥时刻（权威时间，业务规格 第 2 条第①层）
    results_json TEXT NOT NULL,           -- 逐项结论摘要（不含照片），收据页与「上一版」比较用
    client_submit_id TEXT UNIQUE,         -- 页面生成的提交编号：重发命中直接给同一收据（弱网幂等）
    edit_token_hash TEXT,                 -- 本班修改凭证摘要（#9 第 2 条；明文只在提交那部手机的 Cookie 里）
    packaged_at TEXT                      -- 封进摆渡包的时刻；为空=还在排队
);
CREATE INDEX idx_records_shift ON records(device_id, biz_date, shift_key, record_kind, version);
CREATE TABLE token_hits(                  -- 令牌维度的收件计数与拒收留痕（#9 第 1 条限流）
    id INTEGER PRIMARY KEY, qr_token TEXT NOT NULL,
    outcome TEXT NOT NULL,                -- accepted 已收下 / refused 超限拒收
    photos INTEGER NOT NULL, at TEXT NOT NULL, note TEXT NOT NULL DEFAULT ''
);
CREATE INDEX idx_token_hits ON token_hits(qr_token, outcome, at);
",
    },
    Migration { version: 2, name: "任务队列", sql: ei_core::task_queue::QUEUE_SCHEMA },
    Migration { version: 3, name: "三期·易用性对齐与防滥用、运维页、例行清理", sql: crate::ops::SCHEMA },
    Migration { version: 4, name: "三期·上传耗时可测化", sql: crate::upload_timing::SCHEMA },
    Migration { version: 5, name: "#21·故障快捷标签随配置包、补充上报模块开关", sql: SETTINGS_SCHEMA },
];

/// #21：配置包带来的采集端设置。
///   - fault_tag_lists：主系统按事业部维护的故障快捷标签（配置白名单⑥）；某事业部没有行 = 主系统没维护，沿用
///     环境变量 COLLECTOR_FAULT_TAGS 的初始默认；有行但标签为空 = 设备员明确不用快捷标签。
///   - config_state.abnormal_report_enabled：「异常补充上报」模块开关（配置白名单⑦），默认关（工单 #21 第 2 条）。
const SETTINGS_SCHEMA: &str = "
CREATE TABLE fault_tag_lists(             -- 故障快捷标签（随配置包整体替换）
    division TEXT PRIMARY KEY, tags_json TEXT NOT NULL
);
ALTER TABLE config_state ADD COLUMN abnormal_report_enabled INTEGER NOT NULL DEFAULT 0;
";

/// 某事业部的故障快捷标签：主系统维护过就用配置包里的（可以是空清单），没维护过返回 None（调用方沿用初始默认）。
pub fn configured_fault_tags(connection: &Connection, division: &str) -> rusqlite::Result<Option<Vec<String>>> {
    let json: Option<String> =
        connection.query_row("SELECT tags_json FROM fault_tag_lists WHERE division=?", [division], |row| row.get(0)).optional()?;
    Ok(json.map(|text| serde_json::from_str(&text).unwrap_or_default()))
}

/// 「异常补充上报」模块是否打开（工单 #21 第 2 条）：以当前生效配置包为准；还没收到过配置包、或配置包是 #21 之前的老版本，都按关。
pub fn abnormal_report_enabled(connection: &Connection) -> rusqlite::Result<bool> {
    let flag: Option<bool> =
        connection.query_row("SELECT abnormal_report_enabled FROM config_state WHERE id=1", [], |row| row.get(0)).optional()?;
    Ok(flag.unwrap_or(false))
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
    /// 现行令牌
    pub qr_token: String,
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
        qr_token: row.get("qr_token")?,
        shift_plan_names: row.get("shift_plan_names")?,
        status: row.get("status")?,
        status_since: row.get("status_since")?,
        status_until: row.get("status_until")?,
        recent_shifts_json: row.get("recent_shifts_json")?,
        open_abnormal_json: row.get("open_abnormal_json")?,
    })
}

/// 按令牌找设备。
pub fn device_by_token(connection: &Connection, token: &str) -> rusqlite::Result<Option<Device>> {
    connection.query_row("SELECT * FROM devices WHERE qr_token=?", [token], device_from_row).optional()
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
pub fn revoked_token(connection: &Connection, token: &str) -> rusqlite::Result<Option<RevokedToken>> {
    connection
        .query_row(
            "SELECT device_code, device_name, kind, revoked_at FROM revoked_tokens WHERE token_hash=?",
            [ei_core::ferry_package::qr_token_digest(token)],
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
    let mut statement = connection.prepare("SELECT * FROM template_items WHERE template_id=? ORDER BY seq, id")?;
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
    connection.query_row("SELECT version FROM templates WHERE id=?", [template_id], |row| row.get(0)).optional()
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
    })
}

impl LocalRecord {
    /// 收妥时刻。
    pub fn received(&self) -> Option<FactoryTime> {
        parse_moment(&self.received_at)
    }
}

/// 本班最新版本的点检提交（不含补充上报、免检申报）。
pub fn latest_submission(connection: &Connection, device_id: i64, day: NaiveDate, shift: Shift) -> rusqlite::Result<Option<LocalRecord>> {
    connection
        .query_row(
            "SELECT * FROM records WHERE device_id=? AND biz_date=? AND shift_key=? AND record_kind='submission' \
             ORDER BY version DESC, received_at DESC LIMIT 1",
            params![device_id, day.to_string(), shift.key()],
            record_from_row,
        )
        .optional()
}

/// 本班首次提交（「本班已由谁于何时提交过」的提醒用）。
pub fn first_submission(connection: &Connection, device_id: i64, day: NaiveDate, shift: Shift) -> rusqlite::Result<Option<LocalRecord>> {
    connection
        .query_row(
            "SELECT * FROM records WHERE device_id=? AND biz_date=? AND shift_key=? AND record_kind='submission' \
             ORDER BY version, received_at LIMIT 1",
            params![device_id, day.to_string(), shift.key()],
            record_from_row,
        )
        .optional()
}

/// 本设备某班次在本机的全部记录（点检提交各版本、补充上报、免检申报），新的在前（本机记录页用）。
pub fn shift_records(connection: &Connection, device_id: i64, day: NaiveDate, shift: Shift) -> rusqlite::Result<Vec<LocalRecord>> {
    let mut statement = connection.prepare(
        "SELECT * FROM records WHERE device_id=? AND biz_date=? AND shift_key=? ORDER BY version DESC, received_at DESC",
    )?;
    let rows = statement.query_map(params![device_id, day.to_string(), shift.key()], record_from_row)?;
    rows.collect()
}

/// 按记录编号取本设备的记录。
pub fn record_by_uuid(connection: &Connection, device_id: i64, uuid: &str) -> rusqlite::Result<Option<LocalRecord>> {
    connection
        .query_row("SELECT * FROM records WHERE submission_uuid=? AND device_id=?", params![uuid, device_id], record_from_row)
        .optional()
}

/// 按页面提交编号取本设备的记录（重发命中，弱网幂等）。
pub fn record_by_client_submit_id(connection: &Connection, device_id: i64, submit_id: &str) -> rusqlite::Result<Option<LocalRecord>> {
    connection
        .query_row(
            "SELECT * FROM records WHERE client_submit_id=? AND device_id=?",
            params![submit_id, device_id],
            record_from_row,
        )
        .optional()
}

/// 令牌近一小时逐笔收下的（时刻文本, 照片张数），按时刻先后（超限提示里算「几点以后可再交」用，#9 第 1 条）。
pub fn token_accepted_since(connection: &Connection, token: &str, since: &FactoryTime) -> rusqlite::Result<Vec<(String, i64)>> {
    let mut statement = connection.prepare("SELECT at, photos FROM token_hits WHERE qr_token=? AND outcome='accepted' AND at>=? ORDER BY at, id")?;
    let rows = statement.query_map(params![token, ei_core::calendar::moment_text(since)], |row| Ok((row.get(0)?, row.get(1)?)))?;
    rows.collect()
}

/// 记一笔令牌收件/拒收（拒收留痕：超限的不悄悄丢，#9 第 1 条）。
pub fn record_token_hit(connection: &Connection, token: &str, outcome: &str, photos: i64, at: &FactoryTime, note: &str) -> rusqlite::Result<()> {
    connection.execute(
        "INSERT INTO token_hits(qr_token, outcome, photos, at, note) VALUES (?,?,?,?,?)",
        params![token, outcome, photos, ei_core::calendar::moment_text(at), note],
    )?;
    Ok(())
}
