// The voice page (/voice/<deck>): the live deck, a microphone, and nothing
// else — the editor without the editor, for a phone. It follows the deck's
// pointer (src/voice.rs): say "go to slide 7" here and this page, the editor
// on the desk and any live view on a projector all turn to it; move the
// cursor in the editor and this page follows.

import type { ClientMsg, ServerMsg, StateView } from "./protocol.js";
import { socketUrl } from "./protocol.js";
import * as voice from "./voice.js";

const $ = <T extends HTMLElement>(id: string) => document.getElementById(id) as T;
const frame = $<HTMLIFrameElement>("preview");
const post = (m: unknown) => frame.contentWindow?.postMessage(m, location.origin);

let ws: WebSocket | null = null;
const send = (m: ClientMsg) => { if (ws?.readyState === WebSocket.OPEN) ws.send(JSON.stringify(m)); };

// What the player was last told, repeated when it says it is ready (it loads
// reveal.js first, and misses anything posted before that).
let at: { h: number; v: number } | null = null;
let proposed = false;
const show = () => {
  post({ type: "view", proposed });
  if (at) post({ type: "goto", ...at });
};
window.addEventListener("message", (e) => {
  if (e.origin === location.origin && e.data?.type === "ready") show();
});

const bar = voice.init({
  mount: $("voice"),
  button: $("mic"),
  send,
  onMode(mode, listening) { if (listening) document.body.dataset.voice = mode; else delete document.body.dataset.voice; },
});

function pending(state: StateView) {
  const n = state.pending;
  $("vp-pending").hidden = n === 0;
  $("vp-pending-text").textContent = n === 1 ? "1 proposed change" : `${n} proposed changes`;
  bar.onPending(n);
  // With something proposed, look at the deck as it would be.
  if (proposed !== n > 0) {
    proposed = n > 0;
    $("preview-badge").hidden = !proposed;
    post({ type: "view", proposed });
    if (at) post({ type: "goto", ...at });
  }
}

function handle(m: ServerMsg) {
  switch (m.type) {
    case "focus":
      at = { h: m.h, v: m.v };
      post({ type: "goto", ...at });
      $("vp-where").textContent = m.of ? `${m.slide} / ${m.of}${m.heading ? ` · ${m.heading}` : ""}` : "";
      break;
    case "voice":
      bar.onEvent(m.event);
      break;
    case "state":
      pending(m.state);
      break;
  }
}

function connect() {
  ws = new WebSocket(socketUrl());
  // `sync` is what gets this page the review state (how many proposals wait).
  ws.onopen = () => send({ type: "sync" });
  ws.onmessage = (ev) => handle(JSON.parse(ev.data) as ServerMsg);
  ws.onclose = () => setTimeout(connect, 1000);
}
connect();

$("vp-prev").onclick = () => send({ type: "say", text: "previous slide" });
$("vp-next").onclick = () => send({ type: "say", text: "next slide" });
$("vp-accept").onclick = () => send({ type: "say", text: "accept" });
$("vp-reject").onclick = () => send({ type: "say", text: "reject" });
