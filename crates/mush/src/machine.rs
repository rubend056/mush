//! The shell seam: starting a command, and watching one.
//!
//! `shell` asks a running command exactly three questions — has it
//! ended, how much has it written, what did it write — and performs exactly one
//! action on it: stop it — the process group it was given, and everything still
//! in it. The group is the reach, because the group is the thing mush can
//! signal: a command that leaves it (`setsid`, `setpgid`, a daemon that makes
//! its own session) is outside cleanup's reach, and neither [`Job::kill`] nor
//! [`Job::end_group`] can follow it. [`Machine`] + [`Job`] are those four
//! things and nothing else.
//!
//! The real impl is the shell as it always was: `sh -c` in the workspace, its
//! own process group, and a `SIGKILL` to the whole process group — sent in
//! process ([`kill_group`]), so no `kill` program on `PATH` can stand between
//! mush and a group it must end — when the command's end is mush's doing
//! ([`Job::kill`]) and when the command ended by itself with the group still
//! standing ([`Job::end_group`]). The output is where it is no longer as it
//! always was: it used to be two named scratch files in the system temp
//! directory, each handed to the child as stdout or stderr, and it is now two
//! pipes drained by a reader thread each into a bounded in-memory capture
//! ([`Capture`]).
//!
//! The files had to go because the filesystem they lived on could fail: on a
//! machine whose `/tmp` is a small memory-backed tmpfs (3.8 GB on the box this
//! was found on), a build filled it; creating a 0-byte scratch file still
//! succeeded, every child write then failed with `ENOSPC`, and stderr was
//! unwritable into the same full disk — so mush reported `exit 1` with empty
//! output and no hint that capture itself had failed. A pipe has no filesystem
//! in its path, so that failure class and its silent misreport cannot happen.
//! What replaced it keeps three invariants:
//!
//! - **The reader never stops draining.** A pipe buffer is only about 64 KiB;
//!   a reader that stopped once its window was full would block a chatty child
//!   on its next write for the rest of its life. Past the retained head and
//!   tail windows ([`CAPTURE_WINDOW`]) every byte is still read and counted,
//!   then dropped, until EOF.
//! - **Truncation is decided from the exact byte count, not from a window.**
//!   Every byte read is counted (saturating), and `output`/`tail` mark a cut
//!   whenever the stream holds more than what is shown — including the case
//!   where the retained window itself is shorter than the cap the caller asked
//!   for.
//! - **An exit waits, bounded, for the last bytes to land.** [`Job::poll`]
//!   seeing the child exit is not the reader threads reaching EOF, so `poll`
//!   waits up to [`DRAIN_DEADLINE`] for both readers before reporting the end —
//!   after ending what the command left in its group (the answer
//!   [`Job::end_group`] hands back), which closes leftover group members'
//!   inherited write ends and lets the readers reach EOF. The deadline is what
//!   keeps a process that escaped the group (`setsid`) from pinning the wait:
//!   it may hold the write end open forever, and mush will not. Accepted
//!   consequence: a survivor that escaped its group and outlives mush now gets
//!   `EPIPE`/`SIGPIPE` on its next write once the read end closes (when mush
//!   exits), instead of writing into an unlinked file nobody reads — a process
//!   outside mush's reach was never mush's to keep writing for.
//!
//! Two things are not as they always were: the child is started at
//! [`CHILD_NICE`], a guest on the human's machine, and it is handed the
//! inherited environment **minus mush's secrets**, so a command cannot read
//! the provider credential ([`Shell`]).
//!
//! The fake scripts end states, output sizes and kills, so the timeout, the
//! cancellation and the output cap — the three ways a command *stops* — are
//! asserted in process: no `sh`, no `sleep`, no `yes`.

use std::io::{ErrorKind, Read};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use mush_core::secrets::scrub;
use mush_core::whole_disk;
use mush_core::workspace::{
    tail_for_model, tail_truncated_marker, truncate_for_model, truncated_marker,
};

/// What to run, and where.
///
/// The timeout and the output limit are deliberately *not* here: they decide
/// when the watcher stops waiting, not how the command is started, and the
/// watcher is the only thing that can reach the clock.
pub struct ShellCommand<'a> {
    pub command: &'a str,
    pub root: &'a Path,
}

/// How a command ended, as the machine can tell it.
///
/// A process a signal killed has no exit code at all — the shell spells such a
/// death `128 + n` — and mush spelled it `-1`, a number no command returns and
/// one that says nothing about what ended it: an OOM kill (`9`) and the
/// command's own `SIGSEGV` (`11`) read identically (finding B6). Telling the
/// two apart is the machine's to do; what to *make* of either death is the
/// surfaces' business, not this module's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    /// It ended by itself, with this exit code.
    Exited(i32),
    /// A signal killed it, and this is the signal's number.
    Signalled(i32),
    /// The status names neither an exit code nor a signal. A state of its own
    /// rather than a sentinel code: `-1` was the old spelling and it reads as a
    /// real exit code, one a reader could act on (finding H26). A stopped wait
    /// status with no stop signal is one such status — `code` and `signal` both
    /// answer `None` for it — and what this buys is that the machine says so
    /// instead of naming a number nothing returned.
    Unknown,
}

/// One command that has started, as the watcher sees it.
pub trait Job: Send {
    /// How it ended, if it has: its own exit code, or the signal that killed
    /// it (see [`End`]). `None` while it runs.
    fn poll(&mut self) -> Result<Option<End>, String>;

    /// Bytes written to stdout and stderr together — the number the output
    /// limit is measured against. Counted by the capture as the pipes are
    /// drained, so it is exact even past the retained windows and for a
    /// background job that inherited the pipes too.
    fn written(&self) -> u64;

    /// The first `cap` bytes of each stream, marked when truncated, exactly as
    /// the model would read them. Whether the marker is there is decided from
    /// the exact byte count: a stream longer than what is shown always says
    /// so, even when a bounded capture's window was the cut.
    fn output(&self, cap: usize) -> (String, String);

    /// The *last* `cap` bytes of each stream, marked when truncated. This is
    /// the window a detached job keeps: a job ends, and what it ended with is
    /// the part worth reading (see `crate::jobs`). A running job is read from
    /// here too, so what `status` shows and what the completion reports
    /// are the same bytes. Truncation is marked from the exact byte count, as
    /// [`Job::output`]'s is.
    fn tail(&self, cap: usize) -> (String, String);

    /// The process group this job's command leads, where the machine gave it
    /// one: the real [`Shell`] starts every command with `process_group(0)`, so
    /// its leader's pid *is* the group's id.
    ///
    /// The registry reads it in production to journal every live group in
    /// `.mush/jobs.json`, so a crash's leftovers can be found and killed by the
    /// next mush in the same workspace; the same number is what a test's
    /// fixture guards the moment a group exists.
    ///
    /// `None` is the default and the honest answer for a job that leads no
    /// group of its own: a scripted stand-in, a machine whose commands share
    /// mush's group. A job that *wraps* another answers `None` too — a decorator
    /// leads nothing — so a caller that needs the group must ask the job that
    /// leads it, never a wrapper around it.
    fn process_group(&self) -> Option<u32> {
        None
    }

    /// Stop it, and everything still in the process group it was given. The
    /// group is the thing mush can signal, so it is also the reach: a process
    /// that left it (`setsid`, `setpgid`, a daemon that made its own session)
    /// is outside the kill and no cleanup here can follow it. Idempotent for
    /// real: the second call is a no-op, because the first reaped the leader
    /// and the id a group call would aim at is then free to be handed to
    /// somebody else's process group (finding E6).
    ///
    /// A group the kill could not end is not swallowed: [`Job::kill_failure`]
    /// owes the one sentence about it, and the job's own window is where the
    /// watcher says it.
    fn kill(&mut self);

    /// The one thing the last [`Job::kill`] could not finish, if anything: the
    /// command's process group could not be signalled, so the kill took the
    /// leader and left the rest of the group behind. A question of its own
    /// rather than `kill`'s return value because the failure is read in one
    /// other place — the watcher that builds the job's completion — and the
    /// second kill is a no-op with nothing to report (finding E6).
    ///
    /// `None` for the ordinary kill, and for a job whose kill cannot fail.
    fn kill_failure(&self) -> Option<String> {
        None
    }

    /// End what a command that has already ended left behind: the processes
    /// still in its process group, and how many of them that took.
    ///
    /// The boundary is the group itself: a process that left it (`setsid`,
    /// `setpgid`, a daemon that made its own session) is not a member this read
    /// can find, so it is not in the count and no signal from here reaches it.
    /// Re-parenting alone does not put a process outside: the parent dying
    /// changes who reaps it, not the group it is in, so the `cmd &` child and
    /// the double-forked grandchild that did not make its own session are still
    /// members here.
    ///
    /// A command's end is its leader's end ([`Job::poll`]), and a command that
    /// ended by itself was never signalled — so `cmd &` (the shell exits, its
    /// child stays in the group mush gave it) and a script that double-forks
    /// without a new session would leave a process running in a group mush
    /// made, in no registry and on no clock: not `stop`, not `kill_all`, not
    /// the age ceiling, and not the output cap, whose watcher has gone (finding
    /// E3). The group is mush's by construction (`process_group(0)`), so the
    /// watcher takes it here, before it reports the command's own end.
    ///
    /// An implementation may take the group inside [`Job::poll`] the moment it
    /// sees the leader end — the real [`Shell`] does, so that a leftover
    /// member's inherited output pipe closes before its bounded drain wait —
    /// and answer this call from what it took; the watcher still calls it
    /// after `poll` reports the end, as the one place the count is read.
    ///
    /// `Ok(0)` is the ordinary answer and means there was nothing left to end.
    /// The leader must already be reaped: while it runs, the group is led by a
    /// live process and [`Job::kill`] is the road that takes it — which is also
    /// the whole answer for a command mush *stopped* rather than one that
    /// finished, so a stop road calls nothing here and reports nothing about
    /// the group. An implementation that cannot prove the group is still this
    /// command's must answer `Ok(0)` rather than signal an id the kernel may
    /// have reissued — a pid is not reissued while a process group still holds
    /// it, so finding a member is the proof.
    fn end_group(&mut self) -> Result<usize, String>;
}

