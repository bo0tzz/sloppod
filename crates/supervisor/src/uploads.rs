//! Files uploaded to the session, written to the uploads directory in the agent's home as the runtime sends them. The
//! agent can change anything in its home, so every step is taken by handle from the directory before it and never
//! through a symlink (as `sealed` does): the uploads directory, the file being written and the name it's given.

use std::collections::HashSet;
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

use anyhow::{Context, anyhow, bail};
use base64::Engine;
use rustix::fs::{AtFlags, FileType, Mode, OFlags};
use rustix::io::Errno;
use sloppod_protocol::link::{
    FromSupervisor, UPLOADS_DIR, is_upload_file_name, numbered_upload_name,
};
use uuid::Uuid;

use crate::sealed;

pub struct Uploads {
    home: PathBuf,
    dir: PathBuf,
    /// Uploads a piece of which failed, already answered: their later pieces are dropped.
    failed: HashSet<Uuid>,
}

impl Uploads {
    pub fn new(home: &Path) -> Self {
        Self {
            home: home.to_path_buf(),
            dir: home.join(UPLOADS_DIR),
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
                if let Ok(dir) = self.open_dir() {
                    let _ = rustix::fs::unlinkat(&dir, part(id).as_str(), AtFlags::empty());
                }
                self.failed.insert(id);
                tracing::warn!(upload = %id, error = format!("{e:#}"), "writing an uploaded file");
                (None, Some(format!("{e:#}")))
            }
        };
        Some(FromSupervisor::UploadWritten { id, path, error })
    }

    /// The uploads directory, made if it isn't there, by handle.
    fn open_dir(&self) -> anyhow::Result<OwnedFd> {
        let home = sealed::open_path(&self.home).map_err(|e| anyhow!(e))?;
        match rustix::fs::mkdirat(&home, UPLOADS_DIR, Mode::from_raw_mode(0o755)) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(e) => bail!("making the uploads directory: {e}"),
        }
        sealed::open_dir(&home, UPLOADS_DIR, &self.dir).map_err(|e| anyhow!(e))
    }

    fn write(
        &self,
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
        let dir = self.open_dir()?;
        let part = part(id);
        let mut file = if offset == 0 {
            // A part left from an earlier try goes: the file starts again, created afresh.
            match rustix::fs::unlinkat(&dir, part.as_str(), AtFlags::empty()) {
                Ok(()) | Err(Errno::NOENT) => {}
                Err(e) => bail!("clearing an earlier try: {e}"),
            }
            open(&dir, &part, OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL)?
        } else {
            let file = open(&dir, &part, OFlags::WRONLY | OFlags::APPEND)?;
            if file.metadata()?.len() != offset {
                bail!("a piece of the file is missing");
            }
            file
        };
        file.write_all(&bytes)?;
        if !last {
            return Ok(None);
        }
        file.sync_all()?;
        drop(file);
        self.place(&dir, &part, name).map(Some)
    }

    /// Gives a written file `name` in the directory, or a name made unique from it when another file has that one,
    /// never replacing what's there. A file that's already there with the same content is the same upload sent again:
    /// it stays where it is.
    fn place(&self, dir: &OwnedFd, part: &str, name: &str) -> anyhow::Result<PathBuf> {
        for n in 1..1000 {
            let candidate = numbered_upload_name(name, n);
            if !is_upload_file_name(&candidate) {
                bail!("{candidate:?} isn't a name an uploaded file can have");
            }
            // A link fails rather than replace what has the name, whatever it is, a symlink put there included.
            match rustix::fs::linkat(dir, part, dir, candidate.as_str(), AtFlags::empty()) {
                Ok(()) => {}
                Err(Errno::EXIST) if same_content(dir, part, &candidate)? => {}
                Err(Errno::EXIST) => continue,
                Err(e) => bail!("naming the file {candidate}: {e}"),
            }
            rustix::fs::unlinkat(dir, part, AtFlags::empty())?;
            return Ok(self.dir.join(candidate));
        }
        bail!("no free name for {name:?} in the uploads directory")
    }
}

