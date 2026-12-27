//! 点检月封账、期后调整、点检月汇总包的 PostgreSQL 版（工单 #42）。
//!
//! 口径见上一级 `crate::monthly_package`：封账判定、点检月区间文字、文件名、工作簿写法（`assemble_workbook`）、
//! 封账版 v1 的四道检查的结论与说明文字都用上一级的同一份代码（`super::` 的纯函数），这里只换取数与写库的写法。
//! 期后修订单（`submit_post_close_revision`）还没有 PostgreSQL 版：它要调 `corrections::apply_correction` 的 PostgreSQL 版，那个还没有。
//!
//! 锁顺序（写操作规矩三、五；工单 #42 第 6 条）：`monthly_packages` 每个点检月一行，是全厂共用的热点行。
//! 写事务里先锁设备行（升序）→ 写设备名下的行 → 最后才碰这一行，两条事务就不会互相等成死锁环，热点行的行锁也只占到提交前的最后一小段。
//!
//! 出包（#15 写锁口径在 PostgreSQL 下的做法）：
//!   ① [`prepare_package`]：在一个只读的可重复读事务里取齐本版的全部数据（期后调整、统计、异常清单、矩阵出自同一份快照），
//!      事务外生成工作簿、写临时文件（.part），全程不占任何写锁；
//!   ② [`commit_package`]：一个短写事务登记本版——先插 `monthly_package_files`（主键（月, 版本）兜底：别人已出了这一版就插不进），
//!      再把本版列出的期后调整记为计入本版、留痕，最后锁住该月 `monthly_packages` 行、按「当前版本号 = 准备时看到的版本号」条件更新；
//!      任何一步发现别人已出了这一版（改到 0 行）就整个回滚、删掉自己的临时文件、返回 None。提交之后才把临时文件改名为正式文件
//!      （事务体可能被重跑，改名不能放在事务里）。两个执行者同时出同一月的包，只出一版、只留一个文件、版本号不跳。

use super::{
    ACTOR_AUTO_REVISION, ACTOR_AUTO_SEAL, Adjustment, PackageData, PreparedPackage, Settlement, WAITING_IMPORTS, abnormal_filter, assemble_workbook,
    ferry_note_of, inspection_month_of, is_month_sealed, month_of_label, month_sealed_at, monthly_dir, outage_wait, previous_inspection_month, save_part,
    settlement_freeze_first_day, sheet_adjustments, sort_package_devices, unfrozen_wait, unlisted_ids, version_note, watermark_wait,
};
use crate::MainConfig;
use crate::durable_fs;
use crate::pg::write_tx;
use crate::pilot::ShiftView;
use crate::store::now_text;
use crate::store::pg::audit;
use chrono::NaiveDate;
use ei_core::calendar::{FactoryTime, InspectionMonth, factory_now, moment_text};
use postgres::{Client, GenericClient, IsolationLevel, Transaction};
use std::collections::HashMap;

/// 某点检月的数据发生了变化：已封账的记一条期后调整说明并把该月汇总包标为待出修订版；未封账的什么都不做
/// （封账前汇总包还没生成，生成时自然包含）。返回是否记了期后调整。
///
/// 在调用方的写事务里调用、随引起它的数据变更一起提交。**必须放在调用方事务的最后**：它会改 `monthly_packages` 的该月行
/// （全厂共用热点行），调用方锁设备、写设备名下的行都要在它之前做完（见模块说明的锁顺序）。
/// 同一事务里调用多次没关系（同一行的锁已在手里）。
pub fn record_month_change(tx: &mut Transaction<'_>, day: NaiveDate, kind: &str, detail: &str, actor: &str, now: &FactoryTime) -> anyhow::Result<bool> {
    if !is_month_sealed(day, now) {
        return Ok(false);
    }
    let label = inspection_month_of(day).label();
    tx.execute(
        "INSERT INTO post_close_adjustments(month_label, kind, detail, actor, created_at) VALUES ($1,$2,$3,$4,$5)",
        &[&label, &kind, &detail, &actor, &moment_text(now)],
    )?;
    tx.execute("UPDATE monthly_packages SET stale=1 WHERE month_label=$1", &[&label])?;
    Ok(true)
}

/// 某点检月的全部期后调整（按登记顺序）。只读。
pub fn month_adjustments(db: &mut impl GenericClient, label: &str) -> anyhow::Result<Vec<Adjustment>> {
    Ok(db
        .query("SELECT id, kind, detail, actor, created_at, package_version FROM post_close_adjustments WHERE month_label=$1 ORDER BY id", &[&label])?
        .iter()
        .map(|row| Adjustment { id: row.get(0), kind: row.get(1), detail: row.get(2), actor: row.get(3), created_at: row.get(4), package_version: row.get(5) })
        .collect())
}

/// 月统计页上的摆渡数据说明（#24）：出这一版时摆渡数据到齐了没有、凭什么说到齐。只读。
pub fn ferry_note(db: &mut impl GenericClient, month: &InspectionMonth) -> anyhow::Result<String> {
    Ok(ferry_note_of(crate::ferry_link::pg::watermark(db)?, month))
}

/// 取一版汇总包的全部数据（（修订版才有的）期后调整说明 + 月统计 + 异常清单 + 每台设备一页矩阵，见 `PackageData`）。只读；[`prepare_package`] 在一个只读的可重复读事务里调用。
/// 全部设备的判定账只载一次，月统计与每台一页的矩阵都用它；异常清单与页面导出同一份取数。
pub(crate) fn package_data(db: &mut impl GenericClient, month: &InspectionMonth, now: &FactoryTime) -> anyhow::Result<PackageData> {
    let mut devices = crate::devices::pg::all_devices(db)?;
    sort_package_devices(&mut devices);
    let rows = crate::reporting::pg::event_rows(db, &crate::scope::Scope::whole_factory(), &abnormal_filter(month), now, None)?;
    let exempt = crate::reporting::pg::event_exempt_shift_counts(db, &rows, now)?;
    let events = rows.into_iter().zip(exempt).collect();
    let ledger = crate::ledger::pg::load(db, devices.clone(), month.first_day, month.last_day)?;
    let tally = crate::ledger::tally_ledger(&ledger, month.first_day, month.last_day, now, &ShiftView::everything());
    let matrices = devices
        .iter()
        .map(|device| crate::reporting::pg::build_matrix_from_ledger(db, &ledger, device, *month, now, &ShiftView::everything()))
        .collect::<anyhow::Result<Vec<_>>>()?;
    Ok(PackageData { devices, tally, events, matrices })
}

/// 只读段：在一个只读的可重复读事务里读版本号、期后调整与业务数据（同一份快照），
/// 提交这个只读事务后再生成工作簿、写 .part。全程不执行写语句、不占写锁；失败时不留 .part 残件。
pub fn prepare_package(config: &MainConfig, client: &mut Client, month: InspectionMonth, now: &FactoryTime) -> anyhow::Result<PreparedPackage> {
    let label = month.label();
    let (version, adjustments, note, data) = {
        let mut read = client.build_transaction().isolation_level(IsolationLevel::RepeatableRead).read_only(true).start()?;
        let latest: Option<i64> = read.query_one("SELECT MAX(version) FROM monthly_package_files WHERE month_label=$1", &[&label])?.get(0);
        let adjustments = month_adjustments(&mut read, &label)?;
        let note = ferry_note(&mut read, &month)?;
        let data = package_data(&mut read, &month, now)?;
        read.commit()?;
        (latest.unwrap_or(0) + 1, adjustments, note, data)
    };
    let listed_in_sheet = sheet_adjustments(&adjustments);
    let mut workbook = assemble_workbook(&month, now, (version > 1).then_some((version, listed_in_sheet.as_slice())), &note, &data)?;
    let (filename, part_path) = save_part(config, &month, version, &mut workbook)?;
    Ok(PreparedPackage { month, version, filename, part_path, listed_adjustment_ids: unlisted_ids(&adjustments) })
}

/// 登记版本时发现别人已出了这一版（或更新的版）：事务体返回它，整个事务回滚。
#[derive(Debug)]
struct VersionTaken;

impl std::fmt::Display for VersionTaken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("同月这一版汇总包已被别处登记")
    }
}

impl std::error::Error for VersionTaken {}

