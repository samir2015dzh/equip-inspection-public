# -*- coding: utf-8 -*-
"""异常事件生命周期：按业务时间重算事件链、误报作废、争议保留、设备停用时的处置（主系统，内网）。

在双端架构里的位置：摆渡包导入（main/ferry_import.py）、后台更正与期后修订（main/corrections.py）、
设备转封存/报废（main/views_admin.py）都会改变某台设备某个点检项的「观察序列」，改完统一调用
rebuild_item_events 重算该点检项的事件链；页面上的误报作废、争议保留在这里落库（main/views_review.py 调用）。

异常事件口径（需求§4，工单 #4 第 6 条补强）：
  - 事件按「设备 × 点检项」计，与哪个班次、谁填的无关；
  - 某项出现异常且没有进行中的事件 → 开事件，开始时刻 = 观察时刻（填了实际发现时间则用它，需求§5）；
    后续点检该项仍异常 → 保持打开；恢复正常或人工关闭（设备员确认恢复 / 随停用人工关闭 / 误报作废）→ 关闭；
  - 持续时长按自然时间连续计算：首次异常 → 恢复正常/人工关闭（第 6 条②），中间的免检班次不扣除，
    导出清单另列「期间免检班次数」供参考（main/reporting.py）；
  - 事件关闭后再报异常 → 开新事件，复发独立计数，不合并（第 6 条④）；
  - 同班修改把异常改回正常：事件照样关闭并计时长，不消失；操作者注明「误填」的，事件进设备员待确认作废列表，
    设备员/设备部门确认后标「误报作废」——留痕、不计入异常统计（第 6 条①）。

为什么「重算」而不是逐条增量开关（工单 #4 第 2 条④ 更正联动）：
  后台更正可能把已经过去好几个班次的「异常」改成「正常」（或反过来），增量逻辑只能处理「最新一班」，
  旧班次一改，后面的开/关与持续时长全都要跟着变。这里每次都把该点检项的全部观察按业务时间（所属班次的时刻，
  不是导入时刻）排好重放一遍，得出应有的事件链，再与库里已有事件对位：
    - 对得上的事件原地更新开/关时刻与状态，保留 ERP 单号、作废、争议保留等人工信息；
    - 重算后不再成立的旧事件不删除，标为 retracted（重算撤销）留档，不进清单与统计。
  导入顺序乱了（旧班次晚到）也一样按业务时间排，不会出现「先导入正常、再导入异常后事件关不上」。

观察序列怎么取：
  - 每个班次取它的全部版本（同班多次修改都是当时的真实观察）；但若该班次有后台更正/期后修订，
    以最后一次更正为准，更正前的版本不再作为观察（更正的含义就是「原来填错了」），
    更正版本的观察时刻用该班次第 1 版的收到时刻（它描述的是当时的状况，不是更正那一刻）；
  - 观察时刻 = 收到时刻夹到本班上下班之间（提前填写的算上班时刻、班后迟交的算下班时刻）；异常且填了实际发现时间的用发现时间；
  - 人工关闭（设备员确认恢复、随停用人工关闭、误报作废）作为一次「正常」观察插进序列，重算后仍然有效；
  - 追加异常补充上报（工单 #9 第 2 条，非原终端）是一次独立的「异常」观察：不属于本班版本链、不受后台更正截断，
    观察时刻 = 收到时刻夹到本班之内（填了实际发现时间用它）。它报的异常不会被同一班次原记录的「正常」关掉
    （原记录是另一部手机填的，同班改成正常不能抹掉别人现场发现的异常），要等之后班次点检恢复正常或设备员人工关闭。
  - 删项前迁移（工单 #10 第 4 条，main/template_versions.py）：某设备点检项 A 上未关闭的事件迁移到同模板的 B 后，
    A 的原事件留档不计，B 的观察序列里插入一次「异常」观察（时刻 = 原事件开始时刻），并「钉住」到迁移时刻：
    迁移前 B 自己的「正常」观察不关闭它，迁移后 B 点检恢复正常或人工关闭才关闭；A 自身不再单独重算。
"""
from datetime import date, datetime

