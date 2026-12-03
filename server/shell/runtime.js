// The shell runtime, v1 (docs/plan/apps-ui.md §10.3, §12.2). The server puts it on every page of
// every app, before the app's own scripts: it draws <ferrum-bar> (launcher, title, account) in a
// shadow root, and installs globalThis.ferrum.shell, the one API an app talks to whatever hosts it.
// No framework; nothing here may assume which app runs below it.

const VERSION = "1.0.0";
const START_TIMEOUT = 10000;

function readBootstrap() {
  try {
    return JSON.parse(document.getElementById("ferrum-bootstrap")?.textContent ?? "null");
  } catch {
    return null;
  }
}

const boot = readBootstrap();

// The page's words in the person's language: the workspace's own (Admin, Interface words) over the
// server's catalog of the shell's words (server/shell/locales), English where neither has one.
const WORDS = { ...(boot?.locale?.shell ?? {}), ...(boot?.locale?.words ?? {}) };
function tr(english, vars) {
  const text = WORDS[english] ?? english;
  return vars ? text.replace(/\{(\w+)\}/g, (whole, key) => (key in vars ? String(vars[key]) : whole)) : text;
}
const params = new URLSearchParams(location.search);

// ── Pure helpers: server/shell/runtime.test.mjs runs this block on its own, so it uses nothing else here. ──

/** The origin guard's step for a host bound to one workspace (§7.2): `before` is the workspace this origin's
 *  storage was kept for. The same workspace keeps it (a released host in its leaving period still answers as
 *  its own); the first visit remembers it; another workspace (the host's next owner) wipes it. */
function originStep(id, before) {
  return before === id ? "keep" : before === null ? "remember" : "wipe";
}

/** The uploads of `who` this device still holds unsent: waiting, going, or failed (the file kept for Retry). */
function stillToSend(list, who) {
  return list.filter((u) => u.owner === who && u.state !== "done" && u.state !== "cancelled").length;
}

/** This page at the workspace's new address: that origin, then this page's path, query and fragment. */
function movedUrl(to, loc) {
  return `${new URL(to).origin}${loc.pathname}${loc.search}${loc.hash}`;
}

/** A page's title with `mark` before it, once. */
function titleMarked(title, mark) {
  return title.startsWith(mark) ? title : `${mark}${title}`;
}

/** The launcher entries an address lists (docs/operations.md, "Addresses of a workspace"): with `apps` (the bootstrap's
 *  `host.apps`), those of the apps it names, in the launcher's order, then `main` (an entry that opens the workspace's main
 *  address, for every other app) when there is one; every entry where it names none. What it shows, not what opens here:
 *  another app's page still opens on this address by link or typed path. */
function addressEntries(entries, apps, main) {
  if (!Array.isArray(apps)) return entries;
  const shown = entries.filter((e) => apps.includes(e?.app));
  return main ? [...shown, main] : shown;
}

// Where the browser goes after signing out: the address the server gave (POST /api/auth/logout answers
// 200 {next} for a SAML sign-in whose provider signs out too), only when it is one of this server's
// single-logout addresses on this origin; else the sign-in page (204, or anything else).
function afterSignOut(status, body, fallback) {
  const next = status === 200 && typeof body?.next === "string" ? body.next : "";
  return /^\/api\/auth\/saml\/[0-9a-f-]{36}\/logout\?ticket=[A-Za-z0-9_-]+$/.test(next) ? next : fallback;
}

// Asking again on every page (docs/operations.md, "Asking again before sensitive work"): the server refuses work on a
// marked entity with 403 {"error": "step_up"} until the person proves who they are again (crates/kernel/src/controls.rs
// `needed`). The runtime answers that for every page, an app's older bundle included: one dialog, then each refused
// request is sent once more.

/** Whether `url` is a request to this page's own origin (`here`: the page's address). */
function ownOrigin(url, here) {
  try {
    return new URL(url, here).origin === new URL(here).origin;
  } catch {
    return false;
  }
}

/** Whether an answer is the server's step-up refusal: `status`, its content type, and its body read as JSON (null if
 *  it is not JSON). */
function isStepUp(status, type, body) {
  return status === 403 && /json/i.test(type ?? "") && body !== null && typeof body === "object" && body.error === "step_up";
}

/** How to send `fetch(input, init)` again, taken before it is first sent: a function giving the arguments once more,
 *  or null when it cannot be sent again (a body that is a stream is read as it goes; a request whose body was read).
 *  A `Request` is cloned now (its body is read by the first send); `init` is kept as it is (strings, forms, blobs and
 *  buffers can be sent twice). */
function replayPlan(input, init) {
  if (init?.body != null && typeof ReadableStream !== "undefined" && init.body instanceof ReadableStream) return null;
  if (typeof Request !== "undefined" && input instanceof Request) {
    if (input.bodyUsed) return null;
    let kept;
    try {
      kept = input.clone();
    } catch {
      return null;
    }
    return () => [kept, init];
  }
  return () => [input, init];
}

/** One question for many refusals: `ask(refusal)` (true: the person proved who they are) is asked once however many
 *  requests were refused while it was open, with the first refusal's answer (it lists the person's `ways`), and a
 *  refusal of a request sent before the last proof is sent again without asking (`mark()` before sending,
 *  `settle(mark, refusal)` on a refusal: true to send it again). */
function stepUpGate(ask) {
  let asking = null;
  let proofs = 0;
  return {
    mark: () => proofs,
    settle(seen, refusal) {
      if (proofs !== seen) return Promise.resolve(true);
      asking ??= Promise.resolve()
        .then(() => ask(refusal))
        .then(
          (ok) => {
            if (ok) proofs += 1;
            return !!ok;
          },
          () => false,
        )
        .finally(() => {
          asking = null;
        });
      return asking;
    },
  };
}

/** One try at `POST /api/auth/step-up` (server/src/controllers/auth.rs `step_up`) through `send` (the page's own
 *  fetch, never the wrapped one: its 401 is a wrong password, not an ended session). The answer: `{ok}`, or what to
 *  say (`wrong`, `code`: the code from an authenticator app is asked for, `busy`, `failed`) and `needsCode`. */
function proveItsYou(send, password, code) {
  return sendProof(send, "/api/auth/step-up", code ? { password, code } : { password });
}

/** One proof posted to `path` (the password, a passkey's answer, the proof of signing in again) through `send`, as
 *  [`proveItsYou`] reads its answer. */
async function sendProof(send, path, body) {
  let r;
  try {
    r = await send(path, {
      method: "POST",
      credentials: "same-origin",
      headers: { "content-type": "application/json", accept: "application/json" },
      body: JSON.stringify(body),
    });
  } catch {
    return { ok: false, say: "failed" };
  }
  if (r.ok) return { ok: true };
  const answer = await r.json().catch(() => null);
  if (Array.isArray(answer?.fields) && answer.fields.some((f) => f?.field === "code")) {
    return { ok: false, needsCode: true, say: body?.code ? "wrong" : "code" };
  }
  if (r.status === 401) return { ok: false, say: "wrong" };
  if (r.status === 429) return { ok: false, say: "busy" };
  return { ok: false, say: "failed" };
}

/** What the dialog offers, in the server's order of preference (`ways` from the step-up refusal, or
 *  `GET /api/auth/step-up/ways`): a passkey only where this browser can use one (`webauthn`), and so a passkey of the
 *  person's Ferrum account that only the accounts host may ask for (`accounts_passkey`, in a small window), the password
 *  (`code`: the code from an authenticator app is asked too), signing in again with the provider by its name. Anything
 *  else, and a way said twice, is left out. No list at all (an answer without `ways`): the password, as before. */
function stepUpChoices(ways, webauthn) {
  if (!Array.isArray(ways)) return [{ way: "password", code: false }];
  const out = [];
  for (const w of ways) {
    if (out.some((o) => o.way === w?.way)) continue;
    if ((w?.way === "passkey" || w?.way === "accounts_passkey") && webauthn) out.push({ way: w.way });
    else if (w?.way === "password") out.push({ way: "password", code: w.code === true });
    else if (w?.way === "provider" && typeof w.name === "string" && w.name.trim()) out.push({ way: "provider", name: w.name.trim() });
  }
  return out;
}

/** A way that opens a small window (`provider`, `accounts_passkey`): where it starts (`{dialog}` → `{url}`), where the
 *  proof the window hands back is posted (`{state, code, dialog}`), and what the dialog says while it waits, when the
 *  window was closed early, and when the proof was not taken (keys of the dialog's words). */
function windowWay(way) {
  return way === "accounts_passkey"
    ? { start: "/api/auth/step-up/accounts", finish: "/api/auth/step-up/accounts/finish", waiting: "confirming", closed: "closedEarly", unfinished: "notConfirmed" }
    : { start: "/api/auth/step-up/provider", finish: "/api/auth/step-up/provider/finish", waiting: "waiting", closed: "closed", unfinished: "unfinished" };
}

/** The proof the small window's last page (`/api/auth/step-up/provider/done`) hands over on the "ferrum-step-up"
 *  channel, from a `message` event: `{state, code}` only when it comes from this page's own `origin` and names the
 *  request the dialog made (`dialog`: a value of the dialog's own, which only the server and that page are told; never
 *  the provider), else null. Any other window, of any origin, is not heard. */
function providerProof(message, origin, dialog) {
  const data = message?.data;
  if (typeof dialog !== "string" || dialog.length < 16 || typeof origin !== "string" || message?.origin !== origin) return null;
  if (data === null || typeof data !== "object" || data.dialog !== dialog) return null;
  const token = (v) => typeof v === "string" && /^[A-Za-z0-9._-]{16,200}$/.test(v);
  return token(data.state) && token(data.code) ? { state: data.state, code: data.code } : null;
}

/** Which line goes under the search results: `""` for none, else `type`, `searching`, `partial` (the server left
 * records out because it ran out of time: "nothing found" would be untrue) or `nothing`. */
function finderHint(q, busy, partial, found) {
  if (q.length < 2) return found ? "" : "type";
  if (busy) return found ? "" : "searching";
  if (partial) return "partial";
  return found ? "" : "nothing";
}

/** What a framed public page posts to the site framing it (docs/builder/decisions.md BD-80): its height (or, once,
 * `done`) to each origin the server allowed, by name, so the browser delivers it only to the one that is the parent.
 * Never to `"*"`, and nothing else leaves the frame. `[message, origin]` pairs. */
function embedPosts(origins, height, done = false) {
  const named = (Array.isArray(origins) ? origins : []).filter((o) => typeof o === "string" && /^https?:\/\/[^/\s*]+$/.test(o));
  if (!done && !Number.isFinite(height)) return [];
  const message = done ? { ferrum: "done" } : { ferrum: "height", height: Math.ceil(height) };
  return named.map((o) => [message, o]);
}

/** Whether an answer is the server's refusal of a write from an older release of the page's interface (S13 P1). */
function isUiOutdated(status, type, body) {
  return status === 409 && /json/i.test(type ?? "") && (body?.code === "ui_outdated" || body?.error === "ui_outdated");
}

/** True the first time only: the reload notice for refused writes is shown once per page. */
function outdatedOnce(state) {
  if (state.shown) return false;
  state.shown = true;
  return true;
}

/** The native shell's bridge (S13), in the top frame of the page alone: a framed page never reaches it. */
function nativeBridge(win) {
  try {
    if (!win || win.top !== win) return null;
  } catch {
    return null;
  }
  const n = win.ferrumNative;
  return n?.bridge === 1 && typeof n.call === "function" ? n : null;
}

/** The device features a page may use: through the native bridge, else the browser's own (`BarcodeDetector`,
 *  `navigator.share`). */
function deviceCapabilities(native, win) {
  const out = [];
  if (native?.features?.includes("scan") || (win != null && "BarcodeDetector" in win)) out.push("device.scan");
  if (native?.features?.includes("share") || typeof win?.navigator?.share === "function") out.push("device.share");
  return out;
}

/** How this device is pushed to: `native` through the shell's bridge (with the server's key), `browser` through the
 *  browser's push service, or `null`. */
function pushWay(native, browserCanPush, key) {
  if (native?.features?.includes("push") && key) return "native";
  return browserCanPush ? "browser" : null;
}

/** Whether a passkey works on this page: never inside the native shell, whose web view offers none. */
function webauthnUsable(native, win) {
  return !native && !!(win?.PublicKeyCredential && win?.isSecureContext);
}

/** How many changes of person `me` (address `email`) in workspace `ws` this device holds unsent: steps of the outbox,
 *  items of their pending lists in localStorage, their own databases (a document's unsaved text), and their tickets in
 *  the till's queue. Other people's and other workspaces' are not counted. */
function unsentCount({ outboxSteps = 0, local = [], databases = [], pos = [] }, ws, me, email) {
  const mine = `ferrum.offline.${ws}.`;
  const person = `.person-${me}`;
  let n = outboxSteps;
  for (const [key, value] of local) {
    if (!key.startsWith(mine) || !key.includes(`${person}.`)) continue;
    try {
      const v = JSON.parse(value);
      if (Array.isArray(v)) n += v.length;
    } catch {}
  }
  n += databases.filter((d) => d.startsWith(mine) && d.includes(`${person}.`) && d !== `${mine}outbox${person}.steps`).length;
  n += pos.filter((e) => e?.by === email).length;
  return n;
}

/** What signing out forgets of workspace `ws` on this device: cached reads and kept pages; never what a person has
 *  not sent (`.person-` keys and databases). */
function forgetPlan(ws, localKeys, databases, caches) {
  const mine = `ferrum.offline.${ws}.`;
  const theirs = (k) => k.includes(".person-");
  return {
    local: localKeys.filter((k) => k.startsWith(mine) && !theirs(k)),
    databases: databases.filter((d) => d.startsWith(mine) && !theirs(d)),
    caches: caches.filter((c) => /^ferrum:[a-z0-9-]+:page$/.test(c) || (c.startsWith(mine) && !theirs(c))),
  };
}

/** What a tab does with a message on the `ferrum-session` channel: signed out in another tab, it forgets this
 *  device's cached reads too, then goes to sign in. A public page has nobody to sign out. */
function sessionMessageSteps(data, hostKind) {
  return data?.type === "signed-out" && hostKind !== "public" ? ["forget", "login"] : [];
}

// ── end of the pure helpers ──

/** The native shell's bridge on this page (S13), or `null`. */
const native = nativeBridge(window);

// This origin's workspace (§7.2): a host of one workspace's that ever answers for another than
// before (a released host's next owner, a year on) gets nothing the earlier one left in this
// browser: everything stored for the origin goes, and the page starts again on a clean slate.
// A shared host (shape A′, `host.bound` false) serves several workspaces in turn and is left be.
const ORIGIN_WORKSPACE = "ferrum.origin-workspace";
const originWiped = (() => {
  const id = boot?.workspace?.id;
  if (!id || !boot?.host?.bound) return null;
  let before = null;
  try {
    before = localStorage.getItem(ORIGIN_WORKSPACE);
  } catch {
    return null;
  }
  const step = originStep(id, before);
  if (step === "keep") return null;
  if (step === "remember") {
    try {
      localStorage.setItem(ORIGIN_WORKSPACE, id);
    } catch {}
    return null;
  }
  try {
    localStorage.clear();
    sessionStorage.clear();
    localStorage.setItem(ORIGIN_WORKSPACE, id);
  } catch {}
  const gone = [
    indexedDB.databases?.().then((dbs) => Promise.all(dbs.map((d) => d.name && new Promise((done) => {
      const r = indexedDB.deleteDatabase(d.name);
      r.onsuccess = r.onerror = r.onblocked = () => done();
    })))),
    globalThis.caches?.keys().then((keys) => Promise.all(keys.map((k) => caches.delete(k)))),
    navigator.serviceWorker?.getRegistrations().then((regs) => Promise.all(regs.map((r) => r.unregister()))),
  ];
  return Promise.allSettled(gone).then(() => location.reload());
})();
const inFrame = window.top !== window;
const intentId = params.get("_intent");
// A side panel's page (§11.4): its id, and the context it was opened with.
const panelId = inFrame ? params.get("_panel") : null;
const companionKind = window.name.startsWith("ferrum-companion-") ? window.name.slice("ferrum-companion-".length) : null;
const hostKind = inFrame ? "frame" : companionKind ? "companion" : (boot?.host?.kind ?? "page");
const appTitle = boot?.app?.title ?? "Ferrum";
const events = new EventTarget();

const memory = {
  get(store, k) {
    try {
      return JSON.parse(store.getItem(k) ?? "null");
    } catch {
      return null;
    }
  },
  set(store, k, v) {
    try {
      store.setItem(k, JSON.stringify(v));
    } catch {}
  },
};

/** A random id: `crypto.randomUUID` exists on secure pages only (https, localhost), and a
 *  plain-http address (a test server, an intranet) has the bar too. */
const newId = () =>
  typeof crypto.randomUUID === "function" ? crypto.randomUUID() : Array.from(crypto.getRandomValues(new Uint8Array(16)), (b) => b.toString(16).padStart(2, "0")).join("");

// ───────────────────────── appearance ─────────────────────────

// The person's appearance on this device, under the web app's key (web/src/lib/theme.ts): light,
// dark or the system's, contrast and density, on <html> before the app draws, so the theme's
// tokens, the kit's `dark:` styles and the bar agree on every app's page.
// ponytail: no accent colour here; nothing sets one yet (lib/theme.ts's accentTokens when something does).
const prefersDark = matchMedia("(prefers-color-scheme: dark)");
const prefersMore = matchMedia("(prefers-contrast: more)");
function applyAppearance() {
  const a = memory.get(localStorage, "ferrum.appearance") ?? {};
  const root = document.documentElement.dataset;
  root.theme = a.theme === "light" || a.theme === "dark" ? a.theme : prefersDark.matches ? "dark" : "light";
  root.contrast = a.contrast === "more" || (a.contrast !== "normal" && prefersMore.matches) ? "more" : "normal";
  root.density = a.density === "compact" ? "compact" : "comfortable";
}
applyAppearance();
// The language and direction the person or the workspace chose, on <html> too: an app's own page template
// brings its own `<html lang>` and no `dir`, so without this its page never mirrors in right-to-left.
if (boot?.locale?.chosen) {
  document.documentElement.lang = boot.locale.language;
  document.documentElement.dir = boot.locale.dir === "rtl" ? "rtl" : "ltr";
}
prefersDark.addEventListener("change", applyAppearance);
prefersMore.addEventListener("change", applyAppearance);
window.addEventListener("storage", (e) => e.key === "ferrum.appearance" && applyAppearance());

// ───────────────────────── sessions ─────────────────────────

const sessionChannel = "BroadcastChannel" in window ? new BroadcastChannel("ferrum-session") : null;

function toLogin() {
  location.assign(`/login?next=${encodeURIComponent(location.pathname + location.search)}`);
}

sessionChannel?.addEventListener("message", async (e) => {
  const steps = sessionMessageSteps(e.data, hostKind);
  if (!steps.length) return;
  events.dispatchEvent(new CustomEvent("signed-out"));
  // The tab that signed out forgot already; doing it again changes nothing.
  if (steps.includes("forget")) await forgetDevice().catch(() => {});
  toLogin();
});

/** The names this browser holds: localStorage entries `[key, value]`, IndexedDB databases and Cache Storage caches. */
async function heldHere() {
  const local = [];
  try {
    for (let i = 0; i < localStorage.length; i++) {
      const k = localStorage.key(i);
      if (k != null) local.push([k, localStorage.getItem(k) ?? ""]);
    }
  } catch {}
  const databases = (await indexedDB?.databases?.().catch(() => []))?.map((d) => d.name).filter(Boolean) ?? [];
  const caches_ = (await globalThis.caches?.keys().catch(() => [])) ?? [];
  return { local, databases, caches: caches_ };
}

/** Steps of this person's outbox not yet sent (`ferrum.offline.{ws}.outbox.person-{me}.steps`). */
async function outboxSteps(name) {
  return new Promise((resolve) => {
    try {
      const open = indexedDB.open(name);
      open.onerror = () => resolve(0);
      open.onsuccess = () => {
        const db = open.result;
        try {
          const store = db.objectStoreNames.length ? db.transaction(db.objectStoreNames[0], "readonly").objectStore(db.objectStoreNames[0]) : null;
          if (!store) return (db.close(), resolve(0));
          const count = store.count();
          count.onsuccess = () => (db.close(), resolve(count.result));
          count.onerror = () => (db.close(), resolve(0));
        } catch {
          db.close();
          resolve(0);
        }
      };
    } catch {
      resolve(0);
    }
  });
}

/** How many changes of this person this device holds unsent, and the names they are kept under. */
async function unsentHere() {
  const ws = boot?.workspace?.id ?? "";
  const me = boot?.person?.id ?? "";
  const held = await heldHere();
  const outbox = `ferrum.offline.${ws}.outbox.person-${me}.steps`;
  let pos = [];
  try {
    pos = JSON.parse(localStorage.getItem("ferrum.pos.outbox") ?? "[]");
  } catch {}
  const steps = held.databases.includes(outbox) ? await outboxSteps(outbox) : 0;
  const n = unsentCount({ outboxSteps: steps, local: held.local, databases: held.databases, pos: Array.isArray(pos) ? pos : [] }, ws, me, boot?.person?.email ?? "");
  return { n, held, ws, me };
}

/** Forgets this workspace's cached reads and kept pages on this device, under the outbox's lock (at most 5 s). */
async function forgetDevice() {
  const { ws, held } = await unsentHere().catch(() => ({ ws: boot?.workspace?.id ?? "", held: { local: [], databases: [], caches: [] } }));
  const plan = forgetPlan(ws, held.local.map(([k]) => k), held.databases, held.caches);
  const forget = async () => {
    try {
      for (const k of plan.local) localStorage.removeItem(k);
    } catch {}
    await Promise.allSettled([...plan.databases.map((d) => indexedDB.deleteDatabase(d)), ...plan.caches.map((c) => globalThis.caches?.delete(c))]);
  };
  if (navigator.locks?.request) {
    const signal = AbortSignal.timeout ? AbortSignal.timeout(5000) : undefined;
    await navigator.locks.request(`ferrum-outbox-${ws}`, { signal }, forget).catch(forget);
  } else {
    await forget();
  }
}

/** Deletes this person's unsent work on this device: their pending keys, their databases, their till tickets. */
async function discardUnsent({ held, ws, me }) {
  const person = `.person-${me}.`;
  const mine = `ferrum.offline.${ws}.`;
  try {
    for (const [k] of held.local) if (k.startsWith(mine) && k.includes(person)) localStorage.removeItem(k);
    const pos = JSON.parse(localStorage.getItem("ferrum.pos.outbox") ?? "[]");
    if (Array.isArray(pos)) localStorage.setItem("ferrum.pos.outbox", JSON.stringify(pos.filter((e) => e?.by !== boot?.person?.email)));
  } catch {}
  await Promise.allSettled(held.databases.filter((d) => d.startsWith(mine) && d.includes(person)).map((d) => indexedDB.deleteDatabase(d)));
}

/** Asks what to do with `n` unsent changes: `send`, `keep`, `discard` or `cancel`. */
function askUnsent(n) {
  return new Promise((resolve) => {
    const d = document.createElement("dialog");
    d.setAttribute("aria-label", tr("Sign out"));
    const say = document.createElement("p");
    say.textContent = n === 1 ? tr("1 change made on this device is not sent yet.") : tr("{n} changes made on this device are not sent yet.", { n });
    d.append(say);
    for (const [choice, label] of [
      ["send", tr("Send now")],
      ["keep", tr("Keep them for me")],
      ["discard", tr("Discard them")],
      ["cancel", tr("Cancel")],
    ]) {
      const b = document.createElement("button");
      b.type = "button";
      b.textContent = label;
      b.addEventListener("click", () => {
        d.close();
        d.remove();
        resolve(choice);
      });
      d.append(b);
    }
    d.addEventListener("cancel", () => resolve("cancel"));
    document.body.append(d);
    d.showModal();
  });
}

async function signOut() {
  const pending = [...uploads.values()].filter((u) => mine(u) && !FINISHED.has(u.state));
  if (pending.length && !confirm(pending.length === 1 ? tr("An upload has not finished. Sign out and stop it?") : tr("{n} uploads have not finished. Sign out and stop them?", { n: pending.length }))) return;
  // Work not sent yet (S13 R1): the person decides before anything is forgotten.
  let unsent = await unsentHere().catch(() => ({ n: 0 }));
  let choice = "go";
  while (unsent.n > 0) {
    choice = await askUnsent(unsent.n);
    if (choice === "cancel") return;
    if (choice === "keep") break;
    if (choice === "discard") {
      if (!confirm(tr("This cannot be undone."))) return;
      await discardUnsent(unsent);
      break;
    }
    // Send now: apps holding a queue send it; then count again.
    events.dispatchEvent(new CustomEvent("flush"));
    await new Promise((r) => setTimeout(r, 10000));
    unsent = await unsentHere().catch(() => ({ n: 0 }));
  }
  await forgetDevice().catch(() => {});
  await forgetUploads();
  await pushOff().catch(() => {});
  if (native) await native.call("session.signedOut", { keep: choice === "keep" }).catch(() => {});
  const r = await fetch("/api/auth/logout", { method: "POST", credentials: "same-origin" }).catch(() => null);
  const body = r?.status === 200 ? await r.json().catch(() => null) : null;
  try {
    sessionStorage.removeItem("ferrum.session");
    sessionStorage.removeItem("ferrum.shell");
  } catch {}
  sessionChannel?.postMessage({ type: "signed-out" });
  location.assign(afterSignOut(r?.status, body, "/login"));
}

// ───────────────────────── the launcher's data ─────────────────────────

let shellData = memory.get(sessionStorage, "ferrum.shell")?.data ?? null;
let shellLoading = null;

function loadShell() {
  shellLoading ??= (async () => {
    const cached = memory.get(sessionStorage, "ferrum.shell");
    const r = await fetch("/api/shell", { credentials: "same-origin", headers: cached?.etag ? { "if-none-match": cached.etag } : {} }).catch(() => null);
    if (r?.status === 304 && cached) shellData = cached.data;
    else if (r?.ok) {
      shellData = await r.json();
      memory.set(sessionStorage, "ferrum.shell", { etag: r.headers.get("etag"), data: shellData });
    } else if (r?.status === 401) {
      toLogin();
    }
    shellLoading = null;
    events.dispatchEvent(new CustomEvent("shell"));
    return shellData;
  })();
  return shellLoading;
}

