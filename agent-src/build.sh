#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
AGENT_SRC="$ROOT_DIR/agent-src"
BUILD_DIR="$AGENT_SRC/build"
CLASSES_DIR="$BUILD_DIR/classes"
TEST_CLASSES_DIR="$BUILD_DIR/test-classes"
OUT_JAR="$ROOT_DIR/agent/openidea-spring-agent.jar"

rm -rf "$BUILD_DIR"
mkdir -p "$CLASSES_DIR" "$TEST_CLASSES_DIR" "$ROOT_DIR/agent"

PROBE_DIR="$BUILD_DIR/probe"
mkdir -p "$PROBE_DIR"
cat > "$PROBE_DIR/ReleaseProbe.java" <<'EOF'
final class ReleaseProbe {
}
EOF

JAVAC_OPTIONS=()
if javac --release 8 -Xlint:-options -encoding UTF-8 -d "$PROBE_DIR" "$PROBE_DIR/ReleaseProbe.java" >/dev/null 2>&1; then
  JAVAC_OPTIONS=(--release 8 -Xlint:-options)
elif javac -source 1.8 -target 1.8 -Xlint:-options -encoding UTF-8 -d "$PROBE_DIR" "$PROBE_DIR/ReleaseProbe.java" >/dev/null 2>&1; then
  # JDK 8 has no --release flag.
  JAVAC_OPTIONS=(-source 1.8 -target 1.8 -Xlint:-options)
else
  echo "javac supports neither --release 8 nor -source 1.8 -target 1.8; cannot build Java 8 bytecode" >&2
  exit 1
fi

# Compile agent classes as Java 8 bytecode; compilation errors must remain visible.
JAVA_FILES=()
while IFS= read -r -d '' file; do
  JAVA_FILES+=("$file")
done < <(find "$AGENT_SRC/src" -name "*.java" -print0)
javac "${JAVAC_OPTIONS[@]}" -encoding UTF-8 -d "$CLASSES_DIR" "${JAVA_FILES[@]}"

cat > "$BUILD_DIR/MANIFEST.MF" <<'EOF'
Manifest-Version: 1.0
Premain-Class: io.openidea.spring.agent.SpringProbeAgent
Can-Redefine-Classes: false
Can-Retransform-Classes: false
Implementation-Title: OpenIDEA Spring Runtime Probe Agent
Implementation-Version: 0.1.4
EOF

jar cfm "$OUT_JAR" "$BUILD_DIR/MANIFEST.MF" -C "$CLASSES_DIR" .

# Compile and run self-tests
TEST_FILES=()
while IFS= read -r -d '' file; do
  TEST_FILES+=("$file")
done < <(find "$AGENT_SRC/test" -name "*.java" -print0)
javac "${JAVAC_OPTIONS[@]}" -encoding UTF-8 -cp "$CLASSES_DIR" -d "$TEST_CLASSES_DIR" "${TEST_FILES[@]}"
java -cp "$CLASSES_DIR:$TEST_CLASSES_DIR" io.openidea.spring.agent.AgentSelfTest

echo "Built $OUT_JAR (${JAVAC_OPTIONS[*]})"
