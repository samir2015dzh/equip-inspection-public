# -*- coding: utf-8 -*-
"""标红的风险分级与分级复核（主系统，内网；工单 #11 第 3 条，补强需求§2「复核动作本身留痕」）。

在双端架构里的位置：事后校验标红由摆渡导入与照片处理产生（main/ferry_import.py 的 _add_flag，产生时即定风险等级），
这里定复核规则，「标红待复核」页（main/views_review.py）调用。

风险分级（标红产生时按种类与详情定，存 flags.risk）：
  高危：精确哈希撞库（铭牌照文件哈希与本设备历史照片完全一致）、错拍他机（铭牌编号读出别的设备）、异常改回正常；
  中危：感知哈希高度相似、照片拍摄时间异常、照片缺失/无法识别、格式待人工核查、超出迟交护栏、早于提前护栏，及其他未列明种类；
  低危：铭牌编号读不清（照片本身没问题，只是 OCR 认不出）。
复核闭环：
  低危、中危：事业部设备员（本事业部）复核即闭环；设备部门可对已闭环的抽查（认可 / 退回重核，退回即重新进待复核）；
  高危：事业部设备员只能「初核」写意见，须设备部门「终核」才闭环；设备部门也可不等初核直接终核。
同原因批量复核：同一种类（同一原因）的多条一次写一句结论批量处理，规则逐条照上面执行（高危的批量只是批量初核）；
不同种类混在一起不许批量——防止把不相干的告警一把关掉，告警疲劳把清单荒废。
每一次复核动作逐次记 flag_reviews（只追加），flags 表上只放当前结论。
"""
from main.accounts import ROLE_DEPARTMENT, ROLE_DIVISION_STAFF
from main.database import now_text, record_audit

RISK_HIGH, RISK_MEDIUM, RISK_LOW = "high", "medium", "low"
RISK_NAMES = {RISK_HIGH: "高危", RISK_MEDIUM: "中危", RISK_LOW: "低危"}
RISK_ORDER = (RISK_HIGH, RISK_MEDIUM, RISK_LOW)

# 标红种类（与 main/ferry_import.py 的 FLAG_* 常量同值；这里只列分级要用到的，避免循环导入）
KIND_DUPLICATE_PHOTO = "铭牌照片重复使用"
KIND_ABNORMAL_TO_NORMAL = "异常改回正常"
KIND_PLATE_OTHER_DEVICE = "铭牌编号与本设备不符"
KIND_PLATE_UNREADABLE = "铭牌编号读不清"
# 铭牌照重复使用的详情以这句开头即为「文件哈希完全一致」（精确撞库）；感知哈希相似另有说法，算中危
EXACT_HASH_DETAIL_PREFIX = "文件哈希完全一致"

STAGE_STAFF_CLOSE = "事业部复核"
STAGE_STAFF_FIRST = "事业部初核"
STAGE_DEPT_CLOSE = "部门复核"
STAGE_DEPT_FINAL = "部门终核"
STAGE_SPOT_OK = "部门抽查认可"
STAGE_SPOT_REOPEN = "部门抽查退回"

# 一次批量复核最多处理的条数：一屏列得下、写一句结论能对得上；再多请分批或先按设备细看
BATCH_REVIEW_MAX = 200


def classify_risk(kind, detail):
    """按标红种类与详情定风险等级（规则见模块说明）。"""
    if kind == KIND_DUPLICATE_PHOTO:
        return RISK_HIGH if (detail or "").startswith(EXACT_HASH_DETAIL_PREFIX) else RISK_MEDIUM
    if kind in (KIND_ABNORMAL_TO_NORMAL, KIND_PLATE_OTHER_DEVICE):
        return RISK_HIGH
    if kind == KIND_PLATE_UNREADABLE:
        return RISK_LOW
    return RISK_MEDIUM


def backfill_risk(connection):
    """旧库升级：工单 #11 之前的标红没有风险等级，按同一规则补上（幂等）。调用方提交。"""
    for row in connection.execute("SELECT id, kind, detail FROM flags WHERE risk IS NULL").fetchall():
        connection.execute("UPDATE flags SET risk=? WHERE id=?", (classify_risk(row["kind"], row["detail"]), row["id"]))


def risk_of(flag):
    return flag["risk"] or classify_risk(flag["kind"], flag["detail"])


def stage_text(flag):
    """当前复核状态的文字（页面与 API 用）。"""
    if flag["reviewed_at"]:
        return "已闭环"
    if risk_of(flag) == RISK_HIGH and flag["staff_reviewed_at"]:
        return "待部门终核"
    return "待复核"


class ReviewRefused(Exception):
    """这条（或这批）不能由当前角色这样复核；消息给页面当场显示。"""


def _log(connection, flag_id, stage, actor, role, note, batch_size):
    connection.execute("INSERT INTO flag_reviews(flag_id, stage, actor, role, note, batch_size, created_at)"
                       " VALUES (?,?,?,?,?,?,?)", (flag_id, stage, actor, role, note, batch_size, now_text()))