// ───────────────────────── the bar ─────────────────────────

const CSS = `
/* Values are the suite's (theme.css, from Ferrum-Frontend src/index.css): 32px controls on one baseline,
   6px control radius, 8px menus, 12px dialogs, hairlines, one floating shadow, 2px accent focus. */
:host { all: initial; color-scheme: inherit; display: block; position: sticky; top: 0; z-index: 2147483000; height: var(--ferrum-bar-height, 48px);
  font: 14px/20px var(--ferrum-font, system-ui, sans-serif); color: var(--ferrum-text, #202329); -webkit-font-smoothing: antialiased;
  --h: var(--ferrum-control-h-sm, 32px); --ease: ease-out; }
:host([hidden]), [hidden] { display: none !important; }
* { box-sizing: border-box; }
svg { flex: none; display: block; }
.bar { display: flex; align-items: center; gap: 4px; height: 100%; padding-inline: 8px 12px; background: var(--ferrum-surface, #fff);
  border-bottom: 1px solid var(--ferrum-border, #dee3ea); }
button, a.btn { display: inline-flex; align-items: center; justify-content: center; gap: 8px; min-width: var(--h); height: var(--h); padding: 0 8px;
  border: 0; border-radius: var(--ferrum-radius-sm, 6px); background: transparent; color: var(--ferrum-muted, #596273); font: inherit; text-decoration: none; cursor: pointer;
  transition: background-color var(--ferrum-duration-state, 100ms), color var(--ferrum-duration-state, 100ms); }
button:hover, a.btn:hover { background: var(--ferrum-surface-2, #eff1f5); color: var(--ferrum-text, #202329); }
button:active, a.btn:active { background: var(--ferrum-surface-3, #e3e7ed); }
button:focus-visible, a:focus-visible, input:focus-visible, select:focus-visible, [tabindex]:focus-visible { outline: var(--ferrum-focus-outline, 2px solid #3157d5); outline-offset: 2px; }
button[aria-pressed="true"], button[aria-expanded="true"] { background: var(--ferrum-primary-soft, #e9eeff); color: var(--ferrum-primary, #3157d5); }
button[disabled] { opacity: .5; cursor: not-allowed; }
.home { color: var(--ferrum-muted, #596273); text-decoration: none; padding: 0 8px; height: var(--h); display: inline-flex; align-items: center; border-radius: var(--ferrum-radius-sm, 6px);
  white-space: nowrap; overflow: hidden; text-overflow: ellipsis; max-width: 14em; transition: background-color var(--ferrum-duration-state, 100ms), color var(--ferrum-duration-state, 100ms); }
.home:hover { color: var(--ferrum-text, #202329); background: var(--ferrum-surface-2, #eff1f5); }
.home .addr { color: var(--ferrum-text, #202329); white-space: pre; }
.sep { color: var(--ferrum-border-strong, #c8cfd9); line-height: 1; padding: 0 2px; font-size: 14px; user-select: none; }
.app { display: inline-flex; align-items: center; gap: 8px; min-width: 0; height: var(--h); text-decoration: none; color: var(--ferrum-text, #202329); border-radius: var(--ferrum-radius-sm, 6px); padding: 0 8px 0 4px;
  transition: background-color var(--ferrum-duration-state, 100ms); }
.app:hover { background: var(--ferrum-surface-2, #eff1f5); }
.app:active { background: var(--ferrum-surface-3, #e3e7ed); }
.title { font-weight: 600; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; min-width: 0; }
.crumbs { color: var(--ferrum-muted, #596273); white-space: nowrap; overflow: hidden; text-overflow: ellipsis; min-width: 0; padding-inline-start: 4px; }
.spacer { flex: 1; min-width: 0; }
.me { width: var(--h); min-width: var(--h); height: var(--h); padding: 0; border-radius: 50%; background: var(--ferrum-primary-soft, #e9eeff);
  color: var(--ferrum-primary, #3157d5); font-weight: 600; font-size: 12px; line-height: 16px; margin-inline-start: 4px; }
/* Hover and open are a ring in the accent, not a darker fill: the initials stay at 4.5:1 on the soft tile. */
.me:hover { background: var(--ferrum-primary-soft, #e9eeff); color: var(--ferrum-primary, #3157d5); box-shadow: inset 0 0 0 1px color-mix(in srgb, var(--ferrum-primary, #3157d5) 45%, transparent); }
.me:active, .me[aria-expanded="true"] { background: var(--ferrum-primary-soft, #e9eeff); box-shadow: inset 0 0 0 2px var(--ferrum-primary, #3157d5); }
.tools, .indicators { display: inline-flex; align-items: center; gap: 4px; }
.indicator { height: 24px; min-width: 0; padding: 0 10px; border-radius: 999px; background: var(--ferrum-warning-soft, #fff4d6); color: var(--ferrum-warning, #8f5700); font-size: 12px; line-height: 16px; font-weight: 500; }
.indicator:hover { background: var(--ferrum-warning-soft, #fff4d6); color: var(--ferrum-warning, #8f5700); filter: brightness(.97); }
.panel { position: absolute; top: calc(var(--ferrum-bar-height, 48px) + 4px);
  border: 1px solid var(--ferrum-border, #dee3ea); border-radius: var(--ferrum-radius-lg, 12px); box-shadow: var(--ferrum-shadow);
  padding: 8px; max-height: calc(100vh - 72px); max-height: calc(100dvh - 72px); overflow: auto; overscroll-behavior: contain; animation: pop var(--ferrum-duration-overlay, 140ms) var(--ease); }
/* Whatever scrolls says so: a soft shade at the edge that has more behind it (the surface slides over it at the ends). */
.panel, .results, .ilist, .kinds { --sf: var(--ferrum-surface, #fff); --cue: color-mix(in srgb, var(--ferrum-text, #202329) 14%, transparent);
  background: linear-gradient(var(--sf) 30%, transparent) top / 100% 24px no-repeat local, linear-gradient(transparent, var(--sf) 70%) bottom / 100% 24px no-repeat local,
    radial-gradient(farthest-side at 50% 0, var(--cue), transparent) top / 100% 8px no-repeat scroll, radial-gradient(farthest-side at 50% 100%, var(--cue), transparent) bottom / 100% 8px no-repeat scroll, var(--sf); }
@keyframes pop { from { opacity: 0; transform: translateY(-3px) scale(.98); } to { opacity: 1; transform: none; } }
@media print { :host { display: none !important; } }
@media (prefers-reduced-motion: reduce) { .panel, .notice { animation: none; } button, a.btn, .home, .app { transition: none; } }
.launcher { inset-inline-start: 8px; width: min(440px, calc(100vw - 16px)); padding: 12px; }
.menu { inset-inline-end: 8px; min-width: 248px; padding: 4px; border-radius: var(--ferrum-radius, 8px); }
.find { position: relative; margin-bottom: 8px; }
.find svg { position: absolute; inset-inline-start: 10px; top: 50%; transform: translateY(-50%); color: var(--ferrum-muted, #596273); pointer-events: none; }
.find input { width: 100%; height: var(--ferrum-control-h, 36px); padding-block: 0; padding-inline: 32px 10px; border: 1px solid var(--ferrum-border-control, #7c899c); border-radius: var(--ferrum-radius-sm, 6px);
  background: var(--ferrum-surface, #fff); color: var(--ferrum-text, #202329); font: inherit; }
.find input::placeholder { color: var(--ferrum-muted, #596273); opacity: 1; }
.apps { display: grid; grid-template-columns: repeat(4, minmax(0, 1fr)); gap: 2px; }
.tile-link { display: grid; justify-items: center; align-content: start; gap: 8px; padding: 12px 4px 8px; border-radius: var(--ferrum-radius, 8px); color: var(--ferrum-text, #202329); text-decoration: none;
  text-align: center; font-size: 13px; line-height: 18px; transition: background-color var(--ferrum-duration-state, 100ms); }
.tile-link span:last-child { max-width: 100%; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.tile-link:hover { background: var(--ferrum-surface-2, #eff1f5); }
.tile-link:active { background: var(--ferrum-surface-3, #e3e7ed); }
.tile-link:focus-visible { outline-offset: -2px; }
.tile-link[aria-current="page"] { background: var(--ferrum-primary-soft, #e9eeff); box-shadow: inset 0 -2px 0 var(--ferrum-primary, #3157d5); }
/* An app's tile: one rule everywhere (kit AppIcon.tsx APP_TILE): its colour mixed 14% into the surface (18% in dark),
   the glyph 70% of its colour toward the text colour, a 22% hairline. --c is the app's colour. */
.tile { --c: var(--ferrum-primary, #3157d5); display: grid; place-items: center; flex: none; width: 36px; height: 36px; border-radius: 26%; font-weight: 600; font-size: 16px; line-height: 1;
  color: color-mix(in srgb, var(--c) 70%, var(--ferrum-text, #202329));
  background: light-dark(color-mix(in srgb, var(--c) 14%, var(--ferrum-surface, #fff)), color-mix(in srgb, var(--c) 18%, var(--ferrum-surface, #191c22)));
  box-shadow: inset 0 0 0 1px color-mix(in srgb, var(--c) 22%, transparent); }
.tile svg { stroke-width: 1.9; }
.tile.small { width: 24px; height: 24px; font-size: 12px; }
.group { grid-column: 1 / -1; display: flex; align-items: center; gap: 8px; margin: 12px 4px 0; font-size: 12px; line-height: 16px; font-weight: 600; color: var(--ferrum-muted, #596273); }
.group:first-child { margin-top: 0; }
.group::after { content: ""; flex: 1; height: 1px; background: var(--ferrum-border, #dee3ea); }
.empty { grid-column: 1 / -1; color: var(--ferrum-muted, #596273); padding: 16px 8px; text-align: center; font-size: 13px; line-height: 18px; }
.foot { display: flex; gap: 4px; justify-content: space-between; margin: 8px -4px -4px; padding: 8px 8px 0; border-top: 1px solid var(--ferrum-border, #dee3ea); }
.foot a { display: inline-flex; align-items: center; gap: 8px; height: var(--h); padding: 0 8px; border-radius: var(--ferrum-radius-sm, 6px); color: var(--ferrum-muted, #596273);
  text-decoration: none; font-size: 13px; line-height: 18px; transition: background-color var(--ferrum-duration-state, 100ms), color var(--ferrum-duration-state, 100ms); }
.foot a:hover { background: var(--ferrum-surface-2, #eff1f5); color: var(--ferrum-text, #202329); }
.foot a:active { background: var(--ferrum-surface-3, #e3e7ed); }
.who { display: flex; gap: 12px; align-items: center; padding: 8px 8px 12px; border-bottom: 1px solid var(--ferrum-border, #dee3ea); margin-bottom: 4px; }
.who .me { display: grid; place-items: center; flex: none; cursor: default; margin: 0; width: 36px; height: 36px; min-width: 36px; font-size: 14px; line-height: 20px; }
.who .me:hover { background: var(--ferrum-primary-soft, #e9eeff); }
.who div { display: grid; min-width: 0; }
.who strong { font-weight: 600; font-size: 14px; line-height: 20px; }
.who strong, .who small { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.who small { color: var(--ferrum-muted, #596273); font-size: 12px; line-height: 16px; }
.menu a, .menu button { display: flex; width: 100%; justify-content: flex-start; gap: 8px; min-height: 32px; height: auto; padding: 4px 8px; color: var(--ferrum-text, #202329);
  text-decoration: none; border-radius: var(--ferrum-radius-sm, 6px); font-size: 13px; line-height: 18px; text-align: start; transition: background-color var(--ferrum-duration-state, 100ms); }
.menu a:hover, .menu button:hover, .menu a:focus-visible, .menu button:focus-visible { background: var(--ferrum-surface-2, #eff1f5); color: var(--ferrum-text, #202329); }
.menu a:active, .menu button:active { background: var(--ferrum-surface-3, #e3e7ed); }
.menu a:focus-visible, .menu button:focus-visible { outline-offset: -2px; }
.menu a svg, .menu button svg { color: var(--ferrum-muted, #596273); }
.menu hr { border: 0; border-top: 1px solid var(--ferrum-border, #dee3ea); margin: 4px -4px; }
.notice { position: absolute; top: calc(var(--ferrum-bar-height, 48px) + 8px); left: 50%; transform: translateX(-50%); display: flex; gap: 12px;
  align-items: center; max-width: calc(100vw - 16px); padding: 6px 6px 6px 12px; border-radius: var(--ferrum-radius, 8px); background: var(--ferrum-text, #202329);
  color: var(--ferrum-surface, #fff); box-shadow: var(--ferrum-shadow); font-size: 13px; line-height: 18px; animation: pop var(--ferrum-duration-overlay, 140ms) var(--ease); }
.notice button { color: inherit; box-shadow: inset 0 0 0 1px color-mix(in srgb, currentColor 35%, transparent); height: 24px; min-width: 0; font-size: 13px; padding: 0 8px; }
.notice button:hover { background: color-mix(in srgb, currentColor 14%, transparent); color: inherit; }
.notice button:focus-visible { outline-color: var(--ferrum-surface, #fff); }
/* Hidden until focused without being parked off one side, which a right-to-left page would scroll to. */
.skip { position: absolute; inset-inline-start: 8px; top: 8px; z-index: 1; padding: 6px 12px; background: var(--ferrum-surface, #fff); color: var(--ferrum-text, #202329); border-radius: var(--ferrum-radius-sm, 6px);
  box-shadow: var(--ferrum-shadow); text-decoration: none; }
.skip:not(:focus) { width: 1px; height: 1px; padding: 0; overflow: hidden; clip-path: inset(50%); white-space: nowrap; }
.banner { position: absolute; top: var(--ferrum-bar-height, 48px); left: 0; right: 0; padding: 4px 12px; text-align: center; font-size: 12px; line-height: 16px;
  background: var(--ferrum-warning-soft, #fff4d6); color: var(--ferrum-warning, #8f5700); border-bottom: 1px solid var(--ferrum-border, #dee3ea); }
.group-title { font-weight: 600; }
.create { inset-inline-end: 8px; min-width: 220px; }
/* One heading per app (its tile and name), its things to create as text rows beneath, aligned with the name. */
.mgroup { display: flex; align-items: center; gap: 8px; margin: 8px 0 0; padding: 4px 8px; font-size: 12px; line-height: 16px; font-weight: 600; color: var(--ferrum-muted, #596273); }
.create > div:first-child > .mgroup { margin-top: 0; }
/* The filter of a long Create menu stays at the top while the rows scroll under it. */
.cfind { position: sticky; top: -4px; z-index: 1; margin: -4px -4px 4px; padding: 4px; background: var(--ferrum-surface, #fff); }
.create .rhint { padding: 16px 8px; }
.mgroup .tile { width: 20px; height: 20px; font-size: 12px; }
.create a { min-height: 28px; padding-block: 3px; padding-inline-start: 36px; }
/* The search: a quiet fill with no boundary until it is used, the shortcut as a key cap at its end. */
.search { flex: 0 1 440px; justify-content: flex-start; gap: 8px; height: var(--h); padding-inline: 10px 6px; margin-inline: 8px; border: 1px solid transparent;
  border-radius: var(--ferrum-radius-sm, 6px); background: var(--ferrum-surface-2, #eff1f5); color: var(--ferrum-muted, #596273); font-size: 14px; min-width: 0;
  transition: background-color var(--ferrum-duration-state, 100ms), border-color var(--ferrum-duration-state, 100ms); }
.search:hover { background: var(--ferrum-surface-3, #e3e7ed); color: var(--ferrum-muted, #596273); }
.search:active { background: var(--ferrum-surface-3, #e3e7ed); }
.search[aria-expanded="true"] { background: var(--ferrum-surface, #fff); border-color: var(--ferrum-border-control, #7c899c); color: var(--ferrum-muted, #596273); }
.search .search-label { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.search kbd { margin-inline-start: auto; padding: 0 5px; border: 1px solid var(--ferrum-border-strong, #c8cfd9); border-bottom-width: 2px; border-radius: 4px; background: var(--ferrum-surface, #fff);
  font: 12px/16px var(--ferrum-mono, ui-monospace, monospace); color: var(--ferrum-muted, #596273); white-space: nowrap; direction: ltr; unicode-bidi: isolate; }
.searchbox { inset-inline: 0; margin-inline: auto; width: min(640px, calc(100vw - 16px)); padding: 8px; }
.results { max-height: min(60vh, 520px); overflow: auto; display: grid; gap: 0; }
.result { display: flex; align-items: center; gap: 12px; min-height: 36px; padding: 6px 8px; border-radius: var(--ferrum-radius-sm, 6px); color: var(--ferrum-text, #202329); text-decoration: none; cursor: pointer; }
.result[aria-selected="true"] { background: var(--ferrum-primary-soft, #e9eeff); border-inline-start: 2px solid var(--ferrum-primary, #3157d5); padding-inline-start: 6px; }
.result:active { background: var(--ferrum-surface-3, #e3e7ed); }
.result .glyph { display: grid; place-items: center; width: 24px; height: 24px; border-radius: 6px; background: var(--ferrum-surface-2, #eff1f5); color: var(--ferrum-muted, #596273); flex: none; }
.result[aria-selected="true"] .glyph { background: var(--ferrum-surface, #fff); }
.result .text { display: grid; min-width: 0; }
.result .text strong { font-weight: 500; font-size: 14px; line-height: 20px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.result .text small { color: var(--ferrum-muted, #596273); font-size: 12px; line-height: 16px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.result mark { background: color-mix(in srgb, var(--ferrum-primary, #3157d5) 22%, transparent); color: inherit; border-radius: 2px; font-weight: 600; }
.rgroup { display: flex; align-items: center; gap: 8px; margin: 12px 8px 4px; font-size: 12px; line-height: 16px; font-weight: 600; color: var(--ferrum-muted, #596273); }
.rgroup:first-child { margin-top: 4px; }
.rgroup svg { animation: spin .9s linear infinite; }
@keyframes spin { to { transform: rotate(360deg); } }
.rhint { padding: 24px 8px; color: var(--ferrum-muted, #596273); text-align: center; font-size: 13px; line-height: 18px; list-style: none; }
.searchbox .find { margin: 0 0 4px; }
.tray { inset-inline-end: 8px; width: min(380px, calc(100vw - 16px)); }
.tray h2 { margin: 4px 8px 8px; font-size: 14px; line-height: 20px; font-weight: 600; }
.tray ul { list-style: none; margin: 0; padding: 0; display: grid; gap: 0; }
.tray li { display: grid; gap: 4px; padding: 8px; border-radius: var(--ferrum-radius-sm, 6px); }
.tray li + li { border-top: 1px solid var(--ferrum-border, #dee3ea); }
.tray .row { display: flex; gap: 8px; align-items: center; }
.tray .row button { height: 24px; min-width: 0; font-size: 12px; padding: 0 8px; box-shadow: inset 0 0 0 1px var(--ferrum-border-control, #7c899c); }
.tray .name { flex: 1; min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; font-weight: 500; }
.tray small { color: var(--ferrum-muted, #596273); font-size: 12px; line-height: 16px; }
.tray .err { color: var(--ferrum-danger, #b42318); }
.tray .ok { color: var(--ferrum-success, #167047); }
.tray .mark { color: var(--ferrum-muted, #596273); }
.tray progress { width: 100%; height: 4px; appearance: none; border: 0; border-radius: 99px; overflow: hidden; background: var(--ferrum-surface-3, #e3e7ed); }
.tray progress::-webkit-progress-bar { background: var(--ferrum-surface-3, #e3e7ed); }
.tray progress::-webkit-progress-value { background: var(--ferrum-primary, #3157d5); border-radius: 99px; }
.tray progress::-moz-progress-bar { background: var(--ferrum-primary, #3157d5); }
.tray .actions { display: flex; justify-content: flex-end; margin-top: 8px; }
.bell { position: relative; }
/* A count, not an alarm: the inverse of the page, small, at the corner of its button. */
.bell .badge { position: absolute; top: -3px; inset-inline-end: -7px; min-width: 16px; height: 16px; padding: 0 4px; border-radius: 999px; display: grid; place-items: center;
  background: var(--ferrum-text, #202329); color: var(--ferrum-surface, #fff); font: 600 12px/16px var(--ferrum-font, system-ui, sans-serif); font-variant-numeric: tabular-nums; box-shadow: 0 0 0 2px var(--ferrum-surface, #fff); }
.bell[aria-expanded="true"] .badge { box-shadow: 0 0 0 2px var(--ferrum-primary-soft, #e9eeff); }
.inbox { inset-inline-end: 8px; width: min(400px, calc(100vw - 16px)); padding: 4px; }
.ihead { display: flex; align-items: center; gap: 4px; padding: 4px 4px 4px 12px; }
.ihead h2 { flex: 1; margin: 0; font-size: 14px; line-height: 20px; font-weight: 600; }
.ihead .ghost { width: var(--h); min-width: var(--h); height: var(--h); padding: 0; }
.ihead .ghost:first-child { margin-inline-start: -8px; }
.ihead .ghost[disabled] { opacity: .5; cursor: not-allowed; background: transparent; }
.istatus { margin: 0 12px 4px; color: var(--ferrum-danger, #b42318); font-size: 12px; line-height: 16px; }
.istatus:empty { display: none; }
.ilist { list-style: none; margin: 0; padding: 0; display: grid; gap: 0; max-height: min(70vh, 560px); overflow: auto; border-top: 1px solid var(--ferrum-border, #dee3ea); }
.ilist li + li { border-top: 1px solid var(--ferrum-border, #dee3ea); }
.note { display: flex; width: 100%; align-items: flex-start; justify-content: flex-start; gap: 12px; height: auto; padding: 8px 12px 8px 8px; border-radius: 0;
  color: var(--ferrum-muted, #596273); text-decoration: none; text-align: start; font-weight: 400; }
.note:hover { background: var(--ferrum-surface-2, #eff1f5); color: var(--ferrum-muted, #596273); }
.note:focus-visible { outline-offset: -2px; }
.note .dot { flex: none; width: 8px; height: 8px; margin: 6px 0 0 4px; border-radius: 50%; }
.note.unread { color: var(--ferrum-text, #202329); }
.note.unread:hover { color: var(--ferrum-text, #202329); }
.note.unread .dot { background: var(--ferrum-primary, #3157d5); }
.note .text { display: grid; gap: 2px; min-width: 0; }
.note strong { font-weight: 400; font-size: 13px; line-height: 18px; overflow-wrap: anywhere; }
.note.unread strong { font-weight: 600; }
.note .body { color: var(--ferrum-muted, #596273); font-size: 12px; line-height: 16px; display: -webkit-box; -webkit-line-clamp: 2; -webkit-box-orient: vertical; overflow: hidden; overflow-wrap: anywhere; }
.note .when { color: var(--ferrum-faint, #5f6a7b); font-size: 12px; line-height: 16px; }
/* Nothing to show: the suite's state panel (icon tile, title, one line). */
.caught { display: grid; justify-items: center; gap: 4px; padding: 32px 16px; text-align: center; color: var(--ferrum-muted, #596273); list-style: none; }
.caught svg { box-sizing: content-box; padding: 8px; border-radius: 10px; background: var(--ferrum-surface-2, #eff1f5); color: var(--ferrum-muted, #596273); margin-bottom: 4px; }
.caught strong { color: var(--ferrum-text, #202329); font-weight: 600; font-size: 14px; line-height: 20px; }
.caught small { font-size: 13px; line-height: 18px; max-width: 32ch; }
.link { height: auto; min-width: 0; padding: 0; color: var(--ferrum-primary, #3157d5); text-decoration: underline; background: none; }
.link:hover { background: transparent; color: var(--ferrum-primary-hover, #2447b3); }
.kinds { display: grid; gap: 2px; padding: 0 4px 4px; max-height: min(70vh, 560px); overflow: auto; }
.kinds .rgroup { margin: 12px 8px 4px; }
.kind { display: flex; align-items: center; justify-content: space-between; gap: 12px; padding: 6px 8px; border-radius: var(--ferrum-radius-sm, 6px); }
.kind .what { display: grid; gap: 0; min-width: 0; }
.kind label { font-size: 13px; line-height: 18px; }
.kind small { color: var(--ferrum-muted, #596273); font-size: 12px; line-height: 16px; }
.kind small:empty { display: none; }
.kind select { flex: none; height: var(--h); max-width: 52%; padding: 0 8px; border: 1px solid var(--ferrum-border-control, #7c899c); border-radius: var(--ferrum-radius-sm, 6px);
  background: var(--ferrum-surface, #fff); color: var(--ferrum-text, #202329); font: inherit; font-size: 13px; }
.inote { margin: 4px 8px 8px; padding: 8px 12px; border-radius: var(--ferrum-radius-sm, 6px); background: var(--ferrum-surface-2, #eff1f5); color: var(--ferrum-muted, #596273); font-size: 12px; line-height: 16px; }
.kind.device { margin: 0 0 8px; padding: 8px; border: 1px solid var(--ferrum-border, #dee3ea); }
.kind.device button { flex: none; }
.kind .dlabel { font-size: 13px; line-height: 18px; font-weight: 500; }
button.primary { background: var(--ferrum-primary, #3157d5); color: var(--ferrum-primary-text, #fff); padding: 0 12px; }
button.primary:hover { background: var(--ferrum-primary-hover, #2447b3); color: var(--ferrum-primary-text, #fff); }
button.ghost { background: transparent; box-shadow: inset 0 0 0 1px var(--ferrum-border-control, #7c899c); color: var(--ferrum-text, #202329); padding: 0 12px; }
.ihead button.ghost { box-shadow: none; color: var(--ferrum-muted, #596273); padding: 0; }
.ihead button.ghost:hover:not([disabled]) { background: var(--ferrum-surface-2, #eff1f5); color: var(--ferrum-text, #202329); }
.vh { position: absolute; width: 1px; height: 1px; overflow: hidden; clip-path: inset(50%); white-space: nowrap; }
.side { position: fixed; top: var(--ferrum-bar-height, 48px); inset-inline-end: 0; bottom: 0; width: var(--ferrum-panel-width, 380px); max-width: 100vw;
  display: flex; flex-direction: column; background: var(--ferrum-surface, #fff); border-inline-start: 1px solid var(--ferrum-border, #dee3ea); animation: fade var(--ferrum-duration-panel, 180ms) var(--ease); }
@keyframes fade { from { opacity: 0; } }
@media (prefers-reduced-motion: reduce) { .side { animation: none; } }
.side header { display: flex; align-items: center; gap: 4px; height: 44px; padding: 0 8px 0 16px; border-bottom: 1px solid var(--ferrum-border, #dee3ea); }
.side header strong { flex: 1; min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; font-weight: 600; }
.side iframe { flex: 1; width: 100%; border: 0; background: var(--ferrum-surface, #fff); }
.grip { position: absolute; inset-inline-start: -4px; top: 0; bottom: 0; width: 8px; cursor: ew-resize; touch-action: none; }
.grip:hover, .grip:focus-visible { background: linear-gradient(90deg, transparent 3px, var(--ferrum-primary, #3157d5) 3px 5px, transparent 5px); outline: none; }
/* Narrow: the workspace name and the breadcrumb give way to the app, the search becomes its button, panels take the width. */
@media (max-width: 640px) {
  .search { flex: none; width: var(--h); min-width: var(--h); padding: 0; margin: 0; justify-content: center; background: transparent; }
  .search .search-label, .search kbd { display: none; }
  .home, .sep, .crumbs { display: none; }
  .bar { padding-inline: 4px 8px; }
  .app { flex: 1 1 auto; min-width: 0; padding-inline-start: 4px; }
  .spacer { display: none; }
  .launcher { inset-inline: 4px; width: auto; padding: 8px; }
  .apps { grid-template-columns: repeat(3, minmax(0, 1fr)); }
  .menu, .tray, .inbox, .create { inset-inline: 4px; width: auto; min-width: 0; }
  .searchbox { inset-inline: 4px; margin-inline: 0; width: auto; }
}
@media (prefers-reduced-motion: reduce) { .rgroup svg { animation: none; } }
/* Under the bar, over the page (nothing below moves): the acting-as line, and an address's leaving notice. */
.below { position: absolute; top: var(--ferrum-bar-height, 48px); left: 0; right: 0; display: grid; }
.below .banner { position: static; }
.leaving { display: flex; flex-wrap: wrap; align-items: center; gap: 4px 12px; padding: 8px 12px; font-size: 13px; line-height: 18px;
  background: var(--ferrum-warning-soft, #fff4d6); color: var(--ferrum-warning, #8f5700); border-bottom: 1px solid var(--ferrum-border, #dee3ea); box-shadow: var(--ferrum-shadow); }
.leaving .ltext { display: grid; gap: 2px; flex: 1 1 320px; min-width: 0; }
.leaving p { margin: 0; }
.leaving .lup { font-weight: 600; }
.leaving .acts { display: flex; gap: 4px; margin-inline-start: auto; }
.leaving button, .leaving a.btn { color: inherit; height: 28px; font-size: 13px; }
.leaving a.btn { box-shadow: inset 0 0 0 1px color-mix(in srgb, currentColor 35%, transparent); }
.leaving button:hover, .leaving a.btn:hover { background: color-mix(in srgb, currentColor 12%, transparent); color: inherit; }
/* A sandbox's strip: in the bar's own height (the page below is laid out under it from the start), never hidden. */
:host([sandbox]) .bar { height: calc(100% - 24px); }
.strip { display: flex; align-items: center; gap: 6px; height: 24px; padding: 0 12px; font-size: 12px; line-height: 16px; white-space: nowrap; overflow: hidden;
  background: var(--ferrum-warning-soft, #fff4d6); color: var(--ferrum-warning, #8f5700); border-bottom: 1px solid var(--ferrum-border, #dee3ea); }
.strip strong { flex: none; font-weight: 600; }
.strip span { overflow: hidden; text-overflow: ellipsis; min-width: 0; }
`;

