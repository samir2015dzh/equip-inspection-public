//! 「点检月汇总包」与「期后修订单」管理端页面（主系统，内网；业务规格 第 7、10 条，#4 第 2 条⑥、第 5 条；#20 三期第 3 块）。
//!
//! 在双端架构里的位置：只做「取数 → 交给模板」与「校验表单 → 调 monthly_package 的业务函数 → 当场在本页顶部给结果」。
//!   - /monthly（权限 monthly_package：管理员、设备部门）：列出各点检月各版本与期后调整；手动补出（只限已封账但还没出包、
//!     或有期后调整待出修订版的点检月——未封账的不出包，汇总包 = 封账归档件，与 Python views_monitoring.monthly 同口径）；
//!     封账版 v1 与后台同一道摆渡到齐检查（#24，monthly_package::month_settlement）：还在等的不出，当场说明在等什么，
//!     页面也把上一点检月「已封账、封账版等摆渡到齐」的状态挂在列表上方；
//!   - /monthly/download/<截止月>[?version=N]：下载最新版或指定版本；先记导出审计（#11 第 1 条），记上了才交文件；
//!   - /records/<编号>/revise（权限 post_close_revision：管理员、设备部门）：期后修订单——已封账点检月的记录只能走这里改，
//!     原因必填，生成修订版本并留痕（只追加），该月汇总包随后出修订版。事业部范围外的记录一律 404。
//! 路由挂点：pages::route 先依次问三期各块的 `route`，返回 None 表示该请求不归本块，再走一二期路由。
//!
//! 接 PostgreSQL（工单 #43）：列表、到齐检查、记录与修订单只读，用 `ctx.db()` 不开写事务；
//! 手动补出登记成后台报表任务（#43 第 5 条，`report_jobs::handlers`；出包由 `monthly_package::pg::generate_monthly_package` 做：先在只读的可重复读事务里取数、生成工作簿写 .part，
//! 再开短写事务登记版本，提交后才把 .part 改成正式文件——事务体里不做文件动作，被重跑也不留残件；同月同版两边同时出只成一份）；
//! 下载先 `ctx.write` 记导出审计，提交成功才交文件；期后修订单走 `monthly_package::pg::submit_post_close_revision`
//! （一个短写事务：锁设备、锁下重读底版仍是当前版，两人同时修订同一版只成一份，后到的被拒）。

use super::{Ctx, PageResult, Req, actor, bytes, query_json_pg};
use crate::corrections::CorrectionRefused;
use crate::monthly_package::{self, WantedItem};
use crate::scope::pg::SqlArgs;
use ei_core::calendar::{InspectionMonth, factory_now, inspection_month_of, parse_date};
use ei_core::item_rules::Status;
use serde_json::{Value, json};
use std::collections::HashMap;

/// 本块页面模板（文件名, 内容）；由 web::AppState::new 统一注册。
pub(super) const TEMPLATES: &[(&str, &str)] = &[
    ("monthly.html", include_str!("../../templates/monthly.html")),
    ("monthly_revise.html", include_str!("../../templates/monthly_revise.html")),
];

/// 本块路由：不归本块返回 None。
pub(super) fn route(ctx: &Ctx<'_>, req: &Req, segments: &[&str], post: bool) -> Option<PageResult> {
    let id = |index: usize| segments.get(index).and_then(|s| s.parse::<i64>().ok());
    Some(match (post, segments) {
        (false, ["monthly"]) => monthly_page(ctx, None),
        (true, ["monthly"]) => monthly_generate(ctx, req),
        (false, ["monthly", "download", file_label]) => monthly_download(ctx, req, file_label),
        (_, ["records", _, "revise"]) => match id(1) {
            Some(submission_id) => revise(ctx, req, submission_id, post),
            None => Ok(ctx.not_found()),
        },
        _ => return None,
    })
}

