//! 摆渡包导入（主系统，内网）：外网数据进入内网的唯一入口。
//!
//! 在双端架构里的位置：采集端封包 → 模拟摆渡搬到收件箱（FERRY_INBOX）→ 主系统导入车道把包登记成导入任务 →
//! 本模块逐包校验、逐条导入、维护异常事件 → 为每张照片登记低优先级的照片处理任务（photos）。
//!
//! 口径（业务规格 推进方式、第 2/4/5/6 条；#4、#6、#8、#9、#10、#12 定版口径）：
//!   - 包格式与完整性检查（ei_core::ferry_package 四道检查）不过的整包拒收，移入隔离区，「摆渡导入记录」页可见原因；
//!   - batch 包逐条导入、逐条去重（#8 第 3 条强幂等）：按 submission_uuid，已入账（或已在拦截区）的只记「重复」；
//!     一条内容不合约定只拒收这一条，同包其他记录照常入账；逐条结果写进 ferry_records；
//!   - 包内字段一律当作不可信输入重新校验（设备档案与编号对得上、班次、日期、版本号、照片是不是图片）；
//!   - 作废令牌拦截（#6 两层生效口径的第①层、#8 第 2 条）：令牌在主系统作废即刻生效——作废时刻之后才在采集端收妥、
//!     却仍用旧令牌的记录（摆渡间隙里旧标签的提交）不入正式账，原样存进拦截区，由设备部门/本事业部设备员放行或作废；
//!   - 乱序晚到（#8 第 3 条）：本设备已入账了更晚收到的记录、这条才到，记「乱序晚到」，异常事件链自本班上班时刻起重算；
//!   - 同班多版本（第 5 条）：版本号更大的成为当前版；版本号相同以收到时间更晚的为当前版；更小的入库留痕标已取代；
//!   - 改单沿用本班首次提交的铭牌照（#4 第 9 条）；没重拍的故障照沿用上一版的（#4 第 2 条①）；
//!   - 本版把「异常」改回「正常」：重置本班复核结论、标红「异常改回正常」重新进待复核（#4 第 9 条）；
//!   - 数值超限按记录固化的模板版本重判（#10），不依赖采集端的判断；
//!   - 所有自动校验都是事后校验（第 2 条）：这里只「标红」，从不丢弃一条点检记录。
//!
//! 切换到 PostgreSQL 之后在 `pg.rs` 补齐的两处：
//!   - 工单 #77①：文本字段带 NUL 的记录进门拒收、数据类库错误只拒收这一条（PostgreSQL 的文本存不下 NUL）；
//!   - 工单 #77②：同班几个版本不按版本先后到达时，给先到的版本回补故障照沿用、「误填」、「异常改回正常」标红。
//!     不碰库的判定在本文件：`control_char_reject_reason`、`compare_with_previous`。

use crate::MainConfig;
use crate::devices::Device;
use crate::store::{
    FLAG_BEFORE_EARLY_GUARD, FLAG_BEYOND_GUARD,
};
use crate::templates_store::ItemDef;
use ei_core::calendar::{FactoryTime, Shift, Timing, parse_date, parse_moment, shift_times};
use ei_core::contract::{ExceptionRecord, HoursRecord, PhotoBlob, Record, SubmissionRecord, SupplementRecord};
use ei_core::ferry_package::archive_package;
use ei_core::item_rules::{Status, judge_status};
use std::collections::HashMap;

/// 导入任务种类。
pub const TASK_IMPORT_PACKAGE: &str = "import_package";
/// 导入任务来源：恢复后重放（包在数据目录的重放暂存目录里，而不是摆渡收件箱，#7 第 7 条，见 restore.rs）。
pub const SOURCE_REPLAY: &str = "replay";

