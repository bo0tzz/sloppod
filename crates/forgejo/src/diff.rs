//! The files two commits differ in, and the diff of them. A Forgejo's API has neither: the `files` of its comparison are
//! those each commit touched, which has files that ended up as they were, and misses what a merge undid. So both
//! commits' trees are read, going only into the directories that differ, and the diff is made here in git's format,
//! which is what reviewers, the UI and `rebases::fingerprint` read.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

use anyhow::{Context, bail};
use base64::Engine;
use futures::{StreamExt, TryStreamExt};

use crate::Forgejo;
use crate::history::is_sha;
use crate::http::AT_ONCE;

/// A file bigger than this on either side is left out of the diff, which says so.
pub(crate) const MAX_FILE: u64 = 512 * 1024;
/// The content read for one diff; the files that don't fit are left out, which it says.
const MAX_CONTENT: u64 = 16 * 1024 * 1024;
/// The files whose content is read for one diff, likewise.
const MAX_READ: usize = 1000;
/// Past these, comparing the two is refused altogether.
const MAX_CHANGED: usize = 10_000;
const MAX_TREES: usize = 4_000;
const TREE_PAGE: usize = 1000;

/// Why two commits weren't compared: they differ in more than sloppod reads.
#[derive(Debug)]
pub(crate) struct TooMuch(String);

impl std::fmt::Display for TooMuch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TooMuch {}

/// What a path is in a commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    /// As git writes it: `100644`.
    pub mode: String,
    pub sha: String,
    pub size: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    File,
    Link,
    Submodule,
    Directory,
}

impl Entry {
    fn kind(&self) -> Kind {
        match self.mode.as_str() {
            "040000" => Kind::Directory,
            "120000" => Kind::Link,
            "160000" => Kind::Submodule,
            _ => Kind::File,
        }
    }
}

/// A path that isn't the same in two commits; what's none isn't there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileChange {
    pub path: String,
    pub old: Option<Entry>,
    pub new: Option<Entry>,
}

type Tree = BTreeMap<String, Entry>;

impl Forgejo {
    /// One directory of a commit, by the commit's or the directory's own sha.
    async fn tree(&self, repo: &str, sha: &str) -> anyhow::Result<Tree> {
        let path = self.repo_path(repo, &format!("/git/trees/{sha}"))?;
        let per_page = TREE_PAGE.to_string();
        let mut entries = Tree::new();
        for page in 1.. {
            let page = page.to_string();
            let answer = self
                .get_json(&path, &[("per_page", &per_page), ("page", &page)])
                .await?;
            let total = answer["total_count"]
                .as_u64()
                .context("a directory without its size")?;
            let listed = answer["tree"].as_array().map(Vec::as_slice);
            let listed = listed.unwrap_or_default();
            for entry in listed {
                let text = |field: &str| {
                    entry[field]
                        .as_str()
                        .map(str::to_owned)
                        .with_context(|| format!("a directory's entry without its {field}"))
                };
                let name = text("path")?;
                let read = Entry {
                    mode: text("mode")?,
                    sha: text("sha")?,
                    size: entry["size"].as_u64().unwrap_or(0),
                };
                // Names that aren't UTF-8 can come out the same.
                if name.contains('/')
                    || !is_sha(&read.sha)
                    || entries.insert(name.clone(), read).is_some()
                {
                    bail!(
                        "{} gave a directory sloppod can't read: {name:?}",
                        self.host
                    );
                }
            }
            if entries.len() as u64 >= total {
                break;
            }
            if listed.is_empty() {
                bail!("{} didn't give all of a directory", self.host);
            }
        }
        Ok(entries)
    }

