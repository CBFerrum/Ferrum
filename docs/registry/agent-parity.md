# Agent parity

Every change an app makes to data on a person's request goes through a declared operation: a record operation or an
action with a contract, run through the kernel's record pipeline or the gate, so that an agent can do what a screen does
by the same operation (docs/app-contract.md, docs/guides/06). `scripts/agent_parity.py` keeps this file true: CI fails
on a write route or an action the tables lack, a row the code no longer has, a row without a kind, or more debt than the
numbers below allow. `--write` rewrites the tables from the code, keeps each kind given, writes `unclassified` for a new
route (which fails until a person gives it a kind), and lowers the two numbers to today's counts; it never raises them.

A route is listed when it writes: every write route of the platform's controllers, and every arm of an app's `Site` that
reaches a write (the kernel's record calls, the outbox, SQL that inserts, updates or deletes), whether or not it also
calls the gate: a route that runs an operation and then writes something of its own does what an agent would not. Hooks,
event sinks, upkeep and jobs are not routes: an agent triggers them by the same operation a person does.

| Kind | Meaning | Debt |
|---|---|---|
| `operation: <capability or tool>` | the same kernel call as a catalog operation (`*.create`, `*.update`, `*.delete`, `*.submit`, `*.cancel`, `*.<action>`, `*.transition.<action>`) or a named MCP tool | no |
| `identity` | sign-in, sessions, passkeys, OAuth, SAML, SCIM | no |
| `protocol: <name>` | a protocol an outside program speaks: DAV, WOPI, an inbound provider webhook, `/mcp` itself | no |
| `public` | anonymous visitors on `/api/site/…` or signed links | no |
| `portal` | outside people signed in to the portal acting on their own records | no |
| `administration` | platform configuration (settings, users, roles, vault, apps): people's only, as an agent is never an administrator and its routes reach none of it | no |
| `collaboration` | comments, assignments, tags, follows on any record | no |
| `debt` | must become an operation; the allowed number only falls | yes |

The tables shrink when a route's writes move into an action with a contract that the route invokes, and when an action
gets a contract with `effect`, `returns` and `completion` (the recipe in docs/guides/06). The next `--write` lowers the
numbers.

The kinds were given by hand on 18 November 2026: each platform route by its controller and handler (a person's own
notifications, preferences, saved views and away state counted as collaboration; the record routes an agent has no tool
for yet, imports, bulk changes, merges, approvals, mailing a record, printing labels, files and jobs, as debt); each app
route by who calls it (anonymous visitors, portal people, an outside program) and as debt otherwise, but for
Intelligence's feedback and accept routes, which make the record calls themselves.

Agents (gapclose/design/A2-A3-agents.md 2.3) add two tables. "Operations not classified for agents" lists `record` for
each entity whose `agent` block lacks `money`, `decides` or `sends`, and each action the catalog shows (hidden ones with a
contract included) whose contract has no `agent` with `money`, `destructive` and `decides`; an agent's call of any of them
waits for a person. "Doors outside the kernel" lists an app's code that reaches past the kernel's checks: SQL writing an
entity's table, a plain `tokio::spawn`, a client of its own (HTTP, socket, SMTP, IMAP), `Db.pool`, the agents' marks, a
sink or job kind without `agent_classes`, a `sends` entity whose records no code takes through `restore_record` or that
is selected without `ferrum_agent_free`, and a table its SQL makes that neither `money_tables` nor `plain_tables` names (a
door is known by its app, file and kind: a line that moves is no news). Their numbers only fall, as the two above do;
`--app` also lists the app's `sends: false` entities for review, first those its code selects by a state beside a door.

Routes in debt allowed: 148
Actions without a contract allowed: 595
Unclassified operations allowed: 1478
Doors outside the kernel allowed: 344

## Routes

| Where | Method | Route | Handler | Kind |
|---|---|---|---|---|
| `assets:src/ops.rs` | POST | `["lockouts", id, "return"]` | `return_to_service` | debt |
| `assets:src/ops.rs` | POST | `["lockouts"]` | `lock` | debt |
| `assets:src/ops.rs` | POST | `["requests", id, "repaired"]` | `repaired` | debt |
| `bookings:src/site.rs` | POST | `["book"]` | `throttle` | public |
| `bookings:src/site.rs` | POST | `["manage", tok, "cancel"]` | `throttle` | public |
| `bookings:src/site.rs` | POST | `["manage", tok, "reschedule"]` | `throttle` | public |
| `campaigns:src/public.rs` | POST | `["confirm", token]` | `confirm` | public |
| `campaigns:src/public.rs` | POST | `["reconfirm", token]` | `reconfirm` | public |
| `campaigns:src/public.rs` | POST | `["subscribe", form]` | `subscribe` | public |
| `campaigns:src/public.rs` | POST | `["u", token]` | `unsubscribe` | public |
| `campaigns:src/public.rs` | POST | `["webhooks", "bounces"]` | `webhook` | protocol: a mail provider's bounce webhook |
| `commerce:src/site.rs` | DELETE | `["cart", "codes", code]` | `cart_op` | public |
| `commerce:src/site.rs` | DELETE | `["cart", "coupon"]` | `cart_op` | public |
| `commerce:src/site.rs` | DELETE | `["cart", "items", line]` | `cart_op` | public |
| `commerce:src/site.rs` | POST | `["cart", "items"]` | `cart_op` | public |
| `commerce:src/site.rs` | POST | `["cart"]` | `create_cart` | public |
| `commerce:src/site.rs` | POST | `["checkout"]` | `checkout::checkout` | public |
| `commerce:src/site.rs` | POST | `["desk", "change-preview"]` | `edit::preview` | debt |
| `commerce:src/site.rs` | POST | `["desk", "refund-plan"]` | `refund::plan` | debt |
| `commerce:src/site.rs` | POST | `["items", slug, "reviews"]` | `catalog::submit_review` | public |
| `commerce:src/site.rs` | POST | `["items", slug, "stock-alert"]` | `load` | public |
| `commerce:src/site.rs` | POST | `["orders", "pay"]` | `pay` | public |
| `commerce:src/site.rs` | POST | `["orders", number, "pay"]` | `pay` | portal |
| `commerce:src/site.rs` | POST | `["orders", number, "reorder"]` | `load` | portal |
| `commerce:src/site.rs` | POST | `["subscriptions", number, "cancel"]` | `subscriptions::cancel` | portal |
| `commerce:src/site.rs` | POST | `["subscriptions", number, "pay"]` | `load` | portal |
| `commerce:src/site.rs` | PUT | `["cart", "coupon"]` | `cart_op` | public |
| `commerce:src/site.rs` | PUT | `["cart", "shipping"]` | `cart_op` | public |
| `commerce:src/site.rs` | PUT/PATCH | `["cart", "details"]` | `cart_op` | public |
| `commerce:src/site.rs` | PUT/PATCH | `["cart", "items", line]` | `cart_op` | public |
| `comms:src/calendar.rs` | DELETE | `["events", e]` | `shared_delete` | debt |
| `comms:src/calendar.rs` | DELETE | `f` | `delete_tx` | debt |
| `comms:src/calendar.rs` | PATCH | `["events", e]` | `shared_edit` | debt |
| `comms:src/calendar.rs` | PATCH/DELETE | `["calendars", c]` | `crate::calendars::change` | debt |
| `comms:src/calendar.rs` | POST | `["calendars"]` | `crate::calendars::change` | debt |
| `comms:src/calendar.rs` | POST | `["events", e, "proposals", p]` | `crate::proposals::decide` | debt |
| `comms:src/calendar.rs` | POST | `["events", e, "propose"]` | `crate::proposals::propose` | debt |
| `comms:src/calendar.rs` | POST | `["events", e, "rsvp"]` | `rsvp` | debt |
| `comms:src/calendar.rs` | POST | `["events"]` | `create_event` | debt |
| `comms:src/calendar.rs` | POST | `["import"]` | `import` | debt |
| `comms:src/calendar.rs` | POST | `["subscriptions", c, "refresh"]` | `crate::calendars::refresh` | debt |
| `comms:src/calendar.rs` | POST | `["subscriptions"]` | `crate::subscribe::subscribe` | debt |
| `comms:src/calendar.rs` | POST | `_` | `util::doc_id` | debt |
| `comms:src/calendar.rs` | PUT | `["hours"]` | `crate::hours::handle` | debt |
| `comms:src/calendars.rs` | DELETE | `Some(id)` | `mine` | debt |
| `comms:src/calendars.rs` | PATCH | `Some(id)` | `mine` | debt |
| `comms:src/calendars.rs` | POST | `None` | `fields` | debt |
| `comms:src/chat.rs` | DELETE | `["messages", m]` | `delete` | debt |
| `comms:src/chat.rs` | PATCH | `["channels", c]` | `update_channel` | debt |
| `comms:src/chat.rs` | PATCH | `["messages", m]` | `edit` | debt |
| `comms:src/chat.rs` | POST | `["channels", c, "join"]` | `join` | debt |
| `comms:src/chat.rs` | POST | `["channels", c, "leave"]` | `leave` | debt |
| `comms:src/chat.rs` | POST | `["channels", c, "members"]` | `change_members` | debt |
| `comms:src/chat.rs` | POST | `["channels", c, "messages"]` | `post` | debt |
| `comms:src/chat.rs` | POST | `["channels", c, "read"]` | `mark_read` | debt |
| `comms:src/chat.rs` | POST | `["channels"]` | `create_channel` | debt |
| `comms:src/chat.rs` | POST | `["direct"]` | `direct` | debt |
| `comms:src/chat.rs` | POST | `["read-all"]` | `mark_all_read` | debt |
| `comms:src/chat.rs` | PUT | `["channels", c, "notify"]` | `set_notify` | debt |
| `comms:src/dav.rs` | DELETE | `"DELETE" => delete(k, ctx, req, &res).await,` | `?` | protocol: DAV |
| `comms:src/dav.rs` | PUT | `"PUT" => put(k, ctx, req, &res).await,` | `?` | protocol: DAV |
| `comms:src/hours.rs` | PUT | `Some(body)` | `from_body` | debt |
| `comms:src/meet.rs` | DELETE | `["room", id, "guest-link"]` | `guest_link` | debt |
| `comms:src/meet.rs` | POST | `["room", id, "guest-link"]` | `guest_link` | debt |
| `comms:src/meet.rs` | POST | `["rooms"]` | `new_room` | debt |
| `comms:src/meet.rs` | POST | `[kind, id, "recordings", rec, "stop"]` | `stop_recording` | debt |
| `comms:src/meet.rs` | POST | `[kind, id, "recordings"]` | `start_recording` | debt |
| `comms:src/meet.rs` | POST | `[kind, id, "token"]` | `server` | debt |
| `comms:src/meet.rs` | POST | `[kind, id, "transcript"]` | `said` | debt |
| `comms:src/rooms.rs` | DELETE | `[id]` | `parse` | debt |
| `comms:src/rooms.rs` | PATCH | `[id]` | `parse` | debt |
| `comms:src/rooms.rs` | POST | `[]` | `util::body_json` | debt |
| `comms:src/rooms.rs` | POST/PATCH/DELETE | `(m, rest) if ["POST", "PATCH", "DELETE"].contains(&m) => {` | `?` | debt |
| `comms:src/site.rs` | DELETE | `["domain", "senders", who]` | `mailadmin::remove_sender` | debt |
| `comms:src/site.rs` | POST | `["communications", c, "retry"]` | `retry` | debt |
| `comms:src/site.rs` | POST | `["communications", c, "seen"]` | `mail::mark_seen` | debt |
| `comms:src/site.rs` | POST | `["domain", "senders"]` | `mailadmin::add_sender` | debt |
| `comms:src/site.rs` | POST | `["inbound", token]` | `inbound::webhook` | protocol: a mail provider's inbound webhook |
| `comms:src/site.rs` | POST | `["meet", "guest"]` | `meet::guest` | public |
| `comms:src/site.rs` | POST | `["rsvp"]` | `calendar::answer` | public |
| `comms:src/site.rs` | POST | `["send"]` | `mail::send` | debt |
| `comms:src/webmail.rs` | POST | `["file"]` | `file` | debt |
| `comms:src/webmail.rs` | POST | `["itip"]` | `itip::from_message` | debt |
| `comms:src/webmail.rs` | POST | `["jmap"]` | `jmap` | protocol: JMAP |
| `comms:src/webmail.rs` | POST | `["unsubscribe"]` | `unsubscribe` | debt |
| `comms:src/webmail.rs` | POST | `["upload", account]` | `send` | debt |
| `comms:src/webmail.rs` | PUT | `["filing", "private"]` | `arrivals::set_private` | debt |
| `comms:src/webmail.rs` | PUT | `["filing"]` | `arrivals::set_filing` | debt |
| `control:src/site.rs` | POST | `"case", Some(u)` | `case` | portal |
| `control:src/site.rs` | POST | `"partner/onboard", Some(u)` | `onboard` | portal |
| `control:src/site.rs` | POST | `"report", _` | `report` | public |
| `drive:src/office.rs` | POST | `false, op` | `lock` | protocol: WOPI |
| `drive:src/office.rs` | POST | `true, "PUT"` | `put_file` | protocol: WOPI |
| `drive:src/sharing.rs` | POST | `["links", token, "unlock"]` | `unlock` | public |
| `drive:src/site.rs` | POST | `["adopt"]` | `tree::ensure_space` | debt |
| `drive:src/site.rs` | POST | `["editor", file, "lock"]` | `crate::office::browser_lock` | debt |
| `drive:src/site.rs` | POST | `["editor", file]` | `crate::office::launch` | debt |
| `drive:src/site.rs` | POST | `["editor", file]` | `crate::office::launch_browser` | debt |
| `drive:src/site.rs` | POST | `["files", file, "images"]` | `crate::images::upload` | debt |
| `drive:src/site.rs` | POST | `["files", file, "versions"]` | `files::store` | debt |
| `drive:src/site.rs` | POST | `["presence", file]` | `crate::collab::heartbeat` | collaboration |
| `drive:src/site.rs` | POST | `[verb @ ("upload" \| "new")]` | `tree::ensure_space` | debt |
| `edge:src/portal.rs` | POST | `["alarms", id, "acknowledge"]` | `acknowledge` | portal |
| `edge:src/site.rs` | DELETE | `["boards", id, "share"]` | `set_share` | debt |
| `edge:src/site.rs` | DELETE | `["definitions", id, "provisioning"]` | `allow_joining` | debt |
| `edge:src/site.rs` | DELETE | `["devices", id, "credentials"]` | `revoke` | debt |
| `edge:src/site.rs` | POST | `"config"` | `gateway_config` | protocol: the Edge gateway's |
| `edge:src/site.rs` | POST | `"ingest"` | `ingest` | protocol: the Edge gateway's |
| `edge:src/site.rs` | POST | `["alarms", id, "acknowledge"]` | `crate::alarms::acknowledge` | debt |
| `edge:src/site.rs` | POST | `["alarms", id, "assign"]` | `crate::alarms::assign` | debt |
| `edge:src/site.rs` | POST | `["alarms", id, "clear"]` | `crate::alarms::clear` | debt |
| `edge:src/site.rs` | POST | `["alarms", id, "note"]` | `crate::alarms::comment` | debt |
| `edge:src/site.rs` | POST | `["alarms", id, "shelve"]` | `crate::alarms::shelve` | debt |
| `edge:src/site.rs` | POST | `["boards", "data"]` | `crate::data::board` | debt |
| `edge:src/site.rs` | POST | `["boards", id, "share"]` | `share` | debt |
| `edge:src/site.rs` | POST | `["charging", id, "settle"]` | `crate::charging::settle` | debt |
| `edge:src/site.rs` | POST | `["definitions", "try"]` | `may` | debt |
| `edge:src/site.rs` | POST | `["definitions", id, "provisioning"]` | `allow_joining` | debt |
| `edge:src/site.rs` | POST | `["devices", "claim"]` | `fleet::claim` | debt |
| `edge:src/site.rs` | POST | `["devices", "import"]` | `fleet::import` | debt |
| `edge:src/site.rs` | POST | `["devices", id, "credentials"]` | `credentials` | debt |
| `edge:src/site.rs` | POST | `["devices", id, "token"]` | `new_token` | debt |
| `edge:src/site.rs` | POST | `["fleet", "command"]` | `fleet::command` | debt |
| `edge:src/site.rs` | POST | `["fleet", "desired"]` | `fleet::desire` | debt |
| `edge:src/site.rs` | POST | `["flows", "try"]` | `may` | debt |
| `edge:src/site.rs` | POST | `["flows", id, "simulate"]` | `simulate_flow` | debt |
| `edge:src/site.rs` | POST | `["solutions", "install"]` | `crate::bundles::install` | debt |
| `edge:src/site.rs` | POST | `["strangers", "claim"]` | `claim` | debt |
| `edge:src/site.rs` | PUT | `["devices", id, "desired"]` | `desire` | debt |
| `education:src/site.rs` | POST | `["apply"]` | `apply` | public |
| `erp:addons/gb/src/mtd.rs` | POST | `["returns", rid, "file"]` | `parse` | debt |
| `erp:addons/mes/src/lib.rs` | POST | `["revisions", revision, "approve"]` | `runs::approve` | debt |
| `erp:addons/mes/src/lib.rs` | POST | `["runs", run, "events"]` | `runs::record` | debt |
| `erp:addons/mes/src/lib.rs` | POST | `["runs", run, "materials"]` | `runs::confirm_materials` | debt |
| `erp:addons/mes/src/lib.rs` | POST | `["runs", run, "release"]` | `runs::release` | debt |
| `erp:addons/quality/src/lib.rs` | POST | `["capa", id, "verify"]` | `verify_capa` | debt |
| `erp:addons/quality/src/lib.rs` | POST | `["holds", id, "release"]` | `release` | debt |
| `erp:addons/quality/src/lib.rs` | POST | `["ncr", id, "disposition"]` | `decide` | debt |
| `erp:addons/wms/src/site.rs` | POST | `["billing"]` | `billing::bill` | debt |
| `erp:addons/wms/src/site.rs` | POST | `["counts", id, "approve"]` | `counts::approve` | debt |
| `erp:addons/wms/src/site.rs` | POST | `["counts", id, "enter"]` | `counts::enter` | debt |
| `erp:addons/wms/src/site.rs` | POST | `["counts", id, "finish"]` | `counts::finish` | debt |
| `erp:addons/wms/src/site.rs` | POST | `["counts", id, "start"]` | `counts::start` | debt |
| `erp:addons/wms/src/site.rs` | POST | `["inbound", id, "close"]` | `inbound::close` | debt |
| `erp:addons/wms/src/site.rs` | POST | `["inbound", id, "scan"]` | `inbound::scan` | debt |
| `erp:addons/wms/src/site.rs` | POST | `["inbound", id, "settle"]` | `inbound::settle` | debt |
| `erp:addons/wms/src/site.rs` | POST | `["inbound", id, "unknown"]` | `inbound::unknown` | debt |
| `erp:addons/wms/src/site.rs` | POST | `["positions", "move"]` | `may` | debt |
| `erp:addons/wms/src/site.rs` | POST | `["positions", "status"]` | `may` | debt |
| `erp:addons/wms/src/site.rs` | POST | `["returns", id, "dispose"]` | `returns::dispose` | debt |
| `erp:addons/wms/src/site.rs` | POST | `["returns", id, "receive"]` | `returns::receive` | debt |
| `erp:addons/wms/src/site.rs` | POST | `["shipments", id, "hand-over"]` | `shipping::hand_over` | debt |
| `erp:addons/wms/src/site.rs` | POST | `["shipments", id, "verify"]` | `shipping::verify` | debt |
| `erp:addons/wms/src/site.rs` | POST | `["tasks", id, "cancel"]` | `tasks::cancel` | debt |
| `erp:addons/wms/src/site.rs` | POST | `["tasks", id, "confirm"]` | `tasks::confirm` | debt |
| `erp:addons/wms/src/site.rs` | POST | `["tasks", id, "recover"]` | `tasks::recover` | debt |
| `erp:addons/wms/src/site.rs` | POST | `["tasks", id, "release"]` | `tasks::release` | debt |
| `field-service:src/site.rs` | POST | `None, ["requests"]` | `public_request` | public |
| `forms:src/site.rs` | POST | `["f", slug, "responses"]` | `submit` | public |
| `government:src/site.rs` | POST | `["portal", "applications", a, "appeal"]` | `act` | portal |
| `government:src/site.rs` | POST | `["portal", "applications", a, "documents"]` | `attach` | portal |
| `government:src/site.rs` | POST | `["portal", "applications", a, "submit"]` | `act` | portal |
| `government:src/site.rs` | POST | `["portal", "applications", a, "withdraw"]` | `act` | portal |
| `government:src/site.rs` | POST | `["portal", "applications"]` | `draft` | portal |
| `government:src/site.rs` | POST | `["portal", "cases"]` | `raise` | portal |
| `government:src/site.rs` | POST | `["portal", "permits", p, "renew"]` | `renew` | portal |
| `healthcare:src/site.rs` | POST | `["book"]` | `throttle` | public |
| `healthcare:src/site.rs` | POST | `["manage", tok, "cancel"]` | `throttle` | public |
| `healthcare:src/site.rs` | POST | `["portal", "cancel"]` | `cancel_mine` | portal |
| `healthcare:src/site.rs` | POST | `["portal", "consent"]` | `consent` | portal |
| `helpdesk:src/site.rs` | POST | `["portal", "articles", a, "vote"]` | `vote` | portal |
| `helpdesk:src/site.rs` | POST | `["portal", "tickets", t, "rating"]` | `rate` | portal |
| `helpdesk:src/site.rs` | POST | `["portal", "tickets", t, "replies"]` | `reply` | portal |
| `helpdesk:src/site.rs` | POST | `["portal", "tickets"]` | `raise` | portal |
| `hospitality:src/site.rs` | POST | `["book"]` | `throttle` | public |
| `hospitality:src/site.rs` | POST | `["manage", tok, "cancel"]` | `throttle` | public |
| `hr:src/site.rs` | POST | `["careers", o, "apply"]` | `apply` | public |
| `intelligence:src/site.rs` | POST | `"ask"` | `ask` | debt |
| `intelligence:src/site.rs` | POST | `"feedback"` | `body` | operation: *.create |
| `intelligence:src/site.rs` | POST | `path` | `trim_start_matches` | operation: *.accept |
| `live:src/site.rs` | POST | `["broadcasts", id, rest @ ..]` | `session::watch` | debt |
| `lms:src/lti.rs` | POST | `["scores"]` | `record_score` | protocol: LTI |
| `lms:src/site.rs` | POST | `["lti", "token"]` | `lti::token` | protocol: LTI |
| `lms:src/xapi.rs` | DELETE | `sid` | `sqlx::query` | protocol: xAPI |
| `lms:src/xapi.rs` | PUT/POST | `"PUT" \| "POST" => {` | `?` | protocol: xAPI |
| `lms:src/xapi.rs` | PUT/POST | `Some(sid)` | `header` | protocol: xAPI |
| `metrics:src/site.rs` | POST | `"import/wren"` | `crate::wren::import` | debt |
| `ops:src/site.rs` | POST | `"enroll"` | `identity::enroll` | protocol: a device's enrolment and sync |
| `ops:src/site.rs` | POST | `"sync"` | `identity::verify` | protocol: a device's enrolment and sync |
| `ops:src/site.rs` | POST | `["acceptance", run, "steps", step]` | `device_site` | debt |
| `ops:src/site.rs` | POST | `["authority", "pool"]` | `authority::pool` | debt |
| `ops:src/site.rs` | POST | `["authority", "transfer"]` | `device_site` | debt |
| `ops:src/site.rs` | POST | `["commands", id, act @ ("approve" \| "refuse" \| "cancel" \| "reconcile")]` | `command_site` | debt |
| `ops:src/site.rs` | POST | `["commands"]` | `body` | debt |
| `ops:src/site.rs` | POST | `["devices", id, "acceptance"]` | `device_site` | debt |
| `ops:src/site.rs` | POST | `["devices", id, "enrollment"]` | `device_site` | debt |
| `ops:src/site.rs` | POST | `["devices", id, "lifecycle"]` | `device_site` | debt |
| `ops:src/site.rs` | POST | `["operators", "pin"]` | `site_open` | debt |
| `pos:src/site.rs` | POST | `["approve"]` | `approve` | debt |
| `pos:src/site.rs` | POST | `["exchange"]` | `crate::invoice::exchange` | debt |
| `pos:src/site.rs` | POST | `["pin"]` | `crate::limits::set_pin` | debt |
| `pos:src/site.rs` | POST | `["reprint"]` | `crate::receipt::reprint` | debt |
| `pos:src/site.rs` | POST | `["send"]` | `crate::receipt::send` | debt |
| `property:src/site.rs` | POST | `["portal", "requests"]` | `raise` | portal |
| `retail:src/site.rs` | POST | `["portal", "reports"]` | `report` | portal |
| `server/src/controllers/accounts.rs` | POST | `/api/accounts/code` | `send_code` | identity |
| `server/src/controllers/accounts.rs` | POST | `/api/accounts/continue` | `proceed` | identity |
| `server/src/controllers/accounts.rs` | POST | `/api/accounts/join` | `join` | identity |
| `server/src/controllers/accounts.rs` | POST | `/api/accounts/join/code` | `join_code` | identity |
| `server/src/controllers/accounts.rs` | POST | `/api/accounts/password` | `set_password` | identity |
| `server/src/controllers/accounts.rs` | POST | `/api/accounts/region-token` | `region_token` | identity |
| `server/src/controllers/accounts.rs` | POST | `/api/accounts/sign-in` | `sign_in` | identity |
| `server/src/controllers/accounts.rs` | POST | `/api/accounts/sign-in/second-factor` | `second_factor` | identity |
| `server/src/controllers/accounts.rs` | POST | `/api/accounts/sign-in/verify` | `verify` | identity |
| `server/src/controllers/accounts.rs` | POST | `/api/accounts/sign-out-everywhere` | `sign_out_everywhere` | identity |
| `server/src/controllers/accounts.rs` | POST | `/api/accounts/signup` | `sign_up` | identity |
| `server/src/controllers/accounts.rs` | POST | `/api/accounts/signup/code` | `signup_code` | identity |
| `server/src/controllers/accounts.rs` | POST | `/api/accounts/sso/finish` | `sso_finish` | identity |
| `server/src/controllers/accounts.rs` | POST | `/api/accounts/step-up` | `step_up_answer` | identity |
| `server/src/controllers/accounts.rs` | POST | `/api/accounts/step-up/options` | `step_up_options` | identity |
| `server/src/controllers/admin.rs` | DELETE | `/api/admin/automations/{id}` | `delete_automation` | administration |
| `server/src/controllers/admin.rs` | DELETE | `/api/admin/calendars/{name}` | `delete_calendar` | administration |
| `server/src/controllers/admin.rs` | DELETE | `/api/admin/plugins/{id}` | `remove_plugin` | administration |
| `server/src/controllers/admin.rs` | DELETE | `/api/admin/retention/{id}` | `delete_retention` | administration |
| `server/src/controllers/admin.rs` | DELETE | `/api/admin/role-conflicts` | `delete_role_conflict` | administration |
| `server/src/controllers/admin.rs` | DELETE | `/api/admin/sso/{id}` | `delete_sso` | administration |
| `server/src/controllers/admin.rs` | DELETE | `/api/admin/support/{id}` | `revoke_support` | administration |
| `server/src/controllers/admin.rs` | DELETE | `/api/admin/webhooks/{id}` | `delete_webhook` | administration |
| `server/src/controllers/admin.rs` | PATCH | `/api/admin/plugins/{id}/config` | `configure_plugin` | administration |
| `server/src/controllers/admin.rs` | POST | `/api/admin/automations` | `save_automation` | administration |
| `server/src/controllers/admin.rs` | POST | `/api/admin/automations/preview` | `preview_automation` | administration |
| `server/src/controllers/admin.rs` | POST | `/api/admin/backfills/{package}/{name}/rerun` | `rerun_backfill` | administration |
| `server/src/controllers/admin.rs` | POST | `/api/admin/close` | `close_workspace` | administration |
| `server/src/controllers/admin.rs` | POST | `/api/admin/events/{id}/replay` | `replay_event` | administration |
| `server/src/controllers/admin.rs` | POST | `/api/admin/legal-holds` | `place_legal_hold` | administration |
| `server/src/controllers/admin.rs` | POST | `/api/admin/legal-holds/{id}/release` | `release_legal_hold` | administration |
| `server/src/controllers/admin.rs` | POST | `/api/admin/pack/install` | `post_pack_install` | administration |
| `server/src/controllers/admin.rs` | POST | `/api/admin/pack/plan` | `post_pack_plan` | administration |
| `server/src/controllers/admin.rs` | POST | `/api/admin/packages` | `install` | administration |
| `server/src/controllers/admin.rs` | POST | `/api/admin/personal-data/erase` | `erase_personal_data` | administration |
| `server/src/controllers/admin.rs` | POST | `/api/admin/plugins` | `install_plugin` | administration |
| `server/src/controllers/admin.rs` | POST | `/api/admin/restrictions` | `restrict` | administration |
| `server/src/controllers/admin.rs` | POST | `/api/admin/restrictions/lift` | `lift_restriction` | administration |
| `server/src/controllers/admin.rs` | POST | `/api/admin/retention` | `add_retention` | administration |
| `server/src/controllers/admin.rs` | POST | `/api/admin/retention/{id}/preview` | `preview_retention` | administration |
| `server/src/controllers/admin.rs` | POST | `/api/admin/sso` | `create_sso` | administration |
| `server/src/controllers/admin.rs` | POST | `/api/admin/support` | `grant_support` | administration |
| `server/src/controllers/admin.rs` | POST | `/api/admin/users` | `create_user` | administration |
| `server/src/controllers/admin.rs` | POST | `/api/admin/users/{id}/deprovision` | `deprovision_user` | administration |
| `server/src/controllers/admin.rs` | POST | `/api/admin/users/{id}/hand-over` | `hand_over_work` | administration |
| `server/src/controllers/admin.rs` | POST | `/api/admin/users/{id}/sso/unlink` | `unlink_sso` | administration |
| `server/src/controllers/admin.rs` | POST | `/api/admin/users/{id}/two-factor/reset` | `reset_two_factor` | administration |
| `server/src/controllers/admin.rs` | POST | `/api/admin/webhook-deliveries/{id}/replay` | `replay_webhook_delivery` | administration |
| `server/src/controllers/admin.rs` | POST | `/api/admin/webhooks` | `create_webhook` | administration |
| `server/src/controllers/admin.rs` | POST | `/api/customize` | `add_custom` | administration |
| `server/src/controllers/admin.rs` | POST | `/api/customize/batch` | `batch_custom` | administration |
| `server/src/controllers/admin.rs` | POST | `/api/customize/{id}/keep` | `keep_custom` | administration |
| `server/src/controllers/admin.rs` | PUT | `/api/admin/calendars/{name}` | `save_calendar` | administration |
| `server/src/controllers/admin.rs` | PUT | `/api/admin/plugins/{id}/config` | `configure_plugin` | administration |
| `server/src/controllers/admin.rs` | PUT | `/api/admin/plugins/{id}/enabled` | `toggle_plugin` | administration |
| `server/src/controllers/admin.rs` | PUT | `/api/admin/retention/{id}` | `save_retention` | administration |
| `server/src/controllers/admin.rs` | PUT | `/api/admin/role-conflicts` | `set_role_conflict` | administration |
| `server/src/controllers/admin.rs` | PUT | `/api/admin/roles/{role}/permissions` | `set_permission` | administration |
| `server/src/controllers/admin.rs` | PUT | `/api/admin/roles/{role}/portal` | `set_role_portal` | administration |
| `server/src/controllers/admin.rs` | PUT | `/api/admin/roles/{role}/signup` | `set_role_signup` | administration |
| `server/src/controllers/admin.rs` | PUT | `/api/admin/scim/groups/{id}/roles` | `map_scim_group` | administration |
| `server/src/controllers/admin.rs` | PUT | `/api/admin/settings` | `put_settings` | administration |
| `server/src/controllers/admin.rs` | PUT | `/api/admin/sso/{id}` | `update_sso` | administration |
| `server/src/controllers/admin.rs` | PUT | `/api/admin/users/{id}/active` | `set_active` | administration |
| `server/src/controllers/admin.rs` | PUT | `/api/admin/users/{id}/kind` | `set_kind` | administration |
| `server/src/controllers/admin.rs` | PUT | `/api/admin/users/{id}/password` | `reset_password` | administration |
| `server/src/controllers/admin.rs` | PUT | `/api/admin/users/{id}/roles` | `set_roles` | administration |
| `server/src/controllers/admin.rs` | PUT | `/api/admin/users/{id}/scopes` | `set_scopes` | administration |
| `server/src/controllers/admin.rs` | PUT | `/api/customize/{id}/active` | `toggle_custom` | administration |
| `server/src/controllers/agents.rs` | DELETE | `/api/agents/{id}/keys/{key}` | `revoke_key` | identity |
| `server/src/controllers/agents.rs` | PATCH | `/api/agents/{id}` | `change` | identity |
| `server/src/controllers/agents.rs` | POST | `/api/agents/` | `create` | identity |
| `server/src/controllers/agents.rs` | POST | `/api/agents/{id}/keys` | `make_key` | identity |
| `server/src/controllers/agents.rs` | POST | `/api/agents/{id}/pause` | `pause` | identity |
| `server/src/controllers/agents.rs` | POST | `/api/agents/{id}/resume` | `resume` | identity |
| `server/src/controllers/agents.rs` | POST | `/api/agents/{id}/revoke` | `revoke` | identity |
| `server/src/controllers/apps.rs` | DELETE | `/api/admin/apps/store` | `uninstall` | administration |
| `server/src/controllers/apps.rs` | DELETE | `/api/admin/apps/upload` | `uninstall` | administration |
| `server/src/controllers/apps.rs` | DELETE | `/api/admin/apps/{id}` | `uninstall` | administration |
| `server/src/controllers/apps.rs` | DELETE | `/api/admin/apps/{id}/dev-ui` | `clear_dev_ui` | administration |
| `server/src/controllers/apps.rs` | DELETE | `/api/admin/apps/{id}/licence` | `forget_licence` | administration |
| `server/src/controllers/apps.rs` | POST | `/api/admin/apps/upload` | `upload` | administration |
| `server/src/controllers/apps.rs` | POST | `/api/admin/apps/{id}/disable` | `disable` | administration |
| `server/src/controllers/apps.rs` | POST | `/api/admin/apps/{id}/enable` | `enable` | administration |
| `server/src/controllers/apps.rs` | POST | `/api/admin/apps/{id}/install` | `install` | administration |
| `server/src/controllers/apps.rs` | POST | `/api/admin/apps/{id}/upgrade` | `upgrade` | administration |
| `server/src/controllers/apps.rs` | PUT | `/api/admin/apps/{id}/dev-ui` | `set_dev_ui` | administration |
| `server/src/controllers/apps.rs` | PUT | `/api/admin/apps/{id}/licence` | `set_licence` | administration |
| `server/src/controllers/assistant.rs` | DELETE | `/api/assistant/threads/{id}` | `remove` | protocol: the assistant's conversation |
| `server/src/controllers/assistant.rs` | POST | `/api/assistant/threads` | `create` | protocol: the assistant's conversation |
| `server/src/controllers/assistant.rs` | POST | `/api/assistant/threads/{id}/decide` | `decide` | protocol: the assistant's conversation |
| `server/src/controllers/assistant.rs` | POST | `/api/assistant/threads/{id}/messages` | `send` | protocol: the assistant's conversation |
| `server/src/controllers/assistant.rs` | POST | `/api/assistant/threads/{id}/stop` | `stop` | protocol: the assistant's conversation |
| `server/src/controllers/auth.rs` | DELETE | `/api/auth/api_keys/{id}` | `revoke_key` | identity |
| `server/src/controllers/auth.rs` | DELETE | `/api/auth/passkeys/{id}` | `remove_passkey` | identity |
| `server/src/controllers/auth.rs` | DELETE | `/api/auth/sessions/{id}` | `revoke_session` | identity |
| `server/src/controllers/auth.rs` | PATCH | `/api/auth/api_keys/{id}` | `update_key` | identity |
| `server/src/controllers/auth.rs` | PATCH | `/api/auth/passkeys/{id}` | `rename_passkey` | identity |
| `server/src/controllers/auth.rs` | POST | `/api/auth/2fa/begin` | `two_factor_begin` | identity |
| `server/src/controllers/auth.rs` | POST | `/api/auth/2fa/disable` | `two_factor_disable` | identity |
| `server/src/controllers/auth.rs` | POST | `/api/auth/2fa/enable` | `two_factor_enable` | identity |
| `server/src/controllers/auth.rs` | POST | `/api/auth/2fa/recovery-codes` | `two_factor_recovery_codes` | identity |
| `server/src/controllers/auth.rs` | POST | `/api/auth/api_keys` | `create_key` | identity |
| `server/src/controllers/auth.rs` | POST | `/api/auth/code` | `send_code` | identity |
| `server/src/controllers/auth.rs` | POST | `/api/auth/code/sign-in` | `sign_in_with_code` | identity |
| `server/src/controllers/auth.rs` | POST | `/api/auth/code/sign-up` | `sign_up` | identity |
| `server/src/controllers/auth.rs` | POST | `/api/auth/login` | `login` | identity |
| `server/src/controllers/auth.rs` | POST | `/api/auth/login/second-factor` | `login_second_factor` | identity |
| `server/src/controllers/auth.rs` | POST | `/api/auth/logout` | `logout` | identity |
| `server/src/controllers/auth.rs` | POST | `/api/auth/logout_all` | `logout_all` | identity |
| `server/src/controllers/auth.rs` | POST | `/api/auth/passkey` | `passkey_sign_in` | identity |
| `server/src/controllers/auth.rs` | POST | `/api/auth/passkey/options` | `passkey_sign_in_options` | identity |
| `server/src/controllers/auth.rs` | POST | `/api/auth/passkeys` | `add_passkey` | identity |
| `server/src/controllers/auth.rs` | POST | `/api/auth/passkeys/options` | `passkey_options` | identity |
| `server/src/controllers/auth.rs` | POST | `/api/auth/password` | `change_password` | identity |
| `server/src/controllers/auth.rs` | POST | `/api/auth/saml/{tenant}/acs` | `saml_acs` | identity |
| `server/src/controllers/auth.rs` | POST | `/api/auth/saml/{tenant}/slo` | `saml_slo` | identity |
| `server/src/controllers/auth.rs` | POST | `/api/auth/sso/finish` | `sso_finish` | identity |
| `server/src/controllers/auth.rs` | POST | `/api/auth/sso/start` | `sso_start` | identity |
| `server/src/controllers/auth.rs` | POST | `/api/auth/sso/{provider}/backchannel-logout` | `sso_backchannel_logout` | identity |
| `server/src/controllers/auth.rs` | POST | `/api/auth/step-up` | `step_up` | identity |
| `server/src/controllers/auth.rs` | POST | `/api/auth/step-up/accounts` | `step_up_accounts` | identity |
| `server/src/controllers/auth.rs` | POST | `/api/auth/step-up/accounts/finish` | `step_up_accounts_finish` | identity |
| `server/src/controllers/auth.rs` | POST | `/api/auth/step-up/passkey` | `step_up_passkey` | identity |
| `server/src/controllers/auth.rs` | POST | `/api/auth/step-up/passkey/options` | `step_up_passkey_options` | identity |
| `server/src/controllers/auth.rs` | POST | `/api/auth/step-up/provider` | `step_up_provider` | identity |
| `server/src/controllers/auth.rs` | POST | `/api/auth/step-up/provider/finish` | `step_up_provider_finish` | identity |
| `server/src/controllers/auth.rs` | POST | `/api/auth/token` | `page_token` | identity |
| `server/src/controllers/collab.rs` | DELETE | `/api/comments/{id}` | `delete_comment` | collaboration |
| `server/src/controllers/collab.rs` | DELETE | `/api/files/{id}` | `delete_file` | collaboration |
| `server/src/controllers/collab.rs` | PATCH | `/api/comments/{id}` | `edit_comment` | collaboration |
| `server/src/controllers/collab.rs` | POST | `/api/assignments/{id}/close` | `close_assignment` | collaboration |
| `server/src/controllers/collab.rs` | POST | `/api/v1/{entity}/{id}/assignments` | `assign` | collaboration |
| `server/src/controllers/collab.rs` | POST | `/api/v1/{entity}/{id}/comments` | `add_comment` | collaboration |
| `server/src/controllers/collab.rs` | PUT | `/api/comments/{id}/shared` | `share_comment` | collaboration |
| `server/src/controllers/collab.rs` | PUT | `/api/files/{id}/shared` | `share_file` | collaboration |
| `server/src/controllers/collab.rs` | PUT | `/api/v1/{entity}/{id}/follow` | `set_following` | collaboration |
| `server/src/controllers/collab.rs` | PUT | `/api/v1/{entity}/{id}/tags` | `set_tags` | collaboration |
| `server/src/controllers/connect.rs` | DELETE | `/api/admin/connector-instances/{id}` | `disconnect` | administration |
| `server/src/controllers/connect.rs` | POST | `/api/admin/connection-drift/{id}/resolve` | `resolve` | administration |
| `server/src/controllers/connect.rs` | POST | `/api/admin/connector-instances` | `create` | administration |
| `server/src/controllers/connect.rs` | POST | `/api/admin/connector-instances/{id}/reconcile` | `reconcile` | administration |
| `server/src/controllers/connect.rs` | POST | `/api/admin/connector-instances/{id}/sync` | `sync` | administration |
| `server/src/controllers/connect.rs` | POST | `/api/admin/connector-instances/{id}/test` | `test` | administration |
| `server/src/controllers/connect.rs` | POST | `/api/connect/{id}/webhook` | `webhook` | protocol: a connector's webhook |
| `server/src/controllers/connect.rs` | PUT | `/api/admin/connector-instances/{id}` | `update` | administration |
| `server/src/controllers/connections.rs` | DELETE | `/api/admin/connections/{id}` | `remove` | administration |
| `server/src/controllers/connections.rs` | DELETE | `/api/connections/{id}/connect` | `disconnect` | identity |
| `server/src/controllers/connections.rs` | PATCH | `/api/admin/connections/{id}/secrets` | `secrets` | administration |
| `server/src/controllers/connections.rs` | POST | `/api/admin/connections` | `add` | administration |
| `server/src/controllers/connections.rs` | POST | `/api/admin/connections/{id}/pulls/{name}` | `pull_now` | administration |
| `server/src/controllers/connections.rs` | POST | `/api/admin/connections/{id}/session` | `session_now` | administration |
| `server/src/controllers/connections.rs` | POST | `/api/admin/connections/{id}/try` | `try_it` | administration |
| `server/src/controllers/connections.rs` | POST | `/api/connections/inbound/{id}` | `inbound` | protocol: a connection's inbound webhook |
| `server/src/controllers/connections.rs` | POST | `/api/connections/{id}/connect` | `connect` | identity |
| `server/src/controllers/connections.rs` | PUT | `/api/admin/connections/{id}` | `change` | administration |
| `server/src/controllers/connections.rs` | PUT | `/api/admin/connections/{id}/debug` | `debug` | administration |
| `server/src/controllers/dav.rs` | ANY | `/.well-known/caldav` | `well_known` | protocol: DAV |
| `server/src/controllers/dav.rs` | ANY | `/.well-known/carddav` | `well_known` | protocol: DAV |
| `server/src/controllers/dav.rs` | ANY | `/api/dav/{*rest}` | `dav` | protocol: DAV |
| `server/src/controllers/docs.rs` | DELETE | `/api/v1/{entity}/{id}` | `remove` | operation: *.delete |
| `server/src/controllers/docs.rs` | PATCH | `/api/v1/{entity}/{id}` | `update` | operation: *.update |
| `server/src/controllers/docs.rs` | POST | `/api/v1/{entity}` | `create` | operation: *.create |
| `server/src/controllers/docs.rs` | POST | `/api/v1/{entity}/_actions/{action}` | `collection` | operation: *.{action} |
| `server/src/controllers/docs.rs` | POST | `/api/v1/{entity}/_bulk` | `bulk` | debt |
| `server/src/controllers/docs.rs` | POST | `/api/v1/{entity}/_bulk/jobs` | `bulk_job` | debt |
| `server/src/controllers/docs.rs` | POST | `/api/v1/{entity}/_calc` | `calc` | operation: preview_record |
| `server/src/controllers/docs.rs` | POST | `/api/v1/{entity}/_import` | `import` | debt |
| `server/src/controllers/docs.rs` | POST | `/api/v1/{entity}/{id}/actions/{action}` | `action` | operation: *.{action} |
| `server/src/controllers/docs.rs` | POST | `/api/v1/{entity}/{id}/amend` | `amend` | operation: amend_record |
| `server/src/controllers/docs.rs` | POST | `/api/v1/{entity}/{id}/approval/decide` | `decide` | debt |
| `server/src/controllers/docs.rs` | POST | `/api/v1/{entity}/{id}/approval/recall` | `recall` | debt |
| `server/src/controllers/docs.rs` | POST | `/api/v1/{entity}/{id}/cancel` | `cancel` | operation: *.cancel |
| `server/src/controllers/docs.rs` | POST | `/api/v1/{entity}/{id}/email` | `email_doc` | debt |
| `server/src/controllers/docs.rs` | POST | `/api/v1/{entity}/{id}/merge` | `merge` | debt |
| `server/src/controllers/docs.rs` | POST | `/api/v1/{entity}/{id}/submit` | `submit` | operation: *.submit |
| `server/src/controllers/docs.rs` | POST | `/api/v1/{entity}/{id}/workflow/{action}` | `transition` | operation: *.transition.{action} |
| `server/src/controllers/docs.rs` | PUT | `/api/v1/{entity}/{id}` | `update` | operation: *.update |
| `server/src/controllers/documents.rs` | DELETE | `/api/admin/documents/templates/{key}` | `reset` | administration |
| `server/src/controllers/documents.rs` | POST | `/api/admin/documents/preview` | `preview` | administration |
| `server/src/controllers/documents.rs` | POST | `/api/admin/documents/templates` | `save` | administration |
| `server/src/controllers/documents.rs` | POST | `/api/admin/documents/templates/{key}/duplicate` | `duplicate` | administration |
| `server/src/controllers/documents.rs` | POST | `/api/documents/{key}/labels` | `labels` | debt |
| `server/src/controllers/documents.rs` | POST | `/api/documents/{key}/query` | `query` | debt |
| `server/src/controllers/documents.rs` | PUT | `/api/admin/documents/defaults/{entity}` | `set_default` | administration |
| `server/src/controllers/domains.rs` | DELETE | `/api/admin/domains/{host}` | `remove` | administration |
| `server/src/controllers/domains.rs` | PATCH | `/api/admin/domains/{host}` | `reshape` | administration |
| `server/src/controllers/domains.rs` | POST | `/api/admin/domains` | `add` | administration |
| `server/src/controllers/domains.rs` | POST | `/api/admin/domains/{host}/check` | `check` | administration |
| `server/src/controllers/domains.rs` | PUT | `/api/admin/domains/{host}/primary` | `primary` | administration |
| `server/src/controllers/domains.rs` | PUT | `/api/admin/paths` | `put_paths` | administration |
| `server/src/controllers/jobs.rs` | POST | `/api/admin/export` | `export` | administration |
| `server/src/controllers/jobs.rs` | POST | `/api/jobs/{id}/cancel` | `cancel` | debt |
| `server/src/controllers/jobs.rs` | POST | `/api/jobs/{id}/retry` | `retry` | debt |
| `server/src/controllers/links.rs` | DELETE | `/api/links/{id}` | `revoke` | collaboration |
| `server/src/controllers/links.rs` | POST | `/api/public/{tenant}/links/{token}` | `act` | public |
| `server/src/controllers/links.rs` | POST | `/api/v1/{entity}/{id}/links` | `issue` | collaboration |
| `server/src/controllers/mcp.rs` | DELETE | `/mcp` | `not_allowed` | protocol: MCP |
| `server/src/controllers/mcp.rs` | POST | `/mcp` | `post` | protocol: MCP |
| `server/src/controllers/messages.rs` | DELETE | `/api/admin/messages/channels/{id}` | `remove_channel` | administration |
| `server/src/controllers/messages.rs` | DELETE | `/api/admin/messages/templates/{key}` | `reset` | administration |
| `server/src/controllers/messages.rs` | POST | `/api/admin/messages/channels` | `add_channel` | administration |
| `server/src/controllers/messages.rs` | POST | `/api/admin/messages/preview` | `preview` | administration |
| `server/src/controllers/messages.rs` | POST | `/api/admin/messages/templates` | `save` | administration |
| `server/src/controllers/messages.rs` | POST | `/api/admin/messages/test` | `test` | administration |
| `server/src/controllers/messages.rs` | POST | `/api/messages/inbound/{id}` | `inbound` | protocol: a channel's inbound messages |
| `server/src/controllers/messages.rs` | POST | `/api/messages/opt-out` | `opt_out_by_link` | public |
| `server/src/controllers/messages.rs` | PUT | `/api/admin/messages/channels/{id}` | `change_channel` | administration |
| `server/src/controllers/messages.rs` | PUT | `/api/admin/messages/opt-outs` | `opt_out_by_staff` | administration |
| `server/src/controllers/notifications.rs` | DELETE | `/api/push` | `push_off` | collaboration |
| `server/src/controllers/notifications.rs` | POST | `/api/notifications/read-all` | `mark_all_read` | collaboration |
| `server/src/controllers/notifications.rs` | POST | `/api/notifications/{id}/read` | `mark_read` | collaboration |
| `server/src/controllers/notifications.rs` | PUT | `/api/notifications/preferences` | `choose` | collaboration |
| `server/src/controllers/notifications.rs` | PUT | `/api/push` | `push_on` | collaboration |
| `server/src/controllers/oauth.rs` | POST | `/api/oauth/authorize` | `authorize` | identity |
| `server/src/controllers/oauth.rs` | POST | `/oauth/authorize` | `consent_answer` | identity |
| `server/src/controllers/oauth.rs` | POST | `/oauth/register` | `register` | identity |
| `server/src/controllers/oauth.rs` | POST | `/oauth/revoke` | `revoke` | identity |
| `server/src/controllers/oauth.rs` | POST | `/oauth/token` | `token` | identity |
| `server/src/controllers/oidc.rs` | POST | `/api/oauth/authorize/confirm` | `confirm` | identity |
| `server/src/controllers/oidc.rs` | POST | `/oauth/userinfo` | `userinfo` | identity |
| `server/src/controllers/operator.rs` | DELETE | `/api/operator/secrets/{owner}/{name}` | `remove_secret` | administration |
| `server/src/controllers/operator.rs` | DELETE | `/api/operator/settings/{key}` | `unset` | administration |
| `server/src/controllers/operator.rs` | POST | `/api/operator/secrets/{owner}/{name}/rotate` | `set_secret` | administration |
| `server/src/controllers/operator.rs` | PUT | `/api/operator/secrets/{owner}/{name}` | `set_secret` | administration |
| `server/src/controllers/operator.rs` | PUT | `/api/operator/secrets/{owner}/{name}/rule` | `set_rule` | administration |
| `server/src/controllers/operator.rs` | PUT | `/api/operator/settings/{key}` | `set` | administration |
| `server/src/controllers/plugins.rs` | ANY | `/api/ext/{plugin}/{*path}` | `ext` | protocol: a plugin's endpoints, run by the plugin host |
| `server/src/controllers/plugins.rs` | ANY | `/api/public/{tenant}/{plugin}/{*path}` | `public` | public |
| `server/src/controllers/prefs.rs` | DELETE | `/api/prefs/{scope}` | `reset` | collaboration |
| `server/src/controllers/prefs.rs` | DELETE | `/api/views/{entity}/{id}` | `unshare` | collaboration |
| `server/src/controllers/prefs.rs` | POST | `/api/views/{entity}` | `share` | collaboration |
| `server/src/controllers/prefs.rs` | PUT | `/api/prefs/{scope}` | `set` | collaboration |
| `server/src/controllers/prefs.rs` | PUT | `/api/views/{entity}/{id}` | `change` | collaboration |
| `server/src/controllers/scim.rs` | DELETE | `/api/scim/v2/Groups/{id}` | `delete_group` | identity |
| `server/src/controllers/scim.rs` | DELETE | `/api/scim/v2/Users/{id}` | `delete_user` | identity |
| `server/src/controllers/scim.rs` | PATCH | `/api/scim/v2/Groups/{id}` | `patch_group` | identity |
| `server/src/controllers/scim.rs` | PATCH | `/api/scim/v2/Users/{id}` | `patch_user` | identity |
| `server/src/controllers/scim.rs` | POST | `/api/scim/v2/Groups` | `create_group` | identity |
| `server/src/controllers/scim.rs` | POST | `/api/scim/v2/Users` | `create_user` | identity |
| `server/src/controllers/scim.rs` | PUT | `/api/scim/v2/Groups/{id}` | `replace_group` | identity |
| `server/src/controllers/scim.rs` | PUT | `/api/scim/v2/Users/{id}` | `replace_user` | identity |
| `server/src/controllers/secrets.rs` | DELETE | `/api/admin/secrets/{owner}/{name}` | `remove` | administration |
| `server/src/controllers/secrets.rs` | POST | `/api/admin/secrets/{owner}/{name}/rotate` | `rotate` | administration |
| `server/src/controllers/secrets.rs` | PUT | `/api/admin/secrets/{owner}/{name}` | `set` | administration |
| `server/src/controllers/secrets.rs` | PUT | `/api/admin/secrets/{owner}/{name}/rule` | `set_rule` | administration |
| `server/src/controllers/shell.rs` | POST | `/api/shell/app-token` | `app_token` | identity |
| `server/src/controllers/shell.rs` | POST | `/{*path}` | `page_post` | public |
| `server/src/controllers/sites.rs` | ANY | `/api/app/{package}/{*path}` | `app` | protocol: apps' Site routes, each listed by its app below |
| `server/src/controllers/sites.rs` | ANY | `/api/site/{tenant}/{package}/{*path}` | `public` | public |
| `server/src/controllers/system.rs` | DELETE | `/api/files/uploads/{id}` | `cancel_upload` | debt |
| `server/src/controllers/system.rs` | POST | `/api/files` | `upload` | debt |
| `server/src/controllers/system.rs` | POST | `/api/files/uploads` | `start_upload` | debt |
| `server/src/controllers/system.rs` | POST | `/api/files/uploads/{id}/complete` | `complete_upload` | debt |
| `server/src/controllers/system.rs` | POST | `/api/tenants` | `create_tenant` | administration |
| `server/src/controllers/system.rs` | PUT | `/api/files/uploads/{id}/parts/{offset}` | `upload_part` | debt |
| `server/src/controllers/work.rs` | DELETE | `/api/away` | `clear_away` | collaboration |
| `server/src/controllers/work.rs` | POST | `/api/away` | `set_away` | collaboration |
| `sign:src/site.rs` | POST | `["signing", t, "code"]` | `signing::send_code` | public |
| `sign:src/site.rs` | POST | `["signing", t, "decline"]` | `signing::decline` | public |
| `sign:src/site.rs` | POST | `["signing", t, "reassign"]` | `signing::reassign` | public |
| `sign:src/site.rs` | POST | `["signing", t, "sign"]` | `signing::sign` | public |
| `sign:src/site.rs` | POST | `["signing", t, "verify"]` | `signing::confirm_code` | public |

## Actions without a contract

| App | Package | Entity | Action |
|---|---|---|---|
| assets | assets | Asset | split_asset |
| assets | assets | Asset | update_details |
| assets | assets | AssetDisposal | make_sales_invoice |
| assets | assets | Company | setup_asset_accounts |
| bookings | bookings | Booking | cancel_booking |
| bookings | bookings | Booking | cancel_series |
| bookings | bookings | Booking | complete |
| bookings | bookings | Booking | confirm |
| bookings | bookings | Booking | guest_link |
| bookings | bookings | Booking | keep_despite_clash |
| bookings | bookings | Booking | make_sales_invoice |
| bookings | bookings | Booking | mark_no_show |
| bookings | bookings | Booking | repeat |
| bookings | bookings | BookingStaff | calendar_feed |
| bookings | bookings | BookingStaff | rotate_calendar_feed |
| campaigns | campaigns | AudienceImport | run_import |
| campaigns | campaigns | CampaignSettings | rotate_webhook_secret |
| campaigns | campaigns | EmailCampaign | send_seed |
| campaigns | campaigns | EmailCampaign | send_test |
| campaigns | campaigns | JourneyEnrollment | exit_journey |
| campaigns | campaigns | MarketingJourney | activate |
| campaigns | campaigns | MarketingJourney | pause |
| campaigns | campaigns | MarketingJourney | stop |
| campaigns | campaigns | MarketingSegment | preview |
| campaigns | campaigns | SendingDomain | check |
| commerce | commerce | OrderRefund | approve_refund |
| commerce | commerce | OrderRefund | decline |
| commerce | commerce | OrderRefund | mark_refunded |
| commerce | commerce | OrderRefund | post_books |
| commerce | commerce | PaymentException | approve_refund |
| commerce | commerce | PaymentException | resolve |
| commerce | commerce | PaymentRequest | mark_failed |
| commerce | commerce | PaymentRequest | mark_paid |
| commerce | commerce | PaymentRequest | set_gateway_details |
| commerce | commerce | ReturnRequest | approve_return |
| commerce | commerce | ReturnRequest | decline_return |
| commerce | commerce | ReturnRequest | receive_return |
| commerce | commerce | SalesOrder | web_cancel |
| commerce | commerce | SalesOrder | web_invoice |
| commerce | commerce | SalesOrder | web_resend_mail |
| commerce | commerce | SalesOrder | web_ship |
| commerce | commerce | SalesOrder | web_shopper_cancel |
| commerce | commerce | SalesOrder | web_shopper_return |
| commerce | commerce | SalesOrder | web_tracking_link |
| commerce | commerce | SalesOrder | web_update_items |
| commerce | commerce | WebsiteItem | generate_variants |
| comms | comms | CommsSettings | sync_mail |
| comms | comms | Communication | retry |
| comms | comms | EmailAccount | rotate_inbound_token |
| construction | construction | ConstructionContract | complete |
| construction | construction | ConstructionContract | practical_completion |
| construction | construction | Estimate | accept |
| construction | construction | Estimate | decline |
| construction | construction | Estimate | send |
| construction | construction | ProgressClaim | submit_claim |
| construction | construction | SubcontractClaim | submit_claim |
| construction | construction | Variation | submit_variation |
| contracts | contracts | Contract | record_signed_copy |
| contracts | contracts | Contract | renew_contract |
| contracts | contracts | Contract | send_for_signature |
| contracts | contracts | Contract | submit_contract |
| contracts | contracts | Contract | terminate_contract |
| control | control | HostedWorkspace | provision |
| control | control | Partner | issue_statement |
| control | control | RecoveryRequest | approve |
| control | control | RecoveryRequest | complete |
| control | control | RecoveryRequest | refuse |
| control | control | Release | qualify |
| control | control | Release | withdraw |
| control | control | Rollout | halt |
| control | control | Rollout | resume |
| control | control | Rollout | start |
| crm | crm | Activity | complete |
| crm | crm | Contact | enrol_in_sequence |
| crm | crm | Contact | move_to_account |
| crm | crm | ForecastSubmission | adjust_forecast |
| crm | crm | ForecastSubmission | reopen_forecast |
| crm | crm | ForecastSubmission | submit_forecast |
| crm | crm | Lead | assign_by_rules |
| crm | crm | Lead | convert_to_customer |
| crm | crm | Lead | enrol_in_sequence |
| crm | crm | Lead | make_opportunity |
| crm | crm | Lead | undo_conversion |
| crm | crm | Opportunity | make_quotation |
| crm | crm | Opportunity | mark_lost |
| crm | crm | Opportunity | mark_won |
| crm | crm | Opportunity | reopen |
| crm | crm | Quotation | add_rule_needs |
| crm | crm | Quotation | approve_quotation |
| crm | crm | Quotation | mark_accepted |
| crm | crm | Quotation | mark_lost |
| crm | crm | Quotation | mark_rejected |
| crm | crm | Quotation | mark_sent |
| crm | crm | Quotation | send_quotation |
| crm | crm | SequenceEnrolment | resume_enrolment |
| crm | crm | SequenceEnrolment | stop_enrolment |
| crm | crm_erp | Quotation | make_sales_order |
| dam | dam | AssetShare | revoke_share |
| dam | dam | MediaAsset | approve_asset |
| dam | dam | MediaAsset | archive_asset |
| dam | dam | MediaAsset | reject_asset |
| dam | dam | MediaAsset | share_asset |
| dam | dam | MediaAsset | submit_asset |
| docs | docs | DocsTemplate | create_document |
| drive | drive | DriveSpace | activity |
| drive | drive | DriveSpace | add_comment |
| drive | drive | DriveSpace | add_team_member |
| drive | drive | DriveSpace | append_to_document |
| drive | drive | DriveSpace | check_in |
| drive | drive | DriveSpace | check_out |
| drive | drive | DriveSpace | copy |
| drive | drive | DriveSpace | create_document |
| drive | drive | DriveSpace | create_folder |
| drive | drive | DriveSpace | create_from_template |
| drive | drive | DriveSpace | create_link |
| drive | drive | DriveSpace | create_team_folder |
| drive | drive | DriveSpace | delete_comment |
| drive | drive | DriveSpace | delete_forever |
| drive | drive | DriveSpace | delete_template |
| drive | drive | DriveSpace | download |
| drive | drive | DriveSpace | empty_trash |
| drive | drive | DriveSpace | item_info |
| drive | drive | DriveSpace | keep_version |
| drive | drive | DriveSpace | list_comments |
| drive | drive | DriveSpace | list_folder |
| drive | drive | DriveSpace | list_links |
| drive | drive | DriveSpace | list_shares |
| drive | drive | DriveSpace | list_templates |
| drive | drive | DriveSpace | list_trash |
| drive | drive | DriveSpace | list_versions |
| drive | drive | DriveSpace | move |
| drive | drive | DriveSpace | read_document |
| drive | drive | DriveSpace | recent |
| drive | drive | DriveSpace | remove_team_member |
| drive | drive | DriveSpace | rename |
| drive | drive | DriveSpace | request_access |
| drive | drive | DriveSpace | resolve_comment |
| drive | drive | DriveSpace | restore |
| drive | drive | DriveSpace | restore_version |
| drive | drive | DriveSpace | revoke_link |
| drive | drive | DriveSpace | save_as_template |
| drive | drive | DriveSpace | search |
| drive | drive | DriveSpace | set_colour |
| drive | drive | DriveSpace | set_team_quota |
| drive | drive | DriveSpace | share |
| drive | drive | DriveSpace | shared_with_me |
| drive | drive | DriveSpace | star |
| drive | drive | DriveSpace | starred |
| drive | drive | DriveSpace | trash |
| drive | drive | DriveSpace | unshare |
| drive | drive | DriveSpace | unstar |
| drive | drive | DriveSpace | upload |
| drive | drive | DriveSpace | upload_version |
| drive | drive | DriveSpace | usage |
| edge | edge | DeviceDefinition | publish |
| edge | edge | EdgeFlow | activate |
| edge | edge | EdgeFlow | approve |
| edge | edge | EdgeFlow | revise |
| edge | edge | EdgeFlow | send_back |
| edge | edge | EdgeFlow | stop |
| edge | edge | EdgeFlow | submit_for_review |
| edge | edge | EdgeFlow | watch |
| edge | edge | EdgeRollout | pause |
| edge | edge | EdgeRollout | start |
| education | education | FeeSchedule | invoice_fees |
| education | education | FeeSchedule | make_fees |
| education | education | Fees | make_invoice |
| education | education | ReportCard | publish |
| education | education | Student | set_consent |
| education | education | StudentApplicant | admit |
| education | education | StudentApplicant | approve |
| education | education | StudentApplicant | reject |
| erp | accounting | BadDebtWriteOff | record_recovery |
| erp | accounting | Company | post_opening_invoices |
| erp | accounting | Company | recognise_deferred |
| erp | accounting | Company | setup_chart_of_accounts |
| erp | accounting | FiscalYear | close_period |
| erp | accounting | FiscalYear | reopen_period |
| erp | accounting | PaymentEntry | get_outstanding_invoices |
| erp | accounting | PaymentInstrument | bounce |
| erp | accounting | PaymentInstrument | cancel_instrument |
| erp | accounting | PaymentInstrument | clear |
| erp | accounting | PaymentInstrument | deposit |
| erp | accounting | PaymentInstrument | replace |
| erp | accounting | StoredValueAccount | adjust |
| erp | accounting | StoredValueAccount | block |
| erp | accounting | StoredValueAccount | cash_out |
| erp | accounting | StoredValueAccount | new_code |
| erp | accounting | StoredValueAccount | unblock |
| erp | ae | SalesInvoice | ae_pint |
| erp | ae | SalesInvoice | ae_record_peppol |
| erp | ae | SalesInvoice | ae_send_peppol |
| erp | au | SalesInvoice | au_pint |
| erp | au | SalesInvoice | au_record_peppol |
| erp | au | SalesInvoice | au_send_peppol |
| erp | buying | PurchaseInvoice | make_debit_note |
| erp | buying | PurchaseInvoice | make_payment |
| erp | buying | PurchaseInvoice | make_refund |
| erp | buying | PurchaseOrder | close |
| erp | buying | PurchaseOrder | make_purchase_invoice |
| erp | buying | PurchaseOrder | make_purchase_receipt |
| erp | buying | PurchaseOrder | reopen |
| erp | buying | PurchaseOrder | update_items |
| erp | buying | PurchaseReceipt | make_carrier_shipment |
| erp | buying | PurchaseReceipt | make_purchase_invoice |
| erp | buying | PurchaseReceipt | make_purchase_return |
| erp | buying | PurchaseReceipt | return_rejected |
| erp | de | SalesInvoice | de_xrechnung |
| erp | es | SalesInvoice | es_record_aeat |
| erp | eu | Company | eu_setup_vat |
| erp | eu | Company | eu_update_rates |
| erp | eu | Customer | eu_check_vat |
| erp | eu | Item | eu_suggest_rates |
| erp | eu | SalesInvoice | eu_record_peppol |
| erp | eu | SalesInvoice | eu_record_peppol_failure |
| erp | eu | SalesInvoice | eu_send_peppol |
| erp | eu | SalesInvoice | eu_ubl |
| erp | finance | BankTransaction | get_suggestions |
| erp | finance | BankTransaction | make_journal_entry |
| erp | finance | BankTransaction | make_payment_entry |
| erp | finance | BankTransaction | reconcile |
| erp | finance | BankTransaction | unreconcile |
| erp | finance | Dunning | send_letter |
| erp | finance | PaymentRun | make_payments |
| erp | finance | PaymentRun | propose |
| erp | finance | PurchaseInvoice | allocate_advances |
| erp | finance | PurchaseInvoice | fin_hold_payment |
| erp | finance | PurchaseInvoice | fin_release_payment |
| erp | finance | SalesInvoice | allocate_advances |
| erp | finance | Subscription | cancel_subscription |
| erp | finance | Subscription | change_plans |
| erp | finance | Subscription | generate_invoices |
| erp | fr | SalesInvoice | fr_record_pa |
| erp | fr | SalesInvoice | fr_send_pa |
| erp | fr | SalesInvoice | fr_ubl |
| erp | gb | Company | gb_connect_hmrc |
| erp | india | SalesInvoice | cancel_e_invoice |
| erp | india | SalesInvoice | cancel_e_way_bill |
| erp | india | SalesInvoice | e_invoice_json |
| erp | india | SalesInvoice | e_way_bill_json |
| erp | india | SalesInvoice | record_e_invoice |
| erp | india | SalesInvoice | record_e_invoice_cancellation |
| erp | india | SalesInvoice | record_e_invoice_cancellation_failure |
| erp | india | SalesInvoice | record_e_invoice_failure |
| erp | india | SalesInvoice | record_e_way_bill |
| erp | india | SalesInvoice | record_e_way_bill_cancellation |
| erp | india | SalesInvoice | record_e_way_bill_failure |
| erp | india | SalesInvoice | request_e_invoice |
| erp | india | SalesInvoice | request_e_way_bill |
| erp | india | SalesInvoice | set_transport |
| erp | inventory | CarrierShipment | buy_label |
| erp | inventory | CarrierShipment | cancel_label |
| erp | inventory | CarrierShipment | choose_rate |
| erp | inventory | CarrierShipment | get_rates |
| erp | inventory | CarrierShipment | track |
| erp | inventory | StockEntry | receive_transfer |
| erp | it | SalesInvoice | it_fatturapa |
| erp | it | SalesInvoice | it_record_sdi |
| erp | it | SalesInvoice | it_send_sdi |
| erp | jp | SalesInvoice | jp_pint |
| erp | jp | SalesInvoice | jp_record_peppol |
| erp | jp | SalesInvoice | jp_send_peppol |
| erp | manufacturing | Bom | update_cost |
| erp | manufacturing | MrpRun | create_orders |
| erp | manufacturing | MrpRun | run |
| erp | manufacturing | WorkOrder | manufacture |
| erp | manufacturing | WorkOrder | resume |
| erp | manufacturing | WorkOrder | stop |
| erp | mfg_ops | Bom | mfo_update_operating_cost |
| erp | mfg_ops | JobCard | make_material_transfer |
| erp | mfg_ops | ProductionPlan | get_items |
| erp | mfg_ops | ProductionPlan | get_material_requests |
| erp | mfg_ops | ProductionPlan | get_raw_materials |
| erp | mfg_ops | ProductionPlan | get_sales_orders |
| erp | mfg_ops | ProductionPlan | make_material_requests |
| erp | mfg_ops | ProductionPlan | make_work_orders |
| erp | mfg_ops | SubcontractingOrder | make_material_transfer |
| erp | mfg_ops | SubcontractingOrder | make_purchase_order |
| erp | mfg_ops | SubcontractingOrder | make_subcontracting_receipt |
| erp | mfg_ops | SubcontractingOrder | return_excess_materials |
| erp | mfg_ops | WorkOrder | mfo_make_job_cards |
| erp | my | SalesInvoice | my_record_myinvois |
| erp | my | SalesInvoice | my_submit_again |
| erp | nz | SalesInvoice | nz_pint |
| erp | nz | SalesInvoice | nz_record_peppol |
| erp | nz | SalesInvoice | nz_send_peppol |
| erp | pl | SalesInvoice | pl_fa3 |
| erp | pl | SalesInvoice | pl_record_ksef |
| erp | pl | SalesInvoice | pl_send_ksef |
| erp | procurement | MaterialRequest | make_purchase_order |
| erp | procurement | MaterialRequest | make_rfq |
| erp | procurement | MaterialRequest | make_stock_entry |
| erp | procurement | MaterialRequest | make_work_order |
| erp | procurement | MaterialRequest | resume |
| erp | procurement | MaterialRequest | stop |
| erp | procurement | RequestForQuotation | make_supplier_quotation |
| erp | procurement | RequestForQuotation | send |
| erp | procurement | SupplierQuotation | make_purchase_order |
| erp | procurement | SupplierScorecard | refresh |
| erp | ro | Company | ro_connect_anaf |
| erp | ro | SalesInvoice | ro_efactura |
| erp | ro | SalesInvoice | ro_record_anaf |
| erp | ro | SalesInvoice | ro_upload_again |
| erp | ro | SalesInvoice | ro_upload_efactura |
| erp | selling | DeliveryNote | make_carrier_shipment |
| erp | selling | DeliveryNote | make_sales_invoice |
| erp | selling | DeliveryNote | make_sales_return |
| erp | selling | SalesInvoice | make_credit_note |
| erp | selling | SalesInvoice | make_debit_note |
| erp | selling | SalesInvoice | make_inter_company_invoice |
| erp | selling | SalesInvoice | make_payment |
| erp | selling | SalesInvoice | make_refund |
| erp | selling | SalesOrder | close |
| erp | selling | SalesOrder | make_delivery_note |
| erp | selling | SalesOrder | make_sales_invoice |
| erp | selling | SalesOrder | release_stock |
| erp | selling | SalesOrder | reopen |
| erp | selling | SalesOrder | reserve_stock |
| erp | selling | SalesOrder | update_items |
| erp | sg | SalesInvoice | sg_pint |
| erp | sg | SalesInvoice | sg_record_peppol |
| erp | sg | SalesInvoice | sg_send_peppol |
| erp | stock_ops | DeliveryNote | make_packing_slip |
| erp | stock_ops | DeliveryNote | make_quality_inspections |
| erp | stock_ops | Item | make_variants |
| erp | stock_ops | PickList | get_item_locations |
| erp | stock_ops | PickList | make_delivery_note |
| erp | stock_ops | PickList | make_stock_entry |
| erp | stock_ops | PurchaseInvoice | make_quality_inspections |
| erp | stock_ops | PurchaseReceipt | make_quality_inspections |
| erp | stock_ops | SalesInvoice | make_quality_inspections |
| erp | stock_ops | SalesOrder | make_pick_list |
| erp | stock_ops | StockEntry | make_quality_inspections |
| erp | wms | ManagedWarehouse | start_managing |
| erp | wms | PickWave | release |
| field-service | field_service | ServiceAppointment | cancel_appointment |
| field-service | field_service | ServiceRequest | make_work_order |
| field-service | field_service | ServiceRequest | reject |
| field-service | field_service | ServiceRequest | tracking_link |
| field-service | field_service | ServiceWorkOrder | arrive |
| field-service | field_service | ServiceWorkOrder | cancel_work_order |
| field-service | field_service | ServiceWorkOrder | complete |
| field-service | field_service | ServiceWorkOrder | create_invoice |
| field-service | field_service | ServiceWorkOrder | dispatch |
| field-service | field_service | ServiceWorkOrder | start_travel |
| forms | forms | Form | close |
| forms | forms | Form | duplicate |
| forms | forms | Form | prefill_link |
| forms | forms | Form | publish |
| forms | forms | Form | record_response |
| forms | forms | FormResponse | create_record |
| forms | forms | FormResponse | mark_reviewed |
| forms | forms | FormResponse | mark_spam |
| forms | forms | FormResponse | not_spam |
| government | government | Permit | renew |
| government | government | Permit | revoke |
| government | government | PermitApplication | appeal |
| government | government | PermitApplication | approve |
| government | government | PermitApplication | decide_appeal |
| government | government | PermitApplication | issue |
| government | government | PermitApplication | pass_stage |
| government | government | PermitApplication | reject |
| government | government | PermitApplication | submit_application |
| government | government | PermitApplication | take_up |
| government | government | PermitApplication | withdraw |
| grc | grc | Policy | acknowledge |
| grc | grc | Policy | publish |
| grc | grc | Policy | retire |
| grc | grc | RiskAcceptance | accept_risk |
| grc | grc | RiskAcceptance | reject_acceptance |
| grc | grc | RiskAcceptance | revoke_acceptance |
| healthcare | healthcare | Appointment | cancel_appointment |
| healthcare | healthcare | Appointment | check_in |
| healthcare | healthcare | Appointment | complete |
| healthcare | healthcare | Appointment | no_show |
| healthcare | healthcare | InsuranceClaim | reject |
| healthcare | healthcare | PatientConsent | withdraw |
| helpdesk | helpdesk | InboundLog | discard |
| helpdesk | helpdesk | InboundLog | release |
| helpdesk | helpdesk | KbArticle | mark_helpful |
| helpdesk | helpdesk | KbArticle | mark_not_helpful |
| helpdesk | helpdesk | MaintenanceSchedule | make_visit |
| helpdesk | helpdesk | SavedReply | render |
| helpdesk | helpdesk | SavedReply | used |
| helpdesk | helpdesk | Ticket | apply_macro |
| helpdesk | helpdesk | Ticket | approve_outside_entitlement |
| helpdesk | helpdesk | Ticket | decline_outside_entitlement |
| helpdesk | helpdesk | Ticket | make_warranty_claim |
| helpdesk | helpdesk | Ticket | merge_tickets |
| helpdesk | helpdesk | Ticket | rate |
| helpdesk | helpdesk | WarrantyClaim | make_maintenance_visit |
| hospitality | hospitality | HotelProperty | night_audit |
| hospitality | hospitality | HotelProperty | open_business_date |
| hospitality | hospitality | HousekeepingTask | cleaned |
| hospitality | hospitality | HousekeepingTask | inspect |
| hospitality | hospitality | Stay | cancel_stay |
| hospitality | hospitality | Stay | check_in |
| hospitality | hospitality | Stay | check_out |
| hospitality | hospitality | Stay | take_deposit |
| hr | hr | Employee | issue_appointment_letter |
| hr | hr | Employee | issue_employment_certificate |
| hr | hr | Employee | issue_warning_letter |
| hr | hr | Employee | request_letter |
| hr | hr | EmployeeDocument | verify |
| hr | hr | EmployeeOnboarding | apply_checklist |
| hr | hr | EmployeeSeparation | apply_checklist |
| hr | hr | EmployeeSeparation | issue_relieving_letter |
| hr | hr | HolidayList | add_weekly_offs |
| hr | hr | JobOffer | accept |
| hr | hr | JobOffer | issue_offer_letter |
| hr | hr | JobOffer | make_employee |
| hr | hr | JobOffer | reject |
| hr | hr | LeavePolicy | accrue |
| hr | hr | LeavePolicy | assign_allocations |
| hr | hr | ShiftType | mark_attendance |
| hr | hr_erp | Company | setup_hr_accounts |
| hr | hr_erp | EmployeeAdvance | make_payment_entry |
| hr | hr_erp | EmployeeAdvance | make_return_entry |
| hr | hr_erp | EmployeeSeparation | make_full_and_final |
| hr | hr_erp | ExpenseClaim | get_advances |
| hr | hr_erp | ExpenseClaim | make_payment_entry |
| hr | hr_erp | FullAndFinalStatement | get_outstanding |
| hr | hr_erp | FullAndFinalStatement | make_payment_entry |
| hr | payroll | AdditionalSalary | stop_or_change |
| hr | payroll | EmployeeTaxExemptionDeclaration | verify_proofs |
| hr | payroll | PayrollEntry | create_salary_slips |
| hr | payroll | PayrollEntry | get_employees |
| hr | payroll | PayrollEntry | submit_salary_slips |
| hr | payroll | SalarySlip | choose_late_changes |
| hr | payroll | SalarySlip | hold_salary |
| hr | payroll | SalarySlip | mail_payslip |
| hr | payroll | SalarySlip | make_correction |
| hr | payroll | SalarySlip | release_salary |
| hr | payroll | SalaryStructure | set_active |
| hr | payroll | SalaryStructureAssignment | issue_salary_certificate |
| hr | payroll_erp | EmployeeLoan | defer_instalment |
| hr | payroll_erp | EmployeeLoan | repay |
| hr | payroll_erp | EmployeeLoan | write_off |
| hr | payroll_erp | PayrollEntry | bank_file |
| hr | payroll_erp | PayrollEntry | make_bank_entry |
| hr | payroll_erp | PayrollEntry | record_payment_elsewhere |
| hr | payroll_erp | PayrollEntry | undo_payment_elsewhere |
| intelligence | intelligence | Example | accept |
| intranet | intranet | Announcement | acknowledge |
| intranet | intranet | Announcement | archive |
| intranet | intranet | Announcement | publish |
| itsm | itsm | CatalogRequest | approve_request |
| itsm | itsm | CatalogRequest | cancel_request |
| itsm | itsm | CatalogRequest | fulfil |
| itsm | itsm | CatalogRequest | reject_request |
| itsm | itsm | ChangeTemplate | approve_template |
| itsm | itsm | ChangeTemplate | raise_change |
| itsm | itsm | ChangeTemplate | withdraw_template |
| itsm | itsm | Incident | confirm_resolution |
| itsm | itsm | Incident | declare_major |
| itsm | itsm | Incident | end_major |
| itsm | itsm | Incident | major_update |
| itsm | itsm | Incident | reject_resolution |
| itsm | itsm | ItChange | approve_change |
| itsm | itsm | ItChange | close_change |
| itsm | itsm | ItChange | fail_change |
| itsm | itsm | ItChange | implement |
| itsm | itsm | ItChange | reject_change |
| itsm | itsm | ItChange | review_change |
| itsm | itsm | ItChange | submit_change |
| itsm | itsm | Problem | resolve_linked_incidents |
| itsm | itsm | RequestTask | complete_task |
| live | live | Broadcast | call_off |
| live | live | Broadcast | end |
| live | live | Broadcast | issue_publisher_link |
| live | live | Broadcast | issue_viewer_link |
| live | live | Broadcast | revoke_links |
| live | live | BroadcastLink | revoke |
| live | live | LiveSettings | set_signing_key |
| lms | lms | LmsAssignmentSubmission | grade |
| lms | lms | LmsCertificate | revoke |
| lms | lms | LmsCohort | mark_attendance |
| lms | lms | LmsCohort | schedule_sessions |
| lms | lms | LmsCohort | session_attendance |
| lms | lms | LmsCourse | enroll_learners |
| lms | lms | LmsEnrollment | reactivate |
| lms | lms | LmsEnrollment | withdraw |
| lms | lms | LmsEnrollmentRule | preview |
| lms | lms | LmsLearningPath | join |
| lms | lms | LmsPost | close |
| lms | lms | LmsPost | mark_answer |
| lms | lms | LmsPost | pin |
| lms | lms | LmsPost | remove |
| lms | lms | LmsQuizAttempt | grade_answers |
| lms | lms | LmsQuizAttempt | review |
| lms | lms_payments | LmsCourseBundle | buy |
| logistics | logistics | Trip | cancel_trip |
| logistics | logistics | Trip | complete |
| logistics | logistics | Trip | dispatch |
| logistics | logistics | Trip | plan_route |
| logistics | logistics | Trip | record_weight |
| logistics | logistics | Vehicle | serviced |
| metrics | metrics | Dataset | certify |
| metrics | metrics | Dataset | deprecate |
| metrics | metrics | Metric | certify |
| metrics | metrics | Metric | deprecate |
| metrics | metrics | Metric | snapshot |
| nonprofit | nonprofit | Donation | refund |
| nonprofit | nonprofit | Membership | cancel_membership |
| nonprofit | nonprofit | Membership | make_invoice |
| objectives | objectives | Objective | close_objective |
| objectives | objectives | OkrCycle | close_cycle |
| objectives | objectives | OkrCycle | start_cycle |
| pos | pos | PosInvoice | void |
| pos | pos | PosPriceDifference | review |
| pos | pos | PosStockShortfall | resolve |
| projects | projects | ChangeRequest | approve |
| projects | projects | ChangeRequest | reject |
| projects | projects | Project | complete |
| projects | projects | Project | create_from_template |
| projects | projects | Project | save_as_template |
| projects | projects | Task | make_milestone_invoice |
| projects | projects | Timesheet | start_timer |
| projects | projects | Timesheet | stop_timer |
| projects | projects_erp | Project | make_sales_invoice |
| projects | projects_erp | Timesheet | make_sales_invoice |
| property | property | Lease | activate |
| property | property | Lease | give_notice |
| property | property | Lease | return_deposit |
| property | property | Lease | review_rent |
| property | property | Lease | terminate |
| property | property | OwnerStatement | bill_owner |
| property | property | ServiceChargeBudget | activate_budget |
| property | property | ServiceChargeBudget | reconcile |
| restaurant | restaurant | KitchenTicket | ready |
| restaurant | restaurant | KitchenTicket | served |
| restaurant | restaurant | KitchenTicket | start |
| restaurant | restaurant | RestaurantOrder | bill |
| restaurant | restaurant | RestaurantOrder | cancel_order |
| restaurant | restaurant | RestaurantOrder | delivered |
| restaurant | restaurant | RestaurantOrder | dispatch |
| restaurant | restaurant | RestaurantOrder | move_to |
| restaurant | restaurant | RestaurantOrder | send_to_kitchen |
| restaurant | restaurant | RestaurantOrder | settle |
| retail | retail | CollectOrder | bring_from |
| retail | retail | CollectOrder | cancel_collect |
| retail | retail | CollectOrder | hand_over |
| retail | retail | CollectOrder | make_ready |
| retail | retail | RoyaltyReport | invoice_royalty |
| retail | retail | StoreReturn | cancel_return |
| retail | retail | StoreReturn | take_back |
| retail | retail | StoreShipment | cancel_shipment |
| retail | retail | StoreShipment | ship_it |
| retail | retail | StoreTransfer | cancel_transfer |
| retail | retail | StoreTransfer | receive_part |
| retail | retail | StoreTransfer | receive_transfer |
| retail | retail | StoreTransfer | reject_transfer |
| retail | retail | StoreTransfer | send_transfer |
| retail | retail | StoreTransfer | write_off_rest |
| sign | sign | SignRequest | remind |
| sign | sign | SignRequest | resend |
| sign | sign | SignRequest | send |
| sign | sign | SignRequest | verify |
| sign | sign | SignRequest | void |
| sign | sign | SignSettings | rotate_signing_key |
| sign | sign | SignTemplate | create_request |
| social | social | SocialAccount | check |
| social | social | SocialAccount | choose |
| social | social | SocialAccount | connect |
| social | social | SocialAccount | disconnect |
| social | social | SocialAccount | reachable |
| social | social | SocialAccount | rules |
| social | social | SocialBrand | media_from_address |
| social | social | SocialBrand | media_search |
| social | social | SocialBrand | write_new |
| social | social | SocialMessage | reply |
| social | social | SocialPost | adapt |
| social | social | SocialPost | add_to_queue |
| social | social | SocialPost | copies |
| social | social | SocialPost | describe |
| social | social | SocialPost | duplicate |
| social | social | SocialPost | hashtags |
| social | social | SocialPost | picture |
| social | social | SocialPost | publish_now |
| social | social | SocialPost | reschedule |
| social | social | SocialPost | retry |
| social | social | SocialPost | review_link |
| social | social | SocialPost | rewrite |
| social | social | SocialPost | save_as_template |
| social | social | SocialPost | send_for_review |
| social | social | SocialPost | stop_repeat |
| social | social | SocialPost | thread |
| social | social | SocialPost | unschedule |
| social | social | SocialPost | write |
| social | social | SocialPublication | delete_remote |
| social | social | SocialSet | use_set |
| social | social | SocialTemplate | use_template |
| studio | studio | Report | run |
| website | website | WebPage | publish |
| website | website | WebPage | unpublish |

## Operations not classified for agents

| App | Package | Entity | Operation |
|---|---|---|---|
| assets | assets | Asset | record |
| assets | assets | Asset | split_asset |
| assets | assets | Asset | update_details |
| assets | assets | AssetBookSchedule | record |
| assets | assets | AssetCategory | record |
| assets | assets | AssetCategoryAccount | record |
| assets | assets | AssetDepreciationSchedule | record |
| assets | assets | AssetDisposal | make_sales_invoice |
| assets | assets | AssetDisposal | record |
| assets | assets | AssetFinanceBook | record |
| assets | assets | AssetMaintenance | record |
| assets | assets | AssetMaintenanceLog | record |
| assets | assets | AssetMaintenanceTask | record |
| assets | assets | AssetMovement | record |
| assets | assets | AssetMovementItem | record |
| assets | assets | AssetRepair | record |
| assets | assets | AssetRepairItem | record |
| assets | assets | AssetValueAdjustment | record |
| assets | assets | AssetVerification | record |
| assets | assets | Company | setup_asset_accounts |
| assets | assets | Location | record |
| assets | assets_ops | AssetMeter | record |
| assets | assets_ops | CalibrationRecord | record |
| assets | assets_ops | ConditionRule | record |
| assets | assets_ops | EquipmentLockout | record |
| assets | assets_ops | FailureCode | record |
| assets | assets_ops | MaintenanceRequest | record |
| bookings | bookings | Booking | cancel_booking |
| bookings | bookings | Booking | cancel_series |
| bookings | bookings | Booking | complete |
| bookings | bookings | Booking | confirm |
| bookings | bookings | Booking | guest_link |
| bookings | bookings | Booking | keep_despite_clash |
| bookings | bookings | Booking | make_sales_invoice |
| bookings | bookings | Booking | mark_no_show |
| bookings | bookings | Booking | record |
| bookings | bookings | Booking | repeat |
| bookings | bookings | BookingAnswer | record |
| bookings | bookings | BookingQuestion | record |
| bookings | bookings | BookingReminder | record |
| bookings | bookings | BookingResource | record |
| bookings | bookings | BookingService | record |
| bookings | bookings | BookingServiceResource | record |
| bookings | bookings | BookingServiceStaff | record |
| bookings | bookings | BookingSettings | record |
| bookings | bookings | BookingStaff | calendar_feed |
| bookings | bookings | BookingStaff | record |
| bookings | bookings | BookingStaff | rotate_calendar_feed |
| bookings | bookings | BookingWorkingHour | record |
| bookings | bookings | StaffTimeOff | record |
| campaigns | campaigns | AudienceImport | record |
| campaigns | campaigns | AudienceImport | run_import |
| campaigns | campaigns | CampaignAudience | record |
| campaigns | campaigns | CampaignRecipient | record |
| campaigns | campaigns | CampaignSettings | record |
| campaigns | campaigns | CampaignSettings | rotate_webhook_secret |
| campaigns | campaigns | CampaignVariant | record |
| campaigns | campaigns | EmailCampaign | record |
| campaigns | campaigns | EmailCampaign | send_seed |
| campaigns | campaigns | EmailCampaign | send_test |
| campaigns | campaigns | EmailSuppression | record |
| campaigns | campaigns | JourneyEnrollment | exit_journey |
| campaigns | campaigns | JourneyEnrollment | record |
| campaigns | campaigns | JourneyEventRule | record |
| campaigns | campaigns | JourneyStep | record |
| campaigns | campaigns | MarketingContact | record |
| campaigns | campaigns | MarketingJourney | activate |
| campaigns | campaigns | MarketingJourney | pause |
| campaigns | campaigns | MarketingJourney | record |
| campaigns | campaigns | MarketingJourney | stop |
| campaigns | campaigns | MarketingSegment | preview |
| campaigns | campaigns | MarketingSegment | record |
| campaigns | campaigns | MarketingTopic | record |
| campaigns | campaigns | SegmentRule | record |
| campaigns | campaigns | SendingDomain | check |
| campaigns | campaigns | SendingDomain | record |
| campaigns | campaigns | SubscriptionForm | record |
| campaigns | campaigns | TopicSubscription | record |
| commerce | commerce | CouponCode | record |
| commerce | commerce | ItemCategory | record |
| commerce | commerce | ItemReview | record |
| commerce | commerce | OrderRefund | approve_refund |
| commerce | commerce | OrderRefund | decline |
| commerce | commerce | OrderRefund | mark_refunded |
| commerce | commerce | OrderRefund | post_books |
| commerce | commerce | OrderRefund | record |
| commerce | commerce | OrderRefundLine | record |
| commerce | commerce | PaymentException | approve_refund |
| commerce | commerce | PaymentException | record |
| commerce | commerce | PaymentException | resolve |
| commerce | commerce | PaymentRequest | mark_failed |
| commerce | commerce | PaymentRequest | mark_paid |
| commerce | commerce | PaymentRequest | record |
| commerce | commerce | PaymentRequest | refund |
| commerce | commerce | PaymentRequest | set_gateway_details |
| commerce | commerce | ReturnReason | record |
| commerce | commerce | ReturnRequest | approve_return |
| commerce | commerce | ReturnRequest | decline_return |
| commerce | commerce | ReturnRequest | receive_return |
| commerce | commerce | ReturnRequest | record |
| commerce | commerce | ReturnRequestLine | record |
| commerce | commerce | SalesInvoice | request_payment |
| commerce | commerce | SalesOrder | web_cancel |
| commerce | commerce | SalesOrder | web_invoice |
| commerce | commerce | SalesOrder | web_resend_mail |
| commerce | commerce | SalesOrder | web_ship |
| commerce | commerce | SalesOrder | web_shopper_cancel |
| commerce | commerce | SalesOrder | web_shopper_return |
| commerce | commerce | SalesOrder | web_tracking_link |
| commerce | commerce | SalesOrder | web_update_items |
| commerce | commerce | ShippingRule | record |
| commerce | commerce | ShippingRuleBand | record |
| commerce | commerce | ShippingRuleCountry | record |
| commerce | commerce | ShippingRulePostalRange | record |
| commerce | commerce | ShippingRuleRegion | record |
| commerce | commerce | ShoppingCart | record |
| commerce | commerce | ShoppingCartItem | record |
| commerce | commerce | StockAlert | record |
| commerce | commerce | StoreCountry | record |
| commerce | commerce | StorePaymentMethod | record |
| commerce | commerce | StoreSettings | record |
| commerce | commerce | StoreWarehouse | record |
| commerce | commerce | StorefrontWords | record |
| commerce | commerce | WebsiteItem | generate_variants |
| commerce | commerce | WebsiteItem | record |
| commerce | commerce | WebsiteItemCategory | record |
| commerce | commerce | WebsiteItemDisabledOption | record |
| commerce | commerce | WebsiteItemImage | record |
| commerce | commerce | WebsiteItemOption | record |
| commerce | commerce | WebsiteItemRelated | record |
| comms | comms | Calendar | record |
| comms | comms | CalendarBooker | record |
| comms | comms | CalendarEvent | record |
| comms | comms | CalendarEventAttendee | record |
| comms | comms | CalendarEventReminder | record |
| comms | comms | CalendarFeed | record |
| comms | comms | CalendarShare | record |
| comms | comms | ChatChannel | record |
| comms | comms | ChatChannelMember | record |
| comms | comms | ChatMessage | record |
| comms | comms | CommsSettings | record |
| comms | comms | CommsSettings | sync_mail |
| comms | comms | Communication | record |
| comms | comms | Communication | retry |
| comms | comms | EmailAccount | record |
| comms | comms | EmailAccount | rotate_inbound_token |
| comms | comms | EmailGroup | record |
| comms | comms | EmailGroupMember | record |
| comms | comms | EmailTemplate | record |
| comms | comms | HostedMailbox | record |
| comms | comms | SharedMailbox | record |
| comms | comms | SharedMailboxMember | record |
| construction | construction | ClaimLine | record |
| construction | construction | ConstructionContract | complete |
| construction | construction | ConstructionContract | practical_completion |
| construction | construction | ConstructionContract | record |
| construction | construction | ConstructionSettings | record |
| construction | construction | ContractLine | record |
| construction | construction | Estimate | accept |
| construction | construction | Estimate | decline |
| construction | construction | Estimate | record |
| construction | construction | Estimate | send |
| construction | construction | EstimateLine | record |
| construction | construction | ProgressClaim | record |
| construction | construction | ProgressClaim | submit_claim |
| construction | construction | SiteDiary | record |
| construction | construction | Subcontract | record |
| construction | construction | SubcontractClaim | record |
| construction | construction | SubcontractClaim | submit_claim |
| construction | construction | Variation | record |
| construction | construction | Variation | submit_variation |
| contracts | contracts | Clause | record |
| contracts | contracts | Contract | approve |
| contracts | contracts | Contract | record |
| contracts | contracts | Contract | record_signed_copy |
| contracts | contracts | Contract | renew_contract |
| contracts | contracts | Contract | send_for_signature |
| contracts | contracts | Contract | submit_contract |
| contracts | contracts | Contract | terminate_contract |
| contracts | contracts | ContractClause | record |
| contracts | contracts | ContractReader | record |
| contracts | contracts | ContractSettings | record |
| contracts | contracts | ContractSignatory | record |
| contracts | contracts | ContractType | record |
| contracts | contracts | ContractTypeClause | record |
| contracts | contracts | ContractVersion | record |
| contracts | contracts | Obligation | record |
| control | control | Cell | record |
| control | control | HostedWorkspace | provision |
| control | control | HostedWorkspace | record |
| control | control | IncidentCell | record |
| control | control | IncidentUpdate | record |
| control | control | Partner | issue_statement |
| control | control | Partner | record |
| control | control | PartnerMember | record |
| control | control | RecoveryRequest | approve |
| control | control | RecoveryRequest | complete |
| control | control | RecoveryRequest | record |
| control | control | RecoveryRequest | refuse |
| control | control | Release | qualify |
| control | control | Release | record |
| control | control | Release | withdraw |
| control | control | RevenueStatement | record |
| control | control | Rollout | halt |
| control | control | Rollout | record |
| control | control | Rollout | resume |
| control | control | Rollout | start |
| control | control | RolloutWave | record |
| control | control | ServiceIncident | record |
| control | control | SetupTemplate | record |
| control | control | StatementLine | record |
| control | control | SupportCase | record |
| control | control | WorkspaceUsage | record |
| control | control_erp | HostingBilling | record |
| control | control_erp | HostingInvoice | record |
| crm | crm | AccountContact | record |
| crm | crm | Activity | complete |
| crm | crm | Activity | record |
| crm | crm | BuyingRole | record |
| crm | crm | Campaign | record |
| crm | crm | Contact | enrol_in_sequence |
| crm | crm | Contact | move_to_account |
| crm | crm | CrmSettings | record |
| crm | crm | ForecastLine | record |
| crm | crm | ForecastSnapshot | record |
| crm | crm | ForecastSubmission | adjust_forecast |
| crm | crm | ForecastSubmission | record |
| crm | crm | ForecastSubmission | reopen_forecast |
| crm | crm | ForecastSubmission | submit_forecast |
| crm | crm | Lead | assign_by_rules |
| crm | crm | Lead | convert_to_customer |
| crm | crm | Lead | enrol_in_sequence |
| crm | crm | Lead | make_opportunity |
| crm | crm | Lead | record |
| crm | crm | Lead | undo_conversion |
| crm | crm | LeadAssignmentMember | record |
| crm | crm | LeadAssignmentRule | record |
| crm | crm | LeadScoringRule | record |
| crm | crm | LostReason | record |
| crm | crm | Opportunity | make_quotation |
| crm | crm | Opportunity | mark_lost |
| crm | crm | Opportunity | mark_won |
| crm | crm | Opportunity | record |
| crm | crm | Opportunity | reopen |
| crm | crm | OpportunityCompetitor | record |
| crm | crm | OpportunityContact | record |
| crm | crm | OpportunityItem | record |
| crm | crm | ProductRule | record |
| crm | crm | Prospect | record |
| crm | crm | Quotation | add_rule_needs |
| crm | crm | Quotation | approve_quotation |
| crm | crm | Quotation | mark_accepted |
| crm | crm | Quotation | mark_lost |
| crm | crm | Quotation | mark_rejected |
| crm | crm | Quotation | mark_sent |
| crm | crm | Quotation | record |
| crm | crm | QuotationApprovalRule | record |
| crm | crm | QuotationItem | record |
| crm | crm | RecordType | record |
| crm | crm | RecordTypeDefault | record |
| crm | crm | RecordTypeRequirement | record |
| crm | crm | RecordTypeStage | record |
| crm | crm | SalesPipeline | record |
| crm | crm | SalesStage | record |
| crm | crm | SalesTarget | record |
| crm | crm | SalesTeam | record |
| crm | crm | SalesTeamMember | record |
| crm | crm | Sequence | record |
| crm | crm | SequenceEnrolment | record |
| crm | crm | SequenceEnrolment | resume_enrolment |
| crm | crm | SequenceEnrolment | stop_enrolment |
| crm | crm | SequenceStep | record |
| crm | crm | Territory | record |
| crm | crm | TerritoryMember | record |
| crm | crm_erp | Quotation | make_sales_order |
| dam | dam | AssetCollection | record |
| dam | dam | AssetShare | record |
| dam | dam | AssetShare | revoke_share |
| dam | dam | AssetUsage | record |
| dam | dam | MediaAsset | approve_asset |
| dam | dam | MediaAsset | archive_asset |
| dam | dam | MediaAsset | record |
| dam | dam | MediaAsset | reject_asset |
| dam | dam | MediaAsset | share_asset |
| dam | dam | MediaAsset | submit_asset |
| docs | docs | DocsTemplate | record |
| drive | drive | DriveActivity | record |
| drive | drive | DriveComment | record |
| drive | drive | DriveFile | record |
| drive | drive | DriveFileVersion | record |
| drive | drive | DriveFolder | record |
| drive | drive | DriveLink | record |
| drive | drive | DriveSettings | record |
| drive | drive | DriveShare | record |
| drive | drive | DriveSpace | activity |
| drive | drive | DriveSpace | add_comment |
| drive | drive | DriveSpace | add_team_member |
| drive | drive | DriveSpace | append_to_document |
| drive | drive | DriveSpace | check_in |
| drive | drive | DriveSpace | check_out |
| drive | drive | DriveSpace | copy |
| drive | drive | DriveSpace | create_document |
| drive | drive | DriveSpace | create_folder |
| drive | drive | DriveSpace | create_from_template |
| drive | drive | DriveSpace | create_link |
| drive | drive | DriveSpace | create_team_folder |
| drive | drive | DriveSpace | delete_comment |
| drive | drive | DriveSpace | delete_forever |
| drive | drive | DriveSpace | delete_template |
| drive | drive | DriveSpace | download |
| drive | drive | DriveSpace | empty_trash |
| drive | drive | DriveSpace | item_info |
| drive | drive | DriveSpace | keep_version |
| drive | drive | DriveSpace | list_comments |
| drive | drive | DriveSpace | list_folder |
| drive | drive | DriveSpace | list_links |
| drive | drive | DriveSpace | list_shares |
| drive | drive | DriveSpace | list_templates |
| drive | drive | DriveSpace | list_trash |
| drive | drive | DriveSpace | list_versions |
| drive | drive | DriveSpace | move |
| drive | drive | DriveSpace | read_document |
| drive | drive | DriveSpace | recent |
| drive | drive | DriveSpace | record |
| drive | drive | DriveSpace | remove_team_member |
| drive | drive | DriveSpace | rename |
| drive | drive | DriveSpace | request_access |
| drive | drive | DriveSpace | resolve_comment |
| drive | drive | DriveSpace | restore |
| drive | drive | DriveSpace | restore_version |
| drive | drive | DriveSpace | revoke_link |
| drive | drive | DriveSpace | save_as_template |
| drive | drive | DriveSpace | search |
| drive | drive | DriveSpace | set_colour |
| drive | drive | DriveSpace | set_team_quota |
| drive | drive | DriveSpace | share |
| drive | drive | DriveSpace | shared_with_me |
| drive | drive | DriveSpace | star |
| drive | drive | DriveSpace | starred |
| drive | drive | DriveSpace | trash |
| drive | drive | DriveSpace | unshare |
| drive | drive | DriveSpace | unstar |
| drive | drive | DriveSpace | upload |
| drive | drive | DriveSpace | upload_version |
| drive | drive | DriveSpace | usage |
| drive | drive | DriveStar | record |
| drive | drive | DriveTeamMember | record |
| drive | drive | DriveTemplate | record |
| edge | edge | DeviceDefinition | publish |
| edge | edge | DeviceDefinition | record |
| edge | edge | EdgeAlarm | record |
| edge | edge | EdgeAsset | record |
| edge | edge | EdgeCondition | record |
| edge | edge | EdgeCustomer | record |
| edge | edge | EdgeCustomerPerson | record |
| edge | edge | EdgeDashboard | record |
| edge | edge | EdgeExport | record |
| edge | edge | EdgeFirmware | record |
| edge | edge | EdgeFlow | activate |
| edge | edge | EdgeFlow | approve |
| edge | edge | EdgeFlow | record |
| edge | edge | EdgeFlow | revise |
| edge | edge | EdgeFlow | send_back |
| edge | edge | EdgeFlow | stop |
| edge | edge | EdgeFlow | submit_for_review |
| edge | edge | EdgeFlow | watch |
| edge | edge | EdgeNotifyRule | record |
| edge | edge | EdgeNotifyStep | record |
| edge | edge | EdgeRelation | record |
| edge | edge | EdgeRelease | record |
| edge | edge | EdgeReportRecipient | record |
| edge | edge | EdgeReportSchedule | record |
| edge | edge | EdgeRollout | pause |
| edge | edge | EdgeRollout | record |
| edge | edge | EdgeRollout | start |
| edge | edge | EdgeRule | record |
| edge | edge | EdgeSchedule | record |
| education | education | AcademicYear | record |
| education | education | AssessmentPlan | record |
| education | education | AssessmentResult | record |
| education | education | Classroom | record |
| education | education | Course | record |
| education | education | CourseSchedule | record |
| education | education | EducationSettings | record |
| education | education | FeeComponent | record |
| education | education | FeeSchedule | invoice_fees |
| education | education | FeeSchedule | make_fees |
| education | education | FeeSchedule | record |
| education | education | FeeStructure | record |
| education | education | Fees | make_invoice |
| education | education | Fees | record |
| education | education | GradeBand | record |
| education | education | GradingScale | record |
| education | education | GroupStudent | record |
| education | education | Guardian | record |
| education | education | Instructor | record |
| education | education | Program | record |
| education | education | ProgramCourse | record |
| education | education | ProgramEnrollment | record |
| education | education | ReportCard | publish |
| education | education | ReportCard | record |
| education | education | ReportCardCourse | record |
| education | education | Student | record |
| education | education | Student | set_consent |
| education | education | StudentApplicant | admit |
| education | education | StudentApplicant | approve |
| education | education | StudentApplicant | record |
| education | education | StudentApplicant | reject |
| education | education | StudentAttendance | record |
| education | education | StudentConsent | record |
| education | education | StudentGroup | record |
| erp | accounting | Account | record |
| erp | accounting | AccountingDimension | record |
| erp | accounting | AccountingDimensionDefault | record |
| erp | accounting | AccountingDimensionRequirement | record |
| erp | accounting | AccountingDimensionValue | record |
| erp | accounting | BadDebtRelief | record |
| erp | accounting | BadDebtWriteOff | record |
| erp | accounting | BadDebtWriteOff | record_recovery |
| erp | accounting | Company | post_opening_invoices |
| erp | accounting | Company | recognise_deferred |
| erp | accounting | Company | setup_chart_of_accounts |
| erp | accounting | CostCenter | record |
| erp | accounting | FinanceBook | record |
| erp | accounting | FiscalYear | close_period |
| erp | accounting | FiscalYear | record |
| erp | accounting | FiscalYear | reopen_period |
| erp | accounting | ItemTaxRate | record |
| erp | accounting | JournalEntry | record |
| erp | accounting | JournalEntryAccount | record |
| erp | accounting | JournalTemplate | record |
| erp | accounting | ModeOfPayment | record |
| erp | accounting | ModeOfPaymentAccount | record |
| erp | accounting | NumberSeries | record |
| erp | accounting | OpeningInvoice | record |
| erp | accounting | PaymentApprovalSettings | record |
| erp | accounting | PaymentDeduction | record |
| erp | accounting | PaymentEntry | get_outstanding_invoices |
| erp | accounting | PaymentEntry | record |
| erp | accounting | PaymentInstrument | bounce |
| erp | accounting | PaymentInstrument | cancel_instrument |
| erp | accounting | PaymentInstrument | clear |
| erp | accounting | PaymentInstrument | deposit |
| erp | accounting | PaymentInstrument | record |
| erp | accounting | PaymentInstrument | replace |
| erp | accounting | PaymentReference | record |
| erp | accounting | StoredValueAccount | adjust |
| erp | accounting | StoredValueAccount | block |
| erp | accounting | StoredValueAccount | cash_out |
| erp | accounting | StoredValueAccount | new_code |
| erp | accounting | StoredValueAccount | record |
| erp | accounting | StoredValueAccount | unblock |
| erp | accounting | StoredValueItem | record |
| erp | accounting | StoredValueKind | hold |
| erp | accounting | StoredValueKind | issue |
| erp | accounting | StoredValueKind | record |
| erp | accounting | StoredValueKind | redeem |
| erp | accounting | StoredValueKind | refund |
| erp | accounting | StoredValueKind | release |
| erp | accounting | StoredValueKind | reverse |
| erp | accounting | StoredValueKind | transfer |
| erp | accounting | TaxBreakdown | record |
| erp | accounting | TaxRate | record |
| erp | accounting | TaxReturn | record |
| erp | accounting | TaxReturnBox | record |
| erp | accounting | TaxReturnBoxDefinition | record |
| erp | accounting | TaxReturnDefinition | record |
| erp | accounting | TaxRow | record |
| erp | accounting | TaxTemplate | record |
| erp | accounting | WithholdingAccount | record |
| erp | accounting | WithholdingCategory | record |
| erp | accounting | WithholdingCertificate | record |
| erp | accounting | WithholdingLine | record |
| erp | accounting | WithholdingRate | record |
| erp | accounting | WriteOffReason | record |
| erp | accounting | WriteOffReasonAccount | record |
| erp | ae | SalesInvoice | ae_record_peppol |
| erp | ae | SalesInvoice | ae_send_peppol |
| erp | au | SalesInvoice | au_record_peppol |
| erp | au | SalesInvoice | au_send_peppol |
| erp | buying | ItemSupplier | record |
| erp | buying | PurchaseApprovalSettings | record |
| erp | buying | PurchaseInvoice | make_debit_note |
| erp | buying | PurchaseInvoice | make_payment |
| erp | buying | PurchaseInvoice | make_refund |
| erp | buying | PurchaseInvoice | record |
| erp | buying | PurchaseInvoiceItem | record |
| erp | buying | PurchaseOrder | close |
| erp | buying | PurchaseOrder | make_purchase_invoice |
| erp | buying | PurchaseOrder | make_purchase_receipt |
| erp | buying | PurchaseOrder | record |
| erp | buying | PurchaseOrder | reopen |
| erp | buying | PurchaseOrder | update_items |
| erp | buying | PurchaseOrderItem | record |
| erp | buying | PurchaseReceipt | make_carrier_shipment |
| erp | buying | PurchaseReceipt | make_purchase_invoice |
| erp | buying | PurchaseReceipt | make_purchase_return |
| erp | buying | PurchaseReceipt | record |
| erp | buying | PurchaseReceipt | return_rejected |
| erp | buying | PurchaseReceiptItem | record |
| erp | es | SalesInvoice | es_record_aeat |
| erp | eu | Company | eu_setup_vat |
| erp | eu | Company | eu_update_rates |
| erp | eu | Customer | eu_check_vat |
| erp | eu | EuItemRate | record |
| erp | eu | EuVatRate | record |
| erp | eu | Item | eu_suggest_rates |
| erp | eu | SalesInvoice | eu_record_peppol |
| erp | eu | SalesInvoice | eu_record_peppol_failure |
| erp | eu | SalesInvoice | eu_send_peppol |
| erp | finance | BankAccount | record |
| erp | finance | BankTransaction | get_suggestions |
| erp | finance | BankTransaction | make_journal_entry |
| erp | finance | BankTransaction | make_payment_entry |
| erp | finance | BankTransaction | reconcile |
| erp | finance | BankTransaction | record |
| erp | finance | BankTransaction | unreconcile |
| erp | finance | BankTransactionPayment | record |
| erp | finance | Budget | record |
| erp | finance | BudgetAccount | record |
| erp | finance | Dunning | record |
| erp | finance | Dunning | send_letter |
| erp | finance | DunningLevel | record |
| erp | finance | DunningOverdue | record |
| erp | finance | DunningType | record |
| erp | finance | ExchangeRevaluation | record |
| erp | finance | ExchangeRevaluationRow | record |
| erp | finance | MonthlyDistribution | record |
| erp | finance | MonthlyDistributionPercentage | record |
| erp | finance | PaymentAllocation | record |
| erp | finance | PaymentAllocationRow | record |
| erp | finance | PaymentRun | make_payments |
| erp | finance | PaymentRun | propose |
| erp | finance | PaymentRun | record |
| erp | finance | PaymentRunLine | record |
| erp | finance | PaymentSchedule | record |
| erp | finance | PaymentTermsDiscountAccount | record |
| erp | finance | PaymentTermsTemplate | record |
| erp | finance | PaymentTermsTemplateDetail | record |
| erp | finance | PeriodClosingVoucher | record |
| erp | finance | PurchaseInvoice | allocate_advances |
| erp | finance | PurchaseInvoice | fin_hold_payment |
| erp | finance | PurchaseInvoice | fin_release_payment |
| erp | finance | SalesInvoice | allocate_advances |
| erp | finance | Subscription | cancel_subscription |
| erp | finance | Subscription | change_plans |
| erp | finance | Subscription | generate_invoices |
| erp | finance | Subscription | record |
| erp | finance | SubscriptionPlan | record |
| erp | finance | SubscriptionPlanDetail | record |
| erp | fr | SalesInvoice | fr_record_pa |
| erp | fr | SalesInvoice | fr_send_pa |
| erp | gb | Company | gb_connect_hmrc |
| erp | gb | GbVatReturn | record |
| erp | india | SalesInvoice | cancel_e_invoice |
| erp | india | SalesInvoice | cancel_e_way_bill |
| erp | india | SalesInvoice | record_e_invoice |
| erp | india | SalesInvoice | record_e_invoice_cancellation |
| erp | india | SalesInvoice | record_e_invoice_cancellation_failure |
| erp | india | SalesInvoice | record_e_invoice_failure |
| erp | india | SalesInvoice | record_e_way_bill |
| erp | india | SalesInvoice | record_e_way_bill_cancellation |
| erp | india | SalesInvoice | record_e_way_bill_failure |
| erp | india | SalesInvoice | request_e_invoice |
| erp | india | SalesInvoice | request_e_way_bill |
| erp | india | SalesInvoice | set_transport |
| erp | inventory | CarrierConnection | record |
| erp | inventory | CarrierPackage | record |
| erp | inventory | CarrierShipment | buy_label |
| erp | inventory | CarrierShipment | cancel_label |
| erp | inventory | CarrierShipment | choose_rate |
| erp | inventory | CarrierShipment | get_rates |
| erp | inventory | CarrierShipment | record |
| erp | inventory | CarrierShipment | track |
| erp | inventory | StockEntry | receive_transfer |
| erp | inventory | StockEntry | record |
| erp | inventory | StockEntryItem | record |
| erp | inventory | Warehouse | record |
| erp | it | SalesInvoice | it_record_sdi |
| erp | it | SalesInvoice | it_send_sdi |
| erp | jp | SalesInvoice | jp_record_peppol |
| erp | jp | SalesInvoice | jp_send_peppol |
| erp | manufacturing | Bom | record |
| erp | manufacturing | Bom | update_cost |
| erp | manufacturing | BomItem | record |
| erp | manufacturing | BomOutput | record |
| erp | manufacturing | ItemPlanning | record |
| erp | manufacturing | MrpLine | record |
| erp | manufacturing | MrpMessage | record |
| erp | manufacturing | MrpRun | create_orders |
| erp | manufacturing | MrpRun | record |
| erp | manufacturing | MrpRun | run |
| erp | manufacturing | MrpWarehouse | record |
| erp | manufacturing | WorkOrder | manufacture |
| erp | manufacturing | WorkOrder | record |
| erp | manufacturing | WorkOrder | resume |
| erp | manufacturing | WorkOrder | stop |
| erp | mes | DowntimeReason | record |
| erp | mes | OperatorQualification | record |
| erp | mes | ProductionParameter | record |
| erp | mes | ProductionRevision | record |
| erp | mes | ProductionRun | record |
| erp | mfg_ops | Bom | mfo_update_operating_cost |
| erp | mfg_ops | BomOperation | record |
| erp | mfg_ops | JobCard | make_material_transfer |
| erp | mfg_ops | JobCard | record |
| erp | mfg_ops | JobCardTimeLog | record |
| erp | mfg_ops | Operation | record |
| erp | mfg_ops | ProductionPlan | get_items |
| erp | mfg_ops | ProductionPlan | get_material_requests |
| erp | mfg_ops | ProductionPlan | get_raw_materials |
| erp | mfg_ops | ProductionPlan | get_sales_orders |
| erp | mfg_ops | ProductionPlan | make_material_requests |
| erp | mfg_ops | ProductionPlan | make_work_orders |
| erp | mfg_ops | ProductionPlan | record |
| erp | mfg_ops | ProductionPlanItem | record |
| erp | mfg_ops | ProductionPlanMaterial | record |
| erp | mfg_ops | ProductionPlanMaterialRequest | record |
| erp | mfg_ops | ProductionPlanSalesOrder | record |
| erp | mfg_ops | ProductionPlanSubAssembly | record |
| erp | mfg_ops | ProductionPlanWarehouse | record |
| erp | mfg_ops | Routing | record |
| erp | mfg_ops | RoutingOperation | record |
| erp | mfg_ops | SubcontractingAdditionalCost | record |
| erp | mfg_ops | SubcontractingBom | record |
| erp | mfg_ops | SubcontractingOrder | make_material_transfer |
| erp | mfg_ops | SubcontractingOrder | make_purchase_order |
| erp | mfg_ops | SubcontractingOrder | make_subcontracting_receipt |
| erp | mfg_ops | SubcontractingOrder | record |
| erp | mfg_ops | SubcontractingOrder | return_excess_materials |
| erp | mfg_ops | SubcontractingOrderItem | record |
| erp | mfg_ops | SubcontractingOrderSuppliedItem | record |
| erp | mfg_ops | SubcontractingReceipt | record |
| erp | mfg_ops | SubcontractingReceiptItem | record |
| erp | mfg_ops | SubcontractingReceiptSuppliedItem | record |
| erp | mfg_ops | WorkOrder | mfo_make_job_cards |
| erp | mfg_ops | WorkOrderOperation | record |
| erp | mfg_ops | Workstation | record |
| erp | mfg_ops | WorkstationHoliday | record |
| erp | mfg_ops | WorkstationType | record |
| erp | mfg_ops | WorkstationWorkingHour | record |
| erp | my | SalesInvoice | my_record_myinvois |
| erp | my | SalesInvoice | my_submit_again |
| erp | nz | SalesInvoice | nz_record_peppol |
| erp | nz | SalesInvoice | nz_send_peppol |
| erp | pl | SalesInvoice | pl_record_ksef |
| erp | pl | SalesInvoice | pl_send_ksef |
| erp | procurement | MaterialRequest | make_purchase_order |
| erp | procurement | MaterialRequest | make_rfq |
| erp | procurement | MaterialRequest | make_stock_entry |
| erp | procurement | MaterialRequest | make_work_order |
| erp | procurement | MaterialRequest | record |
| erp | procurement | MaterialRequest | resume |
| erp | procurement | MaterialRequest | stop |
| erp | procurement | MaterialRequestItem | record |
| erp | procurement | ProcItemReorder | record |
| erp | procurement | ProcurementSettings | record |
| erp | procurement | RequestForQuotation | make_supplier_quotation |
| erp | procurement | RequestForQuotation | record |
| erp | procurement | RequestForQuotation | send |
| erp | procurement | RequestForQuotationItem | record |
| erp | procurement | RequestForQuotationSupplier | record |
| erp | procurement | SupplierQuotation | make_purchase_order |
| erp | procurement | SupplierQuotation | record |
| erp | procurement | SupplierQuotationItem | record |
| erp | procurement | SupplierScorecard | record |
| erp | procurement | SupplierScorecard | refresh |
| erp | procurement | SupplierScorecardCriterion | record |
| erp | procurement | SupplierScorecardPeriod | record |
| erp | procurement | SupplierScorecardStanding | record |
| erp | pt | PtSeries | record |
| erp | quality | Capa | record |
| erp | quality | CapaAction | record |
| erp | quality | Nonconformance | record |
| erp | quality | QualityHold | record |
| erp | ro | Company | ro_connect_anaf |
| erp | ro | SalesInvoice | ro_record_anaf |
| erp | ro | SalesInvoice | ro_upload_again |
| erp | ro | SalesInvoice | ro_upload_efactura |
| erp | selling | AppliedPromotion | record |
| erp | selling | DeliveryNote | make_carrier_shipment |
| erp | selling | DeliveryNote | make_sales_invoice |
| erp | selling | DeliveryNote | make_sales_return |
| erp | selling | DeliveryNote | record |
| erp | selling | DeliveryNoteItem | record |
| erp | selling | PricingRule | record |
| erp | selling | Promotion | record |
| erp | selling | PromotionCode | record |
| erp | selling | PromotionCustomer | record |
| erp | selling | PromotionItem | record |
| erp | selling | PromotionPlace | record |
| erp | selling | SalesInvoice | make_credit_note |
| erp | selling | SalesInvoice | make_debit_note |
| erp | selling | SalesInvoice | make_inter_company_invoice |
| erp | selling | SalesInvoice | make_payment |
| erp | selling | SalesInvoice | make_refund |
| erp | selling | SalesInvoice | record |
| erp | selling | SalesInvoiceItem | record |
| erp | selling | SalesOrder | close |
| erp | selling | SalesOrder | make_delivery_note |
| erp | selling | SalesOrder | make_sales_invoice |
| erp | selling | SalesOrder | record |
| erp | selling | SalesOrder | release_stock |
| erp | selling | SalesOrder | reopen |
| erp | selling | SalesOrder | reserve_stock |
| erp | selling | SalesOrder | update_items |
| erp | selling | SalesOrderItem | record |
| erp | sg | SalesInvoice | sg_record_peppol |
| erp | sg | SalesInvoice | sg_send_peppol |
| erp | stock_ops | Batch | record |
| erp | stock_ops | DeliveryNote | make_packing_slip |
| erp | stock_ops | DeliveryNote | make_quality_inspections |
| erp | stock_ops | Item | make_variants |
| erp | stock_ops | ItemAttribute | record |
| erp | stock_ops | ItemAttributeValue | record |
| erp | stock_ops | ItemVariantAttribute | record |
| erp | stock_ops | LandedCostCharge | record |
| erp | stock_ops | LandedCostItem | record |
| erp | stock_ops | LandedCostReceipt | record |
| erp | stock_ops | LandedCostVoucher | record |
| erp | stock_ops | PackedItem | record |
| erp | stock_ops | PackingSlip | record |
| erp | stock_ops | PackingSlipItem | record |
| erp | stock_ops | PickList | get_item_locations |
| erp | stock_ops | PickList | make_delivery_note |
| erp | stock_ops | PickList | make_stock_entry |
| erp | stock_ops | PickList | record |
| erp | stock_ops | PickListItem | record |
| erp | stock_ops | ProductBundle | record |
| erp | stock_ops | ProductBundleItem | record |
| erp | stock_ops | PurchaseInvoice | make_quality_inspections |
| erp | stock_ops | PurchaseReceipt | make_quality_inspections |
| erp | stock_ops | QualityInspection | record |
| erp | stock_ops | QualityInspectionParameter | record |
| erp | stock_ops | QualityInspectionReading | record |
| erp | stock_ops | QualityInspectionTemplate | record |
| erp | stock_ops | SalesInvoice | make_quality_inspections |
| erp | stock_ops | SalesOrder | make_pick_list |
| erp | stock_ops | StockEntry | make_quality_inspections |
| erp | stock_ops | StockReconciliation | record |
| erp | stock_ops | StockReconciliationItem | record |
| erp | us | UsExemptionCertificate | record |
| erp | us | UsRateTable | record |
| erp | us | UsTaxRate | record |
| erp | us | UsTaxability | record |
| erp | wms | CountLine | record |
| erp | wms | CycleCount | record |
| erp | wms | HandlingUnit | record |
| erp | wms | HandlingUnitType | record |
| erp | wms | InboundItem | record |
| erp | wms | InboundShipment | record |
| erp | wms | ManagedWarehouse | record |
| erp | wms | ManagedWarehouse | start_managing |
| erp | wms | PickWave | record |
| erp | wms | PickWave | release |
| erp | wms | PickWaveOrder | record |
| erp | wms | ReplenishmentRule | record |
| erp | wms | ReturnAuthorization | record |
| erp | wms | ReturnLine | record |
| erp | wms | Shipment | record |
| erp | wms | ShipmentItem | record |
| erp | wms | StorageBin | record |
| erp | wms | StorageContract | record |
| erp | wms | StorageZone | record |
| erp | wms | WarehouseTask | record |
| field-service | field_service | CustomerEquipment | record |
| field-service | field_service | FieldServiceSettings | record |
| field-service | field_service | ServiceAppointment | cancel_appointment |
| field-service | field_service | ServiceAppointment | record |
| field-service | field_service | ServiceAppointmentTechnician | record |
| field-service | field_service | ServiceChecklistTemplate | record |
| field-service | field_service | ServiceChecklistTemplateItem | record |
| field-service | field_service | ServiceContract | record |
| field-service | field_service | ServiceRequest | make_work_order |
| field-service | field_service | ServiceRequest | record |
| field-service | field_service | ServiceRequest | reject |
| field-service | field_service | ServiceRequest | tracking_link |
| field-service | field_service | ServiceSkill | record |
| field-service | field_service | ServiceSlaTarget | record |
| field-service | field_service | ServiceTerritory | record |
| field-service | field_service | ServiceWorkOrder | arrive |
| field-service | field_service | ServiceWorkOrder | cancel_work_order |
| field-service | field_service | ServiceWorkOrder | complete |
| field-service | field_service | ServiceWorkOrder | create_invoice |
| field-service | field_service | ServiceWorkOrder | dispatch |
| field-service | field_service | ServiceWorkOrder | record |
| field-service | field_service | ServiceWorkOrder | start_travel |
| field-service | field_service | ServiceWorkOrderChecklist | record |
| field-service | field_service | ServiceWorkOrderCrew | record |
| field-service | field_service | ServiceWorkOrderExpense | record |
| field-service | field_service | ServiceWorkOrderLabour | record |
| field-service | field_service | ServiceWorkOrderPart | record |
| field-service | field_service | ServiceWorkOrderSkill | record |
| field-service | field_service | ServiceWorkingHour | record |
| field-service | field_service | Technician | record |
| field-service | field_service | TechnicianSkill | record |
| forms | forms | Form | close |
| forms | forms | Form | duplicate |
| forms | forms | Form | prefill_link |
| forms | forms | Form | publish |
| forms | forms | Form | record |
| forms | forms | Form | record_response |
| forms | forms | FormFieldMap | record |
| forms | forms | FormNotifyUser | record |
| forms | forms | FormQuestion | record |
| forms | forms | FormResponse | create_record |
| forms | forms | FormResponse | mark_reviewed |
| forms | forms | FormResponse | mark_spam |
| forms | forms | FormResponse | not_spam |
| forms | forms | FormResponse | record |
| forms | forms | FormsSettings | record |
| government | government | ApplicationDocument | record |
| government | government | ApplicationReview | record |
| government | government | CaseCategory | record |
| government | government | GovernmentSettings | record |
| government | government | Permit | record |
| government | government | Permit | renew |
| government | government | Permit | revoke |
| government | government | PermitApplication | appeal |
| government | government | PermitApplication | approve |
| government | government | PermitApplication | decide_appeal |
| government | government | PermitApplication | issue |
| government | government | PermitApplication | pass_stage |
| government | government | PermitApplication | record |
| government | government | PermitApplication | reject |
| government | government | PermitApplication | submit_application |
| government | government | PermitApplication | take_up |
| government | government | PermitApplication | withdraw |
| government | government | PermitDocument | record |
| government | government | PermitStage | record |
| government | government | PermitType | record |
| government | government | PublicCase | record |
| grc | grc | Control | record |
| grc | grc | ControlEvidence | record |
| grc | grc | ControlTest | record |
| grc | grc | Finding | record |
| grc | grc | GrcSettings | record |
| grc | grc | Policy | acknowledge |
| grc | grc | Policy | publish |
| grc | grc | Policy | record |
| grc | grc | Policy | retire |
| grc | grc | PolicyAcknowledgement | record |
| grc | grc | Risk | record |
| grc | grc | RiskAcceptance | accept_risk |
| grc | grc | RiskAcceptance | record |
| grc | grc | RiskAcceptance | reject_acceptance |
| grc | grc | RiskAcceptance | revoke_acceptance |
| grc | grc | RiskControl | record |
| healthcare | healthcare | Appointment | cancel_appointment |
| healthcare | healthcare | Appointment | check_in |
| healthcare | healthcare | Appointment | complete |
| healthcare | healthcare | Appointment | no_show |
| healthcare | healthcare | Appointment | record |
| healthcare | healthcare | AppointmentType | record |
| healthcare | healthcare | ConsentForm | record |
| healthcare | healthcare | FeeValidity | record |
| healthcare | healthcare | HealthcareSettings | record |
| healthcare | healthcare | InsuranceClaim | record |
| healthcare | healthcare | InsuranceClaim | reject |
| healthcare | healthcare | Patient | record |
| healthcare | healthcare | PatientConsent | record |
| healthcare | healthcare | PatientConsent | withdraw |
| healthcare | healthcare | Practitioner | record |
| healthcare | healthcare | PractitionerSlot | record |
| helpdesk | helpdesk | AgentProfile | record |
| helpdesk | helpdesk | EscalationRule | record |
| helpdesk | helpdesk | InboundLog | discard |
| helpdesk | helpdesk | InboundLog | record |
| helpdesk | helpdesk | InboundLog | release |
| helpdesk | helpdesk | KbArticle | mark_helpful |
| helpdesk | helpdesk | KbArticle | mark_not_helpful |
| helpdesk | helpdesk | KbArticle | record |
| helpdesk | helpdesk | KbCategory | record |
| helpdesk | helpdesk | MacroStep | record |
| helpdesk | helpdesk | MaintenanceSchedule | make_visit |
| helpdesk | helpdesk | MaintenanceSchedule | record |
| helpdesk | helpdesk | MaintenanceScheduleDetail | record |
| helpdesk | helpdesk | MaintenanceScheduleItem | record |
| helpdesk | helpdesk | MaintenanceVisit | record |
| helpdesk | helpdesk | MaintenanceVisitPurpose | record |
| helpdesk | helpdesk | SavedReply | record |
| helpdesk | helpdesk | SavedReply | used |
| helpdesk | helpdesk | ServiceLevelAgreement | record |
| helpdesk | helpdesk | SlaPriority | record |
| helpdesk | helpdesk | SupportAddress | record |
| helpdesk | helpdesk | SupportBrand | record |
| helpdesk | helpdesk | SupportContract | record |
| helpdesk | helpdesk | SupportMacro | record |
| helpdesk | helpdesk | SupportSettings | record |
| helpdesk | helpdesk | SupportTeam | record |
| helpdesk | helpdesk | SupportTeamMember | record |
| helpdesk | helpdesk | TagRule | record |
| helpdesk | helpdesk | Ticket | apply_macro |
| helpdesk | helpdesk | Ticket | approve_outside_entitlement |
| helpdesk | helpdesk | Ticket | decline_outside_entitlement |
| helpdesk | helpdesk | Ticket | make_warranty_claim |
| helpdesk | helpdesk | Ticket | merge_tickets |
| helpdesk | helpdesk | Ticket | rate |
| helpdesk | helpdesk | Ticket | record |
| helpdesk | helpdesk | TicketAssignmentRule | record |
| helpdesk | helpdesk | TicketMessage | record |
| helpdesk | helpdesk | TicketTag | record |
| helpdesk | helpdesk | TicketType | record |
| helpdesk | helpdesk | WarrantyClaim | make_maintenance_visit |
| helpdesk | helpdesk | WarrantyClaim | record |
| hospitality | hospitality | Folio | record |
| hospitality | hospitality | FolioCharge | record |
| hospitality | hospitality | FolioPayment | record |
| hospitality | hospitality | HotelProperty | night_audit |
| hospitality | hospitality | HotelProperty | open_business_date |
| hospitality | hospitality | HotelProperty | record |
| hospitality | hospitality | HousekeepingTask | cleaned |
| hospitality | hospitality | HousekeepingTask | inspect |
| hospitality | hospitality | HousekeepingTask | record |
| hospitality | hospitality | NightAudit | record |
| hospitality | hospitality | RatePlan | record |
| hospitality | hospitality | RateSeason | record |
| hospitality | hospitality | Room | record |
| hospitality | hospitality | RoomAmenity | record |
| hospitality | hospitality | RoomCharge | record |
| hospitality | hospitality | RoomType | record |
| hospitality | hospitality | Stay | cancel_stay |
| hospitality | hospitality | Stay | check_in |
| hospitality | hospitality | Stay | check_out |
| hospitality | hospitality | Stay | record |
| hospitality | hospitality | Stay | take_deposit |
| hospitality | hospitality | StayDeposit | record |
| hr | hr | ApplicantStageMove | record |
| hr | hr | Appraisal | record |
| hr | hr | AppraisalCycle | record |
| hr | hr | AppraisalGoal | record |
| hr | hr | AppraisalTemplate | record |
| hr | hr | AppraisalTemplateGoal | record |
| hr | hr | Attendance | record |
| hr | hr | AttendanceRequest | record |
| hr | hr | Branch | record |
| hr | hr | ChecklistTemplate | record |
| hr | hr | ChecklistTemplateTask | record |
| hr | hr | Department | record |
| hr | hr | Designation | record |
| hr | hr | Employee | record |
| hr | hr | EmployeeActivity | record |
| hr | hr | EmployeeCheckin | record |
| hr | hr | EmployeeDocument | record |
| hr | hr | EmployeeDocument | verify |
| hr | hr | EmployeeDocumentType | record |
| hr | hr | EmployeeGrade | record |
| hr | hr | EmployeeLetter | record |
| hr | hr | EmployeeOnboarding | record |
| hr | hr | EmployeePromotion | record |
| hr | hr | EmployeeSeparation | record |
| hr | hr | EmployeeTransfer | record |
| hr | hr | EmploymentType | record |
| hr | hr | HolidayList | add_weekly_offs |
| hr | hr | HolidayList | record |
| hr | hr | HolidayListDay | record |
| hr | hr | Interview | record |
| hr | hr | InterviewDetail | record |
| hr | hr | InterviewFeedback | record |
| hr | hr | InterviewScore | record |
| hr | hr | JobApplicant | record |
| hr | hr | JobCriterion | record |
| hr | hr | JobOffer | accept |
| hr | hr | JobOffer | make_employee |
| hr | hr | JobOffer | record |
| hr | hr | JobOffer | reject |
| hr | hr | JobOpening | record |
| hr | hr | JobRequisition | record |
| hr | hr | JobStage | record |
| hr | hr | LeaveAllocation | record |
| hr | hr | LeaveApplication | record |
| hr | hr | LeaveLedgerEntry | record |
| hr | hr | LeavePolicy | accrue |
| hr | hr | LeavePolicy | assign_allocations |
| hr | hr | LeavePolicy | record |
| hr | hr | LeavePolicyDetail | record |
| hr | hr | LeaveType | record |
| hr | hr | RecruitmentSettings | record |
| hr | hr | ShiftAssignment | record |
| hr | hr | ShiftType | mark_attendance |
| hr | hr | ShiftType | record |
| hr | hr | TrainingAttendee | record |
| hr | hr | TrainingEvent | record |
| hr | hr | TrainingProgram | record |
| hr | hr | TrainingRecord | record |
| hr | hr_erp | Company | setup_hr_accounts |
| hr | hr_erp | EmployeeAdvance | make_payment_entry |
| hr | hr_erp | EmployeeAdvance | make_return_entry |
| hr | hr_erp | EmployeeAdvance | record |
| hr | hr_erp | EmployeeSeparation | make_full_and_final |
| hr | hr_erp | ExpenseClaim | get_advances |
| hr | hr_erp | ExpenseClaim | make_payment_entry |
| hr | hr_erp | ExpenseClaim | record |
| hr | hr_erp | ExpenseClaimAccount | record |
| hr | hr_erp | ExpenseClaimAdvance | record |
| hr | hr_erp | ExpenseClaimDetail | record |
| hr | hr_erp | ExpenseClaimTax | record |
| hr | hr_erp | ExpenseClaimType | record |
| hr | hr_erp | FullAndFinalLine | record |
| hr | hr_erp | FullAndFinalStatement | get_outstanding |
| hr | hr_erp | FullAndFinalStatement | make_payment_entry |
| hr | hr_erp | FullAndFinalStatement | record |
| hr | payroll | AdditionalSalary | record |
| hr | payroll | AdditionalSalary | stop_or_change |
| hr | payroll | EmployeeTaxExemptionCategory | record |
| hr | payroll | EmployeeTaxExemptionDeclaration | record |
| hr | payroll | EmployeeTaxExemptionDeclaration | verify_proofs |
| hr | payroll | IncomeTaxCharge | record |
| hr | payroll | IncomeTaxSlab | record |
| hr | payroll | LeaveEncashment | record |
| hr | payroll | PayrollEmployeeDetail | record |
| hr | payroll | PayrollEntry | create_salary_slips |
| hr | payroll | PayrollEntry | get_employees |
| hr | payroll | PayrollEntry | record |
| hr | payroll | PayrollEntry | submit_salary_slips |
| hr | payroll | PayrollLookupRow | record |
| hr | payroll | PayrollLookupTable | record |
| hr | payroll | PayrollOpening | record |
| hr | payroll | PayrollPeriod | record |
| hr | payroll | SalaryAdjustment | record |
| hr | payroll | SalaryArrear | record |
| hr | payroll | SalaryComponent | record |
| hr | payroll | SalaryDetail | record |
| hr | payroll | SalarySlip | choose_late_changes |
| hr | payroll | SalarySlip | hold_salary |
| hr | payroll | SalarySlip | make_correction |
| hr | payroll | SalarySlip | record |
| hr | payroll | SalarySlip | release_salary |
| hr | payroll | SalaryStructure | record |
| hr | payroll | SalaryStructure | set_active |
| hr | payroll | SalaryStructureAssignment | record |
| hr | payroll | TaxExemptionDeclarationRow | record |
| hr | payroll | TaxSlab | record |
| hr | payroll_erp | EmployeeLoan | defer_instalment |
| hr | payroll_erp | EmployeeLoan | record |
| hr | payroll_erp | EmployeeLoan | repay |
| hr | payroll_erp | EmployeeLoan | write_off |
| hr | payroll_erp | LoanEvent | record |
| hr | payroll_erp | LoanRepaymentRow | record |
| hr | payroll_erp | PayrollEntry | bank_file |
| hr | payroll_erp | PayrollEntry | make_bank_entry |
| hr | payroll_erp | PayrollEntry | record_payment_elsewhere |
| hr | payroll_erp | PayrollEntry | undo_payment_elsewhere |
| hr | payroll_erp | SalaryComponentAccount | record |
| hr | payroll_erp | SalaryLoanRepayment | record |
| intelligence | intelligence | Example | accept |
| intelligence | intelligence | Example | record |
| intelligence | intelligence | Question | record |
| intranet | intranet | Announcement | acknowledge |
| intranet | intranet | Announcement | archive |
| intranet | intranet | Announcement | publish |
| intranet | intranet | Announcement | record |
| intranet | intranet | AnnouncementAck | record |
| intranet | intranet | AnnouncementRecipient | record |
| intranet | intranet | IntranetSpace | record |
| intranet | intranet | SpaceLink | record |
| intranet | intranet | SpaceMember | record |
| itsm | itsm | CatalogRequest | approve_request |
| itsm | itsm | CatalogRequest | cancel_request |
| itsm | itsm | CatalogRequest | fulfil |
| itsm | itsm | CatalogRequest | record |
| itsm | itsm | CatalogRequest | reject_request |
| itsm | itsm | ChangeAnswer | record |
| itsm | itsm | ChangeFreeze | record |
| itsm | itsm | ChangeItem | record |
| itsm | itsm | ChangeTemplate | record |
| itsm | itsm | ChangeType | record |
| itsm | itsm | CiAttribute | record |
| itsm | itsm | CiClass | record |
| itsm | itsm | CiRelation | record |
| itsm | itsm | ConfigurationItem | record |
| itsm | itsm | FulfilmentStep | record |
| itsm | itsm | Incident | record |
| itsm | itsm | ItCategory | record |
| itsm | itsm | ItChange | approve_change |
| itsm | itsm | ItChange | close_change |
| itsm | itsm | ItChange | fail_change |
| itsm | itsm | ItChange | implement |
| itsm | itsm | ItChange | record |
| itsm | itsm | ItChange | reject_change |
| itsm | itsm | ItChange | review_change |
| itsm | itsm | ItChange | submit_change |
| itsm | itsm | ItGroup | record |
| itsm | itsm | ItGroupMember | record |
| itsm | itsm | ItNote | record |
| itsm | itsm | ItSubscriber | record |
| itsm | itsm | ItsmSettings | record |
| itsm | itsm | KnownError | record |
| itsm | itsm | OfferingQuestion | record |
| itsm | itsm | PriorityMatrix | record |
| itsm | itsm | Problem | record |
| itsm | itsm | RelationType | record |
| itsm | itsm | RequestAnswer | record |
| itsm | itsm | RequestTask | complete_task |
| itsm | itsm | RequestTask | record |
| itsm | itsm | RiskChoice | record |
| itsm | itsm | RiskQuestion | record |
| itsm | itsm | ServiceOffering | record |
| live | live | Broadcast | call_off |
| live | live | Broadcast | end |
| live | live | Broadcast | issue_publisher_link |
| live | live | Broadcast | issue_viewer_link |
| live | live | Broadcast | record |
| live | live | Broadcast | revoke_links |
| live | live | BroadcastLink | record |
| live | live | BroadcastLink | revoke |
| live | live | BroadcastPublisher | record |
| live | live | LiveSettings | record |
| live | live | LiveSettings | set_signing_key |
| lms | lms | LmsAcceptedAnswer | record |
| lms | lms | LmsAssignment | record |
| lms | lms | LmsAssignmentSubmission | grade |
| lms | lms | LmsAssignmentSubmission | record |
| lms | lms | LmsAttemptAnswer | record |
| lms | lms | LmsCategory | record |
| lms | lms | LmsCertificate | record |
| lms | lms | LmsCertificate | revoke |
| lms | lms | LmsChapter | record |
| lms | lms | LmsCohort | mark_attendance |
| lms | lms | LmsCohort | record |
| lms | lms | LmsCohort | schedule_sessions |
| lms | lms | LmsCohort | session_attendance |
| lms | lms | LmsCohortInstructor | record |
| lms | lms | LmsCohortSession | record |
| lms | lms | LmsCourse | enroll_learners |
| lms | lms | LmsCourse | record |
| lms | lms | LmsCourseInstructor | record |
| lms | lms | LmsCoursePrerequisite | record |
| lms | lms | LmsEnrollment | reactivate |
| lms | lms | LmsEnrollment | record |
| lms | lms | LmsEnrollment | withdraw |
| lms | lms | LmsEnrollmentRule | preview |
| lms | lms | LmsEnrollmentRule | record |
| lms | lms | LmsGradeBand | record |
| lms | lms | LmsGradeCategory | record |
| lms | lms | LmsGradeEntry | record |
| lms | lms | LmsGradeItem | record |
| lms | lms | LmsGradingScale | record |
| lms | lms | LmsLearningPath | join |
| lms | lms | LmsLearningPath | record |
| lms | lms | LmsLearningPathCourse | record |
| lms | lms | LmsLesson | record |
| lms | lms | LmsLessonProgress | record |
| lms | lms | LmsLtiTool | record |
| lms | lms | LmsPackageProgress | record |
| lms | lms | LmsPost | close |
| lms | lms | LmsPost | mark_answer |
| lms | lms | LmsPost | pin |
| lms | lms | LmsPost | record |
| lms | lms | LmsPost | remove |
| lms | lms | LmsPostFollower | record |
| lms | lms | LmsProgramme | record |
| lms | lms | LmsProgrammeCourse | record |
| lms | lms | LmsQuestion | record |
| lms | lms | LmsQuestionCategory | record |
| lms | lms | LmsQuestionOption | record |
| lms | lms | LmsQuiz | record |
| lms | lms | LmsQuizAttempt | grade_answers |
| lms | lms | LmsQuizAttempt | record |
| lms | lms | LmsQuizAttempt | review |
| lms | lms | LmsQuizDraw | record |
| lms | lms | LmsQuizQuestion | record |
| lms | lms | LmsRubric | record |
| lms | lms | LmsRubricCriterion | record |
| lms | lms | LmsRubricLevel | record |
| lms | lms | LmsRuleCriterion | record |
| lms | lms | LmsSettings | record |
| lms | lms_payments | LmsBundleCourse | record |
| lms | lms_payments | LmsCourseBundle | buy |
| lms | lms_payments | LmsCourseBundle | record |
| lms | lms_payments | LmsCoursePurchase | record |
| logistics | logistics | Depot | record |
| logistics | logistics | Driver | record |
| logistics | logistics | FuelLog | record |
| logistics | logistics | ProofOfDelivery | record |
| logistics | logistics | Trip | cancel_trip |
| logistics | logistics | Trip | complete |
| logistics | logistics | Trip | dispatch |
| logistics | logistics | Trip | plan_route |
| logistics | logistics | Trip | record |
| logistics | logistics | Trip | record_weight |
| logistics | logistics | TripStop | record |
| logistics | logistics | Vehicle | record |
| logistics | logistics | Vehicle | serviced |
| metrics | metrics | BusinessTerm | record |
| metrics | metrics | Dataset | certify |
| metrics | metrics | Dataset | deprecate |
| metrics | metrics | Dataset | record |
| metrics | metrics | ExternalSource | record |
| metrics | metrics | Metric | certify |
| metrics | metrics | Metric | deprecate |
| metrics | metrics | Metric | record |
| metrics | metrics | Metric | snapshot |
| metrics | metrics | MetricSnapshot | record |
| metrics | metrics | MetricSubscription | record |
| metrics | metrics | MetricTerm | record |
| nonprofit | nonprofit | Donation | record |
| nonprofit | nonprofit | Donation | refund |
| nonprofit | nonprofit | DonationRefund | record |
| nonprofit | nonprofit | Donor | record |
| nonprofit | nonprofit | Fund | record |
| nonprofit | nonprofit | FundAccount | record |
| nonprofit | nonprofit | FundSpend | record |
| nonprofit | nonprofit | Grant | record |
| nonprofit | nonprofit | GrantReport | record |
| nonprofit | nonprofit | Member | record |
| nonprofit | nonprofit | Membership | cancel_membership |
| nonprofit | nonprofit | Membership | make_invoice |
| nonprofit | nonprofit | Membership | record |
| nonprofit | nonprofit | MembershipType | record |
| nonprofit | nonprofit | NonprofitSettings | record |
| nonprofit | nonprofit | Volunteer | record |
| nonprofit | nonprofit | VolunteerShift | record |
| nonprofit | nonprofit | VolunteerSkill | record |
| objectives | objectives | CheckIn | record |
| objectives | objectives | KeyResult | record |
| objectives | objectives | KeyResultProject | record |
| objectives | objectives | Objective | close_objective |
| objectives | objectives | Objective | record |
| objectives | objectives | ObjectivePerson | record |
| objectives | objectives | ObjectivesSettings | record |
| objectives | objectives | OkrCycle | close_cycle |
| objectives | objectives | OkrCycle | record |
| objectives | objectives | OkrCycle | start_cycle |
| ops | ops | AcceptanceProcedure | record |
| ops | ops | AcceptanceResult | record |
| ops | ops | AcceptanceRun | record |
| ops | ops | AcceptanceStepDef | record |
| ops | ops | AutomationEnvelope | record |
| ops | ops | Device | record |
| ops | ops | DeviceMetric | record |
| ops | ops | DeviceOperation | record |
| ops | ops | DeviceProfile | record |
| ops | ops | EnvelopeDevice | record |
| ops | ops | EnvelopeLimit | record |
| ops | ops | Site | record |
| ops | ops | SiteArea | record |
| ops | ops | SiteMember | record |
| platform | contacts | Address | record |
| platform | contacts | Contact | record |
| platform | contacts | ContactEmail | record |
| platform | contacts | ContactPhone | record |
| platform | core | Brand | record |
| platform | core | BrandLink | record |
| platform | core | Company | record |
| platform | core | Currency | record |
| platform | core | Embedding | record |
| platform | core | ExchangeRate | record |
| platform | core | InterfaceWord | record |
| platform | core | LetterHead | record |
| platform | core | PrintSettings | record |
| platform | core | Uom | record |
| platform | parties | Customer | record |
| platform | parties | CustomerGroup | record |
| platform | parties | Supplier | record |
| platform | parties | SupplierGroup | record |
| platform | products | Item | record |
| platform | products | ItemGroup | record |
| platform | products | ItemPrice | record |
| platform | products | ItemUom | record |
| platform | products | PriceList | record |
| platform | project_records | Project | record |
| pos | pos | ItemBarcode | record |
| pos | pos | LoyaltyPointEntry | record |
| pos | pos | LoyaltyProgram | record |
| pos | pos | LoyaltyTier | record |
| pos | pos | PosApproval | record |
| pos | pos | PosCashMovement | record |
| pos | pos | PosClosingDenomination | record |
| pos | pos | PosClosingEntry | record |
| pos | pos | PosClosingPayment | record |
| pos | pos | PosClosingTax | record |
| pos | pos | PosCustomerGroup | record |
| pos | pos | PosInvoice | record |
| pos | pos | PosInvoice | void |
| pos | pos | PosInvoiceApproval | record |
| pos | pos | PosInvoiceItem | record |
| pos | pos | PosInvoicePayment | record |
| pos | pos | PosInvoiceVoid | record |
| pos | pos | PosItemGroup | record |
| pos | pos | PosOpeningBalance | record |
| pos | pos | PosOpeningEntry | record |
| pos | pos | PosPriceDifference | record |
| pos | pos | PosPriceDifference | review |
| pos | pos | PosProfile | record |
| pos | pos | PosProfilePayment | record |
| pos | pos | PosProfileUser | record |
| pos | pos | PosReason | record |
| pos | pos | PosReceiptEvent | record |
| pos | pos | PosReturnFee | record |
| pos | pos | PosReturnPolicy | record |
| pos | pos | PosReturnPolicyMode | record |
| pos | pos | PosRoleLimit | record |
| pos | pos | PosStockShortfall | record |
| pos | pos | PosStockShortfall | resolve |
| projects | projects | ActivityCost | record |
| projects | projects | ActivityType | record |
| projects | projects | ChangeRequest | approve |
| projects | projects | ChangeRequest | record |
| projects | projects | ChangeRequest | reject |
| projects | projects | Portfolio | record |
| projects | projects | PortfolioProject | record |
| projects | projects | Project | complete |
| projects | projects | Project | create_from_template |
| projects | projects | Project | save_as_template |
| projects | projects | ProjectClientPerson | record |
| projects | projects | ProjectIssue | record |
| projects | projects | ProjectMember | record |
| projects | projects | ProjectPerson | record |
| projects | projects | ProjectRisk | record |
| projects | projects | ProjectType | record |
| projects | projects | ProjectsSettings | record |
| projects | projects | RateCard | record |
| projects | projects | ResourceAllocation | record |
| projects | projects | Task | make_milestone_invoice |
| projects | projects | Task | record |
| projects | projects | TaskAssignee | record |
| projects | projects | TaskDependency | record |
| projects | projects | TaskStatus | record |
| projects | projects | TaskWorkflow | record |
| projects | projects | TaskWorkflowStatus | record |
| projects | projects | Timesheet | record |
| projects | projects | Timesheet | start_timer |
| projects | projects | Timesheet | stop_timer |
| projects | projects | TimesheetDetail | record |
| projects | projects_erp | Project | make_sales_invoice |
| projects | projects_erp | Timesheet | make_sales_invoice |
| property | property | Building | record |
| property | property | Inspection | record |
| property | property | InspectionFinding | record |
| property | property | Lease | activate |
| property | property | Lease | give_notice |
| property | property | Lease | record |
| property | property | Lease | return_deposit |
| property | property | Lease | review_rent |
| property | property | Lease | terminate |
| property | property | LeaseCharge | record |
| property | property | LeaseRentReview | record |
| property | property | OwnerStatement | bill_owner |
| property | property | OwnerStatement | record |
| property | property | OwnerStatementExpense | record |
| property | property | PropertySettings | record |
| property | property | RentIndex | record |
| property | property | RentIndexValue | record |
| property | property | RentInvoice | record |
| property | property | RepairRequest | record |
| property | property | ServiceChargeBalance | record |
| property | property | ServiceChargeBudget | activate_budget |
| property | property | ServiceChargeBudget | reconcile |
| property | property | ServiceChargeBudget | record |
| property | property | ServiceChargeHead | record |
| property | property | Unit | record |
| restaurant | restaurant | DiningTable | record |
| restaurant | restaurant | KitchenTicket | ready |
| restaurant | restaurant | KitchenTicket | record |
| restaurant | restaurant | KitchenTicket | served |
| restaurant | restaurant | KitchenTicket | start |
| restaurant | restaurant | Menu | record |
| restaurant | restaurant | MenuDish | record |
| restaurant | restaurant | MenuModifier | record |
| restaurant | restaurant | OrderBill | record |
| restaurant | restaurant | OrderLine | record |
| restaurant | restaurant | Outlet | record |
| restaurant | restaurant | RestaurantOrder | bill |
| restaurant | restaurant | RestaurantOrder | cancel_order |
| restaurant | restaurant | RestaurantOrder | delivered |
| restaurant | restaurant | RestaurantOrder | dispatch |
| restaurant | restaurant | RestaurantOrder | move_to |
| restaurant | restaurant | RestaurantOrder | record |
| restaurant | restaurant | RestaurantOrder | send_to_kitchen |
| restaurant | restaurant | RestaurantOrder | settle |
| restaurant | restaurant | TableReservation | record |
| restaurant | restaurant | TicketItem | record |
| retail | retail | CollectOrder | bring_from |
| retail | retail | CollectOrder | cancel_collect |
| retail | retail | CollectOrder | hand_over |
| retail | retail | CollectOrder | make_ready |
| retail | retail | CollectOrder | record |
| retail | retail | Franchisee | record |
| retail | retail | RetailSettings | record |
| retail | retail | RoyaltyReport | invoice_royalty |
| retail | retail | RoyaltyReport | record |
| retail | retail | StoreReturn | cancel_return |
| retail | retail | StoreReturn | record |
| retail | retail | StoreReturn | take_back |
| retail | retail | StoreReturnItem | record |
| retail | retail | StoreShipment | cancel_shipment |
| retail | retail | StoreShipment | record |
| retail | retail | StoreShipment | ship_it |
| retail | retail | StoreTransfer | cancel_transfer |
| retail | retail | StoreTransfer | receive_part |
| retail | retail | StoreTransfer | receive_transfer |
| retail | retail | StoreTransfer | record |
| retail | retail | StoreTransfer | reject_transfer |
| retail | retail | StoreTransfer | send_transfer |
| retail | retail | StoreTransfer | write_off_rest |
| retail | retail | StoreTransferItem | record |
| sign | sign | SignEvent | record |
| sign | sign | SignField | record |
| sign | sign | SignRequest | record |
| sign | sign | SignRequest | remind |
| sign | sign | SignRequest | resend |
| sign | sign | SignRequest | send |
| sign | sign | SignRequest | verify |
| sign | sign | SignRequest | void |
| sign | sign | SignRequestSigner | record |
| sign | sign | SignSettings | record |
| sign | sign | SignSettings | rotate_signing_key |
| sign | sign | SignTemplate | create_request |
| sign | sign | SignTemplate | record |
| sign | sign | SignTemplateRole | record |
| social | social | SocialAccount | check |
| social | social | SocialAccount | choose |
| social | social | SocialAccount | disconnect |
| social | social | SocialAccount | record |
| social | social | SocialBrand | media_from_address |
| social | social | SocialBrand | record |
| social | social | SocialBrand | write_new |
| social | social | SocialDigestRun | record |
| social | social | SocialFeed | record |
| social | social | SocialFeedItem | record |
| social | social | SocialInsight | record |
| social | social | SocialItem | record |
| social | social | SocialLinkTemplate | record |
| social | social | SocialMedia | record |
| social | social | SocialMediaAsset | record |
| social | social | SocialMessage | record |
| social | social | SocialMessage | reply |
| social | social | SocialMetric | record |
| social | social | SocialNoticeOptOut | record |
| social | social | SocialPlug | record |
| social | social | SocialPlugRun | record |
| social | social | SocialPost | adapt |
| social | social | SocialPost | add_to_queue |
| social | social | SocialPost | describe |
| social | social | SocialPost | duplicate |
| social | social | SocialPost | hashtags |
| social | social | SocialPost | picture |
| social | social | SocialPost | publish_now |
| social | social | SocialPost | record |
| social | social | SocialPost | reschedule |
| social | social | SocialPost | retry |
| social | social | SocialPost | review_link |
| social | social | SocialPost | rewrite |
| social | social | SocialPost | save_as_template |
| social | social | SocialPost | send_for_review |
| social | social | SocialPost | stop_repeat |
| social | social | SocialPost | thread |
| social | social | SocialPost | unschedule |
| social | social | SocialPost | write |
| social | social | SocialPostingTime | record |
| social | social | SocialPublication | delete_remote |
| social | social | SocialPublication | record |
| social | social | SocialReply | record |
| social | social | SocialReview | record |
| social | social | SocialSavedReply | record |
| social | social | SocialSet | record |
| social | social | SocialSet | use_set |
| social | social | SocialSettings | record |
| social | social | SocialSignature | record |
| social | social | SocialSnippet | record |
| social | social | SocialTarget | record |
| social | social | SocialTemplate | record |
| social | social | SocialTemplate | use_template |
| social | social | SocialVariable | record |
| social | social | SocialWritingPreset | record |
| social | social | SocialWritingUse | record |
| studio | studio | Dashboard | record |
| studio | studio | DashboardChart | record |
| studio | studio | NumberCard | record |
| studio | studio | Report | record |
| studio | studio | Report | run |
| studio | studio | Space | record |
| studio | studio | StudioRole | record |
| website | website | WebPage | publish |
| website | website | WebPage | record |
| website | website | WebPage | unpublish |
| website | website | WebsiteSettings | record |

## Doors outside the kernel

| App | Where | Door |
|---|---|---|
| bookings | `packages/bookings/package.yaml` | a table in neither money_tables nor plain_tables: bookings_notice |
| bookings | `packages/bookings/package.yaml` | a table in neither money_tables nor plain_tables: bookings_outside_busy |
| bookings | `packages/bookings/package.yaml` | a table in neither money_tables nor plain_tables: bookings_token |
| bookings | `src/departures.rs:14` | EventSink without agent_classes |
| bookings | `src/departures.rs:21` | SQL writing an entity's table: e_booking_staff |
| campaigns | `packages/campaigns/package.yaml` | a table in neither money_tables nor plain_tables: campaigns_attribution |
| campaigns | `packages/campaigns/package.yaml` | a table in neither money_tables nor plain_tables: campaigns_click |
| campaigns | `packages/campaigns/package.yaml` | a table in neither money_tables nor plain_tables: campaigns_contact_change |
| campaigns | `packages/campaigns/package.yaml` | a table in neither money_tables nor plain_tables: campaigns_journey_event |
| campaigns | `packages/campaigns/package.yaml` | a table in neither money_tables nor plain_tables: campaigns_journey_log |
| campaigns | `packages/campaigns/package.yaml` | a table in neither money_tables nor plain_tables: campaigns_journey_member |
| campaigns | `packages/campaigns/package.yaml` | a table in neither money_tables nor plain_tables: campaigns_link |
| campaigns | `packages/campaigns/package.yaml` | a table in neither money_tables nor plain_tables: campaigns_segment_change |
| campaigns | `packages/campaigns/package.yaml` | a table in neither money_tables nor plain_tables: campaigns_segment_member |
| campaigns | `packages/campaigns/package.yaml` | a table in neither money_tables nor plain_tables: campaigns_webhook_event |
| campaigns | `src/campaign.rs:241` | SQL writing an entity's table: e_campaign_recipient |
| campaigns | `src/campaign.rs:432` | SQL writing an entity's table: e_email_campaign |
| campaigns | `src/campaign.rs:522` | SQL writing an entity's table: e_campaign_recipient |
| campaigns | `src/campaign.rs:666` | SQL writing an entity's table: e_campaign_recipient |
| campaigns | `src/campaign.rs:724` | SQL writing an entity's table: e_campaign_recipient |
| campaigns | `src/campaign.rs:787` | SQL writing an entity's table: e_campaign_recipient |
| campaigns | `src/channels.rs:146` | SQL writing an entity's table: e_campaign_recipient |
| campaigns | `src/contact.rs:289` | SQL writing an entity's table: e_journey_enrollment |
| campaigns | `src/contact.rs:317` | SQL writing an entity's table: e_email_suppression |
| campaigns | `src/contact.rs:332` | SQL writing an entity's table: e_email_suppression |
| campaigns | `src/delivery.rs:143` | SQL writing an entity's table: e_marketing_contact |
| campaigns | `src/delivery.rs:59` | SQL writing an entity's table: e_campaign_recipient |
| campaigns | `src/delivery.rs:80` | SQL writing an entity's table: e_campaign_recipient |
| campaigns | `src/events.rs:180` | EventSink without agent_classes |
| campaigns | `src/events.rs:262` | SQL writing an entity's table: e_journey_enrollment |
| campaigns | `src/events.rs:279` | SQL writing an entity's table: e_journey_enrollment |
| campaigns | `src/events.rs:303` | SQL writing an entity's table: e_journey_enrollment |
| campaigns | `src/import.rs:164` | SQL writing an entity's table: e_marketing_contact |
| campaigns | `src/import.rs:39` | SQL writing an entity's table: e_marketing_contact |
| campaigns | `src/import.rs:60` | SQL writing an entity's table: e_email_suppression |
| campaigns | `src/journey.rs:233` | SQL writing an entity's table: e_journey_enrollment |
| campaigns | `src/journey.rs:423` | SQL writing an entity's table: e_journey_enrollment |
| campaigns | `src/journey.rs:699` | SQL writing an entity's table: e_campaign_recipient |
| campaigns | `src/journey.rs:726` | SQL writing an entity's table: e_campaign_recipient |
| campaigns | `src/journey.rs:736` | SQL writing an entity's table: e_campaign_recipient |
| campaigns | `src/journey.rs:767` | SQL writing an entity's table: e_campaign_recipient |
| campaigns | `src/journey.rs:933` | SQL writing an entity's table: e_journey_enrollment |
| campaigns | `src/public.rs:166` | SQL writing an entity's table: e_campaign_recipient |
| campaigns | `src/public.rs:204` | SQL writing an entity's table: e_campaign_recipient |
| campaigns | `src/public.rs:264` | SQL writing an entity's table: e_campaign_recipient |
| campaigns | `src/public.rs:482` | SQL writing an entity's table: e_subscription_form |
| campaigns | `src/public.rs:576` | SQL writing an entity's table: e_subscription_form |
| campaigns | `src/public.rs:631` | SQL writing an entity's table: e_email_suppression |
| campaigns | `src/topics.rs:254` | SQL writing an entity's table: e_email_suppression |
| commerce | `src/coupon.rs:147` | SQL writing an entity's table: e_coupon_code |
| commerce | `src/coupon.rs:163` | SQL writing an entity's table: e_coupon_code |
| commerce | `src/payment.rs:689` | SQL writing an entity's table: e_payment_request |
| comms | `packages/comms/package.yaml` | a table in neither money_tables nor plain_tables: comms_attendance |
| comms | `packages/comms/package.yaml` | a table in neither money_tables nor plain_tables: comms_calendar_hours |
| comms | `packages/comms/package.yaml` | a table in neither money_tables nor plain_tables: comms_dav_name |
| comms | `packages/comms/package.yaml` | a table in neither money_tables nor plain_tables: comms_event_proposal |
| comms | `packages/comms/package.yaml` | a table in neither money_tables nor plain_tables: comms_mail_cursor |
| comms | `packages/comms/package.yaml` | a table in neither money_tables nor plain_tables: comms_mail_filing |
| comms | `packages/comms/package.yaml` | a table in neither money_tables nor plain_tables: comms_mail_notice |
| comms | `packages/comms/package.yaml` | a table in neither money_tables nor plain_tables: comms_mail_route |
| comms | `packages/comms/package.yaml` | a table in neither money_tables nor plain_tables: comms_mail_sender |
| comms | `packages/comms/package.yaml` | a table in neither money_tables nor plain_tables: comms_mail_sync |
| comms | `packages/comms/package.yaml` | a table in neither money_tables nor plain_tables: comms_meeting |
| comms | `packages/comms/package.yaml` | a table in neither money_tables nor plain_tables: comms_recording |
| comms | `packages/comms/package.yaml` | a table in neither money_tables nor plain_tables: comms_reminder_log |
| comms | `packages/comms/package.yaml` | a table in neither money_tables nor plain_tables: comms_transcript |
| comms | `src/calendars.rs:318` | SQL writing an entity's table: e_calendar |
| comms | `src/calendars.rs:330` | SQL writing an entity's table: e_calendar |
| comms | `src/calendars.rs:354` | SQL writing an entity's table: e_calendar_event |
| comms | `src/chat.rs:741` | SQL writing an entity's table: e_chat_channel |
| comms | `src/inbound.rs:510` | a client of its own |
| comms | `src/inbound.rs:526` | a client of its own |
| comms | `src/inbound.rs:558` | a client of its own |
| comms | `src/inbound.rs:567` | a client of its own |
| comms | `src/inbound.rs:579` | a client of its own |
| comms | `src/inbound.rs:584` | a client of its own |
| comms | `src/inbound.rs:589` | a client of its own |
| comms | `src/inbound.rs:593` | a client of its own |
| comms | `src/inbound.rs:596` | a client of its own |
| comms | `src/inbound.rs:610` | SQL writing an entity's table: e_email_account |
| comms | `src/inbound.rs:614` | SQL writing an entity's table: e_email_account |
| comms | `src/inbound.rs:660` | SQL writing an entity's table: e_email_account |
| comms | `src/mail.rs:113` | a client of its own |
| comms | `src/mail.rs:177` | a client of its own |
| comms | `src/mail.rs:20` | a client of its own |
| comms | `src/mail.rs:202` | a client of its own |
| comms | `src/mail.rs:21` | a client of its own |
| comms | `src/mail.rs:22` | a client of its own |
| comms | `src/mail.rs:225` | a client of its own |
| comms | `src/mail.rs:23` | a client of its own |
| comms | `src/mail.rs:24` | a client of its own |
| comms | `src/mail.rs:25` | a client of its own |
| comms | `src/mail.rs:632` | EventSink without agent_classes |
| comms | `src/mail.rs:753` | a client of its own |
| comms | `src/mail.rs:814` | SQL writing an entity's table: e_communication |
| comms | `src/mail.rs:845` | SQL writing an entity's table: e_communication |
| comms | `src/mail.rs:893` | SQL writing an entity's table: e_communication |
| comms | `src/outbound.rs:75` | a client of its own |
| comms | `src/outbound.rs:88` | a client of its own |
| comms | `src/subscribe.rs:268` | SQL writing an entity's table: e_calendar |
| comms | `src/subscribe.rs:284` | SQL writing an entity's table: e_calendar |
| comms | `src/subscribe.rs:352` | SQL writing an entity's table: e_calendar |
| crm | `packages/crm/package.yaml` | a table in neither money_tables nor plain_tables: crm_filed |
| crm | `packages/crm/package.yaml` | a table in neither money_tables nor plain_tables: crm_filed_mail |
| crm | `packages/crm/package.yaml` | a table in neither money_tables nor plain_tables: crm_sequence_mail |
| crm | `src/accounts.rs:149` | EventSink without agent_classes |
| crm | `src/filing.rs:44` | EventSink without agent_classes |
| crm | `src/score.rs:207` | SQL writing an entity's table: e_lead |
| crm | `src/sequence.rs:254` | SQL writing an entity's table: e_sequence_enrolment |
| crm | `src/sequence.rs:307` | SQL writing an entity's table: e_sequence_enrolment |
| crm | `src/sequence.rs:376` | SQL writing an entity's table: e_sequence_enrolment |
| crm | `src/sequence.rs:387` | SQL writing an entity's table: e_sequence_enrolment |
| crm | `src/sequence.rs:416` | SQL writing an entity's table: e_sequence_enrolment |
| dam | `src/sharing.rs:139` | SQL writing an entity's table: e_asset_share |
| drive | `packages/drive/package.yaml` | a table in neither money_tables nor plain_tables: drive_access_request |
| drive | `packages/drive/package.yaml` | a table in neither money_tables nor plain_tables: drive_doc_image |
| drive | `packages/drive/package.yaml` | a table in neither money_tables nor plain_tables: drive_doc_words |
| drive | `packages/drive/package.yaml` | a table in neither money_tables nor plain_tables: drive_presence |
| drive | `packages/drive/package.yaml` | a table in neither money_tables nor plain_tables: drive_wopi_lock |
| drive | `src/files.rs:383` | SQL writing an entity's table: e_drive_file_version |
| drive | `src/leaver.rs:127` | SQL writing an entity's table: e_drive_link |
| drive | `src/leaver.rs:22` | EventSink without agent_classes |
| drive | `src/leaver.rs:39` | SQL writing an entity's table: e_drive_file |
| drive | `src/leaver.rs:44` | SQL writing an entity's table: e_drive_share |
| drive | `src/leaver.rs:53` | SQL writing an entity's table: e_drive_link |
| drive | `src/leaver.rs:65` | SQL writing an entity's table: e_drive_link |
| drive | `src/leaver.rs:76` | SQL writing an entity's table: e_drive_link |
| drive | `src/leaver.rs:88` | SQL writing an entity's table: e_drive_link |
| drive | `src/ops.rs:1142` | SQL writing an entity's table: e_drive_file |
| drive | `src/ops.rs:1147` | SQL writing an entity's table: e_drive_folder |
| drive | `src/ops.rs:1187` | SQL writing an entity's table: e_drive_star |
| drive | `src/ops.rs:1198` | SQL writing an entity's table: e_drive_star |
| drive | `src/ops.rs:1301` | SQL writing an entity's table: e_drive_comment |
| drive | `src/sharing.rs:169` | SQL writing an entity's table: e_drive_link |
| drive | `src/sharing.rs:230` | SQL writing an entity's table: e_drive_link |
| drive | `src/sharing.rs:439` | SQL writing an entity's table: e_drive_link |
| drive | `src/sharing.rs:481` | SQL writing an entity's table: e_drive_link |
| drive | `src/sharing.rs:710` | SQL writing an entity's table: e_drive_link |
| drive | `src/sharing.rs:742` | SQL writing an entity's table: e_drive_link |
| drive | `src/sharing.rs:753` | SQL writing an entity's table: e_drive_link |
| drive | `src/sharing.rs:796` | SQL writing an entity's table: e_drive_link |
| drive | `src/tree.rs:587` | SQL writing an entity's table: e_drive_activity |
| drive | `src/upkeep.rs:85` | SQL writing an entity's table: e_drive_share |
| edge | `gateway/src/adapters/ads.rs:77` | a client of its own |
| edge | `gateway/src/adapters/bacnet.rs:113` | a client of its own |
| edge | `gateway/src/adapters/bacnet.rs:121` | a client of its own |
| edge | `gateway/src/adapters/coap.rs:289` | plain tokio::spawn |
| edge | `gateway/src/adapters/coap.rs:366` | a client of its own |
| edge | `gateway/src/adapters/coap.rs:590` | plain tokio::spawn |
| edge | `gateway/src/adapters/defined.rs:187` | a client of its own |
| edge | `gateway/src/adapters/defined.rs:281` | plain tokio::spawn |
| edge | `gateway/src/adapters/defined.rs:294` | plain tokio::spawn |
| edge | `gateway/src/adapters/defined.rs:328` | plain tokio::spawn |
| edge | `gateway/src/adapters/defined.rs:544` | plain tokio::spawn |
| edge | `gateway/src/adapters/dlms.rs:185` | a client of its own |
| edge | `gateway/src/adapters/dnp3.rs:483` | a client of its own |
| edge | `gateway/src/adapters/dnp3.rs:494` | plain tokio::spawn |
| edge | `gateway/src/adapters/dtls.rs:112` | a client of its own |
| edge | `gateway/src/adapters/dtls.rs:124` | plain tokio::spawn |
| edge | `gateway/src/adapters/dtls.rs:133` | plain tokio::spawn |
| edge | `gateway/src/adapters/enip.rs:141` | a client of its own |
| edge | `gateway/src/adapters/files.rs:116` | a client of its own |
| edge | `gateway/src/adapters/files.rs:142` | a client of its own |
| edge | `gateway/src/adapters/http_server.rs:150` | plain tokio::spawn |
| edge | `gateway/src/adapters/http_server.rs:154` | plain tokio::spawn |
| edge | `gateway/src/adapters/iec104.rs:134` | a client of its own |
| edge | `gateway/src/adapters/knx.rs:151` | a client of its own |
| edge | `gateway/src/adapters/mbus.rs:21` | a client of its own |
| edge | `gateway/src/adapters/mqtt.rs:101` | plain tokio::spawn |
| edge | `gateway/src/adapters/mqtt_server.rs:433` | plain tokio::spawn |
| edge | `gateway/src/adapters/mtconnect.rs:19` | a client of its own |
| edge | `gateway/src/adapters/mtconnect.rs:26` | a client of its own |
| edge | `gateway/src/adapters/nats.rs:37` | a client of its own |
| edge | `gateway/src/adapters/ocpp.rs:209` | plain tokio::spawn |
| edge | `gateway/src/adapters/opcua_server.rs:70` | plain tokio::spawn |
| edge | `gateway/src/adapters/s7.rs:112` | a client of its own |
| edge | `gateway/src/adapters/snmp.rs:178` | a client of its own |
| edge | `gateway/src/adapters/snmp.rs:265` | a client of its own |
| edge | `gateway/src/adapters/snmp3.rs:224` | a client of its own |
| edge | `gateway/src/adapters/sql.rs:27` | plain tokio::spawn |
| edge | `gateway/src/adapters/transport.rs:551` | a client of its own |
| edge | `gateway/src/adapters/transport.rs:577` | plain tokio::spawn |
| edge | `gateway/src/adapters/transport.rs:668` | a client of its own |
| edge | `gateway/src/adapters/transport.rs:763` | a client of its own |
| edge | `gateway/src/adapters/transport.rs:833` | a client of its own |
| edge | `gateway/src/adapters/transport.rs:839` | a client of its own |
| edge | `gateway/src/adapters/vda5050.rs:113` | plain tokio::spawn |
| edge | `gateway/src/export.rs:101` | plain tokio::spawn |
| edge | `gateway/src/export.rs:103` | plain tokio::spawn |
| edge | `gateway/src/export.rs:44` | a client of its own |
| edge | `gateway/src/export.rs:58` | a client of its own |
| edge | `gateway/src/export.rs:76` | plain tokio::spawn |
| edge | `gateway/src/export.rs:78` | plain tokio::spawn |
| edge | `gateway/src/link.rs:26` | a client of its own |
| edge | `gateway/src/link.rs:33` | a client of its own |
| edge | `gateway/src/link.rs:35` | a client of its own |
| edge | `gateway/src/main.rs:111` | plain tokio::spawn |
| edge | `gateway/src/main.rs:122` | plain tokio::spawn |
| edge | `gateway/src/main.rs:86` | plain tokio::spawn |
| edge | `gateway/src/main.rs:99` | plain tokio::spawn |
| edge | `gateway/src/peer.rs:149` | a client of its own |
| edge | `gateway/src/peer.rs:156` | a client of its own |
| edge | `gateway/src/relay.rs:19` | a client of its own |
| edge | `gateway/src/relay.rs:51` | a client of its own |
| edge | `gateway/src/runtime.rs:1415` | plain tokio::spawn |
| edge | `gateway/src/runtime.rs:1444` | plain tokio::spawn |
| edge | `gateway/src/runtime.rs:1460` | plain tokio::spawn |
| edge | `gateway/src/runtime.rs:1468` | plain tokio::spawn |
| edge | `gateway/src/runtime.rs:1479` | plain tokio::spawn |
| edge | `gateway/src/sinks.rs:383` | plain tokio::spawn |
| edge | `gateway/src/sinks.rs:408` | a client of its own |
| edge | `gateway/src/sinks.rs:426` | a client of its own |
| edge | `gateway/src/sinks.rs:48` | a client of its own |
| edge | `gateway/src/sinks.rs:538` | a client of its own |
| edge | `gateway/src/sinks.rs:560` | a client of its own |
| edge | `gateway/src/sinks.rs:586` | a client of its own |
| edge | `gateway/src/sinks.rs:655` | a client of its own |
| edge | `gateway/src/sinks.rs:690` | a client of its own |
| edge | `packages/edge/package.yaml` | a table in neither money_tables nor plain_tables: edge_alarm_note |
| edge | `packages/edge/package.yaml` | a table in neither money_tables nor plain_tables: edge_attribute |
| edge | `packages/edge/package.yaml` | a table in neither money_tables nor plain_tables: edge_charging_reading |
| edge | `packages/edge/package.yaml` | a table in neither money_tables nor plain_tables: edge_charging_session |
| edge | `packages/edge/package.yaml` | a table in neither money_tables nor plain_tables: edge_condition_evidence |
| edge | `packages/edge/package.yaml` | a table in neither money_tables nor plain_tables: edge_event |
| edge | `packages/edge/package.yaml` | a table in neither money_tables nor plain_tables: edge_flow_state |
| edge | `packages/edge/package.yaml` | a table in neither money_tables nor plain_tables: edge_flow_trace |
| edge | `packages/edge/package.yaml` | a table in neither money_tables nor plain_tables: edge_flow_version |
| edge | `packages/edge/package.yaml` | a table in neither money_tables nor plain_tables: edge_gateway |
| edge | `packages/edge/package.yaml` | a table in neither money_tables nor plain_tables: edge_notice |
| edge | `packages/edge/package.yaml` | a table in neither money_tables nor plain_tables: edge_rollout_device |
| edge | `packages/edge/package.yaml` | a table in neither money_tables nor plain_tables: edge_stranger |
| edge | `src/facts.rs:280` | SQL writing an entity's table: e_edge_condition |
| edge | `src/lib.rs:352` | EventSink without agent_classes |
| edge | `src/notices.rs:227` | JobHandler without agent_classes |
| edge | `src/reports.rs:226` | SQL writing an entity's table: e_edge_report_schedule |
| edge | `src/site.rs:391` | SQL writing an entity's table: e_device_definition |
| edge | `src/site.rs:497` | SQL writing an entity's table: e_edge_dashboard |
| erp | `addons/countries/src/myinvois.rs:472` | EventSink without agent_classes |
| erp | `addons/eu-members/src/anaf.rs:233` | EventSink without agent_classes |
| erp | `addons/eu/src/tedb.rs:207` | EventSink without agent_classes |
| erp | `addons/eu/src/vies.rs:55` | EventSink without agent_classes |
| erp | `addons/finance/packages/finance/package.yaml` | a table in neither money_tables nor plain_tables: fin_daily_run |
| erp | `addons/finance/packages/finance/package.yaml` | a table in neither money_tables nor plain_tables: fin_subscription_change |
| erp | `addons/finance/packages/finance/package.yaml` | a table in neither money_tables nor plain_tables: fin_subscription_period |
| erp | `addons/finance/src/bank.rs:75` | SQL writing an entity's table: e_bank_account |
| erp | `addons/finance/src/dunning.rs:92` | SQL writing an entity's table: e_dunning_type |
| erp | `addons/gb/src/mtd.rs:434` | EventSink without agent_classes |
| erp | `addons/india/src/irp.rs:565` | EventSink without agent_classes |
| erp | `addons/mes/packages/mes/package.yaml` | a table in neither money_tables nor plain_tables: mes_event |
| erp | `addons/mes/packages/mes/package.yaml` | a table in neither money_tables nor plain_tables: mes_genealogy |
| erp | `addons/mes/packages/mes/package.yaml` | a table in neither money_tables nor plain_tables: mes_reservation |
| erp | `addons/mes/src/lib.rs:96` | EventSink without agent_classes |
| erp | `addons/mes/src/runs.rs:745` | SQL writing an entity's table: e_production_revision |
| erp | `addons/procurement/src/rfq.rs:380` | EventSink without agent_classes |
| erp | `addons/us/src/avatax.rs:197` | EventSink without agent_classes |
| erp | `addons/wms/packages/wms/package.yaml` | a table in neither money_tables nor plain_tables: wms_move |
| erp | `addons/wms/packages/wms/package.yaml` | a table in neither money_tables nor plain_tables: wms_position |
| erp | `addons/wms/packages/wms/package.yaml` | a table in neither money_tables nor plain_tables: wms_scan |
| erp | `addons/wms/packages/wms/package.yaml` | a table in neither money_tables nor plain_tables: wms_storage_day |
| erp | `addons/wms/packages/wms/package.yaml` | a table in neither money_tables nor plain_tables: wms_supply |
| erp | `addons/wms/src/counts.rs:210` | SQL writing an entity's table: e_storage_bin |
| erp | `addons/wms/src/counts.rs:38` | SQL writing an entity's table: e_storage_bin |
| erp | `addons/wms/src/lib.rs:90` | EventSink without agent_classes |
| erp | `addons/wms/src/posting.rs:211` | SQL writing an entity's table: e_managed_warehouse |
| erp | `addons/wms/src/tasks.rs:518` | SQL writing an entity's table: e_handling_unit |
| erp | `packages/accounting/package.yaml` | a table in neither money_tables nor plain_tables: accounting_period |
| erp | `packages/accounting/package.yaml` | a table in neither money_tables nor plain_tables: allocation |
| erp | `packages/accounting/package.yaml` | a table in neither money_tables nor plain_tables: journal_entry |
| erp | `packages/accounting/package.yaml` | a table in neither money_tables nor plain_tables: journal_line |
| erp | `packages/accounting/package.yaml` | a table in neither money_tables nor plain_tables: journal_line_default |
| erp | `packages/accounting/package.yaml` | a table in neither money_tables nor plain_tables: open_item |
| erp | `packages/accounting/package.yaml` | a table in neither money_tables nor plain_tables: stored_value_attempt |
| erp | `packages/accounting/package.yaml` | a table in neither money_tables nor plain_tables: stored_value_entry |
| erp | `packages/accounting/package.yaml` | a table in neither money_tables nor plain_tables: stored_value_hold |
| erp | `packages/accounting/package.yaml` | a table in neither money_tables nor plain_tables: stored_value_proof |
| erp | `packages/accounting/package.yaml` | a table in neither money_tables nor plain_tables: stored_value_typed |
| erp | `packages/inventory/package.yaml` | a table in neither money_tables nor plain_tables: cost_layer |
| erp | `packages/inventory/package.yaml` | a table in neither money_tables nor plain_tables: serial_no |
| erp | `packages/inventory/package.yaml` | a table in neither money_tables nor plain_tables: stock_balance |
| erp | `packages/inventory/package.yaml` | a table in neither money_tables nor plain_tables: stock_move |
| erp | `src/providers.rs:86` | a client of its own |
| field-service | `src/contract.rs:138` | SQL writing an entity's table: e_service_contract |
| forms | `packages/forms/package.yaml` | a table in neither money_tables nor plain_tables: forms_autoresponse |
| forms | `packages/forms/package.yaml` | a table in neither money_tables nor plain_tables: forms_claim |
| forms | `packages/forms/package.yaml` | a table in neither money_tables nor plain_tables: forms_rate |
| forms | `packages/forms/package.yaml` | a table in neither money_tables nor plain_tables: forms_view |
| forms | `src/form.rs:429` | SQL writing an entity's table: e_form_response |
| forms | `src/response.rs:447` | EventSink without agent_classes |
| helpdesk | `packages/helpdesk/package.yaml` | a table in neither money_tables nor plain_tables: helpdesk_mail_token |
| helpdesk | `src/help.rs:136` | SQL writing an entity's table: e_kb_article |
| helpdesk | `src/survey.rs:131` | SQL writing an entity's table: e_ticket |
| hr | `packages/payroll/package.yaml` | a table in neither money_tables nor plain_tables: pay_salary_payment |
| hr | `src/attendance.rs:582` | SQL writing an entity's table: e_employee_checkin |
| hr | `src/documents.rs:97` | SQL writing an entity's table: e_employee_document |
| hr | `src/leave.rs:604` | SQL writing an entity's table: e_leave_policy |
| hr | `src/talent.rs:68` | SQL writing an entity's table: e_training_record |
| hr | `src/talent.rs:80` | SQL writing an entity's table: e_job_opening |
| live | `packages/live/package.yaml` | a table in neither money_tables nor plain_tables: live_seat |
| live | `src/links.rs:110` | SQL writing an entity's table: e_broadcast_link |
| live | `src/links.rs:127` | SQL writing an entity's table: e_broadcast_link |
| live | `src/links.rs:99` | SQL writing an entity's table: e_broadcast_link |
| live | `src/session.rs:144` | SQL writing an entity's table: e_broadcast |
| live | `src/session.rs:209` | SQL writing an entity's table: e_broadcast |
| live | `src/upkeep.rs:90` | SQL writing an entity's table: e_broadcast_link |
| lms | `packages/lms/package.yaml` | a table in neither money_tables nor plain_tables: lms_grading_note |
| lms | `packages/lms/package.yaml` | a table in neither money_tables nor plain_tables: lms_lti_jti |
| lms | `packages/lms/package.yaml` | a table in neither money_tables nor plain_tables: lms_session_attendance |
| lms | `packages/lms/package.yaml` | a table in neither money_tables nor plain_tables: lms_session_closed |
| lms | `packages/lms/package.yaml` | a table in neither money_tables nor plain_tables: lms_session_reminder |
| lms | `packages/lms/package.yaml` | a table in neither money_tables nor plain_tables: lms_video_key |
| lms | `packages/lms/package.yaml` | a table in neither money_tables nor plain_tables: lms_xapi_state |
| lms | `packages/lms/package.yaml` | a table in neither money_tables nor plain_tables: lms_xapi_statement |
| lms | `src/certificate.rs:170` | SQL writing an entity's table: e_lms_certificate |
| lms | `src/enrollment.rs:692` | SQL writing an entity's table: e_lms_enrollment |
| lms | `src/signup.rs:25` | EventSink without agent_classes |
| metrics | `engine/src/lib.rs:357` | plain tokio::spawn |
| metrics | `engine/src/lib.rs:363` | plain tokio::spawn |
| objectives | `src/okr.rs:413` | SQL writing an entity's table: e_key_result |
| ops | `packages/ops/package.yaml` | a table in neither money_tables nor plain_tables: op_authority |
| ops | `packages/ops/package.yaml` | a table in neither money_tables nor plain_tables: op_command |
| ops | `packages/ops/package.yaml` | a table in neither money_tables nor plain_tables: op_command_event |
| ops | `packages/ops/package.yaml` | a table in neither money_tables nor plain_tables: op_connection |
| ops | `packages/ops/package.yaml` | a table in neither money_tables nor plain_tables: op_device_key |
| ops | `packages/ops/package.yaml` | a table in neither money_tables nor plain_tables: op_enrollment |
| ops | `packages/ops/package.yaml` | a table in neither money_tables nor plain_tables: op_equipment_event |
| ops | `packages/ops/package.yaml` | a table in neither money_tables nor plain_tables: op_fact |
| ops | `packages/ops/package.yaml` | a table in neither money_tables nor plain_tables: op_gateway |
| ops | `packages/ops/package.yaml` | a table in neither money_tables nor plain_tables: op_measurement |
| ops | `packages/ops/package.yaml` | a table in neither money_tables nor plain_tables: op_operator_pin |
| ops | `packages/ops/package.yaml` | a table in neither money_tables nor plain_tables: op_rollup_minute |
| ops | `src/telemetry.rs:46` | Db.pool |
| pos | `packages/pos/package.yaml` | a table in neither money_tables nor plain_tables: pos_snapshot |
| pos | `packages/pos/package.yaml` | a table in neither money_tables nor plain_tables: pos_staff_pin |
| pos | `src/closing.rs:585` | SQL writing an entity's table: e_pos_invoice |
| pos | `src/closing.rs:786` | SQL writing an entity's table: e_pos_invoice |
| pos | `src/limits.rs:292` | SQL writing an entity's table: e_pos_approval |
| pos | `src/loyalty.rs:110` | SQL writing an entity's table: e_loyalty_point_entry |
| pos | `src/loyalty.rs:231` | SQL writing an entity's table: e_loyalty_point_entry |
| pos | `src/loyalty.rs:263` | SQL writing an entity's table: e_loyalty_point_entry |
| projects | `src/billing.rs:387` | SQL writing an entity's table: e_task |
| projects | `src/billing.rs:419` | SQL writing an entity's table: e_task |
| projects | `src/timesheet.rs:566` | SQL writing an entity's table: e_project_person |
| social | `src/inbox.rs:235` | JobHandler without agent_classes |
| social | `src/posts.rs:469` | JobHandler without agent_classes |
