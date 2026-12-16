# slides

A hosted editor for markdown slide decks. You type on the left, the deck
renders on the right as you type, and what you see is exactly the reveal.js
player your students open. One Rust binary; the browser side is a little
TypeScript around Monaco.

## Quick start

```
git clone https://github.com/kmicinski/slides && cd slides
SLIDES_PASSWORD=secret docker compose up -d --build
```

Open <http://127.0.0.1:7100/>, log in with the password, create a deck. That is
the whole install: one container, no database. Decks live in
`decks/<name>/deck.md` (bind-mounted, so they are plain files on your disk);
create one from the deck list or drop a directory in and restart. To run it
for other people, put a reverse proxy in front — [`deploy/`](deploy/) has
three worked setups (TLS only, basic auth, Authelia) and spells out the auth
contract for any other proxy.

Without Docker: `make` (needs Rust and Node, compiles `web/src` with `tsc`
then `cargo build`), then `SLIDES_PASSWORD=secret cargo run`.

## How it fits together

```
decks/<name>/deck.md ──▶ deck.rs ──▶ Deck (slides as HTML) ──▶ player.rs ──▶ decks/<name>/index.html
                          ▲                 │                                   ▲ ../../engine, ../../themes/<t>
        edits over WS ────┘                 └──▶ live.rs: positional patches ──▶ browser preview (same page, patched in place)
```

| Layer | Where | What it is |
|---|---|---|
| Engine | `engine/` | reveal.js 5.2 (core, highlight, notes plugins) and KaTeX's CSS + fonts. Vendored, shared by every deck, never edited. |
| Theme | `themes/<name>/` | Stylesheets, fonts, reveal options, a starter deck and **schemas**. See `src/theme.rs`. |
| Deck | `decks/<name>/` | `deck.md` (the source of truth), its images, and the generated `index.html`. |
| Renderer | `src/deck.rs` | `deck.md` → slides. pulldown-cmark for markdown, KaTeX (server-side, cached) for math, diagnostics with line numbers. |
| Player | `src/player.rs`, `src/player.html` | The page students open. Relative links to engine and theme, so the same file works served and from a folder. |
| Live | `src/live.rs`, `web/src/*.ts` | In-memory document per deck, the WebSocket protocol, autosave. |
| App | `src/main.rs`, `pages.rs`, `auth.rs`, `api.rs` | Routes, the three pages, the password gate, the tool API. |

Each source file starts with a comment that explains its part; read those
before the code. Line counts are small on purpose — about 1,800 lines of Rust
and 300 of TypeScript for the whole thing.

### Why the server renders

The course's previous pipeline let reveal's markdown plugin render in the
browser and hid math from it with a base64 trick. Here one renderer, in Rust,
produces the HTML for both the live preview and the exported deck, so the
preview *is* the artifact. A real parser knows where code is, so math never
needs hiding; KaTeX runs on the server, so formulas never pop in after the
slide appears; and the player needs no markdown plugin at all. Rendering a
whole 2,000-line deck takes a few milliseconds, so every keystroke re-renders
everything — no incremental bookkeeping to get wrong.

Parity with the old pipeline was checked slide by slide across all twenty
course decks (818 slides). Three conventions differ, each flagged by a
diagnostic in the editor or cosmetic:

- inside a table cell, a `|` in math must be written `\|`;
- no space just inside `$…$` (`$x = $` is not math);
- bare URLs are not auto-linked — use `<https://…>` or `[text](url)`.

### Why the preview never flickers

The preview iframe is the player page with an empty slide container plus
`live.js`. It keeps one reveal.js instance alive for the life of the page. The
server sends *positional* patches — for each (column, row) the slide's first
source line, and a body only where that position's HTML changed since the
last patch to that connection. The client swaps changed bodies in place, so
the `<section>` you are editing is the same DOM element before and after
every keystroke; reveal only re-syncs when the number of slides changes.
The preview follows your cursor: the editor maps the cursor line to a slide
using the line numbers in each patch. Open `/deck/<name>/live` on its own
for a live view on a second screen.

### Text ownership

The server holds the authoritative text of every deck. The editor sends
Monaco's deltas with a hash of the result; a mismatch is refused and answered
with the full text, which heals any drift. Tools replace the whole text
through the API and every open editor and preview updates at once. The deck
is written to disk one second after the last change; the status in the
header says so.

