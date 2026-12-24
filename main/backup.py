# -*- coding: utf-8 -*-
"""数据备份（主系统，内网）——工单 #7 第 1、2、3 条：备份什么、什么时候备、备到哪、怎么校验、留多久。

在双端架构里的位置：
    主系统后台进程（main/worker.py）按页面上设定的时间与周期自动备份，或执行页面上「立即备份」的请求 →
    把主库、照片指纹独立库、照片文件、汇总包与系统配置写进部署方指定的备份目录 → 生成后立即校验 →
    记进备份清单，成败进系统内通知。恢复与恢复后摆渡包重放见 main/restore.py，管理页面见 main/views_backup.py（仅管理员）。
网页进程只登记请求、读清单，不做备份本身（工单 #2：请求线程不做重活）。

备份对象（工单 #7 第 1 条：指纹库与数据库同等优先级，不许只备业务数据漏了指纹库）：
  - main.db：点检数据、设备/模板/班组配置、账号与身份映射、审计留痕、通知等全部业务数据
    （用 SQLite 在线备份接口取一致快照，不停服务、不锁死页面）；
  - fingerprints.db：照片指纹独立库（同上）；
  - photos/：原图归档 + 压缩工作副本（含工单 #2 之前平铺存放的旧照片）；
  - monthly/：点检月汇总包各版本文件；
  - ferry-held/：作废令牌拦截区里待处理的摆渡包（工单 #6；尚未入账，丢了就找不回来）；
  - 系统配置：数据目录里的会话签名密钥、备份设置本身。环境变量、docker-compose 与 Authelia 配置文件是部署方的部署文件，
    不在应用数据目录里，由部署方随部署文件自行保管（README「备份与恢复」写明）。

备份目录（落点）由部署方在设置页指定。系统不问、不校验、不展示存储冗余形态——异机/RAID/ZFS 是部署的事
（工单 #7 第 3 条，项目方 2026-12-11 定版）。目录结构：
  <备份目录>/snapshots/<备份编号>/       每个备份点一个目录：
        manifest.json                    备份说明 + 每个文件的大小与 SHA-256 校验和
        main.db、fingerprints.db         两个库的一致快照
        config/                          系统配置文件
        files.jsonl.gz                   照片等文件的清单：每行一个文件（所属目录、相对路径、大小、SHA-256）
  <备份目录>/objects/<前两位>/<SHA-256>   照片等文件的内容，按 SHA-256 存放，同一内容只存一份。
  这就是「照片文件增量同步」：每次备份只复制新出现（或内容变了）的文件，已在备份目录里的不再复制；
  每个备份点的 files.jsonl.gz 各自记下当时有哪些文件，所以任何一个备份点都能完整恢复。
  备份编号 = 开始时刻 + 触发方式，如 20261211-020000-scheduled。

校验（工单 #7 第 3 条：每份备份带校验和、生成后自动校验完整性）：
  生成后立即重读每个快照文件核对大小与 SHA-256，两个库再跑 SQLite 完整性检查；本次新复制的照片复制完即按 SHA-256 核对，
  以前就在备份目录里的照片核对存在与大小——每天把几百 GB 照片全部重算一遍哈希代价太大。
  页面上的「完整校验」会把照片也逐个重算 SHA-256。

保留与清理（工单 #7 第 2 条，维护方拟定默认，均为页面设置项）：备份点保留最近 N 天（默认 30）；最新一份成功的备份
永不清理；过期备份点删除后，不再被任何备份点引用的照片内容随之删除。改了备份目录后，旧目录里的备份不自动清理，
仍在清单里显示其落点，可照常恢复。

备份操作库 backup_ops.db（在数据目录下，独立于主库）：备份设置、备份点清单、页面请求、恢复留痕、文件哈希缓存。
为什么不放进主库：恢复会把主库整体换回备份点，备份清单与恢复留痕若也在主库里就会被一起换回去——
「恢复前自动备份」的那一份、这次恢复本身的记录都会从清单里消失。

命令行（在仓库根目录执行，环境变量与主系统相同）：
  python -m main.backup list                       列出备份点
  python -m main.backup run                        立即备份一次（手动）
  python -m main.backup verify <备份编号> [--full]  校验一个备份点（--full 连照片也逐个重算 SHA-256）
  python -m main.backup restore <备份编号> [--backup-dir 目录] [--yes]
                                                   恢复（新机器/干净环境用：先设好 MAIN_DATA 等环境变量再执行），
                                                   流程与页面上的恢复相同，见 main/restore.py
"""
import argparse
import gzip
import hashlib
import json
import os
import shutil
import sqlite3
import stat
import sys
import time
from datetime import datetime, timedelta
from pathlib import Path

from common.business_calendar import factory_now
from common.sqlite_support import LOCK_WAIT_SECONDS, enable_wal_mode
from main import database, fingerprint_store
from main.database import PATHS, now_text

# ---------------------------------------------------------------- 设置项与默认值

FREQUENCY_DAILY, FREQUENCY_WEEKLY = "daily", "weekly"
FREQUENCY_NAMES = {FREQUENCY_DAILY: "每天", FREQUENCY_WEEKLY: "每周"}
WEEKDAY_NAMES = ("周一", "周二", "周三", "周四", "周五", "周六", "周日")

# 维护方拟定默认（工单 #7 第 2 条）：每日凌晨 2 点自动备份，备份点保留 30 天
DEFAULT_TIME = "02:00"
DEFAULT_RETENTION_DAYS = 30
# 已导入摆渡包归档的保留天数（工单 #7 第 7 条：保留 7–14 天、可配置），默认取上限 14 天：恢复后能补回的外网数据越多越好
DEFAULT_ARCHIVE_RETENTION_DAYS = 14
ARCHIVE_RETENTION_MIN_DAYS, ARCHIVE_RETENTION_MAX_DAYS = 7, 14
# 备份点保留天数的可选范围：至少留 1 天；上限 365 天只是防误填（如多打一个 0），不是存储口径
RETENTION_MIN_DAYS, RETENTION_MAX_DAYS = 1, 365
# 连续失败几次在主系统首页告警（工单 #7 第 3 条「连续失败要在首页告警」）。取 2：偶发一次失败（如备份盘临时没挂上）
# 先进通知清单，第二次还失败说明不是偶发，必须有人处理
CONSECUTIVE_FAILURE_ALERT = 2

