// The editor page: Monaco on the left, the live player in an iframe on the
// right. One WebSocket carries edits out and the text, forwarded edits,
// slide line numbers and diagnostics in (protocol in src/live.rs). The iframe
// has its own socket for slide bodies; this page only tells it which slide
// the cursor is on, and it tells this page which source line was clicked.
//
// Image files can be dropped anywhere on the page: they are uploaded to the
// deck folder (review.ts does the posting). Dropped onto the text, the image's
// markdown is also inserted where it landed; onto the Ask composer, it is
// attached to the question; anywhere else — the preview included, which
// forwards its drops (live.ts) — it just becomes an asset.

import type { ClientMsg, Diagnostic, ServerMsg } from "./protocol.js";
import { socketUrl } from "./protocol.js";
import * as review from "./review.js";
import * as ui from "./ui.js";
import * as voiceBar from "./voice.js";

const MONACO = "https://cdnjs.cloudflare.com/ajax/libs/monaco-editor/0.45.0/min/vs";
const EMACS = "https://cdn.jsdelivr.net/npm/monaco-emacs@0.3.0/dist/monaco-emacs";
const statusEl = document.getElementById("status")!;
const preview = document.getElementById("preview") as HTMLIFrameElement;
const status = (s: string) => { statusEl.textContent = s; };

// share: let another login (someone the proxy knows) edit this deck too.
document.getElementById("share")?.addEventListener("click", async () => {
  const deck = document.body.dataset.deck ?? "";
  const user = (await ui.prompt({ title: "Share this deck", body: "With someone who already logs in here — their login name. They can then open and edit it.", ok: "share", input: { placeholder: "login name" } }))?.trim();
  if (!user) return;
  const r = await fetch(`/api/decks/${deck}/members`, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ user }) });
  if (r.ok) ui.toast(`shared with ${user} — editors: ${((await r.json()) as string[]).join(", ")}`);
  else ui.toast(`share failed: ${await r.text()}`, "error");
});

// ---- player iframes -----------------------------------------------------------

/**
 * One player iframe. It remembers which deck and slide it was last told to
 * show and repeats that when the frame says it is `ready` — a message posted
 * before the frame's script runs (it loads reveal.js first, and the proposed
 * pane starts hidden) is simply dropped, and a reloaded frame starts over.
 */
class Player {
  proposed = false;
  op: number | undefined; // show the deck with just this op applied (a conflicted op)
  at: { h: number; v: number } | null = null;
  constructor(readonly frame: HTMLIFrameElement) {}
  private post(m: unknown) { this.frame.contentWindow?.postMessage(m, location.origin); }
  view(proposed: boolean, op?: number) { this.proposed = proposed; this.op = op; this.post({ type: "view", proposed, op }); }
  goto(h: number, v: number) { this.at = { h, v }; this.post({ type: "goto", h, v }); }
  repeat() {
    this.post({ type: "view", proposed: this.proposed, op: this.op });
    if (this.at) this.post({ type: "goto", ...this.at });
  }
}
const players = {
  current: new Player(preview),
  proposed: new Player(document.getElementById("preview2") as HTMLIFrameElement),
};
window.addEventListener("message", (e) => {
  if (e.origin !== location.origin || e.data?.type !== "ready") return;
  for (const p of Object.values(players)) if (p.frame.contentWindow === e.source) p.repeat();
});

/** 32-bit FNV-1a over code points; must match `fnv1a` in src/live.rs. */
function fnv1a(s: string): number {
  let h = 0x811c9dc5;
  for (const ch of s) {
    h ^= ch.codePointAt(0)!;
    h = Math.imul(h, 0x01000193);
  }
  return h >>> 0;
}

// ---- cursor → slide ---------------------------------------------------------

let cols: number[][] = []; // first source line of every slide, by column and row
let shown = "";
let previewProposed = false; // the preview shows the proposed deck: its slides are not ours to follow
let comparing = false; // compare mode: both players are parked on a proposed op

function slideAt(line: number): { h: number; v: number } {
  let h = 0;
  while (h + 1 < cols.length && cols[h + 1][0] <= line) h++;
  let v = 0;
  while (v + 1 < (cols[h]?.length ?? 0) && cols[h][v + 1] <= line) v++;
  return { h, v };
}

/** 1-based position, in presentation order, of the slide a source line is in. */
function slideNumber(line: number): number {
  const { h, v } = slideAt(line);
  let n = v + 1;
  for (let i = 0; i < h; i++) n += cols[i].length;
  return n;
}

function follow(line: number) {
  if (previewProposed || comparing) return;
  const { h, v } = slideAt(line);
  const key = `${h},${v}`;
  if (key !== shown) {
    shown = key;
    players.current.goto(h, v);
  }
}

// ---- editor -----------------------------------------------------------------

