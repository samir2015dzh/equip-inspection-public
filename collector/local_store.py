# -*- coding: utf-8 -*-
"""采集端（外网）本地存储与配置包接收。

在双端架构里的位置：采集端只保存「让操作者能填表」所需的最少数据——
  - 配置副本：全部来自主系统下发的配置包，采集端不自行维护（退回机制工单 #4 已取消）。工单 #8 第 1 条定死为
    白名单五类：有效令牌（含已作废令牌的摘要清单，工单 #6 旧标签扫码据此提示「该标签已作废，请使用新标签」）、
    精简模板、设备当前状态、最近 1–2 个班次的提交状态与待更正提示、设备当前未关闭的异常项；
    历史点检明细、历史照片、月度矩阵、完整台账一律不在外网；
  - 本机提交记录：用于本班修改时预填上一版内容、算版本号、提醒「本班已提交过」、给操作者看本班已填内容
    （需求「操作者入口单向：只能看自己这台设备」；工单 #8 第 1 条：只看本班，历史归档只在内网查）。
    已打包送走的记录保留 LOCAL_RECORD_RETENTION_SECONDS（2 天，覆盖迟交护栏与网络重发）后由后台例行清理；
    每条记录以 submission_uuid（全局唯一，收下时生成）标识，随摆渡包进主系统，主系统按它逐条去重（工单 #8 第 3 条）；
  - 表单打开记录 form_opens：扫码打开填表页时由服务端记下打开时刻与当时可选的班次，提交时据此校验
    （工单 #4 第 4 条 Q7：跨班提交算原班次的锚点是服务端记录的打开时刻，不由手机自报）；
  - 待打包任务队列（common/task_queue.py 的 task_queue 表）与照片暂存区 spool/（工单 #2）；
  - 工单 #9：本班首次提交下发的修改凭证 edit_token 只存摘要（submissions.edit_token_hash，明文只在原提交手机上）；
    非原终端的「追加异常补充上报」单独记在 supplements 表（与本班版本链分开，不占版本号）；
    防滥用的计数、留痕与滑块验证数据（guard_hits / guard_events / slider_challenges / slider_passes，
    规则见 collector/abuse_guard.py）。

工单 #12：配置副本多收三个白名单字段——设备的免检止期 status_until（扫码页展示起止期）、未关闭异常项的点检项编号
（open_abnormal_json 里的 item_id，填表页据此高亮与预选「异常」）、点检项的关键安全项标记 safety_critical；
故障照最多 3 张，暂存区文件名 fault_<点检项编号>.jpg、fault_<点检项编号>_2.jpg、fault_<点检项编号>_3.jpg。

照片在采集端只「暂存到打包为止」：提交时照片完整收下并落盘到 spool/<submission_uuid>/ 才算收妥（工单 #2 范围 2：
照片落盘后才许显示提交成功）；后台进程把它封进加密摆渡包放进 outbox 后，立即删除暂存目录。
外网侧不长期保留照片副本（减少外网暴露面），这一点与 v0 以来的口径一致。
"""
import json
import os
import shutil
import sqlite3
from datetime import datetime

from common.business_calendar import factory_now
from common.ferry_package import (KIND_CONFIG, PackageRejected, archive_package, list_ready_packages, open_package,
                                  read_passphrase_from_env)
from collector.abuse_guard import GUARD_SCHEMA
from common.task_queue import QUEUE_SCHEMA, STATE_FAILED, STATE_PENDING, STATE_RUNNING
from common.sqlite_support import LOCK_WAIT_SECONDS, enable_wal_mode

