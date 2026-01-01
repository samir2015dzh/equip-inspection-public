//! 管理端页面：设备身份、铭牌损毁豁免期、试点标签、跨事业部调拨与调拨前历史可见权、试点纸电双轨对账
//! （主系统，内网；#11 第 5、6、8 条，#4 第 8 条；#20 三期「设备身份与试点」块）。
//!
//! 在双端架构里的位置：pages::route 先依次问三期各块的 `route`，返回 None 表示该请求不归本块，再走一二期路由。
//! 设备详情页的一二期路由结构不动：本块只接管设备详情页上的四个新动作路径（plate-waiver、pilot-tag、transfer、history-grant），
//! 处理完渲染回设备详情页并当场给结果；详情页上的卡片模板是 pilot_device_card.html（数据由 `device_card` 取）。
//! 业务规则在 crate::plate_waivers 与 crate::pilot，本文件只做「校验表单 → 调业务函数 → 当场给结果」。
//!
//! 路由：
//!   POST /devices/<id>/plate-waiver   设 / 提前撤销铭牌损毁豁免期（权限 set_plate_waiver）
//!   POST /devices/<id>/pilot-tag      设试点标签（manage_pilot）
//!   POST /devices/<id>/transfer       跨事业部调拨（transfer_device）
//!   POST /devices/<id>/history-grant  授权 / 撤销调拨前历史可见（grant_device_history，管理员）
//!   GET|POST /pilot                   纸电双轨对账（pilot_reconcile）：上传纸表登记出差异
//!   GET /pilot/<编号>                 一次对账的结果；GET /pilot/<编号>/report.xlsx 并行验收报告（先记导出审计）
//! 授权口径：没有权限 403；事业部设备员越权访问别的事业部设备一律 404（with_device_pg）。
//!
//! 存储（工单 #43）：读走 `ctx.db()`，写一律 `ctx.write`（事务体可能重跑）；动设备档案的写由 pilot::pg / plate_waivers::pg
//! 在事务第一步锁这台设备、锁下重读再判，两人同时操作同一台只成一次。

use super::{Ctx, PageResult, Req, actor, bytes, query_json_pg, with_device_pg};
use crate::audit_trail::EXPORT_PILOT_REPORT;
use crate::devices::Device;
use crate::pilot::{self, CATEGORIES, DISCREPANCIES, MAX_RECONCILE_DAYS, PILOT_TAG_MAX_CHARS};
use crate::plate_waivers::{self, PLATE_WAIVER_MAX_DAYS};
use crate::reporting;
use crate::scope::Scope;
use crate::scope::pg::SqlArgs;
use ei_core::calendar::{Shift, factory_now, parse_date};
use serde_json::{Value, json};

/// 本块页面模板（文件名, 内容）；由 web::AppState::new 统一注册。
pub(super) const TEMPLATES: &[(&str, &str)] = &[
    ("pilot_device_card.html", include_str!("../../templates/pilot_device_card.html")),
    ("pilot.html", include_str!("../../templates/pilot.html")),
    ("pilot_run.html", include_str!("../../templates/pilot_run.html")),
];

/// 历次对账列表最多显示的条数（试点期一个月对账几次，够看）。
const RECENT_RUNS_LIMIT: i64 = 30;
/// 对账结果页提示里最多列出的「没有参与对账的行」条数（其余用「…」省略，完整的看纸表本身）。
const PROBLEM_PREVIEW_LIMIT: usize = 5;
/// 提示里最多列出的「不在对账范围的编号」个数。
const UNMATCHED_PREVIEW_LIMIT: usize = 10;

/// 本块路由：不归本块返回 None。
pub(super) fn route(ctx: &Ctx<'_>, req: &Req, segments: &[&str], post: bool) -> Option<PageResult> {
    let id = |index: usize| segments.get(index).and_then(|s| s.parse::<i64>().ok());
    match (post, segments) {
        (true, ["devices", _, action @ ("plate-waiver" | "pilot-tag" | "transfer" | "history-grant")]) => Some(match id(1) {
            Some(device_id) => with_device_pg(ctx, device_id, |ctx, device| device_action(ctx, req, device, action)),
            None => Ok(ctx.not_found()),
        }),
        (false, ["pilot"]) => Some(pilot_page(ctx, None)),
        (true, ["pilot"]) => Some(pilot_submit(ctx, req)),
        (false, ["pilot", _]) => Some(match id(1) {
            Some(run_id) => pilot_run(ctx, req, run_id, None),
            None => Ok(ctx.not_found()),
        }),
        (false, ["pilot", _, "report.xlsx"]) => Some(match id(1) {
            Some(run_id) => pilot_report(ctx, run_id),
            None => Ok(ctx.not_found()),
        }),
        _ => None,
    }
}