/// 已导入的包移入归档目录，并把文件修改时间记为归档时刻（#7 第 7 条：恢复到备份点 T 后重放归档时刻不早于 T 的包；
/// 跨卷移动时文件会保留原修改时间，所以这里显式改写）。
fn archive_imported(config: &MainConfig, path: &std::path::Path, filename: &str) {
    let directory = config.data_dir.join(crate::restore::ARCHIVE_DIR);
    if archive_package(path, &directory, filename) {
        let stamped = std::fs::File::options().write(true).open(directory.join(filename)).and_then(|file| file.set_modified(std::time::SystemTime::now()));
        if let Err(error) = stamped {
            tracing::warn!("[导入] 记归档时刻失败 {filename}：{error}");
        }
    }
}
/// 每个异常项最多几张故障照（#12 第 6 条：1–3 张）。
pub const MAX_FAULT_PHOTOS: usize = 3;
/// 期后调整种类：封账后才到的免检申报、点检记录、异常补充上报（业务规格 第 7 条）。
const LATE_EXCEPTION: &str = "封账后到达的免检申报";
const LATE_SUBMISSION: &str = "封账后到达的点检记录";
const LATE_SUPPLEMENT: &str = "封账后到达的异常补充上报";
/// 导入写的留痕、通知、事件重算用的操作者。
const ACTOR_IMPORT: &str = "系统导入";
/// 补充上报逐项的判定依据。
const SUPPLEMENT_BASIS: &str = "补充上报：现场发现异常（非原终端，只能报异常）";
/// 记录编号格式不合时的拒收原因。
const BAD_UUID: &str = "记录编号格式不对";
/// 记录编号格式：字母数字与 _-，8–64 位（不合的整条拒收，防止异常编号进库）。
fn valid_uuid(text: &str) -> bool {
    (8..=64).contains(&text.len()) && text.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// PostgreSQL 的文本列存不了的字符：NUL（U+0000，字节 0x00）。SQLite 能存、JSON 能传，到了 PostgreSQL 报 22021。
const NUL: char = '\u{0}';

/// 去掉文本里的 NUL：写逐条结果行（记录编号、种类、说明）前用，保证「拒收」这一行本身一定写得进库（工单 #77①）。
pub(crate) fn without_nul(text: &str) -> std::borrow::Cow<'_, str> {
    if text.contains(NUL) { std::borrow::Cow::Owned(text.replace(NUL, "")) } else { std::borrow::Cow::Borrowed(text) }
}

/// 进门检查（工单 #77① 第一层；业务规格 推进方式「包内字段一律当作不可信输入」）：记录里任何一个文本字段含 NUL 的，整条拒收，
/// 返回给人看的拒收原因（指明是哪个字段）；没有返回 None。
///
/// 为什么要拦：采集端取表单文字只去首尾空白，任何拿到二维码的人都能交上来一条带 NUL 的记录；这个字符 PostgreSQL 存不了，
/// 不先拦下的话要等库报错（见 `pg::data_error_reject_reason`，第二层兜底）。只拦 NUL：换行、制表符等别的控制字符库存得下，
/// 备注里的换行是正常内容，不在这里拒。照片数据（base64）不进文本列，不查。
/// 字段清单要与 `ei_core::contract` 里各种记录的文本字段保持一致：新加文本字段时这里要跟着加，
/// `tests_t77` 里有一条用例把样例记录的每个文本字段轮流塞 NUL，漏了会挂。
pub(crate) fn control_char_reject_reason(record: &Record) -> Option<String> {
    /// 逐项字段的说法：「某项」的备注。项名本身可能就带 NUL，写进原因前去掉。
    fn of_item(item_name: &str, field: &str) -> String {
        format!("「{}」的{field}", without_nul(&clip(item_name, 100)))
    }
    let hit = |text: &str| text.contains(NUL);
    let field: Option<String> = if hit(record.uuid()) {
        Some("记录编号".to_string())
    } else {
        match record {
            Record::Submission { data, .. } => [
                ("设备编号", &data.device_code),
                ("二维码令牌", &data.qr_token),
                ("归属日期", &data.biz_date),
                ("班次", &data.shift_key),
                ("签名", &data.signer),
                ("收到时间", &data.received_at),
                ("表单打开时刻", &data.form_opened_at),
                ("修改原因", &data.edit_reason),
                ("实际发现时间", &data.discovered_at),
            ]
            .into_iter()
            .find(|(_, text)| hit(text))
            .map(|(field, _)| field.to_string())
            .or_else(|| {
                data.results.iter().find_map(|result| {
                    [("名称", &result.item_name), ("正常/异常", &result.status), ("实测值", &result.value), ("备注", &result.note)]
                        .into_iter()
                        .find(|(_, text)| hit(text))
                        .map(|(field, _)| of_item(&result.item_name, field))
                })
            }),
            Record::Exception { data, .. } => [
                ("设备编号", &data.device_code),
                ("二维码令牌", &data.qr_token),
                ("归属日期", &data.biz_date),
                ("班次", &data.shift_key),
                ("免检原因", &data.reason),
                ("申报人", &data.declarer),
                ("申报时间", &data.declared_at),
            ]
            .into_iter()
            .find(|(_, text)| hit(text))
            .map(|(field, _)| field.to_string()),
            Record::Supplement { data, .. } => [
                ("设备编号", &data.device_code),
                ("二维码令牌", &data.qr_token),
                ("归属日期", &data.biz_date),
                ("班次", &data.shift_key),
                ("上报人", &data.signer),
                ("收到时间", &data.received_at),
                ("实际发现时间", &data.discovered_at),
            ]
            .into_iter()
            .find(|(_, text)| hit(text))
            .map(|(field, _)| field.to_string())
            .or_else(|| {
                data.items.iter().find_map(|entry| {
                    [("名称", &entry.item_name), ("异常说明", &entry.note)]
                        .into_iter()
                        .find(|(_, text)| hit(text))
                        .map(|(field, _)| of_item(&entry.item_name, field))
                })
            }),
            Record::Hours { data, .. } => [
                ("设备编号", &data.device_code),
                ("二维码令牌", &data.qr_token),
                ("归属日期", &data.biz_date),
                ("班次", &data.shift_key),
                ("填写人", &data.signer),
                ("收到时间", &data.received_at),
            ]
            .into_iter()
            .find(|(_, text)| hit(text))
            .map(|(field, _)| field.to_string()),
        }
    };
    field.map(|field| format!("{field}里含不可见控制字符（NUL，0x00），数据库存不了，这条记录整条拒收"))
}

