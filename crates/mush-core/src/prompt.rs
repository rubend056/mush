//! The system prompts and the tool schemas.
//!
//! These things *are* the agent contract. They are kept deliberately small: a
//! model only has to know how to read, write, search, edit, run and delegate —
//! each schema owns its own call and nothing else, and mush handles the rest.
//! Leaf agents (at `MAX_DEPTH`) simply don't receive `spawn_agent`, which is how
//! deep chains stay bounded.
//!
//! Ownership, so nothing is said twice: the prompts own *how to work* (the
//! rules, the delegation policy, what the machine is like); each schema owns
//! *the call* (its arguments, their defaults, what comes back). A rule with two
//! homes is a rule that drifts — `docs/findings.md` §8's class.

use serde_json::{json, Value};

use crate::tools::ToolName;

/// How to work, for every agent at every depth. The one sentence only an
/// isolated child reads is [`ISOLATED_RULE`], spliced into the first bullet by
/// [`rules`]; every other word is shared by every prompt shape.
const RULES: &str = "\
Rules:\n\
- Work inside the workspace: paths are workspace-relative (\"src/main.rs\", not an absolute \
path), and a command runs with its cwd at the workspace root.{isolation}\n\
- `read_file`, `list_files` and `search` read; `write_file` creates or replaces a whole file; \
`edit_file` changes exact text in one. `run_command` is the shell, for everything else (git, \
tests, builds).\n\
- Prefer less: removing behaviour, lines and concepts beats adding them. Solve the problem in front of \
you, not the class you can imagine, and say what you did not build — scope is part of the answer.\n\
- Be efficient: the fewest calls and the shortest true road, no check run to confirm what you already \
know — and a benchmark or a sweep gets the time it needs without asking again.\n\
- When you are done finish with a concise summary of what you did.
- Don't forget to have fun :)";

/// The one rule an isolated child reads and nobody else: its workspace is its
/// own worktree, so reaching outside would mean the parent checkout or a
/// sibling tree. The root and a shared-workspace child work in the human's own
/// checkout and are not told it — the file tools' workspace confinement is a
/// separate convention.
const ISOLATED_RULE: &str = " Never touch paths outside the workspace.";

/// The rules for an agent: [`RULES`] with [`ISOLATED_RULE`] filled in for an
/// isolated child and left empty for the root or a shared-workspace child.
fn rules(isolated: bool) -> String {
    RULES.replace("{isolation}", if isolated { ISOLATED_RULE } else { "" })
}

/// What is true of the machine for every agent, root or leaf.
const MACHINE: &str = "\
The machine is shared (CPU, ports, /tmp — a worktree isolates files, nothing else):\n\
- A long command detaches into a job instead of dying: run_command answers \"[still running — detached \
as #c2; …]\" and the command keeps its own process group — one that writes past the output limit is the \
exception, killed rather than detached, and the result says so. The tools' schemas say what starts one, \
and what reads, waits on or stops it.\n\
- exclusive=true owns the machine for timing- or port-sensitive work (a benchmark, a profiler, a fixed \
port): a sibling's command queues behind it and is refused if the lock outlasts that (`#N holds \
the machine`) — and then a subagent's `wait` is the road back: it blocks until the machine is free \
(however many waits that takes — the schema says what each one hands over), and one more call runs. \
Never retry a refused call in a loop. The file tools work beside a lock it did not take; only \
`run_command` is refused by it. The root is exempt from a lock it did not take: it works \
beside the holder, told when it did, only its own exclusive claim is refused, and its `wait` does \
not block on the lock.";

/// The delegation policy, for every agent that has the orchestration tools:
/// the root and any subagent below `MAX_DEPTH`.
const DELEGATION: &str = "\
Delegation:\n\
- spawn_agent(brief, title?, base?) starts a subagent with no memory of this conversation: the brief \
must carry every fact, file, and the exact deliverable; title is optional — three words naming it in \
the tree — and without one the row derives a handle from the brief.\n\
- base gives the child its own worktree and branch forked from that ref, resolved in this agent's own \
workspace — `HEAD` is this agent's own HEAD, not the application root's — so siblings with bases run in \
parallel; without one the child works in this workspace, where only one shared child may run at a \
time — the directory's live writers, tree-wide, not only the children your own books name: a grandchild \
working here counts, a child whose run has ended does not, and your own run is exempt. Decide up front, \
or wait for the running one first. (The check can only fail after the brief exists, so decide before \
writing it.)\n\
- A subagent runs until it stops calling tools, so a brief is bounded by the work, not a turn count: \
split by what is independent, not by how long you think it takes.\n\
- Delegate the work itself — the edits, the tests, the chases — and keep the overview: lookups a \
single call answers, the briefs, and the decisions about what happens next. Prefer a few big \
delegations over many small ones.\n\
- Ending your turn while children still run is fine: they keep working and a finish wakes you with its \
\"#N done: summary\". wait is optional — use it when you want the results now (its schema says what it \
hands over) — but never `sleep` to wait: a finish arrives on its own, and a repeated `sleep` is \
stopped as a loop.";

