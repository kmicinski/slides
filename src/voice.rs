//! Voice: one spoken sentence in, something happens to the deck.
//!
//! There is one pipeline, [`say`], and three ways into it — the mic in the
//! editor and on the phone page (`{"type":"say"}` over the deck's WebSocket,
//! `web/src/voice.ts`), `POST /api/decks/<name>/say`, and the MCP tool `say`
//! (`mcp.rs`). A sentence is handled by the first of these that takes it:
//!
//! 1. **The grammar** ([`parse`]) — instant, no model. Navigation ("go to
//!    slide 7", "next", "back to the beginning", "the slide about closures"),
//!    structure ("new slide called …", "title …", "bullet …", "speaker note
//!    …", "delete this slide"), "undo" / "scratch that", "accept" / "reject"
//!    for pending proposals, and handing over ("take over and …", "Claude, …").
//! 2. **The scribe** — everything else is dictation: a small fast model gets
//!    the slide under the pointer and the sentence and returns the slide
//!    rewritten (or says it was not meant for the deck, or that it is really
//!    a job for the agent). Its edits are the author's own words, so they
//!    apply directly — review mode is for tools — and "undo" takes them back.
//! 3. **The agent** (`agent.rs`) — "take over …" starts an ✦ Ask thread, which
//!    works through `/mcp` like any other question: in review mode its writes
//!    are proposals, settled by voice with "accept" / "reject".
//!
//! The deck has a **pointer**: the slide the author is on (`Inner::focus`).
//! Editors report their cursor's slide (`{"type":"at"}`); a navigation command
//! moves the pointer and every connection follows it (`{"type":"focus"}` — the
//! editor moves its cursor, a stand-alone live view turns the page). That is
//! also what lets a remote MCP client ask where the author is (`where_am_i`)
//! and take them somewhere (`goto_slide`).
//!
//! What a sentence led to is broadcast to the deck's connections as
//! `{"type":"voice","event":{kind, text, …}}`, so the bar on every open page
//! shows what was heard and done, whoever said it.

use crate::live::{Doc, Update, fnv1a};
use crate::mcp::{self, heading, regions};
use crate::review::{self, Anchor, BatchAction};
use crate::{Shared, agent};
use regex::Regex;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::process::Stdio;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;

/// What the microphone is for right now. Speech is ambiguous — "next" may be
/// a command or the first word of a sentence — and waiting to find out is what
/// makes a voice interface feel slow. So the author says which it is:
///
/// - **Navigate**: every word is a command. Nothing is written, so nothing
///   has to wait: "next", "back", "twelve", "closures" act as they are heard.
/// - **Dictate**: speech is written into the slide (the scribe); a callout
///   ("next slide", "scratch that") still cuts in.
/// - **Ask**: speech is a message to the agent, drafted aloud and sent with
///   "send" — the ✦ Ask tab, by voice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    #[default]
    Nav,
    Dictate,
    Ask,
}

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Mode::Nav => "nav",
            Mode::Dictate => "dictate",
            Mode::Ask => "ask",
        }
    }
    fn label(self) -> &'static str {
        match self {
            Mode::Nav => "navigating — next · back · slide 7 · a slide by its title",
            Mode::Dictate => "dictating — what you say is written on this slide",
            Mode::Ask => "asking — talk it through, then say “send”",
        }
    }
    /// "navigation", "dictate", "edit", "brainstorm" …
    fn of(word: &str) -> Option<Mode> {
        let w = word.to_lowercase();
        if w.starts_with("nav") {
            Some(Mode::Nav)
        } else if w.starts_with("dictat") || w.starts_with("edit") || w.starts_with("writ") {
            Some(Mode::Dictate)
        } else if w.starts_with("ask") || w.starts_with("brainstorm") || w.starts_with("chat") {
            Some(Mode::Ask)
        } else {
            None
        }
    }
}

const MODE_WORDS: &str = "navigation|navigate|navigating|nav|dictation|dictate|dictating|edit|editing|writing|ask|asking|brainstorm|brainstorming|chat";

/// Per-deck voice state (in memory; lives in `live::Inner`).
#[derive(Default)]
pub struct State {
    mode: Mode,
    /// Ask mode: the message being put together, sentence by sentence.
    draft: Vec<String>,
    /// Voice edits, newest last: the text before, and the hash of the text after.
    undo: Vec<Undo>,
    /// Dictation waiting for the scribe: (id, slide it was said on, the words).
    pending: Vec<(u64, usize, String)>,
    next_id: u64,
    /// Bumped by "scratch that" while the scribe is writing: its result is dropped.
    cancel: u64,
    /// The last few sentences and what came of them — the scribe's short memory.
    recent: VecDeque<(String, String)>,
    /// What was already carried out from the interim transcripts of the
    /// utterance now being spoken (see [`early`]).
    live: Option<Live>,
    /// The agent thread voice last talked to: a follow-up soon after continues it.
    thread: Option<(u32, Instant)>,
    /// One scribe call at a time per deck, in spoken order.
    scribe: Arc<tokio::sync::Mutex<()>>,
}

struct Live {
    /// The microphone's number for the utterance.
    utt: u64,
    done: Vec<Done>,
    /// Something done on trust was taken back: nothing more on trust this utterance.
    burned: bool,
    /// The mode it began in, which is the mode all of it is heard in.
    mode: Mode,
    at: Instant,
}

/// A command carried out before its sentence was finished.
#[derive(Clone)]
struct Done {
    cmd: Cmd,
    /// The slide the pointer was on, and where it went.
    from: usize,
    to: usize,
    /// It was the whole utterance so far (not a callout at the end of one).
    whole: bool,
}

struct Undo {
    before: String,
    after: u32,
    focus: usize,
    what: String,
}

// ---------------------------------------------------------------------------
// The grammar

#[derive(Debug, Clone, PartialEq)]
pub enum Target {
    Slide(usize),
    First,
    Last,
    Next(usize),
    Prev(usize),
    About(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    Goto(Target),
    NewSlide { title: Option<String>, vertical: bool },
    Title(String),
    Bullet { text: String, sub: bool },
    Note(String),
    Delete,
    Undo,
    Accept,
    Reject,
    Where,
    /// Turn the microphone off (the pages do it; nothing changes here).
    Stop,
    /// A job for the agent, in the author's words.
    Delegate(String),
    /// Switch what the microphone is for.
    Mode(Mode),
    /// Dictation: for the scribe.
    Free(String),
    Nothing,
}

fn re(p: &str) -> Regex {
    Regex::new(&format!("(?i)^(?:{p})$")).unwrap()
}

const GO: &str = r"(?:go|going|jump|skip|move|navigate|switch|flip|scroll|head|return|take me|bring me|get me|show me|show|open|let's go|go back|jump back|skip back|go ahead|go forward|jump ahead|skip ahead|back)";

struct Grammar {
    lead: Regex,
    filler: Regex,
    mode: Regex,
    slide_n: Regex,
    go_n: Regex,
    ordinal: Regex,
    first: Regex,
    first_bare: Regex,
    last: Regex,
    last_bare: Regex,
    next: Regex,
    next_n: Regex,
    prev: Regex,
    prev_n: Regex,
    about: Regex,
    find: Regex,
    about_bare: Regex,
    new_slide: Regex,
    title: [Regex; 3],
    bullet: Regex,
    point: Regex,
    note: Regex,
    delete: Regex,
    undo: Regex,
    accept: Regex,
    reject: Regex,
    place: Regex,
    stop: Regex,
    delegate: Regex,
}

static G: LazyLock<Grammar> = LazyLock::new(|| Grammar {
    // Throat-clearing before a command; stripped for matching only.
    lead: Regex::new(r"(?i)^(?:(?:ok(?:ay)?|alright|all right|um+|uh+|so|now|and|then|please|well|let's|let us|can you|could you|would you|i want to|i'd like to|i would like to|go ahead and)[,.]?\s+)+").unwrap(),
    filler: re(r"ok(?:ay)?|alright|all right|um+|uh+|hm+|so|well|yeah|yes|right|and|then|now"),
    mode: re(&format!(r"(?:(?:switch|go|change|back|return)\s+(?:back\s+)?to\s+|enter\s+|start\s+)?(?:the\s+)?(?P<w>{MODE_WORDS})(?P<mode>\s+mode)?")),
    slide_n: re(&format!(r"(?:{GO}\s+)?(?:(?:back|over|ahead|forward)\s+)?(?:to\s+|2\s+)?(?:the\s+)?slide\s+(?:number\s+)?(?P<n>.+)")),
    go_n: re(&format!(r"{GO}\s+(?:(?:back|over|ahead|forward)\s+)?to\s+(?:number\s+)?(?P<n>.+)")),
    ordinal: re(&format!(r"(?:{GO}\s+)?(?:(?:back|over|ahead|forward)\s+)?(?:to\s+)?the\s+(?P<o>[\w -]+?)\s+slide")),
    first: re(&format!(r"{GO}\s+(?:all the way\s+)?(?:back\s+)?to\s+(?:the\s+)?(?:very\s+)?(?:beginning|start|top|front|first slide|title slide|first one)(?:\s+of the (?:deck|slides|presentation|talk|lecture))?")),
    first_bare: re(r"(?:the\s+)?(?:first slide|title slide|start over|from the top|back to the (?:beginning|start|top))"),
    last: re(&format!(r"{GO}\s+(?:all the way\s+)?to\s+(?:the\s+)?(?:very\s+)?(?:end|last slide|final slide|bottom|last one)(?:\s+of the (?:deck|slides|presentation|talk|lecture))?")),
    last_bare: re(r"(?:the\s+)?(?:last slide|final slide)"),
    next: re(&format!(r"(?:{GO}\s+)?(?:to\s+)?(?:the\s+)?next(?:\s+(?:slide|one))?|(?:(?:go|move|skip|jump)\s+)?(?:forward|ahead|on)(?:\s+(?:a|one)\s+slide)?|advance|keep going|continue")),
    next_n: re(r"(?:(?:go|move|skip|jump)\s+)?(?:forward|ahead)\s+(?P<n>.+?)(?:\s+slides?)?"),
    prev: re(&format!(r"(?:{GO}\s+)?(?:to\s+)?(?:the\s+)?(?:previous|prior)(?:\s+(?:slide|one))?|(?:(?:go|move|skip|jump)\s+)?back(?:\s+(?:a|one)\s+slide)?|back up")),
    prev_n: re(r"(?:(?:go|move|skip|jump)\s+)?back\s+(?P<n>.+?)(?:\s+slides?)?"),
    about: re(&format!(r"(?:{GO}|find|search for|look for)\s+(?:(?:back|over)\s+)?(?:to\s+|for\s+)?(?:the\s+)?(?:slide|one|part|section|bit|place)\s+(?:about|on|titled|called|named|with|where|that says|that mentions|that talks about|which talks about|for|regarding|covering|that covers|introducing|that introduces)\s+(?P<q>.+)")),
    find: re(r"(?:find|search for|look for)\s+(?P<q>.+)"),
    // Called out with no verb: "the slide about closures".
    about_bare: re(r"the\s+(?:slide|one)\s+(?:about|on|titled|called|named|with|where|that says|that mentions|that talks about|which talks about|regarding|covering|that covers|introducing|that introduces)\s+(?P<q>.+)"),
    new_slide: re(r"(?P<lead>(?:(?:add|create|make|insert|start|give me|i need|we need|let's add|let's make|let's start|let's do)\s+)?(?:a\s+|an\s+|another\s+)?(?:new\s+|blank\s+|empty\s+)*)(?P<kind>sub[- ]?slide|vertical slide|slide below|slide underneath|slide)(?:\s+(?:here|after this(?: one)?|below|underneath))?(?:\s*(?:called|titled|named|about|on|for|with (?:the )?title)\s+(?P<t>.+))?"),
    title: [
        re(r"(?:the\s+)?(?:slide\s+)?(?:title|heading|headline)(?:\s+(?:of (?:this|the) slide\s+)?(?:is|should be|will be|becomes|to))?[:,]?\s+(?P<t>.+)"),
        re(r"(?:set|change|make|rename|update)\s+(?:the\s+)?(?:slide\s+)?(?:title|heading|headline)\s+(?:to\s+|as\s+|be\s+)?(?P<t>.+)"),
        re(r"(?:call|title|name|rename)\s+(?:it|this|this slide|the slide|this one)\s+(?:to\s+)?(?P<t>.+)"),
    ],
    bullet: re(r"(?:add\s+)?(?:a\s+|an\s+|another\s+|the\s+)?(?:new\s+|next\s+|first\s+|second\s+|third\s+|fourth\s+|fifth\s+|last\s+|final\s+)?(?P<k>sub[- ]?bullet(?: point)?|sub[- ]?point|nested bullet|indented bullet|bullet point|bullet)(?:\s+(?:that says|saying|is that|is|says))?[:,]?\s+(?P<t>.+)"),
    // "point" / "item" alone are ordinary words: they need a lead-in to be a command.
    point: re(r"(?:add\s+(?:a\s+|an\s+|another\s+)?|another\s+|(?:the\s+)?(?:next|first|second|third|fourth|fifth|last|final)\s+)(?:point|item)(?:\s+(?:that says|saying|is that|is|says))?[:,]?\s+(?P<t>.+)"),
    note: re(r"(?:add\s+(?:a\s+)?(?:speaker\s+|presenter\s+)?note|speaker notes?|presenter notes?|note to self)(?:\s+(?:that says|saying|that|is))?[:,]?\s+(?P<t>.+)"),
    delete: re(r"(?:delete|remove|kill|drop|get rid of|trash)\s+(?:this|the|that|the current)\s+slide"),
    undo: re(r"undo|undo that|undo it|scratch that|strike that|never ?mind|take that back|revert(?: that)?|cancel that|undo the last (?:thing|one|change|edit)"),
    accept: re(r"(?:yes[, ]+)?(?:accept|approve)(?:\s+(?:that|it|this|all|them|everything|all of (?:them|it)|the (?:changes?|proposals?|edits?)|all (?:the )?(?:changes|proposals|edits)))?|looks good|keep (?:that|it|them)"),
    reject: re(r"(?:no[, ]+)?(?:reject|discard|decline)(?:\s+(?:that|it|this|all|them|everything|all of (?:them|it)|the (?:changes?|proposals?|edits?)|all (?:the )?(?:changes|proposals|edits)))?|throw (?:that|it) away"),
    place: re(r"where am i|where are we|what slide (?:is this|am i on|are we on)|which slide (?:is this|am i on|are we on)"),
    stop: re(r"(?:stop|pause|quit) (?:listening|dictation|dictating|recording)|(?:mic|microphone) off|stop the mic"),
    delegate: re(r"(?P<how>(?:you\s+)?take over|take it from here|take it away|(?:hey\s+)?claude|hey\s+(?:cloud|clod|claud|clawed|agent)|ask (?:claude|the agent)(?: to)?|have (?:claude|the agent)|tell (?:claude|the agent)(?: to)?|get (?:claude|the agent) to)\b[,:.]?\s*(?P<r>.*)"),
});

/// A spoken number: digits, words up to the hundreds, ordinals, and the
/// homophones recognisers produce after "slide" ("slide to", "slide for").
pub fn number(s: &str) -> Option<usize> {
    let s = s.trim().to_lowercase();
    let s = s.trim_start_matches('#').trim();
    let digits = s.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    if !digits.is_empty()
        && digits.chars().all(|c| c.is_ascii_digit())
        && matches!(&s[digits.len()..], "" | "st" | "nd" | "rd" | "th")
    {
        return digits.parse().ok();
    }
    let mut total = 0usize;
    let mut any = false;
    for w in s.split(|c: char| c == ' ' || c == '-').filter(|w| !w.is_empty()) {
        let v = match w {
            "and" | "a" if any || w == "a" => continue,
            "zero" | "oh" => 0,
            "one" | "won" | "first" => 1,
            "two" | "to" | "too" | "second" => 2,
            "three" | "third" => 3,
            "four" | "for" | "fourth" => 4,
            "five" | "fifth" => 5,
            "six" | "sixth" => 6,
            "seven" | "seventh" => 7,
            "eight" | "ate" | "eighth" => 8,
            "nine" | "ninth" => 9,
            "ten" | "tenth" => 10,
            "eleven" | "eleventh" => 11,
            "twelve" | "twelfth" => 12,
            "thirteen" | "thirteenth" => 13,
            "fourteen" | "fourteenth" => 14,
            "fifteen" | "fifteenth" => 15,
            "sixteen" | "sixteenth" => 16,
            "seventeen" | "seventeenth" => 17,
            "eighteen" | "eighteenth" => 18,
            "nineteen" | "nineteenth" => 19,
            "twenty" | "twentieth" => 20,
            "thirty" | "thirtieth" => 30,
            "forty" | "fortieth" => 40,
            "fifty" | "fiftieth" => 50,
            "sixty" | "sixtieth" => 60,
            "seventy" | "seventieth" => 70,
            "eighty" | "eightieth" => 80,
            "ninety" | "ninetieth" => 90,
            "hundred" | "hundredth" => {
                total = total.max(1) * 100;
                any = true;
                continue;
            }
            _ => return None,
        };
        total += v;
        any = true;
    }
    any.then_some(total)
}

/// Trimmed, single-spaced, without the full stop a recogniser adds.
fn tidy(text: &str) -> String {
    let t = text.split_whitespace().collect::<Vec<_>>().join(" ");
    t.trim_matches(|c: char| c == '"' || c == '\u{201c}' || c == '\u{201d}')
        .trim_end_matches(['.', '!', '?', ',', ';', ':'])
        .trim()
        .to_string()
}

/// Dictated text as it goes on a slide: first letter capitalised.
fn sentence(s: &str) -> String {
    let s = tidy(s);
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => s,
    }
}