/// 一条记录导入不成的原因。
#[derive(Debug)]
pub enum RecordError {
    /// 内容不合约定：只拒收这一条
    Invalid(String),
    /// 作废令牌：进拦截区
    Held(String, Device),
    /// 库错误等暂时性故障：整包回滚重试
    Fatal(anyhow::Error),
}

impl From<anyhow::Error> for RecordError {
    fn from(error: anyhow::Error) -> Self {
        RecordError::Fatal(error)
    }
}

fn invalid<T>(reason: impl Into<String>) -> Result<T, RecordError> {
    Err(RecordError::Invalid(reason.into()))
}

/// 一条记录的导入结果。
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// 入账（说明, 是否乱序晚到）
    Imported(String, bool),
    /// 重复（已入账或已在拦截区）
    Duplicate,
    /// 进拦截区（原因）
    Held(String),
    /// 拒收（原因）
    Rejected(String),
}

/// 逐条结果行（ferry_records）的结果、说明与是否乱序晚到。
fn outcome_row(outcome: &Outcome) -> (&'static str, String, bool) {
    match outcome {
        Outcome::Imported(summary, late) => ("入账", summary.clone(), *late),
        Outcome::Duplicate => ("重复", "已入账（或已在拦截区），不重复入账".to_string(), false),
        Outcome::Held(reason) => ("拦截", reason.clone(), false),
        Outcome::Rejected(reason) => ("拒收", reason.clone(), false),
    }
}

/// 包级结果与说明：由逐条结果计数（键为 [`outcome_row`] 的结果）与包内记录总数得出。
fn package_tally(counts: &HashMap<&'static str, usize>, total: usize) -> (&'static str, String) {
    let count = |key: &str| counts.get(key).copied().unwrap_or(0);
    let package_result = if total > 0 && count("重复") == total {
        "重复"
    } else if total > 0 && count("拒收") == total {
        "拒收"
    } else if count("拒收") > 0 || count("拦截") > 0 {
        "部分导入"
    } else {
        "导入"
    };
    (package_result, format!("共 {total} 条：入账 {}、重复 {}、拦截 {}、拒收 {}", count("入账"), count("重复"), count("拦截"), count("拒收")))
}

/// 记录结构不合约定时逐条结果行用的编号与种类（尽量从原始 JSON 里取）。
fn raw_uuid_and_kind(raw: &serde_json::Value) -> (String, String) {
    (raw.get("submission_uuid").and_then(|v| v.as_str()).unwrap_or("").to_string(), raw.get("kind").and_then(|v| v.as_str()).unwrap_or("").to_string())
}

/// 包内容（batch payload）不合约定时的包级说明。
fn batch_rejected_detail(error: &serde_json::Error) -> String {
    format!("包内容不合约定：{error}")
}

/// 拦截通知的标题、正文与去重键。
fn hold_notice(record: &Record, device: &Device, reason: &str) -> (String, String, String) {
    (
        format!("{} 有用作废标签提交的{}被拦截", device.code, record.kind_name()),
        format!("{reason}。记录未入正式账，已存入拦截待处理区，请核实后放行（入账）或作废（不入账、留档）。"),
        format!("拦截:{}", record.uuid()),
    )
}

