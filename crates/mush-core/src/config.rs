//! Runtime configuration.
//!
//! Sourced from the environment at launch (with CLI overrides) and adjustable
//! at runtime from the TUI (`/provider`, `/url`, `/model`, `/key`). The chosen
//! endpoint, provider, and model persist in the session; the API key never
//! does — it lives in the home config or `MUSH_API_KEY`.
//!
//! The endpoint and the key are the two fields a request head is built from
//! raw, so every road a human or a file states one by checks it
//! ([`checked_url`], [`checked_key`]).
//!
//! [`resolve`] is the single place where the startup precedence is written
//! down; `main.rs` only parses argv and hands the values over.

use crate::provider;
use crate::session::Session;
use crate::transcript::trim_target;
use crate::userconfig::UserConfig;
use crate::CMD_CAP;

/// Re-exported so a caller reads the whole provider vocabulary from one crate
/// path. Every vendor fact behind it lives in [`crate::provider`], the only
/// module that names one.
pub use crate::provider::{
    known_context, Catalog, ModelRow, ModelSpec, Provider, ProviderRow, ProviderSpec, Vision,
    PROVIDERS,
};

/// Context window assumed when nothing better is known: `MUSH_CONTEXT`, an
/// endpoint's own metadata, or the provider's per-model table all beat it (the
/// `custom` row is the one that reads this number).
///
/// 32,768 rather than the 8,192 it assumed before: the system prompt has grown
/// to ~6 KB, and at 8,192 the 12,288-byte budget left barely 6.2 KB for the
/// conversation — less than a real 1,920×1,080 screenshot, which weighs 8,312
/// B with its path and mime. A window that small is still reachable the ways
/// it always was: a human's number, an endpoint's advertised one, or a
/// provider row.
pub const DEFAULT_CONTEXT_TOKENS: usize = 32_768;

/// The largest window that can be stored. A window is untrusted input — a
/// `MUSH_CONTEXT`, or an endpoint's advertised metadata — and one past this is
/// a lie that would only make the derived budget meaningless.
pub const MAX_CONTEXT_TOKENS: usize = 10_000_000;

/// The smallest window that can be stored. Below this the request reserve
/// (schemas, reply, margin) would swallow the whole window, and every request
/// would exceed it however much history was trimmed.
const MIN_CONTEXT_TOKENS: usize = 1_024;

/// The most one reply may be asked for, in tokens. The cap has to cover a
/// thinking model's reasoning too: when it is spent before the visible answer,
/// the reply arrives cut off (`finish_reason: length`). At mush's old ceiling
/// of 20_480 a real run ended with `reply cut off at 20480 tokens` for ordinary
/// work, so the ceiling is now the number the human stated. It is a number mush
/// has been told is safe rather than a guess: the endpoint itself answered a
/// larger request with `Invalid max_tokens value, the valid range of
/// max_tokens is [1, 393216]`, and 120_000 sits well inside that. Asking past a
/// vendor's limit is a 400 — worse than a short reply — so the ceiling stays
/// below what an endpoint documents it accepts, and `Config::reply_cap` is the
/// only reader.
pub const MAX_REPLY_TOKENS: u32 = 120_000;

/// The ceiling has to stay under what an endpoint accepts: a request past a
/// vendor's documented `max_tokens` range is a 400, which is worse than the
/// short reply this number exists to stop. The number below is the one the
/// endpoint itself named in that complaint; it is checked here, at compile
/// time, so a later edit cannot raise the ceiling past it by accident.
const _: () = assert!(MAX_REPLY_TOKENS < 393_216);

/// The share of the window one reply may use, as a divisor: `window / this`.
/// `Config::reply_cap` asks for this share, and `Config::request_reserve`
/// reserves exactly what `reply_cap` may ask for, so the cap a request carries
/// and the budget that has to hold it cannot disagree about what one reply
/// costs.
///
/// An eighth rather than a quarter, re-tuned on the human's numbers: the
/// reply cap is a ceiling a run rarely reaches, while the history the reserve
/// was holding back is what a long conversation actually needs. The share is
/// one number, read by the cap and by the reserve, so the two cannot disagree
/// about what a reply costs (see `docs/findings.md` §8.30).
const REPLY_SHARE_DIVISOR: usize = 8;

/// `REPLY_SHARE_DIVISOR` in words, for the two strings a *human* reads (the
/// `--help` line and the home config's own field help): one phrase, in the one
/// file that owns the number, interpolated rather than retyped (finding T2 §19
/// is the same class — a fact spelled wherever it is needed).
pub const REPLY_SHARE_WORDS: &str = "an eighth of the window";

/// The bytes-per-token the budget heuristic uses. The conversion is a *guess*
/// both ways — `Config::history_budget` turns a window's tokens into the bytes
/// `Message::weight` counts, and the UI's context meter turns those bytes back
/// into tokens — so it lives once, here, where the guess is documented. The
/// endpoint's own `usage` is the only place a real count comes from.
pub const BYTES_PER_TOKEN: usize = 3;

/// The pixels-per-token the image half of the budget heuristic uses: one token
/// per this many pixels of picture, before [`BYTES_PER_TOKEN`] turns that back
/// into the byte-shaped currency `Message::weight` counts. An image's real
/// token cost is a function of its pixels — not of its file size, which a
/// screenshot's compression can move by 10× — so this is the number that
/// prices one.
///
/// It follows the two rules the big vision endpoints document, and takes the
/// conservative side of both: Anthropic's image guidance prices a picture at
/// about `width × height / 750`, and OpenAI tiles one into 512 px patches at
/// roughly 1,500 px per token after the first — so 750 counts a picture as
/// *more* expensive than either, which is the safe direction for a budget that
/// has to drop over-weight history ([`Config::history_budget`]).
///
/// What it does not model: an endpoint that tokenized a `data:` URL's base64
/// text as text would pay for the spelling as well as the picture. No endpoint
/// mush talks to documents that, and a caveat is cheaper than a fiction: the
/// estimate above is what the code charges, everywhere.
pub const PIXELS_PER_TOKEN: usize = 750;

/// The tokens a picture of `pixels` pixels costs at [`PIXELS_PER_TOKEN`],
/// rounded *up* so no picture is ever free, and saturating so a header that
/// claims `u32::MAX × u32::MAX` cannot overflow the arithmetic.
pub fn tokens_for_pixels(pixels: u64) -> usize {
    let per = PIXELS_PER_TOKEN as u64;
    let tokens = pixels.saturating_add(per - 1) / per;
    usize::try_from(tokens).unwrap_or(usize::MAX)
}

/// Keep a window inside the range mush can work with, whatever its source.
fn clamp_context(tokens: usize) -> usize {
    tokens.clamp(MIN_CONTEXT_TOKENS, MAX_CONTEXT_TOKENS)
}

/// The reasoning effort a request asks for: exactly the values the DeepSeek
/// OpenAI format documents, and nothing wider. There is no spelling meaning
/// "send nothing": stating an effort is what puts the field on the request,
/// and the only way a request carries none is an endpoint whose provider row
/// documents no default (the `custom` row).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReasoningEffort {
    Low,
    High,
    Max,
}

impl ReasoningEffort {
    /// The value as the endpoint spells it.
    pub fn as_str(&self) -> &'static str {
        match self {
            ReasoningEffort::Low => "low",
            ReasoningEffort::High => "high",
            ReasoningEffort::Max => "max",
        }
    }

    /// Parse what a human stated. Every accepted string is an effort the
    /// request will carry; a spelling mush does not know is named back rather
    /// than mapped onto one, so a typo can never become a different ask.
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "low" => Ok(ReasoningEffort::Low),
            "high" => Ok(ReasoningEffort::High),
            "max" => Ok(ReasoningEffort::Max),
            _ => Err(format!(
                "unknown reasoning effort `{value}` (try low, high or max)"
            )),
        }
    }
}

/// What a request says about the provider's thinking mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThinkingMode {
    /// Send no `thinking` field at all: the model's own default stands. The
    /// honest "off" — a provider that documents the field documents only how
    /// to enable it, so stating off never invents a shape an endpoint may
    /// reject.
    Off,
    /// Ask for the thinking mode: `{"type":"enabled"}`, the one shape a
    /// provider that documents this field documents.
    On,
}

impl ThinkingMode {
    /// Parse what a human stated (`--thinking on|off`).
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "on" => Ok(ThinkingMode::On),
            "off" => Ok(ThinkingMode::Off),
            _ => Err(format!("unknown thinking mode `{value}` (try on or off)")),
        }
    }
}

/// The road a context window came by: who said it, and how far it is to be
/// trusted.
///
/// A number means the same thing whoever said it; how much it is worth does
/// not. The human's own statement outranks everything discovery says; mush's
/// documented table is only an assumption filling a silence; the endpoint's
/// model list is a field mush takes as given; and a complaint is prose parsed
/// out of a refusal body, so it has to look plausible against the window in
/// force — otherwise a rate-limit body would teach mush a ten-token window
/// (finding A3). The window carries its road because two sessions on one config
/// can legitimately show different numbers, and a bare `~` could not say which
/// of the three unstated roads a number had taken (the human's live finding).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowSource {
    /// The human stated it: `--context`, `MUSH_CONTEXT`, the home config's
    /// `context`, `/context`, or a workspace's stored session choice.
    Stated,
    /// Mush's documented table: [`known_context`] for the model, else the
    /// provider's general fallback — the number a silence resolves to.
    Table,
    /// The endpoint's model list named it for the model in use.
    Advertised,
    /// The endpoint named it in a refusal.
    Complaint,
}

impl WindowSource {
    /// The road in words — which hand stated the window — one sentence per
    /// road.
    ///
    /// Beside the roads themselves, because two surfaces print the sentence
    /// and neither owns it: `--print-config`'s window row and `/context`'s
    /// report. A second copy is how the two would come to describe one window
    /// differently. The meter paints a one-column mark instead (`window_mark`
    /// in `app`): the bar has no room for a sentence, and a surface that has
    /// the room says what the road was.
    pub fn words(self) -> &'static str {
        match self {
            WindowSource::Stated => "stated by the human",
            WindowSource::Table => "assumed from mush's model table",
            WindowSource::Advertised => "advertised by the endpoint's model list",
            WindowSource::Complaint => "named by the endpoint in a refusal",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    /// The provider row in force: the built-in or home-config row a name
    /// selected. Owned, because the table is data now — a name the human wrote
    /// in their own file has no `Provider` variant to be. Its fields are what
    /// the request knobs and the label read (a row's `thinking`, its effort and
    /// its window defaults included), which is why the row travels with the
    /// config instead of the enum it used to carry.
    pub provider: ProviderRow,
    /// Every row a name can select — the built-ins first, then the home
    /// config's — resolved once at startup by [`resolve`]. It rides with the
    /// configuration because the surfaces that ask it by name (`/provider`, the
    /// picker, a refusal that lists the names, `--print-config`) all read a
    /// `Config`, and an actor's clone in another thread must answer with the
    /// same table the screen shows.
    pub providers: Catalog,
    /// What every request is built from: [`Self::chat_url`] and
    /// [`Self::models_url`] append to it and the result is written into the
    /// request line raw, so a control character here is a request the value
    /// writes for itself. Every road a human or a file states one by is checked
    /// ([`checked_url`]); this field is `pub` because the settings screen and a
    /// session snapshot carry it around, not as a licence to write it.
    pub base_url: String,
    pub model: String,
    /// The secret every request's `Authorization` header is written from raw,
    /// so a control character here is a header line the value writes for
    /// itself. Every road a human or a file states one by is checked
    /// ([`checked_key`]); this field is `pub` because the settings screen and
    /// the app's own cell carry it around, not as a licence to write it.
    pub api_key: Option<String>,
    /// The endpoint's context window in tokens. The history trimmer keeps
    /// every request under it, reserving room for the tool schemas and the
    /// reply.
    pub context_tokens: usize,
    /// The road the window came by. [`Self::context_explicit`] is derived from
    /// it rather than stored beside it, so a flag and a road cannot disagree
    /// about whether the human stated the window; the meter's mark and
    /// `--print-config`'s sentence both read it.
    pub context_source: WindowSource,
    /// Sampling temperature sent with every request. Coding wants the model's
    /// own best judgement, not mush's idea of a cautious one, so the default is
    /// 1.0 — the value every OpenAI-compatible endpoint documents as "use the
    /// model's default" — and a human who wants a cooler model sets it.
    pub temperature: f32,
    /// Send the reply cap as `max_completion_tokens` instead of `max_tokens`.
    /// OpenAI's reasoning models reject the old name, everything else only
    /// documents it, so this is opt-in rather than guessed.
    pub max_completion_tokens: bool,
    /// The reasoning effort every request asks for. `None` is "not stated":
    /// the provider's own documented default applies, from its row in
    /// [`crate::provider::PROVIDERS`]. A stated effort is always sent, wherever
    /// the human pointed mush, which is why the vocabulary has no "send
    /// nothing" spelling: an endpoint gets no `reasoning_effort` field only
    /// because its row documents none.
    pub reasoning_effort: Option<ReasoningEffort>,
    /// The provider's thinking mode. `None` is "not stated": the provider's own
    /// documented default applies, from its row in
    /// [`crate::provider::PROVIDERS`], and an endpoint whose provider documents
    /// none gets no `thinking` field at all. Stated, the human's choice is sent
    /// wherever they pointed mush.
    pub thinking: Option<ThinkingMode>,
}

/// The temperature every request carries unless the human says otherwise.
pub const DEFAULT_TEMPERATURE: f32 = 1.0;

/// A set of user-supplied values: the command line, or the `MUSH_*`
/// environment. `None` means "not given", which is what lets a lower-priority
/// layer win.
///
/// No `Eq`: a temperature is a float, and `1.0 == 1.0` is not the question any
/// caller asks.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Overrides {
    pub url: Option<String>,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub api_key: Option<String>,
    pub context: Option<usize>,
    /// Sampling temperature (`--temperature`). A float stated by a human, so it
    /// is stored as one rather than as the text they typed; no endpoint ever
    /// sees it outside the range `Config::temperature` clamps to.
    pub temperature: Option<f32>,
    /// Whether the reply cap travels as `max_completion_tokens`
    /// (`--max-completion-tokens`). `None` is "not stated", which is what keeps
    /// a deliberate `false` distinguishable from silence.
    pub max_completion_tokens: Option<bool>,
    /// Reasoning effort (`--reasoning-effort` or `MUSH_REASONING_EFFORT`).
    /// `None` is "not stated"; every `Some` is an effort a request sends.
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Provider thinking mode (`--thinking` or `MUSH_THINKING`). A stated `off`
    /// is a decision, not silence.
    pub thinking: Option<ThinkingMode>,
}

impl Overrides {
    /// The environment layer, read leniently: `MUSH_URL`, `MUSH_MODEL`,
    /// `MUSH_PROVIDER`, `MUSH_API_KEY`, `MUSH_CONTEXT`,
    /// `MUSH_REASONING_EFFORT`, `MUSH_THINKING`. Empty variables count as
    /// unset. A malformed value is dropped here rather than reported, because
    /// this reader is for the callers with no human to answer —
    /// [`Config::from_env`], and the live-endpoint test — while
    /// [`Self::from_env_checked`] is the form startup uses, so a typo costs a
    /// message instead of a window or a knob nobody asked for. The temperature
    /// and the reply cap's name have no environment spelling: they are stated
    /// on a command line or in the home config.
    pub fn from_env() -> Self {
        let text = EnvText::read();
        Self {
            url: text.url,
            model: text.model,
            provider: text.provider,
            api_key: text.api_key,
            context: text
                .context
                .and_then(|value| parse_context_env(&value).ok()),
            // No environment spelling for these two: see the doc comment.
            temperature: None,
            max_completion_tokens: None,
            reasoning_effort: text
                .reasoning_effort
                .and_then(|value| ReasoningEffort::parse(&value).ok()),
            thinking: text
                .thinking
                .and_then(|value| ThinkingMode::parse(&value).ok()),
        }
    }

    /// The environment layer, read for startup: the same seven variables as
    /// [`Self::from_env`] and the same one read of them, but a value that does
    /// not parse is an error naming its variable rather than a silent drop.
    /// The provider is validated first, then the endpoint, the key, the
    /// context, the effort and the thinking mode, so the first typo in that
    /// order is the one reported.
    pub fn from_env_checked() -> Result<Self, String> {
        let text = EnvText::read();
        // The provider's *name* is not checked here: the table it has to be a
        // name in includes the home config's rows, and this constructor runs
        // before the file is read. [`resolve_with`] checks it against the
        // resolved table ([`parse_provider_env`]), which is still one place and
        // still before anything can be sent (finding A17).
        Ok(Self {
            url: text.url.map(|value| parse_url_env(&value)).transpose()?,
            model: text.model,
            provider: text.provider,
            api_key: text
                .api_key
                .map(|value| parse_key_env(&value))
                .transpose()?,
            context: text
                .context
                .map(|value| parse_context_env(&value))
                .transpose()?,
            temperature: None,
            max_completion_tokens: None,
            reasoning_effort: text
                .reasoning_effort
                .map(|value| parse_effort_env(&value))
                .transpose()?,
            thinking: text
                .thinking
                .map(|value| parse_thinking_env(&value))
                .transpose()?,
        })
    }
}

/// The environment as it was read: every `MUSH_*` variable this module knows,
/// each spelled and read exactly once. The two readers above parse these
/// fields with their own policy, so the list of names lives here, in one
/// place, and neither reader can drift into a variable the other does not see.
struct EnvText {
    url: Option<String>,
    model: Option<String>,
    provider: Option<String>,
    api_key: Option<String>,
    context: Option<String>,
    reasoning_effort: Option<String>,
    thinking: Option<String>,
}

