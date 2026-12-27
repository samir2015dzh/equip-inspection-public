//! 数据恢复与恢复后摆渡包重放（主系统，内网）——#19 二期，对 #7 第 4、5、7 条。
//!
//! 在双端架构里的位置：
//!   管理员在「备份与恢复」页选一个备份点、二次确认 → 网页登记恢复请求（备份操作库）→ 备份车道独立进程执行 `restore_backup`：
//!   校验备份点 → 立「恢复中」维护标记（网页除健康检查与备份页外一律显示「正在恢复数据」；主系统后台进程
//!   的导入/照片/定时各线程看到标记就暂停，等它们做完手上那一件，恢复途中没有人写入）→
//!   恢复前自动再备份一份当前状态（防误恢复把现状冲掉）→ 记下对账基准 →
//!   主库与照片指纹库原地写回备份点 → 照片换回备份点 → 主库补审计 → 重放「已导入归档」里晚于备份点的摆渡包，
//!   补回备份点之后从外网导入的数据 → 重新下发采集端配置 → 解除维护标记。全程（谁、何时、恢复到哪个备份点、
//!   重放对账）记进恢复留痕（备份操作库，独立于主库，不会被恢复冲掉）。
//!   命令行在新机器/干净环境上恢复也走同一个函数（equip-inspection main backup restore，见 ei-app）。
//!
//! 并发设计（#16 口径）：恢复在备份进程里执行；主系统后台进程的各车道
//! 线程每轮先看维护标记，有标记就整轮跳过（不取任务、不收件）；一轮做到一半恢复才开始的，做完手上那一件就停。
//! 所以恢复期间导入车道只有恢复本身在用（重放直接在本进程里处理导入车道到空）。网页进程每个请求先看标记。主库在一个事务里原地写回（restore/pg.rs），各进程已建的连接照常可用。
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

use anyhow::Context;
use crate::MainConfig;
use crate::backup::{self, CopyCheck, HashCache, TreeEntry};
use crate::store::now_text;
use rusqlite::{Connection, params};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

/// 恢复中的维护标记文件（数据目录下）：存在时网页一律显示「正在恢复数据」，后台各车道暂停。
pub const MAINTENANCE_FLAG_FILE: &str = "RESTORE_IN_PROGRESS";
/// 数据恢复通知类型。
pub const NOTICE_RESTORED: &str = "数据恢复";
/// 已导入摆渡包归档目录（数据目录下）。
pub const ARCHIVE_DIR: &str = "ferry-archive";
/// 重放暂存目录（数据目录下）：重放时把归档包挂一个名字到这里（硬链接，不另占盘）再登记导入任务，导完删掉这个名字，归档那份不动。
pub const REPLAY_DIR: &str = "ferry-replay";
/// 照片原图归档区子目录：恢复后同样设为只读（#2）。
const ORIGINALS_SUBDIR: &str = "originals";
/// 恢复留痕说明的长度上限（页面一格显示得下，防异常长的错误把留痕撑爆）。
const LOG_DETAIL_MAX_CHARS: usize = 4000;
/// 说明里最多列出几个补不回的记录编号、几个坏掉的文件（其余写「等」；个数照实写，坏掉的文件逐个都在备份进程日志里）。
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
    // 要落盘：主库写回之后断电，标记若跟着丢了，重启后网页和后台就会在没恢复完的数据上照常干活
    crate::durable_fs::replace_durably(&maintenance_flag_file(config), text.as_bytes())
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

/// 备份目录里抄一份已导入归档的子目录名（#87 ⑤）。
pub const ARCHIVE_MIRROR_DIR: &str = "ferry-archive";

/// 目录里的摆渡包文件名（只读名字、不看大小时刻：备份进程每两秒一轮，归档可能有上万个）。
fn package_names(directory: &Path) -> BTreeSet<String> {
    let Ok(entries) = std::fs::read_dir(directory) else { return BTreeSet::new() };
    entries.flatten().filter_map(|entry| entry.file_name().into_string().ok()).filter(|name| name.ends_with(ei_core::ferry_package::PACKAGE_SUFFIX)).collect()
}

