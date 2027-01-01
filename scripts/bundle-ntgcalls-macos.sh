#!/usr/bin/env bash
# Copy the ntgcalls library into Thinwire.app (ADR 0020).
#
# Usage: scripts/bundle-ntgcalls-macos.sh <Thinwire.app>
#
# The Telegram call helper links the shared library on macOS, because no
# linker reads the static one. The library goes to Contents/Frameworks, and
# the helper finds it only there after this script. The caller signs every
# Mach-O file after this script.
#
# Environment:
#   NTGCALLS_LIB_DIR  the folder of the library, from
#                     scripts/install-ntgcalls.sh
set -euo pipefail

app="${1:?usage: bundle-ntgcalls-macos.sh <Thinwire.app>}"
helper="$app/Contents/MacOS/thinwire-telegram-calls-helper"
library=libntgcalls.dylib
rpath="@executable_path/../Frameworks"

if ! otool -L "$helper" | grep -qF "@rpath/${library}"; then
  echo "::error::The Telegram call helper does not link @rpath/${library}."
  exit 1
fi
source="${NTGCALLS_LIB_DIR:?run scripts/install-ntgcalls.sh first}/${library}"
if [[ ! -f "$source" ]]; then
  echo "::error::Missing the ntgcalls library at ${source}."
  exit 1
fi
mkdir -p "$app/Contents/Frameworks"
cp "$source" "$app/Contents/Frameworks/${library}"
chmod 644 "$app/Contents/Frameworks/${library}"

rpaths_of() {
  otool -l "$1" | awk '$1 == "cmd" { found = ($2 == "LC_RPATH") } found && $1 == "path" { print $2 }'
}

# The helper finds the library in the bundle only. Remove a build path.
while IFS= read -r entry; do
  if [[ "$entry" != "$rpath" ]]; then
    install_name_tool -delete_rpath "$entry" "$helper"
  fi
done < <(rpaths_of "$helper")
if [[ "$(rpaths_of "$helper")" != "$rpath" ]]; then
  echo "::error::The Telegram call helper must have the one rpath ${rpath}. Got: $(rpaths_of "$helper")"
  exit 1
fi

echo "ntgcalls: bundled ${library} for the Telegram call helper."
