# -*- coding: utf-8 -*-
"""数据恢复与恢复后摆渡包重放（主系统，内网）——工单 #7 第 4、5、7 条。

在双端架构里的位置：
    管理员在「备份与恢复」页选一个备份点、二次确认 → 网页登记恢复请求 → 主系统后台进程执行本模块的 restore_backup：
    校验备份点 → 页面进入「恢复中」维护状态（除健康检查与备份页外暂停服务，防止恢复途中有人写入）→
    恢复前自动再备份一份当前状态（防误恢复把现状冲掉）→ 主库与照片指纹库整体换回备份点 → 照片等文件换回备份点 →
    主库里补写审计与通知 → 重放「已导入归档目录」里晚于备份点的摆渡包，补回备份点之后从外网导入的数据 →
    重新下发采集端配置 → 解除维护状态。全程（谁、何时、恢复到哪个备份点、重放对账）记进恢复留痕。
命令行在新机器/干净环境上恢复也走同一个函数（python -m main.backup restore，见 main/backup.py）。

重放（工单 #7 第 7 条）：
  - 已导入的摆渡包在「已导入归档目录」（数据目录下 ferry-imported/）里保留 7–14 天（备份设置页可配，默认 14 天），
    归档时刻记在文件修改时间上（main/ferry_import.py archive_imported_package）；
  - 恢复到备份点 T 后，把归档里归档时刻不早于 T 的包按原样重新走一遍导入。工单 #8 起一个包可装多条记录，
    主库按每条记录的编号（submission_uuid）逐条去重，已在库的只记「重复」，不会重复入账；
  - 重放结果与对账都按「条」计（包只计候选个数）：恢复前先从当前主库记下「T 之后入账、备份点里还没有」的记录编号，
    重放后逐条核对是否都已回到主库，
    补不回的（超出归档保留期、或备份点时还没有对应设备等原因被拒收）列进恢复留痕与通知，需要人工处理。
  - 备份点之后在主系统上直接做的操作（新建设备、作废标签、改模板、复核结论等）不在摆渡包里，恢复后会回到备份点时的状态，
    需人工重做——恢复确认页上会写明。

恢复方式：两个库用 SQLite 在线备份接口原地写回（文件不换，后台进程与网页已打开的连接照常可用）；
照片与汇总包恢复成与备份点完全一致，作废令牌拦截区只补回缺的（拦截包尚未入账，不能因恢复丢掉）。
会话签名密钥只在本机没有时才从备份里补回——同机恢复保留现有密钥，管理员不会因恢复被踢出登录。
"""
import os
import shutil
import sqlite3
import time

from common.sqlite_support import LOCK_WAIT_SECONDS, enable_wal_mode
from common.task_queue import PRIORITY_HIGH, enqueue, has_open_task, process_available
from main import backup, database
from main.database import PATHS, now_text, record_audit

# 恢复中的维护标记文件：存在时网页除健康检查、静态文件与备份页外一律显示「正在恢复数据」（main/app.py）
MAINTENANCE_FLAG_FILE = "RESTORE_IN_PROGRESS"
NOTICE_RESTORED = "数据恢复"
ORIGINALS_SUBDIR = "originals"   # 照片原图归档区（工单 #2：只读保存），恢复后同样设为只读


# ---------------------------------------------------------------- 维护状态

def maintenance_flag_file():
    return os.path.join(PATHS.data_dir, MAINTENANCE_FLAG_FILE)


def set_maintenance_flag(text):
    os.makedirs(PATHS.data_dir, exist_ok=True)
    with open(maintenance_flag_file(), "w", encoding="utf-8") as handle:
        handle.write(text)


def clear_maintenance_flag():
    try:
        os.remove(maintenance_flag_file())
    except FileNotFoundError:
        pass


def maintenance_message():
    """正在恢复时返回说明文字，否则 None。网页每个请求都会看一下，所以只查文件是否存在。"""
    try:
        with open(maintenance_flag_file(), encoding="utf-8") as handle:
            return handle.read() or "正在恢复数据"
    except FileNotFoundError:
        return None


# ---------------------------------------------------------------- 已导入归档

def archived_packages(since_epoch=None):
    """已导入归档目录里的包：[(文件名, 归档时刻)]，按归档时刻排序；since_epoch 给了只要不早于它的。"""
    found = []
    for filename in os.listdir(PATHS.imported_dir) if os.path.isdir(PATHS.imported_dir) else ():
        if not filename.endswith(".pkg"):
            continue
        archived_at = os.path.getmtime(os.path.join(PATHS.imported_dir, filename))
        if since_epoch is None or archived_at >= since_epoch:
            found.append((filename, archived_at))
    return sorted(found, key=lambda item: (item[1], item[0]))