// ---------------------------------------------------------------------------------------------
// 设备详情页卡片与动作
// ---------------------------------------------------------------------------------------------

/// 已知事业部（设备名单与身份映射里出现过的），调拨与授权的下拉用。
/// 排序按字节序（`COLLATE "C"`），与 SQLite 版一致；UNION 的结果包一层子查询再排（PG 不许对 UNION 输出列按表达式排序）。
fn known_divisions(db: &mut impl postgres::GenericClient) -> anyhow::Result<Vec<String>> {
    Ok(db
        .query(
            "SELECT division FROM (SELECT division FROM devices UNION SELECT division FROM identity_mapping_divisions) u ORDER BY division COLLATE \"C\"",
            &[],
        )?
        .iter()
        .map(|row| row.get(0))
        .collect())
}

/// 设备详情页卡片的数据（pages::device_detail 放进 `pilot` 键）。
/// 只读：借一次连接取齐，返回前放回（调用方 device_detail 之后还要渲染）。
pub(super) fn device_card(ctx: &Ctx<'_>, device: &Device) -> anyhow::Result<Value> {
    let now = factory_now();
    let mut db = ctx.db()?;
    let mut args = SqlArgs::new();
    let sql = format!(
        "SELECT transferred_at, from_division, from_team, to_division, to_team, transferred_by, reason FROM device_transfers \
         WHERE device_id={} ORDER BY id DESC",
        args.push(device.id)
    );
    let transfers = query_json_pg(&mut *db, &sql, &args)?;
    let mut args = SqlArgs::new();
    let sql = format!(
        "SELECT id, division, granted_by, granted_at, revoked_by, revoked_at FROM device_history_grants WHERE device_id={} ORDER BY id DESC",
        args.push(device.id)
    );
    let grants = query_json_pg(&mut *db, &sql, &args)?;
    Ok(json!({
        "pilot_tag": pilot::pg::pilot_tag_of(&mut *db, device.id)?,
        "pilot_tag_max": PILOT_TAG_MAX_CHARS,
        "active_waiver": plate_waivers::pg::active_waiver(&mut *db, device.id, &now)?,
        "waivers": plate_waivers::pg::waivers_of(&mut *db, device.id)?,
        "waiver_max_days": PLATE_WAIVER_MAX_DAYS,
        "waiver_day_options": (1..=PLATE_WAIVER_MAX_DAYS).collect::<Vec<_>>(),
        "transfers": transfers,
        "grants": grants,
        "known_divisions": known_divisions(&mut *db)?,
    }))
}

/// 设备详情页上本块的四个动作：先查权限，处理完渲染回设备详情页并当场给结果。
fn device_action(ctx: &Ctx<'_>, req: &Req, device: Device, action: &str) -> PageResult {
    let permission = match action {
        "plate-waiver" => "set_plate_waiver",
        "pilot-tag" => "manage_pilot",
        "transfer" => "transfer_device",
        _ => "grant_device_history",
    };
    if !ctx.account.can(permission) {
        return Ok(ctx.forbidden());
    }
    let who = actor(ctx);
    let now = factory_now();
    // 表单先取好（事务体可能重跑，里面只做库内动作）；业务函数在事务第一步锁这台设备、锁下重读再判
    let (revoke_id, days, reason, note) =
        (req.f("revoke").parse::<i64>().ok(), req.f("days").parse::<i64>().unwrap_or_default(), req.f("reason"), req.f("note"));
    let (pilot_tag, to_division, to_team, division) = (req.f("pilot_tag"), req.f("to_division"), req.f("to_team"), req.f("division"));
    let outcome: anyhow::Result<String> = ctx.write("设备身份与试点动作", |tx| match action {
        "plate-waiver" => {
            if let Some(waiver_id) = revoke_id {
                plate_waivers::pg::revoke_waiver(tx, &device, waiver_id, &who, &note, &now)?;
                return Ok("已撤销铭牌豁免：之后提交的记录铭牌编号读不清重新按标红处理".into());
            }
            plate_waivers::pg::set_waiver(tx, &device, days, &reason, &who, &now)?;
            Ok(format!("已设铭牌损毁豁免 {days} 天：期间铭牌编号读不清只提示、不标红；指纹查重、拍摄时间、错拍他机等校验照旧；到期自动恢复"))
        }
        "pilot-tag" => Ok(match pilot::pg::set_pilot_tag(tx, &device, &pilot_tag, &who)? {
            Some(tag) => format!("{} 试点标签已设为「{tag}」", device.code),
            None => format!("{} 已移出试点", device.code),
        }),
        "transfer" => {
            pilot::pg::transfer_device(tx, &device, &to_division, &to_team, &reason, &who)?;
            let team = if to_team.is_empty() { String::new() } else { format!("/{to_team}") };
            Ok(format!("{} 已调拨到 {to_division}{team}；调拨前的记录仍记在原事业部名下", device.code))
        }
        _ => {
            if let Some(grant_id) = revoke_id {
                let division = pilot::pg::revoke_history_grant(tx, &device, grant_id, &who)?;
                return Ok(format!("已撤销 {division} 查看 {} 调拨前历史的授权", device.code));
            }
            pilot::pg::grant_history(tx, &device, &division, &who)?;
            Ok(format!("已授权 {division} 查看 {} 调拨前的历史记录", device.code))
        }
    });
    // 被规则拒绝（或已被别人处理）时事务已整体回滚，文字当场显示（同 SQLite 版口径）
    let flash = match outcome {
        Ok(text) => ("ok", text),
        Err(error) => ("error", format!("未生效：{error}")),
    };
    let device = crate::devices::pg::get_device(&mut *ctx.db()?, device.id)?.unwrap_or(device);
    if !ctx.account.can_see_division(&device.division) {
        // 设备员把设备调出了自己的事业部（设备员本无调拨权限，防御）：结果提示给在消息页上，不再展示已不在范围内的设备
        return Ok(ctx.message(axum::http::StatusCode::OK, "已处理", &flash.1));
    }
    super::device_detail(ctx, device, Some(flash))
}

