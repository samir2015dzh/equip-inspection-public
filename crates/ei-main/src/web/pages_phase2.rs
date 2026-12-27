//! #19 二期的管理端页面（主系统，内网）：二维码标签打印、设备停用与停用恢复、API 令牌管理、备份与恢复。
//!
//! 在双端架构里的位置：pages.rs 的子模块，复用其路由框架与小工具（取数转 JSON、范围过滤、留痕操作人名）；
//! 业务规则不在这里写——标签排版在 labels，令牌在 api_tokens，备份恢复在 backup / restore，设备档案在 devices。
//!
//! 授权口径：
//!   - 标签打印/补打与令牌作废重发：manage_qr_codes（设备员管本事业部，越权 404；#6 第 3 条）；
//!   - 设备停用：maintain_device_list；停用恢复：restore_device（管理员，#11 第 7 条）；
//!   - API 令牌：manage_api_tokens（管理员，#5）；备份与恢复：manage_backup（管理员，#7 第 6 条：设备员与设备部门看不到入口）。
//! 易用性：动作结果在动作所在页面顶部当场呈现；备份页在有请求排队/执行时自动刷新，进度与结果当场可见。
//!
//! 存储（工单 #43）：业务库读走 `ctx.db()`，写一律 `ctx.write`（事务体可能重跑，里面只做库内动作）；
//! 停用与停用恢复动设备档案与事件链，事务第一步锁这台设备（写操作规矩三）。备份车道的操作库（backup_ops）不在本次改接范围，照旧。

use super::{Ctx, Flash, PageResult, Req, actor, query_json_pg, scope_pg, visible_devices_pg, visible_divisions_pg, with_device_pg};
use crate::backup;
use crate::devices::{self, Device};
use crate::labels::{self, LabelDevice};
use crate::scope::Scope;
use crate::scope::pg::SqlArgs;
use axum::http::StatusCode;
use ei_core::calendar::factory_now;
use serde_json::{Value, json};

/// 写一条操作留痕（单独的短写事务；用于库外动作——如备份车道操作库——做完之后补记）。
fn audit(ctx: &Ctx<'_>, action: &str, detail: &str) -> anyhow::Result<()> {
    let who = actor(ctx);
    ctx.write("操作留痕", |tx| crate::store::pg::audit(tx, &who, action, detail))
}

/// 打印标签留痕里最多列出的设备编号个数：按事业部批量打印一次可能上百台，全列会把留痕页一个单元格撑到上千字；
/// 张数与打印范围完整记下，具体是哪些设备可按范围在设备名单里复原。
const AUDIT_LABEL_CODES_SHOWN: usize = 20;
/// 「API 令牌」页显示最近多少条调用审计（#5：管理员页面看最近 100 条，完整记录在库表 api_access_log）。
const API_AUDIT_SHOWN: i64 = 100;
/// 备份页显示的备份点、请求、恢复留痕条数。
const BACKUP_RUNS_SHOWN: i64 = 200;
const BACKUP_REQUESTS_SHOWN: i64 = 20;
const RESTORES_SHOWN: i64 = 20;

/// 二维码里写的采集端填表地址（只含随机令牌，业务规格「其他已讨论要点」）。
pub(super) fn fill_url(ctx: &Ctx<'_>, device: &Device) -> String {
    format!("{}/f/{}", ctx.config().collector_public_url.trim_end_matches('/'), device.qr_token)
}

// ---------------------------------------------------------------------------------------------
// 二维码标签打印（#6 第 2 条）
// ---------------------------------------------------------------------------------------------

/// 打印页上勾选的设备编号（可多个）。
fn picked_ids(req: &Req) -> Vec<i64> {
    req.query.iter().filter(|(key, _)| key == "device_ids").filter_map(|(_, value)| value.parse().ok()).collect()
}

