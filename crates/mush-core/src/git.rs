//! Reading the repository the way a glance needs it: which branch, how dirty,
//! how many lines. One `git` process per question, cached by the caller — the
//! UI never shells out while painting (docs/mush.md §8).
//!
//! Everything here is best-effort: a workspace that is not a repository, or a
//! `git` binary that is missing, answers `None` rather than failing a caller.
//!
//! Every child is started through [`scrub`]: git does not talk to the provider,
//! so mush's credential is not in the environment it is handed (finding C1).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};

use crate::secrets::scrub;

/// The line delta of some change set. git's counts are 64-bit, so a diff of
/// billions of lines is reported, not truncated to `±0` by a failed parse.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stat {
    pub files: u64,
    pub added: u64,
    pub removed: u64,
}

impl Stat {
    pub fn is_empty(&self) -> bool {
        self.files == 0 && self.added == 0 && self.removed == 0
    }

    /// `+12−3`, or `±0` when nothing changed.
    pub fn compact(&self) -> String {
        if self.is_empty() {
            "±0".to_string()
        } else {
            format!("+{}−{}", self.added, self.removed)
        }
    }
}

/// What the main worktree looks like right now: its branch, how many paths have
/// uncommitted changes, and the uncommitted line delta against `HEAD`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RepoStatus {
    pub branch: String,
    pub dirty: usize,
    pub stat: Stat,
}

/// One read-only `git` call, with the terminal untouched (`output()`, never
/// `status()`: the TUI owns stdout). `None` on any failure, including a missing
/// git.
///
/// `LC_ALL=C` keeps the output parseable: a localized `--shortstat` would not
/// match the English words the parser knows, and would read as `±0`.
///
/// The one place the reading half starts a child: [`git`] and [`git_bytes`]
/// differ only in what they make of the answer, and the command line is spelled
/// once instead of twice. (The writing half is `run_named`, which wants the
/// error text an `Option` here throws away.)
///
/// The status is the caller's to read: [`git_output`] filters it, and
/// [`is_ancestor`] — whose *no* is exit status 1, not a failure — needs the
/// status itself.
fn git_raw(dir: &Path, args: &[&str]) -> Option<std::process::Output> {
    let mut command = Command::new("git");
    command.arg("-C").arg(dir).args(args).env("LC_ALL", "C");
    scrub(&mut command).output().ok()
}

/// [`git_raw`] for a question whose only answers are a success and a refusal:
/// every other exit is folded into `None`, which no caller may read as an
/// answer.
fn git_output(dir: &Path, args: &[&str]) -> Option<std::process::Output> {
    let output = git_raw(dir, args)?;
    if !output.status.success() {
        return None;
    }
    Some(output)
}

/// [`git_output`] as a line answer: the stdout, decoded and with its end
/// trimmed.
///
/// Only the *end* is trimmed: the trailing newline is the one whitespace git
/// adds to an answer, while the front of an answer is data. `git status
/// --porcelain` puts the `XY` status code first, so a tracked edit in the
/// worktree begins with a space (` M a.txt`) — the index column, which is not
/// padding. A leading `trim()` ate that column from the *first* line only, and
/// every positional read on it moved one byte left: the code became the
/// worktree column and the path lost its first character (a ` M lib/sub` line
/// named `ib/sub`), which is a name no file has. A path is not a token.
///
/// The one answer that is not lines — `git status --porcelain -z`, whose paths
/// must arrive byte-exact — is read by [`git_bytes`] beside this helper rather
/// than folded into it: "a line answer, its trailing newline gone" is this
/// helper's whole contract, and a NUL-separated answer has no trailing newline
/// to trim and no `String` to be. Both start their child through
/// [`git_output`].
fn git(dir: &Path, args: &[&str]) -> Option<String> {
    Some(
        String::from_utf8_lossy(&git_output(dir, args)?.stdout)
            .trim_end()
            .to_string(),
    )
}

/// [`git_output`] as raw bytes, for the one question whose answer is not lines:
/// `git status --porcelain=v1 -z` separates entries with a NUL and prints every
/// path verbatim, so the bytes *are* the names and nothing may be decoded,
/// trimmed, or split before [`changes`] has them field by field.
fn git_bytes(dir: &Path, args: &[&str]) -> Option<Vec<u8>> {
    Some(git_output(dir, args)?.stdout)
}

/// The reason `run` gives when the git process could not be started at all.
///
/// It is a constant because [`has_commits`] has to tell "git answered no" from
/// "git never answered", and comparing a bare string literal would make that
/// decision depend on a copy of the text: rename the message in `run` and a
/// machine with no git would report itself as a repository without commits.
pub const GIT_UNAVAILABLE: &str = "git binary unavailable";

/// Run a git command that *changes* the repository and return its trimmed
/// stdout. Unlike [`status`] and friends this can fail for a reason the human
/// needs to read (a merge conflict, a worktree that is still checked out), so
/// the error carries git's own message instead of collapsing to `None`.
pub fn run(dir: &Path, args: &[&str]) -> Result<String, String> {
    run_named(dir, args.first().copied().unwrap_or(""), args)
}

