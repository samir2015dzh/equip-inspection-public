//! 数据恢复与恢复后摆渡包重放（主系统，内网）——#19 二期，对 #7 第 4、5、7 条。
//!
//! 在双端架构里的位置：
//!   管理员在「备份与恢复」页选一个备份点、二次确认 → 网页登记恢复请求（备份操作库）→ 备份车道独立进程执行 `restore_backup`：
//!   校验备份点 → 记下对账基准 → 立「恢复中」维护标记（网页除健康检查与备份页外一律显示「正在恢复数据」；主系统后台进程
//!   的导入/照片/定时各线程看到标记就暂停，恢复途中没有人写入）→ 恢复前自动再备份一份当前状态（防误恢复把现状冲掉）→
//!   主库与照片指纹库原地写回备份点 → 照片换回备份点 → 主库补审计 → 重放「已导入归档」里晚于备份点的摆渡包，
//!   补回备份点之后从外网导入的数据 → 重新下发采集端配置 → 解除维护标记。全程（谁、何时、恢复到哪个备份点、
//!   重放对账）记进恢复留痕（备份操作库，独立于主库，不会被恢复冲掉）。
//!   命令行在新机器/干净环境上恢复也走同一个函数（equip-inspection main backup restore，见 ei-app）。
//!
//! 并发设计（#16 口径在 Rust 侧的落法，不照搬 Python 单线程串行）：恢复在备份进程里执行；主系统后台进程的各车道
//! 线程每轮先看维护标记，有标记就整轮跳过（不取任务、不收件），所以恢复期间导入车道只有恢复本身在用（重放直接在本进程里
//! 处理导入车道到空）。网页进程每个请求先看标记。库文件用 SQLite 在线备份接口原地写回：文件不换，各进程已打开的连接照常可用。
//!
//! 重放（#7 第 7 条）：
//!   - 已导入的摆渡包移入数据目录下 ferry-archive/（独立于主库、不在备份范围内），归档时刻记在文件修改时间上
//!     （ferry_import 归档时设置），保留 7–14 天（备份设置页可配，默认 14 天）；
//!   - 恢复到备份点 T 后，把归档里归档时刻不早于 T 的包按原样重新走一遍导入。一个包可装多条记录，主库按每条记录的
//!     submission_uuid 逐条去重（#8 第 3 条强幂等），已在库的只记「重复」，不会重复入账；
//!   - 对账按「条」计：恢复前先从当前主库记下「T 之后入账、备份点里还没有」的记录编号，重放后逐条核对是否都已回到主库，
//!     补不回的（超出归档保留期等原因）列进恢复留痕与通知，需要人工处理；
//!   - 备份点之后在主系统上直接做的操作（新建设备、作废标签、改模板、复核结论等）不在摆渡包里，恢复后会回到备份点时的
//!     状态，需人工重做——恢复确认页上写明。
//! 恢复方式：照片恢复成与备份点完全一致（mirror）；照片签名链接密钥只在本机没有时才从备份补回（同机恢复保留现有密钥，
//! 已发出的照片链接照常可用）。

use crate::MainConfig;
use crate::backup::{self, BackupOutcome, TreeEntry};
use crate::store::{audit, now_text, open_main};
use rusqlite::{Connection, params};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

/// 恢复中的维护标记文件（数据目录下）：存在时网页一律显示「正在恢复数据」，后台各车道暂停。
pub const MAINTENANCE_FLAG_FILE: &str = "RESTORE_IN_PROGRESS";
/// 数据恢复通知类型。
pub const NOTICE_RESTORED: &str = "数据恢复";
/// 已导入摆渡包归档目录（数据目录下）。
pub const ARCHIVE_DIR: &str = "ferry-archive";
/// 重放暂存目录（数据目录下）：重放时把归档包复制到这里再登记导入任务，导入后照常归档。
pub const REPLAY_DIR: &str = "ferry-replay";
/// 照片原图归档区子目录：恢复后同样设为只读（#2）。
const ORIGINALS_SUBDIR: &str = "originals";
/// 恢复留痕说明的长度上限（页面一格显示得下，防异常长的错误把留痕撑爆）。
const LOG_DETAIL_MAX_CHARS: usize = 4000;
/// 对账说明里最多列出的补不回记录编号个数（其余写「等」，完整清单在恢复留痕的 missing 字段里不另存——个数已记）。
const MISSING_SHOWN: usize = 20;