/// 按页面参数挑要打印的设备（只在当前账号范围内、不含已停用设备）。返回 Ok((设备, 问题提示))；越权返回 Err(404 页)。
/// 参数：device_id 单台补打；否则 division（空 = 范围内全部）+ team（空 = 全部班组，「（未分班组）」即没有班组的设备），
/// 再加 device_ids（可多个，只打勾选的）。
fn label_devices(ctx: &Ctx<'_>, req: &Req) -> anyhow::Result<Result<(Vec<Device>, Option<String>), axum::response::Response>> {
    if let Some(device_id) = req.q("device_id").and_then(|v| v.parse::<i64>().ok()) {
        return Ok(match devices::pg::get_device(&mut *ctx.db()?, device_id)? {
            Some(device) if ctx.account.can_see_division(&device.division) => {
                if device.retired_at.is_some() {
                    let text = format!("{} 已停用（报废），不再打印标签", device.code);
                    Ok((Vec::new(), Some(text)))
                } else {
                    Ok((vec![device], None))
                }
            }
            _ => Err(ctx.not_found()),
        });
    }
    let division = req.q("division").unwrap_or_default().to_string();
    let team = req.q("team").unwrap_or_default().to_string();
    if !division.is_empty() && !ctx.account.can_see_division(&division) {
        return Ok(Err(ctx.not_found())); // 设备员指定别的事业部：服务端拒绝（#6 第 3 条）
    }
    let chosen: Vec<Device> = visible_devices_pg(ctx)?
        .into_iter()
        .filter(|d| division.is_empty() || d.division == division)
        .filter(|d| team.is_empty() || (team == labels::NO_TEAM && d.team.is_empty()) || d.team == team)
        .collect();
    // 勾选了几台就只打这几台（#88 ⑤）；没勾是打范围内全部。勾的不在范围内的按没勾算，全都不在时下面报「没有可打印的」
    let picked = picked_ids(req);
    let chosen: Vec<Device> = if picked.is_empty() { chosen } else { chosen.into_iter().filter(|d| picked.contains(&d.id)).collect() };
    let problem = chosen.is_empty().then(|| "所选范围内没有可打印标签的设备".to_string());
    Ok(Ok((chosen, problem)))
}

fn to_label(ctx: &Ctx<'_>, device: &Device) -> LabelDevice {
    LabelDevice { code: device.code.clone(), name: device.name.clone(), division: device.division.clone(), team: device.team.clone(), fill_url: fill_url(ctx, device) }
}

/// 标签打印页：选范围 → 预览分组 → 按纸张版式下载 PDF 打印。单台补打（设备详情页跳来）与按事业部/班组批量打印共用本页。
pub(super) fn labels_page(ctx: &Ctx<'_>, req: &Req, flash: Flash) -> PageResult {
    if !ctx.account.can("manage_qr_codes") {
        return Ok(ctx.forbidden());
    }
    let (chosen, problem) = match label_devices(ctx, req)? {
        Ok(found) => found,
        Err(response) => return Ok(response),
    };
    let label_list: Vec<LabelDevice> = chosen.iter().map(|d| to_label(ctx, d)).collect();
    let groups: Vec<Value> = labels::group_devices(&label_list)
        .into_iter()
        .map(|((division, team), rows)| json!({"division": division, "team": team, "codes": rows.iter().map(|d| format!("{} {}", d.code, d.name)).collect::<Vec<_>>()}))
        .collect();
    let mut args = SqlArgs::new();
    let clause = scope_pg(ctx, "division", &mut args);
    let teams = query_json_pg(
        &mut *ctx.db()?,
        &format!("SELECT division, team FROM devices WHERE retired_at IS NULL{clause} GROUP BY division, team ORDER BY division, team"),
        &args,
    )?;
    let divisions: Vec<String> = {
        let mut list: Vec<String> = teams.iter().filter_map(|t| t["division"].as_str().map(str::to_string)).collect();
        list.dedup();
        list
    };
    let query: Vec<(String, String)> =
        req.query.iter().filter(|(k, v)| ["device_id", "division", "team"].contains(&k.as_str()) && !v.is_empty()).cloned().collect();
    let query_text = query.iter().map(|(k, v)| format!("{k}={}", super::paging::percent(v))).collect::<Vec<_>>().join("&");
    let layouts: Vec<Value> = labels::LAYOUTS.iter().map(|l| json!({"key": l.key, "name": l.name, "sheet": l.sheet})).collect();
    let data = json!({
        "groups": groups, "problem": problem, "layouts": layouts, "default_layout": labels::DEFAULT_LAYOUT, "divisions": divisions, "teams": teams,
        "picker": super::device_picker(&chosen, &[], |d| d.team.clone()),
        "single": req.q("device_id"), "no_team": labels::NO_TEAM, "selected_division": req.q("division").unwrap_or_default(),
        "selected_team": req.q("team").unwrap_or_default(), "query_text": query_text, "count": chosen.len(),
        "collector_url": ctx.config().collector_public_url,
    });
    Ok(ctx.render("labels.html", data, flash))
}

