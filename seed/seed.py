# -*- coding: utf-8 -*-
"""种子脚本：把样例模板与样例设备导入主系统，并生成一份采集端配置包（演示环境初始化用）。

在双端架构里的位置：只写主系统（内网）的数据库；采集端（外网）的模板、设备、令牌一律经配置包下发，
与正式运行时的数据流向完全一致（v0 由本脚本直接写两端数据库，靠「同序插入」凑出一致的点检项编号）。

可重复执行：模板按点检项名称对位更新、设备按编号更新，已有令牌不变。
环境变量 SEED_DEMO_ACCOUNTS=1 时创建演示内置账号（DEMO_ACCOUNTS，应急登录用）与演示身份映射
（DEMO_IDENTITY_MAPPINGS，对应 Authelia 演示用户），见 main/accounts.py；正式环境不要设。

用法：在仓库根目录执行 python -m seed.seed
"""
import os

from common.business_calendar import factory_now
from common.excel_import import parse_devices, parse_template
from main import database
from main.accounts import DEMO_ACCOUNTS, DEMO_IDENTITY_MAPPINGS, create_or_update_account
from main.identity import find_mapping, save_mapping
from main.config_publish import publish_collector_config
from main.device_registry import create_or_update_device, find_template_id, import_template

SAMPLE_DIR = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "sample")
SAMPLE_TEMPLATE = os.path.join(SAMPLE_DIR, "样例点检表模板-数控机床.xlsx")
SAMPLE_DEVICES = os.path.join(SAMPLE_DIR, "样例设备名单.xlsx")
SEED_ACTOR = "种子脚本"


def main():
    database.initialize()
    connection = database.connect()
    template_name, items = parse_template(SAMPLE_TEMPLATE)
    import_template(connection, template_name, items, SEED_ACTOR)
    devices = parse_devices(SAMPLE_DEVICES)
    today = factory_now().date()
    for device in devices:
        device["template_id"] = find_template_id(connection, device["template_name"])
        create_or_update_device(connection, device, SEED_ACTOR, today)
    if os.environ.get("SEED_DEMO_ACCOUNTS") == "1":
        for username, password, role, division in DEMO_ACCOUNTS:
            exists = connection.execute("SELECT 1 FROM accounts WHERE username=?", (username,)).fetchone()
            if not exists:  # 已存在的账号不覆盖（演示中改过的密码不被重置）
                create_or_update_account(connection, username, password, role, division, database.now_text())
        for username, display_name, role, divisions in DEMO_IDENTITY_MAPPINGS:
            if find_mapping(connection, username) is None:  # 已有的不覆盖（演示中改过的映射保留）
                save_mapping(connection, username, role, divisions, True, display_name, "演示映射", SEED_ACTOR,
                             database.now_text())
    connection.commit()
    filename = publish_collector_config(connection)
    print(f"种子完成：模板「{template_name}」{len(items)} 项，设备 {len(devices)} 台；采集端配置包 {filename}")
    for row in connection.execute("SELECT code, name, qr_token FROM devices ORDER BY code"):
        print(f"  {row['code']} {row['name']}  填表路径 /f/{row['qr_token']}")
    connection.close()


if __name__ == "__main__":
    main()
