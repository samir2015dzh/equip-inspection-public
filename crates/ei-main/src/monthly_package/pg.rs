//! 点检月封账、期后调整、点检月汇总包的 PostgreSQL 版（工单 #42）。
//!
//! 口径与 SQLite 版（`crate::monthly_package`）一致：封账判定、点检月区间文字、文件名、工作簿写法（`assemble_workbook`）、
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
use crate::pg::write_tx;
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

/// 月统计页上的摆渡数据说明（口径见 SQLite 版 `ferry_note`）。只读。
pub fn ferry_note(db: &mut impl GenericClient, month: &InspectionMonth) -> anyhow::Result<String> {
    Ok(ferry_note_of(crate::ferry_link::pg::watermark(db)?, month))
}

/// 取一版汇总包的全部数据（口径见 SQLite 版 `build_workbook`）。只读；[`prepare_package`] 在一个只读的可重复读事务里调用。
/// 统计调 `ledger::pg::tally_period`；矩阵用一次载入的全部设备判定账逐台调 `reporting::pg::build_matrix_from_ledger`；
/// 异常清单调 `reporting::pg::event_rows`，期间免检班次数按每条事件的起止日载入该设备的判定账再数（与 SQLite 版逐条同口径）。
pub(crate) fn package_data(db: &mut impl GenericClient, month: &InspectionMonth, now: &FactoryTime) -> anyhow::Result<PackageData> {
    let mut devices = crate::devices::pg::all_devices(db)?;
    sort_package_devices(&mut devices);
    let tally = crate::ledger::pg::tally_period(db, devices.clone(), month.first_day, month.last_day, now)?;
    let by_id: HashMap<i64, crate::devices::Device> = devices.iter().map(|device| (device.id, device.clone())).collect();
    let rows = crate::reporting::pg::event_rows(db, &crate::scope::Scope::whole_factory(), &abnormal_filter(month), now)?;
    let mut events = Vec::with_capacity(rows.len());
    for event in rows {
        let exempt = match (by_id.get(&event.device_id), crate::reporting::pg::event_span(&event, now)) {
            (Some(device), Some((first, last))) => {
                let ledger = crate::ledger::pg::load(db, vec![device.clone()], first, last)?;
                crate::reporting::pg::event_exempt_shift_count_from_ledger(&ledger, device, &event, now)
            }
            _ => 0,
        };
        events.push((event, exempt));
    }
    let ledger = crate::ledger::pg::load(db, devices.clone(), month.first_day, month.last_day)?;
    let matrices = devices
        .iter()
        .map(|device| crate::reporting::pg::build_matrix_from_ledger(db, &ledger, device, *month, now, None))
        .collect::<anyhow::Result<Vec<_>>>()?;
    Ok(PackageData { devices, tally, events, matrices })
}

/// 只读段（口径见 SQLite 版 `prepare_package`）：在一个只读的可重复读事务里读版本号、期后调整与业务数据（同一份快照），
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
    // 只把本版快照里已有的调整计入本版（口径见 SQLite 版 commit_package）；生成期间新到的保持未计入，汇总包仍待出修订版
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

/// 写库段（口径见 SQLite 版 `commit_package`，做法见模块说明）：返回（文件名, 版本号）；同月这一版已被别处出了返回 None
/// （自己的临时文件已删）。事务提交后才把临时文件改名为正式文件：改名失败时库里已登记、文件留在临时名，报错写明临时文件位置。
pub fn commit_package(config: &MainConfig, client: &mut Client, prepared: PreparedPackage, actor: &str) -> anyhow::Result<Option<(String, i64)>> {
    let PreparedPackage { month, version, filename, part_path, listed_adjustment_ids } = prepared;
    let label = month.label();
    let registered = write_tx(client, "登记点检月汇总包", |tx| register_version(tx, &label, version, &filename, &listed_adjustment_ids, actor));
    if let Err(error) = registered {
        let _ = std::fs::remove_file(&part_path);
        return if error.downcast_ref::<VersionTaken>().is_some() { Ok(None) } else { Err(error) };
    }
    let final_path = monthly_dir(config).join(&filename);
    std::fs::rename(&part_path, &final_path)
        .map_err(|error| anyhow::anyhow!("汇总包 {label} v{version} 已登记，但临时文件改名为正式文件失败（临时文件在 {}）：{error}", part_path.display()))?;
    Ok(Some((filename, version)))
}

