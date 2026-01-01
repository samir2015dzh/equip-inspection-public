# -*- coding: utf-8 -*-
"""持久化任务队列（采集端与主系统共用）：库表 + 后台进程，不引入 Redis/RabbitMQ 等中间件（工单 #2 范围 1）。

在双端架构里的位置：
  - 采集端（外网）：提交接口只做「收下 → 照片落盘 → 记一条任务」就返回；打包加密、放进摆渡 outbox
    由采集端后台进程（collector/worker.py）从本队列里取任务完成。
  - 主系统（内网）：后台进程（main/worker.py）把摆渡收件箱里的包登记成「导入」任务，导入后再为每张照片登记
    低优先级的「照片处理」任务（压缩工作副本、指纹、EXIF 核对、查重）。网页请求线程从不做这些重活。

任务表放在各端自己的业务库里（采集端 collector.db、主系统 main.db），所以「写业务数据 + 登记任务」可以在
同一个事务里提交：要么都成功，要么都不发生，不会出现「数据存了但没人处理」或「任务指向不存在的数据」。

任务状态（全部落盘，进程重启不丢）：
  pending  待处理（含失败后等待重试的；available_at 之前不会被取走）
  running  处理中（只有一个后台进程在取任务；进程异常退出后，重启时由 recover_interrupted 放回 pending 续跑）
  done     已完成（保留一段时间供排查，之后由 purge_finished 清理）
  failed   连续失败达到上限，停下等人处理：页面上点「重试」放回 pending（任务内容与关联文件都还在，不丢数据）

优先级：数字越小越先处理，同优先级按登记先后（先进先出）。
时间口径：任务表里的时刻一律用 UTC（ISO 格式，字符串可直接比较先后），与本机时区无关。
"""
import json
import sqlite3
from datetime import datetime, timedelta, timezone

# 优先级档位。主系统：导入（含漏检判定所需的数据入库）优先，照片处理垫后（工单 #2 范围 3）。
PRIORITY_HIGH = 10
PRIORITY_NORMAL = 50
PRIORITY_LOW = 90

STATE_PENDING, STATE_RUNNING, STATE_DONE, STATE_FAILED = "pending", "running", "done", "failed"
STATE_NAMES = {STATE_PENDING: "待处理", STATE_RUNNING: "处理中", STATE_DONE: "已完成", STATE_FAILED: "失败待重试"}

# 自动重试：同一任务最多尝试 5 次；第 n 次失败后等 min(5×2^n, 300) 秒再试（5、10、20、40 秒……最长 5 分钟），
# 用来扛过「数据库一时被锁」「磁盘一时写不进」这类暂时性故障。超过 5 次转 failed，等人工点重试。
MAX_ATTEMPTS = 5
_RETRY_BASE_SECONDS = 5
_RETRY_MAX_SECONDS = 300

# 已完成任务保留 7 天供排查，之后清理，避免任务表无限增长。失败任务不自动清理。
KEEP_FINISHED_DAYS = 7

QUEUE_SCHEMA = """
CREATE TABLE IF NOT EXISTS task_queue(
    id INTEGER PRIMARY KEY,
    kind TEXT NOT NULL,                   -- 任务种类，由各端后台进程按种类分派处理函数
    priority INTEGER NOT NULL,            -- 数字越小越先处理
    subject TEXT NOT NULL DEFAULT '',     -- 给人看的处理对象（设备编号、包文件名、照片名），队列页显示用
    payload_json TEXT NOT NULL,           -- 处理所需的参数（JSON）；照片等大文件只存路径，不存内容
    state TEXT NOT NULL DEFAULT 'pending',
    attempts INTEGER NOT NULL DEFAULT 0,  -- 已尝试次数
    enqueued_at TEXT NOT NULL,            -- 登记时刻（UTC），「最老一条等待时长」按它算
    available_at TEXT NOT NULL,           -- 最早可被取走的时刻（UTC），失败退避用
    started_at TEXT, finished_at TEXT,
    last_error TEXT                       -- 最近一次失败的原因
);
CREATE INDEX IF NOT EXISTS idx_task_queue_pick ON task_queue(state, priority, available_at, id);
"""


def utc_now():
    return datetime.now(timezone.utc)


def _utc_text(moment):
    return moment.astimezone(timezone.utc).isoformat(timespec="milliseconds")


