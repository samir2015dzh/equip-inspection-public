#!/bin/bash
# 无 Docker 时的本地运行（开发/演示用）：种子 + 摆渡 + 采集端（网页+后台）+ 主系统（网页+后台），共享仓库内 bus/ 目录。
# 网页用 Flask 自带服务器（只供开发）；docker-compose 里用 gunicorn。
# 用法：bash run_local.sh        （Ctrl-C 停止）
# 前提：已建虚拟环境并装好依赖（见 README）。PY 环境变量可指定解释器。
set -e
cd "$(dirname "$0")"
if [ -z "$PY" ]; then
  if [ -x .venv/bin/python ]; then PY=.venv/bin/python; else PY=.venv/Scripts/python.exe; fi
fi
export PYTHONPATH="$PWD"
export FERRY_PASSPHRASE="${FERRY_PASSPHRASE:-demo-only-ferry-passphrase-change-me}"
export COLLECTOR_DATA="$PWD/collector/data" MAIN_DATA="$PWD/main/data"
export FERRY_OUTBOX="$PWD/bus/outbox" FERRY_INBOX="$PWD/bus/inbox"
export CONFIG_OUTBOX="$PWD/bus/config-outbox" CONFIG_INBOX="$PWD/bus/config-inbox"
export COLLECTOR_PUBLIC_URL="${COLLECTOR_PUBLIC_URL:-http://localhost:5001}"
# 本地没有 Authelia 网关：开启内置账号应急登录（仅开发/应急口径，工单 #3）
export SEED_DEMO_ACCOUNTS=1 MAIN_SHOW_DEMO_HINT=1 MAIN_EMERGENCY_LOGIN=1
"$PY" -m seed.seed
"$PY" -m ferry.ferry & FERRY_PID=$!
"$PY" -m collector.worker & COLLECTOR_WORKER_PID=$!
"$PY" -m main.worker & MAIN_WORKER_PID=$!
PORT=5001 "$PY" -m collector.app & COLLECTOR_PID=$!
PORT=5002 "$PY" -m main.app & MAIN_PID=$!
trap 'kill $FERRY_PID $COLLECTOR_WORKER_PID $MAIN_WORKER_PID $COLLECTOR_PID $MAIN_PID 2>/dev/null' EXIT
echo "采集端 http://localhost:5001   主系统 http://localhost:5002（演示账号见 README）"
wait
