//! 数据恢复的 PostgreSQL 版（工单 #44，并入 #25 问题①「恢复失败处置」）。
//!
//! 在双端架构里的位置：备份进程与命令行的恢复都走这里（流程说明见上一级 `restore.rs` 的模块头）。
//! 维护标记、已导入归档与重放沿用 `super::`。
//!
//! 整库写回（[`restore_database`]）在**一个事务**里做完，用迁移账号（库与表的主人；应用账号没有这个权限）：
//!   1. 拿迁移咨询锁（与表结构迁移互斥），设等锁上限；
//!   2. 删掉现有的表、函数、指纹 schema（只删本系统建的两个 schema 里的东西）；
//!   3. 按程序自带的迁移清单重建到备份时的表结构版本（表结构不从备份文件里来，见 backup/pg.rs 模块说明）；
//!   4. 先摘外键与普通索引，逐表 COPY 装回数据并核对行数，再把索引建回、外键加回（加回时整表校验引用完整），把自增序列推到最大号之后；
//!   5. 迁到程序的最新版本，给应用账号重新授权；
//!   6. 提交。中途任何一步失败整体回滚，库保持恢复前的样子——这就是 #25 问题①说的「还没动库」。
//!      提交这一步本身按「已写回」算（评审 2026-12-13 裁定）：提交前先在恢复留痕记下「库已写回」，提交报错（如连接在提交时
//!      断开，服务端可能已落地）或进程死在提交途中，都记「需人工处置」、维护态保持——宁可多一次人工确认，不可误报没动库。
//! 留痕表的护栏（触发器）只挡改删，装数是插入，不用关护栏。
//!
//! 恢复主流程（[`restore_backup`]）在上一级模块头所列步骤上有几处要说明（#25 问题①）：
//!   - 维护标记只在「成功」或「库还没写回就失败」时撤；库已写回（提交）之后任何一步失败——照片对齐、重放、下发配置——
//!     保持维护态，恢复留痕记「需人工处置」，由管理员在备份页确认处置完后解除（[`release_maintenance`]）；
//!   - 备份进程中断后重启（`backup::pg::recover_interrupted`）同一口径：库已写回的不撤标记；
//!   - 没做完就重做的，对账基准沿用头一次动手之前记下的那份（[`save_baseline`]）：那时主库已经换成备份点的数据，再查只会得到「应补回 0 条」。
//! 审计、通知、重放、下发采集端配置这几步要调后台侧（#42）的 PostgreSQL 版，这里经 [`RestoreFollowups`] 调用，
//! 切换时接上 #42 的 `store::pg`、`worker` 队列与 `config_publish`；测试里用记录调用的假实现。

use super::*;
use crate::backup::pg::{DumpInfo, connect, file_path, quote_ident, schema_problem};
use crate::pg::PgMigration;
use anyhow::Context;
use postgres::{Client, Transaction};
use std::io::{Read, Write};
use std::time::{Duration, Instant};

/// 整库写回时的等锁上限：维护态下没人写，正常拿得到；万一有忘提交的连接攥着锁，等这么久就放弃（整体回滚、库不动）。
pub const RESTORE_LOCK_TIMEOUT: Duration = Duration::from_secs(60);

/// 整库写回的结果。
#[derive(Debug, Clone, Default)]
pub struct DatabaseRestoreStats {
    /// 装回的表数
    pub tables: usize,
    /// 装回的行数
    pub rows: u64,
    /// 重建到的备份时表结构版本
    pub from_version: i64,
    /// 写回后又迁了几版（程序比备份新时）
    pub migrated_after: usize,
    /// 写回用时
    pub elapsed: Duration,
}

/// 删掉本系统在两个 schema 里建的全部对象（表连带索引、触发器、自增序列，函数，指纹 schema）。
/// 只删迁移账号自己是主人的对象；public schema 本身不删（保留部署方给它设的权限）。
const DROP_EVERYTHING: &str = "
DO $$
DECLARE item record;
BEGIN
    FOR item IN SELECT format('%I.%I', n.nspname, c.relname) AS name
                  FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
                 WHERE n.nspname = 'public' AND c.relkind IN ('r', 'p', 'v', 'm') AND pg_get_userbyid(c.relowner) = current_user
    LOOP
        EXECUTE 'DROP TABLE IF EXISTS ' || item.name || ' CASCADE';
    END LOOP;
    FOR item IN SELECT p.oid::regprocedure::text AS name
                  FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
                 WHERE n.nspname = 'public' AND pg_get_userbyid(p.proowner) = current_user
    LOOP
        EXECUTE 'DROP FUNCTION IF EXISTS ' || item.name || ' CASCADE';
    END LOOP;
    FOR item IN SELECT format('%I.%I', n.nspname, c.relname) AS name
                  FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
                 WHERE n.nspname = 'public' AND c.relkind = 'S' AND pg_get_userbyid(c.relowner) = current_user
    LOOP
        EXECUTE 'DROP SEQUENCE IF EXISTS ' || item.name || ' CASCADE';
    END LOOP;
END $$;
DROP SCHEMA IF EXISTS fingerprints CASCADE;
";

/// 两个 schema 里的外键：(限定表名, 约束名, 定义)。
fn foreign_keys(
    transaction: &mut Transaction<'_>,
) -> anyhow::Result<Vec<(String, String, String)>> {
    Ok(transaction
        .query(
            "SELECT format('%I.%I', n.nspname, c.relname), con.conname::text, pg_get_constraintdef(con.oid)
               FROM pg_constraint con
               JOIN pg_class c ON c.oid = con.conrelid
               JOIN pg_namespace n ON n.oid = c.relnamespace
              WHERE con.contype = 'f' AND n.nspname IN ('public', 'fingerprints')
              ORDER BY 1, 2",
            &[],
        )?
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .collect())
}

/// 两个 schema 里的普通索引：(限定索引名, 建索引语句)。主键与唯一约束自带的不算：它们按约束管，装数时留着，重复的行当场报错。
/// 外键可能靠某个唯一索引撑着，要在摘掉外键之后查、之后摘。
fn plain_indexes(transaction: &mut Transaction<'_>) -> anyhow::Result<Vec<(String, String)>> {
    Ok(transaction
        .query(
            "SELECT format('%I.%I', n.nspname, i.relname), pg_get_indexdef(x.indexrelid)
               FROM pg_index x
               JOIN pg_class i ON i.oid = x.indexrelid
               JOIN pg_namespace n ON n.oid = i.relnamespace
              WHERE n.nspname IN ('public', 'fingerprints')
                AND NOT EXISTS (SELECT 1 FROM pg_constraint con WHERE con.conindid = x.indexrelid)
              ORDER BY 1",
            &[],
        )?
        .iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect())
}

/// 把自增（identity）列的序列推到当前最大号之后。
fn reset_identities(transaction: &mut Transaction<'_>) -> anyhow::Result<()> {
    let columns: Vec<(String, String, String)> = transaction
        .query(
            "SELECT table_schema::text, table_name::text, column_name::text FROM information_schema.columns
              WHERE is_identity = 'YES' AND table_schema IN ('public', 'fingerprints')",
            &[],
        )?
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .collect();
    for (schema, table, column) in columns {
        let qualified = format!("{}.{}", quote_ident(&schema), quote_ident(&table));
        transaction.execute(
            &format!(
                "SELECT setval(pg_get_serial_sequence($1, $2), COALESCE((SELECT max({col}) FROM {qualified}), 0) + 1, false)",
                col = quote_ident(&column)
            ),
            &[&qualified, &column],
        )?;
    }
    Ok(())
}