## Themes and schemas

Two themes ship: `default` (neutral, one blue accent — what a new deck gets)
and `cis400` (the author's course theme, Syracuse orange, kept as a worked
example of a branded theme). A theme is a directory:

```
themes/default/
  theme.toml        [reveal] options, passed to Reveal.initialize() as-is
  base.css          what markdown produces on its own: type, lists, code, tables, chrome
  highlight.css     code colours (highlight.js classes)
  *.js              optional scripts the player runs once the deck has started
  fonts/            referenced from the CSS by relative URL
  starter.md        what a new deck starts from
  schemas/
    callout.css     one slide schema: the styles …
    callout.md      … and a self-contained example of the markup it styles
```

A **schema** is any class an author writes by hand — `title-slide`,
`section-divider`, `big-point`, `two-col`, `callout`, `figure`, `footer` in
the default theme (cis400 adds `stat`, `source`, `playground`, `trace`, `peel`).
Adding a slide design means adding one CSS file and one example; nothing is
compiled. The API lists schemas with their examples so a tool driving the deck
knows the vocabulary, and can write new ones (say, from a photo of a Keynote
slide). A deck picks its theme with `<!-- theme: cis400 -->`; without it the
default theme is used — `SLIDES_DEFAULT_THEME` if set, else the theme named
`default`, else the first by name. To make your own, copy `themes/default`,
rename it, and change the `:root` palette in `base.css`; every schema uses
only those variables. The step-by-step is in [`themes/README.md`](themes/README.md).
Reload the editor page after changing a theme.

## Writing decks

