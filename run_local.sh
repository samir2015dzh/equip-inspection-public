#!/bin/bash
# 无 Docker 时在本机起一整套（开发、演示用）：采集端（网页+后台）+ 主系统（网页+后台+备份）+ 模拟摆渡，都是现行 Rust 版（工单 #89 ④）。
# 用法：bash run_local.sh        （Ctrl-C 停止；数据留在 .local-run/ 与数据库 ei_local 里，下次接着用）
# 前提：
#   - Rust 工具链（stable）、python3、psql；
#   - 一个本机 PostgreSQL，EI_LOCAL_PG_ADMIN_URL 给能建库建账号的管理连接，
#     如 postgres://postgres:密码@127.0.0.1:5432/postgres（写 TCP 主机）。
# 主系统只认网关带来的身份，本机没有 Authelia：scripts/local_gateway.py 顶替网关，只监听本机，在 /__user 换账号。
# 口令都是写死的演示口令，程序在 EI_DEMO_MODE=1 下才肯用；不要拿这套对外提供服务。
set -euo pipefail
cd "$(dirname "$0")"

ADMIN_URL="${EI_LOCAL_PG_ADMIN_URL:-}"
if [ -z "$ADMIN_URL" ]; then
  echo "请先设 EI_LOCAL_PG_ADMIN_URL：本机 PostgreSQL 的管理连接，如 postgres://postgres:密码@127.0.0.1:5432/postgres" >&2
  exit 1
fi
for tool in cargo psql python3; do
  command -v "$tool" >/dev/null || { echo "缺 $tool，装好再跑" >&2; exit 1; }
done
COLLECTOR_PORT="${EI_LOCAL_COLLECTOR_PORT:-5001}"   # 手机填表页
MAIN_PORT="${EI_LOCAL_MAIN_PORT:-5002}"             # 管理端（经本机小网关）
INNER_PORT="${EI_LOCAL_INNER_PORT:-5003}"           # 主系统自己监听的端口，不直接打开
RUN="$PWD/.local-run"
mkdir -p "$RUN/logs"

echo "编译（第一次要几分钟）…"
cargo build --release --locked -p ei-app
BIN="${CARGO_TARGET_DIR:-$PWD/target}/release/equip-inspection"

# 库与两个账号：迁移账号是库的主人，应用账号日常用（与正式部署同一分工）
sql() { psql -X -q -v ON_ERROR_STOP=1 "$ADMIN_URL" "$@"; }
for role in ei_local_mig ei_local_app; do
  [ "$(sql -Atc "SELECT 1 FROM pg_roles WHERE rolname='$role'")" = 1 ] || sql -c "CREATE ROLE $role LOGIN PASSWORD 'local-demo-only'"
done
if [ "$(sql -Atc "SELECT 1 FROM pg_database WHERE datname='ei_local'")" != 1 ]; then
  sql -c "GRANT ei_local_mig TO CURRENT_USER" -c "CREATE DATABASE ei_local OWNER ei_local_mig TEMPLATE template0 ENCODING 'UTF8' LOCALE_PROVIDER libc LC_COLLATE 'C' LC_CTYPE 'C.UTF-8'"
  sql -c "REVOKE ALL ON DATABASE ei_local FROM PUBLIC" -c "GRANT CONNECT ON DATABASE ei_local TO ei_local_app"
fi
HOST_PORT="$(python3 -c 'import sys,urllib.parse as u; p=u.urlparse(sys.argv[1]); print((p.hostname or "127.0.0.1") + ":" + str(p.port or 5432))' "$ADMIN_URL")"
MIGRATE_URL="postgres://ei_local_mig:local-demo-only@$HOST_PORT/ei_local"

export EI_DEMO_MODE=1 SEED_DEMO_IDENTITIES=1
export FERRY_PASSPHRASE="${FERRY_PASSPHRASE:-demo-only-ferry-passphrase-change-me}"
export AUTH_GATEWAY_SECRET="${AUTH_GATEWAY_SECRET:-demo-only-gateway-secret-change-me}"
export MAIN_PG_URL="postgres://ei_local_app:local-demo-only@$HOST_PORT/ei_local"
export COLLECTOR_DATA="$RUN/collector" MAIN_DATA="$RUN/main" MAIN_BACKUP_DIR="$RUN/backup"
export FERRY_OUTBOX="$RUN/bus/outbox" FERRY_INBOX="$RUN/bus/inbox" CONFIG_OUTBOX="$RUN/bus/config-outbox" CONFIG_INBOX="$RUN/bus/config-inbox"
export COLLECTOR_BIND="127.0.0.1:$COLLECTOR_PORT" MAIN_BIND="127.0.0.1:$INNER_PORT"
export COLLECTOR_PUBLIC_URL="${COLLECTOR_PUBLIC_URL:-http://127.0.0.1:$COLLECTOR_PORT}"
export FERRY_INTERVAL="${FERRY_INTERVAL:-2}" COLLECTOR_WORKER_INTERVAL="${COLLECTOR_WORKER_INTERVAL:-2}" MAIN_WORKER_INTERVAL="${MAIN_WORKER_INTERVAL:-2}"

MAIN_PG_MIGRATE_URL="$MIGRATE_URL" "$BIN" main pg migrate
if [ ! -e "$RUN/seeded" ]; then
  MAIN_PG_MIGRATE_URL="$MIGRATE_URL" "$BIN" main seed sample
  touch "$RUN/seeded"
fi

PIDS=()
trap 'kill "${PIDS[@]}" 2>/dev/null; wait 2>/dev/null' EXIT
trap 'exit 0' INT TERM
start() { local name="$1"; shift; "$@" >>"$RUN/logs/$name.log" 2>&1 & PIDS+=($!); }
start ferry "$BIN" ferry
start collector "$BIN" collector serve
start collector-worker "$BIN" collector worker
start main "$BIN" main serve
start main-worker "$BIN" main worker
start main-backup-worker env MAIN_PG_MIGRATE_URL="$MIGRATE_URL" "$BIN" main backup-worker
start gateway python3 scripts/local_gateway.py "$MAIN_PORT" "$INNER_PORT"

for url in "http://127.0.0.1:$COLLECTOR_PORT/healthz" "http://127.0.0.1:$INNER_PORT/healthz"; do
  for _ in $(seq 1 60); do "$BIN" healthcheck "$url" 2>/dev/null && break; sleep 1; done
  "$BIN" healthcheck "$url" || { echo "没起来，看 $RUN/logs/" >&2; exit 1; }
done
echo "管理端 http://127.0.0.1:$MAIN_PORT （换账号：http://127.0.0.1:$MAIN_PORT/__user ）"
echo "采集端 http://127.0.0.1:$COLLECTOR_PORT ；填表链接在管理端「设备名单」的设备详情里。日志在 $RUN/logs/ ，按 Ctrl-C 停止。"
# 有一个进程退了就整套停下，不留半套在跑
wait -n || true
echo "有进程退出了，看 $RUN/logs/" >&2
exit 1
