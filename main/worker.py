# -*- coding: utf-8 -*-
"""主系统（内网）后台进程：收件 + 任务队列消费者 + 定时任务（漏检冻结、点检月汇总包、照片到期轮换、清理、数据备份与恢复）。

在双端架构里的位置：
    模拟摆渡 → FERRY_INBOX →【本进程：收件 → 导入（高优先级）→ 照片处理（低优先级）】→ 主系统库 → 网页查看
主系统网页进程（docker-compose 里是多个 gunicorn 进程）只读写业务数据、不做重活；摆渡包导入、事后校验、
照片压缩与指纹都在这里做（工单 #2 范围 1）。队列积压时页面照常响应，积压情况在「队列」页可见。

处理顺序：每一轮先收件，再按优先级取任务——待导入的包全部导入完，才轮到照片处理，所以照片处理再慢也不会
拖住数据入库与漏检判定（工单 #2 范围 3）。照片处理以一张照片为一个任务，单个任务通常不到一秒，
新到的包最多等当前这一张处理完就会被优先导入。

每端只运行一个本进程。启动时把上次中断在「处理中」的任务放回待处理续跑（各处理函数可重复执行）。

数据备份与恢复（工单 #7）也由本进程执行：按「备份与恢复」页的设置定时备份，执行页面提交的立即备份/校验/恢复。
备份或恢复进行时本进程不做别的（同一线程），收件与导入等它做完再继续；包都留在收件/待处理目录里，不会丢。

工单 #8 加的定时动作：
  - 链路检查（每分钟）：超时没收到采集端心跳记中断、发通知（main/ferry_link.py）；
  - 漏检冻结时，若有已恢复、还没补判的中断，且积压已导入完，往回看到断流开始那天补跑一次并留痕；
  - 配置重发检查（每分钟）：白名单里的设备状态、最近班次、未关闭异常项随导入变化，有变化才重发配置包；
  - 启动时把工单 #6 时期整包拦下的旧包收编进「拦截待处理」（main/held_records.py）。

用法：python -m main.worker [--until-idle]
  --until-idle  收一次件、把当前所有任务处理完就退出（测试、压测收尾、手工补跑用）
环境变量：MAIN_IMPORT_POLL_SECONDS（收件间隔秒数，默认 3），以及 main/photo_store.py 的照片保留与告警配置、
main/ferry_link.py 的心跳超时与时钟偏移阈值、main/config_publish.py 的作废令牌保留天数。
"""
import os
import sys
import time

from datetime import date

from common.business_calendar import factory_now
from common.ferry_package import read_passphrase_from_env
from common.task_queue import process_available, purge_finished, recover_interrupted
from main import backup, database, ferry_link, held_records, photo_store, plate_waivers
from main.config_publish import publish_if_changed
from main.ferry_import import collect_inbox, task_handlers
from main.missed_shifts import freeze_missed_shifts
from main.reporting import ensure_previous_month_package, imports_pending
from main.restore import purge_expired_archives

IMPORT_POLL_SECONDS = int(os.environ.get("MAIN_IMPORT_POLL_SECONDS", "3"))
# 检查是否需要生成上一点检月汇总包的间隔（秒，需求§7：21 日 06:00 自动出上一点检月汇总包）
MONTHLY_CHECK_SECONDS = 600
# 漏检冻结检查间隔（秒）：班次结束 + 迟交护栏后冻结漏检结论（工单 #4 第 5 条①），5 分钟内落库足够及时
MISSED_FREEZE_SECONDS = 300
# 照片到期轮换与清理旧任务记录的间隔（秒）。轮换按日期判定，一小时查一次足够，当天内重复执行没有副作用。
HOUSEKEEPING_SECONDS = 3600
# 摆渡链路检查间隔（秒）：心跳超时默认 30 分钟，每分钟查一次足够及时
LINK_CHECK_SECONDS = 60
# 配置重发检查间隔（秒）：有变化才发，采集端最晚约 1 分钟 + 摆渡时间后看到最新的设备状态与未关闭异常
CONFIG_REFRESH_SECONDS = 60
# 看一眼「备份页有没有新请求、定时备份到没到点」的间隔（秒）：点了「立即备份」十几秒内开始，定时备份最多晚 15 秒
BACKUP_CHECK_SECONDS = 15
# 每处理这么多个任务就回头收一次件，保证新到的包能及时插到照片处理前面
TASKS_PER_ROUND = 10
IDLE_SLEEP_SECONDS = 0.5


def run_monthly_check(connection):
    generated = ensure_previous_month_package(connection)
    connection.commit()
    if generated:
        print(f"[主系统后台] 已自动生成点检月汇总包 {generated}", flush=True)


