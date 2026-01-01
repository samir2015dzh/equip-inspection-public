# -*- coding: utf-8 -*-
"""单线程瓶颈普查（工单 #13）的一次性测量脚本——只测量、不属于产品代码，产品运行不依赖它。

在双端架构里的位置：测试工具。在一个临时数据目录里用虚构样例数据（seed 的样例模板 + 克隆出的虚构设备
「PROBE-001」起）直接调用业务模块，量出 docs/concurrency-audit.md 里负载推演要用的单条处理耗时：
  1. 照片处理管线：一张 4000×3000 手机原图量级 JPEG 的解码判定、SHA-256、感知哈希、EXIF、压缩工作副本各段耗时；
  2. 摆渡包导入：一个 20 条、每条带一张原图的批量包的导入耗时，以及导入期间主库写锁被占住多久
     （另起一个「探针」连接每 20 毫秒做一次极小的写事务，记下它最长等了多久——这就是同一时刻网页写请求
     会被堵多久）；照片处理任务同样测一遍；
  3. 无照片记录的导入吞吐（条/秒），并用它灌出 N 台设备 × 一个点检月 × 三班的数据；
  4. 在这份数据上量：点检月矩阵导出（请求线程内同步生成）、月度汇总包生成、修订版汇总包生成时的写锁占用；
  5. 备份：首次全量备份与第二次增量备份的耗时（照片文件数、字节数），推算吞吐与每文件开销；
  6. 采集端配置包整体替换（_apply_config）在 1000 台设备时的耗时。

用法（仓库根目录，用仓库的虚拟环境）：
  python scripts/concurrency_probe.py --work-dir <临时目录> [--devices 100] [--backup-photos 100]
临时目录由调用方指定（请放在工作区所在盘），脚本结束不自动删除，便于复查；复查完由调用方删除。
时间口径：所有计时用 time.perf_counter（单调时钟），与本机时区无关；业务时刻一律用厂区时间（显式时区）。
"""
import argparse
import base64
import io
import json
import os
import random
import shutil
import sqlite3
import statistics
import sys
import threading
import time
import uuid
from datetime import datetime, timedelta

REPO_ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), ".."))
sys.path.insert(0, REPO_ROOT)

# 照片规格：与 scripts/load_test.py 相同的 4000×3000 块状噪点 JPEG，逐档降质量直到约 3.5 MB（手机原图量级）
PHOTO_WIDTH, PHOTO_HEIGHT = 4000, 3000
PHOTO_TARGET_BYTES = int(3.5 * 1024 * 1024)
# 无照片记录一个批量包的条数：采集端切分封包的条数上限（collector/worker.py BATCH_MAX_RECORDS 默认 20）
BATCH_RECORDS = 20
# 带照片记录一个批量包的条数：采集端按估算体积封包，单包上限 50 MB、照片在包里膨胀约 16/9 倍，
# 3.5 MB 原图每条约 6.2 MB，所以一包最多 7 条（collector/worker.py plan_batches）
PHOTO_BATCH_RECORDS = 7
# 写锁探针：每隔这么久做一次极小写事务（秒）
PROBE_INTERVAL_SECONDS = 0.02
PASSPHRASE = "probe-only-passphrase"


def setup_environment(work_dir):
    """环境变量必须在导入业务模块之前设好（各模块在导入时读取路径）。"""
    os.makedirs(work_dir, exist_ok=True)
    os.environ.update({
        "MAIN_DATA": os.path.join(work_dir, "main"), "FERRY_INBOX": os.path.join(work_dir, "inbox"),
        "CONFIG_OUTBOX": os.path.join(work_dir, "config-outbox"), "FERRY_PASSPHRASE": PASSPHRASE,
        "COLLECTOR_DATA": os.path.join(work_dir, "collector"), "CONFIG_INBOX": os.path.join(work_dir, "config-inbox"),
        "FERRY_OUTBOX": os.path.join(work_dir, "outbox"), "MAIN_BACKUP_DIR": os.path.join(work_dir, "backup"),
        "TEMP": os.path.join(work_dir, "tmp"), "TMP": os.path.join(work_dir, "tmp"),
    })
    os.makedirs(os.environ["TEMP"], exist_ok=True)


