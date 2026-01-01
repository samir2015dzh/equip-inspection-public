# -*- coding: utf-8 -*-
"""采集端（外网）后台进程：切分封包 + 心跳 + 配置包接收 + 例行清理。

在双端架构里的位置：
    手机 → 采集端网页（collector/app.py，只收妥、入队）→【本进程：切分封包 → 摆渡 outbox】→ 模拟摆渡 → 主系统
网页进程（可能是多个 gunicorn 进程）只做「收下 → 照片落盘 → 记录 + 登记任务」；耗时的加密打包都在这里做，
所以交班高峰时提交接口的响应时间不受打包速度影响，积压只体现为队列变长（队列页可见，工单 #2 范围 1）。

切分封包（工单 #8 第 5 条）：
  每条记录（一次点检提交、一次追加异常补充上报或一次免检申报）一个打包任务；本进程一次取一批，按「条数 / 体积」双阈值封成若干个摆渡包：
    - 一包最多 BATCH_MAX_RECORDS 条（默认 20）、估算体积最多 BATCH_MAX_BYTES（默认 50 MB），先到先封；
    - 单条估算体积达到 LARGE_RECORD_BYTES（默认 10 MB，即带了大照片）的独立成包；
    - 不凑满等待：队列里有多少就封多少，平时一条也立即封，高峰期几百条拆成若干个几十 MB 的包，不会出现 GB 级巨包。
  包里每条记录带 submission_uuid（工单 #8 第 3 条），主系统逐条去重。所以这里的各步都可重复执行：
  包写进 outbox 之后才删暂存照片、才把任务记完成；中途中断重跑会把同一条记录再封一次，主系统认出重复、只入账一次；
  暂存目录已不在的提交说明上次已经封包成功，直接记完成。

心跳（工单 #8 第 4 条）：每 HEARTBEAT_SECONDS（默认 300 秒，即 5 分钟）向 outbox 投一个心跳包，没有点检数据也发。
  内容：采集端此刻时间、积压条数、最早一条还没封包的记录的收到时刻、最近一次应用的配置包的生成时刻（主系统时钟）
  与应用时刻（采集端时钟）。主系统据此判断链路是否中断、哪个时刻之前的数据已全部送出（漏检判定挂起的依据），
  并比对双端时钟（main/ferry_link.py）。

每端只运行一个本进程（docker-compose 里一个 collector-worker 服务）。启动时把上次中断在「处理中」的任务放回
待处理续跑。

用法：python -m collector.worker [--until-idle]
  --until-idle  处理完当前所有任务就退出（测试、压测收尾用）
环境变量（括号内为默认值）：
  COLLECTOR_CONFIG_POLL_SECONDS（5）配置包轮询间隔秒数
  COLLECTOR_HEARTBEAT_SECONDS（300）心跳间隔秒数，工单要求 5–10 分钟
  COLLECTOR_BATCH_MAX_RECORDS（20）、COLLECTOR_BATCH_MAX_MB（50）、COLLECTOR_LARGE_RECORD_MB（10）切分封包阈值
  以及 collector/local_store.py 的目录变量。
"""
import base64
import json
import os
import shutil
import sys
import time
from datetime import datetime

from collector import abuse_guard, local_store
from collector.local_store import (PACKAGE_TASK_KINDS, SPOOLED_TASK_KINDS, TASK_PACKAGE_SUBMISSION,
                                   task_received_at, task_record_uuid)
from common.business_calendar import factory_now
from common.ferry_package import (KIND_BATCH, KIND_EXCEPTION, KIND_HEARTBEAT, KIND_SUBMISSION, KIND_SUPPLEMENT,
                                  build_package,
                                  read_passphrase_from_env, write_package_atomically)
from common.task_queue import (STATE_FAILED, STATE_PENDING, STATE_RUNNING, claim_batch, mark_done, mark_failed,
                               purge_finished, recover_interrupted)

