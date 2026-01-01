//! 双端数据契约：摆渡包里装什么（外→内的记录、心跳；内→外的配置）。
//!
//! 在双端架构里的位置：采集端按这里的类型封包，主系统按这里的类型拆包——字段定义只此一处，两端不会各写各的。
//!
//! 内→外配置包的白名单（#8 第 1 条反向同步数据最小化）：配置包的类型本身就是白名单——下面 `Config*` 结构体里
//! 没有的字段根本序列化不出来；主系统封包前还会把 JSON 再与 `CONFIG_FIELD_WHITELIST` 逐字段比对一遍（双保险）。
//! 只下发五类：① 有效令牌的摘要（#53 起现行令牌也只发摘要，含已作废令牌摘要）；② 精简模板（现行版本，只含填表所需字段）；③ 设备当前状态与起止期；
//! ④ 最近 1–2 个班次主系统收到的情况与待更正提示（不含填写内容、签名）；⑤ 当前未关闭的异常项与开始时刻。
//! #21 起白名单扩两项采集端设置（都不含任何点检数据或个人信息）：⑥ 故障快捷标签 `fault_tags`——设备员在管理端按事业部
//! 维护的标签清单；⑦ 模块开关 `abnormal_report_enabled`——采集端「异常补充上报」模块开没开（默认关）；#35 起按事业部各一个，
//! 值由单个布尔改为按事业部的开关表（见 [`ConfigAbnormalReport`]，老包的单个布尔照样能解析）。
//! #68 再加一项 ⑧ 每班工作时间 `shift_work_hours`（三个数，全厂一份，不含任何点检数据）：下班前补填工时用。
//! 历史点检明细、历史照片、月度矩阵、完整台账、账号一律不下发。
//!
//! 外→内记录一律当作不可信输入：主系统拆包后还要逐字段重新校验（设备、班次、日期、版本号、照片是否真是图片）。

use crate::work_hours::ShiftWorkHours;
use serde::{Deserialize, Serialize};

/// 照片在包里的形态：base64 编码的原始字节（扩展名由主系统按文件头重新识别，不信包里的文件名）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PhotoBlob {
    /// base64（标准字母表）编码的照片字节
    pub data_b64: String,
}

impl PhotoBlob {
    /// 由字节生成。
    pub fn from_bytes(bytes: &[u8]) -> PhotoBlob {
        use base64::Engine;
        PhotoBlob { data_b64: base64::engine::general_purpose::STANDARD.encode(bytes) }
    }

    /// 还原字节；不是合法 base64 返回 None（主系统据此标「照片无法识别」）。
    pub fn bytes(&self) -> Option<Vec<u8>> {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.decode(self.data_b64.as_bytes()).ok()
    }
}

/// 一条点检提交（一个版本）里的逐项结果。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ResultEntry {
    /// 点检项编号（模板版本里的稳定编号）
    pub item_id: i64,
    /// 点检项名称（编号对不上时主系统按名称兜底对位）
    pub item_name: String,
    /// normal / abnormal（采集端已按范围自动判过一次，主系统按固化版本再判）
    pub status: String,
    /// 实测值或文字记录
    pub value: String,
    /// 备注（故障说明）
    pub note: String,
    /// 采集端是否因数值超限自动判了异常
    pub auto_abnormal: bool,
    /// 把异常改回正常时操作者注明「误填」（#4 第 6 条①）
    pub misfiled: bool,
    /// 故障照 0–3 张（#12 第 6 条）；本版没重拍时为空，主系统沿用上一版的
    pub fault_photos: Vec<PhotoBlob>,
}

