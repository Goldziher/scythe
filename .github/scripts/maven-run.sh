# shellcheck shell=bash
# ~keep Run with `bash maven-run.sh` from a Maven project directory. Compile and run a Maven integration project, retrying only when Maven fails to
# ~keep download a plugin or dependency (Maven Central hiccups surface as "No plugin found
# ~keep for prefix 'exec'" although the pom declares the plugin). A failure of the project
# ~keep itself is reported at once, never retried. Only lines Maven prints as errors count,
# ~keep so output of the program under test never triggers a retry.
set -uo pipefail

attempts="${MAVEN_RUN_ATTEMPTS:-4}"
delay="${MAVEN_RUN_DELAY_SECONDS:-15}"
transient='^\[ERROR\].*(No plugin found for prefix|Could not transfer artifact|Could not resolve dependencies|Could not resolve plugin|or one of its dependencies could not be resolved|Connection reset|Read timed out)'
log="$(mktemp)"
trap 'rm -f "$log"' EXIT

for attempt in $(seq 1 "$attempts"); do
  mvn -q -B compile exec:java 2>&1 | tee "$log"
  rc=${PIPESTATUS[0]}
  [ "$rc" -eq 0 ] && exit 0
  if ! grep -Eq "$transient" "$log"; then
    exit "$rc"
  fi
  if [ "$attempt" -lt "$attempts" ]; then
    echo "::warning::Maven could not download a plugin or dependency (attempt $attempt of $attempts); retrying in ${delay}s"
    sleep "$delay"
  fi
done

echo "::error::Maven could not download its plugins or dependencies after $attempts attempts"
exit 1
