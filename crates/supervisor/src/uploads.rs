//! Files uploaded to the session, written to the uploads directory in the agent's home as the runtime sends them, each
//! in a directory of its own named by its upload id (`uploads/<id>/<name>`), so the path the runtime gave out is the
//! one it ends up at. The agent can change anything in its home, so every step is taken by handle from the directory
//! before it and never through a symlink (as `sealed` does), and a file being written is kept open from its first
//! piece to its last.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

use anyhow::{Context, anyhow, bail};
use base64::Engine;
use rustix::fs::{AtFlags, FileType, Mode, OFlags};
use rustix::io::Errno;
use sloppod_protocol::link::{FromSupervisor, UPLOADS_DIR, is_upload_file_name};
use uuid::Uuid;

use crate::sealed;

pub struct Uploads {
    home: PathBuf,
    dir: PathBuf,
    /// Files being written on this link, by upload.
    partial: HashMap<Uuid, Partial>,
    /// Uploads a piece of which failed, already answered: their later pieces are dropped.
    failed: HashSet<Uuid>,
}

/// A file part of which is written: the upload's own directory, and the file there, open.
struct Partial {
    dir: OwnedFd,
    file: std::fs::File,
    written: u64,
}

impl Partial {
    /// Takes away what was written; the runtime sends the file again from the start.
    fn discard(self, id: Uuid) {
        let _ = rustix::fs::unlinkat(&self.dir, part(id).as_str(), AtFlags::empty());
    }
}

/// A link that ends leaves no file half written: the runtime sends it again from the start on the next.
impl Drop for Uploads {
    fn drop(&mut self) {
        for (id, partial) in self.partial.drain() {
            partial.discard(id);
        }
    }
}

impl Uploads {
    pub fn new(home: &Path) -> Self {
        Self {
            home: home.to_path_buf(),
            dir: home.join(UPLOADS_DIR),
            partial: HashMap::new(),
            failed: HashSet::new(),
        }
    }

    /// Takes a piece of an upload; the answer to send, once the file is written or can't be.
    pub fn piece(
        &mut self,
        id: Uuid,
        name: &str,
        offset: u64,
        content_b64: &str,
        last: bool,
    ) -> Option<FromSupervisor> {
        if offset == 0 {
            self.failed.remove(&id);
        } else if self.failed.contains(&id) {
            return None;
        }
        let written = self.write(id, name, offset, content_b64, last);
        let (path, error) = match written {
            Ok(None) => return None,
            Ok(Some(path)) => (Some(path.display().to_string()), None),
            Err(e) => {
                if let Some(partial) = self.partial.remove(&id) {
                    partial.discard(id);
                }
                self.failed.insert(id);
                tracing::warn!(upload = %id, error = format!("{e:#}"), "writing an uploaded file");
                (None, Some(format!("{e:#}")))
            }
        };
        Some(FromSupervisor::UploadWritten { id, path, error })
    }

    /// The upload's own directory in the uploads directory, each made if it isn't there, by handle.
    fn open_dir(&self, id: Uuid) -> anyhow::Result<OwnedFd> {
        let mut at = sealed::open_path(&self.home).map_err(|e| anyhow!(e))?;
        let mut shown = self.home.clone();
        for name in [UPLOADS_DIR.to_owned(), id.to_string()] {
            shown.push(&name);
            match rustix::fs::mkdirat(&at, name.as_str(), Mode::from_raw_mode(0o755)) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(e) => bail!("making {}: {e}", shown.display()),
            }
            at = sealed::open_dir(&at, &name, &shown).map_err(|e| anyhow!(e))?;
        }
        Ok(at)
    }

    fn write(
        &mut self,
        id: Uuid,
        name: &str,
        offset: u64,
        content_b64: &str,
        last: bool,
    ) -> anyhow::Result<Option<PathBuf>> {
        if !is_upload_file_name(name) {
            bail!("{name:?} isn't a name an uploaded file can have");
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(content_b64)
            .context("a piece isn't base64")?;
        if offset == 0 {
            if let Some(earlier) = self.partial.remove(&id) {
                earlier.discard(id);
            }
            let dir = self.open_dir(id)?;
            // A part left from an earlier try goes: the file starts again, created afresh.
            match rustix::fs::unlinkat(&dir, part(id).as_str(), AtFlags::empty()) {
                Ok(()) | Err(Errno::NOENT) => {}
                Err(e) => bail!("clearing an earlier try: {e}"),
            }
            let file = open(
                &dir,
                &part(id),
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL,
            )?;
            self.partial.insert(
                id,
                Partial {
                    dir,
                    file,
                    written: 0,
                },
            );
        }
        let partial = match self.partial.get_mut(&id) {
            Some(partial) if partial.written == offset => partial,
            _ => bail!("a piece of the file is missing"),
        };
        partial.file.write_all(&bytes)?;
        partial.written += bytes.len() as u64;
        if !last {
            return Ok(None);
        }
        let partial = self.partial.remove(&id).expect("just found");
        let placed = partial
            .file
            .sync_all()
            .map_err(Into::into)
            .and_then(|()| place(&partial.dir, &part(id), name));
        if placed.is_err() {
            partial.discard(id);
        }
        placed?;
        Ok(Some(self.dir.join(id.to_string()).join(name)))
    }
}

