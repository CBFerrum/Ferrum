# Security

How Ferrum keeps workspaces apart and data safe, what was reviewed, and what remains for an
operator to know. Report a vulnerability privately to the maintainers rather than in a public issue.

## Model

* **Workspaces (tenants)** share one PostgreSQL database. Every tenant row carries its
  `tenant_id`, and row-level security is forced on every tenant table: a transaction sees only the
  workspace it was opened for. Ferrum connects as an ordinary role and refuses to start as a
  superuser or a role with `BYPASSRLS`. Work that spans workspaces (sign-in, OAuth tokens,
  single sign-on in flight) runs in an explicit system context.
* **Who acts**: people (a password with optional two-factor sign-in, or single sign-on), API keys,
  agents (AI assistants a member connected, each with its own key or OAuth token), and plugins, each through its own
  service user whose role is exactly its declared permissions. Every change to a record lands in the audit trail with who made it,
  as do administrators' changes to people's roles (added, removed, until when), kind, keys, two-factor
  sign-in and leaving; switching a person off or on (journalled outside the database instead), the record
  scopes they are held to and what a role grants are not audit events.
* **Only a person at a screen changes how someone signs in** (the browser's session cookie, or the page token bound to
  it): two-factor sign-in and its recovery codes, passkeys, the password, signing devices out, and an administrator's
  resets of these for someone. The kernel refuses it to API keys, other tokens, apps, automations, jobs and the
  assistant ([decisions](builder/decisions.md) BD-85), so a stolen key cannot turn on a second factor only its holder
  has. A key narrowed to apps or operations works only at the capability door; every other door refuses it.
* **What they may do**: roles grant read, write, create, delete, submit, cancel, export and import
  per entity, narrowed to the user's own records, to record scopes (companies) or to records whose
  fields hold given values, and per field group (a group shows on a record only through a rule reaching that record). The kernel enforces them on every path: the
  document API, lists and filters, reports and Studio, live updates, MCP and plugins. A role may be
  given until a moment, and pairs of roles an administrator declares are never held by one person
  (the database refuses the grant). A field in a group may show those outside it a mask (the last
  four characters) rather than nothing, and a field marked `no_export` is left out of every list
  export, whoever exports it. A workflow transition naming roles needs one of them and read access to
  the record; one naming none needs the right to change the record; portal people and guests take only
  transitions naming a role of theirs.

## Who can see what

What an operator can do depends on who runs it, and there is no profile in which whoever runs a process cannot read what
that process handles. Secrets are sealed with a key the deployment holds, so someone with only the database cannot read them.
A customer's own key means that data is out of reach of anyone without it, and not of the process using it. Support reaches a
workspace only by a grant from the customer, on the record: [support-access.md](support-access.md). In your own network that
operator is you ([platform/customer-controlled.md](platform/customer-controlled.md)).

[platform/asvs.md](platform/asvs.md) maps this to the controls it is held to, and says what is open.

## Controls

**The vault** ([operations](operations.md#the-vault))
* It keeps the keys and passwords of the platform and of every app, sealed with AES-256-GCM in the server (never by
  SQL). Each value's associated data names its workspace, owner, name and version and the version of the key that
  sealed it, so a value copied to any other place does not open. The kernel's own stores keep their values in it too,
  each value its owner's (a secret field the declaring app's, the rest the platform's): their tables keep only that a
  value is set.
* What the platform keys or seals for a while (opt-out links, erased people's opt-outs, sign-ins to accounts, public
  addresses of files, connectors' account fingerprints, receipts' digests, messages waiting with secret values,
  processes' payloads) uses keys it derives from its own key in the vault, one per use, a workspace's where the thing is
  a workspace's ([What the platform keys and seals](operations.md#what-the-platform-keys-and-seals)). With the vault
  closed, each of these is refused.
  Plugins' settings are sealed under each plugin's own key, never stored plain.
* Keys form a hierarchy: a slot's key, the installation key, a workspace key, an owner key (`platform`, an app, a
  plugin), the secret. Every key below a slot is random, versioned and stored only wrapped: a dump holds no key that
  opens anything without a slot's key. Key material is zeroed when dropped and never formatted, logged or serialised.
* Its tables are behind row-level security that only the vault's own transactions satisfy (a transaction-local
  setting): the system's transactions, a workspace's and any other query see no row of it.
* Files an app keeps for its own work (a kind it declares: built artifacts, databases' backups) are reached only through
  its handle for that kind: the platform's routes for files refuse them to everyone, administrators included, a site of
  another app cannot answer with one, and a workspace's export leaves them out and says so.
* An app reaches only its own: it is given a handle bound to its id as it registers, which only the kernel makes and
  which works only with the server that gave it out; no function takes an owner and gives back what is its. Inside one
  process this rests on the shape of the code and on a check in the build (`scripts/secret_paths.py`), not on the
  operating system: it stops mistakes and casual misuse by an app's code, not hostile code compiled into the server.
  Code not trusted that far runs as a plugin or as a program of its own.
* A value leaves the vault only where its secret's rule allows it (`reveal`); otherwise it is only used (to sign, to
  check a signature). Every reveal, signature, setting, rotation and removal is recorded (owner, name, verb; never a
  value): a workspace's on its own audit trail, the installation's own in the vault's record (`vault.event`, append-only,
  which no workspace sees), the uses under a cap of a hundred an hour for each secret and verb, with a summary of the
  rest once the hour is over.
