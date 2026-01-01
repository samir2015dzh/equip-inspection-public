//! 一次切换演练（工单 #45 验收：搬数后冒烟通过、回切演练一次）：
//!   ei-smoke --cutover-drill --old-bin <旧的 SQLite 版> --bin <PostgreSQL 版> --sample-dir sample [--keep]
//!
//! 全程按 docs/cutover-postgres.md 的切换步骤走，同一个数据目录、同一对端口，采集端与摆渡一直是同一套：
//!   ① 旧版（SQLite）起全套、种子，一台设备经采集端提交并导入；
//!   ② 停旧版 → 旧版命令行做切换前最后一次备份并校验；升级前备份同时含采集端库（#58：新版 `collector backup run` 只读取快照、不跑迁移）；
//!   ③ 新版 `main pg migrate` 建空库 → `migrate-to-pg --dry-run` → `migrate-to-pg` 搬数并校验；
//!   ④ 起新版：搬来的记录看得到，另一台设备经采集端提交并导入（切换后的新数据）；
//!   ⑤ 回切：新版 `migrate-to-pg rollback-list` 列切换后入账的记录 → 停新版 →
//!      采集端库恢复到升级前备份（#58：新版起来时采集端库已被迁移第 9 版不可逆地换成摘要，旧版程序退回必须配库恢复）→
//!      旧版 `main backup restore <切换前备份> --yes`
//!      （写回切换前的库并重放摆渡归档）→ `migrate-to-pg rollback-verify` 逐条核对 → 起旧版，切换前后两条记录都在；
//!   ⑥ 回切后再切一次：停旧版 → 新建空库再搬 → 起新版跑整套冒烟（与 --local 同一套断言）。
//! 旧版二进制在 CI 里从主线（SQLite 版）现编，见 .github/workflows/verify.yml 的 cutover-drill 任务。

use super::*;

/// 旧版命令行备份后取最新一个备份编号（`main backup list` 第一列，按时间倒序）。
fn latest_backup_id(list_output: &str) -> Option<String> {
    list_output.lines().filter_map(|line| line.split('\t').next()).find(|id| id.contains("-manual")).map(str::to_string)
}

/// `collector backup run` 输出里的备份编号（「采集端库已备份：<编号>（…」）。
fn collector_backup_id(run_output: &str) -> Option<String> {
    run_output.lines().find_map(|line| line.split("采集端库已备份：").nth(1)).and_then(|rest| rest.split('（').next()).map(|id| id.trim().to_string())
}

fn records_page(run: &Run) -> anyhow::Result<String> {
    let mut admin = run.admin_browser()?;
    admin.login("it_admin", AUTHELIA_DEMO_PASSWORD)?;
    Ok(admin.get("/records")?.1)
}

fn logged_in(run: &Run) -> anyhow::Result<Browser> {
    let mut admin = run.admin_browser()?;
    admin.login("it_admin", AUTHELIA_DEMO_PASSWORD)?;
    Ok(admin)
}

/// 搬数：新建空库、迁移、只读演练、正式搬。返回库。
fn move_into_new_database(binary: &Path, root: &Path, ports: (u16, u16), backup_dir: &Path, keep: bool, label: &str) -> anyhow::Result<local_pg::SmokeDb> {
    let database = local_pg::SmokeDb::create(keep)?;
    println!("  新库：{}", database.name());
    let env = local_env(root, ports.0, ports.1, Some(&database.app_url), backup_dir);
    let migrate_url = Some(database.migrate_url.as_str());
    let (ok, log) = run_logged(binary, root, &env, migrate_url, &format!("pg-migrate-{label}"), &["main", "pg", "migrate"])?;
    check(ok, &format!("新版 main pg migrate 建空库（{label}）"))?;
    let _ = log;
    let (ok, log) = run_logged(binary, root, &env, migrate_url, &format!("migrate-to-pg-dry-{label}"), &["main", "migrate-to-pg", "--dry-run"])?;
    check(ok && log.contains("只读演练完成"), &format!("migrate-to-pg --dry-run 读遍旧库、不写新库（{label}）"))?;
    // 半截没搬时新版也起不来：只读演练不登记，这里直接搬
    let (ok, log) = run_logged(binary, root, &env, migrate_url, &format!("migrate-to-pg-{label}"), &["main", "migrate-to-pg"])?;
    if !ok {
        eprintln!("{log}");
    }
    check(ok && log.contains("搬数完成且校验通过"), &format!("migrate-to-pg 搬数并逐表校验通过（{label}）"))?;
    Ok(database)
}

