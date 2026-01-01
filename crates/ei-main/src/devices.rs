//! 设备档案：建档、二维码令牌（含作废重发留痕）、应检班次、设备状态区间、班组、模板绑定（主系统，内网）。
//!
//! 在双端架构里的位置：设备主数据只在内网维护（业务规格「设备主数据单独维护」），经配置包下发采集端。
//! 规则出处：
//!   - 应检班次按生效日生效、变更留痕、不追溯改写已出结论的统计（业务规格 第 9 条；Q1 当天生效）；新设备默认三班全检；
//!   - 闲置/封存/停运由设备员设定起止期，期间自动免检，改回在用即恢复点检，状态变更留痕（第 8 条①）；
//!   - 二维码只含随机令牌，可单独作废重发（「其他已讨论要点」；#6）：留痕表只存摘要，旧令牌永不复用，
//!     作废即刻在主系统生效（导入层拦截，见 ferry_import），采集端随配置包生效（旧标签扫码 410 明确提示）。

use crate::store::{audit, now_text, random_token};
use chrono::{Duration, NaiveDate};
use ei_core::calendar::{ALL_SHIFT_KEYS_TEXT, moment_text, parse_moment};
use ei_core::ferry_package::qr_token_digest;
use rusqlite::{Connection, OptionalExtension, Row, params};

/// 设备状态：在用。
pub const STATUS_IN_USE: &str = "在用";
/// 期间自动免检的三种长期状态（业务规格 第 8 条①）。
pub const EXEMPT_STATUSES: [&str; 3] = ["闲置", "封存", "停运"];

/// 设备档案行。
#[derive(Debug, Clone, serde::Serialize)]
pub struct Device {
    /// 档案主键
    pub id: i64,
    /// 编号
    pub code: String,
    /// 名称
    pub name: String,
    /// 事业部
    pub division: String,
    /// 班组
    pub team: String,
    /// 类别
    pub category: String,
    /// 绑定模板
    pub template_id: Option<i64>,
    /// 现行令牌
    pub qr_token: String,
    /// 建档时刻
    pub created_at: String,
    /// 报废时刻
    pub retired_at: Option<String>,
}

/// 设备表查询列（与 `device_from_row` 对应）。
pub const DEVICE_COLUMNS: &str = "id, code, name, division, team, category, template_id, qr_token, created_at, retired_at";

/// 由查询行构造设备（列序见 DEVICE_COLUMNS）。
pub fn device_from_row(row: &Row<'_>) -> rusqlite::Result<Device> {
    Ok(Device {
        id: row.get(0)?,
        code: row.get(1)?,
        name: row.get(2)?,
        division: row.get(3)?,
        team: row.get(4)?,
        category: row.get(5)?,
        template_id: row.get(6)?,
        qr_token: row.get(7)?,
        created_at: row.get(8)?,
        retired_at: row.get(9)?,
    })
}

/// 按主键取设备。
pub fn get_device(connection: &Connection, id: i64) -> rusqlite::Result<Option<Device>> {
    connection.query_row(&format!("SELECT {DEVICE_COLUMNS} FROM devices WHERE id=?"), [id], device_from_row).optional()
}

/// 全部设备（含报废的），按编号排序。
pub fn all_devices(connection: &Connection) -> rusqlite::Result<Vec<Device>> {
    let mut statement = connection.prepare(&format!("SELECT {DEVICE_COLUMNS} FROM devices ORDER BY code, id"))?;
    statement.query_map([], device_from_row)?.collect()
}

/// 按编号找非报废设备（#11 第 5 条：编号的对位只看非报废设备）。
pub fn find_active_by_code(connection: &Connection, code: &str) -> rusqlite::Result<Option<Device>> {
    connection
        .query_row(&format!("SELECT {DEVICE_COLUMNS} FROM devices WHERE code=? AND retired_at IS NULL"), [code], device_from_row)
        .optional()
}

