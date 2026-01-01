//! 设备治理批量动作的管理端页面（主系统，内网；#20 三期「devgov」块）。
//!
//! 在双端架构里的位置：pages::route 先问本模块，返回 None 再走一二期路由。业务规则全在 crate::exemption_batches，
//! 这里只做「取数 → 交给模板」与「校验表单与范围 → 调业务函数 → 当场在动作所在页面顶部给结果」。
//!   - /exemption-batches：批量免检申报与提前终止、后台多台×多天×多班申报例外、事后补报（#11 第 4 条、#4 第 3 条）；
//!   - /devices/batch：批量设应检班次与批量归属班组（业务规格 第 9 条）；
//!   - /devices.xlsx：设备名单导出；/devices/import/{批次}/errors.xlsx：名单导入错误行下载（#11 第 1 条：先记导出审计再交文件）。
//! 授权：动作按权限表；事业部设备员越权（别的事业部、看不见的设备或批次）一律 404，不暴露存在与否。

use super::{Ctx, PageResult, Req, actor, bytes, query_json, scope, visible_devices, visible_divisions};
use crate::audit_trail::{EXPORT_DEVICE_LIST, EXPORT_IMPORT_ERRORS, record_export};
use crate::devices::{self, Device};
use crate::exemption_batches::{
    self as batches, BatchError, backfill_alert_threshold, EXCEPTION_REASONS, MAX_BATCH_DAYS, MAX_EXCEPTION_DAYS, SCOPE_ALL, SCOPE_CATEGORY,
    SCOPE_DEVICES, SCOPE_DIVISION, SCOPE_TEAM, SCOPE_TEMPLATE,
};
use crate::ledger::EXCEPTION_SOURCE_BACKFILL;
use chrono::Duration;
use ei_core::calendar::{SHIFTS_IN_ORDER, Shift, factory_now, inspection_month_of, parse_date, parse_shift_plan, shift_plan_names};
use rusqlite::types::Value as SqlValue;
use serde_json::{Value, json};
use std::collections::BTreeSet;

/// 本块页面模板（文件名, 内容）；由 web::AppState::new 统一注册。
pub(super) const TEMPLATES: &[(&str, &str)] = &[
    ("exemption_batches.html", include_str!("../../templates/exemption_batches.html")),
    ("devices_batch.html", include_str!("../../templates/devices_batch.html")),
];