// ---------------------------------------------------------------------------------------------
// 维护状态
// ---------------------------------------------------------------------------------------------

fn maintenance_flag_file(config: &MainConfig) -> PathBuf {
    config.data_dir.join(MAINTENANCE_FLAG_FILE)
}

/// 立维护标记（文字给页面显示）。
pub fn set_maintenance_flag(config: &MainConfig, text: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(&config.data_dir)?;
    std::fs::write(maintenance_flag_file(config), text)
}

/// 解除维护标记。
pub fn clear_maintenance_flag(config: &MainConfig) {
    let _ = std::fs::remove_file(maintenance_flag_file(config));
}

/// 正在恢复时返回说明文字，否则 None。网页每个请求、后台每一轮都会看一下，所以只读一个小文件。
pub fn maintenance_message(config: &MainConfig) -> Option<String> {
    std::fs::read_to_string(maintenance_flag_file(config)).ok().map(|t| if t.is_empty() { "正在恢复数据".into() } else { t })
}

// ---------------------------------------------------------------------------------------------
// 已导入归档
// ---------------------------------------------------------------------------------------------

/// 归档目录里的包：[(文件名, 归档时刻 Unix 秒)]，按归档时刻排序；since_epoch 给了只要不早于它的。
pub fn archived_packages(config: &MainConfig, since_epoch: Option<f64>) -> Vec<(String, f64)> {
    let Ok(entries) = std::fs::read_dir(config.data_dir.join(ARCHIVE_DIR)) else { return Vec::new() };
    let mut found: Vec<(String, f64)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            if !name.ends_with(ei_core::ferry_package::PACKAGE_SUFFIX) {
                return None;
            }
            let archived = entry.metadata().ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs_f64();
            since_epoch.is_none_or(|since| archived >= since).then_some((name, archived))
        })
        .collect();
    found.sort_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)));
    found
}

/// 删除超过保留天数的已导入归档包（#7 第 7 条：保留 7–14 天、可配置），返回删除个数。由备份进程每轮调用。
pub fn purge_expired_archives(config: &MainConfig, keep_days: i64) -> anyhow::Result<usize> {
    let cutoff = backup::epoch_now() - keep_days as f64 * 86400.0;
    let mut removed = 0;
    for (name, archived) in archived_packages(config, None) {
        if archived < cutoff {
            match std::fs::remove_file(config.data_dir.join(ARCHIVE_DIR).join(&name)) {
                Ok(()) => removed += 1,
                Err(error) => tracing::warn!("[备份] 删除过期归档包 {name} 失败：{error}"),
            }
        }
    }
    if removed > 0 {
        tracing::info!("[备份] 删除超过 {keep_days} 天的已导入归档包 {removed} 个");
    }
    Ok(removed)
}

/// 归档最早能补回到什么时候（页面提醒「恢复太早的备份点，中间有一段补不回来」用）：最早归档时刻（Unix 秒）。
pub fn archive_coverage(config: &MainConfig) -> Option<f64> {
    archived_packages(config, None).first().map(|p| p.1)
}

/// 库里已入账的全部记录编号（点检提交与免检申报，按 submission_uuid）。
fn recorded_uuids(connection: &Connection) -> rusqlite::Result<BTreeSet<String>> {
    let mut uuids = BTreeSet::new();
    for sql in ["SELECT submission_uuid FROM submissions", "SELECT submission_uuid FROM shift_exceptions WHERE submission_uuid IS NOT NULL"] {
        let mut statement = connection.prepare(sql)?;
        for uuid in statement.query_map([], |r| r.get::<_, String>(0))? {
            uuids.insert(uuid?);
        }
    }
    Ok(uuids)
}

