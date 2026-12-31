//! Resolve Telegram `api_id` / `api_hash` without putting them on commands.
//!
//! Precedence: keychain override, then publisher inject from
//! `TELEGRAM_API_ID` / `TELEGRAM_API_HASH` at compile time. Neither value is
//! logged or stored in the git tree.

use std::fmt;

use crate::adapter::{AdapterError, ProtocolId};
use crate::secrets::{TelegramSecretKey, TelegramSecretVault};

/// Where a resolved API pair came from. Never carries the values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TelegramApiOrigin {
    KeychainOverride,
    PublisherInject,
}

/// Compile-time publisher pair, if the official build injected one.
#[derive(Clone)]
pub struct TelegramApiSource {
    publisher_id: Option<String>,
    publisher_hash: Option<String>,
}

impl TelegramApiSource {
    /// Read `option_env!("TELEGRAM_API_ID")` / `TELEGRAM_API_HASH`.
    /// Empty strings count as missing. Public CI must not set these.
    #[must_use]
    pub fn from_build() -> Self {
        Self {
            publisher_id: option_env!("TELEGRAM_API_ID")
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToOwned::to_owned),
            publisher_hash: option_env!("TELEGRAM_API_HASH")
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToOwned::to_owned),
        }
    }

    /// No publisher pair. Dev / CI default unless env was injected.
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            publisher_id: None,
            publisher_hash: None,
        }
    }

    /// Test helper. Callers must not use real production credentials.
    #[must_use]
    pub fn with_publisher(api_id: &str, api_hash: &str) -> Self {
        let id = api_id.trim();
        let hash = api_hash.trim();
        if id.is_empty() || hash.is_empty() {
            return Self::empty();
        }
        Self {
            publisher_id: Some(id.to_string()),
            publisher_hash: Some(hash.to_string()),
        }
    }

    #[must_use]
    pub fn has_publisher(&self) -> bool {
        self.publisher_id.is_some() && self.publisher_hash.is_some()
    }

    fn publisher_pair(&self) -> Option<(&str, &str)> {
        Some((
            self.publisher_id.as_deref()?,
            self.publisher_hash.as_deref()?,
        ))
    }
}

impl Default for TelegramApiSource {
    fn default() -> Self {
        Self::from_build()
    }
}

impl fmt::Debug for TelegramApiSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TelegramApiSource")
            .field("publisher", &self.has_publisher())
            .finish()
    }
}

/// Keychain override wins. Publisher inject is second. Values are never logged.
#[must_use]
pub fn resolve_telegram_api(
    vault: &dyn TelegramSecretVault,
    source: &TelegramApiSource,
) -> Option<(String, String, TelegramApiOrigin)> {
    let override_id = vault.get_secret(TelegramSecretKey::ApiId);
    let override_hash = vault.get_secret(TelegramSecretKey::ApiHash);
    if let (Some(id), Some(hash)) = (override_id, override_hash)
        && !id.is_empty()
        && !hash.is_empty()
    {
        return Some((id, hash, TelegramApiOrigin::KeychainOverride));
    }
    source.publisher_pair().map(|(id, hash)| {
        (
            id.to_string(),
            hash.to_string(),
            TelegramApiOrigin::PublisherInject,
        )
    })
}

/// True when either a keychain override or a publisher pair is present.
#[must_use]
pub fn telegram_api_available(vault: &dyn TelegramSecretVault, source: &TelegramApiSource) -> bool {
    resolve_telegram_api(vault, source).is_some()
}

pub(super) fn require_resolved_api(
    vault: &dyn TelegramSecretVault,
    source: &TelegramApiSource,
) -> Result<(String, String), AdapterError> {
    resolve_telegram_api(vault, source)
        .map(|(id, hash, _)| (id, hash))
        .ok_or(AdapterError::Unavailable {
            protocol: ProtocolId::Telegram,
            reason: "telegram api credentials are missing; set a keychain override or rebuild with TELEGRAM_API_ID",
        })
}