/// 点检提交记录（外→内）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SubmissionRecord {
    /// 设备编号
    pub device_code: String,
    /// 设备档案主键（随配置包下发、提交时回带；编号可被报废后的新设备复用，按它认档案不会串账）。
    /// 缺省为 0 = 没带（#11 第 5 条：主系统按 令牌 → 在用编号 兜底认档案，见 ferry_import::find_device）
    #[serde(default)]
    pub device_id: i64,
    /// 扫码所用令牌：主系统导入层据此拦截作废后仍从旧标签提交的数据（#6、#8 第 2 条）
    pub qr_token: String,
    /// 所选班次的归属日期（YYYY-MM-DD）
    pub biz_date: String,
    /// 所选班次键
    pub shift_key: String,
    /// 本班第几版（首次提交为 1，确认修改后递增，业务规格 第 5 条）
    pub version: i64,
    /// 签名（自报姓名，业务规格 第 3 条）
    pub signer: String,
    /// 采集端服务器收妥时刻（权威时间，业务规格 第 2 条第①层）
    pub received_at: String,
    /// 服务端记录的表单打开时刻（Q7 锚点）
    pub form_opened_at: String,
    /// 修改原因（正常↔异常互改必填，业务规格 第 5 条）
    pub edit_reason: String,
    /// 实际发现时间（选填，业务规格 第 5 条）
    pub discovered_at: String,
    /// 填表页所用模板编号与版本号（#10：主系统据此固化记录所用的版本）
    pub template_id: i64,
    /// 模板版本号
    pub template_version: i64,
    /// 闲置/封存/停运期间的临时试车点检（#12 第 8 条）
    pub trial_run: bool,
    /// 铭牌照（本班首次提交必有；改单沿用首次的，不重传）
    pub plate_photo: Option<PhotoBlob>,
    /// 逐项结果
    pub results: Vec<ResultEntry>,
}

/// 班次免检申报（外→内，业务规格 第 8 条②）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ExceptionRecord {
    /// 设备编号
    pub device_code: String,
    /// 设备档案主键（缺省 0 = 没带，口径同 SubmissionRecord.device_id）
    #[serde(default)]
    pub device_id: i64,
    /// 扫码所用令牌
    pub qr_token: String,
    /// 归属日期
    pub biz_date: String,
    /// 班次键
    pub shift_key: String,
    /// 原因（本班未开机 / 停机维修 / 操作者请假无人替 / 其他：说明）
    pub reason: String,
    /// 申报人（自报姓名）
    pub declarer: String,
    /// 采集端收妥时刻
    pub declared_at: String,
}

/// 补充上报的一项（只能报「发现了异常」）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SupplementItem {
    /// 点检项编号
    pub item_id: i64,
    /// 点检项名称
    pub item_name: String,
    /// 异常说明
    pub note: String,
    /// 故障照 0–3 张
    pub fault_photos: Vec<PhotoBlob>,
}

/// 追加异常补充上报（外→内，#9 第 2 条：没有本班修改凭证的手机只能报异常，不能覆盖原记录、不能改成正常）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SupplementRecord {
    /// 设备编号
    pub device_code: String,
    /// 设备档案主键（缺省 0 = 没带，口径同 SubmissionRecord.device_id）
    #[serde(default)]
    pub device_id: i64,
    /// 扫码所用令牌
    pub qr_token: String,
    /// 归属日期
    pub biz_date: String,
    /// 班次键
    pub shift_key: String,
    /// 上报人（自报姓名）
    pub signer: String,
    /// 采集端收妥时刻
    pub received_at: String,
    /// 实际发现时间（选填）
    pub discovered_at: String,
    /// 报的异常项（至少一项）
    pub items: Vec<SupplementItem>,
}

/// 下班前补填的工时（外→内，工单 #68）：本班已交过点检表，只补「运行时间」「维修时间」两项。
/// 不改点检记录本身，也不影响按时/逾期；同一班补几次就有几条，主系统按收妥时刻后填的为准，前面的留痕。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HoursRecord {
    /// 设备编号
    pub device_code: String,
    /// 设备档案主键（缺省 0 = 没带，口径同 SubmissionRecord.device_id）
    #[serde(default)]
    pub device_id: i64,
    /// 扫码所用令牌
    pub qr_token: String,
    /// 归属日期
    pub biz_date: String,
    /// 班次键
    pub shift_key: String,
    /// 运行时间（小时）；None = 这次没填这一项，之前填的不动
    pub run_hours: Option<f64>,
    /// 维修时间（小时）；None 同上
    pub repair_hours: Option<f64>,
    /// 填写人（自报姓名）
    pub signer: String,
    /// 采集端收妥时刻
    pub received_at: String,
}

