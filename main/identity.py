# -*- coding: utf-8 -*-
"""管理端身份与授权（主系统，内网）：信任 Authelia 认证网关传来的身份，应用内做「身份 → 角色/事业部」映射（工单 #3）。

在双端架构里的位置：只管主系统（管理端）。采集端不经过 Authelia、不建账号——操作者扫码即填（需求§3），本模块与之无关。

分工（项目方 2026-12-11 定：认证归 Authelia、授权归应用）：
  - 认证（你是谁、密码对不对、失败限速锁定、会话过期）全部由 Authelia 承担，应用内不重复实现；
    Authelia 认证通过后，网关（nginx）把用户名放进请求头 Remote-User 转给主系统。
  - 授权（能做什么、能看哪些事业部）由本模块的映射表决定：管理员在「身份映射」页维护
    「Authelia 用户名 → 角色（管理员/设备部门/事业部设备员）+ 事业部（设备员可兼管多个，多对多）」。
  - 已认证但没有映射（或映射已停用）的用户：只给无权限页，不默认放行任何页面。

信任边界：只有网关能设置身份请求头。主系统不对外暴露端口（compose 里只在内部网络、由网关转发），
网关每次转发还带一个共享口令请求头（AUTH_GATEWAY_SECRET），口令不符的请求头一律不信——防止内部网络里
别的容器伪造身份头直接访问主系统。

内置账号登录（accounts 表 + 登录页）退为仅开发/应急口径：默认关闭，MAIN_EMERGENCY_LOGIN=1 才开放，
见 main/accounts.py 与 README「应急登录」。

命令行（初次部署时给第一个管理员建映射，之后在页面上维护）：
  python -m main.identity set <Authelia用户名> --role 管理员|设备部门|事业部设备员 [--division 事业部 ...] [--name 显示名]
  python -m main.identity list
  python -m main.identity disable <Authelia用户名>
"""
import argparse
import os
import secrets
import sys

from main.accounts import ROLE_DIVISION_STAFF, ROLES

# 网关转发身份用的请求头（Authelia 官方 nginx 集成的默认头名，可用环境变量改）
USER_HEADER = os.environ.get("AUTH_USER_HEADER", "Remote-User")
NAME_HEADER = os.environ.get("AUTH_NAME_HEADER", "Remote-Name")
# 网关与主系统之间的共享口令请求头：nginx 每次转发都带上，主系统核对后才信任身份头
GATEWAY_SECRET_HEADER = "X-Auth-Gateway-Secret"

SOURCE_GATEWAY = "统一认证"      # 经 Authelia 网关认证
SOURCE_EMERGENCY = "应急登录"    # 内置账号登录（默认关闭）

IDENTITY_SCHEMA = """
CREATE TABLE IF NOT EXISTS identity_mappings(
    username TEXT PRIMARY KEY,            -- Authelia 用户名（网关请求头 Remote-User 的值）
    display_name TEXT,                    -- 显示名（选填）
    role TEXT NOT NULL,                   -- 管理员 / 设备部门 / 事业部设备员
    active INTEGER NOT NULL DEFAULT 1,    -- 0 = 停用：已认证也只给无权限页
    note TEXT,
    updated_by TEXT, updated_at TEXT
);
CREATE TABLE IF NOT EXISTS identity_mapping_divisions(
    username TEXT NOT NULL,               -- 只有事业部设备员有；一个设备员可兼管多个事业部
    division TEXT NOT NULL,
    PRIMARY KEY(username, division)
);
"""


class MappingProblem(ValueError):
    """映射内容不合规（如设备员没选事业部），带给管理员看的中文原因。"""


def emergency_login_enabled():
    """内置账号登录是否开放：只有显式设置 MAIN_EMERGENCY_LOGIN=1 才开（默认关闭）。"""
    return os.environ.get("MAIN_EMERGENCY_LOGIN") == "1"


def gateway_secret():
    return os.environ.get("AUTH_GATEWAY_SECRET", "")


def trusted_gateway_user(headers):
    """从请求头取经网关认证的用户名；网关口令没配或不符、没有身份头时返回 None（一律不信）。"""
    expected = gateway_secret()
    given = headers.get(GATEWAY_SECRET_HEADER, "")
    if not expected or not secrets.compare_digest(given, expected):
        return None
    username = headers.get(USER_HEADER, "").strip()
    return username[:100] or None


def find_mapping(connection, username):
    """取一个身份的映射（含事业部列表），没有返回 None。"""
    row = connection.execute("SELECT * FROM identity_mappings WHERE username=?", (username,)).fetchone()
    if row is None:
        return None
    mapping = dict(row)
    mapping["divisions"] = tuple(r["division"] for r in connection.execute(
        "SELECT division FROM identity_mapping_divisions WHERE username=? ORDER BY division", (username,)))
    return mapping