def purge_expired_archives(_connection=None):
    """删除超过保留天数的已导入归档包（工单 #7 第 7 条：保留 7–14 天、可配置）。由后台进程的轮换清理调用。"""
    days = backup.load_settings().archive_retention_days
    cutoff = time.time() - days * 86400
    removed = 0
    for filename, archived_at in archived_packages():
        if archived_at < cutoff:
            try:
                os.remove(os.path.join(PATHS.imported_dir, filename))
                removed += 1
            except OSError as error:
                print(f"[主系统后台] 删除过期归档包 {filename} 失败：{error}", flush=True)
    if removed:
        print(f"[主系统后台] 删除超过 {days} 天的已导入归档包 {removed} 个", flush=True)
    return removed


def archive_coverage():
    """归档最早能补回到什么时候（页面上提醒「恢复太早的备份点，中间有一段补不回来」用）：最早归档时刻或 None。"""
    packages = archived_packages()
    return packages[0][1] if packages else None


# 已入账记录所在的业务表：点检提交与免检申报，记录编号列为 submission_uuid（工单 #8 前叫 pkg_id）
_RECORD_TABLES = ("submissions", "shift_exceptions")


def _recorded_uuids(connection):
    """库里已入账的全部记录编号。兼容工单 #8 之前的备份点（列名还是 pkg_id，那时一包一条，包编号就是记录编号）。"""
    uuids = set()
    for table in _RECORD_TABLES:
        columns = {row[1] for row in connection.execute(f"PRAGMA table_info({table})")}
        column = "submission_uuid" if "submission_uuid" in columns else "pkg_id" if "pkg_id" in columns else None
        if column:
            uuids.update(row[0] for row in connection.execute(f"SELECT {column} FROM {table} WHERE {column} IS NOT NULL"))
    return uuids


def imported_after(started_at_text, snapshot_database):
    """对账基准：当前主库里在备份点之后经摆渡入账、而备份点里还没有的记录编号（工单 #8 起按条，不再按包）。

    导入时间只记到秒，与备份点同一秒入账的记录可能已在备份里，所以再减去备份点主库里已有的记录，得到的就是恢复后真正要靠重放补回的。
    """
    if not os.path.isfile(PATHS.database_file):
        return set()
    connection = database.connect()
    try:
        live = {row[0] for row in connection.execute(
            "SELECT DISTINCT submission_uuid FROM ferry_records WHERE result='imported' AND processed_at>=?",
            (started_at_text,))}
    finally:
        connection.close()
    snapshot = sqlite3.connect(backup.read_only_uri(snapshot_database), uri=True)
    try:
        return live - _recorded_uuids(snapshot)
    finally:
        snapshot.close()


# ---------------------------------------------------------------- 恢复各部分

def restore_database(source, target):
    """把快照库原地写回运行中的库（SQLite 在线备份接口：文件不换，已打开的连接照常可用），写回后恢复 WAL 模式。"""
    os.makedirs(os.path.dirname(os.path.abspath(target)), exist_ok=True)
    source_connection = sqlite3.connect(backup.read_only_uri(source), uri=True)
    target_connection = sqlite3.connect(target, timeout=LOCK_WAIT_SECONDS)
    try:
        source_connection.backup(target_connection)
        enable_wal_mode(target_connection)
    finally:
        target_connection.close()
        source_connection.close()


def restore_tree(ops, location, base, entries, mode):
    """把一个文件目录恢复成备份点的样子。返回 (补回/替换的文件数, 删除的多余文件数)。

    已在原位且内容一致（大小 + SHA-256，有哈希缓存）的文件不动；不一致或缺的从备份目录内容区复制回来。
    mode 为 mirror 时删掉备份点里没有的文件；add_only 只补不删。
    """
    wanted = {}
    restored = removed = 0
    for entry in entries:
        target = os.path.join(base, *entry["path"].split("/"))
        wanted[os.path.abspath(target)] = entry
        if os.path.isfile(target) and os.path.getsize(target) == entry["size"] and \
                backup.cached_sha256(ops, target)[0] == entry["sha256"]:
            continue
        source = backup.object_path(location, entry["sha256"])
        os.makedirs(os.path.dirname(target), exist_ok=True)
        temporary = f"{target}.{os.getpid()}.restore"
        shutil.copyfile(source, temporary)
        backup.remove_path(target)  # 原图是只读文件：先去掉只读再删，Windows 上才替换得了
        os.replace(temporary, target)
        if entry["path"].split("/")[0] == ORIGINALS_SUBDIR:
            os.chmod(target, 0o444)  # 原图恢复后照样只读（工单 #2）
        restored += 1
    if mode == backup.RESTORE_MIRROR:
        for _relative, full in backup.walk_files(base):
            if os.path.abspath(full) not in wanted:
                backup.remove_path(full)
                removed += 1
    ops.commit()  # 哈希缓存
    return restored, removed