/// 生成某点检月的汇总包（口径见 SQLite 版 `generate_monthly_package`）：没有则出封账版 v1，已有则出下一个修订版。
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

/// 摆渡收件箱或导入队列里还有没导入完的包（口径见 SQLite 版 `imports_pending`；队列用 `worker::queue::stats` 的按种类未完成条数）。只读。
pub fn imports_pending(config: &MainConfig, db: &mut impl GenericClient) -> anyhow::Result<bool> {
    if !ei_core::ferry_package::list_ready_packages(&config.ferry_inbox).is_empty() {
        return Ok(true);
    }
    crate::workbench::pg::import_tasks_waiting(db)
}

/// 封账版 v1 出包前的四道检查（口径与说明文字见 SQLite 版 `month_settlement`）。只读，不占写锁；③④只在①②过了之后才查。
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

/// 封账时刻起自动生成上一点检月的汇总包（规则见 SQLite 版 `ensure_previous_month_package`）。返回生成的文件名；没有生成返回 None。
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
             ORDER BY p.month_label COLLATE \"C\" LIMIT 1",
            &[],
        )?
        .map(|row| row.get(0));
    let Some(stale_month) = stale.as_deref().and_then(month_of_label) else { return Ok(None) };
    Ok(generate_monthly_package(config, client, stale_month, ACTOR_AUTO_REVISION, now)?.map(|(name, _)| name))
}

/// 后台定时线程调用的一轮检查（口径见 SQLite 版 `run_monthly_check`）。
pub fn run_monthly_check(config: &MainConfig, client: &mut Client) -> anyhow::Result<()> {
    if let Some(filename) = ensure_previous_month_package(config, client, &factory_now())? {
        tracing::info!("[定时] 已自动生成点检月汇总包 {filename}");
    }
    Ok(())
}