/// 把一个归档包复制到另一个目录：先写临时名、落盘再改名，半截文件不会被当成包；**保留归档时刻**（重放与清理都按它算）。
fn copy_package(from: &Path, to: &Path, name: &str) -> std::io::Result<()> {
    let source = from.join(name);
    let archived = std::fs::metadata(&source)?.modified()?;
    let temporary = to.join(format!("{name}.part"));
    std::fs::copy(&source, &temporary)?;
    let file = std::fs::OpenOptions::new().write(true).open(&temporary)?;
    file.set_modified(archived)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&temporary, to.join(name))
}

/// 已导入的归档包随到随抄到备份目录（#87 ⑤），返回这次抄了几个。由备份进程每轮调用。
/// 为什么不等每天的备份点：主机整个坏掉时，要补的正是最后一次备份**之后**的那些包，只有随到随抄才在。
/// 包本身是加密的（摆渡口令），备份目录又只有本账号可进（0700），多抄一份不多露什么。
/// 备份目录还没有任何备份点时不抄：多半是备份盘没挂上，不往挂载点底下的系统盘里写。
pub fn mirror_archives(config: &MainConfig, location: &Path, keep_days: i64) -> anyhow::Result<usize> {
    if !location.join("snapshots").is_dir() {
        return Ok(0);
    }
    let (archive, mirror) = (config.data_dir.join(ARCHIVE_DIR), location.join(ARCHIVE_MIRROR_DIR));
    let mirrored = package_names(&mirror);
    let fresh: Vec<String> = package_names(&archive).into_iter().filter(|name| !mirrored.contains(name)).collect();
    if fresh.is_empty() {
        return Ok(0);
    }
    ei_core::security::ensure_private_dir(&mirror)?;
    let mut copied = 0;
    for name in &fresh {
        match copy_package(&archive, &mirror, name) {
            Ok(()) => copied += 1,
            Err(_) if !archive.join(name).exists() => {} // 抄之前恰好到期清掉了
            Err(error) => return Err(anyhow::Error::from(error).context(format!("把归档包 {name} 抄到备份目录"))),
        }
    }
    crate::durable_fs::sync_dir(&mirror)?; // 每个包的内容已落盘，文件名也要落，断电后才找得到
    // 有新包进来时顺带清过期的，保留天数与本机归档同一个设置
    let cutoff = std::time::SystemTime::now() - std::time::Duration::from_secs(keep_days.max(0) as u64 * 86400);
    for name in mirrored {
        let path = mirror.join(&name);
        if std::fs::metadata(&path).and_then(|m| m.modified()).is_ok_and(|archived| archived < cutoff) {
            let _ = std::fs::remove_file(&path);
        }
    }
    Ok(copied)
}

/// 重放之前，把备份目录里有、本机归档没有的包取回本机归档（换了机器、数据目录没了就全靠这份），返回取回几个。
pub fn pull_archive_mirror(config: &MainConfig, location: &Path) -> anyhow::Result<usize> {
    let (archive, mirror) = (config.data_dir.join(ARCHIVE_DIR), location.join(ARCHIVE_MIRROR_DIR));
    let local = package_names(&archive);
    let absent: Vec<String> = package_names(&mirror).into_iter().filter(|name| !local.contains(name)).collect();
    if absent.is_empty() {
        return Ok(0);
    }
    std::fs::create_dir_all(&archive)?;
    for name in &absent {
        copy_package(&mirror, &archive, name).with_context(|| format!("从备份目录取回归档包 {name}"))?;
    }
    crate::durable_fs::sync_dir(&archive)?;
    Ok(absent.len())
}

/// 归档最早能补回到什么时候（页面提醒「恢复太早的备份点，中间有一段补不回来」用）：最早归档时刻（Unix 秒）。
pub fn archive_coverage(config: &MainConfig) -> Option<f64> {
    archived_packages(config, None).first().map(|p| p.1)
}

// ---------------------------------------------------------------------------------------------
// 恢复各部分
// ---------------------------------------------------------------------------------------------

