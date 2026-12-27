//! 采集端配置包下发的 PostgreSQL 版（工单 #42）。
//!
//! 口径见上一级模块：模板、设备、最近班次、未关闭异常、已作废令牌的拼装（`config_template`、`config_device`、
//! `recent_shift` 等）、内容摘要（`content_hash`）、白名单自检与封包（`seal`）都用上一级的同一份纯函数，这里只换读库写法；
//! 设备档案、模板现行项、采集端设置的读法直接用 #43 的 `devices::pg`、`templates_store::pg`、`collector_settings::pg`。
//!
//! 并发口径（写操作规矩一、二、四）：
//!   - 拼装只读、量大（模板、设备、状态、班次、最近班次、未关闭异常各取全厂一次，工单 #70② 起不再逐台查），
//!     放在**事务外**的只读、可重复读快照里做：各设备读到同一时刻的数据，不拿任何写锁；
//!   - 封包文件是外部副作用，**不进写事务**：先写到发件箱的暂存名（`.part`，摆渡与导入端只认 `.pkg`），
//!     短写事务里只做「串行锁 + 按上次摘要条件写入发布记录」，提交成功才把暂存文件挪正，没轮到自己就删掉暂存；
//!   - 「上次发布的摘要」没有单独的状态行可做条件更新（`config_publications` 只追加、摘要不唯一——内容改回去还要能再发），
//!     所以用一把**事务级咨询锁**（随事务结束自动释放，同 `worker::queue::enqueue_unique` 的先例）把各执行者的「比对 + 记录」串成一行一行，
//!     锁内用一条 `INSERT … SELECT … WHERE 上次摘要 IS DISTINCT FROM 本次` 条件写入：两个执行者同时发布同一版，只有先拿到锁的写进一条，
//!     后到的看到摘要已相同、写入 0 行，删掉自己的暂存文件返回「没发」——只发一次、只写一份文件、只记一条。
//!   - 时刻文本按字节序比较即按先后（库的排序规则见 pg::migrate）。
//!
//! 登记与归位之间的崩溃窗口（工单 #77④）：发布记录提交之后、暂存文件改名归位之前进程退出（改名报错有撤回，进程没了就没有），
//! 库里已登记这一版，发件箱里却只有摆渡看不到的 `.part`。之后每轮比对摘要都「没变」，这一版要等内容再变才发得出去。
//! 所以「摘要没变就不发」之前先自检上一条发布记录：它的文件还卡在暂存名（`.part` 在、`.pkg` 不在），并且登记已过宽限
//! （[`UNPLACED_GRACE_SECONDS`]，排除别的执行者刚登记、正在改名的瞬间）——认定这一版没发出，撤回那条登记并重发
//! （[`replace_unplaced_publication`]，撤回与重新登记在同一个短事务、同一把发布锁里，几个执行者同时发现也只重发一次）。
//! 为什么看 `.part` 而不是看 `.pkg` 在不在：配置包被摆渡取走后源文件就删了（`ei-app` 的 ferry，正式通道同理），主系统这边
//! 没有任何「已取走」的痕迹，`.pkg` 不在是正常情况；`.part` 还在才说明改名没发生（改名成功它就不存在了）。
//! 暂存文件写完连目录项一起落盘（`stage`），所以登记提交时 `.part` 一定已经在盘上，宿主机断电也不会出现「登记了、发件箱却什么都没有」。

use super::{ConfigPayload, config_device, config_template, content_hash, recent_shift, recent_shift_slots, revoked_cutoff, seal};
use crate::MainConfig;
use crate::collector_settings::pg::{abnormal_report_switches, all_fault_tags};
use crate::devices::Device;
use crate::devices::pg::{all_devices, current_status_periods, shift_plans_on};
use crate::pg::write_tx;
use crate::store::now_text;
use crate::templates_store::pg::current_items;
use ei_core::calendar::{FactoryTime, factory_now, moment_text, parse_moment};
use ei_core::contract::{ConfigAbnormalReport, ConfigOpenItem, ConfigRevokedToken};
use ei_core::ferry_package::{PARTIAL_SUFFIX, sync_dir};
use postgres::{Client, GenericClient, IsolationLevel, Transaction};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};