def enqueue(connection, kind, payload, priority=PRIORITY_NORMAL, subject=""):
    """登记一个任务。不提交事务：由调用方与业务数据一起提交（见文件头「同一个事务」）。返回任务编号。"""
    now = _utc_text(utc_now())
    cursor = connection.execute(
        "INSERT INTO task_queue(kind, priority, subject, payload_json, enqueued_at, available_at) VALUES (?,?,?,?,?,?)",
        (kind, priority, subject[:200], json.dumps(payload, ensure_ascii=False), now, now))
    return cursor.lastrowid


def has_open_task(connection, kind, subject):
    """同一对象是否已有未了结（待处理/处理中/失败待重试）的同类任务，用于避免重复登记。"""
    return connection.execute(
        "SELECT 1 FROM task_queue WHERE kind=? AND subject=? AND state IN (?,?,?) LIMIT 1",
        (kind, subject, STATE_PENDING, STATE_RUNNING, STATE_FAILED)).fetchone() is not None


def claim_next(connection, max_priority=None):
    """取走下一个可处理的任务并标为处理中，返回任务行（dict），没有返回 None。

    用 BEGIN IMMEDIATE 立即拿写锁再查再改，保证即使误开了两个后台进程，同一任务也不会被取走两次。
    max_priority 给定时只取优先级数字不大于它的任务（例如只处理高优先级）。
    """
    now = _utc_text(utc_now())
    connection.commit()  # 结束调用方可能残留的隐式事务，下面才能显式开写事务
    connection.execute("BEGIN IMMEDIATE")
    try:
        sql = "SELECT * FROM task_queue WHERE state=? AND available_at<=?"
        args = [STATE_PENDING, now]
        if max_priority is not None:
            sql += " AND priority<=?"
            args.append(max_priority)
        row = connection.execute(sql + " ORDER BY priority, id LIMIT 1", args).fetchone()
        if row is None:
            connection.rollback()
            return None
        connection.execute("UPDATE task_queue SET state=?, attempts=attempts+1, started_at=? WHERE id=?",
                           (STATE_RUNNING, now, row["id"]))
        connection.commit()
    except sqlite3.Error:
        connection.rollback()
        raise
    task = dict(row)
    task["attempts"] += 1
    task["payload"] = json.loads(task["payload_json"])
    return task


def claim_batch(connection, kinds, limit):
    """一次取走最多 limit 个指定种类的可处理任务并标为处理中，按优先级、登记先后排序返回（可能为空列表）。

    采集端切分封包用（工单 #8 第 5 条）：几条记录封进同一个摆渡包，任务一起取、一起完成。
    与 claim_next 一样用 BEGIN IMMEDIATE 拿写锁，同一任务不会被取走两次。
    """
    now = _utc_text(utc_now())
    marks = ",".join("?" * len(kinds))
    connection.commit()
    connection.execute("BEGIN IMMEDIATE")
    try:
        rows = connection.execute(
            f"SELECT * FROM task_queue WHERE state=? AND available_at<=? AND kind IN ({marks}) "
            f"ORDER BY priority, id LIMIT ?", [STATE_PENDING, now, *kinds, limit]).fetchall()
        for row in rows:
            connection.execute("UPDATE task_queue SET state=?, attempts=attempts+1, started_at=? WHERE id=?",
                               (STATE_RUNNING, now, row["id"]))
        connection.commit()
    except sqlite3.Error:
        connection.rollback()
        raise
    tasks = []
    for row in rows:
        task = dict(row)
        task["attempts"] += 1
        task["payload"] = json.loads(task["payload_json"])
        tasks.append(task)
    return tasks


def mark_done(connection, task_id):
    connection.execute("UPDATE task_queue SET state=?, finished_at=?, last_error=NULL WHERE id=?",
                       (STATE_DONE, _utc_text(utc_now()), task_id))
    connection.commit()


def mark_failed(connection, task, error_text):
    """记一次失败：未到上限则退避后自动重试，到上限转 failed 等人工重试。任务内容与关联文件原样保留。"""
    attempts = task["attempts"]
    now = utc_now()
    if attempts >= MAX_ATTEMPTS:
        connection.execute("UPDATE task_queue SET state=?, finished_at=?, last_error=? WHERE id=?",
                           (STATE_FAILED, _utc_text(now), error_text[:1000], task["id"]))
    else:
        delay = min(_RETRY_BASE_SECONDS * (2 ** attempts), _RETRY_MAX_SECONDS)
        connection.execute("UPDATE task_queue SET state=?, available_at=?, last_error=? WHERE id=?",
                           (STATE_PENDING, _utc_text(now + timedelta(seconds=delay)), error_text[:1000], task["id"]))
    connection.commit()