def make_photo(seed_value):
    from PIL import Image
    generator = random.Random(seed_value)
    small = Image.frombytes("RGB", (PHOTO_WIDTH // 4, PHOTO_HEIGHT // 4),
                            generator.randbytes(PHOTO_WIDTH // 4 * PHOTO_HEIGHT // 4 * 3))
    image = small.resize((PHOTO_WIDTH, PHOTO_HEIGHT))
    for quality in (95, 90, 85, 80, 75, 70, 60, 50):
        buffer = io.BytesIO()
        image.save(buffer, "JPEG", quality=quality)
        if buffer.tell() <= PHOTO_TARGET_BYTES * 1.15:
            break
    return buffer.getvalue()


class WriteLockProbe(threading.Thread):
    """另开一个连接反复做极小写事务，记录每次从开始到提交的耗时（= 被别的写事务堵住的时间 + 自身提交）。"""

    def __init__(self, database_file):
        super().__init__(daemon=True)
        self.database_file = database_file
        self.samples = []
        self.stopping = threading.Event()

    def run(self):
        from common.sqlite_support import LOCK_WAIT_SECONDS
        connection = sqlite3.connect(self.database_file, timeout=LOCK_WAIT_SECONDS, isolation_level=None)
        connection.execute("CREATE TABLE IF NOT EXISTS probe_writes(id INTEGER PRIMARY KEY, at REAL)")
        while not self.stopping.is_set():
            started = time.perf_counter()
            try:
                connection.execute("BEGIN IMMEDIATE")
                connection.execute("INSERT INTO probe_writes(at) VALUES (?)", (started,))
                connection.execute("COMMIT")
                self.samples.append(time.perf_counter() - started)
            except sqlite3.OperationalError:
                self.samples.append(float("inf"))
            time.sleep(PROBE_INTERVAL_SECONDS)
        connection.close()

    def finish(self):
        self.stopping.set()
        self.join()
        finite = sorted(self.samples)
        return {"count": len(finite), "p50_ms": round(statistics.median(finite) * 1000, 1),
                "max_ms": round(max(finite) * 1000, 1) if finite else None}


def timed(action, repeat=1):
    durations = []
    result = None
    for _ in range(repeat):
        started = time.perf_counter()
        result = action()
        durations.append(time.perf_counter() - started)
    return statistics.median(durations), result


def probe_photo_pipeline(photo):
    from common.photo_evidence import average_hash_hex, can_decode, detect_image_format, exif_taken_at, sha256_hex
    out = {"photo_mb": round(len(photo) / 1024 / 1024, 2)}
    for label, action in (("detect_image_format（采集端请求线程也做）", lambda: detect_image_format(photo)),
                          ("can_decode", lambda: can_decode(photo)), ("sha256", lambda: sha256_hex(photo)),
                          ("average_hash", lambda: average_hash_hex(photo)), ("exif", lambda: exif_taken_at(photo))):
        out[label] = round(timed(action, 3)[0] * 1000, 1)
    return out


def build_record(device, items, day, shift_key, received_at, photo=None, abnormal=False):
    from common.ferry_package import KIND_SUBMISSION
    results = []
    for index, item in enumerate(items):
        status = "abnormal" if abnormal and index == 0 else "normal"
        results.append({"item_id": item["id"], "item_name": item["name"], "status": status, "value": "",
                        "note": "测量用虚构异常" if status == "abnormal" else "", "fault_photo": None})
    content = {"device_code": device["code"], "biz_date": str(day), "shift_key": shift_key, "version": 1,
               "signer": "测量员", "received_at": received_at.isoformat(), "edit_reason": "", "discovered_at": "",
               "results": results,
               "plate_photo": {"data_b64": base64.b64encode(photo).decode(), "ext": "jpg"} if photo else None}
    return {"record_kind": KIND_SUBMISSION, "submission_uuid": uuid.uuid4().hex, "content": content}


def deliver_batch(records, created_at):
    from common.ferry_package import KIND_BATCH, build_package, write_package_atomically
    _, filename, data = build_package(KIND_BATCH, {"records": records}, PASSPHRASE, created_at=created_at)
    write_package_atomically(os.environ["FERRY_INBOX"], filename, data)
    return filename, len(data)


def run_queue(connection, max_priority=None):
    from common.task_queue import process_available
    from main.ferry_import import collect_inbox, task_handlers
    collect_inbox(connection)
    return process_available(connection, task_handlers(), max_priority=max_priority)


def main(argv):
    parser = argparse.ArgumentParser()
    parser.add_argument("--work-dir", required=True)
    parser.add_argument("--devices", type=int, default=100)
    parser.add_argument("--backup-photos", type=int, default=100)
    args = parser.parse_args(argv)
    setup_environment(os.path.abspath(args.work_dir))

    from common.business_calendar import factory_now, previous_inspection_month, shift_times, SHIFT_KEYS_IN_ORDER
    from common.task_queue import PRIORITY_HIGH
    from main import database, backup
    from main.device_registry import create_or_update_device
    from main.reporting import build_device_matrix, generate_monthly_package, write_matrix_sheet
    from seed import seed
    from common.excel_import import parse_devices
    from openpyxl import Workbook

    report = {}
    seed.main()
    connection = database.connect()
    month = previous_inspection_month(factory_now().date())
    template = parse_devices(seed.SAMPLE_DEVICES)[0]
    for number in range(1, args.devices + 1):
        device = dict(template, code=f"PROBE-{number:03d}", name=f"测量用虚构设备{number:03d}")
        device["template_id"] = connection.execute("SELECT id FROM templates ORDER BY id LIMIT 1").fetchone()["id"]
        create_or_update_device(connection, device, "测量脚本", month.first_day - timedelta(days=5))
    connection.commit()
    devices = connection.execute("SELECT * FROM devices WHERE code LIKE 'PROBE-%' ORDER BY code").fetchall()
    template_id = devices[0]["template_id"]
    items = connection.execute("SELECT id, name FROM template_items WHERE template_id=? ORDER BY seq",
                               (template_id,)).fetchall()
    report["scale"] = {"devices": len(devices), "items_per_template": len(items)}

    # ---- 1. 照片管线分段耗时
    photo = make_photo(1)
    report["photo_pipeline_ms"] = probe_photo_pipeline(photo)

    # ---- 2. 带照片的 7 条批量包（体积上限决定的最大照片包）：导入耗时与写锁占用；照片处理任务耗时与写锁占用
    day = month.first_day
    records = []
    for index in range(PHOTO_BATCH_RECORDS):
        times = shift_times(day, "early")
        records.append(build_record(devices[index], items, day, "early", times.starts_at + timedelta(hours=1),
                                    photo=make_photo(100 + index)))
    _, package_bytes = deliver_batch(records, times.starts_at)
    probe = WriteLockProbe(database.PATHS.database_file)
    probe.start()
    time.sleep(0.3)
    started = time.perf_counter()
    run_queue(connection, max_priority=PRIORITY_HIGH)
    import_seconds = time.perf_counter() - started
    time.sleep(0.3)
    imported = connection.execute("SELECT COUNT(*) FROM submissions").fetchone()[0]
    report["import_batch_with_photos"] = {"records": PHOTO_BATCH_RECORDS, "package_mb": round(package_bytes / 1024 / 1024, 1),
                                          "seconds": round(import_seconds, 2), "submissions_in_db": imported,
                                          "probe": probe.finish()}

    probe = WriteLockProbe(database.PATHS.database_file)
    probe.start()
    time.sleep(0.3)
    started = time.perf_counter()
    processed = run_queue(connection)
    photo_seconds = time.perf_counter() - started
    time.sleep(0.3)
    report["process_photo_tasks"] = {"tasks": processed, "seconds": round(photo_seconds, 2),
                                     "per_task_seconds": round(photo_seconds / max(processed, 1), 3),
                                     "probe": probe.finish()}

    # ---- 3. 无照片记录导入吞吐，灌满一个点检月 × 三班 × 全部设备
    started = time.perf_counter()
    total, pending = 0, []
    current = month.first_day
    generator = random.Random(13)
    while current <= month.last_day:
        for shift_key in SHIFT_KEYS_IN_ORDER:
            times = shift_times(current, shift_key)
            for device in devices:
                if current == month.first_day and shift_key == "early" and device["code"] <= f"PROBE-{PHOTO_BATCH_RECORDS:03d}":
                    continue  # 已在第 2 步导入过
                pending.append(build_record(device, items, current, shift_key, times.starts_at + timedelta(hours=1),
                                            abnormal=generator.random() < 0.05))
                if len(pending) == BATCH_RECORDS:
                    deliver_batch(pending, times.starts_at)
                    total += len(pending)
                    pending = []
        current += timedelta(days=1)
    if pending:
        deliver_batch(pending, times.starts_at)
        total += len(pending)
    build_seconds = time.perf_counter() - started
    started = time.perf_counter()
    run_queue(connection)
    seconds = time.perf_counter() - started
    report["import_without_photos"] = {"records": total, "seconds": round(seconds, 1),
                                       "records_per_second": round(total / seconds, 1),
                                       "package_build_seconds": round(build_seconds, 1)}

    # ---- 4. 矩阵导出（请求线程内同步）与汇总包生成
    now = factory_now()

    def matrix_export():
        workbook = Workbook()
        workbook.remove(workbook.active)
        for device in devices:
            write_matrix_sheet(workbook, build_device_matrix(connection, device, month, now, None))
        buffer = io.BytesIO()
        workbook.save(buffer)
        return len(buffer.getvalue())
    seconds, size = timed(matrix_export)
    report["matrix_export"] = {"devices": len(devices), "seconds": round(seconds, 2),
                               "xlsx_kb": round(size / 1024)}
    started = time.perf_counter()
    generate_monthly_package(connection, month, "测量脚本", now)
    connection.commit()
    report["monthly_package_v1_seconds"] = round(time.perf_counter() - started, 2)
    connection.execute("UPDATE monthly_packages SET stale=1 WHERE month_label=?", (month.label,))
    connection.commit()
    probe = WriteLockProbe(database.PATHS.database_file)
    probe.start()
    time.sleep(0.3)
    started = time.perf_counter()
    generate_monthly_package(connection, month, "测量脚本", now)
    connection.commit()
    seconds = time.perf_counter() - started
    time.sleep(0.3)
    report["monthly_package_v2"] = {"seconds": round(seconds, 2), "probe": probe.finish()}

    # ---- 5. 备份：首次全量与第二次增量
    from main import photo_store
    partition = photo_store.partition_of(month.first_day)
    base = make_photo(999)
    for index in range(args.backup_photos):
        data = base[:-16] + index.to_bytes(8, "big") + base[-8:]  # 每张内容不同（按内容去重的备份才会真复制）
        photo_store.archive_original(data, f"{uuid.uuid4().hex}.jpg", partition)
    photo_files, photo_bytes = 0, 0
    for directory, _, names in os.walk(os.path.join(database.PATHS.data_dir, "photos")):
        for name in names:
            photo_files += 1
            photo_bytes += os.path.getsize(os.path.join(directory, name))
    started = time.perf_counter()
    ok_first, _, note_first = backup.create_backup("manual", "测量脚本", prune=False)
    first_seconds = time.perf_counter() - started
    started = time.perf_counter()
    ok_second, _, note_second = backup.create_backup("manual", "测量脚本", prune=False)
    second_seconds = time.perf_counter() - started
    report["backup"] = {"photo_files": photo_files, "photo_mb": round(photo_bytes / 1024 / 1024),
                        "main_db_mb": round(os.path.getsize(database.PATHS.database_file) / 1024 / 1024, 1),
                        "first_ok": ok_first, "first_seconds": round(first_seconds, 1),
                        "first_mb_per_second": round(photo_bytes / 1024 / 1024 / first_seconds, 1),
                        "second_ok": ok_second, "second_seconds": round(second_seconds, 2),
                        "second_ms_per_file": round(second_seconds * 1000 / photo_files, 2),
                        "notes": [note_first[:120], note_second[:120]]}

    # ---- 6. 采集端配置包整体替换（1000 台设备）
    from collector import local_store
    local_store.initialize()
    collector_connection = local_store.connect()
    config_items = [{"id": item["id"], "seq": index, "part": "部位", "name": item["name"], "standard": "标准",
                     "method": "目视", "fill_kind": "choice", "range_low": None, "range_high": None,
                     "range_unit": None} for index, item in enumerate(items)]
    config = {"generated_at": now.isoformat(), "templates": [{"id": template_id, "name": "模板", "items": config_items}],
              "devices": [{"code": f"CFG-{number:04d}", "name": "虚构", "division": "虚构事业部", "team": "",
                           "template_id": template_id, "qr_token": uuid.uuid4().hex,
                           "shift_plan_names": "早,中,晚"} for number in range(1000)]}
    started = time.perf_counter()
    local_store._apply_config(collector_connection, config, now.isoformat())
    collector_connection.commit()
    report["collector_apply_config_1000_devices_seconds"] = round(time.perf_counter() - started, 3)

    connection.close()
    collector_connection.close()
    print(json.dumps(report, ensure_ascii=False, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