/// 页面顶部提示（种类 ok/error/warn, 文字）。
type Flash = Option<(&'static str, String)>;

/// Excel 下载的内容类型。
const XLSX_MIME: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";
/// 「最近的事后补报」列表最多显示条数（同 Python 班次例外页的 LIMIT 300）。
const BACKFILL_LIST_LIMIT: i64 = 300;

/// 本块路由：不归本块返回 None。
pub(super) fn route(ctx: &Ctx<'_>, req: &Req, segments: &[&str], post: bool) -> Option<PageResult> {
    let id = |index: usize| segments.get(index).and_then(|s| s.parse::<i64>().ok());
    Some(match (post, segments) {
        (false, ["exemption-batches"]) => exemption_page(ctx, None),
        (true, ["exemption-batches"]) => batch_create(ctx, req),
        (true, ["exemption-batches", "declare"]) => declare_many(ctx, req),
        (true, ["exemption-batches", "backfill"]) => backfill(ctx, req),
        (true, ["exemption-batches", _, "terminate"]) => match id(1) {
            Some(batch_id) => batch_terminate(ctx, req, batch_id),
            None => Ok(ctx.not_found()),
        },
        (false, ["devices", "batch"]) => devices_batch_page(ctx, None),
        (true, ["devices", "batch-shift-plan"]) => batch_shift_plan(ctx, req),
        (true, ["devices", "batch-team"]) => batch_team(ctx, req),
        (false, ["devices.xlsx"]) => device_list_export(ctx),
        (false, ["devices", "import", _, "errors.xlsx"]) => match id(2) {
            Some(batch_id) => import_errors_export(ctx, batch_id),
            None => Ok(ctx.not_found()),
        },
        _ => return None,
    })
}

// ---------------------------------------------------------------------------------------------
// 小工具
// ---------------------------------------------------------------------------------------------

/// 班次选项（按时间先后：晚、早、中）。
fn shift_choices() -> Value {
    Value::Array(SHIFTS_IN_ORDER.iter().map(|s| json!({"key": s.key(), "name": s.name()})).collect())
}

/// 表单里的「日期 + 班次」（如 first_date / first_shift），不合法返回 None。
fn shift_from_form(req: &Req, prefix: &str) -> Option<(chrono::NaiveDate, Shift)> {
    Some((parse_date(&req.f(&format!("{prefix}_date")))?, Shift::from_key(&req.f(&format!("{prefix}_shift")))?))
}

/// 表单里勾选的班次（按时间先后）。
fn shifts_from_form(req: &Req, name: &str) -> Vec<Shift> {
    let chosen = req.f_all(name);
    SHIFTS_IN_ORDER.iter().copied().filter(|s| chosen.iter().any(|k| k == s.key())).collect()
}

/// 表单里勾选的设备编号。
fn ids_from_form(req: &Req) -> Vec<i64> {
    req.f_all("device_ids").iter().filter_map(|v| v.parse().ok()).collect()
}

/// 账号可见的班组（事业部, 班组），来自可见设备的班组归属。
fn visible_teams(visible: &[Device]) -> Vec<Value> {
    let pairs: BTreeSet<(String, String)> = visible.iter().filter(|d| !d.team.is_empty()).map(|d| (d.division.clone(), d.team.clone())).collect();
    pairs.into_iter().map(|(division, team)| json!({"division": division, "team": team})).collect()
}

/// 范围是否在账号权限内：事业部/班组看事业部，多选设备要求每台都可见；越权由调用方回 404。
fn scope_in_reach(ctx: &Ctx<'_>, kind: &str, value: &str, ids: &[i64], visible: &[Device]) -> bool {
    match kind {
        SCOPE_DIVISION => ctx.account.can_see_division(value),
        SCOPE_TEAM => ctx.account.can_see_division(value.split_once('|').map(|(division, _)| division).unwrap_or(value)),
        SCOPE_ALL | SCOPE_CATEGORY | SCOPE_TEMPLATE => true,
        _ => ids.iter().all(|id| visible.iter().any(|d| d.id == *id)),
    }
}

/// 业务拒绝 → 页面错误提示（前缀如「未申报：」）；库错误 → 转 500。
fn refused_or_raise(error: BatchError, prefix: &str) -> anyhow::Result<String> {
    match error {
        BatchError::Refused(text) => Ok(format!("{prefix}{text}")),
        BatchError::Database(error) => Err(error.into()),
    }
}

// ---------------------------------------------------------------------------------------------
// 批量免检、后台批量申报、事后补报（/exemption-batches）
// ---------------------------------------------------------------------------------------------

/// 批量免检与班次例外页：所有角色可看（看到的只是本账号范围），动作按 declare_shift_exceptions 权限。
fn exemption_page(ctx: &Ctx<'_>, flash: Flash) -> PageResult {
    let now = factory_now();
    let today = now.date_naive();
    let visible = visible_devices(ctx)?;
    let ids: Vec<i64> = visible.iter().map(|d| d.id).collect();
    let (by_device, by_group) = batches::backfill_statistics(&ctx.conn, &visible, today)?;
    let (clause, mut parameters) = scope(ctx, "x.division");
    parameters.insert(0, SqlValue::Text(EXCEPTION_SOURCE_BACKFILL.into()));
    let backfilled: Vec<Value> = query_json(
        &ctx.conn,
        &format!(
            "SELECT x.*, d.code, d.name FROM shift_exceptions x JOIN devices d ON d.id=x.device_id \
             WHERE x.source=?{clause} ORDER BY x.biz_date DESC, x.id DESC LIMIT {BACKFILL_LIST_LIMIT}"
        ),
        &parameters,
    )?
    .into_iter()
    .map(|mut row| {
        let name = super::shift_name(&super::text_of(&row, "shift_key"));
        super::put(&mut row, "shift_name", Value::String(name));
        row
    })
    .collect();
    let scope_kinds: Vec<Value> =
        [SCOPE_ALL, SCOPE_DIVISION, SCOPE_TEAM, SCOPE_DEVICES].iter().map(|k| json!({"key": k, "name": batches::scope_name(k)})).collect();
    let data = json!({
        "devices": visible, "divisions": visible_divisions(ctx)?, "teams": visible_teams(&visible), "shifts": shift_choices(),
        "reasons": EXCEPTION_REASONS, "scope_kinds": scope_kinds, "batches": batches::batch_overview(&ctx.conn, &ids)?,
        "today": today.to_string(), "tomorrow": (today + Duration::days(1)).to_string(), "yesterday": (today - Duration::days(1)).to_string(),
        "batch_max_days": MAX_BATCH_DAYS, "max_days": MAX_EXCEPTION_DAYS, "threshold": backfill_alert_threshold(),
        "month_label": inspection_month_of(today).label(),
        "backfill_by_device": by_device.into_iter().map(|(device, count)| json!({"device": device, "count": count})).collect::<Vec<_>>(),
        "backfill_by_group": by_group.into_iter().map(|(division, team, count)| json!({"division": division, "team": team, "count": count})).collect::<Vec<_>>(),
        "backfilled": backfilled,
    });
    Ok(ctx.render("exemption_batches.html", data, flash))
}

/// 批量免检申报（#11 第 4 条）：范围 + 起止班次一键生成，全程留痕。
fn batch_create(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    if !ctx.account.can("declare_shift_exceptions") {
        return Ok(ctx.forbidden());
    }
    let visible = visible_devices(ctx)?;
    let mut kind = req.f("scope_kind");
    if ![SCOPE_ALL, SCOPE_DIVISION, SCOPE_TEAM].contains(&kind.as_str()) {
        kind = SCOPE_DEVICES.to_string();
    }
    let (value, ids) = (req.f("scope_value"), ids_from_form(req));
    // 事业部设备员只能选本事业部范围：选别的事业部/班组/设备一律 404
    if !scope_in_reach(ctx, &kind, &value, &ids, &visible) {
        return Ok(ctx.not_found());
    }
    let (chosen, scope_text) = batches::select_devices(&visible, &kind, &value, &ids, &ctx.account.scope_text());
    let reason = batches::compose_reason(&req.f("reason"), &req.f("detail"));
    let (first, last) = (shift_from_form(req, "first"), shift_from_form(req, "last"));
    let (Ok(reason), Some(first), Some(last)) = (reason.clone(), first, last) else {
        let text = reason.err().unwrap_or_else(|| "请选择起止班次（日期 + 班次）".into());
        return exemption_page(ctx, Some(("error", format!("未申报：{text}"))));
    };
    match batches::create_batch(&ctx.conn, &chosen, &kind, &scope_text, first, last, &reason, &actor(ctx), &factory_now()) {
        Ok(done) => {
            let skipped = if done.skipped > 0 { format!("（已有例外的 {} 条不重复生成）", done.skipped) } else { String::new() };
            let text = format!(
                "批量免检批次 {} 已生效：{scope_text}，{} 台，{} ~ {}，生成 {} 条免检{skipped}。产线提前复工时在下方按批次或按设备提前终止",
                done.batch_id,
                done.device_count,
                batches::shift_label_text(first.0, first.1),
                batches::shift_label_text(last.0, last.1),
                done.created
            );
            exemption_page(ctx, Some(("ok", text)))
        }
        Err(error) => exemption_page(ctx, Some(("error", refused_or_raise(error, "未申报：")?))),
    }
}

/// 批量免检提前终止（#11 第 4 条）：整批或批次内某台设备，自所选班次（含）起恢复应检；已结束的班次不追溯。
fn batch_terminate(ctx: &Ctx<'_>, req: &Req, batch_id: i64) -> PageResult {
    if !ctx.account.can("declare_shift_exceptions") {
        return Ok(ctx.forbidden());
    }
    // 批次里一台本账号可见的设备都没有（或批次不存在）：404
    let mut divisions = Vec::new();
    for device_id in batches::batch_device_ids(&ctx.conn, batch_id)? {
        if let Some(device) = devices::get_device(&ctx.conn, device_id)? {
            divisions.push((device.id, device.division));
        }
    }
    if !divisions.iter().any(|(_, division)| ctx.account.can_see_division(division)) {
        return Ok(ctx.not_found());
    }
    let device_id = req.f("device_id").parse::<i64>().ok();
    match device_id {
        // 单台终止：这台必须在批次里且本账号可见
        Some(id) if !divisions.iter().any(|(d, division)| *d == id && ctx.account.can_see_division(division)) => return Ok(ctx.not_found()),
        // 整批终止只作用于本人范围内的设备：批次可能跨事业部（设备部门发起的全厂批次），设备员只能逐台终止本事业部的
        None if divisions.iter().any(|(_, division)| !ctx.account.can_see_division(division)) => {
            return exemption_page(ctx, Some(("error", "这个批次含别的事业部的设备，设备员只能按设备逐台终止本事业部的".into())));
        }
        _ => {}
    }
    let Some(from) = shift_from_form(req, "from") else {
        return exemption_page(ctx, Some(("error", "请选择从哪个班次起恢复应检".into())));
    };
    match batches::terminate(&ctx.conn, batch_id, device_id, from, &req.f("note"), &actor(ctx), &factory_now()) {
        Ok(count) => {
            let which = if device_id.is_some() { "（单台）" } else { "（整批）" };
            let text = format!(
                "已提前终止批次 {batch_id}{which}：自 {} 起恢复应检，撤销 {count} 条免检（留档可查）",
                batches::shift_label_text(from.0, from.1)
            );
            exemption_page(ctx, Some(("ok", text)))
        }
        Err(error) => exemption_page(ctx, Some(("error", refused_or_raise(error, "未终止：")?))),
    }
}

/// 后台申报班次例外：多台设备 × 多天 × 多个班次（业务规格 第 10 条：全厂性停工走例外批量申报）。
fn declare_many(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    if !ctx.account.can("declare_shift_exceptions") {
        return Ok(ctx.forbidden());
    }
    let visible = visible_devices(ctx)?;
    let ids = ids_from_form(req);
    let chosen: Vec<Device> = if req.f("all_devices") == "1" {
        visible.clone()
    } else {
        if !scope_in_reach(ctx, SCOPE_DEVICES, "", &ids, &visible) {
            return Ok(ctx.not_found());
        }
        visible.iter().filter(|d| ids.contains(&d.id)).cloned().collect()
    };
    let reason = match batches::compose_reason(&req.f("reason"), &req.f("detail")) {
        Ok(reason) => reason,
        Err(text) => return exemption_page(ctx, Some(("error", text))),
    };
    let Some(first_day) = parse_date(&req.f("first_day")) else {
        return exemption_page(ctx, Some(("error", "日期不对".into())));
    };
    let last_day = parse_date(&req.f("last_day")).unwrap_or(first_day);
    let shifts = shifts_from_form(req, "shifts");
    match batches::declare_many(&ctx.conn, &chosen, first_day, last_day, &shifts, &reason, &actor(ctx), &factory_now()) {
        Ok((created, skipped)) => {
            let extra = if skipped > 0 { format!("（已有例外的 {skipped} 个不重复申报）") } else { String::new() };
            exemption_page(ctx, Some(("ok", format!("已申报 {created} 个「设备×班次」例外{extra}"))))
        }
        Err(error) => exemption_page(ctx, Some(("error", refused_or_raise(error, "")?))),
    }
}

/// 事后补报（#4 第 3 条）：一台设备 × 一天 × 选中的已结束班次，逐个补报；任一个不能补报整批不生效。
fn backfill(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    if !ctx.account.can("declare_shift_exceptions") {
        return Ok(ctx.forbidden());
    }
    let device = match req.f("device_id").parse::<i64>().ok() {
        Some(id) => match devices::get_device(&ctx.conn, id)? {
            Some(device) if ctx.account.can_see_division(&device.division) => Some(device),
            _ => return Ok(ctx.not_found()),
        },
        None => None,
    };
    let day = parse_date(&req.f("biz_date"));
    let shifts = shifts_from_form(req, "shifts");
    let reason = batches::compose_reason(&req.f("reason"), &req.f("detail"));
    let (Some(device), Some(day), false) = (device, day, shifts.is_empty()) else {
        return exemption_page(ctx, Some(("error", "请选择设备、日期和至少一个班次".into())));
    };
    let reason = match reason {
        Ok(reason) => reason,
        Err(text) => return exemption_page(ctx, Some(("error", text))),
    };
    match batches::backfill_exceptions(&ctx.conn, &device, day, &shifts, &reason, &actor(ctx), &factory_now()) {
        Ok(outcome) => {
            let mut text = format!(
                "已事后补报 {} {}：结论改记「免检（事后补报）」，原漏检结论留痕可查。本点检月该设备累计事后补报 {} 次",
                device.code,
                outcome.labels.join("、"),
                outcome.month_count
            );
            let threshold = backfill_alert_threshold();
            let over = outcome.month_count >= threshold;
            if over {
                let notice = if outcome.notified { "，已通知设备管理部门" } else { "（此前已通知设备管理部门）" };
                text.push_str(&format!("，已达 {threshold} 次{notice}"));
            }
            exemption_page(ctx, Some((if over { "warn" } else { "ok" }, text)))
        }
        Err(error) => exemption_page(ctx, Some(("error", refused_or_raise(error, "未补报：")?))),
    }
}

// ---------------------------------------------------------------------------------------------
// 批量设应检班次与批量归属班组（/devices/batch）
// ---------------------------------------------------------------------------------------------

/// 批量设置的范围种类（业务规格 第 9 条：按事业部、设备类别、模板、班组整批套用，或多选设备）。
const BATCH_DIMENSIONS: [&str; 5] = [SCOPE_DEVICES, SCOPE_DIVISION, SCOPE_CATEGORY, SCOPE_TEMPLATE, SCOPE_TEAM];

fn devices_batch_page(ctx: &Ctx<'_>, flash: Flash) -> PageResult {
    if !ctx.account.can("set_shift_plan") && !ctx.account.can("manage_teams") {
        return Ok(ctx.forbidden());
    }
    let today = factory_now().date_naive();
    let visible = visible_devices(ctx)?;
    let mut rows = Vec::new();
    for device in &visible {
        let plan = devices::shift_plan_on(&ctx.conn, device.id, today)?;
        rows.push(json!({"device": device, "plan": shift_plan_names(&plan)}));
    }
    let categories: BTreeSet<String> = visible.iter().filter(|d| !d.category.is_empty()).map(|d| d.category.clone()).collect();
    let template_ids: BTreeSet<i64> = visible.iter().filter_map(|d| d.template_id).collect();
    let templates: Vec<Value> = query_json(&ctx.conn, "SELECT id, name FROM templates ORDER BY name", &[])?
        .into_iter()
        .filter(|t| t.get("id").and_then(Value::as_i64).is_some_and(|id| template_ids.contains(&id)))
        .collect();
    let dimensions: Vec<Value> = BATCH_DIMENSIONS
        .iter()
        .map(|k| json!({"key": k, "name": if *k == SCOPE_DEVICES { "勾选设备" } else { batches::scope_name(k) }}))
        .collect();
    let data = json!({
        "rows": rows, "dimensions": dimensions, "divisions": visible_divisions(ctx)?, "categories": categories, "templates": templates,
        "teams": visible_teams(&visible), "shift_options": super::shift_options(ei_core::calendar::ALL_SHIFT_KEYS_TEXT), "today": today.to_string(),
    });
    Ok(ctx.render("devices_batch.html", data, flash))
}

/// 按表单的范围挑设备；越权返回 None（调用方回 404）。
fn batch_selection(ctx: &Ctx<'_>, req: &Req) -> anyhow::Result<Option<(Vec<Device>, String)>> {
    let visible = visible_devices(ctx)?;
    let kind = req.f("dimension");
    let kind = if BATCH_DIMENSIONS.contains(&kind.as_str()) { kind } else { SCOPE_DEVICES.to_string() };
    let (value, ids) = (req.f("dimension_value"), ids_from_form(req));
    if !scope_in_reach(ctx, &kind, &value, &ids, &visible) {
        return Ok(None);
    }
    Ok(Some(batches::select_devices(&visible, &kind, &value, &ids, &ctx.account.scope_text())))
}

/// 批量设应检班次（业务规格 第 9 条）：选范围 → 选班次模式 → 选生效日；只对生效日之后生效、不追溯。
fn batch_shift_plan(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    if !ctx.account.can("set_shift_plan") {
        return Ok(ctx.forbidden());
    }
    let Some((selected, scope_text)) = batch_selection(ctx, req)? else { return Ok(ctx.not_found()) };
    let chosen = req.f_all("shift_plan");
    let plan = if chosen.is_empty() { Ok(String::new()) } else { parse_shift_plan(&chosen.join(",")) };
    let plan = match plan {
        Ok(plan) => plan,
        Err(text) => return devices_batch_page(ctx, Some(("error", format!("没有保存：{text}")))),
    };
    let today = factory_now().date_naive();
    let effective = parse_date(&req.f("effective_date")).unwrap_or(today);
    match batches::batch_set_shift_plan(&ctx.conn, &selected, &scope_text, &plan, effective, today, &req.f("note"), &actor(ctx)) {
        Ok(count) => {
            let text = format!("已为 {count} 台设备登记应检班次「{}」，{effective} 起生效（逐台留痕）", shift_plan_names(&plan));
            devices_batch_page(ctx, Some(("ok", text)))
        }
        Err(error) => devices_batch_page(ctx, Some(("error", refused_or_raise(error, "没有保存：")?))),
    }
}

/// 批量归属/改归属班组（业务规格 第 9 条）。班组只是分组维度，不涉及人员名单。
fn batch_team(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    if !ctx.account.can("manage_teams") {
        return Ok(ctx.forbidden());
    }
    let Some((selected, scope_text)) = batch_selection(ctx, req)? else { return Ok(ctx.not_found()) };
    let team = req.f("team");
    match batches::batch_set_team(&ctx.conn, &selected, &scope_text, &team, &actor(ctx)) {
        Ok(count) => {
            let name = if team.trim().is_empty() { "（无班组）".to_string() } else { team.trim().to_string() };
            devices_batch_page(ctx, Some(("ok", format!("已把 {count} 台设备归入班组「{name}」"))))
        }
        Err(error) => devices_batch_page(ctx, Some(("error", refused_or_raise(error, "没有保存：")?))),
    }
}

// ---------------------------------------------------------------------------------------------
// 设备名单导出、导入错误行下载（#11 第 1 条：先记导出审计、写入成功才交出文件）
// ---------------------------------------------------------------------------------------------

/// 设备名单 Excel 导出：账号范围内的在用设备，列与导入模板一致，改完可直接回导。
fn device_list_export(ctx: &Ctx<'_>) -> PageResult {
    let now = factory_now();
    let visible = visible_devices(ctx)?;
    let data = batches::device_list_workbook(&ctx.conn, &visible, now.date_naive())?;
    let filename = format!("设备名单-{}.xlsx", now.format("%Y%m%d-%H%M"));
    record_export(
        &ctx.conn,
        &actor(ctx),
        EXPORT_DEVICE_LIST,
        &format!("{}；在用设备名单", ctx.account.scope_text()),
        visible.len() as i64,
        "台",
        Some(&filename),
    )?;
    Ok(bytes(XLSX_MIME, data, Some(&filename)))
}

/// 名单导入预检错误行下载（Excel，带原因），改好后重新导入。只给发起人本人与管理员（预检结果里有发起人范围内的设备信息）。
fn import_errors_export(ctx: &Ctx<'_>, batch_id: i64) -> PageResult {
    if !ctx.account.can("maintain_device_list") {
        return Ok(ctx.forbidden());
    }
    let Some((created_by, source_name)) = batches::import_batch_creator(&ctx.conn, batch_id)? else { return Ok(ctx.not_found()) };
    if created_by != actor(ctx) && !ctx.account.can("manage_templates") {
        return Ok(ctx.not_found());
    }
    let Some((_, rows, _)) = crate::device_import::load_batch(&ctx.conn, batch_id)? else { return Ok(ctx.not_found()) };
    let (data, count) = batches::import_errors_workbook(&rows)?;
    let filename = format!("设备名单导入错误行-批次{batch_id}.xlsx");
    record_export(
        &ctx.conn,
        &actor(ctx),
        EXPORT_IMPORT_ERRORS,
        &format!("{}；导入批次 {batch_id}（{source_name}）", ctx.account.scope_text()),
        count,
        "行",
        Some(&filename),
    )?;
    Ok(bytes(XLSX_MIME, data, Some(&filename)))
}