/// [`run`] with the failing command named by the caller. The one failure git
/// itself says nothing more about is a nonzero exit with both streams empty,
/// and there the argv is not enough: `git worktree add`'s first word names a
/// subcommand group, so it would read `git worktree failed` while the human
/// needs the verb that failed. The name is passed in, never matched back out of
/// the error text — a reworded message here would silently retire such a match
/// (see [`GIT_UNAVAILABLE`] for what a copy of a message costs).
///
/// The one invocation style for mutating verbs: `-C` so the caller names the
/// repository, and `LC_ALL=C` so a conflict or error reads the same everywhere.
fn run_named(dir: &Path, name: &str, args: &[&str]) -> Result<String, String> {
    let mut command = Command::new("git");
    command.arg("-C").arg(dir).args(args).env("LC_ALL", "C");
    let output = scrub(&mut command)
        .output()
        .map_err(|_| GIT_UNAVAILABLE.to_string())?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = if stderr.is_empty() { stdout } else { stderr };
        return Err(if detail.is_empty() {
            format!("git {name} failed")
        } else {
            detail
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// The subject line of the commit `name` points at.
///
/// This is how a worktree left behind by an earlier session is identified: the
/// commit mush made for it carries the agent's id, the task it was given, and
/// how the run ended, so the UI can show a real brief instead of a placeholder.
pub fn subject_of(dir: &Path, name: &str) -> Option<String> {
    let sha = resolve(dir, name)?;
    let subject = git(dir, &["log", "-1", "--format=%s", &sha])?;
    if subject.is_empty() {
        None
    } else {
        Some(subject)
    }
}

/// The checked-out branch, or `None` when detached or outside a repository.
pub fn branch(dir: &Path) -> Option<String> {
    let name = git(dir, &["symbolic-ref", "--short", "-q", "HEAD"])?;
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

/// Uncommitted work in a worktree. Untracked files count as dirty paths but not
/// as line changes — they have no committed counterpart to diff against.
pub fn status(dir: &Path) -> Option<RepoStatus> {
    Some(RepoStatus {
        branch: branch(dir).unwrap_or_default(),
        // A checkout is not dirty because of what it generated: every path the
        // project's own ignore rules cover is deliberately not theirs to
        // commit. The reclaim probe reads those paths for itself — for a
        // worktree they are work no commit can keep (finding F1).
        dirty: changes(dir)?
            .iter()
            .filter(|change| !change.ignored)
            .count(),
        stat: diff_stat(dir, &["diff", "--shortstat", "HEAD"]).unwrap_or_default(),
    })
}

/// One path `git status --porcelain=v1 -z --ignored=matching` reports in `dir`:
/// its name, and whether it is there only because an ignore rule covers it (an
/// `!!` entry).
///
/// `path` is the name as git printed it, not a quoted spelling of it: with `-z`
/// there is no quoting to undo, so a name holding ` -> `, a space, or a
/// non-ASCII byte arrives whole — and a name whose bytes are not valid UTF-8 is
/// decoded lossily rather than dropped ([`changes`] argues that choice).
///
/// Telling the ignored half apart is what lets one reading answer both
/// questions the tree asks of a checkout: whether a commit would take anything
/// from it, and whether it holds paths a commit *cannot* keep. `git status
/// --porcelain` alone answers only the first — a run whose whole deliverable
/// matched the repository's own `.gitignore` read as "clean — nothing changed"
/// and was swept, taking the only copy (finding F1). `--ignored=matching` names
/// an ignored directory once instead of every file inside it, which is the
/// reading a whole ignored tree needs.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Change {
    path: String,
    ignored: bool,
}

/// The paths git reports in `dir`, in its own order: tracked edits and untracked
/// files first, the ignored ones after them. One process and one parse, so the
/// reclaim probe and [`commit_all`] cannot disagree about whether a run changed
/// anything (finding F1).
///
/// The answer is read in git's *machine* format, `--porcelain=v1 -z`, not the
/// human porcelain. The line format was ambiguous twice over. A rename's new
/// name is a filename and may itself contain ` -> `, so `R  old -> a -> b.txt`
/// right-split to `b.txt"` — a name no file has (#246, which fixed the
/// neighbouring off-by-one and left this one open). And with `core.quotePath`
/// at its default git C-quotes any path holding a non-ASCII or control byte, so
/// `café.txt` arrived as `"caf\303\251.txt"`; that quoted text is what
/// `Change.path` held and what a human read in every sentence built from it
/// ([`kept_checkout`]'s ignored paths, [`commit_all`]'s `Ignored` list, the
/// row's paths). In `-z` there is no quoting to undo and no separator to guess
/// at: a rename or copy entry is `XY new` in its own field and the *old* name
/// in the next NUL-separated one (measured on git 2.55: `git mv old "a ->
/// b.txt"` reads `R  a -> b.txt\0old\0`), which is consumed with it and never
/// becomes an entry of its own.
///
/// **A name need not be valid UTF-8, and `Change.path` is a `String`.** The
/// bytes are decoded the way every other git answer in this file is —
/// [`git`]'s `String::from_utf8_lossy` — so such a name reads with U+FFFD in
/// place of each bad byte. Skipping the entry was the alternative, and it is
/// the dangerous one: `status().dirty` is this list minus the ignored half, so
/// a checkout whose only uncommitted work has a non-UTF-8 name would read
/// *clean* — the answer that lets the reclaim sweep delete the only copy
/// (finding F1). A replacement character is a wrong name in a sentence a human
/// reads; a skipped entry is a wrong answer about whether work exists. The
/// path is never handed back to git as an argument, so nothing downstream
/// depends on the lossy spelling resolving.
fn changes(dir: &Path) -> Option<Vec<Change>> {
    let listing = git_bytes(
        dir,
        &["status", "--porcelain=v1", "-z", "--ignored=matching"],
    )?;
    // NUL cannot occur inside a path, and a lossy decode maps no byte *to* a
    // NUL, so splitting after the decode cuts exactly where git put the fields.
    let listing = String::from_utf8_lossy(&listing);
    let mut fields = listing.split('\0');
    let mut found = Vec::new();
    while let Some(field) = fields.next() {
        // The listing ends with the NUL after its last entry, whose split
        // leaves one empty field; a path cannot be empty, so nothing else is
        // skipped.
        if field.is_empty() {
            continue;
        }
        // Read from the entry's first byte, which is why [`git_bytes`] does not
        // trim: `XY` leads the field, and a ` M path` entry's index column is
        // data, not padding — the trim that used to eat it named `ib/sub`.
        let code = field.get(..2).unwrap_or("");
        // The name follows `XY `, from byte 3 on. There is no separator to look
        // for: whatever follows is the name, ` -> ` included.
        let path = field.get(3..).unwrap_or("");
        // A rename or copy is the one entry that carries two names; the second
        // field is the name it came from, already accounted for by this entry.
        if matches!(code.as_bytes().first(), Some(b'R' | b'C')) {
            fields.next();
        }
        found.push(Change {
            path: path.to_string(),
            ignored: code == "!!",
        });
    }
    Some(found)
}

/// The first one or two of `paths`, and a count for the rest: `a.txt`,
/// `a.txt, b.txt`, `a.txt, b.txt and 3 more`. A row's sentence has to say what
/// the work is without listing a whole ignored directory (H10's habit).
pub fn named_paths(paths: &[String]) -> String {
    match paths {
        [] => String::new(),
        [one] => one.clone(),
        [one, two] => format!("{one}, {two}"),
        [one, two, rest @ ..] => format!("{one}, {two} and {} more", rest.len()),
    }
}

/// Why a checkout [`probe`] cannot remove must stay, in words a human can act
/// on: what is in it and, when the paths are ones no commit can keep, which
/// ones — the ignored half is the part a `git add -A` would silently drop, so
/// it is the part a deletion would destroy (finding F1).
fn kept_checkout(rel: &str, found: &[Change]) -> String {
    let ignored: Vec<String> = found
        .iter()
        .filter(|change| change.ignored)
        .map(|change| change.path.clone())
        .collect();
    let uncommitted = found.len() - ignored.len();
    match (uncommitted, ignored.len()) {
        (0, count) => format!(
            "{rel} holds {}, which a commit cannot keep: {} — land or discard it by hand",
            counted(count as u64, "ignored path", "ignored paths"),
            named_paths(&ignored)
        ),
        (count, 0) => format!(
            "{rel} has {} in it",
            counted(count as u64, "uncommitted path", "uncommitted paths")
        ),
        (count, ignored_count) => format!(
            "{rel} has {} and {} in it: {}",
            counted(count as u64, "uncommitted path", "uncommitted paths"),
            counted(ignored_count as u64, "ignored path", "ignored paths"),
            named_paths(&ignored)
        ),
    }
}

/// The work a branch adds on top of its base: exactly that branch's own commits,
/// even when it was branched from another agent's branch (the merge-base is the
/// point it forked from, so nested work is never counted twice).
///
/// Both names are resolved to commit ids first: a branch name is untrusted
/// input, and git would read one that begins with `-` (say
/// `--output=/tmp/x`) as an option to `diff` rather than as a revision.
pub fn branch_stat(dir: &Path, base: &str, branch: &str) -> Option<Stat> {
    let base = resolve(dir, base)?;
    let branch = resolve(dir, branch)?;
    diff_stat(dir, &["diff", "--shortstat", &format!("{base}...{branch}")])
}

/// Where an isolated agent's worktree lives, under the repository root. This
/// constant is the *only* spelling of that directory: the path a worktree is
/// created at, the path a row prints, and the path `/discard` removes used to be
/// three separate `format!`s, and a divergence between them is a worktree nobody
/// can reclaim (docs/refactor.md §3.6).
pub const WORKTREE_DIR: &str = ".mush/wt";

/// The worktree of agent `id`, relative to the repository root:
/// `<WORKTREE_DIR>/<id>`. One spelling, shared by the path a worktree is
/// created at, the path a row prints, and the path `/discard` removes — three
/// `format!`s used to drift (docs/refactor.md §3.6, R27).
pub fn worktree_rel(id: u64) -> String {
    format!("{WORKTREE_DIR}/{id}")
}

/// The worktree of agent `id`: `<root>/.mush/wt/<id>`.
pub fn worktree_path(root: &Path, id: u64) -> PathBuf {
    root.join(worktree_rel(id))
}

/// The directory every agent worktree lives under: `<root>/.mush/wt`.
///
/// The directory half of [`worktree_path`]'s spelling, for the reader that
/// wants the place rather than one child's checkout in it: the workspace's
/// file roads refuse to list, read or write anywhere in it, because every
/// entry under it is a sibling actor's own tree
/// (`workspace::Workspace::is_worktree_path`).
pub fn worktree_dir(root: &Path) -> PathBuf {
    root.join(WORKTREE_DIR)
}

/// The branch namespace every isolated agent's branch lives in: `mush/<id>`.
/// One spelling, for the same reason [`WORKTREE_DIR`] is one: the name a
/// worktree is created on, the id read back out of it, and the ref prefix
/// [`isolated_ids`] asks git for used to be three copies — and a divergence
/// between them is a branch nobody can find or reclaim.
const BRANCH_PREFIX: &str = "mush/";

/// The branch an isolated agent's worktree is checked out on: `mush/<id>`.
/// Mush creates it and mush reclaims it, so its name is not the human's to
/// choose — [`worktree_id`] reads the id back out of it.
pub fn branch_name(id: u64) -> String {
    format!("{BRANCH_PREFIX}{id}")
}

/// How many isolated worktrees one repository may hold before an isolated spawn
/// is refused (finding H10, H17).
///
/// The number is deliberately above the window of children a reaped session
/// keeps: the cap bounds what a run leaves on disk, and it must never be the
/// thing that refuses a delegation the history could still hold. It counts
/// checkouts that are **not landable** by the sweep's own question: every
/// worktree a tree has published against that node's own base and fork, and one
/// no tree names against `HEAD` with no fork ([`unlandable`], finding F7) — so
/// work already merged, and a nested child merged into the branch its node
/// names, never spends a slot.
///
/// The tree publishes its nodes' answers because the spawn road holds no tree
/// handle: `WorktreeFacts` is that book — filled by one walk of the tree on
/// every git read ([`PublishedFacts::set`]): each node's base (`App::fork_base`)
/// and the fork revision it was created at. It is replaced whole, and cleared
/// when the guard drops, so a later tree on the same root is never judged by
/// this one's nodes. A worktree the book does not name — a leftover found on
/// disk, an agent restored without a base — is asked against `HEAD` with no
/// fork, the conservative side of the same question, and a refusal says which
/// of the two its number came from.
///
/// A checkout whose only leftover is ignored paths spends one unless its
/// branch is landed — every commit of it in the base, by ancestry or as a copy
/// — and the branch gave the base a commit of its own ([`reclaimable`]'s own
/// second question): then the tracked work is in the base and the paths a
/// commit cannot keep go with the checkout (the trade [`reclaim`] names). What
/// still spends one is the ignored-only checkout of a run that committed
/// nothing, whose paths may be all it made — finding F1's rule keeps that
/// checkout, and the slot is its visible price.
pub const MAX_WORKTREES: usize = 70;

/// The largest agent id the id space can hold: `u64::MAX - 2`.
///
/// A holdable id needs a floor above it the counter can *count from*, because
/// mush keeps that floor for as long as the id is named and the draw that takes
/// the next id adds one more: `id + 1` at the floor has to stay below
/// `u64::MAX`. At `u64::MAX - 1` the floor is `u64::MAX`, where the next draw's
/// `+ 1` overflows — a panic in a debug build, and in release a wrap onto the
/// root's own id `0` — and a draw at such a floor hands out a name
/// [`worktree_id`] cannot read back, so that child would get no row and no
/// reclaim. `u64::MAX` itself has nothing above it at all. The id space
/// therefore ends two below the `u64` ceiling, and every door an outside id
/// passes — a `mush/<id>` branch name, a stored session row — refuses a larger
/// one rather than spending the space.
pub const MAX_AGENT_ID: u64 = u64::MAX - 2;

/// The agent id in a `mush/<id>` branch name, `None` for any other name.
///
/// A branch the human made by hand must not be adopted as mush's leftover, so
/// everything that is not exactly this shape stays unnamed. Neither does a name
/// above [`MAX_AGENT_ID`]: mush keeps a floor one past the largest id the
/// repository has named, and the draw that takes the next id adds one more, so
/// an id the counter cannot be kept above leaves no room to count from.
/// `mush/18446744073709551615` has no `id + 1` at all — the add itself
/// overflows, an `attempt to add with overflow` in a debug build — and
/// `mush/18446744073709551614` has a floor of `u64::MAX`, where the next draw's
/// `+ 1` overflows: in release it wraps, and the child after the last draw
/// lands on the root's own id `0`. Refusing the name here — where every road
/// from a branch to an id passes — keeps the floor usable; `saturating_add` at
/// the reservation sites is the belt for the roads a hand-edited file reaches.
///
/// Callers that need to tell a refusable name from a branch that was never
/// mush's ask [`is_child_branch`].
pub fn worktree_id(branch: &str) -> Option<u64> {
    branch
        .strip_prefix(BRANCH_PREFIX)?
        .parse()
        .ok()
        .filter(|id| *id <= MAX_AGENT_ID)
}

/// Whether `branch` sits in mush's own branch namespace — `mush/<…>`, the shape
/// a child's branch is given. A name here that [`worktree_id`] refuses is not a
/// child's, and it is not another program's either: a caller names it for the
/// human, rather than passing it over in silence as a branch that was never
/// mush's.
pub fn is_child_branch(branch: &str) -> bool {
    branch.starts_with(BRANCH_PREFIX)
}

/// One entry of `git worktree list --porcelain`: where the checkout is, the
/// branch that is out (absent when HEAD is detached), and — for mush's own
/// `mush/<id>` worktrees — the agent id, so a worktree left behind by an
/// earlier session is registered under the id its branch claims.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Worktree {
    pub path: PathBuf,
    pub branch: Option<String>,
    pub id: Option<u64>,
}

impl Worktree {
    /// Whether the checkout is really there. Git's registry entry outlives the
    /// directory — that is how `git worktree list` keeps naming a worktree a
    /// human deleted with `rm -rf` — so a caller must ask this before treating
    /// one as work on disk (finding P13).
    pub fn on_disk(&self) -> bool {
        self.path.exists()
    }
}

/// Every worktree of the repository at `dir`, in git's order (the main checkout
/// first). `None` when git is missing, fails, or `dir` is not a repository: a
/// caller that cannot ask git has no worktrees to reclaim, and must leave the
/// ones it already knows about alone rather than drop them.
pub fn worktrees(dir: &Path) -> Option<Vec<Worktree>> {
    let text = git(dir, &["worktree", "list", "--porcelain"])?;
    Some(parse_worktrees(&text))
}

/// Parse `git worktree list --porcelain`: blank-line-separated blocks, each
/// starting with `worktree <path>` and carrying `branch refs/heads/<name>` when
/// a branch is out. A detached or bare worktree simply has no branch line, and
/// that is not an error — it is a worktree with nothing for mush to name. Pure,
/// so the shapes git can emit are testable without a repository.
pub fn parse_worktrees(text: &str) -> Vec<Worktree> {
    text.split("\n\n")
        .filter_map(|block| {
            let mut path = None;
            let mut branch = None;
            for line in block.lines() {
                if let Some(rest) = line.strip_prefix("worktree ") {
                    path = Some(PathBuf::from(rest));
                } else if let Some(rest) = line.strip_prefix("branch refs/heads/") {
                    branch = Some(rest.to_string());
                }
            }
            // A block without a path is not a worktree: a stray blank line at
            // the end of the listing must not become an entry pointing nowhere.
            let path = path?;
            let id = branch.as_deref().and_then(worktree_id);
            Some(Worktree { path, branch, id })
        })
        .collect()
}

/// Whether the repository at `dir` has a commit at all. A fresh `git init` does
/// not, and there is nothing to branch an isolated agent from — a caller asks
/// this *before* trying, so it can report that instead of relaying whatever
/// `worktree add` says about an unborn HEAD.
///
/// `Some(false)` is git answering "no", `None` is git not answering at all (no
/// binary). The two want different words in front of a human, so they are not
/// collapsed into one `bool`.
pub fn has_commits(dir: &Path) -> Option<bool> {
    head_answer(run(dir, &["rev-parse", "--verify", "-q", "HEAD"]))
}

/// Read the answer to the HEAD probe. Split out so the three outcomes are
/// testable without a machine that has no git: the point of the ternary is that
/// the two failures mean different things, and that distinction is what this
/// function *is*.
fn head_answer(probe: Result<String, String>) -> Option<bool> {
    match probe {
        Ok(_) => Some(true),
        // See `GIT_UNAVAILABLE`.
        Err(error) if error == GIT_UNAVAILABLE => None,
        Err(_) => Some(false),
    }
}

/// Whether an isolated child can be branched from `dir` at all, in the words a
/// human reads when it cannot.
///
/// Two states refuse before any base name matters, and this is their one home:
/// `dir` is no repository git can answer for, or it is a repository with no
/// commit. A fresh `git init` has no `HEAD`, so *every* base name fails to
/// resolve there — and the sentence written for the state is the one to read,
/// not git's own about the name a model happened to speak (finding F16).
///
/// [`worktree_add`] asks this before it looks at a base; a caller that holds a
/// base *name* asks it before resolving the name, so the broken case does not
/// spend a resolve it cannot use. The `.git` test this replaces asked a question
/// git does not: a linked worktree's `.git` is a file, and a workspace that is a
/// subdirectory of a repository has none at all while `rev-parse` answers every
/// question inside it, so the whole isolated road was refused about a directory
/// the human had opened mush in (finding F11). The question is git's own.
pub fn can_branch_from(dir: &Path) -> Result<(), String> {
    match run(dir, &["rev-parse", "--git-dir"]) {
        Ok(_) => {}
        Err(error) if error == GIT_UNAVAILABLE => return Err(error),
        Err(_) => return Err("not a git repository".to_string()),
    }
    match has_commits(dir) {
        Some(true) => Ok(()),
        Some(false) => {
            Err("the repo has no commits yet — commit first or drop isolated".to_string())
        }
        // A missing git is not a missing commit, and saying so would send a
        // human looking for a `git commit` they cannot run either.
        None => Err(GIT_UNAVAILABLE.to_string()),
    }
}

/// Create the worktree at [`worktree_path`] on a new [`branch_name`], based on
/// `base` — the resolved revision the branch forks from, or `HEAD` in `dir`
/// when the caller has none. Returns the path and the branch, both from the
/// formatters above, so no caller ever spells `.mush/wt/<id>` or `mush/<id>`
/// itself.
///
/// The answer's third element names the submodules the base tree records that
/// the new checkout does *not* hold, in git's own order — empty for an ordinary
/// repository, and a fact a spawner has to hear when it is not: without it the
/// tree the child was handed is one fact short of the truth about itself
/// (`populate_submodules` below is where the rule lives).
///
/// A caller that has a *name* (the spawn's `base` argument) resolves it first,
/// in the workspace whose view the name was spoken in: the object store is
/// shared, so a revision named in a nested agent's worktree is the same commit
/// here, while the word `HEAD` is not (finding F9). Nothing about whose `HEAD`
/// a base meant can be decided at this door.
///
/// Whether the repository has a commit *at all* is asked before the base is
/// used: a child needs a fork revision, and the repository that has none must
/// refuse with the sentence written for that state rather than with git's own
/// about whatever name was handed in (finding F16). The answer is one process,
/// asked once, for both roads — with and without a base.
///
/// `dir` is the caller's workspace, and may be any directory *inside* a
/// repository: git's own questions are answered from there and the checkout is
/// made under it, so `mush crates/mush` gets `.mush/wt/<id>` below its own
/// workspace like any root does (finding F11).
///
/// Every way this can refuse carries a reason a human has to read: not a
/// repository, no commit to start from, a path git cannot be handed, and git's
/// own message when the add itself fails (an id whose branch or directory is
/// still taken). The spawn tool treats each of them as a refused delegation: a
/// base is a promise about history, and a child running on the wrong one is
/// worse than no child.
pub fn worktree_add(
    dir: &Path,
    id: u64,
    base: Option<&str>,
) -> Result<(PathBuf, String, Vec<String>), String> {
    // The two states that refuse before any name matters are one question, and
    // [`can_branch_from`] is its one home: a directory git cannot answer for,
    // and a repository with no commit for a branch to fork from. Asking it
    // first makes the sentence written for the state the one a human reads,
    // whatever base was named (finding F16).
    can_branch_from(dir)?;
    let path = worktree_path(dir, id);
    let branch = branch_name(id);
    // A path git cannot be given is refused *before* anything is created: the
    // empty string this used to fall through to (`to_str().unwrap_or("")`) made
    // `git worktree add -b mush/<id> "" HEAD` create the branch and then die on
    // git's own assertion — a partial add whose id the caller has to keep
    // either way (finding F10).
    let Some(path_arg) = path.to_str() else {
        return Err(format!(
            "cannot create a worktree at `{}`: the path is not valid UTF-8, and git cannot be given it",
            path.display()
        ));
    };
    // The name is `worktree add`, not `run`'s `worktree`: a silent failure has
    // to name the subcommand that failed, and this is the call that knows it.
    run_named(
        dir,
        "worktree add",
        &[
            "worktree",
            "add",
            "-b",
            &branch,
            path_arg,
            base.unwrap_or("HEAD"),
        ],
    )?;
    // A worktree is a checkout of *refs*, and git's `worktree add` does not
    // populate submodules — there is no flag to ask for it (`git worktree add
    // -h` has no submodule option on git 2.55). A base tree that records a
    // submodule leaves an empty directory in the new checkout while `git
    // status` stays clean, so a child told to build or test pays for a tree it
    // was never told is incomplete (finding F5). The contents are brought in
    // here, at the one moment mush owns the checkout — and the ones that cannot
    // come in at the commit the tree records are left empty again, because the
    // one thing a new worktree must never be is *wrong* about what it holds.
    let unplaced = populate_submodules(&path);
    Ok((path, branch, unplaced))
}

/// Bring the new checkout's submodules in, from the local disk that holds them,
/// recursively — and keep only the ones that sit at the commit the tree
/// records. A submodule that cannot is left empty: an absent submodule is
/// honest (this worktree does not have it) where one at the wrong commit makes
/// git call the tree dirty, and mush then attributes that dirt to the agent.
///
/// `git worktree add` copies refs, not submodule contents: a base tree that
/// records one at `lib/sub` leaves that directory empty in the new worktree,
/// and `git status --porcelain` is empty — a tracked directory that is not
/// populated is not a change git reports (measured: `worktree_add` for a
/// repository with one local submodule leaves `lib/sub` empty and the status
/// clean, finding F5).
///
/// **The road is the local disk, and the only one.** `git submodule update
/// --init --recursive` is git's own road and it resolves every gitlink through
/// the URL in `.gitmodules`: a recorded commit that was never pushed — an
/// agent's own work inside a submodule, a vendored directory's local branch —
/// is one no clone from that URL can check out. Measured on git 2.55, the
/// clone lands on the source's default branch, the checkout fails with
/// `fatal: remote error: upload-pack: not our ref <sha>`, and the new worktree
/// is born dirty with ` M lib/sub` and a `+<sha> lib/sub (heads/master)` line.
/// A submodule *inside* a submodule is a layer that road reaches only if the
/// outer clone came from a URL that could serve the outer's commit, and
/// `--reference <local>` does not fix it either: the reference borrows the main
/// store's objects at runtime — the child stops being able to read its commit
/// after a `gc --prune=now` in that store (measured) — and it names one path,
/// so the inner layer, whose objects are not under it, still fails. mush never
/// goes to a submodule's remote: an object no local repository holds leaves the
/// directory empty and the path is named in the answer.
///
/// Per recorded submodule the road is: read the gitlink the level records
/// (`git submodule status` prints `-<sha> <path>` for a submodule that is not
/// there), ask the local repositories — the main checkout's own copy of the
/// submodule, and the store git keeps beside it, which survives a `deinit` —
/// whether one holds that commit (`cat-file -e`), and when one does, clone it
/// with `git clone --no-checkout --local`, `checkout --detach` the recorded
/// commit, and `submodule absorbgitdirs` the clone into the place git keeps
/// modules for this worktree. Then the same question is asked of the submodule
/// that just landed, with its own `.gitmodules` — a submodule inside a
/// submodule is a submodule like any other. A plain local clone was measured
/// against the alternatives: an unreachable, never-pushed commit lands in tens
/// of milliseconds, and the copy is hard links into the new module's own store
/// (no `objects/info/alternates`, so a `gc` in the main store cannot take the
/// child's objects away). `git fetch <local path> <sha>` + `checkout --detach`
/// works too — upload-pack serves an object it has even when no ref reaches it
/// (measured) — but it needs the repository made first and the module's git
/// directory placed by hand, which the clone and `absorbgitdirs` do as git's
/// own commands.
///
/// Deliberately best-effort: the branch and the refs are right, and a submodule
/// the local disk cannot serve is a fact the child can act on — its prompt
/// names the road it would run by hand — never a reason to lose the worktree a
/// spawn is standing on.
///
/// **The part that is not best-effort is honesty.** A population can
/// half-succeed: a clone that lands on the source's default-branch `HEAD`, a
/// checkout of the recorded commit that fails, and a swallowed failure leave a
/// submodule at the *wrong commit*, which is a change git reports — measured,
/// the new worktree was born dirty:
///
/// ```text
/// +745b9520d42f2362bc9213bdd26de1427cf22475 lib/sub (heads/master)   # submodule status
///  M lib/sub                                                        # status --porcelain
///  1 file changed, 1 insertion(+), 1 deletion(-)                     # diff --shortstat HEAD
/// ```
///
/// That one line then became the run-end commit's whole work and the row's
/// delta (`branch_stat`) forever read `+1−1`, on every agent of that workspace.
/// So the population is verified with git's own answer —
/// `git submodule status --recursive`, whose first byte is a space for a
/// submodule at the commit the tree records, `-` for one the checkout does not
/// hold, `+` for one at another commit (confirmed against git 2.55) — and every
/// submodule that is not at its recorded commit is emptied again
/// ([`unpopulate_submodule`]). The worktree then ends clean, which is the whole
/// point: mush must never leave a tree that lies about what it holds.
///
/// Answers the paths the tree records that the checkout does not hold, in git's
/// own order — the paths a spawner can name instead of letting the child
/// discover an empty directory with no word about it.
fn populate_submodules(worktree: &Path) -> Vec<String> {
    if !worktree.join(".gitmodules").is_file() {
        return Vec::new();
    }
    // The local road first, recursing into every submodule it lands. It reads
    // the repositories of the worktree's own repository — the main checkout,
    // and the module store beside it — so a spawn from the main checkout and a
    // spawn from a linked worktree are served the same way.
    if let Some(sources) = LocalSources::of(worktree) {
        place_level(worktree, &sources);
    }
    // The *read* helper, not `run`: `run` trims both ends, and the space git
    // prints in front of a submodule that sits at the commit the tree records
    // is a leading byte of data — the same column the porcelain read had to
    // stop trimming (a submodule at the wrong commit begins with `+`, an
    // unpopulated one with `-`, and a trimmed first line would begin with a
    // commit id and be read as neither).
    let Some(listing) = git(worktree, &["submodule", "status", "--recursive"]) else {
        // Git cannot answer for the checkout it just wrote — a `.gitmodules` it
        // cannot parse, say, which is also why the population came to nothing:
        // the answer is the old best-effort one, and nothing here guesses at a
        // state git did not print.
        return Vec::new();
    };
    let found: Vec<(u8, String, String)> = listing.lines().filter_map(submodule_line).collect();
    let known: Vec<String> = found.iter().map(|(_, _, path)| path.clone()).collect();
    let mut unplaced = Vec::new();
    for (state, _commit, path) in &found {
        // A space is git saying the checkout holds this submodule at the commit
        // the tree records — the one state that is kept. `-` is already honest:
        // the local road never got it. Anything else — `+` for another commit,
        // `U` for a conflict, and any shape this reader does not recognise — is
        // a submodule the tree lies about, and it goes.
        if *state == b' ' {
            continue;
        }
        if *state != b'-' {
            let _ = unpopulate_submodule(worktree, path, &known);
        }
        unplaced.push(path.clone());
    }
    unplaced
}

/// The local repositories a recorded submodule's commit can come from, at one
/// level of the recursion: the main checkout, and the object store git keeps
/// beside it.
///
/// The main checkout is the first entry of `git worktree list` — git's own
/// order, the call [`worktrees`] reads — and the store is the repository's
/// common git directory: the clone of a module lives at
/// `<common>/modules/<path>`, and one level deeper for each nesting
/// (`<common>/modules/<outer>/modules/<inner>`, measured on git 2.55). The
/// names are spelled the way git spells them for a submodule added at its
/// path, which is every submodule mush's own fixtures add; a name the human
/// changed simply misses, and the commit stays unplaced — never misplaced.
struct LocalSources {
    /// The main checkout, absent when git names no worktree with a working
    /// tree (a bare repository).
    main: Option<PathBuf>,
    /// The git directory the modules of this level hang under.
    store: PathBuf,
}

impl LocalSources {
    /// The sources for the worktree's own level, or `None` when git cannot say
    /// where the repository's common git directory is (no git, no repository).
    fn of(worktree: &Path) -> Option<LocalSources> {
        // git answers relative to the directory it ran in, which is the
        // worktree; `join` leaves an absolute answer alone.
        let common = git(worktree, &["rev-parse", "--git-common-dir"])?;
        Some(LocalSources {
            main: worktrees(worktree)
                .and_then(|list| list.into_iter().next().map(|tree| tree.path)),
            store: worktree.join(common),
        })
    }

    /// The sources for the submodule at `path` inside the level these sources
    /// describe: the main checkout's own copy of it, and the store that copy
    /// was cloned into.
    fn child(&self, path: &str) -> LocalSources {
        LocalSources {
            main: self.main.as_ref().map(|main| main.join(path)),
            store: self.store.join("modules").join(path),
        }
    }

    /// The first of the level's local repositories that holds `sha`, if any.
    fn holding(&self, sha: &str) -> Option<&Path> {
        self.main
            .iter()
            .map(PathBuf::as_path)
            .chain(std::iter::once(self.store.as_path()))
            .find(|dir| holds(dir, sha))
    }
}

/// Whether the repository at `dir` — *that* one, not one above it — holds the
/// object `sha`.
///
/// `git -C` walks *up* to the first repository it finds, so a `cat-file -e` run
/// in an empty `lib/sub` inside the main checkout answers for the main checkout
/// and can say yes to an object that directory itself does not have (measured);
/// the clone that followed such a yes would fail with `repository … does not
/// exist`. A directory is worth asking only when it looks like a repository of
/// its own: a checkout has `.git`, and a bare repository or a submodule's git
/// directory has the `HEAD` and `objects` a repository is made of.
fn holds(dir: &Path, sha: &str) -> bool {
    let is_a_repository =
        dir.join(".git").exists() || (dir.join("HEAD").is_file() && dir.join("objects").is_dir());
    is_a_repository && git(dir, &["cat-file", "-e", sha]).is_some()
}

/// Place every submodule `checkout`'s tree records that a local repository
/// holds, and recurse into each one that lands.
///
/// `git submodule init` comes first and is not optional: a `submodule status`
/// state byte is read from the *config* as much as from the checkout — a
/// submodule sitting at the commit the tree records still reads `-` while its
/// URL is unregistered (measured), and a second placement would clone into a
/// checkout that is already there — and `init` copies the URLs out of
/// `.gitmodules` into the config without touching a remote, which is what
/// makes the verification at the top read a placed submodule as placed.
///
/// Only a `-` line is placed: a space is git saying the submodule is already at
/// the commit the tree records, and anything else (`+`, `U`) is a state the
/// verification undoes rather than a state to build on.
fn place_level(checkout: &Path, sources: &LocalSources) {
    if !checkout.join(".gitmodules").is_file() {
        return;
    }
    let _ = run(checkout, &["submodule", "init"]);
    let Some(listing) = git(checkout, &["submodule", "status"]) else {
        return;
    };
    for (state, sha, path) in listing.lines().filter_map(submodule_line) {
        if state != b'-' {
            continue;
        }
        // The submodule's own repositories, not this level's: the candidates
        // are the main checkout's copy of *this* submodule and the store it was
        // cloned into, which is also where the recursion's level lives.
        let child = sources.child(&path);
        let Some(source) = child.holding(&sha) else {
            continue;
        };
        if place_submodule(checkout, &path, &sha, source).is_ok() {
            place_level(&checkout.join(&path), &child);
        }
    }
}

/// Put the submodule at `path` — which `checkout`'s tree records at `sha` — at
/// that commit, with every object coming from the local repository at
/// `source`.
///
/// Three git commands do it, in git's own shape: `clone --no-checkout --local`
/// copies the source's object store as hard links (unreachable commits
/// included, and no `objects/info/alternates` — measured), `checkout --detach`
/// puts the recorded commit in the working tree, and `submodule absorbgitdirs`
/// moves the clone's git directory to the place git keeps modules for this
/// worktree, leaving the `.git` file a submodule checkout has.
///
/// A failure is undone where it happened: `submodule deinit -f` clears the
/// half-built checkout and leaves the directory empty (measured; it absorbs a
/// `.git` directory left by a clone that did not get as far as the absorb),
/// which is the honest state for a submodule the worktree does not hold. The
/// verification at the end of the spawn is the backstop if even that fails.
///
/// A directory that is not empty is left alone: a fresh worktree holds an empty
/// one here (and a deinit leaves one), and anything else is not mush's to
/// overwrite.
fn place_submodule(checkout: &Path, path: &str, sha: &str, source: &Path) -> Result<(), String> {
    let dest = checkout.join(path);
    if std::fs::read_dir(&dest).is_ok_and(|mut entries| entries.next().is_some()) {
        return Err(format!("`{}` is not empty", dest.display()));
    }
    let (Some(source_arg), Some(dest_arg)) = (source.to_str(), dest.to_str()) else {
        return Err(format!(
            "cannot place the submodule at `{}`: a path git cannot be given",
            dest.display()
        ));
    };
    let placed = run(
        checkout,
        &["clone", "--no-checkout", "--local", source_arg, dest_arg],
    )
    .and_then(|_| run(&dest, &["checkout", "--detach", sha]))
    .and_then(|_| run(checkout, &["submodule", "absorbgitdirs", path]))
    .map(|_| ());
    if placed.is_err() {
        let _ = run(checkout, &["submodule", "deinit", "-f", path]);
    }
    placed
}

/// One line of `git submodule status`, read from its first byte the way
/// [`changes`] reads a status entry's `XY` code — the leading state byte is
/// data, not padding, the same rule [`git`] keeps by never trimming the front of
/// a line answer. The state git prints in front of the submodule (a space for
/// one at the commit the tree records, `-` for one the checkout does not hold,
/// `+` for one at another commit), the commit it names — for `-`, the commit
/// the tree records, which is the one the local road places — and its path.
///
/// `None` for a line that does not have that shape, so an answer this reader
/// does not know is skipped rather than read as a submodule that is fine. The
/// path is everything between the commit id and git's own trailing
/// ` (<describe>)`, which only a submodule git could look inside carries:
/// measured on git 2.55, an unpopulated one reads `-<sha> lib/sub` and one at
/// another commit `+<sha> lib/sub (heads/master)`.
fn submodule_line(line: &str) -> Option<(u8, String, String)> {
    let state = *line.as_bytes().first()?;
    let rest = line.get(1..)?;
    let (commit, path) = rest.split_once(' ')?;
    let path = match path.rsplit_once(" (") {
        Some((path, tail)) if tail.ends_with(')') => path,
        _ => path,
    };
    Some((state, commit.to_string(), path.to_string()))
}

/// Undo the population of the submodule at `path` (relative to `worktree`), so
/// its directory is empty again and the tree records a submodule that is not
/// there — honestly — instead of one sitting at the wrong commit.
///
/// `git submodule deinit -f <path>` is git's road for this: measured on git
/// 2.55, it clears the directory (which stays, empty), unregisters the submodule
/// from the config, and leaves `git status --porcelain` empty; and a later
/// `git submodule update --init` against a source that holds the recorded commit
/// populates it again, so nothing here blocks the legitimate road (both
/// measured).
///
/// A *nested* submodule is recorded by its parent submodule's own tree, and
/// `git -C <worktree> submodule deinit -f lib/sub/inner` answers `pathspec
/// 'lib/sub/inner' did not match any file(s) known to git` (measured); the road
/// that works is deinit from inside the checkout that records it, with the path
/// relative to it — `git -C <worktree>/lib/sub submodule deinit -f inner`.
/// `known` — every submodule path git just named — is what finds that checkout.
fn unpopulate_submodule(worktree: &Path, path: &str, known: &[String]) -> Result<String, String> {
    let owner = known
        .iter()
        .filter(|owner| {
            owner.len() < path.len()
                && path.starts_with(owner.as_str())
                && path.as_bytes()[owner.len()] == b'/'
        })
        .max_by_key(|owner| owner.len());
    match owner {
        Some(owner) => run(
            &worktree.join(owner),
            &["submodule", "deinit", "-f", &path[owner.len() + 1..]],
        ),
        None => run(worktree, &["submodule", "deinit", "-f", path]),
    }
}

/// The `gitdir: <path>` a `.git` gitfile names, resolved against the
/// directory holding the file: an absolute path is git's usual writing, and a
/// relative one is what a hand-made gitfile (and git's own docs) allow. `None`
/// when the file cannot be read or is not a gitfile at all.
fn gitfile_gitdir(gitfile: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(gitfile).ok()?;
    // Git's gitfile is one line, `gitdir: <path>`; a second line is not the
    // name this reader is after.
    let rest = text.lines().next()?.strip_prefix("gitdir:")?.trim();
    if rest.is_empty() {
        return None;
    }
    let path = PathBuf::from(rest);
    Some(if path.is_absolute() {
        path
    } else {
        gitfile.parent()?.join(path)
    })
}

/// A path written inside a git admin file (`gitdir`, `commondir`), resolved
/// against the directory holding that file and canonicalized. Canonicalize is
/// what makes a symlinked checkout path and the real path git wrote name the
/// same file; a path whose target is gone is `None`.
fn admin_path(base: &Path, raw: &str) -> Option<PathBuf> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let path = PathBuf::from(raw);
    let joined = if path.is_absolute() {
        path
    } else {
        base.join(path)
    };
    std::fs::canonicalize(joined).ok()
}

/// Whether `path` is the root of its own **linked worktree**: a checkout git
/// made, not any directory that happens to carry a `.git` file.
///
/// A linked worktree's `.git` is a *file* naming its admin directory under the
/// main repository's `.git/worktrees/<name>`, and that admin directory has two
/// back-links this predicate checks: its `gitdir` names this checkout's
/// `.git` file, and its `commondir` resolves to the main repository's git
/// directory (with the admin dir under that directory's `worktrees/`). A
/// `.git` file pointing at the main repository, at another worktree, or at a
/// directory that is gone is **not** a checkout — the audit's hijack was a
/// `.git` gitfile aimed at the main repo being taken as one, and `commit_all`
/// then committing the human's own work onto the human's branch (finding F8's
/// strict form).
///
/// The check is pure file reads with no `git` process: it runs on paths the UI
/// and the commit guard ask on every frame, and a `rev-parse` fork per agent
/// per frame would cost more than the three small reads this does. The
/// back-links are git's own record, so a gitfile pointing anywhere else cannot
/// pass: the main `.git` has no `gitdir` back-link at all, and another
/// worktree's admin dir points at *its* `.git` rather than this one.
///
/// Symlinks are resolved through `canonicalize` on both sides of every
/// comparison, so a worktree reached through a symlinked path is the same
/// checkout as the path git wrote down. A subdirectory of a checkout has no
/// `.git` of its own and is not its own worktree.
pub fn is_checkout(path: &Path) -> bool {
    let Ok(root) = std::fs::canonicalize(path) else {
        return false;
    };
    let gitfile = root.join(".git");
    // A `.git` *file* is the shape a linked worktree carries; the main
    // checkout's `.git` is a directory, and a plain path has neither. Symlink
    // metadata keeps a `.git` link from being read as the file itself.
    let Ok(meta) = std::fs::symlink_metadata(&gitfile) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    let Some(admin) = gitfile_gitdir(&gitfile).and_then(|p| std::fs::canonicalize(p).ok()) else {
        return false;
    };
    if !std::fs::metadata(&admin).is_ok_and(|meta| meta.is_dir()) {
        return false;
    }
    // The admin dir must point back at this checkout's `.git` file: this is
    // what tells a worktree apart from a `.git` file aimed at the main repo or
    // at another worktree's admin dir.
    let Some(back) = std::fs::read_to_string(admin.join("gitdir"))
        .ok()
        .and_then(|raw| admin_path(&admin, &raw))
    else {
        return false;
    };
    let Ok(mine) = std::fs::canonicalize(&gitfile) else {
        return false;
    };
    if back != mine {
        return false;
    }
    // ...and it must be a worktree of the main repository its `commondir`
    // names: `<commondir>/worktrees/<name>` is the one layout git writes, and
    // requiring it keeps an arbitrary pair of forged files from passing.
    let Some(common) = std::fs::read_to_string(admin.join("commondir"))
        .ok()
        .and_then(|raw| admin_path(&admin, &raw))
    else {
        return false;
    };
    if !common.is_dir() {
        return false;
    }
    let worktrees = common.join("worktrees");
    admin.parent() == Some(worktrees.as_path())
}

/// Whether the only entry in `dir` is its `.git` file: the one shape a dead
/// gitfile may be removed out of without destroying anything a human wrote.
fn only_entry_is_gitfile(dir: &Path) -> bool {
    let Ok(mut entries) = std::fs::read_dir(dir) else {
        return false;
    };
    match (entries.next(), entries.next()) {
        (Some(Ok(entry)), None) => entry.file_name() == ".git",
        _ => false,
    }
}

/// Materialize the worktree of agent `id` on `branch`: the one door that makes a
/// checkout, and the only one.
///
/// A row lives on refs alone — a restored session keeps its branch, its id and
/// its place on screen and creates nothing — and the checkout is made the
/// moment the agent is about to work: at a fresh spawn ([`worktree_add`], which
/// also makes the branch) and at this door, which every road to a resume passes
/// before its run (`agent::place_worktree`). The three states it tells apart
/// are the whole of the rule:
///
/// * the checkout is there ([`is_checkout`], a real checkout git made, dirty or
///   not): it is left exactly as it is. A run's uncommitted work is the only
///   copy of it, and no door may write over one — a dirty tree is never
///   "restored" clean;
/// * there is no checkout and git still has the branch: `worktree add` puts a
///   checkout back on the branch, at the branch's tip, so the agent resumes
///   exactly where its commits left it. This is the road back from a hand-run
///   `git worktree remove`, and the road a restored row takes the first time it
///   is asked to work. A path git registers with no directory behind it is
///   pruned first — `worktree add` refuses that entry as "a missing but already
///   registered worktree" (measured on git 2.55), and `prune` drops exactly the
///   entries whose directories are gone and touches nothing on disk;
/// * git no longer has the branch: the work is gone — it landed, it was
///   discarded, or the run never committed — and there is nothing to resume.
///   `Err` carries the sentence that says so. A branch is the only thing that
///   says where a run's work is, and a run in a directory no surface can show
///   is the defect finding S1's wake half is about: the branch is never
///   re-created at the root's `HEAD` ([`worktree_add`] is the door a *new*
///   branch is made at, and only a spawn asks for one).
///
/// The answer's second element is the one [`worktree_add`] answers, for the
/// same reason: the checkout this door makes is a checkout of the branch's
/// tree, and the submodules that tree records but the checkout does not hold are
/// left empty rather than wrong (`populate_submodules` below is where the rule
/// lives). A resume is a tree
/// being handed to a run exactly as a spawn is, so the fact has the same right to
/// be said; a checkout that was already there is not asked, because its
/// population happened when it was born.
///
/// A path that exists and is not a valid checkout is handled before anything is
/// created: a dead `.git` gitfile that is the directory's only entry is removed
/// so `worktree add` can put the checkout back (git itself cannot recover from
/// one — `prune` does nothing and `add` refuses even with `-f`), while a `.git`
/// file pointing at the main repo or another repository is refused in words and
/// never deleted, as is any directory holding anything besides the dead file
/// (finding S1: a ghost plain directory may hold the only copy of a human's
/// work). Only a path whose lone entry is the dead `.git` file is touched.
///
/// The branch is resolved *before* anything is created, so "git still has it"
/// and "the work is gone" are two answers and not one. When it is gone, the
/// repository's own state is asked for its sentence first: "not a git
/// repository" and "the repo has no commits yet" are states a human can act on,
/// while "the branch is gone" about a repository that could never hold one would
/// send them looking for work that was never there (finding F16). A path git
/// cannot be given is refused before either road, in the sentence the add itself
/// used to write (finding F10); a path that exists and is *not* a checkout (a
/// plain directory a run in a gone workspace left, finding S1) is left for git
/// to refuse rather than deleted — it may hold the only copy of something a
/// human wrote there by hand.
pub fn ensure_worktree(
    root: &Path,
    id: u64,
    branch: &str,
) -> Result<(PathBuf, Vec<String>), String> {
    let path = worktree_path(root, id);
    if is_checkout(&path) {
        return Ok((path, Vec::new()));
    }
    // What an existing path that is not a valid checkout may hold decides the
    // policy before any branch is resolved. A **dead** `.git` gitfile — a
    // gitfile whose admin dir is gone, which is what `rm -rf .git` of the main
    // repo leaves behind — is the one thing git cannot recover from itself:
    // `git worktree prune` is a no-op on it and `git worktree add` refuses
    // `already exists` even with `-f`. If that file is the directory's *only*
    // entry, it is removed so the add below can put the checkout back. Every
    // other shape is preserved and refused in words: a `.git` file pointing at
    // the main repo or another repo is not a dead worktree (it is a live
    // pointer somewhere else), and a directory holding anything besides the
    // dead file may hold the only copy of something a human wrote (finding
    // S1) — never delete it.
    let mut dead_sole_gitfile = false;
    if path.symlink_metadata().is_ok() {
        let git = path.join(".git");
        match std::fs::symlink_metadata(&git) {
            Ok(meta) if meta.is_file() => {
                let Some(target) = gitfile_gitdir(&git) else {
                    return Err(format!(
                        "cannot create a worktree at `{}`: its `.git` file is not a gitfile naming \
                         a git directory — nothing was deleted; move it by hand",
                        path.display()
                    ));
                };
                if std::fs::canonicalize(&target).is_ok() {
                    // The gitdir exists, yet `is_checkout` refused it: the file
                    // points at the main repo, another repository, or another
                    // worktree — a live pointer that is not this checkout.
                    return Err(format!(
                        "cannot create a worktree at `{}`: its `.git` file points at `{}`, not \
                         at a worktree of this repository — nothing was deleted; move it by hand",
                        path.display(),
                        target.display()
                    ));
                }
                if only_entry_is_gitfile(&path) {
                    dead_sole_gitfile = true;
                } else {
                    return Err(format!(
                        "cannot create a worktree at `{}`: it holds a `.git` file pointing at \
                         `{}`, which is gone, beside other files — nothing was deleted; move them \
                         by hand",
                        path.display(),
                        target.display()
                    ));
                }
            }
            Ok(_) => {
                return Err(format!(
                    "cannot create a worktree at `{}`: a `.git` that is not a linked worktree's \
                     gitfile is already there — nothing was deleted; move it by hand",
                    path.display()
                ));
            }
            // A path with no `.git` is a plain directory (finding S1) and keeps
            // the old road: the branch check and git's own refusal preserve it.
            Err(_) => {}
        }
    }
    let Some(path_arg) = path.to_str() else {
        return Err(format!(
            "cannot create a worktree at `{}`: the path is not valid UTF-8, and git cannot be given it",
            path.display()
        ));
    };
    if resolve(root, branch).is_none() {
        return Err(match can_branch_from(root) {
            Err(why) => why,
            Ok(()) => format!("{branch} is gone — the work cannot be resumed"),
        });
    }
    if dead_sole_gitfile {
        if let Err(error) = std::fs::remove_file(path.join(".git")) {
            return Err(format!(
                "cannot create a worktree at `{}`: its dead `.git` file could not be removed \
                 ({error}) — nothing was deleted",
                path.display()
            ));
        }
    }
    let _ = run(root, &["worktree", "prune"]);
    run_named(root, "worktree add", &["worktree", "add", path_arg, branch])?;
    let unplaced = populate_submodules(&path);
    Ok((path, unplaced))
}

/// Whether the wake of an isolated agent has somewhere to run: its worktree is
/// on disk (a checkout git made, or the directory a run in a gone workspace
/// left — both are paths its own tools resolve, and telling them apart is
/// [`ensure_worktree`]'s job at the run itself), or the branch it works on is
/// still in git, which that door puts a checkout back on.
///
/// The one question every gate before a wake asks — the UI's own
/// (`App::worktree_gone`), a parent's `control message`, and the actor's run
/// start — because "the directory is missing" and "the agent cannot work"
/// stopped being the same fact when the door learned to put a checkout back on a
/// branch that outlived one. What is refused is the branch being gone with the
/// directory: the work was merged, discarded or never committed, and the run
/// that would start without it is a run in a directory no surface can show —
/// the sentence for that state is `agent::worktree_gone_line`'s.
pub fn checkout_restorable(root: &Path, id: u64, branch: &str) -> bool {
    worktree_path(root, id).exists() || resolve(root, branch).is_some()
}

/// Which of the two ways a branch adds nothing to its base: what one word,
/// "merged", used to say about both, and the two stories that were really
/// there — a run whose work landed, and a run that never committed at all.
///
/// The two are what the reclamation's two questions come to, and neither
/// implies the other:
///
/// * [`Landing::Merged`] — the branch has commits of its own and the base now
///   contains them (a human ran `git merge mush/<id>`, a nested child's parent
///   merged it, or the branch's commits were cherry-picked or rebased over —
///   the base holds their *changes*, which is the question [`reclaimable`]
///   asks), so the branch ref is redundant;
/// * [`Landing::NothingCommitted`] — the branch *is* its fork revision: the
///   worktree was created at that commit and the run never made another, so
///   there is nothing for the base to contain. An ordinary read-only child.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Landing {
    /// The branch's own commits are in the base: merging it put them there,
    /// and a landing that copied them over (a cherry-pick, a rebase) leaves the
    /// same shape — the base holds their changes though not their hashes. This
    /// is also — see [`reclaimable`] — the answer when the fork revision
    /// is unknown: the branch adds nothing to the base, and without the fork
    /// revision the two landings are the same git shape, so mush keeps the
    /// answer it has always given rather than guessing the other one.
    Merged,
    /// The branch adds no commit of its own to the fork revision: there was
    /// never anything to merge.
    NothingCommitted,
}

