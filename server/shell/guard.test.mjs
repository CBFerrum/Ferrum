// guard.js, run with node's own test runner (`node --test server/shell/guard.test.mjs`): it solves what the kernel's
// guard checks (crates/kernel/src/guard.rs `work_done`).
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createHash, webcrypto } from "node:crypto";

const src = readFileSync(new URL("./guard.js", import.meta.url), "utf8");
const scope = {};
new Function("self", "globalThis", src)(scope, scope);
const g = scope.ferrumGuard;
const digest = (data) => webcrypto.subtle.digest("SHA-256", data);

test("zero_bits", () => {
  assert.equal(g.zeroBits(new Uint8Array([0, 0x0f, 0xff])), 12);
  assert.equal(g.zeroBits(new Uint8Array([0x80])), 0);
  assert.equal(g.zeroBits(new Uint8Array([0, 0])), 16);
});

test("solves_16_bits", async () => {
  const token = "g1.1.1700000000.0011223344556677.tag";
  const nonce = await g.solveWith(digest, token, 16);
  const d = createHash("sha256").update(`${token}:${nonce}`).digest();
  assert.equal(d[0], 0);
  assert.equal(d[1], 0);
});