/// What a sentence means, as far as the grammar can tell; `Free` otherwise.
pub fn parse(text: &str) -> Cmd {
    let whole = tidy(text);
    if whole.is_empty() {
        return Cmd::Nothing;
    }
    let g = &*G;
    let t = g.lead.replace(&whole, "").trim().to_string();
    let t = t.strip_suffix(" please").unwrap_or(&t).trim();
    if t.is_empty() || g.filler.is_match(t) {
        return Cmd::Nothing;
    }
    let cap = |r: &Regex, name: &str| r.captures(t).and_then(|c| c.name(name).map(|m| m.as_str().trim().to_string()));

    // What the microphone is for. Said bare, only the words that mean nothing else.
    if let Some(c) = g.mode.captures(t)
        && (c.name("mode").is_some() || matches!(c["w"].to_lowercase().as_str(), "navigate" | "navigation" | "dictate" | "dictation" | "brainstorm" | "brainstorming"))
        && let Some(m) = Mode::of(&c["w"])
    {
        return Cmd::Mode(m);
    }

    // Navigation.
    if let Some(n) = cap(&g.slide_n, "n").or_else(|| cap(&g.go_n, "n")).and_then(|n| number(&n))
        && n > 0
    {
        return Cmd::Goto(Target::Slide(n));
    }
    if let Some(o) = cap(&g.ordinal, "o") {
        match o.to_lowercase().as_str() {
            "first" | "very first" | "title" | "opening" => return Cmd::Goto(Target::First),
            "last" | "very last" | "final" | "closing" => return Cmd::Goto(Target::Last),
            "next" | "following" => return Cmd::Goto(Target::Next(1)),
            "previous" | "prior" | "preceding" => return Cmd::Goto(Target::Prev(1)),
            o => {
                if let Some(n) = number(o).filter(|n| *n > 0) {
                    return Cmd::Goto(Target::Slide(n));
                }
            }
        }
    }
    if g.first.is_match(t) || g.first_bare.is_match(t) {
        return Cmd::Goto(Target::First);
    }
    if g.last.is_match(t) || g.last_bare.is_match(t) {
        return Cmd::Goto(Target::Last);
    }
    if g.next.is_match(t) {
        return Cmd::Goto(Target::Next(1));
    }
    if g.prev.is_match(t) {
        return Cmd::Goto(Target::Prev(1));
    }
    if let Some(n) = cap(&g.next_n, "n").and_then(|n| number(&n)) {
        return Cmd::Goto(Target::Next(n.max(1)));
    }
    if let Some(n) = cap(&g.prev_n, "n").and_then(|n| number(&n)) {
        return Cmd::Goto(Target::Prev(n.max(1)));
    }
    if let Some(q) = cap(&g.about, "q").or_else(|| cap(&g.find, "q")).or_else(|| cap(&g.about_bare, "q")) {
        // (lower case: the interim and the final transcript capitalise differently)
        return Cmd::Goto(Target::About(q.to_lowercase()));
    }

    // The rest of the fixed vocabulary.
    if g.undo.is_match(t) {
        return Cmd::Undo;
    }
    if g.accept.is_match(t) {
        return Cmd::Accept;
    }
    if g.reject.is_match(t) {
        return Cmd::Reject;
    }
    if g.place.is_match(t) {
        return Cmd::Where;
    }
    if g.stop.is_match(t) {
        return Cmd::Stop;
    }
    if g.delete.is_match(t) {
        return Cmd::Delete;
    }
    // (Claude Shannon is a person, not a request.)
    if let Some(c) = g.delegate.captures(t).filter(|c| !c["r"].to_lowercase().starts_with("shannon")) {
        let how = c["how"].to_lowercase();
        let rest = c["r"].trim();
        // "take over from here and …" reads best whole; "Claude, …" without the name.
        let request = if how.contains("take") {
            if rest.is_empty() {
                "Take over from here: continue this slide in the direction it is going.".to_string()
            } else {
                sentence(t)
            }
        } else if rest.is_empty() {
            return Cmd::Nothing;
        } else {
            sentence(rest)
        };
        return Cmd::Delegate(request);
    }
    if let Some(c) = g.new_slide.captures(t)
        && !c["lead"].trim().is_empty()
    {
        let kind = c["kind"].to_lowercase();
        return Cmd::NewSlide {
            title: c.name("t").map(|m| sentence(m.as_str())),
            vertical: kind != "slide",
        };
    }
    if let Some(text) = g.title.iter().find_map(|r| cap(r, "t")) {
        return Cmd::Title(sentence(&text));
    }
    if let Some(c) = g.bullet.captures(t) {
        // "add a bullet point": the bullet itself has not been said yet.
        if matches!(c["t"].trim().to_lowercase().as_str(), "point" | "points" | "item" | "here" | "please") {
            return Cmd::Nothing;
        }
        return Cmd::Bullet {
            text: sentence(&c["t"]),
            sub: c["k"].to_lowercase().starts_with("sub") || c["k"].to_lowercase().starts_with("nested") || c["k"].to_lowercase().starts_with("indented"),
        };
    }
    if let Some(text) = cap(&g.point, "t") {
        return Cmd::Bullet { text: sentence(&text), sub: false };
    }
    if let Some(text) = cap(&g.note, "t") {
        return Cmd::Note(sentence(&text));
    }
    Cmd::Free(whole)
}

// ---------------------------------------------------------------------------
// Callouts: a command dropped into the middle of talking
//
// "… closes over y. Next slide." The author does not stop, wait for the
// recogniser to finish the sentence, and then give a command: they call it
// out and keep going. So a short closed list of phrases is recognised
// *inside* a sentence — at the end of what has been heard so far, while the
// author is still talking — and carried out at once ([`early`]); the words
// before it are dictation for the slide they were said on.

/// A callout inside a sentence: words `start..end` of it, and what it asks for.
#[derive(Debug, Clone, PartialEq)]
struct Call {
    start: usize,
    end: usize,
    cmd: Cmd,
    /// It can only mean this ("next slide"). Otherwise ("slide 1…2", "go to
    /// the top…") it waits for a pause before it is believed.
    sure: bool,
}

const NUM: &str = r"\d{1,3}|(?:twenty|thirty|forty|fifty|sixty|seventy|eighty|ninety)(?: (?:one|two|three|four|five|six|seven|eight|nine))?|one|two|three|four|five|six|seven|eight|nine|ten|eleven|twelve|thirteen|fourteen|fifteen|sixteen|seventeen|eighteen|nineteen";

static CALL: LazyLock<Regex> = LazyLock::new(|| {
    let verb = r"(?:(?:let's |lets |let us )?(?:go|going|jump|skip|move|moving|flip|take me|bring me)(?: back| on| ahead| forward| over)?(?: to)?(?: the)? |back to (?:the )?|on to (?:the )?|onto (?:the )?)";
    Regex::new(&format!(
        r"\b(?:{verb}(?:(?P<n1>next slide)|(?P<p1>previous slide|prior slide)|(?P<f1>first slide|title slide|beginning|start|top)|(?P<l1>last slide|final slide|end)|slide (?:number )?(?P<s1>{NUM}))|(?P<n2>next slide)|(?P<p2>previous slide|prior slide)|(?P<f2>first slide|title slide)|(?P<l2>last slide|final slide)|slide (?:number )?(?P<s2>{NUM})|(?P<b>go back(?: (?:a|one) slide)?|back (?:a|one) slide)|(?P<f>(?:go|move|skip) (?:forward|ahead)(?: (?:a|one) slide)?)|(?P<u>scratch that|strike that|take that back|undo that)|(?P<m>(?:{MODE_WORDS}) mode))\b"
    ))
    .unwrap()
});

