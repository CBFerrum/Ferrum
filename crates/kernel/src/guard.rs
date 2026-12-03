//! The public guard (S4-P5, design S4 §2.8, BD-94): what a write from someone outside must pass, with no third party. A
//! challenge the page was given (signed with the platform's key for `public-guard` in the workspace, at least
//! `MIN_SECS` and at most two hours old), spent once (`guard_spent`), with a proof of work (`bits` leading zero bits of
//! SHA-256 of `token:nonce`, solved by `/_shell/v1/guard.js` while the person types), a honeypot that marks the write
//! as spam without telling the bot, and hourly limits per network (IPv4 address, IPv6 /64) and per address the write
//! will message.

use crate::Kernel;
use crate::error::{Error, Result};
use crate::vault::{Scope, Vault};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, Mac};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::time::Duration;
use uuid::Uuid;

/// The vault purpose the guard's key is derived for.
const PURPOSE: &str = "public-guard";
/// How young a challenge may be when it is answered: a person takes longer to fill a form.
pub const MIN_SECS: i64 = 3;
/// How old.
pub const MAX_SECS: i64 = 7200;
/// The workspace's `public_guard` setting when it says nothing.
pub const DEFAULT_BITS: u8 = 16;
pub const DEFAULT_PER_NETWORK_HOUR: i64 = 30;
pub const DEFAULT_PER_ADDRESS_HOUR: i64 = 5;

/// What a page is given: the token to send back and the proof of work it needs.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Challenge {
    pub token: String,
    pub bits: u8,
}

/// What a public write brings back.
#[derive(Debug, Clone, Copy)]
pub struct Submission<'a> {
    pub token: &'a str,
    pub nonce: &'a str,
    /// The honeypot field (`website`), which a person never sees.
    pub honeypot: Option<&'a str>,
    pub client_ip: &'a str,
    /// The address the write will message, if any.
    pub address: Option<&'a str>,
}

/// A write that passed: a person's, or spam (the honeypot was filled), which the caller keeps from doing anything while
/// answering as if it had.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Pass,
    Spam,
}

/// The workspace's guard (`public_guard`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    pub bits: u8,
    pub per_network_hour: i64,
    pub per_address_hour: i64,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { bits: DEFAULT_BITS, per_network_hour: DEFAULT_PER_NETWORK_HOUR, per_address_hour: DEFAULT_PER_ADDRESS_HOUR }
    }
}

impl Settings {
    /// The setting as an administrator gives it: each part optional, within its bounds.
    pub fn parse(v: &Value) -> Result<Settings> {
        let bad = || Error::field("public_guard", "{bits: 8..24, per_network_hour: 1..1000, per_address_hour: 1..100}, each optional");
        let o = v.as_object().ok_or_else(bad)?;
        if o.keys().any(|k| !matches!(k.as_str(), "bits" | "per_network_hour" | "per_address_hour")) {
            return Err(bad());
        }
        let part = |name: &str, lo: u64, hi: u64, default: u64| match o.get(name) {
            None | Some(Value::Null) => Ok(default),
            Some(n) => n.as_u64().filter(|n| (lo..=hi).contains(n)).ok_or_else(bad),
        };
        let d = Settings::default();
        Ok(Settings {
            bits: part("bits", 8, 24, d.bits.into())? as u8,
            per_network_hour: part("per_network_hour", 1, 1000, d.per_network_hour as u64)? as i64,
            per_address_hour: part("per_address_hour", 1, 100, d.per_address_hour as u64)? as i64,
        })
    }
}

/// Whether `nonce` solves the proof of work of `token`: SHA-256 of `token:nonce` starts with `bits` zero bits. No nonce
/// is no work, whatever the token alone hashes to. (Moved from Forms, whose sessions use it too.)
pub fn work_done(token: &str, nonce: &str, bits: u32) -> bool {
    if nonce.is_empty() || nonce.len() > 64 {
        return false;
    }
    let digest = Sha256::digest(format!("{token}:{nonce}").as_bytes());
    let mut left = bits;
    for byte in digest {
        if left == 0 {
            return true;
        }
        let take = left.min(8);
        if byte >> (8 - take) != 0 {
            return false;
        }
        left -= take;
    }
    left == 0
}

