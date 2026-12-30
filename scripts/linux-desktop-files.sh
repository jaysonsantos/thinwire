#!/usr/bin/env bash
# The desktop file and the hicolor icons of the Linux archive (#485). A
# desktop finds the name and the icon of a thinwire window through them.
#
#   linux-desktop-files.sh stage <dist>              copy share/ into <dist>
#   linux-desktop-files.sh validate-archive <tar.gz> check that the archive has them
#
# scripts/stage-os-artifact.sh calls both. The archive installs nothing: the
# user or a package copies share/ to ~/.local/share or /usr/share.
set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
source_share="$(dirname "$script_dir")/crates/thinwire/assets/linux/share"
# The app id of the windows (`thinwire_notify::APP_ID`).
app_id=dev.jaysonsantos.thinwire

files=(
  "share/applications/${app_id}.desktop"
  "share/icons/hicolor/scalable/apps/${app_id}.svg"
)
for size in 16 22 24 32 48 64 128 256 512; do
  files+=("share/icons/hicolor/${size}x${size}/apps/${app_id}.png")
done

usage() {
  echo "usage: linux-desktop-files.sh stage <dist> | validate-archive <tar.gz>" >&2
  exit 2
}
[[ $# -eq 2 ]] || usage

case "$1" in
  stage)
    for file in "${files[@]}"; do
      from="${source_share}/${file#share/}"
      if [[ ! -s "$from" ]]; then
        echo "::error::Missing ${from}. Run scripts/make-icons.sh for an icon."
        exit 1
      fi
      install -Dm644 "$from" "$2/${file}"
    done
    ;;
  validate-archive)
    names="$(tar -tzf "$2")"
    for file in "${files[@]}"; do
      if ! grep -qxF -e "./${file}" -e "$file" <<<"$names"; then
        echo "::error::$2 is missing ${file}."
        exit 1
      fi
    done
    echo "archive ok: desktop file and icons of ${app_id}"
    ;;
  *) usage ;;
esac