/// After one of these the phrase is part of a sentence ("on the next slide",
/// "see slide 7", "we need to go back"), not a callout.
const NOT_AFTER: &[&str] = &[
    "the", "a", "an", "this", "that", "these", "those", "on", "in", "of", "my", "our", "your", "each", "every", "per", "one", "from", "see", "saw", "to", "at", "for", "by", "with", "is", "was",
    "no", "any", "which", "what", "whose", "last", "next", "first", "previous", "same", "another", "other", "new", "blank", "empty", "title", "called", "titled", "named", "sub", "vertical",
];

/// Finds `re` in `text` read as lower-case words without punctuation (what a
/// recogniser adds varies). `what` says what a match asks for, whether it can
/// mean nothing else, and whether it only counts after an innocent word.
fn scan<'t>(text: &'t str, re: &Regex, what: impl Fn(&regex::Captures) -> Option<(Cmd, bool, bool)>) -> (Vec<&'t str>, Vec<Call>) {
    let words: Vec<&str> = text.split_whitespace().collect();
    let mut norm = String::new();
    let mut at: Vec<(usize, usize)> = Vec::new(); // (offset in `norm`, index in `words`)
    for (i, w) in words.iter().enumerate() {
        let n = w.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase().replace('\u{2019}', "'");
        if n.is_empty() {
            continue;
        }
        if !norm.is_empty() {
            norm.push(' ');
        }
        at.push((norm.len(), i));
        norm.push_str(&n);
    }
    let mut calls = Vec::new();
    for c in re.captures_iter(&norm) {
        let m = c.get(0).unwrap();
        let first = at.partition_point(|(b, _)| *b <= m.start()) - 1;
        let after = at.partition_point(|(b, _)| *b < m.end());
        if at[first].0 != m.start() {
            continue;
        }
        let Some((cmd, sure, guarded)) = what(&c) else { continue };
        if guarded && first > 0 && NOT_AFTER.contains(&&norm[at[first - 1].0..at[first].0 - 1]) {
            continue;
        }
        calls.push(Call {
            start: at[first].1,
            end: at.get(after).map_or(words.len(), |a| a.1),
            cmd,
            sure,
        });
    }
    (words, calls)
}

/// The words of `text`, and the callouts among them (Dictate and Ask modes).
fn callouts(text: &str) -> (Vec<&str>, Vec<Call>) {
    scan(text, &CALL, |c| {
        let has = |n: &str| c.name(n).is_some();
        let names_slide = |n: &str| c.name(n).is_some_and(|m| m.as_str().contains("slide"));
        Some(if let Some(m) = c.name("m") {
            (Cmd::Mode(Mode::of(m.as_str())?), true, false)
        } else if has("n1") || has("n2") || has("f") {
            (Cmd::Goto(Target::Next(1)), true, true)
        } else if has("p1") || has("p2") || has("b") {
            (Cmd::Goto(Target::Prev(1)), true, true)
        } else if has("f1") || has("f2") {
            (Cmd::Goto(Target::First), has("f2") || names_slide("f1"), true)
        } else if has("l1") || has("l2") {
            (Cmd::Goto(Target::Last), has("l2") || names_slide("l1"), true)
        } else if has("u") {
            (Cmd::Undo, false, false)
        } else {
            match c.name("s1").or(c.name("s2")).and_then(|m| number(m.as_str())) {
                Some(n) if n > 0 => (Cmd::Goto(Target::Slide(n)), false, true),
                _ => return None,
            }
        })
    })
}

/// Navigate mode: nothing is dictation, so the bare words count — "next",
/// "back", "last", "twelve" — and so does every one of them in a row.
static NAV: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"\b(?:(?P<m>(?:{MODE_WORDS}) mode|navigate|navigation|dictate|dictation|brainstorm|brainstorming)|(?P<f>(?:(?:go |back |jump |skip )+to )?(?:the )?(?:very )?first(?: slide| one| page)?|(?:(?:go |back |jump |skip )+to )?the (?:very )?(?:beginning|start|top)|beginning|title slide)|(?P<l>(?:(?:go |jump |skip )+to )?(?:the )?(?:very )?last(?: slide| one| page)?|(?:(?:go |jump |skip )+to )?the (?:very )?end|final slide)|(?:(?:go |jump |skip |back )+to )?(?:the )?(?:slide|page|number)(?: number)? (?P<s>{NUM}|to|too|for|won|ate)|(?:go |jump |skip )?back (?P<pb>{NUM})(?: slides?)?|(?:go |jump |skip )?(?:forward|ahead) (?P<nf>{NUM})(?: slides?)?|(?P<n>(?:go |move |skip )?(?:to )?(?:the )?next(?: slide| one| page)?|(?:go |move |skip )?(?:forward|ahead)|go on|move on|advance|continue|keep going)|(?P<p>(?:go |move |skip )?(?:to )?(?:the )?(?:previous|prior)(?: slide| one| page)?|(?:go |move |skip |jump )?back(?: up| (?:a|one) slide| one)?)|(?P<d>{NUM})(?: slide)?|(?P<u>undo(?: that| it)?|scratch that|take that back))\b"
    ))
    .unwrap()
});

fn nav_calls(text: &str) -> Vec<Call> {
    let bare = std::cell::Cell::new(0usize);
    let (words, mut calls) = scan(text, &NAV, |c| {
        let has = |n: &str| c.name(n).is_some();
        let num = |n: &str| c.name(n).and_then(|m| number(m.as_str())).filter(|n| *n > 0);
        Some(if let Some(m) = c.name("m") {
            (Cmd::Mode(Mode::of(m.as_str())?), true, false)
        } else if has("f") {
            (Cmd::Goto(Target::First), true, false)
        } else if has("l") {
            (Cmd::Goto(Target::Last), true, false)
        } else if has("s") {
            (Cmd::Goto(Target::Slide(num("s")?)), false, false)
        } else if has("pb") {
            (Cmd::Goto(Target::Prev(num("pb")?)), false, false)
        } else if has("nf") {
            (Cmd::Goto(Target::Next(num("nf")?)), false, false)
        } else if has("n") {
            (Cmd::Goto(Target::Next(1)), true, false)
        } else if has("p") {
            (Cmd::Goto(Target::Prev(1)), true, false)
        } else if has("u") {
            (Cmd::Undo, false, false)
        } else {
            // A number on its own: marked, and dropped below unless it is all that was said.
            bare.set(bare.get() + 1);
            (Cmd::Goto(Target::Slide(num("d")?)), false, true)
        })
    });
    // "part two of the proof" is a slide by its title, not slide 2: a bare
    // number is a command only when nothing but commands was said.
    let covered: usize = calls.iter().map(|c| c.end - c.start).sum();
    if bare.get() > 0 && covered < words.len() {
        let all = scan(text, &NAV, |c| c.name("d").map(|_| (Cmd::Nothing, false, false))).1;
        calls.retain(|c| !all.iter().any(|b| b.start == c.start));
    }
    calls
}

/// How many of `calls` close the sentence: nothing but callouts after them.
fn closing(calls: &[Call], words: usize) -> usize {
    let (mut end, mut n) = (words, 0);
    for c in calls.iter().rev() {
        if c.end != end {
            break;
        }
        end = c.start;
        n += 1;
    }
    n
}

// ---------------------------------------------------------------------------
// Slide surgery for the fixed vocabulary. Each takes a slide's source (as
// `get_slide` gives it) and returns the new source.

/// Lines of `src` with whether each is inside a fenced code block.
fn fenced(src: &str) -> Vec<(&str, bool)> {
    let mut inside = false;
    src.lines()
        .map(|l| {
            let fence = l.trim_start().starts_with("```") || l.trim_start().starts_with("~~~");
            let was = inside;
            if fence {
                inside = !inside;
            }
            (l, was || fence)
        })
        .collect()
}

/// Splits a slide at its `Note:` line: (body, notes including that line).
fn split_notes(src: &str) -> (String, String) {
    let lines = fenced(src);
    match lines.iter().position(|(l, code)| !code && l.starts_with("Note:")) {
        Some(i) => (
            lines[..i].iter().map(|(l, _)| *l).collect::<Vec<_>>().join("\n"),
            lines[i..].iter().map(|(l, _)| *l).collect::<Vec<_>>().join("\n"),
        ),
        None => (src.to_string(), String::new()),
    }
}

fn join_notes(body: &str, notes: &str) -> String {
    let body = body.trim_end_matches('\n');
    if notes.is_empty() {
        body.to_string()
    } else if body.trim().is_empty() {
        notes.to_string()
    } else {
        format!("{body}\n\n{notes}")
    }
}

pub fn set_title(src: &str, title: &str) -> String {
    let lines = fenced(src);
    if let Some(i) = lines.iter().position(|(l, code)| !code && l.trim_start().starts_with('#')) {
        let hashes: String = lines[i].0.trim_start().chars().take_while(|c| *c == '#').collect();
        let mut out: Vec<String> = lines.iter().map(|(l, _)| l.to_string()).collect();
        out[i] = format!("{hashes} {title}");
        return out.join("\n");
    }
    // No heading yet: it goes after the slide's leading comments (`<!-- .slide: … -->`).
    let at = lines
        .iter()
        .position(|(l, _)| !(l.trim().is_empty() || (l.trim_start().starts_with("<!--") && l.trim_end().ends_with("-->"))))
        .unwrap_or(lines.len());
    let mut out: Vec<String> = lines.iter().map(|(l, _)| l.to_string()).collect();
    let rest_empty = out[at..].iter().all(|l| l.trim().is_empty());
    out.insert(at, format!("# {title}"));
    if !rest_empty {
        out.insert(at + 1, String::new());
    }
    out.join("\n").trim_end_matches('\n').to_string()
}

static ITEM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(\s*)([-*+]|\d+[.)])\s+").unwrap());

pub fn add_bullet(src: &str, text: &str, sub: bool) -> String {
    let (body, notes) = split_notes(src);
    let body = body.trim_end().to_string();
    let lines: Vec<&str> = body.lines().collect();
    // The list the slide ends with, if it ends with one.
    let mut first = lines.len();
    while first > 0 && (ITEM.is_match(lines[first - 1]) || (first < lines.len() && lines[first - 1].starts_with("  ") && !lines[first - 1].trim().is_empty())) {
        first -= 1;
    }
    let block = &lines[first..];
    let item = match block.iter().find_map(|l| ITEM.captures(l)) {
        Some(top) => {
            let indent = block.iter().filter_map(|l| ITEM.captures(l)).map(|c| c[1].len()).min().unwrap_or(0);
            let marker = &top[2];
            let ordered = marker.ends_with(['.', ')']);
            let last = block.iter().rev().find_map(|l| ITEM.captures(l)).unwrap();
            if sub {
                // Under the last top-level item; beside its siblings if it already has some.
                let deep = if last[1].len() > indent { last[1].len() } else { indent + if ordered { 3 } else { 2 } };
                format!("\n{}- {text}", " ".repeat(deep))
            } else if ordered {
                let n = block.iter().filter_map(|l| ITEM.captures(l)).filter(|c| c[1].len() == indent).count() + 1;
                format!("\n{}{n}{} {text}", " ".repeat(indent), &marker[marker.len() - 1..])
            } else {
                format!("\n{}{marker} {text}", " ".repeat(indent))
            }
        }
        None if body.trim().is_empty() => format!("- {text}"),
        None => format!("\n\n- {text}"),
    };
    join_notes(&format!("{body}{item}"), &notes)
}

pub fn add_note(src: &str, text: &str) -> String {
    let (body, notes) = split_notes(src);
    if notes.is_empty() {
        join_notes(&body, &format!("Note:\n{text}"))
    } else {
        join_notes(&body, &format!("{}\n{text}", notes.trim_end()))
    }
}

// ---------------------------------------------------------------------------
// The pointer

