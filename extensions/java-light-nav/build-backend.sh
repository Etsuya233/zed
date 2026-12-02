#!/usr/bin/env bash
set -euo pipefail

if [[ $# != 1 || -e "$1" ]]; then
  echo "Usage: JAVA_HOME=/path/to/jdk-25 $0 NEW_DIRECTORY (requires Maven and Git)" >&2
  exit 2
fi
: "${JAVA_HOME:?Set JAVA_HOME to JDK 25}"
export JAVA_HOME JLS_JAVA="$JAVA_HOME/bin/java"
export PATH="$JAVA_HOME/bin:$PATH"
here=$(cd -- "$(dirname -- "$0")" && pwd)
git clone --depth 1 --branch v0.12.0 https://github.com/idelice/jls "$1"
cd -- "$1"
[[ $(git rev-parse HEAD) == 7bdcea61f4331d272029a5aa629517ec08c6259a ]]
git apply --check "$here/backend.patch"
git apply "$here/backend.patch"
mvn -B package -Dmaven.test.skip=true
mkdir -p bin
cat > bin/jls-nav <<'LAUNCHER'
#!/usr/bin/env bash
set -euo pipefail
root=$(cd -- "$(dirname -- "$0")/.." && pwd)
export JLS_NAV_ONLY=1
: "${JLS_JAVA:=${JAVA_HOME:?Set JAVA_HOME to JDK 25}/bin/java}"
export JLS_JAVA
exec "$root/dist/launch_linux.sh" org.javacs.Main "$@"
LAUNCHER
chmod +x bin/jls-nav
printf 'Add %s/bin to the editor PATH\n' "$PWD"
