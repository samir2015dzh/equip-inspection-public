#!/bin/sh
# 主系统 PostgreSQL 裸机安装后的配置（工单 #46）：Debian/Ubuntu + PGDG 官方包。按 docs/postgres-ops.md「裸机部署」先装好
# postgresql-<大版本>，再以 root 在仓库根目录运行本脚本。可重复执行（配置覆盖、账号已有则只重设口令、pg_hba 只替换本脚本那一段）。
#
#   sudo EQUIP_MIGRATOR_PASSWORD=… EQUIP_APP_PASSWORD=… EQUIP_MONITOR_PASSWORD=… \
#        deploy/postgres/setup-host.sh --app-cidr 10.0.0.21/32 --listen 'localhost,10.0.0.22'
#
# 参数：
#   --app-cidr   主系统应用所在机器的地址段（必填，pg_hba 只放这个段用三个业务账号连 equip 库；同机部署填 127.0.0.1/32）
#   --listen     监听地址（默认 localhost；应用不在库这台机器上时加库机的内网地址，不要用 *）
#   --version    PostgreSQL 大版本（默认 18）
# 做的事：拷配置基线到 conf.d、装 WAL 归档脚本、建归档目录、改 pg_hba、建库与三个账号、重启、核对。
# 口令只从环境变量读，不写进任何文件（除 PostgreSQL 自己存的口令摘要）。
set -eu

VERSION=18
LISTEN=localhost
APP_CIDR=
ARCHIVE_DIR=/var/lib/equip-wal-archive   # 与 conf/equip.conf 的 archive_command 一致；把备份盘挂到这里
HERE=$(cd "$(dirname "$0")" && pwd)

while [ $# -gt 0 ]; do
    case "$1" in
        --app-cidr) APP_CIDR="$2"; shift 2 ;;
        --listen) LISTEN="$2"; shift 2 ;;
        --version) VERSION="$2"; shift 2 ;;
        *) echo "未知参数：$1" >&2; exit 2 ;;
    esac
done

die() { echo "setup-host.sh：$*" >&2; exit 1; }
[ "$(id -u)" = 0 ] || die "要用 root 运行"
[ -n "$APP_CIDR" ] || die "缺 --app-cidr（主系统应用所在机器的地址段）"
case "$LISTEN" in *'*'*) die "--listen 不要用 *：只监听本机与内网地址" ;; esac
for var in EQUIP_MIGRATOR_PASSWORD EQUIP_APP_PASSWORD EQUIP_MONITOR_PASSWORD; do
    eval "value=\${$var:-}"
    [ -n "$value" ] || die "缺环境变量 $var"
done

command -v pg_lsclusters >/dev/null || die "没找到 pg_lsclusters：先按运维文档装 PGDG 的 postgresql-$VERSION"
PORT=$(pg_lsclusters -h | awk -v v="$VERSION" '$1 == v && $2 == "main" { print $3 }')
[ -n "$PORT" ] || die "没有 $VERSION/main 集群：先按运维文档装 postgresql-$VERSION（装包会自动建 main 集群；程序已装而集群被删过的，用 pg_createcluster $VERSION main --start 补建）"
CONF_DIR=/etc/postgresql/$VERSION/main
DATA_DIR=$(pg_lsclusters -h | awk -v v="$VERSION" '$1 == v && $2 == "main" { print $6 }')
grep -Eq "^[[:space:]]*include_dir[[:space:]]*=[[:space:]]*'conf\.d'" "$CONF_DIR/postgresql.conf" \
    || die "$CONF_DIR/postgresql.conf 里没有 include_dir = 'conf.d'（PGDG 包默认有），请先确认配置来源"

