//! 标红的分级复核协同与争议保留（主系统，内网；#11 第 3 条、#11 裁定②，业务规格 第 2 条「复核动作本身留痕」；#20 三期）。
//!
//! 在双端架构里的位置：事后校验标红由摆渡导入（ferry_import）与照片处理（photos）产生，产生时即按 `store::classify_risk`
//! 定风险等级（规则与 Python main/flag_review.py 的 classify_risk 一致，见下）；本模块定「谁能怎样复核、复核到哪一步算闭环」，
//! 管理端「标红待复核」页（web/pages_review.rs）与只读 API（api.rs 的 /flags）调用。逐模块移植自 Python main/flag_review.py。
//!
//! 风险分级（产生时定，存 flags.risk）：
//!   高危：精确哈希撞库（铭牌照文件哈希与本设备历史照片完全一致）、错拍他机（铭牌编号读出别的设备）、异常改回正常；
//!   中危：感知哈希高度相似、照片拍摄时间异常、照片缺失/无法识别、格式待人工核查、超出迟交护栏、早于提前护栏，及其他未列明种类；
//!   低危：铭牌编号读不清（照片本身没问题，只是 OCR 认不出；OCR 未接入，#11 裁定③，休眠）。
//! 复核闭环：
//!   低危、中危：事业部设备员（本事业部）复核即闭环（#11 裁定②）；设备部门可对已闭环的抽查（认可 / 退回重核，退回即重新进待复核）；
//!   高危：事业部设备员只能「初核」写意见，须设备部门「终核」才闭环；设备部门也可不等初核直接终核。
//! 同原因批量复核：同一种类（同一原因）的多条一次写一句结论批量处理，逐条照上面的规则（高危的批量只是批量初核）；
//! 不同种类混在一起不许批量——防止把不相干的告警一把关掉，告警疲劳把清单荒废。一次最多 BATCH_REVIEW_MAX 条。
//! 每一次复核动作逐次记 flag_reviews（只追加，触发器拒改删），flags 表上只放当前结论。
//!
//! 争议保留（#4 第 7 条，业务规格 第 2 条）：标红与异常事件都可标「争议保留」/解除，留痕进 audit_log；
//! 被标争议保留的记录照片跳过到期轮换，解除满 30 天后才清理（规则在 photo_rotation.rs）。

use crate::identity::{ROLE_DEPARTMENT, ROLE_DIVISION_STAFF};
use crate::store::{audit, now_text, risk_name};
use rusqlite::{Connection, OptionalExtension, params};

