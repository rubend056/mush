# mush — manual (v0.3)

> A small, fast terminal surface for coding agents. Open a folder, give the
> root agent a task, and watch the tree of agents work — with the repository's
> branch, dirty count, and line delta always in view.

Status: **implemented and working end to end** (M0–M3 of §9).

This document is the user-facing contract and a map into the code. It is not the
spec: the spec is the doc comments beside the code, written as the reason, and
§12 says where the record this file used to carry now lives.

**How this manual works**

- What a human *does* and *sees* is written here: keys, commands, panes and
  regions, the marks a row wears, the wording of a refusal, the config knobs and
  their defaults, the recipes, and the one-line facts that let a reader predict
  the screen (the trimmer runs before the request is sent).
- A *mechanism* is a pointer, not a paragraph. The sentence names the module and
  the items that own it — e.g. why the trimmer stops where it stops:
  `crates/mush-core/src/transcript.rs` (`trim_history`, `trim_target`,
  `compaction_trigger`) — and the code's own comment is the reason written as
  the reason.
- Anything the code can print is **generated** into the blocks marked
  `<!-- generated: … -->` and checked by `cargo test`, so a stale block is a
  failing test. Each block's own head carries the one command that regenerates
  it (`MUSH_BLESS_DOCS=1 cargo test -p mush --bin mush <the check>`), so a
  reader of the raw file sees what is generated and how to rebuild it; never
  edit one by hand.

---

## 0. TL;DR

- `mush` is a TUI in Rust. One binary. **No async runtime.**
- Workspace-first: `mush [DIR]`, or just `mush` in the folder you are in.
- An **agent is built in**: it talks to any OpenAI-compatible endpoint (the
  built-in default is `http://rubendpc:8078`) and works the workspace through
  eleven tools: `edit_file` changes exact text, `read_file` reads a line window
  (and is the one road an image travels by), `outline` sketches a file's
  declarations, `write_file` replaces whole files, `list_files` maps the tree,
  `usages` answers who mentions a symbol, `shell` is the shell (and the
  text-search road: `rg`), `spawn_agent` delegates, and `status`, `control` and
  `wait` manage what it started — a long command becomes a **job** the agent
  can check on later (§3).
- mush holds **no file state**: agents read and write files directly, and the UI
  shows their tree, their transcripts, and the git facts.
- The agent's system prompt and the eleven schemas are
  `crates/mush-core/src/prompt.rs` (`RULES`, `DELEGATION`, `MACHINE`,
  `ROOT_ROLE`) and `crates/mush-core/src/tools.rs` (`TOOL_NAMES`).
- Everything mush writes lives in `<DIR>/.mush/`, which **git-ignores itself**.
- Architecture is a single-owner **event loop**: `Msg` in, `App::update`,
  `ui::draw` (§6).
- KISS is enforced by the dependency budget of §7.
- **Linux is the platform**: built and gated there; macOS is expected by
  reading, ungated; Windows is not supported (§1).

---

## 1. What mush is / is not

### Is

- A **control surface for the built-in agent**: ask, watch, steer, cancel.
- A **glance at the repository**: branch, dirty count, and per-branch line
  delta, updated while agents work.
- **Endpoint-neutral**: anything speaking the OpenAI chat-completions API with
  function calling works (llama.cpp, Ollama, vLLM, LM Studio, hosted APIs).
- **Small on purpose.** Two crates; `scripts/census.py` prints the split
  (production, tests, comments) and the total, so the size is checked rather than
  remembered.

### Is not

- A text editor. The agents own file editing; mush never opens a file.
- A full IDE. No debugger, no terminal multiplexer, no project wizard.
- A CRDT / collaborative-OT server. One human, the filesystem is truth.
- Provider-specific, plugin-based, or extensible via a scripting language.
- An agent framework. It ships one small agent loop, not an orchestration layer.

**Platforms.** Linux is the platform mush is built and gated on. macOS is
expected to build and run — nothing in the program is Linux-specific, only
POSIX — but it has never been built there, so that is a claim from reading, not
a measurement, and no promise follows it. Windows is not supported: the shell
every command goes through (`sh -c`), the process-group cleanup that ends a
command's tree, the one-mush-per-workspace lock (`flock`), the attach socket,
and the signal road are POSIX facilities, and each of the five is structural.

### Why there are file tools beside a shell

`shell` stays the road for what a shell is for — git, tests, builds — and
the file tools cover the two reads a shell cannot serve:

- **A lock refuses reads too.** A sibling's `exclusive` command refuses every
  `shell` (§5.6), which is right for a build and wrong for a read: the file
  tools take no lock and work beside one.
- **A shell cannot carry an image.** A picture on disk is bytes no shell command
  hands back to a model that can see; `read_file` is the tool that carries one
  (§3).

Everything else is unchanged: `edit_file`'s exact-and-unique replacement is a
safety property `sed -i` does not have, and any other agent — a shell script, a
different harness — can collaborate through the same two things: the workspace
files and the shell. The tools' own reasoning:
`crates/mush-core/src/tools.rs`, `crates/mush-core/src/workspace.rs`.

---

## 2. The UI owns no file state

Agents do their own file I/O on their own threads; the UI holds only what the
human needs to steer them: the agent tree, the focused transcript, the message
box, and the git snapshot. There is no live buffer, so there is no stale copy,
no lock, and no save race. The UI owns one channel: every input — a keystroke,
an agent event — becomes a `Msg`, and one thread applies it to `App` (§6).

### Safety rules that stay

- **Atomic saves.** Every file write — `write_file`, `edit_file` — is
  temp-file + `rename`; readers never see a half-written file, and a crash cannot
  corrupt the original.
- **Workspace confinement is a convention, not a fence.** Every file tool
  resolves its `path` against the root and rejects an escape (`..`, absolute
  paths, and a component that is not a name at all — a Windows prefix — is
  `invalid path`), and `write_file` refuses the workspace root itself; but
  `shell` is a real shell. One command shape *is* stopped rather than
  trusted: a walk of the whole filesystem rooted at `/` (`find /`,
  `cd / && find`, `du /`, `ls -R /`, `grep -r … /`) is refused at the spawn with
  a sentence naming the road, because it thrashes the disk every agent shares.
  The gate reads the command text — it sees through `cd`, wrappers and one level
  of `sh -c` — so it guards an honest mistake, not a jail. A *data* road checks a
  name for a different reason: a name it cannot hand back as itself — bytes that
  are not UTF-8, a line break, ends the tools' own trim would move — is left out
  of a listing or a usages answer and counted instead, because a path the model cannot
  pass back to `read_file` is a dead end. "Never touch paths outside the
  workspace." is the isolated child's rule alone: its workspace is its own
  worktree, so reaching outside would mean the parent checkout or a sibling
  tree, while the root and a shared-workspace subagent work in the human's own
  checkout and are not told it. The prompt says all of it in one place
  (`RULES`, with `ISOLATED_RULE` spliced in only for an isolated child); the
  guard is `mush_core::whole_disk::refusal`, asked by `Shell::spawn` in
  `crates/mush/src/machine.rs`.
- **Edits are exact.** `edit_file` refuses if an `old_string` is missing or
  appears more than once, so an edit can never hit the wrong occurrence.
- **Every big-text result is capped; inputs are not.** One cap bounds every
  result — a command's output, a file read, a listing, a usages answer — and each
  capped result says so and says the way past it: a result whose head is kept
  ends with `[mush: output truncated at {cap} bytes — rerun it narrower (rg,
  head, a smaller path) to see the rest]`, and a result whose *end* matters keeps
  its tail, preceded by `[mush: output truncated at {cap} bytes (the end is
  shown) — rerun it narrower to see the rest]`. A read has its own window and
  says so too (`[mush: lines 1–200 of 900 — read on with offset=201]`, or
  `— end of file`). A `read_file` of a file past 32 MB is refused (a window
  cannot get past it — the file is opened whole first), and a walk skips a
  file past 2 MB *in one file* and counts it, so a "no match" that skipped a
  file says how many and names `shell` as the road — `usages` walks the
  tree that way and says it the same way. An image past its cap is refused
  with a downscale as the road, and an image the run's model is not documented to
  see is refused *before* it is sent, so a request that cannot be read never
  costs a turn. Edits always work on the complete file — a file whose bytes are
  not valid UTF-8 is refused rather than read lossily — and no *input* is capped:
  `write_file`'s `content` and `edit_file`'s replacement are bytes the model
  already sent, so a cap there would save the conversation nothing and cost a
  turn and the work. A write large enough to push the request past the window
  ends that turn at the request's own refusal (`cannot send this request: …`) —
  the window line or the byte ceiling's — with the bytes already on disk. The
  caps' sizes follow the window:
  `Config::cmd_cap()` (`crates/mush-core/src/config.rs`), the `CMD_CAP`
  (`crates/mush-core/src/lib.rs`) and the `READ_FILE_CAP` / `WALK_FILE_CAP` /
  `IMAGE_FILE_CAP` constants (`crates/mush-core/src/workspace.rs`).
- **Bounded loops.** A run ends when the model stops calling tools; a *loop* —
  the same tool batch five rounds over with nothing changed in between — ends it
  early. Nothing counts turns, so a model that keeps making *different* calls
  runs until the human stops it. A shell command runs in its own process group
  with a 120 s timeout (`CMD_TIMEOUT_SECS`) and a hard 8 MB output limit
  (`CMD_OUTPUT_LIMIT`), and delegation is bounded in depth and fan-out (§5.5).
  A command that outlives `CMD_DETACH_AFTER` (10 s) stops being a tool call and
  becomes a job instead (§5.6).

---

## 3. The agent contract

### System prompt

The entire prompt is generated in `crates/mush-core/src/prompt.rs` and is the
only place it exists — this manual describes its shape rather than quoting it,
because a quote is a second copy that goes stale on its own. The root opens with
the workspace it works in and the job it holds — `ROOT_ROLE`: keep the overview,
decide what happens next, and talk to the human, because the work belongs to
subagents — then `RULES`, the `DELEGATION` policy, and `MACHINE` (what the
machine is like, §5.6). A subagent gets the same blocks without `ROOT_ROLE` (a
child is handed a brief rather than a role, and it does not talk to the human),
and its brief travels as the first user message, mirroring the root's
system + user shape; the UI shows that brief as the child's first message. A leaf
at the depth bound has no `spawn_agent`, so it is not told how to use it. One
sentence in `RULES` is the isolated child's alone — "Never touch paths outside
the workspace." — because only its workspace is a worktree of its own; the root
and a shared-workspace subagent work in the human's checkout and do not read
it. The prompt is kept small on purpose: every word of it is paid for on every
request of every turn.

### Tools

Eleven tools, in schema order — six for the workspace's files, the shell, the
delegation tool, and three that manage what an agent started:

| Tool | Arguments | What it does |
|---|---|---|
| `edit_file` | `path`, `edits` | exact-and-unique replacement; `edits` is always a list (a lone edit is a list of one), `replace_all` opts into an ambiguous match, and the batch lands all-or-nothing in one call |
| `read_file` | `path`, `offset?`, `limit?` | a file as a window of lines, with no line numbers, and one trailing sentence saying what the window left; an unbounded read — `offset` and `limit` both absent — of a file longer than the result cap answers with the file's outline instead of a cut head, and names the `offset`/`limit` range that reads on; a png, jpeg, gif or webp — sniffed from the file's own bytes, never its name — comes back as the image itself, unless the table states the model is blind; works beside a held lock |
| `outline` | `path` | the definitions in one file, one row per declaration — `line  <that line, cut to a width>` — so a file's shape costs a screen instead of a window; textual and best-effort across the languages a source file is likely to be written in (Rust, Go, Python, JavaScript and TypeScript, C and C++, C#, Java, Swift, Kotlin, Ruby, PHP, Scala, Haskell, SQL, and the rest — it is not a compiler: macro-generated items are invisible, and a Java method whose return type is not `void`, a C `int main(void)`, a shell `build() {` and an assembly label `main:` are misses), and beside code it outlines Markdown headings (`.md`, `.markdown`), TOML table headers (`.toml`), Makefile targets (`Makefile`, `makefile`, `GNUmakefile`, `.mk`) and top-level CSS selectors (`.css`), each by a line rule of its own; each row is the anchor `read_file {offset}` and `edit_file {old_string}` are built from; a file with no definitions answers with a sentence, never a refusal |
| `write_file` | `path`, `content` | create or replace a whole file, parent directories included; the answer is one line naming what it replaced; the workspace root itself is refused |
| `list_files` | `path?` | the files under a path, one per line in the walk's own order (the cap ends the walk, so there is no global sort); build and VCS directories are skipped, as is `.mush` — mush's own state, session and pastes and the isolated children's checkouts among it, so a listing is the work and not the bookkeeping (a path under it is still opened by name, and a listing asked for `.mush` still descends into it); capped at `LIST_LIMIT` names with the way past it |
| `usages` | `symbol` | who mentions a symbol as a *word* — alphanumerics and `_` are the word characters, so `held` in `beheld` is not a row — grouped by file, each group's header counting its hits and naming the declaration-looking line (the outline rule's) first; textual and best-effort, with no identifier resolution, no scope and no call graph (a `.` or `::` does not split a needle, so `method` hits `self.method()` and `Type::method`; a comment or a string can be a row), and a miss says how many files were read and counts the ones it could not open, so it never reads as "the symbol is not here"; `path` is deliberately absent — the walk is the whole workspace, and a narrower question is `shell`'s (`rg -n -w`) — and no word toggle exists anywhere: the word is the rule above |
| `shell` | `command`, `description?`, `run_in_background?`, `exclusive?` | a shell in the workspace root, own process group, started at `nice` 10 (§5.6); `description` is an optional at-most-4-word label painted dim as an em-dash subtitle under the call when it is expanded — the compact log never shows it and the command stays the ask; a command that outlives `CMD_DETACH_AFTER` (10 s) detaches into a job by itself and a job is killed after 4h, `run_in_background` starts a job at once (the old `detach` key is still read as an alias), `exclusive` takes the machine lock (§5.6); 120 s timeout (the fallback when the job budget is full), output capped to fit the window, cancellable; a command that writes past the output limit is killed and its result says so |
| `spawn_agent` | `brief`, `title?`, `base?` | a new agent with its own transcript; `title` names its row, and `base` forks a worktree on `mush/<id>` for it (§5.5) |
| `status` | — | your children and your jobs in one listing — your own jobs (running and recently ended) plus the live jobs a direct child started, owner-tagged — with each child's state and branch, each job's state, age and command; `✉` marks a result you have not read; a listing, not a delivery — `wait` hands results over |
| `control` | `id`, `action`, `text?` | stop or message one, naming it as `status` prints it (`2` for a child, `c2` for a job): a job may be your own or a direct child's, a Stop on a child cascades to its descendants, and a job can only be stopped |
| `wait` | `on?` | blocks until every child and every job you own has finished — a direct child's job is not waited on (`status` shows it, `control stop` ends it) — then one digest; returns at once when there is nothing to wait for; a subagent also waits out another agent's machine lock, gives up after 10 minutes, and a message to it ends the wait early; `on` narrows it to one thing, named as `status` prints it — the rest keeps running, but any result you have not read ends the wait too |

