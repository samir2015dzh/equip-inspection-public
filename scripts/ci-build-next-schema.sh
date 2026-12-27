#!/bin/sh
# 造一份「表结构高一版」的主程序，给退版演练用（工单 #85）。只在演练里用，不发布。
#
#   scripts/ci-build-next-schema.sh <输出文件>
#
# 做法：把当前源码拷到临时目录，在主系统与采集端的迁移清单末尾各追加一条「给一张现有的表加一列」，再编一份调试版。
# 正式代码里不留假版本；以后真的加了第 2、3 版表结构，这里照样在最后面追加，不用跟着改。
# 编译产物目录与平时共用（第三方依赖不重编）；同名的 target/debug/equip-inspection 编完换回原来那份。
set -eu
[ $# = 1 ] || { echo "用法：$0 <输出文件>" >&2; exit 2; }
out=$(realpath -m "$1")
root=$(cd "$(dirname "$0")/.." && pwd)
target="${CARGO_TARGET_DIR:-$root/target}"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
(cd "$root" && tar -cf - --exclude=./target --exclude=./.git .) | tar -xf - -C "$work"
python3 - "$work" <<'PY'
import re, sys
from pathlib import Path

root = Path(sys.argv[1])
NAME = "退版演练用的假版本"


def change(path, pattern, replacement):
    file = root / path
    text, count = re.subn(pattern, replacement, file.read_text(encoding="utf-8"), count=1, flags=re.S)
    assert count == 1, f"{path}：迁移清单的写法变了，演练脚本要跟着改"
    file.write_text(text, encoding="utf-8")


# 主系统：原清单改名，外面包一层，在末尾追加一版
change(
    "crates/ei-main/src/pg/migrate.rs",
    r"pub fn main_migrations\(\) -> Vec<PgMigration> \{",
    "pub fn main_migrations() -> Vec<PgMigration> {\n"
    "    let mut list = released_migrations();\n"
    "    let version = list.last().map_or(0, |m| m.version) + 1;\n"
    f'    list.push(PgMigration {{ version, name: "{NAME}", sql: "ALTER TABLE devices ADD COLUMN rollback_drill TEXT NOT NULL DEFAULT \'\'" }});\n'
    "    list\n}\n\nfn released_migrations() -> Vec<PgMigration> {",
)
# 采集端：常量清单，在末尾追加一项
store = (root / "crates/ei-collector/src/store.rs").read_text(encoding="utf-8")
block = re.search(r"pub const MIGRATIONS: &\[Migration\] = &\[(.*?)\];", store, re.S)
assert block, "采集端迁移清单的写法变了，演练脚本要跟着改"
version = max(int(v) for v in re.findall(r"version: (\d+)", block.group(1))) + 1
change(
    "crates/ei-collector/src/store.rs",
    r"(pub const MIGRATIONS: &\[Migration\] = &\[.*?),?\s*\];",
    rf'''\1, Migration {{ version: {version}, name: "{NAME}", sql: "ALTER TABLE records ADD COLUMN rollback_drill TEXT NOT NULL DEFAULT ''" }}];''',
)
PY
built="$target/debug/equip-inspection"
[ ! -f "$built" ] || cp -p "$built" "$work/original"
(cd "$work" && CARGO_TARGET_DIR="$target" cargo build --locked -p ei-app)
install -m 755 "$built" "$out"
[ ! -f "$work/original" ] || cp -p "$work/original" "$built"
