// In-page stand-ins for alert / confirm / prompt. The browser's own dialogs
// block the page and look like the browser, not the app: a question goes in a
// <dialog> styled like the rest of the editor, and an error or a notice is a
// toast in the corner that goes away by itself.

export interface Ask {
  title: string;
  body?: string;
  /** Label of the confirming button (default "ok"). */
  ok?: string;
  /** The confirming action is destructive: red button. */
  danger?: boolean;
  /** Ask for text: the dialog gets a field, and resolves to its value. */
  input?: { value?: string; placeholder?: string; multiline?: boolean };
}

let dialog: HTMLDialogElement | null = null;
let pending: ((v: string | null) => void) | null = null;

function ensure(): HTMLDialogElement {
  if (dialog) return dialog;
  dialog = document.createElement("dialog");
  dialog.id = "ui-dialog";
  dialog.innerHTML = `<form method="dialog">
    <h3></h3><p class="body"></p>
    <input type="text" hidden><textarea rows="4" hidden></textarea>
    <div class="row"><span class="spacer"></span><button type="button" class="cancel">cancel</button><button type="submit" value="ok" class="ok">ok</button></div>
  </form>`;
  document.body.append(dialog);
  dialog.querySelector<HTMLButtonElement>(".cancel")!.onclick = () => dialog!.close("cancel");
  // ⌘/Ctrl+Enter submits a multi-line answer (plain Enter is a newline there).
  dialog.querySelector("textarea")!.addEventListener("keydown", (e) => {
    if (e.key === "Enter" && (e.metaKey || e.ctrlKey)) { e.preventDefault(); dialog!.querySelector("form")!.requestSubmit(); }
  });
  // Click on the backdrop cancels.
  dialog.addEventListener("click", (e) => { if (e.target === dialog) dialog!.close("cancel"); });
  dialog.addEventListener("close", () => {
    const d = dialog!;
    const ok = d.returnValue === "ok";
    const field = d.querySelector<HTMLInputElement>("input")!.hidden ? d.querySelector("textarea")! : d.querySelector("input")!;
    const resolve = pending;
    pending = null;
    resolve?.(ok ? (field.hidden ? "" : field.value) : null);
  });
  return dialog;
}

/** Shows the dialog; resolves to the answer (the text, or "" for a plain confirmation), or null when dismissed. */
export function ask(o: Ask): Promise<string | null> {
  const d = ensure();
  if (pending) d.close("cancel"); // one at a time: the earlier one is dismissed
  d.querySelector("h3")!.textContent = o.title;
  const body = d.querySelector<HTMLElement>(".body")!;
  body.textContent = o.body ?? "";
  body.hidden = !o.body;
  const input = d.querySelector("input")!, area = d.querySelector("textarea")!;
  input.hidden = !o.input || !!o.input.multiline;
  area.hidden = !o.input || !o.input.multiline;
  const field = o.input?.multiline ? area : input;
  field.value = o.input?.value ?? "";
  field.placeholder = o.input?.placeholder ?? "";
  const okBtn = d.querySelector<HTMLButtonElement>(".ok")!;
  okBtn.textContent = o.ok ?? "ok";
  okBtn.classList.toggle("danger", !!o.danger);
  d.returnValue = "";
  d.showModal();
  if (o.input) { field.focus(); field.select(); } else okBtn.focus();
  return new Promise((resolve) => { pending = resolve; });
}

export const confirm = (o: Ask): Promise<boolean> => ask(o).then((v) => v !== null);
export const prompt = (o: Ask & { input: NonNullable<Ask["input"]> }): Promise<string | null> => ask(o);

/** A notice in the corner. Errors stay longer and until clicked. */
export function toast(text: string, kind: "info" | "error" = "info") {
  let box = document.getElementById("toasts");
  if (!box) { box = document.createElement("div"); box.id = "toasts"; document.body.append(box); }
  const el = document.createElement("div");
  el.className = `toast ${kind}`;
  el.textContent = text;
  el.onclick = () => el.remove();
  box.append(el);
  setTimeout(() => el.remove(), kind === "error" ? 9000 : 3500);
}