/// 标签 PDF：layout 选纸张版式，start_cell 为 A4 纸从第几格开始打（从 1 数，跳过已用格；热敏纸忽略），
/// no_checklist=1 不要每组的张贴核对单。排版生成在后台报表车道做（#43 第 5 条，`report_jobs::handlers`），
/// 这里按当前账号范围选好设备、登记任务、跳到任务页；打印留痕与导出审计（操作人、时间、范围、张数，#11 第 1 条）
/// 在下载 PDF 那一刻同一个短写事务里记，记上了才交文件。
pub(super) fn labels_pdf(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    if !ctx.account.can("manage_qr_codes") {
        return Ok(ctx.forbidden());
    }
    let (chosen, problem) = match label_devices(ctx, req)? {
        Ok(found) => found,
        Err(response) => return Ok(response),
    };
    if let Some(problem) = problem {
        return labels_page(ctx, req, Some(("error", problem)));
    }
    let layout = labels::layout_of(req.q("layout").unwrap_or(labels::DEFAULT_LAYOUT));
    let start_cell = req.q("start_cell").and_then(|v| v.parse::<usize>().ok()).unwrap_or(1).max(1);
    let printed_on = factory_now().format("%Y-%m-%d").to_string(); // 厂区日期（显式时区），不取本机时区
    let scope = if chosen.len() == 1 {
        chosen[0].code.clone()
    } else if !picked_ids(req).is_empty() {
        format!("勾选{}台", chosen.len())
    } else {
        req.q("team").or(req.q("division")).unwrap_or("全部").to_string()
    };
    let codes: Vec<&str> = chosen.iter().take(AUDIT_LABEL_CODES_SHOWN).map(|d| d.code.as_str()).collect();
    let more = if chosen.len() > AUDIT_LABEL_CODES_SHOWN { "…" } else { "" };
    let audit_detail = format!("{} 张（{}，范围：{scope}，账号范围：{}）：{}{more}", chosen.len(), layout.name, ctx.account.scope_text(), codes.join("、"));
    let export_scope = format!("{}；范围：{scope}；版式：{}；{}{more}", ctx.account.scope_text(), layout.name, codes.join("、"));
    let mut divisions: Vec<&str> = chosen.iter().map(|d| d.division.as_str()).collect();
    divisions.sort_unstable();
    divisions.dedup();
    let back = match req.q("device_id") {
        Some(id) => format!("/labels?device_id={id}"),
        None => "/labels".to_string(),
    };
    let params = json!({
        "device_ids": chosen.iter().map(|d| d.id).collect::<Vec<_>>(), "layout": layout.key, "start_cell": start_cell,
        "checklist": req.q("no_checklist") != Some("1"), "printed_on": printed_on, "scope": scope,
        "divisions": divisions, "back": back, "back_label": "回到标签打印",
        "audit": {
            "export_kind": crate::audit_trail::EXPORT_LABELS, "scope": export_scope, "rows": chosen.len(), "unit": "张标签",
            "action": "打印二维码标签", "detail": audit_detail,
        },
    });
    super::pages_report_jobs::enqueue(ctx, crate::report_jobs::TASK_REPORT_LABEL_PDF, params, &format!("二维码标签：{scope}，{} 张（{}）", chosen.len(), layout.name))
}

