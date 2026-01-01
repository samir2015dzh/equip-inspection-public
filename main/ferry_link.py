# -*- coding: utf-8 -*-
"""摆渡链路心跳、断流保护与双端时钟比对（主系统，内网）——工单 #8 第 4 条。

在双端架构里的位置：采集端后台进程每 5 分钟（COLLECTOR_HEARTBEAT_SECONDS）往摆渡 outbox 投一个心跳包，
没有点检数据也发（collector/worker.py）。主系统导入任务认出心跳包后交给本模块：
  1. 记一行 ferry_heartbeats（保留 30 天），心跳包文件处理完即删；
  2. 水位线 confirmed_through：心跳报「最早一条还没封包的记录的收到时刻」，没有积压时就是心跳发出时刻——
     在它之前于采集端收到的记录都已经封包送出。漏检判定只对「冻结时刻早于水位线」的班次下结论
     （main/inspection_status.py 的「待摆渡确认」状态）：摆渡静默断流时水位线停住，之后到点的班次一律挂起，
     不会因数据过不来而全厂误报漏检；链路恢复、积压导入后水位线前移，挂起的班次自动按实际数据判定；
  3. 超过 FERRY_HEARTBEAT_TIMEOUT_MINUTES（默认 30 分钟）没收到心跳 → 记一条链路中断（ferry_link_outages）、
     发系统内通知，所有管理页顶部红条「摆渡链路中断」；收到心跳即记恢复。恢复后、积压全部导入（采集端报积压为 0、
     主系统收件箱与待处理区清空）时，后台漏检冻结任务补跑一次判定（往回看到断流开始那天），写操作留痕；
  4. 双端时钟比对：心跳带采集端发出时刻，主系统记处理时刻；采集端还回显最近一次应用的配置包的生成时刻（主系统时钟）
     与应用时刻（采集端时钟）。两个方向的摆渡延迟都不会是负数，所以「采集端时钟 − 主系统时钟」一定落在
     [心跳发出 − 主系统处理, 配置应用 − 配置生成] 这个区间里。区间整体超出 ±FERRY_CLOCK_SKEW_SECONDS（默认 60 秒）
     才报「双端时钟偏移告警」——摆渡延迟再长也不会误报；没有配置回显时只用下界（只能发现采集端时钟偏快）。

还没收到过任何心跳（旧版采集端、刚部署）时：不挂起漏检判定、不报中断，只在页面上提示「尚未收到采集端心跳」。
"""
import os
from datetime import datetime, timedelta

from common.business_calendar import factory_now, to_factory_time
from common.ferry_package import PackageRejected
from main.database import now_text, record_audit
from main.notifications import notify

# 超过这么久没收到心跳判链路中断（工单 #8 第 4 条默认 30 分钟，可配置）
HEARTBEAT_TIMEOUT = timedelta(minutes=float(os.environ.get("FERRY_HEARTBEAT_TIMEOUT_MINUTES", "30")))
# 双端时钟差确定超过这个秒数才告警（工单 #8 第 4 条：超 60 秒）
CLOCK_SKEW_LIMIT_SECONDS = float(os.environ.get("FERRY_CLOCK_SKEW_SECONDS", "60"))
# 心跳记录保留天数（排查断流用；每 5 分钟一行，30 天约 8600 行）
HEARTBEAT_RETENTION_DAYS = 30

NOTICE_FERRY_LINK_DOWN = "摆渡链路中断"
LINK_UNKNOWN, LINK_OK, LINK_DOWN = "unknown", "ok", "down"


class InvalidHeartbeat(PackageRejected):
    """心跳包内容不合约定：按拒收包处理（进隔离区、导入记录可见）。"""


def _time(text, field, required=True):
    if text in (None, ""):
        if required:
            raise InvalidHeartbeat(f"心跳缺少 {field}")
        return None
    try:
        return to_factory_time(datetime.fromisoformat(text))
    except (TypeError, ValueError):
        raise InvalidHeartbeat(f"心跳 {field} {text!r} 不是合法时间")


