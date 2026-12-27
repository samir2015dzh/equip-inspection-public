#!/bin/sh
# 把数据库恢复到某一时刻（工单 #44，运维层按时间点恢复）。在数据库服务器上、数据库停着时执行：
#   restore-to-time.sh <基础备份目录> <新数据目录> '<目标时刻，如 2026-12-13 10:42:00+08>'
# 做法：把基础备份复制成新数据目录，写 recovery.signal 与恢复参数（从 WAL 归档取日志、停在目标时刻、到点后转正常运行），
# 由运维把数据库指向新数据目录启动。原数据目录不动，恢复不满意可以换回去。
# 之后（主系统侧）：照片等文件不随库回退，目标时刻之后新增的照片成为库里没有引用的多余文件，不影响使用；
# 目标时刻之后经摆渡入账的数据，主系统起来后在备份页「重放归档包」填目标时刻补回，
# 或执行 equip-inspection main backup replay --since '<目标时刻，厂区时间 YYYY-MM-DD HH:MM>' --yes（归档保留期内的包都可重放）。
set -eu
base="$1"
target="$2"
until="$3"
wal_dir="${WAL_ARCHIVE_DIR:-/var/lib/equip-wal-archive}"
[ -f "$base/backup_label" ] || { echo "$base 不是基础备份目录（缺 backup_label）" >&2; exit 1; }
[ ! -e "$target" ] || { echo "$target 已存在，为免覆盖请给一个新目录" >&2; exit 1; }
cp -a "$base" "$target"
rm -f "$target/backup_manifest"
chmod 700 "$target"
cat >> "$target/postgresql.auto.conf" <<CONF
# 按时间点恢复（restore-to-time.sh 写入，恢复完成后可删）
restore_command = 'cp "$wal_dir/%f" "%p"'
recovery_target_time = '$until'
recovery_target_action = 'promote'
CONF
touch "$target/recovery.signal"
echo "已准备好 $target：用它作数据目录启动数据库，日志里出现 \"recovery stopping before\" 与 \"database system is ready\" 即恢复完成"