/// 整包拒收的通知种类。
pub(crate) const NOTICE_PACKAGE_REJECTED: &str = "摆渡包拒收";

/// 包里有几条记录被拒收（其余照常入账）的通知：(标题, 正文, 去重键)，一个包一条。
fn records_rejected_notice(filename: &str, rejected: usize, pkg_id: &str) -> (String, String, String) {
    (
        format!("有 {rejected} 条点检记录被拒收，没有入账"),
        format!("{filename} 里有 {rejected} 条记录对不上设备档案或内容不合规，没有入账，对应班次可能会判漏检。每条的原因见「摆渡导入」页的逐条结果。"),
        format!("记录拒收:{pkg_id}"),
    )
}

/// 整包拒收的通知：(标题, 正文, 去重键)。去重键带日期与原因的开头（原因后半截可能带文件名、位置，每包不同）。
fn package_rejected_notice(filename: &str, reason: &str, today: chrono::NaiveDate) -> (String, String, String) {
    (
        "有摆渡包整包被拒收，里面的点检没有入账".into(),
        format!(
            "{filename}：{reason}。常见原因是两端摆渡口令不一致，或包在传输途中损坏。包留在主系统数据目录的 ferry-rejected 里；\
             原因消除后把完好的包重新放进收件箱即可（重复投递不会重复入账）。今天同样原因再被拒收的不再通知，全部拒收见「摆渡导入」页。"
        ),
        format!("包拒收:{today}:{}", reason.chars().take(16).collect::<String>()),
    )
}

/// 带 device_id 但与档案编号对不上：整条拒收。
fn device_mismatch(code: &str, device_id: i64) -> RecordError {
    RecordError::Invalid(format!("设备 {code}（device_id={device_id}）与主系统设备档案对不上"))
}

/// 名单里没有这个编号：整条拒收。
fn not_listed(code: &str) -> RecordError {
    RecordError::Invalid(format!("设备 {code} 不在主系统设备名单里"))
}

/// 令牌就是设备现行令牌（且设备未停用）：不用查留痕直接放行。
fn token_is_current(device: &Device, token: &str) -> bool {
    token == device.qr_token && device.retired_at.is_none()
}

/// 按令牌留痕判放行还是拦截（[`check_qr_token`] 查库之后的纯判断）。
fn token_verdict(device: &Device, record: Option<crate::devices::TokenRecord>, submitted_at: &FactoryTime) -> Result<(), RecordError> {
    let Some(record) = record.filter(|r| r.device_id == device.id) else {
        return Err(RecordError::Held(format!("所用二维码令牌不属于设备 {}（未知或别的设备的令牌）", device.code), device.clone()));
    };
    let Some(revoked_at) = record.revoked_at.as_deref().and_then(parse_moment) else { return Ok(()) };
    if *submitted_at < revoked_at {
        return Ok(());
    }
    let what = if record.revoke_kind.as_deref() == Some("retired") { "随设备停用作废" } else { "已作废重发" };
    Err(RecordError::Held(
        format!(
            "所用二维码标签（令牌 {}…）{what}于 {}，该记录 {} 才在采集端收妥（摆渡间隙里的旧标签提交）",
            record.token_hint,
            revoked_at.format("%m-%d %H:%M"),
            submitted_at.format("%m-%d %H:%M")
        ),
        device.clone(),
    ))
}

fn parse_time(text: &str, field: &str) -> Result<FactoryTime, RecordError> {
    parse_moment(text).ok_or_else(|| RecordError::Invalid(format!("{field} {text:?} 不是合法时间")))
}

fn parse_shift(biz_date: &str, shift_key: &str) -> Result<(chrono::NaiveDate, Shift), RecordError> {
    let day = parse_date(biz_date).ok_or_else(|| RecordError::Invalid(format!("归属日期 {biz_date:?} 不合法")))?;
    let shift = Shift::from_key(shift_key).ok_or_else(|| RecordError::Invalid(format!("班次 {shift_key:?} 不合法")))?;
    Ok((day, shift))
}

