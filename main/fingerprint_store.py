# -*- coding: utf-8 -*-
"""照片指纹独立库（主系统，内网）：精确哈希 + 感知哈希 + 关联元数据，长期保存（工单 #2 范围 4）。

在双端架构里的位置：后台照片处理任务（main/worker.py → main/ferry_import.py 的 process_photo）每处理一张照片，
就把它的指纹写进本库；铭牌照查重（需求§2 第③层）只查本库，不回读原图。

为什么单独建库（项目方 2026-12-11 定）：原图只保留 2 个月就轮换清理（main/photo_store.py），
而查重要跟这台设备「所有历史」铭牌照比——指纹必须比照片活得久。所以指纹存在独立的 SQLite 文件
（默认 MAIN_DATA/fingerprints.db，可用 FINGERPRINT_DB 指定），与照片文件存储、主业务库都解耦：
  - 不随照片轮换清理，随点检记录长期保存（与点检记录同口径，保留年数待明确清单第 1 项）；
  - 体积很小（每张照片一行，约 300 字节），长期保存没有压力；
  - 备份/迁移时可以单独拷走。

每行记一张照片：照片名、类别（铭牌/故障）、设备、点检记录、班次、服务器收到时间、EXIF 拍摄时间、
文件 SHA-256（同一文件原样重传必然相同）、均值感知哈希（缩放/转码后仍相近）。
感知哈希命中只标红待人工复核，不自动定罪（需求§2 既定口径），判定与标红在 main/ferry_import.py。
"""
import os
import sqlite3

from main.database import PATHS
from common.sqlite_support import LOCK_WAIT_SECONDS, enable_wal_mode

PHOTO_KIND_PLATE = "plate"   # 设备标识牌（铭牌）照片：参与查重
PHOTO_KIND_FAULT = "fault"   # 故障照片：只存指纹备查，不查重（需求§2 的查重只针对铭牌照）

SCHEMA = """
CREATE TABLE IF NOT EXISTS photo_fingerprints(
    photo_name TEXT PRIMARY KEY,          -- 主系统生成的照片名，与 photo_files.name 对应
    kind TEXT NOT NULL,                   -- plate 铭牌照 / fault 故障照片
    device_id INTEGER NOT NULL, device_code TEXT NOT NULL,
    submission_id INTEGER NOT NULL,       -- 主业务库 submissions.id（照片首次出现的那一版）
    submission_uuid TEXT,                 -- 点检记录编号（工单 #8 起；旧库此列叫 pkg_id，初始化时改名），跨库追溯用
    biz_date TEXT NOT NULL, shift_key TEXT NOT NULL,
    received_at TEXT NOT NULL,            -- 服务器收到时间（需求§2 第①层：权威时间）
    exif_taken_at TEXT,                   -- EXIF 拍摄时间，没有为空
    sha256 TEXT NOT NULL,                 -- 文件哈希
    average_hash TEXT,                    -- 64 位均值感知哈希（16 位十六进制），算不出为空
    recorded_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_fingerprints_device ON photo_fingerprints(device_id, kind);
CREATE INDEX IF NOT EXISTS idx_fingerprints_sha256 ON photo_fingerprints(sha256);
"""


def database_file():
    return os.environ.get("FINGERPRINT_DB") or os.path.join(PATHS.data_dir, "fingerprints.db")


def connect():
    connection = sqlite3.connect(database_file(), timeout=LOCK_WAIT_SECONDS)
    connection.row_factory = sqlite3.Row
    return connection


def initialize():
    connection = connect()
    enable_wal_mode(connection)
    columns = {row["name"] for row in connection.execute("PRAGMA table_info(photo_fingerprints)")}
    if "pkg_id" in columns and "submission_uuid" not in columns:  # 旧库升级（工单 #8 记录编号改名）
        try:
            connection.execute("ALTER TABLE photo_fingerprints RENAME COLUMN pkg_id TO submission_uuid")
        except sqlite3.OperationalError as error:
            if "no such column" not in str(error) and "duplicate column" not in str(error):
                raise
    connection.executescript(SCHEMA)
    connection.commit()
    connection.close()


def record(fingerprint):
    """写入（或覆盖同名照片的）一条指纹并立即提交。照片处理任务重跑时覆盖同一行，不会重复。"""
    connection = connect()
    try:
        connection.execute(
            "INSERT OR REPLACE INTO photo_fingerprints(photo_name, kind, device_id, device_code, submission_id, submission_uuid,"
            " biz_date, shift_key, received_at, exif_taken_at, sha256, average_hash, recorded_at)"
            " VALUES (:photo_name, :kind, :device_id, :device_code, :submission_id, :submission_uuid, :biz_date, :shift_key,"
            " :received_at, :exif_taken_at, :sha256, :average_hash, :recorded_at)", fingerprint)
        connection.commit()
    finally:
        connection.close()


def plate_history(device_id, exclude_photo, biz_date, shift_key):
    """该设备【其他班次】的历史铭牌照指纹（最近的在前）。同一班次内修改版本重传同一张照片是正常的，不参与比对。"""
    connection = connect()
    try:
        return connection.execute(
            "SELECT * FROM photo_fingerprints WHERE device_id=? AND kind=? AND photo_name<>? "
            "AND NOT (biz_date=? AND shift_key=?) ORDER BY biz_date DESC, received_at DESC",
            (device_id, PHOTO_KIND_PLATE, exclude_photo, biz_date, shift_key)).fetchall()
    finally:
        connection.close()


def count():
    connection = connect()
    try:
        return connection.execute("SELECT COUNT(*) AS n FROM photo_fingerprints").fetchone()["n"]
    finally:
        connection.close()