/// 本块的库迁移（第 5 版，见 schema::main_migrations）；只追加，发布后不改写。
pub const SCHEMA: &str = "
ALTER TABLE flags ADD COLUMN staff_reviewed_at TEXT;      -- 高危项的事业部初核时刻（初核后仍待复核，须部门终核）
ALTER TABLE flags ADD COLUMN staff_reviewer TEXT;
ALTER TABLE flags ADD COLUMN staff_review_note TEXT;
ALTER TABLE flags ADD COLUMN spot_checked_at TEXT;        -- 设备部门抽查（事业部已闭环的低/中危）
ALTER TABLE flags ADD COLUMN spot_checker TEXT;
ALTER TABLE flags ADD COLUMN spot_check_note TEXT;
ALTER TABLE flags ADD COLUMN dispute_hold INTEGER NOT NULL DEFAULT 0;  -- 争议保留：关联照片原图跳过到期清理（#4 第 7 条）
ALTER TABLE flags ADD COLUMN dispute_note TEXT;
ALTER TABLE flags ADD COLUMN dispute_set_by TEXT;
ALTER TABLE flags ADD COLUMN dispute_set_at TEXT;
ALTER TABLE flags ADD COLUMN dispute_released_at TEXT;    -- 解除争议保留的时刻：满 30 天后原图才可清理
ALTER TABLE abnormal_events ADD COLUMN dispute_hold INTEGER NOT NULL DEFAULT 0;  -- 争议保留：关联故障原图跳过轮换
ALTER TABLE abnormal_events ADD COLUMN dispute_note TEXT;
ALTER TABLE abnormal_events ADD COLUMN dispute_set_by TEXT;
ALTER TABLE abnormal_events ADD COLUMN dispute_set_at TEXT;
ALTER TABLE abnormal_events ADD COLUMN dispute_released_at TEXT;
ALTER TABLE photo_files ADD COLUMN original_purged_at TEXT;  -- 原图到期轮换清理的时刻（业务规格 第 2 条）
ALTER TABLE photo_files ADD COLUMN work_purged_at TEXT;      -- 工作副本到期轮换清理的时刻
CREATE TABLE flag_reviews(                   -- 标红复核动作逐次留痕（#11 第 3 条），只追加
    id INTEGER PRIMARY KEY,
    flag_id INTEGER NOT NULL,
    stage TEXT NOT NULL,                    -- 事业部复核 / 事业部初核 / 部门复核 / 部门终核 / 部门抽查认可 / 部门抽查退回
    actor TEXT NOT NULL, role TEXT,
    note TEXT NOT NULL,
    batch_size INTEGER NOT NULL DEFAULT 1,  -- 同原因批量复核时同一批的条数（单条复核为 1）
    created_at TEXT NOT NULL
);
CREATE INDEX idx_flag_reviews_flag ON flag_reviews(flag_id);
CREATE TRIGGER flag_reviews_no_update BEFORE UPDATE ON flag_reviews
BEGIN SELECT RAISE(ABORT, '只追加留痕表，不许改删'); END;
CREATE TRIGGER flag_reviews_no_delete BEFORE DELETE ON flag_reviews
BEGIN SELECT RAISE(ABORT, '只追加留痕表，不许改删'); END;
CREATE INDEX idx_photo_files_partition ON photo_files(partition);
";

/// 风险等级键（存 flags.risk）。
pub const RISK_HIGH: &str = "high";
pub const RISK_MEDIUM: &str = "medium";
pub const RISK_LOW: &str = "low";
/// 分档展示的顺序：高危在前。
pub const RISK_ORDER: [&str; 3] = [RISK_HIGH, RISK_MEDIUM, RISK_LOW];

/// 复核阶段（flag_reviews.stage，文案沿用 Python）。
pub const STAGE_STAFF_CLOSE: &str = "事业部复核";
pub const STAGE_STAFF_FIRST: &str = "事业部初核";
pub const STAGE_DEPT_CLOSE: &str = "部门复核";
pub const STAGE_DEPT_FINAL: &str = "部门终核";
pub const STAGE_SPOT_OK: &str = "部门抽查认可";
pub const STAGE_SPOT_REOPEN: &str = "部门抽查退回";

/// 一次批量复核最多处理的条数（#11 第 3 条）：一屏列得下、写一句结论能对得上；再多请分批或先按设备细看。
pub const BATCH_REVIEW_MAX: usize = 200;

/// 复核结论快捷项（规格说明 Q3 标定口径：复核结论结构化 =「确认造假 / 现场误报」快捷项 + 自由文本）。
pub const REVIEW_CONCLUSIONS: [&str; 3] = ["现场误报", "确认造假", "其他（见说明）"];

/// 复核页与 API 需要的一条标红的当前状态。
#[derive(Debug, Clone)]
pub struct Flag {
    pub id: i64,
    pub device_code: String,
    pub kind: String,
    pub risk: String,
    /// 记录生成时固化的事业部（没有记录的按设备当前事业部），授权用
    pub division: String,
    pub reviewed_at: Option<String>,
    pub staff_reviewed_at: Option<String>,
}

/// 取一条标红（不做范围校验，调用方按 division 判断越权）。
pub fn load_flag(connection: &Connection, flag_id: i64) -> rusqlite::Result<Option<Flag>> {
    connection
        .query_row(
            "SELECT f.id, d.code, f.kind, f.risk, COALESCE(s.division, d.division), f.reviewed_at, f.staff_reviewed_at \
             FROM flags f JOIN devices d ON d.id=f.device_id LEFT JOIN submissions s ON s.id=f.submission_id WHERE f.id=?",
            [flag_id],
            |row| {
                Ok(Flag {
                    id: row.get(0)?,
                    device_code: row.get(1)?,
                    kind: row.get(2)?,
                    risk: row.get(3)?,
                    division: row.get(4)?,
                    reviewed_at: row.get(5)?,
                    staff_reviewed_at: row.get(6)?,
                })
            },
        )
        .optional()
}

