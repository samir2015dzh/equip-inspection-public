# -*- coding: utf-8 -*-
"""照片存储（主系统，内网）：原图只读归档 + 压缩工作副本，按月分区、到期自动轮换，磁盘水位告警（工单 #2 范围 3）。

在双端架构里的位置：摆渡包导入（main/ferry_import.py）把包里的照片原样写进「原图归档区」；
后台进程的低优先级照片处理任务（main/worker.py）再生成压缩工作副本、算指纹、核 EXIF。
页面查看照片默认看工作副本（main/views_review.py），原图在保留期内可单独打开。

目录（都在主系统数据目录 MAIN_DATA 下）：
  photos/originals/<分区>/<照片名>   原图：导入时原样写入后立即设为只读，之后不压缩、不改写，只会被到期轮换整区删除
  photos/work/<分区>/<照片主名>.jpg  工作副本：长边缩到 PHOTO_WORK_LONG_EDGE 像素、JPEG 质量 PHOTO_WORK_JPEG_QUALITY，
                                    事后校验之外的日常查看都用它
  photos/<照片名>                     工单 #2 之前导入的旧照片（平铺、无分区），只读不迁移，查看时兜底
分区：按照片的服务器收到日期所属的点检月（需求§10：系统里「月」一律按点检月），分区名用点检月截止月份，
     如 2026-12 表示 2026-11-21 ~ 2026-12-20。

保留与轮换（项目方 2026-12-11 定，见 规格说明 工单 #2）：
  - 原图保留 2 个月（PHOTO_ORIGINAL_RETENTION_MONTHS）：月度简报结清当月处罚、争议不出月度周期。
    整个分区在「分区截止日 + 保留月数」之后的第一天被删除——例如 2026-12 分区（截止 12-20）在 2027-02-21 删除，
    分区里每张原图都至少保留满 2 个月（月初收到的多留将近一个月）。
  - 工作副本保留 PHOTO_WORK_COPY_RETENTION_YEARS 年（年数未定，待明确清单第 1 项，先做成配置项默认 3 年），
    规则同上，按年数×12 个月算。
  - 指纹不随照片删除：存在独立指纹库（main/fingerprint_store.py），长期保存。
  - 每次删除都写审计留痕（操作人「系统定时任务」）并打日志。
清理保护（工单 #4 第 7 条，安全评审 P2-12）——到期分区不再整区删除，而是逐张判断：
  - 铭牌照与故障照：关联记录仍有「待复核」标红、被标「争议保留」或有未跟进的「有疑问」标记的，跳过清理；
    复核关闭（或解除争议保留）满 PHOTO_HOLD_RELEASE_DAYS 天（默认 30）后再删；
  - 故障照（原图与工作副本，故障照原图同为 2 个月轮换，项目方 2026-12-11 裁定）：关联异常事件未关闭或被标争议保留的
    跳过轮换，事件关闭（或解除争议保留）满 30 天后再删——故障照与其异常事件元数据同生命周期；
  - 被跳过的照片留在原分区，之后每次轮换重新判断；分区里的照片全部清完才删分区目录；
  - 分区里不在登记表中的文件（孤儿）随分区一并清掉，清理后不留无主照片文件。
磁盘水位：数据目录所在磁盘使用率达到 DISK_ALERT_PERCENT（默认 85%）时，主系统首页与队列页显示告警。
"""
import os
import shutil
import stat
from datetime import date, datetime, timedelta

from PIL import Image, ImageOps

from common.business_calendar import inspection_month_of
from main.database import FAULT_FILE_MATCH_SQL, PATHS, fault_file_match_sql, record_audit

ORIGINAL_RETENTION_MONTHS = int(os.environ.get("PHOTO_ORIGINAL_RETENTION_MONTHS", "2"))
WORK_COPY_RETENTION_YEARS = int(os.environ.get("PHOTO_WORK_COPY_RETENTION_YEARS", "3"))
# 工作副本尺寸与质量：长边 1600 像素、JPEG 质量 80，一张手机原图（3–10 MB）压到约 200–500 KB。
# 依据是「铭牌文字可辨识」：1600 像素长边下铭牌占画面 1/3 时字高仍有几十像素。须用项目方提供的真实铭牌照复核（待输入物第 7 项）。
WORK_LONG_EDGE = int(os.environ.get("PHOTO_WORK_LONG_EDGE", "1600"))
WORK_JPEG_QUALITY = int(os.environ.get("PHOTO_WORK_JPEG_QUALITY", "80"))
DISK_ALERT_PERCENT = float(os.environ.get("DISK_ALERT_PERCENT", "85"))
# 复核关闭 / 解除争议保留 / 异常事件关闭之后，再保留原图这么多天才清理（工单 #4 第 7 条，默认 30 天）
HOLD_RELEASE_DAYS = int(os.environ.get("PHOTO_HOLD_RELEASE_DAYS", "30"))

