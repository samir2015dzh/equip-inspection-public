# -*- coding: utf-8 -*-
"""后台账号与权限（主系统，内网）。

需求依据：
  - 需求§3：操作者不建账号；需要登录的只有后台三方——事业部设备员、设备部门、管理员。
  - 需求「其他已讨论要点·权限」（2026-12-11 修订）：事业部设备员（本事业部 + 审核 + 后台更正）／
    设备部门（全部 + 统计导出 + 后台更正）／管理员（模板、二维码、设备名单、后台账号）。
    退回机制已取消（工单 #4 第 2 条），「退回」权限随之删除。
  - 需求§9：应检班次设置权在事业部设备员（本事业部设备），设备部门/管理员也可改；设备员可建班组。
  - 需求§8②：班次例外可由在场操作者或设备员申报；全厂性停工走例外批量申报（需求§10）。

v0 把演示账号与明文密码写死在代码里；本模块改为「账号存库 + 加盐哈希 + 命令行维护」（配置化）。
工单 #3 起：管理端正式登录走 Authelia（认证）+ 身份映射（授权，见 main/identity.py）；
本模块的内置账号退为【仅开发/应急】口径——默认关闭，只有显式设置 MAIN_EMERGENCY_LOGIN=1 时登录页才开放，
每次使用都写留痕。角色与权限表（ROLES、PERMISSIONS）两种登录方式共用。

命令行用法（在仓库根目录执行）：
  python -m main.accounts add <用户名> --role 管理员|设备部门|事业部设备员 [--division 事业部]   # 交互输入密码
  python -m main.accounts list
  python -m main.accounts disable <用户名>
"""
import argparse
import getpass
import os
import sys

from werkzeug.security import check_password_hash, generate_password_hash

ROLE_ADMIN = "管理员"
ROLE_DEPARTMENT = "设备部门"
ROLE_DIVISION_STAFF = "事业部设备员"
ROLES = (ROLE_ADMIN, ROLE_DEPARTMENT, ROLE_DIVISION_STAFF)