# 页面设置项 → 默认值（库里存文本）。backup_dir 为空表示用默认备份目录（见 default_backup_dir）
SETTING_DEFAULTS = {
    "enabled": "1",
    "frequency": FREQUENCY_DAILY,
    "weekday": "0",
    "time": DEFAULT_TIME,
    "retention_days": str(DEFAULT_RETENTION_DAYS),
    "archive_retention_days": str(DEFAULT_ARCHIVE_RETENTION_DAYS),
    "backup_dir": "",
}
# 内部状态（不在页面上改）：最近一个已处理的定时时刻，防止同一时刻重复备份
_STATE_LAST_SLOT = "_last_scheduled_slot"

# 触发方式：目录名用英文（跨平台路径安全），页面显示中文
TRIGGER_SCHEDULED, TRIGGER_MANUAL, TRIGGER_PRE_RESTORE = "scheduled", "manual", "pre-restore"
TRIGGER_NAMES = {TRIGGER_SCHEDULED: "定时", TRIGGER_MANUAL: "手动", TRIGGER_PRE_RESTORE: "恢复前自动备份"}

# 备份点状态与校验状态
RUN_RUNNING, RUN_OK, RUN_FAILED, RUN_DELETED, RUN_MISSING = "running", "ok", "failed", "deleted", "missing"
RUN_STATE_NAMES = {RUN_RUNNING: "进行中", RUN_OK: "成功", RUN_FAILED: "失败", RUN_DELETED: "已过期清理",
                   RUN_MISSING: "目录已不在"}
VERIFY_PASSED, VERIFY_FAILED, VERIFY_UNCHECKED = "通过", "不通过", "未校验"

# 页面请求（网页只登记，后台进程执行）
ACTION_BACKUP, ACTION_RESTORE, ACTION_VERIFY = "backup", "restore", "verify"
ACTION_NAMES = {ACTION_BACKUP: "立即备份", ACTION_RESTORE: "恢复", ACTION_VERIFY: "完整校验"}
REQUEST_PENDING, REQUEST_RUNNING, REQUEST_DONE, REQUEST_FAILED = "pending", "running", "done", "failed"
REQUEST_STATE_NAMES = {REQUEST_PENDING: "排队中", REQUEST_RUNNING: "执行中", REQUEST_DONE: "已完成",
                       REQUEST_FAILED: "失败"}

# 文件树的恢复方式：mirror = 恢复后与备份点完全一致（多出来的文件删掉）；add_only = 只补回缺的，不删现有文件
RESTORE_MIRROR, RESTORE_ADD_ONLY = "mirror", "add_only"

SNAPSHOTS_DIR, OBJECTS_DIR = "snapshots", "objects"
MANIFEST_FILE, TREE_LIST_FILE, CONFIG_DIR = "manifest.json", "files.jsonl.gz", "config"
PARTIAL_SUFFIX = ".partial"   # 正在生成的备份点目录名后缀；生成并校验完才改名去掉后缀，半截的备份点不会被当成可用
MANIFEST_FORMAT = 1
_HASH_CHUNK_BYTES = 1024 * 1024

# 系统内通知类型（notifications.kind）
NOTICE_BACKUP_OK, NOTICE_BACKUP_FAILED = "备份成功", "备份失败"
SYSTEM_ACTOR = "系统定时任务"

OPS_SCHEMA = """
CREATE TABLE IF NOT EXISTS backup_settings(   -- 页面上的备份设置（键值），改完后台进程下一轮就按新值执行
    key TEXT PRIMARY KEY, value TEXT NOT NULL, updated_by TEXT, updated_at TEXT
);
CREATE TABLE IF NOT EXISTS backup_runs(       -- 备份点清单：每次备份（含失败的）一行
    id TEXT PRIMARY KEY,                  -- 备份编号 = 备份点目录名
    trigger TEXT NOT NULL,                -- scheduled 定时 / manual 手动 / pre-restore 恢复前自动备份
    requested_by TEXT,
    started_at TEXT NOT NULL, finished_at TEXT,   -- 厂区时间，页面显示用
    started_epoch REAL NOT NULL,          -- 开始时刻（Unix 秒）：恢复到这个备份点后，重放归档时间晚于它的摆渡包
    state TEXT NOT NULL,                  -- running / ok / failed / deleted 过期清理 / missing 目录已不在
    location TEXT,                        -- 落点：备份目录（备份点在其下 snapshots/<编号>）
    total_bytes INTEGER,                  -- 这个备份点完整恢复需要的数据量（两个库 + 配置 + 引用的全部照片等文件）
    new_bytes INTEGER,                    -- 本次实际新写入备份目录的数据量（增量）
    file_count INTEGER,                   -- 照片等文件个数
    verify_state TEXT, verified_at TEXT, verify_detail TEXT,
    detail TEXT                           -- 失败原因或补充说明
);
CREATE TABLE IF NOT EXISTS backup_requests(   -- 页面请求：立即备份 / 恢复 / 完整校验
    id INTEGER PRIMARY KEY, action TEXT NOT NULL, backup_id TEXT,
    requested_by TEXT NOT NULL, requested_at TEXT NOT NULL,
    state TEXT NOT NULL DEFAULT 'pending', started_at TEXT, finished_at TEXT, result TEXT
);
CREATE TABLE IF NOT EXISTS restore_log(       -- 恢复留痕（工单 #7 第 4 条：谁、何时、恢复到哪个备份点），独立于主库
    id INTEGER PRIMARY KEY, request_id INTEGER, backup_id TEXT NOT NULL, backup_started_at TEXT,
    requested_by TEXT NOT NULL, started_at TEXT NOT NULL, finished_at TEXT,
    state TEXT NOT NULL,                  -- running / ok / failed
    safety_backup_id TEXT,                -- 恢复前自动备份的编号（防误恢复把现状冲掉，第 4 条）
    expected_replay INTEGER,              -- 恢复前主库里「备份点之后导入」的摆渡包数（对账基准）
    replay_candidates INTEGER, replay_imported INTEGER, replay_duplicate INTEGER,
    replay_rejected INTEGER, replay_held INTEGER, replay_missing INTEGER,   -- 第 7 条重放对账
    detail TEXT
);
CREATE TABLE IF NOT EXISTS file_hash_cache(   -- 照片等文件的 SHA-256 缓存：大小与修改时间没变就不重算
    path TEXT PRIMARY KEY, size INTEGER NOT NULL, mtime_ns INTEGER NOT NULL, sha256 TEXT NOT NULL
);
"""


class BackupError(Exception):
    """备份/恢复过程中可预期的失败（原因写给管理员看）。"""


# ---------------------------------------------------------------- 路径与操作库

def ops_database_file():
    return os.path.join(PATHS.data_dir, "backup_ops.db")


