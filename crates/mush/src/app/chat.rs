//! The conversation: the transcript the human reads, the lines mush itself
//! wrote about it, and the box they type in.
//!
//! Everything a chat is made of lives here as one value — the root transcript,
//! each subagent's own transcript, the notices, the message box with its
//! grapheme cursor, and the scrollback. They belong together because they are
//! read together (a pane shows one agent's transcript with its notices under
//! it) and because every way a line reaches the screen is a method on this
//! type: `app::mod` routes events and keys into it and never writes a
//! transcript itself, so "what the human is looking at" has exactly one writer.
//!
//! A line said is also *who* said it ([`Voice`]). A transcript holds four kinds
//! of user line and only one of them is the human's: the brief a parent spawned
//! an agent with, a parent's steering, mush's own report about a child or a job,
//! and the words typed into this terminal. The box is the human's voice, so the
//! line that answers a send is theirs and a line that arrives unasked is
//! somebody else's — the fact that keeps `you › ` meaning the human.
//!
//! A line the human sends while the agent is *busy* is the exception the box
//! cannot speak for on the same turn. The actor's own rule parks a nudge and
//! folds it in at its next message boundary, because a user message between an
//! assistant's tool calls and their results makes strict servers reject the
//! whole conversation (`agent::drain_signals`) — so a pane that painted the
//! words at send time put them *before* rows of a turn that had already begun,
//! and the model's old reply then read as the answer to them (the human's own
//! report). The words are **queued** instead ([`Chat::queue_message`]): painted at
//! once as the human's own line, dim, marked `queued` ([`Chat::queued_rows`]),
//! and landed in the transcript at the boundary the actor reads them at
//! ([`Chat::push_message`]), or at the end of a run that ends without another
//! turn. Both other answers fake one of the two facts: appending early is a
//! transcript that lies about the order the model read things in, and hiding
//! the line until the model reads it takes away the acknowledgement a send has
//! — the only place the human can see what they said while a run takes minutes.
//!
//! A notice is a line *about* a conversation, and it has a lifetime here rather
//! than a life of its own. It carries when it happened and which agent it
//! concerns; it is one of two kinds, and they age differently. **Chatter** — a
//! hint, a command's answer, a diff, a usage line, anything a run did not fail
//! at — belongs to the moment it answers: the agent's next run ends it, the
//! human's next send ends it, and `SAID_TTL` ends it if neither happens. A
//! repeated chatter line collapses into one with a count, so an empty-reply
//! loop cannot spend the foot row by row. **News** — a failure, a run mush
//! stopped — belongs to its run: a new one replaces the agent's old one, and no
//! clock takes either away. Only the failure is the half written to the
//! session, because that is the line a restart owes; a stop is news on the run
//! and stays on the row, and what a restart reads is the *status* the run
//! stored — a stop the human asked for comes back as the row's `Phase::Stopped`,
//! and one the loop guard ended comes back as that run's error, the guard's own
//! words. Neither returns as a stored `!` line: a run where nothing broke must
//! not come back wearing a failure's red mark. Before this, every notice ever
//! written stayed until Ctrl-N, a failure from twenty runs ago was painted under the
//! newest message as if it were the newest thing said, none of it survived a
//! restart, and a line about one moment spent the foot for the life of the
//! session.
//!
//! What a pane paints is built here too (`painted`), because which rows it shows
//! is a fact about the conversation, its scrollback and its notes — not about the
//! terminal: width and height are arguments, the blank separator that closes a
//! message is trimmed before the window is cut, every block that is not the
//! human's own words or the model's reply is folded to its kind's number of rows
//! ([`Fold`], with the `…` row that says what is hidden — and one call the human
//! opened or closed by hand at its own fold, [`Chat::toggle_call`]), and the
//! `Ctrl-O` view is
//! the compact log: a tool's result at no rows at all — the call's own line,
//! `▤ src/a.rs → 3 lines`, is the event ([`crate::agent::digest`]) —
//! and mush's reports and another agent's words at one row each, with a blank
//! closing only
//! the messages that painted words of their own. The foot is capped and counted.
//! `ui.rs` keeps the frame around it — the border, the prompt and the cursor — and
//! paints what this returns, title included, because a pane one row tall has no
//! row to spend on saying what it is hiding, or that the human has scrolled away
//! from the bottom.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use mush_core::message::{Image, Message};
use mush_core::session;
use mush_core::text::{markdown_row_counts, wrap_text, wrap_text_capped};
use mush_core::tools::ToolName;
use mush_core::transcript;
use mush_core::ToolCall;
use serde_json::Value;

use crate::agent::{call_digest, payload, read_picture, CallFacts, CallOutcome, Tone, FAILED};
use crate::app::call_grid;
use crate::app::image_label;
use crate::app::keys::ChatKey;
use crate::app::short_age;
use crate::app::symbols::Symbols;
use crate::ids::AgentId;
use crate::input::Input;
use crate::ui::{dim, image_count};

/// The dots behind a pane's activity line: `thinking.`, `thinking..`,
/// `thinking...`, one a second, looping.
///
/// The dots are the whole animation. They replaced a ten-frame braille spinner
/// (`⠋⠙⠹…`) that `App::tick` advanced once per event-loop pass: a 30 ms poll
/// turned that glyph over thirty times a second, which is a flicker rather than
/// a pulse — and a decoration that repaints a frame is not free. The word in
/// front of them is the phase's own ([`Pane::words`]), so the foot and the row
/// spell one phase once; the beat comes from the caller ([`Pane::spin`])
/// rather than from each tool call, so a run that changes tools does not
/// restart mid-dot.
fn dotted(words: &str, beats: u64) -> String {
    format!("{words}{}", ".".repeat(1 + (beats % 3) as usize))
}

/// The most rows the foot may take from the transcript: two rows of notes and
/// the one that says how many lines are not shown. The transcript is the point
/// of the pane, so a foot of twenty lines is a transcript of four.
const FOOT_ROWS: usize = 3;

/// How many rows a pane spends on the human's unread lines: a foot of its own,
/// and like the foot it may not show everything — a paste sent mid-turn can be
/// longer than the pane. The rows are bottom-anchored, so what a cut keeps is
/// the newest of what is waiting.
const QUEUED_ROWS: usize = 3;

/// Of those rows, how many the notes themselves may have before the rest are
/// arithmetical. Two, because the third is what says they are an excerpt.
const FOOT_NOTE_ROWS: usize = 2;

/// How long a chatter line is worth a row of the foot, in seconds.
///
/// The bar fades an `Info` line after five seconds (`INFO_TTL`) because the bar
/// is glanced at as it changes; the foot is read after the fact — a human looks
/// up from the model to see what mush said — so the same five seconds would
/// erase `/help` before it was read. Two minutes is long enough for that glance
/// and short enough that a line about one moment cannot become furniture, which
/// is the half of finding U8 a run's end and the human's next send do not
/// cover: an agent that never runs again leaves nothing behind but this.
const SAID_TTL: u64 = 120;

/// A line for the transcript that is not a message: a note from mush itself.
/// It is tagged with the agent it concerns, so a root-level failure is not
/// rendered into every child's transcript (finding B19), and stamped with when
/// it happened, so a restored one can say *when* and not only *what*.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    pub agent: AgentId,
    pub kind: NoticeKind,
    /// When it was written, in Unix seconds. This is the only clock a notice
    /// carries: the row's phase has an `Instant`, which cannot survive a
    /// restart, so the line is where the age of a failure lives.
    pub at: u64,
    /// How many times in a row this exact line was said. One line said twice is
    /// one line — an empty-reply loop is one fact, not five — but a human
    /// reading it is owed the number (see [`Self::line`]).
    pub count: u32,
    pub text: String,
}

/// Only failures are red. Hints — `/help`, the git command to merge a branch —
/// are information, and colouring them like errors is how a screen cries wolf.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeKind {
    Info,
    Error,
    /// A run mush itself stopped — the loop guard ending a model that kept
    /// repeating one call. Nothing the model did *failed*: R4 reserves `!` for
    /// the things that did, and the stop is the honest mark — `⊘`, the same
    /// reading `status` gives a stopped child.
    Stopped,
    /// A run that never ended: the process went away with it in flight, or the
    /// agent's actor vanished. Not a failure — nothing the model did broke —
    /// and not a stop — the human did not ask for it, and there is no actor
    /// left to resume. `⚠`, because what it leaves behind is a worktree nobody
    /// should trust before looking at it (finding H2).
    CutOff,
}

impl NoticeKind {
    /// The mark a line of this kind leads with, and how it is painted: `·` for a
    /// line mush wrote, `⊘` for a run it stopped, `⚠` for a run that never
    /// ended, `!` in red for one it failed to do.
    fn mark(self) -> (&'static str, Style) {
        match self {
            NoticeKind::Info => ("· ", dim()),
            NoticeKind::Stopped => ("⊘ ", Style::default().fg(Color::Yellow)),
            NoticeKind::CutOff => ("⚠ ", Style::default().fg(Color::Yellow)),
            NoticeKind::Error => ("! ", Style::default().fg(Color::Red)),
        }
    }
}

/// How every report the restore writes about the stored rows it refused opens
/// (`App::vet_stored_agents`): the single-row line (`could not restore agent
/// #7 …`) and the aggregate one (`could not restore 3 rows …`) share the
/// phrase — and so do the lines older versions wrote, which is what
/// [`is_restore_report`] has to catch on the way back in.
const RESTORE_REPORT: &str = "could not restore ";

/// Whether a notice is the restore's own report of a stored row it refused,
/// rather than a fact about the workspace.
///
/// A refused row is a reading of `.mush/session.json` — what *this open* made
/// of the file — and every open re-derives it from the same bytes, so it must
/// not become the root's durable failure: written to the session, it would
/// come back as a fact about a workspace nothing has changed about, and a file
/// the human had repaired would still be accused by it. The line is said at the
/// open that refused the row (`App::stored_row_skipped`) and ends with that
/// open.
///
/// A line an older version already wrote is caught by the same predicate, so
/// the legacy shape does not survive a load either. The distinction from the
/// *unreadable* session — whose notice stays stored — is what each line is
/// about: a file mush could not parse is a one-time event that names where the
/// human's conversation went, while a row the restore refused is a sentence
/// about a state the tree may no longer hold, said again at every open that
/// reads the file.
pub(crate) fn is_restore_report(text: &str) -> bool {
    text.starts_with(RESTORE_REPORT)
}

/// Who said one line of a transcript.
///
/// A conversation is not only the human's words: a child's pane opens with the
/// brief its parent spawned it with, a folded completion (`#1 done: …`) is
/// mush's own report of another agent, and a `control` message puts a
/// parent's words in a child's transcript. All three used to render as
/// `you › ` — the human's own voice, in their own mouth, for words they never
/// said. Each of them is now a voice of its own, so `you › ` means the human
/// again.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Voice {
    /// The human at this terminal: what they typed into the message box.
    #[default]
    Human,
    /// The brief a parent spawned this agent with, which opens its transcript.
    Brief,
    /// A parent's words to this agent (a `control` message). `control`
    /// only reaches the sender's own children, so the speaker is its parent.
    Parent,
    /// A line mush itself wrote into the conversation: a child's or a job's
    /// report, a fold's carried summary. Nobody said it, so it has no voice —
    /// it is marked like the other lines mush writes.
    Mush,
}

impl Voice {
    /// The mark this voice leads with, and the style it is painted in.
    ///
    /// Every voice is here, [`Voice::Mush`] included: it is not a speaker, so
    /// its mark carries no speaker's colour — the `· ` that names mush's own
    /// words, in the dim style the pane paints those rows in. It used to be
    /// spelled twice, once here and once in an arm of `render_message`, with
    /// two styles and the copy here unreachable (finding C1).
    fn mark(self) -> (&'static str, Style) {
        match self {
            Voice::Human => ("you › ", Style::default().fg(Color::Cyan)),
            Voice::Brief => ("brief › ", Style::default().fg(Color::Cyan)),
            Voice::Parent => ("parent › ", Style::default().fg(Color::Magenta)),
            Voice::Mush => ("· ", dim()),
        }
    }
}

/// What wins when more than one line wants to be a pane's last (finding B12):
/// a failure first, then derived activity, then what mush merely said.
///
/// This is the one precedence table. The bar picks the line it shows through
/// [`Rank::last_word`]; a notice says where it sits through [`Notice::rank`];
/// and the foot keeps the alert over the run in flight over a hint by the same
/// order — so no two surfaces can disagree about which of two things the human
/// needs to see first, which is how an `Error` status came to lose to a
/// `thinking…` line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rank {
    /// A line mush wrote: a hint, `opened notes.txt`, a merge that landed.
    Said,
    /// Derived from the phases: a run in flight, a tree still working.
    Activity,
    /// A failure: the thing the human has to read.
    Alert,
}

impl Rank {
    /// The line that wins between these, with its rank. `None` when there is
    /// nothing to say at all.
    pub fn last_word<'a>(
        alert: Option<&'a str>,
        activity: Option<&'a str>,
        said: Option<&'a str>,
    ) -> Option<(Rank, &'a str)> {
        if let Some(alert) = alert {
            return Some((Rank::Alert, alert));
        }
        if let Some(activity) = activity {
            return Some((Rank::Activity, activity));
        }
        said.map(|said| (Rank::Said, said))
    }
}

impl Notice {
    /// Where this line sits in the precedence table. A failure, a run mush
    /// stopped and a run that never ended are all the thing the human has to
    /// read; only a line mush merely wrote yields.
    pub fn rank(&self) -> Rank {
        match self.kind {
            NoticeKind::Error | NoticeKind::Stopped | NoticeKind::CutOff => Rank::Alert,
            NoticeKind::Info => Rank::Said,
        }
    }

    /// The line as it is read: the text, and how often it was said when it was
    /// said more than once. Collapsing repeats must not hide that the thing
    /// happened five times — the count is the difference between "the reply was
    /// empty" and "the reply was empty every turn until the run gave up".
    fn line(&self) -> String {
        if self.count > 1 {
            format!("{} ×{}", self.text, self.count)
        } else {
            self.text.clone()
        }
    }

    /// Whether this line is chatter: a line about one moment, said at one
    /// moment. Everything a run did *not* fail at is chatter — a hint, a
    /// command's answer, a diff, a usage line — and it ends with the moment
    /// (see [`Chat::dismiss_said`] and [`Chat::expire_said`]). A failure or a
    /// stop is news: it belongs to its run, is written to the session, and only
    /// the next run replaces it.
    ///
    /// A cut-off line is news in the same sense — it is a fact about a run, not
    /// about a moment — but not in the second one: nothing writes it to the
    /// session, because the stored *status* already carries it in the row's own
    /// vocabulary and a restored `⚠` must not come back as a red `!`.
    fn is_chatter(&self) -> bool {
        self.kind == NoticeKind::Info
    }
}

/// One tool call's own address: the assistant message that made it, and its
/// place in that message's `tool_calls()` batch.
///
/// A call's *rows* are painted from two messages — the header and the details
/// from the message that made the call, the payload from the `"tool"` message
/// that answered it — so a row that belongs to a call has to name the message
/// the click must address, and that is the assistant message, never the result
/// the payload was painted from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CallRef {
    /// The index in the agent's transcript of the assistant message whose
    /// `tool_calls()` the call is in.
    pub message: usize,
    /// The call's place in that message's batch.
    pub call: usize,
}

/// One transcript pane as it is painted: the rows, top first, and the title it
/// wears.
///
/// The title is part of this because it is the one place a pane too short for a
/// foot can say how many lines it is hiding — a count that lived in the pane
/// instead would need a row the pane does not have.
pub struct Painted {
    pub lines: Vec<Line<'static>>,
    /// The pane's title, already elided to the pane's own measure — its
    /// clauses whole or not at all, taken by the same rule the agents pane's
    /// title and the facts line are (finding D11). The painter paints it; it
    /// does not choose its words.
    pub title: String,
    /// Where the select mode is painted, when it is on this pane's
    /// conversation. `None` is the ordinary reading.
    pub select: Option<SelectRows>,
    /// The row the conversation's bottom edge is reading from, and what the
    /// pane painted under it ([`Anchor`]) — `None` for a pane with no source
    /// row there (a body of call rows and blanks, an empty state) and while the
    /// select mode paints a window of its own: the mode is not the reading, so
    /// there is no reading's row at the edge for a fold to put back.
    ///
    /// The fold keys read this from the frame they lay out
    /// ([`Chat::re_anchor`]) because the bottom edge is a fact about *these*
    /// rows: a key that re-derived it, or mixed a row from one frame with a
    /// width from another, would land the row on a pane the frame never painted.
    pub anchor: Option<Anchor>,
    /// Where each painted transcript row came from: `Some(call)` for a row of a
    /// tool call's block — its header, its details, or the payload of the
    /// result it answers — and `None` for every other row.
    ///
    /// Parallel to the *transcript* rows of [`Self::lines`]; the foot's rows
    /// (`lines` carries them at the end) have no entry, so this is the same
    /// length as the body and never longer than `lines`. Published rather than
    /// asked for at click time because it is the frame's own account of what it
    /// painted: the click resolves through the frame it landed on, and there is
    /// no second derivation of the call grid for it to drift from.
    pub calls: Vec<Option<CallRef>>,
}

impl Painted {
    /// The tool call a painted row is part of, if it is part of one.
    pub fn call_at(&self, row: usize) -> Option<CallRef> {
        self.calls.get(row).copied().flatten()
    }
}

/// The rows of a painted pane the select mode marks: indices into
/// [`Painted::lines`].
///
/// Positions, not styles: the colour a cursor wears is a painting decision and
/// lives in `ui.rs` with every other colour, so a frame says only which rows
/// wear it — and a test can read which rows the mode is on without a terminal.
pub struct SelectRows {
    /// Every painted row the cursor wears: a line's rows, the `…` the elided
    /// tail is, or — for a stop the view paints no row for — the nearest
    /// painted row of that stop's own message (finding D14).
    pub cursor: Vec<usize>,
    /// Every painted row whose stop the selection covers.
    pub selected: Vec<usize>,
}

/// The lines mush wrote about one agent, as `/notes` reads them: the rows of
/// the list, oldest first, and the row the newest note starts at.
///
/// The second half is the answer to finding T7: the report used to be a bare
/// list of rows, so the popup could only open on the last one — and a long note
/// wraps into many rows, so the row it opened on was the middle of a sentence,
/// with the stamp and the start of the note above the fold. Where a note begins
/// is a fact about the notes, so it is derived here rather than guessed from the
/// rows by whoever opens the list.
pub struct Notes {
    pub rows: Vec<String>,
    /// The index of the newest note's first row. `0` for an empty list.
    pub newest: usize,
}

/// The foot of one transcript pane: the rows a pane paints under the
/// conversation, how many of the foot's lines it has no room for, and whether
/// the row that says so is one of them.
struct Foot {
    lines: Vec<Line<'static>>,
    hidden: usize,
    counted: bool,
}

/// What a pane knows that the conversation does not: which agent it is showing,
/// what that agent's run is doing, which beat its dots are on, and the
/// endpoint/model line the empty state names.
#[derive(Clone)]
pub struct Pane<'a> {
    pub agent: AgentId,
    /// What the run is doing, in the row's own words
    /// ([`Phase::words`](crate::app::tree::Phase::words)), or `None` when there
    /// is nothing in flight. Carried rather than derived here, so the foot
    /// cannot spell a phase differently from the row beside it — and a run
    /// parked in a `wait` says what it waits on (`waiting on results.`) instead
    /// of the silence that made the pane tell a human less than the row
    /// (finding U7, superseded).
    pub words: Option<String>,
    /// The beat [`dotted`] counts from: one a second while anything is in
    /// flight (`DOT_PERIOD`), not one a frame.
    pub spin: u64,
    pub label: &'a str,
}

/// Where one pane is reading from: a position the human owns.
///
/// The bottom is a *state*, not an offset. While a pane is at the bottom it
/// follows the newest line; the moment the human scrolls away it is **holding**
/// a window — the last `offset` rows of a transcript that was `up_to` messages
/// long — so lines that arrive afterwards land *below* the window instead of
/// pushing the text the human is reading up the pane (finding U3). Nothing in
/// this program may reset it: the only thing that knows they want the bottom is
/// them, and the next key they press says so.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reading {
    /// At the bottom: the newest line is the last row, and stays that way.
    Following,
    /// Holding a window `offset` rows above the bottom of `messages[..up_to]`.
    Holding { offset: usize, up_to: usize },
}

impl Reading {
    /// The held window's `(offset, up_to)`, if the transcript still has it.
    ///
    /// [`Chat::replace_transcript`] drops the reading with the transcript it
    /// was taken in, so a hold cannot outlive that transcript — a fold used to
    /// leave one behind, and a growth back past the old `up_to` resurrected a
    /// window belonging to a conversation that no longer existed (finding
    /// D15). This bound is the backstop under that rule: a transcript shorter
    /// than the one the window was taken in — a road nobody has written, or a
    /// state a test built — is not a position, and the pane reads as at the
    /// bottom again. One rule, so the pane's title and its body cannot
    /// disagree about which transcripts this reading may be read from.
    fn held(self, messages: usize) -> Option<(usize, usize)> {
        match self {
            Reading::Holding { offset, up_to } if up_to <= messages => Some((offset, up_to)),
            _ => None,
        }
    }
}

/// What the box last lost, waiting for `Ctrl-Z`.
///
/// It holds *what went*, not a copy of the whole box: a pop takes one image and
/// leaves the words, a `Ctrl-U` takes the words and leaves the images — so the
/// slot is the half that is gone, and a restore puts it back without touching
/// the half that never left. That is also what keeps it cheap: a snapshot of
/// the box would copy every image's bytes on a keystroke, and a restore from one
/// would silently overwrite a draft typed after the loss.
#[derive(Debug, Default)]
struct Lost {
    /// The words the loss took, if the loss took any.
    words: String,
    /// The images the loss took: the newest one for a `Backspace` pop, every
    /// one for Esc, none for a `Ctrl-U`.
    images: Vec<Image>,
}

/// One stop of the select cursor: a source line of the message it stands in,
/// or the lines a folded block's `…` stands for.
///
/// The order is the pane's, and it is *not* the enum's own declaration order
/// any more: a `Line` sorts by its number, and the `…` sorts between the two
/// lines it stands between — after every line the head painted, before the
/// first line the tail paints. [`Stop::rank`] is that order, spelled once
/// because the enum's derive could not know it: `Tail`'s place is a fact about
/// the block's shape, not about the variant. [`Stops`] is where the shape
/// lives, and the copy reads the order too ([`Stops::span`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stop {
    /// An index into `Message::text().split('\n')`.
    Line(usize),
    /// The `…` a folded block paints, and the first and last source lines it
    /// stands for — the lines with no row of their own on the pane. Which
    /// lines those are is the pane's measure and the block's kind
    /// ([`Fold::shown`] rows) and not the transcript's, which is why the
    /// elision names its own span rather than leaving a reader to count from
    /// the rows around it: the span is what `Enter` copies
    /// ([`Stops::span`]) and what the head and the tail leave between them.
    Tail(usize, usize),
}

impl Stop {
    /// Where this stop sits in the pane's own order.
    ///
    /// `Line(n)` is `(n, 0, 0)`; the `…` before it — the elision stands for
    /// lines at and after `first` and the pane paints it under every line the
    /// head painted — is `(first - 1, 1, last)`. So `Line(n-1) < Tail(n, _) <
    /// Line(n)`, and two elisions order by their own spans. `saturating_sub`
    /// because the key must exist for every value, span or not.
    fn rank(self) -> (usize, u8, usize) {
        match self {
            Stop::Line(line) => (line, 0, 0),
            Stop::Tail(first, last) => (first.saturating_sub(1), 1, last),
        }
    }
}

impl Ord for Stop {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.rank().cmp(&other.rank())
    }
}

impl PartialOrd for Stop {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// The select mode: a cursor over the transcript's *stops*, and the window a
/// pane shows it through.
///
/// `Ctrl-Y` starts it and `Enter` copies, so this is the one road from a pane to
/// the clipboard. What it copies is the transcript, not the rows: a painted row
/// is a wrap of a source line at one terminal's width, and a drag over the
/// screen is the terminal's rectangle — neither is text another program can be
/// handed. `Message::text()` is, and every source line is one line of it, so
/// the copy is whole source lines joined with the newlines the transcript has —
/// a soft wrap never becomes one. A *stop* is a painted row, though: a source
/// line is one stop whether it wraps over one row or five, and the `…` a
/// folded block's cap paints is one stop for every line the fold hid — so
/// stepping through a long result steps through what the pane shows, and a
/// selection that reaches the `…` takes the whole hidden tail.
///
/// The mode is *modal*: while it is on the keys belong to it (`keys::key`
/// routes them before the panes, the way a picker does), so a letter is not
/// typing and `Esc` is not the box's clear.
#[derive(Debug)]
struct Selecting {
    /// The agent whose pane this cursor is over: the mode belongs to one
    /// conversation, and a pane showing another one paints no cursor.
    agent: AgentId,
    /// The cursor: an index into that agent's transcript, and the [`Stop`] it
    /// stands on.
    ///
    /// The second component is a stop and not a bare line index because a stop
    /// is a *painted row*: a block past its kind's number paints one `…` row
    /// for every source line the fold hid, and a cursor that named those lines
    /// one at a time sat on that same row for a press each — the human's "the
    /// selector sits there a while instead of treating the `…` as one line"
    /// (measured: a 30-line result, `Ctrl-Y`, then 22 `↓` presses that all
    /// landed on the `…`). With the hidden tail as one stop, a single `↓` from
    /// the last line the pane painted is the `…`, the next is the first line
    /// of the message after the result, and `↑` walks back the same way.
    ///
    /// Which lines the fold hides is the *pane's* measure, so [`Self::measure`]
    /// is what turns a `Line` into a `Tail`: a hidden line is not a stop of its
    /// own, it is the tail's. Until a pane has painted the mode's rows, no line
    /// is known hidden and every source line is a stop.
    cursor: (usize, Stop),
    /// The other end of a selection while `Shift-↑`/`Shift-↓` extends one.
    /// `None` is a bare cursor, and `Enter` then copies the stop it stands on —
    /// a line, or the whole tail when it is the `…`.
    anchor: Option<(usize, Stop)>,
    /// The width the pane last painted the mode's rows at, so the key road can
    /// tell a line the pane painted from one the fold hid.
    ///
    /// A `Cell` because only the frame knows the pane's measure, exactly as
    /// `top` is: the frame publishes it as it paints, and the keys read it. It
    /// is the pane's width, not the terminal's (the painter caps it at
    /// `MAX_TRANSCRIPT`), so the boundary this measures is the boundary the
    /// painter painted. `None` is a mode no pane has painted yet — and the
    /// state [`Chat::forget_select_measure`] leaves when the terminal changed
    /// size between frames, because the pane *that* frame painted is not the
    /// pane the next one will (finding PM5): either way no line is then known
    /// hidden, and every source line is a stop — the reading that cannot lose
    /// a line the pane would have shown.
    measure: Cell<Option<usize>>,
    /// The pane's window: which message row `top.0`'s chunk starts at, and how
    /// many rows of it the window drops (`top.1`).
    ///
    /// A `Cell` because only the frame knows the pane's measure. The cursor is
    /// the state the keys own; where the pane can show it depends on a width and
    /// a height the keys never see, so the frame places the window as it paints
    /// and leaves the cursor alone. The placement is idempotent, and one a
    /// resize left behind is put right by the next frame or key.
    top: Cell<(usize, usize)>,
}

/// What the select mode's keys do.
///
/// `keys::key` decides *which* key is which (the one keymap, [`ChatKey`]'s
/// reason), and [`Chat::select_apply`] is the one place they run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectKey {
    /// `Ctrl-Y`: open the mode, with the cursor on the newest line. The key
    /// that opens the mode belongs with the keys that work it, and it is the
    /// one [`Chat::start_select`] answers; the others go through
    /// [`Chat::select_apply`].
    Start,
    /// `↑`/`↓` and `PgUp`/`PgDn`: move the cursor `step` stops, positive toward
    /// the newest — one source line the pane painted, or the one `…` a capped
    /// result's hidden tail stands as.
    Move(i64),
    /// `Shift-↑`/`Shift-↓`: move the cursor and keep the selection reaching back
    /// to where it started.
    Extend(i64),
    /// `Home`: the oldest source line in the pane.
    First,
    /// `End`: the newest.
    Last,
    /// `Enter`: put the selection (or the cursor's own line) on the clipboard
    /// and leave the mode.
    Copy,
    /// `Esc`: leave without copying.
    Cancel,
}

/// What `Enter` hands the app: the text to put on the clipboard, and the line
/// mush says once it is there.
///
/// The line is built with the copy because the count of lines, the byte count
/// and *what* was copied are facts about the selection; the clipboard decides
/// only whether the copy worked ([`crate::clipboard::write_text`]).
pub struct Copied {
    /// The transcript's own text, exactly as it is: the selected source lines
    /// joined with the `\n`s they have between them.
    pub text: String,
    /// `copied 12 lines from #1's reply — 1,284 bytes`.
    pub line: String,
}

/// The line the bar reads after Esc cleared the box: what went, and the one key
/// that puts it back. `None` when the box had nothing to lose — Esc on an empty
/// box clears nothing, so there is nothing to name and no road to offer — which
/// is also the caller's guard against taking down a draft that is not there.
fn cleared_line(had_words: bool, images: usize) -> Option<String> {
    let what = match (had_words, images) {
        (false, 0) => return None,
        (true, 0) => "the box".to_string(),
        (true, n) => format!("the box and {}", image_count(n)),
        (false, n) => image_count(n),
    };
    Some(format!("cleared {what} · Ctrl-Z puts it back"))
}

/// One message's rows as the painter built them: the stop of the message's own
/// text each row is the reading of, and the call the row belongs to where it
/// belongs to one.
#[derive(Default)]
struct Rows {
    stops: Vec<Option<Stop>>,
    /// Parallel to `stops`: the call's place in **this** message's batch, for
    /// the rows of a call's own block (its header and its details). A `"tool"`
    /// message marks its payload rows with `Payload`, because the call they
    /// answer is a fact only the caller can walk to (`Message::tool_call_id`);
    /// the caller turns both into [`CallRef`]s.
    calls: Vec<Option<RenderCall>>,
}

impl Rows {
    /// One painted row with the stop it is the reading of and no call of its
    /// own.
    fn push(&mut self, stop: Option<Stop>) {
        self.stops.push(stop);
        self.calls.push(None);
    }

    /// One painted row of this message's own call `at`: the grid's rows are
    /// the call's *header* and *details*, and they are the rows a click may
    /// open or close the call through.
    fn push_call(&mut self, at: usize) {
        self.stops.push(None);
        self.calls.push(Some(RenderCall::Own(at)));
    }

    /// Raise both maps to `rows` painted rows — the rows this message has
    /// pushed into the pane, counted from its own start — with `None`s: a row
    /// that is not the message's own words and belongs to no call (the
    /// reasoning, a picture's label, the blank that closes the message).
    fn grow(&mut self, rows: usize) {
        self.stops.resize(rows, None);
        self.calls.resize(rows, None);
    }
}

/// The call a painted row belongs to, as far as the painter of one message can
/// know it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RenderCall {
    /// A row of this message's own call `usize` (the header, the details).
    Own(usize),
    /// A row of the payload this `"tool"` message answers with.
    Payload,
}

/// The rows one message paints, and the stop each row is the reading of.
///
/// The map is what lets a *stop* be found among painted rows at all: a wrapped
/// row is not a line of the text, and a block the fold paints
/// ([`folded_marked`]) shows fewer rows than its text has lines. `rows` runs
/// parallel to `lines` and is `None` for a row that is not the message's own
/// words — the reasoning, a tool call, a picture label, the blank that closes a
/// message.
#[derive(Default)]
struct Chunk {
    lines: Vec<Line<'static>>,
    rows: Vec<Option<(usize, Stop)>>,
    /// The call each row belongs to, where one does ([`Rows::calls`] resolved):
    /// parallel to `lines`, and the map the pane publishes.
    calls: Vec<Option<CallRef>>,
}

impl Chunk {
    /// The first `rows` rows, for the one caller that wants the part of a
    /// message above a row it already found.
    fn cut(mut self, rows: usize) -> Self {
        self.lines.truncate(rows);
        self.rows.truncate(rows);
        self.calls.truncate(rows);
        self
    }

    /// Append the rows from `skip` on, at most `room` of them.
    fn take_into(self, body: &mut Body, skip: usize, room: usize) {
        let Chunk { lines, rows, calls } = self;
        let rows = lines.into_iter().zip(rows).zip(calls).skip(skip).take(room);
        for ((line, row), call) in rows {
            body.lines.push(line);
            body.rows.push(row);
            body.calls.push(call);
        }
    }
}

/// A pane's rows, and where each row's own text came from.
#[derive(Default)]
struct Body {
    lines: Vec<Line<'static>>,
    /// Parallel to `lines`: `(message index, stop)`, the provenance a [`Chunk`]
    /// carries once the message is known.
    rows: Vec<Option<(usize, Stop)>>,
    /// Parallel to `lines`: the call a row belongs to, where one does — what
    /// [`Painted::calls`] publishes, so a click resolves against the frame
    /// rather than a second walk of the call grid.
    calls: Vec<Option<CallRef>>,
}

impl Body {
    /// Drop the blank rows that close the transcript, if it closes here: at one
    /// row of pane that blank would be the only visible line (finding B4).
    fn trim_trailing_blanks(&mut self) {
        let mut kept = self.lines.len();
        while self.lines[..kept].last().map(|line| line.width()) == Some(0) {
            kept -= 1;
        }
        self.lines.truncate(kept);
        self.rows.truncate(kept);
        self.calls.truncate(kept);
    }

    /// The row the body's bottom edge is reading from, and the rows the pane
    /// painted under it that are nobody's source line — or `None` for a body
    /// whose every row is a call's, a picture's or a blank, where there is no
    /// row for a fold to follow.
    fn anchor(&self) -> Option<Anchor> {
        let at = self.rows.iter().rposition(|row| row.is_some())?;
        Some(Anchor {
            at: self.rows[at].expect("the row the walk just found"),
            below: self.rows.len() - 1 - at,
        })
    }
}

/// The row at a pane's bottom edge, as a fold key needs it: **what** the pane
/// is showing there, not merely how much.
///
/// The row is identified by its provenance — the message index and [`Stop`] a
/// [`Chunk`] carries once the message is known ([`Body::rows`]) — and not by a
/// count of rows from the bottom, because the count is exactly what a fold
/// changes. `Ctrl-O` takes a result's payload to no rows at all and a call's
/// own ask from many rows to one; `Ctrl-T` takes a whole thought out of the
/// turn it decided. A held window is a count ([`Reading::Holding`]), so one of
/// those keystrokes used to slide every line a human had scrolled away from the
/// bottom to read: the count still named "that many rows above the newest
/// line", and the row it named was a different one. The provenance survives the
/// fold the way a count cannot, because it names the source row itself.
///
/// A row that has no provenance — a blank closing a message, a call's own
/// header — is no anchor, and the `below` count is how the walk keeps the
/// position they were read at: the re-base puts that many rows under the
/// anchor again, so the anchor stays where it was on the pane even where the
/// rows under it are not its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Anchor {
    /// The message index and stop of the bottom-most row with a provenance.
    at: (usize, Stop),
    /// Rows the pane painted below it, with no source line of their own.
    below: usize,
}

/// The source lines of one message the pane paints text rows for, or `None` for
/// a message whose text has no row of its own.
///
/// The predicate is the `render_message` arms' own: a user line is always
/// painted (the mark is, even for a message that is only a picture), a reply
/// with no words paints nothing — except a reply of fence lines, which a fence
/// with no body paints as text ([`mush_core::text::markdown_rows`], finding
/// D14) — and a folded block — a tool result, a report, a brief — is painted
/// from its first row: the fold decides *which* rows it paints, so the lines a
/// long block hides behind its `…` are still source lines the copy can take
/// whole. A kind the fold gives no rows at all is the one block whose lines are
/// not stops ([`Stops::of`]). They are one stop, though, not one each:
/// [`Stops`] is where the fold's boundary turns them into [`Stop::Tail`].
fn lines_of(message: &Message) -> Option<Vec<&str>> {
    match message.role.as_str() {
        "user" | "tool" => Some(message.text().split('\n').collect()),
        "assistant" if !message.text().trim().is_empty() => {
            Some(message.text().split('\n').collect())
        }
        _ => None,
    }
}

/// One message's cursor stops at a pane's measure: the source lines the pane
/// painted a row for, and the lines its fold hid behind the one `…`.
///
/// Built from the painter's own wrap walk ([`folded_rows`]), so the boundary
/// the cursor steps over is the boundary the pane painted — never a second wrap
/// with arithmetic of its own that could disagree with the rows on screen.
#[derive(Clone, Copy)]
struct Stops {
    /// The message's source lines.
    lines: usize,
    /// How many of them have a painted row, counted from the first: every line
    /// up to the last painted row's line has one. Without a tail the rest have
    /// no stop at all: that is a block the fold gave no rows (the failure row a
    /// hidden one keeps is line one), and the cursor never lands on a line the
    /// pane did not paint.
    visible: usize,
    /// The source lines the `…` stands for, where the fold painted one — the
    /// span the elision row's own [`Stop::Tail`] carries, read back so the
    /// clamp, the step and the copy agree with the row on the pane.
    hidden: Option<(usize, usize)>,
    /// The first line the fold paints *after* the `…`, where it paints a tail:
    /// the fold's head and tail shape ([`folded_rows`]). `None` with a `hidden`
    /// set is the head-only shape, whose `…` is the newest stop of the block.
    tail_from: Option<usize>,
}

impl Stops {
    /// The stops of one message at the pane's last measure, or `None` for a
    /// message whose text has no row of its own ([`lines_of`]).
    ///
    /// The message's voice decides which block the fold paints and how its rows
    /// are indented ([`folded_block`]); the boundary is then [`folded_rows`]'s,
    /// the painter's own walk, so the cursor steps over the rows the pane
    /// painted. A message the fold never touches — the human's own line, the
    /// reply, the reasoning — has every source line as a stop, which is what
    /// `folded_block`'s `None` says.
    ///
    /// `measure` is `None` for a mode no pane has painted yet: no line is then
    /// known hidden, and every source line is a stop — the reading that cannot
    /// lose a line the pane would have shown. A kind the fold gives no rows at
    /// all is the exception, and it does not wait for a width: the nothing is
    /// the fold's, not the wrap's, so such a block has no stop at any measure.
    ///
    /// `numbers` is the read window's line numbering, where the block is a
    /// payload: it costs the rows columns, so the walk has to be given it to
    /// wrap the block the way the pane did ([`Chat::payload_numbers`]).
    fn of(
        message: &Message,
        voice: Option<Voice>,
        measure: Option<usize>,
        fold: Fold,
        numbers: Option<Numbering>,
    ) -> Option<Stops> {
        let lines = lines_of(message)?.len();
        // Nothing is measured yet: with no tail and no elision every source
        // line is a stop, which is the reading that cannot lose one the pane
        // would have shown. The walk below is what narrows it.
        let mut stops = Stops {
            lines,
            visible: lines,
            hidden: None,
            tail_from: None,
        };
        let Some((kind, head)) = folded_block(message, voice) else {
            return Some(stops);
        };
        // The hidden half of `Ctrl-O`: a kind the fold gives no rows paints no
        // row of its own, and the cursor walks the rows the pane painted — so
        // the message is not a stop ([`lines_of`]'s `None`, for the same
        // reason: a block with no row has nothing to stand on). The one
        // exception is the failure row the fold never gives up
        // ([`Fold::shown`]): it is the block's first source line, and there is
        // no tail behind it — a `…` is part of showing a block, and the hidden
        // state has no head for it to stand behind ([`folded_rows`]). The
        // lines are still in the transcript and come back with the toggle.
        if fold.hides(kind) {
            return fails(kind, message.text()).then_some(Stops {
                lines,
                visible: 1,
                hidden: None,
                tail_from: None,
            });
        }
        let Some(width) = measure else {
            return Some(stops);
        };
        let (_, rows) = folded_rows(head, message.text(), width, kind, fold, numbers);
        // The shape, read off the rows the painter really built: the head's own
        // lines up to the elision, the elision's span, and the tail's first
        // line under it. The walk *narrows* the unmeasured answer, so `visible`
        // starts at zero: seeded with `lines` it would never come down, and
        // every hidden line would read as painted.
        stops.visible = 0;
        for (_, stop) in &rows {
            match stop {
                Stop::Line(line) if stops.hidden.is_none() => {
                    stops.visible = stops.visible.max(line + 1);
                }
                Stop::Line(line) => {
                    stops.tail_from = Some(stops.tail_from.map_or(*line, |from| from.min(*line)));
                }
                Stop::Tail(first, last) => stops.hidden = Some((*first, *last)),
            }
        }
        // The fold always paints at least one row of a kind it shows anything
        // of, so this is a floor rather than a case — but `visible - 1` must
        // have a `visible` to subtract from whatever a caller hands this.
        stops.visible = stops.visible.max(1);
        Some(stops)
    }

    /// Whether the pane painted a row for `line`: every line the head reaches,
    /// and every line the tail paints. The hidden middle is the one gap — the
    /// lines the `…` stands for, which are one stop of their own.
    fn painted(self, line: usize) -> bool {
        line < self.lines
            && (line < self.visible || self.tail_from.is_some_and(|from| line >= from))
    }

    /// The elision's own stop, where this block paints one.
    fn elision(self) -> Option<Stop> {
        self.hidden.map(|(first, last)| Stop::Tail(first, last))
    }

    /// The stop a cursor's line names at this measure: the line itself where
    /// the pane painted a row for it, and the one elision where the fold hid
    /// it.
    fn clamp(self, stop: Stop) -> Stop {
        match stop {
            Stop::Tail(..) => self
                .elision()
                .unwrap_or_else(|| Stop::Line(self.visible - 1)),
            Stop::Line(line) if self.painted(line) => Stop::Line(line),
            Stop::Line(_) => self
                .elision()
                .unwrap_or_else(|| Stop::Line(self.visible - 1)),
        }
    }

    /// The newest stop of the message.
    fn last(self) -> Stop {
        match (self.tail_from, self.elision()) {
            // A tail: the block's own last line, painted four rows down.
            (Some(_), _) => Stop::Line(self.lines - 1),
            // The head-only shape: the `…` is the newest row the pane painted.
            (None, Some(elision)) => elision,
            (None, None) => Stop::Line(self.visible - 1),
        }
    }

    /// The source lines `stop` covers: one line for [`Stop::Line`], and the
    /// whole span the elision stands for — the lines with no row of their own —
    /// for [`Stop::Tail`]. Clamp first ([`Self::clamp`]): an elision on a
    /// message the pane did not clip is not a stop at all.
    fn span(self, stop: Stop) -> (usize, usize) {
        match stop {
            Stop::Line(line) => (line, line),
            Stop::Tail(first, last) => (first, last),
        }
    }
}

/// The first row of a message that is the reading of `stop`, or — for a stop the
/// pane's fold hid — the last row that is the reading of a stop at or before it:
/// the result's `…`, which stands for the tail that did not fit.
fn first_row(rows: &[Option<(usize, Stop)>], message: usize, stop: Stop) -> Option<usize> {
    rows.iter()
        .position(|row| *row == Some((message, stop)))
        .or_else(|| last_row(rows, message, stop))
}

/// The last row that is the reading of `stop`: a wrapped line is several rows,
/// and a window that ends on the cursor's stop wants its end, not its start.
fn last_row(rows: &[Option<(usize, Stop)>], message: usize, stop: Stop) -> Option<usize> {
    rows.iter()
        .rposition(|row| *row == Some((message, stop)))
        .or_else(|| {
            rows.iter().rposition(
                |row| matches!(row, Some((at, row_stop)) if *at == message && *row_stop <= stop),
            )
        })
}

/// One past the last row of a chunk that is the reading of the message's own
/// text. A window the pane's height cut *before* this row is hiding text; one
/// cut at or after it has all the words on screen, whatever else it left below
/// (the picture labels, the blank that closes a message or stands between a
/// call's header block and its payload — where the message painted one: a block
/// the fold hid, and a compact turn whose only rows are its call lines, paint no
/// blank to close).
fn last_text(chunk: &Chunk) -> usize {
    chunk
        .rows
        .iter()
        .rposition(|row| row.is_some())
        .map_or(0, |at| at + 1)
}

/// The rows a window paints the mode on: the row the cursor stands on — the
/// one the frame's own lookup found in this window — and every painted row
/// whose stop the selection covers.
///
/// `at` is that row, [`Chat::select_body`]'s answer for this window: the
/// placement already decided which stop the cursor is on, and a second lookup
/// here could answer with a neighbouring one, painting the cursor on a row the
/// copy does not name.
fn select_rows(
    rows: &[Option<(usize, Stop)>],
    select: &Selecting,
    cursor: (usize, Stop),
    at: usize,
) -> Option<SelectRows> {
    // The row the placement found is a stop's own row; a window with no such
    // row paints no cursor at all, which the caller spells as no `at`.
    let tag = rows[at]?;
    // Every row of the cursor's own stop, not just the one the lookup landed
    // on: a wrapped line is one stop, and every row of it is the cursor.
    let painted: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, row)| row.is_some_and(|row| row == tag))
        .map(|(at, _)| at)
        .collect();
    let selected = match select.anchor {
        Some(anchor) if anchor != cursor => {
            let (from, to) = if anchor < cursor {
                (anchor, cursor)
            } else {
                (cursor, anchor)
            };
            rows.iter()
                .enumerate()
                .filter(|(_, row)| row.is_some_and(|tag| from <= tag && tag <= to))
                .map(|(at, _)| at)
                .collect()
        }
        // A bare cursor is not a selection: the one stop it covers would wear
        // both styles and say nothing the cursor does not.
        _ => Vec::new(),
    };
    Some(SelectRows {
        cursor: painted,
        selected,
    })
}

/// Whether the cursor sits above everything a window shows. A window with no
/// text row in it at all has nothing to be above, and reads as below — the
/// bottom anchoring is the one that ends up showing the cursor.
fn cursor_above(body: &Body, cursor: (usize, Stop)) -> bool {
    match body.rows.iter().flatten().next() {
        Some(&first) => cursor < first,
        None => false,
    }
}

/// One conversation: what has been said, what mush added to it, and what the
/// human is typing.
pub struct Chat {
    /// The system prompt the root conversation runs with. It is not stored in
    /// the session — it names a workspace that may have moved — so it lives
    /// here, next to the transcript it opens.
    system: Message,
    /// Each *subagent's* own system prompt, keyed by id: the prompt its actor
    /// was built with, published once per actor
    /// ([`AgentEvent::SystemPrompt`](crate::agent::AgentEvent::SystemPrompt)).
    ///
    /// The root's is `system` above. A child's cannot be rebuilt here: it names
    /// the workspace the child's own tools resolve paths in, its depth, and
    /// whether it is isolated — facts decided where the child is built, and a
    /// second derivation here would be a second answer to "which prompt does
    /// this agent send". The audit measured what that cost while the root's
    /// prompt stood in for every agent: 3,247 B against a shared leaf's 1,634,
    /// so a focused leaf's meter read 1,613 B ≈ 537 tokens heavier than the
    /// history its actor sends. An agent whose actor has not published one
    /// weighs no prompt: the number is the actor's fact, not this table's
    /// guess.
    systems: HashMap<AgentId, Message>,
    /// The root conversation: what the chat pane shows by default, what the
    /// root actor is sent, and what the context meter weighs.
    root: Vec<Message>,
    /// Each subagent's own transcript, keyed by id. The tree owns which ids
    /// exist; this owns what each one has said.
    agents: HashMap<AgentId, Vec<Message>>,
    /// Lines that are not messages: what mush wrote about an agent.
    notices: Vec<Notice>,
    /// The message box, whose cursor counts graphemes, not chars (finding N2).
    input: Input,
    /// The images attached to the next message, in the order they were
    /// attached. They live beside the box and not in it because they are not
    /// text: the box edits graphemes, and a picture has none. They travel with
    /// the send — [`Chat::take_attachments`] is the send's half — and a
    /// refused send hands them back the way it hands the words back.
    attachments: Vec<Image>,
    /// The draft the box last lost — Esc's clear, a `Backspace` pop, or a
    /// `Ctrl-U` — for `Ctrl-Z` to put back. One slot, not a stack: the key
    /// answers the loss that just happened or nothing at all, and the slot is
    /// spent by the restore, by the send, and by a new chat, so nothing the
    /// human has let go of comes back on a keystroke later.
    lost: Option<Lost>,
    /// Where each conversation's pane is reading from, keyed by the agent whose
    /// transcript it shows. Per conversation because the position is the
    /// human's *reading of one pane*: news about another agent must not move
    /// it, and scrolling one pane must not carry its offset into another's
    /// (finding U3). A pane nobody has scrolled is absent, which is exactly
    /// `Reading::Following` — following costs no state at all.
    reading: HashMap<AgentId, Reading>,
    /// The select mode: the cursor `Ctrl-Y` put over a pane's transcript, or
    /// `None` when the keys are the box's again. One mode at a time, over one
    /// conversation — a pane showing another agent paints no cursor and its
    /// keys are the box's.
    ///
    /// A cursor into a transcript that no longer exists is not a cursor, so
    /// `replace_transcript` drops the mode when it is over the conversation it
    /// replaces, as `clear` does for a new chat. The paint road clamps the
    /// cursor the way the key road does, so a mode left pointing past the rows
    /// by any other road paints the pane rather than taking the frame down
    /// with it.
    select: Option<Selecting>,
    /// The user lines that are *not* the human's, keyed by the index they sit at
    /// in their conversation. Absent is the norm — most of a transcript is the
    /// human's own words — so the default costs nothing and there is no second
    /// copy of the transcript to keep in step with this one. `replace_transcript`
    /// drops an agent's map with it: a restored transcript arrives without its
    /// voices, and the pane then reads the flags the lines carry
    /// ([`unrecorded`]).
    spoken: HashMap<AgentId, HashMap<usize, Voice>>,
    /// The human's words a *busy* agent has not read yet, keyed by the agent
    /// they were sent to, oldest first.
    ///
    /// A nudge to a running agent is parked by its actor and folded in at the
    /// next message boundary (`agent::drain_mailbox`), so the model does not
    /// read the words until that boundary — and a pane that put them in the
    /// transcript at send time painted them *before* the rows of the turn in
    /// flight (see the module doc). They are queued here instead: painted by
    /// [`Self::queued_rows`] as dim `you › ` lines marked `queued`, and landed
    /// by [`Self::land_ready`] when the turn they were sent into is over, or by
    /// [`Self::land_queued`] when the run ends without another one.
    ///
    /// The stored view counts them ([`Self::bounded_transcript`]), unlike
    /// [`Self::spoken`] and [`Self::reading`], because the words are what the
    /// next request carries: the record must hold them from the moment they
    /// are sent, or a crash between the send and the boundary loses exactly
    /// what the send blocks on ([`crate::app::App::deliver`]).
    queued: HashMap<AgentId, Vec<Queued>>,
    /// Each painted tool call's block — the digest (the ask, the paired
    /// result's outcome, and that result's detail rows, [`crate::agent::digest`])
    /// and the rows the ask's own arguments unfold to ([`CallBlock`]) — keyed
    /// like [`Self::spoken`]: the agent, then the index of the line it sits in,
    /// then the call's place in that line's batch. **Both views paint through
    /// this one entry**: the digest row is the call's header in the unfolded
    /// view too, and the compact log differs only in hiding the details and the
    /// payload ([`call_grid`]).
    ///
    /// The arguments are parsed once per call, on the first frame that paints
    /// the call, because that parse is unbounded — H45/H46 removed the caps on
    /// a `write_file`'s `content` — and one 2 MB call cost 104.9 ms *per frame*
    /// in a debug build (finding A13). The same read derives the rows the ask's
    /// own arguments unfold to ([`call_grid::ask_rows`]): the parse is only its
    /// first half, the second is the walk of a writer's every payload line, and
    /// neither depends on the pane, so the entry carries both and the frame
    /// paints rows it did not derive. The *outcome* is the half whose answer
    /// can change after that first frame — the result lands in a later message
    /// — so an entry remembers how long the transcript was when it was read
    /// ([`CachedCalls::at`]), and a call with no outcome yet is read again once
    /// the transcript has grown. A message whose every call already has its
    /// outcome is final and never re-read.
    facts: RefCell<HashMap<AgentId, HashMap<usize, CachedCalls>>>,
    /// The workspace root: what a digested path is shown relative to, and the
    /// directory a command's redundant leading `cd` names
    /// ([`crate::agent::digest`]). It is the agent *root's* workspace, which is
    /// the application's — a subagent's pane paints its own transcript, whose
    /// calls resolved in the child's worktree, but the transcript does not
    /// store which workspace a call ran in, and the root's is the one path this
    /// UI holds.
    workspace: PathBuf,
    /// Each agent's transcript revision: a monotone counter of the changes the
    /// UI's copy of that agent has taken — one per appended line, one per
    /// wholesale replacement, and one per draft an attach client set. `read`
    /// returns it and `edit` compares it, so an edit written against a
    /// transcript (or draft) that has moved on is refused, not guessed at
    /// (M3). It is not the line count: a fold replaces a long transcript with
    /// a short one, and a revision that stepped back would let a stale edit
    /// land.
    revisions: HashMap<AgentId, u64>,
    /// The words the human just sent, waiting for their echo.
    ///
    /// The box is the human's voice and `take_input` is the send; `app::mod`
    /// hands exactly those words back through [`Self::push_message`] on the same
    /// turn, with no event able to arrive in between. So the first user line that
    /// matches them is the human's, and a user line that does not is somebody
    /// else's — the fact that tells a parent's steering apart from the human's
    /// nudge, which is the only thing two such lines differ by.
    pending: Option<String>,
    /// Whether the model's own reasoning is painted above the turn it decided.
    ///
    /// A *view*, hidden when a chat opens: the reasoning is already stored with
    /// the turn in the session file and replayed to the endpoint (a thinking
    /// endpoint refuses a replayed turn without it), so hiding it costs the
    /// conversation nothing — which is why `Ctrl-T` writes no notice and
    /// touches no stored line, and why the first frame mush paints is the dense
    /// one: the rows are asked for rather than pushed away. It lives here,
    /// beside the transcript it hides, rather than in `App`, because every pane
    /// paints through this one transcript and the choice is about the reading,
    /// not about the frame.
    reasoning: bool,
    /// Whether a pane paints the *shown* view — every block at its fold's
    /// number — rather than the compact log (`Ctrl-O`): one line per tool call,
    /// a report and another agent's words at one row each, and a result at none.
    ///
    /// A *view*, in the family of [`Self::reasoning`] and `App`'s zen
    /// (`Ctrl-F`), and **off** when a chat opens: a fresh mush starts in the
    /// compact log, so `Ctrl-O`'s first press at launch is the one that brings
    /// the rows back. `Ctrl-O` changes only what the panes paint, so it is not
    /// said into the conversation and not stored — the rows are still in the
    /// transcript and come back on the next press, and a restart opens compact
    /// again, because it reads the launch default and never a remembered view.
    /// It lives here, beside the transcript it folds, for the same reason the
    /// reasoning view does: every pane paints through this one `Chat`, so one
    /// flip is every pane's. The fold's own rule — a failure is never what the
    /// fold gives up ([`Fold`]) — is what keeps a hidden failure visible; this
    /// flag knows nothing about it.
    output: bool,
    /// The glyph rung every call's mark is painted through: the symbols the
    /// human's font can show, or the ascii rung for a terminal that cannot
    /// ([`Symbols`]).
    ///
    /// A *view* like the two beside it. It is chosen from the locale when the
    /// chat opens ([`Symbols::from_env`]) and `/glyphs ascii` / `/glyphs
    /// symbols` overrules it for the session; it is never stored, never said
    /// into the conversation, and `clear` leaves it alone — the human's choice
    /// outlives the chat it was made in. The settings road the fold numbers are
    /// waiting for is this switch's future home; until then there is no config
    /// key for it.
    symbols: Symbols,
    /// How much of each kind of block this conversation's panes paint: the one
    /// [`Fold`] behind every pane, so two panes cannot fold the same kind to
    /// two numbers — and so a view that sets one has one place to set it.
    fold: Fold,
    /// When the tool call the tree says each agent is running began, keyed by
    /// the agent, for the in-flight row's `… 12s`.
    ///
    /// The *tree* owns the fact — a node's `Phase::Activity` carries the
    /// moment it began in `AgentNode::since`, the same instant the row beside
    /// the pane ages from — and the app hands the pane a copy of it on every
    /// agent event ([`Self::set_call_clock`]). The frame reads the copy
    /// ([`Self::call_age`]), because a call's row is painted from the
    /// transcript and a message has no wall clock: this is the one way the
    /// pane can answer "is it stuck?" without a key. A *view* of a fact the
    /// tree already holds — nothing is stored, and an agent whose phase is not
    /// an activity has no clock here at all.
    call_at: HashMap<AgentId, Instant>,
    /// The tool calls the human has opened or closed by hand, keyed by the
    /// call's own address: the agent, the assistant message's index, and the
    /// call's place in that message's `tool_calls()`.
    ///
    /// `true` is *open* — the call's block paints the conversation's own
    /// numbers even where the conversation is the compact log — and `false` is
    /// *closed*, the same fold one call at a time. An absent entry follows the
    /// conversation, which is why the map opens empty and why `Ctrl-O` still
    /// moves every call the human has not touched.
    ///
    /// Plain `HashMap` and not a `RefCell` like [`Self::facts`]: the cache is
    /// written *during a paint* (from `&self`, which is why it needs the cell),
    /// and this is written by a click, which has `&mut Chat`. The state is the
    /// human's, so it is never derived-and-dropped the way the cache is — the
    /// roads that move or lose a transcript move or drop it, like
    /// [`Self::spoken`].
    open_calls: HashMap<AgentId, HashMap<(usize, usize), bool>>,
}

/// One line the human sent to a busy agent, and the turn it is waiting for.
///
/// `ready_at` is the number of assistant messages the conversation must hold
/// before the line lands — the reply to the request that will read it is the
/// `ready_at`-th (`Chat::queue_message`). A count rather than an index: the row
/// it names may not have landed when the line is queued, and it survives every
/// line that arrives in between without needing its own bookkeeping.
struct Queued {
    message: Message,
    ready_at: usize,
}

/// Every tool call's block in one message, and the length the agent's
/// transcript had when the reading was taken.
///
/// The length is the staleness rule and nothing else: a result lands in a
/// *later* message, so a reading taken while a call was still in flight has no
/// outcome, and the entry is read again on the first frame after the transcript
/// grew. An entry whose calls all have their outcomes cannot change — a recorded
/// result is as immutable as the call, and no transcript road edits a recorded
/// call's arguments — so it is never re-read.
struct CachedCalls {
    at: usize,
    calls: Vec<CallBlock>,
}

/// One tool call as the pane paints it: the digest both views' headers are
/// built from ([`CallFacts`]) and the rows the call's own arguments unfold to
/// under the header ([`call_grid::ask_rows`]).
///
/// The two are one value because they come from the same bytes: a call's
/// arguments are read once into this pair and kept ([`Chat::facts`]), so a
/// frame's header and its block can never be painted from two different states
/// of the call — and the expensive half, the derivation of the rows, is paid
/// once per transcript change rather than once per painted frame (finding A13).
#[derive(Clone)]
struct CallBlock {
    /// The digest: what the call asked, the paired result's outcome and
    /// measure, and the result's own detail rows ([`call_digest`]).
    facts: CallFacts,
    /// The ask's own unfolded rows, before the pane's gutter and columns reach
    /// them ([`call_grid::ask_rows`]).
    rows: Vec<String>,
}

impl Chat {
    pub fn new(system: Message, root: Vec<Message>, workspace: PathBuf) -> Self {
        Self {
            system,
            systems: HashMap::new(),
            root,
            agents: HashMap::new(),
            notices: Vec::new(),
            input: Input::default(),
            attachments: Vec::new(),
            lost: None,
            reading: HashMap::new(),
            select: None,
            spoken: HashMap::new(),
            queued: HashMap::new(),
            facts: RefCell::new(HashMap::new()),
            workspace,
            revisions: HashMap::new(),
            pending: None,
            reasoning: false,
            output: false,
            symbols: Symbols::from_env(),
            fold: Fold::DEFAULT,
            call_at: HashMap::new(),
            open_calls: HashMap::new(),
        }
    }

    /// Whether a pane paints the model's reasoning above the turn it decided.
    pub fn shows_reasoning(&self) -> bool {
        self.reasoning
    }

    /// `Ctrl-T`: show or hide the model's reasoning. A view, so it is not a
    /// change to the conversation and not a thing to say. `clear` deliberately
    /// leaves it alone: the human's choice outlives the chat it was made in.
    pub fn set_reasoning(&mut self, on: bool) {
        self.reasoning = on;
    }

    /// Whether a pane paints the tool output, mush's reports and the briefs.
    pub fn shows_output(&self) -> bool {
        self.output
    }

    /// `Ctrl-O`: the compact log and back — a tool's result at no rows at all
    /// (the call's own line is the event, and its outcome is read from the
    /// result's own sentence), mush's own report about a child or a job and
    /// another agent's words at one row each. A fresh chat already opens in the
    /// compact log ([`Self::new`]), so at launch this key's first press is the
    /// one that brings the rows back. The two states are two [`Fold`] values,
    /// so the same key brings the rows back exactly as they were.
    ///
    /// A view, like [`Self::set_reasoning`]: not a change to the conversation
    /// and not a thing to say, and `clear` deliberately leaves it alone — the
    /// human's choice outlives the chat it was made in. A failure is still
    /// painted in both states, because that rule lives on [`Fold`] and not
    /// here: a hidden failure would be a lie about what happened.
    pub fn set_output(&mut self, on: bool) {
        self.output = on;
    }

    /// The glyph rung the panes paint marks through ([`Symbols`]).
    pub fn symbols(&self) -> Symbols {
        self.symbols
    }

    /// `/glyphs ascii` / `/glyphs symbols`: overrule the locale's rung for this
    /// session. A view, like [`Self::set_output`]: not a change to the
    /// conversation, not stored, and `clear` deliberately leaves it alone.
    pub fn set_symbols(&mut self, symbols: Symbols) {
        self.symbols = symbols;
    }

    /// The fold this conversation's panes paint through: the compact log's
    /// ([`Fold::compact`]) — the launch view — until the human asks for the
    /// conversation's own numbers ([`Self::set_output`]), which is what
    /// `Ctrl-O`'s first press at launch does.
    ///
    /// The reading a message with no per-call choice of its own takes: a call
    /// the human has not touched ([`Self::call_fold`]), and every message that is
    /// not a result ([`Self::message_fold`]). The painter ([`Self::chunk`]) and
    /// the select mode's stop walk ([`Self::stops_at`]) both end here, so a
    /// cursor cannot step over a row the pane did not paint.
    fn painted_fold(&self) -> Fold {
        if self.output {
            self.fold
        } else {
            self.fold.compact()
        }
    }

    /// The fold the call `at` of message `index` paints through: the human's own
    /// choice for that call where they made one ([`Self::toggle_call`]), and the
    /// conversation's fold otherwise.
    ///
    /// The choice is stored as the two states `Ctrl-O` moves between, so a call
    /// opened by a click keeps the conversation's own numbers and a call closed
    /// by one keeps the compact log's, whatever the view around them does.
    fn call_fold(&self, on: AgentId, index: usize, at: usize) -> Fold {
        match self
            .open_calls
            .get(&on)
            .and_then(|calls| calls.get(&(index, at)))
        {
            Some(true) => self.fold,
            Some(false) => self.fold.compact(),
            None => self.painted_fold(),
        }
    }

    /// The fold a whole message paints through: a result message's payload
    /// belongs to the call it answers, so its fold is that call's (`Some`); a
    /// message whose call this transcript no longer holds (a restored session
    /// that kept the answer and lost the turn), and every non-`"tool"` message,
    /// take the conversation's fold.
    fn message_fold(&self, on: AgentId, index: usize, message: &Message) -> Fold {
        if message.role != "tool" {
            return self.painted_fold();
        }
        match self.call_for_result(on, index, message) {
            Some(call) => self.call_fold(on, call.message, call.call),
            None => self.painted_fold(),
        }
    }

    /// The call a result message answers, where the transcript still holds it:
    /// the assistant message that made the call, and the call's place in that
    /// message's batch — **not** the result's own index.
    ///
    /// One walk, read by every road that pairs the two: the payload's own line
    /// numbering ([`Self::payload_numbers`]), the fold a result message paints
    /// through ([`Self::message_fold`]) and the call a payload row names for a
    /// click ([`Self::chunk`]'s `RenderCall::Payload`), so the three cannot
    /// disagree about which call a result answers. The walk goes *backwards*,
    /// so a call id two turns share (a model that repeats `call_1`) reads as
    /// the nearest message that made a call of this id — the reading the
    /// pairing has always had.
    fn call_for_result(&self, on: AgentId, index: usize, message: &Message) -> Option<CallRef> {
        let id = message.tool_call_id.as_deref()?;
        self.transcript(on)[..index]
            .iter()
            .enumerate()
            .rev()
            .find_map(|(at, message)| {
                message
                    .tool_calls()
                    .iter()
                    .position(|call| call.id == id)
                    .map(|call| CallRef { message: at, call })
            })
    }

    /// A click on a tool call's own row: open or close that one call, leaving
    /// every other call in the fold the conversation has it in.
    ///
    /// The call named is the one the frame's own provenance resolved
    /// ([`Painted::calls`]), so this opens the call the pane painted under the
    /// pointer. The choice flips what the call's block shows: one painting the
    /// compact log's single row opens to the shown view's rows, and one already
    /// open closes back to the compact log's — the same two states
    /// [`Self::set_output`] flips for a whole conversation, one call at a time.
    /// The conversation's own fold is not touched: `Ctrl-O` still moves every
    /// call the human has not clicked.
    ///
    /// **Why there is no key for this.** The keyboard's only cursor over a
    /// transcript is `Ctrl-Y`'s select mode, and it walks [`Stop`]s: the
    /// *source lines* of a message, which is what it can copy. A call's header
    /// is not a source line — it is a row the call grid paints from
    /// `Message::tool_calls()` — so `Enter` on it would need either a second
    /// derivation of the grid for the key road (exactly the drift a click
    /// resolves against the frame to avoid) or a redesign of [`Stops`] that
    /// stops walking text. `Ctrl-O` remains the keyboard's whole-conversation
    /// road; this verb is the finer target the human asked for, and it is a
    /// *scope*, not a new state: both folds are the two `Ctrl-O` already has.
    pub fn toggle_call(&mut self, on: AgentId, message: usize, call: usize) {
        // The state the call paints in *now* is the state the click flips it
        // out of: a call the compact log already gave one row opens, and one
        // already open (in the shown view, or by an earlier click) closes.
        let next = match self
            .open_calls
            .get(&on)
            .and_then(|calls| calls.get(&(message, call)))
        {
            Some(open) => !open,
            None => self.call_fold(on, message, call).hides(Kind::Result),
        };
        self.open_calls
            .entry(on)
            .or_default()
            .insert((message, call), next);
    }

    /// The revision of the UI's copy of `agent`'s transcript. A conversation
    /// nobody has changed reads as its own line count, so the first `read` of
    /// a restored one still hands back a token that means something.
    pub fn revision(&self, agent: AgentId) -> u64 {
        self.revisions
            .get(&agent)
            .copied()
            .unwrap_or_else(|| self.transcript(agent).len() as u64)
    }

    /// Advance a revision past `prior`, and never below the number of lines the
    /// copy now holds: monotone across a fold that shrinks the transcript, and
    /// clear about having moved even when the count did not (M3).
    fn advance(&mut self, agent: AgentId, prior: u64) {
        let lines = self.transcript(agent).len() as u64;
        self.revisions.insert(agent, (prior + 1).max(lines));
    }

    /// An empty chat, for this module's own tests.
    #[cfg(test)]
    pub fn bare() -> Self {
        Self::new(
            Message::system("you are mush"),
            Vec::new(),
            PathBuf::from("."),
        )
    }

    /// The system prompt this conversation opens with. Every run is sent it
    /// through [`Self::conversation`]; this is for weighing it on its own.
    #[cfg(test)]
    pub fn system(&self) -> &Message {
        &self.system
    }

    /// `id`'s actor says what its own history opens with: the prompt it was
    /// built with, and the one every request it sends starts from.
    ///
    /// One writer, one reader: the actor emits it
    /// ([`AgentEvent::SystemPrompt`](crate::agent::AgentEvent::SystemPrompt)
    /// when its thread is built) and [`Self::used_weight_for`] weighs it. It is
    /// not stored in the session — a prompt names a workspace that may have
    /// moved, so `session_snapshot` leaves a child's system message out of what
    /// it stores and the actor builds a fresh one on the way back in
    /// (`agent::revive`).
    pub fn learn_system(&mut self, id: AgentId, prompt: Message) {
        self.systems.insert(id, prompt);
    }

    /// The system prompt `id`'s history opens with: the root's own, or the one
    /// the agent's actor published. `None` is "no actor has said yet" — the
    /// root never has to (its prompt is the conversation's) and a child's actor
    /// says it before its first run.
    fn system_for(&self, id: AgentId) -> Option<&Message> {
        if id == AgentId::ROOT {
            Some(&self.system)
        } else {
            self.systems.get(&id)
        }
    }

    /// The root conversation exactly as the actor wants it: the system prompt
    /// first, then what has been said.
    pub fn conversation(&self) -> Vec<Message> {
        let mut messages = Vec::with_capacity(self.root.len() + 1);
        messages.push(self.system.clone());
        messages.extend(self.root.iter().cloned());
        messages
    }

    /// An agent's transcript; the root's is the conversation, every other
    /// agent's its own. An id with nothing said yet reads as empty, so the
    /// caller never has to tell "no node" from "nothing said".
    pub fn transcript(&self, agent: AgentId) -> &[Message] {
        if agent == AgentId::ROOT {
            &self.root
        } else {
            self.agents
                .get(&agent)
                .map(Vec::as_slice)
                .unwrap_or_default()
        }
    }

    /// [`Self::transcript`]'s mutable half, for the two hands the append road
    /// has on it: the line itself and the byte cap's sweep over the payloads
    /// (finding R1). A read does not go through here — `transcript` leaves an
    /// unknown id alone, and this one makes an entry, which a read must not.
    fn transcript_mut(&mut self, agent: AgentId) -> &mut Vec<Message> {
        if agent == AgentId::ROOT {
            &mut self.root
        } else {
            self.agents.entry(agent).or_default()
        }
    }

    /// Append a line to an agent's transcript.
    ///
    /// This is the one place a line's *voice* is decided while it is known: a
    /// user line that is the echo of the words the box just sent is the human's,
    /// and every other user line was written by another agent or by mush (see
    /// [`unrecorded`]).
    ///
    /// It is also the one place a *queued* line lands: the human's words to a
    /// busy agent ([`Self::queue_message`]) join the transcript at the moment
    /// the turn in flight is over — the actor folds a parked nudge in at
    /// exactly that point, "after the previous assistant message and its tool
    /// results, before the next request" (`agent::drain_signals`). The rule
    /// lives in this one door rather than in every road that appends a line,
    /// because two roads would drift and the drift *is* the lie this fixes: a
    /// pane that said the model had read words it had not. Which turn a line
    /// is waiting for is [`Self::turn_over`]'s question, read here after the
    /// append so the row that *ends* a turn counts (`land_ready`): a reply
    /// already on the wire when the human sent comes above their words, not
    /// below them.
    ///
    /// It is also where a dropped-turns note is *placed*: the note reaches the
    /// pane through the same append road every line takes, while its place is
    /// the transcript's front ([`transcript::place_dropped_note`], the one
    /// spelling of that place, shared with the request). The messages it passes
    /// keep their text and their voices; only their indices change, so the
    /// caches keyed by index move with them ([`Self::shift_indices`]).
    ///
    /// And it is where the record's picture payloads are bounded: the byte cap
    /// ([`mush_core::message::IMAGE_BYTES_KEPT`]) gives up the payloads of the
    /// oldest pictures (finding R1) while every entry — its path, its
    /// [`Image::size`], its pixels — stays, for the pane's `▣` row to paint
    /// and the next request to spell. The actor's own history reads the same
    /// rule before it builds a request, so what the pane holds and what travels
    /// are bounded by one fact.
    pub fn push_message(&mut self, agent: AgentId, message: Message) {
        self.append(agent, message);
        // After the append, so the row that *ends* the turn in flight is part of
        // it: a reply with no calls ends it at its own row, and a batch's last
        // result ends it at its own. The map is asked first because a
        // conversation holding nothing (almost every one) owes this no walk of
        // its tail.
        if self.queued.contains_key(&agent) {
            self.land_ready(agent);
        }
    }

    /// Queue the human's line for a *busy* agent: painted at once
    /// ([`Self::queued_rows`]), read by the model at the boundary the actor
    /// folds it in at ([`Self::push_message`], [`Self::land_ready`]). The send
    /// roads are the only callers — an agent at rest has the words inside the
    /// run they start, so its line is appended on the turn
    /// ([`crate::app::App::deliver`]).
    ///
    /// `reply_coming` is the one fact the UI knows and this module does not:
    /// whether a *model call* was in flight when the words were sent. The actor
    /// parks a nudge and folds it in at its next message boundary, so the
    /// request that reads these words is the next one — except that a reply
    /// already on the wire is written *before* that fold (`agent::run_turns`
    /// parks a nudge only after the reply is read), and the pane must paint
    /// that reply above the human's line or it tells the same lie the other way
    /// round, showing the model answering words it had already read. So the
    /// line waits for that reply's turn to end — its own message and every
    /// result of the calls it made — and for nothing else: the boundary is the
    /// same one, counted one turn later.
    pub fn queue_message(&mut self, agent: AgentId, message: Message, reply_coming: bool) {
        // The assistant message the request that reads this line answers from:
        // the one in the transcript now, or the reply in flight. Counted rather
        // than named because the row it names may not have landed yet — and
        // counted in assistant messages, so a later line's boundary is a number
        // too (`land_ready` lands a prefix in send order).
        let assistants = self.assistants(agent);
        let ready_at = assistants + usize::from(reply_coming);
        self.queued
            .entry(agent)
            .or_default()
            .push(Queued { message, ready_at });
        // A line sent into a conversation whose turn is already over is at its
        // boundary from the start: the actor's next iteration begins with the
        // fold. Landing it here is the pane painting it where it will be read,
        // rather than as queued for a turn that has nothing left to say.
        self.land_ready(agent);
    }

    /// An agent's queued lines, oldest first: what the pane paints as waiting
    /// and what the stored view owes the record. The message alone — the
    /// boundary a line waits for is this module's business, not the pane's and
    /// not the file's.
    pub fn queued(&self, agent: AgentId) -> impl Iterator<Item = &Message> {
        self.queued
            .get(&agent)
            .into_iter()
            .flatten()
            .map(|queued| &queued.message)
    }

    /// Land every queued line, whatever it was waiting for: the run is over
    /// (`App::on_agent`), so there is no boundary left to wait for and the
    /// words would be stranded in a hold nothing reaches. Returns whether
    /// anything landed.
    ///
    /// The voice is stated before each line, through the echo rule's own slot:
    /// a queued line is the human's by construction — it is what the box sent —
    /// and by the time it lands, other user lines may have come and gone
    /// through that rule, so it must not depend on what is left in the slot.
    pub fn land_queued(&mut self, agent: AgentId) -> bool {
        let Some(waiting) = self.queued.remove(&agent) else {
            return false;
        };
        for queued in waiting {
            self.land(agent, queued.message);
        }
        true
    }

    /// Land the queued lines whose boundary has been reached: the prefix of the
    /// hold whose assistant message has landed and whose turn is over.
    ///
    /// A prefix and not a filter over the whole list, because the lines are one
    /// conversation's words in the order the human sent them and a later one may
    /// not overtake an earlier one. `ready_at` is non-decreasing in send order —
    /// the count it is computed from only grows — so the first line still
    /// waiting is where the landing stops.
    fn land_ready(&mut self, agent: AgentId) -> bool {
        if !self.turn_over(agent) {
            return false;
        }
        let assistants = self.assistants(agent);
        let ready = self
            .queued
            .get(&agent)
            .map(|waiting| {
                waiting
                    .iter()
                    .take_while(|queued| queued.ready_at <= assistants)
                    .count()
            })
            .unwrap_or(0);
        if ready == 0 {
            return false;
        }
        let Some(mut waiting) = self.queued.remove(&agent) else {
            return false;
        };
        let rest = waiting.split_off(ready);
        for queued in waiting {
            self.land(agent, queued.message);
        }
        if !rest.is_empty() {
            self.queued.insert(agent, rest);
        }
        true
    }

    /// Whether the conversation has no turn in flight: the newest assistant
    /// message has every call it asked for answered, or there is none at all.
    ///
    /// This is the UI's reading of the actor's message boundary — "after the
    /// previous assistant message and its tool results, before the next
    /// request" (`agent::drain_signals`, which parks a nudge for exactly that
    /// point). A turn is its assistant message plus the results of the calls it
    /// made, and the next request is built after all of them have landed.
    fn turn_over(&self, agent: AgentId) -> bool {
        let messages = self.transcript(agent);
        let Some(last) = messages
            .iter()
            .rposition(|message| message.role == "assistant")
        else {
            return true;
        };
        let asked = messages[last].tool_calls().len();
        let answered = messages[last + 1..]
            .iter()
            .filter(|message| message.role == "tool")
            .count();
        answered >= asked
    }

    /// How many assistant messages this conversation holds: what makes
    /// [`Queued::ready_at`] a number that means the same thing before and after
    /// the reply it names.
    fn assistants(&self, agent: AgentId) -> usize {
        self.transcript(agent)
            .iter()
            .filter(|message| message.role == "assistant")
            .count()
    }

    /// One queued line reaches the transcript. The voice is the human's, stated
    /// through the echo rule's own slot rather than assumed: the rule's memory
    /// may have been spent by a line that arrived in between.
    fn land(&mut self, agent: AgentId, message: Message) {
        self.pending = Some(message.text().trim().to_string());
        self.append(agent, message);
    }

    /// [`Self::push_message`]'s body, without the boundary rule — the road a
    /// queued line takes when it lands, so the rule cannot recurse.
    fn append(&mut self, agent: AgentId, message: Message) {
        let prior = self.revision(agent);
        let note = transcript::is_dropped_note(&message);
        if message.role == "user" {
            let index = self.transcript(agent).len();
            let voice = match self.pending.take() {
                Some(words) if words == message.text().trim() => Voice::Human,
                _ => elsewhere(agent, index, &message),
            };
            // A note's voice is read off its flag at paint time
            // ([`unrecorded`]) — and it does not keep the index it arrived at
            // (below), so nothing is recorded for it here.
            if voice != Voice::Human && !note {
                self.spoken.entry(agent).or_default().insert(index, voice);
            }
        }
        let messages = self.transcript_mut(agent);
        let arrived = messages.len();
        if !note {
            messages.push(message);
        } else if let Some(at) = messages.iter().position(transcript::is_dropped_note) {
            // A copy that already carries one keeps one, in the note's own
            // place: the sentence is the same one, and nothing moves.
            messages[at] = message;
        } else {
            messages.push(message);
            transcript::place_dropped_note(messages);
            let at = messages
                .iter()
                .position(transcript::is_dropped_note)
                .unwrap_or(arrived);
            self.shift_indices(agent, at, arrived);
        }

        // The record's picture payloads are bounded as it grows (finding R1):
        // past the byte cap the oldest payloads are given up, and every entry
        // stays — a `▣` row still names the picture and reads its real size
        // ([`Image::size`]). The actor's history reads the same rule before it
        // builds a request, so the copy that travels is bounded by the fact the
        // pane's copy is. A fresh borrow: the one above ends where the note's
        // placement called `&mut self`.
        let messages = self.transcript_mut(agent);
        mush_core::message::retain_image_bytes(messages, mush_core::message::IMAGE_BYTES_KEPT);

        self.advance(agent, prior);
    }

    /// Move every index at or past `from` one step later, because a line that
    /// belongs at `from` arrived at the end of the transcript: the messages it
    /// passed keep their text and their voices and only their indices change.
    ///
    /// Everything keyed by index moves with them — the voices recorded for the
    /// lines the note jumped over, the select cursor, and the calls the human
    /// opened by hand — while a held reading's `up_to` is a count of messages
    /// and moves only when the window reaches past the insertion point. The
    /// summary cache is dropped rather than shifted: it is derived from the
    /// messages themselves (finding A13's parse), so the next paint reads each
    /// call from the index it now sits at. The per-call choices move for the
    /// opposite reason — they are the human's, not a reading of the messages,
    /// and a dropped choice would fold a call out from under the pointer that
    /// opened it.
    fn shift_indices(&mut self, agent: AgentId, from: usize, arrived: usize) {
        if let Some(voices) = self.spoken.get_mut(&agent) {
            let moved: Vec<(usize, Voice)> = voices
                .iter()
                .filter(|(index, _)| (from..arrived).contains(index))
                .map(|(index, voice)| (*index, *voice))
                .collect();
            for (index, voice) in moved {
                voices.remove(&index);
                voices.insert(index + 1, voice);
            }
        }
        if let Some(calls) = self.open_calls.get_mut(&agent) {
            // The call's place *within* its message's batch is untouched — the
            // whole message moved — so only the message's own index changes.
            let moved: Vec<((usize, usize), bool)> = calls
                .iter()
                .filter(|((message, _), _)| (from..arrived).contains(message))
                .map(|(index, open)| (*index, *open))
                .collect();
            for ((message, call), open) in moved {
                calls.remove(&(message, call));
                calls.insert((message + 1, call), open);
            }
        }
        self.drop_facts(agent);
        if let Some(Reading::Holding { up_to, .. }) = self.reading.get_mut(&agent) {
            if *up_to > from {
                *up_to += 1;
            }
        }
        if let Some(select) = self.select.as_mut().filter(|select| select.agent == agent) {
            if select.cursor.0 >= from {
                select.cursor.0 += 1;
            }
            if let Some(anchor) = select.anchor.as_mut() {
                if anchor.0 >= from {
                    anchor.0 += 1;
                }
            }
            let (index, row) = select.top.get();
            if index >= from {
                select.top.set((index + 1, row));
            }
        }
    }

    /// Replace an agent's transcript: the root's is compacted to
    /// `[system, user(summary)]`, a restored one arrives whole. A copy that
    /// carries the dropped-turns note anywhere is placed where the request keeps
    /// it before it is stored ([`transcript::place_dropped_note`]): the note's
    /// provenance is the flag (finding F3) and its place is the transcript's
    /// front (finding A18), so a restored pane and the next request read the
    /// same order.
    ///
    /// The voices this conversation knew go with it: the indices they were keyed
    /// by describe the transcript that is gone, and a stale one would paint
    /// somebody else's line in the wrong voice. What a restored transcript still
    /// says for itself is read back at paint time.
    ///
    /// The select mode goes with it when it is over this conversation: a cursor
    /// into a transcript that no longer exists is not a cursor, and a frame
    /// asked to paint one would index a row the replacement took away. This is
    /// the one road that replaces a transcript, so this is where the mode is
    /// dropped — clamped at paint time as well, for every road that cannot know
    /// it took rows away ([`Chat::painted`]).
    ///
    /// The reading goes too, for the same reason one step out: a held window
    /// is a position in *this* transcript, and its `up_to` is a count of the
    /// messages that transcript had when the human scrolled away. Left behind,
    /// it came back from the dead the moment the replacement grew back past
    /// that count — a window belonging to a conversation that no longer exists,
    /// which the pane's title then read as a live position (finding D15). A
    /// fold *is* a new transcript, and a pane reads a new transcript from the
    /// bottom.
    ///
    /// The queued lines go with it for the same reason as the voices: a queued
    /// line is a *row* of the conversation it was sent into, and a
    /// replacement is a *different* conversation — a fold's summary, or a
    /// restored transcript — not a place the words may be dropped into
    /// afterwards.
    pub fn replace_transcript(&mut self, agent: AgentId, messages: Vec<Message>) {
        let prior = self.revision(agent);
        self.spoken.remove(&agent);
        self.queued.remove(&agent);
        // The readings are keyed by the indices of the transcript that just
        // went, exactly as the voices are: a stale one would label a message
        // with another call's arguments (see the field).
        self.drop_facts(agent);
        // The per-call choices are keyed by the same indices, and they describe
        // the transcript that just went too: a click that opened the call at
        // (3, 0) names a call of the *old* copy, and a replacement is a new
        // conversation.
        self.open_calls.remove(&agent);
        // A hold is a position in the transcript that just went, and a fold is
        // a new transcript: the pane reads it from the bottom (finding D15).
        self.reading.remove(&agent);
        self.pending = None;
        if self
            .select
            .as_ref()
            .is_some_and(|select| select.agent == agent)
        {
            self.select = None;
        }
        // The copy may hold the dropped-turns note anywhere the hand that wrote
        // it left it — a session file holds it where its own trim put it, and
        // the flag is what tells it (finding F3). It is placed where the request
        // keeps it before the pane paints it (finding A18), so a restored pane
        // and the next request read the same order.
        let mut messages = messages;
        transcript::place_dropped_note(&mut messages);
        if agent == AgentId::ROOT {
            self.root = messages;
        } else {
            self.agents.insert(agent, messages);
        }
        self.advance(agent, prior);
    }

    /// Who said the line at `index` of `agent`'s transcript, if a speaker is what
    /// it has. A user line with nothing recorded about it is the human's: that is
    /// what most of a transcript is, and the alternative — recusing the pane from
    /// its own conversation after a restart — is the louder lie.
    fn voice_at(&self, agent: AgentId, index: usize, message: &Message) -> Option<Voice> {
        if message.role != "user" {
            return None;
        }
        Some(
            self.spoken
                .get(&agent)
                .and_then(|voices| voices.get(&index))
                .copied()
                .unwrap_or_else(|| unrecorded(agent, index, message)),
        )
    }

    /// How big one conversation is, in tokens, roughly — the same
    /// three-bytes-per-token heuristic the trimmer uses.
    ///
    /// Derived on read, per agent, and never counted beside the transcript:
    /// there is no push site left to forget, and the human's own words weigh as
    /// soon as they are in the transcript they are in (finding B8). The meter
    /// itself reads the bytes ([`Self::used_weight_for`], against the history
    /// budget, whose boundary is one byte); this is the same sum in the unit a
    /// window is stated in, for a reader that wants that number on its own.
    #[cfg(test)]
    pub fn used_tokens_for(&self, id: AgentId, budget: usize) -> usize {
        self.used_weight_for(id, budget) / mush_core::config::BYTES_PER_TOKEN
    }

    /// The same sum in the budget's own currency: one agent's **own** system
    /// prompt plus its transcript, trimmed to `budget` the way the actor's own
    /// list is ([`Self::bounded_transcript`]) and weighed the one way
    /// [`mush_core::transcript::trim_history`] weighs them. Split from the
    /// token spelling of the same sum so a caller that needs the number in
    /// bytes — the attach gate, asking how much room a picture has left, and
    /// the meter, comparing against the byte boundary every decision uses —
    /// reads the one sum instead of adding the parts up again (two spellings
    /// of one arithmetic is how the budget and the meter drift apart).
    ///
    /// The number is a question about the *next request*: the pane's record is
    /// not trimmed and the next request is not built from it untrimmed, so
    /// weighing the record made the meter say `over` forever on a window whose
    /// fold cannot fit while every request that went out still fitted (finding
    /// A8). The bound is the one the actor itself trims to, so the attach
    /// gate's room is the room the run will find, and the meter's fraction is
    /// the fraction of the request that follows.
    ///
    /// An agent whose prompt has not been published weighs nothing: the number
    /// is the actor's fact, not this table's guess. One whose prompt *has* been
    /// published and that has said nothing yet weighs exactly that prompt — the
    /// window between `AgentEvent::SystemPrompt` and the first `Message` is one
    /// frame wide, and a meter or attach gate that read 0 there would be a
    /// whole prompt short of the request it is pricing (finding D16; the early
    /// return this replaced is why the audit measured 0 against a 3,006-byte
    /// prompt). The prompt counted is the agent's own: the
    /// root's is the conversation's ([`Self::system`], which the root actor is
    /// handed with every run), and a child's is the one its actor published
    /// ([`Self::learn_system`]) — a child's prompt names the child's own
    /// workspace, so only the actor that built it can say what it weighs.
    pub fn used_weight_for(&self, id: AgentId, budget: usize) -> usize {
        self.bounded_transcript(id, budget)
            .iter()
            .map(Message::weight)
            .fold(0, usize::saturating_add)
    }

    /// `id`'s conversation as a request would carry it at the next message
    /// boundary: the system prompt the history opens with, the transcript, and
    /// a trim to `budget` in the shape an actor's own list has (system first,
    /// the opening task after it), with the dropped-turns note put back where
    /// the dropped turns were ([`mush_core::transcript::place_dropped_note`]'s
    /// rule, applied by the trim itself).
    ///
    /// This is the **bounded view**, and it is what [`Self::used_weight_for`]
    /// weighs and what `App::session_snapshot` stores. The pane's own record is
    /// deliberately *not* trimmed and is allowed to be heavier: a cut drops
    /// turns the human still wants to read, and scrolling the conversation they
    /// had is what the pane is for. The two are allowed to differ because they
    /// answer different questions — the pane keeps what was said, this keeps
    /// what the next request pays for — and the pane is the one that can be
    /// reconstructed from nothing, since it is on screen.
    ///
    /// No picture payload is copied into the view (finding R17): the clone
    /// leaves every one behind ([`Message::without_image_payloads`]), because
    /// neither reader sends one — the weigh prices a picture by its pixels or
    /// its stored size, and the session writer writes the placeholder line it
    /// always wrote. Copying them was a memcpy of bytes `Session::save` dropped
    /// a moment later, and a second copy alive for the length of the write.
    ///
    /// The human's queued lines are part of the view ([`Self::queued`]), because
    /// the next request is: the actor folds them in before it asks, so a
    /// bounded view that left them out would price the request a message short
    /// and — the half that matters — a crash between the send and the boundary
    /// would lose the words the send blocks on. They are placed exactly where
    /// the boundary will put them, at the end, so what the file holds and what
    /// the next request sends are the same conversation and a restore reads
    /// them back as the lines they were about to become.
    pub fn bounded_transcript(&self, id: AgentId, budget: usize) -> Vec<Message> {
        let mut messages: Vec<Message> = self.system_for(id).into_iter().cloned().collect();
        messages.extend(
            self.transcript(id)
                .iter()
                .map(Message::without_image_payloads),
        );
        messages.extend(self.queued(id).map(Message::without_image_payloads));
        // The note — the one the trim adds, or the one the copy already carried
        // and the trim moves back into place — is part of the view: a transcript
        // that lost turns says so once, and the stored row and the meter count
        // that line like any other.
        let _ = transcript::trim_history(&mut messages, budget);
        messages
    }

    /// How many lines [`Self::clear`] would drop: the root transcript, every
    /// child's, and the words still queued for a busy agent — because a new chat
    /// empties all of them.
    ///
    /// What the armed `Ctrl-N`'s warning counts, derived on read so the line
    /// cannot disagree with the chat it is about. Notices are not lines: a
    /// failure is the workspace's, not the conversation's, and a count of what
    /// the copy keeps must not claim one. A queued line *is* one — it is in the
    /// record and it weighs on the next request — so a warning that left it out
    /// would promise less than the key takes.
    pub fn lines_to_drop(&self) -> usize {
        self.root.len()
            + self.agents.values().map(Vec::len).sum::<usize>()
            + self.queued.values().map(Vec::len).sum::<usize>()
    }

    /// Ctrl-N: the conversation is gone, the box and the scrollback with it.
    ///
    /// The reasoning toggle is *not* reset: it is a view the human chose, not a
    /// fact about the conversation, and a new chat they cannot read the way
    /// they just asked for is a preference the UI forgot.
    pub fn clear(&mut self) {
        self.root.clear();
        self.agents.clear();
        self.systems.clear();
        self.notices.clear();
        self.reading.clear();
        // The mode is a cursor over a transcript that no longer exists; the
        // mode that survives Ctrl-N would be a cursor over nothing.
        self.select = None;
        self.spoken.clear();
        // The conversation's lines go with it, the queued ones included: they are
        // rows of the chat the key is emptying, and the new chat's first run
        // must not read a request typed at the one before it.
        self.queued.clear();
        self.facts.borrow_mut().clear();
        // The per-call choices describe calls of the conversation that just
        // went — `Ctrl-N` is a new chat, and a map left behind would open a
        // call in it that the human never clicked.
        self.open_calls.clear();
        self.pending = None;
        // The road back goes with the conversation the loss was in: a Ctrl-N
        // that handed a keystroke a draft from the chat that just went would be
        // the same surprise as a sent message coming back.
        self.lost = None;
        // Every counter steps forward rather than resetting to nothing: a
        // client that read a revision before Ctrl-N must not see the same
        // number come back for a different conversation, where its next edit
        // would be accepted as if the transcript had stood still (finding A1).
        // The root is always bumped — its revision is the one a client holds
        // first — and so is every conversation the tree knew, whether or not a
        // change had put an entry in the map (`revision`'s fallback is the line
        // count, which is a token like any other).
        let mut known: Vec<AgentId> = vec![AgentId::ROOT];
        known.extend(self.agents.keys().copied());
        known.extend(self.revisions.keys().copied());
        known.sort_unstable();
        known.dedup();
        for id in known {
            let prior = self.revision(id);
            self.advance(id, prior);
        }
    }

    /// Forget one agent's conversation: the child the history window reaped
    /// (`App::reap_history`), whose node, transcript and stored row all go
    /// together.
    ///
    /// **No archive** (§8.21): the transcript is dropped, not written anywhere,
    /// because an archive is one more lifetime to reason about and the file is
    /// already bounded without it: what a save stores for an agent is the
    /// **bounded view** of its conversation ([`Self::bounded_transcript`]), at
    /// most one trim away from the history budget the run measures against —
    /// the pane's record can be heavier without the store following it (finding
    /// A8), so the file holds `CHILD_HISTORY` such rows plus the root. Dropping
    /// the row drops one child's bounded transcript from the next save.
    ///
    /// Every map in here is keyed by the agent's id, so every one of them goes
    /// with it: the transcript itself, the voices keyed by line index, the
    /// words queued for a busy run that will never read them now, the revision an
    /// attach client edits against, and the pane's reading position. The
    /// notices go too — they are tagged with the agent they were written about,
    /// and only failures are written to the session, so leaving them behind
    /// would keep the file growing with `!` lines about an agent nothing can
    /// open (`Chat::stored_notices`).
    /// revision an attach client edits against, the calls the human had opened
    /// by hand, and the pane's reading position. The notices go too — they are tagged with the agent they were
    /// written about, and only failures are written to the session, so leaving
    /// them behind would keep the file growing with `!` lines about an agent
    /// nothing can open (`Chat::stored_notices`).
    ///
    /// The revision is *dropped* rather than stepped forward the way
    /// [`Self::clear`] steps it, and that is safe only because the id is spent:
    /// a reaped node's number is one `Ids::next_agent` has already passed, so
    /// the `0` a missing entry reads as can never be a token for a live
    /// conversation — and both attach doors refuse an agent the tree does not
    /// have (`App::attach_read`/`attach_edit`) before they compare a revision
    /// at all. Never the root: the window keeps it, and the pane the human
    /// reads is not this method's to empty.
    pub fn forget(&mut self, agent: AgentId) {
        self.agents.remove(&agent);
        self.systems.remove(&agent);
        self.spoken.remove(&agent);
        self.queued.remove(&agent);
        self.drop_facts(agent);
        self.open_calls.remove(&agent);
        self.revisions.remove(&agent);
        self.reading.remove(&agent);
        self.notices.retain(|notice| notice.agent != agent);
    }

    /// A line for the transcript that is not a message: a hint, or a failure.
    /// It concerns the root conversation unless tagged otherwise.
    ///
    /// Test-only now: a line that answers a command goes to the pane the human
    /// is looking at (`/help`'s own arm), so production callers name their
    /// agent through [`Self::note_for`].
    #[cfg(test)]
    pub fn note(&mut self, text: impl Into<String>) {
        self.note_for(AgentId::ROOT, text);
    }

    /// An information line — what a command just did, what a run just hit.
    ///
    /// It belongs to the moment it answers, so it is *chatter*: the agent's next
    /// run ends it ([`Self::clear_notes_for`]), the human's next send ends it
    /// ([`Self::dismiss_said`]), and `SAID_TTL` ends it if neither happens.
    /// Nothing about it is written to the session, because a restart has no
    /// moment to answer. A failure is the opposite and is not written here —
    /// see [`Self::note_error_for`].
    pub fn note_for(&mut self, agent: AgentId, text: impl Into<String>) {
        self.push_notice(agent, NoticeKind::Info, text);
    }

    /// A failure in the root conversation. Test-only now: every production
    /// failure is tagged with the agent it concerns, so the root's goes through
    /// [`Self::note_error_for`].
    #[cfg(test)]
    pub fn note_error(&mut self, text: impl Into<String>) {
        self.note_error_for(AgentId::ROOT, text);
    }

    /// A run failed. This is the line that outlives the run: it is the agent's
    /// own record of its last failure, so a new one replaces the old rather
    /// than piling up beside it — two failures for one agent would disagree
    /// about which is current, and the pane would print both.
    ///
    /// A run the loop guard stopped arrives here too, because that is the shape
    /// an ended run has on the wire. It is not a failure — mush stopped it, and
    /// nothing the model did broke — so it lands as a stop, and it takes the
    /// notice the guard wrote about the same event with it: one event, one line,
    /// and the line that survives is the one that says what happened to the run.
    pub fn note_error_for(&mut self, agent: AgentId, text: impl Into<String>) {
        let text = text.into();
        let stopped = text.starts_with(LOOP_STOP);
        let kind = if stopped {
            NoticeKind::Stopped
        } else {
            NoticeKind::Error
        };
        self.notices.retain(|notice| {
            if notice.agent != agent {
                return true;
            }
            // One failure per agent, and one stop: the newest.
            if notice.kind != NoticeKind::Info {
                return false;
            }
            !(stopped && notice.text.starts_with(LOOP_NOTICE))
        });
        self.push_notice(agent, kind, text);
    }

    /// A run that never ended, said where the human reads it: the agent's row
    /// wears `⚠`, and this is the line under it that says what that means.
    ///
    /// It is the counterpart of [`Self::note_error_for`] for the one ending that
    /// has no event of its own — nothing reported it, because the thing that
    /// would have reported it is the thing that vanished (finding H2). Only the
    /// newest line about an agent is current, so this replaces an earlier
    /// failure, stop or cut-off exactly as a new failure would.
    pub fn note_cut_off_for(&mut self, agent: AgentId, text: impl Into<String>) {
        self.notices
            .retain(|notice| notice.agent != agent || notice.kind == NoticeKind::Info);
        self.push_notice(agent, NoticeKind::CutOff, text);
    }

    /// Forget what mush said about one agent, and say whether it said anything.
    ///
    /// Called when the agent starts a run: a line that answered a command
    /// answered the moment before it, and a failure belongs to the run that is
    /// now being superseded — the agent is either finishing something newer or
    /// it will fail again and say so. Only this agent's lines go: a root
    /// failure is not a child's business and a child's is not the root's
    /// (finding B19).
    pub fn clear_notes_for(&mut self, agent: AgentId) -> bool {
        let before = self.notices.len();
        self.notices.retain(|notice| notice.agent != agent);
        self.notices.len() != before
    }

    /// End every chatter line, wherever it is: the human just did the next
    /// thing, and a line that answered the thing before it is over.
    ///
    /// This is the other half of the lifetime a command's answer has. Its agent
    /// may never run again — a `/help` read once, a diff of work already merged
    /// by hand — and until this existed the line sat in the foot until Ctrl-N,
    /// spending the transcript's rows on a moment nobody was in any more
    /// (finding U8). Every agent's chatter goes, not only the focused one's:
    /// the moment ended for the human, and which pane happened to show the line
    /// is not what makes it stale.
    ///
    /// Failures and stops are deliberately untouched: they are the run's record
    /// of itself, and they age out on their own terms.
    pub fn dismiss_said(&mut self) -> bool {
        let before = self.notices.len();
        self.notices.retain(|notice| !notice.is_chatter());
        self.notices.len() != before
    }

    /// End every chatter line that has outlived `SAID_TTL`, as of `now`.
    ///
    /// The clock is the fallback for a human who does nothing at all: `/help`
    /// read once and then left on a screen for an hour was the finding. Called
    /// from the tick, the same place the bar's own `Info` line expires, so both
    /// of mush's transient lines have one home for their lifetime.
    pub fn expire_said(&mut self, now: u64) -> bool {
        let before = self.notices.len();
        self.notices
            .retain(|notice| !(notice.is_chatter() && now.saturating_sub(notice.at) >= SAID_TTL));
        self.notices.len() != before
    }

    /// Every note this conversation would hand back to a restarted mush: the
    /// failures, oldest first. The information lines are deliberately absent —
    /// they answered a command in a moment that is over, and a restored
    /// `git diff HEAD...mush/2` would name a worktree nobody is looking at.
    ///
    /// The restore's own report of a skipped row is absent too, and for the
    /// opposite reason: it is a reading of the file, not a fact of the
    /// workspace ([`is_restore_report`]).
    pub fn stored_notices(&self) -> Vec<session::StoredNotice> {
        self.notices
            .iter()
            .filter(|notice| notice.kind == NoticeKind::Error)
            .filter(|notice| !is_restore_report(&notice.text))
            .map(|notice| session::StoredNotice {
                agent: notice.agent.0,
                at: notice.at,
                text: notice.text.clone(),
            })
            .collect()
    }

    /// Adopt the failures of a previous process. They are older than anything
    /// this process can write, so they go in front and the oldest-first order
    /// of [`Self::notices_for`] holds without sorting.
    ///
    /// The build is one pass over the rows, back to front: the newest row
    /// about each agent is the one that survives, and reading the file in
    /// reverse means the *first* row about an agent in that direction is it —
    /// the `HashSet` is the one-per-agent rule, not a scan of what was kept so
    /// far. The old shape ran a `retain` over the kept rows *per stored row*,
    /// which is quadratic the moment a file holds a row per agent (a hand
    /// edit, or a version that wrote them without the rule): 20k rows took
    /// 20.3 s and 40k took 70.5 s in a debug build — minutes of a frameless
    /// start from a store of a size the writer itself can produce (finding
    /// IN3). The reversal puts the survivors back in the file's own order,
    /// oldest first.
    ///
    /// A stored report of a skipped row is the one line dropped on the way in:
    /// the open that reads the file re-derives it — or does not, if the file
    /// was fixed — and a line about a state the tree does not hold must not be
    /// painted from a file that only remembers saying it
    /// ([`is_restore_report`], and `App::stored_row_skipped` for the saying
    /// road). An unreadable session keeps its stored line: that notice names a
    /// *file* mush could not read, which is a one-time event, not a reading of
    /// one.
    pub fn restore_notices(&mut self, stored: Vec<session::StoredNotice>) {
        let mut restored: Vec<Notice> = Vec::new();
        let mut seen: HashSet<AgentId> = HashSet::new();
        for notice in stored.into_iter().rev() {
            if is_restore_report(&notice.text) {
                continue;
            }
            // One failure per agent, the newest: two would disagree about which
            // of them is current, exactly as two live ones would, and a file
            // written by hand (or by another version) is not a reason to paint
            // a pane that cannot be read.
            let agent = AgentId(notice.agent);
            if !seen.insert(agent) {
                continue;
            }
            restored.push(Notice {
                agent,
                kind: NoticeKind::Error,
                at: notice.at,
                // A restored failure is one line, whatever it said before it was
                // written: the count is a fact about this process's turns, and
                // the file has no turns to count.
                count: 1,
                text: notice.text,
            });
        }
        restored.reverse();
        self.notices.splice(0..0, restored);
    }

    /// The lines mush wrote about one agent, oldest first. Scoped by
    /// construction: a pane asks for its own agent and can get no other's, so
    /// a root-level failure cannot be rendered into a child's transcript
    /// (finding B19). There is deliberately no unscoped read: a list of every
    /// notice is a list a pane could paint into the wrong transcript.
    pub fn notices_for(&self, agent: AgentId) -> impl Iterator<Item = &Notice> {
        self.notices
            .iter()
            .filter(move |notice| notice.agent == agent)
    }

    /// Every note this pane holds, oldest first, as the rows of a list: when it
    /// happened, what it said, and — because the foot can only ever show two of
    /// its lines — the rest of it, wrapped here rather than clipped, since a
    /// list row cannot wrap itself.
    ///
    /// The list also carries where the newest note *begins*, because a long
    /// note wraps into many rows and the row that says when it happened and how
    /// it started is the head: a reader dropped at the bottom lands mid-sentence
    /// with the age above the fold (finding T7). See [`Notes::newest`].
    pub fn notes_report(&self, agent: AgentId, now: u64, width: usize) -> Notes {
        let mut rows = Vec::new();
        let mut newest = 0;
        for notice in self.notices_for(agent) {
            // The head of the newest note is the last one this loop starts: a
            // later notice, if there is one, moves it down. A note that wraps
            // to no rows at all (an empty text another version stored) leaves
            // the head where it was rather than pointing past the list.
            let head = rows.len();
            // The glyph has one home, beside the kind it marks: this list and
            // the pane's foot paint the same mark for the same kind of line.
            let (mark, _) = notice.kind.mark();
            let age = short_age(Duration::from_secs(now.saturating_sub(notice.at)));
            let lead = format!("{age} {mark}");
            // The lead is part of the first row, so the text is wrapped *inside*
            // what the lead leaves — a continuation row carries the same indent.
            // Wrapping at `width` and then prepending the lead made the very
            // first row `lead` wider than the popup, which is exactly the row
            // that was clipped even on an 80-column popup. Like every other
            // width on this screen, the lead is measured in columns.
            let lead_width = UnicodeWidthStr::width(lead.as_str());
            for (index, line) in wrap_text(&notice.line(), width.saturating_sub(lead_width))
                .into_iter()
                .enumerate()
            {
                if index == 0 {
                    rows.push(format!("{lead}{line}"));
                } else {
                    rows.push(format!("{}{line}", " ".repeat(lead_width)));
                }
            }
            if rows.len() > head {
                newest = head;
            }
        }
        Notes { rows, newest }
    }

    fn push_notice(&mut self, agent: AgentId, kind: NoticeKind, text: impl Into<String>) {
        let text = text.into();
        // One line said twice in a row is one line: an empty reply on five
        // consecutive turns is one fact about the run, and printing it five
        // times spent the foot — the rows the transcript was supposed to have —
        // on one sentence (finding U8). The newest stamp and the count keep the
        // collapsed line honest about how often it happened; a different line
        // in between starts a new one, because then it *is* two moments.
        if let Some(last) = self
            .notices
            .iter_mut()
            .rev()
            .find(|notice| notice.agent == agent)
        {
            if last.kind == kind && last.text == text {
                last.count += 1;
                last.at = session::now_secs();
                return;
            }
        }
        self.notices.push(Notice {
            agent,
            kind,
            at: session::now_secs(),
            count: 1,
            text,
        });
    }

    /// Backdate every line by `seconds`, so a test can reach the far side of
    /// `SAID_TTL` without sleeping. Test-only: nothing in production rewrites a
    /// stamp, and the age a restored failure reports is the age the file says.
    #[cfg(test)]
    pub fn age_notices(&mut self, seconds: u64) {
        for notice in &mut self.notices {
            notice.at = notice.at.saturating_sub(seconds);
        }
    }

    /// Whether the select mode is on, in whichever pane it was started in.
    ///
    /// The keymap's question: while it is on the mode takes the keyboard from
    /// both panes, the way a picker does (finding B2's one home for that
    /// decision).
    pub fn selecting(&self) -> bool {
        self.select.is_some()
    }

    /// The agent whose pane the mode stands over, if it is on — the one read of
    /// the mode's subject, for a caller that has to tell "the mode already
    /// names the pane the human reads" from "the pane moved under it"
    /// (finding D18's focus change).
    pub fn selecting_agent(&self) -> Option<AgentId> {
        self.select.as_ref().map(|select| select.agent)
    }

    /// Leave the select mode without copying anything. The other road out is
    /// `Esc` (which every caller can reach through [`Chat::select_apply`]), and
    /// this one is for a change the mode does not own: `Tab` moves the focus
    /// and an attach client's `focus` moves the pane, and a mode that kept the
    /// keyboard — or a cursor — over a pane nobody is reading would be a modal
    /// with no way out a human can see (finding D18).
    pub fn cancel_select(&mut self) {
        self.select = None;
    }

    /// `Ctrl-Y`: start selecting in the pane `on` shows, with the cursor on the
    /// newest source line — where the pane already is, because it follows the
    /// bottom. For a block the fold clipped, that line is a hidden one and
    /// the frame paints it on the `…`: the tail is the newest stop there, and
    /// the first read of the cursor clamps it onto that stop.
    ///
    /// `Some(line)` is what the bar says when there is nothing to stand on: a
    /// pane with no words yet has no source line, and a mode whose cursor has
    /// nowhere to be is a mode the human cannot copy their way out of.
    pub fn start_select(&mut self, on: AgentId) -> Option<String> {
        match self.last_line(on) {
            Some(cursor) => {
                self.select = Some(Selecting {
                    agent: on,
                    cursor,
                    anchor: None,
                    // The first frame publishes the width it paints the mode's
                    // rows at; until then no line is known hidden.
                    measure: Cell::new(None),
                    // Placed by the first frame, which is what knows the
                    // pane's measure; anywhere above the cursor is the same
                    // answer here.
                    top: Cell::new((0, 0)),
                });
                None
            }
            None => Some("nothing to select in this pane".to_string()),
        }
    }

    /// The newest source line of the newest message that has rows of its own,
    /// if there is one. The fold may hide that line from the pane; the frame then
    /// paints the cursor on the `…`, the tail's own stop.
    fn last_line(&self, on: AgentId) -> Option<(usize, Stop)> {
        let transcript = self.transcript(on);
        (0..transcript.len()).rev().find_map(|index| {
            lines_of(&transcript[index]).map(|lines| (index, Stop::Line(lines.len() - 1)))
        })
    }

    /// The oldest source line of the first message that has rows of its own, if
    /// there is one.
    fn first_line(&self, on: AgentId) -> Option<(usize, Stop)> {
        let transcript = self.transcript(on);
        (0..transcript.len())
            .find_map(|index| lines_of(&transcript[index]).map(|_| (index, Stop::Line(0))))
    }

    /// What the select mode's keys do — the one place they run.
    ///
    /// `Some(copied)` is `Enter`: the copy the caller hands the clipboard, and
    /// the mode left behind with it. `None` is a key that changed the state and
    /// nothing else — and, for `Copy`, a copy that did not happen: the mode is
    /// left because the pane it names has no line left to stand on, so the
    /// caller says so rather than letting the selection vanish in silence
    /// (`App::select_key` owns the bar's line, finding D18).
    pub fn select_apply(&mut self, on: AgentId, key: SelectKey) -> Option<Copied> {
        let Some(cursor) = self.clamped_cursor(on) else {
            // The transcript under the mode has no line left to stand on.
            // `replace_transcript` drops the mode with the rows it replaces, so
            // this is the guard for every other road — an agent reaped out from
            // under the pane, or a state a test built — and leaving is the only
            // honest answer.
            self.select = None;
            return None;
        };
        self.set_cursor(cursor);
        match key {
            // The key that opens the mode is [`Chat::start_select`]'s: the
            // caller never routes it here, and one that arrives anyway has
            // nothing to do — the cursor is already where the mode was started.
            SelectKey::Start => None,
            SelectKey::Cancel => {
                self.select = None;
                None
            }
            SelectKey::Copy => {
                let copied = self.copy(on, cursor);
                self.select = None;
                Some(copied)
            }
            SelectKey::Move(step) => {
                let next = self.step_stop(on, cursor, step);
                self.set_cursor(next);
                None
            }
            SelectKey::Extend(step) => {
                let next = self.step_stop(on, cursor, step);
                if let Some(select) = self.select.as_mut() {
                    // The anchor is where the selection started: the first
                    // extended step plants it on the stop the cursor was on,
                    // and every one after keeps it. A plain move never drops
                    // it, so the selection follows the cursor's end.
                    if select.anchor.is_none() {
                        select.anchor = Some(cursor);
                    }
                    select.cursor = next;
                }
                None
            }
            SelectKey::First => {
                if let Some(first) = self.first_line(on) {
                    self.set_cursor(first);
                }
                None
            }
            SelectKey::Last => {
                if let Some(last) = self.last_line(on) {
                    self.set_cursor(last);
                }
                None
            }
        }
    }

    fn set_cursor(&mut self, cursor: (usize, Stop)) {
        if let Some(select) = self.select.as_mut() {
            select.cursor = cursor;
        }
    }

    /// The width the pane last painted the mode's rows at, if it has
    /// ([`Selecting::measure`]). The one read of the published measure, so the
    /// clamp, the step and the copy all draw the fold's boundary the same way.
    fn measure(&self) -> Option<usize> {
        self.select.as_ref().and_then(|select| select.measure.get())
    }

    /// The terminal changed size between two frames: the width the last frame
    /// painted is the *old* pane's, and the keys of the drain the resize
    /// arrived in must not step by it (finding PM5).
    ///
    /// `App::set_term_size` calls this before it asks the coming frame's own
    /// derivation to publish the new measure, so a key that arrives in the
    /// same drain steps at the size about to be painted. When that frame
    /// paints no transcript at all — a screen below the floor, or a pane with
    /// no inner room — nothing republishes and the measure stays forgotten: a
    /// step then walks source lines, the reading that cannot lose a line the
    /// pane would have shown ([`Selecting::measure`]).
    pub fn forget_select_measure(&mut self) {
        if let Some(select) = self.select.as_mut() {
            select.measure.set(None);
        }
    }

    /// One message's stops at a measure, with the voice the pane paints it
    /// under: the fold a block wears is the message's own kind ([`folded_block`]),
    /// and the block's boundary is the painter's walk ([`folded_rows`]), so the
    /// key road measures the rows the paint road painted — one road, not two.
    ///
    /// The fold is the *same* derivation [`Self::chunk`] paints through
    /// ([`Self::message_fold`]): a call a click opened has more rows than the
    /// compact log gave it, and the cursor must be able to stand on — and copy
    /// — every one of them, and never on a row the pane did not paint.
    fn stops_at(&self, on: AgentId, index: usize, measure: Option<usize>) -> Option<Stops> {
        let message = self.transcript(on).get(index)?;
        let voice = self.voice_at(on, index, message);
        let numbers = self.payload_numbers(on, index, message);
        Stops::of(
            message,
            voice,
            measure,
            self.message_fold(on, index, message),
            numbers,
        )
    }

    /// The cursor as the transcript *and the pane's last paint* are now: a
    /// transcript can shrink under a state that still points into it — a reaped
    /// conversation, or a state a caller built — and neither a key nor a frame
    /// may index past the end; and a line the fold hid is not a stop of its
    /// own, so it becomes the one [`Stop::Tail`] the `…` paints. The nearest
    /// line that still exists is the honest clamp — and `None` when there is no
    /// source line left at all, which drops the mode rather than leaving a
    /// cursor over nothing.
    fn clamped_cursor(&self, on: AgentId) -> Option<(usize, Stop)> {
        let select = self.select.as_ref().filter(|select| select.agent == on)?;
        let measure = select.measure.get();
        let transcript = self.transcript(on);
        let mut index = select.cursor.0.min(transcript.len().checked_sub(1)?);
        loop {
            if let Some(stops) = self.stops_at(on, index, measure) {
                return Some((index, stops.clamp(select.cursor.1)));
            }
            index = index.checked_sub(1)?;
        }
    }

    /// The stop one step older or newer than `cursor`, or `None` at an end of
    /// the transcript.
    ///
    /// The transcript's own lines are not the stops: a line the fold hid is one
    /// of the lines the `…` stands for, and the whole hidden tail is the `…`'s
    /// own stop ([`Stops`]). So forward from the last line the pane painted is
    /// the tail, forward from the tail is the next message's first line, and
    /// backward is the same road reversed.
    fn adjacent(
        &self,
        on: AgentId,
        cursor: (usize, Stop),
        forward: bool,
        measure: Option<usize>,
    ) -> Option<(usize, Stop)> {
        let transcript = self.transcript(on);
        let stops = self.stops_at(on, cursor.0, measure)?;
        if forward {
            if let Stop::Line(line) = cursor.1 {
                // The next line with a row of its own: the head's run, or the
                // tail's. They are not contiguous — the hidden middle sits
                // between them — so each side asks the pane's own shape
                // ([`Stops::painted`]) rather than counting.
                if stops.painted(line + 1) {
                    return Some((cursor.0, Stop::Line(line + 1)));
                }
            }
            // Off the end of a row the pane painted: the `…` is next where one
            // stands ahead of the cursor — it sits under every head row, and
            // behind a tail row there is none (a tail row past the last line is
            // the block's end) — and the next message otherwise.
            if let Some(elision) = stops.elision() {
                if cursor.1 < elision {
                    return Some((cursor.0, elision));
                }
            }
            if let (Stop::Tail(..), Some(from)) = (cursor.1, stops.tail_from) {
                return Some((cursor.0, Stop::Line(from)));
            }
            ((cursor.0 + 1)..transcript.len()).find_map(|index| {
                self.stops_at(on, index, measure)
                    .map(|_| (index, Stop::Line(0)))
            })
        } else {
            match cursor.1 {
                // Back onto the `…` where the pane paints one over this row
                // (the tail's first row), and onto the last head row otherwise
                // (the elision's own predecessor).
                Stop::Tail(..) => Some((cursor.0, Stop::Line(stops.visible - 1))),
                Stop::Line(0) => (0..cursor.0).rev().find_map(|index| {
                    self.stops_at(on, index, measure)
                        .map(|stops| (index, stops.last()))
                }),
                Stop::Line(line) if stops.painted(line - 1) => {
                    Some((cursor.0, Stop::Line(line - 1)))
                }
                Stop::Line(_) => stops.elision().map(|elision| (cursor.0, elision)),
            }
        }
    }

    /// The cursor moved `step` stops, positive toward the newest, stopping at
    /// either end: the oldest and the newest stop are ends of the transcript,
    /// not walls to crash into.
    fn step_stop(&self, on: AgentId, cursor: (usize, Stop), step: i64) -> (usize, Stop) {
        let measure = self.measure();
        let mut cursor = cursor;
        let forward = step > 0;
        for _ in 0..step.unsigned_abs() {
            match self.adjacent(on, cursor, forward, measure) {
                Some(next) => cursor = next,
                None => break,
            }
        }
        cursor
    }

    /// `Enter`: the transcript's own text for the selection, or for the stop the
    /// cursor stands on when there is no selection, plus the line mush says once
    /// the clipboard has taken it.
    ///
    /// The text is the *source lines* joined with `\n` — the separator the
    /// transcript has between them — so a whole message is `Message::text()`
    /// byte for byte, a soft wrap at this pane's width is not a newline, and a
    /// tab is a tab. Every stop's own source is taken: a line is itself, and the
    /// elided tail is every line the fold hid, so a selection that reaches the
    /// `…` gets the whole block however many presses the tail spans — the fold
    /// bounds the frame, never the copy. A folded block — a tool result, a
    /// report, a brief — is copied whole however little of it the pane painted.
    fn copy(&self, on: AgentId, cursor: (usize, Stop)) -> Copied {
        let select = self.select.as_ref().expect("the mode is on");
        let measure = select.measure.get();
        let (from, to) = match select.anchor {
            Some(anchor) if anchor <= cursor => (anchor, cursor),
            Some(anchor) => (cursor, anchor),
            None => (cursor, cursor),
        };
        let transcript = self.transcript(on);
        let mut parts: Vec<&str> = Vec::new();
        let mut covered: Vec<usize> = Vec::new();
        for index in from.0..=to.0 {
            let Some(lines) = transcript.get(index).and_then(lines_of) else {
                continue;
            };
            let Some(stops) = self.stops_at(on, index, measure) else {
                continue;
            };
            // A stop covers a span: one line, or every line the fold hid. The
            // endpoints are clamped at this measure first, so a line a resize
            // has hidden since stands as the tail it now is, and the two ends'
            // spans meet without a gap (a stop's span always continues the one
            // before it).
            let first = if index == from.0 {
                stops.span(stops.clamp(from.1)).0
            } else {
                0
            };
            let last = if index == to.0 {
                stops.span(stops.clamp(to.1)).1
            } else {
                lines.len() - 1
            };
            if first > last {
                continue;
            }
            parts.extend_from_slice(&lines[first..=last]);
            covered.push(index);
        }
        let text = parts.join("\n");
        let what = match covered.as_slice() {
            [one] => match transcript[*one].role.as_str() {
                "user" => "your message".to_string(),
                "tool" => format!("{on}'s tool result"),
                _ => format!("{on}'s reply"),
            },
            many => format!("{} messages", many.len()),
        };
        let count = parts.len();
        let noun = if count == 1 { "line" } else { "lines" };
        let line = format!(
            "copied {count} {noun} from {what} — {} bytes",
            grouped(text.len())
        );
        Copied { text, line }
    }

    /// Where the pane showing `agent` is reading from. A conversation nobody
    /// has scrolled is at the bottom.
    fn reading(&self, agent: AgentId) -> Reading {
        self.reading
            .get(&agent)
            .copied()
            .unwrap_or(Reading::Following)
    }

    /// The human moved the pane showing `agent` by `rows`: positive is older,
    /// and the pane the key acts on is the conversation it shows (finding U3).
    ///
    /// Scrolling away from the bottom *holds* the window the pane now shows, so
    /// the lines that arrive while the human reads are not what the pane
    /// follows. Scrolling back down rejoins the newest line: the rows that
    /// arrived meanwhile are one step further down, and the step that leaves the
    /// held window is the step that takes them.
    pub fn scroll_by(&mut self, agent: AgentId, rows: i64) {
        let messages = self.transcript(agent).len();
        // Nothing said yet: there is no window to hold, and an empty pane stays
        // a pane at the bottom.
        if messages == 0 {
            return;
        }
        let held = self.reading(agent).held(messages);
        let next = match (held, rows) {
            // Already at the bottom, and asked for something below it: there is
            // nothing under the bottom, and the pane still follows.
            (None, rows) if rows <= 0 => return,
            (None, rows) => Reading::Holding {
                offset: rows as usize,
                up_to: messages,
            },
            (Some((offset, up_to)), rows) => {
                // Past the bottom of what the pane was holding: the rows that
                // arrived in the meantime are one step further down, so the step
                // that leaves the held window is the step that rejoins the
                // newest line.
                let moved = (offset as i64 + rows).max(0) as usize;
                if moved == 0 {
                    Reading::Following
                } else {
                    Reading::Holding {
                        offset: moved,
                        up_to,
                    }
                }
            }
        };
        self.reading.insert(agent, next);
    }

    /// Re-base the window `agent`'s pane is holding around the row its bottom
    /// edge was showing, so the fold key that is about to change the rows leaves
    /// that row at that edge: the hold is kept, and the row is the same source
    /// row in the same place on the pane.
    ///
    /// `Ctrl-O` and `Ctrl-T` change how many rows a block paints, and a held
    /// window is a count of rows from the bottom ([`Reading::Holding`]), so one
    /// of those keystrokes used to slide every line a human had scrolled away
    /// from the bottom to read. `anchor` is the row they were reading, taken
    /// from the frame that painted it ([`Painted::anchor`]) together with the
    /// pane's own `width` and `height` ([`super::screen::transcript_measure`]),
    /// and the offset is re-read as the rows the *new* fold paints under that
    /// row.
    ///
    /// The room the frame hands over is the pane's, foot and all, and not the
    /// conversation's: the foot takes the pane's last rows ([`Self::painted`]),
    /// so the walk measures a window a row or two taller than the painted one
    /// and names the same offset all the same — the rows a foot adds sit *under*
    /// the anchor, and cancel out of the count that puts it back at the edge.
    ///
    /// Those rows are counted by painting, not by arithmetic beside the
    /// painter: the held transcript's own bottom window at offset zero, widened
    /// by doubling until the row appears, so a fold that added rows under the
    /// human's place costs a few walks and not one per row. The count is the
    /// painter's count at `width` too: a wrapped row costs what the pane pays
    /// for it, and not what a second wrap thinks it costs.
    ///
    /// The count is a fact about the transcript's rows; the pane's own window
    /// is what lands a row at its edge, and the two are not always the same
    /// number — a build's closing blanks are trimmed before its window is cut,
    /// so an offset can show a row or two other than the count names. The count
    /// and its nearest neighbours are tried, and the offset whose window
    /// publishes the anchor as its own reading of the edge is the one taken:
    /// the re-base is checked against what the pane paints, not against the
    /// count alone.
    ///
    /// A row the fold took away (a result the compact log paints nothing of)
    /// is not there to put back: the position is left exactly as it was, rather
    /// than guessed at or snapped to the bottom.
    ///
    /// Only the pane the frame painted is re-based. Another agent's reading is
    /// a window nobody is looking at, measured at a width and a room this frame
    /// did not lay out; it keeps its count until the human reads it, and the
    /// keys they press there are theirs.
    pub fn re_anchor(&mut self, agent: AgentId, width: usize, height: usize, anchor: Anchor) {
        // A pane at the bottom has nothing to anchor: it follows the newest
        // line, and the fold's own rows are already the newest thing it shows.
        let Some((_, up_to)) = self.reading(agent).held(self.transcript(agent).len()) else {
            return;
        };
        // The first walk is the pane's own room; from there the window doubles,
        // because the rows a fold *added* below the anchor can reach past it.
        // `seen` is the transcript's own beginning: a walk that painted no more
        // rows than the last one has nothing above it to reach.
        let mut height = height.max(1);
        let mut seen = 0usize;
        let rows_below = loop {
            let body = self.window(agent, &self.transcript(agent)[..up_to], width, height, 0);
            if let Some(at) = body
                .rows
                .iter()
                .rposition(|row| row.as_ref() == Some(&anchor.at))
            {
                break Some(body.rows.len() - 1 - at);
            }
            let painted = body.rows.len();
            if painted <= seen {
                break None;
            }
            seen = painted;
            height = height.saturating_mul(2);
        };
        // The row is gone from the whole held transcript — the fold painted it
        // away. A position is the human's; this one cannot be put back, and
        // guessing at another would be a jump they did not ask for.
        let Some(rows_below) = rows_below else {
            return;
        };
        // The rows under the anchor that are not its own stay under it, so the
        // anchor keeps the height on the pane it was read at.
        let want = rows_below.saturating_sub(anchor.below);
        let mut offset = want;
        'near: for step in 0..=2usize {
            // The larger offset first: the pane's window falls *short* of the
            // count where the two differ, so the row that is one row too new at
            // the count is at the edge one step further up.
            for candidate in [want.saturating_add(step), want.saturating_sub(step)] {
                let body = self.window(
                    agent,
                    &self.transcript(agent)[..up_to],
                    width,
                    height,
                    candidate,
                );
                if body.anchor() == Some(anchor) {
                    offset = candidate;
                    break 'near;
                }
            }
        }
        // An offset of zero is still a hold — the bottom of a transcript that
        // may have grown since the human scrolled — because the step that
        // rejoins the newest line is theirs to take, not a view's to take for
        // them.
        self.reading
            .insert(agent, Reading::Holding { offset, up_to });
    }

    /// The rows a pane `height` rows tall and `width` columns wide is showing:
    /// the tail of the agent's transcript, bottom-anchored, with the blank
    /// separator that closes a message trimmed before the window is cut, the
    /// human's unread lines — dim and marked `queued` — under it, and the foot —
    /// the notes mush wrote, capped and counted — pinned under that.
    ///
    /// The trim is what keeps a one-row pane from showing that blank instead of
    /// the message it separates (finding B4); only the tail is built, so a long
    /// session costs the visible rows and not the scrollback.
    ///
    /// A pane painting the select mode publishes the width its rows are made at
    /// ([`Selecting::measure`]) before it clamps the cursor: only the frame
    /// knows the pane's measure, and the key road reads it to tell a line the
    /// pane painted from one the fold hid.
    pub fn painted(&self, pane: &Pane<'_>, width: usize, height: usize) -> Painted {
        // The foot is a foot: at most `FOOT_ROWS`, and never the transcript's
        // last row, so a pane too short for both still has a conversation in
        // it. A pane with nothing said yet has no such row to protect — there,
        // a blank one above mush's own lines would be the least useful row the
        // pane could spend. `scroll` stays the transcript's: the foot does not
        // scroll away, which is what makes it a foot rather than the newest
        // message.
        let transcript = self.transcript(pane.agent);
        let protected = usize::from(!transcript.is_empty());
        let room = FOOT_ROWS.min(height.saturating_sub(protected));
        let foot = self.foot(pane, width, room);
        // The human's unread lines are composed here, between the window and
        // the foot, and their rows come out of the room the window would have
        // had: the block is bottom-anchored like the transcript and pinned like
        // the foot, so neither the window's arithmetic (`body`) nor the foot's
        // cap has to know there is a third block on the pane. Capped twice, as
        // the foot is: `QUEUED_ROWS` rows at most, and never the transcript's own
        // last row — a pane too short for both still has a conversation in it.
        let queued = self.queued_rows(
            pane.agent,
            width,
            QUEUED_ROWS.min(
                height
                    .saturating_sub(foot.lines.len())
                    .saturating_sub(protected),
            ),
        );
        let window = height
            .saturating_sub(foot.lines.len())
            .saturating_sub(queued.len());
        // The window: the select mode's own while it is on this pane, the
        // human's reading otherwise. The mode counts as on only while the
        // transcript still has a line under its cursor: `clamped_cursor` is the
        // key road's clamp, and the frame takes the same one because no frame
        // may index a row that is not there. `None` here — another pane's mode,
        // no mode, or a cursor whose rows a replacement took away — paints the
        // ordinary body, with no cursor and no `Enter copies` clause promising
        // one, which is what keeps a stale state from taking the process down
        // with it (D1).
        let select = self
            .select
            .as_ref()
            .filter(|select| select.agent == pane.agent);
        // The width these rows are painted at, published before the clamp and
        // the body so both read the measure the map below was built at.
        if let Some(select) = select {
            select.measure.set(Some(width));
        }
        let cursor = self.clamped_cursor(pane.agent);
        let mode = select.zip(cursor);
        let (mut body, cursor_at) = match mode {
            Some((select, cursor)) => self.select_body(select, cursor, pane.agent, width, window),
            None => (self.body(pane, width, window), None),
        };
        // The row at the pane's bottom edge, for the fold keys. It is the
        // *reading*'s window's edge, so the mode publishes nothing: the mode's
        // window is placed on the cursor, and the fold is not the mode's to
        // re-base.
        let anchor = match mode {
            None => body.anchor(),
            Some(_) => None,
        };
        // Read before the queued rows and the foot are appended: the mode's
        // rows are transcript rows, and neither the foot nor a queued line —
        // which has no source line to be a stop of — carries the cursor. The
        // row the cursor stands on is the one the placement decided
        // (`select_body`), so the paint and the copy cannot disagree about which
        // stop it is.
        let select_rows = match (mode, cursor_at) {
            (Some((select, cursor)), Some(at)) => select_rows(&body.rows, select, cursor, at),
            _ => None,
        };
        body.lines.extend(queued);
        // The transcript's own provenance, published before the foot is
        // appended: a click on a foot row names no call, and the map stops at
        // the last transcript row (`Painted::calls`).
        let calls = body.calls;
        body.lines.extend(foot.lines);
        let lines = body.lines;

        let mut clauses: Vec<String> = Vec::new();
        // The mode's own line, first because it is the newest thing about the
        // pane: `Ctrl-Y` put the cursor here and the keys that finish the job
        // are not the ones the hint under the pane advertises. The pair named
        // is the one that leaves the mode — nothing else on this screen says
        // which of the two copies.
        if mode.is_some() {
            clauses.push("Enter copies · Esc leaves ".to_string());
        }
        // A pane with no row to spare for the foot's own count line is the case
        // the title exists for: wherever the human looks, the pane says how
        // many lines it is hiding — and names the way to read them, because the
        // count row that carries `· /notes` is exactly the row this pane has no
        // room for.
        if foot.hidden > 0 && !foot.counted {
            clauses.push(format!("{} · /notes ", more_label(foot.hidden)));
        }
        // A pane that is not at the bottom says so. The foot staying put is
        // what makes it a foot, but a window holding rows above the newest line
        // looks exactly like one following it, and the human who scrolled away
        // is the only one who knows they did (finding T10). The rows are the
        // held window's own offset, and the key named is the chat pane's way
        // back down to the newest line. While the mode is on, this is not the
        // reading the pane shows — the mode has its own window — so the clause
        // would be a lie about the rows on screen.
        if mode.is_none() {
            if let Some((offset, _)) = self.reading(pane.agent).held(transcript.len()) {
                clauses.push(format!("scrolled ↑{offset} rows · PgDn "));
            }
        }
        // The clauses are ranked, and a pane that runs out of columns drops
        // them whole from the right — the same rule, and the same function, the
        // agents pane's title and the bar's facts line already use. A title cut
        // mid-word by the border is a count that is not the count: with `Ctrl-Y`
        // open at 40 columns the chat's title ran 64 columns wide and the pane
        // painted ` agent #12 · Enter copies · Esc leaves` — the `+6 more lines`
        // and `/notes` clauses, the pane's own way of saying what it hides, were
        // simply gone (finding D11). Each clause ends in the space that joins it
        // to the next, so the joined line reads as one sentence of clauses.
        //
        // The floor is the pane's own name: a terminal too narrow for one clause
        // still says which conversation the pane is showing. The budget is the
        // measure the rows were laid out at, so a title never outgrows the pane
        // it names.
        let name = if pane.agent == AgentId::ROOT {
            " mush ".to_string()
        } else {
            format!(" agent {} ", pane.agent)
        };
        let title = super::screen::elide(&clauses, "· ", &format!("{name}· "), &name, width);
        Painted {
            lines,
            title,
            select: select_rows,
            anchor,
            calls,
        }
    }

    /// The rows of the human's unread lines for one pane, bottom-anchored in
    /// `room` the way the transcript's window is: one dim line each, wearing the
    /// human's own mark ([`Voice::mark`], so the two cannot drift apart), with
    /// `queued` at the pane's own right edge — the pane's way of saying "sent,
    /// not read yet".
    ///
    /// The mark stands where a call row's measure does (`41L 1.2KB`, the same
    /// right edge) rather than leading the row as a glyph: a `⧗` would need a
    /// slot in the tool glyph table for a fact that is not a tool's, and it
    /// would be a mark the ascii rung cannot show — the word reads on both
    /// rungs, and a row that has no room for it keeps the dim paint, which is
    /// the half of the mark that says *unread*. It is dropped whole rather
    /// than cut, the way a title clause is: a clipped mark is not a mark.
    ///
    /// The rows carry no [`Stop`]: the select mode walks the *transcript*'s
    /// source lines, and a queued line has no index in it — a cursor that stepped
    /// onto one would copy the message at some other index ([`Self::copy`]). So
    /// a queued line is painted and not copied until it lands, which is also the
    /// moment it becomes a line the mode can walk.
    ///
    /// Nothing is said about a line the pane cut off (a paste taller than the
    /// pane): the pane's own reading of the block is bottom-anchored, so what a
    /// cut keeps is the end of what is waiting, and a count row here would
    /// spend a row on arithmetic about rows that are about to leave.
    fn queued_rows(&self, agent: AgentId, width: usize, room: usize) -> Vec<Line<'static>> {
        if room == 0 {
            return Vec::new();
        }
        let mut rows: Vec<Line<'static>> = Vec::new();
        for message in self.queued(agent) {
            let start = rows.len();
            marked(
                &mut rows,
                Voice::Human.mark().0,
                dim(),
                message.text(),
                width,
            );
            // The whole line is dim, its mark included: the pane paints what
            // has not been read yet in the grey it paints mush's own lines in,
            // so a queued row cannot be taken for a turn the model has seen.
            for row in rows.iter_mut().skip(start) {
                for span in &mut row.spans {
                    span.style = dim();
                }
            }
            image_rows(&mut rows, message, width);
            // The first row's own words are the reading here; `Line::width`
            // counts them the way the pane does, so the mark is placed by the
            // measure the row was wrapped at rather than by an assumed one.
            if let Some(first) = rows.get_mut(start) {
                let used = first.width();
                let label = "queued";
                if width >= used + 1 + label.width() {
                    let fill = width - used - label.width();
                    first.spans.push(Span::styled(" ".repeat(fill), dim()));
                    first.spans.push(Span::styled(label, dim()));
                }
            }
        }
        let cut = rows.len().saturating_sub(room);
        rows.drain(..cut);
        rows
    }

    /// The window the select mode's cursor is shown through, placed so the
    /// cursor is on screen — and the row of that window the cursor is painted
    /// on, `None` when even a freshly placed window has no row to paint it on.
    ///
    /// The pane's own reading ([`Reading`]) is not touched: the mode is a
    /// reading of its own, and leaving it puts the pane back where the human
    /// was, not where the cursor ended.
    ///
    /// `cursor` is the caller's clamp of the mode's own ([`Chat::clamped_cursor`]),
    /// never `select.cursor`: the window is placed for the stop the transcript
    /// and the pane's last paint leave, so every index the walk makes names a
    /// row that is there.
    fn select_body(
        &self,
        select: &Selecting,
        cursor: (usize, Stop),
        on: AgentId,
        width: usize,
        height: usize,
    ) -> (Body, Option<usize>) {
        let transcript = self.transcript(on);
        if transcript.is_empty() || height == 0 {
            return (Body::default(), None);
        }
        let start = select.top.get();
        let start = (start.0.min(transcript.len() - 1), start.1);
        let (body, cut) = self.window_from(on, width, height, start);
        if let Some(at) = self.cursor_row(&body, cursor, cut, start, on, width) {
            return (body, Some(at));
        }
        // The window the state carries no longer shows the cursor: the terminal
        // was resized, the transcript moved under it, or the cursor stepped to
        // a stop of the message the window's own top sits in — above the
        // window's first row, which no window that starts lower can show. Put
        // it where the pane can hold it — the cursor's stop at the top when it
        // is above the window, at the bottom when it is below — and leave the
        // placement where the next frame finds it.
        let start = if cursor_above(&body, cursor) {
            self.top_at_cursor(on, width, cursor)
        } else {
            self.top_at_bottom(on, width, height, cursor)
        };
        select.top.set(start);
        let (body, cut) = self.window_from(on, width, height, start);
        let at = self.cursor_row(&body, cursor, cut, start, on, width);
        (body, at)
    }

    /// Which row of a window the cursor is painted on: the cursor's own stop's
    /// first row where the window took it, or — for a stop the message paints
    /// no row for at all — the nearest painted row of the cursor's own message.
    /// `None` is "this window does not show the cursor", which is what makes
    /// the frame place the window again.
    ///
    /// A stop's own row is a fact about the whole message, and the window is
    /// only a slice of it: `place` is where the pane would put the cursor's
    /// stop — [`Self::top_at_cursor`]'s row, its own first row or the nearest
    /// painted stop before it, or the message's first row. A window whose top
    /// begins after that place is not showing the cursor, whatever row it
    /// carries: after any placement the window's first rows are the cursor's
    /// own message, so a step up *inside* that message finds no row at or
    /// before the cursor — but does find the top row, a *neighbouring* stop's
    /// row. Answering with it froze the pane, the cursor painted on a line the
    /// copy did not name — and `Enter` copies the *stop* ([`Self::copy`])
    /// while the pane paints the row, so it handed the human a line they were
    /// never shown. Down the mirror road the cut closes the hole: a cursor
    /// below the window's last row lies in the message the height cut
    /// ([`Self::window_from`]), and `cut` refuses to answer for it.
    ///
    /// A stop the message paints no row for at all — a reply's fence line,
    /// inside a block that has a body — is the exception the fallback below is
    /// for (finding D14): it has no row to be outside the window, so it paints
    /// on the nearest painted row of its own message. The copy is unaffected —
    /// it reads the stop, not the row — so a cursor on a fence line copies the
    /// fence line while sitting on the message's nearest words.
    ///
    /// `cut` is the message whose rows the window's height cut short of its
    /// text: a cut message cannot answer for a hidden line, because the
    /// cursor's stop may be under the cut rather than behind the fold.
    fn cursor_row(
        &self,
        body: &Body,
        cursor: (usize, Stop),
        cut: Option<usize>,
        top: (usize, usize),
        on: AgentId,
        width: usize,
    ) -> Option<usize> {
        // The window took the cursor's own row: the answer almost every press
        // asks for, and one that needs no second render of the message.
        if let Some(at) = body.rows.iter().position(|row| *row == Some(cursor)) {
            return Some(at);
        }
        // A cut message cannot answer for a hidden line (above).
        if cut == Some(cursor.0) {
            return None;
        }
        // Where the pane places the cursor's stop: its own first row, or — a
        // stop the message paints no row for — the nearest painted stop before
        // it, or the message's first row.
        let whole = self.chunk(on, cursor.0, width);
        let place = first_row(&whole.rows, cursor.0, cursor.1).unwrap_or(0);
        if top.0 > cursor.0 || (top.0 == cursor.0 && top.1 > place) {
            return None;
        }
        body.rows
            .iter()
            .rposition(|row| {
                matches!(row, Some((message, stop)) if *message == cursor.0 && *stop <= cursor.1)
            })
            .or_else(|| {
                body.rows.iter().position(|row| {
                    matches!(row, Some((message, stop)) if *message == cursor.0 && *stop >= cursor.1)
                })
            })
    }

    /// The transcript's rows in a window: from `start` — a message, and how many
    /// rows of that message's own chunk to skip — forward, until `height` rows
    /// are filled or the transcript ends.
    ///
    /// The message the height cut is reported, so a caller can tell a window
    /// that stopped at the pane's bottom from one that stopped at the
    /// transcript's end.
    fn window_from(
        &self,
        on: AgentId,
        width: usize,
        height: usize,
        start: (usize, usize),
    ) -> (Body, Option<usize>) {
        let transcript = self.transcript(on);
        let mut body = Body::default();
        let mut cut = None;
        let mut index = start.0;
        let mut skip = start.1;
        while body.lines.len() < height && index < transcript.len() {
            let chunk = self.chunk(on, index, width);
            let room = height - body.lines.len();
            if chunk.lines.len().saturating_sub(skip) > room && skip + room < last_text(&chunk) {
                cut = Some(index);
            }
            chunk.take_into(&mut body, skip, room);
            skip = 0;
            index += 1;
        }
        // A window that reached the transcript's own end trims the blank that
        // closes it, exactly as the following view does (finding B4); a window
        // the pane's height cut has no closing blank to trim.
        if cut.is_none() {
            body.trim_trailing_blanks();
        }
        (body, cut)
    }

    /// The app's copy of the tree's own clock: the moment the phase naming
    /// `id`'s running call began, or `None` when the tree's phase is no longer
    /// an activity (a thought, a fold, an ending).
    ///
    /// One caller, on every agent event ([`crate::app::App`]'s `on_agent`),
    /// which is what keeps this a *copy* and not a second clock to maintain:
    /// the phase is the fact, and this is the pane's reading of it. A phase
    /// the tree refused a status for leaves no clock either — the refusals in
    /// [`crate::app::tree::AgentTree::activity`] are exactly the cases where a
    /// call is not running.
    pub fn set_call_clock(&mut self, id: AgentId, at: Option<Instant>) {
        match at {
            Some(at) => self.call_at.insert(id, at),
            None => self.call_at.remove(&id),
        };
    }

    /// How long the call `on` is running has been running, where this message
    /// is the one that made it: `None` for every other message.
    ///
    /// A run executes the calls of its newest assistant message, so the call
    /// the tree's phase names is always the newest *call-bearing* message's own
    /// — and no older message is asked: a result-less call further up is a
    /// transcript that lost its ending (a restored session, a reaped actor),
    /// and the clock belongs to the phase that named the newest call. The age
    /// itself is the tree's, read here so the row moves with the frame the tick
    /// already owes while anything runs ([`crate::app`]'s `DOT_PERIOD`).
    fn call_age(&self, on: AgentId, index: usize) -> Option<Duration> {
        let started = *self.call_at.get(&on)?;
        let newest = self
            .transcript(on)
            .iter()
            .rposition(|message| !message.tool_calls().is_empty())?;
        (newest == index).then(|| started.elapsed())
    }

    /// The file window a message's payload is, where the pane can prove it is
    /// one: the transcript's own pairing ([`Message::tool_call_id`]) walked
    /// *back* to the call that made it — the window is the call's fact, and the
    /// payload's lines are the result's ([`payload_numbers`]) — or `None` for
    /// every message that is not a read's window.
    ///
    /// The pairing is [`Self::call_for_result`]'s, not a second walk: a click
    /// resolves a payload row through the same pairing that decides the row's
    /// own line numbers, so the numbers a row wears and the call a click on it
    /// names cannot come from two different readings. The `get` is the guard
    /// for a state a test could build — an address past the batch it names —
    /// and not for a road the transcript writes.
    fn payload_numbers(&self, on: AgentId, index: usize, message: &Message) -> Option<Numbering> {
        let call = self.call_for_result(on, index, message)?;
        let call = self.transcript(on)[call.message]
            .tool_calls()
            .get(call.call)?;
        payload_numbers(call, message.text())
    }

    /// Both views' reading of every tool call in one message: the ask, the
    /// outcome of the result the transcript pairs with the call, that result's
    /// detail rows, and the rows the call's own arguments unfold to under its
    /// header — computed once per call and kept ([`CallBlock`]).
    ///
    /// The pairing is the transcript's own ([`Message::tool_call_id`]): the
    /// result of a call is the `tool` line after it that carries the call's id,
    /// never a neighbouring line's. The two are painted in *different*
    /// messages, which is why the outcome cannot be read off the call's own
    /// message: a call whose result has not landed reads as `None` and paints
    /// no arrow — and that is the one entry not kept for good, because the
    /// result lands in a message appended later ([`CachedCalls`]).
    ///
    /// The value is the whole reading, never cut to a budget: the pane that
    /// paints it owns the columns ([`call_grid`]), and the reading is the same
    /// at every width, which is what lets it be cached in the first place.
    fn call_blocks(&self, on: AgentId, index: usize, message: &Message) -> Vec<CallBlock> {
        let transcript = self.transcript(on);
        let mut cached = self.facts.borrow_mut();
        let by_index = cached.entry(on).or_default();
        if let Some(entry) = by_index.get(&index) {
            let settled = !entry.calls.iter().any(|call| call.facts.outcome.is_none());
            if settled || entry.at == transcript.len() {
                return entry.calls.clone();
            }
        }
        let calls: Vec<CallBlock> = message
            .tool_calls()
            .iter()
            .map(|call| CallBlock {
                facts: call_digest(
                    &call.function.name,
                    &call.function.arguments,
                    result_for(transcript, index, &call.id),
                    &self.workspace,
                ),
                // The ask's own rows, from the same argument bytes the digest
                // just read: the one place the pair is made, so a cached block
                // can never hold one call's facts beside another's rows.
                rows: call_grid::ask_rows(&call.function.name, &call.function.arguments),
            })
            .collect();
        by_index.insert(
            index,
            CachedCalls {
                at: transcript.len(),
                calls: calls.clone(),
            },
        );
        calls
    }

    /// Drop an agent's digested tool calls: what they are keyed by — the
    /// transcript's indices — or the calls behind them belong to a transcript
    /// that has gone. The same four roads [`Self::spoken`] takes, taken beside
    /// it, because the two are keyed by the same indices and one of them
    /// labels the indices the other voices.
    fn drop_facts(&self, agent: AgentId) {
        self.facts.borrow_mut().remove(&agent);
    }

    /// One message's rows, with the message and stop each came from.
    fn chunk(&self, on: AgentId, index: usize, width: usize) -> Chunk {
        let message = &self.transcript(on)[index];
        let voice = self.voice_at(on, index, message);
        let fold = self.message_fold(on, index, message);
        // The calls' own reading: one block per call — the digest that is the
        // header of both views and the rows the ask's own arguments unfold to
        // under it, the script a `shell` carries, each result's details
        // and its payload — the compact log hides all but the one header row
        // ([`call_grid`]).
        let blocks = self.call_blocks(on, index, message);
        // The two facts the transcript does not carry but the frame does: the
        // read window this message's payload is, and the message's own share of
        // the agent's running call. Both are read at the frame the pane is
        // painting, which is what lets them move without the transcript moving.
        let numbers = self.payload_numbers(on, index, message);
        // The fold each of this message's own calls paints through: one entry
        // per entry of `tool_calls()`, the human's click where they made one
        // ([`Self::call_fold`]). The reply and the reasoning above the calls
        // keep the message's own `fold`.
        let folds: Vec<Fold> = (0..message.tool_calls().len())
            .map(|at| self.call_fold(on, index, at))
            .collect();
        // The call a payload this message paints answers, where the transcript
        // still holds it: the pairing the `Payload` rows are resolved through,
        // so a click on a payload row names the *assistant* message
        // ([`Self::call_for_result`]).
        let paired = self.call_for_result(on, index, message);
        // Whether the previous message is another result — or there is no
        // previous message at all — so a run of results gets one leading blank
        // before its first payload and none inside itself: the blank rule's
        // second fact from outside this message ([`render_message`]).
        let preceded_by_result = index
            .checked_sub(1)
            .and_then(|previous| self.transcript(on).get(previous))
            .map_or(true, |previous| previous.role == "tool");
        // Whether the next message is another result: the blank rule's one
        // fact from outside this message ([`render_message`]).
        let followed_by_result = self
            .transcript(on)
            .get(index + 1)
            .is_some_and(|next| next.role == "tool");
        let mut lines = Vec::new();
        let painted = render_message(
            &mut lines,
            message,
            voice,
            width,
            self.reasoning,
            fold,
            &folds,
            self.symbols,
            &blocks,
            self.call_age(on, index),
            numbers,
            preceded_by_result,
            followed_by_result,
        );
        debug_assert_eq!(
            lines.len(),
            painted.stops.len(),
            "one map entry per painted row"
        );
        let calls = painted
            .calls
            .into_iter()
            .map(|call| match call {
                // The grid's rows are the call's own, and the message they sit
                // in is this one.
                Some(RenderCall::Own(at)) => Some(CallRef {
                    message: index,
                    call: at,
                }),
                // A payload row belongs to the call its result answers, in
                // whichever message made it; `None` where the transcript no
                // longer holds that message, so the row is nobody's to click.
                Some(RenderCall::Payload) => paired,
                None => None,
            })
            .collect();
        Chunk {
            lines,
            rows: painted
                .stops
                .into_iter()
                .map(|stop| stop.map(|stop| (index, stop)))
                .collect(),
            calls,
        }
    }

    /// The window's top with the cursor's own stop as its first row: where the
    /// stop begins in its message. A tail the fold hid begins at the `…`, which
    /// is the row that stands for it.
    fn top_at_cursor(&self, on: AgentId, width: usize, cursor: (usize, Stop)) -> (usize, usize) {
        let chunk = self.chunk(on, cursor.0, width);
        (
            cursor.0,
            first_row(&chunk.rows, cursor.0, cursor.1).unwrap_or(0),
        )
    }

    /// The window's top with the cursor's own stop as the pane's last row: the
    /// rows above it, walked back until the pane is full.
    ///
    /// When the transcript's own beginning is closer than the pane's top there
    /// is nothing above the start to fill a pane with, and the window is the
    /// transcript's first rows instead — a half-empty pane under the cursor
    /// would read as a gap in the conversation that is not there.
    fn top_at_bottom(
        &self,
        on: AgentId,
        width: usize,
        height: usize,
        cursor: (usize, Stop),
    ) -> (usize, usize) {
        let want = height.saturating_sub(1);
        let head = self.chunk(on, cursor.0, width);
        // The cursor's stop's last row is the window's last row, so the rows
        // above the window are everything before it.
        let mut above = last_row(&head.rows, cursor.0, cursor.1).unwrap_or(0);
        let mut blocks: Vec<(usize, Chunk)> = vec![(cursor.0, head.cut(above))];
        let mut index = cursor.0;
        while above < want && index > 0 {
            index -= 1;
            let chunk = self.chunk(on, index, width);
            above += chunk.lines.len();
            blocks.push((index, chunk));
        }
        if above < want {
            return (0, 0);
        }
        let mut skip = above - want;
        for (index, chunk) in blocks.iter().rev() {
            if skip < chunk.lines.len() {
                return (*index, skip);
            }
            skip -= chunk.lines.len();
        }
        (0, 0)
    }

    /// The transcript itself, without the foot: the rows the conversation fills
    /// in `height`, newest at the bottom — or, while the human is holding a
    /// window, the rows they are holding, with everything that arrived since
    /// still below them (finding U3).
    fn body(&self, pane: &Pane<'_>, width: usize, height: usize) -> Body {
        let transcript = self.transcript(pane.agent);
        // Which conversation this window is made of, and how far above its
        // bottom it starts. Holding is a fact about the human's reading, so it
        // is read here rather than guessed from the rows.
        let (messages, scroll) = match self.reading(pane.agent).held(transcript.len()) {
            Some((offset, up_to)) => (&transcript[..up_to], offset),
            // The transcript the pane was holding is gone: a fold replaced it,
            // or the session was restored with less. Falling back to the bottom
            // is the only position that still means something.
            None => (transcript, 0),
        };

        // A pane with nothing in it says what it is waiting for rather than
        // being blank.
        if messages.is_empty() && self.notices_for(pane.agent).next().is_none() {
            return waiting(pane, width, height);
        }

        self.window(pane.agent, messages, width, height, scroll)
    }

    /// The tail of `messages` a window `height` rows tall shows: the newest rows
    /// at the bottom, `scroll` rows of older ones above them — the walk
    /// [`Self::body`] paints a pane through, and the one [`Self::re_anchor`]
    /// measures a held window's rows with.
    ///
    /// Split out so the two are one walk and not two readings of one
    /// transcript: a re-base that counted the rows below a row itself, with a
    /// wrap of its own, would land the row on a pane the frame did not paint.
    fn window(
        &self,
        agent: AgentId,
        messages: &[Message],
        width: usize,
        height: usize,
        scroll: usize,
    ) -> Body {
        // Built back to front and then reversed: each chunk is one message's
        // rows in their own order, and the pane is anchored at the bottom, so
        // the newest line is the one that must be there.
        //
        // `want` counts the blanks the trim below will drop as well: they are
        // the newest message's closing rows, and a build that stopped a blank
        // short of the window left the window anchored one row too low — the
        // offset then named a row the pane did not show, which is a scroll that
        // does not move (a step up and a step down landing on the same rows).
        let want = height + scroll;
        let mut chunks: Vec<Chunk> = Vec::new();
        let mut count = 0usize;
        let mut closing = 0usize;

        for index in (0..messages.len()).rev() {
            if count >= want + closing {
                break;
            }
            let chunk = self.chunk(agent, index, width);
            if chunks.is_empty() {
                // The rows the build ends with are the newest message's, so
                // this is the count of blanks `trim_trailing_blanks` will take
                // off the bottom of it.
                closing = chunk
                    .lines
                    .iter()
                    .rev()
                    .take_while(|line| line.width() == 0)
                    .count();
            }
            count += chunk.lines.len();
            chunks.push(chunk);
        }

        let mut body = Body::default();
        for chunk in chunks.into_iter().rev() {
            chunk.take_into(&mut body, 0, usize::MAX);
        }
        body.trim_trailing_blanks();

        // Anchor the window at the bottom: the newest `height` rows, with
        // `scroll` rows of older ones above them. Building backwards means the
        // last chunk can overshoot `want`, so the window cannot be assumed to
        // be exactly `want` rows — deriving the start from what was built is
        // the only arithmetic that is right in both cases. Taking `0` when it
        // overshot painted the *oldest* rows of the window, which made a
        // message taller than the pane freeze the view and hide its own end.
        let start = body.lines.len().saturating_sub(height + scroll);
        body.lines.drain(..start);
        body.rows.drain(..start);
        body.calls.drain(..start);
        body.lines.truncate(height);
        body.rows.truncate(height);
        body.calls.truncate(height);
        body
    }

    /// The rows of the foot, capped at `room` and counted, in the order the pane
    /// paints them: the notes as they happened, then the run in flight, then a
    /// failure — the last two are the ranked pair finding B12 pinned at the
    /// bottom of the pane.
    ///
    /// Which of them survive the cap is a different question from the order they
    /// are painted in, and it is ranked the same way: a failure is never spent on
    /// a hint, and among the hints the newest is the one kept — anything else
    /// would be a foot that drops today's line to keep last week's. What did not
    /// fit is one row of arithmetic, so the count is a decision and not a
    /// discovery.
    fn foot(&self, pane: &Pane<'_>, width: usize, room: usize) -> Foot {
        let notices: Vec<&Notice> = self.notices_for(pane.agent).collect();
        let alert = notices
            .iter()
            .rposition(|notice| notice.rank() == Rank::Alert);
        let said = notices.len() - usize::from(alert.is_some());

        // Blocks in paint order, each with the order it is worth keeping in:
        // lower is less hideable, and whether the block is a note (something
        // `/notes` could read back) or the derived activity line.
        let mut blocks: Vec<Vec<Line<'static>>> = Vec::new();
        let mut worth: Vec<usize> = Vec::new();
        let mut is_note: Vec<bool> = Vec::new();
        let mut said_at = 0usize;
        for (at, notice) in notices.iter().enumerate() {
            if Some(at) == alert {
                continue;
            }
            // Newest first among these: `said` is how many there are, so the
            // last one gets the lowest rank.
            worth.push(2 + (said - 1 - said_at));
            said_at += 1;
            blocks.push(footnote_lines(notice, width));
            is_note.push(true);
        }
        if let Some(words) = &pane.words {
            worth.push(1);
            // The foot says what the run is doing, in the words the row beside
            // it already shows ([`Pane::words`], the phase's own derivation) —
            // `thinking.` for a model call, the tool's own label for a call in
            // flight, `waiting on results.` for a run parked in a `wait`, the
            // fold's sentence for a fold — with the beat's dots behind them.
            //
            // Finding U7 ruled that `working` may not claim a model call that
            // is not happening, and its fix was to paint *nothing* over a
            // parked `wait`. That mechanism is superseded: silence made the
            // pane tell a human less than the row beside it, and `waiting on
            // results.` cannot be mistaken for a model call either.
            blocks.push(vec![Line::from(Span::styled(
                dotted(words, pane.spin),
                Style::default().fg(Color::Cyan),
            ))]);
            // Derived from a phase, so not a note: hiding it promises nothing
            // `/notes` can answer, and counting it made a busy agent with no
            // notices at all claim lines that do not exist.
            is_note.push(false);
        }
        if let Some(at) = alert {
            worth.push(0);
            blocks.push(footnote_lines(notices[at], width));
            is_note.push(true);
        }

        let rows: Vec<usize> = blocks.iter().map(Vec::len).collect();
        let total: usize = rows.iter().sum();
        // More lines than a foot may show: one row of what is left is spent on
        // saying so. The transcript keeps the row that arithmetic costs it, and
        // a pane with a single row to spare gets the line itself — the count is
        // worth less to a human than the note it counts, and the title can say
        // it instead.
        let mut budget = if total <= FOOT_NOTE_ROWS {
            total.min(room)
        } else if room >= 2 {
            FOOT_NOTE_ROWS.min(room - 1)
        } else {
            room
        };
        let mut order: Vec<usize> = (0..blocks.len()).collect();
        order.sort_by_key(|index| worth[*index]);
        let mut keep = vec![0usize; blocks.len()];
        for index in order {
            let kept = rows[index].min(budget);
            keep[index] = kept;
            budget -= kept;
        }
        let shown: usize = keep.iter().sum();
        // The count is the notes that are not painted, not every foot row: the
        // activity line is derived and always rebuildable, so a count that
        // included it would name lines `/notes` cannot show.
        let hidden: usize = (0..blocks.len())
            .filter(|index| is_note[*index])
            .map(|index| rows[index] - keep[index])
            .sum();
        // The count row needs a row the pane has; without both, the title says
        // it instead.
        let counted = hidden > 0 && shown < room;

        let mut lines = Vec::with_capacity(shown + usize::from(counted));
        if counted {
            lines.push(Line::from(Span::styled(
                format!("  {} · /notes", more_label(hidden)),
                dim(),
            )));
        }
        for (index, block) in blocks.into_iter().enumerate() {
            lines.extend(block.into_iter().take(keep[index]));
        }
        Foot {
            lines,
            hidden,
            counted,
        }
    }

    /// The message box, for painting it.
    pub fn input(&self) -> &Input {
        &self.input
    }

    /// Put text in the box at the cursor: a paste, delivered whole.
    pub fn insert(&mut self, text: &str) {
        self.input.insert(text);
    }

    /// Attach one image to the next message. The gate that decides whether an
    /// image may ride at all is [`crate::app::App::attach_image`]'s, not this
    /// one's: the box holds what the human asked for, and the app says what
    /// cannot be carried.
    pub fn attach(&mut self, image: Image) {
        self.attachments.push(image);
    }

    /// The images waiting to be sent, oldest first.
    pub fn attachments(&self) -> &[Image] {
        &self.attachments
    }

    /// Take the attachments out, as a send does. Like [`Self::take_input`], a
    /// send that does not land gives them back
    /// ([`Self::restore_attachments`]).
    pub fn take_attachments(&mut self) -> Vec<Image> {
        std::mem::take(&mut self.attachments)
    }

    /// Put attachments back in the box after a send that did not land: the
    /// human's pictures are not something they should have to paste again.
    pub fn restore_attachments(&mut self, images: Vec<Image>) {
        self.attachments = images;
    }

    /// Take the box's text out, as a send does. The words are remembered until
    /// their echo arrives, so the line that comes back is painted as the human's
    /// ([`Self::push_message`]).
    pub fn take_input(&mut self) -> String {
        let text = self.input.take();
        self.expect_human(&text);
        text
    }

    /// Forget what `Ctrl-Z` would put back, because the draft has been sent: a
    /// message that has left the box must not come back on a keystroke.
    ///
    /// [`crate::app::App::send_message`] calls this once the send has something
    /// to send and nothing to do with the words it took — so Enter on an empty
    /// box, which sends nothing, is not a loss of its own.
    pub fn forget_lost(&mut self) {
        self.lost = None;
    }

    /// Queue the words the human just sent, so the line that echoes them is
    /// painted as theirs — the mark a typed message gets. `take_input` does this
    /// on the typing path; an attach client's `edit send` has no box to take, so
    /// it states the words here through the same one place.
    ///
    /// A message with no words at all — one that is only an attachment — is
    /// still the human's line, so an empty sentence is queued when an image is
    /// attached: without that, the echo would fall to [`elsewhere`] and the
    /// picture would open as `parent › `, somebody else's words.
    pub fn expect_human(&mut self, text: &str) {
        let words = text.trim();
        if !words.is_empty() || !self.attachments.is_empty() {
            self.pending = Some(words.to_string());
        }
    }

    /// Replace the message box with an attach client's draft for `agent`. The
    /// box holds one draft at a time — it is the human's box — and the agent's
    /// revision moves, so a second client that edits from a stale base is
    /// refused rather than silently overwriting what is there (M3).
    pub fn set_draft(&mut self, agent: AgentId, text: &str) {
        self.input.clear();
        self.input.insert(text);
        let prior = self.revision(agent);
        self.advance(agent, prior);
    }

    /// Do one key the keymap handed to the chat: editing the message box, or
    /// scrolling the transcript — `on` is the agent whose pane the chat is
    /// showing, because a scrollback belongs to a conversation (finding U3).
    ///
    /// Which keys those are is [`crate::app::keys`]'s decision, not this one's
    /// — this is only where they happen, so the box cannot have a second,
    /// private key table that drifts from the app's. `<Enter>` never arrives
    /// here: sending is the agents' business, and the keymap asks the pane
    /// that question first.
    ///
    /// The `Some` a few arms return is a line for the bar — the one thing a key
    /// here says to the human rather than to the box ([`cleared_line`]); every
    /// other arm is box state and returns `None`.
    pub fn apply(&mut self, on: AgentId, key: ChatKey) -> Option<String> {
        match key {
            // A new line instead of sending. Only terminals that report the
            // modifier can deliver Shift+Enter (kitty, WezTerm, foot, Ghostty,
            // recent Alacritty); elsewhere it arrives as a plain Enter, which
            // is why Alt+Enter does the same thing and is the reliable one.
            ChatKey::Newline => {
                self.input.insert("\n");
                None
            }
            // Backspace takes the thing immediately before the cursor. The
            // pictures are painted above the words, so at the very start of the
            // box that thing is the newest attachment, and a plain backspace
            // had nothing to delete there while the box held text. Several
            // images go newest first, one per press; anywhere else in the box
            // the key is the text's, as it always was. An empty box is the same
            // rule with no text: the newest picture is what it means.
            ChatKey::Backspace => {
                if self.input.is_at_start() && !self.attachments.is_empty() {
                    self.lost = self.attachments.pop().map(|newest| Lost {
                        images: vec![newest],
                        ..Lost::default()
                    });
                } else {
                    self.input.backspace();
                }
                None
            }
            ChatKey::Delete => {
                self.input.delete_forward();
                None
            }
            ChatKey::Left => {
                self.input.move_left();
                None
            }
            ChatKey::Right => {
                self.input.move_right();
                None
            }
            ChatKey::Home => {
                self.input.move_home();
                None
            }
            ChatKey::End => {
                self.input.move_end();
                None
            }
            // The box's vertical cursor: one painted row, the display column
            // kept, clamped to the row it lands on (`Input::move_up`'s own
            // arithmetic). The transcript's scrollback is the *bare* arrow's
            // job, and the keymap is where that split is made.
            ChatKey::Up => {
                self.input.move_up();
                None
            }
            ChatKey::Down => {
                self.input.move_down();
                None
            }
            ChatKey::Insert(c) => {
                self.input.insert(&c.to_string());
                None
            }
            ChatKey::Scroll(rows) => {
                self.scroll_by(on, rows);
                None
            }
            // Esc empties the box, and everything waiting to be sent with it:
            // what the human asked to clear is the message they were writing,
            // and half of that message left behind would be a picture they
            // thought they had let go of. The draft goes into the `Ctrl-Z` slot
            // on its way out, so this one-key loss has a road back, and Esc
            // with nothing to lose is not a loss: it sets nothing and says
            // nothing.
            ChatKey::Clear => {
                let said = cleared_line(!self.input.is_empty(), self.attachments.len())?;
                self.lost = Some(Lost {
                    words: self.input.take(),
                    images: std::mem::take(&mut self.attachments),
                });
                Some(said)
            }
            // Ctrl-U: readline's `unix-line-discard`, which is the habit a
            // terminal input is allowed to have. It clears the whole draft, not
            // "the cursor's line" — the box soft-wraps, so the line a human
            // sees is not a line the text has. The images stay: they are not
            // what the key is about.
            ChatKey::ClearWords => {
                if !self.input.is_empty() {
                    self.lost = Some(Lost {
                        words: self.input.take(),
                        ..Lost::default()
                    });
                }
                None
            }
            // Ctrl-Z puts back what the box last lost — the words, the images,
            // or both, whichever the loss took ([`Lost`]). The slot is spent by
            // the restore: the key answers the loss that just happened, not a
            // history of them.
            ChatKey::Undo => {
                if let Some(lost) = self.lost.take() {
                    self.input.insert(&lost.words);
                    self.attachments.extend(lost.images);
                }
                None
            }
        }
    }
}

/// The rows a pane with nothing said yet paints: what mush is waiting for, and
/// which pane it is, rather than blank rows.
///
/// Split out of [`Chat::body`] so the window walk it hands over to can be one
/// thing — messages that exist, walked at a measure — and so the empty state's
/// wrap, which is nobody's source line, is not read as a conversation's.
fn waiting(pane: &Pane<'_>, width: usize, height: usize) -> Body {
    let hint: Vec<String> = if pane.agent == AgentId::ROOT {
        vec![
            "Ask for a change — the agent reads and edits this workspace directly.".to_string(),
            String::new(),
            pane.label.to_string(),
            "Tab cycles panes · Enter sends · /help lists commands".to_string(),
        ]
    } else {
        vec![format!(
            "Agent {} has no messages yet — typing here sends it a nudge.",
            pane.agent
        )]
    };
    // Wrapped to the pane and windowed to its height, like every other row:
    // returned raw, the hint was cut mid-word on a narrow pane ("the agent
    // reads and") and the lines under it never appeared.
    let lines: Vec<Line<'static>> = hint
        .iter()
        .flat_map(|line| wrap_text(line, width))
        .take(height)
        .map(|line| Line::from(Span::styled(line, dim())))
        .collect();
    Body {
        rows: vec![None; lines.len()],
        calls: vec![None; lines.len()],
        lines,
    }
}

/// The fewest columns a line's own words get before the pane gives up on its
/// mark. A mark wider than the pane is a row of label with no words after it, so
/// below this the mark goes and the words stay.
const MIN_BODY: usize = 4;

/// The result a call is paired with: the first `tool` message after it that
/// carries the call's id.
///
/// The transcript stores the pairing ([`Message::tool_call_id`]), which is the
/// only thing that can tell two calls' results apart: a turn may have several
/// calls in flight at once, and their results come back in whatever order they
/// finish. `None` is a call whose result has not landed yet.
fn result_for<'a>(messages: &'a [Message], index: usize, id: &str) -> Option<&'a str> {
    messages[index + 1..]
        .iter()
        .find(|message| message.tool_call_id.as_deref() == Some(id))
        .map(Message::text)
}

/// The rows of one turn's `reasoning_content`, or none at all.
///
/// `None` and whitespace-only reasonings paint *nothing* — not a bare mark row.
/// A thinking endpoint really does return `""` for a reply that did no thinking
/// (and `reasoning_content` is `None` for every line that never had one), so a
/// mark with no words under it would cost a row of the pane on most turns in a
/// long session, and say nothing with it.
///
/// The shape is the `"tool"` arm's, which already solved "a mark on the first
/// row and an indent under it": the block indents by the same two columns the
/// tool arm does, the mark sits on the first row, and every row is wrapped
/// *inside* the indent plus the mark's own columns so nothing is clipped from
/// the right edge. Dim, because it is what the model thought and not what it
/// told the human, and marked `⋯ ` — a thought trails off into the reply under
/// it. It is [`Kind::Reasoning`] to the fold, whose number for it is
/// `usize::MAX`: shown whole today, because this is the text the human pressed
/// `Ctrl-T` to read — and folded like any other block the day a setting lowers
/// the number, because the fold's number, not this function, is where that
/// decision lives.
///
/// The map is dropped: a thought is not a source line the select mode walks to
/// — the cursor moves over what the model *said* and what a tool returned — and
/// `render_message`'s caller marks every row of this block `None` afterwards.
fn reasoning_rows(out: &mut Vec<Line<'static>>, message: &Message, width: usize, fold: Fold) {
    let Some(reasoning) = message.reasoning_content.as_deref() else {
        return;
    };
    if reasoning.trim().is_empty() {
        return;
    }
    let mut map = Rows::default();
    folded_marked(
        out,
        &mut map,
        Head::solid("  ⋯ ", dim()),
        reasoning,
        width,
        Kind::Reasoning,
        fold,
        // A thought is nobody's file window: its rows carry no numbers.
        None,
    );
}

/// The rows a message's pictures get, one dim row each: `▣ path (format ·
/// size)`, named exactly the way the box names an attachment.
///
/// Every arm that paints message rows calls this, and there is one copy of it
/// because the reading must not depend on the role: a picture the human sent
/// and a picture the model read — `read_file` hands a png back *inside the tool
/// result*, so the turn that read it carries it — are one fact about a message.
/// These rows used to live in the `"user"` arm alone, so a turn where the model
/// looked at a screenshot read exactly like one where it did not, and the human
/// had no way to tell the difference.
///
/// The row is the reading of the bytes the message still holds. A picture whose
/// bytes are gone — the session writer turns them into one placeholder line in
/// the text (`Message::drop_images`), and a transcript restored from
/// `.mush/session.json` carries that line — is read there; this paints the ones
/// that still have them.
///
/// `width` is the transcript pane's measure: the `  ▣ ` mark is taken out of it
/// and the rest is [`image_label`]'s budget, so a name longer than the pane is
/// cut here — with the house rule's `…` — instead of by the renderer, which
/// would take the size with it (PM4).
fn image_rows(out: &mut Vec<Line<'static>>, message: &Message, width: usize) {
    for image in &message.images {
        out.push(Line::from(Span::styled(
            format!("  ▣ {}", image_label(image, width.saturating_sub(4))),
            dim(),
        )));
    }
}

/// The rows of one marked line: the mark on the first row, its own width of
/// blank under it, and the words wrapped *inside* the columns the mark leaves.
///
/// Wrapping at the pane's whole width and prepending the mark afterwards made
/// every row `mark` columns too wide for the pane, and ratatui clipped the
/// overflow from the right: an assistant's `w00 … w59` at 80 columns lost
/// `w12 w13` off its first row, `w26 w27` off its second, and one more pair off
/// every row after that — each wrapped line quietly lost its end, for as long as
/// the message was. The tool-call rows and the message box already budgeted
/// their own indent this way; the marks are where the arithmetic was missing.
fn marked(out: &mut Vec<Line<'static>>, mark: &str, style: Style, text: &str, width: usize) {
    // The parser's vocabulary reaches the app here and nowhere else: this
    // function and `reply_style` beside it are the only code that knows what a
    // `Strong` or a `Heading(2)` is, and the module above never learns either.
    use mush_core::text::markdown_rows;

    // The model's reply is the pane's one piece of prose, and the only text
    // whose markdown is read as a view: `render_message`'s assistant arm is the
    // one caller that hands this function `mush › ` in the reply's green, and
    // those are the words a model wrote *for the human*. Every other caller is
    // a line somebody said, and keeps the plain path byte for byte: the human's
    // own message (`you › `), a brief, a parent's steering, mush's notices and
    // footnotes. Three more kinds of text never reach this function at all, and
    // their boundary is the same one: a tool result and a `shell`
    // transcript are data the human copies verbatim — a diff, a test log, a
    // shell session, where a `#` is a comment and an `*` is a glob — a `Ctrl-T`
    // reasoning row is a working note and not prose, and a tool-call label is
    // the call's own JSON. Only a reply is a document.
    const REPLY_MARK: &str = "mush › ";
    let reply = mark == REPLY_MARK;
    let lead = mark.width();
    // A pane too narrow for the mark and a few words: the mark is what the row
    // cannot afford, because a mark the pane clips is a row that says who spoke
    // and nothing about what was said.
    let (mark, lead) = if width >= lead + MIN_BODY {
        (mark, lead)
    } else {
        ("", 0)
    };
    if reply {
        // The view is a view: `markdown_rows` reads the reply's own bytes and
        // writes nothing back, so what the human copies is still the model's
        // text, markers and all. It wraps inside the columns the mark leaves,
        // exactly as the plain path below does, so no row of the view can
        // outgrow the pane it is painted in.
        for (index, runs) in markdown_rows(text, width.saturating_sub(lead))
            .into_iter()
            .enumerate()
        {
            let head = if index == 0 {
                Span::styled(mark.to_string(), style)
            } else {
                Span::raw(" ".repeat(lead))
            };
            let spans = std::iter::once(head)
                .chain(
                    runs.into_iter()
                        .map(|run| Span::styled(run.text, reply_style(run.style))),
                )
                .collect::<Vec<Span<'static>>>();
            out.push(Line::from(spans));
        }
        return;
    }
    for (index, line) in wrap_text(text, width.saturating_sub(lead))
        .into_iter()
        .enumerate()
    {
        let head = if index == 0 {
            Span::styled(mark.to_string(), style)
        } else {
            Span::raw(" ".repeat(lead))
        };
        out.push(Line::from(vec![head, Span::raw(line)]));
    }
}

/// The markdown view's styles, in one place: the parser's vocabulary ends here,
/// so nothing else in the app learns what a `Strong` or a `Heading(2)` is and a
/// new surface cannot invent its own reading of one.
///
/// The palette is the pane's own. Bold, italic and strike are the modifiers a
/// terminal already has; code, a fence, a link's URL, a rule and a quote's bar
/// are the dim grey the pane paints its secondary facts in — a bar is layout
/// and a rule is the pane's own line, drawn rather than read; a heading is the
/// reply's accent, in bold, because the heading is the reply's; a link is
/// underlined, and a bullet's marker — the one part of a row that is layout
/// rather than words — is the accent too.
fn reply_style(style: mush_core::text::RunStyle) -> Style {
    use mush_core::text::RunStyle;
    use ratatui::style::Modifier;

    match style {
        RunStyle::Plain => Style::default(),
        RunStyle::Strong => Style::default().add_modifier(Modifier::BOLD),
        RunStyle::Emphasis => Style::default().add_modifier(Modifier::ITALIC),
        RunStyle::Strike => Style::default().add_modifier(Modifier::CROSSED_OUT),
        RunStyle::Code | RunStyle::Fence | RunStyle::Url => Style::default().fg(Color::DarkGray),
        RunStyle::Rule => dim(),
        RunStyle::Quote => dim(),
        RunStyle::Heading(_) => Style::default()
            .fg(Color::Green)
            .add_modifier(Modifier::BOLD),
        RunStyle::Bullet => Style::default().fg(Color::Green),
        RunStyle::Link => Style::default().add_modifier(Modifier::UNDERLINED),
    }
}

/// The rows of one notice, wrapped at the pane's width and marked by kind: only
/// a failure shouts. The mark leads the first row only — a wrapped line is one
/// line, and a column of `!` reads as several failures.
fn footnote_lines(notice: &Notice, width: usize) -> Vec<Line<'static>> {
    let (mark, style) = notice.kind.mark();
    let mut rows = Vec::new();
    marked(&mut rows, mark, style, &notice.line(), width);
    rows
}

/// How a pane says it is showing an excerpt. One wording, because the foot's
/// count row, the pane's title and a block's `…` row ([`elision`]) are places
/// saying the same number.
fn more_label(hidden: usize) -> String {
    format!("+{hidden} more lines")
}

/// `1,284`: a count with its thousands marked, the way a number a human reads
/// rather than counts is written.
fn grouped(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at) % 3 == 0 {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// The two lines one loop guard writes, in its own vocabulary: the notice it
/// emits as it stops the run, and the failure the run then ends with
/// (`agent.rs`'s guard, which the run has no other way to report). They are one
/// event, so the pane paints one line for it — see [`Chat::note_error_for`].
const LOOP_NOTICE: &str = "the run repeated the same tool call";
const LOOP_STOP: &str = "the run was stopped as a loop";

/// Who said a user line when nothing recorded it: a transcript restored from the
/// session file, or the one a fold just replaced. Every line mush writes into a
/// conversation carries a flag — a child's `#1 done: …` / `#1 stopped: …` /
/// `#1 failed: …` and a job's `#c2 done: …` (marked where the fold delivers
/// them, `agent::push_mush_line`), a fold's carried summary (marked where it is
/// written, in the actor and in the UI's mirror), the lines mush writes *to* a
/// run — the loop guard's warning, the instructions a cut-off or unreadable
/// reply is answered with, the report a failed commit leaves (the same mark) —
/// and the line that says the oldest turns were dropped ([`Message::note`]'s
/// flag, read by [`transcript::is_dropped_note`]). A child's transcript opens
/// with the brief its parent spawned it with, and every other line is the
/// human's, because that is what most of a transcript is.
///
/// The lines are read by their flag alone, never by their words: every one of
/// them reaches the pane as the `user` message the model must keep reading (its
/// place in the request is the point of finding F17), and every one of them is
/// a sentence a human could type word for word. Reading a sentence's own head
/// would make those words the provenance, which is the rule finding F3 removed —
/// the two shape reads this function used to open with (a report's `#1 done:`
/// and the fold's `Context compacted`) painted a restored human's own sentence
/// as mush's. The flag is what the session file stores ([`Message::mush`]), so
/// the same read serves the live transcript and the one restored from the
/// session file. One mark serves every writer — the loop guard, both
/// instructions, the failed commit, a report, a fold — instead of a prefix per
/// sentence to keep in step with the pane.
///
/// The one line this cannot place is a parent's steering after a restart: the
/// words look exactly like the human's own nudge, and nothing in the file says
/// which they were. It reads as the human's until the process is new again —
/// the alternative would be painting the human's question as somebody else's.
/// The note is not in that class: the flag that tells it
/// ([`transcript::is_dropped_note`]) is stored with the file
/// ([`Message::note`]), so a restored transcript's note is read as mush's here,
/// exactly as it was before the restart. Matching its sentence, by contrast, is
/// the one rule finding F3 removed: a line that is word for word the note but
/// carries no flag stays the human's.
fn unrecorded(agent: AgentId, index: usize, message: &Message) -> Voice {
    if message.mush || transcript::is_dropped_note(message) {
        return Voice::Mush;
    }
    if agent != AgentId::ROOT && index == 0 {
        return Voice::Brief;
    }
    Voice::Human
}

/// Who said a line that is known *not* to be the human's: [`unrecorded`] read at
/// the one moment the answer is certain, so what it cannot place is another
/// agent — a parent's steering, the only other speaker a transcript has.
fn elsewhere(agent: AgentId, index: usize, message: &Message) -> Voice {
    match unrecorded(agent, index, message) {
        Voice::Human => Voice::Parent,
        voice => voice,
    }
}

/// What a line of mush's report grammar says after its `#N`/`#cN` head —
/// `#1 done: wrote the parser` → `Some(" done: wrote the parser")` — or `None`
/// for a line that is not one of mush's reports.
fn report_tail(text: &str) -> Option<&str> {
    let rest = text.strip_prefix('#')?;
    let rest = rest.strip_prefix('c').unwrap_or(rest);
    let digits = rest.chars().take_while(char::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let tail = &rest[digits..];
    [" done:", " stopped:", " failed:", " cut off:"]
        .iter()
        .any(|head| tail.starts_with(head))
        .then_some(tail)
}

/// Whether a report line is the one that says a run *failed* (`#3 failed: …`)
/// — the report whose first row the fold may never give up.
fn report_failed(text: &str) -> bool {
    report_tail(text).is_some_and(|tail| tail.starts_with(" failed:"))
}

/// The kinds of multi-line block a conversation paints, one number each in
/// [`Fold`].
///
/// The list is closed on purpose. [`Kind::slot`] is a `match` with no wildcard,
/// and [`Fold`]'s table is exactly [`Kind::COUNT`] long, so a block that
/// arrives as a new variant cannot inherit a default number by accident: the
/// compiler names every place the new kind has to be given one before the crate
/// builds again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A tool call's result: a file dump — a diff, a test log, a shell
    /// transcript — read from its head and copied whole behind its `…`.
    Result,
    /// Mush's own line written into a conversation ([`Voice::Mush`]): a child's
    /// or a job's report (`#1 done: …`, `#c2 done: …`), a fold's carried
    /// summary, the line that says the oldest turns were dropped.
    Mush,
    /// The words another agent addressed to this pane: the brief a child's
    /// pane opens with ([`Voice::Brief`]) and a parent's steering after it
    /// ([`Voice::Parent`]), which is the same words arriving later.
    Brief,
    /// The model's own reasoning — the `Ctrl-T` block [`reasoning_rows`]
    /// paints.
    Reasoning,
}

impl Kind {
    /// How many kinds there are: the length of [`Fold`]'s table, so a new
    /// variant that is given a slot but not a table entry is a compile error,
    /// and one given a table entry but not a slot is too.
    const COUNT: usize = 4;

    /// This kind's own number in [`Fold`]'s table. No wildcard arm: a new kind
    /// cannot compile until it is given a slot here, and the slot is where its
    /// number is read from.
    fn slot(self) -> usize {
        match self {
            Kind::Result => 0,
            Kind::Mush => 1,
            Kind::Brief => 2,
            Kind::Reasoning => 3,
        }
    }
}

/// The one place a conversation's "how much of this thing does the human see"
/// decision lives: how many rows, per [`Kind`] of block, a pane paints before
/// the `…` row that stands for the rest.
///
/// It is a *value* and not a `const` per arm. The compact log holds one and
/// sets it ([`Fold::compact`]) — the result kind goes to no rows at all, because
/// the call's own line is the event — and a setting will later read the numbers
/// from configuration, which is why they are here and not spelled at a paint
/// site. `Chat` holds the one a conversation paints through
/// ([`Chat::painted_fold`]), and one call the human opened by hand paints
/// through the call's own ([`Chat::call_fold`]) — a *scope* of these same two
/// values and not a third, which is why a click can only land on the two states
/// `Ctrl-O` already moves between.
///
/// The numbers are **per kind** because the kinds are read differently. A tool
/// result, a report and a brief are dumps: the human reads their head and
/// copies the rest, and the pane exists to keep a long transcript scrollable —
/// eight rows, the number the `"tool"` arm used to keep as a `const` of its
/// own. Wrapping a block only as far as the fold is also why a long result
/// stopped being most of a frame's cost on a long session (see
/// [`wrap_text_capped`]). A reasoning block is the text the human pressed
/// `Ctrl-T` to read, so its number is `usize::MAX`: shown whole today, with the
/// slot in place because the setting the human already asked for is "one for
/// child/tool calls and another for thinking rows shown". `Ctrl-O` leaves this
/// slot exactly where it is: a thought is not output, and `Ctrl-T` owns it.
///
/// A block that reports a **failure** is kept even where the fold would hide
/// it: the failure is never what the fold gives up. The rule lives here, not in
/// an arm and not in the handler of a key that changes a number, so the
/// `Ctrl-O` view's no-rows state still paints a failed result's own
/// `! error: …` row and a `#1 failed: …` report's first row — the same rule the
/// foot's cap already holds ("the failure is never the line the cap gives up").
/// And it paints *only* that row: a `…` ([`elision`]) is part of showing a
/// block, so the hidden state has no head for one to stand behind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fold {
    /// One number per kind, indexed by [`Kind::slot`].
    rows: [usize; Kind::COUNT],
}

impl Fold {
    /// The conversation's own numbers: eight rows for a result, a report or a
    /// brief, and no bound for the reasoning. **Not the launch view** — a fresh
    /// chat paints the compact log ([`Fold::compact`], [`Chat::new`]) — but the
    /// numbers `Ctrl-O` puts back, which is why nothing may zero them: a human
    /// who pressed the key to bring the rows back would then have none to come
    /// back to.
    pub const DEFAULT: Fold = Fold {
        rows: [8, 8, 8, usize::MAX],
    };

    /// How many of `text`'s rows this fold lets a pane paint for `kind` — the
    /// kind's number, and the one exception at a `0`-rows setting: a block that
    /// reports a failure keeps its failure row (see the type's doc).
    pub fn shown(&self, kind: Kind, text: &str) -> usize {
        let rows = self.number(kind);
        if rows == 0 && fails(kind, text) {
            1
        } else {
            rows
        }
    }

    /// The compact log's numbers (`Ctrl-O`): a tool's result at **no rows at
    /// all** — the call's own line is the event, and a result's `! error: …`
    /// row is the one exception [`Fold::shown`] keeps — mush's own report about
    /// a child or a job at one row, and another agent's words at one row, so a
    /// command-only turn reads as one dense list and only what was spoken keeps
    /// whole words (the human's lines and the model's reply, which the fold
    /// never touches). The reasoning is deliberately untouched: it is not
    /// output, and `Ctrl-T` owns that block.
    ///
    /// This is the launch view: [`Chat::new`] paints it until the human asks
    /// for the rows back. The same key brings them because this is a value: the
    /// shown state is [`Fold::DEFAULT`] and the compact one is this, and the
    /// view is which of the two a pane paints ([`Chat::set_output`]).
    pub fn compact(self) -> Self {
        self.with(Kind::Result, 0)
            .with(Kind::Mush, 1)
            .with(Kind::Brief, 1)
    }

    /// This fold's own number for `kind`, before [`Fold::shown`] adds the one
    /// exception a `0` carries.
    fn number(self, kind: Kind) -> usize {
        self.rows[kind.slot()]
    }

    /// Whether this fold gives `kind` no rows at all — the hidden half of the
    /// compact log ([`Fold::compact`]). A block of such a kind paints no `…` row
    /// either ([`folded_rows`]); its one exception is the failure row
    /// [`Fold::shown`] never gives up.
    fn hides(self, kind: Kind) -> bool {
        self.number(kind) == 0
    }

    /// The same fold with one kind's number changed — how a view sets one: the
    /// `Ctrl-O` key turns the result kind to none through it at runtime
    /// ([`Fold::compact`]), and a setting will later read a number from
    /// configuration. The door is not test-only any more: the key is its first
    /// runtime caller, which is why the gate came off.
    pub fn with(mut self, kind: Kind, rows: usize) -> Self {
        self.rows[kind.slot()] = rows;
        self
    }
}

/// Whether a block of this kind reports a failure — the one thing the fold
/// never gives up (see [`Fold`]'s own doc). The vocabulary is the kinds' own: a
/// tool result fails when it opens with mush's `error:` prefix, and a mush line
/// when it is a `#3 failed: …` report. A brief and a thought are nobody's
/// failure to report.
fn fails(kind: Kind, text: &str) -> bool {
    match kind {
        Kind::Result => text.trim_start().starts_with(FAILED),
        Kind::Mush => report_failed(text),
        Kind::Brief | Kind::Reasoning => false,
    }
}

/// Which kind of block a voice's lines are, or `None` for the human's own
/// words.
///
/// The two exemptions from the fold are named here: the human's lines are
/// theirs, however long, and the model's reply is the conversation's own text.
/// Everything else a pane writes into a transcript is a block with a number.
/// No wildcard arm: a new voice has to be classified here before the crate
/// builds again.
fn voice_kind(voice: Voice) -> Option<Kind> {
    match voice {
        Voice::Human => None,
        Voice::Brief | Voice::Parent => Some(Kind::Brief),
        Voice::Mush => Some(Kind::Mush),
    }
}

/// The folded block a message's own words are, if the fold paints them: the
/// kind whose number bounds the block, and the head its rows are painted with.
///
/// The one classification the painter and the select mode's stop walk share
/// ([`render_message`], [`Stops::of`]): the block the cursor measures is the
/// block the pane painted. `None` for [`voice_kind`]'s two exemptions — the
/// human's own lines, whose words are theirs however long, and the model's
/// reply, which is the conversation's own text — and for every role with no
/// block. The reasoning is outside this too: [`reasoning_rows`] paints it under
/// its own kind, and its rows are no source line the cursor walks.
fn folded_block(message: &Message, voice: Option<Voice>) -> Option<(Kind, Head<'static>)> {
    match message.role.as_str() {
        "tool" => {
            // A result is a file dump, so it arrives folded ([`Kind::Result`]).
            // A result that came back `error: …` — mush's own spelling for a
            // call that was refused or that failed — is not a result, and it was
            // painted exactly like one, with only the word at the front to tell
            // them apart. The mark is the difference now, and it is red, because
            // this is the one kind of line in the transcript that reports
            // something did not happen; its row is the one the fold never gives
            // up, at any number ([`Fold`]).
            //
            // The plain mark is the call grid's own gutter — every result row
            // stands under the header and the detail rows it belongs to — and
            // the failure mark is the same two columns, so a failure is not the
            // one result that reads out of the block.
            let failure = message.text().trim_start().starts_with(FAILED);
            let (mark, style) = if failure {
                ("! ", Style::default().fg(Color::Red))
            } else {
                (Symbols::GUTTER_MARK, dim())
            };
            // A failure is not a dump: its `! error: …` row is the news, and
            // the log under it hangs under the mark's own width of blank rather
            // than under a pipe that would read as payload ([`Head::solid`]).
            // Everything else a result says *is* the dump, and the whole block
            // stands at the one `│ ` ([`Head::block`]).
            let head = if failure {
                Head::solid(mark, style)
            } else {
                Head::block(mark, style)
            };
            Some((Kind::Result, head))
        }
        "user" => {
            // Mush's own line about a child or a job, and the words another
            // agent addressed to this pane — the brief a child's pane opens
            // with, a parent's steering — are read the same way, each through
            // its own kind of the fold.
            let voice = voice.unwrap_or(Voice::Human);
            let (mark, style) = voice.mark();
            Some((voice_kind(voice)?, Head::spoken(mark, style)))
        }
        _ => None,
    }
}

/// The one row a fold spends on saying what it hid: the `…` and the tree's own
/// excerpt count ([`more_label`]) — the same words the foot's count row and the
/// pane's title use, so no surface invents a second.
///
/// This is the spelling of the *head-only* fold: a budget too small for a
/// head, an elision and a tail paints its rows from the top and this row last,
/// and `+N more` is a count of everything behind it. Where the fold paints a
/// tail, [`elision_between`] is the spelling instead.
fn elision(hidden: usize) -> String {
    format!("… {}", more_label(hidden))
}

/// The elision of a block the fold paints a *tail* of: `… 116 lines …`, the
/// count between the rows above it and the rows below.
///
/// The same fact as [`elision`] and deliberately not a second spelling of it:
/// the `+N more` counts what is *behind* the `…`, which is true of a block
/// whose end is hidden and false of one whose end is painted four rows down —
/// there the lines between the two are the whole story.
fn elision_between(first: usize, last: usize) -> String {
    let lines = last - first + 1;
    let noun = if lines == 1 { "line" } else { "lines" };
    format!("… {lines} {noun} …")
}

/// The payload's own fold, for a bundle that is not a transcript message: the
/// first [`HEAD_ROWS`] lines, the `… N lines …` elision ([`elision_between`])
/// and the last [`TAIL_ROWS`] — the two constants and the elision row are one
/// budget, so a bundle of eight lines or fewer is painted whole.
///
/// The caller is the call grid, painting the script a `shell`'s own
/// arguments carry under the call's header — the body of a heredoc, which is
/// the command's *input* and lived nowhere on the pane
/// ([`crate::app::call_grid`]). It is the payload's rule on purpose: the human
/// asked that a forty-line script cost the rows a payload costs, and a second
/// folding rule would be a second thing to learn. The lines are already one row
/// each — a script's lines are code, painted as written and cut to the pane — so
/// this walks them rather than wrapping them ([`folded_rows`] is that walk, for
/// text a result carries).
#[must_use]
pub(crate) fn folded_head_tail(lines: &[String]) -> Vec<String> {
    let budget = HEAD_ROWS + TAIL_ROWS + 1;
    if lines.len() <= budget {
        return lines.to_vec();
    }
    let mut rows: Vec<String> = lines[..HEAD_ROWS].to_vec();
    rows.push(elision_between(HEAD_ROWS + 1, lines.len() - TAIL_ROWS));
    rows.extend(lines[lines.len() - TAIL_ROWS..].iter().cloned());
    rows
}

/// How many of a clipped block's rows the unfold paints from its **head**,
/// with the elision row and the tail below it: the first three rows,
/// `… N lines …`, the last four.
///
/// An output's end is usually where its answer is — a test summary, the
/// failure at the bottom of a dump — and the fold used to hide it behind
/// `… +N more lines`, so a human reading a command that failed at line 900 had
/// to copy the block out to see why. The two numbers are the human's own: the
/// head is the shape of the thing, the tail is the answer. [`TAIL_ROWS`] rows
/// are the budget's own when the elision row is counted inside it
/// ([`folded_rows`]), so the number of painted rows does not grow.
const HEAD_ROWS: usize = 3;
const TAIL_ROWS: usize = 4;

/// The head of a folded block: the mark that leads its first row, the mark
/// every row under it wears, and the styles both are painted in.
///
/// One value because the two styles can differ: a tool result and a working
/// note paint the whole row in one colour, while a voice colours only its mark
/// and leaves the words plain ([`marked`]). Bundled, they are one argument.
#[derive(Clone, Copy)]
struct Head<'a> {
    mark: &'a str,
    /// The mark a row *under* the first wears, where the block carries its own
    /// gutter: a tool result's `│ `. `None` is the mark's own width of blank,
    /// which is how a voice's words hang under them.
    gutter: Option<&'a str>,
    mark_style: Style,
    body: Style,
}

impl<'a> Head<'a> {
    /// A row painted in one style throughout: a reasoning row, a failed
    /// result's `! error: …` and the log under it.
    fn solid(mark: &'a str, style: Style) -> Self {
        Self {
            mark,
            gutter: None,
            mark_style: style,
            body: style,
        }
    }

    /// A tool result's block: every row stands at the same `│ `, the block's
    /// own gutter ([`Symbols::GUTTER_MARK`]) — so the dump is bound to the call
    /// that made it, a wrapped line hangs visibly under the pipe above it, and
    /// no command's output can be read as prose (the human's item 3). The mark
    /// on the first row *is* that gutter: one shape for the whole block.
    fn block(mark: &'a str, style: Style) -> Self {
        Self {
            mark,
            gutter: Some(Symbols::GUTTER_MARK),
            mark_style: style,
            body: style,
        }
    }

    /// A mark in its speaker's own style, and the words in the pane's plain
    /// one: the shape [`marked`] paints a voice's rows in.
    fn spoken(mark: &'a str, style: Style) -> Self {
        Self {
            mark,
            gutter: None,
            mark_style: style,
            body: Style::default(),
        }
    }
}

/// One folded block's rows at the pane's width, and the stop each is the
/// reading of: the fold's own number of wrapped rows ([`Fold::shown`]), and —
/// where the text ran on — the `…` row and, where the budget can hold one, the
/// block's **tail** below it.
///
/// **The shape.** A clipped block paints [`HEAD_ROWS`] rows from its top, the
/// `…`, and [`TAIL_ROWS`] rows from its bottom — the elision row is one of the
/// fold's rows, so the number of painted rows does not grow: at
/// [`Fold::DEFAULT`]'s eight, three and four either side of the `…`. An
/// output's end is where its answer usually is, and the old `… +N more lines`
/// hid it. A budget too small for a head, the elision and at least one tail row
/// — the compact log's one-row reports, and any setting that low — keeps the
/// head-only shape: the first `shown` rows and the `+N more` elision
/// ([`elision`]) the fold always painted, because a report's own first row is
/// what that shape exists to keep.
///
/// A kind the fold gives no rows at all paints none — not even the `…` — and
/// the one exception is the failure row [`Fold::shown`] keeps: a block that
/// reports a failure paints its first row and nothing else ([`Fold`]).
///
/// **One walk, two readers.** The painter ([`folded_marked`]) and the select
/// mode's stop boundary ([`Stops::of`]) both read these rows: the rows the
/// cursor steps over are the rows the pane painted, never a second wrap with
/// arithmetic of its own that could disagree with them. The returned head is
/// the one the rows were wrapped under: a pane too narrow for the mark and a
/// few words drops it, exactly as [`marked`] does for a voice's rows.
///
/// **The elision's span.** The `…` is one stop for every line with no row of
/// its own between the head and the tail ([`Stop::Tail`]): one `↓` steps the
/// hidden middle, a selection that reaches it copies those lines whole, and the
/// count it paints is the same number — the lines are counted, not wrapped,
/// because counting painted rows would wrap the very text the fold exists not
/// to wrap.
///
/// `numbers` is a read window's own line numbering, where the block is a
/// payload ([`Numbering`]): it takes columns from every row, so the wrap is
/// done per line rather than in one `wrap_text` over the block.
fn folded_rows<'a>(
    head: Head<'a>,
    text: &str,
    width: usize,
    kind: Kind,
    fold: Fold,
    numbers: Option<Numbering>,
) -> (Head<'a>, Vec<(String, Stop)>) {
    // A mark the pane clips is a row that says who spoke and nothing about what
    // was said, so the words get the whole width instead — and the block's
    // gutter goes with the mark: it is two of the columns the mark was taking.
    let head = if width >= head.mark.width() + MIN_BODY {
        head
    } else {
        Head {
            mark: "",
            gutter: None,
            ..head
        }
    };
    let lead = head.mark.width();
    let wrap = width.saturating_sub(lead);
    let shown = fold.shown(kind, text);
    // A kind the fold gives no rows at all paints none — not even the `…` (the
    // hidden half of `Ctrl-O`) — and the failure row it keeps is a `1` that
    // comes through the walk below.
    if shown == 0 {
        return (head, Vec::new());
    }
    // The head's own rows, wrapped only as far as the fold needs: one row past
    // the budget is what tells the fold it has more to stand for. The walk
    // counts the block's lines as it goes and stops wrapping once the budget is
    // spent — the count cannot cost what the fold exists to avoid.
    let budget = shown.saturating_add(1);
    let mut head_rows: Vec<(String, usize)> = Vec::new();
    let mut total = 0usize;
    // Whether the head's last line ran on past the budget: a line that fills
    // the room exactly may or may not have another row, and the difference is
    // what a tail below would repeat. The probe is one extra row's wrap, once,
    // on the row the fold is clipping at.
    let mut head_cut = false;
    for (line, raw) in text.split('\n').enumerate() {
        total = line + 1;
        if head_rows.len() >= budget {
            continue;
        }
        let room = budget - head_rows.len();
        let rows = line_rows(raw, line, wrap, numbers, room);
        head_cut = rows.len() == room && line_rows(raw, line, wrap, numbers, room + 1).len() > room;
        for row in rows {
            head_rows.push((row, line));
        }
    }
    let clipped = head_rows.len() > shown;
    if !clipped || fold.hides(kind) {
        // The whole block, or the failure row a hidden kind keeps: the head is
        // all of it, and a kind the fold gives no rows has no head for an `…`
        // to stand behind.
        let rows = head_rows
            .into_iter()
            .take(shown)
            .map(|(row, line)| (row, Stop::Line(line)))
            .collect();
        return (head, rows);
    }
    // The head-and-tail shape, where the budget can hold all three of its
    // parts (see the fn's own doc): the head keeps [`HEAD_ROWS`], the elision
    // its one row, and the tail whatever is left up to [`TAIL_ROWS`].
    let tail_n = TAIL_ROWS.min(shown.saturating_sub(HEAD_ROWS + 1));
    if tail_n > 0 {
        let head_n = shown - 1 - tail_n;
        let (tail, at_line_start) = tail_rows(text, wrap, tail_n, numbers);
        let head_last = head_rows[head_n - 1].1;
        let tail_first = tail[0].1;
        // Whether the head stopped inside its last line: the block's next row
        // is a wrap of the same source line, and the elision owns the rest of
        // it — the same counting the head-only shape does, and *not*
        // `head_cut`'s, which probes the row the fold stopped wrapping at
        // [`TAIL_ROWS`] rows further down.
        let runs_on = head_rows
            .get(head_n)
            .is_some_and(|(_, line)| *line == head_last);
        let first_hidden = head_last + usize::from(!runs_on);
        let last_hidden = tail_first - usize::from(at_line_start);
        // The elision stands for the lines with no row of their own between the
        // two halves. Where the wraps meet on one line there is no such line —
        // a single line taller than the budget, or a tail that starts on the
        // head's own line — and the head-only shape paints the block instead,
        // rather than an `…` that stands for nothing or a tail that repeats a
        // row.
        if tail_first > head_last && first_hidden <= last_hidden {
            let mut rows: Vec<(String, Stop)> = head_rows
                .into_iter()
                .take(head_n)
                .map(|(row, line)| (row, Stop::Line(line)))
                .collect();
            rows.push((
                elision_between(first_hidden, last_hidden),
                Stop::Tail(first_hidden, last_hidden),
            ));
            rows.extend(tail.into_iter().map(|(row, line)| (row, Stop::Line(line))));
            return (head, rows);
        }
    }
    // The head-only shape: the first `shown` rows, and the `…` standing for
    // every line from the first one with no row of its own on — the first row
    // the fold did not paint, whether that is the next line or the rest of this
    // one. The count includes a line the head cut in half, exactly as the fold
    // always counted it: a reader counts lines in a dump, and half of one is
    // still a line behind the `…`.
    let head_last = head_rows[shown - 1].1;
    let first = head_last + usize::from(!head_cut);
    let mut rows: Vec<(String, Stop)> = head_rows
        .into_iter()
        .take(shown)
        .map(|(row, line)| (row, Stop::Line(line)))
        .collect();
    rows.push((
        elision(total - first),
        Stop::Tail(first, total.saturating_sub(1)),
    ));
    (head, rows)
}

/// The last `tail` wrapped rows of a block, with the source line each is the
/// reading of and whether the first of them starts its line — the two facts
/// [`folded_rows`]'s shape needs of the half below the `…`.
///
/// Walked from the end, so a block the fold is hiding a megabyte of costs the
/// lines the tail really needs ([`wrap_text_capped`]'s own reason, read
/// backwards). The last line is wrapped *whole* where the walk has to reach
/// into it: a line can be as long as a result's own cap, and the rows such a
/// line hides are its last ones, which no forward-capped wrap can give.
fn tail_rows(
    text: &str,
    wrap: usize,
    tail: usize,
    numbers: Option<Numbering>,
) -> (Vec<(String, usize)>, bool) {
    // Rows newest-first: each line's own rows in reverse, the last line first.
    // One row past the tail is the walk's stop — it is what tells a line that
    // *ends* the tail from one the tail starts inside.
    let mut rows: Vec<(String, usize, usize)> = Vec::new();
    let lines: Vec<&str> = text.split('\n').collect();
    for (at, raw) in lines.iter().enumerate().rev() {
        if rows.len() > tail {
            break;
        }
        let line = line_rows(raw, at, wrap, numbers, usize::MAX);
        for (row, text) in line.into_iter().enumerate().rev() {
            rows.push((text, at, row));
        }
    }
    rows.truncate(tail);
    // In paint order again: oldest first. `rows.last()` is now the tail's first
    // row, and row zero of its line is the line's own first row — the case
    // where the lines above it are hidden *whole*.
    let at_line_start = rows.last().is_some_and(|(_, _, row)| *row == 0);
    rows.reverse();
    (
        rows.into_iter().map(|(text, at, _)| (text, at)).collect(),
        at_line_start,
    )
}

/// The file's own line numbers a *read's* payload wears, where the pane can
/// prove the payload is the file's own lines: `<n>: ` on each payload row —
/// `740: pub const IMAGE_FILE_CAP: u64 = 2 * 1024 * 1024;` under the block's
/// `│ ` gutter — so a row on the pane can be named, and the same shape
/// `Ctrl-Y` copies.
///
/// `None` is the common case and the safe one. A command's output has no file's
/// lines to name, and the reads whose payload is *not* the file's lines are
/// exactly the ones the read's own outcome reader names
/// (`read_outcome` in `crate::agent`): a refusal
/// (`error: …`), a picture's label, an empty file, and the outline `read_file`
/// falls back to when an unbounded read hits the cap. An unbounded read is the
/// fifth: with no window named there is no `offset` to count from — and a wrong
/// number is worse than none, which is why every one of these has to hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Numbering {
    /// The window's first line: the call's own `offset` argument, the fact the
    /// digest reads too ([`crate::agent::digest`]).
    first: usize,
    /// How many of the block's source lines are the file's. The lines after
    /// them are mush's own trailer (`[mush: lines 4–5 of 9 — read on with
    /// offset=6]`), which wears the number column's blank and no number: a
    /// number on a sentence would be a number on the wrong thing.
    lines: usize,
    /// The number column's digits: the widest number a payload line carries, so
    /// the colons line up down the block.
    digits: usize,
}

impl Numbering {
    /// The columns the number and its `: ` take.
    fn width(self) -> usize {
        self.digits + 2
    }

    /// What source line `at`'s wrapped row `row` wears before its text: the
    /// number on the line's first row, and the number column's blank under it —
    /// a wrapped line hangs under its own text and never under its number.
    fn prefix(self, at: usize, row: usize) -> String {
        if at >= self.lines || row > 0 {
            return " ".repeat(self.width());
        }
        format!("{:>digits$}: ", self.first + at, digits = self.digits)
    }
}

/// One source line as a folded block paints it: wrapped to the width the
/// numbering leaves, and every row prefixed — `cap` rows at most, the fold's
/// own budget ([`wrap_text_capped`]'s reason), and the whole line where the
/// caller asks for it (`usize::MAX`).
fn line_rows(
    line: &str,
    at: usize,
    wrap: usize,
    numbers: Option<Numbering>,
    cap: usize,
) -> Vec<String> {
    let (body, numbers) = match numbers {
        Some(numbers) => (wrap.saturating_sub(numbers.width()).max(1), Some(numbers)),
        None => (wrap, None),
    };
    wrap_text_capped(line, body, cap)
        .into_iter()
        .enumerate()
        .map(|(row, text)| match numbers {
            Some(numbers) => format!("{}{text}", numbers.prefix(at, row)),
            None => text,
        })
        .collect()
}

/// The window a *read_file* call named, where the result is the file's own
/// lines: the call's `offset` that the payload's first row is, the payload's
/// line count, and the width of the widest number among them.
///
/// The pane's one reader of that fact, on the painting side of the transcript:
/// the call it pairs with is found by the id the result carries
/// ([`Chat::payload_numbers`]), because the result message alone does not know
/// which tool wrote it — the mark names the tool, not the message. The rules
/// for *not* answering are [`Numbering`]'s own doc; `arg_usize` is the same
/// reader of the argument JSON the digest uses, so a window the digest calls
/// `1408→1530` and a window the pane numbers cannot be two windows.
fn payload_numbers(call: &ToolCall, result: &str) -> Option<Numbering> {
    if ToolName::parse(&call.function.name)? != ToolName::ReadFile {
        return None;
    }
    let args: Value = serde_json::from_str(&call.function.arguments).ok()?;
    // An unbounded read names no window: it is answered by the whole file *or*
    // by the file's outline, and the rows that come back are then not a run of
    // lines at all. Only the call's own arguments can tell the two apart — the
    // outline answer looks like any other payload — so a read that named no
    // offset or limit is never numbered.
    if args.get("offset").is_none() && args.get("limit").is_none() {
        return None;
    }
    let first = mush_core::tools::arg_usize(&args, "offset", 1)
        .unwrap_or(1)
        .max(1);
    let trimmed = result.trim_end();
    if trimmed.starts_with(FAILED)
        || read_picture(trimmed).is_some()
        || trimmed.ends_with(" is empty")
        || mush_core::outline::is_outline_answer(trimmed)
    {
        return None;
    }
    // The payload's own lines: [`payload`] drops mush's trailing notes, so the
    // window's trailer is neither numbered nor counted.
    let lines = payload(trimmed).lines().count();
    if lines == 0 {
        return None;
    }
    Some(Numbering {
        first,
        lines,
        digits: (first + lines - 1).to_string().len(),
    })
}

/// The rows of one folded block, painted: [`folded_rows`]'s walk, laid out with
/// the mark on the first row and the block's own gutter — or the mark's width of
/// blank, for a voice — on every row under it.
///
/// The block is always a plain line: a folded block is a dump, a report or a
/// working note, and never the reply the markdown view is for. The `…` row is
/// part of the fold's own sentence rather than the block's words, so it wears
/// the mark's style and carries [`Stop::Tail`] — one stop for every line the
/// fold hid, so the cursor cannot sit on a row the pane never painted. It wears
/// the block's gutter too: a `…` between two runs of `│ ` lines is the fold
/// speaking about *those* rows.
///
/// The arguments are [`folded_rows`]'s own, threaded one by one for the same
/// reason ([`render_message`]'s `#[allow]` is the same argument): this is the
/// painter of that walk, and its callers are its only readers.
#[allow(clippy::too_many_arguments)]
fn folded_marked(
    out: &mut Vec<Line<'static>>,
    rows: &mut Rows,
    head: Head<'_>,
    text: &str,
    width: usize,
    kind: Kind,
    fold: Fold,
    numbers: Option<Numbering>,
) {
    let start = out.len();
    let base = rows.stops.len();
    let (head, folded) = folded_rows(head, text, width, kind, fold, numbers);
    let lead = head.mark.width();
    // What every row under the first wears in the mark's place: the block's own
    // gutter where it has one (a tool result's `│ `), and the mark's own width
    // of blank for a voice ([`Head::gutter`]). A wrapped payload line then
    // hangs under the same pipe as the row it continues, and a command's dump
    // cannot be read as prose.
    let hang = || match head.gutter {
        Some(gutter) => gutter.to_string(),
        None => " ".repeat(lead),
    };
    for (index, (line, stop)) in folded.into_iter().enumerate() {
        let row = match stop {
            Stop::Tail(..) => Line::from(vec![
                Span::styled(hang(), head.mark_style),
                Span::styled(line, head.mark_style),
            ]),
            _ if index == 0 => Line::from(vec![
                Span::styled(head.mark.to_string(), head.mark_style),
                Span::styled(line, head.body),
            ]),
            _ => Line::from(vec![
                Span::styled(hang(), head.body),
                Span::styled(line, head.body),
            ]),
        };
        out.push(row);
        rows.push(Some(stop));
    }
    debug_assert_eq!(
        out.len() - start,
        rows.stops.len() - base,
        "one entry per row"
    );
}

/// One message's rows: who said it, wrapped at the pane's width — and, beside
/// them, the [`Stop`] of the message's own text each row is the reading of and
/// the call each row belongs to where one does.
///
/// The map is *returned* rather than kept by the painter because a stop is one
/// or more painted rows, and only the pass that paints a row knows whether the
/// row is a soft wrap of the line above it, a markdown view of it, or the `…`
/// that stands for the tail the fold hid. A second pass that counted them could
/// disagree with the rows on screen, and the cursor would then sit on the wrong
/// one. The caller adds the message's index. The call map is built the same way
/// and for the same reason: a call's row is the grid's (finding A13's shape
/// once more — the paint site is the only place that knows which row belongs to
/// which call).
///
/// `reasoning` is the pane's `Ctrl-T` choice and `fold` the pane's [`Fold`] —
/// how much of each kind of block it paints. Both are threaded in rather than
/// read off a `Chat` this free function has no handle on. `call_folds` is the
/// per-call half of the same threading: one [`Fold`] per entry of
/// `message.tool_calls()`, the human's click where they made one
/// ([`Chat::call_fold`]), and empty — or short of the call — for a caller that
/// has none, when the call paints through the message's fold. `symbols` is the
/// same kind of threading for the glyph rung every call's mark is painted
/// through ([`Symbols`]), and `calls` for the calls themselves: one
/// [`CallBlock`] per entry of `message.tool_calls()` — the digest and the ask's
/// own rows, read once by [`Chat::call_blocks`] — and empty, or short of the
/// call, for a caller that has none, when the header falls back to the call's
/// own arguments read with no result and no workspace to trim a path against
/// rather than guessing one. `age` is the third: how long the agent's running
/// call has been running, where this message is the one that made it
/// ([`Chat::call_age`]) — the in-flight row's `… 12s`. `numbers` is the fourth:
/// the file window this message's payload is, where it is a read's own lines
/// ([`Chat::payload_numbers`]), so the dump carries the numbers a row can be
/// cited by. And `preceded_by_result` and `followed_by_result` are the two
/// facts the blank rows need from *outside* the message: whether the previous
/// message is another result — or there is none — so a run of results gets one
/// leading blank before its first payload, and whether another result's
/// payload comes next, so the closing blank stays after the run
/// ([`closing_blank`]).
///
/// A tool call's header is the *same grid* in both views — the header
/// [`call_grid`] paints, with the arrow's column and the measure's edge
/// unmoved — and the views differ in the ask's own rows and in what follows it:
/// the compact log gives every ask one row (cut at a seam where its line has
/// one) and hides the details and the payload, while the unfolded view gives
/// the ask the rows it needs, then paints the script the call carries ([`call_grid`]
/// reads it off the call's own arguments) and the result's own detail rows, and
/// the result message itself paints the payload at the grid's gutter — one
/// blank row between the header block and that payload, the boundary between
/// the call and what it printed.
///
/// The arguments are the pane's own facts, threaded in one by one — the fold,
/// the two views, and the cached reading — which is one past clippy's limit and
/// deliberately so: a struct bundling them would be a second place that names
/// them, and this function's callers are its only readers.
#[allow(clippy::too_many_arguments)]
fn render_message(
    out: &mut Vec<Line<'static>>,
    message: &Message,
    voice: Option<Voice>,
    width: usize,
    reasoning: bool,
    fold: Fold,
    call_folds: &[Fold],
    symbols: Symbols,
    calls: &[CallBlock],
    age: Option<Duration>,
    numbers: Option<Numbering>,
    preceded_by_result: bool,
    followed_by_result: bool,
) -> Rows {
    let start = out.len();
    let mut rows = Rows::default();
    // The compact log is the fold that gives the result kind no rows; it is also
    // the view whose tool-call rows are the events, and the two facts are one
    // (`Ctrl-O` is the whole of both).
    let compact = fold.hides(Kind::Result);
    match message.role.as_str() {
        "user" => {
            // The mark is painted even for a message that is only an
            // attachment: the `▣` rows below are *what* was said, whoever said
            // it, and the mark is *who* said it. Without it, a picture the
            // human sent would read exactly like a dim line of mush's own.
            let voice = voice.unwrap_or(Voice::Human);
            match folded_block(message, Some(voice)) {
                // The human's own words: theirs, however long. The fold has no
                // number for them ([`voice_kind`]).
                None => {
                    let (mark, style) = voice.mark();
                    mark_rows(
                        out,
                        &mut rows,
                        mark,
                        style,
                        message.text(),
                        width,
                        View::Plain,
                    )
                }
                // The blocks the fold exists for, each through its own kind:
                // mush's own line about a child or a job, and the words another
                // agent addressed to this pane — the brief a child's pane opens
                // with, a parent's steering — which are read the same way.
                Some((kind, head)) => folded_marked(
                    out,
                    &mut rows,
                    head,
                    message.text(),
                    width,
                    kind,
                    fold,
                    None,
                ),
            }
            image_rows(out, message, width);
            rows.grow(out.len() - start);
            closing_blank(out, &mut rows, start);
        }
        "assistant" => {
            // The reasoning comes first because that is the order it decided
            // the turn in: the human reading down the pane sees what the model
            // thought, then what it said. It is a block of its own rather than
            // a third colour on the reply, and it is[`Kind::Reasoning`] to the
            // fold, whose number for it is `usize::MAX`: what the human pressed
            // `Ctrl-T` to read is shown whole, and only a setting that lowers
            // the number makes it fold like any other block.
            // What the turn held when its own rows began, and what it *said*:
            // the reasoning is a block of its own ([`Kind::Reasoning`]) and not
            // prose, so the blank that separates words from the calls they made
            // goes after the reply — while a turn that only thought painted a
            // block of its own all the same, and one that called nothing closes
            // it like any other block.
            let painted = out.len();
            if reasoning {
                reasoning_rows(out, message, width, fold);
                rows.grow(out.len() - start);
            }
            let words = out.len();
            let text = message.text();
            if !text.trim().is_empty() {
                // The reply is the conversation's own text: the one block the
                // fold never touches ([`voice_kind`]'s other exemption), so it
                // goes to the plain painter, not through the fold.
                mark_rows(
                    out,
                    &mut rows,
                    "mush › ",
                    Style::default().fg(Color::Green),
                    text,
                    width,
                    View::Markdown,
                );
            }
            image_rows(out, message, width);
            // The rows a helper painted without a stop of the message's own are
            // padded here, before anything else is pushed: the two maps are
            // *parallel* to `out`, and a row that carried no entry would shift
            // every entry after it onto the wrong row.
            rows.grow(out.len() - start);
            // The prose breathes where it stands, and the calls do not: a turn
            // that said anything — a reply, a picture — closes its own words
            // with the blank, **before** the call rows of the same turn, and a
            // turn whose only rows are calls paints none. The blank used to come
            // after the calls, which is what glued the prose to the call above
            // it and left an empty row under the last call of a speaking turn;
            // the calls of a command-only stretch stay one dense list, so the
            // log reads as the calls with the words around them. The reasoning
            // block is the turn's own thinking and not prose (`words` above),
            // so it stands against the calls it decided.
            // The same rule in both views: what follows a turn's calls is their
            // results' payloads, and in the shown view those close their own
            // block ([`closing_blank`] at the result).
            let spoke = out.len() > words;
            if spoke {
                blank(out, &mut rows);
            }
            // The one clock this turn's rows carry: a call still in flight
            // wears the elapsed time on its row, and the first call without a
            // result is the one running (a batch's results land in order, so
            // the calls behind it have not started). Consumed on that row, so
            // a pending call behind it paints the ask alone.
            let mut age = age;
            for (at, call) in message.tool_calls().iter().enumerate() {
                let fallback;
                let block = match calls.get(at) {
                    Some(block) => block,
                    // A caller with no cache — the tests, and any future read of
                    // a message on its own — reads the call the one way it can:
                    // its own arguments, no result, and no workspace to trim a
                    // path against.
                    None => {
                        fallback = CallBlock {
                            facts: call_digest(
                                &call.function.name,
                                &call.function.arguments,
                                None,
                                std::path::Path::new(""),
                            ),
                            rows: call_grid::ask_rows(
                                &call.function.name,
                                &call.function.arguments,
                            ),
                        };
                        &fallback
                    }
                };
                // The age is *not* a result: the transcript still has no
                // outcome for this call, and the row's sentence is the app's
                // own reading of the tree's phase. It is a borrowed-or-owned
                // fact because the cache's own entry is shared with the other
                // rows of the batch.
                let aged;
                let facts = match (
                    age,
                    // A call whose result landed has a verdict, a measure, or
                    // both; one with neither is the one still running, and the
                    // elapsed time is the only sentence there is to paint.
                    block.facts.outcome.is_none() && block.facts.measure.is_none(),
                ) {
                    (Some(elapsed), true) => {
                        age = None;
                        aged = CallFacts {
                            outcome: Some(CallOutcome {
                                text: format!("… {}", crate::app::short_age(elapsed)),
                                tone: Tone::Running,
                            }),
                            ..block.facts.clone()
                        };
                        &aged
                    }
                    _ => &block.facts,
                };
                let mark = symbols.mark(&call.function.name);
                // The view this call's own block paints through: the human's
                // click where they made one ([`Chat::call_fold`]), and the
                // message's own fold — the conversation's, for a call nobody
                // touched — otherwise. The header's `AskRows` and the details
                // both read *this* fold, so a click-opened call opens whole,
                // while the reply and the reasoning above stay the message's.
                let call_fold = call_folds.get(at).copied().unwrap_or(fold);
                let call_compact = call_fold.hides(Kind::Result);
                // The ask's own view: the compact log gives every call one row,
                // and the unfolded view gives the ask the rows it needs
                // ([`call_grid::AskRows`]).
                let ask_rows = if call_compact {
                    call_grid::AskRows::One
                } else {
                    call_grid::AskRows::Many
                };
                // The grid's rows are this call's own block, marked where they
                // are painted: a click resolves through this map, so it can
                // never name a row the grid did not paint (finding A13's shape:
                // one derivation, two readers).
                for row in call_grid::header(call, facts, width, mark, ask_rows) {
                    out.push(row);
                    rows.push_call(at);
                }
                if !call_compact {
                    for row in call_grid::details(&block.rows, facts, width, mark) {
                        out.push(row);
                        rows.push_call(at);
                    }
                }
            }
            // A turn closes with no blank of its own: its calls' results are
            // the next message's rows, and the blank a speaking turn owes is
            // already behind its words. The one exception is a turn that
            // painted a block of its own and called nothing at all — a thought
            // with no call under it — because nothing follows it to be read
            // against: that block closes the message the way a report does.
            if !spoke && message.tool_calls().is_empty() && out.len() > painted {
                blank(out, &mut rows);
            }
            rows.grow(out.len() - start);
        }
        "tool" => {
            // A result is a file dump, so [`folded_block`] paints it through
            // [`Kind::Result`]; the failure row it may never give up is the
            // fold's own rule ([`Fold`]). A spawn's own report is *not* a dump:
            // mush wrote it, the call's row already says its one fact (`#185 on
            // mush/185`) and its details row names the worktree, so painting it
            // again cost one spawned child two rows ([`spawn_report`]).
            if let Some((kind, head)) = folded_block(message, None) {
                if !spawn_report(message.text()) {
                    // In the unfolded view one blank row stands between the
                    // call's header block (ask, subtitle, details) and the
                    // result's `│ ` payload: that is the boundary between what
                    // the call was and what it printed. A failure keeps its own
                    // `! ` mark and gets no leading blank, and a run of results
                    // gets its one blank before its first payload only
                    // ([`preceded_by_result`]).
                    let failure = message.text().trim_start().starts_with(FAILED);
                    let paints = fold.shown(kind, message.text()) > 0;
                    if !compact && !failure && !preceded_by_result && paints {
                        blank(out, &mut rows);
                    }
                    let payload = rows.stops.len();
                    folded_marked(
                        out,
                        &mut rows,
                        head,
                        message.text(),
                        width,
                        kind,
                        fold,
                        numbers,
                    );
                    // Every row the payload painted is the result's own — and
                    // the call it answers is a fact only the caller can walk to
                    // (`Message::tool_call_id`), so the rows say `Payload` and
                    // the caller resolves them ([`Chat::call_for_result`]). The
                    // picture's label, the leading blank above and the closing
                    // blank below are the *message's* rows and stay nobody's
                    // call.
                    for call in &mut rows.calls[payload..] {
                        *call = Some(RenderCall::Payload);
                    }
                }
            }
            image_rows(out, message, width);
            rows.grow(out.len() - start);
            // A run of results closes its block only where the next thing is
            // not another payload: two results of one turn are one call block,
            // and their one leading blank came before the first payload
            // ([`preceded_by_result`]) while a blank between them would sit
            // inside the block. The compact log paints no payload at all, so it
            // paints no closing blank here either: a result's one kept row is
            // the failure row, and a blank under it would sit inside the call's
            // own block.
            if !compact && !followed_by_result {
                closing_blank(out, &mut rows, start);
            }
        }
        _ => {}
    }
    debug_assert_eq!(
        out.len() - start,
        rows.stops.len(),
        "one map entry per painted row"
    );
    debug_assert_eq!(
        rows.stops.len(),
        rows.calls.len(),
        "the call map is one entry per painted row"
    );
    rows
}

/// The blank that separates one message from the next — or, in the unfolded
/// view, a call's header block from the result's payload — pushed where a
/// message's own words end; see the assistant arm's own rule.
fn blank(out: &mut Vec<Line<'static>>, rows: &mut Rows) {
    out.push(Line::from(""));
    rows.push(None);
}

/// Close a message with the blank that separates it from the next one — where
/// the message painted a row of its own to close.
///
/// Rule 1 of the closing blank: a message the fold gave no rows paints no blank
/// either, because a blank over a block nothing painted is exactly the clutter
/// the compact log exists to remove. Everything else keeps its blank as it
/// always had it, the failure rows included.
fn closing_blank(out: &mut Vec<Line<'static>>, rows: &mut Rows, start: usize) {
    rows.grow(out.len() - start);
    if out.len() > start {
        blank(out, rows);
    }
}

/// Whether a result is mush's own report of a spawn rather than a payload: the
/// sentence [`crate::agent::SPAWNED`] opens, which the call's own row already
/// says in its outcome (`#185 on mush/185`) and, in the unfolded view, in its
/// details row (the worktree). The transcript is where mush's own sentences are
/// found ([`folded_block`] reads [`crate::agent::FAILED`] the same way), and
/// the fold must know: a spawned child is one row.
fn spawn_report(text: &str) -> bool {
    text.trim_start().starts_with(crate::agent::SPAWNED)
}

/// Which view makes a text's rows: the reply's markdown, or the wrapper every
/// other line goes through.
///
/// [`marked`] decides the view from the mark it is handed — the reply's
/// `mush › ` is the one that reaches the parser — and this names that same
/// choice for the caller that has to follow the rows back to their source
/// lines: the two views split rows over a line differently (the view does not
/// paint a heading's `#`s or a fence's own lines), so a map counted off the
/// source alone would point at the wrong row.
#[derive(Clone, Copy)]
enum View {
    Plain,
    Markdown,
}

/// The rows of one marked line, and the source line each is the reading of:
/// [`marked`] paints them and this tags them.
///
/// `marked` wraps each source line on its own (`wrap_text` splits on `\n`
/// first, and the markdown parser is line-local for the same reason), so its
/// rows come out one source line at a time; the head it put on the first row is
/// the width the line was wrapped inside, read back off the row rather than
/// recomputed, so the map cannot disagree with the mark the pane could afford.
///
/// Which source line painted how many rows is the *view's* own answer, not a
/// second walk with the rule restated: the markdown view's count comes from
/// [`mush_core::text::markdown_row_counts`], the map of the same walk that
/// paints the rows, so a fence line that paints a row because its block has no
/// body counts exactly there (finding D14). The `debug_assert` below is what
/// keeps the two row counts from drifting.
fn mark_rows(
    out: &mut Vec<Line<'static>>,
    rows: &mut Rows,
    mark: &str,
    style: Style,
    text: &str,
    width: usize,
    view: View,
) {
    let start = out.len();
    let base = rows.stops.len();
    debug_assert_eq!(out.len(), rows.stops.len(), "the map is one entry per row");
    marked(out, mark, style, text, width);
    let lead = out
        .get(start)
        .and_then(|row| row.spans.first())
        .map_or(0, |head| UnicodeWidthStr::width(head.content.as_ref()));
    let wrap = width.saturating_sub(lead);
    // The markdown view counts its rows with the view's own walk — one entry per
    // source line, fence lines included — and the plain view with one wrap per
    // line, which is the same arithmetic `wrap_text` does on the whole text.
    let counts = match view {
        View::Plain => None,
        View::Markdown => Some(markdown_row_counts(text, wrap)),
    };
    for (line, raw) in text.split('\n').enumerate() {
        let count = match view {
            View::Plain => wrap_text(raw, wrap).len(),
            View::Markdown => counts.as_ref().expect("the map above")[line],
        };
        for _ in 0..count {
            rows.push(Some(Stop::Line(line)));
        }
    }
    // The buffers are parallel, not merely both filled: `marked` pushed the
    // rows and this pushed one entry for each of them, and it is that pairing —
    // the map's index into `out` — that the whole selection reads.
    debug_assert_eq!(
        out.len() - start,
        rows.stops.len() - base,
        "one entry per row"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    use mush_core::text::truncate;

    use crate::app::keys::{self, Intent};
    use crate::app::{Compacting, Focus, Phase};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    /// A `Ctrl-` key as a terminal delivers it.
    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    /// An attached image, as `Ctrl-V` or a pasted path produces one. Its bytes
    /// are what a pop and a restore move around; nothing here looks at them,
    /// and it names no pixel size, so it weighs the bytes.
    fn image(path: &str) -> Image {
        Image::new(path, "image/png", vec![1, 2, 3], None)
    }

    /// Press a key the way the app does: the pure keymap decides which pane
    /// owns it, and the chat runs what it is handed. The editing keys are
    /// tested through the real table rather than a private entry point, so a
    /// key that stopped reaching the box fails here.
    fn press(chat: &mut Chat, key: KeyEvent) -> bool {
        // Not selecting: this helper is how the box's own keys are tested, and
        // the mode's keys are pinned in the tests that open the mode.
        match keys::key(Focus::Chat, false, false, key) {
            Intent::Chat(intent) => {
                // The pane the key is about is the one the chat is showing.
                chat.apply(AgentId::ROOT, intent);
                true
            }
            _ => false,
        }
    }

    /// The chat's half of `Ctrl-O`, as `App::toggle_output` runs it: flip the
    /// view the panes paint through. The key itself is pinned in `keys.rs`'s
    /// own table and in the app's test that presses it.
    fn toggle_output(chat: &mut Chat) {
        chat.set_output(!chat.shows_output());
    }

    fn pane(agent: AgentId) -> Pane<'static> {
        Pane {
            agent,
            words: None,
            spin: 0,
            label: "test-model · ctx ~500k",
        }
    }

    /// An assistant turn carrying the endpoint's own reasoning, the way a
    /// thinking model returns one.
    fn thinking(text: &str, reasoning: &str) -> Message {
        Message {
            reasoning_content: Some(reasoning.into()),
            ..Message::assistant(text)
        }
    }

    /// The human speaks, through the box they type in: what `App::deliver` does,
    /// in the order it does it. A test that pushes a user message *without* this
    /// is testing somebody else's line — which is the whole point of the voice.
    fn say(chat: &mut Chat, agent: AgentId, text: &str) {
        chat.insert(text);
        assert_eq!(chat.take_input().trim(), text);
        chat.push_message(agent, Message::user(text));
    }

    /// The text of the rows a pane would paint.
    fn shown(lines: &[Line<'_>]) -> Vec<String> {
        lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect()
    }

    /// What a pane of this size shows, without its title: the rows are what
    /// every size test here reads.
    fn pane_rows(chat: &Chat, pane: &Pane<'_>, width: usize, height: usize) -> Vec<Line<'static>> {
        chat.painted(pane, width, height).lines
    }

    /// An assistant turn that asked for `calls` tool calls, the shape the actor
    /// emits when it runs a batch — `turn_over` counts the results that answer
    /// it, so a test that wants a turn *in flight* has to ask with a call.
    fn called(calls: usize) -> Message {
        Message {
            tool_calls: Some(
                (0..calls)
                    .map(|at| ToolCall {
                        id: format!("call-{at}"),
                        kind: "function".to_string(),
                        function: mush_core::message::FunctionCall {
                            name: "shell".to_string(),
                            arguments: "{}".to_string(),
                        },
                    })
                    .collect(),
            ),
            ..Message::assistant(format!("asking for {calls}"))
        }
    }

    /// One message's rows, as `render_message` paints them: the map beside them
    /// is the select mode's own, and these tests read the words.
    fn message_rows(
        message: &Message,
        voice: Option<Voice>,
        width: usize,
        reasoning: bool,
    ) -> Vec<Line<'static>> {
        message_rows_under(message, voice, width, reasoning, Fold::DEFAULT)
    }

    /// [`message_rows`] through a fold of the caller's choosing: the pane's
    /// number under the test's control, where the conversation's own is a
    /// `Chat` field.
    fn message_rows_under(
        message: &Message,
        voice: Option<Voice>,
        width: usize,
        reasoning: bool,
        fold: Fold,
    ) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        render_message(
            &mut lines,
            message,
            voice,
            width,
            reasoning,
            fold,
            &[],
            Symbols::SYMBOLS,
            &[],
            None,
            None,
            true,
            false,
        );
        lines
    }

    /// The window between the two events an actor's first turn is made of: the
    /// prompt is published (`AgentEvent::SystemPrompt`) and the first message
    /// has not arrived yet. The meter, the bar and every attach gate that reads
    /// the room left must weigh the prompt the actor *will* send — the audit
    /// measured this window at 0 against a 3,006-byte prompt, a whole prompt
    /// short (D16), and the bounded view is where it closed. This is the pin.
    #[test]
    fn an_agent_whose_actor_said_its_prompt_weighs_it_even_with_nothing_said() {
        let budget = 500_000;
        let mut chat = Chat::bare();
        assert_eq!(
            chat.used_weight_for(AgentId(1), budget),
            0,
            "no actor has said anything yet: an unpublished prompt weighs nothing"
        );

        // The actor's own prompt, published before the run it opens.
        let prompt = Message::system("x".repeat(3_000).as_str());
        let prompt_weight = prompt.weight();
        assert_eq!(prompt_weight, 3_006, "the audit's own measurement");
        chat.learn_system(AgentId(1), prompt);
        assert_eq!(
            chat.used_weight_for(AgentId(1), budget),
            prompt_weight,
            "nothing said yet: the prompt is the whole weight"
        );

        // The first line joins the prompt, it does not replace it.
        chat.push_message(AgentId(1), Message::user("hi"));
        assert_eq!(
            chat.used_weight_for(AgentId(1), budget),
            prompt_weight + Message::user("hi").weight(),
            "the audit's after one line: 3,006 + 6"
        );
        assert_eq!(chat.used_weight_for(AgentId(1), budget), 3_012);
    }

    /// A 40×10 terminal leaves the transcript pane one row tall, and every
    /// message ends with a blank separator: that blank was the only row shown,
    /// so the reply was invisible (finding B4). The trim happens before the
    /// window is cut, for the same reason at every height.
    #[test]
    fn a_one_row_pane_shows_a_message_and_not_the_blank_after_it() {
        let mut chat = Chat::bare();
        say(&mut chat, AgentId::ROOT, "make the lexer faster");
        chat.push_message(AgentId::ROOT, Message::assistant("done — 3× on the bench"));
        let pane = pane(AgentId::ROOT);

        let rows = shown(&pane_rows(&chat, &pane, 38, 1));
        assert_eq!(rows, vec!["mush › done — 3× on the bench"]);
        assert!(
            rows.iter().all(|row| !row.trim().is_empty()),
            "the pane's one row must not be a separator"
        );

        // One row taller, and the message the reply belongs to is in view: the
        // transcript is anchored at the bottom.
        let rows = shown(&pane_rows(&chat, &pane, 38, 3));
        assert_eq!(
            rows,
            vec![
                "you › make the lexer faster",
                "",
                "mush › done — 3× on the bench"
            ]
        );
    }

    /// The window follows the scrollback, and the bottom is where the newest
    /// line is: a pane that is at the bottom needs nothing done to it. A row of
    /// pane is a row of the conversation, so the blank that separates the newest
    /// line from the one before it is painted above it — the pane fills itself,
    /// rather than leaving the bottom row empty and its content floating at the
    /// top of the box.
    #[test]
    fn the_window_follows_the_scrollback() {
        let mut chat = Chat::bare();
        for i in 0..5 {
            say(&mut chat, AgentId::ROOT, &format!("line {i}"));
        }
        let pane = pane(AgentId::ROOT);
        let bottom = shown(&pane_rows(&chat, &pane, 20, 2));
        assert_eq!(
            bottom,
            vec!["", "you › line 4"],
            "anchored at the newest, with the row above it"
        );

        // Up and down are the pane's own keys.
        assert!(press(&mut chat, key(KeyCode::Up)));
        let up = shown(&pane_rows(&chat, &pane, 20, 2));
        assert_ne!(up, bottom, "scrolling shows what was above the fold");
        assert!(up.iter().any(|row| row.contains("line 3")), "{up:?}");

        assert!(press(&mut chat, key(KeyCode::Down)));
        assert_eq!(shown(&pane_rows(&chat, &pane, 20, 2)), bottom);
        // And a new line arrives at the bottom, where the pane already is.
        say(&mut chat, AgentId::ROOT, "line 5");
        assert_eq!(
            shown(&pane_rows(&chat, &pane, 20, 2)),
            vec!["", "you › line 5"]
        );
    }

    /// A pane the human has scrolled away from holds the window it is showing:
    /// lines that arrive afterwards land below it instead of pushing the text
    /// they are reading up the pane — and scrolling back down is what rejoins
    /// the newest line (finding U3).
    #[test]
    fn a_held_window_does_not_follow_the_lines_that_arrive() {
        let mut chat = Chat::bare();
        for index in 0..6 {
            say(&mut chat, AgentId::ROOT, &format!("line {index}"));
        }
        let pane = pane(AgentId::ROOT);
        chat.scroll_by(AgentId::ROOT, 4);
        let held = shown(&pane_rows(&chat, &pane, 20, 2));
        assert!(
            !held.join("\n").contains("line 5"),
            "the pane is away from the newest line: {held:?}"
        );

        say(&mut chat, AgentId::ROOT, "arrived");
        assert_eq!(
            shown(&pane_rows(&chat, &pane, 20, 2)),
            held,
            "the rows the human was reading stayed where they were"
        );

        // The step that leaves the held window rejoins the newest line.
        chat.scroll_by(AgentId::ROOT, -4);
        let bottom = shown(&pane_rows(&chat, &pane, 20, 2));
        assert!(
            bottom.iter().any(|row| row.contains("arrived")),
            "{bottom:?}"
        );
    }

    /// A pane holding rows above the newest line says so in its title: the foot
    /// staying put is what makes it a foot, but a held window and a following
    /// one look identical, and the pane is the only place that fact can live at
    /// every size (finding T10). The marker is derived from the reading, so it
    /// is there the instant they scroll and gone the instant they come back.
    #[test]
    fn a_pane_away_from_the_bottom_says_so_in_its_title() {
        let mut chat = Chat::bare();
        for index in 0..12 {
            say(&mut chat, AgentId::ROOT, &format!("line {index}"));
        }
        assert_eq!(
            chat.painted(&pane(AgentId::ROOT), 60, 6).title,
            " mush ",
            "a pane at the bottom has nothing to say about it"
        );

        chat.scroll_by(AgentId::ROOT, 3);
        assert_eq!(
            chat.painted(&pane(AgentId::ROOT), 60, 6).title,
            " mush · scrolled ↑3 rows · PgDn "
        );

        // Both of the title's facts fit side by side: the foot's own count —
        // which the title carries only when the pane has no row to spend on the
        // count line — and the reading position.
        chat.note_for(AgentId::ROOT, "a long note ".repeat(20));
        let painted = chat.painted(&pane(AgentId::ROOT), 60, 2);
        assert!(
            painted.title.contains("/notes") && painted.title.contains("scrolled ↑3 rows"),
            "both facts fit: {}",
            painted.title
        );
        assert_eq!(
            chat.painted(&pane(AgentId(1)), 60, 6).title,
            " agent #1 ",
            "another pane is still at the bottom"
        );

        chat.scroll_by(AgentId::ROOT, -3);
        assert_eq!(
            chat.painted(&pane(AgentId::ROOT), 60, 6).title,
            " mush ",
            "and coming back to the newest line takes the marker with it"
        );
    }

    /// Scrolling is per conversation: one pane's position is not another's, so
    /// reading a child's scrollback cannot move the root's (finding U3).
    #[test]
    fn one_panes_position_is_not_anothers() {
        let mut chat = Chat::bare();
        for index in 0..6 {
            say(&mut chat, AgentId::ROOT, &format!("root {index}"));
            say(&mut chat, AgentId(1), &format!("child {index}"));
        }
        let root = pane(AgentId::ROOT);
        let child = pane(AgentId(1));
        let child_rows = shown(&pane_rows(&chat, &child, 20, 2));

        chat.scroll_by(AgentId::ROOT, 3);
        assert_ne!(
            shown(&pane_rows(&chat, &root, 20, 2)),
            shown(&pane_rows(&chat, &child, 20, 2)),
            "the root scrolled"
        );
        assert_eq!(
            shown(&pane_rows(&chat, &child, 20, 2)),
            child_rows,
            "the child's pane did not move"
        );
    }

    /// The provenance of the row at the pane's bottom edge, as the frame
    /// publishes it: what a fold key re-bases a held window around.
    fn bottom_row(chat: &Chat, pane: &Pane<'_>, width: usize, height: usize) -> (usize, Stop) {
        chat.painted(pane, width, height)
            .anchor
            .expect("the pane's bottom edge has a source row")
            .at
    }

    /// Scroll the pane until the row with provenance `at` is *provably* its
    /// bottom edge: the frame's anchor is that provenance with nothing painted
    /// under it.
    ///
    /// The offset is found by painting the pane's own windows — the walk the
    /// frame runs ([`Chat::window`]) — until one shows the row at the edge,
    /// rather than by counting rows and hoping the count is what a window
    /// makes: a build's closing blanks are trimmed before its window is cut,
    /// and the count can land a row or two off it.
    fn scroll_to(chat: &mut Chat, pane: &Pane<'_>, width: usize, height: usize, at: (usize, Stop)) {
        assert_eq!(
            chat.reading(pane.agent),
            Reading::Following,
            "the helper starts at the bottom"
        );
        let transcript = chat.transcript(pane.agent);
        // The whole transcript painted: the search's bound, and what says the
        // row is nowhere to be found when no offset shows it.
        let all = chat.window(pane.agent, transcript, width, usize::MAX / 2, 0);
        for offset in 0..=all.rows.len() {
            let window = chat.window(pane.agent, transcript, width, height, offset);
            if window.anchor() == Some(Anchor { at, below: 0 }) {
                chat.scroll_by(pane.agent, offset as i64);
                assert_eq!(
                    chat.painted(pane, width, height).anchor,
                    Some(Anchor { at, below: 0 }),
                    "the pane the frame paints shows the row at the edge: {:?}",
                    shown(&chat.body(pane, width, height).lines),
                );
                return;
            }
        }
        panic!("no offset puts {at:?} at the edge: {:?}", shown(&all.lines));
    }

    /// The conversation the fold tests scroll through: the human's own lines —
    /// the last of them long enough to wrap on a narrow pane — and then a turn
    /// whose call and result are what `Ctrl-O` changes: the payload at the
    /// fold's eight rows, or at none.
    fn a_call_to_scroll_through() -> Chat {
        let mut chat = Chat::bare();
        for line in 0..11 {
            say(&mut chat, AgentId::ROOT, &format!("line {line}"));
        }
        say(
            &mut chat,
            AgentId::ROOT,
            "line 11, with enough words on it to wrap on a narrow pane and not on a wide one",
        );
        chat.push_message(
            AgentId::ROOT,
            Message {
                tool_calls: Some(vec![tool_call(
                    "c1",
                    "shell",
                    r#"{"command":"cargo test -p mush-core --all-targets -- --nocapture"}"#,
                )]),
                ..Message::assistant("")
            },
        );
        let output: String = (0..20)
            .map(|n| format!("test line_{n} ... ok"))
            .collect::<Vec<_>>()
            .join("\n");
        chat.push_message(AgentId::ROOT, Message::tool("c1", &output));
        // The shown view: the launch compact log paints none of the payload,
        // and this test is about the fold that takes the rows away.
        chat.set_output(true);
        chat
    }

    /// A conversation whose last turn is a thought with nothing said around it:
    /// `Ctrl-T` adds and takes away the rows under the human's own line, and
    /// the thought is long enough that putting them back needs a window taller
    /// than the pane.
    fn a_thought_to_scroll_through() -> Chat {
        let mut chat = Chat::bare();
        for line in 0..14 {
            say(&mut chat, AgentId::ROOT, &format!("line {line}"));
        }
        let reasoning: String = (0..30)
            .map(|n| format!("weighing line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        chat.push_message(AgentId::ROOT, thinking("", &reasoning));
        chat.set_reasoning(true);
        chat
    }

    /// A fold key pressed on a pane that is holding a window re-bases it: the
    /// row at the bottom edge is the same source row afterwards, in the same
    /// place on the pane, and the pane is still holding. A count of rows could
    /// not do this — the offset *is* a count, and the fold changes the rows it
    /// counts — and the pane pays the count back by painting the held
    /// transcript's own tail, at the width its rows were painted at.
    #[test]
    fn a_fold_keeps_the_held_row_at_the_panes_bottom_edge() {
        let (width, height) = (60, 12);
        let pane = pane(AgentId::ROOT);
        let mut chat = a_call_to_scroll_through();
        // The human's own line, with the whole call block under it: the rows
        // the compact log is about to take away.
        let at = (11, Stop::Line(0));
        scroll_to(&mut chat, &pane, width, height, at);
        let held = chat
            .painted(&pane, width, height)
            .anchor
            .expect("the pane's bottom edge has a source row");
        assert_eq!(held.at, at);
        assert_eq!(held.below, 0, "the edge itself is the row");
        let edge = shown(&chat.body(&pane, width, height).lines)
            .last()
            .cloned()
            .expect("the pane has rows");
        let Reading::Holding {
            offset: shown_rows,
            up_to,
        } = chat.reading(AgentId::ROOT)
        else {
            panic!("the pane is holding a window");
        };

        // The compact log: the payload is gone, the call's own ask is one row.
        toggle_output(&mut chat);
        chat.re_anchor(AgentId::ROOT, width, height, held);
        assert_eq!(
            bottom_row(&chat, &pane, width, height),
            at,
            "the row is at the edge again: {:?}",
            shown(&chat.body(&pane, width, height).lines),
        );
        assert_eq!(
            shown(&chat.body(&pane, width, height).lines)
                .last()
                .cloned(),
            Some(edge),
            "and it is still the same painted row"
        );
        let Reading::Holding {
            offset: compact,
            up_to: same,
        } = chat.reading(AgentId::ROOT)
        else {
            panic!("the pane is still holding, not following");
        };
        assert!(compact > 0, "the window is still above the bottom");
        assert!(
            compact < shown_rows,
            "the fold took rows from under it: {compact} < {shown_rows}"
        );
        assert_eq!(same, up_to, "the window is the held transcript's");

        // And back: the same key brings the rows again, and the search walks
        // past what it added under the row.
        toggle_output(&mut chat);
        chat.re_anchor(AgentId::ROOT, width, height, held);
        assert_eq!(bottom_row(&chat, &pane, width, height), at);
        let Reading::Holding {
            offset: folded_back,
            ..
        } = chat.reading(AgentId::ROOT)
        else {
            panic!("the pane is still holding");
        };
        assert!(
            folded_back > compact,
            "the rows came back under the row: {folded_back} > {compact}"
        );
    }

    /// The reasoning is rows like any other kind's, and `Ctrl-T` adds and takes
    /// them away: a pane holding a window keeps the row at its edge through
    /// both, and holds it rather than following even where the fold leaves the
    /// held transcript's own bottom at the edge.
    #[test]
    fn a_fold_keeps_the_held_row_at_the_edge_when_the_reasoning_moves() {
        let (width, height) = (60, 14);
        let pane = pane(AgentId::ROOT);
        let mut chat = a_thought_to_scroll_through();
        // The human's own line, with the thought's rows under it.
        let at = (13, Stop::Line(0));
        scroll_to(&mut chat, &pane, width, height, at);
        let held = chat
            .painted(&pane, width, height)
            .anchor
            .expect("the pane's bottom edge has a source row");
        let Reading::Holding {
            offset: thinking,
            up_to,
        } = chat.reading(AgentId::ROOT)
        else {
            panic!("the pane is holding a window");
        };

        // Hidden: the thought's rows go, and what is under the row is the
        // transcript's own bottom — the hold is kept, at zero.
        chat.set_reasoning(false);
        chat.re_anchor(AgentId::ROOT, width, height, held);
        assert_eq!(bottom_row(&chat, &pane, width, height), at);
        assert_eq!(
            chat.reading(AgentId::ROOT),
            Reading::Holding { offset: 0, up_to },
            "a zero offset is still a hold: the bottom of the held transcript"
        );

        // Shown again: the rows come back under the row — the same window the
        // fold started from, and the search needed a walk taller than the pane
        // to find it.
        chat.set_reasoning(true);
        chat.re_anchor(AgentId::ROOT, width, height, held);
        assert_eq!(bottom_row(&chat, &pane, width, height), at);
        assert_eq!(
            chat.reading(AgentId::ROOT),
            Reading::Holding {
                offset: thinking,
                up_to
            },
            "the thought's rows are under the row again"
        );
        assert!(
            thinking > height,
            "the rows under the row are past the pane's own window: {thinking}"
        );
    }

    /// A pane at the bottom has nothing to anchor: the fold key leaves it
    /// following, with the newest row at its bottom edge.
    #[test]
    fn a_fold_leaves_a_pane_at_the_bottom_following() {
        let (width, height) = (60, 12);
        let pane = pane(AgentId::ROOT);
        let mut chat = a_call_to_scroll_through();
        // A line after the call block, so the fold changes rows *above* the
        // edge: the bottom row itself is not the fold's to keep.
        say(&mut chat, AgentId::ROOT, "and now?");
        assert_eq!(chat.reading(AgentId::ROOT), Reading::Following);
        let newest = bottom_row(&chat, &pane, width, height);
        assert_eq!(
            newest,
            (14, Stop::Line(0)),
            "the newest line is at the edge"
        );
        let held = chat
            .painted(&pane, width, height)
            .anchor
            .expect("the pane's bottom edge has a source row");

        toggle_output(&mut chat);
        chat.re_anchor(AgentId::ROOT, width, height, held);
        assert_eq!(
            chat.reading(AgentId::ROOT),
            Reading::Following,
            "a pane at the bottom still follows"
        );
        assert_eq!(
            bottom_row(&chat, &pane, width, height),
            newest,
            "and the newest line is still what its edge shows"
        );
    }

    /// A fold that paints the anchor's own row away cannot put it back. The
    /// position is the human's: the count they had is the count they keep, and
    /// neither a jump to the bottom nor a guess at another row is theirs to be
    /// given.
    #[test]
    fn a_fold_that_takes_the_anchors_row_away_leaves_the_position_alone() {
        let (width, height) = (60, 12);
        let pane = pane(AgentId::ROOT);
        let mut chat = a_call_to_scroll_through();
        // A row of the result's own payload: on the pane in the shown view, and
        // nothing at all in the compact log.
        let at = (13, Stop::Line(1));
        scroll_to(&mut chat, &pane, width, height, at);
        let held = chat
            .painted(&pane, width, height)
            .anchor
            .expect("the pane's bottom edge has a source row");
        let before = chat.reading(AgentId::ROOT);

        toggle_output(&mut chat);
        chat.re_anchor(AgentId::ROOT, width, height, held);
        assert_eq!(
            chat.reading(AgentId::ROOT),
            before,
            "the count is the one the human had"
        );
        // No panic, and the pane paints the conversation it has: the rows above
        // the anchor, and none of the payload the fold took away.
        let rows = shown(&pane_rows(&chat, &pane, width, height));
        assert!(
            rows.iter().any(|row| row.contains("you › line 4")),
            "{rows:?}"
        );
        assert!(
            !rows.iter().any(|row| row.contains("test line_19")),
            "the compact log paints no payload: {rows:?}"
        );
    }

    /// A block's rows are a fact about the pane's width — the wrap and the cut —
    /// so the re-base counts them at the width the rows were painted at: the
    /// anchor comes back at a wide pane and at a narrow one, and neither paints
    /// a row the fold took away.
    #[test]
    fn the_held_row_comes_back_at_the_width_the_pane_wraps_at() {
        for (width, height) in [(100, 14), (28, 14)] {
            let pane = pane(AgentId::ROOT);
            let mut chat = a_call_to_scroll_through();
            // The wrapped human line: the row the pane's edge shows is its last
            // wrapped row, and the fold changes rows below it at both widths.
            let at = (11, Stop::Line(0));
            scroll_to(&mut chat, &pane, width, height, at);
            let held = chat
                .painted(&pane, width, height)
                .anchor
                .expect("the pane's bottom edge has a source row");
            let edge = shown(&chat.body(&pane, width, height).lines)
                .last()
                .cloned()
                .expect("the pane has rows");

            toggle_output(&mut chat);
            chat.re_anchor(AgentId::ROOT, width, height, held);
            assert_eq!(
                bottom_row(&chat, &pane, width, height),
                at,
                "{width} columns: the row is at the edge again"
            );
            let after = chat.body(&pane, width, height);
            assert_eq!(
                shown(&after.lines).last().cloned(),
                Some(edge),
                "{width} columns: the same wrapped row"
            );
            let rows = shown(&pane_rows(&chat, &pane, width, height));
            assert!(
                !rows.iter().any(|row| row.contains("test line_19")),
                "{width} columns: the compact log paints no payload: {rows:?}"
            );
        }
    }

    /// Re-basing is a position, not a mode: the hold it leaves is the one
    /// `scroll_by` moves, so a step up and back down lands on the same row at
    /// the edge, and the step that leaves the held window is still the step
    /// that takes the newest line.
    #[test]
    fn re_basing_leaves_the_step_that_rejoins_the_newest_line_alone() {
        let (width, height) = (60, 12);
        let pane = pane(AgentId::ROOT);
        let mut chat = a_call_to_scroll_through();
        let at = (10, Stop::Line(0));
        scroll_to(&mut chat, &pane, width, height, at);
        let held = chat
            .painted(&pane, width, height)
            .anchor
            .expect("the pane's bottom edge has a source row");
        toggle_output(&mut chat);
        chat.re_anchor(AgentId::ROOT, width, height, held);
        let Reading::Holding { offset, up_to } = chat.reading(AgentId::ROOT) else {
            panic!("the pane is holding");
        };
        assert!(offset > 0);

        // One row up: the window moves and the row leaves the edge. One row
        // down again: the row is back at the edge, at the offset the re-base
        // set.
        chat.scroll_by(AgentId::ROOT, 1);
        assert_ne!(chat.painted(&pane, width, height).anchor, Some(held));
        chat.scroll_by(AgentId::ROOT, -1);
        assert_eq!(chat.painted(&pane, width, height).anchor, Some(held));
        assert_eq!(
            chat.reading(AgentId::ROOT),
            Reading::Holding { offset, up_to }
        );

        // Down to the bottom of the held window and one step past it: the step
        // that leaves the held window is the step that takes the newest line.
        // The newest row the compact log *paints* is the call's own, above the
        // payload the fold took away, and the bottom edge is its last source
        // row — the human's own line under which the call block sits.
        chat.scroll_by(AgentId::ROOT, -(offset as i64));
        assert_eq!(chat.reading(AgentId::ROOT), Reading::Following);
        assert_eq!(bottom_row(&chat, &pane, width, height), (11, Stop::Line(0)));
    }

    /// The re-base is the painted pane's, and only its: another agent's held
    /// window has no frame, no measure and nobody reading it, so the fold
    /// leaves its count alone until the human is looking at that pane.
    #[test]
    fn a_fold_re_bases_only_the_pane_the_frame_painted() {
        let (width, height) = (60, 12);
        let mut chat = a_call_to_scroll_through();
        for line in 0..8 {
            say(&mut chat, AgentId(1), &format!("child {line}"));
        }
        chat.scroll_by(AgentId::ROOT, 9);
        chat.scroll_by(AgentId(1), 4);
        let child = pane(AgentId(1));
        let before = shown(&pane_rows(&chat, &child, width, height));
        let reading = chat.reading(AgentId(1));

        let pane = pane(AgentId::ROOT);
        let held = chat
            .painted(&pane, width, height)
            .anchor
            .expect("the pane's bottom edge has a source row");
        toggle_output(&mut chat);
        chat.re_anchor(AgentId::ROOT, width, height, held);

        assert_eq!(
            chat.reading(AgentId(1)),
            reading,
            "the child's reading is the child's"
        );
        assert_eq!(
            shown(&pane_rows(&chat, &child, width, height)),
            before,
            "and its rows did not move"
        );
    }

    /// What `Enter` copies is the message's own text, byte for byte: a pane's
    /// soft wrap of a paragraph is a fact about the screen, and a paragraph's
    /// own newlines are facts about the text. The pane must wrap more rows than
    /// the text has lines for this to say anything, so the painted rows are
    /// read beside the copy.
    #[test]
    fn a_reply_is_copied_as_the_message_wrote_it() {
        let reply = "the first paragraph, long enough that a narrow pane wraps it more than once\n\nand a second paragraph\n\nand a third";
        let mut chat = Chat::bare();
        chat.push_message(AgentId::ROOT, Message::assistant(reply));
        assert!(chat.start_select(AgentId::ROOT).is_none(), "the mode is on");
        chat.select_apply(AgentId::ROOT, SelectKey::First);
        chat.select_apply(AgentId::ROOT, SelectKey::Extend(keys::PAGE));
        let copied = chat
            .select_apply(AgentId::ROOT, SelectKey::Copy)
            .expect("Enter copies");
        assert_eq!(copied.text, reply, "the message's own bytes");
        assert_eq!(
            copied.line,
            format!(
                "copied {} lines from #0's reply — {} bytes",
                reply.split('\n').count(),
                reply.len()
            )
        );
        assert!(!chat.selecting(), "Enter leaves the mode");

        let pane = pane(AgentId::ROOT);
        let painted = chat.painted(&pane, 20, 12);
        assert!(
            painted.lines.len() > reply.split('\n').count(),
            "the pane wrapped the paragraphs: {}",
            shown(&painted.lines).join(" / ")
        );
    }

    /// A reply that is nothing but fence lines is a turn the human must be able
    /// to see: a fence line paints its own row when its block has no body, so
    /// the pane shows the three backticks the model wrote instead of a `mush › `
    /// mark over nothing — and the select mode advertises `Enter copies` only
    /// where there is a cursor to see (finding D14).
    #[test]
    fn a_reply_of_only_a_fence_is_not_an_invisible_turn() {
        for text in ["```", "```\n```", "```\n\n```"] {
            let mut chat = Chat::bare();
            chat.push_message(AgentId::ROOT, Message::assistant(text));
            let pane = pane(AgentId::ROOT);
            let rows = shown(&pane_rows(&chat, &pane, 40, 10));
            assert!(
                rows.iter().any(|row| row.contains("```")),
                "{text:?} paints its fence lines: {rows:?}"
            );
            assert!(chat.start_select(AgentId::ROOT).is_none(), "the mode is on");
            let painted = chat.painted(&pane, 40, 10);
            assert!(
                painted
                    .select
                    .as_ref()
                    .is_some_and(|select| !select.cursor.is_empty()),
                "{text:?} paints the cursor where it says it is: {:?}",
                painted.title
            );
        }

        // The copy is still the source, so the fence bytes the human selects
        // are the model's own — the view only decided how to paint them.
        let mut chat = Chat::bare();
        chat.push_message(AgentId::ROOT, Message::assistant("```"));
        chat.start_select(AgentId::ROOT);
        let copied = chat
            .select_apply(AgentId::ROOT, SelectKey::Copy)
            .expect("Enter copies");
        assert_eq!(copied.text, "```");
        assert_eq!(copied.line, "copied 1 line from #0's reply — 3 bytes");
    }

    /// The frame may never confuse "no mode" with "mode with no visible row":
    /// every source line the pane calls selectable paints a cursor somewhere.
    /// A reply's fence line inside a block that *does* have a body is the case
    /// that used to paint none at all while the title promised `Enter copies`
    /// (finding D14); a folded result's hidden tail and a wrapped paragraph are
    /// the same invariant's other shapes.
    #[test]
    fn the_select_cursor_has_a_row_on_every_line_lines_of_names() {
        let long = (0..20)
            .map(|n| format!("line {n}: a\tb"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut chat = Chat::bare();
        say(&mut chat, AgentId::ROOT, "a human line\nand a second");
        chat.push_message(AgentId::ROOT, Message::assistant("```\nlet x = 1;\n```"));
        chat.push_message(
            AgentId::ROOT,
            Message::assistant(
                "a plain reply, long enough to wrap over a few rows at this width and then some",
            ),
        );
        chat.push_message(AgentId::ROOT, Message::tool("call_1", &long));
        let pane = pane(AgentId::ROOT);
        assert!(chat.start_select(AgentId::ROOT).is_none(), "the mode is on");

        let transcript = chat.transcript(AgentId::ROOT).to_vec();
        for (index, message) in transcript.iter().enumerate() {
            let Some(lines) = lines_of(message) else {
                continue;
            };
            for (line, source) in lines.iter().enumerate() {
                chat.select.as_mut().expect("the mode is on").cursor = (index, Stop::Line(line));
                let painted = chat.painted(&pane, 20, 8);
                let select = painted.select.expect("the mode paints a cursor");
                assert!(
                    !select.cursor.is_empty(),
                    "message {index} line {line} ({source:?}) has no cursor row: {}",
                    shown(&painted.lines).join(" / ")
                );
            }
        }
    }

    /// A tool result is copied whole, byte for byte, including the lines the
    /// fold hides: the fold bounds the frame, not the transcript — and a
    /// soft wrap would have eaten the tab or the indent. The chat asks for the
    /// shown view (`Ctrl-O`): a fresh chat opens in the compact log, where the
    /// result paints no block at all and there is no row for the cursor to
    /// stand on, let alone a hidden tail under one.
    #[test]
    fn a_tool_result_is_copied_byte_exact() {
        let result = (0..20)
            .map(|n| format!("line {n}: a\tb"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut chat = Chat::bare();
        chat.set_output(true);
        chat.push_message(AgentId::ROOT, Message::tool("call_1", &result));
        chat.start_select(AgentId::ROOT);
        // The cursor starts on the newest line, so a shift-page back past the
        // oldest one is a selection of the whole result — the 11 lines a page
        // covers are not the transcript, and the copy is not the pane.
        chat.select_apply(AgentId::ROOT, SelectKey::Extend(-2 * keys::PAGE));
        let copied = chat
            .select_apply(AgentId::ROOT, SelectKey::Copy)
            .expect("Enter copies");
        assert_eq!(copied.text, result, "the whole result, cap and all");
        assert_eq!(
            copied.line,
            format!(
                "copied 20 lines from #0's tool result — {} bytes",
                result.len()
            )
        );
    }

    /// The select cursor and the click name the same rows: a click opens a
    /// call's payload onto the pane ([`Chat::toggle_call`]), and the cursor
    /// steps onto exactly the rows the pane painted — while the payload the
    /// compact log hides is no stop at all, so `↑` cannot land on a line that
    /// was never on screen.
    #[test]
    fn the_select_cursor_walks_the_rows_a_click_opened() {
        let mut chat = Chat::bare();
        chat.push_message(
            AgentId::ROOT,
            Message {
                tool_calls: Some(vec![tool_call("c1", "read_file", r#"{"path":"a.rs"}"#)]),
                ..Message::assistant("checking")
            },
        );
        chat.push_message(AgentId::ROOT, Message::tool("c1", "alpha\nbeta"));
        say(&mut chat, AgentId::ROOT, "thanks");

        // The launch view gives the result kind no rows, so the block is no
        // stop: from the human's own line, `↑` lands on the reply — the payload
        // it stepped over is one the pane never painted.
        assert!(chat.start_select(AgentId::ROOT).is_none(), "the mode is on");
        let at = |chat: &Chat| chat.select.as_ref().expect("the mode is on").cursor;
        assert_eq!(at(&chat), (2, Stop::Line(0)), "the newest line");
        chat.select_apply(AgentId::ROOT, SelectKey::Move(-1));
        assert_eq!(
            at(&chat),
            (0, Stop::Line(0)),
            "the hidden payload is not a stop"
        );

        // The click opens the call, and the payload becomes a row the pane
        // paints: the same step reaches it, and `Enter` copies its own line.
        chat.toggle_call(AgentId::ROOT, 0, 0);
        let rows = shown(&pane_rows(&chat, &pane(AgentId::ROOT), 80, 10));
        assert!(
            rows.iter().any(|row| row.contains("alpha")),
            "the opened payload is painted: {rows:?}"
        );
        chat.select_apply(AgentId::ROOT, SelectKey::Move(1));
        assert_eq!(at(&chat), (1, Stop::Line(0)), "the payload's own line");
        let copied = chat
            .select_apply(AgentId::ROOT, SelectKey::Copy)
            .expect("Enter copies");
        assert_eq!(copied.text, "alpha");
        assert_eq!(copied.line, "copied 1 line from #0's tool result — 5 bytes");
        assert!(!chat.selecting(), "Enter leaves the mode");
    }

    /// The human's own message is the text they typed, newlines and all.
    #[test]
    fn the_humans_own_message_is_copied_as_it_was_typed() {
        let mut chat = Chat::bare();
        say(&mut chat, AgentId::ROOT, "one\ntwo");
        chat.start_select(AgentId::ROOT);
        chat.select_apply(AgentId::ROOT, SelectKey::First);
        chat.select_apply(AgentId::ROOT, SelectKey::Extend(keys::PAGE));
        let copied = chat
            .select_apply(AgentId::ROOT, SelectKey::Copy)
            .expect("Enter copies");
        assert_eq!(copied.text, "one\ntwo");
        assert_eq!(copied.line, "copied 2 lines from your message — 7 bytes");
    }

    /// The human's words to a busy agent are painted the instant they are sent —
    /// dim, marked `queued`, under the window and above the foot — while the
    /// transcript itself does not have them yet: the actor reads them at its
    /// next message boundary, and a pane that said otherwise is the lie the
    /// human reported (their line between the rows of a turn already begun, the
    /// model's old reply reading as the answer to it). The mark stands at the
    /// pane's right edge, the column a tool row's measure uses, and the row is
    /// no stop of the select mode: that walk is over transcript source lines,
    /// and a queued line has none.
    #[test]
    fn the_humans_queued_words_are_painted_dim_and_marked_queued() {
        let mut chat = Chat::bare();
        chat.push_message(AgentId::ROOT, called(2));
        chat.push_message(AgentId::ROOT, Message::tool("call-0", "one line"));
        chat.start_select(AgentId::ROOT);
        chat.queue_message(
            AgentId::ROOT,
            Message::user("also rename the module"),
            false,
        );

        assert_eq!(
            chat.transcript(AgentId::ROOT).len(),
            2,
            "the words are queued, not in the transcript"
        );
        let painted = chat.painted(&pane(AgentId::ROOT), 60, 12);
        let rows = shown(&painted.lines);
        let at = rows
            .iter()
            .position(|row| row.contains("also rename the module"))
            .expect("the pane paints the words the moment they are sent");
        assert!(rows[at].starts_with("you › "), "{:?}", rows[at]);
        assert!(rows[at].ends_with("queued"), "{:?}", rows[at]);
        // The whole row is dim: the pane paints what the model has not read in
        // its own grey — the mark included, so it cannot be taken for a turn the
        // model has seen.
        assert!(
            painted.lines[at]
                .spans
                .iter()
                .all(|span| span.style.fg == Some(Color::DarkGray)),
            "{:?}",
            painted.lines[at]
        );
        let select = painted.select.expect("the mode is on");
        assert!(
            !select.cursor.contains(&at) && !select.selected.contains(&at),
            "the queued row is not a stop the cursor can stand on"
        );
    }

    /// A reply already on the wire when the human sent comes *above* their
    /// words: the actor parks a nudge only after the reply is read
    /// (`agent::run_turns`), so the reply is not an answer to the words and the
    /// pane may not make it one — the reported lie, in the other direction.
    /// The words land when that reply's own turn is over.
    #[test]
    fn a_reply_already_on_the_wire_lands_above_the_humans_words() {
        let mut chat = Chat::bare();
        chat.push_message(AgentId::ROOT, Message::assistant("the turn before"));
        chat.queue_message(AgentId::ROOT, Message::user("also rename the module"), true);

        chat.push_message(AgentId::ROOT, Message::assistant("the reply in flight"));

        let said: Vec<String> = chat
            .transcript(AgentId::ROOT)
            .iter()
            .map(|message| message.text().to_string())
            .collect();
        assert_eq!(
            said,
            [
                "the turn before",
                "the reply in flight",
                "also rename the module"
            ],
            "the reply the human interrupted is not painted as the answer"
        );
        assert!(
            !shown(&pane_rows(&chat, &pane(AgentId::ROOT), 60, 12))
                .iter()
                .any(|row| row.contains("queued")),
            "and the pane stops saying they are waiting"
        );
    }

    /// A line sent while a *tool* was running waits for that turn: its assistant
    /// message is already in the transcript, so the words land after the results
    /// the batch still owes — where the actor folds them in — and not one row
    /// earlier. Two sends before one boundary keep their order, and both paint
    /// while they wait.
    #[test]
    fn the_queued_words_land_when_the_turn_in_flight_is_over() {
        let mut chat = Chat::bare();
        chat.push_message(AgentId::ROOT, called(2));
        chat.push_message(AgentId::ROOT, Message::tool("call-0", "one line"));
        chat.queue_message(AgentId::ROOT, Message::user("first"), false);
        chat.queue_message(AgentId::ROOT, Message::user("second"), false);

        let rows = shown(&pane_rows(&chat, &pane(AgentId::ROOT), 60, 12));
        let first = rows
            .iter()
            .position(|row| row.contains("you › first"))
            .expect("the first words are painted");
        let second = rows
            .iter()
            .position(|row| row.contains("you › second"))
            .expect("the second words are painted");
        assert!(first < second, "in the order they were sent: {rows:?}");

        // The second and last result of the batch: the turn is over, and only
        // now do the words belong in the conversation.
        chat.push_message(AgentId::ROOT, Message::tool("call-1", "two lines"));

        let said: Vec<String> = chat
            .transcript(AgentId::ROOT)
            .iter()
            .map(|message| message.text().to_string())
            .collect();
        assert_eq!(
            said,
            ["asking for 2", "one line", "two lines", "first", "second"]
        );
        assert_eq!(
            chat.queued(AgentId::ROOT).count(),
            0,
            "nothing is left waiting"
        );
    }

    /// The record holds the words from the send — the stored view is what the
    /// next request carries (`Chat::bounded_transcript`) — and holds them once:
    /// landing moves the line into the transcript it was heading for, it does
    /// not add a second copy. A crash between the send and the boundary must
    /// not lose the request the send blocks on.
    #[test]
    fn the_stored_view_carries_the_words_the_pane_has_not_landed() {
        let budget = 1 << 20;
        let mut chat = Chat::bare();
        chat.push_message(AgentId::ROOT, Message::assistant("the turn before"));
        chat.queue_message(AgentId::ROOT, Message::user("a request from the box"), true);
        let stored = |chat: &Chat| -> Vec<String> {
            chat.bounded_transcript(AgentId::ROOT, budget)
                .into_iter()
                .filter(|message| message.role != "system")
                .map(|message| message.text().to_string())
                .collect()
        };
        assert_eq!(
            stored(&chat),
            ["the turn before", "a request from the box"],
            "the file holds a line the pane has not landed"
        );
        assert!(
            chat.used_weight_for(AgentId::ROOT, budget) > 0,
            "and the meter counts the words the next request will carry"
        );

        chat.push_message(AgentId::ROOT, Message::assistant("heard"));
        assert_eq!(
            stored(&chat),
            ["the turn before", "heard", "a request from the box"]
        );
    }

    /// A replacement takes the queued lines with it — a fold's summary and a
    /// restore are *other* conversations — and so does `Ctrl-N` (`clear`) and a
    /// reaped agent (`forget`): a line the human sent into a conversation that
    /// is gone must not be dropped into the one that took its place.
    #[test]
    fn a_replaced_transcript_takes_the_queued_lines_with_it() {
        let mut chat = Chat::bare();
        chat.push_message(AgentId(1), called(1));
        chat.queue_message(AgentId(1), Message::user("half said"), false);
        assert_eq!(chat.queued(AgentId(1)).count(), 1);
        chat.replace_transcript(AgentId(1), vec![Message::user("a summary")]);
        assert_eq!(chat.queued(AgentId(1)).count(), 0, "the summary is new");

        chat.push_message(AgentId(2), called(1));
        chat.queue_message(AgentId(2), Message::user("half said"), false);
        chat.forget(AgentId(2));
        assert_eq!(chat.queued(AgentId(2)).count(), 0, "a reaped agent is gone");

        chat.push_message(AgentId(3), called(1));
        chat.queue_message(AgentId(3), Message::user("half said"), false);
        chat.clear();
        assert_eq!(chat.queued(AgentId(3)).count(), 0, "so is the last chat");
    }

    /// A message whose bytes are gone carries its placeholder, and that is what
    /// the copy is: a selection over the transcript is the transcript's text,
    /// not the picture that once was there.
    #[test]
    fn a_message_that_dropped_its_images_carries_its_placeholder() {
        let mut message = Message::user_with_images("look at this", vec![image("shot.png")]);
        message.drop_images();
        let text = message.text().to_string();
        assert!(text.contains("[image: shot.png (png)"), "{text}");
        let mut chat = Chat::bare();
        chat.push_message(AgentId::ROOT, message);
        chat.start_select(AgentId::ROOT);
        chat.select_apply(AgentId::ROOT, SelectKey::First);
        chat.select_apply(AgentId::ROOT, SelectKey::Extend(keys::PAGE));
        let copied = chat
            .select_apply(AgentId::ROOT, SelectKey::Copy)
            .expect("Enter copies");
        assert_eq!(copied.text, text);
    }

    /// A selection that crosses a message boundary joins the messages at the
    /// lines the selection starts and ends on, and says how many messages it
    /// came from.
    #[test]
    fn a_selection_spanning_two_messages_joins_them_at_their_own_lines() {
        let mut chat = Chat::bare();
        say(&mut chat, AgentId::ROOT, "one\ntwo");
        chat.push_message(AgentId::ROOT, Message::assistant("three\nfour"));
        chat.start_select(AgentId::ROOT);
        chat.select_apply(AgentId::ROOT, SelectKey::First);
        chat.select_apply(AgentId::ROOT, SelectKey::Extend(keys::PAGE));
        let copied = chat
            .select_apply(AgentId::ROOT, SelectKey::Copy)
            .expect("Enter copies");
        assert_eq!(copied.text, "one\ntwo\nthree\nfour");
        assert_eq!(copied.line, "copied 4 lines from 2 messages — 18 bytes");
    }

    /// A count a human reads rather than counts: the bar says `1,284`, not
    /// `1284`.
    #[test]
    fn the_copied_line_marks_the_thousands_of_a_big_number() {
        let text = "x".repeat(1234);
        let mut chat = Chat::bare();
        chat.push_message(AgentId::ROOT, Message::user(&text));
        chat.start_select(AgentId::ROOT);
        let copied = chat
            .select_apply(AgentId::ROOT, SelectKey::Copy)
            .expect("Enter copies");
        assert_eq!(
            copied.line,
            format!(
                "copied 1 line from your message — {text_len} bytes",
                text_len = "1,234"
            )
        );
    }

    /// The oldest and newest lines are ends of the transcript, not walls: a key
    /// held down past either one stays where it is, and the copy still works.
    #[test]
    fn moving_the_cursor_past_either_end_does_not_panic() {
        let mut chat = Chat::bare();
        say(&mut chat, AgentId::ROOT, "the only line");
        chat.start_select(AgentId::ROOT);
        for step in [1, 100, -100, -1, 0] {
            chat.select_apply(AgentId::ROOT, SelectKey::Move(step));
            chat.select_apply(AgentId::ROOT, SelectKey::Extend(step));
        }
        let copied = chat
            .select_apply(AgentId::ROOT, SelectKey::Copy)
            .expect("Enter copies");
        assert_eq!(copied.text, "the only line");

        // And a pane with nothing said yet is not a mode with nowhere to be.
        let mut empty = Chat::bare();
        assert!(empty.start_select(AgentId::ROOT).is_some(), "it says so");
        assert!(!empty.selecting(), "and does not enter");
    }

    /// `Esc` leaves the mode without copying and without touching the box: the
    /// keys are the mode's, so the pane's own clear is not one of them.
    #[test]
    fn esc_leaves_the_mode_without_copying_and_the_box_alone() {
        let mut chat = Chat::bare();
        chat.push_message(AgentId::ROOT, Message::assistant("something"));
        chat.insert("a draft");
        chat.start_select(AgentId::ROOT);
        assert!(
            chat.select_apply(AgentId::ROOT, SelectKey::Cancel)
                .is_none(),
            "Esc copies nothing"
        );
        assert!(!chat.selecting());
        assert_eq!(chat.input().text(), "a draft");
    }

    /// The cursor and the selection are painted on the transcript's own lines,
    /// whatever the window is showing: a line the pane wraps is one line of the
    /// cursor.
    #[test]
    fn the_cursor_and_the_selection_are_painted_on_their_own_lines() {
        let mut chat = Chat::bare();
        say(&mut chat, AgentId::ROOT, "one\ntwo");
        chat.push_message(AgentId::ROOT, Message::assistant("three\nfour"));
        chat.start_select(AgentId::ROOT);
        let pane = pane(AgentId::ROOT);
        let painted = chat.painted(&pane, 20, 6);
        let select = painted.select.as_ref().expect("the mode paints");
        assert!(
            select.selected.is_empty(),
            "a bare cursor is not a selection yet"
        );
        let rows = shown(&painted.lines);
        assert!(
            select.cursor.iter().any(|at| rows[*at].contains("four")),
            "the cursor stands on the newest line: {:?} {rows:?}",
            select.cursor
        );
        chat.select_apply(AgentId::ROOT, SelectKey::First);
        let painted = chat.painted(&pane, 20, 6);
        let select = painted.select.as_ref().expect("the mode paints");
        let rows = shown(&painted.lines);
        assert!(
            select.cursor.iter().any(|at| rows[*at].contains("one")),
            "the cursor followed the jump to the oldest line: {:?} {rows:?}",
            select.cursor
        );

        chat.select_apply(AgentId::ROOT, SelectKey::Extend(keys::PAGE));
        let painted = chat.painted(&pane, 20, 6);
        let select = painted.select.as_ref().expect("the mode paints");
        let covered: Vec<String> = select
            .selected
            .iter()
            .map(|at| shown(&painted.lines[*at..=*at])[0].clone())
            .collect();
        for word in ["one", "two", "three", "four"] {
            assert!(
                covered.iter().any(|row| row.contains(word)),
                "{word} is selected: {covered:?}"
            );
        }
        let rows = shown(&painted.lines);
        assert!(
            select.cursor.iter().any(|at| rows[*at].contains("four")),
            "the extended cursor is the selection's new end: {:?} {rows:?}",
            select.cursor
        );
    }

    /// A pane smaller than the transcript shows the line the cursor is on, not
    /// the bottom: the mode's window follows the cursor, which is the whole
    /// point of a cursor.
    #[test]
    fn the_panes_window_follows_the_cursor_and_not_the_bottom() {
        let mut chat = Chat::bare();
        for n in 0..8 {
            chat.push_message(AgentId::ROOT, Message::assistant(format!("reply {n}")));
        }
        chat.start_select(AgentId::ROOT);
        let pane = pane(AgentId::ROOT);
        let painted = chat.painted(&pane, 40, 5);
        let cursor = painted.select.as_ref().expect("painted").cursor[0];
        assert!(
            shown(&painted.lines[cursor..=cursor])[0].contains("reply 7"),
            "the newest line to start with"
        );
        chat.select_apply(AgentId::ROOT, SelectKey::First);
        let painted = chat.painted(&pane, 40, 5);
        let cursor = painted.select.as_ref().expect("painted").cursor[0];
        assert!(
            shown(&painted.lines[cursor..=cursor])[0].contains("reply 0"),
            "and the oldest after Home"
        );
    }

    /// A line behind a folded result's fold still has a row to stand on — the
    /// `…` that hides it, which the frame clamps the cursor onto — and that row
    /// is the whole hidden middle's one stop: the copy takes every line it
    /// stands for, because the fold is the pane's, not the transcript's. The
    /// chat asks for the shown view: the compact log paints no row of a result
    /// at all.
    #[test]
    fn a_line_behind_a_tool_results_cap_stands_on_the_ellipsis() {
        let result = (0..12)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut chat = Chat::bare();
        chat.set_output(true);
        chat.push_message(AgentId::ROOT, Message::tool("call_1", &result));
        chat.start_select(AgentId::ROOT);
        // The pane's own measure first: that is where its fold falls — three
        // head rows, the `…` for the five hidden lines, four tail rows — and
        // the hidden lines are one stop only once it has painted one.
        let pane = pane(AgentId::ROOT);
        chat.painted(&pane, 40, 8);
        chat.select_apply(AgentId::ROOT, SelectKey::First);
        chat.select_apply(AgentId::ROOT, SelectKey::Move(3));
        let painted = chat.painted(&pane, 40, 8);
        let cursor = painted.select.as_ref().expect("painted").cursor.clone();
        assert_eq!(cursor.len(), 1, "the hidden middle has one row to stand on");
        assert!(
            shown(&painted.lines[cursor[0]..=cursor[0]])[0].contains('…'),
            "and it is the ellipsis"
        );
        let copied = chat
            .select_apply(AgentId::ROOT, SelectKey::Copy)
            .expect("Enter copies");
        assert_eq!(
            copied.text, "line 3\nline 4\nline 5\nline 6\nline 7",
            "the whole hidden middle, not the one line the press landed on"
        );
        assert_eq!(
            copied.line,
            "copied 5 lines from #0's tool result — 34 bytes"
        );

        // And the tail's own rows are stops of their own now: the row below the
        // `…` is the first line the pane paints there, and `Enter` on it copies
        // that line alone — the fold is still the pane's, but the rows it *did*
        // paint are lines like any other.
        chat.start_select(AgentId::ROOT);
        chat.painted(&pane, 40, 8);
        chat.select_apply(AgentId::ROOT, SelectKey::First);
        chat.select_apply(AgentId::ROOT, SelectKey::Move(4));
        let copied = chat
            .select_apply(AgentId::ROOT, SelectKey::Copy)
            .expect("Enter copies");
        assert_eq!(
            copied.text, "line 8",
            "the tail's first row is its own line"
        );
        assert_eq!(copied.line, "copied 1 line from #0's tool result — 6 bytes");
    }

    /// The `…` a folded block's cap paints is one stop, not one stop per line it
    /// hides: from the result's last painted line, one `↓` reaches the elided
    /// stop (the cursor's own row is the `…`), the next `↓` is the following
    /// message's first line, and `↑` walks back the same way. Before this, a
    /// 30-line result cost 22 `↓` presses on that same `…` row. The chat asks
    /// for the shown view: the launch compact log paints no result row.
    #[test]
    fn the_cursor_steps_over_an_elided_tail_in_one() {
        let result = (0..30)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut chat = Chat::bare();
        chat.set_output(true);
        chat.push_message(AgentId::ROOT, Message::tool("call_1", &result));
        chat.push_message(AgentId::ROOT, Message::assistant("after the result"));
        chat.start_select(AgentId::ROOT);
        let pane = pane(AgentId::ROOT);
        // The pane's measure, published by the paint that shows the cursor on
        // the newest line.
        let row = |chat: &Chat| {
            let painted = chat.painted(&pane, 40, 12);
            let select = painted.select.as_ref().expect("the mode paints");
            shown(&painted.lines)[select.cursor[0]].clone()
        };
        assert!(row(&chat).contains("after the result"), "the newest line");

        // Back over the tail the pane paints: every row the fold painted has a
        // stop of its own, newest first — line 29, 28, 27, 26...
        for at in (26..=29).rev() {
            chat.select_apply(AgentId::ROOT, SelectKey::Move(-1));
            assert!(
                row(&chat).contains(&format!("line {at}")),
                "the tail's own rows are stops: line {at} is {:?}",
                row(&chat)
            );
        }
        // ... and then the `…` in one, standing for the 23 lines between the
        // head and the tail — the one step the hidden middle costs, however
        // many lines it holds.
        chat.select_apply(AgentId::ROOT, SelectKey::Move(-1));
        assert!(
            row(&chat).contains("… 23 lines …"),
            "one step back is the elided stop: {:?}",
            row(&chat)
        );
        chat.select_apply(AgentId::ROOT, SelectKey::Move(-1));
        assert!(
            row(&chat).contains("line 2"),
            "and the next is line 2, the last line the head painted: {:?}",
            row(&chat)
        );

        // Forward the same way: one `↓` is the elided stop, the next is the
        // tail's own first row, and from there the rest of the tail.
        chat.select_apply(AgentId::ROOT, SelectKey::Move(1));
        assert!(row(&chat).contains('…'), "down is the elided stop again");
        chat.select_apply(AgentId::ROOT, SelectKey::Move(1));
        assert!(
            row(&chat).contains("line 26"),
            "and down again is the tail's first row: {:?}",
            row(&chat)
        );
        for at in 27..=29 {
            chat.select_apply(AgentId::ROOT, SelectKey::Move(1));
            assert!(row(&chat).contains(&format!("line {at}")), "line {at}");
        }
        chat.select_apply(AgentId::ROOT, SelectKey::Move(1));
        assert!(
            row(&chat).contains("after the result"),
            "and past the tail is the next message: {:?}",
            row(&chat)
        );
    }

    /// `Shift-↓` onto the elided stop selects the whole span it stands for:
    /// `Enter` hands the writer every source line behind the `…`, in order and
    /// byte for byte — the message's own text, not the pane's screen — and the
    /// line mush says counts them. Before this, the same gesture copied the one
    /// line the first `…` press landed on. The chat asks for the shown view:
    /// the launch compact log paints no result row, and so no `…` either.
    #[test]
    fn shift_over_the_ellipsis_copies_the_whole_tail() {
        let result = (0..30)
            .map(|n| format!("line {n}: a\tb"))
            .collect::<Vec<_>>()
            .join("\n");
        let message = Message::tool("call_1", &result);
        let mut chat = Chat::bare();
        chat.set_output(true);
        chat.push_message(AgentId::ROOT, message.clone());
        chat.push_message(AgentId::ROOT, Message::assistant("after the result"));
        chat.start_select(AgentId::ROOT);
        // The pane's measure, then the cursor onto the head's own last line:
        // the stop below it is the elided one, and `Shift-↓` selects from the
        // row the human started on through the whole hidden middle.
        let pane = pane(AgentId::ROOT);
        chat.painted(&pane, 40, 12);
        chat.select_apply(AgentId::ROOT, SelectKey::First); // line 0
        chat.select_apply(AgentId::ROOT, SelectKey::Move(2)); // line 2, the head's last
        chat.select_apply(AgentId::ROOT, SelectKey::Extend(1)); // onto the `…`
        let copied = chat
            .select_apply(AgentId::ROOT, SelectKey::Copy)
            .expect("Enter copies");
        let lines: Vec<&str> = message.text().split('\n').collect();
        let hidden = lines[2..=25].join("\n");
        assert_eq!(
            copied.text, hidden,
            "line 2 through the hidden middle, source for source"
        );
        assert!(
            copied.text.ends_with(&lines[3..=25].join("\n")),
            "every hidden line is in it, in order"
        );
        assert_eq!(
            copied.line,
            format!(
                "copied {} lines from #0's tool result — {} bytes",
                24,
                hidden.len()
            )
        );
    }

    /// Ctrl-N leaves the mode behind: a cursor over a transcript that is gone is
    /// not a cursor.
    #[test]
    fn a_new_chat_leaves_the_select_mode_behind() {
        let mut chat = Chat::bare();
        chat.push_message(AgentId::ROOT, Message::assistant("hi"));
        chat.start_select(AgentId::ROOT);
        chat.clear();
        assert!(!chat.selecting());
    }

    /// A fold is the other road that takes the transcript the mode stands on:
    /// `replace_transcript` drops a mode over the conversation it replaces,
    /// exactly as `clear` drops it for a new chat — a cursor into a transcript
    /// that no longer exists is not a cursor.
    #[test]
    fn a_fold_leaves_the_select_mode_behind() {
        let mut chat = Chat::bare();
        chat.push_message(AgentId::ROOT, Message::assistant("first\nsecond"));
        chat.start_select(AgentId::ROOT);
        chat.replace_transcript(AgentId::ROOT, vec![Message::user("a summary")]);
        assert!(!chat.selecting());

        // Another pane's mode is not that fold's to drop: the child's
        // transcript moved, the root's rows did not.
        chat.push_message(AgentId::ROOT, Message::assistant("third"));
        chat.start_select(AgentId::ROOT);
        chat.replace_transcript(AgentId(1), vec![Message::user("the child's line")]);
        assert!(chat.selecting(), "the mode is over the root, not the child");
    }

    /// A fold is a new transcript, and a held window belonged to the old one:
    /// the pane is back at the bottom when the fold lands, and — the half that
    /// used to fail — growth back past the old length does not resurrect the
    /// hold. A position in a conversation that no longer exists is not a
    /// position (finding D15).
    #[test]
    fn a_fold_puts_every_pane_back_at_the_bottom() {
        let mut chat = Chat::bare();
        for i in 0..10 {
            chat.push_message(AgentId::ROOT, Message::assistant(format!("line {i}")));
        }
        // A second conversation, scrolled too: a fold of one is not the other's
        // to move.
        for i in 0..6 {
            chat.push_message(AgentId(1), Message::assistant(format!("child {i}")));
        }
        chat.scroll_by(AgentId::ROOT, 3);
        chat.scroll_by(AgentId(1), 2);
        let root = pane(AgentId::ROOT);
        let child = pane(AgentId(1));
        assert!(
            chat.painted(&root, 40, 6)
                .title
                .contains("scrolled ↑3 rows"),
            "the root is holding a window"
        );

        // The fold: `[user(summary)]` replaces the root's ten lines.
        chat.replace_transcript(AgentId::ROOT, vec![Message::user("a summary")]);
        assert_eq!(
            chat.painted(&root, 40, 6).title,
            " mush ",
            "the pane is at the bottom again"
        );

        // Growth back past the old `up_to` — the resurrection the finding read
        // as `scrolled ↑3 rows · PgDn` after a fold.
        for i in 0..11 {
            chat.push_message(AgentId::ROOT, Message::assistant(format!("new {i}")));
        }
        assert_eq!(
            chat.painted(&root, 40, 6).title,
            " mush ",
            "the hold does not come back with the lines"
        );
        assert!(
            chat.painted(&child, 40, 6)
                .title
                .contains("scrolled ↑2 rows"),
            "and the child's reading is not the root's fold's to drop"
        );
    }

    /// The per-call choices are the human's state, not a cache: the road that
    /// moves a transcript's indices moves them with the lines, and the roads
    /// that replace or lose a transcript drop them. A choice left at the old
    /// index would open a call nobody clicked — the note that jumped over the
    /// message, or a line of the replacement that happens to sit there.
    #[test]
    fn an_open_call_travels_with_the_lines_and_dies_with_the_transcript() {
        let mut chat = Chat::bare();
        chat.push_message(AgentId::ROOT, Message::user("the task"));
        chat.push_message(
            AgentId::ROOT,
            Message {
                tool_calls: Some(vec![tool_call("c1", "read_file", r#"{"path":"a.rs"}"#)]),
                ..Message::assistant("")
            },
        );
        chat.push_message(AgentId::ROOT, Message::tool("c1", "alpha"));
        chat.toggle_call(AgentId::ROOT, 1, 0);
        assert_eq!(
            chat.call_fold(AgentId::ROOT, 1, 0),
            chat.fold,
            "the click opened the call"
        );

        // A dropped-turns note lands at the front (finding A18) and the turn it
        // jumped over is one line down: the choice moves with it, or it would
        // name the note.
        chat.push_message(AgentId::ROOT, Message::note(transcript::DROPPED_TURNS_NOTE));
        assert_eq!(
            chat.transcript(AgentId::ROOT)[2].tool_calls().len(),
            1,
            "the call's message moved down one line"
        );
        assert_eq!(
            chat.call_fold(AgentId::ROOT, 2, 0),
            chat.fold,
            "and the call is still open"
        );
        assert!(
            !chat.open_calls[&AgentId::ROOT].contains_key(&(1, 0)),
            "the old address names a line the call is no longer at"
        );

        // A replacement is a new copy of the conversation: its indices describe
        // the transcript that went, exactly as the voices' do.
        chat.replace_transcript(AgentId::ROOT, vec![Message::user("another task")]);
        assert!(
            !chat.open_calls.contains_key(&AgentId::ROOT),
            "a replacement takes the calls with it"
        );

        // A new chat folds every call back, and a reaped child's choices go
        // with the node and its transcript.
        let mut cleared = Chat::bare();
        cleared.push_message(
            AgentId::ROOT,
            Message {
                tool_calls: Some(vec![tool_call("c1", "read_file", r#"{"path":"a.rs"}"#)]),
                ..Message::assistant("")
            },
        );
        cleared.push_message(AgentId::ROOT, Message::tool("c1", "alpha"));
        cleared.toggle_call(AgentId::ROOT, 0, 0);
        assert!(cleared.open_calls.contains_key(&AgentId::ROOT));
        cleared.clear();
        assert!(
            cleared.open_calls.is_empty(),
            "a new chat has no clicks in it"
        );

        let mut reaped = Chat::bare();
        reaped.push_message(
            AgentId(1),
            Message {
                tool_calls: Some(vec![tool_call("c1", "read_file", r#"{"path":"a.rs"}"#)]),
                ..Message::assistant("")
            },
        );
        reaped.push_message(AgentId(1), Message::tool("c1", "alpha"));
        reaped.toggle_call(AgentId(1), 0, 0);
        assert!(reaped.open_calls.contains_key(&AgentId(1)));
        reaped.forget(AgentId(1));
        assert!(
            !reaped.open_calls.contains_key(&AgentId(1)),
            "a reaped agent's calls go with its transcript"
        );
    }

    /// The frame clamps the mode's cursor exactly as the key road does: a state
    /// left pointing past the transcript — a road that took rows away without
    /// dropping the mode — paints the cursor on a line that exists, and a
    /// transcript with no line left to stand on paints no cursor and no `Enter
    /// copies` clause. No frame may index a row that is not there (D1,
    /// `chat.rs:1768`).
    #[test]
    fn the_frame_clamps_a_cursor_left_past_the_transcript() {
        let mut chat = Chat::bare();
        say(&mut chat, AgentId::ROOT, "first\nsecond");
        assert!(chat.start_select(AgentId::ROOT).is_none());
        // The state the paint road must survive, reached without a key: the
        // cursor names a message and a line the transcript does not have.
        chat.select.as_mut().expect("the mode is on").cursor = (9, Stop::Line(4));

        let pane = pane(AgentId::ROOT);
        let painted = chat.painted(&pane, 40, 8);
        let select = painted
            .select
            .as_ref()
            .expect("the cursor lands on the newest line that still exists");
        assert!(!select.cursor.is_empty());
        assert!(
            select.cursor.iter().all(|at| *at < painted.lines.len()),
            "every painted cursor row is a row the pane has"
        );
        assert!(
            shown(&painted.lines)[select.cursor[0]].contains("second"),
            "and it is the newest line that still exists: {:?}",
            shown(&painted.lines)
        );

        // A transcript with nothing left to stand on: the mode paints as off —
        // no cursor, and no clause promising the copy key.
        chat.root.clear();
        let painted = chat.painted(&pane, 40, 8);
        assert!(painted.select.is_none(), "no cursor over nothing");
        assert!(
            !painted.title.contains("Enter copies"),
            "and no clause promising one: {}",
            painted.title
        );
    }

    /// A transcript belongs to one agent: what a child was told is in the
    /// child's pane, and the root's conversation is not shown to it.
    #[test]
    fn a_transcript_belongs_to_one_agent() {
        let mut chat = Chat::bare();
        say(&mut chat, AgentId::ROOT, "the human's question");
        chat.push_message(AgentId(1), Message::user("the child's brief"));

        assert_eq!(
            chat.transcript(AgentId::ROOT)[0].text(),
            "the human's question"
        );
        assert_eq!(chat.transcript(AgentId(1))[0].text(), "the child's brief");
        assert_eq!(
            chat.transcript(AgentId(2)).len(),
            0,
            "an agent that has said nothing reads as empty, not as someone else's text"
        );

        // The actor is sent the root's conversation with the system prompt in
        // front of it, and nothing else.
        let conversation = chat.conversation();
        assert_eq!(conversation[0].role, "system");
        assert_eq!(conversation.len(), 2);
        assert_eq!(conversation[1].text(), "the human's question");
    }

    /// A key that means "new line" edits the box; a plain `<Enter>` is not the
    /// chat's to consume, because sending is the agents' business.
    #[test]
    fn the_chat_takes_the_editing_keys_and_leaves_enter_alone() {
        let mut chat = Chat::bare();
        let shift = KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT);

        assert!(press(&mut chat, shift), "a modified Enter is an edit");
        assert_eq!(chat.input().text(), "\n");
        assert!(
            !press(&mut chat, key(KeyCode::Enter)),
            "a plain Enter must reach the agents"
        );
        assert!(
            !press(&mut chat, key(KeyCode::Tab)),
            "and so must the pane keys"
        );
    }

    /// Every row of a wrapped message fits the pane, and every word of it is
    /// still there. The voice used to be prepended *after* the text was wrapped
    /// at the pane's whole width, so every row was six (or seven) columns too
    /// wide and ratatui clipped the overflow from the right edge: `w12 w13` gone
    /// from the first row at 80 columns, `w26 w27` from the second, and one more
    /// pair off every row for the life of the message.
    #[test]
    fn a_wrapped_message_keeps_its_tail_at_every_width() {
        let words: Vec<String> = (0..60).map(|index| format!("w{index:02}")).collect();
        let text = words.join(" ");
        for width in [30usize, 40, 60, 80, 120] {
            for message in [Message::user(&text), Message::assistant(&text)] {
                let rows = message_rows(&message, Some(Voice::Human), width, true);
                let painted = shown(&rows);
                for row in &painted {
                    assert!(
                        UnicodeWidthStr::width(row.as_str()) <= width,
                        "a {width}-column pane painted {}: {row:?}",
                        UnicodeWidthStr::width(row.as_str())
                    );
                }
                let flat = painted.join(" ");
                for word in &words {
                    assert!(
                        flat.contains(word.as_str()),
                        "{word} was clipped at {width}: {painted:?}"
                    );
                }
            }
        }
    }

    /// A tool call's arguments are read once, not once per frame: the label a
    /// frame paints is the reading the call was recorded with, and a call whose
    /// argument JSON is unbounded — H45/H46 left `write_file`'s `content` at
    /// whatever the model sends — costs the pane the frame that first shows it
    /// and no other (finding A13).
    #[test]
    fn a_tool_calls_arguments_are_read_once_not_once_per_frame() {
        let mut chat = Chat::bare();
        let call = |arguments: &str| mush_core::ToolCall {
            id: "call_1".into(),
            kind: "function".into(),
            function: mush_core::FunctionCall {
                name: "write_file".into(),
                arguments: arguments.into(),
            },
        };
        let big = format!(r#"{{"path":"a.txt","content":"{}"}}"#, "x".repeat(1 << 20));
        chat.push_message(
            AgentId::ROOT,
            Message {
                role: "assistant".into(),
                tool_calls: Some(vec![call(&big)]),
                ..Default::default()
            },
        );
        let first = shown(&pane_rows(&chat, &pane(AgentId::ROOT), 120, 4)).join("\n");
        assert!(first.contains("a.txt"), "the label is the path: {first:?}");

        // The arguments behind the pane change — a state no transcript road
        // writes, and the only way to tell a re-read from a stored reading.
        // The new blob is the same size to the byte (the longer path is paid
        // for out of the padding), so the size marker cannot come into it.
        let other = format!(
            r#"{{"path":"somewhere/else.rs","content":"{}"}}"#,
            "y".repeat((1 << 20) - 12)
        );
        if let Some(calls) = chat
            .root
            .last_mut()
            .and_then(|message| message.tool_calls.as_mut())
        {
            calls[0].function.arguments = other;
        }
        let second = shown(&pane_rows(&chat, &pane(AgentId::ROOT), 120, 4)).join("\n");
        assert!(
            second.contains("a.txt") && !second.contains("somewhere"),
            "the frame paints the reading the call was recorded with: {second:?}"
        );
        // The size marker moves with the arguments and not with the reading:
        // it is a fact about the bytes as they are now, measured from the call
        // the painter holds ([`call_grid`]'s `argument_marker`) and not carried
        // in the digest, because the digest is what the arguments *asked*.
        assert!(
            second.contains("a.txt (1MB)"),
            "the marker weighs the arguments the call carries now: {second:?}"
        );

        // A replacement is a new transcript, and the readings keyed by the old
        // one's indices go with it: the same index in the new transcript must
        // not answer with the call that used to sit there.
        chat.replace_transcript(
            AgentId::ROOT,
            vec![Message {
                role: "assistant".into(),
                tool_calls: Some(vec![call(r#"{"path":"new.rs"}"#)]),
                ..Default::default()
            }],
        );
        let replaced = shown(&pane_rows(&chat, &pane(AgentId::ROOT), 120, 4)).join("\n");
        assert!(
            replaced.contains("new.rs") && !replaced.contains("a.txt"),
            "a replaced transcript is read on its own: {replaced:?}"
        );
    }

    /// A call's own rows are read once, not once per frame, and again when the
    /// message that holds the call changes (finding A13's second half). The
    /// derivation is counted at its one parse ([`call_grid::ask_reads`]): the
    /// first frame of a shown view takes the read — which for a 2 MB
    /// `write_file` is every line of its content walked before the fold throws
    /// all but a handful away — and every frame after it paints the rows the
    /// cache holds. A replaced transcript is a new call at the same index, and
    /// the pane must paint the new rows rather than the ones the old call left
    /// behind.
    ///
    /// The count cannot be satisfied by accident. It is bumped in the one parse
    /// the three block readers share ([`call_grid::ask_rows`]) and nowhere else,
    /// so a reading of 1 cannot come from a call whose block was never derived;
    /// it is thread-local, so the tests running beside this one cannot move it;
    /// and the unchanged half is read *after* three more frames, where a
    /// derivation that never cached would be 4 and one that never ran 0.
    #[test]
    fn a_tool_calls_own_rows_are_read_once_not_once_per_frame() {
        let mut chat = Chat::bare();
        // The unfolded view: the ask's own rows are painted there and nowhere
        // else (the compact log is one row per call).
        chat.set_output(true);
        let write = |content: &str| mush_core::ToolCall {
            id: "call_1".into(),
            kind: "function".into(),
            function: mush_core::FunctionCall {
                name: "write_file".into(),
                // The endpoint's own encoding: a content's newlines are escaped
                // in the argument JSON, as a recorded call's are.
                arguments: serde_json::json!({"path": "a.txt", "content": content}).to_string(),
            },
        };
        let word = |word: &str| -> String { (0..10).map(|at| format!("{word} {at}\n")).collect() };
        chat.push_message(
            AgentId::ROOT,
            Message {
                role: "assistant".into(),
                tool_calls: Some(vec![write(&word("alpha"))]),
                ..Default::default()
            },
        );
        call_grid::forget_ask_reads();
        let frame = |chat: &Chat| shown(&pane_rows(chat, &pane(AgentId::ROOT), 120, 14)).join("\n");
        let first = frame(&chat);
        assert!(
            first.contains("write 10L · content, not output"),
            "the ask's own block is painted: {first:?}"
        );
        assert!(
            first.contains("alpha 9"),
            "the fold's tail is where the answer is: {first:?}"
        );
        // Frames that change nothing paint the rows the cache holds.
        for _ in 0..3 {
            assert_eq!(
                frame(&chat),
                first,
                "an unchanged message paints the same rows"
            );
        }
        assert_eq!(
            call_grid::ask_reads(),
            1,
            "one derivation for the message's many frames"
        );
        // A replacement transcript is a new call at the same index: the cached
        // rows go with the old transcript, and the frame paints the new
        // content.
        chat.replace_transcript(
            AgentId::ROOT,
            vec![Message {
                role: "assistant".into(),
                tool_calls: Some(vec![write(&word("beta"))]),
                ..Default::default()
            }],
        );
        let replaced = frame(&chat);
        assert!(
            replaced.contains("beta 9") && !replaced.contains("alpha"),
            "a replaced message is read on its own: {replaced:?}"
        );
        assert_eq!(call_grid::ask_reads(), 2, "a changed message is read again");
    }

    /// A truncated label says it was truncated. The arguments are budgeted the
    /// columns the call's mark and name leave, so the `…` lands *inside* the
    /// pane;
    /// the flat 60 it used to be ignored the head, so on a narrow pane a path
    /// was cut mid-word and the mark that says something was dropped fell past
    /// the border.
    #[test]
    fn a_tool_call_label_truncates_inside_the_pane() {
        let path = "crates/mush/src/app/chat.rs/deeply/nested/module/some/more/directories/and/more/file.rs";
        for width in [24usize, 40, 60, 80, 120] {
            let mut chat = Chat::bare();
            let call = mush_core::ToolCall {
                id: "call_1".into(),
                kind: "function".into(),
                function: mush_core::FunctionCall {
                    name: "read_file".into(),
                    arguments: format!(r#"{{"path":"{path}"}}"#),
                },
            };
            chat.push_message(
                AgentId::ROOT,
                Message {
                    role: "assistant".into(),
                    tool_calls: Some(vec![call]),
                    ..Default::default()
                },
            );

            let rows = shown(&pane_rows(&chat, &pane(AgentId::ROOT), width, 4));
            let label = rows
                .iter()
                .find(|row| row.contains("crates/"))
                .unwrap_or_else(|| panic!("no label at {width}: {rows:?}"));
            assert!(
                UnicodeWidthStr::width(label.as_str()) <= width,
                "a {width}-column pane painted {}: {label:?}",
                UnicodeWidthStr::width(label.as_str())
            );
            assert!(label.starts_with("▤ "), "the mark is the name: {label:?}");
            assert!(
                label.ends_with('…') || label.ends_with("file.rs"),
                "a cut path says so, and one the pane can hold is whole: {label:?} at {width}"
            );
        }

        // A path that fits is painted whole, with no mark to explain.
        let mut chat = Chat::bare();
        let call = mush_core::ToolCall {
            id: "call_1".into(),
            kind: "function".into(),
            function: mush_core::FunctionCall {
                name: "read_file".into(),
                arguments: r#"{"path":"src/a.rs"}"#.into(),
            },
        };
        chat.push_message(
            AgentId::ROOT,
            Message {
                role: "assistant".into(),
                tool_calls: Some(vec![call]),
                ..Default::default()
            },
        );
        let rows = shown(&pane_rows(&chat, &pane(AgentId::ROOT), 40, 4));
        assert!(rows.iter().any(|row| row == "▤ src/a.rs"), "{rows:?}");
    }

    /// The pane's row is made of the picture's own facts, and the size is one of
    /// them: a payload given up must not turn `▣ shots/screen.png (png · 2.1MB)`
    /// into a row about an empty picture. The size is read from the stored fact
    /// ([`Image::size`]), not measured off the buffer that held the bytes.
    #[test]
    fn a_pictures_row_says_the_same_size_after_its_payload_is_given_up() {
        let mut picture = Image::new(
            "shots/screen.png",
            "image/png",
            vec![0u8; 2 * 1024 * 1024],
            None,
        );
        let before = image_label(&picture, usize::MAX);
        assert_eq!(before, "shots/screen.png (png · 2.1MB)");

        picture.give_up_payload();

        assert!(picture.bytes.is_empty(), "the payload is gone");
        assert_eq!(
            image_label(&picture, usize::MAX),
            before,
            "the row says the same size before and after"
        );
    }

    /// The pane's record is bounded in bytes as it grows (finding R1): the
    /// oldest payloads are given up once the newest pictures fill the cap, and
    /// every row still reads its picture's real size. The numbers are one 2 MiB
    /// picture per message: the newest message's own plus the cap's four
    /// survive, and the sixth and oldest gives its payload up.
    #[test]
    fn the_pane_gives_up_old_payloads_and_still_names_their_size() {
        const PICTURE: usize = 2 * 1024 * 1024;
        let mut chat = Chat::bare();
        let oldest = Image::new("shots/oldest.png", "image/png", vec![0u8; PICTURE], None);
        let before = image_label(&oldest, usize::MAX);
        chat.push_message(
            AgentId::ROOT,
            Message::user_with_images("first", vec![oldest]),
        );
        for i in 0..5 {
            chat.push_message(
                AgentId::ROOT,
                Message::user_with_images(
                    format!("more {i}"),
                    vec![Image::new(
                        format!("shots/{i}.png"),
                        "image/png",
                        vec![0u8; PICTURE],
                        None,
                    )],
                ),
            );
        }

        let record = chat.transcript(AgentId::ROOT);
        assert!(
            record[0].images[0].bytes.is_empty(),
            "the oldest payload is given up"
        );
        assert_eq!(
            image_label(&record[0].images[0], usize::MAX),
            before,
            "and its row is the one it always was"
        );
        let retained: usize = record
            .iter()
            .flat_map(|message| &message.images)
            .map(|image| image.bytes.len())
            .sum();
        assert_eq!(
            retained,
            mush_core::message::IMAGE_BYTES_KEPT + PICTURE,
            "the newest message's own picture plus the cap's worth"
        );
    }

    /// The bounded view holds no picture payload (finding R17): the clone the
    /// meter weighs and the session stores keeps every fact of a picture —
    /// path, size, pixels — and none of its bytes, so a snapshot no longer
    /// copies on the UI thread what `Session::save` drops on the writer's. The
    /// pane's record itself keeps its payload; only the view leaves it behind.
    #[test]
    fn the_bounded_view_carries_no_picture_payloads() {
        const PICTURE: usize = 2 * 1024 * 1024;
        let mut chat = Chat::bare();
        let picture = Image::new(
            "shots/screen.png",
            "image/png",
            vec![0u8; PICTURE],
            Some((1_920, 1_080)),
        );
        chat.push_message(
            AgentId::ROOT,
            Message::user_with_images("look", vec![picture]),
        );

        let record = chat.transcript(AgentId::ROOT);
        assert_eq!(
            record[0].images[0].bytes.len(),
            PICTURE,
            "the record keeps its payload"
        );
        let record_weight: usize = record.iter().map(Message::weight).sum();

        let view = chat.bounded_transcript(AgentId::ROOT, usize::MAX);
        let picture = view
            .last()
            .and_then(|message| message.images.first())
            .expect("the view keeps the picture's facts");
        assert!(picture.bytes.is_empty(), "and no payload was copied");
        assert_eq!(picture.size(), PICTURE, "the size came with the facts");
        assert_eq!(picture.pixels, Some((1_920, 1_080)), "so did the pixels");
        assert_eq!(
            view.iter().map(Message::weight).sum::<usize>(),
            chat.system().weight() + record_weight,
            "and the view weighs what the record weighs: no price changed"
        );
    }

    /// A message's pictures are named in the pane whatever said it. A `read_file`
    /// that answers with a png carries it inside the tool *result*, and that
    /// result painted its text and nothing about the picture — so a turn where
    /// the model looked at a screenshot read exactly like one where it did not.
    /// The row is the one the human's own attachment already got: a picture is a
    /// picture whichever side of the turn read it.
    #[test]
    fn a_tool_result_carrying_a_picture_paints_its_row() {
        let mut chat = Chat::bare();
        let read = image("shots/a.png");
        chat.push_message(
            AgentId::ROOT,
            Message::tool_with_images("call_1", "read shots/a.png", vec![read.clone()]),
        );
        let rows = shown(&pane_rows(&chat, &pane(AgentId::ROOT), 60, 8));
        assert!(
            rows.iter()
                .any(|row| *row == format!("  ▣ {}", image_label(&read, 56))),
            "the model's own reading is named: {rows:?}"
        );

        // And the human's picture is still the row it was: one reading, not one
        // per role.
        let sent = image("shots/sent.png");
        chat.push_message(
            AgentId::ROOT,
            Message::user_with_images("look", vec![sent.clone()]),
        );
        let rows = shown(&pane_rows(&chat, &pane(AgentId::ROOT), 60, 10));
        assert!(
            rows.iter()
                .any(|row| *row == format!("  ▣ {}", image_label(&sent, 56))),
            "the human's message is unchanged: {rows:?}"
        );
        assert!(
            rows.iter()
                .any(|row| *row == format!("  ▣ {}", image_label(&read, 56))),
            "and both pictures are in one pane: {rows:?}"
        );
    }

    /// A pane narrower than the voice: the label is what the row cannot afford.
    /// Painting `you › ` into a five-column pane is a row that says who spoke
    /// and nothing else, and a message the human cannot read.
    #[test]
    fn a_pane_narrower_than_the_voice_still_shows_the_words() {
        let rows = message_rows(&Message::user("aaaa bbbb"), Some(Voice::Human), 5, true);
        assert_eq!(
            shown(&rows),
            vec!["aaaa".to_string(), "bbbb".to_string(), String::new()]
        );
    }

    /// The model's own reasoning is painted above the turn it decided, dim, with
    /// the mark on the first row only: the endpoint's `reasoning_content` was
    /// already captured, stored and replayed, and no pane ever showed it. The
    /// block is the human's `Ctrl-T` view — a fresh chat opens without it — so
    /// the test asks for it, and
    /// `a_fresh_chat_opens_compact_with_the_reasoning_hidden` pins what a chat
    /// paints when nobody asks.
    #[test]
    fn the_reasoning_is_painted_above_the_turn_it_decided() {
        let mut chat = Chat::bare();
        chat.set_reasoning(true);
        say(&mut chat, AgentId::ROOT, "make it faster");
        chat.push_message(
            AgentId::ROOT,
            thinking("done", "one two three four five six"),
        );

        let rows = pane_rows(&chat, &pane(AgentId::ROOT), 24, 5);
        let painted = shown(&rows);
        assert_eq!(
            painted,
            vec![
                "you › make it faster",
                "",
                "  ⋯ one two three four",
                "    five six",
                "mush › done",
            ]
        );
        // Above the reply it decided, and every row of the block is dim — the
        // continuation row carries the indent and no second mark.
        let mark = rows
            .iter()
            .position(|row| row.to_string().contains('⋯'))
            .unwrap();
        let reply = rows
            .iter()
            .position(|row| row.to_string().contains("mush ›"))
            .unwrap();
        assert!(mark < reply, "the reasoning comes first: {painted:?}");
        for row in &rows[mark..reply] {
            assert!(
                row.spans
                    .iter()
                    .all(|span| span.style.fg == Some(Color::DarkGray)),
                "the block is dim: {row:?}"
            );
        }
        assert_eq!(rows[mark].to_string().matches('⋯').count(), 1, "one mark");
    }

    /// A fresh chat opens in the compact view: the model's reasoning hidden
    /// (`Ctrl-T`'s block) and the output folded to the compact log's numbers
    /// (`Ctrl-O`'s) — the first frame mush paints is the dense one, and the rows
    /// are asked for rather than pushed away. Both keys still flip both ways,
    /// and each leaves the other's view alone: they are two views of one
    /// transcript, and neither touches the conversation.
    #[test]
    fn a_fresh_chat_opens_compact_with_the_reasoning_hidden() {
        let mut chat = Chat::bare();
        assert!(!chat.shows_reasoning(), "a fresh chat hides the reasoning");
        assert!(
            !chat.shows_output(),
            "and paints the compact log, not the conversation's own numbers"
        );

        let call = mush_core::ToolCall {
            id: "call_1".into(),
            kind: "function".into(),
            function: mush_core::FunctionCall {
                name: "shell".into(),
                arguments: r#"{"command":"cargo test"}"#.into(),
            },
        };
        say(&mut chat, AgentId::ROOT, "run the tests");
        chat.push_message(
            AgentId::ROOT,
            Message {
                reasoning_content: Some("the log says enough".into()),
                tool_calls: Some(vec![call]),
                ..Message::assistant("")
            },
        );
        chat.push_message(
            AgentId::ROOT,
            Message::tool("call_1", "test result: ok\n[exit 0]"),
        );
        chat.push_message(
            AgentId::ROOT,
            Message::mush("#1 done: the parser is written"),
        );
        let pane = pane(AgentId::ROOT);
        let fresh = shown(&pane_rows(&chat, &pane, 60, 12));

        // The compact log: the call's own row carries the outcome, the result's
        // payload is not painted, the report keeps its one row, and the
        // reasoning — `Ctrl-T`'s block, not output — is no row at all.
        assert!(
            fresh.iter().any(|row| row.ends_with("1L 15B")),
            "the call's row carries its outcome: {fresh:?}"
        );
        assert!(
            !fresh.iter().any(|row| row.contains("test result: ok")),
            "the result's payload is folded away: {fresh:?}"
        );
        assert!(
            !fresh.iter().any(|row| row.contains("the log says enough")),
            "and the reasoning is hidden: {fresh:?}"
        );
        assert!(
            fresh.iter().any(|row| row.contains("· #1 done:")),
            "a report keeps its one row: {fresh:?}"
        );

        // `Ctrl-T`: the reasoning back, above the turn it decided, and the
        // output fold exactly where it was — one view's key is not the other's.
        chat.set_reasoning(true);
        let with_reasoning = shown(&pane_rows(&chat, &pane, 60, 12));
        assert!(
            with_reasoning
                .iter()
                .any(|row| row.contains("the log says enough")),
            "Ctrl-T shows the reasoning: {with_reasoning:?}"
        );
        assert!(
            !with_reasoning
                .iter()
                .any(|row| row.contains("test result: ok")),
            "and leaves the compact log folded: {with_reasoning:?}"
        );
        chat.set_reasoning(false);
        assert_eq!(
            shown(&pane_rows(&chat, &pane, 60, 12)),
            fresh,
            "and the same key returns the first frame exactly"
        );

        // `Ctrl-O`: the rows back — the result's payload under the call's own
        // row — and the same press returns the compact frame exactly.
        chat.set_output(true);
        let expanded = shown(&pane_rows(&chat, &pane, 60, 12));
        assert!(
            expanded.iter().any(|row| row.contains("test result: ok")),
            "Ctrl-O brings the rows back: {expanded:?}"
        );
        chat.set_output(false);
        assert_eq!(
            shown(&pane_rows(&chat, &pane, 60, 12)),
            fresh,
            "and the same key returns the compact frame exactly"
        );
    }

    /// `Ctrl-T` off is the whole block gone, and `Ctrl-N` keeps the choice: a
    /// view the human set is not a fact about the conversation, and a new chat
    /// they cannot read the way they just asked for is a preference the UI
    /// forgot. The kept choice is pinned *against the launch default*: the test
    /// shows the reasoning a fresh chat opens without, and `clear` keeps the
    /// shown view — a state a fresh chat does not open in.
    #[test]
    fn hiding_the_reasoning_paints_no_row_and_a_new_chat_keeps_the_choice() {
        let mut chat = Chat::bare();
        say(&mut chat, AgentId::ROOT, "make it faster");
        chat.push_message(AgentId::ROOT, thinking("done", "weighing the words"));
        chat.set_reasoning(true);
        assert!(
            shown(&pane_rows(&chat, &pane(AgentId::ROOT), 24, 5))
                .iter()
                .any(|row| row.contains("weighing the words")),
            "shown after the human asks"
        );
        chat.set_reasoning(false);

        assert!(!chat.shows_reasoning());
        assert_eq!(
            shown(&pane_rows(&chat, &pane(AgentId::ROOT), 24, 5)),
            vec!["you › make it faster", "", "mush › done"]
        );

        chat.set_reasoning(true);
        chat.clear();
        assert!(
            chat.shows_reasoning(),
            "the human's view outlives the chat it was set in"
        );
    }

    /// A reasoning that trims to nothing costs no row at all: DeepSeek really
    /// returns `""` for a reply that did no thinking, and `None` is every other
    /// model's line — a bare `⋯ ` row would spend a row of the pane on most
    /// turns of a long session and say nothing with it. Shown, so the emptiness
    /// is the block's own and not the launch view's.
    #[test]
    fn an_empty_reasoning_paints_no_row_at_all() {
        for reasoning in [None, Some(""), Some("   "), Some("\n\t ")] {
            let mut chat = Chat::bare();
            chat.set_reasoning(true);
            say(&mut chat, AgentId::ROOT, "make it faster");
            chat.push_message(
                AgentId::ROOT,
                Message {
                    reasoning_content: reasoning.map(str::to_string),
                    ..Message::assistant("done")
                },
            );
            assert_eq!(
                shown(&pane_rows(&chat, &pane(AgentId::ROOT), 24, 3)),
                vec!["you › make it faster", "", "mush › done"],
                "{reasoning:?} painted a row"
            );
        }
    }

    /// A tool-call turn is a turn too, and its reasoning is the only place the
    /// model said why it is calling: the block is painted above the call rows,
    /// and the turn's empty `content` paints no `mush › ` row above them. The
    /// reasoning is `Ctrl-T`'s view and the launch one is off, so the test asks
    /// for it.
    #[test]
    fn a_tool_call_turn_shows_its_reasoning_above_the_calls() {
        let mut chat = Chat::bare();
        chat.set_reasoning(true);
        chat.push_message(
            AgentId::ROOT,
            Message {
                role: "assistant".into(),
                reasoning_content: Some("read the file first".into()),
                tool_calls: Some(vec![mush_core::ToolCall {
                    id: "call_1".into(),
                    kind: "function".into(),
                    function: mush_core::FunctionCall {
                        name: "read_file".into(),
                        arguments: r#"{"path":"src/a.rs"}"#.into(),
                    },
                }]),
                ..Default::default()
            },
        );
        assert_eq!(
            shown(&pane_rows(&chat, &pane(AgentId::ROOT), 40, 2)),
            vec!["  ⋯ read the file first", "▤ src/a.rs"]
        );
    }

    /// A message taller than the pane must show its *end*, not its start: the
    /// pane is anchored at the bottom (scroll 0), so the newest rows are the
    /// ones a human is looking for — and with scroll 0 there is no other way to
    /// reach them.
    #[test]
    fn a_message_taller_than_the_pane_shows_its_end() {
        let mut chat = Chat::bare();
        say(&mut chat, AgentId::ROOT, "aaaa bbbb cccc dddd");
        let pane = pane(AgentId::ROOT);
        let one = pane_rows(&chat, &pane, 5, 1);
        assert_eq!(one.len(), 1);
        assert!(
            one[0].to_string().contains("dddd"),
            "the last row of the message, not its first: {:?}",
            one[0].to_string()
        );

        // A tall reply under a short one: the reply's own end, again.
        chat.push_message(AgentId::ROOT, Message::assistant("aaaa bbbb cccc dddd"));
        let two = pane_rows(&chat, &pane, 5, 2);
        let painted: Vec<String> = two.iter().map(|line| line.to_string()).collect();
        assert_eq!(painted.len(), 2);
        assert!(
            painted.last().unwrap().contains("dddd"),
            "the newest row is the message's end: {painted:?}"
        );
    }

    /// Scrolling up moves the window without changing its size, and the bottom
    /// stays reachable at 0.
    #[test]
    fn scrolling_moves_the_window_not_its_size() {
        let mut chat = Chat::bare();
        for index in 0..6 {
            say(&mut chat, AgentId::ROOT, &format!("line {index}"));
        }
        let pane = pane(AgentId::ROOT);
        let bottom = pane_rows(&chat, &pane, 40, 3);
        let text: Vec<String> = bottom.iter().map(|l| l.to_string()).collect();
        assert!(text.last().unwrap().contains("line 5"), "{text:?}");

        chat.scroll_by(AgentId::ROOT, 2);
        let scrolled = pane_rows(&chat, &pane, 40, 3);
        assert_eq!(scrolled.len(), 3, "the window is the pane's height");
        assert!(
            scrolled[0].to_string() != text[0],
            "scrolling showed older rows"
        );
    }

    /// A model can write an escape into its reply and a tool result can carry
    /// one out of a log file. Neither reaches the terminal that paints the pane:
    /// the reply that erased the border, the OSC that set the window title and
    /// the CSI that wiped the frame are all just text now — and text that lost
    /// its commands, not text that kept them. The result's payload is what this
    /// reads, so the chat asks for the shown view: the compact log hides it.
    #[test]
    fn a_pane_paints_no_escape_sequence_and_no_carriage_return() {
        let mut chat = Chat::bare();
        chat.set_output(true);
        say(&mut chat, AgentId::ROOT, "look at this");
        chat.push_message(
            AgentId::ROOT,
            Message::assistant("and then\rREPLACED \x1b]0;PWNED\x07"),
        );
        chat.push_message(
            AgentId::ROOT,
            Message::tool("call_1", "\x1b[2J\x1b[Hwiped\ttabbed\nsecond row"),
        );
        chat.note_for(AgentId::ROOT, "a note \x1b[31min red\x1b[0m");

        let rows = shown(&pane_rows(&chat, &pane(AgentId::ROOT), 60, 8)).join("\n");
        assert!(!rows.contains('\x1b'), "{rows:?}");
        assert!(!rows.contains('\r'), "{rows:?}");
        assert!(rows.contains("and then␍REPLACED"), "{rows:?}");
        assert!(rows.contains("wiped    tabbed"), "{rows:?}");
        assert!(rows.contains("second row"), "{rows:?}");
        assert!(rows.contains("· a note in red"), "{rows:?}");
    }

    /// The tool-call label is the model's own arguments, and it is painted as one
    /// span rather than wrapped, so it is defanged where it is read: both the
    /// transcript and the tree's row paint `summarize_args`.
    #[test]
    fn a_tool_call_label_carries_no_escape_from_its_arguments() {
        let mut chat = Chat::bare();
        let call = mush_core::ToolCall {
            id: "call_1".into(),
            kind: "function".into(),
            function: mush_core::FunctionCall {
                name: "read_file".into(),
                arguments: r#"{"path":"src/\u001b]0;PWNED\u0007main.rs"}"#.into(),
            },
        };
        chat.push_message(
            AgentId::ROOT,
            Message {
                role: "assistant".into(),
                tool_calls: Some(vec![call]),
                ..Default::default()
            },
        );

        let rows = shown(&pane_rows(&chat, &pane(AgentId::ROOT), 60, 4)).join("\n");
        assert!(!rows.contains('\x1b'), "{rows:?}");
        assert!(rows.contains("▤ src/"), "{rows:?}");

        // And a command whose argument carries an escape: the label keeps its
        // words and loses the sequence.
        let mut chat = Chat::bare();
        let call = mush_core::ToolCall {
            id: "call_2".into(),
            kind: "function".into(),
            function: mush_core::FunctionCall {
                name: "shell".into(),
                arguments: r#"{"command":"cat log\u001b[2J\u001b[H"}"#.into(),
            },
        };
        chat.push_message(
            AgentId::ROOT,
            Message {
                role: "assistant".into(),
                tool_calls: Some(vec![call]),
                ..Default::default()
            },
        );
        let rows = shown(&pane_rows(&chat, &pane(AgentId::ROOT), 60, 4)).join("\n");
        assert!(rows.contains("❯ cat log"), "{rows:?}");
    }

    /// A result that came back `error: …` is not a result. Painting it exactly
    /// like one left the word at the front as the only difference, so a call
    /// that was refused or failed — "this call was not run" — read as work that
    /// happened. Both results are compared as painted rows, so the chat asks
    /// for the shown view: the compact log paints the failure row and no row of
    /// the success at all.
    #[test]
    fn a_failed_tool_result_is_not_painted_as_a_success() {
        let mut chat = Chat::bare();
        chat.set_output(true);
        chat.push_message(
            AgentId::ROOT,
            Message::tool(
                "call_1",
                "error: this call was not run — the run was stopped as a loop",
            ),
        );
        chat.push_message(AgentId::ROOT, Message::tool("call_2", "wrote 3 lines"));

        let rows = pane_rows(&chat, &pane(AgentId::ROOT), 60, 8);
        let painted = shown(&rows);
        assert!(
            painted.iter().any(|row| row.starts_with("! error:")),
            "{painted:?}"
        );
        assert!(
            painted.iter().any(|row| row == "│ wrote 3 lines"),
            "{painted:?}"
        );

        let failed = rows
            .iter()
            .find(|line| line.to_string().contains("! error:"))
            .expect("the failed result");
        assert_eq!(
            failed.spans.first().map(|span| span.style.fg),
            Some(Some(Color::Red)),
            "the failure is the red one: {failed:?}"
        );
        let ok = rows
            .iter()
            .find(|line| line.to_string().contains("wrote 3 lines"))
            .expect("the result");
        assert_ne!(
            ok.spans.first().map(|span| span.style.fg),
            Some(Some(Color::Red))
        );
    }

    /// The human's item 3: a call and its result are **one block**. Every row
    /// under the header stands at the block's own `│ ` — the wrapped rows of a
    /// long line too, so output that runs on hangs visibly under the row it
    /// continues. In the unfolded view one blank now stands *inside* a call,
    /// between the call's header block (ask, subtitle, detail rows) and the
    /// result's `│ ` payload block: that is the boundary between the call and
    /// what it printed. Every payload row after it stands at the block's own
    /// `│ `, and the closing blank still comes after the last of them.
    ///
    /// A failure (`! error: …`) keeps its mark and gets no leading blank, and a
    /// batch of results gets one blank before the first payload; the compact log
    /// paints neither the payload nor any blank.
    #[test]
    fn a_result_is_bound_to_the_call_above_it() {
        let mut chat = Chat::bare();
        chat.set_output(true);
        chat.push_message(
            AgentId::ROOT,
            Message {
                tool_calls: Some(vec![tool_call(
                    "c1",
                    "shell",
                    r#"{"command":"cat notes.txt"}"#,
                )]),
                ..Message::assistant("")
            },
        );
        // One long line of output — two wrapped rows at this width — and the
        // end note that gives the command its outcome.
        let long = format!("seen {}\n[exit 0]", "x".repeat(90));
        chat.push_message(AgentId::ROOT, Message::tool("c1", long));
        chat.push_message(AgentId::ROOT, Message::mush("#1 done: wrote notes"));

        let rows = shown(&pane_rows(&chat, &pane(AgentId::ROOT), 60, 12));
        let header = rows
            .iter()
            .position(|row| row.contains('→'))
            .expect("the call's header");
        assert_eq!(
            rows[header + 1],
            "",
            "one blank stands between the call's header block and its payload: {rows:?}"
        );
        let payload: Vec<&String> = rows[header + 2..]
            .iter()
            .take_while(|row| row.starts_with("│ "))
            .collect();
        assert_eq!(
            payload.len(),
            4,
            "the payload's rows follow the blank: {rows:?}"
        );
        assert_eq!(
            payload[0].as_str(),
            "│ seen",
            "the payload's first row holds the block's pipe: {rows:?}"
        );
        let wrapped = payload[1..3].to_vec();
        assert!(
            wrapped.iter().all(|row| row.starts_with("│ xxx")),
            "the long line's own rows, each at the block's pipe: {rows:?}"
        );
        assert_eq!(
            wrapped
                .iter()
                .map(|row| row.chars().count() - 2)
                .sum::<usize>(),
            90,
            "the wrapped rows are the line's own columns: {rows:?}"
        );
        assert_eq!(
            payload[3].as_str(),
            "│ [exit 0]",
            "the command's end note is the block's own last row: {rows:?}"
        );
        assert_eq!(
            rows[header + 2 + payload.len()],
            "",
            "the block closes with one blank, after its last payload row: {rows:?}"
        );
        assert!(
            rows[header + 3 + payload.len()].starts_with('·'),
            "and the next message follows that blank: {rows:?}"
        );
    }

    /// The expanded view's order for a call that carries everything: the
    /// header, the description's em-dash subtitle, the result's detail rows,
    /// then one blank, then the `│ ` payload.
    #[test]
    fn an_expanded_call_shows_its_subtitle_then_a_blank_before_its_payload() {
        let mut chat = Chat::bare();
        chat.set_output(true);
        chat.push_message(
            AgentId::ROOT,
            Message {
                tool_calls: Some(vec![tool_call(
                    "c1",
                    "shell",
                    r#"{"command":"cat notes.txt","description":"read the notes"}"#,
                )]),
                ..Message::assistant("")
            },
        );
        chat.push_message(
            AgentId::ROOT,
            Message::tool("c1", "ok\n--- stderr ---\nwarn one\n[exit 0]"),
        );
        let rows = shown(&pane_rows(&chat, &pane(AgentId::ROOT), 70, 20));
        let header = rows
            .iter()
            .position(|row| row.contains("❯ cat notes.txt"))
            .expect("the call's header");
        assert_eq!(rows[header + 1], "  — read the notes");
        assert_eq!(rows[header + 2], "│ stderr 1L");
        assert_eq!(
            rows[header + 3],
            "",
            "one blank stands before the payload: {rows:?}"
        );
        assert_eq!(rows[header + 4], "│ ok");
        assert!(rows[header + 5].starts_with("│ "), "{rows:?}");
    }

    /// The compact log never shows the description, a blank, or a payload:
    /// the call remains its one row.
    #[test]
    fn the_compact_log_paints_no_description_and_no_blank() {
        let mut chat = Chat::bare();
        chat.push_message(
            AgentId::ROOT,
            Message {
                tool_calls: Some(vec![tool_call(
                    "c1",
                    "shell",
                    r#"{"command":"cat notes.txt","description":"read the notes"}"#,
                )]),
                ..Message::assistant("")
            },
        );
        chat.push_message(AgentId::ROOT, Message::tool("c1", "ok\n[exit 0]"));
        let rows = shown(&pane_rows(&chat, &pane(AgentId::ROOT), 70, 10));
        assert_eq!(rows.len(), 1, "one row per call: {rows:?}");
        assert!(rows[0].starts_with("❯ cat notes.txt"), "{rows:?}");
        assert!(!rows[0].contains("read the notes"), "{rows:?}");
        assert!(!rows.iter().any(|row| row.is_empty()), "{rows:?}");
    }

    /// A failure keeps its red `! ` mark and gets no leading blank before its
    /// own row.
    #[test]
    fn a_failure_keeps_its_mark_and_gets_no_leading_blank() {
        let mut chat = Chat::bare();
        chat.set_output(true);
        chat.push_message(
            AgentId::ROOT,
            Message {
                tool_calls: Some(vec![tool_call("c1", "shell", r#"{"command":"false"}"#)]),
                ..Message::assistant("")
            },
        );
        chat.push_message(AgentId::ROOT, Message::tool("c1", "error: refused"));
        let rows = shown(&pane_rows(&chat, &pane(AgentId::ROOT), 70, 10));
        let header = rows
            .iter()
            .position(|row| row.contains("❯ false"))
            .expect("the call's header");
        assert_eq!(
            rows[header + 1],
            "! error: refused",
            "a failure keeps its mark and no leading blank: {rows:?}"
        );
    }

    /// A spawn's own report paints no payload row and brings no blank with it.
    #[test]
    fn a_spawn_report_brings_no_blank_and_no_payload() {
        let mut chat = Chat::bare();
        chat.set_output(true);
        chat.push_message(
            AgentId::ROOT,
            Message {
                tool_calls: Some(vec![tool_call(
                    "c1",
                    "spawn_agent",
                    r#"{"brief":"fix it"}"#,
                )]),
                ..Message::assistant("")
            },
        );
        chat.push_message(
            AgentId::ROOT,
            Message::tool(
                "c1",
                "spawned agent #185 on mush/185 at 1a2b3c4 · runs until it stops calling tools \
                 · wait returns its summary",
            ),
        );
        let rows = shown(&pane_rows(&chat, &pane(AgentId::ROOT), 70, 12));
        let header = rows
            .iter()
            .position(|row| row.contains("↳ fix it"))
            .expect("the call's header");
        assert!(rows[header + 1].starts_with("│ mush/185"), "{rows:?}");
        assert!(
            !rows.iter().any(|row| row.is_empty()),
            "a spawn report brings no blank: {rows:?}"
        );
        assert!(
            !rows.iter().any(|row| row.contains("spawned agent")),
            "the report is not painted under the call: {rows:?}"
        );
    }

    /// A batch of two calls in one turn: all headers, then one blank, then the
    /// payloads with no blank between them.
    #[test]
    fn a_batch_of_results_gets_one_blank_before_its_first_payload() {
        let mut chat = Chat::bare();
        chat.set_output(true);
        chat.push_message(
            AgentId::ROOT,
            Message {
                tool_calls: Some(vec![
                    tool_call("c1", "shell", r#"{"command":"echo one"}"#),
                    tool_call("c2", "shell", r#"{"command":"echo two"}"#),
                ]),
                ..Message::assistant("")
            },
        );
        chat.push_message(AgentId::ROOT, Message::tool("c1", "one\n[exit 0]"));
        chat.push_message(AgentId::ROOT, Message::tool("c2", "two\n[exit 0]"));
        let rows = shown(&pane_rows(&chat, &pane(AgentId::ROOT), 70, 20));
        let last_header = rows
            .iter()
            .rposition(|row| row.starts_with("❯ "))
            .expect("the calls' headers");
        assert_eq!(
            rows[last_header + 1],
            "",
            "one blank before the batch's payloads: {rows:?}"
        );
        assert_eq!(rows[last_header + 2], "│ one");
        assert_eq!(rows[last_header + 3], "│ [exit 0]");
        assert_eq!(rows[last_header + 4], "│ two");
        assert_eq!(rows[last_header + 5], "│ [exit 0]");
        assert_eq!(
            rows.iter().filter(|row| row.is_empty()).count(),
            1,
            "one blank for the batch: {rows:?}"
        );
    }

    /// A transcript that starts with a result has no previous message, so no
    /// leading blank stands before its payload.
    #[test]
    fn a_transcript_starting_with_a_result_gets_no_leading_blank() {
        let mut chat = Chat::bare();
        chat.set_output(true);
        chat.push_message(AgentId::ROOT, Message::tool("c1", "line one"));
        let rows = shown(&pane_rows(&chat, &pane(AgentId::ROOT), 70, 10));
        assert_eq!(rows[0], "│ line one", "{rows:?}");
        assert!(!rows.iter().any(|row| row.is_empty()), "{rows:?}");
    }

    /// One loop guard writes two lines — the notice it emits as it stops the
    /// run, and the failure the run then ends with — and the pane painted both,
    /// one of them with a red `!`, though nothing the model did failed. One
    /// event is one line, and it is marked as the stop R4 says it is.
    #[test]
    fn a_guard_stop_is_one_line_marked_as_a_stop() {
        let notice = "the run repeated the same tool call 5 times without changing \
                      anything — stopping it as a loop";
        let stop = "the run was stopped as a loop: the same tool call repeated 5 times \
                    with nothing changed in between";
        let mut chat = Chat::bare();
        // The order the two arrive in: the notice as the guard fires, the
        // failure when the run ends a moment later.
        chat.note_for(AgentId::ROOT, notice);
        chat.note_error_for(AgentId::ROOT, stop);

        let texts: Vec<&str> = chat
            .notices_for(AgentId::ROOT)
            .map(|notice| notice.text.as_str())
            .collect();
        assert_eq!(texts, vec![stop], "one event, one line");
        let notice = chat.notices_for(AgentId::ROOT).next().unwrap();
        assert_eq!(notice.kind, NoticeKind::Stopped);
        assert_eq!(
            notice.rank(),
            Rank::Alert,
            "a run that stopped is the thing the human has to read"
        );

        let rows = pane_rows(&chat, &pane(AgentId::ROOT), 70, 7);
        let painted = shown(&rows).join("\n");
        assert!(
            painted.contains("⊘ the run was stopped as a loop"),
            "{painted}"
        );
        let row = rows
            .iter()
            .find(|line| line.to_string().contains("⊘"))
            .expect("the stop line");
        assert_eq!(
            row.spans.first().map(|span| span.style.fg),
            Some(Some(Color::Yellow)),
            "a stop is not a failure and is not painted like one: {row:?}"
        );

        // A real failure is still the red `!` it was, and it takes the agent's
        // older outcome with it: an agent has one *last run*, so it has one line
        // about how that run ended.
        chat.note_error_for(AgentId::ROOT, "no route to host");
        let texts: Vec<&str> = chat
            .notices_for(AgentId::ROOT)
            .map(|notice| notice.text.as_str())
            .collect();
        assert_eq!(texts, vec!["no route to host"]);
    }

    /// The other half of the guard's one line: a stop is news on the run — the
    /// pane paints it until a newer run replaces it — but it is not the line a
    /// restart owes. The session stores the *status* (`Stopped`), and a
    /// restored process paints it as the row's `Phase::Stopped` rather than as
    /// a failure's red `!`. The module doc claimed both halves of News were
    /// written to the session — "a restart still says what broke" — and that
    /// false sentence is what finding D17 was (the probe: `kind=Some(Stopped)
    /// stored_notices=0`).
    #[test]
    fn a_stopped_run_is_either_stored_as_a_stop_or_not_claimed_to_be() {
        let mut chat = Chat::bare();
        // The two lines one loop guard writes, in its order: the notice as it
        // fires, the stop when the run ends a moment later.
        chat.note_for(AgentId::ROOT, LOOP_NOTICE);
        chat.note_error_for(
            AgentId::ROOT,
            "the run was stopped as a loop: the same tool call repeated 5 times",
        );

        // News on the run: the line is still there, and it is marked a stop —
        // the agent's next run ends it, no clock takes it.
        let notice = chat
            .notices_for(AgentId::ROOT)
            .next()
            .expect("the stop is on the run");
        assert_eq!(notice.kind, NoticeKind::Stopped);

        // And the store claims nothing: the failures are the line a restart
        // owes, and this is not a failure. The stop survives as the row's
        // stored status, which is `tree.rs`'s fact (`Phase::Stopped`).
        let stored: Vec<String> = chat
            .stored_notices()
            .into_iter()
            .map(|notice| notice.text)
            .collect();
        assert!(stored.is_empty(), "{stored:?}");
    }

    /// A line the human did not say is not painted in the human's voice. Three
    /// kinds of them reach a child's pane: the brief its parent spawned it with,
    /// a parent's steering (a `control` message, the words of which the
    /// human has no other way to see), and mush's own report of a completion it
    /// folded in. All three read `you › …` — the human's words in the human's
    /// mouth — while the human's own nudge to the same agent must keep it.
    #[test]
    fn a_line_the_human_did_not_say_is_not_in_the_human_voice() {
        let mut chat = Chat::bare();
        chat.push_message(AgentId(1), Message::user("create a file called iso.txt"));
        chat.push_message(AgentId(1), Message::mush("#1 done: created iso.txt"));
        chat.push_message(AgentId(1), Message::user("keep the steps small"));
        say(&mut chat, AgentId(1), "and add a test");

        let rows = shown(&pane_rows(&chat, &pane(AgentId(1)), 60, 8));
        let painted = rows.join("\n");
        assert!(painted.contains("brief › create a file"), "{rows:?}");
        assert!(painted.contains("· #1 done: created iso.txt"), "{rows:?}");
        assert!(
            painted.contains("parent › keep the steps small"),
            "{rows:?}"
        );
        assert!(painted.contains("you › and add a test"), "{rows:?}");
        assert_eq!(
            rows.iter().filter(|row| row.contains("you ›")).count(),
            1,
            "only the human's own words carry the human's voice: {rows:?}"
        );
    }

    /// The line that says the oldest turns were dropped is mush's, not the
    /// human's: it reaches the pane through the same `Message` road every line
    /// takes, and a human reading `you ›` over it would think they said it —
    /// while the model was told it by mush.
    #[test]
    fn the_dropped_turns_note_reads_as_mushs_line() {
        let mut chat = Chat::bare();
        chat.push_message(AgentId::ROOT, Message::note(transcript::DROPPED_TURNS_NOTE));
        say(&mut chat, AgentId::ROOT, "a question of my own");

        let rows = shown(&pane_rows(&chat, &pane(AgentId::ROOT), 60, 12));
        let note_rows: Vec<&String> = rows
            .iter()
            .filter(|row| row.contains("oldest turns"))
            .collect();
        assert!(!note_rows.is_empty(), "the note is painted: {rows:?}");
        assert!(
            note_rows.iter().all(|row| row.starts_with("· ")),
            "in mush's voice, not the human's: {rows:?}"
        );
        assert!(
            rows.iter().any(|row| row == "you › a question of my own"),
            "and the human keeps their own: {rows:?}"
        );
    }

    /// A dropped-turns note lands where the transcript's *front* is, not where
    /// the line arrived (finding A18): the actor emits it at the message
    /// boundary where the trim cut, so the pane hears it after the turns the
    /// request kept — and a note at the end reads as the newest thing said
    /// rather than as a statement about what the front lost. The pane and the
    /// request must read the same transcript, so the pane uses the request's own
    /// rule ([`transcript::place_dropped_note`]), which reads the front off the
    /// list it is given: a request opens with the system prompt and the task,
    /// while the pane's copy carries the task and no prompt.
    #[test]
    fn a_dropped_turns_note_lands_after_the_brief_and_before_the_oldest_kept_turn() {
        let words = |messages: &[Message]| -> Vec<String> {
            messages.iter().map(|m| m.text().to_string()).collect()
        };

        // A child's road: its transcript opens with the brief, and the note
        // arrives at the end, where the append puts what it is told.
        let mut child = Chat::bare();
        child.push_message(AgentId(1), Message::user("the brief"));
        child.push_message(AgentId(1), Message::assistant("reading"));
        child.push_message(AgentId(1), Message::user("more"));
        child.push_message(AgentId(1), Message::note(transcript::DROPPED_TURNS_NOTE));
        let order = words(child.transcript(AgentId(1)));
        assert_eq!(
            order,
            vec![
                "the brief",
                transcript::DROPPED_TURNS_NOTE,
                "reading",
                "more"
            ],
            "after the brief and before the oldest kept turn"
        );
        let rows = shown(&pane_rows(&child, &pane(AgentId(1)), 60, 20));
        let at = |needle: &str| {
            rows.iter()
                .position(|row| row.contains(needle))
                .unwrap_or_else(|| panic!("no `{needle}` row: {rows:?}"))
        };
        assert!(
            at("The oldest turns") < at("mush › reading"),
            "the pane paints the note before the turns it explains: {rows:?}"
        );

        // The root's road: the opening task is the front there is no brief for.
        let mut root = Chat::bare();
        say(&mut root, AgentId::ROOT, "do the work");
        root.push_message(AgentId::ROOT, Message::assistant("working"));
        root.push_message(AgentId::ROOT, Message::note(transcript::DROPPED_TURNS_NOTE));
        assert_eq!(
            words(root.transcript(AgentId::ROOT)),
            vec!["do the work", transcript::DROPPED_TURNS_NOTE, "working"],
            "after the opening task, before the oldest kept turn"
        );

        // And the pane's order *is* the request's: the bounded view is the
        // pane's copy with the prompt in front ([`Chat::bounded_transcript`]),
        // so the note sits at the same place in both and nothing is a second
        // derivation of the front.
        let view = root.bounded_transcript(AgentId::ROOT, usize::MAX);
        assert_eq!(view[0].role, "system", "the request opens with the prompt");
        assert_eq!(
            words(&view[1..]),
            words(root.transcript(AgentId::ROOT)),
            "the request's order is the pane's order"
        );

        // The road a stored copy comes by: a file that holds the note after the
        // newest line is normalized by the same placement before it is painted.
        let mut restored = Chat::bare();
        restored.replace_transcript(
            AgentId(1),
            vec![
                Message::user("the brief"),
                Message::assistant("reading"),
                Message::note(transcript::DROPPED_TURNS_NOTE),
            ],
        );
        assert_eq!(
            words(restored.transcript(AgentId(1))),
            vec!["the brief", transcript::DROPPED_TURNS_NOTE, "reading"],
            "a restored copy lands the note after the brief too"
        );

        // The messages the note passed keep their *voice*: a parent's steering
        // was recorded at the index it arrived at, and the note's placement
        // must move that record with the line it describes — an index left
        // behind would paint the note in the parent's voice.
        let mut steered = Chat::bare();
        steered.push_message(AgentId(1), Message::user("the brief"));
        steered.push_message(AgentId(1), Message::user("keep the steps small"));
        steered.push_message(AgentId(1), Message::note(transcript::DROPPED_TURNS_NOTE));
        let rows = shown(&pane_rows(&steered, &pane(AgentId(1)), 60, 20));
        assert!(
            rows.iter()
                .any(|row| row == "parent › keep the steps small"),
            "the steering keeps the voice it was recorded with: {rows:?}"
        );
        assert!(
            rows.iter().any(|row| row.starts_with("· The oldest turns")),
            "and the note still reads as mush's: {rows:?}"
        );
    }

    /// The note's voice survives the session file: the flag is what tells it
    /// from a human's line ([`Message::note`]), and the file is what carries
    /// the flag across a restart — so a note read back is painted in mush's
    /// voice, while a human's line that is word for word the note, restored
    /// through the same road, is still the human's.
    #[test]
    fn a_restored_note_reads_as_mushs_line_and_a_lookalike_does_not() {
        let stored = mush_core::Session {
            messages: vec![
                Message::user("port the parser"),
                Message::user(transcript::DROPPED_TURNS_NOTE),
                Message::note(transcript::DROPPED_TURNS_NOTE),
            ],
            ..mush_core::Session::default()
        };
        let restored: mush_core::Session =
            serde_json::from_str(&serde_json::to_string(&stored).unwrap()).unwrap();

        let mut chat = Chat::bare();
        chat.replace_transcript(AgentId::ROOT, restored.messages);

        let rows = shown(&pane_rows(&chat, &pane(AgentId::ROOT), 60, 12));
        assert!(
            rows.iter()
                .any(|row| row.starts_with("you › The oldest turns")),
            "the human's lookalike keeps their voice: {rows:?}"
        );
        assert!(
            rows.iter().any(|row| row.starts_with("· The oldest turns")),
            "and the note is mush's: {rows:?}"
        );
        assert_eq!(
            rows.iter().filter(|row| row.starts_with("you ›")).count(),
            2,
            "the human's two lines and no more: {rows:?}"
        );
    }

    /// The same in the root's pane: mush folds a child's result in as a *user*
    /// message (that is the shape a model reads it in) and marks it
    /// [`Message::mush`], because `#1 done: …` is a sentence a human could type
    /// word for word — so the root's transcript paints `· #1 done: …`, mush's
    /// report, and not the human asking themselves a question.
    #[test]
    fn a_folded_completion_is_mushs_line_in_the_roots_pane() {
        let mut chat = Chat::bare();
        say(&mut chat, AgentId::ROOT, "delegate the parser");
        chat.push_message(AgentId::ROOT, Message::mush("#1 done: wrote the parser"));

        let rows = shown(&pane_rows(&chat, &pane(AgentId::ROOT), 60, 6));
        assert!(
            rows.iter().any(|row| row == "· #1 done: wrote the parser"),
            "{rows:?}"
        );
        assert!(
            rows.iter().any(|row| row == "you › delegate the parser"),
            "{rows:?}"
        );
    }

    /// The last two shape reads retire: a child's or a job's report and the
    /// fold's carried summary are mush's line because the writer set the mark
    /// ([`Message::mush`]), never because of the words. Both are sentences a
    /// human can type — `#1 done: …`, `Context compacted …` — and a human's
    /// word-for-word lookalike restored from the session file, which carries
    /// the flag and not the reader, must keep the human's voice.
    ///
    /// Measured before: a real report, a real fold, and the human's lookalikes
    /// all painted `· ` on a child's pane and on a restored copy — reading the
    /// shape made the human's own sentence mush's. After: the marked lines
    /// still `· `, the lookalikes `you › ` (and a lookalike arriving unmarked
    /// mid-run is another agent's, the pane's existing fallback).
    #[test]
    fn a_report_and_a_fold_read_their_mark_and_never_their_words() {
        let fold = mush_core::prompt::compaction_message("did the thing");
        let report = "#1 done: created iso.txt";

        // A child's pane, the shape the fold delivers: the report and the
        // carried summary the writers mark are mush's.
        let mut chat = Chat::bare();
        chat.push_message(AgentId(1), Message::user("the brief"));
        chat.push_message(AgentId(1), Message::mush(report));
        chat.push_message(AgentId(1), Message::mush(fold.clone()));
        // The same sentences arriving unmarked: no writer said mush wrote
        // them, so the old shape read must not place them either.
        chat.push_message(AgentId(1), Message::user(report));
        chat.push_message(AgentId(1), Message::user(fold.clone()));
        let live = shown(&pane_rows(&chat, &pane(AgentId(1)), 80, 30));
        let painted = live.join("\n");
        assert!(painted.contains("· #1 done: created iso.txt"), "{painted}");
        assert!(painted.contains("· Context compacted"), "{painted}");
        assert!(
            painted.contains("parent › #1 done: created iso.txt"),
            "an unmarked report is nobody's mark to claim: {painted}"
        );
        assert!(
            painted.contains("parent › Context compacted"),
            "and neither is a fold-shaped line: {painted}"
        );
        assert_eq!(
            live.iter().filter(|row| row.starts_with("· ")).count(),
            2,
            "only the two marked sentences are mush's: {live:?}"
        );

        // A restored copy: the flag is what the session file keeps, so the
        // marked real lines paint as mush's and a human's lookalikes — word
        // for word the same sentences, with no flag — keep the human's voice,
        // on the root's pane and on a child's.
        for agent in [AgentId::ROOT, AgentId(1)] {
            let mut chat = Chat::bare();
            chat.replace_transcript(
                agent,
                vec![
                    Message::user("port the parser"),
                    Message::mush(report),
                    Message::mush(fold.clone()),
                    Message::user(report),
                    Message::user(fold.clone()),
                ],
            );
            let rows = shown(&pane_rows(&chat, &pane(agent), 80, 30));
            let painted = rows.join("\n");
            assert!(painted.contains("· #1 done: created iso.txt"), "{painted}");
            assert!(painted.contains("· Context compacted"), "{painted}");
            assert!(
                painted.contains("you › #1 done: created iso.txt"),
                "the human's report-shaped line is theirs: {painted}"
            );
            assert!(
                painted.contains("you › Context compacted"),
                "and the human's fold-shaped line too: {painted}"
            );
            assert_eq!(
                rows.iter().filter(|row| row.starts_with("· ")).count(),
                2,
                "only the two marked sentences are mush's: {rows:?}"
            );
        }
    }

    /// Mush's words *to* a run are marked at the shape the actor hands over —
    /// [`Message::mush`], the one constructor that sets the flag — and the pane
    /// reads the mark, never the sentence, because every one of these lines is
    /// a sentence a human could type word for word (finding F3). Before the
    /// flag, a child's pane painted all three `parent › ` — the parent the
    /// model was obeying looked like the one that had spoken — and the root's
    /// pane painted them `parent › ` too, for a root that has no parent.
    #[test]
    fn mushs_out_of_band_lines_are_painted_in_mushs_voice() {
        // The three sentences as the actor pushes them: the loop guard's
        // warning before a resumed run, and what the model is told after its
        // last reply could not be read, and after it was cut off at the cap.
        const LINES: [&str; 3] = [
            "Your previous run was stopped as a loop: the same tool call repeated 3 times \
             with nothing changed in between. Do not repeat that call — change what you do \
             (different arguments, a different approach, or a wait for whatever it was \
             blocked on), or finish the run and say what you need.",
            "mush could not read the endpoint's last reply, so nothing of it was recorded. \
             Answer the message before this one again: a tool call with its arguments \
             written as JSON, or the answer as plain text.",
            "Your previous reply was cut off by the endpoint's length limit, so none of it \
             ran. Do the same work in smaller steps: one file or edit per call, a few hundred \
             lines at a time (create a file with a heredoc — `cat > file <<'EOF'` — then \
             extend it with `edit_file`). Do not repeat work you already completed in \
             earlier calls.",
        ];
        for line in LINES {
            let head = &line[..24];

            // A child's transcript: the brief, the model's reply, the line. It
            // reads as mush's, not as the parent's.
            let mut child = Chat::bare();
            child.push_message(AgentId(1), Message::user("the brief"));
            child.push_message(AgentId(1), Message::assistant("reading"));
            child.push_message(AgentId(1), Message::mush(line));
            let rows = shown(&pane_rows(&child, &pane(AgentId(1)), 200, 40));
            assert!(
                rows.iter()
                    .any(|row| row.starts_with("· ") && row.contains(head)),
                "mush's voice on a child's pane: {rows:?}"
            );
            assert!(
                !rows.iter().any(|row| row.contains("parent › ")),
                "and not the parent's, which is what nobody-marked reads as: {rows:?}"
            );

            // The root's pane: there is no parent to be mistaken for, and the
            // line is still mush's rather than the human asking themselves
            // what the endpoint did.
            let mut root = Chat::bare();
            say(&mut root, AgentId::ROOT, "go");
            root.push_message(AgentId::ROOT, Message::mush(line));
            let rows = shown(&pane_rows(&root, &pane(AgentId::ROOT), 200, 40));
            assert!(
                rows.iter()
                    .any(|row| row.starts_with("· ") && row.contains(head)),
                "mush's voice on the root's pane too: {rows:?}"
            );
            assert!(
                rows.iter().any(|row| row == "you › go"),
                "and the human keeps their own words: {rows:?}"
            );
        }

        // The words decide nothing (finding F3): the same sentence pushed as
        // an ordinary user line keeps the fallback voice — the parent's on a
        // child's transcript. This is the read the flag replaced.
        let mut lookalike = Chat::bare();
        lookalike.push_message(AgentId(1), Message::user("the brief"));
        lookalike.push_message(AgentId(1), Message::user(LINES[0]));
        let rows = shown(&pane_rows(&lookalike, &pane(AgentId(1)), 200, 20));
        assert!(
            rows.iter()
                .any(|row| row.starts_with("parent › Your previous run")),
            "an unmarked lookalike stays whoever the pane falls back to: {rows:?}"
        );

        // The mark is read at paint time, so a transcript handed over whole —
        // the restore road — paints the same line the same way.
        let mut restored = Chat::bare();
        restored.replace_transcript(
            AgentId(1),
            vec![
                Message::user("the brief"),
                Message::mush(LINES[1]),
                Message::user("and carry on"),
            ],
        );
        let rows = shown(&pane_rows(&restored, &pane(AgentId(1)), 200, 20));
        assert!(
            rows.iter().any(|row| row.starts_with("· ")),
            "a restored marked line is still mush's: {rows:?}"
        );
    }

    /// A failed commit's line is mush's own report about mush's own act, so the
    /// pane paints it in mush's voice — never as the parent's, which is what an
    /// unmarked line on a *child's* transcript reads as, and never as the
    /// human's on the root's. The line is the sentence `Work::status_line`
    /// writes for `Uncommitted` and the sentence the model reads in the request
    /// (finding F17); the writer marks it [`Message::mush`] ([`report_work`],
    /// pinned by the agent's own tests), so neither the sentence's head nor
    /// git's error behind it is read for provenance.
    #[test]
    fn a_failed_commits_line_is_painted_in_mushs_voice() {
        let line = "could not commit the worktree: /repo/.mush/wt/1 is no longer a worktree";

        // A child's transcript: the brief, the model's reply, then the report
        // the run's end leaves. Before, the report read `parent ›`.
        let mut chat = Chat::bare();
        chat.push_message(AgentId(1), Message::user("the brief"));
        chat.push_message(AgentId(1), Message::assistant("reading"));
        chat.push_message(AgentId(1), Message::mush(line));
        let rows = shown(&pane_rows(&chat, &pane(AgentId(1)), 60, 12));
        let painted: Vec<&String> = rows
            .iter()
            .filter(|row| row.contains("could not commit"))
            .collect();
        assert_eq!(painted.len(), 1, "the line is painted once: {rows:?}");
        assert!(
            painted[0].starts_with("· "),
            "mush's voice, not the parent's: {rows:?}"
        );

        // The root's pane: no parent exists there, and the line is still mush's
        // — not the human asking themselves what happened to the worktree.
        let mut root = Chat::bare();
        say(&mut root, AgentId::ROOT, "commit the work");
        root.push_message(AgentId::ROOT, Message::mush(line));
        let rows = shown(&pane_rows(&root, &pane(AgentId::ROOT), 60, 12));
        assert!(
            rows.iter().any(|row| row.starts_with("· could not commit")),
            "mush's voice on the root's road too: {rows:?}"
        );
        assert!(
            rows.iter().any(|row| row == "you › commit the work"),
            "and the human keeps their own words: {rows:?}"
        );

        // The read is the paint-time one, so a transcript restored from the
        // session file — which arrives without the voices a live push recorded
        // — paints the same line the same way: the flag is what the file keeps
        // (`message.rs`'s own test pins the round trip).
        let mut restored = Chat::bare();
        restored.replace_transcript(
            AgentId(1),
            vec![Message::user("the brief"), Message::mush(line)],
        );
        let rows = shown(&pane_rows(&restored, &pane(AgentId(1)), 60, 12));
        assert!(
            rows.iter().any(|row| row.starts_with("· could not commit")),
            "the mark is read from the stored line itself: {rows:?}"
        );
    }

    /// A transcript restored from the session file arrives without its voices,
    /// so the pane reads the flags the lines themselves carry: a fold's carried
    /// summary and a job's report are mush's lines — marked where they were
    /// written — a child's first line is the brief it was spawned with, and
    /// everything else is the human, which is what most of a transcript is and
    /// the panel recusing itself from the human's own question would be the
    /// louder lie.
    #[test]
    fn a_restored_transcript_reads_its_own_lines() {
        let mut chat = Chat::bare();
        chat.replace_transcript(
            AgentId::ROOT,
            vec![
                Message::user("port the parser"),
                Message::mush("Context compacted — continue the task from this summary:\ndid it"),
                Message::mush("#c2 done: exit 0 · 3m12s · cargo test"),
                Message::assistant("still here"),
            ],
        );
        chat.replace_transcript(
            AgentId(1),
            vec![
                Message::user("write the lexer tests"),
                Message::user("and make them fast"),
            ],
        );

        let root = shown(&pane_rows(&chat, &pane(AgentId::ROOT), 70, 10)).join("\n");
        assert!(root.contains("you › port the parser"), "{root}");
        assert!(root.contains("· Context compacted"), "{root}");
        assert!(root.contains("· #c2 done: exit 0"), "{root}");

        let child = shown(&pane_rows(&chat, &pane(AgentId(1)), 70, 6)).join("\n");
        assert!(child.contains("brief › write the lexer tests"), "{child}");
        assert!(
            child.contains("you › and make them fast"),
            "a mid-transcript line nothing distinguishes reads as the human's: {child}"
        );
    }

    /// A notice belongs to one agent: a root failure must not be painted into a
    /// child's pane, and a child's line must not turn up in a sibling's
    /// (finding B19).
    #[test]
    fn a_notice_belongs_to_one_agent_only() {
        let mut chat = Chat::bare();
        chat.note_error("cannot reach the endpoint");
        chat.note_for(AgentId(1), "the lexer subagent hit its turn limit");
        chat.note_for(AgentId(2), "compacted its own history");

        let of = |agent: AgentId| -> Vec<String> {
            chat.notices_for(agent).map(|n| n.text.clone()).collect()
        };
        assert_eq!(of(AgentId::ROOT), vec!["cannot reach the endpoint"]);
        assert_eq!(
            of(AgentId(1)),
            vec!["the lexer subagent hit its turn limit"],
            "a child sees its own line and nobody else's"
        );
        assert_eq!(of(AgentId(2)), vec!["compacted its own history"]);
        assert!(
            of(AgentId(3)).is_empty(),
            "an agent nothing was said about has no lines"
        );

        // The pane reads through the same accessor, so it inherits the scope:
        // the root's failure is not a row of the child's pane.
        let child = pane(AgentId(1));
        let painted = chat.painted(&child, 40, 6);
        let foot = painted.lines[painted.lines.len() - 1].to_string();
        assert!(
            foot.contains("turn limit") && !foot.contains("cannot reach"),
            "the child's pane shows its own line and no other: {foot:?}"
        );
    }

    /// The one precedence table (finding B12): a failure outranks derived
    /// activity, which outranks what mush merely said.
    #[test]
    fn a_failure_outranks_the_activity_line() {
        let (alert, activity, said) = (
            Some("no route to host"),
            Some("#0 thinking 3s"),
            Some("opened notes.txt"),
        );
        assert_eq!(
            Rank::last_word(alert, activity, said),
            Some((Rank::Alert, "no route to host"))
        );
        assert_eq!(
            Rank::last_word(None, activity, said),
            Some((Rank::Activity, "#0 thinking 3s"))
        );
        assert_eq!(
            Rank::last_word(None, None, said),
            Some((Rank::Said, "opened notes.txt"))
        );
        assert_eq!(Rank::last_word(None, None, None), None);

        // The pane keeps the rank too, in the only place it can still bite: what
        // survives the cap. A foot of three rows with a failure, a run in flight
        // and a hint in it spends its rows on the failure and the run and gives
        // up the hint — never the other way round.
        let mut chat = Chat::bare();
        chat.note_for(AgentId(1), "reading the lexer");
        chat.note_error_for(AgentId(1), "no route to host");
        let busy = Pane {
            words: Phase::Activity("shell cargo test".to_string()).words(),
            ..pane(AgentId(1))
        };

        let painted = chat.painted(&busy, 40, 4);
        let rows = shown(&painted.lines);
        assert!(
            rows.iter().any(|row| row.contains("no route to host")),
            "the failure is never the line the cap gives up: {rows:?}"
        );
        assert!(
            rows.iter().any(|row| row.contains("shell cargo test.")),
            "and the run in flight is still shown, in its own words, ranked below the failure: \
             {rows:?}"
        );
        assert!(
            !rows.iter().any(|row| row.contains("reading the lexer")),
            "the hint is what yields, and the count is what says so: {rows:?}"
        );
        assert_eq!(rows[0], "  +1 more lines · /notes", "{rows:?}");

        // At rest the failure is what the pane adds, and both fit: the count row
        // only appears when something really is missing.
        let painted = chat.painted(&pane(AgentId(1)), 40, 6);
        let rows = shown(&painted.lines);
        assert_eq!(
            rows,
            vec!["· reading the lexer", "! no route to host"],
            "the foot reads in the order the lines were written, oldest first"
        );
    }

    /// The foot paints the phase's own words plus the beat's dots — the whole
    /// line, at every phase that has something to say and every dot it can
    /// wear: `thinking.`, `thinking..`, `thinking...`, a tool call's own label,
    /// `waiting on results.` for a run parked in a `wait`, the fold's sentence,
    /// `cancelling.`. The word is `Phase::words`, the same one the row paints,
    /// so the two surfaces cannot spell one phase two ways.
    #[test]
    fn the_foot_paints_the_phases_words_and_the_beats_dots() {
        let chat = Chat::bare();
        for (phase, words) in [
            (Phase::Thinking, "thinking"),
            (
                Phase::Activity("shell cargo test".to_string()),
                "shell cargo test",
            ),
            (Phase::Activity("wait ".to_string()), "waiting on results"),
            (
                Phase::Compacting(Compacting::Parked),
                "folding at the next step",
            ),
            (Phase::Compacting(Compacting::Requested), "compacting"),
            (
                Phase::Compacting(Compacting::NearlyFull),
                "context nearly full — compacting",
            ),
            (Phase::Cancelling, "cancelling"),
        ] {
            assert_eq!(
                phase.words().as_deref(),
                Some(words),
                "{phase:?} is its own words"
            );
            for (beat, dots) in [(0u64, "."), (1, ".."), (2, "...")] {
                let pane = Pane {
                    words: phase.words(),
                    spin: beat,
                    ..pane(AgentId::ROOT)
                };
                let line = format!("{words}{dots}");
                let rows = shown(&chat.painted(&pane, 40, 4).lines);
                assert!(
                    rows.iter().any(|row| row == &line),
                    "{phase:?} at beat {beat} must paint exactly {line:?}: {rows:?}"
                );
            }
        }
    }

    /// The animation did not move into one phase's line when the line became
    /// the phase's own: the beat is the pane's, the third dot loops back to the
    /// first, and a run that changes tools keeps its dot.
    #[test]
    fn the_dots_count_on_every_word() {
        assert_eq!(dotted("thinking", 0), "thinking.");
        assert_eq!(dotted("thinking", 1), "thinking..");
        assert_eq!(dotted("thinking", 2), "thinking...");
        assert_eq!(dotted("thinking", 3), "thinking.");
        assert_eq!(dotted("shell cargo test", 1), "shell cargo test..");
    }

    /// A phase at rest paints no foot line: `None` is not an empty dot line,
    /// and the pane says nothing about a run that is not in flight. The rows
    /// are the transcript's alone.
    #[test]
    fn the_foot_paints_nothing_at_rest() {
        let mut chat = Chat::bare();
        chat.push_message(AgentId::ROOT, Message::assistant("the reply"));
        for phase in [
            Phase::Idle,
            Phase::Done,
            Phase::Failed("no route to host".to_string()),
            Phase::Stopped,
            Phase::CutOff,
        ] {
            assert_eq!(phase.words(), None, "{phase:?} is at rest");
            let pane = Pane {
                words: phase.words(),
                ..pane(AgentId::ROOT)
            };
            assert_eq!(
                shown(&chat.painted(&pane, 40, 4).lines),
                vec!["mush › the reply"],
                "{phase:?} must not paint a foot line"
            );
        }
    }

    /// The stored list is read back to front, and the survivors are its newest
    /// row per agent, in the file's own order: earlier rows about an agent are
    /// dropped, a row the load refuses is not a failure and does not count as
    /// one, and the order is the one the foot reads (oldest first). One pass,
    /// not a scan of the kept rows per stored row (finding IN3).
    #[test]
    fn a_stored_list_keeps_the_newest_row_per_agent_in_order() {
        let mut chat = Chat::bare();
        chat.restore_notices(vec![
            session::StoredNotice {
                agent: 1,
                at: 1,
                text: "old #1".into(),
            },
            session::StoredNotice {
                agent: 2,
                at: 2,
                text: "old #2".into(),
            },
            session::StoredNotice {
                agent: 1,
                at: 3,
                text: "new #1".into(),
            },
            // A reading of the file, not a fact about the workspace: it must
            // neither be restored nor clear an earlier row about its agent.
            session::StoredNotice {
                agent: 2,
                at: 4,
                text: format!("{RESTORE_REPORT}a row this load refused"),
            },
            session::StoredNotice {
                agent: 2,
                at: 5,
                text: "new #2".into(),
            },
        ]);

        for (agent, newest) in [(1, "new #1"), (2, "new #2")] {
            let texts: Vec<&str> = chat
                .notices_for(AgentId(agent))
                .map(|notice| notice.text.as_str())
                .collect();
            assert_eq!(
                texts,
                vec![newest],
                "agent {agent}'s older rows are dropped"
            );
        }
        let all: Vec<&str> = chat
            .notices
            .iter()
            .map(|notice| notice.text.as_str())
            .collect();
        assert_eq!(all, vec!["new #1", "new #2"], "in the file's own order");
    }

    /// A stored list the size of a hostile file is one pass over the rows: 200k
    /// rows about 200k agents restore in milliseconds here, where the old
    /// `retain`-per-row shape needs half an hour in the same build (probe: 20k
    /// rows 20.3 s, 40k rows 70.5 s — quadratic — and 127 ms / 216 ms after).
    /// The bound is generous on purpose: this is a liveness guard, not a
    /// performance budget, because the gap between the two shapes at this size
    /// is minutes against milliseconds (finding IN3). Measured again: the
    /// restore call itself took 1.15 s at 200k rows with twelve busy loops on
    /// top of the box's own load 25, so the 30 s is ~26x that.
    #[test]
    fn restoring_a_store_sized_notice_list_is_one_pass() {
        let stored: Vec<session::StoredNotice> = (0..200_000u64)
            .map(|i| session::StoredNotice {
                agent: i,
                at: i,
                text: format!("failure {i}"),
            })
            .collect();
        let mut chat = Chat::bare();

        let started = std::time::Instant::now();
        chat.restore_notices(stored);
        let elapsed = started.elapsed();

        assert_eq!(
            chat.notices_for(AgentId(199_999)).count(),
            1,
            "every row about a distinct agent survives"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(30),
            "the restore took {elapsed:?} — a scan per row, not one pass"
        );
    }

    /// The order is a decision and not an accident: a list of notices is a
    /// history, so it reads oldest first and the pane paints it the way it
    /// paints the conversation — oldest at the top, newest nearest the message
    /// box. A restored line is older than anything this process can write, so it
    /// is in front of them all; a live failure for an agent that already had one
    /// replaces it, because the two would disagree about which is current.
    #[test]
    fn notices_read_oldest_first_and_a_restored_one_reads_before_them_all() {
        let mut chat = Chat::bare();
        chat.restore_notices(vec![session::StoredNotice {
            agent: 0,
            at: 1,
            text: "yesterday's failure".into(),
        }]);
        chat.note("a hint");

        let texts = |chat: &Chat| -> Vec<String> {
            chat.notices_for(AgentId::ROOT)
                .map(|notice| notice.text.clone())
                .collect()
        };
        assert_eq!(texts(&chat), vec!["yesterday's failure", "a hint"]);

        chat.note_error("today's failure");
        assert_eq!(
            texts(&chat),
            vec!["a hint", "today's failure"],
            "one failure per agent, and it is the newest one"
        );

        // The foot paints in that order, under the transcript.
        chat.push_message(AgentId::ROOT, Message::assistant("the reply"));
        let rows = shown(&pane_rows(&chat, &pane(AgentId::ROOT), 40, 8));
        assert_eq!(
            rows,
            vec!["mush › the reply", "· a hint", "! today's failure",]
        );
    }

    /// The transcript is the point of the pane: the foot never takes its last
    /// row, and a pane with no room for even the count says it in the title
    /// instead of spending a row the conversation needs.
    #[test]
    fn the_foot_never_pushes_the_transcript_out_of_the_pane() {
        let mut chat = Chat::bare();
        chat.push_message(AgentId::ROOT, Message::assistant("the newest reply"));
        for index in 0..5 {
            chat.note_for(AgentId::ROOT, format!("note {index}"));
        }
        let pane = pane(AgentId::ROOT);

        // One row of pane: the transcript keeps it — the foot takes none — and
        // the title carries the count, because the foot has no row to spend on
        // saying it.
        let painted = chat.painted(&pane, 40, 1);
        assert_eq!(shown(&painted.lines), vec!["mush › the newest reply"]);
        assert_eq!(painted.title, " mush · +5 more lines · /notes ");

        // Two rows: the conversation and one line of mush's own — five note
        // lines were written and the other four are counted in the title,
        // because a foot one row tall is worth more as a line than as a sum of
        // the lines it is not showing.
        let painted = chat.painted(&pane, 40, 2);
        assert_eq!(
            shown(&painted.lines),
            vec!["mush › the newest reply", "· note 4"]
        );
        assert_eq!(painted.title, " mush · +4 more lines · /notes ");

        // Three rows: the count has a row of its own now, so both it and the
        // newest line are painted.
        let painted = chat.painted(&pane, 40, 3);
        assert_eq!(
            shown(&painted.lines),
            vec![
                "mush › the newest reply",
                "  +4 more lines · /notes",
                "· note 4"
            ]
        );
        assert_eq!(painted.title, " mush ");

        // Nothing said yet is the other case: there is no transcript row to
        // protect, and the single row a 40×10 pane has goes to mush's own line
        // rather than to a blank or to arithmetic about it. A fresh pane with a
        // note in it used to paint exactly that blank.
        let mut fresh = Chat::bare();
        for index in 0..5 {
            fresh.note_for(AgentId::ROOT, format!("note {index}"));
        }
        let painted = fresh.painted(&pane, 40, 1);
        assert_eq!(
            shown(&painted.lines),
            vec!["· note 4"],
            "the newest line, not the count of the lines above it"
        );
        assert_eq!(painted.title, " mush · +4 more lines · /notes ");
    }

    /// The derived activity line is not a note: `/notes` cannot show it, so it
    /// must not be counted as one. A run in flight with nothing written about
    /// it used to title the pane `+1 more lines` and then answer "nothing
    /// written about #0 yet" — the screen promising a reading it could not
    /// give.
    #[test]
    fn the_activity_row_never_inflates_the_count() {
        let mut chat = Chat::bare();
        chat.push_message(AgentId::ROOT, Message::assistant("the newest reply"));
        let busy = Pane {
            words: Phase::Activity("edit_file src/lib.rs".to_string()).words(),
            ..pane(AgentId::ROOT)
        };

        // One row of pane, and no notes: the transcript keeps the row, the
        // hidden activity line is not a line something wrote, and the title
        // claims nothing.
        let painted = chat.painted(&busy, 40, 1);
        assert_eq!(shown(&painted.lines), vec!["mush › the newest reply"]);
        assert_eq!(painted.title, " mush ", "{:?}", painted.title);
        assert!(
            chat.notes_report(AgentId::ROOT, 0, 34).rows.is_empty(),
            "and there is in fact nothing to read"
        );

        // With one note the count is that note and only that note, whether the
        // activity line is shown beside it or not.
        chat.note_for(AgentId::ROOT, "reading the lexer");
        let painted = chat.painted(&busy, 40, 1);
        assert_eq!(painted.title, " mush · +1 more lines · /notes ");
    }

    /// `/notes` is the other half of the cap and it wraps: a note longer than a
    /// list row is shown whole, which is what `/help` and a multi-line failure
    /// need, and every note says when it happened.
    #[test]
    fn the_notes_report_wraps_and_stamps_every_line() {
        let mut chat = Chat::bare();
        chat.note_for(AgentId(1), "could not compact the conversation");
        chat.note_error_for(AgentId(1), "no route to host");
        let at = chat.notices_for(AgentId(1)).next().expect("the hint").at;

        // Narrow enough to wrap the hint into several list rows.
        let rows = chat.notes_report(AgentId(1), at, 20).rows;
        assert!(rows.len() > 2, "the long line wraps: {rows:?}");
        assert!(rows[0].starts_with("0s · could not"), "{:?}", rows[0]);
        assert!(
            rows[1].starts_with("     "),
            "a continuation lines up under the text, not under the stamp: {:?}",
            rows[1]
        );
        assert!(
            rows.iter().any(|row| row.starts_with("0s ! no route to")),
            "the failure is in the same list, marked: {rows:?}"
        );
        assert!(
            rows.iter().any(|row| row.trim_start().starts_with("host")),
            "and wrapped whole instead of being clipped: {rows:?}"
        );
        assert!(
            chat.notes_report(AgentId(2), at, 20).rows.is_empty(),
            "and it is one agent's list, not every agent's (finding B19)"
        );
    }

    /// The report is wrapped for the width the list is actually painted at, so
    /// a row — the age and marker that lead it included — never overruns the
    /// list and is clipped. The old test wrapped at a fixed 74 and never at the
    /// painted width, which is exactly why the first row clipped on the widest
    /// popup (74 + the lead) and every row clipped below 80 columns.
    #[test]
    fn the_notes_report_fits_the_width_it_is_given() {
        use unicode_width::UnicodeWidthStr;

        let mut chat = Chat::bare();
        chat.note_for(
            AgentId(1),
            "alpha bravo charlie delta echo foxtrot golf hotel india juliet kilo \
             lima mike november oscar papa quebec romeo sierra tango",
        );
        let at = chat.notices_for(AgentId(1)).next().expect("the note").at;

        // 34 and 74 are the popup's own content widths at the two ends of
        // `ui::picker_text_width` (a 40-column terminal and an 80-column one),
        // which is what makes this the real painted width and not a stand-in.
        for width in [34usize, 46, 74] {
            let rows = chat.notes_report(AgentId(1), at, width).rows;
            assert!(
                rows.iter().any(|row| row.contains("tango")),
                "the tail of the note survives at {width}: {rows:?}"
            );
            for row in &rows {
                assert!(
                    UnicodeWidthStr::width(row.as_str()) <= width,
                    "a row is wider than the list at {width}: {row:?}"
                );
            }
        }
    }

    /// A revision is process-monotone: it is a token a client holds across
    /// turns, so a new chat moves it *forward* instead of resetting it.
    /// Restarting at 0 made a new conversation collide with a transcript the
    /// client had already read, and its next edit landed as if nothing had
    /// happened (finding A1).
    #[test]
    fn a_revision_never_steps_back_across_new_transcripts() {
        let mut chat = Chat::bare();
        chat.push_message(AgentId::ROOT, Message::user("first"));
        chat.replace_transcript(AgentId(2), vec![Message::user("a child line")]);
        let root_before = chat.revision(AgentId::ROOT);
        let child_before = chat.revision(AgentId(2));

        chat.clear();
        assert!(
            chat.revision(AgentId::ROOT) > root_before,
            "a new chat steps the root forward: {}",
            chat.revision(AgentId::ROOT)
        );
        assert!(
            chat.revision(AgentId(2)) > child_before,
            "and every conversation the client could hold"
        );

        // A conversation nobody had changed is a token too: an empty transcript
        // reads as revision 0, and Ctrl-N must not hand that same 0 back for a
        // different (also empty) one — the case a client polls into.
        let mut empty = Chat::bare();
        let zero = empty.revision(AgentId::ROOT);
        empty.clear();
        assert!(
            empty.revision(AgentId::ROOT) > zero,
            "even an empty conversation's token moves on"
        );
    }

    /// Forgetting one agent — the child the history window reaped (§8.21) —
    /// drops every map this conversation keys by its id, and nothing else: the
    /// transcript, the voices keyed by line, the revision an attach client
    /// edits against, the pane's own reading position, and the lines mush wrote
    /// about it.
    #[test]
    fn forgetting_an_agent_drops_only_its_own_entries() {
        let mut chat = Chat::bare();
        say(&mut chat, AgentId(1), "port the parser");
        chat.push_message(AgentId(1), Message::mush("#1 done: did it"));
        chat.note_error_for(AgentId(1), "boom");
        chat.scroll_by(AgentId(1), 2);
        say(&mut chat, AgentId(2), "port the lexer");
        chat.note_error_for(AgentId(2), "the lexer's own failure");
        assert!(chat.spoken.contains_key(&AgentId(1)));
        assert!(chat.reading.contains_key(&AgentId(1)));

        chat.forget(AgentId(1));

        assert!(!chat.agents.contains_key(&AgentId(1)));
        assert!(!chat.spoken.contains_key(&AgentId(1)));
        assert!(!chat.revisions.contains_key(&AgentId(1)));
        assert!(!chat.reading.contains_key(&AgentId(1)));
        assert!(
            !chat.notices.iter().any(|notice| notice.agent == AgentId(1)),
            "a `!` line about an agent whose pane cannot be opened is not a line"
        );
        assert!(chat.transcript(AgentId(1)).is_empty());

        // The sibling is untouched, entry for entry.
        assert_eq!(chat.transcript(AgentId(2))[0].text(), "port the lexer");
        assert!(chat.notices.iter().any(|notice| notice.agent == AgentId(2)));
        assert_eq!(chat.revision(AgentId(2)), 1);
    }

    /// Clearing is per agent, because a line about one conversation is not a
    /// line about another (finding B19).
    #[test]
    fn clearing_notes_is_one_agent_at_a_time() {
        let mut chat = Chat::bare();
        chat.note_error_for(AgentId(1), "boom");
        chat.note_for(AgentId::ROOT, "a hint");

        assert!(
            chat.clear_notes_for(AgentId(1)),
            "there was a line to clear"
        );
        assert!(!chat.clear_notes_for(AgentId(1)), "and now there is not");
        assert_eq!(
            chat.notices_for(AgentId::ROOT).count(),
            1,
            "the root's hint is not the child's to lose"
        );
    }

    /// One line said five times is one line with a count: an empty reply on five
    /// consecutive turns is one fact about the run, and printing it five times
    /// spent the foot — the rows the conversation was supposed to have — on one
    /// sentence (finding U8).
    #[test]
    fn a_line_said_again_and_again_collapses_into_one_with_a_count() {
        let mut chat = Chat::bare();
        for _ in 0..5 {
            chat.note_for(AgentId::ROOT, "model produced an empty reply");
        }
        let notices: Vec<&Notice> = chat.notices_for(AgentId::ROOT).collect();
        assert_eq!(notices.len(), 1, "five turns, one line");
        assert_eq!(notices[0].count, 5, "and it says how many");
        // The count is not a field for a test's benefit: it is what the pane
        // and `/notes` read, and it must not hide that it happened five times.
        let at = notices[0].at;
        assert_eq!(
            chat.notes_report(AgentId::ROOT, at, 40).rows,
            vec!["0s · model produced an empty reply ×5".to_string()]
        );
        let lines = chat.painted(&pane(AgentId::ROOT), 40, 4).lines;
        assert!(
            shown(&lines).join("\n").contains("×5"),
            "the foot says it once, with the count: {:?}",
            shown(&lines)
        );

        // A different line in between means two moments, not repeats: the
        // collapse is about the same line *in a row*.
        chat.note_for(AgentId::ROOT, "could not compact");
        chat.note_for(AgentId::ROOT, "model produced an empty reply");
        assert_eq!(
            chat.notices_for(AgentId::ROOT).count(),
            3,
            "the same words after another line are a new line"
        );
    }

    /// A failure is the run's record and outlives the moment; a hint is the
    /// moment, and the human's next act ends it. `/notes` reads the same list,
    /// so a line that has ended is gone from there too — one answer to "what
    /// does this pane still have to say" (finding U8).
    #[test]
    fn the_human_s_next_act_ends_the_chatter_and_keeps_the_failure() {
        let mut chat = Chat::bare();
        chat.note_for(AgentId(1), "opened notes.txt");
        chat.note_for(AgentId::ROOT, "merged mush/1 into HEAD");
        chat.note_error_for(AgentId(1), "no route to host");

        assert!(chat.dismiss_said(), "there was chatter to end");
        assert_eq!(
            chat.notices_for(AgentId(1))
                .map(|notice| notice.text.as_str())
                .collect::<Vec<_>>(),
            vec!["no route to host"],
            "the child's failure is not the child's chatter"
        );
        assert_eq!(
            chat.notices_for(AgentId::ROOT).count(),
            0,
            "and every agent's chatter goes, not only the focused one's"
        );
        assert!(!chat.dismiss_said(), "and there is nothing left to end");
        assert_eq!(
            chat.stored_notices().len(),
            1,
            "the failure is still the line the session keeps"
        );
    }

    /// The clock is the fallback for a human who does nothing: `SAID_TTL` ends
    /// the chatter with no key pressed at all, which is the half of the finding
    /// that neither the next run nor the next send covers. A failure has no
    /// such clock — the bar keeps its red line until something replaces it, and
    /// so does the pane.
    #[test]
    fn chatter_expires_on_its_clock_and_a_failure_does_not() {
        let mut chat = Chat::bare();
        chat.note_for(AgentId::ROOT, "reply cut off at 20480 tokens");
        chat.note_error_for(AgentId::ROOT, "no route to host");
        let now = chat.notices_for(AgentId::ROOT).next().expect("the hint").at;

        assert!(
            !chat.expire_said(now + SAID_TTL - 1),
            "a line still inside its moment is still there"
        );
        assert_eq!(chat.notices_for(AgentId::ROOT).count(), 2);
        assert!(chat.expire_said(now + SAID_TTL), "and then it is not");
        assert_eq!(
            chat.notices_for(AgentId::ROOT)
                .map(|notice| notice.text.as_str())
                .collect::<Vec<_>>(),
            vec!["no route to host"],
            "the failure outlives any clock"
        );
        assert!(
            !chat.expire_said(u64::MAX),
            "and no later moment takes it either"
        );
    }

    /// The context meter is derived from the conversation, not counted beside
    /// it: the human's own words weigh as soon as they are in the transcript,
    /// and a transcript replaced wholesale moves the meter with it — there is
    /// nothing to forget (finding B8).
    #[test]
    fn the_context_meter_is_derived_from_the_conversation() {
        // A window no transcript here fills: these tests are about the
        // arithmetic, not about where the trim lands.
        let budget = 1 << 20;
        let mut chat = Chat::bare();
        let idle = chat.used_tokens_for(AgentId::ROOT, budget);
        assert_eq!(
            idle,
            chat.system().weight() / mush_core::config::BYTES_PER_TOKEN,
            "the system prompt alone, for a conversation with nothing said"
        );

        let asked = Message::user("a question long enough to weigh something");
        chat.push_message(AgentId::ROOT, asked.clone());
        assert!(
            chat.used_tokens_for(AgentId::ROOT, budget) > idle,
            "the meter must count the human's own message"
        );

        // Compaction replaces the transcript with a summary; the meter follows
        // the transcript, because it is the transcript.
        let summary = Message::user("a summary");
        chat.replace_transcript(AgentId::ROOT, vec![summary.clone()]);
        assert_eq!(
            chat.used_tokens_for(AgentId::ROOT, budget),
            (chat.system().weight() + summary.weight()) / mush_core::config::BYTES_PER_TOKEN,
            "the meter reads what is there now"
        );

        // A subagent's transcript is not the root's conversation, so it does
        // not weigh on it.
        chat.push_message(AgentId(1), Message::assistant("x".repeat(1000)));
        assert_eq!(
            chat.used_tokens_for(AgentId::ROOT, budget),
            (chat.system().weight() + summary.weight()) / mush_core::config::BYTES_PER_TOKEN
        );
    }

    /// The box that the chat routes keys to keeps its cursor in grapheme
    /// clusters, so a multi-codepoint glyph is one edit and not three
    /// (finding N2 — the cursor must not have been left behind when the box
    /// moved in here).
    #[test]
    fn the_message_box_keeps_its_grapheme_cursor() {
        let mut chat = Chat::bare();
        // A family emoji is one grapheme and three code points.
        chat.insert("x\u{1f469}\u{200d}\u{1f469}\u{200d}\u{1f466}y");

        assert!(press(&mut chat, key(KeyCode::Backspace)));
        assert_eq!(
            chat.input().text(),
            "x\u{1f469}\u{200d}\u{1f469}\u{200d}\u{1f466}"
        );
        assert!(press(&mut chat, key(KeyCode::Backspace)));
        assert_eq!(chat.input().text(), "x", "the whole emoji went at once");

        // And the cursor is where the typing goes, not only where it can be
        // deleted from: after moving left, the character is inserted before `x`.
        assert!(press(&mut chat, key(KeyCode::Left)));
        assert!(press(&mut chat, key(KeyCode::Char('A'))));
        assert_eq!(chat.input().text(), "Ax");
    }

    /// The modified Up/Down keys the keymap hands the chat move the box's
    /// cursor through a multi-line draft — bare Up/Down stay the transcript's
    /// scrollback, which the keymap's own table pins — and the movement is the
    /// box's own arithmetic, not a second copy here.
    #[test]
    fn a_modified_up_and_down_move_the_box_cursor() {
        let mut chat = Chat::bare();
        chat.insert("one\ntwo");
        assert_eq!(chat.input().cursor_line(), (1, 3), "typed at the end");

        for modifiers in [KeyModifiers::SHIFT, KeyModifiers::ALT] {
            assert!(press(&mut chat, KeyEvent::new(KeyCode::Up, modifiers)));
            assert_eq!(chat.input().cursor_line(), (0, 3), "{modifiers:?}");
            assert!(press(&mut chat, KeyEvent::new(KeyCode::Down, modifiers)));
            assert_eq!(chat.input().cursor_line(), (1, 3), "{modifiers:?}");
        }
        assert_eq!(
            chat.input().text(),
            "one\ntwo",
            "moving the cursor never edited the draft"
        );
    }

    /// Backspace takes the thing immediately before the cursor, and at the very
    /// start of the box that is the newest attachment — the pictures are
    /// painted above the words. The key that did nothing there while the box
    /// held text now takes the picture overhead.
    #[test]
    fn backspace_at_the_boxes_start_pops_the_newest_attachment() {
        let mut chat = Chat::bare();
        chat.attach(image("a.png"));
        chat.attach(image("b.png"));
        chat.insert("words");
        assert!(
            press(&mut chat, key(KeyCode::Home)),
            "Home is the box's start"
        );

        // The newest image goes; the words are untouched.
        press(&mut chat, key(KeyCode::Backspace));
        assert_eq!(chat.attachments().len(), 1);
        assert_eq!(chat.attachments()[0].path, "a.png", "the newest goes first");
        assert_eq!(chat.input().text(), "words");

        // A second press takes the next one; a third, with none left, leaves
        // the box alone — at index 0 plain backspace has nothing to delete.
        press(&mut chat, key(KeyCode::Backspace));
        assert!(chat.attachments().is_empty());
        press(&mut chat, key(KeyCode::Backspace));
        assert_eq!(chat.input().text(), "words", "the words stay");

        // From inside the text the key is the text's, as it always was.
        press(&mut chat, key(KeyCode::End));
        press(&mut chat, key(KeyCode::Backspace));
        assert_eq!(chat.input().text(), "word");
    }

    /// Ctrl-U clears the words and keeps the images: the images are not what the
    /// key is about, and Esc is still the one key that takes both.
    #[test]
    fn ctrl_u_clears_the_words_and_keeps_the_images() {
        let mut chat = Chat::bare();
        chat.attach(image("shot.png"));
        chat.insert("a draft");

        assert!(press(&mut chat, ctrl('u')));
        assert_eq!(chat.input().text(), "");
        assert_eq!(chat.attachments().len(), 1, "the image stays");
        assert_eq!(chat.attachments()[0].path, "shot.png");

        // The images' rows are still the box's to paint, and Esc takes them.
        chat.insert("again");
        press(&mut chat, key(KeyCode::Esc));
        assert_eq!(chat.input().text(), "");
        assert!(chat.attachments().is_empty(), "Esc clears both");
    }

    /// Ctrl-Z puts back what the box last lost, on each of the three roads: Esc
    /// takes the words and the images, a pop takes one image, Ctrl-U takes the
    /// words — and each key restores exactly that.
    #[test]
    fn ctrl_z_puts_back_what_the_box_lost_each_way_it_can_be_lost() {
        // Esc: both halves go and both come back.
        let mut chat = Chat::bare();
        chat.attach(image("a.png"));
        chat.attach(image("b.png"));
        chat.insert("draft");
        press(&mut chat, key(KeyCode::Esc));
        assert!(chat.input().is_empty() && chat.attachments().is_empty());
        press(&mut chat, ctrl('z'));
        assert_eq!(chat.input().text(), "draft");
        assert_eq!(chat.attachments().len(), 2, "both images are back");

        // A pop: the image the key took is back, newest again; the words, which
        // never went, are still there.
        let mut chat = Chat::bare();
        chat.attach(image("a.png"));
        chat.attach(image("b.png"));
        chat.insert("words");
        press(&mut chat, key(KeyCode::Home));
        press(&mut chat, key(KeyCode::Backspace));
        assert_eq!(chat.attachments().len(), 1);
        press(&mut chat, ctrl('z'));
        assert_eq!(chat.attachments().len(), 2);
        assert_eq!(chat.attachments()[1].path, "b.png");
        assert_eq!(chat.input().text(), "words");

        // Ctrl-U: the words go round the trip; the image never leaves the box.
        let mut chat = Chat::bare();
        chat.attach(image("a.png"));
        chat.insert("words");
        press(&mut chat, ctrl('u'));
        press(&mut chat, ctrl('z'));
        assert_eq!(chat.input().text(), "words");
        assert_eq!(chat.attachments().len(), 1, "the image never left");
    }

    /// Ctrl-Z with nothing lost does nothing — and the slot is spent by a
    /// restore: one slot, not a stack.
    #[test]
    fn ctrl_z_with_nothing_to_put_back_does_nothing() {
        let mut chat = Chat::bare();
        press(&mut chat, ctrl('z'));
        assert!(chat.input().is_empty() && chat.attachments().is_empty());

        chat.insert("typed");
        press(&mut chat, key(KeyCode::Esc));
        press(&mut chat, ctrl('z'));
        assert_eq!(chat.input().text(), "typed");
        press(&mut chat, ctrl('z'));
        assert_eq!(
            chat.input().text(),
            "typed",
            "the first restore spent the slot"
        );
    }

    /// A send drops the slot ([`Chat::forget_lost`], which `send_message`
    /// calls): the message the human sent must not come back on a keystroke,
    /// even when an earlier loss is what the slot was holding.
    #[test]
    fn a_sent_draft_does_not_come_back() {
        let mut chat = Chat::bare();
        chat.insert("lost");
        press(&mut chat, key(KeyCode::Esc));
        chat.insert("sent");
        assert_eq!(chat.take_input(), "sent");
        chat.forget_lost();
        press(&mut chat, ctrl('z'));
        assert_eq!(chat.input().text(), "", "the sent words stay sent");
    }

    /// A new chat drops the slot too: a draft from the conversation that just
    /// went does not land in the next one on a keystroke.
    #[test]
    fn a_new_chat_drops_the_slot() {
        let mut chat = Chat::bare();
        chat.insert("before Ctrl-N");
        press(&mut chat, key(KeyCode::Esc));
        chat.clear();
        press(&mut chat, ctrl('z'));
        assert_eq!(chat.input().text(), "");
    }

    /// The words Esc leaves on the bar name what went and the one key that puts
    /// it back — and an empty box is not a loss, so it says nothing at all.
    #[test]
    fn esc_says_what_it_took_and_the_way_back() {
        let cleared = |chat: &mut Chat| chat.apply(AgentId::ROOT, ChatKey::Clear);

        let mut chat = Chat::bare();
        chat.attach(image("a.png"));
        chat.attach(image("b.png"));
        chat.insert("draft");
        assert_eq!(
            cleared(&mut chat).as_deref(),
            Some("cleared the box and 2 images · Ctrl-Z puts it back")
        );

        let mut chat = Chat::bare();
        chat.insert("draft");
        assert_eq!(
            cleared(&mut chat).as_deref(),
            Some("cleared the box · Ctrl-Z puts it back")
        );

        let mut chat = Chat::bare();
        chat.attach(image("a.png"));
        assert_eq!(
            cleared(&mut chat).as_deref(),
            Some("cleared 1 image · Ctrl-Z puts it back")
        );

        let mut chat = Chat::bare();
        assert_eq!(cleared(&mut chat), None, "an empty box is not a loss");
    }

    /// The model's reply is the pane's one document: its markdown is read as a
    /// view — the `#`s, the asterisks and the fence lines are not painted — and
    /// the message's own bytes are left exactly as the model wrote them. What a
    /// human copies out of a reply is the source, so nothing here rewrites the
    /// transcript; the view only decides how one frame paints it.
    #[test]
    fn a_reply_is_read_as_markdown_and_its_bytes_are_left_alone() {
        let source = "# Steps\n\n- **run** `cargo test`\n\nsee [the docs](https://example.com/a)";
        let message = Message::assistant(source);
        let mut rows = Vec::new();
        render_message(
            &mut rows,
            &message,
            None,
            60,
            false,
            Fold::DEFAULT,
            &[],
            Symbols::SYMBOLS,
            &[],
            None,
            None,
            true,
            false,
        );
        assert_eq!(
            shown(&rows),
            vec![
                "mush › Steps".to_string(),
                "       ".to_string(),
                "       - run cargo test".to_string(),
                "       ".to_string(),
                "       see the docs (https://example.com/a)".to_string(),
                String::new(),
            ]
        );
        assert_eq!(
            message.text(),
            source,
            "the transcript keeps the source bytes"
        );

        // The view's palette is decided in one place: a heading in the reply's
        // accent and bold, a strong span bold, a code span the dim grey.
        let heading = &rows[0].spans[1];
        assert_eq!(heading.style.fg, Some(Color::Green));
        assert!(heading
            .style
            .add_modifier
            .contains(ratatui::style::Modifier::BOLD));
        let strong = rows[2]
            .spans
            .iter()
            .find(|span| span.content.as_ref() == "run")
            .expect("the strong span");
        assert!(strong
            .style
            .add_modifier
            .contains(ratatui::style::Modifier::BOLD));
        let code = rows[2]
            .spans
            .iter()
            .find(|span| span.content.as_ref() == "cargo test")
            .expect("the code span");
        assert_eq!(code.style.fg, Some(Color::DarkGray));
    }

    /// A rule is the pane's own line: a reply's `---` paints one `─` row,
    /// exactly as wide as the columns the pane gave the words, in the dim
    /// style the pane paints its layout in — and none of the source line's
    /// characters are painted at all.
    #[test]
    fn a_rule_is_a_dim_pane_wide_line() {
        let message = Message::assistant("before\n\n---\n\nafter");
        let mut rows = Vec::new();
        render_message(
            &mut rows,
            &message,
            None,
            40,
            false,
            Fold::DEFAULT,
            &[],
            Symbols::SYMBOLS,
            &[],
            None,
            None,
            true,
            false,
        );
        let painted = shown(&rows);
        let rule = painted
            .iter()
            .position(|row| row.contains('─'))
            .expect("the rule's row");
        // `mush › ` leads the reply's first row, and every row after it is
        // indented by the mark's own width: the rule is the source line's own
        // row, so what is left of the pane is what it fills.
        assert_eq!(painted[rule], format!("       {}", "─".repeat(33)));
        let ink = rows[rule]
            .spans
            .iter()
            .find(|span| span.content.contains('─'))
            .expect("the rule's run");
        assert_eq!(ink.style.fg, Some(Color::DarkGray));
        assert!(
            !painted.iter().any(|row| row.contains("---")),
            "the source's own characters are scaffolding: {painted:?}"
        );
    }

    /// A quote's bar is dim and the words beside it are not: the `>` a model
    /// wrote is layout, and in a coding tool it reads as a shell redirect.
    #[test]
    fn a_quote_is_a_dim_bar_beside_the_source_of_its_words() {
        let message = Message::assistant("> quoted words\n\n> **bold** and plain");
        let mut rows = Vec::new();
        render_message(
            &mut rows,
            &message,
            None,
            40,
            false,
            Fold::DEFAULT,
            &[],
            Symbols::SYMBOLS,
            &[],
            None,
            None,
            true,
            false,
        );
        let painted = shown(&rows);
        assert_eq!(painted[0], "mush › │ quoted words");
        assert_eq!(painted[2], "       │ bold and plain");
        let bar = rows[0]
            .spans
            .iter()
            .find(|span| span.content.contains('│'))
            .expect("the bar");
        assert_eq!(bar.style.fg, Some(Color::DarkGray));
        let bold = rows[2]
            .spans
            .iter()
            .find(|span| span.content.as_ref() == "bold")
            .expect("the strong span");
        assert!(bold
            .style
            .add_modifier
            .contains(ratatui::style::Modifier::BOLD));
    }

    /// A task item's box paints through the pane in the bullet's accent, and
    /// the box is one column wide where the source's brackets were three.
    #[test]
    fn a_task_item_paints_as_a_box_in_the_bullets_accent() {
        let message = Message::assistant("- [ ] todo\n- [x] done");
        let mut rows = Vec::new();
        render_message(
            &mut rows,
            &message,
            None,
            40,
            false,
            Fold::DEFAULT,
            &[],
            Symbols::SYMBOLS,
            &[],
            None,
            None,
            true,
            false,
        );
        assert_eq!(
            shown(&rows),
            vec![
                "mush › - ☐ todo".to_string(),
                "       - ☑ done".to_string(),
                String::new(),
            ]
        );
        let box_span = rows[0]
            .spans
            .iter()
            .find(|span| span.content.as_ref() == "☐ ")
            .expect("the box");
        assert_eq!(box_span.style.fg, Some(Color::Green));
        assert!(
            !shown(&rows).iter().any(|row| row.contains('[')),
            "the brackets are scaffolding"
        );
    }

    /// Nested emphasis reaches the frame as adjacent spans: the outer style on
    /// the words it holds, the inner style on the run it marks, and the outer
    /// style again after it — one style per span, which is what nesting is on
    /// a terminal.
    #[test]
    fn nested_emphasis_paints_as_adjacent_spans() {
        let message = Message::assistant("**a *b* c**");
        let mut rows = Vec::new();
        render_message(
            &mut rows,
            &message,
            None,
            40,
            false,
            Fold::DEFAULT,
            &[],
            Symbols::SYMBOLS,
            &[],
            None,
            None,
            true,
            false,
        );
        assert_eq!(shown(&rows)[0], "mush › a b c");
        let spans: Vec<(&str, bool, bool)> = rows[0]
            .spans
            .iter()
            .map(|span| {
                let modifier = span.style.add_modifier;
                (
                    span.content.as_ref(),
                    modifier.contains(ratatui::style::Modifier::BOLD),
                    modifier.contains(ratatui::style::Modifier::ITALIC),
                )
            })
            .collect();
        assert_eq!(
            spans,
            vec![
                ("mush › ", false, false),
                ("a ", true, false),
                ("b", false, true),
                (" c", true, false),
            ]
        );
    }

    /// A table reaches the frame the human reads: the header, the separator and
    /// the body are painted as rows of the pane — the separator in the rule's
    /// dim, since it is a line the pane draws and not words — and the reply's
    /// own bytes are left alone. The table is as wide as its content, so the
    /// pane's right margin is left alone too.
    #[test]
    fn a_table_is_painted_through_the_pane() {
        let source = "| name | age |\n| :--- | ---: |\n| ana | 3 |";
        let message = Message::assistant(source);
        let mut rows = Vec::new();
        render_message(
            &mut rows,
            &message,
            None,
            20,
            false,
            Fold::DEFAULT,
            &[],
            Symbols::SYMBOLS,
            &[],
            None,
            None,
            true,
            false,
        );
        assert_eq!(
            shown(&rows),
            vec![
                "mush › name │ age".to_string(),
                "       ─────┼────".to_string(),
                "       ana  │   3".to_string(),
                String::new(),
            ]
        );
        let separator = rows[1]
            .spans
            .iter()
            .find(|span| span.content.contains('─'))
            .expect("the separator");
        assert_eq!(separator.style.fg, Some(Color::DarkGray));
        assert!(
            !shown(&rows).iter().any(|row| row.contains('|')),
            "the source's own pipes are scaffolding: {:?}",
            shown(&rows)
        );
        assert_eq!(
            message.text(),
            source,
            "the transcript keeps the source bytes"
        );

        // And through a real pane, stops and all: the select mode's map is built
        // from the same walk that paints the rows, and a table the map counted
        // wrong would take the frame down there (`mark_rows`'
        // `debug_assert`), so painting one is the check.
        let mut chat = Chat::bare();
        chat.push_message(AgentId::ROOT, Message::assistant(source));
        let painted = shown(&pane_rows(&chat, &pane(AgentId::ROOT), 20, 8));
        assert!(
            painted.iter().any(|row| row.contains('┼')),
            "the separator is painted: {painted:?}"
        );
        assert!(
            painted.iter().any(|row| row.contains("ana")),
            "the body is painted: {painted:?}"
        );

        // And the table the report was read off, through a pane: the short
        // columns stop at their content, so the path is painted whole instead
        // of broken mid-word and the token's column is not a field of blanks.
        // The pane has to be wide enough for the path's 28 columns — at 126
        // the table fills it, the sentence taking everything the others cannot
        // use — and at a narrower one the path breaks by the fair share
        // exactly as `text`' own test pins.
        let source = "| lane | agent | report | hunting for |\n| --- | --- | --- | --- |\n| 3 | #156 | docs/audits/runtime-risks.md | whether the table's cells share the pane's width fairly at every width the pane can have |";
        let mut rows = Vec::new();
        render_message(
            &mut rows,
            &Message::assistant(source),
            None,
            126,
            false,
            Fold::DEFAULT,
            &[],
            Symbols::SYMBOLS,
            &[],
            None,
            None,
            true,
            false,
        );
        let painted = shown(&rows);
        assert!(
            painted
                .iter()
                .any(|row| row.contains("docs/audits/runtime-risks.md")),
            "the path is whole through the pane: {painted:?}"
        );
    }

    /// A tool result is data, not prose: its bytes are what the human copies
    /// out — a diff, a test log, a shell transcript — so the view does not
    /// touch it. A `#` in such a line is a comment, an `*` is a glob and
    /// backticks are quoting; the rows below are byte for byte the rows the
    /// plain wrapper painted before there was a view.
    #[test]
    fn a_tool_result_is_painted_byte_for_byte_as_data() {
        let text =
            "# not a heading\n\n- **not strong** `not code`\n\n[not a link](https://example.com/a)";
        let mut rows = Vec::new();
        render_message(
            &mut rows,
            &Message::tool("call_1", text),
            None,
            60,
            false,
            Fold::DEFAULT,
            &[],
            Symbols::SYMBOLS,
            &[],
            None,
            None,
            true,
            false,
        );
        assert_eq!(
            shown(&rows),
            vec![
                "│ # not a heading".to_string(),
                "│ ".to_string(),
                "│ - **not strong** `not code`".to_string(),
                "│ ".to_string(),
                "│ [not a link](https://example.com/a)".to_string(),
                String::new(),
            ]
        );
    }

    /// Only the model's reply is a document. The human's own message, a child's
    /// brief and mush's own notices keep the plain path byte for byte: a `#` in
    /// them is not a heading and an `*` is not emphasis, because they are lines
    /// somebody said and not prose to be rendered.
    #[test]
    fn only_the_reply_is_read_as_markdown() {
        let source = "# **bold** `code` [link](https://x.dev/a)";

        let mut rows = Vec::new();
        render_message(
            &mut rows,
            &Message::user(source),
            Some(Voice::Human),
            80,
            false,
            Fold::DEFAULT,
            &[],
            Symbols::SYMBOLS,
            &[],
            None,
            None,
            true,
            false,
        );
        assert_eq!(shown(&rows)[0], format!("you › {source}"));

        let mut chat = Chat::bare();
        chat.push_message(AgentId(1), Message::user(source));
        let painted = shown(&pane_rows(&chat, &pane(AgentId(1)), 80, 3));
        assert_eq!(painted[0], format!("brief › {source}"));

        let notice = Notice {
            agent: AgentId::ROOT,
            kind: NoticeKind::Info,
            at: 0,
            count: 1,
            text: source.to_string(),
        };
        assert_eq!(
            shown(&footnote_lines(&notice, 80))[0],
            format!("· {source}")
        );
    }

    /// A rendered reply is a view and not a layout change: at every width the
    /// pane paints no row wider than itself, and every word of the reply is
    /// still there. A CJK glyph is two columns and a URL has no space to break
    /// at, and both are where a naive render pushes past the edge.
    #[test]
    fn a_markdown_reply_never_paints_past_the_pane() {
        let text = "# 見出し\n\n- **項目** one two\n\nsee [the docs](https://example.com/a/very/long/path/that/never/breaks/anywhere)\n\n```\nlet x = 1; // 日本語\n```\n\n**strong** tail";
        let message = Message::assistant(text);
        for width in [10usize, 12, 14, 20, 33, 40, 80] {
            let mut rows = Vec::new();
            render_message(
                &mut rows,
                &message,
                None,
                width,
                false,
                Fold::DEFAULT,
                &[],
                Symbols::SYMBOLS,
                &[],
                None,
                None,
                true,
                false,
            );
            let painted = shown(&rows);
            for row in &painted {
                assert!(
                    UnicodeWidthStr::width(row.as_str()) <= width,
                    "a {width}-column pane painted {}: {row:?}",
                    UnicodeWidthStr::width(row.as_str())
                );
            }
            // The view's margins on a wrapped row are layout: the mark's own
            // columns on a continuation of the voice, and a list item's
            // marker width on a continuation of the item ([`wrap_block`]).
            // Trim each row's leading layout so the check reads the reply's
            // words rather than the columns the pane hangs them in.
            let flat: String = painted
                .iter()
                .map(|row| row.trim_start())
                .collect::<Vec<_>>()
                .concat();
            assert!(
                flat.contains("見出し"),
                "the heading's words stay at {width}: {painted:?}"
            );
            assert!(
                flat.contains("項目"),
                "the item's words stay at {width}: {painted:?}"
            );
            assert!(
                flat.contains("https://example.com/a/very/long/path/that/never/breaks/anywhere"),
                "the URL is never dropped at {width}: {painted:?}"
            );
            assert!(
                !painted
                    .iter()
                    .any(|row| row.contains("**") || row.contains("```")),
                "no marker survives the view at {width}: {painted:?}"
            );
        }
    }

    /// The human's ask: a child's or a job's report arriving in the parent's
    /// conversation folds like a command's result, through the one [`Fold`] —
    /// at most its number of rows, the `…` row saying how much is hidden — and
    /// the select mode still hands out the report's own bytes. The chat asks for
    /// the shown view (`Ctrl-O`): the launch compact log keeps one row of the
    /// report, which is not the fold this test is about.
    ///
    /// Before this, a report was a `user`-role line painted by `mark_rows`,
    /// which has no cap at all: the 25-line report below painted 26 rows,
    /// where the same text as a tool result painted ten (eight rows, the `…`,
    /// the blank).
    #[test]
    fn a_childs_report_folds_like_a_commands_result() {
        let report = (0..25)
            .map(|n| format!("#1 done: line {n} of the report"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut chat = Chat::bare();
        chat.set_output(true);
        chat.push_message(AgentId::ROOT, Message::mush(report.clone()));

        // The fold's own shape: the head's three rows, the `…` standing for
        // the eighteen in the middle, and the block's last four. The pane trims
        // the blank that closes the message when the transcript ends there.
        let n = |at: usize| format!("#1 done: line {at} of the report");
        assert_eq!(
            shown(&pane_rows(&chat, &pane(AgentId::ROOT), 60, 20)),
            vec![
                format!("· {}", n(0)),
                format!("  {}", n(1)),
                format!("  {}", n(2)),
                "  … 18 lines …".to_string(),
                format!("  {}", n(21)),
                format!("  {}", n(22)),
                format!("  {}", n(23)),
                format!("  {}", n(24)),
            ],
            "the report folds like a result"
        );

        // The cap is the pane's; the copy's is the text. `Ctrl-Y`'s `Enter`
        // still hands out every byte of the report, the folded lines included.
        chat.start_select(AgentId::ROOT);
        chat.select_apply(AgentId::ROOT, SelectKey::Extend(-3 * keys::PAGE));
        let copied = chat
            .select_apply(AgentId::ROOT, SelectKey::Copy)
            .expect("Enter copies");
        assert_eq!(copied.text, report, "the report's own bytes, folded or not");
        assert_eq!(
            copied.line,
            format!("copied 25 lines from your message — {} bytes", report.len())
        );
    }

    /// The human's item 5: a *read's* payload wears the file's own line
    /// numbers — `1408: alpha` — and only where the pane can prove the payload
    /// is a run of the file's lines. The window is
    /// the call's own `offset`, and the rules for saying nothing are the ones
    /// that matter, because a number that is wrong is worse than no number at
    /// all: an unbounded read is answered by the whole file *or* by its outline
    /// (two answers that look alike on the pane), a picture's label, an empty
    /// file and a failure are none of them the file's first line, and the
    /// trailer mush appends wears the number column's blank, because a number
    /// on mush's own sentence would be a number on the wrong thing.
    #[test]
    fn a_reads_payload_wears_its_files_own_line_numbers() {
        // One windowed read, `offset: 1408`, answered with three lines and the
        // trailer mush adds when the window was not the file's end.
        let body = "alpha\nbeta\ngamma\n\
                    [mush: lines 1408–1410 of 9000 — read on with offset=1411]";
        let mut chat = Chat::bare();
        chat.set_output(true);
        let read = |chat: &mut Chat, id: &str, arguments: &str, text: &str| {
            chat.push_message(
                AgentId::ROOT,
                Message {
                    tool_calls: Some(vec![tool_call(id, "read_file", arguments)]),
                    ..Message::assistant("")
                },
            );
            chat.push_message(AgentId::ROOT, Message::tool(id, text.to_string()));
        };
        let numbered = |rows: &[String]| rows.iter().any(|row| row.starts_with("│ 1408: "));

        read(
            &mut chat,
            "c1",
            r#"{"path":"text.rs","offset":1408,"limit":3}"#,
            body,
        );
        let rows = shown(&pane_rows(&chat, &pane(AgentId::ROOT), 80, 12));
        let at = rows
            .iter()
            .position(|row| row.starts_with("│ 1408: "))
            .expect("the window's first numbered row");
        assert_eq!(
            rows[at..at + 4].to_vec(),
            vec![
                "│ 1408: alpha".to_string(),
                "│ 1409: beta".to_string(),
                "│ 1410: gamma".to_string(),
                "│       [mush: lines 1408–1410 of 9000 — read on with offset=1411]".to_string(),
            ],
            "the file's own numbers, and mush's sentence hanging under none: {rows:?}"
        );

        // The refusals, each the same call shape as the one above: no window
        // named, a picture, an empty file, a failure. The first is the one a
        // reader has to trust most — the outline answer *is* lines of text, and
        // only the call's own arguments say it is not the file's window.
        let outline = format!(
            "text.rs — 12 definitions; textual, many languages, best-effort — not a compiler's \
             answer ({})",
            "1 of 12 rows shown"
        );
        for (id, arguments, text) in [
            ("c2", r#"{"path":"text.rs"}"#, body),
            (
                "c3",
                r#"{"path":"shots/x.png","offset":1}"#,
                "read shots/x.png — a png image, 4198 bytes",
            ),
            (
                "c4",
                r#"{"path":"empty.rs","offset":1}"#,
                "empty.rs is empty",
            ),
            (
                "c5",
                r#"{"path":"text.rs","offset":1408}"#,
                "error: text.rs is outside the workspace",
            ),
            ("c6", r#"{"path":"text.rs"}"#, outline.as_str()),
        ] {
            let mut chat = Chat::bare();
            chat.set_output(true);
            read(&mut chat, id, arguments, text);
            let rows = shown(&pane_rows(&chat, &pane(AgentId::ROOT), 80, 12));
            assert!(
                !numbered(&rows),
                "{arguments} must not be numbered: {rows:?}"
            );
        }
    }

    /// The human's item 6: a call still in flight says how long it has been
    /// running, on its own row — `❯ cargo test → … 12s` — off the clock the
    /// tree's own activity row reads, so the two cannot disagree about the call
    /// they are both describing. The clock is the tree's, handed to the pane on
    /// every agent event (`App::on_agent`), and the age is a *view* of it:
    /// nothing running means no clock, which means no age — the tick owes a
    /// frame only while something runs, so a row that carried one anyway would
    /// be a stale number on a still pane.
    #[test]
    fn a_call_in_flight_shows_how_long_it_has_run() {
        let mut chat = Chat::bare();
        chat.set_output(true);
        chat.push_message(
            AgentId::ROOT,
            Message {
                tool_calls: Some(vec![tool_call(
                    "c1",
                    "shell",
                    r#"{"command":"cargo test"}"#,
                )]),
                ..Message::assistant("")
            },
        );
        let pane = pane(AgentId::ROOT);
        assert_eq!(
            shown(&pane_rows(&chat, &pane, 60, 4)),
            vec!["❯ cargo test".to_string()],
            "a still tree means a row with no age at all"
        );

        chat.set_call_clock(
            AgentId::ROOT,
            Some(Instant::now() - Duration::from_secs(12)),
        );
        assert_eq!(
            shown(&pane_rows(&chat, &pane, 60, 4))[0],
            grid_row("❯ cargo test", "… 12s", 60),
            "the clock the tree keeps is read on the call's own row"
        );

        // The result lands and the clock goes with it — one reading of "is this
        // call still running", not two: the row is the outcome's own, and a
        // landed call carries no age.
        chat.push_message(AgentId::ROOT, Message::tool("c1", "ok\n[exit 0 after 5s]"));
        chat.set_call_clock(AgentId::ROOT, None);
        let rows = shown(&pane_rows(&chat, &pane, 60, 6));
        assert_eq!(
            rows[0],
            split_row("❯ cargo test", "5s", "1L 2B", 60),
            "the result speaks for the call: {rows:?}"
        );
        assert!(
            !rows.iter().any(|row| row.contains('…')),
            "and no age is left on the pane: {rows:?}"
        );
    }

    /// Every multi-line block a pane writes goes through the fold, each kind
    /// with its own number: a tool result, mush's own line about a child or a
    /// job, and the brief a child's pane opens with to eight rows; the
    /// reasoning to its own slot, which is `usize::MAX` — shown whole, because
    /// that is the text the human pressed `Ctrl-T` to read, and folded the day
    /// a setting lowers the number.
    ///
    /// A new kind is a compile-time question, not a silent omission: [`Kind`]'s
    /// table is exactly [`Kind::COUNT`] long and [`Kind::slot`] is a `match`
    /// with no wildcard, so a variant added without a number stops the crate
    /// from building.
    #[test]
    fn every_multi_line_block_the_pane_writes_goes_through_the_fold() {
        let many = (0..25)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let fold = Fold::DEFAULT;
        for kind in [Kind::Result, Kind::Mush, Kind::Brief] {
            assert_eq!(fold.shown(kind, &many), 8, "{kind:?}");
        }
        assert_eq!(
            fold.shown(Kind::Reasoning, &many),
            usize::MAX,
            "a thought is shown whole until a setting says otherwise"
        );

        // The result, the report and the brief each paint the fold's eight
        // rows — three head rows, the `…` and four tail rows — and the blank
        // after them, whatever their mark.
        let result = message_rows(&Message::tool("call_1", &many), None, 60, true);
        let report = message_rows(&Message::user(&many), Some(Voice::Mush), 60, true);
        let brief = message_rows(&Message::user(&many), Some(Voice::Brief), 60, true);
        for painted in [&result, &report, &brief] {
            let rows = shown(painted);
            assert_eq!(rows.len(), 9, "the fold's eight and the blank: {rows:?}");
            assert!(
                rows[0].ends_with("line 0"),
                "the head starts at the block's own top: {rows:?}"
            );
            assert!(rows[2].ends_with("line 2"), "three head rows: {rows:?}");
            assert!(
                rows[3].ends_with("… 18 lines …"),
                "the elision row names the hidden middle: {rows:?}"
            );
            assert!(
                rows[4].ends_with("line 21"),
                "and the tail starts four lines from the end: {rows:?}"
            );
            assert!(
                rows[7].ends_with("line 24"),
                "down to the block's own last line: {rows:?}"
            );
            assert_eq!(rows[8], "", "and the blank closes the message");
        }
        assert_eq!(shown(&result)[0], "│ line 0", "the result's own gutter");
        assert_eq!(shown(&result)[1], "│ line 1", "on every row of the block");
        assert_eq!(shown(&report)[0], "· line 0", "mush's own mark");
        assert_eq!(shown(&brief)[0], "brief › line 0", "the brief's mark");

        // The reasoning is whole today — every row, no `…`...
        let thought = thinking("", &many);
        let whole = message_rows(&thought, None, 60, true);
        assert_eq!(shown(&whole).len(), 26, "25 rows and the blank");
        assert!(
            !shown(&whole).iter().any(|row| row.contains('…')),
            "nothing is elided: {:?}",
            shown(&whole)
        );
        // ...and the slot is real: a lower number folds it like any other block.
        let folded = message_rows_under(&thought, None, 60, true, fold.with(Kind::Reasoning, 3));
        assert_eq!(
            shown(&folded),
            vec![
                "  ⋯ line 0".to_string(),
                "    line 1".to_string(),
                "    line 2".to_string(),
                "    … +22 more lines".to_string(),
                String::new(),
            ]
        );
    }

    /// A block that reports a failure is kept even where the fold would hide
    /// it: the foot's cap already refuses to drop the failure row ("the failure
    /// is never the line the cap gives up"), and the fold holds the same rule —
    /// it lives on [`Fold`], not in an arm, so the `Ctrl-O` view's no-rows
    /// state still paints the `! error: …` result's own row and the
    /// `#1 failed: …` report's first row.
    ///
    /// And a `0`-rows kind paints nothing else, not even the `…`: the elision
    /// row is part of *showing* a block — it stands for the tail behind a head
    /// the fold painted — so a `…` there would count the very lines the human
    /// asked the pane not to show.
    #[test]
    fn a_failure_is_never_what_the_fold_gives_up() {
        let zero = Fold::DEFAULT.with(Kind::Result, 0).with(Kind::Mush, 0);

        // A failed result: the failure row stays — the fold never gives it up —
        // and in the compact log nothing follows a result's row, so no blank
        // closes it (the block's own rule: [`render_message`]'s `"tool"` arm).
        let failed = "error: the call was refused\nthe log line one\nthe log line two";
        let rows = shown(&message_rows_under(
            &Message::tool("call_1", failed),
            None,
            60,
            true,
            zero,
        ));
        assert_eq!(rows, vec!["! error: the call was refused".to_string()]);

        // The same text as a *success* paints nothing at all at 0 — not even
        // the blank, because a message with no rows of its own has nothing to
        // close (rule 1 of the closing blank).
        let ok = "wrote three lines\nthe log line one\nthe log line two";
        let rows = shown(&message_rows_under(
            &Message::tool("call_1", ok),
            None,
            60,
            true,
            zero,
        ));
        assert!(
            rows.is_empty(),
            "nothing painted, not even a blank: {rows:?}"
        );

        // And a child's failed report, painted through the pane the human
        // reads: the fold rides on `Chat`, so this is the whole road. The chat
        // asks for the shown view, or the launch compact log would paint the
        // report's one row from its own numbers and not the zero this is about.
        let mut chat = Chat::bare();
        chat.set_output(true);
        chat.fold = zero;
        chat.push_message(
            AgentId::ROOT,
            Message::mush("#1 failed: no route to the endpoint\nthe run's own log"),
        );
        assert_eq!(
            shown(&pane_rows(&chat, &pane(AgentId::ROOT), 60, 8)),
            vec!["· #1 failed: no route to the endpoint".to_string()]
        );
    }

    /// The two blocks the fold never touches, whatever it says: the human's own
    /// lines, because their words are theirs however long, and the model's
    /// reply, because it is the conversation's own text. A `0`-rows setting for
    /// every other kind leaves both whole.
    #[test]
    fn the_humans_lines_and_the_reply_are_never_folded() {
        let many = (0..25)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let zero = Fold::DEFAULT
            .with(Kind::Result, 0)
            .with(Kind::Mush, 0)
            .with(Kind::Brief, 0)
            .with(Kind::Reasoning, 0);

        let human = message_rows_under(&Message::user(&many), Some(Voice::Human), 60, true, zero);
        assert_eq!(
            shown(&human).len(),
            26,
            "the human's 25 lines and the blank, in full"
        );
        assert_eq!(shown(&human)[0], "you › line 0");

        let reply = message_rows_under(&Message::assistant(&many), None, 60, true, zero);
        assert_eq!(
            shown(&reply).len(),
            26,
            "the reply's 25 lines and the blank, in full"
        );
        assert_eq!(shown(&reply)[0], "mush › line 0");
    }

    /// `Ctrl-O` hides the output rows — a tool's result and mush's own
    /// report about a child — and leaves every other row exactly where it was.
    /// The assistant's turn keeps its call's own row — the mark that names the
    /// tool and the ask it made — so the human can still see that a call
    /// happened, and there is no `…` left behind counting what the pane no
    /// longer shows. The same key brings the same rows back. The chat asks for
    /// the shown view first: the compact log is what a fresh chat opens in, and
    /// this test is about the toggle.
    #[test]
    fn ctrl_o_hides_and_shows_command_output() {
        let mut chat = Chat::bare();
        chat.set_output(true);
        chat.push_message(
            AgentId::ROOT,
            Message {
                tool_calls: Some(vec![mush_core::ToolCall {
                    id: "call_1".into(),
                    kind: "function".into(),
                    function: mush_core::FunctionCall {
                        name: "shell".into(),
                        arguments: r#"{"command":"cargo test"}"#.into(),
                    },
                }]),
                ..Message::assistant("running the tests")
            },
        );
        chat.push_message(
            AgentId::ROOT,
            Message::tool(
                "call_1",
                "test result: ok. 3 passed\nthe log line one\nthe log line two\n[exit 0]",
            ),
        );
        chat.push_message(
            AgentId::ROOT,
            Message::mush("#1 done: the parser is written"),
        );
        let pane = pane(AgentId::ROOT);

        let before = shown(&pane_rows(&chat, &pane, 60, 20));
        let before_title = chat.painted(&pane, 60, 20).title;
        assert!(
            before.iter().any(|row| row.contains("test result: ok")),
            "the result is painted in the shown view: {before:?}"
        );
        assert!(
            before.iter().any(|row| row.contains("· #1 done:")),
            "and so is the child's report: {before:?}"
        );

        toggle_output(&mut chat);
        let hidden = shown(&pane_rows(&chat, &pane, 60, 20));
        assert_eq!(
            hidden,
            vec![
                "mush › running the tests".to_string(),
                // The prose closed its own words with the blank, before the
                // call of the same turn.
                String::new(),
                // A clean exit is not news, so the row carries the payload's
                // own measure and no verdict.
                split_row("❯ cargo test", "", "3L 59B", 60),
                "· #1 done: the parser is written".to_string(),
            ],
            "the call's line carries its outcome, the report keeps its whole one \
             line, and the result is not painted"
        );
        assert!(
            !hidden.iter().any(|row| row.contains("test result: ok")),
            "the output rows are gone: {hidden:?}"
        );
        assert!(
            !hidden.iter().any(|row| row.contains('…')),
            "nothing counts the rows the human asked not to see: {hidden:?}"
        );
        assert_eq!(
            chat.painted(&pane, 60, 20).title,
            before_title,
            "and the pane's title claims nothing about a fold: no count, no hint"
        );

        toggle_output(&mut chat);
        assert_eq!(
            shown(&pane_rows(&chat, &pane, 60, 20)),
            before,
            "the second press restores exactly the rows that were there"
        );
    }

    /// One call shape the width matrix sweeps: the tool, the arguments, and the
    /// result the transcript pairs with it — `None` for the call still in
    /// flight.
    struct Shape {
        id: &'static str,
        tool: &'static str,
        args: &'static str,
        result: Option<&'static str>,
    }

    /// The transcript the matrix paints: every shape the layout has to survive,
    /// in the order a turn really meets them — calls in batches, a child's
    /// report between two of them, a prose turn, and one call still in flight
    /// at the end.
    ///
    /// The shapes are deliberately a *set* and not one per view: a pane paints
    /// the same header rows whatever else is on screen, and the matrix proves
    /// it by painting all of them at once.
    fn matrix_chat() -> (Chat, Vec<(&'static str, bool)>) {
        let shapes = vec![
            // A short ask and a short outcome.
            Shape {
                id: "m1",
                tool: "shell",
                args: r#"{"command":"echo hi"}"#,
                result: Some("hi\n[exit 0]"),
            },
            // A chain in a child's checkout: the cwd chip at the head of the
            // ask, and a `;`/`&&` seam a row may end at. Its outcome measures
            // the payload like any other command's.
            Shape {
                id: "m1b",
                tool: "shell",
                args: r#"{"command":"cd .mush/wt/198 && wc -l note.txt && echo in-the-checkout"}"#,
                result: Some("1 note.txt\nin-the-checkout\n[exit 0]"),
            },
            // A heredoc: the script the call's own arguments carry, which the
            // compact log hides and the unfolded view paints under the ask.
            Shape {
                id: "m1c",
                tool: "shell",
                args: r#"{"command":"python3 - <<'PY'\nimport json\nprint(json.dumps({'rows': 12}))\nPY"}"#,
                result: Some("{\"rows\": 12}\n[exit 0]"),
            },
            // A long ask — and one whose output-shaping tail the digest drops.
            Shape {
                id: "m2",
                tool: "shell",
                args: r#"{"command":"seq 1 60 2>&1 | tail -3 | cat"}"#,
                result: Some("57\n58\n59\n60\n[exit 0]"),
            },
            // Details: a listing with children, jobs and a state word each.
            Shape {
                id: "m3",
                tool: "status",
                args: "{}",
                result: Some(
                    "agents:\n#1 ◐ running on mush/1\n#2 ✉ ✓ wrote the lexer\njobs:\n#c1 running 3s · \
                     cargo test",
                ),
            },
            // Details: a window names the file's own size.
            Shape {
                id: "m4",
                tool: "read_file",
                args: r#"{"path":"src/text.rs","offset":5,"limit":3}"#,
                result: Some("one\ntwo\nthree\n[mush: lines 5–7 of 812 — read on with offset=8]"),
            },
            // Details: the declaration sites a usages answer names.
            Shape {
                id: "m5",
                tool: "usages",
                args: r#"{"symbol":"column_widths"}"#,
                result: Some(
                    "usages of `column_widths` — 3 hits in 2 files (textual, word-boundary \
                     matching — not a compiler's answer)\n\ncrates/a.rs — 2 hits; declaration at \
                     12\n  12  fn column_widths() {}\n  40  let column_widths = 1;\n\
                     crates/b.rs — 1 hit\n  9  let column_widths = 2;",
                ),
            },
            // Details: a listing the cap stopped.
            Shape {
                id: "m6",
                tool: "list_files",
                args: r#"{"path":"src"}"#,
                result: Some(
                    "src/a.rs\nsrc/b.rs\n[mush: the first 400 files — list a narrower path to see \
                     the rest]",
                ),
            },
            // A long outcome that carries a `→` of its own, and an ask that is
            // the whole file: the content is painted under the row in the
            // unfolded view, and weighed at the pane's edge in both.
            Shape {
                id: "m7",
                tool: "write_file",
                args: r#"{"path":"src/lex.rs","content":"pub fn one() {}\npub fn two() {}\npub fn three() {}\n"}"#,
                result: Some("wrote src/lex.rs — 41 lines → 3 lines"),
            },
            // An edit whose ask is the replacement: the diff block is the
            // unfolded view's own rows, and the hunks share the pane's edge
            // with the ask's bytes.
            Shape {
                id: "m7b",
                tool: "edit_file",
                args: r#"{"path":"src/lex.rs","edits":[{"old_string":"fn one() {}","new_string":"fn one() -> u8 {}"},{"old_string":"fn two() {}\nfn three() {}","new_string":"fn two_and_three() {}"}]}"#,
                result: Some("edited src/lex.rs — 2 edits"),
            },
            // A spawn, then the wait that answers it, then steering: the three
            // calls a tree is steered with, in sequence.
            Shape {
                id: "m8",
                tool: "spawn_agent",
                args: r#"{"brief":"table layout fixes"}"#,
                result: Some(
                    "spawned agent #188 on mush/188 at 1a2b3c4 · runs until it stops calling tools · \
                     wait returns its summary",
                ),
            },
            Shape {
                id: "m9",
                tool: "wait",
                args: "{}",
                result: Some("#188 done: the table is laid out"),
            },
            // A long outcome, and a refusal: the two the outcome column has to
            // cut.
            Shape {
                id: "m10",
                tool: "control",
                args: r#"{"id":"999","action":"stop"}"#,
                result: Some("error: no such child agent #999 — status lists yours"),
            },
            Shape {
                id: "m11",
                tool: "shell",
                args: r#"{"command":"exit 3"}"#,
                result: Some("[exit 3]"),
            },
            Shape {
                id: "m12",
                tool: "read_file",
                args: r#"{"path":"nope.txt"}"#,
                result: Some("error: reading nope.txt: No such file or directory (os error 2)"),
            },
            // The call still in flight: no result message, no arrow.
            Shape {
                id: "m13",
                tool: "wait",
                args: "{}",
                result: None,
            },
        ];
        let batch = |text: &str, shapes: &[&Shape]| Message {
            tool_calls: Some(
                shapes
                    .iter()
                    .map(|shape| tool_call(shape.id, shape.tool, shape.args))
                    .collect(),
            ),
            ..Message::assistant(text)
        };
        let (first, rest) = shapes.split_at(7);
        let first: Vec<&Shape> = first.iter().collect();
        let rest: Vec<&Shape> = rest.iter().collect();
        let mut chat = Chat::bare();
        chat.push_message(AgentId::ROOT, batch("", &first));
        for shape in &first {
            if let Some(result) = shape.result {
                chat.push_message(AgentId::ROOT, Message::tool(shape.id, result));
            }
        }
        // A child's report lands between the two batches: a report row between
        // two calls, which is no call's row and must not disturb their grid.
        chat.push_message(
            AgentId::ROOT,
            Message::mush("#188 done: wrote the deep thing"),
        );
        // And the turn that follows says words before it calls: prose between
        // two calls.
        chat.push_message(
            AgentId::ROOT,
            batch("the report landed — the tree is next", &rest),
        );
        for shape in &rest {
            if let Some(result) = shape.result {
                chat.push_message(AgentId::ROOT, Message::tool(shape.id, result));
            }
        }
        let calls = shapes
            .iter()
            .map(|shape| (shape.tool, shape.result.is_some()))
            .collect();
        (chat, calls)
    }

    /// Whether a painted row carries the grid's own arrow: a `→ ` at exactly
    /// [`call_grid::Grid`]'s outcome column. An ask or an outcome may hold a
    /// `→` of its own (`1408→1530`, `41 lines → 3 lines`) — those are text, and
    /// this is the column the layout wrote.
    fn has_grid_arrow(row: &str, width: usize) -> bool {
        grid_arrow_at(row, width).is_some()
    }

    /// Whether a row wears `head` as its **own** mark: at the row's first
    /// column, or behind the cwd chip a command's row leads with. The walk below
    /// is textual, and a block's own content can hold a mark's letters — the
    /// ascii rung's `+ ` spawn mark stands inside a diff block's `│ + line` — so
    /// the mark is looked for where a call's own row wears it and nowhere else:
    /// under the gutter (`│ `) is another call's content, never its ask.
    fn wears_mark(row: &str, head: &str) -> bool {
        if row.starts_with(head) {
            return true;
        }
        row.strip_prefix('[')
            .and_then(|rest| rest.split_once("] "))
            .is_some_and(|(_, rest)| rest.starts_with(head))
    }

    /// Where the grid's own arrow stands on a row, in bytes ([`has_grid_arrow`]):
    /// the cut the two views are compared from.
    fn grid_arrow_at(row: &str, width: usize) -> Option<usize> {
        let arrow_x = call_grid::Grid::of(width).arrow_x();
        row.char_indices().find_map(|(at, _)| {
            (row[at..].starts_with("→ ") && UnicodeWidthStr::width(&row[..at]) == arrow_x)
                .then_some(at)
        })
    }

    /// The invariants one pane's rows must hold at one width, for one view:
    /// nothing wider than the pane; every settled call's `→` on its own row at
    /// the grid's column; no outcome dropped; the ask never separated from its
    /// outcome; and the block's shape exactly where the view and the ask floor
    /// say it is.
    ///
    /// What it returns is each settled call's **outcome box** — its arrow row
    /// from the arrow on — so the two views can be compared on exactly what they
    /// share ([`the_call_grid_matrix`]): the verdict's column and the measure's
    /// edge, which an ask that grew rows may not move.
    ///
    /// The arrow's row is the **last row of the ask**: the compact log's own row
    /// (or the row under it where the pane stacks the outcome), and the row an
    /// unfolded ask's wrapping ends in. The ask's continuation rows hang under
    /// the mark ([`call_grid::AskRows::Many`]), which is what the walk below
    /// checks on its way to the arrow.
    fn check_matrix(
        rows: &[String],
        width: usize,
        calls: &[(&str, bool)],
        view: &str,
        symbols: Symbols,
    ) -> Vec<String> {
        let grid = call_grid::Grid::of(width);
        for row in rows {
            assert!(
                UnicodeWidthStr::width(row.as_str()) <= width,
                "{view} at {width}: {row:?} is wider than the pane"
            );
        }
        let mut boxes = Vec::new();
        let mut from = 0;
        for (tool, settled) in calls {
            // The head is the mark alone: the mark *is* the tool's name
            // ([`crate::app::symbols`]), so a call's identity on the row is its
            // mark and the ask behind it. The walk below is ordered, so two
            // calls of one tool never read each other's row.
            let head = symbols.mark(tool).to_string();
            let ask = rows[from..]
                .iter()
                .position(|row| wears_mark(row, &head))
                .map(|at| from + at)
                .unwrap_or_else(|| panic!("{view} at {width}: no row for {tool}: {rows:?}"));
            if *settled {
                // The arrow that belongs to *this* call: the first one on or
                // after its ask row, and only ever on that row or a row of its
                // own ask's wrapping.
                let arrow = rows[ask..]
                    .iter()
                    .position(|row| has_grid_arrow(row, width))
                    .map(|at| ask + at)
                    .unwrap_or_else(|| panic!("{view} at {width}: {tool} lost its outcome"));
                if view == "compact" {
                    let expected = if grid.stacked() { ask + 1 } else { ask };
                    assert_eq!(
                        arrow, expected,
                        "{view} at {width}: {tool}'s block shape: {rows:?}"
                    );
                } else {
                    // The unfolded ask: every row between the mark and the
                    // arrow is the same call's ask, hanging under the mark — so
                    // the arrow is the ask's own last row, and no other call's
                    // identity stands inside this call's block.
                    let hang = " ".repeat(UnicodeWidthStr::width(head.as_str()));
                    // The rows strictly between: nothing at all where the ask
                    // is one row ([`arrow`] is the ask's own last row).
                    for row in rows[(ask + 1).min(arrow)..arrow].iter() {
                        assert!(
                            row.starts_with(&hang),
                            "{view} at {width}: {tool}'s ask wraps under its mark: {row:?}"
                        );
                        assert!(
                            !wears_mark(row, &head),
                            "{view} at {width}: {tool}'s block holds another call: {row:?}"
                        );
                    }
                }
                // The outcome box: the arrow row from the arrow on. Its own
                // columns are the pane's, and the ask's rows above it are the
                // ask's own business ([`the_call_grid_matrix`] compares the two
                // views on the box alone).
                let arrow_at =
                    grid_arrow_at(&rows[arrow], width).expect("the arrow is the grid's own");
                boxes.push(rows[arrow][arrow_at..].to_string());
                from = arrow + 1;
            } else {
                assert!(
                    !has_grid_arrow(&rows[ask], width),
                    "{view} at {width}: {tool} is in flight and paints no arrow: {rows:?}"
                );
                from = ask + 1;
            }
        }
        boxes
    }

    /// The width matrix: **every pane from 20 to 200 columns** against one
    /// transcript that carries every call shape — a short ask with a short
    /// outcome, a long ask, a long outcome, an ask with no result yet, a
    /// failure, a refusal, calls with details, a call whose outcome cannot fit,
    /// a `spawn_agent`/`wait`/`control` sequence, the two writers whose ask is
    /// the text itself (a diff block and a whole content), a report row between
    /// two calls and a prose turn between two of them.
    ///
    /// It asserts, at every width and in both views: no painted row is wider
    /// than the pane; every call's `→` stands at the same column — the grid's
    /// own — in every message and in both views; the ask never separated from
    /// its outcome, which stands on the last row of the ask's own block; no
    /// outcome dropped; the outcome box the *same* in both views; the two-row
    /// block exactly where the ask floor says it must; and the script a heredoc
    /// carries in the unfolded view alone. **Both glyph rungs are swept**:
    /// the layout is arithmetic on the mark's measured width, so the ascii
    /// marks must not be a ragged second case.
    ///
    /// To *read* the matrix, print it — one screenful per width, both views and
    /// both rungs:
    ///
    /// ```text
    /// cargo test -p mush the_call_grid_matrix -- --nocapture --test-threads=1
    /// ```
    #[test]
    fn the_call_grid_matrix() {
        let pane = pane(AgentId::ROOT);
        let mut printed = String::new();
        for symbols in [Symbols::SYMBOLS, Symbols::ASCII] {
            let (mut chat, calls) = matrix_chat();
            chat.set_symbols(symbols);
            // The matrix reads both views and starts with the shown one; a fresh
            // chat opens in the compact log, so ask for it.
            chat.set_output(true);
            for width in 20..=200 {
                let shown_rows = shown(&pane_rows(&chat, &pane, width, 400));
                let shown_boxes = check_matrix(&shown_rows, width, &calls, "shown", symbols);
                toggle_output(&mut chat);
                let compact_rows = shown(&pane_rows(&chat, &pane, width, 400));
                let compact_boxes = check_matrix(&compact_rows, width, &calls, "compact", symbols);
                // The outcome box is the *same* in both views: `Ctrl-O` folds
                // the ask back to one row, hides the details and the payload,
                // and moves neither the verdict's column nor the measure's
                // edge.
                assert_eq!(
                    shown_boxes, compact_boxes,
                    "the same columns in both views at {width}"
                );
                // The script a heredoc carries is the unfolded view's own row:
                // the compact log's one row per call is the whole design. The
                // token is the block's own first word, because a narrow pane
                // cuts the rest of the saying off (`│ script 2L · input…`).
                assert!(
                    compact_rows.iter().all(|row| !row.contains("script")),
                    "the compact log paints no script at {width}"
                );
                assert!(
                    shown_rows.iter().any(|row| row.contains("script")),
                    "the unfolded view paints the script at {width}: {shown_rows:#?}"
                );
                // The writers' own blocks are the same rule: the compact log
                // paints the header alone, and the diff and the content stand
                // in the unfolded view.
                for (token, saying) in [("diff ", "the diff"), ("write ", "the content")] {
                    assert!(
                        compact_rows.iter().all(|row| !row.contains(token)),
                        "the compact log paints no {saying} at {width}"
                    );
                    assert!(
                        shown_rows.iter().any(|row| row.contains(token)),
                        "the unfolded view paints {saying} at {width}: {shown_rows:#?}"
                    );
                }
                let rung = symbols.rung().word();
                printed.push_str(&format!("\n===== {width} columns · {rung} · shown =====\n"));
                printed.push_str(&shown_rows.join("\n"));
                printed.push_str(&format!(
                    "\n===== {width} columns · {rung} · compact =====\n"
                ));
                printed.push_str(&compact_rows.join("\n"));
                toggle_output(&mut chat);
            }
        }
        println!("{printed}");
    }

    /// One tool call as the transcript stores it: the id is what pairs it with
    /// its result.
    fn tool_call(id: &str, name: &str, arguments: &str) -> mush_core::ToolCall {
        mush_core::ToolCall {
            id: id.into(),
            kind: "function".into(),
            function: mush_core::FunctionCall {
                name: name.into(),
                arguments: arguments.into(),
            },
        }
    }

    /// The transcript the human drew the compact log from: a turn of nine tool
    /// calls with the results the transcript pairs with them, then the failure
    /// row the fold never gives up, a report, another agent's words, the
    /// human's own words and the model's reply.
    ///
    /// The two readings of the same conversation are pinned in the two tests
    /// below: this function is the transcript, and the tests are the views.
    fn drawn_transcript() -> Chat {
        let mut chat = Chat::bare();
        let calls = vec![
            tool_call("c1", "status", "{}"),
            tool_call(
                "c2",
                "read_file",
                r#"{"path":"text.rs","offset":1408,"limit":123}"#,
            ),
            tool_call("c3", "usages", r#"{"symbol":"column_widths"}"#),
            tool_call(
                "c4",
                "edit_file",
                r#"{"path":"text.rs","edits":[{},{},{}]}"#,
            ),
            tool_call("c5", "shell", r#"{"command":"cargo test -p mush-core"}"#),
            tool_call("c6", "shell", r#"{"command":"cargo clippy --all-targets"}"#),
            tool_call("c7", "spawn_agent", r#"{"brief":"table layout fixes"}"#),
            tool_call("c8", "wait", "{}"),
            tool_call("c9", "wait", "{}"),
            tool_call("c10", "control", r#"{"id":"9","action":"stop"}"#),
        ];
        chat.push_message(
            AgentId::ROOT,
            Message {
                tool_calls: Some(calls),
                ..Message::assistant("")
            },
        );
        // The read's window: 123 lines of 34 bytes each, so the payload weighs
        // a shade over 4 KB — the size clause is the pane's own spelling.
        let window: String = (0..123)
            .map(|n| format!("line {n:03} in the table's own column\n"))
            .collect();
        let window = window.trim_end();
        let read = format!("{window}\n[mush: lines 1408–1530 of 9000 — read on with offset=1531]");
        let usages = "usages of `column_widths` — 7 hits in 3 files (textual, word-boundary \
                      matching — not a compiler's answer)\n\ncrates/a.rs — 3 hits; declaration at \
                      12\n  12  fn column_widths() -> usize {\n  40  let column_widths = 1;\n  \
                      41  let column_widths = 2;\ncrates/b.rs — 2 hits; declaration at 3\n  3  \
                      pub const column_widths: usize = 80;\n  9  let column_widths = 3;\n\
                      crates/c.rs — 2 hits\n  1  let column_widths = 4;\n  7  let column_widths \
                      = 5;";
        let cargo: String = (0..41)
            .map(|n| format!("test {n} ... ok"))
            .collect::<Vec<_>>()
            .join("\n");
        let results =
            vec![
            (
                "c1",
                "agents:\n#1 ◐ running on mush/1\n#2 ✉ ✓ wrote the lexer\njobs:\n#c1 running 3s \
                 · cargo test"
                    .to_string(),
            ),
            ("c2", read),
            ("c3", usages.to_string()),
            ("c4", "edited text.rs — 3 edits".to_string()),
            ("c5", format!("{cargo}\n[exit 0 after 5s]")),
            ("c6", "[exit 101]".to_string()),
            (
                "c7",
                "spawned agent #185 on mush/185 at 1a2b3c4 · runs until it stops calling tools · \
                 wait returns its summary"
                    .to_string(),
            ),
            ("c8", "#185 done: the table is laid out".to_string()),
            (
                "c9",
                "interrupted — the human wrote to you while you waited; it is in your transcript. \
                 Answer it; your work is still running. use wait again when you need it."
                    .to_string(),
            ),
            ("c10", "error: no such child agent #9 — status lists yours".to_string()),
        ];
        for (id, text) in results {
            chat.push_message(AgentId::ROOT, Message::tool(id, text));
        }
        chat.push_message(
            AgentId::ROOT,
            Message::mush("#185 done: the table is laid out"),
        );
        // Another agent's words arriving unasked: a parent's steering, which is
        // the same one-row block a child's brief is.
        chat.push_message(AgentId::ROOT, Message::user("keep the table whole"));
        say(&mut chat, AgentId::ROOT, "make the tree show every state");
        chat.push_message(
            AgentId::ROOT,
            Message::assistant("Every mark is on a row above."),
        );
        chat
    }

    /// The compact log the human drew: **one row per tool call** — what it
    /// asked and, on the pane's own grid, what came back — a report and another
    /// agent's words at one row each, the failure row the fold never gives up,
    /// and the human's own words and the model's reply whole. There is no blank
    /// between the call rows (a command-only turn is one dense list), and a blank
    /// after each block that spoke, because the only prose left is what was
    /// spoken.
    #[test]
    fn the_compact_log_is_one_row_per_tool_call() {
        // No toggle: a fresh chat opens in the compact log, which is the view
        // this test pins.
        let chat = drawn_transcript();
        let pane = pane(AgentId::ROOT);
        let rows = shown(&pane_rows(&chat, &pane, 88, 60));
        // Every call's arrow stands at the same column — the pane's own outcome
        // column, [`call_grid::Grid::arrow_x`] — in this message and in every
        // other: that is what makes the log a column of arrows rather than the
        // ragged, edge-aligned run it used to be.
        let arrow_x = call_grid::Grid::of(88).arrow_x();
        for row in &rows {
            // Every row that carries a call's arrow has it at the grid's own
            // column — in this message and in every other. A `→` of the ask
            // itself (`read_file text.rs 1408→1530`) is text and not the arrow;
            // the grid's is the one with a space after it, at the fixed column.
            if !row.contains("→ ") {
                continue;
            }
            let at = row.char_indices().any(|(at, _)| {
                row[at..].starts_with("→ ") && UnicodeWidthStr::width(&row[..at]) == arrow_x
            });
            assert!(at, "the arrow is at the grid's column: {row:?}");
        }
        assert_eq!(
            rows,
            vec![
                grid_row("◐", "2 agents · 1 job · 1 unread", 88),
                // A read answers with its payload's own measure and no news: the
                // arrow is the column's mark, and the pair stands split because
                // this pane's box holds both whole.
                split_row("▤ text.rs 1408→1530", "", "123L/9000L 4KB", 88),
                grid_row("↥ \"column_widths\"", "7 hits in 3 files", 88),
                grid_row("± text.rs", "3 hunks", 88),
                split_row("❯ cargo test -p mush-core", "5s", "41L 604B", 88),
                grid_row("❯ cargo clippy --all-targets", "exit 101", 88),
                grid_row("↳ table layout fixes", "#185 on mush/185", 88),
                grid_row("⧗", "#185 done", 88),
                grid_row("⧗", "user spoke", 88),
                // The failure's own `! error: …` row is painted under the call,
                // so the verdict says the one word and not the sentence twice.
                grid_row("⇄ #9 stop", "error", 88),
                // The failure row the fold never gives up: the result's one row,
                // with no blank under it — a blank there would stand inside the
                // call's own block.
                "! error: no such child agent #9 — status lists yours".to_string(),
                // A report and another agent's words, one row each, whole.
                "· #185 done: the table is laid out".to_string(),
                String::new(),
                "parent › keep the table whole".to_string(),
                String::new(),
                // The human's own words and the model's reply: the only prose
                // left, and the only rows that keep their blank.
                "you › make the tree show every state".to_string(),
                String::new(),
                "mush › Every mark is on a row above.".to_string(),
            ],
            "the compact log, one row per call: {rows:#?}"
        );
        // Nothing of a result's own payload is painted, and no row counts what
        // the human asked not to read: the failure row is the one exception. A
        // `…` inside a call's own header is a *column* cut — the grid's ask and
        // outcome are cut to their columns — and not an elision standing for
        // rows: the fold's elision row is `… +N more lines`.
        assert!(
            !rows.iter().any(|row| row.contains("test 3 ... ok")),
            "the command's output is not painted: {rows:?}"
        );
        assert!(
            !rows.iter().any(|row| row.contains("… +")),
            "no row stands for the rows the compact log does not paint: {rows:?}"
        );
        // The prose keeps its blank and the call rows do not: three blanks, one
        // per message that spoke, and none between the call lines or under a
        // call's own result.
        assert_eq!(
            rows.iter().filter(|row| row.is_empty()).count(),
            3,
            "blanks close the blocks that said words: {rows:?}"
        );
    }

    /// When the blank is painted, and where: a turn that said something closes
    /// its own words with the blank **before** the calls of the same turn, a
    /// turn of nothing but calls paints none, and a call's result paints no
    /// blank under it — so two call turns read as one dense list, and prose is
    /// never glued to the call above it (the human's own two findings: the
    /// prose that hugged the call before it, and the empty row under the last
    /// call of a speaking turn).
    #[test]
    fn the_blank_stands_under_the_words_and_not_under_the_calls() {
        let turn = |text: &str, id: &str, command: &str| Message {
            tool_calls: Some(vec![tool_call(
                id,
                "shell",
                &format!(r#"{{"command":"{command}"}}"#),
            )]),
            ..Message::assistant(text)
        };
        let mut chat = Chat::bare();
        chat.push_message(AgentId::ROOT, turn("let me look", "c1", "ls"));
        chat.push_message(AgentId::ROOT, Message::tool("c1", "one\n[exit 0]"));
        // A turn of nothing but a call: no blank of its own, so its row and the
        // row above it are one list whatever the turns between them.
        chat.push_message(AgentId::ROOT, turn("", "c2", "pwd"));
        chat.push_message(AgentId::ROOT, Message::tool("c2", "/w\n[exit 0]"));
        chat.push_message(AgentId::ROOT, turn("both done", "c3", "date"));
        chat.push_message(AgentId::ROOT, Message::tool("c3", "today\n[exit 0]"));
        let pane = pane(AgentId::ROOT);
        let rows = shown(&pane_rows(&chat, &pane, 60, 40));
        assert_eq!(
            rows,
            vec![
                "mush › let me look".to_string(),
                String::new(),
                split_row("❯ ls", "", "1L 3B", 60),
                split_row("❯ pwd", "", "1L 2B", 60),
                "mush › both done".to_string(),
                String::new(),
                split_row("❯ date", "", "1L 5B", 60),
            ],
            "the blank closes the words, and the calls are one dense list"
        );
    }

    /// A spawned child is **one row**: the call's own. The sentence mush writes
    /// when a spawn lands (`spawned agent #185 …`) is mush's own report and not
    /// a payload the call produced — the row already says `#185 on mush/185`
    /// and the detail row names the worktree — so it is not painted under the
    /// header in either view ([`spawn_report`]).
    #[test]
    fn a_spawns_report_is_not_painted_under_its_call() {
        let mut chat = Chat::bare();
        chat.set_output(true);
        chat.push_message(
            AgentId::ROOT,
            Message {
                tool_calls: Some(vec![tool_call(
                    "c1",
                    "spawn_agent",
                    r#"{"brief":"table layout fixes"}"#,
                )]),
                ..Message::assistant("")
            },
        );
        chat.push_message(
            AgentId::ROOT,
            Message::tool(
                "c1",
                "spawned agent #185 on mush/185 at 1a2b3c4 · runs until it stops calling tools · \
                 wait returns its summary",
            ),
        );
        let pane = pane(AgentId::ROOT);
        let rows = shown(&pane_rows(&chat, &pane, 88, 40));
        assert_eq!(
            rows,
            vec![
                grid_row("↳ table layout fixes", "#185 on mush/185", 88),
                "│ mush/185 · .mush/wt/185".to_string(),
            ],
            "one spawned child is one row"
        );
        assert!(
            !rows.iter().any(|row| row.contains("spawned agent")),
            "the report is not a payload: {rows:?}"
        );
        // The compact log paints no payload at all, and keeps the same row.
        chat.set_output(false);
        assert_eq!(
            shown(&pane_rows(&chat, &pane, 88, 40)),
            vec![grid_row("↳ table layout fixes", "#185 on mush/185", 88)],
        );
    }

    /// One call's header row as the grid builds it: the ask, the arrow at the
    /// grid's own column, and the outcome cut to its own budget. The golden
    /// tests share it, so a row that drifts from the grid is a mismatch in a
    /// table rather than arithmetic repeated by hand.
    fn grid_row(ask: &str, outcome: &str, width: usize) -> String {
        let grid = call_grid::Grid::of(width);
        let gap = grid.arrow_x().saturating_sub(UnicodeWidthStr::width(ask));
        format!(
            "{ask}{}→ {}",
            " ".repeat(gap),
            truncate(outcome, grid.outcome_columns())
        )
    }

    /// One call's header row in the split grammar: the ask, the arrow at the
    /// grid's own column, the verdict behind it and the measure at the pane's
    /// own right edge. An empty verdict is a row whose result carried only its
    /// payload's weight: the arrow stays, because it is the column's own mark.
    fn split_row(ask: &str, verdict: &str, measure: &str, width: usize) -> String {
        let grid = call_grid::Grid::of(width);
        let gap = grid.arrow_x().saturating_sub(UnicodeWidthStr::width(ask));
        let used = grid.arrow_x() + 2 + UnicodeWidthStr::width(verdict);
        let fill = width.saturating_sub(used + UnicodeWidthStr::width(measure));
        format!(
            "{ask}{gap}→ {verdict}{fill}{measure}",
            gap = " ".repeat(gap),
            fill = " ".repeat(fill)
        )
    }

    /// The compact log's own numbers: a tool's result at **none** (the call's
    /// line is the event), mush's report and another agent's words at **one**
    /// row each, and the reasoning exactly where it was — `Ctrl-T` owns that
    /// block and the compact view must not fold a thought.
    #[test]
    fn the_compact_fold_is_one_row_per_report() {
        let fold = Fold::DEFAULT.compact();
        let many = "line 0\nline 1\nline 2";
        assert_eq!(
            fold.shown(Kind::Result, many),
            0,
            "a result is not the event"
        );
        assert_eq!(fold.shown(Kind::Mush, many), 1, "a report is one row");
        assert_eq!(
            fold.shown(Kind::Brief, many),
            1,
            "so are another agent's words"
        );
        assert_eq!(
            fold.shown(Kind::Reasoning, many),
            usize::MAX,
            "a thought is not output: `Ctrl-T` owns it"
        );
        // The failure row survives the result kind's zero, unchanged.
        assert_eq!(
            fold.shown(Kind::Result, "error: the call was refused"),
            1,
            "the failure is never what the fold gives up"
        );
    }

    /// A block the compact log keeps at **one** row still says how much of it
    /// that row is: a report longer than its line, and another agent's words
    /// arriving the same way, each keep the `…` row the fold's own elision
    /// paints, indented under the mark the block was folded under. The `…` is
    /// part of *showing* a block, and the compact log shows one row of one —
    /// only the *result* kind goes to no rows at all, and its hidden half has
    /// no head for a `…` to stand behind (the call's own line is the event).
    #[test]
    fn a_clipped_one_row_block_keeps_its_elision() {
        let mut chat = Chat::bare();
        chat.push_message(
            AgentId::ROOT,
            Message::mush("#1 done: wrote it\nand the log line"),
        );
        chat.push_message(
            AgentId::ROOT,
            Message::user("do the thing\nand then the other"),
        );
        // No toggle: a fresh chat opens in the compact log this test is about.
        let pane = pane(AgentId::ROOT);
        assert_eq!(
            shown(&pane_rows(&chat, &pane, 60, 20)),
            vec![
                "· #1 done: wrote it".to_string(),
                "  … +1 more lines".to_string(),
                String::new(),
                "parent › do the thing".to_string(),
                "         … +1 more lines".to_string(),
            ],
            "one row each, and the `…` that says what lies behind it (the pane\
             trims the trailing blank)"
        );
    }

    /// The fold the call grid paints a heredoc's body with is the payload's own
    /// ([`folded_head_tail`]): the first three rows, the `… N lines …` row and
    /// the last four, and a bundle of eight lines or fewer whole — the two
    /// constants and the elision row are one budget, so a script costs a
    /// payload's rows and not its own.
    #[test]
    fn a_heredoc_body_folds_by_the_payloads_own_rule() {
        let lines =
            |count: usize| -> Vec<String> { (0..count).map(|at| format!("line {at}")).collect() };
        // The budget's own edge: eight lines are painted whole, and the ninth
        // is where the elision row earns its keep.
        assert_eq!(
            folded_head_tail(&lines(8)),
            vec!["line 0", "line 1", "line 2", "line 3", "line 4", "line 5", "line 6", "line 7",]
        );
        assert_eq!(
            folded_head_tail(&lines(9)),
            vec![
                "line 0",
                "line 1",
                "line 2",
                "… 2 lines …",
                "line 5",
                "line 6",
                "line 7",
                "line 8",
            ]
        );
        // A script of forty lines costs eight rows, the middle named for what
        // it is: lines 4 to 36, and never a count of lines there are not.
        let script = folded_head_tail(&lines(40));
        assert_eq!(script.len(), 8);
        assert_eq!(
            script,
            vec![
                "line 0",
                "line 1",
                "line 2",
                "… 33 lines …",
                "line 36",
                "line 37",
                "line 38",
                "line 39",
            ]
        );
        // Nothing at all is nothing to fold.
        assert!(folded_head_tail(&[]).is_empty());
    }

    /// The outcome lives in a *different* message than the call — the `tool`
    /// message carrying the same id — so the frame that paints a call while it
    /// is still in flight has no arrow, and the frame after the result lands has
    /// it. The digest is re-read because the transcript grew, and never because
    /// the call's own text changed.
    #[test]
    fn a_call_painted_in_flight_gains_its_arrow_when_the_result_lands() {
        let mut chat = Chat::bare();
        chat.push_message(
            AgentId::ROOT,
            Message {
                tool_calls: Some(vec![tool_call(
                    "c1",
                    "shell",
                    r#"{"command":"cargo test"}"#,
                )]),
                ..Message::assistant("")
            },
        );
        // No toggle: a fresh chat opens in the compact log, where one call is
        // one row and the arrow's arrival is the whole difference.
        let pane = pane(AgentId::ROOT);
        assert_eq!(
            shown(&pane_rows(&chat, &pane, 60, 6)),
            vec!["❯ cargo test".to_string()],
            "a call with no result paints no arrow"
        );
        chat.push_message(AgentId::ROOT, Message::tool("c1", "ok\n[exit 0]"));
        assert_eq!(
            shown(&pane_rows(&chat, &pane, 60, 6)),
            vec![split_row("❯ cargo test", "", "1L 2B", 60)],
            "the result landed: the arrow is read from the message that carried it"
        );
    }

    /// The shown view (`Ctrl-O` off), row for row, for the very transcript the
    /// compact log is drawn from: the **same digest header** the compact log
    /// paints, the paired result's detail rows under it, and the result's
    /// payload at the block's own `│ ` gutter — every block at the fold's own
    /// eight rows, three head and four tail either side of the `…`, the failure
    /// and the report as they were. One blank stands inside the call block,
    /// between the headers (with their details) and the batch's payloads, and
    /// blanks close the blocks that said words.
    ///
    /// This is the promise that one transcript and one header have two views:
    /// the compact log hides what the folded one shows and moves nothing the
    /// two share. The shown view is pinned whole — its fold numbers, its `…`
    /// rows, its numbering and its blanks included.
    #[test]
    fn the_shown_view_keeps_its_rows_for_the_same_transcript() {
        let mut chat = drawn_transcript();
        // The launch view is the compact log; this test is about the other one,
        // so it asks for it.
        chat.set_output(true);
        let pane = pane(AgentId::ROOT);
        assert_eq!(
            shown(&pane_rows(&chat, &pane, 88, 400)),
            vec![
                // The calls' own headers — the same rows the compact log paints,
                // arrow and all — and the detail rows their results hold, every
                // one of them at the block's own `│ ` gutter. A detail row that
                // only restates the payload under it is not a row at all
                // (`CallFacts::details`), which is why the status and `wait`
                // calls carry nothing above the listing and the summary their
                // results already paint.
                grid_row("◐", "2 agents · 1 job · 1 unread", 88),
                split_row("▤ text.rs 1408→1530", "", "123L/9000L 4KB", 88),
                "│ of 9000L".to_string(),
                grid_row("↥ \"column_widths\"", "7 hits in 3 files", 88),
                "│ declarations at crates/a.rs:12, crates/b.rs:3".to_string(),
                grid_row("± text.rs", "3 hunks", 88),
                split_row("❯ cargo test -p mush-core", "5s", "41L 604B", 88),
                grid_row("❯ cargo clippy --all-targets", "exit 101", 88),
                grid_row("↳ table layout fixes", "#185 on mush/185", 88),
                "│ mush/185 · .mush/wt/185".to_string(),
                grid_row("⧗", "#185 done", 88),
                grid_row("⧗", "user spoke", 88),
                grid_row("⇄ #9 stop", "error", 88),
                // One blank stands between the calls' header block (headers,
                // subtitles and detail rows) and the batch's payload block — the
                // boundary between the calls and what they printed — and the
                // payloads of the batch are one run with no blanks between them.
                // The fold's own shape under each result: three head rows, the
                // `…` counting the hidden middle, four tail rows. The read's
                // window is numbered (`1408: `), its trailer taking the number
                // column's blank, and the command's last note is one of its
                // tail rows.
                String::new(),
                "│ agents:".to_string(),
                "│ #1 ◐ running on mush/1".to_string(),
                "│ #2 ✉ ✓ wrote the lexer".to_string(),
                "│ jobs:".to_string(),
                "│ #c1 running 3s · cargo test".to_string(),
                "│ 1408: line 000 in the table's own column".to_string(),
                "│ 1409: line 001 in the table's own column".to_string(),
                "│ 1410: line 002 in the table's own column".to_string(),
                "│ … 117 lines …".to_string(),
                "│ 1528: line 120 in the table's own column".to_string(),
                "│ 1529: line 121 in the table's own column".to_string(),
                "│ 1530: line 122 in the table's own column".to_string(),
                "│       [mush: lines 1408–1530 of 9000 — read on with offset=1531]".to_string(),
                "│ usages of `column_widths` — 7 hits in 3 files (textual, word-boundary matching — not".to_string(),
                "│ a compiler's answer)".to_string(),
                "│ ".to_string(),
                "│ … 6 lines …".to_string(),
                "│   9  let column_widths = 3;".to_string(),
                "│ crates/c.rs — 2 hits".to_string(),
                "│   1  let column_widths = 4;".to_string(),
                "│   7  let column_widths = 5;".to_string(),
                "│ edited text.rs — 3 edits".to_string(),
                "│ test 0 ... ok".to_string(),
                "│ test 1 ... ok".to_string(),
                "│ test 2 ... ok".to_string(),
                "│ … 35 lines …".to_string(),
                "│ test 38 ... ok".to_string(),
                "│ test 39 ... ok".to_string(),
                "│ test 40 ... ok".to_string(),
                "│ [exit 0 after 5s]".to_string(),
                "│ [exit 101]".to_string(),
                // A spawn's own report is not a payload: the call's row already
                // says `#185 on mush/185` and the detail row above names the
                // worktree, so a spawned child is one row ([`spawn_report`]).
                "│ #185 done: the table is laid out".to_string(),
                "│ interrupted — the human wrote to you while you waited; it is in your transcript."
                    .to_string(),
                "│ Answer it; your work is still running. use wait again when you need it."
                    .to_string(),
                // The failure row, the report, the other agent's words, the
                // human's line and the reply: all as they are in both views.
                "! error: no such child agent #9 — status lists yours".to_string(),
                String::new(),
                "· #185 done: the table is laid out".to_string(),
                String::new(),
                "parent › keep the table whole".to_string(),
                String::new(),
                "you › make the tree show every state".to_string(),
                String::new(),
                "mush › Every mark is on a row above.".to_string(),
            ],
            "the shown view, row for row"
        );
    }

    /// The failure exemption holds at the view's zero: a failed result's
    /// `! error: …` row and a `#1 failed: …` report's first row are painted in
    /// both states, because a hidden failure would be a lie about what
    /// happened. They are painted *alone*: the log behind them is output, and
    /// the hidden state has no `…` for it either. The chat asks for the shown
    /// view first — the compact log is the launch one — to pin the difference
    /// the toggle makes.
    #[test]
    fn ctrl_o_never_hides_a_failure() {
        let mut chat = Chat::bare();
        chat.set_output(true);
        chat.push_message(
            AgentId::ROOT,
            Message::tool(
                "call_1",
                "error: the call was refused\nthe log line one\nthe log line two",
            ),
        );
        chat.push_message(
            AgentId::ROOT,
            Message::mush("#1 failed: no route to the endpoint\nthe run's own log"),
        );
        let pane = pane(AgentId::ROOT);

        let shown_rows = shown(&pane_rows(&chat, &pane, 60, 20));
        assert!(
            shown_rows
                .iter()
                .any(|row| row.contains("! error: the call was refused")),
            "{shown_rows:?}"
        );
        assert!(
            shown_rows
                .iter()
                .any(|row| row.contains("· #1 failed: no route to the endpoint")),
            "{shown_rows:?}"
        );
        assert!(
            shown_rows
                .iter()
                .any(|row| row.contains("the run's own log")),
            "shown whole at the fold's eight: {shown_rows:?}"
        );

        toggle_output(&mut chat);
        assert_eq!(
            shown(&pane_rows(&chat, &pane, 60, 20)),
            vec![
                "! error: the call was refused".to_string(),
                "· #1 failed: no route to the endpoint".to_string(),
                "  … +1 more lines".to_string(),
            ],
            "the failures stay and nothing else does: the result's own row \
             carries no blank in the compact log, and the report's own blank is \
             the foot's to trim"
        );
    }

    /// The two states are the folded number and none, and the *shown* one is
    /// exactly the fold's own table: the head's three rows, the `…` and the
    /// tail's four for a long result, before and after the toggle — the key
    /// does not touch a number, it only decides which state the pane paints.
    /// The chat asks for the shown view first: the compact log is what a fresh
    /// chat opens in.
    #[test]
    fn ctrl_o_keeps_the_folds_numbers_in_the_shown_state() {
        let many = (0..25)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut chat = Chat::bare();
        chat.set_output(true);
        chat.push_message(AgentId::ROOT, Message::tool("call_1", &many));
        let pane = pane(AgentId::ROOT);

        let before = shown(&pane_rows(&chat, &pane, 60, 20));
        assert_eq!(before.len(), 8, "the fold's eight rows: {before:?}");
        assert_eq!(before[0], "│ line 0");
        assert_eq!(before[2], "│ line 2");
        assert_eq!(before[3], "│ … 18 lines …", "the hidden middle, counted");
        assert_eq!(before[4], "│ line 21", "and the block's end, painted");
        assert_eq!(before[7], "│ line 24");

        toggle_output(&mut chat);
        assert!(
            shown(&pane_rows(&chat, &pane, 60, 20)).is_empty(),
            "at none, a long result paints no row at all"
        );

        toggle_output(&mut chat);
        assert_eq!(
            shown(&pane_rows(&chat, &pane, 60, 20)),
            before,
            "the shown half still folds at eight, with the same `…`"
        );
    }

    /// The selector steps where the pane painted, and a block `Ctrl-O` hides
    /// painted no row of its own — so it has no stop: the cursor walks the rows
    /// around it, and the text is still in the transcript and comes back with
    /// the toggle. The failure row the fold keeps is one stop with no tail,
    /// because the `…` that would stand for the log behind it is not painted
    /// either. No toggle opens the view: a fresh chat opens in the compact log,
    /// which is the hidden state this test walks.
    #[test]
    fn ctrl_o_leaves_no_stop_over_a_hidden_block() {
        let on = AgentId::ROOT;
        let mut chat = Chat::bare();
        say(&mut chat, on, "look at this");
        chat.push_message(
            on,
            Message::tool("call_1", "a diff, one line\nthe rest of the log"),
        );
        assert!(chat.start_select(on).is_none(), "the human's line stands");
        assert_eq!(
            chat.clamped_cursor(on),
            Some((0, Stop::Line(0))),
            "the cursor lands on a row the pane painted, not the hidden block"
        );
        assert!(
            chat.stops_at(on, 1, None).is_none(),
            "a block with no row has no stop"
        );
        chat.cancel_select();

        // A failed result is the one row that stays: a stop, and no tail.
        let mut chat = Chat::bare();
        chat.push_message(
            on,
            Message::tool("call_1", "error: the call was refused\nthe log line one"),
        );
        let stops = chat
            .stops_at(on, 0, None)
            .expect("the failure row is a stop");
        assert_eq!(
            stops.visible, 1,
            "the failure row is the block's first line"
        );
        assert!(
            stops.hidden.is_none(),
            "no `…` paints, so there is no elision stop"
        );
        assert_eq!(stops.span(Stop::Line(0)), (0, 0), "it covers its own line");
    }

    /// The transcript both selection walks below read: six replies, taller
    /// than the pane they are walked in, whose every source line opens and
    /// closes with a token naming it — and one line long enough to wrap over
    /// several rows at the walk's width, so a stop that is more than one
    /// painted row is walked too.
    fn walk_lines() -> Vec<String> {
        (0..6)
            .map(|n| {
                (0..3)
                    .map(|k| {
                        let wrap = if n == 2 && k == 1 {
                            format!(" {} ", "wrap ".repeat(20).trim())
                        } else {
                            " ".to_string()
                        };
                        format!("m{n}l{k}{wrap}z{n}l{k}")
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .collect()
    }

    /// A cursor walking up the conversation keeps its own row on the pane:
    /// every step up and down a transcript taller than the pane paints the
    /// cursor on its own stop's rows — the words that stop stands on, first and
    /// last — and scrolls the window exactly when the step leaves it.
    ///
    /// Before this the frame asked the window for "the nearest stop at or
    /// before the cursor" and, finding none — after any placement the window's
    /// first rows are the cursor's own message, all of them *below* a step up —
    /// answered with the window's top row, a neighbouring stop's row: the pane
    /// froze, the cursor was painted on a line the copy did not name, and
    /// `Enter` then handed the human a line the pane never showed them.
    /// Measured on six three-line replies in a 40×8 pane: 8 of the 17 steps up
    /// painted the wrong row (press 7 sat on message 3's line 1 while the pane
    /// painted line 2) and the frozen window cost the next step down too,
    /// while down the mirror road the window re-placed whenever a step left
    /// it.
    #[test]
    fn a_cursor_walking_up_keeps_its_own_row_on_the_pane() {
        let on = AgentId::ROOT;
        let texts = walk_lines();
        let mut chat = Chat::bare();
        for text in &texts {
            chat.push_message(on, Message::assistant(text.clone()));
        }
        assert!(chat.start_select(on).is_none(), "the mode is on");
        let pane = pane(on);
        let (width, height) = (40, 8);
        // The frame `Ctrl-Y` paints before the first key: the mode's window is
        // placed by a paint, not by the key that opens it.
        chat.painted(&pane, width, height);
        // Every source line, newest first: the order the walk up visits.
        let stops: Vec<(usize, Stop)> = (0..texts.len())
            .rev()
            .flat_map(|m| (0..3).rev().map(move |k| (m, Stop::Line(k))))
            .collect();

        // One press, and what the pane shows before and after it: the cursor's
        // own stop, the row(s) it is painted on, and the window that paint
        // left. The copy — the stop `Enter` takes — is read beside the paint.
        // The pane is painted before the press as well: a press is seen through
        // the frame that follows it, but the window it must move is the one the
        // previous frame left.
        let press = |chat: &mut Chat, step: i64| {
            let before = chat.painted(&pane, width, height);
            let cursor_before = chat.select.as_ref().expect("the mode is on").cursor;
            let top_before = chat.select.as_ref().expect("the mode is on").top.get();
            let before_select = before.select.as_ref().expect("the mode paints");
            let before_rows = shown(&before.lines);
            chat.select_apply(on, SelectKey::Move(step));
            let cursor = chat.select.as_ref().expect("the mode is on").cursor;
            let painted = chat.painted(&pane, width, height);
            let select = painted.select.as_ref().expect("the mode paints");
            let rows = shown(&painted.lines);
            let (m, k) = match cursor {
                (m, Stop::Line(k)) => (m, k),
                (_, Stop::Tail(..)) => panic!("no block of this transcript is capped"),
            };
            let line = texts[m].split('\n').nth(k).expect("a source line");
            let first = line.split(' ').next().unwrap();
            let last = line.rsplit(' ').next().unwrap();
            assert!(
                rows[select.cursor[0]].contains(first),
                "the cursor {cursor:?} is painted on its own stop: {rows:?}"
            );
            assert!(
                rows[*select.cursor.last().unwrap()].contains(last),
                "and every row of its stop, to the stop's last word: {rows:?}"
            );
            assert_eq!(
                chat.copy(on, cursor).text,
                line,
                "the copy names the stop the paint is on"
            );
            let top = chat.select.as_ref().expect("the mode is on").top.get();
            if step < 0 {
                assert!(
                    top <= top_before,
                    "up: the window never moves down ({top_before:?} → {top:?})"
                );
                // The cursor's stop began at the pane's top row: nothing above
                // it is on the pane, so the step it took must have scrolled.
                if before_select.cursor[0] == 0 && cursor != cursor_before {
                    assert!(
                        top < top_before,
                        "a step off the window's top row scrolls it ({} → {}, {cursor_before:?} → {cursor:?})",
                        top_before.0, top_before.1
                    );
                }
            } else {
                assert!(
                    top >= top_before,
                    "down: the window never moves up ({top_before:?} → {top:?})"
                );
                // And the mirror: the cursor's stop ended on the pane's last
                // row, so the stop below it is off the pane and the step must
                // have scrolled.
                if before_select.cursor.last() == Some(&(before_rows.len() - 1))
                    && cursor != cursor_before
                {
                    assert!(
                        top > top_before,
                        "a step off the window's last row scrolls it ({top_before:?} → {top:?}, {cursor_before:?} → {cursor:?})"
                    );
                }
            }
            cursor
        };

        // Up the whole transcript, one press each: every stop, newest first,
        // and the pane showing it.
        let mut seen = Vec::new();
        for _ in 0..stops.len() - 1 {
            seen.push(press(&mut chat, -1));
        }
        assert_eq!(seen, stops[1..], "every stop, once, newest first");

        // And back down: the mirror walk, which the report said followed the
        // cursor — this pins that it still does, and that it agrees with the
        // way up about where every stop is.
        let mut seen = Vec::new();
        for _ in 0..stops.len() - 1 {
            seen.push(press(&mut chat, 1));
        }
        let down: Vec<(usize, Stop)> = stops.iter().rev().copied().skip(1).collect();
        assert_eq!(seen, down, "every stop, once, oldest first");
    }

    /// `Enter` copies the line the pane painted the cursor on: every step of
    /// the walk up, painted and then copied for real, holds the clipboard with
    /// the words of the row the human saw — which the frozen window could not
    /// (press 7 painted message 3's line 2 while the copy took line 1).
    #[test]
    fn enter_copies_the_line_the_pane_painted_the_cursor_on() {
        let on = AgentId::ROOT;
        let texts = walk_lines();
        let steps: usize = texts.iter().map(|text| text.split('\n').count()).sum();
        for press in 1..steps {
            let mut chat = Chat::bare();
            for text in &texts {
                chat.push_message(on, Message::assistant(text.clone()));
            }
            assert!(chat.start_select(on).is_none(), "the mode is on");
            let pane = pane(on);
            // Each press, then the frame it gets — the order the human sees.
            let mut painted_row = String::new();
            for _ in 0..press {
                chat.select_apply(on, SelectKey::Move(-1));
                let painted = chat.painted(&pane, 40, 8);
                let select = painted.select.as_ref().expect("the mode paints");
                painted_row = shown(&painted.lines)[select.cursor[0]].clone();
            }
            let cursor = chat.select.as_ref().expect("the mode is on").cursor;
            let (m, k) = match cursor {
                (m, Stop::Line(k)) => (m, k),
                (_, Stop::Tail(..)) => panic!("no block of this transcript is capped"),
            };
            let line = texts[m].split('\n').nth(k).expect("a source line");
            assert!(
                painted_row.contains(line.split(' ').next().unwrap()),
                "press {press}: the pane paints the cursor on its own stop {cursor:?}: {painted_row:?}"
            );
            let copied = chat
                .select_apply(on, SelectKey::Copy)
                .expect("Enter copies");
            assert_eq!(
                copied.text, line,
                "press {press}: Enter copies the line the pane painted, {painted_row:?}"
            );
        }
    }

    /// A detached command's line in the transcript spells the **ask** whole:
    /// the command the call row made, wrapped by the pane exactly as the same
    /// command's foreground row is — no `…` standing inside it, because the
    /// unfolded view wraps an ask and never cuts it ([`call_grid`]) and this
    /// line lands in that same view. The command here is longer than a
    /// listing's bound (`jobs::STATUS_COMMAND_COLUMNS`), which is what makes a
    /// cut visible.
    #[test]
    fn a_detached_commands_line_spells_the_ask_whole() {
        use crate::ids::JobId;
        use crate::jobs::{GroupEnding, JobOutcome};

        let command =
            "cargo test --workspace --all-features --release -- --test-threads=1 --nocapture";
        let mut chat = Chat::bare();
        // The shown view: the one whose ask wraps whole.
        chat.set_output(true);
        chat.push_message(
            AgentId::ROOT,
            Message {
                tool_calls: Some(vec![tool_call(
                    "c2",
                    "shell",
                    &format!(
                        r#"{{"command":{},"run_in_background":true}}"#,
                        serde_json::to_string(command).unwrap()
                    ),
                )]),
                ..Message::assistant("")
            },
        );
        chat.push_message(
            AgentId::ROOT,
            Message::tool(
                "c2",
                "[still running — detached as #c2; you will be told when it finishes]",
            ),
        );
        chat.push_message(
            AgentId::ROOT,
            Message::mush(JobOutcome::Exited(0).line(
                JobId(2),
                command,
                Duration::from_secs(192),
                "test result: ok. 1164 passed",
                &GroupEnding::Empty,
            )),
        );

        let rows = shown(&pane_rows(&chat, &pane(AgentId::ROOT), 80, 40));
        let at = rows
            .iter()
            .position(|row| row.starts_with("· #c2 done"))
            .unwrap_or_else(|| panic!("the job's report is painted: {rows:#?}"));
        // The call's own ask wraps the command whole, on the rows above the
        // report.
        assert!(
            rows[..at].iter().any(|row| row.contains("--nocapture")),
            "the call row spells the ask: {rows:#?}"
        );
        // And the line the job is reported in spells that same command: every
        // word of it is on the report's rows, and no `…` stands inside it.
        let report: Vec<String> = rows[at..]
            .iter()
            .take_while(|row| !row.is_empty())
            .map(|row| row.trim_start().to_string())
            .collect();
        let spelled = report.join(" ");
        assert!(
            spelled.contains(command),
            "the report spells the ask whole: {report:#?}"
        );
        assert!(
            report.iter().all(|row| !row.contains('…')),
            "no cut inside the report: {report:#?}"
        );
    }

    /// The whole behaviour, on the same command twice: a detached command's
    /// block reads like its foreground counterpart's. The call's ask is the
    /// **same words at the same widths** — bar the `· background` chip that says
    /// how it ran — because the unfolded view wraps an ask and never cuts it;
    /// the job's report in the transcript spells that same ask whole; and the
    /// compact log still gives every call its one row (its one-row cut is the
    /// compact log's own design, and a *listing*'s cut — `status`, the bar — is
    /// pinned in `jobs`'s own test).
    ///
    /// Swept over widths, so the wrap is exercised and the pin is not one
    /// pane's luck.
    #[test]
    fn a_detached_commands_block_reads_like_a_foreground_ones() {
        use crate::ids::JobId;
        use crate::jobs::{GroupEnding, JobOutcome};

        let command =
            "cargo test --workspace --all-features --release -- --test-threads=1 --nocapture";

        /// The same call answered the two ways: the tool call's own result in
        /// the transcript, or the handover line and the job's report.
        fn transcript(detached: bool) -> Chat {
            let command =
                "cargo test --workspace --all-features --release -- --test-threads=1 --nocapture";
            let output = "test result: ok. 1164 passed";
            let arguments = if detached {
                format!(
                    r#"{{"command":{},"run_in_background":true}}"#,
                    serde_json::to_string(command).unwrap()
                )
            } else {
                format!(
                    r#"{{"command":{}}}"#,
                    serde_json::to_string(command).unwrap()
                )
            };
            let mut chat = Chat::bare();
            chat.push_message(
                AgentId::ROOT,
                Message {
                    tool_calls: Some(vec![tool_call("c1", "shell", &arguments)]),
                    ..Message::assistant("")
                },
            );
            if detached {
                chat.push_message(
                    AgentId::ROOT,
                    Message::tool(
                        "c1",
                        "[still running — detached as #c1; you will be told when it finishes]",
                    ),
                );
                chat.push_message(
                    AgentId::ROOT,
                    Message::mush(JobOutcome::Exited(0).line(
                        JobId(1),
                        command,
                        Duration::from_secs(192),
                        output,
                        &GroupEnding::Empty,
                    )),
                );
            } else {
                chat.push_message(
                    AgentId::ROOT,
                    Message::tool("c1", format!("{output}\n[exit 0 after 3m12s]")),
                );
            }
            chat
        }

        /// One call block's rows: everything from its first row through the row
        /// its grid arrow stands on.
        fn block(rows: &[String], width: usize) -> Vec<String> {
            let head = rows
                .iter()
                .position(|row| has_grid_arrow(row, width))
                .unwrap_or_else(|| panic!("the call's arrow row: {rows:#?}"));
            rows[..=head].to_vec()
        }

        /// What a block's ask says: the columns left of the grid's arrow, joined
        /// by the spaces the wrap dropped — so two calls are compared on their
        /// words and not on where the pane broke them.
        fn ask_of(block: &[String], width: usize) -> String {
            block
                .iter()
                .map(|row| match grid_arrow_at(row, width) {
                    Some(at) => row[..at].trim().to_string(),
                    None => row.trim().to_string(),
                })
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join(" ")
        }

        for width in [40usize, 60, 80, 120] {
            let mut foreground = transcript(false);
            foreground.set_output(true);
            let plain = shown(&pane_rows(&foreground, &pane(AgentId::ROOT), width, 60));
            let mut detached = transcript(true);
            detached.set_output(true);
            let registered = shown(&pane_rows(&detached, &pane(AgentId::ROOT), width, 60));

            // The asks are the same words at the same widths: the one difference
            // is the chip that says how the detached call ran.
            let one = ask_of(&block(&plain, width), width);
            let other = ask_of(&block(&registered, width), width).replace("· background", "");
            assert_eq!(
                other.trim_end(),
                one,
                "{width} columns: the same ask either way: {registered:#?}"
            );
            assert!(
                one.contains(command),
                "{width} columns: the ask wraps the whole command, cut nowhere: {one:?}"
            );

            // And the job's report spells that same ask whole, at this width.
            let at = registered
                .iter()
                .position(|row| row.starts_with("· #c1 done"))
                .unwrap_or_else(|| {
                    panic!("{width} columns: the report is painted: {registered:#?}")
                });
            let report: Vec<String> = registered[at..]
                .iter()
                .take_while(|row| !row.is_empty())
                .map(|row| row.trim_start().to_string())
                .collect();
            assert!(
                report.join(" ").contains(command),
                "{width} columns: the report spells the ask whole: {report:#?}"
            );
            assert!(
                report.iter().all(|row| !row.contains('…')),
                "{width} columns: no cut inside the report: {report:#?}"
            );
        }

        // The compact log keeps its one row per call in both cases: `Ctrl-O` is
        // where an ask expands, and what the two views differ in is the ask's
        // own rows — never the number of calls per row.
        for width in [40usize, 80, 120] {
            for detached in [false, true] {
                let mut chat = transcript(detached);
                chat.set_output(false);
                let rows = shown(&pane_rows(&chat, &pane(AgentId::ROOT), width, 60));
                assert_eq!(
                    block(&rows, width).len(),
                    1,
                    "{width} columns, detached={detached}: one row per call: {rows:#?}"
                );
            }
        }
    }
}