require.config({ paths: { vs: MONACO, "monaco-emacs": EMACS } });
require(["vs/editor/editor.main", "monaco-emacs"], (_monaco, emacs) => {
  monaco.editor.defineTheme("solarized-light", {
    base: "vs",
    inherit: true,
    rules: [
      { token: "", foreground: "657b83", background: "fdf6e3" },
      { token: "comment", foreground: "93a1a1", fontStyle: "italic" },
      { token: "keyword", foreground: "859900" },
      { token: "string", foreground: "2aa198" },
      { token: "number", foreground: "d33682" },
      { token: "type", foreground: "b58900" },
      { token: "variable", foreground: "268bd2" },
      { token: "markup.heading", foreground: "cb4b16", fontStyle: "bold" },
      { token: "markup.bold", fontStyle: "bold" },
      { token: "markup.italic", fontStyle: "italic" },
    ],
    colors: {
      "editor.background": "#fdf6e3",
      "editor.foreground": "#657b83",
      "editor.lineHighlightBackground": "#eee8d5",
      "editor.selectionBackground": "#eee8d5",
      "editorCursor.foreground": "#657b83",
      "editorLineNumber.foreground": "#93a1a1",
      "editorLineNumber.activeForeground": "#657b83",
      "editorIndentGuide.background": "#eee8d5",
      "editorWhitespace.foreground": "#eee8d5",
    },
  });
  const editor = monaco.editor.create(document.getElementById("editor")!, {
    value: "",
    language: "markdown",
    theme: "solarized-light",
    fontSize: 14,
    fontFamily: '"JetBrains Mono", "SF Mono", Menlo, Consolas, monospace',
    lineHeight: 1.6,
    lineNumbers: "on",
    // Soft-wrap at a readable measure rather than the pane edge (narrower panes still wrap at their width).
    wordWrap: "bounded",
    wordWrapColumn: 100,
    minimap: { enabled: false },
    scrollBeyondLastLine: true,
    automaticLayout: true,
    tabSize: 2,
    insertSpaces: true,
    renderWhitespace: "selection",
    padding: { top: 12, bottom: 12 },
    cursorSmoothCaretAnimation: "on",
    smoothScrolling: true,
    occurrencesHighlight: "off",
    folding: false,
    quickSuggestions: false,
  });
  new (emacs as MonacoEmacsModule).EmacsExtension(editor).start();
  connect(editor);
});

