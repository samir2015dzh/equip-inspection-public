//! 采集端配置包下发（主系统 → 采集端，内 → 外方向）。
//!
//! 在双端架构里的位置：采集端不维护任何主数据，它需要的模板、设备、二维码令牌全部由主系统打成配置包，
//! 经摆渡送到采集端配置收件箱，采集端整体替换本地副本（按 generated_at 只收更新的）。
//!
//! #8 第 1 条反向同步数据最小化白名单：只下发五类（见 ei_core::contract 文件头），#21 起加两项采集端设置
//! （⑥ 故障快捷标签、⑦ 「异常补充上报」模块开关，见 collector_settings）；封包前按白名单逐字段自检，多一个字段都不发。已停用（报废）的设备不下发，旧二维码在采集端随即失效；已作废令牌只给摘要（#6）。
//! ③④⑤ 会随导入变化：后台定时线程比对内容摘要，有变化才重发（`publish_if_changed`）。

use crate::MainConfig;
use crate::devices::Device;
use crate::templates_store::ItemDef;
use chrono::{Duration, NaiveDate};
use ei_core::calendar::{FactoryTime, Shift, moment_text, neighbor_shift, parse_moment, shift_of, shift_plan_names};
use ei_core::contract::{
    ConfigDevice, ConfigItem, ConfigOpenItem, ConfigPayload, ConfigRecentShift, ConfigTemplate, check_config_whitelist,
};
use ei_core::ferry_package::{Kind, build_package};
use sha2::{Digest, Sha256};

/// 已作废令牌在清单里保留的天数（#8 第 1 条「按保留天数裁剪」）：超过的旧标签扫码只提示「二维码无效」。默认一年。
pub fn revoked_token_keep_days() -> i64 {
    std::env::var("REVOKED_TOKEN_KEEP_DAYS").ok().and_then(|v| v.parse().ok()).unwrap_or(365)
}

/// 发配置任务种类（页面改了设备/模板后登记，导入车道执行）。
pub const TASK_PUBLISH_CONFIG: &str = "publish_config";

// ------------------------------------------------------------------ 拼装配置包的纯函数

/// ① 一个模板现行版本的下发形态。
fn config_template(id: i64, name: String, version: i64, items: Vec<ItemDef>) -> ConfigTemplate {
    ConfigTemplate {
        id,
        name,
        version,
        items: items
            .into_iter()
            .map(|item| ConfigItem {
                id: item.id,
                seq: item.seq,
                part: item.part,
                name: item.name,
                standard: item.standard,
                method: item.method,
                fill_kind: item.fill_kind.key().to_string(),
                range_low: item.range.as_ref().and_then(|r| r.low),
                range_high: item.range.as_ref().and_then(|r| r.high),
                low_inclusive: item.range.as_ref().is_none_or(|r| r.low_inclusive),
                high_inclusive: item.range.as_ref().is_none_or(|r| r.high_inclusive),
                range_unit: item.range.as_ref().map(|r| r.unit.clone()).unwrap_or_default(),
                required: item.required,
                safety_critical: item.safety_critical,
            })
            .collect(),
    }
}

/// ④ 要报「主系统已收到」的两个班次：上一班、本班（按此刻所在班次）。
fn recent_shift_slots(now: &FactoryTime) -> [(NaiveDate, Shift); 2] {
    let (current_day, current_shift) = shift_of(now);
    [neighbor_shift(current_day, current_shift, -1), (current_day, current_shift)]
}

/// ④ 一个班次的收件情况：row = 该班当前版的（版本号, 收到时刻），没有为 None。
fn recent_shift(day: NaiveDate, shift: Shift, row: Option<(i64, String)>) -> ConfigRecentShift {
    let received_text = match row {
        Some((version, at)) => {
            format!("主系统已收到第 {version} 版（{}）", parse_moment(&at).map(|t| t.format("%H:%M").to_string()).unwrap_or_default())
        }
        None => "主系统尚未收到".to_string(),
    };
    ConfigRecentShift { biz_date: day.to_string(), shift_key: shift.key().into(), received_text, hint: String::new() }
}

/// ② 一台在用设备的下发形态。status_period = 当前未收口的状态区间（状态、起始日、止期），没有按在用。
fn config_device(
    device: Device,
    status_period: Option<(String, String, String)>,
    shift_plan: &str,
    recent_shifts: Vec<ConfigRecentShift>,
    open_abnormal_items: Vec<ConfigOpenItem>,
) -> ConfigDevice {
    let (status, since, until) = status_period.unwrap_or_else(|| (crate::devices::STATUS_IN_USE.to_string(), String::new(), String::new()));
    ConfigDevice {
        device_id: device.id,
        code: device.code,
        name: device.name,
        division: device.division,
        team: device.team,
        template_id: device.template_id,
        // #53：外网只拿摘要，令牌明文不出内网（采集端扫码时把网址里的令牌算摘要再查）
        qr_token_hash: ei_core::ferry_package::qr_token_digest(&device.qr_token),
        shift_plan_names: shift_plan_names(shift_plan),
        status,
        status_since: since,
        status_until: until,
        recent_shifts,
        open_abnormal_items,
    }
}

/// ③ 已作废令牌清单的起点：作废时刻早于它的不再下发。
fn revoked_cutoff(now: &FactoryTime) -> String {
    moment_text(&(*now - Duration::days(revoked_token_keep_days())))
}

/// 内容摘要（不含生成时刻），比对有没有变化用。
fn content_hash(payload: &ConfigPayload) -> anyhow::Result<String> {
    let mut value = serde_json::to_value(payload)?;
    value["generated_at"] = serde_json::Value::Null;
    Ok(hex::encode(Sha256::digest(value.to_string().as_bytes())))
}

/// 封包：按白名单逐字段自检（多一个字段都不发），再加密打成摆渡包。返回（文件名, 包内容）。
fn seal(config: &MainConfig, payload: &ConfigPayload) -> anyhow::Result<(String, Vec<u8>)> {
    let value = serde_json::to_value(payload)?;
    check_config_whitelist(&value).map_err(|e| anyhow::anyhow!(e))?;
    let (_, filename, data) = build_package(Kind::Config, &value, &config.passphrase, chrono::Utc::now());
    Ok((filename, data))
}

/// PostgreSQL 版（#42）：拼装、摘要、封包都用上面的同一份纯函数，只换读库写法；
/// 发布时文件写在事务外，「上次发布的摘要」在事务里按条件写入，两个执行者同时发布同一版只发一次。
pub mod pg;