/// batch 包里的一条记录：种类 + 全局唯一编号 + 内容。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Record {
    /// 点检提交
    Submission {
        /// 记录编号（采集端收下时生成，跟着记录走完全程，主系统按它强幂等去重，#8 第 3 条）
        submission_uuid: String,
        /// 内容
        data: SubmissionRecord,
    },
    /// 免检申报
    Exception {
        /// 记录编号
        submission_uuid: String,
        /// 内容
        data: ExceptionRecord,
    },
    /// 异常补充上报
    Supplement {
        /// 记录编号
        submission_uuid: String,
        /// 内容
        data: SupplementRecord,
    },
    /// 下班前补填工时（工单 #68）。老主系统不认识这一种，所以采集端只在配置包带了 `shift_work_hours` 时才开放补填
    Hours {
        /// 记录编号
        submission_uuid: String,
        /// 内容
        data: HoursRecord,
    },
}

impl Record {
    /// 记录编号。
    pub fn uuid(&self) -> &str {
        match self {
            Record::Submission { submission_uuid, .. }
            | Record::Exception { submission_uuid, .. }
            | Record::Supplement { submission_uuid, .. }
            | Record::Hours { submission_uuid, .. } => submission_uuid,
        }
    }

    /// 记录种类中文名。
    pub fn kind_name(&self) -> &'static str {
        match self {
            Record::Submission { .. } => "点检提交",
            Record::Exception { .. } => "免检申报",
            Record::Supplement { .. } => "异常补充上报",
            Record::Hours { .. } => "补填工时",
        }
    }
}

/// batch 包的 payload。records 先按原始 JSON 收下，主系统逐条解析——一条不合约定只拒这一条，同包其他照常入账（#8 第 3 条）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchPayload {
    /// 记录（每个元素应能解析为 `Record`）
    pub records: Vec<serde_json::Value>,
}

/// 心跳包 payload（#8 第 4 条）：没有点检数据也定时发，主系统据此判断摆渡链路是否中断。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HeartbeatPayload {
    /// 采集端发出时刻
    pub sent_at: String,
    /// 水位线：此刻之前采集端收妥的记录都已封进更早（或本次之前）的包里送出
    pub watermark: String,
    /// 尚未封包的记录条数
    pub unpacked_records: i64,
    /// 采集端自检结果（工单 #65）。老采集端不带；老主系统不认识这个字段，照样能收，所以两端谁先升级都行
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<CollectorHealth>,
}

/// 采集端自检：心跳只能说明后台进程活着，网页挂了、配置没更新、磁盘快满，内网看不出来，随心跳带进来（工单 #65）。不含任何点检数据。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CollectorHealth {
    /// 网页打不开的原因；空串 = 正常；None = 没有检查（关掉了自检，或刚启动还没查过）
    #[serde(default)]
    pub web_problem: Option<String>,
    /// 现行配置包的生成时刻（主系统时钟）；还没收到过配置为 None
    #[serde(default)]
    pub config_generated_at: Option<String>,
    /// 打包失败、等人处理的任务数
    #[serde(default)]
    pub failed_tasks: i64,
    /// 数据目录所在磁盘剩余百分比；取不到为 None
    #[serde(default)]
    pub disk_free_percent: Option<i64>,
}

/// 配置包：点检项（白名单②）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ConfigItem {
    /// 点检项编号
    pub id: i64,
    /// 序号
    pub seq: i64,
    /// 部位（采集页按部位分组）
    pub part: String,
    /// 名称
    pub name: String,
    /// 点检标准
    pub standard: String,
    /// 点检方法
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
    /// 必填
    pub required: bool,
    /// 关键安全项（一键「本组全部正常」不覆盖）
    pub safety_critical: bool,
}

/// 配置包：模板（白名单②，现行版本）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ConfigTemplate {
    /// 模板编号
    pub id: i64,
    /// 模板名
    pub name: String,
    /// 现行版本号
    pub version: i64,
    /// 点检项
    pub items: Vec<ConfigItem>,
}

/// 配置包：最近班次收到情况（白名单④，不含填写内容与签名）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ConfigRecentShift {
    /// 归属日期
    pub biz_date: String,
    /// 班次键
    pub shift_key: String,
    /// 「已收到第 N 版，HH:MM」/「主系统尚未收到」
    pub received_text: String,
    /// 待更正提示（可空）
    pub hint: String,
}

/// 配置包：未关闭异常项（白名单⑤）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ConfigOpenItem {
    /// 点检项编号
    pub item_id: i64,
    /// 点检项名称
    pub item_name: String,
    /// 开始时刻
    pub opened_at: String,
}

