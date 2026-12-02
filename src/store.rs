//! The whole history as plain columns in memory, commits sorted by time.
//! A time window is then a contiguous index range and every dashboard query
//! is a linear scan over a slice: milliseconds, even for the Linux kernel.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use anyhow::{Context, Result};
use gix::ObjectId;
use serde::{Deserialize, Serialize};

use crate::git::{self, DiffChunk, DiffJob, Progress, RawCommit};

pub const NO_PARENT: u32 = u32::MAX;

pub const COMMIT_TYPES: [&str; 13] = [
    "merge", "revert", "feat", "fix", "docs", "refactor", "chore", "test", "build", "ci", "perf",
    "style", "other",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Stage {
    /// Commit metadata only.
    Commits,
    /// Plus which files each commit touched.
    Files,
    /// Plus added / removed line counts.
    Lines,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Person {
    pub name: String,
    pub email: String,
    pub is_bot: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Store {
    pub version: u32,
    pub head: [u8; 20],
    pub ref_name: String,
    pub stage: Stage,
    /// Commits whose author date was implausible and replaced by the commit date.
    pub repaired_dates: u32,

    // -- commits, ascending by `time`
    pub oid: Vec<[u8; 20]>,
    /// Author time (epoch seconds), the timestamp all analytics use.
    pub time: Vec<i64>,
    pub commit_time: Vec<i64>,
    /// Author's own UTC offset, minutes.
    pub tz: Vec<i16>,
    pub author: Vec<u32>,
    pub committer: Vec<u32>,
    pub ctype: Vec<u8>,
    pub subj_end: Vec<u32>,
    pub subjects: String,
    /// Parents as commit indices; `par_start[i]..par_start[i+1]` into `parents`.
    pub par_start: Vec<u32>,
    pub parents: Vec<u32>,
    /// Lines added / removed per commit (0 until [`Stage::Lines`]).
    pub c_add: Vec<u32>,
    pub c_del: Vec<u32>,

    // -- file changes, grouped by commit: `ch_start[i]..ch_start[i+1]`
    pub ch_start: Vec<u32>,
    pub ch_file: Vec<u32>,
    pub ch_kind: Vec<u8>,
    pub ch_add: Vec<u32>,
    pub ch_del: Vec<u32>,
    /// Renames as (change index, file it was renamed from), ordered by change.
    pub ren_from: Vec<(u32, u32)>,

    // -- dimensions
    pub people: Vec<Person>,
    pub paths: Vec<String>,
    pub f_dir: Vec<u32>,
    pub f_lang: Vec<u16>,
    pub dirs: Vec<String>,
    pub langs: Vec<String>,
}

const VERSION: u32 = 7;

impl Store {
    pub fn len(&self) -> usize {
        self.oid.len()
    }

    pub fn is_empty(&self) -> bool {
        self.oid.is_empty()
    }

    pub fn subject(&self, i: usize) -> &str {
        let start = if i == 0 {
            0
        } else {
            self.subj_end[i - 1] as usize
        };
        &self.subjects[start..self.subj_end[i] as usize]
    }

    pub fn parents_of(&self, i: usize) -> &[u32] {
        &self.parents[self.par_start[i] as usize..self.par_start[i + 1] as usize]
    }

    pub fn is_merge(&self, i: usize) -> bool {
        self.par_start[i + 1] - self.par_start[i] > 1
    }

    pub fn changes_of(&self, i: usize) -> std::ops::Range<usize> {
        if self.ch_start.is_empty() {
            return 0..0;
        }
        self.ch_start[i] as usize..self.ch_start[i + 1] as usize
    }

    pub fn short_oid(&self, i: usize) -> String {
        self.oid[i][..4]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    pub fn hex_oid(&self, i: usize) -> String {
        self.oid[i].iter().map(|b| format!("{b:02x}")).collect()
    }

    /// Index range of commits with `start <= time < end`.
    pub fn range(&self, start: i64, end: i64) -> std::ops::Range<usize> {
        self.time.partition_point(|t| *t < start)..self.time.partition_point(|t| *t < end)
    }
}

fn split_ident(ident: &str) -> (&str, &str) {
    match ident.rfind('<') {
        Some(lt) => (
            ident[..lt].trim(),
            ident[lt + 1..].trim_end_matches('>').trim(),
        ),
        None => (ident.trim(), ""),
    }
}

fn classify(subject: &str, merge: bool) -> u8 {
    if merge {
        return 0;
    }
    let lower = subject
        .as_bytes()
        .iter()
        .take(12)
        .map(u8::to_ascii_lowercase)
        .collect::<Vec<_>>();
    if lower.starts_with(b"revert") {
        return 1;
    }
    for (i, name) in COMMIT_TYPES.iter().enumerate().skip(2).take(10) {
        if let Some(rest) = lower.strip_prefix(name.as_bytes())
            && matches!(rest.first(), Some(b':' | b'(' | b'!'))
        {
            return i as u8;
        }
    }
    12
}

fn language(ext: &str) -> String {
    let known = match ext {
        "c" | "h" => "C",
        "cc" | "cpp" | "cxx" | "hpp" | "hh" => "C++",
        "rs" => "Rust",
        "go" => "Go",
        "py" => "Python",
        "rb" | "rake" | "gemspec" => "Ruby",
        "js" | "mjs" | "cjs" | "jsx" => "JavaScript",
        "ts" | "tsx" | "mts" | "cts" => "TypeScript",
        "swift" => "Swift",
        "m" | "mm" => "Objective-C",
        "java" => "Java",
        "kt" | "kts" => "Kotlin",
        "cs" => "C#",
        "ex" | "exs" | "eex" | "heex" => "Elixir",
        "erl" | "hrl" => "Erlang",
        "sh" | "bash" | "zsh" => "Shell",
        "s" | "asm" => "Assembly",
        "md" | "mdx" | "rst" | "txt" | "adoc" => "Docs",
        "json" | "yml" | "yaml" | "toml" | "xml" | "ini" | "cfg" => "Config",
        "html" | "htm" | "erb" => "HTML",
        "css" | "scss" | "sass" | "less" => "CSS",
        "sql" => "SQL",
        "dts" | "dtsi" => "Devicetree",
        "php" => "PHP",
        "lua" => "Lua",
        "zig" => "Zig",
        "" => "Other",
        other => return format!(".{other}"),
    };
    known.to_owned()
}

#[derive(Default)]
struct Interner {
    ids: HashMap<String, u32>,
    names: Vec<String>,
}

impl Interner {
    fn get(&mut self, s: &str) -> u32 {
        if let Some(id) = self.ids.get(s) {
            return *id;
        }
        let id = self.names.len() as u32;
        self.ids.insert(s.to_owned(), id);
        self.names.push(s.to_owned());
        id
    }
}

/// Commits that share a timestamp (scripted commits, a series applied in one
/// go) are put parent-first. Sorting by time alone would leave them in hash
/// order, and "newest first" could then show a commit below its own parent.
fn order_ties_by_ancestry(raw: &mut [RawCommit]) {
    let mut start = 0;
    while start < raw.len() {
        let mut end = start + 1;
        while end < raw.len() && raw[end].author_time == raw[start].author_time {
            end += 1;
        }
        if end - start > 1 {
            let run = &mut raw[start..end];
            let index: HashMap<ObjectId, usize> =
                run.iter().enumerate().map(|(i, c)| (c.oid, i)).collect();
            let mut placed = vec![false; run.len()];
            let mut rank: HashMap<ObjectId, usize> = HashMap::with_capacity(run.len());
            while rank.len() < run.len() {
                let before = rank.len();
                for i in 0..run.len() {
                    let ready = run[i]
                        .parents
                        .iter()
                        .all(|p| index.get(p).is_none_or(|j| placed[*j]));
                    if !placed[i] && ready {
                        placed[i] = true;
                        rank.insert(run[i].oid, rank.len());
                    }
                }
                if rank.len() == before {
                    break; // a cycle cannot happen in git history; never loop forever
                }
            }
            run.sort_by_key(|c| rank.get(&c.oid).copied().unwrap_or(usize::MAX));
        }
        start = end;
    }
}

/// The result of the commit walk, plus the tree-diff work list derived from it.
pub fn from_commits(
    mut raw: Vec<RawCommit>,
    head: ObjectId,
    ref_name: String,
) -> (Store, Vec<DiffJob>) {
    // The author date drives every chart, and it is whatever the author's clock
    // said. The kernel has commits "authored" in 1970, 1996 and 2085. A date is
    // treated as broken, and replaced by the commit date, when it is later than
    // its own commit or earlier than the first commit the repository ever
    // recorded, so one bad clock cannot stretch the timeline by decades.
    let first_commit = raw.iter().map(|c| c.commit_time).min().unwrap_or(0);
    let mut repaired = 0;
    for c in &mut raw {
        if c.author_time > c.commit_time + 2 * 86_400 || c.author_time < first_commit - 86_400 {
            c.author_time = c.commit_time;
            repaired += 1;
        }
    }
    raw.sort_unstable_by_key(|a| (a.author_time, a.oid));
    order_ties_by_ancestry(&mut raw);

    let n = raw.len();
    let index: HashMap<ObjectId, u32> = raw
        .iter()
        .enumerate()
        .map(|(i, c)| (c.oid, i as u32))
        .collect();

    // One person per email address (case-insensitive). Their display name is
    // the spelling they used most often, so a one-off typo does not win.
    let mut people: Vec<Person> = Vec::new();
    let mut by_ident: HashMap<String, (u32, u32)> = HashMap::new();
    let mut by_email: HashMap<String, u32> = HashMap::new();
    let mut person = |ident: &str, people: &mut Vec<Person>| -> u32 {
        if let Some((id, uses)) = by_ident.get_mut(ident) {
            *uses += 1;
            return *id;
        }
        let (name, email) = split_ident(ident);
        let key = if email.is_empty() {
            name.to_lowercase()
        } else {
            email.to_lowercase()
        };
        let id = *by_email.entry(key).or_insert_with(|| {
            let lower = format!("{name} {email}").to_lowercase();
            // GitHub's private "users.noreply.github.com" addresses belong to people,
            // so "noreply" alone says nothing; only an explicit bot marker counts.
            let is_bot = lower.contains("[bot]") || lower.contains("bot@");
            people.push(Person {
                name: name.to_owned(),
                email: email.to_owned(),
                is_bot,
            });
            people.len() as u32 - 1
        });
        by_ident.insert(ident.to_owned(), (id, 1));
        id
    };

    let mut s = Store {
        version: VERSION,
        head: head.as_bytes().try_into().expect("sha1"),
        ref_name,
        stage: Stage::Commits,
        repaired_dates: repaired,
        oid: Vec::with_capacity(n),
        time: Vec::with_capacity(n),
        commit_time: Vec::with_capacity(n),
        tz: Vec::with_capacity(n),
        author: Vec::with_capacity(n),
        committer: Vec::with_capacity(n),
        ctype: Vec::with_capacity(n),
        subj_end: Vec::with_capacity(n),
        subjects: String::new(),
        par_start: Vec::with_capacity(n + 1),
        parents: Vec::with_capacity(n + n / 8),
        c_add: vec![0; n],
        c_del: vec![0; n],
        ch_start: Vec::new(),
        ch_file: Vec::new(),
        ch_kind: Vec::new(),
        ch_add: Vec::new(),
        ch_del: Vec::new(),
        ren_from: Vec::new(),
        people: Vec::new(),
        paths: Vec::new(),
        f_dir: Vec::new(),
        f_lang: Vec::new(),
        dirs: Vec::new(),
        langs: Vec::new(),
    };
    for c in &raw {
        s.oid.push(c.oid.as_bytes().try_into().expect("sha1"));
        s.time.push(c.author_time);
        s.commit_time.push(c.commit_time);
        s.tz.push(c.author_tz);
        s.author.push(person(&c.author, &mut people));
        s.committer.push(person(&c.committer, &mut people));
        s.ctype.push(classify(&c.subject, c.parents.len() > 1));
        s.subjects.push_str(&c.subject);
        s.subj_end.push(s.subjects.len() as u32);
        s.par_start.push(s.parents.len() as u32);
        s.parents.extend(
            c.parents
                .iter()
                .map(|p| index.get(p).copied().unwrap_or(NO_PARENT)),
        );
    }
    // Diff jobs run along first-parent chains (newest first), not in time order:
    // a commit's parent tree is the next job's own tree, so the object cache
    // stays hot. This alone halves the tree-diff time on the Linux kernel.
    let tree = |i: usize| -> [u8; 20] { raw[i].tree.as_bytes().try_into().expect("sha1") };
    let mut jobs = Vec::with_capacity(n);
    let mut queued = vec![false; n];
    for tip in (0..n).rev() {
        let mut i = tip;
        while !queued[i] {
            queued[i] = true;
            let first_parent = raw[i].parents.first().map(|p| index.get(p).copied());
            if raw[i].parents.len() <= 1 {
                match first_parent {
                    None => jobs.push(DiffJob {
                        commit: i as u32,
                        tree: tree(i),
                        parent_tree: None,
                    }),
                    Some(Some(p)) => jobs.push(DiffJob {
                        commit: i as u32,
                        tree: tree(i),
                        parent_tree: Some(tree(p as usize)),
                    }),
                    Some(None) => {} // parent outside a shallow clone: nothing to compare with
                }
            }
            match first_parent {
                Some(Some(p)) => i = p as usize,
                _ => break,
            }
        }
    }
    s.par_start.push(s.parents.len() as u32);
    let mut best = vec![0u32; people.len()];
    let mut idents: Vec<(&String, &(u32, u32))> = by_ident.iter().collect();
    idents.sort_unstable();
    for (ident, (id, uses)) in idents {
        let name = split_ident(ident).0;
        if *uses > best[*id as usize] && !name.is_empty() {
            best[*id as usize] = *uses;
            people[*id as usize].name = name.to_owned();
        }
    }
    s.people = people;
    (s, jobs)
}

/// Blob ids of every change, kept only until line stats are computed.
pub struct ChangeBlobs {
    pub old: Vec<[u8; 20]>,
    pub new: Vec<[u8; 20]>,
    pub kinds: Vec<u8>,
    /// Where each of these (history-ordered) changes sits in the store.
    pub position: Vec<u32>,
}

impl Store {
    fn intern_path(&mut self, raw: &[u8], dirs: &mut Interner, langs: &mut Interner) -> u32 {
        let path = String::from_utf8_lossy(raw).into_owned();
        let id = self.paths.len() as u32;
        let dir = path.rfind('/').map(|i| &path[..i]).unwrap_or("");
        let name = &path[path.rfind('/').map_or(0, |i| i + 1)..];
        let ext = match name.rfind('.') {
            Some(dot) if dot > 0 => name[dot + 1..].to_ascii_lowercase(),
            _ => String::new(),
        };
        self.f_dir.push(dirs.get(dir));
        self.f_lang.push(langs.get(&language(&ext)) as u16);
        self.paths.push(path);
        id
    }

    /// Fold the tree-diff output in. Chunks arrive in job (history) order; the
    /// store wants changes grouped by commit index.
    pub fn apply_diff(&mut self, chunks: Vec<DiffChunk>) -> ChangeBlobs {
        let total: usize = chunks.iter().map(|c| c.kinds.len()).sum();
        let n = self.len();
        // (commit, chunk, offset in chunk, count, offset overall)
        let mut runs: Vec<(u32, u32, u32, u32, u32)> = Vec::new();
        let mut overall = 0u32;
        for (ci, chunk) in chunks.iter().enumerate() {
            let mut at = 0u32;
            for (commit, count) in &chunk.commits {
                runs.push((*commit, ci as u32, at, *count, overall + at));
                at += count;
            }
            overall += chunk.kinds.len() as u32;
        }
        runs.sort_unstable();

        let mut dirs = Interner::default();
        let mut langs = Interner::default();
        let mut path_ids: HashMap<&[u8], u32> = HashMap::new();
        let mut position = vec![0u32; total];
        self.ch_start = Vec::with_capacity(n + 1);
        self.ch_file = Vec::with_capacity(total);
        self.ch_kind = Vec::with_capacity(total);
        (self.paths, self.f_dir, self.f_lang) = (Vec::new(), Vec::new(), Vec::new());
        for (commit, ci, at, count, overall) in runs {
            let chunk = &chunks[ci as usize];
            while self.ch_start.len() <= commit as usize {
                self.ch_start.push(self.ch_file.len() as u32);
            }
            for k in 0..count {
                let i = (at + k) as usize;
                let raw = chunk.path(i);
                let id = match path_ids.get(raw) {
                    Some(id) => *id,
                    None => {
                        let id = self.intern_path(raw, &mut dirs, &mut langs);
                        path_ids.insert(raw, id);
                        id
                    }
                };
                position[(overall + k) as usize] = self.ch_file.len() as u32;
                self.ch_file.push(id);
                self.ch_kind.push(chunk.kinds[i]);
            }
        }
        while self.ch_start.len() <= n {
            self.ch_start.push(self.ch_file.len() as u32);
        }
        // Rename sources, as (change, old file), ordered by change.
        self.ren_from.clear();
        let mut base = 0u32;
        for chunk in &chunks {
            for (index, start, end) in &chunk.ren_from {
                let raw = &chunk.ren_arena[*start as usize..*end as usize];
                let old_file = match path_ids.get(raw) {
                    Some(id) => *id,
                    None => {
                        let id = self.intern_path(raw, &mut dirs, &mut langs);
                        path_ids.insert(raw, id);
                        id
                    }
                };
                self.ren_from
                    .push((position[(base + index) as usize], old_file));
            }
            base += chunk.kinds.len() as u32;
        }
        self.ren_from.sort_unstable();
        drop(path_ids);
        let mut blobs = ChangeBlobs {
            old: Vec::with_capacity(total),
            new: Vec::with_capacity(total),
            kinds: Vec::with_capacity(total),
            position,
        };
        for chunk in chunks {
            blobs.old.extend_from_slice(&chunk.old);
            blobs.new.extend_from_slice(&chunk.new);
            blobs.kinds.extend_from_slice(&chunk.kinds);
        }
        self.ch_add = vec![0; total];
        self.ch_del = vec![0; total];
        self.dirs = dirs.names;
        self.langs = langs.names;
        self.stage = Stage::Files;
        blobs
    }

    /// Line counts were computed in history order; file them under their commits.
    pub fn apply_lines(&mut self, blobs: &ChangeBlobs, added: &[u32], removed: &[u32]) {
        for (i, pos) in blobs.position.iter().enumerate() {
            let pos = *pos as usize;
            self.ch_add[pos] = added[i];
            self.ch_del[pos] = removed[i];
            self.ch_kind[pos] = blobs.kinds[i];
        }
        self.finish_lines();
    }

    /// Roll per-change line counts up to their commits.
    fn finish_lines(&mut self) {
        for i in 0..self.len() {
            let r = self.changes_of(i);
            self.c_add[i] = self.ch_add[r.clone()].iter().sum();
            self.c_del[i] = self.ch_del[r].iter().sum();
        }
        self.stage = Stage::Lines;
    }
}

// ------------------------------------------------------------------ indexing

pub struct Timings {
    pub walk: f64,
    pub build: f64,
    pub diff: f64,
    pub merge: f64,
    pub lines: f64,
}

#[derive(Clone)]
pub struct RepoInfo {
    /// The repository on disk. None for an archive: an index opened on its
    /// own, after the repository it was made from has been deleted.
    pub repo: Option<gix::ThreadSafeRepository>,
    pub git_dir: PathBuf,
    pub workdir: PathBuf,
    /// Full name of the ref being analysed (`refs/heads/main`), or None for HEAD.
    pub spec: Option<String>,
    pub head: ObjectId,
    pub ref_name: String,
    /// Where the index is cached; None means the user's cache directory.
    pub cache_dir: Option<PathBuf>,
}

/// The commit a ref (or HEAD) points at right now, and how to label it.
fn resolve(repo: &gix::Repository, spec: Option<&str>) -> Result<(ObjectId, String)> {
    match spec {
        Some(name) => {
            let mut reference = repo
                .find_reference(name)
                .with_context(|| format!("no ref named {name}"))?;
            let id = reference
                .peel_to_id()
                .with_context(|| format!("{name} does not point at a commit"))?
                .detach();
            Ok((id, reference.name().shorten().to_string()))
        }
        None => {
            let head = repo
                .head_id()
                .context("repository has no commits yet")?
                .detach();
            let label = match repo.head_name()? {
                Some(name) => name.shorten().to_string(),
                None => format!("detached at {}", &head.to_hex().to_string()[..8]),
            };
            Ok((head, label))
        }
    }
}

/// Open the repository containing `path`, looking at `spec` (default: HEAD).
pub fn open(path: &Path, spec: Option<&str>) -> Result<RepoInfo> {
    let repo = gix::discover(path)
        .with_context(|| format!("{} is not inside a git repository", path.display()))?;
    let (head, ref_name) = resolve(&repo, spec)?;
    // Absolute paths: `gitsanity .` must show the folder's real name, and the
    // cache key must not depend on where the command was run from.
    let absolute = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_owned());
    let git_dir = absolute(repo.git_dir());
    let workdir = repo
        .workdir()
        .map(absolute)
        .unwrap_or_else(|| git_dir.clone());
    Ok(RepoInfo {
        repo: Some(repo.into_sync()),
        git_dir,
        workdir,
        spec: spec.map(str::to_owned),
        head,
        ref_name,
        cache_dir: None,
    })
}

impl RepoInfo {
    /// Keep the cached index in `dir` instead of the user's cache directory.
    pub fn with_cache_dir(mut self, dir: PathBuf) -> Self {
        self.cache_dir = Some(dir);
        self
    }

    /// The repository for this thread, if there is one on disk.
    pub fn local(&self) -> Option<gix::Repository> {
        self.repo
            .as_ref()
            .map(gix::ThreadSafeRepository::to_thread_local)
    }

    /// Branches, tags and remote branches; none for an archive.
    pub fn refs(&self) -> Vec<RefRow> {
        self.local()
            .map(|repo| list_refs(&repo))
            .unwrap_or_default()
    }

    /// Message body (everything after the subject) of a commit. Empty for an
    /// archive, which keeps subjects only.
    pub fn commit_body(&self, oid: &[u8; 20]) -> String {
        use gix::objs::Find;
        let Some(repo) = self.local() else {
            return String::new();
        };
        let mut buf = Vec::new();
        match repo.objects.try_find(&ObjectId::from(*oid), &mut buf) {
            Ok(Some(data)) => git::message_body(data.data),
            _ => String::new(),
        }
    }

    /// Where the ref points now; differs from `head` once someone commits or pulls.
    pub fn current_tip(&self) -> Option<ObjectId> {
        resolve(&self.local()?, self.spec.as_deref())
            .ok()
            .map(|(id, _)| id)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RefKind {
    Branch,
    Tag,
    Remote,
}

#[derive(Clone)]
pub struct RefRow {
    pub kind: RefKind,
    /// Short name (`main`, `v1.2`, `origin/main`) and the full one to switch to.
    pub name: String,
    pub full_name: String,
    pub oid: [u8; 20],
    /// Author time of the commit it points at (how the store orders commits)...
    pub author_time: i64,
    /// ...and its commit time, which is what "last activity" means for a ref.
    pub time: i64,
}

/// Branches, tags and remote branches that point at a commit, newest first.
pub fn list_refs(repo: &gix::Repository) -> Vec<RefRow> {
    use gix::objs::Find;
    use gix::refs::Category;
    let mut rows = Vec::new();
    let Ok(platform) = repo.references() else {
        return rows;
    };
    let Ok(all) = platform.all() else { return rows };
    let mut buf = Vec::new();
    for mut reference in all.flatten() {
        let kind = match reference.name().category() {
            Some(Category::LocalBranch) => RefKind::Branch,
            Some(Category::Tag) => RefKind::Tag,
            Some(Category::RemoteBranch) => RefKind::Remote,
            _ => continue,
        };
        // Names are read before peeling: peeling a symbolic ref (origin/HEAD)
        // would report its target's name and list that branch twice.
        let (name, full_name) = (
            reference.name().shorten().to_string(),
            reference.name().as_bstr().to_string(),
        );
        if name.ends_with("/HEAD") {
            continue;
        }
        let Ok(id) = reference.peel_to_id() else {
            continue;
        };
        let id = id.detach();
        // Tags can point at trees or blobs; only commits are of interest here.
        let Ok(Some(data)) = repo.objects.try_find(&id, &mut buf) else {
            continue;
        };
        if data.kind != gix::object::Kind::Commit {
            continue;
        }
        let Some((author_time, time)) = git::commit_times(data.data) else {
            continue;
        };
        rows.push(RefRow {
            kind,
            name,
            full_name,
            oid: id.as_bytes().try_into().expect("sha1"),
            author_time,
            time,
        });
    }
    rows.sort_by(|a, b| b.time.cmp(&a.time).then_with(|| a.name.cmp(&b.name)));
    rows
}

impl Store {
    /// Index of the commit with this id, given its author time. (Commits are
    /// sorted by time, so this is a binary search plus a short scan.)
    pub fn find(&self, oid: &[u8; 20], author_time: i64) -> Option<usize> {
        self.range(author_time, author_time + 1)
            .find(|i| &self.oid[*i] == oid)
            .or_else(|| {
                // The author date was repaired at index time; fall back to the commit date order.
                self.oid.iter().position(|o| o == oid)
            })
    }
}

#[cfg(test)]
pub fn empty() -> Store {
    from_commits(
        Vec::new(),
        ObjectId::null(gix::hash::Kind::Sha1),
        String::new(),
    )
    .0
}

/// Run the three passes, handing each finished stage to `publish` so a UI can
/// show commits first, then files, then line counts.
pub fn index(
    info: &RepoInfo,
    progress: &Progress,
    with_lines: bool,
    mut publish: impl FnMut(Arc<Store>),
) -> Result<(Arc<Store>, Timings)> {
    let repo = info
        .repo
        .as_ref()
        .context("the repository is no longer on this device; only its index was kept")?;
    let t = Instant::now();
    let raw = git::walk(repo, &[info.head], progress);
    let walk = t.elapsed().as_secs_f64();

    let t = Instant::now();
    let (store, jobs) = from_commits(raw, info.head, info.ref_name.clone());
    let build = t.elapsed().as_secs_f64();
    publish(Arc::new(store.clone()));
    let mut store = store;

    let t = Instant::now();
    progress
        .diff_total
        .store(jobs.len() as u64, Ordering::Relaxed);
    progress.phase.store(git::PHASE_DIFF, Ordering::Relaxed);
    let chunks = git::tree_diff(repo, &jobs, progress);
    let diff = t.elapsed().as_secs_f64();
    drop(jobs);

    let t = Instant::now();
    let mut blobs = store.apply_diff(chunks);
    let merge = t.elapsed().as_secs_f64();

    let t = Instant::now();
    if with_lines {
        progress
            .line_total
            .store(blobs.old.len() as u64, Ordering::Relaxed);
        progress.phase.store(git::PHASE_LINES, Ordering::Relaxed);
        publish(Arc::new(store.clone()));
        let (mut added, mut removed) = (vec![0u32; blobs.old.len()], vec![0u32; blobs.old.len()]);
        let ChangeBlobs {
            old, new, kinds, ..
        } = &mut blobs;
        git::line_stats(repo, old, new, kinds, &mut added, &mut removed, progress);
        store.apply_lines(&blobs, &added, &removed);
    }
    let lines = t.elapsed().as_secs_f64();
    let store = Arc::new(store);
    progress.phase.store(git::PHASE_DONE, Ordering::Relaxed);
    publish(store.clone());
    Ok((
        store,
        Timings {
            walk,
            build,
            diff,
            merge,
            lines,
        },
    ))
}

/// Hand heap pages freed after indexing back to the system. Indexing a large
/// repository allocates a few gigabytes of short-lived buffers; without this a
/// long-running app keeps them mapped.
pub fn release_memory() {
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
        }
        // SAFETY: a null zone means "all zones"; the call only trims free pages.
        unsafe { malloc_zone_pressure_relief(std::ptr::null_mut(), 0) };
    }
}

// --------------------------------------------------------------------- cache

/// Where the index of this repository and ref is (or would be) saved.
pub fn cache_path(info: &RepoInfo) -> Option<PathBuf> {
    use etcetera::BaseStrategy;
    let base = match &info.cache_dir {
        Some(dir) => dir.clone(),
        None => etcetera::choose_base_strategy()
            .ok()?
            .cache_dir()
            .join("gitsanity"),
    };
    // FNV-1a of the git dir: stable, and no path characters to escape.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    // One cache file per repository and ref, so switching refs keeps both.
    for b in info
        .git_dir
        .to_string_lossy()
        .bytes()
        .chain(info.spec.as_deref().unwrap_or("HEAD").bytes())
    {
        h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
    }
    let name = info
        .workdir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    // ".gsx2": files with the checked header. Versions before it used ".gsx"
    // and would misread these.
    Some(base.join(format!("{name}-{h:016x}.gsx2")))
}

/// A finished index for exactly this HEAD, if one was saved earlier.
/// Marks a cache file and its layout. Checked before anything else is read:
/// decoding a file written with another layout would misread lengths and try
/// to allocate absurd amounts of memory.
const CACHE_MAGIC: [u8; 4] = *b"GSXC";

fn cache_codec() -> impl bincode::Options {
    use bincode::Options;
    // The limit turns a corrupt length into an error instead of an abort.
    bincode::options().with_limit(16 << 30)
}

/// A finished index for exactly this commit, if one was saved earlier. Any
/// file that is missing, damaged or from another version just means "no cache".
pub fn load_cache(info: &RepoInfo) -> Option<Store> {
    let store = read_index(&cache_path(info)?)?;
    (store.head == info.head.as_bytes()).then_some(store)
}

/// A finished index read from `path`, whatever commit it was made at.
fn read_index(path: &Path) -> Option<Store> {
    use bincode::Options;
    use std::io::Read;
    let file = std::fs::File::open(path).ok()?;
    let mut reader = std::io::BufReader::with_capacity(1 << 20, zstd::Decoder::new(file).ok()?);
    let mut header = [0u8; 8];
    reader.read_exact(&mut header).ok()?;
    if header[..4] != CACHE_MAGIC || header[4..] != VERSION.to_le_bytes() {
        return None;
    }
    let store: Store = cache_codec().deserialize_from(reader).ok()?;
    (store.version == VERSION && store.stage == Stage::Lines).then_some(store)
}

/// Open an index on its own, as an archive of a repository that is no longer
/// on disk: a phone keeps the few megabytes of index and deletes the download.
/// Everything computed from the index works; what needs the repository does
/// not (reading again, other branches, tags, commit message bodies).
pub fn open_archive(index_file: &Path, name: &str) -> Result<(RepoInfo, Store)> {
    let store = read_index(index_file).with_context(|| {
        format!(
            "{} is not an index this version can read",
            index_file.display()
        )
    })?;
    let dir = index_file.parent().unwrap_or(Path::new(".")).to_owned();
    let info = RepoInfo {
        repo: None,
        workdir: dir.join(name),
        git_dir: dir.clone(),
        spec: None,
        head: ObjectId::from(store.head),
        ref_name: store.ref_name.clone(),
        cache_dir: Some(dir),
    };
    Ok((info, store))
}

pub fn save_cache(info: &RepoInfo, store: &Store) -> Result<PathBuf> {
    use bincode::Options;
    use std::io::Write;
    let path = cache_path(info).context("no cache directory")?;
    std::fs::create_dir_all(path.parent().expect("has parent"))?;
    let tmp = path.with_extension("tmp");
    let mut enc = zstd::Encoder::new(std::fs::File::create(&tmp)?, 1)?;
    enc.multithread(4).ok();
    {
        let mut out = std::io::BufWriter::with_capacity(1 << 20, &mut enc);
        out.write_all(&CACHE_MAGIC)?;
        out.write_all(&VERSION.to_le_bytes())?;
        cache_codec().serialize_into(&mut out, store)?;
        out.flush()?;
    }
    enc.finish()?;
    std::fs::rename(&tmp, &path)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;
    use crate::git::{FLAG_BINARY, KIND_ADD, KIND_DEL, KIND_MOD, KIND_REN};
    use crate::query::{self, Filter};
    use crate::time::{Clock, Preset, Window};

    fn git(dir: &Path, date: &str, args: &[&str]) {
        let out = Command::new("git")
            .current_dir(dir)
            .args([
                "-c",
                "user.name=Ada",
                "-c",
                "user.email=ada@example.com",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .env("GIT_AUTHOR_DATE", date)
            .env("GIT_COMMITTER_DATE", date)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .expect("git is installed");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Five commits, one of them a merge, with a rename, a deletion and a binary file.
    fn fixture() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        git(d, "", &["init", "-q", "-b", "main"]);
        std::fs::create_dir(d.join("src")).unwrap();
        std::fs::write(d.join("src/a.rs"), "one\ntwo\nthree\n").unwrap();
        std::fs::write(d.join("notes.md"), "hello\n").unwrap();
        git(d, "2026-03-07T23:30:00-07:00", &["add", "."]);
        git(
            d,
            "2026-03-07T23:30:00-07:00",
            &["commit", "-q", "-m", "feat: first"],
        );

        // 00:30 in Tokyo on Mar 9 is still Mar 8 in Denver (and in UTC).
        std::fs::write(d.join("src/a.rs"), "one\n2\nthree\nfour\n").unwrap();
        std::fs::write(d.join("logo.bin"), [0u8, 1, 2, 3]).unwrap();
        git(d, "2026-03-09T00:30:00+09:00", &["add", "."]);
        git(
            d,
            "2026-03-09T00:30:00+09:00",
            &["commit", "-q", "-m", "fix(parser): second\n\nbody text"],
        );

        git(d, "", &["checkout", "-q", "-b", "side"]);
        git(
            d,
            "2026-03-10T09:00:00-06:00",
            &["mv", "notes.md", "README.md"],
        );
        git(
            d,
            "2026-03-10T09:00:00-06:00",
            &["commit", "-q", "-m", "docs: rename notes"],
        );
        git(d, "", &["checkout", "-q", "main"]);
        git(d, "2026-03-10T10:00:00-06:00", &["rm", "-q", "logo.bin"]);
        git(
            d,
            "2026-03-10T10:00:00-06:00",
            &["commit", "-q", "-m", "remove logo"],
        );
        git(
            d,
            "2026-03-11T12:00:00-06:00",
            &[
                "merge",
                "-q",
                "--no-ff",
                "side",
                "-m",
                "Merge branch 'side'",
            ],
        );
        tmp
    }

    #[test]
    fn indexes_a_small_repository_end_to_end() {
        let tmp = fixture();
        let info = open(tmp.path(), None).unwrap();
        assert_eq!(info.ref_name, "main");
        let (s, _) = index(&info, &Progress::default(), true, |_| {}).unwrap();

        assert_eq!(s.len(), 5);
        assert_eq!(s.stage, Stage::Lines);
        assert_eq!(s.people.len(), 1);
        assert_eq!(s.people[0].name, "Ada");
        let subjects: Vec<&str> = (0..5).map(|i| s.subject(i)).collect();
        assert_eq!(
            subjects,
            [
                "feat: first",
                "fix(parser): second",
                "docs: rename notes",
                "remove logo",
                "Merge branch 'side'"
            ]
        );
        let types: Vec<&str> = s.ctype.iter().map(|t| COMMIT_TYPES[*t as usize]).collect();
        assert_eq!(types, ["feat", "fix", "docs", "other", "merge"]);
        assert_eq!(s.tz, [-420, 540, -360, -360, -360]);

        let change = |i: usize| -> Vec<(&str, u8, u32, u32)> {
            let mut v: Vec<_> = s
                .changes_of(i)
                .map(|c| {
                    (
                        s.paths[s.ch_file[c] as usize].as_str(),
                        s.ch_kind[c],
                        s.ch_add[c],
                        s.ch_del[c],
                    )
                })
                .collect();
            v.sort();
            v
        };
        assert_eq!(
            change(0),
            [("notes.md", KIND_ADD, 1, 0), ("src/a.rs", KIND_ADD, 3, 0)]
        );
        assert_eq!(
            change(1),
            [
                ("logo.bin", KIND_ADD | FLAG_BINARY, 0, 0),
                ("src/a.rs", KIND_MOD, 2, 1)
            ]
        );
        assert_eq!(change(2), [("README.md", KIND_REN, 0, 0)]);
        assert_eq!(change(3), [("logo.bin", KIND_DEL | FLAG_BINARY, 0, 0)]);
        assert!(change(4).is_empty(), "merges carry no file changes");
        assert_eq!(
            (s.c_add.iter().sum::<u32>(), s.c_del.iter().sum::<u32>()),
            (6, 1)
        );
        assert_eq!(s.parents_of(4).len(), 2);

        // The store survives serialisation (what the on-disk cache does).
        let bytes = bincode::serialize(&*s).unwrap();
        let back: Store = bincode::deserialize(&bytes).unwrap();
        assert_eq!(back.subjects, s.subjects);
        assert_eq!(back.ch_add, s.ch_add);
    }

    #[test]
    fn lists_refs_and_indexes_another_branch() {
        let tmp = fixture();
        git(tmp.path(), "", &["tag", "v1", "side"]);
        let info = open(tmp.path(), None).unwrap();
        let refs = info.refs();
        let mut names: Vec<(&str, RefKind)> =
            refs.iter().map(|r| (r.name.as_str(), r.kind)).collect();
        names.sort_by_key(|n| n.0);
        assert_eq!(
            names,
            [
                ("main", RefKind::Branch),
                ("side", RefKind::Branch),
                ("v1", RefKind::Tag)
            ]
        );

        // `side` stops before the logo removal and the merge.
        let side = open(tmp.path(), Some("refs/heads/side")).unwrap();
        assert_eq!(side.ref_name, "side");
        let (s, _) = index(&side, &Progress::default(), true, |_| {}).unwrap();
        let subjects: Vec<&str> = (0..s.len()).map(|i| s.subject(i)).collect();
        assert_eq!(
            subjects,
            ["feat: first", "fix(parser): second", "docs: rename notes"]
        );
        // Every ref's commit can be located in the store it belongs to.
        let tag = refs.iter().find(|r| r.name == "v1").unwrap();
        assert_eq!(
            s.find(&tag.oid, tag.author_time).map(|i| s.subject(i)),
            Some("docs: rename notes")
        );
        assert!(open(tmp.path(), Some("refs/heads/nope")).is_err());

        // A new commit moves the tip; that is what live refresh watches for.
        assert_eq!(info.current_tip(), Some(info.head));
        std::fs::write(tmp.path().join("new.txt"), "x\n").unwrap();
        git(tmp.path(), "2026-03-12T09:00:00-06:00", &["add", "."]);
        git(
            tmp.path(),
            "2026-03-12T09:00:00-06:00",
            &["commit", "-q", "-m", "later"],
        );
        assert_ne!(info.current_tip(), Some(info.head));
    }

    #[test]
    fn cache_round_trips_and_rejects_foreign_files() {
        let tmp = fixture();
        let cache = tempfile::tempdir().unwrap();
        let info = open(tmp.path(), None)
            .unwrap()
            .with_cache_dir(cache.path().to_owned());
        assert!(load_cache(&info).is_none(), "nothing saved yet");
        let (s, _) = index(&info, &Progress::default(), true, |_| {}).unwrap();
        let file = save_cache(&info, &s).unwrap();
        assert!(file.starts_with(cache.path()));
        let back = load_cache(&info).expect("loads what was saved");
        assert_eq!(
            (back.len(), &back.subjects, &back.ren_from),
            (s.len(), &s.subjects, &s.ren_from)
        );

        // A file in some other layout (an older version, or damaged) is ignored, not trusted.
        let mut enc = zstd::Encoder::new(std::fs::File::create(&file).unwrap(), 1).unwrap();
        std::io::Write::write_all(&mut enc, &[0xff; 4096]).unwrap();
        enc.finish().unwrap();
        assert!(load_cache(&info).is_none());
        std::fs::write(&file, b"not even compressed").unwrap();
        assert!(load_cache(&info).is_none());

        // A cache for another commit is not used either.
        save_cache(&info, &s).unwrap();
        std::fs::write(tmp.path().join("more.txt"), "x\n").unwrap();
        git(tmp.path(), "2026-03-13T09:00:00-06:00", &["add", "."]);
        git(
            tmp.path(),
            "2026-03-13T09:00:00-06:00",
            &["commit", "-q", "-m", "moved on"],
        );
        let moved = open(tmp.path(), None)
            .unwrap()
            .with_cache_dir(cache.path().to_owned());
        assert!(load_cache(&moved).is_none());
    }

    #[test]
    fn an_index_opens_as_an_archive_after_its_repository_is_gone() {
        let tmp = fixture();
        let cache = tempfile::tempdir().unwrap();
        let info = open(tmp.path(), None)
            .unwrap()
            .with_cache_dir(cache.path().to_owned());
        let (s, _) = index(&info, &Progress::default(), true, |_| {}).unwrap();
        let saved = save_cache(&info, &s).unwrap();
        assert_eq!(cache_path(&info).as_deref(), Some(saved.as_path()));

        // Keep the index under a name of our choosing and delete the repository.
        let kept = cache.path().join("kept.gsx2");
        std::fs::copy(&saved, &kept).unwrap();
        drop(info);
        drop(tmp);

        let (archive, back) = open_archive(&kept, "fixture").unwrap();
        assert!(archive.repo.is_none());
        assert_eq!(archive.ref_name, "main");
        assert_eq!(archive.head.as_bytes(), s.head);
        assert_eq!(archive.workdir.file_name().unwrap(), "fixture");
        assert_eq!(
            (back.len(), &back.subjects, &back.c_add, &back.c_del),
            (s.len(), &s.subjects, &s.c_add, &s.c_del)
        );
        // What needs the repository answers with nothing instead of failing.
        assert!(archive.refs().is_empty());
        assert!(archive.current_tip().is_none());
        assert_eq!(archive.commit_body(&back.oid[0]), "");
        let again = index(&archive, &Progress::default(), true, |_| {});
        assert!(again.is_err(), "an archive cannot be read again");

        // A file that is not an index is refused with a message.
        std::fs::write(&kept, b"not an index").unwrap();
        assert!(open_archive(&kept, "fixture").is_err());
    }

    #[test]
    fn commits_made_in_the_same_second_stay_in_history_order() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        git(d, "", &["init", "-q", "-b", "main"]);
        let when = "2026-03-07T12:00:00+00:00";
        for n in 1..=12 {
            std::fs::write(d.join("f.txt"), format!("{n}\n")).unwrap();
            git(d, when, &["add", "."]);
            git(d, when, &["commit", "-q", "-m", &format!("step {n}")]);
        }
        let info = open(d, None).unwrap();
        let (s, _) = index(&info, &Progress::default(), true, |_| {}).unwrap();
        let subjects: Vec<String> = (0..s.len()).map(|i| s.subject(i).to_owned()).collect();
        let expected: Vec<String> = (1..=12).map(|n| format!("step {n}")).collect();
        assert_eq!(
            subjects, expected,
            "oldest first, each commit after its parent"
        );
    }

    #[test]
    fn days_follow_the_viewers_time_zone() {
        let tmp = fixture();
        let info = open(tmp.path(), None).unwrap();
        let (s, _) = index(&info, &Progress::default(), true, |_| {}).unwrap();
        let now = *s.time.last().unwrap();
        let per_day = |zone: &str| {
            let clock = Clock::named(zone).unwrap();
            let bounds = query::bounds(&s, &clock, now);
            let w = Window::ending(&clock, Preset::All, bounds.last_day, bounds);
            let sum = query::summarize(&s, &clock, &w, bounds, &Filter::default(), "", 100);
            (w.label(), sum.daily, sum.totals.commits)
        };
        // Denver: Mar 7 (23:30), Mar 8 (the commit made in Tokyo, 08:30 local, on the DST day), Mar 10 twice, Mar 11.
        assert_eq!(
            per_day("America/Denver"),
            ("Mar 7 – Mar 11, 2026".to_owned(), vec![1, 1, 0, 2, 1], 5)
        );
        // In Tokyo every one of them lands a calendar day later.
        assert_eq!(
            per_day("Asia/Tokyo"),
            ("Mar 8 – Mar 12, 2026".to_owned(), vec![1, 1, 0, 2, 1], 5)
        );
        // UTC, which is what the old day_sk rollups used.
        assert_eq!(
            per_day("UTC"),
            ("Mar 8 – Mar 11, 2026".to_owned(), vec![2, 0, 2, 1], 5)
        );

        // A path filter narrows commits, files and line counts to that file or folder.
        let clock = Clock::named("UTC").unwrap();
        let bounds = query::bounds(&s, &clock, now);
        let w = Window::ending(&clock, Preset::All, bounds.last_day, bounds);
        let only = |path: &str| {
            let filter = Filter {
                author: None,
                path: Some(path.to_owned()),
                ..Default::default()
            };
            let sum = query::summarize(&s, &clock, &w, bounds, &filter, "", 100);
            (
                sum.totals.commits,
                sum.totals.files,
                sum.totals.added,
                sum.totals.removed,
            )
        };
        assert_eq!(only("src/"), (2, 1, 5, 1));
        assert_eq!(only("src/a.rs"), (2, 1, 5, 1));
        assert_eq!(only("notes.md"), (1, 1, 1, 0));
        assert_eq!(only("missing/"), (0, 0, 0, 0));

        // File lifecycle: the rename retires notes.md, the deletion retires logo.bin.
        let health = query::file_health(&s, &w);
        let alive_then: Vec<&str> = s
            .ren_from
            .iter()
            .map(|r| s.paths[r.1 as usize].as_str())
            .collect();
        assert_eq!(alive_then, ["notes.md"], "rename source is recorded");
        assert_eq!(health.alive, 2, "src/a.rs and README.md");
        assert_eq!(health.staleness.iter().sum::<u32>(), 2);
        let mut added: Vec<&str> = health
            .new_files
            .iter()
            .map(|n| s.paths[n.0 as usize].as_str())
            .collect();
        added.sort();
        assert_eq!(added, ["logo.bin", "notes.md", "src/a.rs"]);

        // Second-pass extras: who renamed, deleted and added what, and the stream.
        let all = query::summarize(&s, &clock, &w, bounds, &Filter::default(), "", 100);
        let extras = query::extras(&s, &w, &Filter::default(), &all, 15);
        let names = |rows: &[query::FileEvents]| {
            rows.iter()
                .map(|r| (s.paths[r.0 as usize].as_str(), r.1))
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&extras.top_renamed), [("README.md", 1)]);
        assert_eq!(names(&extras.top_deleted), [("logo.bin", 1)]);
        assert_eq!(extras.top_added.len(), 3);
        assert_eq!(extras.stream.len(), 1);
        assert_eq!(
            extras.stream[0].1.iter().sum::<u32>(),
            5,
            "every commit lands in the stream"
        );
        assert_eq!(
            extras.attributed.iter().map(|a| a.1).sum::<u64>(),
            4,
            "the merge has no files to attribute"
        );
        assert!(
            query::is_vendored("vendor/x.rb")
                && query::is_vendored("a/third_party/y.c")
                && !query::is_vendored("src/vendors.rs")
        );
        assert!(
            query::is_generated("api/generated/types.ts") && !query::is_generated("src/gene.rs")
        );

        // Searching by local date finds what the user sees on that date.
        let clock = Clock::named("America/Denver").unwrap();
        let bounds = query::bounds(&s, &clock, now);
        let w = Window::ending(&clock, Preset::All, bounds.last_day, bounds);
        let found = query::summarize(
            &s,
            &clock,
            &w,
            bounds,
            &Filter::default(),
            "2026-03-07",
            100,
        );
        assert_eq!(found.commits.len(), 1);
        assert_eq!(s.subject(found.commits[0] as usize), "feat: first");
    }
}
