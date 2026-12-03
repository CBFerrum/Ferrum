// The bar runtime's pure helpers (runtime.js, the block between "Pure helpers" and "end of the pure helpers"),
// run on their own with node's own test runner: `node --test server/shell/runtime.test.mjs`. The rest of the
// runtime needs a browser and is not tested here.
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

const src = readFileSync(new URL("./runtime.js", import.meta.url), "utf8");
const block = src.slice(src.indexOf("// ── Pure helpers"), src.indexOf("// ── end of the pure helpers"));
assert.ok(block.length > 100, "the block is where the markers say");
const { originStep, stillToSend, movedUrl, titleMarked, addressEntries, afterSignOut, ownOrigin, isStepUp, replayPlan, stepUpGate, proveItsYou, sendProof, stepUpChoices, windowWay, providerProof, finderHint, embedPosts, isUiOutdated, outdatedOnce, nativeBridge, deviceCapabilities, pushWay, webauthnUsable, unsentCount, forgetPlan, sessionMessageSteps } =
  new Function(
    `${block}; return { originStep, stillToSend, movedUrl, titleMarked, addressEntries, afterSignOut, ownOrigin, isStepUp, replayPlan, stepUpGate, proveItsYou, sendProof, stepUpChoices, windowWay, providerProof, finderHint, embedPosts, isUiOutdated, outdatedOnce, nativeBridge, deviceCapabilities, pushWay, webauthnUsable, unsentCount, forgetPlan, sessionMessageSteps };`,
  )();

test("the origin guard keeps a workspace's storage while its host is leaving, and wipes it for the next owner", () => {
  const acme = "0195-acme";
  // During the leaving period the old host still answers as the same workspace: nothing is wiped.
  assert.equal(originStep(acme, acme), "keep");
  assert.equal(originStep(acme, null), "remember");
  // A year on, another workspace claims the host: what the first left in this browser goes.
  assert.equal(originStep("0195-globex", acme), "wipe");
});

test("only the person's unsent uploads are still to send", () => {
  const me = "w/p";
  const list = [
    { owner: me, state: "queued" },
    { owner: me, state: "uploading" },
    { owner: me, state: "failed" },
    { owner: me, state: "done" },
    { owner: me, state: "cancelled" },
    { owner: "w/someone-else", state: "queued" },
  ];
  assert.equal(stillToSend(list, me), 3);
  assert.equal(stillToSend(list.filter((u) => u.state === "done"), me), 0);
  assert.equal(stillToSend([], me), 0);
});

test("the same page at the new address keeps to the new origin", () => {
  const loc = { pathname: "/pos/till", search: "?t=2", hash: "#sale" };
  assert.equal(movedUrl("https://acme.ferrum.cloud", loc), "https://acme.ferrum.cloud/pos/till?t=2#sale");
  assert.equal(movedUrl("http://acme.localhost:5150/", { pathname: "/", search: "", hash: "" }), "http://acme.localhost:5150/");
  // A path that looks like another host stays a path on the new one.
  assert.equal(new URL(movedUrl("https://new.example", { pathname: "//evil.example/x", search: "", hash: "" })).host, "new.example");
});

test("a sandbox's mark goes before the title once", () => {
  assert.equal(titleMarked("Deals · CRM", "Sandbox · "), "Sandbox · Deals · CRM");
  assert.equal(titleMarked("Sandbox · Deals · CRM", "Sandbox · "), "Sandbox · Deals · CRM");
});

test("an address lists the apps it names, and a way to the main address for the rest", () => {
  const entries = [
    { id: "crm", app: "crm", title: "CRM", url: "/crm/" },
    { id: "mail", app: "comms", title: "Mail", url: "/mail/" },
    { id: "chat", app: "comms", title: "Chat", url: "/chat/" },
    { id: "records-helpdesk", app: "helpdesk", title: "Helpdesk", url: "/data/helpdesk/" },
  ];
  const main = { id: "main-address", app: null, title: "All apps", url: "https://acme.ferrum.cloud/" };
  // Naming none: every entry, as on any address.
  assert.deepEqual(addressEntries(entries, null, main), entries);
  assert.deepEqual(addressEntries(entries, undefined, null), entries);
  // Naming some: theirs, in the launcher's order (every entry of an app), then the way to the rest.
  assert.deepEqual(addressEntries(entries, ["comms", "crm"], main).map((e) => e.id), ["crm", "mail", "chat", "main-address"]);
  // On the main address itself, or with no main address, nothing is added.
  assert.deepEqual(addressEntries(entries, ["crm"], null).map((e) => e.id), ["crm"]);
  // An app the person cannot use here is not in the launcher's data: naming it adds nothing.
  assert.deepEqual(addressEntries(entries, ["finance"], main).map((e) => e.id), ["main-address"]);
  assert.deepEqual(addressEntries(entries, [], null), []);
});