ROTATION_ACTOR = "系统定时任务"


def originals_root():
    return os.path.join(PATHS.photo_dir, "originals")


def work_root():
    return os.path.join(PATHS.photo_dir, "work")


def partition_of(day: date) -> str:
    """照片分区名：服务器收到日期所属点检月的截止月份（YYYY-MM）。"""
    return inspection_month_of(day).file_label


def original_path(partition, name):
    return os.path.join(originals_root(), partition, name)


def work_copy_name(name):
    """工作副本统一存 JPEG：照片主名不变，扩展名换成 .jpg。"""
    return name.rsplit(".", 1)[0] + ".jpg"


def work_path(partition, name):
    return os.path.join(work_root(), partition, work_copy_name(name))


def legacy_path(name):
    """工单 #2 之前的平铺存放位置（兼容旧数据）。"""
    return os.path.join(PATHS.photo_dir, name)


def _make_writable_and_remove(path):
    os.chmod(path, stat.S_IWRITE | stat.S_IREAD)
    os.remove(path)


def archive_original(data, name, partition):
    """把原图原样写进归档区并设为只读，返回完整路径。写到一半出错会删掉残片再抛出。"""
    directory = os.path.join(originals_root(), partition)
    os.makedirs(directory, exist_ok=True)
    path = os.path.join(directory, name)
    try:
        with open(path, "xb") as handle:  # x：文件已存在就报错，绝不覆盖已有原图
            handle.write(data)
            handle.flush()
            os.fsync(handle.fileno())
    except OSError:
        if os.path.exists(path):
            _make_writable_and_remove(path)
        raise
    os.chmod(path, stat.S_IREAD | stat.S_IRGRP | stat.S_IROTH)  # 只读：原图不许改
    return path


def discard_original(path):
    """撤销一张刚写入的原图（摆渡包整包拒收回滚时用，不留无主照片）。"""
    try:
        _make_writable_and_remove(path)
    except OSError:
        pass


def make_work_copy(partition, name):
    """由原图生成压缩工作副本（按 EXIF 方向摆正、缩放、转 JPEG），返回副本字节数。可重复执行（覆盖旧副本）。"""
    source = original_path(partition, name)
    target = work_path(partition, name)
    os.makedirs(os.path.dirname(target), exist_ok=True)
    partial = target + ".part"
    with Image.open(source) as image:
        image = ImageOps.exif_transpose(image)       # 手机竖拍的照片按 EXIF 方向转正，查看时不用歪头
        image = image.convert("RGB")
        image.thumbnail((WORK_LONG_EDGE, WORK_LONG_EDGE))  # 等比缩放，长边不超过上限；本来就小的不放大
        image.save(partial, "JPEG", quality=WORK_JPEG_QUALITY, optimize=True)
    os.replace(partial, target)
    return os.path.getsize(target)


def resolve_for_view(row, name, want_original=False):
    """查看照片时决定读哪个文件，返回 (路径, 说明)；文件都不在返回 (None, 原因)。

    默认读工作副本；副本还没生成（照片处理任务排队中）就读原图；want_original 时只读原图。
    row 是 photo_files 表的行，为 None 表示工单 #2 之前的旧照片（平铺存放）。
    """
    if row is None:
        path = legacy_path(name)
        return (path, "旧照片") if os.path.isfile(path) else (None, "照片文件不存在")
    original = original_path(row["partition"], name)
    if want_original:
        if row["original_purged_at"]:
            return None, f"原图已于 {row['original_purged_at'][:10]} 到期轮换清理（保留 {ORIGINAL_RETENTION_MONTHS} 个月）"
        return (original, "原图") if os.path.isfile(original) else (None, "原图文件不存在")
    work = work_path(row["partition"], name)
    if os.path.isfile(work):
        return work, "工作副本"
    if os.path.isfile(original):
        return original, "原图（压缩副本生成中）"
    return None, "照片已过保留期清理"


