//! 设备治理批量动作的管理端页面（主系统，内网；#20 三期「devgov」块）。
//!
//! 在双端架构里的位置：pages::route 先问本模块，返回 None 再走一二期路由。业务规则全在 crate::exemption_batches，
//! 这里只做「取数 → 交给模板」与「校验表单与范围 → 调业务函数 → 当场在动作所在页面顶部给结果」。
//!   - /exemption-batches：批量免检申报与提前终止、后台多台×多天×多班申报例外、事后补报（#11 第 4 条、#4 第 3 条）；
//!   - /devices/batch：批量设应检班次与批量归属班组（业务规格 第 9 条）；
//!   - /devices.xlsx：设备名单导出；/devices/import/{批次}/errors.xlsx：名单导入错误行下载（#11 第 1 条：先记导出审计再交文件）。
//! 授权：动作按权限表；事业部设备员越权（别的事业部、看不见的设备或批次）一律 404，不暴露存在与否。
//!
//! 存储（工单 #43）：读走 `ctx.db()`；批量写调 exemption_batches::pg，每个动作一个短写事务（内部 `pg::write_tx`，
//! 第一步按设备号升序一次锁齐涉及的设备）；导出审计在 `ctx.write` 里记，记成功才交文件。

use super::paging::pick_device;
use super::{Ctx, PAGE_SIZE, Page, PageResult, Req, actor, bytes, count_pg, device_options, device_picker, query_json_pg, scope_pg, visible_devices_pg, visible_divisions_pg};
use crate::audit_trail::{EXPORT_DEVICE_LIST, EXPORT_IMPORT_ERRORS};
use crate::devices::Device;
use crate::exemption_batches::{
    self as batches, backfill_alert_threshold, EXCEPTION_REASONS, MAX_BATCH_DAYS, MAX_EXCEPTION_DAYS, SCOPE_ALL, SCOPE_CATEGORY,
    SCOPE_DEVICES, SCOPE_DIVISION, SCOPE_TEAM, SCOPE_TEMPLATE,
};
use crate::ledger::EXCEPTION_SOURCE_BACKFILL;
use chrono::Duration;
use ei_core::calendar::{SHIFTS_IN_ORDER, Shift, factory_now, inspection_month_of, parse_date, parse_shift_plan, shift_plan_names};
use crate::scope::pg::SqlArgs;
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap};

/// 本块页面模板（文件名, 内容）；由 web::AppState::new 统一注册。
pub(super) const TEMPLATES: &[(&str, &str)] = &[
    ("exemption_batches.html", include_str!("../../templates/exemption_batches.html")),
    ("devices_batch.html", include_str!("../../templates/devices_batch.html")),
];