reveal's markdown conventions, unchanged from the course decks:
`---` between blank lines starts a slide, `--` a vertical sub-slide, `Note:`
starts speaker notes, `<!-- .slide: class="big-point" -->` sets attributes on
the slide, `<!-- .element: class="fragment" -->` on the element it follows (the
preceding sibling, else the enclosing one — `![](fig.png) <!-- .element:
style="width: 40%" -->` sizes the image), `<!-- title: … -->` names the deck. `$…$` and `$$…$$` are LaTeX,
anywhere but code — including inside raw HTML blocks such as callouts, and
across lines even when a continuation line starts with `+` or `=`. Fenced code
is highlighted by language; untagged fences are auto-detected, as before.
Lines named after the language, as in reveal (```` ```python [4-5] ````),
number the block and mark those lines.
Math errors and stray `$` show up as markers in the editor.

## API for tools

Authenticate with the session cookie or `Authorization: Bearer <SLIDES_PASSWORD>`.

```
GET  /api/decks                            [{name, title}]
GET  /api/decks/{name}                     deck.md
PUT  /api/decks/{name}      ← deck.md      {slides, diagnostics}   creates the deck if new
GET  /api/themes                           [{name, reveal, css, schemas: [{name, example}]}]
GET  /api/themes/{t}/schemas/{s}           {css, example}
PUT  /api/themes/{t}/schemas/{s} ← {css, example}
```

A refactoring session with an LLM is: `GET` the deck, edit, `PUT` it back,
read the diagnostics, look at the preview. Players are public at
`/deck/<name>/`; `/deck/<name>/export.zip` is the self-contained folder
(deck + engine + theme) — open `slides/decks/<name>/index.html` from it, and
print to PDF with `?print-pdf` in Chrome, as with any reveal deck.

## MCP endpoint

`POST /mcp` is a JSON-RPC 2.0 [MCP](https://modelcontextprotocol.io) server —
the same API for a Claude Code session on another machine. It is gated by
`Authorization: Bearer $SLIDES_MCP_TOKEN` alone (unset ⇒ the route answers
503), so a proxy that logs users in for everything else should pass `/mcp`
through untouched. Tools (`src/mcp.rs`):

| Tool | What it does |
|---|---|
| `list_decks` | every deck: title, theme, slide and diagnostic counts |
| `get_deck` / `put_deck` | whole `deck.md` in and out (`put_deck` creates a deck too) |
| `check_deck` | render a draft without saving: slide count + diagnostics |
| `list_slides` | outline: position, column/row, first line, heading, attrs, notes?, diagnostics |
| `get_slide` | one slide's source (and, on request, its HTML) |
| `replace_slide` / `insert_slide` / `delete_slide` | edit one slide by position; separators are managed for you |
| `list_themes` / `get_theme` | themes and their schemas with examples — the vocabulary |
| `get_schema` / `put_schema` | one schema's CSS + example; write to add a slide design |
| `list_assets` | the deck's assets: images in the deck folder (pixel size + the markdown to use them) and PDFs in its sources |
| `view_asset` | look at an image of the deck — the reply carries it as an image (downscaled); an SVG comes back as its source |
| `upload_asset` | add an image or PDF from bytes (`data`, base64) or from text (`text`, an SVG the model drew itself) |
| `fetch_asset` | download a public URL into the deck: images go on slides as `![](file)`, PDFs into the deck's sources |
| `pdf_text` / `render_pdf_page` | find where a figure is in a fetched PDF, look at the page (the reply carries a preview image), and cut a region out to a PNG in the deck folder |
| `delete_asset` | remove an image or PDF (applies at once — files are not under review mode) |
| `open_changeset` | review mode: group the writes that follow under a title the author can accept or reject in one go |
| `get_proposal` / `await_review` / `withdraw_proposal` | review mode: see each changeset and op's status (incl. which other writers' ops it `conflicts` with) and the author's comments, wait for a decision, take an op or a changeset back |
| `where_am_i` / `goto_slide` / `dictate` / `say` | for a client the author is talking to: where they are, take them to a slide, write their dictation, pass a spoken sentence through — see [Voice](#voice) |

Assets: a deck folder is public, so images in it are served at
`/deck/<name>/<file>` and go into `export.zip`; slides use them as
`![caption](file.png)`. PDFs live in `decks/<name>/.sources/`, which is
neither served (dotfiles are 404 on the deck router — that also keeps
`.slides.json` private) nor exported. The author's way in is the editor:
**drop image files anywhere on the page** and they are uploaded to the deck
folder (`POST /api/decks/<name>/assets?name=…`, raw bytes; the type is
sniffed; a phone's HEIC is converted to JPEG on the way in by libheif's
`heif-convert`, which the image installs) — dropped onto the text, the image's markdown is also inserted at
the drop point; dropped onto the ✦ Ask composer (or pasted into it, or
picked with its 📎 button) it is *attached* to the question; the **Assets**
tab lists everything with insert / copy / ask / delete. An attachment is
named at the end of the message (`` Attached: `photo.jpg` (4032×3024) ``) and
the agent looks at it with `view_asset` — which hands the image back as an
image content block, downscaled to 1200 px — before placing it. Names are
confined to the deck folder (`..` and dot-segments are stripped) and the
server keeps the real extension. Fetching is limited to public http(s)
hosts: nothing on the LAN or the host itself. The PDF tools need poppler
(`pdfinfo`, `pdftotext`, `pdftoppm`; the image installs `poppler-utils`).
The in-app agent knows the routine — fetch the paper, `pdf_text` for
"Figure 1", look at the page, crop, check the preview, put the markdown on
a slide.

Slides are addressed by their 1-based position in presentation order (the
"n of m" the player shows). Slide edits are spliced into the source under the
document's lock, so they cannot race an editor's keystrokes; like `PUT
/api/decks/{name}`, every write re-renders, pushes to open editors and
previews, and returns the diagnostics. Connect from Claude Code with

```
claude mcp add --transport http slides https://slides.example.com/mcp \
  --header "Authorization: Bearer $SLIDES_MCP_TOKEN"
```

## Review mode and the in-app agent

Tool edits — over the API, the MCP endpoint, or from the agent — are
**proposals** until the author accepts them. Every deck has a *review tool
edits* switch in the editor header (on by default; `src/review.rs`):

- A proposal is a list of per-slide operations (replace / insert / delete, or a
  whole-deck replace). Each is anchored to the slide it targets by position
  **and** a hash of that slide's source, so edits elsewhere in the deck leave it
  valid, while editing the targeted slide makes it *stale* (reject or
  re-propose; never merged).
- Operations are grouped into **changesets** — one batch of related edits.
  Each ✦ Ask turn is a changeset titled with the request; a remote session
  calls `open_changeset` before a batch (writes made without one land in an
  untitled changeset). A changeset is *open* while its tool is still writing
  and seals when the author acts on it, when the tool opens the next one, or
  when the Ask run ends. The author can **accept all** or **reject all** from
  the changeset's header, or **review** it slide by slide. Accepting all
  applies the ops in order and commits once; any that went stale stay pending
  and are reported.
- A proposal is reviewed as a **fork of the deck**, not as text. The editor's
  **Review** tab lists each changeset's operations as cards with the tool's
  `note` and a rendered thumbnail of the proposed slide (`/deck/<name>/thumb`,
  a chrome-less one-slide player); the line diff is there too, folded away.
  Selecting a card puts the preview into **compare** mode: the current deck
  above and the proposed deck below, both parked on that slide, with prev /
  next (within the changeset) / accept / accept all / reject / comment in a
  bar (keys `n` `p` `a` `A` `r` `c`, `esc` to leave). The lower player is the whole forked deck — arrow around it; its
  added and changed slides carry a dashed outline and a "proposed" badge
  (`data-proposed` on the section, set only on the live proposed rendering).
  A deletion shows as a red overlay on the current slide. "Show proposed deck
  in the preview" browses the fork in the single preview instead.
  Comments are for the agent: `get_proposal` returns them, `await_review`
  blocks until the author acts, `withdraw_proposal` takes an op or a whole
  changeset back.
- Accepting splices the change through the same code the direct tools use;
  nothing else in the proposal moves. State lives in `decks/<name>/.slides.json`.
- Several writers at once — parallel Ask threads (below), remote MCP sessions —
  each get their own changesets (an Ask run's MCP requests carry an
  `X-Slides-Thread` header; a writer re-proposing a slide replaces only its
  *own* earlier op for it). Ops on different slides simply compose in the fork.
  Ops from different changesets that touch the **same slide** (both replace or
  delete it, one inserts after a slide the other deletes, or one rewrites the
  whole deck) are in **conflict**: neither is in the shared fork, each card
  is previewed on its own (`thumb?view=op`, and the compare view's lower player
  shows "this proposal alone"), and neither can be accepted — accept-all skips
  them — until the author settles it from the card or the compare bar:
  **✦ merge with AI** (`m`; the usual choice — starts a *merge thread* that
  is handed both proposals and the author's original requests and writes one
  slide that honours both; its changeset lists the ops it reconciles and its
  first write marks them `merged`), **keep this** (`k`), or **keep other**
  (`o`). Endpoint: `POST /api/decks/<name>/proposal/<op>/conflict/{merge|keep|keep_other}`.

**✦ Ask** opens a chat with an agent that edits the deck for you
(`src/agent.rs`). It is a headless `claude -p` run whose only tools are this
server's own MCP endpoint over loopback, so in review mode its edits arrive as
proposals in the same panel; the cursor's slide is passed as context, and
images attached to the question (dropped, pasted or picked — see Assets
above) are already in the deck and named in the message for `view_asset`. Every
question is its own **thread** — its own `claude` session (follow-ups
`--resume` it; transcripts under `$HOME/.claude`), transcript and changesets —
and threads run **in parallel**: the Ask tab is an inbox of threads with live
status, send from it to ask something new without waiting, open a thread to
read its reply and follow up. Where two threads changed the same slide the
Review tab shows a conflict to merge or settle (above).

The agent is **optional**: when it is not configured the editor has no ✦ Ask
button and everything else works. To turn it on you need three things —
`SLIDES_MCP_TOKEN` (it drives the deck through `/mcp`), a `claude` binary on
`PATH` (build the image with `--build-arg CLAUDE_CLI=1`, or `CLAUDE_CLI=1` in
`.env` with the compose file, and the official installer bakes it in), and
credentials for it: either `ANTHROPIC_API_KEY` in the environment (pay per
token), or a Claude Code OAuth credentials file mounted at
`$HOME/.claude/.credentials.json` (a Claude subscription; mount it read-write,
the CLI refreshes the token in place). It picks its model from
`SLIDES_AGENT_MODEL` (default `claude-opus-5`) and its thinking effort from
`SLIDES_AGENT_EFFORT` (default `medium`; slide edits are routine work and
higher effort mostly buys minutes of thinking). Both can be overridden per
message from the Ask form. The run passes `--include-partial-messages` so the
panel can show what the model is doing (thinking, writing which tool,
replying) with an elapsed timer, and streams the reply as it is written.
Endpoints in `src/api.rs`.

Two things that keep agent turns short: consecutive `insert_slide` calls
after the *same* slide chain in order (so "add three slides after 14" is three
inserts after 14, no arithmetic on positions that do not exist yet), and
`list_slides` / `get_deck` report the theme the deck actually renders with,
so the agent can go straight to `get_theme`.

## Voice

Press **🎙 voice** in the editor header (or F8) and talk (`src/voice.rs`,
`web/src/voice.ts`). A strip along the bottom shows what was heard, what came
of it, and — in a colour you can read from across the room — the **mode**:
what the microphone is for. Speech is ambiguous ("next" is a command, or the
first word of a sentence), and waiting to find out is what makes a voice
interface slow; so the author says which it is.

| Mode | What speech does | Say |
|---|---|---|
| **Navigate** (blue; the default) | every word is a command and nothing is written, so nothing waits: each is carried out as it is heard | “next” · “back” · “next, next, back” · “slide 12” · “back two” · “last” · a slide's title (“closures”) · “the slide about closures” |
| **Dictate** (green) | what is said is written into the slide under the cursor by a small fast model (the *scribe*, `SLIDES_VOICE_MODEL`) — as slide markdown, not a transcript. About a second after the sentence. | just talk · “new slide called …” · “title …” · “bullet …” · “speaker note …” · “delete this slide” · “next slide” · “scratch that” · “take over and …” |
| **✦ Ask** (gold) | what is said is a message for the agent: it fills the Ask tab's box as you talk, and “send” starts (or continues) an ✦ Ask thread, shown in that tab | talk it through · “send” · “scratch that” · “clear” · then “accept” / “reject” |

Switch by saying “navigation mode”, “dictation mode” or “ask mode” (or
“navigate”, “dictate”, “brainstorm”), in any mode, mid-sentence — or click
the mode in the strip. The part of the page the voice acts on carries the
mode's colour: the preview, the text, or the Ask tab. “undo”, “accept”,
“reject”, “where am I” and “stop listening” work in every mode.

**Why it is fast.** The browser's recogniser only calls a sentence finished
a second or so after the speaker stops. The page therefore sends every
*interim* transcript too, and the server acts on those: in Navigate mode
each command word as it arrives (a number waits for a short pause — “slide 1”
may become “slide 12”); in the other modes a *callout* at the end of what
has been said so far — “… closes over y. Next slide.” — the moment it is
heard, with the words before it becoming dictation for the slide they were
said on. The finished sentence then finds its commands already done. If what
was done early turns out not to be what was said, the pointer is put back.

Dictation is the author's own words, so it applies directly and is undone by
voice (or ⌘Z); review mode is for tools. What goes to the agent is reviewed
like any other ✦ Ask. Speech recognition is the browser's (Chrome, Edge,
Safari); nothing is installed. The server logs one line per sentence
(`voice <deck> [mode]: "…" -> action`), which is the place to look when
something felt slow or went wrong.

**The pointer.** The server keeps, per deck, the slide the author is on:
editors report their cursor's slide, and a navigation command moves the
pointer and every open page follows — the editor moves its cursor, a
stand-alone live view (`/deck/<name>/live` on a projector) turns the page.
That is also what lets a remote tool ask where you are and take you somewhere
(below).

**On a phone:** `/voice/<name>` (the *voice* link in the deck list) is the
live deck with a microphone under it and nothing else. It follows the same
pointer, so it works as a remote for the editor on the desk, or alone.

**Through a tool.** The MCP endpoint has four tools for a client you are
*talking to* — Claude Code driven by voice, or a Claude app with this server
added as a connector:

| Tool | |
|---|---|
| `where_am_i` | the deck and slide the author is on, with its source; whether anyone has it open |
| `goto_slide` | by position, `first`/`last`/`next`/`previous`, or `about` — every open editor and live view follows |
| `dictate` | the author's words as a slide's markdown, written straight in (never a proposal; undone by `say("undo")`) |
| `say` | one sentence through the same pipeline as the microphone |

`deck` is optional on these: without it they mean the deck last used by voice
or in an editor. A tool's `say` gets the whole pipeline whatever mode the
microphone is in (modes are for the microphone). An ✦ Ask run cannot call `goto_slide`, `dictate` or `say` —
it proposes, it does not steer the author or write past review. Every
sentence, whichever way it arrived, is one code path (`voice::say`), and what
it did is broadcast to all of the deck's pages.

Clients that take a server URL but cannot send a header (a Claude custom
connector) use `https://slides.example.com/connector/mcp/<SLIDES_CONNECTOR_TOKEN>`
— the same tools, the token in the path (32+ characters; unset ⇒ off). Let it
past the proxy's login like `/mcp`, and strip `Remote-User` there too.

A tool is slower than the microphone: each sentence is a turn of the model
you are talking to before anything reaches this server (seconds), where the
editor's own 🎙 reacts to navigation in tens of milliseconds.

## Running it for real

```
SLIDES_PASSWORD=… docker compose up -d --build
```

binds 127.0.0.1:7100; put a reverse proxy with TLS in front. The password
gates editing and the API; players are public. Sessions live in memory, so a
restart logs everyone out. [`deploy/`](deploy/) has complete examples —
Caddy with TLS, Caddy + basic auth, Caddy + Authelia — and the contract any
other proxy has to meet.

| Variable | Default | Meaning |
|---|---|---|
| `SLIDES_ROOT` | `.` | directory holding `engine/`, `themes/`, `decks/` (created if missing) |
| `SLIDES_BIND` | `127.0.0.1:7100` | listen address |
| `SLIDES_PASSWORD` | unset ⇒ read-only | the shared editing password |
| `TRUST_PROXY_AUTH` | unset | `true` ⇒ a `Remote-User` header is the login (see below) |
| `SLIDES_ADMINS` | unset ⇒ everyone | comma-separated `Remote-User` names who edit every deck; anyone else the proxy admits is a *member* (see below) |
| `SLIDES_MCP_TOKEN` | unset ⇒ `/mcp` off | bearer token for the MCP endpoint |
| `SLIDES_DEFAULT_THEME` | `default` | theme for decks that name none, and the new-deck form's preselection |
| `SLIDES_AGENT_MODEL` / `SLIDES_AGENT_EFFORT` | `claude-opus-5` / `medium` | the ✦ Ask agent's defaults |
| `SLIDES_VOICE_MODEL` | `claude-haiku-5-5` | the scribe: the fast model that takes dictation (needs the `claude` CLI, like the agent; without it a dictated sentence is added as a bullet, verbatim) |
| `SLIDES_CONNECTOR_TOKEN` | unset ⇒ off | the MCP tools at `/connector/mcp/<token>` for clients given a URL, not a header (32+ characters) |
| `ANTHROPIC_API_KEY` | unset | credentials for the agent's `claude` CLI (or mount an OAuth credentials file) |

Behind a proxy that does its own login (Authelia, oauth2-proxy, basic auth …),
set `TRUST_PROXY_AUTH=true` instead of a password: any request carrying a
`Remote-User` header is treated as logged in, and `/login` is never shown. The
proxy must then (a) require login for everything except the public player
paths — `/deck/<name>/` and its assets, `/engine/*`, `/themes/*` — but
including `/deck/<name>/live`, `…/ws` and `…/thumb`, and (b) strip any
client-supplied `Remote-User` on the paths it lets through anonymously,
`/mcp` and `/connector/*` included. Tools reach `/api` with whatever session
the proxy accepts.

If the proxy lets in more people than the deck authors, name the authors in
`SLIDES_ADMINS=kris,kat`. Everyone else is a *member*: the deck list, editor,
live view, proposals and ✦ Ask show them only the decks that list them in
`decks/<name>/.members` (one login per line) — the decks they created, or
were shared. They may create decks (each becomes theirs) and share theirs
with another login via *share* in the editor header (`POST
/api/decks/<name>/members {"user"}`; `GET` lists, `DELETE …/members/<user>`
removes). Themes and schemas are shared by every deck, so only admins write
them. Players stay public regardless — this scopes *editing*, not viewing.
An ✦ Ask run is pinned to the deck it was started from, whoever asked.

## Developing

`make test` runs the renderer's unit tests. The browser code is plain
TypeScript compiled by `tsc` (no bundler); Monaco and monaco-emacs load from
CDNs through Monaco's AMD loader, exactly as in the notes app. The Rust
binary embeds `web/dist/*.js`, so run `make web` after touching `web/src`.

## License

MIT (see `LICENSE`). The vendored reveal.js, KaTeX and fonts have their own
licenses, listed in `THIRD-PARTY.md`.