/// Where the pointer is, for messages and replies.
#[derive(Clone, serde::Serialize)]
pub struct Place {
    pub slide: usize,
    pub of: usize,
    /// Zero-based column and row, as reveal.js counts them.
    pub h: usize,
    pub v: usize,
    /// First source line of the slide.
    pub line: usize,
    pub heading: String,
}

impl Place {
    pub fn label(&self) -> String {
        if self.heading.is_empty() {
            format!("slide {} of {}", self.slide, self.of)
        } else {
            format!("slide {} of {} · {}", self.slide, self.of, self.heading)
        }
    }
}

fn place_in(text: &str, slide: usize) -> Place {
    let all = regions(text);
    let slide = slide.clamp(1, all.len().max(1));
    match all.get(slide - 1) {
        Some(r) => Place {
            slide,
            of: all.len(),
            h: r.column - 1,
            v: r.row - 1,
            line: r.line,
            heading: heading(&text[r.start..r.end]).unwrap_or_default(),
        },
        None => Place { slide: 1, of: 0, h: 0, v: 0, line: 1, heading: String::new() },
    }
}

impl Doc {
    /// The slide the author is on, 1-based.
    pub fn place(&self) -> Place {
        let g = self.lock();
        place_in(&g.text, g.focus)
    }

    fn place_at(&self, slide: usize) -> Place {
        place_in(&self.lock().text, slide)
    }

    /// Moves the pointer. `explicit`: someone asked to go there (voice, a
    /// tool) and every page follows; otherwise an editor is reporting where
    /// its cursor went (`origin`), which only pages without a cursor follow.
    pub fn set_focus(&self, slide: usize, explicit: bool, origin: u64) -> Place {
        let mut g = self.lock();
        let place = place_in(&g.text, slide);
        let moved = g.focus != place.slide;
        g.focus = place.slide;
        if moved || explicit {
            let _ = g.tx.send(Arc::new(Update::Focus { place: place.clone(), explicit, origin }));
        }
        place
    }

    pub fn voice_event(&self, event: Value) {
        let g = self.lock();
        let _ = g.tx.send(Arc::new(Update::Voice(Arc::new(event))));
    }

    /// Whether anything is connected to see the pointer move.
    pub fn watched(&self) -> bool {
        self.lock().tx.receiver_count() > 0
    }

    /// Changes the deck as a voice edit: applied directly, undoable by "undo".
    /// `f` maps the current text to the new one.
    fn voice_edit(&self, what: &str, f: impl FnOnce(&str) -> Result<String, String>) -> Result<(), String> {
        let (mut before, mut after) = (String::new(), 0);
        self.update(0, |t| {
            let next = f(t)?;
            before = t.to_string();
            after = fnv1a(&next);
            Ok::<_, String>(next)
        })?;
        let mut g = self.lock();
        let focus = g.focus;
        g.voice.undo.push(Undo { before, after, focus, what: what.to_string() });
        let n = g.voice.undo.len();
        if n > 60 {
            g.voice.undo.drain(..n - 60);
        }
        Ok(())
    }

    /// Rewrites one slide's source as a voice edit.
    fn voice_edit_slide(&self, slide: usize, what: &str, f: impl FnOnce(&str) -> Result<String, String>) -> Result<(), String> {
        self.voice_edit(what, |t| {
            let srcs = review::sources(t);
            let src = srcs.get(slide.wrapping_sub(1)).ok_or_else(|| format!("no slide {slide}"))?;
            let next = f(src)?;
            mcp::replace_slide(t, slide, &next)
        })
    }

    /// Takes back the last voice edit, if the deck is still as it left it.
    fn voice_undo(&self) -> Result<String, String> {
        let u = self.lock().voice.undo.pop().ok_or("nothing to undo")?;
        let restored = self.update(0, |t| if fnv1a(t) == u.after { Ok(u.before.clone()) } else { Err(()) });
        if restored.is_err() {
            // Someone typed since: the older entries no longer line up either.
            self.lock().voice.undo.clear();
            return Err("the deck was edited since — undo it in the editor (⌘Z)".into());
        }
        self.set_focus(u.focus, true, 0);
        Ok(u.what)
    }
}

/// The deck a tool means when it names none: the one last worked on by
/// voice or in an editor, else the most recently edited.
pub fn active_deck(app: &Shared) -> Option<String> {
    let docs = app.docs.lock().unwrap();
    if let Some(name) = app.active.lock().unwrap().as_ref()
        && docs.contains_key(name)
    {
        return Some(name.clone());
    }
    crate::live::by_recency(docs.iter()).first().map(|(n, _)| (*n).clone())
}

pub fn touch(app: &Shared, deck: &str) {
    let mut a = app.active.lock().unwrap();
    if a.as_deref() != Some(deck) {
        *a = Some(deck.to_string());
    }
}

// ---------------------------------------------------------------------------
// Finding a slide by what it is about

const STOP: &[&str] = &["the", "a", "an", "of", "on", "in", "to", "and", "or", "for", "with", "we", "i", "is", "are", "it", "that", "this", "about", "slide", "slides", "talk", "talks", "talked", "where", "one", "part", "do", "does", "how", "what", "our", "my"];

fn words(s: &str) -> Vec<String> {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty() && !STOP.contains(w))
        .map(|w| w.trim_end_matches('s').to_string())
        .filter(|w| !w.is_empty())
        .collect()
}

fn word_in(w: &str, set: &[String]) -> bool {
    set.iter().any(|x| x == w || (w.len() >= 4 && x.starts_with(w)) || (x.len() >= 4 && w.starts_with(x.as_str())))
}

/// The slide `query` most plausibly names, when one stands out: its heading
/// counts three times its body. `None` when nothing matches or it is a toss-up.
pub fn find_slide(text: &str, query: &str, from: usize) -> Option<usize> {
    let q = words(query);
    if q.is_empty() {
        return None;
    }
    // (slide, score, how many of the words it has at all)
    let mut scores: Vec<(usize, usize, usize)> = review::sources(text)
        .iter()
        .enumerate()
        .map(|(i, src)| {
            let head = words(&heading(src).unwrap_or_default());
            let body = words(src);
            let hits: Vec<usize> = q.iter().map(|w| if word_in(w, &head) { 3 } else if word_in(w, &body) { 1 } else { 0 }).collect();
            (i + 1, hits.iter().sum(), hits.iter().filter(|h| **h > 0).count())
        })
        .filter(|(_, s, _)| *s > 0)
        .collect();
    // Ties go to the first such slide from the pointer on, then the first in the deck.
    scores.sort_by_key(|(i, s, _)| (std::cmp::Reverse(*s), *i < from, *i));
    let (best, score, found) = *scores.first()?;
    let full = 3 * q.len();
    let runner = scores.get(1).map_or(0, |(_, s, _)| *s);
    // Every word in a heading; or every word somewhere (or most of the
    // heading's weight) and clearly ahead of the next candidate.
    (score == full || ((found == q.len() || score * 2 >= full) && score > runner)).then_some(best)
}

// ---------------------------------------------------------------------------
// The pipeline

/// What became of a sentence. `text` is short and fit to show or speak.
pub struct Reply {
    pub ok: bool,
    /// goto | edit | new_slide | delete | undo | accept | reject | agent | where | stop | ignored | error | dup
    pub action: &'static str,
    pub text: String,
}

impl Reply {
    fn ok(action: &'static str, text: impl Into<String>) -> Reply {
        Reply { ok: true, action, text: text.into() }
    }
    fn err(text: impl Into<String>) -> Reply {
        Reply { ok: false, action: "error", text: text.into() }
    }
}

fn reply_json(doc: &Doc, r: &Reply) -> Value {
    let p = doc.place();
    let mode = doc.lock().voice.mode.name();
    json!({ "kind": "did", "ok": r.ok, "action": r.action, "text": r.text, "slide": p.slide, "of": p.of, "heading": p.heading, "mode": mode })
}

impl Doc {
    /// What a page needs to know when it connects: the mode, and a draft in progress.
    pub fn voice_hello(&self) -> Value {
        let g = self.lock();
        json!({ "kind": "mode", "mode": g.voice.mode.name(), "draft": g.voice.draft.join(" ") })
    }
}

fn set_mode(doc: &Doc, mode: Mode) -> Reply {
    doc.lock().voice.mode = mode;
    doc.voice_event(doc.voice_hello());
    Reply::ok("mode", mode.label())
}

/// How a sentence arrived.
#[derive(Default, Clone, Copy)]
pub struct How {
    /// The speaker may not have finished: see [`early`].
    pub interim: bool,
    /// (interim) …but has paused: nothing more was heard for a moment.
    pub settled: bool,
    /// The microphone's number for this utterance, so that its final
    /// transcript meets what its interim ones already did.
    pub utt: Option<u64>,
    /// Said into a page's microphone: the deck's [`Mode`] decides what it is
    /// for. A tool's sentence gets the whole pipeline, whatever the mode.
    pub modal: bool,
}

/// One whole sentence, from anywhere.
pub async fn say(app: Shared, doc: Doc, deck: String, text: String, interim: bool) -> Value {
    hear(app, doc, deck, text, How { interim, settled: interim, utt: None, modal: false }).await
}

fn dup() -> Value {
    json!({ "kind": "did", "ok": true, "action": "dup", "text": "" })
}

/// Carries out a navigation (or "scratch that") now and tells the pages.
/// `None`: it cannot be done from here — the final transcript will say why.
fn carry_out(doc: &Doc, cmd: &Cmd) -> Option<(usize, usize)> {
    let here = doc.place();
    let reply = match cmd {
        Cmd::Goto(t) => go(doc, t, &here).filter(|r| r.ok)?,
        Cmd::Undo => undo(doc),
        Cmd::Mode(m) => set_mode(doc, *m),
        _ => return None,
    };
    doc.voice_event(reply_json(doc, &reply));
    Some((here.slide, doc.place().slide))
}

/// An interim transcript: what has been heard of an utterance so far. This is
/// where the microphone gets its speed — a callout is carried out the moment
/// it is heard, not when the recogniser decides the sentence is over (a
/// second or more later):
///
/// - a callout at the end of what has been said ("… closes over y next
///   slide") — at once if it can mean nothing else, after a pause otherwise;
/// - an utterance that is, so far, nothing but a command of the grammar —
///   "next", "back", "go to slide 7", "the slide about closures", "undo" —
///   after a pause, on trust: if the speaker goes on ("next we define …")
///   the pointer is put back.
///
/// The final transcript ([`hear`]) then finds these already done.
pub fn early(app: &Shared, doc: &Doc, deck: &str, text: &str, how: How) {
    touch(app, deck);
    warm();
    let utt = how.utt.unwrap_or(0);
    let (mut done, burned, mode) = {
        let mut g = doc.lock();
        if g.voice.live.as_ref().is_none_or(|l| l.utt != utt || l.at.elapsed() > Duration::from_secs(90)) {
            let mode = if how.modal { g.voice.mode } else { Mode::Dictate };
            g.voice.live = Some(Live { utt, done: Vec::new(), burned: false, mode, at: Instant::now() });
        }
        let l = g.voice.live.as_mut().unwrap();
        l.at = Instant::now();
        (l.done.clone(), l.burned, l.mode)
    };
    let mut burn = false;
    if mode == Mode::Nav {
        early_nav(doc, text, how, &mut done);
        let mut g = doc.lock();
        if let Some(l) = g.voice.live.as_mut().filter(|l| l.utt == utt) {
            l.done = done;
        }
        return;
    }
    let whole = parse(text);
    let (words, calls) = callouts(text);
    let last_closes = closing(&calls, words.len()) > 0;

    if let [d] = done.as_slice()
        && d.whole
        && whole != d.cmd
        && calls.first().map(|c| &c.cmd) != Some(&d.cmd)
    {
        // Taken on trust at a pause, and the speaker went on to say something else.
        if matches!(d.cmd, Cmd::Goto(_)) {
            doc.set_focus(d.from, true, 0);
        }
        done.clear();
        burn = true;
    } else if done.is_empty() && !burned && (matches!(whole, Cmd::Goto(_) | Cmd::Mode(_)) || (whole == Cmd::Undo && mode != Mode::Ask)) {
        // The utterance so far is a command and nothing else.
        let sure = matches!(calls.as_slice(), [c] if c.sure && c.start == 0 && c.end == words.len());
        if (sure || how.settled)
            && let Some((from, to)) = carry_out(doc, &whole)
        {
            done.push(Done { cmd: whole, from, to, whole: true });
        }
    }
    if !burn && last_closes {
        if calls.len() > done.len() {
            // Callouts not yet acted on, at the end of what has been said.
            let fresh = done.len().max(calls.len() - closing(&calls, words.len()));
            for c in &calls[fresh..] {
                // "… scratch that" takes back words that have not been sent yet: the final transcript's business.
                if c.cmd == Cmd::Undo || !(c.sure || how.settled) {
                    break;
                }
                let Some((from, to)) = carry_out(doc, &c.cmd) else { break };
                done.push(Done { cmd: c.cmd.clone(), from, to, whole: false });
            }
        } else if calls.len() == done.len()
            && let (Some(c), Some(d)) = (calls.last(), done.last().cloned())
            && c.cmd != d.cmd
            && (c.sure || how.settled)
        {
            // Heard better since: "slide 1" has become "slide 12".
            if matches!(c.cmd, Cmd::Goto(Target::Next(_) | Target::Prev(_))) {
                doc.set_focus(d.from, true, 0);
            }
            done.pop();
            if let Some((_, to)) = carry_out(doc, &c.cmd) {
                done.push(Done { cmd: c.cmd.clone(), from: d.from, to, whole: d.whole });
            }
        }
    }
    let mut g = doc.lock();
    if let Some(l) = g.voice.live.as_mut().filter(|l| l.utt == utt) {
        l.done = done;
        l.burned |= burn;
    }
}

