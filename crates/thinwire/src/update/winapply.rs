//! The file steps of the Windows install: unpack a verified archive, and
//! put its files in the place of the installed files.
//!
//! The Windows archive is flat: `thinwire.exe`, the three helpers, the
//! GStreamer libraries, `BUILD_ID`, `LICENSE`, and the folders
//! `gstreamer-1.0` and `THIRD_PARTY_NOTICES`. The installer moves each
//! installed entry with the name of a new entry into `.thinwire-update/previous`,
//! then moves the new entry in. A failure moves every entry back. The next
//! start deletes `.thinwire-update`. The installer touches no other file of
//! the folder: the user can unpack the archive into a folder with other files.
//!
//! These steps use only the file system, so the tests run on every OS.

use std::fs::{self, File};
use std::io;
use std::path::{Component, Path, PathBuf};

use super::{BAD_SIGNATURE, CHECK_FAILED, PlainError, STAGING_DIR};

/// The largest archive that the app downloads.
#[cfg_attr(not(windows), allow(dead_code))]
pub(super) const MAX_ARCHIVE: u64 = 128 * 1024 * 1024;
/// The largest sum of the unpacked files.
const MAX_UNPACKED: u64 = 256 * 1024 * 1024;
/// The folder in the staging folder that holds the replaced entries.
const PREVIOUS_DIR: &str = "previous";
/// The entries that the archive must have.
const REQUIRED: &[&str] = &[
    "thinwire.exe",
    "thinwire-whatsapp-helper.exe",
    "thinwire-signal-helper.exe",
    "BUILD_ID",
];

/// Unpack the archive into `dest`, which must not exist yet or is emptied.
/// The archive must have the required files, and its `BUILD_ID` must be
/// `build`.
pub(super) fn unpack(archive: &Path, dest: &Path, build: &str) -> Result<(), PlainError> {
    if dest.exists() {
        fs::remove_dir_all(dest).map_err(|_| CHECK_FAILED)?;
    }
    fs::create_dir_all(dest).map_err(|_| CHECK_FAILED)?;
    let unpacked = unpack_members(archive, dest).and_then(|()| check_payload(dest, build));
    if unpacked.is_err() {
        let _ = fs::remove_dir_all(dest);
    }
    unpacked
}

fn unpack_members(archive: &Path, dest: &Path) -> Result<(), PlainError> {
    let file = File::open(archive).map_err(|_| CHECK_FAILED)?;
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(file));
    let mut written = 0u64;
    for entry in tar.entries().map_err(|_| BAD_SIGNATURE)? {
        let mut entry = entry.map_err(|_| BAD_SIGNATURE)?;
        let name = entry.path().map_err(|_| BAD_SIGNATURE)?.into_owned();
        let Some(rel) = member(&name)? else {
            continue;
        };
        let out = dest.join(&rel);
        match entry.header().entry_type() {
            tar::EntryType::Directory => fs::create_dir_all(&out).map_err(|_| CHECK_FAILED)?,
            tar::EntryType::Regular => {
                let declared = entry.size();
                if written.saturating_add(declared) > MAX_UNPACKED {
                    return Err(BAD_SIGNATURE);
                }
                if let Some(parent) = out.parent() {
                    fs::create_dir_all(parent).map_err(|_| CHECK_FAILED)?;
                }
                let mut file = File::create(&out).map_err(|_| CHECK_FAILED)?;
                let copied = io::copy(&mut entry, &mut file).map_err(|_| BAD_SIGNATURE)?;
                written = written.saturating_add(copied);
                if copied != declared || written > MAX_UNPACKED {
                    return Err(BAD_SIGNATURE);
                }
            }
            _ => return Err(BAD_SIGNATURE),
        }
    }
    Ok(())
}