def _restore_config(directory):
    """系统配置：会话签名密钥本机没有时才补回（同机恢复保留现有密钥，不把在线的管理员踢出登录）。"""
    restored = []
    for name, role, target in backup.config_sources():
        source = os.path.join(directory, backup.CONFIG_DIR, name)
        if os.path.isfile(source) and not os.path.isfile(target):
            shutil.copyfile(source, target)
            restored.append(role)
    return restored


def replay_archived_packages(since_epoch):
    """重放归档时刻不早于 since_epoch 的已导入包：复制进待处理区并排进导入队列，当场处理完。

    返回 candidates（候选包个数）与各结果的记录条数（imported / duplicate / rejected / held，按 ferry_records 逐条计；
    整包读不开被拒的，一个包记 1 条拒收）。只处理高优先级任务（导入），照片压缩等交给后台进程的常规循环。
    主库按记录编号逐条去重，已在库的只记「重复」（工单 #8 第 3 条）。
    """
    from main.ferry_import import TASK_IMPORT_PACKAGE, task_handlers  # 延迟导入：ferry_import 依赖较多
    counts = {"candidates": 0, "imported": 0, "duplicate": 0, "rejected": 0, "held": 0}
    connection = database.connect()
    try:
        first_new_row = connection.execute("SELECT COALESCE(MAX(id), 0) FROM ferry_records").fetchone()[0]
        package_results = []
        os.makedirs(PATHS.import_staging_dir, exist_ok=True)
        for filename, _archived_at in archived_packages(since_epoch):
            shutil.copyfile(os.path.join(PATHS.imported_dir, filename),
                            os.path.join(PATHS.import_staging_dir, filename))
            if not has_open_task(connection, TASK_IMPORT_PACKAGE, filename):
                enqueue(connection, TASK_IMPORT_PACKAGE, {"filename": filename}, priority=PRIORITY_HIGH, subject=filename)
            counts["candidates"] += 1
        connection.commit()

        process_available(connection, task_handlers(package_results.append), max_priority=PRIORITY_HIGH,
                          log_prefix="[恢复重放]")
        for result, number in connection.execute(
                "SELECT result, COUNT(*) FROM ferry_records WHERE id>? GROUP BY result", (first_new_row,)):
            counts[result] = counts.get(result, 0) + number
        # 整包读不开（格式、完整性、解密不过）的包没有逐条结果：多出来的包级拒收各记 1 条
        packages_with_rows = connection.execute(
            "SELECT COUNT(DISTINCT filename) FROM ferry_records WHERE id>?", (first_new_row,)).fetchone()[0]
        counts["rejected"] += max(0, len(package_results) - packages_with_rows)
    finally:
        connection.close()
    return counts


# ---------------------------------------------------------------- 恢复主流程

def _log(ops, restore_id, **fields):
    columns = ", ".join(f"{key}=?" for key in fields)
    ops.execute(f"UPDATE restore_log SET {columns} WHERE id=?", (*fields.values(), restore_id))
    ops.commit()