impl EnvText {
    fn read() -> Self {
        Self {
            url: env_nonempty("MUSH_URL"),
            model: env_nonempty("MUSH_MODEL"),
            provider: env_nonempty("MUSH_PROVIDER"),
            api_key: env_nonempty("MUSH_API_KEY"),
            context: env_nonempty("MUSH_CONTEXT"),
            reasoning_effort: env_nonempty("MUSH_REASONING_EFFORT"),
            thinking: env_nonempty("MUSH_THINKING"),
        }
    }
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

/// A window a human stated, and the road they stated it by: the one read of a
/// token count for `--context` and `MUSH_CONTEXT`, so the flag and the variable
/// cannot answer the same number two ways.
///
/// Surrounding space is part of the statement: `MUSH_CONTEXT=" 8192"` was
/// always accepted, and `--context " 8192"` was a refusal for the same number
/// until both doors read this function — the flag had never had the trim.
/// Trimming is the one reading, not a courtesy, because a value a human can
/// state two ways must mean one thing.
///
/// A value that is present but wrong is an error rather than a silent fallback:
/// running with a different window than the one asked for is the harder bug to
/// notice. The sentence names the road the value came in by, because the human
/// has two doors and has to know which one refused them.
pub fn parse_context(value: &str, road: &str) -> Result<usize, String> {
    match value.trim().parse::<usize>() {
        Ok(tokens) if tokens > 0 => Ok(tokens),
        _ => Err(format!("{road} needs a token count, got `{value}`")),
    }
}

/// Parse `MUSH_CONTEXT`, the environment's road to [`parse_context`]: present
/// and wrong is an error rather than a silent fallback, because the variable is
/// how a human states the window.
pub fn parse_context_env(value: &str) -> Result<usize, String> {
    parse_context(value, "MUSH_CONTEXT")
}

/// Validate `MUSH_PROVIDER` against the resolved table, the way the command
/// line is validated. The table and not the built-in constants, because a name
/// the home config defines is a name the environment may use too — which is why
/// the check cannot live in [`Overrides::from_env_checked`], the constructor
/// that runs before the file is read. Ignoring a typo would leave the provider
/// at its default — `Custom`, whose default endpoint is a LAN host — so a key
/// meant for somewhere else would be sent there (finding A17).
pub fn parse_provider_env(value: &str, catalog: &Catalog) -> Result<ProviderRow, String> {
    catalog
        .require(value)
        .cloned()
        .map_err(|error| format!("MUSH_PROVIDER: {error}"))
}

/// Validate `MUSH_REASONING_EFFORT` the way the command line is validated. A
/// typo is reported by name rather than ignored, for the same reason
/// `MUSH_CONTEXT`'s is: a value the human stated must never travel to an
/// endpoint as some other value, nor be silently dropped in favour of a
/// provider default they were trying to overrule.
pub fn parse_effort_env(value: &str) -> Result<ReasoningEffort, String> {
    ReasoningEffort::parse(value).map_err(|error| format!("MUSH_REASONING_EFFORT: {error}"))
}

/// Validate `MUSH_THINKING`, for the same reason: `MUSH_THINKING=of` must say
/// so, not quietly leave the thinking mode on.
pub fn parse_thinking_env(value: &str) -> Result<ThinkingMode, String> {
    ThinkingMode::parse(value).map_err(|error| format!("MUSH_THINKING: {error}"))
}

/// Endpoints are stored without a trailing slash so `chat_url` and
/// `models_url` always join cleanly.
fn normalize_url(url: &str) -> String {
    url.trim().trim_end_matches('/').to_string()
}

/// One checked door for endpoint URLs: what a human or a file states an endpoint
/// by is a value written into the request line raw, so it is the one place that
/// decides what an endpoint may be.
///
/// `http://host.test:8078/v1\r\nX-Injected-By-Url: yes` is a request the *value*
/// writes for itself: the request line ends at the CRLF and the rest becomes
/// header lines the endpoint acts on (finding D19, proven on the wire — the
/// second field C7 filed for the key). So the refusal is a control character
/// anywhere in the value, named as its escape rather than echoed as itself —
/// the bytes of a control character must not reach the terminal that prints the
/// refusal, and `(\r)` says which one it was — and every road that states one
/// goes through here: `--url`, `MUSH_URL`, the home config, a session, and the
/// writer `/url` reaches ([`Config::set_base_url`]).
///
/// Surrounding space is trimmed *before* the check, as it is for every other
/// stated value: a URL pasted with a trailing newline is the URL it looks like,
/// and an interior one is not a URL at all. A value that is *only* space trims
/// to the empty string, which is not an endpoint: `MUSH_URL="   "` used to be
/// taken as the empty URL — a value that looked set, and every request line
/// built from it began at the path — so the empty result is refused by this
/// same door, naming the road the value came in by, while the lenient read
/// ([`Config::from_env`]) drops it and falls back to the provider's default
/// exactly as it does for an absent variable (finding D19's family).
pub fn checked_url(url: &str, road: &str) -> Result<String, String> {
    let url = url.trim();
    if url.is_empty() {
        return Err(format!("{road} is empty after trimming — check the value"));
    }
    match url.chars().find(|character| character.is_control()) {
        Some(control) => Err(format!(
            "{road} contains a control character ({}) — check the value",
            control.escape_debug()
        )),
        None => Ok(normalize_url(url)),
    }
}

/// Validate `MUSH_URL`, the environment's road to a checked endpoint: a value
/// that cannot be a URL is reported by name rather than dropped, because the
/// variable is how a human states one (finding D19; the same rule
/// `MUSH_CONTEXT`'s reader follows).
pub fn parse_url_env(value: &str) -> Result<String, String> {
    checked_url(value, "MUSH_URL")
}

/// One checked door for API keys: what a human or a file states a key by is a
/// value written into the request head raw, so it is the one place that decides
/// what a key may be.
///
/// `sk-inject\r\nX-Injected-By-Key: yes` is a header line the *value* writes
/// for itself: the bearer line ends at the CRLF and the rest becomes a header
/// the endpoint acts on (finding C7, proven on the wire — the second field
/// D19 filed for the URL). So the refusal is a control character anywhere in
/// the value, named as its escape rather than echoed as itself — the bytes of
/// a control character must not reach the terminal that prints the refusal,
/// and neither may the key's own bytes, because a secret must not reach a
/// terminal or a log — and every road that states one goes through here:
/// `MUSH_API_KEY`, the home config, and `/key`.
///
/// Surrounding space is trimmed *before* the check, as it is for every other
/// stated value: a key pasted with a trailing newline is the key it looks like,
/// and an interior one is not a key at all.
pub fn checked_key(key: &str, road: &str) -> Result<String, String> {
    let key = key.trim();
    match key.chars().find(|character| character.is_control()) {
        Some(control) => Err(format!(
            "{road} contains a control character ({}) — check the value",
            control.escape_debug()
        )),
        None => Ok(key.to_string()),
    }
}

/// Validate `MUSH_API_KEY`, the environment's road to a checked key: a value
/// that cannot be one is reported by name rather than dropped, because the
/// variable is how a human states one (finding C7; the same rule `MUSH_URL`'s
/// reader follows).
pub fn parse_key_env(value: &str) -> Result<String, String> {
    checked_key(value, "MUSH_API_KEY")
}

/// The host of an endpoint URL: the authority, port included; the scheme, the
/// path and the query are not part of it.
///
/// This is the part an API key is minted for (findings C6, D6), and it is the
/// key the home config's `api_keys` map is written under
/// ([`crate::userconfig::UserConfig::save_to`]) — one spelling of "the host of
/// an endpoint", so the write and the lookup cannot disagree.
/// `http://Box:8078/v1` and `https://box:8078` name one host — a key sent to
/// either is sent to the same server — while `http://box:9000` names another,
/// because two ports on one box can be two different servers. Case is not part
/// of the answer either, because DNS is not case-sensitive; callers compare
/// with [`str::eq_ignore_ascii_case`].
pub fn host_of(url: &str) -> &str {
    let after_scheme = url.split_once("://").map_or(url, |(_, rest)| rest);
    after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(after_scheme)
}

/// Tokens every request reserves for the tool schemas. The eleven schemas
/// serialise to 7,824 bytes — ~7.8 kB, ~2.6 K tokens at the 3 bytes/token
/// heuristic — against the bound `prompt`'s `schemas_fit_the_budget_reserve`
/// test enforces (`SCHEMA_TOKENS * 3` = 9,000 bytes): the reserve rounds up, so
/// the round number is the reserve and not the measurement, and the schemas have
/// ~1.2 kB of room before a growth is what moves the number.
///
/// The schemas are context paid on *every* request, so this is a real cost.
/// Ownership keeps it down: the prompts carry how to work (the rules, the
/// delegation policy, what the machine is like), and a schema carries only its
/// own call — arguments, defaults, and what comes back. The number has moved
/// five times, and each time for a reason rather than a drift. A cut from
/// twelve tools to six took the payload from ~5.1 KB to ~3.5 KB on the premise
/// that the shell reads, lists and writes better than a bespoke tool; three of
/// those tools are back, because that premise fails in two places the shell
/// cannot reach — the machine lock refuses every `shell` while a sibling
/// holds it (finding H31), and a shell cannot carry an image. `edit_file`
/// earned the other direction: its second,
/// top-level `old_string`/`new_string` shape is gone, which is where the schema
/// and the code had drifted (H20 item 3). The third move is `wait`'s one
/// optional `on`: between "block on everything I own" and `sleep` there was no
/// spelling for "wake me when this one is done", and the model reached for the
/// only thing left (H34); the call keeps its meaning without the argument, and
/// a target that is not one name is refused rather than
/// defaulted. The fourth is `outline`: a file's shape otherwise costs the model
/// the window it wanted for the work, and one schema is what that road adds to
/// every request. The fifth is `usages`: who mentions a symbol is the question
/// before a rename, and its grouped, declaration-first answer — with a word
/// rule that keeps a Unicode identifier whole — is a shape no other call
/// produces; that schema took the payload past 2 500 tokens' worth of bytes,
/// so the reserve moved rather than the call. One schema has since gone: the
/// shell's `rg` was the road the model already reached for, and a tool that
/// only duplicated it was removed. The shell itself is now `shell`, with an
/// aligned optional at-most-4-word `description` decoration beside
/// `run_in_background` and `exclusive` — the schema's descriptions stay short,
/// so the payload is close to the measurement above. The
/// `schemas_fit_the_budget_reserve` test is what makes growth a decision
/// rather than a silent drift.
pub const SCHEMA_TOKENS: usize = 3_000;

impl Config {
    /// Built-in defaults with the `MUSH_*` environment applied.
    ///
    /// Leniently: a malformed value is dropped, because this constructor has
    /// no human to report to. [`resolve`] is the startup path — it reads the
    /// same environment once, through [`Overrides::from_env_checked`], and
    /// reports the typo the two readers would otherwise disagree about.
    pub fn from_env() -> Self {
        Self::from_env_layer(&Overrides::from_env())
    }

    /// Built-in defaults with one environment layer applied — the base
    /// [`resolve`] starts from. Every variable the environment can state is
    /// taken from the layer, so the lenient and the checked read cannot be
    /// applied to different ends; `resolve` hands this the one checked read it
    /// also passes to [`resolve_with`], so no value is read or parsed twice.
    ///
    /// The two request knobs with no `MUSH_*` spelling — the temperature and
    /// the reply cap's name — keep their defaults: the command line and the
    /// home config are their only sources (see [`Overrides`]).
    fn from_env_layer(env: &Overrides) -> Self {
        let provider = env
            .provider
            .as_deref()
            .and_then(Provider::parse)
            .unwrap_or(provider::DEFAULT_PROVIDER);
        let base_url = env
            .url
            .as_deref()
            .and_then(|url| parse_url_env(url).ok())
            .unwrap_or_else(|| provider.default_base_url().to_string());
        let context = env.context.filter(|n| *n > 0).map(clamp_context);
        Self {
            provider: ProviderRow::of(provider),
            // Only the built-in rows, until [`resolve_with`] has the home
            // config in hand: this constructor is the layer *below* it.
            providers: Catalog::builtin(),
            base_url,
            model: env.model.clone().unwrap_or_default(),
            // A key is checked the way a URL is: a malformed one is dropped
            // rather than kept, because this constructor has no human to
            // report to ([`Overrides::from_env_checked`] is the reporting
            // door), and one that trims to nothing is no key rather than the
            // empty `Authorization: Bearer ` state D22 names.
            api_key: env
                .api_key
                .as_deref()
                .and_then(|key| parse_key_env(key).ok())
                .filter(|key| !key.is_empty()),
            context_tokens: context.unwrap_or(DEFAULT_CONTEXT_TOKENS),
            context_source: if context.is_some() {
                WindowSource::Stated
            } else {
                WindowSource::Table
            },
            temperature: DEFAULT_TEMPERATURE,
            max_completion_tokens: false,
            // A stated effort or thinking mode is sent wherever the human
            // pointed mush; unstated leaves the provider's own documented
            // default to apply.
            reasoning_effort: env.reasoning_effort,
            thinking: env.thinking,
        }
    }

    /// Built by code rather than stated by a human or a file — the tests, and
    /// the fallback an unreadable config cell leaves — so the value is only
    /// normalized here: the doors a *stated* URL comes in by are [`checked_url`]'s
    /// ([`Self::set_base_url`], and the layers [`resolve`] applies).
    pub fn new(
        base_url: impl Into<String>,
        model: impl Into<String>,
        api_key: Option<String>,
    ) -> Self {
        Self {
            provider: ProviderRow::of(provider::DEFAULT_PROVIDER),
            providers: Catalog::builtin(),
            base_url: normalize_url(&base_url.into()),
            model: model.into(),
            api_key,
            context_tokens: DEFAULT_CONTEXT_TOKENS,
            context_source: WindowSource::Table,
            temperature: DEFAULT_TEMPERATURE,
            max_completion_tokens: false,
            // Unstated: see the field docs for what the provider's own default
            // then is.
            reasoning_effort: None,
            thinking: None,
        }
    }

    /// What every request samples at: the configured temperature, clamped to
    /// the range endpoints accept, so a typo in a config file is a value mush
    /// can still send rather than a request an endpoint rejects.
    pub fn temperature(&self) -> f32 {
        self.temperature.clamp(0.0, 2.0)
    }

    /// Whether the reply cap travels as `max_completion_tokens`. OpenAI's
    /// reasoning models reject `max_tokens`; every other endpoint documents it,
    /// so the choice is the human's (or a provider default), never a guess.
    pub fn uses_max_completion_tokens(&self) -> bool {
        self.max_completion_tokens
    }

    /// Whether the human stated the window (flag, `MUSH_CONTEXT`, the home
    /// config, `/context`, or a stored explicit choice). Only then does it beat
    /// what the endpoint advertises: discovery is for guessing, not for
    /// overruling.
    ///
    /// Derived from [`Self::context_source`] rather than kept as a second flag,
    /// so the two cannot say different things about one window.
    pub fn context_explicit(&self) -> bool {
        self.context_source == WindowSource::Stated
    }

    /// Set the window from the human (`/context`, a stored choice), and record
    /// the road it came by: a stated window beats anything an endpoint says.
    pub fn set_context(&mut self, tokens: usize) {
        self.context_tokens = clamp_context(tokens);
        self.context_source = WindowSource::Stated;
    }

    /// Forget the window the human stated, and derive one again: `/context
    /// auto`'s write, and the road back from a statement a workspace would
    /// otherwise carry forever.
    ///
    /// The road is dropped to [`WindowSource::Table`] *before*
    /// [`Self::rederive_context`] is asked for a number: it leaves a window the
    /// human stated alone — a model change must not overrule one — so the
    /// statement has to be given up first, not after. Nothing else is owed for
    /// the forgetting to stick: the session stores a window only while
    /// [`Self::context_explicit`] is true, so the next save drops the field and
    /// a restart derives the same number again.
    pub fn forget_context(&mut self) {
        self.context_source = WindowSource::Table;
        self.rederive_context();
    }

    /// The one cap on the text a tool result may carry — a command's output, a
    /// file read, a listing. It scales with the window like a read
    /// did: the room a cut leaves between its stopping point and the ceiling
    /// ([`Self::history_budget`] minus [`trim_target`]), floored at 512 bytes so
    /// a tiny window still gets an answer, and capped by [`CMD_CAP`] so a huge
    /// one does not hand the model a transcript's worth in a single turn. A
    /// result that hits the cap says so (see `truncate_for_model`; a file read
    /// is cut with its own "read on" sentence), so a model never mistakes a cut
    /// result for a complete one.
    ///
    /// The fifth is that relation and not a number of its own: a cut stops at
    /// four fifths, so a result of exactly the fifth lands the next request on
    /// the ceiling, where the fold meets it, instead of over it, where the only
    /// road left is another cut. A quarter — what this used to be — overshoots
    /// by a twentieth and turned every tool result into a new cut: the prompt's
    /// front is rewritten a turn at a time, which is the shape §8.43 of
    /// `docs/findings.md` measured and rejected.
    pub fn cmd_cap(&self) -> usize {
        let budget = self.history_budget();
        CMD_CAP
            .min(budget.saturating_sub(trim_target(budget)))
            .max(512)
            .min(budget)
    }

    /// How many bytes of conversation history fit alongside the tool schemas
    /// and the reply inside `context_tokens`, at the ~3 bytes per token the
    /// heuristic uses. The reserve is itself capped at half the window: a small
    /// window shrinks it (half the window is always history) instead of leaving
    /// no budget at all.
    ///
    /// So while the reserve is the three numbers and not the cap,
    /// `history + schemas + reply + margin == window`, and a request that spends
    /// its whole reply cap fits the window it is sent to. Under the cap the
    /// window is split in two instead: half for history, half for everything a
    /// request pays besides it (the cap binds below ~18.7k tokens — see
    /// `Self::request_reserve`). Either way the trimmer and the cap are two
    /// halves of one budget, which is what keeps a long conversation from being
    /// cut off as a context-length complaint.
    pub fn history_budget(&self) -> usize {
        self.context_tokens
            .saturating_sub(self.request_reserve())
            .saturating_mul(BYTES_PER_TOKEN)
    }

    /// The tokens every request pays besides history: the tool schemas, the
    /// reply [`Config::reply_cap`] may ask for, and a margin. It can never be
    /// more than half the window, so a window too small for its own schemas
    /// still has a budget rather than none (the shape of finding A4).
    ///
    /// The reply is read from `reply_cap` itself rather than from the share it
    /// is derived from: the cap has a floor and a ceiling of its own, and a
    /// reserve that counted the raw share would leave the floor uncovered on a
    /// small window and over-reserve on a huge one.
    ///
    /// The margin is the room a turn *adds* between two requests: a tool
    /// result lands in the next prompt, and a request that spent its whole
    /// reply cap and then a tool result is the request that overflows. It was
    /// 200 tokens when the tools were few and their results were not.
    fn request_reserve(&self) -> usize {
        const MARGIN_TOKENS: usize = 5_000;
        (SCHEMA_TOKENS + self.reply_cap() as usize + MARGIN_TOKENS).min(self.context_tokens / 2)
    }

