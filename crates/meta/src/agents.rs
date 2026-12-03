//! What agents may do without a person (gapclose/design/A2-A3-agents.md 2.2, 2.3): each operation is of some classes,
//! and the workspace and each agent decide, per class, whether an agent's call of that class runs, waits for a person, or
//! is refused. A decision only a person makes (`decides`) and whatever an app has not classified never run without one.

use crate::effective::{EffEntity, Schema};
use crate::types::{ActionDef, EntityDef, FieldType, PackageManifest, WorkflowDef};
use ferrum_logic::capability::{Capability, Effect, Operation};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// What an operation does, as far as an agent is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Class {
    Transactional,
    External,
    Money,
    Destructive,
    Decides,
    Unclassified,
}

impl Class {
    pub const ALL: [Class; 6] = [Class::Transactional, Class::External, Class::Money, Class::Destructive, Class::Decides, Class::Unclassified];

    pub fn as_str(self) -> &'static str {
        match self {
            Class::Transactional => "transactional",
            Class::External => "external",
            Class::Money => "money",
            Class::Destructive => "destructive",
            Class::Decides => "decides",
            Class::Unclassified => "unclassified",
        }
    }

    /// The class `as_str` names.
    pub fn parse(s: &str) -> Option<Class> {
        Class::ALL.into_iter().find(|c| c.as_str() == s)
    }

    /// The least a decision of this class may be: a decision only a person makes, and what has not been classified,
    /// always wait for a person (or are refused).
    pub fn floor(self) -> Decision {
        match self {
            Class::Decides | Class::Unclassified => Decision::NeedsPerson,
            _ => Decision::Allowed,
        }
    }
}

/// What happens to an agent's call of a class: the stricter the greater.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Allowed,
    NeedsPerson,
    Forbidden,
}

/// A table of decisions by class.
pub type Table = BTreeMap<Class, Decision>;

/// The workspace's table when its settings say nothing: plain changes run, everything else waits for a person.
pub fn default_table() -> Table {
    Class::ALL.into_iter().map(|c| (c, if c == Class::Transactional { Decision::Allowed } else { Decision::NeedsPerson })).collect()
}

/// What an agent's call of `classes` needs under `table` (§2.3): the strictest of its classes' decisions, none below its
/// floor (a class the table leaves out waits for a person); a call of no class, a read, runs.
pub fn decide(table: &Table, classes: &BTreeSet<Class>) -> Decision {
    classes.iter().map(|c| table.get(c).copied().unwrap_or(Decision::NeedsPerson).max(c.floor())).max().unwrap_or(Decision::Allowed)
}

// ── What packages declare (§2.2) ──

/// An operation's money: `false`, or what it moves.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MoneyDecl {
    /// `false` (`true` says nothing of what moves, and is refused when the package loads).
    Flag(bool),
    Moves(MoneyMark),
}

impl MoneyDecl {
    pub fn mark(&self) -> Option<&MoneyMark> {
        match self {
            MoneyDecl::Moves(m) => Some(m),
            MoneyDecl::Flag(_) => None,
        }
    }
}

/// What an operation moves: an amount read before the call runs (§2.7.3), and its currency.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MoneyMark {
    /// `doc.<field>` (an entity's block may name the field alone) or, on an action, `params.<param>`.
    pub amount: String,
    /// Where its currency is, in the same forms, when the amount's field names none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// On an entity's block: the operations that move it (`submit`, `cancel`, `transition.<action>`); `[submit, cancel]`
    /// when absent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub on: Vec<String>,
}

impl MoneyMark {
    /// Whether it moves when `op` (`submit`, `cancel`, `transition.<action>`) runs.
    pub fn moves_on(&self, op: &str) -> bool {
        match self.on.is_empty() {
            true => matches!(op, "submit" | "cancel"),
            false => self.on.iter().any(|o| o == op),
        }
    }
}

/// Which changes of an entity are decisions only a person makes: none (`false`), all (`true`), or those setting a field.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Decides {
    All(bool),
    Fields(Vec<String>),
}

/// Whether an entity's records wait in its states for the app to send them (§2.3, "What `external` means").
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SendsDecl {
    /// `false` (`true` names no states, and is refused when the package loads).
    Flag(bool),
    States(Sends),
}

/// The values of `field` (a select or data field, or `workflow_state`) a record waits in to be sent (`waiting`), is
/// claimed into before sending (`sending`), ends in once sent (`done`), and ends in unsent (`ended`; the kernel writes the
/// first when it ends one).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sends {
    pub field: String,
    pub waiting: Vec<String>,
    pub sending: Vec<String>,
    pub done: Vec<String>,
    pub ended: Vec<String>,
}

/// An entity's `agent` block: complete only with `money`, `decides` and `sends`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EntityAgent {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub money: Option<MoneyDecl>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decides: Option<Decides>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sends: Option<SendsDecl>,
    /// The record operations because of which something leaves the installation, now or later: `create`, `update`,
    /// `delete`, `submit`, `cancel`, `transition.<action>`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub external: Vec<String>,
}

/// An action's `agent`, in its contract: complete only with all three.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionAgent {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub money: Option<MoneyDecl>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destructive: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decides: Option<bool>,
    /// Something leaves the installation later because of it (N12): classed `external`, so a person is asked first.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub external: bool,
}

/// One of a package's own tables that records money (`money_tables`): its amount column and where its currency is.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MoneyTable {
    pub table: String,
    pub amount: String,
    pub currency: TableCurrency,
}

/// A money table's currency: a column holding the code, or a link column to a record of `entity` that holds it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum TableCurrency {
    Column(String),
    Link { link: String, entity: String },
}

/// An entity's block when it is complete: the money mark (none: `false`), what decides, the states it sends from.
struct Block<'a> {
    money: Option<&'a MoneyMark>,
    decides: &'a Decides,
    sends: Option<&'a Sends>,
    external: &'a [String],
}

/// The states `e`'s records wait in to be sent, as its block gives them (§2.2 `sends`): what the stamp and the claim read.
pub fn sends_of(e: &EntityDef) -> Option<&Sends> {
    match e.agent.as_ref()?.sends.as_ref()? {
        SendsDecl::States(s) => Some(s),
        SendsDecl::Flag(_) => None,
    }
}

/// Whether `e`'s money moves on operation `op` (`submit`, `cancel`, `transition.<a>`): its block's mark (§2.7.4 frames).
pub fn money_on(e: &EntityDef, op: &str) -> bool {
    block(e).and_then(|b| b.money).is_some_and(|m| m.moves_on(op))
}

/// The classes of action `a` of `e`, however it is reached (§2.4 row 5, the action's frame): its effects' when it has
/// them, else its contract's (unclassified without a complete `agent`), and whether it moves money of its own.
pub fn named_action_classes(schema: &Schema, e: &EffEntity, a: &ActionDef, consumers: &dyn Consumers) -> (BTreeSet<Class>, bool) {
    if a.read_only {
        return (BTreeSet::new(), false);
    }
    let mut out = BTreeSet::from([match a.contract.as_ref().and_then(|c| c.effect) {
        Some(e) if e.changes() && e != Effect::TransactionalAction => Class::External,
        _ => Class::Transactional,
    }]);
    let money = a.contract.as_ref().and_then(|c| c.agent.as_ref()).and_then(|g| g.money.as_ref()).is_some_and(|m| m.mark().is_some());
    match a.effects.is_empty() {
        false => out.extend(effects_classes(schema, e, &a.effects, consumers, 1)),
        true => out.extend(action_classes(a)),
    }
    (out, money)
}