/// 登记一版汇总包的写事务体（可被整段重跑，只有库操作）。顺序见模块说明：版本文件行（主键兜底）→ 期后调整计入本版 → 留痕 →
/// 最后锁该月汇总包行、在锁下看还有没有没计入的调整、按准备时看到的版本号条件更新。发现版本被占返回 [`VersionTaken`]。
fn register_version(tx: &mut Transaction<'_>, label: &str, version: i64, filename: &str, adjustment_ids: &[i64], actor: &str) -> anyhow::Result<()> {
    let generated_at = now_text();
    let inserted = tx.execute(
        "INSERT INTO monthly_package_files(month_label, version, filename, generated_at, generated_by, note) VALUES ($1,$2,$3,$4,$5,$6) \
         ON CONFLICT (month_label, version) DO NOTHING",
        &[&label, &version, &filename, &generated_at, &actor, &version_note(version)],
    )?;
    if inserted == 0 {
        return Err(VersionTaken.into());
    }
    // 只把本版快照里已有的调整计入本版；生成期间新到的保持未计入，汇总包仍待出修订版
    tx.execute("UPDATE post_close_adjustments SET package_version=$1 WHERE id = ANY($2) AND package_version IS NULL", &[&version, &adjustment_ids])?;
    audit(tx, actor, "生成点检月汇总包", &format!("{label} v{version}"))?;
    // 全厂共用的汇总包行最后碰：先锁住它（期后调整登记 record_month_change 也改这一行），锁下再看有没有没计入的调整——
    // 读委托提交级别下这条查询是新快照，锁前已提交的调整都看得见；锁后才到的调整会在我们提交后把 stale 再置 1
    tx.query_opt("SELECT version FROM monthly_packages WHERE month_label=$1 FOR UPDATE", &[&label])?;
    let still_stale: bool =
        tx.query_one("SELECT EXISTS(SELECT 1 FROM post_close_adjustments WHERE month_label=$1 AND package_version IS NULL)", &[&label])?.get(0);
    let changed = tx.execute(
        "INSERT INTO monthly_packages(month_label, filename, generated_at, generated_by, stale, version) VALUES ($1,$2,$3,$4,$5,$6) \
         ON CONFLICT (month_label) DO UPDATE SET filename=EXCLUDED.filename, generated_at=EXCLUDED.generated_at, \
         generated_by=EXCLUDED.generated_by, stale=EXCLUDED.stale, version=EXCLUDED.version WHERE monthly_packages.version=$7",
        &[&label, &filename, &generated_at, &actor, &i64::from(still_stale), &version, &(version - 1)],
    )?;
    if changed == 0 {
        return Err(VersionTaken.into());
    }
    Ok(())
}

/// 登记之后、改名之前中断（断电、进程被杀、提交时断了连接）的汇总包，文件还卡在临时名上：过了宽限把它改回正式名，返回补好几个。
///
/// 只认「库里登记了、正式文件不在、同名的临时文件恰好剩一个」：同月几处同时生成时，没登记上的那几处当场就删掉自己的临时文件，
/// 过了宽限还在的就是登记了的那份；真剩了几份分不清是谁的，不猜，记日志请人看。没有登记的临时文件不动。
pub fn place_registered(config: &MainConfig, db: &mut impl GenericClient) -> anyhow::Result<usize> {
    let directory = monthly_dir(config);
    let Ok(entries) = std::fs::read_dir(&directory) else { return Ok(0) };
    // 正式文件名 → 过了宽限的临时文件（临时名是「正式名.随机段.part」，见 save_part）
    let mut leftovers: HashMap<String, Vec<std::path::PathBuf>> = HashMap::new();
    for entry in entries.flatten() {
        let settled = entry.metadata().and_then(|m| m.modified()).ok().and_then(|at| at.elapsed().ok()).is_some_and(|age| age >= PLACE_GRACE);
        let name = entry.file_name().to_string_lossy().into_owned();
        let stem = name.strip_suffix(".part").and_then(|rest| rest.rsplit_once('.'));
        if let Some((filename, _)) = stem.filter(|_| settled) {
            leftovers.entry(filename.to_string()).or_default().push(entry.path());
        }
    }
    let mut placed = 0;
    for (filename, parts) in leftovers {
        let registered: bool = db.query_one("SELECT EXISTS(SELECT 1 FROM monthly_package_files WHERE filename=$1)", &[&filename])?.get(0);
        let final_path = directory.join(&filename);
        if !registered || final_path.exists() {
            continue;
        }
        let [part] = parts.as_slice() else {
            tracing::error!("[汇总包] {filename} 已登记但正式文件不在，临时文件有 {} 份分不清是哪份，请到 {} 看", parts.len(), directory.display());
            continue;
        };
        std::fs::rename(part, &final_path)?;
        durable_fs::sync_dir(&directory)?;
        tracing::warn!("[汇总包] {filename} 登记后没来得及改成正式名，已补上");
        placed += 1;
    }
    Ok(placed)
}

/// 临时文件放了这么久才去认领：正在出包的那一处从写完到登记只要几秒，别抢它的。
const PLACE_GRACE: std::time::Duration = std::time::Duration::from_secs(120);

/// 写库段（做法见模块说明）：判重 → 期后调整计入本版、登记版本、审计 → 提交 → 临时文件改名为正式文件。返回（文件名, 版本号）；同月这一版已被别处出了返回 None
/// （自己的临时文件已删）。事务提交后才把临时文件改名为正式文件：改名失败、或改名前中断的，由 [`place_registered`] 在下一轮检查时补上。
pub fn commit_package(config: &MainConfig, client: &mut Client, prepared: PreparedPackage, actor: &str) -> anyhow::Result<Option<(String, i64)>> {
    let PreparedPackage { month, version, filename, part_path, listed_adjustment_ids } = prepared;
    let label = month.label();
    let registered = write_tx(client, "登记点检月汇总包", |tx| register_version(tx, &label, version, &filename, &listed_adjustment_ids, actor));
    if let Err(error) = registered {
        if !crate::pg::commit_unknown(&error) {
            let _ = std::fs::remove_file(&part_path);
        }
        return if error.downcast_ref::<VersionTaken>().is_some() { Ok(None) } else { Err(error) };
    }
    let final_path = monthly_dir(config).join(&filename);
    std::fs::rename(&part_path, &final_path)
        .and_then(|()| durable_fs::sync_dir(&monthly_dir(config)))
        .map_err(|error| anyhow::anyhow!("汇总包 {label} v{version} 已登记，但临时文件改名为正式文件失败，十分钟后会自动再试（临时文件在 {}）：{error}", part_path.display()))?;
    Ok(Some((filename, version)))
}

/// 生成某点检月的汇总包：没有则出封账版 v1，已有则出下一个修订版（附期后调整说明），旧版文件保留不覆盖。
/// 返回（文件名, 版本号）；同月被别处抢先出了同一版本时返回 None。
pub fn generate_monthly_package(
    config: &MainConfig,
    client: &mut Client,
    month: InspectionMonth,
    actor: &str,
    now: &FactoryTime,
) -> anyhow::Result<Option<(String, i64)>> {
    let prepared = prepare_package(config, client, month, now)?;
    commit_package(config, client, prepared, actor)
}

/// 摆渡收件箱或导入队列里还有没导入完的包（摆渡宽限以「数据导入完成」为准，#4 第 5 条①；队列用 `worker::queue::stats` 的按种类未完成条数）。只读。
pub fn imports_pending(config: &MainConfig, db: &mut impl GenericClient) -> anyhow::Result<bool> {
    if crate::ferry_import::pg::inbox_has_unimported(&config.ferry_inbox) {
        return Ok(true);
    }
    crate::workbench::pg::import_tasks_waiting(db)
}

/// 封账版 v1 出包前的四道检查（#24，规则见上一级模块说明）。只读，不占写锁；③④只在①②过了之后才查。
pub fn month_settlement(config: &MainConfig, db: &mut impl GenericClient, month: &InspectionMonth, now: &FactoryTime) -> anyhow::Result<Settlement> {
    if imports_pending(config, db)? {
        return Ok(Settlement::Waiting(WAITING_IMPORTS.into()));
    }
    if let Some(reason) = watermark_wait(crate::ferry_link::pg::watermark(db)?, month) {
        return Ok(Settlement::Waiting(reason));
    }
    let pending_outages: Vec<String> =
        db.query("SELECT down_since FROM ferry_link_outages WHERE rejudged_at IS NULL ORDER BY id", &[])?.iter().map(|row| row.get(0)).collect();
    if let Some(reason) = outage_wait(&pending_outages, month) {
        return Ok(Settlement::Waiting(reason));
    }
    let unfrozen = crate::ledger::pg::unfrozen_missing_shifts(db, now, settlement_freeze_first_day(month, now), month.last_day)?.len();
    Ok(unfrozen_wait(unfrozen).map_or(Settlement::Ready, Settlement::Waiting))
}

