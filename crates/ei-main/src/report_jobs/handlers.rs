//! 报表车道各种任务的具体做法（**#43 名下**）：读数、生成文件、写库都在这里，框架（登记、进度、结果落位、重试）在上一级 `pg`。
//! 网页侧的登记入口、进度页与下载在 `web/pages_report_jobs.rs`。
//!
//! 写法约定（框架怎么对待处理函数的返回）：
//!   - `Ok(JobOutput)`：做完。`file` 有值时把生成在 `job.staging_dir()` 下的文件交给框架，框架挪到正式位置、记下文件名，
//!     与「任务完成」同一事务提交；`summary` 是给人看的一句话结果（「导出 312 台设备 × 31 天」「重出 2026-11 封账版第 3 版」）。
//!   - `Err` 且错误链里有 [`super::pg::JobRefused`]：业务上做不了（参数不对、范围里没有设备、月份未到等），**不重试**，
//!     页面显示这句话。用 `return Err(JobRefused::new("……").into())`。
//!   - 其它 `Err`：当作临时故障，按任务队列口径退避重试（最多 5 次），到上限页面显示「失败」与最后一次的原因。
//!     所以写库的任务（补出汇总包、名单确认）要做成**重做无害**（条件更新、已做过就跳过）。
//!   - 进度：在两段工作之间调 `job.progress(client, 做了几, 一共几, "说明")`（自成短事务；不要在只读事务里调）。
//!   - 只读的大段读数放进只读事务（不占写锁）；写库经 `crate::pg::write_tx`，开头按设备号升序锁设备（写操作规矩）。
//!   - 参数：`job.params()` 就是登记时的 `params`（JSON）；申请人 `job.requested_by()`，范围核对由登记入口在网页侧先做。
//!
//! 六种任务的参数（登记入口在网页侧组好，键名两边一致）：
//!   - 矩阵导出：`device_id`、`month`（点检月文件标签）、`scope_divisions`（出表范围，调拨过的设备按它决定哪些班次能看）。只读，交 Excel。
//!   - 标签 PDF：`device_ids`（按页面顺序）、`layout`、`start_cell`（从 1 数）、`checklist`、`printed_on`。只读，交 PDF；
//!     登记之后被停用的设备跳过不打，全被停用则拒做。
//!   - 补出汇总包：`month`、`actor`（留痕用的操作人名）。重查「封账、已是最新、摆渡到齐」，不满足就拒做；
//!     出包由 `monthly_package::pg::generate_monthly_package` 做（同版本被别处抢先出了返回 None，重做无害）。
//!   - 名单导入确认：`batch_id`、`actor`、`divisions`（事业部设备员的范围；null = 不限）。待确认才提交；
//!     本人已提交过（上一次做完后进程才死）按登记的逐行结果给结论；别人提交过、别人正在提交的拒做，不重试。
//!     中途被打断（#57）：本任务记为批次的认领方，临时故障按重试接着做剩下的行；任务放弃后由人再点确认接续（见 `device_import::pg::commit_batch_as`）。
//!   - 点检表印刷版（#61）：同矩阵导出。
//!   - 年度点检汇总（#61）：`year`、`scope_divisions`（出表范围；null = 全厂）。只读，交 Excel。
//!   - 异常事件清单（#88）：`query`（页面网址里的筛选参数）、`scope_divisions`。只读，交 Excel。
//!
//! 导出审计（#11 第 1 条）不在这里记：文件交到人手里那一刻才记，见网页侧下载入口。

use super::pg::{JobContext, JobOutput, JobRefused};
use crate::devices::{self, Device};
use crate::labels::{self, LabelDevice};
use crate::monthly_package::{self, Settlement};
use crate::scope::Scope;
use crate::workbench::EventListFilter;
use crate::{MainConfig, device_import, ledger, pilot, reporting, sheets};
use ei_core::calendar::{InspectionMonth, factory_now};
use postgres::{Client, IsolationLevel};
use serde_json::Value;

