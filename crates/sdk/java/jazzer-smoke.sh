#!/usr/bin/env bash
# §14: run every Jazzer target under the real engine — the D-19 nightly
# "long fuzz" arm (CI sets AIKOQL_JAZZER_SECONDS for a bigger budget; the
# default is a short smoke). The jazzer-maven-plugin is not published to
# Maven Central, so the standalone driver is the supported path: the
# jazzer + jazzer-api jars arrive via dependency:get, and the driver's
# --target_class discovers the fuzzerTestOneInput(byte[]) targets.
set -euo pipefail
cd "$(dirname "$0")"

# Maven Central rate-limits shared runner IPs (HTTP 429): retry only a download failure.
MVNR="$PWD/../../../scripts/mvn-retry.sh"
bash "$MVNR" -q test-compile
# full plugin coordinates: a prefix (`dependency:`) needs the plugin-groups metadata fetch,
# which shared runners' rate limits can refuse; the explicit form never resolves a prefix
bash "$MVNR" -q org.apache.maven.plugins:maven-dependency-plugin:3.8.1:get -Dartifact=com.code-intelligence:jazzer:0.24.0
bash "$MVNR" -q org.apache.maven.plugins:maven-dependency-plugin:3.8.1:get -Dartifact=com.code-intelligence:jazzer-api:0.24.0

if [[ "$(uname -s)" == MINGW* || "$(uname -s)" == MSYS* ]]; then
    SEP=';'
    # Windows java cannot read git-bash's POSIX /c/... paths (mixed mode),
    # and MSYS must not rewrite the ;-joined -cp argument at all.
    export MSYS2_ARG_CONV_EXCL='*'
    JAZZER_JAR="$(cygpath -m "$HOME/.m2/repository/com/code-intelligence/jazzer/0.24.0/jazzer-0.24.0.jar")"
    API_JAR="$(cygpath -m "$HOME/.m2/repository/com/code-intelligence/jazzer-api/0.24.0/jazzer-api-0.24.0.jar")"
else
    SEP=':'
    JAZZER_JAR="$HOME/.m2/repository/com/code-intelligence/jazzer/0.24.0/jazzer-0.24.0.jar"
    API_JAR="$HOME/.m2/repository/com/code-intelligence/jazzer-api/0.24.0/jazzer-api-0.24.0.jar"
fi
CP="target/test-classes${SEP}target/classes${SEP}${JAZZER_JAR}${SEP}${API_JAR}"

SECONDS_PER="${AIKOQL_JAZZER_SECONDS:-5}"
for target in FuzzParseRPCResponse FuzzParseMcpError FuzzDecodeToolEnvelope \
        FuzzDecodeStreamNotify FuzzVersionParser FuzzRequestIDCorrelation \
        FuzzErrorMapping; do
    java -cp "$CP" com.code_intelligence.jazzer.Jazzer \
        --target_class="com.aikoql.client.$target" -max_total_time="$SECONDS_PER"
done