// ---------------------------------------------------------------------------------------------
// 试点纸电双轨对账（#11 第 8 条）
// ---------------------------------------------------------------------------------------------

/// 对账页：上传表单 + 历次对账。
fn pilot_page(ctx: &Ctx<'_>, flash: Option<(&'static str, String)>) -> PageResult {
    if !ctx.account.can("pilot_reconcile") {
        return Ok(ctx.forbidden());
    }
    let mut db = ctx.db()?;
    let runs: Vec<Value> = query_json_pg(
        &mut *db,
        &format!(
            "SELECT id, scope_text, first_day, last_day, COALESCE(filename, '') AS filename, created_by, created_at, summary_json \
             FROM pilot_reconciliations ORDER BY id DESC LIMIT {RECENT_RUNS_LIMIT}"
        ),
        &SqlArgs::new(),
    )?
    .into_iter()
    .map(|mut row| {
        let summary: pilot::Summary = serde_json::from_str(&super::text_of(&row, "summary_json")).unwrap_or_default();
        let counts: Vec<i64> = CATEGORIES.iter().map(|c| summary.get(*c).copied().unwrap_or_default()).collect();
        super::put(&mut row, "counts", json!(counts));
        row
    })
    .collect();
    let tags = pilot::pg::pilot_tags(&mut *db)?;
    drop(db);
    let data = json!({
        "tags": tags, "runs": runs, "categories": CATEGORIES,
        "today": factory_now().date_naive().to_string(), "max_days": MAX_RECONCILE_DAYS,
    });
    Ok(ctx.render("pilot.html", data, flash))
}

/// 上传纸表登记 → 对账 → 存结果，渲染结果页并当场提示（纸表里没参与对账的行一并列出）。
fn pilot_submit(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    if !ctx.account.can("pilot_reconcile") {
        return Ok(ctx.forbidden());
    }
    let tag = req.f("pilot_tag");
    let (Some(first_day), Some(last_day)) = (parse_date(&req.f("first_day")), parse_date(&req.f("last_day"))) else {
        return pilot_page(ctx, Some(("error", "请填对日期范围".into())));
    };
    if last_day < first_day {
        return pilot_page(ctx, Some(("error", "请填对日期范围".into())));
    }
    let Some((filename, data)) = req.file("file") else {
        return pilot_page(ctx, Some(("error", "请上传纸表登记 Excel".into())));
    };
    // 对账范围：账号范围内的在用设备；选了试点标签再按标签圈定
    // 对账只读：取数与计算都不开写事务，只有最后存结果是一个短写事务
    let mut db = ctx.db()?;
    let mut devices = reporting::pg::visible_devices(&mut *db, &Scope::of_account(&ctx.account))?;
    let scope_text = if tag.is_empty() {
        "全厂（全部设备）".to_string()
    } else {
        let tagged = pilot::pg::devices_with_tag(&mut *db, &tag)?;
        devices.retain(|d| tagged.contains(&d.id));
        format!("试点标签「{tag}」")
    };
    if devices.is_empty() {
        drop(db);
        return pilot_page(ctx, Some(("error", format!("{scope_text} 下没有设备"))));
    }
    let (paper, problems) = match pilot::parse_paper_sheet(data) {
        Ok(parsed) => parsed,
        Err(problem) => {
            drop(db);
            return pilot_page(ctx, Some(("error", format!("未对账：{problem}"))));
        }
    };
    let unmatched = pilot::unmatched_paper_codes(&paper, &devices);
    let reconciled = pilot::pg::reconcile(&mut *db, devices, first_day, last_day, &paper, &factory_now());
    drop(db);
    let (summary, rows) = match reconciled {
        Ok(result) => result,
        // 范围超限等对账口径问题当场提示；库错误等意外照常交给 route 转 500
        Err(error) => {
            let problem = error.downcast::<pilot::PaperSheetProblem>()?;
            return pilot_page(ctx, Some(("error", format!("未对账：{problem}"))));
        }
    };
    let filename = filename.rsplit(['/', '\\']).next().unwrap_or(filename).to_string();
    let who = actor(ctx);
    let run_id = ctx.write("保存纸电双轨对账", |tx| pilot::pg::save_run(tx, &scope_text, first_day, last_day, &filename, &summary, &rows, &who))?;
    let flash = if problems.is_empty() && unmatched.is_empty() {
        ("ok", format!("已完成对账 #{run_id}（考核以纸表为准；下面列出纸表与系统的差异）"))
    } else {
        let mut notes: Vec<String> = problems.iter().take(PROBLEM_PREVIEW_LIMIT).cloned().collect();
        if !unmatched.is_empty() {
            let shown: Vec<&str> = unmatched.iter().take(UNMATCHED_PREVIEW_LIMIT).map(String::as_str).collect();
            notes.push(format!("不在对账范围的编号：{}", shown.join("、")));
        }
        let more = if problems.len() > PROBLEM_PREVIEW_LIMIT { "…" } else { "" };
        ("warn", format!("已完成对账 #{run_id}；纸表里有些行没有参与对账：{}{more}", notes.join("；")))
    };
    pilot_run(ctx, req, run_id, Some(flash))
}