/// Gives a written file `name` in its upload's directory, never replacing what's there. A file that's already there
/// with the same content is the same upload sent again: it stays where it is. Anything else at the name was put there
/// by someone else, and isn't replaced.
fn place(dir: &OwnedFd, part: &str, name: &str) -> anyhow::Result<()> {
    // A link fails rather than replace what has the name, whatever it is, a symlink put there included.
    match rustix::fs::linkat(dir, part, dir, name, AtFlags::empty()) {
        Ok(()) => {}
        Err(Errno::EXIST) if same_content(dir, part, name)? => {}
        Err(Errno::EXIST) => {
            bail!("something else is at {name} in the upload's directory; not replacing it")
        }
        Err(e) => bail!("naming the file {name}: {e}"),
    }
    rustix::fs::unlinkat(dir, part, AtFlags::empty())?;
    Ok(())
}

/// The name a file has in its directory while it's written.
fn part(id: Uuid) -> String {
    format!(".{id}.part")
}

/// Opens `name` in `dir`, never through a symlink.
fn open(dir: &OwnedFd, name: &str, flags: OFlags) -> anyhow::Result<std::fs::File> {
    let fd = rustix::fs::openat(
        dir,
        name,
        flags | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o644),
    )
    .with_context(|| format!("opening {name}"))?;
    Ok(fd.into())
}