/// 配置包：设备（白名单①③④⑤）。
///
/// #53：现行二维码令牌只下发摘要 `qr_token_hash`（与作废令牌同一个 [`crate::ferry_package::qr_token_digest`]），
/// 配置包里不再出现任何令牌明文；采集端扫码时把网址里的令牌算摘要再查设备。
/// 升级兼容（#35 口径「先升采集端、再升主系统」）：新采集端收到旧主系统发来的老包（设备上带明文 `qr_token`），
/// 解析时当场算成摘要、明文不进结构体；老采集端不会收到新包。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(try_from = "ConfigDeviceWire")]
pub struct ConfigDevice {
    /// 档案主键
    pub device_id: i64,
    /// 编号
    pub code: String,
    /// 名称
    pub name: String,
    /// 事业部
    pub division: String,
    /// 班组
    pub team: String,
    /// 绑定模板（未绑为 None：扫码只给明确提示，不出空表）
    pub template_id: Option<i64>,
    /// 现行二维码令牌的摘要（SHA-256 十六进制，#53：不下发明文）
    pub qr_token_hash: String,
    /// 应检班次中文
    pub shift_plan_names: String,
    /// 当前状态（在用/闲置/封存/停运）
    pub status: String,
    /// 状态起始日
    pub status_since: String,
    /// 状态止期（空 = 长期）
    pub status_until: String,
    /// 最近 1–2 个班次的收到情况
    pub recent_shifts: Vec<ConfigRecentShift>,
    /// 未关闭异常项
    pub open_abnormal_items: Vec<ConfigOpenItem>,
}

/// 配置包设备的线上形态（只用于解析）：新包带 `qr_token_hash`，#53 之前的老包带明文 `qr_token`。
#[derive(Deserialize)]
struct ConfigDeviceWire {
    device_id: i64,
    code: String,
    name: String,
    division: String,
    team: String,
    template_id: Option<i64>,
    #[serde(default)]
    qr_token_hash: Option<String>,
    /// 老包的明文令牌：解析时当场算摘要后丢弃，不进 [`ConfigDevice`]
    #[serde(default)]
    qr_token: Option<String>,
    shift_plan_names: String,
    status: String,
    status_since: String,
    status_until: String,
    recent_shifts: Vec<ConfigRecentShift>,
    open_abnormal_items: Vec<ConfigOpenItem>,
}

/// 令牌摘要的形态：64 位小写十六进制（SHA-256）。
pub fn is_token_digest(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl TryFrom<ConfigDeviceWire> for ConfigDevice {
    type Error = String;

    fn try_from(wire: ConfigDeviceWire) -> Result<Self, Self::Error> {
        let qr_token_hash = match (wire.qr_token_hash, wire.qr_token) {
            (Some(hash), _) if is_token_digest(&hash) => hash,
            (Some(_), _) => return Err(format!("设备 {} 的令牌摘要不是 64 位小写十六进制", wire.code)),
            (None, Some(token)) if !token.is_empty() => crate::ferry_package::qr_token_digest(&token),
            (None, _) => return Err(format!("设备 {} 缺少令牌摘要", wire.code)),
        };
        Ok(ConfigDevice {
            device_id: wire.device_id,
            code: wire.code,
            name: wire.name,
            division: wire.division,
            team: wire.team,
            template_id: wire.template_id,
            qr_token_hash,
            shift_plan_names: wire.shift_plan_names,
            status: wire.status,
            status_since: wire.status_since,
            status_until: wire.status_until,
            recent_shifts: wire.recent_shifts,
            open_abnormal_items: wire.open_abnormal_items,
        })
    }
}

/// 配置包 JSON 里是否还带着令牌明文（#53 之前的老包：设备上有 `qr_token` 键）。
/// 采集端据此决定这份包应用后不留档（归档里不许留令牌明文）。
pub fn config_has_plain_tokens(value: &serde_json::Value) -> bool {
    value
        .get("devices")
        .and_then(|v| v.as_array())
        .is_some_and(|devices| devices.iter().any(|d| d.get("qr_token").is_some()))
}

/// 配置包：已作废令牌（白名单①，只给摘要不外发旧令牌明文）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ConfigRevokedToken {
    /// 令牌摘要（`qr_token_digest`）
    pub token_hash: String,
    /// 设备编号（标签上本就印着）
    pub device_code: String,
    /// 设备名称
    pub device_name: String,
    /// reissued 作废重发 / retired 设备停用
    pub kind: String,
    /// 作废时刻
    pub revoked_at: String,
}

