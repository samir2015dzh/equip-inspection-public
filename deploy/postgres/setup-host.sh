#!/bin/sh
# 主系统 PostgreSQL 裸机安装后的配置（工单 #46）：Debian/Ubuntu + PGDG 官方包。按 docs/postgres-ops.md「裸机部署」先装好
# postgresql-<大版本>，再以 root 在仓库根目录运行本脚本。可重复执行：换口令、换地址段都是重跑它。重跑时配置基线覆盖、账号已有则
# 只重设口令、pg_hba 只替换本脚本那一段；**本机专属配置 equip-local.conf 与 /etc/default/equip-base-backup 已有就保留**（#66 ④），
# 监听地址只有显式给了 --listen 才改那一行。
#
#   sudo EQUIP_MIGRATOR_PASSWORD=… EQUIP_APP_PASSWORD=… EQUIP_MONITOR_PASSWORD=… \
#        deploy/postgres/setup-host.sh --app-cidr 10.0.0.21/32 --listen 'localhost,10.0.0.22'
#
# 参数：
#   --app-cidr   主系统应用所在机器的地址段（必填，pg_hba 只放这个段用三个业务账号连 equip 库；同机部署填 127.0.0.1/32）
#   --listen     监听地址（首次默认 localhost，重跑时不给就保持现状；应用不在库这台机器上时加库机的内网地址，不要用 *）
#   --version    PostgreSQL 大版本（默认 18）
# 做的事：拷配置基线到 conf.d、装 WAL 归档脚本、建归档目录、装每天一次的基础备份、改 pg_hba、建库与三个账号、重启、核对。
# 口令只从环境变量读，不写进任何文件（除 PostgreSQL 自己存的口令摘要）。
set -eu

VERSION=18
LISTEN=
APP_CIDR=
ARCHIVE_DIR=/var/lib/equip-wal-archive   # 与 conf/equip.conf 的 archive_command 一致；把备份盘挂到这里
BASE_DIR=/var/lib/equip-pg-base           # 基础备份落点，同样放备份盘；要改就改 /etc/default/equip-base-backup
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
# PostgreSQL 按文件名的字节顺序读 conf.d，后读的盖过先读的：基线用 00- 开头排最前，本机专属文件才盖得过它
#（以前基线叫 equip.conf，“.”排在“-”后面，反过来盖掉了 equip-local.conf，本机改的内存从不生效；不要改回那个名字）
install -o postgres -g postgres -m 644 "$HERE/conf/equip.conf" "$CONF_DIR/conf.d/00-equip.conf"
# 每次都清掉旧名字的那一份（#83）：旧版脚本装过、或有人照仓库里的文件名手工拷过，留着就继续盖住本机设置，下面的核对会拒绝往下走。
# 不属于「只为旧版数据留的兼容」，别当旧代码删；公开检查 baremetal-postgres 作业有一步专门守着它
rm -f "$CONF_DIR/conf.d/equip.conf"
LOCAL_CONF="$CONF_DIR/conf.d/equip-local.conf"
if [ ! -f "$LOCAL_CONF" ]; then
    cat > "$LOCAL_CONF" <<EOF
# 本机专属（setup-host.sh 首次生成，之后重跑不覆盖）：监听地址。内存按本机规格改这里（覆盖 00-equip.conf 里按 8 GB 定的值），改完重启。
listen_addresses = '${LISTEN:-localhost}'
EOF
elif [ -n "$LISTEN" ]; then
    # 只换监听地址这一行，内存等本机改过的都留着
    TMP=$(mktemp)
    grep -Ev '^[[:space:]]*listen_addresses[[:space:]=]' "$LOCAL_CONF" > "$TMP" || true
    printf "listen_addresses = '%s'\n" "$LISTEN" >> "$TMP"
    cat "$TMP" > "$LOCAL_CONF"
    rm -f "$TMP"
    echo "已有 equip-local.conf：只把监听地址改成 $LISTEN，其余保留"