def review(connection, flag, role, actor, note, batch_size=1):
    """按角色复核一条标红，返回所处的复核阶段（STAGE_*）。不合规则时抛 ReviewRefused。调用方提交。"""
    note = (note or "").strip()
    if not note:
        raise ReviewRefused("请写一句复核结论")
    if flag["reviewed_at"]:
        raise ReviewRefused("这条已经复核闭环了")
    high = risk_of(flag) == RISK_HIGH
    moment = now_text()
    if role == ROLE_DIVISION_STAFF:
        if high:
            if flag["staff_reviewed_at"]:
                raise ReviewRefused("这条高危标红已初核，等设备部门终核")
            connection.execute("UPDATE flags SET staff_reviewed_at=?, staff_reviewer=?, staff_review_note=? WHERE id=?",
                               (moment, actor, note, flag["id"]))
            stage = STAGE_STAFF_FIRST
        else:
            connection.execute("UPDATE flags SET reviewed_at=?, reviewer=?, review_note=? WHERE id=?",
                               (moment, actor, note, flag["id"]))
            stage = STAGE_STAFF_CLOSE
    elif role == ROLE_DEPARTMENT:
        connection.execute("UPDATE flags SET reviewed_at=?, reviewer=?, review_note=? WHERE id=?",
                           (moment, actor, note, flag["id"]))
        stage = STAGE_DEPT_FINAL if high else STAGE_DEPT_CLOSE
    else:
        raise ReviewRefused("只有设备部门与事业部设备员能复核标红")
    _log(connection, flag["id"], stage, actor, role, note, batch_size)
    record_audit(connection, actor, f"标红{stage}",
                 f"{flag['code']} {flag['kind']}（{RISK_NAMES[risk_of(flag)]}）"
                 f"{'（同原因批量 ' + str(batch_size) + ' 条）' if batch_size > 1 else ''}：{note}")
    return stage


def review_batch(connection, flags, role, actor, note):
    """同原因批量复核（第 3 条）。flags 必须同一种类；逐条按 review 的规则处理。

    返回 (按阶段计数 {stage: 条数}, 跳过的 [(设备编号, 原因)])。已闭环、已初核等跳过不算错。调用方提交。
    """
    if not flags:
        raise ReviewRefused("没有勾选任何标红")
    if len(flags) > BATCH_REVIEW_MAX:
        raise ReviewRefused(f"一次最多批量复核 {BATCH_REVIEW_MAX} 条，请分批")
    kinds = {flag["kind"] for flag in flags}
    if len(kinds) > 1:
        raise ReviewRefused(f"批量复核只能是同一原因的标红（本次勾了 {'、'.join(sorted(kinds))}），请按原因分开处理")
    if not (note or "").strip():
        raise ReviewRefused("请写一句复核结论")
    counts, skipped = {}, []
    for flag in flags:
        try:
            stage = review(connection, flag, role, actor, note, batch_size=len(flags))
        except ReviewRefused as refused:
            skipped.append((flag["code"], str(refused)))
            continue
        counts[stage] = counts.get(stage, 0) + 1
    return counts, skipped


def spot_check(connection, flag, actor, role, accepted, note):
    """设备部门抽查已由事业部设备员闭环的低危/中危标红：认可留痕；退回则重新进待复核。调用方提交。"""
    note = (note or "").strip()
    if role != ROLE_DEPARTMENT:
        raise ReviewRefused("抽查由设备部门做")
    if not note:
        raise ReviewRefused("请写一句抽查意见")
    if not flag["reviewed_at"] or risk_of(flag) == RISK_HIGH:
        raise ReviewRefused("只能抽查已由事业部复核闭环的低危/中危标红")
    moment = now_text()
    if accepted:
        connection.execute("UPDATE flags SET spot_checked_at=?, spot_checker=?, spot_check_note=? WHERE id=?",
                           (moment, actor, note, flag["id"]))
        stage = STAGE_SPOT_OK
    else:
        # 退回重核：清掉原闭环结论（原结论在 flag_reviews 里留着），重新进待复核清单
        connection.execute("UPDATE flags SET reviewed_at=NULL, reviewer=NULL, review_note=NULL, spot_checked_at=?,"
                           " spot_checker=?, spot_check_note=? WHERE id=?", (moment, actor, note, flag["id"]))
        stage = STAGE_SPOT_REOPEN
    _log(connection, flag["id"], stage, actor, role, note, 1)
    record_audit(connection, actor, f"标红{stage}", f"{flag['code']} {flag['kind']}：{note}")
    return stage


def review_history(connection, flag_ids):
    """{标红 id: [复核动作行]}（页面展开看复核过程用）。"""
    if not flag_ids:
        return {}
    history = {}
    marks = ",".join("?" * len(flag_ids))
    for row in connection.execute(f"SELECT * FROM flag_reviews WHERE flag_id IN ({marks}) ORDER BY id", list(flag_ids)):
        history.setdefault(row["flag_id"], []).append(row)
    return history
