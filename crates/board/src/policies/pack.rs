//! Whether a push only adds to a branch's history (a fast-forward), for a branch granted without force-push (ADR 11,
//! 2026-12-09). The pushed commits are read from the start of the pack the push carries, which is all the egress
//! listener forwards of a large one (pack-objects writes commits first), and the history they build on is asked of
//! GitHub. What can't be told either way, e.g. a commit stored as a delta of an object the pack doesn't have, counts as
//! unknown, which the push check refuses.

use std::collections::{HashMap, HashSet};
use std::future::Future;

use flate2::{Decompress, FlushDecompress, Status};
use futures::StreamExt;
use sha1::{Digest, Sha1};

/// The commits a pack carries, each with its parents.
#[derive(Debug, Default)]
pub struct Commits {
    pub parents: HashMap<String, Vec<String>>,
}

const COMMIT: u8 = 1;
const OFS_DELTA: u8 = 6;
const REF_DELTA: u8 = 7;
/// Objects larger than this are left unread, and so is the rest of the pack.
const LARGEST: usize = 4 << 20;
/// At most this many bytes, inflated or rebuilt from deltas, are read from one push in all: what's past it is left
/// unread, so its commits count as unknown and the push is refused.
const READ_AT_MOST: usize = 16 << 20;
/// At most this many commits the pushed ones build on are asked about in a push, this many at a time.
const ASKED: usize = 20;
const AT_ONCE: usize = 5;

/// Reads the commits from what follows a push's commands: its push options, if any, then the pack. As much is read as
/// is there; a pack cut short, or an object that can't be read, ends the reading there.
pub fn commits(after_commands: &[u8]) -> Commits {
    let mut out = Commits::default();
    let Some(pack) = pack_start(after_commands) else {
        return out;
    };
    let Some(count) = pack
        .get(8..12)
        .map(|n| u32::from_be_bytes([n[0], n[1], n[2], n[3]]) as usize)
    else {
        return out;
    };
    // Every object read, by its offset in the pack: its type and content.
    let mut objects: HashMap<usize, (u8, Vec<u8>)> = HashMap::new();
    let mut by_sha: HashMap<[u8; 20], usize> = HashMap::new();
    let mut at = 12;
    let mut left = READ_AT_MOST;
    for _ in 0..count {
        let start = at;
        let Some((kind, size, header)) = entry_header(&pack[at..]) else {
            break;
        };
        at += header;
        let base = match kind {
            OFS_DELTA => {
                let Some((back, used)) = ofs_back(&pack[at..]) else {
                    break;
                };
                at += used;
                match start.checked_sub(back) {
                    Some(base) => Some(base),
                    None => break,
                }
            }
            REF_DELTA => {
                let Some(sha) = pack.get(at..at + 20) else {
                    break;
                };
                at += 20;
                let mut name = [0u8; 20];
                name.copy_from_slice(sha);
                // A base the pack doesn't have (a thin pack's) can't be read: this object stays unknown.
                Some(by_sha.get(&name).copied().unwrap_or(usize::MAX))
            }
            1..=4 => None,
            _ => break,
        };
        if size > LARGEST.min(left) {
            break;
        }
        let Some((data, used)) = inflate(&pack[at..], size) else {
            break;
        };
        at += used;
        left -= size;
        let resolved = match base {
            None => Some((kind, data)),
            Some(base) => objects.get(&base).and_then(|(kind, source)| {
                let rebuilt = apply_delta(source, &data, LARGEST.min(left))?;
                left -= rebuilt.len();
                Some((*kind, rebuilt))
            }),
        };
        let Some((kind, data)) = resolved else {
            continue;
        };
        let sha = object_sha(kind, &data);
        if kind == COMMIT
            && let Some(parents) = commit_parents(&data)
        {
            out.parents.insert(hex(&sha), parents);
        }
        by_sha.insert(sha, start);
        objects.insert(start, (kind, data));
    }
    out
}

