#!/bin/sh
# 主系统 PostgreSQL 首次初始化（#41 建，#46 改为调用共用的 bootstrap.sql）：建库与三个账号，只在数据卷为空时执行一次。
# 口令来自环境变量，演示值见 docker-compose.yml，正式环境另行配置（见 docs/postgres-ops.md「账号与口令」）。
set -eu
psql -v ON_ERROR_STOP=1 --username "$POSTGRES_USER" --dbname postgres \
    -v migrator_password="$EQUIP_MIGRATOR_PASSWORD" \
    -v app_password="$EQUIP_APP_PASSWORD" \
    -v monitor_password="$EQUIP_MONITOR_PASSWORD" \
    -f /etc/equip-postgres/bootstrap.sql