/// What one look at the worktree of agent `id` found: the decision [`reclaim`]
/// would make, read-only.
///
/// The read and the removal are two functions because only the caller knows
/// *when* a directory may be taken: the UI's read worker decides, and the
/// removal runs on a second worker — off the UI thread, because the process
/// chain per worktree was a keystroke asleep (finding R10) — which asks the
/// tree, which owns "is this node still at rest", once more through
/// `Msg::SweepAsk` before calling [`reclaim`], so a node whose agent started
/// running in between keeps the worktree it is working in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reclaimable {
    /// Neither the checkout nor the branch is there: nothing to reclaim, and
    /// nothing to say.
    Nothing,
    /// The branch adds nothing to its base — [`Landing`] says which of the two
    /// ways, because "merged" was painted over both of them — and the checkout
    /// holds nothing a commit would take: [`reclaim`] removes both. The paths
    /// name what the removal takes with the checkout though a commit cannot
    /// keep them — every difference the checkout had was covered by the
    /// project's own ignore rules, and the branch is landed, so the tracked
    /// work is in the base and only those paths go ([`reclaim`]'s trade). Empty
    /// for a clean checkout.
    Landable(Landing, Vec<String>),
    /// Work a removal could destroy. `why` names the branch or the checkout and
    /// the reason, in words a human can act on — the branch is the only thing
    /// that still says where the work is.
    Kept(String),
}

/// What [`reclaim`] did, told apart the way a caller has to use it: removed,
/// kept with a reason, or nothing there at all. A `Kept` that cannot be told
/// from a removal — or a failure that cannot be told from either — is a row
/// claiming a worktree is gone while it is still on disk (finding H10).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reclaimed {
    /// The checkout is gone. `branch_kept` names a ref that outlived it — the
    /// reclamation removes the branch too, with `git branch -d` whenever git
    /// certifies that, and with `-D` only when the deletion git refused is one
    /// the landing question re-asked right now would licence ([`reclaim`]) — so
    /// a ref still named here is one neither road would take: a branch merged
    /// into a base that is not the current HEAD (a nested child whose base is
    /// its parent's branch — H10's own residue), or a git that would not answer
    /// at the moment of the deletion. That residue costs nothing —
    /// [`isolated_ids`] still names it, so the id floor still reserves it — and
    /// it is the conservative side: the ref outlives nothing else.
    /// `landing` is which of the two nothings the branch was, so a caller's row
    /// can say what actually happened to that work ([`Landing`]), and `dropped`
    /// names the ignored paths the checkout held, which went with it — a
    /// caller's notice has to say what a commit could not keep. Empty for a
    /// checkout that was clean.
    Removed {
        branch_kept: Option<String>,
        landing: Landing,
        dropped: Vec<String>,
    },
    /// Left alone, for the reason `why` names.
    Kept(String),
    /// Neither checkout nor branch: there was nothing to reclaim.
    Nothing,
}

/// Whether the worktree of agent `id` can be reclaimed right now, read-only.
///
/// `base` is the *name* of the ref the branch's work has to land in before its
/// worktree can go — the parent agent's branch, or `HEAD` for a child of the
/// root, the one derivation the actor and the UI share (finding F9) — and it
/// stays a name because the first question is about the base *now*: a landing
/// moves the base's tip onto the branch's work (by merge, or by copying each
/// commit over), and that is the state a sweep is looking for.
///
/// The spawn's fork may have named another ref (the caller's `base` argument);
/// that is the history the branch was built on, not the question a removal
/// asks. The removal asks whether the parent's tree already has the work, and
/// for a nested child the parent's branch is where the merge happens.
///
/// `fork` is the revision the worktree was created at, when the caller knows
/// it. It answers the second question a removal needs and neither the base name
/// nor the branch can: a branch with no commit of its own *is* its fork
/// revision, so a base that moved on since the spawn leaves it an ancestor of
/// the base for free — the same git shape as a merged branch, and the shape an
/// ordinary read-only child has. With `fork`, the two are told apart
/// ([`Landing`]); with `None` — a leftover discovered at startup, or an agent
/// restored from a session that never stored a base — mush keeps the single
/// answer it has always given rather than inventing a second one out of
/// information it does not have.
///
/// The removal test errs on the conservative side where git's own notion of
/// "already upstream" stops: the first question counts a branch landed when
/// every commit of its own is patch-equivalent to a commit the base has — a
/// merge put them there, or a cherry-pick or rebase copied their changes over
/// — while a copy that *squashed* the work leaves nothing patch-equivalent to
/// find, so mush keeps the branch and says why rather than guessing that the
/// work landed. **An unmerged branch is never deleted**, and nothing here
/// merges anything.
pub fn reclaimable(root: &Path, id: u64, base: &str, fork: Option<&str>) -> Reclaimable {
    // The base is a caller's name and may begin with `-`; resolving it to a
    // commit id is the one way a name is allowed near a command line
    // (`branch_stat` says the same about its two names).
    let Some(base_sha) = resolve(root, base) else {
        return Reclaimable::Kept(format!(
            "{base} is not a revision mush can resolve — nothing can be shown landed in it"
        ));
    };
    probe(root, id, base, &base_sha, fork)
}

/// The rule itself, with the base already resolved to a commit id: one home for
/// it, and one process saved per worktree when a caller asks about many of them
/// against one base ([`unlandable`]).
fn probe(root: &Path, id: u64, base: &str, base_sha: &str, fork: Option<&str>) -> Reclaimable {
    let rel = worktree_rel(id);
    let branch = branch_name(id);
    let named = resolve(root, &branch).is_some();
    let on_disk = worktree_path(root, id).exists();
    if !named && !on_disk {
        return Reclaimable::Nothing;
    }
    if !named {
        // A checkout whose branch is gone is nobody's to remove: mush deletes a
        // branch and a checkout together, and half of that pair is a directory
        // it cannot account for.
        return Reclaimable::Kept(format!("{rel} is a checkout whose {branch} branch is gone"));
    }
    match unlanded(root, &branch, base_sha) {
        Some(0) => {}
        Some(count) => {
            return Reclaimable::Kept(format!(
                "{branch} has {} not in {base}",
                counted(count, "commit whose change is", "commits whose changes are")
            ))
        }
        // git refusing to answer is never "landed": the one answer this must
        // not invent is the answer that deletes a branch.
        None => {
            return Reclaimable::Kept(format!(
                "git could not say whether {branch} is already in {base}"
            ))
        }
    }
    // Which of the two nothings the branch is, and whether it gave the base a
    // commit of its own, decided before the checkout is read: the second
    // answer decides what may happen to the paths a commit cannot keep.
    let landing = landing(root, &branch, fork);
    let mut dropped: Vec<String> = Vec::new();
    if on_disk {
        // A checkout git still has *tracked* work in is kept, whatever the
        // branch says: the branch may be landed and those paths may be the only
        // copy of the run's work. What a commit cannot keep is its own case —
        // ignored paths may be the whole of what a run made, so they are kept
        // too (finding F1) unless the branch is landed *and* gave the base a
        // commit of its own ([`gave_the_base_something`]): then the tracked
        // work is in the base by definition and only what a commit cannot keep
        // would be lost, which is the trade [`reclaim`] names.
        match changes(&worktree_path(root, id)) {
            Some(found) if found.is_empty() => {}
            Some(found) if found.iter().all(|change| change.ignored) => {
                if landing == Landing::Merged
                    && gave_the_base_something(root, &branch, base_sha, fork)
                {
                    dropped = found.into_iter().map(|change| change.path).collect();
                } else {
                    return Reclaimable::Kept(kept_checkout(&rel, &found));
                }
            }
            Some(found) => return Reclaimable::Kept(kept_checkout(&rel, &found)),
            None => {
                return Reclaimable::Kept(format!("{rel} — git could not say whether it is clean"))
            }
        }
    }
    Reclaimable::Landable(landing, dropped)
}

/// Which nothing the branch is: the second question, asked only once the first
/// one said the branch may go.
///
/// The fork revision is the commit the worktree was created at (`worktree_add`
/// put the new branch there, and its caller resolves it in the new checkout). A
/// branch that still stands on it has no commit of its own and never gave the
/// base anything to contain; a branch that carries anything else has commits
/// the base now holds. It is deliberately the *ancestry* question
/// ([`ahead_of`]), not the patch-equivalent one: a cherry-picked branch did
/// give the base something, so its landing is [`Landing::Merged`].
///
/// With no fork revision, the answer is [`Landing::Merged`]. The two states are
/// the same shape to a base resolved from a name — a branch the base already
/// contains — and the missing revision is the only thing that could tell them
/// apart, so a "nothing committed" verdict would be a guess. It is the guess
/// that costs most: it erases a real run's work from the row, and the restored
/// agent and the leftover that reach this branch are exactly the cases where the
/// branch may be the last record of that work. `Merged` keeps the answer mush
/// has always given, which says only what git did measure: the base needs none
/// of this branch.
fn landing(root: &Path, branch: &str, fork: Option<&str>) -> Landing {
    let Some(fork) = fork else {
        return Landing::Merged;
    };
    match ahead_of(root, branch, fork) {
        Some(0) => Landing::NothingCommitted,
        // A commit of its own in a base the first question already said
        // contains it. `None` — git refusing to answer the second question —
        // lands here too: the branch may still go (the base needs none of it),
        // and a refusal to prove "nothing was committed" is not proof of it.
        _ => Landing::Merged,
    }
}

/// Whether git proves the branch gave `base` a commit of its own: the fact
/// that lets a checkout holding only ignored paths go with the branch.
///
/// With the fork revision this is the second question's own measurement: a
/// branch standing on the commit it was created at has no commit of its own,
/// and the paths the project ignores in its checkout may be the only copy of
/// what its run made (finding F1) — while a branch standing anywhere else gave
/// the base commits of its own, whose changes the first question already found
/// in the base.
///
/// Without one — a leftover on disk, an agent a session file restored without
/// a fork — the branch's own commits cannot be counted, so the one answerable
/// question is whether the base can reach the branch's tip. A tip the base
/// cannot reach is a commit of the branch's own whose change the base holds as
/// a copy; a tip the base *can* reach may be a branch that never committed, and
/// that possibility is the one finding F1 keeps, so its checkout stays. Git
/// refusing either question is read as "kept", the direction that cannot lose
/// work.
fn gave_the_base_something(root: &Path, branch: &str, base_sha: &str, fork: Option<&str>) -> bool {
    match fork {
        Some(fork) => matches!(ahead_of(root, branch, fork), Some(count) if count > 0),
        None => is_ancestor(root, branch, base_sha) == Some(false),
    }
}

/// How many commits `branch` carries that `base` does not: `0` is "everything
/// this branch added is in `base`" by ancestry. `None` is git refusing to
/// answer, which is never a `0`.
///
/// This is the question [`landing`] asks its fork revision — "is the branch
/// still standing exactly where it was made" — and not the reclamation's first
/// question, which is the wider one [`unlanded`] asks.
fn ahead_of(root: &Path, branch: &str, base_sha: &str) -> Option<u64> {
    // Resolved even though the caller built the name out of an id: `resolve` is
    // the one door a name goes through, and a branch spelled `-q` must not
    // reach `rev-list` as an option.
    let tip = resolve(root, branch)?;
    git(
        root,
        &["rev-list", "--count", &format!("{base_sha}..{tip}")],
    )?
    .parse()
    .ok()
}

/// How many commits `branch` carries whose change `base` does not already
/// have: `0` is "everything this branch added is in the base", in git's own
/// sense of "already upstream". `None` is git refusing to answer, which is
/// never a `0`.
///
/// Ancestry alone is not the question. A landing that copies work instead of
/// merging it — a cherry-pick, a rebase — leaves the base holding a *different
/// commit with the same change*, so `rev-list --count base..branch` still
/// counts the branch's copy and a branch whose work landed would answer
/// "unlanded" for as long as it lives. `--cherry-pick` drops exactly the
/// commits whose patch is equivalent to one on the other side of the symmetric
/// difference, and `--right-only` keeps the answer to the branch's own commits,
/// so what is counted is "commits of this branch whose change nothing in the
/// base has".
///
/// A merge commit has no patch to compare and is never dropped: a branch
/// carrying an unlanded merge stays counted. (`git cherry`, the porcelain for
/// this question, omits merges outright, so a branch could read as landed on
/// the strength of a commit nothing ever compared.)
fn unlanded(root: &Path, branch: &str, base_sha: &str) -> Option<u64> {
    // Resolved for the same reason [`ahead_of`] resolves: a branch name is not
    // an argument until `resolve` has made it a commit id.
    let tip = resolve(root, branch)?;
    git(
        root,
        &[
            "rev-list",
            "--count",
            "--cherry-pick",
            "--right-only",
            &format!("{base_sha}...{tip}"),
        ],
    )?
    .parse()
    .ok()
}

/// Whether `ancestor` is reachable from `descendant` — `git merge-base
/// --is-ancestor`, whose *no* is exit status 1 and not a failure. `None` is git
/// unable to answer, which is never a `true`.
fn is_ancestor(root: &Path, ancestor: &str, descendant: &str) -> Option<bool> {
    let ancestor = resolve(root, ancestor)?;
    match git_raw(
        root,
        &["merge-base", "--is-ancestor", &ancestor, descendant],
    )?
    .status
    .code()
    {
        Some(0) => Some(true),
        Some(1) => Some(false),
        _ => None,
    }
}

/// Reclaim the worktree of agent `id`: remove the checkout and delete the
/// branch, but only when [`reclaimable`] says that removes no work — the branch
/// adds nothing to `base` (its work landed, or the run never committed;
/// [`Reclaimed::Removed`] says which), the checkout holds nothing a commit
/// would take, and nothing unmerged or tracked-dirty is ever touched.
///
/// **The trade the ignored paths are under.** A checkout every difference of
/// which the project's own ignore rules cover is removed with its branch when
/// that branch is landed and gave the base a commit of its own: the tracked
/// work is in the base, and what the checkout still holds is what no commit
/// keeps — removed with it and named in [`Reclaimed::Removed`]'s `dropped`.
/// The alternative is what pinned every child that ever generated a file: the
/// paths are the *project's* to declare ignorable, and mush does not guess what
/// they are for. What keeps its checkout is the ignored-only work of a branch
/// that never committed (those paths may be all its run made, finding F1) and
/// every checkout with a tracked change.
///
/// This is the one place mush removes a worktree or deletes a branch outside its
/// own tests, so the two refusals it is built from are the whole of the
/// guarantee: `git worktree remove --force` (the `--force` is for git's own
/// lock-file bookkeeping, not for a dirty checkout — that case never gets here)
/// and a branch deletion git certifies. `git branch -d` is asked first, always;
/// the only other deletion is `-D`, and only when the first question — asked
/// once more at that moment, against the base as it is *now* — again proves
/// every commit of the branch is in the base. It runs on the UI's sweep worker
/// and never on the UI thread itself ([`Reclaimable`], finding R10).
pub fn reclaim(root: &Path, id: u64, base: &str, fork: Option<&str>) -> Reclaimed {
    match reclaimable(root, id, base, fork) {
        Reclaimable::Nothing => Reclaimed::Nothing,
        Reclaimable::Kept(why) => Reclaimed::Kept(why),
        Reclaimable::Landable(landing, dropped) => remove(root, id, base, landing, dropped),
    }
}

/// Take a checkout [`probe`] called landable, checkout first and branch second:
/// git refuses to delete a branch that is checked out anywhere, so the order is
/// not a preference. A removal that fails leaves the branch alone — nothing
/// happened, and the caller must not read it as `Removed`.
///
/// **The two deletions.** `git branch -d` is the first ask: it is git's own
/// ancestry check, and a branch whose commits the base reaches is certified by
/// git rather than by mush. A landing that *copied* the work leaves the other
/// shape — every change of the branch is in the base, and no commit of it is —
/// so `-d` refuses a branch that is exactly as redundant as a merged one. There
/// the question that licensed the removal is asked once more, fresh, and `-D`
/// runs only if it answers `0` again ([`deleted_by_equivalence`]): a commit
/// that landed on the branch since the probe is counted and its ref stays,
/// which is the guarantee `-D` on its own would drop.
fn remove(root: &Path, id: u64, base: &str, landing: Landing, dropped: Vec<String>) -> Reclaimed {
    let rel = worktree_rel(id);
    if worktree_path(root, id).exists() {
        if let Err(error) = run(root, &["worktree", "remove", "--force", &rel]) {
            return Reclaimed::Kept(format!("{rel} could not be removed: {error}"));
        }
    } else {
        // The checkout is already gone, and git still has it registered: git
        // refuses to delete a branch that is checked out *anywhere*, so an
        // entry pointing at a directory nobody has holds the name for good —
        // which is H10's specimen, `mush/2` with no `.mush/wt/2` beside it.
        // `prune` drops exactly those entries and touches nothing else.
        let _ = run(root, &["worktree", "prune"]);
    }
    let branch = branch_name(id);
    let deleted = run(root, &["branch", "-d", &branch]).is_ok()
        || deleted_by_equivalence(root, &branch, base);
    let branch_kept = (!deleted).then_some(branch);
    Reclaimed::Removed {
        branch_kept,
        landing,
        dropped,
    }
}

/// The deletion `-d` cannot certify: a landing that *copied* the branch's work
/// leaves the base holding every change of the branch under other hashes, so no
/// commit of it is an ancestor of the base though nothing of it is missing.
/// `-D` runs only when all three hold — the base resolves, the first question
/// asked again right now says `0` again, and the base cannot reach the branch's
/// tip — and only if the deletion then succeeds.
///
/// The tip clause keeps H10's own residue: a tip the base *can* reach is a
/// branch merged into a base that is not the current HEAD — a nested child
/// whose work is in its parent's branch — and `-d` refuses it because it
/// measures against the root checkout. That ref is the child's own record of
/// work that lives in another branch, and mush has always left it alone
/// ([`Reclaimed::Removed`]). A ref pointing at commits the base's history does
/// not reach at all has no such relation to fall back on: the question that
/// licensed the removal is the only thing that says the work is safe, so it is
/// asked once more, fresh, and `-D` runs on its answer alone.
fn deleted_by_equivalence(root: &Path, branch: &str, base: &str) -> bool {
    let Some(base_sha) = resolve(root, base) else {
        return false;
    };
    if unlanded(root, branch, &base_sha) != Some(0) {
        return false;
    }
    if is_ancestor(root, branch, &base_sha) != Some(false) {
        return false;
    }
    run(root, &["branch", "-D", branch]).is_ok()
}

