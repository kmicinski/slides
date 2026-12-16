// Voice: the microphone, and the strip that says what it is for.
//
// Speech is ambiguous — "next" is a command, or the first word of a sentence
// — and waiting to find out is what makes a voice interface slow. So the
// microphone is always in one of three **modes**, and the strip shows which,
// in a colour you can read from across the room:
//
//   Navigate  every word is a command; nothing is written. "next", "back",
//             "twelve", a slide's title. Each acts as it is heard.
//   Dictate   what is said is written into the slide under the cursor.
//             "next slide" and "scratch that" still cut in.
//   ✦ Ask     what is said is a message for the agent, put together aloud in
//             the Ask tab's box and sent with "send".
//
// Say "navigation mode" / "dictation mode" / "ask mode" to switch, or click.
//
// This side only listens and shows. Every transcript goes to the server over
// the deck's socket as `{type:"say"}` (src/voice.rs decides what it means, by
// mode), and what came of it comes back as `voice` events to every page of
// the deck. The recogniser (Chrome, Edge, Safari) only calls a sentence
// finished a second or so after the speaker stops, so every *interim*
// transcript is sent too — the moment it changes, and once more (`settled`)
// when nothing further has been heard for a moment. The server acts on
// those; that is where the speed comes from.

import type { ClientMsg, VoiceEvent, VoiceMode } from "./protocol.js";

export interface VoiceHost {
  /** Where the strip goes (an empty element the page provides). */
  mount: HTMLElement;
  /** The page's microphone button. */
  button: HTMLElement;
  send(m: ClientMsg): void;
  /** The mode changed, or the microphone went on or off. */
  onMode?(mode: VoiceMode, listening: boolean): void;
  /** Ask mode: the message so far. */
  onDraft?(text: string): void;
  /** A spoken request went to this Ask thread. */
  onThread?(id: number): void;
}

export interface Voice {
  onEvent(e: VoiceEvent): void;
  /** Proposals waiting for the author. */
  onPending(n: number): void;
  toggle(): void;
}

interface Recognition {
  continuous: boolean;
  interimResults: boolean;
  lang: string;
  maxAlternatives: number;
  onresult: ((e: { resultIndex: number; results: ArrayLike<ArrayLike<{ transcript: string }> & { isFinal: boolean }> }) => void) | null;
  onend: (() => void) | null;
  onerror: ((e: { error: string }) => void) | null;
  start(): void;
  stop(): void;
  abort(): void;
}

const SR = (window as unknown as Record<string, new () => Recognition>).SpeechRecognition
  ?? (window as unknown as Record<string, new () => Recognition>).webkitSpeechRecognition;

/** Nothing more heard for this long (ms): the speaker has paused. */
const PAUSE = 280;
const STOP = /^(stop|pause|quit) (listening|dictation|dictating|recording)\W*$|^(mic|microphone) off\W*$/i;

const MODES: { mode: VoiceMode; label: string; say: string; hint: string }[] = [
  { mode: "nav", label: "Navigate", say: "navigation mode", hint: "“next” · “back” · “slide 7” · “last” · a slide’s title — nothing is written" },
  { mode: "dictate", label: "Dictate", say: "dictation mode", hint: "talk — it is written on this slide · “new slide called …” · “next slide” · “scratch that”" },
  { mode: "ask", label: "✦ Ask", say: "ask mode", hint: "talk it through — it goes in the Ask box · “send” · then “accept” or “reject”" },
];