// ---------------------------------------------------------------------------------------------
// 设备停用（#4 第 8 条）与停用恢复（#11 第 7 条）
// ---------------------------------------------------------------------------------------------

/// 停用确认页（停用是终态，单独一页说清后果，二次确认）。
pub(super) fn retire_form(ctx: &Ctx<'_>, device: Device, flash: Flash) -> PageResult {
    if !ctx.account.can("maintain_device_list") {
        return Ok(ctx.forbidden());
    }
    let open_events: i64 = ctx.db()?.query_one("SELECT count(*) FROM abnormal_events WHERE device_id=$1 AND state='open'", &[&device.id])?.get(0);
    let data = json!({"device": device, "open_events": open_events, "today": factory_now().date_naive().to_string()});
    Ok(ctx.render("device_retire.html", data, flash))
}

/// 停用（报废）：须再输一遍设备编号确认。
pub(super) fn retire_submit(ctx: &Ctx<'_>, req: &Req, device: Device) -> PageResult {
    if !ctx.account.can("maintain_device_list") {
        return Ok(ctx.forbidden());
    }
    if req.f("confirm_code") != device.code {
        return retire_form(ctx, device, Some(("error", "没有停用：请在确认框里再输一遍设备编号（防误点）".into())));
    }
    let first_day = match super::date_or(req, "first_day", "停用起始日") {
        Ok(day) => day.unwrap_or(factory_now().date_naive()),
        Err(error) => return retire_form(ctx, device, Some(("error", format!("没有停用：{error}")))),
    };
    let (reason, close_events, who) = (req.f("reason"), req.f("open_events") == "close", actor(ctx));
    // 停用要作废令牌、可能关闭事件链：第一步锁这台设备，与导入重算同设备事件链串行；已停用由条件更新兜底（0 行即「设备已经停用」）
    let retired = ctx.write("设备停用", |tx| {
        crate::pg::lock_device(tx, device.id)?;
        devices::pg::retire_device(tx, device.id, first_day, &reason, close_events, &who)
    });
    match retired {
        Ok(()) => {
            let device = devices::pg::get_device(&mut *ctx.db()?, device.id)?.unwrap_or(device);
            super::device_detail(
                ctx,
                device,
                Some(("ok", "已停用（报废）：档案与全部历史记录保留；二维码令牌已作废，采集端收到新配置后旧标签扫码提示设备已停用。误停用可由管理员在本页恢复".into())),
            )
        }
        Err(error) => retire_form(ctx, device, Some(("error", format!("没有停用：{error}")))),
    }
}

/// 停用恢复（管理员）：状态当天改回在用、重发令牌、留痕；同编号已被复用时拒绝。
pub(super) fn restore_device_submit(ctx: &Ctx<'_>, req: &Req, device: Device) -> PageResult {
    if !ctx.account.can("restore_device") {
        return Ok(ctx.forbidden());
    }
    let (reason, who, today) = (req.f("reason"), actor(ctx), factory_now().date_naive());
    // 恢复改档案、重发令牌：第一步锁这台设备；「仍是停用」由条件更新兜底，两人同时恢复只成一次
    let restored = ctx.write("停用设备恢复", |tx| {
        crate::pg::lock_device(tx, device.id)?;
        devices::pg::restore_device(tx, device.id, &reason, today, &who)
    });
    match restored {
        Ok(token) => {
            let device = devices::pg::get_device(&mut *ctx.db()?, device.id)?.unwrap_or(device);
            let text = format!(
                "{} 已恢复在用：重新生成了二维码（新令牌 {}…），旧标签仍然无效。请马上在本页「打印标签」打出新标签贴上",
                device.code,
                devices::hint_of(&token)
            );
            super::device_detail(ctx, device, Some(("ok", text)))
        }
        Err(error) => super::device_detail(ctx, device, Some(("error", format!("没有恢复：{error}")))),
    }
}

