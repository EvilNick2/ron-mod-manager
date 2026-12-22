// Controller input for the launch window. Steam's Big Picture passes the controller through to the
// game it started, which is the manager here, so the window has to read it itself.

// Standard mapping, the same for Xbox, PlayStation and Steam's virtual pads
const CONFIRM = 0;
const UP = 12;
const DOWN = 13;
const LEFT = 14;
const RIGHT = 15;
const STICK = 0.6;

type Input = "confirm" | "prev" | "next";

function held(): Set<Input> {
  const out = new Set<Input>();
  for (const pad of navigator.getGamepads?.() ?? []) {
    if (!pad) continue;
    const on = (i: number) => pad.buttons[i]?.pressed ?? false;
    const [x = 0, y = 0] = pad.axes;
    if (on(CONFIRM)) out.add("confirm");
    if (on(UP) || on(LEFT) || x < -STICK || y < -STICK) out.add("prev");
    if (on(DOWN) || on(RIGHT) || x > STICK || y > STICK) out.add("next");
  }
  return out;
}

/// Moves focus through the buttons and checkboxes under `root` and presses the focused one. Returns a stop function.
export function startGamepadNav(root: HTMLElement): () => void {
  let last = new Set<Input>();
  let frame = 0;

  const targets = () => Array.from(root.querySelectorAll<HTMLElement>("button:not(:disabled), input:not(:disabled)"));

  // The label of the last focused control, to find it again once the step has changed
  let lastLabel = "";
  root.addEventListener("focusin", (e) => (lastLabel = label(e.target as HTMLElement)));
  const label = (el: HTMLElement) => (el.closest("label") ?? el).textContent?.trim() ?? "";

  // A step shown after the page loaded does not get its autofocus, so focus lands on the same control
  // as before when the new step has one, else on the step's main button
  function focusDefault(all: HTMLElement[]) {
    const same = all.find((el) => label(el) === lastLabel);
    (same ?? root.querySelector<HTMLElement>("[autofocus]:not(:disabled)") ?? all[0]).focus();
  }

  function act(input: Input) {
    const all = targets();
    if (all.length === 0) return;
    // Marks focus as coming from the controller, so it is drawn as it is for the keyboard
    document.body.dataset.pad = "";
    const at = all.indexOf(document.activeElement as HTMLElement);
    if (at < 0) return focusDefault(all);
    if (input === "confirm") all[at].click();
    else all[(at + (input === "next" ? 1 : all.length - 1)) % all.length].focus();
  }

  function poll() {
    // A pressed button can take the focus with it when the step changes
    if ("pad" in document.body.dataset && !root.contains(document.activeElement)) {
      const all = targets();
      if (all.length > 0) focusDefault(all);
    }
    const now = held();
    for (const input of now) if (!last.has(input)) act(input);
    last = now;
    frame = requestAnimationFrame(poll);
  }

  const mouse = () => delete document.body.dataset.pad;
  window.addEventListener("mousemove", mouse);
  frame = requestAnimationFrame(poll);
  return () => {
    cancelAnimationFrame(frame);
    window.removeEventListener("mousemove", mouse);
  };
}
