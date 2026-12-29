#!/usr/bin/env bash
# 所有构建和测试都在 fbrepair-dev 容器内进行,宿主机只需要 Docker。
#
#   scripts/dev.sh test [参数...]             原生 Linux 测试(纯逻辑)
#   scripts/dev.sh test-win [过滤 [参数...]]  i686 Windows 测试,用 Wine 运行
#   scripts/dev.sh build [参数...]            release 版 exe(不含 test-hooks)
#   scripts/dev.sh run 命令...                在容器内执行任意命令
#
# test 的参数原样接在 cargo test 之后:可以是 cargo 的选项、测试名子串,-- 之后的传给测试程序。
# build 的参数原样接在 cargo build --release 之后(如 --bin fbrepair-cli)。构建前先删除以前的 exe,
# 所以构建失败时没有 exe,只构建其中一个时也只有这一个。
#
# test-win 的过滤:
#   - 存在 tests/<过滤>.rs 时,只运行这一个集成测试文件(如 engine_load、gate_dbkey);
#   - 否则作为测试名子串,在全部测试中匹配(如 db_key_)。
# 过滤之后的参数原样传给测试程序(如 --ignored、--nocapture)。
# 一个测试也没有实际运行时算失败(被忽略的不算运行),以免写错过滤却当成通过;测试程序中途崩溃也算失败。
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
# 标签取自 Dockerfile 的内容:没有改动就直接用现有镜像,不联网。
image=fbrepair-dev:$(sha256sum "$root/docker/Dockerfile" | cut -c1-12)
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
    rm -f "$root/target/$win/release/"*.exe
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

docker image inspect "$image" >/dev/null 2>&1 || docker build -q -t "$image" "$root/docker" >/dev/null

# 缓存放在 .cache/ 和 target/ 下,由当前用户创建,容器内以同一用户写入。
mkdir -p "$root/.cache/cargo" "$root/.cache/home"
docker=(docker run --rm --init \
  --user "$(id -u):$(id -g)" \
  -v "$root:/work" -w /work \
  -e USER=dev \
  -e HOME=/work/.cache/home \
  -e CARGO_HOME=/work/.cache/cargo \
  -e WINEPREFIX=/work/.cache/wine \
  -e WINEDEBUG=-all \
  -e 'WINEDLLOVERRIDES=mscoree,mshtml=' \
  "$image" "${run[@]}")

[ "$cmd" = test-win ] || exec "${docker[@]}"

log=$(mktemp)
trap 'rm -f "$log"' EXIT
"${docker[@]}" | tee "$log"
# 每个测试程序开头输出 "running 9 tests",结尾输出 "test result: ok. 4 passed; 0 failed; 5 ignored; ..."。
# 测试程序在引擎中崩溃时,Wine 仍可能返回 0,只能从缺少结尾看出来。
started=$(grep -Ec '^running [0-9]+ tests?' "$log" || true)
finished=$(grep -c '^test result:' "$log" || true)
if [ "$started" != "$finished" ]; then
  echo "有测试程序中途崩溃:启动了 $started 个,只有 $finished 个运行完" >&2
  exit 1
fi
if ! grep -Eq '^test result: .* [1-9][0-9]* passed;' "$log"; then
  echo "没有运行任何测试,请检查过滤条件" >&2
  exit 1
fi