def run_missed_freeze(connection):
    """冻结已过判定时点的漏检结论。摆渡宽限以数据导入完成为准：还有包没导入完就先不判（工单 #4 第 5 条①）；
    数据没确认到齐的班次是「待摆渡确认」，本来就不会被冻结（工单 #8 第 4 条）。

    断流恢复补判（工单 #8 第 4 条）：有已恢复、还没补判的中断，且恢复后采集端报积压为 0，就往回看到断流开始那天
    冻结一次，写补判留痕。
    """
    if imports_pending():
        return
    now = factory_now()
    first_day, ready = None, []
    for outage in ferry_link.outages_to_rejudge(connection):
        if ferry_link.backlog_cleared_since(connection, outage["recovered_at"]):
            ready.append(outage)
            down_day = date.fromisoformat(outage["down_since"][:10])
            first_day = min(first_day, down_day) if first_day else down_day
    frozen = freeze_missed_shifts(connection, now, first_day)
    for outage in ready:
        ferry_link.mark_rejudged(connection, outage, frozen)
    connection.commit()
    if frozen:
        print(f"[主系统后台] 冻结漏检结论 {frozen} 条", flush=True)


def run_link_check(connection):
    if ferry_link.check_link(connection):
        print("[主系统后台] 摆渡链路中断：超时没收到采集端心跳", flush=True)
    connection.commit()


def run_config_refresh(connection):
    filename = publish_if_changed(connection)
    if filename:
        print(f"[主系统后台] 配置有变化，已重发采集端配置包 {filename}", flush=True)


def run_housekeeping(connection):
    """照片到期轮换（原图 2 个月、工作副本按年数）+ 清理已完成的旧任务记录 + 删除过期的已导入摆渡包归档（工单 #7 第 7 条）。"""
    photo_store.rotate_expired(connection, factory_now().date(), database.now_text())
    ferry_link.purge_old_heartbeats(connection)
    plate_waivers.expire_due_waivers(connection)   # 工单 #11 第 6 条：到期的铭牌豁免补记「到期自动恢复」留痕
    connection.commit()
    purge_finished(connection)
    purge_expired_archives()


def run_until_idle(connection):
    """收一次件，把当前所有任务处理完。返回处理的任务数。"""
    collect_inbox(connection)
    return process_available(connection, task_handlers(), log_prefix="[主系统后台]")


def main(argv):
    database.initialize()
    read_passphrase_from_env()  # 口令没配就立即报错退出，不要等到第一个包才失败
    connection = database.connect()
    if "--until-idle" in argv:
        print(f"[主系统后台] 处理任务 {run_until_idle(connection)} 个", flush=True)
        return 0
    print(f"[主系统后台] 启动；上次中断的任务放回队列 {recover_interrupted(connection)} 个", flush=True)
    adopted = held_records.adopt_legacy_packages(connection)
    if adopted:
        print(f"[主系统后台] 工单 #6 时期整包拦截的旧包已收编进拦截待处理 {adopted} 条", flush=True)
    backup.recover_interrupted()
    handlers = task_handlers()
    # 定时动作：[名称, 动作, 间隔秒, 下次执行时刻]。每个动作单独兜底：一个出错不影响其他的，进程也不会因此退出
    schedule = [["收件", collect_inbox, IMPORT_POLL_SECONDS, 0.0],
                ["漏检冻结", run_missed_freeze, MISSED_FREEZE_SECONDS, 0.0],
                ["链路检查", run_link_check, LINK_CHECK_SECONDS, 0.0],
                ["配置重发检查", run_config_refresh, CONFIG_REFRESH_SECONDS, 0.0],
                ["汇总包检查", run_monthly_check, MONTHLY_CHECK_SECONDS, 0.0],
                ["轮换清理", run_housekeeping, HOUSEKEEPING_SECONDS, 0.0],
                ["备份", backup.run_backup_duties, BACKUP_CHECK_SECONDS, 0.0]]
    while True:
        now = time.monotonic()
        for entry in schedule:
            label, action, interval, due = entry
            if now < due:
                continue
            try:
                action(connection)
            except Exception as error:  # noqa: BLE001
                connection.rollback()
                print(f"[主系统后台] {label}异常：{error}", flush=True)
            entry[3] = now + interval
        try:
            processed = process_available(connection, handlers, max_tasks=TASKS_PER_ROUND, log_prefix="[主系统后台]")
        except Exception as error:  # noqa: BLE001 —— 例如数据库一时被锁：稍后再取
            print(f"[主系统后台] 取任务异常：{error}", flush=True)
            processed = 0
        if processed:
            schedule[0][3] = 0.0  # 刚处理完一批：马上再收一次件，让新到的包排到照片处理前面
        else:
            time.sleep(IDLE_SLEEP_SECONDS)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
