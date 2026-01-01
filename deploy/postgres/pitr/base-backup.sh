#!/bin/sh
# 数据库基础备份（工单 #44）：pg_basebackup 出一份完整的数据目录副本，配合 WAL 归档可恢复到其后任一时刻。
# 在数据库服务器本机以系统账号 postgres 定时执行（如每天一次，错开备份页的逻辑备份时刻）：经本机套接字做复制连接
# （pg_hba 由 setup-host.sh 只放 `local replication postgres peer`），不开网络复制、不另设口令；应用、迁移、监控账号都不用。
# compose：docker compose exec -u postgres postgres /etc/equip-postgres/pitr/base-backup.sh
# 环境变量：BASE_BACKUP_DIR（默认 /var/lib/equip-pg-base）、WAL_ARCHIVE_DIR（默认 /var/lib/equip-wal-archive）、KEEP_DAYS（默认 14，
# 与备份页「已导入摆渡包保留天数」上限一致：按时间点恢复之后要靠摆渡包重放补回外网数据，包留几天、能回退几天就是几天）。
# 生成后用 pg_verifybackup 按备份清单逐文件核对校验和，不过就删掉这份、返回非 0。最后清掉过期的基础备份与用不上的 WAL。
set -eu
base_dir="${BASE_BACKUP_DIR:-/var/lib/equip-pg-base}"
wal_dir="${WAL_ARCHIVE_DIR:-/var/lib/equip-wal-archive}"
keep_days="${KEEP_DAYS:-14}"
bin="${PG_BIN:-}"
[ -n "$bin" ] && bin="$bin/"
stamp=$(date +%Y%m%d-%H%M%S)
target="$base_dir/$stamp"
mkdir -p "$base_dir"
"${bin}pg_basebackup" -D "$target.partial" -Fp -X stream -c fast --manifest-checksums=SHA256 -l "equip-$stamp"
if ! "${bin}pg_verifybackup" -n "$target.partial"; then
  rm -rf "$target.partial"
  echo "基础备份 $stamp 校验不通过，已删除" >&2
  exit 1
fi
mv "$target.partial" "$target"
echo "基础备份完成：$target"
# 保留期外的基础备份删掉，但最新一份永远留着
newest=$(ls -1d "$base_dir"/2* 2>/dev/null | sort | tail -n 1)
find "$base_dir" -mindepth 1 -maxdepth 1 -type d -name '2*' -mtime +"$keep_days" | while read -r old; do
  [ "$old" = "$newest" ] || rm -rf "$old"
done
# 比最早一份基础备份还早的 WAL 已用不上：按它的起点清理
oldest=$(ls -1d "$base_dir"/2* 2>/dev/null | sort | head -n 1)
if [ -n "$oldest" ] && [ -f "$oldest/backup_label" ]; then
  start_wal=$(sed -n 's/^START WAL LOCATION: .* (file \([0-9A-F]*\))$/\1/p' "$oldest/backup_label")
  if [ -n "$start_wal" ]; then "${bin}pg_archivecleanup" "$wal_dir" "$start_wal"; fi
fi