/// 配置包：某事业部的故障快捷标签（白名单⑥，#21 第 1 件）。
/// 有这一条 = 该事业部的设备员已在管理端维护过，采集端以此为准（清单可以是空的：表示本事业部不用快捷标签）；
/// 没有这一条 = 从未维护，采集端沿用环境变量 COLLECTOR_FAULT_TAGS 的初始默认值。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ConfigFaultTags {
    /// 事业部（与设备档案的事业部同名）
    pub division: String,
    /// 标签，按设备员排好的顺序
    pub tags: Vec<String>,
}

/// 配置包 payload（内→外）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ConfigPayload {
    /// 生成时刻：采集端只收比本地更新的
    pub generated_at: String,
    /// 模板
    pub templates: Vec<ConfigTemplate>,
    /// 设备（已停用的不下发）
    pub devices: Vec<ConfigDevice>,
    /// 已作废令牌
    pub revoked_tokens: Vec<ConfigRevokedToken>,
    /// 故障快捷标签（白名单⑥，#21 第 1 件）：只列管理端维护过的事业部。
    /// 老版本主系统发的包里没有这个键，按空清单处理（各事业部都沿用采集端初始默认值）。
    #[serde(default)]
    pub fault_tags: Vec<ConfigFaultTags>,
    /// 「异常补充上报」模块开关（白名单⑦，#21 第 2 件，项目方 2026-12-12 定：默认关、需要时再开；#35 起按事业部各管各的）。
    /// 老版本主系统发的包里没有这个键，按全部关处理；#35 之前的包是单个布尔，按「全部事业部同值」解析。
    #[serde(default)]
    pub abnormal_report_enabled: ConfigAbnormalReport,
    /// 每班工作时间（白名单⑧，工单 #68）：带了这个键 = 主系统收得下「补填工时」，采集端据此开放补填入口，并在填多了时当场提示。
    /// 老版本主系统发的包里没有，采集端就不开放——免得补填的数据送进去被老主系统拒收。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shift_work_hours: Option<ShiftWorkHours>,
}

/// 配置包：某事业部的「异常补充上报」开关（白名单⑦，#35）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ConfigDivisionSwitch {
    /// 事业部（与设备档案的事业部同名）
    pub division: String,
    /// 是否打开
    pub enabled: bool,
}

/// 配置包里的「异常补充上报」开关（白名单⑦）。JSON 里同一个键 `abnormal_report_enabled` 有两种写法：
///   - `true` / `false`：#35 之前的全厂一个开关，按「全部事业部同值」解析（老配置包兼容）；
///   - `[{"division": …, "enabled": …}, …]`：#35 起按事业部各一个；表里没有的事业部 = 关（新事业部默认关）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum ConfigAbnormalReport {
    /// 老包：全厂一个开关
    Whole(bool),
    /// #35 起：按事业部
    ByDivision(Vec<ConfigDivisionSwitch>),
}

impl Default for ConfigAbnormalReport {
    /// 没有这个键（#21 之前的包）= 全部关。
    fn default() -> Self {
        ConfigAbnormalReport::Whole(false)
    }
}

impl ConfigAbnormalReport {
    /// 某事业部的设备能不能用补充上报。
    pub fn enabled_for(&self, division: &str) -> bool {
        match self {
            ConfigAbnormalReport::Whole(enabled) => *enabled,
            ConfigAbnormalReport::ByDivision(list) => list.iter().any(|s| s.division == division && s.enabled),
        }
    }

    /// 有没有任何一个事业部打开着。
    pub fn any_enabled(&self) -> bool {
        match self {
            ConfigAbnormalReport::Whole(enabled) => *enabled,
            ConfigAbnormalReport::ByDivision(list) => list.iter().any(|s| s.enabled),
        }
    }
}