/// 页面顶部提示（种类 ok/error/warn, 文字）。
type Flash = Option<(&'static str, String)>;

fn monthly_page(ctx: &Ctx<'_>, flash: Flash) -> PageResult {
    if !ctx.account.can("monthly_package") {
        return Ok(ctx.forbidden());
    }
    // 连接借用只在取数这一段：渲染（导航条状态）还要再借
    let mut guard = ctx.db()?;
    let db = &mut *guard;
    let none = SqlArgs::new();
    let mut packages = query_json_pg(db, "SELECT * FROM monthly_packages ORDER BY month_label COLLATE \"C\" DESC", &none)?;
    let mut files: HashMap<String, Vec<Value>> = HashMap::new();
    for row in query_json_pg(db, "SELECT * FROM monthly_package_files ORDER BY version", &none)? {
        files.entry(row["month_label"].as_str().unwrap_or_default().to_string()).or_default().push(row);
    }
    for package in &mut packages {
        let label = package["month_label"].as_str().unwrap_or_default().to_string();
        let adjustments = monthly_package::pg::month_adjustments(db, &label)?;
        package["file_label"] = json!(monthly_package::month_of_label(&label).map(|m| m.file_label()));
        package["files"] = json!(files.remove(&label).unwrap_or_default());
        package["adjustments"] = json!(adjustments);
    }
    let now = factory_now();
    let today = now.date_naive();
    let previous = monthly_package::previous_inspection_month(today);
    // 上一点检月已封账但封账版还没出：说明在等什么（#24，与后台同一道检查；只读，不占写锁）
    let waiting = if monthly_package::is_month_sealed(previous.last_day, &now)
        && !packages.iter().any(|p| p["month_label"].as_str() == Some(previous.label().as_str()))
    {
        match monthly_package::pg::month_settlement(ctx.config(), db, &previous, &now)? {
            monthly_package::Settlement::Waiting(reason) => Some(reason),
            monthly_package::Settlement::Ready => None,
        }
    } else {
        None
    };
    drop(guard);
    let data = json!({
        "packages": packages,
        "today": today.to_string(),
        "previous_month": previous.label(),
        "package_hour": monthly_package::package_hour(),
        "waiting": waiting,
    });
    Ok(ctx.render("monthly.html", data, flash))
}

/// 手动补出（与 Python 同口径）：未封账的不出；已是最新版且没有新的期后调整的不重复出；其余出下一版。
fn monthly_generate(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    if !ctx.account.can("monthly_package") {
        return Ok(ctx.forbidden());
    }
    let now = factory_now();
    let anchor = parse_date(&req.f("date")).unwrap_or(now.date_naive());
    let month: InspectionMonth = inspection_month_of(anchor);
    let label = month.label();
    let existing: Option<(i64, bool)> = ctx
        .db()?
        .query_opt("SELECT version, stale FROM monthly_packages WHERE month_label=$1", &[&label])?
        .map(|r| -> anyhow::Result<(i64, bool)> { Ok((r.try_get(0)?, r.try_get::<_, i64>(1)? != 0)) })
        .transpose()?;
    let sealed = monthly_package::is_month_sealed(month.last_day, &now);
    // 还没出过封账版时才做到齐检查（只读；连接借用当场放回，后面生成还要借）
    let waiting = match (sealed, existing) {
        (true, None) => match monthly_package::pg::month_settlement(ctx.config(), &mut *ctx.db()?, &month, &now)? {
            monthly_package::Settlement::Waiting(reason) => Some(reason),
            monthly_package::Settlement::Ready => None,
        },
        _ => None,
    };
    let flash = if !sealed {
        (
            "error",
            format!(
                "点检月 {label} 还没封账（{} 封账），暂不生成汇总包；进行中的数据请看点检月矩阵与月报",
                monthly_package::month_sealed_at(&month).format("%m-%d %H:%M")
            ),
        )
    } else if let Some((version, false)) = existing {
        ("warn", format!("点检月 {label} 已是最新版 v{version}，没有新的期后调整"))
    } else if let Some(reason) = waiting {
        // 封账版 v1 与后台同一道检查（#24）：摆渡数据没到齐时手动也不出，免得出一份漏检偏少的封账版
        ("warn", format!("点检月 {label} 的封账版要等摆渡数据到齐才出：{reason}。上一点检月到齐后后台会自动生成，更早的月份到齐后再来补出"))
    } else {
        // 生成是重活，在后台报表车道做（#43 第 5 条，`report_jobs::handlers`）：登记任务、跳到任务页；
        // 后台执行时按那时的库再查一遍封账、已是最新、摆渡到齐，排队期间后台已出过的不重复出
        let params = json!({"month": month.file_label(), "actor": actor(ctx), "back": "/monthly", "back_label": "回到点检月汇总包"});
        return super::pages_report_jobs::enqueue(ctx, crate::report_jobs::TASK_REPORT_MONTHLY_RESEND, params, &format!("补出点检月汇总包：{label}"));
    };
    monthly_page(ctx, Some(flash))
}

/// 下载：先记导出审计（#11 第 1 条：汇总包是全厂批量数据，下载强制记审计），写入成功后才交出文件。
fn monthly_download(ctx: &Ctx<'_>, req: &Req, file_label: &str) -> PageResult {
    if !ctx.account.can("monthly_package") {
        return Ok(ctx.forbidden());
    }
    let Some(month) = InspectionMonth::from_file_label(file_label) else { return Ok(ctx.not_found()) };
    let label = month.label();
    let wanted_version = req.q("version").and_then(|v| v.parse::<i64>().ok());
    let row: Option<(String, i64)> = {
        let db = &mut *ctx.db()?;
        let found = match wanted_version {
            Some(version) => db.query_opt("SELECT filename, version FROM monthly_package_files WHERE month_label=$1 AND version=$2", &[&label, &version])?,
            None => db.query_opt("SELECT filename, version FROM monthly_packages WHERE month_label=$1", &[&label])?,
        };
        found.map(|r| -> anyhow::Result<(String, i64)> { Ok((r.try_get(0)?, r.try_get(1)?)) }).transpose()?
    };
    let Some((filename, version)) = row else { return Ok(ctx.not_found()) };
    let Ok(data) = std::fs::read(monthly_package::monthly_dir(ctx.config()).join(&filename)) else { return Ok(ctx.not_found()) };
    // 先记导出审计（短写事务），提交成功才交文件
    let (who, scope) = (actor(ctx), format!("全厂；点检月 {label}；v{version}"));
    ctx.write("点检月汇总包下载审计", |tx| {
        Ok(crate::audit_trail::pg::record_export(tx, &who, crate::audit_trail::EXPORT_MONTHLY_PACKAGE, &scope, 1, "个汇总包", Some(&filename))?)
    })?;
    Ok(bytes("application/vnd.openxmlformats-officedocument.spreadsheetml.sheet", data, Some(&filename)))
}

/// 期后修订单：GET 显示表单，POST 提交。只认当前账号范围内的记录（越权 404）。
fn revise(ctx: &Ctx<'_>, req: &Req, submission_id: i64, post: bool) -> PageResult {
    if !ctx.account.can("post_close_revision") {
        return Ok(ctx.forbidden());
    }
    let Some(record) = load_record(ctx, submission_id)? else { return Ok(ctx.not_found()) };
    if !post {
        return revise_page(ctx, record, submission_id, None);
    }
    let items = query_json_pg(&mut *ctx.db()?, "SELECT item_id, value, note FROM submission_items WHERE submission_id=$1 AND item_id IS NOT NULL", &id_arg(submission_id))?;
    let form = |key: String| req.form.iter().find(|(k, _)| *k == key).map(|(_, v)| v.trim().to_string());
    let mut wanted = HashMap::new();
    for item in &items {
        let Some(item_id) = item["item_id"].as_i64() else { continue };
        let status = if form(format!("status_{item_id}")).as_deref() == Some("abnormal") { Status::Abnormal } else { Status::Normal };
        let value = form(format!("value_{item_id}")).unwrap_or_else(|| item["value"].as_str().unwrap_or_default().to_string());
        let note = form(format!("note_{item_id}")).unwrap_or_else(|| item["note"].as_str().unwrap_or_default().to_string());
        wanted.insert(item_id, WantedItem { status, value, note });
    }
    // 一个短写事务（内部走 pg::write_tx）：锁设备 → 锁下重读底版 → 生成修订版本 → 登记修订单
    let (reason, who) = (req.f("reason"), actor(ctx));
    let outcome = monthly_package::pg::submit_post_close_revision(&mut *ctx.db()?, submission_id, &wanted, &reason, &who, &factory_now());
    match outcome {
        Ok(revision_id) => {
            let new_id: i64 = ctx.db()?.query_one("SELECT revised_submission_id FROM post_close_revisions WHERE id=$1", &[&revision_id])?.try_get(0)?;
            let record = load_record(ctx, new_id)?.unwrap_or(record);
            let text = format!("期后修订单 #{revision_id} 已生效：记录生成了修订版本，该点检月汇总包将出修订版（附期后调整说明），封账版保留");
            revise_page(ctx, record, new_id, Some(("ok", text)))
        }
        Err(error) => match error.downcast::<CorrectionRefused>() {
            Ok(refused) => revise_page(ctx, record, submission_id, Some(("error", format!("未修订：{}", refused.0)))),
            Err(other) => Err(other),
        },
    }
}

/// 取记录（带设备编号名称）；不存在或不在当前账号事业部范围内返回 None（页面回 404）。
fn load_record(ctx: &Ctx<'_>, submission_id: i64) -> anyhow::Result<Option<Value>> {
    let row = query_json_pg(
        &mut *ctx.db()?,
        "SELECT s.id, s.biz_date, s.shift_key, s.version, s.record_state, s.signer, s.division, d.code, d.name FROM submissions s \
         JOIN devices d ON d.id=s.device_id WHERE s.id=$1",
        &id_arg(submission_id),
    )?
    .into_iter()
    .next();
    Ok(row.filter(|r| ctx.account.can_see_division(r["division"].as_str().unwrap_or_default())))
}

fn revise_page(ctx: &Ctx<'_>, mut record: Value, submission_id: i64, flash: Flash) -> PageResult {
    let now = factory_now();
    let day = parse_date(record["biz_date"].as_str().unwrap_or_default());
    let sealed = day.is_some_and(|d| monthly_package::is_month_sealed(d, &now));
    record["shift_name"] = json!(ei_core::calendar::Shift::from_key(record["shift_key"].as_str().unwrap_or_default()).map(|s| s.name()));
    record["month_label"] = json!(day.map(|d| inspection_month_of(d).label()));
    let (items, revisions) = {
        let db = &mut *ctx.db()?;
        let items = query_json_pg(db, "SELECT item_id, item_name, status, value, note FROM submission_items WHERE submission_id=$1 ORDER BY id", &id_arg(submission_id))?;
        let revisions = query_json_pg(
            db,
            "SELECT r.* FROM post_close_revisions r JOIN submissions s ON s.id=r.submission_id JOIN submissions c ON c.id=$1 \
             WHERE s.device_id=c.device_id AND s.biz_date=c.biz_date AND s.shift_key=c.shift_key ORDER BY r.id",
            &id_arg(submission_id),
        )?;
        (items, revisions)
    };
    let data = json!({"s": record, "items": items, "sealed": sealed, "revisions": revisions});
    Ok(ctx.render("monthly_revise.html", data, flash))
}

/// 只有一个记录编号参数的查询参数表（$1）。
fn id_arg(id: i64) -> SqlArgs {
    let mut args = SqlArgs::new();
    args.push(id);
    args
}