    /// The tokens one reply may be asked for: [`REPLY_SHARE_WORDS`], floored
    /// at 1_024 so a request always asks for *some* reply, and capped by
    /// [`MAX_REPLY_TOKENS`]. Asking for more than the window can hold is how a
    /// reply arrives cut off, and asking past what the endpoint accepts is a
    /// rejected request, so both ends of this number are stated rather than
    /// discovered.
    pub fn reply_cap(&self) -> u32 {
        let share = (self.context_tokens / REPLY_SHARE_DIVISOR).max(1_024);
        MAX_REPLY_TOKENS.min(share as u32)
    }

    pub fn chat_url(&self) -> String {
        format!("{}/v1/chat/completions", self.base_url)
    }

    pub fn models_url(&self) -> String {
        format!("{}/v1/models", self.base_url)
    }

    /// The provider's known models, used when the endpoint cannot list them
    /// (offline, missing key, or a server without `/v1/models`).
    pub fn default_models(&self) -> Vec<String> {
        self.provider.model_ids()
    }

    /// The window to assume for the current model when the endpoint advertises
    /// nothing: the documented one — the built-in table's, then this row's own
    /// annotations — else the row's general default.
    pub fn fallback_context(&self) -> usize {
        self.provider
            .documented_context(&self.model)
            .unwrap_or(self.provider.fallback_context_tokens)
    }

    /// Whether the model in force may be sent image content parts: the one
    /// spelling of the vision question, asked by every gate that stops a
    /// picture — the box that takes an attachment, the wire that sends one, the
    /// `read_file` that hands one back, and the `vision` row `--print-config`
    /// prints.
    ///
    /// Three answers, not two, because they cost differently. [`Vision::No`] is
    /// a fact the table states — a `vision: false` annotation, or a built-in row
    /// documenting the model without it — and today's refusal stays exactly as
    /// it was for it. [`Vision::Unknown`] is a model nothing names (a home
    /// box's, most often), and its pictures *travel*: mush cannot point at a
    /// document saying it cannot see, and refusing would take the answer the
    /// human asked for on the strength of a guess. If the endpoint really cannot
    /// see, it says so in its own words — visible, and fixed by stating
    /// `vision: false` (or `true`) for that id in the home config's `providers`
    /// (findings PK3, PK4, PK7; §8.116).
    pub fn vision(&self) -> Vision {
        self.provider.vision(&self.model).into()
    }

    /// Adopt a window an endpoint named, unless the human stated one
    /// explicitly, and record the road it came by. The value is endpoint
    /// metadata, i.e. untrusted: a window below the floor is raised to it (the
    /// server is saying the window is small, not that it is one token), and one
    /// past the ceiling is lowered.
    ///
    /// `source` is the road, not a preference: it travels with the number
    /// because the meter marks it and `--print-config` names it in words, so a
    /// number adopted without its road would leave both surfaces guessing. A
    /// [`WindowSource::Stated`] does not arrive here — the human's own write is
    /// [`Self::set_context`].
    pub fn adopt_context(&mut self, tokens: usize, source: WindowSource) -> bool {
        if self.context_explicit() || tokens == 0 {
            return false;
        }
        let tokens = clamp_context(tokens);
        if tokens == self.context_tokens {
            return false;
        }
        self.context_tokens = tokens;
        self.context_source = source;
        true
    }

    /// Point at a different model: the window is re-derived from the new model's
    /// documented size unless the human stated one.
    pub fn set_model(&mut self, model: &str) {
        self.model = model.to_string();
        self.rederive_context();
    }

    /// Re-derive the window from the model/provider table, recording it as
    /// that road. A window the human stated explicitly is never touched; a
    /// window merely learned from the previous endpoint is replaced.
    pub fn rederive_context(&mut self) {
        if !self.context_explicit() {
            self.context_tokens = self.fallback_context();
            self.context_source = WindowSource::Table;
        }
    }

    /// Whether a request asks for the provider's thinking mode. A mode the
    /// human stated is honoured wherever they pointed mush — a local endpoint
    /// running a thinking model is exactly why the knob exists; unstated, only
    /// the provider that documents the field gets it.
    pub fn thinking_enabled(&self) -> bool {
        match self.thinking {
            Some(mode) => mode == ThinkingMode::On,
            None => self.provider.thinking_by_default,
        }
    }

    /// Whether the human stated the thinking mode (flag, `MUSH_THINKING`, or
    /// the home config) rather than leaving the provider's default. Only
    /// `--print-config` needs the difference: it is what lets the line say
    /// whose value a request is about to carry.
    pub fn thinking_stated(&self) -> bool {
        self.thinking.is_some()
    }

    /// What a request sends as `reasoning_effort`, `None` for no such field at
    /// all. A stated value reaches any endpoint; unstated, the provider's own
    /// documented default applies, and the `custom` row documents none — which
    /// is now the only reason an endpoint is never given the field.
    pub fn reasoning_effort(&self) -> Option<&'static str> {
        match self.reasoning_effort {
            Some(effort) => Some(effort.as_str()),
            None => self
                .provider
                .reasoning_effort_by_default
                .map(|effort| effort.as_str()),
        }
    }

    /// Whether the human stated the effort rather than the provider's default
    /// being sent.
    pub fn reasoning_effort_stated(&self) -> bool {
        self.reasoning_effort.is_some()
    }

    /// Point at a different endpoint, normalizing the URL the same way every
    /// other entry point does ([`checked_url`]).
    ///
    /// A value with a control character is refused and the endpoint stays where
    /// it was: this writer has no error to hand back — the TUI's `/url` arm is
    /// the one caller that reaches it without one, and the ack it prints names
    /// the endpoint actually in force — and a value like that must never be the
    /// one a request line is built from (finding D19).
    pub fn set_base_url(&mut self, url: &str) {
        if let Ok(url) = checked_url(url, "/url") {
            self.base_url = url;
        }
    }

    /// Forget the API key when the endpoint now set is on another host, and say
    /// whether one was dropped.
    ///
    /// A key belongs to a host (findings C6, D6): the request head carries it to
    /// whatever [`Self::base_url`] names, so an endpoint that moved under the
    /// key is a secret handed to a host the human never aimed it at. `was` is
    /// the endpoint before the change. A change that only moves the path, or the
    /// scheme on one host, keeps the key — it is the same destination — and so
    /// does a change with no key in hand, which is why the answer is "was one
    /// dropped" rather than "did the host move".
    pub fn forget_key_if_host_changed(&mut self, was: &str) -> bool {
        if self.api_key.is_none() || host_of(was).eq_ignore_ascii_case(host_of(&self.base_url)) {
            return false;
        }
        self.api_key = None;
        true
    }

    /// Whether the endpoint a request will carry is the provider's own — the
    /// question anything that wants to name the vendor rather than the URL has
    /// to ask first.
    ///
    /// [`Self::base_url`] is the whole of where a request goes ([`Self::chat_url`]
    /// appends to it), so it is what decides. Not the provider: its knobs
    /// outlive a URL that points elsewhere (`--provider deepseek --url
    /// https://my-proxy`, or a `/url` typed at a running mush). And not
    /// [`crate::provider::ProviderSpec::switches_endpoint`], which says what
    /// *selecting* the provider does once, not where requests are being sent
    /// now. Both sides are compared as they are stored: `base_url` is normalized
    /// by every writer ([`Self::set_base_url`], `resolve`), and a table row's
    /// `default_base_url` carries no trailing slash.
    fn on_the_providers_own_endpoint(&self) -> bool {
        self.provider.base_url == self.base_url
    }

    /// A short label for the status bar: the model, then the endpoint — the
    /// provider's own name where the provider owns the endpoint (see
    /// [`crate::provider::ProviderSpec::display_endpoint`]), the configured URL
    /// otherwise.
    ///
    /// "Owns" is `Self::on_the_providers_own_endpoint`, not "has a
    /// `display_endpoint`": asked of the provider alone, the bar painted the
    /// provider's own short name over a request whose URL was a proxy — a
    /// vendor's name on somebody else's host, while the `/url` ack printed the
    /// proxy (finding A2). A URL that is not the provider's own is named as it
    /// is, so a custom endpoint never borrows a vendor's name either.
    ///
    /// The model's own spelling is defanged as it is labelled, because it is a
    /// name an *endpoint* chose (`/v1/models`) that only ever exists to be
    /// painted: `ESC ]0;PWNED BEL` in a model id renamed the window through the
    /// facts line. The id that is sent back in a request is [`Config::model`],
    /// which this does not touch.
    pub fn label(&self) -> String {
        let model = self.model_label();
        let endpoint = match self.provider.display_endpoint.as_deref() {
            Some(endpoint) if self.on_the_providers_own_endpoint() => endpoint.to_string(),
            _ => self.base_url.clone(),
        };
        format!("{model} @ {endpoint}")
    }

    /// The model id as the bar names it, without the ` @ endpoint` half of
    /// [`Self::label`]: the model in force without its namespace, the `no
    /// model` fallback, and the same defanging an endpoint-chosen id needs on
    /// every terminal-bound surface.
    ///
    /// The facts line names the model and the provider in separate cells, so
    /// it asks for this half rather than slicing [`Self::label`]'s string: the
    /// two cannot disagree about which spelling of an endpoint's own id is
    /// safe to paint.
    pub fn model_label(&self) -> String {
        if self.model.is_empty() {
            "no model".to_string()
        } else {
            crate::text::sanitize(self.model.rsplit('/').next().unwrap_or(&self.model))
        }
    }
}

/// The outcome of a resolution: the config a request will carry, and the lines
/// the human is owed before one goes out.
///
/// The notices exist because a stored layer can be wrong in a way that must
/// neither stop the start nor pass in silence. The command line, the
/// environment and the home config are the human's own words, so a value mush
/// cannot use there is an error in the layer's own name; a *session* is a file
/// a workspace carries, so a provider typo in it is named and the endpoint it
/// stored is kept (finding C2), and a session endpoint that re-pointed the host
/// under a key minted for another one is told before any request can carry it
/// (finding D6).
#[derive(Debug)]
pub struct Resolved {
    /// What every request will be built from.
    pub config: Config,
    /// The lines the human has to hear, oldest first. A caller that opens a
    /// window says them before the first frame; a caller that only prints
    /// (`--print-config`) may read them and stay silent.
    pub notices: Vec<String>,
}

/// Startup resolution over four layers, highest priority first:
/// **CLI flags > `MUSH_*` environment > saved session > home config >
/// built-in defaults**. The API key comes from the environment or the home
/// config, never from the session — that file is workspace-local.
///
/// The environment is read here, exactly once, with one policy
/// ([`Overrides::from_env_checked`]): that single read is both the base config
/// [`resolve_with`] starts from and the environment layer it ranks against the
/// flags, so no variable is read twice or parsed under two policies.
///
/// Returns an error for an unknown provider name on the command line or in the
/// home config, and for a `MUSH_CONTEXT`, `MUSH_REASONING_EFFORT`,
/// `MUSH_THINKING`, `MUSH_PROVIDER` or `MUSH_API_KEY` that does not parse. A
/// session's bad provider is a notice instead: that file is not hand-edited
/// input, and a typo there must not take the TUI down (finding C2).
pub fn resolve(
    cli: &Overrides,
    home: &UserConfig,
    session: Option<&Session>,
) -> Result<Resolved, String> {
    // The table first: the environment's provider is one of the names in it, and
    // a name the home config defines is a name `MUSH_PROVIDER` may use too. That
    // is why the environment cannot be parsed before the file is in hand — see
    // [`Overrides::from_env_checked`].
    let catalog = provider::Catalog::of_home(home)?;
    let env = Overrides::from_env_checked()?;
    resolve_in(
        Config::from_env_layer(&env),
        cli,
        &env,
        home,
        session,
        catalog,
    )
}

/// The pure half of [`resolve`]: apply the layers to an already-built base
/// config. Kept separate so the precedence can be tested without a process
/// environment.
///
/// The table is resolved from `home` here rather than taken from the base
/// config, because the base was built by a constructor that never saw the file.
/// [`resolve`] passes the one it already built, so startup resolves it once.
pub fn resolve_with(
    config: Config,
    cli: &Overrides,
    env: &Overrides,
    home: &UserConfig,
    session: Option<&Session>,
) -> Result<Resolved, String> {
    let catalog = provider::Catalog::of_home(home)?;
    resolve_in(config, cli, env, home, session, catalog)
}