fn clip(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

fn check_exception_reason(data: &ExceptionRecord) -> Result<(), RecordError> {
    if data.reason.trim().is_empty() {
        return invalid("免检申报缺少原因");
    }
    Ok(())
}

/// 补填工时的入参校验：两项至少填一项，各在 0–24 小时之间；要有填写人。
fn check_hours(data: &HoursRecord) -> Result<(), RecordError> {
    let valid = |v: Option<f64>| v.is_none_or(|v| (0.0..=ei_core::work_hours::HOURS_MAX).contains(&v));
    if data.run_hours.is_none() && data.repair_hours.is_none() {
        return invalid("补填工时两项都是空的");
    }
    if !valid(data.run_hours) || !valid(data.repair_hours) {
        return invalid("补填的工时不在 0–24 小时之间");
    }
    if data.signer.trim().is_empty() {
        return invalid("补填工时缺少填写人");
    }
    Ok(())
}

fn exception_summary(device: &Device, day: chrono::NaiveDate, shift: Shift) -> String {
    format!("{} {day} {} 免检申报", device.code, shift.name())
}

/// 还原包里的一张照片并按文件头认格式（工单 #55 第 3 条）。返回要归档的原图字节；
/// 还原不出来、或按文件头认不出任何图片格式的，**不归档原件**，返回写进「照片无法识别」标红说明的一句话（认不出格式的带文件哈希与大小，
/// 留作事后核对）。记录照常入库、不拒整条（需求§2：所有自动校验都是事后校验）。
/// HEIC/HEIF 认得出容器，照常归档、按 #8 第 5 条「格式待人工核查」处理，原件只走收紧的原图下载入口。
fn decode_photo(blob: &PhotoBlob) -> Result<Vec<u8>, String> {
    let Some(bytes) = blob.bytes().filter(|b| !b.is_empty()) else { return Err("照片数据无法还原".into()) };
    if ei_core::photo::detect_extension(&bytes).is_none() {
        return Err(unrecognized_photo_note(&bytes));
    }
    Ok(bytes)
}

/// 认不出格式的照片数据：不存原件，只把文件哈希与大小写进标红说明（工单 #55 第 3 条）。
fn unrecognized_photo_note(bytes: &[u8]) -> String {
    format!("按文件头认不出图片格式，未保存原件；文件哈希 {}，大小 {} 字节", ei_core::photo::sha256_hex(bytes), bytes.len())
}

/// 点检项定义查找：先按固化版本的快照，快照里没有的再按设备现绑模板的现行版本找。
struct ItemLookup {
    by_id: HashMap<i64, ItemDef>,
    by_name: HashMap<String, ItemDef>,
}

impl ItemLookup {
    /// 由设备现绑模板的现行项与固化版本的项建查找表（[`ItemLookup::new`] 查库之后的纯组装）。
    fn from_items(current: Vec<ItemDef>, version_items: &[ItemDef]) -> ItemLookup {
        let mut by_id = HashMap::new();
        for item in current {
            by_id.insert(item.id, item);
        }
        for item in version_items {
            by_id.insert(item.id, item.clone());
        }
        let mut by_name: HashMap<String, ItemDef> = by_id.values().map(|i| (i.name.clone(), i.clone())).collect();
        for item in version_items {
            by_name.insert(item.name.clone(), item.clone());
        }
        ItemLookup { by_id, by_name }
    }

    fn find(&self, id: i64, name: &str) -> Option<&ItemDef> {
        self.by_id.get(&id).or_else(|| self.by_name.get(name))
    }
}

/// 固化列：填法、标准、阈值与开闭、单位、判定依据（#10 第 2 条）。
fn frozen_columns(item: Option<&ItemDef>) -> (Option<String>, Option<String>, Option<f64>, Option<f64>, Option<bool>, Option<bool>, Option<String>) {
    match item {
        None => (None, None, None, None, None, None, None),
        Some(item) => {
            let range = item.range.as_ref();
            (
                Some(item.fill_kind.key().to_string()),
                Some(item.standard.clone()),
                range.and_then(|r| r.low),
                range.and_then(|r| r.high),
                range.map(|r| r.low_inclusive),
                range.map(|r| r.high_inclusive),
                range.map(|r| r.unit.clone()),
            )
        }
    }
}

/// 点检提交的班次与入参检查（查库之前）：归属日期与班次、版本号、逐项结果非空。
fn submission_header(data: &SubmissionRecord) -> Result<(chrono::NaiveDate, Shift), RecordError> {
    let (day, shift) = parse_shift(&data.biz_date, &data.shift_key)?;
    if data.version < 1 {
        return invalid("版本号不合法");
    }
    if data.results.is_empty() {
        return invalid("没有逐项结果");
    }
    Ok((day, shift))
}

/// 实际发现时间（选填，业务规格 第 5 条）：只能落在「本班可以开始填写的时刻」到收妥时刻之间；越界的截到边界。
///
/// 下界取本班最早可提前填写的时刻（上班时刻 − 提前护栏，Q7 补充②），不取上班时刻（工单 #79 顺带核实的小毛刺）：
/// 操作者可以提前给下一班填表，从那一刻起就可能在设备跟前发现故障；按上班时刻截的话，提前填的表（收妥在上班之前）
/// 上填的发现时间一律被截成收妥时刻，操作者填的值留不住。
/// 这里存下的是操作者填的时刻（记录详情照实显示）；异常事件的开始时刻另按「不早于本班上班时刻」取
/// （`events::discovered_within_shift`），免得落进上一班的时间窗、被上一班随后交的「正常」关掉。
/// **与采集端收表时的校验（ei-collector `web.rs` 的 `parse_discovered_at`）是同一条规则的两处实现，口径须一致**——
/// 采集端不收早于这个下界、晚于当时的发现时间；这里对已经到了的包不拒收，只截边界。两端的提前护栏各读各的环境变量
/// （EARLY_FILL_LEAD_HOURS），部署时要配成一样。点检提交、补充上报导入都走这里。
fn clamp_discovered(text: &str, times: &ei_core::calendar::ShiftTimes, received_at: &FactoryTime) -> Result<Option<FactoryTime>, RecordError> {
    if text.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(parse_time(text, "实际发现时间")?.max(times.early_opens_at).min(*received_at)))
}