fn block(e: &EntityDef) -> Option<Block<'_>> {
    let a = e.agent.as_ref()?;
    let sends = match a.sends.as_ref()? {
        SendsDecl::States(s) => Some(s),
        SendsDecl::Flag(_) => None,
    };
    Some(Block { money: a.money.as_ref()?.mark(), decides: a.decides.as_ref()?, sends, external: &a.external })
}

// ── Checked when a package loads (§2.2) ──

/// What an amount's or a currency's path names.
#[derive(Clone, Copy)]
enum Named<'a> {
    Field(&'a crate::types::FieldDef),
    Param(&'a crate::types::ActionParam),
}

/// `path` on entity `e`, an action's `params` given (none: a record operation, where a bare field name is allowed).
fn named<'a>(e: &'a EntityDef, params: Option<&'a [crate::types::ActionParam]>, path: &str) -> Result<Named<'a>, String> {
    if path.starts_with("result.") {
        return Err(format!("{path}: an amount is known before the call runs, never from its result"));
    }
    if let Some(p) = path.strip_prefix("params.") {
        let Some(params) = params else { return Err(format!("{path}: a record operation has no parameters")) };
        return params.iter().find(|x| x.name == p).map(Named::Param).ok_or_else(|| format!("{path}: {p} is not a declared parameter"));
    }
    let f = match (path.strip_prefix("doc."), params) {
        (Some(f), _) => f,
        (None, None) => path,
        (None, Some(_)) => return Err(format!("{path}: write doc.<field> or params.<param>")),
    };
    e.fields.iter().find(|x| x.name == f).map(Named::Field).ok_or_else(|| format!("{path}: {f} is not a field of {}", e.name))
}

/// What is wrong with money mark `m` on `e` (an action's `params` given): its amount a number read before the call, its
/// currency said by the amount's field or by `currency`.
fn money_problem(m: &MoneyMark, e: &EntityDef, params: Option<&[crate::types::ActionParam]>) -> Option<String> {
    let amount = match named(e, params, &m.amount) {
        Ok(n) => n,
        Err(p) => return Some(p),
    };
    let numeric = match amount {
        Named::Field(f) => matches!(f.ftype, FieldType::Int | FieldType::Decimal | FieldType::Currency),
        Named::Param(p) => matches!(p.ptype.as_str(), "int" | "decimal" | "currency"),
    };
    if !numeric {
        return Some(format!("{}: an amount is an int, decimal or currency", m.amount));
    }
    match (&m.currency, amount) {
        (Some(c), _) => named(e, params, c).err(),
        (None, Named::Field(f)) if f.currency.is_some() => None,
        (None, _) => Some(format!("{}: say where its currency is (currency: doc.<field> or params.<param>)", m.amount)),
    }
}

/// What is wrong with entity `e`'s `agent` block (§2.2's rules), its workflow being `wf` where it is known: the
/// transitions and states named are asked only then.
pub fn entity_problem(e: &EntityDef, wf: Option<&WorkflowDef>) -> Option<String> {
    let a = e.agent.as_ref()?;
    let (Some(money), Some(decides), Some(sends)) = (&a.money, &a.decides, &a.sends) else {
        return Some("agent: give money, decides and sends".into());
    };
    let transition = |op: &str| op.strip_prefix("transition.").is_some_and(|t| wf.is_none_or(|w| w.transitions.iter().any(|x| x.action == t)));
    let field = |name: &str| e.fields.iter().find(|f| f.name == name);
    match money {
        MoneyDecl::Flag(true) => return Some("agent: money is false or {amount: ...}".into()),
        MoneyDecl::Flag(false) => {}
        MoneyDecl::Moves(m) => {
            if let Some(p) = money_problem(m, e, None) {
                return Some(format!("agent: money: {p}"));
            }
            if let Some(op) = m.on.iter().find(|op| !((matches!(op.as_str(), "submit" | "cancel") && e.submittable) || transition(op))) {
                return Some(format!("agent: money moves on submit or cancel (of a submittable entity) or transition.<action> of its workflow, not {op}"));
            }
        }
    }
    if let Decides::Fields(fields) = decides
        && let Some(f) = fields.iter().find(|f| field(f).is_none())
    {
        return Some(format!("agent: decides names {f}, which is not a field of {}", e.name));
    }
    let operation =
        |op: &String| matches!(op.as_str(), "create" | "update" | "delete") || (matches!(op.as_str(), "submit" | "cancel") && e.submittable) || transition(op);
    if let Some(op) = a.external.iter().find(|op| !operation(op)) {
        return Some(format!("agent: external holds create, update, delete, submit, cancel or transition.<action>, not {op}"));
    }
    let s = match sends {
        SendsDecl::Flag(true) => return Some("agent: sends is false or {field, waiting, sending, done, ended}".into()),
        SendsDecl::Flag(false) => return None,
        SendsDecl::States(s) => s,
    };
    // The values it may take: a select's options, the workflow's states; any for a data field (or a workflow not known).
    let values: Option<Vec<&str>> = match (s.field.as_str(), field(&s.field)) {
        ("workflow_state", _) => wf.map(|w| w.states.iter().map(|x| x.name.as_str()).collect()),
        (_, Some(f)) if f.ftype == FieldType::Select => Some(f.options.iter().map(String::as_str).collect()),
        (_, Some(f)) if f.ftype == FieldType::Data => None,
        _ => return Some(format!("agent: sends names {}, which is not a select or data field of {} nor workflow_state", s.field, e.name)),
    };
    let mut seen = BTreeSet::new();
    for (name, list) in [("waiting", &s.waiting), ("sending", &s.sending), ("done", &s.done), ("ended", &s.ended)] {
        // A sender that claims and finishes in one step has no sending state (N12).
        if list.is_empty() && name != "sending" {
            return Some(format!("agent: sends.{name} names at least one value"));
        }
        for v in list {
            if values.as_ref().is_some_and(|vs| !vs.contains(&v.as_str())) {
                return Some(format!("agent: sends.{name}: {v} is not a value of {}", s.field));
            }
            if !seen.insert(v.as_str()) {
                return Some(format!("agent: sends: {v} is in two of its lists"));
            }
        }
    }
    if a.external.is_empty() {
        return Some("agent: an entity that sends lists in external the operations that leave a record waiting".into());
    }
    None
}

/// What is wrong with action `a`'s `contract.agent` on `e` (§2.2's rules).
pub fn contract_problem(e: &EntityDef, a: &ActionDef, agent: &ActionAgent) -> Option<String> {
    if a.read_only {
        return Some("agent: a read-only action changes nothing; leave agent out".into());
    }
    let (Some(money), Some(_), Some(_)) = (&agent.money, agent.destructive, agent.decides) else {
        return Some("agent: give money, destructive and decides".into());
    };
    match money {
        // It moves money through an operation it calls (N12): the amount is counted there; here it is unknown.
        MoneyDecl::Flag(_) => None,
        MoneyDecl::Moves(m) if !m.on.is_empty() => Some("agent: an action's money moves when it runs: no on".into()),
        MoneyDecl::Moves(m) => money_problem(m, e, Some(a.params.as_slice())).map(|p| format!("agent: money: {p}")),
    }
}

/// The tables `sql` makes (`create table`, and columns `alter table … add column` adds), each with its columns' types in
/// lower case: what `money_tables` and `plain_tables` are checked against, and what the parity script lists.
pub fn sql_tables(sql: &[(String, String)]) -> BTreeMap<String, BTreeMap<String, String>> {
    static ADD: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"alter\s+table\s+(?:if\s+exists\s+)?(?:only\s+)?(?:\w+\.)?(\w+)\s+add\s+column\s+(?:if\s+not\s+exists\s+)?(\w+)\s+(\w+)").unwrap()
    });
    static MAKE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"create\s+(?:unlogged\s+)?table\s+(?:if\s+not\s+exists\s+)?(?:\w+\.)?(\w+)\s*\(").unwrap());
    let text: String = sql.iter().flat_map(|(_, s)| s.lines().map(|l| l.split("--").next().unwrap_or_default().to_lowercase())).collect::<Vec<_>>().join("\n");
    let mut out: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for m in MAKE.captures_iter(&text) {
        let (name, open) = (m[1].to_string(), m.get(0).map_or(0, |g| g.end()));
        // The body up to its closing parenthesis, split at commas outside parentheses.
        let (mut depth, mut parts, mut part) = (1usize, vec![], String::new());
        for c in text[open..].chars() {
            match c {
                '(' => depth += 1,
                ')' if depth == 1 => break,
                ')' => depth -= 1,
                ',' if depth == 1 => {
                    parts.push(std::mem::take(&mut part));
                    continue;
                }
                _ => {}
            }
            part.push(c);
        }
        parts.push(part);
        let columns = out.entry(name).or_default();
        for p in parts {
            let mut words = p.split_whitespace();
            let (Some(col), Some(ty)) = (words.next(), words.next()) else { continue };
            if !["constraint", "primary", "foreign", "unique", "check", "exclude", "like"].contains(&col) {
                columns.insert(col.trim_matches('"').to_string(), ty.split('(').next().unwrap_or(ty).to_string());
            }
        }
    }
    for m in ADD.captures_iter(&text) {
        out.entry(m[1].to_string()).or_default().insert(m[2].to_string(), m[3].to_string());
    }
    out
}