/// 配置包逐层允许出现的字段（封包前的第二道自检用）：（层级名, 字段清单）。
pub const CONFIG_FIELD_WHITELIST: &[(&str, &[&str])] = &[
    ("顶层", &["generated_at", "templates", "devices", "revoked_tokens", "fault_tags", "abnormal_report_enabled", "shift_work_hours"]),
    ("每班工作时间", &["early", "mid", "night"]),
    ("模板", &["id", "name", "version", "items"]),
    (
        "点检项",
        &[
            "id", "seq", "part", "name", "standard", "method", "fill_kind", "range_low", "range_high", "low_inclusive",
            "high_inclusive", "range_unit", "required", "safety_critical",
        ],
    ),
    (
        "设备",
        &[
            "device_id", "code", "name", "division", "team", "template_id", "qr_token_hash", "shift_plan_names", "status",
            "status_since", "status_until", "recent_shifts", "open_abnormal_items",
        ],
    ),
    ("最近班次", &["biz_date", "shift_key", "received_text", "hint"]),
    ("未关闭异常", &["item_id", "item_name", "opened_at"]),
    ("作废令牌", &["token_hash", "device_code", "device_name", "kind", "revoked_at"]),
    ("快捷标签", &["division", "tags"]),
    ("补报开关", &["division", "enabled"]),
];

/// 按白名单逐字段核对配置包 JSON；多出任何字段返回 Err（是程序错误，拒绝发出）。
pub fn check_config_whitelist(value: &serde_json::Value) -> Result<(), String> {
    fn allowed(level: &str) -> &'static [&'static str] {
        CONFIG_FIELD_WHITELIST.iter().find(|(name, _)| *name == level).map(|(_, f)| *f).unwrap_or(&[])
    }
    fn check(value: &serde_json::Value, level: &str) -> Result<(), String> {
        let Some(object) = value.as_object() else { return Err(format!("{level}不是对象")) };
        for key in object.keys() {
            if !allowed(level).contains(&key.as_str()) {
                return Err(format!("配置包{level}出现白名单外字段「{key}」，拒绝发出"));
            }
        }
        Ok(())
    }
    let each = |value: &serde_json::Value, key: &str, level: &str| -> Result<(), String> {
        for entry in value.get(key).and_then(|v| v.as_array()).into_iter().flatten() {
            check(entry, level)?;
        }
        Ok(())
    };
    check(value, "顶层")?;
    each(value, "templates", "模板")?;
    for template in value.get("templates").and_then(|v| v.as_array()).into_iter().flatten() {
        each(template, "items", "点检项")?;
    }
    each(value, "devices", "设备")?;
    for device in value.get("devices").and_then(|v| v.as_array()).into_iter().flatten() {
        each(device, "recent_shifts", "最近班次")?;
        each(device, "open_abnormal_items", "未关闭异常")?;
    }
    each(value, "revoked_tokens", "作废令牌")?;
    each(value, "fault_tags", "快捷标签")?;
    if let Some(hours) = value.get("shift_work_hours").filter(|v| !v.is_null()) {
        check(hours, "每班工作时间")?;
    }
    // ⑦ 补充上报开关：老写法是单个布尔；#35 起是按事业部的数组，逐条核字段。别的类型一律拒绝。
    match value.get("abnormal_report_enabled") {
        None | Some(serde_json::Value::Bool(_)) => Ok(()),
        Some(serde_json::Value::Array(_)) => each(value, "abnormal_report_enabled", "补报开关"),
        Some(_) => Err("配置包「abnormal_report_enabled」既不是开关也不是按事业部的开关表，拒绝发出".into()),
    }
}

// ------------------------------------------------------------------ 上传耗时样本（外→内，#20 三期「上传耗时可测化」，#17 余项）

/// 心跳包 payload 里捎带上传耗时样本的键（可选）：没有这个键的心跳包（老版本采集端）照常按心跳处理。
pub const HEARTBEAT_UPLOAD_TIMINGS_KEY: &str = "upload_timings";

/// 一次提交请求的请求体接收样本：只有计时与体积，不含令牌、设备、签名等任何个人信息或业务内容。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct UploadTimingSample {
    /// 采集端样本编号（采集端生成的 UUID，主系统按它幂等入库）
    pub sample_id: String,
    /// 请求种类：submit 点检提交（含铭牌照/故障照）/ supplement 异常补充上报
    pub kind: String,
    /// 开始读请求体的时刻（UTC，RFC 3339）
    pub started_at: String,
    /// 请求体接收时长：开始读请求体到读完（毫秒）
    pub receive_ms: i64,
    /// 请求体字节数
    pub body_bytes: i64,
    /// 本次接收期间同时在接收请求体的请求数峰值（含自身，采集端进程内计数）
    pub concurrent: i64,
    /// 收妥结果（见 `UPLOAD_OUTCOMES`）
    pub outcome: String,
}