// Icons from Lucide (lucide.dev, ISC license, Copyright (c) Lucide Icons and Contributors): the
// elements inside each 24×24 icon, for the bar and for apps' launcher entries (`icon` in app.yaml).
const ICONS = {
  "layout-grid": '<rect width="7" height="7" x="3" y="3" rx="1"/><rect width="7" height="7" x="14" y="3" rx="1"/><rect width="7" height="7" x="14" y="14" rx="1"/><rect width="7" height="7" x="3" y="14" rx="1"/>',
  "plus": '<path d="M5 12h14"/><path d="M12 5v14"/>',
  "x": '<path d="M18 6 6 18"/><path d="m6 6 12 12"/>',
  "external-link": '<path d="M15 3h6v6"/><path d="M10 14 21 3"/><path d="M18 13v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h6"/>',
  "upload": '<path d="M12 3v12"/><path d="m17 8-5-5-5 5"/><path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"/>',
  "log-out": '<path d="m16 17 5-5-5-5"/><path d="M21 12H9"/><path d="M9 21H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h4"/>',
  "user": '<path d="M19 21v-2a4 4 0 0 0-4-4H9a4 4 0 0 0-4 4v2"/><circle cx="12" cy="7" r="4"/>',
  "circle-help": '<circle cx="12" cy="12" r="10"/><path d="M9.09 9a3 3 0 0 1 5.83 1c0 2-3 3-3 3"/><path d="M12 17h.01"/>',
  "settings": '<path d="M9.671 4.136a2.34 2.34 0 0 1 4.659 0 2.34 2.34 0 0 0 3.319 1.915 2.34 2.34 0 0 1 2.33 4.033 2.34 2.34 0 0 0 0 3.831 2.34 2.34 0 0 1-2.33 4.033 2.34 2.34 0 0 0-3.319 1.915 2.34 2.34 0 0 1-4.659 0 2.34 2.34 0 0 0-3.32-1.915 2.34 2.34 0 0 1-2.33-4.033 2.34 2.34 0 0 0 0-3.831A2.34 2.34 0 0 1 6.35 6.051a2.34 2.34 0 0 0 3.319-1.915"/><circle cx="12" cy="12" r="3"/>',
  "check": '<path d="M20 6 9 17l-5-5"/>',
  "circle-alert": '<circle cx="12" cy="12" r="10"/><line x1="12" x2="12" y1="8" y2="12"/><line x1="12" x2="12.01" y1="16" y2="16"/>',
  "loader-circle": '<path d="M21 12a9 9 0 1 1-6.219-8.56"/>',
  "shopping-bag": '<path d="M16 10a4 4 0 0 1-8 0"/><path d="M3.103 6.034h17.794"/><path d="M3.4 5.467a2 2 0 0 0-.4 1.2V20a2 2 0 0 0 2 2h14a2 2 0 0 0 2-2V6.667a2 2 0 0 0-.4-1.2l-2-2.667A2 2 0 0 0 17 2H7a2 2 0 0 0-1.6.8z"/>',
  "search": '<path d="m21 21-4.34-4.34"/><circle cx="11" cy="11" r="8"/>',
  "mail": '<path d="m22 7-8.991 5.727a2 2 0 0 1-2.009 0L2 7"/><rect x="2" y="4" width="20" height="16" rx="2"/>',
  "message-square": '<path d="M22 17a2 2 0 0 1-2 2H6.828a2 2 0 0 0-1.414.586l-2.202 2.202A.71.71 0 0 1 2 21.286V5a2 2 0 0 1 2-2h16a2 2 0 0 1 2 2z"/>',
  "calendar": '<path d="M8 2v3"/><path d="M16 2v3"/><rect x="3" y="3" width="18" height="18" rx="2"/><path d="M3 9h18"/>',
  "video": '<path d="m16 13 5.223 3.482a.5.5 0 0 0 .777-.416V7.87a.5.5 0 0 0-.752-.432L16 10.5"/><rect x="2" y="6" width="14" height="12" rx="2"/>',
  "file-text": '<path d="M6 22a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h8a2.4 2.4 0 0 1 1.704.706l3.588 3.588A2.4 2.4 0 0 1 20 8v12a2 2 0 0 1-2 2z"/><path d="M14 2v5a1 1 0 0 0 1 1h5"/><path d="M10 9H8"/><path d="M16 13H8"/><path d="M16 17H8"/>',
  "hard-drive": '<path d="M10 16h.01"/><path d="M2.212 11.577a2 2 0 0 0-.212.896V18a2 2 0 0 0 2 2h16a2 2 0 0 0 2-2v-5.527a2 2 0 0 0-.212-.896L18.55 5.11A2 2 0 0 0 16.76 4H7.24a2 2 0 0 0-1.79 1.11z"/><path d="M21.946 12.013H2.054"/><path d="M6 16h.01"/>',
  "sheet": '<rect width="18" height="18" x="3" y="3" rx="2" ry="2"/><line x1="3" x2="21" y1="9" y2="9"/><line x1="3" x2="21" y1="15" y2="15"/><line x1="9" x2="9" y1="9" y2="21"/><line x1="15" x2="15" y1="9" y2="21"/>',
  "presentation": '<path d="M2 3h20"/><path d="M21 3v11a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V3"/><path d="m7 21 5-5 5 5"/>',
  "building-2": '<path d="M10 12h4"/><path d="M10 8h4"/><path d="M14 21v-3a2 2 0 0 0-4 0v3"/><path d="M6 10H4a2 2 0 0 0-2 2v7a2 2 0 0 0 2 2h16a2 2 0 0 0 2-2V9a2 2 0 0 0-2-2h-2"/><path d="M6 21V5a2 2 0 0 1 2-2h8a2 2 0 0 1 2 2v16"/>',
  "users": '<path d="M16 21v-2a4 4 0 0 0-4-4H6a4 4 0 0 0-4 4v2"/><path d="M16 3.128a4 4 0 0 1 0 7.744"/><path d="M22 21v-2a4 4 0 0 0-3-3.87"/><circle cx="9" cy="7" r="4"/>',
  "headset": '<path d="M3 11h3a2 2 0 0 1 2 2v3a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-5Zm0 0a9 9 0 1 1 18 0m0 0v5a2 2 0 0 1-2 2h-1a2 2 0 0 1-2-2v-3a2 2 0 0 1 2-2h3Z"/><path d="M21 16v2a4 4 0 0 1-4 4h-5"/>',
  "contact": '<path d="M16 2v2"/><path d="M7 21v-2a2 2 0 012-2h6a2 2 0 012 2v2"/><path d="M8 2v2"/><circle cx="12" cy="10" r="3"/><rect x="3" y="3" width="18" height="18" rx="2"/>',
  "folder-kanban": '<path d="M4 20h16a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-7.93a2 2 0 0 1-1.66-.9l-.82-1.2A2 2 0 0 0 7.93 3H4a2 2 0 0 0-2 2v13c0 1.1.9 2 2 2Z"/><path d="M8 10v4"/><path d="M12 10v2"/><path d="M16 10v6"/>',
  "shopping-cart": '<path d="m2.05 2.05 1.099-.028a1 1 0 0 1 1.008.815l2.69 14.347A1 1 0 0 0 7.83 18H18"/><path d="M4.563 5h16.435a1 1 0 0 1 .981 1.204l-1.026 6.226A2 2 0 0 1 18.962 14H6.25"/><circle cx="18" cy="20" r="2"/><circle cx="8" cy="20" r="2"/>',
  "store": '<path d="M15 21v-5a1 1 0 0 0-1-1h-4a1 1 0 0 0-1 1v5"/><path d="M17.774 10.31a1.12 1.12 0 0 0-1.549 0 2.5 2.5 0 0 1-3.451 0 1.12 1.12 0 0 0-1.548 0 2.5 2.5 0 0 1-3.452 0 1.12 1.12 0 0 0-1.549 0 2.5 2.5 0 0 1-3.77-3.248l2.889-4.184A2 2 0 0 1 7 2h10a2 2 0 0 1 1.653.873l2.895 4.192a2.5 2.5 0 0 1-3.774 3.244"/><path d="M4 10.95V19a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2v-8.05"/>',
  "package": '<path d="M11 21.73a2 2 0 0 0 2 0l7-4A2 2 0 0 0 21 16V8a2 2 0 0 0-1-1.73l-7-4a2 2 0 0 0-2 0l-7 4A2 2 0 0 0 3 8v8a2 2 0 0 0 1 1.73z"/><path d="M12 22V12"/><polyline points="3.29 7 12 12 20.71 7"/><path d="m7.5 4.27 9 5.15"/>',
  "warehouse": '<path d="M18 21V10a1 1 0 0 0-1-1H7a1 1 0 0 0-1 1v11"/><path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V8a2 2 0 0 1 1.132-1.803l7.95-3.974a2 2 0 0 1 1.837 0l7.95 3.974A2 2 0 0 1 22 8z"/><path d="M6 13h12"/><path d="M6 17h12"/>',
  "factory": '<path d="M12 16h.01"/><path d="M16 16h.01"/><path d="M3 19a2 2 0 0 0 2 2h14a2 2 0 0 0 2-2V8.5a.5.5 0 0 0-.769-.422l-4.462 2.844A.5.5 0 0 1 15 10.5v-2a.5.5 0 0 0-.769-.422L9.77 10.922A.5.5 0 0 1 9 10.5V5a2 2 0 0 0-2-2H5a2 2 0 0 0-2 2z"/><path d="M8 16h.01"/>',
  "landmark": '<path d="M10 18v-7"/><path d="M11.119 2.205a2 2 0 0 1 1.762 0l7.84 3.846A.5.5 0 0 1 20.5 7h-17a.5.5 0 0 1-.22-.949z"/><path d="M14 18v-7"/><path d="M18 18v-7"/><path d="M3 22h18"/><path d="M6 18v-7"/>',
  "receipt": '<path d="M12 17V7"/><path d="M16 8h-6a2 2 0 0 0 0 4h4a2 2 0 0 1 0 4H8"/><path d="M4 3a1 1 0 0 1 1-1 1.3 1.3 0 0 1 .7.2l.933.6a1.3 1.3 0 0 0 1.4 0l.934-.6a1.3 1.3 0 0 1 1.4 0l.933.6a1.3 1.3 0 0 0 1.4 0l.933-.6a1.3 1.3 0 0 1 1.4 0l.934.6a1.3 1.3 0 0 0 1.4 0l.933-.6A1.3 1.3 0 0 1 19 2a1 1 0 0 1 1 1v18a1 1 0 0 1-1 1 1.3 1.3 0 0 1-.7-.2l-.933-.6a1.3 1.3 0 0 0-1.4 0l-.934.6a1.3 1.3 0 0 1-1.4 0l-.933-.6a1.3 1.3 0 0 0-1.4 0l-.933.6a1.3 1.3 0 0 1-1.4 0l-.934-.6a1.3 1.3 0 0 0-1.4 0l-.933.6a1.3 1.3 0 0 1-.7.2 1 1 0 0 1-1-1z"/>',
  "calculator": '<rect width="16" height="20" x="4" y="2" rx="2"/><line x1="8" x2="16" y1="6" y2="6"/><line x1="16" x2="16" y1="14" y2="18"/><path d="M16 10h.01"/><path d="M12 10h.01"/><path d="M8 10h.01"/><path d="M12 14h.01"/><path d="M8 14h.01"/><path d="M12 18h.01"/><path d="M8 18h.01"/>',
  "clipboard-list": '<rect width="8" height="4" x="8" y="2" rx="1" ry="1"/><path d="M16 4h2a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H6a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2h2"/><path d="M12 11h4"/><path d="M12 16h4"/><path d="M8 11h.01"/><path d="M8 16h.01"/>',
  "signature": '<path d="m21 17-2.156-1.868A.5.5 0 0 0 18 15.5v.5a1 1 0 0 1-1 1h-2a1 1 0 0 1-1-1c0-2.545-3.991-3.97-8.5-4a1 1 0 0 0 0 5c4.153 0 4.745-11.295 5.708-13.5a2.5 2.5 0 1 1 3.31 3.284"/><path d="M3 21h18"/>',
  "graduation-cap": '<path d="M21.42 10.922a1 1 0 0 0-.019-1.838L12.83 5.18a2 2 0 0 0-1.66 0L2.6 9.08a1 1 0 0 0 0 1.832l8.57 3.908a2 2 0 0 0 1.66 0z"/><path d="M22 10v6"/><path d="M6 12.5V16a6 3 0 0 0 12 0v-3.5"/>',
  "cloud": '<path d="M17.5 19H9a7 7 0 1 1 6.71-9h1.79a4.5 4.5 0 1 1 0 9Z"/>',
  "bed-double": '<path d="M2 20v-8a2 2 0 0 1 2-2h16a2 2 0 0 1 2 2v8"/><path d="M4 10V6a2 2 0 0 1 2-2h12a2 2 0 0 1 2 2v4"/><path d="M12 4v6"/><path d="M2 18h20"/>',
  "hand-heart": '<path d="M11 14h2a2 2 0 0 0 0-4h-3c-.6 0-1.1.2-1.4.6L3 16"/><path d="m14.45 13.39 5.05-4.694C20.196 8 21 6.85 21 5.75a2.75 2.75 0 0 0-4.797-1.837.276.276 0 0 1-.406 0A2.75 2.75 0 0 0 11 5.75c0 1.2.802 2.248 1.5 2.946L16 11.95"/><path d="m2 15 6 6"/><path d="m7 20 1.6-1.4c.3-.4.8-.6 1.4-.6h4c1.1 0 2.1-.4 2.8-1.2l4.6-4.4a1 1 0 0 0-2.75-2.91"/>',
  "hard-hat": '<path d="M10 10V5a1 1 0 0 1 1-1h2a1 1 0 0 1 1 1v5"/><path d="M14 6a6 6 0 0 1 6 6v3"/><path d="M4 15v-3a6 6 0 0 1 6-6"/><rect x="2" y="15" width="20" height="4" rx="1"/>',
  "stethoscope": '<path d="M11 2v2"/><path d="M5 2v2"/><path d="M5 3H4a2 2 0 0 0-2 2v4a6 6 0 0 0 12 0V5a2 2 0 0 0-2-2h-1"/><path d="M8 15a6 6 0 0 0 12 0v-3"/><circle cx="20" cy="10" r="2"/>',
  "truck": '<path d="M14 18V6a2 2 0 0 0-2-2H4a2 2 0 0 0-2 2v11a1 1 0 0 0 1 1h2"/><path d="M15 18H9"/><path d="M19 18h2a1 1 0 0 0 1-1v-3.65a1 1 0 0 0-.22-.624l-3.48-4.35A1 1 0 0 0 17.52 8H14"/><circle cx="17" cy="18" r="2"/><circle cx="7" cy="18" r="2"/>',
  "utensils": '<path d="M3 2v7c0 1.1.9 2 2 2h4a2 2 0 0 0 2-2V2"/><path d="M7 2v20"/><path d="M21 15V2a5 5 0 0 0-5 5v6c0 1.1.9 2 2 2h3Zm0 0v7"/>',
  "wrench": '<path d="M14.7 6.3a1 1 0 0 0 0 1.4l1.6 1.6a1 1 0 0 0 1.4 0l3.106-3.105c.32-.322.863-.22.983.218a6 6 0 0 1-8.259 7.057l-7.91 7.91a1 1 0 0 1-2.999-3l7.91-7.91a6 6 0 0 1 7.057-8.259c.438.12.54.662.219.984z"/>',
  "boxes": '<path d="M2.97 12.92A2 2 0 0 0 2 14.63v3.24a2 2 0 0 0 .97 1.71l3 1.8a2 2 0 0 0 2.06 0L12 19v-5.5l-5-3-4.03 2.42Z"/><path d="m7 16.5-4.74-2.85"/><path d="m7 16.5 5-3"/><path d="M7 16.5v5.17"/><path d="M12 13.5V19l3.97 2.38a2 2 0 0 0 2.06 0l3-1.8a2 2 0 0 0 .97-1.71v-3.24a2 2 0 0 0-.97-1.71L17 10.5l-5 3Z"/><path d="m17 16.5-5-3"/><path d="m17 16.5 4.74-2.85"/><path d="M17 16.5v5.17"/><path d="M7.97 4.42A2 2 0 0 0 7 6.13v4.37l5 3 5-3V6.13a2 2 0 0 0-.97-1.71l-3-1.8a2 2 0 0 0-2.06 0l-3 1.8Z"/><path d="M12 8 7.26 5.15"/><path d="m12 8 4.74-2.85"/><path d="M12 13.5V8"/>',
  "calendar-check": '<path d="M8 2v3"/><path d="M16 2v3"/><rect x="3" y="3" width="18" height="18" rx="2"/><path d="M3 9h18"/><path d="m9 15 2 2 4-4"/>',
  "megaphone": '<path d="M11 6a13 13 0 0 0 8.4-2.8A1 1 0 0 1 21 4v12a1 1 0 0 1-1.6.8A13 13 0 0 0 11 14H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2z"/><path d="M6 14a12 12 0 0 0 2.4 7.2 2 2 0 0 0 3.2-2.4A8 8 0 0 1 10 14"/><path d="M8 6v8"/>',
  "server": '<rect width="20" height="8" x="2" y="2" rx="2" ry="2"/><rect width="20" height="8" x="2" y="14" rx="2" ry="2"/><line x1="6" x2="6.01" y1="6" y2="6"/><line x1="6" x2="6.01" y1="18" y2="18"/>',
  "share-2": '<circle cx="18" cy="5" r="3"/><circle cx="6" cy="12" r="3"/><circle cx="18" cy="19" r="3"/><line x1="8.59" x2="15.42" y1="13.51" y2="17.49"/><line x1="15.41" x2="8.59" y1="6.51" y2="10.49"/>',
  "plug": '<path d="M12 22v-5"/><path d="M15 8V2"/><path d="M17 8a1 1 0 0 1 1 1v4a4 4 0 0 1-4 4h-4a4 4 0 0 1-4-4V9a1 1 0 0 1 1-1z"/><path d="M9 8V2"/>',
  "layout-dashboard": '<rect width="7" height="9" x="3" y="3" rx="1"/><rect width="7" height="5" x="14" y="3" rx="1"/><rect width="7" height="9" x="14" y="12" rx="1"/><rect width="7" height="5" x="3" y="16" rx="1"/>',
  "sparkles": '<path d="M11.017 2.814a1 1 0 0 1 1.966 0l1.051 5.558a2 2 0 0 0 1.594 1.594l5.558 1.051a1 1 0 0 1 0 1.966l-5.558 1.051a2 2 0 0 0-1.594 1.594l-1.051 5.558a1 1 0 0 1-1.966 0l-1.051-5.558a2 2 0 0 0-1.594-1.594l-5.558-1.051a1 1 0 0 1 0-1.966l5.558-1.051a2 2 0 0 0 1.594-1.594z"/><path d="M20 2v4"/><path d="M22 4h-4"/><circle cx="4" cy="20" r="2"/>',
  "folder": '<path d="M20 20a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-7.9a2 2 0 0 1-1.69-.9L9.6 3.9A2 2 0 0 0 7.93 3H4a2 2 0 0 0-2 2v13a2 2 0 0 0 2 2Z"/>',
  "chevron-right": '<path d="m9 18 6-6-6-6"/>',
  "chevron-left": '<path d="m15 18-6-6 6-6"/>',
  "list": '<path d="M3 12h.01"/><path d="M3 18h.01"/><path d="M3 6h.01"/><path d="M8 12h13"/><path d="M8 18h13"/><path d="M8 6h13"/>',
  "bell": '<path d="M10.268 21a2 2 0 0 0 3.464 0"/><path d="M3.262 15.326A1 1 0 0 0 4 17h16a1 1 0 0 0 .74-1.673C19.41 13.956 18 12.499 18 8A6 6 0 0 0 6 8c0 4.499-1.411 5.956-2.738 7.326"/>',
  "check-check": '<path d="M18 6 7 17l-5-5"/><path d="m22 10-7.5 7.5L13 16"/>',
  "circle-check": '<circle cx="12" cy="12" r="10"/><path d="m9 12 2 2 4-4"/>',
};

const SVG_NS = "http://www.w3.org/2000/svg";

/** A Lucide icon by name, or null for a name this runtime does not have. */
function icon(name, size = 16) {
  const shape = ICONS[name];
  if (!shape) return null;
  const svg = document.createElementNS(SVG_NS, "svg");
  for (const [k, v] of Object.entries({ width: size, height: size, viewBox: "0 0 24 24", fill: "none", stroke: "currentColor", "stroke-width": 1.75, "stroke-linecap": "round", "stroke-linejoin": "round", "aria-hidden": "true" }))
    svg.setAttribute(k, String(v));
  svg.innerHTML = shape;
  return svg;
}

function initials(name) {
  return (
    (name ?? "")
      .split(/\s+/)
      .filter(Boolean)
      .slice(0, 2)
      .map((w) => w[0].toUpperCase())
      .join("") || "?"
  );
}

/** A launcher tile's colour: the app's own, else one derived from its name. */
function colourOf(entry) {
  if (/^#[0-9a-f]{6}$/i.test(entry?.color ?? "")) return entry.color;
  let h = 0;
  for (const c of entry?.title ?? entry?.app ?? "") h = (h * 31 + c.charCodeAt(0)) % 360;
  return `hsl(${h} 55% 42%)`;
}

const el = (tag, attrs = {}, ...children) => {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (v === undefined || v === null || v === false) continue;
    if (k === "text") e.textContent = v;
    else if (k.startsWith("on")) e.addEventListener(k.slice(2), v);
    else e.setAttribute(k, v === true ? "" : v);
  }
  e.append(...children.filter(Boolean));
  return e;
};

/** An app's tile: its icon (or its initial) on its colour. */
function tile(entry, small = false) {
  return el(
    "span",
    { class: small ? "tile small" : "tile", "aria-hidden": "true", style: `--c:${colourOf(entry)}` },
    icon(entry?.icon, small ? 14 : 20) ?? document.createTextNode((entry?.title ?? "?").slice(0, 1).toUpperCase()),
  );
}

/** Whether this page is at or under an address (a launcher entry's `/mail/`). */
function under(url) {
  const base = String(url ?? "").replace(/\/+$/, "");
  return base !== "" && (location.pathname === base || location.pathname.startsWith(`${base}/`));
}

