//! 采集端库备份与恢复（工单 #58）：`equip-inspection collector backup list | run | verify <编号> | restore <编号> [--yes]`。
//!
//! 为什么要有：采集端升级时若改了表结构，迁移不可逆、上一版程序不认新库；采集端程序只进不退，真要把采集端程序退回上一版，
//! 必须同时把采集端库恢复到升级前的备份（或删库重建、等新配置包下发）。主系统的备份在内网机器上，备不到外网的采集端库，
//! 所以采集端库由采集端机器上的这条命令单独备。
//!
//! 口径：
//!   - **备份**：用 SQLite 在线备份接口对 `collector.db` 取一份一致快照，预写日志（`collector.db-wal`）里已提交的内容一并收进来，
//!     备份文件是单个自足的库文件（改成非 WAL 模式，没有附带的 -wal/-shm），另写一份 SHA-256 校验文件。
//!     只读打开、**不跑迁移**：升级前用新版程序备旧库，旧库原样不动。
//!   - **恢复**：先停采集端网页与后台进程（还在跑就拒绝，见 in_use.rs）。先把备份拷进数据目录（临时名）、核对、落盘，这之前不碰现有的库；
//!     再把现有 `collector.db`、`collector.db-wal`、`collector.db-shm` 挪到备份目录下 `replaced-<时刻>/`
//!     （不留在数据目录：旧库若配上新版残留的预写日志会被当成未并入的事务重放，库就坏了），最后把临时名改成 `collector.db`。
//!     挪走与改名之间断了电，服务起不来并提示重跑恢复（[`ensure_restore_finished`]），不会自己建个空库接着跑。
//!   - **没送走的点检**：现有库里还有没封包送走的记录时拒绝恢复——恢复后库里没有它们，照片会被当成无主的删掉。
//!     先起服务送完再恢复；确实不要的加 `--discard-unsent`。恢复后的库用不着的照片随旧库挪进 `replaced-<时刻>/spool/`，不删。
//!     备份之后已经送走的，在恢复的库里也标成已送走（照片早删了，重封封不出来，心跳水位线会一直停在那里）。
//!   - 备份里有还在排队、没封包的记录（含令牌明文），放在与采集端数据目录同等权限的位置，用不着了就删掉。
//!
//! 目录：`COLLECTOR_BACKUP_DIR`；不设时为采集端数据目录旁的 `collector-backups/`（不放在数据目录里，删库重建时不会一起删掉）。

use anyhow::{anyhow, bail, Context};
use ei_core::calendar::{factory_now, moment_text};
use rusqlite::{Connection, OpenFlags, params};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};

/// 备份文件名前缀：`collector-<UTC 时刻>.db`，编号即去掉 `.db` 的文件名。
const PREFIX: &str = "collector-";

/// 采集端数据目录（与 [`crate::CollectorConfig::from_env`] 同一个环境变量）。
pub fn data_dir_from_env() -> PathBuf {
    ei_core::env_path("COLLECTOR_DATA", "./data/collector")
}

/// 默认备份目录：`COLLECTOR_BACKUP_DIR`；不设时为数据目录旁的 `collector-backups/`。
pub fn backup_dir_from_env(data_dir: &Path) -> PathBuf {
    match std::env::var("COLLECTOR_BACKUP_DIR") {
        Ok(dir) if !dir.trim().is_empty() => PathBuf::from(dir.trim()),
        _ => data_dir.parent().map(|p| p.join("collector-backups")).unwrap_or_else(|| data_dir.join("collector-backups")),
    }
}

fn database_path(data_dir: &Path) -> PathBuf {
    data_dir.join("collector.db")
}

fn backup_file(backup_dir: &Path, id: &str) -> PathBuf {
    backup_dir.join(format!("{id}.db"))
}

fn checksum_file(backup_dir: &Path, id: &str) -> PathBuf {
    backup_dir.join(format!("{id}.sha256"))
}