/// 上传耗时样本允许出现的字段（主系统导入时逐条比对，多出字段的样本整条拒收）。
pub const UPLOAD_TIMING_FIELDS: &[&str] = &["sample_id", "kind", "started_at", "receive_ms", "body_bytes", "concurrent", "outcome"];

/// 上传耗时样本的请求种类。
pub const UPLOAD_KINDS: &[&str] = &["submit", "supplement"];

/// 上传耗时样本的收妥结果：received 已收妥 / returned 内容有问题退回本页 / too_large 超过上传上限 /
/// broken 传输不完整 / rate_limited 超每小时限额 / refused 二维码无效或作废 / failed 服务器没存住。
pub const UPLOAD_OUTCOMES: &[&str] = &["received", "returned", "too_large", "broken", "rate_limited", "refused", "failed"];

/// 按白名单核对一条上传耗时样本 JSON；多出任何字段返回 Err（说明是哪个字段）。
pub fn check_upload_timing_whitelist(value: &serde_json::Value) -> Result<(), String> {
    let Some(object) = value.as_object() else { return Err("上传耗时样本不是对象".into()) };
    match object.keys().find(|key| !UPLOAD_TIMING_FIELDS.contains(&key.as_str())) {
        Some(key) => Err(format!("上传耗时样本出现白名单外字段「{key}」")),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn 上传耗时样本白名单拦下多余字段() {
        let ok = json!({"sample_id": "a", "kind": "submit", "started_at": "x", "receive_ms": 1, "body_bytes": 2, "concurrent": 1, "outcome": "received"});
        assert!(check_upload_timing_whitelist(&ok).is_ok());
        let mut bad = ok.clone();
        bad["qr_token"] = json!("t");
        assert!(check_upload_timing_whitelist(&bad).unwrap_err().contains("qr_token"));
        assert!(check_upload_timing_whitelist(&json!([1])).is_err());
    }

    #[test]
    fn 记录按种类标签往返() {
        let record = Record::Exception {
            submission_uuid: "abc12345".into(),
            data: ExceptionRecord {
                device_code: "D1".into(),
                device_id: 1,
                qr_token: "t".into(),
                biz_date: "2026-12-21".into(),
                shift_key: "early".into(),
                reason: "本班未开机".into(),
                declarer: "张三".into(),
                declared_at: "2026-12-21T09:00:00+08:00".into(),
            },
        };
        let value = serde_json::to_value(&record).expect("序列化");
        assert_eq!(value["kind"], "exception");
        assert_eq!(serde_json::from_value::<Record>(value).expect("反序列化"), record);
    }

    #[test]
    fn 白名单自检拦下多余字段() {
        let ok = json!({"generated_at": "x", "templates": [], "devices": [{"device_id": 1, "code": "a", "recent_shifts": [], "open_abnormal_items": []}], "revoked_tokens": []});
        assert!(check_config_whitelist(&ok).is_ok());
        let bad = json!({"generated_at": "x", "templates": [], "devices": [{"device_id": 1, "signer": "张三"}], "revoked_tokens": []});
        assert!(check_config_whitelist(&bad).unwrap_err().contains("signer"));
    }

    #[test]
    fn 白名单_21_快捷标签与模块开关放行_标签条目多字段拦下() {
        let ok = json!({"generated_at": "x", "templates": [], "devices": [], "revoked_tokens": [],
                        "fault_tags": [{"division": "甲", "tags": ["漏油"]}], "abnormal_report_enabled": false});
        assert!(check_config_whitelist(&ok).is_ok());
        let mut bad = ok.clone();
        bad["fault_tags"][0]["updated_by"] = json!("设备员");
        assert!(check_config_whitelist(&bad).unwrap_err().contains("updated_by"));
    }

    #[test]
    fn 老版本配置包没有_21_两个键_按空清单与开关关解析() {
        let old = json!({"generated_at": "x", "templates": [], "devices": [], "revoked_tokens": []});
        let payload: ConfigPayload = serde_json::from_value(old).expect("老包照样能解析");
        assert!(payload.fault_tags.is_empty());
        assert!(!payload.abnormal_report_enabled.any_enabled(), "没有开关键 = 默认关");
    }

    #[test]
    fn 补报开关_35_老包单个布尔按全部事业部同值_新包按事业部_白名单核字段() {
        let old = json!({"generated_at": "x", "templates": [], "devices": [], "revoked_tokens": [], "abnormal_report_enabled": true});
        let payload: ConfigPayload = serde_json::from_value(old).expect("老包照样能解析");
        assert!(payload.abnormal_report_enabled.enabled_for("甲") && payload.abnormal_report_enabled.enabled_for("任意事业部"));
        let new = json!({"generated_at": "x", "templates": [], "devices": [], "revoked_tokens": [],
                         "abnormal_report_enabled": [{"division": "甲", "enabled": true}, {"division": "乙", "enabled": false}]});
        assert!(check_config_whitelist(&new).is_ok());
        let payload: ConfigPayload = serde_json::from_value(new.clone()).expect("新包");
        let switches = &payload.abnormal_report_enabled;
        assert!(switches.enabled_for("甲") && !switches.enabled_for("乙") && !switches.enabled_for("丙"), "表里没有的事业部 = 关");
        assert_eq!(serde_json::to_value(&payload).expect("序列化")["abnormal_report_enabled"], new["abnormal_report_enabled"], "往返不变");
        let mut bad = new.clone();
        bad["abnormal_report_enabled"][0]["updated_by"] = json!("设备员");
        assert!(check_config_whitelist(&bad).unwrap_err().contains("updated_by"));
        bad["abnormal_report_enabled"] = json!({"甲": true});
        assert!(check_config_whitelist(&bad).is_err());
    }

    fn device_json() -> serde_json::Value {
        json!({"device_id": 1, "code": "D1", "name": "车床", "division": "甲", "team": "", "template_id": null,
               "shift_plan_names": "早", "status": "在用", "status_since": "", "status_until": "",
               "recent_shifts": [], "open_abnormal_items": []})
    }

    #[test]
    fn t53_新包设备只带令牌摘要_白名单拦明文() {
        let hash = crate::ferry_package::qr_token_digest("tok-abc");
        let mut device = device_json();
        device["qr_token_hash"] = json!(hash);
        let parsed: ConfigDevice = serde_json::from_value(device.clone()).expect("新包设备");
        assert_eq!(parsed.qr_token_hash, hash);
        let back = serde_json::to_value(&parsed).expect("序列化");
        assert!(back.get("qr_token").is_none() && back["qr_token_hash"] == json!(hash), "新包序列化不出明文键");
        let payload = json!({"generated_at": "x", "templates": [], "devices": [back], "revoked_tokens": []});
        assert!(check_config_whitelist(&payload).is_ok());
        assert!(!config_has_plain_tokens(&payload));
        let mut bad = payload.clone();
        bad["devices"][0]["qr_token"] = json!("tok-abc");
        assert!(check_config_whitelist(&bad).unwrap_err().contains("qr_token"), "明文键在白名单外，主系统拒绝发出");
        assert!(config_has_plain_tokens(&bad));
    }

    #[test]
    fn t53_老包明文令牌解析时当场转摘要_格式不对的摘要与缺令牌拒收() {
        let mut old = device_json();
        old["qr_token"] = json!("tok-abc");
        let parsed: ConfigDevice = serde_json::from_value(old).expect("老包设备照样能解析");
        assert_eq!(parsed.qr_token_hash, crate::ferry_package::qr_token_digest("tok-abc"));
        let mut bad = device_json();
        bad["qr_token_hash"] = json!("tok-abc");
        assert!(serde_json::from_value::<ConfigDevice>(bad).is_err(), "摘要栏里放明文 = 格式不对，拒收");
        assert!(serde_json::from_value::<ConfigDevice>(device_json()).is_err(), "两个键都没有，拒收");
        assert!(is_token_digest(&crate::ferry_package::qr_token_digest("x")));
        assert!(!is_token_digest(&"A".repeat(64)));
    }

    #[test]
    fn 照片_base64_往返() {
        let blob = PhotoBlob::from_bytes(b"\xFF\xD8\xFFabc");
        assert_eq!(blob.bytes().expect("还原"), b"\xFF\xD8\xFFabc");
        assert!(PhotoBlob { data_b64: "!!".into() }.bytes().is_none());
    }
}
