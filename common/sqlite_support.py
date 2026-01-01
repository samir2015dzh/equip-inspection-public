# -*- coding: utf-8 -*-
"""SQLite 公共设置：两端的业务库与指纹库共用。

在双端架构里的位置：采集端与主系统都是「网页进程（可能多个）+ 后台进程」同时读写同一个 SQLite 文件（工单 #2），
所以库必须处于 WAL 模式——读不挡写、写不挡读，只有写与写之间排队（每次写事务都很短，见各处说明）。
"""
import sqlite3
import time

# 多个进程同时启动时，第一次把库切到 WAL 需要独占锁，会互相撞上。最多重试 20 次、每次隔 0.25 秒（共约 5 秒）。
_WAL_SWITCH_ATTEMPTS = 20
_WAL_SWITCH_PAUSE_SECONDS = 0.25

# 打开连接时的忙等待秒数（sqlite3.connect 的 timeout）：遇到别的连接正持有写锁时，最多排队等这么久再报
# 「database is locked」。两端业务库与主系统指纹库统一用这一个值，只在这里定义。
# 取 15 秒的依据：WAL 下只有写与写排队，各处写事务都很短（毫秒级）；最坏情形是后台进程导入一个摆渡包或
# 处理一批照片时的写事务与多个 gunicorn 进程的提交写入撞在一起，15 秒足够排完队，
# 又明显短于 gunicorn 的请求超时（主系统 120 秒、采集端 300 秒，见 docker-compose.yml），
# 真被卡死时请求会先以「库忙」报错并留下日志，而不是被 gunicorn 无声杀掉。
LOCK_WAIT_SECONDS = 15


def enable_wal_mode(connection):
    """确保库处于 WAL 模式。WAL 设置写在库文件里、永久有效，已经是 WAL 就什么都不做。"""
    for attempt in range(_WAL_SWITCH_ATTEMPTS):
        try:
            if connection.execute("PRAGMA journal_mode").fetchone()[0].lower() == "wal":
                return
            connection.execute("PRAGMA journal_mode = WAL")
            return
        except sqlite3.OperationalError:
            if attempt == _WAL_SWITCH_ATTEMPTS - 1:
                raise
            time.sleep(_WAL_SWITCH_PAUSE_SECONDS)