from common.business_calendar import shift_times, to_factory_time
from main.database import SOURCE_SUPPLEMENT, now_text, record_audit
from main.notifications import NOTICE_ITEM_REMOVAL_CLOSE, notify
from main.template_versions import migrated_away, migrations_into

STATUS_NORMAL, STATUS_ABNORMAL = "normal", "abnormal"

# 事件关闭方式（需求§4、工单 #4 第 6 条）
CLOSED_BY_INSPECTION = "点检恢复正常"
CLOSED_BY_STAFF = "设备员确认恢复"
CLOSED_ON_RETIRE = "随停用人工关闭"
CLOSED_AS_FALSE_ALARM = "误报作废"
# #10 待裁定项第 3 条（维护方 2026-12-11 裁定，工单 #11 批落码）：管理员在删项核对页关闭被删项上的未关闭事件。
# 是行政动作、不等同于现场恢复确认：页面与导出上单独标「因删项行政关闭」，留痕并通知所属事业部设备员与设备部门
CLOSED_ON_ITEM_REMOVAL = "因删项行政关闭"
# 人工关闭方式：重算时当作一次「正常」观察保留
MANUAL_CLOSE_MODES = (CLOSED_BY_STAFF, CLOSED_ON_RETIRE, CLOSED_AS_FALSE_ALARM, CLOSED_ON_ITEM_REMOVAL)

# 事件状态
EVENT_OPEN, EVENT_CLOSED, EVENT_RETRACTED = "open", "closed", "retracted"
# 作废状态（void_state）
VOID_NONE, VOID_PENDING, VOID_DONE = "", "pending", "voided"

SOURCE_COLLECTOR = "采集端"


class _Episode:
    """重放得出的一段异常（尚未与库里的事件对位）。"""

    def __init__(self, observation):
        self.opened_at = observation["moment"]
        self.opened_submission_id = observation["submission_id"]
        self.last_seen_at = observation["moment"]
        self.division, self.team = observation["division"], observation["team"]
        self.closed_at = self.closed_submission_id = self.close_mode = self.closed_by = None
        self.closing_event_id = None   # 被哪条已有事件的人工关闭所关闭（对位时优先对它）
        self.void_request = None       # 操作者注明「误填」时的 (时刻, 说明)
        # 补充上报（工单 #9）报过异常的班次：同一班次原记录的「正常」观察不关闭这段异常
        self.pinned_shift = observation["shift"] if observation.get("supplement") else None
        # 删项迁移（工单 #10 第 4 条）：迁移时刻之前的点检「正常」不关闭这段异常
        self.pinned_until = observation.get("pin_until")


def _clamp(moment, low, high):
    return min(max(moment, low), high)


