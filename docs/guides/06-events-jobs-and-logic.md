# Events, jobs and logic

What an app does after a change, in the background, over hours, and for the builder, processes, the assistant and
agents. The contract for events is [docs/events.md](../events.md); for capabilities
[docs/logic/capabilities.md](../logic/capabilities.md); for durable processes
[docs/logic/processes.md](../logic/processes.md). This guide is how an app keeps to them.

## The one rule: nothing leaves from inside a transaction

A document hook runs inside the save's transaction, which may still roll back. So a hook reads and writes the
database, emits events and queues mail, and never calls anything outside: no HTTP request, no mail server, no
socket, no other process ([docs/events.md](../events.md), *What may happen where*).

| Where | May | May not |
|---|---|---|
| A document hook, native or plugin | read and write in the document's transaction, emit events, queue mail | call anything outside. Plugins are refused (`http.fetch`, `sockets.*`); native hooks are held to it by review |
| An event handler, a job, upkeep, an endpoint | call out, in short transactions of their own | assume they run once |

Decide in the hook, emit the work as an event or a job in the same transaction, and do it after the commit: the
event or job exists only if the change committed. `plugins/examples/after-commit` is this shape for a plugin.

What else never goes in a request:

- **Work that must survive a restart, or takes longer than a request** (an export, a send to a list, a sync, a large
  recalculation): a job.
- **A transaction held open across a provider's answer or a person's decision.** A long process that crosses systems
  is a chain of events with its own state and a way to compensate (a saga, a process).
- **Waiting by sleeping or polling** in a handler: a job returns `Error::Wait` and comes back later.
- **A task spawned on its own** (`tokio::spawn`) for work that matters: it starts without the request's trace or
  zone, nothing retries it, and a restart loses it. Use a job, or run it under a `Trace` scope when its events matter
  ([docs/events.md](../events.md), first section).