export function init(host: VoiceHost): Voice {
  host.mount.classList.add("voice-bar");
  host.mount.innerHTML = `<div class="v-modes" role="group" aria-label="what the microphone is for">${MODES.map((m) => `<button type="button" data-mode="${m.mode}" title="say “${m.say}”">${m.label}</button>`).join("")}</div>
<div class="v-lines"><div class="v-heard"></div><div class="v-did"></div></div>
<form class="v-type" hidden><input type="text" autocomplete="off" placeholder="no speech recognition here — type it: next · slide 7 · dictation mode"></form>
<button type="button" class="v-speak" title="say replies aloud">🔈</button><button type="button" class="v-close" title="close (the microphone goes off)">×</button>`;
  const q = <T extends HTMLElement>(sel: string) => host.mount.querySelector<T>(sel)!;
  const heardEl = q(".v-heard"), didEl = q(".v-did");
  const input = q<HTMLInputElement>(".v-type input");

  let on = false; // the microphone is meant to be listening
  let rec: Recognition | null = null;
  let aloud = false;
  let speaking = false;
  let pending = 0;
  let mode: VoiceMode = "nav";
  let draft = ""; // Ask mode: the message so far, as the server has it
  let rest = 0; // timer: back to the mode's hint

  const hint = () => MODES.find((m) => m.mode === mode)!.hint;
  const heard = (text: string, interim = false) => {
    heardEl.textContent = text;
    heardEl.classList.toggle("interim", interim);
  };
  const did = (text: string, kind: "ok" | "error" | "working" | "" = "") => {
    didEl.textContent = text;
    didEl.className = `v-did ${kind}`;
    clearTimeout(rest);
    // What happened gives way to what can be said.
    if (kind !== "working") rest = window.setTimeout(() => { didEl.textContent = hint(); didEl.className = "v-did"; }, kind === "error" ? 9000 : 5000);
  };
  const paint = () => {
    host.button.classList.toggle("on", on);
    host.mount.classList.toggle("listening", on);
    host.mount.dataset.mode = mode;
    for (const b of host.mount.querySelectorAll<HTMLButtonElement>(".v-modes button")) b.classList.toggle("active", b.dataset.mode === mode);
    host.onMode?.(mode, on);
  };
  const setMode = (m: VoiceMode) => {
    if (m === mode) return;
    mode = m;
    heard("");
    paint();
    didEl.textContent = hint();
    didEl.className = "v-did";
  };
  const open = () => { host.mount.hidden = false; };

  const say = (text: string, how: { interim?: boolean; settled?: boolean; utt?: number } = {}) => {
    const t = text.trim();
    if (!t) return;
    if (!how.interim && STOP.test(t)) { stop(); did("microphone off"); return; }
    host.send({ type: "say", text: t, ...how });
  };

  // ---- the recogniser ---------------------------------------------------------
  let ahead = 0; // timer: an interim transcript that has stopped changing
  let lastInterim = "";
  // Numbers the utterances, so the server can tell which final transcript
  // belongs to the interim ones it has already acted on.
  let utt = Math.floor(Math.random() * 1e9) * 1000;

  const listen = () => {
    if (!SR) return;
    const r = new SR();
    rec = r;
    r.continuous = true;
    r.interimResults = true;
    r.lang = "en-US";
    r.maxAlternatives = 1;
    r.onresult = (e) => {
      if (speaking) return; // our own voice, coming back through the speakers
      let interim = "";
      for (let i = e.resultIndex; i < e.results.length; i++) {
        const res = e.results[i];
        const text = res[0].transcript.trim();
        if (res.isFinal) {
          clearTimeout(ahead);
          lastInterim = "";
          heard(text);
          say(text, { utt });
          utt++;
        } else interim += ` ${text}`;
      }
      interim = interim.trim();
      if (!interim) return;
      heard(interim, true);
      // Ask mode: the Ask box fills as it is said.
      if (mode === "ask") host.onDraft?.(`${draft} ${interim}`.trim());
      if (interim !== lastInterim) {
        lastInterim = interim;
        clearTimeout(ahead);
        // At once — a command is acted on mid-sentence — and again at a pause.
        const u = utt;
        say(interim, { interim: true, utt: u });
        ahead = window.setTimeout(() => say(interim, { interim: true, settled: true, utt: u }), PAUSE);
      }
    };
    r.onerror = (e) => {
      if (e.error === "not-allowed" || e.error === "service-not-allowed") {
        on = false;
        paint();
        did("the browser will not give this page the microphone — allow it in the address bar, then press 🎙 again", "error");
      } else if (e.error === "audio-capture") {
        on = false;
        paint();
        did("no microphone found", "error");
      }
      // no-speech, aborted, network: onend restarts it.
    };
    r.onend = () => {
      if (rec !== r) return;
      rec = null;
      // The recogniser gives up after a silence, and on a hiccup: keep it alive
      // while the mic is on. At once: what is said while it is down is lost.
      if (on && !speaking) window.setTimeout(() => { if (on && !rec && !speaking) listen(); }, 0);
    };
    try { r.start(); } catch { /* already started */ }
  };

  const start = () => {
    open();
    if (!SR) {
      q(".v-type").hidden = false;
      did("this browser has no speech recognition (Chrome, Edge and Safari do) — type commands instead", "error");
      input.focus();
      return;
    }
    on = true;
    paint();
    didEl.textContent = hint();
    didEl.className = "v-did";
    listen();
  };
  function stop() {
    on = false;
    clearTimeout(ahead);
    const r = rec;
    rec = null;
    try { r?.abort(); } catch { /* not running */ }
    paint();
  }
  const toggle = () => (on ? stop() : start());

  // ---- replies aloud ----------------------------------------------------------
  // The recogniser would hear the reply and take it for the next command, so
  // it is switched off while the page talks.
  const speak = (text: string) => {
    if (!aloud || !("speechSynthesis" in window) || !text) return;
    const u = new SpeechSynthesisUtterance(text.replace(/[·“”]/g, " "));
    u.rate = 1.15;
    const resume = () => { speaking = false; if (on && !rec) listen(); };
    u.onend = resume;
    u.onerror = resume;
    speaking = true;
    try { rec?.abort(); } catch { /* not running */ }
    speechSynthesis.cancel();
    speechSynthesis.speak(u);
  };

  // ---- the strip --------------------------------------------------------------
  host.button.addEventListener("click", toggle);
  for (const b of host.mount.querySelectorAll<HTMLButtonElement>(".v-modes button")) {
    b.onclick = () => say(MODES.find((m) => m.mode === b.dataset.mode)!.say);
  }
  q(".v-close").onclick = () => { stop(); host.mount.hidden = true; };
  q(".v-speak").onclick = () => {
    aloud = !aloud;
    q(".v-speak").classList.toggle("on", aloud);
    if (!aloud) speechSynthesis?.cancel();
    did(aloud ? "replies are spoken aloud" : "replies are shown only");
  };
  q<HTMLFormElement>(".v-type").onsubmit = (e) => {
    e.preventDefault();
    heard(input.value);
    say(input.value);
    input.value = "";
  };
  // F8 anywhere, the editor included (where it would otherwise jump to the next problem).
  window.addEventListener("keydown", (e) => {
    if (e.key !== "F8") return;
    e.preventDefault();
    e.stopPropagation();
    toggle();
  }, true);
  paint();

  return {
    toggle,
    onPending(n) { pending = n; },
    onEvent(e) {
      if (e.mode) setMode(e.mode);
      switch (e.kind) {
        case "mode":
          // Sent to every page as it connects: not a reason to open the strip.
          if (e.draft !== undefined) {
            draft = e.draft;
            host.onDraft?.(e.draft);
            if (mode === "ask" && e.draft) heard(e.draft);
          }
          break;
        case "thread":
          if (e.thread !== undefined) host.onThread?.(e.thread);
          break;
        case "heard":
          open();
          if (mode !== "ask") heard(e.text);
          break;
        case "working":
          open();
          did(`✎ ${e.text}`, "working");
          break;
        case "did":
          if (e.action === "dup" || e.action === "merged") break;
          open();
          if (e.action === "stop") { stop(); did("microphone off"); break; }
          if (e.action === "ignored") { did(e.text ? `· ${e.text}` : hint()); break; }
          if (e.action === "mode") { didEl.textContent = hint(); didEl.className = "v-did"; speak(MODES.find((m) => m.mode === mode)!.label.replace("✦ ", "")); break; }
          did(`${e.ok ? "→" : "✕"} ${e.text}`, e.ok ? "ok" : "error");
          // Spoken replies stay short: where you are, or what went wrong.
          if (!e.ok) speak(e.text);
          else if (e.action === "goto" || e.action === "where" || e.action === "new_slide") speak(e.heading ? `slide ${e.slide}, ${e.heading}` : `slide ${e.slide}`);
          else if (e.action === "agent_done") speak(pending ? "the agent has a proposal" : "the agent is done");
          else if (e.action !== "edit" && e.action !== "draft") speak(e.text);
          break;
      }
    },
  };
}