CONFIG_POLL_SECONDS = int(os.environ.get("COLLECTOR_CONFIG_POLL_SECONDS", "5"))
# 心跳间隔（秒）：工单 #8 第 4 条要求 5–10 分钟一次，默认 5 分钟；主系统默认 30 分钟没收到才告警
HEARTBEAT_SECONDS = int(os.environ.get("COLLECTOR_HEARTBEAT_SECONDS", "300"))
# 切分封包阈值（工单 #8 第 5 条默认：单包 ≤50 MB 或 ≤20 条即封包，大照片单条独立成包）
BATCH_MAX_RECORDS = int(os.environ.get("COLLECTOR_BATCH_MAX_RECORDS", "20"))
_BYTES_PER_MB = 1024 * 1024
BATCH_MAX_BYTES = int(float(os.environ.get("COLLECTOR_BATCH_MAX_MB", "50")) * _BYTES_PER_MB)
# 单条记录估算体积达到这个值（带了大照片）就独立成包：手机原图单张 3–10 MB，带两三张的一条就有 10–30 MB
LARGE_RECORD_BYTES = int(float(os.environ.get("COLLECTOR_LARGE_RECORD_MB", "10")) * _BYTES_PER_MB)
# 照片在包里是 base64 文本，体积约为原图的 4/3；再加上加密（Fernet 本身也是 base64）约再乘 4/3
_PACKAGE_INFLATION = (4 / 3) * (4 / 3)
# 队列空闲时的轮询间隔（秒）：新提交最多等这么久就开始打包
IDLE_SLEEP_SECONDS = 0.5
# 例行清理间隔（秒）：清已完成的旧任务记录、清无主暂存目录、清 2 天前的表单打开记录与本机记录、修剪配置包归档、
# 清防滥用的过期计数与留痕（工单 #9）
HOUSEKEEPING_SECONDS = 600
# 暂存目录在库里找不到对应提交、且超过这个时长没动过，判为无主（提交入库失败后没删干净的残留），可以删
ORPHAN_SPOOL_SECONDS = 3600


class _RecordAlreadyPackaged(Exception):
    """暂存目录已不在：这条提交上次已经封包成功（包写进 outbox 后才删暂存），本次直接记完成。"""


def _load_spooled_photo(spool_dir, photo):
    """把暂存区里的照片读回来，换成摆渡包里的格式（base64）。"""
    if not photo:
        return None
    with open(os.path.join(spool_dir, photo["spool_file"]), "rb") as handle:
        data = handle.read()
    return {"data_b64": base64.b64encode(data).decode("ascii"), "ext": photo["ext"]}


def _record_of(task):
    """把一个打包任务还原成包里的一条记录 {record_kind, submission_uuid, content}，附带估算体积与收到时刻。"""
    payload = task["payload"]
    submission_uuid = task_record_uuid(payload)
    if task["kind"] in SPOOLED_TASK_KINDS:
        # 点检提交与补充上报（工单 #9）的照片在暂存区：读回来放进记录
        spool_dir = local_store.spool_path(submission_uuid)
        if not os.path.isdir(spool_dir):
            raise _RecordAlreadyPackaged()
        content = dict(payload["content"])
        content["plate_photo"] = _load_spooled_photo(spool_dir, content.get("plate_photo"))
        # 故障照第 2、3 张（工单 #12 第 6 条）在 fault_photos_extra；老任务没有这个键，原样不加
        content["results"] = [dict(result, fault_photo=_load_spooled_photo(spool_dir, result.get("fault_photo")),
                                   **({"fault_photos_extra": [_load_spooled_photo(spool_dir, photo)
                                                              for photo in result["fault_photos_extra"]]}
                                      if result.get("fault_photos_extra") else {}))
                              for result in content["results"]]
        record_kind = KIND_SUBMISSION if task["kind"] == TASK_PACKAGE_SUBMISSION else KIND_SUPPLEMENT
    else:
        content = payload["content"]
        record_kind = KIND_EXCEPTION
    received_at = task_received_at(task["kind"], payload)
    record = {"record_kind": record_kind, "submission_uuid": submission_uuid, "content": content}
    size = len(json.dumps(record, ensure_ascii=False).encode("utf-8")) * (4 / 3)
    return record, int(size), datetime.fromisoformat(received_at)


