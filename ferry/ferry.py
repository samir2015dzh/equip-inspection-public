# -*- coding: utf-8 -*-
"""模拟摆渡程序：在采集端与主系统之间搬运摆渡包文件，模拟网闸/人工摆渡（需求「推进方式」）。

在双端架构里的位置：
    采集端 FERRY_OUTBOX ──(外→内：点检提交、免检申报)──> 主系统 FERRY_INBOX
    主系统 CONFIG_OUTBOX ──(内→外：采集端配置)────────> 采集端 CONFIG_INBOX
本程序只搬文件、不解包、不看内容，与真实摆渡一样「不需要知道包里是什么」；完整性由导入端校验。
正式部署时由厂里真实通道替代本程序，包格式与目录约定不变。（内→外方向在真实网闸下是否允许，属待明确清单第 4 项。）

搬运保证：只搬已写完整的 .pkg；先复制成目标目录里的 .part 临时文件、落盘后再改名为 .pkg，最后删源文件。
任一步中断，源文件仍在，下一轮重搬；目标侧最多留下一个 .part 残片，导入端不认 .part。

用法：python -m ferry.ferry [--once]
环境变量：FERRY_OUTBOX / FERRY_INBOX / CONFIG_OUTBOX / CONFIG_INBOX / FERRY_INTERVAL（秒，默认 10）
"""
import os
import shutil
import sys
import time

from common.ferry_package import PARTIAL_SUFFIX, list_ready_packages

_HERE = os.path.dirname(os.path.abspath(__file__))
_BUS = os.path.join(_HERE, "..", "bus")


def channels():
    """两条单向通道：(名称, 源目录, 目标目录)。"""
    return (
        ("外→内", os.environ.get("FERRY_OUTBOX", os.path.join(_BUS, "outbox")),
         os.environ.get("FERRY_INBOX", os.path.join(_BUS, "inbox"))),
        ("内→外", os.environ.get("CONFIG_OUTBOX", os.path.join(_BUS, "config-outbox")),
         os.environ.get("CONFIG_INBOX", os.path.join(_BUS, "config-inbox"))),
    )


def move_package(source_dir, target_dir, filename):
    source = os.path.join(source_dir, filename)
    partial = os.path.join(target_dir, filename + PARTIAL_SUFFIX)
    shutil.copyfile(source, partial)
    with open(partial, "rb+") as handle:
        os.fsync(handle.fileno())
    os.replace(partial, os.path.join(target_dir, filename))
    os.remove(source)


def ferry_once():
    """把两条通道里所有已就绪的包各搬一遍，返回搬运总数。"""
    moved = 0
    for name, source_dir, target_dir in channels():
        os.makedirs(source_dir, exist_ok=True)
        os.makedirs(target_dir, exist_ok=True)
        count = 0
        for filename in list_ready_packages(source_dir):
            try:
                move_package(source_dir, target_dir, filename)
                count += 1
            except OSError as error:
                print(f"[摆渡] {name} 搬运 {filename} 失败，下一轮重试：{error}", flush=True)
        if count:
            print(f"[摆渡] {name} 搬运 {count} 个包", flush=True)
        moved += count
    return moved


def main(argv):
    if "--once" in argv:
        ferry_once()
        return 0
    interval = int(os.environ.get("FERRY_INTERVAL", "10"))
    for name, source_dir, target_dir in channels():
        print(f"[摆渡] {name}：{source_dir} → {target_dir}", flush=True)
    print(f"[摆渡] 每 {interval} 秒一趟", flush=True)
    while True:
        ferry_once()
        time.sleep(interval)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