/// How a command is started. One method: there is nothing else the watcher
/// needs to know about a machine to run a command on it.
pub trait Machine: Send + Sync {
    fn spawn(&self, cmd: &ShellCommand) -> Result<Box<dyn Job>, String>;
}

/// The scheduling priority every command mush starts is given: `nice` 10.
///
/// Linux niceness runs from -20 (most urgent) to 19 (least), and 0 is the
/// default a process starts at. Ten is *lower* priority than everything the
/// human's own shell starts — their editor, their own tests, their typing —
/// which is the whole point: a build an agent launched queues behind the
/// human's machine, never in front of it. The value is one constant, so the
/// human can ask for another one. It is 10 — a courtesy, not a floor: far
/// enough below the human's own work that an agent's command queues behind it,
/// and not the 19 Linux allows as the least urgent, because parking a command
/// behind everything else on the machine is a judgement about the whole
/// machine, and a guest does not make it.
///
/// Failure is ignored on purpose: the priority is a courtesy, never a
/// precondition, and a command that cannot be niced still runs. The one
/// refusal in practice is the harmless direction — a mush that is already
/// *less* urgent than this (a mush someone launched under `nice`, or a test
/// process somebody started at a lower priority) cannot hand a child a better
/// priority without `CAP_SYS_NICE`, so the child keeps the inherited, even
/// lower one. Still a guest, which is what the constant is for.
///
/// The few microseconds between the spawn and the `setpriority` are the only
/// window where a command can run at the priority mush itself was started
/// with before the call settles its priority — the default 0, when the
/// human's own shell started mush. Nothing anyone can feel fits in that
/// window: `fork` has barely returned, and no build has done a millisecond of
/// work by the time it closes.
///
/// [`Shell::spawn`] is the one door every command mush runs passes through — a
/// `shell`, a `run_in_background: true` job, a foreground call handed to the
/// registry, the human's own command — so the priority is set there and
/// nowhere else, and the fact holds for every one of them at once.
const CHILD_NICE: i32 = 10;

/// The real one: `sh -c`, its own process group, stdout and stderr captured
/// through pipes into bounded memory windows, a guest at [`CHILD_NICE`] — and
/// **without mush's secrets**.
///
/// The output goes through pipes rather than the pair of named scratch files
/// in the system temp directory this used to hand the child: on a machine whose
/// `/tmp` is a small memory-backed tmpfs, a build could fill it so that
/// creating a scratch file still succeeded while every write into it failed
/// with `ENOSPC` — and stderr failed the same way, so mush reported `exit 1`
/// with empty output and no sign that capture had broken (the module docs carry
/// the full story and the invariants the capture keeps). A pipe has no
/// filesystem in its path.
///
/// The priority is set on this spawn alone (the constant's doc has the
/// reasons), and this is the one door every command mush runs passes through:
/// a `shell`, a `run_in_background: true` job, a foreground call handed to the
/// registry, the human's own command.
///
/// A command sees the environment the human's own shell would have handed it —
/// `PATH`, `HOME`, `LANG`, `EDITOR`, their tooling — minus
/// [`mush_core::secrets::SECRET_ENV`]: `MUSH_API_KEY` is not in it. The
/// credential is mush's, its one road is the wire, and this child's output is a
/// tool result — the store keeps that verbatim and the attach socket hands it
/// to any local user, so a command that could read the key could put it
/// somewhere durable in one turn (finding C1). The removal is [`scrub`]'s —
/// one list, and every child mush starts for itself is taken through it.
pub struct Shell;

impl Machine for Shell {
    fn spawn(&self, cmd: &ShellCommand) -> Result<Box<dyn Job>, String> {
        // The whole-disk walk guard, before anything exists: every command
        // mush starts comes through here — a `shell`, a `run_in_background: true`
        // job, a handover to the registry — so no tool argument and no road
        // can skip the one door. A refusal is this spawn's `Err`, the road a
        // spawn failure already travels: the command's own result sentence
        // (`error: …`), built by `mush_core::whole_disk`. Nothing is created
        // and no shell runs, so a command that would walk the disk costs the
        // machine nothing at all.
        if let Some(refusal) = whole_disk::refusal(cmd.command, cmd.root) {
            return Err(refusal);
        }
        let mut shell = Command::new("sh");
        shell
            .arg("-c")
            .arg(cmd.command)
            .current_dir(cmd.root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // The command is the model's, the credential is mush's: `Shell`'s doc
        // says what is taken out and why.
        scrub(&mut shell);
        // Its own process group, so a signal aimed at mush never lands on a
        // build and cleanup can target the group the command was given — every
        // process still in it. A command that leaves that group (`setsid`,
        // `setpgid`, a daemon that makes its own session) puts itself outside
        // cleanup's reach, and nothing here can follow it.
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            shell.process_group(0);
        }
        let mut child = shell
            .spawn()
            .map_err(|e| format!("could not run command: {e}"))?;
        // A command is a guest on the human's machine: [`CHILD_NICE`]. This is
        // the one door every command mush starts passes through, so the
        // courtesy is set here and nowhere else. Failure is deliberately
        // ignored — [`CHILD_NICE`]'s doc says why — and the window between the
        // spawn above and this call is a few microseconds, the only ones a
        // command can spend at the priority mush itself was started with
        // before this call settles its priority.
        if let Some(pid) = rustix::process::Pid::from_raw(child.id() as i32) {
            let _ = rustix::process::setpriority_process(Some(pid), CHILD_NICE);
        }
        // The pipes are drained from the moment the child exists: a command
        // that prints before the parent gets here blocks only on a full pipe
        // buffer, and the reader threads take it from there. A failure to
        // start either reader is a spawn failure like any other, and the child
        // has no job to own it, so it is killed before the error goes back.
        let out = Stream::new();
        let err = Stream::new();
        let readers = match start_readers(
            child.id(),
            child.stdout.take(),
            child.stderr.take(),
            &out,
            &err,
        ) {
            Ok(readers) => readers,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
        };
        Ok(Box::new(Running {
            child,
            out,
            err,
            readers,
            killed: false,
            failure: None,
            left_behind: None,
            drain_waited: false,
        }))
    }
}

/// A command the real [`Shell`] is running.
struct Running {
    child: Child,
    /// The two streams' captures, filled by the reader threads below.
    out: Stream,
    err: Stream,
    /// The reader threads, one per pipe. They reach EOF once every writer's
    /// end is closed; [`Running::await_drain`] waits bounded for that before
    /// an end is reported.
    readers: [JoinHandle<()>; 2],
    /// Whether [`Job::kill`] has already run. The first kill reaps the leader,
    /// which frees the group id; a second signal aimed at it would land on
    /// whatever group the kernel handed the number to next (finding E6).
    killed: bool,
    /// The one sentence a kill that could not end the group owes, read through
    /// [`Job::kill_failure`] (finding E6) — and the sentence a leader that
    /// outlived [`REAP_DEADLINE`] owes beside it (finding R4).
    failure: Option<String>,
    /// What the group ending took, when [`Job::poll`] saw the command end by
    /// itself and ended it there (before the drain wait): kept so the watcher's
    /// [`Job::end_group`] call gets the same count, once. A kill's roads do
    /// not end a group here — the kill already signalled it.
    left_behind: Option<Result<usize, String>>,
    /// Whether the bounded drain wait has already run. Once is enough: a
    /// reader still blocked on an escaped process's held pipe would otherwise
    /// cost the deadline on every later poll of an ended job.
    drain_waited: bool,
}

/// How long [`Running::poll`] waits for the capture's reader threads to reach
/// EOF once the command's leader has ended.
///
/// The wait is normally the first check: once the leader is reaped and its
/// group signalled, every write end of the pipes is closed or closing, and the
/// readers drain the last bytes in the same breath. The deadline exists for
/// the process that escaped the group (`setsid`): it inherited the pipes, mush
/// cannot signal it, and it can hold a write end open for as long as it lives.
/// Two seconds is [`REAP_DEADLINE`]'s number for the same kind of wait, and it
/// is a ceiling, not a delay: a command whose readers have already reached EOF
/// returns without sleeping, and an ordinary one waits at most a poll or two.
const DRAIN_DEADLINE: Duration = Duration::from_secs(2);

/// How long a kill waits for the command's leader to be reaped once its group
/// has been signalled.
///
/// `SIGKILL` cannot be ignored, so the reap is normally immediate, and the day
/// it is not is the day the leader sits in uninterruptible I/O — an NFS server
/// that stopped answering, a device that is not returning. A `Child::wait`
/// there blocks a kill walk that has more jobs behind it, and on the quit road
/// it blocks the exit itself, with the workspace lock still taken (finding R4).
/// The bound is the same kind the flush's own is: a deadline, a sentence said
/// when it passes, and the process leaving anyway.
const REAP_DEADLINE: Duration = Duration::from_secs(2);

/// How long the reap waits between polls of the child. `std` has no
/// wait-with-deadline, and the reap is normally the first answer of the first
/// poll.
const REAP_POLL: Duration = Duration::from_millis(5);

/// Reap `child`, waiting at most `deadline`, and say why not when the child
/// outlives it or the exit road is hurried.
///
/// `Ok(Some(_))` is the ordinary answer and returns at once: the kill has
/// already been sent when this runs, so a child still running after the
/// deadline is not a slow kill but a stuck one. The error road is `poll`'s, in
/// the same words, so a child that cannot be waited for reads the same wherever
/// the question is asked.
///
/// `forced` is a signal that has already asked mush to quit and come back
/// (finding R3): the second press ends this wait at its next poll, before the
/// deadline, and the reason says so rather than pretending the clock ran out.
fn reap_within(child: &mut Child, deadline: Duration, forced: impl Fn() -> bool) -> Option<String> {
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return None,
            Ok(None) => {}
            Err(error) => return Some(format!("could not wait for command: {error}")),
        }
        if forced() {
            return Some(format!(
                "a second signal hurried the exit — the command was killed but its leader was not \
                 reaped after {:?}",
                started.elapsed()
            ));
        }
        if started.elapsed() >= deadline {
            return Some(format!(
                "the command was killed but its leader did not end within {deadline:?} — it may \
                 still be exiting"
            ));
        }
        thread::sleep(REAP_POLL);
    }
}

