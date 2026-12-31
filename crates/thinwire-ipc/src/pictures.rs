//! The pictures of a Telegram video call, between the app and its helper
//! (ADR 0020).
//!
//! Both processes read and write one file of the user, at fixed places. On
//! Linux it is in `XDG_RUNTIME_DIR`, which is memory and no disk. The pipe
//! only says the number of a new picture. The helper removes the name of the
//! file as soon as it is open, so nothing stays after the call.
//!
//! Each direction has [`SLOTS`] places, used in turn. A reader that is too
//! late finds a newer number in the place, and it skips that picture.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const SLOTS: u64 = 4;
/// Number, width, height, and quarter turns.
const HEADER: usize = 32;
/// A picture of 1920 x 1088 in I420. A larger one does not cross.
const MAX_BYTES: usize = 1920 * 1088 * 3 / 2;
const SLOT: u64 = (HEADER + MAX_BYTES) as u64;
const MAX_SIDE: u32 = 4096;

/// One picture in I420, with no padding: Y, then U, then V.
#[derive(Clone, PartialEq, Eq)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    /// Quarter turns clockwise that make it upright, 0 to 3.
    pub turns: u8,
    pub data: Vec<u8>,
}

impl std::fmt::Debug for Picture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Picture({}x{})", self.width, self.height)
    }
}

/// The bytes of a picture of this size. `None`: it has no size, or it is
/// too large.
#[must_use]
pub fn picture_bytes(width: u32, height: u32) -> Option<usize> {
    if width == 0 || height == 0 || width > MAX_SIDE || height > MAX_SIDE {
        return None;
    }
    let (width, height) = (width as usize, height as usize);
    let bytes = width * height + 2 * width.div_ceil(2) * height.div_ceil(2);
    (bytes <= MAX_BYTES).then_some(bytes)
}

/// One end of the file. The two ends write in different halves.
pub struct PictureLink {
    file: File,
    is_app: bool,
    last: AtomicU64,
    /// The name to remove at the end, for a helper that never opened it.
    name: Option<PathBuf>,
}

impl Drop for PictureLink {
    fn drop(&mut self) {
        if let Some(name) = &self.name {
            let _ = std::fs::remove_file(name);
        }
    }
}

impl PictureLink {
    /// The end of the app. The helper gets the path.
    ///
    /// # Errors
    ///
    /// The file cannot be made.
    pub fn create() -> io::Result<(Self, PathBuf)> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let folder = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|folder| folder.is_absolute() && folder.is_dir())
            .unwrap_or_else(std::env::temp_dir);
        let time = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |time| time.as_nanos());
        let path = folder.join(format!(
            "thinwire-call-{}-{}-{time}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let mut options = OpenOptions::new();
        // `create_new` follows no link and takes no file of another program.
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let link = Self::new(options.open(&path)?, Some(path.clone()));
        Ok((link, path))
    }

    /// The end of the helper. The name of the file goes away.
    ///
    /// # Errors
    ///
    /// The file cannot be opened.
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(true).open(path);
        // An open file cannot lose its name on each OS. The app tries too.
        let _ = std::fs::remove_file(path);
        Ok(Self::new(file?, None))
    }

    fn new(file: File, name: Option<PathBuf>) -> Self {
        Self {
            file,
            is_app: name.is_some(),
            last: AtomicU64::new(0),
            name,
        }
    }

    fn place(number: u64, from_app: bool) -> u64 {
        let half = if from_app { 0 } else { SLOTS };
        (half + number % SLOTS) * SLOT
    }

    /// Give a picture to the other end. The result is its number. One
    /// writer at a time.
    ///
    /// # Errors
    ///
    /// The size and the data do not fit, or the file refuses the bytes.
    pub fn write(&self, width: u32, height: u32, turns: u8, data: &[u8]) -> io::Result<u64> {
        if picture_bytes(width, height) != Some(data.len()) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let number = self.last.fetch_add(1, Ordering::Relaxed) + 1;
        let place = Self::place(number, self.is_app);
        // With no number, a reader that is here now sees that it changes.
        write_at(&self.file, &[0; HEADER], place)?;
        write_at(&self.file, data, place + HEADER as u64)?;
        let mut header = [0; HEADER];
        header[..8].copy_from_slice(&number.to_le_bytes());
        header[8..12].copy_from_slice(&width.to_le_bytes());
        header[12..16].copy_from_slice(&height.to_le_bytes());
        header[16] = turns % 4;
        write_at(&self.file, &header, place)?;
        Ok(number)
    }

    /// The picture `number` of the other end. `None`: a newer one took its
    /// place, or it is not good.
    #[must_use]
    pub fn read(&self, number: u64) -> Option<Picture> {
        let place = Self::place(number, !self.is_app);
        let mut header = [0; HEADER];
        read_at(&self.file, &mut header, place).ok()?;
        let word = |at: usize| Some(u32::from_le_bytes(header.get(at..at + 4)?.try_into().ok()?));
        if number == 0 || header[..8] != number.to_le_bytes() {
            return None;
        }
        let (width, height) = (word(8)?, word(12)?);
        let mut data = vec![0; picture_bytes(width, height)?];
        read_at(&self.file, &mut data, place + HEADER as u64).ok()?;
        let mut after = [0; HEADER];
        read_at(&self.file, &mut after, place).ok()?;
        (after == header).then_some(Picture {
            width,
            height,
            turns: header[16] % 4,
            data,
        })
    }
}

