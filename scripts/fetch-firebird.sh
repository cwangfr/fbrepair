#!/usr/bin/env bash
# 下载官方 Firebird 2.5.8 嵌入式版本,解压到 vendor/fb258/(不入库)。
#
# vendor/SHA256SUMS 不存在时生成它(只发生在首次,结果入库);存在时只校验。
# 校验通过后才替换 vendor/fb258/,失败不会留下半套文件。
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
if [ "${1:-}" != --in-container ]; then
  exec "$root/scripts/dev.sh" run bash scripts/fetch-firebird.sh --in-container
fi

name=Firebird-2.5.8.27089-0_Win32_embed.zip
url=https://github.com/FirebirdSQL/firebird/releases/download/R2_5_8/$name
zip_sha256=7e4ee05904b0bce0cffba40ce62889672dfb7053123bcc9ab531f63f0a1a3261

vendor=$root/vendor
mkdir -p "$vendor"
tmp=$(mktemp -d "$vendor/fetch.XXXXXX")
trap 'rm -rf "$tmp"' EXIT

zip_ok() { echo "$zip_sha256  $1" | sha256sum --check --status 2>/dev/null; }

zip=$vendor/$name
if ! zip_ok "$zip"; then
  curl -fL --retry 3 -o "$tmp/$name" "$url"
  zip_ok "$tmp/$name" || { echo "下载的 $name 哈希不对" >&2; exit 1; }
  mv "$tmp/$name" "$zip"
fi

mkdir "$tmp/fb258"
unzip -q "$zip" -d "$tmp/fb258" -x 'doc/*' Readme.txt aliases.conf firebird.conf

if [ ! -f "$vendor/SHA256SUMS" ]; then
  (cd "$tmp" && find fb258 -type f | LC_ALL=C sort | xargs -d '\n' sha256sum) > "$tmp/SHA256SUMS"
  mv "$tmp/SHA256SUMS" "$vendor/SHA256SUMS"
  echo "已生成 vendor/SHA256SUMS,请入库"
fi

(cd "$tmp" && sha256sum --check --strict --quiet "$vendor/SHA256SUMS")
rm -rf "$vendor/fb258"
mv "$tmp/fb258" "$vendor/fb258"
echo "vendor/fb258 校验通过"