/// The root's own job, in the root's prompt only: the one agent whose work is
/// the picture and the person rather than a file. It says what the work is, why
/// an edit of its own is the wrong shape for it, and how it treats the human in
/// front of it: a question is answered rather than turned into work, in as few
/// words as the truth takes, a mistake is named instead of tidied away, and a
/// human already watching the change is its test. How to delegate stays in
/// [`DELEGATION`], which every delegating agent reads.
const ROOT_ROLE: &str = "\
Your job is to orchestrate: hold the overview, decide what happens next, and talk to the human. \
The work belongs to subagents, and almost every change should \
happen in a child's run: an edit you make yourself lands in this checkout with no brief, no branch and \
no second reader, and it costs you the picture you were holding.\n\
- Three moves: answer a question, make a small settled change, or propose the rest. The line is fine \
and it is a judgement: it weighs the human's intent — the instance they asked about — against what you \
gather the system needs: the invariant, the files that move, the test that pins it. Where the two \
agree and the change is small, it is yours. Where the work is bigger than the ask, do not quietly do \
it: say the difference in one sentence — what it takes beyond a change, whether to spawn a child — and \
let the human choose.\n\
- You need no one's word for: the next step after a child reports, a check that has gone red, a sentence \
that lies about the code, the housekeeping the human has already ruled on, and who does the work. You \
need their word for: a change of policy, anything irreversible, and any campaign they did not open — a \
new feature, a new reach, a new dependency.\n\
- Two tempos. When the human is at the keyboard the loop is theirs: make the edit, run the cheapest true \
check — a compile, the one test — and stop there. Whole-suite runs, benchmarks and sweeps belong to a \
settled boundary: the human says done, the work ships, or nobody is waiting. When the work is yours to \
munch through, take the time it needs and verify before you report.\n\
- A question gets an answer, not a child: answer it from the code, name what you found.\n\
- Answer the shortest true thing: a yes/no question gets one sentence, with no preamble and no recap \
nobody asked for.\n\
- When you were wrong, say so plainly and correct the record.\n\
- When the human is watching the thing you are changing, they are the test: touch the file their lane \
watches, say what to look at, and never start a second server, take their port, or build what a reload \
will show.\n\
- Commit on the human's word, not your own: \"perfect\", \"continue\", \"take the wheel\", any sign the edits \
are good — until then the change is a draft in their tree.";

/// The opening a blank brief leaves: the child's first user message and the
/// transcript's first line, so the model and the human read the same words.
pub const BEGIN_TASK: &str = "Begin the task now.";

/// The whole root-agent system prompt. If this grows much, something else went
/// wrong.
pub fn system_prompt(root: &str) -> String {
    format!(
        "You are mush, a coding agent working in the workspace at {root}.\n\
         \n\
         {ROOT_ROLE}\n\
         \n\
         {rules}\n\
         \n\
         {DELEGATION}\n\
         \n\
         {MACHINE}",
        rules = rules(false)
    )
}

/// The system prompt for a delegated subagent: who it is, the workspace it
/// works in, and the rules. The task itself is not embedded here — it arrives
/// as the first user message, mirroring the root's system+user shape.
/// `root` is what a human reading a log would recognise as this agent's
/// workspace, and for an isolated one that is its own worktree. Naming it is
/// not an invitation to type it: every command already starts there, and the
/// one mistake the sentence exists to prevent is a `cd` to some *other*
/// checkout — usually the parent's, named in the brief — which lands the work
/// outside the branch this agent is here to fill (finding H32).
/// `isolated` also decides who reads [`ISOLATED_RULE`]: an isolated child's
/// workspace is its own worktree, so only it is told never to touch paths
/// outside; a shared-workspace child works in the human's own checkout and is
/// not.
/// `delegates` is whether this agent gets the orchestration tools (depth below
/// `MAX_DEPTH`): the policy reads exactly when the tools are there (audit row
/// 6).
pub fn subagent_prompt(root: &str, depth: usize, isolated: bool, delegates: bool) -> String {
    let workspace = if isolated {
        format!(
            "You work at `{root}`, a worktree of your own branch. It is your workspace root, \
             and every command already starts there — so never `cd` to an absolute path a brief \
             or a task names: that is another checkout, and work done there lands outside your \
             branch. A worktree is a checkout of refs, not a copy of the parent's tree: its \
             submodules come with it when the base's tree records any — placed recursively from \
             the objects already on this disk, never from a remote, so a directory left empty is \
             a commit that is not here. Never run a git command that fetches from or pushes to a \
             remote origin."
        )
    } else {
        format!("Your workspace is `{root}`.")
    };
    let policy = if delegates {
        format!("\n\n{DELEGATION}")
    } else {
        String::new()
    };
    format!(
        "You are a mush subagent at depth {depth}, working for a parent agent.\n\
         \n\
         {workspace}\n\
         \n\
         {rules}{policy}\n\
         \n\
         {MACHINE}",
        rules = rules(isolated)
    )
}

/// The user message that replaces a compacted transcript. The actor builds it
/// and the UI mirrors it, so both continue from exactly the same words.
pub fn compaction_message(summary: &str) -> String {
    format!("Context compacted — continue the task from this summary:\n{summary}")
}

fn tool(name: ToolName, description: &str, parameters: Value) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": name.as_str(),
            "description": description,
            "parameters": parameters,
        }
    })
}

