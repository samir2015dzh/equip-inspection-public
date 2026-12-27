#!/bin/sh
# 主系统 PostgreSQL 首次初始化（#46）：把配置基线目录接进 postgresql.conf。只在数据卷为空时由官方镜像执行一次；
# 初始化结束后镜像会重启服务，基线（含 shared_preload_libraries、archive_mode）随之生效。
# 已有数据卷（#41 时建的）不会再跑本脚本：执行 `docker compose down -v` 重建，或按运维文档手工加这一行。
set -eu
cat >> "$PGDATA/postgresql.conf" <<CONF

# 主系统配置基线（#46，deploy/postgres/conf/ 挂在 /etc/equip-postgres/conf）
include_dir = '/etc/equip-postgres/conf'
CONF