/// 对账基准：当前主库里在备份点之后经摆渡入账、而备份点里还没有的记录编号。入账时刻只按文本比较，与备份点同一刻
/// 入账的记录可能已在备份里，所以再减去备份点主库里已有的记录，得到的就是恢复后真正要靠重放补回的。
fn imported_after(config: &MainConfig, started_at: &str, snapshot_main: &Path) -> anyhow::Result<BTreeSet<String>> {
    if !config.data_dir.join("main.db").is_file() {
        return Ok(BTreeSet::new());
    }
    let live: BTreeSet<String> = {
        let connection = open_main(config)?;
        let mut statement = connection.prepare("SELECT DISTINCT submission_uuid FROM ferry_records WHERE result='入账' AND created_at>=? AND submission_uuid IS NOT NULL")?;
        statement.query_map([started_at], |r| r.get::<_, String>(0))?.collect::<Result<_, _>>()?
    };
    let snapshot = Connection::open_with_flags(snapshot_main, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let present = recorded_uuids(&snapshot)?;
    Ok(live.difference(&present).cloned().collect())
}

// ---------------------------------------------------------------------------------------------
// 恢复各部分
// ---------------------------------------------------------------------------------------------

/// 把快照库原地写回运行中的库（SQLite 在线备份接口：文件不换，已打开的连接照常可用；遇锁自动等待重试），写回后恢复 WAL。
fn restore_database(source: &Path, target: &Path) -> anyhow::Result<()> {
    let mut connection = ei_core::db::open(target)?;
    connection.restore(rusqlite::MAIN_DB, source, None::<fn(rusqlite::backup::Progress)>)?;
    let _: String = connection.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))?;
    Ok(())
}

/// 把一个文件目录恢复成备份点的样子，返回 (补回/替换的文件数, 删除的多余文件数)。
/// 已在原位且内容一致（大小 + SHA-256，有哈希缓存）的文件不动；不一致或缺的从备份目录内容区复制回来。
/// mode 为 mirror 时删掉备份点里没有的文件；add_only 只补不删。
fn restore_tree(ops: &Connection, location: &Path, base: &Path, entries: &[TreeEntry], mode: &str) -> anyhow::Result<(usize, usize)> {
    let mut wanted = std::collections::HashSet::new();
    let (mut restored, mut removed) = (0, 0);
    for entry in entries {
        let target = entry.path.split('/').fold(base.to_path_buf(), |p, part| p.join(part));
        wanted.insert(entry.path.clone());
        if std::fs::metadata(&target).is_ok_and(|m| m.is_file() && m.len() == entry.size)
            && backup::cached_sha256(ops, &target).ok().map(|(sha, _)| sha) == Some(entry.sha256.clone())
        {
            continue;
        }
        std::fs::create_dir_all(target.parent().expect("目标有上级目录"))?;
        let temporary = target.with_extension(format!("{}.restore", std::process::id()));
        std::fs::copy(backup::object_path(location, &entry.sha256), &temporary)?;
        backup::remove_path(&target)?; // 原图是只读文件：先去掉只读再删，Windows 上才替换得了
        std::fs::rename(&temporary, &target)?;
        if entry.path.split('/').next() == Some(ORIGINALS_SUBDIR) {
            let mut permissions = std::fs::metadata(&target)?.permissions();
            permissions.set_readonly(true); // 原图恢复后照样只读（#2）
            std::fs::set_permissions(&target, permissions)?;
        }
        restored += 1;
    }
    if mode == backup::RESTORE_MIRROR {
        for (relative, full) in backup::walk_files(base) {
            if !wanted.contains(&relative) {
                backup::remove_path(&full)?;
                removed += 1;
            }
        }
    }
    Ok((restored, removed))
}

