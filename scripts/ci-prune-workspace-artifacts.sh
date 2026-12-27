#!/bin/sh
# 存 CI 编译缓存之前，把本工作区各 crate 自己的编译产物从 target 目录里删掉，只留第三方依赖的（工单 #73①）。
# 由 .github/workflows/verify.yml 里要存 cargo 缓存的三个作业在最后一步调用。
#
# 为什么删：cargo 判断本工作区的源码有没有变，看的是文件修改时间。CI 每一轮都是重新检出，源码的修改时间永远比缓存里的产物新，
# 所以缓存里本工作区的产物下一轮一定作废重编，存了也白存；它们却占缓存的六成（测试作业本机实测：本工作区约 1.7 GB、
# 第三方约 1.1 GB，均为未压缩），白白拖慢每一轮的缓存下载，还挤占仓库 10 GB 的缓存总额度。
# 第三方依赖的产物按「包名 + 版本 + 编译参数」判新旧，与检出时间无关，留着下一轮直接用。
#
# 删多了会怎样：只会让下一轮多编一点，不会编出错的东西——cargo 发现某个单元的产物或指纹缺了就重编那一个单元。
# 删少了会怎样：缓存大一些，别的不受影响。
#
# target 目录有两种布局，两种都认（哪种在就删哪种，另一种的路径不存在、什么也不会删）：
#   旧布局（cargo 1.97 等）：所有包的产物混放——.fingerprint/<包名>-<哈希>/、build/<包名>-<哈希>/、deps/<文件名>-<哈希>…
#   新布局（公开仓运行机上的 cargo 1.100 已是这种，见其测试日志里的路径 target/debug/build/ei-main/<哈希>/out/…）：
#     每个包一个目录 build/<包名>/，这个包的全部产物、指纹、构建脚本输出都在里面。
#
# 用法：sh scripts/ci-prune-workspace-artifacts.sh <target 目录>...
# 在仓库根目录运行（要读 crates/ 下的目录名与测试文件名）；给的目录不存在就跳过。只给 CI 用：开发机上跑了下次要全部重编。
set -eu

if [ ! -d crates ]; then
  echo "要在仓库根目录运行（当前目录下没有 crates/）" >&2
  exit 1
fi

# 本工作区的包名：就是 crates/ 下的目录名（ei-core、ei-collector、ei-main、ei-app、ei-smoke）
packages=$(for dir in crates/*/; do basename "$dir"; done)
# 可执行文件名与包名不同的：ei-app 的 equip-inspection（crates/ei-app/Cargo.toml 的 [[bin]]）
binaries="equip-inspection"
# 集成测试程序按测试文件名命名：crates/<包>/tests/<名字>.rs → deps/<名字>-<哈希>
integration_tests=$(for file in crates/*/tests/*.rs; do if [ -e "$file" ]; then basename "$file" .rs; fi; done)
# 旧布局里名字后面跟的哈希：16 位十六进制。通配时写死这 16 位，免得把名字只是以本工作区包名开头的第三方包（假如有 ei-core-xxx）一起删掉。
# 下面用到 $hash 的地方故意不加引号——要的就是让它按通配符展开。
h='[0-9a-f]'
hash="$h$h$h$h$h$h$h$h$h$h$h$h$h$h$h$h"

for target_dir in "$@"; do
  for profile in debug release; do
    dir="$target_dir/$profile"
    [ -d "$dir" ] || continue
    size_before=$(du -sm "$dir" | cut -f1)
    # 增量编译目录（CI 已关增量编译，正常不会有；有也只对本工作区的 crate 有用）
    rm -rf "$dir/incremental"
    for name in $packages $binaries; do
      # 产物文件名里连字符写成下划线：ei-main → ei_main、equip-inspection → equip_inspection
      file_name=$(printf '%s' "$name" | tr '-' '_')
      # 新布局：整个包目录 build/<包名>/（目录名与包名完全相同才删，名字只是以它开头的第三方包不受影响）
      rm -rf "$dir/build/$name"
      # 以下是旧布局。指纹目录与构建脚本目录按包名命名（<包名>-<哈希>）。指纹删掉后，这个包的所有编译单元下一轮都重编
      # shellcheck disable=SC2086
      rm -rf "$dir/.fingerprint/$name-"$hash "$dir/build/$name-"$hash
      # deps/ 里的库、可执行文件、测试程序与依赖清单（哈希后面还有各种扩展名）
      # shellcheck disable=SC2086
      rm -f "$dir/deps/$file_name-"$hash* "$dir/deps/lib$file_name-"$hash*
      # 顶层的那一份（与 deps/ 里的是同一个文件的硬链接）及其依赖清单
      rm -f "$dir/$name" "$dir/$name.d" "$dir/lib$file_name."*
    done
    for name in $integration_tests; do
      file_name=$(printf '%s' "$name" | tr '-' '_')
      # 旧布局才需要这一段（新布局里集成测试程序在所属包的目录里，上面已经整个删了）：测试程序本身，以及静态检查（clippy）给它留下的元数据 lib<名字>-<哈希>.rmeta
      # shellcheck disable=SC2086
      rm -f "$dir/deps/$file_name-"$hash* "$dir/deps/lib$file_name-"$hash*
    done
    size_after=$(du -sm "$dir" | cut -f1)
    echo "$dir：${size_before} MB → ${size_after} MB（已删本工作区自己的产物）"
  done
done