/// The relative path of a member, or `None` for the root folder. A path
/// that leaves the folder, or the name of the staging folder, is refused.
fn member(name: &Path) -> Result<Option<PathBuf>, PlainError> {
    let mut out = PathBuf::new();
    for component in name.components() {
        match component {
            Component::Normal(part) => {
                let text = part.to_str().ok_or(BAD_SIGNATURE)?;
                if text == STAGING_DIR || text.contains(':') {
                    return Err(BAD_SIGNATURE);
                }
                out.push(part);
            }
            Component::CurDir => {}
            _ => return Err(BAD_SIGNATURE),
        }
    }
    Ok((!out.as_os_str().is_empty()).then_some(out))
}

fn check_payload(dest: &Path, build: &str) -> Result<(), PlainError> {
    for name in REQUIRED {
        let is_file = fs::symlink_metadata(dest.join(name)).is_ok_and(|meta| meta.is_file());
        if !is_file {
            return Err(BAD_SIGNATURE);
        }
    }
    let text = fs::read_to_string(dest.join("BUILD_ID")).map_err(|_| BAD_SIGNATURE)?;
    if text.trim() != build {
        return Err(BAD_SIGNATURE);
    }
    Ok(())
}

/// Put each top entry of `staged` in `install`. Each installed entry with
/// the same name moves into the folder of replaced entries first. On a failure, every step is
/// undone in reverse order, and the error comes back.
pub(super) fn swap(staged: &Path, install: &Path) -> io::Result<()> {
    swap_with(staged, install, &mut |from, to| fs::rename(from, to))
}

type Rename<'a> = dyn FnMut(&Path, &Path) -> io::Result<()> + 'a;

fn swap_with(staged: &Path, install: &Path, rename: &mut Rename<'_>) -> io::Result<()> {
    let mut names: Vec<_> = fs::read_dir(staged)?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<io::Result<_>>()?;
    names.sort();
    let previous = install.join(STAGING_DIR).join(PREVIOUS_DIR);
    remove_any(&previous)?;
    fs::create_dir_all(&previous)?;
    let mut done: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();
    for name in names {
        let live = install.join(&name);
        let old = previous.join(&name);
        let step = (|| -> io::Result<Option<PathBuf>> {
            remove_any(&old)?;
            let moved = if fs::symlink_metadata(&live).is_ok() {
                rename(&live, &old)?;
                Some(old.clone())
            } else {
                None
            };
            if let Err(error) = rename(&staged.join(&name), &live) {
                if let Some(old) = &moved {
                    let _ = rename(old, &live);
                }
                return Err(error);
            }
            Ok(moved)
        })();
        match step {
            Ok(moved) => done.push((live, moved)),
            Err(error) => {
                undo(staged, done, rename);
                return Err(error);
            }
        }
    }
    Ok(())
}

fn undo(staged: &Path, done: Vec<(PathBuf, Option<PathBuf>)>, rename: &mut Rename<'_>) {
    for (live, old) in done.into_iter().rev() {
        if let Some(name) = live.file_name() {
            let _ = rename(&live, &staged.join(name));
        }
        if let Some(old) = old {
            let _ = rename(&old, &live);
        }
    }
}

/// Copy each library next to the program into `to`. The installer is a copy
/// of the program in another folder, and Windows looks for the libraries of
/// a program in the folder of that program (ADR 0015).
#[cfg_attr(not(windows), allow(dead_code))]
pub(super) fn copy_libraries(from: &Path, to: &Path) -> io::Result<()> {
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let name = entry.file_name();
        let is_library = Path::new(&name)
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("dll"));
        if is_library && entry.file_type()?.is_file() {
            fs::copy(entry.path(), to.join(&name))?;
        }
    }
    Ok(())
}