/// 系统配置：本机没有时才补回（同机恢复保留现有照片签名链接密钥）。返回补回的项。
fn restore_config(config: &MainConfig, directory: &Path) -> Vec<&'static str> {
    let mut restored = Vec::new();
    for (name, role, target) in backup::config_sources(config) {
        let source = directory.join(backup::CONFIG_DIR).join(name);
        if source.is_file() && !target.is_file() && std::fs::copy(&source, &target).is_ok() {
            restored.push(role);
        }
    }
    restored
}

/// 重放计数（按条；包只计候选个数）。
#[derive(Debug, Clone, Default)]
pub struct ReplayCounts {
    /// 候选包个数
    pub candidates: usize,
    /// 新导入（入账）
    pub imported: usize,
    /// 已在库重复
    pub duplicate: usize,
    /// 拒收
    pub rejected: usize,
    /// 进拦截区
    pub held: usize,
}

/// 重放归档时刻不早于 since_epoch 的已导入包：复制进重放暂存目录、登记导入任务，在本进程里把导入车道处理到空。
/// 主库按记录编号逐条去重，已在库的只记「重复」（#8 第 3 条）。整包读不开被拒的，一个包记 1 条拒收。
pub fn replay_archived_packages(config: &MainConfig, since_epoch: f64) -> anyhow::Result<ReplayCounts> {
    let mut connection = open_main(config)?;
    let first_new_row: i64 = connection.query_row("SELECT COALESCE(MAX(id),0) FROM ferry_records", [], |r| r.get(0))?;
    let first_new_import: i64 = connection.query_row("SELECT COALESCE(MAX(id),0) FROM ferry_imports", [], |r| r.get(0))?;
    let staging = config.data_dir.join(REPLAY_DIR);
    std::fs::create_dir_all(&staging)?;
    let mut counts = ReplayCounts::default();
    for (name, _) in archived_packages(config, Some(since_epoch)) {
        std::fs::copy(config.data_dir.join(ARCHIVE_DIR).join(&name), staging.join(&name))?;
        let subject = format!("重放:{name}");
        if !ei_core::task_queue::has_open_task(&connection, crate::ferry_import::TASK_IMPORT_PACKAGE, &subject)? {
            ei_core::task_queue::enqueue(
                &connection,
                crate::ferry_import::TASK_IMPORT_PACKAGE,
                &serde_json::json!({"filename": name, "source": crate::ferry_import::SOURCE_REPLAY}),
                ei_core::task_queue::PRIORITY_HIGH,
                &subject,
            )?;
        }
        counts.candidates += 1;
    }
    crate::worker::drain_lane(config, &mut connection, &crate::worker::IMPORT_LANE)?;
    let mut statement = connection.prepare("SELECT result, COUNT(*) FROM ferry_records WHERE id>? GROUP BY result")?;
    for row in statement.query_map([first_new_row], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
        let (result, number) = row?;
        let number = number as usize;
        match result.as_str() {
            "入账" => counts.imported += number,
            "重复" => counts.duplicate += number,
            "拦截" => counts.held += number,
            _ => counts.rejected += number,
        }
    }
    // 整包读不开（格式、完整性、口令不过）的包没有逐条结果：包级拒收各记 1 条
    let package_rejects: i64 =
        connection.query_row("SELECT COUNT(*) FROM ferry_imports WHERE id>? AND result='拒收' AND filename NOT IN (SELECT filename FROM ferry_records WHERE id>?)", params![first_new_import, first_new_row], |r| r.get(0))?;
    counts.rejected += package_rejects as usize;
    Ok(counts)
}

// ---------------------------------------------------------------------------------------------
// 恢复主流程
// ---------------------------------------------------------------------------------------------

fn log_fields(ops: &Connection, restore_id: i64, fields: &[(&str, rusqlite::types::Value)]) -> rusqlite::Result<()> {
    let columns = fields.iter().map(|(k, _)| format!("{k}=?")).collect::<Vec<_>>().join(", ");
    let mut values: Vec<rusqlite::types::Value> = fields.iter().map(|(_, v)| v.clone()).collect();
    values.push(rusqlite::types::Value::Integer(restore_id));
    ops.execute(&format!("UPDATE restore_log SET {columns} WHERE id=?"), rusqlite::params_from_iter(values))?;
    Ok(())
}