    /// The files that differ between two commits, by path. A renamed one is there under both its names.
    pub(crate) async fn changed_files(
        &self,
        repo: &str,
        old: &str,
        new: &str,
    ) -> anyhow::Result<Vec<FileChange>> {
        let mut changes = Vec::new();
        let mut level = vec![(String::new(), Some(old.to_owned()), Some(new.to_owned()))];
        let mut read = 0;
        while !level.is_empty() {
            read += level.len();
            if read > MAX_TREES || changes.len() > MAX_CHANGED {
                return Err(TooMuch(format!(
                    "the two differ in more than sloppod compares on {} ({MAX_CHANGED} files, {MAX_TREES} directories)",
                    self.host
                ))
                .into());
            }
            let trees: Vec<(String, Tree, Tree)> = futures::stream::iter(level)
                .map(|(within, old, new)| async move {
                    let side = |sha: Option<String>| async move {
                        match sha {
                            Some(sha) => self.tree(repo, &sha).await,
                            None => Ok(Tree::new()),
                        }
                    };
                    let (old, new) = tokio::try_join!(side(old), side(new))?;
                    anyhow::Ok((within, old, new))
                })
                .buffered(AT_ONCE)
                .try_collect()
                .await?;
            level = Vec::new();
            for (within, old, new) in trees {
                let names: BTreeSet<&String> = old.keys().chain(new.keys()).collect();
                for name in names {
                    let (old, new) = (old.get(name), new.get(name));
                    if old.map(|e| (&e.mode, &e.sha)) == new.map(|e| (&e.mode, &e.sha)) {
                        continue;
                    }
                    let path = format!("{within}{name}");
                    let is_directory = |e: &&Entry| e.kind() == Kind::Directory;
                    let directory =
                        |e: Option<&Entry>| e.filter(is_directory).map(|e| e.sha.clone());
                    let file = |e: Option<&Entry>| e.filter(|e| !is_directory(e)).cloned();
                    let (old_directory, new_directory) = (directory(old), directory(new));
                    if old_directory.is_some() || new_directory.is_some() {
                        level.push((format!("{path}/"), old_directory, new_directory));
                    }
                    let (old, new) = (file(old), file(new));
                    if old.is_some() || new.is_some() {
                        changes.push(FileChange { path, old, new });
                    }
                }
            }
        }
        changes.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(changes)
    }

    /// A file's content by its blob; `None` when the Forgejo has it but doesn't give it, being too big for its API.
    async fn blob(&self, repo: &str, sha: &str) -> anyhow::Result<Option<Vec<u8>>> {
        let path = self.repo_path(repo, &format!("/git/blobs/{sha}"))?;
        let blob = self.get_json(&path, &[]).await?;
        let content = blob["content"].as_str().unwrap_or_default();
        let content = base64::engine::general_purpose::STANDARD
            .decode(content)
            .context("a file's content that isn't base64")?;
        Ok((blob["size"].as_u64() == Some(content.len() as u64)).then_some(content))
    }

    async fn content(&self, repo: &str, entry: &Entry) -> anyhow::Result<Option<Vec<u8>>> {
        if entry.kind() == Kind::Submodule {
            return Ok(Some(
                format!("Subproject commit {}\n", entry.sha).into_bytes(),
            ));
        }
        self.blob(repo, &entry.sha).await
    }

    /// The diff from the commit `old` to the commit `new`, in git's format.
    pub(crate) async fn diff(&self, repo: &str, old: &str, new: &str) -> anyhow::Result<String> {
        let sections = sections(self.changed_files(repo, old, new).await?);
        let (mut files, mut bytes) = (0, 0);
        let mut planned = Vec::new();
        // By the sizes the trees give, so the same change always comes out the same.
        for section in sections {
            let left_out = match &section {
                Section::Renamed { .. } => None,
                Section::Changed(change) => {
                    let sizes =
                        [&change.old, &change.new].map(|e| e.as_ref().map_or(0, |e| e.size));
                    if sizes.iter().any(|size| *size > MAX_FILE) {
                        Some(LeftOut::File)
                    } else if files == MAX_READ || bytes + sizes[0] + sizes[1] > MAX_CONTENT {
                        Some(LeftOut::Change)
                    } else {
                        files += 1;
                        bytes += sizes[0] + sizes[1];
                        None
                    }
                }
            };
            planned.push((section, left_out));
        }
        let read: Vec<(Section, Shown)> = futures::stream::iter(planned)
            .map(|(section, left_out)| async move {
                let shown = match (&section, left_out) {
                    (Section::Renamed { .. }, _) => Shown::Content(Vec::new(), Vec::new()),
                    (_, Some(why)) => Shown::LeftOut(why),
                    (Section::Changed(change), None) => {
                        let side = |entry: Option<Entry>| async move {
                            match entry {
                                Some(entry) => self.content(repo, &entry).await,
                                None => Ok(Some(Vec::new())),
                            }
                        };
                        // Only its mode changed.
                        let same = change.old.as_ref().map(|e| &e.sha)
                            == change.new.as_ref().map(|e| &e.sha);
                        if same {
                            Shown::Content(Vec::new(), Vec::new())
                        } else {
                            match tokio::try_join!(
                                side(change.old.clone()),
                                side(change.new.clone())
                            )? {
                                (Some(old), Some(new)) => Shown::Content(old, new),
                                _ => Shown::LeftOut(LeftOut::File),
                            }
                        }
                    }
                };
                anyhow::Ok((section, shown))
            })
            .buffered(AT_ONCE)
            .try_collect()
            .await?;
        Ok(tokio::task::spawn_blocking(move || {
            let mut diff = String::new();
            for (section, shown) in read {
                section.write(&mut diff, &shown);
            }
            diff
        })
        .await?)
    }

