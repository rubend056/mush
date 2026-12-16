//! The agent tree: the one owner of agents, ids, phases and focus.
//!
//! Every fact about an agent's life lives here — which ids exist, what each one
//! is doing now, what it produced, which mailbox steers it, where the focus and
//! the cursor are. "There is a node with id N" and "there is a mailbox, cancel
//! flag and stat for N" therefore cannot disagree, and a phase only ever moves
//! through a transition this module defines: `app::mod` routes events into
//! these methods, it never writes a node's fields itself. What each agent has
//! said is not here: that is the conversation, and it lives in [`super::chat`].

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::Sender;

use mush_core::git;
use mush_core::message::Message;
use mush_core::prompt;
use mush_core::text::truncate;
use mush_core::tools::ToolName;

use crate::agent::{AgentMsg, RootHandle, Stop, TreeHandles};
use crate::ids::{AgentId, Ids};
use crate::jobs::{self, JobView};

/// Which conversation an agent tree belongs to. One per Ctrl-N, so an event
/// from an actor left over from the previous chat can be recognised as stale.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ConversationId(pub u64);

/// What an agent is doing *now*, as opposed to what it last said it was doing.
///
/// The row glyph, the activity text, and the status bar all render this, so a
/// finished or cancelled run cannot leave a `thinking…` behind: when a phase
/// ends, the lines that described it stop existing. Nothing here is a string
/// mirror of the transcript.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Nothing in flight: never ran, or its run ended without a result.
    Idle,
    /// A request is in flight and the model has not named a tool yet: the
    /// phase a run opens with, and the one every request after a tool sets
    /// again ([`AgentEvent::Thinking`](crate::agent::AgentEvent::Thinking)), so
    /// it also covers the gap between a finished tool and the next tool the
    /// model names.
    Thinking,
    /// The last thing the agent reported doing: a tool call's own label
    /// (`edit_file src/lib.rs`, `shell cargo test`), or how the run's
    /// worktree ended (`committed abc123 on mush/1`). It lasts until the next
    /// label or until the model's next turn ([`Phase::Thinking`]).
    Activity(String),
    /// The conversation is being folded into a summary (context compaction),
    /// or a request to do so is queued behind the run in flight.
    Compacting(Compacting),
    /// A Stop is on its way and the actor has not yielded yet.
    Cancelling,
    /// A Stop landed: the run ended with no result, but the actor is still
    /// alive and a nudge resumes it. Its own state, because `Idle` (never ran),
    /// `Done` (produced a result) and `Stopped` (produced nothing, resumable)
    /// are three different things and blanking a stop to `Idle` lost the one
    /// fact the human needed: that work was interrupted mid-flight.
    Stopped,
    /// The run never ended: the process went away with it in flight, or the
    /// actor's mailbox is dead and no reply can ever come. Not `Stopped` — a
    /// stop is the human's doing and the actor is alive to be nudged again;
    /// a run that was cut off is not resumable and **nothing was committed by
    /// it**, which is the fact a human needs before trusting its worktree
    /// (`docs/findings.md` H2). A restored session whose stored status was
    /// `Running` is the clearest case, and it is the one a restart proves.
    CutOff,
    /// The run finished; `summary` holds what it produced.
    Done,
    /// The run failed; the payload is what the human needs to read.
    Failed(String),
}

impl Phase {
    /// Whether work is in flight. `Idle`, `Done`, and `Failed` are at rest.
    ///
    /// A fold counts: a summarize call is a request on the wire like any other,
    /// and the agent that makes it is not at rest while it waits. That is what
    /// keeps a fold in the repaint tick, out of the "Ctrl-C stops nothing"
    /// answer, and honest about being cancellable.
    pub fn is_busy(&self) -> bool {
        matches!(
            self,
            Phase::Thinking | Phase::Activity(_) | Phase::Compacting(_) | Phase::Cancelling
        )
    }

    /// What this phase is parked on, if it is parked at all.
    ///
    /// A run can be in flight with no model call behind it: `wait` blocks for
    /// minutes on children and jobs together, and an hourglass is not the same
    /// thing as a spinner. The word "working" for both is how a napping
    /// orchestrator came to look like a busy model (finding U7) — this is the
    /// derivation that tells them apart, made once from the label the actor
    /// wrote (which is the tool's own name, from `ToolName`), so the row, the
    /// footer and the transcript foot all read the same answer. The distinction
    /// itself is [`jobs::Waited`], the value the wait tool answers with.
    pub fn waiting(&self) -> Option<jobs::Waited> {
        let Phase::Activity(label) = self else {
            return None;
        };
        match ToolName::parse(label.split_whitespace().next()?) {
            Some(ToolName::Wait) => Some(jobs::Waited),
            _ => None,
        }
    }

    /// Whether this phase is a fold, and which kind.
    ///
    /// The same shape as [`Phase::waiting`], for the same reason: `compacting…`
    /// is not a model call the human can mistake for the run's own, and not a
    /// tool label either, so the row glyph, the row's words, the status bar and
    /// the transcript's foot all read this one answer instead of each guessing
    /// from the text the actor happened to write (finding U11).
    pub fn compacting(&self) -> Option<Compacting> {
        match self {
            Phase::Compacting(kind) => Some(*kind),
            _ => None,
        }
    }

    /// What this run is doing, in the row's own words — or `None` when it is
    /// at rest and there is nothing to say.
    ///
    /// The one derivation the tree row and the transcript's foot both read, so
    /// the pane cannot spell a phase differently from the row beside it: the
    /// row adds the age (`screen::phase_detail`) and the foot adds its dot beat
    /// (`chat`), and neither owns a word of its own. The vocabulary is the
    /// row's: `thinking` for a model call, the actor's own tool label,
    /// `waiting on results` for a run parked in a `wait` (the same
    /// [`Phase::waiting`] the `⧗` glyph reads, so the noun cannot differ between
    /// the two), and the fold's own sentence ([`Compacting::words`]) for a fold.
    ///
    /// A trailing ellipsis is trimmed here: it is punctuation the foot's dots
    /// would double (`compacting….`), and the dots are the whole animation. For
    /// the same reason a label the actor itself cut short (`summarize_args`
    /// truncates a long command) loses its mark, and the row is left with the
    /// words rather than two ellipses.
    ///
    /// `Stopped`, `CutOff`, `Failed`, `Done` and `Idle` answer `None`: what they
    /// carry is a result, a summary or a failure, and that belongs to the row's
    /// detail, not to a line claiming work in flight.
    pub fn words(&self) -> Option<String> {
        let words = match self {
            Phase::Thinking => "thinking",
            Phase::Activity(what) => match self.waiting() {
                Some(waiting) => return Some(format!("waiting on {}", waiting.noun())),
                // The actor's label is the tool name and its summarized
                // arguments; with no arguments it ends in a space, which the
                // row would paint as a double one (`wait  3s`).
                None => what.as_str(),
            },
            Phase::Compacting(kind) => kind.words(),
            Phase::Cancelling => "cancelling",
            Phase::Idle | Phase::Done | Phase::Failed(_) | Phase::Stopped | Phase::CutOff => {
                return None
            }
        };
        // A trailing ellipsis is punctuation the foot's dots would double
        // (`compacting….`), and the whitespace around it is not a word either.
        // A label with no words at all still has one: `doing`'s fallback.
        let words = words.trim_end_matches(['…', ' ']);
        Some(if words.is_empty() {
            self.doing().to_string()
        } else {
            words.to_string()
        })
    }

    /// A stable, one-word name for this phase, for a reader that is not the
    /// painter: the attach protocol's roster (M3). The glyph and the row's own
    /// words stay the painter's (`app/screen.rs`); this is the same distinction
    /// in text, so a client can tell a `thinking` agent from a `working`,
    /// `waiting`, `compacting`, `stopped` one without parsing a glyph.
    pub fn label(&self) -> &'static str {
        match self {
            Phase::Idle => "idle",
            Phase::Thinking => "thinking",
            // The same distinction the row draws as `⧗`: an agent whose run is
            // parked in a `wait` is not working, it is waiting for a result
            // (finding U14). Before the `Activity` arm, which would call the
            // one phase that is not computing *working*.
            Phase::Activity(_) if self.waiting().is_some() => "waiting",
            Phase::Activity(_) => "working",
            Phase::Compacting(_) => "compacting",
            Phase::Cancelling => "cancelling",
            Phase::Stopped => "stopped",
            Phase::CutOff => "cut off",
            Phase::Done => "done",
            Phase::Failed(_) => "failed",
        }
    }

    /// What this phase is, in the fewest words, for the one line that has to
    /// name every live agent at once; every phase answers with [`Phase::label`]
    /// but [`Phase::Activity`], where the bar fits the tool's own name instead
    /// of the roster's `working` (finding H9, refactor R22).
    pub fn doing(&self) -> &str {
        match self {
            // A run parked in a `wait` is waiting, not working — and not
            // `wait` either: the word the roster, the row's footer, the
            // transcript's foot and the quit warning all read is the one
            // `Phase::label` already answers (finding U14).
            Phase::Activity(_) if self.waiting().is_some() => "waiting",
            Phase::Activity(what) => what.split_whitespace().next().unwrap_or("working"),
            phase => phase.label(),
        }
    }
}

/// A fold of an agent's conversation: the summarize call `/compact` asks for,
/// and the one the window filling up triggers by itself.
///
/// Two facts the screen has to tell apart, because they are two different
/// things to wait for: the fold has not started yet (a run is in flight, and a
/// fold never lands between an assistant's tool calls and their results), or
/// the summarize request is on the wire right now. Which of the two the human
/// *asked* for is the third variant, and it is what the words say: a fold the
/// window triggered is not a fold somebody is waiting on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Compacting {
    /// Accepted while a run was in flight: the fold happens at the next
    /// message boundary. The actor says so the moment it takes the request, so
    /// a `/compact` that is going to wait is never silent about it.
    Parked,
    /// The summarize call is on the wire, because the human asked (`/compact`).
    Requested,
    /// The summarize call is on the wire, because the history is past
    /// [`mush_core::transcript::compaction_trigger`]: nobody asked, and the
    /// reason is the history.
    NearlyFull,
}

impl Compacting {
    /// The verb for what is happening: a parked fold *folds* (it has not
    /// started yet), an in-flight one *compacts*. The word every surface that
    /// names the fold out loud reads — the status bar and `/compact`'s own
    /// acknowledgement — so none of them can call a fold the row calls
    /// `folding at the next step…` "compacting" (refactor R8).
    pub fn verb(self) -> &'static str {
        match self {
            Compacting::Parked => "folding",
            Compacting::Requested | Compacting::NearlyFull => "compacting",
        }
    }

    /// What the row and the transcript's foot say: the verb above, spelled out
    /// with what makes this fold the one it is. One spelling, so the two cannot
    /// describe the same fold differently, and one that contains its own verb,
    /// which the fold's unit test reads.
    pub fn words(self) -> &'static str {
        match self {
            Compacting::Parked => "folding at the next step…",
            Compacting::Requested => "compacting…",
            Compacting::NearlyFull => "context nearly full — compacting…",
        }
    }
}

/// How wide an agent's title may be. A title is a handle, not a sentence:
/// `#2 tests` tells two children apart at a glance, and the brief — one row
/// below in the cursor row's footer, and again as the transcript's opening line
/// — is where the sentence lives.
const TITLE_COLUMNS: usize = 24;

/// Words a brief opens with that say nothing about the task.
///
/// A brief is written *for a model* — "please create a file called deep.txt…"
/// — so the words that identify the job are usually not the first ones. The
/// list is small on purpose: a word that is missing costs a slightly worse
/// title, and a word wrongly in it costs the title entirely.
const FILLER: &[&str] = &[
    "a",
    "an",
    "the",
    "and",
    "or",
    "to",
    "of",
    "for",
    "in",
    "on",
    "with",
    "then",
    "please",
    "must",
    "make",
    "sure",
    "i",
    "we",
    "want",
    "need",
    "you",
    "your",
    "own",
    "it",
    "its",
    "this",
    "that",
    "their",
    "them",
    "our",
    "us",
    "create",
    "add",
    "write",
    "build",
    "fix",
    "update",
    "implement",
    "refactor",
    "remove",
    "delete",
    "run",
    "handle",
    "ensure",
    "check",
    "test",
    "document",
    "profile",
    "guard",
    "measure",
    "sweep",
    "delegate",
    "report",
    "use",
    "call",
    "called",
];

/// Whether a word names a file or a directory: a slash anywhere, or a dot with
/// a word on each side (`deep.txt`). A trailing sentence full stop is not part
/// of the name.
fn is_path_like(word: &str) -> bool {
    let word = bare_word(word).trim_end_matches('.');
    if word.contains('/') {
        return true;
    }
    word.split_once('.')
        .is_some_and(|(stem, ext)| !stem.is_empty() && ext.chars().all(char::is_alphabetic))
}

/// A word without the punctuation the sentence hung on it — `(deep.txt),` and
/// `deep.txt` are the same word, and a row should name the file either way.
fn bare_word(word: &str) -> &str {
    word.trim_matches(|c: char| !c.is_alphanumeric() && !"/._-".contains(c))
}

/// Whether a word says nothing about the task (see [`FILLER`]).
fn is_filler(word: &str) -> bool {
    FILLER.contains(&bare_word(word).to_ascii_lowercase().as_str())
}

/// Where an isolated agent's work ended up, once mush's own sweep — or a
/// human's landing by hand — settled the worktree and the branch it was on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Landed {
    /// The branch's own commits are in the base it was forked from (its
    /// parent's branch, or `HEAD` for a child of the root): the worktree and
    /// the branch were reclaimed. The row must not name *which* base it went
    /// into — a nested merge lands in the parent's branch, not in HEAD, and a
    /// row that claimed HEAD about it was already one lie too many.
    Merged,
    /// The run never committed: the fork revision it was created at is still
    /// the branch's tip, so there was nothing to merge. The checkout and the
    /// branch were reclaimed all the same, and a row that called this "merged"
    /// was claiming work nobody ever did.
    NothingCommitted,
    /// Thrown away on purpose; the worktree and the branch were reclaimed.
    Discarded,
}

impl From<git::Landing> for Landed {
    /// git's own answer, in the tree's vocabulary: `Landed` also names a
    /// discard, which no git fact produces, so the two enums are never the
    /// same and the conversion happens at one door (a stored session's
    /// `StoredLanded` is mapped in `app::mod`).
    fn from(landing: git::Landing) -> Self {
        match landing {
            git::Landing::Merged => Landed::Merged,
            git::Landing::NothingCommitted => Landed::NothingCommitted,
        }
    }
}

impl Landed {
    /// The past tense of what happened, as a word.
    ///
    /// The one spelling of the landing a *row* paints its prose around
    /// (`app::screen::agent_detail`), so the row cannot re-spell what the sweep
    /// recorded.
    ///
    /// The refusal that tells a human why a nudge cannot run reads the same
    /// fact, but it is a sentence — "agent #2 was …" — and
    /// [`Landed::NothingCommitted`] is not a state the agent entered: "was
    /// nothing committed" is not English, so that landing's refusal is worded
    /// around the fact instead of around this word (`App::worktree_gone`).
    /// Making `past` a phrase that reads in both places would bend the row's
    /// word to the refusal's grammar, and the row is the surface a human lands
    /// their eyes on first (refactor R12).
    pub fn past(self) -> &'static str {
        match self {
            Landed::Merged => "merged",
            Landed::NothingCommitted => "nothing committed",
            Landed::Discarded => "discarded",
        }
    }
}

/// One entry in the agent tree. In [`AgentTree::agents`] the order is *spawn*
/// order — the order things happened, which is what a stored session keeps;
/// the order a pane paints is derived from it by [`AgentTree::rows`]. Ids are
/// stable, so positions do not shift while agents are alive.
pub struct AgentNode {
    pub id: AgentId,
    pub parent: Option<AgentId>,
    /// Where this agent was *spawned*: the depth its system prompt is written
    /// against, and the `MAX_DEPTH` spawn limit reads it (`agent.rs`). It is not
    /// the indent its row wears — a node whose parent is no longer in the tree
    /// hangs under its nearest surviving ancestor, and the indent comes from
    /// [`AgentTree::painted_depth`] (finding D9).
    pub depth: usize,
    pub brief: String,
    /// The name the caller gave this agent, if it gave one: what the row
    /// shows instead of [`Self::title`]'s derived handle.
    pub title: Option<String>,
    /// What it is doing now, and since when — the row and the bar derive from
    /// this instead of storing rendered text.
    pub phase: Phase,
    pub since: Instant,
    pub branch: Option<String>,
    /// The commit this agent's worktree was created at, when this session made
    /// it: the fork revision that tells a branch with no commit of its own from
    /// a merged one (see [`git::Landing`]), and so the difference between the
    /// rows "nothing committed" and "merged".
    ///
    /// `None` for a shared child (no worktree), and for a node adopted from a
    /// session file or a leftover on disk, where no fork revision was ever
    /// stored: the sweep then keeps the answer it has always given rather than
    /// guessing (see [`git::reclaimable`]).
    pub fork: Option<String>,
    /// The agent's result once it has one (a leftover worktree has one too).
    pub summary: Option<String>,
    /// Found on disk rather than spawned in this session. An explicit flag, not
    /// a sentinel `brief`: the brief is now recovered from the commit subject,
    /// so matching on its text would stop recognising leftovers the moment they
    /// learned their real names.
    pub leftover: bool,
    /// Set in a stored session whose work was landed by hand; nothing in this
    /// session sets it.
    pub landed: Option<Landed>,
    /// Why mush looked at this agent's worktree and left it alone: its branch is
    /// not merged into the base it was forked from, or its checkout has
    /// uncommitted work in it. Set by the sweep that reclaims landed worktrees
    /// (`git::reclaim`), and read by the row — a human who expected a merged
    /// worktree to go learns here why it did not instead of finding nothing
    /// said (finding H10).
    ///
    /// Never stored: it is what git says right now, and a stored copy would be
    /// the half of the pair that cannot be re-derived.
    pub kept: Option<String>,
    /// The agent's last run ended and its parent has not read the result yet.
    ///
    /// It is a *mirror* of the actor's own `delivered` set — the one owner of
    /// "has the model read this line" — kept here because the row has to paint
    /// it every frame, and it is only ever moved by events from that owner
    /// ([`AgentTree::result_read`], which the parent's actor emits as it hands
    /// the line over) or by the thing that supersedes the result itself (a new
    /// run, exactly as `note_completion` re-arms a delivery). Nothing else
    /// clears it, so a `✉` means one thing: the parent has not read this yet
    /// (finding H4).
    pub result_unread: bool,
}