/// 发布配置包的事务级咨询锁键（单键 bigint 空间；别处不要用这个数）。「EICFGPUB」的字节。
const PUBLISH_LOCK_KEY: i64 = 0x4549_4346_4750_5542;

/// 发布记录登记后过了这么久（秒），它的文件还卡在暂存名，才认定登记它的进程已经不在了、这一版没发出（工单 #77④）。
/// 正常流程里「登记提交 → 暂存文件改名归位」之间只隔一次本机改名，远不到一秒；留一分钟，免得把别的执行者正在归位的
/// 发布当成没发出而重复发。代价只是崩溃后的补发最多晚一分钟，不影响正常的「配置有变化就发」。
const UNPLACED_GRACE_SECONDS: i64 = 60;

/// 一个班次里各设备的当前版（配置包「最近 1–2 个班次的收件情况」用）。参数：要下发的设备号、业务日、班次键。
/// 必须按业务日进索引，否则要把点检记录整表读一遍、随历史数据线性变慢（工单 #70②；用例 `t70_2_最近班次的查询按业务日走索引`
/// 守着执行计划）。走 `idx_submissions_date` 还是 `idx_submissions_shift` 由规划器挑；带上设备号，两条都用得上。
/// 停用设备本来就不下发，只取在用设备的不改变产出。
pub(crate) const RECENT_SHIFT_SQL: &str = "SELECT device_id, version, received_at FROM submissions \
     WHERE device_id = ANY($1) AND biz_date=$2 AND shift_key=$3 AND record_state='current' ORDER BY device_id, id";