/// Navigate mode: a slide by what it is about. A phrase with "about" in it
/// is taken at its word; anything else has to be in a slide's title.
fn search(doc: &Doc, text: &str) -> Option<usize> {
    let (q, titled) = match parse(text) {
        Cmd::Goto(Target::About(q)) => (q, false),
        Cmd::Free(t) => (t, true),
        _ => return None,
    };
    let deck = doc.text();
    let n = find_slide(&deck, &q, doc.place().slide)?;
    if titled {
        let title = words(&place_in(&deck, n).heading);
        if !words(&q).iter().any(|w| word_in(w, &title)) {
            return None;
        }
    }
    Some(n)
}

fn went(doc: &Doc, n: usize) -> Reply {
    let r = Reply::ok("goto", doc.set_focus(n, true, 0).label());
    doc.voice_event(reply_json(doc, &r));
    r
}

/// Navigate mode, while the author is still talking: every command is
/// carried out as it is heard — "next … next … back" is three moves, each on
/// its word. Only a number waits for a pause ("slide 1" may become "slide
/// 12"), and so does a slide named by its title.
fn early_nav(doc: &Doc, text: &str, how: How, done: &mut Vec<Done>) {
    let calls = nav_calls(text);
    if calls.is_empty() {
        let searched = done.is_empty() || matches!(done.as_slice(), [d] if d.whole);
        if !how.settled || !searched {
            return;
        }
        let Some(n) = search(doc, text) else { return };
        if done.first().is_some_and(|d| d.to == n) {
            return;
        }
        let from = done.first().map_or_else(|| doc.place().slide, |d| d.from);
        went(doc, n);
        *done = vec![Done { cmd: Cmd::Goto(Target::Slide(n)), from, to: n, whole: true }];
        return;
    }
    if let [d] = done.as_slice()
        && d.whole
    {
        // What looked like a title has turned out to be commands.
        doc.set_focus(d.from, true, 0);
        done.clear();
    }
    if calls.len() > done.len() {
        for c in &calls[done.len()..] {
            if !(c.sure || how.settled) {
                break;
            }
            let Some((from, to)) = carry_out(doc, &c.cmd) else { break };
            done.push(Done { cmd: c.cmd.clone(), from, to, whole: false });
        }
    } else if calls.len() == done.len()
        && let (Some(c), Some(d)) = (calls.last(), done.last().cloned())
        && c.cmd != d.cmd
        && (c.sure || how.settled)
        && matches!(d.cmd, Cmd::Goto(_))
    {
        // Heard better since: "slide 1" has become "slide 12".
        if matches!(c.cmd, Cmd::Goto(Target::Next(_) | Target::Prev(_))) {
            doc.set_focus(d.from, true, 0);
        }
        done.pop();
        if let Some((_, to)) = carry_out(doc, &c.cmd) {
            done.push(Done { cmd: c.cmd.clone(), from: d.from, to, whole: false });
        }
    }
}

/// Navigate mode, the finished sentence: whatever its interim transcripts
/// have not already done. Nothing is ever written to the deck from here.
async fn heard_nav(app: &Shared, doc: &Doc, deck: &str, text: &str, whole: Cmd, done: Vec<Done>) -> Value {
    let calls = nav_calls(text);
    let back = |done: &[Done]| {
        if let Some(d) = done.iter().find(|d| matches!(d.cmd, Cmd::Goto(_))) {
            doc.set_focus(d.from, true, 0);
        }
    };
    if calls.is_empty() {
        let here = doc.place();
        let reply = match whole {
            Cmd::Nothing => return json!({ "kind": "did", "ok": true, "action": "ignored", "text": "" }),
            Cmd::Accept | Cmd::Reject | Cmd::Where | Cmd::Stop | Cmd::Undo | Cmd::Mode(_) => run(app, doc, deck, whole, text, here).await,
            _ => match search(doc, text) {
                Some(n) if done.first().is_some_and(|d| d.to == n) => return dup(),
                Some(n) => return reply_json(doc, &went(doc, n)),
                None => {
                    back(&done);
                    Reply { ok: true, action: "ignored", text: "navigating — no slide with that title. Say “dictate” to write.".into() }
                }
            },
        };
        let v = reply_json(doc, &reply);
        doc.voice_event(v.clone());
        return v;
    }
    // The commands in the sentence, less those already carried out.
    let mut k = done.len();
    if done.len() > calls.len() || done.iter().zip(&calls).any(|(d, c)| d.cmd != c.cmd) {
        if !matches!(calls[0].cmd, Cmd::Goto(Target::Slide(_) | Target::First | Target::Last)) {
            back(&done);
        }
        k = 0;
    }
    let mut last = None;
    for c in &calls[k..] {
        let here = doc.place();
        let r = match &c.cmd {
            Cmd::Goto(t) => go(doc, t, &here).unwrap_or_else(|| Reply::err("I could not tell which slide you meant")),
            Cmd::Mode(m) => set_mode(doc, *m),
            _ => undo(doc),
        };
        doc.voice_event(reply_json(doc, &r));
        last = Some(r);
    }
    last.map_or_else(dup, |r| reply_json(doc, &r))
}

// Ask mode: what is said is a message for the agent, put together aloud.

static SEND: LazyLock<Regex> = LazyLock::new(|| re(r"(?:(?:ok(?:ay)?|and|now|alright|please)[, ]+)*(?:send(?: it| that| this)?|go ahead(?: and send(?: it)?)?|submit(?: it)?|ask(?: it| that)?|that's it|that is it|over)(?: please| now)?"));
static SEND_AFTER: LazyLock<Regex> = LazyLock::new(|| re(r"(?P<body>.+?)[,.;]?\s+(?:and\s+)?(?:send it|send that|send this|go ahead and send(?: it)?)"));
static CLEAR: LazyLock<Regex> = LazyLock::new(|| re(r"clear(?: that| it| the draft| the message)?|start over|start again|cancel(?: it| the message)?"));

fn drafted(doc: &Doc) {
    doc.voice_event(doc.voice_hello());
}

/// A stretch of speech in Ask mode, said with the pointer on `slide`.
async fn ask_part(app: &Shared, doc: &Doc, deck: &str, text: &str, slide: usize) -> Option<Reply> {
    let cmd = parse(text);
    let t = tidy(text);
    let has_draft = !doc.lock().voice.draft.is_empty();
    let send = |doc: &Doc| {
        let request = std::mem::take(&mut doc.lock().voice.draft).join(" ");
        drafted(doc);
        if request.trim().is_empty() {
            return Reply::err("nothing to send yet — say what you want, then “send”");
        }
        delegate(app, doc, deck, doc.place_at(slide), request)
    };
    let reply = match cmd {
        Cmd::Nothing => return None,
        // The commands that are never part of a message.
        Cmd::Accept | Cmd::Reject | Cmd::Where | Cmd::Stop | Cmd::Mode(_) | Cmd::Goto(Target::Slide(_) | Target::First | Target::Last | Target::Next(_) | Target::Prev(_)) => {
            run(app, doc, deck, cmd, text, doc.place_at(slide)).await
        }
        Cmd::Undo if has_draft => {
            doc.lock().voice.draft.pop();
            drafted(doc);
            Reply::ok("draft", "dropped the last sentence")
        }
        Cmd::Undo => undo(doc),
        _ if SEND.is_match(&t) => send(doc),
        _ if CLEAR.is_match(&t) => {
            doc.lock().voice.draft.clear();
            drafted(doc);
            Reply::ok("draft", "cleared")
        }
        _ => {
            let (body, and_send) = match SEND_AFTER.captures(&t) {
                Some(c) => (c["body"].to_string(), true),
                None => (t.clone(), false),
            };
            let mut line = sentence(&body);
            if !line.ends_with(['.', '?', '!']) {
                line.push('.');
            }
            doc.lock().voice.draft.push(line);
            drafted(doc);
            if and_send { send(doc) } else { Reply::ok("draft", "say “send” when it is ready") }
        }
    };
    doc.voice_event(reply_json(doc, &reply));
    Some(reply)
}

/// One sentence, from anywhere; `how` says whether the speaker has finished.
pub async fn hear(app: Shared, doc: Doc, deck: String, text: String, how: How) -> Value {
    if how.interim {
        early(&app, &doc, &deck, &text, how);
        return Value::Null;
    }
    touch(&app, &deck);
    warm();
    // What this utterance's interim transcripts already did.
    let (done, mode) = {
        let mut g = doc.lock();
        let now = if how.modal { g.voice.mode } else { Mode::Dictate };
        match g.voice.live.take_if(|l| how.utt == Some(l.utt)) {
            Some(l) => (l.done, l.mode),
            None => (Vec::new(), now),
        }
    };
    let whole = parse(&text);
    if whole != Cmd::Nothing {
        doc.voice_event(json!({ "kind": "heard", "text": tidy(&text) }));
    }
    let started = Instant::now();
    let early: Vec<String> = done.iter().map(|d| format!("{:?}", d.cmd)).collect();
    let v = match mode {
        Mode::Nav => heard_nav(&app, &doc, &deck, &text, whole, done).await,
        _ => heard(&app, &doc, &deck, &text, whole, done, mode).await,
    };
    // One line per sentence, for working out afterwards why something felt slow or went wrong.
    eprintln!(
        "voice {deck} [{}]: {:?} -> {} {:?} in {} ms{}",
        mode.name(),
        tidy(&text),
        v["action"].as_str().unwrap_or("?"),
        v["text"].as_str().unwrap_or(""),
        started.elapsed().as_millis(),
        if early.is_empty() { String::new() } else { format!(" (done early: {})", early.join(", ")) },
    );
    v
}