def default_backup_dir():
    """默认备份目录：环境变量 MAIN_BACKUP_DIR；没设就放在数据目录旁边（不放在数据目录里面，数据盘整体丢失时少丢一层）。

    正式部署应在设置页或环境变量里指向部署方准备的备份存储（异机/RAID/ZFS 等由部署方自定）。
    """
    configured = os.environ.get("MAIN_BACKUP_DIR")
    if configured:
        return configured
    return os.path.join(os.path.dirname(os.path.abspath(PATHS.data_dir)), "main-backups")


def connect_ops():
    """打开备份操作库（没有就建）。网页进程与后台进程都会打开它，所以同样用 WAL 模式。"""
    os.makedirs(PATHS.data_dir, exist_ok=True)
    connection = sqlite3.connect(ops_database_file(), timeout=LOCK_WAIT_SECONDS)
    connection.row_factory = sqlite3.Row
    enable_wal_mode(connection)
    connection.executescript(OPS_SCHEMA)
    return connection


def snapshot_dir(location, backup_id):
    return os.path.join(location, SNAPSHOTS_DIR, backup_id)


def object_path(location, sha256):
    return os.path.join(location, OBJECTS_DIR, sha256[:2], sha256)


def file_trees():
    """要备份的文件目录：(名称, 主系统里的目录, 恢复方式)。

    照片与汇总包按「完全一致」恢复：备份点之后新增的照片对应的记录已随主库回到备份点，留着就是无主文件，
    且恢复后重放摆渡包会重新生成。拦截区按「只补缺」恢复：拦截包尚未入账，备份点之后才被拦下的包不能因恢复而丢掉。
    """
    return (("photos", PATHS.photo_dir, RESTORE_MIRROR),
            ("monthly", PATHS.monthly_dir, RESTORE_MIRROR),
            ("ferry-held", PATHS.held_dir, RESTORE_ADD_ONLY))


def database_sources():
    """要备份的数据库：(快照里的文件名, 说明, 主系统里的文件)。"""
    return (("main.db", "主库", PATHS.database_file),
            ("fingerprints.db", "照片指纹独立库", fingerprint_store.database_file()))


def config_sources():
    """要备份的系统配置文件：(快照 config/ 下的文件名, 说明, 主系统里的文件)。文件不存在就跳过。"""
    return (("session_secret.key", "会话签名密钥", os.path.join(PATHS.data_dir, "session_secret.key")),)


# ---------------------------------------------------------------- 设置

class BackupSettings:
    """当前生效的备份设置（页面设置 + 默认值）。"""

    def __init__(self, values, updated_by="", updated_at=""):
        self.enabled = values["enabled"] == "1"
        self.frequency = values["frequency"] if values["frequency"] in FREQUENCY_NAMES else FREQUENCY_DAILY
        self.weekday = int(values["weekday"])
        self.time_text = values["time"]
        self.hour, self.minute = (int(part) for part in values["time"].split(":"))
        self.retention_days = int(values["retention_days"])
        self.archive_retention_days = int(values["archive_retention_days"])
        self.configured_dir = values["backup_dir"]
        self.backup_dir = values["backup_dir"] or default_backup_dir()
        self.updated_by, self.updated_at = updated_by, updated_at

    def describe_schedule(self):
        if not self.enabled:
            return "已关闭定时备份（仍可手动备份）"
        when = WEEKDAY_NAMES[self.weekday] if self.frequency == FREQUENCY_WEEKLY else "每天"
        return f"{FREQUENCY_NAMES[self.frequency]}{'' if self.frequency == FREQUENCY_DAILY else ' ' + when} {self.time_text}"


def load_settings(ops=None):
    own = ops is None
    ops = ops or connect_ops()
    try:
        values = dict(SETTING_DEFAULTS)
        updated_by, updated_at = "", ""
        for row in ops.execute("SELECT * FROM backup_settings WHERE key NOT LIKE '\\_%' ESCAPE '\\'"):
            if row["key"] in values:
                values[row["key"]] = row["value"]
                if (row["updated_at"] or "") > updated_at:
                    updated_by, updated_at = row["updated_by"] or "", row["updated_at"] or ""
        return BackupSettings(values, updated_by, updated_at)
    finally:
        if own:
            ops.close()


def validate_settings(form):
    """校验页面提交的设置，返回 (设置值字典, 错误列表)。只认 SETTING_DEFAULTS 里的键。"""
    errors, values = [], {}
    values["enabled"] = "1" if form.get("enabled") == "1" else "0"
    frequency = form.get("frequency", FREQUENCY_DAILY)
    if frequency not in FREQUENCY_NAMES:
        errors.append("备份周期只能选每天或每周")
    values["frequency"] = frequency
    weekday = form.get("weekday", "0")
    if not (weekday.isdigit() and 0 <= int(weekday) <= 6):
        errors.append("每周备份请选星期几")
        weekday = "0"
    values["weekday"] = weekday
    time_text = form.get("time", "").strip()
    try:
        parsed = datetime.strptime(time_text, "%H:%M")
        values["time"] = f"{parsed.hour:02d}:{parsed.minute:02d}"
    except ValueError:
        errors.append("备份时间请按「时:分」填写，如 02:00")
        values["time"] = DEFAULT_TIME
    for key, name, low, high in (("retention_days", "备份保留天数", RETENTION_MIN_DAYS, RETENTION_MAX_DAYS),
                                 ("archive_retention_days", "摆渡包归档保留天数",
                                  ARCHIVE_RETENTION_MIN_DAYS, ARCHIVE_RETENTION_MAX_DAYS)):
        text = form.get(key, "").strip()
        if not (text.isdigit() and low <= int(text) <= high):
            errors.append(f"{name}请填 {low}–{high} 之间的整数")
            text = SETTING_DEFAULTS[key]
        values[key] = text
    backup_dir = form.get("backup_dir", "").strip()
    if backup_dir and not os.path.isabs(backup_dir):
        errors.append("备份目录请填完整路径（如 /backup/main 或 /var/backups/equip），留空用默认目录")
    values["backup_dir"] = backup_dir[:500]
    return values, errors