/// 当前复核状态的文字（页面与 API 的 review_stage 用）。
pub fn stage_text(risk: &str, reviewed_at: Option<&str>, staff_reviewed_at: Option<&str>) -> &'static str {
    if reviewed_at.is_some() {
        "已闭环"
    } else if risk == RISK_HIGH && staff_reviewed_at.is_some() {
        "待部门终核"
    } else {
        "待复核"
    }
}

/// 复核被拒（消息给页面当场显示）或库出错。
#[derive(Debug)]
pub enum ReviewError {
    /// 这条（或这批）不能由当前角色这样复核
    Refused(String),
    /// 库错误
    Db(rusqlite::Error),
}

impl std::fmt::Display for ReviewError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReviewError::Refused(text) => f.write_str(text),
            ReviewError::Db(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for ReviewError {}

impl From<rusqlite::Error> for ReviewError {
    fn from(error: rusqlite::Error) -> Self {
        ReviewError::Db(error)
    }
}

fn refused<T>(text: impl Into<String>) -> Result<T, ReviewError> {
    Err(ReviewError::Refused(text.into()))
}

/// 记一次复核动作（只追加）。
fn log(connection: &Connection, flag_id: i64, stage: &str, actor: &str, role: &str, note: &str, batch_size: usize) -> rusqlite::Result<()> {
    connection.execute(
        "INSERT INTO flag_reviews(flag_id, stage, actor, role, note, batch_size, created_at) VALUES (?,?,?,?,?,?,?)",
        params![flag_id, stage, actor, role, note, batch_size as i64, now_text()],
    )?;
    Ok(())
}

/// 按角色复核一条标红，返回所处的复核阶段（STAGE_*）。不合规则时返回 Refused。调用方管事务。
pub fn review(connection: &Connection, flag: &Flag, role: &str, actor: &str, note: &str, batch_size: usize) -> Result<&'static str, ReviewError> {
    let note = note.trim();
    if note.is_empty() {
        return refused("请写一句复核结论");
    }
    if flag.reviewed_at.is_some() {
        return refused("这条已经复核闭环了");
    }
    let high = flag.risk == RISK_HIGH;
    let moment = now_text();
    // 条件更新（WHERE reviewed_at IS NULL）防两人同时复核时后到者覆盖先到者的结论
    let stage = if role == ROLE_DIVISION_STAFF {
        if high {
            // 高危：事业部设备员只能初核，须设备部门终核才闭环（#11 第 3 条）
            if flag.staff_reviewed_at.is_some() {
                return refused("这条高危标红已初核，等设备部门终核");
            }
            let changed = connection.execute(
                "UPDATE flags SET staff_reviewed_at=?, staff_reviewer=?, staff_review_note=? WHERE id=? AND reviewed_at IS NULL AND staff_reviewed_at IS NULL",
                params![moment, actor, note, flag.id],
            )?;
            if changed == 0 {
                return refused("这条已经有人处理过了，请刷新再看");
            }
            STAGE_STAFF_FIRST
        } else {
            // 中/低危：事业部设备员复核即闭环（#11 裁定②）
            close(connection, flag.id, &moment, actor, note)?;
            STAGE_STAFF_CLOSE
        }
    } else if role == ROLE_DEPARTMENT {
        close(connection, flag.id, &moment, actor, note)?;
        if high { STAGE_DEPT_FINAL } else { STAGE_DEPT_CLOSE }
    } else {
        return refused("只有设备部门与事业部设备员能复核标红");
    };
    log(connection, flag.id, stage, actor, role, note, batch_size)?;
    let batch = if batch_size > 1 { format!("（同原因批量 {batch_size} 条）") } else { String::new() };
    audit(
        connection,
        actor,
        &format!("标红{stage}"),
        &format!("{} {}（{}）{batch}：{note}", flag.device_code, flag.kind, risk_name(&flag.risk)),
    )?;
    Ok(stage)
}

