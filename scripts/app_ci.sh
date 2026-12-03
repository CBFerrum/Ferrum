#!/bin/bash
# An app's CI on this machine, as its .github/workflows/ci.yml runs it on GitHub:
#   cargo fmt --check, scripts/window.py --app (what in its package SQL holds writes), scripts/agent_parity.py --app
#   (writes outside the gate, actions without a contract), cargo clippy --all-targets -D warnings, and cargo test against a Postgres
#   test database owned by the non-superuser `ferrum` role (superusers bypass row-level security);
#   then its interface's checks: the dist/ it commits built from its sources, typecheck and tests.
#
# Usage: scripts/app_ci.sh <app checkout>
#   PLATFORM  the Ferrum checkout the app builds against (default: this one), through a git-ignored
#             .cargo/config.toml patch; without one already there, the script writes it
#   FRONTEND  a Ferrum-Frontend checkout with node_modules (default: <platform>/web)
#   PG        Postgres, as the `ferrum` role (default: postgres://ferrum:ferrum@localhost:5432)
#   NO_DEBUG  1 builds the tests without debug info in a target of their own, deleted afterwards:
#             a fraction of the disk, for a machine short of it
# The test binaries it makes are removed when it is done. Exit 0 when every step passed.
set -uo pipefail
# Whether a test database may be emptied: only one of this machine's own runs (`…_localci`), never the development or the
# platform's test database, nor a walk's. `--may-reset NAME` answers by the exit code (scripts/test_app_ci.py).
may_reset() { case "$1" in ferrum_dev | ferrum_test | *walk*) return 1 ;; *_localci) return 0 ;; *) return 1 ;; esac; }
# What a failed test run says: each failing target's own output (its passing tests left out) and cargo's list of the
# targets that failed; a run that built nothing to run (a compile error) its tail.
failures() {
  local log
  log=$(mktemp "${TMPDIR:-/tmp}/app-ci-fail.XXXXXX")
  grep -v "^ *Compiling\|^ *Checking\| \.\.\. ok$" > "$log"
  if grep -q "^ *Running " "$log"; then
    awk '/^ *(Running|Doc-tests) /{ if (keep) printf "%s", block; block = ""; keep = 0 }
      { block = block $0 "\n" } /FAILED|panicked|error: test failed|process didn.t exit/{ keep = 1 }
      END { if (keep) printf "%s", block }' "$log" | grep -v "^error: [0-9]* targets* failed:" | head -400
    sed -n '/^error: [0-9]* targets* failed:/,$p' "$log"
  else
    tail -60 "$log"
  fi
  rm -f "$log"
}
# Whether an interface has packages of its own to install (Live's moq components): its package.json lists dependencies
# and its lockfile is committed. `--own-deps DIR` answers by the exit code (scripts/test_app_ci.py).
own_deps() {
  [ -f "$1/package-lock.json" ] &&
    node -e 'const p = JSON.parse(require("fs").readFileSync(process.argv[1])); process.exit(Object.keys(p.dependencies || {}).length ? 0 : 1)' "$1/package.json"
}
if [ "${1:-}" = --may-reset ]; then may_reset "${2:?a database name}"; exit; fi
if [ "${1:-}" = --own-deps ]; then own_deps "${2:?an interface folder}"; exit; fi
if [ "${1:-}" = --failures ]; then failures; exit; fi
APP_DIR=$(cd "${1:?an app checkout}" && pwd)
PLATFORM=${PLATFORM:-$(cd "$(dirname "$0")/.." && pwd)}
FRONTEND=${FRONTEND:-$PLATFORM/web}
PG=${PG:-postgres://ferrum:ferrum@localhost:5432}
APP=$(basename "$APP_DIR" | sed 's/^ferrum-app-//')
# Each test database its workflow names (FERRUM_..._TEST_DATABASE_URL), as one of this machine's
# own: the name with _localci, so another run's database is never reset.
DBS=()
while read -r var db; do DBS+=("$var=$PG/${db}_localci"); done < <(
  sed -n 's#^ *\(FERRUM_[A-Z0-9_]*_TEST_DATABASE_URL\): *postgres://[^/]*/\([a-z0-9_]*\) *$#\1 \2#p' "$APP_DIR/.github/workflows/ci.yml" 2>/dev/null)
# And each one its suites read with a default of their own, which the workflow only creates.
while read -r var db; do
  case " ${DBS[*]:-} " in *" $var="*) ;; *) DBS+=("$var=$PG/${db}_localci");; esac
