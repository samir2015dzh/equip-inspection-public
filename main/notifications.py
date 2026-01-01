# -*- coding: utf-8 -*-
"""系统内通知（主系统，内网）。

在双端架构里的位置：主系统内部的通知清单；对外只读 API 的通知拉取接口（main/api_v1.py，工单 #5 第 2 条）
把本表与标红、漏检结论、失败任务合并成一条按时间排序的通知流供外部系统拉取。标红待复核、漏检名单各有自己的清单页；这里收的是「需要设备管理部门
注意、但不属于某条记录」的事：事后补报超限（工单 #4 第 3 条③）、作废令牌提交被拦截（工单 #6）。系统外推送（短信/微信等）口径未定
（待明确清单第 2 项），原型只做系统内清单：登录主系统在「通知」页与首页可见，处理后标记已处理并留痕。

同一件事只通知一次：调用方给 dedupe_key（如「补报超限:设备:点检月」），重复调用不会重复生成。
"""
from main.database import now_text, record_audit

NOTICE_BACKFILL_OVER_LIMIT = "事后补报超限"
# 工单 #6：令牌作废后、采集端收到新配置前（摆渡间隙）仍用旧标签提交的数据被导入层拦下，通知设备部门与该事业部
NOTICE_REVOKED_TOKEN_HELD = "作废令牌提交被拦截"
# 工单 #9 第 2 条：非原终端追加的异常补充上报，导入即开异常事件并通知设备部门与该事业部设备员
NOTICE_SUPPLEMENT_REPORT = "异常补充上报"
# #10 待裁定项第 3 条（工单 #11 批落码）：管理员在删项核对页行政关闭被删项的未关闭异常事件，通知所属事业部设备员与设备部门
NOTICE_ITEM_REMOVAL_CLOSE = "因删项行政关闭异常事件"
# 工单 #12 第 8 条：闲置/封存/停运设备扫码做了「临时试车点检」，通知所属事业部设备员与设备部门确认是否恢复在用
NOTICE_TRIAL_RUN = "临时试车点检"


def notify(connection, kind, title, detail, device_id=None, division=None, dedupe_key=None):
    """新增一条通知；dedupe_key 已存在则不重复生成。返回是否新增。调用方负责提交事务。"""
    cursor = connection.execute(
        "INSERT OR IGNORE INTO notifications(kind, device_id, division, title, detail, dedupe_key, created_at)"
        " VALUES (?,?,?,?,?,?,?)", (kind, device_id, division, title, detail, dedupe_key, now_text()))
    return cursor.rowcount > 0


def mark_handled(connection, notification_id, actor, note):
    """把一条通知标为已处理（页面「通知」上的处理按钮，权限 handle_notifications：管理员/设备部门）。

    记下处理人、处理时刻与处理结论，并写一条操作留痕；已处理过的通知不会被二次覆盖（WHERE handled_at IS NULL），
    原处理结论保持不变。对外只读 API（工单 #5）只读这张表，不提供「标已处理」——处理动作只在系统内做。
    调用方负责提交事务。
    """
    connection.execute("UPDATE notifications SET handled_by=?, handled_at=?, handle_note=? WHERE id=? AND handled_at IS NULL",
                       (actor, now_text(), note, notification_id))
    record_audit(connection, actor, "处理系统通知", f"通知 {notification_id}：{note}")
