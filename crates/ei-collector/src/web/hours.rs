//! 下班前补工时（工单 #68，用户 2026-12-22 定「加补工时入口」）：交表时班还没上完，运行时间、维修时间常常填不准；
//! 扫同一个二维码，本班已有点检记录时可以单独补这两项。
//!
//! 规则（业务规格「2026-12-22 补充口径」）：
//!   - 只补这两项加姓名，不改点检记录、不影响按时/逾期，也不限哪部手机——本班扫码的人都能补；
//!   - 能补当前班，以及下班后 2 小时迟交护栏内的上一班；过了护栏由设备员在后台更正；
//!   - 补过再补按修改处理：每次一条记录，后填的为准，前面的都留着（主系统记录详情可查）；空着的那项不动；
//!   - 运行 + 维修超过每班工作时间当场提示，勾「没填错」才收；
//!   - 模板里没有这两项的设备不出入口；主系统还没升级（配置包没带每班工作时间）时也不出，免得送进去被拒收。

use super::*;
use ei_core::contract::HoursRecord;
use ei_core::work_hours::{HourChange, HourKind, ShiftWorkHours, checked_hours, effective_hours, hour_kind, parse_hours};

/// 本机记录种类：补填的工时。
const KIND: &str = "hours";
/// 与每班工时比较时容的浮点差（小时）。
const TOLERANCE: f64 = 0.005;

/// 模板里有没有运行时间、维修时间这两项（只认数值项，与主系统报表同一口径）。
#[derive(Clone, Copy)]
pub(super) struct Fields {
    run: bool,
    repair: bool,
}

impl Fields {
    pub(super) fn of(items: &[Item]) -> Option<Fields> {
        let has = |kind| items.iter().any(|i| i.is_numeric() && hour_kind(&i.name) == Some(kind));
        let fields = Fields { run: has(HourKind::Run), repair: has(HourKind::Repair) };
        (fields.run || fields.repair).then_some(fields)
    }
}

/// 某点检项是不是「可以先空着、下班前再补」的工时项。
pub(super) fn is_hour_item(item: &Item) -> bool {
    item.is_numeric() && hour_kind(&item.name).is_some()
}

/// 能补的班次：当前班与迟交护栏内的上一班，不含还没开始的下一班。
fn open_shifts(now: &FactoryTime) -> Vec<ShiftChoice> {
    selectable_shifts(now).0.into_iter().filter(|c| c.relation != Relation::Next).collect()
}

/// 一个班现在的工时，与补填了几次。
struct Current {
    run: Option<f64>,
    repair: Option<f64>,
    entries: Vec<LocalRecord>,
}

/// 本班现在的工时；本机没有这个班的点检记录返回 None（先交点检表才能补）。
fn current(connection: &Connection, device: &Device, choice: &ShiftChoice) -> anyhow::Result<Option<Current>> {
    let history = store::hour_history(connection, device.device_id, choice.day, choice.shift)?;
    if !history.iter().any(|r| r.record_kind == "submission") {
        return Ok(None);
    }
    let changes = |kind: HourKind| history.iter().map(move |record| change_of(record, kind)).collect::<Vec<_>>();
    Ok(Some(Current {
        run: effective_hours(changes(HourKind::Run)),
        repair: effective_hours(changes(HourKind::Repair)),
        entries: history.iter().filter(|r| r.record_kind == KIND).cloned().collect(),
    }))
}

fn change_of(record: &LocalRecord, kind: HourKind) -> HourChange {
    let rows: Vec<Value> = serde_json::from_str(&record.results_json).unwrap_or_default();
    let values = rows
        .iter()
        .filter(|row| row["item_name"].as_str().and_then(hour_kind) == Some(kind))
        .filter_map(|row| row["value"].as_str().and_then(parse_hours));
    // 同一张表里有几个同类项的，累加（主系统报表同口径）
    let filled = values.fold(None, |sum: Option<f64>, v| Some(sum.unwrap_or(0.0) + v));
    if record.record_kind == KIND { HourChange::Entry(filled) } else { HourChange::Version(filled) }
}

fn show(hours: Option<f64>) -> String {
    hours.map(ei_core::item_rules::show_number).unwrap_or_default()
}