/// URL 查询参数的百分号编码（中文类别名放进筛选链接用）。
fn percent(text: &str) -> String {
    text.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

/// 一次对账的结果：默认只列差异三类，?category= 看某一类。
fn pilot_run(ctx: &Ctx<'_>, req: &Req, run_id: i64, flash: Option<(&'static str, String)>) -> PageResult {
    if !ctx.account.can("pilot_reconcile") {
        return Ok(ctx.forbidden());
    }
    let Some((run, summary, rows)) = pilot::pg::load_run(&mut *ctx.db()?, run_id)? else { return Ok(ctx.not_found()) };
    // 结果页从上传动作直接渲染时，表单里的字段不是筛选条件，只认查询串
    let only = req.q("category").filter(|c| CATEGORIES.contains(c)).unwrap_or_default().to_string();
    let shown: Vec<Value> = rows
        .iter()
        .filter(|row| if only.is_empty() { DISCREPANCIES.contains(&row.category.as_str()) } else { row.category == only })
        .map(|row| {
            let mut value = json!(row);
            super::put(&mut value, "shift_name", json!(Shift::from_key(&row.shift_key).map(|s| s.name()).unwrap_or("")));
            super::put(&mut value, "discrepancy", json!(DISCREPANCIES.contains(&row.category.as_str())));
            value
        })
        .collect();
    let counts: Vec<Value> = CATEGORIES
        .iter()
        .map(|c| {
            let count = summary.get(*c).copied().unwrap_or_default();
            json!({"name": c, "count": count, "red": DISCREPANCIES.contains(c) && count > 0, "href": format!("/pilot/{run_id}?category={}", percent(c))})
        })
        .collect();
    let data = json!({"run": run, "counts": counts, "rows": shown, "only": only});
    Ok(ctx.render("pilot_run.html", data, flash))
}

/// 并行验收报告导出（Excel）：先记导出审计（#11 第 1 条），写入成功后才交出文件。
fn pilot_report(ctx: &Ctx<'_>, run_id: i64) -> PageResult {
    if !ctx.account.can("pilot_reconcile") {
        return Ok(ctx.forbidden());
    }
    let Some((run, summary, rows)) = pilot::pg::load_run(&mut *ctx.db()?, run_id)? else { return Ok(ctx.not_found()) };
    let data = pilot::report_workbook(&run, &summary, &rows)?;
    let filename = format!("试点纸电对账-{run_id}-{}至{}.xlsx", run.first_day, run.last_day);
    // 先记导出审计（短写事务），记成功才交文件
    let (who, scope) = (actor(ctx), format!("{}；{}~{}；对账 {run_id}", run.scope_text, run.first_day, run.last_day));
    ctx.write("试点对账报告导出审计", |tx| {
        Ok(crate::audit_trail::pg::record_export(tx, &who, EXPORT_PILOT_REPORT, &scope, rows.len() as i64, "条设备×班次", Some(&filename))?)
    })?;
    Ok(bytes("application/vnd.openxmlformats-officedocument.spreadsheetml.sheet", data, Some(&filename)))
}