- **A loop over every workspace or every record in one transaction**: upkeep is one workspace's, in transactions
  of its own (GRC's `maintenance_on`); a release's data change is a backfill in batches
  ([04-data-and-records.md](04-data-and-records.md)).

## Events

### What the platform raises

Every record operation writes an event in the outbox, in its own transaction (`crates/kernel/src/outbox.rs`): topic
`{Entity}.{created,updated,submitted,cancelled,deleted}`, `{Entity}.transitioned` for a move within one document
status, `{Entity}.emailed`, `plugin.{plugin}.{topic}` for a plugin's, and `ferrum.*` for the platform's own. An event
names its record (`entity`, `record_id`, `source_version`), who made the change (`actor`), the chain it belongs to
(`correlation_id`, `causation_id`, `traceparent`) and its `priority`. The table of columns is in
[docs/events.md](../events.md), *What an event says*.

Platform topics an app may need to hear:

| Topic | Payload | What an app does |
|---|---|---|
| `ferrum.user.deprovisioned` | `{user, email, reassign_to, reason}` | hands over what its `handover` declaration cannot express (Bookings marks the person's staff record inactive); it may fire again when a successor is named later |
| `ferrum.privacy.erased` | `{account, records: [{entity, id, fields}], reason}` | nothing for declared data; see [12-privacy-and-data-duties.md](12-privacy-and-data-duties.md) |
| `ferrum.companion.signed_out` | `{user, subject, client_id, app, companion, session, reason}` | ends the companion's own session ([10-companions-and-sign-in.md](10-companions-and-sign-in.md)) |

### Publishing an app's own

Declare a business event in `package.yaml` so that processes can start on it and wait for it (`EventDef` in
`crates/meta/src/types.rs`):

```yaml
events:
  - name: visit_done                 # [a-z][a-z0-9_.]*, unique in the package; topic visits.visit_done
    label: Visit done
    entity: SiteVisit                # when it is about a record
    payload: {type: object, required: [visit], properties: {visit: {type: string}}}   # its JSON Schema
```

Write it in the transaction of the change, so it exists only if the change commits:

```rust
// In the hook's or the action's transaction (crates/kernel/src/outbox.rs):
ferrum_kernel::outbox::enqueue(hc.tx, hc.ctx.tenant, "visits.visit_done", Some("SiteVisit"), Some(visit), json!({"visit": visit})).await?;
// Or, saying who made the change and which version it made:
ferrum_kernel::outbox::enqueue_change(tx, tenant, "visits.visit_done", Source { entity: "SiteVisit", record_id: visit, actor: Some(user), legal_entity: None, version: Some(v) }, payload).await?;
```

A payload carries ids and what a consumer needs to decide, never a secret and never more personal data than it needs:
events stay in the table for a while and dead ones are shown to administrators (without payloads).

Bulk work (a send to a whole list, an import) runs under `Trace::at_priority(PRIORITY_BULK)` so it stands behind
what people are waiting for, such as a password reset (`ferrum_kernel::outbox::PRIORITY_BULK`; *Fairness* in
[docs/events.md](../events.md)).

### Hearing events

An app hears events through an event sink it registers (`EventSink` in `crates/kernel/src/hooks.rs`):

```rust
pub fn register(hooks: &mut HookRegistry) {
    hooks.add_event_sink(Arc::new(Departures));
}

#[async_trait]
impl EventSink for Departures {
    async fn on_event(&self, k: &Kernel, ev: &Event) -> Result<()> {
        if ev.topic != DEPROVISIONED_TOPIC || k.registry.schema(ev.tenant_id).await?.entity("BookingStaff").is_none() {
            return Ok(()); // not ours, or the workspace lacks the app's package
        }
        // … a short transaction of its own
    }
}
```

(Bookings' `src/departures.rs`.) A sink is called only for the workspaces that installed one of its app's packages, as
the app's document hooks run (the platform's own sinks, and an app's registered without packages, hear every
workspace), so its own check of the package is no longer needed; it filters by topic first.

**At least once, so the first time is asked.** A worker leases a batch for 30 seconds; if it dies, another replica takes the events
again. There is no exactly-once ([docs/events.md](../events.md), *Delivery*). A handler is either naturally idempotent
(Bookings' `update … set active = false … where … and active`), or asks, in the transaction that does the work,
whether it is the first time:

```rust
// CRM's src/filing.rs: filing a hosted mailbox's message, once per message.
let mut tx = k.db.system_tenant_tx(tenant).await?;
if !ferrum_kernel::outbox::first_time(&mut tx, tenant, "crm.filing.mailbox", ev.id).await? {
    return Ok(());
}
// … the work, in the same transaction …
tx.commit().await?;
```

`first_time(tx, tenant, consumer, event_id)` inserts into `event_receipt`: a repeat, even one arriving at the same
moment, waits for the first to commit and is told no; if the first rolled back, the repeat is told yes. Name the
consumer `<app>.<what>`.

**Order** holds within a workspace and a priority until something fails: a retry goes behind later events, and during
an upgrade an older replica leaves a newer build's event for a newer one. Anything that depends on order compares
`source_version`, never arrival.

**Failing.** An error makes the event retry for this sink alone: 10 s, 20 s, 40 s and so on up to an hour, dead after
15 attempts; the other sinks and automations are not stopped by it, and those that handled the event are not called
again. One event's handlers get 120 seconds. Dead events stay for a person (`GET /api/admin/events/dead`,
Administration's *Needs a person*) and can be replayed; consumers that already handled it are not repeated. A sink is
recorded under `{app}.{what}`, `what` being `EventSink::name` (its type's name unless it says otherwise; two sinks of
one app need two names). Return an error only for
what a retry can fix; an event that can never be handled is logged and returned `Ok`, or it blocks nothing but fills
the dead list.

## Jobs

A job is durable background work: longer than a request, or something that must survive a restart
(`crates/kernel/src/jobs.rs`). Any replica runs it under a lease it renews every 5 seconds (60-second lease); a
replica that dies leaves the lease to run out and another takes over; each claim is an attempt, so a job that takes
its worker down is given up on, not tried for ever.

```rust
pub struct Export;

#[async_trait]
impl JobHandler for Export {
    fn kind(&self) -> &'static str { "visits.export" }
    fn title(&self) -> &'static str { "Visits export" }        // what people are told it is
    async fn run(&self, k: &Kernel, job: &Job) -> Result<Value> {
        let ctx = job.creator(k).await?;                       // as the person who asked, loaded now
        // … the work; job.resumed says how far an earlier attempt got; job.progress(k, json!(…)) reports it;
        // job.cancel_requested(k) says whether to stop …
        Ok(json!({"rows": n}))
    }
    // fn timeout(&self) -> Duration: one attempt's longest (an hour by default)
}

// Registered with the app:
hooks.add_job_handler(Arc::new(Export));
// Queued in the request's transaction, so it exists only if that commits:
let mut job = NewJob::new("visits.export", json!({"filters": filters}));
job.dedupe_key = Some(format!("export:{user}"));          // one already queued or running is returned instead
ferrum_kernel::jobs::enqueue(&mut tx, tenant, Some(user), job).await?;
```

| Behaviour | How |
|---|---|
| Runs as the person who asked, with their rights as they are now | `Job::creator`; `Job::system` for the engine's own |
| Safe to repeat | it runs at least once; `Job::resumed` carries what an earlier attempt recorded |
| Cannot succeed (invalid, forbidden, not found) | return that error: the job ends at once, `failed`, kept for a person |
| Try again later without using an attempt | `Error::Wait(message, seconds)` |
| A service said when (`Retry-After`) | `Error::RetryAfter(message, seconds)`: it costs an attempt |
| Asked to stop | a queued job is dropped; a running one's work is dropped at its next `await`, so its open transaction rolls back; with `undo_on_cancel` it is run to undo instead |
| Fair | each workspace gets its turn; four jobs a replica at once |

`POST /api/jobs/{id}/cancel` and *Needs a person* are what administrators see ([docs/api.md](../api.md),
*Background jobs*). A job tried again runs with the rights its requester has now: someone who has left gets nothing
from it.

## Schedules and upkeep

An app's `maintenance(&Kernel, tenant)` is its upkeep of one workspace ([docs/app-contract.md](../app-contract.md),
*Upkeep*). The platform keeps a row for each workspace and app with one of its packages there (`upkeep`), and each
replica claims the rows due, the longest waiting first, four at a time (`FERRUM_UPKEEP_CONCURRENCY`): a workspace's run
is due again a minute after the last ended. A run that fails or panics is recorded on its row and stops nothing; one
past 270 seconds is stopped, and those that keep hitting that limit wait longer each time.

So upkeep:

- **Does one workspace**, in transactions of its own, and lists no workspaces: the platform calls it only where its
  package is. GRC's `maintenance_on(k, tenant, today)` opens `tenant_tx` for the workspace, and keeps the first error to
  return after the rest ran.
- **Takes the day as a parameter** (`maintenance_on(k, tenant, today)`), so the scenario test can run it at a chosen date.
- **Is cheap when there is nothing to do**, and idempotent: it runs every minute, and twice is the same as once.
- **Calls nothing outside for a long time**: it holds a database connection while it runs. Work that does is a job
  upkeep queues (with a `dedupe_key`).

Other schedules: a package's automation with `event: scheduled` and a `schedule` (a workspace may edit it); a plugin's
`schedules` (at least every 60 seconds, one replica at a time); a process's `delay` step
([docs/plugins.md](../plugins.md), [docs/logic/processes.md](../logic/processes.md)).

## Work that crosses systems

### Sagas

`ferrum_kernel::saga` makes a chain of outside steps a durable job: steps in order, each doing one thing outside and
knowing how to undo it ([docs/events.md](../events.md), *Workflows that cross systems*; `crates/kernel/src/saga.rs`).

```rust
struct Reserve;

#[async_trait]
impl Step for Reserve {
    fn name(&self) -> &'static str { "reserve" }
    async fn run(&self, k: &Kernel, cx: &StepCx<'_>) -> Result<Value> {
        // send cx.key as the provider's Idempotency-Key: it is the same every time this step runs for this workflow
        …
    }
    async fn undo(&self, k: &Kernel, cx: &StepCx<'_>, done: &Value) -> Result<()> { … }
}

hooks.add_job_handler(Arc::new(Saga::new("order", "Order", vec![Arc::new(Reserve), Arc::new(Charge)])));
Saga::start(tx, tenant, Some(user), "order", input, Some(dedupe)).await?;   // in the request's transaction
```

It records what each step gave back, so a retry, a restart or another replica resumes at the step under way; later
steps read earlier ones' answers (`cx.output("reserve")`). A cannot-succeed error turns it around at once; others are
tried again, ten tries forward, then it turns around. Turned around, it undoes what was done, newest first. An undo
that cannot be done stops it, naming what a person must still undo. Cancelling waits for the next step boundary,
undoes, and ends `cancelled`.

### Outcomes that cannot be known

A call whose answer was lost may or may not have happened. The capability contract says what then happens
(`UnknownOutcome` in `crates/logic/src/capability.rs`): `reconcile` (the capability can look the outcome up),
`manual` (a person settles it, with evidence), or `not_applicable`. A process step that can end unknown says where
that goes (`on_unknown`), and no route from an unknown outcome leads to a completed end
([docs/logic/processes.md](../logic/processes.md), *Steps*).

What an app does: send a stable key on every outside call that changes something (`cx.key`, a plugin's
`operation_id`, a capability's effect key), so the provider can recognise a repeat; where the provider has no such key,
ask what it already did before asking again (`attempt` above 1 in a plugin's input says an earlier run may have done
it: [docs/plugins.md](../plugins.md), *At least once*); and give an action that reaches outside a contract saying so
(below). A plugin's `sockets.send` succeeding means queued, not done: anything with a physical effect belongs on the
command ledger ([docs/plan/industrial.md](../plan/industrial.md)).

### Durable processes

Processes run for hours or months: they wait for people, events and deadlines and do their work through capabilities
([docs/logic/processes.md](../logic/processes.md)). They run on Temporal where the server has the `process` feature and
`TEMPORAL_ADDRESS`; without it, they do not run. An app does not write processes; it gives them what they need: actions
with contracts, events declared, and compensating actions.

## Idempotency

| Where | Key | What a repeat gets |
|---|---|---|
| `POST /api/v1/{E}` | `Idempotency-Key` header, 8 to 200 characters | the original record, `200`, `Idempotent-Replayed: true`; with `?submit=true` a replay never submits twice |
| A capability through the gate | an effect key, the same for every attempt at one effect | what was done, `repeated: true`; other input under the same key is refused `input_changed` (409) |
| An event handler | `first_time(tx, tenant, consumer, event_id)` | told no |
| A job | `NewJob::dedupe_key` | the job already queued or running |
| A saga step, a plugin's event | `cx.key`; `operation_id` | the provider's own deduplication |
| An app's own endpoint that creates | read `Idempotency-Key` and keep it with what was made, in the same transaction | reviewed; how is in [21-apis-and-docs.md](21-apis-and-docs.md) |

A result given once (a new card's code) is `contract.answer_once: {fields, then}`: a repeat under the same key gets the
rest of the answer and is told the code was given in the first answer only (`AnswerOnce` in
`crates/meta/src/types.rs`).

## What the logic platform, the builder, the assistant and MCP need from an app

They all work on what the app declares, through the same gate as people, so an app gives them the most by declaring
well ([docs/logic/capabilities.md](../logic/capabilities.md)).

**Capabilities come from what is installed.** Every entity gives `read` and `list`; every entity but a ledger
`create`, `update`, `delete`, and `submit` and `cancel` when submittable; each action its package declares gives
`{action}`; each workflow transition `transition.{action}`. An id is `{package}.{entity}.{operation}`
(`grc.policy.publish`), versioned with its package. An action marked `hidden` is left out unless the app writes it a
contract. The record operations' names (`create`, `read`, `list`, `update`, `delete`, `submit`, `cancel`, `amend`)
cannot be action names.

**An app uses another app's operation** through the same gate, in its own transaction: it declares the capability in
its package's `uses`, and calls it with `Kernel::call_tx` and the vault handle its registration took, under an effect key
of its own ([11-integrations.md](11-integrations.md), *Other apps' records*).

**A contract** says what an action promises (`ActionContract` in `crates/meta/src/types.rs`); everything is derived
when left out, and a contract that contradicts its action is refused when the package loads:

```yaml
actions:
  - name: mark_done
    label: Mark It Done
    permission: write
    contract:
      completion: The visit is recorded as done      # what "done" means
      compensate_with: reopen                        # another action of the entity that undoes it
      returns: {type: object, properties: {status: {type: string}}}
      # effect: pure | query | transactional_action | external_effect | operational_intent | human_task
      # idempotency: pure | read_only | native_receipt | provider_key | reconcile_only
      # unknown_outcome: not_applicable | reconcile | manual
      # retention_days, answer_once, deprecated: "mark_done_v2 replaces it from 1 March 2027"
```

Give an action that reaches outside (sends, pays, calls a provider) `effect: external_effect` and its
`unknown_outcome`; give one that only reads `read_only: true` so it is a query. A link in what an action takes or
returns names its entity (`"x-ferrum-link": "SiteVisit"`), as link fields do.

**Events for processes**: each entity's own and the business events in `events:` are what a process can start on and
wait for.

**Before an app is taken out**, what runs on its capabilities is listed (`GET /api/app/studio/dependents?package=`)
and its steps then wait for it. Deprecate an action (`contract.deprecated`) before removing it.

**The builder** (Studio) configures on the same metadata: a workspace's own fields, rules, actions with effects,
workflows, approvals, automations and published lists ([docs/builder/README.md](../builder/README.md),
[04-data-and-records.md](04-data-and-records.md)). An app keeps its rules in metadata where it can (a rule, a
`condition`, an approval policy) rather than in a hook, so a workspace can see and change them.

**The assistant and MCP** use the same tools, as the person, within their permissions; every change is shown to the
person before it runs ([docs/operations.md](../operations.md), *The assistant*; [docs/api.md](../api.md), *AI agents
(MCP)*). An app helps them by:

- describing each entity (`description`) and module, which the help center and the assistant read;
- `shell.assistant` in the manifest: the app's own words about its records (states, what counts, where figures come
  from) and up to six questions to suggest, never a person's data ([03-the-manifest.md](03-the-manifest.md); GRC's
  `app.yaml` is an example);
- marking pay, health and personnel entities `internal`, and sensitive fields in field groups, so they do not leave
  for a model unless the workspace says so (`Egress` in `crates/kernel/src/ctx.rs`);
- giving actions labels, parameters with descriptions, and contracts.

## One path for people and agents

Every change an app makes to data on a person's request goes through a declared operation: a record operation or an
action with a contract, run through the kernel's record pipeline or the gate. A route of the app's `Site` that writes
either calls the gate (`Kernel::invoke`, `invoke_tx`, `call_tx`) and nothing else that writes, or is listed with its
kind in [docs/registry/agent-parity.md](../registry/agent-parity.md). An action a person can press (not `hidden`) has a
contract with at least `effect`, `returns` and `completion`. Hooks, event sinks, upkeep and jobs are reactions, not
requests: an agent triggers them by the same operation a person does.

`python3 <platform>/scripts/agent_parity.py --app .` lists the app's write routes and its visible actions without a
contract, and fails on one the registry lacks. A route that runs an operation and then writes something of its own is
listed too: it does what an agent calling the operation would not.

**Adding contracts to an app's actions**, for each of its rows in *Actions without a contract*:

1. Find the handler: the app's `DocHook::action` match arm with the action's name, or the action's `effects` in YAML.
2. `effect`:
   - writes nothing: `query`, and `read_only: true` on the action too;
   - sends anything outside the workspace (a `type: message` effect, `queue_mail`, a connection call, a job that
     calls out): `external_effect`, with `unknown_outcome: manual` for mail and messages, `reconcile` when the
     provider can be asked;
   - otherwise `transactional_action`.
3. `returns`: the JSON Schema of the handler's `Ok(Some(...))`. A record it made is
   `{entity: {type: string}, id: {type: string, format: uuid, x-ferrum-link: <Entity>}, number: {type: [string, "null"]}}`;
   a decimal is `{type: string}`; a field that can be empty is `{type: [<type>, "null"]}`; no
   `additionalProperties: false` (outputs may grow).
4. `completion`: one sentence of what is true when it reports done, and what happens only after the commit.
5. `compensate_with`: the entity's action that undoes it, when there is one.
6. Leave `idempotency` and `retention_days` derived, unless the outside provider deduplicates on the key
   (`idempotency: provider_key`).
7. Run `agent_parity.py --app .` (the action is gone from its findings) and the app's suite. The platform's next pin
   runs `--write`, which lowers the allowed number.

CRM's `Lead.convert_to_customer` (`packages/crm/entities/pipeline.yaml`; its handler in `src/lead.rs` returns the
customer it made, with the contact and address):

```yaml
    - name: convert_to_customer
      label: Convert to Customer
      permission: write
      # (condition, confirm, params unchanged)
      contract:
        effect: transactional_action
        returns:
          type: object
          properties:
            entity: {type: string, const: Customer}
            id: {type: string, format: uuid, x-ferrum-link: Customer}
            number: {type: [string, "null"]}
            contact: {type: [string, "null"], format: uuid, x-ferrum-link: Contact}
            address: {type: [string, "null"], format: uuid, x-ferrum-link: Address}
        completion: "The lead is Converted and names the customer; the customer, contact and address it made or chose are committed with this receipt"
        compensate_with: undo_conversion
```

`Quotation.send_quotation` (a link and a `crm.quotation_sent` message) is `external_effect` with
`unknown_outcome: manual`.

**A route in debt** is fixed by moving its writes into an action with a contract (or a record operation) and making the
route call `k.invoke(ctx, Invocation::new("<pkg>.<entity>.<action>", input).key(key))`, with the key from the
request's `Idempotency-Key` header or one the screen makes; or the screen calls the record route
`POST /api/v1/{entity}/{id}/actions/{action}` itself and the route is deleted.

## What an app declares for agents

An agent (an AI assistant a member connected, working over MCP with its own key) calls the same operations a person
does, through the gate, as its owner narrowed by its grants. What a call of each operation **is** decides what the gate
does with it: the workspace sets, per class, allowed, needs a person, or forbidden. The classes: `transactional`
(records change, nothing leaves), `external` (something leaves: mail, a call, a record sent later), `money`,
`destructive` (delete, cancel, or declared), `decides` (a decision only a person makes), `unclassified`. By default only
`transactional` runs without a person; `decides` and `unclassified` never run without one. The source of truth is
`crates/meta/src/agents.rs` (the package load checks); the design is `A2-A3-agents.md` 2.2 to 2.4 of the gap-closing
program.

**Which operations need a declaration.** Every entity with record operations (any `kind` but `child` and `ledger`);
every action a person or the catalog can reach (each action of the app's entities and each `add_action` of its
overlays), except an action with `effects:` (classed by its effects), a `read_only: true` action, and a `hidden: true`
action without a `contract`; every SQL table the package's `sql/*.sql` creates. Without a complete declaration an
agent's call is `unclassified`: it always waits for a person.

**The entity block**, beside `fields:`; all three of `money`, `decides`, `sends` are required:

```yaml
agent:
  money: false            # or {amount: <field>, currency: <field>, on: [submit, cancel, transition.<Action>]}
  decides: false          # or true (every change is a person's decision) or [field, field]
  sends: false            # or {field: <f>, waiting: [..], sending: [..], done: [..], ended: [..]}
  external: [submit]      # optional: record operations because of which something leaves the installation
```

- `money`: `true` is refused on an entity. `amount` is a field of type `int`, `decimal` or `currency` (never
  `result.*` or `params.*`); `currency` is needed unless the amount is a `currency` field with its own `currency:`.
  `on` defaults to `[submit, cancel]` on a submittable entity; otherwise name `transition.<action>`.
- `decides`: listed fields must exist; a change that sets one of them is a person's decision.
- `sends`: records that wait in a state for the app's code to send them (mail, posts, campaigns). `field` is a
  `select` or `data` field or `workflow_state`; `waiting`, `done` and `ended` are non-empty; `sending` may be `[]` (a
  sender that claims and finishes in one step: a stamped waiting record then moves only into a `done` value, or
  `ended`, inside the stamp's run); no value is in two lists; the first `ended` value is what the kernel writes when it
  ends a record. An entity with `sends` lists at least one operation in `external`.
- `external`: only `create`, `update`, `delete`, `submit`, `cancel` (the last two for submittable entities) and
  `transition.<action>`.
- The field name `agent_stamp` is the platform's.

**The action block**, inside the action's `contract:`; all three required, not on a `read_only` action:
`agent: {money: false, destructive: false, decides: false}`. `money` is `false`, or `{amount: params.<p> | doc.<f>,
currency: params.<p> | doc.<f>}` (an action moves its money when it runs), or `true` (it moves money through an
operation it calls, its amount unknown: an agent always needs a person, and the inner operation counts it). An
optional `external: true` says something leaves the installation later because of it.

**Transitions and tables.** A workflow transition that names `roles`, `not_creator` or `not_creator_of` is a person's
decision; when taking it is not one, say `decides: false` on the transition (a package only; an overlay cannot). In
`package.yaml`: `money_tables: [{table: my_ledger, amount: debit, currency: currency}]` (`currency` a text column, or
`{link: account_id, entity: Account}`), and `plain_tables: [my_batch, my_log]`. A row of a money table written during
an agent's work outside an operation that says it moves money is refused (`agent_money`); what it moved is counted
against the agent's ceilings, the larger of what the operation declared and what its tables recorded.

**Reactions.** An `EventSink` answers `agent_classes(kernel, tenant, topic)`: `Some(SinkUse::Nothing)`, or
`Some(SinkUse::Classes(..))` for what it does with that topic. Undeclared, a sink may do anything with its own app's
records (counted `external` and `unclassified`) and nothing with another app's. A `JobHandler` answers
`agent_classes()` (undeclared: `external` and `unclassified`). The gate reads these before the agent's call runs and
asks a person when a reaction needs one; the event loop asks again when it delivers the event as the agent.

**Records an agent leaves waiting.** Every path of the app that moves a record with `sends` out of its waiting state
goes through `Kernel::restore_record(tenant, entity, id, work)`, which holds it while its agent is paused or agents are
off, ends it when its agent is revoked, or runs `work` as the agent's queued work; every selection of waiting records
asks `ferrum_agent_free(agent_stamp)` so a held record is skipped.

**Testing an agent's call.** `ferrum_testkit::agent_call(k, &agent_ctx, capability, input, key)` makes the call as the
gate makes an agent's request (`k.agent_ctx(&owner, agent)` gives the context; `k.create_agent` at the owner's
`at_screen` context makes the agent); `agent_key` makes an agent and its key for MCP and HTTP tests; a pending
request is decided with `k.decide_agent_request(&at_screen(k, &owner).await, id, true, &digest, None)`, the digest
read from `k.agent_request`. `Kit::workspace` turns agents on unless the suite's settings name `agents`. Test, for each
operation, what an agent's call does by default: runs at once, waits for a person (its receipt's `request.status` is
`pending`), or is refused with which code.

**Readiness.** `GET /api/agents/readiness` (administrators) lists, per installed package, what it has not declared
for agents and what follows; `scripts/agent_parity.py --app .` fails on a new operation without its block, naming
what to add.

## Checked by

- `crates/kernel/src/outbox.rs`, `crates/kernel/src/jobs.rs`, `crates/kernel/src/saga.rs` and their tests: delivery,
  leases, retries, `first_time`, saga resumption and undo.
- `crates/meta` (package load): event declarations, action contracts that contradict their action, reserved action
  names.
- `crates/studio/tests/catalog_it.rs`: the builder, the API and MCP describe a capability the same way.
- `scripts/mutants.py`: mutants on the outbox, jobs and the gate, run with the platform's tests.
- `scripts/agent_parity.py` (on the platform, and `--app` in `scripts/app_ci.sh`): write routes outside the gate and
  visible actions without a contract, against `docs/registry/agent-parity.md`.
- The app's scenario test: upkeep at a chosen day, a handler run twice doing the work once.
- Reviewed, not checked: no outside call in a native hook; no spawned tasks for work that matters; upkeep per
  workspace; keys sent on outside calls.

## See also

- [04-data-and-records.md](04-data-and-records.md): hooks, actions, backfills.
- [05-permissions-and-people.md](05-permissions-and-people.md): who a job and a process act as.
- [07-stateless-apps.md](07-stateless-apps.md): several replicas at once, locks and leases.
- [11-integrations.md](11-integrations.md): calling other systems and receiving webhooks.
- [docs/events.md](../events.md), [docs/logic/capabilities.md](../logic/capabilities.md),
  [docs/logic/processes.md](../logic/processes.md), [docs/plugins.md](../plugins.md).