/// 「运行 7.5 小时、维修 0.5 小时」；都没有返回空串。
fn describe(run: Option<f64>, repair: Option<f64>) -> String {
    [("运行", run), ("维修", repair)].iter().filter_map(|(name, v)| v.map(|_| format!("{name} {} 小时", show(*v)))).collect::<Vec<_>>().join("、")
}

/// 填表页、收据页、「本班已提交」页上的补填提示：开放时返回 {url, filled, missing, until}，不开放返回 None。
pub(super) fn hint(ctx: &Ctx, connection: &Connection, device: &Device, items: &[Item], day: NaiveDate, shift: Shift) -> anyhow::Result<Option<Value>> {
    let Some(fields) = Fields::of(items) else { return Ok(None) };
    if store::shift_work_hours(connection)?.is_none() {
        return Ok(None);
    }
    let Some(choice) = open_shifts(&ctx.now).into_iter().find(|c| c.day == day && c.shift == shift) else { return Ok(None) };
    let Some(now) = current(connection, device, &choice)? else { return Ok(None) };
    let missing: Vec<&str> =
        [("运行时间", fields.run && now.run.is_none()), ("维修时间", fields.repair && now.repair.is_none())].iter().filter(|(_, m)| *m).map(|(n, _)| *n).collect();
    Ok(Some(json!({
        "url": format!("/f/{}/hours?shift={}", ctx.token, choice.value()),
        "filled": describe(now.run, now.repair), "missing": missing.join("、"),
        "until": shift_times(day, shift).late_guard_ends_at.format("%m-%d %H:%M").to_string(),
    })))
}

/// 改单预填：把补填过的工时放进对应的格子，免得改别的项时又把旧数交上来。
pub(super) fn overlay(connection: &Connection, device: &Device, items: &[Item], choice: &ShiftChoice, values: &mut Values) -> anyhow::Result<()> {
    if Fields::of(items).is_none() {
        return Ok(());
    }
    let Some(now) = current(connection, device, choice)?.filter(|c| !c.entries.is_empty()) else { return Ok(()) };
    for (kind, hours) in [(HourKind::Run, now.run), (HourKind::Repair, now.repair)] {
        let mut text = show(hours);
        for item in items.iter().filter(|i| i.is_numeric() && hour_kind(&i.name) == Some(kind)) {
            // 同类项有几个时合计数放第一格，其余清空（出表时累加，总数不变）
            values.items.entry(item.id).or_default().value = std::mem::take(&mut text);
        }
    }
    Ok(())
}

/// 补填入口关着的原因；开着返回可补的项与每班工作时间。
fn gate(ctx: &Ctx, connection: &Connection, items: &[Item]) -> anyhow::Result<Result<(Fields, ShiftWorkHours), Answer>> {
    let Some(fields) = Fields::of(items) else {
        return Ok(Err(ctx.message(StatusCode::NOT_FOUND, "这台设备不用填工时", "这台设备的点检表里没有「运行时间」「维修时间」两项，不需要补填。")));
    };
    let Some(work_hours) = store::shift_work_hours(connection)? else {
        return Ok(Err(ctx.message(StatusCode::NOT_FOUND, "补填工时还没开通", "请先在点检表里填；已经交了表的，请联系本事业部设备员在后台更正。")));
    };
    Ok(Ok((fields, work_hours)))
}

/// 表单里的填写内容（出错回填用）。
#[derive(Default)]
struct Draft {
    run: String,
    repair: String,
    signer: String,
    submit_id: Option<String>,
    /// 要不要出「没填错」勾选框
    over: bool,
}