/// 同班多版本（第 5 条）：本班还没有版本，或版本号更大，或版本号相同而收到时间更晚，就成为当前版。
fn becomes_current(newest: Option<&(i64, String)>, version: i64, received_text: &str) -> bool {
    match newest {
        None => true,
        Some((newest_version, at)) => version > *newest_version || (version == *newest_version && received_text > at.as_str()),
    }
}

/// 逐项判定：对位到点检项定义（固化版本优先），数值项超出正常范围自动判异常，按记录固化的模板版本的阈值与开闭重判（#10 第 2、5 条）。
/// 返回（点检项定义, 截短后的值, 判定状态, 判定依据）。
fn judge_result(lookup: &ItemLookup, result: &ei_core::contract::ResultEntry) -> (Option<ItemDef>, String, Status, String) {
    let item = lookup.find(result.item_id, &result.item_name).cloned();
    let value = clip(&result.value, 50);
    let (status, basis) = match &item {
        Some(def) => judge_status(&def.rule(), Status::from_key(&result.status), &value),
        None => (Status::from_key(&result.status), "模板里找不到这一项，按操作者选的正常/异常".to_string()),
    };
    (item, value, status, basis)
}

/// 「误填」成不成立：操作者勾了「误填」，本版这一项判正常，且上一版这一项是异常（#4 第 6 条①）。`before` 是上一版同一项的（状态, 故障照文件名 JSON）。
fn misfiled_holds(claimed: bool, status: Status, before: Option<&(String, String)>) -> bool {
    claimed && status == Status::Normal && before.is_some_and(|(s, _)| s == "abnormal")
}

/// 一个版本的某一项「与上一版比较」得出的结论（业务规格 第 5 条同班多版本；#4 第 2 条①、第 6 条①、第 9 条）。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct AgainstPrevious {
    /// 故障照文件名：本版自带的；没带、仍判异常时沿用上一版的
    pub(crate) fault_files: Vec<String>,
    /// 故障照是沿用上一版的
    pub(crate) fault_inherited: bool,
    /// 「误填」成立
    pub(crate) misfiled: bool,
    /// 本版把这一项由异常改回了正常（要标红「异常改回正常」、重置本班复核）
    pub(crate) back_to_normal: bool,
}

/// 「与上一版比较」的唯一一份判定（工单 #77②）：一个版本入账时算自己的结论用它，同班更早的版本晚到、要给后面的版本回补时也用它，
/// 两处不会走样。只做判断、不碰库。
///   - `status`：本版这一项的判定状态；
///   - `brought_fault_photos` / `own_fault_files`：本版这一项有没有自带故障照、其中存下来的文件名（带了但全都认不出时为空，同样不沿用）；
///   - `misfiled_claimed`：操作者有没有勾「误填」；
///   - `before`：上一版同一项的（状态, 故障照文件名 JSON）；没有上一版、或上一版没有这一项为 None。
///
/// 「上一版」指本班版本链上紧邻的上一版（按版本号，同号按收到时刻）：按版本先后到达时，它就是这一版到达那一刻的现行版。
pub(crate) fn compare_with_previous(
    status: Status,
    brought_fault_photos: bool,
    own_fault_files: Vec<String>,
    misfiled_claimed: bool,
    before: Option<&(String, String)>,
) -> AgainstPrevious {
    let (fault_files, fault_inherited) = if status == Status::Abnormal && !brought_fault_photos {
        // 本版没重拍故障照：沿用上一版的，附件随版本保留不丢失（#4 第 2 条①）
        let inherited: Vec<String> = before.map(|(_, files)| serde_json::from_str(files).unwrap_or_default()).unwrap_or_default();
        let any = !inherited.is_empty();
        (inherited, any)
    } else {
        (own_fault_files, false)
    };
    AgainstPrevious {
        fault_files,
        fault_inherited,
        misfiled: misfiled_holds(misfiled_claimed, status, before),
        back_to_normal: status != Status::Abnormal && before.is_some_and(|(s, _)| s == "abnormal"),
    }
}