/// 已停用设备清单（设备名单页下方，给管理员找到恢复入口；设备员看本事业部的）。
pub(super) fn retired_devices(ctx: &Ctx<'_>, filter: &super::ListFilter) -> anyhow::Result<Vec<Value>> {
    let scope = Scope::of_account(&ctx.account);
    Ok(devices::pg::all_devices(&mut *ctx.db()?)?
        .into_iter()
        .filter(|d| d.retired_at.is_some() && scope.can_see(&d.division) && filter.matches_device(d))
        .map(|d| json!({"id": d.id, "code": d.code, "name": d.name, "division": d.division, "retired_at": d.retired_at}))
        .collect())
}

// ---------------------------------------------------------------------------------------------
// API 令牌（#5，仅管理员）
// ---------------------------------------------------------------------------------------------

/// 令牌清单 + 签发表单 + 最近调用审计。new_token：刚签发的明文，只在签发后的这一次页面里显示。
pub(super) fn api_tokens_page(ctx: &Ctx<'_>, flash: Flash, new_token: Option<(i64, String)>) -> PageResult {
    if !ctx.account.can("manage_api_tokens") {
        return Ok(ctx.forbidden());
    }
    let tokens: Vec<Value> = crate::api_tokens::pg::list_tokens(&mut *ctx.db()?)?
        .into_iter()
        .map(|t| {
            let status = t.status();
            let scope_text = t.scope().text();
            let mut value = serde_json::to_value(&t).unwrap_or(Value::Null);
            value["status"] = json!(status);
            value["scope_text"] = json!(scope_text);
            value["sets_text"] = json!(t.endpoint_sets.join("、"));
            value
        })
        .collect();
    let divisions = visible_divisions_pg(ctx)?;
    let calls = crate::api_tokens::pg::recent_calls(&mut *ctx.db()?, API_AUDIT_SHOWN)?;
    let rejected = crate::api_tokens::pg::recent_rejected(&mut *ctx.db()?, API_AUDIT_SHOWN)?;
    let sets: Vec<Value> = crate::api_tokens::ENDPOINT_SETS.iter().map(|(k, d)| json!({"key": k, "name": d, "checked": *k != crate::api_tokens::SET_PHOTO_LINKS})).collect();
    let data = json!({
        "tokens": tokens, "divisions": divisions, "sets": sets, "calls": calls, "rejected": rejected,
        "new_token": new_token.map(|(id, plain)| json!({"id": id, "plain": plain})), "default_days": crate::api_tokens::token_default_days(),
        "max_days": crate::api_tokens::token_max_days(), "name_max": crate::api_tokens::TOKEN_NAME_MAX_CHARS,
    });
    Ok(ctx.render("api_tokens.html", data, flash))
}

/// 签发令牌：用途、事业部（或显式勾「全厂」）、接口集、有效期（天）。
pub(super) fn api_token_issue(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    if !ctx.account.can("manage_api_tokens") {
        return Ok(ctx.forbidden());
    }
    let divisions = if req.f("whole_factory") == "1" { None } else { Some(req.f_all("divisions")) };
    let days = req.f("valid_days").parse::<i64>().unwrap_or(0);
    let (name, sets, who) = (req.f("name"), req.f_all("endpoint_sets"), actor(ctx));
    let issued = ctx.write("签发 API 令牌", |tx| crate::api_tokens::pg::issue_token(tx, &name, divisions.clone(), &sets, days, &who));
    match issued {
        Ok((id, plain)) => api_tokens_page(ctx, Some(("ok", format!("已签发令牌 #{id}：明文只在下面显示这一次，请立即复制交给对接方；系统只存摘要，丢了只能吊销重发"))), Some((id, plain))),
        Err(error) => api_tokens_page(ctx, Some(("error", format!("没有签发：{error}"))), None),
    }
}