def _count(value, field):
    if not isinstance(value, int) or isinstance(value, bool) or value < 0:
        raise InvalidHeartbeat(f"心跳 {field} 不合法")
    return value


def record_heartbeat(connection, pkg_id, payload, now=None):
    """记一次心跳（不提交事务）。同一个心跳包重复送达只记一次。收到心跳即视为链路恢复。"""
    if not isinstance(payload, dict):
        raise InvalidHeartbeat("心跳内容格式不对")
    now = now or factory_now()
    sent_at = _time(payload.get("sent_at"), "发出时刻")
    oldest = _time(payload.get("oldest_unpackaged_received_at"), "最早未封包时刻", required=False)
    generated = _time(payload.get("config_generated_at"), "配置生成时刻", required=False)
    applied = _time(payload.get("config_applied_at"), "配置应用时刻", required=False)
    backlog, failed = _count(payload.get("backlog"), "积压条数"), _count(payload.get("failed", 0), "失败条数")
    confirmed_through = min(oldest, sent_at) if oldest else sent_at
    skew_low = (sent_at - now).total_seconds()
    skew_high = (applied - generated).total_seconds() if generated and applied else None
    connection.execute(
        "INSERT OR IGNORE INTO ferry_heartbeats(pkg_id, sent_at, received_at, backlog, failed, confirmed_through,"
        " config_generated_at, config_applied_at, skew_low_seconds, skew_high_seconds) VALUES (?,?,?,?,?,?,?,?,?,?)",
        (pkg_id, sent_at.isoformat(), now.isoformat(timespec="seconds"), backlog, failed,
         confirmed_through.isoformat(), generated.isoformat() if generated else None,
         applied.isoformat() if applied else None, skew_low, skew_high))
    outage = connection.execute("SELECT * FROM ferry_link_outages WHERE recovered_at IS NULL").fetchone()
    if outage is not None:
        # 恢复时刻与这次心跳的收到时刻取同一个值：补判前查「恢复后最新心跳报的积压」要包含这一次
        connection.execute("UPDATE ferry_link_outages SET recovered_at=? WHERE id=?",
                           (now.isoformat(timespec="seconds"), outage["id"]))
        record_audit(connection, "系统", "摆渡链路恢复",
                     f"自 {outage['down_since'][:16]} 起中断的摆渡链路重新收到心跳；积压导入完后补跑漏检判定")


def _last_heartbeat(connection):
    return connection.execute("SELECT * FROM ferry_heartbeats ORDER BY received_at DESC, id DESC LIMIT 1").fetchone()