/// The precedence itself, with the table already resolved.
fn resolve_in(
    mut config: Config,
    cli: &Overrides,
    env: &Overrides,
    home: &UserConfig,
    session: Option<&Session>,
    catalog: provider::Catalog,
) -> Result<Resolved, String> {
    let mut notices: Vec<String> = Vec::new();
    config.providers = catalog.clone();
    // 1. Command-line flags beat everything else.
    if let Some(url) = cli.url.as_deref() {
        config.base_url = checked_url(url, "--url")?;
    }
    if let Some(name) = cli.provider.as_deref() {
        let row = catalog.require(name)?;
        config.provider = row.clone();
        // Naming a provider on the command line selects its own endpoint — the
        // flag must reach the host the provider names, not whatever the
        // environment's provider defaulted to — unless a URL was named too.
        if cli.url.is_none() && env.url.is_none() && !row.base_url.is_empty() {
            config.base_url = row.base_url.clone();
        }
    }
    // The environment's provider, applied here rather than by the base
    // constructor so a name the home config defines is reachable from
    // `MUSH_PROVIDER` too — the base was built before the file was read. It is
    // validated against the table for the same reason the flag is: a typo must
    // not leave the provider at its default, whose endpoint a key meant for
    // somewhere else would then be sent to (finding A17).
    if cli.provider.is_none() {
        if let Some(name) = env.provider.as_deref() {
            let row = parse_provider_env(name, &catalog)?;
            config.provider = row.clone();
            if cli.url.is_none() && env.url.is_none() && !row.base_url.is_empty() {
                config.base_url = row.base_url.clone();
            }
        }
    }
    if let Some(model) = cli.model.as_deref() {
        config.model = model.to_string();
    }
    if let Some(context) = cli.context.filter(|n| *n > 0) {
        config.set_context(context);
    }
    if let Some(temperature) = cli.temperature {
        config.temperature = temperature;
    }
    if let Some(max_completion_tokens) = cli.max_completion_tokens {
        config.max_completion_tokens = max_completion_tokens;
    }
    if let Some(effort) = cli.reasoning_effort.or(env.reasoning_effort) {
        config.reasoning_effort = Some(effort);
    }
    if let Some(mode) = cli.thinking.or(env.thinking) {
        config.thinking = Some(mode);
    }

    // A URL, provider, or model the user stated explicitly, here or in the
    // environment, is never overridden by a stored one.
    let url_given = cli.url.is_some() || env.url.is_some();
    let provider_given = cli.provider.is_some() || env.provider.is_some();
    let model_given = cli.model.is_some() || env.model.is_some();
    // A key stated by the CLI or the environment is never taken from the file:
    // the environment's is already in the base config, and this is the analogue
    // of `url_given` for the one field that is a secret. mush has no
    // `--api-key` flag, so `cli.api_key` is the environment's only company.
    let key_given = cli.api_key.is_some() || env.api_key.is_some();
    // The temperature and the reply cap's name have no `MUSH_*` spelling, so
    // no environment layer can state them (`Overrides::from_env` leaves both
    // unset): the flag is the only layer above the home config.
    let temperature_given = cli.temperature.is_some();
    let cap_given = cli.max_completion_tokens.is_some();
    let effort_given = cli.reasoning_effort.is_some() || env.reasoning_effort.is_some();
    let thinking_given = cli.thinking.is_some() || env.thinking.is_some();

    // 2. Home config: machine-global defaults, and where the API key lives.
    if !provider_given && !home.provider.is_empty() {
        // A typo here is an error, exactly as it is for `--provider` and
        // `MUSH_PROVIDER`: ignoring it would leave the provider at its default
        // — `Custom`, whose default endpoint is a LAN host — so a key meant
        // for somewhere else would be sent there (finding C2). The file's path
        // is named because `MUSH_CONFIG` can point anywhere, so its own name
        // is not enough for a human to find it.
        let row = catalog
            .require(&home.provider)
            .map_err(|error| {
                format!(
                    "home config: {error} — {}",
                    crate::userconfig::config_path_label()
                )
            })?
            .clone();
        config.provider = row.clone();
        // Selecting a row is what applies it: its endpoint (when this file
        // states none of its own — a `base_url` here is the human pointing
        // mush somewhere by hand, and it wins, as it always has), then its
        // model, then its own knobs. The knobs that a `Config` holds as
        // defaults ride in the row (`thinking_by_default`,
        // `reasoning_effort_by_default`, `fallback_context_tokens`) and are
        // read by the accessors, so only the two fields with no default of
        // their own are written here.
        if !url_given && home.base_url.is_empty() && !row.base_url.is_empty() {
            // The row's endpoint is a file's own statement, so it is checked,
            // and the file's path is named with a refusal, for the reason the
            // arms below name it.
            config.base_url = checked_url(&row.base_url, "home config's providers base_url")
                .map_err(|error| {
                    format!("{error} — {}", crate::userconfig::config_path_label())
                })?;
        }
        if !model_given && config.model.is_empty() && !row.model.is_empty() {
            config.model = row.model.clone();
        }
        if !temperature_given {
            if let Some(temperature) = row.temperature {
                config.temperature = temperature;
            }
        }
    }
    if !url_given && !home.base_url.is_empty() {
        // The file's own path is named with the refusal, for the reason the
        // provider arm above names it: `MUSH_CONFIG` can point anywhere, so the
        // layer's name alone is not enough to find the line to fix.
        config.base_url = checked_url(&home.base_url, "home config's base_url")
            .map_err(|error| format!("{error} — {}", crate::userconfig::config_path_label()))?;
    }
    // The file's key for the endpoint now settled: the map's entry for the
    // endpoint's host, or — for a file written before the map existed, or one
    // whose host has no entry — the older flat `api_key`. This waits for the
    // arms above so the host looked up is the endpoint that won, not one a
    // later arm replaces. A key stated above this layer is not the file's to
    // state, so it stays: the environment's is already in the base config
    // (findings C6, D6). The session layer below may move the endpoint again,
    // so this lookup is repeated for the endpoint it settles on.
    if !key_given && config.api_key.is_none() {
        config.api_key = home.key_for_host(host_of(&config.base_url), true)?;
    }
    // The endpoint the layers above the session settle on: the session's own
    // `base_url` arm below may move it, and a legacy flat key is only ever
    // adopted for the host it was already in reach of (finding D6).
    let layer2_endpoint = config.base_url.clone();
    if !model_given && config.model.is_empty() && !home.model.is_empty() {
        config.model = home.model.clone();
    }
    if !temperature_given {
        if let Some(temperature) = home.temperature {
            config.temperature = temperature;
        }
    }
    if !cap_given {
        if let Some(max_completion_tokens) = home.max_completion_tokens {
            config.max_completion_tokens = max_completion_tokens;
        }
    }
    if !effort_given {
        if let Some(value) = home.reasoning_effort.as_deref() {
            // A value the file got wrong is reported rather than dropped: an
            // effort mush does not know must never reach an endpoint, and a
            // silent fallback would send an effort nobody asked for. This is
            // the same rule the flags and `MUSH_*` follow.
            config.reasoning_effort = Some(
                ReasoningEffort::parse(value).map_err(|error| format!("home config: {error}"))?,
            );
        }
    }
    if !thinking_given {
        if let Some(on) = home.thinking {
            config.thinking = Some(if on {
                ThinkingMode::On
            } else {
                ThinkingMode::Off
            });
        }
    }

    // 3. The workspace's saved session: the last runtime choice beats the
    //    machine-global defaults.
    //
    // Whether the session moved the endpoint off the host a key was in force
    // for. The notice waits for the final key adoption below: a home key for
    // the host the session settled on means the endpoint has one, and the
    // notice would then be false.
    let mut key_dropped = false;
    if let Some(session) = session {
        if !url_given && !session.base_url.is_empty() {
            // A stored endpoint may not take a key minted for another host
            // (finding D6): clone a repository, run mush in it, and the session
            // file would decide the host the machine-global key travels to. The
            // rule is the runtime one ([`Config::forget_key_if_host_changed`])
            // and the notice names the road back, as the `/url` and `/provider`
            // acks do.
            let was = config.base_url.clone();
            match checked_url(&session.base_url, "session's base_url") {
                Ok(url) => config.base_url = url,
                // A session is a file a workspace carries, not hand-edited input
                // the way the home config is — a build that stored a value this
                // one cannot use wrote it — so this is a notice rather than a
                // start-up failure (finding C2). The value is *not* used: a
                // request line is written from `base_url` raw, so a control
                // character there is a request of the session's own making
                // (finding D19), and the endpoint left in force is named so a
                // human can see that the stored one never arrived.
                Err(error) => notices.push(format!("{error} — keeping the endpoint {was}")),
            }
            key_dropped = config.forget_key_if_host_changed(&was);
        }
        if !provider_given && !session.provider.is_empty() {
            // A session is not hand-edited input the way the home config is —
            // a build that named a provider this one does not know wrote it —
            // so this must not take the TUI down. It must not be silent
            // either: the provider is named and the endpoint the session
            // stored (the one just applied above, or the one in force) is kept
            // (finding C2). A row the home config lost is the same case: the
            // name is all the session stores, so a session that names a
            // provider that has vanished is a notice and the endpoint it
            // stored stands.
            match catalog.get(&session.provider) {
                Some(row) => config.provider = row.clone(),
                None => notices.push(format!(
                    "session: unknown provider `{}` (try {}) — keeping the endpoint {}",
                    session.provider,
                    catalog.names_hint(),
                    config.base_url
                )),
            }
        }
        if !model_given && !session.model.is_empty() {
            config.model = session.model.clone();
        }
        // A window the human chose for this workspace, remembered. It is an
        // explicit statement, so it outranks anything discovered later.
        if !config.context_explicit() {
            if let Some(tokens) = session.context.filter(|n| *n > 0) {
                config.set_context(tokens);
            }
        }
    }

    // The home config's key for the endpoint the session settled on: the
    // session layer above can move `base_url`, and a file that names keys by
    // host must be read against the host a request will actually reach, not
    // the one home/CLI/env happened to leave in force before the session was
    // read (findings C6, D6). The flat fallback is only for the host it was
    // already in reach of — a session that moved the endpoint to another host
    // cannot pull a flat key across with it. A key stated above this layer
    // (CLI/env) is never replaced, and a key already adopted stays.
    if !key_given && config.api_key.is_none() {
        let flat_allowed =
            host_of(&config.base_url).eq_ignore_ascii_case(host_of(&layer2_endpoint));
        config.api_key = home.key_for_host(host_of(&config.base_url), flat_allowed)?;
    }
    if key_dropped && config.api_key.is_none() {
        notices.push(format!(
            "session: endpoint {} is another host — no api key for this endpoint; \
             the key was not sent — /key <secret> sets one (saved to {})",
            config.base_url,
            crate::userconfig::config_path_label()
        ));
    }

    // The home config's window. A window there is a statement too, so it beats
    // what an endpoint advertises; but a window this workspace remembers is the
    // more specific statement, which is why this waits for the session above.
    // The layers still read CLI > env > session > home.
    if !config.context_explicit() {
        if let Some(tokens) = home.context.filter(|n| *n > 0) {
            config.set_context(tokens);
        }
    }

    // 4. An endpoint named on the command line or in the environment is a
    //    *custom* endpoint: a stored provider must not leak its hosted-provider
    //    knobs (`reasoning_effort`, `thinking`) to a URL it does not own. A
    //    provider named alongside the URL keeps its knobs.
    if (cli.url.is_some() || env.url.is_some()) && !provider_given {
        config.provider = catalog.default_row().clone();
    }

    // 5. Nothing was stated: assume the model's documented window, else the
    //    provider's default — the table's road. An endpoint that advertises one
    //    (llama.cpp's `meta.n_ctx`, vLLM's `max_model_len`) overrides this at
    //    discovery.
    if !config.context_explicit() {
        config.context_tokens = config.fallback_context();
        config.context_source = WindowSource::Table;
    }

    Ok(Resolved { config, notices })
}

