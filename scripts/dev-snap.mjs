// `scripts/dev snap`: open the dev app's Broadway page in headless Chrome, click,
// hover, press keys, scroll or wait as asked, and save the window as a PNG.
//
//   node dev-snap.mjs URL PROFILE_DIR OUT.png [X,Y|move:X,Y|key:[ctrl+][shift+][alt+]NAME|scroll:X,Y,NOTCHES|WAIT_MS ...]
import { spawn } from "node:child_process";
import { mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";

const USAGE = "usage: scripts/dev snap FILE.png [X,Y|move:X,Y|key:[ctrl+][shift+][alt+]NAME|scroll:X,Y,NOTCHES|WAIT_MS ...]";
const [url, profile, out, ...args] = process.argv.slice(2);
if (!out?.endsWith(".png")) {
  console.error(USAGE);
  process.exit(2);
}
// Broadway draws the window at (100, 100); this fits it with a margin.
const VIEWPORT = { width: 1400, height: 1000 };
// Broadway streams the window after the page connects; give it this long.
const SETTLE_MS = 3000;
// A press too soon after the pointer moves can land before Broadway saw the move.
const MOVE_TO_PRESS_MS = 100;
// The window takes focus on the first click, and reel rescans the card when it
// gains focus (scheduleCardScan in ui/app.js, 500 ms later), which redraws the
// card panel and undoes a click made meanwhile. A click on the page outside the
// window doesn't focus it. So the first click goes to the window's bottom-left
// corner, empty margin on the dashboard, and the steps start once that redraw
// is done.
const FOCUS_CLICK = "108,960";
const FOCUS_RESCAN_MS = 1500;
// Broadway reads a key press's legacy key code, which CDP sends only when given.
const KEY_VK = { Escape: 27, Enter: 13, " ": 32, ArrowLeft: 37, ArrowUp: 38, ArrowRight: 39, ArrowDown: 40, PageUp: 33, PageDown: 34, Home: 36, End: 35, Tab: 9, Backspace: 8, Delete: 46 };
for (const c of "abcdefghijklmnopqrstuvwxyz") KEY_VK[c] = c.toUpperCase().charCodeAt(0);
for (const c of "0123456789") KEY_VK[c] = c.charCodeAt(0);
const KEY_CODES = { " ": "Space" };
// The DOM's name for the space bar is " ", which is awkward to pass in a shell.
const KEY_ALIASES = { Space: " " };
// CDP's modifier bits for a key press.
const MODIFIER_BITS = { alt: 1, ctrl: 2, meta: 4, shift: 8 };
// Broadway sends a scroll's direction and not its distance (onMouseWheel in
// gtk3's broadway.js), so each wheel event is one notch, whatever its delta.
const NOTCH_DELTA = 100;
for (const c of "abcdefghijklmnopqrstuvwxyz") KEY_CODES[c] = `Key${c.toUpperCase()}`;
for (const c of "0123456789") KEY_CODES[c] = `Digit${c}`;
// A page that stopped answering would otherwise hang the snap for good.
const CALL_TIMEOUT_MS = 15000;

// Every step is read before Chrome starts, so a typo fails the snap instead of
// sending nothing and saving a picture of the app not reacting.
const point = (text) => {
  const xy = text.split(",").map(Number);
  return xy.length === 2 && xy.every(Number.isFinite) ? xy : null;
};
function parseStep(step) {
  if (step.startsWith("key:")) {
    const [, held, named] = /^((?:(?:alt|ctrl|meta|shift)\+)*)(.+)$/.exec(step.slice(4)) ?? [];
    const key = KEY_ALIASES[named] ?? named;
    if (!key || (!(key in KEY_VK) && key.length !== 1)) return null;
    const modifiers = held.split("+").reduce((bits, m) => bits | (MODIFIER_BITS[m] ?? 0), 0);
    return { kind: "key", key, modifiers };
  }
  if (step.startsWith("move:")) {
    const xy = point(step.slice(5));
    return xy && { kind: "move", xy };
  }
  if (step.startsWith("scroll:")) {
    const [x, y, notches] = step.slice(7).split(",").map(Number);
    if (![x, y].every(Number.isFinite) || !Number.isInteger(notches) || notches === 0) return null;
    return { kind: "scroll", xy: [x, y], notches };
  }
  if (step.includes(",")) {
    const xy = point(step);
    return xy && { kind: "click", xy };
  }
  const ms = Number(step);
  return step !== "" && Number.isInteger(ms) && ms >= 0 ? { kind: "wait", ms } : null;
}
const steps = [FOCUS_CLICK, String(FOCUS_RESCAN_MS), ...args].map((step) => {
  const parsed = parseStep(step);
  if (!parsed) {
    console.error(`can't read step ${JSON.stringify(step)}\n${USAGE}`);
    process.exit(2);
  }
  return parsed;
});

rmSync(profile, { recursive: true, force: true });
mkdirSync(profile, { recursive: true });
const chrome = spawn(
  "google-chrome-stable",
  [
    "--headless=new",
    "--remote-debugging-port=0",
    `--user-data-dir=${profile}`,
    "--no-first-run",
    "--password-store=basic",
    "about:blank",
  ],
  { stdio: "ignore" },
);
chrome.on("error", (e) => {
  console.error(`couldn't start Chrome: ${e.message}`);
  process.exit(1);
});
for (const sig of ["SIGINT", "SIGTERM"]) {
  process.on(sig, () => {
    chrome.kill();
    process.exit(1);
  });
}
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

try {
  let port;
  for (let i = 0; i < 50 && !port; i++) {
    await sleep(200);
    try {
      port = readFileSync(`${profile}/DevToolsActivePort`, "utf8").split("\n")[0];
    } catch {}
  }
  if (!port) throw new Error("headless Chrome did not start");
  const pages = await (await fetch(`http://127.0.0.1:${port}/json`)).json();
  const ws = new WebSocket(pages.find((t) => t.type === "page").webSocketDebuggerUrl);
  await new Promise((r) => ws.addEventListener("open", r));
  let id = 0;
  const waiting = new Map();
  ws.addEventListener("message", (e) => {
    const m = JSON.parse(e.data);
    waiting.get(m.id)?.(m);
    waiting.delete(m.id);
  });
  const call = (method, params = {}) =>
    new Promise((resolve, reject) => {
      const n = ++id;
      const timer = setTimeout(() => reject(new Error(`${method} got no answer`)), CALL_TIMEOUT_MS);
      waiting.set(n, (m) => {
        clearTimeout(timer);
        if (m.error) reject(new Error(`${method}: ${m.error.message}`));
        else resolve(m);
      });
      ws.send(JSON.stringify({ id: n, method, params }));
    });

  await call("Emulation.setDeviceMetricsOverride", { ...VIEWPORT, deviceScaleFactor: 1, mobile: false });
  await call("Page.navigate", { url });
  await sleep(SETTLE_MS);
  for (const step of steps) {
    if (step.kind === "key") {
      // A single character is typed as well as pressed, as a real key press
      // would, unless Ctrl or Alt is held.
      const { key, modifiers } = step;
      const typed = key.length === 1 && !(modifiers & (MODIFIER_BITS.ctrl | MODIFIER_BITS.alt));
      const press = { key, code: KEY_CODES[key] ?? key, windowsVirtualKeyCode: KEY_VK[key], modifiers };
      await call("Input.dispatchKeyEvent", { ...press, type: typed ? "keyDown" : "rawKeyDown", text: typed ? key : undefined });
      await call("Input.dispatchKeyEvent", { ...press, type: "keyUp" });
    } else if (step.kind === "move") {
      const [x, y] = step.xy;
      await call("Input.dispatchMouseEvent", { type: "mouseMoved", x, y });
    } else if (step.kind === "scroll") {
      const [x, y] = step.xy;
      const deltaY = Math.sign(step.notches) * NOTCH_DELTA;
      for (let i = 0; i < Math.abs(step.notches); i++) {
        await call("Input.dispatchMouseEvent", { type: "mouseWheel", x, y, deltaX: 0, deltaY });
      }
    } else if (step.kind === "wait") {
      await sleep(step.ms);
    } else {
      const [x, y] = step.xy;
      await call("Input.dispatchMouseEvent", { type: "mouseMoved", x, y });
      await sleep(MOVE_TO_PRESS_MS);
      await call("Input.dispatchMouseEvent", { type: "mousePressed", x, y, button: "left", clickCount: 1 });
      await call("Input.dispatchMouseEvent", { type: "mouseReleased", x, y, button: "left", clickCount: 1 });
    }
  }
  const shot = await call("Page.captureScreenshot", { format: "png" });
  writeFileSync(out, Buffer.from(shot.result.data, "base64"));
  console.log(`saved ${out}`);
} finally {
  chrome.kill();
}
