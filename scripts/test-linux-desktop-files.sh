#!/usr/bin/env bash
# Check that linux-desktop-files.sh stages every file, and that a missing
# source file or a missing archive entry fails.
set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo="$(dirname "$script_dir")"
root="$(mktemp -d)"
trap 'rm -rf "$root"' EXIT

fail() {
  echo "test-linux-desktop-files: $1" >&2
  exit 1
}
archive() {
  tar -czf "$root/payload.tar.gz" -C "$root/dist" .
}
validate() {
  "$script_dir/linux-desktop-files.sh" validate-archive "$root/payload.tar.gz" >/dev/null
}

# The Linux archive must go through the script.
# shellcheck disable=SC2016 # The text of the call, not its value.
for call in 'stage dist' 'validate-archive "$archive"'; do
  grep -qF "linux-desktop-files.sh\" ${call}" "$script_dir/stage-os-artifact.sh" \
    || fail "stage-os-artifact.sh does not call: ${call}"
done

"$script_dir/linux-desktop-files.sh" stage "$root/dist"
diff -r "$repo/crates/thinwire/assets/linux/share" "$root/dist/share" \
  || fail "the staged files are not the files in git"
archive
validate || fail "a complete archive did not pass"

while IFS= read -r file; do
  mv "$file" "$root/held"
  archive
  if validate; then
    fail "an archive with no ${file#"$root/dist/"} passed"
  fi
  mv "$root/held" "$file"
done < <(find "$root/dist" -type f)

# A copy of the repository with one icon less.
mkdir -p "$root/repo/scripts" "$root/repo/crates/thinwire/assets"
cp "$script_dir/linux-desktop-files.sh" "$root/repo/scripts/"
cp -R "$repo/crates/thinwire/assets/linux" "$root/repo/crates/thinwire/assets/"
rm "$root/repo/crates/thinwire/assets/linux/share/icons/hicolor/48x48/apps/"*.png
if "$root/repo/scripts/linux-desktop-files.sh" stage "$root/dist2" >/dev/null; then
  fail "a missing source icon did not fail"
fi
echo "linux-desktop-files ok"