def check_link(connection, now=None):
    """后台定时调用：超时没收到心跳就记中断并通知（每次中断只记一次）。返回是否新判中断。不提交事务。"""
    now = now or factory_now()
    last = _last_heartbeat(connection)
    if last is None:
        return False
    last_at = to_factory_time(datetime.fromisoformat(last["received_at"]))
    if now - last_at <= HEARTBEAT_TIMEOUT:
        return False
    if connection.execute("SELECT 1 FROM ferry_link_outages WHERE recovered_at IS NULL").fetchone():
        return False
    connection.execute("INSERT INTO ferry_link_outages(down_since, detected_at) VALUES (?,?)",
                       (last["received_at"], now.isoformat(timespec="seconds")))
    minutes = int(HEARTBEAT_TIMEOUT.total_seconds() // 60)
    notify(connection, NOTICE_FERRY_LINK_DOWN, "摆渡链路中断",
           f"自 {last_at:%m-%d %H:%M} 起超过 {minutes} 分钟没收到采集端心跳。期间到点的班次暂不下漏检结论"
           f"（显示「待摆渡确认」），链路恢复、积压数据导入后自动补判。请检查摆渡通道与采集端服务。",
           dedupe_key=f"摆渡链路中断:{last['received_at']}")
    record_audit(connection, "系统", "摆渡链路中断", f"最后一次心跳 {last['received_at'][:16]}，超过 {minutes} 分钟未收到")
    return True


def watermark(connection):
    """水位线：此刻之前在采集端收到的记录都已送出（厂区时间）。从没收到过心跳返回 None（不挂起漏检判定）。"""
    # 各行都是同一时区格式的 ISO 时间串（record_heartbeat 写入时统一换成厂区时间），按字符串取最大即时间最大
    row = connection.execute("SELECT MAX(confirmed_through) AS mark FROM ferry_heartbeats").fetchone()
    if row is None or row["mark"] is None:
        return None
    return to_factory_time(datetime.fromisoformat(row["mark"]))


def link_status(connection, now=None):
    """页面顶部提示用的链路状态：state（unknown/ok/down）、最后心跳、中断时长、积压、时钟比对。"""
    now = now or factory_now()
    last = _last_heartbeat(connection)
    if last is None:
        return {"state": LINK_UNKNOWN}
    last_at = to_factory_time(datetime.fromisoformat(last["received_at"]))
    silent = now - last_at
    status = {"state": LINK_DOWN if silent > HEARTBEAT_TIMEOUT else LINK_OK, "last_at": last_at,
              "silent_minutes": int(silent.total_seconds() // 60), "backlog": last["backlog"], "failed": last["failed"],
              "timeout_minutes": int(HEARTBEAT_TIMEOUT.total_seconds() // 60)}
    status.update(clock_skew(last))
    return status


def clock_skew(heartbeat):
    """双端时钟差（采集端 − 主系统）的确定区间与是否告警（见模块说明第 4 点）。"""
    low, high = heartbeat["skew_low_seconds"], heartbeat["skew_high_seconds"]
    alarm = None
    if low is not None and low > CLOCK_SKEW_LIMIT_SECONDS:
        alarm = f"采集端时钟比主系统快至少 {low:.0f} 秒"
    elif high is not None and high < -CLOCK_SKEW_LIMIT_SECONDS:
        alarm = f"采集端时钟比主系统慢至少 {-high:.0f} 秒"
    return {"skew_low": low, "skew_high": high, "skew_alarm": alarm, "skew_limit": int(CLOCK_SKEW_LIMIT_SECONDS)}


def outages_to_rejudge(connection):
    """已恢复、还没补跑漏检判定的中断。"""
    return connection.execute("SELECT * FROM ferry_link_outages WHERE recovered_at IS NOT NULL AND rejudged_at IS NULL "
                              "ORDER BY id").fetchall()


def backlog_cleared_since(connection, moment_text):
    """恢复之后收到的最新心跳报告采集端已无积压。"""
    row = connection.execute("SELECT backlog FROM ferry_heartbeats WHERE received_at >= ? "
                             "ORDER BY received_at DESC, id DESC LIMIT 1", (moment_text,)).fetchone()
    return row is not None and row["backlog"] == 0


def mark_rejudged(connection, outage, frozen):
    detail = f"链路恢复、积压导入完后补跑漏检判定，冻结漏检结论 {frozen} 条"
    connection.execute("UPDATE ferry_link_outages SET rejudged_at=?, rejudge_detail=? WHERE id=?",
                       (now_text(), detail, outage["id"]))
    record_audit(connection, "系统", "断流后补跑漏检判定", f"中断自 {outage['down_since'][:16]}：{detail}")


def purge_old_heartbeats(connection, now=None):
    now = now or factory_now()
    cutoff = (now - timedelta(days=HEARTBEAT_RETENTION_DAYS)).isoformat()
    connection.execute("DELETE FROM ferry_heartbeats WHERE received_at < ? AND id NOT IN "
                       "(SELECT id FROM ferry_heartbeats ORDER BY received_at DESC LIMIT 1)", (cutoff,))