The `spawn_agent` row is omitted from a leaf agent's schema, which is what bounds
the tree, so a root has eleven tools and a leaf ten; the `status`, `control` and
`wait` rows are not omitted, because they manage the *jobs* a leaf may run in the
background while it edits. `mush_core::tools::TOOL_NAMES` is the single list of
names, and a test asserts the schemas match it; the depth and fan-out bounds are
`MAX_DEPTH` and `MAX_AGENTS` in `crates/mush/src/agent.rs`.

Tool calls execute as a normal OpenAI function-calling loop: the assistant
message, then one `role: "tool"` message per call, then the next request. Every
call in a batch is answered before anything else happens, because an assistant
message with unanswered tool calls makes most servers reject the whole
conversation. If a model answers without calling a tool, it is done — unless a
child's result or a parked nudge is waiting, in which case the run continues so
the model actually answers it. Transcripts adopted from the UI are **repaired,
not trusted**: the human may have typed while a tool batch ran, and a quit
mid-batch can leave calls with no results; `repair_tool_pairs`
(`crates/mush-core/src/transcript.rs`) moves results back beside their assistant
message and answers whatever is still missing before the request goes out.

### Images

`read_file` is the one *tool* road an image travels by, and it carries it
**inside the tool result**: a message with text and one `image_url` content part
per image, each a `data:` URL of the bytes. The **human has two roads of their
own**, and both end in the same message:

- **A bracketed paste of image paths** attaches the pictures to the next message
  instead of inserting the paths as text — the shape drag-and-drop and a file
  manager's "copy" produce. A paste whose *every* word is an image's path — one
  or several, split on whitespace or newlines — is the human saying "these
  pictures". One bad word — prose, a directory, a missing path, a file that is
  not a picture — makes the whole paste the words it is, so a gesture is never
  half-taken and a paragraph is never hijacked. A paste is never swallowed: when
  a named image cannot ride, the words are inserted as text anyway and the paths
  are the road to a downscale.
- **`Ctrl-V` in the chat pane** attaches the image on the system clipboard: a
  screenshot with no file behind it yet. `clipboard.rs` reads it through
  `wl-paste`, `xclip` or `pngpaste`, on a thread of its own with a deadline, and
  the bytes are saved to `.mush/paste/pasted-<unix millis>.<png|jpg|gif|webp>` —
  the same directory the outside-path copy uses. A reader still running at the
  deadline is killed, and the line names the program, the wait and the road that
  always works (save the picture to a file and paste its path); a picture past
  the cap gets the cap's own refusal. `.mush/` git-ignores itself, so a pasted
  screenshot cannot dirty the tree.

A picture whose file is **outside the workspace** is copied into the paste
directory of the workspace that will read it — the receiving agent's own root, so
an isolated agent gets a copy under its worktree — and that copy is the path the
message carries. The carry is asked again at the send, so a focus that moved
between the attach and `Enter` is copied for the agent that will actually receive
it. The bytes are read, never moved: the original file is the human's, and what
mush promises to keep is the copy. How the paste shapes are read and the bytes
saved: `crates/mush-core/src/workspace.rs` (`pasted_images`,
`save_pasted_image`).

Four facts can refuse an attachment before it is sent — no model at all; a model
the table **states** is blind (`vision: false` in the home config's `providers`,
or a built-in row documenting the model without vision; `Ctrl-P` is the road
named, and stating the fact for an unknown id is the other one); a picture the
window cannot carry; and the box's own bound on picture bytes — because an
endpoint that may reject image parts must not cost a turn to discover it. The
seeing fact is asked at the box, at the wire, and when the request is assembled.
The box and the wire refuse the message; assembly cannot, because the words are
already in the transcript — it drops the image parts from the request alone,
leaves each message's placeholder text standing where its images were, and says
one line naming `/model`. A model the table states nothing about is *unknown*,
and every door lets it through: its pictures travel, and an endpoint that
cannot see them answers with its own error, which is the one report worth
trusting.

A room shortage is said and not refused: an image that does not fit the room the
conversation has left — the history budget minus the system prompt, the
**focused agent's** transcript and the images already waiting in the box —
attaches, and the line says what attaching it costs: the trimmer drops the
**oldest turns** to make room for it, so the words are what is at stake and never
the picture. `/compact` is the road that folds those turns into a summary
instead, and a downscale is the cheaper picture. A picture that outweighs the
whole history budget has nothing to offer but the downscale; the box refuses it,
and a request still over the window where it is assembled is refused with one
line before the wire.

Three facts decide whether an image travels:

- **The format is sniffed, not named.** Png, jpeg, gif and webp are recognised
  by their own first bytes; an extension is a claim by whoever wrote the file,
  and a `data:` URL's mime is read by an endpoint that never sees a name.
- **The model must be stated to see it — or be unknown.** Vision is a per-model
  fact the table states: a built-in row's `ModelSpec::vision` (`deepseek-flash`
  is the one built-in model that states it), or a `vision` annotation under the
  home config's `providers` for a model mush has never heard of. Only a stated
  `false` — a built-in row documenting the model without vision, an annotation
  saying so — is *blind*, and only a blind model is refused at the box and
  dropped from the request. A model nothing names is *unknown*, and its parts
  travel: if the endpoint cannot see them it answers with its own error, which
  is visible and fixed by one line in the home config (`vision = false`), not
  by withholding a picture a seeing endpoint would have read.
- **An image is capped (2 MB) and cannot be windowed.** `offset`/`limit` are
  lines and an image has none, so the refusal names the one road that makes a big
  picture readable: downscale it with `shell` and read that.

How an image is **weighed** (pixels, not bytes), where its dimensions come from,
and how a stored transcript sheds the bytes in place:
`crates/mush-core/src/message.rs` (`Message::content_parts`, `Message::weight`,
`Message::drop_images`) and `crates/mush-core/src/workspace.rs`
(`image_dimensions`). Pictures keep their payloads newest-first while they total
at most `IMAGE_BYTES_KEPT` (8 MiB, `crates/mush-core/src/message.rs`); an older
picture whose bytes no longer fit gives them up and keeps everything else — its
row, path, mime and size, so `▣ name (png · 2.0MB)` still reads the same — and
the model sees the placeholder sentence ("bytes dropped to save room; read the
file again if you need them") where the bytes were. The newest message's own
pictures are never given up, and pricing is still by pixels.

### History budget

A window nobody states is 32,768 tokens — a custom provider's default (the
`custom` row of `provider::PROVIDERS` reads `DEFAULT_CONTEXT_TOKENS`), because
the system prompt and a real screenshot no longer fit an 8k budget. Every
request reserves room for the tool schemas, the reply and a margin, and the
rest is the history budget the run trims and folds at. Before each request the
agent folds or trims, in that order, and always cuts at a **user** message boundary so
assistant/tool pairs stay valid.

Trimming drops information, so it is the fallback, not the first move: once the
transcript is near the budget the agent asks the model to summarize everything
important and continues from `system + summary`, which is what lets a long task
survive a small context window. A fold the window cannot hold is not attempted —
it says so, once per state, instead of paying for an endpoint's refusal. When the
trim cannot make enough room, the newest turn's tool results are dropped in
place, each one saying the call is not lost and the same output is one narrower
call away, and a request that still does not fit is refused before the wire.
Nothing goes out over the window.

`/compact` is the same fold asked for by hand instead of triggered by the window
— one routine, so the two cannot disagree about the summary message or about what
a fold costs. An idle agent folds at once (no run is started; the summary *is*
the result); mid-run the request parks like a nudge and is honoured at the next
message boundary, never between an assistant's tool calls and their results. A
transcript that is already `system + one message` is refused with "nothing to
compact" on the transcript and nothing on the wire, said out loud because a
human typed a command. One line survives a cut in every copy: the sentence
`DROPPED_TURNS_NOTE` gives the model — the oldest turns were dropped, so this
transcript is not the whole conversation — and a copy that appends it is moved
back to the place the dropped turns were.

The three reserved numbers live in `crates/mush-core/src/config.rs`
(`SCHEMA_TOKENS`, `reply_cap`, `history_budget`), and `mush --print-config`
prints what they resolve to for the window in front of you: the reply cap's size
and the name it travels under, the tool schemas every request reserves
(`schemas`), and the history budget they leave (`history budget`). The trim
watermark, the fold's trigger and the dropped-turns note:
`crates/mush-core/src/transcript.rs` (`trim_target`, `compaction_trigger`,
`trim_history`, `place_dropped_note`); a fold's own fit test is
`fold_request_fits` in `crates/mush/src/agent.rs`.

---

## 4. The message box

No editor. The one text field is the message box, and it behaves like every other
terminal input: a cursor, arrows, `Home`/`End`, `Backspace`/`Delete`. Edits land
on **grapheme cluster** boundaries (`unicode-segmentation`), so a combining mark
or a ZWJ emoji is one keystroke, and the view is measured in display columns
(`unicode-width`, through `unicode-truncate`), so a CJK glyph takes two. Past the
pane width the box scrolls horizontally instead of clipping its tail: `…` marks
whichever edge is elided, and the cursor is always on screen.

`Shift-Enter` and `Alt-Enter` put a newline in the message instead of sending
it, and `Shift`/`Alt` with `↑`/`↓` move the box's cursor a row — the display
column it had is kept, clamped to the row it lands on, the way a wrapped editor
clamps — where the bare `↑`/`↓` keep scrolling the transcript. A terminal that
encodes keys the legacy way reports neither shift, so at startup mush asks once
whether the terminal speaks the keyboard protocol and pushes its disambiguating
flags only when it answers yes; on a terminal that cannot, or does not answer,
`Shift-Enter` arrives as a plain `Enter` and sends, and `Alt-Enter` is the
spelling that is always there. Under tmux the query and the flags travel only
with tmux ≥ 3.2 and `set -g extended-keys on` — old tmux, or a session that has
not turned it on, is the same quiet `Shift-Enter`-sends case. mush pops the one
frame it pushed on the way out; what `stty sane` and `reset` cannot be counted
on to undo after a hard death — any `SIGKILL`, or the third signal press — is
that push itself: termios and the screen come back, the flags do not, because
the stack is the emulator's and lives per window. The pop, typed at the shell
that is left, is `printf '\033[<1u'`; a fresh terminal tab is the other road.

**Keys and commands.** `mush --help` prints exactly these two tables, and so do
the blocks below (a test fails while either is stale):

<!-- generated: keys (blessed by MUSH_BLESS_DOCS=1 cargo test -p mush --bin mush app::keys::tests::the_keys_block_matches_the_code) -->
```
  anywhere:
    Ctrl-Q               quit (a second press confirms while work is running)
    Ctrl-C               stop the focused agent
    Ctrl-X               stop every running agent
    Ctrl-N               start a new chat (a second press stops every agent, drops every transcript)
    Ctrl-P               model picker
    Ctrl-T               show or hide the model's reasoning
    Ctrl-O               the compact log: one line per tool call (a failure always shows)
    Ctrl-F               the focused pane takes the whole screen, and back
    Ctrl-Y               select the transcript: Enter copies, Esc leaves
    Tab / Shift-Tab      cycle panes (agents, chat)

  in a picker:
    Enter                take the selected row
    Esc                  close the picker
    j / k, ↑ / ↓         move down / up the list
    g / G, Home / End    first / last row
    PgUp / PgDn          page the list

  selecting (Ctrl-Y):
    ↑ / ↓                the cursor one line older / newer
    Shift-↑ / Shift-↓    the same move, keeping the selection
    PgUp / PgDn          ten lines at a time (with Shift, keeping the selection)
    Home / End           the oldest / newest line
    Enter                copy the selection, or the cursor's own line
    Esc                  leave without copying

  agents pane:
    ←                    the selected agent's parent
    →                    the selected agent's first child
    Enter                show the selected agent's transcript
    j / k, ↑ / ↓         move down / up a row
    g / G, Home / End    first / last row
    PgUp / PgDn          page up / down the rows
    c                    cancel the selected agent
    Esc                  back to the root agent

  chat pane:
    Enter                send the message
    Ctrl-V               attach the image on the clipboard
    Shift / Alt-Enter    new line in the message
    letters and symbols  type into the message box
    ← / →, Home / End    move the box cursor
    Shift-↑ / Shift-↓    move the box cursor a row
    Alt-↑ / Alt-↓        the same move, where the terminal reports Alt
    Backspace / Delete   delete in the box; at the start of the box, Backspace pops the newest attachment
    Ctrl-U               clear the words in the box, keeping the images
    Ctrl-Z               put back the words and images the box last lost
    ↑ / ↓, PgUp / PgDn   scroll the transcript
    Esc                  clear the box and its attachments
```
<!-- /generated: keys -->