* People set, rotate and remove secrets only as administrators of the workspace who have just confirmed it is them;
  nothing they are answered holds a value, except one the vault made for them, shown once.
* It does not protect against a compromised replica, which holds the installation key while it runs, nor, with the
  credential slot alone, against someone who has both a dump and the database password.

**Zones** ([operations](operations.md#zones))
* Where a zone admits no staff, a staff credential of any kind is refused where the request's context is
  built, on every request, and the decision is never cached by person. The zone comes from the replica's
  pin, the host's row (set only by the operator), the caller's address as the configured proxies report it,
  or the default; nothing else the client sends. An error deciding it refuses staff.
* A staff sign-in there fails as a wrong password does, before the password is read, without counting
  toward lockout, and in the time an unknown address takes. Refusals of signed-in credentials say only
  that the credential works elsewhere, and where.
* Where a zone limits staff to some apps, their context is narrowed where it is built, on every request
  (never cached by person): entities of other packages are not reached by them nor by anything that acts for
  them (the system's contexts made from theirs, configured effects, `invoke`, automations on their changes,
  `links.` and rule totals), and answer as missing ones. An entity whose package is not known, an app id that
  cannot be resolved, a zone name a worker does not hold: hidden or refused, never shown. Jobs, events, process
  runs and approvals carry the zone of the request that made them, and are done in it. Roles only other apps
  ship are dropped from the context. Signed-in endpoints of other apps' packages, which run their own SQL, are
  refused; reports are kept to the packages of the app that gives them. Nobody is an administrator there
  unless the rule says so.
* Zones do not protect against a compromised replica: it reaches the whole database.

**Staff networks** ([operations](operations.md#staff-networks))
* A workspace may name the networks its staff work from. Staff on a people's credential (session, token,
  OAuth token, app password, app token, socket, sign-in) from elsewhere are refused where the request's
  context is built, after the zone, with `403` `network`, which names no network. API keys, SCIM keys and
  support access are not held to them; keys have their own.
* A staff sign-in from outside fails as a wrong password does, before any secret is read, without counting
  toward lockout and without using up a code. A setting that cannot be read refuses.
* Saving them in `enforce` needs the saver's own address inside; the operator can clear them.
* Sign-ins, second steps, failed and refused attempts of known accounts (capped at three an hour, then a
  summary), break-glass sign-ins, step-ups and refused step-ups, and sessions' ends are audit events, with address,
  browser, zone and method.
  Attempts for unknown addresses are only counted. No secret is ever in them.
* With `new_device_notice`, staff are told once per new device (user agent without versions) that their
  account signed in from it.
* Under enforced single sign-on, only the administrators `break_glass` names (all of them when unset) keep a
  password; the list must name at least one active administrator, and each such sign-in is its own audit event.
* Audit events can go to the operator's sink (signed batches, in order, at least once, one sender) and to a
  workspace's own webhooks on `audit.*` topics; never to a `*` webhook or an app's. The sink's secret is never
  logged or sent.
* A workspace may end browser sessions idle longer than `idle_minutes` (to within about two minutes); the
  session is revoked, not only refused. A socket's own rechecks are not use.

**Asking again, and who read it** ([operations](operations.md#asking-again-before-sensitive-work))
* `step_up` names entities whose changes, deletions, exports or reads need the person to have proved who they
  are in the last few minutes. It is checked where every record operation asks for its rights, after them;
  never per route. The proof is the browser session's, kept in the database; nothing the client sends claims
  it. A credential with no browser session has not stepped up. Keys and other clients that cannot step up are
  let through unless the rule says `keys: false`. A zone with `step_up: true` asks staff before any change and
  before reading a marked entity; zone and network refusals come first. A job keeps whether the request that
  queued it had stepped up. What cannot be read counts as marked.
* A step-up is proved with a passkey, the password (and authenticator code), or by signing in again at the single
  sign-on provider the person is linked to; the refusal lists which of these the person has (`ways`), and says
  plainly when there is none. Each proof is bound to the browser session and the person it is for, used once, and
  marks only that live session's step-up time, in the same transaction as its audit event (`stepped_up`); nothing
  here opens, extends or hands over a session. Where the workspace requires single sign-on of a person, a password
  or passkey proves nothing for them there.
* Passkey: a challenge of its own kind (a sign-in's or a registration's is not taken) naming the session and person,
  allowing only their credentials, user verification required, five minutes, taken once; then the sign-in's checks
  (relying party, origin, not framed, signature, counter).
* Signing in again: OpenID Connect `prompt=login` and `max_age=0`, SAML `ForceAuthn`; the answer must be the linked
  identity, pass every check a sign-in's answer passes, and state a sign-in (`auth_time`, `AuthnInstant`) made at
  most three minutes before it is checked and not before the step-up asked (two minutes allowed for the provider's
  clock). A SAML provider that states the time of its answer as `AuthnInstant` (Keycloak does) is trusted to have
  honoured `ForceAuthn`: the time cannot tell. Its flow is marked as a step-up's, bound to the session and person, and its browser binding is given to
  nobody: a sign-in's flow never confirms anyone and a step-up's never signs anyone in, links or makes an account.
  The proof reaches the page the person works on as a one-use code (32 random bytes, kept as a SHA-256), for that
  session and that host's origin, good for a minute; the page hands it to its dialog over a same-origin channel,
  tagged with a value the dialog made and the provider never sees, and the dialog takes nothing else.
* A refused step-up is `step_up_failed` on the trail, capped as failed sign-ins are; wrong passwords and codes still
  count toward the lockout. A passkey's and the provider's steps share the password step-up's limit; the routes are
  staff sign-in machinery (not served where a zone admits no staff, the provider's way back aside), and log no
  challenge, assertion, code or token.
* `record_reads` names entities whose reads are audit events of category `access`: who, when, which record or
  which query (fields and operators, never values), how many rows, the address and zone. An entity's app may declare
  the same in its definition, in force wherever the workspace's setting does not name that entity (its `off` stops
  it). A marked read whose event cannot be written fails. An unmarked read sends no statement more.

**Sites and devices** ([threat model](registry/threat-model.md), [authority](operations-authority.md))
* Ferrum never replaces a safety system, and a safety function never depends on it.
* Each device signs its requests with its own Ed25519 key. The server keeps public keys only. Enrollment
  codes are one-time and short-lived. Signatures carry a rising timestamp, so a replay fails.
* One gateway holds a domain at a time, under an epoch that only rises. Whatever a replaced holder says
  joins the history and changes nothing. Nothing fails over by itself.
* Operators with a role cannot edit a warehouse document they only scan against, and separation of
  duties is enforced where it matters: whoever wrote a revision does not approve it, whoever placed a
  hold does not release it, repaired does not mean returned to service.
* A definition from the platform runs on a gateway, so the gateway limits it: hosts by `allow`, ports
  to listen on by `listen`, programs to `drivers_dir`, certificates to its own folder, and serial ports
  to `/dev`. Taking anything from the platform at all is off until `managed: true`.
* A flow holds no code and cannot loop, is simulated and approved by someone else before it runs, and
  can only ask the ledger for a command. Simulation runs the code a gateway runs, on the platform,
  with nothing reaching a device.
* A release is believed only if a key the gateway was installed with signed it, and an old one cannot
  be replayed. Peers and relays carry signed requests and hold no platform secrets. Webhooks take a
  bearer token, compared by hash. Peers and webhooks are not encrypted: keep them on a segmented
  network.

**The assistant** ([operations](operations.md#the-assistant))
* It acts only as the signed-in person, through the same permission-checked tools as MCP clients
  and the REST API; it is never an administrator for someone who is not. App screens cannot call
  it, and guests and portal people do not have it.
* Every tool that is not read-only waits for the person's decision in the conversation; refused
  or unanswered calls never run. Record contents, mail and documents the tools read can carry text
  written to mislead a model (prompt injection): its instructions treat them as data, and the
  approval step is the boundary that holds when they do not.
* Tool inputs that stream from the model are parsed strictly and checked against each tool's
  schema before anything runs; a reply that was cut off or declined runs none of its calls.
* What goes to the model's API is limited to what the person could read; the key stays on the
  server; workspaces can turn the assistant off.
* An AI client at `/mcp` is held to the same policy, read the same way (`Assistant::ai_policy`): where the
  workspace turned the assistant off, `/mcp` answers `403`; what `assistant_egress` does not let go to an AI
  provider (internal entities, fields in a permission group, secrets) it does not read.

**Signing in**
* Passwords: Argon2id; at least 10 characters with three character classes; 5 failures lock the
  account for 15 minutes; sign-in attempts are rate limited per network (an IPv4 /24, an IPv6 /64) and workspace across
  replicas, a workspace or an address a caller names counting only once found or well formed (BD-86); an unknown email costs the same time as a known one.
* Sessions: a browser's is a session kept on the server, named by a signed cookie, lasting
  `session_days` (14 by default) and ended one by one; other clients get signed tokens (HMAC-SHA512,
  `jwt_expiration_seconds`, 8 hours by default). Both carry a token version: changing the password,
  "sign out everywhere", an administrator's two-factor reset and deactivation end every session.
* Passkeys (WebAuthn): the relying party is the host signed in on; registration needs a session that
  signed in or stepped up in the last ten minutes and asks for no attestation; every ceremony's
  challenge is random, kept server-side for five minutes and taken once; the client data must name
  the ceremony, the challenge and this site's origin, outside any other site's frame; the
  authenticator must report the person present and verified; signatures are checked with `ring`
  (ES256, RS256 of 2048 bits or more, Ed25519), and a signature counter that does not move on is
  refused as a possible copy. A credential belongs to one account in the cluster. A verified passkey
  counts as both factors.
* Ferrum accounts (shapes B and C; one sign-in for many workspaces): a workspace's account joins a
  Ferrum account only on proof that it is the person's: its own password (and its authenticator code
  when it has one), a code sent to its address, its workspace's single sign-on, or confirming when the
  Ferrum account's address was proven by a mailed code and that account has no authenticator app;
  never on a matching address alone. Joining is recorded in the workspace's audit trail. A Ferrum
  account made from a workspace's password takes that account's password hash, sealed authenticator
  secret (sealed again for the new account) and unused recovery codes, after a code mailed to the
  address. An account whose address is unproven (a server without mail) is told nothing about
  which workspaces have its address: every workspace shows it the same step, and the proofs fail.
  Sign-in hands over to a workspace's host as a one-use code (32 random bytes, kept as a SHA-256)
  for one membership and one host, good for a minute, checked again when taken (still active, still
  joined); the host accepts it only with the `state` it sent, kept in its own `__Host-` cookie, so no
  one else's sign-in lands in a browser (login CSRF), and answers without a referrer. Ports are
  refused in the host names of these steps over https. The Ferrum account's sessions and tokens work
  only on the accounts host, and no workspace's work there; it gets no API keys. Once joined, the
  workspace's own password and passkeys open nothing while the cluster signs in through accounts,
  for pages and API clients alike; "sign out everywhere" ends every session of the account and of
  each workspace it joined, raising their token versions (OAuth grants and tokens end too). The
  accounts host's pages cannot be framed by other sites. Unknown hosts are served nothing; custom
  domains under the cluster's own domain are refused, and `accounts`, `hooks`, `www` and `api` are
  no workspace's names.
* Browsers and released addresses: on a host of one workspace's, the bar's runtime remembers that
  workspace in the browser; if the host ever answers for another (a released address's next owner, a
  year on), everything the browser kept for the origin is cleared (local and session storage,
  IndexedDB, caches, service workers) before the page goes on. Signing out sends
  `Clear-Site-Data: "cache"` (not storage: offline work waits to be sent).
* Ferrum accounts across regions: a region vouches for its own accounts only, to the regions it lists,
  at their fixed callback address: a one-use, one-minute code bound to the asking host's PKCE
  challenge (S256), so only the server that started the sign-in, holding the verifier, can take it,
  server to server over TLS from the address in its own configuration (no redirects followed). The
  visited region keeps the `state` and verifier in a `__Host-` cookie, holds no credentials for the
  visiting account (password, two-factor sign-in and passkeys are refused there), and never lets a
  visitor take the address of an account of its own.
* Two-factor sign-in: TOTP secrets kept in the vault; each code accepted once; recovery
  codes stored as hashes; wrong codes count toward the lockout, and a correct password does not
  clear the count while the second step is pending; the ticket between the steps is no session;
  a workspace can require it, and then a session without it can only set it up.
* Single sign-on (OpenID Connect): authorization code flow with PKCE, a nonce, and a state bound
  to the browser that started it, used once within ten minutes; ID tokens checked against the
  provider's published keys (asymmetric algorithms only) for issuer, audience/authorized party,
  expiry and nonce; only email addresses the provider verified (or, for providers that do not say,
  within the domains the administrator listed); accounts linked to their identity at the provider,
  so the same address held later by someone else does not open them.
* Single sign-on (SAML 2.0, crates/saml): signatures checked by xmlsec1 (through samael) against the
  certificates in the provider's metadata, RSA or ECDSA with SHA-256 or better (no SHA-1), and only
  what a valid signature covers is read, so a signed element wrapped in forged ones proves nothing;
  metadata without a signing certificate is refused, as is metadata past its `validUntil`. An answer
  must be from the provider, in answer to a request of this workspace's still open (none unasked
  for), for this workspace's entity ID (an audience restriction is required) and its assertion
  consumer service, within its time window, with a bearer confirmation; it counts once, and a refused
  one uses the sign-in up. The provider posts to the server, which sends the browser on with a
  one-time code, only to an address of this server's own, and the browser that started the sign-in
  finishes it. SAML never says whether an address was checked, so a SAML provider needs its email
  domains listed. Each workspace signs its requests (RSA-SHA256) with a key of its own, made when
  first wanted, its private half kept in the vault, whose certificate its metadata publishes. A server
  built with SAML checks at `doctor` that xmlsec1 signs and verifies.
* SAML encrypted assertions (crates/saml/src/xmlenc.rs): opened by xmlsec1 with a workspace key kept
  for encryption alone (made, sealed and published like the signing key; replaced by a task, the old
  one accepted for 30 days). Encryption proves nothing about who wrote an assertion, since anyone can
  encrypt to a published key, so what is opened is trusted only under the provider's signature: the
  response's, covering the encrypted assertion, checked before anything is decrypted; or else the
  assertion's own inside the encryption. A response that carries a signature must have a good one over
  all of it: one covering less, or one that does not check, refuses it, with no fallback to the
  assertion's. Then every check a plain assertion gets. What reaches xmlsec1 is rebuilt from what was
  checked: AES-GCM for the data (AES-CBC only under a response signature already checked, so no
  changed ciphertext is ever decrypted, which is what padding oracles need), RSA-OAEP for its key
  (never PKCS#1 v1.5), cipher values inline only (nothing fetched), and the key named by us rather
  than by a certificate or reference the sender chose. Once a key is tried, every failure reads the
  same. Only what the linked xmlsec1 has is accepted, asked of it algorithm by algorithm; without
  AES-GCM and RSA-OAEP, encryption stays off (no key published, encrypted assertions
  refused). Run on xmlsec1 1.3.13; 1.2 (the release image's 1.2.37) checked by reading its source.
* SAML single logout (crates/kernel/src/saml_logout.rs), by the browser, both ways. Signing out ends
  the session at once, whatever the provider does; the logout request to the provider is signed, and
  its answer must be signed, answer a request of ours still open, and counts once. A provider's logout
  request must be signed by a certificate in its metadata (RSA with SHA-256 or better in a redirect's
  query, checked over the query as received; xmlsec1 for posted ones, reading only what the signature
  covers), name this workspace's logout service, be under ten minutes old, and is counted once by its
  ID; it ends only sessions that sign-ins through that provider opened for that NameID, so a NameID
  guessed or of another provider's ends nothing. No Ferrum cookie is involved, so it works in a frame
  or another tab and cannot be forged by a page. The NameID and session index are kept on the session
  row (personal data, going with it) and in a logout started here for ten minutes.
* API keys: a secret of 40 lowercase letters and digits (about 206 random bits), stored as SHA-256;
  OAuth access tokens last an hour, refresh tokens rotate.

**Programs beside Ferrum signing in through it** ([api](api.md#signing-in-to-programs-beside-ferrum-openid-connect))
* A program an installed app runs (its companion: the forge first) is an OpenID Connect client its app declares in its
  own code, for one workspace; nobody registers one over the internet, and dynamic registration never gives `openid`.
  Its secret is the app's own in the vault, made there and managed by the app (people's routes refuse to change it);
  Ferrum keeps only its SHA-256 digest and compares in constant time.
* The issuer is the address of the workspace the request came to; only addresses that serve one workspace's shell are
  issuers, and a code, an access token and a user-info are good only at the address they were asked at. A sandbox,
  a forwarding address, a shared host, the accounts and hooks hosts answer nothing. A client is unique within its
  workspace only, so a copy of a workspace never meets the original's; a sandbox has no client, whichever build made
  it. The stored setting `openid` turns all of it off at once.
* ID tokens are signed `EdDSA` by a key pair of the workspace's that the platform's vault made and holds (the private
  half never leaves it; `sign_at` names the version in the token); a rotation keeps the version before published for
  a day. The real Forgejo 17.0.1 does not check the signature at all (it trusts the TLS answer of the token endpoint:
  OpenID Connect Core 3.1.3.7, item 6) and accepts any `alg`: it checks the issuer against discovery, the audience,
  the expiry, and that the user-info's `sub` is the ID token's. Its safety therefore rests on TLS to the token
  endpoint and on the client's secret; relying parties that do check are given a key they can check with.
* A code goes only to a member holding the right the app names, through a live browser session of theirs; it is
  random, single-use, a minute long, and bound to its client, exact return address, PKCE S256 verifier and issuer. A
  code used twice stops the access token it gave. A nonce is never taken twice by a client. The access token is opaque
  and five minutes long, and only the user-info takes it. There is no refresh token.
* `auth_time` is when the person last proved who they are in that browser session; `amr` how, every proof given
  together (a password and the authenticator app's code: both). `max_age` and
  `prompt=login` are met only by the person confirming it is them again through the step-up, never assumed.
* The subject is random per person and workspace, kept, and says nothing else. A companion's own claims (the forge's
  account name) are its app's, and never one of the platform's.
* Leaving: once the browser session ends (signed out, revoked, idle, expired) or the person's access does (signed out
  everywhere, a new password, deactivated, deprovisioned, erased, the workspace suspended), their codes, access tokens
  and user-info are refused at once, and within 15 seconds the app is told once (`ferrum.companion.signed_out`). The
  companion's own session is the app's to end: Forgejo 17 has no call that ends one person's sessions, and keeps a
  session after its account's password changes; locking the account (`prohibit_login`) refuses its sessions at once,
  and lifting the lock lets the same sessions back in.
* The forge links a new subject to an existing account by its name and, failing that, by its email address, across
  every source it has: a real address in the claims would let a person of one workspace land in another's account of
  the same address. The forge's companion therefore gives an address only its own account has.

**Data**
* Secrets (secret fields such as mail passwords, two-factor secrets, single sign-on client
  secrets) are kept in the vault, each its owner's, bound to their record, and never appear in
  events, the audit log, exports or webhooks. An app reads only the secret fields its own packages
  declare (`Vault::field`).
* The audit trail is hash-chained (per record, with a daily anchor per workspace), and database
  triggers refuse any change to it but the redaction personal-data erasure makes, which keeps each
  event's place and hash. That holds against the application's other code paths, not against the
  role Ferrum connects as: it owns those tables and their triggers, so whoever holds it can rewrite
  rows, hashes and anchors alike. Tamper evidence against that role is the operator's audit sink, a
  copy out of its reach.
* API responses carry `Cache-Control: no-store`, so browsers keep neither stale nor private copies.
* Request logs record the path without the query string: queries carry WOPI tokens, OAuth and
  sign-on codes and signed grants.
* Online editing (Drive over WOPI): the editor gets a token bound to the workspace, the file, the
  person and ten hours. When the editor publishes a proof key, each call must also be signed with
  it.

**Input and output**
* SQL: values are always bound; identifiers come only from metadata and are quoted; filters,
  sorts and searches may use only fields the caller can read.
* Templates (prints, mail): MiniJinja with HTML auto-escaping and a fuel limit; print pages are
  served with a Content Security Policy that runs no script and loads nothing but inline styles
  and images, also when shown from the browser.
* E-invoices: the direct IRP connection signs in with the credentials RSA-encrypted under the
  IRP's public key and exchanges payloads AES-encrypted under the session key the IRP returns
  (its client secret and password are sealed secret fields); a signed QR code is checked for the
  invoice, its number and the seller, and for its signature: under the key the company names, or
  else, for codes NIC issued, under NIC's published signing keys (shipped in
  India's add-on, `addons/india/src/nic_keys` in ferrum-app-erp, verified against NIC's own signed
  sample).
* Outbound requests (webhooks, plugins, connections, identity providers, the IRP, push services): https, hosts
  resolved once and pinned, no redirects, time and size limits, and every resolved address refused when it is
  private, loopback, link-local (the cloud's metadata address), shared, multicast, reserved, benchmarking, or a v6
  form carrying one (mapped, IPv4-compatible, NAT64 `64:ff9b::/96`): one check for every way out,
  `ferrum_kernel::outbox::is_private`. Plugins reach only the hosts they declare; identity providers on a private network need
  `FERRUM_SSO_ALLOW_PRIVATE`; pushes go only to the browsers' push services
  (`FERRUM_PUSH_SERVICES`), whatever endpoint a subscription names.
* Plugins run as WebAssembly without ambient access, with CPU fuel, a memory cap, a host-call
  budget and a nesting limit; a failing plugin fails closed.
* Files: attaching one to a record needs the right to change the record; one tied to no record is served
  only to its uploader and administrators until a record they save names it, and a save may not name a
  file its saver could not download. Portal people's loose uploads are limited to 20 an hour.
* Request bodies, uploads, exports and list pages have size limits; database statements time out
  (15 s by default).

**Published lists** ([BD-15](builder/decisions.md#bd-15-published-lists), [api](api.md))
* A workspace may show some fields of some records to anyone without signing in, read only, at
  `/api/public/{workspace}/lists/{name}` (JSON, and CSV when offered) and `/public/{workspace}/lists/{name}`.
  Only the fields the list names are ever sent: never a record's id, owner or timestamps, and a link as
  the linked record's title. Its filter and order may use other fields; their values are not sent.
* What cannot be published is refused when the list is saved: email, phone, secret and attachment
  fields, tables, fields in a permission group, fields never exported, people's personal data a package
  declares (a field, or a whole entity), and links whose titles are any of these or that name a restricted
  entity. A later change that makes a listed field unpublishable drops it from the list; a filter field that
  goes takes the list down rather than widen it. A submittable entity's list shows submitted records only.
* No such workspace, an inactive one, no such list and a list taken down give one identical 404, so the
  address does not say which lists exist (the answer's timing still differs a little between a workspace
  that does not exist and one that does; that a workspace exists is not secret elsewhere either).
* Each request counts against the public limiter (per network and workspace) before any list is read; the
  query is capped at the list's limit (1000 rows at most) and a 5-second statement timeout; answers are
  cacheable for a minute, so a list taken down may be seen for up to a minute where it was cached.
* The page runs no script, fetches nothing (`default-src 'none'`, its own style by hash), escapes every
  value, cannot be framed and asks not to be indexed. CSV cells that a spreadsheet would run as a formula
  are made plain by the one guard the platform's CSV uses.

**Availability**
* Rate limits held in the database (sign-in, public endpoints, mail) work across replicas. The server's own limiters
  fall back to the replica's own count if the database is briefly unreachable (server/src/state.rs); the limit an
  app asks for (`Kernel::rate_limit`) fails closed instead, refusing the request with the database's error. Every client address has a request budget too
  (6000 a minute in a pool of replicas by default, each replica allowing its share), taken from the entry `FERRUM_PROXY_HOPS` from the
  right of `X-Forwarded-For`: when that matches the proxies in front, what a client writes there itself is never
  counted as its address. With none in front (0, as Compose sets it) the address is the connection's own, and the
  header is not read.
* Every user has a request budget (3000 a minute in a pool of replicas by default, across all their
  sessions and API keys): a runaway script with a valid token is slowed down to `429`s instead of
  slowing everyone down.
* Replicas are stateless (PostgreSQL, S3), behind a pod disruption budget and an autoscaler;
  background loops retry with backoff.

**Browser**
* The web app's Content Security Policy allows scripts only from its own bundle; responses carry
  `X-Content-Type-Options: nosniff`, a referrer policy and same-origin framing. What a plugin or an app's site answers
  (`/api/ext/…`, `/api/public/…`, `/api/app/…`, `/api/site/…`) is never sniffed and, unless it is JSON or an attachment,
  goes out under the sandbox policy stored files get, so it runs no script with the session of whoever opens it; only a
  native app's page may declare a policy of its own, and a plugin's own policy, framing and cookies are dropped
  (`contain` in server/src/controllers/system.rs). The public ones that name a workspace answer on that workspace's
  hosts, hosts of no workspace and the address callbacks are given (`FERRUM_HOOKS_HOST`, else `PUBLIC_URL`'s host),
  never on another workspace's own host or the accounts host (`Shell::answers_for`). Served over HTTPS (`PUBLIC_URL`
  https), every answer, whichever part of the server made it, carries `Strict-Transport-Security: max-age=31536000;
  includeSubDomains`; over plain http none does. A browser's session
  travels in the `__Host-ferrum` cookie (`ferrum_session` on a plain-http development server): `HttpOnly`,
  `SameSite=Lax`, `Secure`, `Path=/` (server/src/shell.rs); other clients send a token in the
  `Authorization` header. Against cross-site request forgery, a request the cookie authenticates may
  change something only when `Sec-Fetch-Site` says `same-origin` (`same-site` is refused: sibling
  workspace hosts are one site), or, without that header, when `Origin` names this host (`may_change`).
* Notifications on devices (Web Push, [operations](operations.md#notifications-on-devices-web-push)):
  each message is encrypted for the one device (RFC 8291), so the push service carries what it
  cannot read, and signed with the server's VAPID key, kept in the vault. A device's
  subscription belongs to its browser session and ends with it (signing out there or everywhere,
  the person made inactive); someone acting as another person cannot subscribe to their
  notifications; a subscription another person's browser session registered last is theirs. The
  core worker opens only addresses on its own host, and has no fetch handler.

## AI agents

An agent is a record one member owns; its key or OAuth token opens only the agent, never its owner, and only on MCP and
the agents' own routes. Each request it makes is its owner's rights as they stand now, narrowed by its grants (never
more than its owner, never an administrator), its data policy and its limits. **Agents are off in every workspace until
an administrator turns them on** (the workspace setting `agents.enabled`); the operator can shut them out of a whole
installation at run time (`Kernel::close_agents`).

* **The gate.** Every change an agent asks for goes through the agents' gate, which reads what the call is (its
  classes, from the operation's declaration and what reacts to its events) and decides by the workspace's table: it
  runs at once in one transaction, waits for a person, or is refused. Nothing reaches outside the installation before
  the change commits; a read reaches nothing outside at all.
* **People decide at a screen.** A request that waits is decided only by a person in a browser session: never a key
  (the owner's own included), an agent, a job, an automation or the assistant. What was shown is what is approved: the
  request's digest pins the input, the record and its files, the amount, the operation as installed and, for money and
  decisions, the workspace's configuration and day; a change to any of them, or to the agent, refuses or fails the
  approval. When a role approves, the agent's owner does not, not even standing in.
* **Money.** An agent moves money only in a currency where it has a ceiling, within its ceiling per call and per day,
  counted in the call's transaction under a row lock; an approved request moves no more than was shown. Money tables
  of apps are fenced: a row written during an agent's work outside an operation that says it moves money is refused.
* **Secrets.** A waiting request's secret parameters and secret field values are sealed in the vault, never kept in the
  request, and go from the vault when it ends.
* **The fences.** During an agent's call only the kernel's writers write records, jobs and events, and only in the
  call's own transaction (database triggers); its queued work waits while it is paused or agents are off, and ends when
  it is revoked.

[docs/operations.md](operations.md), *AI agents*, says how an administrator turns agents on, what is built, and every
refusal an agent can receive; [docs/registry/threat-model.md](registry/threat-model.md) the threats.

## The native shell

The iOS and Android shells sign in as RFC 8252 asks: in the system browser (passwords, passkeys, single sign-on and the
accounts host all happen there), with PKCE, to the operator's first-party OAuth client (`app:{name}`, registered by
the operator; never an app page's `app:{app}:{workspace}` client nor anyone's third-party client). They then trade the
access token at `POST /api/auth/native/session` for an ordinary browser session cookie on the workspace's host: a
device session like any other, recorded as a `native` sign-in, listed with its user agent and revocable. One access
token opens one session, and only while the client's grant to the person stands; revoking that grant ends the sessions
it opened. An API key,
a support key acting as someone, an app token, an agent's token, a host in its leaving period get nothing; staff where
the zone admits none are answered as a bad token; the login limiter slows repeats. Nothing is typed into the web view.
Notifications to the shells go through a relay the operator runs and lists in `push_services` with a leading `+`,
added to the browsers' own push services; the platform names no relay.

## Review, 2026-10-30

Scope: passwords, two-factor sign-in, single sign-on, API keys and OAuth; tenancy and permissions;
outbound requests; templates and prints; plugins and the Commerce payment gateways (signatures,
replays, idempotency); uploads; dependency advisories (`cargo audit` in CI, `npm audit`: none).

Known and accepted:
* NIC rotates its QR signing keys (the shipped ones run to 1 May 2027). A code under a NIC key a
  release does not know is refused when entered by hand, until NIC's new key is added to
  `nic_keys` or entered as the company's IRP QR key. From the direct connection, where the code
  comes straight from the IRP, it is recorded and the gap logged so invoicing does not stop. A
  private IRP's codes are checked only when the company enters that IRP's key.
* The bearer token a page is given beside its cookie (unless it asks for the cookie alone) is
  readable by script on the app's origin; the Content Security Policy is what keeps foreign script out.
* SAML: no artifact binding and no back-channel (SOAP) logout, so a provider that logs out only that
  way, or a person who closed the browser, leaves the other side's session to end by itself; logout
  requests with an encrypted NameID are refused; and a sign-in API client given a bearer token (not a
  browser session) is not ended by the provider's logout. The SP-started logout carries the NameID's
  value and format, not its qualifiers, which a provider that checks them may refuse. Single logout
  needs the page to follow the address `POST /api/auth/logout` gives (the bar and the portal do;
  another client signs out here only). Neither workspace key
  rotates by itself (the signing key is good for ten years; the encryption key is replaced by a task),
  and encryption and logout have been checked against the repository's own test identity provider
  and, in CI, Keycloak, not yet against AD FS, Entra ID, Okta or Shibboleth.
* Workspace administrators author print templates (sandboxed as above), automations and roles:
  they are trusted with their workspace.

## Programs and the per-app switch (A11 2.5, 2.6.1; API-3b)

- Every program's context (a key, a bare token, an OAuth token, an agent) is narrowed to the apps the workspace's API
  access leaves open (`Kernel::request_ctx_held`, `api::switched`): one limit every read and write path already asks.
- The app's own work for a program's or an outside caller's request is held by `api::reach`, which reads the request's
  mark (set only by the platform), never the context: nothing of an app switched off; for an outside caller, a floor
  operation only where the floor entity's own package lists it in `called_for_outside`, for a record the caller holds.
- Opening an app, an integration's key: an administrator at a screen, confirming that very change once
  (`controls::confirm_change`, table `change_confirmation`). Keys, agents, automations, jobs and an app's calls are
  never at a screen.
- A secret key is shown once and kept only as a SHA-256 digest; a narrowed key never reaches more than its owner.
- A payer is sent back only to `https` on a host of the workspace, the installation's public host, or an origin of the
  calling publishable key (`Kernel::return_allowed`).