/// Whether `other` in `dir` is a plain file with what `part` has.
fn same_content(dir: &OwnedFd, part: &str, other: &str) -> anyhow::Result<bool> {
    let stat = rustix::fs::statat(dir, other, AtFlags::SYMLINK_NOFOLLOW)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Ok(false);
    }
    let read = |name: &str| -> anyhow::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        open(dir, name, OFlags::RDONLY | OFlags::NONBLOCK)?.read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    let mine = read(part)?;
    Ok(stat.st_size as usize == mine.len() && read(other)? == mine)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("sloppod-uploads-{name}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn b64(bytes: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    fn written(answer: Option<FromSupervisor>) -> Result<PathBuf, String> {
        match answer {
            Some(FromSupervisor::UploadWritten {
                path: Some(path), ..
            }) => Ok(PathBuf::from(path)),
            Some(FromSupervisor::UploadWritten {
                error: Some(error), ..
            }) => Err(error),
            other => panic!("not an answer: {other:?}"),
        }
    }

    fn upload(
        uploads: &mut Uploads,
        id: Uuid,
        name: &str,
        content: &[u8],
    ) -> Result<PathBuf, String> {
        written(uploads.piece(id, name, 0, &b64(content), true))
    }

    fn at(home: &Path, id: Uuid, name: &str) -> PathBuf {
        home.join(format!("uploads/{id}/{name}"))
    }

    #[test]
    fn a_file_in_pieces_is_written_once_all_of_it_is_in() {
        let home = home("pieces");
        let mut uploads = Uploads::new(&home);
        let id = Uuid::new_v4();
        assert!(
            uploads
                .piece(id, "notes.txt", 0, &b64(b"hello "), false)
                .is_none()
        );
        assert!(
            !at(&home, id, "notes.txt").exists(),
            "not before the last piece"
        );
        let path = written(uploads.piece(id, "notes.txt", 6, &b64(b"world"), true)).unwrap();
        assert_eq!(path, at(&home, id, "notes.txt"));
        assert_eq!(std::fs::read(&path).unwrap(), b"hello world");
        // Nothing of it is left half-written.
        let left: Vec<_> = std::fs::read_dir(home.join(format!("uploads/{id}")))
            .unwrap()
            .collect();
        assert_eq!(left.len(), 1);
    }

    #[test]
    fn each_upload_has_its_own_directory_and_the_same_file_again_stays_put() {
        let home = home("own");
        let mut uploads = Uploads::new(&home);
        let (one, two) = (Uuid::new_v4(), Uuid::new_v4());
        let first = upload(&mut uploads, one, "report.pdf", b"one").unwrap();
        let second = upload(&mut uploads, two, "report.pdf", b"two").unwrap();
        assert_eq!(first, at(&home, one, "report.pdf"));
        assert_eq!(second, at(&home, two, "report.pdf"));
        assert_eq!(std::fs::read(&first).unwrap(), b"one");
        assert_eq!(std::fs::read(&second).unwrap(), b"two");
        // Sent again after its answer was lost: the same file, not a copy of it.
        let again = upload(&mut uploads, one, "report.pdf", b"one").unwrap();
        assert_eq!(again, first);
        // Something else put at its path isn't replaced.
        std::fs::write(at(&home, two, "data"), b"theirs").unwrap();
        assert!(upload(&mut uploads, two, "data", b"mine").is_err());
        assert_eq!(std::fs::read(at(&home, two, "data")).unwrap(), b"theirs");
    }

    #[test]
    fn a_name_that_reaches_outside_the_directory_is_refused() {
        let home = home("outside");
        let mut uploads = Uploads::new(&home);
        for name in [
            "../escaped",
            "../../etc/passwd",
            "a/b",
            "/abs",
            "..",
            ".hidden",
            "",
            "x\0y",
        ] {
            let refused = upload(&mut uploads, Uuid::new_v4(), name, b"x");
            assert!(refused.is_err(), "{name:?}");
        }
        assert!(!home.join("escaped").exists());
        assert!(!home.join("uploads/escaped").exists());
    }

    #[test]
    fn a_missing_piece_fails_the_upload_once() {
        let home = home("missing");
        let mut uploads = Uploads::new(&home);
        let id = Uuid::new_v4();
        assert!(uploads.piece(id, "x.bin", 0, &b64(b"abc"), false).is_none());
        assert!(written(uploads.piece(id, "x.bin", 10, &b64(b"def"), false)).is_err());
        // Its later pieces are dropped, not answered again.
        assert!(uploads.piece(id, "x.bin", 13, &b64(b"ghi"), true).is_none());
        assert!(!at(&home, id, "x.bin").exists());
        assert!(!at(&home, id, &format!(".{id}.part")).exists());
    }

    #[test]
    fn a_link_that_ends_leaves_no_file_half_written() {
        let home = home("ends");
        let id = Uuid::new_v4();
        {
            let mut uploads = Uploads::new(&home);
            assert!(uploads.piece(id, "x.bin", 0, &b64(b"abc"), false).is_none());
            assert!(at(&home, id, &format!(".{id}.part")).exists());
        }
        assert!(!at(&home, id, &format!(".{id}.part")).exists());
        // The next link starts it again.
        let mut uploads = Uploads::new(&home);
        assert_eq!(
            upload(&mut uploads, id, "x.bin", b"abcdef").unwrap(),
            at(&home, id, "x.bin")
        );
    }

    #[test]
    fn nothing_is_written_through_a_symlink() {
        // The uploads directory itself a symlink elsewhere: refused.
        let first = home("linked-dir");
        let elsewhere = first.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, first.join("uploads")).unwrap();
        let mut uploads = Uploads::new(&first);
        assert!(upload(&mut uploads, Uuid::new_v4(), "x.txt", b"x").is_err());
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);

        // A symlink at the upload's directory, at the name, or at the file being written: none is followed or
        // replaced.
        let home = home("linked-file");
        let target = home.join("target");
        std::fs::write(&target, b"keep").unwrap();
        let linked_dir = Uuid::new_v4();
        std::fs::create_dir_all(home.join("uploads")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, home.join(format!("uploads/{linked_dir}"))).unwrap();
        let mut uploads = Uploads::new(&home);
        assert!(upload(&mut uploads, linked_dir, "x.txt", b"x").is_err());
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);

        let id = Uuid::new_v4();
        std::fs::create_dir_all(home.join(format!("uploads/{id}"))).unwrap();
        std::os::unix::fs::symlink(&target, at(&home, id, &format!(".{id}.part"))).unwrap();
        let written = upload(&mut uploads, id, "report.pdf", b"new").unwrap();
        assert_eq!(std::fs::read(&written).unwrap(), b"new");
        assert_eq!(std::fs::read(&target).unwrap(), b"keep");

        let named = Uuid::new_v4();
        std::fs::create_dir_all(home.join(format!("uploads/{named}"))).unwrap();
        std::os::unix::fs::symlink(&target, at(&home, named, "report.pdf")).unwrap();
        assert!(upload(&mut uploads, named, "report.pdf", b"new").is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"keep");
    }
}