/** From an address that lists some apps only: the launcher's way to the workspace's main address, for the others. */
function mainEntry() {
  const to = boot?.host?.main_url;
  return typeof to === "string" && /^https?:\/\//.test(to)
    ? { id: "main-address", app: null, title: tr("All apps"), description: tr("Every app, at the workspace's main address"), icon: "external-link", url: `${to}/` }
    : null;
}

/** The launcher's entries as this address lists them ([`addressEntries`]). */
const listedApps = () => addressEntries(shellData?.apps ?? [], boot?.host?.apps, mainEntry());

/** The launcher entry of the page's app: the one the page is under (Mail, not Chat), else its first. */
function ownEntry() {
  const apps = (shellData?.apps ?? []).filter((a) => a.app === boot?.app?.id);
  return apps.filter((a) => under(a.url)).sort((a, b) => b.url.length - a.url.length)[0] ?? apps[0];
}

// ───────────────────────── the bar's search (§12.8) ─────────────────────────

// The way to anywhere from the keyboard: what you opened lately and what you can create, before
// you type; then apps from the launcher, things to create, the records the person may read
// (/api/search), and what the apps' providers find (`shell.search`, asked here in parallel), each
// group drawn as it arrives.
const finder = { q: "", ctl: null, timer: 0, groups: [], active: 0, partial: false, input: null, list: null };

/** A same-site page to open, or null (a provider's answer is not trusted further). */
const sitePath = (url) => (typeof url === "string" && url.startsWith("/") && !url.startsWith("//") ? url : null);

function openFinder(b) {
  b.searchPanel.hidden = false;
  b.searchBtn.setAttribute("aria-expanded", "true");
  const input = el("input", {
    type: "search",
    placeholder: tr("Search apps, records and more"),
    "aria-label": tr("Search"),
    role: "combobox",
    "aria-expanded": "true",
    "aria-controls": "ferrum-results",
    "aria-autocomplete": "list",
    autocomplete: "off",
    spellcheck: "false",
  });
  const list = el("div", { class: "results", id: "ferrum-results", role: "listbox", "aria-label": tr("Results") });
  b.searchPanel.replaceChildren(el("div", { class: "find" }, icon("search", 16), input), list);
  Object.assign(finder, { input, list });
  input.value = finder.q;
  input.addEventListener("input", () => {
    finder.q = input.value;
    clearTimeout(finder.timer);
    finder.timer = setTimeout(() => runFinder(), 180);
    finder.groups = [...localGroups(input.value), ...finder.groups.filter((g) => !LOCAL.has(g.key))];
    finder.active = 0;
    drawFinder();
  });
  input.addEventListener("keydown", (e) => {
    const items = finder.groups.flatMap((g) => g.items);
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      e.preventDefault();
      if (!items.length) return;
      finder.active = (finder.active + (e.key === "ArrowDown" ? 1 : items.length - 1)) % items.length;
      drawFinder();
    } else if (e.key === "Enter") {
      const item = items[finder.active];
      if (item) {
        e.preventDefault();
        openFound(item);
      }
    }
  });
  runFinder();
  input.focus();
  input.select();
  if (!shellData) loadShell().then(() => runFinder());
}

/** What this person opened from here lately, kept apart per person: a browser can be shared. A
 *  convenience of this browser, so it can come back empty. */
const recentKey = () => `ferrum.finder.recent.${owner()}`;
const RECENT_MAX = 6;

function recentItems() {
  const list = memory.get(localStorage, recentKey());
  return Array.isArray(list) ? list.filter((r) => r && typeof r.title === "string" && sitePath(r.url)).slice(0, RECENT_MAX) : [];
}

function remember({ title, subtitle, url, icon: glyph }) {
  memory.set(localStorage, recentKey(), [{ title, subtitle, url, icon: glyph }, ...recentItems().filter((r) => r.url !== url)].slice(0, RECENT_MAX));
}

/** Things to create: all of them before typing, those that match after ("new deal", "deal"). */
function createsMatching(q) {
  const t = q.trim().toLowerCase().replace(/^(new|create)\b\s*/, "");
  return (shellData?.create ?? [])
    .filter((c) => !t || String(c.label ?? "").toLowerCase().includes(t))
    .slice(0, q.trim() ? 4 : 5)
    .map((c) => ({ title: tr("New {label}", { label: String(c.label ?? "").toLowerCase() }), subtitle: appTitle_(c.app), url: sitePath(c.url), icon: "plus", fresh: true }))
    .filter((c) => c.url);
}

function appsMatching(q) {
  const t = q.trim().toLowerCase();
  if (!t) return [];
  return listedApps()
    .filter((a) => `${a.title} ${a.description ?? ""}`.toLowerCase().includes(t))
    .slice(0, 6)
    .map((a) => ({ title: a.title, subtitle: a.description ?? "App", url: a.url, app: a }));
}

const LOCAL = new Set(["recent", "apps", "create"]);

/** The groups known without asking the server, so they appear as the person types. */
function localGroups(q) {
  return [
    ...(q.trim() ? [] : [{ key: "recent", title: tr("Recent"), items: recentItems() }]),
    { key: "apps", title: tr("Apps"), items: appsMatching(q) },
    { key: "create", title: tr("Create"), items: createsMatching(q) },
  ];
}

function runFinder() {
  finder.ctl?.abort();
  const ctl = new AbortController();
  finder.ctl = ctl;
  const q = finder.q.trim();
  finder.active = 0;
  finder.partial = false;
  finder.groups = localGroups(q);
  if (q.length >= 2) {
    const sources = [
      { key: "records", title: tr("Records"), url: `/api/search?q=${encodeURIComponent(q)}&limit=12` },
      ...(shellData?.search ?? [])
        .filter((p) => typeof p.endpoint === "string" && p.endpoint.startsWith("/api/"))
        .map((p) => ({ key: `${p.app}.${p.id}`, title: p.title ?? appTitle_(p.app), url: `${p.endpoint}?q=${encodeURIComponent(q)}&limit=8` })),
    ];
    for (const s of sources) {
      const group = { key: s.key, title: s.title, items: [], loading: true };
      finder.groups.push(group);
      // A provider that takes too long is left out of this search, not waited for.
      const slow = setTimeout(() => group.loading && ((group.loading = false), finder.ctl === ctl && drawFinder()), 2500);
      const items = (list) =>
        (Array.isArray(list) ? list : [])
          .map((r) => ({ title: String(r.title ?? ""), subtitle: r.subtitle ? String(r.subtitle) : "", url: sitePath(r.url), icon: r.icon }))
          .filter((r) => r.title && r.url)
          .slice(0, 12);
      fetch(s.url, { credentials: "same-origin", headers: { accept: "application/json" }, signal: ctl.signal })
        .then((r) => (r.ok ? r.json() : null))
        .then((body) => {
          group.items = items(body?.results);
          if (body?.partial && finder.ctl === ctl) finder.partial = true;
          // The lists the person may open, by name: "Go to", before the records.
          const pages = s.key === "records" ? items(body?.pages).map((p) => ({ ...p, icon: p.icon && ICONS[p.icon] ? p.icon : "list" })) : [];
          if (pages.length && finder.ctl === ctl) finder.groups.splice(finder.groups.indexOf(group), 0, { key: "pages", title: tr("Go to"), items: pages, loading: false });
        })
        .catch(() => {})
        .finally(() => {
          clearTimeout(slow);
          group.loading = false;
          if (finder.ctl === ctl) drawFinder();
        });
    }
  }
  drawFinder();
}

/** `text` with each occurrence of `q` marked (text nodes only). */
function marked(text, q) {
  const out = el("strong");
  const t = q.trim();
  if (!t) return (out.textContent = text), out;
  const low = text.toLowerCase();
  let at = 0;
  for (let i = low.indexOf(t.toLowerCase()); i >= 0; i = low.indexOf(t.toLowerCase(), at)) {
    out.append(text.slice(at, i), el("mark", { text: text.slice(i, i + t.length) }));
    at = i + t.length;
  }
  out.append(text.slice(at));
  return out;
}

function drawFinder() {
  if (!finder.list) return;
  const q = finder.q.trim();
  const rows = [];
  let n = 0;
  for (const g of finder.groups) {
    if (!g.items.length && !g.loading) continue;
    rows.push(el("p", { class: "rgroup", role: "presentation" }, el("span", { text: g.title }), g.loading ? icon("loader-circle", 14) : null));
    for (const item of g.items) {
      const index = n++;
      const glyph = item.app ? tile(item.app, true) : el("span", { class: "glyph", "aria-hidden": "true" }, icon(item.icon && ICONS[item.icon] ? item.icon : "file-text", 14));
      rows.push(
        el(
          "a",
          {
            class: "result",
            href: item.url,
            role: "option",
            id: `ferrum-result-${index}`,
            "aria-selected": index === finder.active ? "true" : "false",
            onclick: (e) => (e.preventDefault(), openFound(item)),
            onpointermove: () => {
              if (finder.active !== index) {
                finder.active = index;
                drawFinder();
              }
            },
          },
          glyph,
          el("span", { class: "text" }, marked(item.title, q), item.subtitle ? el("small", { text: item.subtitle }) : null),
        ),
      );
    }
  }
  const hint = {
    type: () => tr("Type to search apps, records, conversations and files, or to create something new."),
    searching: () => tr("Searching…"),
    partial: () => tr("Some records were left out: the search ran out of time. Search again to see them."),
    nothing: () => tr("Nothing found for “{q}”.", { q }),
  }[finderHint(q, finder.groups.some((g) => g.loading), finder.partial, rows.length > 0)];
  if (hint) rows.push(el("p", { class: "rhint", text: hint() }));
  finder.list.replaceChildren(...rows);
  finder.input?.setAttribute("aria-activedescendant", n ? `ferrum-result-${finder.active}` : "");
  finder.list.querySelector('[aria-selected="true"]')?.scrollIntoView({ block: "nearest" });
}

function openFound(item) {
  bar()?.closePanels(false);
  // Going back to an app or a new form is what the launcher and the groups above are for.
  if (!item.app && !item.fresh) remember(item);
  navigate(item.url);
}

// The bar keeps the search shortcut (§12.2): before a page's own handlers see it, except where the
// page claims it: inside an element that says `data-ferrum-keys="mod+k"` (an editor's "insert link"),
// the key is the page's and the palette is the bar's button.
const claimsKey = (e, key) => e.composedPath().some((n) => n instanceof Element && (n.getAttribute("data-ferrum-keys") ?? "").split(/\s+/).includes(key));

window.addEventListener(
  "keydown",
  (e) => {
    if (!(e.metaKey || e.ctrlKey) || e.altKey || e.shiftKey || e.key.toLowerCase() !== "k") return;
    if (claimsKey(e, "mod+k")) return;
    const b = bar();
    if (!b?.searchBtn || b.hidden) return;
    e.preventDefault();
    e.stopPropagation();
    b.toggleSearch();
  },
  true,
);

// ───────────────────────── notifications (§12.8) ─────────────────────────

// The bell: how many are unread (on idle, then from the live channel), the latest when it opens,
// each opening its record through /open, and how each kind reaches the person. Tabs tell each
// other what the person read; each hears new ones on the live channel itself.
const inbox = { unread: 0, items: null, failed: false, types: null, view: "list", status: "" };
const inboxTabs = "BroadcastChannel" in window ? new BroadcastChannel("ferrum-inbox") : null;
const CHANNEL_LABELS = { inapp: tr("In Ferrum"), email: tr("Email at once"), digest: tr("Daily email digest"), push: tr("On my devices"), off: tr("Off") };

inboxTabs?.addEventListener("message", (e) => {
  setUnread(e.data?.unread, false);
  inbox.items = null;
  if (bar()?.inboxPanel?.hidden === false && inbox.view === "list") loadInbox();
});

function setUnread(n, share) {
  inbox.unread = Math.max(0, Number(n) || 0);
  bar()?.drawBell();
  if (share) {
    inboxTabs?.postMessage({ unread: inbox.unread });
    // The installed suite's icon shows the count (the core worker sets it when one is pushed);
    // an app installed on its own badges its icon itself (`ferrum.shell.badge`).
    if (!boot?.app?.installable) (inbox.unread ? navigator.setAppBadge?.(inbox.unread) : navigator.clearAppBadge?.())?.catch(() => {});
  }
}

// ───────────────────────── this device's notifications (§12.5) ─────────────────────────
// The core worker (/sw.js) shows notifications pushed to this device. The person turns them on
// per device in the bell's settings (the browser asks them once); the subscription belongs to
// this browser session, so signing out ends it. The browser's subscription is sent again only for
// the person who turned it on here: someone else signing in on this browser starts with it off.

const PUSH_PERSON = "ferrum.push.person";
const push = { on: !!boot?.push?.on, busy: false };

/** Whether this browser can be pushed to: a secure page with a worker, push and notifications. */
const browserCanPush = () => window.isSecureContext && "serviceWorker" in navigator && "PushManager" in window && "Notification" in window;
const canPush = () => pushWay(native, browserCanPush(), boot?.push?.key) !== null;
const isApple = () => /iPhone|iPad|iPod/.test(navigator.userAgent) || (navigator.platform === "MacIntel" && navigator.maxTouchPoints > 1);

/** The server's key as `applicationServerKey` takes it. */
function pushKey() {
  const b64 = String(boot?.push?.key ?? "").replace(/-/g, "+").replace(/_/g, "/");
  return Uint8Array.from(atob(b64 + "=".repeat((4 - (b64.length % 4)) % 4)), (c) => c.charCodeAt(0));
}

/** Whether a subscription was made with the server's current key (one it replaced cannot be pushed to). */
function sameKey(sub) {
  const had = sub.options?.applicationServerKey;
  if (!had) return true;
  const a = new Uint8Array(had);
  const b = pushKey();
  return a.length === b.length && a.every((v, i) => v === b[i]);
}

/** Sends this device's subscription to the server, making one when `make` (after the person said yes). */
async function pushOn(make) {
  if (pushWay(native, browserCanPush(), boot?.push?.key) === "native") {
    // The native shell subscribes with APNs or FCM through its relay, in the shape a browser's subscription has.
    let sub = await native.call("push.current", {});
    if (!sub && !make) return false;
    sub ??= await native.call("push.subscribe", { key: boot.push.key });
    const r = await fetch("/api/push", { method: "PUT", credentials: "same-origin", headers: { "content-type": "application/json" }, body: JSON.stringify(sub) });
    if (!r.ok) throw new Error((await r.json().catch(() => null))?.error ?? tr("The server answered {status}.", { status: r.status }));
    push.on = true;
    return true;
  }
  const reg = await navigator.serviceWorker.register("/sw.js", { scope: "/", updateViaCache: "none" });
  await navigator.serviceWorker.ready;
  let sub = await reg.pushManager.getSubscription();
  if (sub && !sameKey(sub)) {
    await sub.unsubscribe().catch(() => {});
    sub = null;
  }
  if (!sub && !make) return false;
  sub ??= await reg.pushManager.subscribe({ userVisibleOnly: true, applicationServerKey: pushKey() });
  const r = await fetch("/api/push", { method: "PUT", credentials: "same-origin", headers: { "content-type": "application/json" }, body: JSON.stringify(sub.toJSON()) });
  if (!r.ok) throw new Error((await r.json().catch(() => null))?.error ?? tr("The server answered {status}.", { status: r.status }));
  try {
    localStorage.setItem(PUSH_PERSON, String(boot?.person?.id ?? ""));
  } catch {}
  push.on = true;
  return true;
}

/** Ends this device's pushes: in the browser, and on the server while still signed in. */
async function pushOff() {
  try {
    localStorage.removeItem(PUSH_PERSON);
  } catch {}
  const was = push.on;
  push.on = false;
  if (pushWay(native, browserCanPush(), boot?.push?.key) === "native") {
    await Promise.allSettled([native.call("push.unsubscribe", {}), was && fetch("/api/push", { method: "DELETE", credentials: "same-origin" })]);
    return;
  }
  if (!browserCanPush()) return;
  const sub = await navigator.serviceWorker.getRegistration("/").then((r) => r?.pushManager.getSubscription());
  await Promise.allSettled([sub?.unsubscribe(), (was || sub) && fetch("/api/push", { method: "DELETE", credentials: "same-origin" })]);
}

/** On a page of a new session: the browser still has the subscription of the person who turned
 *  notifications on here, so this session gets them again; anyone else's is ended. */
async function resumePush() {
  if (push.on || !boot?.push?.key || !canPush() || Notification.permission !== "granted") return;
  const sub = await navigator.serviceWorker.getRegistration("/").then((r) => r?.pushManager.getSubscription());
  if (!sub) return;
  let mine = false;
  try {
    mine = localStorage.getItem(PUSH_PERSON) === String(boot?.person?.id ?? "");
  } catch {}
  if (mine) await pushOn(false);
  else await sub.unsubscribe();
}

/** Turns this device's notifications on or off from the bell's settings. Asking the browser's
 *  permission comes first, inside the click (Safari allows it nowhere else). */
function togglePush() {
  if (push.busy) return;
  const turnOn = !push.on;
  const asked = turnOn ? Notification.requestPermission() : Promise.resolve("granted");
  push.busy = true;
  inbox.status = "";
  drawInbox();
  asked
    .then((p) => {
      if (p !== "granted") throw new Error(p === "denied" ? tr("Notifications are blocked for this site in your browser's settings.") : tr("Notifications stay off on this device."));
      return turnOn ? pushOn(true) : pushOff();
    })
    .catch((e) => {
      push.on = !turnOn && push.on;
      inbox.status = e?.message ?? tr("Could not change that. Try again.");
    })
    .finally(() => {
      push.busy = false;
      drawInbox();
    });
}

/** Closes what this device shows for notifications read in the bar (one, or all). */
function closeShown(id) {
  navigator.serviceWorker
    ?.getRegistration("/")
    .then((r) => r?.getNotifications(id ? { tag: id } : undefined))
    .then((list) => list?.forEach((n) => n.close()))
    .catch(() => {});
}

/** The bell's settings: whether this device gets notifications, and how to turn them on or off. */
function deviceRow() {
  if (!boot?.push?.key) return null;
  const row = (text, action) =>
    el("div", { class: "kind device" }, el("span", { class: "what" }, el("span", { class: "dlabel", text }), action?.hint ? el("small", { text: action.hint }) : null), action?.button ?? null);
  if (!canPush())
    return row(tr("Notifications on this device"), {
      hint: isApple() ? tr("Add Ferrum to your Home Screen (Share, then Add to Home Screen), open it from there, and turn them on.") : tr("This browser cannot show notifications from Ferrum."),
    });
  if (Notification.permission === "denied") return row(tr("Notifications on this device"), { hint: tr("Blocked for this site in your browser's settings.") });
  const button = el("button", { type: "button", class: push.on ? "ghost" : "primary", disabled: push.busy, onclick: () => togglePush() }, push.busy ? tr("Working…") : push.on ? tr("Turn off") : tr("Turn on"));
  return row(tr("Notifications on this device"), { hint: push.on ? tr("On: kinds set to On my devices pop up here.") : tr("Off: nothing pops up on this device."), button });
}

const answer = (r) => (r?.ok ? r.json() : (r?.status === 401 && toLogin(), null));

async function countInbox() {
  const body = await fetch("/api/notifications?limit=0", { credentials: "same-origin" }).then(answer).catch(() => null);
  if (body) setUnread(body.unread, false);
}

async function loadInbox() {
  const body = await fetch("/api/notifications?limit=50", { credentials: "same-origin" }).then(answer).catch(() => null);
  inbox.failed = !body;
  if (body) {
    inbox.items = Array.isArray(body.notifications) ? body.notifications : [];
    setUnread(body.unread, false);
  }
  drawInbox();
}

/** "5 min ago", "yesterday", "12 Oct". */
function ago(iso) {
  const t = Date.parse(iso);
  if (!Number.isFinite(t)) return "";
  const s = (t - Date.now()) / 1000;
  const a = Math.abs(s);
  const lang = boot?.locale?.language ?? "en";
  const rtf = new Intl.RelativeTimeFormat(lang, { numeric: "auto", style: "short" });
  if (a < 60) return tr("just now");
  if (a < 3600) return rtf.format(Math.round(s / 60), "minute");
  if (a < 86400) return rtf.format(Math.round(s / 3600), "hour");
  if (a < 7 * 86400) return rtf.format(Math.round(s / 86400), "day");
  return new Date(t).toLocaleDateString(lang, { day: "numeric", month: "short" });
}

const noteUrl = (n) => (n.entity && n.record_id ? `/open/${encodeURIComponent(n.entity)}/${encodeURIComponent(n.record_id)}` : null);

function openNote(n) {
  const url = noteUrl(n);
  if (!n.read_at) {
    n.read_at = new Date().toISOString();
    setUnread(inbox.unread - 1, true);
    closeShown(n.id);
    // keepalive: the request outlives the page it is leaving.
    fetch(`/api/notifications/${encodeURIComponent(n.id)}/read`, { method: "POST", credentials: "same-origin", keepalive: true }).catch(() => {});
  }
  if (url) {
    bar()?.closePanels(false);
    navigate(url);
  } else drawInbox();
}

async function readAll() {
  const r = await fetch("/api/notifications/read-all", { method: "POST", credentials: "same-origin" }).catch(() => null);
  if (!r?.ok) {
    inbox.status = tr("Could not mark them read. Try again.");
    return drawInbox();
  }
  for (const n of inbox.items ?? []) n.read_at ??= new Date().toISOString();
  inbox.status = "";
  setUnread(0, true);
  closeShown(null);
  drawInbox();
}

async function loadKinds() {
  inbox.types = null;
  drawInbox();
  inbox.types = (await fetch("/api/notifications/types", { credentials: "same-origin" }).then(answer).catch(() => null)) ?? { failed: true };
  drawInbox();
}

async function chooseChannel(kind, select) {
  const before = kind.channel;
  kind.channel = select.value;
  select.disabled = true;
  const body = JSON.stringify({ kind: kind.kind, channel: kind.channel === kind.default ? null : kind.channel });
  const r = await fetch("/api/notifications/preferences", { method: "PUT", credentials: "same-origin", headers: { "content-type": "application/json" }, body }).catch(() => null);
  select.disabled = false;
  inbox.status = r?.ok ? (kind.channel === "push" && !push.on ? tr("Turn on notifications on this device to get these here.") : "") : tr("Could not save that. Try again.");
  if (!r?.ok) {
    kind.channel = before;
    select.value = before;
  }
  bar()?.inboxPanel?.querySelector(".istatus")?.replaceChildren(inbox.status);
}

function drawInbox() {
  const p = bar()?.inboxPanel;
  if (!p || p.hidden) return;
  const focused = p.contains(p.getRootNode().activeElement);
  const status = el("p", { class: "istatus", role: "status", text: inbox.status });
  if (inbox.view === "settings") {
    const t = inbox.types;
    const kinds = el("div", { class: "kinds" });
    if (!t) kinds.append(el("p", { class: "rhint", text: tr("Loading…") }));
    else if (t.failed) kinds.append(el("p", { class: "rhint", text: tr("Could not load your choices.") }));
    else {
      if (!t.email) kinds.append(el("p", { class: "inote", text: tr("This server sends no email, so notifications stay in Ferrum.") }));
      const device = t.push ? deviceRow() : null;
      if (device) kinds.append(device);
      let group;
      for (const k of t.types ?? []) {
        if ((k.app ?? "") !== group) kinds.append(el("p", { class: "rgroup", text: k.app ?? tr("All apps") }));
        group = k.app ?? "";
        const id = `ferrum-kind-${String(k.kind).replace(/[^a-z0-9_-]/gi, "-")}`;
        const select = el("select", { id, "aria-describedby": `${id}-hint` });
        for (const c of t.channels ?? []) {
          const mail = c === "email" || c === "digest";
          select.append(el("option", { value: c, disabled: (mail && !t.email) || (c === "push" && !t.push), text: CHANNEL_LABELS[c] ?? c }));
        }
        select.value = k.channel;
        const hint = el("small", { id: `${id}-hint` });
        const showDefault = () => (hint.textContent = k.channel === k.default ? "" : tr("Default: {channel}", { channel: CHANNEL_LABELS[k.default] ?? k.default }));
        showDefault();
        select.addEventListener("change", () => chooseChannel(k, select).then(showDefault));
        kinds.append(el("div", { class: "kind" }, el("span", { class: "what" }, el("label", { for: id, text: k.label }), hint), select));
      }
    }
    const back = el("button", { type: "button", class: "ghost", "aria-label": tr("Back to notifications"), title: tr("Back"), onclick: () => ((inbox.view = "list"), (inbox.status = ""), loadInbox()) }, icon("chevron-left", 16));
    p.replaceChildren(el("div", { class: "ihead" }, back, el("h2", { text: tr("How notifications reach you") })), status, kinds);
    if (focused) back.focus();
    return;
  }
  const allRead = el("button", { type: "button", class: "ghost", title: tr("Mark all as read"), "aria-label": tr("Mark all as read"), disabled: !inbox.unread, onclick: () => readAll() }, icon("check-check", 16));
  const settings = el("button", { type: "button", class: "ghost", title: tr("Notification settings"), "aria-label": tr("Notification settings"), onclick: () => ((inbox.view = "settings"), (inbox.status = ""), loadKinds()) }, icon("settings", 16));
  const list = el("ul", { class: "ilist", "aria-label": tr("Notifications") });
  if (!inbox.items)
    list.append(
      el("li", { class: "rhint" }, inbox.failed ? el("span", {}, tr("Could not load your notifications. "), el("button", { type: "button", class: "link", text: tr("Try again"), onclick: () => loadInbox() })) : tr("Loading…")),
    );
  else if (!inbox.items.length)
    list.append(el("li", { class: "caught" }, icon("circle-check", 20), el("strong", { text: tr("You're all caught up") }), el("small", { text: tr("Mentions, assignments and changes to what you follow show up here.") })));
  for (const n of inbox.items ?? []) {
    const url = noteUrl(n);
    list.append(
      el(
        "li",
        {},
        el(
          url ? "a" : "button",
          { class: n.read_at ? "note" : "note unread", href: url, type: url ? null : "button", onclick: (e) => (e.preventDefault(), openNote(n)) },
          el("span", { class: "dot", "aria-hidden": "true" }),
          el(
            "span",
            { class: "text" },
            el("strong", {}, n.read_at ? null : el("span", { class: "vh", text: "Unread: " }), String(n.title ?? "")),
            n.body ? el("small", { class: "body", text: String(n.body) }) : null,
            el("small", { class: "when", text: ago(n.created_at) }),
          ),
        ),
      ),
    );
  }
  p.replaceChildren(el("div", { class: "ihead" }, el("h2", { text: tr("Notifications") }), allRead, settings), status, list);
  if (focused) (p.querySelector(".note") ?? settings).focus();
}