fn text(value: impl Into<String>) -> rusqlite::types::Value {
    rusqlite::types::Value::Text(value.into())
}

fn int(value: usize) -> rusqlite::types::Value {
    rusqlite::types::Value::Integer(value as i64)
}

/// 恢复结果（含对账数字，恢复演练与测试核对用）。
#[derive(Debug, Clone, Default)]
pub struct RestoreOutcome {
    /// 是否成功
    pub ok: bool,
    /// 说明
    pub summary: String,
    /// 恢复前自动备份的编号
    pub safety_backup_id: Option<String>,
    /// 对账基准：应靠重放补回的条数
    pub expected: usize,
    /// 补不回的记录编号
    pub missing: Vec<String>,
    /// 重放计数
    pub replay: ReplayCounts,
}

/// 把主系统恢复到一个备份点。失败不返回错误（原因写进返回值与恢复留痕），调用方看 ok；只有备份操作库本身打不开才返回错误。
pub fn restore_backup(config: &MainConfig, backup_id: &str, actor: &str, request_id: Option<i64>) -> anyhow::Result<RestoreOutcome> {
    backup::sync_catalog(config, None)?;
    let ops = backup::open_ops(config)?;
    let mut outcome = RestoreOutcome::default();
    let Some(run) = backup::find_run(&ops, backup_id)?.filter(|r| r.state == backup::RUN_OK) else {
        outcome.summary = format!("备份 {backup_id} 不在可用备份清单里（可能已过期清理或备份目录不对），未恢复");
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
    let result = (|| -> anyhow::Result<String> {
        let problems = backup::verify_snapshot(&directory, &location, false);
        anyhow::ensure!(problems.is_empty(), "备份点校验不通过：{}", problems.join("；"));
        let manifest = backup::read_manifest(&directory)?;
        let since_epoch = manifest["started_epoch"].as_f64().unwrap_or(run.started_epoch);
        let started_at = manifest["started_at"].as_str().unwrap_or(&run.started_at).to_string();
        stage = "记录对账基准";
        let expected = imported_after(config, &started_at, &directory.join("main.db"))?;
        outcome.expected = expected.len();
        log_fields(&ops, restore_id, &[("expected_replay", int(expected.len()))])?;
        set_maintenance_flag(
            config,
            &format!("正在把数据恢复到备份点 {backup_id}（{}），完成后自动恢复服务", started_at.chars().take(16).collect::<String>().replace('T', " ")),
        )?;
        stage = "恢复前自动备份";
        let safety_note = if config.data_dir.join("main.db").is_file() {
            let BackupOutcome { ok, backup_id: safety_id, summary } = backup::create_backup(config, backup::TRIGGER_PRE_RESTORE, actor, false, &[])?;
            anyhow::ensure!(ok, "恢复前自动备份失败，为免冲掉现状没有恢复：{summary}");
            log_fields(&ops, restore_id, &[("safety_backup_id", text(safety_id.clone()))])?;
            outcome.safety_backup_id = Some(safety_id.clone());
            format!("恢复前自动备份为 {safety_id}")
        } else {
            "本机原本没有数据（干净环境），无需恢复前备份".to_string()
        };
        stage = "恢复数据库";
        for (name, _, target) in backup::database_sources(config) {
            restore_database(&directory.join(name), &target)?;
        }
        stage = "恢复系统配置";
        let config_restored = restore_config(config, &directory);
        stage = "恢复照片等文件";
        let mut by_tree: HashMap<String, Vec<TreeEntry>> = HashMap::new();
        for entry in backup::read_tree_entries(&directory)? {
            by_tree.entry(entry.tree.clone()).or_default().push(entry);
        }
        let mut file_notes = Vec::new();
        for (tree, base, default_mode) in backup::file_trees(config) {
            let mode = manifest["trees"][tree]["restore"].as_str().unwrap_or(default_mode);
            let (restored, removed) = restore_tree(&ops, &location, &base, by_tree.get(tree).map(Vec::as_slice).unwrap_or(&[]), mode)?;
            file_notes.push(format!("{tree} 补回 {restored} 个、删除多余 {removed} 个"));
        }
        stage = "写审计";
        {
            // 打开即按迁移清单补齐表结构（备份点若早于某次表结构升级）；备份点里停在「执行中」的任务放回待处理
            let connection = open_main(config)?;
            for lane in [&crate::worker::IMPORT_LANE, &crate::worker::PHOTO_LANE] {
                ei_core::task_queue::recover_interrupted(&connection, lane)?;
            }
            audit(&connection, actor, "恢复数据", &format!("恢复到备份点 {backup_id}（{}，落点 {}）；{safety_note}", started_at.chars().take(19).collect::<String>(), location.display()))?;
        }
        stage = "重放摆渡包";
        let counts = replay_archived_packages(config, since_epoch)?;
        let present = recorded_uuids(&open_main(config)?)?;
        let missing: Vec<String> = expected.difference(&present).cloned().collect();
        stage = "重新下发采集端配置";
        crate::config_publish::publish_if_changed(config, &open_main(config)?, &ei_core::calendar::factory_now(), true)?;
        let reconciliation = if missing.is_empty() {
            "全部已回到主库。".to_string()
        } else {
            format!(
                "{} 条没能补回（记录编号 {}{}），需人工处理。",
                missing.len(),
                missing.iter().take(MISSING_SHOWN).cloned().collect::<Vec<_>>().join("、"),
                if missing.len() > MISSING_SHOWN { " 等" } else { "" }
            )
        };
        let summary = format!(
            "已恢复到备份点 {backup_id}（{}）。{safety_note}。文件：{}。{}摆渡包重放：归档中晚于备份点的包 {} 个，按条：新导入 {}、已在库重复 {}、拒收 {}、拦截 {}；\
             对账：恢复前备份点之后入账的 {} 条记录，{reconciliation}备份点之后在主系统上直接做的改动（新建设备、作废标签、改模板、复核等）已回到备份点时的状态，请核对后重做。",
            started_at.chars().take(16).collect::<String>().replace('T', " "),
            file_notes.join("；"),
            if config_restored.is_empty() { String::new() } else { format!("补回系统配置：{}。", config_restored.join("、")) },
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
                ("detail", text(summary.chars().take(LOG_DETAIL_MAX_CHARS).collect::<String>())),
            ],
        )?;
        outcome.missing = missing;
        outcome.replay = counts;
        Ok(summary)
    })();
    match result {
        Ok(summary) => {
            backup::notify_main(config, NOTICE_RESTORED, &format!("数据已恢复到备份点 {backup_id}"), &summary, &format!("恢复:{restore_id}:{backup_id}"), None);
            tracing::info!("[恢复] {summary}");
            outcome.ok = true;
            outcome.summary = summary;
        }
        Err(error) => {
            let mut summary = format!("恢复到备份点 {backup_id} 失败（{stage}）：{error:#}");
            if !matches!(stage, "校验备份点" | "记录对账基准" | "恢复前自动备份") {
                summary.push_str("。数据可能只恢复了一部分，请从清单里的「恢复前自动备份」恢复回恢复前的状态，或重新恢复");
            }
            log_fields(&ops, restore_id, &[("state", text("failed")), ("finished_at", text(now_text())), ("detail", text(summary.chars().take(LOG_DETAIL_MAX_CHARS).collect::<String>()))])?;
            tracing::warn!("[恢复] {summary}");
            backup::notify_main(config, backup::NOTICE_BACKUP_FAILED, "数据恢复失败", &summary, &format!("恢复:{restore_id}:{backup_id}"), None);
            outcome.summary = summary;
        }
    }
    clear_maintenance_flag(config);
    Ok(outcome)
}

/// PostgreSQL 版（#44），切换前与上面的 SQLite 版并存。
pub mod pg;