def plan_batches(sized_records):
    """按双阈值把记录分组（工单 #8 第 5 条）。sized_records：[(记录, 估算包体积, …)]，保持先后顺序。

    返回 [[…], …]：大记录独立成组；其余顺序累加，条数到 BATCH_MAX_RECORDS 或体积将超 BATCH_MAX_BYTES 就另起一组。
    """
    batches, current, current_bytes = [], [], 0
    for entry in sized_records:
        size = entry[1]
        if size >= LARGE_RECORD_BYTES:
            batches.append([entry])
            continue
        if current and (len(current) >= BATCH_MAX_RECORDS or current_bytes + size > BATCH_MAX_BYTES):
            batches.append(current)
            current, current_bytes = [], 0
        current.append(entry)
        current_bytes += size
    if current:
        batches.append(current)
    return batches


def package_pending_records(connection):
    """取一批打包任务，切分封包写进 outbox。返回本次处理（含失败）的任务数；0 表示队列里没有可打包的了。

    一组封包失败（例如 outbox 写不进）只让这一组的任务记失败、退避后自动重试，照片留在暂存区不丢；
    其他组照常封包。
    """
    tasks = claim_batch(connection, PACKAGE_TASK_KINDS, BATCH_MAX_RECORDS * 5)
    sized = []
    for task in tasks:
        try:
            record, size, received_at = _record_of(task)
        except _RecordAlreadyPackaged:
            mark_done(connection, task["id"])
            continue
        except Exception as error:  # noqa: BLE001 —— 照片读不出等：只影响这一条，记失败后重试
            _fail(connection, [task], error)
            continue
        sized.append((record, size, received_at, task))
    passphrase = read_passphrase_from_env()
    for batch in plan_batches(sized):
        try:
            # 包的生成时刻取组里最早一条的收到时刻：文件名按它排序，主系统大体按收到先后导入
            created_at = min(entry[2] for entry in batch)
            _, filename, data = build_package(KIND_BATCH, {"records": [entry[0] for entry in batch]}, passphrase,
                                              created_at=created_at)
            write_package_atomically(local_store.PATHS.ferry_outbox, filename, data)
        except Exception as error:  # noqa: BLE001
            _fail(connection, [entry[3] for entry in batch], error)
            continue
        for record, _, _, task in batch:
            if record["record_kind"] in (KIND_SUBMISSION, KIND_SUPPLEMENT):
                local_store.remove_spool(record["submission_uuid"])
            mark_done(connection, task["id"])
    return len(tasks)


def _fail(connection, tasks, error):
    connection.rollback()
    detail = f"{type(error).__name__}：{error}"
    for task in tasks:
        print(f"[采集端后台] 任务 {task['id']}（{task['kind']} {task['subject']}）第 {task['attempts']} 次失败：{detail}",
              flush=True)
        mark_failed(connection, task, detail)


# ---------------------------------------------------------------- 心跳（工单 #8 第 4 条）

def heartbeat_payload(connection, now):
    """心跳包内容。积压 = 还没封进摆渡包的记录（待处理、处理中、失败待重试）。

    oldest_unpackaged_received_at：最早一条还没封包的记录的收到时刻（没有积压为空）——主系统据此知道
    「在这之前收到的记录都已经送出」，只对这之前的班次下漏检结论。
    """
    backlog, oldest = 0, None
    for row in connection.execute(
            f"SELECT kind, payload_json FROM task_queue WHERE kind IN ({','.join('?' * len(PACKAGE_TASK_KINDS))})"
            " AND state IN (?,?,?)", (*PACKAGE_TASK_KINDS, STATE_PENDING, STATE_RUNNING, STATE_FAILED)):
        payload = json.loads(row["payload_json"])
        received = task_received_at(row["kind"], payload)
        backlog += 1
        if oldest is None or datetime.fromisoformat(received) < datetime.fromisoformat(oldest):
            oldest = received
    failed = connection.execute(
        f"SELECT COUNT(*) AS n FROM task_queue WHERE kind IN ({','.join('?' * len(PACKAGE_TASK_KINDS))}) AND state=?",
        (*PACKAGE_TASK_KINDS, STATE_FAILED)).fetchone()["n"]
    meta = {row["key"]: row["value"] for row in connection.execute("SELECT key, value FROM config_meta")}
    return {"sent_at": now.isoformat(), "backlog": backlog, "failed": failed,
            "oldest_unpackaged_received_at": oldest,
            "config_generated_at": meta.get("generated_at"), "config_applied_at": meta.get("applied_at")}