/// 吊销一个令牌（立即生效）。
pub(super) fn api_token_revoke(ctx: &Ctx<'_>, req: &Req, token_id: i64) -> PageResult {
    if !ctx.account.can("manage_api_tokens") {
        return Ok(ctx.forbidden());
    }
    let reason = if req.f("reason").is_empty() { "管理员吊销".to_string() } else { req.f("reason") };
    let who = actor(ctx);
    if ctx.write("吊销 API 令牌", |tx| crate::api_tokens::pg::revoke_token(tx, token_id, &who, &reason))? {
        api_tokens_page(ctx, Some(("ok", format!("令牌 #{token_id} 已吊销，立即生效（对方下一次调用即被拒）"))), None)
    } else {
        api_tokens_page(ctx, Some(("warn", format!("令牌 #{token_id} 已经是吊销状态（或不存在），没有重复处理"))), None)
    }
}

/// 应急：吊销全部令牌（须勾选确认）。
pub(super) fn api_token_revoke_all(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    if !ctx.account.can("manage_api_tokens") {
        return Ok(ctx.forbidden());
    }
    if req.f("confirm") != "1" {
        return api_tokens_page(ctx, Some(("error", "没有吊销：请先勾选「确认吊销全部令牌」".into())), None);
    }
    let reason = if req.f("reason").is_empty() { "应急：全部吊销".to_string() } else { req.f("reason") };
    let who = actor(ctx);
    let count = ctx.write("吊销全部 API 令牌", |tx| crate::api_tokens::pg::revoke_all_tokens(tx, &who, &reason))?;
    api_tokens_page(ctx, Some(("ok", format!("已吊销全部令牌 {count} 个，立即生效"))), None)
}

// ---------------------------------------------------------------------------------------------
// 备份与恢复（#7，仅管理员）
// ---------------------------------------------------------------------------------------------

/// 备份页：服务状态、设置、立即备份、备份点清单（时间、大小、校验状态、落点）、请求进度、恢复留痕。
pub(super) fn backup_page(ctx: &Ctx<'_>, flash: Flash) -> PageResult {
    if !ctx.account.can("manage_backup") {
        return Ok(ctx.forbidden());
    }
    let config = ctx.config();
    // 清单与备份目录的核对只由备份进程做（每轮一次）：网页进程不一定挂着备份目录（compose 里网页容器就不挂备份卷），
    // 在这里核对会把备份点误标成「目录已不在」
    let ops = backup::open_ops(config)?;
    let settings = backup::load_settings(&ops, config)?;
    let (running, service_text) = backup::service_status(&ops)?;
    let requests = backup::list_requests(&ops, BACKUP_REQUESTS_SHOWN)?;
    let busy = requests.iter().any(|r| matches!(r["state"].as_str(), Some(backup::REQUEST_PENDING | backup::REQUEST_RUNNING)));
    let now = factory_now();
    let coverage = crate::restore::archive_coverage(config).and_then(|epoch| chrono::DateTime::from_timestamp(epoch as i64, 0)).map(|t| {
        ei_core::calendar::moment_text(&ei_core::calendar::to_factory(&t)).chars().take(16).collect::<String>().replace('T', " ")
    });
    let data = json!({
        "settings": settings, "schedule_text": settings.describe_schedule(), "backup_dir": settings.backup_dir.display().to_string(),
        "default_dir": backup::default_backup_dir(config).display().to_string(),
        "next_slot": if settings.enabled { ei_core::calendar::moment_text(&backup::next_slot(&settings, &now)).chars().take(16).collect::<String>().replace('T', " ") } else { String::new() },
        "weekdays": backup::WEEKDAY_NAMES, "runs": backup::list_runs(&ops, BACKUP_RUNS_SHOWN)?, "requests": requests,
        "restores": backup::list_restores(&ops, RESTORES_SHOWN)?, "alert": backup::alert_status(&ops)?, "service_running": running,
        "service_text": service_text, "busy": busy, "maintenance": crate::restore::maintenance_message(config), "archive_coverage": coverage,
        "public_key_id": backup::public_key_id(&ops)?, "public_keys_file": backup::pg::BACKUP_PUBLIC_KEYS_FILE,
        "retention_range": backup::RETENTION_RANGE, "archive_range": backup::ARCHIVE_RETENTION_RANGE,
    });
    Ok(ctx.render("backup.html", data, flash))
}