/// What is wrong with a package's `money_tables` and `plain_tables`, its SQL being `sql` and `entity` saying whether an
/// entity is known: each names a table its SQL makes, once; a money table's amount column is numeric, its currency a
/// text column or a uuid link column to a known entity.
pub fn tables_problem(m: &PackageManifest, sql: &[(String, String)], entity: impl Fn(&str) -> bool) -> Option<String> {
    if m.money_tables.is_empty() && m.plain_tables.is_empty() {
        return None;
    }
    let made = sql_tables(sql);
    let mut named = BTreeSet::new();
    let numeric = |t: &str| ["numeric", "decimal", "int", "integer", "bigint", "smallint", "int4", "int8"].contains(&t);
    let text = |t: &str| ["text", "varchar", "char", "character"].contains(&t);
    for t in &m.money_tables {
        let Some(cols) = made.get(&t.table) else { return Some(format!("money_tables: {} is not a table its SQL makes", t.table)) };
        if !named.insert(t.table.as_str()) {
            return Some(format!("money_tables: {} is named twice", t.table));
        }
        if !cols.get(&t.amount).is_some_and(|ty| numeric(ty)) {
            return Some(format!("money_tables: {}.{} is not a numeric column", t.table, t.amount));
        }
        let currency = match &t.currency {
            TableCurrency::Column(c) => cols.get(c).is_some_and(|ty| text(ty)),
            TableCurrency::Link { link, entity: e } => cols.get(link).is_some_and(|ty| ty == "uuid") && entity(e),
        };
        if !currency {
            return Some(format!("money_tables: {}'s currency is a text column or a uuid link column to a known entity", t.table));
        }
    }
    for t in &m.plain_tables {
        if !made.contains_key(t) {
            return Some(format!("plain_tables: {t} is not a table its SQL makes"));
        }
        if !named.insert(t.as_str()) {
            return Some(format!("plain_tables: {t} is named twice, or also as a money table"));
        }
    }
    None
}

// ── Which operations are what (§2.3, §2.7.2) ──

/// What the kernel knows of a workspace that a call's classes depend on (§2.3, §2.7.5).
pub trait Consumers {
    /// The classes of what consumes `{entity}.{event}` here, at `depth`: the workspace's automations on it (their actions
    /// as effects, [`effects_classes`]), each sink's answer, Processes' answer, `external` when a webhook is subscribed.
    fn of(&self, schema: &Schema, entity: &str, event: &str, depth: u8) -> BTreeSet<Class>;
    /// The capability an `invoke` effect names, where the workspace has it.
    fn capability(&self, id: &str) -> Option<Capability>;
}

/// No consumer and no capability: what a call does by itself.
pub struct Alone;

impl Consumers for Alone {
    fn of(&self, _: &Schema, _: &str, _: &str, _: u8) -> BTreeSet<Class> {
        BTreeSet::new()
    }
    fn capability(&self, _: &str) -> Option<Capability> {
        None
    }
}

/// How deep classes are followed through effects, invocations and consumers before what is left is unclassified.
pub const MAX_DEPTH: u8 = 8;

/// The platform's capabilities that change who reaches a record or who reports to whom (S9 §2.8): `decides`.
pub const PERSON_DECIDES: &[&str] = &["ferrum.share", "ferrum.unshare", "ferrum.manager.set", "ferrum.manager.apply", "ferrum.manager.refuse"];

/// The classes of a call of `cap` with `input` (§2.3, §2.7.2): its effect's, its entity's block for a record operation
/// (unclassified without a complete one), its contract's for an app action (unclassified without `agent`), its
/// effects', and its events' consumers'.
pub fn classes(schema: &Schema, cap: &Capability, input: &Value, consumers: &dyn Consumers) -> BTreeSet<Class> {
    classes_at(schema, cap, input, consumers, 0)
}

fn classes_at(schema: &Schema, cap: &Capability, input: &Value, consumers: &dyn Consumers, depth: u8) -> BTreeSet<Class> {
    if depth > MAX_DEPTH {
        return BTreeSet::from([Class::Unclassified]);
    }
    if !cap.effect.changes() {
        return BTreeSet::new();
    }
    let mut out = BTreeSet::from([if cap.effect == Effect::TransactionalAction { Class::Transactional } else { Class::External }]);
    // Who reaches a record and who reports to whom are a person's decisions (S9 §2.8): never an agent's alone.
    if PERSON_DECIDES.contains(&cap.id.as_str()) {
        out.insert(Class::Decides);
    }
    let Some(e) = cap.entity.as_deref().and_then(|n| schema.entity(n)) else { return out };
    match &cap.operation {
        Operation::Action(name) => match e.def.actions.iter().find(|a| &a.name == name) {
            Some(a) if !a.effects.is_empty() => out.extend(effects_classes(schema, e, &a.effects, consumers, depth + 1)),
            Some(a) => out.extend(action_classes(a)),
            None => {
                out.insert(Class::Unclassified);
            }
        },
        op => out.extend(record_classes(schema, e, op, input, consumers, depth)),
    }
    out
}

/// An app action's classes from its contract: unclassified without a complete `agent`.
fn action_classes(a: &ActionDef) -> BTreeSet<Class> {
    let declared = a.contract.as_ref().and_then(|c| c.agent.as_ref()).and_then(|g| Some((g.money.as_ref()?, g.destructive?, g.decides?)));
    match declared {
        None => BTreeSet::from([Class::Unclassified]),
        // `money: true` (N12): money moved through a call, the amount unknown here; `external`: something leaves later.
        Some((money, destructive, decides)) => [
            (money.mark().is_some() || matches!(money, MoneyDecl::Flag(true)), Class::Money),
            (destructive, Class::Destructive),
            (decides, Class::Decides),
            (a.contract.as_ref().and_then(|c| c.agent.as_ref()).is_some_and(|g| g.external), Class::External),
        ]
        .into_iter()
        .filter_map(|(on, c)| on.then_some(c))
        .collect(),
    }
}