/// The name a file has in the directory while it's written.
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
        open(dir, name, OFlags::RDONLY)?.read_to_end(&mut bytes)?;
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
            !home.join("uploads/notes.txt").exists(),
            "not before the last piece"
        );
        let path = written(uploads.piece(id, "notes.txt", 6, &b64(b"world"), true)).unwrap();
        assert_eq!(path, home.join("uploads/notes.txt"));
        assert_eq!(std::fs::read(&path).unwrap(), b"hello world");
        // Nothing of it is left half-written.
        let left: Vec<_> = std::fs::read_dir(home.join("uploads")).unwrap().collect();
        assert_eq!(left.len(), 1);
    }

    #[test]
    fn a_name_that_is_taken_is_made_unique_and_the_same_file_again_stays_put() {
        let home = home("unique");
        let mut uploads = Uploads::new(&home);
        let first = upload(&mut uploads, Uuid::new_v4(), "report.pdf", b"one").unwrap();
        let second = upload(&mut uploads, Uuid::new_v4(), "report.pdf", b"two").unwrap();
        let third = upload(&mut uploads, Uuid::new_v4(), "report.pdf", b"three").unwrap();
        assert_eq!(first, home.join("uploads/report.pdf"));
        assert_eq!(second, home.join("uploads/report-2.pdf"));
        assert_eq!(third, home.join("uploads/report-3.pdf"));
        assert_eq!(std::fs::read(&first).unwrap(), b"one");
        assert_eq!(std::fs::read(&second).unwrap(), b"two");
        // Sent again after its answer was lost: the same file, not a copy of it.
        let id = Uuid::new_v4();
        let once = upload(&mut uploads, id, "data", b"same").unwrap();
        let again = upload(&mut uploads, id, "data", b"same").unwrap();
        assert_eq!(once, again);
        assert_eq!(once, home.join("uploads/data"));
    }

    #[test]
    fn a_long_name_that_is_taken_is_made_unique_within_the_cap() {
        let home = home("long");
        let mut uploads = Uploads::new(&home);
        let name = sloppod_protocol::link::upload_file_name(&format!("{}.pdf", "r".repeat(300)));
        upload(&mut uploads, Uuid::new_v4(), &name, b"one").unwrap();
        let second = upload(&mut uploads, Uuid::new_v4(), &name, b"two").unwrap();
        let file_name = second.file_name().unwrap().to_str().unwrap();
        assert!(file_name.ends_with("-2.pdf"), "{file_name}");
        assert!(is_upload_file_name(file_name), "{file_name}");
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
        assert!(!home.parent().unwrap().join("escaped").exists());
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
        assert!(!home.join("uploads/x.bin").exists());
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

        // A symlink at the name, or at the file being written: neither is followed nor replaced.
        let home = home("linked-file");
        let target = home.join("target");
        std::fs::write(&target, b"keep").unwrap();
        std::fs::create_dir_all(home.join("uploads")).unwrap();
        std::os::unix::fs::symlink(&target, home.join("uploads/report.pdf")).unwrap();
        let id = Uuid::new_v4();
        std::os::unix::fs::symlink(&target, home.join(format!("uploads/.{id}.part"))).unwrap();
        let mut uploads = Uploads::new(&home);
        let written = upload(&mut uploads, id, "report.pdf", b"new").unwrap();
        assert_eq!(written, home.join("uploads/report-2.pdf"));
        assert_eq!(std::fs::read(&written).unwrap(), b"new");
        assert_eq!(std::fs::read(&target).unwrap(), b"keep");
        assert!(
            std::fs::symlink_metadata(home.join("uploads/report.pdf"))
                .unwrap()
                .is_symlink()
        );
    }
}