impl AgentNode {
    /// A short handle for this agent: the name its caller gave it, else one
    /// derived from the brief on read.
    ///
    /// A row used to spend its identity columns on the brief's first clause,
    /// which is usually boilerplate: `create a file called deep.txt …` and
    /// `create a file called wide.txt …` read the same for fifteen columns, and
    /// the human could not tell two children apart without opening them (finding
    /// U6). A named agent is exactly what its parent called it; otherwise two
    /// rules, in the order the value is in:
    ///
    /// 1. a *path* in the brief is the artifact the agent was asked to make —
    ///    `deep.txt`, `crates/mush/src/ui.rs` — and it tells two children apart
    ///    at a glance. The same reason `agent::summarize` reads a tool call's
    ///    `path` before anything else;
    /// 2. otherwise the first word that is not filler: `build a lexer for the
    ///    config format` is `lexer`, not `build a lexer for`.
    ///
    /// Never stored when it is derived: the brief is the fact and this is a
    /// view of it, and a stored copy is one more thing that can disagree with
    /// the transcript's opening line. A *given* title is stored, because
    /// nothing else can produce it.
    pub fn title(&self) -> String {
        if let Some(given) = &self.title {
            return truncate(given, TITLE_COLUMNS);
        }
        // The brief's first line, collapsed: [`mush_core::text::first_line`],
        // the same line the commit subject and a job's handle are cut from
        // (refactor R11).
        let first = mush_core::text::first_line(&self.brief);
        let words: Vec<&str> = first.split_whitespace().collect();
        if let Some(path) = words.iter().find(|word| is_path_like(word)) {
            return truncate(bare_word(path).trim_end_matches('.'), TITLE_COLUMNS);
        }
        let first = words
            .iter()
            .find(|word| !is_filler(word))
            .or_else(|| words.first());
        match first {
            Some(word) => truncate(bare_word(word), TITLE_COLUMNS),
            None => String::new(),
        }
    }
}

/// How many agents are in each of the states the pane title names.
///
/// A struct rather than a live count beside the list it counts: the two
/// buckets are derived together, from one walk over the phases, so the title
/// cannot add up a different set than the rows show (finding U2). What each
/// bucket means — computing, or waiting for somebody else's result — is on the
/// fields, because the row's `⧗` and the title's `M waiting` are one fact
/// (finding U14).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Roster {
    /// Computing: `Thinking`, a tool call that is not a `wait`, a fold in
    /// flight, a cancel on its way.
    pub working: usize,
    /// Waiting for somebody else's result: a run parked in a `wait`, or an
    /// agent at rest whose children are working.
    ///
    /// The two are one fact — this agent computes nothing until a result
    /// arrives — and the tree says which of the two it is: the parked run's row
    /// wears `⧗ waiting on results 3s`, and the napping parent's row wears its
    /// own resting glyph above the rows of the children that run. "Children"
    /// are its own: a grandchild's work is its own parent's to wait for.
    pub waiting: usize,
}

/// The row a nudge displaced: the phase it was wearing and the clock that
/// phase was running on, kept together because putting the row back "exactly as
/// it was" is both.
///
/// A nudge rewrites the phase to `thinking…` and restarts the clock, so a
/// delivery that fails has to restore the pair: writing the phase back alone
/// left the row wearing `waiting on results` with `0s` beside it, and a failed
/// nudge is no news about how long the agent had been waiting (finding B10,
/// refactor R66).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Replaced {
    /// The phase the row wore before the nudge.
    pub phase: Phase,
    /// The instant that phase began: the age the row painted.
    pub since: Instant,
}

/// A child actor that now exists, as its parent reported it: everything the
/// tree needs to give it a row, a mailbox, and an opening line.
pub struct Spawn {
    pub id: AgentId,
    pub parent: AgentId,
    pub brief: String,
    pub depth: usize,
    pub branch: Option<String>,
    /// The revision the new worktree was created at, read back from the fresh
    /// checkout; `None` for a shared child.
    pub fork: Option<String>,
    pub cmd: Sender<AgentMsg>,
}

/// A child that now exists: the row the tree gave it, and the line that opens
/// its transcript. The brief is that line — the model sees the brief, so the
/// human should too (finding B13) — and the conversation is handed it with
/// [`super::chat::Chat::push_message`], because the text of a conversation is
/// not the tree's to keep.
pub struct Opened {
    pub id: AgentId,
    pub opening: Message,
}

/// A node that already exists outside this session: an agent restored from a
/// stored session (with a live mailbox) or a leftover worktree found on disk
/// (with none).
pub struct Existing {
    pub id: AgentId,
    pub parent: Option<AgentId>,
    pub depth: usize,
    pub brief: String,
    /// The name the caller gave the agent, when one was stored with the
    /// session; the row falls back to a handle derived from the brief.
    pub title: Option<String>,
    pub phase: Phase,
    pub branch: Option<String>,
    /// The revision a worktree was forked at, when the adopting caller knows
    /// one: `None` for a node restored from a session file or found on disk,
    /// neither of which ever stored one, so the sweep keeps the answer it has
    /// always given for it (see [`git::reclaimable`]).
    pub fork: Option<String>,
    pub summary: Option<String>,
    pub leftover: bool,
    pub landed: Option<Landed>,
    /// Whether this agent's result was unread when the workspace stored it.
    /// `false` for a worktree found on disk: a branch set aside on an earlier
    /// run has no parent in this process, so there is no reader and no read to
    /// owe (finding H1).
    pub result_unread: bool,
    pub tx: Option<Sender<AgentMsg>>,
}

/// A cancel is acknowledged quickly — the actor yields, or the run ends. A `⊘`
/// older than this means the acknowledgement will never arrive (the actor's
/// mailbox is dead), and a row that spins forever is worse than an idle one
/// (finding B6).
const STALE_CANCEL: Duration = Duration::from_secs(10);

/// How many finished children a tree keeps before it starts forgetting the
/// oldest ones.
///
/// Everything needs a cap, even a high one (§8.21), and a run's memory had
/// none: `MAX_AGENTS` counts the agents *running* (`agent.rs`), `MAX_DEPTH`
/// bounds depth rather than breadth, and `reap` had one caller, at startup — so
/// a node, a transcript and a `mush-agent-{id}` thread accumulated for every
/// child a session ever spawned, and the file `session_snapshot` writes grew
/// with all of them (finding H16). The window is the *finished* children
/// [`AgentTree::past_history`] may drop; a child that must be kept — an unread
/// result, an unlanded branch — does not spend one of these slots, so it can
/// never push an older, droppable one out of the window.
///
/// **No archive.** The reaped transcript is *gone*, not written anywhere: an
/// archive would be one more lifetime to reason about, and what bounds a stored
/// transcript is the request-side bound rather than a lifetime — every row a
/// save writes is the **bounded view** of its agent's conversation
/// ([`Chat::bounded_transcript`](crate::app::Chat::bounded_transcript)), the
/// trim to the history budget an actor's own list gets. A fold is one road to
/// fitting that budget, not the bound itself: the fold is refused on a window
/// below ≈5.5 k tokens and a finished child is never folded again, and the
/// store no longer depends on it (finding A8). The file's bound is
/// `CHILD_HISTORY × that budget + the root`, and dropping a row drops one
/// child's transcript from the next save (the human's decision, §8.21).
pub const CHILD_HISTORY: usize = 50;

/// How many of the newest children keep their actor thread.
///
/// A thread is the resource, not a node: `mush-agent-{id}` lives until a
/// `Shutdown` arrives, and every finished child used to hold one for the life
/// of the session. The newest few stay warm, so an ordinary nudge — the human
/// typing at the child they just watched finish — costs a message instead of a
/// thread; everything older is parked, node and transcript untouched
/// ([`AgentTree::parkable`], `App::park_history`).
const WARM_CHILDREN: usize = 8;

/// The agents of one conversation, and everything keyed by their ids.
pub struct AgentTree {
    /// Spawn order: the root first, then each agent as it was spawned. Not tree
    /// order — a grandchild spawned before its uncle sits before it here, and
    /// [`Self::rows`] is what turns this into the pre-order the pane paints.
    pub agents: Vec<AgentNode>,
    /// The row the agent pane highlights.
    pub agent_cursor: usize,
    /// The agent whose transcript the chat shows and whose mailbox typing
    /// targets.
    pub focused: AgentId,
    /// Steering handles: one mailbox per agent, keyed by id.
    pub agent_tx: HashMap<AgentId, Sender<AgentMsg>>,
    /// Each running agent's cancellation flag. The HTTP reader polls it, so a
    /// Ctrl-C stops a model call that has not answered yet — the mailbox alone
    /// cannot: the actor is blocked inside the request.
    pub agent_cancel: HashMap<AgentId, Arc<AtomicBool>>,
    /// Each isolated agent's own work, measured on its branch. Refreshed by
    /// events, never computed while painting.
    pub agent_stats: HashMap<AgentId, git::Stat>,
    /// The tree's id counters, shared with the actors. Leftover worktrees are
    /// registered under their own ids, so the next spawn must start above them
    /// or two nodes share an id and every id-keyed lookup hits the wrong one
    /// (finding B1). A value rather than an `Arc<AtomicU64>`: [`Ids`] owns its
    /// own sharing, and knows the agent counter from the job one.
    ids: Ids,
    /// The tree-wide running count, shared with the actors so an agent revived
    /// from a stored session is counted against the ceiling like any other.
    live: Arc<AtomicU64>,
    /// Which conversation the live actor tree belongs to; events tagged with
    /// any other are from an abandoned tree and are ignored.
    conversation: ConversationId,
    /// Every job this tree's agents started, shared with the actors. The tree
    /// holds it for the same two reasons it holds `ids` and `live`: a row reads
    /// its owner's jobs from the one registry (so the badge cannot disagree
    /// with the machine), and quitting kills them through it.
    jobs: Arc<jobs::Registry>,
    /// Each id the tree has forgotten ↦ the id it hung under — kept only while
    /// a surviving row's chain still needs it.
    ///
    /// [`Self::reap`] drops a node whole, so without this a grandchild whose
    /// parent was dropped could never be placed under its still-living
    /// grandparent: the link that says where the forgotten node sat is that
    /// node's own `parent`, and the node is gone. Exactly that one link is
    /// kept, nothing else about the forgotten — and [`Self::prune_forgotten`]
    /// rebuilds the needed set from the surviving rows' own chains, so this map
    /// cannot grow without bound.
    forgotten: HashMap<AgentId, AgentId>,
}

impl AgentTree {
    /// A tree holding just the root agent, wired to that actor's mailbox, id
    /// counter and running count.
    pub fn rooted(root: RootHandle) -> Self {
        Self::with_root(
            ConversationId(root.conversation),
            root.ids.clone(),
            root.live.clone(),
            root.jobs.clone(),
            root.tx,
        )
    }

    /// A tree with one idle root and a live mailbox, for the transition rules'
    /// own tests.
    ///
    /// The receive half is deliberately leaked: a `Sender` whose receiver has
    /// been dropped fails every send, and half the rules here are about what
    /// happens when one does, so the tests need a mailbox that works without
    /// spawning an actor.
    #[cfg(test)]
    pub fn bare() -> Self {
        let (tx, rx) = crossbeam_channel::unbounded::<AgentMsg>();
        std::mem::forget(rx);
        Self::with_root(
            ConversationId(1),
            Ids::default(),
            Arc::new(AtomicU64::new(0)),
            jobs::Registry::bare(),
            tx,
        )
    }

    fn with_root(
        conversation: ConversationId,
        ids: Ids,
        live: Arc<AtomicU64>,
        jobs: Arc<jobs::Registry>,
        tx: Sender<AgentMsg>,
    ) -> Self {
        let mut tree = Self {
            agents: Vec::new(),
            agent_cursor: 0,
            focused: AgentId::ROOT,
            agent_tx: HashMap::from([(AgentId::ROOT, tx)]),
            agent_cancel: HashMap::new(),
            agent_stats: HashMap::new(),
            ids,
            live,
            conversation,
            jobs,
            forgotten: HashMap::new(),
        };
        tree.agents.push(AgentNode {
            id: AgentId::ROOT,
            parent: None,
            depth: 0,
            brief: "you (root agent)".to_string(),
            // The root is at rest until the human sends it something; it is
            // never "busy" just for existing.
            phase: Phase::Idle,
            since: Instant::now(),
            branch: None,
            fork: None,
            summary: None,
            leftover: false,
            title: None,
            // The root has no parent, so there is nobody to read its result.
            result_unread: false,
            landed: None,
            kept: None,
        });
        tree
    }

    /// Which conversation's events this tree accepts.
    pub fn conversation(&self) -> ConversationId {
        self.conversation
    }

    /// Everything an actor revived into this tree needs to join it: the id
    /// counter, the running count and the job registry, in one value so it
    /// cannot be half-joined ([`TreeHandles`]).
    pub fn handles(&self) -> TreeHandles {
        TreeHandles {
            ids: self.ids.clone(),
            live: self.live.clone(),
            jobs: self.jobs.clone(),
        }
    }

    /// The jobs `id` still has running, straight from the registry. Derived on
    /// read, so a count on a row and a list in a footer are one fact rather
    /// than two.
    pub fn live_jobs(&self, id: AgentId) -> Vec<JobView> {
        self.jobs.live_for(id.0)
    }

    /// How many jobs the whole tree has running right now, for the pane title's
    /// machine picture: every parallel worktree builds its own artifacts, so
    /// the number is what says *why* a dozen agents feel slow (finding H8).
    ///
    /// It counts exactly what the rows count — a job is a command that outlived
    /// its tool call, one `⚙` each. It used to sum in the commands a tool call
    /// was still holding, which is one number for something no row can name and
    /// no job id can list: the title said `1 job` over a tree with no job in it.
    pub fn live_job_count(&self) -> usize {
        self.jobs.running()
    }

    /// Whether this agent has work in flight: its own run, or a job of its own.
    ///
    /// The one per-node derivation of the fact. Four places used to spell it —
    /// the reaper's keep, the parker's hold, the bar's `busy` count and `c` on
    /// a row — and they could only ever drift apart. It is read from the
    /// registry, so a run that ended while its `cargo bench` still runs is not
    /// idle on the machine.
    pub fn in_flight(&self, node: &AgentNode) -> bool {
        self.in_flight_with(node, self.live_job_count() > 0)
    }

    /// [`Self::in_flight`] with "is there any job at all" already derived, for
    /// the two walks that ask it once per node.
    ///
    /// The `jobs_live` pre-check is a **cost filter, not a second rule**: with
    /// an empty registry the per-node lookup can only return nothing, so the
    /// filter only saves taking the registry's lock once per node per frame.
    fn in_flight_with(&self, node: &AgentNode, jobs_live: bool) -> bool {
        node.phase.is_busy() || (jobs_live && !self.live_jobs(node.id).is_empty())
    }

    /// Keep the agent counter above `floor`. A leftover worktree or a restored
    /// agent holds an id the counter has never seen, so the next spawn has to
    /// start above it or two nodes share one (finding B1).
    pub fn reserve_agents(&mut self, floor: u64) {
        self.ids.reserve_agents(floor);
    }

    /// A child actor now exists. It is thinking (its parent just started it),
    /// it has no summary of its own yet, and its brief opens its transcript:
    /// the model sees the brief, so the human should too (finding B13). The
    /// opening line is handed back rather than stored: transcripts belong to
    /// the conversation, not to the tree.
    pub fn insert(&mut self, spawn: Spawn) -> Opened {
        let opening = if spawn.brief.trim().is_empty() {
            prompt::BEGIN_TASK.to_string()
        } else {
            spawn.brief.clone()
        };
        self.agent_tx.insert(spawn.id, spawn.cmd);
        self.agents.push(AgentNode {
            id: spawn.id,
            parent: Some(spawn.parent),
            depth: spawn.depth,
            brief: spawn.brief,
            phase: Phase::Thinking,
            since: Instant::now(),
            branch: spawn.branch,
            fork: spawn.fork,
            summary: None,
            leftover: false,
            landed: None,
            // Nothing has swept this agent's worktree yet.
            kept: None,
            title: None,
            // Its run has not produced anything yet: there is no result to read.
            result_unread: false,
        });
        Opened {
            id: spawn.id,
            opening: Message::user(opening),
        }
    }

    /// Adopt a node that already exists: a subagent restored from a stored
    /// session, or a worktree found on disk. Its phase and summary are the
    /// stored ones — nothing here is a transition.
    pub fn register(&mut self, node: Existing) {
        if let Some(tx) = node.tx {
            self.agent_tx.insert(node.id, tx);
        }
        self.agents.push(AgentNode {
            id: node.id,
            parent: node.parent,
            depth: node.depth,
            brief: node.brief,
            title: node.title,
            phase: node.phase,
            since: Instant::now(),
            branch: node.branch,
            fork: node.fork,
            summary: node.summary,
            leftover: node.leftover,
            landed: node.landed,
            // A sweep runs on the next git read, not on registration: a row for
            // a worktree found on disk says where the work is until git has
            // been asked, and mush does not shell out while painting.
            kept: None,
            // The stored file is where this fact survives a restart: a result
            // its parent had not read comes back wearing `✉` (finding H1). A
            // node registered from something other than the session file
            // (`discover_worktrees`) passes `false`, because there is no
            // conversation behind it to have read or not read.
            result_unread: node.result_unread,
        });
    }

    /// Give an agent the name its caller chose. One fact, one home: the row,
    /// the wire roster and the session snapshot all render [`AgentNode::title`]
    /// from the node, so the name lands there and nowhere else.
    pub fn named(&mut self, id: AgentId, title: String) {
        if let Some(node) = self.node_mut(id) {
            node.title = Some(title);
        }
    }

    /// Mush's own sweep took this agent's worktree and branch: `landed` is
    /// which of the two it was — the branch's work is in the base it was forked
    /// from, or the run never committed anything — so the row says where the
    /// work went instead of offering a `git diff` against a branch and a
    /// checkout that are both gone (finding U13, H10).
    ///
    /// The branch goes with the checkout. A name git no longer has is a diff
    /// that cannot work, the refresh stops asking about an id whose work is
    /// settled, and `landed` alone is what `App::worktree_gone` reads before
    /// refusing a nudge that would recreate the reclaimed path as a plain
    /// directory (finding S1). `landed` is stored, so a restart comes back with
    /// the same row rather than reviving an agent whose worktree is gone.
    ///
    /// The stat goes with the branch it described: `agent_stats` holds a
    /// `+3−1` of the *branch's* diff, the row paints it beside the branch name
    /// and the pane title sums every value in the map, so a reclaimed worktree
    /// that kept its entry left the row saying `+3−1` and the title summing a
    /// branch that is gone — the fresh map is installed before the sweep
    /// decides, which is the defect the audit's probe caught (finding D8). One
    /// removal, because the tree owns the map: the row and the title are two
    /// readers of the same key.
    pub fn mark_reclaimed(&mut self, id: AgentId, landed: Landed) {
        if let Some(node) = self.node_mut(id) {
            node.landed = Some(landed);
            node.branch = None;
            node.kept = None;
        }
        self.agent_stats.remove(&id);
    }

    /// What the last reclamation sweep found at this agent's worktree: the reason
    /// it was left alone, or `None` when there was nothing there to hold.
    ///
    /// One answer per node, replaced by the next sweep: the reason is a fact
    /// about git *now*, and a node must not keep yesterday's wording — or keep
    /// saying why a checkout that is no longer there was kept.
    pub fn mark_kept(&mut self, id: AgentId, why: Option<String>) {
        if let Some(node) = self.node_mut(id) {
            node.kept = why;
        }
    }