class FerrumBar extends HTMLElement {
  connectedCallback() {
    if (this.shadowRoot) return;
    if (hostKind === "frame") {
      this.hidden = true;
      document.documentElement.style.setProperty("--ferrum-bar-height", "0px");
      return;
    }
    if (boot?.app?.compact || hostKind === "companion") this.setAttribute("compact", "");
    const root = this.attachShadow({ mode: "open" });
    const style = document.createElement("style");
    style.textContent = CSS;
    const person = boot?.person ?? {};
    this.titleEl = el("span", { class: "title", "aria-live": "polite", text: boot?.app ? appTitle : "" });
    this.crumbsEl = el("span", { class: "crumbs" });
    this.indicators = el("span", { class: "indicators" });
    this.tileEl = el("span");
    this.launchBtn = el("button", { class: "launch", type: "button", "aria-label": tr("Apps"), title: tr("Apps"), "aria-haspopup": "dialog", "aria-expanded": "false", onclick: () => this.toggleLauncher() }, icon("layout-grid", 16));
    this.meBtn = el("button", {
      class: "me",
      type: "button",
      "aria-label": tr("Account: {name}", { name: person.name ?? "" }),
      title: person.name ?? "",
      "aria-haspopup": "menu",
      "aria-expanded": "false",
      text: initials(person.name),
      onclick: () => this.toggleMenu(),
    });
    const mac = /Mac|iPhone|iPad/.test(navigator.platform ?? "");
    this.searchBtn = el(
      "button",
      { class: "search", type: "button", "aria-label": tr("Search"), title: tr("Search ({keys})", { keys: mac ? "⌘K" : "Ctrl+K" }), "aria-haspopup": "dialog", "aria-expanded": "false", onclick: () => this.toggleSearch() },
      icon("search", 16),
      el("span", { class: "search-label", text: tr("Search") }),
      el("kbd", { text: mac ? "⌘K" : tr("Ctrl K") }),
    );
    // The bell, for people signed in (not on a public page).
    this.bellBtn =
      person.id && hostKind !== "public"
        ? el("button", { class: "bell", type: "button", "aria-label": tr("Notifications"), title: tr("Notifications"), "aria-haspopup": "dialog", "aria-expanded": "false", onclick: () => this.toggleInbox() }, icon("bell", 16))
        : null;
    const appRoute = boot?.app?.routes?.[boot?.app?.entry] ?? "/";
    const bar = el(
      "div",
      { class: "bar", role: "banner" },
      el("a", { class: "skip", href: "#main", text: tr("Skip to content"), onclick: (e) => this.skip(e) }),
      this.launchBtn,
      // The address's own name beside the workspace's (docs/operations.md, "Addresses of a workspace"): "Acme · Sales".
      el("a", { class: "home", href: "/", title: tr("Home") }, boot?.workspace?.name ?? tr("Home"), boot?.host?.label ? el("span", { class: "addr", text: ` · ${boot.host.label}` }) : null),
      // A page of no app (a status page) shows the workspace alone.
      boot?.app ? el("span", { class: "sep", "aria-hidden": "true", text: "/" }) : null,
      (this.appLink = el("a", { class: "app", href: appRoute, hidden: !boot?.app }, this.tileEl, this.titleEl)),
      this.crumbsEl,
      el("span", { class: "spacer" }),
      this.searchBtn,
      el("span", { class: "spacer" }),
      this.indicators,
      (this.tools = el("span", { class: "tools" })),
      this.bellBtn,
      this.meBtn,
    );
    this.launcher = el("div", { class: "panel launcher", role: "dialog", "aria-label": tr("Apps"), hidden: true });
    this.menu = el("div", { class: "panel menu", role: "menu", "aria-label": tr("Account"), hidden: true });
    this.createMenu = el("div", { class: "panel menu create", role: "menu", "aria-label": tr("Create"), hidden: true });
    this.tray = el("div", { class: "panel tray", role: "dialog", "aria-label": tr("Uploads"), hidden: true });
    this.searchPanel = el("div", { class: "panel searchbox", role: "dialog", "aria-label": tr("Search"), hidden: true });
    this.inboxPanel = el("div", { class: "panel inbox", role: "dialog", "aria-label": tr("Notifications"), hidden: true });
    this.side = el("aside", { class: "side", "aria-label": tr("Side panel"), hidden: true });
    this.noticeEl = el("div", { class: "notice", role: "status", hidden: true });
    root.append(style, bar, this.launcher, this.menu, this.createMenu, this.tray, this.searchPanel, this.inboxPanel, this.side, this.noticeEl);
    if (boot?.sandbox) bar.after(this.sandboxStrip());
    this.below = el("div", { class: "below" });
    root.append(this.below);
    if (person.actor) this.below.append(el("div", { class: "banner", role: "note", text: tr("You are acting as {name}. Everything you do is recorded with both names.", { name: person.name }) }));
    if (boot?.host?.leaving && person.id) this.below.append(this.leavingNotice(boot.host.leaving));
    document.addEventListener("keydown", (e) => {
      if (e.key === "Escape") this.closePanels(true);
    });
    // A menu is walked with the arrow keys; focus scrolls the row into view when the menu scrolls.
    for (const menu of [this.menu, this.createMenu])
      menu.addEventListener("keydown", (e) => {
        const to = { ArrowDown: 1, ArrowUp: -1, Home: "first", End: "last" }[e.key];
        const at0 = root.activeElement;
        const typing = at0?.tagName === "INPUT";
        // The filter field (the Create menu's first stop) keeps Home and End for its text.
        if (to === undefined || (typing && (to === "first" || to === "last"))) return;
        const rows = [...menu.querySelectorAll("input, a:not([hidden]), button")];
        if (!rows.length) return;
        e.preventDefault();
        const at = rows.indexOf(at0);
        if (typing && to === -1) return;
        rows[to === "first" ? 0 : to === "last" ? rows.length - 1 : (at + to + rows.length) % rows.length].focus();
      });
    document.addEventListener("pointerdown", (e) => {
      if (!e.composedPath().includes(this)) this.closePanels(false);
    });
    events.addEventListener("shell", () => {
      if (!this.launcher.hidden) this.drawLauncher();
      this.drawTools();
    });
    this.drawTools();
    if (this.bellBtn) {
      (window.requestIdleCallback ?? ((f) => setTimeout(f, 1200)))(() => {
        countInbox();
        if (hostKind === "page") resumePush().catch(() => {});
      });
      // A new one: counted, listed if the bell is open; one that asks for the person, said.
      subscribe(
        ["notification"],
        (d) => {
          setUnread(inbox.unread + 1, false);
          inbox.items = null;
          if (!this.inboxPanel.hidden && inbox.view === "list") loadInbox();
          const n = d.notification ?? {};
          if (["mention", "assignment"].includes(n.kind) && this.inboxPanel.hidden) {
            const url = noteUrl(n);
            this.notice(String(n.title ?? tr("New notification")), url ? [[tr("Open"), () => (this.hideNotice(), openNote(n))]] : []);
            this.noticeFrom = "inbox";
            clearTimeout(this.noticeTimer);
            this.noticeTimer = setTimeout(() => this.hideNotice(), 8000);
          }
        },
        { resync: () => countInbox() },
      );
    }
    // The launcher's data, early but not in the way; at once when a side panel was open in this tab.
    if (rememberedPanel()) loadShell().then(() => (rememberedPanel() && !openPanel ? openSidepanel(rememberedPanel()) : null));
    else (window.requestIdleCallback ?? ((f) => setTimeout(f, 1500)))(() => loadShell());
  }

  /** A sandbox says so on every page (docs/operations.md, "A sandbox of a workspace"): a strip in the bar's height,
   *  which grows by it before the page below is drawn, and the page's title. Not dismissible. */
  sandboxStrip() {
    const sb = boot.sandbox;
    this.setAttribute("sandbox", "");
    const sheet = document.createElement("style");
    sheet.textContent = "@media screen { :root { --ferrum-bar-height: 72px; } ferrum-bar[compact] { --ferrum-bar-height: 64px; } }";
    document.head.append(sheet);
    const lang = boot?.locale?.language ?? undefined;
    const until = /^\d{4}-\d{2}-\d{2}$/.test(sb.until ?? "") ? new Date(`${sb.until}T00:00:00`).toLocaleDateString(lang, { day: "numeric", month: "long", year: "numeric" }) : String(sb.until ?? "");
    const text = tr("a copy of {name}. Nothing sent from here leaves the system. It is deleted after {until}.", { name: sb.name || sb.of || "", until });
    const mark = `${tr("Sandbox")} · `;
    const title = document.querySelector("title") ?? document.head.appendChild(document.createElement("title"));
    const keep = () => {
      if (!document.title.startsWith(mark)) document.title = titleMarked(document.title, mark);
    };
    keep();
    // An app (or the shell) that sets its own title gets the mark back at once.
    new MutationObserver(keep).observe(title, { childList: true, characterData: true, subtree: true });
    return el("div", { class: "strip", role: "note", title: text }, el("strong", { text: `${tr("Sandbox")}:` }), el("span", { text }));
  }

  /** An address in its leaving period (docs/operations.md, "Changing or removing an address"): on every page, until
   *  the person hides it there; what this device still holds for the address, and the same page at the new one. */
  leavingNotice(leaving) {
    const lang = boot?.locale?.language ?? undefined;
    let until = "";
    try {
      until = new Date(leaving.until).toLocaleString(lang, { dateStyle: "long", timeStyle: "short", timeZone: boot?.locale?.display_timezone || undefined });
    } catch {
      until = new Date(leaving.until).toLocaleString(lang);
    }
    const to = leaving.to ? new URL(leaving.to).host : null;
    const said = [
      to ? tr("This address is moving to {to}. It stops working here on {until}.", { to, until }) : tr("This address stops working on {until}.", { until }),
      tr("If you worked offline on this device, open each app once so it can send your work."),
    ].join(" ");
    // A live region filled after it is in the page: read out once, when the page opens.
    const message = el("p", { role: "status" });
    setTimeout(() => (message.textContent = said), 300);
    this.leavingUploads = el("p", { class: "lup" });
    const hide = el("button", { type: "button", "aria-label": tr("Hide this notice on this page"), title: tr("Hide"), onclick: () => (box.remove(), this.launchBtn.focus()) }, icon("x", 16));
    const open = leaving.to ? el("a", { class: "btn", href: movedUrl(leaving.to, location) }, icon("external-link", 14), el("span", { text: tr("Open this page at the new address") })) : null;
    const box = el("div", { class: "leaving", role: "region", "aria-label": tr("This address is changing") }, el("div", { class: "ltext" }, message, this.leavingUploads), el("div", { class: "acts" }, open, hide));
    queueMicrotask(() => drawUploads());
    return box;
  }

  skip(e) {
    e.preventDefault();
    const main = document.getElementById("main") ?? document.querySelector("main, [role=main]");
    if (main) {
      if (!main.hasAttribute("tabindex")) main.setAttribute("tabindex", "-1");
      main.focus();
    }
  }

  closePanels(restoreFocus) {
    const wasOpen = !this.launcher.hidden ? this.launchBtn : !this.menu.hidden ? this.meBtn : !this.createMenu.hidden ? this.createBtn : !this.inboxPanel.hidden ? this.bellBtn : null;
    this.launcher.hidden = true;
    this.menu.hidden = true;
    this.createMenu.hidden = true;
    this.tray.hidden = true;
    this.inboxPanel.hidden = true;
    this.bellBtn?.setAttribute("aria-expanded", "false");
    if (!this.searchPanel.hidden) {
      this.searchPanel.hidden = true;
      finder.ctl?.abort();
      if (restoreFocus) this.searchBtn.focus();
    }
    this.searchBtn.setAttribute("aria-expanded", "false");
    this.launchBtn.setAttribute("aria-expanded", "false");
    this.meBtn.setAttribute("aria-expanded", "false");
    this.createBtn?.setAttribute("aria-expanded", "false");
    if (restoreFocus && wasOpen) wasOpen.focus();
  }

  /** The page's app in the bar: its tile, linking to where it starts (Mail's, once Comms shows Mail). */
  drawApp() {
    const own = boot?.app ? ownEntry() : null;
    this.tileEl?.replaceChildren(...(own ? [tile(own, true)] : []));
    if (own && this.appLink) this.appLink.href = own.url;
  }

  /** The page's app, the Create menu and the side panels' buttons, from the launcher's data. */
  drawTools() {
    if (!this.tools) return;
    this.drawApp();
    const create = shellData?.create ?? [];
    // Panels that need something to show (a file's comments) open from apps, not from the bar.
    const panels = (shellData?.sidepanels ?? []).filter((p) => !p.contextual);
    const apps = shellData?.apps ?? [];
    const panelEntry = (p) => apps.find((a) => a.app === p.app && a.id === p.id) ?? apps.find((a) => a.app === p.app);
    this.createBtn = create.length
      ? el("button", { type: "button", "aria-label": tr("Create"), "aria-haspopup": "menu", "aria-expanded": "false", title: tr("Create"), onclick: () => this.toggleCreate() }, icon("plus", 16))
      : null;
    const open = sidepanelOpen();
    this.tools.replaceChildren(
      ...[this.createBtn].filter(Boolean),
      ...panels.map((p) =>
        el(
          "button",
          {
            type: "button",
            "aria-pressed": open === p.id ? "true" : "false",
            "aria-label": p.title,
            title: p.title,
            "data-panel": p.id,
            onclick: () => (sidepanelOpen() === p.id ? closeSidepanel() : openSidepanel(p.id)),
          },
          icon(p.icon, 16) ?? icon(panelEntry(p)?.icon, 16) ?? document.createTextNode((p.title ?? "?").slice(0, 1).toUpperCase()),
        ),
      ),
    );
  }

  toggleInbox() {
    const open = this.inboxPanel.hidden;
    this.closePanels(false);
    if (!open || !this.bellBtn) return;
    if (this.noticeFrom === "inbox") this.hideNotice();
    this.inboxPanel.hidden = false;
    this.bellBtn.setAttribute("aria-expanded", "true");
    inbox.view = "list";
    inbox.status = "";
    drawInbox();
    this.inboxPanel.querySelector("button")?.focus();
    loadInbox();
  }

  /** The bell's count: a dot with the number (99+), and said with the button's name. */
  drawBell() {
    if (!this.bellBtn) return;
    const n = inbox.unread;
    this.bellBtn.querySelector(".badge")?.remove();
    if (n) this.bellBtn.append(el("span", { class: "badge", "aria-hidden": "true", text: n > 99 ? "99+" : String(n) }));
    const label = n ? tr("Notifications, {n} unread", { n }) : tr("Notifications");
    this.bellBtn.setAttribute("aria-label", label);
    this.bellBtn.title = label;
  }

  toggleSearch() {
    const open = this.searchPanel.hidden;
    this.closePanels(false);
    if (open) openFinder(this);
  }

  toggleCreate() {
    const open = this.createMenu.hidden;
    this.closePanels(false);
    if (!open || !this.createBtn) return;
    const entryOf = (app) => (shellData?.apps ?? []).find((a) => a.app === app);
    // Grouped by app, in the order the server gave them: the app's tile and name once, then its rows.
    const all = shellData?.create ?? [];
    const groups = new Map();
    for (const c of all) groups.set(c.app, [...(groups.get(c.app) ?? []), c]);
    const fold = (t) => String(t ?? "").normalize("NFD").replace(/\p{M}/gu, "").toLowerCase();
    const blocks = [...groups].map(([app, items]) => {
      const entry = entryOf(app) ?? { title: items[0].label };
      const name = entry.title ?? app;
      const links = items.map((c) => el("a", { role: "menuitem", href: c.url, "data-k": fold(`${c.label} ${name}`), onclick: (e) => (e.preventDefault(), navigate(c.url)) }, el("span", { text: c.label })));
      return el("div", { role: "group", "aria-label": name }, el("div", { class: "mgroup", "aria-hidden": "true" }, tile(entry, true), el("span", { text: name })), ...links);
    });
    // Past a dozen rows, a field narrows them by item or app name.
    let field = null;
    const none = el("p", { class: "rhint", text: tr("Nothing matches"), hidden: true });
    if (all.length > 12) {
      const input = el("input", { type: "search", placeholder: tr("Filter"), "aria-label": tr("Filter"), autocomplete: "off" });
      const rows = () => this.createMenu.querySelectorAll("a:not([hidden])");
      input.addEventListener("input", () => {
        const words = fold(input.value).split(/\s+/).filter(Boolean);
        for (const g of blocks) {
          let any = false;
          for (const a of g.querySelectorAll("a")) {
            const hit = words.every((w) => a.dataset.k.includes(w));
            a.hidden = !hit;
            any ||= hit;
          }
          g.hidden = !any;
        }
        none.hidden = rows().length > 0;
        this.createMenu.scrollTop = 0;
      });
      input.addEventListener("keydown", (e) => {
        if (e.key === "Escape" && input.value) {
          e.stopPropagation();
          input.value = "";
          input.dispatchEvent(new Event("input"));
        } else if (e.key === "Enter" && rows().length === 1) {
          e.preventDefault();
          rows()[0].click();
        }
      });
      field = el("div", { class: "find cfind" }, icon("search", 16), input);
    }
    this.createMenu.replaceChildren(...[field, ...blocks, none].filter(Boolean));
    this.createMenu.hidden = false;
    this.createBtn.setAttribute("aria-expanded", "true");
    (this.createMenu.querySelector("input") ?? this.createMenu.querySelector("a"))?.focus();
  }

  async toggleLauncher() {
    const open = this.launcher.hidden;
    this.closePanels(false);
    if (!open) return;
    this.launcher.hidden = false;
    this.launchBtn.setAttribute("aria-expanded", "true");
    this.drawLauncher();
    if (!shellData) await loadShell();
    this.launcher.querySelector("input")?.focus();
  }

  drawLauncher() {
    const search = el("input", { type: "search", placeholder: tr("Find an app"), "aria-label": tr("Find an app") });
    const grid = el("div", { class: "apps", role: "list" });
    const draw = () => {
      const q = search.value.trim().toLowerCase();
      const found = listedApps().filter((a) => !q || `${a.title} ${a.description ?? ""}`.toLowerCase().includes(q));
      // Apps on their own first, then each family under its name (§11.5), its head first.
      const alone = found.filter((a) => !a.family);
      const families = [];
      for (const a of found.filter((a) => a.family)) if (!families.includes(a.family)) families.push(a.family);
      const items = [...alone];
      for (const f of families) {
        const fam = (shellData?.families ?? []).find((x) => x.id === f);
        const members = found.filter((b) => b.family === f).sort((x, y) => Number(x.app !== f) - Number(y.app !== f));
        if (fam && (alone.length || families.length > 1)) items.push({ group: fam.title });
        items.push(...members);
      }
      grid.replaceChildren(
        ...items.map((a) => {
          if (a.group) return el("p", { class: "group", role: "presentation", text: a.group });
          const here = under(a.url);
          const link = el(
            "a",
            { class: "tile-link", href: a.url, role: "listitem", "aria-current": here ? "page" : null, title: a.description ?? null },
            tile(a),
            el("span", { text: a.title }),
          );
          // Pages of this address only: the main address is another site.
          if (sitePath(a.url)) {
            link.addEventListener("pointerenter", () => speculate(a.url), { once: true });
            link.addEventListener("focus", () => speculate(a.url), { once: true });
          }
          return link;
        }),
      );
      if (!found.length) grid.append(el("p", { class: "empty", text: shellData ? (q ? tr("No app matches.") : tr("No apps yet.")) : tr("Loading…") }));
    };
    search.addEventListener("input", draw);
    search.addEventListener("keydown", (e) => {
      if (e.key === "Enter") grid.querySelector("a")?.click();
    });
    draw();
    const foot = el(
      "div",
      { class: "foot" },
      el("a", { href: "/" }, icon("layout-dashboard", 16), el("span", { text: tr("Home") })),
      boot?.person?.admin ? el("a", { href: "/store/" }, icon("shopping-bag", 16), el("span", { text: tr("Get apps") })) : null,
    );
    this.launcher.replaceChildren(el("div", { class: "find" }, icon("search", 16), search), grid, foot);
  }

  toggleMenu() {
    const open = this.menu.hidden;
    this.closePanels(false);
    if (!open) return;
    const person = boot?.person ?? {};
    // The DOM writes a null child as the text "null": only `el` leaves them out.
    this.menu.replaceChildren(...[
      el(
        "div",
        { class: "who" },
        el("span", { class: "me", "aria-hidden": "true", text: initials(person.name) }),
        el("div", {}, el("strong", { text: person.name ?? "" }), el("small", { text: person.email ?? "" }), el("small", { text: boot?.workspace?.name ?? "" })),
      ),
      el("a", { role: "menuitem", href: "/account/" }, icon("user", 16), el("span", { text: tr("Account and devices") })),
      // The help center: what each kind of record is for, in this workspace (the shell's, under /data/).
      el("a", { role: "menuitem", href: "/data/help" }, icon("circle-help", 16), el("span", { text: tr("Help") })),
      // Shapes B and C: the person's other workspaces, at the accounts host (each on a host of its own).
      boot?.api?.accounts ? el("a", { role: "menuitem", href: `${boot.api.accounts}/` }, icon("building-2", 16), el("span", { text: tr("Your workspaces") })) : null,
      el("hr"),
      el("button", { role: "menuitem", type: "button", onclick: () => guardedLeave(signOut) }, icon("log-out", 16), el("span", { text: tr("Sign out") })),
    ].filter(Boolean));
    this.menu.hidden = false;
    this.meBtn.setAttribute("aria-expanded", "true");
    this.menu.querySelector("a, button")?.focus();
  }

  notice(text, actions = []) {
    if (!this.noticeEl) return;
    this.noticeFrom = null;
    this.noticeEl.replaceChildren(el("span", { text }), ...actions.map(([label, run]) => el("button", { type: "button", text: label, onclick: run })));
    this.noticeEl.hidden = false;
  }

  hideNotice() {
    if (this.noticeEl) this.noticeEl.hidden = true;
  }

  setIndicator(key, text, run, iconName) {
    if (!this.indicators) return;
    this.indicators.querySelector(`[data-key="${key}"]`)?.remove();
    if (text) this.indicators.append(el("button", { class: "indicator", "data-key": key, type: "button", onclick: run }, icon(iconName, 14), el("span", { text })));
  }
}

const bar = () => document.querySelector("ferrum-bar");

// ───────────────────────── record cards (§11.6) ─────────────────────────