/// Whether moving a branch from `old` to `new` only adds to its history: `Some(true)` if `old` is in `new`'s history,
/// `Some(false)` if it isn't, `None` if that can't be told. `descends(ancestor, commit)` asks GitHub whether `commit`
/// has `ancestor` in its history, `None` when either isn't there. What isn't answered by `deadline` is unknown: the
/// proxy has to decide before Envoy gives up on it (ADR 11). `asked` counts the questions across a push's refs: at most
/// [`ASKED`] in all.
pub async fn fast_forward<F, Fut>(
    pushed: &Commits,
    old: &str,
    new: &str,
    descends: F,
    deadline: tokio::time::Instant,
    asked: &mut usize,
) -> anyhow::Result<Option<bool>>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = anyhow::Result<Option<bool>>>,
{
    let mut walk = vec![new.to_owned()];
    let mut seen = HashSet::new();
    // The commits the pushed ones build on, which GitHub has, or should.
    let mut built_on = Vec::new();
    while let Some(sha) = walk.pop() {
        if sha == old {
            return Ok(Some(true));
        }
        if !seen.insert(sha.clone()) {
            continue;
        }
        match pushed.parents.get(&sha) {
            Some(parents) => walk.extend(parents.iter().cloned()),
            None => built_on.push(sha),
        }
    }
    let left = ASKED.saturating_sub(*asked);
    let mut unknown = built_on.len() > left;
    *asked += built_on.len().min(left);
    let mut answers = futures::stream::iter(built_on.into_iter().take(left))
        .map(descends)
        .buffer_unordered(AT_ONCE);
    loop {
        match tokio::time::timeout_at(deadline, answers.next()).await {
            Err(_) => return Ok(None),
            Ok(None) => break,
            Ok(Some(answer)) => match answer? {
                Some(true) => return Ok(Some(true)),
                Some(false) => {}
                None => unknown = true,
            },
        }
    }
    Ok((!unknown).then_some(false))
}

/// The pack in what follows a push's commands, past its push options if it has any.
fn pack_start(mut rest: &[u8]) -> Option<&[u8]> {
    if rest.starts_with(b"PACK") {
        return Some(rest);
    }
    loop {
        let len = usize::from_str_radix(std::str::from_utf8(rest.get(..4)?).ok()?, 16).ok()?;
        if len == 0 {
            rest = &rest[4..];
            return rest.starts_with(b"PACK").then_some(rest);
        }
        rest = rest.get(len.max(4)..)?;
    }
}

/// An entry's type, its size once inflated, and how many bytes its header takes.
fn entry_header(data: &[u8]) -> Option<(u8, usize, usize)> {
    let first = *data.first()?;
    let kind = (first >> 4) & 0x7;
    let mut size = (first & 0x0f) as usize;
    let mut shift = 4;
    let mut used = 1;
    let mut byte = first;
    while byte & 0x80 != 0 {
        byte = *data.get(used)?;
        used += 1;
        if shift > 56 {
            return None;
        }
        size |= ((byte & 0x7f) as usize) << shift;
        shift += 7;
    }
    Some((kind, size, used))
}

/// How far back an offset delta's base is, and how many bytes saying so takes.
fn ofs_back(data: &[u8]) -> Option<(usize, usize)> {
    let mut byte = *data.first()?;
    let mut back = (byte & 0x7f) as usize;
    let mut used = 1;
    while byte & 0x80 != 0 {
        byte = *data.get(used)?;
        used += 1;
        back = back.checked_add(1)?.checked_mul(128)? | (byte & 0x7f) as usize;
    }
    Some((back, used))
}

/// Inflates one zlib stream of `size` bytes; with how many bytes of `data` it took. `None` if it's cut short.
fn inflate(data: &[u8], size: usize) -> Option<(Vec<u8>, usize)> {
    let mut inflater = Decompress::new(true);
    let mut out = Vec::with_capacity(size);
    match inflater.decompress_vec(data, &mut out, FlushDecompress::Finish) {
        Ok(Status::StreamEnd) if out.len() == size => Some((out, inflater.total_in() as usize)),
        _ => None,
    }
}