/// 新建设备所需字段。
pub struct NewDevice {
    /// 编号
    pub code: String,
    /// 名称
    pub name: String,
    /// 事业部
    pub division: String,
    /// 班组
    pub team: String,
    /// 类别
    pub category: String,
    /// 绑定模板
    pub template_id: Option<i64>,
    /// 应检班次键串；None = 三班全检
    pub shift_plan: Option<String>,
    /// 初始状态（None 或「在用」= 在用）
    pub status: Option<String>,
}

/// 建档：生成令牌并留痕、登记应检班次（生效日 = 建档当天）、模板绑定、初始状态。返回档案主键。
pub fn create_device(connection: &Connection, new: &NewDevice, actor: &str, today: NaiveDate) -> anyhow::Result<i64> {
    let code = new.code.trim();
    anyhow::ensure!(!code.is_empty(), "设备编号不能为空");
    anyhow::ensure!(!new.division.trim().is_empty(), "缺少事业部");
    anyhow::ensure!(find_active_by_code(connection, code)?.is_none(), "设备编号 {code} 已存在（在用档案）");
    let token = random_token();
    let now = now_text();
    connection.execute(
        "INSERT INTO devices(code, name, division, team, category, template_id, qr_token, created_at) VALUES (?,?,?,?,?,?,?,?)",
        params![code, new.name.trim(), new.division.trim(), new.team.trim(), new.category.trim(), new.template_id, token, now],
    )?;
    let device_id = connection.last_insert_rowid();
    record_token(connection, device_id, &token, actor, "建档首发")?;
    connection.execute(
        "INSERT INTO device_shift_plans(device_id, effective_date, shift_plan, changed_by, changed_at, note) VALUES (?,?,?,?,?,?)",
        params![device_id, today.to_string(), new.shift_plan.clone().unwrap_or_else(|| ALL_SHIFT_KEYS_TEXT.into()), actor, now, "建档"],
    )?;
    connection.execute(
        "INSERT INTO device_template_bindings(device_id, template_id, previous_template_id, changed_by, changed_at, note) VALUES (?,?,NULL,?,?,?)",
        params![device_id, new.template_id, actor, now, "建档"],
    )?;
    if let Some(status) = new.status.as_deref().filter(|s| *s != STATUS_IN_USE) {
        set_status(connection, device_id, status, today, None, "建档时的状态", actor)?;
    }
    audit(connection, actor, "新增设备", &format!("{code}（{}，{}）", new.name.trim(), new.division.trim()))?;
    Ok(device_id)
}

fn record_token(connection: &Connection, device_id: i64, token: &str, actor: &str, note: &str) -> rusqlite::Result<i64> {
    connection.execute(
        "INSERT INTO qr_token_history(device_id, token_hash, token_hint, issued_at, issued_by, issue_note) VALUES (?,?,?,?,?,?)",
        params![device_id, qr_token_digest(token), token.chars().take(6).collect::<String>(), now_text(), actor, note],
    )?;
    Ok(connection.last_insert_rowid())
}

/// 令牌留痕行。
#[derive(Debug, Clone)]
pub struct TokenRecord {
    /// 发给哪份档案
    pub device_id: i64,
    /// 前 6 位
    pub token_hint: String,
    /// 作废时刻（为空 = 现行）
    pub revoked_at: Option<String>,
    /// reissued / retired
    pub revoke_kind: Option<String>,
}

/// 按令牌明文找留痕（按摘要查）。
pub fn find_token_record(connection: &Connection, token: &str) -> rusqlite::Result<Option<TokenRecord>> {
    connection
        .query_row(
            "SELECT device_id, token_hint, revoked_at, revoke_kind FROM qr_token_history WHERE token_hash=?",
            [qr_token_digest(token)],
            |row| Ok(TokenRecord { device_id: row.get(0)?, token_hint: row.get(1)?, revoked_at: row.get(2)?, revoke_kind: row.get(3)? }),
        )
        .optional()
}