pub(super) async fn page(State(state): State<AppState>, Path(token): Path<String>, Query(query): Query<HashMap<String, String>>, headers: HeaderMap) -> Answer {
    let ctx = Ctx::new(state, token, &headers, query);
    blocking(move || {
        let connection = ctx.db()?;
        let device = match find_device(&ctx, &connection)? {
            Ok(device) => device,
            Err(answer) => return Ok(answer),
        };
        let items = store::template_items(&connection, &device)?;
        let fields = match gate(&ctx, &connection, &items)? {
            Ok((fields, _)) => fields,
            Err(answer) => return Ok(answer),
        };
        let asked = ctx.query.get("shift").and_then(|v| parse_shift_choice_value(v));
        let shifts = open_shifts(&ctx.now);
        let picked = asked.and_then(|(day, shift)| shifts.iter().find(|c| c.day == day && c.shift == shift).copied());
        let problem = if asked.is_some() && picked.is_none() { PASSED } else { "" };
        let chosen = match picked {
            Some(choice) => choice,
            None => default_shift(&connection, &device, &shifts, &ctx.now)?,
        };
        render(&ctx, &connection, &device, fields, chosen, None, problem, StatusCode::OK)
    })
    .await
    .no_store()
}

const PASSED: &str = "要补的那个班已过下班后的补填时间，这里不能再补了，请联系本事业部设备员在后台更正。下面是现在能补的班次。";

/// 没指定班次时默认哪个班：先挑交过表、还没填工时的（上一班先于当前班），都填过就用最近交过表的，都没交过用当前班。
fn default_shift(connection: &Connection, device: &Device, shifts: &[ShiftChoice], now: &FactoryTime) -> anyhow::Result<ShiftChoice> {
    let mut latest = None;
    for choice in shifts {
        let Some(filled) = current(connection, device, choice)? else { continue };
        if filled.run.is_none() && filled.repair.is_none() {
            return Ok(*choice);
        }
        latest = Some(*choice);
    }
    Ok(latest.or(shifts.last().copied()).unwrap_or_else(|| fallback_choice(now)))
}

#[allow(clippy::too_many_arguments)]
fn render(ctx: &Ctx, connection: &Connection, device: &Device, fields: Fields, chosen: ShiftChoice, draft: Option<&Draft>, problem: &str, status: StatusCode) -> anyhow::Result<Answer> {
    let now = current(connection, device, &chosen)?;
    let (run, repair) = now.as_ref().map(|c| (show(c.run), show(c.repair))).unwrap_or_default();
    let history: Vec<Value> = now
        .as_ref()
        .map(|c| c.entries.iter().map(|r| json!({"signer": r.signer, "time": time_of(r), "text": entry_text(r)})).collect())
        .unwrap_or_default();
    Ok(ctx
        .render(
            status,
            "hours.html",
            json!({
                "device": device, "belong_label": chosen.label(), "choices": choice_views(&open_shifts(&ctx.now), &chosen),
                "biz_date": chosen.day.to_string(), "shift_key": chosen.shift.key(),
                "until": shift_times(chosen.day, chosen.shift).late_guard_ends_at.format("%m-%d %H:%M").to_string(),
                "submitted": now.is_some(), "history": history, "problem": problem,
                "has_run": fields.run, "has_repair": fields.repair,
                "run": draft.map_or(run, |d| d.run.clone()), "repair": draft.map_or(repair, |d| d.repair.clone()),
                "signer": draft.map_or("", |d| d.signer.as_str()), "over": draft.is_some_and(|d| d.over),
                "submit_id": draft.and_then(|d| d.submit_id.clone()).unwrap_or_else(ei_core::ferry_package::new_id),
            }),
        )
        .no_store())
}

fn time_of(record: &LocalRecord) -> String {
    record.received().map(|t| t.format("%H:%M").to_string()).unwrap_or_default()
}

/// 一条补填的内容文字（历史与收据用）。
pub(super) fn entry_text(record: &LocalRecord) -> String {
    let of = |kind| match change_of(record, kind) {
        HourChange::Entry(v) | HourChange::Version(v) => v,
    };
    describe(of(HourKind::Run), of(HourKind::Repair))
}

pub(super) async fn submit(State(state): State<AppState>, Path(token): Path<String>, headers: HeaderMap, request: Request) -> Answer {
    let mut ctx = Ctx::new(state, token, &headers, HashMap::new());
    let device = match resolve_device_before_body(&ctx).await {
        Ok(device) => device,
        Err(answer) => return answer,
    };
    let form = match read_small_form(request, ctx.state.0.ingress.small_body_bytes).await {
        Ok(form) => form,
        Err(error) => return rejected_form(ctx, error).await,
    };
    // 补填也是一条有收妥时刻的记录，同点检提交一样取定收妥时刻并登记在办（业务规格 第 2 条①，工单 #79④）
    let in_flight = fix_received_time(&mut ctx);
    blocking(move || {
        let _in_flight = in_flight;
        accept(&ctx, &device, &form)
    })
    .await
}