def _inspection_observations(connection, device_id, item_id):
    """取该设备该点检项的全部点检观察（规则见模块说明），按观察时刻排好。"""
    rows = connection.execute(
        "SELECT s.id AS submission_id, s.biz_date, s.shift_key, s.version, s.received_at, s.discovered_at, s.source,"
        " s.division, s.team, i.status, i.misfiled FROM submission_items i JOIN submissions s ON s.id=i.submission_id "
        "WHERE s.device_id=? AND i.item_id=? ORDER BY s.biz_date, s.shift_key, s.version, s.id",
        (device_id, item_id)).fetchall()
    by_shift = {}
    for row in rows:
        by_shift.setdefault((row["biz_date"], row["shift_key"]), []).append(row)
    observations = []
    for (biz_date, shift_key), versions in by_shift.items():
        times = shift_times(date.fromisoformat(biz_date), shift_key)
        # 补充上报（工单 #9）：独立的异常观察，不进本班版本链（不参与「以最后一次更正为准」的截断）
        for row in [v for v in versions if v["source"] == SOURCE_SUPPLEMENT]:
            moment = _clamp(to_factory_time(datetime.fromisoformat(row["received_at"])), times.starts_at, times.ends_at)
            if row["discovered_at"]:
                moment = to_factory_time(datetime.fromisoformat(row["discovered_at"]))
            observations.append({"moment": moment, "status": row["status"], "submission_id": row["submission_id"],
                                 "division": row["division"], "team": row["team"], "misfiled": False, "manual": None,
                                 "order": 0, "shift": (biz_date, shift_key), "supplement": True})
        versions = [v for v in versions if v["source"] != SOURCE_SUPPLEMENT]
        if not versions:
            continue
        collector_versions = [v for v in versions if (v["source"] or SOURCE_COLLECTOR) == SOURCE_COLLECTOR]
        first_moment = (to_factory_time(datetime.fromisoformat(collector_versions[0]["received_at"]))
                        if collector_versions else to_factory_time(datetime.fromisoformat(versions[0]["received_at"])))
        corrections = [index for index, v in enumerate(versions) if (v["source"] or SOURCE_COLLECTOR) != SOURCE_COLLECTOR]
        if corrections:
            versions = versions[corrections[-1]:]   # 以最后一次更正为准，更正之前的版本不再作为观察
        for version in versions:
            is_correction = (version["source"] or SOURCE_COLLECTOR) != SOURCE_COLLECTOR
            moment = first_moment if is_correction else to_factory_time(datetime.fromisoformat(version["received_at"]))
            moment = _clamp(moment, times.starts_at, times.ends_at)
            if version["status"] == STATUS_ABNORMAL and version["discovered_at"]:
                moment = to_factory_time(datetime.fromisoformat(version["discovered_at"]))
            observations.append({"moment": moment, "status": version["status"], "submission_id": version["submission_id"],
                                 "division": version["division"], "team": version["team"],
                                 "misfiled": bool(version["misfiled"]), "manual": None, "order": 0,
                                 "shift": (biz_date, shift_key)})
    # 工单 #10 第 4 条：删项前迁入本项的异常事件——原事件开始时刻的一次异常观察，钉住到迁移时刻
    for migration in migrations_into(connection, device_id, item_id):
        observations.append({"moment": to_factory_time(datetime.fromisoformat(migration["opened_at"])),
                             "status": STATUS_ABNORMAL, "submission_id": migration["opened_submission_id"],
                             "division": migration["division"], "team": migration["team"], "misfiled": False,
                             "manual": None, "order": 0, "shift": None,
                             "pin_until": to_factory_time(datetime.fromisoformat(migration["migrated_at"]))})
    return observations


def _manual_observations(events):
    """库里已有的人工关闭，当作「正常」观察插回序列。"""
    observations = []
    for event in events:
        if event["close_mode"] in MANUAL_CLOSE_MODES and event["closed_at"]:
            observations.append({"moment": to_factory_time(datetime.fromisoformat(event["closed_at"])),
                                 "status": STATUS_NORMAL, "submission_id": None, "division": None, "team": None,
                                 "misfiled": False, "order": 1, "shift": None,
                                 "manual": (event["id"], event["close_mode"], event["closed_by"])})
    return observations


def _replay(observations):
    """按观察时刻重放，得出应有的异常段列表（规则见模块说明）。"""
    episodes, current = [], None
    for observation in sorted(observations, key=lambda o: (o["moment"], o["order"])):
        if observation["status"] == STATUS_ABNORMAL:      # 人工关闭只会是「正常」观察，异常一定来自点检
            if current is None:
                current = _Episode(observation)
            else:
                current.last_seen_at = max(current.last_seen_at, observation["moment"])
                if observation.get("supplement"):
                    current.pinned_shift = observation["shift"]
                if observation.get("pin_until"):
                    current.pinned_until = max(current.pinned_until or observation["pin_until"], observation["pin_until"])
            continue
        if current is None or observation["moment"] < current.opened_at:
            continue
        if current.pinned_shift is not None and observation["shift"] == current.pinned_shift:
            continue   # 工单 #9：补充上报报过异常的班次里，原记录的「正常」不关闭这段异常（人工关闭不受此限）
        if current.pinned_until is not None and observation["manual"] is None \
                and observation["moment"] < current.pinned_until:
            continue   # 工单 #10：迁入的异常在迁移时刻之前不被目标项的「正常」关闭（人工关闭不受此限）
        current.closed_at = observation["moment"]
        if observation["manual"] is not None:
            current.closing_event_id, current.close_mode, current.closed_by = observation["manual"]
        else:
            current.closed_submission_id, current.close_mode = observation["submission_id"], CLOSED_BY_INSPECTION
            if observation["misfiled"]:
                current.void_request = (observation["moment"], "操作者本班内把异常改回正常并注明「误填」")
        episodes.append(current)
        current = None
    if current is not None:
        episodes.append(current)
    return episodes