# 权限 → 允许的角色。事业部设备员拿到的权限一律只作用于本事业部设备（由 scope 检查保证）。
PERMISSIONS = {
    "manage_templates": {ROLE_ADMIN},                                    # 模板导入（管理员）
    # 二维码标签打印/补打、令牌作废重发。工单 #6 第 3 条：事业部设备员管本事业部设备（范围由 device_in_scope_or_404 /
    # visible_devices 在服务端强制，越权一律 404），设备部门与管理员管全部
    "manage_qr_codes": {ROLE_ADMIN, ROLE_DEPARTMENT, ROLE_DIVISION_STAFF},
    "maintain_device_list": {ROLE_ADMIN, ROLE_DIVISION_STAFF},           # 设备增删改/Excel 导入（管理员；设备员维护本事业部名单）
    "set_shift_plan": {ROLE_ADMIN, ROLE_DEPARTMENT, ROLE_DIVISION_STAFF},  # 应检班次（需求§9）
    "set_device_status": {ROLE_ADMIN, ROLE_DEPARTMENT, ROLE_DIVISION_STAFF},  # 闲置/封存/停运（需求§8①由设备员设定）
    "manage_teams": {ROLE_ADMIN, ROLE_DEPARTMENT, ROLE_DIVISION_STAFF},  # 建班组、设备归属班组（需求§9）
    "review_flags": {ROLE_DEPARTMENT, ROLE_DIVISION_STAFF},              # 标红复核（需求§2：部门与本事业部设备员双方）
    # 跨班后后台更正（工单 #4 第 2 条②：设备员（本事业部）/设备部门/管理员）
    "correct_records": {ROLE_ADMIN, ROLE_DEPARTMENT, ROLE_DIVISION_STAFF},
    "query_records": {ROLE_DEPARTMENT, ROLE_DIVISION_STAFF},             # 「有疑问」标记与跟进（第 2 条③）
    "post_close_revision": {ROLE_ADMIN, ROLE_DEPARTMENT},                # 封账后期后修订单（第 2 条⑥）
    "maintain_abnormal_events": {ROLE_DEPARTMENT, ROLE_DIVISION_STAFF},  # 补录 ERP 单号、确认恢复（需求§4）、
                                                                         # 误报作废与争议保留（第 6 条①、第 7 条）
    "declare_exception": {ROLE_DEPARTMENT, ROLE_DIVISION_STAFF},        # 后台申报班次例外（含批量）
    "backfill_exception": {ROLE_DEPARTMENT, ROLE_DIVISION_STAFF},       # 已结束班次事后补报（第 3 条④：仅内网后台）
    "transfer_device": {ROLE_ADMIN, ROLE_DEPARTMENT},                   # 设备跨事业部调拨（第 8 条）
    "grant_device_history": {ROLE_ADMIN},                               # 调拨前历史可见权（第 8 条：管理员显式配置）
    "handle_notifications": {ROLE_ADMIN, ROLE_DEPARTMENT},              # 处理系统内通知（补报超限等，第 3 条③）
    # 作废令牌拦截记录的放行/作废（工单 #8 第 2 条：通知设备部门与所属事业部设备员，设备员只处置本事业部的）
    "handle_held_records": {ROLE_DEPARTMENT, ROLE_DIVISION_STAFF},
    "monthly_package": {ROLE_ADMIN, ROLE_DEPARTMENT},                   # 全厂点检月汇总包（设备部门统计导出）
    "publish_config": {ROLE_ADMIN},                                     # 手动重发采集端配置包
    "view_ferry_log": {ROLE_ADMIN, ROLE_DEPARTMENT},                    # 摆渡导入流水含全厂各事业部的摘要
    "view_queue": {ROLE_ADMIN, ROLE_DEPARTMENT},                        # 后台队列与照片存储状态（工单 #2）
    "retry_tasks": {ROLE_ADMIN},                                        # 失败任务人工重试（运维动作，管理员）
    "manage_identities": {ROLE_ADMIN},                                  # 身份映射（Authelia 用户 → 角色/事业部，工单 #3）
    "manage_api_tokens": {ROLE_ADMIN},                                  # 对外只读 API 令牌签发/吊销、看调用审计（工单 #5）
    "manage_backup": {ROLE_ADMIN},                                      # 备份设置、立即备份、恢复（工单 #7 第 6 条：仅管理员）
    # 工单 #11（平台治理补强）
    "view_audit": {ROLE_ADMIN, ROLE_DEPARTMENT},                        # 操作留痕与导出审计只读查看（第 1 条；全厂留痕含各事业部）
    "spot_check_flags": {ROLE_DEPARTMENT},                              # 抽查事业部已闭环的低/中危标红（第 3 条）
    "restore_device": {ROLE_ADMIN},                                     # 停用（报废）设备恢复，重发令牌（第 7 条：管理员侧入口）
    "set_plate_waiver": {ROLE_DEPARTMENT, ROLE_DIVISION_STAFF},         # 铭牌损毁临时豁免期（第 6 条：设备员管本事业部设备）
    "manage_pilot": {ROLE_ADMIN},                                       # 设备试点标签（第 8 条：圈定对账与试运行清库范围）
    "pilot_reconcile": {ROLE_ADMIN, ROLE_DEPARTMENT},                   # 纸电双轨对账（第 8 条：并行验收报告）
}


def role_has(role, permission):
    return role in PERMISSIONS[permission]


def find_active_account(connection, username):
    return connection.execute("SELECT * FROM accounts WHERE username=? AND active=1", (username,)).fetchone()


def verify_login(connection, username, password):
    """校验账号密码，成功返回账号行，失败返回 None（不区分「无此账号」与「密码错」，避免枚举账号）。"""
    account = find_active_account(connection, username)
    if account and check_password_hash(account["password_hash"], password):
        return account
    return None