SCHEMA = """
CREATE TABLE IF NOT EXISTS config_meta(key TEXT PRIMARY KEY, value TEXT);
CREATE TABLE IF NOT EXISTS templates(
    id INTEGER PRIMARY KEY, name TEXT,
    version INTEGER);                     -- 主系统现行版本号（工单 #10），提交时回带，主系统据此固化记录所用的版本
CREATE TABLE IF NOT EXISTS template_items(
    id INTEGER PRIMARY KEY,               -- 与主系统点检项编号一致（随配置包下发）
    template_id INTEGER, seq INTEGER, part TEXT, name TEXT, standard TEXT, method TEXT,
    fill_kind TEXT, range_low REAL, range_high REAL, range_unit TEXT,
    low_inclusive INTEGER NOT NULL DEFAULT 1, high_inclusive INTEGER NOT NULL DEFAULT 1,  -- 范围开闭（工单 #10 第 5 条）
    required INTEGER NOT NULL DEFAULT 0,  -- 数值/文字项必填（工单 #10 第 6 条）
    safety_critical INTEGER NOT NULL DEFAULT 0); -- 关键安全项：「本组全部正常」不覆盖，须逐项确认（工单 #12 第 2 条）
CREATE TABLE IF NOT EXISTS devices(
    code TEXT PRIMARY KEY, name TEXT, division TEXT, team TEXT, template_id INTEGER,
    device_id INTEGER,                    -- 主系统设备档案的不可变主键（工单 #11 第 5 条），提交时回带；老版本主系统的包没有，为空
    qr_token TEXT UNIQUE, shift_plan_names TEXT,
    status TEXT, status_since TEXT,       -- 工单 #8 白名单③：设备当前状态（在用/闲置/封存/停运）及起始日
    status_until TEXT,                    -- 工单 #12 第 8 条：该状态的止期（为空=长期，手动改回在用才恢复）
    recent_shifts_json TEXT,              -- 白名单④：最近 1–2 个班次主系统已收到的情况与待更正提示（JSON 列表）
    open_abnormal_json TEXT               -- 白名单⑤：当前未关闭的异常项与开始时刻（JSON 列表，持续时长按此刻现算）
);
CREATE TABLE IF NOT EXISTS submissions(
    submission_uuid TEXT PRIMARY KEY,     -- 本条提交的全局唯一编号（收下时生成），主系统据此幂等去重（工单 #8 第 3 条）
    device_code TEXT, biz_date TEXT, shift_key TEXT, version INTEGER,
    signer TEXT, received_at TEXT, return_id INTEGER,  -- return_id：旧数据（退回机制工单 #4 已取消，不再写入）
    results_json TEXT,                    -- 逐项结果（不含照片），本班修改时用来预填与比对
    client_submit_id TEXT,                -- 页面生成的本次提交编号：网络断了重发同一份时据此认出「已收过」，不生成重复版本
    edit_token_hash TEXT                  -- 工单 #9 第 2 条：本班修改凭证的 SHA-256 摘要。首次提交生成、本班各版本沿用；
                                          -- 为空=升级前的旧记录（不要求凭证，照旧可改）
);
CREATE TABLE IF NOT EXISTS supplements(    -- 工单 #9 第 2 条：非原终端的「追加异常补充上报」（关联本班记录，不覆盖原记录）
    submission_uuid TEXT PRIMARY KEY,     -- 记录编号，随摆渡包进主系统逐条去重（与提交同一套编号空间）
    device_code TEXT, biz_date TEXT, shift_key TEXT,
    signer TEXT, received_at TEXT,
    results_json TEXT,                    -- 补报的异常项（不含照片）：[{item_id, item_name, note}]
    client_submit_id TEXT UNIQUE          -- 页面生成的提交编号：重发同一份时认出「已收过」
);
CREATE TABLE IF NOT EXISTS exceptions(
    submission_uuid TEXT PRIMARY KEY, device_code TEXT, biz_date TEXT, shift_key TEXT, reason TEXT, declarer TEXT, declared_at TEXT);
CREATE TABLE IF NOT EXISTS form_opens(     -- 工单 #4 第 4 条：服务端记录的表单打开时刻（Q7 跨班算原班次的锚点）
    open_id TEXT PRIMARY KEY,             -- 随机编号，随表单提交带回
    device_code TEXT NOT NULL,
    opened_at TEXT NOT NULL,              -- 服务器时间，不取手机时间
    choices TEXT NOT NULL                 -- 打开时可选的班次（JSON 列表，如 ["2026-12-21.night", ...]）
);
CREATE TABLE IF NOT EXISTS revoked_tokens(  -- 工单 #6：主系统下发的已作废令牌（只有摘要），旧标签扫码据此明确提示
    token_hash TEXT PRIMARY KEY,          -- 令牌明文的 SHA-256
    device_code TEXT, device_name TEXT,   -- 所属设备（标签上本就印着），提示里回显，方便操作者找新标签
    kind TEXT,                            -- reissued 作废重发 / retired 设备停用（报废）
    revoked_at TEXT);
CREATE TABLE IF NOT EXISTS config_imports(
    filename TEXT PRIMARY KEY, result TEXT, detail TEXT, processed_at TEXT);
""" + QUEUE_SCHEMA + GUARD_SCHEMA