    /// A run began, possibly one the UI did not ask for (an idle agent woken by
    /// a child's result). The last run's summary belongs to that run, not this
    /// one (finding B14).
    ///
    /// `cancel` is the run's flag when the actor reported it; a run the UI
    /// started optimistically marks the phase first and gets the flag with the
    /// actor's `Running` event, so `None` leaves any previous flag alone.
    pub fn begin(&mut self, id: AgentId, cancel: Option<Arc<AtomicBool>>) {
        if let Some(cancel) = cancel {
            // Keep the run's flag: a Stop must be able to reach a model call
            // that is still waiting, not just the actor's mailbox.
            self.agent_cancel.insert(id, cancel);
        }
        if let Some(node) = self.node_mut(id) {
            node.phase = Phase::Thinking;
            node.since = Instant::now();
            node.summary = None;
            // A new run supersedes the last result — the actor's
            // `note_completion` re-arms delivery for exactly this reason — so
            // the mark that result wore goes with it.
            node.result_unread = false;
            // A landed agent that runs again is not a landed agent: its
            // worktree is gone (which is why the restored node dropped its
            // branch), so the new run happens in the main checkout, and a
            // footer still saying `merged` (or `nothing committed`) would be
            // describing the run before this one while the row shows work in
            // flight (finding P7). What the merge did is in the transcript,
            // where history lives.
            node.landed = None;
            // The same for the sweep's verdict: it described a worktree this
            // run is about to change, and the next read of git will have a new
            // one.
            node.kept = None;
        }
    }

    /// What the agent says it is doing now: a tool call's own label, or the
    /// closing line about its worktree. Only a run in flight can report
    /// activity: a status that arrives after the run's own end (a late or
    /// duplicated commit line) is dropped, so a finished agent is never put
    /// back to work (finding B5).
    ///
    /// A fold is never replaced by a label, and it is not a status being
    /// honoured: the run behind a *parked* fold keeps announcing `edit_file …`,
    /// and those labels must not erase the request the human is waiting for. A
    /// fold ends where it began — its own `Compacting` event, the transcript
    /// replacing `Compact`, or one of the run's own endings — and what the run
    /// was doing is still in the transcript, where every tool call writes an
    /// `⚙` line.
    ///
    /// A `⊘` is refused the same way, for the human's sake rather than the
    /// fold's: `⊘ cancelling…` is their own keystroke's feedback on the row they
    /// are watching, and a label in the actor's hand when a Stop crossed it in
    /// flight must not erase it. Letting the label win would also make the
    /// stale-cancel backstop never fire, because [`Self::expire_cancels`] only
    /// retires a phase still `Cancelling` (finding D10).
    ///
    /// The label lasts until the next label, or until the model's next turn
    /// ([`Self::thinking`]): a tool that has finished is not what the row
    /// should say while the model is being asked again.
    pub fn activity(&mut self, id: AgentId, label: impl Into<String>) {
        if !self.is_busy(id) {
            return;
        }
        if let Some(node) = self.node_mut(id) {
            if node.phase.compacting().is_some() || matches!(node.phase, Phase::Cancelling) {
                return;
            }
            node.phase = Phase::Activity(label.into());
            node.since = Instant::now();
        }
    }

    /// The model's turn is starting: the request fits the window and is about
    /// to go on the wire, so nothing is running locally any more.
    ///
    /// The phase between one tool's label and the next one: before this event
    /// existed, a finished tool's label stayed on the row and in the foot
    /// through the whole model call that followed it, so a `shell` that
    /// had already exited still read as the machine working.
    ///
    /// The guards are [`Self::activity`]'s, each for its own reason: only a run
    /// in flight can report it (a late or duplicated event must not put a
    /// finished agent back to work — finding B5), a fold is never replaced by
    /// it (the run behind a *parked* fold keeps announcing its phases, and the
    /// request the human is waiting for outranks them), and the `⊘` goes the
    /// same way: the cancel the human just asked for outranks the model's next
    /// turn too, and erasing it would leave the stale-cancel backstop nothing
    /// to retire (finding D10). `since` restarts,
    /// so the age the pane paints is the age of *this* request — not of the
    /// tool that finished before it.
    pub fn thinking(&mut self, id: AgentId) {
        if !self.is_busy(id) {
            return;
        }
        if let Some(node) = self.node_mut(id) {
            if node.phase.compacting().is_some() || matches!(node.phase, Phase::Cancelling) {
                return;
            }
            node.phase = Phase::Thinking;
            node.since = Instant::now();
        }
    }

    /// A fold of this agent's conversation: accepted (and parked behind the run
    /// in flight), or on the wire now.
    ///
    /// An accepted fold is visible from rest, which is the whole point (finding
    /// U11): `activity` refuses a status from an agent that is not already
    /// busy, so the one setter that could have carried `compacting…` dropped it
    /// — an agent paying for a summarize request while its row said `✓`.
    ///
    /// `cancel` is the fold's own flag when the fold owns one (an idle
    /// `/compact` has no run to cancel, so this is the only handle a Stop can
    /// reach); `None` leaves the run's flag in place for a fold inside a run.
    pub fn compacting(&mut self, id: AgentId, kind: Compacting, cancel: Option<Arc<AtomicBool>>) {
        if let Some(cancel) = cancel {
            self.agent_cancel.insert(id, cancel);
        }
        if let Some(node) = self.node_mut(id) {
            node.phase = Phase::Compacting(kind);
            node.since = Instant::now();
        }
    }

    /// The fold landed: the conversation it summarized is the one the pane now
    /// shows, and the summary it produced is read where it now lives, in the
    /// transcript.
    ///
    /// `in_run` is whether the fold was part of a run that is still going: that
    /// run wears `thinking…` (the phase between its request and the tool it
    /// names) until it names one, where an idle fold's agent goes back to
    /// `✓ done` with the last reply it produced.
    pub fn compacted(&mut self, id: AgentId, in_run: bool) {
        self.fold_over(id, in_run, Phase::Done);
    }

    /// The fold is over and the transcript is unchanged — the summarize call
    /// failed, returned no summary, or answered something mush could not read
    /// as one. The `compacting…` phase must not outlive the request that
    /// justified it: a failed fold that left the row claiming work forever is
    /// the same lie as a fold nobody can see (finding U11). What went wrong is
    /// the notice the actor emitted, not a `✗` on a row that ran nothing.
    ///
    /// `in_run` is whether the run the fold was part of is still going: it
    /// wears `thinking…` (the phase between a request and the tool it names),
    /// where an idle fold's agent is back at rest.
    pub fn compacting_ended(&mut self, id: AgentId, in_run: bool) {
        self.fold_over(id, in_run, Phase::Idle);
    }

    /// End a fold: `at_rest` is the phase the agent wears when the fold was not
    /// part of a run (`✓ done` for one that landed, `idle` for one that came to
    /// nothing), and a fold still inside its run wears `thinking…` either way.
    ///
    /// One body for both endings, so the two cannot disagree about the run they
    /// were part of, the flag they hand back, or the clock they restart (R2).
    fn fold_over(&mut self, id: AgentId, in_run: bool, at_rest: Phase) {
        if !self.compacting_over(id, in_run) {
            return;
        }
        if let Some(node) = self.node_mut(id) {
            node.phase = if in_run { Phase::Thinking } else { at_rest };
            node.since = Instant::now();
        }
    }

    /// Forget the fold state of `id`, and the flag it owned. Returns whether
    /// there was a fold at all: one that ended *inside* a run leaves that run's
    /// phase — and the flag the run still needs — alone.
    fn compacting_over(&mut self, id: AgentId, in_run: bool) -> bool {
        let was = self
            .node(id)
            .is_some_and(|node| node.phase.compacting().is_some());
        if was && !in_run {
            // A fold from rest owns its flag: nothing else holds it, so it goes
            // when the fold does. A fold inside a run does not own one — the
            // run's lives in the same place, and a run that is still going must
            // stay stoppable.
            self.agent_cancel.remove(&id);
        }
        was
    }

    /// The run finished: `summary` is what it produced, and it always replaces
    /// the previous one — keeping the first summary described a run that ended
    /// long ago (finding B14). An empty reply replaces it with nothing.
    pub fn finish(&mut self, id: AgentId, summary: Option<String>) {
        if let Some(node) = self.node_mut(id) {
            let unread = node.parent.is_some();
            node.phase = Phase::Done;
            node.since = Instant::now();
            node.summary = summary;
            node.result_unread = unread;
        }
        self.agent_cancel.remove(&id);
    }

    /// The run failed: the error is what the human has to read, and it is the
    /// phase until a later run replaces it. A failure is a result like any
    /// other, so a parent that has not read it says so too.
    pub fn fail(&mut self, id: AgentId, error: String) {
        if let Some(node) = self.node_mut(id) {
            let unread = node.parent.is_some();
            node.phase = Phase::Failed(error);
            node.since = Instant::now();
            node.result_unread = unread;
        }
        self.agent_cancel.remove(&id);
    }

    /// A Stop landed: the run produced nothing, and the actor is alive and
    /// resumable. Its own phase, not `Idle` — that a run was interrupted
    /// mid-flight is the fact the human needs.
    pub fn stopped(&mut self, id: AgentId) {
        if let Some(node) = self.node_mut(id) {
            let unread = node.parent.is_some();
            node.phase = Phase::Stopped;
            node.since = Instant::now();
            // A stopped child's line (`#N stopped: …`) still has to be folded
            // into its parent's transcript before the parent knows there is no
            // result coming, so "unread" is the truth about it as well.
            node.result_unread = unread;
        }
        self.agent_cancel.remove(&id);
    }

    /// The actor behind this row is gone with its run in flight: the run never
    /// ended, so no result is coming and no phase the row could paint from its
    /// own last event is the truth.
    ///
    /// Its own phase, not `Failed` and not `Stopped`. A failure is a result the
    /// row's `✗` says was produced, and a stop is a promise — "the actor is alive
    /// and a message resumes it" — which is the one thing an actor that died
    /// cannot keep: the thread is what vanished, and the copy of the
    /// conversation left on screen is where it would have to resume from
    /// (`docs/findings.md` H2, F6).
    ///
    /// A parent is owed a read exactly as it is for a stop, and for the same
    /// reason: the dying thread filed `#N cut off: the run never ended —
    /// nothing was committed` into its parent's books as its last act
    /// (`agent::file_death`), and the parent's fold is what writes that line
    /// into the model's transcript. So "unread" is the truth about the row
    /// until the fold, and it is also what keeps the row and the transcript
    /// alive for it: unmarked, the row is droppable, the next tick's reap
    /// takes it, and the `ForgetChild` the reap sends lands behind the
    /// `ChildDone` in the same mailbox — where the parent's one drain pass
    /// erases the completion before the fold finds it (finding R7).
    pub fn cut_off(&mut self, id: AgentId) {
        if let Some(node) = self.node_mut(id) {
            let unread = node.parent.is_some();
            node.phase = Phase::CutOff;
            node.since = Instant::now();
            node.result_unread = unread;
        }
        self.agent_cancel.remove(&id);
    }

    /// The parent has read this agent's result: the line is in its transcript
    /// now, wherever it came from — a fold at the next message boundary, the
    /// wake-up a napping parent got, or a `wait` that asked for it.
    ///
    /// Only its own actor can say this (it owns the `delivered` set), so this is
    /// only ever called from the event that actor emits, and never as a guess
    /// from the shape of the row (finding H4).
    pub fn result_read(&mut self, id: AgentId) {
        if let Some(node) = self.node_mut(id) {
            node.result_unread = false;
        }
    }

    /// Put a node back at rest: an agent whose mailbox is gone is not running,
    /// whatever its row said.
    pub fn idle(&mut self, id: AgentId) {
        if let Some(node) = self.node_mut(id) {
            node.phase = Phase::Idle;
            node.since = Instant::now();
        }
    }

    /// A Stop was asked for: flip the flag the in-flight model call polls and
    /// leave a Stop in the mailbox for everything else (a parked wait, a shell
    /// command, the next message boundary). Returns whether the run was *cut
    /// off* rather than stopped — a cancel that cannot land is a gone actor, and
    /// the row says so instead of showing work that can never finish
    /// (finding B6). A Stop that lands needs no value of its own: the row's
    /// `⊘ cancelling…` says it, and a Stop on an agent with nothing in flight
    /// leaves the row exactly as it was, so there is nothing to say either way.
    ///
    /// Only a run *in flight* is marked `⊘ cancelling…`. An agent that is
    /// idle, done, failed or already stopped has nothing to cancel: the actor
    /// absorbs the Stop and says nothing, so the mark and the `busy` flag that
    /// comes with it would outlive the act they describe — a row claiming work
    /// that will never happen, until a ten-second timer quietly cleared it
    /// (finding B6). What the actor *does* answer is a Stop on a run it really
    /// has: the run ends and its end-of-run event clears the mark at once.
    ///
    /// A dead mailbox on a run in flight is the one case that is not a stop at
    /// all: the human asked, but there was nobody left to ask, and the row says
    /// `⚠` — the run died where it stood and committed nothing — rather than
    /// `⊘`, whose whole meaning is "the actor is alive and a message resumes
    /// it" (finding H2). `true` is that case, and it tells the caller to tell
    /// the agent's parent, which is waiting for a result that will never come.
    pub fn cancel_requested(&mut self, id: AgentId) -> bool {
        if let Some(flag) = self.agent_cancel.get(&id) {
            flag.store(true, Ordering::SeqCst);
        }
        // The human's own key, and the only road that is (`Stop::Human`): the
        // child's line names the hand, because its parent reads it.
        let heard = self
            .agent_tx
            .get(&id)
            .map(|tx| tx.send(AgentMsg::Stop(Stop::Human)).is_ok())
            .unwrap_or(false);
        // The UI is the one holder of the whole ancestry, so the human's Stop
        // reaches every descendant too — including across a parked or cut-off
        // edge the actor-side cascade cannot cross. Each descendant gets the
        // human's own Stop on its mailbox and its in-flight model call's flag
        // flipped; a send into a dead mailbox is ignored (a cascade never
        // revives anyone, and the rows keep the phase they had).
        for descendant in self.descendants(id) {
            if let Some(flag) = self.agent_cancel.get(&descendant) {
                flag.store(true, Ordering::SeqCst);
            }
            if let Some(tx) = self.agent_tx.get(&descendant) {
                let _ = tx.send(AgentMsg::Stop(Stop::Human));
            }
        }
        let mut cut_off = false;
        if let Some(node) = self.node_mut(id) {
            if node.phase.is_busy() {
                // Say so immediately: the actor may be mid-request, and a row
                // that keeps spinning looks like the Stop was never heard.
                node.phase = if heard {
                    Phase::Cancelling
                } else {
                    // Nothing will ever answer, so the work it was showing can
                    // never finish — and what it *was* is the other thing the
                    // row has to say: it was cut off, not stopped.
                    cut_off = true;
                    Phase::CutOff
                };
                node.since = Instant::now();
            }
            // Otherwise the phase, and its clock, are left exactly as they
            // were: a Stop is not news about an agent that was not working.
        }
        cut_off
    }

    /// Every agent below `id` in the tree, at any depth, in spawn order: the
    /// descendants a human's Stop on `id` must also reach. Walks the painted
    /// parent links, so a row hanging under its nearest surviving ancestor
    /// counts as below it even when the stored chain runs through a forgotten
    /// node.
    fn descendants(&self, id: AgentId) -> Vec<AgentId> {
        let mut below = Vec::new();
        for node in &self.agents {
            if node.id == id {
                continue;
            }
            let mut above = self.painted_parent(node);
            while let Some(ancestor) = above {
                if ancestor == id {
                    below.push(node.id);
                    break;
                }
                if ancestor == AgentId::ROOT {
                    break;
                }
                above = self
                    .node(ancestor)
                    .and_then(|node| self.painted_parent(node));
            }
        }
        below
    }

    /// Retire `⊘` marks whose acknowledgement will never arrive, so a row
    /// cannot spin forever (finding B6). Only a mark on a run in flight can be
    /// here — `cancel_requested` never makes one anywhere else — so this is the
    /// backstop for a run that ended without saying so, not the normal path.
    /// Returns whether anything moved.
    pub fn expire_cancels(&mut self) -> bool {
        let stale: Vec<AgentId> = self
            .agents
            .iter()
            .filter(|node| {
                matches!(node.phase, Phase::Cancelling) && node.since.elapsed() > STALE_CANCEL
            })
            .map(|node| node.id)
            .collect();
        if stale.is_empty() {
            return false;
        }
        for id in stale {
            self.idle(id);
            self.agent_cancel.remove(&id);
        }
        true
    }

    /// A nudge is on its way: the row shows the agent thinking. Returns the
    /// phase it replaced and the clock that phase was running on — the row as it
    /// was — so a delivery that fails can put both back (B10, R66).
    ///
    /// A fold is not replaced by it: the words land after the summarize call,
    /// not instead of it, and a row that started saying `thinking…` while the
    /// fold is still on the wire is the same lie the fold phase exists to stop.
    /// The run the nudge starts announces itself with `Running` when it does
    /// start.
    pub fn nudge(&mut self, id: AgentId) -> Option<Replaced> {
        let previous = self.node(id).map(|node| Replaced {
            phase: node.phase.clone(),
            since: node.since,
        });
        if previous
            .as_ref()
            .is_some_and(|was| was.phase.compacting().is_some())
        {
            return previous;
        }
        if let Some(node) = self.node_mut(id) {
            node.phase = Phase::Thinking;
            node.since = Instant::now();
        }
        previous
    }

    /// The nudge could not be delivered. Put the row back exactly as it was:
    /// leaving a `thinking…` on an agent nothing is running is a lie, and
    /// rewriting it to some other phase loses what the agent had achieved
    /// (finding B10).
    ///
    /// The clock is part of "exactly as it was": [`Self::nudge`] started a new
    /// one for the phase it showed, and the phase alone is not the row — a
    /// `waiting on results 4m` written back without its `since` reads `0s`, as
    /// if the agent had just begun to wait (refactor R66).
    pub fn nudge_failed(&mut self, id: AgentId, was: Option<Replaced>) {
        if let (Some(node), Some(was)) = (self.node_mut(id), was) {
            node.phase = was.phase;
            node.since = was.since;
        }
    }

