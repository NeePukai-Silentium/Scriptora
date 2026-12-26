//! Where a window keeps its tabs and drafts. Every open window has a file of its own (`session.json`,
//! `session-2.json`…), so two windows never write over each other's drafts. What a window that is gone left behind
//! (Windows was turned off) is taken over by the next one that opens.

use std::fs::{File, OpenOptions};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

const MOST: usize = 64;
const DELETE_ON_CLOSE: u32 = 0x0400_0000;

pub struct Slot {
    pub path: PathBuf,
    /// Held while the window is open, gone with it however it ends.
    _lock: File,
}

fn lock(dir: &Path, index: usize) -> Option<Slot> {
    let name = if index == 1 { "session".to_owned() } else { format!("session-{index}") };
    let lock = OpenOptions::new().write(true).create(true).truncate(false).share_mode(0).custom_flags(DELETE_ON_CLOSE).open(dir.join(format!("{name}.lock"))).ok()?;
    Some(Slot { path: dir.join(format!("{name}.json")), _lock: lock })
}

/// The first free file of `dir`, and the files left by windows that are gone.
pub fn take(dir: &Path) -> (Option<Slot>, Vec<Slot>) {
    let _ = std::fs::create_dir_all(dir);
    let mut own = None;
    let mut left = Vec::new();
    for index in 1..=MOST {
        if own.is_some() && !dir.join(format!("session-{index}.json")).exists() {
            continue;
        }
        let Some(slot) = lock(dir, index) else { continue };
        if own.is_none() { own = Some(slot) } else { left.push(slot) }
    }
    (own, left)
}

/// The first free file of `dir` with nothing in it: for a tab that gets a window of its own.
pub fn take_empty(dir: &Path, empty: impl Fn(&Path) -> bool) -> Option<Slot> {
    let _ = std::fs::create_dir_all(dir);
    (1..=MOST).filter_map(|index| lock(dir, index)).find(|slot| !slot.path.exists() || empty(&slot.path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_have_their_own_files_and_the_left_ones_are_found() {
        let dir = std::env::temp_dir().join(format!("scriptora-slots-{}", std::process::id()));
        let (first, left) = take(&dir);
        let first = first.unwrap();
        assert!(first.path.ends_with("session.json") && left.is_empty());
        let (second, _) = take(&dir);
        let second = second.unwrap();
        assert!(second.path.ends_with("session-2.json"));
        std::fs::write(&second.path, "{}").unwrap();
        // The second window is still open: nobody takes its file.
        drop(first);
        let (third, left) = take(&dir);
        assert!(third.unwrap().path.ends_with("session.json") && left.is_empty());
        // It is gone: its file is found.
        drop(second);
        let (_own, left) = take(&dir);
        assert_eq!(left.len(), 1);
        drop((_own, left));
        // What a window left is not for a tab carried out of another one.
        let own = take_empty(&dir, |path| std::fs::read(path).is_ok_and(|text| text.is_empty())).unwrap();
        assert!(own.path.ends_with("session.json"));
        std::fs::write(&own.path, "{}").unwrap();
        drop(own);
        assert!(take_empty(&dir, |_| false).unwrap().path.ends_with("session-3.json"));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