/// 闭环：写当前结论（条件更新，已闭环的不覆盖）。
fn close(connection: &Connection, flag_id: i64, moment: &str, actor: &str, note: &str) -> Result<(), ReviewError> {
    let changed = connection.execute(
        "UPDATE flags SET reviewed_at=?, reviewer=?, review_note=? WHERE id=? AND reviewed_at IS NULL",
        params![moment, actor, note, flag_id],
    )?;
    if changed == 0 {
        return refused("这条已经复核闭环了");
    }
    Ok(())
}

/// 同原因批量复核的结果：按阶段计数（阶段, 条数），跳过的（设备编号, 原因）。
#[derive(Debug, Default)]
pub struct BatchOutcome {
    pub counts: Vec<(&'static str, usize)>,
    pub skipped: Vec<(String, String)>,
}

/// 同原因批量复核（#11 第 3 条）。flags 必须同一种类、不超过 BATCH_REVIEW_MAX 条；逐条按 `review` 的规则处理，
/// 已闭环、已初核等逐条跳过不算错。调用方管事务。
pub fn review_batch(connection: &Connection, flags: &[Flag], role: &str, actor: &str, note: &str) -> Result<BatchOutcome, ReviewError> {
    if flags.is_empty() {
        return refused("没有勾选任何标红");
    }
    if flags.len() > BATCH_REVIEW_MAX {
        return refused(format!("一次最多批量复核 {BATCH_REVIEW_MAX} 条（本次勾了 {} 条），请分批", flags.len()));
    }
    let kinds: std::collections::BTreeSet<&str> = flags.iter().map(|f| f.kind.as_str()).collect();
    if kinds.len() > 1 {
        let listed: Vec<&str> = kinds.into_iter().collect();
        return refused(format!("批量复核只能是同一原因的标红（本次勾了 {}），请按原因分开处理", listed.join("、")));
    }
    if note.trim().is_empty() {
        return refused("请写一句复核结论");
    }
    let mut outcome = BatchOutcome::default();
    for flag in flags {
        match review(connection, flag, role, actor, note, flags.len()) {
            Ok(stage) => match outcome.counts.iter_mut().find(|(s, _)| *s == stage) {
                Some((_, count)) => *count += 1,
                None => outcome.counts.push((stage, 1)),
            },
            Err(ReviewError::Refused(reason)) => outcome.skipped.push((flag.device_code.clone(), reason)),
            Err(error) => return Err(error),
        }
    }
    Ok(outcome)
}

/// 设备部门抽查已由事业部设备员闭环的低/中危标红（#11 第 3 条、裁定②）：认可留痕；退回则清掉当前结论、重新进待复核
/// （原结论在 flag_reviews 里留着）。调用方管事务。
pub fn spot_check(connection: &Connection, flag: &Flag, actor: &str, role: &str, accepted: bool, note: &str) -> Result<&'static str, ReviewError> {
    let note = note.trim();
    if role != ROLE_DEPARTMENT {
        return refused("抽查由设备部门做");
    }
    if note.is_empty() {
        return refused("请写一句抽查意见");
    }
    if flag.reviewed_at.is_none() || flag.risk == RISK_HIGH {
        return refused("只能抽查已由事业部复核闭环的低危/中危标红");
    }
    let moment = now_text();
    let stage = if accepted {
        connection.execute(
            "UPDATE flags SET spot_checked_at=?, spot_checker=?, spot_check_note=? WHERE id=?",
            params![moment, actor, note, flag.id],
        )?;
        STAGE_SPOT_OK
    } else {
        connection.execute(
            "UPDATE flags SET reviewed_at=NULL, reviewer=NULL, review_note=NULL, spot_checked_at=?, spot_checker=?, spot_check_note=? WHERE id=?",
            params![moment, actor, note, flag.id],
        )?;
        STAGE_SPOT_REOPEN
    };
    log(connection, flag.id, stage, actor, role, note, 1)?;
    audit(connection, actor, &format!("标红{stage}"), &format!("{} {}：{note}", flag.device_code, flag.kind))?;
    Ok(stage)
}