/// Excel 的内容类型。
pub const XLSX: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";
/// PDF 的内容类型。
pub const PDF: &str = "application/pdf";

/// 按种类做一件报表任务。
pub fn handle(config: &MainConfig, client: &mut Client, job: &mut JobContext) -> anyhow::Result<JobOutput> {
    match job.kind() {
        super::TASK_REPORT_MATRIX => matrix_export(client, job),
        super::TASK_REPORT_LABEL_PDF => label_pdf(config, client, job),
        super::TASK_REPORT_MONTHLY_RESEND => monthly_resend(config, client, job),
        super::TASK_REPORT_ROSTER_CONFIRM => roster_confirm(client, job),
        super::TASK_REPORT_CHECK_FORM => check_form(client, job),
        super::TASK_REPORT_YEAR_SUMMARY => year_summary(client, job),
        super::TASK_REPORT_EVENTS => events_export(client, job),
        other => anyhow::bail!("报表车道不认识任务种类「{other}」"),
    }
}

fn refused(reason: impl Into<String>) -> anyhow::Error {
    JobRefused::new(reason).into()
}

fn param_i64(params: &Value, key: &str) -> anyhow::Result<i64> {
    params[key].as_i64().ok_or_else(|| refused(format!("任务参数缺「{key}」")))
}

fn param_month(params: &Value) -> anyhow::Result<InspectionMonth> {
    params["month"].as_str().and_then(InspectionMonth::from_file_label).ok_or_else(|| refused("任务参数里的点检月认不出"))
}

/// 出表范围（登记任务时按当时账号记下的 `scope_divisions`）：null = 全厂，否则是那几个事业部。
fn scope_param(params: &Value) -> Scope {
    Scope { divisions: params["scope_divisions"].as_array().map(|list| list.iter().filter_map(|d| d.as_str().map(str::to_string)).collect()) }
}

fn param_text(params: &Value, key: &str) -> String {
    params[key].as_str().unwrap_or_default().to_string()
}

/// 只读快照事务（可重复读）：整段读数看到同一时刻的库，不占写锁。
fn snapshot(client: &mut Client) -> anyhow::Result<postgres::Transaction<'_>> {
    Ok(client.build_transaction().isolation_level(IsolationLevel::RepeatableRead).read_only(true).start()?)
}

/// 矩阵导出：一台设备一个点检月的矩阵 Excel。
fn matrix_export(client: &mut Client, job: &mut JobContext) -> anyhow::Result<JobOutput> {
    let params = job.params().clone();
    let device_id = param_i64(&params, "device_id")?;
    let month = param_month(&params)?;
    let scope = scope_param(&params);
    job.progress(client, 0, 2, "读取本月点检记录")?;
    let (device, matrix) = {
        let mut read = snapshot(client)?;
        let device = devices::pg::get_device(&mut read, device_id)?.ok_or_else(|| refused("这台设备已不在名单里"))?;
        let view = pilot::pg::shift_view(&mut read, &scope)?;
        let ledger = ledger::pg::load(&mut read, vec![device.clone()], month.first_day, month.last_day)?;
        let matrix = reporting::pg::build_matrix_from_ledger(&mut read, &ledger, &device, month, &factory_now(), &view)?;
        read.commit()?;
        (device, matrix)
    };
    job.progress(client, 1, 2, "生成 Excel")?;
    let data = reporting::matrix_xlsx(&matrix)?;
    let staged = job.staging_dir().join("matrix.xlsx");
    std::fs::write(&staged, data)?;
    let file_name = format!("点检月矩阵-{}-{}.xlsx", device.code, matrix.month_file_label);
    Ok(JobOutput::with_file(format!("{} 点检月 {} 的矩阵已生成", device.code, month.label()), file_name, XLSX, staged))
}

