# -*- coding: utf-8 -*-
"""导出与打印审计、只追加留痕的查询（主系统，内网；工单 #11 第 1 条）。

在双端架构里的位置：主系统内部的留痕层。所有批量导出（月度矩阵、异常清单、点检月汇总包下载、导入错误表、
纸电对账报告）与二维码批量打印都要经 record_export 记一笔：谁、何时、什么范围、多少条。
审计日志 audit_log、修改历史 record_corrections、导出审计 export_audit 等是「只追加」的：库里的触发器禁止
UPDATE/DELETE（main/database.py 的 _APPEND_ONLY_TABLES），任何角色（含管理员）在应用里都改不了、删不掉；
「操作留痕」页（main/views_governance.py）只读展示，不提供任何修改入口。

「强制」怎么保证：导出类视图都先调 record_export、提交成功后才把文件交出去——审计写不进去（库锁、磁盘满），
文件也不给，宁可让用户重试，也不出现「导出了但没留痕」。
"""
from main.database import now_text

# 导出种类（export_audit.kind）
EXPORT_MATRIX = "月度矩阵导出"
EXPORT_ABNORMAL = "异常清单导出"
EXPORT_MONTHLY_PACKAGE = "点检月汇总包下载"
EXPORT_LABELS = "二维码标签打印"
EXPORT_IMPORT_ERRORS = "导入错误表下载"
EXPORT_PILOT_REPORT = "纸电对账报告导出"
EXPORT_KINDS = (EXPORT_MATRIX, EXPORT_ABNORMAL, EXPORT_MONTHLY_PACKAGE, EXPORT_LABELS, EXPORT_IMPORT_ERRORS,
                EXPORT_PILOT_REPORT)

# 范围说明最多保留的字数：够写「账号范围 + 筛选条件 + 前若干个设备编号」，审计页一个单元格看得完
SCOPE_TEXT_MAX_CHARS = 500


def record_export(connection, actor, kind, scope, row_count, unit, filename=None):
    """记一笔导出/打印审计（调用方负责提交；提交成功后才交出文件，见模块说明）。返回审计行 id。"""
    cursor = connection.execute(
        "INSERT INTO export_audit(ts, actor, kind, scope, row_count, unit, filename) VALUES (?,?,?,?,?,?,?)",
        (now_text(), actor, kind, (scope or "")[:SCOPE_TEXT_MAX_CHARS], int(row_count), unit, filename))
    return cursor.lastrowid


def export_rows(connection, kind=None, actor=None, limit=300):
    """导出审计（新的在前），可按种类、操作人筛选。"""
    sql, args = "SELECT * FROM export_audit WHERE 1=1", []
    if kind:
        sql, args = sql + " AND kind=?", args + [kind]
    if actor:
        sql, args = sql + " AND actor=?", args + [actor]
    return connection.execute(sql + " ORDER BY id DESC LIMIT ?", args + [limit]).fetchall()


def audit_rows(connection, keyword=None, actor=None, limit=300):
    """操作留痕（新的在前），可按动作/详情关键字、操作人筛选。"""
    sql, args = "SELECT * FROM audit_log WHERE 1=1", []
    if keyword:
        pattern = "%" + keyword.replace("\\", "\\\\").replace("%", "\\%").replace("_", "\\_") + "%"
        sql += " AND (action LIKE ? ESCAPE '\\' OR detail LIKE ? ESCAPE '\\')"
        args += [pattern, pattern]
    if actor:
        sql, args = sql + " AND actor=?", args + [actor]
    return connection.execute(sql + " ORDER BY id DESC LIMIT ?", args + [limit]).fetchall()
