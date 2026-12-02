#!/usr/bin/env bash
set -euo pipefail
[[ $# == 1 ]] || { echo "Usage: $0 PROJECTS_DIRECTORY" >&2; exit 2; }
mkdir -p -- "$1"
cd -- "$1"
checkout() (
  name=$1
  url=$2
  revision=$3
  if [[ ! -e "$name" ]]; then
    git init -q "$name"
    git -C "$name" fetch --quiet --depth 1 "$url" "$revision"
    git -C "$name" switch --quiet --detach FETCH_HEAD
  fi
  [[ $(git -C "$name" rev-parse HEAD) == "$revision" ]]
  [[ -z $(git -C "$name" status --porcelain) ]]
)
checkout spring https://github.com/spring-guides/gs-spring-boot 38a8f98982d8055279709e1db1278d48be562412 &
spring=$!
checkout hibernate https://github.com/hibernate/hibernate-orm 85a15264de7a435663ca0ee62682ddd76da45103 &
hibernate=$!
checkout commons https://github.com/apache/commons-lang 29ccc7665f3bc5d84155a3092ab2209a053324e6 &
commons=$!
status=0
for job in "$spring" "$hibernate" "$commons"; do
  wait "$job" || status=1
done
exit "$status"