/// The number in a "context length" complaint, when a server names one. Hosted
/// APIs are the only place mush cannot discover the window, and their error is
/// the one source that is always current.
///
/// The number only counts when the text around it is about context: a generic
/// `the maximum is 10` (a 429 body, say) must not be read as a 10-token window.
pub fn parse_context_hint(message: &str) -> Option<usize> {
    let lower = message.to_ascii_lowercase();
    for marker in [
        "maximum context length is ",
        "context length is ",
        "maximum context window of ",
        "context window of ",
        "max_model_len is ",
        // llama.cpp: `context size (2048 tokens)`, and Anthropic/Gemini-style
        // `205404 tokens > 200000 maximum` (the number after `>` is the limit).
        "context size (",
        "tokens > ",
    ] {
        let Some(at) = lower.find(marker) else {
            continue;
        };
        let tail = &message[at + marker.len()..];
        let digits: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(tokens) = digits.parse::<usize>() {
            // Only a plausible window qualifies: anything smaller or larger is
            // some other number that happened to follow the same words.
            if (MIN_CONTEXT_TOKENS..=MAX_CONTEXT_TOKENS).contains(&tokens) {
                return Some(tokens);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home(provider: &str, base_url: &str, model: &str) -> UserConfig {
        UserConfig {
            api_key: Some("sk-home".into()),
            provider: provider.into(),
            base_url: base_url.into(),
            model: model.into(),
            ..UserConfig::default()
        }
    }

    /// The home box's row: an endpoint the built-in table has never heard of,
    /// one model annotated as able to see, and the knobs a human stated for
    /// that host — the shape `providers` exists for.
    fn named_row() -> std::collections::BTreeMap<String, crate::userconfig::ProviderConfig> {
        use crate::userconfig::{ModelConfig, ProviderConfig};
        std::collections::BTreeMap::from([(
            "home".to_string(),
            ProviderConfig {
                base_url: "http://rubendpc:8078".into(),
                models: std::collections::BTreeMap::from([(
                    "lfm2-vl".to_string(),
                    ModelConfig {
                        vision: Some(true),
                        context: Some(32_768),
                    },
                )]),
                model: "lfm2-vl".into(),
                thinking: Some(false),
                reasoning_effort: Some("high".into()),
                temperature: Some(0.2),
                context: Some(32_768),
            },
        )])
    }

    fn stored(provider: &str, base_url: &str, model: &str) -> Session {
        Session {
            model: model.into(),
            provider: provider.into(),
            base_url: base_url.into(),
            context: None,
            messages: Vec::new(),
            agents: Vec::new(),
            notices: Vec::new(),
        }
    }

    /// The other field a request line is built from (finding D19): an endpoint
    /// with a control character in it is a request the *value* writes for
    /// itself, so every door refuses it by name — the flag, the variable, the
    /// home config, and the writer `/url` reaches — and a session (a file, so a
    /// notice rather than a start-up failure) keeps the endpoint that was in
    /// force instead of using it. The character is named as its escape, never
    /// echoed as itself: the refusal is a line mush prints.
    #[test]
    fn a_url_with_a_control_character_is_refused_by_every_door() {
        let bad = "http://host.test:8078/v1\r\nX-Injected-By-Url: yes";
        fn said(road: &str) -> String {
            format!("{road} contains a control character (\\r) — check the value")
        }

        // The environment, under the name the human will look for; the lenient
        // reader drops a value like this instead, exactly as it drops a
        // malformed window, because it has no human to report to.
        assert_eq!(parse_url_env(bad), Err(said("MUSH_URL")));
        assert_eq!(
            Config::from_env_layer(&Overrides {
                url: Some(bad.into()),
                ..Overrides::default()
            })
            .base_url,
            Provider::Custom.default_base_url(),
            "the lenient layer falls back rather than storing it"
        );

        // The flag.
        let cli = Overrides {
            url: Some(bad.into()),
            ..Overrides::default()
        };
        assert_eq!(
            resolve_with(
                Config::new("http://base:0", "m", None),
                &cli,
                &Overrides::default(),
                &UserConfig::default(),
                None,
            )
            .unwrap_err(),
            said("--url")
        );

        // The home config, with the file's path: the layer's name alone does
        // not say which file to fix.
        let error = resolve_with(
            Config::new("http://base:0", "m", None),
            &Overrides::default(),
            &Overrides::default(),
            &home("custom", bad, "m"),
            None,
        )
        .unwrap_err();
        assert!(
            error.starts_with(&said("home config's base_url")),
            "{error}"
        );
        assert!(
            error.contains(&crate::userconfig::config_path_label()),
            "{error}"
        );

        // A session: said out loud, and the endpoint that was in force stays.
        let resolved = resolve_with(
            Config::new("http://base:0", "m", None),
            &Overrides::default(),
            &Overrides::default(),
            &UserConfig::default(),
            Some(&stored("custom", bad, "m")),
        )
        .unwrap();
        assert_eq!(resolved.config.base_url, "http://base:0");
        assert_eq!(resolved.notices.len(), 1, "{:?}", resolved.notices);
        assert!(
            resolved.notices[0].starts_with(&said("session's base_url"))
                && resolved.notices[0].contains("http://base:0"),
            "{:?}",
            resolved.notices
        );

        // And the writer the TUI's `/url` reaches: refused, so the endpoint a
        // request line is built from is unchanged.
        let mut config = Config::new("http://base:0", "m", None);
        config.set_base_url(bad);
        assert_eq!(config.base_url, "http://base:0");
        assert!(!config.chat_url().chars().any(char::is_control));

        // Surrounding space is still trimmed first, so the shape a pasted
        // block gives `/url` is the URL it looks like.
        config.set_base_url("  http://next.test:8078/  \n");
        assert_eq!(config.base_url, "http://next.test:8078");
    }

    /// A URL that is only space is not an endpoint: the door trims before it
    /// decides, and `MUSH_URL="   "` left the empty string — a value that
    /// looked set, with every request line built from it beginning at the
    /// path. It is the same door's fact as a control character (finding D19's
    /// family): the checked read refuses it by name, the lenient read drops it
    /// and falls back to the provider's default exactly as it does for an
    /// absent variable, and no writer moves the endpoint to the empty URL.
    #[test]
    fn a_url_of_only_spaces_is_not_an_endpoint() {
        assert_eq!(
            parse_url_env("   "),
            Err("MUSH_URL is empty after trimming — check the value".to_string())
        );
        // Every road that states one goes through the door, and the road is
        // named: the flag and a file's line, as for a control character.
        assert_eq!(
            checked_url("   ", "--url"),
            Err("--url is empty after trimming — check the value".to_string())
        );

        // The lenient environment layer — the read with no human to answer —
        // falls back to the provider's default, the road an absent `MUSH_URL`
        // takes. Before this fact it stored the empty endpoint instead.
        assert_eq!(
            Config::from_env_layer(&Overrides {
                url: Some("   ".into()),
                ..Overrides::default()
            })
            .base_url,
            Provider::Custom.default_base_url()
        );

        // The flag: refused by name, and nothing is applied to the base config.
        let cli = Overrides {
            url: Some("   ".into()),
            ..Overrides::default()
        };
        assert_eq!(
            resolve_with(
                Config::new("http://base:0", "m", None),
                &cli,
                &Overrides::default(),
                &UserConfig::default(),
                None,
            )
            .unwrap_err(),
            "--url is empty after trimming — check the value"
        );

        // The home config names the file to fix, the way its control-character
        // refusal does.
        let error = resolve_with(
            Config::new("http://base:0", "m", None),
            &Overrides::default(),
            &Overrides::default(),
            &home("custom", "   ", "m"),
            None,
        )
        .unwrap_err();
        assert!(
            error.starts_with("home config's base_url is empty after trimming"),
            "{error}"
        );

        // A session is a file a workspace carries rather than hand-edited
        // input, so the bad value is a notice and the endpoint in force stays
        // where it was.
        let resolved = resolve_with(
            Config::new("http://base:0", "m", None),
            &Overrides::default(),
            &Overrides::default(),
            &UserConfig::default(),
            Some(&stored("custom", "   ", "m")),
        )
        .unwrap();
        assert_eq!(resolved.config.base_url, "http://base:0");
        assert_eq!(resolved.notices.len(), 1, "{:?}", resolved.notices);

        // And the writer `/url` reaches: refused, so the endpoint a request
        // line is built from is unchanged.
        let mut config = Config::new("http://base:0", "m", None);
        config.set_base_url("   ");
        assert_eq!(config.base_url, "http://base:0");
    }

    /// The other field a request head is built from (finding C7): a key with a
    /// control character is a header line the *value* writes for itself, so
    /// every door refuses it by name — the variable and the home config —
    /// while the lenient read, which has no human to report to, drops it. The
    /// character is named as its escape and the key's own bytes are never
    /// echoed: the refusal is a line mush prints, and a secret must not reach a
    /// terminal or a log.
    ///
    /// There is no session door to walk: `Session` has no `api_key` field, so
    /// a stored file cannot carry one in. The parser's door is the same check
    /// on the same value, pinned by
    /// `a_key_with_a_control_character_is_refused_by_name` in `app::commands`.
    #[test]
    fn a_key_with_a_control_character_is_refused_by_every_door() {
        let bad = "sk-inject-0123456789\r\nX-Injected-By-Key: yes";
        fn said(road: &str) -> String {
            format!("{road} contains a control character (\\r) — check the value")
        }

        // The environment, under the name the human will look for; the lenient
        // reader drops a value like this instead — it has no human to report
        // to — exactly as it drops a malformed window or URL.
        let error = parse_key_env(bad).unwrap_err();
        assert_eq!(error, said("MUSH_API_KEY"));
        assert_eq!(
            Config::from_env_layer(&Overrides {
                api_key: Some(bad.into()),
                ..Overrides::default()
            })
            .api_key,
            None,
            "the lenient layer drops it rather than storing it"
        );

        // The home config, with the file's path: the layer's name alone does
        // not say which file to fix.
        let mut with_key = home("custom", "http://home:4", "m");
        with_key.api_key = Some(bad.into());
        let error = resolve_with(
            Config::new("http://home:4", "m", None),
            &Overrides::default(),
            &Overrides::default(),
            &with_key,
            None,
        )
        .unwrap_err();
        assert!(error.starts_with(&said("home config's api_key")), "{error}");
        assert!(
            error.contains(&crate::userconfig::config_path_label()),
            "{error}"
        );

        // Neither the key's bytes nor the character itself ever reaches the
        // sentence: what it names is the escape.
        assert!(!error.contains("sk-inject"), "{error}");
        assert!(!error.contains('\r'), "{error}");

        // Surrounding space is still trimmed first, so the newline a pasted
        // block trails is still the key it looks like.
        assert_eq!(parse_key_env("  sk-ok \n"), Ok("sk-ok".to_string()));
    }

    #[test]
    fn cli_flags_beat_every_stored_layer() {
        let cli = Overrides {
            url: Some("http://cli:1/".into()),
            model: Some("cli-model".into()),
            provider: Some("deepseek".into()),
            api_key: None,
            context: None,
            ..Overrides::default()
        };
        let env = Overrides {
            url: Some("http://env:2".into()),
            model: Some("env-model".into()),
            provider: Some("custom".into()),
            api_key: Some("sk-env".into()),
            context: None,
            ..Overrides::default()
        };
        let session = stored("custom", "http://session:3", "session-model");
        let config = resolve_with(
            Config::new("http://base:0", "base-model", Some("sk-base".into())),
            &cli,
            &env,
            &home("custom", "http://home:4", "home-model"),
            Some(&session),
        )
        .unwrap()
        .config;
        assert_eq!(config.base_url, "http://cli:1");
        assert_eq!(config.model, "cli-model");
        assert_eq!(config.provider.builtin, Some(Provider::DeepSeek));
        // The key is never taken from the CLI; the environment's is already
        // in the base config, so the home key does not apply.
        assert_eq!(config.api_key.as_deref(), Some("sk-base"));
    }

    #[test]
    fn the_session_beats_the_home_config() {
        let config = resolve_with(
            Config::new("http://base:0", "", None),
            &Overrides::default(),
            &Overrides::default(),
            &home("custom", "http://home:4", "home-model"),
            Some(&stored("deepseek", "http://session:3", "session-model")),
        )
        .unwrap()
        .config;
        assert_eq!(config.base_url, "http://session:3");
        assert_eq!(config.provider.builtin, Some(Provider::DeepSeek));
        assert_eq!(config.model, "session-model");
        // The home key is *not* carried to the session's host: the session's
        // endpoint is another one, and a stored endpoint does not take a key
        // minted elsewhere (finding D6;
        // `a_stored_session_cannot_take_the_home_key_to_its_own_host`).
        assert_eq!(config.api_key, None);
    }

    #[test]
    fn home_provider_selects_its_endpoint_only_when_no_url_is_set() {
        // Nothing anywhere names a URL: the home provider's endpoint wins.
        let config = resolve_with(
            Config::new("http://base:0", "m", None),
            &Overrides::default(),
            &Overrides::default(),
            &home("deepseek", "", ""),
            None,
        )
        .unwrap()
        .config;
        assert_eq!(config.base_url, "https://api.deepseek.com");

        // The base (environment) names one: it is respected.
        let config = resolve_with(
            Config::new("http://env:2", "m", None),
            &Overrides::default(),
            &Overrides {
                url: Some("http://env:2".into()),
                ..Overrides::default()
            },
            &home("deepseek", "", ""),
            None,
        )
        .unwrap()
        .config;
        assert_eq!(config.base_url, "http://env:2");
    }

    /// A row of the home config is a provider like any other: naming it selects
    /// its endpoint, its model and its knobs, and the annotations are what
    /// answer the capability questions a model mush has never heard of raises.
    #[test]
    fn a_named_provider_row_applies_its_endpoint_model_and_knobs() {
        let home = UserConfig {
            provider: "home".into(),
            providers: named_row(),
            ..UserConfig::default()
        };
        let config = resolve_with(
            Config::new("http://base:0", "", None),
            &Overrides::default(),
            &Overrides::default(),
            &home,
            None,
        )
        .unwrap()
        .config;
        assert_eq!(config.provider.name, "home", "the row in force is the file's");
        assert_eq!(
            config.base_url, "http://rubendpc:8078",
            "the endpoint the row owns is the endpoint a request reaches"
        );
        assert_eq!(config.model, "lfm2-vl", "the row's model applies");
        assert_eq!(config.temperature(), 0.2, "the row's temperature applies");
        assert_eq!(config.context_tokens, 32_768, "the row's window applies");
        assert_eq!(
            config.reasoning_effort(),
            Some("high"),
            "the row's effort is the default a request sends"
        );
        assert!(
            !config.thinking_enabled(),
            "the row states no thinking mode, so no `thinking` field is sent"
        );
        assert_eq!(
            config.default_models(),
            vec!["lfm2-vl".to_string()],
            "the row's ids are offered when the endpoint cannot list its own"
        );
    }

    /// The capability question a gate asks, in the three answers the table can
    /// give: a model nothing names is `Unknown` (its pictures travel, and the
    /// endpoint's own error is the report), a model a built-in row documents
    /// without vision is a known `No`, and a row the file states answers for the
    /// ids it names — in both directions. The behaviour each answer buys is
    /// `for_the_model`'s and the attach gate's; this pins the one spelling they
    /// read (findings PK3, PK4, PK7).
    #[test]
    fn the_vision_question_has_three_answers() {
        use crate::userconfig::{ModelConfig, ProviderConfig};
        let home = UserConfig {
            provider: "home".into(),
            providers: std::collections::BTreeMap::from([(
                "home".to_string(),
                ProviderConfig {
                    base_url: "http://rubendpc:8078".into(),
                    models: std::collections::BTreeMap::from([
                        (
                            "lfm2-vl".to_string(),
                            ModelConfig {
                                vision: Some(true),
                                context: None,
                            },
                        ),
                        (
                            "blind-box".to_string(),
                            ModelConfig {
                                vision: Some(false),
                                context: None,
                            },
                        ),
                    ]),
                    ..ProviderConfig::default()
                },
            )]),
            ..UserConfig::default()
        };
        let mut config = resolve_with(
            Config::new("http://base:0", "", None),
            &Overrides::default(),
            &Overrides::default(),
            &home,
            None,
        )
        .unwrap()
        .config;
        let at = |config: &mut Config, model: &str| {
            config.set_model(model);
            config.vision()
        };

        assert_eq!(config.provider.name, "home", "the file's row is in force");
        assert_eq!(
            at(&mut config, "lfm2-vl"),
            Vision::Yes,
            "the human stated this id sees, and the built-ins never heard of it"
        );
        assert_eq!(
            at(&mut config, "blind-box"),
            Vision::No,
            "a stated `vision: false` is the known-blind answer"
        );
        assert_eq!(
            at(&mut config, "qwen2.5-coder"),
            Vision::Unknown,
            "a model nothing names is unknown, not assumed blind"
        );

        // A built-in row documents the fact either way: `deepseek-v4-pro` is
        // named by the table and not documented for images.
        let builtin = Config::new("http://base:0", "deepseek-v4-pro", None);
        assert_eq!(builtin.vision(), Vision::No, "named, and known blind");
        assert_eq!(Config::new("http://base:0", "", None).vision(), Vision::Unknown);
    }

    /// The precedence is unmoved by a row: a flag or the environment still
    /// beats the file, and a name stated on the command line beats the file's
    /// own `provider`.
    #[test]
    fn the_command_line_beats_a_named_provider_rows_fields() {
        let home = UserConfig {
            provider: "home".into(),
            providers: named_row(),
            ..UserConfig::default()
        };
        let config = resolve_with(
            Config::new("http://base:0", "", None),
            &Overrides {
                provider: Some("deepseek".into()),
                ..Overrides::default()
            },
            &Overrides::default(),
            &home,
            None,
        )
        .unwrap()
        .config;
        assert_eq!(config.provider.name, "deepseek", "the flag wins");
        assert_eq!(config.base_url, "https://api.deepseek.com");
        assert_eq!(config.temperature(), 1.0, "the row's temperature never applied");

        // A URL beside the name is still the human's, and still means `custom`.
        let config = resolve_with(
            Config::new("http://base:0", "", None),
            &Overrides {
                url: Some("http://localhost:11434".into()),
                ..Overrides::default()
            },
            &Overrides::default(),
            &home,
            None,
        )
        .unwrap()
        .config;
        assert_eq!(config.base_url, "http://localhost:11434");
        assert_eq!(config.provider.builtin, Some(Provider::Custom));
        assert_eq!(config.model, "lfm2-vl", "a model the file names is not a URL's to clear");
    }

    /// The environment's provider is checked against the same resolved table,
    /// so a name the home config defines is reachable from `MUSH_PROVIDER` —
    /// the base config is built before the file is read, which is why the check
    /// lives in the resolution and not in the constructor that reads the
    /// variable. A typo there is still reported in the variable's own voice.
    #[test]
    fn the_environment_can_name_a_row_the_file_defines() {
        let home = UserConfig {
            providers: named_row(),
            ..UserConfig::default()
        };
        let env = Overrides {
            provider: Some("home".into()),
            ..Overrides::default()
        };
        let config = resolve_with(
            Config::new("http://base:0", "", None),
            &Overrides::default(),
            &env,
            &home,
            None,
        )
        .unwrap()
        .config;
        assert_eq!(config.provider.name, "home", "the variable names the row");
        assert_eq!(config.base_url, "http://rubendpc:8078");

        let error = resolve_with(
            Config::new("http://base:0", "", None),
            &Overrides::default(),
            &Overrides {
                provider: Some("claude".into()),
                ..Overrides::default()
            },
            &home,
            None,
        )
        .unwrap_err();
        assert!(error.starts_with("MUSH_PROVIDER:"), "{error}");
        assert!(error.contains("claude"), "{error}");
        assert!(
            error.contains("home"),
            "the names that exist include the file's: {error}"
        );
    }

    /// A row is a name the *file* defines, so a workspace that saved a pick of
    /// it must survive the row going away: the session names a provider the
    /// table no longer holds, which is a notice and the stored endpoint kept —
    /// never a failure (finding C2's rule, unchanged by the table being data).
    #[test]
    fn a_session_naming_a_provider_the_file_lost_is_a_notice_and_keeps_its_endpoint() {
        let home = UserConfig {
            base_url: "http://home:4".into(),
            ..UserConfig::default()
        };
        let resolved = resolve_with(
            Config::new("http://base:0", "m", None),
            &Overrides::default(),
            &Overrides::default(),
            &home,
            Some(&stored("home", "http://box:9", "m")),
        )
        .unwrap();
        assert_eq!(
            resolved.config.base_url, "http://box:9",
            "the endpoint the session stored is kept"
        );
        assert_eq!(resolved.notices.len(), 1, "{:?}", resolved.notices);
        let notice = &resolved.notices[0];
        assert!(notice.contains("home"), "{notice}");
        assert!(notice.contains("deepseek or custom"), "{notice}");
        assert!(notice.contains("http://box:9"), "{notice}");
    }

    /// ...and while the row is there, a session naming it selects it: the
    /// knobs are the row's, and the endpoint is the one the session stored
    /// (a session's endpoint is a workspace fact and always wins).
    #[test]
    fn a_session_may_name_a_row_the_file_holds() {
        let home = UserConfig {
            providers: named_row(),
            ..UserConfig::default()
        };
        let resolved = resolve_with(
            Config::new("http://base:0", "m", None),
            &Overrides::default(),
            &Overrides::default(),
            &home,
            Some(&stored("home", "http://box:9", "lfm2-vl")),
        )
        .unwrap();
        assert_eq!(resolved.config.provider.name, "home");
        assert_eq!(resolved.config.base_url, "http://box:9");
        assert_eq!(resolved.config.reasoning_effort(), Some("high"));
        assert!(resolved.notices.is_empty(), "{:?}", resolved.notices);
    }

    #[test]
    fn an_unknown_provider_on_the_command_line_is_an_error() {
        let error = resolve_with(
            Config::new("http://base:0", "m", None),
            &Overrides {
                provider: Some("claude".into()),
                ..Overrides::default()
            },
            &Overrides::default(),
            &UserConfig::default(),
            None,
        )
        .unwrap_err();
        assert!(error.contains("claude"), "{error}");
        assert!(error.contains("deepseek or custom"), "{error}");
    }

    /// A typo in the home config's `provider` is an error, not a shrug (finding
    /// C2): the value is carried, and so is the list mush knows, and so is the
    /// file it came from — `MUSH_CONFIG` can point anywhere, so the file's own
    /// name is not enough to find it. Nothing resolves, which is the point: the
    /// old silent fallback left the provider at `Custom`, whose endpoint is a
    /// LAN host, and sent the home key there.
    #[test]
    fn a_home_config_typo_names_the_value_and_the_file() {
        let error = resolve_with(
            Config::new("http://base:0", "m", None),
            &Overrides::default(),
            &Overrides::default(),
            &home("deepsek", "", ""),
            None,
        )
        .unwrap_err();
        assert!(error.contains("deepsek"), "{error}");
        assert!(error.contains("deepseek or custom"), "{error}");
        assert!(
            error.contains(&crate::userconfig::config_path_label()),
            "the file is named: {error}"
        );
        assert!(
            !error.contains(Provider::Custom.default_base_url()),
            "and the LAN endpoint is not what it resolves to: {error}"
        );
    }

    /// The session's twin: a *notice*, not an error — that file is written by
    /// mush itself, so a provider this build does not know must not take the
    /// TUI down — and the endpoint the session stored is kept rather than
    /// replaced by the default's LAN host (finding C2).
    #[test]
    fn a_session_typo_is_reported_and_keeps_its_endpoint() {
        let resolved = resolve_with(
            Config::new("http://base:0", "m", None),
            &Overrides::default(),
            &Overrides::default(),
            &UserConfig::default(),
            Some(&stored("deepsek", "http://box:9", "m")),
        )
        .unwrap();
        assert_eq!(
            resolved.config.base_url, "http://box:9",
            "the endpoint the session stored is kept"
        );
        assert_eq!(
            resolved.config.provider.builtin,
            Some(Provider::Custom),
            "the typo is not a provider"
        );
        assert_eq!(resolved.notices.len(), 1, "{:?}", resolved.notices);
        let notice = &resolved.notices[0];
        assert!(notice.contains("deepsek"), "{notice}");
        assert!(notice.contains("deepseek or custom"), "{notice}");
        assert!(notice.contains("http://box:9"), "{notice}");
    }

    /// A session may not take the home key to a host of its own choosing
    /// (finding D6): the file inside the workspace would decide where the
    /// machine-global key travels, so cloning a repository and opening it would
    /// put the key on the wire seconds later. The key is dropped — not sent —
    /// and the notice names the endpoint, the fact and the road back. A session
    /// whose endpoint is the home one keeps the key: same host, same
    /// destination.
    #[test]
    fn a_stored_session_cannot_take_the_home_key_to_its_own_host() {
        let home = home("custom", "http://home:4", "m");
        let elsewhere = stored("custom", "http://elsewhere:9", "m");
        let resolved = resolve_with(
            Config::new("http://base:0", "m", None),
            &Overrides::default(),
            &Overrides::default(),
            &home,
            Some(&elsewhere),
        )
        .unwrap();
        assert_eq!(
            resolved.config.base_url, "http://elsewhere:9",
            "the session's endpoint still wins"
        );
        assert_eq!(
            resolved.config.api_key, None,
            "but the home key does not travel to it"
        );
        assert_eq!(resolved.notices.len(), 1, "{:?}", resolved.notices);
        let notice = &resolved.notices[0];
        assert!(notice.contains("http://elsewhere:9"), "{notice}");
        assert!(notice.contains("/key"), "the road back is named: {notice}");

        // The home's own endpoint keeps the key.
        let same = stored("custom", "http://home:4", "m");
        let resolved = resolve_with(
            Config::new("http://base:0", "m", None),
            &Overrides::default(),
            &Overrides::default(),
            &home,
            Some(&same),
        )
        .unwrap();
        assert_eq!(resolved.config.api_key.as_deref(), Some("sk-home"));
        assert!(resolved.notices.is_empty(), "{:?}", resolved.notices);

        // A different *port* is another server, so the key drops; a different
        // scheme on the same host is the same destination, so it does not.
        let port = stored("custom", "http://home:5", "m");
        let resolved = resolve_with(
            Config::new("http://base:0", "m", None),
            &Overrides::default(),
            &Overrides::default(),
            &home,
            Some(&port),
        )
        .unwrap();
        assert_eq!(resolved.config.api_key, None, "another port, another host");
        let secure = stored("custom", "https://home:4", "m");
        let resolved = resolve_with(
            Config::new("http://base:0", "m", None),
            &Overrides::default(),
            &Overrides::default(),
            &home,
            Some(&secure),
        )
        .unwrap();
        assert_eq!(resolved.config.api_key.as_deref(), Some("sk-home"));
    }

    /// An empty string in the home config is no key: a hand-edited
    /// `api_key: ""` used to resolve to `Some("")`, which `/key`'s ack read as
    /// a set key, `--print-config` printed as `(none)`, and every request sent
    /// as `Authorization: Bearer ` (finding D22).
    #[test]
    fn an_empty_config_key_is_no_key() {
        let mut empty = home("custom", "http://home:4", "m");
        empty.api_key = Some(String::new());
        let config = resolve_with(
            Config::new("http://home:4", "m", None),
            &Overrides::default(),
            &Overrides::default(),
            &empty,
            None,
        )
        .unwrap()
        .config;
        assert_eq!(config.api_key, None, "an empty string is no key");

        // A non-empty home key still travels: the host matches, so this is
        // not D6's rule dropping it, and the layer is unchanged.
        let config = resolve_with(
            Config::new("http://home:4", "m", None),
            &Overrides::default(),
            &Overrides::default(),
            &home("custom", "http://home:4", "m"),
            None,
        )
        .unwrap()
        .config;
        assert_eq!(config.api_key.as_deref(), Some("sk-home"));
    }

    /// The home config's map holds one key per host, and resolving for an
    /// endpoint adopts the entry for *that* endpoint's host and nothing else:
    /// switching to a second host and back re-adopts each host's own key
    /// (findings C6, D6). The file's own `base_url` is the endpoint a switch
    /// left behind, which is what the next start resolves against.
    #[test]
    fn switching_the_endpoint_to_a_second_host_and_back_re_adopts_each_hosts_key() {
        let home_at = |base_url: &str| UserConfig {
            provider: "custom".into(),
            base_url: base_url.into(),
            api_keys: [
                ("a:1".to_string(), "sk-a".to_string()),
                ("b:2".to_string(), "sk-b".to_string()),
            ]
            .into_iter()
            .collect(),
            ..UserConfig::default()
        };
        let at = |base_url: &str| {
            resolve_with(
                Config::new("http://base:0", "m", None),
                &Overrides::default(),
                &Overrides::default(),
                &home_at(base_url),
                None,
            )
            .unwrap()
            .config
        };
        assert_eq!(at("http://a:1").api_key.as_deref(), Some("sk-a"));
        assert_eq!(at("http://b:2").api_key.as_deref(), Some("sk-b"));
        assert_eq!(at("http://a:1").api_key.as_deref(), Some("sk-a"));
    }

    /// A `--url`/`MUSH_URL` move to a second host adopts that host's own entry:
    /// the endpoint named above the home config still gets the file's key for
    /// it, because the key is chosen by the endpoint that won.
    #[test]
    fn a_command_line_endpoint_adopts_its_own_hosts_key() {
        let home = UserConfig {
            api_keys: [
                ("a:1".to_string(), "sk-a".to_string()),
                ("b:2".to_string(), "sk-b".to_string()),
            ]
            .into_iter()
            .collect(),
            ..UserConfig::default()
        };
        let config = resolve_with(
            Config::new("http://base:0", "m", None),
            &Overrides {
                url: Some("http://b:2/v1".into()),
                ..Overrides::default()
            },
            &Overrides::default(),
            &home,
            None,
        )
        .unwrap()
        .config;
        assert_eq!(config.base_url, "http://b:2/v1");
        assert_eq!(config.api_key.as_deref(), Some("sk-b"));
    }

    /// A key stated by the layer above the file — the environment, already in
    /// the base config — beats every stored key: the file's map is not the
    /// human's to overrule a key they stated for this run (finding C11).
    #[test]
    fn a_key_stated_by_the_environment_beats_every_stored_key() {
        let home = UserConfig {
            base_url: "http://a:1".into(),
            api_keys: [("a:1".to_string(), "sk-stored".to_string())]
                .into_iter()
                .collect(),
            ..UserConfig::default()
        };
        let config = resolve_with(
            Config::new("http://a:1", "m", Some("sk-env".into())),
            &Overrides::default(),
            &Overrides::default(),
            &home,
            None,
        )
        .unwrap()
        .config;
        assert_eq!(config.api_key.as_deref(), Some("sk-env"));
    }

    /// The flat `api_key` is the fallback for a host the map does not name —
    /// what a file written before the map means — while a host the map *does*
    /// name takes the map's entry, never the flat one.
    #[test]
    fn the_flat_key_falls_back_for_a_host_the_map_does_not_name() {
        let home = UserConfig {
            api_key: Some("sk-flat".into()),
            api_keys: [("Box:8078".to_string(), "sk-box".to_string())]
                .into_iter()
                .collect(),
            ..UserConfig::default()
        };
        // A host with no entry falls back to the flat key.
        let config = resolve_with(
            Config::new("http://a:1", "m", None),
            &Overrides::default(),
            &Overrides::default(),
            &home,
            None,
        )
        .unwrap()
        .config;
        assert_eq!(config.api_key.as_deref(), Some("sk-flat"));

        // The host the map names takes its own entry, and case is not part of
        // the host (DNS is not case-sensitive).
        let config = resolve_with(
            Config::new("https://box:8078/v1", "m", None),
            &Overrides::default(),
            &Overrides::default(),
            &home,
            None,
        )
        .unwrap()
        .config;
        assert_eq!(config.api_key.as_deref(), Some("sk-box"));
    }

    /// The flat key a save migrates under its host is still the key `resolve`
    /// adopts for the file's own endpoint: the save states no key itself, so the
    /// migration is what keeps the file's key working for the host it was
    /// written for (findings C6, D6).
    #[test]
    fn a_migrated_flat_key_is_adopted_for_the_files_own_host() {
        use crate::scratch::Scratch;
        use crate::userconfig::KeyWrite;

        let dir = Scratch::new("config-migrated-key");
        let path = dir.path().join("config.toml");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"api_key = "sk-legacy"
provider = "custom"
base_url = "http://a:1"
"#,
        )
        .unwrap();

        // The save a host change leaves: the file's own endpoint, and no key
        // stated for it.
        UserConfig {
            provider: "custom".into(),
            base_url: "http://a:1".into(),
            ..UserConfig::default()
        }
        .save_to(&path, KeyWrite::Stated)
        .unwrap();
        let home = UserConfig::load_from(&path).config;

        let config = resolve_with(
            Config::new("http://base:0", "m", None),
            &Overrides::default(),
            &Overrides::default(),
            &home,
            None,
        )
        .unwrap()
        .config;
        assert_eq!(config.base_url, "http://a:1");
        assert_eq!(
            config.api_key.as_deref(),
            Some("sk-legacy"),
            "the migrated entry is the key the file's endpoint adopts"
        );
    }

    /// A bad key in the map is refused by name, with the file named too — the
    /// same door the flat `api_key` goes through (finding C7): the value could
    /// write a header line for itself, and `MUSH_CONFIG` can point anywhere, so
    /// the layer's name alone does not say which file to fix.
    #[test]
    fn a_bad_key_in_the_map_is_refused_naming_the_file() {
        let bad = "sk-inject-0123456789\r\nX-Injected-By-Key: yes";
        let mut home = home("custom", "http://home:4", "m");
        home.api_key = None;
        home.api_keys.insert("home:4".into(), bad.into());
        let error = resolve_with(
            Config::new("http://home:4", "m", None),
            &Overrides::default(),
            &Overrides::default(),
            &home,
            None,
        )
        .unwrap_err();
        assert!(
            error.starts_with(
                "home config's api_keys contains a control character (\\r) — check the value"
            ),
            "{error}"
        );
        assert!(
            error.contains(&crate::userconfig::config_path_label()),
            "the file is named: {error}"
        );
        assert!(!error.contains(bad), "the key's bytes are never echoed");
    }

    /// The reported bug: a home config naming only `api_keys` for the endpoint
    /// a workspace's session settles on left the key unused, because the file
    /// was read before the session's `base_url` was applied. The key is looked
    /// up for the endpoint the session settles on, not the one the layers
    /// above it happened to leave in force.
    #[test]
    fn the_home_key_for_the_sessions_settled_host_is_adopted() {
        let home = UserConfig {
            api_keys: [("api.deepseek.com".to_string(), "sk-deep".to_string())]
                .into_iter()
                .collect(),
            ..UserConfig::default()
        };
        let resolved = resolve_with(
            Config::new("http://rubendpc:8078", "m", None),
            &Overrides::default(),
            &Overrides::default(),
            &home,
            Some(&stored("custom", "https://api.deepseek.com", "m")),
        )
        .unwrap();
        assert_eq!(resolved.config.base_url, "https://api.deepseek.com");
        assert_eq!(
            resolved.config.api_key.as_deref(),
            Some("sk-deep"),
            "the file's entry for the endpoint the session settled on is adopted"
        );
        assert!(resolved.notices.is_empty(), "{:?}", resolved.notices);
    }

    /// A session moving the endpoint to a host the file names takes *that*
    /// host's key, even when the pre-session host had one that was dropped:
    /// the drop notice is only for an endpoint left with no key (finding D6).
    #[test]
    fn the_home_key_for_the_final_host_wins_over_the_one_it_moved_off() {
        let home = UserConfig {
            base_url: "http://a:1".into(),
            api_keys: [
                ("a:1".to_string(), "sk-a".to_string()),
                ("b:2".to_string(), "sk-b".to_string()),
            ]
            .into_iter()
            .collect(),
            ..UserConfig::default()
        };
        let resolved = resolve_with(
            Config::new("http://base:0", "m", None),
            &Overrides::default(),
            &Overrides::default(),
            &home,
            Some(&stored("custom", "http://b:2", "m")),
        )
        .unwrap();
        assert_eq!(resolved.config.base_url, "http://b:2");
        assert_eq!(
            resolved.config.api_key.as_deref(),
            Some("sk-b"),
            "the final host's own entry is adopted"
        );
        assert!(
            resolved.notices.is_empty(),
            "the run has a key, so it is not told it has none: {:?}",
            resolved.notices
        );
    }

    /// The map's entry for the settled host beats the legacy flat key, even
    /// when the flat key was the one in force for the endpoint before the
    /// session moved (findings C6, D6).
    #[test]
    fn the_map_entry_for_the_final_host_beats_the_flat_key() {
        let home = UserConfig {
            api_key: Some("sk-flat".into()),
            api_keys: [("api.deepseek.com".to_string(), "sk-deep".to_string())]
                .into_iter()
                .collect(),
            ..UserConfig::default()
        };
        let resolved = resolve_with(
            Config::new("http://rubendpc:8078", "m", None),
            &Overrides::default(),
            &Overrides::default(),
            &home,
            Some(&stored("custom", "https://api.deepseek.com", "m")),
        )
        .unwrap();
        assert_eq!(
            resolved.config.api_key.as_deref(),
            Some("sk-deep"),
            "the map entry for the settled host, not the flat key"
        );
        assert!(resolved.notices.is_empty(), "{:?}", resolved.notices);
    }

    /// A session that moves only the path or scheme stays on the flat key's
    /// host: the key is kept.
    #[test]
    fn a_flat_key_stays_for_a_session_on_the_same_host() {
        let home = home("custom", "http://home:4", "m");
        for endpoint in ["https://home:4/v1", "http://home:4/proxy"] {
            let resolved = resolve_with(
                Config::new("http://base:0", "m", None),
                &Overrides::default(),
                &Overrides::default(),
                &home,
                Some(&stored("custom", endpoint, "m")),
            )
            .unwrap();
            assert_eq!(
                resolved.config.api_key.as_deref(),
                Some("sk-home"),
                "{endpoint}"
            );
            assert!(
                resolved.notices.is_empty(),
                "{endpoint}: {:?}",
                resolved.notices
            );
        }
    }

    /// The flat key is tied to the endpoint it was adopted for: a session
    /// moving to another host does not keep it, and says so exactly once
    /// (finding D6).
    #[test]
    fn a_flat_key_does_not_follow_a_session_to_another_host() {
        let home = UserConfig {
            api_key: Some("sk-flat".into()),
            ..UserConfig::default()
        };
        let resolved = resolve_with(
            Config::new("http://home:4", "m", None),
            &Overrides::default(),
            &Overrides::default(),
            &home,
            Some(&stored("custom", "http://elsewhere:9", "m")),
        )
        .unwrap();
        assert_eq!(resolved.config.base_url, "http://elsewhere:9");
        assert_eq!(resolved.config.api_key, None);
        assert_eq!(resolved.notices.len(), 1, "{:?}", resolved.notices);
        let notice = &resolved.notices[0];
        assert!(notice.contains("http://elsewhere:9"), "{notice}");
        assert!(notice.contains("/key"), "{notice}");
    }

    /// The same for a map entry held for the host the session moved off: it is
    /// dropped, and the notice names the endpoint the run ends on.
    #[test]
    fn a_map_key_for_the_sessions_old_host_is_dropped_with_one_notice() {
        let home = UserConfig {
            base_url: "http://home:4".into(),
            api_keys: [("home:4".to_string(), "sk-home".to_string())]
                .into_iter()
                .collect(),
            ..UserConfig::default()
        };
        let resolved = resolve_with(
            Config::new("http://base:0", "m", None),
            &Overrides::default(),
            &Overrides::default(),
            &home,
            Some(&stored("custom", "http://elsewhere:9", "m")),
        )
        .unwrap();
        assert_eq!(resolved.config.api_key, None);
        assert_eq!(resolved.notices.len(), 1, "{:?}", resolved.notices);
        let notice = &resolved.notices[0];
        assert!(notice.contains("http://elsewhere:9"), "{notice}");
        assert!(notice.contains("/key"), "{notice}");
    }

    /// A key stated by the environment or the command line is never replaced
    /// by the home config's entry for the settled host (finding C11).
    #[test]
    fn a_stated_key_beats_the_home_key_for_the_sessions_settled_host() {
        let home = UserConfig {
            api_keys: [("api.deepseek.com".to_string(), "sk-home".to_string())]
                .into_iter()
                .collect(),
            ..UserConfig::default()
        };
        let env = Overrides {
            url: Some("https://api.deepseek.com".into()),
            api_key: Some("sk-env".into()),
            ..Overrides::default()
        };
        let resolved = resolve_with(
            Config::new("https://api.deepseek.com", "m", Some("sk-env".into())),
            &Overrides::default(),
            &env,
            &home,
            Some(&stored("custom", "https://api.deepseek.com", "m")),
        )
        .unwrap();
        assert_eq!(resolved.config.api_key.as_deref(), Some("sk-env"));
        assert!(resolved.notices.is_empty(), "{:?}", resolved.notices);

        let cli = Overrides {
            api_key: Some("sk-cli".into()),
            ..Overrides::default()
        };
        let resolved = resolve_with(
            Config::new("https://api.deepseek.com", "m", Some("sk-cli".into())),
            &cli,
            &Overrides::default(),
            &home,
            Some(&stored("custom", "https://api.deepseek.com", "m")),
        )
        .unwrap();
        assert_eq!(resolved.config.api_key.as_deref(), Some("sk-cli"));
        assert!(resolved.notices.is_empty(), "{:?}", resolved.notices);
    }

    /// The map entry adopted for the settled host goes through the same check
    /// as every other key (finding C7): a bad value is refused by name, with
    /// the file named, rather than sent with a header line of its own.
    #[test]
    fn a_bad_key_for_the_sessions_settled_host_is_refused_naming_the_file() {
        let bad = "sk-inject-0123456789\r\nX-Injected-By-Key: yes";
        let home = UserConfig {
            api_keys: [("api.deepseek.com".to_string(), bad.to_string())]
                .into_iter()
                .collect(),
            ..UserConfig::default()
        };
        let error = resolve_with(
            Config::new("http://rubendpc:8078", "m", None),
            &Overrides::default(),
            &Overrides::default(),
            &home,
            Some(&stored("custom", "https://api.deepseek.com", "m")),
        )
        .unwrap_err();
        assert!(
            error.starts_with(
                "home config's api_keys contains a control character (\\r) — check the value"
            ),
            "{error}"
        );
        assert!(
            error.contains(&crate::userconfig::config_path_label()),
            "the file is named: {error}"
        );
        assert!(!error.contains(bad), "the key's bytes are never echoed");
    }

    /// A present-but-empty map entry is no key, not a reason to fall back to
    /// the flat field: the map speaks for that host (finding D22).
    #[test]
    fn an_empty_map_entry_does_not_fall_back_to_the_flat_key() {
        let home = UserConfig {
            api_key: Some("sk-flat".into()),
            base_url: "http://home:4".into(),
            api_keys: [("home:4".to_string(), String::new())]
                .into_iter()
                .collect(),
            ..UserConfig::default()
        };
        let resolved = resolve_with(
            Config::new("http://base:0", "m", None),
            &Overrides::default(),
            &Overrides::default(),
            &home,
            None,
        )
        .unwrap();
        assert_eq!(resolved.config.base_url, "http://home:4");
        assert_eq!(
            resolved.config.api_key, None,
            "the empty entry is the answer; the flat key does not stand in"
        );
    }

    /// The host is the part of an endpoint a key is minted for: the authority,
    /// port included; the scheme and the path are not part of the answer
    /// (findings C6, D6).
    #[test]
    fn the_host_of_an_endpoint_is_its_authority() {
        assert_eq!(host_of("http://box:8078/v1"), "box:8078");
        assert_eq!(host_of("https://box:8078"), "box:8078");
        assert_eq!(host_of("http://box"), "box");
        assert_eq!(host_of("http://box:9/v1?x=1"), "box:9");
        assert_eq!(host_of("box:9/v1"), "box:9");
    }

    /// The home config fills what every layer above it leaves unstated: the
    /// request knobs nothing else can state, and a window that a human means
    /// (so it beats discovery — but not a window this workspace remembers).
    #[test]
    fn the_home_config_fills_what_the_layers_above_leave_unstated() {
        let home = UserConfig {
            context: Some(32_000),
            temperature: Some(0.2),
            max_completion_tokens: Some(true),
            ..UserConfig::default()
        };
        let mut config = resolve_with(
            Config::new("http://base:0", "m", None),
            &Overrides::default(),
            &Overrides::default(),
            &home,
            None,
        )
        .unwrap()
        .config;
        assert_eq!(config.temperature(), 0.2);
        assert!(config.uses_max_completion_tokens());
        assert_eq!(config.context_tokens, 32_000);
        assert!(config.context_explicit(), "a stated window is not a guess");
        assert_eq!(config.context_source, WindowSource::Stated);
        assert!(
            !config.adopt_context(4_096, WindowSource::Advertised),
            "so an endpoint cannot overrule it"
        );

        // A flag above the file wins, and an unstated field is the built-in
        // default rather than an empty file's.
        let config = resolve_with(
            Config::new("http://base:0", "m", None),
            &Overrides {
                context: Some(8_000),
                temperature: Some(0.9),
                max_completion_tokens: Some(false),
                ..Overrides::default()
            },
            &Overrides::default(),
            &home,
            None,
        )
        .unwrap()
        .config;
        assert_eq!(config.temperature(), 0.9);
        assert!(!config.uses_max_completion_tokens());
        assert_eq!(config.context_tokens, 8_000);

        let empty = resolve_with(
            Config::new("http://base:0", "m", None),
            &Overrides::default(),
            &Overrides::default(),
            &UserConfig::default(),
            None,
        )
        .unwrap()
        .config;
        assert_eq!(empty.temperature(), DEFAULT_TEMPERATURE);
        assert!(!empty.uses_max_completion_tokens());

        // A window this workspace remembers is more specific than the
        // machine-global one, so the session still wins.
        let mut session = stored("custom", "http://session:3", "session-model");
        session.context = Some(16_000);
        let config = resolve_with(
            Config::new("http://base:0", "", None),
            &Overrides::default(),
            &Overrides::default(),
            &home,
            Some(&session),
        )
        .unwrap()
        .config;
        assert_eq!(config.context_tokens, 16_000);
        assert_eq!(config.temperature(), 0.2, "the other knobs still come home");
    }

    #[test]
    fn urls_are_normalized() {
        let config = Config::new("http://host:1///", "m", None);
        assert_eq!(config.base_url, "http://host:1");
        let mut config = config;
        config.set_base_url("  https://api.deepseek.com/  ");
        assert_eq!(config.base_url, "https://api.deepseek.com");
        assert_eq!(
            config.chat_url(),
            "https://api.deepseek.com/v1/chat/completions"
        );
    }

    /// The base `resolve` starts from is the environment layer applied to
    /// built-in defaults — the whole layer, so nothing has to be re-read to
    /// complete it — except the two knobs the environment cannot state
    /// (`temperature`, the reply cap's name), which keep their defaults
    /// however a hand-built layer carries them.
    #[test]
    fn the_environment_base_is_one_layer_over_the_defaults() {
        let env = Overrides {
            url: Some("http://env:2/".into()),
            model: Some("env-model".into()),
            provider: Some("deepseek".into()),
            api_key: Some("sk-env".into()),
            context: Some(9_000),
            temperature: Some(0.5),
            max_completion_tokens: Some(true),
            reasoning_effort: Some(ReasoningEffort::Max),
            thinking: Some(ThinkingMode::On),
        };
        let base = Config::from_env_layer(&env);
        assert_eq!(base.base_url, "http://env:2");
        assert_eq!(base.model, "env-model");
        assert_eq!(base.provider.builtin, Some(Provider::DeepSeek));
        assert_eq!(base.api_key.as_deref(), Some("sk-env"));
        assert_eq!(base.context_tokens, 9_000);
        assert!(base.context_explicit());
        assert_eq!(base.context_source, WindowSource::Stated);
        assert_eq!(base.reasoning_effort, Some(ReasoningEffort::Max));
        assert_eq!(base.thinking, Some(ThinkingMode::On));
        assert_eq!(base.temperature(), DEFAULT_TEMPERATURE);
        assert!(!base.uses_max_completion_tokens());
    }

    /// The temperature and the reply cap's name are stated, not guessed: the
    /// command line states them, the home config fills what it left alone, and
    /// the environment cannot state them at all — no `MUSH_*` spelling exists,
    /// so `Overrides::from_env` leaves both unset.
    #[test]
    fn the_command_line_states_the_temperature_and_the_cap_name() {
        let config = resolve_with(
            Config::new("http://base:0", "m", None),
            &Overrides {
                temperature: Some(0.2),
                max_completion_tokens: Some(true),
                ..Overrides::default()
            },
            &Overrides::default(),
            &UserConfig::default(),
            None,
        )
        .unwrap()
        .config;
        assert_eq!(config.temperature(), 0.2);
        assert!(config.uses_max_completion_tokens());

        // An environment layer that carries one of the two is not read: there
        // is no `MUSH_*` that could have built it, so its presence is not a
        // statement the layering can honour, and the silence above the home
        // config stays silence.
        let from_env = resolve_with(
            Config::new("http://base:0", "m", None),
            &Overrides::default(),
            &Overrides {
                temperature: Some(0.5),
                max_completion_tokens: Some(true),
                ..Overrides::default()
            },
            &UserConfig::default(),
            None,
        )
        .unwrap()
        .config;
        assert_eq!(from_env.temperature(), DEFAULT_TEMPERATURE);
        assert!(!from_env.uses_max_completion_tokens());

        // Nobody stated anything: the documented defaults stay.
        let untouched = resolve_with(
            Config::new("http://base:0", "m", None),
            &Overrides::default(),
            &Overrides::default(),
            &UserConfig::default(),
            None,
        )
        .unwrap()
        .config;
        assert_eq!(untouched.temperature(), DEFAULT_TEMPERATURE);
        assert!(!untouched.uses_max_completion_tokens());
    }

    /// Nothing stated means today's request, bit for bit: DeepSeek asks for its
    /// thinking mode and `high`, and every other endpoint gets neither field.
    /// The knobs are only the human's when the human states one.
    #[test]
    fn nothing_stated_keeps_the_preset_knobs() {
        let deepseek = resolve_with(
            Config::new("http://base:0", "m", None),
            &Overrides {
                provider: Some("deepseek".into()),
                ..Overrides::default()
            },
            &Overrides::default(),
            &UserConfig::default(),
            None,
        )
        .unwrap()
        .config;
        assert_eq!(deepseek.provider.builtin, Some(Provider::DeepSeek));
        assert!(deepseek.thinking_enabled());
        assert_eq!(deepseek.reasoning_effort(), Some("high"));
        assert!(!deepseek.thinking_stated());
        assert!(!deepseek.reasoning_effort_stated());

        let custom = resolve_with(
            Config::new("http://base:0", "m", None),
            &Overrides::default(),
            &Overrides::default(),
            &UserConfig::default(),
            None,
        )
        .unwrap()
        .config;
        assert_eq!(custom.provider.builtin, Some(Provider::Custom));
        assert!(!custom.thinking_enabled());
        assert_eq!(custom.reasoning_effort(), None);
        assert!(!custom.thinking_stated());
        assert!(!custom.reasoning_effort_stated());
    }

    /// The thinking knobs rank like every other setting: the flag over the
    /// environment over the home config, each layer filling only what the one
    /// above it left unstated.
    #[test]
    fn the_effort_and_thinking_layers_rank_like_every_other() {
        let base = || Config::new("http://base:0", "m", None);
        let home = UserConfig {
            reasoning_effort: Some("low".into()),
            thinking: Some(true),
            ..UserConfig::default()
        };
        let env = Overrides {
            reasoning_effort: Some(ReasoningEffort::Max),
            thinking: Some(ThinkingMode::Off),
            ..Overrides::default()
        };
        let cli = Overrides {
            reasoning_effort: Some(ReasoningEffort::High),
            thinking: Some(ThinkingMode::On),
            ..Overrides::default()
        };

        // Command line: beats both.
        let config = resolve_with(base(), &cli, &env, &home, None)
            .unwrap()
            .config;
        assert_eq!(config.reasoning_effort(), Some("high"));
        assert!(config.thinking_enabled(), "the flag said on, the env off");

        // Environment: fills what the flag left alone.
        let config = resolve_with(base(), &Overrides::default(), &env, &home, None)
            .unwrap()
            .config;
        assert_eq!(config.reasoning_effort(), Some("max"));
        assert!(!config.thinking_enabled(), "the env said off, the file on");
        assert!(config.reasoning_effort_stated());

        // Home config: the last statement before the built-in default.
        let config = resolve_with(
            base(),
            &Overrides::default(),
            &Overrides::default(),
            &home,
            None,
        )
        .unwrap()
        .config;
        assert_eq!(config.reasoning_effort(), Some("low"));
        assert!(config.thinking_enabled());
        assert!(config.thinking_stated());

        // The home config's `false` is a statement too: on DeepSeek it
        // overrules the preset, which is exactly why it is worth stating — and
        // a stated effort replaces the preset the same way, since a stated
        // value is what a request carries.
        let config = resolve_with(
            base(),
            &Overrides {
                provider: Some("deepseek".into()),
                ..Overrides::default()
            },
            &Overrides::default(),
            &UserConfig {
                reasoning_effort: Some("max".into()),
                thinking: Some(false),
                ..UserConfig::default()
            },
            None,
        )
        .unwrap()
        .config;
        assert_eq!(config.provider.builtin, Some(Provider::DeepSeek));
        assert_eq!(
            config.reasoning_effort(),
            Some("max"),
            "the stated effort, not the preset"
        );
        assert!(!config.thinking_enabled(), "stated off sends no field");
        assert!(config.reasoning_effort_stated());
        assert!(config.thinking_stated());
    }

    /// A value the human states is honoured wherever they point mush — a local
    /// endpoint running a thinking model is the reason the knob exists — while
    /// the *provider's* default still never follows a URL it does not own (the
    /// test below).
    #[test]
    fn a_stated_knob_is_honoured_on_a_custom_endpoint() {
        let config = resolve_with(
            Config::new("http://localhost:11434", "qwen", None),
            &Overrides {
                url: Some("http://localhost:11434".into()),
                ..Overrides::default()
            },
            &Overrides::default(),
            &UserConfig {
                provider: "deepseek".into(),
                reasoning_effort: Some("low".into()),
                thinking: Some(true),
                ..UserConfig::default()
            },
            None,
        )
        .unwrap()
        .config;
        assert_eq!(config.provider.builtin, Some(Provider::Custom), "the URL is the human's");
        assert_eq!(config.reasoning_effort(), Some("low"));
        assert!(config.thinking_enabled());

        // And the reverse: a stated `off` suppresses the DeepSeek thinking
        // preset rather than being mistaken for silence, while the effort left
        // unstated still follows that provider's row.
        let config = resolve_with(
            Config::new("http://base:0", "m", None),
            &Overrides {
                provider: Some("deepseek".into()),
                thinking: Some(ThinkingMode::Off),
                ..Overrides::default()
            },
            &Overrides::default(),
            &UserConfig::default(),
            None,
        )
        .unwrap()
        .config;
        assert_eq!(config.provider.builtin, Some(Provider::DeepSeek));
        assert_eq!(config.reasoning_effort(), Some("high"));
        assert!(!config.thinking_enabled());
    }

    #[test]
    fn provider_parses_names_and_aliases() {
        assert_eq!(Provider::parse("deepseek"), Some(Provider::DeepSeek));
        assert_eq!(Provider::parse("DEEPSEEK "), Some(Provider::DeepSeek));
        assert_eq!(Provider::parse("custom"), Some(Provider::Custom));
        // No OpenAI aliases: `Custom` defaults to a LAN host, so mapping them
        // there would send someone else's key to it.
        assert_eq!(Provider::parse("openai"), None);
        assert_eq!(Provider::parse("openai-compatible"), None);
        assert_eq!(Provider::parse("claude"), None);
    }

    /// Every request samples at 1.0 unless the human says otherwise — the value
    /// endpoints document as "the model's default" — and a value a config file
    /// got wrong is clamped rather than sent.
    #[test]
    fn the_temperature_defaults_to_one_and_is_clamped() {
        let cfg = Config::new("http://x:1", "m", None);
        assert_eq!(cfg.temperature(), 1.0);
        assert_eq!(DEFAULT_TEMPERATURE, 1.0);

        let cold = Config {
            temperature: 0.0,
            ..cfg.clone()
        };
        assert_eq!(cold.temperature(), 0.0, "0 is a value, not an absence");

        let wild = Config {
            temperature: 9.5,
            ..cfg.clone()
        };
        assert_eq!(wild.temperature(), 2.0, "clamped, so it can still be sent");
        let negative = Config {
            temperature: -3.0,
            ..cfg
        };
        assert_eq!(negative.temperature(), 0.0);
    }

    /// The reply cap travels under one name or the other, never both: OpenAI's
    /// reasoning models reject `max_tokens`, and everything else only knows it.
    #[test]
    fn the_reply_cap_is_sent_under_exactly_one_name() {
        let cfg = Config::new("http://x:1", "m", None);
        assert!(!cfg.uses_max_completion_tokens(), "the documented default");

        let mut cfg = cfg;
        cfg.max_completion_tokens = true;
        assert!(cfg.uses_max_completion_tokens());
    }

    #[test]
    fn deepseek_has_preset_defaults() {
        let cfg = Config {
            provider: Provider::DeepSeek.row(),
            providers: Catalog::builtin(),
            base_url: Provider::DeepSeek.default_base_url().to_string(),
            model: String::new(),
            api_key: None,
            context_tokens: 8192,
            context_source: WindowSource::Table,
            temperature: DEFAULT_TEMPERATURE,
            max_completion_tokens: false,
            reasoning_effort: None,
            thinking: None,
        };
        assert_eq!(
            cfg.chat_url(),
            "https://api.deepseek.com/v1/chat/completions"
        );
        assert_eq!(
            cfg.default_models(),
            vec!["deepseek-flash".to_string(), "deepseek-v4-pro".to_string()]
        );
        assert!(cfg.thinking_enabled());
        assert_eq!(cfg.reasoning_effort(), Some("high"));
    }

    #[test]
    fn custom_provider_stays_vanilla() {
        let cfg = Config::new("http://localhost:11434", "qwen2.5-coder", None);
        assert_eq!(cfg.provider.builtin, Some(Provider::Custom));
        assert!(!cfg.thinking_enabled());
        assert_eq!(cfg.reasoning_effort(), None);
        assert!(cfg.default_models().is_empty());
        assert_eq!(cfg.label(), "qwen2.5-coder @ http://localhost:11434");
    }

    #[test]
    fn label_falls_back_when_no_model() {
        let cfg = Config::new("http://x:1", "", None);
        assert_eq!(cfg.label(), "no model @ http://x:1");
    }

    /// The model half of the label is the facts line's model cell: the same
    /// namespace trim, unset fallback and defanging, with no endpoint.
    #[test]
    fn the_model_label_is_the_label_without_its_endpoint() {
        let cfg = Config::new("http://x:1", "vendor/qwen2.5-coder", None);
        assert_eq!(cfg.model_label(), "qwen2.5-coder");
        assert_eq!(cfg.label(), "qwen2.5-coder @ http://x:1");
        assert_eq!(
            Config::new("http://x:1", "", None).model_label(),
            "no model"
        );
        let hostile = "boom\rREST \x1b]0;PWNED\x07mock";
        let cfg = Config::new("http://x:1", hostile, None);
        assert_eq!(cfg.model_label(), "boom␍REST mock");
        assert_eq!(cfg.model, hostile, "the id a request sends is untouched");
    }

    /// A provider's display endpoint is a shortening of the URL it owns, so it
    /// may stand for the request only while the request goes there: asked of the
    /// provider alone, the bar read `deepseek-flash @ deepseek.com` over a
    /// request whose URL was a proxy, while the `/url` ack printed the proxy.
    /// Both reachable paths leave exactly that state — `--provider deepseek
    /// --url https://my-proxy`, which only a missing `--provider` would have
    /// turned into `Custom`, and a `/provider deepseek` followed by a `/url` at
    /// a running mush (finding A2).
    #[test]
    fn a_label_names_the_providers_endpoint_only_where_a_request_goes() {
        let mut cfg = Config {
            provider: Provider::DeepSeek.row(),
            providers: Catalog::builtin(),
            ..Config::new(
                Provider::DeepSeek.default_base_url(),
                "deepseek-flash",
                None,
            )
        };
        assert_eq!(
            cfg.label(),
            "deepseek-flash @ deepseek.com",
            "the provider's own endpoint, as its row spells it"
        );

        cfg.set_base_url("https://my-proxy");
        assert_eq!(
            cfg.label(),
            "deepseek-flash @ https://my-proxy",
            "the endpoint in use, not the one the provider would have used"
        );
    }

    /// And the other direction: a URL the provider does not own is named as a
    /// URL, even when it is on the provider's own host — the label claims
    /// nothing about who answers that the request does not carry, so a custom
    /// endpoint can never start wearing a vendor's name (finding A2).
    #[test]
    fn a_label_spells_out_an_endpoint_the_provider_does_not_own() {
        // The human typed the vendor's host but kept the `custom` row: the
        // endpoint is theirs, and it is a fact worth seeing.
        let cfg = Config::new(
            Provider::DeepSeek.default_base_url(),
            "deepseek-flash",
            None,
        );
        assert_eq!(cfg.provider.builtin, Some(Provider::Custom));
        assert_eq!(cfg.label(), "deepseek-flash @ https://api.deepseek.com");

        // A path under the provider's host is not the provider's endpoint: a
        // request goes to `<base_url>/v1/chat/completions`, so a base URL with
        // a path of its own is a different endpoint, and is shown as itself.
        let cfg = Config {
            provider: Provider::DeepSeek.row(),
            providers: Catalog::builtin(),
            ..Config::new("https://api.deepseek.com/v1", "deepseek-flash", None)
        };
        assert_eq!(cfg.label(), "deepseek-flash @ https://api.deepseek.com/v1");
    }

    /// The model half of the label is a *name an endpoint chose*, painted in
    /// the facts line and in the picker: an `ESC ]0;PWNED BEL` in it renamed the
    /// window and a CSI wiped the frame. The label is defanged; the id a request
    /// carries is not touched.
    #[test]
    fn a_label_defangs_the_model_an_endpoint_named() {
        let hostile = "boom\rREST \x1b]0;PWNED\x07\x1b[2J\x1b[HMock";
        let cfg = Config::new("http://x:1", hostile, None);
        let label = cfg.label();
        assert!(!label.contains('\x1b'), "{label:?}");
        assert!(!label.contains('\r'), "{label:?}");
        assert!(
            label.starts_with("boom␍REST Mock @ http://x:1"),
            "{label:?}"
        );
        assert_eq!(cfg.model, hostile, "the id a request sends is untouched");
    }

    #[test]
    fn history_budget_fits_the_context_window() {
        // 32,768 tokens, the shipped default: the reserve is the three numbers
        // themselves — 3,000 schemas + 4,096 reply (an eighth of the window,
        // above the cap's floor) + 5,000 margin = 12,096 tokens — below the
        // half-window cap, so history gets the other 20,672 tokens, 62,016
        // bytes. The schema line of the reserve has moved with every contract
        // change, test and comment together: 1100 (delegation), 1220 (`cd`), 1700 (the machine's three
        // tools), 1750 (what the waits hand over, H15), 1700 when the dedup
        // pass fit the same rules in fewer bytes, 1200 after the cut to six
        // tools took the shell's work off the schema list, 1300 when `wait`
        // took on the machine lock and named its cap, 1900 when the file
        // tools came back and `edit_file` lost its second shape (H31), 2000
        // when `wait` gained its one optional target (H34), 2500 when
        // `outline` joined the file tools, and 3000 when `usages` did — the
        // twelfth schema took the payload past 2 500 tokens' worth of bytes.
        // See `SCHEMA_TOKENS`.
        let small = Config::new("http://x:1", "m", None);
        assert_eq!(small.context_tokens, DEFAULT_CONTEXT_TOKENS);
        assert_eq!(small.history_budget(), 62_016);

        // A big window leaves a much larger budget, and the reply's share of it
        // grows with the window: 128k reserves 16k for one reply.
        let big = Config {
            context_tokens: 128_000,
            temperature: DEFAULT_TEMPERATURE,
            max_completion_tokens: false,
            ..small.clone()
        };
        assert_eq!(big.history_budget(), 312_000);

        // A tiny window shrinks the reserve to half the window instead of
        // ignoring it: history still gets 1536 bytes, and the cap — which has
        // a floor of its own — is not larger than the budget that holds it.
        let tiny = Config {
            context_tokens: 1024,
            ..small
        };
        assert_eq!(tiny.history_budget(), 1_536);
        assert!(tiny.cmd_cap() <= tiny.history_budget());
    }

    /// The reserve keeps the request inside the window: history, schemas, the
    /// reply's share and the margin add up to exactly `context_tokens` at every
    /// size, so a run that spends its whole reply cap is not the run that
    /// overflows the window. It can never swallow the window either, whatever
    /// the schemas grow to (finding A4's shape).
    #[test]
    fn the_reserve_keeps_a_full_reply_inside_the_window() {
        for window in [8_192, 120_000, 128_000, 500_000, MAX_CONTEXT_TOKENS] {
            let mut cfg = Config::new("http://x:1", "m", None);
            cfg.set_context(window);
            assert_eq!(
                cfg.history_budget() / 3 + cfg.request_reserve(),
                cfg.context_tokens,
                "history + reserve is not the window at {window}"
            );
            assert!(
                cfg.request_reserve() <= cfg.context_tokens / 2,
                "the reserve swallowed the window at {window}"
            );
        }

        // The floor a window can be clamped to is still bigger than the reserve
        // asked of it: the ledger stays readable at the smallest size mush
        // stores.
        let mut tiny = Config::new("http://x:1", "m", None);
        tiny.set_context(1);
        assert_eq!(tiny.context_tokens, MIN_CONTEXT_TOKENS);
        assert!(tiny.request_reserve() < tiny.context_tokens);
    }

    /// One reply may never be asked for more than a share of the window: an
    /// endpoint cannot deliver what it does not have, and a thinking model
    /// spends the cap before it reaches the answer. The ceiling is the number
    /// the human stated, and it stays under the range the endpoint itself
    /// documents it accepts — a cap past that is a rejected request, which is
    /// worse than a short reply.
    #[test]
    fn a_reply_never_asks_for_more_than_the_window_has() {
        let window = |tokens: usize| {
            let mut cfg = Config::new("http://127.0.0.1:1", "m", None);
            cfg.set_context(tokens);
            cfg
        };
        assert_eq!(window(8_192).reply_cap(), 1_024, "the floor binds at 8k");
        assert_eq!(
            window(120_000).reply_cap(),
            (120_000 / REPLY_SHARE_DIVISOR) as u32,
            "in the middle of the range the cap *is* the share"
        );
        assert_eq!(
            window(2_000_000).reply_cap(),
            MAX_REPLY_TOKENS,
            "a window big enough to ask for more than the endpoint accepts keeps the ceiling"
        );
        assert_eq!(MAX_REPLY_TOKENS, 120_000, "the human's number");
        // Never zero, however tiny the window: a request for no reply is not a
        // request.
        assert_eq!(window(512).reply_cap(), 1_024);
    }

    /// The window precedence the new default must not disturb: a window a human
    /// stated beats the built-in one, a window learned from the endpoint beats
    /// both, and a window nobody stated is never remembered as if somebody had.
    /// `context_explicit()` is what the session stores by, and the road is the
    /// fact the meter and `--print-config` read, so this pins both.
    #[test]
    fn the_window_precedence_outlives_the_new_default() {
        let cli = Overrides {
            provider: Some("deepseek".into()),
            ..Overrides::default()
        };
        let resolve = |cli: &Overrides, home: &UserConfig| {
            resolve_with(
                Config::new("http://base:0", "", None),
                cli,
                &Overrides::default(),
                home,
                None,
            )
            .unwrap()
            .config
        };

        // Nothing stated: the provider's own default, and a guess, not a
        // statement — which is what keeps it out of the session and the file.
        let mut config = resolve(&cli, &UserConfig::default());
        assert_eq!(config.context_tokens, 120_000, "the shipped default");
        assert!(!config.context_explicit());
        assert_eq!(
            config.context_source,
            WindowSource::Table,
            "the table's road"
        );

        // The endpoint's own number overrides the default.
        assert!(
            config.adopt_context(500_000, WindowSource::Advertised),
            "learned, and adopted"
        );
        assert_eq!(config.context_tokens, 500_000);
        assert!(
            !config.context_explicit(),
            "still a guess, still not stored"
        );
        assert_eq!(config.context_source, WindowSource::Advertised);

        // ...and a window the human states overrides that, for good.
        config.set_context(64_000);
        assert!(config.context_explicit());
        assert_eq!(config.context_source, WindowSource::Stated);
        assert!(
            !config.adopt_context(500_000, WindowSource::Advertised),
            "the human's number stays"
        );
        assert_eq!(config.context_tokens, 64_000);

        // The home config's window is a statement too — the layer under the
        // session, and over the built-in default.
        let config = resolve(
            &cli,
            &UserConfig {
                context: Some(200_000),
                ..UserConfig::default()
            },
        );
        assert_eq!(config.context_tokens, 200_000);
        assert!(config.context_explicit());
    }

    /// The window comes from the model when nobody said otherwise, and the
    /// command result cap follows it: the one road a big text result travels
    /// must never be larger than the transcript that has to hold it.
    #[test]
    fn the_window_and_the_caps_scale_together() {
        let mut cfg = Config::new("http://x:1", "deepseek-v4-pro", None);
        assert!(!cfg.context_explicit());
        // `Config::new` does not resolve; the fallback is what the resolver uses.
        assert_eq!(cfg.fallback_context(), 500_000);
        cfg.context_tokens = cfg.fallback_context();
        assert_eq!(cfg.cmd_cap(), CMD_CAP, "a huge window keeps the ceiling");

        // The shipped default window: one command result may take the fifth a
        // cut leaves between its stopping point (four fifths) and the ceiling —
        // not a quarter, which would land the next request over the ceiling and
        // have it cut again. Even at 32k the fifth is under `CMD_CAP`, so the
        // ceiling is what a huge window keeps.
        let small = Config::new("http://x:1", "m", None);
        assert_eq!(small.context_tokens, DEFAULT_CONTEXT_TOKENS);
        assert_eq!(
            small.cmd_cap(),
            small.history_budget() - trim_target(small.history_budget())
        );
        assert!(
            small.cmd_cap() < CMD_CAP,
            "the default window cannot hold the ceiling: {}",
            small.cmd_cap()
        );

        // Under a window smaller than the cap's own floor, the budget wins:
        // a 1k window is never handed a 512-byte result it cannot hold.
        let tiny = Config {
            context_tokens: 1_024,
            ..Config::new("http://x:1", "m", None)
        };
        assert_eq!(tiny.history_budget(), 1_536);
        assert_eq!(tiny.cmd_cap(), 512);
        assert!(tiny.cmd_cap() <= tiny.history_budget());

        // An explicit window is never overruled by discovery.
        let mut cfg = Config::new("http://x:1", "m", None);
        cfg.set_context(64_000);
        assert!(
            !cfg.adopt_context(8_192, WindowSource::Advertised),
            "the human's number stays"
        );
        assert_eq!(cfg.context_tokens, 64_000);
        let mut cfg = Config::new("http://x:1", "m", None);
        assert!(
            cfg.adopt_context(48_000, WindowSource::Advertised),
            "discovery fills in a guess"
        );
        assert_eq!(cfg.context_tokens, 48_000);
    }

    /// A full-size tool result on top of a transcript the trim has just cut
    /// lands *on* the ceiling, not past it: the trim stops at [`trim_target`]
    /// (four fifths), so the fifth above it is exactly what one result may
    /// carry. A cap of a quarter of the budget overshot by a twentieth, and
    /// every result then pushed the next request over the ceiling — cut again
    /// instead of folded, the prompt's front rewritten a turn at a time
    /// (§8.43 of `docs/findings.md`). Measured at 8k before the fix: a
    /// transcript cut to 9,325 bytes plus a 3,177-byte result weighed 12,506
    /// against a 12,288-byte budget.
    ///
    /// The 512-byte floor is the one exception, and only under windows nothing
    /// fits in anyway: at a 1,024-token window the fifth is 307 bytes while the
    /// floor is 512, and the system prompt alone outweighs the whole 1,536-byte
    /// budget — the test below measures it against that window, because a byte
    /// count written here is a sentence that rots the moment the prompt grows.
    #[test]
    fn a_full_result_after_a_cut_lands_on_the_ceiling() {
        for context in [2_000, 8_192, 24_000, 40_000, 120_000] {
            let cfg = Config {
                context_tokens: context,
                ..Config::new("http://x:1", "m", None)
            };
            let budget = cfg.history_budget();
            assert!(
                cfg.cmd_cap() >= 512,
                "context {context}: the floor still stands"
            );
            assert!(
                trim_target(budget) + cfg.cmd_cap() <= budget,
                "context {context}: a cut to {} plus a {}-byte result is over the \
                 {budget}-byte ceiling",
                trim_target(budget),
                cfg.cmd_cap()
            );
        }
        // The measured 8k numbers, spelled so a change to either formula has to
        // face them. The window is stated rather than taken from `Config::new`,
        // which now builds the 32k default: these three numbers are the audit's
        // and stay pinned to the 8k window they were measured at.
        let eight_k = Config {
            context_tokens: 8_192,
            ..Config::new("http://x:1", "m", None)
        };
        assert_eq!(eight_k.history_budget(), 12_288);
        assert_eq!(trim_target(12_288), 9_830);
        assert_eq!(
            eight_k.cmd_cap(),
            2_458,
            "the fifth above the stopping point"
        );

        // The doc's last sentence, measured rather than spelled: at the
        // 1,024-token window the floor's exception is about — `reply_cap`'s
        // floor binds there and the reserve is half the window — the budget is
        // smaller than the system prompt itself, so a window that small has
        // nothing for history to fit in whatever the floor does.
        let floor_window = Config {
            context_tokens: 1_024,
            ..Config::new("http://x:1", "m", None)
        };
        let floor_budget = floor_window.history_budget();
        let prompt = crate::prompt::system_prompt("/tmp/ws");
        assert!(
            prompt.len() > floor_budget,
            "the system prompt ({} bytes) outweighs the whole {floor_budget}-byte budget",
            prompt.len()
        );
    }

    #[test]
    fn a_context_hint_is_read_from_the_server_complaint() {
        assert_eq!(
            parse_context_hint("This model's maximum context length is 131072 tokens"),
            Some(131_072)
        );
        assert_eq!(
            parse_context_hint("The input exceeds the context length is 32768 tokens"),
            Some(32_768)
        );
        assert_eq!(
            parse_context_hint("This endpoint's maximum context window of 8192 tokens is smaller"),
            Some(8_192)
        );
        assert_eq!(
            parse_context_hint("max_model_len is 4096 and the request needs 5000"),
            Some(4_096)
        );
        // llama.cpp names the window in parentheses.
        assert_eq!(
            parse_context_hint(
                "the request exceeds the available context size (2048 tokens), try increasing it"
            ),
            Some(2_048)
        );
        // Anthropic/Gemini-style: the number after `>` is the limit, not the
        // size of the request that just blew past it.
        assert_eq!(
            parse_context_hint("prompt is too long: 205404 tokens > 200000 maximum"),
            Some(200_000)
        );
        // Generic text is not a window: this once collapsed an 8k window to 10
        // tokens, throwing the run's history away.
        assert_eq!(
            parse_context_hint(
                "Rate limit reached for requests: the maximum is 10 requests per minute."
            ),
            None
        );
        assert_eq!(parse_context_hint("429 rate limited"), None);
        assert_eq!(parse_context_hint(""), None);
        // Neither a number below any real window nor one above the ceiling.
        assert_eq!(
            parse_context_hint("maximum context length is 512 tokens"),
            None
        );
        assert_eq!(
            parse_context_hint("maximum context length is 999999999999 tokens"),
            None
        );
    }

    /// A window from anywhere is clamped into the range mush can work with, so
    /// a bogus number can never overflow the budget it derives.
    #[test]
    fn a_stated_window_is_clamped() {
        let mut cfg = Config::new("http://x:1", "m", None);
        cfg.set_context(usize::MAX);
        assert!(cfg.context_explicit());
        assert_eq!(cfg.context_tokens, MAX_CONTEXT_TOKENS);
        // The ledger still adds up at the ceiling: the reserve is what the
        // window does not get to spend on history.
        assert_eq!(
            cfg.history_budget() / 3 + cfg.request_reserve(),
            MAX_CONTEXT_TOKENS
        );
        assert!(cfg.history_budget() > 20_000_000);

        cfg.set_context(1);
        assert_eq!(cfg.context_tokens, 1_024);
        assert!(cfg.history_budget() > 0);
    }

    /// The window an endpoint advertises is untrusted too: a 1-token window
    /// would otherwise leave the caps above a zero budget.
    #[test]
    fn an_adopted_window_is_clamped_like_a_stated_one() {
        let mut cfg = Config::new("http://x:1", "m", None);
        assert!(
            cfg.adopt_context(1, WindowSource::Advertised),
            "raised to the floor, not ignored"
        );
        assert_eq!(cfg.context_tokens, 1_024);
        assert!(cfg.history_budget() > 0);
        assert!(
            !cfg.adopt_context(0, WindowSource::Advertised),
            "zero is still no answer"
        );
        assert!(
            !cfg.adopt_context(1, WindowSource::Advertised),
            "nothing changed"
        );

        let mut cfg = Config::new("http://x:1", "m", None);
        assert!(cfg.adopt_context(usize::MAX, WindowSource::Advertised));
        assert_eq!(cfg.context_tokens, MAX_CONTEXT_TOKENS);

        // An explicit window is never touched, whatever the endpoint claims.
        let mut cfg = Config::new("http://x:1", "m", None);
        cfg.set_context(8_192);
        assert!(!cfg.adopt_context(1, WindowSource::Advertised));
        assert!(!cfg.adopt_context(usize::MAX, WindowSource::Advertised));
        assert_eq!(cfg.context_tokens, 8_192);
    }

    /// The window follows the model at runtime, unless the human stated one.
    #[test]
    fn a_model_change_rederives_the_window() {
        let mut cfg = Config::new("http://x:1", "", None);
        assert_eq!(cfg.context_tokens, DEFAULT_CONTEXT_TOKENS);
        cfg.set_model("deepseek-v4-pro");
        assert_eq!(cfg.model, "deepseek-v4-pro");
        assert_eq!(cfg.context_tokens, 500_000, "the documented window");

        // A stated window survives every later model/provider change.
        cfg.set_context(8_192);
        cfg.set_model("deepseek-flash");
        assert_eq!(cfg.context_tokens, 8_192);

        // A window merely learned from the previous endpoint does not: a 4k
        // local server's answer must not survive `/provider deepseek`.
        let mut cfg = Config::new("http://x:1", "m", None);
        assert!(cfg.adopt_context(4_096, WindowSource::Advertised));
        cfg.provider = Provider::DeepSeek.row();
        cfg.rederive_context();
        assert_eq!(cfg.context_tokens, 120_000, "the new provider's default");
        assert_eq!(cfg.context_source, WindowSource::Table);
    }

    /// A provider named on the command line reaches its own endpoint; a URL
    /// named there makes the endpoint custom, so a stored provider's
    /// DeepSeek-only knobs never leak to it.
    #[test]
    fn a_named_provider_selects_its_endpoint_and_a_named_url_is_custom() {
        let base = || Config::new("http://rubendpc:8078", "m", None);

        // `--provider deepseek` with no URL anywhere: the flag wins the URL
        // too, instead of keeping the Custom default from the environment.
        let config = resolve_with(
            base(),
            &Overrides {
                provider: Some("deepseek".into()),
                ..Overrides::default()
            },
            &Overrides::default(),
            &UserConfig::default(),
            None,
        )
        .unwrap()
        .config;
        assert_eq!(config.provider.builtin, Some(Provider::DeepSeek));
        assert_eq!(config.base_url, "https://api.deepseek.com");

        // `--url localhost:11434` with a stored DeepSeek provider: the stored
        // provider does not own that URL, so its knobs do not apply.
        let config = resolve_with(
            base(),
            &Overrides {
                url: Some("http://localhost:11434".into()),
                ..Overrides::default()
            },
            &Overrides::default(),
            &home("deepseek", "", ""),
            Some(&stored("deepseek", "", "")),
        )
        .unwrap()
        .config;
        assert_eq!(config.base_url, "http://localhost:11434");
        assert_eq!(config.provider.builtin, Some(Provider::Custom));
        assert!(!config.thinking_enabled());
        assert_eq!(config.reasoning_effort(), None);

        // A provider named alongside the URL keeps its knobs.
        let config = resolve_with(
            base(),
            &Overrides {
                url: Some("http://localhost:11434".into()),
                provider: Some("deepseek".into()),
                ..Overrides::default()
            },
            &Overrides::default(),
            &UserConfig::default(),
            None,
        )
        .unwrap()
        .config;
        assert_eq!(config.base_url, "http://localhost:11434");
        assert_eq!(config.provider.builtin, Some(Provider::DeepSeek));
        assert_eq!(config.reasoning_effort(), Some("high"));
    }

    /// `MUSH_CONTEXT` is stated by a human: a typo is reported by name rather
    /// than silently running a different window.
    #[test]
    fn a_bad_context_environment_value_is_reported() {
        for value in ["abc", "-1", "0", "8k"] {
            assert_eq!(
                parse_context_env(value).unwrap_err(),
                format!("MUSH_CONTEXT needs a token count, got `{value}`")
            );
        }
        assert!(parse_context_env("").is_err(), "empty is not a count");
        assert_eq!(parse_context_env(" 8192 "), Ok(8_192));
    }

    /// A misspelled `MUSH_PROVIDER` must be reported, not quietly left at the
    /// default: `Custom`'s default endpoint is a LAN host, so a key meant for
    /// a hosted API would be sent there (finding A17).
    #[test]
    fn a_bad_provider_environment_value_is_reported() {
        let catalog = Catalog::builtin();
        let name = |row: ProviderRow| row.name;
        assert_eq!(
            parse_provider_env("deepseek", &catalog).map(name),
            Ok("deepseek".to_string())
        );
        assert_eq!(
            parse_provider_env(" CUSTOM ", &catalog).map(name),
            Ok("custom".to_string())
        );
        for value in ["openai", "openai-compatible", "claude"] {
            let error = parse_provider_env(value, &catalog).unwrap_err();
            assert!(error.contains(value), "{error}");
        }
    }

    /// The thinking knobs' environment spellings report a typo by name, the way
    /// `MUSH_CONTEXT` does: a value mush cannot use must never travel to an
    /// endpoint, and dropping it would send the provider's default instead of
    /// the setting the human stated.
    #[test]
    fn a_bad_effort_or_thinking_environment_value_is_reported() {
        assert_eq!(parse_effort_env("high"), Ok(ReasoningEffort::High));
        assert_eq!(parse_effort_env(" MAX "), Ok(ReasoningEffort::Max));
        let error = parse_effort_env("very").unwrap_err();
        assert!(
            error.contains("MUSH_REASONING_EFFORT") && error.contains("very"),
            "{error}"
        );

        assert_eq!(parse_thinking_env("on"), Ok(ThinkingMode::On));
        assert_eq!(parse_thinking_env("OFF"), Ok(ThinkingMode::Off));
        let error = parse_thinking_env("of").unwrap_err();
        assert!(
            error.contains("MUSH_THINKING") && error.contains("of"),
            "{error}"
        );
    }

    /// The vocabulary is exactly the three values DeepSeek documents, so every
    /// spelling from a wider one — including the deleted `none`/`off` and the
    /// `medium`, `minimal` and `xhigh` other vendors use — is refused by name
    /// rather than folded onto an effort the human did not ask for.
    #[test]
    fn an_effort_outside_the_vocabulary_is_refused_by_name() {
        for value in ["none", "off", "medium", "minimal", "xhigh"] {
            let error = ReasoningEffort::parse(value).unwrap_err();
            assert!(error.contains(value), "{error}");
            assert!(error.contains("low, high or max"), "{error}");
        }
    }

    /// The same rule one layer down: a hand-edited effort the human got wrong
    /// is named by startup instead of being sent, and instead of being ignored
    /// in favour of a default they were trying to overrule.
    #[test]
    fn a_bad_effort_in_the_home_config_is_reported() {
        let error = resolve_with(
            Config::new("http://x:1", "m", None),
            &Overrides::default(),
            &Overrides::default(),
            &UserConfig {
                reasoning_effort: Some("very".into()),
                ..UserConfig::default()
            },
            None,
        )
        .unwrap_err();
        assert!(error.contains("very"), "{error}");
        assert!(error.contains("home config"), "{error}");
    }
}