/// 一个文件目录恢复的结果。
#[derive(Debug, Default)]
struct TreeRestore {
    /// 补回、替换了几个
    restored: usize,
    /// 删掉几个备份点里没有的
    removed: usize,
    /// 备份盘上已经坏了、没装回来的：「路径（原因）」
    damaged: Vec<String>,
}

/// 把一个文件目录恢复成备份点的样子。已在原位且内容一致（大小 + SHA-256，有哈希缓存）的文件不动；不一致或缺的从备份目录内容区复制回来。
/// mode 为 mirror 时删掉备份点里没有的文件；add_only 只补不删。
///
/// 每个文件都边复制边核对校验和：备份盘上的那份坏了就**不装**，记下来接着恢复别的——坏照片装回去看着像恢复好了，等到要用时才发现打不开。
/// 主系统上原有的那份（哪怕不是备份点的内容）留着不删，人工处理时还有得看。
fn restore_tree(ops: &Connection, location: &Path, base: &Path, entries: &[TreeEntry], mode: &str) -> anyhow::Result<TreeRestore> {
    let mut wanted = std::collections::HashSet::new();
    let mut result = TreeRestore::default();
    let mut hashes = HashCache::new(ops);
    for (index, entry) in entries.iter().enumerate() {
        if index % 200 == 0 {
            backup::heartbeat(ops)?; // 照片多时要恢复很久：过程中也报心跳，备份页不误报「未在运行」
        }
        let target = entry.path.split('/').fold(base.to_path_buf(), |p, part| p.join(part));
        wanted.insert(entry.path.as_str());
        if std::fs::metadata(&target).is_ok_and(|m| m.is_file() && m.len() == entry.size) && hashes.sha256(&target).is_ok_and(|(sha, _)| sha == entry.sha256) {
            continue;
        }
        std::fs::create_dir_all(target.parent().expect("目标有上级目录"))?;
        let temporary = target.with_extension(format!("{}.restore", std::process::id()));
        if let CopyCheck::SourceDamaged(reason) = backup::copy_checked(&backup::object_path(location, &entry.sha256), &temporary, &entry.sha256)? {
            tracing::warn!("[恢复] {} 在备份盘上已损坏（{reason}），没有装回", entry.path);
            result.damaged.push(format!("{}（{reason}）", entry.path));
            continue;
        }
        if entry.path.split('/').next() == Some(ORIGINALS_SUBDIR) {
            let mut permissions = std::fs::metadata(&temporary)?.permissions();
            permissions.set_readonly(true); // 原图恢复后照样只读（#2）
            std::fs::set_permissions(&temporary, permissions)?;
        }
        backup::remove_path(&target)?; // 原图是只读文件：先去掉只读再删，Windows 上才替换得了
        std::fs::rename(&temporary, &target)?;
        hashes.remember(&target, &entry.sha256)?;
        result.restored += 1;
    }
    hashes.flush()?;
    if mode == backup::RESTORE_MIRROR {
        for (relative, full) in backup::walk_files(base) {
            if !wanted.contains(relative.as_str()) {
                backup::remove_path(&full)?;
                result.removed += 1;
            }
        }
    }
    Ok(result)
}

/// 系统配置：本机没有时才补回（同机恢复保留现有照片签名链接密钥）。返回补回的项。
fn restore_config(config: &MainConfig, directory: &Path) -> anyhow::Result<Vec<&'static str>> {
    let mut restored = Vec::new();
    for (name, role, target) in backup::config_sources(config) {
        let source = directory.join(backup::CONFIG_DIR).join(name);
        if source.is_file() && !target.is_file() {
            std::fs::copy(&source, &target).with_context(|| format!("补回{role} {}", target.display()))?;
            restored.push(role);
        }
    }
    Ok(restored)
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
    /// 对账基准：应靠重放补回的条数（重做没做完的恢复时，仍按头一次恢复动手之前算）
    pub expected: usize,
    /// 补不回的记录编号
    pub missing: Vec<String>,
    /// 备份盘上已经坏了、没装回来的照片等文件：「路径（原因）」
    pub damaged_files: Vec<String>,
    /// 重放计数
    pub replay: ReplayCounts,
}

/// PostgreSQL 版（#44）。
pub mod pg;