def create_or_update_account(connection, username, password, role, division, created_at):
    if role not in ROLES:
        raise ValueError(f"角色只能是：{'、'.join(ROLES)}")
    if role == ROLE_DIVISION_STAFF and not division:
        raise ValueError("事业部设备员必须指定所属事业部")
    if role != ROLE_DIVISION_STAFF:
        division = None
    connection.execute(
        "INSERT INTO accounts(username, password_hash, role, division, active, created_at) VALUES (?,?,?,?,1,?)"
        " ON CONFLICT(username) DO UPDATE SET password_hash=excluded.password_hash, role=excluded.role,"
        " division=excluded.division, active=1",
        (username, generate_password_hash(password), role, division, created_at))


# 演示用身份映射（工单 #3）：与 deploy/authelia/users_database.yml 里的演示用户一一对应，仅 SEED_DEMO_ACCOUNTS=1 时创建。
# 演示用户 newcomer 故意不建映射，用来演示「已认证但未开通 → 无权限页」。事业部名均为虚构。
DEMO_IDENTITY_MAPPINGS = (
    ("it_admin", "演示管理员（信息技术部）", ROLE_ADMIN, ()),
    ("dept_lead", "演示设备部门", ROLE_DEPARTMENT, ()),
    ("staff_multi", "演示设备员（兼管两个事业部）", ROLE_DIVISION_STAFF, ("精密加工事业部", "重型装配事业部")),
    ("staff_jj", "演示设备员（精密加工）", ROLE_DIVISION_STAFF, ("精密加工事业部",)),
    ("staff_zp", "演示设备员（重型装配）", ROLE_DIVISION_STAFF, ("重型装配事业部",)),
)

# 演示内置账号（应急登录用，默认关闭）：仅当种子脚本带 SEED_DEMO_ACCOUNTS=1 时创建；正式环境不要开。
# 事业部名与样例设备名单（seed/make_sample.py）一致，均为虚构。
DEMO_ACCOUNTS = (
    ("admin", "admin123", ROLE_ADMIN, None),
    ("dept", "dept123", ROLE_DEPARTMENT, None),
    ("staff_jj", "staff123", ROLE_DIVISION_STAFF, "精密加工事业部"),
    ("staff_zp", "staff123", ROLE_DIVISION_STAFF, "重型装配事业部"),
)


def _command_line(argv):
    # 延迟导入：网页进程 import 本模块时不需要初始化数据库
    from main import database

    parser = argparse.ArgumentParser(prog="python -m main.accounts", description="主系统后台账号维护")
    commands = parser.add_subparsers(dest="command", required=True)
    add = commands.add_parser("add", help="新建或重置账号（密码交互输入，或读环境变量 ACCOUNT_PASSWORD）")
    add.add_argument("username")
    add.add_argument("--role", required=True, choices=ROLES)
    add.add_argument("--division", default=None)
    commands.add_parser("list", help="列出账号")
    disable = commands.add_parser("disable", help="停用账号")
    disable.add_argument("username")
    args = parser.parse_args(argv)

    database.initialize()
    connection = database.connect()
    if args.command == "add":
        password = os.environ.get("ACCOUNT_PASSWORD") or getpass.getpass("密码：")
        if len(password) < 8:
            print("密码至少 8 位", file=sys.stderr)
            return 2
        create_or_update_account(connection, args.username, password, args.role, args.division, database.now_text())
        database.record_audit(connection, "命令行", "新建/重置账号", f"{args.username}（{args.role} {args.division or ''}）")
        print(f"已保存账号 {args.username}")
    elif args.command == "list":
        for row in connection.execute("SELECT username, role, division, active FROM accounts ORDER BY role, username"):
            print(f"{row['username']}\t{row['role']}\t{row['division'] or '全部'}\t{'启用' if row['active'] else '停用'}")
    elif args.command == "disable":
        connection.execute("UPDATE accounts SET active=0 WHERE username=?", (args.username,))
        database.record_audit(connection, "命令行", "停用账号", args.username)
        print(f"已停用 {args.username}")
    connection.commit()
    connection.close()
    return 0


if __name__ == "__main__":
    sys.exit(_command_line(sys.argv[1:]))