/// The body of [`hear`]: `whole` is the sentence as the grammar reads it,
/// `done` what its interim transcripts already carried out.
async fn heard(app: &Shared, doc: &Doc, deck: &str, text: &str, whole: Cmd, mut done: Vec<Done>, mode: Mode) -> Value {
    let (app, doc, deck) = (app.clone(), doc.clone(), deck.to_string());
    if let [d] = done.as_slice()
        && d.cmd == whole
    {
        return dup();
    }
    let (words, calls) = callouts(&text);
    // Which callouts of the sentence were carried out early, in order.
    let mut ran: Vec<Option<usize>> = vec![None; calls.len()];
    let mut from = 0;
    let mut all = true;
    for (k, d) in done.iter().enumerate() {
        match (from..calls.len()).find(|i| calls[*i].cmd == d.cmd) {
            Some(i) => {
                ran[i] = Some(k);
                from = i + 1;
            }
            None => {
                all = false;
                break;
            }
        }
    }
    if !all {
        // What was done early is not what was said in the end: put the pointer
        // back (unless the sentence is about to send it somewhere by name).
        let elsewhere = matches!(whole, Cmd::Goto(Target::Slide(_) | Target::First | Target::Last));
        if !elsewhere && let Some(d) = done.iter().find(|d| matches!(d.cmd, Cmd::Goto(_))) {
            doc.set_focus(d.from, true, 0);
        }
        done.clear();
        ran.iter_mut().for_each(|r| *r = None);
    }
    // A callout counts if it was acted on already, or closes the sentence.
    let mut real: Vec<bool> = ran.iter().map(Option::is_some).collect();
    let n = calls.len();
    for r in &mut real[n - closing(&calls, words.len())..] {
        *r = true;
    }
    if !real.contains(&true) || (done.is_empty() && matches!(whole, Cmd::Goto(_))) {
        // An ordinary sentence (or navigation the grammar understands whole).
        let here = doc.place();
        if mode == Mode::Ask {
            return ask_part(&app, &doc, &deck, text, here.slide).await.map_or_else(dup, |r| reply_json(&doc, &r));
        }
        let reply = run(&app, &doc, &deck, whole, &text, here).await;
        let v = reply_json(&doc, &reply);
        if reply.action != "merged" {
            doc.voice_event(v.clone());
        }
        return v;
    }
    // Dictation and callouts, in the order they were said. Each stretch of
    // dictation belongs to the slide the pointer was on when it was spoken.
    let mut cur = done.first().map_or_else(|| doc.place().slide, |d| d.from);
    let mut pos = 0;
    let mut last = None;
    for (i, c) in calls.iter().enumerate() {
        if !real[i] {
            continue;
        }
        let before = words[pos..c.start].join(" ");
        pos = c.end;
        if c.cmd == Cmd::Undo && ran[i].is_none() {
            // "<a sentence> scratch that": those words never reach the deck.
            // After anything shorter ("back, take that back") it means the
            // last change, and the words before it are not dictation.
            let r = match parse(&before) {
                Cmd::Free(t) if t.split_whitespace().count() >= 3 => Reply::ok("undo", "dropped that"),
                _ => undo(&doc),
            };
            doc.voice_event(reply_json(&doc, &r));
            last = Some(r);
            continue;
        }
        if let Some(r) = part(&app, &doc, &deck, before, cur, false, mode).await {
            last = Some(r);
        }
        match ran[i] {
            Some(k) => cur = done[k].to,
            None => {
                let here = doc.place();
                let r = match &c.cmd {
                    Cmd::Goto(t) => go(&doc, t, &here).unwrap_or_else(|| Reply::err("I could not tell which slide you meant")),
                    Cmd::Mode(m) => set_mode(&doc, *m),
                    _ => undo(&doc),
                };
                doc.voice_event(reply_json(&doc, &r));
                cur = doc.place().slide;
                last = Some(r);
            }
        }
    }
    if let Some(r) = part(&app, &doc, &deck, words[pos..].join(" "), cur, true, mode).await {
        last = Some(r);
    }
    last.map_or_else(dup, |r| reply_json(&doc, &r))
}

/// A stretch of a sentence between callouts, said while the pointer was on
/// `slide`. Dictation that a callout follows is not waited for: the
/// navigation after it must not queue behind the scribe.
async fn part(app: &Shared, doc: &Doc, deck: &str, text: String, slide: usize, wait: bool, mode: Mode) -> Option<Reply> {
    if mode == Mode::Ask {
        return ask_part(app, doc, deck, &text, slide).await;
    }
    let cmd = parse(&text);
    if cmd == Cmd::Nothing {
        return None;
    }
    let here = doc.place_at(slide);
    if !wait && matches!(cmd, Cmd::Free(_)) {
        let (app, doc, deck) = (app.clone(), doc.clone(), deck.to_string());
        tokio::spawn(async move {
            let r = run(&app, &doc, &deck, cmd, &text, here).await;
            if r.action != "merged" {
                doc.voice_event(reply_json(&doc, &r));
            }
        });
        return None;
    }
    let r = run(app, doc, deck, cmd, &text, here).await;
    if r.action != "merged" {
        doc.voice_event(reply_json(doc, &r));
    }
    Some(r)
}

/// Moves the pointer. `None`: an "about" that the headings do not settle.
fn go(doc: &Doc, t: &Target, here: &Place) -> Option<Reply> {
    let n = match t {
        Target::About(q) => find_slide(&doc.text(), q, here.slide)?,
        Target::Slide(n) if *n > here.of => return Some(Reply::err(format!("there is no slide {n} — the deck has {}", here.of))),
        Target::Slide(n) => *n,
        Target::First => 1,
        Target::Last => here.of,
        Target::Next(k) => here.slide + k,
        Target::Prev(k) => here.slide.saturating_sub(*k).max(1),
    };
    Some(Reply::ok("goto", doc.set_focus(n, true, 0).label()))
}

fn undo(doc: &Doc) -> Reply {
    // Something still being written: drop that instead of an older edit.
    let dropped = {
        let mut g = doc.lock();
        let busy = !g.voice.pending.is_empty() || g.voice.scribe.try_lock().is_err();
        if busy {
            g.voice.cancel += 1;
            g.voice.pending.clear();
        }
        busy
    };
    if dropped {
        return Reply::ok("undo", "dropped what I was writing");
    }
    match doc.voice_undo() {
        Ok(what) => Reply::ok("undo", format!("undid the {what}")),
        Err(e) => Reply::err(e),
    }
}

async fn run(app: &Shared, doc: &Doc, deck: &str, cmd: Cmd, said: &str, here: Place) -> Reply {
    match cmd {
        Cmd::Nothing => Reply { ok: true, action: "ignored", text: String::new() },
        Cmd::Stop => Reply::ok("stop", "microphone off"),
        Cmd::Where => Reply::ok("where", here.label()),
        // Not obvious from the headings: the scribe reads the outline.
        Cmd::Goto(t) => match go(doc, &t, &here) {
            Some(r) => r,
            None => scribe(app, doc, deck, here.slide, said).await,
        },
        Cmd::NewSlide { title, vertical } => new_slide(doc, here.slide, &format!("# {}", title.as_deref().unwrap_or(PLACEHOLDER)), vertical),
        Cmd::Title(t) => edit(doc, here.slide, "title", |s| Ok(set_title(s, &t))),
        Cmd::Bullet { text, sub } => edit(doc, here.slide, "bullet", |s| Ok(add_bullet(s, &text, sub))),
        Cmd::Note(t) => edit(doc, here.slide, "speaker note", |s| Ok(add_note(s, &t))),
        Cmd::Delete => {
            let label = here.label();
            match doc.voice_edit("delete slide", |t| mcp::delete_slide(t, here.slide)) {
                Ok(()) => {
                    doc.set_focus(here.slide.min(here.of.saturating_sub(1)).max(1), true, 0);
                    Reply::ok("delete", format!("deleted {label} — say “undo” to bring it back"))
                }
                Err(e) => Reply::err(e),
            }
        }
        Cmd::Undo => undo(doc),
        Cmd::Mode(m) => set_mode(doc, m),
        Cmd::Accept => settle(doc, BatchAction::Accept),
        Cmd::Reject => settle(doc, BatchAction::Reject),
        Cmd::Delegate(request) => delegate(app, doc, deck, here, request),
        Cmd::Free(text) => scribe(app, doc, deck, here.slide, &text).await,
    }
}

/// The heading a slide gets when "new slide" names none; the next "title …"
/// or the first dictation replaces it.
pub const PLACEHOLDER: &str = "New slide";

fn edit(doc: &Doc, slide: usize, what: &str, f: impl FnOnce(&str) -> Result<String, String>) -> Reply {
    match doc.voice_edit_slide(slide, what, f) {
        Ok(()) => Reply::ok("edit", format!("{what} · slide {slide}")),
        Err(e) => Reply::err(e),
    }
}

/// Inserts a slide after `at` — after the whole column `at` is in, unless it
/// is a sub-slide (inserting mid-column would adopt the sub-slides below).
pub fn new_slide(doc: &Doc, at: usize, source: &str, vertical: bool) -> Reply {
    let mut landed = 0;
    let r = doc.voice_edit("new slide", |t| {
        let all = regions(t);
        let me = all.get(at.wrapping_sub(1)).ok_or_else(|| format!("no slide {at}"))?;
        let after = if vertical { at } else { all.iter().rev().find(|r| r.column == me.column).map_or(at, |r| r.index) };
        landed = after + 1;
        mcp::insert_slide(t, after, source, vertical)
    });
    match r {
        Ok(()) => Reply::ok("new_slide", format!("new {}", doc.set_focus(landed, true, 0).label())),
        Err(e) => Reply::err(e),
    }
}

/// "accept" / "reject": every pending proposal, changeset by changeset.
fn settle(doc: &Doc, action: BatchAction) -> Reply {
    let view = doc.state_view();
    let ids: Vec<u32> = view["changesets"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| c["pending"].as_u64().unwrap_or(0) > 0)
        .filter_map(|c| c["id"].as_u64().map(|i| i as u32))
        .collect();
    if ids.is_empty() {
        return Reply::err("there are no proposals waiting");
    }
    let accepting = matches!(action, BatchAction::Accept);
    let (mut done, mut skipped) = (0, 0);
    for id in ids {
        let a = if accepting { BatchAction::Accept } else { BatchAction::Reject };
        if let Ok(v) = doc.resolve_changeset(id, a) {
            done += v[if accepting { "accepted" } else { "rejected" }].as_array().map_or(0, Vec::len);
            skipped += v["skipped"].as_array().map_or(0, Vec::len);
        }
    }
    let verb = if accepting { "accepted" } else { "rejected" };
    let mut text = format!("{verb} {done} change{}", if done == 1 { "" } else { "s" });
    if skipped > 0 {
        text += &format!(" ({skipped} skipped: stale or in conflict — see Review)");
    }
    Reply { ok: done > 0 || skipped == 0, action: if accepting { "accept" } else { "reject" }, text }
}

/// Hands a request to the agent (an ✦ Ask thread). A follow-up within a few
/// minutes of the last one continues that conversation.
fn delegate(app: &Shared, doc: &Doc, deck: &str, here: Place, request: String) -> Reply {
    let thread = {
        let g = doc.lock();
        g.voice.thread.filter(|(_, at)| at.elapsed() < Duration::from_secs(600)).map(|(id, _)| id)
    }
    .filter(|id| doc.thread(*id).is_some() && !app.agent.is_running(deck, *id));
    let context = format!(
        "- Date: {}\n- The author is dictating by voice, away from the keyboard: this request is a speech transcript — read past mis-hearings and filler.\n- The author's pointer is on slide {}{}; “this slide”, “here” and “from here” mean that slide.\n",
        crate::api::date_today(),
        here.slide,
        if here.heading.is_empty() { String::new() } else { format!(" ({})", here.heading) },
    );
    match agent::start(app.clone(), doc.clone(), deck.to_string(), thread, request, context, agent::RunOptions::default()) {
        Ok(id) => {
            doc.lock().voice.thread = Some((id, Instant::now()));
            // The Ask tab opens on it.
            doc.voice_event(json!({ "kind": "thread", "thread": id }));
            // Tell the bar when it is done, and what is waiting.
            let (app, doc, deck) = (app.clone(), doc.clone(), deck.to_string());
            tokio::spawn(async move {
                for _ in 0..1800 {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    if !app.agent.is_running(&deck, id) {
                        break;
                    }
                }
                let pending = doc.state_view()["pending"].as_u64().unwrap_or(0);
                let text = match pending {
                    0 => "the agent is done".to_string(),
                    1 => "the agent proposed 1 change — say “accept” or “reject”".to_string(),
                    n => format!("the agent proposed {n} changes — say “accept” or “reject”"),
                };
                doc.voice_event(json!({ "kind": "did", "ok": true, "action": "agent_done", "text": text, "pending": pending }));
            });
            Reply::ok("agent", "handed to the agent — it is working")
        }
        Err(e) => Reply::err(e),
    }
}

// ---------------------------------------------------------------------------
// The scribe

const SCRIBE: &str = "\
You are the scribe inside a slide editor. The author is on their feet, dictating a reveal.js deck by voice; \
each message gives you the deck's outline, the slide they are on, and what they just said (a speech-recognition \
transcript). Decide what the sentence was for and answer with one JSON object.

