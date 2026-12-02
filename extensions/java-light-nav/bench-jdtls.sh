#!/usr/bin/env bash
set -euo pipefail
[[ $# == 1 ]] || { echo "Usage: $0 STATE_DIRECTORY" >&2; exit 2; }
: "${JAVA_HOME:?Set JAVA_HOME to JDK 25}"
: "${JDTLS_HOME:?Set JDTLS_HOME to the unpacked JDT LS 1.63.0 distribution}"
mkdir -p -- "$1"
state=$(cd -- "$1" && pwd)
mkdir -p "$state/config"
cp -an "$JDTLS_HOME/config_linux/." "$state/config/"
launchers=("$JDTLS_HOME"/plugins/org.eclipse.equinox.launcher_*.jar)
[[ ${#launchers[@]} == 1 && -f "${launchers[0]}" ]]
exec "$JAVA_HOME/bin/java" \
  -Declipse.application=org.eclipse.jdt.ls.core.id1 \
  -Dosgi.bundles.defaultStartLevel=4 \
  -Declipse.product=org.eclipse.jdt.ls.core.product \
  -Dlog.protocol=false -Dlog.level=INFO \
  -Xms32m -Xmx768m -XX:+UseSerialGC \
  --add-modules=ALL-SYSTEM \
  --add-opens java.base/java.util=ALL-UNNAMED \
  --add-opens java.base/java.lang=ALL-UNNAMED \
  -jar "${launchers[0]}" -configuration "$state/config" -data "$state/data"
