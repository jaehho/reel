// `scripts/dev snap`: open the dev app's Broadway page in headless Chrome, click
// or wait as asked, and save the window as a PNG.
//
//   node dev-snap.mjs URL PROFILE_DIR OUT.png [X,Y|WAIT_MS ...]
import { spawn } from "node:child_process";
import { mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";

const [url, profile, out, ...steps] = process.argv.slice(2);
if (!out?.endsWith(".png")) {
  console.error("usage: scripts/dev snap FILE.png [X,Y|WAIT_MS ...]");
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
// A page that stopped answering would otherwise hang the snap for good.
const CALL_TIMEOUT_MS = 15000;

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
        resolve(m);
      });
      ws.send(JSON.stringify({ id: n, method, params }));
    });

  await call("Emulation.setDeviceMetricsOverride", { ...VIEWPORT, deviceScaleFactor: 1, mobile: false });
  await call("Page.navigate", { url });
  await sleep(SETTLE_MS);
  for (const step of [FOCUS_CLICK, String(FOCUS_RESCAN_MS), ...steps]) {
    if (!step.includes(",")) {
      await sleep(Number(step));
      continue;
    }
    const [x, y] = step.split(",").map(Number);
    await call("Input.dispatchMouseEvent", { type: "mouseMoved", x, y });
    await sleep(MOVE_TO_PRESS_MS);
    await call("Input.dispatchMouseEvent", { type: "mousePressed", x, y, button: "left", clickCount: 1 });
    await call("Input.dispatchMouseEvent", { type: "mouseReleased", x, y, button: "left", clickCount: 1 });
  }
  const shot = await call("Page.captureScreenshot", { format: "png" });
  writeFileSync(out, Buffer.from(shot.result.data, "base64"));
  console.log(`saved ${out}`);
} finally {
  chrome.kill();
}