/// How a finished child ended.
///
/// `ExitStatus::code()` is `None` exactly when a signal ended the process, and
/// on unix the signal is there to be named instead. The `#[cfg]` is the one the
/// rest of this module is written around (the process group, the in-process
/// `SIGKILL` that ends it): a death by signal is a unix death, and a platform
/// without one has only the code its own status carries.
fn ended(status: ExitStatus) -> End {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return End::Signalled(signal);
        }
    }
    // Neither an exit code nor a signal — the `-1` that used to stand here read
    // as a code a command could have returned. Every child `mush` starts ends
    // one of two ways (an exit, or a death by signal), but this seam takes any
    // status a platform can produce, and a stopped status with no stop signal is
    // one that names neither: the honest answer is a state that says unknown.
    match status.code() {
        Some(code) => End::Exited(code),
        None => End::Unknown,
    }
}

impl Running {
    /// Take what is left of the command's process group, at a moment the
    /// leader is known to be reaped. The caller decides whether it may be
    /// reported: [`Job::poll`] records the answer for the watcher's
    /// [`Job::end_group`] call, and [`Job::end_group`] returns it directly
    /// when it was called without a prior end.
    fn take_group(&self) -> Result<usize, String> {
        let group = self.child.id();
        let members = group_members(group);
        if members.is_empty() {
            return Ok(0);
        }
        match kill_group(group) {
            Ok(()) => Ok(members.len()),
            // The members the read found are gone: between the read and the
            // signal the group died, and claiming to have stopped them would be
            // a kill that did not happen.
            Err(rustix::io::Errno::SRCH) => Ok(0),
            // The failure is the completion line's, not the log's: the owner is
            // told the group may still be running (finding E6's silent `let _`
            // is what this arm exists not to repeat).
            Err(error) => Err(format!(
                "could not signal the process group {group}: {error}"
            )),
        }
    }

    /// Wait, at most [`DRAIN_DEADLINE`], for both reader threads to reach EOF
    /// and carry the last bytes into the capture.
    ///
    /// Once is enough per job (`drain_waited`): a reader still blocked on an
    /// escaped process's held pipe would otherwise cost the deadline on every
    /// later poll of an ended job. Passing the deadline is not an error to
    /// report — the command has ended, and the survivor holding its pipe open
    /// is outside mush's reach by construction; what is in the capture is
    /// returned as it stands.
    fn await_drain(&mut self) {
        if self.drain_waited {
            return;
        }
        self.drain_waited = true;
        let started = Instant::now();
        while !self.readers.iter().all(JoinHandle::is_finished) {
            if started.elapsed() >= DRAIN_DEADLINE {
                return;
            }
            thread::sleep(REAP_POLL);
        }
    }
}

impl Job for Running {
    fn poll(&mut self) -> Result<Option<End>, String> {
        match self.child.try_wait() {
            Ok(Some(status)) => {
                // The leader has ended. End what it left in its group first
                // (unless mush's own kill already signalled the group), because
                // a leftover member holds the output pipes' write ends open:
                // the drain wait below would otherwise sit out the whole
                // deadline on every `cmd &`. The answer is kept for the
                // watcher's `Job::end_group` call, which still reads it here.
                if !self.killed && self.left_behind.is_none() {
                    self.left_behind = Some(self.take_group());
                }
                // `try_wait` seeing the child exit does not mean the readers
                // have the last bytes yet: wait, bounded, for both to reach
                // EOF so `output`/`tail`/`written` after a completed job are
                // complete.
                self.await_drain();
                Ok(Some(ended(status)))
            }
            Ok(None) => Ok(None),
            Err(error) => Err(format!("could not wait for command: {error}")),
        }
    }

    fn written(&self) -> u64 {
        self.out.total().saturating_add(self.err.total())
    }

    fn output(&self, cap: usize) -> (String, String) {
        (self.out.head(cap), self.err.head(cap))
    }

    fn tail(&self, cap: usize) -> (String, String) {
        (self.out.tail(cap), self.err.tail(cap))
    }

    fn process_group(&self) -> Option<u32> {
        // `Shell` gave the child `process_group(0)`, so the leader's pid is the
        // group's id the moment the child exists; a platform without process
        // groups has none to name.
        #[cfg(unix)]
        {
            Some(self.child.id())
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    fn kill(&mut self) {
        // A second kill is a no-op (finding E6): the first reaped the leader,
        // so the id a group signal would aim at is free to be reused, and a
        // `SIGKILL` at a reused id kills work mush never started. The flag is
        // the fake's own idempotence made real.
        if self.killed {
            return;
        }
        self.killed = true;
        let _ = self.child.kill();
        #[cfg(unix)]
        {
            if let Err(error) = kill_group(self.child.id()) {
                // `ESRCH` is "the group is already gone": the leader's own
                // death took its last member with it, and there is nothing left
                // to end. Anything else is the failure the old `kill`
                // subprocess's discarded `let _` swallowed — a signal that did
                // not land must not read as one that did (finding E6).
                if error != rustix::io::Errno::SRCH {
                    self.failure = Some(format!(
                        "could not signal the process group {}: {error}",
                        self.child.id()
                    ));
                }
            }
        }
        // The leader is reaped here, and only for as long as [`REAP_DEADLINE`]
        // allows (finding R4): a `wait` with no bound would let one leader in
        // uninterruptible I/O hold this kill — and, on the quit road, every job
        // behind it and the process itself — for as long as the device wants.
        if let Some(reason) = reap_within(&mut self.child, REAP_DEADLINE, crate::signals::forced) {
            // Kept beside a group-signal failure rather than replacing it: both
            // are things this kill could not finish, and the reader is owed the
            // whole list.
            self.failure = Some(match self.failure.take() {
                Some(first) => format!("{first}; {reason}"),
                None => reason,
            });
        } else {
            // The leader is reaped and the group was signalled, so the pipes'
            // write ends are closed or closing: wait, bounded, for the readers
            // to move the last bytes into the capture before a caller reads
            // output — a stop road does not poll the job again after the kill.
            self.await_drain();
        }
    }

    fn kill_failure(&self) -> Option<String> {
        self.failure.clone()
    }

    fn end_group(&mut self) -> Result<usize, String> {
        // The leader must have ended: while it runs, its group is led by a live
        // process and `kill` is the road that takes it. `try_wait` on a reaped
        // child answers its cached status, so this is the same question `poll`
        // answered, asked again.
        match self.child.try_wait() {
            Ok(Some(_)) => {}
            Ok(None) => return Err("the command is still running — kill it instead".to_string()),
            Err(error) => return Err(format!("could not wait for command: {error}")),
        }
        // `poll` already took the group before its drain wait; hand the answer
        // over once, then a later ask finds the group empty like any other.
        if let Some(taken) = self.left_behind.take() {
            return taken;
        }
        self.take_group()
    }
}

/// `SIGKILL` to a whole process group, in process.
///
/// This used to be `Command::new("kill")` with `-9 -<pgid>`: a fork/exec whose
/// failure was an `ExitStatus` a `let _` could swallow, and which did nothing at
/// all on a machine where `kill` is not on `PATH` (finding E6). The signal is a
/// syscall, and `rustix` wraps it without `unsafe`; nothing about ending a group
/// mush started should depend on a program the environment can hide.
///
/// `ESRCH` — "the group is already gone" — is returned rather than read here:
/// [`Job::kill`] reads it as a kill that had nothing left to take, and
/// [`Job::end_group`] as nothing left to end. The startup reap reads it the
/// same way.
#[cfg(unix)]
pub(crate) fn kill_group(group: u32) -> Result<(), rustix::io::Errno> {
    let pgid = rustix::process::Pid::from_raw(group as i32)
        .expect("a child's pid is never 0, and a process group id is a pid");
    rustix::process::kill_process_group(pgid, rustix::process::Signal::KILL)
}

/// The start time of `pid` from `/proc/<pid>/stat`, in clock ticks since boot:
/// field 22 of the stat line, which is index 19 after the last `)` of the
/// `comm` field (the fields resume at `state`, field 3).
///
/// This is the identity half a reclaimed pid cannot forge: a process group
/// recorded in `.mush/jobs.json` is only signalled if the live leader's start
/// time still matches the number written beside its pid — a pid the kernel
/// reissued to somebody else's process has a different start time, or none at
/// all. `None` when `/proc` cannot be read (non-Linux, a vanished pid).
pub(crate) fn process_start_time(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, rest) = stat.rsplit_once(')')?;
    rest.split_whitespace().nth(19)?.parse().ok()
}

/// The kernel's boot id from `/proc/sys/kernel/random/boot_id`, trimmed, or
/// `None` where `/proc` does not carry it (a platform without `/proc`).
///
/// A journal entry carries it so a reboot invalidates every recorded process
/// identity: start times are ticks since boot, and a pid recycled on a new boot
/// could otherwise land on the same pair of numbers.
pub(crate) fn boot_id() -> Option<String> {
    let id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let id = id.trim();
    (!id.is_empty()).then(|| id.to_string())
}

/// The pids a process group still holds, read from `/proc`.
///
/// A process group id *is* its leader's pid, and `/proc/<pid>/stat`'s fourth
/// field is the group each process is in (`pid (comm) state ppid pgrp …`). The
/// `comm` in the middle may contain spaces and parentheses, so the parse starts
/// after its last `)`. Nothing is signalled to ask the question and nothing is
/// signalled on a guess: a pid is not reissued while a process group still
/// holds it, so a member found here is proof that the id is still the
/// command's own (see [`Job::end_group`]).
///
/// A platform without `/proc` cannot be asked; the honest answer there is the
/// empty one, because this file will not signal an id it cannot prove.
pub(crate) fn group_members(pgid: u32) -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut members = Vec::new();
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let Some((_, rest)) = stat.rsplit_once(')') else {
            continue;
        };
        if rest
            .split_whitespace()
            .nth(2)
            .and_then(|group| group.parse::<u32>().ok())
            == Some(pgid)
        {
            members.push(pid);
        }
    }
    members
}