function connect(editor: monaco.editor.IStandaloneCodeEditor) {
  const model = editor.getModel()!;
  let ws: WebSocket;
  let applyingRemote = false;
  const remote = (f: () => void) => { applyingRemote = true; try { f(); } finally { applyingRemote = false; } };
  const send = (m: ClientMsg) => { if (ws.readyState === WebSocket.OPEN) ws.send(JSON.stringify(m)); };
  const rangeOf = (offset: number, length: number) => {
    const a = model.getPositionAt(offset), b = model.getPositionAt(offset + length);
    return new monaco.Range(a.lineNumber, a.column, b.lineNumber, b.column);
  };
  const markers = (diags: Diagnostic[]) =>
    monaco.editor.setModelMarkers(model, "slides", diags.map((d) => {
      const line = Math.min(d.line, model.getLineCount());
      return { severity: monaco.MarkerSeverity.Error, message: d.message, startLineNumber: line, startColumn: 1, endLineNumber: line, endColumn: model.getLineMaxColumn(line) };
    }));

  /** Insert text at the cursor on a line of its own (an image's markdown). */
  const insertText = (text: string) => {
    const pos = editor.getPosition() ?? { lineNumber: 1, column: 1 };
    const lineText = model.getLineContent(pos.lineNumber);
    const before = lineText.slice(0, pos.column - 1), after = lineText.slice(pos.column - 1);
    const t = (before.trim() ? "\n" : "") + text + (after.trim() ? "\n" : "");
    editor.executeEdits("assets", [{ range: new monaco.Range(pos.lineNumber, pos.column, pos.lineNumber, pos.column), text: t }]);
    editor.pushUndoStop();
    editor.focus();
  };

  const panel = review.init({
    deck: document.body.dataset.deck ?? "",
    gotoLine(line) {
      const last = model.getLineCount();
      const l = Math.min(Math.max(1, line), last);
      editor.setPosition({ lineNumber: l, column: 1 });
      editor.revealLineInCenter(l, monaco.editor.ScrollType.Smooth);
    },
    showProposed(on, at) {
      previewProposed = on;
      document.getElementById("preview-badge")!.hidden = !on;
      document.getElementById("preview-pane")!.classList.toggle("proposed", on);
      players.current.view(on);
      if (on && at) players.current.goto(at.h, at.v);
      if (!on) { shown = ""; follow(editor.getPosition()?.lineNumber ?? 1); }
    },
    compare(op) {
      const pane = document.getElementById("preview-pane")!;
      const bar = document.getElementById("compare-bar")!;
      const pane2 = document.getElementById("pane-proposed")!;
      const overlay = document.getElementById("delete-overlay")!;
      const label1 = document.getElementById("label-current")!;
      comparing = !!op;
      pane.classList.toggle("compare", comparing);
      bar.hidden = pane2.hidden = label1.hidden = !comparing;
      if (!op) {
        overlay.hidden = true;
        if (!previewProposed) { shown = ""; follow(editor.getPosition()?.lineNumber ?? 1); }
        return;
      }
      // Top: the real deck at the slide the op touches (for an insert, the one it follows).
      players.current.view(false);
      if (op.line) {
        const { h, v } = slideAt(op.line);
        shown = `${h},${v}`;
        players.current.goto(h, v);
      } else if (op.kind === "deck" || !op.slide) {
        players.current.goto(0, 0);
      }
      overlay.hidden = op.kind !== "delete";
      // Bottom: the forked deck at where the op's result landed — or, for an
      // op in conflict (left out of the shared fork), the deck with just it applied.
      players.proposed.view(true, op.conflicts.length ? op.id : undefined);
      if (op.proposed_col) players.proposed.goto(op.proposed_col - 1, op.proposed_row - 1);
    },
    insertText,
    status,
    cursorSlide() {
      const line = editor.getPosition()?.lineNumber;
      if (!line || !cols.length) return null;
      const { h, v } = slideAt(line);
      const slide = slideNumber(line);
      const from = cols[h][v];
      let heading = "";
      for (let l = from; l <= Math.min(from + 6, model.getLineCount()); l++) {
        const t = model.getLineContent(l).trim();
        if (t.startsWith("#")) { heading = t.replace(/^#+\s*/, ""); break; }
      }
      return { slide, heading };
    },
  });

  // ---- voice: the microphone, and the deck's pointer ----------------------------
  // The server keeps a pointer — the slide the author is on — so a spoken
  // "go to slide 7" (or a tool's goto_slide) can move it and a tool can ask
  // where it is. This editor reports its cursor's slide, and follows the
  // pointer when someone asks to go somewhere (`explicit`).
  let spokenDraft = "";
  const voice = voiceBar.init({
    mount: document.getElementById("voice")!,
    button: document.getElementById("mic")!,
    send: (m) => send(m),
    // The page shows what the voice is acting on: the slides, the text, or the Ask tab.
    onMode(mode, listening) {
      if (listening) document.body.dataset.voice = mode; else delete document.body.dataset.voice;
      if (listening && mode === "ask") panel.showAsk();
    },
    // Ask mode speaks into the Ask box (and leaves alone what was typed there otherwise).
    onDraft(text) {
      if (text === spokenDraft) return;
      spokenDraft = text;
      panel.voiceDraft(text);
    },
    onThread(id) { panel.showThread(id); },
  });
  let reported = 0;
  const report = () => {
    if (!cols.length) return;
    const n = slideNumber(editor.getPosition()?.lineNumber ?? 1);
    if (n !== reported) { reported = n; send({ type: "at", slide: n }); }
  };
  /** Put the cursor on a slide's first line of content (its own first line is the blank after the separator). */
  const landOn = (line: number, focus: boolean) => {
    const last = model.getLineCount();
    let l = Math.min(Math.max(1, line), last);
    while (l < last && model.getLineContent(l).trim() === "") l++;
    editor.setPosition({ lineNumber: l, column: model.getLineFirstNonWhitespaceColumn(l) || 1 });
    // Immediate, not smooth: the Emacs keybindings keep the cursor inside the
    // viewport on every scroll event, so an animated scroll across the deck
    // drags the cursor back to wherever the animation happens to be.
    editor.revealLineInCenter(l, monaco.editor.ScrollType.Immediate);
    if (focus) editor.focus();
    flash.set([{ range: new monaco.Range(l, 1, l, 1), options: { isWholeLine: true, className: "jump-line" } }]);
    clearTimeout(unflash);
    unflash = window.setTimeout(() => flash.clear(), 900);
  };
  const flash = editor.createDecorationsCollection();
  let unflash = 0;

  const handle = (m: ServerMsg) => {
    switch (m.type) {
      case "text":
        if (fnv1a(model.getValue()) !== fnv1a(m.text)) {
          const pos = editor.getPosition();
          remote(() => model.pushEditOperations([], [{ range: model.getFullModelRange(), text: m.text }], () => null));
          if (pos) editor.setPosition(pos);
        }
        status("synced");
        break;
      case "edit":
        remote(() => model.applyEdits(m.changes.map((c) => ({ range: rangeOf(c.offset, c.length), text: c.text }))));
        break;
      case "patch":
        cols = m.cols.map((c) => c.map((s) => s.line));
        markers(m.diags);
        follow(editor.getPosition()?.lineNumber ?? 1);
        report();
        break;
      case "saved":
        status(m.error ? `save failed: ${m.error}` : "saved");
        break;
      case "state":
        panel.onState(m.state);
        voice.onPending(m.state.pending);
        break;
      case "agent":
        panel.onAgent(m.event);
        break;
      case "focus":
        // Someone asked to go there. (Without `explicit` it is another page's cursor: not ours to follow.)
        if (m.explicit && slideNumber(editor.getPosition()?.lineNumber ?? 1) !== m.slide) landOn(m.line, false);
        break;
      case "voice":
        voice.onEvent(m.event);
        break;
    }
  };

  const open = () => {
    ws = new WebSocket(socketUrl());
    ws.onopen = () => { reported = 0; send({ type: "sync" }); };
    ws.onclose = () => { status("disconnected, retrying…"); setTimeout(open, 1000); };
    ws.onmessage = (ev) => handle(JSON.parse(ev.data) as ServerMsg);
  };

  model.onDidChangeContent((e) => {
    if (applyingRemote) return;
    status("editing");
    send({
      type: "edit",
      changes: e.changes.map((c) => ({ offset: c.rangeOffset, length: c.rangeLength, text: c.text })),
      hash: fnv1a(model.getValue()),
    });
  });
  editor.onDidChangeCursorPosition((e) => { follow(e.position.lineNumber); report(); });
  open();

  // ---- files dropped on the page -----------------------------------------------
  // Capture phase, files only: Monaco's own drag-and-drop (text) is left alone.
  const hasFiles = (e: DragEvent) => !!e.dataTransfer && Array.from(e.dataTransfer.types).includes("Files");
  const hint = document.getElementById("drop-hint")!;
  let depth = 0;
  const dragging = (on: boolean) => { if (!on) depth = 0; document.body.classList.toggle("dragging", on); hint.hidden = !on; };
  const landed = async (files: File[], where: "editor" | "ask" | "page") => {
    if (where === "ask") return panel.attach(files);
    const added = await panel.upload(files);
    if (where === "editor") {
      // Images go in at the drop point; a PDF has no markdown (it is a source).
      for (const a of added) if (a.markdown) insertText(a.markdown);
    } else if (added.length) panel.showAssets();
  };
  document.addEventListener("dragenter", (e) => { if (!hasFiles(e)) return; e.preventDefault(); depth++; dragging(true); }, true);
  document.addEventListener("dragleave", (e) => { if (!hasFiles(e)) return; if (--depth <= 0) dragging(false); }, true);
  document.addEventListener("dragover", (e) => { if (!hasFiles(e)) return; e.preventDefault(); e.stopPropagation(); e.dataTransfer!.dropEffect = "copy"; }, true);
  document.addEventListener("drop", (e) => {
    if (!hasFiles(e)) return;
    e.preventDefault();
    e.stopPropagation();
    dragging(false);
    const files = Array.from(e.dataTransfer!.files);
    const target = e.target as HTMLElement | null;
    if (target?.closest("#ask-form")) void landed(files, "ask");
    else if (target?.closest("#editor")) {
      const t = editor.getTargetAtClientPoint(e.clientX, e.clientY);
      if (t?.position) editor.setPosition(t.position);
      void landed(files, "editor");
    } else void landed(files, "page");
  }, true);
  // Drops on the preview arrive from the iframe (live.ts).
  window.addEventListener("message", (e) => {
    if (e.origin !== location.origin) return;
    if (e.data?.type === "drag") dragging(!!e.data.on);
    if (e.data?.type === "files") void landed(Array.from(e.data.files as File[]), "page");
  });

  // ---- preview click → cursor ------------------------------------------------
  // A slide's own line is the blank line after its separator; land on the
  // first non-blank line at or after the target so the cursor sits on content.
  window.addEventListener("message", (e) => {
    if (e.origin !== location.origin || e.data?.type !== "edit") return;
    landOn(Number(e.data.line) || 1, true);
  });
}

// ---- pane divider -------------------------------------------------------------

const divider = document.getElementById("divider")!;
divider.addEventListener("pointerdown", (e) => {
  divider.setPointerCapture(e.pointerId);
  preview.style.pointerEvents = "none"; // or the iframe swallows the drag
  const move = (ev: PointerEvent) =>
    document.documentElement.style.setProperty("--editor-width", `${Math.max(240, ev.clientX)}px`);
  const up = () => {
    divider.removeEventListener("pointermove", move);
    divider.removeEventListener("pointerup", up);
    preview.style.pointerEvents = "";
  };
  divider.addEventListener("pointermove", move);
  divider.addEventListener("pointerup", up);
});