# 旧库升级：CREATE TABLE IF NOT EXISTS 不会给已有表补列，这里逐个补上后加的列（列名: 列定义）。
# 工单 #11 第 5 条：各本机记录表加 device_id（编号可复用，本机记录按「编号 + device_id」归属，见 collector/app.py）
_ADDED_COLUMNS = {"submissions": {"client_submit_id": "TEXT", "edit_token_hash": "TEXT", "device_id": "INTEGER"},
                  "supplements": {"device_id": "INTEGER"}, "exceptions": {"device_id": "INTEGER"},
                  "form_opens": {"device_id": "INTEGER"},
                  # 工单 #10：模板版本号、范围开闭、必填
                  "templates": {"version": "INTEGER"},
                  "template_items": {"low_inclusive": "INTEGER NOT NULL DEFAULT 1",
                                     "high_inclusive": "INTEGER NOT NULL DEFAULT 1",
                                     "required": "INTEGER NOT NULL DEFAULT 0",
                                     "safety_critical": "INTEGER NOT NULL DEFAULT 0"},   # 工单 #12 第 2 条
                  "devices": {"status": "TEXT", "status_since": "TEXT", "recent_shifts_json": "TEXT",
                              "open_abnormal_json": "TEXT", "device_id": "INTEGER",
                              "status_until": "TEXT"}}   # 工单 #12 第 8 条
# 旧库升级：工单 #8 把每条记录的编号从「包编号 pkg_id」改名为 submission_uuid（一个包从此可装多条记录）。
# 值不变（旧记录本来就是一条一包，包编号即记录编号），只改列名。表: (旧列名, 新列名)
_RENAMED_COLUMNS = {"submissions": ("pkg_id", "submission_uuid"), "exceptions": ("pkg_id", "submission_uuid")}


# 后台进程处理的任务种类（网页收下记录时登记，collector/worker.py 切分封包）
TASK_PACKAGE_SUBMISSION = "package_submission"   # 把一次提交（含暂存照片）封进摆渡包
TASK_PACKAGE_EXCEPTION = "package_exception"     # 把一次免检申报封进摆渡包
TASK_PACKAGE_SUPPLEMENT = "package_supplement"   # 工单 #9：把一次追加异常补充上报（含暂存照片）封进摆渡包
PACKAGE_TASK_KINDS = (TASK_PACKAGE_SUBMISSION, TASK_PACKAGE_EXCEPTION, TASK_PACKAGE_SUPPLEMENT)
# 带照片暂存目录的任务种类：收到时刻在任务的 received_at 里，封包后删暂存目录
SPOOLED_TASK_KINDS = (TASK_PACKAGE_SUBMISSION, TASK_PACKAGE_SUPPLEMENT)


def task_received_at(task_kind, task_payload):
    """打包任务对应记录的收到时刻（心跳报「最早一条还没封包的记录」用）：提交与补充上报在 received_at，申报在 declared_at。"""
    if task_kind in SPOOLED_TASK_KINDS:
        return task_payload["received_at"]
    return task_payload["content"]["declared_at"]


def task_record_uuid(task_payload):
    """打包任务对应的记录编号。工单 #8 之前登记的任务里叫 pkg_id（升级时还在排队的照样能打包）。"""
    return task_payload.get("submission_uuid") or task_payload.get("pkg_id")


class CollectorPaths:
    def __init__(self):
        base = os.path.dirname(os.path.abspath(__file__))
        self.data_dir = os.environ.get("COLLECTOR_DATA", os.path.join(base, "data"))
        self.ferry_outbox = os.environ.get("FERRY_OUTBOX", os.path.join(base, "..", "bus", "outbox"))
        self.config_inbox = os.environ.get("CONFIG_INBOX", os.path.join(base, "..", "bus", "config-inbox"))
        self.database_file = os.path.join(self.data_dir, "collector.db")
        self.config_done_dir = os.path.join(self.data_dir, "config-imported")
        self.config_rejected_dir = os.path.join(self.data_dir, "config-rejected")
        # 照片暂存区：每次提交一个子目录（以包编号命名），打包进 outbox 后删除
        self.spool_dir = os.path.join(self.data_dir, "spool")

    def ensure(self):
        for path in (self.data_dir, self.ferry_outbox, self.config_inbox, self.config_done_dir, self.config_rejected_dir,
                     self.spool_dir):
            os.makedirs(path, exist_ok=True)