<!-- generated: commands (blessed by MUSH_BLESS_DOCS=1 cargo test -p mush --bin mush app::commands::tests::the_commands_block_matches_the_code) -->
```
    /provider [deepseek|custom]  switch provider, or pick one from a list
    /model                       pick a model from the endpoint's list
    /url <url>                   point at another OpenAI-compatible endpoint
    /key [SECRET]                show the API key in use, or set one (saved to the home config)
    /models                      refresh the model list from the endpoint
    /context [N|auto]            say the window's size and road, state one, or auto for the table
    /compact                     fold the focused agent's conversation into a summary
    /notes                       read every note about the focused agent, in full
    /glyphs [ascii|symbols]      show the mark each tool wears, or paint them in ascii
    /help                        list the keys and these commands
    /quit                        leave mush
```
<!-- /generated: commands -->

A paste whose every word is an image's path attaches them all (§3), and anything
else is text and lands in the box as it always did. The attachments are painted
as dim `▣ path (format · size)` rows above the text — one per image, at most
three, fewer when the box has less room, the last of them counting the rest when
there are more — and they travel with the send: `Enter` on an empty box with an
image attached is still a send, because the picture *is* the message. A send that
does not land puts the words and the images back in the box, and `Esc` clears
both.

The box's losses have roads back. `Backspace` at the very start of the box —
index zero, not the start of the wrapped line the cursor happens to be on — pops
the newest attachment, so a picture can be taken back while the words that go
with it stay. `Ctrl-U` clears the words and keeps the images. `Ctrl-Z` puts back
what the box last lost, wherever it went: a pop restores the image, `Ctrl-U` the
words, and `Esc` the words and every image — one slot, not a history, and a send
spends it, so a message that has been sent cannot come back on a keystroke.
Nothing that arrived after a loss is taken away by the key that restores it.
`Esc` says what it cleared and names the road back (`cleared the box and 2
images · Ctrl-Z puts it back`).

A `Enter` pressed while the agent on screen is *running* does not put the human's
line anywhere yet — it paints it at once and lands it where the model reads it.
The line is a dim `you › ` row with `queued` at the pane's own right edge (the
column a tool row's measure stands in), pinned under the window like the foot,
until the turn in flight is over: the assistant reply already on the wire comes
first, then its tool results, and only then the words — the message boundary at
which the actor folds a nudge in (`Chat::queue_message`). A run that ends without
another turn (a failure, a stop, a `CutOff`) lands them at the transcript's end
anyway, and the session's record carries them from the moment they are sent, so a
crash between the send and the boundary cannot lose the request. The bar says
nothing on such a send: the pane's own row is the acknowledgement, and
`noted — folded in as the agent continues` claimed a fold that had not happened.

`Enter` in the agents pane moves the *view*, not the keyboard: the row's
transcript replaces the chat pane while the keys stay in the tree, and `Tab` is
what puts them in the box, where typing reaches the agent on screen. A page is
ten rows in every list — the picker's, the tree's, the select mode's cursor
(`PAGE`, `crates/mush/src/app/keys.rs`). The conversation is the one exception,
because it is the surface read in bulk: `PgUp`/`PgDn` there move four fifths of
the rows the transcript's pane is showing, resolved from the frame the painter
lays out (`App`'s chat page). `Ctrl-F` is the frame's version of the same
question — the focused pane takes the whole screen — and because `Tab` already
cycles the focus it is what switches which pane that is. A hidden pane keeps its
facts on screen: with the agents pane a zero rect, its `N working` / `N jobs` /
`N waiting` counts move into the conversation pane's title; the hidden-row counts
(`▲N`/`▼N`, `+N more lines`) stay behind.

**The mouse.** mush takes the mouse — it used to leave it to the terminal on
purpose (finding K3): the terminal's own drag-to-select was worth more than a
wheel notch, and `Ctrl-F` / `Ctrl-Y` were built to scope a selection to one pane
without it. The human asked for clicks, so the trade is made the other way and
its price is said out loud: a *plain* drag is mush's own input now — the mode set
takes press and release and no motion, so the press acts where it lands and the
drag itself is never seen — and selecting cells is the terminal's bypass key,
`Shift`+drag in most terminals. `Ctrl-F` is still the road to a rectangle of one
pane, and `Ctrl-Y` still copies the transcript's *source* lines.

What a left click does is move what the keyboard also moves — with one verb the
keys have no target for. It puts the keyboard in the pane it lands on, the way
clicking a window does. A tree row selects that conversation — the cursor goes
to the clicked row, so `j`/`k` carry on from there — and a picker's row walks
the picker's cursor (picking waits for `Enter`: a pick writes a session or a
config, and one click is not that decision). A click on a tool call's own row —
its header or its details, or the payload of the result it answers — opens or
closes *that* call: the rows the compact log hid appear, the call's own block
and nothing else, and a second click closes it back. Every other call stays in
the fold the conversation has it in, and `Ctrl-O` still folds and unfolds all of
them at once. There is no key for one call because the keyboard's only cursor
over a transcript is `Ctrl-Y`'s, which walks source lines: a call's header is a
row the call grid paints and not a line of the transcript, so `Enter` on it
would need a second derivation of the grid — the drift the click avoids by
resolving against the frame. A click in the message box focuses the chat pane
and does not move the box's text cursor. The bar and every border are nobody's,
and a click there does nothing at all. Nothing is painted for the mouse — no
hover highlight, no pointer glyph — so the feedback a click gets is the frame
the panes already paint.

