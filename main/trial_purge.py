# -*- coding: utf-8 -*-
"""试运行数据清理工具（主系统，内网；工单 #11 第 8 条）。

在双端架构里的位置：一次性的运维命令行工具，只在【正式投产前】由系统运维员执行：把试点/试运行期间指定设备的
点检数据清掉，让正式投产从干净的账开始。不提供网页入口（第 1 条：审计与历史在应用界面里任何角色都不能删改）。

清什么（按设备，范围用设备编号清单或试点标签圈定）：
  点检记录（submissions / submission_items，含后台更正与补充上报的版本）、标红（flags）、异常事件（abnormal_events）
  及删项迁移记录、班次例外（shift_exceptions，含批量免检的条目）、漏检结论（missed_shift_verdicts）、
  「有疑问」标记（record_queries）、期后修订单（post_close_revisions）、照片登记与照片文件（原图、工作副本）、
  独立指纹库里这些设备的指纹（photo_fingerprints）。
不清什么：
  设备档案本身（device_id、编号、令牌、应检班次、状态历史）——设备照常进入正式期；
  只追加的留痕（audit_log、record_corrections、flag_reviews、export_audit 等，库里触发器禁止删改）——
  试运行期间谁改过什么照样可查，清理动作本身也记进 trial_purges 与 audit_log；
  摆渡导入流水、已导入包归档、点检月汇总包文件——属于运维档案，按各自的保留期处理；
  采集端本机的临时数据——采集端只是外网临时采集点，按其自身的清理口径处理。

保险：
  - 必须给 --confirm 与提示一致的确认词，且先打印将清理的条数（--dry-run 只打印不清）；
  - 部署配置设 TRIAL_PURGE_DISABLED=1（正式投产时设上）后本工具一律拒绝执行；
  - 全部数据库改动在一个事务里，任何一步失败整体回滚；照片文件在事务提交后才删（删文件失败只记下、不影响库）。

用法（在仓库根目录执行）：
  python -m main.trial_purge --devices 101-01,101-02 --operator 运维员姓名 [--dry-run]
  python -m main.trial_purge --pilot-tag 首批试点 --operator 运维员姓名 --confirm 清理试运行数据
"""
import argparse
import json
import os
import sys

from main import database, fingerprint_store, photo_store
from main.database import now_text, record_audit

CONFIRM_WORD = "清理试运行数据"
DISABLE_ENV = "TRIAL_PURGE_DISABLED"

# 按设备清理的表与条件（顺序：先子表后主表）。submission_items / record_queries / flags 等经 submissions 关联的一并按设备清
_DEVICE_TABLES = (
    ("submission_items", "submission_id IN (SELECT id FROM submissions WHERE device_id IN ({marks}))"),
    ("record_queries", "device_id IN ({marks})"),
    ("post_close_revisions", "device_id IN ({marks})"),
    ("flags", "device_id IN ({marks})"),
    ("item_event_migrations", "device_id IN ({marks})"),
    ("abnormal_events", "device_id IN ({marks})"),
    ("shift_exceptions", "device_id IN ({marks})"),
    ("missed_shift_verdicts", "device_id IN ({marks})"),
    ("photo_files", "device_id IN ({marks})"),
    ("submissions", "device_id IN ({marks})"),
)


class PurgeRefused(Exception):
    pass


def resolve_devices(connection, codes=None, pilot_tag=None):
    """按编号清单或试点标签找设备。按编号时同编号的报废档案也算在内（试运行期间报废的设备同样要清）。"""
    if pilot_tag:
        rows = connection.execute("SELECT * FROM devices WHERE pilot_tag=? ORDER BY code, id", (pilot_tag,)).fetchall()
        return rows, f"试点标签「{pilot_tag}」"
    codes = [code.strip() for code in (codes or []) if code.strip()]
    if not codes:
        raise PurgeRefused("请用 --devices 给出设备编号，或用 --pilot-tag 给出试点标签")
    rows = connection.execute(f"SELECT * FROM devices WHERE code IN ({','.join('?' * len(codes))}) ORDER BY code, id",
                              codes).fetchall()
    missing = sorted(set(codes) - {row["code"] for row in rows})
    if missing:
        raise PurgeRefused(f"这些编号不在设备名单里：{'、'.join(missing)}")
    return rows, "设备编号：" + "、".join(codes)


