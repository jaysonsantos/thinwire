#!/usr/bin/env bash
# Gets what the Blood build of thinwire needs and the repository does not hold:
#   pkg/                 the first-party Blood packages, at one pinned commit, with patches/ on top
#   .deps/wgpu-native/   the WebGPU library that the Blood GUI draws with, and a `cc` that finds it
# A second run changes nothing. The Blood compiler itself comes from https://github.com/anomalyco/blood.
set -euo pipefail
cd "$(dirname "$0")/.."

readonly BLOOD_REPO=https://github.com/anomalyco/blood
readonly BLOOD_SHA=476d32463a579c4f2c2b74cc28f2ef71e986093d
readonly PACKAGES=(abi ui verify toml image)
readonly WGPU_VERSION=v29.0.1.1
readonly WGPU_SHA256=95a4d90c071005a98d03eab348beaa6b07e16eb00d1dcdb9f8348f75eb97ec5a

fetch_packages() {
    local want stamp=pkg/.stamp work
    want="$BLOOD_SHA $(cat patches/*.patch | sha256sum | cut -d' ' -f1)"
    if [[ -f $stamp && $(cat "$stamp") == "$want" ]]; then
        return
    fi
    work=$(mktemp -d)
    # shellcheck disable=SC2064
    trap "rm -rf '$work'" RETURN
    git -C "$work" init -q
    git -C "$work" remote add origin "$BLOOD_REPO"
    git -C "$work" sparse-checkout set --cone "${PACKAGES[@]/#/pkg/}"
    git -C "$work" fetch -q --depth 1 --filter=blob:none origin "$BLOOD_SHA"
    git -C "$work" checkout -q FETCH_HEAD
    local patch
    for patch in patches/*.patch; do
        git -C "$work" apply "$PWD/$patch"
    done
    rm -rf pkg
    mkdir pkg
    local name
    for name in "${PACKAGES[@]}"; do
        mv "$work/pkg/$name" "pkg/$name"
    done
    cp "$work/LICENSE" pkg/LICENSE
    printf '%s\n' "$want" >"$stamp"
}

fetch_wgpu() {
    local prefix=.deps/wgpu-native archive
    if [[ ! -f $prefix/lib/libwgpu_native.so ]]; then
        archive=$(mktemp)
        curl -fsSL -o "$archive" \
            "https://github.com/gfx-rs/wgpu-native/releases/download/$WGPU_VERSION/wgpu-linux-x86_64-release.zip"
        echo "$WGPU_SHA256  $archive" | sha256sum -c --quiet
        rm -rf "$prefix"
        mkdir -p "$prefix"
        unzip -q "$archive" -d "$prefix"
        rm -f "$archive"
    fi
    mkdir -p "$prefix/bin"
    # The compiler trusts headers of its own prefix only, so `cc` lives beside `include/`.
    # GNU ld refuses the test programs of a package with C code, so this uses lld.
    cat >"$prefix/bin/cc" <<'CC'
#!/bin/sh
prefix=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
exec clang -fuse-ld=lld -DUI_LINUX_HAS_WGPU=1 -I"$prefix/include" -L"$prefix/lib" -Wl,-rpath,"$prefix/lib" "$@"
CC
    chmod +x "$prefix/bin/cc"
}

fetch_packages
fetch_wgpu
echo "Ready. Next: scripts/build.sh"