def list_mappings(connection):
    return [find_mapping(connection, row["username"])
            for row in connection.execute("SELECT username FROM identity_mappings ORDER BY role, username")]


def describe(mapping):
    """映射的一句话说明（留痕与页面用）。"""
    if mapping is None:
        return "无映射"
    text = mapping["role"]
    if mapping["divisions"]:
        text += "（" + "、".join(mapping["divisions"]) + "）"
    if not mapping["active"]:
        text += "【已停用】"
    return text


def save_mapping(connection, username, role, divisions, active, display_name, note, actor, now_text):
    """新建或修改一个映射，返回 (改前说明, 改后说明)。不提交事务、不写留痕，由调用方一起做。

    规则：事业部设备员必须至少有一个事业部；其他角色看全部事业部，不存事业部。
    """
    from main.database import record_audit  # 延迟导入：本模块会被 database 之前导入
    username = username.strip()
    if not username:
        raise MappingProblem("请填写 Authelia 用户名")
    if role not in ROLES:
        raise MappingProblem(f"角色只能是：{'、'.join(ROLES)}")
    divisions = sorted({d.strip() for d in divisions if d and d.strip()})
    if role == ROLE_DIVISION_STAFF and not divisions:
        raise MappingProblem("事业部设备员至少要指定一个事业部")
    if role != ROLE_DIVISION_STAFF:
        divisions = []
    before = describe(find_mapping(connection, username))
    connection.execute(
        "INSERT INTO identity_mappings(username, display_name, role, active, note, updated_by, updated_at)"
        " VALUES (?,?,?,?,?,?,?) ON CONFLICT(username) DO UPDATE SET display_name=excluded.display_name,"
        " role=excluded.role, active=excluded.active, note=excluded.note, updated_by=excluded.updated_by,"
        " updated_at=excluded.updated_at",
        (username, (display_name or "").strip()[:50], role, 1 if active else 0, (note or "").strip()[:200], actor, now_text))
    connection.execute("DELETE FROM identity_mapping_divisions WHERE username=?", (username,))
    for division in divisions:
        connection.execute("INSERT INTO identity_mapping_divisions(username, division) VALUES (?,?)", (username, division))
    after = describe(find_mapping(connection, username))
    record_audit(connection, actor, "身份映射变更", f"{username}：{before} → {after}")
    return before, after


def account_from_mapping(mapping, source):
    """把映射转成页面层用的「当前账号」：username、role、divisions（设备员的事业部元组，其他角色为空）、source。"""
    return {"username": mapping["username"], "display_name": mapping.get("display_name") or "",
            "role": mapping["role"], "divisions": tuple(mapping["divisions"]), "source": source}


def account_from_local(row):
    """内置账号（应急登录）转成同样的结构。内置账号只有一个事业部。"""
    return {"username": row["username"], "display_name": "", "role": row["role"],
            "divisions": (row["division"],) if row["division"] else (), "source": SOURCE_EMERGENCY}


# ---------------------------------------------------------------- 命令行

def _command_line(argv):
    from main import database

    parser = argparse.ArgumentParser(prog="python -m main.identity", description="管理端身份映射维护（Authelia 用户名 → 角色/事业部）")
    commands = parser.add_subparsers(dest="command", required=True)
    put = commands.add_parser("set", help="新建或修改映射")
    put.add_argument("username")
    put.add_argument("--role", required=True, choices=ROLES)
    put.add_argument("--division", action="append", default=[], help="事业部（设备员可写多次）")
    put.add_argument("--name", default="")
    commands.add_parser("list", help="列出映射")
    disable = commands.add_parser("disable", help="停用映射")
    disable.add_argument("username")
    args = parser.parse_args(argv)

    database.initialize()
    connection = database.connect()
    try:
        if args.command == "set":
            try:
                _, after = save_mapping(connection, args.username, args.role, args.division, True, args.name, "",
                                        "命令行", database.now_text())
            except MappingProblem as problem:
                print(problem, file=sys.stderr)
                return 2
            print(f"已保存：{args.username} → {after}")
        elif args.command == "list":
            for mapping in list_mappings(connection):
                print(f"{mapping['username']}\t{describe(mapping)}")
        elif args.command == "disable":
            mapping = find_mapping(connection, args.username)
            if mapping is None:
                print(f"没有 {args.username} 的映射", file=sys.stderr)
                return 2
            save_mapping(connection, args.username, mapping["role"], mapping["divisions"], False,
                         mapping["display_name"], mapping["note"], "命令行", database.now_text())
            print(f"已停用 {args.username}")
        connection.commit()
    finally:
        connection.close()
    return 0


if __name__ == "__main__":
    sys.exit(_command_line(sys.argv[1:]))
