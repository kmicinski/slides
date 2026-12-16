// Wire types shared by the editor and the live preview. The server side and
// the protocol's description are in src/live.rs.

export interface Edit { offset: number; length: number; text: string }
export interface Body { attrs: string; html: string; notes: string }
export interface PatchSlide { line: number; body?: Body }
export interface Diagnostic { line: number; message: string }

/** One proposed operation, as src/review.rs reports it. */
export interface OpView {
  id: number;
  kind: "replace" | "insert" | "delete" | "deck";
  slide: number | null;
  line: number | null;
  vertical: boolean;
  source: string;
  current: string | null;
  note: string;
  status: "pending" | "accepted" | "rejected" | "merged";
  stale: boolean;
  comment: string;
  /** Where the op's result lands: in the proposed deck, or — when in conflict — in the deck with just this op applied (`view=op`). */
  proposed_slide: number | null;
  proposed_col: number;
  proposed_row: number;
  /** The changeset this op belongs to. */
  changeset: number;
  /** Other writers' pending ops on the same slide; empty when there is no conflict. */
  conflicts: number[];
}
/** A batch of ops reviewed together (src/review.rs `Changeset`), with its counts. */
export interface ChangesetView {
  id: number;
  title: string;
  note: string;
  created: number;
  /** Still taking writes from the tool that opened it. */
  open: boolean;
  /** The agent thread writing it; null for a remote session. */
  thread: number | null;
  /** A merge changeset: the ops it reconciles. */
  merges: number[];
  ops: number;
  /** Pending and mergeable (conflicted ones included). */
  pending: number;
  stale: number;
  conflicted: number;
  accepted: number;
  rejected: number;
  merged: number;
}
export interface AgentMsg { role: string; text: string; ts: number }
/** One conversation with the agent (src/review.rs `Thread`); several can run at once. */
export interface ThreadView {
  id: number;
  title: string;
  session: string | null;
  messages: AgentMsg[];
  created: number;
  merge: boolean;
  running: boolean;
}
export interface StateView {
  review: boolean;
  proposal: { id: string; created: number } | null;
  changesets: ChangesetView[];
  ops: OpView[];
  pending: number;
  /** Pending ops in conflict with another. */
  conflicts: number;
  agent: { threads: ThreadView[] };
}
/** An image in the deck folder (src/assets.rs `list`). */
export interface Asset { file: string; url: string; markdown: string; px?: [number, number]; bytes: number }
export interface AssetsView { images: Asset[]; pdfs: { file: string; bytes: number }[] }
export interface AgentEvent { kind: "start" | "text" | "tool" | "error" | "done" | "phase" | "delta"; thread: number; text?: string; model?: string; effort?: string }

/** Where the deck's pointer is (src/voice.rs `Place`). */
export interface Place { slide: number; of: number; h: number; v: number; line: number; heading: string }
/** What a spoken sentence led to (src/voice.rs). `did` carries where the pointer now is. */
export type VoiceMode = "nav" | "dictate" | "ask";

export interface VoiceEvent {
  kind: "heard" | "working" | "did" | "mode" | "thread";
  text: string;
  /** What the microphone is for (on every `did`, and on `mode`). */
  mode?: VoiceMode;
  /** (`mode`) Ask mode's message so far. */
  draft?: string;
  /** (`thread`) the Ask thread a spoken request went to. */
  thread?: number;
  ok?: boolean;
  /** goto | edit | new_slide | delete | undo | accept | reject | agent | agent_done | where | stop | mode | draft | ignored | error | dup | merged */
  action?: string;
  slide?: number;
  of?: number;
  heading?: string;
}

export type ServerMsg =
  | { type: "text"; text: string }
  | { type: "edit"; changes: Edit[] }
  | { type: "patch"; cols: PatchSlide[][]; diags: Diagnostic[] }
  | { type: "saved"; error?: string }
  | { type: "state"; state: StateView }
  | { type: "agent"; event: AgentEvent }
  | ({ type: "focus"; explicit: boolean } & Place)
  | { type: "voice"; event: VoiceEvent };

export type ClientMsg =
  | { type: "sync" }
  | { type: "edit"; changes: Edit[]; hash: number }
  | { type: "view"; proposed: boolean; op?: number }
  | { type: "at"; slide: number }
  | { type: "say"; text: string; interim?: boolean; settled?: boolean; utt?: number };

export function socketUrl(): string {
  const deck = location.pathname.split("/")[2]; // /deck/<name>/live, /voice/<name> or /edit/<name>
  const name = location.pathname.startsWith("/edit/") ? location.pathname.slice(6) : deck;
  return `${location.protocol === "https:" ? "wss" : "ws"}://${location.host}/deck/${name}/ws`;
}