PATHS = CollectorPaths()


def connect():
    connection = sqlite3.connect(PATHS.database_file, timeout=LOCK_WAIT_SECONDS)
    connection.row_factory = sqlite3.Row
    return connection


def _rename_old_columns(connection):
    """旧库列改名（见 _RENAMED_COLUMNS）。必须在建表脚本之前做：建表脚本里的索引用的是新列名。

    网页进程与后台进程同时启动、同时改名：另一方已改过的，本方会发现旧列已不在，不算错。
    """
    for table, (old, new) in _RENAMED_COLUMNS.items():
        columns = {row["name"] for row in connection.execute(f"PRAGMA table_info({table})")}
        if old in columns and new not in columns:
            try:
                connection.execute(f"ALTER TABLE {table} RENAME COLUMN {old} TO {new}")
            except sqlite3.OperationalError as error:
                if "no such column" not in str(error) and "duplicate column" not in str(error):
                    raise


def initialize():
    PATHS.ensure()
    connection = connect()
    enable_wal_mode(connection)
    _rename_old_columns(connection)
    connection.executescript(SCHEMA)
    for table, columns in _ADDED_COLUMNS.items():
        existing = {row["name"] for row in connection.execute(f"PRAGMA table_info({table})")}
        for column, definition in columns.items():
            if column not in existing:
                try:
                    connection.execute(f"ALTER TABLE {table} ADD COLUMN {column} {definition}")
                except sqlite3.OperationalError as error:
                    # 网页进程与后台进程同时启动、同时补列：另一个进程已经补上了，不算错
                    if "duplicate column" not in str(error):
                        raise
    connection.execute("CREATE UNIQUE INDEX IF NOT EXISTS idx_submissions_client_id ON submissions(client_submit_id)")
    connection.commit()
    connection.close()


# ---------------------------------------------------------------- 照片暂存区

# 暂存目录写入过程中的临时后缀：整个目录写完、落盘后才改名为正式名，后台进程不会读到写了一半的照片。
_SPOOL_PARTIAL_SUFFIX = ".part"


def spool_path(submission_uuid):
    return os.path.join(PATHS.spool_dir, submission_uuid)


def write_spool(submission_uuid, files):
    """把本次提交的照片写进暂存区 spool/<submission_uuid>/，每个文件 fsync 落盘后整个目录原子改名。

    files：{暂存文件名: 字节}。返回正式目录路径。任何一步失败抛 OSError，并清掉写了一半的临时目录——
    调用方据此告诉操作者「没收妥，请重试」，绝不在照片没落盘时显示提交成功（工单 #2 范围 2）。
    """
    final_dir = spool_path(submission_uuid)
    partial_dir = final_dir + _SPOOL_PARTIAL_SUFFIX
    try:
        os.makedirs(partial_dir)
        for name, data in files.items():
            with open(os.path.join(partial_dir, name), "wb") as handle:
                handle.write(data)
                handle.flush()
                os.fsync(handle.fileno())
        os.replace(partial_dir, final_dir)
    except OSError:
        shutil.rmtree(partial_dir, ignore_errors=True)
        raise
    return final_dir


def remove_spool(submission_uuid):
    shutil.rmtree(spool_path(submission_uuid), ignore_errors=True)


def spool_bytes(submission_uuid):
    """暂存目录里照片的总字节数（切分封包时估算包体积用）；目录不在返回 0。"""
    directory = spool_path(submission_uuid)
    if not os.path.isdir(directory):
        return 0
    return sum(os.path.getsize(os.path.join(directory, name)) for name in os.listdir(directory))


