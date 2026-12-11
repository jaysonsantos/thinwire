#!/usr/bin/env bash
# Publish the OS archives of one main commit on the rolling `nightly` release.
# The `nightly` job of os-zips.yml runs this after the archives and the helper
# source are built. It is a pre-release and never the latest release.
#
# Each archive gets the version in its name, for example
# thinwire-linux-x86_64-0.1.0.r812.gabc1234.tar.gz: the workspace version, the
# commit count of main, and the short commit. The count goes up on every push,
# so a package manager sorts the versions in push order. VERSION holds the
# version of the newest archives and SHA256SUMS their checksums.
#
# The AUR package updates once a day and names one versioned archive, so an
# archive stays on the release for KEEP_DAYS days before this script deletes it.
#
# Needs: DIST (the downloaded artifacts), SHA, GITHUB_REPOSITORY, GH_TOKEN.
set -euo pipefail

TAG=nightly
KEEP_DAYS=3

dist="${DIST:?DIST is the folder of the downloaded artifacts}"
sha="${SHA:?SHA is the commit of the archives}"
repo="${GITHUB_REPOSITORY:?GITHUB_REPOSITORY names the repository}"

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$(dirname "$script_dir")" || exit 1

version=$("$script_dir/build-id.sh" "$sha")
semver=${version%%.r*}
count=${version#*.r}
count=${count%%.g*}

# A run of an older commit never replaces a newer nightly.
# The API, not the download URL: the download URL of VERSION is cached.
version_id=$(gh api "repos/${repo}/releases/tags/${TAG}" --jq '.assets[] | select(.name == "VERSION") | .id' 2>/dev/null || true)
current=""
# A failed download stops the run on purpose. If the script guessed "no
# nightly", it could replace a newer nightly with an older one.
if [[ -n "$version_id" ]]; then
  current=$(gh api -H "Accept: application/octet-stream" "repos/${repo}/releases/assets/${version_id}")
fi
if [[ "$current" =~ \.r([0-9]+)\.g ]] && ((BASH_REMATCH[1] > count)); then
  echo "The nightly is ${current}, which is newer than ${version}. Nothing to publish."
  exit 0
fi

shopt -s nullglob
archives=("$dist"/thinwire-*.tar.gz)
if ((${#archives[@]} == 0)); then
  echo "::error::No archives in ${dist}."
  exit 1
fi
for archive in "${archives[@]}"; do
  name=$(basename "$archive" .tar.gz)
  case "$name" in
    thinwire-helpers-*-source) ;; # The source tarball already names its commit.
    *) mv "$archive" "${dist}/${name}-${version}.tar.gz" ;;
  esac
done
(cd "$dist" && sha256sum -- thinwire-*.tar.gz >SHA256SUMS && printf '%s\n' "$version" >VERSION)

xml_escape() {
  local s="$1"
  s=${s//&/\&amp;}
  s=${s//</\&lt;}
  s=${s//>/\&gt;}
  s=${s//\"/\&quot;}
  printf '%s' "$s"
}

write_appcast() {
  local mac_tar="$1"
  local subject clean description url length tar_sig
  subject=$(git log -1 --format=%s "$sha")
  clean=$(printf '%s' "$subject" | tr -d '\000-\010\013\014\016-\037')
  description=$(xml_escape "${clean} This is a build from main, not a release.")
  url="https://github.com/${repo}/releases/download/${TAG}/thinwire-macos-arm64-${version}.tar.gz"
  length=$(wc -c <"$mac_tar" | tr -d ' ')
  set +x
  tar_sig=$(THINWIRE_UPDATE_KEY="$THINWIRE_UPDATE_KEY" "$script_dir/sign-update.sh" "$mac_tar" | tr -d '\n')
  cat >"$dist/appcast.xml" <<EOF
<?xml version="1.0" encoding="utf-8"?>
<rss version="2.0" xmlns:sparkle="http://www.andymatuschak.org/xml-namespaces/sparkle" xmlns:thinwire="https://github.com/jaysonsantos/thinwire">
<channel>
<item>
<title>${version}</title>
<sparkle:version>${semver}</sparkle:version>
<sparkle:shortVersionString>${semver}</sparkle:shortVersionString>
<thinwire:build>${version}</thinwire:build>
<description>${description}</description>
<enclosure url="${url}" sparkle:edSignature="${tar_sig}" sparkle:os="macos" length="${length}" type="application/gzip"/>
</item>
</channel>
</rss>
EOF
  THINWIRE_UPDATE_KEY="$THINWIRE_UPDATE_KEY" "$script_dir/sign-update.sh" "$dist/appcast.xml" >"$dist/appcast.ed25519"
}

mac_tar="${dist}/thinwire-macos-arm64-${version}.tar.gz"
appcast_ok=0
build_id=""
member=""
if [[ ! -f "$mac_tar" ]]; then
  echo "::error::No macOS archive for ${version}."
else
  member=$(tar -tzf "$mac_tar" | grep -E '(^|/)Thinwire\.app/Contents/Resources/BUILD_ID$' | head -n 1 || true)
  if [[ -z "$member" ]]; then
    echo "::error::The macOS archive has no BUILD_ID."
  else
    build_id=$(tar -xOf "$mac_tar" "$member" | tr -d '\r' | head -n 1)
    if [[ "$build_id" != "$version" ]]; then
      echo "::error::BUILD_ID is ${build_id:-empty}, nightly version is ${version}."
    elif [[ -z "${THINWIRE_UPDATE_KEY:-}" ]]; then
      echo "::error::THINWIRE_UPDATE_KEY is not set. No appcast will be uploaded."
    else
      write_appcast "$mac_tar"
      appcast_ok=1
    fi
  fi
fi

# The Windows app installs a newer build when the archive has a signature
# beside it: <archive>.ed25519, made with the same key as the macOS feed.
win_tar="${dist}/thinwire-windows-x86_64-${version}.tar.gz"
win_sig_ok=0
if [[ -f "$win_tar" && -n "${THINWIRE_UPDATE_KEY:-}" ]]; then
  set +x
  THINWIRE_UPDATE_KEY="$THINWIRE_UPDATE_KEY" "$script_dir/sign-update.sh" "$win_tar" >"${win_tar}.ed25519"
  win_sig_ok=1
elif [[ -f "$win_tar" ]]; then
  echo "::warning::THINWIRE_UPDATE_KEY is not set. The Windows archive has no signature, so the app offers the download page only."
fi

notes="Build of ${sha} on main, version ${version}. This is not a release.

Each archive stays here for ${KEEP_DAYS} days. VERSION and SHA256SUMS describe the newest archives. appcast.xml and appcast.ed25519 are the macOS update feed. They stay on this tag. A .tar.gz.ed25519 file is the signature of the Windows archive with the same name."

if gh release view "$TAG" --repo "$repo" >/dev/null 2>&1; then
  gh api --method PATCH "repos/${repo}/git/refs/tags/${TAG}" -f sha="$sha" -F force=true >/dev/null
  gh release edit "$TAG" --repo "$repo" --title "Nightly ${version}" --notes "$notes" --prerelease --latest=false
else
  gh release create "$TAG" --repo "$repo" --target "$sha" --title "Nightly ${version}" --notes "$notes" \
    --prerelease --latest=false
fi
# One `gh release upload` sends up to 5 files at the same time, so the order of
# its arguments is not the order of the uploads. Each call below finishes
# before the next one starts. A reader that sees a file can trust the files
# of the calls before it:
#   1. the archives and SHA256SUMS,
#   1b. the signature of the Windows archive: the app needs the archive first,
#   2. appcast.xml, which names a macOS archive of call 1,
#   3. appcast.ed25519: the app takes a signature older than the feed as an
#      upload that is not complete yet,
#   4. VERSION, which the AUR job reads first.
gh release upload "$TAG" --repo "$repo" --clobber "$dist"/thinwire-*.tar.gz "$dist/SHA256SUMS"
if [[ "$win_sig_ok" -eq 1 ]]; then
  gh release upload "$TAG" --repo "$repo" --clobber "${win_tar}.ed25519"
fi
if [[ "$appcast_ok" -eq 1 ]]; then
  gh release upload "$TAG" --repo "$repo" --clobber "$dist/appcast.xml"
  gh release upload "$TAG" --repo "$repo" --clobber "$dist/appcast.ed25519"
fi
gh release upload "$TAG" --repo "$repo" --clobber "$dist/VERSION"

cutoff=$(date -u -d "-${KEEP_DAYS} days" +%Y-%m-%dT%H:%M:%SZ)
gh api "repos/${repo}/releases/tags/${TAG}" \
  --jq ".assets[] | select(.name | endswith(\"${version}.tar.gz\") or endswith(\"${version}.tar.gz.ed25519\") or . == \"SHA256SUMS\" or . == \"VERSION\" or . == \"appcast.xml\" or . == \"appcast.ed25519\" | not) | select(.created_at < \"${cutoff}\") | .id" |
  while read -r asset_id; do
    gh api --method DELETE "repos/${repo}/releases/assets/${asset_id}"
  done

if [[ "$appcast_ok" -ne 1 ]]; then
  echo "::error::The nightly archives were published. The appcast was not."
  exit 1
fi
echo "Published nightly ${version}."