    /// The files that conflict when `base` is merged into `head`, as `GitHubApp::conflicts` finds them: empty when it
    /// merges cleanly, and when that can't be told for sure, so a change that merges is never called conflicting.
    pub async fn conflicts(
        &self,
        repo: &str,
        base: &str,
        head: &str,
    ) -> anyhow::Result<Vec<String>> {
        let changes = self
            .changes(repo, base, head)
            .await?
            .with_context(|| format!("{base} or {head} isn't on {repo}"))?;
        // One side has all of the other.
        if changes.commits.is_empty() || changes.merge_base == changes.base_sha {
            return Ok(Vec::new());
        }
        let key = (
            repo.to_ascii_lowercase(),
            changes.base_sha.clone(),
            changes.head_sha.clone(),
        );
        if let Some(known) = self.conflicts.lock().unwrap().get(&key) {
            return Ok(known.clone());
        }
        let found = self
            .find_conflicts(repo, &changes.merge_base, &key.1, &key.2)
            .await?;
        let mut known = self.conflicts.lock().unwrap();
        if known.len() >= 1000 {
            known.clear();
        }
        known.insert(key, found.clone());
        Ok(found)
    }

    async fn find_conflicts(
        &self,
        repo: &str,
        ancestor: &str,
        base: &str,
        head: &str,
    ) -> anyhow::Result<Vec<String>> {
        let both = tokio::try_join!(
            self.changed_files(repo, ancestor, base),
            self.changed_files(repo, ancestor, head)
        );
        let (ours, theirs) = match both {
            Ok(both) => both,
            Err(e) if e.is::<TooMuch>() => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        // git follows a file one side moved. Which of a side's new files is one it moved isn't known here, so where it
        // has both new files and ones gone, each may be.
        let adds = |side: &[FileChange]| side.iter().any(|c| c.old.is_none());
        let removes = |side: &[FileChange]| side.iter().any(|c| c.new.is_none());
        let moves = (
            adds(&ours) && removes(&ours),
            adds(&theirs) && removes(&theirs),
        );
        let theirs: BTreeMap<&str, &FileChange> =
            theirs.iter().map(|c| (c.path.as_str(), c)).collect();
        let mut conflicts = Vec::new();
        for mine in &ours {
            let Some(other) = theirs.get(mine.path.as_str()) else {
                continue;
            };
            let conflicting = match (&mine.old, &mine.new, &other.new) {
                (_, None, None) => false,
                (_, None, Some(_)) => !moves.0,
                (_, Some(_), None) => !moves.1,
                (None, Some(_), Some(_)) if moves.0 || moves.1 => false,
                (original, Some(mine), Some(other)) => {
                    self.both_changed(repo, original.as_ref(), mine, other)
                        .await?
                }
            };
            if conflicting {
                conflicts.push(mine.path.clone());
            }
        }
        Ok(conflicts)
    }

    async fn both_changed(
        &self,
        repo: &str,
        original: Option<&Entry>,
        mine: &Entry,
        other: &Entry,
    ) -> anyhow::Result<bool> {
        let sides = [original, Some(mine), Some(other)];
        let mergeable = |e: &Entry| e.kind() == Kind::File && e.size <= MAX_FILE;
        if mine.sha == other.sha || !sides.iter().flatten().all(|e| mergeable(e)) {
            return Ok(false);
        }
        let read = |entry: Option<Entry>| async move {
            match entry {
                Some(entry) => self.blob(repo, &entry.sha).await,
                None => Ok(Some(Vec::new())),
            }
        };
        let [original, mine, other] = sides.map(|e| e.cloned());
        Ok(
            match tokio::try_join!(read(original), read(mine), read(other))? {
                (Some(original), Some(mine), Some(other)) => {
                    sloppod_github::changes_conflict(&original, &mine, &other)
                }
                _ => false,
            },
        )
    }
}

/// A file's part of a diff.
enum Section {
    Changed(FileChange),
    /// The same content under another name.
    Renamed {
        from: String,
        to: String,
        old: Entry,
        new: Entry,
    },
}

/// Why a file's change isn't in a diff.
#[derive(Clone, Copy)]
enum LeftOut {
    File,
    Change,
}

impl LeftOut {
    fn why(self) -> &'static str {
        match self {
            LeftOut::File => "the file is too big to show",
            LeftOut::Change => "the whole change is too big to show",
        }
    }
}

