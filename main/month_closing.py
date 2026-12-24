# -*- coding: utf-8 -*-
"""点检月封账与期后调整（主系统，内网）。

在双端架构里的位置：点检月汇总包（main/reporting.py）在下一点检月 21 日 06:00 生成即视为封账
（需求§7、工单 #4 第 5 条②，钟点可配：MONTHLY_PACKAGE_HOUR）。封账之后：
  - 原记录不许再直接编辑：后台更正被拒绝，只能由设备部门/管理员提交「期后修订单」（main/corrections.py，第 2 条⑥）；
  - 事后补报截止（第 3 条④：补报截止为该点检月封账前，超期锁死，不许跨月补报洗掉上月漏检）；
  - 不许静默改写已归档汇总：封账后才到的数据（摆渡晚到）、期后修订都记一条「期后调整说明」，并把该月汇总包标为
    待出修订版；后台进程据此生成修订版汇总包（v2、v3…，旧版文件保留），调整说明随修订版一起归档（第 5 条③）。

「封账」的判定只看时刻（封账时刻已过即锁定），不依赖汇总包是否真的生成成功——即使后台进程停机没出包，
过了 21 日 06:00 记录也照样锁定，开机后补出的汇总包仍是封账版 v1。
"""
from datetime import date

from common.business_calendar import factory_now, inspection_month_of, is_month_sealed, month_sealed_at
from main.database import now_text


class MonthSealed(Exception):
    """点检月已封账：原记录锁定，请走期后修订单。message 直接展示给操作人。"""


def ensure_month_open(biz_date, now=None, what="直接修改"):
    """biz_date 所在点检月已封账就抛 MonthSealed。"""
    day = date.fromisoformat(str(biz_date))
    if is_month_sealed(day, now or factory_now()):
        month = inspection_month_of(day)
        raise MonthSealed(f"点检月 {month.label} 已于 {month_sealed_at(month):%Y-%m-%d %H:%M} 封账，原记录锁定，"
                          f"不能{what}；如确需修改，请由设备部门/管理员提交「期后修订单」")


def record_month_change(connection, biz_date, kind, detail, actor="系统导入", now=None):
    """某点检月的数据发生了变化：已封账的记一条期后调整说明，并把汇总包标为待出修订版；未封账的什么都不做
    （封账前汇总包还没生成，生成时自然包含）。返回是否记了期后调整。"""
    day = date.fromisoformat(str(biz_date))
    if not is_month_sealed(day, now or factory_now()):
        return False
    label = inspection_month_of(day).label
    connection.execute("INSERT INTO post_close_adjustments(month_label, kind, detail, actor, created_at) VALUES (?,?,?,?,?)",
                       (label, kind, detail, actor, now_text()))
    connection.execute("UPDATE monthly_packages SET stale=1 WHERE month_label=?", (label,))
    return True