fn remove_any(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Delete what an earlier install left: the staging folder, with the
/// replaced entries. A file that is still in use stays until a later start.
pub(super) fn clean(install: &Path) {
    let _ = remove_any(&install.join(STAGING_DIR));
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    const BUILD: &str = "0.1.0.r400.gabcdef1";

    fn scratch(label: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "thinwire-winapply-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn archive(dir: &Path, entries: &[(&str, &[u8])]) -> PathBuf {
        let mut raw = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut raw);
            for (name, bytes) in entries {
                let mut header = tar::Header::new_gnu();
                if name.ends_with('/') {
                    header.set_entry_type(tar::EntryType::Directory);
                    header.set_size(0);
                } else {
                    header.set_entry_type(tar::EntryType::Regular);
                    header.set_size(bytes.len() as u64);
                }
                header.set_mode(0o755);
                header.set_path(name).expect("path");
                header.set_cksum();
                builder.append(&header, *bytes).expect("entry");
            }
            builder.finish().expect("tar");
        }
        let path = dir.join("archive.tar.gz");
        let mut gz = flate2::write::GzEncoder::new(
            File::create(&path).expect("archive"),
            flate2::Compression::fast(),
        );
        gz.write_all(&raw).expect("gzip");
        gz.finish().expect("gzip finish");
        path
    }

    fn full(build: &[u8]) -> Vec<(&'static str, Vec<u8>)> {
        vec![
            ("./", Vec::new()),
            ("./thinwire.exe", b"new app".to_vec()),
            ("./thinwire-whatsapp-helper.exe", b"new wa".to_vec()),
            ("./thinwire-signal-helper.exe", b"new signal".to_vec()),
            ("./BUILD_ID", build.to_vec()),
            ("./LICENSE", b"MIT".to_vec()),
            ("./THIRD_PARTY_NOTICES/", Vec::new()),
            ("./THIRD_PARTY_NOTICES/a.txt", b"new notice".to_vec()),
        ]
    }

    fn pack(dir: &Path, entries: &[(&'static str, Vec<u8>)]) -> PathBuf {
        let borrowed: Vec<(&str, &[u8])> = entries
            .iter()
            .map(|(name, bytes)| (*name, bytes.as_slice()))
            .collect();
        archive(dir, &borrowed)
    }

    #[test]
    fn a_full_archive_unpacks_and_replaces_the_installed_files() {
        let dir = scratch("full");
        let install = dir.join("install");
        fs::create_dir_all(install.join("THIRD_PARTY_NOTICES")).expect("install");
        fs::write(install.join("thinwire.exe"), b"old app").expect("old");
        fs::write(install.join("THIRD_PARTY_NOTICES/a.txt"), b"old notice").expect("old");
        fs::write(install.join("settings-kept.txt"), b"keep").expect("keep");
        fs::write(install.join("notes.old"), b"user file").expect("user file");
        let staged = install.join(STAGING_DIR).join(BUILD);
        let archive = pack(&dir, &full(format!("{BUILD}\n").as_bytes()));
        unpack(&archive, &staged, BUILD).expect("unpack");
        swap(&staged, &install).expect("swap");
        assert_eq!(
            fs::read(install.join("thinwire.exe")).expect("app"),
            b"new app"
        );
        let previous = install.join(STAGING_DIR).join(PREVIOUS_DIR);
        assert_eq!(
            fs::read(previous.join("thinwire.exe")).expect("old app"),
            b"old app"
        );
        assert_eq!(
            fs::read(install.join("THIRD_PARTY_NOTICES/a.txt")).expect("notice"),
            b"new notice"
        );
        assert_eq!(
            fs::read(install.join("settings-kept.txt")).expect("kept"),
            b"keep"
        );
        clean(&install);
        assert!(!install.join(STAGING_DIR).exists());
        // A file of the user in the same folder stays.
        assert_eq!(
            fs::read(install.join("notes.old")).expect("user"),
            b"user file"
        );
        assert_eq!(
            fs::read(install.join("thinwire.exe")).expect("app"),
            b"new app"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn an_archive_of_another_build_or_with_a_missing_file_is_refused() {
        let dir = scratch("refused");
        let staged = dir.join("staged");
        let other = pack(&dir, &full(b"0.1.0.r1.g0000000"));
        assert_eq!(unpack(&other, &staged, BUILD), Err(BAD_SIGNATURE));
        assert!(!staged.exists());
        let mut entries = full(BUILD.as_bytes());
        entries.retain(|(name, _)| *name != "./thinwire-signal-helper.exe");
        let missing = pack(&dir, &entries);
        assert_eq!(unpack(&missing, &staged, BUILD), Err(BAD_SIGNATURE));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn the_installer_copy_gets_each_library_and_nothing_else() {
        let dir = scratch("libraries");
        let install = dir.join("install");
        let staging = install.join(STAGING_DIR);
        fs::create_dir_all(install.join("gstreamer-1.0")).expect("install");
        fs::create_dir_all(&staging).expect("staging");
        fs::write(install.join("thinwire.exe"), b"app").expect("app");
        fs::write(install.join("gstreamer-1.0-0.dll"), b"new").expect("library");
        fs::write(install.join("GLIB-2.0-0.DLL"), b"glib").expect("library");
        fs::write(install.join("gstreamer-1.0/gstapp.dll"), b"plugin").expect("plugin");
        // An earlier install that did not finish left an old copy.
        fs::write(staging.join("gstreamer-1.0-0.dll"), b"old").expect("stale");
        copy_libraries(&install, &staging).expect("copy");
        let mut names: Vec<_> = fs::read_dir(&staging)
            .expect("staging")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        names.sort();
        assert_eq!(names, ["GLIB-2.0-0.DLL", "gstreamer-1.0-0.dll"]);
        assert_eq!(
            fs::read(staging.join("gstreamer-1.0-0.dll")).expect("copy"),
            b"new"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_member_that_leaves_the_folder_is_refused() {
        assert_eq!(member(Path::new("../evil.exe")), Err(BAD_SIGNATURE));
        assert_eq!(member(Path::new("/evil.exe")), Err(BAD_SIGNATURE));
        assert_eq!(member(Path::new(".thinwire-update/x")), Err(BAD_SIGNATURE));
        assert_eq!(member(Path::new("./")), Ok(None));
        assert_eq!(
            member(Path::new("./THIRD_PARTY_NOTICES/a.txt")),
            Ok(Some(PathBuf::from("THIRD_PARTY_NOTICES/a.txt")))
        );
    }

    #[test]
    fn a_failed_swap_puts_every_installed_file_back() {
        let dir = scratch("undo");
        let install = dir.join("install");
        let staged = dir.join("staged");
        fs::create_dir_all(&install).expect("install");
        fs::create_dir_all(staged.join("b")).expect("staged");
        fs::write(install.join("a.exe"), b"old a").expect("old a");
        fs::write(install.join("c.exe"), b"old c").expect("old c");
        fs::write(staged.join("a.exe"), b"new a").expect("new a");
        fs::write(staged.join("b/x"), b"new b").expect("new b");
        fs::write(staged.join("c.exe"), b"new c").expect("new c");
        // The new "c.exe" cannot go in: a file that is in use, for example.
        let mut rename = |from: &Path, to: &Path| {
            if from == staged.join("c.exe") {
                return Err(io::Error::other("in use"));
            }
            fs::rename(from, to)
        };
        assert!(swap_with(&staged, &install, &mut rename).is_err());
        assert_eq!(fs::read(install.join("a.exe")).expect("a"), b"old a");
        assert_eq!(fs::read(install.join("c.exe")).expect("c"), b"old c");
        assert!(!install.join("b").exists());
        let previous = install.join(STAGING_DIR).join(PREVIOUS_DIR);
        assert!(!previous.join("a.exe").exists());
        assert!(!previous.join("c.exe").exists());
        assert_eq!(fs::read(staged.join("a.exe")).expect("staged a"), b"new a");
        assert_eq!(fs::read(staged.join("b/x")).expect("staged b"), b"new b");
        let _ = fs::remove_dir_all(dir);
    }
}