def rebuild_item_events(connection, device_id, item_id, item_name, actor="系统重算", since=None):
    """重算某设备某点检项的异常事件链并与库里已有事件对位（规则见模块说明）。返回 (新开, 撤销) 事件数。

    since（工单 #8 第 3 条：乱序晚到包「自晚到时间点起」重算）：新到的观察最早可能落在的时刻（摆渡导入传本班上班时刻）。
    给定时先找锚点——在 since 之前（含）就已关闭的最后一条事件的关闭时刻：锚点之前的事件链不可能被 since 之后的
    观察改变（重放时已关闭的段不受后来观察影响），原样保留不动；只取锚点之后的观察重放、只与锚点之后的事件对位。
    找不到锚点（之前从没关过事件，或 since 落在一个进行中的事件里）就退回整链重算。
    后台更正、期后修订、设备停用处置仍整链重算（since 不给）。调用方负责提交事务。
    """
    if item_id is None or migrated_away(connection, device_id, item_id):
        return 0, 0   # 迁移并入别的项的原项：观察已并入目标项重算，这里不再单独重算（工单 #10 第 4 条）
    existing = connection.execute(
        "SELECT * FROM abnormal_events WHERE device_id=? AND item_id=? AND state!=? ORDER BY opened_at, id",
        (device_id, item_id, EVENT_RETRACTED)).fetchall()
    observations = _inspection_observations(connection, device_id, item_id)
    anchor = _replay_anchor(existing, since) if since is not None else None
    if anchor is not None and any(observation["moment"] == anchor and observation["status"] == STATUS_ABNORMAL
                                  for observation in observations):
        anchor = None  # 锚点时刻恰有异常观察（与关闭观察同刻，先后不定）：稳妥起见整链重算
    if anchor is not None:
        existing = [event for event in existing if not _closed_by(event, anchor)]
        observations = [observation for observation in observations if observation["moment"] > anchor]
    episodes = _replay(observations + _manual_observations(existing))
    unmatched = {event["id"]: event for event in existing}
    opened = 0
    for episode in episodes:
        event = _match(episode, unmatched)
        state = EVENT_CLOSED if episode.closed_at else EVENT_OPEN
        values = (episode.opened_at.isoformat(), episode.opened_submission_id, episode.last_seen_at.isoformat(),
                  episode.closed_at.isoformat() if episode.closed_at else None, episode.closed_submission_id,
                  episode.close_mode, episode.closed_by, state)
        if event is None:
            cursor = connection.execute(
                "INSERT INTO abnormal_events(device_id, item_id, item_name, opened_at, opened_submission_id, last_seen_at,"
                " closed_at, closed_submission_id, close_mode, closed_by, state, division, team)"
                " VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)",
                (device_id, item_id, item_name) + values + (episode.division, episode.team))
            event_id, void_state = cursor.lastrowid, VOID_NONE
            opened += 1
        else:
            del unmatched[event["id"]]
            event_id, void_state = event["id"], event["void_state"]
            connection.execute(
                "UPDATE abnormal_events SET opened_at=?, opened_submission_id=?, last_seen_at=?, closed_at=?,"
                " closed_submission_id=?, close_mode=?, closed_by=?, state=? WHERE id=?", values + (event_id,))
        if episode.void_request and void_state == VOID_NONE:
            connection.execute("UPDATE abnormal_events SET void_state=?, void_requested_at=?, void_note=? WHERE id=?",
                               (VOID_PENDING, episode.void_request[0].isoformat(), episode.void_request[1], event_id))
    for event in unmatched.values():
        connection.execute("UPDATE abnormal_events SET state=? WHERE id=?", (EVENT_RETRACTED, event["id"]))
        record_audit(connection, actor, "异常事件重算撤销",
                     f"设备 {device_id} 「{event['item_name']}」{event['opened_at'][:16]} 起的事件在重算后不再成立，留档不计")
    return opened, len(unmatched)