def _apply_config(connection, config, applied_at):
    """用配置包整体替换本地配置副本（白名单五类，工单 #8 第 1 条）。旧令牌随之失效（需求：二维码可作废重发）。

    工单 #6：作废重发的旧标签、已停用（报废）设备的标签，扫码时按 revoked_tokens 明确提示，不再只是「二维码无效」。
    老版本主系统发来的包没有 revoked_tokens、设备状态等字段，按空处理（页面上不显示对应提示）。
    applied_at（采集端时钟）与包内 generated_at（主系统时钟）一起记下，心跳包回显给主系统比对双端时钟（工单 #8 第 4 条）。
    """
    for table in ("templates", "template_items", "devices", "revoked_tokens"):
        connection.execute(f"DELETE FROM {table}")
    for template in config["templates"]:
        # 老版本主系统的包没有版本号与开闭/必填：版本号为空（主系统按收到时刻生效的版本固化），开闭按闭区间、不必填
        connection.execute("INSERT INTO templates(id, name, version) VALUES (?,?,?)",
                           (template["id"], template["name"], template.get("version")))
        for item in template["items"]:
            connection.execute(
                "INSERT INTO template_items(id, template_id, seq, part, name, standard, method, fill_kind,"
                " range_low, range_high, range_unit, low_inclusive, high_inclusive, required, safety_critical)"
                " VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
                (item["id"], template["id"], item["seq"], item["part"], item["name"], item["standard"],
                 item["method"], item["fill_kind"], item["range_low"], item["range_high"], item["range_unit"],
                 1 if item.get("low_inclusive", True) else 0, 1 if item.get("high_inclusive", True) else 0,
                 1 if item.get("required") else 0, 1 if item.get("safety_critical") else 0))
    for device in config["devices"]:
        connection.execute(
            "INSERT INTO devices(code, device_id, name, division, team, template_id, qr_token, shift_plan_names, status,"
            " status_since, status_until, recent_shifts_json, open_abnormal_json) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)",
            (device["code"], device.get("device_id"), device["name"], device["division"], device["team"],
             device["template_id"],
             device["qr_token"], device["shift_plan_names"], device.get("status"), device.get("status_since"),
             device.get("status_until"),
             json.dumps(device.get("recent_shifts") or [], ensure_ascii=False),
             json.dumps(device.get("open_abnormal_items") or [], ensure_ascii=False)))
    for revoked in config.get("revoked_tokens") or []:
        connection.execute(
            "INSERT OR REPLACE INTO revoked_tokens(token_hash, device_code, device_name, kind, revoked_at) VALUES (?,?,?,?,?)",
            (revoked["token_hash"], revoked["device_code"], revoked["device_name"], revoked["kind"], revoked["revoked_at"]))
    for key, value in (("generated_at", config["generated_at"]), ("applied_at", applied_at)):
        connection.execute("INSERT INTO config_meta(key, value) VALUES (?, ?) "
                           "ON CONFLICT(key) DO UPDATE SET value=excluded.value", (key, value))


def import_config_inbox():
    """处理 CONFIG_INBOX 里的配置包：校验（与主系统导入同一套四道检查）→ 只接受比本地更新的 → 整体替换。

    返回已应用的包数。坏包移入隔离区并记 config_imports，不影响现有配置继续使用。
    """
    passphrase = read_passphrase_from_env()
    applied = 0
    connection = connect()
    try:
        for filename in list_ready_packages(PATHS.config_inbox):
            path = os.path.join(PATHS.config_inbox, filename)
            now_text = factory_now().isoformat(timespec="seconds")
            try:
                with open(path, "rb") as handle:
                    _, config = open_package(filename, handle.read(), passphrase, expected_kinds=(KIND_CONFIG,))
                for key in ("generated_at", "templates", "devices"):
                    if key not in config:
                        raise PackageRejected(f"配置包缺少 {key}")
                current = connection.execute("SELECT value FROM config_meta WHERE key='generated_at'").fetchone()
                incoming_time = datetime.fromisoformat(config["generated_at"])
                if current and datetime.fromisoformat(current["value"]) >= incoming_time:
                    result, detail = "skipped", "比本地配置旧，忽略（防止晚到的旧包回滚配置）"
                else:
                    # 应用时刻留全精度：与主系统生成时刻相减估双端时钟差，截到秒会凭空多出近 1 秒误差
                    _apply_config(connection, config, factory_now().isoformat())
                    result, detail = "applied", f"设备 {len(config['devices'])} 台"
                    applied += 1
                target_dir = PATHS.config_done_dir
            except (PackageRejected, ValueError, KeyError, TypeError) as error:
                connection.rollback()
                result, detail = "rejected", getattr(error, "reason", str(error))
                target_dir = PATHS.config_rejected_dir
                print(f"[采集端] 拒收配置包 {filename}：{detail}", flush=True)
            connection.execute("INSERT OR REPLACE INTO config_imports(filename, result, detail, processed_at) VALUES (?,?,?,?)",
                               (filename, result, detail, now_text))
            connection.commit()
            archive_package(path, target_dir, filename)
    finally:
        connection.close()
    return applied