def save_settings(values, actor):
    """保存设置并立即生效：后台进程每一轮都重读设置。返回「改前 → 改后」说明（写操作留痕用）。

    改了时间或周期后，把「最近已处理的定时时刻」设为新设置下最近的一个过去时刻——下一次备份落在将来的那个时刻，
    不会因为把时间改到今天已经过去的钟点而马上补跑一次。
    """
    ops = connect_ops()
    try:
        before = load_settings(ops)
        stamp = now_text()
        changes = []
        for key, value in values.items():
            row = ops.execute("SELECT value FROM backup_settings WHERE key=?", (key,)).fetchone()
            old = row["value"] if row else SETTING_DEFAULTS[key]
            if old != value:
                changes.append(f"{key}: {old or '（默认）'} → {value or '（默认）'}")
            ops.execute("INSERT INTO backup_settings(key, value, updated_by, updated_at) VALUES (?,?,?,?) "
                        "ON CONFLICT(key) DO UPDATE SET value=excluded.value, updated_by=excluded.updated_by, "
                        "updated_at=excluded.updated_at WHERE backup_settings.value<>excluded.value",
                        (key, value, actor, stamp))
        after = load_settings(ops)
        if (before.frequency, before.weekday, before.time_text, before.enabled) != \
                (after.frequency, after.weekday, after.time_text, after.enabled):
            _set_state(ops, _STATE_LAST_SLOT, latest_slot(after, factory_now()).isoformat())
        ops.commit()
        return "；".join(changes) or "（无改动）"
    finally:
        ops.close()


def _get_state(ops, key):
    row = ops.execute("SELECT value FROM backup_settings WHERE key=?", (key,)).fetchone()
    return row["value"] if row else None


def _set_state(ops, key, value):
    ops.execute("INSERT INTO backup_settings(key, value, updated_at) VALUES (?,?,?) "
                "ON CONFLICT(key) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at",
                (key, value, now_text()))


# ---------------------------------------------------------------- 定时

def latest_slot(settings, now):
    """按设置，不晚于 now 的最近一个定时时刻（厂区时间）。每周模式按所选星期几。"""
    slot = now.replace(hour=settings.hour, minute=settings.minute, second=0, microsecond=0)
    if settings.frequency == FREQUENCY_WEEKLY:
        slot -= timedelta(days=(now.weekday() - settings.weekday) % 7)
        if slot > now:
            slot -= timedelta(days=7)
    elif slot > now:
        slot -= timedelta(days=1)
    return slot


def next_slot(settings, now):
    """下一次定时备份的时刻（页面显示「下次备份」用）。"""
    step = timedelta(days=7 if settings.frequency == FREQUENCY_WEEKLY else 1)
    return latest_slot(settings, now) + step


def due_slot(ops, settings, now):
    """该不该做定时备份：返回到点的定时时刻，没到点返回 None。

    比较「最近一个定时时刻」与「已处理过的最近时刻」：后台进程在定时时刻停着没跑（如停机维护），
    恢复运行后补做一次（只补一次，不会把错过的几天都补一遍）。第一次运行时只记下当前时刻、不立即备份。
    """
    if not settings.enabled:
        return None
    slot = latest_slot(settings, now)
    handled = _get_state(ops, _STATE_LAST_SLOT)
    if handled is None:
        _set_state(ops, _STATE_LAST_SLOT, slot.isoformat())
        ops.commit()
        return None
    return slot if slot > datetime.fromisoformat(handled) else None


# ---------------------------------------------------------------- 哈希与文件

def file_sha256(path):
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(_HASH_CHUNK_BYTES), b""):
            digest.update(chunk)
    return digest.hexdigest()


def cached_sha256(ops, path):
    """文件的 SHA-256：大小与修改时间（纳秒）都没变就用缓存，否则重算并更新缓存。返回 (sha256, 大小)。"""
    info = os.stat(path)
    key = os.path.abspath(path)
    row = ops.execute("SELECT * FROM file_hash_cache WHERE path=?", (key,)).fetchone()
    if row and row["size"] == info.st_size and row["mtime_ns"] == info.st_mtime_ns:
        return row["sha256"], info.st_size
    sha = file_sha256(path)
    ops.execute("INSERT INTO file_hash_cache(path, size, mtime_ns, sha256) VALUES (?,?,?,?) ON CONFLICT(path) DO UPDATE "
                "SET size=excluded.size, mtime_ns=excluded.mtime_ns, sha256=excluded.sha256",
                (key, info.st_size, info.st_mtime_ns, sha))
    return sha, info.st_size


def remove_path(path):
    """删除文件或目录树；原图归档文件是只读的（工单 #2），Windows 上要先去掉只读才删得掉。"""
    def make_writable_and_retry(function, target, _error):
        os.chmod(target, stat.S_IWRITE | stat.S_IREAD)
        function(target)
    if os.path.isdir(path):
        shutil.rmtree(path, onexc=make_writable_and_retry)
    elif os.path.lexists(path):
        os.chmod(path, stat.S_IWRITE | stat.S_IREAD)
        os.remove(path)


def walk_files(base):
    """列出目录下的全部文件：(相对路径（统一用 / 分隔）, 完整路径)，按路径排序。目录不存在返回空。"""
    found = []
    for directory, subdirectories, names in os.walk(base):
        subdirectories.sort()
        for name in sorted(names):
            full = os.path.join(directory, name)
            found.append((os.path.relpath(full, base).replace(os.sep, "/"), full))
    return found


def read_only_uri(path):
    return Path(os.path.abspath(path)).as_uri() + "?mode=ro"


def database_integrity_problem(path):
    """SQLite 完整性检查：没问题返回 None，有问题返回说明。"""
    try:
        connection = sqlite3.connect(read_only_uri(path), uri=True)
        try:
            result = connection.execute("PRAGMA integrity_check").fetchone()[0]
        finally:
            connection.close()
    except sqlite3.Error as error:
        return f"{os.path.basename(path)} 打不开：{error}"
    return None if result == "ok" else f"{os.path.basename(path)} 完整性检查不通过：{result}"


def read_manifest(directory):
    with open(os.path.join(directory, MANIFEST_FILE), encoding="utf-8") as handle:
        return json.load(handle)


def read_tree_entries(directory):
    """读备份点的照片等文件清单（files.jsonl.gz），逐行返回 {tree, path, size, sha256}。"""
    with gzip.open(os.path.join(directory, TREE_LIST_FILE), "rt", encoding="utf-8") as handle:
        for line in handle:
            if line.strip():
                yield json.loads(line)


# ---------------------------------------------------------------- 生成备份点

def _new_backup_id(ops, location, trigger):
    """备份编号：开始时刻 + 触发方式；同一秒内已有同名（清单里或备份目录里）就加序号。"""
    stamp = factory_now().strftime("%Y%m%d-%H%M%S")
    backup_id, serial = f"{stamp}-{trigger}", 1
    while ops.execute("SELECT 1 FROM backup_runs WHERE id=?", (backup_id,)).fetchone() or \
            os.path.exists(snapshot_dir(location, backup_id)) or \
            os.path.exists(snapshot_dir(location, backup_id) + PARTIAL_SUFFIX):
        serial += 1
        backup_id = f"{stamp}-{trigger}-{serial}"
    return backup_id


