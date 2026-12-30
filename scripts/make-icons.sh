#!/usr/bin/env bash
# Makes the app icon files from crates/thinwire/assets/icon.svg:
#   crates/thinwire/assets/icon-256.png  window icon (include_bytes! in main.rs)
#   crates/thinwire/assets/AppIcon.icns  macOS bundle icon (stage-os-artifact.sh)
#   crates/thinwire/assets/thinwire.ico  icon of thinwire.exe (build.rs)
#   crates/thinwire/assets/linux/share/icons/hicolor/  icons of the Linux
#     desktop file (linux-desktop-files.sh)
# The output is in git, so CI does not need these tools. Run it in the nix
# shell after a change to the SVG: nix develop --command scripts/make-icons.sh
set -euo pipefail

cd "$(dirname "$0")/.."
assets=crates/thinwire/assets
# The name of the desktop file, and `thinwire_notify::APP_ID`.
app_id=dev.jaysonsantos.thinwire
hicolor="$assets/linux/share/icons/hicolor"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

render() {
  rsvg-convert -w "$1" -h "$1" "$assets/icon.svg" -o "$2"
}

render 1024 "$work/icon-1024.png"
render 256 "$assets/icon-256.png"

# Pillow writes every ICNS size (16 to 1024 px) from the 1024 px image.
python3 -I - "$work/icon-1024.png" "$assets/AppIcon.icns" <<'PY'
import sys
from PIL import Image

Image.open(sys.argv[1]).convert("RGBA").save(sys.argv[2], format="ICNS")
PY

# Each ICO size is its own render, so the small ones stay sharp.
ico_sizes=(16 20 24 32 40 48 64 256)
ico_images=()
for size in "${ico_sizes[@]}"; do
  render "$size" "$work/ico-${size}.png"
  ico_images+=("$work/ico-${size}.png")
done
python3 -I - "$assets/thinwire.ico" "${ico_images[@]}" <<'PY'
import sys
from PIL import Image

images = [Image.open(path).convert("RGBA") for path in sys.argv[2:]]
images[-1].save(
    sys.argv[1],
    format="ICO",
    sizes=[image.size for image in images],
    append_images=images[:-1],
)
PY

rm -rf "$hicolor"
pngs=("$assets/icon-256.png")
for size in 16 22 24 32 48 64 128 256 512; do
  mkdir -p "$hicolor/${size}x${size}/apps"
  png="$hicolor/${size}x${size}/apps/${app_id}.png"
  render "$size" "$png"
  pngs+=("$png")
done
mkdir -p "$hicolor/scalable/apps"
cp "$assets/icon.svg" "$hicolor/scalable/apps/${app_id}.svg"

oxipng --quiet --opt max --strip safe "${pngs[@]}"
echo "Wrote the icon files in $assets"
