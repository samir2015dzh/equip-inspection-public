#!/bin/bash
# 退版演练：新版改过表结构时，连数据一起退回上一版（工单 #85；docs/deploy.md 第 5 节）。用 root 运行，只用于演练机，不在正式机器上跑。
#
#   scripts/ci-rollback-with-data-drill.sh <现行版程序> <表结构高一版的程序>
#
# 前提：两端都已按 docs/deploy.md 装好、设置填好、各发过一版且没有更新的表结构（CI 的 baremetal-postgres 作业在前一步做完这些）。
# 主系统与采集端各走一遍：写虚构数据 → 发表结构更高的新版 → 新版上再写一笔 → 不带 --with-data 应拒绝、什么都不动
# → 带 --with-data 退回 → 数据与表结构都回到升级前、服务正常。主系统另验「建表已提交、发版中断后重跑」仍认得真正的升级前备份。
# 数据全是仓库自带的虚构样例与 drill 开头的假账号、假记录。
set -euo pipefail
[ $# = 2 ] || { echo "用法：$0 <现行版程序> <表结构高一版的程序>" >&2; exit 2; }
[ "$(id -u)" = 0 ] || { echo "要用 root 运行" >&2; exit 1; }
old=$(realpath "$1"); new=$(realpath "$2")
here=$(cd "$(dirname "$0")/.." && pwd)
APP_USER=equip
OLD_VERSION=drill-old
NEW_VERSION=drill-new
MAIN_UNITS="equip-main-web equip-main-worker equip-main-backup"
COLLECTOR_UNITS="equip-collector-web equip-collector-worker"
cd /
work=$(mktemp -d); chmod 755 "$work"
trap 'rm -rf "$work"' EXIT

step() { echo; echo "##### $*"; }
fail() { echo "演练不通过：$*" >&2; exit 1; }
same() { [ "$2" = "$3" ] || fail "$1：应为「$2」，实际「$3」"; }
version_of() { basename "$(readlink "/opt/equip-inspection/$1/current")"; }
record_of() { sed -n "s/^$2=//p" "/opt/equip-inspection/$1/current/release.env"; }
all_running() { for unit in $1; do systemctl is-active --quiet "$unit" || fail "$unit 没在跑"; done; }
healthy() { "$old" healthcheck "$1" || fail "$1 没有应答"; }

# 应被拒绝的命令：退出码要非 0，说明里要有给定的字样
refused() {
    local expected="$1"; shift
    if "$@" > "$work/out" 2>&1; then cat "$work/out"; fail "本应拒绝：$*"; fi
    cat "$work/out"
    grep -q -- "$expected" "$work/out" || fail "拒绝时没有说明「$expected」"
}

old_main=$("$old" schema-version main); new_main=$("$new" schema-version main)
old_collector=$("$old" schema-version collector); new_collector=$("$new" schema-version collector)
[ "$new_main" -gt "$old_main" ] && [ "$new_collector" -gt "$old_collector" ] || fail "新版程序的表结构版本没有更高"

# ------------------------------------------------------------------ 主系统
main_run() { equip-deploy run main "$@"; }
main_sql() { runuser -u postgres -- psql -d equip -v ON_ERROR_STOP=1 -Atc "$1"; }
main_schema() { main_sql "SELECT MAX(version) FROM schema_migrations"; }
main_extra_column() { main_sql "SELECT COUNT(*) FROM information_schema.columns WHERE table_name='devices' AND column_name='rollback_drill'"; }
# 业务数据的指纹：设备档案、应检班次、模板与点检项、账号映射，逐表逐行（按编号排）
main_digest() {
    for table in devices device_shift_plans templates template_versions template_items device_template_bindings identity_mappings; do
        [ -z "$(main_sql "SELECT to_regclass('$table')")" ] || echo "$table $(main_sql "SELECT COUNT(*) || ' ' || COALESCE(md5(string_agg(t::text, '|' ORDER BY t::text)), '') FROM $table t")"
    done
}

step "主系统：现行版上写虚构数据"
equip-deploy release main "$old" "$OLD_VERSION"
cp -r "$here/sample" "$work/sample"; chmod -R a+rX "$work/sample"
main_run main seed "$work/sample"
main_run main identity set drill_before --role 管理员
before=$(main_digest); echo "$before"
grep -q '^devices [1-9]' <<< "$before" || fail "样例设备没有导进去"

step "主系统：发表结构更高的新版，建表提交后中断一次，再重跑"
# 包一层：第一次建表做完以后报失败（模拟授权没做成、断电），之后与真程序一样
install -d -o "$APP_USER" -m 755 "$work/once"
install -d -m 755 /opt/equip-rollback-drill && install -m 755 "$new" /opt/equip-rollback-drill/equip-inspection
cat > "$work/interrupted" <<WRAP
#!/bin/sh
if [ "\$*" = "main pg migrate" ] && [ ! -e "$work/once/done" ]; then
    /opt/equip-rollback-drill/equip-inspection "\$@" && touch "$work/once/done"
    echo "演练：建表提交以后中断" >&2
    exit 1
fi
exec /opt/equip-rollback-drill/equip-inspection "\$@"
WRAP
chmod 755 "$work/interrupted"
refused "重跑 release" equip-deploy release main "$work/interrupted" "$NEW_VERSION"
first_backup=$(sed -n 's/^升级前备份：//p' "$work/out")
[ -n "$first_backup" ] || fail "没有打出升级前备份的编号"
same "中断后的表结构" "$new_main" "$(main_schema)"
equip-deploy release main "$work/interrupted" "$NEW_VERSION"
same "重跑后记下的升级前备份" "$first_backup" "$(record_of main BACKUP_BEFORE)"
same "现行版" "$NEW_VERSION" "$(version_of main)"
same "新版的表结构" "$new_main 1" "$(main_schema) $(main_extra_column)"

step "主系统：新版上再写一笔"
main_run main identity set drill_after --role 管理员
main_run main identity list | grep -q '^drill_after' || fail "新版上写的账号没存上"

step "主系统：不带 --with-data 应拒绝，什么都不动"
refused "--with-data" equip-deploy rollback main
same "现行版" "$NEW_VERSION" "$(version_of main)"
same "表结构" "$new_main" "$(main_schema)"
all_running "$MAIN_UNITS"

step "主系统：连数据一起退回"
equip-deploy rollback main --with-data
same "现行版" "$OLD_VERSION" "$(version_of main)"
same "表结构版本与多出来的那一列" "$old_main 0" "$(main_schema) $(main_extra_column)"
same "业务数据" "$before" "$(main_digest)"
main_run main identity list | grep -q '^drill_before' || fail "升级前的账号没了"
if main_run main identity list | grep -q '^drill_after'; then fail "升级以后写的账号还在，数据没有回到升级前"; fi
main_run main pg check
all_running "$MAIN_UNITS"
healthy http://127.0.0.1:5002/healthz

# ------------------------------------------------------------------ 采集端
collector_db=/var/lib/equip-inspection/collector/collector.db
collector_sql() {
    runuser -u "$APP_USER" -- python3 -I -c '
import sqlite3, sys
db = sqlite3.connect(sys.argv[1], timeout=30)
for row in db.execute(sys.argv[2]):
    print("|".join(str(cell) for cell in row))
db.commit()' "$collector_db" "$1"
}
collector_schema() { collector_sql "SELECT MAX(version) FROM schema_migrations"; }
collector_extra_column() { collector_sql "SELECT COUNT(*) FROM pragma_table_info('records') WHERE name='rollback_drill'"; }
# 一条假记录；第二个参数是封包送走的时刻，没给 = 还没送走
collector_record() {
    local now; now=$(TZ=Asia/Shanghai date '+%Y-%m-%dT%H:%M:%S.000000+08:00')
    local sent=NULL; [ "$2" = 没送走 ] || sent="'$now'"
    collector_sql "INSERT INTO records(submission_uuid, record_kind, device_id, device_code, biz_date, shift_key, version, signer, received_at, results_json, packaged_at) \
        VALUES ('$1', 'supplement', 1, 'DRILL-01', '${now%%T*}', 'early', 0, '演练', '$now', '[]', $sent)"
}
collector_records() { collector_sql "SELECT submission_uuid FROM records WHERE submission_uuid LIKE 'drill-%' ORDER BY 1" | paste -sd' '; }

step "采集端：现行版上写虚构数据"
equip-deploy release collector "$old" "$OLD_VERSION"
collector_record drill-before 已送走

step "采集端：发表结构更高的新版，再收一条"
equip-deploy release collector "$new" "$NEW_VERSION"
same "新版的表结构" "$new_collector 1" "$(collector_schema) $(collector_extra_column)"
collector_record drill-later 没送走

step "采集端：不带 --with-data 应拒绝，什么都不动"
refused "--with-data" equip-deploy rollback collector
same "现行版" "$NEW_VERSION" "$(version_of collector)"
all_running "$COLLECTOR_UNITS"

step "采集端：还有点检没送走，带 --with-data 也应拒绝，记录都在"
refused "没有封包送走" equip-deploy rollback collector --with-data
same "现行版" "$NEW_VERSION" "$(version_of collector)"
same "记录" "drill-before drill-later" "$(collector_records)"
# 照提示先把服务起回来、等送走（假记录没有打包任务，直接标成已送走）
# shellcheck disable=SC2086
systemctl start $COLLECTOR_UNITS
collector_sql "UPDATE records SET packaged_at=received_at WHERE submission_uuid='drill-later'"

step "采集端：连数据一起退回"
equip-deploy rollback collector --with-data
same "现行版" "$OLD_VERSION" "$(version_of collector)"
same "表结构版本与多出来的那一列" "$old_collector 0" "$(collector_schema) $(collector_extra_column)"
same "记录" "drill-before" "$(collector_records)"
all_running "$COLLECTOR_UNITS"
healthy http://127.0.0.1:5001/healthz

rm -rf /opt/equip-rollback-drill
echo; echo "退版演练通过：主系统表结构第 $new_main 版 → 第 $old_main 版，采集端第 $new_collector 版 → 第 $old_collector 版，数据回到升级前，服务都在跑。"