/// 封账时刻起自动生成上一点检月的汇总包（业务规格 第 7 条：21 日 06:00 系统自动生成上一点检月的全套汇总）。返回生成的文件名；没有生成返回 None。
/// 规则（#24 加了摆渡到齐检查）：
///   - 过了封账时刻、上一点检月还没有汇总包，且 [`month_settlement`] 判摆渡数据已到齐，就出封账版 v1
///     （停机错过 21 日的，开机后第一次检查补出，仍是 v1）；还在等的本轮不出、记日志，下轮再查；
///   - 任何已封账点检月有了期后调整（stale=1）就出下一个修订版（一次检查出一个）；收件箱里有待导入的包时先等导入完。
/// 收连接：检查都是只读查询，出包自己开只读事务与短写事务。
///
/// 找待出修订版的月份时，除了 `stale=1`，还认「有还没计入任何一版的期后调整」的月份：SQLite 单写者下两者总是一致；
/// PostgreSQL 下若一条期后调整恰在登记封账版 v1 的事务读完之后、汇总包行还没提交时提交（它改不到还不存在的汇总包行），
/// stale 会漏标，这样下一轮照样出修订版，不会漏。
pub fn ensure_previous_month_package(config: &MainConfig, client: &mut Client, now: &FactoryTime) -> anyhow::Result<Option<String>> {
    if imports_pending(config, client)? {
        return Ok(None);
    }
    let month = previous_inspection_month(now.date_naive());
    let exists: bool = client.query_one("SELECT EXISTS(SELECT 1 FROM monthly_packages WHERE month_label=$1)", &[&month.label()])?.get(0);
    if !exists && *now >= month_sealed_at(&month) {
        match month_settlement(config, client, &month, now)? {
            Settlement::Ready => return Ok(generate_monthly_package(config, client, month, ACTOR_AUTO_SEAL, now)?.map(|(name, _)| name)),
            Settlement::Waiting(reason) => tracing::info!("[定时] 点检月 {} 已封账，封账版等摆渡数据到齐：{reason}", month.label()),
        }
    }
    let stale: Option<String> = client
        .query_opt(
            "SELECT p.month_label FROM monthly_packages p WHERE p.stale=1 \
             OR EXISTS(SELECT 1 FROM post_close_adjustments a WHERE a.month_label=p.month_label AND a.package_version IS NULL) \
             ORDER BY p.month_label LIMIT 1",
            &[],
        )?
        .map(|row| row.get(0));
    let Some(stale_month) = stale.as_deref().and_then(month_of_label) else { return Ok(None) };
    Ok(generate_monthly_package(config, client, stale_month, ACTOR_AUTO_REVISION, now)?.map(|(name, _)| name))
}

/// 后台汇总包线程调用的一轮检查（worker/pg.rs，每 MONTHLY_CHECK_INTERVAL 一次）。
pub fn run_monthly_check(config: &MainConfig, client: &mut Client) -> anyhow::Result<()> {
    place_registered(config, client)?;
    if let Some(filename) = ensure_previous_month_package(config, client, &factory_now())? {
        tracing::info!("[定时] 已自动生成点检月汇总包 {filename}");
    }
    Ok(())
}