def snapshot_database(source, target):
    """用 SQLite 在线备份接口给运行中的库取一致快照（期间网页与后台照常读写），快照存成单文件（非 WAL）。"""
    if not os.path.isfile(source):
        raise BackupError(f"找不到数据库文件 {source}")
    source_connection = sqlite3.connect(source, timeout=LOCK_WAIT_SECONDS)
    target_connection = sqlite3.connect(target)
    try:
        source_connection.backup(target_connection)
        target_connection.execute("PRAGMA journal_mode=DELETE")  # 快照是单个自包含文件，不带 -wal/-shm 附属文件
    finally:
        target_connection.close()
        source_connection.close()


def store_object(location, source, sha256, size):
    """把一个文件的内容存进备份目录的内容区（按 SHA-256 存放）。已存在返回 0，新复制返回字节数。

    先复制到临时名、重算 SHA-256 与源一致才改名到位——复制中途出错或源文件被改写，不会留下内容不符的对象。
    """
    target = object_path(location, sha256)
    if os.path.isfile(target) and os.path.getsize(target) == size:
        return 0
    os.makedirs(os.path.dirname(target), exist_ok=True)
    temporary = f"{target}.{os.getpid()}.tmp"
    shutil.copyfile(source, temporary)
    if file_sha256(temporary) != sha256:
        remove_path(temporary)
        raise BackupError(f"复制 {source} 后校验和与源文件不符（源文件可能正被改写），本次备份作废")
    os.replace(temporary, target)
    return size


def _sync_trees(ops, location, work_dir):
    """照片等文件增量同步进内容区，并写出本备份点的文件清单。返回 (文件数, 总字节, 新写入字节)。"""
    count = total = new = 0
    with gzip.open(os.path.join(work_dir, TREE_LIST_FILE), "wt", encoding="utf-8") as listing:
        for tree, base, _mode in file_trees():
            for relative, full in walk_files(base):
                try:
                    sha, size = cached_sha256(ops, full)
                    new += store_object(location, full, sha, size)
                except FileNotFoundError:
                    continue  # 备份途中被到期轮换删掉的文件：备份点里不含它，与主库里的轮换记录一致
                listing.write(json.dumps({"tree": tree, "path": relative, "size": size, "sha256": sha},
                                         ensure_ascii=False) + "\n")
                count += 1
                total += size
    ops.commit()  # 哈希缓存
    return count, total, new


def _snapshot_file_entry(work_dir, relative, role):
    path = os.path.join(work_dir, *relative.split("/"))
    return {"name": relative, "role": role, "size": os.path.getsize(path), "sha256": file_sha256(path)}


def verify_snapshot(directory, location, full=False):
    """校验一个备份点，返回问题清单（空 = 通过）。

    核对 manifest 里每个快照文件的大小与 SHA-256、两个库的 SQLite 完整性，以及照片等文件在内容区里都在且大小对；
    full=True 时照片等文件也逐个重算 SHA-256。
    """
    problems = []
    try:
        manifest = read_manifest(directory)
    except (OSError, ValueError) as error:
        return [f"备份说明 {MANIFEST_FILE} 读不出：{error}"]
    for entry in manifest.get("files", []):
        path = os.path.join(directory, *entry["name"].split("/"))
        if not os.path.isfile(path):
            problems.append(f"缺文件 {entry['name']}")
        elif os.path.getsize(path) != entry["size"] or file_sha256(path) != entry["sha256"]:
            problems.append(f"{entry['name']} 校验和不符")
        elif entry["name"].endswith(".db"):
            problem = database_integrity_problem(path)
            if problem:
                problems.append(problem)
    if problems:
        return problems
    missing = damaged = 0
    try:
        for entry in read_tree_entries(directory):
            target = object_path(location, entry["sha256"])
            if not os.path.isfile(target) or os.path.getsize(target) != entry["size"]:
                missing += 1
            elif full and file_sha256(target) != entry["sha256"]:
                damaged += 1
    except (OSError, ValueError, EOFError) as error:
        return [f"照片等文件清单读不出：{error}"]
    if missing:
        problems.append(f"照片等文件缺失或大小不符 {missing} 个")
    if damaged:
        problems.append(f"照片等文件内容校验和不符 {damaged} 个")
    return problems


def notify_main(kind, title, detail, dedupe_key, handled_note=None):
    """写一条主系统内通知（通知清单页可见）。handled_note 给了就直接记为已处理——
    备份成功也进通知清单（工单 #7 第 3 条），但不该天天在首页挂一条「待处理」。"""
    from main.notifications import notify  # 延迟导入，避免循环
    connection = database.connect()
    try:
        notify(connection, kind, title, detail, dedupe_key=dedupe_key)
        if handled_note:
            connection.execute("UPDATE notifications SET handled_by=?, handled_at=?, handle_note=? "
                               "WHERE dedupe_key=? AND handled_at IS NULL", ("系统", now_text(), handled_note, dedupe_key))
        connection.commit()
    finally:
        connection.close()


