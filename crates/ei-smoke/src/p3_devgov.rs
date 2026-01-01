//! 冒烟「⑫ 批量免检与批量申报、批量设班次与班组、名单导出」段（#20 三期 devgov 块）。
//!
//! 在双端架构里的位置：从外部用 HTTP 驱动主系统管理端（与真人操作同一条路），本地（--local）与 compose 两种模式都能跑：
//! 只用页面与下载，不依赖本地专属的东西。对冒烟设备所在事业部做一次批量免检（选冒烟记录归属日之后第 3–4 天的班次，
//! 保证是未来班次）→ 免检清单可见批次 → 按批次整批提前终止（撤销全部，不给后续各段留下免检）；再验名单导出可下载。
//! 导出审计是否落表由单元测试（tests_devgov）查 export_audit 表，「操作留痕」页另有一段验。
//! 断言写法同 main.rs：每条前注释标出对应的 #20 验收点（Python 冒烟没有这一段）。

use super::{AUTHELIA_DEMO_PASSWORD, Browser, Run, SMOKE_DIVISION, SmokeCtx, check, first_capture};
use anyhow::anyhow;
use chrono::{Duration, NaiveDate};
use reqwest::blocking::multipart;

/// 批量免检选冒烟记录归属日之后第几天起：避开当前班次与明天，确保一定是「尚未结束的班次」。
const FUTURE_OFFSET_DAYS: i64 = 3;
/// 与冒烟事业部不同的样例事业部（验设备员越权 404）。
const OTHER_DIVISION: &str = "重型装配事业部";

/// 批量免检申报表单（范围 = 事业部，起止 = first 晚班 ~ last 中班）。
fn batch_form(csrf: String, division: &str, first: NaiveDate, last: NaiveDate) -> multipart::Form {
    multipart::Form::new()
        .text("csrf_token", csrf)
        .text("scope_kind", "division")
        .text("scope_value", division.to_string())
        .text("first_date", first.to_string())
        .text("first_shift", "night")
        .text("last_date", last.to_string())
        .text("last_shift", "mid")
        .text("reason", "全厂性停工")
        .text("detail", "冒烟验证")
}

/// 本段入口。
pub(crate) fn run(run: &Run, admin: &Browser, ctx: &SmokeCtx) -> anyhow::Result<()> {
    let mut staff = run.admin_browser()?;
    check(staff.login("staff_jj", AUTHELIA_DEMO_PASSWORD)?, "事业部设备员 staff_jj 登录成功")?;
    let base = NaiveDate::parse_from_str(&ctx.biz_date, "%Y-%m-%d")?;
    let (first, last) = (base + Duration::days(FUTURE_OFFSET_DAYS), base + Duration::days(FUTURE_OFFSET_DAYS + 1));

    // #11 第 4 条：事业部设备员只能选本事业部范围，选别的事业部一律 404
    let (status, _, _) = staff.post_form("/exemption-batches", batch_form(staff.csrf("/exemption-batches")?, OTHER_DIVISION, first, last))?;
    check(status == 404, "设备员对别的事业部批量免检被拒（404）")?;

    // #11 第 4 条：按事业部 + 起止班次一键生成批量免检，当场提示批次号
    // #63：第一步只核对台数、不落库，页面给出确认口令「台数x班次数」；带着它再提交一次才生效
    let (status, body, _) = staff.post_form("/exemption-batches", batch_form(staff.csrf("/exemption-batches")?, SMOKE_DIVISION, first, last))?;
    let confirmed = first_capture(r#"name="confirmed" value="([^"]+)""#, &body);
    check(status == 200 && confirmed.is_some() && !body.contains("已生效"), "批量免检第一步只核对台数、不落库")?;
    let form = batch_form(staff.csrf("/exemption-batches")?, SMOKE_DIVISION, first, last).text("confirmed", confirmed.unwrap_or_default());
    let (status, body, _) = staff.post_form("/exemption-batches", form)?;
    let batch_id = first_capture(r"批量免检批次 (\d+) 已生效", &body);
    check(status == 200 && batch_id.is_some(), "对冒烟设备所在事业部批量免检（未来班次）成功，当场给出批次号")?;
    let batch_id = batch_id.ok_or_else(|| anyhow!("找不到批次号"))?;

    // #11 第 4 条：免检清单（/missing）显示批次号与批次概览，冒烟设备在批次里
    let (_, missing) = staff.get("/missing")?;
    check(
        missing.contains("批量免检批次") && missing.contains(&format!("批次 {batch_id}")) && missing.contains(&ctx.device_code),
        "免检清单可见该批次（批次号与冒烟设备）",
    )?;

    // #11 第 4 条：按批次整批提前终止（自起班次起，撤销全部），撤销留档
    let form = multipart::Form::new()
        .text("csrf_token", staff.csrf("/exemption-batches")?)
        .text("device_id", "")
        .text("from_date", first.to_string())
        .text("from_shift", "night")
        .text("note", "冒烟：产线提前复工");
    let (status, body, _) = staff.post_form(&format!("/exemption-batches/{batch_id}/terminate"), form)?;
    check(status == 200 && body.contains(&format!("已提前终止批次 {batch_id}（整批）")), "按批次提前终止成功（撤销留档可查）")?;

    // 业务规格「设备主数据单独维护：支持 Excel 导入/导出」：设备名单导出可下载（导出审计由单元测试查 export_audit）
    let (status, data) = admin.get_bytes("/devices.xlsx")?;
    check(status == 200 && data.starts_with(b"PK"), "设备名单 Excel 导出可下载")?;
    Ok(())
}
