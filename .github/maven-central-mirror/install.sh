#!/usr/bin/env bash
# ~keep Point Maven and Gradle at the mirror for the rest of the job.
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
install -D -m 644 "$here/settings.xml" "$HOME/.m2/settings.xml"
install -D -m 644 "$here/init.gradle" "$HOME/.gradle/init.d/maven-central-mirror.gradle"