# ---------------------------------------------------------------- 到期轮换

def _add_months(day: date, months: int) -> date:
    """日期加若干个月。只用于分区截止日（每月 20 日），不会碰到月末日期不存在的问题。"""
    month_index = day.year * 12 + (day.month - 1) + months
    return date(month_index // 12, month_index % 12 + 1, day.day)


def _partition_closing_day(partition):
    """分区名 YYYY-MM → 该点检月的截止日（当月 20 日）。不是这种格式的目录返回 None（不碰）。"""
    try:
        year, month = (int(part) for part in partition.split("-"))
        return inspection_month_of(date(year, month, 1)).last_day
    except (ValueError, TypeError):
        return None


def expired_partitions(root, keep_months, today):
    """列出 root 下已过保留期的分区名：today 晚于「分区截止日 + keep_months 个月」的。"""
    if not os.path.isdir(root):
        return []
    expired = []
    for partition in sorted(os.listdir(root)):
        closing = _partition_closing_day(partition)
        if closing is not None and today > _add_months(closing, keep_months):
            expired.append(partition)
    return expired


def _latest(*texts):
    """几个时刻文本里最晚的那个（转成日期）；全为空返回 None。"""
    moments = [datetime.fromisoformat(text).date() for text in texts if text]
    return max(moments) if moments else None


def photo_hold(connection, photo):
    """判断一张照片现在能不能清理（工单 #4 第 7 条）。返回 (保留到哪天为止的说明, 可清理的最早日期)：
    说明为 None 表示没有任何保护、可以照常清理；可清理日期为 None 表示无限期保留（待复核/争议保留/事件未关闭）。"""
    name = photo["name"]
    if photo["kind"] == "plate":
        submission_ids = [row["id"] for row in connection.execute(
            "SELECT id FROM submissions WHERE plate_file=?", (name,))]
    else:
        submission_ids = [row["submission_id"] for row in connection.execute(
            f"SELECT DISTINCT submission_id FROM submission_items WHERE {FAULT_FILE_MATCH_SQL}", (name, name))]
    release_dates = []
    if submission_ids:
        marks = ",".join("?" * len(submission_ids))
        for flag in connection.execute(f"SELECT * FROM flags WHERE submission_id IN ({marks})", submission_ids):
            if flag["reviewed_at"] is None:
                return "关联记录待复核", None
            if flag["dispute_hold"]:
                return "关联记录被标争议保留", None
            release_dates.append(_latest(flag["reviewed_at"], flag["dispute_released_at"]))
        for query in connection.execute(f"SELECT * FROM record_queries WHERE submission_id IN ({marks})", submission_ids):
            if query["resolved_at"] is None:
                return "关联记录有未跟进的疑问", None
            release_dates.append(_latest(query["resolved_at"]))
    if photo["kind"] == "fault" and submission_ids:
        # 故障照关联的异常事件：同设备、同点检项，时间上覆盖这张照片所在记录的事件
        marks = ",".join("?" * len(submission_ids))
        for item in connection.execute(
                f"SELECT DISTINCT i.item_id, s.received_at FROM submission_items i JOIN submissions s ON s.id=i.submission_id "
                f"WHERE {fault_file_match_sql('i')}"
                f" AND i.submission_id IN ({marks})", [name, name] + submission_ids).fetchall():
            for event in connection.execute(
                    "SELECT * FROM abnormal_events WHERE device_id=? AND item_id=? AND state!='retracted' "
                    "AND substr(opened_at, 1, 10)<=substr(?, 1, 10) "
                    "AND (closed_at IS NULL OR substr(closed_at, 1, 10)>=substr(?, 1, 10))",
                    (photo["device_id"], item["item_id"], item["received_at"], item["received_at"])):
                if event["state"] == "open":
                    return "关联异常事件未关闭", None
                if event["dispute_hold"]:
                    return "关联异常事件被标争议保留", None
                release_dates.append(_latest(event["closed_at"], event["dispute_released_at"]))
    release_dates = [day for day in release_dates if day]
    if not release_dates:
        return None, date.min
    can_purge_from = max(release_dates) + timedelta(days=HOLD_RELEASE_DAYS)
    return f"复核/事件关闭后保留 {HOLD_RELEASE_DAYS} 天（至 {can_purge_from}）", can_purge_from


def _remove_file(path):
    """删除一张照片文件，返回字节数；文件已不在返回 0。原图是只读的，先改回可写再删（Windows 上只读文件删不掉）。"""
    try:
        size = os.path.getsize(path)
        _make_writable_and_remove(path)
        return size
    except FileNotFoundError:
        return 0


def _purge_partition(connection, root, partition, column, label, keep_months, today, now_text, file_path_of):
    """逐张清理一个已过保留期的分区（保护规则见模块说明），返回说明文字；本轮什么都没删也没跳过返回 None。"""
    directory = os.path.join(root, partition)
    registered = connection.execute(f"SELECT * FROM photo_files WHERE partition=? AND {column} IS NULL",
                                    (partition,)).fetchall()
    known_files = {os.path.basename(file_path_of(partition, row["name"]))
                   for row in connection.execute("SELECT name FROM photo_files WHERE partition=?", (partition,))}
    removed = size = 0
    held = {}
    for photo in registered:
        reason, can_purge_from = photo_hold(connection, photo)
        if reason is not None and (can_purge_from is None or today < can_purge_from):
            held[reason] = held.get(reason, 0) + 1
            continue
        size += _remove_file(file_path_of(partition, photo["name"]))
        connection.execute(f"UPDATE photo_files SET {column}=? WHERE name=?", (now_text, photo["name"]))
        removed += 1
    orphans = 0
    if os.path.isdir(directory):
        for name in os.listdir(directory):
            if name not in known_files:   # 登记表里没有的文件（孤儿）：随分区清掉，不留无主照片
                size += _remove_file(os.path.join(directory, name))
                orphans += 1
        if not os.listdir(directory):
            shutil.rmtree(directory, ignore_errors=True)
    if not (removed or orphans):
        return None   # 只剩被保护的照片：不重复写留痕（后台每小时检查一次，避免刷屏），下次有可删的再一并说明
    detail = (f"{label}分区 {partition} 已过保留期（{keep_months} 个月），删除 {removed} 张"
              f"{f'、孤儿文件 {orphans} 个' if orphans else ''}，共 {size / 1024 / 1024:.1f} MB")
    if held:
        detail += "；跳过 " + "、".join(f"{reason} {count} 张" for reason, count in held.items())
    record_audit(connection, ROTATION_ACTOR, "照片到期轮换清理", detail)
    print(f"[主系统后台] {detail}", flush=True)
    return detail


def rotate_expired(connection, today, now_text):
    """到期轮换：清理过了保留期的原图与工作副本（逐张判断清理保护），更新 photo_files 并写审计留痕。返回说明列表。

    指纹库不动（指纹长期保存，查重不需要回读原图）。原图与工作副本用同一套保护规则：故障照工作副本因此与其
    异常事件同生命周期（事件未关闭/争议保留就不删）。调用方负责提交事务。
    """
    done = []
    for root, keep_months, column, label, file_path_of in (
            (originals_root(), ORIGINAL_RETENTION_MONTHS, "original_purged_at", "原图", original_path),
            (work_root(), WORK_COPY_RETENTION_YEARS * 12, "work_purged_at", "压缩副本", work_path)):
        for partition in expired_partitions(root, keep_months, today):
            detail = _purge_partition(connection, root, partition, column, label, keep_months, today, now_text,
                                      file_path_of)
            if detail:
                done.append(detail)
    return done


# ---------------------------------------------------------------- 磁盘水位与占用

def disk_status():
    """数据目录所在磁盘的使用情况与是否超过告警阈值。"""
    usage = shutil.disk_usage(PATHS.data_dir)
    percent = usage.used * 100 / usage.total if usage.total else 0.0
    return {"percent": round(percent, 1), "free_gb": round(usage.free / 1024 ** 3, 1),
            "total_gb": round(usage.total / 1024 ** 3, 1), "threshold": DISK_ALERT_PERCENT,
            "alert": percent >= DISK_ALERT_PERCENT}


def storage_summary(connection):
    """按分区汇总照片张数与占用（队列页显示）。"""
    return [dict(row) for row in connection.execute(
        "SELECT partition, COUNT(*) AS photos, SUM(original_bytes) AS original_bytes, SUM(work_bytes) AS work_bytes, "
        "SUM(CASE WHEN original_purged_at IS NOT NULL THEN 1 ELSE 0 END) AS originals_purged, "
        "SUM(CASE WHEN processed_at IS NULL THEN 1 ELSE 0 END) AS unprocessed "
        "FROM photo_files GROUP BY partition ORDER BY partition DESC")]