/// Every agent id git still names with a `mush/<id>` branch, checkout or not,
/// lowest first.
///
/// A branch outlives the directory git registered it against, which is how a
/// merged child that was never reclaimed keeps the next `git worktree add -b
/// mush/<id>` refusing (finding H10, P13). Naming every one of them lets a
/// caller reclaim the merged ones and reserve the rest.
pub fn isolated_ids(dir: &Path) -> Option<Vec<u64>> {
    let refs = format!("refs/heads/{BRANCH_PREFIX}");
    let text = git(dir, &["for-each-ref", "--format=%(refname:short)", &refs])?;
    let mut ids: Vec<u64> = text.lines().filter_map(worktree_id).collect();
    ids.sort_unstable();
    ids.dedup();
    Some(ids)
}

/// One node's base and its fork revision, as [`WorktreeFacts`] stores them —
/// named so the book's type does not spell the same pair twice.
type NodeFacts = HashMap<u64, (String, Option<String>)>;

/// The sweep's own facts about one tree's worktrees — each node's base and its
/// fork revision — published where the spawn cap can read them.
///
/// The cap ([`unlandable`]) is asked inside an actor's thread
/// (`agent::spawn_tool` in the TUI crate), which holds no tree handle, while
/// the facts that make the cap's question the sweep's question live in the UI's
/// tree: `App::fork_base` derives each node's base, and the node carries its
/// fork. This is the one book between the two roads, keyed by the canonical
/// repository root the way `agent::Writers` is keyed by the directory a run
/// writes in: one process serves one tree per root, and a test's tree is keyed
/// by its own directory, so two of them cannot see each other.
///
/// A worktree no tree names — a leftover found on disk, an agent restored from
/// a session that stored no base — has no entry here and is asked the question
/// [`unlandable`] has always asked: against `HEAD`, with no fork. That is the
/// conservative side of the same asymmetry finding F7 is about (a nested child
/// merged only into its parent's branch counts there), and it is why a refusal
/// still says which of the two questions its number came from.
#[derive(Default)]
struct WorktreeFacts {
    /// Canonical root -> each node's base and fork, replaced whole by every
    /// walk of the tree that publishes it.
    live: Mutex<HashMap<PathBuf, NodeFacts>>,
}

/// The process's own book of what each tree's worktrees are measured against —
/// see [`WorktreeFacts`].
static WORKTREE_FACTS: OnceLock<WorktreeFacts> = OnceLock::new();

fn worktree_facts() -> &'static WorktreeFacts {
    WORKTREE_FACTS.get_or_init(WorktreeFacts::default)
}

/// The book's key: one path per repository, so the same checkout named two ways
/// is one key. A path that cannot be resolved — a directory deleted under a
/// dying tree — is its own name, which only ever adds a book nobody reads again
/// (`agent::writer_key`'s rule).
fn facts_key(dir: &Path) -> PathBuf {
    std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf())
}

/// One tree's published facts, alive for as long as the caller holds the guard.
///
/// The guard is the publication's lifetime on purpose: an `App` that goes away
/// must not leave a later tree on the same root judged by its nodes, and the
/// book has to be process-wide because the actor that asks holds no handle to
/// the tree that knows.
#[must_use]
pub struct PublishedFacts {
    root: PathBuf,
}

impl PublishedFacts {
    /// Replace this root's facts with one walk of the tree: every node's id,
    /// the base its own work is measured against (`App::fork_base`) and the
    /// fork revision it was created at, when the tree knows it.
    ///
    /// A whole replacement, not a merge: a node whose row is gone must not keep
    /// answering the cap with a worktree that is gone with it.
    pub fn set(&self, facts: impl IntoIterator<Item = (u64, String, Option<String>)>) {
        let facts: NodeFacts = facts
            .into_iter()
            .map(|(id, base, fork)| (id, (base, fork)))
            .collect();
        worktree_facts()
            .live
            .lock()
            .expect("no tree holds the book while it is poisoned")
            .insert(self.root.clone(), facts);
    }

    /// What this guard has published, in id order: the read the UI's own tests
    /// pin the wiring with (`App::refresh_git` → this book). Production asks
    /// the book one id at a time through `published_facts`.
    pub fn published(&self) -> Option<Vec<(u64, String, Option<String>)>> {
        worktree_facts()
            .live
            .lock()
            .expect("no tree holds the book while it is poisoned")
            .get(&self.root)
            .map(|facts| {
                let mut rows: Vec<(u64, String, Option<String>)> = facts
                    .iter()
                    .map(|(id, (base, fork))| (*id, base.clone(), fork.clone()))
                    .collect();
                rows.sort_by_key(|(id, ..)| *id);
                rows
            })
    }
}

impl Drop for PublishedFacts {
    fn drop(&mut self) {
        worktree_facts()
            .live
            .lock()
            .expect("no tree holds the book while it is poisoned")
            .remove(&self.root);
    }
}

/// Publish the facts of the tree at `root`; the returned guard owns them until
/// it is dropped. [`PublishedFacts::set`] is the write a git read makes.
pub fn publish_worktree_facts(root: &Path) -> PublishedFacts {
    PublishedFacts {
        root: facts_key(root),
    }
}

/// The base and fork a tree published for one worktree — `key` is
/// [`facts_key`] of the root, resolved once by [`unlandable`] — or none for a
/// worktree no tree names.
fn published_facts(key: &Path, id: u64) -> Option<(String, Option<String>)> {
    worktree_facts()
        .live
        .lock()
        .expect("no tree holds the book while it is poisoned")
        .get(key)
        .and_then(|facts| facts.get(&id))
        .cloned()
}

/// The isolated worktrees that exist and are **not** landable: what
/// [`MAX_WORKTREES`] counts.
///
/// A landable worktree is one the next sweep takes, so it must not be what
/// refuses a spawn — the cap exists to turn today's failure, a `git worktree add`
/// that dies *after* the id was spent, into a planned refusal that names what to
/// clear (finding H17). Read-only, so a caller may ask without changing the
/// repository, and it answers with nothing when git cannot answer at all: a
/// count that cannot be taken is not a hundred worktrees, it is no answer.
///
/// The question is the sweep's own for every worktree a tree has published
/// (`WorktreeFacts`): the node's base — its parent's branch, or `HEAD` — and
/// its fork revision, exactly the pair `App::refresh_git` hands
/// [`reclaimable`] — whose answers `App::sweep_worktrees` applies. A nested
/// child merged only into its parent's branch is
/// therefore *not* counted, which is the arithmetic finding F7 proved wrong:
/// asking every worktree against `HEAD` with no fork counted it although the
/// sweep would land it. A worktree no tree names — a leftover on disk, an agent
/// restored without a base — is still asked against `HEAD` with no fork, which
/// is the conservative side, and the refusal says which question its number
/// came from.
pub fn unlandable(root: &Path) -> Vec<u64> {
    let Some(worktrees) = worktrees(root) else {
        return Vec::new();
    };
    let Some(head_sha) = resolve(root, "HEAD") else {
        return Vec::new();
    };
    let key = facts_key(root);
    // One resolution per base, however many worktrees hang off it: a base is a
    // parent's branch, and a hundred children can share one.
    let mut bases: HashMap<String, Option<String>> = HashMap::new();
    let mut ids: Vec<u64> = worktrees
        .iter()
        .filter(|worktree| worktree.on_disk())
        .filter_map(|worktree| worktree.id)
        .filter(|id| {
            let (base, base_sha, fork) = match published_facts(&key, *id) {
                Some((base, fork)) => {
                    let sha = bases
                        .entry(base.clone())
                        .or_insert_with(|| resolve(root, &base))
                        .clone();
                    match sha {
                        Some(sha) => (base, sha, fork),
                        // A base git cannot resolve is no answer, and an
                        // unanswerable worktree is counted: the sweep would
                        // keep it for the same reason (`reclaimable`).
                        None => return true,
                    }
                }
                None => ("HEAD".to_string(), head_sha.clone(), None),
            };
            matches!(
                probe(root, *id, &base, &base_sha, fork.as_deref()),
                Reclaimable::Kept(_)
            )
        })
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// `1 commit`, `2 commits` — a count that reads as English, because these
/// lines are read by a human deciding what to keep.
fn counted(count: u64, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

/// What [`commit_all`] found in the worktree it was given: the two answers a
/// put-away commit can have, plus the third one that used to be silent.
///
/// The `None` this replaces said "the run changed nothing" about a checkout
/// whose only new files matched the repository's own `.gitignore`, and the sweep
/// then deleted them with the checkout (finding F1). "Nothing changed" must
/// never be said about a run that changed the filesystem, so paths a commit
/// cannot keep are their own answer and a caller has to name them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Commit {
    /// The work is committed. The short revision, for the row.
    Made(String),
    /// Nothing changed at all: no tracked edit, no untracked file, no ignored
    /// path.
    Nothing,
    /// The only paths git saw are ones it ignores, so there was nothing to
    /// commit and nothing a commit could keep. Named, so a row can say where the
    /// deliverable is.
    Ignored(Vec<String>),
}

/// Commit everything in the worktree `dir` under `subject`, and answer what was
/// there — the short revision, [`Commit::Nothing`] when the run changed nothing
/// at all, or the ignored paths when those are all it changed (finding F1).
///
/// It refuses to commit anywhere but the worktree it was given. `git -C <dir>`
/// walks up to the enclosing repository, so a directory under `.mush/wt` that is
/// no longer a worktree — a hand `git worktree remove`, then a write from a run
/// that was already in flight — is an ordinary directory inside the human's
/// checkout: committing there would stage and commit the human's own work, on
/// the human's branch, under mush's subject and identity (finding F8). `dir`
/// must be the root of its own working tree; anything else is refused as
/// "`<dir>` is no longer a worktree" and never commits somewhere up the tree.
///
/// The identity, the message and the *signature* are supplied here (`-c
/// user.name=…`, `-c user.email=…`, `-c commit.gpgsign=false`, `--no-verify`),
/// so a commit does not depend on the human's identity, never runs their
/// commit hooks, and never signs. Signing is configuration, not a hook, and it
/// is the one part of the human's git setup a put-away commit cannot inherit: a
/// machine that signs every commit by default (`commit.gpgsign=true`, in a
/// config or in the repository) has no key here, so without the flag every
/// isolated run ended as uncommitted work — the parent read an error instead of
/// a revision, the worktree was correctly kept for holding it, and the count
/// that refuses spawns at [`MAX_WORKTREES`] rose by one per child (finding
/// F2). The index is that worktree's own, so a commit here cannot touch the
/// human's index either.
pub fn commit_all(dir: &Path, subject: &str) -> Result<Commit, String> {
    if !is_checkout(dir) {
        return Err(format!("{} is no longer a worktree", dir.display()));
    }
    let found =
        changes(dir).ok_or_else(|| format!("git could not read {} for a commit", dir.display()))?;
    if found.is_empty() {
        return Ok(Commit::Nothing);
    }
    if found.iter().all(|change| change.ignored) {
        return Ok(Commit::Ignored(
            found.iter().map(|change| change.path.clone()).collect(),
        ));
    }
    run(dir, &["add", "-A"])?;
    run(
        dir,
        &[
            "-c",
            "user.name=mush",
            "-c",
            "user.email=mush@local",
            // The one config key a commit must not inherit: a machine that
            // signs by default fails a commit it cannot sign, and this commit
            // has no key and no human to ask for one (finding F2). A `-c`
            // outranks both the repository's and the human's config, so the
            // signing policy never decides whether a run's work is kept.
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--no-verify",
            "-qm",
            subject,
        ],
    )?;
    Ok(Commit::Made(run(dir, &["rev-parse", "--short", "HEAD"])?))
}

/// A revision resolved to its commit id, or `None` when it does not exist. The
/// id is what gets passed on: it cannot be mistaken for an option, and this is
/// the one home for resolving an untrusted name to a sha.
pub fn resolve(dir: &Path, name: &str) -> Option<String> {
    let sha = git(
        dir,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{name}^{{commit}}"),
        ],
    )?;
    if sha.is_empty() {
        None
    } else {
        Some(sha)
    }
}

fn diff_stat(dir: &Path, args: &[&str]) -> Option<Stat> {
    let text = git(dir, args)?;
    Some(parse_shortstat(&text))
}