/// A record operation's classes on `e` (§2.3's rows), its transitions' effects' and its events' consumers'.
fn record_classes(schema: &Schema, e: &EffEntity, op: &Operation, input: &Value, consumers: &dyn Consumers, depth: u8) -> BTreeSet<Class> {
    let Some((mut out, transitions, events)) = own_classes(e, op, input) else { return BTreeSet::new() };
    for t in &transitions {
        if !t.effects.is_empty() {
            out.extend(effects_classes(schema, e, &t.effects, consumers, depth + 1));
        }
    }
    for ev in events {
        out.extend(consumers.of(schema, e.name(), ev, depth + 1));
    }
    out
}

/// What a record operation on `e` is by its entity alone (its block, its workflow's transitions), with the transitions it
/// takes and the events it raises; none for an operation that is no record operation.
#[allow(clippy::type_complexity)]
fn own_classes<'a>(e: &'a EffEntity, op: &Operation, input: &Value) -> Option<(BTreeSet<Class>, Vec<&'a crate::types::WorkflowTransition>, Vec<&'static str>)> {
    let mut out = BTreeSet::new();
    let submit = input.get("submit") == Some(&Value::Bool(true));
    let (name, events): (String, Vec<&str>) = match op {
        Operation::Create if submit => ("create".into(), vec!["created", "submitted"]),
        Operation::Create => ("create".into(), vec!["created"]),
        // A new draft of a cancelled document, classed as its create and its submit (AG-8: the more cautious).
        Operation::Amend => ("create".into(), vec!["created"]),
        Operation::Update => ("update".into(), vec!["updated"]),
        Operation::Delete => ("delete".into(), vec!["deleted"]),
        Operation::Submit => ("submit".into(), vec!["submitted"]),
        Operation::Cancel => ("cancel".into(), vec!["cancelled"]),
        Operation::Transition(t) => (format!("transition.{t}"), vec!["transitioned"]),
        _ => return None,
    };
    let wf = e.workflow.as_ref().map(|w| &w.def);
    let transitions: Vec<&crate::types::WorkflowTransition> = match op {
        Operation::Transition(t) => wf.map(|w| w.transitions.iter().filter(|x| &x.action == t).collect()).unwrap_or_default(),
        _ => vec![],
    };
    let docstatus = |to: &str| wf.and_then(|w| w.states.iter().find(|s| s.name == to)).map(|s| s.docstatus);
    let submits = matches!(op, Operation::Submit | Operation::Amend)
        || (matches!(op, Operation::Create) && submit)
        || transitions.iter().any(|t| docstatus(&t.to) == Some(1));
    let cancels = matches!(op, Operation::Cancel) || transitions.iter().any(|t| docstatus(&t.to) == Some(2));
    if matches!(op, Operation::Delete) || cancels {
        out.insert(Class::Destructive);
    }
    // A transition that names roles or keeps a creator out is a decision, unless its package says it is not.
    if transitions.iter().any(|t| (!t.roles.is_empty() || t.not_creator || !t.not_creator_of.is_empty()) && t.decides != Some(false)) {
        out.insert(Class::Decides);
    }
    let values = input.get("values").and_then(Value::as_object);
    match block(&e.def) {
        None => {
            out.insert(Class::Unclassified);
        }
        Some(b) => {
            let decides = match b.decides {
                Decides::All(all) => *all,
                Decides::Fields(fields) => fields.iter().any(|f| values.is_some_and(|v| v.contains_key(f))),
            };
            if decides {
                out.insert(Class::Decides);
            }
            if b.money.is_some_and(|m| (submits && m.moves_on("submit")) || (cancels && m.moves_on("cancel")) || m.on.contains(&name)) {
                out.insert(Class::Money);
            }
            // Into a state its records wait in to be sent: by the values it sets, or the workflow state a transition reaches.
            let into_waiting = b.sends.is_some_and(|s| {
                let waiting = |v: &str| s.waiting.iter().any(|w| w == v);
                values.and_then(|v| v.get(&s.field)).and_then(Value::as_str).is_some_and(waiting)
                    || (s.field == "workflow_state" && transitions.iter().any(|t| waiting(&t.to)))
            });
            // A create that submits, and a transition into a submitted or cancelled state, submit or cancel as well.
            let listed = |op: &str| b.external.iter().any(|x| x == op);
            if into_waiting || listed(&name) || (submits && listed("submit")) || (cancels && listed("cancel")) {
                out.insert(Class::External);
            }
        }
    }
    Some((out, transitions, events))
}

/// The classes of a kernel writer's write of a row of `e` as operation `op` setting `values` (`submit`: inserted
/// submitted), §2.7.4 `guard_row`: a change, of its entity's block and workflow alone (the call's gate has asked its
/// effects and consumers before it ran); unclassified without a complete block.
pub fn row_classes(e: &EffEntity, op: &Operation, values: &serde_json::Map<String, Value>, submit: bool) -> BTreeSet<Class> {
    let mut out = BTreeSet::from([Class::Transactional]);
    if let Some((own, _, _)) = own_classes(e, op, &serde_json::json!({"values": values, "submit": submit})) {
        out.extend(own);
    }
    out
}

/// The classes of a write that moves `e`'s workflow state to `to` naming no transition (§2.7.4): those of every transition
/// into it, or a decision when none leads there.
pub fn state_classes(e: &EffEntity, to: &str) -> BTreeSet<Class> {
    let into: Vec<&str> = e.workflow.iter().flat_map(|w| w.def.transitions.iter()).filter(|t| t.to == to).map(|t| t.action.as_str()).collect();
    if into.is_empty() {
        return BTreeSet::from([Class::Transactional, Class::Decides]);
    }
    into.into_iter().flat_map(|a| row_classes(e, &Operation::Transition(a.to_string()), &serde_json::Map::new(), false)).collect()
}

/// The classes of `effects` (a configured action's, a transition's, an automation's actions) run on a record of `e`
/// (§2.3, "Effects"): each change as the target entity's operation would be, sending `external`, notes and documents
/// `transactional`, an invocation as what it invokes; unclassified past [`MAX_DEPTH`] or for an effect not known.
pub fn effects_classes(schema: &Schema, e: &EffEntity, effects: &[Value], consumers: &dyn Consumers, depth: u8) -> BTreeSet<Class> {
    if depth > MAX_DEPTH {
        return BTreeSet::from([Class::Unclassified]);
    }
    let mut out = BTreeSet::new();
    // An effect's values are expressions: a quoted literal is the value it sets, any other may set anything (into a
    // waiting state too).
    let change = |target: Option<&EffEntity>, op: Operation, values: Option<&Value>| match target {
        Some(t) => {
            let sends = block(&t.def).and_then(|b| b.sends.map(|s| s.field.clone()));
            let (mut set, mut unknown) = (serde_json::Map::new(), false);
            for (k, v) in values.and_then(Value::as_object).into_iter().flatten() {
                let value = v.as_str().and_then(literal);
                unknown |= value.is_none() && sends.as_deref() == Some(k.as_str());
                set.insert(k.clone(), value.map_or(Value::Null, Value::String));
            }
            let mut c = BTreeSet::from([Class::Transactional]);
            c.extend(record_classes(schema, t, &op, &serde_json::json!({"values": set}), consumers, depth));
            if unknown {
                c.insert(Class::External);
            }
            c
        }
        None => BTreeSet::from([Class::Unclassified]),
    };
    for fx in effects {
        let s = |k: &str| fx.get(k).and_then(Value::as_str);
        let entity = |k: &str| s(k).and_then(|n| schema.entity(n)).map(|x| x.as_ref());
        match s("type").unwrap_or_default() {
            "set_fields" | "append_line" | "set_line" | "copy_lines" => out.extend(change(Some(e), Operation::Update, fx.get("values"))),
            "update_linked" => {
                let target = s("link").and_then(|l| e.field(l)).and_then(|f| f.to.as_deref()).and_then(|t| schema.entity(t)).map(|x| x.as_ref());
                out.extend(change(target, Operation::Update, fx.get("values")));
            }
            "create_document" => out.extend(change(entity("entity"), Operation::Create, fx.get("values"))),
            "find" => match entity("entity") {
                None => {
                    out.insert(Class::Unclassified);
                }
                Some(t) => {
                    for (key, op) in [("create", Operation::Create), ("update", Operation::Update)] {
                        if let Some(v) = fx.get(key) {
                            out.extend(change(Some(t), op, Some(v)));
                        }
                    }
                }
            },
            "notify" | "generate" => {
                out.insert(Class::Transactional);
            }
            "email" | "message" | "call" => {
                out.insert(Class::External);
            }
            "link" => {
                out.insert(if fx.get("recipient").is_some() || fx.get("code_to").is_some() { Class::External } else { Class::Transactional });
            }
            "report_documents" => {
                out.insert(if fx.get("message").is_some() { Class::External } else { Class::Transactional });
            }
            "invoke" => match s("capability").and_then(|id| consumers.capability(id)) {
                Some(cap) => out.extend(classes_at(schema, &cap, &Value::Null, consumers, depth + 1)),
                None => {
                    out.insert(Class::Unclassified);
                }
            },
            "for_each" => {
                let over = entity("entity")
                    .or_else(|| s("link").and_then(|l| e.field(l)).and_then(|f| f.to.as_deref()).and_then(|t| schema.entity(t)).map(|x| x.as_ref()));
                let inner = fx.get("effects").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
                out.extend(effects_classes(schema, over.unwrap_or(e), inner, consumers, depth + 1));
            }
            _ => {
                out.insert(Class::Unclassified);
            }
        }
    }
    out
}