pub(super) fn parse_resolved_api_id(id: &str) -> Result<i32, AdapterError> {
    id.parse::<i32>().map_err(|_| AdapterError::Unavailable {
        protocol: ProtocolId::Telegram,
        reason: "telegram api_id must be a number",
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::MemorySecretVault;

    #[test]
    fn override_wins_over_publisher() {
        let vault = MemorySecretVault::new();
        vault.set_secret(TelegramSecretKey::ApiId, "11111");
        vault.set_secret(TelegramSecretKey::ApiHash, "override-hash");
        let source = TelegramApiSource::with_publisher("99999", "publisher-hash");
        let (id, hash, origin) = resolve_telegram_api(&vault, &source).expect("pair");
        assert_eq!(id, "11111");
        assert_eq!(hash, "override-hash");
        assert_eq!(origin, TelegramApiOrigin::KeychainOverride);
        let debug = format!("{source:?} {origin:?}");
        assert!(debug.contains("publisher: true"));
        assert!(!debug.contains("99999"));
        assert!(!debug.contains("publisher-hash"));
        assert!(!debug.contains("override-hash"));
    }

    #[test]
    fn publisher_used_when_vault_empty() {
        let vault = MemorySecretVault::new();
        let source = TelegramApiSource::with_publisher("11111", "publisher-hash");
        let (id, hash, origin) = resolve_telegram_api(&vault, &source).expect("pair");
        assert_eq!(id, "11111");
        assert_eq!(hash, "publisher-hash");
        assert_eq!(origin, TelegramApiOrigin::PublisherInject);
    }

    #[test]
    fn missing_both_is_none() {
        let vault = MemorySecretVault::new();
        let source = TelegramApiSource::empty();
        assert!(resolve_telegram_api(&vault, &source).is_none());
        assert!(!telegram_api_available(&vault, &source));
        assert!(!source.has_publisher());
    }

    #[test]
    fn from_build_debug_never_prints_values() {
        let source = TelegramApiSource::from_build();
        let debug = format!("{source:?}");
        assert!(debug.contains("TelegramApiSource"));
        assert!(!debug.contains("TELEGRAM_API"));
        assert!(!debug.to_ascii_lowercase().contains("api_hash"));
    }

    /// Public CI and pull_request workflows must not receive publisher secrets.
    /// Main-only `os-zips.yml` is the inject path and must fail closed.
    #[test]
    fn public_ci_workflows_do_not_receive_publisher_secrets() {
        let ci = include_str!("../../../../.github/workflows/ci.yml");
        let release = include_str!("../../../../.github/workflows/release-tag.yml");
        let claude = include_str!("../../../../.github/workflows/claude.yml");
        let review = include_str!("../../../../.github/workflows/claude-code-review.yml");
        for (name, src) in [
            ("ci.yml", ci),
            ("release-tag.yml", release),
            ("claude.yml", claude),
            ("claude-code-review.yml", review),
        ] {
            assert!(
                !src.contains("TELEGRAM_API"),
                "{name} must not mention publisher Telegram credentials"
            );
            assert!(
                !src.contains("secrets.TELEGRAM"),
                "{name} must not pass Telegram repository secrets"
            );
        }

        let os_zips = include_str!("../../../../.github/workflows/os-zips.yml");
        assert!(
            !os_zips.contains("pull_request:"),
            "os-zips must not run on pull_request"
        );
        assert!(os_zips.contains("secrets.TELEGRAM_API_ID"));
        assert!(os_zips.contains("secrets.TELEGRAM_API_HASH"));
        assert!(os_zips.contains("--features telegram-tdlib"));
        assert!(os_zips.contains(
            "Official OS zip refused: set repository secrets TELEGRAM_API_ID and TELEGRAM_API_HASH."
        ));
        assert!(
            !os_zips.contains("echo \"$TELEGRAM_API"),
            "os-zips must not print publisher credentials"
        );
        assert!(
            !os_zips.contains("echo ${TELEGRAM_API"),
            "os-zips must not print publisher credentials"
        );
        assert!(
            os_zips.contains("Never add these secrets"),
            "os-zips must warn against copying secrets into public CI"
        );
        assert!(
            os_zips.contains("scripts/stage-os-artifact.sh"),
            "os-zips must stage the payload with scripts/stage-os-artifact.sh"
        );
        assert!(
            os_zips.contains("path: thinwire-${{ matrix.artifact }}.tar.gz"),
            "upload-artifact must upload one mode-preserving tar.gz"
        );
        assert!(
            os_zips.contains("ARTIFACT: ${{ matrix.artifact }}"),
            "the stage script needs the artifact name for the tar.gz"
        );
        assert!(
            !os_zips.contains("path: dist/"),
            "uploading the raw directory drops executable bits"
        );
        assert!(
            !os_zips.contains("make_archive"),
            "do not pre-build a zip for upload-artifact to wrap"
        );
        let stage = include_str!("../../../../scripts/stage-os-artifact.sh");
        assert!(
            !stage.contains("make_archive"),
            "the stage script must not pre-zip the payload"
        );
        assert!(
            stage.contains("tar -czf"),
            "the stage script must build a mode-preserving tar.gz"
        );
        assert!(
            stage.contains("executable bit missing"),
            "the stage script must refuse a tar.gz whose binary is not executable"
        );
        assert!(
            stage.contains("third_party/tdlib/LICENSE_1_0.txt"),
            "os-zips must copy the vendored TDLib Boost license into the payload"
        );
        assert!(
            stage.contains("dist/THIRD_PARTY_NOTICES"),
            "os-zips must place third-party notices in the payload tree"
        );
        for notice in [
            "egui_extras-LICENSE-MIT.txt",
            "egui_extras-LICENSE-APACHE.txt",
            "image-LICENSE-MIT.txt",
            "image-LICENSE-APACHE.txt",
            "png-LICENSE-MIT.txt",
            "image-webp-LICENSE-MIT.txt",
            "zune-jpeg-LICENSE-ZLIB.txt",
            "zune-core-LICENSE-APACHE.txt",
            "interprocess-LICENSE-0BSD.txt",
            "interprocess-LICENSE-APACHE.txt",
            "widestring-LICENSE-MIT.txt",
            "widestring-LICENSE-APACHE.txt",
        ] {
            assert!(
                stage.contains(notice),
                "os-zips must ship the chat-photo notice {notice}"
            );
        }
        for notice in ["sqlcipher-LICENSE.txt", "openssl-LICENSE-APACHE.txt"] {
            assert!(
                stage.contains(notice),
                "os-zips must ship the helper cipher notice {notice}"
            );
        }
        assert!(
            stage.contains("/usr/share/doc/"),
            "Linux payloads must attach the LLVM runtime package copyright files"
        );
        assert!(
            stage.contains("/usr/share/common-licenses/Apache-2.0"),
            "Linux LLVM notices must include the Apache-2.0 text the copyright file cites"
        );
        assert!(
            stage.contains("patchelf --set-rpath '$ORIGIN' \"$so\""),
            "copied LLVM runtimes must get an ORIGIN rpath"
        );
        assert!(
            stage.contains("Thinwire.app"),
            "macOS payload must be an app bundle"
        );
        assert!(stage.contains("Contents/MacOS/thinwire"));
        assert!(
            stage.contains("crates/thinwire/assets/Info.plist.in"),
            "the bundle must get its Info.plist from the shared template"
        );
        let plist = include_str!("../../../thinwire/assets/Info.plist.in");
        assert!(plist.contains("<string>dev.jaysonsantos.thinwire</string>"));
        assert!(plist.contains("CFBundleExecutable"));
        assert!(plist.contains("CFBundlePackageType"));
        assert!(plist.contains("<string>APPL</string>"));
        assert!(plist.contains("NSHighResolutionCapable"));
        assert!(plist.contains("<string>11.0</string>"));
        assert!(stage.contains("Contents/Resources"));
        assert!(
            stage.contains("codesign --force --sign - \"$app\""),
            "an empty MACOS_SIGNING_P12 keeps the ad-hoc bundle signature (#161)"
        );
        assert!(
            stage.contains("codesign --verify --strict --deep --verbose=2 \"$app\""),
            "the stage script must check the bundle signature"
        );
        assert!(
            stage.contains("security find-identity -p codesigning"),
            "the stage script must read the signing identity from the temporary keychain"
        );
        assert!(
            stage.contains("set-key-partition-list -S apple-tool:,apple:"),
            "the stage script must allow codesign to use the temporary keychain"
        );
        assert!(stage.contains("-T /usr/bin/codesign"));
        assert!(stage.contains("--options runtime"));
        assert!(
            stage.contains("args+=(--options runtime --timestamp)"),
            "Developer ID signs with a secure timestamp"
        );
        assert!(
            stage.contains("args+=(--timestamp=none)"),
            "other identities stay offline"
        );
        assert!(stage.contains("codesign timestamp: secure (Developer ID Application)"));
        assert!(stage.contains("codesign timestamp: none"));
        assert!(
            stage.contains("::error::Developer ID builds must be notarized. Missing"),
            "a Developer ID signature stops before codesign when a notary variable is empty"
        );
        assert!(stage.contains("MACOS_NOTARY_KEY"));
        assert!(stage.contains("MACOS_NOTARY_KEY_ID"));
        assert!(stage.contains("MACOS_NOTARY_ISSUER"));
        assert!(
            !stage.contains("echo \"$MACOS_NOTARY_KEY\""),
            "the stage script must not print the notary key"
        );
        assert!(
            !stage.contains("unset MACOS_NOTARY_KEY"),
            "the signing shell only checks that the notary variables are non-empty"
        );
        assert!(
            !stage.contains("notarytool"),
            "the stage script does not submit to the notary service"
        );
        let notarize = include_str!("../../../../scripts/notarize-macos-app.sh");
        assert!(
            notarize.contains("${MACOS_NOTARY_KEY:-}"),
            "the notarize script is the reader of the notary key"
        );
        assert!(
            !notarize.contains("echo \"$MACOS_NOTARY_KEY\""),
            "the notarize script must not print the notary key"
        );
        assert!(!notarize.contains("apple-id"));
        assert!(!notarize.contains("store-credentials"));
        assert_eq!(
            notarize.matches("notarytool submit").count(),
            1,
            "notarytool submit has one call site"
        );
        let readme = include_str!("../../../../README.md");
        assert!(
            !readme.contains("There is no notarization."),
            "the main macOS artifact is notarized"
        );
        let adr = include_str!("../../../../decisions/0003-main-only-ci-artifacts.md");
        assert!(
            !adr.contains("notarization on these artifacts"),
            "ADR 0003 allows notarization of the main macOS artifact"
        );
        assert!(
            stage.contains(
                "::error::MACOS_SIGNING_IDENTITY did not match a hash or name in the temporary keychain."
            ),
            "an unmatched MACOS_SIGNING_IDENTITY fails the job"
        );
        assert!(
            !stage.contains("::warning::MACOS_SIGNING_IDENTITY did not match"),
            "an unmatched MACOS_SIGNING_IDENTITY must not warn and continue"
        );
        assert!(
            stage.contains(r#"codesign "${args[@]}" "$target" || status=$?"#),
            "sign_with_identity must keep the codesign status"
        );
        assert!(
            !stage.contains("if ! codesign"),
            "a negated codesign in an if-test stores status 0"
        );
        assert!(stage.contains("codesign hardened runtime: on (Developer ID Application)"));
        assert!(stage.contains("codesign hardened runtime: off"));
        let trap_at = stage
            .find("trap cleanup_macos_signing EXIT")
            .expect("cleanup trap");
        let import_at = stage
            .find("import_macos_signing_identity()")
            .expect("import");
        assert!(
            trap_at < import_at,
            "set the signing EXIT trap before import_macos_signing_identity"
        );
        assert_eq!(
            stage.matches("trap cleanup_macos_signing EXIT").count(),
            1,
            "one top-level EXIT trap"
        );
        assert!(
            !stage.contains("echo \"$MACOS_SIGNING_P12\""),
            "the stage script must not print the p12"
        );
        assert!(
            !stage.contains("echo \"$MACOS_SIGNING_P12_PASSWORD\""),
            "the stage script must not print the p12 password"
        );
        for line in stage.lines() {
            let code = line.split('#').next().unwrap_or("");
            if code.contains("find-identity") {
                assert!(
                    !code.contains(" -v"),
                    "find-identity must list untrusted identities too: {line}"
                );
            }
            if code.contains("--deep") {
                assert!(
                    code.contains("--verify"),
                    "use --deep only on codesign --verify: {line}"
                );
            }
        }
        assert_eq!(
            os_zips.matches("MACOS_SIGNING_P12:").count(),
            1,
            "the p12 secret belongs only on the macOS stage step"
        );
        assert!(os_zips.contains("MACOS_SIGNING_P12: ${{ secrets.MACOS_SIGNING_P12 }}"));
        assert!(
            os_zips
                .contains("MACOS_SIGNING_P12_PASSWORD: ${{ secrets.MACOS_SIGNING_P12_PASSWORD }}")
        );
        assert!(os_zips.contains("MACOS_SIGNING_IDENTITY: ${{ secrets.MACOS_SIGNING_IDENTITY }}"));
        for secret in [
            "MACOS_NOTARY_KEY: ${{ secrets.MACOS_NOTARY_KEY }}",
            "MACOS_NOTARY_KEY_ID: ${{ secrets.MACOS_NOTARY_KEY_ID }}",
            "MACOS_NOTARY_ISSUER: ${{ secrets.MACOS_NOTARY_ISSUER }}",
        ] {
            assert_eq!(
                os_zips.matches(secret).count(),
                1,
                "the notary secret belongs only on the macOS stage step: {secret}"
            );
        }
        let macos_stage = os_zips
            .split("Stage, sign, and archive the macOS app")
            .nth(1)
            .expect("macOS stage step");
        let macos_stage = macos_stage
            .split("\n      - ")
            .next()
            .expect("macOS stage step body");
        assert!(macos_stage.contains("MACOS_NOTARY_KEY: ${{ secrets.MACOS_NOTARY_KEY }}"));
        assert!(macos_stage.contains("MACOS_NOTARY_KEY_ID: ${{ secrets.MACOS_NOTARY_KEY_ID }}"));
        assert!(macos_stage.contains("MACOS_NOTARY_ISSUER: ${{ secrets.MACOS_NOTARY_ISSUER }}"));
        let sign_at = stage
            .find("sign_macos_app \"$app\"")
            .expect("sign_macos_app");
        let staple_at = stage
            .find("notarize-macos-app.sh\" staple")
            .expect("staple");
        assert!(sign_at < staple_at, "staple the app after sign_macos_app");
        let tar_at = stage.find("tar -czf").expect("tar");
        let validate_at = stage
            .find("notarize-macos-app.sh\" validate-archive")
            .expect("validate-archive");
        assert!(tar_at < validate_at, "validate the archive after tar -czf");
        assert!(
            ci.contains(r"scripts/notarize-macos-app\.sh$"),
            "notify-os runs when the notarize script changes"
        );
        for (name, src) in [
            ("ci.yml", ci),
            ("release-tag.yml", release),
            ("claude.yml", claude),
            ("claude-code-review.yml", review),
        ] {
            assert!(
                !src.contains("MACOS_SIGNING"),
                "{name} must not read the macOS signing secrets"
            );
            assert!(
                !src.contains("MACOS_NOTARY"),
                "{name} must not read the notary secrets"
            );
        }
        for line in os_zips.lines() {
            if line.contains("if:") {
                assert!(
                    !line.contains("secrets."),
                    "do not read secrets from an if condition: {line}"
                );
            }
        }
        assert!(
            !os_zips.contains("tr -d"),
            "TELEGRAM_API_ID check must not strip embedded whitespace"
        );
        assert!(
            os_zips.contains("^[0-9]+$"),
            "TELEGRAM_API_ID must be validated as digits after edge trim"
        );
    }

    #[test]
    fn os_zip_vendored_tdlib_notice_is_boost_license() {
        let notice = include_str!("../../../../third_party/tdlib/LICENSE_1_0.txt");
        assert!(
            notice.starts_with("Boost Software License - Version 1.0 - August 17th, 2003\n"),
            "TDLib notice must be the upstream Boost license, not a summary"
        );
        assert!(
            notice.contains("must be included in all copies of the Software, in whole or in part")
        );
    }

    /// `sign_with_identity` used to store 0 from `if ! codesign`.
    /// A fake `codesign` that exits 42 must make the function exit 42.
    #[cfg(unix)]
    #[test]
    fn sign_with_identity_propagates_a_codesign_failure() {
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../scripts/test-sign-with-identity.sh");
        let output = std::process::Command::new("bash")
            .arg(&script)
            .output()
            .expect("run the sign_with_identity bash test");
        assert!(
            output.status.success(),
            "sign_with_identity bash test failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// A name that starts with `Apple Development` is that type.
    /// `--options runtime` stays limited to `Developer ID Application`.
    #[cfg(unix)]
    #[test]
    fn identity_kind_labels_apple_development() {
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../scripts/test-identity-kind.sh");
        let output = std::process::Command::new("bash")
            .arg(&script)
            .output()
            .expect("run the identity kind bash test");
        assert!(
            output.status.success(),
            "identity kind bash test failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(unix)]
    #[test]
    fn notarize_macos_app_gates_on_the_credential_and_the_signature() {
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../scripts/test-notarize-macos-app.sh");
        let output = std::process::Command::new("bash")
            .arg(&script)
            .output()
            .expect("run the notarize bash test");
        assert!(
            output.status.success(),
            "notarize bash test failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