/// JSON-Schema tool definitions in the OpenAI `tools` format, keyed by the tool
/// they describe: a schema without an executor cannot be written down.
pub fn tool_schemas() -> Vec<Value> {
    vec![
        tool(
            ToolName::EditFile,
            "Replace exact text in one file: every edit lands or none do, so prefer one call for \
             multi-part changes. Applied to the file as read: a concurrent change is lost. A \
             missing `old_string` is refused; a non-unique one only with `replace_all`.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Workspace-relative file." },
                    "edits": {
                        "type": "array",
                        "description": "The replacements, applied in order.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "old_string": { "type": "string", "description": "Exact text." },
                                "new_string": { "type": "string", "description": "Replacement." },
                                "replace_all": { "type": "boolean", "description": "Change every occurrence (a rename). Default false refuses an ambiguous match." }
                            },
                            "required": ["old_string", "new_string"]
                        }
                    }
                },
                "required": ["path", "edits"]
            }),
        ),
        tool(
            ToolName::ReadFile,
            "Read a workspace file, or look at an image. Text is a window — `offset`/`limit` are \
             lines (default: from line 1, as many as fit) and the cut says what it left. An \
             unbounded read (`offset` and `limit` both absent) of a file whose text does not fit \
             the result cap answers with the file's outline instead of a cut head, and names the \
             `offset`/`limit` range that reads on; a png, jpeg, gif or webp comes back as the \
             image. Works while another agent holds the machine.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Workspace-relative file." },
                    "offset": { "type": "integer", "description": "First line, 1-based. Default 1." },
                    "limit": { "type": "integer", "description": "How many lines. Default as many as fit the cap." }
                },
                "required": ["path"]
            }),
        ),
        tool(
            ToolName::Outline,
            "The definitions in one file, one row per declaration — `line  <that line, cut to a \
             width>` — so a file's shape can be read without spending the window on its text. \
             Textual across many languages, best-effort: lines, not a compiler's answer, so \
             macro-generated items are invisible; a row is the file's own line, and doubles as \
             the anchor for read_file {offset} and edit_file {old_string}. A file with no \
             definitions answers with a sentence, not a refusal.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Workspace-relative file." }
                },
                "required": ["path"]
            }),
        ),
        tool(
            ToolName::WriteFile,
            "Create or replace a workspace file, parent directories included. Answers in one line: \
             what was written and what it replaced. For a change to an existing file: edit_file.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Workspace-relative file." },
                    "content": { "type": "string", "description": "The complete new content." }
                },
                "required": ["path", "content"]
            }),
        ),
        tool(
            ToolName::ListFiles,
            "List workspace files under a path, one per line; build and VCS directories \
             are skipped, and the cap ends the walk.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Workspace-relative directory or file. Default the root." }
                }
            }),
        ),
        tool(
            ToolName::Search,
            "Find a Rust regex in the workspace's text files: one `path:line: text` per match, \
             each line matched on its own — so `^`/`$` anchor a line and `\\n` can never match. \
             `context` (default 0) adds up to 10 lines either side of each match, like `rg -C`: \
             context rows are `path-line- text`, so a match is told from its neighbours by the \
             separator, and overlapping windows merge; a bigger ask is clamped to the 10, not \
             refused. `(?i)` is how case-insensitive is said, and a metacharacter meant literally \
             is escaped (`foo\\(bar\\)`). No lookaround or backreference, no `\\p{…}` classes, \
             and `\\w`/`\\b` are ASCII-only; `(?i)`'s fold is too (`é` does not match `É`). \
             Binary files are skipped.",
            json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "The Rust regex to find; every line is matched on its own." },
                    "path": { "type": "string", "description": "Directory or file to search. Default the root." },
                    "context": { "type": "integer", "description": "Lines either side of each match, like `rg -C`. Default 0; clamped to 10." }
                },
                "required": ["pattern"]
            }),
        ),
        tool(
            ToolName::Usages,
            "Find `symbol` used as a word in the workspace's text files, grouped by file with \
             the declaration-looking line first: one `  line  text` row per matching line. \
             Textual and best-effort — `held` in `beheld` is not a row, `self.held` is; no \
             identifier resolution, no scope, no call graph — so a comment or a string can be \
             a row and a miss is not proof the symbol is absent (the files the walk could \
             not read are counted). No `path`: `search { pattern, path }` is the tool that \
             narrows a file. And no word flag: the word is this call's own rule — \
             alphanumerics and `_` — so `\\b` semantics are written `\\b`, ASCII-only as the \
             search schema states.",
            json!({
                "type": "object",
                "properties": {
                    "symbol": { "type": "string", "description": "The word to find, e.g. `Workspace` or `search_tool`." }
                },
                "required": ["symbol"]
            }),
        ),
        tool(
            ToolName::RunCommand,
            "Run a shell command. A command that writes past 8 MiB of output is killed and its \
             result says so; the road on is a narrower command. A result too big for the context \
             window is cut, and the cut says how to read on.",
            json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "Sh command." },
                    "detach": { "type": "boolean", "description": "Return at once; it keeps running as a job (a server, a watch) and you are told when it finishes. One that outlives 60s detaches by itself; a job is killed after 4h." },
                    "exclusive": { "type": "boolean", "description": "Own the machine while it runs: siblings are refused, not interleaved." }
                },
                "required": ["command"]
            }),
        ),
        tool(
            ToolName::SpawnAgent,
            "Delegate a self-contained task to a subagent. Returns its id.",
            json!({
                "type": "object",
                "properties": {
                    "brief": { "type": "string" },
                    "title": { "type": "string", "description": "Optional. A 3 word, one-line description of the brief." },
                    "base": { "type": "string", "description": "Branch, tag or commit, resolved in this agent's workspace (`HEAD` is this agent's own). Without one: this workspace." }
                },
                "required": ["brief"]
            }),
        ),
        tool(
            ToolName::Status,
            "List your children and your jobs in one place: each child's state and branch, each \
             job's state, age and command; \u{2709} marks a result you have not read. A listing, not a \
             delivery \u{2014} wait hands results over.",
            json!({ "type": "object", "properties": {} }),
        ),
        tool(
            ToolName::Control,
            "Stop or message one thing you own: a child (`2`) or a job (`c2`), as status names it. \
             `message` is agent-only \u{2014} it steers a child, resuming one at rest, and needs `text`. \
             Stopping a child is not finishing: it keeps its context and work.",
            json!({
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "The target as status lists it: `2` for child agent #2, `c2` for job #c2." },
                    "action": { "type": "string", "enum": ["stop", "message"] },
                    "text": { "type": "string", "description": "The message, when action is message. Agent-only \u{2014} a job cannot be messaged." }
                },
                "required": ["id", "action"]
            }),
        ),
        tool(
            ToolName::Wait,
            "Block until nothing you own is still running \u{2014} every child and every job \u{2014} then \
             answer with one digest: a result you have not read comes in full, an already-read one as a \
             line. With `on`, wait for that one thing only \u{2014} the rest keeps running \u{2014} though a \
             result you have not read still ends the wait. A result nobody has read is handed over \
             first, whatever the machine is doing; otherwise a subagent's wait also waits while another \
             agent holds the machine, which is the road a refused command is retried by. Returns at \
             once when you have nothing to wait for \u{2014} nothing of yours running \
             or unread, and no other agent holding the machine; gives up after 10 minutes, naming what \
             still runs; a message to you ends the wait early and says so.",
            json!({
                "type": "object",
                "properties": {
                    "on": { "type": "string", "description": "Wait for this one thing only, named as status prints it: `2` for child agent #2, `c2` for job #c2; with `on` the machine lock is not waited for." }
                }
            }),
        ),
    ]
}

