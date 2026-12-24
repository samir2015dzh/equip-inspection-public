//! 采集端配置包下发（主系统 → 采集端，内 → 外方向）。
//!
//! 在双端架构里的位置：采集端不维护任何主数据，它需要的模板、设备、二维码令牌全部由主系统打成配置包，
//! 经摆渡送到采集端配置收件箱，采集端整体替换本地副本（按 generated_at 只收更新的）。
//!
//! #8 第 1 条反向同步数据最小化白名单：只下发五类（见 ei_core::contract 文件头），#21 起加两项采集端设置
//! （⑥ 故障快捷标签、⑦ 「异常补充上报」模块开关，见 collector_settings）；封包前按白名单逐字段自检，多一个字段都不发。已停用（报废）的设备不下发，旧二维码在采集端随即失效；已作废令牌只给摘要（#6）。
//! ③④⑤ 会随导入变化：后台定时线程比对内容摘要，有变化才重发（`publish_if_changed`）。

use crate::MainConfig;
use crate::devices::{Device, all_devices, current_status_period, shift_plan_on};
use crate::store::now_text;
use crate::templates_store::{ItemDef, current_items};
use chrono::{Duration, NaiveDate};
use ei_core::calendar::{FactoryTime, Shift, moment_text, neighbor_shift, parse_moment, shift_of, shift_plan_names};
use ei_core::contract::{
    ConfigDevice, ConfigItem, ConfigOpenItem, ConfigPayload, ConfigRecentShift, ConfigRevokedToken, ConfigTemplate, check_config_whitelist,
};
use ei_core::ferry_package::{Kind, build_package, write_atomically};
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};

/// 已作废令牌在清单里保留的天数（#8 第 1 条「按保留天数裁剪」）：超过的旧标签扫码只提示「二维码无效」。默认一年。
pub fn revoked_token_keep_days() -> i64 {
    std::env::var("REVOKED_TOKEN_KEEP_DAYS").ok().and_then(|v| v.parse().ok()).unwrap_or(365)
}

/// 发配置任务种类（页面改了设备/模板后登记，导入车道执行）。
pub const TASK_PUBLISH_CONFIG: &str = "publish_config";

/// 生成配置包内容（不含封包）。
pub fn build_config(connection: &Connection, now: &FactoryTime) -> anyhow::Result<ConfigPayload> {
    let today = now.date_naive();
    let mut templates = Vec::new();
    let mut statement = connection.prepare("SELECT id, name, current_version FROM templates WHERE current_version IS NOT NULL ORDER BY id")?;
    let rows: Vec<(i64, String, i64)> = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?.collect::<Result<_, _>>()?;
    for (id, name, version) in rows {
        let items = current_items(connection, id)?.unwrap_or_default();
        templates.push(config_template(id, name, version, items));
    }
    let mut devices = Vec::new();
    for device in all_devices(connection)?.into_iter().filter(|d| d.retired_at.is_none()) {
        let status_period = current_status_period(connection, device.id, today)?;
        // ④ 最近 1–2 个班次：只给「已收到第几版、几点」，不给填写内容、签名
        let mut recent_shifts = Vec::new();
        for (day, shift) in recent_shift_slots(now) {
            let row: Option<(i64, String)> = connection
                .query_row(
                    "SELECT version, received_at FROM submissions WHERE device_id=? AND biz_date=? AND shift_key=? AND record_state='current'",
                    params![device.id, day.to_string(), shift.key()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            recent_shifts.push(recent_shift(day, shift, row));
        }
        // ⑤ 未关闭异常项与开始时刻（持续时长由采集端按此刻现算）
        let mut statement = connection.prepare_cached(
            "SELECT item_id, item_name, opened_at FROM abnormal_events WHERE device_id=? AND state='open' AND void_state!='voided' ORDER BY opened_at",
        )?;
        let open_abnormal_items = statement
            .query_map([device.id], |row| Ok(ConfigOpenItem { item_id: row.get(0)?, item_name: row.get(1)?, opened_at: row.get(2)? }))?
            .collect::<Result<_, _>>()?;
        let shift_plan = shift_plan_on(connection, device.id, today)?;
        devices.push(config_device(device, status_period, &shift_plan, recent_shifts, open_abnormal_items));
    }
    let mut statement = connection.prepare(
        "SELECT h.token_hash, d.code, d.name, COALESCE(h.revoke_kind,'reissued'), h.revoked_at FROM qr_token_history h \
         JOIN devices d ON d.id=h.device_id WHERE h.revoked_at IS NOT NULL AND h.revoked_at>=? ORDER BY h.id",
    )?;
    let revoked_tokens = statement
        .query_map([revoked_cutoff(now)], |row| {
            Ok(ConfigRevokedToken { token_hash: row.get(0)?, device_code: row.get(1)?, device_name: row.get(2)?, kind: row.get(3)?, revoked_at: row.get(4)? })
        })?
        .collect::<Result<_, _>>()?;
    // ⑥⑦ 采集端设置（#21）：设备员维护的快捷标签、「异常补充上报」模块开关（默认关）
    let fault_tags = crate::collector_settings::all_fault_tags(connection)?;
    // SQLite 旧版仍是全厂一个开关（#35 按事业部只在 PostgreSQL 版），按老写法单个布尔下发
    let abnormal_report_enabled = ei_core::contract::ConfigAbnormalReport::Whole(crate::collector_settings::abnormal_report_enabled(connection)?);
    Ok(ConfigPayload { generated_at: moment_text(now), templates, devices, revoked_tokens, fault_tags, abnormal_report_enabled, shift_work_hours: None })
}

// ------------------------------------------------------------------ 拼装配置包的纯函数（SQLite 版与 PostgreSQL 版共用）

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

/// 有变化（或 force）才生成配置包放进内→外发件箱，返回是否发了。
pub fn publish_if_changed(config: &MainConfig, connection: &Connection, now: &FactoryTime, force: bool) -> anyhow::Result<bool> {
    let payload = build_config(connection, now)?;
    let hash = content_hash(&payload)?;
    let last: Option<String> =
        connection.query_row("SELECT content_hash FROM config_publications ORDER BY id DESC LIMIT 1", [], |row| row.get(0)).optional()?;
    if !force && last.as_deref() == Some(hash.as_str()) {
        return Ok(false);
    }
    let (filename, data) = seal(config, &payload)?;
    write_atomically(&config.config_outbox, &filename, &data)?;
    connection.execute("INSERT INTO config_publications(content_hash, filename, published_at) VALUES (?,?,?)", params![hash, filename, now_text()])?;
    Ok(true)
}

/// PostgreSQL 版（迁移集成分支 pg-migration，#42）：拼装、摘要、封包都用上面的同一份纯函数，只换读库写法；
/// 发布时文件写在事务外，「上次发布的摘要」在事务里按条件写入，两个执行者同时发布同一版只发一次。一次切换（#45/#47）前与 SQLite 版并存。
pub mod pg;