/// 一条复核动作（页面展开看复核过程用）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct ReviewStep {
    pub stage: String,
    pub actor: String,
    pub role: String,
    pub note: String,
    pub batch_size: i64,
    pub created_at: String,
}

/// 某条标红的全部复核动作（按先后）。
pub fn review_history(connection: &Connection, flag_id: i64) -> rusqlite::Result<Vec<ReviewStep>> {
    let mut statement = connection.prepare("SELECT stage, actor, COALESCE(role, ''), note, batch_size, created_at FROM flag_reviews WHERE flag_id=? ORDER BY id")?;
    let rows = statement.query_map([flag_id], |row| {
        Ok(ReviewStep { stage: row.get(0)?, actor: row.get(1)?, role: row.get(2)?, note: row.get(3)?, batch_size: row.get(4)?, created_at: row.get(5)? })
    })?;
    rows.collect()
}

/// 争议保留备注最多保留的字数（与 Python 页面一致，一句话说清为什么保留）。
pub const DISPUTE_NOTE_MAX_CHARS: usize = 200;

fn clip(text: &str) -> String {
    text.trim().chars().take(DISPUTE_NOTE_MAX_CHARS).collect()
}

/// 标红标/解除「争议保留」（#4 第 7 条，Python views_review.flag_dispute）：标的时候必须写原因；
/// 保留期间关联照片原图到期也不清理，解除后满 30 天才清理。留痕进 audit_log。调用方管事务。
pub fn set_flag_dispute(connection: &Connection, flag: &Flag, hold: bool, actor: &str, note: &str) -> Result<(), ReviewError> {
    let note = clip(note);
    if hold && note.is_empty() {
        return refused("标争议保留请写明原因");
    }
    let moment = now_text();
    connection.execute(
        "UPDATE flags SET dispute_hold=?, dispute_note=COALESCE(?, dispute_note), dispute_set_by=?, dispute_set_at=?, dispute_released_at=? WHERE id=?",
        params![hold as i64, (!note.is_empty()).then_some(note.as_str()), actor, moment, (!hold).then_some(moment.as_str()), flag.id],
    )?;
    let action = if hold { "标红争议保留" } else { "解除标红争议保留" };
    let suffix = if note.is_empty() { String::new() } else { format!("：{note}") };
    audit(connection, actor, action, &format!("{} {}{suffix}", flag.device_code, flag.kind))?;
    Ok(())
}

/// 异常事件标/解除「争议保留」（#4 第 7 条，Python abnormal_events.set_dispute_hold）：关联故障原图跳过到期轮换，
/// 解除后满 30 天才清理。留痕进 audit_log。调用方管事务。
pub fn set_event_dispute(connection: &Connection, event_id: i64, hold: bool, actor: &str, note: &str) -> rusqlite::Result<()> {
    let note = clip(note);
    let moment = now_text();
    connection.execute(
        "UPDATE abnormal_events SET dispute_hold=?, dispute_note=COALESCE(?, dispute_note), dispute_set_by=?, dispute_set_at=?, dispute_released_at=? WHERE id=?",
        params![hold as i64, (!note.is_empty()).then_some(note.as_str()), actor, moment, (!hold).then_some(moment.as_str()), event_id],
    )?;
    let (device_id, item_name): (i64, String) =
        connection.query_row("SELECT device_id, item_name FROM abnormal_events WHERE id=?", [event_id], |row| Ok((row.get(0)?, row.get(1)?)))?;
    let action = if hold { "异常事件争议保留" } else { "解除异常事件争议保留" };
    let suffix = if note.is_empty() { String::new() } else { format!("：{note}") };
    audit(connection, actor, action, &format!("设备 {device_id} 「{item_name}」{suffix}"))
}

/// 当前被标争议保留的异常事件编号（异常事件页显示保留状态与解除按钮用）。
pub fn disputed_event_ids(connection: &Connection) -> rusqlite::Result<Vec<i64>> {
    let mut statement = connection.prepare("SELECT id FROM abnormal_events WHERE dispute_hold=1")?;
    let rows = statement.query_map([], |row| row.get(0))?;
    rows.collect()
}

/// PostgreSQL 版（#43；迁移期间与本文件并存）。
pub mod pg;