// The server loads these as modules (`<script type="module">`), where a name declared twice at the top is a syntax
// error that stops the whole file: the bar then draws nothing on any page. Checking the file as a plain script, or
// only its pure helpers, does not see that, so each is parsed here the way a browser parses it.
test("each shell script parses as a module", async () => {
  const { execFileSync } = await import("node:child_process");
  const { mkdtempSync, copyFileSync, rmSync } = await import("node:fs");
  const { tmpdir } = await import("node:os");
  const { join } = await import("node:path");
  const { fileURLToPath } = await import("node:url");
  const dir = mkdtempSync(join(tmpdir(), "ferrum-shell-"));
  try {
    for (const name of ["runtime.js", "portal.js", "login.js", "step-up.js", "assistant.js"]) {
      const copy = join(dir, name.replace(/\.js$/, ".mjs"));
      copyFileSync(fileURLToPath(new URL(`./${name}`, import.meta.url)), copy);
      try {
        execFileSync(process.execPath, ["--check", copy], { stdio: "pipe" });
      } catch (e) {
        assert.fail(`${name} does not parse as a module: ${String(e.stderr ?? e).split("\n").slice(0, 4).join(" ")}`);
      }
    }
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("after signing out, the browser goes on only to a single-logout address the server gave", () => {
  const next = "/api/auth/saml/0195a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b/logout?ticket=Abc_123-x";
  assert.equal(afterSignOut(200, { next }, "/login"), next);
  assert.equal(afterSignOut(204, null, "/login"), "/login", "no SAML sign-out: the sign-in page");
  assert.equal(afterSignOut(undefined, null, "/login"), "/login", "the request failed");
  for (const other of ["https://evil.example/x", "//evil.example/api/auth/saml/x/logout?ticket=a", "/api/auth/saml/x/logout?ticket=a", `${next}&then=https://evil.example`, "javascript:alert(1)"]) {
    assert.equal(afterSignOut(200, { next: other }, "/login"), "/login", other);
  }
});

// ── Asking again on every page (the step-up refusal, docs/operations.md "Asking again before sensitive work") ──

test("only a 403 whose JSON says step_up is the refusal the runtime answers", () => {
  const asked = { error: "step_up", message: "confirm it is you: enter your password again to do this" };
  assert.equal(isStepUp(403, "application/json", asked), true);
  assert.equal(isStepUp(403, "application/json; charset=utf-8", asked), true);
  assert.equal(isStepUp(403, "application/json", { error: "forbidden", message: "not permitted" }), false, "a plain refusal");
  assert.equal(isStepUp(401, "application/json", asked), false, "a wrong password or an ended session");
  assert.equal(isStepUp(403, "text/html", asked), false);
  assert.equal(isStepUp(403, "application/json", null), false, "not JSON after all");
  assert.equal(isStepUp(403, null, asked), false);
});

test("only the page's own origin is wrapped", () => {
  const here = "https://acme.ferrum.cloud/crm/leads";
  assert.equal(ownOrigin("/api/v1/Lead", here), true);
  assert.equal(ownOrigin("https://acme.ferrum.cloud/api/v1/Lead?x=1", here), true);
  assert.equal(ownOrigin("https://crm.apps.ferrum.cloud/api/x", here), false, "an isolated app's origin");
  assert.equal(ownOrigin("//evil.example/api", here), false);
  assert.equal(ownOrigin("http://acme.ferrum.cloud/api", here), false, "another scheme is another origin");
  assert.equal(ownOrigin("http://[bad", here), false);
});

test("a refused request is sent again as it was, a Request's body included; a stream is not", async () => {
  const init = { method: "PATCH", body: JSON.stringify({ note: "x" }), headers: { "content-type": "application/json" } };
  const plan = replayPlan("/api/v1/Lead/1", init);
  assert.deepEqual(plan(), ["/api/v1/Lead/1", init], "fetch(url, init): the same arguments");
  const req = new Request("https://acme.test/api/v1/Lead", { method: "POST", body: JSON.stringify({ title: "new" }), headers: { "content-type": "application/json" } });
  const again = replayPlan(req, undefined);
  assert.equal(await req.text(), '{"title":"new"}', "the first send reads the request");
  const [copy, rest] = again();
  assert.equal(rest, undefined);
  assert.equal(copy.method, "POST");
  assert.equal(copy.headers.get("content-type"), "application/json");
  assert.equal(await copy.text(), '{"title":"new"}', "the copy taken before still has its body");
  assert.equal(replayPlan("/api/upload", { method: "POST", body: new ReadableStream(), duplex: "half" }), null, "a stream goes through untouched");
  assert.equal(replayPlan(req, undefined), null, "a request whose body was read cannot be copied");
});

test("many refusals at once ask once; refusals of requests sent before the proof are sent again without asking", async () => {
  let asked = 0;
  let answer;
  const gate = stepUpGate(() => {
    asked += 1;
    return new Promise((r) => (answer = r));
  });
  const before = gate.mark();
  const waiting = [gate.settle(before), gate.settle(before), gate.settle(before)];
  await Promise.resolve();
  await Promise.resolve();
  assert.equal(asked, 1, "one dialog for three refusals");
  answer(true);
  assert.deepEqual(await Promise.all(waiting), [true, true, true], "each is sent again");
  assert.equal(await gate.settle(before), true, "sent before the proof, refused after it: sent again, not asked");
  assert.equal(asked, 1);
  // A later refusal asks again; cancelling it answers every waiting request with no.
  const later = gate.mark();
  const two = [gate.settle(later), gate.settle(later)];
  await Promise.resolve();
  await Promise.resolve();
  assert.equal(asked, 2);
  answer(false);
  assert.deepEqual(await Promise.all(two), [false, false]);
  // A dialog that fails counts as a no, and the next refusal may ask again.
  const failing = stepUpGate(() => Promise.reject(new Error("no dialog")));
  assert.equal(await failing.settle(failing.mark()), false);
});

test("the proof is posted through the page's own fetch, and each answer says what the dialog shows", async () => {
  const sent = [];
  const answers = [];
  const send = async (url, init) => {
    sent.push([url, init.method, JSON.parse(init.body)]);
    const [status, body] = answers.shift();
    return new Response(body === null ? null : JSON.stringify(body), { status, headers: { "content-type": "application/json" } });
  };
  answers.push([204, null]);
  assert.deepEqual(await proveItsYou(send, "Correct-Horse-9", ""), { ok: true });
  assert.deepEqual(sent.pop(), ["/api/auth/step-up", "POST", { password: "Correct-Horse-9" }], "no code unless asked");
  answers.push([401, { error: "unauthorized", message: "wrong password" }]);
  assert.deepEqual(await proveItsYou(send, "nope", ""), { ok: false, say: "wrong" }, "a wrong password: the dialog stays open");
  const needs = { error: "validation_failed", message: "Please check your input.", fields: [{ field: "code", message: "the code from your authenticator app is needed" }] };
  answers.push([422, needs]);
  assert.deepEqual(await proveItsYou(send, "Correct-Horse-9", ""), { ok: false, needsCode: true, say: "code" });
  answers.push([401, { error: "unauthorized", message: "invalid code" }]);
  assert.deepEqual(await proveItsYou(send, "Correct-Horse-9", "123456"), { ok: false, say: "wrong" });
  assert.deepEqual(sent.pop()[2], { password: "Correct-Horse-9", code: "123456" });
  answers.push([429, { error: "too_many_requests", message: "slow down" }]);
  assert.deepEqual(await proveItsYou(send, "x", ""), { ok: false, say: "busy" });
  assert.deepEqual(await proveItsYou(() => Promise.reject(new TypeError("offline")), "x", ""), { ok: false, say: "failed" });
});

test("the dialog is asked with the first refusal, which lists the person's ways", async () => {
  const seen = [];
  const gate = stepUpGate((refusal) => {
    seen.push(refusal);
    return true;
  });
  const ways = { error: "step_up", ways: [{ way: "passkey" }] };
  assert.equal(await gate.settle(gate.mark(), ways), true);
  assert.deepEqual(seen, [ways]);
});

test("the dialog offers the ways the server lists, in its order, and only what this browser can use", () => {
  const all = [{ way: "passkey" }, { way: "password", code: true }, { way: "provider", name: " Okta " }];
  assert.deepEqual(stepUpChoices(all, true), [{ way: "passkey" }, { way: "password", code: true }, { way: "provider", name: "Okta" }]);
  assert.deepEqual(stepUpChoices(all, false), [{ way: "password", code: true }, { way: "provider", name: "Okta" }], "no WebAuthn: no passkey button");
  assert.deepEqual(stepUpChoices([{ way: "provider", name: "Okta" }], true), [{ way: "provider", name: "Okta" }], "one way: just that");
  assert.deepEqual(stepUpChoices([], true), [], "no way: the plain message");
  assert.deepEqual(stepUpChoices([{ way: "passkey" }], false), [], "a passkey this browser cannot use is no way");
  assert.deepEqual(stepUpChoices(undefined, true), [{ way: "password", code: false }], "an answer without ways: the password, as before");
  assert.deepEqual(
    stepUpChoices([{ way: "telepathy" }, null, { way: "provider" }, { way: "provider", name: "" }, { way: "password" }, { way: "password", code: true }], true),
    [{ way: "password", code: false }],
    "unknown, nameless and repeated ways are left out",
  );
});

test("a passkey kept at the accounts host is offered where this browser can use passkeys, and opens a window there", () => {
  const ways = [{ way: "accounts_passkey" }, { way: "password", code: false }, { way: "provider", name: "Okta" }];
  assert.deepEqual(stepUpChoices(ways, true), [{ way: "accounts_passkey" }, { way: "password", code: false }, { way: "provider", name: "Okta" }]);
  assert.deepEqual(stepUpChoices(ways, false), [{ way: "password", code: false }, { way: "provider", name: "Okta" }], "no WebAuthn: no button for it");
  assert.deepEqual(stepUpChoices([{ way: "accounts_passkey" }, { way: "accounts_passkey" }], true), [{ way: "accounts_passkey" }], "said twice, offered once");
  assert.deepEqual(stepUpChoices([{ way: "accounts_passkey" }], false), [], "its only way, which this browser cannot use: the plain message");
  // Each way that opens a window starts and finishes on its own routes, and says its own words while it waits.
  const accounts = windowWay("accounts_passkey");
  assert.deepEqual([accounts.start, accounts.finish], ["/api/auth/step-up/accounts", "/api/auth/step-up/accounts/finish"]);
  const provider = windowWay("provider");
  assert.deepEqual([provider.start, provider.finish], ["/api/auth/step-up/provider", "/api/auth/step-up/provider/finish"]);
  assert.notEqual(accounts.waiting, provider.waiting, "the accounts host asks for a passkey, not for signing in again");
  for (const w of [accounts, provider]) assert.ok(w.waiting && w.closed && w.unfinished);
});

test("the proof is taken from the window only from this origin, and only for the request this dialog made", () => {
  const origin = "https://acme.ferrum.cloud";
  const dialog = "dlg-0123456789abcdefXYZ";
  const state = "su.AbCdEf0123456789-_xyz";
  const code = "Zm9vYmFyYmF6cXV4MTIzNDU2Nzg5";
  const from = (data, o = origin) => ({ origin: o, data });
  assert.deepEqual(providerProof(from({ dialog, state, code }), origin, dialog), { state, code });
  assert.equal(providerProof(from({ dialog, state, code }, "https://evil.example"), origin, dialog), null, "another origin");
  assert.equal(providerProof(from({ dialog, state, code }, "null"), origin, dialog), null, "an opaque origin");
  assert.equal(providerProof({ data: { dialog, state, code } }, origin, dialog), null, "no origin at all");
  assert.equal(providerProof(from({ dialog: "dlg-another-dialog-value", state, code }), origin, dialog), null, "another dialog's request");
  assert.equal(providerProof(from({ state, code }), origin, dialog), null, "a message that names no request");
  assert.equal(providerProof(from({ dialog, state, code }), origin, null), null, "nothing asked: nothing taken");
  assert.equal(providerProof(from({ dialog: "", state, code }), origin, ""), null, "an empty value names nothing");
  assert.equal(providerProof(from({ dialog, state, code: "<script>alert(1)</script>" }), origin, dialog), null);
  assert.equal(providerProof(from({ dialog, state, code: "short" }), origin, dialog), null);
  assert.equal(providerProof(from({ dialog, state: null, code }), origin, dialog), null);
  assert.equal(providerProof(from("su.x"), origin, dialog), null);
  assert.equal(providerProof(null, origin, dialog), null);
});

test("a passkey's or the provider's proof is posted and read as the password's is", async () => {
  const sent = [];
  const send = async (url, init) => {
    sent.push([url, JSON.parse(init.body)]);
    return new Response(null, { status: url.endsWith("finish") ? 401 : 204 });
  };
  assert.deepEqual(await sendProof(send, "/api/auth/step-up/passkey", { request: "r1", credential: { id: "c" } }), { ok: true });
  assert.deepEqual(sent.pop(), ["/api/auth/step-up/passkey", { request: "r1", credential: { id: "c" } }]);
  assert.deepEqual(await sendProof(send, "/api/auth/step-up/provider/finish", { state: "s", code: "c" }), { ok: false, say: "wrong" });
  assert.deepEqual(sent.pop(), ["/api/auth/step-up/provider/finish", { state: "s", code: "c" }], "no authenticator code is sent unasked");
});

test("a search the server cut short says so, and never says nothing was found", () => {
  assert.equal(finderHint("p", false, false, false), "type");
  assert.equal(finderHint("printer", true, false, false), "searching");
  assert.equal(finderHint("printer", false, false, false), "nothing");
  assert.equal(finderHint("printer", false, false, true), "");
  assert.equal(finderHint("printer", false, true, false), "partial");
  assert.equal(finderHint("printer", false, true, true), "partial");
  assert.equal(finderHint("printer", true, true, true), "", "while others still load, the results stand alone");
});

test("posts_height_only_to_named_origins", () => {
  const origins = ["https://partner.example", "https://www.acme.example"];
  assert.deepEqual(embedPosts(origins, 512.2), [
    [{ ferrum: "height", height: 513 }, "https://partner.example"],
    [{ ferrum: "height", height: 513 }, "https://www.acme.example"],
  ]);
  assert.deepEqual(embedPosts(origins, 512.2, true)[0], [{ ferrum: "done" }, "https://partner.example"]);
  // Never to every origin, nor to anything that is not an origin the server listed.
  assert.deepEqual(embedPosts(["*", "", null, "javascript:x", "https://a.example/path"], 10), []);
  assert.deepEqual(embedPosts(undefined, 10), []);
  assert.deepEqual(embedPosts(origins, Number.NaN), []);
});

// ───────────── S13 R1: outdated writes, sign-out forgetting, the native bridge ─────────────

test("a_409_ui_outdated_shows_the_reload_notice_once", () => {
  const json = "application/json";
  assert.equal(isUiOutdated(409, json, { error: "ui_outdated", code: "ui_outdated", app: "crm" }), true);
  assert.equal(isUiOutdated(409, json, { error: "conflict" }), false, "another conflict is the page's");
  assert.equal(isUiOutdated(403, json, { code: "ui_outdated" }), false);
  assert.equal(isUiOutdated(409, "text/html", { code: "ui_outdated" }), false);
  const state = { shown: false };
  assert.equal(outdatedOnce(state), true, "the first refusal asks for the version");
  assert.equal(outdatedOnce(state), false, "the next ones do not");
});

test("sign_out_asks_when_work_is_not_sent", () => {
  const ws = "w1";
  const me = "p1";
  const none = { outboxSteps: 0, local: [], databases: [], pos: [] };
  assert.equal(unsentCount(none, ws, me, "ann@x.test"), 0, "nothing to ask about");
  const held = {
    outboxSteps: 2,
    local: [
      [`ferrum.offline.${ws}.fieldservice.person-${me}.pending`, JSON.stringify([{ a: 1 }, { a: 2 }])],
      [`ferrum.offline.${ws}.fieldservice.person-other.pending`, JSON.stringify([{ a: 1 }])],
      [`ferrum.offline.w2.fieldservice.person-${me}.pending`, JSON.stringify([{ a: 1 }])],
      [`ferrum.offline.${ws}.reads.cache`, JSON.stringify([1, 2, 3])],
      [`ferrum.offline.${ws}.notes.person-${me}.draft`, "not json"],
    ],
    databases: [`ferrum.offline.${ws}.outbox.person-${me}.steps`, `ferrum.offline.${ws}.docs.person-${me}.d1`, `ferrum.offline.${ws}.docs.person-other.d1`],
    pos: [{ by: "ann@x.test" }, { by: "bob@x.test" }],
  };
  // 2 outbox steps + 2 pending items + 1 document database + 1 till ticket; the outbox's own database counted by its steps.
  assert.equal(unsentCount(held, ws, me, "ann@x.test"), 6);
});

test("sign_out_forgets_cached_reads_and_page_caches_but_not_pending", () => {
  const ws = "w1";
  const plan = forgetPlan(
    ws,
    [`ferrum.offline.${ws}.reads.contacts`, `ferrum.offline.${ws}.lease`, `ferrum.offline.${ws}.fs.person-p1.pending`, "ferrum.theme", `ferrum.offline.w2.reads.x`],
    [`ferrum.offline.${ws}.reads`, `ferrum.offline.${ws}.outbox.person-p1.steps`, "other-db"],
    ["ferrum:field-service:page", "ferrum:field-service:files", `ferrum.offline.${ws}.cached`, "ferrum:Bad Name:page"],
  );
  assert.deepEqual(plan.local, [`ferrum.offline.${ws}.reads.contacts`, `ferrum.offline.${ws}.lease`], "cached reads and the lease; never pending work");
  assert.deepEqual(plan.databases, [`ferrum.offline.${ws}.reads`]);
  assert.deepEqual(plan.caches, ["ferrum:field-service:page", `ferrum.offline.${ws}.cached`], "kept pages and cached reads; release files stay");
});

test("signed_out_in_another_tab_forgets_too", () => {
  assert.deepEqual(sessionMessageSteps({ type: "signed-out" }, "workspace"), ["forget", "login"]);
  assert.deepEqual(sessionMessageSteps({ type: "signed-out" }, "public"), [], "a public page has nobody to sign out");
  assert.deepEqual(sessionMessageSteps({ type: "other" }, "workspace"), []);
  assert.deepEqual(sessionMessageSteps(null, "workspace"), []);
});

test("device_scan_supported_only_with_native_or_barcode_detector", () => {
  const native = { bridge: 1, features: ["scan", "push"], call: async () => ({}) };
  assert.ok(deviceCapabilities(native, {}).includes("device.scan"), "the shell's scanner");
  assert.ok(deviceCapabilities(null, { BarcodeDetector: class {} }).includes("device.scan"), "Chrome on Android");
  assert.ok(!deviceCapabilities(null, { navigator: {} }).includes("device.scan"), "iOS Safari, desktop Firefox: typed entry");
  assert.ok(!deviceCapabilities({ bridge: 1, features: ["push"], call() {} }, {}).includes("device.scan"), "a shell without the scanner");
  assert.ok(deviceCapabilities(null, { navigator: { share() {} } }).includes("device.share"));
});

test("push_on_uses_the_bridge_when_native", () => {
  const native = { bridge: 1, features: ["push"], call: async () => ({}) };
  assert.equal(pushWay(native, false, "BPk"), "native", "through the bridge, even with no browser push");
  assert.equal(pushWay(native, true, null), "browser", "no server key: the bridge cannot subscribe");
  assert.equal(pushWay(null, true, "BPk"), "browser");
  assert.equal(pushWay(null, false, "BPk"), null);
});

test("native_hides_the_passkey_step_up_way", () => {
  const win = { PublicKeyCredential: class {}, isSecureContext: true };
  const ways = [{ way: "passkey" }, { way: "password" }];
  const native = { bridge: 1, features: [], call() {} };
  const inShell = stepUpChoices(ways, webauthnUsable(native, win)).map((w) => w.way);
  assert.ok(!inShell.includes("passkey") && inShell.includes("password"), `${inShell}`);
  const inBrowser = stepUpChoices(ways, webauthnUsable(null, win)).map((w) => w.way);
  assert.ok(inBrowser.includes("passkey"), `${inBrowser}`);
});

test("the_bridge_is_ignored_in_a_frame", () => {
  const bridge = { bridge: 1, features: ["push"], call: async () => ({}) };
  const top = { ferrumNative: bridge };
  top.top = top;
  assert.equal(nativeBridge(top), bridge, "the page itself");
  const framed = { ferrumNative: bridge, top };
  assert.equal(nativeBridge(framed), null, "a framed page never reaches it");
  const other = { ferrumNative: { bridge: 2, call() {} } };
  other.top = other;
  assert.equal(nativeBridge(other), null, "another bridge version");
  const crossOrigin = { ferrumNative: bridge };
  Object.defineProperty(crossOrigin, "top", {
    get() {
      throw new Error("blocked");
    },
  });
  assert.equal(nativeBridge(crossOrigin), null);
});