/// How much of one stream's output the in-memory capture keeps at each end:
/// the first `CAPTURE_WINDOW` bytes that [`Job::output`] reads from, and the
/// last that [`Job::tail`] reads from.
///
/// Sized to cover every cap a caller asks for whole: the largest is
/// `result_cap` in `crate::agent`, which is `Config::cmd_cap()` capped by
/// `mush_core::CMD_CAP` (16 000 bytes); `jobs::JOB_TAIL` is 2 000, and a
/// `status` listing reads less still. At 32 KiB both ends clear all of them,
/// so a stream that fits under the cap never sees a window cut and a longer
/// one still has both ends intact.
///
/// Bounded on purpose: a command may print gigabytes and [`MAX_JOBS`] is 8, so
/// the most a workspace's running commands hold is 8 jobs × 2 streams × 2
/// windows × `CAPTURE_WINDOW` — 1 MiB — however much they write. The byte
/// count stays exact because it is counted as the pipe is drained, not
/// measured from a window.
///
/// [`MAX_JOBS`]: crate::jobs::MAX_JOBS
const CAPTURE_WINDOW: usize = 32 * 1024;

/// One stream's in-memory capture: the exact byte count, the first
/// [`CAPTURE_WINDOW`] bytes, and the last [`CAPTURE_WINDOW`] bytes.
///
/// The count is exact because both the truncation marker and the output limit
/// are decided from it: it must say what the command wrote, not what a window
/// happened to keep. The two windows are bounded because a command can print
/// more than any reader will show — the head is for [`Job::output`] (what a
/// foreground result keeps) and the tail is for [`Job::tail`] (what a job's
/// completion keeps), and the middle is counted and dropped.
#[derive(Default)]
struct Capture {
    total: u64,
    head: Vec<u8>,
    tail: Vec<u8>,
}

impl Capture {
    /// Take one chunk read from the pipe: count every byte and feed the two
    /// windows. Never refuses a chunk and never stops the reader — the caller
    /// loops until EOF however full the windows are.
    fn push(&mut self, chunk: &[u8]) {
        self.total = self.total.saturating_add(chunk.len() as u64);
        let room = CAPTURE_WINDOW.saturating_sub(self.head.len());
        if room > 0 {
            self.head.extend_from_slice(&chunk[..chunk.len().min(room)]);
        }
        if chunk.len() >= CAPTURE_WINDOW {
            self.tail.clear();
            self.tail
                .extend_from_slice(&chunk[chunk.len() - CAPTURE_WINDOW..]);
            return;
        }
        let overflow = (self.tail.len() + chunk.len()).saturating_sub(CAPTURE_WINDOW);
        if overflow > 0 {
            self.tail.drain(..overflow);
        }
        self.tail.extend_from_slice(chunk);
    }

    /// The first `cap` bytes of the stream, marked when the stream is longer
    /// than what is shown.
    ///
    /// The cut is decided from the exact count, not from `head.len()`: a
    /// stream that outgrew the window while fitting under `cap` still shows
    /// the marker, because its window — not the caller's cap — is the cut.
    fn head_text(&self, cap: usize) -> String {
        let text = String::from_utf8_lossy(&self.head).into_owned();
        if self.total <= cap as u64 && self.head.len() as u64 == self.total {
            return text;
        }
        if text.len() > cap {
            return truncate_for_model(text, cap);
        }
        format!("{text}{}", truncated_marker(text.len()))
    }

    /// The last `cap` bytes of the stream, marked at the front when the
    /// stream is longer than what is shown.
    fn tail_text(&self, cap: usize) -> String {
        let text = String::from_utf8_lossy(&self.tail);
        if self.total <= cap as u64 && self.tail.len() as u64 == self.total {
            return text.into_owned();
        }
        if text.len() > cap {
            return tail_for_model(&text, cap);
        }
        format!("{}{text}", tail_truncated_marker(text.len()))
    }
}

/// One stream of a running command's capture, shared between the reader thread
/// that fills it and the [`Job`] methods that read it.
///
/// A handle of its own because [`Job`]'s methods take `&self` while the reader
/// runs on its own thread: the mutex is an implementation detail behind these
/// few reads, taken only to push a chunk or copy a window.
#[derive(Clone, Default)]
struct Stream {
    inner: Arc<Mutex<Capture>>,
}

impl Stream {
    fn new() -> Self {
        Self::default()
    }

    fn push(&self, chunk: &[u8]) {
        let mut capture = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        capture.push(chunk);
    }

    fn total(&self) -> u64 {
        self.inner.lock().map(|capture| capture.total).unwrap_or(0)
    }

    fn head(&self, cap: usize) -> String {
        self.inner
            .lock()
            .map(|capture| capture.head_text(cap))
            .unwrap_or_default()
    }

    fn tail(&self, cap: usize) -> String {
        self.inner
            .lock()
            .map(|capture| capture.tail_text(cap))
            .unwrap_or_default()
    }
}

