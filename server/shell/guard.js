// The public guard's proof of work (`/_shell/v1/guard.js`, crates/kernel/src/guard.rs): `ferrumGuard.solve(token, bits)`
// finds a nonce whose SHA-256 of `token:nonce` starts with `bits` zero bits, in a Worker (this same file) while the
// person types. Nothing to see, hear or click.
(function (scope) {
  "use strict";
  // How many zero bits `bytes` starts with.
  function zeroBits(bytes) {
    let n = 0;
    for (const b of bytes) {
      if (b === 0) {
        n += 8;
        continue;
      }
      return n + Math.clz32(b) - 24;
    }
    return n;
  }
  // The first nonce, counting from `from`, in batches of 256, that solves `token` for `bits`.
  async function solveWith(digest, token, bits, from = 0) {
    const enc = new TextEncoder();
    for (let start = from; ; start += 256) {
      const tries = [];
      for (let n = start; n < start + 256; n++) tries.push(digest(enc.encode(token + ":" + n)).then((d) => [n, d]));
      for (const [n, d] of await Promise.all(tries)) if (zeroBits(new Uint8Array(d)) >= bits) return String(n);
    }
  }
  const sha256 = (data) => scope.crypto.subtle.digest("SHA-256", data);
  const api = { zeroBits, solveWith };
  if (typeof scope.document === "undefined" && typeof scope.postMessage === "function" && typeof scope.importScripts === "function") {
    // The Worker.
    scope.onmessage = async (e) => scope.postMessage(await solveWith(sha256, e.data.token, e.data.bits));
  } else if (scope.document) {
    const src = scope.document.currentScript && scope.document.currentScript.src;
    api.solve = (token, bits) =>
      new Promise((resolve, reject) => {
        let w;
        try {
          w = new scope.Worker(src);
        } catch {
          // No workers: on this page's own thread.
          solveWith(sha256, token, bits).then(resolve, reject);
          return;
        }
        w.onmessage = (e) => {
          w.terminate();
          resolve(e.data);
        };
        w.onerror = (e) => {
          w.terminate();
          reject(e);
        };
        w.postMessage({ token, bits });
      });
  }
  scope.ferrumGuard = api;
})(typeof self !== "undefined" ? self : globalThis);
