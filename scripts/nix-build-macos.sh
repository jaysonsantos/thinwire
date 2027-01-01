#!/usr/bin/env bash
# Sign a writable copy outside the Nix sandbox, using the login Keychain.
set -euo pipefail
cd "$(dirname "$0")/.."

if [[ $(uname -s) != Darwin ]]; then
  echo "This command requires macOS." >&2
  exit 1
fi

# Read only the fingerprint. Never execute .env or export its other values.
identity="${MACOS_SIGNING_IDENTITY:-}"
if [[ -z "$identity" && -f .env ]]; then
  identity=$(sed -n 's/^MACOS_SIGNING_IDENTITY=//p' .env)
fi
if [[ ! "$identity" =~ ^[[:xdigit:]]{40}$ ]] ||
  ! /usr/bin/security find-identity -v -p codesigning | awk -v id="$identity" '
    $2 == toupper(id) { found = 1 }
    END { exit !found }
  '; then
  echo "Set MACOS_SIGNING_IDENTITY in .env to a fingerprint from security find-identity -v -p codesigning." >&2
  exit 1
fi

mkdir -p dist
stage=$(mktemp -d dist/.sign.XXXXXXXX)
trap 'rm -rf "$stage"' EXIT
# Keep a GC root for the libraries, independent of the usual result link.
nix build --out-link dist/nix-result
app="$stage/Thinwire.app"
cp -R dist/nix-result/Applications/Thinwire.app "$app"
chmod -R u+w "$app"

# A local Nix app loads libraries with ad-hoc signatures from the store.
# Hardened runtime library validation would reject those libraries.
sign=(/usr/bin/codesign --force --sign "$identity" --timestamp=none)
for helper in thinwire-whatsapp-helper thinwire-signal-helper thinwire-telegram-calls-helper; do
  "${sign[@]}" "$app/Contents/MacOS/$helper"
done
"${sign[@]}" --entitlements crates/thinwire/assets/entitlements.plist "$app"
/usr/bin/codesign --verify --strict --deep --verbose=2 "$app"
"$app/Contents/MacOS/thinwire" --help >/dev/null

if [[ -e dist/Thinwire.app ]]; then
  mv dist/Thinwire.app "$stage/previous.app"
fi
if ! mv "$app" dist/Thinwire.app; then
  if [[ -d "$stage/previous.app" ]]; then
    mv "$stage/previous.app" dist/Thinwire.app
  fi
  exit 1
fi
echo "Signed app: $PWD/dist/Thinwire.app"