/// 页面上显示的令牌前几位（#6：够核对新旧标签，不足以还原令牌）。
pub const TOKEN_HINT_LENGTH: usize = 6;
/// 作废原因四选一（#6 第 1 条列举的情形，强制选择）；选「其他」须写明说明。
pub const REISSUE_REASONS: [&str; 4] = ["标签污损", "标签遗失", "设备转移", "其他"];
/// 作废说明输入框上限（页面 maxlength 取它）。与下面的总上限是一套口径：原因最长 4 字 +「：」= 5 字，
/// 150 + 5 = 155 < 200，正常从页面提交永远不会被截断；200 只兜住绕过页面直接发请求的超长内容（同 Python 版）。
pub const REISSUE_DETAIL_MAX_CHARS: usize = 150;
/// 作废原因拼好后入留痕的总上限（留痕页单元格能完整显示）。
pub const REISSUE_TEXT_MAX_CHARS: usize = 200;
/// 停用恢复原因上限（同上，留痕页一格显示得下）。
pub const RESTORE_REASON_MAX_CHARS: usize = 200;
/// 令牌作废种类：作废重发（设备照常在用，换新标签）。
pub const REVOKE_KIND_REISSUED: &str = "reissued";
/// 令牌作废种类：设备停用（报废），令牌随设备作废，不再发新标签。
pub const REVOKE_KIND_RETIRED: &str = "retired";
/// 停用（报废）状态：终态，期间按非在用免检（#4 第 8 条；只许停用、不许物理删除）。
pub const STATUS_RETIRED: &str = "报废";

/// 把页面选的原因与补充说明拼成留痕文字（#6 第 1 条：原因四选一强制；选「其他」须写说明）。
pub fn compose_reissue_reason(choice: &str, detail: &str) -> anyhow::Result<String> {
    let (choice, detail) = (choice.trim(), detail.trim());
    anyhow::ensure!(REISSUE_REASONS.contains(&choice), "请选择作废原因（标签污损 / 标签遗失 / 设备转移 / 其他）");
    anyhow::ensure!(choice != "其他" || !detail.is_empty(), "原因选「其他」时请写明具体情况");
    let text = if detail.is_empty() { choice.to_string() } else { format!("{choice}：{detail}") };
    Ok(text.chars().take(REISSUE_TEXT_MAX_CHARS).collect())
}

/// 生成一个从未发出过的令牌：随机数撞车概率可忽略，仍按留痕表（摘要唯一）查一遍，兑现「旧令牌永不复用」（#6）。
fn issue_unique_token(connection: &Connection) -> rusqlite::Result<String> {
    loop {
        let token = random_token();
        let used: bool = connection.query_row("SELECT EXISTS(SELECT 1 FROM qr_token_history WHERE token_hash=?)", [qr_token_digest(&token)], |r| r.get(0))?;
        if !used {
            return Ok(token);
        }
    }
}