def create_backup(trigger, actor, prune=True, protect=()):
    """生成一个备份点。返回 (是否成功, 备份编号, 说明)；失败不抛异常，原因记进清单并发通知。

    步骤：两个库取一致快照 → 复制系统配置 → 照片等文件增量同步 → 写 manifest（含每个文件的校验和）→
    立即校验 → 校验通过才把目录从「.partial」改名为正式备份点 → 清理过期备份（prune）。
    protect：清理时不许删的备份编号（恢复时保护正要恢复的那一份）。
    只由后台进程（或命令行）调用；同一时刻只会有一个备份在跑（每端只有一个后台进程）。
    """
    settings = load_settings()
    location = settings.backup_dir
    ops = connect_ops()
    started_epoch, started_at = time.time(), now_text()
    backup_id = _new_backup_id(ops, location, trigger)
    ops.execute("INSERT INTO backup_runs(id, trigger, requested_by, started_at, started_epoch, state, location) "
                "VALUES (?,?,?,?,?,?,?)", (backup_id, trigger, actor, started_at, started_epoch, RUN_RUNNING, location))
    ops.commit()
    final_dir = snapshot_dir(location, backup_id)
    work_dir = final_dir + PARTIAL_SUFFIX
    try:
        os.makedirs(work_dir)  # 备份目录不存在会一并建好；没权限/没挂载则在这里失败并记清单、发通知
        files = []
        for name, role, source in database_sources():
            snapshot_database(source, os.path.join(work_dir, name))
            files.append(_snapshot_file_entry(work_dir, name, role))
        os.makedirs(os.path.join(work_dir, CONFIG_DIR))
        for name, role, source in config_sources():
            if os.path.isfile(source):
                shutil.copyfile(source, os.path.join(work_dir, CONFIG_DIR, name))
                files.append(_snapshot_file_entry(work_dir, f"{CONFIG_DIR}/{name}", role))
        with open(os.path.join(work_dir, CONFIG_DIR, "backup_settings.json"), "w", encoding="utf-8") as handle:
            json.dump({key: getattr(settings, "configured_dir" if key == "backup_dir" else key, None)
                       for key in ("enabled", "frequency", "weekday", "time_text", "retention_days",
                                   "archive_retention_days", "backup_dir")}, handle, ensure_ascii=False, indent=1)
        files.append(_snapshot_file_entry(work_dir, f"{CONFIG_DIR}/backup_settings.json", "备份设置"))
        file_count, tree_bytes, new_bytes = _sync_trees(ops, location, work_dir)
        files.append(_snapshot_file_entry(work_dir, TREE_LIST_FILE, "照片等文件清单"))
        snapshot_bytes = sum(entry["size"] for entry in files)
        manifest = {
            "format": MANIFEST_FORMAT, "backup_id": backup_id, "trigger": trigger, "trigger_name": TRIGGER_NAMES[trigger],
            "requested_by": actor, "started_at": started_at, "started_epoch": started_epoch, "finished_at": now_text(),
            "files": files,
            "trees": {tree: {"restore": mode} for tree, _base, mode in file_trees()},
            "file_count": file_count, "total_bytes": snapshot_bytes + tree_bytes,
        }
        with open(os.path.join(work_dir, MANIFEST_FILE), "w", encoding="utf-8") as handle:
            json.dump(manifest, handle, ensure_ascii=False, indent=1)
        problems = verify_snapshot(work_dir, location)
        if problems:
            raise BackupError("生成后校验不通过：" + "；".join(problems))
        os.replace(work_dir, final_dir)
    except Exception as error:  # noqa: BLE001 —— 任何原因的失败都要记清单、发通知，不能让后台进程退出
        reason = str(error) if isinstance(error, BackupError) else f"{type(error).__name__}：{error}"
        try:
            remove_path(work_dir)
        except OSError:
            pass
        ops.execute("UPDATE backup_runs SET state=?, finished_at=?, detail=? WHERE id=?",
                    (RUN_FAILED, now_text(), reason[:1000], backup_id))
        ops.commit()
        ops.close()
        print(f"[备份] {backup_id} 失败：{reason}", flush=True)
        notify_main(NOTICE_BACKUP_FAILED, f"{TRIGGER_NAMES[trigger]}备份失败",
                     f"备份 {backup_id}（落点 {location}）失败：{reason}。请检查备份目录是否可写、磁盘空间是否足够。",
                     dedupe_key=f"备份:{backup_id}")
        return False, backup_id, reason
    total = snapshot_bytes + tree_bytes
    ops.execute("UPDATE backup_runs SET state=?, finished_at=?, total_bytes=?, new_bytes=?, file_count=?, verify_state=?, "
                "verified_at=?, verify_detail=? WHERE id=?",
                (RUN_OK, now_text(), total, snapshot_bytes + new_bytes, file_count, VERIFY_PASSED, now_text(),
                 "生成后自动校验通过（快照文件校验和、库完整性、照片等文件齐全）", backup_id))
    ops.commit()
    ops.close()
    summary = (f"备份 {backup_id} 完成：共 {format_bytes(total)}，本次新写入 {format_bytes(snapshot_bytes + new_bytes)}，"
               f"照片等文件 {file_count} 个，落点 {location}，生成后校验通过。")
    print(f"[备份] {summary}", flush=True)
    notify_main(NOTICE_BACKUP_OK, f"{TRIGGER_NAMES[trigger]}备份成功", summary, dedupe_key=f"备份:{backup_id}",
                 handled_note="备份成功，无需处理")
    if prune:
        prune_expired(settings, protect=protect)
    return True, backup_id, summary


def verify_backup(backup_id, full):
    """校验清单里的一个备份点并记下结果，返回问题清单（空 = 通过）。"""
    ops = connect_ops()
    try:
        run = ops.execute("SELECT * FROM backup_runs WHERE id=?", (backup_id,)).fetchone()
        if run is None or run["state"] not in (RUN_OK, RUN_MISSING):
            return [f"备份 {backup_id} 不在可用备份清单里"]
        directory = snapshot_dir(run["location"], backup_id)
        problems = verify_snapshot(directory, run["location"], full=full) if os.path.isdir(directory) else \
            [f"备份点目录 {directory} 已不在"]
        what = "完整校验（照片逐个重算校验和）" if full else "校验"
        ops.execute("UPDATE backup_runs SET verify_state=?, verified_at=?, verify_detail=? WHERE id=?",
                    (VERIFY_FAILED if problems else VERIFY_PASSED, now_text(),
                     f"{what}{'不通过：' + '；'.join(problems) if problems else '通过'}", backup_id))
        ops.commit()
        return problems
    finally:
        ops.close()


# ---------------------------------------------------------------- 清单同步与过期清理

def sync_catalog(location=None):
    """让备份清单与备份目录一致：目录里有、清单里没有的备份点补进清单（如新机器挂上已有的备份存储）；
    清单里有、目录已不在的标「目录已不在」。返回补进清单的个数。"""
    location = location or load_settings().backup_dir
    ops = connect_ops()
    added = 0
    try:
        root = os.path.join(location, SNAPSHOTS_DIR)
        if os.path.isdir(root):
            for name in sorted(os.listdir(root)):
                directory = os.path.join(root, name)
                if name.endswith(PARTIAL_SUFFIX) or not os.path.isfile(os.path.join(directory, MANIFEST_FILE)):
                    continue
                if ops.execute("SELECT 1 FROM backup_runs WHERE id=?", (name,)).fetchone():
                    continue
                try:
                    manifest = read_manifest(directory)
                except (OSError, ValueError):
                    continue
                ops.execute("INSERT INTO backup_runs(id, trigger, requested_by, started_at, finished_at, started_epoch, "
                            "state, location, total_bytes, file_count, verify_state, detail) VALUES (?,?,?,?,?,?,?,?,?,?,?,?)",
                            (name, manifest.get("trigger", TRIGGER_MANUAL), manifest.get("requested_by"),
                             manifest.get("started_at", ""), manifest.get("finished_at"), manifest.get("started_epoch", 0),
                             RUN_OK, location, manifest.get("total_bytes"), manifest.get("file_count"), VERIFY_UNCHECKED,
                             "在备份目录中发现（不是本机生成的清单记录）"))
                added += 1
        for run in ops.execute("SELECT id, location, state FROM backup_runs WHERE state IN (?,?)",
                               (RUN_OK, RUN_MISSING)).fetchall():
            present = os.path.isdir(snapshot_dir(run["location"], run["id"]))
            if run["state"] == RUN_OK and not present:
                ops.execute("UPDATE backup_runs SET state=? WHERE id=?", (RUN_MISSING, run["id"]))
            elif run["state"] == RUN_MISSING and present:
                ops.execute("UPDATE backup_runs SET state=? WHERE id=?", (RUN_OK, run["id"]))
        ops.commit()
        return added
    finally:
        ops.close()