def _closed_by(event, moment):
    """事件是否在 moment 之前（含）已关闭。"""
    return bool(event["closed_at"]) and to_factory_time(datetime.fromisoformat(event["closed_at"])) <= moment


def _replay_anchor(existing, since):
    """自晚到时间点起重算的锚点：since 之前已关闭的最后一条事件的关闭时刻；
    since 落在某条事件的开-关之间（含仍进行中的）或之前没有关闭过的事件时返回 None（整链重算）。"""
    anchor = None
    for event in existing:
        opened = to_factory_time(datetime.fromisoformat(event["opened_at"]))
        closed = to_factory_time(datetime.fromisoformat(event["closed_at"])) if event["closed_at"] else None
        if closed is not None and closed < since:  # 严格早于：晚到观察（≥ since）一定落在锚点之后
            anchor = closed if anchor is None or closed > anchor else anchor
        elif opened <= since:
            return None
    return anchor


def _match(episode, unmatched):
    """在库里已有事件中找与重算段对应的那条：先看人工关闭来源，再看开事件的记录，再看开始时刻。"""
    if episode.closing_event_id in unmatched:
        return unmatched[episode.closing_event_id]
    for event in unmatched.values():
        if episode.opened_submission_id and event["opened_submission_id"] == episode.opened_submission_id:
            return event
    for event in unmatched.values():
        if event["opened_at"] == episode.opened_at.isoformat():
            return event
    return None


def rebuild_submission_items(connection, submission_id, actor="系统重算"):
    """一个版本涉及的每个点检项都重算一遍（导入、更正后调用）。"""
    submission = connection.execute("SELECT device_id FROM submissions WHERE id=?", (submission_id,)).fetchone()
    for row in connection.execute("SELECT DISTINCT item_id, item_name FROM submission_items "
                                  "WHERE submission_id=? AND item_id IS NOT NULL", (submission_id,)).fetchall():
        rebuild_item_events(connection, submission["device_id"], row["item_id"], row["item_name"], actor)


# ---------------------------------------------------------------- 人工动作

def close_manually(connection, event, close_mode, actor, note=""):
    """人工关闭一条进行中的事件（设备员确认恢复 / 随停用人工关闭），持续时长算到此刻。"""
    connection.execute("UPDATE abnormal_events SET state=?, closed_at=?, close_mode=?, closed_by=? WHERE id=?",
                       (EVENT_CLOSED, now_text(), close_mode, actor, event["id"]))
    record_audit(connection, actor, close_mode, f"设备 {event['device_id']} 「{event['item_name']}」{note}")


def close_for_item_removal(connection, event, device, template_name, actor, reason):
    """删项核对页上管理员行政关闭被删项的未关闭事件（#10 待裁定项第 3 条）。调用方提交。

    - 关闭方式记「因删项行政关闭」，关闭说明写明原因——不是现场恢复确认（设备部门/设备员的「确认恢复」权限不变）；
    - 持续时长算到关闭时刻（与其他人工关闭同一口径），重算事件链时作为一次「正常」观察保留；
    - 通知所属事业部设备员与设备部门：通知挂在事件固化归属的事业部上，该事业部设备员与设备部门（看全部）都在「通知」页看到。
    """
    reason = (reason or "").strip()[:200]
    if not reason:
        raise ValueError("请写明行政关闭的原因（如「该点检项随模板改版删除，设备已改用新项点检」）")
    if event["state"] != EVENT_OPEN:
        raise ValueError("该异常事件已关闭")
    moment = now_text()
    connection.execute("UPDATE abnormal_events SET state=?, closed_at=?, close_mode=?, closed_by=?, close_note=? WHERE id=?",
                       (EVENT_CLOSED, moment, CLOSED_ON_ITEM_REMOVAL, actor, reason, event["id"]))
    division = event["division"] or device["division"]
    detail = (f"{device['code']} {device['name'] or ''}「{event['item_name']}」自 {event['opened_at'][:16].replace('T', ' ')} "
              f"起的未关闭异常事件，因模板「{template_name}」删除该点检项，由管理员 {actor} 行政关闭：{reason}。"
              f"这不是现场恢复确认，设备实际状况请设备员现场核实")
    record_audit(connection, actor, CLOSED_ON_ITEM_REMOVAL, detail)
    notify(connection, NOTICE_ITEM_REMOVAL_CLOSE, f"{device['code']} 异常事件因删项被行政关闭", detail,
           device_id=device["id"], division=division, dedupe_key=f"item-removal-close:{event['id']}")