done < <(grep -rhoE --include='*.rs' 'env::var\("FERRUM_[A-Z0-9_]*_TEST_DATABASE_URL"\)[^"]*"postgres://[^/"]*/[a-z0-9_]+' "$APP_DIR" 2>/dev/null |
  sed -E 's#.*"(FERRUM_[A-Z0-9_]*)".*/([a-z0-9_]+)$#\1 \2#' | sort -u)
# And each one a suite names through a helper of its own (url("FERRUM_X_TEST_DATABASE_URL", "ferrum_x_test")).
files=$(grep -rlE --include='*.rs' 'FERRUM_[A-Z0-9_]*_TEST_DATABASE_URL' "$APP_DIR" 2>/dev/null)
while read -r var db; do
  [ -n "$var" ] || continue
  case " ${DBS[*]:-} " in *" $var="*) ;; *) DBS+=("$var=$PG/${db}_localci");; esac
done < <([ -n "$files" ] && perl -0777 -ne 'print "$1 $2\n" while /\(\s*"(FERRUM_[A-Z0-9_]*_TEST_DATABASE_URL)"\s*,\s*"([a-z0-9_]+)"/g' $files | sort -u)
# And each one a suite reads through the test kit (database("FERRUM_X_TEST_DATABASE_URL"), default ferrum_x_test).
while read -r var; do
  db=$(echo "${var#FERRUM_}" | sed 's/_DATABASE_URL$//' | tr 'A-Z' 'a-z')
  case " ${DBS[*]:-} " in *" $var="*) ;; *) DBS+=("$var=$PG/ferrum_${db}_localci");; esac