def prune_expired(settings, protect=()):
    """删除过期备份点（保留最近 retention_days 天；最新一份成功的永不删除），再删掉不再被引用的照片等文件内容。

    只清理当前备份目录。被引用的判定扫描目录里现存的全部备份点（不只看清单），清单之外的备份点引用的内容也不会被误删。
    """
    location = settings.backup_dir
    cutoff = time.time() - settings.retention_days * 86400
    ops = connect_ops()
    removed = []
    try:
        runs = ops.execute("SELECT id, started_epoch FROM backup_runs WHERE state=? AND location=? "
                           "ORDER BY started_epoch DESC", (RUN_OK, location)).fetchall()
        newest = runs[0]["id"] if runs else None
        for run in runs:
            if run["started_epoch"] < cutoff and run["id"] != newest and run["id"] not in protect:
                remove_path(snapshot_dir(location, run["id"]))
                ops.execute("UPDATE backup_runs SET state=?, detail=? WHERE id=?",
                            (RUN_DELETED, f"超过保留期 {settings.retention_days} 天，{now_text()[:16]} 自动清理", run["id"]))
                removed.append(run["id"])
        ops.commit()
    finally:
        ops.close()
    root = os.path.join(location, SNAPSHOTS_DIR)
    if not os.path.isdir(root):
        return removed
    referenced = set()
    for name in os.listdir(root):
        directory = os.path.join(root, name)
        if name.endswith(PARTIAL_SUFFIX):
            remove_path(directory)  # 中断留下的半截备份点（每端只有一个后台进程，此刻不会有正在生成的）
            continue
        try:
            referenced.update(entry["sha256"] for entry in read_tree_entries(directory))
        except (OSError, ValueError, EOFError):
            return removed  # 有备份点的清单读不出：宁可不清理内容区，也不能误删别的备份点还要用的照片
    for _relative, full in walk_files(os.path.join(location, OBJECTS_DIR)):
        if os.path.basename(full) not in referenced:
            remove_path(full)
    if removed:
        print(f"[备份] 清理过期备份点 {len(removed)} 个：{'、'.join(removed)}", flush=True)
    return removed


# ---------------------------------------------------------------- 页面请求与后台执行

def submit_request(action, actor, backup_id=None):
    """登记一个页面请求（立即备份 / 恢复 / 完整校验），返回 (是否登记, 说明)。

    已有排队或执行中的恢复时，不再受理任何请求；同类请求在排队/执行中也不重复登记（防连点）。
    """
    ops = connect_ops()
    try:
        busy = ops.execute("SELECT * FROM backup_requests WHERE state IN (?,?) ORDER BY id",
                           (REQUEST_PENDING, REQUEST_RUNNING)).fetchall()
        if any(row["action"] == ACTION_RESTORE for row in busy):
            return False, "正在恢复数据，请等恢复完成后再操作"
        if action == ACTION_RESTORE and busy:
            return False, "还有备份/校验在排队或执行中，请等它完成后再恢复"
        if any(row["action"] == action and row["backup_id"] == backup_id for row in busy):
            return False, f"已有一个「{ACTION_NAMES[action]}」在排队或执行中，不用重复点"
        ops.execute("INSERT INTO backup_requests(action, backup_id, requested_by, requested_at) VALUES (?,?,?,?)",
                    (action, backup_id, actor, now_text()))
        ops.commit()
        return True, f"已提交「{ACTION_NAMES[action]}」，后台几秒内开始执行，本页会自动刷新显示进度与结果"
    finally:
        ops.close()


def _finish_request(request_id, state, result):
    ops = connect_ops()
    try:
        ops.execute("UPDATE backup_requests SET state=?, finished_at=?, result=? WHERE id=?",
                    (state, now_text(), result[:2000], request_id))
        ops.commit()
    finally:
        ops.close()


def run_pending_request():
    """执行最早的一个排队请求，返回是否执行了。由后台进程调用。"""
    ops = connect_ops()
    try:
        request = ops.execute("SELECT * FROM backup_requests WHERE state=? ORDER BY id LIMIT 1",
                              (REQUEST_PENDING,)).fetchone()
        if request is None:
            return False
        ops.execute("UPDATE backup_requests SET state=?, started_at=? WHERE id=?",
                    (REQUEST_RUNNING, now_text(), request["id"]))
        ops.commit()
    finally:
        ops.close()
    try:
        if request["action"] == ACTION_BACKUP:
            ok, _backup_id, detail = create_backup(TRIGGER_MANUAL, request["requested_by"])
        elif request["action"] == ACTION_VERIFY:
            problems = verify_backup(request["backup_id"], full=True)
            ok, detail = not problems, ("完整校验通过" if not problems else "完整校验不通过：" + "；".join(problems))
        else:
            from main.restore import restore_backup  # 延迟导入，避免循环
            outcome = restore_backup(request["backup_id"], request["requested_by"], request_id=request["id"])
            ok, detail = outcome["ok"], outcome["summary"]
    except Exception as error:  # noqa: BLE001
        ok, detail = False, f"{type(error).__name__}：{error}"
    _finish_request(request["id"], REQUEST_DONE if ok else REQUEST_FAILED, detail)
    return True


def run_backup_duties(_connection=None):
    """后台进程定时调用（约每 15 秒）：先执行页面请求，再核对清单与备份目录，再看定时备份是否到点。

    参数 _connection 是后台进程的主库连接（定时动作的统一签名），这里不用：备份与恢复各自开连接。
    """
    if run_pending_request():
        return
    settings = load_settings()
    sync_catalog(settings.backup_dir)  # 清单与备份目录对一下（目录被挪走/新挂上已有备份），页面上的状态随之更新
    ops = connect_ops()
    try:
        slot = due_slot(ops, settings, factory_now())
        if slot is None:
            return
        _set_state(ops, _STATE_LAST_SLOT, slot.isoformat())  # 先记下：失败也不在同一时刻反复重试，等下一个时刻或手动
        ops.commit()
    finally:
        ops.close()
    create_backup(TRIGGER_SCHEDULED, SYSTEM_ACTOR)