/// 生成配置包内容（不含封包）。
///
/// 全厂的数据都是一次取齐再按设备分，没有逐台查询（工单 #70②：定时线程每 10 秒比对一次，原先每台设备各查一次状态区间、
/// 一次应检班次，三百台就是六百多条；最近班次那条当时没有索引可用，要把点检记录整表读一遍）：
///   - 设备状态区间、应检班次：`devices::pg::current_status_periods` / `shift_plans_on`，各一条语句；
///   - 最近 1–2 个班次的当前版：按业务日进索引，不靠整表扫（见 [`RECENT_SHIFT_SQL`]）；
///   - 未关闭异常：一条语句取全厂。
///
/// 产出的内容与逐台查询的旧写法逐字节相同（用例 `t70_2_配置拼装新旧写法对拍` 守着，旧写法原样留在用例里当标尺）。
/// 想让各设备读到同一时刻的数据，就在只读可重复读事务里调（[`publish_if_changed`] 就这么做）。
pub fn build_config(db: &mut impl GenericClient, now: &FactoryTime) -> anyhow::Result<ConfigPayload> {
    let today = now.date_naive();
    let template_rows: Vec<(i64, String, i64)> = db
        .query("SELECT id, name, current_version FROM templates WHERE current_version IS NOT NULL ORDER BY id", &[])?
        .iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?, row.try_get(2)?)))
        .collect::<anyhow::Result<_>>()?;
    let mut templates = Vec::with_capacity(template_rows.len());
    for (id, name, version) in template_rows {
        let items = current_items(db, id)?.unwrap_or_default();
        templates.push(config_template(id, name, version, items));
    }
    // ② 要下发的设备：没停用的。后面几样都按这批设备号一次取齐
    let in_service: Vec<Device> = all_devices(db)?.into_iter().filter(|d| d.retired_at.is_none()).collect();
    let device_ids: Vec<i64> = in_service.iter().map(|device| device.id).collect();
    let mut status_periods = current_status_periods(db, &device_ids, today)?;
    let shift_plans = shift_plans_on(db, &device_ids, today)?;
    // ④ 最近 1–2 个班次的当前版：每个班次一条查询，按设备号分（同一班同设备若有多条当前版取编号最小的一条）
    let slots = recent_shift_slots(now);
    let mut received: Vec<HashMap<i64, (i64, String)>> = Vec::with_capacity(slots.len());
    for (day, shift) in slots {
        let mut by_device = HashMap::new();
        for row in db.query(RECENT_SHIFT_SQL, &[&device_ids, &day.to_string(), &shift.key()])? {
            by_device.entry(row.try_get::<_, i64>(0)?).or_insert((row.try_get(1)?, row.try_get(2)?));
        }
        received.push(by_device);
    }
    // ⑤ 未关闭异常项：一条查询取全厂，按设备分；同一开始时刻按点检项、编号排
    let mut open_items: HashMap<i64, Vec<ConfigOpenItem>> = HashMap::new();
    for row in db.query(
        "SELECT device_id, item_id, item_name, opened_at FROM abnormal_events WHERE state='open' AND void_state<>'voided' \
         ORDER BY device_id, opened_at, item_id, id",
        &[],
    )? {
        open_items.entry(row.try_get(0)?).or_default().push(ConfigOpenItem {
            item_id: row.try_get(1)?,
            item_name: row.try_get(2)?,
            opened_at: row.try_get(3)?,
        });
    }
    let mut devices = Vec::with_capacity(in_service.len());
    for device in in_service {
        let status_period = status_periods.remove(&device.id);
        // 一条应检班次都没登记过的设备按空串（同 `devices::pg::shift_plan_on`）
        let shift_plan = shift_plans.get(&device.id).map(String::as_str).unwrap_or_default();
        let recent_shifts =
            slots.iter().zip(&received).map(|((day, shift), by_device)| recent_shift(*day, *shift, by_device.get(&device.id).cloned())).collect();
        let open = open_items.remove(&device.id).unwrap_or_default();
        devices.push(config_device(device, status_period, shift_plan, recent_shifts, open));
    }
    let revoked_tokens = db
        .query(
            "SELECT h.token_hash, d.code, d.name, COALESCE(h.revoke_kind,'reissued'), h.revoked_at FROM qr_token_history h \
             JOIN devices d ON d.id=h.device_id WHERE h.revoked_at IS NOT NULL AND h.revoked_at >= $1 ORDER BY h.id",
            &[&revoked_cutoff(now)],
        )?
        .iter()
        .map(|row| {
            Ok(ConfigRevokedToken {
                token_hash: row.try_get(0)?,
                device_code: row.try_get(1)?,
                device_name: row.try_get(2)?,
                kind: row.try_get(3)?,
                revoked_at: row.try_get(4)?,
            })
        })
        .collect::<anyhow::Result<_>>()?;
    // ⑥⑦ 采集端设置（#21）；⑦ #35 起按事业部各一个，下发按事业部的开关表（没有行的事业部采集端按关）
    let fault_tags = all_fault_tags(db)?;
    let abnormal_report_enabled = ConfigAbnormalReport::ByDivision(abnormal_report_switches(db)?);
    // ⑧ #68：本点检月生效的每班工作时间；带上它就是告诉采集端「补填的工时这边收得下」
    let month = ei_core::calendar::inspection_month_of(today);
    let shift_work_hours = Some(crate::sheets::pg::hours_for(&crate::sheets::pg::shift_hours_rows(db)?, &month));
    Ok(ConfigPayload { generated_at: moment_text(now), templates, devices, revoked_tokens, fault_tags, abnormal_report_enabled, shift_work_hours })
}

/// 最近一次发布的内容摘要（还没发过为 None）。
pub fn last_published_hash(db: &mut impl GenericClient) -> anyhow::Result<Option<String>> {
    Ok(last_publication(db)?.map(|last| last.content_hash))
}

/// 最近一条发布记录。
struct LastPublication {
    id: i64,
    content_hash: String,
    filename: String,
    /// 登记时刻（厂区时刻文本）
    published_at: String,
}

fn last_publication(db: &mut impl GenericClient) -> anyhow::Result<Option<LastPublication>> {
    let Some(row) = db.query_opt("SELECT id, content_hash, filename, published_at FROM config_publications ORDER BY id DESC LIMIT 1", &[])? else {
        return Ok(None);
    };
    Ok(Some(LastPublication { id: row.try_get(0)?, content_hash: row.try_get(1)?, filename: row.try_get(2)?, published_at: row.try_get(3)? }))
}

/// 暂存名：发件箱里 `<文件名>.part`（摆渡与导入端只认 `.pkg`，看不到它）。
fn staged_path(directory: &Path, filename: &str) -> PathBuf {
    directory.join(format!("{filename}{PARTIAL_SUFFIX}"))
}