/// Parse `git diff --shortstat`: ` 3 files changed, 12 insertions(+), 4 deletions(-)`.
/// Any part may be missing — git only prints the lines that apply — and an
/// empty string is a clean tree.
pub fn parse_shortstat(text: &str) -> Stat {
    if text.trim().is_empty() {
        return Stat::default();
    }
    let mut stat = Stat::default();
    let words: Vec<&str> = text
        .split_whitespace()
        .map(|word| word.trim_end_matches(','))
        .collect();
    for (index, word) in words.iter().enumerate() {
        // Every count precedes its noun: `12 insertions(+)`.
        let count = || {
            words
                .get(index.saturating_sub(1))
                .and_then(|n| n.parse().ok())
        };
        match *word {
            "file" | "files" => stat.files = count().unwrap_or(stat.files),
            "insertion(+)" | "insertions(+)" => stat.added = count().unwrap_or(stat.added),
            "deletion(-)" | "deletions(-)" => stat.removed = count().unwrap_or(stat.removed),
            _ => {}
        }
    }
    stat
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scratch::Scratch;
    use std::fs;
    use std::process::Command;

    #[test]
    fn shortstat_parses_every_shape() {
        assert_eq!(parse_shortstat(""), Stat::default());
        assert_eq!(
            parse_shortstat(" 1 file changed, 1 insertion(+)"),
            Stat {
                files: 1,
                added: 1,
                removed: 0
            }
        );
        assert_eq!(
            parse_shortstat(" 3 files changed, 12 insertions(+), 4 deletions(-)"),
            Stat {
                files: 3,
                added: 12,
                removed: 4
            }
        );
        assert_eq!(
            parse_shortstat(" 2 files changed, 5 deletions(-)"),
            Stat {
                files: 2,
                added: 0,
                removed: 5
            }
        );
    }

    #[test]
    fn compact_reads_like_a_diff_line() {
        assert_eq!(
            Stat {
                files: 1,
                added: 12,
                removed: 3
            }
            .compact(),
            "+12−3"
        );
        assert_eq!(Stat::default().compact(), "±0");
    }

    #[test]
    fn a_huge_diff_keeps_its_count() {
        let stat = parse_shortstat(" 1 file changed, 5000000000 insertions(+)");
        assert_eq!(stat.files, 1);
        assert_eq!(stat.added, 5_000_000_000, "u32 would have read this as 0");
        assert_eq!(stat.removed, 0);
    }

    /// A branch name is untrusted input: it must reach git as a revision, never
    /// as an option. `--output=…` used to make git write a file and report a
    /// silent zero diff.
    #[test]
    fn a_ref_name_is_never_read_as_an_option() {
        let dir = init_repo("options");
        assert_eq!(branch_stat(&dir, "-x", "master"), None);
        assert_eq!(branch_stat(&dir, "master", "-x"), None);
        assert_eq!(
            branch_stat(&dir, "--output=evil", "master"),
            None,
            "an option-shaped ref must not reach the diff"
        );
        assert!(
            !dir.join("evil...master").exists(),
            "git wrote a file named after a ref"
        );
        // The ordinary case still works.
        let stat = branch_stat(&dir, "HEAD", "master").unwrap();
        assert!(stat.is_empty(), "HEAD is master here: {stat:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// A mutating verb reports git's own message, and the subject it wrote is
    /// readable back: this is the pair a leftover worktree is identified by.
    #[test]
    fn run_commits_and_the_subject_reads_back() {
        let dir = init_repo("verb");
        fs::write(dir.join("b.txt"), "two\n").unwrap();
        run(&dir, &["add", "-A"]).unwrap();
        run(
            &dir,
            &[
                "-c",
                "user.name=mush",
                "-c",
                "user.email=mush@local",
                "commit",
                "-qm",
                "mush #4: port the parser",
            ],
        )
        .unwrap();
        assert_eq!(
            subject_of(&dir, "HEAD").as_deref(),
            Some("mush #4: port the parser")
        );
        // A revision that does not exist is not a subject, and neither is a
        // missing branch.
        assert_eq!(subject_of(&dir, "mush/99"), None);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A failing verb must carry git's reason rather than an empty error: that
    /// message is what tells a human a merge conflicted.
    #[test]
    fn a_failed_verb_reports_why() {
        let dir = init_repo("verb-fail");
        let error = run(&dir, &["merge", "no-such-branch"]).unwrap_err();
        assert!(!error.is_empty());
        assert!(
            error.contains("no-such-branch") || error.contains("not something we can merge"),
            "{error}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// The one failure git says nothing about is named by the caller, not read
    /// back out of the error: `worktree_add` passes `worktree add`, so a silent
    /// add cannot be reported as the group it lives in. This is the mechanism
    /// that replaced matching the error against a copy of its own text.
    #[test]
    fn a_silent_failure_is_named_by_the_caller() {
        let dir = init_repo("verb-silent");
        // `--quiet` and an unresolvable revision: exit 1 with both streams
        // empty, which is the silent path.
        let error = run_named(
            &dir,
            "worktree add",
            &["rev-parse", "--verify", "-q", "no-such-ref"],
        )
        .unwrap_err();
        assert_eq!(error, "git worktree add failed");
        let _ = fs::remove_dir_all(&dir);
    }

    /// The porcelain listing has shapes a repository can really be in, and the
    /// parser has to survive all of them: a detached checkout (no branch line),
    /// a block split by blank lines, and a branch that is not mush's.
    #[test]
    fn porcelain_worktrees_parse_in_every_shape() {
        let text = "worktree /repo\nHEAD abc\nbranch refs/heads/main\n\n\
                    worktree /repo/.mush/wt/3\nHEAD def\nbranch refs/heads/mush/3\n\n\
                    worktree /repo/detached\nHEAD 0123\ndetached\n\n\
                    worktree /repo/mine\nHEAD 4567\nbranch refs/heads/feature/x\n\n\
                    worktree /repo/.mush/wt/9\nHEAD fff\nbranch refs/heads/mush/9\nprunable gitdir file points to non-existent location\n\n";
        let list = parse_worktrees(text);
        assert_eq!(list.len(), 5, "{list:?}");
        assert_eq!(list[0].path, PathBuf::from("/repo"));
        assert_eq!(list[0].branch.as_deref(), Some("main"));
        assert_eq!(list[0].id, None, "main is not an agent's branch");
        assert_eq!(list[1].path, PathBuf::from("/repo/.mush/wt/3"));
        assert_eq!(list[1].branch.as_deref(), Some("mush/3"));
        assert_eq!(list[1].id, Some(3));
        assert_eq!(list[2].branch, None, "a detached worktree has no branch");
        assert_eq!(list[2].id, None);
        assert_eq!(list[3].id, None, "someone else's branch stays unnamed");
        // `prunable` is a line, not a worktree: git still names the branch and
        // the id, and nothing in the parse treats the block as missing.
        assert_eq!(list[4].id, Some(9), "a prunable entry keeps its branch");
        // A trailing blank line, and a listing that is only whitespace.
        assert_eq!(parse_worktrees("\n\n").len(), 0);
        assert_eq!(parse_worktrees("").len(), 0);
    }

    /// The path and the branch are one formatting rule, and the id round-trips
    /// through the branch name: that is what lets a leftover be registered.
    #[test]
    fn the_path_and_branch_are_one_rule() {
        let root = Path::new("/repo");
        assert_eq!(worktree_rel(12), ".mush/wt/12");
        assert_eq!(worktree_path(root, 12), PathBuf::from("/repo/.mush/wt/12"));
        assert_eq!(branch_name(12), "mush/12");
        assert_eq!(worktree_id(&branch_name(12)), Some(12));
        assert_eq!(worktree_id("mush/"), None);
        assert_eq!(worktree_id("mush/x"), None);
        assert_eq!(worktree_id("main"), None);
        assert_eq!(worktree_id("refs/heads/mush/1"), None);
        // The top of the id space has no floor above it, so it names no child
        // mush could hold; one past the space reads as no name at all, and the
        // name one below the top is the one D3's rule missed: its floor is
        // `u64::MAX`, and the draw after that floor overflows.
        assert_eq!(worktree_id("mush/18446744073709551615"), None);
        assert_eq!(worktree_id("mush/18446744073709551616"), None);
        assert_eq!(
            worktree_id("mush/18446744073709551614"),
            None,
            "a floor of u64::MAX has no room for the next draw's + 1"
        );
        assert_eq!(worktree_id("mush/18446744073709551613"), Some(MAX_AGENT_ID));

        // The namespace and the id are two questions: a refusable name is still
        // in mush's namespace, and a branch outside it never was mush's.
        assert!(is_child_branch("mush/9"));
        assert!(is_child_branch("mush/18446744073709551615"));
        assert!(is_child_branch("mush/x"));
        assert!(!is_child_branch("main"));
    }

    /// The last holdable id is [`MAX_AGENT_ID`]: it has a floor the counter can
    /// still count from, while the name above it does not. The drawing half of
    /// the rule lives in `Ids::next_agent`, but the branch door is where every
    /// outside road passes, so the equality is pinned here as the fact it is.
    #[test]
    fn a_name_with_no_room_to_count_above_its_id_is_not_a_child() {
        assert_eq!(worktree_id(&branch_name(MAX_AGENT_ID)), Some(MAX_AGENT_ID));
        assert_eq!(
            worktree_id(&branch_name(MAX_AGENT_ID + 1)),
            None,
            "the floor above it is u64::MAX, where the next draw's + 1 overflows"
        );
        assert_eq!(worktree_id(&branch_name(u64::MAX)), None);
        assert!(
            is_child_branch(&branch_name(MAX_AGENT_ID + 1)),
            "and it is still mush's namespace, so a caller names it for the human"
        );
    }

    /// "No commits yet" and "no git at all" are different answers for a human:
    /// one is a command they can run, the other is a program that is not
    /// installed. They must not collapse into one `false` — which is what a
    /// renamed message in `run` would do, silently, so the distinction is
    /// pinned here rather than left to a string comparison nobody tests.
    #[test]
    fn a_missing_git_is_not_a_repository_without_commits() {
        assert_eq!(head_answer(Ok("abc123".into())), Some(true));
        assert_eq!(head_answer(Err(GIT_UNAVAILABLE.to_string())), None);
        assert_eq!(
            head_answer(Err("fatal: Needed a single revision".to_string())),
            Some(false),
            "git answered: the repository is just empty"
        );
        // The message `has_commits` compares against is the one `run` writes.
        assert_eq!(GIT_UNAVAILABLE, "git binary unavailable");
    }

    /// The road back from a checkout that was taken away under a branch that
    /// outlived it: the checkout goes back on the branch, at the branch's tip,
    /// with the branch's own work in it. A branch git no longer has is the other
    /// answer — a refusal, because the work is gone and there is nothing to
    /// resume ([`ensure_worktree`]).
    #[test]
    fn a_checkout_is_put_back_on_the_branch_that_outlived_it() {
        let dir = init_repo("restore-checkout");
        let (path, branch, _unplaced) = worktree_add(&dir, 3, None).unwrap();
        fs::write(path.join("work.txt"), "the work\n").unwrap();
        commit_all(&path, "mush #3: the work").unwrap();
        let tip = resolve(&dir, &branch).unwrap();
        assert!(
            is_checkout(&path),
            "a linked worktree carries a `.git` file"
        );

        // A checkout that is already there is left exactly as it is: the door
        // never blows away a tree a run is working in.
        assert_eq!(
            ensure_worktree(&dir, 3, &branch),
            Ok((path.clone(), vec![]))
        );
        assert_eq!(
            fs::read_to_string(path.join("work.txt")).unwrap(),
            "the work\n",
            "and nothing about it moved"
        );

        // A hand-run `git worktree remove`: the checkout goes, the branch stays.
        run(&dir, &["worktree", "remove", "--force", &worktree_rel(3)]).unwrap();
        assert!(!path.exists());
        assert!(
            checkout_restorable(&dir, 3, &branch),
            "a branch git still has is a checkout away"
        );
        assert_eq!(
            ensure_worktree(&dir, 3, &branch),
            Ok((path.clone(), vec![]))
        );
        assert!(
            is_checkout(&path),
            "a checkout git made, not a bare directory"
        );
        assert_eq!(
            resolve(&path, "HEAD").as_deref(),
            Some(tip.as_str()),
            "HEAD is the branch's tip — where the agent's own HEAD was"
        );
        assert_eq!(
            fs::read_to_string(path.join("work.txt")).unwrap(),
            "the work\n",
            "and the branch's work is in it"
        );

        // A branch git no longer has: the work is gone, and no run starts in a
        // directory no branch names. The path is not made either — a branch git
        // lost is never re-created at the root's `HEAD`: `worktree_add` is the
        // door a *new* branch is made at, and only a spawn asks for one.
        run(&dir, &["worktree", "remove", "--force", &worktree_rel(3)]).unwrap();
        run(&dir, &["branch", "-D", &branch]).unwrap();
        assert_eq!(
            ensure_worktree(&dir, 3, &branch),
            Err(format!("{branch} is gone — the work cannot be resumed"))
        );
        assert!(!path.exists(), "and nothing was created in its place");
        assert!(
            !checkout_restorable(&dir, 3, &branch),
            "the gates refuse a wake with no branch to run on"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A checkout that is there is never written over, and that is the whole of
    /// the door's first state: a run's uncommitted work is the only copy of it,
    /// so "put the checkout back" must not mean "make a clean one".
    #[test]
    fn a_dirty_checkout_is_left_exactly_as_it_is() {
        let dir = init_repo("restore-dirty");
        let (path, branch, _) = worktree_add(&dir, 12, None).unwrap();
        fs::write(path.join("tracked.txt"), "before\n").unwrap();
        commit_all(&path, "mush #12: the tracked file").unwrap();
        fs::write(path.join("tracked.txt"), "edited in the checkout\n").unwrap();
        fs::write(path.join("untracked.txt"), "only here\n").unwrap();

        assert_eq!(
            ensure_worktree(&dir, 12, &branch),
            Ok((path.clone(), vec![]))
        );
        assert_eq!(
            fs::read_to_string(path.join("tracked.txt")).unwrap(),
            "edited in the checkout\n",
            "the dirty edit is still there"
        );
        assert_eq!(
            fs::read_to_string(path.join("untracked.txt")).unwrap(),
            "only here\n",
            "and so is the file no commit would keep"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// The other shape a removal leaves: git still registers the path with no
    /// directory behind it — an `rm -rf`, a process killed mid-removal. `worktree
    /// add` refuses such an entry as "a missing but already registered
    /// worktree" (measured on git 2.55), so the restore prunes first and the
    /// entry goes with the checkout it named.
    #[test]
    fn a_stale_registration_is_pruned_before_the_checkout_goes_back() {
        let dir = init_repo("restore-stale");
        let (path, name, _unplaced) = worktree_add(&dir, 4, None).unwrap();
        fs::remove_dir_all(&path).unwrap();
        assert!(
            worktrees(&dir)
                .unwrap()
                .iter()
                .any(|worktree| worktree.path == path),
            "git still lists the checkout whose directory is gone"
        );
        assert_eq!(ensure_worktree(&dir, 4, &name), Ok((path.clone(), vec![])));
        assert!(is_checkout(&path));
        assert_eq!(branch(&path).as_deref(), Some(name.as_str()));
        let _ = fs::remove_dir_all(&dir);
    }

    /// A directory in a checkout's place is what a run in a *gone* workspace
    /// leaves behind (finding S1), and it is not a checkout: with the branch
    /// gone the door refuses on the branch, and with the branch still there it
    /// leaves the path for git's own add, which refuses a directory that is not
    /// empty. Either way the file a removal would have destroyed is still
    /// there.
    #[test]
    fn a_plain_directory_is_not_a_checkout_to_put_back() {
        let dir = init_repo("restore-plain");
        let path = worktree_path(&dir, 8);
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("phantom.txt"), "written in a gone workspace\n").unwrap();
        assert!(!is_checkout(&path));
        // No branch: the door refuses before git is asked anything.
        assert_eq!(
            ensure_worktree(&dir, 8, &branch_name(8)),
            Err(format!(
                "{} is gone — the work cannot be resumed",
                branch_name(8)
            ))
        );
        assert!(!is_checkout(&path), "nothing was created on top of it");
        assert_eq!(
            fs::read_to_string(path.join("phantom.txt")).unwrap(),
            "written in a gone workspace\n",
            "and the file a removal would have destroyed is still there"
        );
        // A branch that exists does not make a plain directory a checkout: the
        // directory a run in a gone workspace left holds a file (finding S1),
        // and git refuses to add into a directory that is not empty. The
        // refusal is git's own words rather than a made-up one, and nothing is
        // created over the file that is the only copy of whatever was written.
        worktree_add(&dir, 9, None).unwrap();
        let real = worktree_path(&dir, 9);
        run(&dir, &["worktree", "remove", "--force", &worktree_rel(9)]).unwrap();
        fs::create_dir_all(&real).unwrap();
        fs::write(real.join("phantom.txt"), "written in a gone workspace\n").unwrap();
        assert!(ensure_worktree(&dir, 9, &branch_name(9)).is_err());
        assert!(!is_checkout(&real), "nothing was created on top of it");
        assert_eq!(
            fs::read_to_string(real.join("phantom.txt")).unwrap(),
            "written in a gone workspace\n",
            "and the file a removal would have destroyed is still there"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A linked worktree is its own checkout only when its `.git` gitfile, the
    /// admin dir's back-link and its commondir all agree: a gitfile aimed at
    /// the main repo or at another worktree used to count as one, and
    /// `commit_all` then committed the human's own work onto the human's
    /// branch (finding F8). Relative gitdirs, symlinked paths and the
    /// main-repo-removed shape all have one answer here.
    #[test]
    fn a_checkout_is_only_its_own_linked_worktree() {
        let dir = init_repo("strict-checkout");
        let (one, _branch, _) = worktree_add(&dir, 1, None).unwrap();
        let (two, _branch2, _) = worktree_add(&dir, 2, None).unwrap();
        assert!(is_checkout(&one));
        assert!(is_checkout(&two));
        assert!(
            !is_checkout(&dir),
            "the main checkout's `.git` is a directory, not a linked worktree's gitfile"
        );
        let sub = one.join("sub");
        fs::create_dir_all(&sub).unwrap();
        assert!(!is_checkout(&sub), "a subdirectory is not its own worktree");

        // Absolute gitdir is git's usual writing.
        let absolute = fs::read_to_string(one.join(".git")).unwrap();
        assert!(absolute.starts_with("gitdir: /"), "{absolute}");

        // A relative gitdir resolves against the directory holding the file.
        fs::write(one.join(".git"), "gitdir: ../../../.git/worktrees/1\n").unwrap();
        assert!(is_checkout(&one), "a relative gitdir must resolve");

        // A symlinked worktree path is the same checkout.
        let link = dir.join("link-one");
        std::os::unix::fs::symlink(&one, &link).unwrap();
        assert!(is_checkout(&link), "canonicalize must see through the link");
        fs::remove_file(&link).unwrap();

        // Pointing at the main repo is not a checkout.
        let saved = fs::read_to_string(one.join(".git")).unwrap();
        fs::write(
            one.join(".git"),
            format!("gitdir: {}\n", dir.join(".git").display()),
        )
        .unwrap();
        assert!(!is_checkout(&one), "the main repo is not a linked worktree");

        // Pointing at another worktree's admin dir is not this checkout.
        let other = fs::read_to_string(two.join(".git")).unwrap();
        fs::write(one.join(".git"), &other).unwrap();
        assert!(
            !is_checkout(&one),
            "another worktree's admin dir is not ours"
        );
        fs::write(one.join(".git"), &saved).unwrap();
        assert!(is_checkout(&one), "the real gitfile still answers");

        // The main `.git` removed: the admin dir is gone and the gitfile is
        // dangling.
        fs::remove_dir_all(dir.join(".git")).unwrap();
        assert!(!is_checkout(&one), "a dangling gitfile is not a checkout");
        let _ = fs::remove_dir_all(&dir);
    }

    /// `commit_all` refuses every shape that is not the worktree's own root:
    /// a gitfile pointing at the main repo (the audit's hijack), at another
    /// worktree, or nowhere, and a subdirectory. The human's HEAD and index
    /// stay untouched in each.
    #[test]
    fn a_commit_refuses_a_gitfile_pointing_elsewhere() {
        let dir = init_repo("commit-hijack");
        fs::create_dir_all(dir.join(".mush")).unwrap();
        fs::write(dir.join(".mush/.gitignore"), "*\n").unwrap();
        fs::write(dir.join("a.txt"), "the human's half-finished edit\n").unwrap();
        fs::write(dir.join("notes.txt"), "the human's untracked file\n").unwrap();
        let head = resolve(&dir, "HEAD").unwrap();
        let before = git(&dir, &["status", "--porcelain"]).unwrap();
        let (one, _branch, _) = worktree_add(&dir, 1, None).unwrap();
        let (two, _branch2, _) = worktree_add(&dir, 2, None).unwrap();

        // A `.git` file pointing at the main repo used to count as a checkout.
        fs::write(
            one.join(".git"),
            format!("gitdir: {}\n", dir.join(".git").display()),
        )
        .unwrap();
        let error = commit_all(&one, "mush #1: hijack").unwrap_err();
        assert!(error.contains("is no longer a worktree"), "{error}");

        // Another worktree's gitfile is not this worktree either.
        let other = fs::read_to_string(two.join(".git")).unwrap();
        fs::write(one.join(".git"), &other).unwrap();
        let error = commit_all(&one, "mush #1: hijack").unwrap_err();
        assert!(error.contains("is no longer a worktree"), "{error}");

        // A dangling gitfile is the same answer.
        fs::write(one.join(".git"), "gitdir: /nowhere/.git/worktrees/1\n").unwrap();
        let error = commit_all(&one, "mush #1: hijack").unwrap_err();
        assert!(error.contains("is no longer a worktree"), "{error}");

        assert_eq!(resolve(&dir, "HEAD").unwrap(), head);
        assert_eq!(git(&dir, &["status", "--porcelain"]).unwrap(), before);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A dead `.git` gitfile as the directory's only entry is the one thing the
    /// door removes: git cannot recover from such a path itself (`prune` is a
    /// no-op and `add` refuses `already exists`), and with nothing else in the
    /// directory no human's work can be lost.
    #[test]
    fn a_dead_gitfile_that_is_the_only_entry_is_replaced_by_the_checkout() {
        let dir = init_repo("restore-dead-sole");
        run(&dir, &["branch", &branch_name(5)]).unwrap();
        let path = worktree_path(&dir, 5);
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join(".git"), "gitdir: /nowhere/.git/worktrees/5\n").unwrap();
        assert!(!is_checkout(&path));
        let (made, _unplaced) = ensure_worktree(&dir, 5, &branch_name(5)).unwrap();
        assert_eq!(made, path);
        assert!(is_checkout(&path), "the checkout was put back");
        assert_eq!(branch(&path).as_deref(), Some(branch_name(5).as_str()));
        let _ = fs::remove_dir_all(&dir);
    }

    /// A dead `.git` beside another file is never removed: the other file may
    /// be the only copy of something a human wrote (finding S1), so the door
    /// refuses in words and deletes nothing.
    #[test]
    fn a_dead_gitfile_beside_another_file_is_refused_and_nothing_is_deleted() {
        let dir = init_repo("restore-dead-beside");
        run(&dir, &["branch", &branch_name(6)]).unwrap();
        let path = worktree_path(&dir, 6);
        fs::create_dir_all(&path).unwrap();
        let gitfile = "gitdir: /nowhere/.git/worktrees/6\n";
        fs::write(path.join(".git"), gitfile).unwrap();
        fs::write(path.join("phantom.txt"), "only copy\n").unwrap();
        let error = ensure_worktree(&dir, 6, &branch_name(6)).unwrap_err();
        assert!(error.contains("nothing was deleted"), "{error}");
        assert!(error.contains("beside other files"), "{error}");
        assert_eq!(fs::read_to_string(path.join(".git")).unwrap(), gitfile);
        assert_eq!(
            fs::read_to_string(path.join("phantom.txt")).unwrap(),
            "only copy\n"
        );
        assert!(!is_checkout(&path));
        let _ = fs::remove_dir_all(&dir);
    }

    /// A `.git` file pointing at the main repo, or at another worktree, is a
    /// live pointer somewhere else — not a dead worktree to clean up. The door
    /// refuses in words and leaves the file exactly as it is, even when it is
    /// the directory's only entry.
    #[test]
    fn a_gitfile_pointing_at_another_repo_is_refused_and_not_deleted() {
        let dir = init_repo("restore-hijack");
        run(&dir, &["branch", &branch_name(7)]).unwrap();
        let path = worktree_path(&dir, 7);
        fs::create_dir_all(&path).unwrap();
        let main = format!("gitdir: {}\n", dir.join(".git").display());
        fs::write(path.join(".git"), &main).unwrap();
        assert!(!is_checkout(&path));
        let error = ensure_worktree(&dir, 7, &branch_name(7)).unwrap_err();
        assert!(
            error.contains("not at a worktree of this repository"),
            "{error}"
        );
        assert_eq!(fs::read_to_string(path.join(".git")).unwrap(), main);

        let (two, _branch, _) = worktree_add(&dir, 8, None).unwrap();
        let other = fs::read_to_string(two.join(".git")).unwrap();
        fs::write(path.join(".git"), &other).unwrap();
        let error = ensure_worktree(&dir, 7, &branch_name(7)).unwrap_err();
        assert!(
            error.contains("not at a worktree of this repository"),
            "{error}"
        );
        assert_eq!(fs::read_to_string(path.join(".git")).unwrap(), other);
        assert!(!is_checkout(&path));
        let _ = fs::remove_dir_all(&dir);
    }

    /// A repository with no branch to put back is refused in the repository's
    /// own words, not in a sentence about a branch that never existed there: a
    /// fresh `git init` has no commit for any branch to start at, and a
    /// directory that is not a repository has no `HEAD` either. Neither creates
    /// anything before it asks (finding F16).
    #[test]
    fn a_repo_nothing_can_be_branched_from_refuses_in_mush_words() {
        let unborn = Scratch::new("restore-unborn");
        run(&unborn, &["init", "-q"]).unwrap();
        let branch = branch_name(10);
        assert_eq!(
            ensure_worktree(&unborn, 10, &branch),
            Err("the repo has no commits yet — commit first or drop isolated".into())
        );
        assert!(
            !checkout_restorable(&unborn, 10, &branch),
            "and the gates refuse the wake in the same words"
        );
        assert!(
            !unborn.join(crate::session::MUSH_DIR).exists(),
            "nothing is created before the repository answers"
        );
        let _ = fs::remove_dir_all(&unborn);

        // Not a repository either: the other state `can_branch_from` names.
        let plain = Scratch::new("restore-not-a-repo");
        let branch = branch_name(11);
        assert_eq!(
            ensure_worktree(&plain, 11, &branch),
            Err("not a git repository".into())
        );
        assert!(!checkout_restorable(&plain, 11, &branch));
        assert!(!plain.join(crate::session::MUSH_DIR).exists());
        let _ = fs::remove_dir_all(&plain);
    }

    /// The two mutating worktree verbs against a real repository: a worktree is
    /// created where the formatter says, and its work commits once — the second
    /// call finds nothing and must not make an empty commit.
    #[test]
    fn a_worktree_is_added_and_committed_once() {
        let dir = init_repo("worktree-verbs");
        assert_eq!(has_commits(&dir), Some(true));
        let (path, branch, _unplaced) = worktree_add(&dir, 5, None).unwrap();
        assert_eq!(path, worktree_path(&dir, 5));
        assert_eq!(branch, branch_name(5));
        assert!(path.join(".git").exists(), "the worktree is a checkout");

        fs::write(path.join("work.txt"), "the work\n").unwrap();
        let made = commit_all(&path, "mush #5: do the thing").unwrap();
        assert!(
            matches!(made, Commit::Made(_)),
            "the worktree had work to commit: {made:?}"
        );
        assert_eq!(
            subject_of(&path, "HEAD").as_deref(),
            Some("mush #5: do the thing")
        );
        assert_eq!(
            commit_all(&path, "mush #5: do the thing").unwrap(),
            Commit::Nothing,
            "a clean worktree must not be committed again"
        );

        // A directory that is not a repository refuses before touching git's
        // worktree state, and says so.
        let plain = Scratch::new("git-plain");
        assert_eq!(
            worktree_add(&plain, 6, None).unwrap_err(),
            "not a git repository"
        );
        let _ = fs::remove_dir_all(&plain);

        // A repository with no commit yet is the other refusal: there is
        // nothing to branch from, and the reason says so.
        let unborn = Scratch::new("git-unborn");
        let init = |args: &[&str]| {
            Command::new("git")
                .arg("-C")
                .arg(&unborn)
                .args(args)
                .output()
                .unwrap();
        };
        init(&["init", "-q"]);
        assert_eq!(has_commits(&unborn), Some(false));
        assert_eq!(
            worktree_add(&unborn, 7, None).unwrap_err(),
            "the repo has no commits yet — commit first or drop isolated"
        );
        // With a base revision named, the refusal is the same: the
        // repository's question outranks the base's name, so the human reads
        // the sentence written for this case and not git's own about the
        // revision (finding F16).
        assert_eq!(
            worktree_add(&unborn, 7, Some("HEAD")).unwrap_err(),
            "the repo has no commits yet — commit first or drop isolated"
        );
        let _ = fs::remove_dir_all(&unborn);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A repository with no commit refuses *a base spawn too* with the sentence
    /// written for it, and spends no process on resolving a base that could not
    /// exist: the gate is the repository's own state, asked before git is made
    /// to look at the name — and the production road asks the same gate, in the
    /// same words, before it resolves the name (`spawn_tool`'s residual, fixed
    /// on the actor's side of the door).
    #[test]
    fn a_base_worktree_in_a_repo_without_commits_refuses_with_that_reason() {
        let unborn = Scratch::new("git-unborn-base");
        run(&unborn, &["init", "-q"]).unwrap();
        assert_eq!(has_commits(&unborn), Some(false));

        assert_eq!(
            worktree_add(&unborn, 9, Some("HEAD")).unwrap_err(),
            "the repo has no commits yet — commit first or drop isolated"
        );
        assert_eq!(
            worktree_add(&unborn, 9, None).unwrap_err(),
            "the repo has no commits yet — commit first or drop isolated"
        );
        assert!(
            !unborn.join(".mush").exists(),
            "and nothing was made before the refusal"
        );
        let _ = fs::remove_dir_all(&unborn);
    }

    /// A worktree is a checkout of refs, and git's `worktree add` does not
    /// populate submodules: a repository whose base tree records one gets an
    /// empty directory in the child's checkout with a clean `git status`, and
    /// the child is told to build in it (finding F5). The add fills it.
    #[test]
    fn a_submodule_repo_gets_its_submodules_in_the_new_worktree() {
        let source = init_repo("submodule-source");
        fs::write(source.join("s.txt"), "the submodule's file\n").unwrap();
        run(&source, &["add", "-A"]).unwrap();
        run(&source, &["commit", "-qm", "the submodule"]).unwrap();

        let dir = init_repo("submodule");
        run(
            &dir,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                source.to_str().unwrap(),
                "lib/sub",
            ],
        )
        .unwrap();
        run(&dir, &["commit", "-qm", "add the submodule"]).unwrap();

        // The local road needs no protocol permission: the clone is mush's own
        // command against a path, not a submodule clone over a URL, so the
        // `file` transport policy — which git applies to submodule clones the
        // user did not ask for — never enters into it.
        let (path, _branch, unplaced) = worktree_add(&dir, 6, Some("HEAD")).unwrap();

        assert!(
            unplaced.is_empty(),
            "the submodule came in at the commit the tree records, so nothing was left empty: \
             {unplaced:?}"
        );
        assert_eq!(
            status(&path).unwrap().dirty,
            0,
            "and git disagrees with nothing in the new checkout"
        );
        assert_eq!(
            fs::read_to_string(path.join("lib/sub/s.txt")).unwrap(),
            "the submodule's file\n",
            "the new checkout carries what the base tree records"
        );
        assert!(
            changes(&path).unwrap().is_empty(),
            "and the populated submodule is not a change git reports"
        );
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&source);
    }

    /// A recorded submodule commit the submodule's own remote never got is the
    /// case the local road exists for: `git submodule update` resolves the
    /// gitlink through the URL, and a source that does not have the commit
    /// cannot be checked out of it — measured below, the clone lands on the
    /// source's default branch, the checkout fails with `upload-pack: not our
    /// ref`, and the worktree is born dirty (the ` M lib/sub` of finding F5).
    /// The main checkout *is* that commit's home: work an agent did inside a
    /// submodule is committed there and pushed nowhere, which is exactly how
    /// the owner met this.
    ///
    /// The mechanism is a plain local clone — measured on git 2.55, a
    /// never-pushed commit that no ref reaches lands from the main checkout in
    /// tens of milliseconds: `clone --no-checkout --local` copies the object
    /// store (unreachable objects included) as hard links and writes no
    /// `objects/info/alternates`, so the new module owns its objects and a
    /// later `gc --prune=now` in the main store cannot pull them out from under
    /// it (measured: a `--reference` clone that borrows them stops being able to
    /// hold its commit after exactly that).
    #[test]
    fn an_unpushed_submodule_commit_comes_from_the_local_disk() {
        let source = init_repo("local-first-source");
        let dir = init_repo("local-first-super");
        git_in(
            &dir,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                source.to_str().unwrap(),
                "lib/sub",
            ],
        );
        git_in(&dir, &["commit", "-qm", "add the submodule"]);

        // The commit only this checkout has, made the way an agent makes one:
        // inside the submodule, on a detached HEAD, pushed nowhere.
        let sub = dir.join("lib/sub");
        git_in(&sub, &["checkout", "-q", "--detach"]);
        fs::write(sub.join("u.txt"), "the agent's own work\n").unwrap();
        git_in(&sub, &["add", "-A"]);
        git_in(&sub, &["commit", "-qm", "the agent's own work"]);
        let sha = resolve(&sub, "HEAD").unwrap();
        git_in(&dir, &["add", "lib/sub"]);
        git_in(&dir, &["commit", "-qm", "record the unpushed sha"]);
        assert_eq!(
            gitlink(&dir, "lib/sub"),
            sha,
            "the base tree records the unpushed commit"
        );
        assert!(
            run(&source, &["cat-file", "-e", &sha]).is_err(),
            "the submodule's URL does not have the commit — the URL is not the source below"
        );

        // Git's own road, as a control, in a worktree of its own: the road a
        // human would run by hand. It clones from the URL, cannot check the
        // recorded commit out, and leaves a checkout born dirty.
        let control = worktree_path(&dir, 7);
        git_in(
            &dir,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                &branch_name(7),
                control.to_str().unwrap(),
                "HEAD",
            ],
        );
        let old = {
            let _protocol = crate::GIT_ALLOW_PROTOCOL_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let _allow_file = crate::ProtocolInProcess::allow_file();
            run(&control, &["submodule", "update", "--init", "--recursive"])
        };
        assert!(
            old.is_err(),
            "a recorded commit the URL cannot serve cannot be checked out from it: {old:?}"
        );
        assert_eq!(
            status(&control).unwrap().dirty,
            1,
            "and that road leaves the checkout dirty (` M lib/sub`)"
        );

        // ... and mush's road, which takes the commit off local disk.
        let (path, _branch, unplaced) = worktree_add(&dir, 6, Some("HEAD")).unwrap();
        assert!(
            unplaced.is_empty(),
            "the main checkout held the commit, so nothing was left empty: {unplaced:?}"
        );
        assert_eq!(
            resolve(&path.join("lib/sub"), "HEAD").as_deref(),
            Some(sha.as_str()),
            "the submodule sits at the commit the tree records"
        );
        assert_eq!(
            fs::read_to_string(path.join("lib/sub/u.txt")).unwrap(),
            "the agent's own work\n",
            "with the work only the local disk had"
        );
        assert!(
            changes(&path).unwrap().is_empty(),
            "the worktree is born clean"
        );
        assert_eq!(status(&path).unwrap().dirty, 0, "and `status` agrees");

        // The caveat the mechanism was chosen for: the new module's object
        // store is its own, not a window onto the main store.
        let gitdir = git(&path.join("lib/sub"), &["rev-parse", "--absolute-git-dir"]).unwrap();
        let alternates = PathBuf::from(gitdir)
            .join("objects")
            .join("info")
            .join("alternates");
        let borrowed = fs::read_to_string(&alternates).unwrap_or_default();
        assert!(
            borrowed.trim().is_empty(),
            "the new module borrows objects from `{}`: {borrowed:?}",
            dir.display()
        );

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&source);
    }

    /// The opportunistic claim's actual test: the submodule's configured URL
    /// cannot answer at all (nothing listens on port 1 of the loopback, so any
    /// contact is a refused connection), the recorded commit exists only on
    /// local disk — and the checkout still lands, quickly, with no remote
    /// tried.
    ///
    /// `GIT_TRACE` is the proof of the last part: every `git` child appends its
    /// command line to the file, so a URL that only ever reaches a command on a
    /// network road cannot appear without that road having run. The wall-clock
    /// bound beside it is a runaway guard, not a claim about the machine: the
    /// measured road is tens of milliseconds, and one waiting on a dead address
    /// would not finish this test.
    #[test]
    fn a_submodule_lands_from_local_disk_without_touching_its_remote() {
        let source = init_repo("no-remote-source");
        let dir = init_repo("no-remote-super");
        git_in(
            &dir,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                source.to_str().unwrap(),
                "lib/sub",
            ],
        );
        git_in(&dir, &["commit", "-qm", "add the submodule"]);
        let sub = dir.join("lib/sub");
        git_in(&sub, &["checkout", "-q", "--detach"]);
        fs::write(sub.join("u.txt"), "the agent's own work\n").unwrap();
        git_in(&sub, &["add", "-A"]);
        git_in(&sub, &["commit", "-qm", "the agent's own work"]);
        let sha = resolve(&sub, "HEAD").unwrap();
        git_in(&dir, &["add", "lib/sub"]);
        // The URL is rewritten to one that can never answer; the commit is
        // still only on local disk.
        fs::write(
            dir.join(".gitmodules"),
            "[submodule \"lib/sub\"]\n\tpath = lib/sub\n\turl = http://127.0.0.1:1/mush-cannot-answer.git\n",
        )
        .unwrap();
        git_in(&dir, &["add", ".gitmodules"]);
        git_in(&dir, &["commit", "-qm", "point the URL at a dead address"]);

        let trace = dir.join("git-trace");
        let started = std::time::Instant::now();
        let (path, _branch, unplaced) = {
            let _trace_lock = crate::GIT_TRACE_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let _trace = crate::TraceInProcess::to(&trace);
            worktree_add(&dir, 6, Some("HEAD"))
        }
        .unwrap();
        let elapsed = started.elapsed();

        assert!(
            unplaced.is_empty(),
            "local disk held the commit, so nothing was left empty: {unplaced:?}"
        );
        assert_eq!(
            resolve(&path.join("lib/sub"), "HEAD").as_deref(),
            Some(sha.as_str()),
            "the submodule sits at the commit the tree records"
        );
        assert_eq!(
            fs::read_to_string(path.join("lib/sub/u.txt")).unwrap(),
            "the agent's own work\n",
            "and the commit's contents are the tree's"
        );
        assert!(
            changes(&path).unwrap().is_empty(),
            "the worktree is born clean"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(30),
            "the spawn waited on something for {elapsed:?}"
        );

        let seen = fs::read_to_string(&trace).unwrap_or_default();
        assert!(
            !seen.contains("127.0.0.1:1"),
            "mush reached the submodule's remote:\n{seen}"
        );

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&source);
    }

    /// The other side of "never a remote": when no local repository holds the
    /// recorded commit but the configured source does, mush leaves the
    /// directory empty and names the path — the honest state #249 landed —
    /// instead of fetching the commit from the network. The control shows the
    /// configured source *can* serve it, so the empty directory is mush's
    /// choice and not a source that happened to be missing.
    #[test]
    fn a_submodule_only_its_remote_holds_is_left_empty_and_named() {
        let source = init_repo("remote-only-source");
        fs::write(source.join("s.txt"), "the remote's copy\n").unwrap();
        git_in(&source, &["add", "-A"]);
        git_in(&source, &["commit", "-qm", "a commit only this source has"]);
        let sha = resolve(&source, "HEAD").unwrap();

        // The superproject records that commit without ever cloning it, so the
        // main checkout holds no `lib/sub` for the local road to read.
        let dir = init_repo("remote-only-super");
        fs::write(
            dir.join(".gitmodules"),
            format!(
                "[submodule \"lib/sub\"]\n\tpath = lib/sub\n\turl = {}\n",
                source.to_str().unwrap()
            ),
        )
        .unwrap();
        let entry = format!("160000,{sha},lib/sub");
        git_in(&dir, &["update-index", "--add", "--cacheinfo", &entry]);
        git_in(&dir, &["add", ".gitmodules"]);
        git_in(
            &dir,
            &["commit", "-qm", "record a submodule mush has never cloned"],
        );

        // The control: git's own road clones from the source and checks the
        // recorded commit out, so the source can serve it.
        let control = worktree_path(&dir, 7);
        git_in(
            &dir,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                &branch_name(7),
                control.to_str().unwrap(),
                "HEAD",
            ],
        );
        let old = {
            let _protocol = crate::GIT_ALLOW_PROTOCOL_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let _allow_file = crate::ProtocolInProcess::allow_file();
            run(&control, &["submodule", "update", "--init", "--recursive"])
        };
        assert!(
            old.is_ok(),
            "the configured source can serve the recorded commit: {old:?}"
        );
        assert_eq!(
            resolve(&control.join("lib/sub"), "HEAD").as_deref(),
            Some(sha.as_str()),
            "and git's own road lands it"
        );

        let trace = dir.join("git-trace");
        let (path, _branch, unplaced) = {
            let _trace_lock = crate::GIT_TRACE_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let _trace = crate::TraceInProcess::to(&trace);
            worktree_add(&dir, 6, Some("HEAD"))
        }
        .unwrap();

        assert_eq!(
            unplaced,
            vec!["lib/sub".to_string()],
            "the caller is told which recorded submodule the local disk could not serve"
        );
        assert!(
            !path.join("lib/sub/.git").exists(),
            "nothing was cloned into the worktree's checkout"
        );
        assert!(
            changes(&path).unwrap().is_empty(),
            "the worktree is born clean — an absent submodule is honest"
        );
        assert_eq!(status(&path).unwrap().dirty, 0, "and `status` agrees");

        let seen = fs::read_to_string(&trace).unwrap_or_default();
        assert!(
            !seen.contains(source.to_str().unwrap()),
            "mush went to the submodule's source:\n{seen}"
        );

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&source);
    }

    /// A submodule inside a submodule is a submodule like any other, and the
    /// outer clone does not bring the inner one in: git's own road reaches the
    /// inner layer only through the URLs, one clone at a time — measured below,
    /// with the outer's recorded commit pushed and the inner's not, git places
    /// the outer and then fails on the inner (`upload-pack: not our ref`),
    /// leaving the inner at the source's default branch and the superproject
    /// dirty (` M lib/sub`) even though the outer landed. The local road reads
    /// each landed submodule's own `.gitmodules` and asks local disk again,
    /// which is a layer no `git submodule` road with a local `--reference`
    /// reaches either (measured: the reference is one path and the inner's
    /// objects are not under it).
    #[test]
    fn a_submodule_inside_a_submodule_lands_too() {
        let inner = init_repo("nested-local-inner");
        let outer_remote = bare_repo("nested-local-outer-remote");
        let outer_stage = init_repo("nested-local-outer-stage");
        git_in(
            &outer_stage,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                inner.to_str().unwrap(),
                "inner",
            ],
        );
        git_in(&outer_stage, &["commit", "-qm", "add the inner submodule"]);
        git_in(
            &outer_stage,
            &["push", "-q", outer_remote.to_str().unwrap(), "master"],
        );

        let dir = init_repo("nested-local-super");
        git_in(
            &dir,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                outer_remote.to_str().unwrap(),
                "lib/sub",
            ],
        );
        git_in(&dir, &["commit", "-qm", "add the submodule"]);
        // The outer's own clone of the inner, so the local disk holds every
        // layer — a human's road, run by the fixture.
        {
            let _protocol = crate::GIT_ALLOW_PROTOCOL_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let _allow_file = crate::ProtocolInProcess::allow_file();
            run(&dir, &["submodule", "update", "--init", "--recursive"]).unwrap();
        }

        // An unpushed commit at each layer: the inner's first, then the outer
        // recording it, then the superproject recording the outer. The outer's
        // recorded commit is pushed, so git's own road *does* reach the outer —
        // it is the inner it cannot reach.
        let inner_checkout = dir.join("lib/sub/inner");
        git_in(&inner_checkout, &["checkout", "-q", "--detach"]);
        fs::write(inner_checkout.join("u.txt"), "the inner's own work\n").unwrap();
        git_in(&inner_checkout, &["add", "-A"]);
        git_in(&inner_checkout, &["commit", "-qm", "the inner's own work"]);
        let inner_sha = resolve(&inner_checkout, "HEAD").unwrap();

        let outer_checkout = dir.join("lib/sub");
        git_in(&outer_checkout, &["add", "inner"]);
        git_in(
            &outer_checkout,
            &["commit", "-qm", "record the inner's unpushed sha"],
        );
        let outer_sha = resolve(&outer_checkout, "HEAD").unwrap();
        git_in(&outer_checkout, &["push", "-q", "origin", "master"]);

        git_in(&dir, &["add", "lib/sub"]);
        git_in(&dir, &["commit", "-qm", "record the outer's sha"]);
        assert_eq!(
            gitlink(&dir, "lib/sub"),
            outer_sha,
            "the base tree records the outer at the layer's commit"
        );

        // Git's own road, as a control: the outer lands, the inner does not —
        // the recursively-walking road cannot reach a layer whose commit was
        // never pushed.
        let control = worktree_path(&dir, 7);
        git_in(
            &dir,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                &branch_name(7),
                control.to_str().unwrap(),
                "HEAD",
            ],
        );
        let old = {
            let _protocol = crate::GIT_ALLOW_PROTOCOL_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let _allow_file = crate::ProtocolInProcess::allow_file();
            run(&control, &["submodule", "update", "--init", "--recursive"])
        };
        assert!(
            old.is_err(),
            "the inner's commit is not on its URL: {old:?}"
        );
        assert_eq!(
            resolve(&control.join("lib/sub"), "HEAD").as_deref(),
            Some(outer_sha.as_str()),
            "git's road does reach the outer"
        );
        assert_ne!(
            resolve(&control.join("lib/sub/inner"), "HEAD").as_deref(),
            Some(inner_sha.as_str()),
            "... but never the inner: it sits at the source's default branch"
        );
        assert_eq!(
            status(&control).unwrap().dirty,
            1,
            "and the superproject ends dirty (` M lib/sub`)"
        );

        let (path, _branch, unplaced) = worktree_add(&dir, 6, Some("HEAD")).unwrap();
        assert!(
            unplaced.is_empty(),
            "the local disk held every layer, so nothing was left empty: {unplaced:?}"
        );
        assert_eq!(
            resolve(&path.join("lib/sub"), "HEAD").as_deref(),
            Some(outer_sha.as_str()),
            "the outer sits at the commit the tree records"
        );
        assert_eq!(
            resolve(&path.join("lib/sub/inner"), "HEAD").as_deref(),
            Some(inner_sha.as_str()),
            "and the inner's unpushed commit comes off local disk too"
        );
        assert_eq!(
            fs::read_to_string(path.join("lib/sub/inner/u.txt")).unwrap(),
            "the inner's own work\n",
            "with the inner worktree's contents"
        );
        assert!(
            changes(&path).unwrap().is_empty(),
            "the superproject is clean with both layers in place"
        );
        assert_eq!(status(&path).unwrap().dirty, 0, "and `status` agrees");

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&inner);
        let _ = fs::remove_dir_all(&outer_remote);
        let _ = fs::remove_dir_all(&outer_stage);
    }

    /// A submodule the base tree records and its source cannot serve at that
    /// commit used to leave the new worktree **born dirty**: the population's
    /// clone succeeded at the source's default-branch `HEAD`, the checkout of
    /// the recorded commit failed (`fatal: remote error: upload-pack: not our
    /// ref …`), and the swallowed failure left `+<sha> lib/sub (heads/master)`
    /// in `submodule status`, ` M lib/sub` in git's status and one line in the
    /// shortstat — which the run's end then committed as the run's whole work,
    /// so the row's delta read `+1−1` on every agent of that workspace. A
    /// submodule that cannot be at its recorded commit is *worse than an absent
    /// one*: an absent submodule is honest (this worktree does not have it).
    /// So it is emptied again, and the worktree is born clean.
    #[test]
    fn a_submodule_that_cannot_be_placed_is_left_empty_and_the_worktree_is_clean() {
        // The source the base tree points at, with a history of its own.
        let source = init_repo("submodule-unplaceable-source");
        // ... and the commit the superproject records for the submodule, made
        // in *another* repository: the clone can serve the source's own `HEAD`
        // but not this commit, which is the measured shape of "the recorded
        // gitlink commit is not fetchable from the submodule's source".
        let recorded = init_repo("submodule-unplaceable-recorded");
        fs::write(recorded.join("elsewhere.txt"), "a different history\n").unwrap();
        run(&recorded, &["add", "-A"]).unwrap();
        run(&recorded, &["commit", "-qm", "a different history"]).unwrap();
        let sha = resolve(&recorded, "HEAD").unwrap();

        // The superproject records that commit for `lib/sub` without ever
        // cloning it: `submodule add` would leave its own clone behind, and the
        // population is the thing under test.
        let dir = init_repo("submodule-unplaceable");
        fs::write(
            dir.join(".gitmodules"),
            format!(
                "[submodule \"lib/sub\"]\n\tpath = lib/sub\n\turl = {}\n",
                source.to_str().unwrap()
            ),
        )
        .unwrap();
        let entry = format!("160000,{sha},lib/sub");
        run(&dir, &["update-index", "--add", "--cacheinfo", &entry]).unwrap();
        run(&dir, &["add", ".gitmodules"]).unwrap();
        run(&dir, &["commit", "-qm", "add the submodule"]).unwrap();

        // The measured chain, as a control, in a worktree of its own: git's own
        // road clones from the URL and cannot check the recorded commit out of
        // it, so the clone is left at the source's default-branch `HEAD`, which
        // git reports as a change. The control is the human's road, run by the
        // test; mush's road below does not go to the URL at all.
        let control = worktree_path(&dir, 7);
        git_in(
            &dir,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                &branch_name(7),
                control.to_str().unwrap(),
                "HEAD",
            ],
        );
        let old = {
            let _protocol = crate::GIT_ALLOW_PROTOCOL_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let _allow_file = crate::ProtocolInProcess::allow_file();
            run(&control, &["submodule", "update", "--init", "--recursive"])
        };
        assert!(
            old.is_err(),
            "a recorded commit the source cannot serve cannot be checked out from it: {old:?}"
        );
        assert_eq!(
            status(&control).unwrap().dirty,
            1,
            "and that road leaves behind a change git reports ( M lib/sub)"
        );

        let (path, _branch, unplaced) = worktree_add(&dir, 6, Some("HEAD")).unwrap();

        assert_eq!(
            unplaced,
            vec!["lib/sub".to_string()],
            "the caller is told which recorded submodule the checkout does not hold"
        );
        assert!(
            !path.join("lib/sub/.git").exists(),
            "the wrong-commit checkout the failed population left is gone"
        );
        // The assertion is the worktree's own reading, through the doors the
        // product reads it with — not a hand-rolled diff.
        assert!(
            changes(&path).unwrap().is_empty(),
            "the worktree is born clean"
        );
        assert_eq!(status(&path).unwrap().dirty, 0, "and `status` agrees");
        assert!(
            matches!(
                commit_all(&path, "mush #6: write the report").unwrap(),
                Commit::Nothing
            ),
            "there is no dirt for the run's end to commit as the agent's work"
        );
        assert_eq!(
            subject_of(&path, "HEAD").as_deref(),
            Some("add the submodule"),
            "and no commit was made"
        );
        assert_eq!(
            fs::read_to_string(path.join("a.txt")).unwrap(),
            "one\n",
            "the rest of the checkout is the base tree's"
        );

        // The agent's own work is all the branch adds: the `+1−1` the failed
        // population used to contribute is not there.
        fs::write(path.join("work.txt"), "the work\n").unwrap();
        assert!(
            matches!(
                commit_all(&path, "mush #6: the work").unwrap(),
                Commit::Made(_)
            ),
            "the agent's own work still commits"
        );
        let stat = branch_stat(&dir, "HEAD", "mush/6").unwrap();
        assert_eq!(
            (stat.files, stat.added, stat.removed),
            (1, 1, 0),
            "the branch adds the agent's file and nothing else"
        );

        // And the road mush left open is still open: when the source comes to
        // hold the commit the tree records, the update the child's prompt names
        // — `git submodule update --init` — populates the submodule at that
        // commit, and the worktree stays clean with it in place.
        //
        // The variable is the process's: hold it for as long as the probe is
        // installed (see [`crate::GIT_ALLOW_PROTOCOL_LOCK`]).
        fs::remove_dir_all(&source).unwrap();
        fs::rename(&recorded, &source).unwrap();
        let updated = {
            let _protocol = crate::GIT_ALLOW_PROTOCOL_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let _allow_file = crate::ProtocolInProcess::allow_file();
            run(&path, &["submodule", "update", "--init"])
        };
        assert!(
            updated.is_ok(),
            "a source that does hold the recorded commit places it: {updated:?}"
        );
        assert_eq!(
            fs::read_to_string(path.join("lib/sub/elsewhere.txt")).unwrap(),
            "a different history\n",
            "the submodule is now populated, at the commit the tree records"
        );
        assert!(
            changes(&path).unwrap().is_empty(),
            "and the worktree is clean with it in place"
        );
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&source);
        let _ = fs::remove_dir_all(&recorded);
    }

    /// A checkout [`ensure_worktree`] makes is born as clean as a spawn's: the
    /// same population, and the same honesty about a submodule that cannot sit
    /// at its recorded commit. A row that lives on refs and materializes on its
    /// first message gets the tree a spawn would have got, not a half-built one
    /// whose ` M lib/sub` the run's own end would commit as the agent's work and
    /// the row's `+1−1` would report for ever.
    #[test]
    fn a_lazily_materialized_checkout_is_as_clean_as_a_spawns() {
        // The source the branch's tree points at, with a history of its own.
        let source = init_repo("ensure-submodule-source");
        // ... and the commit the superproject records for the submodule, made
        // in *another* repository: the clone can serve the source's `HEAD` but
        // not this commit, which is the measured shape of "the recorded gitlink
        // commit is not fetchable from the submodule's source".
        let recorded = init_repo("ensure-submodule-recorded");
        fs::write(recorded.join("elsewhere.txt"), "a different history\n").unwrap();
        run(&recorded, &["add", "-A"]).unwrap();
        run(&recorded, &["commit", "-qm", "a different history"]).unwrap();
        let sha = resolve(&recorded, "HEAD").unwrap();

        let dir = init_repo("ensure-submodule");
        fs::write(
            dir.join(".gitmodules"),
            format!(
                "[submodule \"lib/sub\"]\n\tpath = lib/sub\n\turl = {}\n",
                source.to_str().unwrap()
            ),
        )
        .unwrap();
        let entry = format!("160000,{sha},lib/sub");
        run(&dir, &["update-index", "--add", "--cacheinfo", &entry]).unwrap();
        run(&dir, &["add", ".gitmodules"]).unwrap();
        run(&dir, &["commit", "-qm", "add the submodule"]).unwrap();
        // The branch a row lives on, with no checkout: what a restore leaves.
        run(&dir, &["branch", &branch_name(6)]).unwrap();
        assert!(
            !worktree_path(&dir, 6).exists(),
            "the row's checkout is not there yet"
        );

        // The local road needs no protocol permission (the clone is mush's own
        // command against a path, not a submodule clone over a URL), and the
        // recorded commit is not on local disk here: the checkout is born
        // empty, clean, and named below.
        let (path, unplaced) = ensure_worktree(&dir, 6, &branch_name(6)).unwrap();

        assert_eq!(path, worktree_path(&dir, 6));
        assert_eq!(
            unplaced,
            vec!["lib/sub".to_string()],
            "the run is told which recorded submodule its checkout does not hold"
        );
        assert_eq!(
            status(&path).unwrap().dirty,
            0,
            "and the checkout is born clean — the run's end has no dirt to commit"
        );
        assert!(
            changes(&path).unwrap().is_empty(),
            "git disagrees with nothing in it"
        );
        assert!(
            matches!(
                commit_all(&path, "mush #6: write the report").unwrap(),
                Commit::Nothing
            ),
            "so the run's own end makes no commit out of the missing submodule"
        );
        assert_eq!(
            fs::read_to_string(path.join("a.txt")).unwrap(),
            "one\n",
            "and the rest of the checkout is the tree the branch records"
        );
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&source);
        let _ = fs::remove_dir_all(&recorded);
    }

    /// A submodule *inside* a submodule is recorded by its parent submodule's
    /// own tree: `git submodule status` reads the top-level one as correct (a
    /// space) while the recursive listing reads `+` for the inner one, and the
    /// checkout is nevertheless a change git reports at the top — ` M lib/sub`
    /// (measured). The verify walks the recursion the population walks, and the
    /// undo has to run in the checkout that records the gitlink: `git -C
    /// <worktree> submodule deinit -f lib/sub/inner` answers `pathspec … did not
    /// match any file(s) known to git` (measured), so `lib/sub` is where it
    /// runs.
    #[test]
    fn a_nested_submodule_that_cannot_be_placed_is_left_empty_too() {
        // The inner source the outer one points at ...
        let inner = init_repo("nested-inner-source");
        // ... the commit the outer tree records for `inner`, made in another
        // repository so the inner source cannot serve it ...
        let recorded = init_repo("nested-recorded");
        fs::write(recorded.join("elsewhere.txt"), "a different history\n").unwrap();
        run(&recorded, &["add", "-A"]).unwrap();
        run(&recorded, &["commit", "-qm", "a different history"]).unwrap();
        let inner_sha = resolve(&recorded, "HEAD").unwrap();

        // ... the outer source, whose own tree records it at `inner` ...
        let outer = init_repo("nested-outer-source");
        fs::write(
            outer.join(".gitmodules"),
            format!(
                "[submodule \"inner\"]\n\tpath = inner\n\turl = {}\n",
                inner.to_str().unwrap()
            ),
        )
        .unwrap();
        let entry = format!("160000,{inner_sha},inner");
        run(&outer, &["update-index", "--add", "--cacheinfo", &entry]).unwrap();
        run(&outer, &["add", ".gitmodules"]).unwrap();
        run(&outer, &["commit", "-qm", "add inner"]).unwrap();
        let outer_sha = resolve(&outer, "HEAD").unwrap();

        // ... and the superproject, which records the outer one at `lib/sub`
        // *and holds a clone of it*: the outer is on local disk, so the road
        // under test has a layer to place and the inner layer is what local
        // disk cannot serve.
        let dir = init_repo("nested-submodule");
        git_in(
            &dir,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                outer.to_str().unwrap(),
                "lib/sub",
            ],
        );
        git_in(&dir, &["commit", "-qm", "add the submodule"]);
        assert_eq!(
            gitlink(&dir, "lib/sub"),
            outer_sha,
            "the base tree records the outer at the commit its source holds"
        );

        let (path, _branch, unplaced) = worktree_add(&dir, 6, Some("HEAD")).unwrap();

        assert_eq!(
            unplaced,
            vec!["lib/sub/inner".to_string()],
            "only the submodule that could not be placed is named"
        );
        assert_eq!(
            fs::read_to_string(path.join("lib/sub/a.txt")).unwrap(),
            "one\n",
            "the outer submodule is kept at the commit the tree records"
        );
        assert!(
            !path.join("lib/sub/inner/.git").exists(),
            "and the inner one is emptied again"
        );
        assert!(
            changes(&path).unwrap().is_empty(),
            "the superproject ends clean — the nested dirt is not a change it reports"
        );
        assert_eq!(status(&path).unwrap().dirty, 0, "and `status` agrees");

        // The undo road, at the layer where it has to run: a nested submodule
        // sitting at the wrong commit — the state git's own road leaves when a
        // layer's commit is not on its URL — is emptied from the checkout that
        // records it, and the worktree ends clean.
        let wrong = path.join("lib/sub/inner");
        git_in(
            &path,
            &["clone", inner.to_str().unwrap(), wrong.to_str().unwrap()],
        );
        git_in(
            &path.join("lib/sub"),
            &["submodule", "absorbgitdirs", "inner"],
        );
        assert_ne!(
            resolve(&wrong, "HEAD").as_deref(),
            Some(inner_sha.as_str()),
            "the hand-placed inner sits at the source's default branch, not the recorded commit"
        );
        assert_eq!(
            super::populate_submodules(&path),
            vec!["lib/sub/inner".to_string()],
            "the verify names the nested path it had to undo"
        );
        assert!(
            !wrong.join(".git").exists(),
            "and the undo ran in `lib/sub`, the checkout that records the gitlink"
        );
        assert!(
            changes(&path).unwrap().is_empty(),
            "the worktree is clean again"
        );
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&outer);
        let _ = fs::remove_dir_all(&inner);
        let _ = fs::remove_dir_all(&recorded);
    }

    /// A repository with no submodules — the ordinary spawn — is untouched by
    /// the honesty rule: no `.gitmodules`, so no process is spent on the
    /// question, nothing is named as unplaced, and the checkout is exactly the
    /// base tree's.
    #[test]
    fn a_repo_without_submodules_is_untouched() {
        let dir = init_repo("no-submodules");
        let (path, _branch, unplaced) = worktree_add(&dir, 6, Some("HEAD")).unwrap();
        assert!(unplaced.is_empty(), "there is no submodule to leave empty");
        assert!(changes(&path).unwrap().is_empty(), "and it is born clean");
        assert_eq!(
            fs::read_to_string(path.join("a.txt")).unwrap(),
            "one\n",
            "the base tree is what the checkout holds"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A put-away commit carries its own identity and its own answer to
    /// signing: a machine whose git signs every commit by default — and has no
    /// key to sign with, which is what a missing signer is — must not be able
    /// to stop a run's work from landing (finding F2).
    #[test]
    fn a_signing_config_does_not_stop_the_commit() {
        let dir = init_repo("gpgsign");
        run(&dir, &["config", "commit.gpgsign", "true"]).unwrap();
        // The signer is not there, the shape a machine with no key has.
        run(&dir, &["config", "gpg.program", "/nonexistent/mush-no-gpg"]).unwrap();
        let (path, _branch, _unplaced) = worktree_add(&dir, 8, Some("HEAD")).unwrap();
        fs::write(path.join("work.txt"), "the work\n").unwrap();

        let made = commit_all(&path, "mush #8: port the parser").unwrap();
        assert!(
            matches!(made, Commit::Made(_)),
            "the work is committed, not left behind by a signing config: {made:?}"
        );
        assert_eq!(
            subject_of(&path, "HEAD").as_deref(),
            Some("mush #8: port the parser")
        );
        assert!(
            changes(&path).unwrap().is_empty(),
            "and the worktree is clean afterwards"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A hook is git's own way for a child to say what environment git handed
    /// it, and it is the evidence that the git children are started through
    /// [`crate::secrets::scrub`] too (finding C1). The hook's `printenv` is
    /// written to a file and the hook then exits on `true`, so the commit
    /// succeeds whatever the probe found — the file is the assertion, not the
    /// exit status. `core.hooksPath` is pointed at a directory the test owns,
    /// because a machine-wide hooks path would otherwise decide what runs.
    #[cfg(unix)]
    #[test]
    fn a_git_child_never_sees_mushs_key() {
        use std::os::unix::fs::PermissionsExt;

        let dir = init_repo("hook-env");
        let hooks = dir.join("test-hooks");
        fs::create_dir_all(&hooks).unwrap();
        run(&dir, &["config", "core.hooksPath", hooks.to_str().unwrap()]).unwrap();
        let seen = dir.join("seen");
        let hook = hooks.join("pre-commit");
        fs::write(
            &hook,
            format!(
                "#!/bin/sh\nprintenv MUSH_API_KEY > {}\ntrue\n",
                seen.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();

        // The variable is the process's: hold it for as long as the probe key
        // is set (see [`crate::MUSH_API_KEY_LOCK`]), and let `KeyInProcess`
        // put back what was there when the probe ends. The hand-written
        // restore this replaces was skipped by a panic on either road below,
        // leaving the probe in every later test's environment.
        {
            let _key_lock = crate::MUSH_API_KEY_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let _key = crate::KeyInProcess::set("sk-probe-inheritance-0123456789");
            fs::write(dir.join("b.txt"), "two\n").unwrap();
            run(&dir, &["add", "-A"]).unwrap();
            run(&dir, &["commit", "-qm", "with a hook"]).unwrap();
        }

        let read = fs::read_to_string(&seen).unwrap();
        assert_eq!(
            read, "",
            "the git child handed mush's credential to its hook: {read:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    fn init_repo(name: &str) -> Scratch {
        let dir = Scratch::new(&format!("git-{name}"));
        let run = |args: &[&str]| {
            Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .output()
                .unwrap();
        };
        run(&["-c", "init.defaultBranch=master", "init", "-q"]);
        run(&["config", "user.email", "mush@test"]);
        run(&["config", "user.name", "mush"]);
        fs::write(dir.join("a.txt"), "one\n").unwrap();
        run(&["add", "-A"]);
        run(&["commit", "-qm", "init"]);
        dir
    }

    /// A bare repository with no commit, for a fixture that needs a remote a
    /// push can update: a non-bare repository refuses to update the branch it
    /// has checked out, and git's own road has to be able to serve the commit
    /// the test pushes.
    fn bare_repo(name: &str) -> Scratch {
        let dir = Scratch::new(&format!("git-{name}"));
        run(&dir, &["init", "-q", "--bare"]).unwrap();
        dir
    }

    /// The list has to answer `git` questions about a real repository, not just
    /// its own parser: that is the whole point of the module.
    #[test]
    fn a_real_repository_answers() {
        let dir = init_repo("status");
        let clean = status(&dir).unwrap();
        assert_eq!(clean.branch, "master");
        assert_eq!(clean.dirty, 0);
        assert!(clean.stat.is_empty());

        fs::write(dir.join("a.txt"), "one\ntwo\n").unwrap();
        fs::write(dir.join("new.txt"), "untracked\n").unwrap();
        let dirty = status(&dir).unwrap();
        assert_eq!(dirty.dirty, 2, "one modified, one untracked");
        assert_eq!(dirty.stat.added, 1, "untracked files have no line stat");
        assert_eq!(dirty.stat.files, 1);

        // A branch's own work, measured from the point it forked.
        Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(["checkout", "-qb", "mush/1"])
            .output()
            .unwrap();
        fs::write(dir.join("b.txt"), "x\ny\n").unwrap();
        Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(["add", "b.txt"]) // only the branch's own work
            .output()
            .unwrap();
        Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(["commit", "-qm", "work"])
            .output()
            .unwrap();
        let stat = branch_stat(&dir, "master", "mush/1").unwrap();
        assert_eq!(stat.files, 1);
        assert_eq!(stat.added, 2);
        assert_eq!(stat.removed, 0);
        let _ = fs::remove_dir_all(&dir);
    }

    /// The first line of `git status --porcelain` for a checkout whose staged
    /// column is blank is ` M a.txt`: its leading space *is* the index column,
    /// the one whitespace in a *line* answer that is not padding. A `trim()` on
    /// the shared line reader ate it and every positional read on that line
    /// shifted one byte left — the code read `M ` (the worktree column, not
    /// ` M`) and the path read `.txt`, one character short of a file that
    /// exists (a ` M lib/sub` line was read as `ib/sub`). A path is not a token;
    /// its first character is not a status column. The status read below no
    /// longer goes through that reader — it takes the machine format, whose
    /// fields never meet a trim — but the rule still binds every other line
    /// answer ([`submodule_line`] reads `git submodule status`'s leading space
    /// as data), so the fixture and its front-intact assertion stay.
    #[test]
    fn the_first_porcelain_line_keeps_its_leading_space() {
        let dir = init_repo("porcelain-first-space");
        fs::write(dir.join(".gitignore"), "*.log\n").unwrap();
        fs::write(dir.join("b.txt"), "b\n").unwrap();
        git_in(&dir, &["add", "-A"]);
        git_in(
            &dir,
            &["commit", "-qm", "a second tracked file and an ignore rule"],
        );
        fs::write(dir.join("a.txt"), "one\ntwo\n").unwrap();
        fs::write(dir.join("b.txt"), "b\ntwo\n").unwrap();
        fs::write(dir.join("u.txt"), "new\n").unwrap();
        fs::write(dir.join("run.log"), "log\n").unwrap();

        // The fixture has to be the trap: the *first* line is the worktree-side
        // edit, and its first byte is a space.
        let porcelain = git(&dir, &["status", "--porcelain", "--ignored=matching"]).unwrap();
        assert!(
            porcelain.starts_with(" M a.txt"),
            "the fixture's first line leads with the index column: {porcelain:?}"
        );

        // The first line is the one the trim ate from; the others are the
        // shapes that must keep working: a second tracked edit (` M b.txt`,
        // whose path was never touched — the trim only ever ate the first
        // line), an untracked file (`?? u.txt`) and an ignored one
        // (`!! run.log`, whose code is what `ignored` is read from). Neither
        // `??` nor `!!` has a blank column to lose.
        assert_eq!(
            changes(&dir).unwrap(),
            vec![
                Change {
                    path: "a.txt".into(),
                    ignored: false
                },
                Change {
                    path: "b.txt".into(),
                    ignored: false
                },
                Change {
                    path: "u.txt".into(),
                    ignored: false
                },
                Change {
                    path: "run.log".into(),
                    ignored: true
                },
            ],
            "every path whole, and the ignored line classified by its `!!`"
        );
        // `status`'s count is fed by the same parse: the ignore rule's own file
        // is a path a commit cannot keep, so it is not one of the three.
        assert_eq!(
            status(&dir).unwrap().dirty,
            3,
            "three paths a commit would take"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A rename names the file that exists, and names it once: the human format
    /// spells it `R  old -> new`, while the machine format this read takes puts
    /// the new name in the entry's own field and the old name in the next
    /// NUL-separated one.
    #[test]
    fn a_rename_is_named_by_the_path_that_exists() {
        let dir = init_repo("porcelain-rename");
        git_in(&dir, &["mv", "a.txt", "renamed.txt"]);
        assert_eq!(
            changes(&dir).unwrap(),
            vec![Change {
                path: "renamed.txt".into(),
                ignored: false
            }],
            "R  a.txt -> renamed.txt names the file that is there"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A rename's new name is a filename and may itself contain ` -> `:
    /// `R  old -> a -> b.txt` right-split to `b.txt"` — a name no file has.
    /// The machine format carries the two names as separate NUL-terminated
    /// fields, so there is no separator left to mistake for syntax, and the old
    /// name is consumed with its entry instead of leaking as a second change.
    #[test]
    fn a_rename_to_a_name_holding_the_arrow_separator_is_that_name() {
        let dir = init_repo("porcelain-rename-arrow");
        git_in(&dir, &["mv", "a.txt", "a -> b.txt"]);
        // The fixture has to be the trap: git's human format quotes the new
        // name, and the last ` -> ` on the line is inside the quotes.
        let human = git(&dir, &["status", "--porcelain", "--ignored=matching"]).unwrap();
        let (_, misread) = human.rsplit_once(" -> ").expect("a rename line");
        assert_eq!(misread, "b.txt\"", "the human line is the trap: {human:?}");

        assert_eq!(
            changes(&dir).unwrap(),
            vec![Change {
                path: "a -> b.txt".into(),
                ignored: false
            }],
            "the path that exists is the whole new name, once — the old one is not a change of its own"
        );
        assert!(
            dir.join("a -> b.txt").exists(),
            "the change names the file on disk"
        );
        assert_eq!(
            status(&dir).unwrap().dirty,
            1,
            "one path a commit would take"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// `core.quotePath` at its default C-quotes any path with a non-ASCII byte,
    /// so `café.txt` arrived as `"caf\303\251.txt"` — the quoting, not the
    /// name, is what mush then named to the human. `-z` prints the bytes
    /// themselves.
    #[test]
    fn a_rename_to_a_non_ascii_name_is_the_name_not_gits_quoting() {
        let dir = init_repo("porcelain-rename-cafe");
        git_in(&dir, &["mv", "a.txt", "café.txt"]);
        // The fixture has to be the trap: the human line carries the octal
        // escape instead of the name.
        let human = git(&dir, &["status", "--porcelain", "--ignored=matching"]).unwrap();
        assert!(
            human.contains("\\303\\251"),
            "git quotes the name: {human:?}"
        );

        assert_eq!(
            changes(&dir).unwrap(),
            vec![Change {
                path: "café.txt".into(),
                ignored: false
            }],
            "the name on disk, not git's quoted spelling of it"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// An untracked file's name is a filename too: `a -> b.txt` and
    /// `two words.txt` are quoted in the human format and printed verbatim by
    /// `-z`, so the entry names the path on disk.
    #[test]
    fn an_untracked_name_with_spaces_or_an_arrow_is_whole() {
        let dir = init_repo("porcelain-untracked-names");
        fs::write(dir.join("a -> b.txt"), "arrow\n").unwrap();
        fs::write(dir.join("two words.txt"), "space\n").unwrap();
        let human = git(&dir, &["status", "--porcelain", "--ignored=matching"]).unwrap();
        assert!(human.contains("\"a -> b.txt\""), "{human:?}");
        assert!(human.contains("\"two words.txt\""), "{human:?}");

        assert_eq!(
            changes(&dir).unwrap(),
            vec![
                Change {
                    path: "a -> b.txt".into(),
                    ignored: false
                },
                Change {
                    path: "two words.txt".into(),
                    ignored: false
                },
            ],
            "names as they are on disk, spaces and arrows included"
        );
        assert_eq!(
            status(&dir).unwrap().dirty,
            2,
            "both are work a commit would take"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// The ignored half is read from the entry code, and the machine format
    /// keeps it: `!!` is still the mark that a path is there only because an
    /// ignore rule covers it — the classification finding F1's sweep depends on.
    #[test]
    fn an_ignored_name_still_carries_its_ignored_mark() {
        let dir = init_repo("porcelain-ignored-name");
        fs::write(dir.join(".gitignore"), "*.log\n").unwrap();
        git_in(&dir, &["add", ".gitignore"]);
        git_in(&dir, &["commit", "-qm", "ignore logs"]);
        fs::write(dir.join("run.log"), "log\n").unwrap();
        assert_eq!(
            changes(&dir).unwrap(),
            vec![Change {
                path: "run.log".into(),
                ignored: true
            }],
            "an ignored path is a change a commit cannot keep"
        );
        assert_eq!(
            status(&dir).unwrap().dirty,
            0,
            "and it is not a path a commit would take"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A filename need not be valid UTF-8, and `Change.path` is a `String`:
    /// the bytes are decoded lossily — the same road every other git answer in
    /// this file takes — and the entry is **not** dropped. `status().dirty` is
    /// this list minus the ignored half, so a dropped entry would read as a
    /// clean checkout, the answer that lets the sweep delete the only copy of
    /// such work.
    #[cfg(unix)]
    #[test]
    fn a_name_that_is_not_utf8_is_read_lossily_never_dropped() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let dir = init_repo("porcelain-untracked-non-utf8");
        let name = OsStr::from_bytes(b"caf\xe9.txt");
        fs::write(dir.join(name), "latin-1 name\n").unwrap();
        // The fixture has to be the trap: the bytes are not UTF-8, and the
        // human format spells them as an octal escape.
        let human = git(&dir, &["status", "--porcelain", "--ignored=matching"]).unwrap();
        assert!(human.contains("\\351"), "git quotes the name: {human:?}");

        assert_eq!(
            changes(&dir).unwrap(),
            vec![Change {
                path: "caf\u{fffd}.txt".into(),
                ignored: false
            }],
            "the bad byte reads as the replacement character"
        );
        assert_eq!(
            status(&dir).unwrap().dirty,
            1,
            "a name mush cannot spell is still work a commit would take"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// An untracked file leading the listing when nothing tracked changed: `??`
    /// is two code columns and no blank one, so its path never had a first
    /// character to lose.
    #[test]
    fn an_untracked_path_leads_its_own_listing_whole() {
        let dir = init_repo("porcelain-untracked");
        fs::write(dir.join("new.txt"), "nobody committed this\n").unwrap();
        let porcelain = git(&dir, &["status", "--porcelain", "--ignored=matching"]).unwrap();
        assert!(porcelain.starts_with("?? new.txt"), "{porcelain:?}");
        assert_eq!(
            changes(&dir).unwrap(),
            vec![Change {
                path: "new.txt".into(),
                ignored: false
            }]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    // ---------------------------------------------------------------- reclaim
    //
    // H10's tests: every one of them is a real repository, a real worktree and
    // real git, because the whole question is what git still names after mush
    // has been through — and the answer a caller reads decides whether a branch
    // is deleted.

    /// The commit a superproject's tree records for the gitlink at `path`.
    ///
    /// [`resolve`] cannot answer this one: git reads `HEAD:<path>^{commit}` as
    /// a *path* named `<path>^{commit}` and refuses it (measured), so a gitlink
    /// is read as the plain revision the tree entry names — which is already a
    /// commit id.
    fn gitlink(dir: &Path, path: &str) -> String {
        git(dir, &["rev-parse", &format!("HEAD:{path}")]).unwrap()
    }

    /// Run git in `dir`, failing the test if it does.
    fn git_in(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    /// A worktree for agent `id` on `mush/<id>` with one commit of its own —
    /// the state every reclaim test starts from, and the state a finished run
    /// leaves behind. Returns the fork revision, read the way `spawn_tool`
    /// reads it: the new checkout's `HEAD`, before the run commits anything.
    fn isolated_worktree(dir: &Path, id: u64) -> String {
        worktree_add(dir, id, Some("HEAD")).unwrap();
        let path = worktree_path(dir, id);
        let fork = resolve(&path, "HEAD").expect("a fresh checkout has a HEAD");
        // The content is the id's: a worktree forked from a base that already
        // merged an earlier test's `work.txt` would otherwise be clean, and
        // `commit_all` would answer `Commit::Nothing` — which is the
        // *other* test's case.
        fs::write(path.join("work.txt"), format!("work {id}\n")).unwrap();
        assert!(
            matches!(
                commit_all(&path, &format!("mush #{id}: work")).unwrap(),
                Commit::Made(_)
            ),
            "the run's work must really be committed"
        );
        fork
    }

    /// Land `branch` in the main checkout, the way a human does it by hand.
    fn merge_into_head(dir: &Path, branch: &str) {
        git_in(dir, &["merge", "--no-edit", branch]);
    }

    /// Land `branch` in the main checkout the way this repository's own
    /// landings happen: the commits are copied over, not merged, so the base
    /// holds different commits with the same changes.
    fn cherry_pick_into_head(dir: &Path, revision: &str) {
        git_in(dir, &["cherry-pick", revision]);
    }

    /// A merged branch's checkout and branch both go, and `Removed` says so
    /// instead of leaving the caller to guess. This is the reclamation the
    /// specimen asked for: `mush/<id>` merged into HEAD, still named by git,
    /// still fatal to the next `worktree add -b mush/<id>` (finding H10).
    #[test]
    fn a_merged_worktree_and_branch_are_removed() {
        let dir = init_repo("reclaim-merged");
        let fork = isolated_worktree(&dir, 1);
        merge_into_head(&dir, "mush/1");
        let landed = resolve(&dir, "HEAD").unwrap();

        assert_eq!(
            reclaim(&dir, 1, "HEAD", Some(&fork)),
            Reclaimed::Removed {
                branch_kept: None,
                landing: Landing::Merged,
                dropped: Vec::new(),
            }
        );

        assert!(!worktree_path(&dir, 1).exists(), "the checkout is gone");
        assert_eq!(resolve(&dir, "mush/1"), None, "and so is the branch");
        assert_eq!(
            git(&dir, &["cat-file", "-t", &landed]).as_deref(),
            Some("commit"),
            "the work is in HEAD, where the merge put it"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A run that committed nothing leaves a branch standing on its base: there
    /// is no work to keep, so the checkout and the branch go the way a merged
    /// one does. Without this, every isolated run that changed nothing leaves a
    /// worktree behind for good. The landing it reports is `NothingCommitted`,
    /// because the fork revision says so — the branch never became more than
    /// the commit the worktree was created at.
    #[test]
    fn a_clean_run_that_committed_nothing_is_reclaimed() {
        let dir = init_repo("reclaim-clean");
        worktree_add(&dir, 4, Some("HEAD")).unwrap();
        let fork = resolve(&worktree_path(&dir, 4), "HEAD").unwrap();
        // Nothing written and nothing committed: `mush/4` *is* its fork
        // revision, which is one half of the pair a `merged` word used to
        // cover.

        assert_eq!(
            reclaim(&dir, 4, "HEAD", Some(&fork)),
            Reclaimed::Removed {
                branch_kept: None,
                landing: Landing::NothingCommitted,
                dropped: Vec::new(),
            }
        );
        assert!(!worktree_path(&dir, 4).exists());
        assert_eq!(resolve(&dir, "mush/4"), None);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A base *name* that moved on after the spawn: the branch never committed,
    /// so it is an ancestor of the new base tip for free — the same git shape a
    /// hand merge leaves — and only the fork revision tells the two apart. The
    /// row's answer is "nothing committed", never "merged".
    #[test]
    fn a_base_that_moved_on_after_the_spawn_still_reads_nothing_committed() {
        let dir = init_repo("reclaim-base-moved");
        worktree_add(&dir, 4, Some("HEAD")).unwrap();
        let fork = resolve(&worktree_path(&dir, 4), "HEAD").unwrap();
        // The base moves on the way HEAD does under a session: a commit of the
        // human's own, nothing the run ever did.
        fs::write(dir.join("later.txt"), "the human's own work\n").unwrap();
        run(&dir, &["add", "-A"]).unwrap();
        run(&dir, &["commit", "-qm", "the human's own work"]).unwrap();
        assert_ne!(resolve(&dir, "HEAD").unwrap(), fork, "the base moved on");

        assert_eq!(
            reclaimable(&dir, 4, "HEAD", Some(&fork)),
            Reclaimable::Landable(Landing::NothingCommitted, Vec::new()),
            "the branch is its fork revision; nobody merged anything"
        );
        // Without the fork revision the repository is the other shape, and mush
        // keeps the answer it has always given rather than guessing (see
        // `reclaimable`).
        assert_eq!(
            reclaimable(&dir, 4, "HEAD", None),
            Reclaimable::Landable(Landing::Merged, Vec::new()),
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A landing that copies the work instead of merging it — a cherry-pick, a
    /// rebase — leaves the base holding a *different* commit with the same
    /// change. The reclamation has to read that as landed, or every child taken
    /// by a repository that lands this way keeps its worktree for good: the
    /// branch answers `rev-list base..branch` with its own copy forever.
    #[test]
    fn a_cherry_picked_branch_is_landed_and_reaped() {
        let dir = init_repo("reclaim-cherry-pick");
        let fork = isolated_worktree(&dir, 1);
        let tip = resolve(&dir, "mush/1").unwrap();
        cherry_pick_into_head(&dir, "mush/1");
        let landed = resolve(&dir, "HEAD").unwrap();
        assert_ne!(landed, tip, "the base's copy is a different commit");
        assert_eq!(
            ahead_of(&dir, "mush/1", &landed),
            Some(1),
            "the ancestry question still counts the branch's own copy"
        );
        assert_eq!(
            unlanded(&dir, "mush/1", &landed),
            Some(0),
            "and the patch-equivalent question does not"
        );

        assert_eq!(
            reclaimable(&dir, 1, "HEAD", Some(&fork)),
            Reclaimable::Landable(Landing::Merged, Vec::new())
        );
        assert_eq!(
            reclaim(&dir, 1, "HEAD", Some(&fork)),
            Reclaimed::Removed {
                branch_kept: None,
                landing: Landing::Merged,
                dropped: Vec::new(),
            }
        );
        assert!(!worktree_path(&dir, 1).exists(), "the checkout is gone");
        assert_eq!(resolve(&dir, "mush/1"), None, "and so is the branch");
        assert_eq!(
            git(&dir, &["cat-file", "-t", &landed]).as_deref(),
            Some("commit"),
            "the base's copy is where the work went"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A landed branch whose checkout holds an edit to a *tracked* file is kept,
    /// cherry-pick or merge: the branch question and the checkout question are
    /// separate, and the second one's answer is "a commit would take this".
    #[test]
    fn a_cherry_picked_branch_with_a_tracked_edit_is_kept_and_named() {
        let dir = init_repo("reclaim-cherry-dirty");
        let fork = isolated_worktree(&dir, 1);
        cherry_pick_into_head(&dir, "mush/1");
        fs::write(worktree_path(&dir, 1).join("work.txt"), "edited again\n").unwrap();

        match reclaim(&dir, 1, "HEAD", Some(&fork)) {
            Reclaimed::Kept(why) => {
                assert!(why.contains(".mush/wt/1"), "it names the checkout: {why}");
                assert!(why.contains("uncommitted path"), "and the reason: {why}");
            }
            other => panic!("a tracked edit must be kept, got {other:?}"),
        }
        assert!(
            worktree_path(&dir, 1).join("work.txt").exists(),
            "the edit is still there"
        );
        assert!(resolve(&dir, "mush/1").is_some(), "and so is the branch");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Only the branch's **own** commits count, and every one of them has to be
    /// in the base: a branch whose first commit landed but whose second did not
    /// is unlanded, and the refusal counts exactly the one that is missing.
    #[test]
    fn a_branch_with_one_unlanded_commit_among_landed_ones_is_kept() {
        let dir = init_repo("reclaim-cherry-partial");
        let fork = isolated_worktree(&dir, 1);
        let first = resolve(&dir, "mush/1").unwrap();
        let child = worktree_path(&dir, 1);
        fs::write(child.join("second.txt"), "second\n").unwrap();
        git_in(&child, &["add", "second.txt"]);
        git_in(&child, &["commit", "-qm", "mush #1: second"]);
        // Only the first commit is copied onto the base.
        cherry_pick_into_head(&dir, &first);

        match reclaimable(&dir, 1, "HEAD", Some(&fork)) {
            Reclaimable::Kept(why) => assert!(
                why.contains("1 commit whose change is not in HEAD"),
                "the sentence counts the commit that is missing: {why}"
            ),
            other => panic!("a branch with unlanded work must be kept, got {other:?}"),
        }
        assert!(child.join("second.txt").exists(), "the work is still there");
        assert!(resolve(&dir, "mush/1").is_some(), "and the branch stays");
        let _ = fs::remove_dir_all(&dir);
    }

    /// The widening stops where git's own notion does: a *squash* of several
    /// commits into one leaves nothing patch-equivalent to any single commit,
    /// so the branch still reads unlanded and is kept. The conservative side is
    /// the only safe one — "the base has a commit that looks like all of this"
    /// is a guess mush does not make.
    #[test]
    fn a_squashed_copy_does_not_land_a_branch() {
        let dir = init_repo("reclaim-squash");
        let fork = isolated_worktree(&dir, 1);
        let child = worktree_path(&dir, 1);
        fs::write(child.join("second.txt"), "second\n").unwrap();
        git_in(&child, &["add", "second.txt"]);
        git_in(&child, &["commit", "-qm", "mush #1: second"]);

        git_in(&dir, &["merge", "--squash", "mush/1"]);
        git_in(
            &dir,
            &["commit", "-qm", "mush #1: the whole task, squashed"],
        );

        match reclaimable(&dir, 1, "HEAD", Some(&fork)) {
            Reclaimable::Kept(why) => assert!(
                why.contains("2 commits whose changes are not in HEAD"),
                "{why}"
            ),
            other => panic!("a squashed copy is not a landing, got {other:?}"),
        }
        assert!(worktree_path(&dir, 1).exists());
        let _ = fs::remove_dir_all(&dir);
    }

    /// A merge commit has no patch to compare, so the equivalence question never
    /// drops it: a branch that committed nothing of its own but merged the
    /// base's newer work back in carries a commit the base has no equivalent of,
    /// and it is kept. (`git cherry`, the porcelain, omits merges — its answer
    /// here is empty, and this is the measurement that kept the plumbing in the
    /// code.)
    #[test]
    fn a_branch_whose_own_merge_commit_is_unlanded_is_kept() {
        let dir = init_repo("reclaim-cherry-merge");
        worktree_add(&dir, 1, Some("HEAD")).unwrap();
        let child = worktree_path(&dir, 1);
        let fork = resolve(&child, "HEAD").unwrap();
        // The human's own work lands in the base while the child is at rest,
        // and the child merges the base back in: that merge commit is the one
        // thing the base has no equivalent of.
        fs::write(dir.join("later.txt"), "the human's own work\n").unwrap();
        run(&dir, &["add", "-A"]).unwrap();
        run(&dir, &["commit", "-qm", "the human's own work"]).unwrap();
        git_in(&child, &["merge", "--no-edit", "--no-ff", "master"]);
        let base = resolve(&dir, "HEAD").unwrap();

        assert_eq!(
            unlanded(&dir, "mush/1", &base),
            Some(1),
            "the branch's own merge commit is counted"
        );
        assert!(
            git(&dir, &["cherry", &base, &branch_name(1)])
                .unwrap_or_default()
                .is_empty(),
            "while `git cherry`, whose answer omits merges, would have said landed"
        );
        match reclaimable(&dir, 1, "HEAD", Some(&fork)) {
            Reclaimable::Kept(why) => assert!(
                why.contains("1 commit whose change is not in HEAD"),
                "{why}"
            ),
            other => panic!("an unlanded merge commit must keep the branch, got {other:?}"),
        }
        assert!(child.exists(), "the checkout stays");
        let _ = fs::remove_dir_all(&dir);
    }

    /// A landed branch's checkout whose every difference the project's own
    /// ignore rules cover goes with the branch, and the paths are named so the
    /// removal is not silent. The rule is ignored vs tracked — whatever the
    /// project ignores, for whatever reason: a plain output directory, a
    /// dot-directory, a glob. The same verdict for each.
    #[test]
    fn a_landed_branchs_ignored_only_checkout_is_reclaimed_and_named() {
        // (label, the project's ignore rule, the leftover a run made, what git
        // reports for it — a rule naming a directory names the directory once)
        for (label, rule, leftover, reported) in [
            ("plain-dir", "/out/*\n", "out/report.txt", "out/report.txt"),
            ("dot-dir", "/.cache/*\n", ".cache/index", ".cache/index"),
            ("dir-itself", "/gallery/\n", "gallery/photo.png", "gallery/"),
            ("glob", "*.log\n", "run.log", "run.log"),
        ] {
            let dir = init_repo(&format!("landed-ignored-{label}"));
            fs::write(dir.join(".gitignore"), rule).unwrap();
            git_in(&dir, &["add", ".gitignore"]);
            git_in(
                &dir,
                &["commit", "-qm", "ignore what the project generates"],
            );
            let fork = isolated_worktree(&dir, 1);
            cherry_pick_into_head(&dir, "mush/1");
            let child = worktree_path(&dir, 1);
            let file = child.join(leftover);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, "leftover\n").unwrap();
            assert_eq!(
                git(&child, &["status", "--porcelain", "--ignored=matching"]).as_deref(),
                Some(format!("!! {reported}").as_str()),
                "{label}: the fixture's leftover is ignored, not untracked"
            );

            assert_eq!(
                reclaimable(&dir, 1, "HEAD", Some(&fork)),
                Reclaimable::Landable(Landing::Merged, vec![reported.to_string()]),
                "{label}"
            );
            match reclaim(&dir, 1, "HEAD", Some(&fork)) {
                Reclaimed::Removed {
                    branch_kept: None,
                    landing: Landing::Merged,
                    dropped,
                } => assert_eq!(dropped, vec![reported.to_string()], "{label}"),
                other => {
                    panic!("a landed branch's ignored leftovers go: {other:?} ({label})")
                }
            }
            assert!(!child.exists(), "{label}: the checkout is gone");
            assert_eq!(resolve(&dir, "mush/1"), None, "{label}: and the branch");
            let _ = fs::remove_dir_all(&dir);
        }
    }

    /// The same leftover in a repository whose ignore rules do not cover it is
    /// *untracked*, not ignored — a commit would take it — so the checkout is
    /// kept and named. mush never guesses what a path is for: the project's own
    /// rules decide, and a repository with no ignore file at all decides it is
    /// work.
    #[test]
    fn a_landed_branchs_untracked_leftover_is_kept() {
        let dir = init_repo("landed-untracked");
        let fork = isolated_worktree(&dir, 1);
        cherry_pick_into_head(&dir, "mush/1");
        let child = worktree_path(&dir, 1);
        fs::create_dir_all(child.join("out")).unwrap();
        fs::write(child.join("out/report.txt"), "nobody ignored this\n").unwrap();

        assert_eq!(
            git(&child, &["status", "--porcelain"]).as_deref(),
            Some("?? out/"),
            "with no ignore rule the directory is untracked"
        );
        match reclaim(&dir, 1, "HEAD", Some(&fork)) {
            Reclaimed::Kept(why) => {
                assert!(why.contains(".mush/wt/1"), "{why}");
                assert!(why.contains("uncommitted path"), "{why}");
            }
            other => panic!("an untracked leftover is work, got {other:?}"),
        }
        assert!(
            child.join("out/report.txt").exists(),
            "the only copy is still there"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// The fork-less roads — a leftover on disk, an agent a session file
    /// restored without a fork. A branch the base cannot reach is a branch that
    /// gave the base commits of its own (the base holds copies), so its
    /// ignored-only checkout goes; a branch standing on a commit the base *can*
    /// reach may be a run that never committed, and those paths may be all it
    /// made, so the checkout stays (finding F1).
    #[test]
    fn a_fork_less_leftover_is_judged_by_what_the_base_can_reach() {
        let dir = init_repo("reclaim-no-fork");
        fs::write(dir.join(".gitignore"), "/out/*\n").unwrap();
        git_in(&dir, &["add", ".gitignore"]);
        git_in(
            &dir,
            &["commit", "-qm", "ignore what the project generates"],
        );
        isolated_worktree(&dir, 1);
        cherry_pick_into_head(&dir, "mush/1");
        for id in [1u64, 2] {
            if id == 2 {
                // A branch that never committed: its tip *is* in the base's
                // history, the worktree having been made at it.
                worktree_add(&dir, id, Some("HEAD")).unwrap();
            }
            let path = worktree_path(&dir, id);
            fs::create_dir_all(path.join("out")).unwrap();
            fs::write(path.join("out/report.txt"), "leftover\n").unwrap();
        }

        assert_eq!(
            reclaimable(&dir, 1, "HEAD", None),
            Reclaimable::Landable(Landing::Merged, vec!["out/report.txt".into()]),
            "a copied landing is still proof the branch gave the base its work"
        );
        match reclaimable(&dir, 2, "HEAD", None) {
            Reclaimable::Kept(why) => assert!(
                why.contains("out/report.txt"),
                "a run that committed nothing keeps its ignored paths: {why}"
            ),
            other => panic!("the conservative side must keep it, got {other:?}"),
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// The cap must not count what the sweep would take: a cherry-picked child's
    /// ignored-only checkout is landable, so it holds no slot, while an unlanded
    /// child's still does.
    #[test]
    fn the_cap_does_not_count_a_landed_branchs_ignored_leftovers() {
        let dir = init_repo("cap-landed-ignored");
        fs::write(dir.join(".gitignore"), "/out/*\n").unwrap();
        git_in(&dir, &["add", ".gitignore"]);
        git_in(
            &dir,
            &["commit", "-qm", "ignore what the project generates"],
        );
        isolated_worktree(&dir, 1);
        cherry_pick_into_head(&dir, "mush/1");
        fs::create_dir_all(worktree_path(&dir, 1).join("out")).unwrap();
        fs::write(worktree_path(&dir, 1).join("out/report.txt"), "leftover\n").unwrap();
        isolated_worktree(&dir, 2); // unlanded work: counted

        assert_eq!(unlandable(&dir), vec![2]);
        let _ = fs::remove_dir_all(&dir);
    }

    /// The rule the whole patch is built on: an unmerged branch is **kept**, and
    /// the refusal names it. `branch -D` is never run, so the commit is still
    /// there, reachable from its branch, with its checkout on disk — the test's
    /// point is not the return value but what is left in the repository.
    #[test]
    fn an_unmerged_branch_is_kept_and_named() {
        let dir = init_repo("reclaim-unmerged");
        let fork = isolated_worktree(&dir, 2);
        let tip = resolve(&dir, "mush/2").unwrap();

        match reclaim(&dir, 2, "HEAD", Some(&fork)) {
            Reclaimed::Kept(why) => {
                assert!(why.contains("mush/2"), "the refusal names it: {why}");
                assert!(why.contains("1 commit"), "and what holds it: {why}");
                assert!(
                    why.contains("HEAD"),
                    "and what it was measured against: {why}"
                );
            }
            other => panic!("an unmerged branch must be kept, got {other:?}"),
        }

        assert!(worktree_path(&dir, 2).exists(), "the checkout stays");
        assert_eq!(
            resolve(&dir, "mush/2"),
            Some(tip.clone()),
            "the branch stays"
        );
        assert_eq!(
            git(&dir, &["cat-file", "-t", &tip]).as_deref(),
            Some("commit"),
            "and its commit is still in the repository"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A merged branch with uncommitted work in its checkout is kept: the merge
    /// makes the *branch* landable, not the file, and that file is the only copy
    /// there is. Dirty loses to nothing.
    #[test]
    fn a_dirty_checkout_is_kept_even_when_its_branch_is_merged() {
        let dir = init_repo("reclaim-dirty");
        let fork = isolated_worktree(&dir, 3);
        merge_into_head(&dir, "mush/3");
        fs::write(worktree_path(&dir, 3).join("work.txt"), "edited again\n").unwrap();

        match reclaim(&dir, 3, "HEAD", Some(&fork)) {
            Reclaimed::Kept(why) => {
                assert!(why.contains(".mush/wt/3"), "it names the checkout: {why}");
                assert!(why.contains("uncommitted path"), "and the reason: {why}");
            }
            other => panic!("a dirty checkout must be kept, got {other:?}"),
        }

        assert!(
            worktree_path(&dir, 3).join("work.txt").exists(),
            "the edit is still there"
        );
        assert!(resolve(&dir, "mush/3").is_some(), "and so is the branch");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Nothing there is its own answer, and an unresolvable base is a refusal
    /// rather than a removal: the one answer that deletes a branch is not one to
    /// infer from a name git could not resolve.
    #[test]
    fn nothing_there_is_neither_removed_nor_kept() {
        let dir = init_repo("reclaim-nothing");
        assert_eq!(reclaimable(&dir, 9, "HEAD", None), Reclaimable::Nothing);
        assert_eq!(reclaim(&dir, 9, "HEAD", None), Reclaimed::Nothing);

        worktree_add(&dir, 9, Some("HEAD")).unwrap();
        match reclaim(&dir, 9, "no-such-base", None) {
            Reclaimed::Kept(why) => assert!(why.contains("no-such-base"), "{why}"),
            other => panic!("an unresolvable base must keep the worktree, got {other:?}"),
        }
        assert!(worktree_path(&dir, 9).exists());
        let _ = fs::remove_dir_all(&dir);
    }

    /// A merged branch whose checkout a human already deleted is reclaimed all
    /// the same. This is H10's specimen exactly: `mush/2` and `mush/3` were
    /// merged, their directories long gone, and the next isolated spawn died on
    /// `a branch named 'mush/2' already exists` until a human deleted them.
    #[test]
    fn a_dir_less_merged_branch_is_deleted() {
        let dir = init_repo("reclaim-residue");
        let fork = isolated_worktree(&dir, 5);
        merge_into_head(&dir, "mush/5");
        fs::remove_dir_all(worktree_path(&dir, 5)).unwrap();

        assert_eq!(
            reclaim(&dir, 5, "HEAD", Some(&fork)),
            Reclaimed::Removed {
                branch_kept: None,
                landing: Landing::Merged,
                dropped: Vec::new(),
            }
        );
        assert_eq!(resolve(&dir, "mush/5"), None, "the name is free again");
        assert!(
            !isolated_ids(&dir).unwrap().contains(&5),
            "and git no longer names it"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// The other residue: a checkout that went away on its own, whose work was
    /// never merged. The branch stays, and it is the reason the id floor exists.
    #[test]
    fn a_dir_less_unmerged_branch_is_kept() {
        let dir = init_repo("reclaim-residue-unmerged");
        let fork = isolated_worktree(&dir, 6);
        fs::remove_dir_all(worktree_path(&dir, 6)).unwrap();

        match reclaim(&dir, 6, "HEAD", Some(&fork)) {
            Reclaimed::Kept(why) => assert!(why.contains("mush/6"), "{why}"),
            other => panic!("an unmerged residue must be kept, got {other:?}"),
        }
        assert!(resolve(&dir, "mush/6").is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    /// The one case that proves `-D` is never reached: a nested child's branch
    /// is merged into its *parent's* branch, and `branch -d` measures against
    /// the root checkout's HEAD, which does not have it. The checkout goes, the
    /// ref stays, and `Removed` says which is which — a caller told "removed"
    /// while a ref it cannot see is still standing is a caller that will lie on
    /// a row.
    #[test]
    fn a_merged_branch_git_will_not_delete_is_reported_as_left_behind() {
        let dir = init_repo("reclaim-nested");
        // The parent's branch, checked out in its own worktree — mush's own
        // shape for a nested agent, so the root checkout stays on master.
        worktree_add(&dir, 9, Some("HEAD")).unwrap();
        let parent = worktree_path(&dir, 9);
        fs::write(parent.join("parent.txt"), "parent\n").unwrap();
        commit_all(&parent, "mush #9: parent work").unwrap();
        // The child, forked from the parent's branch and merged back into it.
        worktree_add(&dir, 10, Some("mush/9")).unwrap();
        let child = worktree_path(&dir, 10);
        // The fork revision, read the way `spawn_tool` reads it: question 2 is
        // about this revision, and question 1 is about `mush/9` — the parent's
        // branch, never HEAD.
        let fork = resolve(&child, "HEAD").unwrap();
        fs::write(child.join("child.txt"), "child\n").unwrap();
        commit_all(&child, "mush #10: child work").unwrap();
        git_in(&parent, &["merge", "--no-edit", "mush/10"]);

        assert_eq!(
            reclaimable(&dir, 10, "mush/9", Some(&fork)),
            Reclaimable::Landable(Landing::Merged, Vec::new()),
            "a child's work merged into its parent's branch reads merged, and \
             the base it is measured against is the parent's branch — not HEAD"
        );

        match reclaim(&dir, 10, "mush/9", Some(&fork)) {
            Reclaimed::Removed {
                branch_kept,
                landing,
                ..
            } => {
                assert_eq!(
                    branch_kept.as_deref(),
                    Some("mush/10"),
                    "the ref git would not delete is named, not forced"
                );
                assert_eq!(landing, Landing::Merged);
            }
            other => panic!("the child's work is merged into its base, got {other:?}"),
        }

        assert!(!child.exists(), "the checkout went");
        assert!(
            resolve(&dir, "mush/10").is_some(),
            "and the branch mush must not force is still there"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// `isolated_ids` is what the startup pass sweeps and what the id floor
    /// reserves: every `mush/<id>` git still names, checkout or not, and nothing
    /// else — a branch the human made by hand must not be adopted as mush's.
    #[test]
    fn isolated_ids_names_branches_with_and_without_a_checkout() {
        let dir = init_repo("reclaim-ids");
        isolated_worktree(&dir, 1);
        isolated_worktree(&dir, 5);
        fs::remove_dir_all(worktree_path(&dir, 5)).unwrap();
        git_in(&dir, &["branch", "mush/handmade"]);
        git_in(&dir, &["branch", "feature"]);

        assert_eq!(isolated_ids(&dir).unwrap(), vec![1, 5]);
        let _ = fs::remove_dir_all(&dir);
    }

    /// The cap counts what a sweep will not take. A worktree whose work is
    /// already merged is leaving on its own, so counting it would refuse a spawn
    /// over a worktree that is about to stop existing — which is the failure the
    /// cap was written to end (finding H17).
    #[test]
    fn the_cap_counts_the_worktrees_that_are_not_landable() {
        let dir = init_repo("reclaim-count");
        isolated_worktree(&dir, 1); // unmerged work: counted
        isolated_worktree(&dir, 2);
        merge_into_head(&dir, "mush/2"); // merged and clean: not counted
        isolated_worktree(&dir, 3);
        merge_into_head(&dir, "mush/3");
        fs::write(worktree_path(&dir, 3).join("later.txt"), "later\n").unwrap(); // dirty: counted

        assert_eq!(unlandable(&dir), vec![1, 3]);
        let _ = fs::remove_dir_all(&dir);
    }

    /// The cap's arithmetic is the sweep's: a nested child merged only into its
    /// parent's branch is landable, and counting it would refuse a spawn over a
    /// worktree the next sweep takes (finding F7). The shape is the audit's: a
    /// parent `mush/1` with a commit of its own, a child `mush/2` forked from
    /// `mush/1` and merged back into it, while neither is merged into `HEAD`.
    #[test]
    fn a_nested_child_merged_into_its_parent_is_not_counted() {
        let dir = init_repo("cap-nested");
        worktree_add(&dir, 1, Some("HEAD")).unwrap();
        let parent = worktree_path(&dir, 1);
        fs::write(parent.join("parent.txt"), "parent\n").unwrap();
        commit_all(&parent, "mush #1: parent work").unwrap();
        worktree_add(&dir, 2, Some("mush/1")).unwrap();
        let child = worktree_path(&dir, 2);
        let fork = resolve(&child, "HEAD").unwrap();
        fs::write(child.join("child.txt"), "child\n").unwrap();
        commit_all(&child, "mush #2: child work").unwrap();
        git_in(&parent, &["merge", "--no-edit", "mush/2"]);

        assert_eq!(
            reclaimable(&dir, 2, "mush/1", Some(&fork)),
            Reclaimable::Landable(Landing::Merged, Vec::new()),
            "the sweep's own question lands the child"
        );
        // A worktree no tree names is still asked against `HEAD` with no fork,
        // and that question counts both.
        assert_eq!(
            unlandable(&dir),
            vec![1, 2],
            "the unnamed question is the conservative one"
        );

        // With the tree's facts published, the cap asks the sweep's question.
        let facts = publish_worktree_facts(&dir);
        facts.set([
            (1, "HEAD".to_string(), None),
            (2, "mush/1".to_string(), Some(fork.clone())),
        ]);
        assert_eq!(
            unlandable(&dir),
            vec![1],
            "a nested child merged into its parent is not what refuses a spawn"
        );
        assert_eq!(
            facts.published(),
            Some(vec![
                (1, "HEAD".to_string(), None),
                (2, "mush/1".to_string(), Some(fork)),
            ])
        );

        // The guard is the publication's lifetime: a tree that goes away must
        // not keep answering for this root.
        drop(facts);
        assert_eq!(
            unlandable(&dir),
            vec![1, 2],
            "the facts went with the guard"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A string is what a human reads here, so one commit is not `1 commits`.
    #[test]
    fn a_count_reads_as_english() {
        assert_eq!(counted(1, "commit", "commits"), "1 commit");
        assert_eq!(counted(2, "commit", "commits"), "2 commits");
        assert_eq!(counted(0, "commit", "commits"), "0 commits");
    }

    /// A name list for a row's sentence: the first two, and a count for the
    /// rest — a `target/` with a hundred thousand files under it must not become
    /// a paragraph (finding F1).
    #[test]
    fn a_name_list_stays_a_sentence() {
        assert_eq!(named_paths(&[]), "");
        assert_eq!(named_paths(&["a.txt".into()]), "a.txt");
        assert_eq!(
            named_paths(&["a.txt".into(), "b.txt".into()]),
            "a.txt, b.txt"
        );
        assert_eq!(
            named_paths(&["a".into(), "b".into(), "c".into(), "d".into()]),
            "a, b and 2 more"
        );
    }

    /// A run whose only work is in an ignored path: `git status --porcelain`
    /// calls the worktree clean, the sweep removes it, and the run's only copy
    /// goes with it. The reading is `--ignored=matching`; `commit_all` says the
    /// paths instead of "nothing changed"; the sweep keeps what it cannot
    /// account for and names it (finding F1).
    #[test]
    fn an_ignored_only_worktree_is_kept_and_named() {
        let dir = init_repo("ignored-only");
        // `/ignored/*` ignores the directory's *contents*, so the porcelain
        // names the file a human would go looking for. (`/ignored/` names the
        // directory instead: one line for a `target/`-sized tree, and the
        // paths a commit cannot keep are the ignored boundary either way.)
        fs::write(dir.join(".gitignore"), "/ignored/*\n*.log\n").unwrap();
        git_in(&dir, &["add", ".gitignore"]);
        git_in(&dir, &["commit", "-qm", "ignore the run's output"]);
        worktree_add(&dir, 1, Some("HEAD")).unwrap();
        let path = worktree_path(&dir, 1);
        let fork = resolve(&path, "HEAD").unwrap();
        fs::create_dir_all(path.join("ignored")).unwrap();
        fs::write(path.join("ignored/report.txt"), "the only copy\n").unwrap();
        fs::write(path.join("run.log"), "log\n").unwrap();

        // The run changed the filesystem, so the answer is not "nothing".
        match commit_all(&path, "mush #1: the task").unwrap() {
            Commit::Ignored(paths) => {
                assert!(
                    paths.contains(&"ignored/report.txt".to_string()),
                    "the answer names the deliverable: {paths:?}"
                );
                assert!(paths.contains(&"run.log".to_string()), "{paths:?}");
            }
            other => panic!("the only work is ignored, so nothing was committed: {other:?}"),
        }
        assert_eq!(
            resolve(&path, "HEAD").unwrap(),
            fork,
            "and no commit was made"
        );

        // Kept, with a sentence that names where the work is.
        match reclaimable(&dir, 1, "HEAD", Some(&fork)) {
            Reclaimable::Kept(why) => {
                assert!(
                    why.contains("ignored/report.txt"),
                    "the sentence names it: {why}"
                );
                assert!(why.contains("run.log"), "{why}");
            }
            other => panic!("ignored-only work must be kept, got {other:?}"),
        }
        match reclaim(&dir, 1, "HEAD", Some(&fork)) {
            Reclaimed::Kept(why) => assert!(why.contains("ignored/report.txt"), "{why}"),
            other => panic!("ignored-only work must be kept, got {other:?}"),
        }
        assert!(
            path.join("ignored/report.txt").exists(),
            "the only copy is still there"
        );
        assert!(path.join("run.log").exists());
        assert!(resolve(&dir, "mush/1").is_some(), "and so is the branch");
        let _ = fs::remove_dir_all(&dir);
    }

    /// A workspace that is no longer a worktree is not a place to commit: `git
    /// -C` would walk up to the enclosing repository and stage and commit the
    /// human's own modified and untracked files, on the human's branch, under
    /// mush's subject and identity (finding F8). The refusal names the
    /// directory, and the human's checkout is exactly as it was.
    #[test]
    fn a_commit_never_leaves_the_worktree() {
        let dir = init_repo("commit-guard");
        fs::write(dir.join("a.txt"), "the human's half-finished edit\n").unwrap();
        fs::write(dir.join("notes.txt"), "the human's untracked file\n").unwrap();
        let head = resolve(&dir, "HEAD").unwrap();
        let before = git(&dir, &["status", "--porcelain"]).unwrap();

        // What a missed `git worktree remove` leaves, and what a late write
        // from a run already in flight recreates: a plain directory under
        // `.mush/wt`, which is inside the human's checkout.
        let plain = worktree_path(&dir, 1);
        fs::create_dir_all(&plain).unwrap();
        assert!(
            !plain.join(".git").exists(),
            "the fixture is a plain directory"
        );
        let error = commit_all(&plain, "mush #1: the brief").unwrap_err();
        assert!(error.contains("is no longer a worktree"), "{error}");
        assert!(
            error.contains(".mush/wt/1"),
            "and it names the directory: {error}"
        );

        // A subdirectory of a checkout is the same shape one level in.
        let sub = dir.join("src");
        fs::create_dir_all(&sub).unwrap();
        let error = commit_all(&sub, "mush #1: the brief").unwrap_err();
        assert!(error.contains("is no longer a worktree"), "{error}");

        assert_eq!(
            resolve(&dir, "HEAD").unwrap(),
            head,
            "the human's HEAD did not move"
        );
        assert_eq!(
            git(&dir, &["status", "--porcelain"]).unwrap(),
            before,
            "and their index is untouched"
        );
        assert_ne!(
            subject_of(&dir, "HEAD").as_deref(),
            Some("mush #1: the brief"),
            "no commit carries mush's subject on the human's branch"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// An isolated spawn below the repository root: the workspace is `repo/sub`,
    /// and the same call `spawn_tool` makes creates `repo/sub/.mush/wt/<id>` on
    /// `mush/<id>`, forked from the base. The `.git` test this replaces refused
    /// it with "not a git repository" about a directory git answers every
    /// question inside (finding F11).
    #[test]
    fn an_isolated_spawn_works_below_the_repository_root() {
        let repo = init_repo("spawn-below-root");
        let sub = repo.join("crates").join("mush");
        fs::create_dir_all(&sub).unwrap();
        let base = resolve(&sub, "HEAD").unwrap();

        let (path, name, _unplaced) = worktree_add(&sub, 1, Some("HEAD")).unwrap();
        assert_eq!(
            path,
            sub.join(".mush/wt/1"),
            "the checkout is under the workspace, not the repository root"
        );
        assert_eq!(name, "mush/1");
        assert!(path.join(".git").exists(), "it is a real checkout");
        assert_eq!(
            resolve(&path, "HEAD").unwrap(),
            base,
            "forked from the base git resolved in the workspace"
        );
        assert_eq!(branch(&path).as_deref(), Some("mush/1"));

        // A directory that is not in any repository keeps its own sentence.
        let plain = Scratch::new("git-below-plain");
        assert_eq!(
            worktree_add(&plain, 2, None).unwrap_err(),
            "not a git repository"
        );
        let _ = fs::remove_dir_all(&plain);
        let _ = fs::remove_dir_all(&repo);
    }
}
