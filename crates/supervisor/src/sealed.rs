//! Writing a sealed file the runtime sends (ADR 36) into a checkout: what the user sealed in their browser, for the
//! agent to commit. The path is checked again here, and no part of it may be a symlink, so a link the agent planted
//! can't send the write anywhere but the checkout.

use std::io::ErrorKind;
use std::path::Path;

use sloppod_protocol::link::is_repo_file_path;

/// Writes `content` at `path` under the checkout `dir`, making the directories on the way, and says whether it
/// replaced a file that was there. Written beside it and renamed over it, so the file is never half there.
pub fn write(dir: &Path, path: &str, content: &str) -> Result<bool, String> {
    if !is_repo_file_path(path) {
        return Err(format!("{path} isn't a path inside the checkout"));
    }
    if !dir.is_absolute() {
        return Err("the checkout isn't an absolute path".into());
    }
    match std::fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err(format!("{} isn't a directory", dir.display())),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Err(format!(
                "there's no checkout at {}; clone the repository there first",
                dir.display()
            ));
        }
        Err(e) => return Err(format!("reading {}: {e}", dir.display())),
    }
    if !dir.join(".git").exists() {
        return Err(format!("{} isn't a git checkout", dir.display()));
    }
    let (parents, name) = path.rsplit_once('/').unwrap_or(("", path));
    let mut at = dir.to_path_buf();
    for part in parents.split('/').filter(|p| !p.is_empty()) {
        at.push(part);
        match std::fs::symlink_metadata(&at) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(format!(
                    "{} is a symlink; not writing through it",
                    at.display()
                ));
            }
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(format!("{} isn't a directory", at.display())),
            Err(e) if e.kind() == ErrorKind::NotFound => {
                std::fs::create_dir(&at).map_err(|e| format!("making {}: {e}", at.display()))?;
            }
            Err(e) => return Err(format!("reading {}: {e}", at.display())),
        }
    }
    let target = at.join(name);
    let replaced = match std::fs::symlink_metadata(&target) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(format!(
                "{} is a symlink; not writing through it",
                target.display()
            ));
        }
        Ok(meta) if meta.is_file() => true,
        Ok(_) => return Err(format!("{} isn't a file", target.display())),
        Err(e) if e.kind() == ErrorKind::NotFound => false,
        Err(e) => return Err(format!("reading {}: {e}", target.display())),
    };
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let beside = at.join(format!(".{name}.sloppod-{}-{nanos}", std::process::id()));
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&beside)
        .and_then(|mut file| std::io::Write::write_all(&mut file, content.as_bytes()))
        .and_then(|()| std::fs::rename(&beside, &target));
    if let Err(e) = written {
        let _ = std::fs::remove_file(&beside);
        return Err(format!("writing {}: {e}", target.display()));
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