action \"edit\" — the usual case: they are dictating content for the current slide, or asking for a small change to it \
(rephrase, shorten, reorder, remove the last bullet, make it a numbered list, put that in a code block, fix a word). \
Return `source`: the COMPLETE new markdown of the current slide, with their words worked in where they belong.
- Write slides, not transcripts: a heading and terse bullets or a short statement, in the author's own vocabulary. \
Drop filler (um, so, okay, you know) and false starts. Do not add claims, examples or bullets they did not say.
- Fix what the recogniser plainly misheard, using the deck for context (\"lamb da\" is lambda, \"sell\" may be cell).
- Keep everything already on the slide unless they asked to change it, including `<!-- … -->` comments, slide \
attributes, images and the `Note:` section. A heading of \"New slide\" is a placeholder: replace it with a real \
title once the dictation makes the topic clear.
- Syntax: `#` heading, `-` bullets, fenced code blocks with a language, `$…$` / `$$…$$` LaTeX, `Note:` on its own \
line starts speaker notes. Never write the `---` or `--` slide separators.
- If they dictate code or math in words, write the code or the LaTeX.

action \"new_slide\" — they have clearly moved on to a new topic that belongs on its own slide (\"next, …\", \"moving on \
to …\", \"the next slide is about …\"). Return `source`: the new slide's markdown. It is inserted after the current one.

action \"goto\" — they asked to be taken to a slide by description. Return `slide`: its number from the outline.

action \"undo\" — they want the last change taken back, however they put it (\"no, take that out again\", \"back, \
take that back\", \"that was wrong, remove what you just added\").

action \"delegate\" — rare. They plainly asked for deck CONTENT that needs real work beyond taking dictation: \
writing an example or code they did not spell out, drafting several slides, finding or placing images and figures, \
restructuring the deck. Return `request`: the task in full, written for a capable agent that can see the deck. \
The agent can only propose slide edits. NEVER delegate anything else — not requests about the screen, the editor, \
the microphone or the app (\"pull open the editor\", \"can you hear me\", \"make it bigger\"), not navigation, not \
undoing: for those use \"goto\", \"undo\" or \"ignore\".

action \"ignore\" — the sentence was not for the deck: talking to someone else, thinking aloud, noise, half a thought.

Always return `say`: at most eight plain words telling the author what you did (\"added the bullet\", \"new slide on \
closures\"). No markdown in `say`.";

fn scribe_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "action": { "type": "string", "enum": ["edit", "new_slide", "goto", "undo", "delegate", "ignore"] },
            "source": { "type": "string" },
            "slide": { "type": "integer" },
            "request": { "type": "string" },
            "say": { "type": "string" }
        },
        "required": ["action", "say"]
    })
}

fn scribe_model() -> String {
    std::env::var("SLIDES_VOICE_MODEL").ok().filter(|m| !m.is_empty()).unwrap_or_else(|| "claude-haiku-5-5".into())
}

fn outline(text: &str) -> String {
    review::sources(text)
        .iter()
        .enumerate()
        .map(|(i, s)| format!("{}. {}", i + 1, heading(s).unwrap_or_else(|| "(no heading)".into())))
        .collect::<Vec<_>>()
        .join("\n")
}

/// A scribe process: `claude -p` reading stream-json on stdin, so it can be
/// started before there is anything to ask. Started cold, a call costs the
/// CLI's start-up (about a second) on top of the model; one kept waiting
/// answers in the model's time alone.
fn spawn_scribe() -> Result<tokio::process::Child, String> {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    tokio::process::Command::new("claude")
        .arg("-p")
        .args(["--input-format", "stream-json"])
        .args(["--output-format", "stream-json"])
        .arg("--verbose")
        .arg("--json-schema")
        .arg(scribe_schema().to_string())
        .args(["--model", &scribe_model()])
        .args(["--effort", "low"])
        .arg("--system-prompt")
        .arg(SCRIBE)
        .args(["--tools", ""])
        .args(["--max-turns", "1"])
        .arg("--no-session-persistence")
        .arg("--strict-mcp-config")
        .arg("--disable-slash-commands")
        .args(["--setting-sources", ""])
        .current_dir(&home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("cannot run claude: {e}"))
}

/// The scribe kept waiting for the next sentence, and when it was started.
static STANDBY: LazyLock<std::sync::Mutex<Option<(tokio::process::Child, Instant)>>> = LazyLock::new(Default::default);
/// A waiting scribe is replaced after this long, and not kept past it when nobody is talking.
const STANDBY_LIFE: Duration = Duration::from_secs(600);

/// Makes sure a scribe is waiting. Called whenever someone speaks, so it is
/// there by the time a sentence needs it; an unused one is reaped.
pub fn warm() {
    if which_claude().is_none() {
        return;
    }
    let mut slot = STANDBY.lock().unwrap();
    let stale = match slot.as_mut() {
        Some((child, at)) => at.elapsed() > STANDBY_LIFE || !matches!(child.try_wait(), Ok(None)),
        None => true,
    };
    if !stale {
        return;
    }
    let Ok(child) = spawn_scribe() else { return };
    let started = Instant::now();
    *slot = Some((child, started)); // dropping the old one kills it
    tokio::spawn(async move {
        tokio::time::sleep(STANDBY_LIFE + Duration::from_secs(1)).await;
        let mut slot = STANDBY.lock().unwrap();
        if slot.as_ref().is_some_and(|(_, at)| *at == started) {
            *slot = None;
        }
    });
}

async fn ask_scribe(prompt: String) -> Result<Value, String> {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let waiting = STANDBY.lock().unwrap().take();
    let mut child = match waiting {
        Some((mut child, at)) => {
            if at.elapsed() < STANDBY_LIFE && matches!(child.try_wait(), Ok(None)) { child } else { spawn_scribe()? }
        }
        None => spawn_scribe()?,
    };
    warm(); // the next one starts now, while this one works
    let mut stdin = child.stdin.take().ok_or("the scribe has no stdin")?;
    let stdout = child.stdout.take().ok_or("the scribe has no stdout")?;
    let message = json!({ "type": "user", "message": { "role": "user", "content": [{ "type": "text", "text": prompt }] } });
    stdin
        .write_all(format!("{message}\n").as_bytes())
        .await
        .map_err(|e| format!("the scribe is not listening: {e}"))?;
    let _ = stdin.flush().await;
    let answer = async {
        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(ev) = serde_json::from_str::<Value>(&line) else { continue };
            if ev["type"] == "result" {
                return Some(ev);
            }
        }
        None
    };
    let res = match tokio::time::timeout(Duration::from_secs(60), answer).await {
        Ok(Some(res)) => res,
        Ok(None) => return Err("the scribe stopped without an answer (is the claude CLI logged in?)".into()),
        Err(_) => return Err("the scribe took too long".into()),
    };
    drop(stdin);
    let _ = child.start_kill();
    if res["is_error"].as_bool().unwrap_or(false) {
        return Err(format!("the scribe failed: {}", res["result"].as_str().unwrap_or("error")));
    }
    match res.get("structured_output") {
        Some(v) if v.is_object() => Ok(v.clone()),
        _ => res["result"]
            .as_str()
            .and_then(|s| {
                let (a, b) = (s.find('{')?, s.rfind('}')?);
                serde_json::from_str::<Value>(s.get(a..=b)?).ok()
            })
            .ok_or_else(|| "the scribe gave no answer".into()),
    }
}

/// Dictation said on `slide`. Sentences that arrive while the scribe is busy
/// wait their turn and are handed over together, so it writes them in one go.
async fn scribe(app: &Shared, doc: &Doc, deck: &str, slide: usize, text: &str) -> Reply {
    if which_claude().is_none() {
        // No model to take dictation: the sentence goes on the slide as it is.
        let t = sentence(text);
        return edit(doc, slide, "bullet", |s| Ok(add_bullet(s, &t, false)));
    }
    let (id, lock) = {
        let mut g = doc.lock();
        g.voice.next_id += 1;
        let id = g.voice.next_id;
        g.voice.pending.push((id, slide, text.to_string()));
        (id, g.voice.scribe.clone())
    };
    doc.voice_event(json!({ "kind": "working", "text": "writing…" }));
    let _turn = lock.lock().await;
    // Mine and everything said on the same slide since; or nothing, if an
    // earlier call already took mine along (or "scratch that" dropped it).
    let (said, epoch) = {
        let mut g = doc.lock();
        if !g.voice.pending.iter().any(|p| p.0 == id) {
            return Reply { ok: true, action: "merged", text: String::new() };
        }
        let (mine, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut g.voice.pending).into_iter().partition(|p| p.1 == slide);
        g.voice.pending = rest;
        (mine.into_iter().map(|p| p.2).collect::<Vec<_>>(), g.voice.cancel)
    };
    let said = said.join(" ");
    let mut last = Reply::err("the slide kept changing while I was writing — say it again");
    for _attempt in 0..2 {
        let (text, recent) = {
            let g = doc.lock();
            (g.text.clone(), g.voice.recent.iter().map(|(s, d)| format!("- “{s}” → {d}")).collect::<Vec<_>>().join("\n"))
        };
        let srcs = review::sources(&text);
        let Some(src) = srcs.get(slide.wrapping_sub(1)) else {
            return Reply::err(format!("slide {slide} is gone"));
        };
        let anchor = Anchor { slide, hash: fnv1a(src) };
        let prompt = format!(
            "Deck `{deck}` — outline:\n{}\n\nThe author is on slide {slide} of {}. Its source:\n~~~~\n{src}\n~~~~\n\n{}The author just said:\n{said}\n",
            outline(&text),
            srcs.len(),
            if recent.is_empty() { String::new() } else { format!("Just before this (what they said → what was done):\n{recent}\n\n") },
        );
        let v = match ask_scribe(prompt).await {
            Ok(v) => v,
            Err(e) => return Reply::err(e),
        };
        if doc.lock().voice.cancel != epoch {
            return Reply::ok("ignored", "dropped");
        }
        let note = v["say"].as_str().unwrap_or("").trim().to_string();
        let or = |d: &str| if note.is_empty() { d.to_string() } else { note.clone() };
        let source = v["source"].as_str().unwrap_or("").trim_matches('\n').to_string();
        last = match v["action"].as_str().unwrap_or("") {
            "edit" if !source.trim().is_empty() => {
                let r = doc.voice_edit("dictation", |t| {
                    // The slide it rewrote, wherever that is now.
                    let at = review::locate(t, &anchor).ok_or("moved")?;
                    mcp::replace_slide(t, at, &source)
                });
                match r {
                    Ok(()) => Reply::ok("edit", or("updated the slide")),
                    // Edited under us (a "bullet …" landed meanwhile): once more, on what is there now.
                    Err(_) => continue,
                }
            }
            "new_slide" if !source.trim().is_empty() => {
                let at = review::locate(&doc.text(), &anchor).unwrap_or(slide);
                let mut r = new_slide(doc, at, &source, false);
                if r.ok {
                    r.text = or(&r.text);
                }
                r
            }
            "goto" => match v["slide"].as_u64().map(|n| n as usize).filter(|n| *n >= 1 && *n <= srcs.len()) {
                Some(n) => Reply::ok("goto", doc.set_focus(n, true, 0).label()),
                None => Reply::err(or("I could not tell which slide you meant")),
            },
            "undo" => undo(doc),
            "delegate" => {
                let request = v["request"].as_str().filter(|r| !r.trim().is_empty()).unwrap_or(&said).to_string();
                delegate(app, doc, deck, doc.place(), request)
            }
            _ => Reply::ok("ignored", or("not for the deck")),
        };
        break;
    }
    let mut g = doc.lock();
    g.voice.recent.push_back((said.chars().take(240).collect(), last.text.clone()));
    while g.voice.recent.len() > 6 {
        g.voice.recent.pop_front();
    }
    last
}

fn which_claude() -> Option<std::path::PathBuf> {
    std::env::var_os("PATH").and_then(|paths| std::env::split_paths(&paths).map(|d| d.join("claude")).find(|p| p.is_file()))
}

// ---------------------------------------------------------------------------
// For tools (mcp.rs): the same moves, with structured arguments.