/// Where a request came from, as the limits count it: an IPv4 address, or an IPv6 address's /64 (one household or
/// machine holds a whole /64). Anything else counts as itself.
pub fn network(client_ip: &str) -> String {
    match client_ip.trim().parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V6(v6)) if v6.to_ipv4_mapped().is_none() => {
            let s = v6.segments();
            format!("{:x}:{:x}:{:x}:{:x}::/64", s[0], s[1], s[2], s[3])
        }
        Ok(std::net::IpAddr::V6(v6)) => v6.to_ipv4_mapped().map(|v4| v4.to_string()).unwrap_or_default(),
        Ok(ip) => ip.to_string(),
        Err(_) => client_ip.trim().chars().take(64).collect(),
    }
}

/// `^[a-z0-9_.-]{1,60}$`.
fn scope_ok(scope: &str) -> bool {
    (1..=60).contains(&scope.len()) && scope.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_.-".contains(&b))
}

fn mac(key: &[u8], tenant: Uuid, scope: &str, version: i32, issued: i64, nonce: &str) -> Hmac<Sha256> {
    let mut m = Hmac::<Sha256>::new_from_slice(key).expect("any key length");
    m.update(format!("v1|{tenant}|{scope}|{version}|{issued}|{nonce}").as_bytes());
    m
}

fn reload() -> Error {
    Error::invalid("this page has been open too long or was changed: reload it and try again")
}

/// The platform's own handle: the guard's key is the platform's, whichever app's page asks.
fn platform() -> Vault {
    Vault::kernel("platform")
}

/// The vault cannot be used: public writes that need the guard are refused (design S4 §2.15, "Vault closed").
fn closed(e: Error) -> Error {
    match e {
        Error::Unavailable(_) | Error::Retryable(_) => Error::Unavailable("this form cannot take answers right now".into()),
        e => e,
    }
}

impl Kernel {
    /// The workspace's guard settings (`public_guard`), the defaults where it says nothing.
    pub async fn guard_settings(&self, tenant: Uuid) -> Result<Settings> {
        let mut tx = self.db.system_tx().await?;
        let set: Option<Value> =
            sqlx::query_scalar("select settings->'public_guard' from tenant where id = $1").bind(tenant).fetch_optional(&mut *tx).await?.flatten();
        tx.commit().await?;
        Ok(set.filter(|v| !v.is_null()).and_then(|v| Settings::parse(&v).ok()).unwrap_or_default())
    }

    /// A challenge for a page of workspace `tenant` that will make a public write in `scope` (`portal.sign_up`,
    /// `helpdesk.request`).
    pub async fn guard_challenge(&self, tenant: Uuid, scope: &str) -> Result<Challenge> {
        if !scope_ok(scope) {
            return Err(Error::field("scope", "lowercase letters, digits and _ . -, up to 60"));
        }
        let bits = self.guard_settings(tenant).await?.bits;
        let key = platform().derive(self, Scope::Workspace(tenant), PURPOSE).await.map_err(closed)?;
        let issued = chrono::Utc::now().timestamp();
        let nonce = hex::encode(rand::random::<[u8; 8]>());
        let tag = URL_SAFE_NO_PAD.encode(mac(key.bytes(), tenant, scope, key.version(), issued, &nonce).finalize().into_bytes());
        Ok(Challenge { token: format!("g1.{}.{issued}.{nonce}.{tag}", key.version()), bits })
    }