/// 上一条发布记录是不是「登记了却没放进发件箱」（工单 #77④，判据见模块说明）：它的文件还卡在暂存名、正式文件不在，
/// 并且登记已过宽限。登记时刻认不出的按已过宽限算（文件确实卡在暂存名，没有理由再等）。
/// 只看两个文件在不在，不读文件内容；每轮比对多两次查文件属性，不进事务。
fn unplaced_after_grace(outbox: &Path, last: &LastPublication) -> bool {
    let stuck_in_staging = staged_path(outbox, &last.filename).exists() && !outbox.join(&last.filename).exists();
    stuck_in_staging
        && parse_moment(&last.published_at).is_none_or(|registered| (factory_now() - registered).num_seconds() >= UNPLACED_GRACE_SECONDS)
}

/// 登记一次发布（短写事务体，只做库操作，可被整段重跑）：先拿发布咨询锁，再按「上次摘要与本次不同（或 force）」条件写入一条发布记录。
/// 写进了返回新记录编号；摘要已相同（别的执行者刚发过同一版）返回 None。
pub fn claim_publication(tx: &mut Transaction<'_>, hash: &str, filename: &str, force: bool) -> anyhow::Result<Option<i64>> {
    tx.execute("SELECT pg_advisory_xact_lock($1)", &[&PUBLISH_LOCK_KEY])?;
    // 拿到锁之后的这条语句是新快照（READ COMMITTED），看得见前一个执行者刚提交的记录
    let row = tx.query_opt(
        "INSERT INTO config_publications(content_hash, filename, published_at) SELECT $1, $2, $3 \
         WHERE $4 OR (SELECT content_hash FROM config_publications ORDER BY id DESC LIMIT 1) IS DISTINCT FROM $1 RETURNING id",
        &[&hash, &filename, &now_text(), &force],
    )?;
    Ok(row.map(|row| row.try_get(0)).transpose()?)
}

/// 撤回一条「登记了却没放进发件箱」的发布记录并重新登记这一版（工单 #77④；短写事务体，只做库操作，可被整段重跑）。
/// 与 [`claim_publication`] 用同一把发布咨询锁。锁内先删那条记录：删到了才登记新记录、返回新编号；
/// 没删到说明别的执行者已经撤回并重发过，返回 None（调用方删掉自己的暂存文件）——几个执行者同时发现也只重发一次。
/// 不看摘要直接登记：能走到这里就是摘要与被撤回的那条相同、而那一版确实没发出（再往前一条摘要是否相同都得发）。
pub fn replace_unplaced_publication(tx: &mut Transaction<'_>, unplaced_id: i64, hash: &str, filename: &str) -> anyhow::Result<Option<i64>> {
    tx.execute("SELECT pg_advisory_xact_lock($1)", &[&PUBLISH_LOCK_KEY])?;
    if tx.execute("DELETE FROM config_publications WHERE id=$1", &[&unplaced_id])? == 0 {
        return Ok(None);
    }
    let row = tx.query_one(
        "INSERT INTO config_publications(content_hash, filename, published_at) VALUES ($1, $2, $3) RETURNING id",
        &[&hash, &filename, &now_text()],
    )?;
    Ok(Some(row.try_get(0)?))
}

/// 封包写到发件箱的暂存名（与 `write_atomically` 同一个后缀，摆渡与导入端只认 `.pkg`，看不到它），写完连目录项一起落盘。返回暂存路径。
/// 目录项也要落盘（工单 #77④）：发布记录提交之前暂存文件必须已经稳稳在盘上，「登记了却没归位」才能靠它认出来
/// （宿主机断电丢了目录项的话，发件箱里什么都没有，与被摆渡取走分不清）。
fn stage(directory: &Path, filename: &str, data: &[u8]) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(directory)?;
    let path = staged_path(directory, filename);
    let written = std::fs::File::create(&path).and_then(|mut file| {
        file.write_all(data)?;
        file.sync_all()?;
        sync_dir(directory)
    });
    if let Err(error) = written {
        // 工单 #64：每次重发都换新文件名，磁盘满时不删半截文件会越堆越满
        let _ = std::fs::remove_file(&path);
        return Err(error);
    }
    Ok(path)
}

/// 删暂存文件（没轮到发布、或写事务失败时）；删不掉只记日志，`.part` 文件不会被摆渡带走。
fn discard(path: &Path) {
    if let Err(error) = std::fs::remove_file(path) {
        tracing::warn!("[配置下发] 删暂存配置包 {} 失败：{error}", path.display());
    }
}

