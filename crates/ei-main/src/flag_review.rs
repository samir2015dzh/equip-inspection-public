//! 标红的分级复核协同与争议保留（主系统，内网；#11 第 3 条、#11 裁定②，业务规格 第 2 条「复核动作本身留痕」；#20 三期）。
//!
//! 在双端架构里的位置：事后校验标红由摆渡导入（ferry_import）与照片处理（photos）产生，产生时即按 `store::classify_risk`
//! 定风险等级（规则见下）；本模块定「谁能怎样复核、复核到哪一步算闭环」，
//! 管理端「标红待复核」页（web/pages_review.rs）与只读 API（api.rs 的 /flags）调用。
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
//! 抽查三列（spot_checked_at / spot_checker / spot_check_note）跟着「当前这次结论」走（工单 #78①，现行 PostgreSQL 版 `pg.rs` 按此实现）：
//! 已闭环时，有值 = 这次结论已被设备部门抽查认可，没值 = 还没人抽查（待抽查清单列的就是这些）；
//! 未闭环时，有值 = 上一次结论被抽查退回时的退回意见（给重新复核的人看）。重新闭环是一次新结论，闭环时清空这三列；
//! 历次认可、退回的原话都在 flag_reviews 里，不随之丢失。
//!
//! 争议保留（#4 第 7 条，业务规格 第 2 条）：标红与异常事件都可标「争议保留」/解除，留痕进 audit_log；
//! 被标争议保留的记录照片跳过到期轮换，解除满 30 天后才清理（规则在 photo_rotation.rs）。
//!
//! 读写库的实现在 `pg.rs`。本文件留不碰库的常量、`Flag`、阶段文字。

/// 风险等级键（存 flags.risk）。
pub const RISK_HIGH: &str = "high";
pub const RISK_MEDIUM: &str = "medium";
pub const RISK_LOW: &str = "low";
/// 分档展示的顺序：高危在前。
pub const RISK_ORDER: [&str; 3] = [RISK_HIGH, RISK_MEDIUM, RISK_LOW];

/// 复核阶段（flag_reviews.stage）。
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
    /// 当前这次结论的闭环时刻（微秒精度，每闭环一次是一个新值）；None = 还没闭环。抽查据此认定「针对的是哪一次结论」
    pub reviewed_at: Option<String>,
    pub staff_reviewed_at: Option<String>,
    /// 已闭环时：当前这次结论被设备部门抽查认可的时刻（None = 还没人抽查）；未闭环时：上一次结论被抽查退回的时刻
    pub spot_checked_at: Option<String>,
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

/// 同原因批量复核的结果：按阶段计数（阶段, 条数），跳过的（设备编号, 原因）。
#[derive(Debug, Default)]
pub struct BatchOutcome {
    pub counts: Vec<(&'static str, usize)>,
    pub skipped: Vec<(String, String)>,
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

/// 争议保留备注最多保留的字数（一句话说清为什么保留）。
pub const DISPUTE_NOTE_MAX_CHARS: usize = 200;

/// 现行实现（PostgreSQL，#43）。
pub mod pg;