def count_targets(connection, device_ids):
    """各表将清理的条数 + 指纹条数。"""
    marks = ",".join("?" * len(device_ids))
    counts = {table: connection.execute(f"SELECT COUNT(*) AS n FROM {table} WHERE {where.format(marks=marks)}",
                                        device_ids).fetchone()["n"] for table, where in _DEVICE_TABLES}
    fingerprints = fingerprint_store.connect()
    try:
        counts["photo_fingerprints"] = fingerprints.execute(
            f"SELECT COUNT(*) AS n FROM photo_fingerprints WHERE device_id IN ({marks})", device_ids).fetchone()["n"]
    finally:
        fingerprints.close()
    return counts


def purge(connection, devices, scope_text, operator, note=""):
    """执行清理，返回 (各表条数, 删除的照片文件数)。保险检查由调用方（命令行入口）先做。"""
    if os.environ.get(DISABLE_ENV) == "1":
        raise PurgeRefused(f"已设 {DISABLE_ENV}=1（正式投产后关闭），拒绝清理")
    device_ids = [device["id"] for device in devices]
    if not device_ids:
        raise PurgeRefused("范围内没有设备")
    marks = ",".join("?" * len(device_ids))
    counts = count_targets(connection, device_ids)
    photos = connection.execute(f"SELECT name, partition FROM photo_files WHERE device_id IN ({marks})",
                                device_ids).fetchall()
    try:
        for table, where in _DEVICE_TABLES:
            connection.execute(f"DELETE FROM {table} WHERE {where.format(marks=marks)}", device_ids)
        connection.execute(
            "INSERT INTO trial_purges(scope_text, device_ids_json, counts_json, executed_by, executed_at, note)"
            " VALUES (?,?,?,?,?,?)", (scope_text, json.dumps(device_ids), json.dumps(counts, ensure_ascii=False),
                                      operator, now_text(), note))
        record_audit(connection, operator, "试运行数据清理",
                     f"{scope_text}（{len(device_ids)} 台）："
                     + "、".join(f"{table} {n}" for table, n in counts.items()) + (f"；{note}" if note else ""))
        connection.commit()
    except Exception:
        connection.rollback()
        raise
    fingerprints = fingerprint_store.connect()
    try:
        fingerprints.execute(f"DELETE FROM photo_fingerprints WHERE device_id IN ({marks})", device_ids)
        fingerprints.commit()
    finally:
        fingerprints.close()
    removed = 0
    for photo in photos:   # 库已提交才删文件：删一半失败也不会出现「库里有记录、文件没了」
        for path in (photo_store.original_path(photo["partition"], photo["name"]),
                     photo_store.work_path(photo["partition"], photo["name"]),
                     photo_store.legacy_path(photo["name"])):
            try:
                if photo_store._remove_file(path):
                    removed += 1
            except OSError as error:
                print(f"照片文件 {os.path.basename(path)} 删除失败（库里已清，文件请人工处理）：{error}", flush=True)
    return counts, removed


def main(argv=None):
    parser = argparse.ArgumentParser(prog="python -m main.trial_purge", description="试运行数据清理（仅正式投产前）")
    parser.add_argument("--devices", help="设备编号，逗号分隔")
    parser.add_argument("--pilot-tag", help="试点标签（设备详情页由管理员设置）")
    parser.add_argument("--operator", required=True, help="执行人（写进清理记录与操作留痕）")
    parser.add_argument("--note", default="", help="备注")
    parser.add_argument("--dry-run", action="store_true", help="只统计将清理的条数，不清理")
    parser.add_argument("--confirm", default="", help=f"确认词，必须是「{CONFIRM_WORD}」")
    args = parser.parse_args(argv)
    database.initialize()
    connection = database.connect()
    try:
        devices, scope_text = resolve_devices(connection, (args.devices or "").split(","), args.pilot_tag)
        if not devices:
            raise PurgeRefused(f"{scope_text} 下没有设备")
        counts = count_targets(connection, [device["id"] for device in devices])
        print(f"范围：{scope_text}，共 {len(devices)} 台设备", flush=True)
        for table, n in counts.items():
            print(f"  {table}: {n}", flush=True)
        if args.dry_run:
            print("（--dry-run：未清理）", flush=True)
            return 0
        if args.confirm != CONFIRM_WORD:
            raise PurgeRefused(f"未清理：请加 --confirm {CONFIRM_WORD}（确认词不符）")
        counts, removed = purge(connection, devices, scope_text, args.operator, args.note)
        print(f"已清理，删除照片文件 {removed} 个；清理记录与操作留痕已写入", flush=True)
        return 0
    except PurgeRefused as refused:
        print(str(refused), file=sys.stderr, flush=True)
        return 2
    finally:
        connection.close()


if __name__ == "__main__":
    sys.exit(main())