A wheel notch is three rows of whatever is under the pointer: the transcript
(older up, three at a time), the tree's cursor — that pane's window *is* the
cursor, so a notch walks it the way `j`/`k` do — or a picker's list, which is
modal and takes a notch wherever the pointer is. The keys are still the exact
road: `↑`/`↓` move one row and `PgUp`/`PgDn` a page. The wheel has no row in
the key table below because it is not a key; the mode set it needs is taken by
hand in `crates/mush/src/main.rs` (`take_mouse`: 1000 and 1006, not the
library's 1002/1003/1015), and the handler is `crates/mush/src/app/mouse.rs`.

The transcript is not only the human's words, and it says so. `you › ` marks a
line the human typed — and only a line the human typed: a subagent's brief opens
its pane as `brief › `, a parent's `control` message arrives as `parent › `, and
a folded result (`#1 done: …`) is mush's own report, marked `· ` like the other
lines mush writes. And the text itself is untrusted: a model reply, a tool result
and a tool call's arguments are defanged before they are painted, so an
`ESC ]0; …` in them cannot rename the terminal window and a `CSI 2J` cannot
repaint the frame they are drawn on. A model's *reply* is read one more way: each
source line is parsed as a small, additive markdown view — line-local except for
a table, whose columns are a fact about the whole block and which the walk reads
and paints as a block — `**strong**`, `*emphasis*`/`_emphasis_` (a span's
content is read again, so emphasis nests), `` `code` ``, `~~strike~~`, one to
three `#` headings, list markers kept with a wrapped row hung under the item's
own text, `> ` painted as a `│ ` bar, `[ ]`/`[x]` as `☐`/`☑`, three or more
`-`/`*`/`_` as a rule across the pane, fenced code, links as `text (url)`, and
tables — the delimiter row names each column's alignment and each column is
sized to its content under a fair share of the pane: no column takes more than
the pane's room split evenly for one unbreakable token (a longer token breaks
inside its own column), a short column stops at its widest cell, the room the
short columns cannot use goes to the columns whose words still need it, and a
table narrower than the pane stops at its content instead of stretching to it —
each cell wrapping inside its own column, and a blank row between two body rows
when either of them wrapped — and painted in the reply's styles, with only the
scaffolding a view
does not read (a heading's `#`s, a quote's `>`, a checkbox's brackets, a table's
pipes and delimiter row, a fence's two lines) left unpainted. It is
deliberately not a document renderer — no paragraph reflow, no nested lists, no
HTML — and it changes no bytes: tool results and `shell` output, the
human's own lines, briefs, notices and the model's reasoning rows are painted
raw, so a `#` there is a comment and an `*` a glob. What the copy road hands
another program is the *source* lines of a reply, never the painted screen. Both
rules live in `crates/mush-core/src/text.rs` (`sanitize`, `markdown_rows`).

`Ctrl-Y` is that copy road. The terminal's own selection is a rectangle of
screen cells, and a drag reaches it through the terminal's bypass key now that
mush takes the mouse (Shift+drag in most of them); the mode is a cursor over
the transcript's **source** lines instead. `↑`/`↓` move it one line, `Shift`
holds the selection while it moves, `PgUp`/`PgDn` ten, `Home`/`End` jump to the
oldest or newest, `Enter` copies and leaves, `Esc` leaves without copying. While
it is open the mode has the keyboard — a letter is not typing — and `Tab` leaves
it for the pane cycle. What lands on the system clipboard is `Message::text()`,
exactly: the selected source lines joined with the newlines they have, so a soft
wrap never becomes one, a tab is a tab, a folded block — a tool result, mush's
own report about a child or a job, and the brief a child's pane opens with — is
copied whole even past the eight rows the pane paints of it, and a picture a
saved transcript shed copies as its placeholder. A copy that cannot reach the
clipboard says so in the bar instead: no writer on `PATH` names what to install,
and a writer that never takes the text is killed at the deadline and reported,
not waited on. The bar says `copied 12 lines from #1's reply — 1,284 bytes` once
the clipboard has taken the text.

A thinking endpoint's own reasoning is painted above the turn it decided, dim and
marked `⋯ `, one block per assistant turn — once `Ctrl-T` asks for it: mush
opens with the reasoning hidden, and the key is how the block is read. It is the
endpoint's
`reasoning_content` for that turn and nothing else: it is already stored with the
turn in `.mush/session.json` and replayed with it on the next request — a
thinking endpoint refuses a replayed turn without it — so the block adds a *view*
of what the request already carries. `Ctrl-T` shows or hides it in every pane;
the toggle writes nothing, sends nothing and is not stored, and a new chat keeps
whatever the human chose. A reasoning that trims to nothing paints no row at all.

Mush opens in `Ctrl-O`'s compact log: the conversation folded to one row per
tool call; the key brings the rows back, and a second press folds them away.
Either key leaves a pane scrolled away from the bottom where the human was
reading: the row at its bottom edge is the same source row afterwards, because
a held window is a count of rows and a fold is exactly what changes them.
The key is the *conversation's* scope of the fold, and not the only one a call
has: a click on one call's own row opens or closes that one call and leaves
every other call where `Ctrl-O` put it, so a conversation can hold one block
open while it is otherwise folded (the mouse's own verb, above). The call's row
is the *same row in both views* — the pane's call grid — and the compact log
differs only in what follows it: a header, no details, no payload.

The grid is a function of the pane's width alone, because a turn is often a
single call and a column that lines up only inside one message lines up with
nothing: an outcome column of `(width / 3).clamp(12, 28)` columns on the right,
the `→` at `width - outcome_w`, two columns of gap before it, and the ask in
what is left after the call's own **mark** — the tool's glyph and the space
after it, two columns wide, measured rather than assumed so a wider glyph moves
the ask and nothing else. Where the ask's column would fall under fourteen
columns the outcome moves to a row of its own, under the ask and in the same
outcome column, and the ask takes the pane — an outcome is never dropped.

**The outcome column is two sub-columns.** The **verdict** sits at the arrow,
left-aligned and in the tone's colour, and it is news only: `exit 3`, `4 hits`,
`3 hunks`, `#198 messaged`, `#2 still running`, `no children and no jobs`. The
**measure** — what the payload the call produced counts and weighs — is
right-aligned at the pane's own right edge, dim: `45L 1.2KB`, `12L 812B`, `4
hits 62B`, `47 files 2KB`, `37 defs`. The two writers are the one measure read
from the **ask** and not the result, because their results are one sentence each
and never weigh the text they wrote: an `edit_file`'s row weighs the bytes of
the strings its `edits` carry (`2 hunks 1.2KB`), a `write_file`'s the bytes of
its `content` (`41L → 3L 812B`), and a call whose result has not landed — or
whose result came back a refusal, which wrote nothing — has no measure at all. A
row with nothing to weigh leaves the measure column empty — the sentence tools
(`status`, `control`, `spawn_agent`, `wait`) — and a row whose result carried
only a payload and no news keeps the arrow and leaves the verdict's columns
empty, because the arrow is the column's own mark — and the same row one rung
down the pane paints `→ 4 hits`. Both columns are functions of `width` alone.

**The units.** A line count is `123L` and a byte count is `900B`/`340KB`/`1.2MB`
— no space inside a unit, one space between the units of a clause — while a
count of *things* is a number and a word, from a closed list of nouns (`4 hits`,
`47 files`, `37 defs`, `3 hunks`; a single one drops the `s`), so no tool can
invent a seventh spelling beside its own reader. A count is a floor and says so
with a `+` on its own unit where the payload was cut: `62L+ 812B`, `4+ hits`,
`400+ files`. A windowed read is honest about the whole file it was taken from
— `60L/812L 2KB`, the window's lines over the file's own.

**The rung.** Both clauses are painted only where the pane's box holds them both
**whole** — `verdict + 2 + measure <= outcome_columns()`, the verdict's ten
columns, the two of air, and the narrowest measure a payload produces — and the
box reaches that eighteen at **60 columns** of pane. Under it every call paints
one clause rather than two columns of crumbs: the verdict where the result has
one (`→ exit 3`), the measure's own count where it has only that (`→ 4 hits`),
and a pair that does not fit falls back whole. A verdict is never crushed to
make room for a measure: the clauses are each cut with `…` from the right (the
first clause is the one that matters), and the ask is cut or wrapped by its own
rule — the paragraphs below.

The ask is built from the call's own arguments — a path shown relative to the
workspace, a read's window (`text.rs 1408→1530`), a command's leading `cd <dir> &&`
(below) and its trailing output shaping (`2>&1`, `2>/dev/null`, `| cat`,
`| head -N`, `| tail -N`) stripped, because what the shaping cost is already in
the payload's line count. A shell call's optional `description` is decoration,
not the ask: the command stays what really ran, and the compact log never
paints the description at all. The unfolded view paints it as a dim em-dash
subtitle row directly under the call's header, in the mark's blank rather than
the `│ ` gutter — so every gutter row below it is output or a detail —
trimmed to at most four words (`…` says the model wrote more) and cut to the
pane's columns with `…`, its dash and blank kept; below a tiny floor of word
columns the row is dropped whole, and it is never stage-split on its `;`, `|`
or `&&`. A `wait` names the one target it waited on (`⧗ #2`, `⧗ c3`) and a bare
`⧗` waits on everything; a `spawn_agent` reads as the child's `title` where it
was given one and as the brief's first line where it was not (`↳ table layout
fixes`); a command that ran in the background or exclusively says so, dim,
after its ask (`❯ cargo test · background`). The mark is the row's one bright
thing and the call's named target keeps the ask's colour — a path, a symbol, a
command's program per stage — while what *qualifies* it goes dim: a read's
window, a command's arguments, those flags. A call
whose arguments as sent are 300 bytes or more wears their size after the ask,
dim and parenthesised — `❯ python3 - <<'PY' (3KB)` — and the marker is reserved
**before** the ask is cut, so a long command's own size is never eaten by the
very cut it explains.

**The compact log's cut ends at a seam.** Where the ask does not fit its one row
and its line has stages, the row paints the stages it holds whole, the next
stage as far as the row goes, and the count of what it left:
`❯ wc -l tools.rs ; grep … ; +2 stages`. The count is the shell's own split
(`;`, `&&`, `||`) and never an estimate, one stage is spelled without the `s`,
and a command with no separator keeps the plain cut with its `…`. A cut never
ends on an operator the row then has nothing behind: that operator gives way to
the `…`, because a row ending in `;` would say the line stopped there. And where
the count's own words cannot fit the row whole — or would leave no ask beside
them — the plain cut is painted instead, because a count the pane cuts is not a
count.

**The unfolded view wraps the ask; it never cuts it.** `Ctrl-O` gives the ask
the rows it needs and breaks it where the shell broke it: a `;`, `&&` or `||`
stage starts a row, the operator that ends a stage is the last thing on its own
row, and a continuation row hangs under the mark — the row's own blank head,
the columns the mark took — so a wrapped chain reads as the stages the shell
ran. A `|` is not a seam: a pipeline is one thing and keeps its row. A word
wider than a whole row is split between rows rather than cut, because the
unfolded view drops no byte of the ask, and an ask the ask's column *does* hold
is one row in both views. Below the mark and four columns of ask the column
gives up and the compact cut is what is left, rather than a column of letters.

**Where a command ran.** A command's leading `cd <dir> &&` is *where* the line
ran and not what ran: the ask drops it, and the row wears the directory at its
head, dim and bracketed — `[.mush/wt/198] ❯ wc -l note.txt`. The workspace
root's own `cd` (and the `.` that is any directory) leaves nothing at all,
because every command already runs there, and a directory inside the workspace
is shown relative to it. Any other `cd` — a second one, one behind another
command, one with no `&&` after it — stays in the ask where the model wrote it.

**The script a call carries.** A `shell` whose first line opens a heredoc
(`python3 - <<'PY'`, `git commit -F - <<'EOF'`) holds its real work in the
arguments' later lines, which no row of the ask can show: the unfolded view
paints the body under the call at the call's own gutter, dim, behind one row
that says what it is — `│ script 40L · input, not output` — and folds it by the
payload's own rule (the first three rows, `… N lines …`, the last four),
because the body is the command's *input* and not its output. The compact log
paints none of it: its one row is the whole design.

**The text a writer's ask carries.** An `edit_file` and a `write_file` are the
two calls whose ask *is* text — a replacement, a whole file — and the unfolded
view paints it at the same gutter, dim: each edit's replaced lines behind `−`
and its new lines behind `+`, in the order the tool applies them, under a lead
row that counts them — `│ diff 2 edits · +4−3` — and a write's content whole
behind one that says what it is — `│ write 41L · content, not output`. It is the
ask as it was sent and **not** a diff of the file: the arguments carry no line
numbers and no surrounding text, so no hunk header is invented and no context
line guessed at, and whether the replacement matched is the verdict's own news
(`3 hunks`, or the `error` a refusal wears, with its `! error: …` row below). A
write's lines wear no `+`, because there is no old text they were measured
against. Both blocks are folded by the payload's own rule, with the lead row's
counts read from the whole strings, both are painted whether the call landed or
failed, and the compact log paints neither: its one row per call is the whole
design.

The verdict is read from the result's own sentences: an exit code and the
command's own time (`exit 1`, `5s`), a wait's delivered `#185 done`/`#c2 done`,
the words that outranked it (`user spoke`, `parent spoke`), mush's own `nothing
to wait for`, a read's `outline` where the unbounded read was answered with a
sketch, and the one word `error` for every failure — its own `! error: …` row is
painted under the call, so the sentence is not said twice — while a cancellation
keeps saying what it is. The tone colours it: clean green, failure red,
in-flight or unknown dim. **A clean end is not news**: `exit 0` is dropped and
the measure keeps what the command did (`41L 604B`), while a failure keeps its
verdict, and a clean command with nothing else to say — no output, no time worth
a clause — has no outcome at all and keeps its ask alone. A call whose result
has not landed yet says how long it has been running instead, `→ … 12s`, dim,
off the same clock the tree's own activity row reads.

In the unfolded view the facts the verdict and the measure do not carry are
painted under the call's header, dim, at the two columns the header's mark
stands in — a read's `of 9000L`, a usages answer's
`declaration at src/a.rs:12`, a command's `stderr
2L`, a spawn's `mush/188 · .mush/wt/188`, the text a writer's ask carries
(above), a shell's `description` subtitle — and a result's payload is painted
at that same `│ `, every row of it, so a wrapped line of output hangs visibly
under the row it continues. In the unfolded view one blank now stands *inside*
a call — between the call's header block (ask, subtitle, detail rows) and the
result's `│ ` payload block — and that is the boundary between the call and
what it printed: a failure (`! error: …`) keeps its mark and gets no leading
blank, and a batch of results gets one blank before its first payload and none
between the payloads. A turn that said words closes them with the blank
**before** its own calls, so prose is never glued to the call above it, and the
closing blank stays after the last result of a run; the compact log still
paints neither the payload nor any blank, and a result's one kept row there is
the failure row, so consecutive call turns read as one dense list. mush's own
report of a spawned child is not painted under its
call at all: the row already says `#185 on mush/185` and the detail row names the
worktree, so a spawned child is one row. A read's payload wears its file's own
line numbers where the call named a
window — `1408: pub const IMAGE_FILE_CAP: …` — and no numbers where the payload is not the file's lines: an unbounded
read, an outline's answer, a picture's label and a failure have no first line to
count from, and a number that might be wrong is worse than none — the same
reason the trailer mush appends (`[mush: lines 1408–1530 of 9000 — read on with
offset=1531]`) wears the number column's blank and no number of its own. mush's
own report about a child or a job and another agent's words are one row each,
and a block the fold clips shows its first three rows, a `… N lines …` row and
its last four — an output's end is where its answer usually is, and the eight
rows a dump gets are the same eight; the compact log's one-row reports, with no
room for a tail, keep the older `… +N more lines`, whose count is everything
behind it. So only what was actually spoken keeps whole words: the human's lines
and the model's reply, which the fold never touches. Like `Ctrl-T` the key
writes nothing and is not stored, and the same press brings every row back — a
restart opens compact again, because the launch view is the default and not a
remembered one. Two rows
stay in both states,
because a hidden failure would be a lie about what happened: a failed result's
own `! error: …` row and a `#1 failed: …` report.

Each tool's call wears one glyph *instead of* its name — `▤ src/a.rs 5→7`, `↥
"held"`, `❯ cargo test`, `↳ #2 on mush/2`, `⧗` — so the row reads as the
mark and the ask it made, and a result's payload
stands at that mark's own width, so a call and its output read as one block.
The table is the tool's: `read_file ▤`, `write_file ✎`, `edit_file ±`,
`list_files ▦`, `usages ↥`, `shell ❯`, `spawn_agent ↳`, `status ◐`,
`control ⇄`, `wait ⧗`, `outline ≣`, and `⚙` for a name no tool answers to (the
model can invent one); each mark is one glyph and one space, and every glyph is
one column to the terminal as well as to the layout. No mark is an
East-Asian-Wide codepoint, which a terminal paints two columns wide while the
row measured one — the trigrams `☷` and `☰`, `outline`'s and `list_files`'
first marks, did exactly that, and the tail of a long ask's measure sat on the
conversation pane's border until a resize repainted the screen. That one column
is what lets a result — carrying a call's id and not its tool's name — paint
its payload under a blank of the same width. A name no tool
answers to keeps the generic mark *and* its own name — `⚙ frobnicate x` —
because `⚙` alone would say nothing about a call mush has never heard of. A
terminal whose
encoding cannot be shown to carry UTF-8 gets the **ascii rung** instead: `R`,
`W`, `E`, `L`, `U`, `$`, `+`, `S`, `!`, `.`, `O`, and `#` for an invented name, one
seven-bit mark per tool, so a font or a locale that mangles `⧗` still shows
something for the wait. The rung is the locale's answer — the first non-empty
of `LC_ALL`, `LC_CTYPE`, `LANG`, with `utf-8`/`utf8` anywhere in it (case-blind)
saying the symbols and everything else, including a shell that exported no
locale at all, saying ascii — and `/glyphs ascii` / `/glyphs symbols` overrules
it for the session; `/glyphs` alone opens the table: one block per tool, the
glyph, the tool's name and an example of the row it wears, painted by the grid's
own arithmetic at the popup's width — the outcome's own stacked row included,
under the head, where that width cannot hold the ask and the outcome together.
The switch is a **view**, like
`Ctrl-T` and `Ctrl-O`: it writes nothing, is not stored, and outlives the chat
it was made in — the settings road the tree's fold numbers are waiting for is
where it will live next.

---

## 4.5 The screen

Beyond editing, the UI has one job: answer three questions without typing
anything, at whatever size the terminal is.

| Question | What answers it |
|---|---|
| What is each agent doing? | its `Phase` and the instant it began — the glyph and the activity text are the same fact twice read |
| Where is its work, and on what branch? | the row's isolation mark and line delta, the branch itself in the focused row's footer — kept ahead of the activity and the title when the columns run out |
| How much has changed? | one cached `git diff --shortstat` per branch, measured against the parent's branch |

**R0 — derive, don't store.** An agent has a `Phase`
(`Idle · Thinking · Activity(label) · Compacting(kind) · Cancelling · Stopped ·
CutOff · Done · Failed`) and the instant it began; the row glyph, the activity
text and the bar are derived from those every frame. `App::status` is a typed
line with a lifetime: an `Info` line fades, an `Error` stays, and work in
progress is never stored at all — which is what makes `✓` on an idle agent and a
lingering `thinking…` impossible rather than merely fixed.

**R1 — ranked fields, then a footer.** A row spends its columns in this order:
state (`glyph · id`), then the marks, then the isolation mark with `+add −del`,
then the activity with its age, then the title — facts that exist nowhere else
survive longest, and the title yields first because the footer and the transcript
carry the brief in full. The title is derived from the brief (a given `title`
first, else the brief's first line's first path-like word, else its first
non-filler word — `deep.txt`, `lexer`), so two briefs that share that word paint
the same title; give a child a `title` where the rows must read apart.

A row does not spell a branch name: `#198` already names `mush/198`
(`git::branch_name`), so an agent **working in a checkout of its own** wears one
column instead — `⎇`, `b` on the ascii rung — and only while its run is in
flight (`node.branch.is_some() && node.phase.is_busy()`). A landed row's branch
went with its checkout (`AgentTree::mark_reclaimed`), and a row at rest with a
kept worktree is named by the focused row's footer, where the worktree path and
the `git diff` that reads it live too. The `place` is **pieces**
(`PlacePiece` in `crates/mush/src/app/screen.rs`): the mark, the line delta, the
job count — and `mush_core::text::fit_row` spends them whole, so a narrow pane
drops `+2157−407` or paints it, never `+21…`.

The selected row's full
facts get a footer under the list, up to three lines when the pane is tall and
one when it is compact, isolated agents included (`.mush/wt/2 · git diff
HEAD...mush/2` — git's own spellings).
The pane's title totals the tree (`agents · 2 working · 1 waiting · Σ +324 −40`
— each count named, each agent in exactly one). `fit_row` is
`crates/mush-core/src/text.rs`; the derivation is `App::rows` in
`crates/mush/src/app/screen.rs`.

**R2 — one bar, two lines.** Line one is one word chosen by rank: an alert (a
failure, the quit prompt) beats the tree's own line (a napping root that will
resume by itself), which beats a said line (a stop, a job's report, a command's
answer), which beats the idle hint. It is forbidden from showing what a row or
the transcript already carries. Line two (on terminals at least **24** rows tall)
is the stable facts: the left group `host │ cwd │ branch` and the right-aligned
group `model · provider · ctx`, each cell dropped whole when the terminal is
narrow — the right group from its left first (`model`, then `provider`, then
`ctx`), then the branch; the host and the workspace path are the floor:

```
 odin │ ~/p/mush │ master ±3 +12−3    deepseek-flash · deepseek · ctx 12k/430.5k (fold 387.4k) ~500k
```

The host wears a stable hue hashed from its hostname into the same palette as
the workspace accent, the cwd is bold with no colour of its own, and the branch
and the right group stay dim. `±3` counts paths with uncommitted changes,
`+12−3` the line delta against `HEAD`, and the meter weighs the conversation
against the history budget the run trims and folds at, where the fold's trigger
sits inside it, and the window itself: the one-column mark names the road the
number came by — `~` assumed from mush's model table, `≈` advertised by the
endpoint's model list, `≤` named by the endpoint in a refusal, and no mark when
you stated it yourself (`--print-config` and `/context` name the road in words).
`full` marks the budget and `over` one byte past it. The ranking is
`chat::Rank`; the line is `screen::facts_line` and its layout is
`screen::facts_layout`.

**R3 — size tiers with a floor.** `w<40 || h<10` → a single notice, centred on
both axes, that always names 40×10, and below it every key is refused except
`Ctrl-Q`. `w<80 || h<20` → **compact**: the agent strip on top, chat below.
`h≥24` → the two-line bar; the transcript is capped at 110 columns however wide
the terminal is, and the agent pane at 50. The tiers are `App::screen`.

**R4 — truthful glyphs.** Every mark a row can wear, rendered by the code's own
row painter, and a whole frame at 100×28 with one row per mark:

<!-- generated: marks (blessed by MUSH_BLESS_DOCS=1 cargo test -p mush --bin mush ui::tests::the_marks_block_matches_the_code) -->
```
 · #0 idle
 ◐ #0 thinking  thinking 3s
 ◐ #0 working  edit_file src/lib.rs 12s
 ≡ #0 compacting  compacting 2s
 ⧗ #0 waiting  waiting on results 3s
 ⊘ #0 cancelling  cancelling 0s
 ⊘ #0 stopped  stopped · re-send to resume
 ⚠ #0 cut off  cut off · nothing committed
 ✓ #0 done  wrote README.md
 ✗ #0 failed  no route to host
▶◐ #0 the focused row  thinking 3s
 ◐ #0 lexer  ⎇ +12−3 ⚙1  edit_file src/lex.rs 3s
 ✓ #0 ✉ result unread  wrote README.md
 · #0 ✉2 two reads owed
 ✓ #0 ⚮ parent gone  wrote src/lex.rs
```
<!-- /generated: marks -->

<!-- generated: frame (blessed by MUSH_BLESS_DOCS=1 cargo test -p mush --bin mush ui::tests::the_manual_frame_matches_the_code) -->
```
┌ agents · 3 working · 1 waiting─┐┌ mush ──────────────────────────────────────────────────────────┐
│▶◐ #0 ✉2 root  thinking 4s      ││you › make the tree show every state                            │
│   ⧗ #1  waiting on results 3s  ││                                                                │
│     ◐ #2 tests  ⎇ +324−40 ⚙1   ││mush › Spawning the children.                                   │
│   ✗ #3 probe  no route to host ││                                                                │
│   ⊘ #4 run                     ││↳ tests probe                              → #2 on mush/2       │
│   ⚠ #5 build                   │││ mush/2 · .mush/wt/2                                           │
│   ≡ #6 fold  compacting 2s     ││⧗                                          → #2 still running   │
│   ✓ #7 ✉ docs  wrote README.md │││ wait timed out — #2 still running                             │
│   ✓ #8 ⚮  wrote src/lex.rs     ││                                                                │
│                                ││· #3 failed: no route to host                                   │
│                                ││                                                                │
│                                ││mush › Every mark is on a row above.                            │
│                                ││                                                                │
│                                ││                                                                │
│                                ││                                                                │
│                                ││                                                                │
│                                ││                                                                │
│                                ││                                                                │
│                                ││                                                                │
│                                ││                                                                │
│                                ││                                                                │
│                                │└────────────────────────────────────────────────────────────────┘
│                                │┌ message ───────────────────────────────────────────────────────┐
│                                ││›                                                               │
└────────────────────────────────┘└────────────────────────────────────────────────────────────────┘
 chat  spawned #8 (orphan) — its parent was reaped
 odin │ ~/p/demo │ master ±3 +324−40                deepseek-flash · deepseek · ctx 12k/430.5k ~500k
```
<!-- /generated: frame -->

In one line each: `·` idle/never ran, `◐` running, `✓` finished, `✗` failed,
`⚠` a run that was cut off (the process went away with it, or the actor's thread
did, and nothing was committed), `≡` a conversation being folded, `⧗` a run
parked on somebody else's result (`wait` — the icon a glance reads says the same
thing the row's words do, `waiting on results 3s`), `⊘` a cancel in flight or a
run that landed stopped, so a guard-stop is not dressed as a failure, `✉` a
result a parent has not read, `✉N` the ones from an agent's own children, `⚮` a
row whose parent the history window has reaped (it is drawn under its nearest
surviving ancestor — the root when none of its own survive — at that ancestor's
depth plus one, dim, and the mark is what says its own parent is not the row it
sits under; how many children a parent keeps is `CHILD_HISTORY` in
`crates/mush/src/app/tree.rs`), `▶` the focused agent, `⚙N` jobs on their owner's
row, and `⎇` (`b` on the ascii rung) a run in flight in a checkout of its own —
the branch name it replaces is `#id`'s own `mush/<id>`. A running agent with
children out wears *no* count of them: the children's own rows say they run, and
the title's `N waiting` counts the agents at rest with work out. Tool calls are
`mark summarized-args`: each tool's own
mark, from the glyph table in §4, stands in for its name, and only a name no
tool answers to still spells one — `⚙ name args` (never raw JSON, the tools that
steer a run included: `⇄ #4 message "…"`). The transcript paints a call as its
digest row — the ask the call really made (a read's window,
a command without its redundant `cd` or its output-shaping tail, a wait's one
target) and, in the pane's own outcome column, what came back: the **verdict**
at the arrow and the **measure** — what the payload counts and weighs, in the
pane's units (`123L`, `2KB`, `4 hits`), or, for the two writers, the bytes the
ask itself carried — at the pane's right edge, `▤ text.rs
1408→1530    →    123L/9000L 4KB`; the pane's width decides whether both fit
(the rung this section's own paragraph names). It is the same row in `Ctrl-O`'s compact log, the view mush opens
in, which hides the details and the
payload under it. Notices are neutral `·`
unless something actually failed (`!`).

The cursor row is the one wearing the pane's selection colour (the workspace's
own hue, below); there is no separate marker glyph, because the row's own `▶`
already says which agent the chat pane is showing.

**The hue.** Two mush windows on two workspaces are told apart by one hue per
workspace: the path decides it, and the *chrome* wears it — the focused borders,
the picker's frame and its selected row, the message prompt, the bar's badge, the
selected agent row, an activity line, and the select mode's cursor band and its
selection. The *content* colours — the alert red, the notice yellow, the dim gray
and the body gray — stay fixed, because *what happened* reads the same in every
window and only *whose window this is* changes; the agents pane's line delta is
fixed too, and it is the content's one pair with bytes of its own — `+add` in
`#389A46` (green) and `−del` in `#CC4640` (red) (`theme.rs`'s
`ADDED_RGB`/`REMOVED_RGB`), painted in the form the terminal announced, the
same ladder the hue follows.
`MUSH_THEME` overrules the hash:
a hue's name, `256` to demand the indexed form on a truecolor terminal, `off` for
the fixed palette of every version before this one, `auto` for unset; an unknown
value is a startup error listing every spelling that works. `--print-config` says
what the window would look like (`theme  olive (truecolor, from the workspace
path)`) — the hue, the form it will be painted in, and the fact that chose it.
The hash, the hue table and the 256-colour form:
`crates/mush/src/theme.rs` (`Theme::resolve`, `hue`, `HUES`).