fn accept(ctx: &Ctx, device: &Device, form: &FormData) -> anyhow::Result<Answer> {
    let mut connection = ctx.db()?;
    let items = store::template_items(&connection, device)?;
    let (fields, work_hours) = match gate(ctx, &connection, &items)? {
        Ok(open) => open,
        Err(answer) => return Ok(answer),
    };
    let submit_id = valid_submit_id(form);
    let content_digest = form.content_digest();
    let mut draft = Draft {
        run: if fields.run { form.text("run", VALUE_MAX_CHARS) } else { String::new() },
        repair: if fields.repair { form.text("repair", VALUE_MAX_CHARS) } else { String::new() },
        signer: form.text("signer", SIGNER_MAX_CHARS),
        submit_id: submit_id.clone(),
        over: false,
    };
    // 弱网重发、双击：同一提交编号给同一张收据；改过内容的说明白，换新编号再交（#28⑤、#62①同口径）
    if let Some(already) = submit_id.as_deref().map(|id| store::record_by_client_submit_id(&connection, device.device_id, id)).transpose()?.flatten() {
        return resent(ctx, &connection, device, fields, &already, &content_digest, draft);
    }
    let shifts = open_shifts(&ctx.now);
    let picked = parse_shift_choice_value(&format!("{}.{}", form.text("biz_date", 20), form.text("shift_key", 20)));
    let Some(chosen) = picked.and_then(|(day, shift)| shifts.iter().find(|c| c.day == day && c.shift == shift).copied()) else {
        let chosen = default_shift(&connection, device, &shifts, &ctx.now)?;
        return render(ctx, &connection, device, fields, chosen, None, PASSED, StatusCode::OK);
    };
    let refuse = |connection: &Connection, draft: &Draft, problem: &str, status| render(ctx, connection, device, fields, chosen, Some(draft), problem, status);
    let Some(now) = current(&connection, device, &chosen)? else {
        return refuse(&connection, &draft, "", StatusCode::OK); // 页面自己会说明「先交点检表」
    };
    let (run, repair) = match (checked_hours("运行时间", &draft.run), checked_hours("维修时间", &draft.repair)) {
        (Ok(run), Ok(repair)) => (run, repair),
        (Err(problem), _) | (_, Err(problem)) => return refuse(&connection, &draft, &problem, StatusCode::OK),
    };
    if run.is_none() && repair.is_none() {
        return refuse(&connection, &draft, "还没填小时数。没有维修就填 0，没有开机运行也填 0。", StatusCode::OK);
    }
    if draft.signer.is_empty() {
        return refuse(&connection, &draft, "请签上你的姓名", StatusCode::OK);
    }
    let (new_run, new_repair) = (run.or(now.run), repair.or(now.repair));
    if (new_run, new_repair) == (now.run, now.repair) {
        return refuse(&connection, &draft, "和已经填的一样，不用再交。", StatusCode::OK);
    }
    // 填多了多半是手误（如把 7.5 填成 75，或把两班合在一起）：当场说清楚，确实没错的勾一下再交
    let (total, limit) = (new_run.unwrap_or(0.0) + new_repair.unwrap_or(0.0), work_hours.of(chosen.shift));
    if total > limit + TOLERANCE && !form.checked("confirm_over") {
        draft.over = true;
        let problem = format!("运行加维修共 {} 小时，超过了{}的 {} 小时，请核对。", show(Some(total)), chosen.shift.name(), show(Some(limit)));
        return refuse(&connection, &draft, &problem, StatusCode::OK);
    }
    if let Some(problem) = check_rate_limit(ctx, &mut connection, 0, &device.code)? {
        return refuse(&connection, &draft, &problem, StatusCode::TOO_MANY_REQUESTS);
    }
    if ctx.slider_gate(&mut connection, true, &device.code)?.is_some() {
        return Ok(ctx.slider_required(&format!("/f/{}/hours?shift={}", ctx.token, chosen.value())));
    }
    let uuid = ei_core::ferry_package::new_id();
    let record = HoursRecord {
        device_code: device.code.clone(),
        device_id: device.device_id,
        qr_token: ctx.token.clone(),
        biz_date: chosen.day.to_string(),
        shift_key: chosen.shift.key().into(),
        run_hours: run,
        repair_hours: repair,
        signer: draft.signer.clone(),
        received_at: moment_text(&ctx.now),
    };
    let summary = json!([("运行时间", run), ("维修时间", repair)]
        .iter()
        .filter(|(_, v)| v.is_some())
        .map(|(name, v)| json!({"item_name": name, "value": show(*v)}))
        .collect::<Vec<_>>());
    let task = json!({"submission_uuid": uuid, "record": Record::Hours { submission_uuid: uuid.clone(), data: record }, "photos": []});
    let subject = format!("{} {} {} 补填工时", device.code, chosen.day, chosen.shift.name());
    let stored = accept_record(
        ctx,
        &mut connection,
        &AcceptedRecord {
            uuid: &uuid,
            kind: KIND,
            device,
            day: chosen.day,
            shift: chosen.shift,
            version: 0,
            signer: &draft.signer,
            summary: &summary,
            submit_id: submit_id.as_deref(),
            edit_hash: None,
            content_digest: &content_digest,
            photos: &Photos::new(),
            task: &task,
            subject: &subject,
        },
    )?;
    match stored {
        Stored::Ok => Ok(answer_received(ctx, &uuid, None, "h", false)),
        Stored::Duplicate => {
            let already = submit_id.as_deref().map(|id| store::record_by_client_submit_id(&connection, device.device_id, id)).transpose()?.flatten();
            match already {
                Some(already) => resent(ctx, &connection, device, fields, &already, &content_digest, draft),
                None => Ok(storage_failure(ctx)),
            }
        }
        Stored::Limited(problem) => refuse(&connection, &draft, &problem, StatusCode::TOO_MANY_REQUESTS),
        Stored::ShiftConflict | Stored::Failed => Ok(storage_failure(ctx)),
    }
}

