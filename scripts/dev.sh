#!/usr/bin/env bash
# 所有构建和测试都在 fbrepair-dev 容器内进行,宿主机只需要 Docker。
#
#   scripts/dev.sh test             原生 Linux 测试(纯逻辑)
#   scripts/dev.sh test-win [过滤]   i686 Windows 测试,用 Wine 运行
#   scripts/dev.sh build            release 版 exe(不含 test-hooks)
#   scripts/dev.sh run 命令...       在容器内执行任意命令
#
# test-win 的过滤:
#   - 存在 tests/<过滤>.rs 时,只运行这一个集成测试文件(如 engine_load);
#   - 否则作为测试名子串,在全部测试中匹配(如 gate_、db_key_)。
# 过滤之后的参数原样传给测试程序(如 --ignored、--nocapture)。
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
image=fbrepair-dev
win=i686-pc-windows-gnu
cmd=${1:-}
[ $# -gt 0 ] && shift

case $cmd in
  test)
    run=(cargo test --locked --features test-hooks "$@")
    ;;
  test-win)
    run=(cargo test --locked --features test-hooks --target "$win")
    if [ $# -gt 0 ]; then
      filter=$1
      shift
      if [ -f "$root/tests/$filter.rs" ]; then
        run+=(--test "$filter" -- "$@")
      else
        run+=(-- "$filter" "$@")
      fi
    fi
    ;;
  build)
    run=(cargo build --locked --release --target "$win" "$@")
    ;;
  run)
    run=("$@")
    ;;
  *)
    echo "用法: $0 {test|test-win [过滤]|build|run 命令...}" >&2
    exit 2
    ;;
esac

docker build -q -t "$image" "$root/docker" >/dev/null

# 缓存放在 .cache/ 和 target/ 下,由当前用户创建,容器内以同一用户写入。
mkdir -p "$root/.cache/cargo" "$root/.cache/home"
exec docker run --rm --init \
  --user "$(id -u):$(id -g)" \
  -v "$root:/work" -w /work \
  -e USER=dev \
  -e HOME=/work/.cache/home \
  -e CARGO_HOME=/work/.cache/cargo \
  -e WINEPREFIX=/work/.cache/wine \
  -e WINEDEBUG=-all \
  -e 'WINEDLLOVERRIDES=mscoree,mshtml=' \
  "$image" "${run[@]}"