def send_heartbeat(connection, now=None):
    """投递一个心跳包到 outbox，返回文件名。"""
    now = now or factory_now()
    _, filename, data = build_package(KIND_HEARTBEAT, heartbeat_payload(connection, now), read_passphrase_from_env(),
                                      created_at=now)
    write_package_atomically(local_store.PATHS.ferry_outbox, filename, data)
    return filename


# ---------------------------------------------------------------- 例行清理

def clean_orphan_spools(connection):
    """删掉无主暂存目录：写了一半的 .part 目录，或库里没有对应提交的目录（入库失败后没删干净），且已闲置 1 小时以上。

    库里有记录的暂存目录一律不动——那是还在排队或打包失败待重试的数据，删了就丢照片。
    """
    removed = 0
    now = time.time()
    for name in os.listdir(local_store.PATHS.spool_dir):
        path = os.path.join(local_store.PATHS.spool_dir, name)
        if now - os.path.getmtime(path) < ORPHAN_SPOOL_SECONDS:
            continue
        submission_uuid = name[:-len(".part")] if name.endswith(".part") else name
        if name.endswith(".part") or not local_store.spool_owner_known(connection, submission_uuid):
            shutil.rmtree(path, ignore_errors=True)
            removed += 1
            print(f"[采集端后台] 清理无主暂存目录 {name}", flush=True)
    return removed


def run_housekeeping(connection):
    purge_finished(connection)
    clean_orphan_spools(connection)
    now = factory_now()
    local_store.purge_old_form_opens(connection, now)
    local_store.purge_old_local_records(connection, now)
    local_store.prune_config_archives()
    abuse_guard.purge(connection, now)  # 工单 #9：限流计数、过期滑块题目与凭证、30 天前的留痕


def run_until_idle(connection=None):
    """先收配置包，再把队列里当前可打包的记录全部封包。返回处理的任务数（测试与压测收尾用）。"""
    own = connection is None
    connection = connection or local_store.connect()
    try:
        local_store.import_config_inbox()
        total = 0
        while True:
            processed = package_pending_records(connection)
            if not processed:
                return total
            total += processed
    finally:
        if own:
            connection.close()


def main(argv):
    local_store.initialize()
    read_passphrase_from_env()  # 口令没配就立即报错退出，不要等到第一个任务才失败
    connection = local_store.connect()
    if "--until-idle" in argv:
        print(f"[采集端后台] 处理任务 {run_until_idle(connection)} 个", flush=True)
        return 0
    resumed = recover_interrupted(connection)
    print(f"[采集端后台] 启动；上次中断的任务放回队列 {resumed} 个", flush=True)
    next_config_poll = next_housekeeping = next_heartbeat = 0.0
    while True:
        now = time.monotonic()
        if now >= next_config_poll:
            try:
                local_store.import_config_inbox()
            except Exception as error:  # noqa: BLE001 —— 后台进程不能因一次异常退出
                print(f"[采集端后台] 配置包接收异常：{error}", flush=True)
            next_config_poll = now + CONFIG_POLL_SECONDS
        if now >= next_housekeeping:
            try:
                run_housekeeping(connection)
            except Exception as error:  # noqa: BLE001
                connection.rollback()
                print(f"[采集端后台] 例行清理异常：{error}", flush=True)
            next_housekeeping = now + HOUSEKEEPING_SECONDS
        try:
            processed = package_pending_records(connection)
        except Exception as error:  # noqa: BLE001 —— 例如数据库一时被锁：稍后再取
            print(f"[采集端后台] 取任务异常：{error}", flush=True)
            processed = 0
        # 心跳放在封包之后：心跳里报的积压是这一轮封包之后真实还剩的
        if now >= next_heartbeat:
            try:
                send_heartbeat(connection)
            except Exception as error:  # noqa: BLE001
                print(f"[采集端后台] 心跳投递异常：{error}", flush=True)
            next_heartbeat = now + HEARTBEAT_SECONDS
        if not processed:
            time.sleep(IDLE_SLEEP_SECONDS)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