/// 把设备名下尚未作废的令牌全部作废（正常只有一个），返回被作废的（留痕行号, 前 6 位）。
fn revoke_current_tokens(connection: &Connection, device_id: i64, actor: &str, kind: &str, reason: &str, at: &str) -> rusqlite::Result<Vec<(i64, String)>> {
    let mut statement = connection.prepare("SELECT id, token_hint FROM qr_token_history WHERE device_id=? AND revoked_at IS NULL")?;
    let rows: Vec<(i64, String)> = statement.query_map([device_id], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
    connection.execute(
        "UPDATE qr_token_history SET revoked_at=?, revoked_by=?, revoke_kind=?, revoke_reason=? WHERE device_id=? AND revoked_at IS NULL",
        params![at, actor, kind, reason, device_id],
    )?;
    Ok(rows)
}

/// 作废重发（#6 第 1 条）：旧令牌在主系统即刻作废（写作废时刻，导入层据此拦截作废后才收妥的旧令牌提交），
/// 采集端随下一份配置包生效（旧标签扫码 410 明示用新标签）；新令牌必不与任何发出过的令牌重复；
/// 全程留痕：谁、何时、原因、新旧对应（qr_token_history + 操作留痕）。已停用（报废）的设备不能重发。
/// reason 是已按 `compose_reissue_reason` 拼好的原因文字。返回新令牌。
pub fn reissue_token(connection: &Connection, device_id: i64, reason: &str, actor: &str) -> anyhow::Result<String> {
    let reason = reason.trim();
    anyhow::ensure!(!reason.is_empty(), "请选择作废原因（标签污损 / 标签遗失 / 设备转移 / 其他）");
    let device = get_device(connection, device_id)?.ok_or_else(|| anyhow::anyhow!("设备不存在"))?;
    anyhow::ensure!(device.retired_at.is_none(), "设备已停用（报废），不能再发新二维码");
    let now = now_text();
    let old = revoke_current_tokens(connection, device_id, actor, REVOKE_KIND_REISSUED, reason, &now)?;
    let new_token = issue_unique_token(connection)?;
    let new_id = record_token(connection, device_id, &new_token, actor, "作废重发")?;
    for (old_id, _) in &old {
        connection.execute("UPDATE qr_token_history SET replaced_by_id=? WHERE id=?", params![new_id, old_id])?;
    }
    connection.execute("UPDATE devices SET qr_token=? WHERE id=?", params![new_token, device_id])?;
    let old_hints = if old.is_empty() { "（无记录）".to_string() } else { old.iter().map(|(_, h)| h.as_str()).collect::<Vec<_>>().join("、") };
    audit(
        connection,
        actor,
        "二维码令牌作废重发",
        &format!("{} {}：旧令牌 {old_hints}… 作废 → 新令牌 {}…（原因：{reason}）", device.code, device.name, hint_of(&new_token)),
    )?;
    Ok(new_token)
}

/// 令牌前 6 位。
pub fn hint_of(token: &str) -> String {
    token.chars().take(TOKEN_HINT_LENGTH).collect()
}

/// 停用（报废）设备（#4 第 8 条：只许停用、不许物理删除——档案与全部历史记录保留）：
///   - 自 first_day 起状态为「报废」（终态，按非在用免检，判定引擎不再要求点检）；
///   - 二维码令牌立即作废：现行令牌记为随停用作废；devices.qr_token 换成谁都不知道的占位值并同样登记为已作废，
///     保证 qr_token 的每个值都有留痕；停用设备不再下发到采集端，旧标签扫码即提示设备已停用（410）；
///   - 未关闭的异常事件按设备员的选择处置（#4 第 6 条③）：close_events=true 随停用关闭，否则保持进行中（留痕）。
///     随停用关闭的方式 events::CLOSED_ON_RETIRE 在人工关闭清单里，之后任何重算都按人工关闭保留、不会重开（#22）。
pub fn retire_device(connection: &Connection, device_id: i64, first_day: NaiveDate, reason: &str, close_events: bool, actor: &str) -> anyhow::Result<()> {
    let reason = reason.trim();
    anyhow::ensure!(!reason.is_empty(), "请填写停用（报废）原因");
    let device = get_device(connection, device_id)?.ok_or_else(|| anyhow::anyhow!("设备不存在"))?;
    anyhow::ensure!(device.retired_at.is_none(), "设备已经停用");
    let now = now_text();
    connection.execute(
        "INSERT INTO device_status_periods(device_id, status, first_day, last_day, reason, set_by, set_at) VALUES (?,?,?,NULL,?,?,?)",
        params![device_id, STATUS_RETIRED, first_day.to_string(), format!("停用（报废）：{reason}"), actor, now],
    )?;
    revoke_current_tokens(connection, device_id, actor, REVOKE_KIND_RETIRED, &format!("设备停用（报废）：{reason}"), &now)?;
    let placeholder = issue_unique_token(connection)?;
    let placeholder_id = record_token(connection, device_id, &placeholder, actor, "停用占位")?;
    connection.execute(
        "UPDATE qr_token_history SET revoked_at=?, revoked_by=?, revoke_kind=?, revoke_reason='停用占位，从未下发' WHERE id=?",
        params![now, actor, REVOKE_KIND_RETIRED, placeholder_id],
    )?;
    connection.execute(
        "UPDATE devices SET retired_at=?, retired_by=?, retire_reason=?, qr_token=? WHERE id=?",
        params![now, actor, reason, placeholder, device_id],
    )?;
    let open_events: i64 = connection.query_row("SELECT COUNT(*) FROM abnormal_events WHERE device_id=? AND state='open'", [device_id], |r| r.get(0))?;
    if open_events > 0 {
        if close_events {
            connection.execute(
                "UPDATE abnormal_events SET state='closed', closed_at=?, close_mode=?, closed_by=?, close_note=? WHERE device_id=? AND state='open'",
                params![now, crate::events::CLOSED_ON_RETIRE, actor, format!("（设备停用：{reason}）"), device_id],
            )?;
        }
        audit(
            connection,
            actor,
            "停用时处置未关闭异常事件",
            &format!("{}：{open_events} 条{}", device.code, if close_events { "随停用关闭（时长算到停用时刻）" } else { "保持进行中" }),
        )?;
    }
    audit(connection, actor, "设备停用（报废）", &format!("{} 自 {first_day} 起停用，二维码令牌已作废：{reason}", device.code))?;
    Ok(())
}

/// 停用（报废）设备的恢复入口（#11 第 7 条：防误停用无救，管理员侧）。返回新令牌明文。
///   - 只有已停用的设备能恢复；同编号已被另一台在用设备复用时拒绝（#11 第 5 条：编号复用后两份档案各自独立）；
///   - 状态自 today 起改回在用（报废区间收口到前一天；当天生效口径同 #4 第 1 条，已出结论的不追溯）；
///   - 必须重新生成二维码令牌：停用时的令牌与占位令牌都已作废、永不复用，恢复须发新令牌、打新标签；
///   - 留痕：device_restorations 记下恢复前的停用信息与恢复原因，令牌留痕记「停用恢复重发」，另写操作留痕。
pub fn restore_device(connection: &Connection, device_id: i64, reason: &str, today: NaiveDate, actor: &str) -> anyhow::Result<String> {
    let reason: String = reason.trim().chars().take(RESTORE_REASON_MAX_CHARS).collect();
    let device = get_device(connection, device_id)?.ok_or_else(|| anyhow::anyhow!("设备不存在"))?;
    let Some(retired_at) = device.retired_at.clone() else { anyhow::bail!("设备没有停用，不需要恢复") };
    anyhow::ensure!(!reason.is_empty(), "请填写恢复原因（如「误停用」）");
    if let Some(holder) = find_active_by_code(connection, &device.code)? {
        anyhow::bail!("编号 {} 已由另一台在用设备（档案 {}）使用，不能恢复成同编号；如确需恢复，请先处理那台设备的编号", device.code, holder.id);
    }
    let (retired_by, retire_reason): (Option<String>, Option<String>) =
        connection.query_row("SELECT retired_by, retire_reason FROM devices WHERE id=?", [device_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let now = now_text();
    // 报废区间收口到恢复前一天（原止期为空=长期，记进 planned_last_day 以示「被提前收口」）
    connection.execute(
        "UPDATE device_status_periods SET planned_last_day=last_day, last_day=?, closed_by=?, closed_at=? \
         WHERE device_id=? AND status=? AND closed_at IS NULL",
        params![(today - Duration::days(1)).to_string(), actor, now, device_id, STATUS_RETIRED],
    )?;
    let token = issue_unique_token(connection)?;
    record_token(connection, device_id, &token, actor, "停用恢复重发")?;
    connection.execute(
        "UPDATE devices SET retired_at=NULL, retired_by=NULL, retire_reason=NULL, qr_token=? WHERE id=?",
        params![token, device_id],
    )?;
    connection.execute(
        "INSERT INTO device_restorations(device_id, previous_retired_at, previous_retired_by, previous_retire_reason, reason, restored_by, restored_at, new_token_hint) \
         VALUES (?,?,?,?,?,?,?,?)",
        params![device_id, retired_at, retired_by, retire_reason, reason, actor, now, hint_of(&token)],
    )?;
    audit(
        connection,
        actor,
        "停用设备恢复",
        &format!(
            "{} {}（档案 {device_id}）自 {today} 起恢复在用，重新生成二维码令牌 {}…（原停用于 {}：{}）；恢复原因：{reason}",
            device.code,
            device.name,
            hint_of(&token),
            retired_at.chars().take(16).collect::<String>().replace('T', " "),
            retire_reason.unwrap_or_default()
        ),
    )?;
    Ok(token)
}

/// 某天生效的应检班次（as_of 给定时只看那一刻之前已登记的变更；一条都没登记过时退回建档时的初始计划）。
pub fn shift_plan_on(connection: &Connection, device_id: i64, day: NaiveDate) -> rusqlite::Result<String> {
    Ok(connection
        .query_row(
            "SELECT shift_plan FROM device_shift_plans WHERE device_id=? AND effective_date<=? ORDER BY effective_date DESC, id DESC LIMIT 1",
            params![device_id, day.to_string()],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or_default())
}

/// 变更应检班次：只对生效日之后（含）的班次生效，不追溯（业务规格 第 9 条）。生效日可以是今天（Q1 当天生效）。
pub fn set_shift_plan(connection: &Connection, device_id: i64, plan: &str, effective: NaiveDate, actor: &str, note: &str) -> anyhow::Result<()> {
    anyhow::ensure!(!plan.is_empty(), "至少选一个应检班次");
    let before = shift_plan_on(connection, device_id, effective)?;
    connection.execute(
        "INSERT INTO device_shift_plans(device_id, effective_date, shift_plan, changed_by, changed_at, note) VALUES (?,?,?,?,?,?)",
        params![device_id, effective.to_string(), plan, actor, now_text(), note],
    )?;
    audit(
        connection,
        actor,
        "变更应检班次",
        &format!(
            "设备 {device_id} 自 {effective} 起：{} → {}",
            ei_core::calendar::shift_plan_names(&before),
            ei_core::calendar::shift_plan_names(plan)
        ),
    )?;
    Ok(())
}

/// 某天的设备状态（不带 as_of 的现行口径；判定引擎另有带 as_of 的版本）。
pub fn status_on(connection: &Connection, device_id: i64, day: NaiveDate) -> rusqlite::Result<String> {
    let text = day.to_string();
    Ok(connection
        .query_row(
            "SELECT status FROM device_status_periods WHERE device_id=? AND first_day<=? AND (last_day IS NULL OR last_day>=?) ORDER BY id DESC LIMIT 1",
            params![device_id, text, text],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or_else(|| STATUS_IN_USE.to_string()))
}

/// 设定设备状态（业务规格 第 8 条①）。设「在用」= 把自 first_day 起仍覆盖的免检区间收口到前一天
/// （原止期记进 planned_last_day，已出结论的班次按原止期判，不追溯）；设免检状态 = 新增区间（last_day 为空=长期）。
pub fn set_status(
    connection: &Connection,
    device_id: i64,
    status: &str,
    first_day: NaiveDate,
    last_day: Option<NaiveDate>,
    reason: &str,
    actor: &str,
) -> anyhow::Result<()> {
    let now = now_text();
    if status == STATUS_IN_USE {
        let previous_day = (first_day - Duration::days(1)).to_string();
        connection.execute(
            "UPDATE device_status_periods SET planned_last_day=last_day, last_day=?, closed_by=?, closed_at=? \
             WHERE device_id=? AND closed_at IS NULL AND (last_day IS NULL OR last_day>=?)",
            params![previous_day, actor, now, device_id, first_day.to_string()],
        )?;
    } else {
        anyhow::ensure!(EXEMPT_STATUSES.contains(&status), "状态只能是 在用/闲置/封存/停运");
        connection.execute(
            "INSERT INTO device_status_periods(device_id, status, first_day, last_day, reason, set_by, set_at) VALUES (?,?,?,?,?,?,?)",
            params![device_id, status, first_day.to_string(), last_day.map(|d| d.to_string()), reason, actor, now],
        )?;
    }
    audit(connection, actor, "设定设备状态", &format!("设备 {device_id}：自 {first_day} 起 {status}（{reason}）"))?;
    Ok(())
}

/// 当前未收口的免检区间（状态、起始日、止期）——配置包与详情页用。
pub fn current_status_period(connection: &Connection, device_id: i64, today: NaiveDate) -> rusqlite::Result<Option<(String, String, String)>> {
    let text = today.to_string();
    connection
        .query_row(
            "SELECT status, first_day, COALESCE(last_day,'') FROM device_status_periods WHERE device_id=? AND first_day<=? \
             AND (last_day IS NULL OR last_day>=?) ORDER BY id DESC LIMIT 1",
            params![device_id, text, text],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
}

/// 改班组归属（业务规格 第 9 条：班组只是分组管理与统计维度；#11 裁定①：班组只能在后台由设备员改）。
pub fn set_team(connection: &Connection, device_id: i64, team: &str, actor: &str) -> anyhow::Result<()> {
    connection.execute("UPDATE devices SET team=? WHERE id=?", params![team.trim(), device_id])?;
    audit(connection, actor, "改班组归属", &format!("设备 {device_id} → {}", if team.trim().is_empty() { "（无）" } else { team.trim() }))?;
    Ok(())
}

/// 改模板绑定（留痕）。
pub fn bind_template(connection: &Connection, device_id: i64, template_id: Option<i64>, actor: &str) -> anyhow::Result<()> {
    let previous: Option<i64> = connection.query_row("SELECT template_id FROM devices WHERE id=?", [device_id], |row| row.get(0))?;
    connection.execute("UPDATE devices SET template_id=? WHERE id=?", params![template_id, device_id])?;
    connection.execute(
        "INSERT INTO device_template_bindings(device_id, template_id, previous_template_id, changed_by, changed_at) VALUES (?,?,?,?,?)",
        params![device_id, template_id, previous, actor, now_text()],
    )?;
    audit(connection, actor, "改模板绑定", &format!("设备 {device_id}：{previous:?} → {template_id:?}"))?;
    Ok(())
}

/// 改名称/类别（名单导入更新基础字段用）。
pub fn update_basic(connection: &Connection, device_id: i64, name: &str, category: &str) -> rusqlite::Result<()> {
    connection.execute("UPDATE devices SET name=?, category=? WHERE id=?", params![name, category, device_id])?;
    Ok(())
}

/// 建档时刻（判定引擎「建档之前就已结束的班次不算应检」用）。
pub fn created_at(device: &Device) -> ei_core::calendar::FactoryTime {
    parse_moment(&device.created_at).unwrap_or_else(|| parse_moment("1970-01-01T00:00:00+08:00").expect("合法时刻"))
}

/// 把建档时刻改早（测试与种子回溯用；正式页面不调用）。
pub fn backdate_created_at(connection: &Connection, device_id: i64, moment: &ei_core::calendar::FactoryTime) -> rusqlite::Result<()> {
    connection.execute("UPDATE devices SET created_at=? WHERE id=?", params![moment_text(moment), device_id])?;
    connection.execute(
        "UPDATE device_shift_plans SET effective_date=?, changed_at=? WHERE device_id=? AND note='建档'",
        params![moment.date_naive().to_string(), moment_text(moment), device_id],
    )?;
    Ok(())
}

/// PostgreSQL 版（#43；迁移期间与本文件并存）。
pub mod pg;