/// 点检表印刷版（#61）：一台设备一个点检月。
fn check_form(client: &mut Client, job: &mut JobContext) -> anyhow::Result<JobOutput> {
    let params = job.params().clone();
    let device_id = param_i64(&params, "device_id")?;
    let month = param_month(&params)?;
    let scope = scope_param(&params);
    job.progress(client, 0, 2, "读取本月点检记录")?;
    let form = {
        let mut read = snapshot(client)?;
        let device = devices::pg::get_device(&mut read, device_id)?.ok_or_else(|| refused("这台设备已不在名单里"))?;
        let view = pilot::pg::shift_view(&mut read, &scope)?;
        let form = sheets::pg::check_form(&mut read, &device, month, &factory_now(), &view)?;
        read.commit()?;
        form
    };
    job.progress(client, 1, 2, "生成 Excel")?;
    let staged = job.staging_dir().join("check-form.xlsx");
    std::fs::write(&staged, sheets::form::workbook(&form)?)?;
    let code = &form.matrix.device.code;
    let file_name = format!("设备点检表-{code}-{}.xlsx", month.file_label());
    Ok(JobOutput::with_file(format!("{code} 点检月 {} 的点检表已生成", month.label()), file_name, XLSX, staged))
}

/// 年度点检汇总（#61）：范围内全部设备逐月算工时。调拨可见起点按出表范围现算。
fn year_summary(client: &mut Client, job: &mut JobContext) -> anyhow::Result<JobOutput> {
    let params = job.params().clone();
    let year = i32::try_from(param_i64(&params, "year")?).map_err(|_| refused("任务参数里的年份不对"))?;
    let scope = scope_param(&params);
    job.progress(client, 0, 2, "逐月读取点检记录、计算停运时间")?;
    let (divisions, notice) = {
        let mut read = snapshot(client)?;
        let divisions = sheets::pg::summary_divisions(&mut read, &scope, year, &factory_now())?;
        // 年初那个点检月从上年 12 月 21 日起；碰到已按保留期清理的月份要在表里说明，别让人把清掉的当成没填
        let first = InspectionMonth::from_file_label(&format!("{year}-01")).ok_or_else(|| refused("任务参数里的年份不对"))?.first_day;
        let notice = crate::retention::pg::notice_for(&mut read, first)?;
        read.commit()?;
        (divisions, notice)
    };
    let count: usize = divisions.iter().map(|d| d.devices.len()).sum();
    if count == 0 {
        return Err(refused("范围内没有在用设备"));
    }
    job.progress(client, 1, 2, "生成 Excel")?;
    let staged = job.staging_dir().join("year-summary.xlsx");
    std::fs::write(&staged, sheets::summary::workbook(year, &divisions, notice.as_deref())?)?;
    Ok(JobOutput::with_file(format!("{year} 年 {count} 台设备的点检汇总已生成"), format!("设备点检汇总-{year}.xlsx"), XLSX, staged))
}

/// 异常事件清单（#88 ⑦）：按登记时的筛选与事业部范围取数。误报作废的事件不计入导出（#4 第 6 条①；页面列表照常列出并标出），
/// 表格与点检月汇总包的异常清单同一写法（另列期间免检班次数，#4 第 6 条②）。条数写成总进度，下载时记进导出审计。
fn events_export(client: &mut Client, job: &mut JobContext) -> anyhow::Result<JobOutput> {
    let params = job.params().clone();
    let filter = EventListFilter::with_unit(|key| params["query"][key].as_str().filter(|text| !text.is_empty()).map(str::to_string));
    let scope = scope_param(&params);
    let now = factory_now();
    job.progress(client, 0, 1, "读取异常事件")?;
    let counted: Vec<(reporting::EventRow, i64)> = {
        let mut read = snapshot(client)?;
        let rows = reporting::pg::event_rows(&mut read, &scope, &filter.base_filter(false, now.date_naive()), &now, None)?;
        let exempt = reporting::pg::event_exempt_shift_counts(&mut read, &rows, &now)?;
        read.commit()?;
        rows.into_iter().zip(exempt).collect()
    };
    let mut workbook = rust_xlsxwriter::Workbook::new();
    monthly_package::write_abnormal_rows(&mut workbook, &counted)?;
    let staged = job.staging_dir().join("events.xlsx");
    std::fs::write(&staged, workbook.save_to_buffer()?)?;
    let count = counted.len() as i64;
    job.progress(client, count, count, "生成 Excel")?;
    let file_name = format!("异常事件清单-{}.xlsx", now.format("%Y%m%d-%H%M"));
    Ok(JobOutput::with_file(format!("{count} 条异常事件已导出（筛选：{}）", filter.text_with_period()), file_name, XLSX, staged))
}