/// 期后修订单（口径见 SQLite 版 `submit_post_close_revision`）：只对已封账点检月、只以当前版为底、原因必填。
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
    use crate::monthly_package::month_sealed_at;
    use crate::pg::testing::TestDb;
    use crate::pg::write_tx;
    use crate::tests::fixture;
    use chrono::Duration;
    use std::sync::{Arc, Barrier};

    fn snapshot_sqlite(connection: &rusqlite::Connection) -> (Vec<(String, String, String, String)>, Vec<(String, i64)>) {
        let adjustments = connection
            .prepare("SELECT month_label, kind, detail, actor FROM post_close_adjustments ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let packages = connection
            .prepare("SELECT month_label, stale FROM monthly_packages ORDER BY month_label")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        (adjustments, packages)
    }

    fn snapshot_pg(client: &mut postgres::Client) -> (Vec<(String, String, String, String)>, Vec<(String, i64)>) {
        let adjustments = client
            .query("SELECT month_label, kind, detail, actor FROM post_close_adjustments ORDER BY id", &[])
            .unwrap()
            .iter()
            .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
            .collect();
        let packages = client
            .query("SELECT month_label, stale FROM monthly_packages ORDER BY month_label COLLATE \"C\"", &[])
            .unwrap()
            .iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect();
        (adjustments, packages)
    }

    #[test]
    fn 封账前不记_封账后记调整并标待出修订版_与sqlite版一致() {
        let Some(db) = TestDb::create() else { return };
        let fx = fixture();
        let day = chrono::NaiveDate::from_ymd_opt(2026, 11, 3).unwrap();
        let month = inspection_month_of(day);
        let seal = month_sealed_at(&month);
        let label = month.label();
        let package = format!("INSERT INTO monthly_packages(month_label, filename, generated_at, generated_by) VALUES ('{label}','a.xlsx','x','y')");
        fx.connection.execute(&package, []).unwrap();
        db.app_client().batch_execute(&package).unwrap();
        let cases = [(seal - Duration::minutes(1), "未封账"), (seal, "已封账"), (seal + Duration::days(3), "封账后三天")];
        let mut client = db.app_client();
        for (now, detail) in cases {
            let expected = crate::monthly_package::record_month_change(&fx.connection, day, "测试", detail, "测试", &now).unwrap();
            let got = write_tx(&mut client, "测试期后调整", |tx| record_month_change(tx, day, "测试", detail, "测试", &now)).unwrap();
            assert_eq!(got, expected, "{detail}");
        }
        assert_eq!(snapshot_pg(&mut client), snapshot_sqlite(&fx.connection));
        assert_eq!(snapshot_pg(&mut client).0.len(), 2);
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

    use crate::MainConfig;
    use crate::monthly_package::Settlement;
    use crate::pg::sqlite_copy::copy_rows;
    use crate::tests::{Fixture, first_item_name, submission};
    use calamine::Reader;
    use ei_core::calendar::{InspectionMonth, Shift, shift_times};

    /// 出包取数要用的表（按外键依赖顺序）。
    const PACKAGE_TABLES: [&str; 20] = [
        "templates",
        "template_items",
        "template_versions",
        "devices",
        "device_shift_plans",
        "device_status_periods",
        "device_template_bindings",
        "submissions",
        "submission_items",
        "shift_exceptions",
        "flags",
        "abnormal_events",
        "missed_shift_verdicts",
        "ferry_link",
        "ferry_heartbeats",
        "ferry_link_outages",
        "post_close_adjustments",
        "monthly_packages",
        "monthly_package_files",
        "audit_log",
    ];

    /// 业务日 2026-01-10 所在点检月（2025-12-21 ~ 2026-01-20），早已封账。
    fn business_month() -> InspectionMonth {
        inspection_month_of(NaiveDate::from_ymd_opt(2026, 1, 10).unwrap())
    }

    fn after_seal() -> FactoryTime {
        month_sealed_at(&business_month()) + Duration::hours(1)
    }

    /// 业务月的场景（SQLite 版经真实导入造数据）：101-01 一条异常后恢复（事件关闭）、101-02 一条异常没恢复、201-01 一段闲置免检；
    /// 三台设备建档前推到业务月之前（其余班次判漏检）。导入都在封账之后，记「封账后到达的点检记录」期后调整。
    fn seed_month(fx: &Fixture) {
        let day = NaiveDate::from_ymd_opt(2026, 1, 10).unwrap();
        let import = |code: &str, uuid: &str, day: NaiveDate, shift: Shift, abnormal: bool| {
            let device = fx.backdate(&fx.device(code), 800);
            let item = first_item_name(fx, &device);
            let received = shift_times(day, shift).starts_at + Duration::minutes(10);
            let items: Vec<&str> = if abnormal { vec![item.as_str()] } else { Vec::new() };
            fx.import(&submission(fx, &device, uuid, day, shift, received, &items));
        };
        import("101-01", "uuid-pgmonth-1", day, Shift::Early, true);
        import("101-01", "uuid-pgmonth-2", day + Duration::days(1), Shift::Mid, false);
        import("101-02", "uuid-pgmonth-3", day + Duration::days(2), Shift::Early, true);
        let idle = fx.backdate(&fx.device("201-01"), 800);
        crate::devices::set_status(&fx.connection, idle.id, "闲置", day - Duration::days(5), Some(day - Duration::days(2)), "测试", "测试").unwrap();
    }

    fn copy_all(fx: &Fixture, db: &TestDb) {
        let mut migrator = db.migrator_client();
        for table in PACKAGE_TABLES {
            copy_rows(&fx.connection, &mut migrator, table, "");
        }
    }

    /// PostgreSQL 版另用一个数据目录（汇总包文件分开放，好逐格比较）。
    fn pg_config(fx: &Fixture) -> (MainConfig, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let mut config = fx.config.clone();
        config.data_dir = dir.path().join("main-pg");
        (config, dir)
    }

    type Book = Vec<(String, Vec<Vec<String>>)>;

    /// 打开汇总包，读出每页每格（页名, 行×列文字）。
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

    type PackageRows = (Vec<(String, String, i64, i64)>, Vec<(String, i64, String, String, String)>, Vec<(i64, Option<i64>)>);

    fn package_rows_sqlite(connection: &rusqlite::Connection) -> PackageRows {
        let packages = connection
            .prepare("SELECT month_label, filename, stale, version FROM monthly_packages ORDER BY month_label")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let files = connection
            .prepare("SELECT month_label, version, filename, generated_by, note FROM monthly_package_files ORDER BY month_label, version")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let adjustments = connection
            .prepare("SELECT id, package_version FROM post_close_adjustments ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        (packages, files, adjustments)
    }

    fn package_rows_pg(client: &mut postgres::Client) -> PackageRows {
        let packages = client
            .query("SELECT month_label, filename, stale, version FROM monthly_packages ORDER BY month_label COLLATE \"C\"", &[])
            .unwrap()
            .iter()
            .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
            .collect();
        let files = client
            .query("SELECT month_label, version, filename, generated_by, note FROM monthly_package_files ORDER BY month_label COLLATE \"C\", version", &[])
            .unwrap()
            .iter()
            .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4)))
            .collect();
        let adjustments =
            client.query("SELECT id, package_version FROM post_close_adjustments ORDER BY id", &[]).unwrap().iter().map(|r| (r.get(0), r.get(1))).collect();
        (packages, files, adjustments)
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

    #[test]
    fn 汇总包取数与出包_封账版与修订版逐格与sqlite版一致() {
        let Some(db) = TestDb::create() else { return };
        let fx = fixture();
        seed_month(&fx);
        copy_all(&fx, &db);
        let (config, _dir) = pg_config(&fx);
        let mut client = db.app_client();
        let (month, now) = (business_month(), after_seal());
        let label = month.label();
        let json = |adjustments: Vec<Adjustment>| serde_json::to_value(adjustments).unwrap();
        assert_eq!(json(month_adjustments(&mut client, &label).unwrap()), json(crate::monthly_package::month_adjustments(&fx.connection, &label).unwrap()));
        // 封账版 v1
        let expected = crate::monthly_package::generate_monthly_package(&fx.config, &fx.connection, month, "测试", &now).unwrap().unwrap();
        let got = generate_monthly_package(&config, &mut client, month, "测试", &now).unwrap().unwrap();
        assert_eq!(got, expected);
        let book = read_book(&config, &got.0);
        assert_eq!(book, read_book(&fx.config, &expected.0), "封账版逐格一致");
        assert_eq!(package_rows_pg(&mut client), package_rows_sqlite(&fx.connection));
        // 场景有料：月统计、异常清单两条、每台设备一页矩阵；封账后导入记的期后调整随 v1 计入
        assert_eq!(&book.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>()[..2], ["月统计", "异常事件清单"]);
        assert_eq!(book[1].1.len(), 1 + 1 + 2 + 2, "起点 + 表头 + 两条事件 + 空行与表尾说明");
        assert_eq!(book.len(), 2 + crate::devices::pg::all_devices(&mut client).unwrap().len());
        assert!(package_rows_pg(&mut client).2.iter().all(|(_, version)| *version == Some(1)));
        // 期后调整 → 修订版 v2（含期后调整说明页）
        let day = NaiveDate::from_ymd_opt(2026, 1, 12).unwrap();
        let later = now + Duration::hours(2);
        crate::monthly_package::record_month_change(&fx.connection, day, "测试", "封账后改了一处", "测试", &later).unwrap();
        write_tx(&mut client, "期后调整", |tx| record_month_change(tx, day, "测试", "封账后改了一处", "测试", &later)).unwrap();
        assert_eq!(package_rows_pg(&mut client), package_rows_sqlite(&fx.connection));
        let expected = crate::monthly_package::generate_monthly_package(&fx.config, &fx.connection, month, "测试", &later).unwrap().unwrap();
        let got = generate_monthly_package(&config, &mut client, month, "测试", &later).unwrap().unwrap();
        assert_eq!((got.0.as_str(), got.1), (expected.0.as_str(), 2));
        let book = read_book(&config, &got.0);
        assert_eq!(book, read_book(&fx.config, &expected.0), "修订版逐格一致");
        assert_eq!(book[0].0, "期后调整说明");
        assert_eq!(package_rows_pg(&mut client), package_rows_sqlite(&fx.connection));
        assert_eq!(files_in(&config), files_in(&fx.config), "两版文件都在，没有残件");
    }

    #[test]
    fn 两个执行者同时出同一月的包_只出一版_只留一个文件_版本号不跳() {
        let Some(db) = TestDb::create() else { return };
        let fx = fixture();
        seed_month(&fx);
        copy_all(&fx, &db);
        let (config, _dir) = pg_config(&fx);
        let (month, now) = (business_month(), after_seal());
        let threads = 4;
        for round in 1..=2i64 {
            if round == 2 {
                let mut client = db.app_client();
                write_tx(&mut client, "期后调整", |tx| record_month_change(tx, month.first_day, "测试", "第二轮", "测试", &now)).unwrap();
            }
            // 各自准备（只读快照里都看到同一个版本号），齐步提交，抢同一个版本
            let barrier = Arc::new(Barrier::new(threads));
            let handles: Vec<_> = (0..threads)
                .map(|i| {
                    let (barrier, mut client, config) = (barrier.clone(), db.app_client(), config.clone());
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
            let mut client = db.app_client();
            let (packages, registered, adjustments) = package_rows_pg(&mut client);
            assert_eq!(registered.iter().map(|row| row.1).collect::<Vec<_>>(), (1..=round).collect::<Vec<_>>());
            assert_eq!((packages.len(), packages[0].2, packages[0].3), (1, 0, round), "汇总包行指向最新版、不待出");
            assert!(adjustments.iter().all(|(_, version)| version.is_some()), "期后调整都计入了某一版");
            let audits: i64 = client.query_one("SELECT COUNT(*) FROM audit_log WHERE action='生成点检月汇总包'", &[]).unwrap().get(0);
            let copied: i64 = fx.count("SELECT COUNT(*) FROM audit_log WHERE action='生成点检月汇总包'");
            assert_eq!(audits - copied, round, "每版只留一条痕");
        }
    }

    #[test]
    fn 封账版四道检查与自动出包_与sqlite版一致() {
        let Some(db) = TestDb::create() else { return };
        let fx = fixture();
        seed_month(&fx);
        copy_all(&fx, &db);
        let (config, _dir) = pg_config(&fx);
        let mut client = db.app_client();
        let month = business_month();
        let now = after_seal();
        let settle = |client: &mut postgres::Client| -> Settlement {
            let expected = crate::monthly_package::month_settlement(&fx.config, &fx.connection, &month, &now).unwrap();
            let got = month_settlement(&config, client, &month, &now).unwrap();
            assert_eq!(got, expected);
            assert_eq!(ferry_note(client, &month).unwrap(), crate::monthly_package::ferry_note(&fx.connection, &month).unwrap());
            got
        };
        let ensure = |client: &mut postgres::Client, now: FactoryTime| -> Option<String> {
            let expected = crate::monthly_package::ensure_previous_month_package(&fx.config, &fx.connection, &now).unwrap();
            let got = ensure_previous_month_package(&config, client, &now).unwrap();
            assert_eq!(got, expected);
            got
        };
        // 封账前不出；封账后冻结还没追上（建档前推的设备有判漏检未冻结的班次）：等
        assert_eq!(ensure(&mut client, month_sealed_at(&month) - Duration::hours(1)), None);
        assert!(matches!(settle(&mut client), Settlement::Waiting(reason) if reason.contains("还没冻结结论")));
        assert_eq!(ensure(&mut client, now), None);
        // ① 导入队列有排着的包
        ei_core::task_queue::enqueue(&fx.connection, crate::ferry_import::TASK_IMPORT_PACKAGE, &serde_json::json!({}), 10, "包").unwrap();
        crate::worker::queue::enqueue(&mut client, crate::ferry_import::TASK_IMPORT_PACKAGE, &serde_json::json!({}), 10, "包").unwrap();
        assert!(imports_pending(&config, &mut client).unwrap());
        assert!(matches!(settle(&mut client), Settlement::Waiting(reason) if reason.contains("没导入完")));
        assert_eq!(ensure(&mut client, now), None);
        fx.connection.execute("DELETE FROM task_queue", []).unwrap();
        client.execute("DELETE FROM task_queue", &[]).unwrap();
        assert!(!imports_pending(&config, &mut client).unwrap());
        // ② 水位线早于本月最后一班的冻结时点
        let both = |client: &mut postgres::Client, sql_sqlite: &str, sql_pg: &str, value: &str| {
            fx.connection.execute(sql_sqlite, [value]).unwrap();
            client.execute(sql_pg, &[&value]).unwrap();
        };
        let early = moment_text(&(crate::monthly_package::month_last_freeze_at(&month) - Duration::hours(3)));
        both(
            &mut client,
            "INSERT INTO ferry_link(id, last_heartbeat_at, watermark, unpacked_records) VALUES (1,?1,?1,0)",
            "INSERT INTO ferry_link(id, last_heartbeat_at, watermark, unpacked_records) VALUES (1,$1,$1,0)",
            &early,
        );
        assert!(matches!(settle(&mut client), Settlement::Waiting(reason) if reason.contains("水位线")));
        // ③ 水位线到齐，但本月里中断过、还没补判
        let late = moment_text(&(now - Duration::minutes(10)));
        both(&mut client, "UPDATE ferry_link SET watermark=?1, last_heartbeat_at=?1", "UPDATE ferry_link SET watermark=$1, last_heartbeat_at=$1", &late);
        both(
            &mut client,
            "INSERT INTO ferry_link_outages(down_since, detected_at, recovered_at) VALUES (?1,?1,?1)",
            "INSERT INTO ferry_link_outages(down_since, detected_at, recovered_at) VALUES ($1,$1,$1)",
            &early,
        );
        assert!(matches!(settle(&mut client), Settlement::Waiting(reason) if reason.contains("中断过")));
        both(&mut client, "UPDATE ferry_link_outages SET rejudged_at=?1", "UPDATE ferry_link_outages SET rejudged_at=$1", &late);
        assert!(matches!(settle(&mut client), Settlement::Waiting(reason) if reason.contains("还没冻结结论")));
        // ④ 冻结追上（两边各冻一遍，封账后冻结的记期后调整）→ 出封账版 v1
        let frozen = crate::ledger::freeze_missed_shifts(&fx.connection, &now).unwrap();
        assert_eq!(crate::ledger::pg::freeze_missed_shifts(&mut client, &now).unwrap(), frozen);
        assert!(frozen > 0);
        assert_eq!(settle(&mut client), Settlement::Ready);
        let v1 = ensure(&mut client, now).expect("出了封账版");
        assert_eq!(read_book(&config, &v1), read_book(&fx.config, &v1), "自动出的封账版逐格一致");
        assert_eq!(package_rows_pg(&mut client), package_rows_sqlite(&fx.connection));
        assert_eq!(ensure(&mut client, now), None, "不重复出");
        // 期后调整 → 下一轮自动出修订版
        crate::monthly_package::record_month_change(&fx.connection, month.first_day, "测试", "期后", "测试", &now).unwrap();
        write_tx(&mut client, "期后调整", |tx| record_month_change(tx, month.first_day, "测试", "期后", "测试", &now)).unwrap();
        let v2 = ensure(&mut client, now).expect("出了修订版");
        assert_eq!(read_book(&config, &v2), read_book(&fx.config, &v2), "自动出的修订版逐格一致");
        assert_eq!(package_rows_pg(&mut client), package_rows_sqlite(&fx.connection));
        assert_eq!(ensure(&mut client, now), None);
        // stale 漏标（并发窗口里可能出现）的自愈：有没计入任何一版的期后调整，照样出下一版
        client
            .execute(
                "INSERT INTO post_close_adjustments(month_label, kind, detail, actor, created_at) VALUES ($1,'测试','漏标','测试',$2)",
                &[&month.label(), &moment_text(&now)],
            )
            .unwrap();
        let v3 = ensure_previous_month_package(&config, &mut client, &now).unwrap().expect("出了 v3");
        assert!(v3.contains("修订版v3"), "{v3}");
    }

    /// 期后修订单要动到的表（更正留痕、复核标记、审计等）在 PACKAGE_TABLES 之外另抄。
    fn copy_revision_tables(fx: &Fixture, db: &TestDb) {
        let mut migrator = db.migrator_client();
        for table in ["teams", "record_corrections", "post_close_revisions"] {
            copy_rows(&fx.connection, &mut migrator, table, "");
        }
    }

    fn first_record(fx: &Fixture) -> (i64, i64) {
        fx.connection
            .query_row(
                "SELECT s.id, (SELECT item_id FROM submission_items WHERE submission_id=s.id ORDER BY id LIMIT 1) FROM submissions s WHERE submission_uuid='uuid-pgmonth-1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
    }

    fn refused_text(error: anyhow::Error) -> String {
        error.downcast::<crate::corrections::CorrectionRefused>().map(|r| r.0).unwrap_or_else(|other| panic!("应是拒绝，实为 {other:#}"))
    }

    #[test]
    fn 期后修订单_仅已封账月_原因必填_修订版本与调整留痕与sqlite版一致() {
        use crate::monthly_package::WantedItem;
        use ei_core::item_rules::Status;
        let Some(db) = TestDb::create() else { return };
        let fx = fixture();
        seed_month(&fx);
        copy_all(&fx, &db);
        copy_revision_tables(&fx, &db);
        let mut client = db.app_client();
        let (record_id, first_item) = first_record(&fx);
        let mut wanted = HashMap::new();
        wanted.insert(first_item, WantedItem { status: Status::Normal, value: String::new(), note: "误判".into() });
        let early = month_sealed_at(&business_month()) - Duration::minutes(1);
        let text = refused_text(submit_post_close_revision(&mut client, record_id, &wanted, "核实", "测试", &early).unwrap_err());
        assert!(text.contains("还没封账"), "{text}");
        let text = refused_text(submit_post_close_revision(&mut client, record_id, &wanted, "  ", "测试", &after_seal()).unwrap_err());
        assert!(text.contains("原因"), "{text}");

        let now = after_seal();
        crate::monthly_package::submit_post_close_revision(&fx.connection, record_id, &wanted, "经班组长核实为误判", "测试修订人", &now).expect("SQLite 修订");
        submit_post_close_revision(&mut client, record_id, &wanted, "经班组长核实为误判", "测试修订人", &now).expect("PG 修订");
        let sqlite_rows = |sql: &str| -> Vec<Vec<String>> {
            let mut statement = fx.connection.prepare(sql).unwrap();
            let columns = statement.column_count();
            statement
                .query_map([], |r| (0..columns).map(|i| r.get::<_, rusqlite::types::Value>(i).map(|v| format!("{v:?}"))).collect::<Result<Vec<_>, _>>())
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        let pg_rows = |client: &mut postgres::Client, sql: &str| -> Vec<Vec<String>> {
            client.query(sql, &[]).unwrap().iter().map(|r| (0..r.len()).map(|i| r.get::<_, Option<String>>(i).unwrap_or_default()).collect()).collect()
        };
        let text_rows = |rows: Vec<Vec<String>>| -> Vec<Vec<String>> {
            rows.into_iter().map(|row| row.into_iter().map(|v| v.trim_start_matches("Text(\"").trim_end_matches("\")").replace("Null", "").to_string()).collect()).collect()
        };
        for sql in [
            "SELECT month_label, CAST(device_id AS TEXT), CAST(submission_id AS TEXT), reason, changes, requested_by, requested_at FROM post_close_revisions ORDER BY id",
            "SELECT CAST(version AS TEXT), record_state, source FROM submissions WHERE submission_uuid LIKE 'uuid-pgmonth-1%' OR id IN (SELECT revised_submission_id FROM post_close_revisions) ORDER BY version",
            "SELECT month_label, kind, detail, actor FROM post_close_adjustments ORDER BY id",
            "SELECT CAST(device_id AS TEXT), CAST(item_id AS TEXT), state, opened_at, COALESCE(closed_at,'') FROM abnormal_events WHERE state<>'retracted' ORDER BY device_id, item_id, opened_at",
        ] {
            assert_eq!(pg_rows(&mut client, sql), text_rows(sqlite_rows(sql)), "{sql}");
        }
        // 以被取代的旧版为底不许再修
        assert!(refused_text(submit_post_close_revision(&mut client, record_id, &wanted, "再改", "测试", &now).unwrap_err()).contains("当前版"));
    }

    #[test]
    fn 四人同时以同一版为底提交期后修订单_只成一份() {
        use crate::monthly_package::WantedItem;
        use ei_core::item_rules::Status;
        let Some(db) = TestDb::create() else { return };
        let fx = fixture();
        seed_month(&fx);
        copy_all(&fx, &db);
        copy_revision_tables(&fx, &db);
        let (record_id, first_item) = first_record(&fx);
        let barrier = Arc::new(Barrier::new(4));
        let outcomes: Vec<anyhow::Result<i64>> = (0..4)
            .map(|i| {
                let (barrier, mut client) = (barrier.clone(), db.app_client());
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
        let mut client = db.app_client();
        let count = |client: &mut postgres::Client, sql: &str| -> i64 { client.query_one(sql, &[]).unwrap().get(0) };
        assert_eq!(count(&mut client, "SELECT COUNT(*) FROM post_close_revisions"), 1);
        assert_eq!(count(&mut client, &format!("SELECT COUNT(*) FROM submissions WHERE record_state='current' AND device_id=(SELECT device_id FROM submissions WHERE id={record_id}) AND biz_date=(SELECT biz_date FROM submissions WHERE id={record_id}) AND shift_key=(SELECT shift_key FROM submissions WHERE id={record_id})")), 1);
    }
}