fn delta_size(data: &[u8], at: &mut usize) -> Option<usize> {
    let mut size = 0usize;
    let mut shift = 0;
    loop {
        let byte = *data.get(*at)?;
        *at += 1;
        if shift > 56 {
            return None;
        }
        size |= ((byte & 0x7f) as usize) << shift;
        shift += 7;
        if byte & 0x80 == 0 {
            return Some(size);
        }
    }
}

/// Applies a git delta to its base.
fn apply_delta(base: &[u8], delta: &[u8], at_most: usize) -> Option<Vec<u8>> {
    let mut at = 0;
    if delta_size(delta, &mut at)? != base.len() {
        return None;
    }
    let size = delta_size(delta, &mut at)?;
    if size > at_most {
        return None;
    }
    let mut out = Vec::with_capacity(size);
    while at < delta.len() {
        let op = delta[at];
        at += 1;
        if op & 0x80 != 0 {
            let mut offset = 0usize;
            let mut len = 0usize;
            for i in 0..4 {
                if op & (1 << i) != 0 {
                    offset |= (*delta.get(at)? as usize) << (8 * i);
                    at += 1;
                }
            }
            for i in 0..3 {
                if op & (0x10 << i) != 0 {
                    len |= (*delta.get(at)? as usize) << (8 * i);
                    at += 1;
                }
            }
            if len == 0 {
                len = 0x10000;
            }
            if len > size - out.len() {
                return None;
            }
            out.extend_from_slice(base.get(offset..offset.checked_add(len)?)?);
        } else if op != 0 {
            if op as usize > size - out.len() {
                return None;
            }
            out.extend_from_slice(delta.get(at..at + op as usize)?);
            at += op as usize;
        } else {
            return None;
        }
    }
    (out.len() == size).then_some(out)
}