/// 演练全程。
pub(crate) fn cutover_drill(old_binary: &Path, binary: &Path, keep: bool) -> anyhow::Result<()> {
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%S").to_string();
    let root = std::env::current_dir()?.join(".smoke-run").join(format!("cutover-{stamp}"));
    std::fs::create_dir_all(&root)?;
    let backup_dir = root.join("backup");
    let ports = (free_port()?, free_port()?);
    let old_env = local_env(&root, ports.0, ports.1, None, &backup_dir);
    // 采集端库备份放数据目录之外（#58）；只给采集端备份/恢复命令用，其余进程的环境不变
    let mut collector_env = old_env.clone();
    collector_env.push(("COLLECTOR_BACKUP_DIR", root.join("collector-backup").display().to_string()));
    let tag = chrono::Utc::now().format("%H%M%S").to_string();
    let (before, after, after_rollback) = (format!("切换前{tag}"), format!("切换后{tag}"), format!("回切后{tag}"));
    let result = (|| -> anyhow::Result<()> {
        println!("切换① 旧版（SQLite）起全套、种子，一台设备提交");
        let (ok, _) = run_logged(old_binary, &root, &old_env, None, "old-seed", &["main", "seed", &sample_dir().display().to_string()])?;
        check(ok, "旧版种子")?;
        let (old_stack, old_run) = start_processes(old_binary, &root, &old_env, None, ports, true, None)?;
        let admin = logged_in(&old_run)?;
        submit_via_collector(&old_run, &admin, "101-01", &before)?;
        check(true, "旧版收下切换前的一条记录")?;
        println!("切换② 停旧版 → 旧版命令行做切换前最后一次备份并校验");
        drop(old_stack);
        let (ok, log) = run_logged(old_binary, &root, &old_env, None, "old-backup-run", &["main", "backup", "run"])?;
        check(ok, "停机后旧版命令行备份成功")?;
        let _ = log;
        let (_, list) = run_logged(old_binary, &root, &old_env, None, "old-backup-list", &["main", "backup", "list"])?;
        let backup_id = latest_backup_id(&list).ok_or_else(|| anyhow!("旧版备份清单里找不到刚做的备份：{list}"))?;
        let (ok, _) = run_logged(old_binary, &root, &old_env, None, "old-backup-verify", &["main", "backup", "verify", &backup_id, "--full"])?;
        check(ok, &format!("切换前备份 {backup_id} 完整校验通过"))?;
        // 升级前备份必须含采集端库（#58）：新版程序在采集端升级前只读取一致快照，不跑迁移，旧库原样不动
        let (ok, log) = run_logged(binary, &root, &collector_env, None, "collector-backup-run", &["collector", "backup", "run"])?;
        if !ok {
            eprintln!("{log}");
        }
        let collector_backup = collector_backup_id(&log).filter(|_| ok).ok_or_else(|| anyhow!("采集端库升级前备份失败：{log}"))?;
        let (ok, log) = run_logged(binary, &root, &collector_env, None, "collector-backup-verify", &["collector", "backup", "verify", &collector_backup])?;
        check(ok && log.contains("校验通过"), &format!("升级前备份含采集端库 {collector_backup}，校验通过"))?;

        println!("切换③ 新版建空库、只读演练、搬数并校验");
        let database = move_into_new_database(binary, &root, ports, &backup_dir, keep, "first")?;
        let new_env = local_env(&root, ports.0, ports.1, Some(&database.app_url), &backup_dir);
        let migrate_url = Some(database.migrate_url.as_str());
        let (ok, log) = run_logged(binary, &root, &new_env, migrate_url, "migrate-to-pg-again", &["main", "migrate-to-pg"])?;
        check(!ok && log.contains("校验通过"), "已搬过且校验通过的库拒绝再搬")?;

        println!("切换④ 起新版：搬来的记录看得到，切换后再收一条");
        let local_pg = Some((database.app_url.clone(), database.migrate_url.clone()));
        let (new_stack, new_run) = start_processes(binary, &root, &new_env, migrate_url, ports, true, local_pg)?;
        check(records_page(&new_run)?.contains(&before), "新版看得到搬来的切换前记录")?;
        let admin = logged_in(&new_run)?;
        submit_via_collector(&new_run, &admin, "101-02", &after)?;
        check(true, "新版收下切换后的一条记录（经采集端与摆渡）")?;

        println!("切换⑤ 回切：列清单 → 停新版 → 旧版恢复切换前备份并重放 → 逐条核对 → 起旧版");
        let list_file = root.join("rollback-list.txt");
        let list_text = list_file.display().to_string();
        let (ok, log) = run_logged(binary, &root, &new_env, migrate_url, "migrate-to-pg-rollback-list", &["main", "migrate-to-pg", "rollback-list", "--out", &list_text])?;
        let listed = std::fs::read_to_string(&list_file).unwrap_or_default();
        check(ok && log.contains("回切清单已写到") && listed.lines().filter(|l| !l.starts_with('#')).count() >= 1, "rollback-list 列出切换后经摆渡入账的记录")?;
        drop(new_stack);
        // 采集端程序只进不退：退回旧版必须配库恢复（#58）——新版起来时迁移第 9 版已把令牌列不可逆地换成摘要，旧版认不了
        let (ok, log) =
            run_logged(binary, &root, &collector_env, None, "collector-backup-restore", &["collector", "backup", "restore", &collector_backup, "--yes"])?;
        if !ok {
            eprintln!("{log}");
        }
        check(ok && log.contains("采集端库已恢复到备份"), "采集端库恢复到升级前备份（连同 -wal/-shm 一起换掉）")?;
        let (ok, log) = run_logged(old_binary, &root, &old_env, None, "old-restore", &["main", "backup", "restore", &backup_id, "--yes"])?;
        if !ok {
            eprintln!("{log}");
        }
        check(ok && log.contains("已恢复到备份点"), "旧版命令行恢复到切换前备份（含摆渡归档重放）")?;
        let (ok, log) = run_logged(binary, &root, &old_env, None, "migrate-to-pg-rollback-verify", &["main", "migrate-to-pg", "rollback-verify", "--list", &list_text])?;
        if !ok {
            eprintln!("{log}");
        }
        check(ok && log.contains("回切核对通过"), "rollback-verify：切换后入账的记录都回到了旧库")?;
        let (old_stack, old_run) = start_processes(old_binary, &root, &old_env, None, ports, true, None)?;
        let records = records_page(&old_run)?;
        check(records.contains(&before) && records.contains(&after), "回切后旧版里切换前、切换后两条记录都在")?;
        let admin = logged_in(&old_run)?;
        submit_via_collector(&old_run, &admin, "201-01", &after_rollback)?;
        check(true, "回切后旧版照常收数据")?;
        drop(old_stack);
        drop(database);

        println!("切换⑥ 回切后再切一次：新建空库再搬，起新版跑整套冒烟");
        let database = move_into_new_database(binary, &root, ports, &backup_dir, keep, "second")?;
        let new_env = local_env(&root, ports.0, ports.1, Some(&database.app_url), &backup_dir);
        let migrate_url = Some(database.migrate_url.as_str());
        let local_pg = Some((database.app_url.clone(), database.migrate_url.clone()));
        let (new_stack, new_run) = start_processes(binary, &root, &new_env, migrate_url, ports, true, local_pg)?;
        let records = records_page(&new_run)?;
        check(records.contains(&before) && records.contains(&after) && records.contains(&after_rollback), "再切后三条记录都在新版里")?;
        let smoke = run_scenario(&new_run).and_then(|_| check_roles(&new_run)).and_then(|_| check_gate(&new_run)).and_then(|_| check_backup(&new_run).map(|_| ()));
        if smoke.is_err() {
            dump_logs(&new_stack);
        }
        smoke?;
        drop(new_stack);
        drop(database);
        Ok(())
    })();
    if result.is_err() {
        for name in ["collector-backup-run", "collector-backup-restore", "old-restore", "migrate-to-pg-first", "migrate-to-pg-second", "migrate-to-pg-rollback-verify"] {
            if let Ok(log) = std::fs::read_to_string(root.join(format!("{name}.log"))) {
                eprintln!("---- {name}.log（末 20 行）----");
                for line in log.lines().rev().take(20).collect::<Vec<_>>().iter().rev() {
                    eprintln!("{line}");
                }
            }
        }
    } else if !keep {
        let _ = std::fs::remove_dir_all(&root);
    }
    result
}