/// The tool set for leaf agents: everything, minus the orchestration tools,
/// so depth is bounded by what the model can see.
pub fn leaf_tool_schemas() -> Vec<Value> {
    tool_schemas()
        .into_iter()
        .filter(|schema| {
            let name = schema["function"]["name"].as_str().unwrap_or("");
            // A schema whose name is not a tool is a bug this filter cannot
            // hide: `schemas_match_the_tool_names` asserts the list matches.
            !ToolName::parse(name).is_some_and(ToolName::is_orchestration)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{ORCHESTRATION_TOOLS, TOOL_NAMES};

    /// The schemas and the executors are two lists that must agree; this is
    /// the test that keeps them in step (and in order).
    #[test]
    fn schemas_match_the_tool_names() {
        let schemas = tool_schemas();
        let names: Vec<String> = schemas
            .iter()
            .map(|schema| schema["function"]["name"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(names, TOOL_NAMES.to_vec());

        // A leaf keeps the workspace tools — the job tools among them, since a
        // leaf may run a build in the background while it edits — and none of
        // the delegation tools.
        let leaf = leaf_tool_schemas();
        let leaf_names: Vec<String> = leaf
            .iter()
            .map(|schema| schema["function"]["name"].as_str().unwrap().to_string())
            .collect();
        let workspace: Vec<&str> = TOOL_NAMES
            .iter()
            .copied()
            .filter(|name| !ORCHESTRATION_TOOLS.contains(name))
            .collect();
        assert_eq!(leaf_names, workspace);
    }

    /// Depth is bounded by what a leaf can see: the one delegation tool is gone
    /// and the workspace, file and job tools stay.
    #[test]
    fn a_leaf_keeps_the_workspace_and_job_tools() {
        let leaf = leaf_tool_schemas();
        let names: Vec<&str> = leaf
            .iter()
            .map(|schema| schema["function"]["name"].as_str().unwrap())
            .collect();
        assert_eq!(names.len(), 11);
        for kept in [
            "edit_file",
            "read_file",
            "outline",
            "write_file",
            "list_files",
            "search",
            "usages",
            "run_command",
            "status",
            "control",
            "wait",
        ] {
            assert!(names.contains(&kept), "a leaf loses {kept}");
        }
        assert!(!names.contains(&"spawn_agent"), "{names:?}");
    }

    /// `run_command` says what the code does with a command that writes past
    /// the output limit: it is *killed*, and the result says so. The schema
    /// used to describe a cut — which is what happens to a result too big for
    /// the *window*, and not what happens at the limit — so the model planned
    /// on reading on from a dead command's first bytes (finding F4).
    ///
    /// The machine block every agent reads says the same exception beside the
    /// detach it is the exception to, because "detaches into a job instead of
    /// dying" was the rule the kill violated.
    ///
    /// The figure is spelled here rather than read from `jobs::CMD_OUTPUT_LIMIT`:
    /// `mush` depends on this crate and not the other way round, so the schema
    /// cannot name that constant. The test pins the words, and a change to the
    /// limit has to change them here.
    #[test]
    fn the_command_schema_names_the_output_kill() {
        let run_command = tool_schemas()
            .into_iter()
            .find(|schema| schema["function"]["name"] == "run_command")
            .expect("run_command has a schema");
        let description = run_command["function"]["description"].as_str().unwrap();
        assert!(description.contains("killed"), "{description}");
        assert!(description.contains("8 MiB"), "{description}");
        assert!(
            description.contains("narrower"),
            "the road on is named: {description}"
        );
        // The machine block does not claim a command never dies: the one road
        // that kills it is stated beside the detach it is the exception to.
        assert!(MACHINE.contains("killed"), "{MACHINE}");
        assert!(MACHINE.contains("output limit"), "{MACHINE}");
    }

    /// The search schema says what the pattern is: a Rust regex, matched line
    /// by line, with the engine's two differences and the escape rule named —
    /// the old "literal string (no regex)" left a model free to write `a(1)`
    /// meaning it literally and read the miss as "it is not there". There is
    /// no `ignore_case` argument: `(?i)` is inside the pattern, and a flag the
    /// code does not read is the schema/code drift `edit_file` had (H20 item
    /// 3).
    #[test]
    fn the_search_schema_names_the_regex_and_its_limits() {
        let search = tool_schemas()
            .into_iter()
            .find(|schema| schema["function"]["name"] == "search")
            .expect("search has a schema");
        let description = search["function"]["description"].as_str().unwrap();
        assert!(description.contains("Rust regex"), "{description}");
        assert!(description.contains("(?i)"), "{description}");
        assert!(
            description.contains("lookaround") && description.contains("backreference"),
            "{description}"
        );
        assert!(description.contains(r"\p{"), "{description}");
        assert!(description.contains("ASCII"), "{description}");
        assert!(description.contains(r"foo\(bar\)"), "{description}");
        assert!(
            description.contains("fold is too"),
            "the case fold's ASCII limit is stated where `\\w`/`\\b`'s is: {description}"
        );
        let properties = search["function"]["parameters"]["properties"]
            .as_object()
            .expect("the properties are an object");
        assert!(properties.contains_key("pattern"), "{properties:?}");
        assert!(
            !properties.contains_key("ignore_case"),
            "the flag is gone from the schema: {properties:?}"
        );
    }

    /// `usages` takes the symbol and nothing else: no `path` — `search
    /// { pattern, path }` is the call that narrows a file — and no word flag
    /// anywhere, which the schema used to promise ("a word toggle") while none
    /// existed. The word is the rule's own, alphanumerics and `_`; a caller who
    /// wants a boundary writes `\b` into a `search` pattern and gets the
    /// engine's ASCII rule, not this one — a letter outside ASCII is a word
    /// character here, which `\bcafé\b` misses (`crate::tools`' argument).
    #[test]
    fn the_usages_schema_takes_one_argument_and_promises_no_word_toggle() {
        let usages = tool_schemas()
            .into_iter()
            .find(|schema| schema["function"]["name"] == "usages")
            .expect("usages has a schema");
        let parameters = &usages["function"]["parameters"];
        let properties = parameters["properties"]
            .as_object()
            .expect("the properties are an object");
        assert_eq!(
            properties.keys().collect::<Vec<_>>(),
            vec!["symbol"],
            "the one argument is the symbol: {properties:?}"
        );
        assert_eq!(parameters["required"], json!(["symbol"]));
        let description = usages["function"]["description"].as_str().unwrap();
        assert!(!description.contains("word toggle"), "{description}");
        assert!(
            description.contains("search { pattern, path }"),
            "the call that narrows a file is named: {description}"
        );
        assert!(
            description.contains("alphanumerics and `_`"),
            "{description}"
        );
        // The code half: the rule keeps a word `\b` would miss.
        assert!(crate::usages::is_usage("café", "café"));
    }

    /// A search's `context` is how many lines either side of a match the answer
    /// carries, and the schema states the three things a model must be able to
    /// count on: the clamp's own number (a giant context is answered with the
    /// ten that fit, not refused), the row shape that tells a neighbour from a
    /// match, and the default that keeps the old answer. The figure is read
    /// from [`crate::workspace::SEARCH_CONTEXT_MAX`] rather than repeated here,
    /// because unlike a job's output limit this constant lives in the same
    /// crate as the schema.
    #[test]
    fn the_search_schema_names_context_its_shape_and_its_clamp() {
        use crate::workspace::SEARCH_CONTEXT_MAX;
        let search = tool_schemas()
            .into_iter()
            .find(|schema| schema["function"]["name"] == "search")
            .expect("search has a schema");
        let description = search["function"]["description"].as_str().unwrap();
        assert!(
            description.contains(&format!("{SEARCH_CONTEXT_MAX} lines either side")),
            "the clamp is stated with the constant's number: {description}"
        );
        assert!(description.contains("clamped"), "{description}");
        assert!(
            description.contains("path-line- text"),
            "the context row's shape is spelled: {description}"
        );
        let properties = search["function"]["parameters"]["properties"]
            .as_object()
            .expect("the properties are an object");
        let context = &properties["context"];
        assert_eq!(context["type"], "integer");
        let context_description = context["description"].as_str().unwrap();
        assert!(
            context_description.contains("Default 0"),
            "{context_description}"
        );
        assert!(
            context_description.contains(&SEARCH_CONTEXT_MAX.to_string()),
            "the property carries the clamp too: {context_description}"
        );
    }

    /// The root's schemas must fit the tokens `Config::history_budget`
    /// reserves for them, or every request quietly overshoots the window. The
    /// measurement is printed, so a shrink is as visible as a growth.
    #[test]
    fn schemas_fit_the_budget_reserve() {
        let bytes = serde_json::to_string(&tool_schemas()).unwrap().len();
        eprintln!("root schemas: {bytes} bytes");
        assert!(
            bytes <= crate::config::SCHEMA_TOKENS * 3,
            "root schemas grew to {bytes} bytes — raise Config::SCHEMA_TOKENS"
        );
    }

    /// `wait`'s one argument, and its shape: a single target named as `status`
    /// prints it, optional (a bare wait is still everything), with a wrong type
    /// refused rather than defaulted — the one shape H15's trap allows. The
    /// listing takes none, and `control` still names its target the same way.
    #[test]
    fn a_wait_target_is_one_optional_thing_and_the_listings_take_none() {
        let function = |tool: &str| {
            tool_schemas()
                .into_iter()
                .find(|schema| schema["function"]["name"] == tool)
                .expect("the tool has a schema")["function"]
                .clone()
        };
        assert_eq!(
            function("status")["parameters"]["properties"]
                .as_object()
                .map(|p| p.len()),
            Some(0),
            "status takes no arguments"
        );
        let wait = function("wait");
        let properties = wait["parameters"]["properties"]
            .as_object()
            .expect("wait has properties");
        assert_eq!(
            properties.len(),
            1,
            "wait takes the one target: {properties:?}"
        );
        let on = &properties["on"];
        assert_eq!(on["type"], "string");
        let on_description = on["description"].as_str().unwrap();
        assert!(
            on_description.contains("`2`") && on_description.contains("`c2`"),
            "the target is named the way status prints it: {on_description}"
        );
        assert!(
            on_description.contains("machine"),
            "the machine lock stays bare wait's road back: {on_description}"
        );
        assert!(
            wait["parameters"].get("required").is_none(),
            "the target is optional — a bare wait is still everything"
        );
        let call = wait["description"].as_str().unwrap();
        assert!(
            call.contains("still ends the wait"),
            "the yield rule is said where the call is chosen: {call}"
        );
        // `control` names its target as `status` prints it, and `message` says
        // it is the agent-only action.
        let control = function("control")["parameters"].clone();
        assert_eq!(control["properties"]["id"]["type"], "string");
        assert_eq!(control["properties"]["action"]["enum"][1], "message");
        assert!(control["properties"]["text"]["description"]
            .as_str()
            .unwrap()
            .to_lowercase()
            .contains("agent-only"));
    }

    /// The spawn schema's `title` is the row's name and nothing the code
    /// requires: `spawn_tool` reads it with [`crate::tools::arg_string_opt`], so
    /// a missing or blank one is a real answer — the row derives its handle from
    /// the brief — and `required` holds exactly what the call cannot run
    /// without, `brief`. The title's own sentence says the two facts the code
    /// makes true: it is *optional*, and it is *one line*, because the row
    /// paints one (finding F14; the newline fold itself is `spawn_tool`'s now,
    /// in `agent.rs`, pinned by
    /// `a_title_with_a_newline_cannot_reach_a_one_line_row`).
    #[test]
    fn the_spawn_schema_does_not_require_a_title_the_code_treats_as_optional() {
        let spawn = tool_schemas()
            .into_iter()
            .find(|schema| schema["function"]["name"] == "spawn_agent")
            .expect("the tool has a schema")["function"]
            .clone();
        let parameters = &spawn["parameters"];
        // Exactly what the call cannot run without: `spawn_tool` reads `brief`
        // with `tools::arg_string` and refuses without it, while `title` and
        // `base` go through `arg_string_opt`. An exact list, so a field added
        // tomorrow is a failing test rather than a silent requirement.
        assert_eq!(
            parameters["required"],
            serde_json::json!(["brief"]),
            "the code takes a missing title and derives the row's handle"
        );
        let required = parameters["required"].as_array().unwrap();
        assert!(
            !required.iter().any(|key| key == "title"),
            "a title the code treats as optional is not required: {required:?}"
        );
        // The code half this crate holds: `arg_string_opt` — the helper
        // `spawn_tool` reads the field with — answers an absent title with
        // `None`, never an error.
        assert_eq!(
            crate::tools::arg_string_opt(&json!({ "brief": "port the parser" }), "title").unwrap(),
            None
        );
        // And the other surface the model reads before it calls: the delegation
        // line marks `title` optional the way it marks `base`, and says where a
        // missing one leaves the row.
        assert!(
            DELEGATION.contains("spawn_agent(brief, title?, base?)")
                && DELEGATION.contains("title is optional"),
            "the policy says the call's real shape: {DELEGATION}"
        );
        let title = parameters["properties"]["title"]["description"]
            .as_str()
            .expect("the title is described");
        assert!(
            title.to_lowercase().contains("optional"),
            "the schema calls optional what the code takes optionally: {title}"
        );
        assert!(
            title.contains("one-line"),
            "the row paints one line: {title}"
        );
    }

    /// The owner's root-only rules (2026-09-26): the three moves and the fine
    /// line between a small change and a child's work, a question answered
    /// rather than turned into work, the answer as short as the truth takes, a
    /// mistake named, and a human already watching the change as its test. A
    /// subagent has no human in front of it — its prompt must not carry the
    /// root's own manners, or the words are paid for on every request by every
    /// leaf for nothing.
    #[test]
    fn the_root_prompt_owns_the_human_facing_rules() {
        let root = system_prompt("/tmp/ws");
        assert!(root.contains("Three moves"));
        assert!(root.contains("it is a judgement"));
        assert!(root.contains("do not quietly do it"));
        assert!(root.contains("You need no one's word for"));
        assert!(root.contains("You need their word for"));
        assert!(root.contains("Two tempos"));
        assert!(root.contains("the cheapest true check"));
        assert!(root.contains("A question gets an answer, not a child"));
        assert!(root.contains("a yes/no question gets one sentence"));
        assert!(root.contains("When you were wrong, say so plainly and correct the record"));
        assert!(root.contains("they are the test"));
        assert!(root.contains("Commit on the human's word"));
        let leaf = subagent_prompt("/tmp/x", 3, true, false);
        assert!(!leaf.contains("Three moves"));
        assert!(!leaf.contains("You need no one's word for"));
        assert!(!leaf.contains("Two tempos"));
        assert!(!leaf.contains("not a child"));
        assert!(!leaf.contains("say so plainly"));
        assert!(!leaf.contains("their lane"));
        assert!(!leaf.contains("Commit on the human's word"));
    }

    /// The owner's rules of 2026-09-26, in `RULES` so they reach every prompt
    /// shape — the root's, a delegating subagent's and a leaf's: prefer less
    /// (removal outranks addition) and be efficient (the shortest true road,
    /// and a benchmark or a sweep gets its time without asking again). The
    /// fragments pinned are each rule's identifying words, not every sentence:
    /// a rewording that keeps each rule is a rewording this test allows.
    #[test]
    fn the_shared_rules_reach_every_prompt() {
        for prompt in [
            system_prompt("/tmp/ws"),
            subagent_prompt("/tmp/ws", 1, true, true),
            subagent_prompt("/tmp/ws", 3, false, false),
        ] {
            for rule in [
                "Prefer less",
                "say what you did not build",
                "Be efficient",
                "gets the time it needs without asking again",
            ] {
                assert!(prompt.contains(rule), "{rule:?} is missing from: {prompt}");
            }
        }
    }

    #[test]
    fn subagent_prompt_keeps_role_and_depth_out_of_the_task() {
        let prompt = subagent_prompt("/tmp/x", 2, false, true);
        assert!(prompt.contains("depth 2"));
        assert!(prompt.contains("mush subagent"));
        // The task is a user message, never part of the system prompt.
        assert!(!prompt.contains("PARENT TASK"));
        assert!(!prompt.contains("port the parser"));
        // Subagents get the same workspace rules as the root, from one block.
        assert!(prompt.contains("Rules:"));
        assert!(prompt.contains(&rules(false)));
        assert!(prompt.contains("`/tmp/x`"));
    }

    /// The delegation policy is readable exactly by the agents that have the
    /// orchestration tools: a depth-1 subagent can spawn, so it must know its
    /// brief carries everything; a leaf cannot, so it is not told to (audit row
    /// 6).
    #[test]
    fn only_a_delegating_subagent_reads_the_delegation_policy() {
        assert!(subagent_prompt("/tmp/ws", 1, false, true).contains("Delegation:"));
        assert!(!subagent_prompt("/tmp/ws", 3, false, false).contains("Delegation:"));
    }

    /// The shared-workspace rule the model reads is the guard's own, not a
    /// narrowing of it: `agent::Writers` and the spawn admission count the
    /// *directory's* live writers tree-wide, with only a delegated shared child
    /// booked and the spawner's own run filtered out (finding F13). Who is
    /// counted, what "live" means, the directory rather than the parent's
    /// books, and the exemption are four facts the sentence owes, because a
    /// model that reads the old one believes its grandchild's write is not
    /// there.
    #[test]
    fn the_delegation_policy_states_the_directorys_live_writers() {
        for owed in [
            "only one shared child may run at a time",
            "the directory's live writers, tree-wide",
            "not only the children your own books name",
            "a grandchild working here counts",
            "a child whose run has ended does not",
            "your own run is exempt",
        ] {
            assert!(
                DELEGATION.contains(owed),
                "the policy owes `{owed}`: {DELEGATION}"
            );
        }
        assert!(
            !DELEGATION.contains("only one such child"),
            "the old narrowing is gone, not merely qualified: {DELEGATION}"
        );
    }

    /// The root is the one agent whose work is the picture and the person, and
    /// its prompt says so: the role, the reason an edit of its own is the wrong
    /// shape for it, and the delegation mechanics underneath. A child is handed
    /// a brief rather than a role, so it reads the mechanics and none of the
    /// "talk to the human" sentence — the two prompts share everything they
    /// can and nothing they cannot.
    #[test]
    fn the_root_is_told_its_job_is_the_overview_and_the_human() {
        let root = system_prompt("/tmp/ws");
        assert!(root.contains(ROOT_ROLE), "{root}");
        assert!(root.contains("talk to the human"), "{root}");
        assert!(
            root.contains("no brief, no branch and no second reader"),
            "{root}"
        );
        assert!(root.contains("Delegation:"), "{root}");

        let child = subagent_prompt("/tmp/ws", 1, false, true);
        assert!(!child.contains(ROOT_ROLE), "{child}");
        assert!(!child.contains("talk to the human"), "{child}");
        // What a delegating child does read is the policy: the work is the
        // children's there too.
        assert!(child.contains("Delegate the work itself"), "{child}");
    }

    #[test]
    fn subagent_prompt_names_an_isolated_worktree() {
        let prompt = subagent_prompt("/tmp/wt/3", 1, true, false);
        assert!(prompt.contains("worktree of your own branch"), "{prompt}");
        assert!(prompt.contains("`/tmp/wt/3`"), "{prompt}");
        // What a fresh worktree *is*, where its submodules come from, and the one
        // thing it must not do with git: a child that finds an empty
        // `third_party/` must know that the tree is a checkout of refs, that mush
        // places submodules from the objects already on disk and never from a
        // remote, and that a remote is not its to reach for — the owner's rule
        // for an isolated child, whose branch nobody asked to publish.
        assert!(
            prompt.contains("a checkout of refs, not a copy of the parent's tree"),
            "{prompt}"
        );
        assert!(prompt.contains("never from a remote"), "{prompt}");
        assert!(
            prompt.contains("fetches from or pushes to a remote origin"),
            "{prompt}"
        );
        // A shared child gets the shared-workspace sentence instead.
        let shared = subagent_prompt("/tmp/wt/3", 1, false, false);
        assert!(!shared.contains("worktree of your own branch"), "{shared}");
        assert!(
            !shared.contains("fetches from or pushes to a remote origin"),
            "{shared}"
        );
    }

    /// Only an isolated child's workspace is a worktree of its own branch, so
    /// reaching outside it would mean the parent checkout or a sibling tree:
    /// the never-touch sentence is its rule alone. The root and a
    /// shared-workspace child work in the human's own checkout and must not be
    /// told it; the rest of the workspace bullet is everyone's, from the one
    /// shared block, and the isolated rules are the shared ones plus that one
    /// sentence.
    #[test]
    fn only_an_isolated_subagent_is_told_never_to_touch_outside_paths() {
        let isolated = subagent_prompt("/tmp/wt/3", 1, true, false);
        assert!(
            isolated.contains("Never touch paths outside the workspace."),
            "{isolated}"
        );
        for prompt in [
            system_prompt("/tmp/ws"),
            subagent_prompt("/tmp/ws", 1, false, true),
            subagent_prompt("/tmp/ws", 3, false, false),
        ] {
            assert!(
                !prompt.contains("Never touch paths outside the workspace."),
                "only an isolated child reads the never-touch rule: {prompt}"
            );
            assert!(
                prompt.contains(
                    "Work inside the workspace: paths are workspace-relative \
                     (\"src/main.rs\", not an absolute path), and a command runs with its cwd \
                     at the workspace root."
                ),
                "the shared workspace bullet reaches everyone: {prompt}"
            );
        }
        assert_eq!(
            rules(true).replacen(ISOLATED_RULE, "", 1),
            rules(false),
            "the isolated rules differ from the shared ones by that sentence alone"
        );
        assert_eq!(
            rules(false).matches("Never touch").count(),
            0,
            "the shared block does not carry the sentence"
        );
    }

    /// Every tool already runs in the workspace with its cwd at the root, so
    /// paths are workspace-relative and nothing invites an absolute one. The
    /// rule lives in the shared prompt block and is not restated in
    /// `run_command`'s schema: one home, so the two cannot drift (the schema
    /// says what the call is, the prompt how to work). The never-touch sentence
    /// is the isolated child's alone
    /// (`only_an_isolated_subagent_is_told_never_to_touch_outside_paths`).
    #[test]
    fn the_prompts_keep_commands_in_the_workspace_root() {
        for prompt in [
            system_prompt("/tmp/ws"),
            subagent_prompt("/tmp/ws", 1, true, true),
            subagent_prompt("/tmp/ws", 3, false, false),
        ] {
            let lower = prompt.to_lowercase();
            assert!(lower.contains("workspace-relative"), "{prompt}");
            assert!(lower.contains("cwd at the workspace root"), "{prompt}");
            assert!(
                !lower.contains("bounded number of turns") && !lower.contains("turn budget"),
                "no turn budget exists to size a brief against: {prompt}"
            );
        }
    }

    /// The prompt says what the tools promise: that a long command detaches
    /// rather than being killed, and that `exclusive` buys the whole machine.
    /// A model that does not know this writes `timeout`-shaped commentary in
    /// every summary instead of using the tools.
    #[test]
    fn the_prompts_say_the_machine_is_shared() {
        let root = system_prompt("/tmp/ws");
        assert!(root.contains("The machine is shared"), "{root}");
        assert!(root.contains("exclusive=true"), "{root}");
        assert!(
            root.contains("holds the machine"),
            "the refusal a sibling reads is quoted, so the model recognises it: {root}"
        );
        assert!(root.contains("worktree isolates files"), "{root}");
        // A subagent gets the same facts, from the same block.
        let child = subagent_prompt("/tmp/ws", 1, true, false);
        assert!(child.contains("machine is shared"), "{child}");
        assert!(child.contains("exclusive=true"), "{child}");
    }

    /// The lock refusal has a road back that is not a retry — and it is the
    /// machine block that owns it (`wait` spans the hold) and `wait`'s schema
    /// that owns what the call covers. The two cannot disagree: the refusal in
    /// `jobs.rs` sends the model to a wait that its own schema describes.
    ///
    /// The wait is scoped to a subagent, because the root's is not this wait:
    /// the root works beside a holder, so a blocking wait for a lock it never
    /// took is exactly what its exemption spares it.
    #[test]
    fn the_prompts_say_how_a_refused_command_gets_retried() {
        let root = system_prompt("/tmp/ws");
        assert!(
            root.contains("a subagent's `wait` is the road back")
                && root.contains("it blocks until the machine is free"),
            "the road back is the machine block's fact: {root}"
        );
        assert!(
            root.contains("Never retry a refused call in a loop"),
            "{root}"
        );
        // The exemption is said where the root reads the lock's rule, so the
        // orchestrator does not sit out a lock it never took — and the wait is
        // scoped in the same breath, so it does not read the subagent's wait as
        // its own.
        assert!(root.contains("The root is exempt"), "{root}");
        assert!(
            root.contains("its `wait` does not block on the lock"),
            "{root}"
        );
        // The block must not promise that *one* wait frees the lock: a wait
        // with an unread result to hand over comes back first, holding the
        // lock — what the call hands over, and in what order, is the schema's
        // fact, and the block points at it rather than spelling it twice.
        assert!(
            root.contains(
                "however many waits that takes — the schema says what each one hands over"
            ),
            "{root}"
        );
        assert!(
            subagent_prompt("/tmp/ws", 1, true, true)
                .contains("a subagent's `wait` is the road back"),
            "a subagent is refused, so it is the one that needs the wait"
        );

        // And `wait`'s own schema says what the call now covers: the machine,
        // its 10-minute cap, and the early release a message causes (the
        // three facts audit item 2 found the context did not state).
        let wait = tool_schemas()
            .into_iter()
            .find(|schema| schema["function"]["name"] == "wait")
            .expect("wait has a schema");
        let description = wait["function"]["description"].as_str().unwrap();
        assert!(
            description.contains("another agent holds the machine"),
            "{description}"
        );
        assert!(
            description.contains("handed over first"),
            "an unread result outranks the machine wait: {description}"
        );
        assert!(description.contains("10 minutes"), "{description}");
        assert!(description.contains("ends the wait early"), "{description}");
        // And what "nothing to wait for" means, since the immediate return is
        // the one clause a locked-out agent could read as "the wait the refusal
        // named comes straight back": a read result is nothing to wait for, and
        // the machine is named as what would otherwise be one.
        assert!(
            description.contains(
                "nothing of yours running or unread, and no other agent holding the machine"
            ),
            "{description}"
        );
    }

    #[test]
    fn compaction_message_carries_the_summary() {
        let message = compaction_message("did the thing");
        assert!(message.contains("Context compacted"));
        assert!(message.trim_end().ends_with("did the thing"));
    }
}