/// 期后修订单（#4 第 2 条⑥、#10 第 2 条）：只对已封账点检月、只以当前版为底、原因必填。
/// 以当前版为底生成一个修订版本（来源「期后修订」，旧版本全部保留）+ 修订单 + 期后调整说明，该点检月汇总包随后出修订版。
/// 数值超限按记录固化的阈值自动判异常；涉及正常↔异常的项重算异常事件链；把异常改回正常的同时重置本班复核状态。
/// 生成修订版本与后台更正共用 `corrections::pg::apply_correction`（锁设备、锁下重读底版、条件更新旧版，期后调整登记在其中），
/// 之后在同一个短事务里登记修订单。返回修订单编号；拒绝时 Err 是 `CorrectionRefused`（可 downcast 取出说明）。
/// 几个人同时以同一版为底提交只成一份：后到的在设备锁下读到底版已被取代，被拒绝。
pub fn submit_post_close_revision(
    client: &mut Client,
    submission_id: i64,
    wanted: &HashMap<i64, super::WantedItem>,
    reason: &str,
    actor: &str,
    now: &FactoryTime,
) -> anyhow::Result<i64> {
    use crate::corrections::pg::{apply_correction, submission_head};
    use crate::corrections::{CorrectionRefused, ItemInput, KIND_POST_CLOSE_REVISION};
    let refuse = |text: &str| -> anyhow::Error { CorrectionRefused(text.into()).into() };
    let reason = super::clip(reason, super::EDIT_REASON_MAX_CHARS);
    let new_values: std::collections::BTreeMap<i64, ItemInput> =
        wanted.iter().map(|(id, w)| (*id, ItemInput { status: w.status, value: w.value.clone(), note: w.note.clone() })).collect();
    write_tx(client, "期后修订单", |tx| {
        let Some(head) = submission_head(tx, submission_id)? else { return Err(refuse("找不到这条记录")) };
        if head.record_state != "current" {
            return Err(refuse("只能以当前版为底提交期后修订单"));
        }
        let Some(day) = ei_core::calendar::parse_date(&head.biz_date) else {
            return Err(refuse("记录的班次信息不完整，不能修订"));
        };
        if !is_month_sealed(day, now) {
            return Err(refuse("该点检月还没封账，请直接用「后台更正」"));
        }
        let new_id = apply_correction(tx, &head, &new_values, &reason, actor, KIND_POST_CLOSE_REVISION, now)?;
        let changes: String = tx.query_one("SELECT changes FROM record_corrections WHERE submission_id=$1", &[&new_id])?.get(0);
        let row = tx.query_one(
            "INSERT INTO post_close_revisions(month_label, device_id, submission_id, revised_submission_id, reason, changes, requested_by, requested_at) \
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8) RETURNING id",
            &[&inspection_month_of(day).label(), &head.device_id, &submission_id, &new_id, &reason, &changes, &actor, &moment_text(now)],
        )?;
        Ok(row.get(0))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MainConfig;
    use crate::monthly_package::{Settlement, WantedItem, month_last_freeze_at, month_sealed_at};
    use crate::pg::testing::TestDb;
    use crate::pg::write_tx;
    use crate::tests_expect::Placeholders;
    use crate::tests_pgweb::{PgFixture, pg_first_item_name, pg_fixture, pg_submission};
    use calamine::Reader;
    use chrono::Duration;
    use ei_core::calendar::{InspectionMonth, Shift, shift_times};
    use ei_core::item_rules::Status;
    use std::sync::{Arc, Barrier};

    fn snapshot_pg(client: &mut postgres::Client) -> (Vec<(String, String, String, String)>, Vec<(String, i64)>) {
        let adjustments = client
            .query("SELECT month_label, kind, detail, actor FROM post_close_adjustments ORDER BY id", &[])
            .unwrap()
            .iter()
            .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
            .collect();
        let packages = client
            .query("SELECT month_label, stale FROM monthly_packages ORDER BY month_label", &[])
            .unwrap()
            .iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect();
        (adjustments, packages)
    }

    /// 业务规格 第 7 条（21 日 06:00 封账）、#4 第 5 条③（封账后的改动记期后调整、出修订版）；#74④ 起期望值写在用例里。
    /// 守的规则：封账时刻之前的改动不记；从封账那一刻起（含那一刻）每件事记一条期后调整，并把该月的汇总包标成「待出修订版」。
    #[test]
    fn 封账前的改动不记期后调整_封账那一刻起每件记一条并把汇总包标成待出修订版() {
        let Some(db) = TestDb::create() else { return };
        let day = chrono::NaiveDate::from_ymd_opt(2026, 11, 3).unwrap();
        let month = inspection_month_of(day);
        let seal = month_sealed_at(&month);
        /// 2026-11-03 所在的点检月
        const MONTH_LABEL: &str = "2026-10-21 ~ 2026-11-20";
        assert_eq!(month.label(), MONTH_LABEL);
        let mut client = db.app_client();
        client.execute("INSERT INTO monthly_packages(month_label, filename, generated_at, generated_by) VALUES ($1,'a.xlsx','x','y')", &[&MONTH_LABEL]).unwrap();
        // （登记时刻, 说明, 记不记）
        let cases = [(seal - Duration::minutes(1), "未封账", false), (seal, "已封账", true), (seal + Duration::days(3), "封账后三天", true)];
        for (now, detail, recorded) in cases {
            let got = write_tx(&mut client, "测试期后调整", |tx| record_month_change(tx, day, "测试", detail, "测试", &now)).unwrap();
            assert_eq!(got, recorded, "{detail}");
        }
        let (adjustments, packages) = snapshot_pg(&mut client);
        let row = |detail: &str| (MONTH_LABEL.to_string(), "测试".to_string(), detail.to_string(), "测试".to_string());
        assert_eq!(adjustments, vec![row("已封账"), row("封账后三天")], "封账前那一件没记");
        const STALE: i64 = 1;
        assert_eq!(packages, vec![(MONTH_LABEL.to_string(), STALE)], "汇总包标成待出修订版");
    }

    #[test]
    fn 多线程同时登记_每件事各记一条_汇总包行只标一次待出() {
        let Some(db) = TestDb::create() else { return };
        let day = chrono::NaiveDate::from_ymd_opt(2026, 11, 3).unwrap();
        let month = inspection_month_of(day);
        let now = month_sealed_at(&month) + Duration::hours(1);
        db.app_client()
            .execute("INSERT INTO monthly_packages(month_label, filename, generated_at, generated_by) VALUES ($1,'a.xlsx','x','y')", &[&month.label()])
            .unwrap();
        let threads = 8;
        let barrier = Arc::new(Barrier::new(threads));
        let handles: Vec<_> = (0..threads)
            .map(|i| {
                let (barrier, mut client) = (barrier.clone(), db.app_client());
                std::thread::spawn(move || {
                    barrier.wait();
                    write_tx(&mut client, "并发期后调整", |tx| record_month_change(tx, day, "测试", &format!("第 {i} 件"), "测试", &now)).unwrap()
                })
            })
            .collect();
        assert!(handles.into_iter().all(|h| h.join().unwrap()));
        let mut client = db.app_client();
        let (adjustments, packages) = snapshot_pg(&mut client);
        assert_eq!(adjustments.len(), threads);
        assert_eq!(packages, vec![(month.label(), 1)]);
    }

    // -----------------------------------------------------------------------------------------
    // 汇总包出包、封账版四道检查、自动出包（#42 其余函数）
    // -----------------------------------------------------------------------------------------

    /// 业务月离此刻多少个点检月、设备建档往前推多少天（工单 #98，做法与理由同 `tests_monthly.rs` 的同名常量，#81①）：
    /// 业务月原先写死 2026 年 1 月，而设备建档时刻是「此刻往前 800 天」；真实时钟走过 2028 年 3 月底，设备就变成晚于业务月才建档，
    /// 业务月里再也造不出漏检。改成跟着此刻走的「去年同期」：早已封账，又远在 800 天之内。
    const BUSINESS_MONTHS_BACK: u32 = 12;
    const DEVICE_BACKDATE_DAYS: i64 = 800;

    /// today 所在点检月往前数 [`BUSINESS_MONTHS_BACK`] 个点检月（不碰时钟，便于用显式日期验证）。
    fn business_month_as_of(today: NaiveDate) -> InspectionMonth {
        inspection_month_of(inspection_month_of(today).last_day.checked_sub_months(chrono::Months::new(BUSINESS_MONTHS_BACK)).unwrap())
    }

    /// 业务月，由此刻推出。整个测试进程只取一次此刻，一条用例前后取到的是同一个月（哪怕恰好跑在 21 日零点前后）。
    fn business_month() -> InspectionMonth {
        static MONTH: std::sync::OnceLock<InspectionMonth> = std::sync::OnceLock::new();
        *MONTH.get_or_init(|| business_month_as_of(ei_core::calendar::factory_now().date_naive()))
    }

    // 期望文字按命名规则在用例里另写一遍，不调产品代码的同名函数（那样成了自己比自己）。

    /// 业务月的区间文字：<首日> ~ <末日>，如「2025-12-21 ~ 2026-01-20」。
    fn month_label() -> String {
        format!("{} ~ {}", business_month().first_day, business_month().last_day)
    }

    /// 某个点检月第 version 版的文件名：封账版如「点检月汇总_2026-01（1221-0120）.xlsx」，之后各版加「_修订版v2」。
    fn package_file_of(month: &InspectionMonth, version: u32) -> String {
        let revised = if version == 1 { String::new() } else { format!("_修订版v{version}") };
        format!("点检月汇总_{}（{}-{}）{revised}.xlsx", month.last_day.format("%Y-%m"), month.first_day.format("%m%d"), month.last_day.format("%m%d"))
    }

    fn package_file(version: u32) -> String {
        package_file_of(&business_month(), version)
    }

    /// 封账（截止月 21 日 06:00）后一小时：21 日 07:00。
    fn after_seal() -> FactoryTime {
        month_sealed_at(&business_month()) + Duration::hours(1)
    }

    /// 业务月截止月的某一天（1–20 日都在业务月里；21 日是封账那天）。
    fn on_day(day: u32) -> NaiveDate {
        chrono::Datelike::with_day(&business_month().last_day, day).unwrap()
    }

    /// 工单 #98：业务月由时钟推出之后，立单时的取值与原先写死的逐字相同（期望口径没有变）；
    /// 逐日走十年，业务月始终早已封账、整月晚于设备建档。用显式日期验证，不依赖真实此刻。
    #[test]
    fn 业务月由时钟推出_立单时就是原先写死的2026年1月_往后始终晚于设备建档() {
        let day = |year: i32, month: u32, day: u32| NaiveDate::from_ymd_opt(year, month, day).unwrap();
        let on_ticket_day = business_month_as_of(day(2026, 12, 30));
        assert_eq!(on_ticket_day.label(), "2025-12-21 ~ 2026-01-20");
        assert_eq!(package_file_of(&on_ticket_day, 1), "点检月汇总_2026-01（1221-0120）.xlsx");
        assert_eq!(package_file_of(&on_ticket_day, 2), "点检月汇总_2026-01（1221-0120）_修订版v2.xlsx");
        let mut today = day(2026, 12, 30);
        while today < day(2036, 12, 30) {
            let month = business_month_as_of(today);
            assert!(month.last_day + Duration::days(crate::ledger::FREEZE_LOOKBACK_DAYS) < today, "{today}：业务月早已封账");
            assert!(month.first_day > today - Duration::days(DEVICE_BACKDATE_DAYS), "{today}：业务月晚于设备建档");
            today += Duration::days(1);
        }
    }

    /// 封账那天（截止月 21 日）的某个钟点，页面与汇总包里的写法，如「2026-01-21 07:00」。
    fn sealed_at(clock: &str) -> String {
        format!("{} {clock}", on_day(21))
    }

    /// 业务月的场景（经真实导入造数据）；以下注释里的「01-10」「01-21」这类日期都以 2026 年 1 月这个点检月为例，实际月份随此刻走：
    /// 101-01 在 01-10 早班报「主轴运转声音」异常、01-11 中班恢复正常（事件关闭）；101-02 在 01-12 早班报同一项异常、没恢复；
    /// 这三条记录都在各自班次开始后 10 分钟收妥。101-01、101-02、201-01 三台的建档时刻前推到业务月之前（其余班次都判漏检），
    /// 另外五台是用例运行时才建档的（业务月里还没有这台设备，不检）。
    /// 201-01 另登记一段 01-05 ~ 01-08 的闲置：登记发生在用例运行的此刻，晚于这些班次出结论的时点，不追溯，这几班照旧是漏检。
    /// 导入都发生在封账之后，各记一条「封账后到达的点检记录」期后调整。
    fn seed_month(fx: &PgFixture) {
        let import = |code: &str, uuid: &str, day: NaiveDate, shift: Shift, abnormal: bool| {
            let device = fx.backdate(&fx.device(code), DEVICE_BACKDATE_DAYS);
            let item = pg_first_item_name(fx, &device);
            let received = shift_times(day, shift).starts_at + Duration::minutes(10);
            let items: Vec<&str> = if abnormal { vec![item.as_str()] } else { Vec::new() };
            fx.import(&pg_submission(fx, &device, uuid, day, shift, received, &items));
        };
        import("101-01", "uuid-pgmonth-1", on_day(10), Shift::Early, true);
        import("101-01", "uuid-pgmonth-2", on_day(11), Shift::Mid, false);
        import("101-02", "uuid-pgmonth-3", on_day(12), Shift::Early, true);
        let idle = fx.backdate(&fx.device("201-01"), DEVICE_BACKDATE_DAYS);
        write_tx(&mut fx.client(), "登记闲置", |tx| crate::devices::pg::set_status(tx, idle.id, "闲置", on_day(5), Some(on_day(8)), "测试", "测试")).unwrap();
    }

    type Book = Vec<(String, Vec<Vec<String>>)>;

    /// 打开汇总包，读出每页每格（页名, 行×列文字）；每页第一行记这一页从哪一格起有内容。
    fn read_book(config: &MainConfig, filename: &str) -> Book {
        let mut book = calamine::open_workbook_auto(crate::monthly_package::monthly_dir(config).join(filename)).unwrap();
        book.sheet_names()
            .into_iter()
            .map(|name| {
                let range = book.worksheet_range(&name).unwrap();
                let mut rows = vec![vec![format!("{:?}", range.start())]];
                rows.extend(range.rows().map(|row| row.iter().map(|cell| cell.to_string()).collect()));
                (name, rows)
            })
            .collect()
    }

    // ---- 汇总包的期望内容（业务规格 第 7 条「矩阵 + 统计 + 异常清单」）：逐页逐行逐格写明 ----

    /// 每页从左上角第一格起写
    const SHEET_STARTS_AT_TOP_LEFT: &str = "Some((0, 0))";

    /// 一页的期望：各行写到最后一个有字的格为止，右边不足这一页宽度的补空格。
    fn sheet(name: &str, width: usize, rows: Vec<Vec<String>>) -> (String, Vec<Vec<String>>) {
        let mut all = vec![vec![SHEET_STARTS_AT_TOP_LEFT.to_string()]];
        for mut row in rows {
            assert!(row.len() <= width, "{name}：期望的一行比这一页还宽");
            row.resize(width, String::new());
            all.push(row);
        }
        (name.to_string(), all)
    }

    fn cells(texts: &[&str]) -> Vec<String> {
        texts.iter().map(|text| text.to_string()).collect()
    }

    /// 业务月的每一天（上月 21 日至本月 20 日，28–31 天，随上月天数变）。
    fn month_days() -> Vec<NaiveDate> {
        let month = business_month();
        month.first_day.iter_days().take_while(|day| *day <= month.last_day).collect()
    }

    /// 样例模板的 11 个点检项（矩阵页一项一行）；第一项是场景里报异常的那一项。
    const ITEMS: [&str; 11] =
        ["主轴运转声音", "润滑油油位", "导轨润滑油膜", "液压系统油压", "气源处理压力", "电气柜内温度", "冷却液液位", "防护门安全联锁", "急停按钮功能", "排屑器运转", "地脚螺栓紧固"];
    const ABNORMAL_ITEM: &str = ITEMS[0];

    /// 场景里有记录的班次：（设备, 日, 班次, 那一项的记号）。有记录的班次其余各项都是 ✓。
    const RECORDED: [(&str, u32, Shift, &str); 3] = [("101-01", 10, Shift::Early, "✗"), ("101-01", 11, Shift::Mid, "✓"), ("101-02", 12, Shift::Early, "✗")];

    /// 矩阵页一天三列的先后：早、中、晚（一天之内按交接先后排，晚班排最后）。
    const MATRIX_SHIFTS: [(Shift, &str); 3] = [(Shift::Early, "早"), (Shift::Mid, "中"), (Shift::Night, "晚")];
    const MATRIX_LEGEND: &str = "✓ 正常　✗ 异常　免 例外申报免检　补 事后补报免检　调 设备调拨，那天不在本事业部名下　停 设备闲置/封存/停运　漏 漏检　摆 摆渡失败待核　— 本班不检　· 未到期　* 被修改过（有多个版本）　灰底无 当时无此项（那一班生效的模板版本里没有这一项）";

    /// 一台设备的矩阵页：没有记录的班次整月都是 `unrecorded`（「漏」= 该检没检；「—」= 那时还没有这台设备，不检）。
    fn matrix_sheet(code: &str, name: &str, unrecorded: &str) -> (String, Vec<Vec<String>>) {
        let days = month_days();
        let mut dates = cells(&["点检项"]);
        let mut shifts = cells(&[""]);
        for day in &days {
            // 日期只写在这一天三列的第一列上
            dates.extend([day.format("%m-%d").to_string(), String::new(), String::new()]);
            shifts.extend(MATRIX_SHIFTS.iter().map(|(_, short)| short.to_string()));
        }
        let mut rows = vec![cells(&[&format!("{code} {name} 点检月矩阵（{}）", month_label())]), cells(&[MATRIX_LEGEND]), dates, shifts];
        for item in ITEMS {
            let mut row = cells(&[item]);
            for day in &days {
                for (shift, _) in MATRIX_SHIFTS {
                    let recorded = RECORDED.iter().find(|(device, date, at, _)| *device == code && on_day(*date) == *day && *at == shift);
                    row.push(match recorded {
                        Some((_, _, _, mark)) if item == ABNORMAL_ITEM => mark.to_string(),
                        Some(_) => "✓".to_string(),
                        None => unrecorded.to_string(),
                    });
                }
            }
            rows.push(row);
        }
        rows.push(Vec::new());
        rows.push(cells(&["本月涉及模板版本：数控机床日常点检表（样例模板） v1"]));
        // 点检项一列 + 每天 3 班
        sheet(&format!("{code} {name}"), 1 + days.len() * MATRIX_SHIFTS.len(), rows)
    }

    /// 月统计页「明细」一格：这台设备整月判漏检的班次，按日、每天按 晚班、早班、中班（一天里交接的先后）列出，有记录的班次不在里面。
    fn missed_detail(code: &str) -> String {
        /// 明细里一天三班的先后与叫法：晚班（00:00 起）、早班、中班
        const DETAIL_SHIFTS: [(Shift, &str); 3] = [(Shift::Night, "晚班"), (Shift::Early, "早班"), (Shift::Mid, "中班")];
        let mut missed = Vec::new();
        for day in month_days() {
            for (shift, shift_name) in DETAIL_SHIFTS {
                if !RECORDED.iter().any(|(device, date, at, _)| *device == code && on_day(*date) == day && *at == shift) {
                    missed.push(format!("{day} {shift_name} 漏检"));
                }
            }
        }
        missed.join("；")
    }

    /// 月统计页。`generated_at` 是出这一版的时刻，`ferry_note` 是摆渡数据到齐情况的说明（#24）。
    /// 数字的来历：三台前推建档的设备各「当月天数 × 3 班」应检（31 天的月是 93 班），101-01 有 2 班、101-02 有 1 班按时记录，
    /// 其余都判漏检；按时率 = 按时 ÷（按时 + 逾期补填 + 漏检）。31 天的月全厂 3 ÷ 279 ≈ 1%、甲班组 3 ÷ 186 ≈ 2%，
    /// 28 天的月 3 ÷ 252 ≈ 1%、3 ÷ 168 ≈ 2%，取整后哪个月都一样。
    /// 没有应检班次的班组按时率写「—」。
    fn statistics_sheet(generated_at: &str, ferry_note: &str) -> (String, Vec<Vec<String>>) {
        // 一台设备整月应检的班次数，减去它有记录的班次就是漏检数
        let due = month_days().len() * MATRIX_SHIFTS.len();
        let (missed_first, missed_second, missed_third) = (due - 2, due - 1, due);
        let (missed_first_team, missed_total) = ((missed_first + missed_second).to_string(), (missed_first + missed_second + missed_third).to_string());
        let (missed_first, missed_second, missed_third) = (missed_first.to_string(), missed_second.to_string(), missed_third.to_string());
        let rows = vec![
            cells(&[&format!("点检月 {} 完成情况统计（生成于 {generated_at}）", month_label())]),
            cells(&["按时率 = 按时 ÷（按时 + 逾期补填 + 漏检）；按时含提前填写；免检班次不计入；事业部/班组按每个班次结论生成时固化的归属汇总"]),
            cells(&[ferry_note]),
            Vec::new(),
            cells(&["事业部", "按时", "其中提前填写", "逾期补填", "漏检", "摆渡失败待核", "免检（当班申报）", "免检（事后补报）", "免检（设备状态）", "按时率"]),
            cells(&["精密加工事业部", "3", "0", "0", &missed_first_team, "0", "0", "0", "0", "2%"]),
            cells(&["重型装配事业部", "0", "0", "0", &missed_third, "0", "0", "0", "0", "0%"]),
            cells(&["全部", "3", "0", "0", &missed_total, "0", "0", "0", "0", "1%"]),
            Vec::new(),
            cells(&["事业部", "班组", "按时", "其中提前填写", "逾期补填", "漏检", "摆渡失败待核", "免检（当班申报）", "免检（事后补报）", "免检（设备状态）", "按时率"]),
            cells(&["精密加工事业部", "乙班组", "0", "0", "0", "0", "0", "0", "0", "0", "—"]),
            cells(&["精密加工事业部", "甲班组", "3", "0", "0", &missed_first_team, "0", "0", "0", "0", "2%"]),
            cells(&["重型装配事业部", "丁班组", "0", "0", "0", "0", "0", "0", "0", "0", "—"]),
            cells(&["重型装配事业部", "丙班组", "0", "0", "0", &missed_third, "0", "0", "0", "0", "0%"]),
            Vec::new(),
            cells(&["有逾期/漏检/摆渡失败待核/事后补报的设备", "事业部", "逾期补填次数", "漏检次数", "摆渡失败待核次数", "事后补报次数", "明细"]),
            cells(&["101-01 数控车床 CK6140", "精密加工事业部", "0", &missed_first, "0", "0", &missed_detail("101-01")]),
            cells(&["101-02 数控车床 CAK5085", "精密加工事业部", "0", &missed_second, "0", "0", &missed_detail("101-02")]),
            cells(&["201-01 数控车床 CK6150", "重型装配事业部", "0", &missed_third, "0", "0", &missed_detail("201-01")]),
        ];
        sheet("月统计", 11, rows)
    }

    /// 异常事件清单页：进行中的排前面。`open_for` 是 101-02 那条没恢复的事件到出包时刻为止的持续时长
    /// （业务规格 第 4 条：按自然时间连续计算，从 01-12 08:40 首次报异常算起）；
    /// 101-01 那条从 01-10 08:40 报异常到 01-11 16:40 恢复正常，1 天 8 小时。
    fn events_sheet(open_for: &str) -> (String, Vec<Vec<String>>) {
        let (first_abnormal, closed_from, closed_at) =
            (format!("{}T08:40", on_day(12)), format!("{}T08:40", on_day(10)), format!("{}T16:40", on_day(11)));
        let rows = vec![
            cells(&["设备编号", "设备名称", "事业部（开事件时）", "异常项", "开始时间", "最近一次见到异常", "恢复时间", "持续时长（自然时间）", "期间免检班次数", "状态", "关闭方式", "ERP维修单号"]),
            cells(&["101-02", "数控车床 CAK5085", "精密加工事业部", ABNORMAL_ITEM, &first_abnormal, &first_abnormal, "", open_for, "0", "进行中"]),
            cells(&["101-01", "数控车床 CK6140", "精密加工事业部", ABNORMAL_ITEM, &closed_from, &closed_from, &closed_at, "1 天 8 小时", "0", "已关闭（点检恢复正常）", "点检恢复正常"]),
            Vec::new(),
            cells(&["持续时长按自然时间连续计算（首次异常提交 → 恢复正常/人工关闭），期间免检班次不扣除，只单列供参考；误报作废的事件不计入本清单。"]),
        ];
        sheet("异常事件清单", 12, rows)
    }

    /// 修订版才有的「期后调整说明」页（#4 第 5 条③）：只列首次计入这一版的调整（时间, 类型, 说明, 操作人）。
    fn adjustments_sheet(version: i64, listed: &[[&str; 4]]) -> (String, Vec<Vec<String>>) {
        let mut rows = vec![
            cells(&[&format!("修订版 v{version}：以下为封账后发生、已计入本版的调整（封账版及此前修订版文件保留不改）")]),
            cells(&["时间", "类型", "说明", "操作人", "首次计入版本"]),
        ];
        for adjustment in listed {
            let mut row = cells(adjustment);
            row.push(format!("v{version}"));
            rows.push(row);
        }
        sheet("期后调整说明", 5, rows)
    }

    /// 场景出的整本汇总包：月统计、异常事件清单、八台样例设备每台一页矩阵（按设备编号排）。
    fn expected_book(generated_at: &str, ferry_note: &str, open_for: &str) -> Book {
        /// 前推了建档时刻的三台：业务月里每班都该检
        const MISSED: &str = "漏";
        /// 用例运行时才建档的五台：业务月里还没有这台设备
        const NOT_DUE: &str = "—";
        vec![
            statistics_sheet(generated_at, ferry_note),
            events_sheet(open_for),
            matrix_sheet("101-01", "数控车床 CK6140", MISSED),
            matrix_sheet("101-02", "数控车床 CAK5085", MISSED),
            matrix_sheet("101-03", "立式加工中心 VMC850", NOT_DUE),
            matrix_sheet("101-04", "数控磨床 MK1332", NOT_DUE),
            matrix_sheet("201-01", "数控车床 CK6150", MISSED),
            matrix_sheet("201-02", "钻攻中心 T-500", NOT_DUE),
            matrix_sheet("201-03", "数控铣床 XK7136", NOT_DUE),
            matrix_sheet("201-04", "数控车床 CAK6140", NOT_DUE),
        ]
    }

    /// 逐页逐行逐格核对汇总包；不同时指出第一处不同在哪一页哪一行哪一格。
    fn assert_book(label: &str, actual: &Book, expected: &Book) {
        let names = |book: &Book| book.iter().map(|(name, _)| name.clone()).collect::<Vec<_>>();
        assert_eq!(names(actual), names(expected), "{label}：有哪几页、先后");
        for ((name, actual_rows), (_, expected_rows)) in actual.iter().zip(expected) {
            assert_eq!(actual_rows.len(), expected_rows.len(), "{label}：「{name}」页的行数");
            for (row, (actual_row, expected_row)) in actual_rows.iter().zip(expected_rows).enumerate() {
                assert_eq!(actual_row.len(), expected_row.len(), "{label}：「{name}」页第 {row} 行的格数");
                for (column, (actual_cell, expected_cell)) in actual_row.iter().zip(expected_row).enumerate() {
                    assert_eq!(actual_cell, expected_cell, "{label}：「{name}」页第 {row} 行第 {column} 格");
                }
            }
        }
    }

    /// 还没收到过采集端心跳时月统计页上的摆渡说明（#24）
    fn ferry_note_no_heartbeat() -> String {
        let sealed_day = on_day(21);
        format!("摆渡数据：系统从没收到过采集端心跳，无法凭水位线确认本点检月数据已全部到齐（最后一班冻结时点 {sealed_day} 02:00）；本版按出包时已导入完的数据统计")
    }
    /// 摆渡水位线（封账那天 06:50）已过最后一班冻结时点时的摆渡说明（#24）
    fn ferry_note_complete() -> String {
        let sealed_day = on_day(21);
        format!("摆渡数据已到齐：出本版时摆渡水位线 {sealed_day} 06:50，不早于本点检月最后一班的漏检冻结时点 {sealed_day} 02:00")
    }

    /// 汇总包登记的样子：（最新版：月, 文件名, 是否待出修订版, 版本号）、（各版：月, 版本号, 文件名, 出包人, 说明）、（期后调整编号, 首次计入哪一版）。
    type PackageRows = (Vec<(String, String, i64, i64)>, Vec<(String, i64, String, String, String)>, Vec<(i64, Option<i64>)>);

    fn package_rows_pg(client: &mut postgres::Client) -> PackageRows {
        let packages = client
            .query("SELECT month_label, filename, stale, version FROM monthly_packages ORDER BY month_label", &[])
            .unwrap()
            .iter()
            .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
            .collect();
        let files = client
            .query("SELECT month_label, version, filename, generated_by, note FROM monthly_package_files ORDER BY month_label, version", &[])
            .unwrap()
            .iter()
            .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4)))
            .collect();
        let adjustments =
            client.query("SELECT id, package_version FROM post_close_adjustments ORDER BY id", &[]).unwrap().iter().map(|r| (r.get(0), r.get(1))).collect();
        (packages, files, adjustments)
    }

    /// 期望的汇总包登记：最新版是 `latest`（不待出修订版），各版依次是 `versions`（文件名, 出包人, 说明），
    /// 期后调整按编号依次首次计入 `counted_in` 里的版本。
    fn expected_package_rows(latest: &str, versions: &[(&str, &str, &str)], counted_in: &[i64]) -> PackageRows {
        const NOT_STALE: i64 = 0;
        let files = versions.iter().zip(1i64..).map(|((filename, by, note), version)| (month_label(), version, filename.to_string(), by.to_string(), note.to_string())).collect();
        let adjustments = counted_in.iter().zip(1i64..).map(|(version, id)| (id, Some(*version))).collect();
        (vec![(month_label(), latest.to_string(), NOT_STALE, versions.len() as i64)], files, adjustments)
    }

    /// 汇总包目录里的文件名（排好序）。
    fn files_in(config: &MainConfig) -> Vec<String> {
        let directory = crate::monthly_package::monthly_dir(config);
        let mut names: Vec<String> = std::fs::read_dir(directory)
            .map(|entries| entries.map(|entry| entry.unwrap().file_name().to_string_lossy().to_string()).collect())
            .unwrap_or_default();
        names.sort();
        names
    }

    /// 业务规格 第 7 条（点检月汇总包：矩阵 + 统计 + 异常清单）、#4 第 5 条③（期后调整出修订版、旧版文件保留）、#24（摆渡说明）；
    /// #74④ 起整本汇总包逐格与写在用例里的内容核对（见 [`expected_book`]）。
    /// 守的规则：封账版 v1 把出包前已到的期后调整计入 v1、不列说明页；之后的期后调整出修订版 v2，多一页「期后调整说明」只列新计入的那一条；
    /// 两版文件都留着。
    #[test]
    fn 汇总包取数与出包_封账版与修订版整本逐格与期望相符_登记与文件各留一份() {
        let Some(fx) = pg_fixture() else { return };
        seed_month(&fx);
        let config = &fx.config;
        let mut client = fx.client();
        let (month, now) = (business_month(), after_seal());
        // 场景里三条记录都是封账后才导入的，各记了一条期后调整（时刻是导入的此刻，不核对），都还没计入任何一版
        let adjustments: Vec<_> = month_adjustments(&mut client, &month_label()).unwrap().into_iter().map(|a| (a.id, a.kind, a.detail, a.actor, a.package_version)).collect();
        let arrived = |id: i64, detail: &str| (id, "封账后到达的点检记录".to_string(), detail.to_string(), "系统导入".to_string(), None::<i64>);
        assert_eq!(
            adjustments,
            vec![arrived(1, &format!("101-01 {} 早班 第 1 版", on_day(10))), arrived(2, &format!("101-01 {} 中班 第 1 版", on_day(11))), arrived(3, &format!("101-02 {} 早班 第 1 版", on_day(12)))]
        );
        // 封账版 v1（07:00 出）：101-02 的异常从 01-12 08:40 到这时 8 天 22 小时
        let got = generate_monthly_package(config, &mut client, month, "测试", &now).unwrap().unwrap();
        assert_eq!(got, (package_file(1), 1));
        assert_book("封账版", &read_book(config, &package_file(1)), &expected_book(&sealed_at("07:00"), &ferry_note_no_heartbeat(), "8 天 22 小时"));
        assert_eq!(package_rows_pg(&mut client), expected_package_rows(&package_file(1), &[(&package_file(1), "测试", "封账版")], &[1, 1, 1]), "三条期后调整随 v1 计入");
        // 两小时后（09:00）又有一件期后调整 → 修订版 v2：多一页说明，只列这一条；统计与矩阵没变，进行中的异常又长了两小时
        let later = now + Duration::hours(2);
        assert!(write_tx(&mut client, "期后调整", |tx| record_month_change(tx, on_day(12), "测试", "封账后改了一处", "测试", &later)).unwrap());
        const STALE: i64 = 1;
        assert_eq!(package_rows_pg(&mut client).0, vec![(month_label(), package_file(1), STALE, 1)], "标成待出修订版");
        let got = generate_monthly_package(config, &mut client, month, "测试", &later).unwrap().unwrap();
        assert_eq!(got, (package_file(2), 2));
        let mut revised = vec![adjustments_sheet(2, &[[&sealed_at("09:00"), "测试", "封账后改了一处", "测试"]])];
        revised.extend(expected_book(&sealed_at("09:00"), &ferry_note_no_heartbeat(), "9 天 0 小时"));
        assert_book("修订版", &read_book(config, &package_file(2)), &revised);
        assert_eq!(
            package_rows_pg(&mut client),
            expected_package_rows(&package_file(2), &[(&package_file(1), "测试", "封账版"), (&package_file(2), "测试", "修订版（含期后调整说明）")], &[1, 1, 1, 2])
        );
        assert_eq!(files_in(config), [package_file(1), package_file(2)], "两版文件都在，没有残件");
    }

    #[test]
    fn 两个执行者同时出同一月的包_只出一版_只留一个文件_版本号不跳() {
        let Some(fx) = pg_fixture() else { return };
        seed_month(&fx);
        let config = fx.config.clone();
        let (month, now) = (business_month(), after_seal());
        let threads = 4;
        for round in 1..=2i64 {
            if round == 2 {
                let mut client = fx.client();
                write_tx(&mut client, "期后调整", |tx| record_month_change(tx, month.first_day, "测试", "第二轮", "测试", &now)).unwrap();
            }
            // 各自准备（只读快照里都看到同一个版本号），齐步提交，抢同一个版本
            let barrier = Arc::new(Barrier::new(threads));
            let handles: Vec<_> = (0..threads)
                .map(|i| {
                    let (barrier, mut client, config) = (barrier.clone(), fx.client(), config.clone());
                    std::thread::spawn(move || {
                        let prepared = prepare_package(&config, &mut client, month, &now).unwrap();
                        assert_eq!(prepared.version, round);
                        barrier.wait();
                        commit_package(&config, &mut client, prepared, &format!("执行者{i}")).unwrap()
                    })
                })
                .collect();
            let outcomes: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
            let won: Vec<_> = outcomes.iter().flatten().collect();
            assert_eq!(won.len(), 1, "第 {round} 轮只出一版：{outcomes:?}");
            assert_eq!(won[0].1, round, "版本号不跳");
            let files = files_in(&config);
            assert_eq!(files.len() as i64, round, "每版只留一个文件、没有 .part 残件：{files:?}");
            assert!(files.iter().all(|name| name.ends_with(".xlsx")));
            let mut client = fx.client();
            let (packages, registered, adjustments) = package_rows_pg(&mut client);
            assert_eq!(registered.iter().map(|row| row.1).collect::<Vec<_>>(), (1..=round).collect::<Vec<_>>());
            assert_eq!((packages.len(), packages[0].2, packages[0].3), (1, 0, round), "汇总包行指向最新版、不待出");
            assert!(adjustments.iter().all(|(_, version)| version.is_some()), "期后调整都计入了某一版");
            assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='生成点检月汇总包'"), round, "每版只留一条痕");
        }
    }

    /// #24（封账版 v1 等摆渡数据到齐再出：四道检查）、业务规格 第 7 条（21 日 06:00 起自动出上一点检月的包）、
    /// #4 第 5 条①③；#74④ 起每一步的结论、等待原因、摆渡说明与出的包都按写在用例里的内容核对。
    /// 守的规则（依次）：封账前不出；① 导入队列里还有包就等；② 水位线早于本月最后一班的冻结时点（01-21 02:00）就等；
    /// ③ 本月里摆渡中断过、恢复后的补判没做完就等；④ 还有判了漏检没冻结结论的班次就等；都过了出封账版，之后有期后调整自动出修订版；
    /// 待出标记漏标时凭「有没计入任何一版的期后调整」照样出下一版。
    #[test]
    fn 封账版四道检查与自动出包_每一步的结论_等待原因_摆渡说明与出的包逐项与期望相符() {
        let Some(fx) = pg_fixture() else { return };
        seed_month(&fx);
        let config = &fx.config;
        let mut client = fx.client();
        let month = business_month();
        let now = after_seal();
        let waiting = |reason: &str| Settlement::Waiting(reason.to_string());
        /// 冻结往回看 7 天（01-14 ~ 01-20），三台该检的设备每天 3 班都判漏检：3 × 7 × 3 = 63 班还没冻结
        const UNFROZEN: usize = 63;
        const WAIT_UNFROZEN: &str = "还有 63 个班次判了漏检、还没冻结结论（后台定时线程随后补上）";
        // 封账前一小时不出；封账后冻结还没追上：等
        assert_eq!(ensure_previous_month_package(config, &mut client, &(month_sealed_at(&month) - Duration::hours(1))).unwrap(), None);
        assert_eq!(month_settlement(config, &mut client, &month, &now).unwrap(), waiting(WAIT_UNFROZEN));
        assert_eq!(ferry_note(&mut client, &month).unwrap(), ferry_note_no_heartbeat());
        assert_eq!(ensure_previous_month_package(config, &mut client, &now).unwrap(), None);
        // ① 导入队列有排着的包
        crate::worker::queue::enqueue(&mut client, crate::ferry_import::TASK_IMPORT_PACKAGE, &serde_json::json!({}), 10, "包").unwrap();
        assert!(imports_pending(config, &mut client).unwrap());
        assert_eq!(month_settlement(config, &mut client, &month, &now).unwrap(), waiting("摆渡收件箱或导入队列里还有包没导入完"));
        assert_eq!(ensure_previous_month_package(config, &mut client, &now).unwrap(), None);
        client.execute("DELETE FROM task_queue", &[]).unwrap();
        assert!(!imports_pending(config, &mut client).unwrap());
        // ② 水位线（01-20 23:00）早于本月最后一班的冻结时点（01-21 02:00）
        let early = moment_text(&(month_last_freeze_at(&month) - Duration::hours(3)));
        client.execute("INSERT INTO ferry_link(id, last_heartbeat_at, watermark, unpacked_records) VALUES (1,$1,$1,0)", &[&early]).unwrap();
        assert_eq!(
            month_settlement(config, &mut client, &month, &now).unwrap(),
            waiting(&format!(
                "摆渡数据还没到齐：水位线 {} 23:00，要到本点检月最后一班的漏检冻结时点 {} 02:00 才出封账版",
                on_day(20).format("%m-%d"),
                on_day(21).format("%m-%d")
            ))
        );
        assert_eq!(
            ferry_note(&mut client, &month).unwrap(),
            format!(
                "注意：出本版时摆渡数据尚未到齐（水位线 {} 23:00 早于本点检月最后一班的漏检冻结时点 {} 02:00），之后到达的数据与判出的漏检出修订版",
                on_day(20),
                on_day(21)
            )
        );
        // ③ 水位线到齐（06:50），但本月里中断过（自 01-20 23:00）、还没补判
        let late = moment_text(&(now - Duration::minutes(10)));
        client.execute("UPDATE ferry_link SET watermark=$1, last_heartbeat_at=$1", &[&late]).unwrap();
        client.execute("INSERT INTO ferry_link_outages(down_since, detected_at, recovered_at) VALUES ($1,$1,$1)", &[&early]).unwrap();
        assert_eq!(
            month_settlement(config, &mut client, &month, &now).unwrap(),
            waiting(&format!("摆渡链路自 {} 23:00 起中断过，恢复后的漏检补判还没做完（积压导入完后自动补判）", on_day(20)))
        );
        assert_eq!(ferry_note(&mut client, &month).unwrap(), ferry_note_complete());
        client.execute("UPDATE ferry_link_outages SET rejudged_at=$1", &[&late]).unwrap();
        assert_eq!(month_settlement(config, &mut client, &month, &now).unwrap(), waiting(WAIT_UNFROZEN));
        // ④ 冻结追上 → 出封账版 v1。封账后才冻结出的漏检每班记一条期后调整（#24），连同三条晚到的记录都随 v1 计入
        assert_eq!(crate::ledger::pg::freeze_missed_shifts(&mut client, &now).unwrap(), UNFROZEN);
        assert_eq!(month_settlement(config, &mut client, &month, &now).unwrap(), Settlement::Ready);
        assert_eq!(ensure_previous_month_package(config, &mut client, &now).unwrap().as_deref(), Some(package_file(1).as_str()));
        let sealed_book = expected_book(&sealed_at("07:00"), &ferry_note_complete(), "8 天 22 小时");
        assert_book("自动出的封账版", &read_book(config, &package_file(1)), &sealed_book);
        const ARRIVED_LATE: usize = 3;
        let counted_in_v1 = [1i64; ARRIVED_LATE + UNFROZEN];
        const BY_AUTO_SEAL: &str = "系统自动（21日封账）";
        assert_eq!(package_rows_pg(&mut client), expected_package_rows(&package_file(1), &[(&package_file(1), BY_AUTO_SEAL, "封账版")], &counted_in_v1));
        assert_eq!(ensure_previous_month_package(config, &mut client, &now).unwrap(), None, "不重复出");
        // 期后调整 → 下一轮自动出修订版：多一页说明，只列这一条
        assert!(write_tx(&mut client, "期后调整", |tx| record_month_change(tx, month.first_day, "测试", "期后", "测试", &now)).unwrap());
        assert_eq!(ensure_previous_month_package(config, &mut client, &now).unwrap().as_deref(), Some(package_file(2).as_str()));
        let mut revised_book = vec![adjustments_sheet(2, &[[&sealed_at("07:00"), "测试", "期后", "测试"]])];
        revised_book.extend(sealed_book);
        assert_book("自动出的修订版", &read_book(config, &package_file(2)), &revised_book);
        let mut counted_in = counted_in_v1.to_vec();
        counted_in.push(2);
        assert_eq!(
            package_rows_pg(&mut client),
            expected_package_rows(&package_file(2), &[(&package_file(1), BY_AUTO_SEAL, "封账版"), (&package_file(2), "系统自动（期后调整出修订版）", "修订版（含期后调整说明）")], &counted_in)
        );
        assert_eq!(ensure_previous_month_package(config, &mut client, &now).unwrap(), None);
        // stale 漏标（并发窗口里可能出现）的自愈：有没计入任何一版的期后调整，照样出下一版
        client
            .execute(
                "INSERT INTO post_close_adjustments(month_label, kind, detail, actor, created_at) VALUES ($1,'测试','漏标','测试',$2)",
                &[&month.label(), &moment_text(&now)],
            )
            .unwrap();
        let v3 = ensure_previous_month_package(config, &mut client, &now).unwrap().expect("出了 v3");
        assert_eq!(v3, package_file(3));
    }

    /// 场景里 101-01 报异常的那条记录（01-10 早班）：（记录编号, 报异常那一项的编号）。
    fn first_record(fx: &PgFixture) -> (i64, i64) {
        let row = fx
            .client()
            .query_one(
                "SELECT s.id, (SELECT item_id FROM submission_items WHERE submission_id=s.id ORDER BY id LIMIT 1) FROM submissions s WHERE submission_uuid='uuid-pgmonth-1'",
                &[],
            )
            .unwrap();
        (row.get(0), row.get(1))
    }

    fn refused_text(error: anyhow::Error) -> String {
        error.downcast::<crate::corrections::CorrectionRefused>().map(|r| r.0).unwrap_or_else(|other| panic!("应是拒绝，实为 {other:#}"))
    }

    /// #4 第 2 条⑥（期后修订单是封账后改记录的唯一通道）、#10 第 2 条；#74④ 起修订的落库结果逐行写在用例里。
    /// 守的规则：只对已封账的点检月；原因必填；修订出新的一版记录（来源「期后修订」）、原版作废留档；
    /// 修订单与期后调整各留一条、写明改了什么与原因；被改成正常的那条异常随之撤销（别的设备的异常不动）；被取代的旧版不许再修。
    #[test]
    fn 期后修订单_仅已封账月_原因必填_修订单_记录版本_期后调整与异常事件逐行与期望相符() {
        let Some(fx) = pg_fixture() else { return };
        seed_month(&fx);
        let mut client = fx.client();
        let (record_id, first_item) = first_record(&fx);
        let mut wanted = HashMap::new();
        wanted.insert(first_item, WantedItem { status: Status::Normal, value: String::new(), note: "误判".into() });
        let early = month_sealed_at(&business_month()) - Duration::minutes(1);
        let text = refused_text(submit_post_close_revision(&mut client, record_id, &wanted, "核实", "测试", &early).unwrap_err());
        assert!(text.contains("还没封账"), "{text}");
        let text = refused_text(submit_post_close_revision(&mut client, record_id, &wanted, "  ", "测试", &after_seal()).unwrap_err());
        assert!(text.contains("原因"), "{text}");

        let now = after_seal();
        submit_post_close_revision(&mut client, record_id, &wanted, "经班组长核实为误判", "测试修订人", &now).expect("修订");
        let expect = Placeholders::new(now.date_naive())
            .with("月", month_label())
            .with("101-01", fx.device("101-01").id.to_string())
            .with("101-02", fx.device("101-02").id.to_string())
            .with("原记录", record_id.to_string())
            .with("异常项", first_item.to_string());
        expect.assert_rows(
            &mut client,
            "修订单：哪个月、哪台设备、以哪条记录为底、原因、改了什么、谁在什么时候提的",
            "SELECT month_label, CAST(device_id AS TEXT), CAST(submission_id AS TEXT), reason, changes, requested_by, requested_at FROM post_close_revisions",
            &[&["{月}", "{101-01}", "{原记录}", "经班组长核实为误判", "主轴运转声音：异常 → 正常（误判）", "测试修订人", "{D}T07:00:00.000000+08:00"]],
        );
        expect.assert_rows(
            &mut client,
            "那一班的记录：原版作废留档，修订出第 2 版",
            "SELECT CAST(version AS TEXT), record_state, source FROM submissions WHERE submission_uuid LIKE 'uuid-pgmonth-1%' OR id IN (SELECT revised_submission_id FROM post_close_revisions)",
            &[&["1", "superseded", "采集端"], &["2", "current", "期后修订"]],
        );
        expect.assert_rows(
            &mut client,
            "期后调整：三条晚到的记录之外，多一条期后修订单",
            "SELECT month_label, kind, detail, actor FROM post_close_adjustments",
            &[
                &["{月}", "封账后到达的点检记录", "101-01 {D-11} 早班 第 1 版", "系统导入"],
                &["{月}", "封账后到达的点检记录", "101-01 {D-10} 中班 第 1 版", "系统导入"],
                &["{月}", "封账后到达的点检记录", "101-02 {D-9} 早班 第 1 版", "系统导入"],
                &["{月}", "期后修订单", "设备 {101-01} {D-11} 早班：主轴运转声音：异常 → 正常（误判）；原因：经班组长核实为误判", "测试修订人"],
            ],
        );
        expect.assert_rows(
            &mut client,
            "没撤销的异常事件：101-01 那条随修订撤销了，只剩 101-02 那条还开着",
            "SELECT CAST(device_id AS TEXT), CAST(item_id AS TEXT), state, opened_at, COALESCE(closed_at,'') FROM abnormal_events WHERE state<>'retracted'",
            &[&["{101-02}", "{异常项}", "open", "{D-9}T08:40:00.000000+08:00", ""]],
        );
        // 以被取代的旧版为底不许再修
        assert!(refused_text(submit_post_close_revision(&mut client, record_id, &wanted, "再改", "测试", &now).unwrap_err()).contains("当前版"));
    }

    #[test]
    fn 四人同时以同一版为底提交期后修订单_只成一份() {
        let Some(fx) = pg_fixture() else { return };
        seed_month(&fx);
        let (record_id, first_item) = first_record(&fx);
        let barrier = Arc::new(Barrier::new(4));
        let outcomes: Vec<anyhow::Result<i64>> = (0..4)
            .map(|i| {
                let (barrier, mut client) = (barrier.clone(), fx.client());
                std::thread::spawn(move || {
                    let mut wanted = HashMap::new();
                    wanted.insert(first_item, WantedItem { status: Status::Normal, value: String::new(), note: format!("第 {i} 人") });
                    barrier.wait();
                    submit_post_close_revision(&mut client, record_id, &wanted, "核实", &format!("修订人{i}"), &after_seal())
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect();
        assert_eq!(outcomes.iter().filter(|o| o.is_ok()).count(), 1, "只成一份");
        for outcome in outcomes.into_iter().filter_map(Result::err) {
            assert!(refused_text(outcome).contains("当前版"));
        }
        let mut client = fx.client();
        let count = |client: &mut postgres::Client, sql: &str| -> i64 { client.query_one(sql, &[]).unwrap().get(0) };
        assert_eq!(count(&mut client, "SELECT COUNT(*) FROM post_close_revisions"), 1);
        assert_eq!(count(&mut client, &format!("SELECT COUNT(*) FROM submissions WHERE record_state='current' AND device_id=(SELECT device_id FROM submissions WHERE id={record_id}) AND biz_date=(SELECT biz_date FROM submissions WHERE id={record_id}) AND shift_key=(SELECT shift_key FROM submissions WHERE id={record_id})")), 1);
    }
}