/// 有变化（或 force）才生成配置包放进内→外发件箱，返回是否发了；自己管事务，所以收 `&mut Client`。
/// 步骤：① 只读快照里拼装、算摘要（事务外）；摘要与上次相同且不 force 时，先自检上一条发布记录是不是登记了却没放进发件箱
/// （工单 #77④，见模块说明），放进去了（或已被摆渡取走）就直接返回；② 封包写暂存（事务外）；
/// ③ 短写事务 [`claim_publication`]（补发没放进发件箱的那一版时是 [`replace_unplaced_publication`]：撤回旧登记 + 登记新的）；
/// ④ 提交后把暂存挪正。挪正失败就删掉刚记的发布记录（下一轮按「有变化」重发）并报错。
pub fn publish_if_changed(config: &MainConfig, client: &mut Client, now: &FactoryTime, force: bool) -> anyhow::Result<bool> {
    let payload = {
        let mut snapshot = client.build_transaction().isolation_level(IsolationLevel::RepeatableRead).read_only(true).start()?;
        let payload = build_config(&mut snapshot, now)?;
        snapshot.commit()?;
        payload
    };
    let hash = content_hash(&payload)?;
    // 要补发的上一条记录（工单 #77④）：摘要没变、不是强制发，而它登记的文件过了宽限还卡在暂存名——那一版其实没发出
    let same_as_last = if force { None } else { last_publication(client)?.filter(|last| last.content_hash == hash) };
    let unplaced = match same_as_last {
        Some(last) if unplaced_after_grace(&config.config_outbox, &last) => {
            tracing::warn!("[配置下发] 上次登记的配置包 {} 没有放进发件箱（登记后、归位前进程中断），撤回登记并重发这一版", last.filename);
            Some(last)
        }
        // 摘要没变，上一版也确实放进过发件箱（还在，或已被摆渡取走）：不发
        Some(_) => return Ok(false),
        None => None,
    };
    let (filename, data) = seal(config, &payload)?;
    let staged = stage(&config.config_outbox, &filename, &data)?;
    let claim = write_tx(client, "发布采集端配置包", |tx| match &unplaced {
        Some(last) => replace_unplaced_publication(tx, last.id, &hash, &filename),
        None => claim_publication(tx, &hash, &filename, force),
    });
    let claimed = match claim {
        Ok(claimed) => claimed,
        Err(error) => {
            // 不知道提交成没成的留着暂存：真登记了，下一轮会认出「登记了却没放进发件箱」并重发；没登记，由例行清理收走
            if !crate::pg::commit_unknown(&error) {
                discard(&staged);
            }
            return Err(error);
        }
    };
    let Some(publication_id) = claimed else {
        discard(&staged);
        return Ok(false);
    };
    if let Err(error) = std::fs::rename(&staged, config.config_outbox.join(&filename)) {
        discard(&staged);
        let undo = write_tx(client, "撤回未落盘的配置包发布记录", |tx| {
            tx.execute("DELETE FROM config_publications WHERE id=$1", &[&publication_id])?;
            Ok(())
        });
        if let Err(undo_error) = undo {
            tracing::error!("[配置下发] 配置包 {filename} 没放进发件箱，撤回发布记录 {publication_id} 也失败：{undo_error:#}");
        }
        return Err(anyhow::Error::new(error).context(format!("把配置包 {filename} 放进发件箱")));
    }
    if let Some(last) = unplaced {
        // 没发出去的那份旧暂存文件放在最后一步清：必须等旧登记撤回（事务提交）之后——先清的话，万一撤回前中断，
        // 旧登记还在而 `.part` 没了，就再也认不出来。撤回后中断留下的旧 `.part` 已没有登记指向它，由一小时后的例行清理收走
        let stale = staged_path(&config.config_outbox, &last.filename);
        match std::fs::remove_file(&stale) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                tracing::warn!("[配置下发] 删没发出去的旧暂存配置包 {} 失败（一小时后例行清理会再清）：{error}", stale.display());
            }
            _ => {}
        }
    }
    Ok(true)
}

#[cfg(test)]
pub(crate) mod tests;