**Notices.** The lines mush writes *about* a conversation are typed, and they
age. **Chatter** is a line about one moment — a hint, a command's answer, a usage
line: the agent's next run clears it, the human's next send clears it, and it
expires on its own if neither happens; identical consecutive lines collapse into
one with a `×N` count. **News** is a failure, or a run mush itself stopped: it
belongs to its run (a new one replaces the agent's old one), only the agent's
next run replaces it, and only the *failure* half is written to
`.mush/session.json`, so a restart still says what broke. A stop is not a failure
— it is painted `⊘` in yellow, the same reading the row gives that agent. The
foot paints the notes under the transcript, oldest first, headed by a failure and
capped: two rows for the notes and one for the count, and what did not fit is one
row saying `+N more lines · /notes`; `/notes` reads the whole list, opening on
the head of the newest note and labelling itself `line n/m`. While a run is in
flight the foot's lowest row is the pane's own activity line, in the same words
the row above uses (`shell cargo test.`, `thinking.`, `waiting on
results.`, the fold's own sentence, `cancelling.`); the dots are the whole
animation, and nothing is painted at rest. The kinds and their lifetimes:
`crates/mush/src/app/chat.rs` (`Rank`, `SAID_TTL`, `Chat::foot`).

**The vendor table.** Everything mush knows about a named vendor — the name a
human types, its default endpoint, the models it documents, their windows,
whether the thinking field is sent and with what effort, and what the status bar
calls its host — is one row of `provider::PROVIDERS` in
`crates/mush-core/src/provider.rs`. No other file names a vendor, and a unit test
fails on a vendor literal found anywhere else in the two crates' production code.
Adding a provider is a row there, not a hunt.

That table is where the *built-in* rows come from. The table every surface asks
is the built-ins plus the rows the home config's `providers` map names, resolved
once at startup into one owned table (`provider::Catalog`, carried by `Config`):
`Config::provider` is the row in force and `Config::providers` every row a name
can select. A row the file names is selected the way a built-in is — the file's
own `provider` field, `--provider <name>`, `MUSH_PROVIDER=<name>`, or a
workspace's session — and it applies what it states: its `base_url`, the model it
names, its `thinking`, `reasoning_effort`, `temperature` and the window its
models are budgeted against. `/provider` and its picker list every row — the
built-ins and the file's, each labelled with the endpoint selecting it reaches
(`keeps the endpoint` for `custom` and a row with no `base_url`) — and
`/provider home` selects one by name; `/help`'s one-line synopsis still names
the built-ins, because the help table is written before any file is read. A row
may not take a built-in name over (a startup refusal naming the file), and a
name no row carries is refused by name, listing the ones that exist.

What the audit that shaped this section found, and the defects each rule fixed:
`docs/findings.md`.

---

## 5. Persistence: everything in `.mush/`

```
<workspace>/
  .mush/
    .gitignore     # contains a single line: *
    lock           # the workspace lock, held while mush runs; replacing it would let a second mush write over this conversation
    session.json   # the conversation, model, provider, endpoint, a stated window, and stored failures
    session.json.previous  # the conversation the last new chat cleared
    session.json.bak, .bak.2, …  # an unreadable session, set aside so the next save cannot destroy it
    jobs.json      # the live process-group ledger: one entry per running command group, so the next mush can reap what a crash left behind
    wt/            # isolated agents' git worktrees (when used)
    paste/         # pictures pasted into the chat (Ctrl-V, or a path from outside)
    mush.sock      # the attach socket, while mush runs
```

The API key is never stored here — it lives in the machine-global home config
(`$MUSH_CONFIG`, else the platform config directory;
`~/.config/mush/config.toml` on Linux). With `HOME` unset and no `MUSH_CONFIG`
there is no home config, and mush says so by name rather than write one beside
the checkout. The file mush wrote before TOML was `config.json`: a `MUSH_CONFIG`
naming a `.json` path is that legacy file, and mush reads and writes the `.toml`
sibling of the same name, so the path a human set keeps resolving. A
`config.json` beside the missing `config.toml` is migrated once, on startup,
before anything reads a value — the values verbatim (a flat `api_key` stays
flat, the `api_keys` map stays a map), the old file removed only after the new
one has been read back and agrees — and the run says one line, `home config
migrated to … — the old … is gone` (on the status bar at startup, and as a
`notice` row in `mush --print-config`). A migration that cannot write, or whose
read-back disagrees, or that finds a JSON it cannot read leaves the JSON exactly
where it was, leaves no half-migrated TOML behind, and says why: the run reads
the JSON. `/key` is the one road that writes it there, under the endpoint's
host; `MUSH_API_KEY` supplies one from the environment for the run, and no other
save copies it into the file. `.mush/.gitignore` containing `*` ignores every
file in the directory, **including itself**, so the directory never shows up in
`git status` and never needs to be added to the project's own `.gitignore`.

That file is meant to be hand-edited, and it is short on purpose. It is TOML
with real `#` comments: a four-line preamble naming the format and that every
field is optional, the precedence, the two commands that name another file and
show the resolution, and the one promise that makes editing safe (what mush does
not know, it keeps); then one `#` line directly above each key mush writes. The
reasons a field exists are here, in the manual, not in a file a human opens to
change one number. Every field is optional: `api_keys` (a host → key map — the
key for each endpoint's authority, so switching the endpoint keeps each host's
own key and switching back adopts it again; startup looks up the entry for the
endpoint the session layer settled on, and `/provider` and `/url` re-adopt the
file's key for the new host when no key is in force), `api_key` (the flat key
an older file carried: a legacy read-only fallback for a host the map does not
name, migrated under its host by the next save and never written afresh — and
never null, since TOML has none), `provider`, `base_url`, `model`, `context` (a stated
window), `temperature`, `max_completion_tokens` (`true` sends the reply cap as
`max_completion_tokens`, and `--print-config` prints the number this window
affords), `reasoning_effort` (`"low"`, `"high"` or `"max"`), `thinking` (`true`
asks for the provider's thinking mode, `false` sends no `thinking` field and
leaves the model's own default), and `providers` (the rows below). Unknown keys
are ignored *and kept* when mush rewrites the file, and so is any field a
particular writer leaves unstated: `/key` saves the connection without erasing
what a human typed by hand. A save is a merge over the human's own text
(`toml_edit`), so the `#` comments they wrote, their formatting and any key or
table mush does not know survive it: the block at the very top is mush's
preamble and is rewritten, and the one line directly above a documented key is
mush's and kept current, while the lines a human stacks above that one survive.
An `_comment` array an old file still carries is deleted by the first save.
Unstated, the provider's own default applies, and a value mush does not know is
rejected at startup by name, never sent and never quietly replaced. The fields
and the writer are `crates/mush-core/src/userconfig.rs`.

A file mush wrote on a machine whose endpoint is a home box, in full — the
preamble, one line per key, and a row a human added:

```toml
# mush home config — hand-editable TOML, and every field is optional.
# Resolution: CLI flags > MUSH_* environment > this workspace's session > this file > built-in defaults.
# `MUSH_CONFIG` names another file, and `mush --print-config` shows what these resolved to.
# Unknown keys are ignored and kept, and so are the comments you write yourself; the reasons a field exists are in docs/mush.md and the manual, not here.

# provider: deepseek or custom; `custom` defaults to the local endpoint http://rubendpc:8078.
provider = "custom"
# base_url: an OpenAI-compatible endpoint, without a trailing slash; a control character in it is refused.
base_url = "http://rubendpc:8078"
# model: the model id to start with, when nothing above names one.
model = "lfm2-vl"
# context: a context window in tokens; the built-in default is 120000 for deepseek, 32768 for custom. Stating it here beats what the endpoint advertises, as --context does.
context = 32768
# temperature: 0.0-2.0, sent with every request; 1.0 is the model's own choice, and the default.
temperature = 0.2
# max_completion_tokens: true sends the reply cap — an eighth of the window, at most — as max_completion_tokens; OpenAI's reasoning models reject max_tokens.
max_completion_tokens = true
# reasoning_effort: "low", "high" or "max" — exactly what the DeepSeek OpenAI format documents. The provider's own default is `high` for deepseek, no field elsewhere.
reasoning_effort = "low"
# thinking: true asks for the provider's thinking mode (the request carries {"type":"enabled"}); false sends no thinking field and leaves the model's own default. The provider's own default is on for deepseek, off elsewhere.
thinking = false

# api_keys: one key per host — the endpoint's `host[:port]`, as `base_url` names it. `/key` writes the endpoint in force, switching endpoints keeps every other host's entry, and a host with no entry falls back to `api_key` above.
[api_keys]
"rubendpc:8078" = "sk-0123456789"

# providers: rows of your own — a base_url, the model and knobs selecting it applies, and a `models` map annotating the ids that endpoint serves (vision, context). The annotations are not exhaustive: a model they do not name is unannotated, not assumed blind — its pictures are sent, and a `vision: false` here restores the refusal. Select a row with /provider, --provider, MUSH_PROVIDER or a workspace's session. No keys in this table: a provider's key is the `api_keys` entry for its host. The built-ins (deepseek or custom) are always available, and a row may not take one of their names over.
[providers]

[providers.home]
base_url = "http://rubendpc:8078"
model = "lfm2-vl"
thinking = false
reasoning_effort = "high"
temperature = 0.2
context = 32768

[providers.home.models.lfm2-vl]
vision = true
context = 32768
```

**`providers`: rows of your own.** A box the built-in table has never heard of
is a row under `providers`, keyed by the name you want to type, and a `models`
sub-table annotates the ids that endpoint serves:

```toml
[providers.home]
base_url = "http://box.lan:8078"
model = "lfm2-vl"
thinking = false

[providers.home.models.lfm2-vl]
vision = true
context = 32768
```

Every field is optional, and selecting the row — `/provider home`, its
`provider` name in this file, `--provider home`, `MUSH_PROVIDER=home`, or a
workspace's session — applies whatever it states: `base_url` (an endpoint
selecting it switches to), `model`,
`thinking`, `reasoning_effort`, `temperature`, and `context` (the row's general
window). A row may not take a built-in name over: two rows called `deepseek`
would make the endpoint a request reaches depend on which arm of the merge ran
first, so it is a startup refusal naming the file. No key lives in a row — a
provider's key is the `api_keys` entry for its host.

The `models` map is an **annotation set keyed by model id, not a claim to be
exhaustive**. It is the only way mush learns a capability of a model it cannot
look up, and today it states two facts: `vision` (whether the model accepts image
parts) and `context` (its window in tokens). An id the map does not name is
*unknown*, and unknown is not blind: the model's pictures are sent, and an
endpoint that cannot see them answers with its own error until `vision = false`
states the fact. A built-in row's documented facts are read first, so an
annotation cannot silently re-size a vendor's model.

`mush --print-config` prints what those layers resolved to — endpoint, provider,
what the stored session was (`none`, how much of a conversation it read, or that
the file is there and *unreadable*), model, what the table states about that
model's image support (`vision`: `yes`, a known `no`, or `unknown` — whose parts
are sent, and the line says how to state the fact), window and the road it came
by, temperature, reasoning effort and thinking mode (each with whether a human
stated it), the reply cap's
size and the name it travels under, the tool schemas every request reserves and
the history budget those leave, the key — always stated, masked, `(none)` when
there is none — `-y`, and the hue the window would wear — and exits 0 without
opening the terminal, creating `.mush/` or taking the workspace lock. The other
flags a human would type are `--temperature F`, `--reasoning-effort LEVEL` (also
`MUSH_REASONING_EFFORT`), `--thinking MODE` (`on` or `off`; also
`MUSH_THINKING`), `--max-completion-tokens`, and `-y`/`--yes`, which *records*
that this session's human pre-approved the work (mush has no approval prompt yet,
so today it changes nothing). **Resolution order on startup: CLI flags > env >
saved session > home config > built-in defaults.**