/// Drain one of the command's pipes into `stream` until EOF.
///
/// The loop reads until the pipe itself ends and never because a window is
/// full: the kernel holds only about 64 KiB in a pipe, so a reader that
/// stopped once it had what it wanted would block the command on its next
/// write until something else closed the pipe. [`Capture::push`] keeps only
/// the head and tail windows and counts the rest, so draining megabytes past
/// them costs a read and an add per chunk and no memory.
///
/// A poisoned lock does not stop the drain either: the command must not block
/// on a full pipe because a reader panicked. Interrupted reads retry (a signal
/// arrived); any other read error ends the loop, as there is no pipe left to
/// read.
fn drain(mut pipe: impl Read, stream: Stream) {
    let mut buf = [0u8; 8 * 1024];
    loop {
        match pipe.read(&mut buf) {
            Ok(0) => return,
            Ok(read) => stream.push(&buf[..read]),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}

/// Start the two reader threads that drain `child`'s stdout and stderr into
/// `out` and `err`.
///
/// One thread per stream so neither pipe can wait behind the other: a child
/// writing a megabyte to stderr while its stdout reader is busy must still
/// find both buffers emptying. The names carry the child's pid so a thread
/// list can tell which command a reader belongs to.
fn start_readers(
    pid: u32,
    stdout: Option<impl Read + Send + 'static>,
    stderr: Option<impl Read + Send + 'static>,
    out: &Stream,
    err: &Stream,
) -> Result<[JoinHandle<()>; 2], String> {
    let stdout = stdout.ok_or_else(|| "the command's stdout pipe was not captured".to_string())?;
    let stderr = stderr.ok_or_else(|| "the command's stderr pipe was not captured".to_string())?;
    let out_reader = thread::Builder::new()
        .name(format!("mush-cmd-{pid}-out"))
        .spawn({
            let out = out.clone();
            move || drain(stdout, out)
        })
        .map_err(|error| format!("could not start the stdout reader: {error}"))?;
    let err_reader = thread::Builder::new()
        .name(format!("mush-cmd-{pid}-err"))
        .spawn({
            let err = err.clone();
            move || drain(stderr, err)
        })
        .map_err(|error| format!("could not start the stderr reader: {error}"))?;
    Ok([out_reader, err_reader])
}

#[cfg(test)]
pub(crate) mod fake {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use mush_core::workspace::{tail_for_model, truncate_for_model};

    use super::{End, Job, Machine, ShellCommand};

    /// What a scripted command does while it "runs".
    ///
    /// How long it runs for is deliberately *not* here: elapsed time is the
    /// clock's business (see `crate::clock::fake`), and a script only says how
    /// many polls pass before it ends. `grows` is how many bytes each poll adds
    /// to the written total — that is how the output cap is reached without a
    /// `yes` and without filling a disk.
    #[derive(Default)]
    pub struct Script {
        pub stdout: String,
        pub stderr: String,
        pub grows: u64,
        /// Polls that pass before it exits; `None` never exits — a command that
        /// has to be timed out or killed.
        pub exits_after: Option<usize>,
        pub code: i32,
        /// The signal that killed it instead of an exit code. The two are one
        /// or the other, as they are in a real status (finding B6).
        pub signal: Option<i32>,
        /// Processes the command leaves in its group when its leader ends —
        /// the `cmd &` shape, scripted, so the completion line and the kill
        /// are asserted without a real `sleep`.
        pub left_behind: usize,
        /// The sentence a kill answers with instead of ending the group: the
        /// shape finding E6's report is asserted on. `None` is the ordinary
        /// kill, and either way a second kill is a no-op.
        pub kill_error: Option<String>,
    }

    impl Script {
        /// A command that ends on its own, with this exit code.
        pub fn exits(code: i32) -> Self {
            Self {
                code,
                exits_after: Some(0),
                ..Self::default()
            }
        }

        /// A command a signal kills with nobody in mush asking — a `SIGSEGV` of
        /// its own, an OOM killer's `SIGKILL`. It is the death an exit code
        /// cannot spell, so the script states the signal rather than a code.
        pub fn signalled(signal: i32) -> Self {
            Self {
                signal: Some(signal),
                exits_after: Some(0),
                ..Self::default()
            }
        }

        /// A command that never ends: the shape a timeout and a cancellation
        /// are about.
        pub fn hangs() -> Self {
            Self::default()
        }

        /// What it prints.
        pub fn says(mut self, stdout: &str) -> Self {
            self.stdout = stdout.to_string();
            self
        }

        /// What it complains about on stderr.
        pub fn complains(mut self, stderr: &str) -> Self {
            self.stderr = stderr.to_string();
            self
        }

        /// A writer that never stops: `grows` bytes a poll, forever.
        pub fn writes_without_end(mut self, grows: u64) -> Self {
            self.grows = grows;
            self.exits_after = None;
            self
        }

        /// A command that ends with `processes` still in its group: the
        /// `sleep 60 & echo done` shape (finding E3).
        pub fn leaves(mut self, processes: usize) -> Self {
            self.left_behind = processes;
            self
        }

        /// A kill that cannot end the group, saying this (finding E6).
        pub fn kill_fails(mut self, why: &str) -> Self {
            self.kill_error = Some(why.to_string());
            self
        }
    }

    /// A machine that runs whatever the test wrote down, in order.
    ///
    /// It records every command it was asked to run and every job it was asked
    /// to kill, so "the runaway writer was stopped" is an assertion about what
    /// happened rather than about how long something took.
    #[derive(Default)]
    pub struct Scripted {
        scripts: Mutex<VecDeque<Script>>,
        spawned: Mutex<Vec<String>>,
        kills: Arc<AtomicUsize>,
    }

    impl Scripted {
        pub fn new() -> Self {
            Self::default()
        }

        /// The next command run behaves like this.
        pub fn runs(self, script: Script) -> Self {
            self.scripts.lock().unwrap().push_back(script);
            self
        }

        /// The commands that were started, in order.
        pub fn spawned(&self) -> Vec<String> {
            self.spawned.lock().unwrap().clone()
        }

        /// How many jobs were killed.
        pub fn kills(&self) -> usize {
            self.kills.load(Ordering::SeqCst)
        }
    }

    impl Machine for Scripted {
        fn spawn(&self, cmd: &ShellCommand) -> Result<Box<dyn Job>, String> {
            self.spawned.lock().unwrap().push(cmd.command.to_string());
            let script = self.scripts.lock().unwrap().pop_front().ok_or_else(|| {
                format!(
                    "no scripted job for {:?}: the test did not say what it does",
                    cmd.command
                )
            })?;
            Ok(Box::new(ScriptedJob {
                script,
                polls: 0,
                written: 0,
                killed: false,
                failure: None,
                kills: self.kills.clone(),
            }))
        }
    }

    struct ScriptedJob {
        script: Script,
        polls: usize,
        written: u64,
        killed: bool,
        /// What a kill that could not end the group said; read once by the
        /// watcher building the completion (finding E6).
        failure: Option<String>,
        kills: Arc<AtomicUsize>,
    }

    impl Job for ScriptedJob {
        fn poll(&mut self) -> Result<Option<End>, String> {
            self.written += self.script.grows;
            let polls = self.polls;
            self.polls += 1;
            // A killed command is a *dead* command, and the real shell says so:
            // the child is reaped with no exit code at all, which is a death by
            // signal — `Running::kill` sends `SIGKILL` to the child and to its
            // group in process. A fake that kept a killed command
            // "running" forever could not tell a watcher that noticed the kill
            // from one that slept through it — which is finding S4's whole
            // question — so the death is scripted here too, signal and all.
            if self.killed {
                return Ok(Some(End::Signalled(9)));
            }
            // `exits_after` counts the polls that pass *before* it ends; a kill
            // lands before the poll that would have ended it.
            match self.script.exits_after {
                Some(after) if polls >= after => Ok(Some(match self.script.signal {
                    Some(signal) => End::Signalled(signal),
                    None => End::Exited(self.script.code),
                })),
                _ => Ok(None),
            }
        }

        fn written(&self) -> u64 {
            self.written
        }

        fn output(&self, cap: usize) -> (String, String) {
            (
                truncate_for_model(self.script.stdout.clone(), cap),
                truncate_for_model(self.script.stderr.clone(), cap),
            )
        }

        fn tail(&self, cap: usize) -> (String, String) {
            (
                tail_for_model(&self.script.stdout, cap),
                tail_for_model(&self.script.stderr, cap),
            )
        }

        fn kill(&mut self) {
            if !self.killed {
                self.killed = true;
                self.kills.fetch_add(1, Ordering::SeqCst);
                self.failure = self.script.kill_error.clone();
            }
        }

        fn kill_failure(&self) -> Option<String> {
            self.failure.clone()
        }

        fn end_group(&mut self) -> Result<usize, String> {
            // Answered once, like the real one: after the kill the group is
            // empty, and a second ask finds nothing.
            let left = self.script.left_behind;
            self.script.left_behind = 0;
            Ok(left)
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use rustix::process::{kill_process, kill_process_group, Pid, Signal};

    use super::{ended, reap_within, End, CHILD_NICE};

    /// The one reading of a real status: an exit code, or the signal that killed
    /// the process. `ExitStatusExt::from_raw` is the inverse of the `into_raw` a
    /// wait(2) status carries, so both shapes are built here from the numbers a
    /// shell would report — no `sh`, no `kill` — and the seam every surface
    /// reads through is pinned rather than left to a subprocess (finding B6).
    #[cfg(unix)]
    #[test]
    fn a_finished_child_reads_as_its_exit_code_or_its_signal() {
        use std::os::unix::process::ExitStatusExt;
        use std::process::ExitStatus;

        // A wait status is the code in the high byte, or the signal in the low
        // seven bits.
        assert_eq!(ended(ExitStatus::from_raw(3 << 8)), End::Exited(3));
        assert_eq!(ended(ExitStatus::from_raw(0)), End::Exited(0));
        assert_eq!(ended(ExitStatus::from_raw(9)), End::Signalled(9));
        assert_eq!(ended(ExitStatus::from_raw(11)), End::Signalled(11));
    }

    #[cfg(unix)]
    #[test]
    fn a_status_that_names_no_end_is_not_read_as_a_code() {
        use std::os::unix::process::ExitStatusExt;
        use std::process::ExitStatus;

        // A stopped wait status with no stop signal (`WIFSTOPPED` with
        // `WSTOPSIG` zero) is the one status that is neither: `code()` and
        // `signal()` both answer `None` for it. The old last resort spelled it
        // `Exited(-1)` — a code no command returns and one a reader could act on
        // — and its own state is the whole point (finding H26).
        let nameless = ExitStatus::from_raw(0x7f);
        assert_eq!(nameless.code(), None);
        assert_eq!(nameless.signal(), None);
        assert_eq!(ended(nameless), End::Unknown);
        assert!(
            !matches!(ended(nameless), End::Exited(_)),
            "an unknown end is not an exit code spelled -1"
        );
    }

    /// The human's gate: a `find /` — however a `cd` or a wrapper spells it —
    /// is refused at the one door every command goes through, before any
    /// output capture exists and before a shell is started. The command is the shape in
    /// question with `-maxdepth 0`, so the test itself never walks anything:
    /// before this guard it ran through here and printed `/` with exit 0.
    #[cfg(unix)]
    #[test]
    fn the_shell_refuses_a_walk_of_the_whole_filesystem() {
        use super::{Machine, Shell, ShellCommand};

        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        let command = format!("cd / && find / -maxdepth 0 > {}", out.display());
        let refusal = match Shell.spawn(&ShellCommand {
            command: &command,
            root: dir.path(),
        }) {
            Err(refusal) => refusal,
            Ok(_) => panic!("a whole-disk walk must be refused"),
        };
        assert!(
            refusal.contains("whole filesystem") && refusal.contains("`find . -name"),
            "the refusal names what was refused and the road that works: {refusal}"
        );
        assert!(!out.exists(), "no shell ran, so nothing was printed");

        // The control: the same shape rooted in the workspace still runs.
        let end = run_to_end(
            &format!("find . -maxdepth 0 > {}", out.display()),
            dir.path(),
        );
        assert_eq!(end, End::Exited(0));
        assert_eq!(std::fs::read_to_string(&out).unwrap(), ".\n");
    }

    /// Run one command through the real [`Shell`] and wait for it to end.
    ///
    /// The wait is bounded and the job killed on the way out: a command that
    /// never ends here is a defect in the test, not a hung suite.
    ///
    /// Wall-clock bounds in this module are runaway guards, never claims about
    /// this machine — see the rule on `settle_sweep` in `app/mod.rs`'s tests:
    /// scale where the subject is complexity, else size the ceiling as a
    /// multiple of a measured worst case and say where the measurement came
    /// from.
    ///
    /// Ten seconds carries that reason: the slowest consumer here is the
    /// `ps -o ni= -p $$` of the niceness test, measured at 82 ms standing
    /// still (box load 25) and 50 ms with twelve extra busy loops on the box;
    /// then `printenv PATH` at 63 ms and 20 ms. Two orders of magnitude of
    /// headroom over the worst reading, and a hung command still fails in the
    /// suite's own time.
    #[cfg(unix)]
    fn run_to_end(command: &str, root: &std::path::Path) -> End {
        use super::{Machine, Shell, ShellCommand};

        let mut job = Shell
            .spawn(&ShellCommand { command, root })
            .expect("the real shell starts");
        await_end(&mut *job, command)
    }

    /// Wait for a job that is already running to end, bounded like
    /// [`run_to_end`]'s wait so a defect fails the test instead of hanging
    /// the suite.
    #[cfg(unix)]
    fn await_end(job: &mut dyn super::Job, command: &str) -> End {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            match job.poll().expect("a status is readable") {
                Some(end) => return end,
                None if std::time::Instant::now() >= deadline => {
                    job.kill();
                    panic!("`{command}` did not end within 10s");
                }
                None => std::thread::sleep(std::time::Duration::from_millis(5)),
            }
        }
    }

    /// The key is mush's, not the model's (finding C1). A command run through
    /// the real [`Shell`] cannot read `MUSH_API_KEY`, even while the process
    /// that spawned it holds one: the command writes what `printenv` printed to
    /// a file in the job's root, and the file is empty. The exit status is
    /// `printenv`'s for a name that is not set — the two halves of "unset",
    /// where an empty variable would still be a variable.
    #[cfg(unix)]
    #[test]
    fn a_command_never_sees_mushs_key() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("key");
        // The variable is the process's: hold it for as long as the probe key
        // is set (see [`crate::MUSH_API_KEY_LOCK`]).
        let _key_lock = crate::MUSH_API_KEY_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _key = crate::KeyInProcess::set("sk-probe-inheritance-0123456789");
        let end = run_to_end(
            &format!("printenv MUSH_API_KEY > {}", out.display()),
            dir.path(),
        );
        let seen = std::fs::read_to_string(&out).unwrap();
        assert_eq!(
            seen, "",
            "a command read mush's credential out of its environment: {seen:?}"
        );
        assert_eq!(end, End::Exited(1), "printenv exits 1 for an unset name");
    }

    /// The scrub is a removal, not `env_clear`: the command keeps the
    /// environment the human's own tooling was written against. `PATH` is the
    /// one every command needs, and it reaches the child byte for byte.
    #[cfg(unix)]
    #[test]
    fn a_command_keeps_the_environment_it_needs() {
        // The `PATH` swap finding E6's shim tests do is process-wide: hold the
        // same lock, so the child's `PATH` and the parent's are read in one
        // state.
        let _path = PATH_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("path");
        let end = run_to_end(&format!("printenv PATH > {}", out.display()), dir.path());
        let seen = std::fs::read_to_string(&out).unwrap();
        assert_eq!(
            seen.trim_end_matches('\n'),
            std::env::var("PATH").unwrap(),
            "the command's PATH is the human's"
        );
        assert_eq!(end, End::Exited(0), "printenv found PATH");
    }

    /// A command mush starts is a guest on the human's machine: it runs at a
    /// lower scheduling priority than mush's own process, read from *inside*
    /// the command itself.
    ///
    /// `ps -o ni= -p $$` answers about the pid the command's own shell has
    /// (`$$`), so the number is the one the spawned command runs at — not a
    /// value the parent went looking for from the outside. The parent's own
    /// niceness is read the same way through rustix, and it must not move: the
    /// courtesy belongs to the child, and mush never reniced itself.
    ///
    /// The test process may already have been started at a nonzero niceness by
    /// whoever launched it — a mush nices its own children, and the process
    /// that runs this test may itself be one, or may have been started under
    /// `nice` by hand — so the assertion is the law the mechanism implements in
    /// every environment: the child is at [`CHILD_NICE`], or, when mush was
    /// already less urgent and the kernel refused the raise (the failure
    /// [`Shell`] ignores), at the inherited, even lower value. It is never more
    /// urgent than either.
    ///
    /// When the launcher has already put the test process at exactly
    /// [`CHILD_NICE`], the two are the same number and the read cannot tell
    /// mush's doing from inheritance; the law still holds, and the test says so
    /// instead of comparing a value that could not differ.
    #[cfg(unix)]
    #[test]
    fn a_command_mush_spawns_runs_at_the_niceness_mush_gives_it() {
        use rustix::process::getpriority_process;

        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("nice");
        let own = getpriority_process(None).expect("the test process reads its own niceness");
        let end = run_to_end(&format!("ps -o ni= -p $$ > {}", out.display()), dir.path());
        assert_eq!(
            end,
            End::Exited(0),
            "ps answered about the command's own pid"
        );
        let child: i32 = std::fs::read_to_string(&out)
            .unwrap()
            .trim()
            .parse()
            .expect("ps -o ni= prints one number");
        if own == CHILD_NICE {
            assert_eq!(
                child, CHILD_NICE,
                "the launcher already sits at {CHILD_NICE}, so the child's value is that one \
                 whichever road put it there — never a more urgent one"
            );
        } else {
            assert!(
                child == CHILD_NICE || (own > CHILD_NICE && child == own),
                "a command mush spawned runs at CHILD_NICE ({CHILD_NICE}); the only other honest \
                 value is the no-more-urgent one it inherited from a mush that was already less \
                 urgent than that ({own}) — it read {child}"
            );
        }
        assert_eq!(
            getpriority_process(None).expect("the test process reads its own niceness"),
            own,
            "mush's own process keeps the priority it was started with"
        );
    }

    /// The kill's reap is bounded (finding R4): a leader still running when the
    /// deadline passes is not waited for past it, and the reason says so. A
    /// live child is the shape of the day the deadline is for — a killed child
    /// reaps instantly, and uninterruptible I/O cannot be made in a test.
    #[cfg(unix)]
    #[test]
    fn a_reap_past_its_deadline_is_a_reason_not_a_wait() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("sleep starts");
        let deadline = std::time::Duration::from_millis(50);
        let started = std::time::Instant::now();
        let reason = reap_within(&mut child, deadline, || false)
            .expect("a live child outlives the deadline");
        assert!(
            started.elapsed() >= deadline,
            "the deadline is the clock: {:?}",
            started.elapsed()
        );
        // The guard, not the deadline: the 50 ms budget is the subject and
        // the assertion above holds the give-up to it. Measured on this box
        // standing still (load 25) and with twelve extra busy loops on top:
        // 50.1 ms and 50.2 ms — one `REAP_POLL` past the budget. One second
        // is twenty times that worst reading, and a reap that waited the
        // child out — `sleep 30` below — takes thirty seconds, far past it.
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "it is a deadline, not a wait: {:?}",
            started.elapsed()
        );
        assert!(reason.contains("did not end"), "{reason}");
        let _ = child.kill();
        let _ = child.wait();
    }

    /// And the ordinary answer: a child that has ended is reaped with nothing
    /// to say, at the first poll.
    #[cfg(unix)]
    #[test]
    fn a_finished_child_is_reaped_without_a_wait() {
        let mut child = std::process::Command::new("true")
            .spawn()
            .expect("true starts");
        let started = std::time::Instant::now();
        assert_eq!(
            reap_within(&mut child, std::time::Duration::from_secs(5), || false),
            None
        );
        // The 5 s deadline passed above is what a regression would wait out;
        // the reap of a child that had already ended measured 5.06 ms
        // standing still and under peak load — one `REAP_POLL` for a child
        // still exiting. One second is two hundred times that reading, and a
        // fifth of the deadline it discriminates.
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "the reap of a finished child is not a wait: {:?}",
            started.elapsed()
        );
    }

    /// A second signal ends the reap at its next poll (finding R3): a child
    /// that has not ended by then is left with the reason said, not waited for
    /// to a deadline the human has already refused to wait out.
    #[cfg(unix)]
    #[test]
    fn a_hurried_reap_does_not_wait() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("sleep starts");
        let started = std::time::Instant::now();
        let reason = reap_within(&mut child, std::time::Duration::from_secs(30), || true)
            .expect("a hurried reap is not an answer");
        // Measured: 31 µs standing still and 24 µs under peak load — the
        // hurry is read at the first poll. One second is four orders of
        // magnitude over that, and a thirtieth of the 30 s deadline it
        // discriminates.
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "the hurry is not the deadline: {:?}",
            started.elapsed()
        );
        assert!(reason.contains("second signal"), "{reason}");
        let _ = child.kill();
        let _ = child.wait();
    }

    /// A command that prints past the retained windows keeps both ends, marks
    /// both cuts, and reports the exact number of bytes it wrote — the count
    /// comes from every byte read, not from what a window kept.
    #[cfg(unix)]
    #[test]
    fn a_command_longer_than_the_windows_keeps_both_ends_and_an_exact_count() {
        use super::{Machine, Shell, ShellCommand, CAPTURE_WINDOW};
        use mush_core::CMD_CAP;

        let dir = tempfile::tempdir().unwrap();
        let command = "seq 1 200000";
        let mut job = Shell
            .spawn(&ShellCommand {
                command,
                root: dir.path(),
            })
            .expect("the real shell starts");
        assert_eq!(await_end(&mut *job, command), End::Exited(0));

        // `seq 1 200000` writes one line per number: its digits plus a newline.
        let expected: u64 = (1..=200_000u64)
            .map(|n| n.to_string().len() as u64 + 1)
            .sum();
        assert_eq!(
            job.written(),
            expected,
            "the count is every byte written, not what the windows kept"
        );

        let (head, err) = job.output(CMD_CAP);
        assert_eq!(err, "");
        assert!(head.starts_with("1\n2\n3\n"), "{head:.40}");
        assert!(
            head.contains(&format!("output truncated at {CMD_CAP} bytes")),
            "a cut head says so: {head}"
        );
        assert!(
            !head.contains("\n200000\n"),
            "the head stops far short of the end"
        );

        let (tail, err) = job.tail(2_000);
        assert_eq!(err, "");
        assert!(
            tail.starts_with("[mush: output truncated at 2000 bytes (the end is shown)"),
            "a cut tail marks its front: {tail}"
        );
        assert!(tail.ends_with("200000\n"), "{tail:.80}");
        assert!(tail.contains("199999\n"), "the tail keeps the last bytes");

        // Even a cap larger than the window cannot turn a cut stream whole:
        // the retained window is the cut, and the marker still says so.
        let (wide_head, _) = job.output(CAPTURE_WINDOW * 2);
        assert!(
            wide_head.contains(&format!("output truncated at {CAPTURE_WINDOW} bytes")),
            "a window cut is still marked: {wide_head}"
        );
        assert!(!wide_head.contains("200000\n"));
        let (wide_tail, _) = job.tail(CAPTURE_WINDOW * 2);
        assert!(
            wide_tail.starts_with(&format!(
                "[mush: output truncated at {CAPTURE_WINDOW} bytes (the end is shown)"
            )),
            "and at the front of a wide tail: {wide_tail}"
        );
        assert!(wide_tail.ends_with("200000\n"));
    }

    /// The last bytes a command wrote are in the capture by the time `poll`
    /// reports its end: a command that prints and exits at once is not read
    /// empty or half while the reader thread still has the write end's last
    /// bytes in flight.
    #[cfg(unix)]
    #[test]
    fn a_command_that_prints_and_exits_at_once_keeps_its_last_words() {
        use super::{Machine, Shell, ShellCommand};

        let dir = tempfile::tempdir().unwrap();
        let command = "printf 'first line\\nlast-line-marker\\n'";
        let mut job = Shell
            .spawn(&ShellCommand {
                command,
                root: dir.path(),
            })
            .expect("the real shell starts");
        assert_eq!(await_end(&mut *job, command), End::Exited(0));

        let expected = "first line\nlast-line-marker\n";
        let (head, err) = job.output(16_000);
        assert_eq!(head, expected, "the whole output is there at the end");
        assert_eq!(err, "");
        let (tail, err) = job.tail(2_000);
        assert_eq!(tail, expected);
        assert_eq!(err, "");
        assert_eq!(job.written(), expected.len() as u64);
    }

    /// A child that writes megabytes — far past the ~64 KiB a pipe buffers —
    /// completes: the reader keeps draining past its retained windows instead
    /// of leaving the writer blocked on a full pipe. A reader that stopped
    /// would make `yes` block forever, and [`await_end`]'s ten-second bound
    /// would fail the test rather than hang the suite.
    #[cfg(unix)]
    #[test]
    fn a_chatty_command_is_drained_past_the_pipe_buffer() {
        use super::{Machine, Shell, ShellCommand};

        let dir = tempfile::tempdir().unwrap();
        let command = "yes 0123456789 | head -c 4000000";
        let mut job = Shell
            .spawn(&ShellCommand {
                command,
                root: dir.path(),
            })
            .expect("the real shell starts");
        assert_eq!(await_end(&mut *job, command), End::Exited(0));
        assert_eq!(
            job.written(),
            4_000_000,
            "every byte was drained and counted"
        );
        let (tail, _) = job.tail(2_000);
        assert!(
            tail.contains("0123456789"),
            "the tail is the end of the stream"
        );
    }

    /// The two streams keep to themselves: stdout is stdout, stderr is stderr,
    /// and `written` counts both together.
    #[cfg(unix)]
    #[test]
    fn stdout_and_stderr_are_captured_separately() {
        use super::{Machine, Shell, ShellCommand};

        let dir = tempfile::tempdir().unwrap();
        let command = "printf 'to stdout\\n'; printf 'to stderr\\n' >&2";
        let mut job = Shell
            .spawn(&ShellCommand {
                command,
                root: dir.path(),
            })
            .expect("the real shell starts");
        assert_eq!(await_end(&mut *job, command), End::Exited(0));

        let (out, err) = job.output(16_000);
        assert_eq!(out, "to stdout\n");
        assert_eq!(err, "to stderr\n");
        let (out_tail, err_tail) = job.tail(2_000);
        assert_eq!(out_tail, "to stdout\n");
        assert_eq!(err_tail, "to stderr\n");
        assert_eq!(
            job.written(),
            ("to stdout\n".len() + "to stderr\n".len()) as u64
        );
    }

    /// A command's output leaves nothing in the temp directory: while the job
    /// is alive — the window in which the old pair of scratch files still
    /// existed on disk — no `mush-cmd-<this pid>-*` name is there.
    #[cfg(unix)]
    #[test]
    fn a_command_writes_no_scratch_files() {
        use super::{Machine, Shell, ShellCommand};

        let dir = tempfile::tempdir().unwrap();
        let command = "printf 'captured in memory\\n'";
        let mut job = Shell
            .spawn(&ShellCommand {
                command,
                root: dir.path(),
            })
            .expect("the real shell starts");
        assert_eq!(await_end(&mut *job, command), End::Exited(0));
        // Checked while `job` is alive: dropping it is what would have removed
        // the old files, so a check after the drop could not tell the two
        // mechanisms apart.
        let prefix = format!("mush-cmd-{}-", std::process::id());
        let leftovers: Vec<String> = std::fs::read_dir(std::env::temp_dir())
            .expect("the temp directory is readable")
            .flatten()
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| name.starts_with(&prefix))
            .collect();
        assert!(
            leftovers.is_empty(),
            "the command left scratch files behind: {leftovers:?}"
        );
        let (stdout, _) = job.output(16_000);
        assert_eq!(stdout, "captured in memory\n");
    }

    /// The `PATH` is process-wide and the tests run in parallel: the ones that
    /// prepend a shim hold this, and so does the one that asserts a child's
    /// `PATH` is the human's — a swap must not be read halfway.
    #[cfg(unix)]
    static PATH_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// A `PATH` with `dir` first and the human's own after it: a program in
    /// `dir` shadows one name (`kill`) without taking `sh`, `sleep` or
    /// `printenv` out of every other test's environment. The guard puts the
    /// human's `PATH` back, panic or not.
    #[cfg(unix)]
    struct PrependedPath(Option<std::ffi::OsString>);

    #[cfg(unix)]
    impl PrependedPath {
        fn new(dir: &std::path::Path) -> Self {
            let previous = std::env::var_os("PATH");
            let mut paths = vec![dir.to_path_buf()];
            paths.extend(
                previous
                    .as_deref()
                    .map(std::env::split_paths)
                    .into_iter()
                    .flatten(),
            );
            std::env::set_var("PATH", std::env::join_paths(paths).unwrap());
            Self(previous)
        }
    }

    #[cfg(unix)]
    impl Drop for PrependedPath {
        fn drop(&mut self) {
            match &self.0 {
                Some(previous) => std::env::set_var("PATH", previous),
                None => std::env::remove_var("PATH"),
            }
        }
    }

    /// A `kill` program in `dir`, ahead of the real one on `PATH`, that logs
    /// every invocation and then does what `body` says. The logging is how a
    /// test sees the fork/exec road (finding E6): once the group signal is in
    /// process, the program is never run and the log stays empty.
    #[cfg(unix)]
    fn kill_shim(dir: &std::path::Path, body: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let log = dir.join("kill.log");
        let shim = dir.join("kill");
        std::fs::write(
            &shim,
            format!("#!/bin/sh\necho \"kill $*\" >> {}\n{body}\n", log.display()),
        )
        .unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
        log
    }

    /// The real `kill` program's path, found before the shim shadows the name:
    /// the body a shim delegates to when the test wants the group to die by the
    /// program's own hand — the road the fix removes.
    #[cfg(unix)]
    fn real_kill() -> std::path::PathBuf {
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|dir| dir.join("kill"))
            .find(|path| path.is_file())
            .expect("this box has a kill program")
    }

    /// How long a guarded group is given to show it is up: time for the shell
    /// to start, run `echo $$ > pgid`, and have the file readable and
    /// parseable. The same bound the fixture had before the guard existed — the
    /// difference is what passing it now does.
    ///
    /// Sized from the measurement, because passing it now ends in a named
    /// panic: the file arrived 5.5-24.8 ms after the spawn, measured standing
    /// still (load 25) and with twelve extra busy loops on the box, so five
    /// seconds is two hundred times that worst reading.
    #[cfg(unix)]
    const GROUP_START: std::time::Duration = std::time::Duration::from_secs(5);

    /// The command the waiting fixture runs. It writes its group id to `pgid`
    /// — `$$` is the shell's pid, and `process_group(0)` made that pid the
    /// group's id — and then blocks on a member it does not wait on, so a group
    /// signal has something to end (the shape finding E6 is about).
    #[cfg(unix)]
    const WAITING: &str = "echo $$ > pgid; while :; do :; done & wait";

    /// A process group a test spawned, owned from the moment it exists: the
    /// guard holds the job the spawn returned and its `Drop` ends the group
    /// through it, so every exit — a panic in the fixture's check, a failing
    /// assertion in the caller, a deadline — ends the group.
    ///
    /// The guard comes *before* the read on purpose. `echo $$ > pgid` truncates
    /// the file before it writes, so a read can catch the empty window, and
    /// under load the shell may not have started at all. The fixture this
    /// replaces read the file first, with `unwrap`s, and left the guard to its
    /// caller: a parse of the empty window or a run past the deadline panicked
    /// before any guard existed, and the group spun until somebody noticed it
    /// in `htop`. The group id here is the job's own ([`super::Job::process_group`]:
    /// the leader's pid, `process_group(0)`), never the file's — the file is
    /// only the check that the shell is up.
    #[cfg(unix)]
    struct GroupGuard {
        job: Box<dyn super::Job>,
        /// Taken from the job while it is certainly alive, so no file has to
        /// arrive before the group can be ended or named.
        pgid: u32,
    }

    #[cfg(unix)]
    impl GroupGuard {
        /// Own the group the job leads, before anything else is asked of it.
        fn own(job: Box<dyn super::Job>) -> Self {
            let pgid = job
                .process_group()
                .expect("the real shell gives every command a process group of its own");
            Self { job, pgid }
        }

        /// The group id the job named — the fact, where the file is only a
        /// claim.
        fn pgid(&self) -> u32 {
            self.pgid
        }

        /// The job, for a test that drives the kill road itself.
        fn job(&mut self) -> &mut dyn super::Job {
            &mut *self.job
        }
    }

    #[cfg(unix)]
    impl Drop for GroupGuard {
        fn drop(&mut self) {
            // A job that ended by itself is not killed at an id its leader's
            // reap may have freed (finding E6); what it left is taken only
            // where a member proves the id is still its own, which is what
            // `end_group` does. A job still running is killed — the road that
            // reaches the group it leads.
            match self.job.poll() {
                Ok(None) => self.job.kill(),
                _ => {
                    let _ = self.job.end_group();
                }
            }
        }
    }

    /// One command running in its own process group, guarded from the moment
    /// the group exists, with the group id known from the job rather than from
    /// the file the command writes.
    #[cfg(unix)]
    fn waiting_group(root: &std::path::Path) -> GroupGuard {
        waiting_group_owned(root, WAITING, GROUP_START, |_| {})
    }

    /// [`waiting_group`] with its road's pieces named, for the test that drives
    /// the check to failure: `tell` is handed the group id the moment the guard
    /// owns it, before the first read, so a caller that expects the failure can
    /// still name the group the unwind is about to end.
    #[cfg(unix)]
    fn waiting_group_owned(
        root: &std::path::Path,
        command: &str,
        deadline: std::time::Duration,
        tell: impl FnOnce(u32),
    ) -> GroupGuard {
        use super::{Machine, Shell, ShellCommand};

        let job = Shell
            .spawn(&ShellCommand { command, root })
            .expect("the real shell starts");
        let group = GroupGuard::own(job);
        tell(group.pgid());
        await_pgid_file(root, &group, deadline);
        group
    }

    /// Wait, within `deadline`, until `root/pgid` holds the group id the guard
    /// names: the check that the shell is up and in the group it was given.
    ///
    /// The read retries instead of trusting one look: `echo $$ > pgid`
    /// truncates the file before it writes, so the first read can be the empty
    /// window, and a parse that fails there is a look taken too early, not a
    /// failure. Only the deadline is one, and the panic then names what did not
    /// arrive — the file, or a group id in it. The caller's guard is already
    /// alive, so saying so ends the group on the way out.
    #[cfg(unix)]
    fn await_pgid_file(root: &std::path::Path, group: &GroupGuard, deadline: std::time::Duration) {
        let path = root.join("pgid");
        let started = std::time::Instant::now();
        loop {
            let last = match std::fs::read_to_string(&path) {
                Ok(text) => match text.trim().parse::<u32>() {
                    // A match is the shell saying it is up: `$$` is the
                    // leader's pid, and the guard's id came from the job.
                    Ok(seen) if seen == group.pgid() => return,
                    Ok(seen) => format!(
                        "{} holds {seen}, not the job's group {}",
                        path.display(),
                        group.pgid()
                    ),
                    Err(_) => format!("{} held {text:?}, which is not a group id", path.display()),
                },
                Err(error) => format!("{} could not be read: {error}", path.display()),
            };
            if started.elapsed() >= deadline {
                panic!("the shell's group id did not arrive within {deadline:?}: {last}");
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// The fixture's own failure must not leave its group running. The command
    /// here never writes `pgid`, so the check times out and panics — the road
    /// the machine leaked on: the read panicked before any guard existed, and
    /// the spinner outlived the test. The id is the job's, told to this test the
    /// moment the guard owns the group and before the first read, so the group
    /// can be named after the unwind; the assertion is that no member of it
    /// survives, and the failure sentence is the one the fixture owes.
    #[cfg(unix)]
    #[test]
    fn a_group_whose_file_never_arrives_is_ended_by_its_guard() {
        let root = tempfile::tempdir().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _group = waiting_group_owned(
                root.path(),
                "while :; do :; done & wait",
                // The 200 ms is the subject, not a ceiling: this test drives
                // `await_pgid_file`'s deadline to expiry to prove the panic
                // and the guard's cleanup, so it has to be short — and a busy
                // box only makes the file later, which here is the point.
                std::time::Duration::from_millis(200),
                |pgid| {
                    tx.send(pgid).expect("this test is the only reader");
                },
            );
        }));

        let why = failed
            .expect_err("the check must fail when the file never arrives")
            .downcast_ref::<String>()
            .cloned()
            .unwrap_or_default();
        assert!(
            why.contains("did not arrive") && why.contains("pgid"),
            "the failure names what did not arrive: {why}"
        );
        let pgid = rx
            .recv()
            .expect("the group id came from the job, before the first read");
        let remaining = crate::jobs::wait_group_gone(pgid as i32);
        if !remaining.is_empty() {
            // The sentence below must not leak the group it is about.
            let _ = super::kill_group(pgid);
            panic!("the fixture's failure left its group running: {remaining:?}");
        }
    }

    /// Two kills signal the group once. The first takes the leader and its
    /// group in process; the second is a no-op, because the id the first freed
    /// may already be somebody else's process group (finding E6). The shim logs
    /// every time the `kill` program runs — the old road ran it twice, the
    /// second time at a freed group; the fix runs it not at all.
    #[cfg(unix)]
    #[test]
    fn a_second_kill_signals_nothing() {
        use super::group_members;

        let _path = PATH_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let real = real_kill();
        let log = kill_shim(dir.path(), &format!("exec {} \"$@\"", real.display()));
        let _shimmed = PrependedPath::new(dir.path());

        let root = tempfile::tempdir().unwrap();
        let mut group = waiting_group(root.path());
        assert!(!group_members(group.pgid()).is_empty(), "the group is up");

        group.job().kill();
        group.job().kill();

        assert!(
            crate::jobs::wait_group_gone(group.pgid() as i32).is_empty(),
            "the first kill ended the group"
        );
        assert_eq!(
            std::fs::read_to_string(&log).unwrap_or_default(),
            "",
            "no `kill` program ran: the group signal is in process, once"
        );
        assert_eq!(
            group.job().kill_failure(),
            None,
            "the second call is a no-op with nothing to report"
        );
    }

    /// A survivor the test must not leak: `setsid` left it outside mush's
    /// process group, so an assertion that fails before the kill would leave it
    /// running. The `SIGKILL` goes to the pid and to the process group that pid
    /// leads — its own, since `setsid` made it a session leader — which is
    /// where the `sleep` it did not wait on lives.
    #[cfg(unix)]
    struct SurvivorGuard(i32);

    #[cfg(unix)]
    impl Drop for SurvivorGuard {
        fn drop(&mut self) {
            if let Some(pid) = Pid::from_raw(self.0) {
                let _ = kill_process_group(pid, Signal::KILL);
                let _ = kill_process(pid, Signal::KILL);
            }
        }
    }

    /// Wait, bounded, for the survivor's pid file to hold a number, and answer
    /// it.
    ///
    /// The writer is the shell's own `echo $$ > file`, and `echo` opens the
    /// file before it writes into it: the name is on disk, empty, for a window
    /// before the digits are. The wait is for content that parses, then, not
    /// for a name: a read in that window is a look taken too early, not a
    /// failure. Waiting on `exists` and then reading once — what this fixture
    /// did — parsed `""` in 6 of 300 runs of this test alone under the box's
    /// load (all six panics were `ParseIntError { kind: Empty }` at that
    /// parse), and under load the name preceded a parseable pid by up to
    /// 0.42 ms when the file was polled every 0.2 ms.
    ///
    /// The deadline is the runaway guard around the wait, not a claim about
    /// the machine: a parseable pid was on disk 5.1-69.8 ms after the spawn
    /// under both measured loads (twenty runs each, the second with twelve
    /// extra busy loops on the box), and ten seconds is over a hundred times
    /// that worst reading. A deadline panic names what did not arrive; nothing
    /// can name the survivor then, so its own `sleep 30` is what ends it.
    #[cfg(unix)]
    fn await_survivor_pid(path: &std::path::Path) -> i32 {
        let see = std::time::Duration::from_secs(10);
        let started = std::time::Instant::now();
        loop {
            let missed = match std::fs::read_to_string(path) {
                Ok(text) => match text.trim().parse::<i32>() {
                    Ok(pid) => return pid,
                    Err(_) => format!("{} held {text:?}, which is not a pid", path.display()),
                },
                Err(error) => format!("{} could not be read: {error}", path.display()),
            };
            if started.elapsed() >= see {
                panic!("the survivor's pid did not arrive within {see:?}: {missed}");
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// A process that leaves the process group mush gave it is outside every
    /// cleanup this module can run: mush's reach is the group, because the
    /// group is the only thing a signal here can name. A command that runs
    /// `setsid` gets a session and a process group of its own, so when the
    /// command's leader ends, [`Job::end_group`] finds nothing in mush's group
    /// and answers `Ok(0)` while the survivor is still running — and no
    /// [`Job::kill`] can reach it either, because it signals the same group.
    /// Leaving the group is the escape; being re-parented (the parent dying)
    /// is not, because such a process is still in the group.
    #[cfg(unix)]
    #[test]
    fn a_command_that_left_its_process_group_is_outside_cleanup() {
        use super::{Machine, Shell, ShellCommand};

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let survivor_file = root.join("survivor");
        // The outer `sh` backgrounds the command and ends at once; `setsid`
        // puts the inner command in a session of its own, and its pid file
        // carries the id its own `$$` wrote.
        let command = format!(
            "setsid sh -c 'echo $$ > {}; sleep 30' &",
            survivor_file.display()
        );
        let mut job = Shell
            .spawn(&ShellCommand {
                command: &command,
                root,
            })
            .expect("the real shell starts");

        // The survivor's pid is this test's only handle on the process that
        // left mush's group, and the fixture writes it with the shell's `echo`
        // — the name is on disk before the number is in it (see
        // [`await_survivor_pid`]).
        let survivor = await_survivor_pid(&survivor_file);
        let _survivor = SurvivorGuard(survivor);

        // The leader is the outer `sh`, and it is gone the moment it has
        // backgrounded the command. Bounded — a defect in the test must not
        // hang the suite — and killed on the way out. The leader ended 32 ms
        // after the spawn under both measured loads; ten seconds is the
        // runaway guard around that reading.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            match job.poll().expect("a status is readable") {
                Some(_) => break,
                None if std::time::Instant::now() >= deadline => {
                    job.kill();
                    panic!("the leader did not end within 10s");
                }
                None => std::thread::sleep(std::time::Duration::from_millis(5)),
            }
        }

        // The group mush made is empty, so the cleanup that takes what a
        // finished command left behind has nothing to take — and answers the
        // ordinary `Ok(0)` — while the survivor is a live process in a session
        // mush never made.
        assert_eq!(
            job.end_group().expect("the group is readable"),
            0,
            "the survivor left mush's process group: end_group cannot see it"
        );
        assert!(
            std::path::Path::new(&format!("/proc/{survivor}/stat")).exists(),
            "the survivor is still in the process table after cleanup"
        );
        let (_, pgrp, sid) = stat_fields(survivor);
        assert_eq!(
            pgrp, survivor,
            "the survivor leads a process group of its own, outside mush's"
        );
        assert_eq!(
            sid, survivor,
            "and a session of its own: that is the escape cleanup cannot follow"
        );

        // The assertions are made; take the survivor and the group its own
        // session holds down, and wait, bounded, for the pid to leave `/proc`.
        // The `sleep 30` is long enough that no assertion raced it. No
        // assertion follows this loop, so it is a runaway guard over a
        // `/proc` entry the kernel has not dropped yet — 25-40 ms from the
        // kill under the two measured loads; five seconds is that loosened.
        let _ = kill_process(Pid::from_raw(survivor).unwrap(), Signal::KILL);
        let _ = kill_process_group(Pid::from_raw(pgrp).unwrap(), Signal::KILL);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::path::Path::new(&format!("/proc/{survivor}/stat")).exists()
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// `ppid`, `pgrp` and `sid` out of `/proc/<pid>/stat`: the fields after
    /// the `comm` in parentheses, which may itself contain spaces (the same
    /// parse [`super::group_members`] makes).
    #[cfg(unix)]
    fn stat_fields(pid: i32) -> (i32, i32, i32) {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        let rest = stat.rsplit_once(')').unwrap().1;
        let fields: Vec<&str> = rest.split_whitespace().collect();
        (
            fields[1].parse().unwrap(),
            fields[2].parse().unwrap(),
            fields[3].parse().unwrap(),
        )
    }

    /// A group mush must end is ended even where the `kill` program cannot do
    /// it: the shim answers what a machine without one answers (`exit 127`),
    /// and the group dies anyway, because the signal is a syscall now (finding
    /// E6's silent half). The old road's discarded `ExitStatus` left the
    /// spinner running.
    #[cfg(unix)]
    #[test]
    fn a_kill_without_the_kill_program_still_ends_the_group() {
        use super::group_members;

        let _path = PATH_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let log = kill_shim(dir.path(), "exit 127");
        let _shimmed = PrependedPath::new(dir.path());

        let root = tempfile::tempdir().unwrap();
        let mut group = waiting_group(root.path());
        assert!(!group_members(group.pgid()).is_empty(), "the group is up");

        group.job().kill();

        assert!(
            crate::jobs::wait_group_gone(group.pgid() as i32).is_empty(),
            "the group ended without a working `kill` program"
        );
        assert_eq!(
            std::fs::read_to_string(&log).unwrap_or_default(),
            "",
            "and the program was never asked"
        );
    }
}