def recover_interrupted():
    """后台进程启动时调用：上次进程中断时停在「执行中」的请求与备份记为失败，清掉半截目录与恢复维护标记。"""
    from main.restore import clear_maintenance_flag  # 延迟导入，避免循环
    ops = connect_ops()
    try:
        for run in ops.execute("SELECT * FROM backup_runs WHERE state=?", (RUN_RUNNING,)).fetchall():
            remove_path(snapshot_dir(run["location"], run["id"]) + PARTIAL_SUFFIX)
            ops.execute("UPDATE backup_runs SET state=?, finished_at=?, detail=? WHERE id=?",
                        (RUN_FAILED, now_text(), "后台进程中断，备份未完成", run["id"]))
        ops.execute("UPDATE backup_requests SET state=?, finished_at=?, result=? WHERE state=?",
                    (REQUEST_FAILED, now_text(), "后台进程中断，未执行完；如需要请重新提交", REQUEST_RUNNING))
        ops.execute("UPDATE restore_log SET state='failed', finished_at=?, detail=COALESCE(detail,'')||? WHERE state='running'",
                    (now_text(), "；后台进程中断，恢复未完成。可从清单里的「恢复前自动备份」恢复回恢复前的状态，或重新恢复"))
        ops.commit()
    finally:
        ops.close()
    clear_maintenance_flag()


# ---------------------------------------------------------------- 页面数据

def format_bytes(size):
    if size is None:
        return "—"
    for unit in ("B", "KB", "MB", "GB"):
        if size < 1024 or unit == "GB":
            return f"{size:.0f} {unit}" if unit == "B" else f"{size:.1f} {unit}"
        size /= 1024
    return f"{size:.1f} GB"


def alert_status():
    """首页告警用：最近连续失败了几次（所有触发方式按时间倒序数，遇到成功为止）。"""
    ops = connect_ops()
    try:
        rows = ops.execute("SELECT id, state, started_at, detail FROM backup_runs WHERE state IN (?,?,?,?) "
                           "ORDER BY started_epoch DESC LIMIT 50", (RUN_OK, RUN_FAILED, RUN_DELETED, RUN_MISSING)).fetchall()
    finally:
        ops.close()
    failures = []
    for row in rows:
        if row["state"] != RUN_FAILED:
            break
        failures.append(row)
    last_success = next((row["started_at"] for row in rows if row["state"] != RUN_FAILED), None)
    return {"consecutive_failures": len(failures), "alert": len(failures) >= CONSECUTIVE_FAILURE_ALERT,
            "last_failure": failures[0]["detail"] if failures else "", "last_success_at": last_success}


def list_runs(limit=200):
    ops = connect_ops()
    try:
        return [dict(row) for row in ops.execute(
            "SELECT * FROM backup_runs WHERE state<>? ORDER BY started_epoch DESC LIMIT ?", (RUN_DELETED, limit))]
    finally:
        ops.close()


def find_run(backup_id):
    ops = connect_ops()
    try:
        row = ops.execute("SELECT * FROM backup_runs WHERE id=?", (backup_id,)).fetchone()
        return dict(row) if row else None
    finally:
        ops.close()


def list_requests(limit=20):
    ops = connect_ops()
    try:
        return [dict(row) for row in ops.execute("SELECT * FROM backup_requests ORDER BY id DESC LIMIT ?", (limit,))]
    finally:
        ops.close()


def list_restores(limit=20):
    ops = connect_ops()
    try:
        return [dict(row) for row in ops.execute("SELECT * FROM restore_log ORDER BY id DESC LIMIT ?", (limit,))]
    finally:
        ops.close()


# ---------------------------------------------------------------- 命令行

def _print_runs():
    for run in list_runs():
        print(f"{run['id']}\t{RUN_STATE_NAMES.get(run['state'], run['state'])}\t{TRIGGER_NAMES.get(run['trigger'], run['trigger'])}"
              f"\t{run['started_at'][:19]}\t{format_bytes(run['total_bytes'])}\t校验：{run['verify_state'] or '—'}"
              f"\t{run['location']}")


def main(argv):
    parser = argparse.ArgumentParser(prog="python -m main.backup", description="主系统数据备份与恢复（工单 #7）")
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("list", help="列出备份点")
    commands.add_parser("run", help="立即备份一次")
    verify = commands.add_parser("verify", help="校验一个备份点")
    verify.add_argument("backup_id")
    verify.add_argument("--full", action="store_true", help="照片等文件也逐个重算 SHA-256")
    restore = commands.add_parser("restore", help="恢复到一个备份点（含恢复前自动备份与摆渡包重放）")
    restore.add_argument("backup_id")
    restore.add_argument("--backup-dir", help="备份目录（新机器上恢复时指向已有的备份存储；会同时存为本机备份设置）")
    restore.add_argument("--actor", default="命令行", help="写进恢复留痕的操作人")
    restore.add_argument("--yes", action="store_true", help="不再交互确认（脚本里用）")
    args = parser.parse_args(argv)
    if hasattr(sys.stdout, "reconfigure"):
        sys.stdout.reconfigure(encoding="utf-8")
    database.initialize()
    if args.command == "list":
        sync_catalog()
        _print_runs()
        return 0
    if args.command == "run":
        ok, _backup_id, detail = create_backup(TRIGGER_MANUAL, "命令行")
        print(detail)
        return 0 if ok else 1
    if args.command == "verify":
        sync_catalog()
        problems = verify_backup(args.backup_id, full=args.full)
        print("校验通过" if not problems else "校验不通过：" + "；".join(problems))
        return 0 if not problems else 1
    if args.backup_dir:
        current = load_settings()  # 只改备份目录，其余设置保持
        values = {"enabled": "1" if current.enabled else "0", "frequency": current.frequency,
                  "weekday": str(current.weekday), "time": current.time_text,
                  "retention_days": str(current.retention_days),
                  "archive_retention_days": str(current.archive_retention_days), "backup_dir": args.backup_dir}
        save_settings(values, args.actor)
    sync_catalog()
    if not args.yes:
        typed = input(f"将把本机数据恢复到备份点 {args.backup_id}（先自动备份当前状态）。确认请再输入一遍备份编号：")
        if typed.strip() != args.backup_id:
            print("输入不一致，未恢复")
            return 1
    from main.restore import restore_backup
    outcome = restore_backup(args.backup_id, args.actor)
    print(outcome["summary"])
    return 0 if outcome["ok"] else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