def retry_failed(connection, task_id):
    """人工重试一个失败任务：放回待处理、尝试次数清零。返回是否真的放回了（任务不存在或不是失败状态返回 False）。"""
    now = _utc_text(utc_now())
    cursor = connection.execute(
        "UPDATE task_queue SET state=?, attempts=0, available_at=?, finished_at=NULL WHERE id=? AND state=?",
        (STATE_PENDING, now, task_id, STATE_FAILED))
    return cursor.rowcount > 0


def recover_interrupted(connection):
    """后台进程启动时调用：上次进程中断时停在「处理中」的任务放回待处理续跑。返回放回的条数。

    前提：每端只运行一个后台进程（docker-compose 与 run_local.sh 都这样部署）。各处理函数都写成可重复执行
    （见各 worker 的说明），所以中断的任务重跑一遍不会产生重复数据。
    """
    cursor = connection.execute("UPDATE task_queue SET state=?, available_at=? WHERE state=?",
                                (STATE_PENDING, _utc_text(utc_now()), STATE_RUNNING))
    connection.commit()
    return cursor.rowcount


def purge_finished(connection, keep_days=KEEP_FINISHED_DAYS):
    """清理早于 keep_days 天完成的任务记录（只清已完成的，失败任务留着等人处理）。返回清理条数。"""
    cutoff = _utc_text(utc_now() - timedelta(days=keep_days))
    cursor = connection.execute("DELETE FROM task_queue WHERE state=? AND finished_at<?", (STATE_DONE, cutoff))
    connection.commit()
    return cursor.rowcount


def queue_stats(connection, failed_limit=50):
    """队列状态（队列页面与压测脚本用）：各状态条数、最老一条待处理任务的等待秒数、失败列表。"""
    counts = {state: 0 for state in STATE_NAMES}
    for row in connection.execute("SELECT state, COUNT(*) AS n FROM task_queue GROUP BY state"):
        counts[row["state"]] = row["n"]
    by_kind = {}
    for row in connection.execute(
            "SELECT kind, COUNT(*) AS n FROM task_queue WHERE state IN (?,?) GROUP BY kind",
            (STATE_PENDING, STATE_RUNNING)):
        by_kind[row["kind"]] = row["n"]
    oldest = connection.execute("SELECT MIN(enqueued_at) AS t FROM task_queue WHERE state IN (?,?)",
                                (STATE_PENDING, STATE_RUNNING)).fetchone()["t"]
    oldest_wait_seconds = (utc_now() - datetime.fromisoformat(oldest)).total_seconds() if oldest else 0.0
    failed = [dict(row) for row in connection.execute(
        "SELECT id, kind, subject, attempts, enqueued_at, finished_at, last_error FROM task_queue WHERE state=? "
        "ORDER BY id DESC LIMIT ?", (STATE_FAILED, failed_limit))]
    return {"counts": counts, "waiting": counts[STATE_PENDING] + counts[STATE_RUNNING], "by_kind": by_kind,
            "oldest_enqueued_at": oldest, "oldest_wait_seconds": round(oldest_wait_seconds, 1), "failed": failed}


def process_available(connection, handlers, max_tasks=None, max_priority=None, log_prefix="[队列]"):
    """取任务逐个处理，直到没有可处理的任务（或处理够 max_tasks 个）。返回处理（含失败）的任务数。

    handlers：{任务种类: 处理函数(connection, task)}。处理函数在同一个连接上写业务数据、不自己提交：
    正常返回时由 mark_done 把「业务数据 + 任务完成」放在同一个事务里一起提交；抛异常则整体回滚并记一次失败
    （自动退避重试）。照片、包文件这类磁盘动作没法和数据库同事务，所以各处理函数都写成可重复执行。
    未知种类的任务直接记失败，不会被悄悄丢掉。
    """
    processed = 0
    while max_tasks is None or processed < max_tasks:
        task = claim_next(connection, max_priority=max_priority)
        if task is None:
            break
        processed += 1
        handler = handlers.get(task["kind"])
        try:
            if handler is None:
                raise RuntimeError(f"没有处理「{task['kind']}」任务的程序")
            handler(connection, task)
        except Exception as error:  # noqa: BLE001 —— 任何异常都只影响这一个任务，记失败后继续处理下一个
            connection.rollback()
            detail = f"{type(error).__name__}：{error}"
            print(f"{log_prefix} 任务 {task['id']}（{task['kind']} {task['subject']}）第 {task['attempts']} 次失败：{detail}",
                  flush=True)
            mark_failed(connection, task, detail)
            continue
        mark_done(connection, task["id"])
    return processed