fn too_many_fault_photos(item_name: &str) -> RecordError {
    RecordError::Invalid(format!("「{item_name}」故障照超过 {MAX_FAULT_PHOTOS} 张"))
}

/// 故障照无法识别的标红说明；note 是 [`decode_photo`] 给的原因（认不出格式的带文件哈希与大小）。
fn fault_unreadable_detail(item_name: &str, note: &str) -> String {
    format!("「{item_name}」的故障照片不是可识别的图片数据（{note}）")
}

/// 铭牌照缺失 / 无法识别的标红说明。unreadable 为 None 表示缺失：这句话固定不变，沿用照片补上时按它精确匹配删掉旧标红；
/// 为 Some 表示包里有照片但无法识别，带上 [`decode_photo`] 给的原因。
fn plate_missing_detail(unreadable: Option<&str>) -> String {
    match unreadable {
        Some(note) => format!("铭牌照片不是可识别的图片数据（{note}），请人工核对"),
        None => "铭牌照片缺失，请人工核对".to_string(),
    }
}

fn back_to_normal_reason(items: &[String]) -> String {
    format!("本版把「{}」由异常改回正常", items.join("、"))
}

/// 「设备编号 归属日期 班次名」。
fn shift_label(device: &Device, biz_date: &str, shift: Shift) -> String {
    format!("{} {biz_date} {}", device.code, shift.name())
}

fn version_label(label: &str, version: i64) -> String {
    format!("{label} 第 {version} 版")
}

fn overturn_detail(version: i64, received_at: &FactoryTime, timing: Timing) -> String {
    format!("收到第 {version} 版（服务器收到 {}，{}）", received_at.format("%m-%d %H:%M"), timing.name())
}

/// 入账说明；`late_from` 有值表示乱序晚到（异常事件链自本班上班时刻起重算）。
fn submission_summary(
    label: &str,
    version: i64,
    timing: Timing,
    abnormal_count: usize,
    evidence: Option<&str>,
    late_from: Option<&ei_core::calendar::ShiftTimes>,
) -> String {
    let mut summary = format!("{label} 第 {version} 版（{}，异常 {abnormal_count} 项，证据等级 {}）", timing.name(), evidence.unwrap_or("校验中"));
    if let Some(times) = late_from {
        summary.push_str(&format!("；乱序晚到，异常事件链已自 {} 起按业务时间重算", times.starts_at.format("%m-%d %H:%M")));
    }
    summary
}

/// 临时试车点检通知的标题、正文与去重键（同一班次只通知一次）。
fn trial_run_notice(device: &Device, biz_date: &str, shift: Shift, signer: &str, received_at: &FactoryTime) -> (String, String, String) {
    (
        format!("{} 有临时试车点检，请确认是否恢复在用", device.code),
        format!(
            "{} {} 当前登记为免检状态（闲置/封存/停运），{biz_date} {} 收到 {signer} 提交的「临时试车点检」（服务器收到 {}）。已恢复使用的到设备详情页改回「在用」。",
            device.code,
            device.name,
            shift.name(),
            received_at.format("%m-%d %H:%M")
        ),
        format!("试车点检:{}:{biz_date}:{}", device.id, shift.key()),
    )
}