fn object_sha(kind: u8, data: &[u8]) -> [u8; 20] {
    let name = match kind {
        1 => "commit",
        2 => "tree",
        3 => "blob",
        _ => "tag",
    };
    let mut hasher = Sha1::new();
    hasher.update(format!("{name} {}\0", data.len()).as_bytes());
    hasher.update(data);
    hasher.finalize().into()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A commit's parents as git's commit graph reads them: the `parent` lines straight after its `tree` line, each naming
/// an object by its full id. `None` for a commit whose header doesn't start that way, which then counts as unknown.
fn commit_parents(data: &[u8]) -> Option<Vec<String>> {
    let is_id =
        |id: &[u8]| id.len() == 40 && id.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    let mut lines = data.split(|b| *b == b'\n');
    let tree = lines.next()?.strip_prefix(b"tree ")?;
    if !is_id(tree) {
        return None;
    }
    let mut parents = Vec::new();
    for line in lines {
        let Some(parent) = line.strip_prefix(b"parent ") else {
            break;
        };
        if !is_id(parent) {
            return None;
        }
        parents.push(String::from_utf8(parent.to_vec()).ok()?);
    }
    Some(parents)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::ZlibEncoder;
    use std::io::Write;

    /// One entry of a pack to build: a whole object, or a delta of the entry `back` entries before it.
    pub enum Entry {
        Whole(u8, Vec<u8>),
        Delta { back: usize, delta: Vec<u8> },
    }

    fn header(kind: u8, size: usize) -> Vec<u8> {
        let mut out = vec![(kind << 4) | (size & 0x0f) as u8];
        let mut size = size >> 4;
        while size > 0 {
            *out.last_mut().unwrap() |= 0x80;
            out.push((size & 0x7f) as u8);
            size >>= 7;
        }
        out
    }

    fn varint(mut n: usize) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            let byte = (n & 0x7f) as u8;
            n >>= 7;
            if n == 0 {
                out.push(byte);
                return out;
            }
            out.push(byte | 0x80);
        }
    }
    fn deflate(data: &[u8]) -> Vec<u8> {
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    pub fn pack(entries: &[Entry]) -> Vec<u8> {
        let mut out = b"PACK".to_vec();
        out.extend(2u32.to_be_bytes());
        out.extend((entries.len() as u32).to_be_bytes());
        let mut offsets = Vec::new();
        for entry in entries {
            offsets.push(out.len());
            match entry {
                Entry::Whole(kind, data) => {
                    out.extend(header(*kind, data.len()));
                    out.extend(deflate(data));
                }
                Entry::Delta { back, delta } => {
                    out.extend(header(OFS_DELTA, delta.len()));
                    let mut distance = out.len() - offsets[offsets.len() - 1 - back];
                    // The header's own bytes were already counted: measure from the entry's start.
                    distance -= header(OFS_DELTA, delta.len()).len();
                    let mut bytes = vec![(distance & 0x7f) as u8];
                    distance >>= 7;
                    while distance > 0 {
                        distance -= 1;
                        bytes.push(0x80 | (distance & 0x7f) as u8);
                        distance >>= 7;
                    }
                    bytes.reverse();
                    out.extend(bytes);
                    out.extend(deflate(delta));
                }
            }
        }
        let trailer: [u8; 20] = Sha1::digest(&out).into();
        out.extend(trailer);
        out
    }

    /// A commit's content with these parents, and its name.
    pub fn commit(parents: &[&str], message: &str) -> (Vec<u8>, String) {
        let mut text = format!("tree {}\n", "4b825dc642cb6eb9a060e54bf8d69288fbee4904");
        for parent in parents {
            text.push_str(&format!("parent {parent}\n"));
        }
        text.push_str("author A <a@b> 0 +0000\ncommitter A <a@b> 0 +0000\n\n");
        text.push_str(message);
        let data = text.into_bytes();
        let sha = hex(&object_sha(COMMIT, &data));
        (data, sha)
    }

    #[test]
    fn a_delta_builds_no_more_than_it_declares_or_is_allowed() {
        let base = b"0123456789".to_vec();
        // Declares 4 bytes, then copies all 10 of the base.
        let mut over = varint(base.len());
        over.extend(varint(4));
        over.extend([0x80 | 0x10, 10]);
        assert_eq!(apply_delta(&base, &over, LARGEST), None);
        // Declares 2, then inserts 3.
        let mut inserts = varint(base.len());
        inserts.extend(varint(2));
        inserts.extend([3, b'a', b'b', b'c']);
        assert_eq!(apply_delta(&base, &inserts, LARGEST), None);
        // What it declares, within what's allowed, it builds.
        let mut fits = varint(base.len());
        fits.extend(varint(4));
        fits.extend([0x80 | 0x01 | 0x10, 2, 4]);
        assert_eq!(apply_delta(&base, &fits, LARGEST), Some(b"2345".to_vec()));
        assert_eq!(apply_delta(&base, &fits, 3), None);
    }

    #[test]
    fn parents_are_read_as_git_reads_them() {
        let (tree, a, b) = ("4".repeat(40), "a".repeat(40), "b".repeat(40));
        let header = |text: String| commit_parents(text.as_bytes());
        assert_eq!(
            header(format!(
                "tree {tree}\nparent {a}\nparent {b}\nauthor A <a@b> 0 +0000\n\nparent {b}\n"
            )),
            Some(vec![a.clone(), b.clone()])
        );
        // A `parent` line past the list isn't one, whatever it says.
        assert_eq!(
            header(format!(
                "tree {tree}\nauthor A <a@b> 0 +0000\nparent {a}\n\nm\n"
            )),
            Some(vec![])
        );
        // A header that isn't one is unknown.
        assert_eq!(header(format!("author A\ntree {tree}\nparent {a}\n")), None);
        assert_eq!(
            header(format!("tree {tree}\nparent {}\n", "A".repeat(40))),
            None
        );
        assert_eq!(header(format!("tree {tree}\nparent {a}x\n")), None);
    }
    #[test]
    fn reads_the_commits_a_pack_carries() {
        let old = "1".repeat(40);
        let (first, first_sha) = commit(&[&old], "one\n");
        let (second, second_sha) = commit(&[&first_sha], "two\n");
        // The second commit as a delta of the first: copy their shared `tree` line, then insert the rest.
        let tree = 46;
        let mut delta = varint(first.len());
        delta.extend(varint(second.len()));
        delta.extend([0x80 | 0x10, tree as u8]);
        for chunk in second[tree..].chunks(127) {
            delta.push(chunk.len() as u8);
            delta.extend(chunk);
        }
        let blob = Entry::Whole(3, b"hello".to_vec());
        let body = pack(&[
            Entry::Whole(COMMIT, first),
            blob,
            Entry::Delta { back: 2, delta },
        ]);
        let read = commits(&body);
        assert_eq!(read.parents[&first_sha], vec![old.clone()]);
        assert_eq!(read.parents[&second_sha], vec![first_sha.clone()]);
        // Cut short, it reads what's whole.
        let cut = commits(&body[..body.len() - 40]);
        assert!(cut.parents.contains_key(&first_sha));
        assert!(!cut.parents.contains_key(&second_sha));
        // Push options come before the pack.
        let mut with_options = b"000fci.skip=yes0000".to_vec();
        with_options.extend(&body);
        assert_eq!(commits(&with_options).parents.len(), 2);
        assert!(commits(b"").parents.is_empty());
        assert!(commits(b"PACK").parents.is_empty());
    }

    #[tokio::test]
    async fn tells_a_fast_forward_from_a_rewrite() {
        let later = || tokio::time::Instant::now() + std::time::Duration::from_secs(60);
        let (old, base, other) = ("1".repeat(40), "2".repeat(40), "3".repeat(40));
        let (a, a_sha) = commit(&[&old], "a\n");
        let (b, b_sha) = commit(&[&base], "b\n");
        let pushed = commits(&pack(&[Entry::Whole(COMMIT, a), Entry::Whole(COMMIT, b)]));
        // GitHub: `base` comes after `old`; `other` doesn't.
        let github = |commit: String| {
            let (old, base) = (old.clone(), base.clone());
            async move {
                Ok(match commit.as_str() {
                    c if c == base || c == old => Some(true),
                    c if c == "3".repeat(40) => Some(false),
                    _ => None,
                })
            }
        };
        let ff = |new: String| {
            let pushed = &pushed;
            let old = old.clone();
            async move {
                fast_forward(pushed, &old, &new, github, later(), &mut 0)
                    .await
                    .unwrap()
            }
        };
        assert_eq!(ff(a_sha).await, Some(true));
        assert_eq!(ff(b_sha).await, Some(true));
        assert_eq!(ff(old.clone()).await, Some(true));
        assert_eq!(ff(base.clone()).await, Some(true));
        // A reset to a commit GitHub has, that doesn't come after the branch's head.
        assert_eq!(ff(other.clone()).await, Some(false));
        let (c, c_sha) = commit(&[&other], "c\n");
        let pushed = commits(&pack(&[Entry::Whole(COMMIT, c)]));
        assert_eq!(
            fast_forward(&pushed, &old, &c_sha, github, later(), &mut 0)
                .await
                .unwrap(),
            Some(false)
        );
        // GitHub not answering by the deadline: unknown, rather than a wait past it.
        let slow = |_: String| async {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            Ok(Some(true))
        };
        let soon = tokio::time::Instant::now() + std::time::Duration::from_millis(10);
        assert_eq!(
            fast_forward(&pushed, &old, &c_sha, slow, soon, &mut 0)
                .await
                .unwrap(),
            None
        );
        // The questions are counted across the push's refs: once they've all been asked, another ref can't be told.
        let mut asked = ASKED - 1;
        assert_eq!(
            fast_forward(&pushed, &old, &c_sha, github, later(), &mut asked)
                .await
                .unwrap(),
            Some(false)
        );
        assert_eq!(asked, ASKED);
        assert_eq!(
            fast_forward(&pushed, &old, &c_sha, github, later(), &mut asked)
                .await
                .unwrap(),
            None
        );
        // A commit neither in the pack nor on GitHub can't be told.
        assert_eq!(ff("4".repeat(40)).await, None);
    }
}