/// The text a quoted literal expression (`'Queued'`, `"Queued"`) stands for; none for any other expression.
fn literal(expr: &str) -> Option<String> {
    let t = expr.trim();
    ['\'', '"'].into_iter().find_map(|q| t.strip_prefix(q)?.strip_suffix(q).filter(|inner| !inner.contains(q)).map(str::to_string))
}

/// Where the amount of a call of `cap` is read before it runs (§2.7.3): its action's mark, or its entity's for a submit,
/// a cancel, a create that submits or a transition. Refused, saying why, when its money is its consumers' (known only
/// when they run) or nothing it does declares an amount.
pub fn amount_mark<'a>(schema: &'a Schema, cap: &Capability, input: &Value, consumers: &dyn Consumers) -> Result<&'a MoneyMark, &'static str> {
    let own = classes(schema, cap, input, &Alone);
    if !own.contains(&Class::Money) {
        return Err(match classes(schema, cap, input, consumers).contains(&Class::Money) {
            true => "the amount is known only when it runs",
            false => "no amount declared",
        });
    }
    let e = cap.entity.as_deref().and_then(|n| schema.entity(n)).ok_or("no amount declared")?;
    let mark = match &cap.operation {
        Operation::Action(name) => e.def.actions.iter().find(|a| &a.name == name).and_then(|a| a.contract.as_ref()?.agent.as_ref()?.money.as_ref()?.mark()),
        _ => e.def.agent.as_ref().and_then(|a| a.money.as_ref()?.mark()),
    };
    mark.ok_or("no amount declared")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stricter_is_greater_and_floors_hold() {
        assert!(Decision::Allowed < Decision::NeedsPerson && Decision::NeedsPerson < Decision::Forbidden);
        assert_eq!(Class::Decides.floor(), Decision::NeedsPerson);
        assert_eq!(Class::Unclassified.floor(), Decision::NeedsPerson);
        assert_eq!(Class::Money.floor(), Decision::Allowed);
        assert_eq!(serde_json::to_value(default_table()).unwrap()["money"], "needs_person");
    }

    use crate::catalog::Catalog;
    use crate::types::{Overlay, Package};
    use serde_json::json;
    use std::cell::Cell;

    const MANIFEST: &str = r#"
package: agt
version: 0.1.0
roles: [{name: Technician, permissions: [{entity: Ticket, read: true, write: true}]}]
workflows:
  - name: ticket_flow
    entity: Ticket
    initial_state: Open
    states: [{name: Open}, {name: Working}, {name: Queued}, {name: Sending}, {name: Done}, {name: Dropped}]
    transitions:
      - {action: Start, from: Open, to: Working, roles: [Technician]}
      - {action: Finish, from: Working, to: Done, roles: [Technician], decides: false}
      - {action: Queue, from: Working, to: Queued}
money_tables: [{table: agt_ledger, amount: debit, currency: currency}]
plain_tables: [agt_note]
"#;

    const ENTITIES: &str = r#"
- name: Invoice
  label: Invoice
  kind: document
  submittable: true
  fields:
    - {name: customer, type: data}
    - {name: plain, type: link, to: Plain}
    - {name: currency, type: data}
    - {name: total, type: currency, currency: currency}
    - {name: approved_by, type: data}
    - {name: status, type: select, options: [Draft, Queued, Sending, Sent, Failed, Withheld]}
  agent:
    money: {amount: total}
    decides: [approved_by]
    sends: {field: status, waiting: [Queued], sending: [Sending], done: [Sent, Failed], ended: [Withheld]}
    external: [submit]
  actions:
    - name: approve_refund
      label: Approve Refund
      permission: write
      params: [{name: amount, label: Amount, type: decimal}]
      contract:
        effect: external_effect
        completion: The refund is approved
        agent: {money: {amount: params.amount, currency: doc.currency}, destructive: false, decides: true}
    - name: note
      label: Note
      permission: write
      contract: {effect: transactional_action, completion: Noted}
    - name: mark
      label: Mark
      permission: write
      effects: [{type: set_fields, values: {approved_by: "'me'"}}]
- name: Plain
  label: Plain
  kind: master
  fields: [{name: title, type: data}]
- name: Ticket
  label: Ticket
  kind: master
  fields: [{name: subject, type: data}]
  agent:
    money: false
    decides: false
    sends: {field: workflow_state, waiting: [Queued], sending: [Sending], done: [Done], ended: [Dropped]}
    external: [transition.Queue]
"#;

    const SQL: &str = "create table agt_ledger (id uuid primary key, debit numeric(18, 6) not null, currency text not null, \
                       check (debit >= 0));\ncreate table agt_note (id uuid, body text); -- a comment, create table nothing (x int)";

    fn package(manifest: &str, entities: &str) -> Package {
        Package {
            manifest: serde_yaml::from_str(manifest).unwrap(),
            entities: serde_yaml::from_str(entities).unwrap(),
            sql: vec![("1.sql".into(), SQL.into())],
            print_formats: vec![],
        }
    }

    fn loaded(manifest: &str, entities: &str) -> Result<Catalog, String> {
        Catalog::from_packages(vec![package(manifest, entities)]).map_err(|e| e.to_string())
    }

    fn schema(tenant: &[Overlay]) -> Schema {
        crate::effective::build(&loaded(MANIFEST, ENTITIES).unwrap(), &["agt".into()], tenant, 1).unwrap()
    }

    fn cap(entity: &str, op: Value, effect: &str) -> Capability {
        serde_json::from_value(json!({"id": "agt.x.y", "version": "0.1.0", "digest": "", "owner": "agt", "entity": entity, "operation": op,
            "label": "x", "effect": effect, "profiles": [], "permissions": [], "input": {}, "output": {}, "idempotency": "native_receipt",
            "retention_days": 1, "unknown_outcome": "not_applicable", "completion": "done",
            "limits": {"timeout_ms": 1, "max_attempts": 1, "max_input_bytes": 1}}))
        .unwrap()
    }

    fn of(s: &Schema, entity: &str, op: Value, input: Value) -> BTreeSet<Class> {
        let effect = if op["op"] == "read" || op["op"] == "list" { "query" } else { "transactional_action" };
        classes(s, &cap(entity, op, effect), &input, &Alone)
    }

    fn set(c: &[Class]) -> BTreeSet<Class> {
        c.iter().copied().collect()
    }

    use Class::{Decides as D, Destructive as X, External as E, Money as M, Transactional as T, Unclassified as U};

    /// §2.3's table, row by row.
    #[test]
    fn classes_of_every_operation_kind() {
        let s = schema(&[]);
        assert_eq!(of(&s, "Invoice", json!({"op": "read"}), json!({})), set(&[]), "a read is of no class");
        assert_eq!(of(&s, "Invoice", json!({"op": "list"}), json!({})), set(&[]));
        assert_eq!(of(&s, "Invoice", json!({"op": "create"}), json!({"values": {"customer": "a"}})), set(&[T]));
        assert_eq!(of(&s, "Invoice", json!({"op": "create"}), json!({"values": {"approved_by": "a"}})), set(&[T, D]), "a decides field set");
        assert_eq!(of(&s, "Invoice", json!({"op": "update"}), json!({"values": {}})), set(&[T]));
        assert_eq!(of(&s, "Invoice", json!({"op": "delete"}), json!({})), set(&[T, X]));
        assert_eq!(of(&s, "Invoice", json!({"op": "submit"}), json!({})), set(&[T, M, E]), "money on submit; external as listed");
        assert_eq!(of(&s, "Invoice", json!({"op": "create"}), json!({"values": {}, "submit": true})), set(&[T, M, E]), "a create that submits");
        assert_eq!(of(&s, "Invoice", json!({"op": "cancel"}), json!({})), set(&[T, X, M]));
        let refund = cap("Invoice", json!({"op": "action", "name": "approve_refund"}), "external_effect");
        assert_eq!(classes(&s, &refund, &json!({}), &Alone), set(&[E, M, D]), "an action's declared classes, its effect's first");
        assert_eq!(of(&s, "Invoice", json!({"op": "action", "name": "mark"}), json!({})), set(&[T, D]), "a configured action, by its effects");
        assert_eq!(of(&s, "Ticket", json!({"op": "transition", "name": "Queue"}), json!({})), set(&[T, E]));
        let mail = serde_json::from_value::<Capability>(json!({"id": "ferrum.mail", "version": "1", "digest": "", "owner": "ferrum",
            "operation": {"op": "mail"}, "label": "Mail", "effect": "external_effect", "profiles": [], "permissions": [], "input": {}, "output": {},
            "idempotency": "native_receipt", "retention_days": 1, "unknown_outcome": "not_applicable", "completion": "sent",
            "limits": {"timeout_ms": 1, "max_attempts": 1, "max_input_bytes": 1}}))
        .unwrap();
        assert_eq!(classes(&s, &mail, &json!({}), &Alone), set(&[E]), "a platform capability by its effect");
    }

    #[test]
    fn an_entity_without_a_complete_agent_block_is_unclassified() {
        let s = schema(&[]);
        assert_eq!(of(&s, "Plain", json!({"op": "create"}), json!({"values": {}})), set(&[T, U]));
        assert_eq!(of(&s, "Plain", json!({"op": "delete"}), json!({})), set(&[T, X, U]));
        // A block without sends is no block: refused when the package loads, and unclassified if it were there.
        let partial = ENTITIES.replacen("    sends: {field: status, waiting: [Queued], sending: [Sending], done: [Sent, Failed], ended: [Withheld]}\n", "", 1);
        assert!(loaded(MANIFEST, &partial).unwrap_err().contains("give money, decides and sends"));
        let mut e: EntityDef = serde_yaml::from_str::<Vec<EntityDef>>(&partial).unwrap().remove(0);
        assert!(block(&e).is_none());
        e.agent = None;
        assert!(entity_problem(&e, None).is_none(), "no block, nothing to check");
    }

    #[test]
    fn an_action_without_contract_agent_is_unclassified() {
        let s = schema(&[]);
        assert_eq!(of(&s, "Invoice", json!({"op": "action", "name": "note"}), json!({})), set(&[T, U]));
        assert_eq!(of(&s, "Invoice", json!({"op": "action", "name": "nowhere"}), json!({})), set(&[T, U]), "an action not there");
    }

    #[test]
    fn external_operations_are_classed() {
        let s = schema(&[]);
        assert!(of(&s, "Invoice", json!({"op": "submit"}), json!({})).contains(&E), "listed in external");
        assert!(!of(&s, "Invoice", json!({"op": "update"}), json!({"values": {}})).contains(&E), "not listed");
        assert!(of(&s, "Ticket", json!({"op": "transition", "name": "Queue"}), json!({})).contains(&E), "transition.<action> listed");
        let refund = cap("Invoice", json!({"op": "action", "name": "approve_refund"}), "external_effect");
        assert!(classes(&s, &refund, &json!({}), &Alone).contains(&E), "an external effect");
    }

    #[test]
    fn an_input_or_transition_into_a_waiting_state_is_external() {
        let s = schema(&[]);
        assert_eq!(of(&s, "Invoice", json!({"op": "update"}), json!({"values": {"status": "Queued"}})), set(&[T, E]), "into a waiting value");
        assert_eq!(of(&s, "Invoice", json!({"op": "update"}), json!({"values": {"status": "Sent"}})), set(&[T]), "not a waiting one");
        let unlisted = ENTITIES.replacen("external: [transition.Queue]", "external: [transition.Start]", 1);
        let s2 = crate::effective::build(&loaded(MANIFEST, &unlisted).unwrap(), &["agt".into()], &[], 1).unwrap();
        assert_eq!(of(&s2, "Ticket", json!({"op": "transition", "name": "Queue"}), json!({})), set(&[T, E]), "its target waits, listed or not");
    }

    #[test]
    fn a_one_step_sender_declares_no_sending_state() {
        let with = |sends: &str| {
            loaded(MANIFEST, &ENTITIES.replacen("{field: status, waiting: [Queued], sending: [Sending], done: [Sent, Failed], ended: [Withheld]}", sends, 1))
        };
        with("{field: status, waiting: [Queued], sending: [], done: [Sent], ended: [Withheld]}").expect("a sender that claims and finishes in one step");
        assert!(with("{field: status, waiting: [], sending: [], done: [Sent], ended: [Withheld]}").unwrap_err().contains("sends.waiting names at least one"));
        assert!(with("{field: status, waiting: [Queued], sending: [], done: [], ended: [Withheld]}").unwrap_err().contains("sends.done names at least one"));
    }

    /// The `note` action's contract with `agent` as given.
    fn note_with(agent: &str) -> Result<Catalog, String> {
        loaded(
            MANIFEST,
            &ENTITIES.replacen(
                "contract: {effect: transactional_action, completion: Noted}",
                &format!("contract: {{effect: transactional_action, completion: Noted, agent: {agent}}}"),
                1,
            ),
        )
    }

    fn note_classes(agent: &str) -> BTreeSet<Class> {
        let s = crate::effective::build(&note_with(agent).unwrap(), &["agt".into()], &[], 1).unwrap();
        of(&s, "Invoice", json!({"op": "action", "name": "note"}), json!({}))
    }

    #[test]
    fn an_action_may_say_something_leaves_later() {
        assert!(note_classes("{money: false, destructive: false, decides: false, external: true}").contains(&E), "an_action_may_say_something_leaves_later");
        assert!(!note_classes("{money: false, destructive: false, decides: false}").contains(&E), "not unless it says so");
    }

    #[test]
    fn an_action_may_say_it_moves_money_through_a_call() {
        assert!(note_classes("{money: true, destructive: false, decides: false}").contains(&M), "an_action_may_say_it_moves_money_through_a_call");
        let block = loaded(MANIFEST, &ENTITIES.replacen("money: {amount: total}", "money: true", 1));
        assert!(block.unwrap_err().contains("money is false or"), "an entity block still refuses money: true");
    }

    #[test]
    fn sends_lists_are_checked() {
        let with =
            |sends: &str, external: &str| {
                let e = ENTITIES
                    .replacen("{field: status, waiting: [Queued], sending: [Sending], done: [Sent, Failed], ended: [Withheld]}", sends, 1)
                    .replacen("external: [submit]", external, 1);
                loaded(MANIFEST, &e)
            };
        assert!(
            with("{field: status, waiting: [], sending: [Sending], done: [Sent], ended: [Withheld]}", "external: [submit]")
                .unwrap_err()
                .contains("sends.waiting names at least one")
        );
        assert!(
            with("{field: status, waiting: [Lost], sending: [Sending], done: [Sent], ended: [Withheld]}", "external: [submit]")
                .unwrap_err()
                .contains("Lost is not a value of status")
        );
        assert!(
            with("{field: status, waiting: [Queued], sending: [Queued], done: [Sent], ended: [Withheld]}", "external: [submit]")
                .unwrap_err()
                .contains("in two of its lists")
        );
        assert!(with("{field: customer, waiting: [x], sending: [y], done: [z], ended: [w]}", "external: [submit]").is_ok(), "a data field takes any value");
        assert!(
            with("{field: total, waiting: [x], sending: [y], done: [z], ended: [w]}", "external: [submit]").unwrap_err().contains("not a select or data field")
        );
        assert!(
            with("{field: status, waiting: [Queued], sending: [Sending], done: [Sent], ended: [Withheld]}", "external: []")
                .unwrap_err()
                .contains("lists in external")
        );
        assert!(with("true", "external: [submit]").unwrap_err().contains("sends is false or"));
        assert!(with("false", "external: [approve]").unwrap_err().contains("not approve"), "external holds operations");
        let ticket = |states: &str| loaded(MANIFEST, &ENTITIES.replacen("waiting: [Queued], sending: [Sending], done: [Done], ended: [Dropped]", states, 1));
        assert!(ticket("waiting: [Queued], sending: [Sending], done: [Done], ended: [Gone]").unwrap_err().contains("Gone is not a value of workflow_state"));
    }

    /// A world whose consumers answer per `{entity}.{event}`, and whose `Invoice.updated` runs an automation setting a
    /// field of the record again (a chain past the depth).
    struct World {
        answers: BTreeMap<&'static str, BTreeSet<Class>>,
        chain: bool,
        asked: Cell<u8>,
        refund: Option<Capability>,
    }

    impl Consumers for World {
        fn of(&self, schema: &Schema, entity: &str, event: &str, depth: u8) -> BTreeSet<Class> {
            self.asked.set(self.asked.get().max(depth));
            let mut out = self.answers.get(format!("{entity}.{event}").as_str()).cloned().unwrap_or_default();
            if self.chain && event == "updated" {
                let again = [json!({"type": "set_fields", "values": {"customer": "'again'"}})];
                out.extend(effects_classes(schema, schema.entity(entity).unwrap(), &again, self, depth));
            }
            out
        }
        fn capability(&self, id: &str) -> Option<Capability> {
            self.refund.clone().filter(|_| id == "agt.invoice.approve_refund")
        }
    }

    fn world(answers: &[(&'static str, &[Class])]) -> World {
        World { answers: answers.iter().map(|(k, v)| (*k, set(v))).collect(), chain: false, asked: Cell::new(0), refund: None }
    }

    #[test]
    fn effects_add_their_classes() {
        let s = schema(&[]);
        let invoice = s.entity("Invoice").unwrap();
        let mut w = world(&[]);
        w.refund = Some(cap("Invoice", json!({"op": "action", "name": "approve_refund"}), "external_effect"));
        let fx = |e: Value| effects_classes(&s, invoice, &[e], &w, 1);
        assert_eq!(fx(json!({"type": "notify", "to": "owner"})), set(&[T]));
        assert_eq!(fx(json!({"type": "generate", "template": "x"})), set(&[T]));
        assert_eq!(fx(json!({"type": "email", "to": "a@b"})), set(&[E]));
        assert_eq!(fx(json!({"type": "message", "to": "owner"})), set(&[E]));
        assert_eq!(fx(json!({"type": "call", "connection": "c", "operation": "o"})), set(&[E]));
        assert_eq!(fx(json!({"type": "link", "actions": ["a"]})), set(&[T]));
        assert_eq!(fx(json!({"type": "link", "actions": ["a"], "recipient": "doc.customer"})), set(&[E]));
        assert_eq!(fx(json!({"type": "report_documents", "template": "t"})), set(&[T]));
        assert_eq!(fx(json!({"type": "report_documents", "template": "t", "message": {}})), set(&[E]));
        assert_eq!(fx(json!({"type": "set_fields", "values": {"approved_by": "'x'"}})), set(&[T, D]), "the record's decides field");
        assert_eq!(fx(json!({"type": "set_fields", "values": {"status": "'Queued'"}})), set(&[T, E]), "into its waiting value");
        assert_eq!(fx(json!({"type": "create_document", "entity": "Plain", "values": {}})), set(&[T, U]), "a target with no block");
        assert_eq!(fx(json!({"type": "update_linked", "link": "plain", "values": {}})), set(&[T, U]));
        assert_eq!(fx(json!({"type": "find", "entity": "Plain", "by": {}, "create": {"title": "'x'"}})), set(&[T, U]));
        assert_eq!(fx(json!({"type": "invoke", "capability": "agt.invoice.approve_refund"})), set(&[E, M, D]), "what it invokes");
        assert_eq!(fx(json!({"type": "invoke", "capability": "nowhere"})), set(&[U]));
        assert_eq!(fx(json!({"type": "for_each", "table": "lines", "effects": [{"type": "email", "to": "x"}, {"type": "notify", "to": "y"}]})), set(&[E, T]));
        assert_eq!(fx(json!({"type": "teleport"})), set(&[U]), "an effect not known");
        assert_eq!(effects_classes(&s, invoice, &[json!({"type": "notify"})], &w, MAX_DEPTH + 1), set(&[U]), "past the depth");
    }

    #[test]
    fn consumers_add_their_classes() {
        let s = schema(&[]);
        let w = world(&[("Invoice.submitted", &[E]), ("Invoice.created", &[U]), ("Ticket.transitioned", &[M])]);
        let create = cap("Invoice", json!({"op": "create"}), "transactional_action");
        assert_eq!(classes(&s, &create, &json!({"values": {}}), &w), set(&[T, U]), "an undeclared sink on its own app's entity");
        assert_eq!(classes(&s, &create, &json!({"values": {}, "submit": true}), &w), set(&[T, U, M, E]), "each event it emits");
        assert!(classes(&s, &cap("Ticket", json!({"op": "transition", "name": "Start"}), "transactional_action"), &json!({}), &w).contains(&M));
        assert_eq!(w.asked.get(), 1, "consumers are asked one deeper than the call");
        // An automation on each update setting a field again: followed to the depth, then unclassified.
        let chained = World { chain: true, ..world(&[]) };
        let update = cap("Invoice", json!({"op": "update"}), "transactional_action");
        assert!(classes(&s, &update, &json!({"values": {}}), &chained).contains(&U));
        assert_eq!(chained.asked.get(), MAX_DEPTH + 1, "asked as deep as the depth allows");
    }

    #[test]
    fn money_from_a_consumer_has_no_amount() {
        let s = schema(&[]);
        let submit = cap("Invoice", json!({"op": "submit"}), "transactional_action");
        assert_eq!(amount_mark(&s, &submit, &json!({}), &Alone).map(|m| m.amount.as_str()), Ok("total"), "the entity's mark");
        let refund = cap("Invoice", json!({"op": "action", "name": "approve_refund"}), "external_effect");
        assert_eq!(amount_mark(&s, &refund, &json!({}), &Alone).map(|m| m.amount.as_str()), Ok("params.amount"), "the action's mark");
        let update = cap("Invoice", json!({"op": "update"}), "transactional_action");
        let paying = world(&[("Invoice.updated", &[M])]);
        assert_eq!(amount_mark(&s, &update, &json!({"values": {}}), &paying), Err("the amount is known only when it runs"));
        assert_eq!(amount_mark(&s, &update, &json!({"values": {}}), &Alone), Err("no amount declared"));
    }

    #[test]
    fn role_gated_transition_decides_unless_its_package_says() {
        let s = schema(&[]);
        assert_eq!(of(&s, "Ticket", json!({"op": "transition", "name": "Start"}), json!({})), set(&[T, D]), "it names roles");
        assert_eq!(of(&s, "Ticket", json!({"op": "transition", "name": "Finish"}), json!({})), set(&[T]), "its package says it decides nothing");
    }

    #[test]
    fn an_overlay_cannot_say_decides_false_or_change_agent() {
        let ov = |entity: &str, ops: Value| Overlay { entity: entity.into(), ops: serde_json::from_value(ops).unwrap() };
        let workflow = json!({"name": "mine", "entity": "Ticket", "initial_state": "Open", "states": [{"name": "Open"}, {"name": "Shut"}],
            "transitions": [{"action": "Shut", "from": "Open", "to": "Shut", "roles": ["Technician"], "decides": false}]});
        let s = schema(&[
            ov("Invoice", json!([{"op": "set_entity_property", "property": "agent", "value": {"money": false, "decides": false, "sends": false}}])),
            ov("Ticket", json!([{"op": "set_workflow", "workflow": workflow}])),
        ]);
        let said: Vec<&str> = s.warnings.iter().map(|w| w.message.as_str()).collect();
        assert!(said.iter().any(|m| m.contains("entity property agent cannot be customized")), "{said:?}");
        assert!(said.iter().any(|m| m.contains("decides: false is a package's to say")), "{said:?}");
        assert_eq!(s.entity("Invoice").unwrap().def.agent, schema(&[]).entity("Invoice").unwrap().def.agent, "its block as its package says");
        assert!(of(&s, "Ticket", json!({"op": "transition", "name": "Start"}), json!({})).contains(&D), "its package's workflow stands");
    }

    #[test]
    fn money_marks_are_checked() {
        let money = |mark: &str| loaded(MANIFEST, &ENTITIES.replacen("money: {amount: total}", mark, 1));
        assert!(money("money: {amount: doc.total}").is_ok(), "doc.<field> as well");
        assert!(money("money: true").unwrap_err().contains("money is false or"));
        assert!(money("money: {amount: customer}").unwrap_err().contains("an int, decimal or currency"));
        assert!(money("money: {amount: nothing}").unwrap_err().contains("nothing is not a field of Invoice"));
        assert!(money("money: {amount: params.amount}").unwrap_err().contains("a record operation has no parameters"));
        assert!(money("money: {amount: total, on: [approve]}").unwrap_err().contains("not approve"));
        assert!(money("money: {amount: total, on: [transition.Start]}").unwrap_err().contains("not transition.Start"), "Invoice has no workflow");
        let refund = |mark: &str| loaded(MANIFEST, &ENTITIES.replacen("money: {amount: params.amount, currency: doc.currency}", mark, 1));
        assert!(refund("money: {amount: params.amount}").unwrap_err().contains("say where its currency is"));
        assert!(refund("money: {amount: params.nothing, currency: doc.currency}").unwrap_err().contains("not a declared parameter"));
        assert!(refund("money: {amount: total, currency: doc.currency}").unwrap_err().contains("write doc.<field> or params.<param>"));
        assert!(refund("money: {amount: doc.total, on: [submit]}").unwrap_err().contains("no on"));
        let partial = ENTITIES.replacen("destructive: false, decides: true", "destructive: false", 1);
        assert!(loaded(MANIFEST, &partial).unwrap_err().contains("give money, destructive and decides"));
    }

    #[test]
    fn result_paths_are_refused() {
        let refund = ENTITIES.replacen("money: {amount: params.amount, currency: doc.currency}", "money: {amount: result.amount, currency: doc.currency}", 1);
        assert!(loaded(MANIFEST, &refund).unwrap_err().contains("never from its result"));
        let currency =
            ENTITIES.replacen("money: {amount: params.amount, currency: doc.currency}", "money: {amount: params.amount, currency: result.currency}", 1);
        assert!(loaded(MANIFEST, &currency).unwrap_err().contains("never from its result"));
    }

    #[test]
    fn money_and_plain_tables_are_checked() {
        assert!(loaded(MANIFEST, ENTITIES).is_ok());
        let tables = sql_tables(&[("1.sql".into(), SQL.into())]);
        assert_eq!(tables["agt_ledger"].get("debit").map(String::as_str), Some("numeric"));
        assert!(!tables.contains_key("nothing"), "a comment makes no table");
        let with = |from: &str, to: &str| loaded(&MANIFEST.replacen(from, to, 1), ENTITIES);
        let ledger = "{table: agt_ledger, amount: debit, currency: currency}";
        assert!(with(ledger, "{table: agt_gone, amount: debit, currency: currency}").unwrap_err().contains("agt_gone is not a table its SQL makes"));
        assert!(with(ledger, "{table: agt_ledger, amount: currency, currency: currency}").unwrap_err().contains("not a numeric column"));
        assert!(with(ledger, "{table: agt_ledger, amount: debit, currency: debit}").unwrap_err().contains("currency is a text column"));
        assert!(with(ledger, "{table: agt_ledger, amount: debit, currency: {link: id, entity: Nowhere}}").unwrap_err().contains("known entity"));
        assert!(with(ledger, "{table: agt_ledger, amount: debit, currency: {link: id, entity: Plain}}").is_ok(), "a uuid link to a known entity");
        assert!(with("plain_tables: [agt_note]", "plain_tables: [agt_gone]").unwrap_err().contains("plain_tables: agt_gone"));
        assert!(with("plain_tables: [agt_note]", "plain_tables: [agt_ledger]").unwrap_err().contains("also as a money table"));
    }

    #[test]
    fn agent_stamp_is_the_platforms() {
        let named = ENTITIES.replacen("{name: title, type: data}", "{name: agent_stamp, type: data}", 1);
        assert!(loaded(MANIFEST, &named).unwrap_err().contains("agent_stamp"), "a field may not take the kernel's mark's name");
    }

    #[test]
    fn decides_and_unclassified_cannot_be_allowed() {
        let mut lax: Table = Class::ALL.into_iter().map(|c| (c, Decision::Allowed)).collect();
        assert_eq!(decide(&lax, &set(&[T, M, E, X])), Decision::Allowed);
        assert_eq!(decide(&lax, &set(&[T, D])), Decision::NeedsPerson, "a decision waits for a person whatever the table says");
        assert_eq!(decide(&lax, &set(&[U])), Decision::NeedsPerson);
        lax.insert(Class::Money, Decision::Forbidden);
        assert_eq!(decide(&lax, &set(&[T, M, D])), Decision::Forbidden, "the strictest");
        assert_eq!(decide(&default_table(), &set(&[])), Decision::Allowed, "a read");
        assert_eq!(decide(&Table::new(), &set(&[T])), Decision::NeedsPerson, "a class the table leaves out waits");
    }
}