fn sha256_of(path: &Path) -> anyhow::Result<String> {
    let mut file = std::fs::File::open(path).with_context(|| format!("打开 {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1 << 16];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn sync_file(path: &Path) -> anyhow::Result<()> {
    std::fs::OpenOptions::new().read(true).write(true).open(path)?.sync_all()?;
    Ok(())
}

/// 库里已执行到的迁移版本（没有迁移表算 0）。
fn schema_version(connection: &Connection) -> anyhow::Result<i64> {
    let has_table: bool =
        connection.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='schema_migrations')", [], |row| row.get(0))?;
    if !has_table {
        return Ok(0);
    }
    Ok(connection.query_row("SELECT COALESCE(MAX(version), 0) FROM schema_migrations", [], |row| row.get(0))?)
}

/// 一份备份的说明。
#[derive(Debug, Clone)]
pub struct BackupInfo {
    pub id: String,
    pub schema_version: i64,
    pub size: u64,
}

/// 备一份：只读打开现有库（不跑迁移），在线备份接口取一致快照写进备份目录，再校验一遍。
pub fn run(data_dir: &Path, backup_dir: &Path) -> anyhow::Result<BackupInfo> {
    let source_path = database_path(data_dir);
    if !source_path.exists() {
        bail!("采集端库不存在：{}（COLLECTOR_DATA 指对了吗？）", source_path.display());
    }
    std::fs::create_dir_all(backup_dir).with_context(|| format!("建备份目录 {}", backup_dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(backup_dir, std::fs::Permissions::from_mode(0o700));
    }
    let mut id = format!("{PREFIX}{}", chrono::Utc::now().format("%Y%m%d-%H%M%SZ"));
    let mut suffix = 1;
    while backup_file(backup_dir, &id).exists() {
        suffix += 1;
        id = format!("{PREFIX}{}-{suffix}", chrono::Utc::now().format("%Y%m%d-%H%M%SZ"));
    }
    let target = backup_file(backup_dir, &id);
    let partial = backup_dir.join(format!("{id}.db.part"));
    let _ = std::fs::remove_file(&partial);
    {
        let source = Connection::open_with_flags(&source_path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
            .with_context(|| format!("只读打开 {}", source_path.display()))?;
        source.busy_timeout(ei_core::db::LOCK_WAIT)?;
        let mut destination = Connection::open(&partial).with_context(|| format!("建备份文件 {}", partial.display()))?;
        {
            let backup = rusqlite::backup::Backup::new(&source, &mut destination)?;
            backup.run_to_completion(256, std::time::Duration::from_millis(5), None).context("在线备份采集端库")?;
        }
        // 备份文件做成单个自足的库文件：不带预写日志
        destination.pragma_update(None, "journal_mode", "DELETE")?;
        let integrity: String = destination.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
        if integrity != "ok" {
            bail!("备份文件完整性检查不过：{integrity}");
        }
    }
    sync_file(&partial)?;
    std::fs::rename(&partial, &target)?;
    let digest = sha256_of(&target)?;
    let checksum = checksum_file(backup_dir, &id);
    std::fs::write(&checksum, format!("{digest}  {id}.db\n"))?;
    sync_file(&checksum)?;
    verify(backup_dir, &id)
}

/// 校验一份备份：SHA-256 与校验文件一致、库完整性检查通过；返回其表结构版本。
pub fn verify(backup_dir: &Path, id: &str) -> anyhow::Result<BackupInfo> {
    let file = backup_file(backup_dir, id);
    if !file.exists() {
        bail!("找不到备份 {id}（{}）", file.display());
    }
    let expected = std::fs::read_to_string(checksum_file(backup_dir, id)).with_context(|| format!("读备份 {id} 的校验文件"))?;
    let expected = expected.split_whitespace().next().unwrap_or_default().to_string();
    let actual = sha256_of(&file)?;
    if expected != actual {
        bail!("备份 {id} 的 SHA-256 与校验文件不一致（文件被改过或没写完）");
    }
    let connection = Connection::open_with_flags(&file, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    let integrity: String = connection.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    if integrity != "ok" {
        bail!("备份 {id} 完整性检查不过：{integrity}");
    }
    let schema_version = schema_version(&connection)?;
    Ok(BackupInfo { id: id.to_string(), schema_version, size: std::fs::metadata(&file)?.len() })
}

/// 列出备份目录里的备份，新的在前。
pub fn list(backup_dir: &Path) -> anyhow::Result<Vec<String>> {
    let mut ids = Vec::new();
    if let Ok(entries) = std::fs::read_dir(backup_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if let Some(id) = name.strip_suffix(".db").filter(|id| id.starts_with(PREFIX)) {
                ids.push(id.to_string());
            }
        }
    }
    ids.sort();
    ids.reverse();
    Ok(ids)
}

/// 把一个文件或目录挪到目标目录（同一文件系统改名；跨文件系统时逐个拷过去再删，备份目录单独挂卷时就是这样）。
fn move_into(file: &Path, directory: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(directory)?;
    let target = directory.join(file.file_name().ok_or_else(|| anyhow!("文件名为空"))?);
    if std::fs::rename(file, &target).is_ok() {
        return Ok(());
    }
    if file.is_dir() {
        for entry in std::fs::read_dir(file)?.flatten() {
            move_into(&entry.path(), &target)?;
        }
        std::fs::remove_dir(file).with_context(|| format!("删除 {}", file.display()))?;
    } else {
        std::fs::copy(file, &target).with_context(|| format!("挪走 {}（采集端进程停了吗？）", file.display()))?;
        std::fs::remove_file(file).with_context(|| format!("删除 {}（采集端进程停了吗？）", file.display()))?;
    }
    Ok(())
}

/// 恢复时备份先拷成这个名字，核对、落盘以后才改名启用。
fn restore_part(data_dir: &Path) -> PathBuf {
    data_dir.join("collector.db.restore-part")
}

/// 启动前查上次恢复做完没有：旧库已挪走、新库还没就位就断了电的，不能让服务建个空库接着收点检。
pub(crate) fn ensure_restore_finished(data_dir: &Path) -> anyhow::Result<()> {
    if restore_part(data_dir).exists() && !database_path(data_dir).exists() {
        bail!("上次恢复采集端库没有做完（旧库已挪走、备份还没就位），请重跑一次 collector backup restore 再启动");
    }
    Ok(())
}

/// 现有库里还没封包送走的记录条数（只读；没有库、或库里还没有记录表时为 0）。
fn unsent_records(data_dir: &Path) -> anyhow::Result<i64> {
    let path = database_path(data_dir);
    if !path.exists() {
        return Ok(0);
    }
    let connection = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    if schema_version(&connection)? == 0 {
        return Ok(0);
    }
    Ok(connection.query_row("SELECT COUNT(*) FROM records WHERE packaged_at IS NULL", [], |row| row.get(0))?)
}

/// 现有库里有没送走的点检、或读不出来说不清有没有时，返回给人看的拒绝理由。
fn unsent_problem(data_dir: &Path) -> Option<String> {
    match unsent_records(data_dir) {
        Ok(0) => None,
        Ok(count) => Some(format!(
            "现有采集端库里还有 {count} 条点检没有封包送走，恢复以后就没有了，所以没有恢复，库没有动。请先起采集端后台服务，等运维页打包队列清空再恢复；确实不要这些记录，加 --discard-unsent"
        )),
        Err(error) => Some(format!("现有采集端库读不出来（{error:#}），说不清还有没有没送走的点检，所以没有恢复，库没有动。确认要恢复，加 --discard-unsent")),
    }
}

/// 恢复：备份拷到临时名并核对、落盘 → 现有库连同 -wal/-shm、恢复后用不着的暂存照片挪到 `replaced-<时刻>/` → 临时名改成 collector.db。
/// 调用前须停采集端各进程。`discard_unsent`：现有库里还有没送走的点检时也照样恢复。
/// 返回（备份说明，挪走的旧文件所在目录；什么都没挪时为 None）。
pub fn restore(data_dir: &Path, backup_dir: &Path, id: &str, discard_unsent: bool) -> anyhow::Result<(BackupInfo, Option<PathBuf>)> {
    let info = verify(backup_dir, id)?;
    let _claim = crate::in_use::claim_for_restore(data_dir)?; // 服务还在跑就拒绝；拿到后恢复期间服务也起不来（#87 ⑩）
    if let Some(problem) = unsent_problem(data_dir).filter(|_| !discard_unsent) {
        bail!(problem);
    }
    let partial = restore_part(data_dir);
    let _ = std::fs::remove_file(&partial);
    std::fs::copy(backup_file(backup_dir, id), &partial)?;
    if sha256_of(&partial)? != sha256_of(&backup_file(backup_dir, id))? {
        bail!("拷到数据目录的备份与原备份不一致，未启用（{}），现有库没有动", partial.display());
    }
    let spool = data_dir.join("spool");
    let waiting = settle_sent(&partial, &spool)?;
    sync_file(&partial)?;

    let replaced = backup_dir.join(format!("replaced-{}", chrono::Utc::now().format("%Y%m%d-%H%M%S%.3fZ")));
    // 先挪库文件本身：之后任何一步断了电，缺了 collector.db 服务就起不来（见 ensure_restore_finished），不会拿着缺预写日志的旧库接着跑
    let mut leaving: Vec<(PathBuf, PathBuf)> =
        ["", "-wal", "-shm", "-journal"].iter().map(|suffix| (data_dir.join(format!("collector.db{suffix}")), replaced.clone())).filter(|(p, _)| p.exists()).collect();
    for entry in std::fs::read_dir(&spool).into_iter().flatten().flatten() {
        if !waiting.iter().any(|id| entry.file_name().to_str() == Some(id)) {
            leaving.push((entry.path(), replaced.join("spool")));
        }
    }
    for (path, directory) in &leaving {
        move_into(path, directory)?;
    }
    std::fs::rename(&partial, database_path(data_dir))?;
    ei_core::ferry_package::sync_dir(data_dir)?;
    Ok((info, (!leaving.is_empty()).then_some(replaced)))
}

/// 恢复出来的库里，照片已经不在暂存区的待封包记录是备份之后送走了的（照片只在封包以后删），标成已送走、打包任务标成已完成。
/// 不带照片的分不出来，照常再封一次，主系统按记录编号去重（#8 第 3 条）。返回仍要封包的记录编号。
fn settle_sent(database: &Path, spool: &Path) -> anyhow::Result<Vec<String>> {
    let mut connection = Connection::open(database)?;
    if schema_version(&connection)? == 0 {
        return Ok(Vec::new());
    }
    let tx = connection.transaction()?;
    let waiting: Vec<(i64, String, bool)> = tx
        .prepare(
            "SELECT q.id, r.submission_uuid, json_array_length(q.payload_json, '$.photos') > 0 FROM records r \
             JOIN task_queue q ON q.kind=? AND json_extract(q.payload_json, '$.submission_uuid') = r.submission_uuid WHERE r.packaged_at IS NULL",
        )?
        .query_map([crate::web::TASK_PACKAGE_RECORDS], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<Result<_, _>>()?;
    let (sent, waiting): (Vec<_>, Vec<_>) = waiting.into_iter().partition(|(_, id, with_photos)| *with_photos && !spool.join(id).exists());
    for (task, id, _) in sent {
        ei_core::task_queue::complete(&tx, task)?;
        tx.execute("UPDATE task_queue SET payload_json=json_remove(payload_json, ?) WHERE id=?", params![crate::store::TASK_PAYLOAD_TOKEN_PATH, task])?;
        tx.execute("UPDATE records SET packaged_at=? WHERE submission_uuid=?", params![moment_text(&factory_now()), id])?;
    }
    tx.commit()?;
    Ok(waiting.into_iter().map(|(_, id, _)| id).collect())
}

const CLI_USAGE: &str = "用法：equip-inspection collector backup list | run | verify <编号> | restore <编号> [--backup-dir 目录] [--yes] [--discard-unsent]
  环境变量与采集端相同（COLLECTOR_DATA）；备份目录 COLLECTOR_BACKUP_DIR，不设时为数据目录旁的 collector-backups/。
  restore 前先停采集端网页与后台进程（还在跑会拒绝）；不带 --yes 只打印将要做什么。
  还有点检没送进内网时 restore 会拒绝；确实不要那些记录才加 --discard-unsent（旧库与照片挪到备份目录，不删）。";

/// 命令行入口（`args` 为 `collector backup` 之后的参数）。
pub fn cli(args: &[String]) -> anyhow::Result<()> {
    let data_dir = data_dir_from_env();
    let backup_dir = match args.iter().position(|a| a == "--backup-dir") {
        Some(index) => PathBuf::from(args.get(index + 1).ok_or_else(|| anyhow!("--backup-dir 后面要跟目录"))?),
        None => backup_dir_from_env(&data_dir),
    };
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["list", ..] => {
            for id in list(&backup_dir)? {
                match verify(&backup_dir, &id) {
                    Ok(info) => println!("{id}\t表结构第 {} 版\t{} 字节", info.schema_version, info.size),
                    Err(error) => println!("{id}\t校验不过：{error}"),
                }
            }
            Ok(())
        }
        ["run", ..] => {
            let info = run(&data_dir, &backup_dir)?;
            println!("采集端库已备份：{}（表结构第 {} 版，{} 字节，已校验）", info.id, info.schema_version, info.size);
            println!("备份文件：{}", backup_file(&backup_dir, &info.id).display());
            Ok(())
        }
        ["verify", id, ..] => {
            let info = verify(&backup_dir, id)?;
            println!("备份 {} 校验通过（表结构第 {} 版，{} 字节）", info.id, info.schema_version, info.size);
            Ok(())
        }
        ["restore", id, ..] => {
            let info = verify(&backup_dir, id)?;
            if !words.contains(&"--yes") {
                println!("将把采集端库恢复到备份 {id}（表结构第 {} 版）：", info.schema_version);
                println!("  1. 现有 collector.db 及 -wal/-shm、恢复后用不着的暂存照片挪到 {}", backup_dir.join("replaced-<时刻>").display());
                println!("  2. 备份拷成新的 {}", database_path(&data_dir).display());
                if let Some(problem) = unsent_problem(&data_dir) {
                    println!("注意：{problem}");
                }
                println!("先停采集端网页与后台进程，确认无误后加 --yes 执行。");
                return Ok(());
            }
            let (info, replaced) = restore(&data_dir, &backup_dir, id, words.contains(&"--discard-unsent"))?;
            if let Some(directory) = replaced {
                println!("原采集端库已挪到 {}", directory.display());
            }
            println!("采集端库已恢复到备份 {}（表结构第 {} 版）", info.id, info.schema_version);
            Ok(())
        }
        _ => {
            eprintln!("{CLI_USAGE}");
            std::process::exit(2);
        }
    }
}