def restore_backup(backup_id, actor, request_id=None):
    """把主系统恢复到一个备份点，返回 {"ok", "summary", 以及对账数字}。失败不抛异常（原因写进返回值与留痕）。"""
    backup.sync_catalog()
    run = backup.find_run(backup_id)
    outcome = {"ok": False, "summary": "", "backup_id": backup_id}
    if run is None or run["state"] != backup.RUN_OK:
        outcome["summary"] = f"备份 {backup_id} 不在可用备份清单里（可能已过期清理或备份目录不对），未恢复"
        return outcome
    location = run["location"]
    directory = backup.snapshot_dir(location, backup_id)
    ops = backup.connect_ops()
    ops.execute("INSERT INTO restore_log(request_id, backup_id, backup_started_at, requested_by, started_at, state) "
                "VALUES (?,?,?,?,?,?)", (request_id, backup_id, run["started_at"], actor, now_text(), "running"))
    restore_id = ops.execute("SELECT last_insert_rowid()").fetchone()[0]
    ops.commit()
    stage = "校验备份点"
    try:
        problems = backup.verify_snapshot(directory, location)
        if problems:
            raise backup.BackupError("备份点校验不通过：" + "；".join(problems))
        manifest = backup.read_manifest(directory)
        since_epoch = manifest["started_epoch"]

        stage = "记录对账基准"
        expected = imported_after(manifest["started_at"], os.path.join(directory, "main.db"))
        _log(ops, restore_id, expected_replay=len(expected))

        set_maintenance_flag(f"正在把数据恢复到备份点 {backup_id}（{manifest['started_at'][:16]}），完成后自动恢复服务")
        stage = "恢复前自动备份"
        safety_note = ""
        if os.path.isfile(PATHS.database_file):
            ok, safety_id, detail = backup.create_backup(backup.TRIGGER_PRE_RESTORE, actor, prune=False)
            if not ok:
                raise backup.BackupError(f"恢复前自动备份失败，为免冲掉现状没有恢复：{detail}")
            _log(ops, restore_id, safety_backup_id=safety_id)
            safety_note = f"恢复前自动备份为 {safety_id}"
        else:
            safety_note = "本机原本没有数据（干净环境），无需恢复前备份"

        stage = "恢复数据库"
        for name, _role, target in backup.database_sources():
            restore_database(os.path.join(directory, name), target)
        stage = "恢复系统配置"
        config_restored = _restore_config(directory)
        stage = "恢复照片等文件"
        entries_by_tree = {}
        for entry in backup.read_tree_entries(directory):
            entries_by_tree.setdefault(entry["tree"], []).append(entry)
        file_notes = []
        for tree, base, default_mode in backup.file_trees():
            mode = manifest.get("trees", {}).get(tree, {}).get("restore", default_mode)
            restored, removed = restore_tree(ops, location, base, entries_by_tree.get(tree, []), mode)
            file_notes.append(f"{tree} 补回 {restored} 个、删除多余 {removed} 个")

        stage = "写审计与通知"
        database.initialize()  # 备份点若早于某次表结构升级，补齐新表/新列
        connection = database.connect()
        try:
            record_audit(connection, actor, "恢复数据",
                         f"恢复到备份点 {backup_id}（{manifest['started_at'][:19]}，落点 {location}）；{safety_note}")
            connection.commit()
        finally:
            connection.close()

        stage = "重放摆渡包"
        counts = replay_archived_packages(since_epoch)
        connection = database.connect()
        try:
            present = _recorded_uuids(connection)
            missing = sorted(expected - present)
            stage = "重新下发采集端配置"
            from main.config_publish import publish_collector_config
            publish_collector_config(connection)
            connection.commit()
        finally:
            connection.close()

        summary = (f"已恢复到备份点 {backup_id}（{manifest['started_at'][:16]}）。{safety_note}。"
                   f"文件：{'；'.join(file_notes)}。"
                   + (f"补回系统配置：{'、'.join(config_restored)}。" if config_restored else "")
                   + f"摆渡包重放：归档中晚于备份点的包 {counts['candidates']} 个，按条：新导入 {counts['imported']}、"
                   f"已在库重复 {counts['duplicate']}、拒收 {counts['rejected']}、拦截 {counts['held']}；"
                   f"对账：恢复前备份点之后入账的 {len(expected)} 条记录，"
                   + ("全部已回到主库。" if not missing else
                      f"{len(missing)} 条没能补回（记录编号 {'、'.join(missing[:20])}{' 等' if len(missing) > 20 else ''}），"
                      f"需人工处理。")
                   + "备份点之后在主系统上直接做的改动（新建设备、作废标签、改模板、复核等）已回到备份点时的状态，请核对后重做。")
        _log(ops, restore_id, state="ok", finished_at=now_text(), replay_candidates=counts["candidates"],
             replay_imported=counts["imported"], replay_duplicate=counts["duplicate"],
             replay_rejected=counts["rejected"], replay_held=counts["held"], replay_missing=len(missing),
             detail=summary[:4000])
        backup.notify_main(NOTICE_RESTORED, f"数据已恢复到备份点 {backup_id}",
                            summary, dedupe_key=f"恢复:{restore_id}:{backup_id}")
        outcome.update(ok=True, summary=summary, expected=len(expected), missing=missing, **counts)
        print(f"[恢复] {summary}", flush=True)
    except Exception as error:  # noqa: BLE001 —— 任何失败都要留痕、解除维护状态，不能让后台进程退出
        reason = str(error) if isinstance(error, backup.BackupError) else f"{type(error).__name__}：{error}"
        summary = f"恢复到备份点 {backup_id} 失败（{stage}）：{reason}"
        if stage not in ("校验备份点", "记录对账基准", "恢复前自动备份"):
            summary += "。数据可能只恢复了一部分，请从清单里的「恢复前自动备份」恢复回恢复前的状态，或重新恢复"
        _log(ops, restore_id, state="failed", finished_at=now_text(), detail=summary[:4000])
        print(f"[恢复] {summary}", flush=True)
        try:
            backup.notify_main(backup.NOTICE_BACKUP_FAILED, "数据恢复失败", summary,
                                dedupe_key=f"恢复:{restore_id}:{backup_id}")
        except Exception as notify_error:  # noqa: BLE001 —— 主库本身坏了时通知也写不进，留痕里已有
            print(f"[恢复] 失败通知写不进主库：{notify_error}", flush=True)
        outcome["summary"] = summary
    finally:
        ops.close()
        clear_maintenance_flag()
    return outcome