`session.json` is written on its own thread. A streamed message only marks the
conversation dirty, and the file is rewritten at most once a debounce — so a tool
result costs the screen nothing — while a sent message, a command that changed
what is stored, a compaction and a new chat are written before they return, and
quitting writes whatever is still only in memory. Quitting therefore loses
nothing, and a crash can cost at most the last debounce of a streamed reply; the
window is `SESSION_DEBOUNCE` in `crates/mush/src/app/mod.rs`. On startup the
conversation resumes where it left off. Over a conversation with something in it,
`Ctrl-N` clears in two steps: the first press says what would go and where it is
kept (`.mush/session.json.previous`), and the second writes that copy and clears;
an empty conversation clears on one press, and a copy that cannot be written
refuses the key. The session carries every subagent's transcript too, so a
relaunch brings the tree back with its briefs and its context; it also carries
each agent's last **failure** (and only a failure), so a broken run is still on
screen next time the workspace opens. A row whose parent the file does not name
comes back as the orphan it is — the same row, with its stored parent, its
transcript and its unread mark, wearing `⚮` — and a row the restore could not
hold is said at *that* open, in the bar and the pane's foot, and never written
to the session: it is a reading of the file, and the next open derives it
again. A restored agent comes back **at rest**:
its row shows how its last run ended, its mailbox is live, and the human's next
message is what starts it. Opening mush is not a request.

**What `rm -rf .mush` takes, and what it does not (R5′).** The store is
everything mush keeps between runs, and the human's own `rm -rf .mush` (or a
`git clean -xfd`; a shell command can run either — no tool-level guard can stop
it, so the recovery below is what makes it survivable) removes it while mush is
running. What keeps going: the root and shared children work in the workspace
root, which the removal does not touch, and every job's process group lives
outside the store — its commands keep running, its journal entry stays in
memory. What stops: an isolated child's checkout lives at `.mush/wt/<id>`, inside
the removed directory, so the run's next turn boundary sees the checkout gone
and stops cleanly through the ordinary Stop machinery (`Stop::Removed`: cancel
flag, child cascade, `kill_owned`) with one notice naming the branch that is
still in the main `.git` and the road back — a resume rebuilds the checkout
from `mush/<id>`. Nothing about the removal kills the root or a job. On the
next save the session writer finds its lock name gone: it recreates `.mush/`
through `ensure_mush_dir` (with the `*` ignore line), retakes the workspace lock
into the shared cell held for the process, rewrites `.mush/jobs.json` from the
live registry, writes the pending snapshot, and says one notice (`` `.mush` was
recreated and the lock was re-taken — saving again ``). If another mush already
owns the recreated store, this one writes nothing, says one notice (`another
mush now owns this workspace — not saving`) and stops saving for good rather
than retrying a held flock on every tick. A start after the deletion finds no
conversation, but git still holds the `mush/<id>` branches, so the startup
notice names them (`the conversation is gone, but git still holds mush/7 — the
branches remain; a resume rebuilds the checkout`). What is not brought back
mid-run: the attach socket (`.mush/mush.sock` stays down until the next start),
a deleted checkout of a running child's worktree (a resume rebuilds it from the
branch), pasted images under `.mush/paste/`, and `session.json.previous`. The
whole road is best-effort against an unlinked directory: a write racing the
removal can still fail, and the next save tries again.

---

## 5.5 Subagents: actors, not a framework

Agents are one thread each, owning one transcript; parents and children talk
directly through mailboxes (`spawn_agent`, `status`, `control`, `wait`), while
the UI observes via id-tagged events. Every agent does its own file I/O on its
own thread. A child given a `base` gets its own git worktree (`.mush/wt/<id>`,
branch `mush/<id>`) forked from that ref, resolved in the spawning agent's own
workspace — so `HEAD` in a base is that agent's `HEAD`, not the application
root's; without one it shares the spawning agent's workspace, and only one shared
child may run there at a time. That count is the directory's live writers, asked
across the whole tree — not one parent's books — and the spawner is never counted
against itself, so a shared child may still delegate into the tree its own run is
in. A `base` git cannot resolve is a *failed delegation* — `cannot start from
<ref>` — refused before anything is created, never a child that quietly runs
somewhere else. Depth and live count are hard budgets (`MAX_DEPTH`, `MAX_AGENTS`
in `crates/mush/src/agent.rs`), and the delegation tool is simply omitted from a
leaf's schema.