/// 同一提交编号又来了一次：内容一样给收据；改过的留在表单里、换新编号，请核对后再交。
fn resent(ctx: &Ctx, connection: &Connection, device: &Device, fields: Fields, already: &LocalRecord, content_digest: &str, mut draft: Draft) -> anyhow::Result<Answer> {
    if already.same_content(content_digest) {
        return Ok(answer_received(ctx, &already.submission_uuid, None, "h", false));
    }
    draft.submit_id = None;
    let shifts = open_shifts(&ctx.now);
    let same = shifts.iter().find(|c| c.day.to_string() == already.biz_date && c.shift.key() == already.shift_key).copied();
    let chosen = match same {
        Some(choice) => choice,
        None => default_shift(connection, device, &shifts, &ctx.now)?,
    };
    render(ctx, connection, device, fields, chosen, Some(&draft), &resent_changed_problem(already, "补填"), StatusCode::CONFLICT)
}

/// 补填收据页（提交后跳到这里，刷新不会重复提交）。
pub(super) async fn receipt(State(state): State<AppState>, Path((token, uuid)): Path<(String, String)>, headers: HeaderMap) -> Answer {
    let ctx = Ctx::new(state, token, &headers, HashMap::new());
    blocking(move || {
        let connection = ctx.db()?;
        let device = match find_device(&ctx, &connection)? {
            Ok(device) => device,
            Err(answer) => return Ok(answer),
        };
        let Some(record) = store::record_by_uuid(&connection, device.device_id, &uuid)?.filter(|r| r.record_kind == KIND) else {
            return Ok(ctx.message(StatusCode::NOT_FOUND, "没有这条补填", "没有找到这条补填工时的记录。"));
        };
        Ok(ctx.message(
            StatusCode::OK,
            "工时已补上",
            &format!("{}（{}）{}：{}，填写人 {}。填错了再扫码补一次就行，以后填的为准。", device.name, device.code, record_shift_label(&record), entry_text(&record), record.signer),
        ))
    })
    .await
}