    /// Whether a public write in `scope` of workspace `tenant` passes the guard (see the module): `Pass` or `Spam`, else
    /// refused: `Invalid` (a token that is not this page's, too young, too old, unsolved), `Conflict` (spent before),
    /// `TooManyRequests` (past a limit), `Unavailable` (the vault is closed).
    pub async fn guard_check(&self, tenant: Uuid, scope: &str, s: &Submission<'_>) -> Result<Verdict> {
        if !scope_ok(scope) || s.token.len() > 200 || s.nonce.len() > 64 || s.honeypot.is_some_and(|h| h.len() > 200) {
            return Err(reload());
        }
        let parts: Vec<&str> = s.token.split('.').collect();
        let [g, version, issued, nonce, tag] = parts[..] else { return Err(reload()) };
        let (Ok(version), Ok(issued), Ok(tag)) = (version.parse::<i32>(), issued.parse::<i64>(), URL_SAFE_NO_PAD.decode(tag)) else {
            return Err(reload());
        };
        if g != "g1" || nonce.len() != 16 {
            return Err(reload());
        }
        let key = match platform().derive_at(self, Scope::Workspace(tenant), PURPOSE, version).await {
            Ok(k) => k,
            Err(Error::NotFound(_)) => return Err(reload()),
            Err(e) => return Err(closed(e)),
        };
        mac(key.bytes(), tenant, scope, version, issued, nonce).verify_slice(&tag).map_err(|_| reload())?;
        let age = chrono::Utc::now().timestamp() - issued;
        if age < MIN_SECS {
            return Err(Error::invalid("that was sent too quickly: wait a moment and send it again"));
        }
        if age > MAX_SECS {
            return Err(reload());
        }
        let settings = self.guard_settings(tenant).await?;
        if !work_done(s.token, s.nonce, settings.bits.into()) {
            return Err(reload());
        }
        // Spent before the rates are counted: a replay never even counts. The digest covers the workspace (in the MAC).
        let spent = sqlx::query("insert into guard_spent (digest, until) values ($1, now() + interval '2 hours') on conflict do nothing")
            .bind(Sha256::digest(s.token.as_bytes()).to_vec())
            .execute(&self.db.pool)
            .await?
            .rows_affected();
        if spent == 0 {
            return Err(Error::Conflict("this page was already sent: reload it to send it again".into()));
        }
        let hour = Duration::from_secs(3600);
        let past = || Error::TooManyRequests("too many from here in the last hour: try again later".into());
        if self.db.count_hit(&format!("guard|{scope}|{tenant}|{}", network(s.client_ip)), hour).await? > settings.per_network_hour {
            return Err(past());
        }
        if let Some(address) = s.address.map(|a| a.trim().to_lowercase()).filter(|a| !a.is_empty()) {
            let at = hex::encode(Sha256::digest(address.as_bytes()));
            if self.db.count_hit(&format!("guard|{scope}|{tenant}|@{at}"), hour).await? > settings.per_address_hour {
                return Err(past());
            }
        }
        Ok(if s.honeypot.is_some_and(|h| !h.trim().is_empty()) { Verdict::Spam } else { Verdict::Pass })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn work_done_counts_leading_zero_bits() {
        let token = "g1.1.1700000000.0011223344556677.tag";
        let solve = |bits| (0u32..).map(|n| n.to_string()).find(|n| work_done(token, n, bits)).unwrap();
        let nonce = solve(12);
        let digest = Sha256::digest(format!("{token}:{nonce}").as_bytes());
        assert_eq!(digest[0], 0);
        assert_eq!(digest[1] >> 4, 0);
        assert!(work_done(token, &nonce, 0) && work_done(token, &nonce, 8));
        assert!(!work_done(token, "", 0), "no nonce, no work");
        assert!(!work_done(token, &"1".repeat(65), 0), "a nonce past 64");
    }

    #[test]
    fn ipv6_counts_by_its_64() {
        assert_eq!(network("2001:db8:1:2:aaaa::1"), network("2001:db8:1:2:bbbb::9"));
        assert_ne!(network("2001:db8:1:2::1"), network("2001:db8:1:3::1"));
        assert_eq!(network("203.0.113.7"), "203.0.113.7");
        assert_eq!(network("::ffff:203.0.113.7"), "203.0.113.7");
    }

    #[test]
    fn settings_keep_their_bounds() {
        assert_eq!(Settings::parse(&serde_json::json!({})).unwrap(), Settings::default());
        assert_eq!(Settings::parse(&serde_json::json!({"bits": 20})).unwrap().bits, 20);
        for bad in [
            serde_json::json!({"bits": 7}),
            serde_json::json!({"bits": 25}),
            serde_json::json!({"per_network_hour": 0}),
            serde_json::json!({"other": 1}),
            serde_json::json!(3),
        ] {
            assert!(Settings::parse(&bad).is_err(), "{bad}");
        }
    }
}