    /// The finished children past the history window: the nodes, transcripts
    /// and stored rows the tree may drop, oldest first.
    ///
    /// The window counts the children it is *allowed* to drop, not the children
    /// that exist: an agent whose result nobody has read does not spend one of
    /// the [`CHILD_HISTORY`] slots, so it cannot push an older, droppable child
    /// out of the window and make a run's memory look bounded when it is not.
    ///
    /// Oldest first, so what survives is the newest window: a run that spawned
    /// fifty-one children loses its first row and keeps numbers 2..=51, a gap
    /// at the *end* of the history where it reads as history. Reaping from the
    /// middle — whichever node happened to become eligible first — would leave
    /// the same count with holes in it, and a hole is the one shape a row list
    /// cannot explain.
    ///
    /// Nothing kept hangs under any of these rows ([`Self::reapable`]), so a row
    /// that goes never takes a reader with it. Its own eligible children do
    /// stay — a node does not inherit its parent's age — and a link to a parent
    /// that is not in the tree hangs under the row's nearest surviving ancestor
    /// ([`Self::rows`]), so a forgotten parent can never hide a child. What this
    /// window drops is the *link*, never the row: the memory
    /// ([`Self::forgotten`]) is what lets a surviving row keep its place.
    pub fn past_history(&self) -> Vec<AgentId> {
        let jobs_live = self.live_job_count() > 0;
        // One walk for the whole question "is anything below this node owed
        // something", rather than a scan per candidate (finding R29).
        let kept_above = self.kept_above(jobs_live);
        let mut eligible: Vec<AgentId> = self
            .agents
            .iter()
            .filter(|node| self.reapable(node, &kept_above, jobs_live))
            .map(|node| node.id)
            .collect();
        // The vector is spawn order, oldest first, so the oldest `over` of them
        // are exactly the ones the window is over: what is left in it after the
        // truncation is the list of children to drop.
        let over = eligible.len().saturating_sub(CHILD_HISTORY);
        eligible.truncate(over);
        eligible
    }

    /// Whether the history window may forget this node — the whole predicate,
    /// in one place, because a wrong `true` here is a transcript nobody can
    /// open again and there is no archive to fall back on (§8.21).
    ///
    /// Everything it asks is "can news still arrive here", and ineligible is
    /// always the safe answer. The rules split in two, which is what the two
    /// halves of the test below are:
    ///
    /// 1. nothing about *this* node needs it: [`Self::kept`] — not the root, not
    ///    the agent whose transcript the human is reading ([`Self::focused`]),
    ///    not a run in flight, not a job of its own that a `Shutdown` would
    ///    kill, not a result its parent's model has not been handed (`✉`, the
    ///    `wait`/fold protocol, finding H4), and not an isolated agent whose
    ///    work was never landed — the row is the only thing that names
    ///    `mush/<id>`;
    /// 2. nothing *below* it is owed anything: nothing it hangs over is kept
    ///    ([`Self::kept_above`]) — a napping agent's node is where its
    ///    children's completions fold in, and a descendant wearing `✉` is news
    ///    this node's transcript is the only place to read.
    ///
    /// A leftover worktree found on disk needs no rule of its own: it is
    /// isolated by construction (`branch` set, `landed` unset), so rule 1 keeps
    /// it and its row.
    fn reapable(&self, node: &AgentNode, kept_above: &HashSet<AgentId>, jobs_live: bool) -> bool {
        !self.kept(node, jobs_live) && !kept_above.contains(&node.id)
    }

    /// Whether the window must keep this node for its own sake: the six rules of
    /// [`Self::reapable`], in the one place either window reads them, because a
    /// wrong `false` here is a transcript nobody can open again and there is no
    /// archive to fall back on (§8.21).
    ///
    /// Everything it asks is "can news still arrive here", and kept is always
    /// the safe answer: the root and the agent whose transcript the human is
    /// reading ([`Self::focused`], whose pane a reap would blank); work in
    /// flight, which has a result coming ([`Self::in_flight`]) — a job of its
    /// own included, which a `Shutdown` would kill (`kill_owned`,
    /// `agent::absorb`); a result its parent's model
    /// has not been handed (`✉`, [`Self::result_read`], finding H4); and an
    /// isolated agent whose work was never landed, whose row is the only thing
    /// that names `mush/<id>` — a branch a human may still have to look at.
    ///
    /// Exempting the unlanded is safe to be conservative about: a sibling patch
    /// bounds worktrees at `MAX_WORKTREES = 70`, *above* this window, precisely
    /// so that a spawn can never be refused for want of a slot (§8.21); the row
    /// is planted on the worktree, not the other way round.
    fn kept(&self, node: &AgentNode, jobs_live: bool) -> bool {
        node.id == AgentId::ROOT
            || node.id == self.focused
            || self.in_flight_with(node, jobs_live)
            || node.result_unread
            || (node.branch.is_some() && node.landed.is_none())
    }

    /// Every node with something *kept* below it, at any depth: the ancestors of
    /// the nodes [`Self::kept`] refuses, derived in one walk up the parent links
    /// from each of them.
    ///
    /// The subtree and not just the direct children, because a row is the whole
    /// of what a parent is: a napping agent's node is where its children's
    /// completions fold, a parent still wearing `✉` is owed a read, and an
    /// isolated branch under it is work nobody has landed. Forgetting an
    /// ancestor of any of those leaves a report with no reader — a completion
    /// notifies a mailbox that no longer exists — and a row whose reader cannot
    /// ever fold it in. Nor does a node inherit safety from its parent: what is
    /// kept below is kept *up*, which is why this is the ancestors rather than
    /// the descendants.
    fn kept_above(&self, jobs_live: bool) -> HashSet<AgentId> {
        let mut above: HashSet<AgentId> = HashSet::new();
        for node in self.agents.iter().filter(|node| self.kept(node, jobs_live)) {
            // The root has no parent, and `kept` names it only so that no
            // caller has to ask twice; the walk below is a no-op for it.
            let mut at = node.parent;
            while let Some(id) = at {
                // An ancestor already marked has its own ancestors marked too:
                // this is what keeps the walk linear in the tree rather than in
                // the number of kept nodes.
                if !above.insert(id) {
                    break;
                }
                at = self.node(id).and_then(|node| node.parent);
            }
        }
        above
    }

    /// The children whose actor thread is no longer worth keeping, oldest
    /// first: the ones `App::park_history` may send a `Shutdown` to.
    ///
    /// Ranks are counted over the children in spawn order, oldest first, so
    /// "the newest [`WARM_CHILDREN`]" is a promise about the rows a human has
    /// just been watching — the child they are most likely to nudge. Past the
    /// [`CHILD_HISTORY`] window the read mark stops mattering as well: the node
    /// and the transcript keep the result either way, and the next message wakes
    /// the actor back into it.
    ///
    /// One condition is about not *losing* anything, and it yields to no age
    /// however far outside a window a child is:
    ///
    /// - **children.** A parent is a *reader*: its transcript is where its
    ///   children's completions fold, and its mailbox is the channel they
    ///   travel on (a child clones its parent's mailbox at spawn). Parking it
    ///   would drop those reports on the floor, and a revived parent could not
    ///   get them back — its children hold the mailbox the old actor had. So the
    ///   *leaf* is the unit of parking, which is also where the threads are: a
    ///   wide tree of fifty children has one parent.
    ///
    /// That one rule is also what keeps a napping agent's thread: a leaf has no
    /// descendants, so "nothing kept below it" — the second half of the history
    /// window's predicate — needs no second copy here. The pane the human is
    /// reading is kept warm as well ([`Self::may_park`]), one thread that costs
    /// nothing and is the one about to be typed at.
    pub fn parkable(&self) -> Vec<AgentId> {
        // Every node that is some child's reader, in one pass: whether a
        // candidate is a leaf is asked of each one, and a scan per candidate
        // would make one frame quadratic in the size of the history the window
        // just capped.
        let readers: HashSet<AgentId> = self.agents.iter().filter_map(|node| node.parent).collect();
        // The registry with nothing running — the ordinary state of a finished
        // tree — cannot hold a job for any of these children, so the per-
        // candidate lookup is only worth its lock when there is something to
        // find. (This is asked on every frame.)
        let jobs_live = self.live_job_count() > 0;
        let children: Vec<&AgentNode> = self
            .agents
            .iter()
            .filter(|node| node.parent.is_some())
            .collect();
        // A rank counted from the oldest child, so `len - N` is the first of the
        // newest N: the warm window and the reap window are one arithmetic.
        let warm = children.len().saturating_sub(WARM_CHILDREN);
        let window = children.len().saturating_sub(CHILD_HISTORY);
        children
            .iter()
            .enumerate()
            .filter(|(rank, node)| {
                *rank < warm && self.may_park(*rank < window, node, &readers, jobs_live)
            })
            .map(|(_, node)| node.id)
            .collect()
    }

    /// Whether one child's thread may be parked: at rest, alone, and — unless it
    /// is past the reap window — done being listened to. See [`Self::parkable`]
    /// for why each of these exists.
    fn may_park(
        &self,
        past_window: bool,
        node: &AgentNode,
        readers: &HashSet<AgentId>,
        jobs_live: bool,
    ) -> bool {
        // Inside the window, an unread result is what a nudge is *for*: the
        // child keeps its thread until its parent's model has been handed the
        // line. Past the window the result is a fact on the node and a line in
        // the transcript like any other, and a message brings the actor back to
        // it.
        let result_read = !node.result_unread || past_window;
        // The one agent whose thread is never reclaimed: the pane the human is
        // reading is the child they are most likely to type at this moment, and
        // this window runs on a tick — a phase can be one message stale, so a
        // park could otherwise cancel the very run those words just started.
        // The reaper excludes it for the same reason (`Self::kept`).
        let focused = node.id == self.focused;
        !focused
            && !self.in_flight_with(node, jobs_live)
            && !readers.contains(&node.id)
            && result_read
    }

    /// Drop nodes that are gone — a leftover whose worktree no longer exists,
    /// an agent the history window forgot — and everything keyed by their ids.
    /// The focus and the cursor are put back on a node that is really there:
    /// reaping used to leave them on a ghost, so the pane stayed titled
    /// `agent #4` while typing reported that the agent was gone (finding B11).
    ///
    /// The link each dropped node hung under is remembered ([`Self::forgotten`])
    /// for exactly as long as a surviving row's chain walks through it, so a
    /// grandchild can still hang under the grandparent the tree kept.
    ///
    /// The cursor is a *node*, not the index it sat at: [`Self::past_history`]
    /// drops the oldest rows, which are the rows *above* the cursor, so a cursor
    /// held by index silently slides onto a different agent with no keystroke —
    /// 51 finished children, ten `j`s and a reap moved it from `#10` to `#11`
    /// (finding D7). The id the cursor named before the retain is the thing to
    /// point it back at ([`Self::point_cursor_at`]), and the clamp in
    /// [`Self::repair_focus`] is only for the case that agent went too.
    pub fn reap(&mut self, gone: &[AgentId]) {
        if gone.is_empty() {
            return;
        }
        let named = self.cursor_id();
        // The link each dropped node hung under, captured before the retain:
        // the nodes are gone after it, and a surviving row whose chain runs
        // through one of them needs the link to land on a row
        // ([`Self::nearest_surviving_ancestor`]).
        let dropped: Vec<(AgentId, Option<AgentId>)> = self
            .agents
            .iter()
            .filter(|node| gone.contains(&node.id))
            .map(|node| (node.id, node.parent))
            .collect();
        self.agents.retain(|node| !gone.contains(&node.id));
        for (id, parent) in dropped {
            if let Some(parent) = parent {
                self.forgotten.insert(id, parent);
            }
        }
        // Only the links a surviving row's chain still walks are worth keeping:
        // this is a road to a row, not an archive of everything dropped.
        self.prune_forgotten();
        for id in gone {
            // Dropping the last sender ends the actor: an idle agent whose
            // mailbox is gone has nothing left to wait for.
            self.agent_tx.remove(id);
            self.agent_cancel.remove(id);
            self.agent_stats.remove(id);
        }
        // Point the cursor back at the agent it named, whenever that agent is
        // still here; the clamp is the fallback for a cursor whose agent went
        // with the reap, not the rule.
        if !named.is_some_and(|id| self.point_cursor_at(id)) {
            self.repair_focus();
        }
    }

    /// Keep only the forgotten links a surviving row's chain still walks
    /// through, so [`Self::forgotten`] cannot grow with every id the window has
    /// ever dropped.
    ///
    /// Rebuilt, not trimmed: the ids to keep are exactly the ones some
    /// surviving node's dangling chain passes through, walked the way
    /// [`Self::nearest_surviving_ancestor`] walks it — and bounded the same way,
    /// so a stored link that points back up its own line cannot make this a
    /// hung frame either.
    fn prune_forgotten(&mut self) {
        let mut needed: HashSet<AgentId> = HashSet::new();
        for node in &self.agents {
            let mut link = node.parent;
            for _ in 0..=self.agents.len() {
                let Some(id) = link else { break };
                if self.has(id) {
                    break;
                }
                let Some(parent) = self.forgotten.get(&id).copied() else {
                    break;
                };
                needed.insert(id);
                link = Some(parent);
            }
        }
        self.forgotten.retain(|id, _| needed.contains(id));
    }

    /// Point the focus and the cursor at nodes that exist.
    pub fn repair_focus(&mut self) {
        if !self.has(self.focused) {
            self.focused = AgentId::ROOT;
        }
        self.agent_cursor = self.agent_cursor.min(self.row_count().saturating_sub(1));
    }

    /// The tree's rows, in the order the pane paints them: pre-order over the
    /// *painted* parent links ([`Self::painted_parent`]), so every child sits
    /// directly under its parent — above that parent's later siblings — and its
    /// own children under it (finding U4).
    ///
    /// Derived on read rather than stored beside `agents`: that vector is spawn
    /// order (it is the order things happened, and the order a stored session
    /// keeps), and a second copy of "the order" is one more thing that can
    /// disagree with the tree the human is looking at. The root is the only
    /// seed — it is the one node [`Self::painted_parent`] answers `None` for —
    /// and every other row hangs under its nearest surviving ancestor, in spawn
    /// order among that ancestor's children. A broken link therefore neither
    /// hides an agent nor puts a second top-level actor beside the root.
    ///
    /// The walk marks a node painted by its *place* in `agents`, never by its
    /// id: a stored session can hold two rows of one id (the restore's refusal
    /// is C9's door), and keying this by id made the second one vanish from the
    /// screen while the cursor could still be walked onto its row — the pane
    /// then indexed a row it never painted (D2). Every node is painted exactly
    /// once, whatever two of them share.
    pub fn rows(&self) -> Vec<&AgentNode> {
        let mut rows = Vec::with_capacity(self.agents.len());
        let mut seen = vec![false; self.agents.len()];
        for (index, node) in self.agents.iter().enumerate() {
            if self.painted_parent(node).is_none() {
                self.grow(index, &mut rows, &mut seen);
            }
        }
        // A link that pointed back up its own line (which nothing here can
        // build) would leave part of the tree unreachable, and a missing row is
        // an agent the human cannot see: whatever the walk missed is taken in
        // storage order. Every node is therefore painted exactly once.
        for (index, node) in self.agents.iter().enumerate() {
            if !seen[index] {
                rows.push(node);
            }
        }
        rows
    }

    /// The number of rows the pane paints: exactly [`Self::rows`]'s length, and
    /// the only bound the cursor is held to.
    ///
    /// One spelling, because the cursor names a row the pane can index: the
    /// storage length and the painted length were two answers to one question,
    /// and two nodes of one id made them differ — the pane painted two rows and
    /// the cursor could name a third (D2).
    fn row_count(&self) -> usize {
        self.rows().len()
    }

    /// The row this node hangs under in the painted tree: the nearest ancestor
    /// the tree still holds, and the root when none of the node's own do.
    ///
    /// The root itself is the one actor with nothing to hang under, so it is
    /// the one node [`Self::rows`] seeds its walk with.
    fn painted_parent(&self, node: &AgentNode) -> Option<AgentId> {
        if node.id == AgentId::ROOT {
            return None;
        }
        Some(
            self.nearest_surviving_ancestor(node)
                .unwrap_or(AgentId::ROOT),
        )
    }

    /// The nearest ancestor of this node that is still in the tree: the stored
    /// parent when the tree holds it, and otherwise the parent *of* the ids the
    /// window forgot, walked through [`Self::forgotten`] until a link lands on
    /// a row.
    ///
    /// `None` when the walk runs out of links — a stored session's dangling
    /// chain with nothing remembered of it — which [`Self::painted_parent`]
    /// answers by handing the row to the root.
    fn nearest_surviving_ancestor(&self, node: &AgentNode) -> Option<AgentId> {
        let mut link = node.parent;
        // A chain of ancestors cannot be longer than the tree it walks; a
        // stored session can hold a link that points back up its own line
        // (nothing here builds one), and the bound is what makes that cost a
        // wrong row, not a hung frame.
        for _ in 0..=self.agents.len() {
            let id = link?;
            if self.has(id) {
                return Some(id);
            }
            link = self.forgotten.get(&id).copied();
        }
        None
    }

    /// Whether this node's parent is *gone*: `parent` names an id the tree no
    /// longer holds, so the stored link points at nothing while the row hangs
    /// under its nearest surviving ancestor ([`Self::painted_parent`]).
    ///
    /// This is the fact the row's `⚮` says (`AgentRow::parent_gone`,
    /// `ui::agent_line`), and the mark and the row's dim ink are the two halves
    /// of it: the row is placed where the tree can still reach — under its
    /// nearest surviving ancestor, at that ancestor's depth plus one, in its
    /// chronological place among that ancestor's children — so the nesting the
    /// order paints is a nesting that really exists, and this flag says the
    /// stored link behind the row is not the one it wears.
    ///
    /// `parent` being `None` is deliberately not this fact: the root and a
    /// leftover worktree found on disk never had a parent in this tree, so
    /// there is no link to have lost. Neither is a parent the tree *does*
    /// hold, the root included: `#2` under `#0` is a root child, not an
    /// orphan. The history window is the live road into this state
    /// ([`Self::past_history`]: it drops the oldest children and a node does
    /// not inherit its parent's age), and a restart reads the same state
    /// straight out of a session file whose rows name a parent it does not
    /// have (`App::vet_stored_agents`); the row is where it has to be said.
    pub fn parent_gone(&self, node: &AgentNode) -> bool {
        node.parent.is_some_and(|parent| !self.has(parent))
    }

    /// The depth this node's row is *painted* at: zero for the root, the one
    /// row with no parent to hang under, and one more than its painted parent's
    /// otherwise. A row whose stored parent the tree no longer holds hangs
    /// under its nearest surviving ancestor ([`Self::painted_parent`]), so a
    /// leftover worktree and a forgotten row whose nearest survivor is the root
    /// both answer 1.
    ///
    /// [`AgentNode::depth`] is where the agent was *spawned*, and it stays that
    /// because the actor's system prompt and the spawn limit read it
    /// (`agent.rs`). But [`Self::rows`] orders the rows by the painted chain, so
    /// the indent has to be derived from that chain too: an orphan that kept its
    /// stored depth was painted five columns in over a `#1` row that was not on
    /// screen (finding D9).
    ///
    /// The walk is up the same links [`Self::rows`] orders by, and spawn depth
    /// is bounded by `MAX_DEPTH = 3`, so asking this per row is cheap; the
    /// bound below is for a stored link that points back up its own line, which
    /// nothing here builds.
    pub fn painted_depth(&self, node: &AgentNode) -> usize {
        let mut depth = 0;
        let mut at = self.painted_parent(node);
        for _ in 0..self.agents.len() {
            match at {
                None => break,
                Some(id) => {
                    depth += 1;
                    at = self.node(id).and_then(|parent| self.painted_parent(parent));
                }
            }
        }
        depth
    }