/// 保存备份设置：保存即生效（备份进程每轮重读），系统不问不校验存储冗余形态（#7 第 3 条）。
pub(super) fn backup_settings_save(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    if !ctx.account.can("manage_backup") {
        return Ok(ctx.forbidden());
    }
    let (values, errors) = backup::validate_settings(|key| req.f(key));
    if !errors.is_empty() {
        return backup_page(ctx, Some(("error", format!("没有保存：{}", errors.join("；")))));
    }
    let ops = backup::open_ops(ctx.config())?;
    let changes = backup::save_settings(&ops, ctx.config(), &values, &actor(ctx))?;
    audit(ctx, "修改备份设置", &changes)?;
    backup_page(ctx, Some(("ok", format!("已保存，立即生效：{changes}"))))
}

/// 登记一个备份页请求（立即备份 / 完整校验 / 恢复），备份进程执行；页面自动刷新显示进度。
pub(super) fn backup_request(ctx: &Ctx<'_>, action: &str, backup_id: Option<&str>) -> PageResult {
    if !ctx.account.can("manage_backup") {
        return Ok(ctx.forbidden());
    }
    let ops = backup::open_ops(ctx.config())?;
    match backup::submit_request(&ops, action, &actor(ctx), backup_id)? {
        Ok(text) => {
            audit(ctx, &format!("提交{}", backup::action_name(action)), backup_id.unwrap_or(""))?;
            backup_page(ctx, Some(("ok", text)))
        }
        Err(text) => backup_page(ctx, Some(("warn", format!("没有提交：{text}")))),
    }
}

/// 提交「重放归档包」（#87 ②）：时刻必填、不能晚于现在，要勾选知情。只登记请求，备份进程登记任务、后台照常导入。
pub(super) fn replay_submit(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    if !ctx.account.can("manage_backup") {
        return Ok(ctx.forbidden());
    }
    let since = req.f("since").replace('T', " ");
    let problem = match ei_core::calendar::parse_moment(&since.replace(' ', "T")) {
        None => Some("请填从哪一刻起重放"),
        Some(moment) if moment > factory_now() => Some("时刻不能晚于现在"),
        Some(_) if req.f("understood") != "1" => Some("请勾选「数据库已按时间点恢复」再提交"),
        Some(_) => None,
    };
    match problem {
        Some(problem) => backup_page(ctx, Some(("error", format!("没有提交：{problem}")))),
        None => backup_request(ctx, backup::ACTION_REPLAY, Some(&since)),
    }
}

/// 恢复确认页（#7 第 4 条：恢复前强制二次确认）：写明会发生什么、哪些改动会回到备份点时的状态。
pub(super) fn restore_confirm(ctx: &Ctx<'_>, backup_id: &str, flash: Flash) -> PageResult {
    if !ctx.account.can("manage_backup") {
        return Ok(ctx.forbidden());
    }
    let ops = backup::open_ops(ctx.config())?;
    let Some(run) = backup::find_run(&ops, backup_id)?.filter(|r| r.state == backup::RUN_OK) else {
        return Ok(ctx.message(StatusCode::NOT_FOUND, "找不到备份点", "这个备份点不在可用清单里（可能已过期清理或目录已不在）。"));
    };
    let coverage = crate::restore::archive_coverage(ctx.config());
    let gap = coverage.is_some_and(|earliest| earliest > run.started_epoch);
    let data = json!({"run": run, "gap": gap, "archive_days": backup::load_settings(&ops, ctx.config())?.archive_retention_days});
    Ok(ctx.render("backup_restore_confirm.html", data, flash))
}