# 表单打开记录保留时长：超过迟交护栏很久的打开记录已无用，例行清理掉（单位：秒，2 天）
FORM_OPEN_RETENTION_SECONDS = 2 * 24 * 3600


def purge_old_form_opens(connection, now):
    """清掉 2 天前的表单打开记录（后台进程例行清理时调用）。"""
    cutoff = datetime.fromtimestamp(now.timestamp() - FORM_OPEN_RETENTION_SECONDS, now.tzinfo).isoformat()
    connection.execute("DELETE FROM form_opens WHERE opened_at < ?", (cutoff,))
    connection.commit()


# 本机提交/申报记录保留时长（秒，2 天）：够覆盖本班修改、班后迟交护栏（2 小时）、网络重发认出「已收过」。
# 更早的历史只在内网主系统查（工单 #8 第 1 条：外网不留历史点检明细）。
LOCAL_RECORD_RETENTION_SECONDS = 2 * 24 * 3600
# 已处理配置包的归档只留最近这么多个（排查用），更早的删掉，免得外网磁盘上堆满旧配置
KEEP_CONFIG_PACKAGE_FILES = 50


def purge_old_local_records(connection, now):
    """清掉 2 天前、且已打包送走的本机提交、补充上报与申报记录。返回清理条数。

    暂存目录还在（照片还没打包，例如摆渡积压或打包失败待重试）的提交一律不动：那是还没送走的数据，
    删了记录会让暂存目录变成「无主」而被清掉，等于丢数据。
    """
    cutoff = datetime.fromtimestamp(now.timestamp() - LOCAL_RECORD_RETENTION_SECONDS, now.tzinfo).isoformat()
    removed = 0
    for row in connection.execute("SELECT submission_uuid FROM submissions WHERE received_at < ?", (cutoff,)).fetchall():
        if os.path.isdir(spool_path(row["submission_uuid"])):
            continue
        connection.execute("DELETE FROM submissions WHERE submission_uuid=?", (row["submission_uuid"],))
        removed += 1
    for row in connection.execute("SELECT submission_uuid FROM supplements WHERE received_at < ?", (cutoff,)).fetchall():
        if os.path.isdir(spool_path(row["submission_uuid"])):
            continue
        connection.execute("DELETE FROM supplements WHERE submission_uuid=?", (row["submission_uuid"],))
        removed += 1
    open_exceptions = {task_record_uuid(json.loads(row["payload_json"])) for row in connection.execute(
        "SELECT payload_json FROM task_queue WHERE kind=? AND state IN (?,?,?)",
        (TASK_PACKAGE_EXCEPTION, STATE_PENDING, STATE_RUNNING, STATE_FAILED))}
    for row in connection.execute("SELECT submission_uuid FROM exceptions WHERE declared_at < ?", (cutoff,)).fetchall():
        if row["submission_uuid"] in open_exceptions:
            continue
        connection.execute("DELETE FROM exceptions WHERE submission_uuid=?", (row["submission_uuid"],))
        removed += 1
    connection.commit()
    return removed


def prune_config_archives():
    """已处理的配置包归档只留最近 KEEP_CONFIG_PACKAGE_FILES 个（文件名按生成时间排序）。返回删除个数。"""
    removed = 0
    for directory in (PATHS.config_done_dir, PATHS.config_rejected_dir):
        names = list_ready_packages(directory)
        for name in names[:-KEEP_CONFIG_PACKAGE_FILES] if len(names) > KEEP_CONFIG_PACKAGE_FILES else []:
            try:
                os.remove(os.path.join(directory, name))
                removed += 1
            except OSError:
                pass
    return removed


def spool_owner_known(connection, submission_uuid):
    """暂存目录是否有主：本机提交或补充上报里有这个记录编号（后台进程清理无主暂存目录时用）。"""
    return any(connection.execute(f"SELECT 1 FROM {table} WHERE submission_uuid=?", (submission_uuid,)).fetchone()
               for table in ("submissions", "supplements"))


def load_results(submission_row):
    """取一条本机提交记录的逐项结果，转成 {点检项编号: 结果}。"""
    if submission_row is None:
        return {}
    return {result["item_id"]: result for result in json.loads(submission_row["results_json"])}