Human-in-the-loop is the merge story: a run's work is **committed** to its branch
when the run ends (`mush #<id>: <brief>`, with the outcome spelled into the
subject when the run stopped, was cut off, or failed), so the branch really
carries it. The selected row's footer names where it is (`.mush/wt/<id>`) and the
git command that reads it (`git diff HEAD...mush/<id>`, git's own spelling), and
landing or dropping it is git's own work too:

```sh
git merge mush/3                 # land it on the branch you are on
git worktree remove .mush/wt/3   # reclaim the checkout
git branch -D mush/3             # drop the branch
```

**A worktree is made when an agent works, not when a row is listed.** A row
lives on refs alone: closing and reopening mush restores every isolated row's
branch, id and place and makes *no* checkout, and the checkout appears when the
agent is about to work — at a spawn, or at the door before a resumed run, which
puts it back on the branch git still has (`git::ensure_worktree`, called from
`agent::place_worktree`). A checkout that is already there is left exactly as it
is, dirty tree and all. A row whose branch git no longer has cannot be resumed:
its work landed, was discarded, or was never committed, and a message to it is
refused with a sentence rather than run in a directory no surface can show.
Restoring forty rows therefore costs no directories at all, and reclaiming a
ref-only row is a ref operation — the registration is pruned when one is left
and the branch is deleted when git certifies it.

**mush never auto-merges.** Leftover worktrees (a `mush/*` branch with a checkout
still on disk) are rediscovered on startup from `git worktree list`, so those
commands keep working after a restart. The worktree and commit code:
`crates/mush-core/src/git.rs`, `agent::commit_subject`.

An orchestrator that ends its turn while children still run is not finished, it
is napping: the completion is folded into its transcript as a user message and
the run restarts, so a result is never lost just because nobody called `wait` in
time. Two different messages end an agent's work, and the difference matters:
`Stop` cancels the run in flight (Ctrl-C, `c` on a running row) and leaves the
actor alive to be nudged again; `Shutdown` ends the actor (Ctrl-N, once the new
chat is confirmed). An actor holds a handle to its own mailbox, so it can never
infer that everyone else let go — it has to be told. Every event carries the
conversation it belongs to, so an actor that is still finishing a request when
the human starts a new chat cannot write into it. A `Stop` has two halves,
because one of them cannot wait for a mailbox: the message reaches the actor, and
the flag it sets is *shared with the UI* when the run starts, so the HTTP reader
polls it between short socket slices and Ctrl-C interrupts a model that has not
answered yet. The row shows `⊘` while the cancel is in flight.

A `Stop` **cascades to descendants**: the actor forwards it to every child in its
books, and the UI's `c` key sends it to every descendant through the tree's
parent links, so one keypress stops the whole subtree and each actor killed
kills the jobs it started. A forwarded Stop travels as `Stop::Cascaded`: its
line says a stop aimed at an ancestor stopped the run, and it is **not news**, so
a stopped child's report cannot wake its just-stopped parent into a fresh model
run; a direct human or parent Stop keeps today's news semantics and names its
hand. The cascade is asynchronous — `control stop #child` answers before the
descendants die — and the actor-side forward crosses live actor edges only (a
parked or cut-off child has nothing to receive it; the UI's own key is the one
road that crosses such an edge). One keypress therefore yields N stopped endings
and N commits on isolated branches, and stopped worktrees are kept (a stopped
run is resumable, so its checkout is not swept).

---

## 5.6 The machine is shared: jobs, detachment, one lock

A worktree isolates files and nothing else. Two agents on the same box share CPU,
memory, IO, ports, caches, services, `/tmp`, the network, and the human's
patience.

| A worktree isolates | Shared anyway |
|---|---|
| files, HEAD, index, branch | CPU, RAM, IO, GPU |
| history until it is merged | ports (a dev server, a benchmark's fixed port), build caches, package stores, `~/.cargo`, `/tmp`, databases, containers, dev servers, wall-clock (so every timing measurement), and tokens — invisible, and the one with a bill |

**1. Long commands detach; they are not killed.** A command that outlives
`CMD_DETACH_AFTER` (10 s) stops being a tool call and becomes a **job**: mush answers
`[still running — detached as #c2; you will be told when it finishes]` and the
process keeps going in its own process group (a dev server asks for the same
thing from the start with `run_in_background`). When the machine-wide budget
is already full there is no room to hand a job to, and the foreground timeout is
the whole story then.

**2. A job is a second-class actor.** It has an id, a command, an owner, a start
time, an exit status, and a bounded window of output. `CommandDone` lands in its
owner's mailbox exactly like `ChildDone`: it wakes a napping agent, is delivered
once, and folds in as `#c2 done: exit 0 · 3m12s · cargo test — test result: ok. …`.
A job's kept output is a **tail**, consistently, in the completion line and in
`status` alike: a job is read when it *ends*, and what ended it is at the bottom,
not the top. The **command** inside that line is the one part the two readers
spell differently: the transcript carries the ask the call row made — the
command's own first line, whole, so `Ctrl-O` wraps it exactly as it wraps the
ask above it and no `…` stands inside it — while a *listing* that must stay
bounded (`status`, whose every headline rides on top of one `STATUS_WINDOW`; the
bar, which has one row) cuts it to `STATUS_COMMAND_COLUMNS`
(`jobs::JobOutcome::line` and `::listing`). Jobs are budgeted (`MAX_JOBS`,
machine-wide and beside `MAX_AGENTS`) because each is a thread, a process group,
and disk; a job does **not** count
against `MAX_AGENTS`, and the budget is one machine-wide cap rather than a
per-agent one, since a per-agent cap would let every agent `MAX_AGENTS` allows
hold eight builds each. They die with their agent (`Shutdown`, Ctrl-N), with
mush itself — its process groups are killed on exit — and with a `Stop` aimed at
their owner — or at any ancestor of their owner, since a Stop cascades down the
tree — because Ctrl-C means “stop the work in flight”, and a job is work
in flight. A job also has an age ceiling, `JOB_MAX_AGE` (4 h of wall time,
hardcoded): without it a hung background job held its slot, its process group and its
scratch files until mush quit, and the kill says so — `#c3 killed: it ran past
the 4h ceiling · 4h00m · cargo run`. There is no knob, on purpose: a ceiling a
config can raise is not a ceiling on the disk every agent shares.

**The job journal and the startup reap (R4′).** Every live process group the
registry holds — a job's, and a foreground call's while it is held — is
written synchronously to `.mush/jobs.json`: one entry per group carrying the
leader's pid and `/proc/<pid>/stat` start time, the owner mush's pid and start
time, and the kernel's `boot_id`. The entry is removed synchronously when the
group is known dead (a clean end, or a kill with no `kill_failure` sentence); a
kill that could not finish its group keeps the entry, so the next mush still
kills it. At startup, after the workspace lock is taken and before any actor
or frame is made, mush reads the journal and kills each recorded group it can
still prove: the leader's live start time must equal the recorded one, or —
when the leader was already reaped — `/proc` must still show members in that
group. A pid the kernel recycled has a different start time and is never
signalled; an entry written on another boot (different `boot_id`) is invalid
because start ticks are since boot; an entry whose owner mush (pid and start
time) is still alive is that mush's to manage. What was stopped is said once on
the startup bar (`stopped N leftover process groups from a previous mush`), and
the journal is rewritten with only what still could not be killed. Processes
that left their group (`setsid`, `setpgid`, a daemon that made its own session)
are outside the group identity and outside this reach — the same accepted limit
as `Job::kill` — and a platform without `/proc` skips the reap gracefully
rather than guessing. The journal never creates `.mush/`: if the store is gone
the entry stays in memory, and the session writer's recovery rewrites it after
it recreates the store.

A parent's `status` lists its direct children's **live** jobs too, in the same
`jobs:` section, owner-tagged and headline-only — `#c2 running 3s · agent #1 ·
cargo test` — sharing the one `STATUS_WINDOW` budget with the parent's own jobs;
there are no output windows for a child's job and no ended child jobs (an ended
job is the child's own report, while `control stop #cN` on a direct child's job
still answers the ending line if the record is resolvable). `control stop` on a
job id reaches the agent's own jobs and its direct children's; a grandchild's
job is reached through its parent's cascade (`control stop #child`), and any
other owner keeps the foreign-owner refusal. `wait` stays own-only:
`wait({on:"cN"})` on a child's job refuses with the owner's id and points at
`control stop #cN`, and a bare `wait` can still say there is nothing to wait for
while a direct child's job runs.

**3. One command at a time may own the machine.**
`shell({command, exclusive: true})` takes a workspace-wide lock.
Timing-sensitive work — benchmarks, profiling, `--test-threads=1`, anything that
binds a fixed port — then runs without a sibling stealing cores or a port, and
everyone else is queued behind it and then refused, by name, rather than silently
interleaving:

> `#3 holds the machine with an exclusive command (…); this call queued and the
> lock was still held. wait blocks until the machine is free — a result the wait
> hands over first says the lock is still held, so wait again — and then make
> this call once more; do not retry it in a loop`

The refusal has a road back that is not a retry: a subagent's *bare* `wait`
blocks while another agent holds the machine, so the refused call can run once
the machine is free (the root's `wait` does not block on the lock). A targeted
`wait({on})` is not the lock's business — it waits for its target, and a target
that holds the lock releases it when it ends — and a wait that finds a result
nobody has read hands that over first, so the road back can be two waits. A
detached exclusive job holds the lock for its whole life. The lock coordinates
*agents*; it cannot see the human's own build or an unrelated process, so it is
“agents do not fight each other”, not isolation. It is a lock on `shell`
and nothing else: the file tools take no lock, so `read_file`, `list_files`,
`usages`, `outline`, `write_file` and `edit_file` all work beside a
held one. Text search has no tool of its own: `rg` runs through `shell`,
which the lock refuses. The root is
exempt from a lock it did not take — it commands beside a held one and is *told*
it did (`beside_note`) — because being blind for the duration of a child's
benchmark cost the orchestrator its only lever; its own *exclusive* claim is
still refused, because two claims to own the machine is the one thing the lock
prevents. The lock itself: `crates/mush/src/jobs.rs` and `lock.rs`. Where the
human sees jobs beyond the `⚙N` their owner's row already wears is `[OPEN]`
(§11).

**4. Every command mush runs is a guest.** Every child mush starts — a
`shell`, a `run_in_background: true` job, a foreground call handed to the registry —
is set to `nice` 10 right after it spawns (`CHILD_NICE` in
`crates/mush/src/machine.rs`): lower priority than everything the human's own
shell starts, so an agent's build queues behind their editor instead of ahead of
it. The setting is a courtesy, not a precondition — a command that cannot be
niced still runs — and a mush that was itself started below 10 (under `nice`)
leaves its children at that even lower priority. 19 is the least urgent Linux
allows; the constant is the one place to change it.

---

## 6. Architecture

Single-owner state. No locks. No async runtime.

```
                       ┌──────────────── UI thread ────────────────┐
  crossterm events ───▶│  Msg::Key ─┐                              │
  agent events     ───▶│  Msg::Agent ┴─▶ App::update(&mut self, Msg)│
                       │                          │                │
                       │                          ▼                │
                       │   App::screen(area) ─▶ Screen ─▶ ui::draw(f, &Screen)
                       └───────────────────────────────────────────┘
                                   ▲
                                   │  AgentEvent (id-tagged)
                       agent threads: model HTTP loop
                       └ the shell runs on the agent's own thread
```

- One `crossbeam` channel carries every input into the UI thread.
- The loop drains messages, polls the terminal for ~30 ms, ticks, and redraws
  **only when something changed** — including on a resize, which schedules its
  own redraw.
- `App::update` is the single entry point; `ui::draw` only paints.
- An agent thread waits for work (`wait_for_work`), then loops model → tools →
  results for one run, folding anything that arrives meanwhile into the
  transcript.

The workload is a handful of short, blocking tasks (HTTP, a shell command, a
pty later), not thousands of connections: synchronous code is linear and
readable, with no `async fn` coloring and no runtime to debug at 2 a.m. Threads
plus channels give the ownership story we want at ~0 startup cost. The refactor
that extracted the seams is `docs/refactor.md`.

### Crate layout

```
mush/
  crates/
    mush-core/   # pure domain: config, messages, prompt, session, tools, workspace. No UI.
      config.rs      endpoint/model/api-key/window resolution, the caps
      git.rs         branch, dirty count and per-branch diffstat, from `git` shell-outs
      lib.rs         the crate root: the module list, the re-exports, and the command caps
      message.rs     OpenAI-compatible message + request/response types
      prompt.rs      the system prompt and the tool schemas
      provider.rs    the provider table: a vendor's endpoint, models and defaults
      secrets.rs     the secrets mush holds, and why a process it starts never inherits one
      session.rs     `.mush/` creation and conversation persistence
      text.rs        display-column arithmetic and the markdown view (line-local, except a table, read as a block)
      tools.rs       tool names, argument helpers, exact-match edit semantics
      transcript.rs  pairing, repair, trimming and the compaction trigger
      userconfig.rs  the machine-global config file (where the API key lives)
      whole_disk.rs  the one command shape refused at the spawn
      workspace.rs   path resolution, whole reads, atomic writes
    mush/        # the binary: TUI + agent
      main.rs        CLI, terminal guard/panic hook, event loop
      app/mod.rs     state, `update`, intent and command dispatch
      app/tree.rs    agents, ids, phases, focus, git facts — the tree's one owner
      app/chat.rs    transcripts, notices, the message box and the scrollback
      app/settings.rs  the `ConfigCell`: one owner for endpoint/model/key/window
      app/keys.rs    key → `Intent`, as a pure table
      app/commands.rs  the slash commands: one parse, one table
      app/screen.rs  every painted value, derived by `App` (layout, rows, words)
      agent.rs       agent actors, model loop, tool dispatch, shell execution
      clipboard.rs   the system clipboard: wl-paste / xclip / pngpaste read an image,
                     and wl-copy / xclip / pbcopy / clip write text
      jobs.rs        the job registry: detached commands, the machine lock
      model.rs       the `ModelClient` seam, the HTTP client, the transport retry
      machine.rs     the shell seam: spawn, poll, kill a command
      clock.rs       the clock seam: now and sleep, faked in tests
      events.rs      the event seam: how an actor reports to the UI
      session_save.rs  the writer thread behind `.mush/session.json`
      input.rs       the message box's grapheme cursor and horizontal window
      http.rs        a few hundred lines of blocking HTTP/1.1 client
      ids.rs         the two id spaces (`#1` agents, `#c2` jobs), one drawn place
      lock.rs        one mush per workspace: the `flock` that keeps two off one store
      signals.rs     the signals that mean end mush, all taking the clean-quit road
      theme.rs       the per-workspace hue and the form the terminal can paint it in
      ui.rs          the painter: reads a `Screen` a value at a time and paints it
      attach.rs      the M3 socket: `.mush/mush.sock`, one JSON request per line
  docs/mush.md
  scripts/          pty smoke test + screen printer + scripted mock model server
```

Dependency direction is one-way and strict. `mush-core` knows nothing about
terminals or sockets; the TUI knows nothing about HTTP. The one exception is
deliberate: the hard part (path safety, atomic writes, history trimming,
wrapping) is where the tests live.

---

## 7. Dependencies (the whole budget)

| Crate | Why |
|---|---|
| `ratatui` | TUI layout and diff-based rendering |
| `crossterm` (via ratatui) | keyboard and mouse events, raw mode, alternate screen |
| `serde`, `serde_json` | messages, session file, tool arguments |
| `crossbeam-channel` | one channel, `.select()`-ready |
| `unicode-width` | correct wrapping and columns for wide glyphs |
| `unicode-segmentation` | grapheme-correct cursor edits (already compiled via ratatui) |
| `unicode-truncate` | display-width truncation and slicing (already compiled via ratatui) |
| `tempfile` | secure scratch files for command output, atomic replace |
| `dirs` | platform-correct config directory |
| `rustls`, `webpki-roots` | TLS for hosted https endpoints (DeepSeek); the client stays hand-rolled |
| `rustix` | `flock(2)` for the one-mush-per-workspace lock, and the process-group kill that ends a command's group; the workspace forbids `unsafe`, so the syscalls come through its safe wrappers rather than a hand-written `extern "C"` (already in the tree under tempfile and rustls) |
| `signal-hook` | one handler per ending signal that only sets a flag the event loop reads, so a killed mush takes the same clean-quit road `Ctrl-Q` does (already linked by crossterm) |
| `mush-core` | the workspace's own core crate — pure domain, no UI (this repository, a path dependency) |

Not used, on purpose: `tokio`, `reqwest`, `clap`, `ropey`, `notify`, `anyhow`,
`blake3`, `diffy`. HTTP is hand-rolled because the target is a plain-HTTP server
(or a rustls-wrapped socket), and a few hundred lines beats a dependency tree.
Why `ureq` is not the swap (its receive timeout is a total budget rather than a
per-read one, and Ctrl-C depends on polling *between* socket reads):
`crates/mush/src/http.rs`. Each omitted crate is one less thing to version,
audit, and wait for.

---

## 8. Performance

| Metric | Target | Reality |
|---|---|---|
| Cold start | < 20 ms | ~2 ms; model discovery is only fetched when no model is named |
| Model discovery | < 50 ms | one `GET /v1/models` (~20 ms cold, ~4 ms warm), or on `/model`, `/models`, `/url` |
| Keypress → screen | < 5 ms | `update` touches only UI state; draw only when dirty |
| Idle CPU | ~0% | blocked on a 30 ms poll, no repaint unless an agent is running |
| Memory | < 15 MB | the agent tree, the transcripts, and one message box |

Rules: no full-buffer scan per frame, no redraw without a state change, and no
subprocess inside `draw` — the git snapshot is cached in `App`, read on its own
thread, and refreshed on the transitions a human drives (a focus change, a
command, a durable session flush), on agent `Done`/`Error`/`Stop`, and by a
two-second tick while anything is running. A read older than ten seconds is
labelled with its age, because a cached fact must not read as a live one. Release
profile uses `lto = "thin"`, `codegen-units = 1`, `strip = true`.

What bounds a request, and why an unreachable endpoint cannot hang startup: the
phase deadlines and the read slices that let Ctrl-C stop a model that has not
answered live in `crates/mush/src/http.rs` (`CONNECT_TIMEOUT`, `WRITE_TIMEOUT`,
`RESOLVE_TIMEOUT`, `LIST_READ_TIMEOUT`); the deadline those phases fit inside,
and the retry rule itself, are `crates/mush/src/model.rs`'s (`CHAT_DEADLINE`,
`RETRY_ATTEMPTS`, `retrying`), and the transport is handed the deadline as an
argument. If a server rejects a request over its context length, mush reads the
number out of the complaint, tells the UI, and retries once — a backstop, not
the mechanism.

---

## 9. Roadmap — the plan stops here

**Done.** M0 core (workspace, sessions, messages, prompt, config); M1 editor
`[REMOVED v0.2]`, whose message box is what §4 keeps; M2 the agent loop
(function calling, the shell, cancellation, history trimming, compaction); M2.5
subagents (actor-per-agent with mailboxes, the tree, isolated worktrees,
wake-on-completion, bounded depth and fan-out); M2.6 honest worktrees (an
isolated run commits its worktree); M2.7 the glance layer (ranked rows and
footer, the bar, size tiers, truthful glyphs, typed notices, the cached git
snapshot); M2.75 the seams (`docs/refactor.md`: the four test seams, the `Intent`
keymap, the `Screen` value and the draw sweep); M2.8 concurrent work (jobs and
the one lock, §5.6); M3 external agents (the attach socket, `mush
read/agents/focus/edit`).

**Parked, not planned.** M5 spawn mode and M6 polish are not work that was owed;
they are what a roadmap has left over once the product is what it should be, and
mush stops here deliberately. M5 — `mush` launching a configured agent in a pty
pane with the attach socket's path and the workspace root in its environment, so
"works with any agent" would cover binaries that know nothing about mush — has a
real use case and a different shape: it is for running someone else's agent CLI
(`claude`, `codex`, `aider`) inside mush's panes, and it is the one phase that
would change what mush *is* (§1: a control surface for the built-in agent, not a
terminal multiplexer). What a guest costs is also what it loses: a pty, a
terminal emulator, a second keyboard mode, and a box of bytes with no phases, no
tool calls, no token count and no useful cancel. M6's three items — transcript
search, an optional MCP bridge as a separate binary, per-agent token accounting
— stay the open questions they are in §11.

M4 (FS watching) is `[OBSOLETE v0.2]`: there are no buffers to merge into, and
the periodic git snapshot already tells the human what moved. Each milestone
ends with a demoable, tested artifact and no milestone depends on a later one,
which is why stopping between them costs nothing: what is above is either built
or nothing at all.

**What comes next is not a roadmap.** From here mush changes when the human
asks — a bug they hit, a thing they want, a sentence in this manual that is no
longer true — and never because a plan says so. §11's open questions are
questions the human may answer one day, not a queue; a reader who finds one of
them should ask rather than build.

---

## 10. Testing

- **Unit tests.** Message-box semantics (grapheme edits, the cursor window, wide
  glyphs), path resolution and escaping, capped reads and the command cap, atomic
  writes, session and user-config round-trips, `.mush` self-ignore, history
  trimming and its termination guard, compaction, tool-execution semantics
  (exact-and-unique edits, a batch that lands all-or-nothing), tool-pair repair,
  argument validation, shell-command timeout, cancellation, output cap and
  runaway-writer limit, URL/status-line parsing (IPv6 literals included), the
  model-list timeout, cancelling a chat request mid-wait and the request deadline
  (plus the slow-but-alive body and the dribbling body), an oversized or
  malformed response body, the git snapshot (branch, dirty count, per-branch
  diffstat, ref names that look like flags), the context-window precedence and
  the caps that follow it, row field priority and column-aware truncation, the
  `~` elision boundary, a draw sweep over fifteen terminal sizes × a sweep of
  states that asserts the *painted* text, the attach protocol's ops and one real
  socket exchange, the job registry (detach, the machine lock, the tail window),
  the transport retry and what it must *not* retry, the notices' kinds and
  lifetimes, per-conversation scrollback, the floor refusing every key but
  `Ctrl-Q`, config precedence, schema/prompt invariants, word wrapping, the actor
  mailbox (parked nudges, Stop vs Shutdown, completion delivery), and the
  new-chat, Ctrl-C, stale-event, steering-boundary (painted at once, landed at
  the boundary the model reads it at) and phase-restore state transitions.
- **End-to-end (pty).** `scripts/smoke.py` drives the real binary over a
  pseudo-terminal with the pty as its controlling terminal, so window size and
  SIGWINCH behave as they do in a terminal. Scenarios: agent (needs a model),
  resize (needs nothing), cancel (needs nothing — a socket that accepts the chat
  request and never answers must be abandoned by a single Ctrl-C, which is only
  observable from outside the process), sigterm (needs nothing), and lock (needs
  nothing — one mush holds the workspace lock and a second start on the same
  workspace is refused; it runs last, because it needs the workspace to itself).
- **Deterministic orchestration.** More than twenty `cargo test` scenarios drive
  the real actor loop in process, on a scripted `ModelClient` rather than a
  server; six of them spawn a real subagent actor. Between them: a root → child →
  grandchild chain, an isolated child whose run must commit its worktree (the
  test then runs git's own merge, worktree remove and branch delete), a context
  overflow that must compact (and the corners where a fold is refused or parked),
  a nudge that arrives mid-reply and must be answered, a root that ends its turn
  while a child still runs and is woken by its result, a stop acknowledged as a
  stop, and a run that goes past two hundred turns and ends only because the
  model stopped calling tools. The model is scripted; the work — git worktrees,
  files, the commit, the merge — is real, so they need no socket and no
  `python3`, though they do need `git`, and one scenario waits on a real shell
  sleep.
- **Live.** Four `#[ignore]`d tests keep the default suite green offline: two
  talk to the configured endpoint (the model list and the shipped reply cap), one
  makes a TLS handshake against `https://api.deepseek.com` (no key, so a 401 is
  the pass), and one measures a frame against the 16 ms budget on an idle box.
- **The checks.** `cargo fmt --all --check`, `cargo clippy --all-targets --
  -D warnings`, the unit tests, and the endpoint-free pty scenarios are the
  whole gate; they run on any POSIX machine with rust and python3 (the pty
  scenarios and several fixtures use a pty, `setsid` and `/proc`), so any POSIX
  CI can call them. `scripts/census.py` prints the production/test/comment
  split, and `scripts/loc_history.py` draws those four series by day out of git
  history, one point per day's last commit (matplotlib, and only for the PNG).
- **Screen review.** `scripts/screen.py` drives the real binary over a pty and
  prints the painted screen as text at 200×50 down to 30×8, which is how the ten
  defects of §4.5 were found and how the next layer gets reviewed. Pass `--ask`
  with a reachable endpoint to see the agent's own screens (thinking, cancel,
  done); without it the empty screens need no model at all.
- **Blind reads.** The tree has been read end to end by six blind audits and four
  blind duplication passes — the reader knowing the code and not the findings —
  and their findings are written down in `docs/findings.md` §8.51 and §8.70.

Run it:

```sh
cargo test                 # offline, fast
cargo test -- --ignored    # the live-endpoint checks, plus the frame-budget test
python3 scripts/smoke.py target/debug/mush /tmp/mush-smoke --resize
python3 scripts/smoke.py target/debug/mush /tmp/mush-smoke --cancel
python3 scripts/smoke.py target/debug/mush /tmp/mush-smoke --sigterm
```

---

## 11. Open questions

1. `[OPEN]` Transcript search: `/find` over the focused transcript, or is the
   scrollback enough?
2. `[OPEN]` Token accounting per agent: a rough meter per row would make a
   `MAX_AGENTS` fan-out legible, but the character heuristic is wrong by design.
3. `[OPEN]` Should `shell` be denied by default and enabled per session?
4. `[OPEN]` Do we ship the MCP bridge ourselves, or leave it to the community?
5. `[OPEN]` Does the human need to *type into* a subagent's pane (today that path
   is a nudge), or is watching enough now that the row and its footer carry the
   brief?
