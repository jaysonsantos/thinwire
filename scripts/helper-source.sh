#!/usr/bin/env bash
# Build the Corresponding Source tarball of the helper programs (ADR 0013
# decision 8, AGPL-3.0 sections 1 and 6(d)).
#
#   scripts/helper-source.sh <ref>     # a commit or a tag name
#
# It writes thinwire-helpers-<ref>-source.tar.gz in the repository root. The
# tarball holds the thinwire source of <ref>, not of the checkout, and every
# dependency of that source from `cargo vendor`, also whatsapp-rust,
# wacore-libsignal, presage, and libsignal. So the name and the content
# always agree. A build from it needs no network and no outside git
# revision. Publish it next to the binaries, and keep it as long as they
# stay.
set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo_dir="$(dirname "$script_dir")"
cd "$repo_dir"

ref="${1:-}"
if [[ ! "$ref" =~ ^[A-Za-z0-9._-]+$ ]]; then
  echo "usage: scripts/helper-source.sh <ref>   (a commit or a tag name)" >&2
  exit 2
fi

# The name of the tarball says `ref`, so the content must be `ref`.
if ! commit="$(git rev-parse --verify --quiet "${ref}^{commit}")"; then
  echo "'${ref}' is not a commit or a tag of this repository" >&2
  exit 2
fi

name="thinwire-helpers-${ref}-source"
archive="${repo_dir}/${name}.tar.gz"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
tree="${work}/${name}"

# The tracked files of the commit only: no build output, no local file.
mkdir -p "$tree"
git archive --format=tar "$commit" | tar -x -C "$tree"

# Every dependency in Cargo.lock, for every OS. `cargo vendor` prints the
# source replacement for `.cargo/config.toml`.
vendor_config="${work}/vendor-config.toml"
(
  cd "$tree"
  cargo vendor --locked --versioned-dirs vendor >"$vendor_config"
)
{
  echo
  echo "# Added by scripts/helper-source.sh: build from the vendor folder."
  cat "$vendor_config"
} >>"${tree}/.cargo/config.toml"

cat >"${tree}/HELPER-SOURCE.md" <<SOURCE_README
# Source of the thinwire helper programs

This tarball is the Corresponding Source of the helper programs of thinwire
at ${ref} (commit ${commit}). The WhatsApp helper and the Signal helper are
AGPL-3.0-only. The license text is in crates/thinwire-whatsapp/LICENSE and in
crates/thinwire-signal/LICENSE. The Telegram call helper is MIT and links the
library ntgcalls, which is LGPL-3.0-only.

It holds:

- The thinwire source of ${ref}. The helper crates are
  crates/thinwire-whatsapp, crates/thinwire-signal, and
  crates/thinwire-telegram-calls.
- Every dependency in vendor/, from cargo vendor. This includes whatsapp-rust,
  wacore-libsignal, presage, and libsignal. vendor/ also holds the SQLCipher
  amalgamation (sqlcipher-src) and the OpenSSL source (openssl-src). The
  helpers link both.
- .cargo/config.toml, which points cargo at vendor/.

Build the WhatsApp helper with the Rust toolchain of rust-toolchain.toml:

    cargo build --release --offline -p thinwire-whatsapp \\
      --features whatsapp-web --bin thinwire-whatsapp-helper

The program is target/release/thinwire-whatsapp-helper. Put it next to the
thinwire binary (Contents/MacOS in Thinwire.app), or name its path in the
thinwire settings file with the key whatsapp_helper.

Build the Signal helper with the same toolchain. This build also needs the
protobuf compiler protoc on the PATH:

    cargo build --release --offline -p thinwire-signal \\
      --features signal-local --bin thinwire-signal-helper

The program is target/release/thinwire-signal-helper. Put it next to the
thinwire binary, or name its path in the thinwire settings file with the key
signal_helper.

Build the Telegram call helper with the same toolchain. It links
ntgcalls, which is not in this tarball. scripts/install-ntgcalls.sh downloads
the pinned release and prints the lines that set NTGCALLS_LIB_DIR and, on
macOS, NTGCALLS_DYLIB. To use your own ntgcalls, set NTGCALLS_LIB_DIR to the
folder of its static library, or on macOS of its shared library:

    cargo build --release --offline -p thinwire-telegram-calls \\
      --features telegram-calls --bin thinwire-telegram-calls-helper

On Windows, also set RUSTFLAGS to "-C target-feature=+crt-static". The program
is target/release/thinwire-telegram-calls-helper. Put it next to the thinwire
binary.
SOURCE_README

rm -f "$archive"
tar -czf "$archive" -C "$work" "$name"

# The tarball must have the helper crates and the AGPL dependency source.
listing="$(tar -tzf "$archive")"
for needed in \
  "${name}/crates/thinwire-whatsapp/LICENSE" \
  "${name}/crates/thinwire-whatsapp/src/bin/helper.rs" \
  "${name}/crates/thinwire-signal/LICENSE" \
  "${name}/crates/thinwire-signal/src/bin/helper.rs" \
  "${name}/crates/thinwire-telegram-calls/src/main.rs" \
  "${name}/HELPER-SOURCE.md" \
  "${name}/Cargo.lock"; do
  if ! grep -qxF "$needed" <<<"$listing"; then
    echo "the source tarball is missing ${needed}" >&2
    exit 1
  fi
done
for vendored in wacore-libsignal whatsapp-rust presage presage-store-sqlite libsignal-protocol libsignal-service ntgcalls ntgcalls-sys; do
  if ! grep -qE "^${name}/vendor/${vendored}-[^/]+/Cargo\.toml$" <<<"$listing"; then
    echo "the source tarball is missing the vendored ${vendored} crate" >&2
    exit 1
  fi
done
for needed in \
  "${name}/vendor/libsqlite3-sys-" \
  "${name}/vendor/openssl-src-"; do
  if ! grep -qE "^${needed}[^/]+/" <<<"$listing"; then
    echo "the source tarball is missing ${needed}" >&2
    exit 1
  fi
done
if ! grep -qE "^${name}/vendor/sqlcipher-src-[^/]+/Cargo\.toml$" <<<"$listing"; then
  echo "the source tarball is missing the vendored sqlcipher-src crate" >&2
  exit 1
fi
if ! grep -qE "^${name}/vendor/sqlcipher-src-[^/]+/sqlcipher/sqlcipher.c$" <<<"$listing"; then
  echo "the source tarball is missing the SQLCipher amalgamation" >&2
  exit 1
fi
if ! grep -qE "^${name}/vendor/sqlcipher-src-[^/]+/sqlcipher/LICENSE-sqlcipher$" <<<"$listing"; then
  echo "the source tarball is missing the SQLCipher license" >&2
  exit 1
fi
if ! grep -qE "^${name}/vendor/openssl-src-[^/]+/openssl/LICENSE.txt$" <<<"$listing"; then
  echo "the source tarball is missing the OpenSSL license" >&2
  exit 1
fi

echo "Source tarball: ${archive}"