done < <(grep -rhoE --include='*.rs' 'database\("FERRUM_[A-Z0-9_]*_TEST_DATABASE_URL"\)' "$APP_DIR" 2>/dev/null | sed -E 's/.*"(.*)".*/\1/' | sort -u)
[ "${2:-}" = --databases ] && { printf '%s\n' "${DBS[@]}"; exit; }
[ ${#DBS[@]} -gt 0 ] || DBS=("FERRUM_$(echo "$APP" | tr 'a-z-' 'A-Z_')_TEST_DATABASE_URL=$PG/ferrum_${APP//-/_}_localci")
# A workspace's members too, when its workflow tests them.
WS=$(grep -q "cargo test --workspace" "$APP_DIR/.github/workflows/ci.yml" 2>/dev/null && echo --workspace)
# The stack its workflow gives its tests' threads (RUST_MIN_STACK), as GitHub runs them.
STACK=$(sed -n 's/^ *RUST_MIN_STACK: *"*\([0-9][0-9]*\)"* *$/\1/p' "$APP_DIR/.github/workflows/ci.yml" 2>/dev/null | head -1)
[ -n "$STACK" ] && export RUST_MIN_STACK=$STACK
for kv in "${DBS[@]}"; do may_reset "${kv##*/}" || { echo "refusing to reset ${kv##*/}"; exit 2; }; done
TARGET=${CARGO_TARGET_DIR:-$PLATFORM/target}
export CARGO_INCREMENTAL=0
fail=0
step() { echo "== $1"; }
quiet() { grep -v "patch.*was not used\|Check that the patched\|^warning: Patch"; }
# A test run's outcome: its results when it passed, and what failed when it did not.
tests() {
  local log
  log=$(mktemp "${TMPDIR:-/tmp}/app-ci-test.XXXXXX")
  "$@" > "$log" 2>&1
  local code=$?
  if [ $code = 0 ]; then grep -E "^test result" "$log"; else quiet < "$log" | failures; fi
  rm -f "$log"
  return $code
}

cd "$APP_DIR" || exit 2
# A lock the app commits (one that ships a binary) is put back as it was when the run ends: the patch below
# rewrites it, and what it rewrites must never be committed.
if git ls-files --error-unmatch Cargo.lock >/dev/null 2>&1; then
  LOCK=$(mktemp "${TMPDIR:-/tmp}/app-ci-lock.XXXXXX") && cp Cargo.lock "$LOCK" && trap 'cp "$LOCK" "$APP_DIR/Cargo.lock"; rm -f "$LOCK"' EXIT
fi
if [ ! -f .cargo/config.toml ]; then
  mkdir -p .cargo
  {
    echo "# Local development only (git-ignored): build against the platform checkout."
    echo '[patch."https://github.com/CBFerrum/Ferrum"]'
    # Every crate of the platform's: one left to git would be a second copy of the patched ones' own
    # dependency (ferrum-ops-contract under ferrum-ops), with types that do not match.
    for d in "$PLATFORM"/crates/*/; do c=$(basename "$d"); echo "ferrum-$c = { path = \"$PLATFORM/crates/$c\" }"; done
  } > .cargo/config.toml
fi
git check-ignore -q .cargo/config.toml || { echo ".cargo/config.toml is not ignored here: refusing to leave it"; exit 2; }

step fmt
cargo fmt --all -- --check || fail=1

# Package SQL runs in a transaction: a plain `create index` or a validated `add constraint` on a table that has rows
# holds its writes while it runs.
step sql
python3 "$PLATFORM/scripts/window.py" --app "$APP_DIR" || fail=1

# Every route of its Site that writes runs through the gate or is in the platform's registry with a kind; every action
# a person can press has a contract.
step parity
python3 "$PLATFORM/scripts/agent_parity.py" --app "$APP_DIR" || fail=1
# A portal rule's path ends at an identity field or is a row of the platform's shrinking list (A11 2.3.1 rule 12).
python3 "$PLATFORM/scripts/identity_paths.py" --check --app "$APP_DIR" || fail=1
# Its operations stay compatible with its previous release (A11 2.10): nothing removed or narrowed before its sunset.
python3 "$PLATFORM/scripts/api_compat.py" --app "$APP_DIR" || fail=1

clippy() {
  step clippy
  CARGO_TARGET_DIR=$TARGET cargo clippy -q $WS --all-targets -- -D warnings 2>&1 | quiet
  [ "${PIPESTATUS[0]}" = 0 ] || fail=1
}
# Short of disk, the tests build first, in their own target, so clippy's outputs cannot crowd them.
[ "${NO_DEBUG:-}" = 1 ] || clippy

step "test (${DBS[*]##*/})"
for kv in "${DBS[@]}"; do db=${kv##*/}; psql "$PG/postgres" -q -c "drop database if exists $db" -c "create database $db owner ferrum" || fail=1; done
if [ "${NO_DEBUG:-}" = 1 ]; then
  T=$(mktemp -d "${TMPDIR:-/tmp}/app-ci-target.XXXXXX")
  tests env "${DBS[@]}" CARGO_TARGET_DIR="$T" CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 cargo test $WS --no-fail-fast || fail=1
  rm -rf "${T:?}"
else
  tests env "${DBS[@]}" CARGO_TARGET_DIR="$TARGET" cargo test $WS --no-fail-fast || fail=1
  crate=$(grep -m1 '^name' Cargo.toml | sed 's/.*"\(.*\)".*/\1/' | tr '-' '_')
  for t in tests/*.rs; do rm -f "$TARGET/debug/deps/$(basename "$t" .rs)"-[0-9a-f]*; done
  find "$TARGET/debug/deps" -maxdepth 1 -name "${crate}-[0-9a-f]*" -type f -perm -u+x -delete 2>/dev/null
fi
for kv in "${DBS[@]}"; do psql "$PG/postgres" -q -c "drop database if exists ${kv##*/}"; done
[ "${NO_DEBUG:-}" = 1 ] && clippy

step ui
# An app with no interface of its own (Intelligence) has no step to run: said, not failed. One with a ui/ still fails
# when its checks do.
if [ ! -d "$APP_DIR/ui" ]; then
  echo "no ui/: no interface to check"
  echo "== $( [ $fail = 0 ] && echo PASS || echo FAIL ): $APP"
  exit $fail
fi
# The interface builds the kit from ../../ferrum/web, so it is built in a layout that has one.
W=$(mktemp -d "${TMPDIR:-/tmp}/app-ci-ui.XXXXXX")
mkdir -p "$W/ferrum" "$W/app" && ln -s "$FRONTEND" "$W/ferrum/web"
# The whole checkout but what is built or fetched: the interface's build and tests read more than ui/ (Commerce's
# imports from assets/, Cloud's tests read contract/src/ and sdk/typescript/), and a rule that names no folder cannot
# fall behind what an app reads.
rsync -a --exclude node_modules --exclude target --exclude .git "$APP_DIR/" "$W/app/"
# Its own packages, as its lockfile pins them (the kit's come from the Frontend checkout); no install script runs.
if own_deps "$W/app/ui"; then
  echo "installing the interface's own packages: npm ci --ignore-scripts"
  (cd "$W/app/ui" && npm ci --ignore-scripts --no-audit --no-fund 2>&1 | tail -3) || fail=1
fi
# As its workflow runs them: the committed dist/ built from these sources (the kit's check, by their
# digest: Tailwind's classes depend on what else the build machine has, so bytes differ), then
# typecheck and tests.
(cd "$W/app/ui" && node ../../ferrum/web/packages/build/cli.mjs check && node ../../ferrum/web/packages/build/cli.mjs typecheck && node ../../ferrum/web/packages/build/cli.mjs test 2>&1 | grep -E "Tests |FAIL") || fail=1
rm -rf "${W:?}"

echo "== $( [ $fail = 0 ] && echo PASS || echo FAIL ): $APP"
exit $fail