6. `[OPEN]` Where do jobs become visible? A running job now adds `⚙N` to its
   owner's row and the selected row's footer names each one, but whether that is
   enough, or they want their own pane, is open. The human should not have to ask
   a model what is running on their machine.
7. `[OPEN]` A fuzz target for path resolution.
8. `[DECIDED]` Config file format: a machine-global TOML file (`$MUSH_CONFIG`,
   else the platform config directory), hand-editable and self-documenting —
   real `#` comments, so a human can annotate their own file and a save keeps
   them. Not `mush.toml` in `.mush/`, which would make the endpoint a workspace
   fact, and not environment-only, which would make a hand-edited setting
   impossible.
9. `[DECIDED]` The size tiers: compact at 80×20, the floor at 40×10, the agent
   pane capped at 50 columns and the transcript at 110.
10. `[DECIDED]` Job output is a **tail**, consistently; a *foreground* command
    keeps its head, because the model reads it while the command still runs.
11. `[DECIDED]` One machine-wide `MAX_JOBS`, not a per-agent one; a job does not
    count against `MAX_AGENTS`.

---

## 12. Where the rest of the record went

This file used to carry the design record: a decision log, the audit that shaped
the screen, the arithmetic behind the trimmer's watermark and the job ceiling,
the shape of the prompt, the milestone plan. Those reasons now live where the
code does — in the doc comment beside the item, written as the reason — which is
what the rule at the top of this file moved. The milestones' history is
`git log`; the audits and duplication passes are `docs/findings.md` (§8.51,
§8.70); the seam refactor is `docs/refactor.md`.