/// 提交恢复：必须勾选知情并再输一遍备份编号（二次确认），才登记恢复请求。
pub(super) fn restore_submit(ctx: &Ctx<'_>, req: &Req, backup_id: &str) -> PageResult {
    if !ctx.account.can("manage_backup") {
        return Ok(ctx.forbidden());
    }
    if req.f("understood") != "1" || req.f("confirm_id") != backup_id {
        return restore_confirm(ctx, backup_id, Some(("error", "没有恢复：请勾选「我已了解」并在确认框里再输一遍备份编号".into())));
    }
    backup_request(ctx, backup::ACTION_RESTORE, Some(backup_id))
}

/// 解除维护（#25 问题①）：恢复在主库写回之后失败、记为「需人工处置」时，维护态一直保持；
/// 管理员排查处置完（如重新恢复、手工补齐照片或重放）后在这里写明处置情况、解除。谁、何时、说明记进恢复留痕。
pub(super) fn restore_release(ctx: &Ctx<'_>, req: &Req, restore_id: &str) -> PageResult {
    if !ctx.account.can("manage_backup") {
        return Ok(ctx.forbidden());
    }
    let Ok(restore_id) = restore_id.parse::<i64>() else {
        return Ok(ctx.message(
            StatusCode::NOT_FOUND,
            "找不到恢复记录",
            "恢复留痕编号不对。",
        ));
    };
    match crate::restore::pg::release_maintenance(
        ctx.config(),
        restore_id,
        &actor(ctx),
        &req.f("note"),
    )? {
        Ok(text) => {
            audit(
                ctx,
                "解除恢复维护",
                &format!("第 {restore_id} 次恢复：{}", req.f("note").trim()),
            )?;
            backup_page(ctx, Some(("ok", text)))
        }
        Err(text) => backup_page(ctx, Some(("warn", format!("没有解除：{text}")))),
    }
}

/// 首页告警数据：备份连续失败（#7 第 3 条，所有角色都看得到文字）。
pub(super) fn backup_alert(ctx: &Ctx<'_>) -> Option<Value> {
    let ops = backup::open_ops(ctx.config()).ok()?;
    let alert = backup::alert_status(&ops).ok()?;
    alert.alert.then(|| serde_json::to_value(alert).unwrap_or(Value::Null))
}

/// 设备详情页的二期数据：二维码图（SVG）、作废原因选项、停用/恢复信息。
pub(super) fn device_detail_extras(ctx: &Ctx<'_>, device: &Device) -> anyhow::Result<Value> {
    let mut db = ctx.db()?;
    let mut args = SqlArgs::new();
    let sql = format!(
        "SELECT previous_retired_at, previous_retire_reason, reason, restored_by, restored_at, new_token_hint FROM device_restorations WHERE device_id={} ORDER BY id DESC",
        args.push(device.id)
    );
    let restorations = query_json_pg(&mut *db, &sql, &args)?;
    let row = db.query_one("SELECT retired_by, retire_reason FROM devices WHERE id=$1", &[&device.id])?;
    let (retired_by, retire_reason): (Option<String>, Option<String>) = (row.try_get(0)?, row.try_get(1)?);
    drop(db);
    Ok(json!({
        "qr_svg": if device.retired_at.is_none() && ctx.account.can("manage_qr_codes") { labels::qr_svg(&fill_url(ctx, device)) } else { String::new() },
        "reissue_reasons": devices::REISSUE_REASONS, "reissue_detail_max": devices::REISSUE_DETAIL_MAX_CHARS,
        "restorations": restorations, "retired_by": retired_by, "retire_reason": retire_reason,
    }))
}

/// 设备详情页 GET 子路径分派：/devices/{id}/retire（停用确认页）。
pub(super) fn device_subpage(ctx: &Ctx<'_>, device_id: i64, page: &str) -> PageResult {
    match page {
        "retire" => with_device_pg(ctx, device_id, |ctx, device| retire_form(ctx, device, None)),
        _ => Ok(ctx.not_found()),
    }
}