enum Shown {
    Content(Vec<u8>, Vec<u8>),
    LeftOut(LeftOut),
}

/// The parts of a diff that changes make, in order of path: a file gone and a new one with its content are one renamed,
/// and one that turned into another kind of thing (a link) is gone and new, as git has it.
fn sections(changes: Vec<FileChange>) -> Vec<Section> {
    let mut gone: BTreeMap<String, Vec<(String, Entry)>> = BTreeMap::new();
    for change in &changes {
        if let (Some(old), None) = (&change.old, &change.new)
            && old.size > 0
        {
            let gone = gone.entry(old.sha.clone()).or_default();
            gone.push((change.path.clone(), old.clone()));
        }
    }
    let name = |path: &str| path.rsplit('/').next().unwrap_or_default().to_owned();
    let mut moved: BTreeMap<String, (String, Entry)> = BTreeMap::new();
    for change in &changes {
        let (None, Some(new)) = (&change.old, &change.new) else {
            continue;
        };
        let Some(gone) = gone.get_mut(&new.sha) else {
            continue;
        };
        let same_kind = |(_, old): &(String, Entry)| old.kind() == new.kind();
        let from = gone
            .iter()
            .position(|old| same_kind(old) && name(&old.0) == name(&change.path))
            .or_else(|| gone.iter().position(same_kind));
        if let Some(from) = from {
            moved.insert(change.path.clone(), gone.remove(from));
        }
    }
    let left: BTreeSet<String> = moved.values().map(|(from, _)| from.clone()).collect();
    let mut sections = Vec::new();
    for change in changes {
        match (change.old, change.new) {
            (None, Some(new)) if moved.contains_key(&change.path) => {
                let (from, old) = moved[&change.path].clone();
                sections.push(Section::Renamed {
                    from,
                    to: change.path,
                    old,
                    new,
                });
            }
            (Some(_), None) if left.contains(&change.path) => {}
            (Some(old), Some(new)) if old.kind() != new.kind() => {
                for (old, new) in [(Some(old), None), (None, Some(new))] {
                    let path = change.path.clone();
                    sections.push(Section::Changed(FileChange { path, old, new }));
                }
            }
            (old, new) => sections.push(Section::Changed(FileChange {
                path: change.path,
                old,
                new,
            })),
        }
    }
    sections
}