impl std::fmt::Debug for PictureLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PictureLink")
    }
}

#[cfg(unix)]
fn write_at(file: &File, bytes: &[u8], place: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(file, bytes, place)
}

#[cfg(unix)]
fn read_at(file: &File, bytes: &mut [u8], place: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, bytes, place)
}

#[cfg(windows)]
fn write_at(file: &File, mut bytes: &[u8], mut place: u64) -> io::Result<()> {
    while !bytes.is_empty() {
        let done = std::os::windows::fs::FileExt::seek_write(file, bytes, place)?;
        if done == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        bytes = &bytes[done..];
        place += done as u64;
    }
    Ok(())
}

#[cfg(windows)]
fn read_at(file: &File, mut bytes: &mut [u8], mut place: u64) -> io::Result<()> {
    while !bytes.is_empty() {
        let done = std::os::windows::fs::FileExt::seek_read(file, bytes, place)?;
        if done == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        bytes = &mut bytes[done..];
        place += done as u64;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_cross_both_ways_and_an_old_one_is_gone() {
        let (app, path) = PictureLink::create().expect("create");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).expect("file").permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let helper = PictureLink::open(&path).expect("open");
        #[cfg(unix)]
        assert!(!path.exists(), "no name stays");

        let one = vec![1; picture_bytes(5, 3).expect("size")];
        let first = app.write(5, 3, 5, &one).expect("write");
        assert_eq!(app.read(first), None, "the halves are apart");
        let seen = helper.read(first).expect("picture");
        assert_eq!((seen.width, seen.height, seen.turns), (5, 3, 1));
        assert_eq!(seen.data, one);
        let back = helper.write(5, 3, 0, &one).expect("write");
        assert!(app.read(back).is_some());

        for _ in 0..SLOTS {
            app.write(5, 3, 0, &one).expect("write");
        }
        assert_eq!(helper.read(first), None, "a newer picture has its place");
        assert_eq!(helper.read(0), None);
    }

    /// A call can end before its helper opens the file.
    #[test]
    fn the_app_leaves_no_file_behind() {
        let (app, path) = PictureLink::create().expect("create");
        assert!(path.exists());
        drop(app);
        assert!(!path.exists());
    }

    #[test]
    fn a_picture_with_a_wrong_size_does_not_cross() {
        let (app, path) = PictureLink::create().expect("create");
        drop(PictureLink::open(&path));
        assert!(app.write(4, 4, 0, &[0; 3]).is_err());
        assert_eq!(picture_bytes(4096, 4096), None);
        assert_eq!(picture_bytes(0, 4), None);
        assert_eq!(picture_bytes(640, 480), Some(460_800));
    }
}
