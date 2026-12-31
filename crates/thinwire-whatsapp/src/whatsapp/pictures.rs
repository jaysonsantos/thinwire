// SPDX-License-Identifier: AGPL-3.0-only
//! The small profile pictures that the helper keeps between runs.
//!
//! A picture goes to the chat cache (`inbox.sqlite`), which has the same
//! encryption and the same end as the chat list. WhatsApp gives each picture
//! an id. The helper sends that id back at the next check, so a picture that
//! did not change does not download again.

use std::collections::HashMap;
use std::fmt;

/// The most pictures that the helper keeps. The picture with the oldest
/// check goes first: a chat or a person in use is checked again each day.
pub(super) const PICTURES: usize = 2000;

/// A saved picture is good for this time with no question to WhatsApp.
pub(super) const CHECK_EVERY_MS: i64 = 24 * 60 * 60 * 1000;

/// One small JPEG and what the next check needs.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct SavedPicture {
    /// The id that WhatsApp gave the picture.
    pub id: String,
    pub bytes: Vec<u8>,
    /// Unix milliseconds of the last answer of WhatsApp. 0: check again.
    pub checked: i64,
}

impl fmt::Debug for SavedPicture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SavedPicture")
            .field("len", &self.bytes.len())
            .finish_non_exhaustive()
    }
}

/// What the disk holds of one picture: the version of its bytes and the time
/// of its check.
pub(super) type PictureMark = (u64, i64);

/// What changed since the last save.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct PictureChanges {
    pub changed: Vec<(String, PictureMark, SavedPicture)>,
    pub removed: Vec<String>,
}

impl PictureChanges {
    pub(super) fn is_empty(&self) -> bool {
        self.changed.is_empty() && self.removed.is_empty()
    }

    /// The disk took these changes.
    pub(super) fn apply(&self, saved: &mut HashMap<String, PictureMark>) {
        for (jid, mark, _) in &self.changed {
            saved.insert(jid.clone(), *mark);
        }
        for jid in &self.removed {
            saved.remove(jid);
        }
    }
}

/// The pictures of chats and group senders, by JID.
#[derive(Default)]
pub(super) struct Pictures {
    entries: HashMap<String, (u64, SavedPicture)>,
    /// The version of the newest bytes. Each picture gets its own.
    version: u64,
}

impl fmt::Debug for Pictures {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pictures")
            .field("len", &self.entries.len())
            .finish_non_exhaustive()
    }
}

impl Pictures {
    /// The picture of `jid` and the version of its bytes.
    pub(super) fn get(&self, jid: &str) -> Option<(u64, &SavedPicture)> {
        self.entries
            .get(jid)
            .map(|(version, picture)| (*version, picture))
    }

    /// Keep `picture`. Over the limit, the oldest check goes.
    pub(super) fn put(&mut self, jid: &str, picture: SavedPicture) {
        self.version += 1;
        self.entries.insert(jid.to_owned(), (self.version, picture));
        while self.entries.len() > PICTURES {
            let oldest = self
                .entries
                .iter()
                .filter(|(key, _)| *key != jid)
                .min_by_key(|(_, (version, picture))| (picture.checked, *version))
                .map(|(key, _)| key.clone());
            let Some(oldest) = oldest else {
                return;
            };
            self.entries.remove(&oldest);
        }
    }

    /// WhatsApp said at `now` that the picture is still the same. A time of
    /// 0 asks for a check at the next use.
    pub(super) fn set_checked(&mut self, jid: &str, now: i64) {
        if let Some((_, picture)) = self.entries.get_mut(jid) {
            picture.checked = now;
        }
    }

    pub(super) fn remove(&mut self, jid: &str) {
        self.entries.remove(jid);
    }

    pub(super) fn changes(&self, saved: &HashMap<String, PictureMark>) -> PictureChanges {
        PictureChanges {
            changed: self
                .entries
                .iter()
                .map(|(jid, (version, picture))| (jid, (*version, picture.checked), picture))
                .filter(|(jid, mark, _)| saved.get(*jid) != Some(mark))
                .map(|(jid, mark, picture)| (jid.clone(), mark, picture.clone()))
                .collect(),
            removed: saved
                .keys()
                .filter(|jid| !self.entries.contains_key(*jid))
                .cloned()
                .collect(),
        }
    }

    /// Load the pictures of the disk. A picture that is here already stays.
    /// Returns the marks of what the disk holds.
    pub(super) fn restore(
        &mut self,
        saved: Vec<(String, SavedPicture)>,
    ) -> HashMap<String, PictureMark> {
        let mut marks = HashMap::new();
        for (jid, picture) in saved {
            // Version 0 is on no picture: the next save writes the row.
            marks.insert(jid.clone(), (0, 0));
            if picture.bytes.is_empty() || self.entries.contains_key(&jid) {
                continue;
            }
            let checked = picture.checked;
            self.put(&jid, picture);
            marks.insert(jid, (self.version, checked));
        }
        marks
    }
}

/// `checked` is a day old or more. A clock that went back also checks.
pub(super) fn is_due(checked: i64, now: i64) -> bool {
    !(0..CHECK_EVERY_MS).contains(&now.saturating_sub(checked))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picture(checked: i64) -> SavedPicture {
        SavedPicture {
            id: "7".into(),
            bytes: vec![1, 2, 3],
            checked,
        }
    }

    #[test]
    fn a_picture_is_good_for_one_day() {
        assert!(!is_due(1000, 1000));
        assert!(!is_due(1000, 999 + CHECK_EVERY_MS));
        assert!(is_due(1000, 1000 + CHECK_EVERY_MS));
        assert!(is_due(1000, 999), "the clock went back");
        assert!(is_due(0, 1_800_000_000_000), "a changed picture");
    }

    /// The limit drops the picture with the oldest check, and the disk
    /// drops it too.
    #[test]
    fn the_oldest_check_goes_over_the_limit() {
        let mut pictures = Pictures::default();
        for n in 0..PICTURES {
            let checked = 1000 + i64::try_from(n).expect("small");
            pictures.put(&format!("{n}@lid"), picture(checked));
        }
        let mut saved = HashMap::new();
        pictures.changes(&saved).apply(&mut saved);
        assert_eq!(saved.len(), PICTURES);
        pictures.set_checked("0@lid", 9000);
        pictures.put("new@lid", picture(1));
        assert!(pictures.get("new@lid").is_some(), "the new one stays");
        assert!(pictures.get("0@lid").is_some(), "checked again");
        assert!(pictures.get("1@lid").is_none());
        assert_eq!(pictures.changes(&saved).removed, vec!["1@lid".to_string()]);
    }

    /// A check writes the new time and does not make a new version, so the
    /// window does not get the same picture again.
    #[test]
    fn a_check_changes_the_disk_and_not_the_version() {
        let mut pictures = Pictures::default();
        let mut saved = pictures.restore(vec![("1@lid".into(), picture(5))]);
        assert!(pictures.changes(&saved).is_empty());
        let version = pictures.get("1@lid").expect("picture").0;
        pictures.set_checked("1@lid", 9);
        assert_eq!(pictures.get("1@lid").expect("picture").0, version);
        let changes = pictures.changes(&saved);
        assert_eq!(changes.changed.len(), 1);
        changes.apply(&mut saved);
        assert!(pictures.changes(&saved).is_empty());
    }

    #[test]
    fn debug_shows_no_id_and_no_bytes() {
        let mut pictures = Pictures::default();
        pictures.put("223853863252019@lid", picture(5));
        let shown = format!("{pictures:?} {:?}", picture(5));
        assert!(!shown.contains("2238") && !shown.contains('7'), "{shown}");
    }
}