/// `dictate`: the author's words as slide markdown, written straight in.
pub fn write_slide(doc: &Doc, slide: Option<usize>, source: &str, new: bool, vertical: bool) -> Result<Value, String> {
    let here = doc.place();
    let at = slide.unwrap_or(here.slide);
    let reply = if new {
        new_slide(doc, at, source, vertical)
    } else {
        let r = edit(doc, at, "dictation", |_| Ok(source.to_string()));
        if r.ok {
            doc.set_focus(at, true, 0);
        }
        r
    };
    if !reply.ok {
        return Err(reply.text);
    }
    let v = reply_json(doc, &reply);
    doc.voice_event(v.clone());
    let mut v = v;
    v["diagnostics"] = json!(doc.deck().diagnostics);
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn goto(n: usize) -> Cmd {
        Cmd::Goto(Target::Slide(n))
    }

    #[test]
    fn numbers() {
        for (s, n) in [("7", 7), ("seven", 7), ("twenty one", 21), ("twenty-one", 21), ("to", 2), ("for", 4), ("12th", 12), ("third", 3), ("one hundred and five", 105), ("a hundred", 100), ("#9", 9)] {
            assert_eq!(number(s), Some(n), "{s}");
        }
        for s in ["", "rules", "7 up", "seven of nine things"] {
            assert_eq!(number(s), None, "{s}");
        }
    }

    #[test]
    fn navigation() {
        for s in ["go to slide 7", "Go to slide seven.", "take me to slide 7", "slide 7", "okay, now jump to slide number seven please", "go to 7", "jump back to slide 7", "go to the seventh slide", "show me slide 7"] {
            assert_eq!(parse(s), goto(7), "{s}");
        }
        assert_eq!(parse("go to slide to"), goto(2));
        for s in ["go to the beginning", "Go back to the start.", "take me to the first slide", "first slide", "go to the top", "jump to the title slide", "go all the way back to the beginning of the deck"] {
            assert_eq!(parse(s), Cmd::Goto(Target::First), "{s}");
        }
        for s in ["go to the end", "last slide", "jump to the last slide", "go to the final slide"] {
            assert_eq!(parse(s), Cmd::Goto(Target::Last), "{s}");
        }
        for s in ["next", "next slide", "go to the next slide", "Next one.", "forward", "advance"] {
            assert_eq!(parse(s), Cmd::Goto(Target::Next(1)), "{s}");
        }
        for s in ["back", "go back", "previous slide", "previous", "go to the previous one", "back one slide"] {
            assert_eq!(parse(s), Cmd::Goto(Target::Prev(1)), "{s}");
        }
        assert_eq!(parse("forward three slides"), Cmd::Goto(Target::Next(3)));
        assert_eq!(parse("go back 2"), Cmd::Goto(Target::Prev(2)));
        assert_eq!(parse("go to the slide about closures"), Cmd::Goto(Target::About("closures".into())));
        assert_eq!(parse("take me to the one where we define continuations"), Cmd::Goto(Target::About("we define continuations".into())));
        assert_eq!(parse("find tail calls"), Cmd::Goto(Target::About("tail calls".into())));
    }

    #[test]
    fn structure() {
        assert_eq!(parse("new slide"), Cmd::NewSlide { title: None, vertical: false });
        assert_eq!(parse("add a new slide called lambda calculus"), Cmd::NewSlide { title: Some("Lambda calculus".into()), vertical: false });
        assert_eq!(parse("new sub slide about scope"), Cmd::NewSlide { title: Some("Scope".into()), vertical: true });
        assert_eq!(parse("title closures capture their environment"), Cmd::Title("Closures capture their environment".into()));
        assert_eq!(parse("the title is higher order functions"), Cmd::Title("Higher order functions".into()));
        assert_eq!(parse("change the title to recursion"), Cmd::Title("Recursion".into()));
        assert_eq!(parse("bullet functions are values."), Cmd::Bullet { text: "Functions are values".into(), sub: false });
        assert_eq!(parse("add a bullet point that says they can be passed around"), Cmd::Bullet { text: "They can be passed around".into(), sub: false });
        assert_eq!(parse("sub bullet for example map"), Cmd::Bullet { text: "For example map".into(), sub: true });
        assert_eq!(parse("next point laziness"), Cmd::Bullet { text: "Laziness".into(), sub: false });
        assert_eq!(parse("speaker note mention the homework"), Cmd::Note("Mention the homework".into()));
        assert_eq!(parse("delete this slide"), Cmd::Delete);
        for s in ["undo", "scratch that", "Undo that.", "never mind"] {
            assert_eq!(parse(s), Cmd::Undo, "{s}");
        }
        assert_eq!(parse("accept"), Cmd::Accept);
        assert_eq!(parse("accept all the changes"), Cmd::Accept);
        assert_eq!(parse("reject that"), Cmd::Reject);
        assert_eq!(parse("where am I"), Cmd::Where);
        assert_eq!(parse("stop listening"), Cmd::Stop);
    }

    #[test]
    fn delegation_and_dictation() {
        assert_eq!(
            parse("now take over from here and fill in an example code block that reverses a list"),
            Cmd::Delegate("Take over from here and fill in an example code block that reverses a list".into())
        );
        assert_eq!(parse("Claude, add a diagram of the heap"), Cmd::Delegate("Add a diagram of the heap".into()));
        assert_eq!(parse("ask the agent to tighten this slide"), Cmd::Delegate("Tighten this slide".into()));
        assert!(matches!(parse("take over"), Cmd::Delegate(_)));
        // Ordinary sentences are dictation, even when they use the command words.
        for s in [
            "a closure is a function together with its environment",
            "slide rules were used before calculators",
            "the point of this lecture is evaluation order",
            "note that the stack grows down",
            "go to statements are considered harmful",
            "the next slide deck covers macros",
            "back in the seventies people wrote Lisp machines",
            "so the first thing to notice is that x is free",
            "agent based models are a kind of simulation",
            "Claude Shannon founded information theory",
        ] {
            assert!(matches!(parse(s), Cmd::Free(_)), "{s}: {:?}", parse(s));
        }
        assert_eq!(parse("  "), Cmd::Nothing);
        assert_eq!(parse("um, okay."), Cmd::Nothing);
    }

    #[test]
    fn callouts_in_a_sentence() {
        let cmds = |t: &str| callouts(t).1.into_iter().map(|c| c.cmd).collect::<Vec<_>>();
        let next = Cmd::Goto(Target::Next(1));
        let prev = Cmd::Goto(Target::Prev(1));
        assert_eq!(cmds("it closes over y. Next slide."), vec![next.clone()]);
        assert_eq!(cmds("next slide next slide"), vec![next.clone(), next.clone()]);
        assert_eq!(cmds("and then go to the next slide"), vec![next.clone()]);
        assert_eq!(cmds("okay previous slide"), vec![prev.clone()]);
        assert_eq!(cmds("that is wrong go back"), vec![prev.clone()]);
        assert_eq!(cmds("fine. Go to slide 12"), vec![Cmd::Goto(Target::Slide(12))]);
        assert_eq!(cmds("jump to slide twenty one"), vec![Cmd::Goto(Target::Slide(21))]);
        assert_eq!(cmds("back to the beginning"), vec![Cmd::Goto(Target::First)]);
        assert_eq!(cmds("a closure is a scratch that"), vec![Cmd::Undo]);
        // Part of a sentence, not a callout.
        assert_eq!(cmds("we will see this on the next slide"), vec![]);
        assert_eq!(cmds("as we saw on slide 7"), vec![]);
        assert_eq!(cmds("see slide 7"), vec![]);
        assert_eq!(cmds("we need to go back"), vec![]);
        assert_eq!(cmds("what happens next"), vec![]);
        assert_eq!(cmds("the last slide"), vec![]);
        // Where they are, and which can only mean one thing.
        let (words, calls) = callouts("it closes over y. Next slide.");
        assert_eq!((calls[0].start, calls[0].end, calls[0].sure), (4, 6, true));
        assert_eq!(closing(&calls, words.len()), 1);
        let (words, calls) = callouts("next slide closures are heap allocated");
        assert_eq!(closing(&calls, words.len()), 0);
        assert!(!callouts("go to slide 1").1[0].sure);
        assert!(!callouts("go to the top").1[0].sure);
        assert!(callouts("go to the first slide").1[0].sure);
    }

    #[test]
    fn modes_and_navigation_words() {
        assert_eq!(parse("navigation mode"), Cmd::Mode(Mode::Nav));
        assert_eq!(parse("switch to dictation mode"), Cmd::Mode(Mode::Dictate));
        assert_eq!(parse("Edit mode."), Cmd::Mode(Mode::Dictate));
        assert_eq!(parse("brainstorm"), Cmd::Mode(Mode::Ask));
        assert_eq!(parse("okay ask mode"), Cmd::Mode(Mode::Ask));
        assert!(matches!(parse("ask the students to edit the file"), Cmd::Free(_)));
        assert!(matches!(parse("edit distance is a metric"), Cmd::Free(_)));
        let said = |t: &str| callouts(t).1.into_iter().map(|c| c.cmd).collect::<Vec<_>>();
        assert_eq!(said("it closes over y navigation mode"), vec![Cmd::Mode(Mode::Nav)]);

        // Navigate mode: the bare words, and each of them.
        let cmds = |t: &str| nav_calls(t).into_iter().map(|c| c.cmd).collect::<Vec<_>>();
        let go = |t: Target| Cmd::Goto(t);
        assert_eq!(cmds("next"), vec![go(Target::Next(1))]);
        assert_eq!(cmds("Next. Next. Back."), vec![go(Target::Next(1)), go(Target::Next(1)), go(Target::Prev(1))]);
        assert_eq!(cmds("go back to the beginning"), vec![go(Target::First)]);
        assert_eq!(cmds("go back"), vec![go(Target::Prev(1))]);
        assert_eq!(cmds("back two"), vec![go(Target::Prev(2))]);
        assert_eq!(cmds("the last one"), vec![go(Target::Last)]);
        assert_eq!(cmds("slide 12"), vec![go(Target::Slide(12))]);
        assert_eq!(cmds("go to slide seven"), vec![go(Target::Slide(7))]);
        assert_eq!(cmds("twelve"), vec![go(Target::Slide(12))]);
        assert_eq!(cmds("next slide 4"), vec![go(Target::Next(1)), go(Target::Slide(4))]);
        assert_eq!(cmds("dictation mode"), vec![Cmd::Mode(Mode::Dictate)]);
        assert!(nav_calls("next")[0].sure && !nav_calls("slide 1")[0].sure);
        // A title, not a command.
        assert_eq!(cmds("closures"), vec![]);
        assert_eq!(cmds("part two of the proof"), vec![]);
    }

    #[test]
    fn titles() {
        assert_eq!(set_title("# Old\n\n- a", "New"), "# New\n\n- a");
        assert_eq!(set_title("## Old", "New"), "## New");
        assert_eq!(set_title("<!-- .slide: class=\"big\" -->\n- a", "T"), "<!-- .slide: class=\"big\" -->\n# T\n\n- a");
        assert_eq!(set_title("", "T"), "# T");
        assert_eq!(set_title("```\n# not a heading\n```\n# Real", "T"), "```\n# not a heading\n```\n# T");
    }

    #[test]
    fn bullets() {
        assert_eq!(add_bullet("# T", "One", false), "# T\n\n- One");
        assert_eq!(add_bullet("# T\n\n- One", "Two", false), "# T\n\n- One\n- Two");
        assert_eq!(add_bullet("# T\n\n- One", "Sub", true), "# T\n\n- One\n  - Sub");
        assert_eq!(add_bullet("# T\n\n- One\n  - Sub", "Sub2", true), "# T\n\n- One\n  - Sub\n  - Sub2");
        assert_eq!(add_bullet("# T\n\n- One\n  - Sub", "Two", false), "# T\n\n- One\n  - Sub\n- Two");
        assert_eq!(add_bullet("# T\n\n* One", "Two", false), "# T\n\n* One\n* Two");
        assert_eq!(add_bullet("# T\n\n1. One\n2. Two", "Three", false), "# T\n\n1. One\n2. Two\n3. Three");
        assert_eq!(add_bullet("# T\n\n- One\n\nNote:\nsay hi", "Two", false), "# T\n\n- One\n- Two\n\nNote:\nsay hi");
        assert_eq!(add_bullet("# T\n\n- One\n\nSome text", "Two", false), "# T\n\n- One\n\nSome text\n\n- Two");
        assert_eq!(add_bullet("", "One", false), "- One");
    }

    #[test]
    fn notes() {
        assert_eq!(add_note("# T", "Hi"), "# T\n\nNote:\nHi");
        assert_eq!(add_note("# T\n\nNote:\nHi", "There"), "# T\n\nNote:\nHi\nThere");
    }

    #[test]
    fn finding() {
        let deck = "# Intro\n\n---\n\n# Closures\n\n- capture the environment\n\n---\n\n# Continuations\n\n- call/cc\n\n---\n\n# Closure conversion\n\n- environment as a record\n";
        assert_eq!(find_slide(deck, "continuations", 1), Some(3));
        assert_eq!(find_slide(deck, "closure conversion", 1), Some(4));
        assert_eq!(find_slide(deck, "call cc", 1), Some(3));
        assert_eq!(find_slide(deck, "monads", 1), None);
        // Two headings match "closures" equally: the next one after the pointer.
        assert_eq!(find_slide(deck, "closures", 1), Some(2));
        assert_eq!(find_slide(deck, "closures", 3), Some(4));
    }
}
