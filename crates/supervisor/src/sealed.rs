//! Writing a sealed file the runtime sends (ADR 36) into a checkout: what the user sealed in their browser, for the
//! agent to commit. The path is checked again here, and no part of the way there may be a symlink, the checkout's own
//! directories included. Every step is taken from the directory before it, by handle, so the agent can't swap a
//! directory for a symlink between a check and the write.

use std::io::Write;
use std::os::fd::OwnedFd;
use std::path::Path;

use rustix::fs::{AtFlags, FileType, Mode, OFlags};
use rustix::io::Errno;
use sloppod_protocol::link::is_repo_file_path;

/// Opens the directory `name` in `parent`, refusing a symlink.
pub(crate) fn open_dir(parent: &OwnedFd, name: &str, shown: &Path) -> Result<OwnedFd, String> {
    rustix::fs::openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| match e {
        Errno::LOOP | Errno::NOTDIR => format!(
            "{} is a symlink or not a directory; not writing through it",
            shown.display()
        ),
        Errno::NOENT => format!(
            "there's no {}; clone the repository there first",
            shown.display()
        ),
        e => format!("opening {}: {e}", shown.display()),
    })
}

/// Opens the absolute directory `dir` by handle, each step from the one before, refusing a symlink anywhere on the way.
pub(crate) fn open_path(dir: &Path) -> Result<OwnedFd, String> {
    let mut at = rustix::fs::openat(
        rustix::fs::CWD,
        "/",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| format!("opening /: {e}"))?;
    let mut shown = Path::new("/").to_path_buf();
    for part in dir.iter().skip(1) {
        let part = part
            .to_str()
            .ok_or_else(|| format!("{} isn't UTF-8", dir.display()))?;
        shown.push(part);
        at = open_dir(&at, part, &shown)?;
    }
    Ok(at)
}

/// Writes `content` at `path` under the checkout `dir`, making the directories on the way, and says whether it
/// replaced a file that was there. Written beside it and renamed over it, so the file is never half there.
pub fn write(dir: &Path, path: &str, content: &str) -> Result<bool, String> {
    if !is_repo_file_path(path) {
        return Err(format!("{path} isn't a path inside the checkout"));
    }
    if !dir.is_absolute() {
        return Err("the checkout isn't an absolute path".into());
    }
    let mut at = open_path(dir)?;
    let mut shown = dir.to_path_buf();
    match rustix::fs::statat(&at, ".git", AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => {}
        Err(_) => return Err(format!("{} isn't a git checkout", dir.display())),
    }
    let (parents, name) = path.rsplit_once('/').unwrap_or(("", path));
    for part in parents.split('/').filter(|p| !p.is_empty()) {
        shown.push(part);
        match rustix::fs::mkdirat(&at, part, Mode::from_raw_mode(0o755)) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(e) => return Err(format!("making {}: {e}", shown.display())),
        }
        at = open_dir(&at, part, &shown)?;
    }
    shown.push(name);
    let replaced = match rustix::fs::statat(&at, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => match FileType::from_raw_mode(stat.st_mode) {
            FileType::RegularFile => true,
            FileType::Symlink => {
                return Err(format!(
                    "{} is a symlink; not writing through it",
                    shown.display()
                ));
            }
            _ => return Err(format!("{} isn't a file", shown.display())),
        },
        Err(Errno::NOENT) => false,
        Err(e) => return Err(format!("reading {}: {e}", shown.display())),
    };
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let beside = format!(".{name}.sloppod-{}-{nanos}", std::process::id());
    let written = rustix::fs::openat(
        &at,
        beside.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o644),
    )
    .map_err(std::io::Error::from)
    .and_then(|fd| std::fs::File::from(fd).write_all(content.as_bytes()))
    // The rename replaces whatever is at the name now, a symlink put there since included, without following it.
    .and_then(|()| rustix::fs::renameat(&at, beside.as_str(), &at, name).map_err(Into::into));
    if let Err(e) = written {
        let _ = rustix::fs::unlinkat(&at, beside.as_str(), AtFlags::empty());
        return Err(format!("writing {}: {e}", shown.display()));
    }
    Ok(replaced)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn checkout(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("sealed-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        dir
    }

    #[test]
    fn writes_and_replaces_files_in_the_checkout() {
        let dir = checkout("writes");
        assert_eq!(write(&dir, "secrets/a/oauth.yaml", "one"), Ok(false));
        assert_eq!(
            std::fs::read_to_string(dir.join("secrets/a/oauth.yaml")).unwrap(),
            "one"
        );
        assert_eq!(write(&dir, "secrets/a/oauth.yaml", "two"), Ok(true));
        assert_eq!(
            std::fs::read_to_string(dir.join("secrets/a/oauth.yaml")).unwrap(),
            "two"
        );
        // Nothing is left beside it.
        assert_eq!(std::fs::read_dir(dir.join("secrets/a")).unwrap().count(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A checkout reached through a symlinked directory above it (`/workspace/repos/<owner>` pointing elsewhere) is
    /// refused, though the directory it points to is a checkout.
    #[test]
    fn never_writes_into_a_checkout_reached_through_a_symlink() {
        let root = checkout("ancestor");
        let elsewhere = root.join("elsewhere/owner/repo");
        std::fs::create_dir_all(elsewhere.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("repos")).unwrap();
        std::os::unix::fs::symlink(root.join("elsewhere/owner"), root.join("repos/owner")).unwrap();
        assert!(write(&root.join("repos/owner/repo"), "x.yaml", "sealed").is_err());
        assert!(!elsewhere.join("x.yaml").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }
    #[test]
    fn never_writes_through_a_symlink_or_outside_the_checkout() {
        let dir = checkout("symlinks");
        let outside = checkout("symlinks-outside");
        std::os::unix::fs::symlink(&outside, dir.join("linked")).unwrap();
        std::os::unix::fs::symlink(outside.join("x"), dir.join("file.yaml")).unwrap();
        for path in [
            "linked/x.yaml",
            "file.yaml",
            "../x.yaml",
            "/etc/x",
            ".git/config",
            "a/.GIT/x",
        ] {
            assert!(write(&dir, path, "sealed").is_err(), "{path}");
        }
        assert!(!outside.join("x.yaml").exists() && !outside.join("x").exists());
        assert!(write(&dir.join("missing"), "x.yaml", "sealed").is_err());
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::remove_dir_all(&outside).unwrap();
    }
}