echo "== 配置基线 → $CONF_DIR/conf.d/"
install -d -o postgres -g postgres -m 755 "$CONF_DIR/conf.d"
install -o postgres -g postgres -m 644 "$HERE/conf/equip.conf" "$CONF_DIR/conf.d/equip.conf"
cat > "$CONF_DIR/conf.d/equip-local.conf" <<EOF
# 本机专属（setup-host.sh 生成）：监听地址。内存按本机规格改这里（覆盖 equip.conf 里按 8 GB 定的值），改完重启。
listen_addresses = '$LISTEN'
EOF
chown postgres:postgres "$CONF_DIR/conf.d/equip-local.conf"

echo "== WAL 归档脚本与目录"
install -o root -g root -m 755 "$HERE/equip-archive-wal" /usr/local/bin/equip-archive-wal
install -d -o postgres -g postgres -m 700 "$ARCHIVE_DIR"
if [ "$(df -P "$ARCHIVE_DIR" | awk 'NR==2 {print $1}')" = "$(df -P "$DATA_DIR" | awk 'NR==2 {print $1}')" ]; then
    echo "注意：归档目录 $ARCHIVE_DIR 与数据目录 $DATA_DIR 在同一块盘上；正式环境请把备份盘挂到 $ARCHIVE_DIR" >&2
fi

echo "== pg_hba（只替换 equip 段）"
HBA="$CONF_DIR/pg_hba.conf"
BLOCK=$(cat <<EOF
# >>> equip（setup-host.sh 生成，改请改脚本参数后重跑）
# 超级账号只在本机经套接字（peer）；三个业务账号只能从应用机器地址段连 equip 库；其余网络连接一律拒绝。
# 复制连接（replication）不受 all 匹配，单列：只许超级账号在本机经套接字做基础备份（#44 base-backup.sh），网络复制一律拒绝。
local   all     postgres                                        peer
local   replication  postgres                                   peer
host    replication  all                                0.0.0.0/0  reject
host    replication  all                                ::/0       reject
host    equip   equip_app,equip_migrator,equip_monitor  $APP_CIDR  scram-sha-256
host    all     all                                     0.0.0.0/0  reject
host    all     all                                     ::/0       reject
# <<< equip
EOF
)
TMP=$(mktemp)
awk '/^# >>> equip/{skip=1} !skip{print} /^# <<< equip/{skip=0}' "$HBA" > "$TMP"
{ printf '%s\n' "$BLOCK"; cat "$TMP"; } > "$HBA"
rm -f "$TMP"

echo "== 建库与账号"
su postgres -c "psql -q -v ON_ERROR_STOP=1 -p $PORT -d postgres \
    -v migrator_password=\"\$EQUIP_MIGRATOR_PASSWORD\" -v app_password=\"\$EQUIP_APP_PASSWORD\" \
    -v monitor_password=\"\$EQUIP_MONITOR_PASSWORD\" -f -" < "$HERE/bootstrap.sql"  # 由 root 读文件喂给 psql：仓库目录 postgres 账号未必读得到

echo "== 重启（archive_mode、shared_preload_libraries 要重启才生效）"
pg_ctlcluster "$VERSION" main restart

echo "== 核对"
for setting in archive_mode log_lock_waits deadlock_timeout shared_preload_libraries listen_addresses; do
    printf '%s = %s\n' "$setting" "$(su postgres -c "psql -At -p $PORT -d equip -c 'SHOW $setting'")"
done
cat <<EOF

完成。主系统各进程的连接串（口令用上面的环境变量值，写进部署方保管的环境配置，不进仓库）：
  MAIN_PG_URL=postgres://equip_app:<口令>@<库机地址>:$PORT/equip
  MAIN_PG_MONITOR_URL=postgres://equip_monitor:<口令>@<库机地址>:$PORT/equip      （只给 main serve 与巡检）
  MAIN_PG_MIGRATE_URL=postgres://equip_migrator:<口令>@<库机地址>:$PORT/equip     （发版时跑 main pg migrate；main backup-worker 恢复写回与点检数据到期清理也要用）
下一步：equip-inspection main pg migrate；equip-inspection main pg health。
EOF