else
    echo "已有 equip-local.conf：保留不动（要改监听地址请加 --listen）"
fi
chown postgres:postgres "$LOCAL_CONF"

echo "== WAL 归档脚本与目录"
install -o root -g root -m 755 "$HERE/equip-archive-wal" /usr/local/bin/equip-archive-wal
install -d -o postgres -g postgres -m 700 "$ARCHIVE_DIR"
if [ "$(df -P "$ARCHIVE_DIR" | awk 'NR==2 {print $1}')" = "$(df -P "$DATA_DIR" | awk 'NR==2 {print $1}')" ]; then
    echo "注意：归档目录 $ARCHIVE_DIR 与数据目录 $DATA_DIR 在同一块盘上；正式环境请把备份盘挂到 $ARCHIVE_DIR" >&2
fi

echo "== 每天一次的基础备份（equip-base-backup.timer）"
install -d -o root -g root -m 755 /usr/local/lib/equip-postgres
install -o root -g root -m 755 "$HERE/pitr/base-backup.sh" /usr/local/lib/equip-postgres/base-backup.sh
install -d -o postgres -g postgres -m 700 "$BASE_DIR"
if [ ! -f /etc/default/equip-base-backup ]; then
    cat > /etc/default/equip-base-backup <<EOF
# 数据库基础备份的本机设置（setup-host.sh 首次生成，之后重跑不覆盖）
PG_BIN=/usr/lib/postgresql/$VERSION/bin
PGPORT=$PORT
BASE_BACKUP_DIR=$BASE_DIR
WAL_ARCHIVE_DIR=$ARCHIVE_DIR
KEEP_DAYS=14
EOF
fi
install -o root -g root -m 644 "$HERE/systemd/equip-base-backup.service" "$HERE/systemd/equip-base-backup.timer" /etc/systemd/system/
if [ -d /run/systemd/system ]; then
    systemctl daemon-reload
    systemctl enable --now equip-base-backup.timer
else
    echo "注意：这台机器没有用 systemd，基础备份的定时没有启用，请自己每天以 postgres 账号跑一次 /usr/local/lib/equip-postgres/base-backup.sh" >&2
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
# 本机专属文件里写了、却被别处盖掉的项：逐个点名，不让人以为改过就生效了
SHADOWED=$(su postgres -c "psql -At -p $PORT -d equip -f -" <<'EOF'
SELECT string_agg(DISTINCT f.name, '、') FROM pg_file_settings f JOIN pg_settings s ON lower(s.name) = lower(f.name)
WHERE f.sourcefile LIKE '%/conf.d/equip-local.conf' AND s.sourcefile IS DISTINCT FROM f.sourcefile
EOF
)
[ -z "$SHADOWED" ] || die "equip-local.conf 里这些设置没有生效，被别的配置盖掉了：$SHADOWED。查一下 conf.d 里排在它后面的文件和 postgresql.auto.conf（ALTER SYSTEM 改的）"
cat <<EOF

完成。主系统各进程的连接串（口令用上面的环境变量值，写进部署方保管的环境配置，不进仓库）：
  MAIN_PG_URL=postgres://equip_app:<口令>@<库机地址>:$PORT/equip
  MAIN_PG_MONITOR_URL=postgres://equip_monitor:<口令>@<库机地址>:$PORT/equip      （只给 main serve 与巡检）
  MAIN_PG_MIGRATE_URL=postgres://equip_migrator:<口令>@<库机地址>:$PORT/equip     （发版时跑 main pg migrate；main backup-worker 恢复写回与点检数据到期清理也要用）
下一步：在应用机器上装主系统（deploy/app/equip-deploy，见 docs/deploy.md），它会建表；然后在本机做第一份基础备份：
  systemctl start equip-base-backup      （做完看运维页「数据库健康」的「基础备份」应为正常）
EOF