def void_as_false_alarm(connection, event, actor, note):
    """误报作废（工单 #4 第 6 条①）：事件留档、标「误报作废」，不计入异常统计；进行中的同时关闭。"""
    moment = now_text()
    if event["state"] == EVENT_OPEN:
        connection.execute("UPDATE abnormal_events SET state=?, closed_at=?, close_mode=?, closed_by=? WHERE id=?",
                           (EVENT_CLOSED, moment, CLOSED_AS_FALSE_ALARM, actor, event["id"]))
    connection.execute("UPDATE abnormal_events SET void_state=?, voided_by=?, voided_at=?, void_note=? WHERE id=?",
                       (VOID_DONE, actor, moment, note, event["id"]))
    record_audit(connection, actor, "异常事件误报作废", f"设备 {event['device_id']} 「{event['item_name']}」：{note}")


def reject_void_request(connection, event, actor, note):
    """设备员看过「误填」待确认后认为确实是异常：撤销待作废标记，事件照常计入。"""
    connection.execute("UPDATE abnormal_events SET void_state=?, void_note=? WHERE id=?",
                       (VOID_NONE, f"驳回误填作废：{note}", event["id"]))
    record_audit(connection, actor, "驳回误填作废", f"设备 {event['device_id']} 「{event['item_name']}」：{note}")


def set_dispute_hold(connection, event, hold, actor, note=""):
    """争议保留：关联故障原图跳过到期轮换；解除后满 30 天才清理（工单 #4 第 7 条）。"""
    connection.execute("UPDATE abnormal_events SET dispute_hold=?, dispute_released_at=? WHERE id=?",
                       (1 if hold else 0, None if hold else now_text(), event["id"]))
    record_audit(connection, actor, "异常事件争议保留" if hold else "解除异常事件争议保留",
                 f"设备 {event['device_id']} 「{event['item_name']}」{('：' + note) if note else ''}")


def open_events_of_device(connection, device_id):
    return connection.execute("SELECT * FROM abnormal_events WHERE device_id=? AND state=? ORDER BY opened_at",
                              (device_id, EVENT_OPEN)).fetchall()


# 设备转封存/报废时对未关闭事件的两种处置（工单 #4 第 6 条③：强制二选一，不许无声挂死）
OPEN_EVENTS_KEEP = "keep"       # 保持挂起：事件继续计时，恢复在用后由点检或设备员关闭
OPEN_EVENTS_CLOSE = "close"     # 随停用人工关闭
OPEN_EVENT_ACTIONS = {OPEN_EVENTS_KEEP: "保持挂起", OPEN_EVENTS_CLOSE: "随停用人工关闭"}


def handle_open_events_on_stop(connection, device_id, action, actor, reason):
    """设备转封存/报废时按设备员的选择处置未关闭的异常事件，返回处置条数。"""
    events = open_events_of_device(connection, device_id)
    for event in events:
        if action == OPEN_EVENTS_CLOSE:
            close_manually(connection, event, CLOSED_ON_RETIRE, actor, f"（{reason}）")
        else:
            connection.execute("UPDATE abnormal_events SET hold_on_retire=1 WHERE id=?", (event["id"],))
            record_audit(connection, actor, "异常事件保持挂起",
                         f"设备 {device_id} 「{event['item_name']}」随设备{reason}保持挂起")
    return len(events)