/// 班次护栏核对的纯判断：越过迟交护栏或早于可提前填写时刻的，返回（标红种类, 说明）。
fn guard_flag(day: chrono::NaiveDate, shift: Shift, received_at: &FactoryTime, timing: Timing) -> Option<(&'static str, String)> {
    let times = shift_times(day, shift);
    if timing == Timing::BeyondGuard {
        Some((
            FLAG_BEYOND_GUARD,
            format!(
                "收到时间 {} 已过本班迟交护栏（{}），内容照收，不计本班完成",
                received_at.format("%m-%d %H:%M"),
                times.late_guard_ends_at.format("%m-%d %H:%M")
            ),
        ))
    } else if timing == Timing::Early && *received_at < times.early_opens_at {
        Some((
            FLAG_BEFORE_EARLY_GUARD,
            format!("收到时间 {} 早于本班可提前填写的时刻（{}）", received_at.format("%m-%d %H:%M"), times.early_opens_at.format("%m-%d %H:%M")),
        ))
    } else {
        None
    }
}

/// 重置复核的留痕动作。
const RESET_AUDIT_ACTION: &str = "重置复核状态";

/// 已复核标红被重置后的说明：原说明后附原复核人、时刻与意见及重置原因。
fn reset_flag_detail(detail: &str, reviewer: &str, reviewed_at: &str, note: &str, reason: &str) -> String {
    format!("{detail}（原复核：{reviewer} {}：{note}；因{reason}重置，重新待复核）", &reviewed_at[..16.min(reviewed_at.len())])
}

fn reset_new_flag_detail(reason: &str) -> String {
    format!("{reason}，复核状态已重置，请重新复核")
}

fn reset_audit_detail(device_id: i64, biz_date: &str, shift: Shift, reason: &str) -> String {
    format!("设备 {device_id} {biz_date} {}：{reason}", shift.name())
}

/// 补充上报的班次与入参检查（查库之前）。
fn supplement_header(data: &SupplementRecord) -> Result<(chrono::NaiveDate, Shift), RecordError> {
    let (day, shift) = parse_shift(&data.biz_date, &data.shift_key)?;
    if data.items.is_empty() {
        return invalid("补充上报没有报任何异常项");
    }
    Ok((day, shift))
}

fn supplement_item_label(item_name: &str, note: &str) -> String {
    format!("「{item_name}」{}", if note.trim().is_empty() { String::new() } else { format!("：{}", clip(note, 60)) })
}

/// 补充上报通知的标题、正文与去重键。`without_event` 是没能开出异常事件的项（现行模板与上报时的模板里都没有、或已删项迁走），如实写明。
fn supplement_notice(
    device: &Device,
    biz_date: &str,
    shift: Shift,
    signer: &str,
    names: &[String],
    without_event: &[String],
    uuid: &str,
) -> (String, String, String) {
    let events = if without_event.is_empty() {
        "异常事件已按上报开启，请到现场核实。".to_string()
    } else {
        let others = if without_event.len() < names.len() { "其余项的异常事件已按上报开启；" } else { "" };
        format!("{others}「{}」已不在这台设备的点检模板里，没有开异常事件，请到现场核实后自行跟进。", without_event.join("」「"))
    };
    (
        format!("{} 收到异常补充上报", device.code),
        format!(
            "{} {biz_date} {}：{} 用另一部手机追加上报异常 {}。原记录未被改动，{events}",
            device.code,
            shift.name(),
            clip(signer, 50),
            names.join("、")
        ),
        format!("补充上报:{uuid}"),
    )
}

fn supplement_month_detail(device: &Device, biz_date: &str, shift: Shift) -> String {
    format!("{} {biz_date} {} 补充上报", device.code, shift.name())
}

fn supplement_summary(device: &Device, biz_date: &str, shift: Shift, count: usize) -> String {
    format!("{} {biz_date} {} 异常补充上报（{count} 项）", device.code, shift.name())
}

fn release_failed(reason: &str) -> String {
    format!("放行入账失败：{reason}")
}

/// 拦截记录已被放行或作废过。
const ALREADY_HANDLED: &str = "该记录已处理过";
pub(crate) const RELEASE_AUDIT_ACTION: &str = "拦截记录放行";
const VOID_AUDIT_ACTION: &str = "拦截记录作废";

fn release_audit_detail(held_id: i64, note: &str, summary: &str) -> String {
    format!("拦截 {held_id}：{note}；{summary}")
}

fn void_audit_detail(held_id: i64, note: &str) -> String {
    format!("拦截 {held_id}：{note}")
}

fn check_void_note(note: &str) -> anyhow::Result<()> {
    anyhow::ensure!(!note.trim().is_empty(), "请写明作废说明");
    Ok(())
}

/// PostgreSQL 版（工单 #42）：逐条短写事务、照片先暂存提交后归位、
/// 包级结果最后单独登记，多个执行者可并行导入不同的包。路径 `crate::ferry_import::pg::…`。
pub mod pg;