/// 把一个备份点的逐表导出整库写回（一个事务，失败整体回滚）。`client` 须是迁移账号；`migrations` 是程序的迁移清单；
/// `app_role` 是要重新授权的应用账号；`progress` 每装完一张表、建完一个索引调一次；`before_commit` 在提交前调一次（调用方在此记下
/// 「库已写回」：提交一旦发出，结果不明也按已写回处理），它出错就不提交、整体回滚。
pub fn restore_database(
    client: &mut Client,
    directory: &Path,
    info: &DumpInfo,
    migrations: &[PgMigration],
    app_role: &str,
    mut progress: impl FnMut(&str),
    before_commit: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<DatabaseRestoreStats> {
    if let Some(problem) = schema_problem(&info.schema_versions, migrations) {
        anyhow::bail!("{problem}");
    }
    let started = Instant::now();
    let from_version = info.schema_versions.last().map(|v| v.0).unwrap_or(0);
    let mut transaction = client.transaction()?;
    transaction.batch_execute(&format!(
        "SET LOCAL lock_timeout = {}",
        RESTORE_LOCK_TIMEOUT.as_millis()
    ))?;
    transaction.execute(
        "SELECT pg_advisory_xact_lock($1)",
        &[&crate::pg::migrate::MIGRATION_LOCK_KEY],
    )?;
    // 只有库表的主人（迁移账号）能整库写回；应用账号连上来直接拒绝，免得删不掉别人的表、装数时撞主键才报错
    let owner: bool = transaction
        .query_one("SELECT pg_get_userbyid(nspowner) = current_user FROM pg_namespace WHERE nspname = 'public'", &[])?
        .get(0);
    anyhow::ensure!(
        owner,
        "整库写回须用迁移账号（MAIN_PG_MIGRATE_URL），当前账号不是库表的主人，应用账号没有这个权限"
    );
    transaction
        .batch_execute(DROP_EVERYTHING)
        .context("清掉现有的表")?;
    // 按备份里记的那几版原样重建（版本号可能有空档：空档里的版本是备份之后才合入的，装完数再随「迁到最新」补上）
    let at_backup: Vec<&PgMigration> = migrations
        .iter()
        .filter(|m| {
            info.schema_versions
                .iter()
                .any(|(version, _)| *version == m.version)
        })
        .collect();
    let at_backup: Vec<PgMigration> = at_backup
        .into_iter()
        .map(|m| PgMigration {
            version: m.version,
            name: m.name,
            sql: m.sql,
        })
        .collect();
    crate::pg::migrate::migrate_in(&mut transaction, &at_backup).context("重建备份时的表结构")?;
    // 摘外键再装：自引用的表（如令牌的替换链）与表之间的先后都不用排；装完加回时整表校验引用完整
    let keys = foreign_keys(&mut transaction)?;
    for (table, name, _) in &keys {
        transaction.batch_execute(&format!(
            "ALTER TABLE {table} DROP CONSTRAINT {}",
            quote_ident(name)
        ))?;
    }
    // 普通索引也先摘掉，装完再建：带着索引装，每一行都要插进每个索引；装完一次建，库可以排好序、多个进程一起建。
    // 建索引语句取自刚按迁移清单建好的库，不是备份文件，装完照原样建回去，表结构与校验和都不变
    let indexes = plain_indexes(&mut transaction)?;
    for (name, _) in &indexes {
        transaction.batch_execute(&format!("DROP INDEX {name}"))?;
    }
    let mut stats = DatabaseRestoreStats {
        from_version,
        ..Default::default()
    };
    for table in &info.tables {
        // 装数时停掉这张表的触发器：list_totals 的条数是照备份原样装回的，触发器再记一遍就翻倍了；留痕护栏只管改删，装数用不着
        transaction.batch_execute(&format!("ALTER TABLE {} DISABLE TRIGGER USER", table.qualified()))?;
        let file = std::fs::File::open(file_path(directory, &table.file))
            .with_context(|| format!("打开 {}", table.file))?;
        let mut reader = flate2::read::GzDecoder::new(file);
        let mut writer = transaction
            .copy_in(&format!(
                "COPY {} ({}) FROM STDIN",
                table.qualified(),
                table.column_list()
            ))
            .with_context(|| {
                format!(
                    "装回表 {}（备份里的表或列本程序的表结构里没有）",
                    table.qualified()
                )
            })?;
        let mut buffer = vec![0u8; 1024 * 1024];
        loop {
            let read = reader
                .read(&mut buffer)
                .with_context(|| format!("解压 {}", table.file))?;
            if read == 0 {
                break;
            }
            writer.write_all(&buffer[..read])?;
        }
        let rows = writer
            .finish()
            .with_context(|| format!("装回表 {}", table.qualified()))?;
        anyhow::ensure!(
            rows == table.rows,
            "表 {} 装回 {rows} 行，备份说明是 {} 行",
            table.qualified(),
            table.rows
        );
        transaction.batch_execute(&format!("ALTER TABLE {} ENABLE TRIGGER USER", table.qualified()))?;
        stats.tables += 1;
        stats.rows += rows;
        progress(&table.name);
    }
    for (name, definition) in &indexes {
        transaction.batch_execute(definition).with_context(|| format!("装完数据后建索引 {name}"))?;
        progress(name); // 大表建一个索引可能要几分钟：也报一次进度
    }
    for (table, name, definition) in &keys {
        transaction
            .batch_execute(&format!(
                "ALTER TABLE {table} ADD CONSTRAINT {} {definition}",
                quote_ident(name)
            ))
            .with_context(|| format!("加回外键 {table}.{name}（备份里有引用不到的记录）"))?;
    }
    reset_identities(&mut transaction)?;
    stats.migrated_after = crate::pg::migrate::migrate_in(&mut transaction, migrations)
        .context("写回后迁到最新表结构")?;
    crate::pg::grants::grant_app(&mut transaction, app_role)?;
    before_commit()?;
    #[cfg(test)]
    if let Some(hook) = BEFORE_COMMIT_HOOK.with(|hook| hook.borrow_mut().take()) {
        let pid: i32 = transaction.query_one("SELECT pg_backend_pid()", &[])?.get(0);
        hook(pid);
    }
    transaction
        .commit()
        .context("提交整库写回（提交结果不明，按主库已写回处理）")?;
    stats.elapsed = started.elapsed();
    // 统计信息不进事务：写回后让查询规划按新数据走（失败不影响恢复结果）
    if let Err(error) = client.batch_execute("ANALYZE") {
        tracing::warn!("[恢复] 写回后 ANALYZE 失败：{error}");
    }
    Ok(stats)
}

// 测试用：提交前回调，参数是写回连接的后端进程号（用来在提交前掐断连接，模拟提交时断线）。只在本线程生效。
#[cfg(test)]
thread_local! {
    pub(crate) static BEFORE_COMMIT_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce(i32)>>> =
        const { std::cell::RefCell::new(None) };
}

// ---------------------------------------------------------------------------------------------
// 维护态（#25 问题①）
// ---------------------------------------------------------------------------------------------

/// 还没解除的「需人工处置」恢复：(留痕编号, 备份编号)，最新的在前。
pub fn pending_attention(ops: &Connection) -> rusqlite::Result<Vec<(i64, String)>> {
    let mut statement =
        ops.prepare("SELECT id, backup_id FROM restore_log WHERE state=? AND released_at IS NULL ORDER BY id DESC")?;
    let rows = statement.query_map([backup::RESTORE_ATTENTION], |r| Ok((r.get(0)?, r.get(1)?)))?;
    rows.collect()
}

/// 按恢复留痕摆正维护标记：有没解除的「需人工处置」恢复就立（写明是哪一次、怎么解除），没有就撤。
/// 恢复结束、备份进程启动、管理员解除时都调；正在执行的恢复由恢复流程自己立标记，不调这里。
pub fn sync_maintenance_flag(config: &MainConfig, ops: &Connection) -> anyhow::Result<()> {
    match pending_attention(ops)?.first() {
        Some((restore_id, backup_id)) => set_maintenance_flag(
            config,
            &format!(
                "第 {restore_id} 次恢复（到备份点 {backup_id}）主库已写回、后续步骤没做完，需人工处置。处置完后由管理员在备份页「解除维护」恢复服务"
            ),
        )?,
        None => clear_maintenance_flag(config),
    }
    Ok(())
}

/// 管理员确认「需人工处置」的恢复已处置完，解除维护（备份页按钮）。处置说明必填，谁、何时、说明记进恢复留痕。
/// 返回 Ok(说明) 或不受理的原因；有恢复正在执行时不受理（免得把执行中的维护态撤掉）。
pub fn release_maintenance(
    config: &MainConfig,
    restore_id: i64,
    actor: &str,
    note: &str,
) -> anyhow::Result<Result<String, String>> {
    let note = note.trim();
    if note.is_empty() {
        return Ok(Err("请写明处置情况再解除".into()));
    }
    let ops = backup::open_ops(config)?;
    let running: bool = ops.query_row(
        "SELECT EXISTS(SELECT 1 FROM restore_log WHERE state='running')",
        [],
        |r| r.get(0),
    )?;
    if running {
        return Ok(Err("有恢复正在执行，请等它结束".into()));
    }
    let changed = ops.execute(
        "UPDATE restore_log SET released_by=?, released_at=?, release_note=? WHERE id=? AND state=? AND released_at IS NULL",
        params![actor, now_text(), note.chars().take(LOG_DETAIL_MAX_CHARS).collect::<String>(), restore_id, backup::RESTORE_ATTENTION],
    )?;
    if changed == 0 {
        return Ok(Err(format!(
            "第 {restore_id} 次恢复不是待人工处置的状态（可能已被解除）"
        )));
    }
    forget_settled_baselines(&ops)?;
    sync_maintenance_flag(config, &ops)?;
    let left = pending_attention(&ops)?.len();
    Ok(Ok(if left == 0 {
        format!("已解除第 {restore_id} 次恢复的维护态，服务已恢复")
    } else {
        format!("已解除第 {restore_id} 次恢复；还有 {left} 次恢复待人工处置，维护态保持")
    }))
}

// ---------------------------------------------------------------------------------------------
// 恢复主流程（PostgreSQL 版）
// ---------------------------------------------------------------------------------------------

/// 主库里已有的记录编号（点检提交与免检申报）。
fn recorded_uuids_pg(client: &mut Client) -> anyhow::Result<BTreeSet<String>> {
    let mut uuids = BTreeSet::new();
    for sql in [
        "SELECT submission_uuid FROM submissions",
        "SELECT submission_uuid FROM shift_exceptions WHERE submission_uuid IS NOT NULL",
        "SELECT submission_uuid FROM shift_hour_entries",
    ] {
        uuids.extend(
            client
                .query(sql, &[])?
                .iter()
                .map(|r| r.get::<_, String>(0)),
        );
    }
    Ok(uuids)
}

/// 等后台把手上的任务做完最多等多久。平时一个任务几秒；等不到（包特别大，或后台刚被杀、任务的租约还没到期）就不等了：
/// 换库之后那个任务的租约对不上，它自己会停手，不会写进恢复后的库。
const LANES_SETTLE_LIMIT: Duration = Duration::from_secs(60);

/// 立了维护标记之后，等主系统后台把正在做的任务做完：后台不再领新的，手上这一件还在写库。
/// 等它写完再做「恢复前自动备份」和对账基准，那几条记录才两头都记得上。
fn wait_for_running_tasks(client: &mut Client, limit: Duration) -> anyhow::Result<()> {
    let started = Instant::now();
    loop {
        let running: i64 = client
            .query_one("SELECT count(*) FROM task_queue WHERE state='running' AND lease_until > ei_utc_text(now())", &[])?
            .get(0);
        if running == 0 {
            return Ok(());
        }
        if started.elapsed() >= limit {
            tracing::warn!("[恢复] 等了 {} 秒，后台还有 {running} 个任务没做完，不再等", limit.as_secs());
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// 把这次恢复的对账基准记进备份操作库，返回完整的基准：现在主库里查到的，加上之前没做完、还没处置的恢复留下的。
/// 要在动主库之前记好：写回一提交，原来的入账流水就没了，重做时只有这里还知道该补回哪些。
fn save_baseline(ops: &Connection, restore_id: i64, mut live: BTreeSet<String>) -> anyhow::Result<BTreeSet<String>> {
    let mut statement = ops.prepare(
        "SELECT b.submission_uuid FROM restore_baseline b JOIN restore_log l ON l.id=b.restore_id WHERE l.state=? AND l.released_at IS NULL",
    )?;
    for uuid in statement.query_map([backup::RESTORE_ATTENTION], |r| r.get::<_, String>(0))? {
        live.insert(uuid?);
    }
    let transaction = ops.unchecked_transaction()?;
    for uuid in &live {
        transaction.execute("INSERT INTO restore_baseline(restore_id, submission_uuid) VALUES (?,?)", params![restore_id, uuid])?;
    }
    transaction.commit()?;
    Ok(live)
}

/// 删掉用不着的对账基准：只有「需人工处置」且没解除的恢复还可能重做，别的（成功了、没动库就失败了、人工处置完了）都不用留。
fn forget_settled_baselines(ops: &Connection) -> rusqlite::Result<()> {
    ops.execute(
        "DELETE FROM restore_baseline WHERE restore_id NOT IN (SELECT id FROM restore_log WHERE state=? AND released_at IS NULL)",
        [backup::RESTORE_ATTENTION],
    )?;
    Ok(())
}

/// 主库里在备份点之后经摆渡入账的记录编号（对账基准的一半；另一半在写回后减去备份点里已有的）。
fn live_imported_after(client: &mut Client, started_at: &str) -> anyhow::Result<BTreeSet<String>> {
    Ok(client
        .query(
            "SELECT DISTINCT submission_uuid FROM ferry_records WHERE result='入账' AND created_at>=$1 AND submission_uuid IS NOT NULL",
            &[&started_at],
        )?
        .iter()
        .map(|r| r.get(0))
        .collect())
}

/// 恢复说明里讲「哪些文件坏了没装回」的一句；没有坏的返回空。
fn damaged_text(damaged: &[String]) -> String {
    if damaged.is_empty() {
        return String::new();
    }
    let shown = damaged.iter().take(MISSING_SHOWN).cloned().collect::<Vec<_>>().join("、");
    format!(
        "注意：备份盘上有 {} 个文件已经损坏，没有装回：{shown}{}。对应的照片在页面上看不到；请检查备份盘，并尽快做一份新备份。",
        damaged.len(),
        if damaged.len() > MISSING_SHOWN { " 等（全部见备份进程日志）" } else { "" }
    )
}

fn short_time(text: &str) -> String {
    text.chars().take(16).collect::<String>().replace('T', " ")
}

/// 把主系统恢复到一个备份点（PostgreSQL 版）。失败不返回错误（原因写进返回值与恢复留痕），调用方看 ok；
/// 只有备份操作库本身打不开才返回错误。步骤见上一级模块说明，库的写回是 [`restore_database`]（一个事务），并按 #25 问题①：
/// 主库写回提交之前的任何失败——校验、恢复前备份、写回本身——库都没动，记失败、撤维护标记；
/// 写回提交之后的失败记「需人工处置」、维护标记保留，由管理员处置完在备份页解除。
pub fn restore_backup(
    backup: &crate::backup::pg::PgBackup<'_>,
    backup_id: &str,
    actor: &str,
    request_id: Option<i64>,
) -> anyhow::Result<RestoreOutcome> {
    let config = backup.config;
    backup.sync_catalog(None)?;
    let ops = backup::open_ops(config)?;
    let mut outcome = RestoreOutcome::default();
    let found = backup::find_run(&ops, backup_id)?;
    let Some(run) = found.clone().filter(|r| r.state == backup::RUN_OK) else {
        outcome.summary = match found.filter(|r| r.state == backup::RUN_UNUSABLE) {
            Some(run) => format!("备份 {backup_id} 未恢复：{}", run.detail.unwrap_or_default()),
            None => format!("备份 {backup_id} 不在可用备份清单里（可能已过期清理或备份目录不对），未恢复"),
        };
        return Ok(outcome);
    };
    let location = PathBuf::from(&run.location);
    let directory = backup::snapshot_dir(&location, backup_id);
    ops.execute(
        "INSERT INTO restore_log(request_id, backup_id, backup_started_at, requested_by, started_at, state) VALUES (?,?,?,?,?,'running')",
        params![request_id, backup_id, run.started_at, actor, now_text()],
    )?;
    let restore_id = ops.last_insert_rowid();
    let mut stage = "校验备份点";
    let mut db_written = false;
    let result = (|| -> anyhow::Result<String> {
        let keys = crate::backup::pg::load_verify_keys(&crate::backup::pg::key_location(config))?;
        let problems = crate::backup::pg::verify_snapshot(&directory, &location, &keys, false, &|_| false);
        anyhow::ensure!(
            problems.is_empty(),
            "备份点校验不通过：{}",
            problems.join("；")
        );
        let manifest = backup::read_manifest(&directory)?;
        let info = crate::backup::pg::manifest_info(&manifest)?;
        let migrations = crate::pg::main_migrations();
        if let Some(problem) = schema_problem(&info.schema_versions, &migrations) {
            anyhow::bail!("{problem}");
        }
        let since_epoch = manifest["started_epoch"]
            .as_f64()
            .unwrap_or(run.started_epoch);
        let started_at = manifest["started_at"]
            .as_str()
            .unwrap_or(&run.started_at)
            .to_string();
        let Some(migrator) = &backup.pg.migrator else {
            anyhow::bail!(
                "备份进程没有配迁移账号（MAIN_PG_MIGRATE_URL），不能写回主库：应用账号没有这个权限"
            );
        };
        stage = "检查目标库";
        let mut before = connect(&backup.pg.app, backup.pg, "restore-read")?;
        // 新机器上刚建好的空库：表还没有，下面读基准、恢复前备份都做不了，当场说清楚差哪一步（#87 ③）
        let has_tables: bool = before
            .query_one("SELECT to_regclass('public.ferry_records') IS NOT NULL", &[])?
            .get(0);
        anyhow::ensure!(
            has_tables,
            "目标数据库还没有建表：请先执行 equip-inspection main pg migrate，再重新恢复"
        );
        set_maintenance_flag(
            config,
            &format!(
                "正在把数据恢复到备份点 {backup_id}（{}），完成后自动恢复服务",
                short_time(&started_at)
            ),
        )?;
        stage = "等后台停手";
        wait_for_running_tasks(&mut before, LANES_SETTLE_LIMIT)?;
        stage = "恢复前自动备份";
        let safety = backup.create_backup(backup::TRIGGER_PRE_RESTORE, actor, false, &[])?;
        anyhow::ensure!(
            safety.ok,
            "恢复前自动备份失败，为免冲掉现状没有恢复：{}",
            safety.summary
        );
        log_fields(
            &ops,
            restore_id,
            &[("safety_backup_id", text(safety.backup_id.clone()))],
        )?;
        outcome.safety_backup_id = Some(safety.backup_id.clone());
        let safety_note = format!("恢复前自动备份为 {}", safety.backup_id);
        stage = "记录对账基准";
        let live = save_baseline(&ops, restore_id, live_imported_after(&mut before, &started_at)?)?;
        drop(before);
        stage = "恢复数据库";
        let stats = restore_database(
            &mut connect(migrator, backup.pg, "restore")?,
            &directory,
            &info,
            &migrations,
            &backup.pg.app_role,
            |_| {
                let _ = backup::heartbeat(&ops);
            },
            || {
                // 提交前先记「库已写回」：提交报错或进程死在提交途中，都按已写回处置（记下失败就不提交）
                log_fields(
                    &ops,
                    restore_id,
                    &[("db_written", rusqlite::types::Value::Integer(1))],
                )?;
                db_written = true;
                Ok(())
            },
        )?;
        stage = "核对该补回哪些";
        let mut reader = connect(&backup.pg.app, backup.pg, "restore-read")?;
        let expected: BTreeSet<String> = live
            .difference(&recorded_uuids_pg(&mut reader)?)
            .cloned()
            .collect();
        outcome.expected = expected.len();
        log_fields(
            &ops,
            restore_id,
            &[("expected_replay", int(expected.len()))],
        )?;
        stage = "恢复系统配置";
        let config_restored = restore_config(config, &directory)?;
        stage = "恢复照片等文件";
        let mut by_tree: HashMap<String, Vec<TreeEntry>> = HashMap::new();
        for entry in backup::read_tree_entries(&directory)? {
            by_tree.entry(entry.tree.clone()).or_default().push(entry);
        }
        let mut file_notes = Vec::new();
        for (tree, base, default_mode) in backup::file_trees(config) {
            let mode = manifest["trees"][tree]["restore"]
                .as_str()
                .unwrap_or(default_mode);
            let done = restore_tree(&ops, &location, &base, by_tree.get(tree).map(Vec::as_slice).unwrap_or(&[]), mode)?;
            let mut note = format!("{tree} 补回 {} 个、删除多余 {} 个", done.restored, done.removed);
            if !done.damaged.is_empty() {
                note += &format!("、备份盘上已损坏没有装回 {} 个", done.damaged.len());
            }
            file_notes.push(note);
            outcome.damaged_files.extend(done.damaged);
        }
        // 照片等文件连同补回的配置一起落盘，之后才许往下走到报成功
        crate::durable_fs::sync_filesystem(&config.data_dir).context("把恢复出来的文件落盘")?;
        stage = "写审计";
        backup.side.after_database_restored(
            actor,
            &format!(
                "恢复到备份点 {backup_id}（{}，落点 {}）；数据库 {} 张表 {} 行；{safety_note}",
                started_at.chars().take(19).collect::<String>(),
                location.display(),
                stats.tables,
                stats.rows
            ),
        )?;
        stage = "取回归档包";
        let pulled = crate::restore::pull_archive_mirror(config, &location)?;
        if pulled > 0 {
            file_notes.push(format!("本机没有的已导入归档包从备份目录取回 {pulled} 个"));
        }
        stage = "重放摆渡包";
        let counts = backup.side.replay_archived(since_epoch)?;
        let present = recorded_uuids_pg(&mut reader)?;
        let missing: Vec<String> = expected.difference(&present).cloned().collect();
        stage = "重新下发采集端配置";
        backup.side.publish_collector_config()?;
        let reconciliation = if missing.is_empty() {
            "全部已回到主库。".to_string()
        } else {
            format!(
                "{} 条没能补回（记录编号 {}{}），需人工处理。",
                missing.len(),
                missing
                    .iter()
                    .take(MISSING_SHOWN)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("、"),
                if missing.len() > MISSING_SHOWN {
                    " 等"
                } else {
                    ""
                }
            )
        };
        let summary = format!(
            "已恢复到备份点 {backup_id}（{}）。{safety_note}。数据库 {} 张表 {} 行，用时 {:.1} 秒{}。文件：{}。{}{}摆渡包重放：归档中晚于备份点的包 {} 个，按条：新导入 {}、已在库重复 {}、拒收 {}、拦截 {}；\
             对账：恢复前备份点之后入账的 {} 条记录，{reconciliation}备份点之后在主系统上直接做的改动（新建设备、作废标签、改模板、复核等）已回到备份点时的状态，请核对后重做。",
            short_time(&started_at),
            stats.tables,
            stats.rows,
            stats.elapsed.as_secs_f64(),
            if stats.migrated_after > 0 {
                format!("，写回后按本程序迁移了 {} 版表结构", stats.migrated_after)
            } else {
                String::new()
            },
            file_notes.join("；"),
            damaged_text(&outcome.damaged_files),
            if config_restored.is_empty() {
                String::new()
            } else {
                format!("补回系统配置：{}。", config_restored.join("、"))
            },
            counts.candidates,
            counts.imported,
            counts.duplicate,
            counts.rejected,
            counts.held,
            expected.len(),
        );
        log_fields(
            &ops,
            restore_id,
            &[
                ("state", text("ok")),
                ("finished_at", text(now_text())),
                ("replay_candidates", int(counts.candidates)),
                ("replay_imported", int(counts.imported)),
                ("replay_duplicate", int(counts.duplicate)),
                ("replay_rejected", int(counts.rejected)),
                ("replay_held", int(counts.held)),
                ("replay_missing", int(missing.len())),
                (
                    "detail",
                    text(
                        summary
                            .chars()
                            .take(LOG_DETAIL_MAX_CHARS)
                            .collect::<String>(),
                    ),
                ),
            ],
        )?;
        outcome.missing = missing;
        outcome.replay = counts;
        Ok(summary)
    })();
    match result {
        Ok(summary) => {
            // 整套恢复成功就是对早先「需人工处置」的处置：一并记为已解除
            ops.execute(
                "UPDATE restore_log SET released_by='系统', released_at=?, release_note=? WHERE state=? AND released_at IS NULL AND id<?",
                params![now_text(), format!("之后的第 {restore_id} 次恢复已完整成功"), backup::RESTORE_ATTENTION, restore_id],
            )?;
            backup.side.notify(
                NOTICE_RESTORED,
                &if outcome.damaged_files.is_empty() {
                    format!("数据已恢复到备份点 {backup_id}")
                } else {
                    format!("数据已恢复到备份点 {backup_id}，但有 {} 个照片等文件没能装回", outcome.damaged_files.len())
                },
                &summary,
                &format!("恢复:{restore_id}:{backup_id}"),
                None,
            );
            tracing::info!("[恢复] {summary}");
            outcome.ok = true;
            outcome.summary = summary;
        }
        Err(error) => {
            let damaged = damaged_text(&outcome.damaged_files); // 走到照片这一步才失败的，坏了哪些也要交代
            let (state, summary) = if db_written {
                (
                    backup::RESTORE_ATTENTION,
                    format!(
                        "恢复到备份点 {backup_id} 没有做完（{stage}失败）：{error:#}。主库已写回成备份点的数据，系统保持维护状态，需人工处置：\
                         排除原因后可重新恢复到同一备份点，或从「恢复前自动备份」恢复回恢复前的状态；处置完由管理员在备份页「解除维护」。{damaged}"
                    ),
                )
            } else {
                (
                    "failed",
                    format!(
                        "恢复到备份点 {backup_id} 失败（{stage}）：{error:#}。主库没有改动，服务照常"
                    ),
                )
            };
            log_fields(
                &ops,
                restore_id,
                &[
                    ("state", text(state)),
                    ("finished_at", text(now_text())),
                    (
                        "detail",
                        text(
                            summary
                                .chars()
                                .take(LOG_DETAIL_MAX_CHARS)
                                .collect::<String>(),
                        ),
                    ),
                ],
            )?;
            tracing::warn!("[恢复] {summary}");
            backup.side.notify(
                backup::NOTICE_BACKUP_FAILED,
                if db_written {
                    "数据恢复没有做完，需人工处置"
                } else {
                    "数据恢复失败"
                },
                &summary,
                &format!("恢复:{restore_id}:{backup_id}"),
                None,
            );
            outcome.summary = summary;
        }
    }
    forget_settled_baselines(&ops)?;
    sync_maintenance_flag(config, &ops)?;
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backup::pg::dump_database;
    use crate::pg::main_migrations;
    use crate::pg::testing::TestDb;

    /// 往库里写一批覆盖各种情况的数据：父子表、可空列、特殊字符（换行、制表、反斜杠、中文）、只追加表、指纹 schema。
    fn seed(client: &mut Client, label: &str) {
        let mut tx = client.transaction().unwrap();
        for index in 0..5 {
            let template: i64 = tx
                .query_one(
                    "INSERT INTO templates(name, current_version, created_at) VALUES ($1, NULL, '2026-12-13 08:00:00') RETURNING id",
                    &[&format!("{label}模板{index}")],
                )
                .unwrap()
                .get(0);
            tx.execute(
                "INSERT INTO template_items(template_id, name) VALUES ($1, $2)",
                &[&template, &"油位\t\"正常\"\n第二行\\末尾"],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO devices(code, division, template_id, qr_token, created_at) VALUES ($1, '冲压事业部', $2, $3, '2026-12-13 08:00:00')",
                &[&format!("{label}-D{index}"), &template, &format!("{label}-token-{index}")],
            )
            .unwrap();
        }
        tx.execute("INSERT INTO audit_log(ts, actor, action, detail) VALUES ('2026-12-13 08:00:00', '测试', '种数据', $1)", &[&label]).unwrap();
        tx.execute(
            "INSERT INTO fingerprints.photo_fingerprints(photo_name, kind, device_id, device_code, submission_id, submission_uuid, biz_date, shift_key, received_at, sha256, recorded_at)
             VALUES ($1, 'plate', 1, 'D0', 1, 'u1', '2026-12-13', 'day', '2026-12-13 08:00:00', 'abc', '2026-12-13 08:00:00')",
            &[&format!("{label}.jpg")],
        )
        .unwrap();
        tx.commit().unwrap();
    }

    /// 几张有代表性的表的全部内容（按主键排序，整行转文本），用来比对写回前后。
    fn snapshot(client: &mut Client) -> Vec<String> {
        let mut lines = Vec::new();
        for table in [
            "templates",
            "template_items",
            "devices",
            "audit_log",
            "fingerprints.photo_fingerprints",
        ] {
            for row in client
                .query(&format!("SELECT t::text FROM {table} t ORDER BY 1"), &[])
                .unwrap()
            {
                lines.push(format!("{table}: {}", row.get::<_, String>(0)));
            }
        }
        lines
    }

    fn dump(db: &TestDb, directory: &Path) -> DumpInfo {
        dump_database(&mut db.app_client(), directory, |_| {}).unwrap()
    }

    #[test]
    fn roundtrip_restores_everything_and_keeps_guards_and_grants() {
        let (Some(source), Some(target)) = (TestDb::create(), TestDb::create()) else {
            return;
        };
        seed(&mut source.app_client(), "源");
        seed(&mut target.app_client(), "目标里原有");
        let directory = tempfile::tempdir().unwrap();
        let info = dump(&source, directory.path());
        assert!(
            info.tables.iter().any(|t| t.schema == "fingerprints"),
            "指纹 schema 要一起备份"
        );
        assert!(
            !info.tables.iter().any(|t| t.name == "schema_migrations"),
            "迁移登记不备份，按程序重建"
        );
        assert!(crate::backup::pg::dump_row_problems(directory.path(), &info).is_empty());

        let mut steps = Vec::new();
        let stats = restore_database(
            &mut target.migrator_client(),
            directory.path(),
            &info,
            &main_migrations(),
            &target.app_role,
            |step| steps.push(step.to_string()),
            || Ok(()),
        )
        .unwrap();
        assert_eq!(stats.rows, info.total_rows());
        assert_eq!(stats.tables, info.tables.len());
        assert_eq!(
            snapshot(&mut target.app_client()),
            snapshot(&mut source.app_client()),
            "写回后与源库逐行一致（原有数据被替换）"
        );

        // 应用账号照常能写，新编号接在最大号之后
        let mut app = target.app_client();
        let max: i64 = app
            .query_one("SELECT max(id) FROM templates", &[])
            .unwrap()
            .get(0);
        let new: i64 = app
            .query_one("INSERT INTO templates(name, created_at) VALUES ('写回后新建', '2026-12-13') RETURNING id", &[])
            .unwrap()
            .get(0);
        assert!(new > max);
        // 只追加表的护栏还在：触发器挡改删，应用账号本来也没有改删权限
        assert!(
            app.execute("UPDATE audit_log SET detail = 'x'", &[])
                .is_err()
        );
        let mut migrator = target.migrator_client();
        assert!(
            migrator.execute("DELETE FROM audit_log", &[]).is_err(),
            "触发器在主人账号下也挡删除"
        );
        // 外键加回来了
        assert!(
            app.execute(
                "INSERT INTO template_items(template_id, name) VALUES (999999, 'x')",
                &[]
            )
            .is_err()
        );
        // 写回后的库能通过启动自检（表结构版本与校验和一致）
        crate::pg::verify_schema(&mut app, &main_migrations()).unwrap();
        // 装数时摘掉的索引、约束一个不少地回来了，定义与按迁移清单新建的库一字不差
        let structure = |client: &mut Client| -> Vec<String> {
            client
                .query(
                    "SELECT schemaname || ' ' || indexdef FROM pg_indexes WHERE schemaname IN ('public', 'fingerprints')
                     UNION ALL SELECT conrelid::regclass || ' ' || conname || ' ' || pg_get_constraintdef(oid) FROM pg_constraint
                      WHERE connamespace IN ('public'::regnamespace, 'fingerprints'::regnamespace) ORDER BY 1",
                    &[],
                )
                .unwrap()
                .iter()
                .map(|r| r.get(0))
                .collect()
        };
        let restored = structure(&mut app);
        assert!(restored.len() > 50);
        assert_eq!(restored, structure(&mut source.app_client()));
    }

    #[test]
    fn failed_restore_leaves_database_untouched() {
        let (Some(source), Some(target)) = (TestDb::create(), TestDb::create()) else {
            return;
        };
        seed(&mut source.app_client(), "源");
        seed(&mut target.app_client(), "目标");
        let before = snapshot(&mut target.app_client());
        let directory = tempfile::tempdir().unwrap();
        let info = dump(&source, directory.path());
        // 弄坏最后一张表的导出文件（截断）：前面的表已经装进去了，失败要整体回滚
        let last = info.tables.iter().rev().find(|t| t.rows > 0).unwrap();
        let path = file_path(directory.path(), &last.file);
        let bytes = std::fs::read(&path).unwrap();
        std::fs::write(&path, &bytes[..bytes.len() / 2]).unwrap();
        let error = restore_database(
            &mut target.migrator_client(),
            directory.path(),
            &info,
            &main_migrations(),
            &target.app_role,
            |_| {},
            || Ok(()),
        );
        assert!(error.is_err());
        assert_eq!(
            snapshot(&mut target.app_client()),
            before,
            "失败后库保持恢复前的样子"
        );
        crate::pg::verify_schema(&mut target.app_client(), &main_migrations()).unwrap();

        // 行数对不上（备份说明被改）同样整体回滚
        let info = dump(&source, directory.path());
        let mut wrong = info.clone();
        wrong.tables.iter_mut().find(|t| t.rows > 0).unwrap().rows += 1;
        assert!(
            restore_database(
                &mut target.migrator_client(),
                directory.path(),
                &wrong,
                &main_migrations(),
                &target.app_role,
                |_| {},
                || Ok(())
            )
            .is_err()
        );
        assert_eq!(snapshot(&mut target.app_client()), before);
    }

    #[test]
    fn application_account_cannot_restore() {
        let (Some(source), Some(target)) = (TestDb::create(), TestDb::create()) else {
            return;
        };
        seed(&mut source.app_client(), "源");
        seed(&mut target.app_client(), "目标");
        let before = snapshot(&mut target.app_client());
        let directory = tempfile::tempdir().unwrap();
        let info = dump(&source, directory.path());
        let error = restore_database(
            &mut target.app_client(),
            directory.path(),
            &info,
            &main_migrations(),
            &target.app_role,
            |_| {},
            || Ok(()),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("迁移账号"), "{error:#}");
        assert_eq!(snapshot(&mut target.app_client()), before);
    }

    #[test]
    fn older_backup_is_migrated_forward_and_newer_backup_is_refused() {
        let (Some(source), Some(target)) = (TestDb::create(), TestDb::create()) else {
            return;
        };
        seed(&mut source.app_client(), "源");
        let directory = tempfile::tempdir().unwrap();
        let info = dump(&source, directory.path());
        // 程序比备份新一版：写回到第 1 版再迁到第 2 版
        let mut newer = main_migrations();
        let next = newer.iter().map(|m| m.version).max().unwrap() + 1;
        newer.push(PgMigration {
            version: next,
            name: "测试：班组加备注",
            sql: "ALTER TABLE teams ADD COLUMN note TEXT NOT NULL DEFAULT '';",
        });
        let stats = restore_database(
            &mut target.migrator_client(),
            directory.path(),
            &info,
            &newer,
            &target.app_role,
            |_| {},
            || Ok(()),
        )
        .unwrap();
        assert_eq!(stats.migrated_after, 1);
        let mut app = target.app_client();
        crate::pg::verify_schema(&mut app, &newer).unwrap();
        app.execute("INSERT INTO teams(name, division, created_by, created_at, note) VALUES ('甲班', '冲压', 't', 't', '备注')", &[]).unwrap();

        // 反过来：备份来自更新的程序，本程序没有那一版 → 不动库直接拒绝
        let directory = tempfile::tempdir().unwrap();
        let newer_info = dump(&target, directory.path());
        let before = snapshot(&mut source.app_client());
        let error = restore_database(
            &mut source.migrator_client(),
            directory.path(),
            &newer_info,
            &main_migrations(),
            &source.app_role,
            |_| {},
            || Ok(()),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("更新的程序"), "{error:#}");
        assert_eq!(snapshot(&mut source.app_client()), before);
    }

    /// 规模计时（交付记录用，平时不跑）：300 台设备 × 1 年 × 每天 3 个班次 ≈ 32.9 万次提交、每次 11 项 ≈ 361 万条逐项结果。
    /// `cargo test -p ei-main --release scale_timing -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn scale_timing() {
        let (Some(source), Some(target)) = (TestDb::create(), TestDb::create()) else {
            return;
        };
        let started = Instant::now();
        source
            .migrator_client()
            .batch_execute(
                "INSERT INTO templates(name, created_at) VALUES ('规模模板', 't');
                 INSERT INTO devices(code, division, template_id, qr_token, created_at)
                   SELECT 'D' || g, '冲压事业部', 1, 'token-' || g, 't' FROM generate_series(1, 300) g;
                 INSERT INTO submissions(submission_uuid, device_id, biz_date, shift_key, version, record_state, signer, received_at, timing,
                                         imported_at, source, division)
                   SELECT md5(d::text || '-' || day::text || '-' || shift), d, (DATE '2026-01-01' + day)::text, 's' || shift, 1, 'current',
                          '张三', '2026-01-01T08:00:00+08:00', 'on_time', '2026-01-01T08:00:00+08:00', '采集端', '冲压事业部'
                     FROM generate_series(1, 300) d, generate_series(0, 364) day, generate_series(1, 3) shift;
                 INSERT INTO submission_items(submission_id, item_id, item_name, status, value, note)
                   SELECT s.id, i, '点检项' || i, '正常', '', '' FROM submissions s, generate_series(1, 11) i;
                 ANALYZE;",
            )
            .unwrap();
        let generated = started.elapsed();
        let directory = tempfile::tempdir().unwrap();
        let started = Instant::now();
        let info = dump(&source, directory.path());
        let dumped = started.elapsed();
        let bytes: u64 = info
            .tables
            .iter()
            .map(|t| {
                std::fs::metadata(file_path(directory.path(), &t.file))
                    .unwrap()
                    .len()
            })
            .sum();
        let started = Instant::now();
        let stats = restore_database(
            &mut target.migrator_client(),
            directory.path(),
            &info,
            &main_migrations(),
            &target.app_role,
            |_| {},
            || Ok(()),
        )
        .unwrap();
        let restored = started.elapsed();
        eprintln!(
            "规模计时：{} 行（造数 {:.1} 秒）；导出 {:.1} 秒、压缩后 {:.1} MB；整库写回 {:.1} 秒（{} 张表 {} 行）",
            info.total_rows(),
            generated.as_secs_f64(),
            dumped.as_secs_f64(),
            bytes as f64 / 1048576.0,
            restored.as_secs_f64(),
            stats.tables,
            stats.rows
        );
    }

    #[test]
    fn dump_is_one_consistent_snapshot_while_others_write() {
        let Some(source) = TestDb::create() else {
            return;
        };
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        // 并发写：每个事务插一个模板和它的一个点检项；一致的快照里两张表的行数必须相等
        let writers: Vec<_> = (0..4)
            .map(|worker| {
                let stop = stop.clone();
                let mut client = source.app_client();
                std::thread::spawn(move || {
                    let mut index = 0;
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        let mut tx = client.transaction().unwrap();
                        let id: i64 = tx
                            .query_one("INSERT INTO templates(name, created_at) VALUES ($1, 't') RETURNING id", &[&format!("w{worker}-{index}")])
                            .unwrap()
                            .get(0);
                        tx.execute("INSERT INTO template_items(template_id, name) VALUES ($1, 'x')", &[&id]).unwrap();
                        tx.commit().unwrap();
                        index += 1;
                    }
                    index
                })
            })
            .collect();
        std::thread::sleep(Duration::from_millis(200));
        let directory = tempfile::tempdir().unwrap();
        let mut dumps = Vec::new();
        for _ in 0..3 {
            dumps.push(dump(&source, directory.path()));
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let written: i32 = writers.into_iter().map(|w| w.join().unwrap()).sum();
        assert!(written > 0);
        for info in dumps {
            let rows = |name: &str| info.tables.iter().find(|t| t.name == name).unwrap().rows;
            assert_eq!(
                rows("templates"),
                rows("template_items"),
                "同一快照里父子表行数一致"
            );
        }
    }
}

/// 备份与恢复整套流程（备份点生成、签名、清单、恢复、#25 问题①的维护态）的用例。
#[cfg(test)]
mod flow_tests {
    use super::*;
    use crate::backup::MANIFEST_FILE;
    use crate::backup::pg::{MainSide, PgBackup, SIGNATURE_FILE, key_location};
    use crate::pg::testing::TestDb;
    use crate::pg::{PgConfig, SessionSettings};
    use std::cell::RefCell;

    /// 记录调用的后台侧假实现；可让某一步失败。
    #[derive(Default)]
    struct FakeSide {
        calls: RefCell<Vec<String>>,
        fail_replay: bool,
    }

    impl MainSide for FakeSide {
        fn notify(
            &self,
            kind: &str,
            title: &str,
            _detail: &str,
            _dedupe_key: &str,
            _handled_note: Option<&str>,
        ) {
            self.calls.borrow_mut().push(format!("通知:{kind}:{title}"));
        }
        fn after_database_restored(&self, _actor: &str, _audit_detail: &str) -> anyhow::Result<()> {
            self.calls.borrow_mut().push("写回后".into());
            Ok(())
        }
        fn replay_archived(&self, _since_epoch: f64) -> anyhow::Result<ReplayCounts> {
            self.calls.borrow_mut().push("重放".into());
            anyhow::ensure!(!self.fail_replay, "模拟：导入车道出错");
            Ok(ReplayCounts::default())
        }
        fn enqueue_replay(&self, _since_epoch: f64, _actor: &str) -> anyhow::Result<usize> {
            self.calls.borrow_mut().push("登记重放".into());
            Ok(0)
        }
        fn publish_collector_config(&self) -> anyhow::Result<()> {
            self.calls.borrow_mut().push("下发配置".into());
            Ok(())
        }
    }

    struct Env {
        db: TestDb,
        config: MainConfig,
        pg: PgConfig,
        _dir: tempfile::TempDir,
    }

    fn session(name: &str) -> SessionSettings {
        SessionSettings {
            application_name: name.into(),
            lock_timeout: Duration::from_secs(30),
            idle_in_transaction: Duration::from_secs(60),
            statement_timeout: None,
        }
    }

    fn env() -> Option<Env> {
        let db = TestDb::create()?;
        let dir = tempfile::tempdir().unwrap();
        let config = MainConfig {
            data_dir: dir.path().join("main"),
            ferry_inbox: dir.path().join("bus/inbox"),
            config_outbox: dir.path().join("bus/config-outbox"),
            passphrase: "p".into(),
            bind: "127.0.0.1:0".into(),
            gateway_secret: "g".into(),
            collector_public_url: "http://c".into(),
            logout_url: "#".into(),
        };
        std::fs::create_dir_all(config.data_dir.join("photos/originals")).unwrap();
        let pg = PgConfig {
            app: db.app.clone(),
            migrator: Some(db.migrator.clone()),
            app_role: db.app_role.clone(),
            web_pool_size: 2,
            background_pool_size: 2,
            web: session("web"),
            background: session("background"),
        };
        Some(Env {
            db,
            config,
            pg,
            _dir: dir,
        })
    }

    impl Env {
        fn backup<'a>(&'a self, side: &'a FakeSide) -> PgBackup<'a> {
            PgBackup {
                config: &self.config,
                pg: &self.pg,
                side,
            }
        }
        fn templates(&self) -> Vec<String> {
            self.db
                .app_client()
                .query("SELECT name FROM templates ORDER BY id", &[])
                .unwrap()
                .iter()
                .map(|r| r.get(0))
                .collect()
        }
        fn add_template(&self, name: &str) {
            self.db
                .app_client()
                .execute(
                    "INSERT INTO templates(name, created_at) VALUES ($1, 't')",
                    &[&name],
                )
                .unwrap();
        }
        fn photo(&self, name: &str) -> PathBuf {
            self.config.data_dir.join("photos").join(name)
        }
        fn restore_row(&self, restore_id: i64) -> (String, i64) {
            backup::open_ops(&self.config)
                .unwrap()
                .query_row(
                    "SELECT state, db_written FROM restore_log WHERE id=?",
                    [restore_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap()
        }
        fn last_restore_id(&self) -> i64 {
            backup::open_ops(&self.config)
                .unwrap()
                .query_row("SELECT MAX(id) FROM restore_log", [], |r| r.get(0))
                .unwrap()
        }
    }

    #[test]
    fn backup_then_restore_brings_database_and_files_back() {
        let Some(env) = env() else { return };
        let side = FakeSide::default();
        env.add_template("备份前");
        std::fs::write(env.photo("a.jpg"), b"photo-a").unwrap();
        let made = env
            .backup(&side)
            .create_backup(backup::TRIGGER_MANUAL, "管理员", false, &[])
            .unwrap();
        assert!(made.ok, "{}", made.summary);
        let location = backup::default_backup_dir(&env.config);
        let directory = backup::snapshot_dir(&location, &made.backup_id);
        assert!(directory.join(SIGNATURE_FILE).is_file());
        assert!(
            key_location(&env.config).path.is_file(),
            "首次备份生成签名密钥"
        );
        assert!(
            env.backup(&side)
                .verify_backup(&made.backup_id, true)
                .unwrap()
                .is_empty()
        );

        // 备份之后：库里多了数据、照片少了一张又多了一张
        env.add_template("备份后");
        std::fs::remove_file(env.photo("a.jpg")).unwrap();
        std::fs::write(env.photo("b.jpg"), b"photo-b").unwrap();
        let outcome = restore_backup(&env.backup(&side), &made.backup_id, "管理员", None).unwrap();
        assert!(outcome.ok, "{}", outcome.summary);
        assert_eq!(env.templates(), vec!["备份前".to_string()]);
        assert_eq!(std::fs::read(env.photo("a.jpg")).unwrap(), b"photo-a");
        assert!(!env.photo("b.jpg").exists());
        assert!(
            maintenance_message(&env.config).is_none(),
            "成功后撤维护标记"
        );
        assert!(outcome.safety_backup_id.is_some());
        assert_eq!(env.restore_row(env.last_restore_id()), ("ok".into(), 1));
        let calls = side.calls.borrow().join("|");
        assert!(calls.contains("写回后|重放|下发配置"), "{calls}");
        // 恢复前自动备份同样可以恢复回去
        let back = restore_backup(
            &env.backup(&side),
            outcome.safety_backup_id.as_deref().unwrap(),
            "管理员",
            None,
        )
        .unwrap();
        assert!(back.ok, "{}", back.summary);
        assert_eq!(
            env.templates(),
            vec!["备份前".to_string(), "备份后".to_string()]
        );
    }

    #[test]
    fn tampered_or_unsigned_backup_is_refused_and_database_untouched() {
        let Some(env) = env() else { return };
        let side = FakeSide::default();
        env.add_template("原有");
        let made = env
            .backup(&side)
            .create_backup(backup::TRIGGER_MANUAL, "管理员", false, &[])
            .unwrap();
        assert!(made.ok, "{}", made.summary);
        env.add_template("之后");
        let directory =
            backup::snapshot_dir(&backup::default_backup_dir(&env.config), &made.backup_id);
        // 改说明（哪怕只改一个字）→ 签名不过
        let manifest = std::fs::read_to_string(directory.join(MANIFEST_FILE)).unwrap();
        std::fs::write(
            directory.join(MANIFEST_FILE),
            manifest.replace("管理员", "管理圆"),
        )
        .unwrap();
        let problems = env
            .backup(&side)
            .verify_backup(&made.backup_id, false)
            .unwrap();
        assert!(problems.iter().any(|p| p.contains("签名")), "{problems:?}");
        let outcome = restore_backup(&env.backup(&side), &made.backup_id, "管理员", None).unwrap();
        assert!(!outcome.ok);
        assert!(
            outcome.summary.contains("主库没有改动"),
            "{}",
            outcome.summary
        );
        assert_eq!(
            env.templates(),
            vec!["原有".to_string(), "之后".to_string()]
        );
        assert!(maintenance_message(&env.config).is_none());
        assert_eq!(env.restore_row(env.last_restore_id()), ("failed".into(), 0));

        // 改回说明但删掉签名：清单外发现的这种备份点不登记
        std::fs::write(directory.join(MANIFEST_FILE), manifest).unwrap();
        std::fs::remove_file(directory.join(SIGNATURE_FILE)).unwrap();
        let ops = backup::open_ops(&env.config).unwrap();
        ops.execute("DELETE FROM backup_runs WHERE id=?", [&made.backup_id])
            .unwrap();
        assert_eq!(env.backup(&side).sync_catalog(None).unwrap(), 0);
        // 签名补回来就登记（换机后挂上原备份存储、带上原密钥的情况）
        crate::backup::pg::sign_manifest(
            &directory,
            &crate::backup::pg::load_signing_key(&key_location(&env.config)).unwrap(),
        )
        .unwrap();
        assert_eq!(env.backup(&side).sync_catalog(None).unwrap(), 1);
        // 换了密钥：验签不过，不可恢复
        std::fs::remove_file(key_location(&env.config).path).unwrap();
        crate::backup::pg::load_or_create_key(&key_location(&env.config)).unwrap();
        let outcome = restore_backup(&env.backup(&side), &made.backup_id, "管理员", None).unwrap();
        assert!(
            !outcome.ok && outcome.summary.contains("密钥"),
            "{}",
            outcome.summary
        );
        assert_eq!(
            env.templates(),
            vec!["原有".to_string(), "之后".to_string()]
        );
    }

    #[test]
    fn failure_after_database_written_keeps_maintenance_until_released() {
        let Some(env) = env() else { return };
        let side = FakeSide {
            fail_replay: true,
            ..Default::default()
        };
        env.add_template("备份前");
        let made = env
            .backup(&side)
            .create_backup(backup::TRIGGER_MANUAL, "管理员", false, &[])
            .unwrap();
        env.add_template("备份后");
        let outcome = restore_backup(&env.backup(&side), &made.backup_id, "管理员", None).unwrap();
        assert!(!outcome.ok);
        assert!(
            outcome.summary.contains("需人工处置"),
            "{}",
            outcome.summary
        );
        assert_eq!(env.templates(), vec!["备份前".to_string()], "库已写回");
        let restore_id = env.last_restore_id();
        assert_eq!(
            env.restore_row(restore_id),
            (backup::RESTORE_ATTENTION.into(), 1)
        );
        let message = maintenance_message(&env.config).expect("库写回后失败：维护态保持");
        assert!(message.contains("需人工处置"), "{message}");
        // 备份进程重启也不撤
        env.backup(&side).recover_interrupted().unwrap();
        assert!(maintenance_message(&env.config).is_some());
        // 不写处置说明不受理；写了才解除
        assert!(
            release_maintenance(&env.config, restore_id, "管理员", " ")
                .unwrap()
                .is_err()
        );
        assert!(
            release_maintenance(
                &env.config,
                restore_id,
                "管理员",
                "已核对照片目录并手工重放"
            )
            .unwrap()
            .is_ok()
        );
        assert!(maintenance_message(&env.config).is_none());
        assert!(
            release_maintenance(&env.config, restore_id, "管理员", "再点一次")
                .unwrap()
                .is_err()
        );
    }

    #[test]
    fn commit_failure_is_treated_as_database_written() {
        // 评审裁定：提交这一步出错（连接在提交时断开，服务端可能已落地）一律按已写回处置，不报「主库没有改动」
        let Some(env) = env() else { return };
        let side = FakeSide::default();
        env.add_template("备份前");
        let made = env
            .backup(&side)
            .create_backup(backup::TRIGGER_MANUAL, "管理员", false, &[])
            .unwrap();
        env.add_template("备份后");
        let mut killer = env.db.migrator_client();
        BEFORE_COMMIT_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |pid: i32| {
                killer
                    .execute("SELECT pg_terminate_backend($1)", &[&pid])
                    .unwrap();
            }))
        });
        let outcome = restore_backup(&env.backup(&side), &made.backup_id, "管理员", None).unwrap();
        assert!(!outcome.ok);
        assert!(outcome.summary.contains("需人工处置"), "{}", outcome.summary);
        assert!(!outcome.summary.contains("主库没有改动"), "{}", outcome.summary);
        let restore_id = env.last_restore_id();
        assert_eq!(
            env.restore_row(restore_id),
            (backup::RESTORE_ATTENTION.into(), 1)
        );
        assert!(
            maintenance_message(&env.config).is_some(),
            "提交结果不明：维护态保持"
        );
        // 备份进程重启同口径：记过「库已写回」的中断恢复也是需人工处置
        env.backup(&side).recover_interrupted().unwrap();
        assert!(maintenance_message(&env.config).is_some());
    }

    #[test]
    fn successful_restore_also_closes_earlier_attention() {
        let Some(env) = env() else { return };
        let made = env
            .backup(&FakeSide::default())
            .create_backup(backup::TRIGGER_MANUAL, "管理员", false, &[])
            .unwrap();
        let failing = FakeSide {
            fail_replay: true,
            ..Default::default()
        };
        assert!(
            !restore_backup(&env.backup(&failing), &made.backup_id, "管理员", None)
                .unwrap()
                .ok
        );
        assert!(maintenance_message(&env.config).is_some());
        let again = restore_backup(
            &env.backup(&FakeSide::default()),
            &made.backup_id,
            "管理员",
            None,
        )
        .unwrap();
        assert!(again.ok, "{}", again.summary);
        assert!(maintenance_message(&env.config).is_none());
        assert!(
            pending_attention(&backup::open_ops(&env.config).unwrap())
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn interrupted_restore_is_judged_by_whether_database_was_written() {
        let Some(env) = env() else { return };
        let side = FakeSide::default();
        let ops = backup::open_ops(&env.config).unwrap();
        ops.execute("INSERT INTO restore_log(backup_id, requested_by, started_at, state, db_written) VALUES ('b1','管理员','t','running',0)", []).unwrap();
        set_maintenance_flag(&env.config, "正在恢复").unwrap();
        env.backup(&side).recover_interrupted().unwrap();
        assert_eq!(env.restore_row(1).0, "failed");
        assert!(
            maintenance_message(&env.config).is_none(),
            "库还没写回就中断：撤标记"
        );

        ops.execute("INSERT INTO restore_log(backup_id, requested_by, started_at, state, db_written) VALUES ('b2','管理员','t','running',1)", []).unwrap();
        set_maintenance_flag(&env.config, "正在恢复").unwrap();
        env.backup(&side).recover_interrupted().unwrap();
        assert_eq!(env.restore_row(2).0, backup::RESTORE_ATTENTION);
        assert!(
            maintenance_message(&env.config)
                .unwrap()
                .contains("需人工处置")
        );
    }

    /// 恢复动手之前等后台做完手上那一件：任务一做完就往下走；等不到也有上限，不会一直卡着；执行者已经没了的（租约到期）不等。
    #[test]
    fn waits_for_running_task_but_not_forever() {
        let Some(env) = env() else { return };
        let mut client = env.db.app_client();
        let wait = |limit: u64| {
            let started = Instant::now();
            wait_for_running_tasks(&mut env.db.app_client(), Duration::from_secs(limit)).unwrap();
            started.elapsed()
        };
        client
            .execute(
                "INSERT INTO task_queue(kind, priority, subject, payload_json, state, enqueued_at, available_at, claimed_by, lease_until)
                 VALUES ('import_package', 1, 's', '{}', 'running', ei_utc_text(now()), ei_utc_text(now()), 'w', ei_utc_text(now() + interval '5 minutes'))",
                &[],
            )
            .unwrap();
        assert!(wait(1) >= Duration::from_secs(1), "还在做：等到上限为止");
        let finishing = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(700));
            client.execute("UPDATE task_queue SET state='done'", &[]).unwrap();
            client
        });
        assert!((Duration::from_millis(500)..Duration::from_secs(20)).contains(&wait(30)), "做完就往下走");
        let mut client = finishing.join().unwrap();
        client.execute("UPDATE task_queue SET state='running', lease_until=ei_utc_text(now() - interval '1 second')", &[]).unwrap();
        assert!(wait(30) < Duration::from_secs(5), "租约到期的不等");
    }

    #[test]
    fn restore_without_migration_account_stops_before_touching_anything() {
        let Some(mut env) = env() else { return };
        let side = FakeSide::default();
        env.add_template("原有");
        let made = env
            .backup(&side)
            .create_backup(backup::TRIGGER_MANUAL, "管理员", false, &[])
            .unwrap();
        env.add_template("之后");
        env.pg.migrator = None;
        let outcome = restore_backup(&env.backup(&side), &made.backup_id, "管理员", None).unwrap();
        assert!(
            !outcome.ok && outcome.summary.contains("MAIN_PG_MIGRATE_URL"),
            "{}",
            outcome.summary
        );
        assert!(outcome.safety_backup_id.is_none(), "连恢复前备份都不做");
        assert_eq!(
            env.templates(),
            vec!["原有".to_string(), "之后".to_string()]
        );
        assert!(maintenance_message(&env.config).is_none());
    }
}