/// 标签 PDF：按登记时选定的设备（页面顺序）排版。
fn label_pdf(config: &MainConfig, client: &mut Client, job: &mut JobContext) -> anyhow::Result<JobOutput> {
    let params = job.params().clone();
    let ids: Vec<i64> = params["device_ids"].as_array().map(|list| list.iter().filter_map(Value::as_i64).collect()).unwrap_or_default();
    if ids.is_empty() {
        return Err(refused("所选范围内没有可打印标签的设备"));
    }
    job.progress(client, 0, ids.len() as i64 + 1, "读取设备档案")?;
    let found: Vec<Device> = {
        let mut read = snapshot(client)?;
        let mut found = Vec::with_capacity(ids.len());
        for id in &ids {
            if let Some(device) = devices::pg::get_device(&mut read, *id)? {
                found.push(device);
            }
        }
        read.commit()?;
        found
    };
    // 登记之后被停用的不打（二维码已作废，打出来也扫不了）；令牌按现在库里的取（登记后作废重发过的用新码）
    let active: Vec<&Device> = found.iter().filter(|d| d.retired_at.is_none()).collect();
    if active.is_empty() {
        return Err(refused("所选设备都已停用（报废），不再打印标签"));
    }
    let base = config.collector_public_url.trim_end_matches('/');
    let list: Vec<LabelDevice> = active
        .iter()
        .map(|d| LabelDevice { code: d.code.clone(), name: d.name.clone(), division: d.division.clone(), team: d.team.clone(), fill_url: format!("{base}/f/{}", d.qr_token) })
        .collect();
    job.progress(client, active.len() as i64, ids.len() as i64 + 1, "排版生成 PDF")?;
    let layout = labels::layout_of(params["layout"].as_str().unwrap_or(labels::DEFAULT_LAYOUT));
    let start_cell = params["start_cell"].as_u64().unwrap_or(1).max(1) as usize;
    let checklist = params["checklist"].as_bool().unwrap_or(true);
    let printed_on = param_text(&params, "printed_on");
    let pdf = labels::render_labels_pdf(&list, &layout, start_cell - 1, checklist, &printed_on);
    let staged = job.staging_dir().join("labels.pdf");
    std::fs::write(&staged, pdf)?;
    let scope = param_text(&params, "scope");
    let file_name = format!("二维码标签-{scope}-{}.pdf", printed_on.replace('-', ""));
    let skipped = ids.len() - active.len();
    let summary = if skipped > 0 {
        format!("{} 张标签已排版（{}）；其中 {skipped} 台登记后已停用或不在名单里，没有打", list.len(), layout.name)
    } else {
        format!("{} 张标签已排版（{}）", list.len(), layout.name)
    };
    Ok(JobOutput::with_file(summary, file_name, PDF, staged))
}