/// 页面顶部提示（种类 ok/error/warn, 文字）。
type Flash = Option<(&'static str, String)>;

/// Excel 下载的内容类型。
const XLSX_MIME: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";

/// 本块路由：不归本块返回 None。
pub(super) fn route(ctx: &Ctx<'_>, req: &Req, segments: &[&str], post: bool) -> Option<PageResult> {
    let id = |index: usize| segments.get(index).and_then(|s| s.parse::<i64>().ok());
    Some(match (post, segments) {
        (false, ["exemption-batches"]) => exemption_page(ctx, req, None),
        (true, ["exemption-batches"]) => batch_create(ctx, req),
        (true, ["exemption-batches", "declare"]) => declare_many(ctx, req),
        (true, ["exemption-batches", "backfill"]) => backfill(ctx, req),
        (true, ["exemption-batches", _, "terminate"]) => match id(1) {
            Some(batch_id) => batch_terminate(ctx, req, batch_id),
            None => Ok(ctx.not_found()),
        },
        (false, ["devices", "batch"]) => devices_batch_page(ctx, &[], None),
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

/// 业务拒绝 → 页面错误提示（前缀如「未申报：」）；库错误（含写事务重试用尽）→ 转 500。
fn refused_or_raise(error: anyhow::Error, prefix: &str) -> anyhow::Result<String> {
    match batches::pg::refusal(&error) {
        Some(text) => Ok(format!("{prefix}{text}")),
        None => Err(error),
    }
}

/// 导出审计（短写事务）：记成功才交文件（#11 第 1 条）。
fn record_export(ctx: &Ctx<'_>, label: &str, kind: &str, scope: &str, count: i64, unit: &str, filename: &str) -> anyhow::Result<()> {
    let who = actor(ctx);
    ctx.write(label, |tx| Ok(crate::audit_trail::pg::record_export(tx, &who, kind, scope, count, unit, Some(filename))?))?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// 批量免检、后台批量申报、事后补报（/exemption-batches）
// ---------------------------------------------------------------------------------------------

/// 批量免检与班次例外页：所有角色可看（看到的只是本账号范围），动作按 declare_shift_exceptions 权限。
fn exemption_page(ctx: &Ctx<'_>, req: &Req, flash: Flash) -> PageResult {
    exemption_page_with(ctx, req, flash, Value::Null)
}

/// 本页三个分区（工单 #67 ②：分开打开，不把两份几百台的勾选清单和三张表堆在一页上）。
const TABS: [(&str, &str); 3] = [("batch", "批量免检"), ("declare", "申报班次例外"), ("backfill", "事后补报")];

/// 同上，另带批量免检表单已填的内容 `draft`（#63①：没通过或等确认时原样保留，不用重选；带 `confirm` 时显示确认框）。
fn exemption_page_with(ctx: &Ctx<'_>, req: &Req, flash: Flash, draft: Value) -> PageResult {
    const BASE: &str = "/exemption-batches";
    let now = factory_now();
    let today = now.date_naive();
    // 看哪个分区：网址里写的；表单提交完停在提交的那个分区
    let tab = TABS.iter().map(|(key, _)| *key).find(|key| req.q("tab") == Some(key) || req.path.ends_with(&format!("/{key}"))).unwrap_or("batch");
    let tabs: Vec<Value> = TABS.iter().map(|(key, name)| json!({"key": key, "name": name, "on": *key == tab, "href": format!("{BASE}?tab={key}")})).collect();
    let visible = visible_devices_pg(ctx)?;
    let mut data = json!({
        "tab": tab, "tabs": tabs, "shifts": shift_choices(), "reasons": EXCEPTION_REASONS,
        "today": today.to_string(), "tomorrow": (today + Duration::days(1)).to_string(), "yesterday": (today - Duration::days(1)).to_string(),
        "batch_max_days": MAX_BATCH_DAYS, "max_days": MAX_EXCEPTION_DAYS, "threshold": backfill_alert_threshold(),
    });
    let mut set = |key: &str, value: Value| super::put(&mut data, key, value);
    match tab {
        "declare" => {
            // 没申报成的勾选留着，不用重勾；申报成功后清空，免得下一次误带上
            let done = flash.as_ref().is_some_and(|(kind, _)| *kind == "ok");
            let checked = if done { Vec::new() } else { ids_from_form(req) };
            set("picker", device_picker(&visible, &checked, |d| d.team.clone()));
        }
        "backfill" => {
            let mut args = SqlArgs::new();
            let source = args.push(EXCEPTION_SOURCE_BACKFILL.to_string());
            let clause = scope_pg(ctx, "x.division", &mut args);
            let from = format!("FROM shift_exceptions x JOIN devices d ON d.id=x.device_id WHERE x.source={source}{clause}");
            let page = Page::new(req, "page", PAGE_SIZE, count_pg(ctx, &format!("SELECT COUNT(*) {from}"), &args)?);
            // 只读：以下取数借一次连接，渲染前放回
            let mut db = ctx.db()?;
            let (by_device, by_group) = batches::pg::backfill_statistics(&mut *db, &visible, today)?;
            let backfilled: Vec<Value> =
                query_json_pg(&mut *db, &format!("SELECT x.*, d.code, d.name {from} ORDER BY x.biz_date DESC, x.id DESC{}", page.sql()), &args)?
                    .into_iter()
                    .map(|mut row| {
                        let name = super::shift_name(&super::text_of(&row, "shift_key"));
                        super::put(&mut row, "shift_name", Value::String(name));
                        row
                    })
                    .collect();
            drop(db);
            // 从漏检清单点「补报免检」过来的，设备、日期、班次替他填好（#88 ②）；没补报成的那次填的也留着，补报成了就清空
            let done = flash.as_ref().is_some_and(|(kind, _)| *kind != "error");
            let wanted: Option<i64> = req.q("device_id").and_then(|text| text.parse().ok());
            let picked = visible.iter().find(|device| Some(device.id) == wanted).map(|device| device_options(std::slice::from_ref(device)));
            let draft = if done {
                json!({"device": "", "biz_date": "", "shifts": []})
            } else if req.form.is_empty() {
                json!({"device": picked.map(|options| options[0].clone()).unwrap_or(json!("")), "biz_date": req.q("biz_date").unwrap_or_default(), "shifts": [req.q("shift").unwrap_or_default()]})
            } else {
                json!({"device": req.f("device"), "biz_date": req.f("biz_date"), "shifts": req.f_all("shifts")})
            };
            set("backfill", draft);
            let device_page = Page::new(req, "dpage", super::BATCH_PAGE_SIZE, by_device.len() as i64);
            set("devices", device_options(&visible));
            set("month_label", json!(inspection_month_of(today).label()));
            set("backfilled", json!(backfilled));
            set("pager", page.view(req, BASE, "backfilled", "条"));
            set("device_pager", device_page.view(req, BASE, "backfill-devices", "台"));
            set("backfill_by_device", device_page.slice(by_device).into_iter().map(|(device, count)| json!({"device": device, "count": count})).collect());
            set("backfill_by_group", by_group.into_iter().map(|(division, team, count)| json!({"division": division, "team": team, "count": count})).collect());
        }
        _ => {
            let ids: Vec<i64> = visible.iter().map(|d| d.id).collect();
            let mut db = ctx.db()?;
            let page = Page::new(req, "page", super::BATCH_PAGE_SIZE, batches::pg::batch_total(&mut *db, &ids)?);
            let overview = batches::pg::batch_overview(&mut *db, &ids, page.size, page.offset())?;
            drop(db);
            let checked: Vec<i64> = draft["device_ids"].as_array().map(|ids| ids.iter().filter_map(Value::as_i64).collect()).unwrap_or_default();
            set("picker", device_picker(&visible, &checked, |d| d.team.clone()));
            set("devices", device_options(&visible));
            set("divisions", json!(visible_divisions_pg(ctx)?));
            set("teams", json!(visible_teams(&visible)));
            // 默认「多选设备」、全厂放最后（#63①）：忘了改范围时最多漏选，不会把没勾的设备一起免检
            set("scope_kinds", [SCOPE_DEVICES, SCOPE_DIVISION, SCOPE_TEAM, SCOPE_ALL].iter().map(|k| json!({"key": k, "name": batches::scope_name(k)})).collect());
            set("batches", json!(overview));
            set("pager", page.view(req, BASE, "batches", "批"));
            set("draft", draft);
        }
    }
    Ok(ctx.render("exemption_batches.html", data, flash))
}

/// 批量免检申报（#11 第 4 条）：范围 + 起止班次一键生成，全程留痕。
fn batch_create(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    if !ctx.account.can("declare_shift_exceptions") {
        return Ok(ctx.forbidden());
    }
    let visible = visible_devices_pg(ctx)?;
    let mut kind = req.f("scope_kind");
    if ![SCOPE_ALL, SCOPE_DIVISION, SCOPE_TEAM].contains(&kind.as_str()) {
        kind = SCOPE_DEVICES.to_string();
    }
    let (value, ids) = (req.f("scope_value"), ids_from_form(req));
    // 事业部设备员只能选本事业部范围：选别的事业部/班组/设备一律 404
    if !scope_in_reach(ctx, &kind, &value, &ids, &visible) {
        return Ok(ctx.not_found());
    }
    // 已填内容：没通过、或等确认时带回页面
    let mut draft = json!({
        "scope_kind": kind, "scope_value": value, "device_ids": ids, "first_date": req.f("first_date"), "first_shift": req.f("first_shift"),
        "last_date": req.f("last_date"), "last_shift": req.f("last_shift"), "reason": req.f("reason"), "detail": req.f("detail"),
    });
    // #63①：勾了设备、范围却是整片的，两样对不上——不猜，请改成一致（否则勾选会被忽略、整片免检）
    if kind != SCOPE_DEVICES && !ids.is_empty() {
        let text = format!(
            "未申报：勾选了 {} 台设备，但范围选的是「{}」。只免检勾选的设备，请把范围改成「{}」；要按「{}」整片免检，请先去掉勾选",
            ids.len(),
            batches::scope_name(&kind),
            batches::scope_name(SCOPE_DEVICES),
            batches::scope_name(&kind)
        );
        return exemption_page_with(ctx, req, Some(("error", text)), draft);
    }
    let (chosen, scope_text) = batches::select_devices(&visible, &kind, &value, &ids, &ctx.account.scope_text());
    let reason = batches::compose_reason(&req.f("reason"), &req.f("detail"));
    let (first, last) = (shift_from_form(req, "first"), shift_from_form(req, "last"));
    let (Ok(reason), Some(first), Some(last)) = (reason.clone(), first, last) else {
        let text = reason.err().unwrap_or_else(|| "请选择起止班次（日期 + 班次）".into());
        return exemption_page_with(ctx, req, Some(("error", format!("未申报：{text}"))), draft);
    };
    // #63①：先把台数、班次数摆出来，确认了才生效；确认后范围里的台数或班次数变了（有人加减设备）就按新数再确认一次
    let now = factory_now();
    let (device_count, shift_count) = match batches::check_create(&chosen, first, last, &reason, &now) {
        Ok((devices, shifts)) => (devices.len(), shifts.len()),
        Err(error) => return exemption_page_with(ctx, req, Some(("error", refused_or_raise(error.into(), "未申报：")?)), draft),
    };
    let confirmed = format!("{device_count}x{shift_count}");
    if req.f("confirmed") != confirmed {
        super::put(
            &mut draft,
            "confirm",
            json!({
                "token": confirmed, "scope_text": scope_text, "devices": device_count, "shifts": shift_count, "total": device_count * shift_count,
                "first": batches::shift_label_text(first.0, first.1), "last": batches::shift_label_text(last.0, last.1), "reason": reason,
            }),
        );
        return exemption_page_with(ctx, req, Some(("warn", "还没有生效：请核对下面的台数与班次，再点「确认免检」".into())), draft);
    }
    let who = actor(ctx);
    let created = batches::pg::create_batch(&mut *ctx.db()?, &chosen, &kind, &scope_text, first, last, &reason, &who, &now);
    match created {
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
            exemption_page(ctx, req, Some(("ok", text)))
        }
        Err(error) => exemption_page_with(ctx, req, Some(("error", refused_or_raise(error, "未申报：")?)), draft),
    }
}

/// 批量免检提前终止（#11 第 4 条）：整批或批次内某台设备，自所选班次（含）起恢复应检；已结束的班次不追溯。
fn batch_terminate(ctx: &Ctx<'_>, req: &Req, batch_id: i64) -> PageResult {
    if !ctx.account.can("declare_shift_exceptions") {
        return Ok(ctx.forbidden());
    }
    // 批次里一台本账号可见的设备都没有（或批次不存在）：404
    // 批次涉及的设备与其现在的事业部：一条语句取齐（不逐台往返）
    let (divisions, codes): (Vec<(i64, String)>, HashMap<String, i64>) = {
        let mut db = ctx.db()?;
        let ids = batches::pg::batch_device_ids(&mut *db, batch_id)?;
        let rows = db.query("SELECT id, division, code FROM devices WHERE id = ANY($1) ORDER BY id", &[&ids])?;
        (rows.iter().map(|r| (r.get(0), r.get(1))).collect(), rows.iter().map(|r| (r.get(2), r.get(0))).collect())
    };
    if !divisions.iter().any(|(_, division)| ctx.account.can_see_division(division)) {
        return Ok(ctx.not_found());
    }
    let mut device_id = req.f("device_id").parse::<i64>().ok();
    // 页面上手填设备编号（几百台的批次不用下拉翻）：填了却对不上批次里的设备就提示，绝不当成「整批」
    let typed = req.f("device");
    if device_id.is_none() && !typed.is_empty() {
        let code = typed.split_whitespace().next().unwrap_or_default();
        device_id = codes.get(typed.as_str()).or_else(|| codes.get(code)).copied();
        if device_id.is_none() {
            return exemption_page(ctx, req, Some(("error", format!("未终止：批次 {batch_id} 里没有设备「{typed}」；要终止整批请把设备留空"))));
        }
    }
    match device_id {
        // 单台终止：这台必须在批次里且本账号可见
        Some(id) if !divisions.iter().any(|(d, division)| *d == id && ctx.account.can_see_division(division)) => return Ok(ctx.not_found()),
        // 整批终止只作用于本人范围内的设备：批次可能跨事业部（设备部门发起的全厂批次），设备员只能逐台终止本事业部的
        None if divisions.iter().any(|(_, division)| !ctx.account.can_see_division(division)) => {
            return exemption_page(ctx, req, Some(("error", "这个批次含别的事业部的设备，设备员只能按设备逐台终止本事业部的".into())));
        }
        _ => {}
    }
    let Some(from) = shift_from_form(req, "from") else {
        return exemption_page(ctx, req, Some(("error", "请选择从哪个班次起恢复应检".into())));
    };
    let (note, who) = (req.f("note"), actor(ctx));
    let terminated = batches::pg::terminate(&mut *ctx.db()?, batch_id, device_id, from, &note, &who, &factory_now());
    match terminated {
        Ok(count) => {
            let which = if device_id.is_some() { "（单台）" } else { "（整批）" };
            let text = format!(
                "已提前终止批次 {batch_id}{which}：自 {} 起恢复应检，撤销 {count} 条免检（留档可查）",
                batches::shift_label_text(from.0, from.1)
            );
            exemption_page(ctx, req, Some(("ok", text)))
        }
        Err(error) => exemption_page(ctx, req, Some(("error", refused_or_raise(error, "未终止：")?))),
    }
}

/// 后台申报班次例外：多台设备 × 多天 × 多个班次（业务规格 第 10 条：全厂性停工走例外批量申报）。
fn declare_many(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    if !ctx.account.can("declare_shift_exceptions") {
        return Ok(ctx.forbidden());
    }
    let visible = visible_devices_pg(ctx)?;
    let ids = ids_from_form(req);
    if req.f("all_devices") == "1" && !ids.is_empty() {
        // 同批量免检（#63①）：两样都勾的不猜
        let text = format!("未申报：同时勾了「全部在用设备」和 {} 台设备，请只留一样", ids.len());
        return exemption_page(ctx, req, Some(("error", text)));
    }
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
        Err(text) => return exemption_page(ctx, req, Some(("error", text))),
    };
    let Some(first_day) = parse_date(&req.f("first_day")) else {
        return exemption_page(ctx, req, Some(("error", "日期不对".into())));
    };
    let last_day = match super::date_or(req, "last_day", "止期") {
        Ok(day) => day.unwrap_or(first_day),
        Err(error) => return exemption_page(ctx, req, Some(("error", format!("未申报：{error}")))),
    };
    let shifts = shifts_from_form(req, "shifts");
    let who = actor(ctx);
    let declared = batches::pg::declare_many(&mut *ctx.db()?, &chosen, first_day, last_day, &shifts, &reason, &who, &factory_now());
    match declared {
        Ok((created, skipped)) => {
            let extra = if skipped > 0 { format!("（已有例外的 {skipped} 个不重复申报）") } else { String::new() };
            exemption_page(ctx, req, Some(("ok", format!("已申报 {created} 个「设备×班次」例外{extra}"))))
        }
        Err(error) => exemption_page(ctx, req, Some(("error", refused_or_raise(error, "")?))),
    }
}

/// 事后补报（#4 第 3 条）：一台设备 × 一天 × 选中的已结束班次，逐个补报；任一个不能补报整批不生效。
fn backfill(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    if !ctx.account.can("declare_shift_exceptions") {
        return Ok(ctx.forbidden());
    }
    let device = match req.f("device_id").parse::<i64>().ok() {
        Some(id) => match crate::devices::pg::get_device(&mut *ctx.db()?, id)? {
            Some(device) if ctx.account.can_see_division(&device.division) => Some(device),
            _ => return Ok(ctx.not_found()),
        },
        // 页面上手填编号（可从候选里选）
        None if !req.f("device").is_empty() => match pick_device(&visible_devices_pg(ctx)?, &req.f("device")) {
            Ok(device) => Some(device.clone()),
            Err(text) => return exemption_page(ctx, req, Some(("error", format!("未补报：{text}")))),
        },
        None => None,
    };
    let day = parse_date(&req.f("biz_date"));
    let shifts = shifts_from_form(req, "shifts");
    let reason = batches::compose_reason(&req.f("reason"), &req.f("detail"));
    let (Some(device), Some(day), false) = (device, day, shifts.is_empty()) else {
        return exemption_page(ctx, req, Some(("error", "请选择设备、日期和至少一个班次".into())));
    };
    let reason = match reason {
        Ok(reason) => reason,
        Err(text) => return exemption_page(ctx, req, Some(("error", text))),
    };
    let who = actor(ctx);
    let backfilled = batches::pg::backfill_exceptions(&mut *ctx.db()?, &device, day, &shifts, &reason, &who, &factory_now());
    match backfilled {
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
            exemption_page(ctx, req, Some((if over { "warn" } else { "ok" }, text)))
        }
        Err(error) => exemption_page(ctx, req, Some(("error", refused_or_raise(error, "未补报：")?))),
    }
}

// ---------------------------------------------------------------------------------------------
// 批量设应检班次与批量归属班组（/devices/batch）
// ---------------------------------------------------------------------------------------------

/// 批量设置的范围种类（业务规格 第 9 条：按事业部、设备类别、模板、班组整批套用，或多选设备）。
const BATCH_DIMENSIONS: [&str; 5] = [SCOPE_DEVICES, SCOPE_DIVISION, SCOPE_CATEGORY, SCOPE_TEMPLATE, SCOPE_TEAM];

fn devices_batch_page(ctx: &Ctx<'_>, checked: &[i64], flash: Flash) -> PageResult {
    if !ctx.account.can("set_shift_plan") && !ctx.account.can("manage_teams") {
        return Ok(ctx.forbidden());
    }
    let today = factory_now().date_naive();
    let visible = visible_devices_pg(ctx)?;
    let divisions = visible_divisions_pg(ctx)?;
    let mut db = ctx.db()?;
    // 各台当天生效的应检班次一条语句取齐（同 devices::shift_plan_on 口径：生效日 ≤ 当天里最晚、同日取后登记的；没登记过为空串）
    let ids: Vec<i64> = visible.iter().map(|d| d.id).collect();
    let plans: HashMap<i64, String> = db
        .query(
            "SELECT DISTINCT ON (device_id) device_id, shift_plan FROM device_shift_plans WHERE device_id = ANY($1) AND effective_date <= $2 \
             ORDER BY device_id, effective_date DESC, id DESC",
            &[&ids, &today.to_string()],
        )?
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    // 没保存成功时勾选留着，不用重勾（保存成功后清空，免得下一次误带上）
    let picker = device_picker(&visible, checked, |device| {
        let plan = shift_plan_names(plans.get(&device.id).map(String::as_str).unwrap_or_default());
        [device.team.as_str(), plan.as_str()].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join("，")
    });
    let categories: BTreeSet<String> = visible.iter().filter(|d| !d.category.is_empty()).map(|d| d.category.clone()).collect();
    let template_ids: BTreeSet<i64> = visible.iter().filter_map(|d| d.template_id).collect();
    let templates: Vec<Value> = query_json_pg(&mut *db, "SELECT id, name FROM templates ORDER BY name", &SqlArgs::new())?
        .into_iter()
        .filter(|t| t.get("id").and_then(Value::as_i64).is_some_and(|id| template_ids.contains(&id)))
        .collect();
    drop(db);
    let dimensions: Vec<Value> = BATCH_DIMENSIONS
        .iter()
        .map(|k| json!({"key": k, "name": if *k == SCOPE_DEVICES { "勾选设备" } else { batches::scope_name(k) }}))
        .collect();
    let data = json!({
        "picker": picker, "dimensions": dimensions, "divisions": divisions, "categories": categories, "templates": templates,
        "teams": visible_teams(&visible), "shift_options": super::shift_options(ei_core::calendar::ALL_SHIFT_KEYS_TEXT), "today": today.to_string(),
    });
    Ok(ctx.render("devices_batch.html", data, flash))
}

/// 按表单的范围挑设备；越权返回 None（调用方回 404）。
fn batch_selection(ctx: &Ctx<'_>, req: &Req) -> anyhow::Result<Option<(Vec<Device>, String)>> {
    let visible = visible_devices_pg(ctx)?;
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
        Err(text) => return devices_batch_page(ctx, &ids_from_form(req), Some(("error", format!("没有保存：{text}")))),
    };
    let today = factory_now().date_naive();
    let effective = match super::date_or(req, "effective_date", "生效日") {
        Ok(day) => day.unwrap_or(today),
        Err(error) => return devices_batch_page(ctx, &ids_from_form(req), Some(("error", format!("没有保存：{error}")))),
    };
    let (note, who) = (req.f("note"), actor(ctx));
    let saved = batches::pg::batch_set_shift_plan(&mut *ctx.db()?, &selected, &scope_text, &plan, effective, today, &note, &who);
    match saved {
        Ok(count) => {
            let text = format!("已为 {count} 台设备登记应检班次「{}」，{effective} 起生效（逐台留痕）", shift_plan_names(&plan));
            devices_batch_page(ctx, &[], Some(("ok", text)))
        }
        Err(error) => devices_batch_page(ctx, &ids_from_form(req), Some(("error", refused_or_raise(error, "没有保存：")?))),
    }
}

/// 批量归属/改归属班组（业务规格 第 9 条）。班组只是分组维度，不涉及人员名单。
fn batch_team(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    if !ctx.account.can("manage_teams") {
        return Ok(ctx.forbidden());
    }
    let Some((selected, scope_text)) = batch_selection(ctx, req)? else { return Ok(ctx.not_found()) };
    let team = req.f("team");
    let who = actor(ctx);
    let saved = batches::pg::batch_set_team(&mut *ctx.db()?, &selected, &scope_text, &team, &who);
    match saved {
        Ok(count) => {
            let name = if team.trim().is_empty() { "（无班组）".to_string() } else { team.trim().to_string() };
            devices_batch_page(ctx, &[], Some(("ok", format!("已把 {count} 台设备归入班组「{name}」"))))
        }
        Err(error) => devices_batch_page(ctx, &ids_from_form(req), Some(("error", refused_or_raise(error, "没有保存：")?))),
    }
}

// ---------------------------------------------------------------------------------------------
// 设备名单导出、导入错误行下载（#11 第 1 条：先记导出审计、写入成功才交出文件）
// ---------------------------------------------------------------------------------------------

/// 设备名单 Excel 导出：账号范围内的在用设备，列与导入模板一致，改完可直接回导。
fn device_list_export(ctx: &Ctx<'_>) -> PageResult {
    let now = factory_now();
    let visible = visible_devices_pg(ctx)?;
    let data = batches::pg::device_list_workbook(&mut *ctx.db()?, &visible, now.date_naive())?;
    let filename = format!("设备名单-{}.xlsx", now.format("%Y%m%d-%H%M"));
    let scope = format!("{}；在用设备名单", ctx.account.scope_text());
    record_export(ctx, "设备名单导出审计", EXPORT_DEVICE_LIST, &scope, visible.len() as i64, "台", &filename)?;
    Ok(bytes(XLSX_MIME, data, Some(&filename)))
}

/// 名单导入预检错误行下载（Excel，带原因），改好后重新导入。只给发起人本人、管理员或同事业部范围内的设备员（#29① + #49）。
fn import_errors_export(ctx: &Ctx<'_>, batch_id: i64) -> PageResult {
    if !ctx.account.can("maintain_device_list") {
        return Ok(ctx.forbidden());
    }
    let scope = crate::scope::Scope::of_account(&ctx.account);
    let Some(batch) = crate::device_import::pg::load_batch_for(
        &mut *ctx.db()?,
        batch_id,
        &actor(ctx),
        ctx.account.can("manage_templates"),
        &|d| scope.can_see(d),
    )? else {
        return Ok(ctx.not_found());
    };
    let (data, count) = batches::import_errors_workbook(&batch.rows)?;
    let filename = format!("设备名单导入错误行-批次{batch_id}.xlsx");
    let scope = format!("{}；导入批次 {batch_id}（{}）", ctx.account.scope_text(), batch.filename);
    record_export(ctx, "导入错误行导出审计", EXPORT_IMPORT_ERRORS, &scope, count, "行", &filename)?;
    Ok(bytes(XLSX_MIME, data, Some(&filename)))
}