// Hovering (or focusing) a link to a record — `/open/{Entity}/{id}`, or a records frame's
// `…/e/{Entity}/{id}` — shows its card after a moment: the app's own (`shell.card`) when it serves
// one, else the one the platform derives from metadata. It stays while the pointer is on the link
// or the card, and goes with Escape, scrolling or leaving. Not on touch: a tap opens the record.
const CARD_CSS = `
:host { all: initial; position: fixed; z-index: 2147483001; inset: 0 auto auto 0; pointer-events: none; }
.card { pointer-events: auto; box-sizing: border-box; width: min(340px, calc(100vw - 16px)); padding: 12px 16px; border-radius: var(--ferrum-radius, 8px);
  background: var(--ferrum-surface, #fff); color: var(--ferrum-text, #202329); border: 1px solid var(--ferrum-border, #dee3ea);
  box-shadow: var(--ferrum-shadow, 0 8px 28px rgb(16 24 40 / .14)); font: 13px/18px var(--ferrum-font, system-ui, sans-serif);
  -webkit-font-smoothing: antialiased; animation: in var(--ferrum-duration-overlay, 140ms) ease-out; }
@keyframes in { from { opacity: 0; transform: translateY(3px); } to { opacity: 1; transform: none; } }
@media (prefers-reduced-motion: reduce) { .card { animation: none; } }
.head { display: flex; gap: 12px; align-items: flex-start; }
.glyph { flex: none; display: grid; place-items: center; width: 32px; height: 32px; border-radius: 8px; background: var(--ferrum-primary-soft, #e9eeff);
  color: var(--ferrum-primary, #3157d5); }
.who { display: grid; gap: 2px; min-width: 0; }
.title { font-weight: 600; font-size: 14px; line-height: 20px; overflow-wrap: anywhere; }
.meta { display: flex; flex-wrap: wrap; align-items: center; gap: 6px; color: var(--ferrum-muted, #596273); font-size: 12px; }
.state { padding: 0 8px; border-radius: 999px; background: var(--ferrum-surface-2, #eff1f5); color: var(--ferrum-text, #202329); font-weight: 500; }
dl { display: grid; grid-template-columns: minmax(0, 40%) minmax(0, 1fr); gap: 5px 12px; margin: 10px 0 0; padding-top: 10px;
  border-top: 1px solid var(--ferrum-border, #dee3ea); }
dt { color: var(--ferrum-muted, #596273); overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
dd { margin: 0; min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.foot { margin-top: 10px; color: var(--ferrum-muted, #596273); font-size: 12px; }
.busy { color: var(--ferrum-muted, #596273); }
`;
const RECORD_LINK = [/^\/open\/([A-Z][A-Za-z0-9]{0,79})\/([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\/?$/, /\/e\/([A-Z][A-Za-z0-9]{0,79})\/([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\/?$/];
const cardCache = new Map();
const hover = { link: null, timer: 0, hide: 0, ctl: null, host: null, root: null, touch: false };

/** The record a link opens, or null. */
function recordOf(a) {
  let url;
  try {
    url = new URL(a.href, location.href);
  } catch {
    return null;
  }
  if (url.origin !== location.origin) return null;
  for (const re of RECORD_LINK) {
    const m = url.pathname.match(re);
    if (m) return { entity: m[1], id: m[2] };
  }
  return null;
}

async function cardFor(entity, id, signal) {
  const key = `${entity}/${id}`;
  const hit = cardCache.get(key);
  if (hit && Date.now() - hit.at < 60_000) return hit.card;
  const own = (shellData?.cards ?? []).find((c) => c.entity === entity && typeof c.endpoint === "string" && c.endpoint.startsWith("/api/"));
  const url = own ? `${own.endpoint}?id=${encodeURIComponent(id)}` : `/api/cards/${encodeURIComponent(entity)}/${encodeURIComponent(id)}`;
  const r = await fetch(url, { credentials: "same-origin", headers: { accept: "application/json" }, signal });
  const card = r.ok ? await r.json() : null;
  if (card && typeof card.title === "string") cardCache.set(key, { at: Date.now(), card });
  if (cardCache.size > 200) cardCache.delete(cardCache.keys().next().value);
  return card && typeof card.title === "string" ? card : null;
}

/** A field's value as people read it. */
function shown(f) {
  const v = f?.value;
  const lang = boot?.locale?.language ?? undefined;
  if (v === true || v === false) return v ? tr("Yes") : tr("No");
  if (typeof v === "number" || (typeof v === "string" && /^-?\d+(\.\d+)?$/.test(v) && ["decimal", "currency", "int", "percent"].includes(f.type))) {
    const n = Number(v);
    const text = new Intl.NumberFormat(lang, { maximumFractionDigits: f.type === "int" ? 0 : 2, minimumFractionDigits: f.type === "currency" ? 2 : 0 }).format(n);
    return f.type === "percent" ? `${text}%` : text;
  }
  if (typeof v === "string" && f.type === "date" && /^\d{4}-\d{2}-\d{2}$/.test(v)) return new Date(`${v}T00:00:00`).toLocaleDateString(lang, { day: "numeric", month: "short", year: "numeric" });
  if (typeof v === "string" && f.type === "datetime" && Number.isFinite(Date.parse(v))) return new Date(v).toLocaleString(lang, { dateStyle: "medium", timeStyle: "short" });
  return typeof v === "string" ? v : v == null ? "" : JSON.stringify(v);
}

function cardRoot() {
  if (hover.root?.host.isConnected) return hover.root;
  const host = document.createElement("div");
  host.setAttribute("data-ferrum-card", "");
  host.setAttribute("aria-hidden", "true");
  const root = host.attachShadow({ mode: "open" });
  const style = document.createElement("style");
  style.textContent = CARD_CSS;
  root.append(style);
  host.addEventListener("pointerenter", () => clearTimeout(hover.hide));
  host.addEventListener("pointerleave", () => hideCardSoon());
  document.body.append(host);
  hover.host = host;
  hover.root = root;
  return root;
}

function placeCard(link, el_) {
  const r = link.getBoundingClientRect();
  const w = Math.min(340, innerWidth - 16);
  const left = Math.max(8, Math.min(r.left, innerWidth - w - 8));
  const below = innerHeight - r.bottom > 220 || r.top < 220;
  hover.host.style.transform = `translate(${Math.round(left)}px, ${Math.round(below ? r.bottom + 6 : r.top - 6)}px)`;
  el_.style.transform = below ? "" : "translateY(-100%)";
}

function drawCard(link, card) {
  const root = cardRoot();
  root.querySelector(".card")?.remove();
  const box = el("div", { class: "card" });
  if (!card) box.append(el("span", { class: "busy", text: tr("Loading…") }));
  else {
    const meta = el("div", { class: "meta" }, el("span", { text: [card.kind, card.number].filter((x) => typeof x === "string" && x).join(" · ") }), typeof card.state === "string" && card.state ? el("span", { class: "state", text: card.state }) : null);
    box.append(el("div", { class: "head" }, el("span", { class: "glyph" }, icon(card.icon, 17) ?? icon("file-text", 17)), el("div", { class: "who" }, el("span", { class: "title", text: card.title }), meta)));
    const fields = (Array.isArray(card.fields) ? card.fields : []).filter((f) => f && typeof f.label === "string" && shown(f) !== "").slice(0, 8);
    if (fields.length) box.append(el("dl", {}, ...fields.flatMap((f) => [el("dt", { text: f.label, title: f.label }), el("dd", { text: shown(f), title: shown(f) })])));
    if (typeof card.updated_at === "string" && ago(card.updated_at)) box.append(el("div", { class: "foot", text: tr("Changed {when}", { when: ago(card.updated_at) }) }));
  }
  root.append(box);
  placeCard(link, box);
}

function hideCard() {
  clearTimeout(hover.timer);
  clearTimeout(hover.hide);
  hover.ctl?.abort();
  hover.link = null;
  hover.root?.querySelector(".card")?.remove();
}

function hideCardSoon() {
  clearTimeout(hover.hide);
  hover.hide = setTimeout(hideCard, 250);
}

function showCardFor(link, delay) {
  const rec = recordOf(link);
  if (!rec || link.closest("[data-ferrum-nocard]")) return;
  clearTimeout(hover.hide);
  if (hover.link === link) return;
  hideCard();
  hover.link = link;
  hover.timer = setTimeout(async () => {
    const ctl = new AbortController();
    hover.ctl = ctl;
    const slow = setTimeout(() => hover.link === link && drawCard(link, null), 300);
    const card = await cardFor(rec.entity, rec.id, ctl.signal).catch(() => null);
    clearTimeout(slow);
    if (hover.link !== link || ctl.signal.aborted) return;
    if (card) drawCard(link, card);
    else hideCard();
  }, delay);
}

if (boot?.person && hostKind !== "public") {
  document.addEventListener("pointerdown", (e) => {
    hover.touch = e.pointerType === "touch";
    if (!e.composedPath().includes(hover.host)) hideCard();
  });
  document.addEventListener("pointerover", (e) => {
    if (e.pointerType !== "mouse") return;
    const a = e.target instanceof Element ? e.target.closest("a[href]") : null;
    if (a) showCardFor(a, 450);
  });
  document.addEventListener("pointerout", (e) => {
    const a = e.target instanceof Element ? e.target.closest("a[href]") : null;
    if (a && a === hover.link && !(e.relatedTarget instanceof Node && a.contains(e.relatedTarget))) hideCardSoon();
  });
  document.addEventListener("focusin", (e) => {
    const a = e.target instanceof Element ? e.target.closest("a[href]") : null;
    if (a && !hover.touch) showCardFor(a, 600);
  });
  document.addEventListener("focusout", (e) => {
    if (e.target === hover.link) hideCard();
  });
  document.addEventListener("keydown", (e) => e.key === "Escape" && hideCard());
  addEventListener("scroll", () => hover.link && hideCard(), { capture: true, passive: true });
  addEventListener("pagehide", () => hideCard());
}

// ───────────────────────── moving between apps ─────────────────────────

/** Prerender (Chromium) or prefetch an app's page the person is about to open. */
function speculate(url) {
  if (!url || url.startsWith(location.pathname)) return;
  if (HTMLScriptElement.supports?.("speculationrules")) {
    const s = document.createElement("script");
    s.type = "speculationrules";
    s.textContent = JSON.stringify({ prerender: [{ source: "list", urls: [url] }] });
    document.head.append(s);
  } else {
    document.head.append(el("link", { rel: "prefetch", href: url }));
  }
}

const guards = new Set();
const dirty = () => [...guards].some((g) => {
  try {
    return g();
  } catch {
    return false;
  }
});

// Listening for beforeunload keeps a page out of Firefox's back/forward cache: only while an app
// has a leave guard registered.
const onBeforeUnload = (e) => {
  if (dirty()) e.preventDefault();
};
function watchLeaving() {
  if (guards.size) window.addEventListener("beforeunload", onBeforeUnload);
  else window.removeEventListener("beforeunload", onBeforeUnload);
}

function guardedLeave(go) {
  if (dirty() && !confirm(tr("Leave this page? Changes you made may not be saved."))) return false;
  guards.clear();
  watchLeaving();
  go();
  return true;
}

// When the page goes away for another page of the suite (a link, `navigate`), uploads carry on in
// the next page; only closing the last tab asks first (§12.6).
let leavingInSuite = 0;
document.addEventListener(
  "click",
  (e) => {
    const a = e.composedPath().find((n) => n instanceof HTMLAnchorElement);
    if (a?.href && new URL(a.href, location.href).origin === location.origin && !a.target && !a.download) leavingInSuite = Date.now();
  },
  true,
);

function navigate(target) {
  let url;
  if (typeof target === "string") url = target;
  else if (target?.entity && target?.id) url = `/open/${encodeURIComponent(target.entity)}/${encodeURIComponent(target.id)}${boot?.app?.id ? `?via=${encodeURIComponent(boot.app.id)}` : ""}`;
  else if (target?.path) url = target.path;
  if (!url) throw new TypeError("navigate: a path, a URL or {entity, id}");
  if (inFrame) {
    // A frame asks its host to go there.
    window.parent.postMessage({ type: "ferrum:navigate", url }, location.origin);
    return true;
  }
  return guardedLeave(() => {
    leavingInSuite = Date.now();
    location.assign(url);
  });
}

// ───────────────────────── intents (§11.3) ─────────────────────────

async function handlersFor(action, type) {
  const data = shellData ?? (await loadShell());
  return (data?.intents ?? []).filter((i) => i.action === action && i.type === type);
}

/** The app a person picked for an intent ("always use"), if it still handles it. */
function remembered(action, type, handlers) {
  const app = memory.get(localStorage, `ferrum.intent.${action}.${type}`);
  return handlers.find((h) => h.app === app) ?? null;
}

function appTitle_(app) {
  return (shellData?.apps ?? []).find((a) => a.app === app)?.title ?? app;
}

/** Asks which app should do it when several can; null when the person closes the question. */
function choose(action, type, handlers) {
  return new Promise((resolve) => {
    const dialog = el("dialog", { "data-ferrum-dialog": "" });
    Object.assign(dialog.style, {
      // An app's reset (Tailwind's) takes away the margin browsers centre a dialog with.
      margin: "auto",
      padding: "16px",
      border: "1px solid var(--ferrum-border, #dee3ea)",
      borderRadius: "12px",
      background: "var(--ferrum-surface, #fff)",
      color: "var(--ferrum-text, #202329)",
      boxShadow: "var(--ferrum-shadow)",
      font: "14px/1.4 var(--ferrum-font, system-ui, sans-serif)",
      minWidth: "300px",
    });
    dialog.setAttribute("aria-labelledby", "ferrum-choose-title");
    const always = el("input", { type: "checkbox", id: "ferrum-choose-always" });
    let picked = null;
    const buttons = handlers.map((h) =>
      el(
        "button",
        {
          type: "button",
          style: "display:flex;align-items:center;gap:10px;width:100%;text-align:start;margin:6px 0;padding:8px 10px;border:1px solid var(--ferrum-border,#dee3ea);border-radius:6px;background:transparent;color:inherit;font:inherit;cursor:pointer",
          onclick: () => {
            picked = h;
            dialog.close();
          },
        },
        tile((shellData?.apps ?? []).find((a) => a.app === h.app) ?? { title: appTitle_(h.app) }, true),
        el("span", { text: h.title ? `${appTitle_(h.app)} · ${h.title}` : appTitle_(h.app) }),
      ),
    );
    dialog.append(
      el("h2", { id: "ferrum-choose-title", style: "margin:0 0 8px;font-size:15px", text: tr("Which app should do this?") }),
      ...buttons,
      el("label", { style: "display:flex;gap:6px;align-items:center;margin-top:10px" }, always, el("span", { text: tr("Always use this app") })),
    );
    dialog.addEventListener("close", () => {
      if (picked && always.checked) memory.set(localStorage, `ferrum.intent.${action}.${type}`, picked.app);
      dialog.remove();
      resolve(picked);
    });
    document.body.append(dialog);
    dialog.showModal();
  });
}

function intent({ action, type, data } = {}) {
  return new Promise((resolve, reject) => {
    handlersFor(action, type).then(async (handlers) => {
      if (!handlers.length) {
        const err = new Error(`no app handles ${action} ${type}`);
        err.code = "no_handler";
        reject(err);
        return;
      }
      const h = handlers.length === 1 ? handlers[0] : (remembered(action, type, handlers) ?? (await choose(action, type, handlers)));
      if (!h) {
        resolve({ status: "cancelled" });
        return;
      }
      const id = newId();
      const dialog = el("dialog", { "data-ferrum-dialog": "" });
      Object.assign(dialog.style, {
        margin: "auto",
        width: "min(880px, calc(100vw - 32px))",
        height: "min(640px, calc(100vh - 64px))",
        padding: "0",
        border: "1px solid var(--ferrum-border, #dee3ea)",
        borderRadius: "12px",
        overflow: "hidden",
        background: "var(--ferrum-surface, #fff)",
        boxShadow: "var(--ferrum-shadow)",
      });
      dialog.setAttribute("aria-label", h.title ?? `${action} ${type}`);
      const frame = document.createElement("iframe");
      Object.assign(frame.style, { width: "100%", height: "100%", border: "0", display: "block" });
      frame.title = h.title ?? `${action} ${type}`;
      const sep = h.url.includes("?") ? "&" : "?";
      frame.src = `${h.url}${sep}_intent=${encodeURIComponent(id)}`;
      const channel = new MessageChannel();
      let settled = false;
      const finish = (outcome) => {
        if (settled) return;
        settled = true;
        window.removeEventListener("message", onMessage);
        channel.port1.close();
        if (dialog.open) dialog.close();
        dialog.remove();
        resolve(outcome);
      };
      const onMessage = (e) => {
        if (e.origin !== location.origin || e.source !== frame.contentWindow) return;
        if (e.data?.type === "ferrum:intent-ready" && e.data.id === id) {
          frame.contentWindow.postMessage({ type: "ferrum:intent", id, action, intentType: type, data: data ?? null, from: boot?.app?.id ?? null }, location.origin, [channel.port2]);
        } else if (e.data?.type === "ferrum:navigate" && typeof e.data.url === "string" && e.data.url.startsWith("/")) {
          finish({ status: "cancelled" });
          navigate(e.data.url);
        }
      };
      channel.port1.onmessage = (e) => {
        if (e.data?.done) finish({ status: "done", result: e.data.result ?? null, app: h.app });
        else if (e.data?.cancel) finish({ status: "cancelled" });
      };
      window.addEventListener("message", onMessage);
      dialog.addEventListener("close", () => finish({ status: "cancelled" }));
      dialog.append(frame);
      document.body.append(dialog);
      dialog.showModal();
    }, reject);
  });
}

// The handler's side: a page opened by an intent learns what it was asked and answers once.
let intentPort = null;
const intentRequest =
  inFrame && intentId
    ? new Promise((resolve) => {
        const onMessage = (e) => {
          if (e.origin !== location.origin || e.source !== window.parent || e.data?.type !== "ferrum:intent" || e.data.id !== intentId) return;
          window.removeEventListener("message", onMessage);
          intentPort = e.ports[0] ?? null;
          resolve({ action: e.data.action, type: e.data.intentType, data: e.data.data, from: e.data.from });
        };
        window.addEventListener("message", onMessage);
        window.parent.postMessage({ type: "ferrum:intent-ready", id: intentId }, location.origin);
      })
    : null;

intent.request = () => intentRequest ?? Promise.reject(new Error("this page was not opened for an intent"));
intent.done = (result) => intentPort?.postMessage({ done: true, result: result ?? null });
intent.cancel = () => intentPort?.postMessage({ cancel: true });

async function canIntent(action, type) {
  return (await handlersFor(action, type)).length > 0;
}

// ───────────────────────── companion windows (§12.6) ─────────────────────────

const companions = "BroadcastChannel" in window ? new BroadcastChannel("ferrum-companion") : null;
const companionsSeen = new Map();

function companion({ kind, url, width = 960, height = 640 } = {}) {
  if (!/^[a-z][a-z0-9-]{0,30}$/.test(kind ?? "") || typeof url !== "string" || !url.startsWith("/")) throw new TypeError("companion: {kind, url}");
  const w = window.open(url, `ferrum-companion-${kind}`, `popup,width=${width},height=${height}`);
  if (!w) {
    // Blocked: here instead, with a warning that leaving ends it.
    bar()?.notice("The window was blocked; it opens here instead. Leaving this page will end it.");
    location.assign(url);
    return null;
  }
  w.focus();
  return w;
}

if (companionKind) {
  // This window is a companion: tell every other page it is here, and come forward when asked.
  setInterval(() => companions?.postMessage({ type: "alive", kind: companionKind, title: document.title }), 2000);
  companions?.addEventListener("message", (e) => {
    if (e.data?.type === "focus" && e.data.kind === companionKind) window.focus();
  });
  window.addEventListener("pagehide", () => companions?.postMessage({ type: "gone", kind: companionKind }));
} else {
  companions?.addEventListener("message", (e) => {
    const { type, kind, title } = e.data ?? {};
    if (!kind) return;
    if (type === "alive") companionsSeen.set(kind, Date.now());
    if (type === "gone") companionsSeen.delete(kind);
    bar()?.setIndicator(`companion-${kind}`, companionsSeen.has(kind) ? tr("{title} · Return", { title: title || kind }) : "", () => companions?.postMessage({ type: "focus", kind }), "external-link");
  });
  setInterval(() => {
    for (const [kind, at] of companionsSeen) {
      if (Date.now() - at > 6000) {
        companionsSeen.delete(kind);
        bar()?.setIndicator(`companion-${kind}`, "");
      }
    }
  }, 3000);
}

// ───────────────────────── side panels (§11.4) ─────────────────────────

// One panel at a time, beside the page: another app's page in a same-origin frame (its runtime
// knows it is a panel from `_panel`). It opens again on the next page of this tab, and its page
// restores its own state from the server.
const PANEL_KEY = "ferrum.sidepanel";
const PANEL_MIN = 300;
const PANEL_MAX = 720;
let panelFrame = null;
let panelContext = null;
// The panel open beside this page. Panels from the bar open again on the tab's next page; a
// contextual one (a file's comments) belongs to the page that opened it.
let openPanel = null;

function sidepanelOpen() {
  return openPanel?.id ?? null;
}

function rememberedPanel() {
  return memory.get(sessionStorage, PANEL_KEY)?.id ?? null;
}

function panelWidth() {
  const w = Number(memory.get(localStorage, "ferrum.sidepanel.width"));
  return Math.min(PANEL_MAX, Math.max(PANEL_MIN, Number.isFinite(w) && w > 0 ? w : 380), Math.max(PANEL_MIN, innerWidth - 320));
}

function layoutPanel(open) {
  const root = document.documentElement;
  if (open) {
    root.dataset.ferrumPanel = open;
    root.style.setProperty("--ferrum-panel-width", `${panelWidth()}px`);
  } else {
    delete root.dataset.ferrumPanel;
    root.style.removeProperty("--ferrum-panel-width");
  }
}

async function openSidepanel(id, context) {
  const b = bar();
  if (!b?.side) return false;
  const data = shellData ?? (await loadShell());
  const p = (data?.sidepanels ?? []).find((x) => x.id === id || `${x.app}.${x.id}` === id);
  if (!p) return false;
  // A phone has no room beside the page: the panel's app instead (or the panel's own page).
  if (matchMedia("(max-width: 640px)").matches) {
    const entry = (data?.apps ?? []).find((a) => a.app === p.app);
    return navigate(entry?.url ?? p.url);
  }
  const ctx = context === undefined || context === null ? null : JSON.stringify(context);
  if (openPanel?.id === p.id && openPanel.app === p.app && panelFrame) {
    if (ctx) panelFrame.contentWindow?.postMessage({ type: "ferrum:panel-context", context: JSON.parse(ctx) }, location.origin);
    return true;
  }
  const url = new URL(p.url, location.origin);
  url.searchParams.set("_panel", p.id);
  if (ctx && ctx.length <= 2000) url.searchParams.set("_ctx", ctx);
  openPanel = p;
  if (p.contextual) {
    try {
      sessionStorage.removeItem(PANEL_KEY);
    } catch {}
  } else memory.set(sessionStorage, PANEL_KEY, { id: p.id });
  drawSidepanel(p, url.pathname + url.search);
  return true;
}

function drawSidepanel(p, src) {
  const b = bar();
  panelFrame = el("iframe", { title: p.title, src });
  const entry = (shellData?.apps ?? []).find((a) => a.app === p.app);
  const open = el("button", { type: "button", "aria-label": tr("Open {title}", { title: p.title }), title: tr("Open {title}", { title: p.title }), onclick: () => navigate(entry?.url ?? p.url) }, icon("external-link", 16));
  const close = el("button", { type: "button", "aria-label": tr("Close {title}", { title: p.title }), title: tr("Close"), onclick: () => closeSidepanel() }, icon("x", 16));
  const grip = el("div", { class: "grip", role: "separator", "aria-orientation": "vertical", "aria-label": tr("Resize the side panel"), tabindex: "0" });
  const resize = (w) => {
    const width = Math.round(Math.min(PANEL_MAX, Math.max(PANEL_MIN, w)));
    memory.set(localStorage, "ferrum.sidepanel.width", width);
    document.documentElement.style.setProperty("--ferrum-panel-width", `${width}px`);
  };
  grip.addEventListener("pointerdown", (e) => {
    grip.setPointerCapture(e.pointerId);
    // The frame would swallow the moves while the pointer is over it.
    panelFrame.style.pointerEvents = "none";
    const move = (m) => resize(innerWidth - m.clientX);
    const up = () => {
      panelFrame.style.pointerEvents = "";
      grip.removeEventListener("pointermove", move);
    };
    grip.addEventListener("pointermove", move);
    grip.addEventListener("pointerup", up, { once: true });
    grip.addEventListener("pointercancel", up, { once: true });
  });
  grip.addEventListener("keydown", (e) => {
    if (e.key === "ArrowLeft" || e.key === "ArrowRight") {
      e.preventDefault();
      resize(panelWidth() + (e.key === "ArrowLeft" ? 24 : -24));
    }
  });
  b.side.replaceChildren(grip, el("header", {}, el("strong", { text: p.title }), open, close), panelFrame);
  b.side.hidden = false;
  layoutPanel(p.id);
  b.drawTools();
  events.dispatchEvent(new CustomEvent("sidepanel", { detail: p.id }));
}

function closeSidepanel() {
  const b = bar();
  try {
    sessionStorage.removeItem(PANEL_KEY);
  } catch {}
  openPanel = null;
  panelFrame = null;
  if (b?.side) {
    b.side.hidden = true;
    b.side.replaceChildren();
  }
  layoutPanel(null);
  b?.drawTools();
  events.dispatchEvent(new CustomEvent("sidepanel", { detail: null }));
}

window.addEventListener("message", (e) => {
  if (!panelFrame || e.source !== panelFrame.contentWindow || e.origin !== location.origin) return;
  if (e.data?.type === "ferrum:navigate" && typeof e.data.url === "string" && e.data.url.startsWith("/") && !e.data.url.startsWith("//")) navigate(e.data.url);
  else if (e.data?.type === "ferrum:panel-close") closeSidepanel();
});

if (panelId) {
  try {
    panelContext = JSON.parse(params.get("_ctx") ?? "null");
  } catch {
    panelContext = null;
  }
  window.addEventListener("message", (e) => {
    if (e.source !== window.parent || e.origin !== location.origin || e.data?.type !== "ferrum:panel-context") return;
    panelContext = e.data.context ?? null;
    events.dispatchEvent(new CustomEvent("panel-context", { detail: panelContext }));
  });
}

const sidepanel = Object.freeze({
  /** Opens a side panel (`{id, context}` or an id) beside this page. */
  open: (o) => {
    const { id, context } = typeof o === "string" ? { id: o } : (o ?? {});
    if (inFrame || hostKind !== "page") return Promise.resolve(false);
    return openSidepanel(id, context);
  },
  close: () => (panelId ? window.parent.postMessage({ type: "ferrum:panel-close" }, location.origin) : closeSidepanel()),
  /** The panel open beside this page, or this page's own id when it is a panel. */
  current: () => panelId ?? sidepanelOpen(),
  /** What the panel was opened with (`context`), in the panel's page. */
  context: () => panelContext,
  list: () => loadShell().then((d) => d?.sidepanels ?? []),
});

// ───────────────────────── families (§11.5) ─────────────────────────

/** This app's family: its name and the entries of its members the person may use. */
async function family() {
  const data = shellData ?? (await loadShell());
  const head = (data?.apps ?? []).find((a) => a.app === boot?.app?.id && a.family)?.family;
  const fam = head && (data?.families ?? []).find((f) => f.id === head);
  if (!fam) return null;
  const entries = (data.apps ?? [])
    .filter((a) => a.family === head)
    .sort((x, y) => Number(x.app !== head) - Number(y.app !== head))
    .map((a) => ({ id: a.id, app: a.app, title: a.title, url: a.url, icon: a.icon ?? null, color: a.color ?? null, current: under(a.url) }));
  return { id: fam.id, title: fam.title, entries };
}

// ───────────────────────── uploads that outlive the page (§12.6) ─────────────────────────

// An app hands a file to the runtime with the request that stores it (one of this site's /api/
// addresses). The file waits in IndexedDB until it is sent, so going to another app's page is
// fine: that page's runtime goes on with it. One tab sends each file (a Web Lock per upload); the
// request carries the upload's id as its Idempotency-Key, so a retry never stores a file twice
// where the app honours it. Uploads belong to the person and workspace that started them.
const FINISHED = new Set(["done", "failed", "cancelled"]);
const UPLOAD_PERSIST_MAX = 2 * 1024 ** 3;
const UPLOAD_EXPIRY = 7 * 86400e3;
const UPLOAD_KEEP_DONE = 3600e3;
const UPLOAD_TRIES = 6;
// A connection that stalls neither fails nor finishes: no byte moving for this long while the file
// goes out, or while the answer comes in, is taken for a lost connection (and tried again).
const UPLOAD_STALL = 30e3;
// After the last byte the server stores the file and has it scanned before it answers: the scanner
// alone may take two minutes (SCAN_TIMEOUT, crates/kernel/src/scan.rs), so the answer gets that and
// half a minute more before the connection is taken for lost.
const UPLOAD_ANSWER_WAIT = 150e3;
const offline = () => navigator.onLine === false;
const uploadsChannel = "BroadcastChannel" in window ? new BroadcastChannel("ferrum-uploads") : null;
const uploads = new Map();
const memoryFiles = new Map();
const uploadWaiters = new Map();
const running = new Map();
let uploadsDb = null;

const owner = () => `${boot?.workspace?.id ?? ""}/${boot?.person?.id ?? ""}`;
const mine = (u) => u.owner === owner();

function idb() {
  uploadsDb ??= new Promise((resolve) => {
    let req;
    try {
      req = indexedDB.open("ferrum-uploads", 1);
    } catch {
      resolve(null);
      return;
    }
    req.onupgradeneeded = () => req.result.createObjectStore("items", { keyPath: "id" });
    req.onsuccess = () => resolve(req.result);
    req.onerror = () => resolve(null);
    req.onblocked = () => resolve(null);
  });
  return uploadsDb;
}

async function idbDo(mode, fn) {
  const db = await idb();
  if (!db) return undefined;
  return new Promise((resolve, reject) => {
    let out;
    const tx = db.transaction("items", mode);
    const r = fn(tx.objectStore("items"));
    if (r) r.onsuccess = () => (out = r.result);
    tx.oncomplete = () => resolve(out);
    tx.onerror = tx.onabort = () => reject(tx.error);
  });
}

const idbPut = (item) => idbDo("readwrite", (s) => s.put(item)).catch(() => undefined);
const idbGet = (id) => idbDo("readonly", (s) => s.get(id)).catch(() => undefined);
const idbAll = () => idbDo("readonly", (s) => s.getAll()).then((v) => v ?? [], () => []);
const idbDelete = (id) => idbDo("readwrite", (s) => s.delete(id)).catch(() => undefined);

/** What a page may know of an upload: everything but the file. */
const brief = ({ file: _file, ...rest }) => rest;

function changed(item, local = true) {
  uploads.set(item.id, item);
  if (local) uploadsChannel?.postMessage({ type: "upload", item });
  drawUploads();
  if (item.state === "done" || item.state === "failed" || item.state === "cancelled") {
    events.dispatchEvent(new CustomEvent(`upload-${item.state}`, { detail: item }));
    const w = uploadWaiters.get(item.id);
    if (w) {
      uploadWaiters.delete(item.id);
      if (item.state === "done") w.resolve(item.result);
      else w.reject(Object.assign(new Error(item.error ?? tr("The upload did not finish.")), { code: item.state }));
    }
  } else {
    events.dispatchEvent(new CustomEvent("upload-progress", { detail: item }));
  }
}

async function save(item, patch) {
  const next = { ...item, ...patch, updated: Date.now() };
  // The file stays in the database until the upload is over; a failed one keeps it for Retry
  // (until it is dismissed, or forgotten with the rest after UPLOAD_EXPIRY).
  const rec = await idbGet(item.id);
  if (rec) await idbPut(FINISHED.has(next.state) && next.state !== "failed" ? brief(next) : { ...next, file: rec.file });
  changed(brief(next));
  return next;
}

function failure(status, text) {
  let body = null;
  try {
    body = JSON.parse(text);
  } catch {}
  const message = body?.message ?? (status ? tr("The server refused the file ({status}).", { status }) : tr("Cannot reach the server."));
  return Object.assign(new Error(message), { status, retry: status === 0 || status === 408 || status === 429 || status >= 500, signedOut: status === 401 });
}

const stalled = () => Object.assign(failure(0, ""), { message: tr("The connection stopped responding."), stalled: true });

function send(item, file) {
  return new Promise((resolve, reject) => {
    const x = new XMLHttpRequest();
    x.open(item.method, item.url);
    for (const [k, v] of Object.entries(item.headers ?? {})) x.setRequestHeader(k, v);
    x.setRequestHeader("idempotency-key", item.id);
    x.setRequestHeader("accept", "application/json");
    // The watchdog: armed while bytes go out (each one moving re-arms it), given the server's time
    // once the last has gone, and again while the answer comes in. When it fires the request is
    // stopped and fails as a lost connection, so the bounded retry below takes over.
    let timer = 0;
    let gone = false;
    let sentAll = false;
    const arm = (ms) => {
      clearTimeout(timer);
      timer = setTimeout(() => {
        gone = true;
        x.abort();
      }, ms);
    };
    const settle = () => {
      clearTimeout(timer);
      running.delete(item.id);
      watchUploadLeaving();
    };
    let last = 0;
    x.upload.onprogress = (e) => {
      if (!sentAll) arm(e.lengthComputable && e.loaded >= e.total ? UPLOAD_ANSWER_WAIT : UPLOAD_STALL);
      if (Date.now() - last < 250 && e.loaded < e.total) return;
      last = Date.now();
      changed({ ...uploads.get(item.id), loaded: e.loaded, updated: Date.now() });
    };
    x.upload.onload = () => {
      sentAll = true;
      arm(UPLOAD_ANSWER_WAIT);
    };
    // The answer has begun (headers, then its body): bytes moving again.
    x.onreadystatechange = () => x.readyState >= 2 && arm(UPLOAD_STALL);
    x.onprogress = () => arm(UPLOAD_STALL);
    x.onload = () => {
      settle();
      watchUploadLeaving();
      if (x.status >= 200 && x.status < 300) {
        let result = null;
        try {
          result = x.responseText ? JSON.parse(x.responseText) : null;
        } catch {
          result = x.responseText;
        }
        resolve(result);
      } else reject(failure(x.status, x.responseText));
    };
    x.onerror = () => {
      settle();
      reject(failure(0, ""));
    };
    x.onabort = () => {
      settle();
      reject(gone ? stalled() : Object.assign(new Error("Stopped."), { aborted: true }));
    };
    running.set(item.id, x);
    watchUploadLeaving();
    arm(UPLOAD_STALL);
    x.send(file);
  });
}

async function runUpload(id) {
  let item = (await idbGet(id)) ?? (uploads.get(id) ? { ...uploads.get(id), file: memoryFiles.get(id) } : null);
  // Finished here already (a Stop whose record is still being written): not sent again.
  if (!item || FINISHED.has(item.state) || FINISHED.has(uploads.get(id)?.state) || !mine(item)) return;
  if (item.tracked) {
    // An app's own transfer whose page is gone (its lock is free): it cannot go on without that page.
    await save(brief(item), { state: "failed", kept: false, note: null, error: tr("The upload stopped: the page sending it was closed or left.") });
    return;
  }
  const file = item.file;
  if (Date.now() - item.created > UPLOAD_EXPIRY || !file) {
    await save(brief(item), { state: "failed", error: file ? tr("This upload waited too long and was dropped.") : tr("The file is not here any more: upload it again.") });
    return;
  }
  // Offline, it waits for the connection (the `online` event sends it) without using up a try.
  if (offline()) {
    if (item.error !== WAITING()) await save(brief(item), { state: "queued", error: WAITING() });
    return;
  }
  item = await save(brief(item), { state: "uploading", attempts: (item.attempts ?? 0) + 1, loaded: 0, error: null });
  try {
    const result = await send(item, file);
    memoryFiles.delete(id);
    await save(item, { state: "done", loaded: item.size, result });
  } catch (e) {
    if (e.aborted) {
      // Cancelled here (or this page is going): cancel() has recorded it, or the next page resumes.
      return;
    }
    if (e.signedOut) {
      await save(item, { state: "queued", error: tr("Waiting for you to sign in again.") });
      return;
    }
    if (e.retry && offline()) {
      await save(item, { state: "queued", attempts: item.attempts - 1, error: WAITING() });
      return;
    }
    if (e.retry && item.attempts < UPLOAD_TRIES) {
      await save(item, { state: "queued", error: e.message });
      setTimeout(pumpUploads, Math.min(60e3, 1000 * 2 ** item.attempts));
      return;
    }
    // A file only in this page's memory stays while the page does, so Retry can send it again.
    await save(item, { state: "failed", error: e.message });
  }
}

const WAITING = () => tr("Waiting for the connection to come back.");

let pumping = false;
// The queue in IndexedDB has been read once on this page (before that, nothing can be said of it).
let uploadsRead = false;
async function pumpUploads() {
  if (pumping || hostKind === "public" || !boot?.person) return;
  pumping = true;
  try {
    for (const rec of await idbAll()) {
      if (!mine(rec)) {
        // Someone else's, long forgotten (a shared device): gone.
        if (Date.now() - rec.updated > UPLOAD_EXPIRY) await idbDelete(rec.id);
        continue;
      }
      if (FINISHED.has(rec.state)) {
        if (Date.now() - rec.updated > (rec.state === "done" ? UPLOAD_KEEP_DONE : UPLOAD_EXPIRY)) {
          await idbDelete(rec.id);
          uploads.delete(rec.id);
        } else if (!uploads.has(rec.id)) uploads.set(rec.id, brief(rec));
        continue;
      }
      if (!uploads.has(rec.id)) uploads.set(rec.id, brief(rec));
    }
    for (const u of [...uploads.values()].filter((u) => mine(u) && u.state === "queued")) {
      const go = () => runUpload(u.id);
      if (navigator.locks) await navigator.locks.request(`ferrum-upload:${u.id}`, { ifAvailable: true }, (lock) => (lock ? go() : undefined));
      else await go();
    }
    // Uploads another page left half-sent: their lock is free again (without Web Locks, once
    // nothing has moved for a minute).
    for (const u of [...uploads.values()].filter((u) => mine(u) && u.state === "uploading" && !running.has(u.id))) {
      if (navigator.locks) await navigator.locks.request(`ferrum-upload:${u.id}`, { ifAvailable: true }, (lock) => (lock ? runUpload(u.id) : undefined));
      else if (Date.now() - u.updated > 60e3) await runUpload(u.id);
    }
  } finally {
    pumping = false;
    uploadsRead = true;
    drawUploads();
  }
}

async function startUpload({ file, url, method = "POST", headers = {}, label } = {}) {
  if (!(file instanceof Blob)) throw new TypeError("uploads.start: {file, url}");
  if (typeof url !== "string" || !url.startsWith("/api/") || url.includes("..")) throw new TypeError("uploads.start: url must be one of this site's /api/ addresses");
  if (!["POST", "PUT"].includes(method)) throw new TypeError("uploads.start: method is POST or PUT");
  if (!boot?.person) throw new Error("uploads need a signed-in person");
  const plain = {};
  for (const [k, v] of Object.entries(headers)) if (/^[a-z0-9-]{1,60}$/i.test(k) && typeof v === "string" && !/[\r\n]/.test(v)) plain[k.toLowerCase()] = v;
  const id = newId();
  const item = {
    id,
    owner: owner(),
    app: boot?.app?.id ?? null,
    label: String(label ?? file.name ?? "File").slice(0, 200),
    name: file.name ?? "file",
    size: file.size,
    type: file.type,
    url,
    method,
    headers: plain,
    state: "queued",
    loaded: 0,
    attempts: 0,
    created: Date.now(),
    updated: Date.now(),
    error: null,
    result: null,
  };
  // Kept in the browser until sent, so it survives this page; very large files stay in memory
  // (they then go only while this page lives).
  const kept = file.size <= UPLOAD_PERSIST_MAX && (await idbPut({ ...item, file })) !== undefined;
  if (!kept) memoryFiles.set(id, file);
  const done = new Promise((resolve, reject) => uploadWaiters.set(id, { resolve, reject }));
  done.catch(() => {});
  changed({ ...item, kept });
  pumpUploads();
  return { id, done };
}

// ───── an app's own transfer in the tray ─────
// An app that moves bytes itself (a large file in parts, a version) shows it here like the
// runtime's own: `track({label, size, cancel?, retry?})` gives a handle the app reports through.
// The transfer lives with its page: a Web Lock held while it goes tells the next page (or another
// tab) when that page went, and the row then says the upload stopped. Stop and Retry call the app.
const trackedHere = new Map();
const plainText = (v, max) => String(v ?? "").replace(/[\u0000-\u001f]/g, " ").slice(0, max);

async function trackUpload({ label, size, cancel, retry } = {}) {
  if (typeof label !== "string" || !label.trim()) throw new TypeError("uploads.track: {label, size}");
  if (typeof size !== "number" || !Number.isFinite(size) || size < 0 || size > Number.MAX_SAFE_INTEGER) throw new TypeError("uploads.track: size is a number of bytes");
  if ((cancel !== undefined && typeof cancel !== "function") || (retry !== undefined && typeof retry !== "function")) throw new TypeError("uploads.track: cancel and retry are functions");
  if (!boot?.person) throw new Error("uploads need a signed-in person");
  const id = newId();
  const name = plainText(label, 200);
  let release;
  const here = {
    cancel,
    retry,
    release: () => release?.(),
    item: { id, owner: owner(), app: boot?.app?.id ?? null, label: name, name, size: Math.round(size), tracked: true, stoppable: !!cancel, state: "uploading", loaded: 0, attempts: 1, created: Date.now(), updated: Date.now(), note: null, error: null, result: null },
  };
  trackedHere.set(id, here);
  const going = () => {
    // Its Stop: the `cancel` the app gave (another tab's Stop comes here through the channel).
    running.set(id, { abort: () => here.cancel?.(), tracked: true });
    watchUploadLeaving();
  };
  going();
  navigator.locks?.request(`ferrum-upload:${id}`, () => new Promise((r) => (release = r)));
  await idbPut(here.item);
  changed(here.item);
  here.going = going;
  const live = () => trackedHere.get(id) === here && !FINISHED.has(here.item.state);
  const finish = async (patch) => {
    if (!live()) return;
    running.delete(id);
    watchUploadLeaving();
    here.item = { ...here.item, ...patch, note: null };
    // A failed one the app can send again keeps its lock (and its page's Retry).
    if (patch.state !== "failed" || !retry) {
      trackedHere.delete(id);
      here.release();
    }
    here.item = await save(here.item, {});
  };
  let last = 0;
  return Object.freeze({
    id,
    progress(bytes) {
      if (!live() || typeof bytes !== "number" || !Number.isFinite(bytes)) return;
      here.item = { ...here.item, loaded: Math.max(0, Math.min(here.item.size, Math.round(bytes))), updated: Date.now() };
      if (Date.now() - last < 250 && here.item.loaded < here.item.size) return;
      last = Date.now();
      changed(here.item);
    },
    retrying(message) {
      if (!live()) return;
      here.item = { ...here.item, note: plainText(message || tr("Trying again…"), 300), updated: Date.now() };
      changed(here.item);
    },
    sending() {
      if (!live() || !here.item.note) return;
      here.item = { ...here.item, note: null, updated: Date.now() };
      changed(here.item);
    },
    done: () => finish({ state: "done", loaded: here.item.size }),
    fail: (message) => finish({ state: "failed", error: plainText(message || tr("The upload did not finish."), 300) }),
  });
}

/** Retry of an app's transfer: what the app's `retry` does, reported through the same handle. */
async function retryTracked(id) {
  const here = trackedHere.get(id);
  if (!here?.retry || here.item.state !== "failed") return false;
  here.going();
  here.item = await save(here.item, { state: "uploading", loaded: 0, error: null, note: null, attempts: (here.item.attempts ?? 1) + 1 });
  try {
    here.retry();
  } catch {}
  return true;
}

/** Another tab stopped an app's transfer of this page: the app stops it; that tab records it. */
function stopTrackedHere(id) {
  const here = trackedHere.get(id);
  if (!here) return false;
  here.cancel?.();
  trackedHere.delete(id);
  running.delete(id);
  watchUploadLeaving();
  here.release();
  return true;
}

async function cancelUpload(id) {
  const u = uploads.get(id);
  if (!u || FINISHED.has(u.state)) return;
  if (u.tracked && !u.stoppable) return;
  // Stopped from now on, before the request ends: a pump that looks meanwhile does not send it again.
  uploads.set(id, { ...u, state: "cancelled" });
  if (!stopTrackedHere(id)) running.get(id)?.abort();
  uploadsChannel?.postMessage({ type: "cancel", id });
  memoryFiles.delete(id);
  await save(u, { state: "cancelled", error: null, note: null });
}

async function retryUpload(id) {
  if (uploads.get(id)?.tracked) return retryTracked(id);
  const rec = (await idbGet(id)) ?? (memoryFiles.has(id) && uploads.get(id));
  if (!rec || rec.state !== "failed" || !(rec.file || memoryFiles.has(id))) return false;
  if (rec.file) await idbPut({ ...rec, state: "queued", attempts: 0, created: Date.now(), updated: Date.now(), error: null });
  uploads.set(id, brief({ ...rec, state: "queued", attempts: 0, created: Date.now(), error: null }));
  pumpUploads();
  return true;
}

async function dismissUpload(id) {
  const u = uploads.get(id);
  if (u && !FINISHED.has(u.state)) return;
  uploads.delete(id);
  memoryFiles.delete(id);
  trackedHere.get(id)?.release();
  trackedHere.delete(id);
  await idbDelete(id);
  uploadsChannel?.postMessage({ type: "dismiss", id });
  drawUploads();
}

/** On sign-out: this person's uploads go, with their files. */
async function forgetUploads() {
  for (const u of [...uploads.values()].filter(mine)) {
    running.get(u.id)?.abort();
    uploads.delete(u.id);
    await idbDelete(u.id);
  }
  for (const rec of await idbAll()) if (mine(rec)) await idbDelete(rec.id);
}

uploadsChannel?.addEventListener("message", (e) => {
  const m = e.data ?? {};
  if (m.type === "upload" && m.item?.id && mine(m.item)) changed(m.item, false);
  else if (m.type === "cancel" && !stopTrackedHere(m.id) && running.has(m.id)) running.get(m.id).abort();
  else if (m.type === "dismiss") {
    uploads.delete(m.id);
    drawUploads();
  }
});

const sizeText = (n) => (n >= 1024 ** 3 ? tr("{v1} GB", { v1: (n / 1024 ** 3).toFixed(1) }) : n >= 1024 ** 2 ? tr("{v1} MB", { v1: (n / 1024 ** 2).toFixed(1) }) : tr("{v1} KB", { v1: Math.max(1, Math.round(n / 1024)) }));

/** The bar's upload indicator and its tray. */
function drawUploads() {
  const b = bar();
  // A leaving address: what of this device's uploads is still to send, once the queue has been read.
  if (b?.leavingUploads) {
    const n = stillToSend([...uploads.values()], owner());
    b.leavingUploads.textContent = !uploadsRead ? "" : n === 0 ? tr("Everything from this device has been sent.") : n === 1 ? tr("1 upload still to send.") : tr("{n} uploads still to send.", { n });
  }
  if (!b?.tray) return;
  const list = [...uploads.values()].filter(mine).sort((x, y) => x.created - y.created);
  const active = list.filter((u) => !FINISHED.has(u.state));
  const failed = list.filter((u) => u.state === "failed");
  let text = "";
  if (active.length) {
    const total = active.reduce((n, u) => n + u.size, 0) || 1;
    const sent = active.reduce((n, u) => n + (u.loaded ?? 0), 0);
    text = `${active.length === 1 ? tr("Uploading 1 file") : tr("Uploading {length} files", { length: active.length })} · ${Math.floor((sent / total) * 100)}%`;
  } else if (failed.length) text = failed.length === 1 ? tr("1 upload failed") : tr("{length} uploads failed", { length: failed.length });
  else if (list.some((u) => u.state === "done")) text = tr("Uploads done");
  b.setIndicator("uploads", text, () => toggleTray(), active.length ? "upload" : failed.length ? "circle-alert" : "check");
  if (!b.tray.hidden) fillTray();
}

function toggleTray() {
  const b = bar();
  const open = b.tray.hidden;
  b.closePanels(false);
  if (!open) return;
  fillTray();
  b.tray.hidden = false;
  b.tray.querySelector("button")?.focus();
}

function fillTray() {
  const b = bar();
  const list = [...uploads.values()].filter(mine).sort((x, y) => x.created - y.created);
  const rows = list.map((u) => {
    const state =
      u.state === "done" ? tr("Done") : u.state === "failed" ? tr("Failed") : u.state === "cancelled" ? tr("Stopped") : u.state === "queued" ? (u.error ?? tr("Waiting")) : u.note ? `${tr("{v1} of {v2}", { v1: sizeText(u.loaded ?? 0), v2: sizeText(u.size) })} · ${u.note}` : tr("{v1} of {v2}", { v1: sizeText(u.loaded ?? 0), v2: sizeText(u.size) });
    // An app's transfer: Retry and Stop where its page, here, said what they do.
    const canRetry = u.tracked ? !!trackedHere.get(u.id)?.retry : u.kept !== false || memoryFiles.has(u.id);
    const canStop = !u.tracked || u.stoppable;
    const actions = FINISHED.has(u.state)
      ? [
          u.state === "failed" && canRetry ? el("button", { type: "button", text: tr("Retry"), onclick: () => retryUpload(u.id) }) : null,
          el("button", { type: "button", "aria-label": tr("Dismiss {label}", { label: u.label }), text: tr("Dismiss"), onclick: () => dismissUpload(u.id) }),
        ]
      : [canStop ? el("button", { type: "button", "aria-label": tr("Stop uploading {label}", { label: u.label }), text: tr("Stop"), onclick: () => cancelUpload(u.id) }) : null];
    const mark = u.state === "done" ? ["check", "ok"] : u.state === "failed" ? ["circle-alert", "err"] : u.state === "cancelled" ? ["x", null] : ["upload", null];
    return el(
      "li",
      {},
      el("div", { class: "row" }, el("span", { class: mark[1] ?? "mark" }, icon(mark[0], 15)), el("span", { class: "name", title: u.label, text: u.label }), ...actions.filter(Boolean)),
      FINISHED.has(u.state) ? null : el("progress", { max: String(u.size || 1), value: String(u.loaded ?? 0), "aria-label": tr("{label} sent", { label: u.label }) }),
      el("small", { class: u.state === "failed" ? "err" : null, text: u.state === "failed" && u.error ? `${state}: ${u.error}` : state }),
    );
  });
  const finished = list.filter((u) => FINISHED.has(u.state));
  b.tray.replaceChildren(
    ...[
      el("h2", { text: tr("Uploads") }),
      rows.length ? el("ul", {}, ...rows) : el("p", { class: "empty", text: tr("No uploads.") }),
      finished.length ? el("p", { class: "actions" }, el("button", { type: "button", text: tr("Clear finished"), onclick: () => finished.forEach((u) => dismissUpload(u.id)) })) : null,
    ].filter(Boolean),
  );
}

// The other tabs of this site, so closing one while another can carry on asks nothing.
const tabsChannel = "BroadcastChannel" in window ? new BroadcastChannel("ferrum-tabs") : null;
const tabId = newId();
const otherTabs = new Map();
tabsChannel?.addEventListener("message", (e) => {
  const { type, id } = e.data ?? {};
  if (!id || id === tabId) return;
  if (type === "bye") otherTabs.delete(id);
  else otherTabs.set(id, Date.now());
  if (type === "hello") tabsChannel.postMessage({ type: "here", id: tabId });
});
tabsChannel?.postMessage({ type: "hello", id: tabId });
setInterval(() => tabsChannel?.postMessage({ type: "here", id: tabId }), 10e3);
window.addEventListener("pagehide", (e) => {
  if (!e.persisted) tabsChannel?.postMessage({ type: "bye", id: tabId });
});
window.addEventListener("pageshow", (e) => {
  if (e.persisted) tabsChannel?.postMessage({ type: "hello", id: tabId });
});

// Closing the last tab while a file is being sent asks first; moving to another page does not,
// unless the file is only in this page's memory (too large to keep, or a browser that keeps no
// files, such as Safari's private windows): then it ends with the page, wherever that goes.
// Listened for only while this page sends something: at other times the listener would keep
// pages out of Firefox's back/forward cache.
const onUploadLeave = (e) => {
  if (!running.size) return;
  if ([...running.entries()].some(([id, x]) => x.tracked || memoryFiles.has(id))) return e.preventDefault();
  if (Date.now() - leavingInSuite < 3000) return;
  const others = [...otherTabs.values()].some((t) => Date.now() - t < 25e3);
  if (!others) e.preventDefault();
};
function watchUploadLeaving() {
  if (running.size) window.addEventListener("beforeunload", onUploadLeave);
  else window.removeEventListener("beforeunload", onUploadLeave);
}

const uploadsApi = Object.freeze({
  start: startUpload,
  track: trackUpload,
  cancel: cancelUpload,
  retry: retryUpload,
  dismiss: dismissUpload,
  list: () => [...uploads.values()].filter(mine),
  on: (event, cb) => {
    const f = (e) => cb(e.detail);
    events.addEventListener(`upload-${event}`, f);
    return () => events.removeEventListener(`upload-${event}`, f);
  },
});

if (boot?.person && hostKind !== "public") {
  (window.requestIdleCallback ?? ((f) => setTimeout(f, 800)))(() => pumpUploads());
  window.addEventListener("online", () => pumpUploads());
  document.addEventListener("visibilitychange", () => {
    if (document.visibilityState === "visible") pumpUploads();
  });
}

// ───────────────────────── the live channel (§12.4) ─────────────────────────

let livePort = null;
const liveHandlers = new Set();

function livePortOf() {
  if (livePort) return livePort;
  const url = "/_shell/v1/live-worker.js";
  if ("SharedWorker" in window) {
    const w = new SharedWorker(url, { name: "ferrum-live" });
    livePort = w.port;
    livePort.start();
  } else {
    livePort = new Worker(url, { name: "ferrum-live" });
  }
  livePort.onmessage = (e) => {
    if (e.data?.type === "state" && e.data.state === "signed-out") toLogin();
    for (const h of liveHandlers) h(e.data);
    if (e.data?.type === "state") {
      if (e.data.state === "open") liveWasOpen = true;
      liveState = e.data.state;
    }
  };
  // A page leaving for good says so; a page put in the back/forward cache comes back with pageshow.
  window.addEventListener("pagehide", (e) => {
    if (!e.persisted) livePort?.postMessage({ type: "bye" });
  });
  return livePort;
}

let liveState = "closed";
let liveWasOpen = false;

/** Subscribes to topics; `resync` runs when the channel comes back after a break (changes made
 *  meanwhile were missed: refetch what is on screen). */
function subscribe(topics, onChange, { resync } = {}) {
  const list = (Array.isArray(topics) ? topics : [topics]).filter((t) => typeof t === "string");
  const port = livePortOf();
  const handler = (msg) => {
    if (msg?.type === "state") {
      if (msg.state === "open" && liveState !== "open" && liveWasOpen) resync?.();
      return;
    }
    if (msg?.type !== "message") return;
    const d = msg.data;
    const topics = d.entity ? [d.entity] : d.notification ? ["notification"] : d.push ? ["push", `push:${d.push.kind ?? ""}`] : [];
    if (topics.some((x) => list.includes(x))) onChange(d);
  };
  liveHandlers.add(handler);
  port.postMessage({ type: "subscribe", topics: list });
  return () => {
    liveHandlers.delete(handler);
    port.postMessage({ type: "unsubscribe", topics: list });
  };
}

window.addEventListener("pageshow", (e) => {
  // Back from the back/forward cache: the worker may have forgotten this page.
  if (e.persisted && livePort) livePort.postMessage({ type: "subscribe", topics: [] });
});

// ───────────────────────── start-up and versions (§12.12) ─────────────────────────

let started = false;
const startTimer =
  (hostKind === "page" || hostKind === "public") && boot?.app
    ? setTimeout(() => {
        if (started) return;
        const key = `ferrum.reloaded.${boot.app.release}`;
        if (!sessionStorage.getItem(key)) {
          sessionStorage.setItem(key, "1");
          location.reload();
          return;
        }
        bar()?.notice(tr("{appTitle} did not start.", { appTitle }), [[tr("Reload"), () => location.reload()]]);
      }, START_TIMEOUT)
    : null;

function ready() {
  if (started) return;
  started = true;
  clearTimeout(startTimer);
  // A standard mark: tests and real-user timing read it whenever they look.
  performance.mark?.("ferrum:ready");
  if (boot?.app) sessionStorage.removeItem(`ferrum.reloaded.${boot.app.release}`);
  events.dispatchEvent(new CustomEvent("ready", { detail: { ms: Math.round(performance.now()) } }));
}

let outdated = false;
/** Whether a refused write from an older interface has asked for the version already (S13 P1). */
const uiRefused = { shown: false };
async function checkVersion() {
  if (!boot?.app?.id || outdated || hostKind === "public") return;
  const r = await fetch(`/api/shell/version?app=${encodeURIComponent(boot.app.id)}`, { credentials: "same-origin" }).catch(() => null);
  const v = await r?.json().catch(() => null);
  if (v?.release && v.release !== boot.app.release) {
    outdated = true;
    events.dispatchEvent(new CustomEvent("outdated", { detail: v }));
    bar()?.notice(tr("A new version of {appTitle} is available.", { appTitle }), [[tr("Reload"), () => guardedLeave(() => location.reload())]]);
  }
}

// A file of this release that will not load (removed after an upgrade) means a newer one runs.
window.addEventListener(
  "error",
  (e) => {
    const src = e.target?.src ?? e.target?.href;
    if (typeof src === "string" && src.includes("/_ui/")) checkVersion();
  },
  true,
);
window.addEventListener("unhandledrejection", (e) => {
  if (/dynamically imported module|Importing a module script failed|error loading dynamically imported/i.test(String(e.reason?.message ?? e.reason))) checkVersion();
});
document.addEventListener("visibilitychange", () => {
  if (document.visibilityState === "visible") checkVersion();
});

// A view transition between pages (theme.css) that the browser skips rejects its `ready`; nothing waits on it.
for (const type of ["pageswap", "pagereveal"]) window.addEventListener(type, (e) => e.viewTransition?.ready.catch(() => {}));

window.addEventListener("offline", () => bar()?.setIndicator("offline", tr("Offline"), () => {}));
window.addEventListener("online", () => bar()?.setIndicator("offline", ""));

// ───────────────────────── asking again before sensitive work ─────────────────────────

// The page's own fetch, before the runtime wraps it: the step-up post goes through it, so its 401 (a wrong password)
// never reaches the page's "sign in again" handling and never comes back into the wrapper.
const pageFetch = window.fetch.bind(window);

const STEP_UP_SAYS = {
  wrong: tr("That is not right. Try again."),
  code: tr("Enter the code from your authenticator app."),
  busy: tr("Too many tries. Wait a moment and try again."),
  failed: tr("Could not confirm it is you. Try again."),
  passkey: tr("That passkey was not accepted. Try again."),
  nopasskey: tr("No passkey was used."),
  blocked: tr("The window was blocked. Allow pop-ups for this site, then try again."),
  waiting: tr("Finish signing in again in the window that opened."),
  closed: tr("If you closed the window before signing in again, try again."),
  unfinished: tr("Signing in again did not finish. Try again."),
  confirming: tr("Confirm it is you in the window that opened."),
  closedEarly: tr("If you closed the window before confirming it is you, try again."),
  notConfirmed: tr("Confirming it is you did not finish. Try again."),
};

// A passkey's binary fields travel as base64url (as login.js sends them), and so does the dialog's own value.
const base64url = {
  decode: (s) => Uint8Array.from(atob(s.replace(/-/g, "+").replace(/_/g, "/") + "===".slice((s.length + 3) % 4)), (c) => c.charCodeAt(0)),
  encode: (buf) => btoa(String.fromCharCode(...new Uint8Array(buf))).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, ""),
};

/** Confirms it is you with a passkey on this device (or a phone nearby): the server's challenge for this session and
 *  person, the device's answer posted back. What to say when it did not work, as [`sendProof`] answers. */
async function passkeyStepUp() {
  let offer;
  try {
    const r = await pageFetch("/api/auth/step-up/passkey/options", { method: "POST", credentials: "same-origin", headers: { accept: "application/json" } });
    if (!r.ok) return { ok: false, say: r.status === 429 ? "busy" : "failed" };
    offer = await r.json();
  } catch {
    return { ok: false, say: "failed" };
  }
  let cred;
  try {
    const o = offer.publicKey;
    cred = await navigator.credentials.get({
      publicKey: { ...o, challenge: base64url.decode(o.challenge), allowCredentials: (o.allowCredentials ?? []).map((c) => ({ ...c, id: base64url.decode(c.id) })) },
    });
  } catch (e) {
    return { ok: false, say: e?.name === "NotAllowedError" || e?.name === "AbortError" ? "nopasskey" : "failed" };
  }
  if (!cred) return { ok: false, say: "nopasskey" };
  const a = cred.response;
  const response = {
    clientDataJSON: base64url.encode(a.clientDataJSON),
    authenticatorData: base64url.encode(a.authenticatorData),
    signature: base64url.encode(a.signature),
    userHandle: a.userHandle ? base64url.encode(a.userHandle) : null,
  };
  const credential = { id: cred.id, rawId: base64url.encode(cred.rawId), type: cred.type, response };
  const r = await sendProof(pageFetch, "/api/auth/step-up/passkey", { request: offer.request, credential });
  return r.ok || r.say !== "wrong" ? r : { ok: false, say: "passkey" };
}

/** Starts a way that opens a small window the click opens (the page behind keeps its unsaved work): signing in again
 *  with the identity provider, or a passkey of the person's Ferrum account at the accounts host (`windowWay`). The window
 *  is opened before anything is awaited, while the click still lets a page open one, and is cut off from this page
 *  before it goes anywhere. `wait(dialog, win, way)` is told the value only this dialog, the server and the window's
 *  last page know (the proof must carry it), and the window. What to say meanwhile, as [`sendProof`] says it. */
async function windowStepUp(way, wait) {
  const win = window.open("about:blank", "ferrum-step-up", "popup,width=520,height=680");
  if (!win) return { ok: false, say: "blocked" };
  try {
    win.opener = null;
  } catch {}
  const dialog = base64url.encode(crypto.getRandomValues(new Uint8Array(18)));
  let started = null;
  let status = 0;
  try {
    const r = await pageFetch(way.start, {
      method: "POST",
      credentials: "same-origin",
      headers: { "content-type": "application/json", accept: "application/json" },
      body: JSON.stringify({ dialog }),
    });
    status = r.status;
    if (r.ok) started = await r.json();
  } catch {}
  // Only a web address goes to the window: until then it is this page's own (about:blank), where another kind would run as it.
  if (typeof started?.url !== "string" || !/^https?:\/\//i.test(started.url)) {
    try {
      win.close();
    } catch {}
    return { ok: false, say: status === 429 ? "busy" : "failed" };
  }
  if (win.closed) return { ok: false, say: way.closed };
  win.location.replace(started.url);
  wait(dialog, win, way);
  return { ok: false, say: way.waiting };
}

// The bar's dialogs' look (theme.css `dialog[data-ferrum-dialog]`, the choice of app in `choose`), in a shadow root of
// its own so that no app's styles reach it.
const STEP_UP_CSS = `
:host { all: initial; }
dialog { box-sizing: border-box; width: min(400px, calc(100vw - 32px)); margin: auto; padding: 16px; border: 1px solid var(--ferrum-border, #dee3ea);
  border-radius: var(--ferrum-radius-lg, 12px); background: var(--ferrum-surface, #fff); color: var(--ferrum-text, #202329); box-shadow: var(--ferrum-shadow);
  font: 14px/20px var(--ferrum-font, system-ui, sans-serif); -webkit-font-smoothing: antialiased; }
dialog::backdrop { background: rgb(0 0 0 / 0.45); }
dialog[open] { animation: in var(--ferrum-duration-overlay, 150ms) ease-out; }
@keyframes in { from { opacity: 0; transform: translateY(4px) scale(0.98); } }
@media (prefers-reduced-motion: reduce) { dialog[open] { animation: none; } }
* { box-sizing: border-box; }
h2 { margin: 0 0 4px; font-size: 15px; line-height: 22px; font-weight: 600; }
p { margin: 0 0 12px; color: var(--ferrum-muted, #596273); }
label { display: block; margin: 0 0 4px; font-weight: 500; }
.row { margin: 0 0 12px; }
.or { margin: 0 0 12px; text-align: center; }
input { width: 100%; height: var(--ferrum-control-h, 36px); padding: 0 10px; border: 1px solid var(--ferrum-border-control, #7c899c);
  border-radius: var(--ferrum-radius-sm, 6px); background: var(--ferrum-surface, #fff); color: inherit; font: inherit; }
.error { min-height: 20px; color: var(--ferrum-danger, #c4314b); }
.error:empty { margin: 0; min-height: 0; }
.actions { display: flex; flex-wrap: wrap; justify-content: flex-end; gap: 8px; }
button { height: var(--ferrum-control-h-sm, 32px); padding: 0 12px; border: 1px solid var(--ferrum-border, #dee3ea); border-radius: var(--ferrum-radius-sm, 6px);
  background: transparent; color: inherit; font: inherit; cursor: pointer; }
button:hover { background: var(--ferrum-surface-2, #eff1f5); }
button.primary { border-color: transparent; background: var(--ferrum-primary, #3157d5); color: var(--ferrum-primary-text, #fff); }
button.primary:hover { background: var(--ferrum-primary-hover, #2447b3); }
button.way { width: 100%; height: var(--ferrum-control-h, 36px); }
button[disabled] { opacity: .5; cursor: progress; }
button:focus-visible, input:focus-visible { outline: var(--ferrum-focus-outline, 2px solid #3157d5); outline-offset: 2px; }
@media print { dialog { display: none; } }
`;

/** What has the keyboard focus, inside shadow roots too: given back when the dialog closes. */
function focusedDeep() {
  let a = document.activeElement;
  while (a?.shadowRoot?.activeElement) a = a.shadowRoot.activeElement;
  return a;
}

/** "Confirm it is you", in the ways the server says the person has (`refusal.ways`; as the Frontend's `ConfirmItsYou`):
 *  a passkey, the password (and the code from their authenticator app when the server asks for it), signing in again
 *  with their identity provider in a small window. One way: just that. None: the plain message, and Close. A native
 *  modal dialog: its role, the page behind it inert (focus stays in it), Escape cancels. Resolves true once the server
 *  accepted a proof, false when the person cancelled or closed it. */
function askItsYou(refusal) {
  return new Promise((resolve) => {
    const back = focusedDeep();
    const host = el("ferrum-step-up");
    const root = host.attachShadow({ mode: "open" });
    const dialog = el("dialog", { "aria-labelledby": "su-title", "aria-describedby": "su-why" });
    const choices = stepUpChoices(refusal?.ways, webauthnUsable(native, window));
    const passwordFirst = choices[0]?.way === "password";
    const password = el("input", { id: "su-password", type: "password", autocomplete: "current-password", required: true });
    const code = el("input", { id: "su-code", inputmode: "numeric", autocomplete: "one-time-code" });
    const codeRow = el("div", { class: "row", hidden: true }, el("label", { for: "su-code", text: tr("Code from your authenticator app") }), code);
    const error = el("p", { class: "error", role: "alert" });
    const confirmButton = el("button", { type: "submit", class: passwordFirst ? "primary" : undefined, text: tr("Confirm") });
    const buttons = [];
    let proved = false;
    let sending = false;
    let needsCode = false;
    const say = (what) => (error.textContent = STEP_UP_SAYS[what] ?? STEP_UP_SAYS.failed);
    const busy = (on) => {
      sending = on;
      for (const b of [confirmButton, ...buttons]) b.disabled = on;
      if (on) form.setAttribute("aria-busy", "true");
      else form.removeAttribute("aria-busy");
    };
    /** Sends one proof (`prove()` → `{ok, say, needsCode}`); closes the dialog once it is accepted. */
    const attempt = async (prove, after) => {
      if (sending) return;
      busy(true);
      const r = await prove();
      busy(false);
      if (r.ok) {
        proved = true;
        dialog.close();
        return;
      }
      say(r.say);
      after?.(r);
    };
    // A way that opens a window (signing in again, a passkey at the accounts host): the window of the latest try, and the
    // value its proof must carry. The proof comes on this origin's channel (it works even where the provider's pages cut
    // the window off from this page); waiting never holds the dialog, so the person can try again, or another way, at
    // any time.
    let expected = null;
    let popup = null;
    let channel = null;
    let watching = 0;
    const wait = (dialogValue, win, way) => {
      expected = dialogValue;
      popup = win;
      try {
        channel ??= new BroadcastChannel("ferrum-step-up");
        channel.onmessage = (e) => {
          const proof = providerProof(e, location.origin, expected);
          if (!proof) return;
          const asked = expected;
          expected = null;
          attempt(async () => {
            const r = await sendProof(pageFetch, way.finish, { ...proof, dialog: asked });
            return r.ok || r.say === "busy" ? r : { ok: false, say: way.unfinished };
          });
        };
      } catch {
        say("failed");
      }
      clearInterval(watching);
      watching = setInterval(() => {
        if (!popup?.closed) return;
        clearInterval(watching);
        if (expected) say(way.closed);
      }, 700);
    };
    const form = el("form", {
      novalidate: true,
      onsubmit: (e) => {
        e.preventDefault();
        if (!choices.some((c) => c.way === "password")) return;
        if (!password.value) return password.focus();
        attempt(
          () => proveItsYou(pageFetch, password.value, needsCode ? code.value.trim() : ""),
          (r) => {
            if (r.needsCode) {
              needsCode = true;
              codeRow.hidden = false;
              code.focus();
              code.select();
            } else {
              password.focus();
              password.select();
            }
          },
        );
      },
    });
    const ways = [];
    for (const c of choices) {
      if (ways.length) ways.push(el("p", { class: "or", text: tr("Or") }));
      if (c.way === "password") {
        ways.push(el("div", { class: "row" }, el("label", { for: "su-password", text: tr("Password") }), password), codeRow);
        continue;
      }
      const b = el("button", {
        type: "button",
        class: ways.length ? "way" : "way primary",
        text: c.way === "provider" ? tr("Sign in again with {provider}", { provider: c.name }) : tr("Use a passkey"),
        // Synchronous up to the window's opening: the click is what lets the page open it.
        onclick: () => attempt(c.way === "passkey" ? passkeyStepUp : () => windowStepUp(windowWay(c.way), wait)),
      });
      buttons.push(b);
      ways.push(el("div", { class: "row" }, b));
    }
    const why = choices.length
      ? tr("To continue, confirm it is you.")
      : Array.isArray(refusal?.ways) && refusal.ways.length
        ? tr("This browser cannot use a passkey, your only way to confirm it is you here. Use another browser, or ask an administrator.")
        : tr("You have no way to confirm it is you here. Ask an administrator to set one up for you.");
    form.append(
      el("h2", { id: "su-title", text: tr("Confirm it is you") }),
      el("p", { id: "su-why", text: why }),
      ...ways,
      error,
      el(
        "div",
        { class: "actions" },
        el("button", { type: "button", text: choices.length ? tr("Cancel") : tr("Close"), onclick: () => dialog.close() }),
        ...(choices.some((c) => c.way === "password") ? [confirmButton] : []),
      ),
    );
    dialog.append(form);
    // Escape and the browser's own closing come here too: anything but a proof is a no. A window still open goes too.
    dialog.addEventListener("close", () => {
      expected = null;
      clearInterval(watching);
      channel?.close();
      try {
        popup?.close();
      } catch {}
      host.remove();
      try {
        back?.focus?.();
      } catch {}
      resolve(proved);
    });
    root.append(el("style", { text: STEP_UP_CSS }), dialog);
    document.body.append(host);
    dialog.showModal();
    (passwordFirst ? password : (buttons[0] ?? dialog.querySelector("button")))?.focus();
  });
}

const stepUp = stepUpGate(askItsYou);

// Every same-origin request of the page goes through here; only the step-up refusal is touched. A page whose own
// bundle answers it (the Frontend's newest packages: @ferrum/client `send`) never sees it when the person confirms
// here: the request it made is sent again and the page gets that answer. Not for other origins (an isolated app's
// origin uses tokens, not this session), uploads sent with XMLHttpRequest (the runtime's own transfers and some apps'
// progress bars: such a refusal reaches them as a plain 403), service workers, or people from outside (portal people
// and guests sign in with emailed codes and are never asked: crates/kernel/src/controls.rs).
//
// Sending a refused request again is safe for writes too: the refusal comes from the rights check every record
// operation passes before it does anything (`Ctx::require` in crates/kernel/src/ctx.rs calls `check_step_up`, in
// memory), and a refusal anywhere later in a request rolls its transaction back, so nothing was done the first time.
if (boot?.person && hostKind !== "public" && !["portal", "guest"].includes(boot.person.kind) && typeof window.fetch === "function") {
  window.fetch = async function ferrumFetch(input, init) {
    let url;
    try {
      url = typeof Request !== "undefined" && input instanceof Request ? input.url : String(input);
    } catch {
      return pageFetch(input, init);
    }
    // A body that is a stream cannot be sent twice: such a request goes as it is, and a refusal reaches the page.
    const again = ownOrigin(url, location.href) ? replayPlan(input, init) : null;
    if (!again) return pageFetch(input, init);
    const seen = stepUp.mark();
    const res = await pageFetch(input, init);
    // A write from an older interface (S13 P1): the reload notice, once; the page gets the answer as it is.
    if (res.status === 409) {
      const type = res.headers.get("content-type");
      const body = /json/i.test(type ?? "") ? await res.clone().json().catch(() => null) : null;
      if (isUiOutdated(res.status, type, body) && outdatedOnce(uiRefused)) checkVersion();
      return res;
    }
    if (res.status !== 403) return res;
    const type = res.headers.get("content-type");
    // Read from a copy: the page gets the answer unread whatever happens here.
    const body = /json/i.test(type ?? "") ? await res.clone().json().catch(() => null) : null;
    if (!isStepUp(res.status, type, body)) return res;
    if (!(await stepUp.settle(seen, body)) || (init?.signal ?? input?.signal)?.aborted) return res;
    return pageFetch(...again());
  };
}

// ───────────────────────── framed on another site (BD-80) ─────────────────────────

// A public page opened with `?embed=1` from a site the server lets frame it: its height goes to that site (embed.js
// there sizes the frame), at most every 100 ms.
const embedOrigins = hostKind === "public" && window.parent !== window ? boot?.embed?.origins ?? [] : [];
function postEmbed(height, done) {
  for (const [message, origin] of embedPosts(embedOrigins, height, done)) window.parent.postMessage(message, origin);
}
if (embedOrigins.length && typeof ResizeObserver === "function") {
  let last = 0;
  let timer = null;
  const send = () => {
    timer = null;
    last = Date.now();
    postEmbed(document.documentElement.scrollHeight);
  };
  new ResizeObserver(() => {
    if (!timer) timer = setTimeout(send, Math.max(0, 100 - (Date.now() - last)));
  }).observe(document.documentElement);
}

// ───────────────────────── the API ─────────────────────────

// A public page (§7.3) has no person: no intents, panels, uploads or live channel.
const PUBLIC_CAPABILITIES = ["navigate", "title", "toast", "theme", "locale", "ready"];
const CAPABILITIES = new Set(
  hostKind === "public"
    ? PUBLIC_CAPABILITIES
    : [
        ...PUBLIC_CAPABILITIES,
        "breadcrumbs",
        "badge",
        "intent",
        "canIntent",
        "companion",
        "leaveGuard",
        "session",
        "live",
        "sidepanel",
        "uploads",
        "family",
        "assistant",
        ...deviceCapabilities(native, window),
      ],
);

/** Reads a barcode with the camera: the native shell's scanner, else `BarcodeDetector` over the camera in a dialog.
 *  `{text, format}`, or `null` when the person cancels or nothing reads it. */
async function deviceScan(o = {}) {
  if (!CAPABILITIES.has("device.scan")) throw new Error(tr("This device cannot scan."));
  if (native?.features?.includes("scan")) {
    const r = await native.call("scan", { formats: o.formats });
    return r?.cancelled ? null : { text: String(r?.text ?? ""), format: String(r?.format ?? "") };
  }
  const stream = await navigator.mediaDevices.getUserMedia({ video: { facingMode: "environment" } });
  const video = document.createElement("video");
  video.srcObject = stream;
  video.playsInline = true;
  await video.play();
  const d = document.createElement("dialog");
  const stop = document.createElement("button");
  stop.textContent = tr("Cancel");
  d.append(video, stop);
  document.body.append(d);
  d.showModal();
  const detector = new window.BarcodeDetector(o.formats ? { formats: o.formats } : undefined);
  try {
    return await new Promise((resolve) => {
      stop.addEventListener("click", () => resolve(null));
      d.addEventListener("cancel", () => resolve(null));
      const look = async () => {
        if (!d.open) return resolve(null);
        const found = await detector.detect(video).catch(() => []);
        if (found[0]) return resolve({ text: found[0].rawValue, format: found[0].format });
        setTimeout(look, 200);
      };
      look();
    });
  } finally {
    for (const t of stream.getTracks()) t.stop();
    d.close();
    d.remove();
  }
}

/** Shares a text, a link or a same-origin file: the native share sheet, else the browser's. Whether it was shared. */
async function deviceShare(o = {}) {
  if (!CAPABILITIES.has("device.share")) throw new Error(tr("This device cannot share."));
  if (native?.features?.includes("share")) return !!(await native.call("share", o))?.done;
  return navigator
    .share({ title: o.title, text: o.text, url: o.url ?? o.file?.url })
    .then(() => true)
    .catch(() => false);
}

function toast(message, { tone = "info" } = {}) {
  const b = bar();
  if (!b?.notice) return;
  b.notice(String(message));
  setTimeout(() => b.hideNotice(), tone === "error" ? 8000 : 4000);
}

const shell = Object.freeze({
  version: VERSION,
  host: hostKind,
  bootstrap: boot,
  supports: (capability) => CAPABILITIES.has(capability),
  device: Object.freeze({ scan: deviceScan, share: deviceShare }),
  ready,
  navigate,
  title(text) {
    const t = text ? String(text) : "";
    const b = bar();
    if (b?.titleEl) b.titleEl.textContent = t || appTitle;
    b?.drawApp?.();
    document.title = t && t !== appTitle ? `${t} · ${appTitle}` : appTitle;
  },
  breadcrumbs(list) {
    const b = bar();
    if (!b?.crumbsEl) return;
    // The trail replaces the title: it ends with where the person is.
    const trail = (Array.isArray(list) ? list : []).map((c) => (typeof c === "string" ? c : c?.label ?? "")).filter(Boolean);
    b.crumbsEl.textContent = trail.join(" › ");
    b.titleEl.hidden = trail.length > 0;
  },
  badge(count) {
    const n = Number(count) || 0;
    if (n > 0) navigator.setAppBadge?.(n).catch(() => {});
    else navigator.clearAppBadge?.().catch(() => {});
  },
  intent,
  canIntent,
  companion,
  toast,
  leaveGuard(isDirty) {
    guards.add(isDirty);
    watchLeaving();
    return () => {
      guards.delete(isDirty);
      watchLeaving();
    };
  },
  session: Object.freeze({
    signOut: () => guardedLeave(signOut),
    reauthenticate: () => guardedLeave(toLogin),
    on: (event, cb) => events.addEventListener(event, (e) => cb(e.detail)),
  }),
  theme: Object.freeze({ ...(boot?.theme ?? {}) }),
  locale: Object.freeze({ ...(boot?.locale ?? {}) }),
  live: Object.freeze({ subscribe }),
  sidepanel,
  /** Opens the assistant beside this page with what the person is looking at (`{entity, id,
   *  title}`, a selection); false where there is none (the server has none, a guest). */
  assistant: (context) => sidepanel.open({ id: "assistant", context }),
  uploads: uploadsApi,
  family,
  apps: () => loadShell().then((d) => d?.apps ?? []),
  on: (event, cb) => {
    const f = (e) => cb(e.detail);
    events.addEventListener(event, f);
    return () => events.removeEventListener(event, f);
  },
});

const ns = globalThis.ferrum && typeof globalThis.ferrum === "object" ? globalThis.ferrum : {};
// `ferrum.embedDone()`: a framed public page tells the site framing it that it is done (a form sent); nothing elsewhere.
const embedDone = () => postEmbed(0, true);
Object.defineProperty(globalThis, "ferrum", { value: Object.freeze({ ...ns, shell, embedDone }), configurable: false, writable: false });
document.documentElement.dataset.ferrumHost = hostKind;

// Last: defining the element draws the bar at once (it is in the page already), and drawing uses
// everything above.
customElements.define("ferrum-bar", FerrumBar);