/// 补出汇总包：页面登记前已查过一遍，这里按执行时的库再查一遍（排队期间后台可能已出过）。
fn monthly_resend(config: &MainConfig, client: &mut Client, job: &mut JobContext) -> anyhow::Result<JobOutput> {
    let params = job.params().clone();
    let month = param_month(&params)?;
    let actor = param_text(&params, "actor");
    let label = month.label();
    let now = factory_now();
    if !monthly_package::is_month_sealed(month.last_day, &now) {
        return Err(refused(format!("点检月 {label} 还没封账，暂不生成汇总包")));
    }
    let existing: Option<(i64, bool)> = client
        .query_opt("SELECT version, stale FROM monthly_packages WHERE month_label=$1", &[&label])?
        .map(|r| -> anyhow::Result<(i64, bool)> { Ok((r.try_get(0)?, r.try_get::<_, i64>(1)? != 0)) })
        .transpose()?;
    match existing {
        Some((version, false)) => return Err(refused(format!("点检月 {label} 已是最新版 v{version}，没有新的期后调整"))),
        Some(_) => {}
        None => {
            if let Settlement::Waiting(reason) = monthly_package::pg::month_settlement(config, client, &month, &now)? {
                return Err(refused(format!("点检月 {label} 的封账版要等摆渡数据到齐才出：{reason}")));
            }
        }
    }
    job.progress(client, 0, 1, "生成汇总包")?;
    // 取数在只读事务里，登记版本是短写事务，文件改名在提交之后；同版本被后台抢先出了返回 None（重做无害）
    Ok(match monthly_package::pg::generate_monthly_package(config, client, month, &actor, &now)? {
        Some((filename, version)) => JobOutput::summary(format!("已生成 {filename}（v{version}）")),
        None => JobOutput::summary(format!("点检月 {label} 的这一版刚由后台生成，本次未重复生成，请到汇总包页下载")),
    })
}

/// 名单导入确认：归属/事业部范围复核（#29① + #49） → 认领 → 逐行短事务 → 收尾（`device_import::pg::commit_batch_as`，认领方为本任务，中途被打断时重试接着做（#57））。
fn roster_confirm(client: &mut Client, job: &mut JobContext) -> anyhow::Result<JobOutput> {
    let params = job.params().clone();
    let batch_id = param_i64(&params, "batch_id")?;
    let actor = param_text(&params, "actor");
    let divisions: Option<Vec<String>> =
        params["divisions"].as_array().map(|list| list.iter().filter_map(|d| d.as_str().map(str::to_string)).collect());
    let is_admin = params["is_admin"].as_bool().unwrap_or(false);
    let allowed = move |division: &str| divisions.as_ref().is_none_or(|list| list.iter().any(|d| d == division));
    let batch = device_import::pg::load_batch_for(client, batch_id, &actor, is_admin, &allowed)?;
    match batch.as_ref().map(|b| b.state.as_str()) {
        None => return Err(refused("批次不存在或无权操作")),
        Some(device_import::pg::STATE_COMMITTED) => {
            // 已提交过：本人提交的（多半是同一件任务重做：上一次提交后进程才死）按登记的逐行结果给结论；别人先提交的拒做。都不再写
            let by: Option<String> = client.query_one("SELECT committed_by FROM device_import_batches WHERE id=$1", &[&batch_id])?.try_get(0)?;
            if by.as_deref() != Some(actor.as_str()) {
                return Err(refused(format!("该批次已由 {} 提交过，不能重复提交", by.unwrap_or_default())));
            }
            let results = batch.and_then(|b| b.results).unwrap_or_default();
            return Ok(JobOutput::summary(format!("已提交：{}", results_text(&results))));
        }
        // 待确认，或提交中（本任务重做时接着做；别人在做或被别人接走由认领判拒做）
        Some(_) => {}
    }
    job.progress(client, 0, 1, "逐行提交")?;
    let today = factory_now().date_naive();
    let owner = device_import::pg::task_owner(job.task_id());
    match device_import::pg::commit_batch_as(client, batch_id, &actor, is_admin, &allowed, today, &owner) {
        Ok(results) => Ok(JobOutput::summary(format!("已提交：{}。配置包会在后台下一轮自动下发", results_text(&results)))),
        // 业务上做不了（没权限、已提交过、别人正在提交或已接走）：拒做不重试
        Err(error) if device_import::pg::is_refusal(&error) => Err(refused(format!("没有提交：{error}"))),
        // 其它都当临时故障交给重试：批次记着本任务是认领方，重试时从中断的那一行接着做，已落库的行不重做（#57）
        Err(error) => Err(error),
    }
}

fn results_text(results: &[(usize, String, bool, String)]) -> String {
    let failed = results.iter().filter(|r| !r.2).count();
    format!("成功 {} 行，失败 {failed} 行", results.len() - failed)
}