impl Section {
    fn write(&self, diff: &mut String, shown: &Shown) {
        let (from, to, old, new) = match self {
            Section::Changed(c) => (&c.path, &c.path, c.old.as_ref(), c.new.as_ref()),
            Section::Renamed { from, to, old, new } => (from, to, Some(old), Some(new)),
        };
        let (a, b) = (quoted("a/", from), quoted("b/", to));
        let mut line = |text: String| {
            diff.push_str(&text);
            diff.push('\n');
        };
        line(format!("diff --git {a} {b}"));
        match (old, new) {
            (Some(old), Some(new)) if old.mode != new.mode => {
                line(format!("old mode {}", old.mode));
                line(format!("new mode {}", new.mode));
            }
            (None, Some(new)) => line(format!("new file mode {}", new.mode)),
            (Some(old), None) => line(format!("deleted file mode {}", old.mode)),
            _ => {}
        }
        if let Section::Renamed { from, to, .. } = self {
            line("similarity index 100%".to_owned());
            line(format!("rename from {}", quoted("", from)));
            line(format!("rename to {}", quoted("", to)));
            return;
        }
        let sha = |e: Option<&Entry>, other: Option<&Entry>| match (e, other) {
            (Some(e), _) => e.sha.clone(),
            (None, other) => "0".repeat(other.map_or(40, |e| e.sha.len())),
        };
        let (old_sha, new_sha) = (sha(old, new), sha(new, old));
        if old_sha == new_sha {
            return;
        }
        let mode = match (old, new) {
            (Some(old), Some(new)) if old.mode == new.mode => format!(" {}", new.mode),
            _ => String::new(),
        };
        line(format!("index {old_sha}..{new_sha}{mode}"));
        let old_name = if old.is_some() { &a } else { "/dev/null" };
        let new_name = if new.is_some() { &b } else { "/dev/null" };
        let (before, after) = match shown {
            Shown::Content(before, after) => (before, after),
            Shown::LeftOut(why) => {
                // In a hunk of no lines, where parsers take a line starting with `\` as a remark, so the UI shows it.
                // The blobs tell one version of the file from another where the diff is compared.
                let size = |e: Option<&Entry>| e.map_or(0, |e| e.size);
                line(format!("--- {old_name}"));
                line(format!("+++ {new_name}"));
                line("@@ -0,0 +0,0 @@".to_owned());
                line(format!(
                    "\\ This file's change is left out: {} ({} bytes, blob {old_sha}, to {} bytes, blob {new_sha})",
                    why.why(),
                    size(old),
                    size(new)
                ));
                return;
            }
        };
        if [before, after].iter().any(|content| content.contains(&0)) {
            line(format!("Binary files {old_name} and {new_name} differ"));
            return;
        }
        let hunks = hunks(before, after);
        // An empty file that's new or gone has none.
        if !hunks.is_empty() {
            line(format!("--- {old_name}"));
            line(format!("+++ {new_name}"));
            diff.push_str(&hunks);
        }
    }
}

/// The hunks from one content to another. An empty line of context keeps its space, as git has it, which the ones
/// `diffy` writes don't: `rebases::fingerprint` tells context by it.
fn hunks(before: &[u8], after: &[u8]) -> String {
    let patch = diffy::create_patch_bytes(before, after);
    let mut text = String::new();
    for hunk in patch.hunks() {
        writeln!(text, "@@ -{} +{} @@", hunk.old_range(), hunk.new_range())
            .expect("writing to memory");
        for line in hunk.lines() {
            let (mark, line) = match line {
                diffy::Line::Context(line) => (' ', line),
                diffy::Line::Delete(line) => ('-', line),
                diffy::Line::Insert(line) => ('+', line),
            };
            text.push(mark);
            text.push_str(&String::from_utf8_lossy(line));
            if !line.ends_with(b"\n") {
                text.push_str("\n\\ No newline at end of file\n");
            }
        }
    }
    text
}

/// A path as git writes it in a diff: in quotes, its bytes escaped, when it has unusual characters.
fn quoted(prefix: &str, path: &str) -> String {
    let unusual = |b: u8| !(0x20..0x7f).contains(&b) || b == b'"' || b == b'\\';
    if !path.bytes().any(unusual) {
        return format!("{prefix}{path}");
    }
    let mut quoted = format!("\"{prefix}");
    for byte in path.bytes() {
        match byte {
            b'"' => quoted.push_str("\\\""),
            b'\\' => quoted.push_str("\\\\"),
            b'\n' => quoted.push_str("\\n"),
            b'\t' => quoted.push_str("\\t"),
            b if unusual(b) => write!(quoted, "\\{b:03o}").expect("writing to memory"),
            b => quoted.push(b.into()),
        }
    }
    quoted.push('"');
    quoted
}