    /// `agents[index]` and then its subtree, in spawn order among siblings —
    /// the order a later brother appears after the earlier one's whole family.
    ///
    /// The subtree is the *painted* one: a candidate is grown here when its
    /// painted parent ([`Self::painted_parent`]) is this node, so a row whose
    /// stored parent the window forgot rides its nearest surviving ancestor's
    /// family instead of falling to the end of the pane behind the root's
    /// younger children.
    ///
    /// Recursion and cycles are cut by *place*, not by id: a node already
    /// painted is skipped wherever it is reached from, and two nodes that share
    /// an id are two rows.
    fn grow<'a>(&'a self, index: usize, rows: &mut Vec<&'a AgentNode>, seen: &mut [bool]) {
        if seen[index] {
            return;
        }
        seen[index] = true;
        let node = &self.agents[index];
        rows.push(node);
        for (child, candidate) in self.agents.iter().enumerate() {
            if self.painted_parent(candidate) == Some(node.id) {
                self.grow(child, rows, seen);
            }
        }
    }

    /// Whether any agent in the tree is working. Derived from the phases, never
    /// stored: a cached flag is one more thing that can disagree with the rows
    /// it is drawn from (finding B5).
    pub fn busy(&self) -> bool {
        self.agents.iter().any(|node| node.phase.is_busy())
    }

    /// Who is doing what, one bucket per agent.
    ///
    /// The pane title reads these, and they are derived from the phases every
    /// frame: a count is a fact like any other, and the title that counted
    /// agents napping on their children as "running" was reading the wrong
    /// fact (finding U2).
    ///
    /// Each agent lands in at most one bucket, so nothing is counted twice for
    /// having children. A run being cancelled counts as working: the actor has
    /// not yielded and the work really is in flight (its row wears `⊘` and says
    /// `cancelling…`). A run parked in a `wait` does not: it is in flight and
    /// is *waiting*, which is the distinction the row draws as `⧗` and the
    /// words `waiting on results 3s` (findings U7, U14) — a title that counted
    /// it as working put the same lie one line above the row that was fixed.
    pub fn roster(&self) -> Roster {
        let busy = self.busy_counts();
        let mut roster = Roster::default();
        for node in &self.agents {
            if node.phase.waiting().is_some() {
                // Before `is_busy`, which is true of this phase too.
                roster.waiting += 1;
            } else if node.phase.is_busy() {
                roster.working += 1;
            } else if self.napping_with(node.id, &busy) {
                // At rest with work out: §5.5's napping orchestrator, whose own
                // row wears its resting glyph over its children's running
                // rows. Counted here and *nowhere else* — counting
                // it as working as well is exactly what the title did wrong
                // (U2), and a stop or a failure is not a reason to say it waits
                // for nothing (U12: the mailbox is just as alive).
                roster.waiting += 1;
            }
        }
        roster
    }

    /// The per-parent count of children whose run is in flight, derived in one
    /// walk. [`crate::app::App::attach_agents`] builds this map once and looks
    /// every node up in it, and the title's `M waiting` and [`Self::napping`]
    /// read the same entries. A derivation, not a stored fact, dropped with the
    /// frame (finding R29).
    pub fn busy_counts(&self) -> HashMap<AgentId, usize> {
        let mut busy: HashMap<AgentId, usize> = HashMap::new();
        for node in &self.agents {
            if let (Some(parent), true) = (node.parent, node.phase.is_busy()) {
                *busy.entry(parent).or_insert(0) += 1;
            }
        }
        busy
    }

    /// Whether this agent is at rest with work still out — §5.5's napping
    /// orchestrator: it ended (or stopped, or failed) its turn while children
    /// run, and a completion will fold in and start a fresh run.
    ///
    /// The one predicate the title's `waiting` bucket and the bar's sentence
    /// read, because a stopped or failed agent's mailbox is exactly as alive as
    /// an idle one's: the child's completion folds in and wakes it all the same,
    /// so the title saying `0 waiting` while the bar promises `the root resumes
    /// as they finish` was one fact derived two ways (finding U12).
    pub fn napping(&self, id: AgentId) -> bool {
        self.napping_with(id, &self.busy_counts())
    }

    /// [`Self::napping`] against a `busy` map already derived: one predicate,
    /// whether the frame passes the map it built or a single call scans for its
    /// own (finding R29).
    fn napping_with(&self, id: AgentId, busy: &HashMap<AgentId, usize>) -> bool {
        self.node(id)
            .is_some_and(|node| !node.phase.is_busy() && busy.get(&id).copied().unwrap_or(0) > 0)
    }

    /// The children of `id` whose results it has not read, in tree order.
    ///
    /// The same fact the children's own rows wear as `✉`, read from the other
    /// end: the child's mark says *which* result is unread, and this says who is
    /// owed a read — which is the question a human arrives with ("did #2 see
    /// #6?"), and the only half of it that survives a short pane showing a
    /// window of a big tree (finding H4). Derived from the nodes on every call,
    /// so the two ends cannot disagree.
    pub fn unread_children(&self, id: AgentId) -> Vec<AgentId> {
        self.agents
            .iter()
            .filter(|node| node.parent == Some(id) && node.result_unread)
            .map(|node| node.id)
            .collect()
    }

    /// Show one agent's transcript, if it is in the tree.
    pub fn focus(&mut self, id: AgentId) -> bool {
        if !self.has(id) {
            return false;
        }
        self.focused = id;
        true
    }

    /// Focus the agent under the cursor, returning it.
    pub fn focus_cursor(&mut self) -> Option<AgentId> {
        // Through the *painted* rows, not the storage vector: a child sits under
        // its parent, so the two orders differ and `Enter` must focus the row
        // the human is pointing at (finding U4).
        let id = self.cursor_id()?;
        self.focused = id;
        Some(id)
    }

    /// Point the tree cursor at one agent's row, if the tree has one, so a
    /// caller that holds an id rather than a keystroke can act on the row the
    /// human would. Returns whether the agent is in the tree; a caller that
    /// then focuses the cursor (`focus_cursor`) focuses exactly the agent
    /// `Enter` on its row would (M3's `focus`).
    pub fn point_cursor_at(&mut self, id: AgentId) -> bool {
        match self.rows().iter().position(|node| node.id == id) {
            Some(index) => {
                self.agent_cursor = index;
                true
            }
            None => false,
        }
    }

    /// The id of the row under the cursor: the one place a cursor position is
    /// turned into an agent. Every caller that asks "which row is selected"
    /// comes through here, so the row painted with the highlight and the agent
    /// a key acts on cannot be two different rows (finding U4).
    pub fn cursor_id(&self) -> Option<AgentId> {
        self.rows().get(self.cursor()).map(|node| node.id)
    }

    /// Move the tree cursor one row, without leaving the tree. Rows are the
    /// painted ones: `j`/`k` walk the tree the human sees, not the order the
    /// agents happened to be spawned in (finding U4).
    pub fn move_cursor(&mut self, delta: i64) {
        // The bound is the rows the pane painted, and a cursor left past them
        // is walked back onto the last row before it moves: the storage length
        // is not the pane's answer any more (D2).
        let rows = self.row_count();
        self.agent_cursor = self.agent_cursor.min(rows.saturating_sub(1));
        if delta > 0 {
            if self.agent_cursor + 1 < rows {
                self.agent_cursor += 1;
            }
        } else {
            self.agent_cursor = self.agent_cursor.saturating_sub(1);
        }
    }

    pub fn cursor_top(&mut self) {
        self.agent_cursor = 0;
    }

    pub fn cursor_bottom(&mut self) {
        // The last row the pane painted, not the last node in storage: the two
        // are one number because `rows` paints every node, and the cursor names
        // the row the pane can index at the bottom (D2).
        self.agent_cursor = self.row_count().saturating_sub(1);
    }

    /// The row the agent pane paints as selected.
    pub fn cursor(&self) -> usize {
        // Clamped by the rows the pane painted — the length of the vector it
        // indexes — so the row painted as selected and the row a key acts on
        // are the same row, whatever state the tree was handed (D2).
        self.agent_cursor.min(self.row_count().saturating_sub(1))
    }

    /// Whether `id` is in the tree: the question [`Self::node`] also answers.
    pub fn has(&self, id: AgentId) -> bool {
        self.node(id).is_some()
    }

    pub fn node(&self, id: AgentId) -> Option<&AgentNode> {
        self.agents.iter().find(|node| node.id == id)
    }

    fn node_mut(&mut self, id: AgentId) -> Option<&mut AgentNode> {
        self.agents.iter_mut().find(|node| node.id == id)
    }

    fn is_busy(&self, id: AgentId) -> bool {
        self.node(id)
            .map(|node| node.phase.is_busy())
            .unwrap_or(false)
    }

    /// When the tool call this agent's own phase says it is running began, or
    /// `None` for every other phase: the moment [`Self::activity`] last set
    /// the phase, which is the instant the row beside the pane ages from too
    /// (`phase_detail`).
    ///
    /// The compact log's in-flight row wears this age ([`super::Chat`]), and
    /// the fact is *already here* — the row's own `⚙ shell cargo test
    /// 4s` and the pane's `… 4s` are one clock, not two. Only
    /// [`Phase::Activity`] answers: a thought, a fold, a wait that is really
    /// parked elsewhere and every ending are not a call running, and a status
    /// the tree refused ([`Self::activity`]'s guards) leaves the phase it
    /// refused to replace, which is exactly right for the same reason.
    pub fn call_started_at(&self, id: AgentId) -> Option<Instant> {
        let node = self.node(id)?;
        matches!(node.phase, Phase::Activity(_)).then_some(node.since)
    }

    /// Age a node, so the tests that assert a rendered age do not have to wait.
    #[cfg(test)]
    pub fn age(&mut self, id: AgentId, by: Duration) {
        if let Some(node) = self.node_mut(id) {
            node.since = Instant::now() - by;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossbeam_channel::Receiver;

    /// A child with a live mailbox (the receive half is kept alive by the
    /// caller), so the rules about a mailbox that is really there can be told
    /// apart from the ones about a mailbox that is not.
    fn child(tree: &mut AgentTree, id: u64) -> (Opened, Receiver<AgentMsg>) {
        let (tx, rx) = crossbeam_channel::unbounded::<AgentMsg>();
        let opened = tree.insert(Spawn {
            id: AgentId(id),
            parent: AgentId::ROOT,
            brief: "lexer".to_string(),
            depth: 1,
            branch: None,
            fork: None,
            cmd: tx,
        });
        (opened, rx)
    }

    /// A child of `parent`, so a test can build a tree whose spawn order is not
    /// its tree order.
    fn spawn(tree: &mut AgentTree, id: u64, parent: u64, depth: usize) -> Receiver<AgentMsg> {
        let (tx, rx) = crossbeam_channel::unbounded::<AgentMsg>();
        tree.insert(Spawn {
            id: AgentId(id),
            parent: AgentId(parent),
            brief: format!("#{id}"),
            depth,
            branch: None,
            fork: None,
            cmd: tx,
        });
        rx
    }

    fn leftover(id: u64) -> Existing {
        Existing {
            id: AgentId(id),
            parent: None,
            depth: 1,
            brief: "leftover worktree".to_string(),
            title: None,
            phase: Phase::Done,
            branch: Some(format!("mush/{id}")),
            fork: None,
            summary: Some("found on startup".to_string()),
            leftover: true,
            landed: None,
            result_unread: false,
            tx: None,
        }
    }

    /// A child is work in flight: thinking, with no result of its own, and its
    /// brief as the opening line of its transcript (finding B13).
    #[test]
    fn an_inserted_child_is_thinking_with_its_brief_as_the_opening_line() {
        let mut tree = AgentTree::bare();
        let (opened, _rx) = child(&mut tree, 1);
        let id = opened.id;

        let node = tree.node(id).unwrap();
        assert_eq!(node.phase, Phase::Thinking);
        assert_eq!(node.parent, Some(AgentId::ROOT));
        assert_eq!(node.depth, 1);
        assert!(!node.leftover);
        assert_eq!(node.summary, None);
        // The brief is the opening line of the child's transcript, and it is
        // handed to the conversation rather than stored here (finding B13).
        assert_eq!(opened.opening.role, "user");
        assert_eq!(opened.opening.text(), "lexer");
        assert!(tree.busy());
    }

    /// A wait is a different fact from work, and it is derived from the label
    /// the actor wrote — the tool's own name, so a rename cannot leave this
    /// behind (finding U7).
    #[test]
    fn a_parked_run_knows_what_it_is_waiting_on() {
        for phase in [
            Phase::Thinking,
            Phase::Idle,
            Phase::Done,
            Phase::Stopped,
            Phase::Cancelling,
            Phase::Failed("no route".to_string()),
            Phase::Activity("edit_file src/a.rs".to_string()),
            // A label that merely *starts* like a tool name is not a tool.
            Phase::Activity("wait_agent".to_string()),
        ] {
            assert_eq!(phase.waiting(), None, "{phase:?} is not a wait");
        }

        // The actor's label is the tool name plus its summarized arguments,
        // which are empty for a wait with none — hence the trailing space.
        assert_eq!(
            Phase::Activity("wait ".to_string()).waiting(),
            Some(jobs::Waited)
        );
    }

    /// What a run is doing, in the row's own words: the one derivation the row
    /// and the transcript's foot both read (`screen::phase_detail` adds the age,
    /// `chat` adds the dot beat). At rest there is nothing to say, and no words
    /// carry a trailing `…` for the foot's dots to double.
    #[test]
    fn a_phase_says_what_it_is_doing_in_words() {
        assert_eq!(Phase::Thinking.words().as_deref(), Some("thinking"));
        assert_eq!(
            Phase::Activity("shell cargo test".to_string())
                .words()
                .as_deref(),
            Some("shell cargo test")
        );
        // A run parked in a `wait` names what it waits on, from the same
        // [`Phase::waiting`] the glyph reads.
        assert_eq!(
            Phase::Activity("wait ".to_string()).words().as_deref(),
            Some("waiting on results")
        );
        // The actor's label can end in the space a missing argument leaves or
        // in the `…` `summarize_args` cut a long command with: neither is a
        // word, and the foot's dots would make the second two ellipses.
        assert_eq!(
            Phase::Activity("shell cargo …".to_string())
                .words()
                .as_deref(),
            Some("shell cargo")
        );
        // A label with no words keeps the one generic word `doing` falls back
        // to, so the foot never paints a bare dot.
        assert_eq!(
            Phase::Activity(String::new()).words().as_deref(),
            Some("working")
        );
        // A fold's sentence loses its own ellipsis for the same reason.
        assert_eq!(
            Phase::Compacting(Compacting::Parked).words().as_deref(),
            Some("folding at the next step")
        );
        assert_eq!(
            Phase::Compacting(Compacting::Requested).words().as_deref(),
            Some("compacting")
        );
        assert_eq!(
            Phase::Compacting(Compacting::NearlyFull).words().as_deref(),
            Some("context nearly full — compacting")
        );
        assert_eq!(Phase::Cancelling.words().as_deref(), Some("cancelling"));

        // At rest there is nothing to say: what these carry is a result, a
        // summary or a failure, and the row's own detail owns those.
        for phase in [
            Phase::Idle,
            Phase::Done,
            Phase::Failed("no route".to_string()),
            Phase::Stopped,
            Phase::CutOff,
        ] {
            assert_eq!(phase.words(), None, "{phase:?} is at rest");
        }
    }

    /// A fold is a phase of its own, and the words that describe it are one
    /// derivation — the row, the footer, the bar and the transcript's foot read
    /// `compacting()`, so none of them can call the same fold something else
    /// (finding U11). Pinned here because the whole point of a state nobody
    /// could see is that a later edit can drop it without a test noticing.
    #[test]
    fn a_fold_is_a_phase_with_words_of_its_own() {
        // The three kinds of fold are told apart, and none of them borrows the
        // words of a run: `working…`/`thinking…` is what the actor is doing
        // instead of folding.
        let kinds = [
            (Compacting::Parked, "folding at the next step…"),
            (Compacting::Requested, "compacting…"),
            (Compacting::NearlyFull, "context nearly full — compacting…"),
        ];
        for (kind, words) in kinds {
            assert_eq!(Phase::Compacting(kind).compacting(), Some(kind));
            assert_eq!(kind.words(), words);
            assert!(
                words.contains(kind.verb()),
                "{kind:?}'s sentence has to say what it is doing: {words:?}"
            );
            assert!(
                Phase::Compacting(kind).is_busy(),
                "a fold is work in flight, not a nap: {kind:?}"
            );
        }
        // Every word is about folding, and the three are three answers.
        let spellings: Vec<&str> = kinds.iter().map(|(kind, _)| kind.words()).collect();
        let mut unique = spellings.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), 3, "a fold's three states are three sentences");
        for words in spellings {
            assert!(
                words.contains("compact") || words.contains("fold"),
                "{words}"
            );
        }

        // No other phase claims to be a fold, and a parked fold is not a wait:
        // a status line that merely says "compacting" is still a status line.
        for phase in [
            Phase::Idle,
            Phase::Thinking,
            Phase::Done,
            Phase::Stopped,
            Phase::Cancelling,
            Phase::Failed("no route".to_string()),
            Phase::Activity("edit_file src/a.rs".to_string()),
            Phase::Activity("compacting…".to_string()),
        ] {
            assert_eq!(phase.compacting(), None, "{phase:?} is not a fold");
            assert_eq!(phase.waiting(), None, "{phase:?} is not a wait");
        }
    }

    /// A phase has one name for every reader: the roster's machine name
    /// ([`Phase::label`]) and the form that fits on the quit line
    /// ([`Phase::doing`]) differ for exactly one phase — the tool label, whose
    /// own name the bar has room for — so no surface can call the same phase
    /// two things (refactor R22).
    ///
    /// The collapse this ends: `doing` used to answer `idle` for `Stopped`,
    /// `Done` and `Failed`, so the quit line named a stopped agent that still
    /// owned a running job as `#0 idle + 1 job` (findings §6).
    #[test]
    fn a_phase_has_one_name_for_every_reader() {
        for phase in [
            Phase::Idle,
            Phase::Thinking,
            Phase::Compacting(Compacting::Requested),
            Phase::Cancelling,
            Phase::Stopped,
            Phase::CutOff,
            Phase::Done,
            Phase::Failed("no route".to_string()),
        ] {
            assert_eq!(phase.doing(), phase.label(), "{phase:?}");
        }
        let edit = Phase::Activity("edit_file src/lib.rs".to_string());
        assert_eq!(
            edit.label(),
            "working",
            "the roster carries the machine name"
        );
        assert_eq!(edit.doing(), "edit_file", "the bar carries the tool's own");
        // A label with no words in it is still a word: nothing may read `#0 `.
        assert_eq!(Phase::Activity(String::new()).doing(), "working");
        // A run parked in a `wait` answers `waiting` on every surface with one
        // word for it: the roster's machine name, the quit line's word and the
        // transcript's foot all read the fact the row's `⧗` draws, rather than
        // the tool's odd name (`wait`) — findings U7/U14, refactor R22.
        let parked = Phase::Activity("wait ".to_string());
        assert_eq!(parked.label(), "waiting");
        assert_eq!(parked.doing(), "waiting");
    }

    /// A fold from rest is visible — the hole `activity` could not fill, because
    /// it refuses a status line from an agent that is not already busy — and it
    /// leaves the row when it ends, whichever way it ends (finding U11).
    #[test]
    fn a_fold_from_rest_is_visible_and_leaves_when_it_ends() {
        let mut tree = AgentTree::bare();
        let flag = Arc::new(AtomicBool::new(false));
        tree.finish(AgentId::ROOT, Some("the last reply".to_string()));

        tree.compacting(AgentId::ROOT, Compacting::Requested, Some(flag.clone()));
        assert_eq!(
            tree.node(AgentId::ROOT).unwrap().phase,
            Phase::Compacting(Compacting::Requested),
            "an idle agent's fold is on its row"
        );
        assert!(tree.busy(), "and it counts as work while it runs");
        assert_eq!(
            tree.roster().working,
            1,
            "the pane title counts it as working, like the row says"
        );
        // The handle is where a Stop looks: an idle fold has no run's flag.
        assert!(tree.agent_cancel.contains_key(&AgentId::ROOT));

        // A status that arrives while it folds (a tool label from the run
        // behind a parked one, a late line) does not erase it.
        tree.activity(AgentId::ROOT, "edit_file src/a.rs");
        assert_eq!(
            tree.node(AgentId::ROOT).unwrap().phase,
            Phase::Compacting(Compacting::Requested),
            "the fold is what the human asked for; a label does not replace it"
        );

        // It landed: the row is a finished thing again, and the flag is gone
        // with it.
        tree.compacted(AgentId::ROOT, false);
        assert_eq!(tree.node(AgentId::ROOT).unwrap().phase, Phase::Done);
        assert!(!tree.busy());
        assert!(
            !tree.agent_cancel.contains_key(&AgentId::ROOT),
            "a fold that landed leaves no cancelled-looking flag behind"
        );
    }

    /// A fold that came to nothing cannot leave `compacting…` on the row: a
    /// failed fold is the notice's to report, and a fold that was stopped is a
    /// stop — neither is an agent that is still folding (finding U11).
    #[test]
    fn a_fold_that_failed_or_was_stopped_stops_claiming_to_be_one() {
        let mut tree = AgentTree::bare();
        tree.compacting(AgentId::ROOT, Compacting::Requested, None);
        tree.compacting_ended(AgentId::ROOT, false);
        assert_eq!(
            tree.node(AgentId::ROOT).unwrap().phase,
            Phase::Idle,
            "nothing is in flight, so nothing claims to be"
        );

        // The same inside a run: the run wears `thinking…`, not a fold.
        tree.compacting(AgentId::ROOT, Compacting::NearlyFull, None);
        tree.compacting_ended(AgentId::ROOT, true);
        assert_eq!(tree.node(AgentId::ROOT).unwrap().phase, Phase::Thinking);

        // An event that arrives after the fold already ended changes nothing:
        // the run it belonged to keeps whatever phase it has.
        tree.activity(AgentId::ROOT, "shell cargo test");
        tree.compacting_ended(AgentId::ROOT, false);
        assert_eq!(
            tree.node(AgentId::ROOT).unwrap().phase,
            Phase::Activity("shell cargo test".to_string()),
            "a fold that is over does not blank a run that is not"
        );
    }

    /// A fold is not replaced by the labels of the run around it — those are
    /// the labels that used to hide it — and it is not replaced by a stray one
    /// either. What ends it is its own end, or the run's.
    #[test]
    fn a_fold_is_not_replaced_by_the_labels_of_the_run_around_it() {
        let mut tree = AgentTree::bare();
        tree.begin(AgentId::ROOT, None);
        tree.compacting(AgentId::ROOT, Compacting::Parked, None);
        tree.activity(AgentId::ROOT, "edit_file src/a.rs");
        assert_eq!(
            tree.node(AgentId::ROOT).unwrap().phase,
            Phase::Compacting(Compacting::Parked),
            "the request the human is waiting for outranks a tool label"
        );

        // It fires: the summarize call is on the wire, which is the same fold
        // said more precisely, and a label still does not erase it.
        tree.compacting(AgentId::ROOT, Compacting::Requested, None);
        tree.activity(AgentId::ROOT, "edit_file src/b.rs");
        assert_eq!(
            tree.node(AgentId::ROOT).unwrap().phase,
            Phase::Compacting(Compacting::Requested)
        );

        // The run ending is a different fact, and it does end it: the row is
        // about the agent, so a completed run stops showing a fold it finished
        // with.
        tree.finish(AgentId::ROOT, Some("the run's reply".to_string()));
        assert_eq!(tree.node(AgentId::ROOT).unwrap().phase, Phase::Done);
    }

    /// A node carrying a brief, so the title derived from it can be read.
    fn titled(brief: &str) -> String {
        let mut tree = AgentTree::bare();
        let (tx, _rx) = crossbeam_channel::unbounded::<AgentMsg>();
        let opened = tree.insert(Spawn {
            id: AgentId(1),
            parent: AgentId::ROOT,
            brief: brief.to_string(),
            depth: 1,
            branch: None,
            fork: None,
            cmd: tx,
        });
        tree.node(opened.id).expect("the node was inserted").title()
    }

    /// An agent is not a bare number: its title is the artifact its brief
    /// names, or the first word that says anything about the task (finding
    /// U6). The two briefs below are identical for their first twenty columns
    /// and name two different files.
    #[test]
    fn a_title_is_derived_from_the_brief() {
        assert_eq!(
            titled("create a file called deep.txt containing exactly: deep work"),
            "deep.txt"
        );
        assert_eq!(
            titled("create a file called wide.txt containing exactly: wide work"),
            "wide.txt"
        );
        assert_eq!(
            titled("edit crates/mush/src/ui.rs so the rows fit"),
            "crates/mush/src/ui.rs"
        );

        // No path: the first word that is not filler.
        assert_eq!(titled("build a lexer for the config format"), "lexer");
        assert_eq!(
            titled("you must delegate the lexer work to a subagent"),
            "lexer"
        );
        assert_eq!(titled("write the token table"), "token");

        // Nothing but filler falls back to the first word; a brief with no
        // words has no title rather than a wrong one.
        assert_eq!(titled("the a of"), "the");
        assert_eq!(titled(""), "");

        // A handle, not a sentence: a title is bounded, and a path keeps its
        // head, which is the part that names the directory.
        let long = titled("edit src/very/deep/directory/structure/file.rs now");
        assert!(long.chars().count() <= TITLE_COLUMNS, "{long}");
        assert!(long.starts_with("src/very/"), "{long}");
    }

    /// `busy` is derived, never stored, so it cannot disagree with the rows it
    /// is drawn from (finding B5).
    #[test]
    fn busy_is_derived_from_the_phases() {
        let mut tree = AgentTree::bare();
        assert!(!tree.busy(), "an idle root is not work");

        let (opened, _rx) = child(&mut tree, 1);
        let id = opened.id;
        assert!(tree.busy());

        tree.finish(id, Some("done".to_string()));
        assert!(!tree.busy(), "a finished run is at rest");

        tree.fail(id, "no route to host".to_string());
        assert!(!tree.busy(), "a failed run is at rest too");

        tree.begin(id, None);
        assert!(tree.busy());

        tree.stopped(id);
        assert!(!tree.busy(), "and a stopped one");
    }

    /// The title's counts are derived from the phases, and no agent is in two
    /// buckets: a parent napping on a working child is waiting, never also
    /// working (finding U2).
    #[test]
    fn the_roster_buckets_each_agent_once() {
        let mut tree = AgentTree::bare();
        assert_eq!(tree.roster(), Roster::default(), "nothing is happening yet");

        // One child, working, under an idle root.
        let (opened, _rx) = child(&mut tree, 1);
        assert_eq!(
            tree.roster(),
            Roster {
                working: 1,
                waiting: 1
            },
            "the working child, and the root napping on it"
        );

        // The child's run ends with a grandchild of its own working: the child
        // naps on it (a node waits for its own children, never its
        // grandchildren's), and the root — whose own child is done — is in no
        // bucket at all.
        tree.finish(opened.id, Some("spawned #2".to_string()));
        let (tx, _rx2) = crossbeam_channel::unbounded::<AgentMsg>();
        let grandchild = tree.insert(Spawn {
            id: AgentId(2),
            parent: AgentId(1),
            brief: "deep.txt".to_string(),
            depth: 2,
            branch: None,
            fork: None,
            cmd: tx,
        });
        assert_eq!(
            tree.roster(),
            Roster {
                working: 1,
                waiting: 1
            },
            "the grandchild works and its parent naps"
        );

        // A stopped agent waits for nothing, so it is in no bucket: its own
        // `⊘` row is where that fact lives.
        tree.stopped(grandchild.id);
        assert_eq!(tree.roster(), Roster::default());
    }

    /// Rows come out in tree order, not in the order the agents were spawned
    /// (finding U4).
    #[test]
    fn rows_are_pre_order_over_the_parent_links() {
        let mut tree = AgentTree::bare();
        // Spawn order that is deliberately not tree order: the root's second
        // child exists before the first child's own child does.
        let _a = spawn(&mut tree, 1, 0, 1);
        let _b = spawn(&mut tree, 2, 0, 1);
        let _c = spawn(&mut tree, 3, 1, 2); // spawned by #1
        let _d = spawn(&mut tree, 4, 3, 3); // spawned by #3

        let ids: Vec<u64> = tree.rows().iter().map(|node| node.id.0).collect();
        assert_eq!(
            ids,
            vec![0, 1, 3, 4, 2],
            "a child under its parent, above its parent's later brothers"
        );

        // The cursor indexes the painted rows, so it lands on the agent the
        // human is pointing at — not on whatever spawn order holds there.
        tree.move_cursor(1);
        tree.move_cursor(1);
        assert_eq!(tree.cursor_id(), Some(AgentId(3)));
        tree.cursor_bottom();
        assert_eq!(tree.cursor_id(), Some(AgentId(2)), "`G` is the last row");
        tree.cursor_top();
        assert_eq!(tree.focus_cursor(), Some(AgentId::ROOT), "`g` is the root");
        tree.cursor_bottom();
        assert_eq!(tree.focus_cursor(), Some(AgentId(2)));
    }

    /// Every agent is painted exactly once, even one whose parent is not in the
    /// tree: a row that cannot be reached would be an agent the human cannot
    /// see (finding U4).
    #[test]
    fn every_agent_is_painted_once_even_without_its_parent() {
        let mut tree = AgentTree::bare();
        let _child = spawn(&mut tree, 1, 0, 1);
        tree.register(leftover(2));
        // A child whose parent is gone: #3 hangs under #9, which is not here.
        let _orphan = spawn(&mut tree, 3, 9, 2);

        let ids: Vec<u64> = tree.rows().iter().map(|node| node.id.0).collect();
        assert_eq!(ids, vec![0, 1, 2, 3]);
        assert_eq!(tree.rows().len(), tree.agents.len());
    }

    /// The fact the row's `⚮` reads: a node whose parent id the tree does not
    /// hold. `None` is a different fact — the root and a leftover never had a
    /// parent here — and a parent that *is* in the tree, the root included, is
    /// a parent like any other. Staged the way the history window makes it: a
    /// reaped parent whose child is still in the tree, with the stored depth
    /// untouched and the painted one under the root.
    #[test]
    fn a_reaped_parent_is_a_parent_gone() {
        let mut tree = AgentTree::bare();
        let _root_child = spawn(&mut tree, 1, 0, 1);
        let _probe = spawn(&mut tree, 2, 1, 2);
        let _other_child = spawn(&mut tree, 4, 0, 1);
        tree.register(leftover(3));

        {
            let root = tree.node(AgentId::ROOT).unwrap();
            let child = tree.node(AgentId(1)).unwrap();
            let probe = tree.node(AgentId(2)).unwrap();
            let leftover = tree.node(AgentId(3)).unwrap();
            assert!(!tree.parent_gone(root), "the root has no parent to lose");
            assert!(
                !tree.parent_gone(child),
                "#1 hangs under the root, which is in the tree"
            );
            assert!(!tree.parent_gone(probe), "#2's parent is in the tree");
            assert!(
                !tree.parent_gone(leftover),
                "a leftover was registered with no parent at all"
            );
        }

        // The window's own road: the parent goes, the probe stays.
        tree.reap(&[AgentId(1)]);

        let probe = tree.node(AgentId(2)).unwrap();
        let other = tree.node(AgentId(4)).unwrap();
        assert!(
            tree.parent_gone(probe),
            "the tree forgot #1, so #2's parent is gone"
        );
        assert!(
            !tree.parent_gone(other),
            "a reap around it does not mark a root child"
        );
        assert_eq!(probe.depth, 2, "the stored depth is where it was spawned");
        assert_eq!(
            tree.painted_depth(probe),
            1,
            "and the row hangs under the root, its nearest surviving ancestor"
        );
    }

    /// The rule the painted order and the painted indent both read: a row whose
    /// stored parent the tree has forgotten hangs under its *nearest surviving
    /// ancestor* — the stored parent when the tree holds it, otherwise the
    /// parent of the ids the window forgot, walked until a link lands on a row
    /// — and never at a second top level beside the root.
    #[test]
    fn a_row_whose_parent_is_gone_hangs_under_its_nearest_surviving_ancestor() {
        // The nested case: root → #1 → #2 → #3, and the window forgets #3's
        // own parent #2 — not its grandparent #1. #3 must land under #1, two
        // levels in, and not under the root.
        let mut tree = AgentTree::bare();
        let _one = spawn(&mut tree, 1, 0, 1);
        let _two = spawn(&mut tree, 2, 1, 2);
        let _three = spawn(&mut tree, 3, 2, 3);
        tree.reap(&[AgentId(2)]);

        let ids: Vec<u64> = tree.rows().iter().map(|node| node.id.0).collect();
        assert_eq!(
            ids,
            vec![0, 1, 3],
            "#3 stays under #1, the nearest ancestor the tree still holds"
        );
        let three = tree.node(AgentId(3)).unwrap();
        assert!(tree.parent_gone(three), "#3's own stored parent is gone");
        assert_eq!(tree.painted_depth(three), 2, "one level in under #1");
        assert_eq!(three.depth, 3, "the stored depth is where it was spawned");

        // The flat case: #2's parent is a root child the window forgot, so
        // its nearest surviving ancestor is the root and the row is a root
        // child — depth 1, wearing the mark.
        let mut tree = AgentTree::bare();
        let _child = spawn(&mut tree, 1, 0, 1);
        let _probe = spawn(&mut tree, 2, 1, 2);
        tree.reap(&[AgentId(1)]);

        let ids: Vec<u64> = tree.rows().iter().map(|node| node.id.0).collect();
        assert_eq!(ids, vec![0, 2]);
        let probe = tree.node(AgentId(2)).unwrap();
        assert!(tree.parent_gone(probe));
        assert_eq!(
            tree.painted_depth(probe),
            1,
            "the root is its nearest surviving ancestor"
        );
        assert_eq!(probe.depth, 2, "the stored depth is where it was spawned");

        // A leftover worktree and a dangling link are not the same fact, and
        // they hang in the same place: the root. The leftover never had a
        // parent in this tree (`parent_gone` false, no `⚮`); #4's stored
        // parent #9 was never in the tree at all, so the link dangles and the
        // row is marked.
        let mut tree = AgentTree::bare();
        let _root_child = spawn(&mut tree, 1, 0, 1);
        tree.register(leftover(3));
        let _dangling = spawn(&mut tree, 4, 9, 2);

        let painted: Vec<(u64, usize)> = tree
            .rows()
            .iter()
            .map(|node| (node.id.0, tree.painted_depth(node)))
            .collect();
        assert_eq!(
            painted,
            vec![(0, 0), (1, 1), (3, 1), (4, 1)],
            "a leftover and a dangling link both hang under the root"
        );
        assert!(
            !tree.parent_gone(tree.node(AgentId(3)).unwrap()),
            "a leftover never had a parent here to lose"
        );
        assert!(
            tree.parent_gone(tree.node(AgentId(4)).unwrap()),
            "#4's stored parent was never in the tree"
        );
    }

    /// The human's own pane: three forgotten parents with their surviving
    /// children, and the root's younger children behind them. Every forgotten
    /// row hangs under its nearest surviving ancestor — the root — in spawn
    /// order among the root's children, so the block keeps its chronological
    /// place *before* the younger children instead of falling to the end of
    /// the pane.
    #[test]
    fn a_forgotten_family_keeps_its_chronological_place_among_the_root_children() {
        let mut tree = AgentTree::bare();
        // Spawn order, which is not tree order: the three forgotten parents
        // come first, their children in between, the root's younger children
        // last. The mailboxes are kept for the test's span, the way
        // `reaping_keeps_the_cursor_on_the_agent_it_named` keeps its own.
        let _mailboxes: Vec<_> = [
            (99u64, 0u64, 1usize),
            (100, 0, 1),
            (101, 0, 1),
            (103, 99, 2),
            (104, 99, 2),
            (105, 100, 2),
            (106, 100, 2),
            (107, 101, 2),
            (108, 100, 2),
            (109, 100, 2),
            (110, 107, 3),
            (111, 0, 1),
            (149, 0, 1),
            (150, 0, 1),
            (151, 0, 1),
            (152, 0, 1),
            (153, 0, 1),
        ]
        .into_iter()
        .map(|(id, parent, depth)| spawn(&mut tree, id, parent, depth))
        .collect();

        tree.reap(&[AgentId(99), AgentId(100), AgentId(101)]);

        let rows = tree.rows();
        let ids: Vec<u64> = rows.iter().map(|node| node.id.0).collect();
        assert_eq!(
            ids,
            vec![0, 103, 104, 105, 106, 107, 110, 108, 109, 111, 149, 150, 151, 152, 153],
            "the forgotten family is behind the root, before the younger children"
        );
        let depths: Vec<usize> = rows.iter().map(|node| tree.painted_depth(node)).collect();
        assert_eq!(
            depths,
            vec![0, 1, 1, 1, 1, 1, 2, 1, 1, 1, 1, 1, 1, 1, 1],
            "#110 rides #107's row; every other forgotten row is a root child"
        );
        let marked: Vec<u64> = rows
            .iter()
            .filter(|node| tree.parent_gone(node))
            .map(|node| node.id.0)
            .collect();
        assert_eq!(
            marked,
            vec![103, 104, 105, 106, 107, 108, 109],
            "the rows whose stored parent the window forgot, and only those: \
             #110's own parent #107 is still a row, so it wears no mark"
        );
    }

    /// Two nodes of one id are two rows: the walk is keyed by a node's place in
    /// `agents`, never by its id, so a duplicate cannot silently vanish from the
    /// screen while the cursor still walks onto its row (D2). The bound the
    /// cursor is held to is that painted length itself — one spelling, which is
    /// also the vector the pane indexes.
    #[test]
    fn rows_paints_every_node_even_when_two_share_an_id() {
        let mut tree = AgentTree::bare();
        let _first = spawn(&mut tree, 2, 0, 1);
        let _second = spawn(&mut tree, 2, 0, 1);

        let ids: Vec<u64> = tree.rows().iter().map(|node| node.id.0).collect();
        assert_eq!(
            ids,
            vec![0, 2, 2],
            "the root, then both twins in storage order"
        );
        assert_eq!(tree.rows().len(), tree.agents.len());

        tree.cursor_bottom();
        assert_eq!(tree.cursor(), 2, "the cursor names the last painted row");
        assert_eq!(tree.cursor_id(), Some(AgentId(2)));

        // And a cursor left past the rows by anything at all reads as the last
        // row that exists, never as an index the pane cannot take.
        tree.agent_cursor = 9;
        assert_eq!(tree.cursor(), 2);
    }

    /// A status that arrives after the run ended must not put a finished agent
    /// back to work (finding B5).
    #[test]
    fn a_status_after_the_run_ended_is_ignored() {
        let mut tree = AgentTree::bare();
        let (opened, _rx) = child(&mut tree, 1);
        let id = opened.id;

        tree.activity(id, "edit_file src/lex.rs");
        assert_eq!(
            tree.node(id).unwrap().phase,
            Phase::Activity("edit_file src/lex.rs".to_string()),
            "a running agent's activity is what it is doing"
        );

        tree.finish(id, Some("did the work".to_string()));
        tree.activity(id, "committed abc123 on mush/1");
        assert_eq!(
            tree.node(id).unwrap().phase,
            Phase::Done,
            "a late status must not restart a finished agent"
        );

        // The same for a failure, and for an agent that never ran: only work in
        // flight can report activity.
        tree.begin(id, None);
        tree.fail(id, "no route to host".to_string());
        tree.activity(id, "retrying");
        assert_eq!(
            tree.node(id).unwrap().phase,
            Phase::Failed("no route to host".to_string())
        );
        tree.activity(AgentId::ROOT, "reading the tree");
        assert_eq!(tree.node(AgentId::ROOT).unwrap().phase, Phase::Idle);
    }

    /// The model's next turn is a phase of its own: it replaces the finished
    /// tool's label, restarts the age so the row's clock is *this* request's,
    /// and is refused wherever a status is — a parked fold outranks it, and an
    /// agent at rest is not put back to work (finding B5).
    #[test]
    fn a_thinking_event_moves_a_running_row_and_nothing_else() {
        let mut tree = AgentTree::bare();
        let (opened, _rx) = child(&mut tree, 1);
        let id = opened.id;

        // A tool named itself a minute and a half ago: the age the row paints
        // is the tool's, and the next request must not inherit it.
        tree.activity(id, "shell cargo test");
        tree.age(id, Duration::from_secs(90));
        tree.thinking(id);
        assert_eq!(tree.node(id).unwrap().phase, Phase::Thinking);
        assert_eq!(
            tree.node(id).unwrap().phase.words().as_deref(),
            Some("thinking"),
            "the row and the foot read this through `words`"
        );
        // The row was aged 90 s and `thinking` restarts the clock, so a clock
        // that was not restarted reads the whole age. 5 s is the guard: it
        // tolerates a scheduler stall between the call and this reading — the
        // reading itself measured 14 µs with twelve busy loops on top of the
        // box's own load 25 — and stays 18x below the age it must beat.
        assert!(
            tree.node(id).unwrap().since.elapsed() < Duration::from_secs(5),
            "the age is this request's, not the finished tool's"
        );

        // A parked fold is what the human is waiting for; the run behind it
        // keeps announcing its phases, and none of them may erase it.
        tree.compacting(id, Compacting::Parked, None);
        tree.thinking(id);
        assert_eq!(
            tree.node(id).unwrap().phase,
            Phase::Compacting(Compacting::Parked),
            "the request the human is waiting for outranks the run's own phases"
        );

        // A finished run is not put back to work, and neither is one that never
        // ran: only work in flight can report a model call.
        tree.finish(id, Some("did the work".to_string()));
        tree.thinking(id);
        assert_eq!(tree.node(id).unwrap().phase, Phase::Done);
        tree.thinking(AgentId::ROOT);
        assert_eq!(tree.node(AgentId::ROOT).unwrap().phase, Phase::Idle);
    }

    /// The row describes the run that just ended, not the first one forever:
    /// `begin` clears the summary, `finish` always replaces it (finding B14).
    #[test]
    fn begin_clears_the_summary_and_finish_always_replaces_it() {
        let mut tree = AgentTree::bare();

        tree.finish(AgentId::ROOT, Some("first result".to_string()));
        assert_eq!(
            tree.node(AgentId::ROOT).unwrap().summary.as_deref(),
            Some("first result")
        );

        tree.begin(AgentId::ROOT, None);
        assert_eq!(
            tree.node(AgentId::ROOT).unwrap().summary,
            None,
            "the last run's summary belongs to that run"
        );

        tree.finish(AgentId::ROOT, Some("second result".to_string()));
        assert_eq!(
            tree.node(AgentId::ROOT).unwrap().summary.as_deref(),
            Some("second result")
        );

        // Even an empty reply replaces it: nothing about the previous run
        // survives into the row.
        tree.begin(AgentId::ROOT, None);
        tree.finish(AgentId::ROOT, None);
        assert_eq!(tree.node(AgentId::ROOT).unwrap().summary, None);
    }

    /// A nudge that cannot be delivered puts the row back exactly as it was —
    /// phase *and* clock: a phase written back without its `since` is the same
    /// row freshly restarted, so a row that said `waiting on results 4m` came
    /// back saying `0s` (finding B10, refactor R66).
    #[test]
    fn a_nudge_that_cannot_be_delivered_restores_the_previous_phase_and_its_clock() {
        let mut tree = AgentTree::bare();
        let (opened, _rx) = child(&mut tree, 1);
        let id = opened.id;
        tree.finish(id, Some("did the work".to_string()));
        // The row has been at rest for four minutes: the clock is part of what
        // the row says, and a failed nudge must not restart it.
        tree.age(id, Duration::from_secs(240));
        // The actor is gone: its mailbox went with it, so the nudge cannot land.
        tree.agent_tx.remove(&id);

        let was = tree.nudge(id);
        assert_eq!(
            tree.node(id).unwrap().phase,
            Phase::Thinking,
            "a nudge on its way shows immediately"
        );
        // The same shape with a longer age: 240 s is what a clock that was not
        // restarted reads, 5 s is the guard (the reading measured 1.5 µs under
        // the twelve busy loops), and the 48x between them is the margin.
        assert!(
            tree.node(id).unwrap().since.elapsed() < Duration::from_secs(5),
            "and the clock it shows is the nudge's"
        );

        tree.nudge_failed(id, was);
        let node = tree.node(id).unwrap();
        assert_eq!(node.phase, Phase::Done, "the ✓ is not rewritten");
        assert!(
            node.since.elapsed() >= Duration::from_secs(240),
            "nor is its clock reset: the row came back as `0s` where it said `4m`: {:?}",
            node.since.elapsed()
        );
        assert_eq!(
            node.summary.as_deref(),
            Some("did the work"),
            "nor is what the agent produced"
        );
    }

    /// A leftover worktree holds an id this session never allocated, so the
    /// counter has to be raised above it or the next spawn hands a live child
    /// an id a leftover already holds (finding B1).
    #[test]
    fn a_leftover_id_raises_the_floor_so_a_fresh_child_cannot_collide() {
        let mut tree = AgentTree::bare();
        tree.register(leftover(7));

        let node = tree.node(AgentId(7)).expect("the leftover is registered");
        assert!(node.leftover);
        assert_eq!(node.phase, Phase::Done, "the commit says how it ended");
        assert_eq!(node.summary.as_deref(), Some("found on startup"));

        assert!(
            tree.handles().ids.agents_floor() < 8,
            "registering a node does not move the counter"
        );
        tree.reserve_agents(8);
        assert!(tree.handles().ids.agents_floor() >= 8);
        assert_ne!(
            tree.handles().ids.next_agent(),
            Some(AgentId(7)),
            "the next spawn must not reuse the leftover's id"
        );
    }

    /// Reaping a node takes the focus and the cursor off it, and everything
    /// keyed by its id with it (finding B11).
    #[test]
    fn reaping_never_leaves_the_focus_or_the_cursor_on_a_removed_node() {
        let mut tree = AgentTree::bare();
        let (kept, _kept_rx) = child(&mut tree, 1);
        let (gone, _gone_rx) = child(&mut tree, 2);
        let (kept, gone) = (kept.id, gone.id);
        tree.agent_stats.insert(gone, git::Stat::default());
        tree.focus(gone);
        tree.cursor_bottom();

        tree.reap(&[gone]);

        assert!(!tree.has(gone), "the node is gone");
        assert!(tree.has(kept), "and only that node");
        assert_eq!(
            tree.focused,
            AgentId::ROOT,
            "the focus cannot stay on a ghost"
        );
        assert_eq!(tree.cursor(), tree.agents.len().saturating_sub(1));
        assert!(!tree.agent_tx.contains_key(&gone));
        assert!(!tree.agent_stats.contains_key(&gone));
    }

    /// The cursor names an agent, not a row index: [`AgentTree::past_history`]
    /// drops the *oldest* rows — the ones above the cursor — so a reap that kept
    /// the index would silently move the selection to a different agent with no
    /// keystroke (finding D7).
    ///
    /// The audit's probe: fifty-one finished children, ten `j`s and a reap read
    /// `cursor index=10 before=Some(AgentId(10)) after=Some(AgentId(11))`.
    #[test]
    fn reaping_keeps_the_cursor_on_the_agent_it_named() {
        let mut tree = AgentTree::bare();
        let _mailboxes: Vec<_> = (1..=51).map(|id| finished(&mut tree, id)).collect();
        for _ in 0..10 {
            tree.move_cursor(1);
        }
        let before = tree.cursor_id();
        assert_eq!(before, Some(AgentId(10)), "ten rows down from the root");

        let gone = tree.past_history();
        assert_eq!(gone, vec![AgentId(1)], "the row above the cursor goes");
        tree.reap(&gone);

        assert_eq!(
            tree.cursor_id(),
            before,
            "the cursor still names the agent it named: before={before:?} after={:?}",
            tree.cursor_id()
        );
    }

    /// A reclaimed worktree's stat described a branch that no longer exists:
    /// the row kept painting `+3−1` and the pane title kept summing it, because
    /// the stat stayed in `agent_stats` after [`AgentTree::mark_reclaimed`]
    /// cleared the branch (finding D8).
    ///
    /// The audit's probe — a fresh stat map installed before the sweep decides,
    /// so the worktree the same `adopt_git` reclaims leaves its figure behind —
    /// read `["│   ✓ #1 port  mush/1 +3−1  did it     │"]` before and
    /// `["│   ✓ #1 port  +3−1  did it            │"]` after.
    #[test]
    fn a_reclaimed_worktree_leaves_no_branch_stat() {
        let mut tree = AgentTree::bare();
        let (tx, _rx) = crossbeam_channel::unbounded::<AgentMsg>();
        tree.insert(Spawn {
            id: AgentId(1),
            parent: AgentId::ROOT,
            brief: "port".to_string(),
            depth: 1,
            branch: Some("mush/1".to_string()),
            fork: None,
            cmd: tx,
        });
        tree.agent_stats.insert(
            AgentId(1),
            git::Stat {
                files: 1,
                added: 3,
                removed: 1,
            },
        );

        tree.mark_reclaimed(AgentId(1), Landed::Merged);

        let node = tree.node(AgentId(1)).unwrap();
        assert_eq!(node.branch, None, "the branch went with the checkout");
        assert_eq!(node.landed, Some(Landed::Merged));
        assert_eq!(node.kept, None);
        assert!(
            !tree.agent_stats.contains_key(&AgentId(1)),
            "and the stat went with the branch it described, or the row and the title keep summing a branch that is gone: {:?}",
            tree.agent_stats
        );
    }

    /// A finished child of the root: at rest, with a result its parent has read
    /// (which is the state the history window is about), and a live mailbox, so
    /// a test can see the `Shutdown` its reap sends.
    fn finished(tree: &mut AgentTree, id: u64) -> Receiver<AgentMsg> {
        let rx = spawn(tree, id, 0, 1);
        tree.finish(AgentId(id), Some(format!("did {id}")));
        // `finish` arms the `✉` mark — its parent has not read it *yet* — and
        // the read is what takes it off.
        tree.result_read(AgentId(id));
        rx
    }

    /// Fifty-one finished children keep fifty: the window is a prefix of the
    /// *oldest* ones, so the survivors are the newest fifty, contiguous.
    #[test]
    fn the_history_window_forgets_from_the_oldest_end() {
        let mut tree = AgentTree::bare();
        let _mailboxes: Vec<_> = (1..=51).map(|id| finished(&mut tree, id)).collect();

        assert_eq!(
            tree.past_history(),
            vec![AgentId(1)],
            "one child over fifty, and it is the first one"
        );

        // Fifty exactly is not over the window: nothing to forget.
        tree.reap(&[AgentId(1)]);
        assert!(tree.past_history().is_empty());
    }

    /// A5, the state machine half, pinned: the order of the run's ending and
    /// the parent's read is the whole invariant.
    ///
    /// A read that lands *before* the ending is written over by
    /// [`AgentTree::finish`], which arms `result_unread` for a child with a
    /// parent — and nothing can clear it afterwards, because the parent's
    /// `delivered` set already names that run and no later `ResultRead` is
    /// emitted for it. The row then keeps its thread (`may_park`) and stays out
    /// of the 50-node window (`kept`) with a lying `✉` over a result the model
    /// has read (§8.39). The actor's order — the ending's emit before
    /// `tell_parent(ChildDone)` — is what makes the other shape the only one
    /// that happens; this pins what the two shapes mean.
    #[test]
    fn a_read_that_lands_before_the_end_is_re_armed_and_pinned() {
        let mut tree = AgentTree::bare();
        let _mailboxes: Vec<_> = (1..=10).map(|id| spawn(&mut tree, id, 0, 1)).collect();

        // The order the actor produces: the ending, then the parent's read.
        tree.finish(AgentId(1), Some("did 1".into()));
        tree.result_read(AgentId(1));
        // The order the race used to produce: the read, then the ending — the
        // re-arm nothing can clear.
        tree.result_read(AgentId(2));
        tree.finish(AgentId(2), Some("did 2".into()));

        assert!(
            !tree.node(AgentId(1)).unwrap().result_unread,
            "an ending before the read leaves the row read"
        );
        assert!(
            tree.node(AgentId(2)).unwrap().result_unread,
            "a read before the ending is re-armed into a lie"
        );
        let parkable = tree.parkable();
        assert!(
            parkable.contains(&AgentId(1)),
            "so the read child's thread may be reclaimed: {parkable:?}"
        );
        assert!(
            !parkable.contains(&AgentId(2)),
            "and the re-armed one's may not: {parkable:?}"
        );
    }

    /// The audit's R7: a child cut off mid-run is owed the read a stopped one
    /// is, and the `✉` is what keeps its row until that read.
    ///
    /// The thread that died filed `ChildDone { CUT_OFF_RUN, CutOff }` for its
    /// parent as its last act (`agent::file_death`), so the parent's fold has a
    /// `#N cut off: …` line coming. The unread mark is the truth about the row
    /// until that fold — and it is also one of the ways [`AgentTree::kept`]
    /// refuses the history window: without it the next tick's reap drops the
    /// node and the transcript, and the `ForgetChild` the reap sends lands
    /// behind the `ChildDone` in the parent's mailbox and erases the line
    /// before the fold finds it (finding R7).
    #[test]
    fn a_cut_off_child_keeps_its_row_until_its_parent_reads_it() {
        let mut tree = AgentTree::bare();
        let _mailboxes: Vec<_> = (1..=52).map(|id| finished(&mut tree, id)).collect();
        // #1 died mid-run: the row is `⚠` and its parent has a line coming it
        // has not read.
        tree.cut_off(AgentId(1));
        assert!(
            tree.node(AgentId(1)).unwrap().result_unread,
            "the parent is owed the cut-off line, so the row is unread"
        );

        let gone = tree.past_history();
        assert!(
            !gone.contains(&AgentId(1)),
            "the row a parent owes a read is not forgotten: {gone:?}"
        );

        // The read arrives — the parent's fold is what sends it — and only
        // then does the oldest row become the window's to forget again.
        tree.result_read(AgentId(1));
        assert!(
            tree.past_history().contains(&AgentId(1)),
            "once read, the row is droppable again"
        );
    }

    /// A result its parent has not read is the `✉` protocol, and the child
    /// wearing it is never a candidate — it does not even spend one of the
    /// fifty slots, so it can never push a droppable child out of the window.
    #[test]
    fn the_window_keeps_a_child_whose_result_is_unread() {
        let mut tree = AgentTree::bare();
        let _mailboxes: Vec<_> = (1..=52).map(|id| finished(&mut tree, id)).collect();
        // #1's last run produced something its parent has not been handed.
        tree.finish(AgentId(1), Some("did 1".to_string()));
        assert!(tree.node(AgentId(1)).unwrap().result_unread);

        let gone = tree.past_history();

        assert!(
            !gone.contains(&AgentId(1)),
            "the oldest child is the one that is owed a read: {gone:?}"
        );
        assert_eq!(
            gone,
            vec![AgentId(2)],
            "and the row beyond the window's fifty eligible ones is the one that goes"
        );
    }

    /// Work somewhere below a node — at any depth — is the completion that node
    /// exists to fold in, so the window keeps it however old it is.
    #[test]
    fn the_window_keeps_a_child_with_work_below_it() {
        let mut tree = AgentTree::bare();
        let _mailboxes: Vec<_> = (1..=52).map(|id| finished(&mut tree, id)).collect();
        // #1's own child is still working: #1 is napping, and its transcript is
        // where #100's completion will fold in.
        let _grandchild = spawn(&mut tree, 100, 1, 2);

        let gone = tree.past_history();

        assert!(
            !gone.contains(&AgentId(1)),
            "a napping parent is the reader of the work below it: {gone:?}"
        );
        assert_eq!(gone, vec![AgentId(2)]);
    }

    /// The rule above, generalized: *nothing* the window must keep may hang
    /// under a row it forgets — not just work in flight. A descendant whose
    /// result its parent has not read is news with one reader, and that reader is
    /// the ancestor's transcript: drop the ancestor and the report has nowhere
    /// left to fold.
    #[test]
    fn the_window_keeps_every_ancestor_of_a_child_it_must_keep() {
        let mut tree = AgentTree::bare();
        // #1 is a finished, read child — eligible on its own — and #100 hangs
        // under it with a result nobody has read yet.
        let _first = finished(&mut tree, 1);
        let _child = spawn(&mut tree, 100, 1, 2);
        tree.finish(AgentId(100), Some("did 100".to_string()));
        // Fifty-two more, so the window is two over even with the rows it must
        // keep: two rows go, and neither is #1.
        let _mailboxes: Vec<_> = (2..=53).map(|id| finished(&mut tree, id)).collect();

        let gone = tree.past_history();

        assert_eq!(
            gone,
            vec![AgentId(2), AgentId(3)],
            "the window went past #1, whose child is still wearing `✉`"
        );

        // Read the child's result and it becomes history like any other: its
        // ancestor's row goes on the next pass, with nothing left orphaned.
        tree.result_read(AgentId(100));
        assert!(
            tree.past_history().contains(&AgentId(1)),
            "a read result is the ancestor's to forget: {:?}",
            tree.past_history()
        );
    }

    /// An isolated child whose work nobody has landed is the row that names
    /// `mush/<id>`: dropping it would lose the only handle a human has on a
    /// branch that may be unmerged. It is the conservative exemption, and it
    /// costs the window nothing but the slot it does not take.
    #[test]
    fn the_window_keeps_an_isolated_child_whose_work_is_not_landed() {
        let mut tree = AgentTree::bare();
        let (tx, _rx) = crossbeam_channel::unbounded::<AgentMsg>();
        tree.insert(Spawn {
            id: AgentId(1),
            parent: AgentId::ROOT,
            brief: "port the parser".to_string(),
            depth: 1,
            branch: Some("mush/1".to_string()),
            fork: None,
            cmd: tx,
        });
        tree.finish(AgentId(1), Some("did it".to_string()));
        tree.result_read(AgentId(1));
        let _mailboxes: Vec<_> = (2..=52).map(|id| finished(&mut tree, id)).collect();

        let gone = tree.past_history();

        assert!(
            !gone.contains(&AgentId(1)),
            "the row is the only thing that names mush/1: {gone:?}"
        );
        assert_eq!(gone, vec![AgentId(2)]);

        // Landing it is what makes the row droppable like any other: the
        // exemption is `branch` without `landed`, and nothing else.
        tree.node_mut(AgentId(1)).unwrap().landed = Some(Landed::Merged);
        assert!(tree.past_history().contains(&AgentId(1)));
    }

    /// The thread window is a promise about the *newest* children — the ones a
    /// human has just been watching — and an older one past it is parked.
    #[test]
    fn the_parking_window_keeps_the_newest_children_warm() {
        let mut tree = AgentTree::bare();
        let _mailboxes: Vec<_> = (1..=10).map(|id| finished(&mut tree, id)).collect();

        let parked = tree.parkable();

        assert_eq!(
            parked,
            vec![AgentId(1), AgentId(2)],
            "ten children, the newest eight keep their threads"
        );
        assert!(
            parked.iter().all(|id| !(3..=10).any(|n| AgentId(n) == *id)),
            "and only the two oldest are parked: {parked:?}"
        );

        // The pane the human is reading keeps its thread too, however old the
        // child: a phase can be one message stale on the tick this runs, and a
        // park in that moment cancels the run the human's own words just
        // started.
        tree.focus(AgentId(1));
        assert!(
            !tree.parkable().contains(&AgentId(1)),
            "the child the pane is open on is not the window's to reclaim: {:?}",
            tree.parkable()
        );
    }

    /// Parking never cancels work: a run in flight, a parent (whose mailbox is
    /// the channel its children's completions travel on) and a napping agent
    /// over a working child are all left alone, however old they are.
    #[test]
    fn the_parking_window_never_reclaims_a_thread_with_work_to_hear() {
        let mut tree = AgentTree::bare();
        let _mailboxes: Vec<_> = (1..=10).map(|id| finished(&mut tree, id)).collect();
        // #1 has a child that is still working: its completion is on its way to
        // #1's mailbox, so #1 is not a candidate and neither is its own child.
        let _grandchild = spawn(&mut tree, 100, 1, 2);
        // #2 has a child of its own, at rest and read: it is a reader too.
        let _child = spawn(&mut tree, 101, 2, 2);
        tree.finish(AgentId(101), Some("did 101".to_string()));
        tree.result_read(AgentId(101));
        // #3 is working: a `Shutdown` would cancel the run it is in.
        tree.begin(AgentId(3), None);

        let parked = tree.parkable();

        assert!(
            !parked.contains(&AgentId(1)),
            "a napping parent is where a completion folds in: {parked:?}"
        );
        assert!(
            !parked.contains(&AgentId(2)),
            "a parent is the channel its children report on: {parked:?}"
        );
        assert!(
            !parked.contains(&AgentId(3)),
            "a run in flight is not work to reclaim: {parked:?}"
        );
    }

    /// A child that still owns a running job is work in flight, not history:
    /// both windows end a thread with `Shutdown`, and `Shutdown` kills the jobs
    /// its owner started (`agent::absorb`'s arm, the registry's `kill_owned`) —
    /// so a `⚙` a human is still waiting on is the one thing neither may take.
    #[test]
    fn neither_window_touches_a_child_that_still_owns_a_job() {
        use std::path::Path;

        use crate::machine::fake::{Script, Scripted};
        use crate::machine::{Machine, ShellCommand};

        let mut tree = AgentTree::bare();
        // Fifty-two, so the window is one over even *with* the child it must
        // keep: the row it goes on to drop is what says #1 was passed over.
        let _mailboxes: Vec<_> = (1..=52).map(|id| finished(&mut tree, id)).collect();
        let machine = Arc::new(Scripted::new().runs(Script::hangs()));
        let (tx, _rx) = crossbeam_channel::unbounded();
        tree.jobs
            .launch(jobs::Launch::started(
                1,
                "cargo build".to_string(),
                false,
                tx,
                machine
                    .spawn(&ShellCommand {
                        command: "cargo build",
                        root: Path::new("/tmp"),
                    })
                    .unwrap(),
            ))
            .unwrap();

        assert_eq!(
            tree.past_history(),
            vec![AgentId(2)],
            "the oldest row is skipped for the one holding work"
        );
        let parked = tree.parkable();
        assert!(
            !parked.contains(&AgentId(1)),
            "its thread is not reclaimed either: {parked:?}"
        );
        assert!(
            parked.contains(&AgentId(2)),
            "while its sibling with no job is a candidate, so the job is what kept #1: {parked:?}"
        );
        tree.jobs.kill_all();
    }

    /// A Stop reaches a live mailbox; a dead one is a gone actor, and the row
    /// has to say so instead of showing work that can never finish
    /// (finding B6) — but what it says is `⚠`, not `⊘`: the human's Ctrl-C found
    /// nobody to ask, and a stop promises an actor that a message resumes
    /// (finding H2).
    #[test]
    fn a_cancel_that_cannot_be_heard_cuts_the_row_off_rather_than_stopping_it() {
        let mut tree = AgentTree::bare();
        let (opened, rx) = child(&mut tree, 1);
        let id = opened.id;

        assert!(!tree.cancel_requested(id), "a live mailbox hears the Stop");
        assert!(matches!(rx.try_recv(), Ok(AgentMsg::Stop(Stop::Human))));
        assert_eq!(tree.node(id).unwrap().phase, Phase::Cancelling);

        tree.agent_tx.remove(&id);
        assert!(
            tree.cancel_requested(id),
            "a dead mailbox with a run in flight is not a stop"
        );
        assert_eq!(tree.node(id).unwrap().phase, Phase::CutOff);
    }

    /// A dead mailbox with nothing in flight has nothing to say: the phase the
    /// agent had is the phase it keeps, exactly as for a live one.
    #[test]
    fn a_cancel_that_cannot_be_heard_leaves_an_at_rest_agent_alone() {
        let mut tree = AgentTree::bare();
        let (opened, _rx) = child(&mut tree, 1);
        let id = opened.id;
        tree.stopped(id);
        tree.agent_tx.remove(&id);

        assert!(
            !tree.cancel_requested(id),
            "a dead mailbox with nothing in flight is not a cut-off"
        );
        assert_eq!(tree.node(id).unwrap().phase, Phase::Stopped);
    }

    /// A Stop on an agent with nothing in flight cancels nothing, so it must
    /// not put the row into `⊘ cancelling…`: that mark is `busy`, it made the
    /// bar claim work that was not happening, and it was only cleared ten
    /// seconds later by the stale timer (finding B6). The phase the agent had
    /// is the phase it keeps — a failed run's error is the thing the human
    /// still has to read.
    #[test]
    fn a_stop_on_an_at_rest_agent_leaves_no_cancelling_mark() {
        let mut tree = AgentTree::bare();
        let (opened, _rx) = child(&mut tree, 1);
        let id = opened.id;

        tree.fail(id, "no route".into());
        assert!(!tree.cancel_requested(id), "the mailbox is alive");
        assert_eq!(
            tree.node(id).unwrap().phase,
            Phase::Failed("no route".into()),
            "the failure is not replaced by a cancel that cancelled nothing"
        );
        assert!(!tree.busy());

        tree.idle(id);
        tree.cancel_requested(id);
        assert_eq!(tree.node(id).unwrap().phase, Phase::Idle);
        assert!(!tree.busy(), "and the bar is not claiming work");
        assert!(
            !tree.expire_cancels(),
            "nothing was marked, so there is nothing to retire"
        );

        // A stop the actor really made: it stays `Stopped`, and a second Stop
        // on it cancels no more than the first did.
        tree.stopped(id);
        tree.cancel_requested(id);
        assert_eq!(tree.node(id).unwrap().phase, Phase::Stopped);
        assert!(!tree.busy());
    }

    /// A Stop that lands clears the mark at once: the actor's end-of-run event
    /// is the acknowledgement the tree is waiting for, and it is the only thing
    /// that ends the `⊘` — a timer is the fallback, not the mechanism
    /// (finding B6).
    #[test]
    fn a_stop_that_lands_clears_the_cancelling_mark() {
        let mut tree = AgentTree::bare();
        let (opened, rx) = child(&mut tree, 1);
        let id = opened.id;

        assert!(!tree.cancel_requested(id), "a run is in flight");
        assert_eq!(tree.node(id).unwrap().phase, Phase::Cancelling);
        assert!(tree.busy(), "and the run is still on");
        assert!(matches!(rx.try_recv(), Ok(AgentMsg::Stop(Stop::Human))));

        // The actor yields with no result: `Stopped`, not `Idle` and not `Done`.
        tree.stopped(id);
        assert_eq!(tree.node(id).unwrap().phase, Phase::Stopped);
        assert!(!tree.busy(), "the acknowledgement clears it at once");
        assert!(!tree.agent_cancel.contains_key(&id));

        // A run that ends with a result clears it too, and then a Stop on it
        // cannot start a mark again.
        tree.begin(id, None);
        tree.cancel_requested(id);
        assert_eq!(tree.node(id).unwrap().phase, Phase::Cancelling);
        tree.finish(id, Some("did the thing".into()));
        assert_eq!(tree.node(id).unwrap().phase, Phase::Done);
        assert!(!tree.busy());
    }

    /// `⊘ cancelling…` is the human's own keystroke's feedback on the row they
    /// are watching: a tool label or a thinking event arriving in the window
    /// between the actor's check and its emit must not erase it — and erasing
    /// it would also leave the stale-cancel backstop nothing to retire,
    /// because [`AgentTree::expire_cancels`] only finds a phase still
    /// `Cancelling` (finding D10).
    ///
    /// The audit's probe: after Ctrl-C set `Cancelling`, one
    /// `activity(id, "edit_file src/a.rs")` became
    /// `Activity("edit_file src/a.rs")`, one `thinking(id)` became `Thinking`,
    /// and `expire_cancels()` then returned false.
    #[test]
    fn a_status_never_erases_the_cancelling_mark() {
        let mut tree = AgentTree::bare();
        let (opened, _rx) = child(&mut tree, 1);
        let id = opened.id;

        assert!(!tree.cancel_requested(id), "a live mailbox hears the Stop");
        let asked_at = tree.node(id).unwrap().since;

        tree.activity(id, "edit_file src/a.rs");
        assert_eq!(
            tree.node(id).unwrap().phase,
            Phase::Cancelling,
            "a tool label must not erase the cancel the human just asked for"
        );
        assert_eq!(
            tree.node(id).unwrap().since,
            asked_at,
            "nor restart the clock the ⊘ is spinning on"
        );

        tree.thinking(id);
        assert_eq!(
            tree.node(id).unwrap().phase,
            Phase::Cancelling,
            "and the model's next turn must not either"
        );
        assert_eq!(
            tree.node(id).unwrap().since,
            asked_at,
            "the ⊘ still spins on the cancel's own clock"
        );

        // And the mark a status could not erase is still the live one the
        // backstop retires: a phase that changed underneath would leave
        // `⊘ cancelling…` spinning forever.
        tree.age(id, Duration::from_secs(11));
        assert!(tree.expire_cancels());
        assert_eq!(tree.node(id).unwrap().phase, Phase::Idle);
    }

    /// A cancel the actor never acknowledges goes quiet rather than spinning
    /// forever (finding B6).
    #[test]
    fn a_cancel_that_is_never_acknowledged_goes_quiet() {
        let mut tree = AgentTree::bare();
        let (opened, _rx) = child(&mut tree, 1);
        let id = opened.id;
        tree.cancel_requested(id);

        tree.age(id, Duration::from_secs(11));
        assert!(tree.expire_cancels(), "the stale mark is retired");
        assert_eq!(tree.node(id).unwrap().phase, Phase::Idle);
        assert!(!tree.busy());
        assert!(
            !tree.expire_cancels(),
            "and there is nothing left to retire"
        );
    }

    /// The cursor is a row index into the tree, so it cannot leave it.
    #[test]
    fn the_cursor_stays_inside_the_tree() {
        let mut tree = AgentTree::bare();
        child(&mut tree, 1);
        let (opened, _rx) = child(&mut tree, 2);
        let id = opened.id;

        tree.move_cursor(1);
        assert_eq!(tree.cursor(), 1);
        tree.move_cursor(1);
        tree.move_cursor(1);
        assert_eq!(tree.cursor(), 2, "the cursor stops at the last row");

        tree.move_cursor(-1);
        assert_eq!(tree.cursor(), 1);
        tree.cursor_top();
        assert_eq!(tree.cursor(), 0);
        tree.move_cursor(-1);
        assert_eq!(tree.cursor(), 0, "and at the first");

        tree.cursor_bottom();
        assert_eq!(tree.focus_cursor(), Some(id), "Enter focuses the row");
        assert_eq!(tree.focused, id);
    }

    /// The chat cannot show an agent that is not in the tree.
    #[test]
    fn focusing_an_agent_that_is_gone_is_refused() {
        let mut tree = AgentTree::bare();
        assert!(!tree.focus(AgentId(7)));
        assert_eq!(tree.focused, AgentId::ROOT);
        assert_eq!(
            tree.focus_cursor(),
            Some(AgentId::ROOT),
            "the root is always a row, so the cursor is never empty"
        );
    }

    /// The pane title's `N jobs` and a row's `⚙N` count one thing: a **job**,
    /// the command that outlived its tool call. A command a tool call is still
    /// holding is not one — it has no id, no line and no window to show
    /// (finding S4) — so the title may not count it and no row may wear it.
    ///
    /// The title used to sum the foreground calls in (`Registry::live_total`),
    /// whose own doc claimed the sum was what a row counts: a held command made
    /// a tree with no job in it read `1 job` above rows with no `⚙`.
    #[test]
    fn the_title_and_the_rows_count_the_same_thing() {
        use std::path::Path;

        use crate::machine::fake::{Script, Scripted};
        use crate::machine::{Machine, ShellCommand};

        let build = || ShellCommand {
            command: "cargo build",
            root: Path::new("/tmp"),
        };
        let tree = AgentTree::bare();

        // A command under a tool call: the model is waiting for its result.
        let machine = Arc::new(Scripted::new().runs(Script::hangs()));
        let held = tree
            .jobs
            .hold(AgentId::ROOT.0, machine.spawn(&build()).unwrap());
        assert_eq!(
            tree.live_job_count(),
            0,
            "a held command is not a job, so the title says none"
        );
        assert!(
            tree.live_jobs(AgentId::ROOT).is_empty(),
            "and its owner's row wears no ⚙"
        );
        drop(held);

        // The same command, outliving its tool call: a job, on both surfaces.
        let machine = Arc::new(Scripted::new().runs(Script::hangs()));
        let (tx, _rx) = crossbeam_channel::unbounded();
        tree.jobs
            .launch(jobs::Launch::started(
                AgentId::ROOT.0,
                "cargo build".to_string(),
                false,
                tx,
                machine.spawn(&build()).unwrap(),
            ))
            .unwrap();
        assert_eq!(tree.live_job_count(), 1, "the title counts the job");
        assert_eq!(
            tree.live_jobs(AgentId::ROOT).len(),
            1,
            "and its owner's row wears ⚙1"
        );
        tree.jobs.kill_all();
    }

    /// The human's `c` key reaches the whole subtree: the addressed row and
    /// every descendant through the tree's parent links, each with the human's
    /// own Stop. A sibling is untouched, a dead mailbox is ignored, and the
    /// in-flight flags of descendants are flipped too.
    #[test]
    fn c_on_a_row_cascades_to_every_descendant_in_the_tree() {
        let mut tree = AgentTree::bare();
        let child_rx = spawn(&mut tree, 1, AgentId::ROOT.0, 1);
        let grandchild_rx = spawn(&mut tree, 2, 1, 2);
        let sibling_rx = spawn(&mut tree, 3, AgentId::ROOT.0, 1);
        let (dead_tx, dead_rx) = crossbeam_channel::unbounded::<AgentMsg>();
        drop(dead_rx);
        tree.insert(Spawn {
            id: AgentId(4),
            parent: AgentId(1),
            brief: "#4".to_string(),
            depth: 2,
            branch: None,
            fork: None,
            cmd: dead_tx,
        });
        let flag = Arc::new(AtomicBool::new(false));
        tree.agent_cancel.insert(AgentId(2), flag.clone());

        assert!(
            !tree.cancel_requested(AgentId(1)),
            "the addressed mailbox is live, and a dead descendant is ignored"
        );
        assert!(matches!(
            child_rx.try_recv(),
            Ok(AgentMsg::Stop(Stop::Human))
        ));
        assert!(matches!(
            grandchild_rx.try_recv(),
            Ok(AgentMsg::Stop(Stop::Human))
        ));
        assert!(matches!(
            grandchild_rx.try_recv(),
            Err(crossbeam_channel::TryRecvError::Empty)
        ));
        assert!(
            matches!(
                sibling_rx.try_recv(),
                Err(crossbeam_channel::TryRecvError::Empty)
            ),
            "a sibling is not below the addressed row"
        );
        assert!(
            flag.load(Ordering::SeqCst),
            "the descendant's run flag is flipped"
        );

        // The root reaches every row below it as well.
        assert!(!tree.cancel_requested(AgentId::ROOT));
        assert!(matches!(
            sibling_rx.try_recv(),
            Ok(AgentMsg::Stop(Stop::Human))
        ));
        assert!(matches!(
            child_rx.try_recv(),
            Ok(AgentMsg::Stop(Stop::Human))
        ));
        assert!(matches!(
            grandchild_rx.try_recv(),
            Ok(AgentMsg::Stop(Stop::Human))
        ));
    }
}
